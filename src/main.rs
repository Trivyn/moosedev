//! MOOSEDev — neurosymbolic MCP sidecar built on the MOOSE engine.
//!
//! Thin entry point. Picks a transport mode from argv, then hands off to
//! [`moosedev::runtime`]. **stdout is the JSON-RPC channel**, so all diagnostics
//! are routed to stderr. The server surface and tools live in the `moosedev`
//! library crate (see `src/lib.rs` and `spec/MOOSEDev_design.md`).
//!
//! Modes:
//! - (no args): serve MCP over stdio (default; single client owns this process).
//!   Unchanged, backward-compatible behavior.
//! - `--serve [SOCKET] [--open]`: run the shared backend — own the store, listen
//!   on a Unix socket, serve every connecting client. Run one per project so
//!   Claude Code + Codex can share one live graph concurrently (RocksDB is
//!   single-writer). `--open` launches the web UI in a browser once it is up.
//! - `--connect [SOCKET]`: run as a thin proxy — relay this process's stdio to a
//!   running backend, auto-spawning a detached backend when none is listening.
//!   This is what each MCP client spawns.
//! - `lsp`: run as a thin Knowledge-LSP shim — relay editor stdio to the
//!   daemon-owned LSP socket.
//! - `--status [SOCKET]`: report backend + web UI status without opening the
//!   store (socket-only liveness probe).
//! - `ui [SOCKET]`: open the backend's web UI in a browser, auto-spawning a
//!   backend if none is live.
//!
//! `SOCKET` is optional; it otherwise comes from `MOOSEDEV_SOCKET`, else is
//! derived per data dir. Configure with `.env` in the project root (the nearest
//! ancestor holding `.git` or a language manifest — see [`PROJECT_ROOT_MARKERS`]),
//! or environment variables such as `MOOSEDEV_DATA_DIR` / `MOOSEDEV_ONTOLOGY_DIR`. Set
//! `MOOSEDEV_NO_AUTOSPAWN=1` to make `--connect` require a pre-running backend.

use std::io::Write;
use std::path::{Component, Path, PathBuf};

use anyhow::Context;
use moosedev::code::substrate::{self, Position, ResolutionMode, Substrate};
use moosedev::export::{export_graph, ExportFormat, ExportScope};
use moosedev::graph;
use moosedev::graph_import::{import_graph as import_rdf_graph, ImportFormat, ImportMode};
use moosedev::init;
use moosedev::project::{is_project_root, project_root};
use moosedev::runtime;

mod temporal;

/// Selected transport mode plus its optional explicit socket path.
enum Mode {
    Stdio,
    Serve {
        socket: Option<PathBuf>,
        open: bool,
    },
    Connect(Option<PathBuf>),
    /// Relay editor stdio to the daemon-owned Knowledge-LSP socket.
    Lsp,
    /// Report backend + web UI status without opening the store (socket-only).
    Status(Option<PathBuf>),
    /// Open the running backend's web UI in a browser (auto-spawning if needed).
    Ui(Option<PathBuf>),
    Export(ExportArgs),
    Import(ImportArgs),
    /// Configure a project to use MOOSEDev as memory (`.mcp.json`, `.gitignore`,
    /// `CLAUDE.md`); no store, no backend.
    Init(InitArgs),
    /// Temporal git-walk bootstrap: replay trunk history into the graph.
    Bootstrap(temporal::BootstrapArgs),
    /// Build the code substrate index.
    Index,
    /// Plan/apply CodeEntity minting from the code substrate.
    Mint {
        apply: bool,
        remaps: Vec<graph::PathRemap>,
    },
    /// Plan/apply role/criticality judgment proposals from evidence.
    Classify {
        apply: bool,
    },
    /// Resolve a source position through the code substrate.
    Resolve(ResolveArgs),
    /// Print the resolved `skills/` dir + the agent workflow docs it holds.
    Skills,
    /// Git merge driver for `.moosedev/kg.nq` (`merge-kg %O %A %B %P`).
    MergeKg(MergeKgArgs),
}

struct MergeKgArgs {
    base: PathBuf,
    ours: PathBuf,
    theirs: PathBuf,
    /// Git's `%P`, for messages only.
    path: Option<String>,
}

struct ExportArgs {
    path: Option<PathBuf>,
    format: ExportFormat,
    scope: ExportScope,
}

struct ImportArgs {
    path: PathBuf,
    format: ImportFormat,
    scope: ExportScope,
    mode: ImportMode,
}

struct InitArgs {
    target_dir: Option<PathBuf>,
    force: bool,
    codex: bool,
    opencode: bool,
    zed: bool,
    vscode: bool,
    claude_hooks: bool,
    stdio: bool,
    binary: Option<PathBuf>,
    data_dir: Option<String>,
}

struct ResolveArgs {
    file: PathBuf,
    line: u32,
    col: u32,
}

const USAGE: &str = "\
moosedev — neurosymbolic MCP memory server

USAGE:
    moosedev                  Serve MCP over stdio (default, single client)
    moosedev --serve [SOCK] [--open]
                              Run the shared backend on a Unix socket; --open
                              launches the web UI in a browser once it is up
    moosedev --connect [SOCK] Proxy stdio to a backend; auto-spawn if needed
    moosedev lsp              Proxy editor stdio to the daemon Knowledge-LSP
    moosedev --status [SOCK]  Report backend + web UI status (no store lock)
    moosedev ui [SOCK]        Open the backend's web UI in a browser (auto-spawn)
    moosedev export [PATH]    Export the graph; no running backend required
    moosedev import PATH      Import RDF into the graph; no running backend required
    moosedev init [DIR]       Configure DIR (default .) to use MOOSEDev as memory
    moosedev bootstrap --temporal
                              Replay git history into the graph (per-commit dates)
    moosedev index            Build the code substrate index (runs the detected
                              SCIP producers: Rust, TypeScript, Python)
    moosedev mint [--apply] [--remap OLD=NEW]...
                              Mint CodeEntity continuants from the substrate
                              (dry-run unless --apply is present). Entities
                              whose code moved to another crate are re-homed;
                              --remap re-homes moves the symbol cannot follow
    moosedev classify [--apply]
                              Propose role/criticality judgments from evidence
                              (dry-run unless --apply; nothing takes effect
                              until ratified in the workbench inbox)
    moosedev resolve FILE LINE:COL
                              Resolve a source position to a code entity (debug)
    moosedev skills           List the shipped agent workflow docs (bootstrap, …)
    moosedev merge-kg BASE OURS THEIRS [PATH]
                              Git merge driver for .moosedev/kg.nq: three-way
                              quad merge into OURS; exit 0 clean, 1 conflict
                              (driver = moosedev merge-kg %O %A %B %P)
    moosedev --version        Print the version (matches the /api/v1/health version)
    moosedev --help           Show this help

SOCKET defaults to MOOSEDEV_SOCKET, else <MOOSEDEV_DATA_DIR>/moosedev.sock.
The web UI binds an ephemeral loopback port by default (discoverable via
--status / ui); set MOOSEDEV_HTTP_ADDR for a stable port or network exposure,
or MOOSEDEV_NO_HTTP=1 to disable it.
Configuration: project-root .env plus environment variables. Explicit environment
values win. The .env is looked up from the current directory upward, stopping at
the first project root (a dir holding .git, Cargo.toml, package.json,
pyproject.toml, setup.py, setup.cfg, or requirements.txt).
Keys: MOOSEDEV_DATA_DIR, MOOSEDEV_ONTOLOGY_DIR, MOOSEDEV_SOCKET,
MOOSEDEV_HTTP_ADDR, MOOSEDEV_NO_HTTP, MOOSEDEV_NO_LSP,
MOOSEDEV_NO_AUTOSPAWN.
LLM assistance is disabled unless MOOSEDEV_LLM_BASE_URL is explicitly set;
then MOOSEDEV_LLM_API_KEY, MOOSEDEV_LLM_MODEL, MOOSEDEV_LLM_ASSIST_LEVEL,
MOOSEDEV_LLM_CONTEXT_WINDOW_TOKENS, and MOOSEDEV_LLM_STRUCTURED_OUTPUT configure
the provider, capacity, structured-output mode, and assist level.

EXPORT OPTIONS:
    --format nq|nt|ttl        Output format (default: nq)
    --graph project|provenance|all
                              Named graph scope (default: project)

IMPORT OPTIONS:
    --format ttl|nt|nq        Input format (default: ttl)
    --graph project|provenance|all
                              Target graph/scope (default: project)
    --mode patch|replace      Patch inserts missing quads; replace fully restores
                              the selected scope (default: patch)

RESOLVE:
    Input positions are 1-based. Columns are UTF-8 byte columns.
    MOOSEDEV_SCIP_PRODUCER, MOOSEDEV_SCIP_TYPESCRIPT, and MOOSEDEV_SCIP_PYTHON
    override the per-language SCIP producer commands used by index.

INIT OPTIONS:
    --stdio                   Generate a bare-stdio MCP config (single client)
                              instead of the default shared --connect config
    --codex                   Also write .codex/config.toml for the Codex CLI
    --opencode                Also install the opencode push plugin (.opencode/plugins/)
    --claude-hooks            Also install the Claude Code gate/push/capture hooks (.claude/hooks/)
    --zed                     Also write project-local .zed/settings.json
    --vscode                  Also write project-local .vscode/settings.json
    --binary PATH             Force this binary path in the config instead of
                              the auto-resolved command (bare `moosedev` on PATH,
                              else this executable's absolute path)
    --data-dir DIR            Data dir written into the config (default .moosedev)
    --force                   Overwrite existing files / server entries

N-Quads is the canonical version-control format. N-Triples is deterministic
after graph names are dropped. Turtle is human-readable, not byte-canonical.";

/// Parse argv (excluding argv[0]) into a [`Mode`]. Modes are mutually exclusive;
/// each takes one optional positional socket path.
fn parse_mode(args: &[String]) -> anyhow::Result<Mode> {
    let mut iter = args.iter();
    match iter.next().map(String::as_str) {
        None => Ok(Mode::Stdio),
        Some("--serve") => parse_serve(iter),
        Some("--connect") => Ok(Mode::Connect(parse_optional_path(&mut iter, "--connect")?)),
        Some("lsp") => parse_no_args(iter, "lsp").map(|()| Mode::Lsp),
        Some("--status") => Ok(Mode::Status(parse_optional_path(&mut iter, "--status")?)),
        Some("ui") => Ok(Mode::Ui(parse_optional_path(&mut iter, "ui")?)),
        Some("export") => parse_export(iter).map(Mode::Export),
        Some("import") => parse_import(iter).map(Mode::Import),
        Some("init") => parse_init(iter).map(Mode::Init),
        Some("bootstrap") => parse_bootstrap(iter).map(Mode::Bootstrap),
        Some("index") => parse_index(iter).map(|()| Mode::Index),
        Some("mint") => parse_mint(iter).map(|(apply, remaps)| Mode::Mint { apply, remaps }),
        Some("classify") => parse_classify(iter).map(|apply| Mode::Classify { apply }),
        Some("resolve") => parse_resolve(iter).map(Mode::Resolve),
        Some("skills") => Ok(Mode::Skills),
        Some("merge-kg") => parse_merge_kg(iter).map(Mode::MergeKg),
        Some("--help" | "-h") => {
            println!("{USAGE}");
            std::process::exit(0);
        }
        // Same constant the health endpoint and the MCP server_impl report, so a
        // build can be identified without starting a daemon and binding a port.
        Some("--version" | "-V") => {
            println!("moosedev {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        Some(other) => anyhow::bail!(
            "unknown argument {other:?} — expected export, import, init, bootstrap, index, mint, resolve, skills, merge-kg, lsp, --serve, --connect, --status, ui, --version, --help, or no arguments (stdio)"
        ),
    }
}

fn parse_no_args<'a>(mut iter: impl Iterator<Item = &'a String>, mode: &str) -> anyhow::Result<()> {
    if let Some(extra) = iter.next() {
        anyhow::bail!("{mode} accepts no arguments; unexpected {extra:?}");
    }
    Ok(())
}

/// Parse `--serve`'s arguments: an optional socket path and an optional `--open`
/// flag, in either order.
fn parse_serve<'a>(iter: impl Iterator<Item = &'a String>) -> anyhow::Result<Mode> {
    let mut socket = None;
    let mut open = false;
    for arg in iter {
        if arg == "--open" {
            open = true;
        } else if arg.starts_with('-') {
            anyhow::bail!(
                "unknown --serve option {arg:?}; expected an optional socket path and/or --open"
            );
        } else if socket.is_none() {
            socket = Some(PathBuf::from(arg.as_str()));
        } else {
            anyhow::bail!("--serve accepts at most one socket path; unexpected {arg:?}");
        }
    }
    Ok(Mode::Serve { socket, open })
}

