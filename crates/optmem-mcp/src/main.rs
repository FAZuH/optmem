use std::collections::VecDeque;
use std::fs::File;
use std::future::IntoFuture;
use std::io::Read;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use axum::Router;
use axum::body;
use axum::extract::Extension;
use axum::extract::Request;
use axum::extract::State;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::http::header;
use axum::middleware::Next;
use axum::middleware::{self};
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::get;
use axum::routing::post;
use chrono::Local;
use clap::Parser;
use clap::ValueEnum;
use optmem::Block;
use optmem::Error;
use optmem::Memory;
use optmem::OptMem;
use optmem::SummaryStatus;
use optmem::instructions;
use optmem::settings::AppSettings;
use optmem::storage::SqliteStorage;
use optmem_agent::MemoryTools;
use optmem_agent::ToolPolicy;
use optmem_agent::tool_definitions;
use optmem_agent::types::MemoryNode;
use optmem_mcp::INSTRUCTIONS;
use rmcp::RoleServer;
use rmcp::ServerHandler;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::model::CallToolResponse;
use rmcp::model::ErrorData;
use rmcp::model::Implementation;
use rmcp::model::ListToolsResult;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::ServerCapabilities;
use rmcp::model::ServerConfig;
use rmcp::model::Tool;
use rmcp::service::RequestContext;
use rmcp::transport::stdio;
use rmcp::transport::streamable_http_server::StreamableHttpServerConfig;
use rmcp::transport::streamable_http_server::StreamableHttpService;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use tokio::net::TcpListener;

/// How long HTTP shutdown waits for open requests before dropping them.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const BODY_LIMIT: usize = 64 * 1024;
/// Most open per-store connections kept at once; least recently used ones are
/// evicted on demand.
const MAX_STORE_CONNECTIONS: usize = 16;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Transport {
    Stdio,
    Http,
}

