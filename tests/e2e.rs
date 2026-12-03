//! Black-box coverage for the published `mcp-repl` process boundary.

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

#[cfg(unix)]
#[path = "e2e/host_input.rs"]
mod host_input;

// Each process normally finishes in well under a second, but beta and Windows
// runners can be CPU-starved while the all-target workspace job is active.
// Keep hangs bounded without treating scheduler stalls as product failures.
const CASE_TIMEOUT: Duration = Duration::from_secs(60);
const PYTHON_HARNESS_TIMEOUT: Duration = Duration::from_secs(180);
const BUILD_TIMEOUT: Duration = Duration::from_secs(180);
const SUITE_TIMEOUT: Duration = Duration::from_secs(600);

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .expect("repository root")
}

async fn run(mut command: Command, label: &str, timeout: Duration) -> Output {
    // Capture through files rather than `Child::wait_with_output`. On Windows,
    // a server grandchild can retain an inherited pipe handle after mcp-repl
    // exits, which makes waiting for pipe EOF look like a hung parent process.
    let mut stdout = tempfile::tempfile().expect("create stdout capture");
    let mut stderr = tempfile::tempfile().expect("create stderr capture");
    command
        .stdin(std::process::Stdio::null())
        .stdout(stdout.try_clone().expect("clone stdout capture"))
        .stderr(stderr.try_clone().expect("clone stderr capture"))
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("spawn {label}: {error}"));
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(result) => result.unwrap_or_else(|error| panic!("wait for {label}: {error}")),
        Err(_) => {
            let _ = child.kill().await;
            let stdout = read_capture(&mut stdout, label, "stdout");
            let stderr = read_capture(&mut stderr, label, "stderr");
            panic!(
                "{label} exceeded {timeout:?}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            );
        }
    };
    Output {
        status,
        stdout: read_capture(&mut stdout, label, "stdout"),
        stderr: read_capture(&mut stderr, label, "stderr"),
    }
}

async fn run_with_input(
    mut command: Command,
    input: &str,
    label: &str,
    timeout: Duration,
) -> Output {
    let mut stdout = tempfile::tempfile().expect("create stdout capture");
    let mut stderr = tempfile::tempfile().expect("create stderr capture");
    command
        .stdin(std::process::Stdio::piped())
        .stdout(stdout.try_clone().expect("clone stdout capture"))
        .stderr(stderr.try_clone().expect("clone stderr capture"))
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("spawn {label}: {error}"));
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input.as_bytes())
        .await
        .unwrap_or_else(|error| panic!("write {label} input: {error}"));
    let status = tokio::time::timeout(timeout, child.wait())
        .await
        .unwrap_or_else(|_| panic!("{label} exceeded {timeout:?}"))
        .unwrap_or_else(|error| panic!("wait for {label}: {error}"));
    Output {
        status,
        stdout: read_capture(&mut stdout, label, "stdout"),
        stderr: read_capture(&mut stderr, label, "stderr"),
    }
}

fn read_capture(file: &mut std::fs::File, label: &str, stream: &str) -> Vec<u8> {
    file.rewind()
        .unwrap_or_else(|error| panic!("rewind {label} {stream}: {error}"));
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .unwrap_or_else(|error| panic!("read {label} {stream}: {error}"));
    bytes
}

fn assert_success(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_status(output: &Output, expected: i32, label: &str) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{label} had unexpected status {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn json_lines(output: &Output, label: &str) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .enumerate()
        .map(|(index, line)| {
            serde_json::from_str(line).unwrap_or_else(|error| {
                panic!(
                    "{label} stdout line {} is not JSON: {error}: {line}",
                    index + 1
                )
            })
        })
        .collect()
}

fn test_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    // Every subprocess, including HTTP fixtures and build helpers, must start
    // without a developer's bearer token. Authentication cases explicitly set
    // their own synthetic credentials after this default is applied.
    command.env_remove("MCP_BEARER");
    command
}

#[test]
fn subprocess_commands_drop_ambient_bearers_but_allow_explicit_test_tokens() {
    let mut command = test_command("unused-test-program");
    let bearer = std::ffi::OsStr::new("MCP_BEARER");
    // get_envs inspects only the command's overrides, never the real process
    // environment. A removal marker prevents inheritance at spawn time.
    assert_eq!(
        command.as_std().get_envs().find(|(key, _)| *key == bearer),
        Some((bearer, None))
    );

    command.env("MCP_BEARER", "synthetic-http-test-token");
    assert_eq!(
        command.as_std().get_envs().find(|(key, _)| *key == bearer),
        Some((
            bearer,
            Some(std::ffi::OsStr::new("synthetic-http-test-token"))
        ))
    );
}

async fn build_fixture() -> PathBuf {
    let mut command = test_command(env!("CARGO"));
    command.current_dir(repo_root()).args([
        "build",
        "--quiet",
        "--example",
        "mcp_repl_fixture",
        "--message-format=json-render-diagnostics",
    ]);
    // Coverage and beta jobs may need to compile the repository-only fixture
    // with a distinct target configuration. Keep that budget independent of
    // the much tighter timeout used to detect hung mcp-repl processes.
    let output = run(command, "fixture build", BUILD_TIMEOUT).await;
    assert_success(&output, "fixture build");

    // The outer test runner may select a different target directory (notably
    // cargo-llvm-cov). Cargo's artifact record is authoritative; deriving the
    // fixture path from the integration-test executable only works when both
    // Cargo invocations happen to share a target directory.
    let fixture = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find_map(|message| {
            (message["reason"] == "compiler-artifact"
                && message["target"]["name"] == "mcp_repl_fixture")
                .then(|| message["executable"].as_str().map(PathBuf::from))
                .flatten()
        })
        .expect("Cargo did not report the mcp_repl_fixture executable");
    assert!(
        fixture.is_file(),
        "fixture was not built at {}",
        fixture.display()
    );
    fixture
}

fn repl_command() -> Command {
    let mut command = test_command(env!("CARGO_BIN_EXE_mcp-repl"));
    command.current_dir(repo_root());
    // The suite pins the published process output. A developer's ambient
    // tracing filter must not add framework records to those assertions;
    // individual cases opt back in when logging is what they exercise.
    command.env_remove("RUST_LOG");
    command
}

async fn wait_for_file(path: &Path, label: &str) -> String {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match std::fs::read_to_string(path) {
                Ok(contents) => break contents,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(error) => panic!("read {label}: {error}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
}

async fn wait_for_file_count(path: &Path, minimum: usize, label: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match std::fs::read_to_string(path) {
                Ok(contents)
                    if contents
                        .parse::<usize>()
                        .is_ok_and(|count| count >= minimum) =>
                {
                    break;
                }
                Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(error) => panic!("read {label}: {error}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label} to reach {minimum}"));
}

async fn wait_for_output(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    captured: &mut Vec<u8>,
    expected: &str,
    label: &str,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut chunk = [0u8; 4096];
        loop {
            if String::from_utf8_lossy(captured).contains(expected) {
                break;
            }
            let read = reader
                .read(&mut chunk)
                .await
                .unwrap_or_else(|error| panic!("read {label}: {error}"));
            assert_ne!(
                read,
                0,
                "{label} reached EOF before {expected:?}:\n{}",
                String::from_utf8_lossy(captured)
            );
            captured.extend_from_slice(&chunk[..read]);
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for {expected:?} in {label}:\n{}",
            String::from_utf8_lossy(captured)
        )
    });
}

async fn run_stdio(fixture: &Path, temp: &TempDir, case: &str, repl_args: &[&str]) -> Output {
    let exit_file = temp.path().join(format!("{case}.exit"));
    let mut command = repl_command();
    command
        .args(repl_args)
        .arg(fixture)
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let output = run(command, case, CASE_TIMEOUT).await;
    assert_eq!(
        wait_for_file(&exit_file, "stdio fixture shutdown").await,
        "clean",
        "mcp-repl left its stdio child running"
    );
    output
}

struct HttpFixture {
    child: Option<Child>,
    url: String,
    subscription_file: PathBuf,
    resource_subscriptions_file: PathBuf,
    tool_calls_file: PathBuf,
    /// One raw tool name per `tools/call` attempt the server received at
    /// ingress, before any injected fault, when the logs are enabled.
    tool_call_log: PathBuf,
    /// One raw tool name per `tools/call` request that passed the fixture's
    /// 503 injector, when the logs are enabled.
    tool_call_past_503_log: PathBuf,
    trace_file: PathBuf,
}

/// Lines of a fixture trace printed when a case fails. Enough to cover the
/// requests around a reconnect without burying the panic message.
const FIXTURE_TRACE_TAIL: usize = 200;

#[derive(Clone, Copy)]
enum HttpFailure {
    Once,
    Always,
}

impl HttpFixture {
    async fn start(fixture: &Path, temp: &TempDir) -> Self {
        Self::start_configured(fixture, temp, None, None, None).await
    }

    async fn start_for_switching(fixture: &Path, temp: &TempDir) -> Self {
        Self::start_configured(fixture, temp, None, None, Some("http-switching")).await
    }

    #[cfg(unix)]
    async fn start_with_bearer(fixture: &Path, temp: &TempDir, bearer: &str) -> Self {
        Self::start_configured(fixture, temp, Some(bearer), None, None).await
    }

    async fn start_with_reconnect(fixture: &Path, temp: &TempDir) -> Self {
        Self::start_configured(fixture, temp, None, Some(HttpFailure::Once), None).await
    }

    async fn start_always_unavailable(fixture: &Path, temp: &TempDir) -> Self {
        Self::start_configured(fixture, temp, None, Some(HttpFailure::Always), None).await
    }

    /// A fixture that records the name of every tool call it receives, for
    /// proving that a refused call never reached the server.
    async fn start_logging_tool_calls(
        fixture: &Path,
        temp: &TempDir,
        failure: Option<HttpFailure>,
        label: &str,
    ) -> Self {
        Self::start_with_options(fixture, temp, None, failure, Some(label), true).await
    }

    async fn start_configured(
        fixture: &Path,
        temp: &TempDir,
        bearer: Option<&str>,
        failure: Option<HttpFailure>,
        label: Option<&str>,
    ) -> Self {
        Self::start_with_options(fixture, temp, bearer, failure, label, false).await
    }

    async fn start_with_options(
        fixture: &Path,
        temp: &TempDir,
        bearer: Option<&str>,
        failure: Option<HttpFailure>,
        label: Option<&str>,
        log_tool_calls: bool,
    ) -> Self {
        let label = label.unwrap_or(match (bearer.is_some(), failure) {
            (true, _) => "http-auth",
            (_, Some(HttpFailure::Once)) => "http-reconnect",
            (_, Some(HttpFailure::Always)) => "http-unavailable",
            _ => "http",
        });
        let ready_file = temp.path().join(format!("{label}.ready"));
        let subscription_file = temp.path().join(format!("{label}.subscription"));
        let resource_subscriptions_file =
            temp.path().join(format!("{label}.resource-subscriptions"));
        let tool_calls_file = temp.path().join(format!("{label}.tool-calls"));
        let tool_call_log = temp.path().join(format!("{label}.tool-call-log"));
        let tool_call_past_503_log = temp.path().join(format!("{label}.tool-call-past-503-log"));
        let trace_file = temp.path().join(format!("{label}.trace"));
        let mut command = test_command(fixture);
        command
            .arg("--http")
            .env("MCP_REPL_FIXTURE_READY_FILE", &ready_file)
            .env("MCP_REPL_FIXTURE_SUBSCRIPTION_FILE", &subscription_file)
            .env(
                "MCP_REPL_FIXTURE_RESOURCE_SUBSCRIPTIONS_FILE",
                &resource_subscriptions_file,
            )
            .env("MCP_REPL_FIXTURE_TOOL_CALLS_FILE", &tool_calls_file)
            .env("MCP_REPL_FIXTURE_TRACE_FILE", &trace_file)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        if let Some(bearer) = bearer {
            command.env("MCP_REPL_FIXTURE_EXPECT_BEARER", bearer);
        }
        if log_tool_calls {
            command
                .env("MCP_REPL_FIXTURE_TOOL_CALL_LOG_FILE", &tool_call_log)
                .env(
                    "MCP_REPL_FIXTURE_TOOL_CALL_PAST_503_LOG_FILE",
                    &tool_call_past_503_log,
                );
        }
        match failure {
            Some(HttpFailure::Once) => {
                command.env(
                    "MCP_REPL_FIXTURE_HTTP_503_ONCE_FILE",
                    temp.path().join(format!("{label}.triggered")),
                );
            }
            Some(HttpFailure::Always) => {
                command.env("MCP_REPL_FIXTURE_HTTP_503_ALWAYS", "1");
            }
            None => {}
        }
        let child = command.spawn().expect("spawn HTTP fixture");
        let url = wait_for_file(&ready_file, "HTTP fixture readiness").await;
        Self {
            child: Some(child),
            url,
            subscription_file,
            resource_subscriptions_file,
            tool_calls_file,
            tool_call_log,
            tool_call_past_503_log,
            trace_file,
        }
    }

    async fn shutdown(mut self) {
        let mut child = self.child.take().expect("HTTP fixture child");
        child.start_kill().expect("stop HTTP fixture");
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("HTTP fixture did not exit")
            .expect("wait for HTTP fixture");
    }
}

#[cfg(unix)]
fn inherited_bearer_pipe(contents: &[u8]) -> OwnedFd {
    let mut descriptors = [0; 2];
    // SAFETY: `pipe` initializes both descriptors on success. Each is
    // immediately transferred into one owning standard-library type.
    assert_eq!(unsafe { libc::pipe(descriptors.as_mut_ptr()) }, 0);
    let reader = unsafe { OwnedFd::from_raw_fd(descriptors[0]) };
    let mut writer = unsafe { std::fs::File::from_raw_fd(descriptors[1]) };
    writer.write_all(contents).expect("write bearer pipe");
    drop(writer);
    reader
}

#[cfg(unix)]
fn inherited_bearer_file(contents: &[u8]) -> std::fs::File {
    let mut file = tempfile::tempfile().expect("create bearer descriptor file");
    file.write_all(contents)
        .expect("write bearer descriptor file");
    file.rewind().expect("rewind bearer descriptor file");
    let descriptor = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    assert!(flags >= 0, "read bearer descriptor flags");
    assert_eq!(
        unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags & !libc::FD_CLOEXEC) },
        0,
        "make bearer descriptor inheritable"
    );
    file
}

#[cfg(unix)]
async fn assert_bearer_fd_usage_error(descriptor: i32, expected: &str, label: &str) {
    let descriptor = descriptor.to_string();
    let mut command = repl_command();
    command
        .args([
            "--json",
            "--bearer-fd",
            &descriptor,
            "--exec",
            "tools",
            "--http",
            "http://127.0.0.1:9/",
        ])
        .env_remove("MCP_BEARER");
    let output = run(command, label, CASE_TIMEOUT).await;
    assert_status(&output, 2, label);
    let values = json_lines(&output, label);
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["kind"], "usage");
    let error = values[0]["error"].as_str().unwrap();
    assert!(error.contains(expected), "{label}: {error}");
    assert!(
        !error.contains("HTTP request failed"),
        "{label} connected: {error}"
    );
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.start_kill();
        }
        // A failing case unwinds through every live fixture. Print the
        // server's side of the exchange so a CI failure that does not
        // reproduce locally still shows whether each request arrived and how
        // long the fixture took to answer it.
        if std::thread::panicking() {
            let trace = std::fs::read_to_string(&self.trace_file).unwrap_or_else(|error| {
                format!("(no trace at {}: {error})", self.trace_file.display())
            });
            let lines: Vec<&str> = trace.lines().collect();
            let tail = &lines[lines.len().saturating_sub(FIXTURE_TRACE_TAIL)..];
            eprintln!(
                "--- HTTP fixture trace {} (last {} of {} lines) ---\n{}\n--- end fixture trace ---",
                self.url,
                tail.len(),
                lines.len(),
                tail.join("\n")
            );
        }
    }
}

/// Drop one HTTP request before it reaches the fixture, then proxy normally.
struct DropFirstRequestProxy {
    url: String,
    accepted: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

/// An immediate reset is the behavior this fault injector needs. Tokio
/// deprecates linger because a nonzero timeout can block on drop; zero does
/// not wait, and this socket carries test traffic only.
#[allow(deprecated)]
fn reset_on_drop(stream: &tokio::net::TcpStream) {
    stream
        .set_linger(Some(Duration::ZERO))
        .expect("reset proxy connection");
}

impl DropFirstRequestProxy {
    async fn start(upstream_url: &str) -> Self {
        Self::start_dropping(upstream_url, None).await
    }

    /// Use with `Connection: close` so each request starts on a fresh socket.
    async fn start_dropping(upstream_url: &str, method: Option<&'static str>) -> Self {
        let upstream = upstream_url
            .strip_prefix("http://")
            .and_then(|address| address.strip_suffix('/'))
            .expect("fixture URL shape")
            .to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind drop-first-request proxy");
        let url = format!(
            "http://{}/",
            listener
                .local_addr()
                .expect("drop-first-request proxy address")
        );
        let accepted = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let accepted_task = accepted.clone();
        let dropped_task = dropped.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut downstream, _)) = listener.accept().await else {
                    break;
                };
                let connection = accepted_task.fetch_add(1, Ordering::SeqCst);
                if method.is_none() && connection == 0 {
                    // Wait until the HTTP request has reached the proxy, then
                    // reset the socket without opening an upstream connection.
                    let mut byte = [0u8; 1];
                    if downstream.peek(&mut byte).await.is_ok_and(|read| read > 0) {
                        reset_on_drop(&downstream);
                        dropped_task.fetch_add(1, Ordering::SeqCst);
                    }
                    continue;
                }
                let upstream = upstream.clone();
                let dropped = dropped_task.clone();
                tokio::spawn(async move {
                    let mut prefix = Vec::new();
                    if let Some(method) = method
                        && dropped.load(Ordering::SeqCst) == 0
                    {
                        let Ok(matches) =
                            read_proxy_request(&mut downstream, &mut prefix, method).await
                        else {
                            return;
                        };
                        if matches
                            && dropped
                                .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                                .is_ok()
                        {
                            reset_on_drop(&downstream);
                            return;
                        }
                    }
                    let Ok(mut upstream) = tokio::net::TcpStream::connect(upstream).await else {
                        return;
                    };
                    if upstream.write_all(&prefix).await.is_err() {
                        return;
                    }
                    let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
                });
            }
        });
        Self {
            url,
            accepted,
            dropped,
            task,
        }
    }

    async fn shutdown(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

async fn read_proxy_request(
    stream: &mut tokio::net::TcpStream,
    prefix: &mut Vec<u8>,
    method: &str,
) -> std::io::Result<bool> {
    let mut chunk = [0; 1024];
    while prefix.len() < 16 * 1024 {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        prefix.extend_from_slice(&chunk[..read]);
        if let Some(end) = prefix.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&prefix[..end]);
            return Ok(headers.lines().any(|line| {
                line.split_once(':').is_some_and(|(name, value)| {
                    name.eq_ignore_ascii_case("mcp-method") && value.trim() == method
                })
            }));
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "incomplete proxy request headers",
    ))
}

async fn run_http(url: &str, case: &str, repl_args: &[&str]) -> Output {
    let mut command = repl_command();
    command.args(repl_args).args(["--http", url]);
    run(command, case, CASE_TIMEOUT).await
}

/// `run_http` with the client's transport debug log on stderr.
///
/// For the reconnect cases, whose rare macOS CI failures have not reproduced
/// locally: a failure's panic message then carries the client's request
/// timeline next to the fixture trace. Use it only where the case asserts
/// what stderr contains, not that it is empty or exact.
async fn run_http_traced(url: &str, case: &str, repl_args: &[&str]) -> Output {
    run(traced_http_repl_command(url, repl_args), case, CASE_TIMEOUT).await
}

fn traced_http_repl_command(url: &str, repl_args: &[&str]) -> Command {
    let mut command = repl_command();
    command
        .args(repl_args)
        .args(["--http", url])
        .env("RUST_LOG", "tower_mcp=debug,mcp_repl=debug");
    command
}

async fn auth_failure_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind auth failure server");
    let url = format!(
        "http://{}/",
        listener.local_addr().expect("auth server address")
    );
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0_u8; 8 * 1024];
                let _ = stream.read(&mut request).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\n\
                          Content-Length: 0\r\n\
                          WWW-Authenticate: Bearer\r\n\
                          Connection: close\r\n\r\n",
                    )
                    .await;
            });
        }
    });
    (url, task)
}

async fn exercise_json_contract(fixture: &Path, temp: &TempDir) {
    // Keep one round trip after `announce` so the asynchronous notification
    // handler drains before the one-shot process exits, including on Windows.
    let multiple = run_stdio(
        fixture,
        temp,
        "json-multiple",
        &[
            "--json",
            "--verbose",
            "--trace",
            "--exec",
            "tools",
            "--exec",
            "announce",
            "--exec",
            "add a=20 b=22",
        ],
    )
    .await;
    assert_success(&multiple, "multiple JSON commands");
    let values = json_lines(&multiple, "multiple JSON commands");
    assert_eq!(values.len(), 3, "one JSON line must be emitted per command");
    assert!(
        values[0].is_array(),
        "tools returns the raw MCP list: {values:?}"
    );
    assert_eq!(
        values[1].pointer("/content/0/text"),
        Some(&serde_json::json!("announced"))
    );
    assert_eq!(
        values[2].pointer("/content/0/text"),
        Some(&serde_json::json!("42"))
    );
    assert!(
        !String::from_utf8_lossy(&multiple.stdout).contains("connected:"),
        "--verbose must not contaminate JSON stdout"
    );
    let stderr = String::from_utf8_lossy(&multiple.stderr);
    assert!(stderr.contains("fixture announcement"), "{stderr}");
    assert!(
        stderr.contains("tools/list"),
        "wire tracing stayed off: {stderr}"
    );

    let no_match = run_stdio(
        fixture,
        temp,
        "json-no-match",
        &["--json", "--exec", "find definitely-not-on-the-surface"],
    )
    .await;
    assert_status(&no_match, 1, "no-match outcome");
    assert_eq!(
        json_lines(&no_match, "no-match outcome"),
        [serde_json::json!([])]
    );

    let continued = run_stdio(
        fixture,
        temp,
        "json-continued",
        &[
            "--json",
            "--exec",
            "no_such_command",
            "--exec",
            "add a=20 b=22",
        ],
    )
    .await;
    assert_status(&continued, 2, "usage error");
    let values = json_lines(&continued, "continued JSON commands");
    assert_eq!(values.len(), 2, "later commands must run after a failure");
    assert_eq!(values[0]["kind"], "usage");
    assert_eq!(values[0]["exitStatus"], 2);
    assert_eq!(
        values[1].pointer("/content/0/text"),
        Some(&serde_json::json!("42"))
    );

    let server_error = run_stdio(
        fixture,
        temp,
        "json-server-error",
        &["--json", "--exec", "fail"],
    )
    .await;
    assert_status(&server_error, 3, "tool error");
    let values = json_lines(&server_error, "tool error");
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["isError"], true);

    let unavailable = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("reserve unavailable endpoint");
    let unavailable_url = format!(
        "http://{}/",
        unavailable.local_addr().expect("unavailable address")
    );
    drop(unavailable);
    let transport_error = run_http(
        &unavailable_url,
        "JSON transport error",
        &["--json", "--exec", "tools"],
    )
    .await;
    assert_status(&transport_error, 4, "transport error");
    let values = json_lines(&transport_error, "transport error");
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["kind"], "transport");

    let (auth_url, auth_server) = auth_failure_server().await;
    let auth_error = run_http(&auth_url, "JSON auth error", &["--json", "--exec", "tools"]).await;
    auth_server.abort();
    assert_status(&auth_error, 5, "authentication error");
    let values = json_lines(&auth_error, "authentication error");
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["kind"], "auth");
}