fn parse_optional_path<'a>(
    iter: &mut impl Iterator<Item = &'a String>,
    mode: &str,
) -> anyhow::Result<Option<PathBuf>> {
    let path = iter.next().map(|value| PathBuf::from(value.as_str()));
    if let Some(extra) = iter.next() {
        anyhow::bail!("{mode} accepts at most one optional socket path; unexpected {extra:?}");
    }
    Ok(path)
}

fn parse_export<'a>(iter: impl Iterator<Item = &'a String>) -> anyhow::Result<ExportArgs> {
    let mut path = None;
    let mut format = ExportFormat::default();
    let mut scope = ExportScope::default();
    let mut args = iter.peekable();

    while let Some(arg) = args.next() {
        if let Some(value) = arg.strip_prefix("--format=") {
            format = ExportFormat::parse(value)?;
        } else if arg == "--format" {
            let value = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--format requires nq, nt, or ttl"))?;
            format = ExportFormat::parse(value)?;
        } else if let Some(value) = arg.strip_prefix("--graph=") {
            scope = ExportScope::parse(value)?;
        } else if arg == "--graph" {
            let value = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--graph requires project, provenance, or all"))?;
            scope = ExportScope::parse(value)?;
        } else if arg.starts_with('-') {
            anyhow::bail!("unknown export option {arg:?}");
        } else if path.is_none() {
            path = Some(PathBuf::from(arg.as_str()));
        } else {
            anyhow::bail!(
                "export accepts at most one output path; unexpected extra argument {arg:?}"
            );
        }
    }

    Ok(ExportArgs {
        path,
        format,
        scope,
    })
}

fn parse_import<'a>(iter: impl Iterator<Item = &'a String>) -> anyhow::Result<ImportArgs> {
    let mut path = None;
    let mut format = ImportFormat::default();
    let mut scope = ExportScope::default();
    let mut mode = ImportMode::default();
    let mut args = iter.peekable();

    while let Some(arg) = args.next() {
        if let Some(value) = arg.strip_prefix("--format=") {
            format = ImportFormat::parse(value)?;
        } else if arg == "--format" {
            let value = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--format requires ttl, nt, or nq"))?;
            format = ImportFormat::parse(value)?;
        } else if let Some(value) = arg.strip_prefix("--graph=") {
            scope = ExportScope::parse(value)?;
        } else if arg == "--graph" {
            let value = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--graph requires project, provenance, or all"))?;
            scope = ExportScope::parse(value)?;
        } else if let Some(value) = arg.strip_prefix("--mode=") {
            mode = ImportMode::parse(value)?;
        } else if arg == "--mode" {
            let value = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--mode requires patch or replace"))?;
            mode = ImportMode::parse(value)?;
        } else if arg.starts_with('-') {
            anyhow::bail!("unknown import option {arg:?}");
        } else if path.is_none() {
            path = Some(PathBuf::from(arg.as_str()));
        } else {
            anyhow::bail!(
                "import accepts exactly one input path; unexpected extra argument {arg:?}"
            );
        }
    }

    let path = path.ok_or_else(|| anyhow::anyhow!("import requires an input path"))?;
    Ok(ImportArgs {
        path,
        format,
        scope,
        mode,
    })
}

/// Parse `merge-kg`'s positionals: BASE OURS THEIRS, then git's optional `%P`.
fn parse_merge_kg<'a>(iter: impl Iterator<Item = &'a String>) -> anyhow::Result<MergeKgArgs> {
    let args: Vec<&String> = iter.collect();
    let [base, ours, theirs, rest @ ..] = args.as_slice() else {
        anyhow::bail!(
            "merge-kg requires BASE OURS THEIRS [PATH] (git: merge-kg %O %A %B %P); got {} argument(s)",
            args.len()
        );
    };
    if rest.len() > 1 {
        anyhow::bail!(
            "merge-kg accepts at most 4 arguments; unexpected {:?}",
            rest[1]
        );
    }
    Ok(MergeKgArgs {
        base: PathBuf::from(base.as_str()),
        ours: PathBuf::from(ours.as_str()),
        theirs: PathBuf::from(theirs.as_str()),
        path: rest.first().map(|p| p.to_string()),
    })
}

fn parse_index<'a>(mut iter: impl Iterator<Item = &'a String>) -> anyhow::Result<()> {
    if let Some(extra) = iter.next() {
        anyhow::bail!("index accepts no arguments; unexpected {extra:?}");
    }
    Ok(())
}

/// Parse `mint`'s flags: dry-run unless `--apply`, plus any number of
/// `--remap OLD=NEW` (or `--remap=OLD=NEW`) path moves.
fn parse_mint<'a>(
    mut iter: impl Iterator<Item = &'a String>,
) -> anyhow::Result<(bool, Vec<graph::PathRemap>)> {
    let mut apply = false;
    let mut remaps = Vec::new();
    while let Some(arg) = iter.next() {
        if arg == "--apply" {
            apply = true;
        } else if arg == "--remap" {
            let spec = iter
                .next()
                .ok_or_else(|| anyhow::anyhow!("--remap needs OLD=NEW"))?;
            remaps.push(graph::PathRemap::parse(spec)?);
        } else if let Some(spec) = arg.strip_prefix("--remap=") {
            remaps.push(graph::PathRemap::parse(spec)?);
        } else if arg.starts_with('-') {
            anyhow::bail!("unknown mint option {arg:?}; expected --apply or --remap OLD=NEW");
        } else {
            anyhow::bail!("mint accepts only --apply and --remap OLD=NEW; unexpected {arg:?}");
        }
    }
    Ok((apply, remaps))
}

/// Parse `classify`'s single optional flag; dry-run unless `--apply`.
fn parse_classify<'a>(iter: impl Iterator<Item = &'a String>) -> anyhow::Result<bool> {
    let mut apply = false;
    for arg in iter {
        if arg == "--apply" {
            apply = true;
        } else if arg.starts_with('-') {
            anyhow::bail!("unknown classify option {arg:?}; expected optional --apply");
        } else {
            anyhow::bail!("classify accepts only optional --apply; unexpected {arg:?}");
        }
    }
    Ok(apply)
}

fn parse_resolve<'a>(iter: impl Iterator<Item = &'a String>) -> anyhow::Result<ResolveArgs> {
    let mut file = None;
    let mut line = None;
    let mut col = None;
    for arg in iter {
        if arg.starts_with('-') {
            anyhow::bail!("unknown resolve option {arg:?}");
        } else if file.is_none() {
            file = Some(PathBuf::from(arg.as_str()));
        } else if line.is_none() {
            if let Some((line_value, col_value)) = arg.split_once(':') {
                line = Some(parse_positive_position("line", line_value)?);
                col = Some(parse_positive_position("column", col_value)?);
            } else {
                line = Some(parse_positive_position("line", arg)?);
            }
        } else if col.is_none() {
            col = Some(parse_positive_position("column", arg)?);
        } else {
            anyhow::bail!("resolve accepts FILE LINE:COL or FILE LINE COL; unexpected {arg:?}");
        }
    }

    let file = file.ok_or_else(|| anyhow::anyhow!("resolve requires FILE LINE:COL"))?;
    let line = line.ok_or_else(|| anyhow::anyhow!("resolve requires FILE LINE:COL"))?;
    let col = col.ok_or_else(|| anyhow::anyhow!("resolve requires FILE LINE:COL"))?;
    Ok(ResolveArgs { file, line, col })
}

fn parse_positive_position(name: &str, value: &str) -> anyhow::Result<u32> {
    let parsed = value
        .parse::<u32>()
        .map_err(|_| anyhow::anyhow!("{name} must be a positive integer, got {value:?}"))?;
    if parsed == 0 {
        anyhow::bail!("{name} must be 1-based, got 0");
    }
    Ok(parsed)
}

/// Parse `init`'s arguments: an optional target dir plus flags. Mirrors the
/// long/`=` option style of [`parse_export`]/[`parse_import`].
fn parse_init<'a>(iter: impl Iterator<Item = &'a String>) -> anyhow::Result<InitArgs> {
    let mut target_dir = None;
    let mut force = false;
    let mut codex = false;
    let mut opencode = false;
    let mut zed = false;
    let mut vscode = false;
    let mut claude_hooks = false;
    let mut stdio = false;
    let mut binary = None;
    let mut data_dir = None;
    let mut args = iter.peekable();

    while let Some(arg) = args.next() {
        if arg == "--force" {
            force = true;
        } else if arg == "--codex" {
            codex = true;
        } else if arg == "--opencode" {
            opencode = true;
        } else if arg == "--zed" {
            zed = true;
        } else if arg == "--vscode" {
            vscode = true;
        } else if arg == "--claude-hooks" {
            claude_hooks = true;
        } else if arg == "--stdio" {
            stdio = true;
        } else if let Some(value) = arg.strip_prefix("--binary=") {
            binary = Some(PathBuf::from(value));
        } else if arg == "--binary" {
            let value = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--binary requires a path"))?;
            binary = Some(PathBuf::from(value.as_str()));
        } else if let Some(value) = arg.strip_prefix("--data-dir=") {
            data_dir = Some(value.to_string());
        } else if arg == "--data-dir" {
            let value = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--data-dir requires a value"))?;
            data_dir = Some(value.clone());
        } else if arg.starts_with('-') {
            anyhow::bail!("unknown init option {arg:?}");
        } else if target_dir.is_none() {
            target_dir = Some(PathBuf::from(arg.as_str()));
        } else {
            anyhow::bail!("init accepts at most one target directory; unexpected {arg:?}");
        }
    }

    Ok(InitArgs {
        target_dir,
        force,
        codex,
        opencode,
        zed,
        vscode,
        claude_hooks,
        stdio,
        binary,
        data_dir,
    })
}