#[derive(Parser)]
#[command(version, about = "OptMem MCP server over stdio or Streamable HTTP")]
struct Cli {
    /// User config file; defaults to $XDG_CONFIG_HOME/optmem/config.toml
    #[arg(long = "config", env = "OPTMEM_CONFIG")]
    config_file: Option<PathBuf>,
    /// Override storage_dir from the user config
    #[arg(long, env = "MEMORY_DIR")]
    memory_dir: Option<PathBuf>,
    /// Named store inside the memory database for stdio; omit for the default store
    #[arg(long, env = "OPTMEM_STORE")]
    store: Option<String>,
    /// Write the markdown memory snapshot here after every update
    #[arg(long, env = "OPTMEM_INSTRUCTION_PATH")]
    instruction_path: Option<PathBuf>,
    /// Explicitly initialize the memory before serving (idempotent)
    #[arg(long)]
    init: bool,
    /// Allow reads only; refuse note appends and summary submissions
    #[arg(long, conflicts_with = "allow_forget")]
    read_only: bool,
    /// Expose the summary-repair tool (never deletes original memories)
    #[arg(long)]
    allow_forget: bool,
    /// stdio for a client that spawns this process, http for network clients
    #[arg(long, value_enum, default_value = "stdio")]
    transport: Transport,
    /// Address for --transport http; bind the Tailscale address to stay off other interfaces
    #[arg(long, default_value = "127.0.0.1:8787")]
    bind: SocketAddr,
    /// Extra Host header value the HTTP transport accepts, e.g. a MagicDNS name (repeatable)
    #[arg(long = "allowed-host")]
    allowed_hosts: Vec<String>,
    /// Bearer token file for --transport http: '<role> <token>' lines, each token at least
    /// 16 bytes, file closed to other users. Required unless --bind is a loopback address
    #[arg(long, env = "OPTMEM_MCP_TOKEN_FILE")]
    token_file: Option<PathBuf>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("optmem-mcp: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(cli));
    // Tokio's blocking stdin reader cannot be cancelled while the client keeps
    // its pipe open. Bound shutdown so Ctrl-C can still terminate the process.
    runtime.shutdown_timeout(Duration::from_secs(1));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("optmem-mcp: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.transport {
        Transport::Stdio => {
            if let Some(store) = &cli.store {
                optmem::store::validate(store)?;
            }
            serve_stdio(open_memory(&cli)?).await
        }
        Transport::Http => {
            if cli.store.is_some() {
                return Err("--store/OPTMEM_STORE selects a store for stdio; over HTTP choose the store in the URL path (/mcp/<name>)".into());
            }
            let tokens = http_tokens(&cli)?;
            let context = open_http(&cli, tokens)?;
            serve_http(cli, context).await
        }
    }
}

fn missing_store(error: Error, path: &Path) -> Error {
    match error {
        Error::MissingStore(_) => Error::Invalid(format!(
            "No memory at {}. Initialize it with memo init, or start this server with --init.",
            path.display()
        )),
        other => other,
    }
}

fn open_memory(cli: &Cli) -> Result<MemoryTools<SqliteStorage>, Box<dyn std::error::Error>> {
    let settings = AppSettings::load(cli.config_file.clone())?;
    let path = settings.storage_dir(cli.memory_dir.as_deref())?;
    let storage = match (cli.store.as_deref(), cli.init) {
        (Some(store), true) => SqliteStorage::initialize_store(&path, store)?,
        (Some(store), false) => {
            SqliteStorage::open_store(&path, store).map_err(|error| missing_store(error, &path))?
        }
        (None, true) => SqliteStorage::initialize(&path)?,
        (None, false) => SqliteStorage::open(&path).map_err(|error| missing_store(error, &path))?,
    };
    let config = settings.memory_config_in(&path, cli.store.as_deref().unwrap_or(""))?;
    let settings = if cli.init {
        settings.initialize(&path, &config)?
    } else {
        settings
    };
    let memory = Arc::new(OptMem::with_config(storage, config)?);
    let instruction_path = settings.instruction_path(cli.instruction_path.as_deref())?;
    let policy = if cli.read_only {
        ToolPolicy::read_only()
    } else {
        ToolPolicy {
            allow_notes: true,
            allow_submit: true,
            allow_forget: cli.allow_forget,
        }
    };
    Ok(MemoryTools::new(memory)
        .with_policy(policy)
        .with_caller_managed_lifecycle()
        .with_instruction_path(instruction_path))
}

fn open_http(
    cli: &Cli,
    tokens: Option<Arc<TokenTable>>,
) -> Result<HttpContext, Box<dyn std::error::Error>> {
    let settings = AppSettings::load(cli.config_file.clone())?;
    let path = settings.storage_dir(cli.memory_dir.as_deref())?;
    let storage = if cli.init {
        SqliteStorage::initialize(&path)?
    } else {
        SqliteStorage::open(&path).map_err(|error| missing_store(error, &path))?
    };
    let config = settings.memory_config_in(&path, "")?;
    let settings = if cli.init {
        settings.initialize(&path, &config)?
    } else {
        settings
    };
    let instruction_path = settings.instruction_path(cli.instruction_path.as_deref())?;
    let default_memory = Arc::new(OptMem::with_config(storage, config)?);
    let memories = Mutex::new(VecDeque::from([(String::new(), default_memory)]));
    let stores = Arc::new(StoreSet {
        path,
        settings,
        instruction_path,
        memories,
    });
    Ok(HttpContext {
        stores,
        flags: ServerFlags {
            read_only: cli.read_only,
            allow_forget: cli.allow_forget,
        },
        tokens,
        allowed_hosts: Arc::new(Vec::new()),
    })
}

#[derive(Clone)]
struct HttpContext {
    stores: Arc<StoreSet>,
    flags: ServerFlags,
    tokens: Option<Arc<TokenTable>>,
    allowed_hosts: Arc<Vec<String>>,
}

#[derive(Clone, Copy, Debug)]
struct ServerFlags {
    read_only: bool,
    allow_forget: bool,
}

struct StoreSet {
    path: PathBuf,
    settings: AppSettings,
    instruction_path: Option<PathBuf>,
    memories: Mutex<VecDeque<(String, Arc<OptMem<SqliteStorage>>)>>,
}

impl StoreSet {
    fn memory(&self, store: &str) -> Result<Arc<OptMem<SqliteStorage>>, Error> {
        {
            let mut memories = self.memories.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(index) = memories.iter().position(|(name, _)| name == store) {
                let entry = memories.remove(index).expect("position found an entry");
                let memory = entry.1.clone();
                memories.push_back(entry);
                return Ok(memory);
            }
        }
        let config = self.settings.memory_config_in(&self.path, store)?;
        let storage = if store.is_empty() {
            SqliteStorage::open(&self.path)?
        } else {
            SqliteStorage::open_store(&self.path, store)?
        };
        let memory = Arc::new(OptMem::with_config(storage, config)?);
        let mut memories = self.memories.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = memories.iter().position(|(name, _)| name == store) {
            let entry = memories.remove(index).expect("position found an entry");
            let existing = entry.1.clone();
            memories.push_back(entry);
            return Ok(existing);
        }
        while memories.len() >= MAX_STORE_CONNECTIONS {
            memories.pop_front();
        }
        memories.push_back((store.to_owned(), memory.clone()));
        Ok(memory)
    }

