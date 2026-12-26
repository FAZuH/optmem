use std::hash::BuildHasher;
use std::hash::Hasher;
use std::hash::RandomState;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use optmem::ConfigKey;
use optmem::OptMem;
use optmem::storage::SqliteStorage;
use optmem::storage::Storage;
use optmem_agent::CallToolRequestParams;
use rmcp::RoleClient;
use rmcp::ServiceExt;
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::Value;
use serde_json::json;
use tempfile::TempDir;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::io::Lines;
use tokio::net::TcpStream;
use tokio::process::Child;
use tokio::process::ChildStderr;
use tokio::process::Command;
use tokio::time::timeout;

const TOKEN: &str = "3f9c1a7e5b2d48f0a6c4e8b1d7f2095c";
const SUMMARIZER_TOKEN: &str = "8b1d4f907c3e4a62b5d8f1c0e2a6b934";
const ADMIN_TOKEN: &str = "d4e7a2c9f1b84630a5c2e8d7f0b1c396";
const WAIT: Duration = Duration::from_secs(5);
const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"probe","version":"1"}}}"#;

fn command(root: &Path) -> Command {
    command_with_init(root, true)
}

fn command_with_init(root: &Path, init: bool) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_optmem-mcp"));
    command
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env_remove("MEMORY_DIR")
        .env_remove("OPTMEM_CONFIG")
        .env_remove("OPTMEM_STORE")
        .env_remove("OPTMEM_INSTRUCTION_PATH")
        .env_remove("OPTMEM_MCP_TOKEN_FILE")
        .args(["--transport", "http"]);
    if init {
        command.arg("--init");
    }
    command
        .arg("--config")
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
    let token = token_file(root.path(), &format!("agent {TOKEN}\n"), 0o600);
    let mut command = command(root.path());
    command
        .args(["--bind", "127.0.0.1:0", "--token-file"])
        .arg(token)
        .args(extra);
    start(root, command).await
}

async fn start_with_roles(extra: &[&str]) -> Server {
    let root = tempfile::tempdir().unwrap();
    let contents = format!("agent {TOKEN}\nsummarizer {SUMMARIZER_TOKEN}\nadmin {ADMIN_TOKEN}\n");
    let token = token_file(root.path(), &contents, 0o600);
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

#[derive(Debug)]
struct HttpAnswer {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpAnswer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("bad JSON body {:?}: {error}", self.body))
    }
}

async fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    host: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpAnswer {
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n");
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    raw.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    timeout(WAIT, stream.read_to_end(&mut bytes))
        .await
        .expect("response did not finish")
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        })
        .collect();
    HttpAnswer {
        status,
        headers,
        body: body.to_string(),
    }
}

async fn plain(
    server: &Server,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> HttpAnswer {
    let host = server.addr.to_string();
    plain_on_host(server, method, path, &host, token, body).await
}

async fn plain_on_host(
    server: &Server,
    method: &str,
    path: &str,
    host: &str,
    token: Option<&str>,
    body: &str,
) -> HttpAnswer {
    let bearer = token.map(|token| format!("Bearer {token}"));
    let mut headers = Vec::new();
    if let Some(bearer) = &bearer {
        headers.push(("Authorization", bearer.as_str()));
    }
    if method == "POST" {
        headers.push(("Content-Type", "application/json"));
    }
    request(server.addr, method, path, host, &headers, body).await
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
    connect_to(addr, "/mcp", TOKEN).await
}

async fn connect_to(addr: SocketAddr, path: &str, token: &str) -> RunningService<RoleClient, ()> {
    let config = StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}{path}"))
        .auth_header(token);
    timeout(
        WAIT,
        ().serve(StreamableHttpClientTransport::from_config(config)),
    )
    .await
    .unwrap()
    .unwrap()
}

async fn call_raw(
    client: &RunningService<RoleClient, ()>,
    name: &'static str,
    args: Value,
) -> rmcp::model::CallToolResult {
    let request =
        CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone());
    timeout(WAIT, client.call_tool(request))
        .await
        .unwrap()
        .unwrap()
}

