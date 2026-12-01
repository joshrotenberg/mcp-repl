//! Session resurrection: keeping the REPL usable when the server loses the
//! session underneath it.
//!
//! A remote MCP server that restarts, OOMs, or sits behind an edge returning
//! 502/503 can leave the client holding a session id the server no longer
//! knows. Requests using that id can keep failing until the client recovers.
//!
//! [`Session`] holds the live [`McpClient`] and delegates HTTP recovery to
//! [`ReconnectingClient`]. A rebuild creates a new transport, runs a fresh
//! handshake, and prepares the surface and subscriptions before publishing the
//! replacement. The REPL retries a command once when its delivery state
//! permits it.
//!
//! A fresh transport is deliberate. The existing HTTP transport can still
//! carry the dead `Mcp-Session-Id`, so re-initializing on it can fail the same
//! way. A new transport starts from no session at all.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tower_mcp::Error;
use tower_mcp::client::{McpClient, ReconnectingClient};
use tower_mcp::error::Delivery;

use crate::Surface;
use crate::subscribe::SubscriptionClient;
use crate::untrusted::sanitize;

/// Builds a fully connected and initialized client, together with the exact
/// handshake metadata that client returned. Every call must construct a new
/// transport.
///
/// The same connector can recover an initial handshake or rebuild a live
/// session. Only a live-session rebuild restores subscriptions, in the
/// before-publish hook for that target. An interactive `connect` can try a
/// different server without carrying state over from the current one.
pub type Connector = Arc<
    dyn Fn() -> Pin<
            Box<dyn Future<Output = Result<(McpClient, crate::ConnectionInfo), Error>> + Send>,
        > + Send
        + Sync,
>;

/// The live client plus, when the transport supports it, the means to
/// re-establish it.
pub struct Session {
    connection: RwLock<Connection>,
    /// Switches and shutdown wait for recovery. Concurrent recoveries share
    /// this lock and let ReconnectingClient serialize their rebuilds so two
    /// failing commands on the same generation share one replacement.
    switching: tokio::sync::RwLock<()>,
    /// Wakes long-lived work tied to the current client so it can move to the
    /// replacement immediately. Checking the generation between requests
    /// would leave an old final subscription alive until its transport closed.
    generation_tx: tokio::sync::watch::Sender<u64>,
}

#[derive(Default)]
struct Connection {
    /// The published client, if a target is connected.
    client: Option<LiveClient>,
    /// The target's weak client reference, shared with its notification handlers.
    subscriptions: SubscriptionClient,
    /// Generation when this target was installed. Adding the live client's
    /// generation gives a count that advances on every rebuild or switch.
    base_generation: u64,
    /// Bumped only on an explicit switch, even if a watcher misses that
    /// generation and wakes after another reconnect.
    target: u64,
}

/// A direct client or a client whose transport can be rebuilt by a connector.
enum LiveClient {
    Direct(Arc<McpClient>),
    Reconnecting(ReconnectingClient),
}

impl LiveClient {
    async fn new(
        client: McpClient,
        connector: Option<Connector>,
        surface: Arc<RwLock<Surface>>,
        subscriptions: SubscriptionClient,
    ) -> Self {
        let client = if let Some(connector) = connector {
            // Seed the factory with the client whose handshake already succeeded.
            let initial = Mutex::new(Some(client));
            let client = ReconnectingClient::builder(move || {
                let existing = initial.lock().unwrap().take();
                let connector = connector.clone();
                async move {
                    if let Some(client) = existing {
                        return Ok(client);
                    }
                    // A short pause gives a restarting server time to bind
                    // before the client tries the fresh handshake.
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    connector().await.map(|(client, _)| client)
                }
            })
            // Restore in the hook so the REPL can report individual rejections.
            .restore_subscriptions(false)
            .before_publish({
                let subscriptions = subscriptions.clone();
                move |client| {
                    let surface = surface.clone();
                    let subscriptions = subscriptions.clone();
                    async move {
                        // Re-establish the old HTTP session's subscriptions before
                        // publishing the replacement. A transport failure aborts
                        // the rebuild and leaves the old client in place. A server
                        // that rejects one URI leaves only that URI out of the new
                        // client's tracking, so unrelated commands can still recover.
                        let report = client.restore_subscriptions(&subscriptions.list()).await?;
                        for rejected in report.rejected {
                            eprintln!(
                                "warning: resource subscription {} was not restored after reconnect: {}",
                                sanitize(&rejected.uri),
                                sanitize(&rejected.error.to_string())
                            );
                        }

                        // Fetch the surface before the client is published so the
                        // replacement's commands are ready when it becomes visible.
                        // A cancelled fetch leaves the current client and surface
                        // in place.
                        let fresh = crate::fetch_surface(&client).await;
                        *surface.write().unwrap() = fresh;
                        subscriptions.set(&client);
                        Ok(())
                    }
                }
            })
            .connect()
            .await
            .expect("the factory already has the initialized client");
            Self::Reconnecting(client)
        } else {
            Self::Direct(Arc::new(client))
        };
        subscriptions.set(&client.handle());
        client
    }