    fn refresh(&self, memory: &OptMem<SqliteStorage>) {
        if let Some(path) = &self.instruction_path
            && let Err(error) = instructions::refresh(memory, path)
        {
            eprintln!("optmem-mcp: instruction snapshot: {error}");
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Role {
    Agent,
    Summarizer,
    Admin,
}

impl FromStr for Role {
    type Err = ();
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "agent" => Ok(Self::Agent),
            "summarizer" => Ok(Self::Summarizer),
            "admin" => Ok(Self::Admin),
            _ => Err(()),
        }
    }
}

#[derive(Debug)]
struct TokenEntry {
    role: Role,
    token: Arc<str>,
}

#[derive(Debug, Default)]
struct TokenTable {
    entries: Vec<TokenEntry>,
}

impl TokenTable {
    fn find(&self, presented: &str) -> Option<Role> {
        let mut found = None;
        for entry in &self.entries {
            if constant_time_eq(presented.as_bytes(), entry.token.as_bytes()) {
                found = Some(entry.role);
            }
        }
        found
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Access {
    Role(Role),
    Open,
}

#[derive(Clone, Debug)]
struct StoreBinding {
    name: String,
}

fn policy_for(access: Access, flags: ServerFlags) -> ToolPolicy {
    if flags.read_only {
        return ToolPolicy::read_only();
    }
    match access {
        Access::Open => ToolPolicy {
            allow_notes: true,
            allow_submit: true,
            allow_forget: flags.allow_forget,
        },
        Access::Role(Role::Agent) => ToolPolicy {
            allow_notes: true,
            allow_submit: false,
            allow_forget: false,
        },
        Access::Role(Role::Summarizer) => ToolPolicy {
            allow_notes: false,
            allow_submit: true,
            allow_forget: false,
        },
        Access::Role(Role::Admin) => ToolPolicy {
            allow_notes: true,
            allow_submit: true,
            allow_forget: true,
        },
    }
}

#[derive(Clone, Debug, Serialize)]
struct MemoryJson {
    id: u64,
    date: String,
    text: String,
}

impl From<Memory> for MemoryJson {
    fn from(memory: Memory) -> Self {
        Self {
            id: memory.id,
            date: memory.date.to_string(),
            text: memory.text,
        }
    }
}

#[derive(Serialize)]
struct NoteBody {
    memory: MemoryJson,
    compression_pending: Option<u64>,
}

#[derive(Serialize)]
struct RecallBody {
    memories: Vec<MemoryJson>,
    total_matches: u64,
    truncated: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteRequest {
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditRequest {
    id: u64,
    text: String,
    #[serde(default)]
    drop_summaries: bool,
}

#[derive(Serialize)]
struct CoveringSummaryJson {
    block: String,
    text: String,
}

#[derive(Serialize)]
struct EditBody {
    memory: MemoryJson,
    summaries: Vec<CoveringSummaryJson>,
    dropped: Vec<String>,
    compression_pending: Option<u64>,
}

#[derive(Serialize)]
struct DueBody {
    jobs: Vec<DueJobJson>,
}

#[derive(Serialize)]
struct DueJobJson {
    block: String,
    size: u64,
    sources: Vec<MemoryNode>,
    max_bytes: usize,
    version: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SummaryRequest {
    block: String,
    version: String,
    text: String,
}

#[derive(Serialize)]
struct SummaryBody {
    block: String,
    status: &'static str,
}

async fn serve_stdio(tools: MemoryTools<SqliteStorage>) -> Result<(), Box<dyn std::error::Error>> {
    let service = optmem_mcp::OptMemServer::new(tools).serve(stdio()).await?;
    let cancellation = service.cancellation_token();
    tokio::select! {
        result = service.waiting() => { result?; },
        result = shutdown_signal() => {
            result?;
            cancellation.cancel();
        },
    }
    Ok(())
}

/// Resolves on Ctrl-C and, on Unix, on SIGTERM.
async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::SignalKind;
        use tokio::signal::unix::signal;
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

async fn serve_http(cli: Cli, mut context: HttpContext) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(cli.bind).await?;
    // --bind may ask for port 0; accept Host headers for the port actually bound.
    let address = listener.local_addr()?;
    let port = address.port();
    let mut hosts = vec![
        address.to_string(),
        format!("localhost:{port}"),
        format!("127.0.0.1:{port}"),
    ];
    hosts.extend(cli.allowed_hosts.iter().cloned());
    context.allowed_hosts = Arc::new(hosts.clone());
    let config = StreamableHttpServerConfig::default().with_allowed_hosts(hosts);
    // Open client streams never finish by themselves, so shutdown has to end them.
    let shutdown = config.cancellation_token.clone();
    let stopping = shutdown.clone();
    let service_context = context.clone();
    let service = StreamableHttpService::new(
        move || Ok(HttpMcpServer::new(service_context.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let auth_required = context.tokens.is_some();
    let mcp = Router::new()
        .route_service("/mcp", service.clone())
        .route_service("/mcp/{*store}", service)
        .layer(middleware::from_fn_with_state(context.clone(), bind_store));
    let plain = Router::new()
        .route("/note/{*store}", post(note_route))
        .route("/edit/{*store}", post(edit_route))
        .route("/recall/{*store}", get(recall_route))
        .route("/view/{*store}", get(view_route))
        .route("/due/{*store}", get(due_route))
        .route("/summary/{*store}", post(summary_route))
        .layer(middleware::from_fn_with_state(context.clone(), bind_store))
        .layer(middleware::from_fn_with_state(
            context.clone(),
            require_plain_host,
        ));
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(mcp)
        .merge(plain)
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(context.clone(), authorize))
        .with_state(context);

    eprintln!(
        "optmem-mcp: serving http://{}/mcp (and /mcp/<store>) (bearer token {})",
        address,
        if auth_required {
            "required"
        } else {
            "not configured"
        }
    );
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        let _ = shutdown_signal().await;
        shutdown.cancel();
    });
    // Graceful shutdown waits for every open request, and a client can leave one unfinished.
    tokio::select! {
        result = server.into_future() => result?,
        () = async {
            stopping.cancelled().await;
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        } => {}
    }
    Ok(())
}

fn http_tokens(cli: &Cli) -> Result<Option<Arc<TokenTable>>, Box<dyn std::error::Error>> {
    match &cli.token_file {
        Some(path) => load_tokens(path).map(Some),
        None if cli.bind.ip().is_loopback() => Ok(None),
        None => Err(format!(
            "refusing to serve on {} without --token-file; only a loopback address may go without one",
            cli.bind
        )
        .into()),
    }
}

fn load_tokens(path: &Path) -> Result<Arc<TokenTable>, Box<dyn std::error::Error>> {
    let unreadable = |error| format!("cannot read token file {}: {error}", path.display());
    let mut file = File::open(path).map_err(unreadable)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = file.metadata().map_err(unreadable)?.permissions().mode();
        if mode & 0o007 != 0 {
            return Err(format!(
                "token file {} is open to other users (mode {:03o}); run chmod o-rwx on it",
                path.display(),
                mode & 0o777
            )
            .into());
        }
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw).map_err(unreadable)?;
    if raw.trim().is_empty() {
        return Err(format!(
            "token file {} is empty; write '<role> <token>' lines, with tokens from openssl rand -hex 32",
            path.display()
        )
        .into());
    }
    let mut entries = Vec::new();
    for (index, line) in raw.lines().enumerate() {
        let line_number = index + 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() != 2 {
            return Err(format!(
                "token file {} line {line_number} must be '<role> <token>'",
                path.display()
            )
            .into());
        }
        let role: Role = parts[0].parse().map_err(|_| {
            format!(
                "token file {} line {line_number} has unknown role '{}'; use agent, summarizer or admin",
                path.display(),
                parts[0]
            )
        })?;
        let token = parts[1];
        if token.len() < 16 {
            return Err(format!(
                "token file {} line {line_number} holds a token shorter than 16 bytes; generate one with openssl rand -hex 32",
                path.display()
            )
            .into());
        }
        if !token
            .bytes()
            .all(|b| b == b'\t' || (b' '..=b'~').contains(&b))
        {
            return Err(format!(
                "token file {} line {line_number} must hold printable ASCII tokens",
                path.display()
            )
            .into());
        }
        if entries
            .iter()
            .any(|entry: &TokenEntry| entry.token.as_bytes() == token.as_bytes())
        {
            return Err(format!(
                "token file {} line {line_number} contains a duplicate token",
                path.display()
            )
            .into());
        }
        entries.push(TokenEntry {
            role,
            token: Arc::from(token),
        });
    }
    if entries.is_empty() {
        return Err(format!(
            "token file {} is empty; write '<role> <token>' lines, with tokens from openssl rand -hex 32",
            path.display()
        )
        .into());
    }
    Ok(Arc::new(TokenTable { entries }))
}

async fn authorize(
    State(context): State<HttpContext>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if path == "/healthz" {
        return next.run(request).await;
    }
    let access = match &context.tokens {
        None if is_plain_path(path) => {
            return json_error(StatusCode::UNAUTHORIZED, "missing or invalid bearer token");
        }
        None => Access::Open,
        Some(tokens) => {
            let presented = request
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "));
            match presented.and_then(|given| tokens.find(given)) {
                Some(role) => Access::Role(role),
                None => {
                    return json_error(StatusCode::UNAUTHORIZED, "missing or invalid bearer token");
                }
            }
        }
    };
    request.extensions_mut().insert(access);
    next.run(request).await
}

async fn require_plain_host(
    State(context): State<HttpContext>,
    request: Request,
    next: Next,
) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let allowed = host.is_some_and(|host| {
        context
            .allowed_hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(host))
    });
    if !allowed {
        return json_error(StatusCode::FORBIDDEN, "unlisted Host header");
    }
    next.run(request).await
}

fn is_plain_path(path: &str) -> bool {
    ["/note", "/edit", "/recall", "/view", "/due", "/summary"]
        .iter()
        .any(|prefix| {
            path == *prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
}

async fn bind_store(_state: State<HttpContext>, mut request: Request, next: Next) -> Response {
    match store_from_path(request.uri().path()) {
        Ok(Some(name)) => {
            request.extensions_mut().insert(StoreBinding { name });
            next.run(request).await
        }
        Ok(None) => next.run(request).await,
        Err(message) => json_error(StatusCode::BAD_REQUEST, message),
    }
}

async fn not_found(request: Request) -> Response {
    match store_from_path(request.uri().path()) {
        Err(message) => json_error(StatusCode::BAD_REQUEST, message),
        _ => json_error(StatusCode::NOT_FOUND, "not found"),
    }
}

fn store_from_path(path: &str) -> Result<Option<String>, String> {
    if path == "/mcp" {
        return Ok(Some(String::new()));
    }
    let rest = [
        "/mcp/",
        "/note/",
        "/edit/",
        "/recall/",
        "/view/",
        "/due/",
        "/summary/",
    ]
    .iter()
    .find_map(|prefix| path.strip_prefix(prefix));
    let Some(rest) = rest else {
        return Ok(None);
    };
    let decoded = percent_decode(rest)?;
    optmem::store::validate(&decoded).map_err(|error| error.to_string())?;
    Ok(Some(decoded))
}

fn percent_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err("invalid percent-encoding".into());
                }
                let high = hex_digit(bytes[index + 1])?;
                let low = hex_digit(bytes[index + 2])?;
                out.push((high << 4) | low);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "percent-decoded value is not UTF-8".into())
}

fn hex_digit(byte: u8) -> Result<u8, String> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err("invalid percent-encoding".into()),
    }
}