async fn exercise_imported_stdio_config(fixture: &Path, temp: &TempDir) {
    let workspace = temp.path().join("import-workspace");
    let cwd = workspace.join("work");
    std::fs::create_dir_all(&cwd).expect("create imported fixture cwd");
    let config = workspace.join(".mcp.json");
    std::fs::write(
        &config,
        serde_json::json!({
            "mcpServers": {
                "fixture": {
                    "command": fixture,
                    "env": {
                        "MCP_REPL_IMPORTED_VALUE": "${env:MCP_REPL_HOST_VALUE}"
                    },
                    "cwd": "${workspaceFolder}/work"
                }
            }
        })
        .to_string(),
    )
    .expect("write imported stdio config");
    let exit_file = temp.path().join("import-stdio.exit");
    let selector = format!("{}:fixture", config.display());

    // An imported entry names a command to execute, so a session with nobody
    // to ask refuses instead of spawning it.
    let mut unapproved = repl_command();
    unapproved
        .args(["--json", "--exec", "process_info", &selector])
        .env("MCP_REPL_HOST_VALUE", "from-host");
    let refused = run(unapproved, "unapproved imported stdio config", CASE_TIMEOUT).await;
    assert_status(&refused, 2, "unapproved imported stdio config");
    let refusal = json_lines(&refused, "unapproved imported stdio config");
    assert_eq!(refusal.len(), 1);
    assert_eq!(refusal[0]["kind"], "usage");
    let message = refusal[0]["error"]
        .as_str()
        .expect("refusal carries a message");
    assert!(
        message.contains("--trust-import"),
        "the refusal must say how to proceed, got: {message}"
    );

    let mut command = repl_command();
    command
        .args([
            "--json",
            "--trust-import",
            "--exec",
            "process_info",
            &selector,
        ])
        .env("MCP_REPL_HOST_VALUE", "from-host")
        // An HTTP credential in the environment must not be handed to a
        // spawned child.
        .env("MCP_BEARER", "http-only-secret")
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let output = run(command, "imported stdio config", CASE_TIMEOUT).await;
    assert_success(&output, "imported stdio config");
    assert_eq!(
        wait_for_file(&exit_file, "imported stdio fixture shutdown").await,
        "clean"
    );
    let values = json_lines(&output, "imported stdio config");
    assert_eq!(values.len(), 1);
    let process: serde_json::Value = serde_json::from_str(
        values[0]
            .pointer("/content/0/text")
            .and_then(serde_json::Value::as_str)
            .expect("process_info text result"),
    )
    .expect("process_info JSON");
    assert_eq!(process["imported"], "from-host");
    assert_eq!(
        process["bearer"],
        serde_json::Value::Null,
        "MCP_BEARER must not reach a spawned stdio child"
    );
    assert_eq!(
        PathBuf::from(process["cwd"].as_str().expect("process cwd"))
            .canonicalize()
            .expect("canonical process cwd"),
        cwd.canonicalize().expect("canonical expected cwd")
    );

    // The same selector under `RUST_LOG`. Which file and entry a selector
    // resolved to, and which approval let the spawn happen, are decisions
    // that never become a frame, so `wire on` cannot answer them.
    let mut logged = repl_command();
    logged
        .args([
            "--json",
            "--trust-import",
            "--exec",
            "process_info",
            &selector,
        ])
        .env("MCP_REPL_HOST_VALUE", "from-host")
        .env("RUST_LOG", "mcp_repl=debug")
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let logged = run(logged, "imported stdio config with logging", CASE_TIMEOUT).await;
    assert_success(&logged, "imported stdio config with logging");
    let records = String::from_utf8_lossy(&logged.stderr);
    assert!(
        records.contains("resolved a client config entry") && records.contains("entry=fixture"),
        "the records name the entry a selector resolved to:\n{records}"
    );
    assert!(
        records.contains("import approved by --trust-import"),
        "and which approval let the spawn happen:\n{records}"
    );

    // stdout is the data stream either way: records go to stderr, so the
    // NDJSON contract survives having logging on.
    let values = json_lines(&logged, "imported stdio config with logging");
    assert_eq!(values.len(), 1, "one value per command, with logging on");

    // And none of it appears without being asked for.
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("resolved a client config entry"),
        "the default level stays quiet:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn exercise_surface(fixture: &Path, temp: &TempDir) {
    for (protocol, version) in [("stable", "2025-11-25"), ("2026-07-28", "2026-07-28")] {
        let label = format!("surface-{protocol}");
        let output = run_stdio(
            fixture,
            temp,
            &label,
            &[
                "--json",
                "--protocol",
                protocol,
                "-e",
                "surface",
                "-e",
                "info",
                "-e",
                "tools",
                "-e",
                "prompts",
                "-e",
                "resources",
                "-e",
                "templates",
            ],
        )
        .await;
        assert_success(&output, &label);
        let values = json_lines(&output, &label);
        assert_eq!(values.len(), 6);
        let surface = &values[0];
        assert_eq!(surface.as_object().unwrap().len(), 7);
        assert_eq!(surface["mcpRepl"], "surface/v1");
        let timestamp = surface["fetchedAt"].as_str().unwrap();
        assert_eq!(timestamp.len(), 20, "{timestamp}");
        assert!(timestamp.ends_with('Z'), "{timestamp}");
        let server = &surface["server"];
        assert_eq!(server.as_object().unwrap().len(), 4);
        assert_eq!(server["protocolVersion"], version);
        assert_eq!(server["serverInfo"]["name"], "mcp-repl-fixture");
        for field in [
            "protocolVersion",
            "serverInfo",
            "capabilities",
            "instructions",
        ] {
            assert_eq!(server.get(field), values[1].get(field));
            assert!(server.get(field).is_some(), "{field}");
        }
        for (kind, listing) in ["tools", "prompts", "resources", "templates"]
            .into_iter()
            .zip(&values[2..])
        {
            assert!(listing.is_array(), "{kind}");
            assert_eq!(&surface[kind], listing, "{kind}");
        }
    }

    let label = "generated paginated surface";
    let mut command = repl_command();
    command.args(["--demo", "--json", "surface"]);
    let output = run(command, label, CASE_TIMEOUT).await;
    assert_success(&output, label);
    let surface: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let tools = surface["tools"].as_array().unwrap();
    assert!(tools.len() > 4, "the demo serves four tools per page");
    assert!(tools.iter().any(|tool| tool["name"] == "toggle_extra"));
    let convert = tools.iter().find(|tool| tool["name"] == "convert").unwrap();
    assert!(convert["inputSchema"].is_object());
    assert!(convert["annotations"].is_object());

    let label = "generated brief surface with tool policy";
    let mut command = repl_command();
    command.args([
        "--demo",
        "--json",
        "--deny-tool",
        "echo",
        "surface",
        "--brief",
    ]);
    let output = run(command, label, CASE_TIMEOUT).await;
    assert_success(&output, label);
    let brief: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("1 tool hidden: calls are denied by tool policy; `tools --all` lists them")
    );
    let brief_tools = brief["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "echo"));
    assert_eq!(brief_tools.len(), tools.len() - 1);
    assert!(brief_tools.iter().all(|tool| tool["name"] != "echo"));
    let convert = brief_tools
        .iter()
        .find(|tool| tool["name"] == "convert")
        .unwrap();
    assert!(convert["description"].is_string());
    assert!(convert.get("inputSchema").is_none());
    assert!(convert.get("outputSchema").is_none());
    assert!(convert.get("annotations").is_none());
    assert!(brief["prompts"][0].get("arguments").is_none());
    assert!(brief["resources"][0]["uri"].is_string());
    assert!(brief["templates"][0]["uriTemplate"].is_string());

    let label = "surface counts and path selection";
    let mut command = repl_command();
    command.args([
        "--demo",
        "-e",
        "surface",
        "-e",
        "surface | .server.serverInfo.name",
    ]);
    let output = run(command, label, CASE_TIMEOUT).await;
    assert_success(&output, label);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "{} tools, 1 prompt, 2 resources, 1 template\nmcp-repl-demo\n",
            tools.len()
        )
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Run with --json, or capture it (s = surface), to get the definitions.")
    );
}

async fn exercise_schema_contracts(fixture: &Path, temp: &TempDir) {
    let snapshot_path = temp.path().join("add.schema.json");
    let snapshot_command = format!("snapshot add '{}'", snapshot_path.display());
    let exported = run_stdio(
        fixture,
        temp,
        "schema-export",
        &["--json", "--exec", &snapshot_command],
    )
    .await;
    assert_success(&exported, "schema snapshot export");
    let snapshot: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&snapshot_path).expect("read exported schema snapshot"),
    )
    .expect("exported schema snapshot JSON");
    assert_eq!(snapshot["formatVersion"], 1);
    assert_eq!(snapshot["kind"], "tool");
    assert_eq!(snapshot["name"], "add");

    let validate_command = format!("validate '{}' strict", snapshot_path.display());
    let validated = run_stdio(
        fixture,
        temp,
        "schema-validate",
        &["--json", "--exec", &validate_command],
    )
    .await;
    assert_success(&validated, "strict schema validation");
    let values = json_lines(&validated, "strict schema validation");
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["compatible"], true);
    assert_eq!(values[0]["mode"], "strict");

    let mut incompatible = snapshot;
    incompatible["inputSchema"]["properties"]["a"]["type"] = serde_json::json!("string");
    std::fs::write(
        &snapshot_path,
        serde_json::to_string_pretty(&incompatible).unwrap(),
    )
    .expect("write incompatible schema snapshot");
    let snapshot_path = snapshot_path.to_string_lossy().into_owned();
    let blocked = run_stdio(
        fixture,
        temp,
        "schema-preflight",
        &[
            "--json",
            "--schema-contract",
            &snapshot_path,
            "--exec",
            "add a=20 b=22",
        ],
    )
    .await;
    assert_status(&blocked, 1, "incompatible schema preflight");
    let values = json_lines(&blocked, "incompatible schema preflight");
    assert_eq!(values.len(), 1, "the blocked tool must not emit a result");
    assert_eq!(values[0]["compatible"], false);
    assert!(
        values[0]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "schema_retyped")
    );

    let human_validate = format!("validate '{}' compatible", snapshot_path);
    let explained = run_stdio(
        fixture,
        temp,
        "schema-human-report",
        &["--exec", &human_validate],
    )
    .await;
    assert_status(&explained, 1, "human schema validation");
    let stdout = String::from_utf8_lossy(&explained.stdout);
    assert!(stdout.contains("incompatible"), "{stdout}");
    assert!(stdout.contains("schema_retyped"), "{stdout}");
    assert!(
        stdout.contains("$.inputSchema.properties.a.type"),
        "{stdout}"
    );

    let prompt_path = temp.path().join("greet.schema.json");
    let snapshot_prompt = format!("snapshot prompt:greet '{}'", prompt_path.display());
    let exported = run_stdio(
        fixture,
        temp,
        "prompt-schema-export",
        &["--json", "--exec", &snapshot_prompt],
    )
    .await;
    assert_success(&exported, "prompt schema snapshot export");
    let mut prompt_snapshot: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&prompt_path).expect("read prompt schema snapshot"),
    )
    .expect("prompt schema snapshot JSON");
    prompt_snapshot["arguments"][0]["required"] = serde_json::json!(false);
    std::fs::write(
        &prompt_path,
        serde_json::to_string_pretty(&prompt_snapshot).unwrap(),
    )
    .expect("write incompatible prompt snapshot");
    let prompt_path = prompt_path.to_string_lossy().into_owned();
    let blocked = run_stdio(
        fixture,
        temp,
        "prompt-schema-preflight",
        &[
            "--json",
            "--schema-contract",
            &prompt_path,
            "--exec",
            "prompt greet name=Ada",
        ],
    )
    .await;
    assert_status(&blocked, 1, "incompatible prompt schema preflight");
    let values = json_lines(&blocked, "incompatible prompt schema preflight");
    assert_eq!(values.len(), 1, "the blocked prompt must not emit a result");
    assert!(
        values[0]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "argument_newly_required")
    );
}

async fn exercise_imported_http_config(http: &HttpFixture, temp: &TempDir) {
    let config = temp.path().join("vscode-mcp.json");
    std::fs::write(
        &config,
        serde_json::json!({
            "servers": {
                "fixture": {
                    "type": "http",
                    "url": "http://127.0.0.1:1/",
                    "headers": {"Authorization": "Bearer ${env:IMPORTED_HTTP_TOKEN}"}
                }
            }
        })
        .to_string(),
    )
    .expect("write imported HTTP config");
    let selector = format!("{}:fixture", config.display());
    let mut command = repl_command();
    command
        .args([
            "--json",
            "--exec",
            "add a=20 b=22",
            "--http",
            &http.url,
            &selector,
        ])
        .env("IMPORTED_HTTP_TOKEN", "do-not-print-this-token");
    let refused = run(command, "unapproved imported HTTP config", CASE_TIMEOUT).await;
    assert_status(&refused, 2, "unapproved imported HTTP config");
    let refusal = json_lines(&refused, "unapproved imported HTTP config");
    assert_eq!(refusal.len(), 1);
    assert_eq!(refusal[0]["kind"], "usage");
    assert!(
        refusal[0]["error"]
            .as_str()
            .is_some_and(|message| message.contains("--trust-import"))
    );
    assert!(!String::from_utf8_lossy(&refused.stderr).contains("do-not-print-this-token"));

    let mut command = repl_command();
    command
        .args([
            "--json",
            "--exec",
            "add a=20 b=22",
            "--trust-import",
            "--http",
            &http.url,
            &selector,
        ])
        .env("IMPORTED_HTTP_TOKEN", "do-not-print-this-token");
    let output = run(command, "imported HTTP config", CASE_TIMEOUT).await;
    assert_success(&output, "imported HTTP config");
    let values = json_lines(&output, "imported HTTP config");
    assert_eq!(values.len(), 1);
    assert_eq!(
        values[0].pointer("/content/0/text"),
        Some(&serde_json::json!("42"))
    );
}

async fn exercise_listing_descriptions(fixture: &Path, temp: &TempDir) {
    let description = "\n  Add two integers  \n\nThe arguments a and b are required.";
    let query = "find --tools arguments a and b are required";
    let text = run_stdio(
        fixture,
        temp,
        "listing-descriptions-text",
        &[
            "--verbose",
            "--color",
            "never",
            "-e",
            "tools",
            "-e",
            "help",
            "-e",
            query,
            "-e",
            "describe add",
        ],
    )
    .await;
    assert_success(&text, "text listing descriptions");
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert_eq!(
        stdout
            .lines()
            .filter(|line| {
                line.trim_start()
                    .split_once(' ')
                    .is_some_and(|(name, text)| name == "add" && text.trim() == "Add two integers")
            })
            .count(),
        4,
        "startup, tools, help, and find should each show one line: {stdout}"
    );
    assert!(
        stdout.contains(&format!("tool add  {description}")),
        "{stdout}"
    );
    assert_eq!(
        stdout
            .matches("The arguments a and b are required.")
            .count(),
        1
    );

    let json = run_stdio(
        fixture,
        temp,
        "listing-descriptions-json",
        &[
            "--json",
            "-e",
            "tools",
            "-e",
            "tools --brief",
            "-e",
            query,
            "-e",
            &format!("found = {query}"),
            "-e",
            "vars",
        ],
    )
    .await;
    assert_success(&json, "JSON listing descriptions");
    let values = json_lines(&json, "JSON listing descriptions");
    assert_eq!(values.len(), 5);
    for listing in &values[..4] {
        let tool = listing
            .as_array()
            .expect("listing array")
            .iter()
            .find(|tool| tool["name"] == "add")
            .expect("add in listing");
        assert_eq!(tool["description"], description);
    }
    assert_eq!(values[4]["found"], values[2]);
}

/// `last` ran after a refused prompt call: it must show an earlier request,
/// proving it had something to show, and that request must not be the
/// refused `prompts/get`.
fn assert_nothing_sent_after(last: &serde_json::Value, output: &Output, label: &str) {
    let method = last
        .pointer("/request/method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("{label}: `last` shows no request: {last:#}"));
    assert_ne!(
        method, "prompts/get",
        "{label}: nothing may be sent: {last:#}"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("prompts/get"),
        "{label}: nothing may be sent: {last:#}"
    );
}

async fn exercise_stdio(fixture: &Path, temp: &TempDir) {
    let malformed_filter = run_stdio(
        fixture,
        temp,
        "malformed result filter",
        &["--json", "--exec", "add a=20 b=22 | content["],
    )
    .await;
    assert_status(&malformed_filter, 2, "malformed result filter");
    let values = json_lines(&malformed_filter, "malformed result filter");
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["kind"], "usage");
    assert!(
        values[0]["error"]
            .as_str()
            .is_some_and(|message| message.contains("invalid path"))
    );

    let malformed = run_stdio(
        fixture,
        temp,
        "malformed direct tool arguments",
        &["--json", "--exec", "add forgot-the-equals"],
    )
    .await;
    assert_status(&malformed, 2, "malformed direct tool arguments");
    let values = json_lines(&malformed, "malformed direct tool arguments");
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["kind"], "usage");
    assert!(
        values[0]["error"]
            .as_str()
            .is_some_and(|message| message.contains("key=value"))
    );

    // A prompt call is held to the prompt's declared arguments before it is
    // sent, as the generated CLI is. The `last` that follows shows whether a
    // `prompts/get` reached the wire: it must not have.
    let label = "missing required prompt argument";
    let missing = run_stdio(
        fixture,
        temp,
        label,
        &["--json", "--exec", "prompt greet", "--exec", "last"],
    )
    .await;
    assert_status(&missing, 2, label);
    let values = json_lines(&missing, label);
    assert_eq!(values.len(), 2, "{label}: {values:#?}");
    assert_eq!(values[0]["kind"], "usage", "{values:#?}");
    assert_eq!(
        values[0]["error"],
        r#"prompt "greet" is missing required argument "name""#
    );
    assert_nothing_sent_after(&values[1], &missing, label);

    // `name` is supplied, so only the undeclared `nme` can fail the call.
    let label = "unknown prompt argument";
    let unknown = run_stdio(
        fixture,
        temp,
        label,
        &[
            "--json",
            "--exec",
            "prompt greet name=Ada nme=Ada",
            "--exec",
            "last",
        ],
    )
    .await;
    assert_status(&unknown, 2, label);
    let values = json_lines(&unknown, label);
    assert_eq!(values.len(), 2, "{label}: {values:#?}");
    assert_eq!(values[0]["kind"], "usage", "{values:#?}");
    assert_eq!(
        values[0]["error"],
        r#"prompt "greet" has no argument "nme""#
    );
    assert_eq!(values[0]["didYouMean"], "name");
    assert_nothing_sent_after(&values[1], &unknown, label);

    let stable = run_stdio(
        fixture,
        temp,
        "stable-stdio",
        &[
            "--protocol",
            "stable",
            "--verbose",
            "--exec",
            "add a=20 b=22",
        ],
    )
    .await;
    assert_success(&stable, "stable stdio");
    let stdout = String::from_utf8_lossy(&stable.stdout);
    let stderr = String::from_utf8_lossy(&stable.stderr);
    assert!(stdout.contains("protocol 2025-11-25"), "{stdout}");
    assert!(stdout.contains("42"), "{stdout}");
    assert!(stderr.contains("mcp-repl fixture ready"), "{stderr}");

    let final_ = run_stdio(
        fixture,
        temp,
        "final-stdio",
        &[
            "--protocol",
            "2026-07-28",
            "--verbose",
            "--exec",
            "add a=20 b=22",
            "--exec",
            "prompt greet name=Ada",
            "--exec",
            "read fixture://guide",
        ],
    )
    .await;
    assert_success(&final_, "final stdio");
    let stdout = String::from_utf8_lossy(&final_.stdout);
    assert!(stdout.contains("protocol 2026-07-28"), "{stdout}");
    assert!(stdout.contains("42"), "{stdout}");
    assert!(stdout.contains("Please greet Ada warmly."), "{stdout}");
    assert!(stdout.contains("fixture resource body"), "{stdout}");

    let error = run_stdio(
        fixture,
        temp,
        "json-error",
        &["--json", "--exec", "no_such_command"],
    )
    .await;
    assert!(!error.status.success(), "unknown command should fail");
    let stdout = String::from_utf8_lossy(&error.stdout);
    let stderr = String::from_utf8_lossy(&error.stderr);
    assert!(stdout.contains("\"error\""), "{stdout}");
    assert!(!stdout.contains("fixture ready"), "{stdout}");
    assert!(stderr.contains("mcp-repl fixture ready"), "{stderr}");
}

async fn exercise_colliding_tool_names(fixture: &Path, temp: &TempDir) {
    let ambiguous = run_stdio(
        fixture,
        temp,
        "ambiguous-tool-name",
        &["--json", "--exec", "wait a=20 b=22"],
    )
    .await;
    assert_status(&ambiguous, 2, "ambiguous tool name");
    let values = json_lines(&ambiguous, "ambiguous tool name");
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["kind"], "usage");
    let message = values[0]["error"].as_str().unwrap_or_default();
    assert!(message.contains("tool wait"), "{message}");
    assert!(message.contains("builtin wait"), "{message}");
    assert!(!message.contains("no tasks"), "the built-in ran: {message}");

    let explicit_tools = run_stdio(
        fixture,
        temp,
        "explicit-tool-names",
        &[
            "--json",
            "--exec",
            "tool wait a=20 b=22",
            "--exec",
            "tool tool",
            "--exec",
            "tool builtin",
        ],
    )
    .await;
    assert_success(&explicit_tools, "explicit tool names");
    let values = json_lines(&explicit_tools, "explicit tool names");
    assert_eq!(
        values[0].pointer("/content/0/text"),
        Some(&serde_json::json!("server wait: 42"))
    );
    assert_eq!(
        values[1].pointer("/content/0/text"),
        Some(&serde_json::json!("server tool: tool"))
    );
    assert_eq!(
        values[2].pointer("/content/0/text"),
        Some(&serde_json::json!("server tool: builtin"))
    );

    let wrong_namespaces = run_stdio(
        fixture,
        temp,
        "wrong-command-namespaces",
        &[
            "--json",
            "--exec",
            "tool jobs",
            "--exec",
            "builtin add a=20 b=22",
        ],
    )
    .await;
    assert_status(&wrong_namespaces, 1, "wrong command namespaces");
    let values = json_lines(&wrong_namespaces, "wrong command namespaces");
    assert!(values[0]["error"].as_str().unwrap().contains("server tool"));
    assert!(values[1]["error"].as_str().unwrap().contains("built-in"));

    let captured = run_stdio(
        fixture,
        temp,
        "capture-explicit-tool",
        &[
            "--json",
            "--exec",
            "answer = tool wait a=19 b=23",
            "--exec",
            "vars",
        ],
    )
    .await;
    assert_success(&captured, "capture explicit tool");
    let values = json_lines(&captured, "capture explicit tool");
    assert_eq!(values[0], "server wait: 42");
    assert_eq!(values[1]["answer"], "server wait: 42");

    let alias_config = temp.path().join("collision-alias.toml");
    std::fs::write(&alias_config, "[aliases]\nw = \"tool wait\"\n")
        .expect("write collision alias config");
    let alias_config = alias_config.to_string_lossy();
    let aliased = run_stdio(
        fixture,
        temp,
        "alias-explicit-tool",
        &["--json", "--config", &alias_config, "--exec", "w a=40 b=2"],
    )
    .await;
    assert_success(&aliased, "alias explicit tool");
    assert_eq!(
        json_lines(&aliased, "alias explicit tool")[0].pointer("/content/0/text"),
        Some(&serde_json::json!("server wait: 42"))
    );

    let defined_alias = run_stdio(
        fixture,
        temp,
        "qualified-alias-builtin",
        &[
            "--json",
            "--config",
            &alias_config,
            "--exec",
            "builtin alias x=tool wait",
            "--exec",
            "x a=21 b=21",
        ],
    )
    .await;
    assert_success(&defined_alias, "qualified alias built-in");
    let values = json_lines(&defined_alias, "qualified alias built-in");
    assert_eq!(
        values.last().unwrap().pointer("/content/0/text"),
        Some(&serde_json::json!("server wait: 42"))
    );

    let backgrounded = run_stdio(
        fixture,
        temp,
        "background-explicit-tool",
        &[
            "--protocol",
            "2026-07-28",
            "--color",
            "never",
            "--exec",
            "tool wait a=20 b=22 &",
            "--exec",
            "builtin wait",
        ],
    )
    .await;
    assert_success(&backgrounded, "background explicit tool");
    assert!(
        String::from_utf8_lossy(&backgrounded.stdout).contains("server wait: 42"),
        "{}",
        String::from_utf8_lossy(&backgrounded.stdout)
    );

    // Connecting to a server whose tools shadow built-ins should say so at
    // connect, in the banner that already prints the surface counts, rather
    // than waiting for the mid-task ambiguous-command error above.
    let banner = run_stdio(
        fixture,
        temp,
        "collision-banner",
        &["--no-history", "--verbose", "--exec", "quit"],
    )
    .await;
    assert_success(&banner, "collision banner");
    let stdout = String::from_utf8_lossy(&banner.stdout);
    let note_lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains("ambiguous without a qualifier"))
        .collect();
    assert_eq!(
        note_lines.len(),
        1,
        "exactly one collision note, however many names collide:\n{stdout}"
    );
    let note = note_lines[0];
    for shadowed in ["tool", "builtin", "wait"] {
        assert!(note.contains(shadowed), "{note}");
    }
    assert!(note.contains("`tool <name>`"), "{note}");
    assert!(note.contains("`builtin <name>`"), "{note}");

    // A server whose tools do not shadow anything gets no note at all: the
    // raw-tools-only fixture mode serves exactly one tool, `add`.
    let exit_file = temp.path().join("no-collision.exit");
    let mut command = repl_command();
    command
        .args([
            "--no-history",
            "--color",
            "never",
            "--verbose",
            "--exec",
            "quit",
        ])
        .arg(fixture)
        .args(["--tools-only"])
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let no_collision = run(command, "no collision banner", CASE_TIMEOUT).await;
    assert_success(&no_collision, "no collision banner");
    let stdout = String::from_utf8_lossy(&no_collision.stdout);
    assert!(
        !stdout.contains("ambiguous without a qualifier"),
        "a server with no shadowed names gets no note:\n{stdout}"
    );
}

