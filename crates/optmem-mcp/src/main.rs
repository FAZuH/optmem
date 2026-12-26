use std::{
    fs::File,
    future::IntoFuture,
    io::Read,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use axum::{
    Router,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use clap::{Parser, ValueEnum};
use optmem::{Error, OptMem, settings::AppSettings, storage::SqliteStorage};
use optmem_agent::{MemoryTools, ToolPolicy};
use optmem_mcp::OptMemServer;
use rmcp::{
    ServiceExt,
    transport::{
        stdio,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};
use tokio::net::TcpListener;

/// How long HTTP shutdown waits for open requests before dropping them.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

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
    /// Bearer token file for --transport http; at least 16 bytes, closed to other users.
    /// Required unless --bind is a loopback address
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
        Transport::Stdio => serve_stdio(open_memory(&cli)?).await,
        Transport::Http => {
            // Refuse an unsafe setup before --init touches the store or config.
            let token = http_token(&cli)?;
            let tools = open_memory(&cli)?;
            serve_http(cli, tools, token).await
        }
    }
}

fn open_memory(cli: &Cli) -> Result<MemoryTools<SqliteStorage>, Box<dyn std::error::Error>> {
    let settings = AppSettings::load(cli.config_file.clone())?;
    let path = settings.storage_dir(cli.memory_dir.as_deref())?;
    let storage = if cli.init {
        SqliteStorage::initialize(&path)?
    } else {
        SqliteStorage::open(&path).map_err(|error| match error {
            Error::MissingStore(_) => Error::Invalid(format!(
                "No memory at {}. Initialize it with memo init, or start this server with --init.",
                path.display()
            )),
            other => other,
        })?
    };
    let config = settings.memory_config(&path)?;
    if cli.init {
        settings.initialize(&path, &config)?;
    }
    let memory = Arc::new(OptMem::with_config(storage, config)?);
    let instruction_path = settings.instruction_path(cli.instruction_path.as_deref())?;
    let policy = if cli.read_only {
        ToolPolicy::read_only()
    } else {
        ToolPolicy {
            allow_notes: true,
            allow_forget: cli.allow_forget,
        }
    };
    Ok(MemoryTools::new(memory)
        .with_policy(policy)
        .with_caller_managed_lifecycle()
        .with_instruction_path(instruction_path))
}

async fn serve_stdio(tools: MemoryTools<SqliteStorage>) -> Result<(), Box<dyn std::error::Error>> {
    let service = OptMemServer::new(tools).serve(stdio()).await?;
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
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

async fn serve_http(
    cli: Cli,
    tools: MemoryTools<SqliteStorage>,
    token: Option<Arc<str>>,
) -> Result<(), Box<dyn std::error::Error>> {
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
    let config = StreamableHttpServerConfig::default().with_allowed_hosts(hosts);
    // Open client streams never finish by themselves, so shutdown has to end them.
    let shutdown = config.cancellation_token.clone();
    let stopping = shutdown.clone();
    let service = StreamableHttpService::new(
        move || Ok(OptMemServer::new(tools.clone())),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let auth_required = token.is_some();
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route_service("/mcp", service)
        .layer(middleware::from_fn_with_state(token, require_bearer));

    eprintln!(
        "optmem-mcp: serving http://{}/mcp (bearer token {})",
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

fn http_token(cli: &Cli) -> Result<Option<Arc<str>>, Box<dyn std::error::Error>> {
    match &cli.token_file {
        Some(path) => load_token(path).map(Some),
        None if cli.bind.ip().is_loopback() => Ok(None),
        None => Err(format!(
            "refusing to serve on {} without --token-file; only a loopback address may go without one",
            cli.bind
        )
        .into()),
    }
}

fn load_token(path: &Path) -> Result<Arc<str>, Box<dyn std::error::Error>> {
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
    let token = raw.trim();
    if token.len() < 16 {
        let problem = if token.is_empty() {
            "is empty"
        } else {
            "holds a token shorter than 16 bytes"
        };
        return Err(format!(
            "token file {} {problem}; generate one with openssl rand -hex 32",
            path.display()
        )
        .into());
    }
    // Anything else cannot arrive in an HTTP header, so no request would ever match.
    if !token
        .bytes()
        .all(|b| b == b'\t' || (b' '..=b'~').contains(&b))
    {
        return Err(format!(
            "token file {} must hold one line of printable ASCII",
            path.display()
        )
        .into());
    }
    Ok(Arc::from(token))
}

async fn require_bearer(
    State(token): State<Option<Arc<str>>>,
    request: Request,
    next: Next,
) -> Response {
    if request.uri().path() == "/healthz" {
        return next.run(request).await;
    }
    if let Some(expected) = &token {
        let presented = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        if !presented.is_some_and(|given| constant_time_eq(given.as_bytes(), expected.as_bytes())) {
            return (StatusCode::UNAUTHORIZED, "missing or invalid bearer token").into_response();
        }
    }
    next.run(request).await
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