fn query_value(query: Option<&str>, key: &str) -> Result<Option<String>, String> {
    let Some(query) = query else {
        return Ok(None);
    };
    let mut found = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(raw_key)? == key {
            found = Some(percent_decode(raw_value)?);
        }
    }
    Ok(found)
}

fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response {
    match serde_json::to_vec(body) {
        Ok(bytes) => (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not serialize response: {error}"),
        ),
    }
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    let body = json!({"error": message.into()}).to_string();
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

async fn note_route(
    State(context): State<HttpContext>,
    Extension(access): Extension<Access>,
    Extension(binding): Extension<StoreBinding>,
    request: Request,
) -> Response {
    if !policy_for(access, context.flags).allow_notes {
        return json_error(StatusCode::FORBIDDEN, "this token role cannot add notes");
    }
    let body = match body::to_bytes(request.into_body(), BODY_LIMIT).await {
        Ok(body) => body,
        Err(error) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("could not read request body: {error}"),
            );
        }
    };
    let payload: NoteRequest = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(error) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("invalid JSON body: {error}"),
            );
        }
    };
    let store = binding.name;
    let result =
        tokio::task::spawn_blocking(move || -> Result<(MemoryJson, Option<u64>), Error> {
            let memory = context.stores.memory(&store)?;
            let note = memory.note(Local::now().date_naive(), &payload.text)?;
            context.stores.refresh(&memory);
            let pending = memory.pending_count(None).ok();
            Ok((note.into(), pending))
        })
        .await;
    match result {
        Ok(Ok((memory, compression_pending))) => json_response(
            StatusCode::CREATED,
            &NoteBody {
                memory,
                compression_pending,
            },
        ),
        Ok(Err(Error::Invalid(message))) => json_error(StatusCode::BAD_REQUEST, message),
        Ok(Err(error)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("memory worker failed: {error}"),
        ),
    }
}