/// An `--exec` script cannot name a task it started: the id is generated by
/// the command that starts it, and the `-e` list is fixed before any of it
/// runs. Without a way to wait, the process exits and takes the connection
/// with it, abandoning work the server already began.
async fn exercise_exec_waits_for_its_own_tasks(fixture: &Path, temp: &TempDir) {
    let waited = run_stdio(
        fixture,
        temp,
        "exec-wait-all",
        &[
            "--protocol",
            "2026-07-28",
            "--no-history",
            "--color",
            "never",
            "--exec",
            "slow_add a=1 b=2 &",
            "--exec",
            "builtin wait",
        ],
    )
    .await;
    assert_success(&waited, "exec wait all");
    let stdout = String::from_utf8_lossy(&waited.stdout);
    assert!(
        stdout.contains("status=completed"),
        "the explicit wait built-in settles the task started earlier in the same run:\n{stdout}"
    );
    assert!(
        stdout.contains("\n3\n"),
        "and reports its result, so the work was not abandoned:\n{stdout}"
    );

    // `last` names it without knowing the id, for a script that wants one
    // specific task rather than all of them.
    let last = run_stdio(
        fixture,
        temp,
        "exec-wait-last",
        &[
            "--protocol",
            "2026-07-28",
            "--no-history",
            "--color",
            "never",
            "--exec",
            "slow_add a=20 b=22 &",
            "--exec",
            "builtin wait last",
        ],
    )
    .await;
    assert_success(&last, "exec wait last");
    assert!(
        String::from_utf8_lossy(&last.stdout).contains("\n42\n"),
        "`last` names the most recently started task:\n{}",
        String::from_utf8_lossy(&last.stdout)
    );

    // The point of waiting is to learn whether the work succeeded, so a
    // failed task has to reach the exit status. The fixture's failure arrives
    // as a *completed* task carrying an error, which is the shape a handler
    // returning `Err` produces, so judging on status alone would call it a
    // success.
    let failed = run_stdio(
        fixture,
        temp,
        "exec-wait-failure",
        &[
            "--protocol",
            "2026-07-28",
            "--no-history",
            "--color",
            "never",
            "--exec",
            "fail_slowly &",
            "--exec",
            "builtin wait",
        ],
    )
    .await;
    assert_status(&failed, 3, "exec wait failure");
    assert!(
        String::from_utf8_lossy(&failed.stdout).contains("fixture task failure"),
        "the failure is reported, not only counted:\n{}",
        String::from_utf8_lossy(&failed.stdout)
    );

    // The other failure shape, and the one a server is most likely to send:
    // an `isError` result rather than a handler error. The demo's `fail` is
    // task-capable so this is reachable without a server of your own, which
    // is the whole point of it being there.
    let error_result = run_demo_answering(
        "",
        "demo task tool error",
        &["--exec", "fail &", "--exec", "wait"],
    )
    .await;
    assert_status(&error_result, 3, "demo task tool error");
    let stdout = String::from_utf8_lossy(&error_result.stdout);
    assert!(
        stdout.contains("tool error"),
        "a failed task settles as `completed`, so the error needs saying:\n{stdout}"
    );

    // #390: a `wait --timeout` that runs out leaves a healthy connection and
    // a usable task, so it keeps exit status 4 but must not call itself a
    // transport failure. The fixture's `task_pending` never settles, so the
    // deadline always wins; the `cancel` after it shows the task still works.
    let exit_file = temp.path().join("exec-wait-timeout.exit");
    let mut command = repl_command();
    command
        .args([
            "--protocol",
            "2026-07-28",
            "--no-history",
            "--color",
            "never",
            "--json",
            "--exec",
            "task_pending &",
            "--exec",
            "builtin wait last --timeout 1",
            "--exec",
            "builtin cancel last",
            "--",
        ])
        .arg(fixture)
        .arg("--session-driver")
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let pending = run(command, "exec-wait-timeout", CASE_TIMEOUT).await;
    assert_eq!(
        wait_for_file(&exit_file, "stdio fixture shutdown").await,
        "clean",
        "mcp-repl left its stdio child running"
    );
    assert_status(&pending, 4, "exec wait timeout");
    let values = json_lines(&pending, "exec wait timeout");
    assert_eq!(values.len(), 3, "{values:?}");
    let task_id = values[0]["task"]["taskId"]
        .as_str()
        .expect("task-creation result names the task");
    let timeout = &values[1];
    assert_eq!(timeout["kind"], "timeout", "{timeout}");
    assert_eq!(timeout["pending"], true, "{timeout}");
    assert_eq!(timeout["taskId"], task_id, "{timeout}");
    assert_eq!(timeout["exitStatus"], 4, "{timeout}");
    assert_eq!(
        timeout["error"],
        format!("task {task_id} did not settle within 1s (--timeout)"),
    );
    assert!(
        !String::from_utf8_lossy(&pending.stdout).contains("Transport error"),
        "{}",
        String::from_utf8_lossy(&pending.stdout)
    );
    assert_eq!(values[2]["taskId"], task_id, "the task is still usable");
    assert_eq!(values[2]["status"], "cancelled", "{}", values[2]);

    // Nothing to wait for is a distinct outcome from a task that failed.
    let empty = run_stdio(
        fixture,
        temp,
        "exec-wait-empty",
        &["--no-history", "--color", "never", "--exec", "builtin wait"],
    )
    .await;
    assert_status(&empty, 1, "exec wait with no tasks");
}

/// A bare human REPL starts disconnected, while machine-oriented modes still
/// require an initial target.
async fn exercise_no_target(temp: &TempDir) {
    let mut command = repl_command();
    command.current_dir(temp.path());
    let output = run(command, "no target", CASE_TIMEOUT).await;
    assert_success(&output, "disconnected prompt");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("not connected") && stdout.contains("connect demo"),
        "a bare invocation explains the disconnected prompt:\n{stdout}"
    );
    // For many people this is the first thing mcp-repl says, so it has to
    // name more than one command: where the rest of them are, where the
    // startup flags are, and how to leave.
    for pointer in ["help", "-h", "quit", "--demo"] {
        assert!(
            stdout.contains(pointer),
            "the disconnected prompt must point at `{pointer}`:\n{stdout}"
        );
    }
    assert!(
        !stdout.contains('\u{2014}'),
        "user-facing output uses no em dashes:\n{stdout}"
    );

    // Under --json it is the standard envelope, on stdout, like every other
    // usage failure.
    let mut as_json = repl_command();
    as_json.arg("--json").current_dir(temp.path());
    let as_json = run(as_json, "no target json", CASE_TIMEOUT).await;
    assert_status(&as_json, 2, "no target json");
    let values = json_lines(&as_json, "no target json");
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["kind"], "usage");

    let mut exec = repl_command();
    exec.args(["--exec", "help"]);
    let exec = run(exec, "no target exec", CASE_TIMEOUT).await;
    assert_status(&exec, 2, "no target exec");

    let mut final_repl = repl_command();
    final_repl.args([
        "--protocol",
        "2026-07-28",
        "--no-history",
        "--color",
        "never",
    ]);
    let final_repl = run_with_input(
        final_repl,
        "connect demo\necho message=final-connect\nquit\n",
        "disconnected final connect",
        CASE_TIMEOUT,
    )
    .await;
    assert_success(&final_repl, "disconnected final connect");
    let stdout = String::from_utf8_lossy(&final_repl.stdout);
    assert!(stdout.contains("protocol 2026-07-28"), "{stdout}");
    assert!(stdout.contains("final-connect"), "{stdout}");
}

async fn exercise_multiline_piped_input() {
    let mut command = repl_command();
    command.args(["--demo", "--no-history", "--color", "never"]);
    let output = run_with_input(
        command,
        "call echo {\n  \"message\": \"hello from a pipe\"\n}\nquit\n",
        "multiline piped input",
        CASE_TIMEOUT,
    )
    .await;
    assert_success(&output, "multiline piped input");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("hello from a pipe"), "{stdout}");
    assert!(!stdout.contains("unknown command"), "{stdout}");
}

async fn exercise_json_piped_startup(fixture: &Path, temp: &TempDir) {
    let config = temp.path().join("piped-startup.toml");
    let path = serde_json::to_string(&fixture.to_string_lossy()).unwrap();
    std::fs::write(
        &config,
        format!("[servers.piped]\ntransport = \"stdio\"\ncommand = [{path}]\n"),
    )
    .unwrap();
    let mut command = repl_command();
    command
        .args(["--json", "--verbose", "--no-history", "--config"])
        .arg(&config)
        .args(["--server", "piped"]);
    let output = run_with_input(
        command,
        "builtin tools\nbuiltin call add {\"a\":20,\"b\":22}\n",
        "piped JSON startup and EOF",
        CASE_TIMEOUT,
    )
    .await;
    assert_success(&output, "piped JSON startup");
    let values = json_lines(&output, "piped JSON startup");
    assert_eq!(values.len(), 3);
    assert!(values[0].is_array());
    assert_eq!(values[1]["content"][0]["text"], "42");
    assert_eq!(values[2], serde_json::json!({"exit": true}));
    assert!(String::from_utf8_lossy(&output.stderr).contains("mcp-repl fixture ready"));

    let mut command = repl_command();
    command
        .args(["--no-history", "--color", "never", "--config"])
        .arg(config)
        .args(["--server", "piped"]);
    let output = run_with_input(command, "quit\n", "piped human startup", CASE_TIMEOUT).await;
    assert_success(&output, "piped human startup");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("profile piped"), "{stdout}");
    assert!(stdout.contains("connected: mcp-repl-fixture"), "{stdout}");
}

async fn exercise_session_driver(fixture: &Path) {
    let candidates = if cfg!(windows) {
        ["python", "python3"]
    } else {
        ["python3", "python"]
    };
    let mut interpreter = None;
    for program in candidates {
        let mut probe = test_command(program);
        probe
            .args(["-c", "import sys; sys.exit(sys.version_info < (3, 8))"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        if let Ok(Ok(status)) = tokio::time::timeout(CASE_TIMEOUT, probe.status()).await
            && status.success()
        {
            interpreter = Some(program);
            break;
        }
    }
    let Some(python) = interpreter else {
        assert!(
            std::env::var("MCP_REPL_REQUIRE_PYTHON").as_deref() != Ok("1"),
            "Python 3.8+ is required to run the session driver harness"
        );
        eprintln!("skipping the session driver harness: Python 3.8+ unavailable");
        return;
    };
    let mut command = test_command(python);
    command
        .current_dir(repo_root())
        .env_remove("RUST_LOG")
        .args(["-B", "scripts/test_session_driver.py"])
        .arg(env!("CARGO_BIN_EXE_mcp-repl"))
        .arg(fixture);
    let output = run(command, "Python session driver", PYTHON_HARNESS_TIMEOUT).await;
    assert_success(&output, "Python session driver");
}

async fn exercise_in_repl_connect(fixture: &Path, http_url: &str, temp: &TempDir) {
    let fixture_string = fixture.display().to_string();
    let fixture_literal = serde_json::to_string(&fixture_string).expect("quote fixture path");
    let config = temp.path().join("connect.toml");
    std::fs::write(
        &config,
        format!(
            "[servers.profiled]\ntransport = \"stdio\"\ncommand = [{fixture_literal}]\n\
             [servers.profiled.aliases]\nprofile_add = \"add\"\n"
        ),
    )
    .expect("write connect profile");
    let imported = temp.path().join("connect-import.json");
    std::fs::write(
        &imported,
        serde_json::to_vec_pretty(&serde_json::json!({
            "mcpServers": {
                "imported": { "command": fixture_string }
            }
        }))
        .expect("serialize imported config"),
    )
    .expect("write imported config");
    let selector = format!("{}:imported", imported.display());
    let selector_literal = serde_json::to_string(&selector).expect("quote import selector");
    let exit_file = temp.path().join("in-repl-connect.exit");
    let missing = temp.path().join("missing-mcp-server");
    let missing_literal =
        serde_json::to_string(&missing.display().to_string()).expect("quote missing server path");
    let input = format!(
        "help connect\n\
         alias h=help connect\n\
         connect demo\n\
         saved = echo message=hello\n\
         connect -- {missing_literal}\n\
         vars\n\
         echo message=still-connected\n\
         connect -- {fixture_literal}\n\
         add a=20 b=22\n\
         connect profiled\n\
         profile_add a=19 b=23\n\
         connect {selector_literal}\n\
         add a=18 b=24\n\
         connect {http_url}\n\
         add a=17 b=25\n\
         connect demo\n\
         vars\n\
         h\n\
         echo message=switched\n\
         quit\n",
    );
    let mut command = repl_command();
    command
        .args([
            "--no-history",
            "--color",
            "never",
            "--trust-import",
            "--config",
        ])
        .arg(&config)
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let output = run_with_input(command, &input, "in-REPL connect", CASE_TIMEOUT).await;
    assert_success(&output, "in-REPL connect");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("not connected"), "{stdout}");
    assert!(
        stdout.contains("hello")
            && stdout.contains("still-connected")
            && stdout.contains("switched"),
        "{stdout}"
    );
    assert!(
        stdout.matches("42").count() >= 4,
        "stdio, profile, import, and HTTP targets all answer:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("profile profiled"), "{stdout}");
    assert!(stdout.contains("import "), "{stdout}");
    assert!(
        stdout.contains("server-scoped state cleared: 1 captured variable"),
        "{stdout}"
    );
    assert!(
        stdout.matches("connect <url|profile").count() >= 2,
        "global aliases and help survive switches:\n{stdout}"
    );
    assert!(
        stdout.contains("A candidate is initialized")
            && stdout.contains("connect -- ./my-server --stdio"),
        "rich help carries explanation and examples:\n{stdout}"
    );
    assert!(stdout.contains("no variables"), "{stdout}");
    assert!(
        stderr.contains("missing-mcp-server"),
        "the failed candidate is reported:\n{stderr}"
    );
    assert_eq!(
        wait_for_file(&exit_file, "switched stdio fixture shutdown").await,
        "clean",
        "switching servers did not orderly close the old stdio child"
    );
}

/// `--login`/`--logout` under `--json` speak the same NDJSON contract.
///
/// Exercise only usage failures, before any credential store is initialized.
/// Successful credential persistence and removal are covered by in-memory
/// unit tests; an E2E test must never read or remove a developer's keychain
/// entries, even when its configuration file is temporary.
async fn exercise_login_json(temp: &TempDir) {
    let config = temp.path().join("login.toml");
    std::fs::write(&config, "").expect("write empty config");
    let config = config.display().to_string();

    // A usage failure is the same envelope every other command emits, on
    // stdout, so it occupies that invocation's one output line.
    let mut missing_url = repl_command();
    missing_url.args(["--login", "work", "--json", "--config", &config]);
    let missing_url = run(missing_url, "login without a url", CASE_TIMEOUT).await;
    assert_status(&missing_url, 2, "login without a url");
    let values = json_lines(&missing_url, "login without a url");
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["kind"], "usage");
    assert_eq!(values[0]["exitStatus"], 2);

    // `--json` is now allowed, but the genuinely incompatible combinations
    // are still refused.
    let mut with_exec = repl_command();
    with_exec.args([
        "--login", "work", "--json", "--exec", "tools", "--config", &config,
    ]);
    let with_exec = run(with_exec, "login with exec", CASE_TIMEOUT).await;
    assert_status(&with_exec, 2, "login with exec");
    assert!(
        String::from_utf8_lossy(&with_exec.stdout).contains("standalone credential"),
        "{}",
        String::from_utf8_lossy(&with_exec.stdout)
    );

    // Name validation runs before credential-store initialization. A slash
    // makes this invalid on every supported platform, so the test cannot
    // reach any real credential even when a keychain is available.
    let mut logout = repl_command();
    logout.args(["--logout", "invalid/profile", "--json", "--config", &config]);
    let logout = run(logout, "logout invalid profile json", CASE_TIMEOUT).await;
    assert_status(&logout, 2, "logout invalid profile json");
    let values = json_lines(&logout, "logout invalid profile json");
    assert_eq!(values.len(), 1, "one value per invocation");
    assert_eq!(values[0]["kind"], "usage");
    assert_eq!(values[0]["exitStatus"], 2);
    assert!(
        String::from_utf8_lossy(&logout.stdout).contains("OAuth profile names"),
        "the failure comes from name validation: {}",
        values[0]
    );

    // The same safe validation failure uses stderr in human mode and leaves
    // stdout empty for data.
    let mut human = repl_command();
    human.args(["--logout", "invalid/profile", "--config", &config]);
    let human = run(human, "logout invalid profile human", CASE_TIMEOUT).await;
    assert_status(&human, 2, "logout invalid profile human");
    let stdout = String::from_utf8_lossy(&human.stdout);
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        stderr.contains("OAuth profile names"),
        "name validation explains itself on stderr:\n{stderr}"
    );
    assert!(stdout.is_empty(), "stdout stays the data stream: {stdout}");
}

/// `[repl] request_timeout` supplies the default `--timeout` uses.
///
/// The precedence is what matters and what a unit test cannot see: the flag
/// beats the config, the config beats the built-in default, and an explicit
/// `--timeout 0` still means "wait indefinitely" rather than "unset".
async fn exercise_repl_config(temp: &TempDir) {
    let config = temp.path().join("repl-config.toml");
    std::fs::write(&config, "[repl]\nrequest_timeout = 1\n").expect("write repl config");
    let config = config.display().to_string();

    // `slow_add` sleeps three seconds, so a one-second budget must expire.
    let mut timed_out = repl_command();
    timed_out.args([
        "--demo",
        "--no-history",
        "--color",
        "never",
        "--config",
        &config,
        "--exec",
        "slow_add a=1 b=2",
    ]);
    let timed_out = run(timed_out, "config timeout", CASE_TIMEOUT).await;
    assert_status(&timed_out, 4, "config timeout");

    // The flag overrides it.
    let mut flag_wins = repl_command();
    flag_wins.args([
        "--demo",
        "--no-history",
        "--color",
        "never",
        "--config",
        &config,
        "--timeout",
        "30",
        "--exec",
        "slow_add a=1 b=2",
    ]);
    let flag_wins = run(flag_wins, "flag over config", CASE_TIMEOUT).await;
    assert_success(&flag_wins, "flag over config");
    assert!(
        String::from_utf8_lossy(&flag_wins.stdout).contains('3'),
        "the call completes when the flag allows it"
    );

    // A typo is refused rather than ignored, since a setting that appears to
    // apply and does not is worse than one that fails loudly.
    let typo = temp.path().join("repl-typo.toml");
    std::fs::write(&typo, "[repl]\nrequest_timeoutt = 1\n").expect("write typo config");
    let mut refused = repl_command();
    refused.args([
        "--demo",
        "--no-history",
        "--color",
        "never",
        "--config",
        &typo.display().to_string(),
        "--exec",
        "echo message=hi",
    ]);
    let refused = run(refused, "config typo", CASE_TIMEOUT).await;
    assert_status(&refused, 2, "config typo");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("request_timeout"),
        "the refusal names the key that was meant:\n{}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

/// `loglevel` must actually change what the server sends.
///
/// The fixture's `announce` emits one Info log. Asserting only that the
/// request went out would pass against a server that ignored it, so this
/// checks the observable consequence: the same call, quiet afterwards.
async fn exercise_loglevel(fixture: &Path, temp: &TempDir) {
    let before = run_stdio(
        fixture,
        temp,
        "loglevel-default",
        &["--no-history", "--color", "never", "--exec", "announce"],
    )
    .await;
    assert_success(&before, "loglevel default");
    // Notifications go to stderr: stdout is the data stream, and a log line
    // arriving mid-command is not part of any command's result.
    assert!(
        String::from_utf8_lossy(&before.stderr).contains("log info"),
        "the fixture logs at info by default:\n{}",
        String::from_utf8_lossy(&before.stderr)
    );

    let after = run_stdio(
        fixture,
        temp,
        "loglevel-raised",
        &[
            "--no-history",
            "--color",
            "never",
            "--exec",
            "loglevel emergency",
            "--exec",
            "announce",
        ],
    )
    .await;
    assert_success(&after, "loglevel raised");
    let stdout = String::from_utf8_lossy(&after.stdout);
    let stderr = String::from_utf8_lossy(&after.stderr);
    assert!(
        stdout.contains("announced"),
        "the tool still runs:\n{stdout}"
    );
    assert!(
        !stderr.contains("log info"),
        "and its log is below the level that was set:\n{stderr}"
    );

    // Final MCP removed the session-wide RPC. The same built-in now updates
    // the metadata on later typed requests: one call opts into Info and the
    // next threshold suppresses it, without replacing `call_tool` with a raw
    // request that would lose task/MRTR/schema-retry behavior.
    let final_output = run_stdio(
        fixture,
        temp,
        "loglevel-final",
        &[
            "--protocol",
            "2026-07-28",
            "--no-history",
            "--color",
            "never",
            "--exec",
            "loglevel debug",
            "--exec",
            "announce",
            "--exec",
            "loglevel emergency",
            "--exec",
            "announce",
        ],
    )
    .await;
    assert_success(&final_output, "final loglevel");
    let stdout = String::from_utf8_lossy(&final_output.stdout);
    let stderr = String::from_utf8_lossy(&final_output.stderr);
    assert_eq!(
        stdout.matches("log level set to").count(),
        2,
        "both final thresholds are accepted:\n{stdout}"
    );
    assert_eq!(
        stdout.matches("announced").count(),
        2,
        "both typed tool calls still complete:\n{stdout}"
    );
    assert_eq!(
        stderr.matches("log info").count(),
        1,
        "only the request prepared with the debug threshold receives Info:\n{stderr}"
    );

    // A server that never declared the capability is told so, rather than
    // being sent a request it will only reject.
    let mut undeclared = repl_command();
    undeclared
        .args([
            "--no-history",
            "--color",
            "never",
            "--exec",
            "loglevel debug",
        ])
        .arg(fixture)
        .arg("--tools-only")
        .env(
            "MCP_REPL_FIXTURE_EXIT_FILE",
            temp.path().join("loglevel-undeclared.exit"),
        );
    let undeclared = run(undeclared, "loglevel undeclared", CASE_TIMEOUT).await;
    assert_status(&undeclared, 3, "loglevel undeclared");
    assert!(
        String::from_utf8_lossy(&undeclared.stderr).contains("does not declare"),
        "{}",
        String::from_utf8_lossy(&undeclared.stderr)
    );
}

/// Sampling is a feature the README leads with, so something must exercise it.
///
/// `canned` rather than `prompt`, so the case is deterministic and needs no
/// stdin: what is being checked is that the request reaches the client and
/// the answer reaches the tool, not how a human types.
async fn exercise_sampling() {
    let answered = run_demo_answering(
        "",
        "sampling canned",
        &[
            "--sampling",
            "canned",
            "--exec",
            "summarize text=\"the quick brown fox\"",
        ],
    )
    .await;
    assert_success(&answered, "sampling canned");
    let stdout = String::from_utf8_lossy(&answered.stdout);
    assert!(
        stdout.contains("summary (mcp-repl/canned)"),
        "the tool receives what the client answered:\n{stdout}"
    );

    // Declining is an answer too, and the tool has to cope with it rather
    // than the REPL pretending it succeeded.
    let declined = run_demo_answering(
        "",
        "sampling declined",
        &[
            "--sampling",
            "decline",
            "--exec",
            "summarize text=\"the quick brown fox\"",
        ],
    )
    .await;
    assert_ne!(
        declined.status.code(),
        Some(0),
        "a declined request is not a success:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&declined.stdout),
        String::from_utf8_lossy(&declined.stderr)
    );
}

/// A server that serves only tools must not be greeted with warnings.
///
/// Real servers declare exactly this: GitMCP's `initialize` result is
/// `{"tools":{"listChanged":true}}`. The REPL used to ask for prompts and
/// resources anyway, and report the correct "Method not found" it got back as
/// a failure, so connecting to a healthy server opened with two warnings
/// about nothing.
async fn exercise_tools_only_server(fixture: &Path, temp: &TempDir) {
    let exit_file = temp.path().join("tools-only.exit");
    let mut command = repl_command();
    command
        .args(["--no-history", "--color", "never", "--exec", "tools"])
        .arg(fixture)
        .arg("--tools-only")
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let output = run(command, "tools only", CASE_TIMEOUT).await;
    assert_success(&output, "tools only");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("add"), "the tools still list:\n{stdout}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("warning:"),
        "a server that declares only tools is not broken:\n{stderr}"
    );
}

