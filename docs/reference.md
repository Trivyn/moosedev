# MOOSEDev Reference

This page collects operational details that are useful after the
[quickstart](quickstart.md). For installation and source-build instructions, see
[Installing MOOSEDev](install.md).

## MCP tools

MOOSEDev exposes the following tools over MCP. Knowledge writes are typed and
validated against the loaded ontology. Read tools query the graph instead of
dumping project history into the model context.

### Recall and reasoning

| Tool | Purpose |
| --- | --- |
| `get_relevant_context` | Retrieve current project knowledge by topic, or omit the topic for a broad inventory. History is opt-in: a Rationale that only explains retired records is left out unless `include_history` is set. |
| `query` | Ask one focused natural-language question and receive an answer with a symbolic reasoning trace. Answers name properties by their ontology labels. A question the graph cannot answer as asked gets a clarifying question or a refusal instead of a guess, and a question that runs longer than 120 seconds is stopped with a timeout error; ask a narrower one. |
| `sparql` | Run a read-only SPARQL query. `SELECT` and `ASK` return JSON; `CONSTRUCT` and `DESCRIBE` return N-Triples. The default graph is the union of the project, provenance, ontology and shape graphs. Name a graph with `GRAPH <iri> { … }` or range over them with `GRAPH ?g { … }`, because `FROM`, `FROM NAMED`, `SERVICE` and updates are rejected. The tool description lists each ontology's term namespace, so prefixes can be copied rather than written from memory. Results stop at 1000 rows (marked `truncated`) and 10 seconds. An empty result from a query that uses unknown terms comes with a note suggesting the terms in use. |
| `get_entity_dossier` | Retrieve the decisions, constraints, lessons, judgments, and observations that govern one code entity. Directly linked records carry their complete claims; component records (linked by `concerns` or `constrains`) are listed by title. Components come from the file's path, most specific first: rules on a directory or whole-project component reach every file inside it. Retired components are not listed. |
| `get_provenance` | Find which agent recorded an item and when. |

For ordinary recall, start with `get_relevant_context`, move to `query` when
relationships need synthesis, and use `sparql` for exact or exhaustive reads.

### Capture and lifecycle