async fn edit_route(
    State(context): State<HttpContext>,
    Extension(access): Extension<Access>,
    Extension(binding): Extension<StoreBinding>,
    request: Request,
) -> Response {
    if context.flags.read_only || !matches!(access, Access::Role(Role::Admin)) {
        return json_error(StatusCode::FORBIDDEN, "this token role cannot edit notes");
    }
    let body = match body::to_bytes(request.into_body(), BODY_LIMIT).await {
        Ok(body) => body,
        Err(error) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("could not read request body: {error}"),
            );
        }
    };
    let payload: EditRequest = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(error) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("invalid JSON body: {error}"),
            );
        }
    };
    let store = binding.name;
    let result = tokio::task::spawn_blocking(move || -> Result<EditBody, Error> {
        let memory = context.stores.memory(&store)?;
        let outcome = memory.edit(payload.id, &payload.text, payload.drop_summaries)?;
        context.stores.refresh(&memory);
        let compression_pending = memory.pending_count(None).ok();
        Ok(EditBody {
            memory: outcome.memory.into(),
            summaries: outcome
                .summaries
                .into_iter()
                .map(|summary| CoveringSummaryJson {
                    block: format!("#{}", summary.block),
                    text: summary.text,
                })
                .collect(),
            dropped: outcome
                .dropped
                .into_iter()
                .map(|block| format!("#{block}"))
                .collect(),
            compression_pending,
        })
    })
    .await;
    match result {
        Ok(Ok(body)) => json_response(StatusCode::OK, &body),
        Ok(Err(error @ Error::MissingNote { .. })) => {
            json_error(StatusCode::NOT_FOUND, error.to_string())
        }
        Ok(Err(Error::Invalid(message))) => json_error(StatusCode::BAD_REQUEST, message),
        Ok(Err(error)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("memory worker failed: {error}"),
        ),
    }
}