/// Parse `bootstrap`'s arguments. `--temporal` is required for a real run;
/// without it, print guidance and exit 0. Remaining flags are all optional.
fn parse_bootstrap<'a>(
    iter: impl Iterator<Item = &'a String>,
) -> anyhow::Result<temporal::BootstrapArgs> {
    let mut temporal = false;
    let mut repo = None::<PathBuf>;
    let mut data_dir = None::<String>;
    let mut trunk = None::<String>;
    let mut resume = false;
    let mut agent = temporal::Agent::Claude;
    let mut model = None::<String>;
    let mut limit = None::<usize>;
    let mut dry_run = false;
    let mut milestone_every = 10usize;
    let mut args = iter.peekable();

    while let Some(arg) = args.next() {
        if arg == "--temporal" {
            temporal = true;
        } else if arg == "--resume" {
            resume = true;
        } else if arg == "--dry-run" {
            dry_run = true;
        } else if let Some(value) = arg.strip_prefix("--repo=") {
            repo = Some(PathBuf::from(value));
        } else if arg == "--repo" {
            let v = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--repo requires a path"))?;
            repo = Some(PathBuf::from(v.as_str()));
        } else if let Some(value) = arg.strip_prefix("--data-dir=") {
            data_dir = Some(value.to_string());
        } else if arg == "--data-dir" {
            let v = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--data-dir requires a value"))?;
            data_dir = Some(v.clone());
        } else if let Some(value) = arg.strip_prefix("--trunk=") {
            trunk = Some(value.to_string());
        } else if arg == "--trunk" {
            let v = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--trunk requires a branch name"))?;
            trunk = Some(v.clone());
        } else if let Some(value) = arg.strip_prefix("--agent=") {
            agent = parse_agent(value)?;
        } else if arg == "--agent" {
            let v = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--agent requires claude or codex"))?;
            agent = parse_agent(v)?;
        } else if let Some(value) = arg.strip_prefix("--model=") {
            model = Some(value.to_string());
        } else if arg == "--model" {
            let v = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--model requires a model name"))?;
            model = Some(v.clone());
        } else if let Some(value) = arg.strip_prefix("--limit=") {
            limit = Some(
                value
                    .parse::<usize>()
                    .map_err(|e| anyhow::anyhow!("--limit: {e}"))?,
            );
        } else if arg == "--limit" {
            let v = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--limit requires a number"))?;
            limit = Some(
                v.parse::<usize>()
                    .map_err(|e| anyhow::anyhow!("--limit: {e}"))?,
            );
        } else if let Some(value) = arg.strip_prefix("--milestone-every=") {
            milestone_every = value
                .parse::<usize>()
                .map_err(|e| anyhow::anyhow!("--milestone-every: {e}"))?;
        } else if arg == "--milestone-every" {
            let v = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--milestone-every requires a number"))?;
            milestone_every = v
                .parse::<usize>()
                .map_err(|e| anyhow::anyhow!("--milestone-every: {e}"))?;
        } else if arg.starts_with('-') {
            anyhow::bail!("unknown bootstrap option {arg:?}");
        } else {
            anyhow::bail!("bootstrap does not accept positional arguments; unexpected {arg:?}");
        }
    }

    if !temporal {
        // No --temporal: print guidance and exit 0 (snapshot bootstrap is an agent skill).
        println!(
            "Snapshot bootstrap is an interactive agent skill — run `moosedev skills` to find it."
        );
        println!(
            "For temporal git-walk bootstrap (replay git history with per-commit dates), use:"
        );
        println!(
            "  moosedev bootstrap --temporal [--repo .] [--data-dir .moosedev] [--dry-run] ..."
        );
        std::process::exit(0);
    }

    let repo =
        repo.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let data_dir = data_dir.unwrap_or_else(|| ".moosedev".to_string());

    // Resolve the skill path via the same lookup as skills_mode.
    let skill_path = skills_dir()
        .map(|d| d.join("temporal-episode-capture.md"))
        .filter(|p| p.is_file());

    Ok(temporal::BootstrapArgs {
        temporal,
        repo,
        data_dir,
        trunk,
        resume,
        agent,
        model,
        limit,
        dry_run,
        milestone_every,
        ontology_dir: ontology_dir(),
        skill_path,
    })
}

fn parse_agent(value: &str) -> anyhow::Result<temporal::Agent> {
    match value {
        "claude" => Ok(temporal::Agent::Claude),
        "codex" => Ok(temporal::Agent::Codex),
        other => anyhow::bail!("unknown agent {other:?}; expected claude or codex"),
    }
}

/// Resolve the socket path: explicit arg wins, then `MOOSEDEV_SOCKET`, then the
/// per-data-dir derivation (which `--serve` and `--connect` compute identically).
fn resolve_socket(explicit: Option<PathBuf>, data_dir: &Path) -> PathBuf {
    explicit
        .or_else(|| std::env::var_os("MOOSEDEV_SOCKET").map(PathBuf::from))
        .unwrap_or_else(|| runtime::socket_path_for(data_dir))
}

/// Make the data dir exist, then derive the rendezvous socket. The directory must
/// exist *before* socket derivation so canonicalization (and the long-path
/// fallback) resolves identically across `--serve`/`--connect`/`--status`/`ui`;
/// otherwise a first-ever run could pick a different socket path than later runs.
fn prepare_socket(explicit: Option<PathBuf>, data_dir: &Path) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| anyhow::anyhow!("create data dir {}: {e}", data_dir.display()))?;
    Ok(resolve_socket(explicit, data_dir))
}

fn load_dotenv_file(path: &Path) -> anyhow::Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    dotenvy::from_path(path)
        .map(|_| true)
        .map_err(|e| anyhow::anyhow!("load dotenv {}: {e}", path.display()))
}

/// Candidate `.env` paths, nearest first, for a process started in `start`.
///
/// Walks up from the start directory and stops at the first project root. Gating
/// this on `Cargo.toml` alone (as it once did) meant a Python or TypeScript
/// project — both first-class targets — never had its `.env` read at all, so every
/// documented key silently did nothing.
///
/// There is deliberately NO `CARGO_MANIFEST_DIR` fallback. That path is baked in
/// at compile time, so a dev build run in a project with no `.env` of its own
/// would load MOOSEDev's — its data dir and its LLM credentials — and operate on
/// MOOSEDev's store from inside someone else's repo. Inside the MOOSEDev repo the
/// walk finds that same `.env` anyway, so the fallback only ever reached cases
/// where it was wrong.
fn repo_dotenv_candidates_from(start: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<&Path> = Vec::new();
    for ancestor in start.ancestors() {
        dirs.push(ancestor);
        if is_project_root(ancestor) {
            break;
        }
    }
    // No project root anywhere above `start`: keep only `start` itself, so the
    // walk cannot reach `$HOME` or `/`, where one stray `.env` would silently
    // configure every unrelated run on the machine.
    if !dirs.last().is_some_and(|dir| is_project_root(dir)) {
        dirs.truncate(1);
    }
    dirs.iter().map(|dir| dir.join(".env")).collect()
}

fn repo_dotenv_candidates() -> Vec<PathBuf> {
    match std::env::current_dir() {
        Ok(cwd) => repo_dotenv_candidates_from(&cwd),
        Err(_) => Vec::new(),
    }
}

/// Path-valued keys whose relative values name a location in the project, not a
/// location relative to wherever the process happened to start.
///
/// `MOOSEDEV_SOCKET` belongs here for the same reason as the rest, with sharper
/// consequences: `--serve` at the root and `--connect` from a subdirectory would
/// otherwise resolve one relative socket path two ways and never meet, which is
/// precisely the rendezvous failure of Constraint `ea2a00f5`.
const DOTENV_PATH_KEYS: &[&str] = &[
    "MOOSEDEV_DATA_DIR",
    "MOOSEDEV_ONTOLOGY_DIR",
    "MOOSEDEV_SOCKET",
];

/// Re-anchor relative path values loaded from `.env` to the directory that file
/// lives in.
///
/// `MOOSEDEV_DATA_DIR=.moosedev` in a project-root `.env` means *that project's*
/// store. Left relative it resolves against the process cwd, so running
/// `moosedev --status` from `project/src` would create `project/src/.moosedev` —
/// a second store, which is the split this `.env` exists to prevent. Only values
/// this file supplied are rewritten: an explicit environment variable already
/// won (AD 510c5585) and stays exactly as the caller wrote it.
fn anchor_dotenv_paths(dotenv: &Path, before: &[(&str, Option<String>)]) {
    let Some(base) = dotenv.parent() else {
        return;
    };
    for (key, prior) in before {
        // Untouched by this file — the value was already in the environment.
        if let (Some(prior), Ok(now)) = (prior, std::env::var(key)) {
            if *prior == now {
                continue;
            }
        }
        let Ok(value) = std::env::var(key) else {
            continue;
        };
        let path = Path::new(&value);
        if value.is_empty() || path.is_absolute() {
            continue;
        }
        std::env::set_var(key, base.join(path));
    }
}