    fn handle(&self) -> Arc<McpClient> {
        match self {
            Self::Direct(client) => client.clone(),
            Self::Reconnecting(client) => client.client(),
        }
    }

    fn generation(&self) -> u64 {
        match self {
            Self::Direct(_) => 0,
            Self::Reconnecting(client) => client.generation(),
        }
    }

    fn into_handle(self) -> Arc<McpClient> {
        match self {
            Self::Direct(client) => client,
            // Drop the reconnecting wrapper's ownership before shutdown.
            Self::Reconnecting(client) => client.client(),
        }
    }
}

impl Connection {
    fn generation(&self) -> u64 {
        self.base_generation + self.client.as_ref().map_or(0, LiveClient::generation)
    }

    fn take_client(&mut self) -> Option<Arc<McpClient>> {
        self.base_generation = self.generation();
        self.subscriptions.clear();
        self.client.take().map(LiveClient::into_handle)
    }
}

impl Session {
    /// A `None` connector means no recovery path, which is the right answer
    /// for stdio children and the in-process demo router: there, a dropped
    /// session means the server itself is gone.
    pub async fn new(
        client: McpClient,
        connector: Option<Connector>,
        surface: Arc<RwLock<Surface>>,
        subscriptions: SubscriptionClient,
    ) -> Self {
        let (generation_tx, _) = tokio::sync::watch::channel(0);
        Self {
            connection: RwLock::new(Connection {
                client: Some(
                    LiveClient::new(client, connector, surface, subscriptions.clone()).await,
                ),
                subscriptions,
                ..Connection::default()
            }),
            switching: tokio::sync::RwLock::new(()),
            generation_tx,
        }
    }

    /// A REPL session before its first `connect` command.
    pub fn disconnected() -> Self {
        let (generation_tx, _) = tokio::sync::watch::channel(0);
        Self {
            connection: RwLock::new(Connection::default()),
            switching: tokio::sync::RwLock::new(()),
            generation_tx,
        }
    }

    /// The client to issue the next request on. Cloning the handle lets a
    /// reconnect swap the slot without waiting on callers.
    pub fn client(&self) -> Arc<McpClient> {
        self.try_client().expect("MCP session is not connected")
    }

    /// The current client, or `None` while the interactive REPL is
    /// disconnected. Completion and long-lived listeners use this to avoid
    /// issuing requests before the first `connect`.
    pub fn try_client(&self) -> Option<Arc<McpClient>> {
        self.connection
            .read()
            .unwrap()
            .client
            .as_ref()
            .map(LiveClient::handle)
    }

    pub fn is_connected(&self) -> bool {
        self.connection.read().unwrap().client.is_some()
    }

    pub fn can_reconnect(&self) -> bool {
        matches!(
            self.connection.read().unwrap().client,
            Some(LiveClient::Reconnecting(_))
        )
    }

    pub fn generation(&self) -> u64 {
        self.connection.read().unwrap().generation()
    }

    /// Snapshot a client with its generation and target. The connection lock
    /// keeps the target stable, and the generation check catches a rebuild
    /// that publishes a replacement during the read.
    pub fn client_snapshot(&self) -> Option<(Arc<McpClient>, u64, u64)> {
        let connection = self.connection.read().unwrap();
        let live = connection.client.as_ref()?;
        loop {
            let generation = connection.generation();
            let client = live.handle();
            if generation == connection.generation() {
                return Some((client, generation, connection.target));
            }
        }
    }

    /// Observe both recoveries and explicit server switches on one channel.
    /// Long-lived requests should reopen on the client corresponding to each
    /// new generation.
    pub fn subscribe_generation(&self) -> tokio::sync::watch::Receiver<u64> {
        self.generation_tx.subscribe()
    }