| Tool | Purpose |
| --- | --- |
| `record_important_decision` | Record a typed decision, lesson, constraint, pattern, anti-pattern, or requirement. With an `idempotency_key`, the call is safe to retry; see [Retrying an interrupted capture](#retrying-an-interrupted-capture). |
| `supersede_decision` | Replace a record while preserving the prior version and the rationale for the change. |
| `retract_decision` | Deprecate a record that no longer applies and has no replacement. |
| `relate` | Add an ontology-legal relationship between existing records. `supersedes` is accepted only from a `proposed` record and `isSupersededBy` never; use `supersede_decision` to replace a record. |
| `unrelate` | Remove one asserted relationship between two records, and its stored inverse. Idempotent. Lifecycle (`supersedes`, `hasRationale`, and their inverses), judgment (`playsRole`, `hasCriticality`) and `realizes` edges are refused. |
| `link_code` | Link a record to a code entity by source position or stable symbol. |
| `declare_component_paths` | Map repository paths to an existing system component. |
| `remove_component_paths` | Remove path coverage from a system component, e.g. the old paths after its files move. |
| `retire_component` | Retire a system component. With `into`, merge it into another: its `concerns`/`constrains`/`realizes` links and paths move there and the other component supersedes it, which widens each moved Constraint to all of that component's files, and that component's own Constraints to the moved paths. Without `into`, deprecate it, which stops its Constraints being delivered. `dry_run: true` reports the affected Constraints, writes nothing, and returns a `review_token`. Pass the token in the real call to apply only the impact that was reviewed: if the components, their links, paths or affected Constraints changed since, nothing is written and the reply starts with `CONFLICT`. Not reversible through a tool. |
| `rename_component` | Rename a system component in place, keeping its IRI and links. Refused if another current component has the name. With `expected_name`, a component that no longer has that name is left alone and the reply starts with `CONFLICT`. |

#### Retrying an interrupted capture

A client that stops before it reads the reply cannot tell whether
`record_important_decision` wrote its record. Send an `idempotency_key` (any
string of up to 200 characters that is unique in the project, such as a UUID)
and repeat the identical request with the same key:

- The first request creates the record. A repeat writes nothing new and returns
  the original IRI with its current links and status, including after a restart,
  from another session, or when both arrive at once.
- A different request with a used key is refused, and the reply starts with
  `CONFLICT`. `author` and `timestamp` are compared only when they are supplied.
- Requests without a key always create a record. Similar titles are never merged.

The key and a hash of the request are stored on the record in
`.moosedev/kg.nq`. They keep working in a clone of the repository, and anyone
who can read the repository can read them, so do not put secrets in a key. If two
Git branches use the same key and are merged, the graph holds two records with
it, and a repeat is refused with a `CONFLICT` that names both.

Use supersession or retraction to correct the graph. Do not create silent
duplicates or delete historical knowledge.

### Alignment, policy, and review

| Tool | Purpose |
| --- | --- |
| `align_concepts` | Align a new term to the best matching ontology class, with the deciding sensor and rationale. |
| `suggest_mappings` | Return ranked ontology-class candidates for human review. |
| `suggest_links` | Suggest ontology-legal relationships between records. Suggestions are not written automatically. |
| `evaluate_policy` | Evaluate a host event through the shared symbolic push, gate, and capture policy. An `entity_touched` push accepts `max_bytes`: the first entity section is always whole, and a later section that does not fit is shortened, never omitted, to its direct records with their claims and its component's accepted Constraint titles; a closing line names the shortened entities. Because that core always renders, the result can exceed the bound, so hosts with a hard cap cut at a line boundary and append an explicit truncation notice. |
| `capture_decision_point` | Create a grounded proposed decision and queue its code links for review. |
| `pending_ratifications` | List proposed records and links waiting for human review. |
| `validate_against_architecture` | Validate recorded knowledge against the architecture SHACL shapes. Also reports a record retired by a `supersedes` edge whose status was never flipped (a pending proposed supersession is exempt), and warns, without failing, about component paths that match no file (retired components are skipped). |

### Operations

| Tool | Purpose |
| --- | --- |
| `export_graph` | Export RDF from the live store as N-Quads, N-Triples, or Turtle. |
| `ping` | Check MCP transport health. |

## Server modes

### Generated configuration

The recommended setup is:

```sh
cd /path/to/project
moosedev init
```

`init` creates a project MCP entry in shared `--connect` mode. It can also add
Codex, Zed, VS Code, OpenCode, and Claude Code integrations. Run
`moosedev --help` for the current flags. Repeated runs merge safely; `--force` replaces
existing MOOSEDev entries, and `--stdio` selects the single-client mode.

### Manual stdio configuration

For one client, configure the executable as a plain stdio MCP server:

```json
{
  "mcpServers": {
    "moosedev": {
      "command": "/absolute/path/to/moosedev",
      "args": [],
      "env": {
        "MOOSEDEV_DATA_DIR": "/path/to/project/.moosedev"
      }
    }
  }
}
```

The process opens the project store directly. Because the RocksDB-backed store
has one writer, a second direct process cannot open the same data directory.

### Shared daemon

Use one backend when several agents, editors, or terminals need the same graph:

```sh
MOOSEDEV_DATA_DIR=/path/to/project/.moosedev moosedev --serve
```

Configure each MCP client as a lightweight proxy:

```json
{
  "mcpServers": {
    "moosedev": {
      "command": "/absolute/path/to/moosedev",
      "args": ["--connect"],
      "env": {
        "MOOSEDEV_DATA_DIR": "/path/to/project/.moosedev"
      }
    }
  }
}
```

`--serve` and every `--connect` process must resolve the same
`MOOSEDEV_DATA_DIR`, or an explicitly shared `MOOSEDEV_SOCKET`. The default
socket is `<MOOSEDEV_DATA_DIR>/moosedev.sock`. A `--connect` process starts a
detached backend when none is listening unless `MOOSEDEV_NO_AUTOSPAWN=1` is
set.

The daemon also hosts the Knowledge-LSP and, by default, a web workbench on an
ephemeral loopback port. Use `moosedev --status` to inspect the backend or
`moosedev ui` to open the workbench. `moosedev --serve --open` starts the daemon
and opens the workbench when ready. A workbench chat turn that runs longer than
120 seconds is stopped with HTTP 504; ask a narrower question.

## Code indexing

The code layer supports Rust, TypeScript, and Python through SCIP producers. A
Python project without a manifest is still indexed when a directory at the
repository root holds `__init__.py`.
Build the substrate, preview graph changes, then apply the ones you want:

```sh
moosedev index
moosedev mint
moosedev mint --apply
moosedev classify
moosedev classify --apply
```

`mint` creates durable code entities. `classify` creates role and criticality
proposals, which do not affect authoritative dossiers or debt metrics until a
human ratifies them in the workbench. Both commands are dry runs unless
`--apply` is present. They open the single-writer store even in dry-run mode, so
stop the shared daemon before running them.

When code moves, `mint` keeps its entities and the records linked to them. An
entity whose definition moved into another crate or package, under a different
directory prefix, is re-homed in place: same entity, new path and symbol. When a
move also changed the symbol's module path, name the move explicitly:

```sh
moosedev mint --remap src/rdf/=crates/rdf/src/
```

`--remap` can be repeated. `mint` never guesses: an entity with more than one
possible successor is listed under "not re-homed". Entities whose code is gone
are listed as orphaned, and the ones that records still point at are listed with
those records, so they can be relinked with `link_code`.

Each code entity is linked to the component that covers its file. When
component coverage changes (a path moves to another component, a more specific
component is declared, a component is retired), `mint` re-points each entity's
link to the component that covers its file now, and drops links that no
current component covers. A hand-set link that disagrees with path coverage is
replaced the same way. The dry run lists every change, grouped by old and new
component.

Run `moosedev index` after significant source changes. `moosedev init` can
install a post-commit refresh hook. To debug position resolution, use 1-based
line numbers and UTF-8 byte columns:

```sh
moosedev resolve path/to/file.rs 42:9
```

Editor clients connect with `moosedev lsp`. Setup instructions are available
for [Zed](../clients/zed/README.md), [Neovim](../clients/nvim/README.md),
[VS Code](../clients/vscode/README.md), and
[Emacs](../clients/emacs/README.md).

## Bootstrap workflows

A new graph contains no project-specific knowledge. MOOSEDev provides two ways
to seed it.

### Snapshot bootstrap

The snapshot workflow surveys the current codebase and records its architecture,
decisions, constraints, lessons, and patterns as typed, linked knowledge.
`moosedev init` installs the workflow as an agent skill. Ask your coding agent to
"bootstrap this repo's memory into MOOSEDev." Run `moosedev skills` to locate
the shipped workflow documents.

### Temporal bootstrap

Temporal bootstrap walks Git history from oldest to newest and invokes a coding
agent once for each decision-bearing commit. Captures receive the commit's real
date and author, while mechanical commits are filtered out.

```sh
# Preview triage without invoking agents.
moosedev bootstrap --temporal --repo . --dry-run

# Capture a bounded batch, then resume later.
moosedev bootstrap --temporal --repo . --data-dir .moosedev --limit 5
moosedev bootstrap --temporal --repo . --data-dir .moosedev --resume
```

The default agent is `claude`; use `--agent codex` to select Codex. Processing is
sequential, so use `--limit` and `--resume` for larger repositories. Temporal
bootstrap needs exclusive access to the store.

After either workflow, commit `.moosedev/kg.nq` with the code.

## Project memory and graph files

`<MOOSEDEV_DATA_DIR>/kg.nq` is the canonical, sorted N-Quads serialization of
the asserted project graph. Inferred edges are recreated locally. MOOSEDev
exports the file after graph writes and reconciles it with the local store at
startup, so a fresh clone can hydrate its derived cache from version control.

Commit only `kg.nq`. RocksDB, vector indexes, socket files, and other runtime
state are local caches:

```gitignore
/.moosedev/*
!/.moosedev/kg.nq
```

If the file and store both changed since their last synchronization, MOOSEDev
three-way merges them against the last synchronized text (`kg.nq.base`, a local
file). If that merge is not clean, or there is no valid base, it merges them as
a union and warns. If `kg.nq` is invalid, including unresolved
merge-conflict markers, startup stops instead of overwriting it. Provenance is
kept in a separate local graph and is not included in the committed project
file.

### Merging kg.nq across branches

Git's line merge conflicts on `kg.nq` even when two branches add different
quads, because the file is sorted. `moosedev merge-kg` is a git merge driver
that merges at the quad level instead:

```sh
moosedev merge-kg BASE OURS THEIRS [PATH]
```

Git passes it `%O %A %B %P`. It writes the result into `OURS`, in canonical
order. `PATH` is used only in messages. The result is the quads both sides
have, plus every quad either side added; a quad either side removed stays
removed. It needs no running server and does not open the store.

Exit codes:

- `0`: clean merge, and the project's SHACL shapes report nothing that is new.
- `1`: conflict. `OURS` holds the merge with conflict markers. Also returned
  when the driver hits an error (for example an input that does not parse) and
  falls back to git's own text merge of the three files. That fallback result
  is unverified, so the exit code is `1` even if the text merge was clean.
- `2`: the driver failed and the text merge failed too. `OURS` is unchanged.

A conflict is one of:

- One side replaced a record's value for a predicate (for example a lifecycle
  status flip) and the other side added a different value for it.