/// Load every `.env` from the working directory up to the project root, nearest
/// first, anchoring each file's own relative paths to its own directory.
///
/// LAYERED, not first-match. dotenvy only fills variables that are unset, so
/// walking nearest-first gives the closest file precedence per key while parents
/// still supply the keys it does not mention. Stopping at the first file that
/// merely *existed* meant an unrelated `project/src/.env` — an application's own
/// settings, with no MOOSEDev keys at all — shadowed the project-root `.env` that
/// held `MOOSEDEV_DATA_DIR`, so the run silently fell through to the default and
/// used a different store than the same command one directory up.
fn load_repo_dotenv() -> anyhow::Result<()> {
    for candidate in repo_dotenv_candidates() {
        // Snapshot per file, so each key is anchored to the file that set it
        // rather than to whichever file happened to be read last.
        let before: Vec<(&str, Option<String>)> = DOTENV_PATH_KEYS
            .iter()
            .map(|key| (*key, std::env::var(key).ok()))
            .collect();
        if load_dotenv_file(&candidate)? {
            anchor_dotenv_paths(&candidate, &before);
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The merge driver runs before any global startup work. Git runs it mid-merge, and a
    // startup error here (a malformed `.env`) would exit non-zero with `%A` still plain
    // ours — the fail-open the driver exists to prevent. It reads no `.env`, opens no store
    // or data dir, and reports on stderr itself; MOOSEDEV_ONTOLOGY_DIR from the real
    // environment still applies. Only this mode parses early: every other mode's parsing
    // reads env-derived defaults (bootstrap's ontology/skills dirs) and must follow `.env`.
    if args.first().map(String::as_str) == Some("merge-kg") {
        let Mode::MergeKg(args) = parse_mode(&args)? else {
            unreachable!("parse_mode maps `merge-kg` to Mode::MergeKg");
        };
        let outcome = moosedev::merge_driver::run(
            &args.base,
            &args.ours,
            &args.theirs,
            args.path.as_deref(),
            &ontology_dir(),
            &mut std::io::stderr(),
        );
        std::process::exit(outcome.exit_code());
    }

    load_repo_dotenv()?;
    let mode = parse_mode(&args)?;

    // Logs MUST go to stderr — stdout carries the MCP JSON-RPC framing.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        // `moose=warn` is load-bearing, not decoration: a failed embedding-backbone
        // load is reported on the `moose` target, and the whole retrieval stack
        // degrades SOFTLY when it fails (runtime.rs). Filtering that target out is
        // how a release shipped with no usable model and told no one.
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("moosedev=info,moose=warn,rmcp=warn")
            }),
        )
        .init();

    // Hand MOOSE the bundled embedding weights the same way ontologies are handed
    // over in graph::state — moosedev resolves its own install layout (symlinks
    // included), MOOSE's search does not. Set before any mode builds state.
    if let Some(dir) = model_root_dir() {
        std::env::set_var("MOOSE_MODEL_DIR", dir);
    }

    // Runtime data lives in a per-repo, gitignored `.moosedev/` dir by convention
    // (mirrored by .mcp.json, .codex/config.toml, start-moosedev.sh, and the README).
    // The default must agree so a bare `--serve` in any repo honors the convention
    // instead of spawning a stray `data/`.
    //
    // The DEFAULT hangs off the project root, not the working directory: resolving
    // it against cwd meant a bare invocation from `project/src` created a second
    // store there while the same command at the root used `project/.moosedev` —
    // two stores for one project, which is Constraint ea2a00f5 arrived at without
    // anyone configuring anything. An explicit `MOOSEDEV_DATA_DIR` is the caller's
    // own words and is still honoured verbatim.
    let data_dir = match std::env::var("MOOSEDEV_DATA_DIR") {
        Ok(explicit) => PathBuf::from(explicit),
        Err(_) => project_root().join(".moosedev"),
    };

    match mode {
        // The proxy never opens the store (no RocksDB lock, no model load) — it
        // only needs the socket/data-dir rendezvous, so resolve it and relay.
        Mode::Connect(sock) => {
            let socket = prepare_socket(sock, &data_dir)?;
            runtime::connect_unix(&socket, &data_dir).await
        }
        Mode::Lsp => {
            let mcp_socket = prepare_socket(None, &data_dir)?;
            let lsp_socket = moosedev::lsp::lsp_socket_path_for(&data_dir);
            runtime::connect_lsp_unix(&lsp_socket, &mcp_socket, &data_dir).await
        }
        Mode::Serve { socket: sock, open } => {
            let socket = prepare_socket(sock, &data_dir)?;
            // Probe before the (expensive) bootstrap: a same-data-dir conflict
            // would otherwise fail first with the raw RocksDB lock error after a
            // wasted model load. This gives a clear message and exits fast.
            runtime::ensure_no_live_backend(&socket).await?;
            // Withdraw any crash-stale published address before the (long)
            // bootstrap: hooks and `--status` must not trust a previous run's
            // port while this one is still coming up.
            runtime::invalidate_http_addr(&data_dir);
            let state = runtime::build_state(&data_dir, &ontology_dir()).await?;
            warn_if_unminted(&state);
            warn_if_merge_driver_unregistered(&data_dir);
            // Save-triggered background reindex: daemon-global, one scheduler
            // shared by every LSP session; index.lock remains the cross-process
            // guard against hook/manual runs.
            let reindex = Some(project_root()).and_then(|repo_root| {
                moosedev::code::substrate::scheduler::spawn_save_reindex(
                    repo_root,
                    data_dir.clone(),
                )
            });
            if let Some(scheduler) = &reindex {
                state.set_reindex_nudger(scheduler.nudger());
            }
            let server = moosedev::mcp::MooseDevServer::new(state.clone());
            // Infallible: a UI bind failure must not abort the MCP backend. The
            // bound address (None if the UI is disabled/failed) drives --open.
            let http_addr = runtime::spawn_http_if_enabled(state.clone(), &data_dir).await;
            let lsp_listener = moosedev::lsp::spawn_lsp_listener(state, &data_dir).await;
            let pidfile = runtime::pidfile_path_for(&data_dir);
            std::fs::write(&pidfile, format!("{}\n", std::process::id()))
                .map_err(|e| anyhow::anyhow!("write pidfile {}: {e}", pidfile.display()))?;
            if open {
                match http_addr {
                    Some(addr) => open_browser(&format!("http://{addr}")),
                    None => tracing::warn!(
                        "--open requested but the web UI is not running (disabled or failed to bind)"
                    ),
                }
            }
            tracing::info!(
                "MOOSEDev backend startup: data_dir={}, socket={}, lsp_socket={}, pidfile={}",
                data_dir.display(),
                socket.display(),
                lsp_listener
                    .as_ref()
                    .map(|listener| listener.socket().display().to_string())
                    .unwrap_or_else(|| "<disabled>".to_string()),
                pidfile.display()
            );
            let result = runtime::serve_unix(server, &socket).await;
            let _ = std::fs::remove_file(&pidfile);
            runtime::invalidate_http_addr(&data_dir);
            if let Some(reindex) = reindex {
                // Stop scheduling rebuilds; never blocks on an in-flight run
                // (an abandoned run's unpublished generation stays invisible).
                reindex.shutdown();
            }
            if let Some(lsp_listener) = lsp_listener {
                // Published diagnostics are sticky in editors: retract them
                // while the session sockets are still alive, or the squiggles
                // outlive the daemon with no server behind them.
                lsp_listener.shutdown_sessions().await;
                let _ = std::fs::remove_file(lsp_listener.socket());
            }
            result
        }
        // --status / ui are socket-only: they connect (or auto-spawn) but never
        // open RocksDB, so they cannot deadlock against a running backend.
        Mode::Status(sock) => {
            let socket = prepare_socket(sock, &data_dir)?;
            status_mode(&data_dir, &socket).await
        }
        Mode::Ui(sock) => {
            let socket = prepare_socket(sock, &data_dir)?;
            ui_mode(&data_dir, &socket).await
        }
        Mode::Export(args) => export_mode(&data_dir, args),
        Mode::Import(args) => import_mode(&data_dir, args),
        Mode::Init(args) => init_mode(args),
        Mode::Bootstrap(args) => temporal::run(args),
        Mode::Index => index_mode(&data_dir),
        Mode::Mint { apply, remaps } => mint_mode(&data_dir, apply, &remaps).await,
        Mode::Classify { apply } => classify_mode(&data_dir, apply).await,
        Mode::Resolve(args) => resolve_mode(&data_dir, args),
        Mode::Skills => skills_mode(),
        Mode::MergeKg(_) => unreachable!("merge-kg is dispatched before startup"),
        Mode::Stdio => {
            let server = runtime::build_server(&data_dir, &ontology_dir()).await?;
            // stderr: stdout is the JSON-RPC channel.
            warn_if_merge_driver_unregistered(&data_dir);
            runtime::serve_stdio(server).await
        }
    }
}

/// Warn when the substrate is indexed but nothing has been minted from it.
///
/// `index` is automated end to end (git hooks, the didSave scheduler) while
/// `mint` is a manual CLI step, so a project can index for months and still hold
/// zero CodeEntities — at which point every dossier, hover, and code lens is
/// empty and nothing says why (Requirement a0581252). Advisory only: mint needs
/// the write lock this process is about to take, so it cannot run from here.
fn warn_if_unminted(state: &graph::AppState) {
    let Some(substrate) = state.substrate() else {
        return;
    };
    let definitions = substrate.stats().definitions;
    if definitions == 0 {
        return;
    }
    let unminted =
        graph::CodeTerms::resolve(state).and_then(|terms| graph::looks_unminted(state, &terms));
    match unminted {
        Ok(true) => tracing::warn!(
            "{definitions} substrate definitions indexed, 0 CodeEntity records. {}",
            graph::UNMINTED_STORE_HINT
        ),
        Ok(false) => {}
        // Never fatal: this is a diagnostic, and a store whose code vocabulary
        // has not been loaded yet is not a startup failure.
        Err(e) => tracing::debug!("skipped the CodeEntity coverage check: {e}"),
    }
}

/// A committed `.gitattributes` line without a registered driver makes git fall
/// back to a line merge of kg.nq without a word. Two cheap git calls; any
/// failure (no git, not a repo, data dir outside the root) skips silently.
fn warn_if_merge_driver_unregistered(data_dir: &Path) {
    let root = project_root();
    let Some(kg) = init::kg_rel_path(&root, data_dir) else {
        return;
    };
    if init::merge_driver_status(&root, &kg) == init::MergeDriverStatus::Unregistered {
        tracing::warn!(
            "{kg} is set to merge with the moosedev-kg git driver, but this clone has not registered it, \
             so git will fall back to a line merge of kg.nq. Run `moosedev init` in this clone to register the driver."
        );
    }
}

fn index_mode(data_dir: &Path) -> anyhow::Result<()> {
    let repo_root = project_root();
    let report = substrate::producer::run_index(&repo_root, data_dir)?;
    println!("substrate index");
    println!("  commit:      {}", report.commit);
    println!("  duration:    {:.3}s", report.duration.as_secs_f64());
    for producer in &report.producers {
        println!(
            "  {}: {} documents, {} occurrences",
            producer.name, producer.documents, producer.occurrences
        );
    }
    println!("  documents:   {}", report.documents);
    println!("  occurrences: {}", report.occurrences);
    println!("  definitions: {}", report.definitions);
    match report.churn_files {
        Some(files) => println!("  churn:       {files} files (24-month window)"),
        None => println!("  churn:       unavailable (see warnings)"),
    }
    println!(
        "  index size:  {} bytes\n  {}",
        report.index_bytes,
        substrate::producer::diagnostic_summary(data_dir)
    );
    println!(
        "  output:      {}",
        substrate::substrate_dir(data_dir).display()
    );
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    // A failed producer is excluded and the rest of the index is still
    // published, so this exits 0 — but the dropped language must be impossible
    // to miss at the end of the output.
    if !report.excluded.is_empty() {
        eprintln!(
            "\nNOT INDEXED: {} of {} producer(s) failed and were excluded: {}. Code they cover is missing from the substrate; see {}",
            report.excluded.len(),
            report.excluded.len() + report.producers.len(),
            report.excluded.join(", "),
            substrate::index_log_path(data_dir).display()
        );
    }
    Ok(())
}