    /// Close the live client through a shared handle when the REPL exits.
    ///
    /// The line editor keeps its own handle to the session, so the interactive
    /// path cannot take ownership the way [`Session::shutdown`] does.
    pub async fn close(&self) -> Result<(), Error> {
        let _switching = self.switching.write().await;
        let Some(client) = self.connection.write().unwrap().take_client() else {
            return Ok(());
        };
        let client = Arc::try_unwrap(client).map_err(|_| {
            Error::Transport(
                "background work still holds the MCP client; skipping orderly shutdown".into(),
            )
        })?;
        client.shutdown().await
    }

    /// Close the live client and its transport once the session is no longer
    /// shared by command work. One-shot mode uses this before applying its
    /// process exit status so stdio children see EOF and are reaped cleanly.
    pub async fn shutdown(self) -> Result<(), Error> {
        let Some(client) = self.connection.into_inner().unwrap().take_client() else {
            return Ok(());
        };
        let client = Arc::try_unwrap(client).map_err(|_| {
            Error::Transport(
                "cannot shut down an MCP session while its client is still in use".into(),
            )
        })?;
        client.shutdown().await
    }

    /// Rebuild the connection and its surface unless the client has already
    /// been replaced since `seen` was read. The caller should re-read the client.
    pub async fn reconnect(&self, seen: u64) -> Result<(), Error> {
        let _switching = self.switching.read().await;
        let (client, base_generation) = {
            let connection = self.connection.read().unwrap();
            if seen != connection.generation() {
                return Ok(());
            }
            let Some(LiveClient::Reconnecting(client)) = &connection.client else {
                return Err(Error::Transport(
                    "this transport cannot be reconnected".into(),
                ));
            };
            (client.clone(), connection.base_generation)
        };

        client.reconnect(seen - base_generation).await?;
        let generation = base_generation + client.generation();
        self.generation_tx.send_if_modified(|current| {
            if *current >= generation {
                return false;
            }
            *current = generation;
            true
        });
        Ok(())
    }

    /// Publish a fully initialized replacement connection. Callers build and
    /// inspect the candidate first, so a failed switch leaves the current
    /// server usable. Publishing the new target wakes watchers of the old one.
    pub async fn replace(
        &self,
        client: McpClient,
        connector: Option<Connector>,
        surface: &Arc<RwLock<Surface>>,
        fresh_surface: Surface,
        subscriptions: SubscriptionClient,
    ) -> Option<Arc<McpClient>> {
        // Serialize an explicit switch with transparent HTTP recovery. A
        // reconnect already in flight finishes first. A reconnect waiting on
        // this lock observes the bumped generation and skips its rebuild.
        let _switching = self.switching.write().await;
        let client =
            LiveClient::new(client, connector, surface.clone(), subscriptions.clone()).await;
        let mut surface = surface.write().unwrap();
        let mut connection = self.connection.write().unwrap();
        *surface = fresh_surface;
        let previous = connection.take_client();
        connection.client = Some(client);
        connection.subscriptions = subscriptions;
        connection.target += 1;
        connection.base_generation += 1;
        self.generation_tx.send_replace(connection.base_generation);
        previous
    }
}

/// Decide whether a live connection should be rebuilt. tower-mcp's
/// [`Error::is_session_lost`] covers an expired session, a closed transport,
/// and live HTTP 404 or 410. When tower-mcp's internal recovery is enabled,
/// it handles legacy session expiry first. An initial stable-handshake 404
/// can mean the endpoint path is wrong and surfaces directly.
///
/// A 502 or 503 from an edge in front of a restarting server also warrants a
/// rebuild. The old session id will be gone when the server comes back, so
/// retrying on the same client can trade the edge error for a 404.
/// [`Error::http_status`] reads the transport's record, so a server error
/// mentioning an HTTP status is insufficient to trigger a rebuild.
///
/// A 502 can carry `Delivery::Unknown`. The rebuild prepares the connection
/// for later commands while the failed command returns its original error.
pub fn should_rebuild(error: &Error) -> bool {
    error.is_session_lost() || matches!(error.http_status(), Some(502 | 503))
}

