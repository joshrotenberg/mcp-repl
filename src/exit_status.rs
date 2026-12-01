//! Process exit status classification for one-shot automation.

use std::sync::atomic::{AtomicU8, Ordering};

use tower_mcp::Error;

/// Public process statuses used by `mcp-repl --exec`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ExitStatus {
    /// Every command completed successfully.
    #[default]
    Success = 0,
    /// A search or check-style command completed but found nothing.
    NoMatch = 1,
    /// The invocation or command was invalid locally.
    Usage = 2,
    /// The server rejected a request or a tool reported an error result.
    Server = 3,
    /// The transport or protocol connection failed.
    Transport = 4,
    /// Authentication or authorization failed.
    Auth = 5,
    /// The operator interrupted a command with Ctrl-C.
    Cancelled = 6,
}

impl ExitStatus {
    pub const fn code(self) -> i32 {
        self as i32
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::NoMatch => "no_match",
            Self::Usage => "usage",
            Self::Server => "server",
            Self::Transport => "transport",
            Self::Auth => "auth",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_mcp_error(error: &Error) -> Self {
        if let Some(failure) = crate::host_input::explicit_failure(error) {
            return failure.status;
        }
        // Kept at 4 for scripts written against earlier releases; the JSON
        // envelope's `kind` is what tells it apart from a broken connection.
        if crate::jobs::wait_deadline(error).is_some() {
            return Self::Transport;
        }
        // A status the transport recorded. Credentials are an auth problem; a
        // lost session or a restarting edge is the connection; any other
        // answered status is the server rejecting the request, as it was when
        // these arrived as plain JSON-RPC errors. A failure whose outcome is
        // unknown (a 500 or 504) falls through to the delivery check below.
        if let Some(status) = error.http_status() {
            match status {
                401 | 403 => return Self::Auth,
                404 | 410 | 502 | 503 => return Self::Transport,
                _ if error.delivery() == Some(tower_mcp::error::Delivery::Rejected) => {
                    return Self::Server;
                }
                _ => {}
            }
        }
        match error {
            // Refused locally by the tool policy before anything was sent:
            // the command was invalid here, not rejected by the server, and
            // not a credential problem that a new login would fix.
            Error::ToolCallDenied { .. } => Self::Usage,
            // A reset invalidated a pending policy decision; nothing was
            // sent, and the connection is what changed.
            Error::ToolCallContextChanged => Self::Transport,
            // The handshake's initialized notification failed; its cause
            // decides the class, as it would have on any other request.
            Error::InitializedNotification(cause) => Self::from_mcp_error(cause),
            Error::Transport(message) if looks_like_auth_failure(message) => Self::Auth,
            Error::Transport(_) | Error::SessionExpired | Error::SseEventTooLarge { .. } => {
                Self::Transport
            }
            Error::JsonRpc(reply) if reply.code == -32007 => Self::Auth,
            // A transport failure the client recorded: the request never left
            // or its outcome is unknown. tower-mcp also marks its own protocol
            // refusals `NotSent` (an unsupported method, a malformed request),
            // and those stay server-class errors as before.
            Error::JsonRpc(reply)
                if matches!(
                    error.delivery(),
                    Some(tower_mcp::error::Delivery::NotSent | tower_mcp::error::Delivery::Unknown)
                ) && !matches!(reply.code, -32602..=-32600) =>
            {
                Self::Transport
            }
            Error::JsonRpc(_) | Error::Tool(_) | Error::Internal(_) => Self::Server,
            // A peer supplied data that could not be decoded, so this is a
            // wire/protocol failure rather than a local command syntax error.
            Error::Serialization(_) => Self::Transport,
            _ => Self::Server,
        }
    }
}

static EXIT_STATUS: AtomicU8 = AtomicU8::new(ExitStatus::Success as u8);

/// Remember the most severe outcome across repeated `--exec` commands.
pub fn record(status: ExitStatus) {
    EXIT_STATUS.fetch_max(status as u8, Ordering::Relaxed);
}

pub fn current() -> ExitStatus {
    match EXIT_STATUS.load(Ordering::Relaxed) {
        0 => ExitStatus::Success,
        1 => ExitStatus::NoMatch,
        2 => ExitStatus::Usage,
        3 => ExitStatus::Server,
        4 => ExitStatus::Transport,
        5 => ExitStatus::Auth,
        _ => ExitStatus::Cancelled,
    }
}

fn looks_like_auth_failure(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "http 401",
        "http 403",
        "401 unauthorized",
        "403 forbidden",
        "unauthorized",
        "forbidden",
        "invalid_token",
        "insufficient_scope",
        "authentication",
        "authorization",
        "token provider",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_mcp::error::JsonRpcError;

    #[test]
    fn classifies_protocol_and_auth_failures() {
        assert_eq!(
            ExitStatus::from_mcp_error(&Error::Transport("connection closed".into())),
            ExitStatus::Transport
        );
        assert_eq!(
            ExitStatus::from_mcp_error(&Error::Transport(
                "request failed for http://127.0.0.1:4030".into()
            )),
            ExitStatus::Transport
        );
        assert_eq!(
            ExitStatus::from_mcp_error(&Error::Transport(
                "HTTP 401 Unauthorized from server".into()
            )),
            ExitStatus::Auth
        );
        assert_eq!(
            ExitStatus::from_mcp_error(&Error::JsonRpc(
                JsonRpcError::internal_error("transport failure")
                    .with_delivery(tower_mcp::error::Delivery::Rejected, Some(503))
            )),
            ExitStatus::Transport
        );
        assert_eq!(
            ExitStatus::from_mcp_error(&Error::JsonRpc(JsonRpcError {
                code: -32007,
                message: "insufficient scope".into(),
                data: None,
            })),
            ExitStatus::Auth
        );
        assert_eq!(
            ExitStatus::from_mcp_error(&Error::invalid_params("bad input")),
            ExitStatus::Server
        );
    }

    /// A status the transport recorded decides the class before the error's
    /// variant does, and an answered status that is neither credentials nor a
    /// lost connection stays a server rejection.
    #[test]
    fn classifies_recorded_http_statuses() {
        use tower_mcp::error::Delivery;
        let status = |delivery, status| {
            Error::JsonRpc(
                JsonRpcError::internal_error("transport failure")
                    .with_delivery(delivery, Some(status)),
            )
        };
        assert_eq!(
            ExitStatus::from_mcp_error(&status(Delivery::Rejected, 401)),
            ExitStatus::Auth
        );
        for code in [404, 410, 503] {
            assert_eq!(
                ExitStatus::from_mcp_error(&status(Delivery::Rejected, code)),
                ExitStatus::Transport,
                "{code}"
            );
        }
        assert_eq!(
            ExitStatus::from_mcp_error(&status(Delivery::Unknown, 502)),
            ExitStatus::Transport
        );
        for code in [400, 413, 429] {
            assert_eq!(
                ExitStatus::from_mcp_error(&status(Delivery::Rejected, code)),
                ExitStatus::Server,
                "{code}"
            );
        }
        assert_eq!(
            ExitStatus::from_mcp_error(&status(Delivery::Unknown, 500)),
            ExitStatus::Transport
        );
        // A protocol refusal tower-mcp makes itself is marked NotSent but is
        // still a server-class answer, not a connection failure.
        assert_eq!(
            ExitStatus::from_mcp_error(&Error::JsonRpc(
                JsonRpcError::method_not_found("resources/directory/read")
                    .with_delivery(Delivery::NotSent, None)
            )),
            ExitStatus::Server
        );
        assert_eq!(
            ExitStatus::from_mcp_error(&Error::JsonRpc(
                JsonRpcError::internal_error("connect refused")
                    .with_delivery(Delivery::NotSent, None)
            )),
            ExitStatus::Transport
        );
        // A failed initialized notification is classified by its cause.
        let initialized = |cause| Error::InitializedNotification(Box::new(cause));
        assert_eq!(
            ExitStatus::from_mcp_error(&initialized(status(Delivery::Rejected, 401))),
            ExitStatus::Auth
        );
        assert_eq!(
            ExitStatus::from_mcp_error(&initialized(Error::Transport("HTTP 403 Forbidden".into()))),
            ExitStatus::Auth
        );
        assert_eq!(
            ExitStatus::from_mcp_error(&initialized(Error::Transport("connection closed".into()))),
            ExitStatus::Transport
        );
    }

    /// A policy denial never reached the server, so it must not read as a
    /// server rejection (3) or a credential failure (5).
    #[test]
    fn a_tool_policy_denial_is_a_local_usage_failure() {
        assert_eq!(
            ExitStatus::from_mcp_error(&Error::ToolCallDenied {
                name: "purge".into(),
                // Even a reason mentioning authorization is not an auth
                // failure.
                reason: "authorization: in the deny list (profile work)".into(),
            }),
            ExitStatus::Usage
        );
        assert_eq!(
            ExitStatus::from_mcp_error(&Error::ToolCallContextChanged),
            ExitStatus::Transport
        );
    }
}