- One side added a statement that refers to a record the other side deleted.
- The merge deleted a record that neither side deleted, because each side
  removed the statements about it that the other kept, and a statement in the
  result still refers to it.
- A SHACL violation that is not present in either side on its own.

Edits to different predicates of one record, and a removal on one side against
an addition on the other, are not conflicts.

To resolve a conflict, edit each `<<<<<<< ours (moosedev-kg: ...)` block in
`kg.nq`. The block holds that record's lines from ours, then `=======`, then
its lines from theirs. Keep the lines that should survive, delete the marker
lines, and `git add .moosedev/kg.nq`. A server refuses to start on a file that
still has markers.

`moosedev init` adds this line to `.gitattributes` (committed) and registers
the driver in the clone's `.git/config`. Without `init`, do both by hand:

```sh
git config merge.moosedev-kg.name "moosedev kg.nq quad-level merge"
git config merge.moosedev-kg.driver "moosedev merge-kg %O %A %B %P"
echo '/.moosedev/kg.nq merge=moosedev-kg' >> .gitattributes
```

The driver command is per clone, so each clone runs `moosedev init` or the
two `git config` commands once. The server warns at startup when
`.gitattributes` declares the driver but the clone has not registered it; git
then falls back to a text merge.

Do not use `merge=union` for `kg.nq`. It re-adds quads that a supersession
removed, so a record ends up with two lifecycle statuses.

