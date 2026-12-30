//! Say why an `--http` connection could not be made.
//!
//! The transport reports a failed connect as "connection failed" and nothing
//! else, because the underlying error can quote URLs it must not echo. That
//! leaves a mistyped host, a server that is down, a blocked proxy and a bad
//! certificate indistinguishable. This module looks from this machine (one
//! name lookup and one TCP connect, both bounded) and names the step that
//! fails. It never sends a request and never prints more than host and port.

use std::time::Duration;

use tokio::net::{TcpStream, lookup_host};
use url::Url;

const PROBE: Duration = Duration::from_secs(3);

/// A hint for a failed connect to `url`, when there is something to add.
pub(crate) async fn for_failure(message: &str, url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    if let Some(hint) = legacy_sse_hint(message, &url) {
        return Some(hint);
    }
    if !(message.contains("connection failed") || message.contains("connection timed out")) {
        return None;
    }
    let host = url.host_str()?.to_owned();
    let port = url.port_or_known_default()?;
    let at = format!("{host}:{port}");
    if let Some(variable) = proxy_variable(&url, |name| std::env::var(name).ok()) {
        return Some(format!(
            "requests to {at} go through the proxy named in {variable}; check that the \
             proxy is reachable and allows this host"
        ));
    }
    let lookup = tokio::time::timeout(PROBE, lookup_host((host.as_str(), port))).await;
    let addresses: Vec<_> = match lookup {
        Err(_) => return Some(format!("looking up the host name `{host}` timed out")),
        Ok(Err(_)) => {
            return Some(format!(
                "the host name `{host}` does not resolve; check the spelling and your network"
            ));
        }
        Ok(Ok(found)) => found.collect(),
    };
    let address = *addresses.first()?;
    Some(
        match tokio::time::timeout(PROBE, TcpStream::connect(address)).await {
            Err(_) => format!(
                "{at} did not answer within {}s; the server may be down or a firewall may be \
                 dropping the connection",
                PROBE.as_secs()
            ),
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => format!(
                "nothing is listening at {at} (connection refused); check the port and that \
                 the server is running"
            ),
            Ok(Err(error)) => format!("could not reach {at}: {}", error.kind()),
            Ok(Ok(_)) if url.scheme() == "https" => format!(
                "{at} accepts connections but the TLS handshake fails; check the server's \
                 certificate (expired, self-signed, or issued for another name), that the \
                 port serves HTTPS, and this machine's clock"
            ),
            Ok(Ok(_)) => format!(
                "{at} accepts connections but closed this one before answering; check that \
                 the port serves plain HTTP"
            ),
        },
    )
}

/// The older HTTP+SSE transport lives at a URL ending in `/sse` and answers a
/// POST there with 404 or 405. This client speaks Streamable HTTP only.
fn legacy_sse_hint(message: &str, url: &Url) -> Option<String> {
    let refused = message.contains("HTTP 404") || message.contains("HTTP 405");
    let sse_path = url.path().trim_end_matches('/').ends_with("/sse");
    (refused && sse_path).then(|| {
        "this URL looks like an HTTP+SSE endpoint, the transport MCP replaced with \
         Streamable HTTP in 2025; mcp-repl speaks Streamable HTTP only. Try the server's \
         Streamable HTTP URL (often the same host with `/mcp`)"
            .to_owned()
    })
}

/// The proxy environment variable that applies to `url`, if any.
fn proxy_variable(url: &Url, env: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    let host = url.host_str()?;
    let set = |name: &str| env(name).is_some_and(|value| !value.trim().is_empty());
    let excluded = ["NO_PROXY", "no_proxy"]
        .iter()
        .filter_map(|name| env(name))
        .flat_map(|list| {
            list.split(',')
                .map(|entry| entry.trim().trim_start_matches('.').to_ascii_lowercase())
                .collect::<Vec<_>>()
        })
        .any(|entry| {
            let host = host.to_ascii_lowercase();
            !entry.is_empty()
                && (entry == "*" || host == entry || host.ends_with(&format!(".{entry}")))
        });
    let loopback = host == "localhost"
        || url.host().is_some_and(|host| match host {
            url::Host::Ipv4(ip) => ip.is_loopback(),
            url::Host::Ipv6(ip) => ip.is_loopback(),
            url::Host::Domain(_) => false,
        });
    if excluded || loopback {
        return None;
    }
    let names: &[&'static str] = if url.scheme() == "https" {
        &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    names.iter().copied().find(|name| set(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn an_sse_url_that_refuses_a_post_gets_the_transport_hint() {
        for message in [
            "server returned HTTP 405 Method Not Allowed (code -32000)",
            "HTTP 404: MCP endpoint not found (code -32000)",
        ] {
            let hint = legacy_sse_hint(message, &url("https://example.test/v1/sse/")).unwrap();
            assert!(hint.contains("Streamable HTTP"), "{hint}");
        }
        assert!(legacy_sse_hint("HTTP 404", &url("https://example.test/mcp")).is_none());
        assert!(legacy_sse_hint("timeout", &url("https://example.test/sse")).is_none());
    }

    #[test]
    fn a_proxy_applies_by_scheme_and_not_to_excluded_or_local_hosts() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        let https = url("https://api.example.test/mcp");
        assert_eq!(
            proxy_variable(&https, env(&[("HTTPS_PROXY", "http://p:1")])),
            Some("HTTPS_PROXY")
        );
        assert_eq!(
            proxy_variable(&https, env(&[("HTTP_PROXY", "http://p:1")])),
            None
        );
        assert_eq!(
            proxy_variable(
                &https,
                env(&[
                    ("HTTPS_PROXY", "http://p:1"),
                    ("NO_PROXY", "x.test, .example.test")
                ])
            ),
            None
        );
        assert_eq!(
            proxy_variable(
                &url("http://127.0.0.1:9/mcp"),
                env(&[("HTTP_PROXY", "http://p:1")])
            ),
            None
        );
        assert_eq!(proxy_variable(&https, env(&[("HTTPS_PROXY", " ")])), None);
    }

    #[tokio::test]
    async fn a_refused_port_is_named() {
        // Bind then drop, so the port is known to be closed.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let hint = for_failure(
            "Transport error: HTTP request failed: connection failed",
            &format!("http://127.0.0.1:{port}/mcp"),
        )
        .await
        .unwrap();
        assert!(hint.contains("connection refused"), "{hint}");
        assert!(hint.contains(&format!("127.0.0.1:{port}")), "{hint}");
    }

    #[tokio::test]
    async fn other_failures_get_no_hint() {
        assert!(
            for_failure("HTTP 401 Unauthorized", "https://example.test/mcp")
                .await
                .is_none()
        );
    }
}