async fn call(client: &RunningService<RoleClient, ()>, name: &'static str, args: Value) -> Value {
    let result = call_raw(client, name, args).await;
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
async fn edit_route_is_admin_only_reports_and_drops_summaries() {
    let snapshots = tempfile::tempdir().unwrap();
    let snapshot = snapshots.path().join("MEMORY.md");
    let server = start_with_roles(&["--instruction-path", snapshot.to_str().unwrap()]).await;
    for i in 0..4 {
        let note = plain(
            &server,
            "POST",
            "/note/edits",
            Some(ADMIN_TOKEN),
            &format!(r#"{{"text":"fact {i}"}}"#),
        )
        .await;
        assert_eq!(note.status, 201);
    }
    for (block, text) in [("0-1", "pair 01"), ("2-3", "pair 23"), ("0-3", "all four")] {
        let due = plain(&server, "GET", "/due/edits", Some(SUMMARIZER_TOKEN), "").await;
        let job = due.json()["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["block"] == format!("#{block}"))
            .unwrap()
            .clone();
        let saved = plain(
            &server,
            "POST",
            "/summary/edits",
            Some(SUMMARIZER_TOKEN),
            &json!({"block": format!("#{block}"), "version": job["version"], "text": text})
                .to_string(),
        )
        .await;
        assert_eq!(saved.status, 200, "{block}: {saved:?}");
    }

    let body = r#"{"id":1,"text":"changed","drop_summaries":false}"#;
    assert_eq!(
        plain(&server, "POST", "/edit/edits", None, body)
            .await
            .status,
        401
    );
    assert_eq!(
        plain(&server, "POST", "/edit/edits", Some(TOKEN), body)
            .await
            .status,
        403
    );
    assert_eq!(
        plain(&server, "POST", "/edit/edits", Some(SUMMARIZER_TOKEN), body)
            .await
            .status,
        403
    );
    let long = format!(r#"{{"id":1,"text":"{}"}}"#, "x".repeat(281));
    for bad in [
        r#"{"id":1,"text":"one\ntwo"}"#,
        r#"{"id":1,"text":"ok","extra":1}"#,
        r#"{"id":-1,"text":"ok"}"#,
        r#"{"id":"1","text":"ok"}"#,
        r#"{"id":1}"#,
        r#"{"text":"ok"}"#,
        r#"{"id":1,"text":"ok","drop_summaries":"yes"}"#,
        long.as_str(),
        "not json",
    ] {
        let answer = plain(&server, "POST", "/edit/edits", Some(ADMIN_TOKEN), bad).await;
        assert_eq!(answer.status, 400, "{bad}: {answer:?}");
        assert!(answer.json()["error"].as_str().is_some(), "{bad}");
    }
    for bad_store in ["/edit/.", "/edit/..", "/edit/a//b"] {
        let answer = plain(
            &server,
            "POST",
            bad_store,
            Some(ADMIN_TOKEN),
            r#"{"id":0,"text":"x"}"#,
        )
        .await;
        assert_eq!(answer.status, 400, "{bad_store}: {answer:?}");
    }
    let missing = plain(
        &server,
        "POST",
        "/edit/edits",
        Some(ADMIN_TOKEN),
        r#"{"id":99,"text":"missing"}"#,
    )
    .await;
    assert_eq!(missing.status, 404);
    assert!(missing.json()["error"].as_str().is_some());

    let edited = plain(
        &server,
        "POST",
        "/edit/edits",
        Some(ADMIN_TOKEN),
        r#"{"id":1,"text":"  changed  "}"#,
    )
    .await;
    assert_eq!(edited.status, 200, "{edited:?}");
    let body = edited.json();
    assert_eq!(body["memory"]["id"], 1);
    assert_eq!(body["memory"]["text"], "changed");
    assert_eq!(body["memory"]["date"].as_str().unwrap().len(), 10);
    assert_eq!(
        body["summaries"],
        json!([
            {"block": "#0-1", "text": "pair 01"},
            {"block": "#0-3", "text": "all four"}
        ])
    );
    assert_eq!(body["dropped"], json!([]));
    assert_eq!(body["compression_pending"], 0);
    assert!(
        std::fs::read_to_string(&snapshot)
            .unwrap()
            .contains("changed")
    );
    let view = plain(&server, "GET", "/view/edits?lines=1", Some(TOKEN), "").await;
    assert_eq!(view.status, 200);
    assert!(view.body.contains("all four"), "{view:?}");
    assert!(!view.body.contains("changed"), "{view:?}");

    let dropped = plain(
        &server,
        "POST",
        "/edit/edits",
        Some(ADMIN_TOKEN),
        r#"{"id":1,"text":"changed again","drop_summaries":true}"#,
    )
    .await;
    assert_eq!(dropped.status, 200, "{dropped:?}");
    let body = dropped.json();
    assert_eq!(body["memory"]["text"], "changed again");
    assert_eq!(
        body["summaries"],
        json!([
            {"block": "#0-1", "text": "pair 01"},
            {"block": "#0-3", "text": "all four"}
        ])
    );
    assert_eq!(body["dropped"], json!(["#0-1", "#0-3"]));
    assert_eq!(body["compression_pending"], 2);
    let view = plain(&server, "GET", "/view/edits?lines=3", Some(TOKEN), "").await;
    assert_eq!(view.status, 200);
    assert!(view.body.contains("changed again"), "{view:?}");
    assert!(view.body.contains("fact 0"), "{view:?}");
    assert!(view.body.contains("fact 2"), "{view:?}");
    assert!(!view.body.contains("all four"), "{view:?}");
    let memory = open_memory(&server, "edits");
    assert_eq!(
        memory.zoom("0-3".parse().unwrap()).unwrap()[1].to_string(),
        "#2-3 pair 23"
    );
    let due = plain(&server, "GET", "/due/edits", Some(SUMMARIZER_TOKEN), "").await;
    assert_eq!(due.status, 200);
    let blocks: Vec<String> = due.json()["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|job| job["block"].as_str().unwrap().to_string())
        .collect();
    assert!(blocks.contains(&"#0-1".to_string()), "{blocks:?}");
    assert!(blocks.contains(&"#0-3".to_string()), "{blocks:?}");
    let wake = connect_to(server.addr, "/mcp/edits", SUMMARIZER_TOKEN).await;
    let wake = call(&wake, "memory_wake", json!({})).await;
    let entries = wake["result"]["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry["memory"]["text"] == "changed again"),
        "{entries:?}"
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry["memory"]["text"] == "fact 2"),
        "{entries:?}"
    );
}

#[tokio::test]
async fn edit_drop_reports_pending_count_for_sparse_gaps() {
    let server = start_with_roles(&[]).await;
    for (store, edit_id, expected_dropped, expected_blocks) in [
        (
            "gap8",
            3,
            json!(["#2-3", "#0-3", "#0-7"]),
            vec!["#2-3", "#0-3", "#0-7"],
        ),
        (
            "gap8last",
            7,
            json!(["#6-7", "#4-7", "#0-7"]),
            vec!["#6-7", "#4-7", "#0-7"],
        ),
    ] {
        for i in 0..8 {
            let note = plain(
                &server,
                "POST",
                &format!("/note/{store}"),
                Some(ADMIN_TOKEN),
                &format!(r#"{{"text":"fact {i}"}}"#),
            )
            .await;
            assert_eq!(note.status, 201);
        }
        loop {
            let due = plain(
                &server,
                "GET",
                &format!("/due/{store}"),
                Some(SUMMARIZER_TOKEN),
                "",
            )
            .await;
            assert_eq!(due.status, 200);
            let jobs = due.json()["jobs"].as_array().unwrap().clone();
            if jobs.is_empty() {
                break;
            }
            let job = &jobs[0];
            let saved = plain(
                &server,
                "POST",
                &format!("/summary/{store}"),
                Some(SUMMARIZER_TOKEN),
                &json!({
                    "block": job["block"],
                    "version": job["version"],
                    "text": format!("summary {}", job["block"])
                })
                .to_string(),
            )
            .await;
            assert_eq!(saved.status, 200, "{store}: {saved:?}");
        }
        let edited = plain(
            &server,
            "POST",
            &format!("/edit/{store}"),
            Some(ADMIN_TOKEN),
            &json!({"id": edit_id, "text": "edited", "drop_summaries": true}).to_string(),
        )
        .await;
        assert_eq!(edited.status, 200, "{store}: {edited:?}");
        let body = edited.json();
        assert_eq!(body["dropped"], expected_dropped, "{store}: {body}");
        assert_eq!(body["compression_pending"], 3, "{store}: {body}");
        let due = plain(
            &server,
            "GET",
            &format!("/due/{store}"),
            Some(SUMMARIZER_TOKEN),
            "",
        )
        .await;
        assert_eq!(due.status, 200);
        let blocks: Vec<String> = due.json()["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|job| job["block"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(blocks, expected_blocks, "{store}");
        assert_eq!(
            blocks.len() as u64,
            body["compression_pending"].as_u64().unwrap()
        );
    }
}

#[tokio::test]
async fn edit_invalidates_pre_edit_summary_versions_and_blank_keeps_ids() {
    let server = start_with_roles(&[]).await;
    for i in 0..4 {
        let note = plain(
            &server,
            "POST",
            "/note/staleedit",
            Some(ADMIN_TOKEN),
            &format!(r#"{{"text":"fact {i}"}}"#),
        )
        .await;
        assert_eq!(note.status, 201);
    }
    let due = plain(&server, "GET", "/due/staleedit", Some(SUMMARIZER_TOKEN), "").await;
    let jobs = due.json()["jobs"].as_array().unwrap().clone();
    let version_of = |block: &str| -> String {
        jobs.iter().find(|job| job["block"] == block).unwrap()["version"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let old_pair = version_of("#0-1");
    let old_parent = version_of("#0-3");
    let other_pair = version_of("#2-3");

    let edited = plain(
        &server,
        "POST",
        "/edit/staleedit",
        Some(ADMIN_TOKEN),
        r#"{"id":0,"text":"edited zero"}"#,
    )
    .await;
    assert_eq!(edited.status, 200, "{edited:?}");
    let due = plain(&server, "GET", "/due/staleedit", Some(SUMMARIZER_TOKEN), "").await;
    let jobs_after = due.json()["jobs"].as_array().unwrap().clone();
    let new_version = |block: &str| -> String {
        jobs_after.iter().find(|job| job["block"] == block).unwrap()["version"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let new_pair = new_version("#0-1");
    let new_parent = new_version("#0-3");
    assert_ne!(new_pair, old_pair);
    assert_ne!(new_parent, old_parent);
    assert_eq!(new_version("#2-3"), other_pair);

    let stale = plain(
        &server,
        "POST",
        "/summary/staleedit",
        Some(SUMMARIZER_TOKEN),
        &json!({"block": "#0-1", "version": old_pair, "text": "stale pair"}).to_string(),
    )
    .await;
    assert_eq!(stale.status, 409);
    let saved = plain(
        &server,
        "POST",
        "/summary/staleedit",
        Some(SUMMARIZER_TOKEN),
        &json!({"block": "#0-1", "version": new_pair, "text": "new pair"}).to_string(),
    )
    .await;
    assert_eq!(saved.status, 200);
    let saved = plain(
        &server,
        "POST",
        "/summary/staleedit",
        Some(SUMMARIZER_TOKEN),
        &json!({"block": "#2-3", "version": other_pair, "text": "other pair"}).to_string(),
    )
    .await;
    assert_eq!(saved.status, 200);
    let stale_parent = plain(
        &server,
        "POST",
        "/summary/staleedit",
        Some(SUMMARIZER_TOKEN),
        &json!({"block": "#0-3", "version": old_parent, "text": "stale parent"}).to_string(),
    )
    .await;
    assert_eq!(stale_parent.status, 409);

    let blanked = plain(
        &server,
        "POST",
        "/edit/staleedit",
        Some(ADMIN_TOKEN),
        r#"{"id":0,"text":""}"#,
    )
    .await;
    assert_eq!(blanked.status, 200, "{blanked:?}");
    let body = blanked.json();
    assert_eq!(body["memory"]["id"], 0);
    assert_eq!(body["memory"]["text"], "");
    assert_eq!(body["memory"]["date"].as_str().unwrap().len(), 10);
    let recall = plain(
        &server,
        "GET",
        "/recall/staleedit?q=.",
        Some(SUMMARIZER_TOKEN),
        "",
    )
    .await;
    assert_eq!(recall.status, 200);
    let body = recall.json();
    assert_eq!(body["total_matches"], 4);
    assert_eq!(body["memories"][0]["id"], 0);
    assert_eq!(body["memories"][0]["text"], "");
    let view = plain(
        &server,
        "GET",
        "/view/staleedit?lines=4",
        Some(SUMMARIZER_TOKEN),
        "",
    )
    .await;
    assert_eq!(view.status, 200);
    assert!(view.body.contains("#0 "), "{view:?}");
    let added = plain(
        &server,
        "POST",
        "/note/staleedit",
        Some(ADMIN_TOKEN),
        r#"{"text":"fifth fact"}"#,
    )
    .await;
    assert_eq!(added.status, 201);
    assert_eq!(added.json()["memory"]["id"], 4);
}

#[tokio::test]
async fn named_stores_are_isolated_over_mcp_and_plain_routes() {
    let server = start_with_token(&[]).await;
    let work = connect_to(server.addr, "/mcp/team/work", TOKEN).await;
    call(&work, "memory_note", json!({"text": "only in team work"})).await;
    let wake = call(&work, "memory_wake", json!({})).await;
    assert_eq!(
        wake["result"]["entries"][0]["memory"]["text"],
        "only in team work"
    );
    work.cancel().await.unwrap();

    let default = connect(server.addr).await;
    let wake_default = call(&default, "memory_wake", json!({})).await;
    assert_eq!(wake_default["result"]["entries"], json!([]));
    default.cancel().await.unwrap();

    let other = connect_to(server.addr, "/mcp/other", TOKEN).await;
    let wake_other = call(&other, "memory_wake", json!({})).await;
    assert_eq!(wake_other["result"]["entries"], json!([]));
    let recall_other = call(&other, "memory_recall", json!({"pattern": "only"})).await;
    assert_eq!(recall_other["result"]["memories"], json!([]));
    other.cancel().await.unwrap();

    let recall = plain(&server, "GET", "/recall/team/work?q=ONLY", Some(TOKEN), "").await;
    assert_eq!(recall.status, 200);
    let body = recall.json();
    assert_eq!(body["total_matches"], 1);
    assert_eq!(body["memories"][0]["text"], "only in team work");

    let uncreated = plain(&server, "GET", "/recall/other?q=only", Some(TOKEN), "").await;
    assert_eq!(uncreated.status, 200);
    assert_eq!(
        uncreated.json(),
        json!({"memories": [], "total_matches": 0, "truncated": false})
    );

    let view = plain(&server, "GET", "/view/team/work?lines=10", Some(TOKEN), "").await;
    assert_eq!(view.status, 200);
    assert!(view.body.contains("only in team work"));
    assert!(!view.body.contains("Compress"));
    let empty_view = plain(&server, "GET", "/view/other", Some(TOKEN), "").await;
    assert_eq!(empty_view.status, 200);
    assert_eq!(empty_view.body, "");
}

#[tokio::test]
async fn missing_store_reads_empty_and_first_note_creates_it() {
    let server = start_with_token(&[]).await;
    let view = plain(&server, "GET", "/view/fresh", Some(TOKEN), "").await;
    assert_eq!(view.status, 200);
    assert_eq!(view.body, "");
    let recall = plain(&server, "GET", "/recall/fresh?q=.", Some(TOKEN), "").await;
    assert_eq!(recall.status, 200);
    assert_eq!(
        recall.json(),
        json!({"memories": [], "total_matches": 0, "truncated": false})
    );

    let note = plain(
        &server,
        "POST",
        "/note/fresh",
        Some(TOKEN),
        r#"{"text":"  first fact  "}"#,
    )
    .await;
    assert_eq!(note.status, 201);
    let body = note.json();
    assert_eq!(body["memory"]["id"], 0);
    assert_eq!(body["memory"]["text"], "first fact");
    assert_eq!(body["memory"]["date"].as_str().unwrap().len(), 10);
    assert_eq!(body["compression_pending"], 0);

    let view = plain(&server, "GET", "/view/fresh?lines=10", Some(TOKEN), "").await;
    assert_eq!(view.status, 200);
    assert!(view.body.contains("first fact"));
    let recall = plain(&server, "GET", "/recall/fresh?q=FIRST", Some(TOKEN), "").await;
    assert_eq!(recall.json()["total_matches"], 1);

    let wake = connect_to(server.addr, "/mcp/fresh", TOKEN).await;
    let page = call(&wake, "memory_wake", json!({})).await;
    assert_eq!(page["result"]["entries"][0]["memory"]["text"], "first fact");
    wake.cancel().await.unwrap();
}

#[tokio::test]
async fn plain_routes_validate_store_names_and_note_input() {
    let server = start_with_roles(&[]).await;
    for path in [
        "/view/..",
        "/view/%2e%2e",
        "/view/a//b",
        "/view/fresh/",
        "/view/a/./b",
        "/view/bad%20name",
        "/view/%zz",
        "/recall/..",
        "/note/..",
    ] {
        let answer = plain(&server, "GET", path, Some(TOKEN), "").await;
        assert_eq!(answer.status, 400, "{path}: {answer:?}");
        assert!(answer.json()["error"].as_str().is_some(), "{path}");
    }
    let valid = plain(&server, "GET", "/view/team/project", Some(TOKEN), "").await;
    assert_eq!(valid.status, 200);

    let missing = plain(&server, "GET", "/view/team", None, "").await;
    assert_eq!(missing.status, 401);
    assert!(missing.json()["error"].as_str().is_some());
    let wrong = plain(&server, "GET", "/view/team", Some("0000000000000000"), "").await;
    assert_eq!(wrong.status, 401);

    let denied = plain(
        &server,
        "POST",
        "/note/team",
        Some(SUMMARIZER_TOKEN),
        r#"{"text":"summarizers cannot note"}"#,
    )
    .await;
    assert_eq!(denied.status, 403);
    assert!(denied.json()["error"].as_str().is_some());

    let long = format!(r#"{{"text":"{}"}}"#, "x".repeat(281));
    for body in [
        r#"{"text":""}"#,
        r#"{"text":"   "}"#,
        r#"{"text":"one\ntwo"}"#,
        r#"{"text":"one\rtwo"}"#,
        long.as_str(),
        r#"{"text":"ok","extra":1}"#,
        r#"{"missing":"text"}"#,
        "not json",
    ] {
        let answer = plain(&server, "POST", "/note/team", Some(TOKEN), body).await;
        assert_eq!(answer.status, 400, "{body}: {answer:?}");
        assert!(answer.json()["error"].as_str().is_some(), "{body}");
    }

    let admin = plain(
        &server,
        "POST",
        "/note/team",
        Some(ADMIN_TOKEN),
        r#"{"text":"admin fact"}"#,
    )
    .await;
    assert_eq!(admin.status, 201);
    let recall = plain(
        &server,
        "GET",
        "/recall/team?q=.",
        Some(SUMMARIZER_TOKEN),
        "",
    )
    .await;
    assert_eq!(recall.status, 200);
    assert_eq!(recall.json()["total_matches"], 1);
}

#[tokio::test]
async fn view_lines_always_succeed_and_cut_at_line_boundaries() {
    let server = start_with_token(&[]).await;
    for i in 0..5 {
        let answer = plain(
            &server,
            "POST",
            "/note/notes",
            Some(TOKEN),
            &format!(r#"{{"text":"note {i}"}}"#),
        )
        .await;
        assert_eq!(answer.status, 201);
    }
    let zero = plain(&server, "GET", "/view/notes?lines=0", Some(TOKEN), "").await;
    assert_eq!(zero.status, 200);
    assert_eq!(zero.body, "");
    for lines in [1, 2, 3] {
        let answer = plain(
            &server,
            "GET",
            &format!("/view/notes?lines={lines}"),
            Some(TOKEN),
            "",
        )
        .await;
        assert_eq!(answer.status, 200, "lines={lines}: {answer:?}");
        assert!(answer.body.lines().count() <= lines);
        assert!(!answer.body.is_empty());
        assert!(!answer.body.contains("Compress"));
    }
    let five = plain(&server, "GET", "/view/notes?lines=5", Some(TOKEN), "").await;
    assert_eq!(five.status, 200);
    assert_eq!(five.body.lines().count(), 5);
    assert!(five.body.contains("note 0") && five.body.contains("note 4"));
    let six = plain(&server, "GET", "/view/notes?lines=6", Some(TOKEN), "").await;
    assert_eq!(six.status, 200);
    assert_eq!(six.body.lines().count(), 5);

    for i in 5..7 {
        let answer = plain(
            &server,
            "POST",
            "/note/notes",
            Some(TOKEN),
            &format!(r#"{{"text":"note {i}"}}"#),
        )
        .await;
        assert_eq!(answer.status, 201);
    }
    let one_seven = plain(&server, "GET", "/view/notes?lines=1", Some(TOKEN), "").await;
    assert_eq!(one_seven.status, 200);
    assert_eq!(one_seven.body.lines().count(), 1);
    let three_seven = plain(&server, "GET", "/view/notes?lines=3", Some(TOKEN), "").await;
    assert_eq!(three_seven.status, 200);
    assert!(three_seven.body.lines().count() <= 3);

    let added = plain(
        &server,
        "POST",
        "/note/notes",
        Some(TOKEN),
        r#"{"text":"note 7"}"#,
    )
    .await;
    assert_eq!(added.status, 201);
    let four = plain(&server, "GET", "/view/notes?lines=4", Some(TOKEN), "").await;
    assert_eq!(four.status, 200);
    assert!(four.body.lines().count() <= 4);
    let eight = plain(&server, "GET", "/view/notes?lines=8", Some(TOKEN), "").await;
    assert_eq!(eight.status, 200);
    assert_eq!(eight.body.lines().count(), 8);
    let nine = plain(&server, "GET", "/view/notes?lines=9", Some(TOKEN), "").await;
    assert_eq!(nine.status, 200);
    assert_eq!(nine.body.lines().count(), 8);
}

#[tokio::test]
async fn plus_in_query_stays_a_regex_quantifier() {
    let server = start_with_token(&[]).await;
    let note = plain(
        &server,
        "POST",
        "/note/plus",
        Some(TOKEN),
        r#"{"text":"aab"}"#,
    )
    .await;
    assert_eq!(note.status, 201);
    let quantifier = plain(&server, "GET", "/recall/plus?q=a+", Some(TOKEN), "").await;
    assert_eq!(quantifier.status, 200);
    assert_eq!(quantifier.json()["total_matches"], 1);
    assert_eq!(quantifier.json()["memories"][0]["text"], "aab");

    let spaced = plain(
        &server,
        "POST",
        "/note/spaces",
        Some(TOKEN),
        r#"{"text":"a b"}"#,
    )
    .await;
    assert_eq!(spaced.status, 201);
    let escaped_space = plain(&server, "GET", "/recall/spaces?q=a%20b", Some(TOKEN), "").await;
    assert_eq!(escaped_space.status, 200);
    assert_eq!(escaped_space.json()["total_matches"], 1);
}

#[tokio::test]
async fn http_named_store_uses_its_own_stored_config_without_user_config() {
    let root = tempfile::tempdir().unwrap();
    let memory = root.path().join("memory");
    let default = OptMem::new(SqliteStorage::initialize(&memory).unwrap());
    default
        .configure(&[(ConfigKey::EntryChars, Some(20))])
        .unwrap();
    let tight = OptMem::new(SqliteStorage::initialize_store(&memory, "tight").unwrap());
    tight
        .configure(&[(ConfigKey::EntryChars, Some(5))])
        .unwrap();
    let token = token_file(root.path(), &format!("agent {TOKEN}\n"), 0o600);
    let mut command = command_with_init(root.path(), false);
    command
        .args(["--bind", "127.0.0.1:0", "--token-file"])
        .arg(token);
    let server = start(root, command).await;
    assert!(!server.root.path().join("config.toml").exists());

    let default_client = connect(server.addr).await;
    call(
        &default_client,
        "memory_note",
        json!({"text": "1234567890"}),
    )
    .await;
    let too_long_default = call_raw(
        &default_client,
        "memory_note",
        json!({"text": "x".repeat(21)}),
    )
    .await;
    assert_eq!(too_long_default.is_error, Some(true));
    assert!(
        too_long_default.structured_content.as_ref().unwrap()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("limit 20")
    );
    default_client.cancel().await.unwrap();

    let rejected = plain(
        &server,
        "POST",
        "/note/tight",
        Some(TOKEN),
        r#"{"text":"1234567890"}"#,
    )
    .await;
    assert_eq!(rejected.status, 400);
    assert!(
        rejected.json()["error"]
            .as_str()
            .unwrap()
            .contains("limit 5")
    );
    let accepted = plain(
        &server,
        "POST",
        "/note/tight",
        Some(TOKEN),
        r#"{"text":"12345"}"#,
    )
    .await;
    assert_eq!(accepted.status, 201);
}

#[tokio::test]
async fn plain_recall_and_view_match_tool_semantics_and_etag() {
    let server = start_with_roles(&[]).await;
    for text in ["Alpha café", "Beta plan"] {
        let answer = plain(
            &server,
            "POST",
            "/note/notes",
            Some(TOKEN),
            &format!(r#"{{"text":"{text}"}}"#),
        )
        .await;
        assert_eq!(answer.status, 201);
    }
    let recall = plain(&server, "GET", "/recall/notes?q=CAF%C3%89", Some(TOKEN), "").await;
    assert_eq!(recall.status, 200);
    let body = recall.json();
    assert_eq!(body["total_matches"], 1);
    assert_eq!(body["truncated"], false);
    assert_eq!(body["memories"][0]["id"], 0);
    assert_eq!(body["memories"][0]["text"], "Alpha café");
    assert_eq!(body["memories"][0].as_object().unwrap().len(), 3);

    let missing_q = plain(&server, "GET", "/recall/notes", Some(TOKEN), "").await;
    assert_eq!(missing_q.status, 400);
    let empty_q = plain(&server, "GET", "/recall/notes?q=", Some(TOKEN), "").await;
    assert_eq!(empty_q.status, 400);
    let bad_regex = plain(&server, "GET", "/recall/notes?q=%5B", Some(TOKEN), "").await;
    assert_eq!(bad_regex.status, 400);
    assert!(
        bad_regex.json()["error"]
            .as_str()
            .unwrap()
            .contains("bad regex")
    );

    let view = plain(&server, "GET", "/view/notes?lines=2", Some(TOKEN), "").await;
    assert_eq!(view.status, 200);
    assert_eq!(
        view.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(view.body.lines().count(), 2);
    assert!(view.body.contains("Alpha café"));
    assert!(view.body.contains("Beta plan"));
    assert!(!view.body.contains("Compress"));
    let etag = view.header("etag").expect("etag").to_owned();
    assert!(etag.starts_with('"'));

    let auth = format!("Bearer {TOKEN}");
    let cached = request(
        server.addr,
        "GET",
        "/view/notes?lines=2",
        &server.addr.to_string(),
        &[
            ("Authorization", auth.as_str()),
            ("If-None-Match", etag.as_str()),
        ],
        "",
    )
    .await;
    assert_eq!(cached.status, 304);
    assert_eq!(cached.body, "");

    let one_line = plain(&server, "GET", "/view/notes?lines=1", Some(TOKEN), "").await;
    assert_eq!(one_line.status, 200);
    assert_eq!(one_line.body.lines().count(), 1);
    assert!(!one_line.body.contains("Compress"));

    let bad_lines = plain(&server, "GET", "/view/notes?lines=abc", Some(TOKEN), "").await;
    assert_eq!(bad_lines.status, 400);

    let added = plain(
        &server,
        "POST",
        "/note/notes",
        Some(TOKEN),
        r#"{"text":"Gamma"}"#,
    )
    .await;
    assert_eq!(added.status, 201);
    let due = plain(&server, "GET", "/due/notes", Some(SUMMARIZER_TOKEN), "").await;
    assert_eq!(due.status, 200);
    let job = due.json()["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["block"] == "#0-1")
        .unwrap()
        .clone();
    let saved = plain(
        &server,
        "POST",
        "/summary/notes",
        Some(SUMMARIZER_TOKEN),
        &json!({"block": "#0-1", "version": job["version"], "text": "both facts"}).to_string(),
    )
    .await;
    assert_eq!(saved.status, 200);
    let changed = plain(&server, "GET", "/view/notes?lines=2", Some(TOKEN), "").await;
    assert_eq!(changed.status, 200);
    assert_ne!(changed.header("etag"), Some(etag.as_str()));
    assert_ne!(changed.body, view.body);
    let stale = request(
        server.addr,
        "GET",
        "/view/notes?lines=2",
        &server.addr.to_string(),
        &[
            ("Authorization", auth.as_str()),
            ("If-None-Match", etag.as_str()),
        ],
        "",
    )
    .await;
    assert_eq!(stale.status, 200);
    assert_eq!(stale.body, changed.body);
}

#[tokio::test]
async fn http_mcp_tools_enforce_token_roles_and_are_not_limited_per_store() {
    let server = start_with_roles(&[]).await;
    let agent = connect_to(server.addr, "/mcp/team", TOKEN).await;
    let names: Vec<String> = agent
        .list_tools(None)
        .await
        .unwrap()
        .tools
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert_eq!(
        names,
        [
            "memory_note",
            "memory_recall",
            "memory_zoom",
            "memory_wake",
            "memory_nap"
        ]
    );
    call(&agent, "memory_note", json!({"text": "first fact"})).await;
    call(&agent, "memory_note", json!({"text": "second fact"})).await;
    let denied = call_raw(
        &agent,
        "memory_nap",
        json!({"block": "0-1", "text": "agent cannot submit"}),
    )
    .await;
    assert_eq!(denied.is_error, Some(true));
    assert_eq!(
        denied.structured_content.as_ref().unwrap()["error"]["code"],
        "permission_denied"
    );
    agent.cancel().await.unwrap();

    let summarizer = connect_to(server.addr, "/mcp/team", SUMMARIZER_TOKEN).await;
    let names: Vec<String> = summarizer
        .list_tools(None)
        .await
        .unwrap()
        .tools
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert_eq!(
        names,
        ["memory_recall", "memory_zoom", "memory_wake", "memory_nap"]
    );
    let denied = call_raw(
        &summarizer,
        "memory_note",
        json!({"text": "summarizer cannot note"}),
    )
    .await;
    assert_eq!(denied.is_error, Some(true));
    assert_eq!(
        denied.structured_content.as_ref().unwrap()["error"]["code"],
        "permission_denied"
    );
    let recall = call(&summarizer, "memory_recall", json!({"pattern": "first"})).await;
    assert_eq!(recall["result"]["memories"][0]["text"], "first fact");
    let query = call(&summarizer, "memory_nap", json!({})).await;
    let version = query["result"]["next_compression"]["version"]
        .as_str()
        .unwrap()
        .to_owned();
    let saved = call(
        &summarizer,
        "memory_nap",
        json!({"block": "0-1", "text": "both facts", "version": version}),
    )
    .await;
    assert_eq!(saved["result"]["submission"], "saved");
    summarizer.cancel().await.unwrap();

    let admin = connect_to(server.addr, "/mcp/team", ADMIN_TOKEN).await;
    let names: Vec<String> = admin
        .list_tools(None)
        .await
        .unwrap()
        .tools
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert_eq!(
        names,
        [
            "memory_note",
            "memory_recall",
            "memory_zoom",
            "memory_forget",
            "memory_wake",
            "memory_nap"
        ]
    );
    call(&admin, "memory_note", json!({"text": "third fact"})).await;
    let forget = call(&admin, "memory_forget", json!({"block": "0-1"})).await;
    assert_eq!(forget["result"]["invalidated_blocks"], json!(["0-1"]));
    admin.cancel().await.unwrap();
}

fn open_memory(server: &Server, store: &str) -> OptMem<SqliteStorage> {
    let path = server.root.path().join("memory");
    let storage = if store.is_empty() {
        SqliteStorage::open(&path).unwrap()
    } else {
        SqliteStorage::open_store(&path, store).unwrap()
    };
    OptMem::new(storage)
}

fn day() -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(2026, 10, 7).unwrap()
}

fn settle_below_top(memory: &OptMem<SqliteStorage>) {
    loop {
        let request = memory.next_compression(None).unwrap().unwrap();
        if request.block.size() == 32 {
            break;
        }
        memory
            .submit_summary(request.block, &request.version, "settled")
            .unwrap();
    }
}

#[tokio::test]
async fn view_expands_missing_summaries_and_keeps_etag_stable() {
    let server = start_with_roles(&[]).await;
    let memory = open_memory(&server, "shrunk");
    for i in 0..4 {
        memory.note(day(), &format!("note {i}")).unwrap();
    }
    let task = memory.next_compression(None).unwrap().unwrap();
    memory
        .submit_summary(task.block, &task.version, "pair summary")
        .unwrap();
    let before = plain(
        &server,
        "GET",
        "/view/shrunk?lines=2",
        Some(SUMMARIZER_TOKEN),
        "",
    )
    .await;
    assert_eq!(before.status, 200);
    assert!(before.body.contains("pair summary"));

    memory.forget("0-1".parse().unwrap()).unwrap();
    let view = plain(
        &server,
        "GET",
        "/view/shrunk?lines=2",
        Some(SUMMARIZER_TOKEN),
        "",
    )
    .await;
    assert_eq!(view.status, 200);
    assert!(view.body.contains("note 0"));
    assert!(view.body.contains("note 1"));
    assert!(!view.body.contains("not compressed yet"));
    assert!(!view.body.contains("Compress"));
    let again = plain(
        &server,
        "GET",
        "/view/shrunk?lines=2",
        Some(SUMMARIZER_TOKEN),
        "",
    )
    .await;
    assert_eq!(again.body, view.body);
    let etag = view.header("etag").expect("etag").to_owned();
    assert_eq!(again.header("etag"), Some(etag.as_str()));
    let auth = format!("Bearer {SUMMARIZER_TOKEN}");
    let cached = request(
        server.addr,
        "GET",
        "/view/shrunk?lines=2",
        &server.addr.to_string(),
        &[
            ("Authorization", auth.as_str()),
            ("If-None-Match", etag.as_str()),
        ],
        "",
    )
    .await;
    assert_eq!(cached.status, 304);
    assert_eq!(cached.body, "");
}

#[tokio::test]
async fn due_and_summary_routes_enforce_roles_versions_and_statuses() {
    let server = start_with_roles(&[]).await;
    let memory = open_memory(&server, "jobs");
    for i in 0..32 {
        memory.note(day(), &format!("fact {i}")).unwrap();
    }
    settle_below_top(&memory);

    let missing_token = plain(&server, "GET", "/due/jobs", None, "").await;
    assert_eq!(missing_token.status, 401);
    let agent = plain(&server, "GET", "/due/jobs", Some(TOKEN), "").await;
    assert_eq!(agent.status, 403);
    let due = plain(&server, "GET", "/due/jobs", Some(SUMMARIZER_TOKEN), "").await;
    assert_eq!(due.status, 200);
    let jobs = due.json()["jobs"].as_array().unwrap().clone();
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    assert_eq!(job["block"], "#0-31");
    assert_eq!(job["size"], 32);
    assert_eq!(job["max_bytes"], 280);
    assert!(job["version"].as_str().is_some_and(|v| !v.is_empty()));
    assert_eq!(job["sources"].as_array().unwrap().len(), 2);
    assert_eq!(job["sources"][0]["kind"], "summary");
    assert_eq!(job["sources"][0]["block"], "0-15");

    let body = json!({"block": "#0-31", "version": job["version"], "text": "all facts"});
    let denied = plain(
        &server,
        "POST",
        "/summary/jobs",
        Some(TOKEN),
        &body.to_string(),
    )
    .await;
    assert_eq!(denied.status, 403);
    let saved = plain(
        &server,
        "POST",
        "/summary/jobs",
        Some(SUMMARIZER_TOKEN),
        &body.to_string(),
    )
    .await;
    assert_eq!(saved.status, 200);
    assert_eq!(saved.json(), json!({"block": "#0-31", "status": "saved"}));
    let repeat = plain(
        &server,
        "POST",
        "/summary/jobs",
        Some(SUMMARIZER_TOKEN),
        &json!({"block": "#0-31", "version": "old", "text": "again"}).to_string(),
    )
    .await;
    assert_eq!(repeat.status, 200);
    assert_eq!(repeat.json()["status"], "already_settled");
    let empty_due = plain(&server, "GET", "/due/jobs", Some(SUMMARIZER_TOKEN), "").await;
    assert_eq!(empty_due.json(), json!({"jobs": []}));

    let other = open_memory(&server, "other");
    for i in 0..4 {
        other.note(day(), &format!("item {i}")).unwrap();
    }
    let due = plain(&server, "GET", "/due/other", Some(SUMMARIZER_TOKEN), "").await;
    let job = due.json()["jobs"][0].clone();
    assert_eq!(job["block"], "#0-1");
    assert_eq!(job["sources"][0]["kind"], "raw");
    for bad in [
        json!({"block": "#0-1", "version": "wrong", "text": "ok"}),
        json!({"block": "#0-1", "version": job["version"], "text": ""}),
        json!({"block": "#0-1", "version": job["version"], "text": "one\ntwo"}),
        json!({"block": "#1024-2047", "version": "v", "text": "ok"}),
        json!({"block": "#0-0", "version": "v", "text": "ok"}),
        json!({"block": "0-1", "version": job["version"], "text": "ok", "extra": 1}),
    ] {
        let answer = plain(
            &server,
            "POST",
            "/summary/other",
            Some(SUMMARIZER_TOKEN),
            &bad.to_string(),
        )
        .await;
        let expected = if bad["version"] == "wrong" { 409 } else { 400 };
        assert_eq!(answer.status, expected, "{bad}: {answer:?}");
        assert!(answer.json()["error"].as_str().is_some());
    }
    let saved = plain(
        &server,
        "POST",
        "/summary/other",
        Some(SUMMARIZER_TOKEN),
        &json!({"block": "#0-1", "version": job["version"], "text": "first pair"}).to_string(),
    )
    .await;
    assert_eq!(saved.status, 200);
}

#[tokio::test]
async fn source_change_returns_409_and_mcp_wake_stays_ready_with_pending() {
    let server = start_with_roles(&[]).await;
    let memory = open_memory(&server, "stale");
    for i in 0..32 {
        memory.note(day(), &format!("fact {i}")).unwrap();
    }
    settle_below_top(&memory);
    let due = plain(&server, "GET", "/due/stale", Some(SUMMARIZER_TOKEN), "").await;
    let job = due.json()["jobs"][0].clone();
    assert_eq!(job["block"], "#0-31");
    let old_version = job["version"].as_str().unwrap().to_owned();

    memory.forget("16-31".parse().unwrap()).unwrap();
    let rebuilt = memory
        .due_jobs()
        .unwrap()
        .into_iter()
        .find(|job| job.block == "16-31".parse().unwrap())
        .unwrap();
    memory
        .submit_summary(
            "16-31".parse().unwrap(),
            &rebuilt.version,
            "different second half",
        )
        .unwrap();

    let stale = plain(
        &server,
        "POST",
        "/summary/stale",
        Some(SUMMARIZER_TOKEN),
        &json!({"block": "#0-31", "version": old_version, "text": "stale"}).to_string(),
    )
    .await;
    assert_eq!(stale.status, 409);
    assert!(stale.json()["error"].as_str().is_some());

    let mcp = connect_to(server.addr, "/mcp/stale", SUMMARIZER_TOKEN).await;
    let wake = call(&mcp, "memory_wake", json!({})).await;
    assert_eq!(wake["result"]["state"], "ready");
    assert_eq!(wake["result"]["awake"], true);
    let pending = wake["result"]["next_compression"].clone();
    assert_eq!(pending["block"], "0-31");
    assert_ne!(pending["version"], old_version);
    let refused = call_raw(
        &mcp,
        "memory_nap",
        json!({"block": "0-31", "text": "stale", "version": old_version}),
    )
    .await;
    assert_eq!(refused.is_error, Some(true));
    let data = refused.structured_content.unwrap();
    assert_eq!(data["error"]["code"], "invalid_memory_operation");
    assert!(data["error"]["message"].as_str().unwrap().contains("0-31"));
    let saved = call(
        &mcp,
        "memory_nap",
        json!({"block": "0-31", "text": "all facts", "version": pending["version"]}),
    )
    .await;
    assert_eq!(saved["result"]["submission"], "saved");
    mcp.cancel().await.unwrap();

    let repeat = plain(
        &server,
        "POST",
        "/summary/stale",
        Some(SUMMARIZER_TOKEN),
        &json!({"block": "#0-31", "version": old_version, "text": "again"}).to_string(),
    )
    .await;
    assert_eq!(repeat.status, 200);
    assert_eq!(repeat.json()["status"], "already_settled");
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
async fn plain_routes_require_a_token_and_a_listed_host_in_every_mode() {
    let server = start_with_token(&["--allowed-host", "plain.example:8787"]).await;
    for (method, path, body) in [
        ("GET", "/view/store", ""),
        ("GET", "/recall/store?q=.", ""),
        ("POST", "/note/store", r#"{"text":"denied"}"#),
    ] {
        let unlisted = plain_on_host(
            &server,
            method,
            path,
            "unlisted.example:8787",
            Some(TOKEN),
            body,
        )
        .await;
        assert_eq!(unlisted.status, 403, "{method} {path}");
        assert!(unlisted.json()["error"].as_str().is_some());
        let missing = plain_on_host(&server, method, path, "plain.example:8787", None, body).await;
        assert_eq!(missing.status, 401, "{method} {path}");
        assert!(missing.json()["error"].as_str().is_some());
    }
    let note = plain_on_host(
        &server,
        "POST",
        "/note/store",
        "plain.example:8787",
        Some(TOKEN),
        r#"{"text":"listed host note"}"#,
    )
    .await;
    assert_eq!(note.status, 201);
    let view = plain_on_host(
        &server,
        "GET",
        "/view/store",
        "plain.example:8787",
        Some(TOKEN),
        "",
    )
    .await;
    assert_eq!(view.status, 200);
    assert!(view.body.contains("listed host note"));
    let recall = plain_on_host(
        &server,
        "GET",
        "/recall/store?q=listed",
        "plain.example:8787",
        Some(TOKEN),
        "",
    )
    .await;
    assert_eq!(recall.status, 200);
    assert_eq!(recall.json()["total_matches"], 1);
}

#[tokio::test]
async fn loopback_without_a_token_file_serves_mcp_openly_but_not_plain_routes() {
    let root = tempfile::tempdir().unwrap();
    let mut command = command(root.path());
    command.args(["--bind", "127.0.0.1:0"]);
    let server = start(root, command).await;
    assert_eq!(initialize_status(server.addr, None).await, 200);

    for (method, path, body) in [
        ("GET", "/view/store", ""),
        ("GET", "/recall/store?q=.", ""),
        ("POST", "/note/store", r#"{"text":"no token file"}"#),
    ] {
        let answer = plain(&server, method, path, None, body).await;
        assert_eq!(answer.status, 401, "{method} {path}: {answer:?}");
        assert!(answer.json()["error"].as_str().is_some());
    }
    let arbitrary = plain(
        &server,
        "POST",
        "/note/store",
        Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        r#"{"text":"arbitrary token"}"#,
    )
    .await;
    assert_eq!(arbitrary.status, 401);
}

#[tokio::test]
async fn non_loopback_with_a_token_file_starts() {
    let root = tempfile::tempdir().unwrap();
    // This one listens on every interface, so its token is not the one in the source.
    let random = || RandomState::new().build_hasher().finish();
    let secret = format!("{:016x}{:016x}", random(), random());
    let token = token_file(root.path(), &format!("agent {secret}\n"), 0o600);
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
    assert_token_file_refused("agent fifteen-bytes-x\n", 0o600, "shorter than 16 bytes").await;
}

#[tokio::test]
async fn token_not_carryable_in_a_header_is_refused() {
    assert_token_file_refused("agent pässwörd-pässwörd\n", 0o600, "printable ASCII").await;
}

#[tokio::test]
async fn single_token_without_a_role_is_refused() {
    assert_token_file_refused(&format!("{TOKEN}\n"), 0o600, "<role> <token>").await;
    assert_token_file_refused(&format!("agent {TOKEN} extra\n"), 0o600, "<role> <token>").await;
}

#[tokio::test]
async fn unknown_role_is_refused() {
    assert_token_file_refused(&format!("owner {TOKEN}\n"), 0o600, "unknown role").await;
}

#[tokio::test]
async fn duplicate_token_is_refused() {
    let duplicate = format!("agent {TOKEN}\nadmin {TOKEN}\n");
    assert_token_file_refused(&duplicate, 0o600, "duplicate token").await;
}

#[cfg(unix)]
#[tokio::test]
async fn world_readable_token_file_is_refused() {
    assert_token_file_refused(&format!("agent {TOKEN}\n"), 0o644, "open to other users").await;
}

#[cfg(unix)]
#[tokio::test]
async fn group_readable_token_file_is_accepted() {
    let root = tempfile::tempdir().unwrap();
    let token = token_file(root.path(), &format!("agent {TOKEN}\n"), 0o640);
    let mut command = command(root.path());
    command
        .args(["--bind", "127.0.0.1:0", "--token-file"])
        .arg(token);
    let server = start(root, command).await;
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(initialize_status(server.addr, Some(&bearer)).await, 200);
}

#[tokio::test]
async fn named_mcp_paths_are_validated_and_other_paths_are_not_found() {
    let server = start_with_token(&[]).await;
    let host = server.addr.to_string();
    let bearer = format!("Bearer {TOKEN}");
    let bearer = Some(bearer.as_str());
    let post = |path| status(server.addr, "POST", path, &host, bearer, INITIALIZE);
    assert_eq!(post("/").await, 404);
    assert_eq!(post("/not-mcp").await, 404);
    assert_eq!(post("/mcp/work").await, 200);
    assert_eq!(post("/mcp/team/work").await, 200);
    assert_eq!(post("/mcp/").await, 400);
    assert_eq!(post("/mcp/work/").await, 400);
    assert_eq!(post("/mcp/a//b").await, 400);
    assert_eq!(post("/mcp/..").await, 400);
    assert_eq!(post("/mcp/%2e%2e").await, 400);
    assert_eq!(post("/mcp/bad%20name").await, 400);
    assert_eq!(post("/mcp/.hidden").await, 200);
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