#### A running server and a changed file

A running server does not overwrite a `kg.nq` that changed underneath it, for
example after `git pull`. On the next capture it three-way merges the change
into its store against `kg.nq.base`, then exports. If another write is in
progress at that moment, the merge waits for it to finish and runs a few seconds
later. If the change conflicts
with the store, does not parse, or the file is mid-merge, the server refuses
the write and leaves `kg.nq` as it is. Restarting the server reconciles the
file too.

For an offline backup or transfer, stop the daemon and use the CLI:

```sh
moosedev export backup.nq
moosedev import backup.nq --format nq
```

Export defaults to `--format nq --graph project`. Import defaults to
`--format ttl --graph project --mode patch`; specify `--format nq` for canonical backups.
The supported formats are `nq`, `nt`, and `ttl`. Graph scopes are `project`,
`provenance`, and `all`. Import mode `patch` inserts missing quads, while
`replace` fully restores the selected scope. N-Quads is byte-canonical;
N-Triples is deterministic after graph names are dropped; Turtle is intended
for human reading.

When the daemon is running, export through the `export_graph` MCP tool or the
workbench so the request uses the live store.

## Environment variables

MOOSEDev looks for a `.env` from the current directory upward and stops after
the first project root. The nearest `.env` wins, and explicit process
environment values take precedence. A project root contains `.git`,
`Cargo.toml`, `package.json`, `pyproject.toml`, `setup.py`, `setup.cfg`, or
`requirements.txt`.