/// The protocol version reported is the one the server returned.
///
/// A server may answer `initialize` with a version other than the one asked
/// for, and real ones do. Echoing the request back would be the easy mistake
/// and would tell the operator something false: the banner is the only place
/// the negotiated version appears, so it has to be the negotiated one.
async fn exercise_downgraded_protocol(fixture: &Path, temp: &TempDir) {
    let exit_file = temp.path().join("downgrade.exit");
    let mut command = repl_command();
    command
        .args([
            "--no-history",
            "--color",
            "never",
            "--verbose",
            "--exec",
            "quit",
        ])
        .arg(fixture)
        .args(["--tools-only", "--downgrade-protocol"])
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let output = run(command, "downgraded protocol", CASE_TIMEOUT).await;
    assert_success(&output, "downgraded protocol");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("protocol 2025-06-18"),
        "the version the server chose is the one reported:\n{stdout}"
    );
    assert!(
        !stdout.contains("2025-11-25"),
        "and the version mcp-repl asked for is not:\n{stdout}"
    );
}

/// `--protocol auto` probes with `server/discover` before choosing a
/// lifecycle. The default fixture serves both eras, so the probe succeeds and
/// the connection stays final; the `--tools-only` fixture speaks JSON-RPC by
/// hand and falls through to method-not-found for anything it does not list,
/// which is exactly what a legacy server looks like, so `auto` drops that
/// probe and connects again with a fresh stable client through `initialize`.
async fn exercise_protocol_auto(fixture: &Path, temp: &TempDir) {
    let dual_era = run_stdio(
        fixture,
        temp,
        "protocol-auto-final",
        &["--protocol", "auto", "--verbose", "--exec", "quit"],
    )
    .await;
    assert_success(&dual_era, "protocol auto against a dual-era server");
    let stdout = String::from_utf8_lossy(&dual_era.stdout);
    assert!(
        stdout.contains("protocol 2026-07-28"),
        "a server that answers server/discover stays on the final lifecycle:\n{stdout}"
    );

    let exit_file = temp.path().join("protocol-auto-legacy.exit");
    let mut command = repl_command();
    command
        .args(["--protocol", "auto", "--verbose", "--exec", "quit"])
        .arg(fixture)
        .arg("--tools-only")
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let legacy = run(
        command,
        "protocol auto against a legacy server",
        CASE_TIMEOUT,
    )
    .await;
    assert_success(&legacy, "protocol auto against a legacy server");
    // The probe's own stdio child must be closed and reaped, not orphaned,
    // before the fallback spawns a second one; both report the same clean
    // exit, so this only confirms neither was left running.
    assert_eq!(
        wait_for_file(&exit_file, "stdio fixture shutdown").await,
        "clean",
        "mcp-repl left a stdio child running"
    );
    let stdout = String::from_utf8_lossy(&legacy.stdout);
    assert!(
        stdout.contains("protocol 2025-11-25"),
        "a server that cannot answer server/discover falls back to a stable \
         connection through initialize:\n{stdout}"
    );
    assert!(
        !stdout.contains("2026-07-28"),
        "the fallback must not report the lifecycle it abandoned:\n{stdout}"
    );
}

/// An absent pagination cursor must be absent, not null.
///
/// `cursor` is optional in the schema, and a server that generates its
/// validators from that schema types it `string | undefined`. Context7 and
/// the Hugging Face server both reject an explicit null, correctly: absent
/// and null are not the same thing. Sending one made every listing they
/// serve fail.
///
/// The fixture rejects a null on any listing rather than a chosen one,
/// because which method carries it is not the point and has already moved:
/// the null rode on `resources/templates/list` and never on `tools/list`.
async fn exercise_absent_cursor(fixture: &Path, temp: &TempDir) {
    let mut command = repl_command();
    command
        .args(["--no-history", "--color", "never", "--exec", "tools"])
        .arg(fixture)
        .args(["--tools-only", "--strict-cursor"])
        .env(
            "MCP_REPL_FIXTURE_EXIT_FILE",
            temp.path().join("strict-cursor.exit"),
        );
    let output = run(command, "strict cursor", CASE_TIMEOUT).await;
    assert_success(&output, "strict cursor");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("add"),
        "the listing survives a server that types cursor as string|undefined:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("cursor"),
        "and no listing is refused over one:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A listing that could not be read must not be reported as an empty one.
///
/// The same raw server, now declaring the tools capability and then failing
/// to serve it. Found against DeepWiki, where the listing failed to
/// deserialize and `--json -e tools | jq length` read 0 for a server with 18
/// tools. The original fixture reproduced that exact cause, a `_meta`
/// key tower-mcp refused; upstream now drops such keys instead, so the cause
/// had to become one that does not depend on someone else's bug. What is
/// being pinned is the REPL's response to an unreadable listing, not the
/// reason it was unreadable.
async fn exercise_unreadable_listing(fixture: &Path, temp: &TempDir) {
    let exit_file = temp.path().join("failing-list.exit");
    let mut command = repl_command();
    command
        .args(["--no-history", "--color", "never", "--exec", "tools"])
        .arg(fixture)
        .args(["--tools-only", "--failing-list"])
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let output = run(command, "unreadable listing", CASE_TIMEOUT).await;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_ne!(
        output.status.code(),
        Some(0),
        "a listing that failed to load is not a success:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    // The server's rejection is a sentence and a code, not a struct dump.
    assert!(
        stderr.contains("tool index unavailable (code -32603)"),
        "a server's error reads as a sentence:\n{stderr}"
    );
    assert!(
        !stderr.contains("JsonRpcError {"),
        "and not as Rust debug output:\n{stderr}"
    );
    assert!(
        stdout.trim().is_empty(),
        "stdout is the data stream, and there is no data:\n{stdout}"
    );
    assert!(
        stderr.contains("unavailable"),
        "the operator is told the listing failed, not shown an empty one:\n{stderr}"
    );
}

/// An unreachable server is the first failure most people meet, so what it
/// prints is worth pinning.
///
/// It used to arrive twice: once as a framework log record and once as the
/// REPL's own error, with `Transport error:` repeated for each wrapping layer
/// and ANSI escapes that `--color never` was supposed to have turned off.
async fn exercise_connection_failure_output() {
    let mut command = repl_command();
    // Port 9 is discard: reserved, and nothing listens on it.
    command.args([
        "--http",
        "http://127.0.0.1:9/",
        "--no-history",
        "--color",
        "never",
        "--timeout",
        "5",
        "--exec",
        "tools",
    ]);
    let output = run(command, "connection failure", CASE_TIMEOUT).await;
    assert_status(&output, 4, "connection failure");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains('\u{1b}'),
        "--color never must reach the log subscriber too:\n{stderr:?}"
    );
    assert_eq!(
        stderr
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
        1,
        "one failure is reported once:\n{stderr}"
    );
    assert_eq!(
        stderr.matches("Transport error:").count(),
        1,
        "the kind of failure is named once, not once per layer:\n{stderr}"
    );
    assert!(
        stderr.contains("HTTP request failed"),
        "and the informative part survives:\n{stderr}"
    );
}

/// The request deadline includes startup: a child that reads `initialize`
/// but never answers cannot hang a script before its first command (#220).
async fn exercise_initialization_timeout(fixture: &Path, temp: &TempDir) {
    let exit_file = temp.path().join("ignored-initialize.exit");
    let mut command = repl_command();
    command
        .args([
            "--timeout",
            "1",
            "--no-history",
            "--color",
            "never",
            "--exec",
            "tools",
        ])
        .arg(fixture)
        .args(["--tools-only", "--ignore-initialize"])
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let output = run(command, "ignored initialization", CASE_TIMEOUT).await;
    assert_status(&output, 4, "ignored initialization");
    assert!(
        output.stdout.is_empty(),
        "a failed handshake has no command output: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no response after 1s (--timeout)"),
        "the configured deadline is reported: {stderr}"
    );
    assert_eq!(
        wait_for_file(&exit_file, "ignored-initialize fixture shutdown").await,
        "clean",
        "timing out the handshake did not orderly close the stdio child"
    );
}

/// Run the demo server, answering elicitation prompts from `stdin`.
async fn run_demo_answering(answers: &str, case: &str, repl_args: &[&str]) -> Output {
    let mut command = repl_command();
    command
        .args(["--demo", "--no-history", "--color", "never"])
        .args(repl_args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("spawn {case}: {error}"));
    let mut stdin = child.stdin.take().expect("elicitation stdin");
    stdin
        .write_all(answers.as_bytes())
        .await
        .unwrap_or_else(|error| panic!("write {case} answers: {error}"));
    drop(stdin);
    tokio::time::timeout(CASE_TIMEOUT, child.wait_with_output())
        .await
        .unwrap_or_else(|_| panic!("{case} timed out"))
        .unwrap_or_else(|error| panic!("wait for {case}: {error}"))
}

/// A form's fields must be asked in the order the server declared them.
///
/// The schema is an ordered map and the order is protocol-significant, so
/// sorting the field names alphabetically silently pairs each answer with the
/// wrong field. Answering positionally is what catches it: the fields here are
/// declared username, environment, remember_me, which is not alphabetical, so
/// a re-sorted form signs in as `staging`.
async fn exercise_elicitation_field_order() {
    let output = run_demo_answering(
        "ada\nstaging\ny\n",
        "elicitation order",
        &["--elicitation", "prompt", "--exec", "sign_in"],
    )
    .await;
    assert_success(&output, "elicitation order");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("signed in as ada"),
        "answers must land in declared order\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let username = stderr.find("username").expect("username prompt");
    let environment = stderr.find("environment").expect("environment prompt");
    assert!(
        username < environment,
        "username is declared first, so it is asked first:\n{stderr}"
    );
}

async fn run_piped_prompt_case(
    fixture: &Path,
    protocol: &str,
    fixture_mode: &str,
    script: &str,
    case: &str,
) -> Output {
    let mut command = repl_command();
    command
        .args([
            "--json",
            "--no-history",
            "--color",
            "never",
            "--protocol",
            protocol,
            "--elicitation",
            "prompt",
            "--sampling",
            "prompt",
            "--",
        ])
        .arg(fixture)
        .arg(fixture_mode);
    let output = run_with_input(command, script, case, CASE_TIMEOUT).await;
    assert_success(&output, case);
    output
}