/// [`should_rebuild`], widened for a request that is safe to repeat, such as
/// `tasks/get` while waiting on a task.
///
/// A connection that drops after the request went out reports
/// `Delivery::Unknown` with no HTTP status and is not session loss: on HTTP,
/// the next request can open a new connection. For a command that could act
/// twice, mcp-repl leaves it at that. For a read, rebuilding and repeating it
/// costs nothing and resumes the wait the user asked for, so the dropped read
/// counts as a reason to rebuild.
pub fn should_rebuild_for_read(error: &Error) -> bool {
    should_rebuild(error)
        || (error.delivery() == Some(Delivery::Unknown) && error.http_status().is_none())
}

/// True when the server rejected a request because the session is not yet
/// initialized (JSON-RPC `-32600` naming `notifications/initialized`). This
/// is retryable at startup: against a multi-instance server without a shared
/// session store, the initialize handshake and a follow-up request can land
/// on different instances, so a brief retry often lands on a consistent one.
/// Mid-session the same rejection can mean that the server forgot the session,
/// which [`Error::is_session_lost`] covers along with other failures.
pub fn is_not_initialized(error: &Error) -> bool {
    matches!(
        error,
        Error::JsonRpc(reply)
            if reply.code == -32600 && reply.message.contains("notifications/initialized")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_mcp::error::{Delivery, JsonRpcError};

    #[test]
    fn disconnected_session_has_no_client_or_reconnect_recipe() {
        let session = Session::disconnected();
        assert!(!session.is_connected());
        assert!(session.try_client().is_none());
        assert!(!session.can_reconnect());
        assert_eq!(session.generation(), 0);
    }

    #[test]
    fn rebuilds_lost_sessions_and_restarting_edges() {
        assert!(should_rebuild(&Error::SessionExpired));
        for (status, delivery) in [
            (404, Delivery::Rejected),
            (410, Delivery::Rejected),
            (502, Delivery::Unknown),
            (503, Delivery::Rejected),
        ] {
            let error = Error::JsonRpc(
                JsonRpcError::internal_error("transport failure")
                    .with_delivery(delivery, Some(status)),
            );
            assert!(should_rebuild(&error), "HTTP {status}");
        }
    }

    #[test]
    fn a_read_dropped_in_transit_rebuilds_but_a_command_does_not() {
        let dropped = Error::JsonRpc(
            JsonRpcError::internal_error("transport failure")
                .with_delivery(Delivery::Unknown, None),
        );
        assert!(!should_rebuild(&dropped));
        assert!(should_rebuild_for_read(&dropped));

        // An answered or status-bearing failure keeps the stricter rule.
        for (status, delivery) in [
            (Some(500), Delivery::Unknown),
            (Some(429), Delivery::Rejected),
            (None, Delivery::NotSent),
        ] {
            let error = Error::JsonRpc(
                JsonRpcError::internal_error("transport failure").with_delivery(delivery, status),
            );
            assert!(!should_rebuild_for_read(&error), "{status:?} {delivery:?}");
        }
        assert!(!should_rebuild_for_read(&Error::invalid_params(
            "bad input"
        )));
    }

    #[test]
    fn other_transport_failures_and_server_errors_do_not_trigger_rebuilds() {
        // Auth errors and other failures outside the rebuild policy surface directly.
        for (status, delivery) in [
            (None, Delivery::NotSent),
            (Some(401), Delivery::Rejected),
            (Some(429), Delivery::Rejected),
            (Some(500), Delivery::Unknown),
            (Some(504), Delivery::Unknown),
        ] {
            let error = Error::JsonRpc(
                JsonRpcError::internal_error("transport failure").with_delivery(delivery, status),
            );
            assert!(!should_rebuild(&error), "{status:?}");
        }
        // A tool can mention a status without the transport reporting one.
        assert!(!should_rebuild(&Error::JsonRpc(JsonRpcError {
            code: -32000,
            message: "the tool's upstream returned HTTP 503".into(),
            data: Some(serde_json::json!({"httpStatus": 503})),
        })));
        assert!(!should_rebuild(&Error::invalid_params("bad input")));
    }

    #[test]
    fn startup_retry_only_recognizes_not_initialized_server_rejections() {
        let error = |code, message: &str| {
            Error::JsonRpc(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            })
        };
        assert!(is_not_initialized(&error(
            -32600,
            "Send notifications/initialized first"
        )));
        // Right message text, different code.
        assert!(!is_not_initialized(&error(
            -32602,
            "Send notifications/initialized first"
        )));
        // Same code, different message.
        assert!(!is_not_initialized(&error(-32600, "Invalid request")));
        // Session expiry triggers recovery without this startup rejection.
        assert!(!is_not_initialized(&Error::SessionExpired));
    }
}