| Variable | Purpose |
| --- | --- |
| `MOOSEDEV_DATA_DIR` | Durable store and runtime directory. Keep this identical across a daemon and its clients. |
| `MOOSEDEV_SOCKET` | Override the Unix socket used by `--serve` and `--connect`. |
| `MOOSEDEV_HTTP_ADDR` | Set the workbench bind address. The default is `127.0.0.1:0`. |
| `MOOSEDEV_NO_HTTP` | Disable the web workbench when truthy. |
| `MOOSEDEV_ALLOWED_ORIGINS` | Comma-separated extra browser origins (`http(s)://host[:port]`, e.g. `http://localhost:5173`) allowed to call the HTTP API cross-origin. Unset by default: only same-origin pages are served. |
| `MOOSEDEV_NO_LSP` | Disable the daemon's Knowledge-LSP endpoint when truthy. |
| `MOOSEDEV_NO_AUTOSPAWN` | Prevent `--connect` and `ui` from starting a daemon automatically. |
| `MOOSEDEV_ONTOLOGY_DIR` | Use a custom ontology directory. Release bundles normally find their colocated `ontologies/` directory automatically. |
| `MOOSEDEV_MODEL_DIR` | Use a directory containing `models/` for local Arctic-Embed-S weights. Without a bundled or configured copy, weights download on first use. |
| `MOOSEDEV_SCIP_PRODUCER` | Override the Rust SCIP command. The default is `rust-analyzer`. |
| `MOOSEDEV_SCIP_TYPESCRIPT` | Override the TypeScript SCIP command. The default invokes `npx --yes @sourcegraph/scip-typescript`. |
| `MOOSEDEV_SCIP_PYTHON` | Override the Python SCIP command. The default invokes `npx --yes @sourcegraph/scip-python` and requires Python 3.10 or newer on `PATH`. |
| `MOOSEDEV_LLM_BASE_URL` | Opt into an OpenAI-compatible endpoint for assisted query, chat, and Story narration. Without it, assistance remains symbolic. |
| `MOOSEDEV_LLM_API_KEY` | API key for the configured LLM endpoint. |
| `MOOSEDEV_LLM_MODEL` | Model name sent to the configured endpoint. |
| `MOOSEDEV_LLM_ASSIST_LEVEL` | Select the configured assistance level. |
| `MOOSEDEV_LLM_CONTEXT_WINDOW_TOKENS` | Declare the model context capacity. The default is `32768`. |
| `MOOSEDEV_LLM_STRUCTURED_OUTPUT` | Set structured output to `auto`, `required`, or `disabled`. The default is `auto`. |

Setting `MOOSEDEV_HTTP_ADDR` to a non-loopback interface exposes the workbench
to the network. Do so only when that access is intentional.

Every HTTP request passes an Origin/Host guard. The `Host` must be an IP
address or `localhost`, so a DNS-rebound hostname is refused (a daemon bound to
a network interface is reached by its IP, not by name). A browser `Origin`
must match the daemon's own address or appear in `MOOSEDEV_ALLOWED_ORIGINS`,
and an Origin-less request that a browser marks as cross-site
(`Sec-Fetch-Site`) is refused. Native clients that send no `Origin` are
unaffected. Refusals answer `403`.