/// Plan or apply CodeEntity minting from the previously built code substrate.
async fn mint_mode(
    data_dir: &Path,
    apply: bool,
    remaps: &[graph::PathRemap],
) -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    let repo_root = project_root();
    let substrate = Substrate::load(data_dir, &repo_root)
        .with_context(|| "load code substrate for mint; run `moosedev index` first")?;
    let state = match runtime::build_state(data_dir, &ontology_dir()).await {
        Ok(state) => state,
        Err(e) => {
            eprintln!(
                "failed to open MOOSEDev state at {}: {e}\n\
                 Stop the daemon first, for example: kill $(cat {}/moosedev-serve.pid)",
                data_dir.display(),
                data_dir.display()
            );
            return Err(e);
        }
    };

    let terms = graph::CodeTerms::resolve(&state)?;
    let components = graph::load_components(&state)?;
    let definitions = substrate.definitions();
    let plan = graph::plan_mint_with_remaps(
        &state,
        &definitions,
        &terms,
        &components,
        Some(&substrate),
        remaps,
    )?;
    report_mint_plan(&plan, &components);

    if !apply {
        println!("dry-run only; re-run with --apply");
        return Ok(());
    }

    let outcome = graph::apply_mint(&state, &plan, &terms)?;
    let validation_started = std::time::Instant::now();
    state.ensure_enriched();
    moosedev::canonical::write_through(&state.store, data_dir)?;
    let report = moosedev::validation::validate_project(&state)?;
    println!("\n{}", moosedev::validation::format_report(&report));
    println!(
        "enrich+validate: {:.3}s",
        validation_started.elapsed().as_secs_f64()
    );
    if !report.conforms() {
        anyhow::bail!("post-mint validation failed");
    }
    println!(
        "mint applied: created {}, updated {}, re-homed {}, realizes re-pointed {}, \
         realizes dropped {} in {:.3}s",
        outcome.created.len(),
        outcome.updated,
        outcome.rehomed,
        outcome.realizes_moved,
        outcome.realizes_dropped,
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

/// Plan or apply role/criticality judgment proposals from evidence.
async fn classify_mode(data_dir: &Path, apply: bool) -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    let repo_root = project_root();
    let substrate = Substrate::load(data_dir, &repo_root)
        .with_context(|| "load code substrate for classify; run `moosedev index` first")?;
    let state = match runtime::build_state(data_dir, &ontology_dir()).await {
        Ok(state) => state,
        Err(e) => {
            eprintln!(
                "failed to open MOOSEDev state at {}: {e}\n\
                 Stop the daemon first, for example: kill $(cat {}/moosedev-serve.pid)",
                data_dir.display(),
                data_dir.display()
            );
            return Err(e);
        }
    };

    // Judgments are durable graph writes; classifying from a stale index
    // would attach them to obsolete entities using outdated fan-in/churn.
    if substrate.is_stale() {
        if apply {
            anyhow::bail!(
                "substrate is stale (indexed commit differs from HEAD); run `moosedev index` before `classify --apply`"
            );
        }
        eprintln!(
            "WARNING: substrate is stale (indexed commit differs from HEAD) — \
             this plan reflects an outdated index; run `moosedev index` before applying."
        );
    }

    let plan = graph::plan_classify(&state, &substrate, &repo_root)?;
    report_classify_plan(&plan);

    if !apply {
        println!("dry-run only; re-run with --apply");
        return Ok(());
    }

    let outcome = graph::apply_classify(&state, &plan)?;
    let validation_started = std::time::Instant::now();
    moosedev::canonical::write_through(&state.store, data_dir)?;
    let report = moosedev::validation::validate_project(&state)?;
    println!("\n{}", moosedev::validation::format_report(&report));
    println!(
        "validate: {:.3}s",
        validation_started.elapsed().as_secs_f64()
    );
    if !report.conforms() {
        anyhow::bail!("post-classify validation failed");
    }
    println!(
        "classify applied: {} taxonomy individual(s) seeded, {} judgment(s) proposed in {:.3}s\n\
         Nothing takes effect until ratified — review in the workbench Ratifications page.",
        outcome.taxonomy_created,
        outcome.proposed,
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

/// Print the full-accounting classify report: every population entity lands in
/// exactly one bucket; nothing is silently dropped.
fn report_classify_plan(plan: &graph::ClassifyPlan) {
    println!("classification plan (debt surface ∩ role-bearing kinds)");

    let tally = |judgments: &[graph::PlannedJudgment]| {
        let mut by_rule: std::collections::BTreeMap<String, (usize, usize)> =
            std::collections::BTreeMap::new();
        for judgment in judgments {
            let entry = by_rule.entry(judgment.target_local.clone()).or_default();
            entry.0 += 1;
            if judgment.escalation == "escalated" {
                entry.1 += 1;
            }
        }
        by_rule
    };

    println!("  role judgments: {}", plan.role.len());
    for (target, (count, escalated)) in tally(&plan.role) {
        println!("    {target}: {count} ({escalated} escalated)");
    }
    println!(
        "  criticality judgments (deviations from implicit standard): {}",
        plan.criticality.len()
    );
    for (target, (count, escalated)) in tally(&plan.criticality) {
        println!("    {target}: {count} ({escalated} escalated)");
    }
    println!(
        "  unclassified (honest abstention, no node): {}",
        plan.unclassified.len()
    );
    if !plan.excluded_by_kind.is_empty() {
        let groups: Vec<String> = plan
            .excluded_by_kind
            .iter()
            .map(|(kind, count)| format!("{kind} {count}"))
            .collect();
        println!("  excluded by kind: {}", groups.join(", "));
    }
    println!("  skipped (already judged): {}", plan.skipped_existing);
    if !plan.missing_entities.is_empty() {
        println!(
            "  missing entities (run `moosedev mint --apply`): {}",
            plan.missing_entities.len()
        );
    }
    if plan.churn_missing {
        println!(
            "  churn sidecar: MISSING — core-algorithm rule abstained (run `moosedev index` to build it)"
        );
    }
    let total_nodes = plan.role.len() + plan.criticality.len();
    println!(
        "  projected kg.nq growth: ~{} quads across {} judgment node(s){}",
        plan.projected_quads,
        total_nodes,
        if total_nodes > 500 {
            "  ⚠ over 500 nodes — consider ratifying in batches"
        } else {
            ""
        }
    );
}

/// Print the human-facing dry-run/apply plan summary.
fn report_mint_plan(plan: &graph::MintPlan, components: &[graph::ComponentEntry]) {
    let component_names = components
        .iter()
        .filter_map(|component| {
            component
                .iri
                .as_ref()
                .map(|iri| (iri.as_str(), component.name.as_str()))
        })
        .collect::<std::collections::BTreeMap<_, _>>();

    for planned in &plan.create {
        report_planned_entity("CREATE", planned, &component_names);
    }
    for planned in &plan.update {
        report_planned_entity("UPDATE", planned, &component_names);
    }

    if !plan.collisions.is_empty() {
        println!("collisions:");
        for collision in &plan.collisions {
            println!(
                "  {} kept {} dropped {}",
                collision.normalized_symbol,
                collision.kept_file,
                collision.dropped.join(", ")
            );
        }
    }
    if !plan.unmapped_paths.is_empty() {
        println!("unmapped paths:");
        for path in &plan.unmapped_paths {
            println!("  {path}");
        }
    }
    for rehome in &plan.rehome {
        let basis = match rehome.basis {
            graph::RehomeBasis::PackageMove => "package move",
            graph::RehomeBasis::PathRemap => "--remap",
        };
        let planned = graph::PlannedEntity {
            entry: rehome.entry.clone(),
            iri: Some(rehome.iri.clone()),
            realizes: rehome.realizes.clone(),
        };
        print!(
            "REHOME {} {} {} -> {} [{basis}] {}",
            planned.display_kind(),
            planned.display_name(),
            rehome.old_path.as_deref().unwrap_or("?"),
            rehome.entry.file,
            rehome.iri
        );
        match rehome.realizes.as_deref() {
            Some(iri) => println!(" realizes {}", component_names.get(iri).unwrap_or(&iri)),
            None => println!(),
        }
    }
    if !plan.unresolved_rehomes.is_empty() {
        println!("not re-homed (left orphaned; use --remap OLD=NEW or link_code):");
        for unresolved in &plan.unresolved_rehomes {
            println!("  {} {}", unresolved.old_symbol, unresolved.iri);
            println!("    {}", unresolved.reason);
            if !unresolved.candidates.is_empty() {
                println!("    candidates: {}", unresolved.candidates.join(", "));
            }
        }
    }
    for line in plan.realizes_report() {
        println!("{line}");
    }
    if !plan.orphaned.is_empty() {
        println!("orphaned entities:");
        for (iri, symbol) in &plan.orphaned {
            println!("  {symbol} {iri}");
        }
    }
    if !plan.orphan_links.is_empty() {
        let records = plan
            .orphan_links
            .values()
            .flatten()
            .map(|link| link.other.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        println!(
            "orphaned entities carrying recorded knowledge: {} entities, {} linked nodes \
             (dossiers at the code's current location will not show these):",
            plan.orphan_links.len(),
            records.len()
        );
        for (iri, symbol) in &plan.orphaned {
            let Some(links) = plan.orphan_links.get(iri) else {
                continue;
            };
            println!("  {symbol} {iri}");
            for link in links {
                let predicate = link
                    .predicate
                    .rsplit(['#', '/'])
                    .next()
                    .unwrap_or(&link.predicate);
                println!(
                    "    {predicate} {} {}",
                    link.other,
                    link.label.as_deref().unwrap_or("")
                );
            }
        }
    }

    println!("{}", plan.summary_line());
}

/// Print one planned create/update line, including the component link if present.
fn report_planned_entity(
    action: &str,
    planned: &graph::PlannedEntity,
    component_names: &std::collections::BTreeMap<&str, &str>,
) {
    print!(
        "{} {} {} ({})",
        action,
        planned.display_kind(),
        planned.display_name(),
        planned.entry.file
    );
    if let Some(component_iri) = planned.realizes.as_deref() {
        let name = component_names
            .get(component_iri)
            .copied()
            .unwrap_or(component_iri);
        print!(" -> realizes {name}");
    }
    println!();
}

fn resolve_mode(data_dir: &Path, args: ResolveArgs) -> anyhow::Result<()> {
    let repo_root = project_root();
    let substrate = Substrate::load(data_dir, &repo_root)?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| repo_root.clone());
    let relative_path = resolve_input_path(&repo_root, &cwd, &args.file);
    let pos = Position {
        line: args.line - 1,
        col: args.col - 1,
    };

    let Some(resolution) = substrate.resolve(&relative_path, pos) else {
        eprintln!(
            "no entity at {}:{}:{}",
            args.file.display(),
            args.line,
            args.col
        );
        std::process::exit(1);
    };

    let role = if resolution.is_definition {
        "definition"
    } else {
        "reference"
    };
    let mode = match resolution.mode {
        ResolutionMode::Scip => "scip",
        ResolutionMode::TreeSitter => "tree-sitter",
    };
    println!("symbol:         {}", resolution.symbol);
    println!(
        "display name:   {}",
        resolution.display_name.as_deref().unwrap_or("<none>")
    );
    println!(
        "kind:           {}",
        resolution.kind.as_deref().unwrap_or("<none>")
    );
    println!("role:           {role}");
    println!(
        "local:          {}",
        if resolution.is_local { "yes" } else { "no" }
    );
    println!(
        "range:          {}:{}-{}:{}",
        resolution.range.start.line + 1,
        resolution.range.start.col + 1,
        resolution.range.end.line + 1,
        resolution.range.end.col + 1
    );
    println!("mode:           {mode}");
    println!("indexed commit: {}", substrate.meta().indexed_commit);
    println!("stale:          {}", resolution.stale);
    Ok(())
}

/// Interpret the CLI's `FILE` argument as a path into the substrate.
///
/// A relative argument is relative to the USER'S working directory, which is no
/// longer the same thing as the project root the substrate is indexed against.
/// Passing it through unchanged meant `moosedev resolve main.rs 10:5` from
/// `repo/src` searched an index that only knows `src/main.rs` — something that
/// worked before the root and the cwd were allowed to differ.
fn resolve_input_path(repo_root: &Path, cwd: &Path, file: &Path) -> String {
    let absolute = if file.is_absolute() {
        file.to_path_buf()
    } else {
        cwd.join(file)
    };
    normalize_resolve_path(repo_root, &lexically_normalized(&absolute))
}

/// Resolve `.` and `..` textually, without touching the filesystem — the target
/// need not exist for a resolve to be a well-formed question.
fn lexically_normalized(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn normalize_resolve_path(repo_root: &Path, file: &Path) -> String {
    let normalized_separators = file.to_string_lossy().replace('\\', "/");
    let path = Path::new(&normalized_separators);
    let relative = if path.is_absolute() {
        path.strip_prefix(repo_root).unwrap_or(path)
    } else {
        path
    };

    relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            Component::ParentDir => Some("..".to_string()),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn export_mode(data_dir: &Path, args: ExportArgs) -> anyhow::Result<()> {
    let store_dir = data_dir.join("kg");
    if !store_dir.exists() {
        anyhow::bail!(
            "no MOOSEDev graph store found at {}; start/capture project memory before exporting",
            store_dir.display()
        );
    }
    let store = graph::open_store(data_dir).map_err(|e| {
        anyhow::anyhow!(
            "{e}\nHint: if a MOOSEDev backend is running for this data dir, use the MCP export_graph tool or GET /api/v1/graph/export instead."
        )
    })?;
    let dump = export_graph(&store, args.scope, args.format)?;

    if let Some(path) = args.path {
        std::fs::write(&path, dump.text)
            .map_err(|e| anyhow::anyhow!("write export {}: {e}", path.display()))?;
        eprintln!(
            "exported {} quads from {} to {}",
            dump.quad_count,
            dump.graphs.join(", "),
            path.display()
        );
    } else {
        std::io::stdout()
            .write_all(dump.text.as_bytes())
            .map_err(|e| anyhow::anyhow!("write export to stdout: {e}"))?;
        eprintln!(
            "exported {} quads from {}",
            dump.quad_count,
            dump.graphs.join(", ")
        );
    }

    Ok(())
}

fn import_mode(data_dir: &Path, args: ImportArgs) -> anyhow::Result<()> {
    let store_dir = data_dir.join("kg");
    if !store_dir.exists() {
        anyhow::bail!(
            "no MOOSEDev graph store found at {}; start/capture project memory before importing",
            store_dir.display()
        );
    }
    let text = std::fs::read_to_string(&args.path)
        .map_err(|e| anyhow::anyhow!("read import {}: {e}", args.path.display()))?;
    let store = graph::open_store(data_dir).map_err(|e| {
        anyhow::anyhow!(
            "{e}\nHint: if a MOOSEDev backend is running for this data dir, use the web UI or POST /api/v1/graph/import instead."
        )
    })?;
    let outcome = import_rdf_graph(&store, args.scope, args.format, args.mode, &text)?;
    if outcome.project_changed() {
        // Keep the committed canonical text in step with the store, like every
        // project-graph mutation (Requirement d459cac2).
        moosedev::canonical::write_through(&store, data_dir)?;
    }
    println!(
        "imported {} quad(s), skipped {} existing, removed {} from {}",
        outcome.inserted_quad_count,
        outcome.skipped_existing_count,
        outcome.removed_quad_count,
        outcome.graphs.join(", ")
    );
    Ok(())
}

/// Report whether a backend is running for this data dir and where its web UI is
/// listening — without opening the store. Liveness comes from a socket connect
/// (never RocksDB); the web UI address is read from the published `http.addr`,
/// trusted only while the backend is live so a stale file from a crash is ignored.
async fn status_mode(data_dir: &Path, socket: &Path) -> anyhow::Result<()> {
    let live = runtime::backend_is_live(socket).await;
    println!("socket:  {}", socket.display());
    if !live {
        println!("backend: not running");
        println!("web UI:  not running");
        return Ok(());
    }

    let pidfile = runtime::pidfile_path_for(data_dir);
    let pid = std::fs::read_to_string(&pidfile)
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok());
    match pid {
        Some(pid) => println!("backend: running (pid {pid})"),
        None => println!("backend: running"),
    }

    // Identity-verified: the file alone can be crash-stale, so only report an
    // address a MOOSEDev backend for THIS data dir actually answers on.
    match runtime::verify_http_addr(data_dir).await {
        Some(addr) => println!("web UI:  http://{addr}"),
        None => println!("web UI:  not running (disabled or failed to bind)"),
    }
    Ok(())
}

/// Open the backend's web UI in a browser, auto-spawning a backend if none is
/// live (honoring `MOOSEDEV_NO_AUTOSPAWN`). Socket-only: it never opens the store.
async fn ui_mode(data_dir: &Path, socket: &Path) -> anyhow::Result<()> {
    // Guarantee a live backend, auto-spawning one if needed (honoring
    // MOOSEDEV_NO_AUTOSPAWN). `connect_or_spawn` returns immediately when a
    // backend is already live; we need only the liveness, so the returned relay
    // connection is dropped at the end of this statement. `spawn_http_if_enabled`
    // writes `http.addr` before `serve_unix` binds the socket, so once the socket
    // is connectable the address file is already present.
    runtime::connect_or_spawn(socket, data_dir).await?;

    let Some(addr) = runtime::verify_http_addr(data_dir).await else {
        anyhow::bail!(
            "the MOOSEDev web UI is not available (disabled via MOOSEDEV_NO_HTTP or failed to bind); see {}",
            runtime::serve_log_path_for(data_dir).display()
        );
    };
    let url = format!("http://{addr}");
    println!("opening MOOSEDev web UI at {url}");
    open_browser(&url);
    Ok(())
}

/// Best-effort, dependency-free browser launch. Never fatal: on a headless box
/// (no opener binary, no display) it logs and returns so callers don't crash.
fn open_browser(url: &str) {
    let spawned = {
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("open").arg(url).spawn()
        }
        #[cfg(target_os = "linux")]
        {
            std::process::Command::new("xdg-open").arg(url).spawn()
        }
        #[cfg(target_os = "windows")]
        {
            std::process::Command::new("cmd")
                .args(["/C", "start", "", url])
                .spawn()
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            tracing::warn!("cannot open a browser on this platform; open {url} manually");
            return;
        }
    };
    if let Err(e) = spawned {
        tracing::warn!("could not open a browser for {url}: {e}; open it manually");
    }
}

/// Where the shipped ontologies live, resolved in priority order:
///   1. `MOOSEDEV_ONTOLOGY_DIR` — explicit override (deployments that ship them elsewhere).
///   2. `ontologies/` next to the running binary — the released tarball layout, so a
///      downloaded build works with zero configuration.
///   3. The crate's own `ontologies/` dir — dev / `cargo run`, where the binary lives
///      under `target/` and (2) does not apply.
fn ontology_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("MOOSEDEV_ONTOLOGY_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        // Resolve symlinks (Homebrew's bin/moosedev → libexec/moosedev; the curl
        // installer's ~/.local/bin symlink) so `ontologies/` is found next to the
        // REAL binary, not the symlink's dir.
        .and_then(|exe| std::fs::canonicalize(exe).ok())
        .and_then(|exe| exe.parent().map(|p| p.join("ontologies")))
        .filter(|p| p.is_dir())
    {
        return dir;
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("ontologies")
}

/// Locate the shipped `skills/` dir (agent workflow docs), mirroring
/// [`ontology_dir`]'s exe-relative, symlink-resolved lookup.
fn skills_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("MOOSEDEV_SKILLS_DIR") {
        let dir = PathBuf::from(dir);
        return dir.is_dir().then_some(dir);
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| std::fs::canonicalize(exe).ok())
        .and_then(|exe| exe.parent().map(|p| p.join("skills")))
        .filter(|p| p.is_dir())
    {
        return Some(dir);
    }
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
    crate_dir.is_dir().then_some(crate_dir)
}

/// Where the shipped embedding weights live — the directory that CONTAINS
/// `models/<model>/`, not the model dir itself, so MOOSE picks the subdirectory
/// matching whichever backbone it was compiled with.
///
/// Resolved like [`ontology_dir`]: `MOOSEDEV_MODEL_DIR` override, then the dir
/// holding the running binary (the released tarball layout), then the crate root
/// (a dev checkout that dropped `models/` in place). Returns `None` when no
/// bundle is present, which leaves MOOSE free to fall back to its own lookup.
fn model_root_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("MOOSEDEV_MODEL_DIR") {
        let dir = PathBuf::from(dir);
        return dir.is_dir().then_some(dir);
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        // Same symlink resolution as `ontology_dir` — and MOOSE's own model
        // lookup has historically resolved against the LINK's directory on
        // macOS, which is exactly what leaves a bundled model unfound.
        .and_then(|exe| std::fs::canonicalize(exe).ok())
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
        .filter(|dir| dir.join("models").is_dir())
    {
        return Some(dir);
    }
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    crate_dir.join("models").is_dir().then_some(crate_dir)
}

/// `moosedev skills` — print the resolved `skills/` dir and the workflow docs it
/// holds, with absolute paths a user can hand straight to their coding agent.
fn skills_mode() -> anyhow::Result<()> {
    let Some(dir) = skills_dir() else {
        anyhow::bail!(
            "no skills/ dir found next to the binary (set MOOSEDEV_SKILLS_DIR to override)"
        );
    };
    println!("MOOSEDev skills: {}", dir.display());
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .map_err(|e| anyhow::anyhow!("read {}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.file_name()))
        .filter(|n| n.to_string_lossy().ends_with(".md"))
        .collect();
    names.sort();
    for name in &names {
        println!("  {}", dir.join(name).display());
    }
    let bootstrap = dir.join("bootstrap-existing-codebase.md");
    if bootstrap.is_file() {
        println!(
            "\nWith the moosedev MCP attached, point your coding agent at one, e.g.:\n  \"Follow {} to bootstrap this repo's project memory.\"",
            bootstrap.display()
        );
    }
    Ok(())
}

/// Is `bin` reachable on `PATH`?
fn is_on_path(bin: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file())
}

/// Resolve the command MCP clients should spawn for the `moosedev` server, plus
/// an optional PATH advisory. Prefer a bare `moosedev` on `PATH` (upgrade-stable
/// — the install channels put it there) so a version bump does not strand a
/// stale absolute path in the generated config; otherwise fall back to this
/// executable's absolute path and warn. `--binary` forces an explicit path.
fn resolve_init_command(binary: Option<PathBuf>) -> anyhow::Result<(String, Option<String>)> {
    if let Some(path) = binary {
        let abs = std::fs::canonicalize(&path).unwrap_or(path);
        return Ok((abs.to_string_lossy().into_owned(), None));
    }
    if is_on_path("moosedev") {
        return Ok(("moosedev".to_string(), None));
    }
    let exe = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("resolve current executable for the MCP command: {e}"))?;
    let bindir = exe
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let note = format!(
        "`moosedev` is not on your PATH, so .mcp.json uses an absolute path. Add {bindir} to PATH so the config survives upgrades (or re-run `moosedev init` with it on PATH)."
    );
    Ok((exe.to_string_lossy().into_owned(), Some(note)))
}

fn init_mode(args: InitArgs) -> anyhow::Result<()> {
    let target_dir = args.target_dir.unwrap_or_else(|| PathBuf::from("."));
    let data_dir = args.data_dir.unwrap_or_else(|| ".moosedev".to_string());
    let server_mode = if args.stdio {
        init::ServerMode::Stdio
    } else {
        init::ServerMode::Connect
    };
    let (command, path_note) = resolve_init_command(args.binary)?;

    let opts = init::InitOptions {
        target_dir,
        command,
        data_dir,
        server_mode,
        force: args.force,
        codex: args.codex,
        opencode: args.opencode,
        zed: args.zed,
        vscode: args.vscode,
        claude_hooks: args.claude_hooks,
    };
    let report = init::init_project(&opts)?;
    print_init_report(&opts, &report, path_note.as_deref());
    Ok(())
}

/// Print the human-facing summary of an `init` run. `init` is a one-shot terminal
/// command (never the MCP stdio channel), so stdout is the right sink here.
fn print_init_report(opts: &init::InitOptions, report: &init::InitReport, path_note: Option<&str>) {
    println!(
        "Initialized MOOSEDev memory in {}",
        opts.target_dir.display()
    );
    for entry in &report.entries {
        let verb = match entry.outcome {
            init::Outcome::Created => "create",
            init::Outcome::Merged => "update",
            init::Outcome::Skipped => "keep  ",
        };
        println!("  {verb}  {}", entry.path.display());
    }
    if let Some(note) = path_note {
        println!("\nnote: {note}");
    }
    for note in &report.notes {
        println!("note: {note}");
    }
    // Last and visually distinct: these are the things `init` could NOT do, and
    // each leaves the setup quietly incomplete until the user acts.
    if !report.actions.is_empty() {
        println!("\nAction required:");
        for action in &report.actions {
            println!("  ! {action}");
        }
    }
    println!("\nNext steps:");
    println!("  1. Reload MCP servers in your client (restart Claude Code, or /mcp reconnect).");
    println!(
        "  2. Seed project memory: run MOOSEDev's bootstrap skill (skills/bootstrap-existing-codebase.md)."
    );
    println!(
        "  3. Commit {}/kg.nq and .gitattributes to version your project's memory with the code.",
        opts.data_dir.trim_end_matches('/')
    );
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_serve_defaults_to_no_socket_and_no_open() {
        assert!(matches!(
            parse_mode(&argv(&["--serve"])).unwrap(),
            Mode::Serve {
                socket: None,
                open: false
            }
        ));
    }

    #[test]
    fn parse_serve_accepts_open_flag_and_socket_in_any_order() {
        for args in [
            ["--serve", "/tmp/m.sock", "--open"],
            ["--serve", "--open", "/tmp/m.sock"],
        ] {
            match parse_mode(&argv(&args)).unwrap() {
                Mode::Serve { socket, open } => {
                    assert!(open, "--open must be recognized regardless of position");
                    assert_eq!(socket, Some(PathBuf::from("/tmp/m.sock")));
                }
                _ => panic!("expected --serve mode for {args:?}"),
            }
        }
    }

    #[test]
    fn parse_serve_rejects_unknown_flag() {
        assert!(parse_mode(&argv(&["--serve", "--nope"])).is_err());
    }

    #[test]
    fn parse_status_and_ui_modes() {
        assert!(matches!(
            parse_mode(&argv(&["--status"])).unwrap(),
            Mode::Status(None)
        ));
        assert!(matches!(
            parse_mode(&argv(&["ui"])).unwrap(),
            Mode::Ui(None)
        ));
        assert!(matches!(
            parse_mode(&argv(&["ui", "/tmp/m.sock"])).unwrap(),
            Mode::Ui(Some(_))
        ));
    }

    #[test]
    fn parse_lsp_accepts_no_args() {
        assert!(matches!(parse_mode(&argv(&["lsp"])).unwrap(), Mode::Lsp));
        assert!(parse_mode(&argv(&["lsp", "extra"])).is_err());
    }

    #[test]
    fn parse_merge_kg_takes_three_paths_and_an_optional_pathname() {
        let Mode::MergeKg(args) = parse_mode(&argv(&["merge-kg", "O", "A", "B"])).unwrap() else {
            panic!("expected merge-kg");
        };
        assert_eq!(
            (args.base, args.ours, args.theirs, args.path),
            ("O".into(), "A".into(), "B".into(), None)
        );
        let Mode::MergeKg(args) =
            parse_mode(&argv(&["merge-kg", "O", "A", "B", ".moosedev/kg.nq"])).unwrap()
        else {
            panic!("expected merge-kg");
        };
        assert_eq!(args.path.as_deref(), Some(".moosedev/kg.nq"));
        assert!(parse_mode(&argv(&["merge-kg", "O", "A"])).is_err());
        assert!(parse_mode(&argv(&["merge-kg", "O", "A", "B", "P", "extra"])).is_err());
    }

    #[test]
    fn parse_import_requires_path_and_accepts_options() {
        assert!(parse_mode(&argv(&["import"])).is_err());

        match parse_mode(&argv(&[
            "import",
            "backup.nq",
            "--format",
            "nq",
            "--graph=all",
            "--mode",
            "replace",
        ]))
        .unwrap()
        {
            Mode::Import(args) => {
                assert_eq!(args.path, PathBuf::from("backup.nq"));
                assert_eq!(args.format, ImportFormat::NQuads);
                assert_eq!(args.scope, ExportScope::All);
                assert_eq!(args.mode, ImportMode::Replace);
            }
            _ => panic!("expected import mode"),
        }
    }

    #[test]
    fn parse_index_accepts_no_args_and_rejects_extras() {
        assert!(matches!(
            parse_mode(&argv(&["index"])).unwrap(),
            Mode::Index
        ));
        assert!(parse_mode(&argv(&["index", "extra"])).is_err());
    }

    #[test]
    fn parse_mint_accepts_optional_apply_and_rejects_extras() {
        assert!(matches!(
            parse_mode(&argv(&["mint"])).unwrap(),
            Mode::Mint { apply: false, ref remaps } if remaps.is_empty()
        ));
        assert!(matches!(
            parse_mode(&argv(&["mint", "--apply"])).unwrap(),
            Mode::Mint { apply: true, .. }
        ));
        assert!(parse_mode(&argv(&["mint", "extra"])).is_err());
        match parse_mode(&argv(&[
            "mint",
            "--remap",
            "src/rdf/=crates/rdf/src/rdf/",
            "--remap=src/ai=crates/ai/src/ai",
        ]))
        .unwrap()
        {
            Mode::Mint { apply, remaps } => {
                assert!(!apply);
                assert_eq!(
                    remaps[0].apply("src/rdf/x.rs").as_deref(),
                    Some("crates/rdf/src/rdf/x.rs")
                );
                assert_eq!(
                    remaps[1].apply("src/ai/y.rs").as_deref(),
                    Some("crates/ai/src/ai/y.rs")
                );
            }
            _ => panic!("expected mint mode"),
        }
        assert!(parse_mode(&argv(&["mint", "--remap"])).is_err());
        assert!(parse_mode(&argv(&["mint", "--remap", "no-equals"])).is_err());
    }

    #[test]
    fn parse_resolve_accepts_line_col_pair() {
        match parse_mode(&argv(&["resolve", "src/main.rs", "144:4"])).unwrap() {
            Mode::Resolve(args) => {
                assert_eq!(args.file, PathBuf::from("src/main.rs"));
                assert_eq!(args.line, 144);
                assert_eq!(args.col, 4);
            }
            _ => panic!("expected resolve mode"),
        }
    }

    #[test]
    fn parse_resolve_accepts_split_line_col() {
        match parse_mode(&argv(&["resolve", "src/main.rs", "144", "4"])).unwrap() {
            Mode::Resolve(args) => {
                assert_eq!(args.file, PathBuf::from("src/main.rs"));
                assert_eq!(args.line, 144);
                assert_eq!(args.col, 4);
            }
            _ => panic!("expected resolve mode"),
        }
    }

    #[test]
    fn parse_resolve_rejects_zero_and_garbage() {
        assert!(parse_mode(&argv(&["resolve", "src/main.rs", "0:4"])).is_err());
        assert!(parse_mode(&argv(&["resolve", "src/main.rs", "144:0"])).is_err());
        assert!(parse_mode(&argv(&["resolve", "src/main.rs", "abc:4"])).is_err());
        assert!(parse_mode(&argv(&["resolve", "src/main.rs", "144", "garbage"])).is_err());
    }

    #[test]
    fn normalize_resolve_path_accepts_debug_cli_path_forms() {
        let repo_root = std::env::current_dir().unwrap();
        let cases = [
            PathBuf::from("./src/runtime.rs"),
            repo_root.join("src/runtime.rs"),
            PathBuf::from("src\\runtime.rs"),
        ];

        for path in cases {
            assert_eq!(normalize_resolve_path(&repo_root, &path), "src/runtime.rs");
        }
    }

    #[test]
    fn dotenv_loads_missing_values_without_overriding_existing_env() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        let dir = std::env::temp_dir().join(format!("moosedev-dotenv-test-{}", std::process::id()));
        let dotenv = dir.join(".env");
        let missing_key = "MOOSEDEV_DOTENV_TEST_MISSING";
        let existing_key = "MOOSEDEV_DOTENV_TEST_EXISTING";

        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dotenv dir");
        std::fs::write(
            &dotenv,
            format!("{missing_key}=from-file\n{existing_key}=from-file\n"),
        )
        .expect("write temp dotenv");

        std::env::remove_var(missing_key);
        std::env::set_var(existing_key, "from-env");

        assert!(load_dotenv_file(&dotenv).expect("load dotenv"));
        assert_eq!(std::env::var(missing_key).as_deref(), Ok("from-file"));
        assert_eq!(std::env::var(existing_key).as_deref(), Ok("from-env"));

        std::env::remove_var(missing_key);
        std::env::remove_var(existing_key);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `bootstrap` resolves its ontology dir at parse time, so `parse_mode` must run
    /// AFTER `.env` loading (as in `main`) for a `.env`-only override to apply.
    #[test]
    fn bootstrap_parse_sees_ontology_dir_from_dotenv() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        let dir =
            std::env::temp_dir().join(format!("moosedev-bootstrap-dotenv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dotenv = dir.join(".env");
        std::fs::write(&dotenv, "MOOSEDEV_ONTOLOGY_DIR=/from/dotenv/onto\n").unwrap();
        let saved = std::env::var("MOOSEDEV_ONTOLOGY_DIR").ok();
        std::env::remove_var("MOOSEDEV_ONTOLOGY_DIR");

        assert!(load_dotenv_file(&dotenv).unwrap());
        let mode = parse_mode(&argv(&["bootstrap", "--temporal"])).unwrap();
        match saved {
            Some(v) => std::env::set_var("MOOSEDEV_ONTOLOGY_DIR", v),
            None => std::env::remove_var("MOOSEDEV_ONTOLOGY_DIR"),
        }
        let _ = std::fs::remove_dir_all(&dir);
        let Mode::Bootstrap(args) = mode else {
            panic!("expected bootstrap");
        };
        assert_eq!(args.ontology_dir, PathBuf::from("/from/dotenv/onto"));
    }

    /// Fresh, empty scratch directory for one test (unique per test AND per
    /// process — every test in this binary shares a pid).
    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "moosedev-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    /// The regression this whole change exists for: gating the walk on
    /// `Cargo.toml` meant a Python project's `.env` was never even a candidate,
    /// so every documented key silently did nothing.
    #[test]
    fn dotenv_candidates_find_non_rust_project_roots() {
        for marker in ["pyproject.toml", "package.json", "setup.py", ".git"] {
            let root = scratch_dir("dotenv-nonrust");
            std::fs::write(root.join(marker), "").expect("write marker");

            let candidates = repo_dotenv_candidates_from(&root);
            assert_eq!(
                candidates.first(),
                Some(&root.join(".env")),
                "{marker} should mark a project root"
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn dotenv_candidates_walk_up_to_the_project_root_nearest_first() {
        let root = scratch_dir("dotenv-nested");
        let nested = root.join("src").join("deep");
        std::fs::create_dir_all(&nested).expect("create nested dirs");
        std::fs::write(root.join("pyproject.toml"), "").expect("write marker");

        let candidates = repo_dotenv_candidates_from(&nested);
        let repo_local: Vec<&PathBuf> = candidates
            .iter()
            .filter(|path| path.starts_with(&root))
            .collect();
        assert_eq!(
            repo_local,
            vec![
                &nested.join(".env"),
                &root.join("src").join(".env"),
                &root.join(".env"),
            ],
            "nearest first, stopping at the project root"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Without this bound, one stray `~/.env` would silently configure every
    /// unrelated run on the machine.
    #[test]
    fn dotenv_candidates_do_not_escape_a_markerless_directory() {
        let root = scratch_dir("dotenv-markerless");
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).expect("create nested dirs");

        let candidates = repo_dotenv_candidates_from(&nested);
        assert_eq!(
            candidates,
            vec![nested.join(".env")],
            "no project root above: consider only the start dir"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A dev build must never reach MOOSEDev's own `.env` from inside someone
    /// else's project: that would hand it MOOSEDev's data dir and LLM
    /// credentials and point it at the wrong store. Inside the MOOSEDev repo the
    /// ordinary walk finds that file anyway, so the old `CARGO_MANIFEST_DIR`
    /// fallback only ever fired where it was wrong.
    #[test]
    fn dotenv_candidates_never_escape_to_the_build_time_manifest_dir() {
        let manifest_env = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".env");

        // Another project, with and without a `.env` of its own.
        let other = scratch_dir("dotenv-other-project");
        std::fs::write(other.join("pyproject.toml"), "").expect("write marker");
        assert_eq!(
            repo_dotenv_candidates_from(&other),
            vec![other.join(".env")]
        );
        assert!(!repo_dotenv_candidates_from(&other).contains(&manifest_env));

        // A bare directory with no project markers at all.
        let bare = scratch_dir("dotenv-bare");
        assert!(!repo_dotenv_candidates_from(&bare).contains(&manifest_env));

        // Inside the MOOSEDev repo the normal walk still finds its `.env`.
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(
            repo_dotenv_candidates_from(&manifest_dir),
            vec![manifest_env],
            "the crate dir is its own project root"
        );

        let _ = std::fs::remove_dir_all(&other);
        let _ = std::fs::remove_dir_all(&bare);
    }

    /// `MOOSEDEV_DATA_DIR=.moosedev` in a project-root `.env` names THAT
    /// project's store. Left relative it resolves against the process cwd, so a
    /// run from `project/src` would quietly create a second store there.
    #[test]
    fn dotenv_relative_paths_anchor_to_the_env_file_not_the_cwd() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        let root = scratch_dir("dotenv-anchor");
        let dotenv = root.join(".env");
        let key = "MOOSEDEV_DATA_DIR";

        std::fs::write(&dotenv, format!("{key}=.moosedev\n")).expect("write .env");
        std::env::remove_var(key);
        let before = vec![(key, None)];
        assert!(load_dotenv_file(&dotenv).expect("load"));
        anchor_dotenv_paths(&dotenv, &before);
        assert_eq!(
            std::env::var(key).ok().map(PathBuf::from),
            Some(root.join(".moosedev")),
            "relative value must anchor to the .env's own directory"
        );

        // An absolute value is already unambiguous and is left alone.
        std::env::set_var(key, "/tmp/explicit-store");
        let before = vec![(key, Some("/tmp/explicit-store".to_string()))];
        anchor_dotenv_paths(&dotenv, &before);
        assert_eq!(std::env::var(key).as_deref(), Ok("/tmp/explicit-store"));

        // A value the caller set explicitly outranks the file (AD 510c5585) and
        // must survive verbatim, relative or not.
        std::env::set_var(key, "shell-relative");
        let before = vec![(key, Some("shell-relative".to_string()))];
        anchor_dotenv_paths(&dotenv, &before);
        assert_eq!(std::env::var(key).as_deref(), Ok("shell-relative"));

        std::env::remove_var(key);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A nearer `.env` with no MOOSEDev keys must not shadow the project-root one
    /// that has them. Stopping at the first file that merely existed meant an
    /// application's own `project/src/.env` hid `MOOSEDEV_DATA_DIR`, so the run
    /// fell through to the default and used a different store than the same
    /// command one directory up.
    #[test]
    fn dotenv_layers_so_an_unrelated_nearer_file_cannot_shadow_the_root() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        let root = scratch_dir("dotenv-layered");
        let nested = root.join("src");
        std::fs::create_dir_all(&nested).expect("create nested");
        std::fs::write(root.join(".git"), "").expect("root marker");
        std::fs::write(
            root.join(".env"),
            "MOOSEDEV_DATA_DIR=root-store\nA=from-root\n",
        )
        .expect("root .env");
        std::fs::write(nested.join(".env"), "A=from-nested\n").expect("nested .env");

        for key in ["MOOSEDEV_DATA_DIR", "A"] {
            std::env::remove_var(key);
        }
        for candidate in repo_dotenv_candidates_from(&nested) {
            let before: Vec<(&str, Option<String>)> = DOTENV_PATH_KEYS
                .iter()
                .map(|k| (*k, std::env::var(k).ok()))
                .collect();
            if load_dotenv_file(&candidate).expect("load") {
                anchor_dotenv_paths(&candidate, &before);
            }
        }

        // Nearest wins per key…
        assert_eq!(std::env::var("A").as_deref(), Ok("from-nested"));
        // …while the root still supplies the key it alone declares, anchored to
        // the root rather than to the directory the process started in.
        assert_eq!(
            std::env::var("MOOSEDEV_DATA_DIR").ok().map(PathBuf::from),
            Some(root.join("root-store"))
        );

        for key in ["MOOSEDEV_DATA_DIR", "A"] {
            std::env::remove_var(key);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A relative FILE argument is relative to the USER'S cwd, which is no longer
    /// the project root the substrate is indexed against. `moosedev resolve
    /// main.rs 10:5` from `repo/src` must still mean `src/main.rs`.
    #[test]
    fn resolve_input_rebases_cwd_relative_paths_onto_the_project_root() {
        let root = Path::new("/repo");
        let cwd = Path::new("/repo/src");

        assert_eq!(
            resolve_input_path(root, cwd, Path::new("main.rs")),
            "src/main.rs"
        );
        assert_eq!(
            resolve_input_path(root, cwd, Path::new("./main.rs")),
            "src/main.rs"
        );
        // `..` is resolved lexically, without requiring the file to exist.
        assert_eq!(
            resolve_input_path(root, cwd, Path::new("../README.md")),
            "README.md"
        );
        assert_eq!(
            resolve_input_path(root, cwd, Path::new("../src/graph/mod.rs")),
            "src/graph/mod.rs"
        );
        // An absolute argument is already unambiguous.
        assert_eq!(
            resolve_input_path(root, cwd, Path::new("/repo/src/lib.rs")),
            "src/lib.rs"
        );
        // Run from the root itself, a relative path is unchanged.
        assert_eq!(
            resolve_input_path(root, root, Path::new("src/main.rs")),
            "src/main.rs"
        );
    }

    #[test]
    fn ontology_dir_resolves_override_then_exe_relative_then_crate() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        let key = "MOOSEDEV_ONTOLOGY_DIR";

        // 1. Explicit override wins.
        std::env::set_var(key, "/custom/onto");
        assert_eq!(ontology_dir(), PathBuf::from("/custom/onto"));
        std::env::remove_var(key);

        // 2. With no override, an `ontologies/` dir next to the binary is used.
        let exe_dir = std::env::current_exe()
            .expect("current_exe")
            .parent()
            .expect("exe has parent")
            .to_path_buf();
        let marker = exe_dir.join("ontologies");
        let created = !marker.exists();
        if created {
            std::fs::create_dir(&marker).expect("create exe-relative ontologies marker");
        }
        assert_eq!(ontology_dir(), marker);

        // 3. Without an exe-relative dir, fall back to the crate's own `ontologies/`.
        if created {
            std::fs::remove_dir(&marker).expect("remove marker");
            assert_eq!(
                ontology_dir(),
                Path::new(env!("CARGO_MANIFEST_DIR")).join("ontologies")
            );
        }
    }

    #[test]
    fn model_root_dir_resolves_override_then_exe_relative_then_none() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        let key = "MOOSEDEV_MODEL_DIR";

        // 1. Explicit override wins — but only when it actually exists, so a
        //    stale env var can't mask the bundled copy with a dead path.
        let tmp = std::env::temp_dir();
        std::env::set_var(key, &tmp);
        assert_eq!(model_root_dir(), Some(tmp));
        std::env::set_var(key, "/nope/not/a/dir");
        assert_eq!(model_root_dir(), None);
        std::env::remove_var(key);

        // 2. With no override, the dir holding the binary is used when it has a
        //    `models/` bundle. Note this returns the PARENT of `models/`: MOOSE
        //    joins its own `models/<backbone>` subdir onto it.
        let exe_dir = std::env::current_exe()
            .expect("current_exe")
            .canonicalize()
            .expect("canonicalize exe")
            .parent()
            .expect("exe has parent")
            .to_path_buf();
        let marker = exe_dir.join("models");
        let created = !marker.exists();
        if created {
            std::fs::create_dir(&marker).expect("create exe-relative models marker");
        }
        assert_eq!(model_root_dir(), Some(exe_dir));

        // 3. With no bundle anywhere, resolve to nothing and let MOOSE decide
        //    (its own lookup, then the Hugging Face hub).
        if created {
            std::fs::remove_dir(&marker).expect("remove marker");
            let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let expected = crate_dir.join("models").is_dir().then_some(crate_dir);
            assert_eq!(model_root_dir(), expected);
        }
    }

    #[test]
    fn export_mode_rejects_missing_store_without_creating_one() {
        let dir = std::env::temp_dir().join(format!(
            "moosedev-export-missing-store-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let err = export_mode(
            &dir,
            ExportArgs {
                path: None,
                format: ExportFormat::NQuads,
                scope: ExportScope::Project,
            },
        )
        .expect_err("missing store should reject export");

        assert!(
            err.to_string().contains("no MOOSEDev graph store found"),
            "error should explain the missing store: {err}"
        );
        assert!(
            !dir.join("kg").exists(),
            "export must not create a new empty store"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_mode_rejects_missing_store_without_creating_one() {
        let dir = std::env::temp_dir().join(format!(
            "moosedev-import-missing-store-test-{}",
            std::process::id()
        ));
        let input = dir.with_extension("ttl");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&input);
        std::fs::write(
            &input,
            r#"<https://example.test/s> <http://www.w3.org/2000/01/rdf-schema#label> "x" ."#,
        )
        .expect("write import fixture");

        let err = import_mode(
            &dir,
            ImportArgs {
                path: input.clone(),
                format: ImportFormat::Turtle,
                scope: ExportScope::Project,
                mode: ImportMode::Patch,
            },
        )
        .expect_err("missing store should reject import");

        assert!(
            err.to_string().contains("no MOOSEDev graph store found"),
            "error should explain the missing store: {err}"
        );
        assert!(
            !dir.join("kg").exists(),
            "import must not create a new empty store"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&input);
    }
}