async fn exercise_piped_foreground_prompts(fixture: &Path) {
    let case = "piped foreground prompts";
    let output = run_piped_prompt_case(
        fixture,
        "stable",
        "--piped-prompts",
        "ask &\nping\nask\nbridge-private-answer\nquit\n",
        case,
    )
    .await;
    let values = json_lines(&output, case);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let details = format!("{values:?}\nstderr:\n{stderr}");
    assert_eq!(values.len(), 4, "{details}");
    assert_eq!(values[0]["task"]["taskId"], "background", "{details}");
    assert_eq!(values[1]["ok"], true, "{details}");
    assert_eq!(values[2]["content"][0]["text"], "form accept", "{details}");
    assert_eq!(values[3]["exit"], true, "{details}");
    let decline = "No foreground operation can answer on piped stdin. Run the tool in the foreground, \
                   or `wait` for the task on the stable lifecycle, to answer it.";
    assert_eq!(stderr.matches(decline).count(), 2, "{stderr}");

    let case = "piped stable task elicitation during wait";
    let output = run_piped_prompt_case(
        fixture,
        "stable",
        "--piped-prompts",
        "ask &\nwait 1\nbridge-private-answer\nquit\n",
        case,
    )
    .await;
    let values = json_lines(&output, case);
    let details = format!(
        "{values:?}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(values.len(), 3, "{details}");
    assert_eq!(values[0]["task"]["status"], "working", "{details}");
    assert_eq!(values[1]["status"], "completed", "{details}");
    assert_eq!(
        values[1]["result"]["content"][0]["text"], "form accept",
        "{details}"
    );
    assert_eq!(values[2]["exit"], true, "{details}");

    let case = "piped final prompt continuation";
    let output = run_piped_prompt_case(
        fixture,
        "2026-07-28",
        "--piped-prompts-final",
        "prompt ask_prompt\nbridge-private-answer\nquit\n",
        case,
    )
    .await;
    let values = json_lines(&output, case);
    let details = format!(
        "{values:?}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(values.len(), 2, "{details}");
    assert_eq!(
        values[0]["messages"][0]["content"]["text"], "final form accept",
        "{details}"
    );
    assert_eq!(values[1]["exit"], true, "{details}");
}

/// `respond` only works where a task can report what it is waiting for, and
/// the refusal has to explain the protocol rather than leak the framework's
/// "task_get_detailed requires ..." transport error.
async fn exercise_respond_needs_the_final_lifecycle() {
    let output = run_demo_answering(
        "",
        "respond on stable",
        &[
            "--protocol",
            "stable",
            // A real task, so the refusal is about the lifecycle rather than
            // an unresolvable id.
            "--exec",
            "slow_add a=1 b=2 &",
            "--exec",
            "task 1 respond",
        ],
    )
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("2026-07-28"),
        "the refusal names the lifecycle that supports it:\n{stderr}"
    );
    assert!(
        !stderr.contains("task_get_detailed"),
        "an internal API name is not an explanation:\n{stderr}"
    );
}

/// Interrupting a call has to reach the server, not just free the prompt.
///
/// The framework cancels a request when the caller's future drops, which is
/// what `run_cancellable` does to the losing `select!` branch, so nothing in
/// this crate sends the notification. What is worth pinning is that the
/// notification goes out at all, that it names this call rather than every
/// pending request, and that a numeric id stays numeric on the way out.
#[cfg(unix)]
async fn exercise_cancellation() {
    let mut command = repl_command();
    command
        .args([
            "--demo",
            "--trace",
            "--no-history",
            "--color",
            "never",
            "--exec",
            "slow_add a=1 b=2",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().expect("spawn cancellation case");
    let mut stderr = child.stderr.take().expect("cancellation stderr");
    let pid = child.id().expect("cancellation pid");

    // `slow_add` sleeps three seconds server-side, but interrupt on the trace
    // rather than on a timer: a loaded runner can spend longer than that
    // getting the process up and connected, and a signal that arrives before
    // the call is in flight would test nothing.
    //
    // Wait for the call frame, not for the tool's name: the name is already
    // on the wire in the `tools/list` response fetched at connect, so waiting
    // on it released the signal while the REPL was still setting up.
    let mut trace = String::new();
    tokio::time::timeout(CASE_TIMEOUT, async {
        let mut chunk = [0u8; 4096];
        loop {
            let read = stderr.read(&mut chunk).await.expect("read wire trace");
            if read == 0 {
                break;
            }
            trace.push_str(&String::from_utf8_lossy(&chunk[..read]));
            if trace.contains("\"method\": \"tools/call\"") {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for the call to reach the wire");

    let signalled = test_command("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .await
        .expect("send SIGINT");
    assert!(signalled.success(), "kill -INT {pid} failed");

    // The cancellation lands in whatever trace follows the signal.
    stderr
        .read_to_string(&mut trace)
        .await
        .expect("drain wire trace");
    let status = tokio::time::timeout(CASE_TIMEOUT, child.wait())
        .await
        .expect("cancellation case timed out")
        .expect("wait for cancellation case");

    assert_eq!(
        status.code(),
        Some(6),
        "an interrupted command exits cancelled:\n{trace}"
    );
    assert!(
        trace.contains("notifications/cancelled"),
        "the server is never told the call was abandoned:\n{trace}"
    );
    let id = traced_request_id(&trace, "tools/call");
    // Unquoted in the pretty-printed frame, so this also pins the JSON type:
    // a numeric id must not be reported as a string.
    assert!(
        trace.contains(&format!("\"requestId\": {id}")),
        "the cancellation names request {id}:\n{trace}"
    );
}

/// Interrupting an HTTP call has to stop the server's handler while the REPL
/// stays connected. Over HTTP that means closing the call's response stream,
/// so the session is kept open here: exiting would close it regardless.
#[cfg(unix)]
async fn exercise_http_cancellation(fixture: &Path, protocol: &str) {
    let temp = TempDir::new().expect("HTTP cancellation temp directory");
    let ready_file = temp.path().join("ready");
    let started_file = temp.path().join("started");
    let ended_file = temp.path().join("ended");
    let config_file = temp.path().join("config.toml");
    let stdout_file = temp.path().join("stdout");
    std::fs::write(&config_file, "").expect("write isolated config");
    let mut server = test_command(fixture)
        .args(["--http", "--session-driver"])
        .env("MCP_REPL_FIXTURE_READY_FILE", &ready_file)
        .env("MCP_REPL_FIXTURE_DRIVER_STALL_FILE", &started_file)
        .env("MCP_REPL_FIXTURE_DRIVER_STALL_ENDED_FILE", &ended_file)
        // Outlasts the wait below, so only a cancellation can end the call.
        .env("MCP_REPL_FIXTURE_DRIVER_STALL_SECS", "60")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn HTTP cancellation fixture");
    let url = wait_for_file(&ready_file, "HTTP cancellation fixture").await;

    let mut child = repl_command()
        // The last call must not be served by a client rebuilt after the cancel.
        .args(["--protocol", protocol, "--no-reconnect"])
        .args(["--no-history", "--color", "never"])
        .arg("--config")
        .arg(&config_file)
        .args(["--http", &url])
        .stdin(std::process::Stdio::piped())
        .stdout(std::fs::File::create(&stdout_file).expect("create stdout capture"))
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn HTTP cancellation case");
    let mut stdin = child.stdin.take().expect("HTTP cancellation stdin");
    stdin
        .write_all(b"worker_stall\n")
        .await
        .expect("start the stalled call");
    wait_for_file(&started_file, "the stalled call").await;

    let pid = child.id().expect("HTTP cancellation pid").to_string();
    let signalled = test_command("kill")
        .args(["-INT", &pid])
        .status()
        .await
        .expect("send SIGINT");
    assert!(signalled.success(), "kill -INT {pid} failed");

    let ended = wait_for_file(&ended_file, "the stalled call to end").await;
    assert_eq!(
        ended, "cancelled",
        "{protocol}: the server kept running an interrupted call"
    );
    assert!(
        child.try_wait().expect("poll the REPL").is_none(),
        "{protocol}: the REPL exited, which closes the stream by itself"
    );

    // Only that call was cancelled: the same session still serves the next.
    stdin
        .write_all(b"plugin\n")
        .await
        .expect("call a tool after the cancellation");
    drop(stdin);
    tokio::time::timeout(CASE_TIMEOUT, child.wait())
        .await
        .expect("HTTP cancellation case timed out")
        .expect("wait for HTTP cancellation case");
    let stdout = std::fs::read_to_string(&stdout_file).expect("read stdout capture");
    assert!(
        stdout.contains("server tool: plugin"),
        "{protocol}: the session did not survive the cancellation:\n{stdout}"
    );
    server.kill().await.expect("stop HTTP cancellation fixture");
}

/// Terminal Ctrl-C targets the foreground process group, not only the REPL.
/// Exercise both ways of spawning a server, with a real child that would die
/// from SIGINT rather than an in-process demo sharing the REPL's handler.
#[cfg(unix)]
async fn exercise_stdio_group_cancellation(fixture: &Path, connect_interactively: bool) {
    let temp = TempDir::new().expect("cancellation temp directory");
    let call_file = temp.path().join("call.json");
    let cancel_file = temp.path().join("cancel.json");
    let followup_file = temp.path().join("followup.pid");
    let exit_file = temp.path().join("server.exit");
    let config_file = temp.path().join("config.toml");
    std::fs::write(&config_file, "").expect("write isolated config");
    let mut command = repl_command();
    command
        .args(["--protocol", "stable", "--no-history", "--color", "never"])
        .arg("--config")
        .arg(&config_file)
        .env("MCP_REPL_FIXTURE_CALL_FILE", &call_file)
        .env("MCP_REPL_FIXTURE_CANCEL_FILE", &cancel_file)
        .env("MCP_REPL_FIXTURE_FOLLOWUP_FILE", &followup_file)
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        // Give this REPL a group owned by the test so the signal cannot reach
        // the test runner or other concurrently running cases.
        .process_group(0);
    if connect_interactively {
        command.arg("--demo");
    } else {
        command
            .arg("--")
            .arg(fixture)
            .args(["--tools-only", "--cancel-first-call"]);
    }
    let mut child = command.spawn().expect("spawn stdio cancellation case");
    let pid = i32::try_from(child.id().expect("REPL pid")).expect("Unix REPL pid");
    let mut stdin = child.stdin.take().expect("REPL stdin");
    let mut stdout = child.stdout.take().expect("REPL stdout");
    let mut stderr = child.stderr.take().expect("REPL stderr");
    let mut out = Vec::new();
    let mut err = Vec::new();
    if connect_interactively {
        let path = serde_json::to_string(&fixture.to_string_lossy()).expect("quote fixture path");
        stdin
            .write_all(format!("connect -- {path} --tools-only --cancel-first-call\n").as_bytes())
            .await
            .expect("connect fixture");
    }
    stdin
        .write_all(b"add a=1 b=2\n")
        .await
        .expect("start pending tool call");
    let call: serde_json::Value =
        serde_json::from_str(&wait_for_file(&call_file, "spawned server's pending call").await)
            .expect("call marker JSON");
    let server_pid =
        i32::try_from(call["pid"].as_u64().expect("server pid")).expect("Unix server pid");

    // SAFETY: the negative pid names only the group created for our child.
    // This models the terminal's broadcast after the server received the call.
    assert_eq!(unsafe { libc::kill(-pid, libc::SIGINT) }, 0);
    let cancelled: serde_json::Value = serde_json::from_str(
        &wait_for_file(&cancel_file, "spawned server's MCP cancellation").await,
    )
    .expect("cancellation marker JSON");
    assert_eq!(cancelled, call["id"], "cancel the pending request");
    wait_for_output(&mut stderr, &mut err, "^C cancelled", "cancelled command").await;

    stdin
        .write_all(b"add a=20 b=22\n")
        .await
        .expect("call tool after cancellation");
    wait_for_output(&mut stdout, &mut out, "42", "tool after cancellation").await;
    assert_eq!(
        wait_for_file(&followup_file, "followup server pid").await,
        server_pid.to_string(),
        "the same server must answer the next call"
    );

    // Switching connections explicitly shuts down the previous client. Check
    // reaping while the REPL is still alive, before its exit could orphan a child.
    stdin
        .write_all(b"connect demo\necho message=server-reaped\n")
        .await
        .expect("close the stdio connection");
    wait_for_output(
        &mut stdout,
        &mut out,
        "server-reaped",
        "reconnect completed",
    )
    .await;
    assert_eq!(
        wait_for_file(&exit_file, "cancelled server's normal shutdown").await,
        "clean"
    );
    // SAFETY: signal 0 only checks whether the known child pid still exists.
    let exists = unsafe { libc::kill(server_pid, 0) };
    let error = std::io::Error::last_os_error();
    assert_eq!(exists, -1, "the closed server must be reaped");
    assert_eq!(error.raw_os_error(), Some(libc::ESRCH));

    stdin.write_all(b"quit\n").await.expect("quit REPL");
    drop(stdin);
    let status = child.wait().await.expect("wait for REPL");
    stdout.read_to_end(&mut out).await.expect("drain stdout");
    stderr.read_to_end(&mut err).await.expect("drain stderr");
    assert_success(
        &Output {
            status,
            stdout: out,
            stderr: err,
        },
        "interactive stdio cancellation and shutdown",
    );
}

/// The id of the last traced request for `method`, read back out of the
/// pretty-printed frame that `--trace` writes.
#[cfg(unix)]
fn traced_request_id(trace: &str, method: &str) -> u64 {
    let frame = trace
        .rsplit_once(&format!("\"method\": \"{method}\""))
        .unwrap_or_else(|| panic!("no traced {method} request in:\n{trace}"))
        .0;
    let (_, id) = frame
        .rsplit_once("\"id\": ")
        .unwrap_or_else(|| panic!("traced {method} request carries no id in:\n{trace}"));
    id.trim_start()
        .trim_end_matches([',', '\n', ' '])
        .split(['\n', ','])
        .next()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or_else(|| panic!("unparsable {method} request id in:\n{trace}"))
}

struct InteractiveTaskDiagnostics {
    started: Instant,
    timeline: Vec<String>,
    subscription_marker_seen: bool,
    stderr: tempfile::NamedTempFile,
}

impl InteractiveTaskDiagnostics {
    fn record(&mut self, event: impl std::fmt::Display) {
        self.timeline
            .push(format!("+{:?} {event}", self.started.elapsed()));
    }

    async fn write_command(&mut self, stdin: &mut tokio::process::ChildStdin, line: &str) {
        self.record(format_args!("writing {line:?}"));
        stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap_or_else(|error| panic!("write {line:?}: {error}"));
        self.record(format_args!("wrote {line:?}"));
    }

    fn report_stderr(&self) -> std::io::Result<()> {
        const TAIL_BYTES: u64 = 64 * 1024;
        let mut stderr = BufReader::new(std::fs::File::open(self.stderr.path())?);
        // Scan the full snapshot for counts even when only its tail will fit
        // in the failure output. The child may still be writing to the file.
        let length = stderr.get_ref().metadata()?.len();
        let mut snapshot = stderr.by_ref().take(length);
        let mut piped_acks = 0;
        let mut subscription_ack_seen = false;
        let mut watcher_polls = 0;
        let mut task_gets = 0;
        let mut outgoing_frame = false;
        let mut line = Vec::new();
        while snapshot.read_until(b'\n', &mut line)? != 0 {
            let entry = String::from_utf8_lossy(&line);
            piped_acks += usize::from(entry.contains("piped command acknowledged"));
            subscription_ack_seen |= entry.contains("task subscription acknowledged");
            watcher_polls += usize::from(entry.contains("polling background task status"));
            // `--color never` leaves the wire tags and the top-level JSON
            // method readable. Ignore methods in incoming frames or payloads.
            match entry.trim_end() {
                header if header.starts_with("[wire ->] ") => outgoing_frame = true,
                header if header.starts_with("[wire <-] ") => outgoing_frame = false,
                "}" => outgoing_frame = false,
                "  \"method\": \"tasks/get\"," | "  \"method\": \"tasks/get\""
                    if outgoing_frame =>
                {
                    task_gets += 1;
                }
                _ => {}
            }
            line.clear();
        }

        let tail_start = length.saturating_sub(TAIL_BYTES);
        stderr.seek(SeekFrom::Start(tail_start))?;
        let mut tail = Vec::new();
        stderr.take(length - tail_start).read_to_end(&mut tail)?;
        eprintln!(
            "piped command acknowledgments observed: {piped_acks}\n\
             task subscription acknowledgment received by client: {subscription_ack_seen}\n\
             background watcher poll attempts: {watcher_polls}, outgoing tasks/get frames: {task_gets}\n\
             --- interactive final task stderr and wire trace (last {} of {length} bytes) ---\n{}",
            tail.len(),
            String::from_utf8_lossy(&tail),
        );
        Ok(())
    }
}

impl Drop for InteractiveTaskDiagnostics {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "--- interactive final task timeline ---\n{}\n\
                 task subscription fixture marker observed: {}",
                self.timeline.join("\n"),
                self.subscription_marker_seen,
            );
            if let Err(error) = self.report_stderr() {
                eprintln!("could not read interactive stderr: {error}");
            }
            eprintln!("--- end interactive final task diagnostics ---");
        }
    }
}

async fn exercise_interactive_final_task(http: &HttpFixture) {
    // A file lets a timeout report the log without waiting for process exit.
    let mut diagnostics = InteractiveTaskDiagnostics {
        started: Instant::now(),
        timeline: Vec::new(),
        subscription_marker_seen: false,
        stderr: tempfile::NamedTempFile::new().expect("create interactive stderr capture"),
    };
    let mut command = traced_http_repl_command(
        &http.url,
        &[
            "--protocol",
            "2026-07-28",
            "--no-history",
            "--color",
            "never",
            "--trace",
        ],
    );
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(
            diagnostics
                .stderr
                .reopen()
                .expect("open stderr capture for REPL"),
        )
        .kill_on_drop(true);
    let mut child = command.spawn().expect("spawn interactive final mcp-repl");
    let mut stdin = child.stdin.take().expect("interactive stdin");
    let mut stdout = child.stdout.take().expect("interactive stdout");
    // Prove the REPL is reading and dispatching piped commands before
    // starting the task. Writing immediately after spawn made the old test
    // depend on startup scheduling, and its subscription marker was already
    // satisfied by the final protocol's surface subscription.
    diagnostics.write_command(&mut stdin, "jobs").await;
    let mut stdout_capture = Vec::new();
    wait_for_output(
        &mut stdout,
        &mut stdout_capture,
        "no background tasks",
        "interactive final readiness",
    )
    .await;
    diagnostics.record("observed readiness command output");
    diagnostics
        .write_command(&mut stdin, "slow_add a=2 b=3 &")
        .await;
    wait_for_output(
        &mut stdout,
        &mut stdout_capture,
        "started",
        "interactive final task start",
    )
    .await;
    diagnostics.record("observed task start output");
    // One long-lived subscription follows surface changes and a second,
    // task-scoped subscription follows this task. Counting them prevents the
    // surface stream from impersonating proof that the task watcher opened.
    wait_for_file_count(&http.subscription_file, 2, "final task subscription").await;
    diagnostics.subscription_marker_seen = true;
    diagnostics.record("observed task subscription fixture marker");
    diagnostics
        .write_command(&mut stdin, "builtin wait 1")
        .await;
    wait_for_output(
        &mut stdout,
        &mut stdout_capture,
        "status=completed",
        "interactive final task completion",
    )
    .await;
    diagnostics.record("observed builtin wait completion output");

    diagnostics.write_command(&mut stdin, "jobs").await;
    diagnostics.write_command(&mut stdin, "quit").await;
    drop(stdin);
    let status = tokio::time::timeout(CASE_TIMEOUT, child.wait())
        .await
        .expect("interactive final case timed out")
        .expect("wait for interactive final case");
    stdout
        .read_to_end(&mut stdout_capture)
        .await
        .expect("drain interactive stdout");
    let stdout = String::from_utf8_lossy(&stdout_capture);
    // The panic guard prints the bounded stderr and wire trace once.
    assert!(
        status.success(),
        "interactive final task failed with {status}\nstdout:\n{stdout}"
    );
    assert!(stdout.contains("started"), "{stdout}");
    assert!(stdout.contains("completed"), "{stdout}");
}

async fn exercise_final_wait_reconnect(fixture: &Path, temp: &TempDir) {
    let http =
        HttpFixture::start_configured(fixture, temp, None, None, Some("http-wait-reconnect")).await;
    let proxy = DropFirstRequestProxy::start_dropping(&http.url, Some("tasks/get")).await;
    // Exec mode leaves task polling to wait. The proxy resets the first
    // tasks/get socket as soon as the request arrives, without forwarding it.
    let waited = run_http_traced(
        &proxy.url,
        "final wait after a dropped task read",
        &[
            "--protocol",
            "2026-07-28",
            "--header",
            "Connection: close",
            "--color",
            "never",
            "--exec",
            "slow_add a=2 b=3 &",
            "--exec",
            "builtin wait 1",
        ],
    )
    .await;
    assert_success(&waited, "final wait after a dropped task read");
    let stdout = String::from_utf8_lossy(&waited.stdout);
    let stderr = String::from_utf8_lossy(&waited.stderr);
    assert!(stdout.contains("status=completed"), "{stdout}");
    assert!(stdout.contains("\n5\n"), "{stdout}");
    assert_eq!(proxy.dropped.load(Ordering::SeqCst), 1);
    assert_eq!(stderr.matches("[reconnected]").count(), 1, "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&http.tool_calls_file).expect("read task start count"),
        "1",
        "recovery must only repeat the task read"
    );
    proxy.shutdown().await;
    http.shutdown().await;
}

async fn exercise_http(fixture: &Path, temp: &TempDir) {
    let http = HttpFixture::start(fixture, temp).await;
    let first_request = DropFirstRequestProxy::start(&http.url).await;
    let recovered = run_http_traced(
        &first_request.url,
        "first HTTP handshake request dropped",
        &["--json", "--exec", "add a=20 b=22"],
    )
    .await;
    assert_success(&recovered, "first HTTP handshake request dropped");
    let values = json_lines(&recovered, "first HTTP handshake request dropped");
    assert_eq!(values.len(), 1);
    assert_eq!(
        values[0].pointer("/content/0/text"),
        Some(&serde_json::json!("42"))
    );
    assert_eq!(first_request.dropped.load(Ordering::SeqCst), 1);
    assert!(
        first_request.accepted.load(Ordering::SeqCst) >= 2,
        "recovery must open a fresh TCP connection"
    );
    assert_eq!(
        std::fs::read_to_string(&http.tool_calls_file)
            .expect("read first-handshake tool-call count"),
        "1",
        "the recovered command must reach the server exactly once"
    );
    first_request.shutdown().await;

    let reconnecting = HttpFixture::start_with_reconnect(fixture, temp).await;
    let restored = run_http_traced(
        &reconnecting.url,
        "resource subscription reconnect",
        &[
            "--json",
            "--exec",
            "subscribe fixture://guide",
            "--exec",
            "add a=20 b=22",
        ],
    )
    .await;
    assert_success(&restored, "resource subscription reconnect");
    let values = json_lines(&restored, "resource subscription reconnect");
    assert_eq!(values.len(), 2);
    assert_eq!(values[0]["subscribe"], "fixture://guide");
    assert_eq!(
        values[1].pointer("/content/0/text"),
        Some(&serde_json::json!("42"))
    );
    assert_eq!(
        std::fs::read_to_string(&reconnecting.resource_subscriptions_file)
            .expect("read resource subscription count"),
        "2",
        "the active resource subscription must be sent once initially and once on reconnect"
    );
    assert!(
        String::from_utf8_lossy(&restored.stderr).contains("[reconnected]"),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&reconnecting.tool_calls_file)
            .expect("read transient HTTP tool-call count"),
        "2",
        "one failed HTTP request and one retry should reach the server"
    );
    reconnecting.shutdown().await;

    let unavailable = HttpFixture::start_always_unavailable(fixture, temp).await;
    let failed = run_http_traced(
        &unavailable.url,
        "persistent HTTP 503",
        &["--json", "--exec", "add a=20 b=22"],
    )
    .await;
    assert_status(&failed, 4, "persistent HTTP 503");
    let values = json_lines(&failed, "persistent HTTP 503");
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["kind"], "transport");
    assert_eq!(
        std::fs::read_to_string(&unavailable.tool_calls_file)
            .expect("read persistent HTTP tool-call count"),
        "2",
        "the reconnect path must retry exactly once"
    );
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(stderr.contains("[reconnected]"), "{stderr}");
    assert!(
        stderr.contains("still no session after reconnecting"),
        "{stderr}"
    );
    unavailable.shutdown().await;

    let switching = HttpFixture::start_for_switching(fixture, temp).await;
    exercise_in_repl_connect(fixture, &switching.url, temp).await;
    switching.shutdown().await;

    exercise_imported_http_config(&http, temp).await;

    let stable = run_http(
        &http.url,
        "stable HTTP",
        &[
            "--protocol",
            "stable",
            "--verbose",
            "--exec",
            "prompt greet name=Grace",
            "--exec",
            "announce",
        ],
    )
    .await;
    assert_success(&stable, "stable HTTP");
    let stdout = String::from_utf8_lossy(&stable.stdout);
    let stderr = String::from_utf8_lossy(&stable.stderr);
    assert!(stdout.contains("protocol 2025-11-25"), "{stdout}");
    assert!(stdout.contains("Please greet Grace warmly."), "{stdout}");
    assert!(stderr.contains("fixture announcement"), "{stderr}");

    let final_ = run_http(
        &http.url,
        "final HTTP",
        &[
            "--protocol",
            "2026-07-28",
            "--json",
            "--exec",
            "add a=40 b=2",
            "--exec",
            "read fixture://guide",
        ],
    )
    .await;
    assert_success(&final_, "final HTTP");
    let stdout = String::from_utf8_lossy(&final_.stdout);
    assert!(stdout.contains("42"), "{stdout}");
    assert!(stdout.contains("fixture resource body"), "{stdout}");

    exercise_interactive_final_task(&http).await;
    http.shutdown().await;
}

#[cfg(unix)]
async fn exercise_bearer_fd(fixture: &Path, temp: &TempDir) {
    const SECRET: &str = "fd-only-secret-88";
    let http = HttpFixture::start_with_bearer(fixture, temp, SECRET).await;
    let config = temp.path().join("bearer-fd.toml");
    std::fs::write(&config, "").expect("write empty bearer-fd config");
    let config = config.display().to_string();

    // `libc::pipe` leaves the read side inheritable. The secret is pipe data,
    // never an argument or an environment value in the mcp-repl process.
    let inherited = inherited_bearer_pipe(format!("{SECRET}\r\n").as_bytes());
    let descriptor = inherited.as_raw_fd().to_string();
    let mut command = repl_command();
    command
        .args([
            "--json",
            "--trace",
            "--no-history",
            "--config",
            &config,
            "--bearer-fd",
            &descriptor,
            "--exec",
            "tools",
            "--http",
            &http.url,
        ])
        .env_remove("MCP_BEARER")
        .env("RUST_LOG", "debug");
    let output = run(command, "bearer from inherited descriptor", CASE_TIMEOUT).await;
    drop(inherited);
    assert_success(&output, "bearer from inherited descriptor");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains(SECRET), "secret reached stdout: {stdout}");
    assert!(!stderr.contains(SECRET), "secret reached stderr: {stderr}");
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        "",
        "the ephemeral bearer must not be saved to the profile file"
    );
    http.shutdown().await;

    // CLI conflicts are rejected before reading the descriptor, and no
    // network connection is attempted when another source is present.
    let inherited = inherited_bearer_pipe(b"fd-secret");
    let descriptor = inherited.as_raw_fd().to_string();
    let mut conflict = repl_command();
    conflict.args([
        "--json",
        "--bearer-fd",
        &descriptor,
        "--bearer",
        "other-secret",
        "--exec",
        "tools",
        "--http",
        "http://127.0.0.1:9/",
    ]);
    let conflict = run(conflict, "conflicting bearer sources", CASE_TIMEOUT).await;
    drop(inherited);
    assert_status(&conflict, 2, "conflicting bearer sources");
    let values = json_lines(&conflict, "conflicting bearer sources");
    assert_eq!(values[0]["kind"], "usage");
    let error = values[0]["error"].as_str().unwrap();
    assert!(error.contains("--bearer-fd") && error.contains("--bearer"));
    assert!(!error.contains("fd-secret") && !error.contains("other-secret"));

    // Every malformed descriptor shape is a local usage failure. Regular
    // files keep the oversized case deterministic even on systems whose pipe
    // buffer is smaller than the test input.
    assert_bearer_fd_usage_error(0, "reserved", "stdio-reserved bearer descriptor").await;
    assert_bearer_fd_usage_error(i32::MAX, "not open", "closed bearer descriptor").await;
    let invalid_utf8 = inherited_bearer_file(&[0xff, 0xfe]);
    assert_bearer_fd_usage_error(
        invalid_utf8.as_raw_fd(),
        "UTF-8",
        "non-UTF-8 bearer descriptor",
    )
    .await;
    drop(invalid_utf8);
    let oversized = inherited_bearer_file(&vec![b'x'; 16 * 1024 + 1]);
    assert_bearer_fd_usage_error(
        oversized.as_raw_fd(),
        "input limit",
        "oversized bearer descriptor",
    )
    .await;
    drop(oversized);

    // A native bearer_env declaration is a conflict even when it is unset:
    // resolution must not try to load a credential that cannot be selected.
    let profile = temp.path().join("bearer-fd-profile.toml");
    std::fs::write(
        &profile,
        "[servers.secure]\nurl = \"http://127.0.0.1:9/\"\nbearer_env = \"PROFILE_TOKEN\"\n",
    )
    .unwrap();
    let inherited = inherited_bearer_pipe(b"fd-secret");
    let descriptor = inherited.as_raw_fd().to_string();
    let profile = profile.display().to_string();
    let mut profile_conflict = repl_command();
    profile_conflict
        .args([
            "--json",
            "--config",
            &profile,
            "--bearer-fd",
            &descriptor,
            "--exec",
            "tools",
            "--server",
            "secure",
        ])
        .env_remove("PROFILE_TOKEN")
        .env_remove("MCP_BEARER");
    let profile_conflict = run(profile_conflict, "profile bearer conflict", CASE_TIMEOUT).await;
    drop(inherited);
    assert_status(&profile_conflict, 2, "profile bearer conflict");
    let values = json_lines(&profile_conflict, "profile bearer conflict");
    let error = values[0]["error"].as_str().unwrap();
    assert!(error.contains("profile `bearer_env`"), "{error}");
    assert!(!error.contains("fd-secret"));
}

// Fixture inputs have the same explicit size bound as production. The older
// bundle setup only substitutes a known version in known text files; it does
// not need a general receipt parser or receipt-controlled filesystem paths.
fn read_plugin_text(path: &Path) -> String {
    use std::io::Read;
    const LIMIT: u64 = 1024 * 1024;
    let mut text = String::new();
    std::fs::File::open(path)
        .unwrap()
        .take(LIMIT + 1)
        .read_to_string(&mut text)
        .unwrap();
    assert!(text.len() as u64 <= LIMIT, "fixture input exceeds limit");
    text
}

// Model a receipt and provider cache created by a previous executable.
fn simulate_older_plugin_bundle(state: &Path, profile: &Path, provider: &str, version: &str) {
    let old_version = "0.0.1+bundle.old";
    let cache_name = |version: &str| {
        if provider == "claude" {
            version.replace('+', "-")
        } else {
            version.to_owned()
        }
    };
    let cache_root = profile.join("plugins/cache/mcp-repl-bundled/mcp-repl");
    let old_cache = cache_root.join(cache_name(old_version));
    std::fs::rename(cache_root.join(cache_name(version)), &old_cache).unwrap();
    let source = state.join(provider);
    let catalog = if provider == "claude" {
        ".claude-plugin/marketplace.json"
    } else {
        ".agents/plugins/marketplace.json"
    };
    for path in [
        source.join(catalog),
        source.join("plugins/mcp-repl/.claude-plugin/plugin.json"),
        source.join("plugins/mcp-repl/plugin.json"),
        source.join("plugins/mcp-repl/skills/mcp-repl/SKILL.md"),
        old_cache.join(".claude-plugin/plugin.json"),
        old_cache.join("plugin.json"),
        old_cache.join("skills/mcp-repl/SKILL.md"),
        state.join(format!("{provider}.json")),
    ] {
        let text = read_plugin_text(&path);
        // Skills/catalogs have no version; plugin manifests/receipt must contain it.
        if !matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("SKILL.md" | "marketplace.json")
        ) {
            assert!(text.contains(version), "fixture version missing");
        }
        std::fs::write(path, text.replace(version, old_version)).unwrap();
    }
    std::fs::write(profile.join("installed"), old_version).unwrap();
}

