use std::{
    hash::{BuildHasher, Hasher, RandomState},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use optmem::{
    OptMem,
    storage::{SqliteStorage, Storage},
};
use optmem_agent::CallToolRequestParams;
use rmcp::{
    RoleClient, ServiceExt,
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    net::TcpStream,
    process::{Child, ChildStderr, Command},
    time::timeout,
};

const TOKEN: &str = "3f9c1a7e5b2d48f0a6c4e8b1d7f2095c";
const WAIT: Duration = Duration::from_secs(5);
const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"probe","version":"1"}}}"#;

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_optmem-mcp"));
    command
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env_remove("MEMORY_DIR")
        .env_remove("OPTMEM_CONFIG")
        .env_remove("OPTMEM_INSTRUCTION_PATH")
        .env_remove("OPTMEM_MCP_TOKEN_FILE")
        .args(["--transport", "http", "--init", "--config"])
        .arg(root.join("config.toml"))
        .arg("--memory-dir")
        .arg(root.join("memory"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

fn token_file(root: &Path, contents: &str, mode: u32) -> PathBuf {
    let path = root.join("token");
    std::fs::write(&path, contents).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = mode;
    path
}

struct Server {
    child: Child,
    addr: SocketAddr,
    // Dropping the pipe would make later server diagnostics fail.
    _stderr: Lines<BufReader<ChildStderr>>,
    root: TempDir,
}

async fn start(root: TempDir, mut command: Command) -> Server {
    let mut child = command.spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    let line = timeout(WAIT, stderr.next_line())
        .await
        .expect("server reported nothing")
        .unwrap()
        .expect("server exited silently");
    let addr = line
        .split_once("serving http://")
        .and_then(|(_, rest)| rest.split_once("/mcp"))
        .unwrap_or_else(|| panic!("server did not start: {line}"))
        .0
        .parse()
        .unwrap();
    Server {
        child,
        addr,
        _stderr: stderr,
        root,
    }
}

async fn start_with_token(extra: &[&str]) -> Server {
    let root = tempfile::tempdir().unwrap();
    let token = token_file(root.path(), &format!("{TOKEN}\n"), 0o600);
    let mut command = command(root.path());
    command
        .args(["--bind", "127.0.0.1:0", "--token-file"])
        .arg(token)
        .args(extra);
    start(root, command).await
}

/// One HTTP/1.1 exchange; returns the status code.
async fn status(
    addr: SocketAddr,
    method: &str,
    path: &str,
    host: &str,
    authorization: Option<&str>,
    body: &str,
) -> u16 {
    let authorization = authorization
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\n{authorization}\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut line = String::new();
    timeout(WAIT, BufReader::new(stream).read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

async fn initialize_status(addr: SocketAddr, authorization: Option<&str>) -> u16 {
    status(
        addr,
        "POST",
        "/mcp",
        &addr.to_string(),
        authorization,
        INITIALIZE,
    )
    .await
}

async fn connect(addr: SocketAddr) -> RunningService<RoleClient, ()> {
    let config = StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp"))
        .auth_header(TOKEN);
    timeout(
        WAIT,
        ().serve(StreamableHttpClientTransport::from_config(config)),
    )
    .await
    .unwrap()
    .unwrap()
}

async fn call(client: &RunningService<RoleClient, ()>, name: &'static str, args: Value) -> Value {
    let request =
        CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone());
    let result = timeout(WAIT, client.call_tool(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.is_error, Some(false));
    result.structured_content.unwrap()
}

/// The server must exit with `reason` before it creates a store or a config.
async fn assert_refused(root: &Path, mut command: Command, reason: &str) {
    let output = timeout(WAIT, command.output())
        .await
        .expect("server started instead of refusing")
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(output.stdout.is_empty());
    assert!(stderr.contains(reason), "{stderr}");
    assert!(!root.join("memory").exists());
    assert!(!root.join("config.toml").exists());
}

async fn assert_token_file_refused(contents: &str, mode: u32, reason: &str) {
    let root = tempfile::tempdir().unwrap();
    let token = token_file(root.path(), contents, mode);
    let mut command = command(root.path());
    command
        .args(["--bind", "127.0.0.1:0", "--token-file"])
        .arg(token);
    assert_refused(root.path(), command, reason).await;
}

#[tokio::test]
async fn request_without_a_token_is_unauthorized() {
    let server = start_with_token(&[]).await;
    assert_eq!(initialize_status(server.addr, None).await, 401);
}

#[tokio::test]
async fn request_with_a_wrong_token_is_unauthorized() {
    let server = start_with_token(&[]).await;
    let same_length = format!("Bearer {}", "0".repeat(TOKEN.len()));
    assert_eq!(
        initialize_status(server.addr, Some(&same_length)).await,
        401
    );
    let prefix = format!("Bearer {}", &TOKEN[..16]);
    assert_eq!(initialize_status(server.addr, Some(&prefix)).await, 401);
    let wrong_scheme = format!("Basic {TOKEN}");
    assert_eq!(
        initialize_status(server.addr, Some(&wrong_scheme)).await,
        401
    );
}

#[tokio::test]
async fn healthz_needs_no_token() {
    let server = start_with_token(&[]).await;
    let host = server.addr.to_string();
    assert_eq!(
        status(server.addr, "GET", "/healthz", &host, None, "").await,
        200
    );
}

#[tokio::test]
async fn right_token_can_note_and_wake() {
    let server = start_with_token(&[]).await;
    let client = connect(server.addr).await;
    call(
        &client,
        "memory_note",
        json!({"text": "reachable over HTTP"}),
    )
    .await;
    let wake = call(&client, "memory_wake", json!({})).await;
    assert_eq!(
        wake["result"]["entries"][0]["memory"]["text"],
        "reachable over HTTP"
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn note_over_http_refreshes_the_instruction_snapshot() {
    let snapshots = tempfile::tempdir().unwrap();
    let snapshot = snapshots.path().join("MEMORY.md");
    let server = start_with_token(&["--instruction-path", snapshot.to_str().unwrap()]).await;
    let client = connect(server.addr).await;
    call(&client, "memory_note", json!({"text": "kept in snapshot"})).await;
    assert!(
        std::fs::read_to_string(&snapshot)
            .unwrap()
            .contains("kept in snapshot")
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn only_listed_host_headers_are_accepted() {
    let server = start_with_token(&["--allowed-host", "memory.example:8787"]).await;
    let bearer = format!("Bearer {TOKEN}");
    let bearer = Some(bearer.as_str());
    let listed = status(
        server.addr,
        "POST",
        "/mcp",
        "memory.example:8787",
        bearer,
        INITIALIZE,
    )
    .await;
    assert_eq!(listed, 200);
    let unlisted = status(
        server.addr,
        "POST",
        "/mcp",
        "other.example:8787",
        bearer,
        INITIALIZE,
    )
    .await;
    assert_eq!(unlisted, 403);
}

#[tokio::test]
async fn loopback_without_a_token_file_serves_openly() {
    let root = tempfile::tempdir().unwrap();
    let mut command = command(root.path());
    command.args(["--bind", "127.0.0.1:0"]);
    let server = start(root, command).await;
    assert_eq!(initialize_status(server.addr, None).await, 200);
}

#[tokio::test]
async fn non_loopback_with_a_token_file_starts() {
    let root = tempfile::tempdir().unwrap();
    // This one listens on every interface, so its token is not the one in the source.
    let random = || RandomState::new().build_hasher().finish();
    let secret = format!("{:016x}{:016x}", random(), random());
    let token = token_file(root.path(), &secret, 0o600);
    let mut command = command(root.path());
    command
        .args(["--bind", "0.0.0.0:0", "--token-file"])
        .arg(token);
    let server = start(root, command).await;
    assert!(server.root.path().join("memory").exists());
}

#[tokio::test]
async fn non_loopback_ipv4_without_a_token_file_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let mut command = command(root.path());
    command.args(["--bind", "0.0.0.0:0"]);
    assert_refused(root.path(), command, "without --token-file").await;
}

#[tokio::test]
async fn non_loopback_ipv6_without_a_token_file_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let mut command = command(root.path());
    command.args(["--bind", "[::]:0"]);
    assert_refused(root.path(), command, "without --token-file").await;
}

#[tokio::test]
async fn empty_token_file_is_refused() {
    assert_token_file_refused("", 0o600, "is empty").await;
}

#[tokio::test]
async fn blank_token_file_is_refused() {
    assert_token_file_refused(" \n\n", 0o600, "is empty").await;
}

#[tokio::test]
async fn short_token_is_refused() {
    assert_token_file_refused("fifteen-bytes-x\n", 0o600, "shorter than 16 bytes").await;
}

#[tokio::test]
async fn token_no_header_can_carry_is_refused() {
    let two_lines = format!("{TOKEN}\n{TOKEN}\n");
    assert_token_file_refused(&two_lines, 0o600, "printable ASCII").await;
    assert_token_file_refused("pässwörd-pässwörd", 0o600, "printable ASCII").await;
}

#[cfg(unix)]
#[tokio::test]
async fn world_readable_token_file_is_refused() {
    assert_token_file_refused(TOKEN, 0o644, "open to other users").await;
}

#[cfg(unix)]
#[tokio::test]
async fn group_readable_token_file_is_accepted() {
    let root = tempfile::tempdir().unwrap();
    let token = token_file(root.path(), TOKEN, 0o640);
    let mut command = command(root.path());
    command
        .args(["--bind", "127.0.0.1:0", "--token-file"])
        .arg(token);
    let server = start(root, command).await;
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(initialize_status(server.addr, Some(&bearer)).await, 200);
}

#[tokio::test]
async fn paths_other_than_mcp_are_not_found() {
    let server = start_with_token(&[]).await;
    let host = server.addr.to_string();
    let bearer = format!("Bearer {TOKEN}");
    let bearer = Some(bearer.as_str());
    let post = |path| status(server.addr, "POST", path, &host, bearer, INITIALIZE);
    assert_eq!(post("/").await, 404);
    assert_eq!(post("/not-mcp").await, 404);
    assert_eq!(post("/mcp/").await, 404);
    assert_eq!(post("/mcp/work").await, 404);
}

#[tokio::test]
async fn healthz_answers_only_get_and_head_whatever_the_host() {
    let server = start_with_token(&[]).await;
    let request = |method| status(server.addr, method, "/healthz", "other.example", None, "");
    assert_eq!(request("GET").await, 200);
    assert_eq!(request("HEAD").await, 200);
    assert_eq!(request("POST").await, 405);
}

#[cfg(unix)]
async fn signal(server: &Server, signal: &str) {
    let pid = server.child.id().unwrap().to_string();
    let sent = Command::new("/bin/kill")
        .args([signal, &pid])
        .status()
        .await
        .unwrap();
    assert!(sent.success());
}

#[cfg(unix)]
async fn assert_signal_stops_a_connected_server(name: &str) {
    let mut server = start_with_token(&[]).await;
    let client = connect(server.addr).await;
    call(&client, "memory_wake", json!({})).await;
    signal(&server, name).await;
    // Shorter than the shutdown grace period: client streams must end at once.
    let status = timeout(Duration::from_secs(3), server.child.wait())
        .await
        .expect("open client streams blocked shutdown")
        .unwrap();
    let mut stdout = String::new();
    server
        .child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .await
        .unwrap();
    assert!(status.success(), "{status}");
    assert!(stdout.is_empty());
    drop(client);
}

#[cfg(unix)]
#[tokio::test]
async fn interrupt_exits_while_a_client_is_connected() {
    assert_signal_stops_a_connected_server("-INT").await;
}

#[cfg(unix)]
#[tokio::test]
async fn terminate_exits_while_a_client_is_connected() {
    assert_signal_stops_a_connected_server("-TERM").await;
}

#[cfg(unix)]
#[tokio::test]
async fn terminate_exits_while_a_call_waits_for_a_busy_database() {
    let mut server = start_with_token(&[]).await;
    let client = connect(server.addr).await;
    let memory = server.root.path().join("memory");
    let storage = SqliteStorage::open(&memory).unwrap();
    let held = storage.transaction().unwrap();
    let args = json!({"text": "never acknowledged"});
    let note = client.call_tool(
        CallToolRequestParams::new("memory_note").with_arguments(args.as_object().unwrap().clone()),
    );
    tokio::pin!(note);
    assert!(
        timeout(Duration::from_millis(500), &mut note)
            .await
            .is_err(),
        "the note did not wait for the lock"
    );

    signal(&server, "-TERM").await;
    let status = timeout(Duration::from_secs(10), server.child.wait())
        .await
        .expect("a call waiting for the database blocked shutdown")
        .unwrap();

    assert!(status.success(), "{status}");
    drop(held);
    assert_eq!(OptMem::new(storage).len().unwrap(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn interrupt_exits_despite_a_half_sent_request() {
    let mut server = start_with_token(&[]).await;
    let mut stalled = TcpStream::connect(server.addr).await.unwrap();
    stalled
        .write_all(b"POST /mcp HTTP/1.1\r\nHo")
        .await
        .unwrap();
    // Connections are accepted in order, so the stalled one is in by the time this answers.
    let host = server.addr.to_string();
    assert_eq!(
        status(server.addr, "GET", "/healthz", &host, None, "").await,
        200
    );
    signal(&server, "-INT").await;
    let status = timeout(Duration::from_secs(10), server.child.wait())
        .await
        .expect("a half-sent request blocked shutdown")
        .unwrap();
    assert!(status.success(), "{status}");
}