async fn recall_route(
    State(context): State<HttpContext>,
    Extension(_access): Extension<Access>,
    Extension(binding): Extension<StoreBinding>,
    request: Request,
) -> Response {
    let pattern = match query_value(request.uri().query(), "q") {
        Ok(Some(value)) if !value.is_empty() => value,
        Ok(_) => return json_error(StatusCode::BAD_REQUEST, "missing or empty q"),
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    let store = binding.name;
    let result = tokio::task::spawn_blocking(move || -> Result<RecallBody, Error> {
        let memory = context.stores.memory(&store)?;
        let recall = memory.recall(&pattern)?;
        Ok(RecallBody {
            truncated: (recall.entries.len() as u64) < recall.total_matches,
            total_matches: recall.total_matches,
            memories: recall.entries.into_iter().map(MemoryJson::from).collect(),
        })
    })
    .await;
    match result {
        Ok(Ok(body)) => json_response(StatusCode::OK, &body),
        Ok(Err(Error::Invalid(message))) => json_error(StatusCode::BAD_REQUEST, message),
        Ok(Err(error)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("memory worker failed: {error}"),
        ),
    }
}

async fn view_route(
    State(context): State<HttpContext>,
    Extension(_access): Extension<Access>,
    Extension(binding): Extension<StoreBinding>,
    request: Request,
) -> Response {
    let lines = match query_value(request.uri().query(), "lines") {
        Ok(Some(value)) => match value.parse::<usize>() {
            Ok(lines) => Some(lines),
            Err(_) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "lines must be a non-negative whole number",
                );
            }
        },
        Ok(None) => None,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    let store = binding.name;
    let result = tokio::task::spawn_blocking(move || -> Result<String, Error> {
        let memory = context.stores.memory(&store)?;
        memory.view(lines)
    })
    .await;
    let body = match result {
        Ok(Ok(body)) => body,
        Ok(Err(Error::Invalid(message))) => return json_error(StatusCode::BAD_REQUEST, message),
        Ok(Err(error)) => {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
        }
        Err(error) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("memory worker failed: {error}"),
            );
        }
    };
    let etag = format!("\"{:016x}\"", fnv1a(body.as_bytes()));
    if let Some(candidate) = request
        .headers()
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        && etag_matches(candidate, &etag)
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        if let Ok(tag) = HeaderValue::from_str(&etag) {
            response.headers_mut().insert(header::ETAG, tag);
        }
        return response;
    }
    let mut response = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        body,
    )
        .into_response();
    if let Ok(tag) = HeaderValue::from_str(&etag) {
        response.headers_mut().insert(header::ETAG, tag);
    }
    response
}