async fn exercise_plugin_manager(fixture: &Path, temp: &TempDir) {
    #[cfg(not(windows))]
    let root = temp.path().canonicalize().unwrap().join("plugin workspace");
    #[cfg(windows)]
    let root = temp.path().join("plugin workspace");
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["claude", "codex", "plugin"] {
        std::fs::copy(
            fixture,
            bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
        )
        .unwrap();
    }
    let state = root.join("state");
    let claude = root.join("claude-profile");
    let codex = root.join("codex-profile");
    #[cfg(unix)]
    let (selected_state, selected_claude) = {
        // Resolve the selected state and profile roots, including missing
        // components below a linked directory.
        let state_link = root.join("state-link");
        let profile_link = root.join("profile-link");
        std::os::unix::fs::symlink(&root, &state_link).unwrap();
        std::os::unix::fs::symlink(&root, &profile_link).unwrap();
        (
            state_link.join("state"),
            profile_link.join("claude-profile"),
        )
    };
    #[cfg(not(unix))]
    let (selected_state, selected_claude) = (state.clone(), claude.clone());
    let isolated = || {
        let mut command = repl_command();
        command
            .current_dir(&root)
            .env("PATH", &bin)
            .env("HOME", &root)
            .env("USERPROFILE", &root)
            .env("APPDATA", &root)
            .env("LOCALAPPDATA", &selected_state)
            .env("XDG_CONFIG_HOME", &root)
            .env("XDG_STATE_HOME", &selected_state)
            .env("CLAUDE_CONFIG_DIR", &selected_claude)
            .env("CODEX_HOME", &codex)
            .env("MCP_REPL_PLUGIN_FIXTURE", &root);
        command
    };
    for (args, code, output_fragment) in [
        (&["--help"][..], 0, "plugin"),
        (&["plugin", "--help"], 0, "uninstall"),
        (&["plugin", "install", "--help"], 0, "--provider"),
        (&["plugin", "invalid-action"], 2, "invalid-action"),
        (&["plugin", "install"], 2, "require --provider"),
        (
            &["--bearer-fd", "999", "plugin", "status"],
            2,
            "--bearer-fd is not applicable",
        ),
        (&["--json", "plugin", "--json", "status"], 0, "unmanaged"),
        (
            &[
                "plugin",
                "install",
                "--provider",
                "both",
                "--dry-run",
                "--json",
            ],
            0,
            "dry-run",
        ),
    ] {
        let mut command = isolated();
        command.args(args);
        let output = run(command, "offline plugin route", CASE_TIMEOUT).await;
        assert_status(&output, code, "offline plugin route");
        let text = if code == 0 {
            &output.stdout
        } else {
            &output.stderr
        };
        assert!(
            String::from_utf8_lossy(text).contains(output_fragment),
            "{args:?}: {output:?}"
        );
    }
    assert!(!state.exists());
    assert!(!root.join("claude-trace").exists());
    assert!(!root.join("codex-trace").exists());

    assert!(!claude.exists());
    assert!(!codex.exists());

    let mut raw = isolated();
    raw.args(["--", "plugin", "--help", "literal argument", "--"])
        .env("MCP_REPL_FIXTURE_EXIT_FILE", root.join("raw-exit"));
    let output = run(raw, "explicit raw plugin executable", CASE_TIMEOUT).await;
    assert_success(&output, "explicit raw plugin executable");
    assert!(root.join("raw-exit").is_file());

    let profile = root.join("profile.toml");
    std::fs::write(
        &profile,
        format!(
            "[servers.fixture]\ntransport = \"stdio\"\ncommand = [{}]\n",
            serde_json::to_string(&fixture.display().to_string()).unwrap()
        ),
    )
    .unwrap();
    let mut generated = isolated();
    generated
        .arg("--config")
        .arg(profile)
        .args(["--server", "fixture", "--json", "plugin"]);
    let output = run(generated, "generated plugin tool", CASE_TIMEOUT).await;
    assert_success(&output, "generated plugin tool");
    assert!(String::from_utf8_lossy(&output.stdout).contains("server tool: plugin"));
    assert!(!root.join("claude-trace").exists());
    assert!(!root.join("codex-trace").exists());

    let mut both = isolated();
    both.args(["plugin", "install", "--provider", "both", "--json"])
        .env("MCP_BEARER", "synthetic-do-not-inherit")
        .env("MCP_REPL_PLUGIN_FIXTURE_FAIL_CODEX", "1");
    let output = run(both, "partial plugin install", CASE_TIMEOUT).await;
    assert_status(&output, 3, "partial plugin install");
    let partial = &json_lines(&output, "partial plugin install")[0];
    assert_eq!(
        partial["providers"][0]["outcome"], "installed",
        "report={partial}"
    );
    assert_eq!(partial["providers"][1]["outcome"], "error");
    let version = partial["bundle_version"].as_str().unwrap();

    for (action, provider, expected) in [
        ("install", "codex", "installed"),
        ("install", "both", "unchanged"),
        ("update", "both", "unchanged"),
    ] {
        let mut command = isolated();
        command.args(["plugin", action, "--provider", provider, "--json"]);
        let output = run(command, action, CASE_TIMEOUT).await;
        assert_success(&output, action);
        let report = &json_lines(&output, action)[0];
        for row in report["providers"].as_array().unwrap() {
            assert_eq!(row["outcome"], expected);
        }
    }

    let state_root = state.join("mcp-repl/plugins");
    #[cfg(unix)]
    {
        let foreign = state_root
            .join("codex")
            .join("\u{1b}[2Juntrusted\u{7}\ncodex: installed - forged\t");
        std::fs::write(&foreign, "preserve").unwrap();
        let mut status = isolated();
        status.args(["plugin", "status", "--provider", "codex"]);
        let output = run(status, "sanitize plugin diagnostics", CASE_TIMEOUT).await;
        assert_status(&output, 3, "sanitize plugin diagnostics");
        assert!(!output.stdout.contains(&0x1b));
        assert!(!output.stdout.contains(&0x07));
        assert_eq!(String::from_utf8_lossy(&output.stdout).lines().count(), 1);
        assert!(String::from_utf8_lossy(&output.stdout).contains("unexpected entry"));
        assert_eq!(std::fs::read_to_string(&foreign).unwrap(), "preserve");
        std::fs::remove_file(foreign).unwrap();
    }
    simulate_older_plugin_bundle(&state_root, &claude, "claude", version);
    simulate_older_plugin_bundle(&state_root, &codex, "codex", version);
    let mut update = isolated();
    update.args(["plugin", "update", "--provider", "both", "--json"]);
    let output = run(update, "refresh from an older bundle", CASE_TIMEOUT).await;
    assert_success(&output, "refresh from an older bundle");
    let refreshed = &json_lines(&output, "refresh from an older bundle")[0];
    assert_eq!(refreshed["providers"][0]["outcome"], "updated");
    assert_eq!(refreshed["providers"][1]["outcome"], "updated");
    assert!(
        std::fs::read_to_string(root.join("claude-trace"))
            .unwrap()
            .contains("plugin update mcp-repl@mcp-repl-bundled --scope user")
    );
    assert_eq!(
        std::fs::read_to_string(root.join("codex-trace"))
            .unwrap()
            .matches("plugin add mcp-repl@mcp-repl-bundled")
            .count(),
        2
    );

    let cache_skill = codex
        .join("plugins/cache/mcp-repl-bundled/mcp-repl")
        .join(version)
        .join("skills/mcp-repl/SKILL.md");
    let original = std::fs::read(&cache_skill).unwrap();
    std::fs::write(&cache_skill, "user edit").unwrap();
    let unrelated = claude.join("keep-me");
    std::fs::write(&unrelated, "unrelated data").unwrap();
    let mut uninstall = isolated();
    uninstall.args(["plugin", "uninstall", "--provider", "both", "--json"]);
    let output = run(uninstall, "partial plugin uninstall", CASE_TIMEOUT).await;
    assert_status(&output, 3, "partial plugin uninstall");
    let report = &json_lines(&output, "partial plugin uninstall")[0];
    assert_eq!(report["providers"][0]["outcome"], "uninstalled");
    assert_eq!(report["providers"][1]["outcome"], "error");
    assert_eq!(std::fs::read_to_string(&cache_skill).unwrap(), "user edit");
    std::fs::write(&cache_skill, original).unwrap();

    let mut uninstall = isolated();
    uninstall.args(["plugin", "uninstall", "--provider", "both", "--json"]);
    let output = run(uninstall, "finish plugin uninstall", CASE_TIMEOUT).await;
    assert_success(&output, "finish plugin uninstall");
    let report = &json_lines(&output, "finish plugin uninstall")[0];
    assert_eq!(report["providers"][0]["outcome"], "unchanged");
    assert_eq!(report["providers"][1]["outcome"], "uninstalled");
    assert_eq!(
        std::fs::read_to_string(unrelated).unwrap(),
        "unrelated data"
    );
    assert!(!state.join("mcp-repl/plugins/claude").exists());
    assert!(!state.join("mcp-repl/plugins/codex").exists());

    let claude_cache = claude.join("plugins/cache/mcp-repl-bundled/mcp-repl");
    let current = claude_cache.join(version.replace('+', "-"));
    let old_marker = claude_cache.join("0.0.1-bundle.old/.orphaned_at");
    let current_marker = current.join(".orphaned_at");
    assert!(old_marker.is_file());
    assert!(current_marker.is_file());
    assert!(!codex.join("plugins/cache/mcp-repl-bundled").exists());

    let mut status = isolated();
    status.args(["plugin", "status", "--json"]);
    let output = run(status, "status with retained cache", CASE_TIMEOUT).await;
    assert_success(&output, "status with retained cache");
    for row in json_lines(&output, "status with retained cache")[0]["providers"]
        .as_array()
        .unwrap()
    {
        assert_eq!(row["outcome"], "unmanaged");
    }

    // Verify retained bundled bytes before they can be reused during install.
    let retained_skill = current.join("skills/mcp-repl/SKILL.md");
    let retained = std::fs::read(&retained_skill).unwrap();
    std::fs::write(&retained_skill, "user edit in retained cache").unwrap();
    let before_calls = std::fs::read(root.join("claude-trace")).unwrap();
    let mut reinstall = isolated();
    reinstall.args(["plugin", "install", "--provider", "claude", "--json"]);
    let output = run(reinstall, "reject edited retained cache", CASE_TIMEOUT).await;
    assert_status(&output, 3, "reject edited retained cache");
    assert_eq!(
        std::fs::read(root.join("claude-trace")).unwrap(),
        before_calls
    );
    assert_eq!(
        std::fs::read_to_string(&retained_skill).unwrap(),
        "user edit in retained cache"
    );
    std::fs::write(retained_skill, retained).unwrap();

    // Claude may retain cache data. A second install can use the verified
    // ownership record after the source and registration were removed.
    let mut reinstall = isolated();
    reinstall.args(["plugin", "install", "--provider", "claude", "--json"]);
    let output = run(reinstall, "reinstall with retained cache", CASE_TIMEOUT).await;
    assert_success(&output, "reinstall with retained cache");
    assert_eq!(
        json_lines(&output, "reinstall with retained cache")[0]["providers"][0]["outcome"],
        "installed"
    );

    // Codex removed its cache and ownership receipt. The same state home can
    // manage another profile, even if that profile directory is still absent.
    assert!(!state_root.join("codex.json").exists());
    assert!(state_root.join("codex.lock").is_file());
    let other_codex = root.join("another-codex");
    let mut install = isolated();
    install
        .env("CODEX_HOME", &other_codex)
        .env("MCP_REPL_PLUGIN_FIXTURE_FAIL_AFTER_INSTALL", "1")
        .args(["plugin", "install", "--provider", "codex", "--json"]);
    let output = run(install, "uncertain plugin install", CASE_TIMEOUT).await;
    assert_status(&output, 3, "uncertain plugin install");
    assert!(other_codex.join("installed").is_file());
    let pending = read_plugin_text(&state_root.join("codex.json"));
    assert!(pending.contains("\"plugins/mcp-repl/plugin.json\":"));
    std::fs::remove_file(state_root.join("codex/plugins/mcp-repl/plugin.json")).unwrap();
    let before = std::fs::read(root.join("codex-trace")).unwrap();

    for (args, outcome) in [
        (&["plugin", "status"][..], "pending"),
        (&["plugin", "update", "--dry-run"], "pending"),
        (&["plugin", "install"], "error"),
    ] {
        let mut command = isolated();
        command
            .env("CODEX_HOME", &other_codex)
            .args(args)
            .args(["--provider", "codex", "--json"]);
        let output = run(command, "pending plugin operation", CASE_TIMEOUT).await;
        assert_status(&output, 3, "pending plugin operation");
        let report = &json_lines(&output, "pending plugin operation")[0]["providers"][0];
        assert_eq!(report["outcome"], outcome);
        let message = report["message"].as_str().unwrap();
        assert!(message.contains("previous operation (install)"));
        let reported_receipt = message
            .split_once("Inspect receipt ")
            .and_then(|(_, rest)| rest.rsplit_once(". Inspect the same profile with "))
            .map(|(path, _)| Path::new(path))
            .unwrap_or_else(|| panic!("missing receipt path in {message:?}"));
        assert_eq!(
            reported_receipt.canonicalize().unwrap(),
            state_root.join("codex.json").canonicalize().unwrap()
        );
    }
    assert_eq!(std::fs::read(root.join("codex-trace")).unwrap(), before);

    let default_state = root.join("default-state");
    #[cfg(unix)]
    {
        let real_profile = root.join("linked-default-claude");
        std::fs::create_dir(&real_profile).unwrap();
        std::os::unix::fs::symlink(&real_profile, root.join(".claude")).unwrap();
    }
    for (action, claude_default, expected) in [
        ("install", "unset", "installed"),
        ("install", "empty", "unchanged"),
        ("uninstall", "unset", "uninstalled"),
    ] {
        let mut command = isolated();
        command
            .env("XDG_STATE_HOME", &default_state)
            .env("LOCALAPPDATA", &default_state)
            .env_remove("CODEX_HOME")
            .env("MCP_REPL_PLUGIN_FIXTURE_CLAUDE_DEFAULT", claude_default)
            .args(["plugin", action, "--provider", "both", "--json"]);
        if claude_default == "empty" {
            command.env("CLAUDE_CONFIG_DIR", "");
        } else {
            command.env_remove("CLAUDE_CONFIG_DIR");
        }
        let output = run(
            command,
            "plugin lifecycle with default profiles",
            CASE_TIMEOUT,
        )
        .await;
        assert_success(&output, "plugin lifecycle with default profiles");
        let results =
            &json_lines(&output, "plugin lifecycle with default profiles")[0]["providers"];
        assert_eq!(results[0]["outcome"], expected);
        assert_eq!(results[1]["outcome"], expected);
    }

    let missing_state = root.join("deleted-profile-state");
    let missing_profile = root.join("deleted-profile");
    let mut install = isolated();
    install
        .env("XDG_STATE_HOME", &missing_state)
        .env("LOCALAPPDATA", &missing_state)
        .env("CODEX_HOME", &missing_profile)
        .args(["plugin", "install", "--provider", "codex", "--json"]);
    let output = run(install, "install before profile deletion", CASE_TIMEOUT).await;
    assert_success(&output, "install before profile deletion");
    std::fs::remove_dir_all(&missing_profile).unwrap();
    let before = std::fs::read(root.join("codex-trace")).unwrap();
    let mut uninstall = isolated();
    uninstall
        .env("XDG_STATE_HOME", &missing_state)
        .env("LOCALAPPDATA", &missing_state)
        .env("CODEX_HOME", &missing_profile)
        .args(["plugin", "uninstall", "--provider", "codex", "--json"]);
    let output = run(uninstall, "uninstall missing managed profile", CASE_TIMEOUT).await;
    assert_status(&output, 3, "uninstall missing managed profile");
    assert!(String::from_utf8_lossy(&output.stdout).contains("missing"));
    assert_eq!(std::fs::read(root.join("codex-trace")).unwrap(), before);
    assert!(missing_state.join("mcp-repl/plugins/codex.json").is_file());
    assert!(missing_state.join("mcp-repl/plugins/codex").is_dir());
}

/// The generators run before anything connects, so they need no server, no
/// config file, and no terminal. That is the property a packaging script
/// depends on, and it only holds at the process boundary.
async fn exercise_generators() {
    // Each shell spells a long option its own way: bash and zsh emit
    // `--protocol`, fish emits `-l protocol`.
    //
    // The bash marker is the `complete -F` builtin rather than the generated
    // function name. clap_complete renamed that function from `_mcp-repl` to
    // `_mcp__repl` in 4.6.9, which broke this case while the script itself
    // stayed correct: it defines the function and registers it under the same
    // name. Pinning the name here tests clap_complete's spelling rather than
    // the script's shape.
    for (shell, marker, protocol_flag, demo_flag) in [
        ("bash", "complete -F", "--protocol", "--demo"),
        ("zsh", "#compdef mcp-repl", "--protocol", "--demo"),
        ("fish", "complete -c mcp-repl", "-l protocol", "-l demo"),
    ] {
        let mut command = repl_command();
        command.args(["--completions", shell]);
        let output = run(command, &format!("completions {shell}"), CASE_TIMEOUT).await;
        assert_success(&output, &format!("completions {shell}"));
        let script = String::from_utf8_lossy(&output.stdout);
        assert!(
            script.contains(marker),
            "{shell} completion does not look like a {shell} script:\n{script}"
        );
        // The flags a user actually reaches for, from the live command
        // definition rather than a snapshot that could drift.
        assert!(
            script.contains(protocol_flag),
            "{shell} completion lost {protocol_flag}"
        );
        assert!(
            script.contains(demo_flag),
            "{shell} completion lost {demo_flag}"
        );
        assert!(script.contains("plugin"), "{shell} completion lost plugin");
        assert!(
            String::from_utf8_lossy(&output.stderr).is_empty(),
            "a generator must leave stdout clean and say nothing on stderr"
        );
    }

    let mut command = repl_command();
    command.arg("--man");
    let output = run(command, "man page", CASE_TIMEOUT).await;
    assert_success(&output, "man page");
    let roff = String::from_utf8_lossy(&output.stdout);
    for section in [
        ".SH NAME",
        ".SH SYNOPSIS",
        ".SH DESCRIPTION",
        ".SH OPTIONS",
        ".SH \"REPL BUILT-INS\"",
        ".SH \"PLUGIN MANAGEMENT\"",
    ] {
        assert!(roff.contains(section), "man page has no {section}");
    }
    assert!(roff.contains("mcp-repl"));
    assert!(roff.contains("connect demo"));
    assert!(roff.contains("bench get_downloads"));
    assert!(roff.contains("surface/v1"));

    let mut command = repl_command();
    command.args([
        "--demo",
        "--json",
        "--exec",
        "help wait",
        "--exec",
        "help surface",
        "--exec",
        "help snapshot",
    ]);
    let output = run(command, "JSON built-in help", CASE_TIMEOUT).await;
    assert_success(&output, "JSON built-in help");
    let values = json_lines(&output, "JSON built-in help");
    assert_eq!(values.len(), 3);
    assert_eq!(values[0]["name"], "wait");
    assert!(
        values[0]["details"]
            .as_array()
            .is_some_and(|details| !details.is_empty())
    );
    assert_eq!(values[0]["examples"][1], "wait --timeout 30");
    assert_eq!(values[1]["usage"], "surface [--brief]");
    assert_eq!(values[1]["examples"][0], "mcp-repl --demo --json surface");
    let snapshot = values[2]["description"].as_str().unwrap();
    assert!(snapshot.contains("compatibility contract for `validate`"));
    assert!(snapshot.contains("`surface` or `describe`"));
}

/// Explicit connection selectors reserve their positional tail for a second,
/// surface-driven clap pass whose vocabulary mirrors the REPL.
async fn exercise_generated_cli(fixture: &Path, temp: &TempDir) {
    // With demo selected, import-looking command names must not open a
    // file or resolve its environment before clap rejects the command.
    let invalid_import = temp.path().join("generated-demo-invalid.json");
    std::fs::write(&invalid_import, "not JSON").unwrap();
    for path in [
        invalid_import,
        temp.path().join("generated-demo-missing.json"),
    ] {
        let selector = format!("{}:entry", path.display());
        let mut command = repl_command();
        command.args(["--demo", "--json", &selector]);
        let output = run(command, "demo import-looking command", CASE_TIMEOUT).await;
        assert_status(&output, 2, "demo import-looking command");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("unrecognized subcommand"), "{stderr}");
    }

    let mut command = repl_command();
    command.args([
        "--demo",
        "--json",
        "echo",
        "--message=hello world",
        "--repeat=2",
    ]);
    let output = run(command, "generated tool invocation", CASE_TIMEOUT).await;
    assert_success(&output, "generated tool invocation");
    let values = json_lines(&output, "generated tool invocation");
    assert_eq!(
        values[0].pointer("/content/0/text"),
        Some(&serde_json::json!("hello world hello world"))
    );

    let mut command = repl_command();
    command.args(["--demo", "--color", "never", "tool", "--help"]);
    let output = run(command, "generated tool listing", CASE_TIMEOUT).await;
    assert_success(&output, "generated tool listing");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("SERVER TOOLS:"), "{stdout}");
    assert!(stdout.contains("echo"), "{stdout}");

    let mut command = repl_command();
    command.args(["--demo", "--color", "never", "echo", "--repeat=2"]);
    let output = run(command, "generated required flag", CASE_TIMEOUT).await;
    assert_status(&output, 2, "generated required flag");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--message <STRING>"),
        "clap must enforce the live schema's required field"
    );

    let mut command = repl_command();
    command.args(["--demo", "--json", "read", "note://status"]);
    let output = run(command, "generated resource read", CASE_TIMEOUT).await;
    assert_success(&output, "generated resource read");
    assert_eq!(
        json_lines(&output, "generated resource read")[0].pointer("/contents/0/text"),
        Some(&serde_json::json!("all quiet on the demo server"))
    );

    let mut command = repl_command();
    command.args(["--demo", "--json", "prompt", "greet", "--name=Ada"]);
    let output = run(command, "generated prompt", CASE_TIMEOUT).await;
    assert_success(&output, "generated prompt");
    assert_eq!(
        json_lines(&output, "generated prompt")[0].pointer("/messages/0/content/text"),
        Some(&serde_json::json!("Please greet Ada warmly."))
    );
    // Generated arguments are literal argv, including characters with meaning
    // in the REPL and actual control characters, not JSON-escaped source text.
    let literal = "true 123 null \"' \\ \n\t $unbound | .text && fail ; &";
    let mut command = repl_command();
    command.args(["--demo", "--json", "echo", "--message", literal]);
    let output = run(command, "generated literal input", CASE_TIMEOUT).await;
    assert_success(&output, "generated literal input");
    let values = json_lines(&output, "generated literal input");
    assert_eq!(values.len(), 1);
    assert_eq!(
        values[0].pointer("/content/0/text"),
        Some(&serde_json::json!(literal))
    );

    let config = temp.path().join("generated.toml");
    std::fs::write(&config, format!(
        "[servers.generated]\ntransport = \"stdio\"\ncommand = [{}]\n[servers.generated.aliases]\nadd = \"fail\"\n",
        serde_json::to_string(&fixture.display().to_string()).unwrap()
    )).unwrap();
    let config = config.display().to_string();
    let imported = temp.path().join("generated.json");
    std::fs::write(
        &imported,
        serde_json::json!({"mcpServers": {"fixture": {"command": fixture}}}).to_string(),
    )
    .unwrap();
    let selector = format!("{}:fixture", imported.display());

    // Explicit profiles and imports can generate commands. Profile aliases
    // cannot silently replace a discovered tool. Each child shuts down cleanly.
    for (label, selector, trust) in [
        ("generated profile", "generated", false),
        ("generated import", selector.as_str(), true),
    ] {
        let exit_file = temp.path().join(format!("{label}.exit"));
        let mut command = repl_command();
        command.args(["--config", &config, "--server", selector, "--json"]);
        if trust {
            command.arg("--trust-import");
        }
        command
            .args(["add", "--a", "-3", "--b=5"])
            .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
        let output = run(command, label, CASE_TIMEOUT).await;
        assert_success(&output, label);
        assert_eq!(
            json_lines(&output, label)[0].pointer("/content/0/text"),
            Some(&serde_json::json!("2"))
        );
        assert_eq!(wait_for_file(&exit_file, label).await, "clean");
    }
    let mut refused = repl_command();
    refused.args(["--server", &selector, "--json", "add", "--a=1", "--b=2"]);
    let output = run(refused, "generated untrusted import", CASE_TIMEOUT).await;
    assert_status(&output, 2, "generated untrusted import");
    assert!(String::from_utf8_lossy(&output.stdout).contains("--trust-import"));

    // No command still means interactive mode with an explicit selector.
    let mut interactive = repl_command();
    interactive.args([
        "--config",
        &config,
        "--server",
        "generated",
        "--no-history",
        "--color",
        "never",
    ]);
    let output = run_with_input(
        interactive,
        "tool add a=2 b=3\nquit\n",
        "generated profile interactive",
        CASE_TIMEOUT,
    )
    .await;
    assert_success(&output, "generated profile interactive");
    assert!(String::from_utf8_lossy(&output.stdout).contains('5'));

    // Offline help cannot connect to even an invalid explicit target.
    let mut offline = repl_command();
    offline.args(["--http", "http://127.0.0.1:1/mcp", "--help"]);
    assert_success(
        &run(offline, "offline root help", CASE_TIMEOUT).await,
        "offline root help",
    );
    let exit_file = temp.path().join("generated-help.exit");
    let mut help = repl_command();
    help.args([
        "--config",
        &config,
        "--server",
        "generated",
        "add",
        "--help",
    ])
    .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    assert_success(
        &run(help, "generated connected help", CASE_TIMEOUT).await,
        "generated connected help",
    );
    assert_eq!(
        wait_for_file(&exit_file, "generated help shutdown").await,
        "clean"
    );

    // Raw child arguments retain their original boundaries, including values
    // that look like generated commands or global mcp-repl flags.
    let raw = ["echo", "--message=child value", "--demo", "--json"];
    let mut command = repl_command();
    command
        .args(["--json", "-e", "process_info", "--"])
        .arg(fixture)
        .args(raw);
    let output = run(command, "raw stdio argv", CASE_TIMEOUT).await;
    assert_success(&output, "raw stdio argv");
    let values = json_lines(&output, "raw stdio argv");
    let process: serde_json::Value =
        serde_json::from_str(values[0]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(process["argv"], serde_json::json!(raw));

    let http =
        HttpFixture::start_configured(fixture, temp, None, None, Some("generated-http")).await;
    let mut command = repl_command();
    command.args([
        "--http",
        &http.url,
        "--json",
        "inspect_args",
        "--text",
        literal,
        "--enabled=false",
        "--nested={\"items\":[1,null]}",
    ]);
    let output = run(command, "generated HTTP literal object", CASE_TIMEOUT).await;
    assert_success(&output, "generated HTTP literal object");
    let values = json_lines(&output, "generated HTTP literal object");
    let args: serde_json::Value =
        serde_json::from_str(values[0]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        args,
        serde_json::json!({"text":literal, "enabled":false, "nested":{"items":[1,null]}})
    );
    let mut command = repl_command();
    command.args(["--http", &http.url, "--json", "plugin"]);
    let output = run(command, "generated HTTP plugin tool", CASE_TIMEOUT).await;
    assert_success(&output, "generated HTTP plugin tool");
    assert_eq!(
        json_lines(&output, "generated HTTP plugin tool")[0]["content"][0]["text"],
        "server tool: plugin"
    );

    let imported_http = temp.path().join("generated-http.json");
    std::fs::write(
        &imported_http,
        serde_json::json!({"mcpServers": {"remote": {
            "type":"http", "url":"http://127.0.0.1:1/mcp"
        }}})
        .to_string(),
    )
    .unwrap();
    let selector = format!("{}:remote", imported_http.display());
    let mut command = repl_command();
    command.args([
        "--trust-import",
        "--server",
        &selector,
        "--http",
        &http.url,
        "--json",
        "add",
        "--a=20",
        "--b=22",
    ]);
    let output = run(command, "generated retargeted HTTP import", CASE_TIMEOUT).await;
    assert_success(&output, "generated retargeted HTTP import");
    assert_eq!(
        json_lines(&output, "generated retargeted HTTP import")[0].pointer("/content/0/text"),
        Some(&serde_json::json!("42"))
    );

    // Explicit namespaces and raw JSON use the same dispatch as -e.
    for (tail, text) in [
        (vec!["tool", "wait", "--a=1", "--b=2"], "server wait: 3"),
        (vec!["tool", "tool"], "server tool: tool"),
        (vec!["call", "add", "{\"a\":20,\"b\":22}"], "42"),
    ] {
        let mut command = repl_command();
        command.args(["--http", &http.url, "--json"]).args(tail);
        let output = run(command, "generated explicit dispatch", CASE_TIMEOUT).await;
        assert_success(&output, "generated explicit dispatch");
        assert_eq!(
            json_lines(&output, "generated explicit dispatch")[0].pointer("/content/0/text"),
            Some(&serde_json::json!(text))
        );
    }
    let snapshot = temp.path().join("generated-add.schema.json");
    let snapshot_string = snapshot.display().to_string();
    let mut command = repl_command();
    command.args([
        "--http",
        &http.url,
        "--json",
        "snapshot",
        "add",
        &snapshot_string,
    ]);
    assert_success(
        &run(command, "generated snapshot", CASE_TIMEOUT).await,
        "generated snapshot",
    );
    let mut contract: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&snapshot).unwrap()).unwrap();
    contract["inputSchema"]["properties"]["a"]["type"] = serde_json::json!("string");
    std::fs::write(&snapshot, contract.to_string()).unwrap();
    let before = std::fs::read_to_string(&http.tool_calls_file).unwrap();
    for tail in [
        vec!["add", "--help"],
        vec!["add", "--a=1"],
        vec!["add", "--a=1", "--a=2", "--b=3"],
        vec!["add", "--a=1", "--b=2", "--json"],
        vec!["add", "--unknown=1"],
        vec!["not-a-tool"],
        vec!["call", "add", "{invalid json"],
        vec!["builtin", "wait"],
        vec!["wait", "--a=1", "--b=2"],
    ] {
        let expected = if tail.contains(&"--help") { 0 } else { 2 };
        let mut command = repl_command();
        command.args(["--http", &http.url, "--json"]).args(tail);
        let output = run(command, "generated HTTP help or rejection", CASE_TIMEOUT).await;
        assert_status(&output, expected, "generated HTTP help or rejection");
        assert_eq!(
            std::fs::read_to_string(&http.tool_calls_file).unwrap(),
            before,
            "help or invalid argv called a tool"
        );
    }
    let mut guarded = repl_command();
    guarded.args([
        "--http",
        &http.url,
        "--json",
        "--schema-contract",
        &snapshot_string,
        "add",
        "--a=1",
        "--b=2",
    ]);
    assert_status(
        &run(guarded, "generated schema contract guard", CASE_TIMEOUT).await,
        1,
        "generated schema contract guard",
    );
    assert_eq!(
        std::fs::read_to_string(&http.tool_calls_file).unwrap(),
        before
    );
    let mut mixed = repl_command();
    mixed.args(["--http", &http.url, "-e", "fail", "add", "--a=1", "--b=2"]);
    assert_status(
        &run(mixed, "generated and exec conflict", CASE_TIMEOUT).await,
        2,
        "generated and exec conflict",
    );
    assert_eq!(
        std::fs::read_to_string(&http.tool_calls_file).unwrap(),
        before
    );
    let mut failed = repl_command();
    failed.args(["--http", &http.url, "--json", "fail"]);
    assert_status(
        &run(failed, "generated tool error", CASE_TIMEOUT).await,
        3,
        "generated tool error",
    );
    http.shutdown().await;

    // A lone positional native profile after --http is a documented auth
    // retarget, even with -e. It must not become a same-named tool call.
    let http = HttpFixture::start_configured(
        fixture,
        temp,
        Some("synthetic-generated-token"),
        None,
        Some("generated-native-retarget"),
    )
    .await;
    let config = temp.path().join("generated-http.toml");
    std::fs::write(&config, "[servers.add]\ntransport = \"http\"\nurl = \"http://127.0.0.1:1/mcp\"\nbearer_env = \"GENERATED_RETARGET_TOKEN\"\n").unwrap();
    let config = config.display().to_string();
    let mut command = repl_command();
    command
        .args([
            "--config",
            &config,
            "--http",
            &http.url,
            "--json",
            "-e",
            "add a=20 b=22",
            "add",
        ])
        .env("GENERATED_RETARGET_TOKEN", "synthetic-generated-token");
    let output = run(
        command,
        "positional native HTTP retarget with exec",
        CASE_TIMEOUT,
    )
    .await;
    assert_success(&output, "positional native HTTP retarget with exec");
    assert_eq!(
        json_lines(&output, "positional native HTTP retarget with exec")[0]
            .pointer("/content/0/text"),
        Some(&serde_json::json!("42"))
    );
    let before = std::fs::read_to_string(&http.tool_calls_file).unwrap();
    let mut command = repl_command();
    command
        .args([
            "--config",
            &config,
            "--http",
            &http.url,
            "--no-history",
            "--json",
            "add",
        ])
        .env("GENERATED_RETARGET_TOKEN", "synthetic-generated-token");
    let output = run_with_input(
        command,
        "quit\n",
        "positional native HTTP retarget stays interactive",
        CASE_TIMEOUT,
    )
    .await;
    assert_success(&output, "positional native HTTP retarget stays interactive");
    assert_eq!(
        std::fs::read_to_string(&http.tool_calls_file).unwrap(),
        before,
        "same-named profile was executed as a tool"
    );
    http.shutdown().await;
}

