//! The `subscribe` / `unsubscribe` / `subscriptions` built-ins work with the
//! active client's tracked resource subscriptions.
//!
//! The protocol side is two RPCs and a notification: `resources/subscribe`
//! asks the server to send `notifications/resources/updated` for a URI, and
//! the REPL prints those inline as they arrive, like progress and log lines.
//! The command and the notification callback both read the client's
//! acknowledged subscriptions. Each target shares a weak reference to its
//! live client so the handler can label updates without owning the transport.

use std::sync::{Arc, RwLock, Weak};

use tower_mcp::client::McpClient;

/// A target's shared lookup for the published client's subscriptions.
/// The weak reference allows the session to take sole ownership at shutdown.
#[derive(Clone, Default)]
pub struct SubscriptionClient(Arc<RwLock<Weak<McpClient>>>);

impl SubscriptionClient {
    /// Point the lookup at the client being published for this target.
    pub fn set(&self, client: &Arc<McpClient>) {
        *self.0.write().unwrap() = Arc::downgrade(client);
    }

    /// Detach the client when the session leaves this target.
    pub fn clear(&self) {
        *self.0.write().unwrap() = Weak::new();
    }

    /// The active subscriptions, in URI order so repeated listings are stable.
    pub fn list(&self) -> Vec<String> {
        let client = self.0.read().unwrap();
        client
            .upgrade()
            .map_or_else(Vec::new, |client| client.subscriptions())
    }

    /// Whether a URI is subscribed. Used to label unsolicited updates,
    /// which can come from a shared session or a server that pushes them
    /// unprompted.
    pub fn contains(&self, uri: &str) -> bool {
        self.list().iter().any(|tracked| tracked == uri)
    }
}