async fn due_route(
    State(context): State<HttpContext>,
    Extension(access): Extension<Access>,
    Extension(binding): Extension<StoreBinding>,
) -> Response {
    if !policy_for(access, context.flags).allow_submit {
        return json_error(
            StatusCode::FORBIDDEN,
            "this token role cannot read summary jobs",
        );
    }
    let store = binding.name;
    let result = tokio::task::spawn_blocking(move || -> Result<DueBody, Error> {
        let memory = context.stores.memory(&store)?;
        let jobs = memory.due_jobs()?;
        Ok(DueBody {
            jobs: jobs
                .into_iter()
                .map(|job| DueJobJson {
                    block: format!("#{}", job.block),
                    size: job.block.size(),
                    sources: job.sources.into_iter().map(MemoryNode::from).collect(),
                    max_bytes: job.max_bytes,
                    version: job.version,
                })
                .collect(),
        })
    })
    .await;
    match result {
        Ok(Ok(body)) => json_response(StatusCode::OK, &body),
        Ok(Err(Error::Invalid(message))) => json_error(StatusCode::BAD_REQUEST, message),
        Ok(Err(error)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("memory worker failed: {error}"),
        ),
    }
}

async fn summary_route(
    State(context): State<HttpContext>,
    Extension(access): Extension<Access>,
    Extension(binding): Extension<StoreBinding>,
    request: Request,
) -> Response {
    if !policy_for(access, context.flags).allow_submit {
        return json_error(
            StatusCode::FORBIDDEN,
            "this token role cannot submit summaries",
        );
    }
    let body = match body::to_bytes(request.into_body(), BODY_LIMIT).await {
        Ok(body) => body,
        Err(error) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("could not read request body: {error}"),
            );
        }
    };
    let payload: SummaryRequest = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(error) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("invalid JSON body: {error}"),
            );
        }
    };
    let block = match parse_http_block(&payload.block) {
        Ok(block) => block,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    let label = format!("#{block}");
    let store = binding.name;
    let version = payload.version;
    let text = payload.text;
    let result = tokio::task::spawn_blocking(move || -> Result<SummaryStatus, Error> {
        let memory = context.stores.memory(&store)?;
        let status = memory.submit_summary(block, &version, &text)?;
        if status == SummaryStatus::Saved {
            context.stores.refresh(&memory);
        }
        Ok(status)
    })
    .await;
    match result {
        Ok(Ok(SummaryStatus::Saved)) => json_response(
            StatusCode::OK,
            &SummaryBody {
                block: label,
                status: "saved",
            },
        ),
        Ok(Ok(SummaryStatus::AlreadySettled)) => json_response(
            StatusCode::OK,
            &SummaryBody {
                block: label,
                status: "already_settled",
            },
        ),
        Ok(Ok(SummaryStatus::NothingPending)) => {
            json_error(StatusCode::BAD_REQUEST, "nothing is waiting for a summary")
        }
        Ok(Err(error @ Error::StaleVersion { .. })) => {
            json_error(StatusCode::CONFLICT, error.to_string())
        }
        Ok(Err(Error::Invalid(message))) => json_error(StatusCode::BAD_REQUEST, message),
        Ok(Err(error @ Error::WrongBlock { .. })) => {
            json_error(StatusCode::BAD_REQUEST, error.to_string())
        }
        Ok(Err(error)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
        Err(error) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("memory worker failed: {error}"),
        ),
    }
}