/// `bind`/`binds`/`unbind`: a default value for a tool parameter, applied
/// when a call omits it and typed from the schema rather than sent as text,
/// an explicit argument always wins over it, and everything clears when
/// `connect` switches servers (#161).
async fn exercise_bind(fixture: &Path, temp: &TempDir) {
    let mut command = repl_command();
    command.args(["--demo", "--json", "--exec", "binds"]);
    let output = run(command, "empty binds", CASE_TIMEOUT).await;
    assert_success(&output, "empty binds");
    assert_eq!(json_lines(&output, "empty binds"), [serde_json::json!({})]);

    // `repeat` on the demo's `echo` tool is a u8: a bind sent as the text
    // "3" rather than the JSON number 3 would fail deserialization
    // server-side instead of repeating three times, so a successful repeat
    // proves the coercion, not just that the bind applied.
    let mut command = repl_command();
    command.args([
        "--demo",
        "--json",
        "--exec",
        "bind repeat=3",
        "--exec",
        "echo message=hi",
        "--exec",
        "echo message=hi repeat=1",
        "--exec",
        "unbind repeat",
        "--exec",
        "echo message=hi",
    ]);
    let output = run(command, "bind fills a gap and explicit wins", CASE_TIMEOUT).await;
    assert_success(&output, "bind fills a gap and explicit wins");
    let values = json_lines(&output, "bind fills a gap and explicit wins");
    assert_eq!(values[0]["name"], "repeat");
    assert_eq!(values[0]["value"], "3");
    assert_eq!(
        values[1].pointer("/content/0/text"),
        Some(&serde_json::json!("hi hi hi")),
        "the bind filled repeat, coerced to an integer: {:?}",
        values[1]
    );
    assert_eq!(
        values[2].pointer("/content/0/text"),
        Some(&serde_json::json!("hi")),
        "an explicit repeat=1 wins over the bind: {:?}",
        values[2]
    );
    assert_eq!(values[3]["removed"], "repeat");
    assert_eq!(
        values[4].pointer("/content/0/text"),
        Some(&serde_json::json!("hi")),
        "unbind removed the default, so echo's own default (one repeat) applies: {:?}",
        values[4]
    );

    // `bench` promises the same prepared request as a direct call. Fill a
    // required numeric argument from a bind, then make that bind invalid and
    // prove an explicit benchmark argument still wins over it (#222).
    let mut command = repl_command();
    command.args([
        "--demo",
        "--json",
        "--exec",
        "bind value=100",
        "--exec",
        "bench convert from=celsius to=fahrenheit --n 1",
        "--exec",
        "bind value=not-a-number",
        "--exec",
        "bench convert value=100 from=celsius to=fahrenheit --n 1",
    ]);
    let output = run(command, "bench honors binds", CASE_TIMEOUT).await;
    assert_success(&output, "bench honors binds");
    let values = json_lines(&output, "bench honors binds");
    assert_eq!(
        values.len(),
        4,
        "two bind reports and two benchmark results"
    );
    for value in [&values[1], &values[3]] {
        assert_eq!(value["calls"], 1, "{value:?}");
        assert_eq!(value["ok"], 1, "{value:?}");
        assert_eq!(value["errors"], 0, "{value:?}");
    }

    // A bind for a parameter no tool declares warns at bind time rather than
    // failing silently at call time, and still succeeds.
    let mut command = repl_command();
    command.args([
        "--demo",
        "--json",
        "--exec",
        "bind nope=1",
        "--exec",
        "binds",
    ]);
    let output = run(
        command,
        "bind warns on an undeclared parameter",
        CASE_TIMEOUT,
    )
    .await;
    assert_success(&output, "bind warns on an undeclared parameter");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no tool") && stderr.contains("nope"),
        "{stderr}"
    );
    let values = json_lines(&output, "bind warns on an undeclared parameter");
    assert_eq!(values[1]["nope"], "1");

    // Binds are per connection: connecting to a different server clears
    // them, the same way captured variables and background tasks already
    // do, so a value bound for one server cannot leak into a same-named
    // parameter on the next.
    let fixture_string = fixture.display().to_string();
    let fixture_literal = serde_json::to_string(&fixture_string).expect("quote fixture path");
    let exit_file = temp.path().join("bind-reconnect.exit");
    let input = format!(
        "bind repeat=3\n\
         binds\n\
         connect -- {fixture_literal}\n\
         binds\n\
         quit\n"
    );
    let mut command = repl_command();
    command
        .args(["--demo", "--no-history", "--color", "never"])
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let output = run_with_input(command, &input, "binds clear on reconnect", CASE_TIMEOUT).await;
    assert_success(&output, "binds clear on reconnect");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("repeat"), "{stdout}");
    assert!(
        stdout.contains("server-scoped state cleared") && stdout.contains("1 bind"),
        "{stdout}"
    );
    assert!(stdout.contains("no binds set"), "{stdout}");
    assert_eq!(
        wait_for_file(&exit_file, "bind reconnect fixture shutdown").await,
        "clean",
        "switching servers did not orderly close the stdio child"
    );
}

/// Values that happen to be valid JSON literals still remain text when the
/// tool schema declares a string (#221).
async fn exercise_string_tool_arguments() {
    let mut command = repl_command();
    command.args([
        "--demo",
        "--json",
        "--exec",
        "echo message=true",
        "--exec",
        "echo message=123",
        "--exec",
        "echo message=null",
        "--exec",
        "echo message=[1,2]",
    ]);
    let output = run(command, "string tool arguments", CASE_TIMEOUT).await;
    assert_success(&output, "string tool arguments");
    let values = json_lines(&output, "string tool arguments");
    assert_eq!(values.len(), 4, "one result per string tool argument");
    for (value, expected) in values.iter().zip(["true", "123", "null", "[1,2]"]) {
        assert_eq!(
            value.pointer("/content/0/text"),
            Some(&serde_json::json!(expected)),
            "the schema-declared string changed JSON type: {value:?}"
        );
    }
}

/// The file a `--max-output` summary names, found by listing the output
/// directory rather than opening the printed path.
fn saved_path(dir: &Path, summary: &serde_json::Value, label: &str) -> PathBuf {
    let name = summary["path"]
        .as_str()
        .and_then(|path| Path::new(path).file_name())
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| panic!("{label}: summary names no saved file"));
    std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("{label}: {error}"))
        .map(|entry| entry.unwrap().path())
        .find(|path| path.file_name() == Some(name.as_os_str()))
        .unwrap_or_else(|| panic!("{label}: the saved file is not in the output directory"))
}

/// Read a result saved by `--max-output`, checking it is one JSON line.
fn saved_result(dir: &Path, summary: &serde_json::Value, label: &str) -> serde_json::Value {
    let path = saved_path(dir, summary, label);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{label}: {error}"));
    assert!(
        text.ends_with('\n') && text.matches('\n').count() == 1,
        "{label}: the saved result is not exactly one line"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{label}: saved result mode");
    }
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{label}: not JSON: {error}"))
}

/// The raw bytes of a result saved by `--max-output`.
fn saved_bytes(dir: &Path, summary: &serde_json::Value, label: &str) -> Vec<u8> {
    std::fs::read(saved_path(dir, summary, label))
        .unwrap_or_else(|error| panic!("{label}: {error}"))
}

fn count_files(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| entries.count())
}

/// [`run_stdio`] with extra environment for mcp-repl and its child.
async fn run_stdio_with_env(
    fixture: &Path,
    temp: &TempDir,
    case: &str,
    repl_args: &[&str],
    env: &[(&str, &std::ffi::OsStr)],
) -> Output {
    let exit_file = temp.path().join(format!("{case}.exit"));
    let mut command = repl_command();
    command
        .args(repl_args)
        .arg(fixture)
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    for (name, value) in env {
        command.env(name, value);
    }
    let output = run(command, case, CASE_TIMEOUT).await;
    assert_eq!(
        wait_for_file(&exit_file, "stdio fixture shutdown").await,
        "clean",
        "mcp-repl left its stdio child running"
    );
    output
}

/// Progressive discovery and `--max-output`: a search and a schema-free list
/// stay small, and an oversized tool result becomes a versioned summary that
/// names an owner-only file holding the complete result.
async fn exercise_bounded_output(fixture: &Path, temp: &TempDir) {
    let discovery = run_stdio(
        fixture,
        temp,
        "bounded-discovery",
        &[
            "--json",
            "-e",
            "find -m 2 --tools bulk",
            "-e",
            "tools --brief",
            "-e",
            "tools",
            "-e",
            "describe bulk",
        ],
    )
    .await;
    assert_success(&discovery, "bounded discovery");
    let lines: Vec<&str> = std::str::from_utf8(&discovery.stdout)
        .unwrap()
        .lines()
        .collect();
    let values = json_lines(&discovery, "bounded discovery");
    assert_eq!(values.len(), 4);
    let found = values[0].as_array().unwrap();
    assert!(!found.is_empty() && found.len() <= 2, "{found:?}");
    assert_eq!(found[0]["name"], "bulk");
    assert!(found[0].get("inputSchema").is_none());
    let brief = values[1].as_array().unwrap();
    assert_eq!(brief.len(), values[2].as_array().unwrap().len());
    assert!(brief.iter().all(|tool| tool.get("inputSchema").is_none()));
    assert!(brief.iter().any(|tool| tool["name"] == "bulk"));
    assert!(lines[1].len() < lines[2].len(), "--brief must be smaller");
    assert!(values[3]["definition"]["inputSchema"]["properties"]["kind"].is_object());

    let dir = temp.path().join("bounded-output");
    let dir_arg = dir.to_str().unwrap();
    let small = [
        "-e",
        "bulk kind=text bytes=40",
        "-e",
        "bulk kind=empty",
        "-e",
        "add a=1 b=2",
    ];
    let unbounded = run_stdio(
        fixture,
        temp,
        "bounded-unset",
        &[&["--json"][..], &small].concat(),
    )
    .await;
    let roomy = run_stdio(
        fixture,
        temp,
        "bounded-roomy",
        &[
            &["--json", "--max-output", "100000", "--output-dir", dir_arg][..],
            &small,
        ]
        .concat(),
    )
    .await;
    assert_success(&roomy, "results within budget");
    assert_eq!(
        unbounded.stdout, roomy.stdout,
        "results within budget are printed unchanged"
    );
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing saved");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "a created --output-dir is owner-only");
    }

    let kinds = run_stdio(
        fixture,
        temp,
        "bounded-kinds",
        &[
            "--json",
            "--max-output",
            "1024",
            "--output-dir",
            dir_arg,
            "-e",
            "bulk kind=text bytes=20000",
            "-e",
            "bulk kind=structured bytes=20000",
            "-e",
            "bulk kind=media bytes=20000",
            "-e",
            "bulk kind=empty",
            "-e",
            "bulk kind=error bytes=20000",
            "-e",
            "r = bulk kind=text bytes=20000",
            "-e",
            "vars",
            "-e",
            "bulk kind=structured bytes=20000 | items",
            "-e",
            "add a=20 b=22",
        ],
    )
    .await;
    // The tool error sets the status; every later command still ran.
    assert_status(&kinds, 3, "oversized results");
    let stdout = String::from_utf8_lossy(&kinds.stdout);
    let values = json_lines(&kinds, "oversized results");
    assert_eq!(values.len(), 9, "one value per command: {stdout}");
    assert!(!stdout.contains("AAAAAAAA"), "base64 never reaches stdout");
    for (index, line) in stdout.lines().enumerate() {
        if values[index].get("mcpRepl").is_some() {
            assert_eq!(values[index]["mcpRepl"], "truncated/v1");
            assert!(line.len() <= 1024, "summary over budget: {line}");
        }
    }

    let text = &values[0];
    assert_eq!(text["tool"], "bulk");
    assert_eq!(text["isError"], false);
    assert_eq!(text["maxOutput"], 1024);
    assert_eq!(text["saveError"], serde_json::Value::Null);
    assert_eq!(text["content"][0]["textBytes"], 20000);
    let saved = saved_result(&dir, text, "text");
    assert_eq!(text["bytes"], saved.to_string().len());
    let full = saved["content"][0]["text"].as_str().unwrap();
    assert_eq!(full.len(), 20000);
    let preview = text["content"][0]["preview"].as_str().unwrap();
    assert!(!preview.is_empty() && full.starts_with(preview));
    assert_eq!(saved["_meta"]["fixture/extra"], "kept");

    let structured = &values[1];
    assert_eq!(structured["structuredContent"]["type"], "object");
    assert_eq!(
        structured["structuredContent"]["keys"],
        serde_json::json!(["items", "total"])
    );
    let saved = saved_result(&dir, structured, "structured");
    assert_eq!(
        saved["structuredContent"]["items"]
            .as_array()
            .unwrap()
            .len() as u64,
        saved["structuredContent"]["total"].as_u64().unwrap()
    );

    let media = &values[2];
    assert_eq!(
        media["content"][1],
        serde_json::json!({"type": "image", "mimeType": "image/png", "base64Chars": 20000})
    );
    assert_eq!(media["content"][2]["type"], "audio");
    let saved = saved_result(&dir, media, "media");
    assert_eq!(saved["content"][1]["data"].as_str().unwrap().len(), 20000);

    assert_eq!(
        values[3],
        serde_json::json!({"content": [], "_meta": {"fixture/extra": "kept"}}),
        "a small empty result passes through"
    );

    let error = &values[4];
    assert_eq!(error["isError"], true, "a tool error stays an error");
    assert_eq!(saved_result(&dir, error, "error")["isError"], true);

    assert_eq!(values[5]["value"]["type"], "string");
    assert_eq!(
        values[6]["r"].as_str().map(str::len),
        Some(20000),
        "a captured variable keeps the whole value"
    );
    assert_eq!(values[7]["value"]["type"], "array");
    assert!(saved_result(&dir, &values[7], "filtered").is_array());
    assert_eq!(values[8]["content"][0]["text"], "42");

    // Byte for byte, each saved file is what an unbounded run prints for
    // the same command and selector, newline included.
    let unbounded = run_stdio(
        fixture,
        temp,
        "bounded-unbounded-bytes",
        &[
            "--json",
            "-e",
            "bulk kind=text bytes=20000",
            "-e",
            "bulk kind=media bytes=20000",
            "-e",
            "bulk kind=error bytes=20000",
            "-e",
            "bulk kind=structured bytes=20000 | items",
        ],
    )
    .await;
    assert_status(&unbounded, 3, "unbounded reference run");
    let reference: Vec<&[u8]> = unbounded.stdout.split_inclusive(|b| *b == b'\n').collect();
    assert_eq!(reference.len(), 4);
    for (index, (summary, label)) in [
        (&values[0], "text"),
        (&values[2], "media"),
        (&values[4], "error"),
        (&values[7], "filtered"),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            saved_bytes(&dir, summary, label),
            reference[index],
            "{label}: saved bytes differ from unbounded stdout"
        );
    }

    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names.len(), 6, "{names:?}");
    assert!(
        names
            .iter()
            .all(|name| name.contains("-bulk-") && name.ends_with(".json"))
    );

    let empty = run_stdio(
        fixture,
        temp,
        "bounded-empty",
        &[
            "--json",
            "--max-output",
            "1",
            "--output-dir",
            dir_arg,
            "-e",
            "bulk kind=empty",
        ],
    )
    .await;
    assert_success(&empty, "empty result over a tiny budget");
    let summary = &json_lines(&empty, "empty result over a tiny budget")[0];
    // Below the floor only the fixed fields are printed.
    let mut keys: Vec<&str> = summary
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "bytes",
            "isError",
            "maxOutput",
            "mcpRepl",
            "path",
            "saveError",
            "tool"
        ]
    );
    assert_eq!(
        saved_result(&dir, summary, "empty")["content"],
        serde_json::json!([])
    );

    let human = run_stdio(
        fixture,
        temp,
        "bounded-human",
        &[
            "--color",
            "never",
            "--max-output",
            "1024",
            "--output-dir",
            dir_arg,
            "-e",
            "bulk kind=text bytes=20000",
            "-e",
            "r = bulk kind=text bytes=20000",
            "-e",
            "e = bulk kind=error bytes=20000",
        ],
    )
    .await;
    assert_status(&human, 3, "human oversized results");
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.starts_with("result truncated: "), "{stdout}");
    assert!(stdout.contains("0123456789 bulk é"), "{stdout}");
    assert_eq!(stdout.matches("result truncated: ").count(), 3, "{stdout}");
    // A human capture is bounded too, instead of printing the whole string.
    assert!(stdout.contains("$r =\n"), "{stdout}");
    assert!(stdout.len() < 4096, "{stdout}");
    // The captured tool error is marked even though nothing else printed it.
    assert_eq!(stdout.matches("[tool error]").count(), 1, "{stdout}");
    assert!(stdout.contains("$e =\n[tool error]\n"), "{stdout}");

    // Every dispatch path that reaches a tool call is bounded: `call`, an
    // alias, and each iteration of `for`.
    let routes = temp.path().join("bounded-routes");
    let config = temp.path().join("bounded.toml");
    std::fs::write(
        &config,
        format!(
            "[servers.bounded]\ntransport = \"stdio\"\ncommand = [{}]\n\
             [aliases]\nbig = \"bulk kind=text bytes=5000\"\n",
            serde_json::to_string(&fixture.display().to_string()).unwrap()
        ),
    )
    .unwrap();
    let config = config.to_str().unwrap();
    let routed = run_stdio_with_env(
        fixture,
        temp,
        "bounded-routes",
        &[
            "--json",
            "--config",
            config,
            "--max-output",
            "512",
            "--output-dir",
            routes.to_str().unwrap(),
            "-e",
            r#"call bulk {"kind":"text","bytes":5000}"#,
            "-e",
            "big",
            "-e",
            "xs = bulk kind=structured bytes=60 | items",
            "-e",
            "for $x in $xs: bulk kind=text bytes=5000",
            "--",
        ],
        &[],
    )
    .await;
    assert_success(&routed, "bounded dispatch routes");
    let values = json_lines(&routed, "bounded dispatch routes");
    let items = values[2].as_array().expect("the small list fits").len();
    assert_eq!(items, 3);
    let summaries = values
        .iter()
        .filter(|value| value["mcpRepl"] == "truncated/v1")
        .count();
    assert_eq!(summaries, 2 + items, "{values:?}");
    assert_eq!(count_files(&routes), 2 + items);

    // A tool property named `brief` reaches the tool through the generated
    // parser rather than being taken for the list commands' flag.
    let exit_file = temp.path().join("bounded-generated-brief.exit");
    let mut command = repl_command();
    command
        .args([
            "--json",
            "--config",
            config,
            "--server",
            "bounded",
            "bulk",
            "--kind",
            "text",
            "--bytes",
            "10",
            "--brief=true",
        ])
        .env("MCP_REPL_FIXTURE_EXIT_FILE", &exit_file);
    let brief = run(command, "generated tool property named brief", CASE_TIMEOUT).await;
    assert_success(&brief, "generated tool property named brief");
    assert_eq!(
        json_lines(&brief, "generated tool property named brief")[0]["_meta"]["fixture/brief"],
        true
    );
    assert_eq!(
        wait_for_file(&exit_file, "generated brief shutdown").await,
        "clean"
    );

    // A save failure, made deterministic by giving the lazily created default
    // directory a temp root that does not exist.
    let missing = temp.path().join("bounded-missing-temp");
    let env: [(&str, &std::ffi::OsStr); 3] = [
        ("TMPDIR", missing.as_os_str()),
        ("TEMP", missing.as_os_str()),
        ("TMP", missing.as_os_str()),
    ];
    for (case, command, status) in [
        ("bounded-save-failure", "bulk kind=text bytes=5000", 2),
        (
            "bounded-save-failure-error",
            "bulk kind=error bytes=5000",
            3,
        ),
    ] {
        let failed = run_stdio_with_env(
            fixture,
            temp,
            case,
            &["--json", "--max-output", "512", "-e", command],
            &env,
        )
        .await;
        assert_status(&failed, status, command);
        let values = json_lines(&failed, command);
        assert_eq!(values.len(), 1, "one summary: {values:?}");
        assert_eq!(values[0]["mcpRepl"], "truncated/v1");
        assert_eq!(values[0]["path"], serde_json::Value::Null);
        assert!(values[0]["saveError"].is_string());
        assert_eq!(values[0]["isError"], status == 3);
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(
            stderr.contains("the full result could not be saved"),
            "{stderr}"
        );
    }
    assert!(!missing.exists());

    // An explicit `wait` reports tasks, not a tool result, and stays
    // unbounded.
    let waits = temp.path().join("bounded-wait");
    let waited = run_stdio(
        fixture,
        temp,
        "bounded-wait",
        &[
            "--protocol",
            "2026-07-28",
            "--json",
            "--max-output",
            "10",
            "--output-dir",
            waits.to_str().unwrap(),
            "-e",
            "slow_add a=1 b=2 &",
            "-e",
            "builtin wait",
        ],
    )
    .await;
    assert_success(&waited, "bounded wait");
    let values = json_lines(&waited, "bounded wait");
    assert_eq!(values.len(), 2);
    assert!(values.iter().all(|value| value.get("mcpRepl").is_none()));
    assert_eq!(values[1][0]["status"], "completed");
    assert_eq!(count_files(&waits), 0);

    let mut command = repl_command();
    command.args([
        "--demo",
        "--json",
        "--max-output",
        "60",
        "--output-dir",
        dir_arg,
        "echo",
        "--message=a message long enough to go over a sixty byte budget",
    ]);
    let generated = run(command, "bounded generated command", CASE_TIMEOUT).await;
    assert_success(&generated, "bounded generated command");
    let summary = &json_lines(&generated, "bounded generated command")[0];
    assert_eq!(summary["tool"], "echo");
    assert_eq!(
        saved_result(&dir, summary, "generated")["content"][0]["text"],
        "a message long enough to go over a sixty byte budget"
    );

    let not_a_dir = temp.path().join("bounded-not-a-dir");
    std::fs::write(&not_a_dir, "").unwrap();
    let mut command = repl_command();
    command.args(["--demo", "--json", "--max-output", "10", "--output-dir"]);
    command.arg(&not_a_dir).args(["-e", "echo message=hi"]);
    let refused = run(command, "unusable output dir", CASE_TIMEOUT).await;
    assert_status(&refused, 2, "unusable output dir");
    let values = json_lines(&refused, "unusable output dir");
    assert_eq!(values.len(), 1);
    assert!(
        values[0]["error"]
            .as_str()
            .unwrap()
            .contains("not a directory"),
        "{values:?}"
    );

    let mut command = repl_command();
    command.args([
        "--demo",
        "--json",
        "--output-dir",
        dir_arg,
        "-e",
        "echo message=hi",
    ]);
    let lone = run(command, "output dir without a budget", CASE_TIMEOUT).await;
    assert_status(&lone, 2, "output dir without a budget");
}

