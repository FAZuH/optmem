# OptMem Rust

A Rust library and `memo` CLI port of [OptMem](https://github.com/VictorTaelin/OptMem).
Raw memories are permanent and append-only. An agent supplies one-line summaries
for an aligned binary tree; recent memories stay detailed and older ones collapse
to fit a reading budget. Nothing calls an LLM or runs in the background.

## How It Works

OptMem separates **what the agent remembers** from **how much it reads at once**.
The full history keeps growing, while the context loaded into a session stays
bounded. Summarization reduces the reading cost, not the stored history.

![OptMem's memory tree growing and compressing over time](https://raw.githubusercontent.com/VictorTaelin/OptMem/main/anim/optmem.gif)

Memory design and animation credit: [Victor Taelin's original OptMem](https://github.com/VictorTaelin/OptMem).

1. **Record lasting facts.** The agent saves short notes about decisions,
   discoveries, and other information worth keeping. Each note gets a stable ID
   in an append-only log; later summaries never replace the original text.
2. **Build a hierarchy of summaries.** Adjacent notes form groups of two, four,
   eight, and so on. For example, `0-1` covers two notes, while `0-3` covers four.
   Small groups are summarized from raw notes; larger groups use their two child
   summaries. This forms a binary tree over the history.
3. **Load a bounded view.** At session startup, `wake` selects a mix of raw notes
   and summaries covering the whole history without overlapping. Recent memories
   get more detail; older ranges get broader summaries. The reading budget changes
   this view without deleting notes or rebuilding existing summaries.
4. **Recover detail when needed.** `recall` searches the original notes with a
   regular expression. `zoom` opens a summary into its two halves; repeated zooms
   lead back to the raw notes. A summary is an index into history, not its only
   surviving copy.

The agent supplies the meaning: OptMem identifies pending summary work and stores
the result, but does not generate summaries itself. With the CLI and MCP server,
the calling agent uses its current context to write them through `nap`. Automatic
harness maintenance is planned, not implemented. `forget` is an optional repair
operation for bad summaries; it leaves the original notes intact so the affected
summaries can be rebuilt.

The Rust library keeps this algorithm independent of storage. The CLI and MCP
server keep memories in SQLite, and harnesses can provide another backend through
the storage traits.

## CLI

### Installation

With a current stable Rust toolchain installed, run from this repository's root:

```sh
cargo install --path . --locked
```

This installs the `memo` binary into Cargo's binary directory, normally
`~/.cargo/bin`. Make sure that directory is on your PATH. No Python runtime or
model API key is required. To update, pull the latest source and run the same
installation command again.

### Usage

Initialize your memory, then start recording and reading notes:

```sh
memo init
memo note "The project uses Rust and storage must be replaceable"
memo wake
```

`init` creates the identity and user config, then prints a static integration block
to put in your agent's instructions. It is idempotent. Memory operations refuse to
create a missing identity; `config` can inspect/edit settings before initialization.
Instructions use plain `memo`, assuming the Rust binary is on PATH. They contain
no executable, storage-directory, or byte-limit placeholders. If a command used an
explicit `--config` or directory override, its follow-up retains those flags so it
cannot accidentally switch identity.

| Command | Purpose |
| --- | --- |
| `memo init` | Explicitly create/open the store and print agent instructions |
| `memo wake [part [T]]` | Read the bounded context, using snapshot `T` for subsequent pages |
| `memo note "..."` | Append one line, at most 280 UTF-8 bytes by default |
| `memo nap` | Show the next pending compression |
| `memo nap 0-1 "summary"` | Submit it; summaries must be built in the offered order |
| `memo recall 'regex'` | Search all raw lines, keeping newest matches within the output budget |
| `memo zoom 16-31` | Open a tree node into its two halves |
| `memo forget 16-31` | Drop a summary, later summaries at that level, and dependent ancestors |
| `memo config [NAME=VALUE ...]` | Show/edit user settings, including `storage_dir`; `NAME=` resets |
| `memo import FILE` | Append dated `YYYY-MM-DD <text>` lines, validated before writing |
| `memo migrate` | Convert an old `LOG.txt` memory to `optmem.db`; see [Migrating](#migrating) |

`--store NAME` (or `OPTMEM_STORE`) selects a named store inside the memory
database. A name is one or more `[A-Za-z0-9._-]` segments joined by `/`, with no
empty, `.` or `..` segment. Omitting it selects the default store. The choice is
explicit only; nothing inspects the working directory or git. A missing store
reads as empty, and its first note creates it. The default store keeps the rows
that existed before named stores.

Sizes: `WAKE_LINES=96`, `ENTRY_CHARS=280`, `PART_CHARS=20000`, `PART_LINES=500`.
Changing the reading budget does not recompute stored summaries. All sizes must
be positive; `ENTRY_CHARS` cannot exceed 280. A cover needs at least the number
of set bits in its snapshot count; an impossibly small `WAKE_LINES` is reported
rather than silently exceeding the budget. Paging preserves whole lines, so a
single line may exceed an artificially tiny `PART_CHARS` setting.

`recall` uses Rust's `regex` syntax, not Python's: lookaround and backreferences
are not supported. IDs and dates are searched along with the text. `note` dates
use the local system date; the library accepts dates explicitly. Import dates
must be real calendar dates in nondecreasing order, including against the last
stored memory.

## Configuration

Both `memo` and `optmem-mcp` read the same TOML user config:
`$XDG_CONFIG_HOME/optmem/config.toml`, defaulting to `~/.config/optmem/config.toml`.
New memory data defaults to `$XDG_DATA_HOME/optmem/memory`, or
`~/.local/share/optmem/memory`. Relative XDG environment paths are ignored. Config
and data are separate: sizes are set in the user config.

An example config:

```toml
storage_dir = "~/.local/share/optmem/memory"
instruction_path = "./MEMORY.md"
entry_chars = 280
wake_lines = 96
part_chars = 20000
part_lines = 500
```

`memo init` (or MCP `--init`) persists the chosen storage directory and sizes.
Inspect or edit them without editing memory data:

```sh
memo config
memo config storage_dir=~/my-memory entry_chars=200
memo config wake_lines=300
memo config instruction_path=MEMORY.md
memo config entry_chars=
```

An empty size value restores the tool default. Lower-case TOML names are used in
the config file; legacy upper-case command assignments such as `ENTRY_CHARS=200`
are also accepted. Edits are validated as a batch, locked across processes, and
written atomically. Reading or editing config does not create a memory identity.
After selecting a missing directory, initialize it explicitly.

`--config PATH` overrides `OPTMEM_CONFIG` and XDG discovery. For storage selection,
`--memory-dir PATH` overrides `MEMORY_DIR`, which overrides `storage_dir` in the
config. `--store NAME` overrides `OPTMEM_STORE`; both binaries accept it for local
stdio use. `--instruction-path PATH` overrides `OPTMEM_INSTRUCTION_PATH`, which
overrides `instruction_path` in the config. When no instruction path is set, no
snapshot is written. A directory selected on `init` becomes the stored default;
on other commands it is a temporary override. `~` expands to HOME; relative paths
manually written in TOML resolve relative to the config's directory, not the
working directory. An explicit path or CLI assignment resolves relative to the
working directory and is normalized. CLI assignments resolve to absolute paths
when written.
The CLI reloads settings each command; restart a long-running MCP server after
editing its settings.

With no user config and no explicit XDG data-home override, a memory in
`~/.optmem/memory` (`optmem.db`, or a `LOG.txt` still to migrate) is recognized
and retained as the identity. Sizes stored with it, including those `migrate`
carried over, are copied into the user config on initialization. Once the user
config exists it is authoritative; an omitted/reset setting uses today's tool
default, not a stored one. If both that directory and the XDG default hold a
memory without an explicit selection, the tool refuses to choose. No automatic
move or deletion is performed.

## Migrating

Earlier versions kept a memory in `LOG.txt`, `TREE/` and `config`. Such a
directory is refused until it is converted:

1. Stop every older `memo` and `optmem-mcp` that uses the memory, and install the
   new ones.
2. Run `memo migrate`, with the same `--config`, `--memory-dir` or `MEMORY_DIR`
   you normally use.
3. Run `memo wake` and check the result.

`migrate` writes `optmem.db` beside the old files and leaves them unchanged. It
keeps note ids, dates, text, summaries and the sizes in `config`. It migrates
everything or nothing, and refuses when `optmem.db` already holds data.

- A corrupt note or an unreadable `config` line stops it. The message names the
  record or line; repair that and run it again.
- An incomplete last record, left by an interrupted write, is left out and
  reported, as the old version would have cut it off.
- A corrupt summary is carried over still marked corrupt and reported. Rebuild it
  with `memo forget` and `memo nap`.

If an old binary writes to `LOG.txt` afterwards, those notes are not in
`optmem.db`, and each command that opens the memory warns on stderr. Add them
again with `memo note`, then move `LOG.txt` away.

### Generated instruction snapshot

When `instruction_path` is set, every memory update rewrites a Markdown file at
that path. Updates are `init`, `note`, a submitted `nap`, `import`, and `forget`.
The file holds the bounded `wake` view followed by short usage instructions, and
it contains no compression prompts. List that file as an agent instruction file
so the agent reads it at startup and after compaction. For example, add
`"instructions": ["MEMORY.md"]` to the agent's config. A snapshot starts with a
generated header, then one `wake` line per selected memory or summary, then the
three usage sections. A summary that is missing, blank or corrupt expands into the
notes underneath instead of showing a prompt. The file is generated output, not a
second store: edit memories only through `memo`.

## Library

```rust
use chrono::NaiveDate;
use optmem::{OptMem, Wake, storage::MemoryStorage};

fn main() -> optmem::Result<()> {
    let memory = OptMem::new(MemoryStorage::new());
    let date = NaiveDate::from_ymd_opt(2026, 10, 7).unwrap();
    memory.note(date, "Storage does not need to be files")?;
    memory.note(date, "Summaries are supplied by the caller")?;

    if let Some(request) = memory.next_compression(None)? {
        // Use request.sources to produce a faithful summary.
        memory.submit_summary(
            request.block,
            &request.version,
            "Caller-supplied summaries; replaceable storage",
        )?;
    }
    if let Wake::Ready(page) = memory.wake(1, None)? {
        for entry in page.entries { println!("{entry}"); }
    }
    Ok(())
}
```

`OptMem<S: Storage>` has no path assumptions or filesystem calls. Results are
structured: raw memories, summary nodes, compression requests, wake pages,
recall results, and typed errors. `Block::new(lo, hi)` uses half-open bounds;
parsing/displaying CLI IDs uses inclusive bounds (`16-31` means `[16,32)`).
Use `OptMem::with_config(storage, config)` to supply validated settings explicitly,
without reading or writing backend configuration. This also works with in-memory
and database backends and never consults HOME. `OptMem::new(storage)` retains
backend-local config behavior for compatibility; `configure` applies only in that
mode. User config helpers are separate in `optmem::settings::AppSettings`.
`AppSettings::config()` supplies user sizes without looking at a storage directory,
so in-memory and remote integrations can use the same settings as `memo`.

## Storage

- `SqliteStorage::initialize(path)` explicitly creates an identity.
- `SqliteStorage::open(path)` opens an existing identity.
- `SqliteStorage::open_store(path, name)` and `initialize_store` bind to a named
  store inside the database; `optmem::store::validate` checks a store name.
- `SqliteStorage::migrate(path)` converts an old-format one.
- `MemoryStorage::new()` is thread-safe, isolated and entirely in-memory.
- Implement `Storage` and `StorageTransaction` for a database, remote service,
  or another backend. Both traits are object-safe; `Box<dyn Storage>` and
  `Arc<dyn Storage>` work with the engine.

The backend supplies an exclusive transaction for a consistent view of entries,
summary levels and configuration. Each raw ID is its immutable position; each
summary level is a dense prefix of blocks in order. The interface exposes range
reads, append-only writes, summary suffix truncation, and configuration.
`commit` persists all of a transaction's writes, durably by the time it returns;
dropping it without `commit` persists none. Backend implementers must preserve
these contracts and serialize all handles to the same identity, including
separate processes when applicable. See the trait documentation in
`src/storage/mod.rs` for the complete contract.

`SqliteStorage` keeps a memory in `optmem.db` in the store directory, using
SQLite (bundled, so none needs to be installed) in WAL mode. Named stores share
that one database file; every note, summary and stored config row is keyed by its
store and every read and write filters on one store. Each store handle opens its
own connection, and transactions still serialize writes on the database's write
lock: processes take turns, waiting up to a minute for a busy database. The
schema has a version; a database from a newer version is refused. Forgetting
summaries never changes notes. `OptMem::view(lines)` renders the bounded memory
view without compression prompts or clock text, expanding any missing, blank or
corrupt summary into the notes beneath it.

The store directory must be on a local filesystem: **network filesystems are not
supported**, because WAL needs shared memory. To share a memory between machines,
run the [HTTP server](#remote-over-http) on one of them. While the database is in
use, recent writes are in `optmem.db-wal`, so do not copy `optmem.db` alone: back
it up with `sqlite3 optmem.db ".backup backup.db"`, or stop every user first.
Also stop them before replacing or restoring the file.

## Agent Tools

The workspace's `optmem-agent` crate exposes `rmcp::model::Tool`,
`CallToolRequestParams`, `CallToolResult`, and `ErrorData` directly. It re-exports
`rmcp` so adapters can use the same SDK version. There is no separate custom
tool-definition format, registry framework, MCP transport, or provider client.
The core `optmem` crate and `memo` CLI do not depend on rmcp.

```rust
use std::sync::Arc;
use chrono::NaiveDate;
use optmem::{OptMem, storage::MemoryStorage};
use optmem_agent::{MemoryTools, CallToolRequestParams};

let memory = Arc::new(OptMem::new(MemoryStorage::new()));
let tools = MemoryTools::new(memory.clone());
let definitions = tools.tool_definitions(); // Vec<rmcp::model::Tool>
let arguments = serde_json::json!({"text": "Keep tool bindings separate from storage"});
let request = CallToolRequestParams::new("memory_note")
    .with_arguments(arguments.as_object().unwrap().clone());
let result = tools.call_tool(
    request,
    NaiveDate::from_ymd_opt(2026, 10, 7).unwrap(),
)?; // rmcp::model::CallToolResult
```

The default tools are `memory_note`, `memory_recall`, and `memory_zoom`.
`ToolPolicy::read_only()` disables notes; setting `allow_forget` explicitly
registers `memory_forget`. Policy is enforced at dispatch even if a caller names
a hidden tool. Each binding targets one identity; model arguments cannot select
paths, storage backends, other users, or note dates. Schemas are generated from
Serde/Schemars argument and response types; arguments reject unknown fields.
MCP annotations describe effects but are not used as authorization.

Successful responses include typed data under `{"status":"ok","result":...}`.
Execution failures use `{"status":"error","error":...}` and `is_error=true`.
Both satisfy the tool's output schema. Malformed arguments and unknown tools
return protocol errors instead. rmcp provides structured content plus a JSON text
fallback; adapters should choose one representation, not insert both into context.

The tool handler is synchronous and may block on storage. Async harnesses and an
MCP server must offload it to their blocking executor. A successful note includes
a pending-compression count; failure to check that count returns a warning in the
successful receipt, rather than implying the note should be appended again.

**Automatic harness lifecycle integration is not implemented yet.** A harness
adapter will record tool results, capture the main agent's complete current
context, and run compression maintenance before the next main-agent continuation.
The shared engine is available via `MemoryTools::memory()` for those hooks.
By default, context preparation handles `wake` and maintenance handles `nap`.
`with_caller_managed_lifecycle()` adds `memory_wake` and `memory_nap` for callers
that manage that loop themselves, including the MCP server below.

## MCP Server

`optmem-mcp` is a standalone server over stdio or Streamable HTTP, plus a reusable
`OptMemServer<S>` for embedding with any storage backend. It uses rmcp for
initialization, discovery, tool calls, protocol negotiation, and transport.
Storage calls run on blocking workers, not the async event loop. Stdout contains
only protocol messages; startup errors go to stderr. No model API key or Python
runtime is needed. Over stdio, the default, the MCP client starts and owns the
process and no port is opened.

Install from the repository:

```sh
cargo install --path crates/optmem-mcp
```

Launch it through your MCP client with command `optmem-mcp`. It reads storage_dir
and size limits from the shared XDG user config. `--config`/`OPTMEM_CONFIG` selects
another config; `MEMORY_DIR` or `--memory-dir PATH` temporarily selects another store
directory; `--store NAME` or `OPTMEM_STORE` selects a named store inside it for the
stdio server; `OPTMEM_INSTRUCTION_PATH` or `--instruction-path PATH` selects the
snapshot file.
A missing identity is an error, not an empty memory. Initialize it using `memo init`,
or explicitly give the server `--init` (safe to repeat, preserves existing
data). Use an absolute executable path when the client does not inherit your PATH.

A typical stdio client configuration (the surrounding format is client-specific):

```json
{
  "mcpServers": {
    "optmem": {
      "command": "optmem-mcp",
      "args": ["--init"]
    }
  }
}
```

For local development, build with `cargo build -p optmem-mcp` and point the client
at `target/debug/optmem-mcp`. Running `cargo run -p optmem-mcp -- --init` also starts
the stdio server, but it waits for MCP input rather than opening a web UI.

The default catalog has five tools: `memory_note`, `memory_recall`, `memory_zoom`,
`memory_wake`, and `memory_nap`. `--allow-forget` adds `memory_forget` for stdio
and tokenless HTTP bindings. `--read-only` hides notes/forget and rejects note
appends and summary submissions, including direct calls to hidden tools; wake,
recall, zoom, and nap queries remain available. `--read-only` and
`--allow-forget` cannot be combined. Initialization advertises instructions for
the complete memory lifecycle.

**Compression uses the connected agent's full context, not a separate source-only
model.** MCP does not automatically provide the server with the caller's complete
conversation. This server therefore uses caller-managed compression instead of
claiming to inherit unavailable context or relying on client sampling support:

1. Call `memory_wake` with `{}` at startup or after compaction. For subsequent
   pages, supply its `snapshot` and the next `part`; finish only when `awake=true`.
   Wake is always `ready`; a summary that is missing, blank or corrupt expands
   into the notes underneath, and `next_compression` offers a due job.
2. After a note reports pending work, call `memory_nap` with `{}`. Submit with
   `{"block":"0-1","version":"<from the request>","text":"faithful summary"}` and
   follow `next_compression` until it is null. Preserve lasting facts and
   corrections; invent nothing.

Block, text and version are required together. Requests are built in order and
validated against the configured byte limit; a settled summary is never
overwritten. A summary's version hashes its block key and source texts; a stale
or wrong version is refused and names the next request. If a summary was
accepted but fetching the next request fails, its receipt retains
the submission status and includes `maintenance_warning`; do not mistake that for
a failed save. Read-only connections needing compression must ask an authorized
operator. In-process harness adapters can later automate this loop after their
tool-turn hooks capture the main agent's full context. No background compression
or server-side summarizer is enabled by this server.

### Remote over HTTP

`--transport http` serves the same tools over MCP Streamable HTTP at `/mcp` for
the default store and at `/mcp/<name>` for a named store, so a client on another
machine starts no process. The store is fixed by the URL for the whole binding;
it is never a tool argument, so the model cannot choose another store. A missing
named store reads empty and its first note creates it. Other paths answer `404`;
an invalid store name in a path answers `400` before touching storage. `--store`
is not used with HTTP; select the store in the URL instead.

The server speaks plain HTTP. TLS belongs to a reverse proxy in front of it;
without one, use it only over loopback or an already encrypted network such as a
VPN or Tailscale, because the token and memories are otherwise sent in clear text.

```sh
mkdir -p ~/.config/optmem
(umask 077; printf 'agent %s\n' "$(openssl rand -hex 32)" > ~/.config/optmem/mcp-token)
optmem-mcp --transport http --bind "$(tailscale ip -4):8787" \
  --allowed-host memory-host:8787 \
  --token-file ~/.config/optmem/mcp-token
```

- `--bind` is the listen address, `127.0.0.1:8787` by default. A Tailscale
  address keeps the port off LAN and public interfaces.
- `--allowed-host` adds an accepted `Host` header, such as the name clients or a
  reverse proxy use. The bind address, `localhost` and `127.0.0.1`, each with the
  bound port, are accepted already.
- `--token-file` (or `OPTMEM_MCP_TOKEN_FILE`) holds one or more lines of
  `<role> <token>`, separated by whitespace. Roles are `agent`, `summarizer` and
  `admin`; repeat a role on several lines for several tokens. Every token must be
  at least 16 bytes of printable ASCII. The file needs `Authorization: Bearer
  <token>` on every request except those to `/healthz`. A token works on every
  store; roles are not limited per store.

Role capabilities:

| Role | Capabilities | MCP tools |
| --- | --- | --- |
| `agent` | read + note | `memory_note`; read tools |
| `summarizer` | read + submit | read tools; `memory_nap` submission |
| `admin` | read + note + submit + forget | all tools, including `memory_forget` |

Read tools are `memory_recall`, `memory_zoom`, and `memory_wake`, plus the
read-only `memory_nap` query. A role's policy also governs tool discovery, and a
direct call to a hidden or forbidden tool is refused. `--read-only` still
restricts every token.

Plain HTTP routes use the same bearer tokens and store names:

- `POST /note/<name>` (agent or admin) takes `{"text": "..."}`, rejects unknown
  fields, and applies the note tool's validation: trimmed non-empty, one line,
  at most `entry_chars` bytes. Success is `201` with
  `{"memory":{"id":12,"date":"YYYY-MM-DD","text":"..."},"compression_pending":<n or null>}`.
- `GET /recall/<name>?q=<regex>` (any role) searches raw lines with a
  case-insensitive Rust regex. Query values are percent-decoded, but `+` stays
  literal rather than becoming a space, so `?q=a+` is a regex quantifier; use
  `%2B` for a literal plus. Missing or empty `q` is `400`; an invalid regex is
  `400` with the parse error. Success is
  `{"memories":[{"id":12,"date":"YYYY-MM-DD","text":"..."}],"total_matches":<n>,"truncated":<bool>}`,
  using the recall tool's truncation rule.
- `GET /view/<name>?lines=<n>` (any role) returns `text/plain; charset=utf-8` with
  at most `n` lines of the memory view (default `wake_lines`), never compression
  prompts or clock text. Missing, blank or corrupt summaries expand into the
  notes underneath. Small values are cut at a line boundary instead of failing;
  `lines=0` is empty. A missing store answers `200` with an empty body/list. The
  body is byte-identical until a note or summary changes; `ETag` hashes the body
  and a matching `If-None-Match` returns `304`.
- `GET /due/<name>` (summarizer or admin) returns `{"jobs":[{"block":"#4-7","size":4,"sources":[...],"max_bytes":280,"version":"<hash>"}]}` for blocks whose summary is missing, blank or corrupt and whose sources exist, in build order. Sources use the wake/compression node shapes.
- `POST /summary/<name>` (summarizer or admin) takes
  `{"block":"#4-7","version":"<hash>","text":"..."}`. Success is `200` with
  `{"block":"#4-7","status":"saved"}`; a block that already has a settled summary
  returns `200` with `status:"already_settled"` whatever the version; a stale or
  wrong version returns `409`; bad text or a malformed, unknown or not-due block
  returns `400`.

Plain-route errors are JSON `{"error": "<message>"}` with `400` bad input or store
name, `401` missing or bad bearer token, `403` insufficient role or unlisted
`Host`, and `409` stale summary version. Plain routes always require a valid
bearer token, even on loopback without a `--token-file`; without one they answer
`401`. They also accept only the same `Host` values as `/mcp` (`403` otherwise).

The server refuses to start, before `--init` touches the store or config, when:

- `--bind` is not a loopback address (`127.0.0.0/8` or `::1`) and there is no
  `--token-file`. This includes `0.0.0.0`, `::`, LAN and Tailscale addresses.
- The token file cannot be read.
- The token file has no `<role> <token>` lines, or is empty or only whitespace.
- A line does not parse as exactly `<role> <token>`, for example an old
  single-token file.
- A role is not `agent`, `summarizer` or `admin`.
- Any token is shorter than 16 bytes or contains non-printable or non-ASCII bytes.
- A token appears more than once in the file.
- On Unix, the token file refuses others access: any permission for other users
  (`mode & 0o007 != 0`, for example `0644`) stops startup. Group access is
  allowed (`0640`). Permissions are not checked on other systems.

`/healthz` needs no token and no particular `Host`: `GET` and `HEAD` answer `200`,
other methods `405`. Outside `/healthz`, a request without the right token gets
`401`, and an MCP or plain-route request with an unlisted `Host` gets `403`. On a
loopback address without `--token-file`, `/mcp` is open to every local user and
process that can reach the port, while `/note`, `/recall` and `/view` still
require a bearer token (`401`). A reverse proxy on the same host counts as local,
so keep `--token-file` when a proxy exposes the server.

Sessions are in-memory. One expires after 5 minutes without a message, even if
the client keeps a stream open, and a restart drops them all. The next request
with an old session ID gets `404`, and the client has to initialize again. The
memory on disk is unaffected.

Ctrl-C or, on Unix, SIGTERM stops the server. Client streams end at once, and
requests still unfinished after 5 seconds are dropped. A write cut off this way,
for example one waiting for a busy database, is saved whole or not at all.

Client configuration (the surrounding format is client-specific):

```json
{
  "mcpServers": {
    "optmem": {
      "type": "http",
      "url": "http://memory-host:8787/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```

## Verification

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

Tests cover both backends, block geometry, a synthetic history, summary ordering,
forget/rebuild, pagination snapshots, bounded searches, UTF-8, invalid imports,
rolled-back writes, process concurrency, idempotent initialization, corrupt
records, and migration from the old format.
Agent-tool tests also validate MCP serialization, generated input/output schemas,
permission enforcement, recoverable errors, and successful post-save receipts.
Settings tests cover XDG paths, plain PATH-based commands, user-config precedence,
byte limits shared by both binaries, atomic edits, and old-directory adoption.
MCP tests use a real rmcp client over duplex streams and launch the actual stdio
binary to verify initialization, shared handlers, restart persistence, permissions,
protocol errors, store selection, and shutdown on client disconnect. HTTP tests
launch the binary on loopback and check bearer roles, `Host` and path rejection,
named-store isolation, plain routes and ETag, startup refusals, notes through a
real client, and shutdown while clients are connected or a call waits for a busy
database.

The memory design follows the Python OptMem at upstream commit `1fb164c`.