fn parse_http_block(value: &str) -> Result<Block, String> {
    let value = value.strip_prefix('#').unwrap_or(value);
    value.parse::<Block>().map_err(|error| error.to_string())
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn etag_matches(header: &str, etag: &str) -> bool {
    header.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*"
            || candidate == etag
            || candidate
                .strip_prefix("W/")
                .is_some_and(|weak| weak == etag)
    })
}

struct HttpMcpServer {
    context: HttpContext,
}

impl HttpMcpServer {
    fn new(context: HttpContext) -> Self {
        Self { context }
    }

    fn policy(
        &self,
        context: &RequestContext<RoleServer>,
    ) -> Result<(StoreBinding, ToolPolicy), ErrorData> {
        let parts = context
            .extensions
            .get::<axum::http::request::Parts>()
            .ok_or_else(|| ErrorData::internal_error("missing HTTP request context", None))?;
        let binding = parts
            .extensions
            .get::<StoreBinding>()
            .cloned()
            .ok_or_else(|| ErrorData::internal_error("missing store binding", None))?;
        let access = parts
            .extensions
            .get::<Access>()
            .copied()
            .ok_or_else(|| ErrorData::internal_error("missing access role", None))?;
        Ok((binding, policy_for(access, self.context.flags)))
    }
}

impl ServerHandler for HttpMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("optmem-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        if request.as_ref().is_some_and(|r| r.cursor.is_some()) {
            return Err(ErrorData::invalid_params(
                "The complete tool catalog fits in one page; no cursor is valid.",
                None,
            ));
        }
        let (_, policy) = self.policy(&context)?;
        Ok(ListToolsResult::with_all_items(tool_definitions(
            policy, true,
        )))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        let all = ToolPolicy {
            allow_notes: true,
            allow_submit: true,
            allow_forget: true,
        };
        tool_definitions(all, true)
            .into_iter()
            .find(|tool| tool.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if context.ct.is_cancelled() {
            return Err(ErrorData::invalid_request(
                "Tool call cancelled before execution.",
                None,
            ));
        }
        let (binding, policy) = self.policy(&context)?;
        let http = self.context.clone();
        let cancellation = context.ct.clone();
        // Storage holds OS or mutex locks. Never hold those on the async event loop.
        tokio::task::spawn_blocking(move || {
            if cancellation.is_cancelled() {
                return Err(ErrorData::invalid_request(
                    "Tool call cancelled before execution.",
                    None,
                ));
            }
            let memory = http.stores.memory(&binding.name).map_err(|error| {
                ErrorData::internal_error(format!("Cannot open memory store: {error}"), None)
            })?;
            let tools = MemoryTools::new(memory)
                .with_policy(policy)
                .with_caller_managed_lifecycle()
                .with_instruction_path(http.stores.instruction_path.clone());
            tools.call_tool(request, Local::now().date_naive())
        })
        .await
        .map_err(|error| ErrorData::internal_error(format!("Memory worker failed: {error}"), None))?
        .map(Into::into)
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_connection_cache_evicts_beyond_its_cap() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("memory");
        SqliteStorage::initialize(&path).unwrap();
        let settings = AppSettings::load(Some(temp.path().join("config.toml"))).unwrap();
        let stores = StoreSet {
            path,
            settings,
            instruction_path: None,
            memories: Mutex::new(VecDeque::new()),
        };
        for index in 0..MAX_STORE_CONNECTIONS * 3 {
            let name = format!("store-{index}");
            let memory = stores.memory(&name).unwrap();
            assert_eq!(memory.storage().store(), name);
            assert!(
                stores.memories.lock().unwrap().len() <= MAX_STORE_CONNECTIONS,
                "{index}"
            );
        }
        let cached: Vec<String> = stores
            .memories
            .lock()
            .unwrap()
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(cached.len(), MAX_STORE_CONNECTIONS);
        let first = cached.first().unwrap().clone();
        stores.memory(&first).unwrap();
        let cached_after: Vec<String> = stores
            .memories
            .lock()
            .unwrap()
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        assert_eq!(cached_after.len(), MAX_STORE_CONNECTIONS);
        assert_eq!(cached_after.last(), Some(&first));
    }
}