/// A fixture log of tool calls, one raw name per line. Empty when nothing
/// arrived.
fn logged_tool_calls(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// The `--json` envelope for a call refused by a deny list.
fn tool_policy_denial(tool: &str, source: &str) -> serde_json::Value {
    serde_json::json!({
        "error": format!(
            "tool call `{tool}` denied by tool policy: in the deny list ({source}); it was not sent"
        ),
        "kind": "usage",
        "exitStatus": 2,
        "toolPolicy": {
            "tool": tool,
            "rule": "deny",
            "sources": [source],
            "reason": format!("in the deny list ({source})"),
        },
    })
}

/// Every way of dispatching a tool call, run against a target that denies
/// `add` and `slow_add`: generated syntax, raw `call`, the `tool` namespace,
/// a global alias, bench, a task-augmented call, and a `for` loop, followed
/// by the listings and reports that show the policy. Only `inspect_args` is
/// allowed through.
const TOOL_POLICY_DISPATCH_FORMS: &[&str] = &[
    "add a=1 b=2",
    r#"call add {"a":1,"b":2}"#,
    "tool add a=1 b=2",
    "sum a=1 b=2",
    "bench add a=1 b=2 --n 3 --concurrency 2",
    "slow_add a=1 b=2 &",
    r#"r = inspect_args nested={"xs":[1,2]}"#,
    "for $x in $r.nested.xs: add a=$x b=1",
    "tools",
    "tools --all",
    "info | toolPolicy",
    "describe add | toolPolicy",
];

fn tool_policy_dispatch_args(server: &str) -> Vec<String> {
    let mut args = vec![
        "--server".to_string(),
        server.to_string(),
        "--json".to_string(),
    ];
    for form in TOOL_POLICY_DISPATCH_FORMS {
        args.extend(["-e".to_string(), (*form).to_string()]);
    }
    args
}

/// The outcome of [`TOOL_POLICY_DISPATCH_FORMS`] when `source` denies `add`
/// and `slow_add`: the whole stdout stream is NDJSON, every refused form
/// carries the same envelope, and the run exits 2.
fn assert_tool_policy_dispatch_matrix(output: &Output, label: &str, source: &str) {
    assert_status(output, 2, label);
    let add_denied = tool_policy_denial("add", source);
    let values = json_lines(output, label);
    assert_eq!(values.len(), 13, "{label}: {values:#?}");
    for (index, value) in values[..5].iter().enumerate() {
        assert_eq!(value, &add_denied, "{label} form {index}");
    }
    assert_eq!(values[5], tool_policy_denial("slow_add", source), "{label}");
    assert_eq!(
        values[6],
        serde_json::json!({ "nested": { "xs": [1, 2] } }),
        "{label}"
    );
    assert_eq!(values[7], add_denied, "{label} first for iteration");
    assert_eq!(values[8], add_denied, "{label} second for iteration");
    let names = |value: &serde_json::Value| {
        value
            .as_array()
            .expect("a tool listing")
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name").to_string())
            .collect::<Vec<_>>()
    };
    let listed = names(&values[9]);
    assert!(listed.contains(&"inspect_args".to_string()), "{listed:?}");
    assert!(
        !listed.contains(&"add".to_string()) && !listed.contains(&"slow_add".to_string()),
        "{listed:?}"
    );
    let all = names(&values[10]);
    assert!(
        all.contains(&"add".to_string()) && all.contains(&"slow_add".to_string()),
        "{all:?}"
    );
    assert_eq!(
        values[11],
        serde_json::json!({
            "allow": null,
            "deny": ["add", "slow_add"],
            "sources": [source],
        }),
        "{label}"
    );
    assert_eq!(values[12]["denied"], true, "{label}");
    assert_eq!(values[12]["rule"], "deny", "{label}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .contains("2 tools hidden: calls are denied by tool policy; `tools --all` lists them"),
        "{stderr}"
    );
}

/// `help tools` and `help connect` under `--json` with no policy, byte for
/// byte as they were before the tool policy existed.
const UNRESTRICTED_HELP_JSON: &str = concat!(
    r#"{"name":"tools","usage":"tools [--full] [--brief]","description":"List the server's tools. Every tool is also a command: `<tool> [k=v...]`. A long list is trimmed to the window; `--full` prints all of it. Under --json, `--brief` keeps only names, titles, and descriptions, without schemas.","details":[],"examples":[]}"#,
    "\n",
    r#"{"name":"connect","usage":"connect <url|profile|path.json:entry|command...|demo>","description":"Connect from a disconnected prompt or switch the live REPL to another server.","details":["The target may be an HTTP URL, a saved profile, a path.json:entry import, a stdio command, or demo. Bare connect lists saved and discovered candidates.","A candidate is initialized and its surface fetched before it replaces the current server. A failed switch leaves the old session usable. History and aliases survive; captured variables, task ids, and resource subscriptions are cleared after a successful switch."],"examples":["connect demo","connect https://example.com/mcp","connect -- ./my-server --stdio"]}"#,
    "\n",
);

/// Human `info` against the fixture with no policy, byte for byte as it was
/// before the tool policy existed.
const UNRESTRICTED_FIXTURE_INFO: &str = "\
connected: mcp-repl-fixture v1.0.0 (protocol 2025-11-25)
12 tools, 1 prompt, 1 resource, 0 templates. Type `help`.
note: builtin, tool, and wait are ambiguous without a qualifier; use `tool <name>` for the server tool or `builtin <name>` for the built-in
capabilities: {
  \"tools\": {
    \"listChanged\": true
  },
  \"resources\": {
    \"subscribe\": true,
    \"listChanged\": true
  },
  \"prompts\": {
    \"listChanged\": true
  },
  \"logging\": {},
  \"tasks\": {
    \"cancel\": {},
    \"requests\": {
      \"tools\": {
        \"call\": {}
      }
    }
  },
  \"extensions\": {
    \"io.modelcontextprotocol/tasks\": {}
  }
}
sampling: decline, elicitation: decline
";

/// Tool policy (#365): a denied tool is refused locally through every
/// dispatch form with one diagnostic, JSON error, and exit status, and the
/// fixture's own call log proves that no refused call reached the server.
async fn exercise_tool_policy(fixture: &Path, temp: &TempDir) {
    let fixture_literal =
        serde_json::to_string(&fixture.display().to_string()).expect("quote fixture path");
    let config = temp.path().join("tool-policy.toml");
    std::fs::write(
        &config,
        format!(
            "[servers.open]\ncommand = [{fixture_literal}]\n\
             allow_tools = [\"add\", \"inspect_args\", \"slow_add\"]\n\
             [servers.locked]\ncommand = [{fixture_literal}]\n\
             deny_tools = [\"add\", \"slow_add\"]\n\
             [aliases]\nsum = \"add\"\n"
        ),
    )
    .expect("write tool policy profiles");
    let log = temp.path().join("tool-policy.calls");
    let command = |args: &[&str]| {
        let mut command = repl_command();
        command
            .arg("--config")
            .arg(&config)
            .arg("--no-history")
            .args(args)
            .env("MCP_REPL_FIXTURE_TOOL_CALL_LOG_FILE", &log);
        command
    };
    let add_denied = tool_policy_denial("add", "profile locked");

    let label = "tool policy dispatch forms";
    let args = tool_policy_dispatch_args("locked");
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run(command(&args), label, CASE_TIMEOUT).await;
    assert_tool_policy_dispatch_matrix(&output, label, "profile locked");
    assert_eq!(logged_tool_calls(&log), ["inspect_args"], "{label}");

    // A generated one-shot command is refused the same way, and its live
    // help leaves the denied tools out while saying that it did.
    let label = "tool policy generated command";
    let output = run(
        command(&["--server", "locked", "--json", "add", "--a=1", "--b=2"]),
        label,
        CASE_TIMEOUT,
    )
    .await;
    assert_status(&output, 2, label);
    assert_eq!(
        json_lines(&output, label),
        std::slice::from_ref(&add_denied)
    );
    let label = "tool policy generated help";
    let output = run(
        command(&["--server", "locked", "tool", "--help"]),
        label,
        CASE_TIMEOUT,
    )
    .await;
    assert_success(&output, label);
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("inspect_args"), "{help}");
    assert!(
        !help
            .lines()
            .any(|line| line.trim_start().starts_with("add ") || line.contains("slow_add")),
        "{help}"
    );
    assert!(
        help.contains("2 tools hidden: calls are denied by tool policy"),
        "{help}"
    );
    assert_eq!(logged_tool_calls(&log), ["inspect_args"], "{label}");

    // Switching profiles: a global alias defined while `add` is allowed runs
    // it; after `connect locked` the same alias gets exactly the error that
    // a raw `call` gets, while `describe` still shows the cached definition.
    // Connection diagnostics go to stderr, so stdout is pure NDJSON.
    let label = "tool policy profile switch";
    let output = run(
        command(&[
            "--server",
            "open",
            "--json",
            "-e",
            "alias --global keep=add",
            "-e",
            "keep a=20 b=22",
            "-e",
            "connect locked",
            "-e",
            "keep a=1 b=2",
            "-e",
            r#"call add {"a":1,"b":2}"#,
            "-e",
            "describe add | definition.name",
        ]),
        label,
        CASE_TIMEOUT,
    )
    .await;
    assert_status(&output, 2, label);
    let values = json_lines(&output, label);
    assert_eq!(values.len(), 5, "{values:#?}");
    assert_eq!(values[0]["scope"], "global");
    assert_eq!(
        values[1].pointer("/content/0/text"),
        Some(&serde_json::json!("42"))
    );
    assert_eq!(values[2], add_denied, "{label}: the old alias");
    assert_eq!(values[3], values[2], "{label}: alias and raw call agree");
    assert_eq!(values[4], "add", "{label}: the definition stays visible");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("tool policy: all tools allowed; deny add, slow_add (from profile locked)"),
        "{stderr}"
    );
    assert_eq!(
        logged_tool_calls(&log),
        ["inspect_args", "add"],
        "{label}: only the call made under `open` reached a server"
    );

    // Precedence: flags narrow a profile but cannot widen it, and deny wins.
    let label = "tool policy precedence";
    let output = run(
        command(&[
            "--server",
            "open",
            "--allow-tool",
            "inspect_args,add,announce",
            "--deny-tool",
            "add",
            "--json",
            "-e",
            "inspect_args text=narrowed",
            "-e",
            "add a=1 b=2",
            "-e",
            "slow_add a=1 b=2",
            "-e",
            "announce",
            "-e",
            "help connect",
        ]),
        label,
        CASE_TIMEOUT,
    )
    .await;
    assert_status(&output, 2, label);
    let values = json_lines(&output, label);
    assert_eq!(values.len(), 5, "{values:#?}");
    assert_eq!(
        values[0].pointer("/content/0/text"),
        Some(&serde_json::json!(r#"{"text":"narrowed"}"#))
    );
    assert_eq!(values[1], tool_policy_denial("add", "--deny-tool"));
    assert_eq!(values[2]["toolPolicy"]["rule"], "allow");
    assert_eq!(
        values[2]["toolPolicy"]["sources"],
        serde_json::json!(["--allow-tool"])
    );
    assert_eq!(
        values[3]["toolPolicy"]["sources"],
        serde_json::json!(["profile open"])
    );
    // Under a policy, `help connect` explains how it follows a switch.
    assert!(
        values[4]["details"]
            .as_array()
            .expect("help details")
            .iter()
            .any(|detail| detail
                .as_str()
                .is_some_and(|text| text.starts_with("Global aliases survive a switch"))),
        "{:#?}",
        values[4]
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "warning: tool policy: `add` is both allowed (profile open, --allow-tool) and \
             denied (--deny-tool); deny wins"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("`announce` from --allow-tool stays denied"),
        "{stderr}"
    );
    assert_eq!(
        logged_tool_calls(&log),
        ["inspect_args", "add", "inspect_args"],
        "{label}"
    );

    // A target that is not a profile gets the flags alone.
    let label = "tool policy flags without a profile";
    let mut flagged = command(&["--deny-tool", "add", "--json", "-e", "add a=1 b=2"]);
    flagged.arg(fixture);
    let output = run(flagged, label, CASE_TIMEOUT).await;
    assert_status(&output, 2, label);
    assert_eq!(
        json_lines(&output, label),
        [tool_policy_denial("add", "--deny-tool")]
    );

    // With no policy, calls go through and output is byte-identical to what
    // it was before the policy existed.
    let label = "tool policy absent";
    let mut unrestricted = command(&["--json", "-e", "add a=1 b=2", "-e", "info | toolPolicy"]);
    unrestricted.arg(fixture);
    let output = run(unrestricted, label, CASE_TIMEOUT).await;
    assert_success(&output, label);
    let values = json_lines(&output, label);
    assert_eq!(
        values[0].pointer("/content/0/text"),
        Some(&serde_json::json!("3"))
    );
    assert_eq!(values[1], serde_json::Value::Null);
    assert_eq!(
        logged_tool_calls(&log),
        ["inspect_args", "add", "inspect_args", "add"],
        "{label}"
    );
    let label = "unrestricted help bytes";
    let output = run(
        command(&["--demo", "--json", "-e", "help tools", "-e", "help connect"]),
        label,
        CASE_TIMEOUT,
    )
    .await;
    assert_success(&output, label);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        UNRESTRICTED_HELP_JSON,
        "{label}"
    );
    let label = "unrestricted info bytes";
    let mut info = command(&["--color", "never", "-e", "info"]);
    info.arg(fixture);
    let output = run(info, label, CASE_TIMEOUT).await;
    assert_success(&output, label);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        UNRESTRICTED_FIXTURE_INFO,
        "{label}"
    );

    // Interactive: the human diagnostic, the banner line, and `describe`.
    // Process statuses are a one-shot contract: as with any failed command
    // at the prompt, the refusal is printed and the REPL still exits 0.
    let label = "tool policy interactive";
    let output = run_with_input(
        command(&["--server", "locked", "--color", "never"]),
        "add a=1 b=2\ndescribe add\nquit\n",
        label,
        CASE_TIMEOUT,
    )
    .await;
    assert_success(&output, label);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("tool policy: all tools allowed; deny add, slow_add (from profile locked)"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "denied by tool policy: in the deny list (profile locked); calls are refused and not sent"
        ),
        "{stdout}"
    );
    assert!(
        stderr.contains(
            "error: tool call `add` denied by tool policy: in the deny list (profile locked); \
             it was not sent"
        ),
        "{stderr}"
    );
    assert_eq!(
        logged_tool_calls(&log),
        ["inspect_args", "add", "inspect_args", "add"],
        "{label}"
    );
}

/// The tool policy over HTTP: the same dispatch matrix through an HTTP
/// profile, then a transparent reconnect. The fixture logs every attempt at
/// ingress, before its 503 injector, and separately every request that
/// passed the injector, so the two can be asserted on their own.
async fn exercise_tool_policy_http(fixture: &Path, temp: &TempDir) {
    let http = HttpFixture::start_logging_tool_calls(fixture, temp, None, "http-tool-policy").await;
    let config = temp.path().join("tool-policy-http.toml");
    std::fs::write(
        &config,
        format!(
            "[servers.locked-http]\nurl = {}\ndeny_tools = [\"add\", \"slow_add\"]\n\
             [aliases]\nsum = \"add\"\n",
            serde_json::to_string(&http.url).expect("quote fixture URL")
        ),
    )
    .expect("write HTTP tool policy profile");
    let label = "tool policy dispatch forms over HTTP";
    let mut command = repl_command();
    command
        .arg("--config")
        .arg(&config)
        .arg("--no-history")
        .args(tool_policy_dispatch_args("locked-http"));
    let output = run(command, label, CASE_TIMEOUT).await;
    assert_tool_policy_dispatch_matrix(&output, label, "profile locked-http");
    assert_eq!(logged_tool_calls(&http.tool_call_log), ["inspect_args"]);
    assert_eq!(
        logged_tool_calls(&http.tool_call_past_503_log),
        ["inspect_args"]
    );
    let profile_command = |args: &[&str]| {
        let mut command = repl_command();
        command
            .arg("--config")
            .arg(&config)
            .arg("--no-history")
            .args(["--server", "locked-http", "--json"])
            .args(args);
        command
    };
    let add_denied = tool_policy_denial("add", "profile locked-http");

    // Generated argv: the denied command is refused, the allowed one is sent.
    let label = "tool policy generated argv over HTTP";
    let output = run(
        profile_command(&["add", "--a=1", "--b=2"]),
        label,
        CASE_TIMEOUT,
    )
    .await;
    assert_status(&output, 2, label);
    assert_eq!(
        json_lines(&output, label),
        std::slice::from_ref(&add_denied)
    );
    let output = run(
        profile_command(&["inspect_args", "--text=generated"]),
        label,
        CASE_TIMEOUT,
    )
    .await;
    assert_success(&output, label);
    assert_eq!(
        logged_tool_calls(&http.tool_call_log),
        ["inspect_args", "inspect_args"],
        "{label}"
    );

    // Piped interactive `--json`: commands on stdin rather than `-e`. The
    // prompt prints its startup profile label and first-run hint on stdout
    // before any command (pre-existing), so only the JSON values are read.
    let label = "tool policy piped interactive over HTTP";
    let output = run_with_input(
        profile_command(&[]),
        "add a=1 b=2\ncall add {\"a\":1,\"b\":2}\nsum a=1 b=2\ninspect_args text=piped\nquit\n",
        label,
        CASE_TIMEOUT,
    )
    .await;
    // Process statuses are a one-shot contract; the prompt exits 0.
    assert_success(&output, label);
    let values: Vec<serde_json::Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| serde_json::from_str(line).expect("a JSON value"))
        .collect();
    assert_eq!(values.len(), 5, "{values:#?}");
    for (index, value) in values[..3].iter().enumerate() {
        assert_eq!(value, &add_denied, "{label} command {index}");
    }
    assert_eq!(
        values[3].pointer("/content/0/text"),
        Some(&serde_json::json!(r#"{"text":"piped"}"#))
    );
    assert_eq!(values[4], serde_json::json!({ "exit": true }));
    assert_eq!(
        logged_tool_calls(&http.tool_call_log),
        ["inspect_args", "inspect_args", "inspect_args"],
        "{label}"
    );
    assert_eq!(
        logged_tool_calls(&http.tool_call_past_503_log),
        ["inspect_args", "inspect_args", "inspect_args"],
        "{label}"
    );
    http.shutdown().await;

    let reconnecting = HttpFixture::start_logging_tool_calls(
        fixture,
        temp,
        Some(HttpFailure::Once),
        "http-tool-policy-reconnect",
    )
    .await;
    let label = "tool policy after reconnect";
    let output = run_http_traced(
        &reconnecting.url,
        label,
        &[
            "--deny-tool",
            "add",
            "--json",
            "-e",
            "inspect_args text=before",
            "-e",
            "add a=1 b=2",
        ],
    )
    .await;
    assert_status(&output, 2, label);
    let values = json_lines(&output, label);
    assert_eq!(values.len(), 2, "{values:#?}");
    assert_eq!(
        values[0].pointer("/content/0/text"),
        Some(&serde_json::json!(r#"{"text":"before"}"#))
    );
    assert_eq!(values[1], tool_policy_denial("add", "--deny-tool"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("[reconnected]"), "{stderr}");
    // The first attempt was received and answered 503, the retry on the
    // rebuilt client was received and passed the injector, and the denied
    // call after the reconnect was neither.
    assert_eq!(
        logged_tool_calls(&reconnecting.tool_call_log),
        ["inspect_args", "inspect_args"],
        "{label}: attempts received"
    );
    assert_eq!(
        logged_tool_calls(&reconnecting.tool_call_past_503_log),
        ["inspect_args"],
        "{label}: requests past the 503 injector"
    );
    reconnecting.shutdown().await;
}

async fn exercise_eval_fixture(fixture: &Path, temp: &TempDir) {
    let ingress_log = temp.path().join("eval-ingress.jsonl");
    let mut command = repl_command();
    command
        .args([
            "--no-history",
            "--json",
            "--exec",
            "inventory_lookup sku=A1",
            "--exec",
            // Escape the dollar sign in JSON so REPL substitution leaves it for the decoder.
            r#"call record_note {"text":"a \"b\" \u0024c;\nd é","tags":{"k":[1,2]}}"#,
            "--",
        ])
        .arg(fixture)
        .arg("--eval")
        .env("MCP_REPL_FIXTURE_INGRESS_LOG_FILE", &ingress_log)
        .env("MCP_REPL_FIXTURE_ROUTE", "eval-test")
        .env("MCP_REPL_FIXTURE_EVAL_TOKEN", "tok-123");
    let output = run(command, "eval fixture", CASE_TIMEOUT).await;
    assert_success(&output, "eval fixture");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("tok-123"), "{stdout}");

    let log = std::fs::read_to_string(ingress_log).expect("read eval ingress log");
    let records: Vec<serde_json::Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).expect("parse eval ingress record"))
        .collect();
    // Messages name counts, not log contents: the log is fixture output.
    assert!(
        records.iter().all(|entry| entry["route"] == "eval-test"),
        "eval ingress: {} records, not all routed eval-test",
        records.len()
    );
    assert!(
        records.iter().any(|entry| entry["method"] == "initialize"),
        "eval ingress: no initialize among {} records",
        records.len()
    );
    let calls: Vec<_> = records
        .iter()
        .filter(|entry| entry["method"] == "tools/call")
        .map(|entry| (&entry["tool"], &entry["arguments"]))
        .collect();
    assert_eq!(
        calls,
        [
            (
                &serde_json::json!("inventory_lookup"),
                &serde_json::json!({"sku": "A1"})
            ),
            (
                &serde_json::json!("record_note"),
                &serde_json::json!({"text": "a \"b\" $c;\nd é", "tags": {"k": [1, 2]}}),
            ),
        ],
        "eval ingress: tools/call records"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn published_cli_covers_transports_and_protocol_lifecycles() {
    tokio::time::timeout(SUITE_TIMEOUT, async {
        let temp = TempDir::new().expect("temporary fixture directory");
        let fixture = build_fixture().await;
        exercise_eval_fixture(&fixture, &temp).await;
        exercise_piped_foreground_prompts(&fixture).await;
        exercise_json_piped_startup(&fixture, &temp).await;
        exercise_session_driver(&fixture).await;
        #[cfg(unix)]
        host_input::exercise(&fixture, &temp).await;
        exercise_generators().await;
        exercise_plugin_manager(&fixture, &temp).await;
        exercise_generated_cli(&fixture, &temp).await;
        exercise_connection_failure_output().await;
        exercise_initialization_timeout(&fixture, &temp).await;
        exercise_elicitation_field_order().await;
        exercise_respond_needs_the_final_lifecycle().await;
        #[cfg(unix)]
        exercise_cancellation().await;
        #[cfg(unix)]
        exercise_http_cancellation(&fixture, "final").await;
        #[cfg(unix)]
        exercise_http_cancellation(&fixture, "stable").await;
        #[cfg(unix)]
        exercise_stdio_group_cancellation(&fixture, false).await;
        #[cfg(unix)]
        exercise_stdio_group_cancellation(&fixture, true).await;
        exercise_json_contract(&fixture, &temp).await;
        exercise_listing_descriptions(&fixture, &temp).await;
        exercise_bounded_output(&fixture, &temp).await;
        exercise_colliding_tool_names(&fixture, &temp).await;
        exercise_exec_waits_for_its_own_tasks(&fixture, &temp).await;
        exercise_tools_only_server(&fixture, &temp).await;
        exercise_loglevel(&fixture, &temp).await;
        exercise_sampling().await;
        exercise_repl_config(&temp).await;
        exercise_login_json(&temp).await;
        exercise_no_target(&temp).await;
        exercise_multiline_piped_input().await;
        exercise_unreadable_listing(&fixture, &temp).await;
        exercise_absent_cursor(&fixture, &temp).await;
        exercise_downgraded_protocol(&fixture, &temp).await;
        exercise_protocol_auto(&fixture, &temp).await;
        exercise_schema_contracts(&fixture, &temp).await;
        exercise_surface(&fixture, &temp).await;
        exercise_imported_stdio_config(&fixture, &temp).await;
        exercise_stdio(&fixture, &temp).await;
        exercise_tool_policy(&fixture, &temp).await;
        #[cfg(unix)]
        exercise_bearer_fd(&fixture, &temp).await;
        exercise_http(&fixture, &temp).await;
        exercise_final_wait_reconnect(&fixture, &temp).await;
        exercise_tool_policy_http(&fixture, &temp).await;
        exercise_bind(&fixture, &temp).await;
        exercise_string_tool_arguments().await;
    })
    .await
    .expect("mcp-repl E2E suite exceeded its job-level timeout");
}
