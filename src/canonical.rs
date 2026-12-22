//! Committed canonical text serialization of the project KG.
//!
//! Requirement `d459cac2`: the committed source of truth for the project
//! knowledge graph is a deterministic text serialization — `<data_dir>/kg.nq`,
//! canonical N-Quads — while the RocksDB store (and the vector DBs) are a
//! derived, gitignored local cache. Capture write-through keeps the text in
//! step with the store; a hash stamp lets startup detect which side changed
//! (a `git pull` vs. a write that never reached the text) and reconcile.
//!
//! The canonical text excludes reasoner-materialized quads — see
//! [`crate::export::export_canonical_project`] — so it carries only asserted
//! knowledge; inferred edges re-derive locally via lazy enrichment.
//!
//! Alongside the stamp, `kg.nq.base` keeps the exact text last synced (its
//! hash equals the stamp). It is the common ancestor that lets a runtime
//! write-through three-way merge a `kg.nq` that changed underneath it (a
//! `git pull` while the server runs) instead of clobbering it — Constraint
//! `c031d086`: write-through never overwrites a kg.nq that changed since the
//! last sync; it reconciles or refuses.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxigraph::model::Quad;
use oxigraph::store::{Store, Transaction};
use sha2::{Digest, Sha256};

use crate::export::{export_canonical_project, GraphDump};
use crate::graph_import::{import_graph, parse_canonical, GraphImport, ImportFormat, ImportMode};
use crate::kg_merge::{describe, three_way, Conflict};

/// The committed canonical serialization, relative to the data dir.
pub const CANONICAL_FILE_NAME: &str = "kg.nq";
/// Local (gitignored) sync stamp: hex SHA-256 of `kg.nq` at the last sync.
pub const STAMP_FILE_NAME: &str = "kg.nq.stamp";
/// Local (gitignored) base snapshot: the exact `kg.nq` text last synced. Valid
/// only while its SHA-256 equals the stamp.
pub const BASE_FILE_NAME: &str = "kg.nq.base";

/// Conflicts listed in a refusal or warning before the rest are counted.
const MAX_LISTED_CONFLICTS: usize = 10;

pub fn canonical_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CANONICAL_FILE_NAME)
}

pub fn stamp_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STAMP_FILE_NAME)
}

pub fn base_path(data_dir: &Path) -> PathBuf {
    data_dir.join(BASE_FILE_NAME)
}

pub(crate) fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// What startup reconciliation decided to do (see [`decide`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupAction {
    /// Text and store agree with the stamp — or there is nothing anywhere.
    Nothing,
    /// Store content matches the text byte-for-byte; only (re)write the stamp.
    StampOnly,
    /// Store has content the text lacks (adoption, or a write that never
    /// reached the text): re-export `kg.nq` + stamp.
    ExportText,
    /// The text changed externally (fresh clone, `git pull`, checkout) and the
    /// store did not: the text is authoritative — replace-import it.
    HydrateReplace,
    /// Both sides changed since the last sync: three-way merge over the base
    /// snapshot when there is a valid one and the merge is clean; otherwise
    /// patch-import the text (loses nothing), re-export the union, and warn.
    MergeDiverged,
}

/// Pure reconciliation decision. `text_hash` is `None` when `kg.nq` is absent;
/// `stamp` is `None` when no stamp file exists; `store_hash`/`store_empty`
/// describe the canonical export of the current store.
pub fn decide(
    text_hash: Option<&str>,
    store_hash: &str,
    store_empty: bool,
    stamp: Option<&str>,
) -> StartupAction {
    let Some(text_hash) = text_hash else {
        // No committed text yet: adopt a non-empty store; stay quiet otherwise
        // (the file appears on the first capture, not as an empty artifact).
        return if store_empty {
            StartupAction::Nothing
        } else {
            StartupAction::ExportText
        };
    };
    if store_empty {
        // Fresh clone: only the text has content.
        return StartupAction::HydrateReplace;
    }
    if store_hash == text_hash {
        // Same content on both sides; ensure the stamp records it.
        return if stamp == Some(text_hash) {
            StartupAction::Nothing
        } else {
            StartupAction::StampOnly
        };
    }
    match stamp {
        Some(stamp) if text_hash != stamp && store_hash == stamp => StartupAction::HydrateReplace,
        Some(stamp) if text_hash == stamp && store_hash != stamp => StartupAction::ExportText,
        // Both moved since the last sync — or we have no stamp to arbitrate.
        _ => StartupAction::MergeDiverged,
    }
}

/// Outcome of [`sync_on_startup`], for logging.
#[derive(Debug)]
pub struct StartupSync {
    pub action: StartupAction,
    /// Quads in the canonical text after reconciliation.
    pub quad_count: usize,
}

/// Reconcile `<data_dir>/kg.nq` with the local store when a data dir is opened.
///
/// Errors here mean the committed text could not be honored (unreadable or
/// unparseable — e.g. unresolved merge-conflict markers) and are FATAL to the
/// caller by design: continuing would let the next write-through clobber the
/// file and silently lose the other side's records. Plain write failures while
/// *exporting* are non-fatal (warn; retried by the next write-through).
pub fn sync_on_startup(store: &Store, data_dir: &Path) -> anyhow::Result<StartupSync> {
    let dump = export_canonical_project(store)?;
    let store_hash = sha256_hex(&dump.text);
    let store_empty = dump.quad_count == 0;

    let file = canonical_path(data_dir);
    let text = read_optional(&file).map_err(|e| anyhow::anyhow!("read canonical: {e}"))?;
    let text_hash = text.as_deref().map(sha256_hex);
    let stamp = read_stamp(data_dir);

    let action = decide(
        text_hash.as_deref(),
        &store_hash,
        store_empty,
        stamp.as_deref(),
    );

    let quad_count = match action {
        StartupAction::Nothing => {
            // In sync. Backfill a missing or stale base (a data dir that
            // predates base snapshots) so a later runtime pull can merge.
            if let (Some(text), Some(hash)) = (text.as_deref(), text_hash.as_deref()) {
                if read_valid_base(data_dir, stamp.as_deref()).is_none() {
                    write_sync_point_best_effort(data_dir, text, hash);
                }
            }
            dump.quad_count
        }
        StartupAction::StampOnly => {
            // Store export and text are byte-identical here.
            write_sync_point_best_effort(data_dir, &dump.text, &store_hash);
            dump.quad_count
        }
        StartupAction::ExportText => {
            write_canonical_best_effort(data_dir, &dump.text, &store_hash, text_hash.as_deref());
            dump.quad_count
        }
        StartupAction::HydrateReplace => {
            let text = text.as_deref().expect("hydrate requires canonical text");
            let outcome = hydrate(store, text, ImportMode::Replace).map_err(|e| {
                anyhow::anyhow!(
                    "canonical {} could not be loaded (resolve the file — e.g. leftover merge \
                     conflict markers — and restart): {e}",
                    file.display()
                )
            })?;
            write_sync_point_best_effort(data_dir, text, text_hash.as_deref().unwrap_or_default());
            outcome.inserted_quad_count
        }
        StartupAction::MergeDiverged => {
            let text = text.as_deref().expect("merge requires canonical text");
            let unmergeable = |e: anyhow::Error| {
                anyhow::anyhow!(
                    "canonical {} could not be merged (resolve the file — e.g. leftover merge \
                     conflict markers — and restart): {e}",
                    file.display()
                )
            };
            let theirs = parse_canonical(text).map_err(unmergeable)?;
            // An empty text skips the three-way merge (it would delete every
            // base quad from the store) and keeps today's fallback.
            // Structural only (`None`): the SHACL merge check runs in the `merge-kg` driver
            // and the runtime reconcile, not here, where the ontologies are not loaded yet
            // and a failed merge falls back to the union by design (non-fatal).
            let merge = if text.trim().is_empty() {
                Merge::NoBase
            } else {
                merge_external(data_dir, stamp.as_deref(), &dump.text, &theirs, None)?
            };
            let fallback_reason = match merge {
                Merge::Clean(delta) => {
                    apply_delta(store, &delta)?;
                    // The store now incorporates the text: record it before
                    // publishing, as the runtime reconcile does (see
                    // `write_through_with`), so a refused publication is merged
                    // again later instead of looking synced.
                    write_sync_point_best_effort(
                        data_dir,
                        text,
                        text_hash.as_deref().unwrap_or_default(),
                    );
                    let merged = export_canonical_project(store)?;
                    write_canonical_best_effort(
                        data_dir,
                        &merged.text,
                        &sha256_hex(&merged.text),
                        text_hash.as_deref(),
                    );
                    tracing::info!(
                        "canonical {} and the local store BOTH changed since the last sync; \
                         three-way merged over the base snapshot ({} quad(s) inserted into, {} \
                         removed from the store)",
                        file.display(),
                        delta.insert.len(),
                        delta.remove.len()
                    );
                    return Ok(StartupSync {
                        action,
                        quad_count: merged.quad_count,
                    });
                }
                Merge::NoBase => {
                    "there is no valid base snapshot to three-way merge against".to_string()
                }
                Merge::Conflicts(conflicts) => {
                    format!("the three-way merge conflicts:\n{conflicts}")
                }
                Merge::Unchecked(e) => format!("the merge could not be checked: {e:#}"),
            };
            let outcome = hydrate(store, text, ImportMode::Patch).map_err(unmergeable)?;
            write_sync_point_best_effort(data_dir, text, text_hash.as_deref().unwrap_or_default());
            let union = export_canonical_project(store)?;
            let union_hash = sha256_hex(&union.text);
            write_canonical_best_effort(data_dir, &union.text, &union_hash, text_hash.as_deref());
            tracing::warn!(
                "canonical {} and the local store BOTH changed since the last sync; merged as a \
                 union ({} quad(s) added from the text) because {fallback_reason}\nReview `git \
                 diff` — a record whose lifecycle status changed on one side may briefly carry \
                 two status literals.",
                file.display(),
                outcome.inserted_quad_count
            );
            union.quad_count
        }
    };

    Ok(StartupSync { action, quad_count })
}

/// What a successful [`write_through`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteThrough {
    /// `kg.nq` was unchanged since the last sync; the store was exported over it.
    Exported,
    /// `kg.nq` changed on disk since the last sync (e.g. a `git pull`): it was
    /// three-way merged into the store as a delta, then the store re-exported.
    Reconciled { inserted: usize, removed: usize },
    /// `kg.nq` changed on disk and the reconcile was put off because a host
    /// writer held the writer gate (see [`WriteThrottle::with_writer_gate`]).
    /// Nothing was applied or published: `kg.nq`, its base and stamp are
    /// untouched. Only the throttle's gated export returns this; it retries
    /// from its trailing flush.
    Deferred,
}

/// Write-through declined to publish: `kg.nq` changed on disk since the last
/// sync and cannot be merged safely. `kg.nq`, its base and stamp are untouched.
#[derive(Debug)]
pub struct WriteThroughRefused(String);

impl std::fmt::Display for WriteThroughRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WriteThroughRefused {}

/// Host critical section for a runtime reconcile. The hook must call `apply`
/// (the store mutation) exactly once, propagate its error, and on success
/// invalidate whatever the host derives from the project graph. It runs with
/// the export lock held, so it must not write through itself (e.g. call
/// `AppState::note_project_write`). `apply` runs inside a store transaction,
/// which holds the store's writer lock: a lock the hook holds across `apply`
/// must never be taken by a thread that is inside a store transaction.
///
/// Lock order for a throttled runtime reconcile: writer gate (the host's
/// proposal-write lock) → export lock → whatever the hook takes (the
/// enrichment lock) → store transaction. The trailing flush follows it
/// literally. The synchronous export only *tries* the gate, under the export
/// lock, and defers instead of waiting, so that inverted edge can never block:
/// a gate holder may wait on the export lock (it writes through from inside
/// its critical section) without deadlocking against the reconcile.
pub type ReconcileHook =
    Arc<dyn Fn(&mut dyn FnMut() -> anyhow::Result<()>) -> anyhow::Result<()> + Send + Sync>;

/// Semantic check of a structurally clean runtime merge, called as
/// `check(result, ours, theirs)`: returns the conflicts the merge introduced (the server
/// passes [`crate::merge_shacl::ShaclChecker::new_violations`], the same SHACL check the
/// `merge-kg` driver applies). Any conflict refuses the reconcile exactly like a
/// structural one; an error refuses it too (fail closed). Without a check (plain
/// [`write_through`], CLI paths, unit tests) the reconcile is structural only.
///
/// It runs on every merge the reconcile computes, including the one recomputed inside
/// the store transaction when a capture landed after the snapshot, so it must not write
/// to the store.
pub type MergeCheck =
    Arc<dyn Fn(&[Quad], &[Quad], &[Quad]) -> anyhow::Result<Vec<Conflict>> + Send + Sync>;

/// Re-export the canonical text after a successful project-graph write.
/// Best-effort by contract (mirrors the post-write provenance/dense-index
/// steps): the caller warns on error and the next write retries.
///
/// Never overwrites a `kg.nq` that changed since the last sync (Constraint
/// `c031d086`): a clean three-way merge is applied to the store and
/// re-exported ([`WriteThrough::Reconciled`]); otherwise it refuses with a
/// [`WriteThroughRefused`] error and writes nothing. Callers without a host
/// cache to invalidate use this; the server goes through [`WriteThrottle`].
/// The merge is structural only: no [`MergeCheck`].
pub fn write_through(store: &Store, data_dir: &Path) -> anyhow::Result<WriteThrough> {
    write_through_with(store, data_dir, None, None)
}

/// [`write_through`] with a [`ReconcileHook`] wrapping the reconcile's store
/// mutation and a [`MergeCheck`] over every merge it computes.
pub fn write_through_with(
    store: &Store,
    data_dir: &Path,
    hook: Option<&ReconcileHook>,
    check: Option<&MergeCheck>,
) -> anyhow::Result<WriteThrough> {
    write_through_gated(store, data_dir, hook, check, Gate::Open)
}

/// How a runtime reconcile excludes the host's read-then-write critical
/// sections. A capture that read a status before the reconcile and writes
/// after it would commit a stale change (two lifecycle statuses); the snapshot
/// recheck only sees writes that landed *before* the reconcile's transaction.
#[derive(Clone, Copy)]
enum Gate<'a> {
    /// No host writers to exclude (CLI paths, plain [`write_through`]).
    Open,
    /// Take the gate without waiting for the reconcile; when it is held
    /// (possibly by this very thread, writing through from inside its critical
    /// section) defer with [`WriteThrough::Deferred`].
    Try(&'a Mutex<()>),
    /// The caller already holds the gate.
    Held,
}

fn write_through_gated(
    store: &Store,
    data_dir: &Path,
    hook: Option<&ReconcileHook>,
    check: Option<&MergeCheck>,
    gate: Gate<'_>,
) -> anyhow::Result<WriteThrough> {
    // Serialize snapshot creation as well as publication. Serializing only the
    // rename would let an older snapshot overwrite a newer export, and the
    // debounce timer can race an explicit synchronous export.
    static EXPORT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = EXPORT_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("canonical export lock poisoned"))?;
    let dump: GraphDump = export_canonical_project(store)?;

    let file = canonical_path(data_dir);
    let on_disk = read_optional(&file)?;
    let on_disk_hash = on_disk.as_deref().map(sha256_hex);
    let stamp = read_stamp(data_dir);
    let in_sync = match (on_disk.as_deref(), on_disk_hash.as_deref()) {
        (Some(text), Some(hash)) => stamp.as_deref() == Some(hash) || text == dump.text,
        _ => true, // absent: nothing to lose
    };
    if in_sync {
        let hash = sha256_hex(&dump.text);
        write_canonical(data_dir, &dump.text, &hash, on_disk_hash.as_deref())?;
        return Ok(WriteThrough::Exported);
    }

    // kg.nq changed on disk since the last sync: merge or refuse, never clobber.
    let on_disk = on_disk.expect("in_sync covers an absent file");
    let refuse = |reason: String| -> anyhow::Error {
        WriteThroughRefused(format!(
            "refusing to overwrite {}: it changed on disk since the last sync (a `git pull`, \
             checkout or edit) and {reason}\nkg.nq and its base/stamp are untouched and the \
             local store keeps this capture. Resolve the file (finish the merge, or settle the \
             conflicting values) and the next capture merges it, or restart the MOOSEDev server \
             to reconcile it at startup.",
            file.display()
        ))
        .into()
    };
    if on_disk.trim().is_empty() {
        return Err(refuse("it is empty".to_string()));
    }
    let theirs = parse_canonical(&on_disk).map_err(|e| {
        refuse(format!(
            "it does not parse as canonical N-Quads (unresolved merge conflict markers?): {e:#}"
        ))
    })?;
    // The merge check (if any) runs on every merge computed here, so on the one
    // actually applied, recomputed or not.
    let merge_or_refuse = |snapshot_text: &str| -> anyhow::Result<Delta> {
        match merge_external(data_dir, stamp.as_deref(), snapshot_text, &theirs, check)? {
            Merge::Clean(delta) => Ok(delta),
            Merge::NoBase => Err(refuse(format!(
                "there is no valid base snapshot ({}) to three-way merge it against",
                base_path(data_dir).display()
            ))),
            Merge::Conflicts(conflicts) => Err(refuse(format!(
                "merging it with the local store conflicts:\n{conflicts}"
            ))),
            Merge::Unchecked(e) => Err(refuse(format!(
                "its merge with the local store could not be checked: {e:#}"
            ))),
        }
    };
    // Merged (and checked) once outside the gate, the hook's locks and the store
    // transaction, so an unmergeable file is refused without blocking store
    // writers or enrichment. Only a recompute below checks inside them.
    let delta = merge_or_refuse(&dump.text)?;

    // Exclude the host's read-then-write critical sections until the sync
    // point is recorded. Never wait here: this runs under the export lock, and
    // a gate holder may be waiting on that lock (see [`ReconcileHook`]). The
    // gate guards no data, so a poisoned one is still usable.
    let _gate = match gate {
        Gate::Open | Gate::Held => None,
        Gate::Try(gate) => match gate.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => return Ok(WriteThrough::Deferred),
        },
    };

    // The delta must land on exactly the asserted state it was computed from:
    // captures run outside EXPORT_LOCK, and one that touched the same quads
    // after the snapshot (e.g. a retraction swapping the status the pull also
    // replaced) would otherwise end up beside the pulled value. A store
    // transaction holds the store's writer lock for its whole lifetime (the
    // oxigraph fork's backend contract, shape (a), on both the memory and the
    // RocksDB backend), and every oxigraph write — insert/remove/extend, SPARQL
    // update, transactions; only the unused bulk loader bypasses it — takes that
    // lock, so inside it the store's state is fixed: re-export, and if a capture landed
    // since the snapshot, merge again against the current state (a capture that
    // touched only other quads survives as an ours-side change; one competing
    // with the pull now conflicts and refuses). No retry loop is needed — the
    // recomputed delta is applied in the same transaction it was computed in.
    let mut applied = None;
    let mut reconcile = || -> anyhow::Result<()> {
        let txn = store
            .start_transaction()
            .map_err(|e| anyhow::anyhow!("canonical reconcile transaction: {e}"))?;
        let current = export_canonical_project(store)?;
        let recomputed;
        let delta = if current.text == dump.text {
            &delta
        } else {
            recomputed = merge_or_refuse(&current.text)?;
            &recomputed
        };
        apply_delta_in(store, txn, delta)?;
        applied = Some((delta.insert.len(), delta.remove.len()));
        Ok(())
    };
    match hook {
        Some(hook) => hook(&mut reconcile)?,
        None => reconcile()?,
    }
    let (inserted, removed) =
        applied.ok_or_else(|| anyhow::anyhow!("canonical reconcile hook did not apply"))?;

    // The store now incorporates the on-disk text: record that as the sync
    // point BEFORE publishing (Constraint c031d086). If publication is then
    // refused (the file changed again, e.g. a checkout restored the old base)
    // or the process dies, the next write sees disk != stamp and three-way
    // merges with this text as the base — honoring the second change — instead
    // of a stale stamp making the reverted file look synced and the plain
    // export silently undoing the revert. Delta first, sync point second: the
    // reverse order plus a crash would mark the pulled file synced while the
    // store lacks it. The residual window is a crash (or a failed sync-point
    // write) between the delta commit and this write, followed by the file
    // reverting to the old base before the next sync: the old stamp then
    // matches and the delta's removals are exported over the revert.
    let on_disk_hash = on_disk_hash.expect("hashed with the file");
    write_sync_point(data_dir, &on_disk, &on_disk_hash)?;

    let merged = export_canonical_project(store)?;
    let hash = sha256_hex(&merged.text);
    write_canonical(data_dir, &merged.text, &hash, Some(&on_disk_hash))?;
    Ok(WriteThrough::Reconciled { inserted, removed })
}

/// Outcome of merging an externally changed `kg.nq` into a store snapshot.
enum Merge {
    Clean(Delta),
    /// No base whose hash matches the stamp (or it does not parse).
    NoBase,
    /// The described conflicts, one per line, capped.
    Conflicts(String),
    /// Structurally clean, but the [`MergeCheck`] failed to run.
    Unchecked(anyhow::Error),
}

/// Three-way merge of the on-disk text (`theirs`) into the store snapshot
/// (`snapshot_text`, ours) over the last-synced base, as a delta against the
/// snapshot. A structurally clean result then goes through `check`, whose
/// conflicts are reported like structural ones.
fn merge_external(
    data_dir: &Path,
    stamp: Option<&str>,
    snapshot_text: &str,
    theirs: &[Quad],
    check: Option<&MergeCheck>,
) -> anyhow::Result<Merge> {
    // A valid base that does not parse cannot happen in practice (only text
    // that parsed or was exported gets stamped); treat it as no base.
    let Some(base) = read_valid_base(data_dir, stamp).and_then(|t| parse_canonical(&t).ok()) else {
        return Ok(Merge::NoBase);
    };
    let ours = parse_canonical(snapshot_text)?;
    let mut outcome = three_way(&base, &ours, theirs);
    if let (true, Some(check)) = (outcome.is_clean(), check) {
        match check(&outcome.result, &ours, theirs) {
            Ok(conflicts) => outcome.conflicts = conflicts,
            Err(e) => return Ok(Merge::Unchecked(e)),
        }
    }
    if !outcome.is_clean() {
        let labels: Vec<Quad> = ours.iter().chain(theirs).chain(&base).cloned().collect();
        return Ok(Merge::Conflicts(describe_capped(
            outcome.conflicts.iter().map(|c| describe(c, &labels)),
        )));
    }
    Ok(Merge::Clean(Delta::between(&ours, &outcome.result)))
}

fn describe_capped(lines: impl ExactSizeIterator<Item = String>) -> String {
    let total = lines.len();
    let mut out: Vec<String> = lines
        .take(MAX_LISTED_CONFLICTS)
        .map(|line| format!("  - {line}"))
        .collect();
    if total > MAX_LISTED_CONFLICTS {
        out.push(format!(
            "  … and {} more conflict(s)",
            total - MAX_LISTED_CONFLICTS
        ));
    }
    out.join("\n")
}

/// Store changes that turn a snapshot into a merge result.
#[derive(Debug, Default)]
struct Delta {
    insert: Vec<Quad>,
    remove: Vec<Quad>,
}

impl Delta {
    fn between(snapshot: &[Quad], target: &[Quad]) -> Self {
        let in_snapshot: HashSet<&Quad> = snapshot.iter().collect();
        let in_target: HashSet<&Quad> = target.iter().collect();
        Self {
            insert: target
                .iter()
                .filter(|q| !in_snapshot.contains(q))
                .cloned()
                .collect(),
            remove: snapshot
                .iter()
                .filter(|q| !in_target.contains(q))
                .cloned()
                .collect(),
        }
    }

    fn is_empty(&self) -> bool {
        self.insert.is_empty() && self.remove.is_empty()
    }
}

/// Apply `delta` in one transaction. It only touches quads that differ between
/// the snapshot and the merge result. The snapshot is the canonical export
/// (asserted quads only); inferred edges of removed quads are dropped and
/// re-derived by the next enrichment, which the caller triggers by marking
/// them stale. Startup uses this directly (no concurrent writers); the runtime
/// reconcile verifies its snapshot first (see [`write_through_with`]).
fn apply_delta(store: &Store, delta: &Delta) -> anyhow::Result<()> {
    let txn = store
        .start_transaction()
        .map_err(|e| anyhow::anyhow!("canonical reconcile transaction: {e}"))?;
    apply_delta_in(store, txn, delta)
}

/// Apply `delta` within `txn` and commit it. `store` is read (not written)
/// for inference tags: `txn` holds the store's writer lock, so those reads
/// see exactly the state `txn` commits onto.
fn apply_delta_in(store: &Store, mut txn: Transaction<'_>, delta: &Delta) -> anyhow::Result<()> {
    if delta.is_empty() {
        return Ok(());
    }
    // A pulled quad may already be in the store as a reasoner-inferred edge
    // (the other side asserted what this side only derived). Drop its inference
    // tag, or the export would keep excluding it and the next enrichment would
    // delete it as inferred.
    let tags = if delta.insert.is_empty() {
        Vec::new()
    } else {
        crate::provenance::reasoner_inference_provenance_for(
            store,
            crate::graph::PROJECT_KG_GRAPH_IRI,
            &delta.insert,
        )?
    };
    for quad in delta.remove.iter().chain(&tags) {
        txn.remove(quad.as_ref());
    }
    txn.extend(delta.insert.iter().map(Quad::as_ref));
    txn.commit()
        .map_err(|e| anyhow::anyhow!("canonical reconcile commit: {e}"))?;
    Ok(())
}

/// Quiescence window separating an interactive capture from a bulk burst.
const QUIESCENCE_WINDOW: Duration = Duration::from_secs(2);

/// Leading+trailing throttle for the canonical write-through.
///
/// An isolated write exports synchronously, so an interactive capture leaves
/// `kg.nq` commit-ready the moment the tool returns. Writes landing within the
/// quiescence window of the previous one form a burst (bootstrap replays, bulk
/// captures): they skip the export, and one trailing task flushes after the
/// burst goes quiet — O(1) exports per burst instead of O(N), with no export
/// until the very end of the burst.
///
/// The trailing flush needs a tokio runtime; without one (CLI paths, sync
/// tests) every write falls back to the synchronous export. All failures are
/// best-effort: a missed flush (crash, error) is repaired by the
/// missed-export branch of [`sync_on_startup`] at the next boot.
///
/// With a writer gate ([`Self::with_writer_gate`]), a runtime reconcile never
/// interleaves with a gate holder: the synchronous export defers it when the
/// gate is busy, and the trailing flush takes the gate (blocking, from a
/// thread that holds nothing) before it exports.
pub struct WriteThrottle {
    inner: Arc<ThrottleInner>,
    /// Wraps a runtime reconcile (see [`write_through_with`]).
    reconcile_hook: Option<ReconcileHook>,
    /// Checks every merge a runtime reconcile computes (see [`MergeCheck`]).
    merge_check: Option<MergeCheck>,
    /// Held across a runtime reconcile (see [`Self::with_writer_gate`]).
    writer_gate: Option<Arc<Mutex<()>>>,
}

struct ThrottleInner {
    window: Duration,
    /// When the most recent project-graph write happened.
    last_write: Mutex<Option<Instant>>,
    /// True while a trailing flush task is pending, so a burst schedules one.
    trailing_scheduled: AtomicBool,
}

impl Default for WriteThrottle {
    fn default() -> Self {
        Self::new(QUIESCENCE_WINDOW)
    }
}

impl WriteThrottle {
    pub fn new(window: Duration) -> Self {
        Self {
            inner: Arc::new(ThrottleInner {
                window,
                last_write: Mutex::new(None),
                trailing_scheduled: AtomicBool::new(false),
            }),
            reconcile_hook: None,
            merge_check: None,
            writer_gate: None,
        }
    }

    /// Run `hook` around every runtime reconcile, from both the synchronous
    /// and the trailing export.
    pub fn with_reconcile_hook(mut self, hook: ReconcileHook) -> Self {
        self.reconcile_hook = Some(hook);
        self
    }

    /// Check every merge a runtime reconcile computes with `check`, from both
    /// the synchronous and the trailing export (see [`MergeCheck`]).
    pub fn with_merge_check(mut self, check: MergeCheck) -> Self {
        self.merge_check = Some(check);
        self
    }

    /// Hold `gate` across every runtime reconcile (merge recheck, delta, sync
    /// point and publication). The host takes it around each read-then-write
    /// critical section, so a reconcile cannot commit between such a
    /// section's preflight read and its write. Host writers may write through
    /// while holding it: the synchronous export then defers the reconcile to
    /// the trailing flush instead of waiting on a lock its own caller holds.
    pub fn with_writer_gate(mut self, gate: Arc<Mutex<()>>) -> Self {
        self.writer_gate = Some(gate);
        self
    }

    /// Note one successful project-graph write and keep `kg.nq` in step:
    /// leading edge exports now, a burst (or a reconcile deferred by a busy
    /// writer gate) goes to one trailing flush.
    pub fn note_write(&self, store: &Store, data_dir: &Path) {
        let now = Instant::now();
        let in_burst = {
            let mut last = self
                .inner
                .last_write
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let in_burst =
                last.is_some_and(|previous| now.duration_since(previous) < self.inner.window);
            *last = Some(now);
            in_burst
        };

        let hook = self.reconcile_hook.as_ref();
        let check = self.merge_check.as_ref();
        let gate = self.writer_gate.as_deref().map_or(Gate::Open, Gate::Try);
        if !in_burst && export_best_effort(store, data_dir, hook, check, gate) == Flush::Done {
            return;
        }
        // A burst, or a reconcile deferred because the writer gate is busy.
        if self.inner.trailing_scheduled.swap(true, Ordering::AcqRel) {
            return; // a pending trailing flush covers this write
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.inner
                .trailing_scheduled
                .store(false, Ordering::Release);
            // No runtime to defer on: a burst exports now like plain
            // write-through; a reconcile that cannot take the gate is refused.
            if in_burst && export_best_effort(store, data_dir, hook, check, gate) == Flush::Done {
                return;
            }
            tracing::error!(
                "[canonical] kg.nq write-through refused: {} changed on disk since the last \
                 sync, and merging it must wait for a concurrent graph write, but there is no \
                 runtime to retry on. kg.nq and its base/stamp are untouched; the next write or \
                 a restart reconciles it.",
                canonical_path(data_dir).display()
            );
            return;
        };

        let inner = self.inner.clone();
        let hook = self.reconcile_hook.clone();
        let check = self.merge_check.clone();
        let writer_gate = self.writer_gate.clone();
        let store = store.clone();
        let data_dir = data_dir.to_path_buf();
        handle.spawn(async move {
            loop {
                tokio::time::sleep(inner.window).await;
                let quiet = {
                    let last = inner
                        .last_write
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    last.is_none_or(|previous| previous.elapsed() >= inner.window)
                };
                if quiet {
                    break;
                }
            }
            // Clear BEFORE exporting so a write racing the export schedules a
            // fresh trailing flush rather than being silently absorbed.
            inner.trailing_scheduled.store(false, Ordering::Release);
            // Take the gate first (lock order: gate, then export lock). Waiting
            // is safe here — this thread holds nothing — but it blocks, so it
            // runs off the async workers.
            let flush = tokio::task::spawn_blocking(move || {
                let held = writer_gate
                    .as_ref()
                    .map(|gate| gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
                let gate = if held.is_some() {
                    Gate::Held
                } else {
                    Gate::Open
                };
                export_best_effort(&store, &data_dir, hook.as_ref(), check.as_ref(), gate);
            });
            if let Err(e) = flush.await {
                tracing::warn!(
                    "canonical kg.nq trailing flush failed (self-heals on next write or \
                     startup): {e}"
                );
            }
        });
    }
}

/// Whether [`export_best_effort`] finished (successfully or not) or was
/// deferred by a busy writer gate and still needs a flush.
#[derive(Debug, PartialEq, Eq)]
enum Flush {
    Done,
    Deferred,
}

/// A refusal is logged at `error!`: unlike an I/O failure it does not
/// self-heal — kg.nq and the store stay diverged until someone resolves the
/// file or restarts — so it must stand out. Transient failures stay `warn!`.
fn export_best_effort(
    store: &Store,
    data_dir: &Path,
    hook: Option<&ReconcileHook>,
    check: Option<&MergeCheck>,
    gate: Gate<'_>,
) -> Flush {
    match write_through_gated(store, data_dir, hook, check, gate) {
        Ok(WriteThrough::Exported) => {}
        Ok(WriteThrough::Reconciled { inserted, removed }) => tracing::info!(
            "[canonical] kg.nq changed on disk since the last sync; three-way merged it into \
             the store ({inserted} quad(s) inserted, {removed} removed) and re-exported"
        ),
        Ok(WriteThrough::Deferred) => {
            tracing::debug!(
                "[canonical] kg.nq changed on disk; reconcile deferred until a concurrent graph \
                 write finishes"
            );
            return Flush::Deferred;
        }
        Err(e) if e.is::<WriteThroughRefused>() => {
            tracing::error!("[canonical] kg.nq write-through refused: {e}")
        }
        Err(e) => tracing::warn!(
            "canonical kg.nq write-through failed (self-heals on next write or startup): {e}"
        ),
    }
    Flush::Done
}

fn hydrate(store: &Store, text: &str, mode: ImportMode) -> anyhow::Result<GraphImport> {
    import_graph(
        store,
        crate::export::ExportScope::Project,
        ImportFormat::NQuads,
        mode,
        text,
    )
}

fn read_optional(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => anyhow::bail!("read {}: {e}", path.display()),
    }
}

fn read_stamp(data_dir: &Path) -> Option<String> {
    std::fs::read_to_string(stamp_path(data_dir))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The base snapshot, only when it hashes to the stamp. A crash between the
/// base and stamp writes leaves a mismatch, which reads as "no base" (safe).
fn read_valid_base(data_dir: &Path, stamp: Option<&str>) -> Option<String> {
    let stamp = stamp?;
    let base = std::fs::read_to_string(base_path(data_dir)).ok()?;
    (sha256_hex(&base) == stamp).then_some(base)
}

/// Write `text` to a temp sibling of `path` and fsync it; the caller renames it into place.
fn write_temp(path: &Path, text: &str) -> anyhow::Result<PathBuf> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    std::fs::write(&tmp, text).map_err(|e| anyhow::anyhow!("write {}: {e}", tmp.display()))?;
    std::fs::File::open(&tmp)?.sync_all()?;
    Ok(tmp)
}

fn rename(tmp: &Path, target: &Path) -> anyhow::Result<()> {
    std::fs::rename(tmp, target)
        .map_err(|e| anyhow::anyhow!("rename {} -> {}: {e}", tmp.display(), target.display()))
}

/// Record a sync point: the base snapshot (`text`), then the stamp (`hash` of
/// `text`). Every stamp write goes through here, base first, so a valid stamp
/// always has its base and a torn pair reads as "no base".
fn write_sync_point(data_dir: &Path, text: &str, hash: &str) -> anyhow::Result<()> {
    let base = base_path(data_dir);
    rename(&write_temp(&base, text)?, &base)?;
    std::fs::write(stamp_path(data_dir), hash)
        .map_err(|e| anyhow::anyhow!("write {}: {e}", stamp_path(data_dir).display()))?;
    std::fs::File::open(stamp_path(data_dir))?.sync_all()?;
    std::fs::File::open(data_dir)?.sync_all()?;
    Ok(())
}

/// Write `kg.nq` atomically (temp file + rename) so a crash mid-write can never
/// leave a torn committed artifact, then record the sync point (base + stamp).
///
/// `read_hash` is the hash of the `kg.nq` the caller based its decision on
/// (`None`: absent). The file is re-checked just before the rename and nothing
/// is published if it changed, which shrinks the window in which an external
/// write (a `git pull`) could be clobbered to the re-check→rename gap.
fn write_canonical(
    data_dir: &Path,
    text: &str,
    hash: &str,
    read_hash: Option<&str>,
) -> anyhow::Result<()> {
    let target = canonical_path(data_dir);
    let tmp = write_temp(&target, text)?;
    let current = read_optional(&target)?.map(|t| sha256_hex(&t));
    if current.as_deref() != read_hash {
        let _ = std::fs::remove_file(&tmp);
        anyhow::bail!(
            "{} changed on disk during the export; left untouched (the next write or a restart \
             reconciles it)",
            target.display()
        );
    }
    rename(&tmp, &target)?;
    write_sync_point(data_dir, text, hash)
}

fn write_canonical_best_effort(data_dir: &Path, text: &str, hash: &str, read_hash: Option<&str>) {
    if let Err(e) = write_canonical(data_dir, text, hash, read_hash) {
        tracing::warn!("canonical kg.nq export failed (retried on next write): {e}");
    }
}

fn write_sync_point_best_effort(data_dir: &Path, text: &str, hash: &str) {
    if let Err(e) = write_sync_point(data_dir, text, hash) {
        tracing::warn!(
            "canonical sync point write failed ({} / {}): {e}",
            base_path(data_dir).display(),
            stamp_path(data_dir).display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "hash-a";
    const B: &str = "hash-b";
    const C: &str = "hash-c";

    #[test]
    fn nothing_when_no_text_and_empty_store() {
        assert_eq!(decide(None, A, true, None), StartupAction::Nothing);
    }

    #[test]
    fn adoption_exports_a_nonempty_store() {
        assert_eq!(decide(None, A, false, None), StartupAction::ExportText);
        // A stale stamp with no file behaves the same.
        assert_eq!(decide(None, A, false, Some(B)), StartupAction::ExportText);
    }

    #[test]
    fn fresh_clone_hydrates_from_text() {
        assert_eq!(
            decide(Some(A), B, true, None),
            StartupAction::HydrateReplace
        );
        assert_eq!(
            decide(Some(A), B, true, Some(A)),
            StartupAction::HydrateReplace
        );
    }

    #[test]
    fn in_sync_is_a_noop_and_missing_stamp_is_backfilled() {
        assert_eq!(decide(Some(A), A, false, Some(A)), StartupAction::Nothing);
        assert_eq!(decide(Some(A), A, false, None), StartupAction::StampOnly);
        assert_eq!(decide(Some(A), A, false, Some(B)), StartupAction::StampOnly);
    }

    #[test]
    fn git_pull_replaces_when_only_text_moved() {
        assert_eq!(
            decide(Some(B), A, false, Some(A)),
            StartupAction::HydrateReplace
        );
    }

    #[test]
    fn missed_export_rewrites_when_only_store_moved() {
        assert_eq!(
            decide(Some(A), B, false, Some(A)),
            StartupAction::ExportText
        );
    }

    #[test]
    fn divergence_merges_when_both_moved_or_stamp_missing() {
        assert_eq!(
            decide(Some(B), C, false, Some(A)),
            StartupAction::MergeDiverged
        );
        assert_eq!(
            decide(Some(B), C, false, None),
            StartupAction::MergeDiverged
        );
    }

    #[test]
    fn sha256_is_stable() {
        assert_eq!(sha256_hex(""), sha256_hex(""));
        assert_ne!(sha256_hex("a"), sha256_hex("b"));
        assert_eq!(sha256_hex("abc").len(), 64);
    }

    use oxigraph::model::{Literal, NamedNode, Quad};

    fn throttle_fixture(tag: &str) -> (Store, PathBuf) {
        let data_dir =
            std::env::temp_dir().join(format!("moosedev-throttle-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data_dir);
        std::fs::create_dir_all(&data_dir).unwrap();
        (Store::new().unwrap(), data_dir)
    }

    fn insert_record(store: &Store, n: usize) {
        let quad = Quad::new(
            NamedNode::new_unchecked(format!("urn:test:rec{n}")),
            NamedNode::new_unchecked("http://www.w3.org/2000/01/rdf-schema#label"),
            Literal::new_simple_literal(format!("rec{n}")),
            NamedNode::new_unchecked(crate::graph::PROJECT_KG_GRAPH_IRI),
        );
        store.insert(&quad).unwrap();
    }

    fn canonical_text(data_dir: &Path) -> String {
        std::fs::read_to_string(canonical_path(data_dir)).unwrap_or_default()
    }

    #[test]
    fn concurrent_exports_publish_complete_matching_text_and_stamp() {
        let (store, data_dir) = throttle_fixture("concurrent");
        let writers: Vec<_> = (0..8)
            .map(|n| {
                let store = store.clone();
                let data_dir = data_dir.clone();
                std::thread::spawn(move || {
                    insert_record(&store, n);
                    write_through(&store, &data_dir).unwrap();
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let text = canonical_text(&data_dir);
        for n in 0..8 {
            assert!(text.contains(&format!("rec{n}")));
        }
        assert_eq!(
            std::fs::read_to_string(stamp_path(&data_dir)).unwrap(),
            sha256_hex(&text)
        );
        let _ = std::fs::remove_dir_all(data_dir);
    }

    /// Without a tokio runtime there is nothing to defer on: every write —
    /// burst or not — falls back to the synchronous export.
    #[test]
    fn throttle_exports_synchronously_without_a_runtime() {
        let (store, data_dir) = throttle_fixture("sync");
        let throttle = WriteThrottle::new(Duration::from_secs(60));

        insert_record(&store, 1);
        throttle.note_write(&store, &data_dir);
        assert!(canonical_text(&data_dir).contains("rec1"));

        // Well within the window — a burst, but with no runtime it still lands.
        insert_record(&store, 2);
        throttle.note_write(&store, &data_dir);
        assert!(canonical_text(&data_dir).contains("rec2"));
    }

    /// The leading write exports immediately; writes inside the window skip the
    /// export until one trailing flush fires after the burst goes quiet.
    #[tokio::test]
    async fn throttle_coalesces_a_burst_into_one_trailing_export() {
        let (store, data_dir) = throttle_fixture("burst");
        let window = Duration::from_millis(150);
        let throttle = WriteThrottle::new(window);

        // Leading edge: exported synchronously.
        insert_record(&store, 1);
        throttle.note_write(&store, &data_dir);
        assert!(canonical_text(&data_dir).contains("rec1"));

        // Burst: no export until the very end.
        // Establish an event inside the test window. The leading durable export
        // can spend longer than the window waiting on fsync or another exporter;
        // that latency is not evidence that these next writes form a burst.
        *throttle.inner.last_write.lock().unwrap() = Some(Instant::now());
        insert_record(&store, 2);
        throttle.note_write(&store, &data_dir);
        insert_record(&store, 3);
        throttle.note_write(&store, &data_dir);
        let mid_burst = canonical_text(&data_dir);
        assert!(!mid_burst.contains("rec2"), "burst writes must defer");
        assert!(!mid_burst.contains("rec3"), "burst writes must defer");

        // After quiescence the single trailing flush lands everything.
        tokio::time::sleep(window * 4).await;
        let settled = canonical_text(&data_dir);
        assert!(settled.contains("rec2") && settled.contains("rec3"));
    }

    // ---- base snapshot + guarded write-through (Constraint c031d086) ----

    const STATUS: &str = "urn:test:status";

    fn lit_quad(subject: &str, predicate: &str, value: &str) -> Quad {
        Quad::new(
            NamedNode::new_unchecked(subject),
            NamedNode::new_unchecked(predicate),
            Literal::new_simple_literal(value),
            NamedNode::new_unchecked(crate::graph::PROJECT_KG_GRAPH_IRI),
        )
    }

    fn label(n: usize) -> Quad {
        lit_quad(
            &format!("urn:test:rec{n}"),
            "http://www.w3.org/2000/01/rdf-schema#label",
            &format!("rec{n}"),
        )
    }

    fn status(n: usize, value: &str) -> Quad {
        lit_quad(&format!("urn:test:rec{n}"), STATUS, value)
    }

    fn store_with(quads: &[Quad]) -> Store {
        let store = Store::new().unwrap();
        for quad in quads {
            store.insert(quad).unwrap();
        }
        store
    }

    fn has(store: &Store, quad: &Quad) -> bool {
        store.contains(quad).unwrap()
    }

    fn nquads(quads: &[Quad]) -> String {
        crate::export::canonical_nquads(quads.iter().cloned()).unwrap()
    }

    /// (kg.nq, base, stamp) bytes; `None` for a missing file.
    fn sync_files(data_dir: &Path) -> [Option<Vec<u8>>; 3] {
        [
            canonical_path(data_dir),
            base_path(data_dir),
            stamp_path(data_dir),
        ]
        .map(|p| std::fs::read(p).ok())
    }

    /// kg.nq, base and stamp all describe the same text, which is the store's export.
    fn assert_synced_to_store(store: &Store, data_dir: &Path) {
        let text = canonical_text(data_dir);
        assert_eq!(text, export_canonical_project(store).unwrap().text);
        assert_eq!(std::fs::read_to_string(base_path(data_dir)).unwrap(), text);
        assert_eq!(read_stamp(data_dir).unwrap(), sha256_hex(&text));
    }

    #[test]
    fn every_stamp_write_also_writes_a_matching_base() {
        // write_canonical (runtime export).
        let (store, dir) = throttle_fixture("base-export");
        insert_record(&store, 1);
        assert_eq!(write_through(&store, &dir).unwrap(), WriteThrough::Exported);
        assert_synced_to_store(&store, &dir);

        // HydrateReplace: a fresh clone stamps (and bases) the hydrated text.
        let text = nquads(&[label(1), label(2)]);
        let (fresh, dir) = throttle_fixture("base-hydrate");
        std::fs::write(canonical_path(&dir), &text).unwrap();
        let sync = sync_on_startup(&fresh, &dir).unwrap();
        assert_eq!(sync.action, StartupAction::HydrateReplace);
        assert_eq!(
            read_valid_base(&dir, read_stamp(&dir).as_deref()),
            Some(text.clone())
        );

        // StampOnly: store and text agree but there is no stamp yet.
        std::fs::remove_file(stamp_path(&dir)).unwrap();
        std::fs::remove_file(base_path(&dir)).unwrap();
        assert_eq!(
            sync_on_startup(&fresh, &dir).unwrap().action,
            StartupAction::StampOnly
        );
        assert_eq!(
            read_valid_base(&dir, read_stamp(&dir).as_deref()),
            Some(text.clone())
        );

        // Nothing: a data dir predating base snapshots gets one backfilled.
        std::fs::remove_file(base_path(&dir)).unwrap();
        assert_eq!(
            sync_on_startup(&fresh, &dir).unwrap().action,
            StartupAction::Nothing
        );
        assert_eq!(
            read_valid_base(&dir, read_stamp(&dir).as_deref()),
            Some(text)
        );
    }

    #[test]
    fn unchanged_file_is_plainly_exported() {
        let (store, dir) = throttle_fixture("unchanged");
        insert_record(&store, 1);
        write_through(&store, &dir).unwrap();
        insert_record(&store, 2);
        assert_eq!(write_through(&store, &dir).unwrap(), WriteThrough::Exported);
        assert!(canonical_text(&dir).contains("rec2"));
        assert_synced_to_store(&store, &dir);
    }

    #[test]
    fn external_change_is_reconciled_into_the_store() {
        let (store, dir) = throttle_fixture("reconcile");
        let store_base = [label(1), label(2)];
        for quad in &store_base {
            store.insert(quad).unwrap();
        }
        write_through(&store, &dir).unwrap();

        // `git pull`: the other side added rec9 and removed rec1's label.
        std::fs::write(canonical_path(&dir), nquads(&[label(2), label(9)])).unwrap();
        // A local capture, then its write-through.
        insert_record(&store, 3);
        let outcome = write_through(&store, &dir).unwrap();

        assert_eq!(
            outcome,
            WriteThrough::Reconciled {
                inserted: 1,
                removed: 1
            }
        );
        assert!(has(&store, &label(9)), "pulled quad lands in the store");
        assert!(!has(&store, &label(1)), "pulled removal is applied");
        assert!(has(&store, &label(2)) && has(&store, &label(3)));
        assert_synced_to_store(&store, &dir);
    }

    #[test]
    fn conflicting_external_change_is_refused_untouched() {
        let (store, dir) = throttle_fixture("conflict");
        store.insert(&label(1)).unwrap();
        store.insert(&status(1, "accepted")).unwrap();
        write_through(&store, &dir).unwrap();

        // Theirs retracted rec1; ours superseded it.
        std::fs::write(
            canonical_path(&dir),
            nquads(&[label(1), status(1, "retracted")]),
        )
        .unwrap();
        let before = sync_files(&dir);
        store.remove(&status(1, "accepted")).unwrap();
        store.insert(&status(1, "superseded")).unwrap();

        let err = write_through(&store, &dir).unwrap_err();
        assert!(err.is::<WriteThroughRefused>(), "{err}");
        let message = err.to_string();
        assert!(
            message.contains("changed on disk since the last sync"),
            "{message}"
        );
        assert!(message.contains("competing replacement"), "{message}");
        assert!(
            message.contains("\"rec1\""),
            "conflicts name the record: {message}"
        );
        assert!(message.contains("restart"), "{message}");
        assert_eq!(
            sync_files(&dir),
            before,
            "kg.nq/base/stamp are byte-unchanged"
        );
        assert!(
            has(&store, &status(1, "superseded")),
            "the store keeps the capture"
        );
    }

    #[test]
    fn conflict_markers_are_refused_untouched() {
        let (store, dir) = throttle_fixture("markers");
        insert_record(&store, 1);
        write_through(&store, &dir).unwrap();
        let base = canonical_text(&dir);
        std::fs::write(
            canonical_path(&dir),
            format!(
                "<<<<<<< ours\n{base}=======\n{}>>>>>>> theirs\n",
                nquads(&[label(9)])
            ),
        )
        .unwrap();
        let before = sync_files(&dir);

        insert_record(&store, 2);
        let err = write_through(&store, &dir).unwrap_err();
        assert!(err.is::<WriteThroughRefused>(), "{err}");
        assert!(err.to_string().contains("does not parse"), "{err}");
        assert_eq!(sync_files(&dir), before);
    }

    #[test]
    fn external_change_without_a_base_is_refused_untouched() {
        let (store, dir) = throttle_fixture("no-base");
        insert_record(&store, 1);
        write_through(&store, &dir).unwrap();
        std::fs::remove_file(base_path(&dir)).unwrap();
        std::fs::write(canonical_path(&dir), nquads(&[label(1), label(9)])).unwrap();
        let before = sync_files(&dir);

        insert_record(&store, 2);
        let err = write_through(&store, &dir).unwrap_err();
        assert!(err.is::<WriteThroughRefused>(), "{err}");
        assert!(err.to_string().contains("no valid base"), "{err}");
        assert_eq!(sync_files(&dir), before);
        assert!(!has(&store, &label(9)));
    }

    /// The reconcile hook runs between the snapshot and the delta, so a quad it
    /// inserts is exactly a capture that raced the export: it must survive the
    /// delta and reach the re-export.
    #[test]
    fn capture_racing_the_reconcile_survives_the_delta() {
        let (store, dir) = throttle_fixture("race");
        store.insert(&label(1)).unwrap();
        write_through(&store, &dir).unwrap();
        std::fs::write(canonical_path(&dir), nquads(&[label(9)])).unwrap();

        let racing = store.clone();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let hook: ReconcileHook = Arc::new(move |apply| {
            counted.fetch_add(1, Ordering::SeqCst);
            racing.insert(&label(5)).unwrap(); // lands after the snapshot
            apply()
        });
        let outcome = write_through_with(&store, &dir, Some(&hook), None).unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            outcome,
            WriteThrough::Reconciled {
                inserted: 1,
                removed: 1
            }
        );
        assert!(has(&store, &label(5)), "the racing capture survives");
        assert!(has(&store, &label(9)) && !has(&store, &label(1)));
        assert!(canonical_text(&dir).contains("rec5"));
        assert_synced_to_store(&store, &dir);
    }

    /// A capture that replaced the same status as the pull, after the snapshot
    /// but before the delta: applying the stale delta would leave BOTH statuses.
    /// The reconcile re-merges against the current state, which conflicts, so it
    /// refuses and nothing is applied or published.
    #[test]
    fn capture_competing_with_the_pull_after_the_snapshot_is_refused() {
        let (store, dir) = throttle_fixture("race-status");
        store.insert(&label(1)).unwrap();
        store.insert(&status(1, "accepted")).unwrap();
        write_through(&store, &dir).unwrap();
        std::fs::write(
            canonical_path(&dir),
            nquads(&[label(1), status(1, "superseded")]),
        )
        .unwrap();
        let before = sync_files(&dir);

        let racing = store.clone();
        let hook: ReconcileHook = Arc::new(move |apply| {
            // A retraction lands after the snapshot the delta was computed from.
            racing.remove(&status(1, "accepted")).unwrap();
            racing.insert(&status(1, "deprecated")).unwrap();
            apply()
        });
        let err = write_through_with(&store, &dir, Some(&hook), None).unwrap_err();

        assert!(err.is::<WriteThroughRefused>(), "{err}");
        assert!(err.to_string().contains("competing replacement"), "{err}");
        assert!(has(&store, &status(1, "deprecated")), "the capture stands");
        assert!(
            !has(&store, &status(1, "superseded")),
            "the stale delta was not applied: one status, not two"
        );
        assert_eq!(sync_files(&dir), before, "kg.nq/base/stamp untouched");
    }

    /// Base {1, 2}; the pull (T1) removed rec2; then, after the delta and
    /// before publication, a checkout restored the base. Returns the store
    /// (delta applied, plus a local rec3) and T1.
    fn refused_publication_fixture(tag: &str) -> (Store, PathBuf, String) {
        let (store, dir) = throttle_fixture(tag);
        store.insert(&label(1)).unwrap();
        store.insert(&label(2)).unwrap();
        write_through(&store, &dir).unwrap();
        let base = canonical_text(&dir);
        let pulled = nquads(&[label(1)]);
        std::fs::write(canonical_path(&dir), &pulled).unwrap();
        insert_record(&store, 3);

        let restore = (canonical_path(&dir), base.clone());
        let hook: ReconcileHook = Arc::new(move |apply| {
            apply()?;
            std::fs::write(&restore.0, &restore.1).unwrap(); // `git checkout`
            Ok(())
        });
        let err = write_through_with(&store, &dir, Some(&hook), None).unwrap_err();
        assert!(
            err.to_string()
                .contains("changed on disk during the export"),
            "{err}"
        );
        assert!(!has(&store, &label(2)), "the delta was applied");
        assert_eq!(canonical_text(&dir), base, "publication was refused");
        (store, dir, pulled)
    }

    #[test]
    fn refused_publication_leaves_the_sync_point_at_the_pulled_text() {
        let (_store, dir, pulled) = refused_publication_fixture("refused-sync-point");
        assert_eq!(
            std::fs::read_to_string(base_path(&dir)).unwrap(),
            pulled,
            "base is the text the store incorporated"
        );
        assert_eq!(read_stamp(&dir).unwrap(), sha256_hex(&pulled));
    }

    /// The restored base differs from the stamp (T1), so the next capture
    /// merges it instead of exporting over it: the revert re-adds rec2.
    #[test]
    fn write_after_a_refused_publication_honors_the_revert() {
        let (store, dir, _) = refused_publication_fixture("refused-next-write");
        insert_record(&store, 4);
        assert!(matches!(
            write_through(&store, &dir).unwrap(),
            WriteThrough::Reconciled { .. }
        ));
        for n in [1, 2, 3, 4] {
            assert!(has(&store, &label(n)), "rec{n}");
            assert!(
                canonical_text(&dir).contains(&format!("\"rec{n}\"")),
                "rec{n}"
            );
        }
        assert_synced_to_store(&store, &dir);
    }

    /// Crash after the sync point, before publication: startup sees text (the
    /// restored base) != stamp (T1) and store != stamp, and merges over T1.
    #[test]
    fn startup_after_a_refused_publication_honors_the_revert() {
        let (store, dir, _) = refused_publication_fixture("refused-startup");
        let sync = sync_on_startup(&store, &dir).unwrap();
        assert_eq!(sync.action, StartupAction::MergeDiverged);
        for n in [1, 2, 3] {
            assert!(has(&store, &label(n)), "rec{n}");
        }
        assert_synced_to_store(&store, &dir);
    }

    #[test]
    fn delta_against_an_older_snapshot_spares_newer_quads() {
        let snapshot = [label(1), label(2)];
        let target = [label(1), label(3)];
        let store = store_with(&[label(1), label(2), label(7)]); // rec7 is newer
        apply_delta(&store, &Delta::between(&snapshot, &target)).unwrap();
        assert!(has(&store, &label(1)) && has(&store, &label(3)) && has(&store, &label(7)));
        assert!(!has(&store, &label(2)));
    }

    /// The other side asserted an edge this store only had as reasoner-inferred:
    /// the inference tag must go, or the export would keep excluding it.
    #[test]
    fn delta_insert_of_a_locally_inferred_quad_makes_it_asserted() {
        let inferred = label(4);
        let store = store_with(&[label(1), inferred.clone()]);
        for tag in crate::provenance::reasoner_inference_quads(
            std::slice::from_ref(&inferred),
            chrono::Utc::now(),
        ) {
            store.insert(&tag).unwrap();
        }
        assert!(!export_canonical_project(&store)
            .unwrap()
            .text
            .contains("rec4"));

        let snapshot = [label(1)];
        let target = [label(1), inferred.clone()];
        apply_delta(&store, &Delta::between(&snapshot, &target)).unwrap();
        assert!(export_canonical_project(&store)
            .unwrap()
            .text
            .contains("rec4"));
    }

    #[test]
    fn throttle_runs_the_reconcile_hook_on_an_external_change() {
        let (store, dir) = throttle_fixture("throttle-hook");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let throttle = WriteThrottle::new(Duration::from_secs(60)).with_reconcile_hook(Arc::new(
            move |apply| {
                counted.fetch_add(1, Ordering::SeqCst);
                apply()
            },
        ));
        insert_record(&store, 1);
        throttle.note_write(&store, &dir);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a plain export skips the hook"
        );

        std::fs::write(canonical_path(&dir), nquads(&[label(1), label(9)])).unwrap();
        insert_record(&store, 2);
        throttle.note_write(&store, &dir);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(has(&store, &label(9)));
        assert_synced_to_store(&store, &dir);
    }

    // ---- writer gate: a reconcile never interleaves with a host writer ----

    /// rec1 `accepted` exported; then a pull supersedes it on disk. Returns the
    /// store, data dir, a gated throttle (window `window`, hook counting its
    /// calls), the gate and the call counter.
    fn gated_fixture(
        tag: &str,
        window: Duration,
    ) -> (
        Store,
        PathBuf,
        WriteThrottle,
        Arc<Mutex<()>>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (store, dir) = throttle_fixture(tag);
        store.insert(&label(1)).unwrap();
        store.insert(&status(1, "accepted")).unwrap();
        write_through(&store, &dir).unwrap();
        std::fs::write(
            canonical_path(&dir),
            nquads(&[label(1), status(1, "superseded")]),
        )
        .unwrap();
        let gate = Arc::new(Mutex::new(()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let throttle = WriteThrottle::new(window)
            .with_reconcile_hook(Arc::new(move |apply| {
                counted.fetch_add(1, Ordering::SeqCst);
                apply()
            }))
            .with_writer_gate(gate.clone());
        (store, dir, throttle, gate, calls)
    }

    fn statuses(store: &Store) -> Vec<String> {
        let mut found: Vec<String> = ["accepted", "superseded", "deprecated"]
            .into_iter()
            .filter(|value| has(store, &status(1, value)))
            .map(str::to_string)
            .collect();
        found.sort();
        found
    }

    /// A runtime the trailing flush can run on while the test thread blocks.
    fn flush_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    /// Take `gate` on another thread, run `while_held` there once it is held,
    /// and keep it until `release` is sent.
    fn hold_gate(
        gate: Arc<Mutex<()>>,
        while_held: impl FnOnce() + Send + 'static,
    ) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = gate.lock().unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            while_held();
        });
        held_rx.recv().unwrap();
        (release_tx, holder)
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// While a host writer holds the gate, the reconcile defers and touches
    /// nothing — not even after the window passes; once the gate is released
    /// the trailing flush reconciles.
    #[test]
    fn gated_reconcile_defers_until_the_gate_is_released() {
        let window = Duration::from_millis(100);
        let (store, dir, throttle, gate, calls) = gated_fixture("gate-defer", window);
        let before = sync_files(&dir);
        let runtime = flush_runtime();
        let _enter = runtime.enter();
        let (release, holder) = hold_gate(gate, || {});

        insert_record(&store, 2); // an isolated write: the leading-edge export
        throttle.note_write(&store, &dir);
        assert_eq!(
            sync_files(&dir),
            before,
            "deferred: kg.nq/base/stamp untouched"
        );
        assert_eq!(statuses(&store), ["accepted"], "deferred: nothing applied");
        std::thread::sleep(window * 5);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "the flush waits on the gate"
        );
        assert_eq!(sync_files(&dir), before, "still untouched while held");

        release.send(()).unwrap();
        holder.join().unwrap();
        // Wait for the whole publication: kg.nq is renamed first, then the
        // base and stamp are written, so kg.nq alone can be ahead of them.
        wait_until("the trailing reconcile", || {
            let text = canonical_text(&dir);
            calls.load(Ordering::SeqCst) == 1
                && text.contains("rec2")
                && std::fs::read_to_string(base_path(&dir)).ok().as_deref() == Some(&text)
                && read_stamp(&dir).as_deref() == Some(sha256_hex(&text).as_str())
        });
        assert_eq!(statuses(&store), ["superseded"]);
        assert!(has(&store, &label(2)), "the local write survives");
        assert_synced_to_store(&store, &dir);
    }

    /// The original race: a retraction read `accepted` under the gate, the
    /// reconcile tried to commit the pulled `superseded`, then the retraction
    /// committed `deprecated` from its stale read. Ungated, the reconcile
    /// commits first and the record ends with two statuses. Gated, the
    /// reconcile defers until the retraction is done, then sees it and refuses.
    #[test]
    fn reconcile_cannot_commit_inside_a_writers_read_then_write() {
        let window = Duration::from_millis(100);
        let (store, dir, throttle, gate, calls) = gated_fixture("gate-race", window);
        let before = sync_files(&dir);
        let runtime = flush_runtime();
        let _enter = runtime.enter();

        let retraction = store.clone();
        let (release, holder) = hold_gate(gate, move || {
            // Commit from the preflight read taken under the gate.
            let mut txn = retraction.start_transaction().unwrap();
            txn.remove(status(1, "accepted").as_ref());
            txn.insert(status(1, "deprecated").as_ref());
            txn.commit().unwrap();
        });
        assert_eq!(
            statuses(&store),
            ["accepted"],
            "the retraction's preflight read"
        );

        // Another write's write-through attempts the reconcile mid-retraction.
        insert_record(&store, 2);
        throttle.note_write(&store, &dir);
        assert_eq!(statuses(&store), ["accepted"], "the reconcile deferred");
        assert_eq!(sync_files(&dir), before);

        release.send(()).unwrap();
        holder.join().unwrap();
        // The flush now merges base `accepted` / ours `deprecated` / theirs
        // `superseded`: a conflict, refused before the hook runs.
        std::thread::sleep(window * 6);
        assert_eq!(statuses(&store), ["deprecated"], "one status, not two");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "nothing was applied");
        assert_eq!(
            sync_files(&dir),
            before,
            "refused: kg.nq/base/stamp untouched"
        );
        let err = write_through(&store, &dir).unwrap_err();
        assert!(err.is::<WriteThroughRefused>(), "{err}");
    }

    /// A writer that writes through from inside its own critical section (the
    /// gate held by this very thread) must not deadlock: the reconcile defers.
    /// With no runtime to retry on it is refused, untouched; the next write
    /// after release reconciles.
    #[test]
    fn gated_reconcile_without_a_runtime_refuses_then_retries_on_the_next_write() {
        let (store, dir, throttle, gate, calls) =
            gated_fixture("gate-no-runtime", Duration::from_secs(60));
        let before = sync_files(&dir);
        {
            let _held = gate.lock().unwrap();
            insert_record(&store, 2);
            throttle.note_write(&store, &dir);
            assert_eq!(sync_files(&dir), before, "refused: untouched");
            assert_eq!(statuses(&store), ["accepted"]);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
        insert_record(&store, 3); // a burst write: no runtime, so exported now
        throttle.note_write(&store, &dir);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(statuses(&store), ["superseded"]);
        assert_synced_to_store(&store, &dir);
    }

    // ---- the SHACL merge check (the `merge-kg` driver's) ----

    const CODE: &str = "https://trivyn.io/ontologies/software/code#";
    const ENTITY: &str = "urn:test:fn";
    const GLUE: &str = "urn:test:role/glue";
    const BOUNDARY: &str = "urn:test:role/boundary";

    fn code_quad(subject: &str, local: &str, object: impl Into<oxigraph::model::Term>) -> Quad {
        Quad::new(
            NamedNode::new_unchecked(subject),
            NamedNode::new_unchecked(format!("{CODE}{local}")),
            object,
            NamedNode::new_unchecked(crate::graph::PROJECT_KG_GRAPH_IRI),
        )
    }

    fn typed_code(subject: &str, class: &str) -> Quad {
        Quad::new(
            NamedNode::new_unchecked(subject),
            NamedNode::new_unchecked(moose::RDF_TYPE),
            NamedNode::new_unchecked(format!("{CODE}{class}")),
            NamedNode::new_unchecked(crate::graph::PROJECT_KG_GRAPH_IRI),
        )
    }

    /// A CodeEntity carrying what CodeEntityShape requires, with no role, and two
    /// CodeRole individuals (the merge driver's `role_interaction` base).
    fn role_base() -> Vec<Quad> {
        let string = Literal::new_simple_literal;
        vec![
            typed_code(ENTITY, "CodeEntity"),
            lit_quad(
                ENTITY,
                "http://www.w3.org/2000/01/rdf-schema#label",
                "entity fn",
            ),
            code_quad(ENTITY, "hasSubstrateSymbol", string("scip . fn().")),
            code_quad(ENTITY, "hasEntityKind", string("Function")),
            typed_code(GLUE, "CodeRole"),
            typed_code(BOUNDARY, "CodeRole"),
        ]
    }

    fn plays(role: &str) -> Quad {
        code_quad(ENTITY, "playsRole", NamedNode::new_unchecked(role))
    }

    /// The real SHACL check (loaded from the shipped ontologies), counting its calls.
    fn counted_shacl_check() -> (MergeCheck, Arc<std::sync::atomic::AtomicUsize>) {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ontologies");
        let checker = crate::merge_shacl::ShaclChecker::from_ontology_dir(&dir).unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let check: MergeCheck = Arc::new(move |result, ours, theirs| {
            counted.fetch_add(1, Ordering::SeqCst);
            checker.new_violations(result, ours, theirs)
        });
        (check, calls)
    }

    /// `role_base` exported and synced; then a `git pull` recategorizes the
    /// entity to `boundary` on disk.
    fn pulled_role(tag: &str) -> (Store, PathBuf) {
        let (store, dir) = throttle_fixture(tag);
        for quad in role_base() {
            store.insert(&quad).unwrap();
        }
        write_through(&store, &dir).unwrap();
        let mut pulled = role_base();
        pulled.push(plays(BOUNDARY));
        std::fs::write(canonical_path(&dir), nquads(&pulled)).unwrap();
        (store, dir)
    }

    fn assert_refused_for_max_count(err: anyhow::Error) {
        assert!(err.is::<WriteThroughRefused>(), "{err}");
        let message = err.to_string();
        assert!(
            message.contains(
                "\"entity fn\": new SHACL violation: MaxCountConstraintComponent on playsRole"
            ),
            "{message}"
        );
    }

    /// The local store recategorizes the entity to `glue` while the pull made it
    /// `boundary`: each side conforms and the structural merge is clean, but
    /// the union breaks `playsRole`'s `sh:maxCount 1`. With the check the
    /// reconcile is refused untouched; without one it is structural only.
    #[test]
    fn reconcile_introducing_a_shacl_violation_is_refused_untouched() {
        let (store, dir) = pulled_role("shacl-refused");
        store.insert(&plays(GLUE)).unwrap();
        let before = sync_files(&dir);
        let (check, calls) = counted_shacl_check();

        let err = write_through_with(&store, &dir, None, Some(&check)).unwrap_err();
        assert_refused_for_max_count(err);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(sync_files(&dir), before, "kg.nq/base/stamp untouched");
        assert!(has(&store, &plays(GLUE)), "the store keeps the capture");
        assert!(!has(&store, &plays(BOUNDARY)), "nothing was applied");

        // Structural only (plain write_through): the same merge lands.
        assert!(matches!(
            write_through(&store, &dir).unwrap(),
            WriteThrough::Reconciled { inserted: 1, .. }
        ));
        assert!(has(&store, &plays(GLUE)) && has(&store, &plays(BOUNDARY)));
    }

    /// The first merge (snapshot: no local role) is clean and conforms; a
    /// capture setting `glue` lands after the snapshot, so the reconcile
    /// recomputes inside the transaction. The recomputed merge must be checked
    /// too: it introduces the violation, so nothing is applied.
    #[test]
    fn shacl_check_covers_the_merge_recomputed_under_the_transaction() {
        let (store, dir) = pulled_role("shacl-recompute");
        let before = sync_files(&dir);
        let (check, calls) = counted_shacl_check();
        let racing = store.clone();
        let hook: ReconcileHook = Arc::new(move |apply| {
            racing.insert(&plays(GLUE)).unwrap(); // lands after the snapshot
            apply()
        });

        let err = write_through_with(&store, &dir, Some(&hook), Some(&check)).unwrap_err();
        assert_refused_for_max_count(err);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "checked first outside the locks, then again on the recompute"
        );
        assert_eq!(sync_files(&dir), before, "kg.nq/base/stamp untouched");
        assert!(has(&store, &plays(GLUE)), "the racing capture stands");
        assert!(
            !has(&store, &plays(BOUNDARY)),
            "the recomputed delta was not applied"
        );
    }

    /// A conforming merge passes the check and reconciles as before.
    #[test]
    fn reconcile_passing_the_shacl_check_lands() {
        let (store, dir) = pulled_role("shacl-clean");
        insert_record(&store, 1);
        let (check, calls) = counted_shacl_check();
        assert_eq!(
            write_through_with(&store, &dir, None, Some(&check)).unwrap(),
            WriteThrough::Reconciled {
                inserted: 1,
                removed: 0
            }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(has(&store, &plays(BOUNDARY)) && has(&store, &label(1)));
        assert_synced_to_store(&store, &dir);
    }

    /// A check that cannot run refuses the reconcile (fail closed), untouched.
    #[test]
    fn failing_shacl_check_refuses_untouched() {
        let (store, dir) = pulled_role("shacl-error");
        let before = sync_files(&dir);
        let check: MergeCheck = Arc::new(|_, _, _| anyhow::bail!("ontologies unavailable"));
        let err = write_through_with(&store, &dir, None, Some(&check)).unwrap_err();
        assert!(err.is::<WriteThroughRefused>(), "{err}");
        assert!(
            err.to_string()
                .contains("could not be checked: ontologies unavailable"),
            "{err}"
        );
        assert_eq!(sync_files(&dir), before);
        assert!(!has(&store, &plays(BOUNDARY)));
    }

    /// Both sides moved: theirs superseded rec1 and dropped rec2; ours added
    /// rec3. With a valid base, the three-way merge keeps every intent — no
    /// status resurrection, no re-added removal.
    fn diverged_fixture(tag: &str) -> (Store, PathBuf) {
        let (store, dir) = throttle_fixture(tag);
        for quad in [label(1), status(1, "accepted"), label(2)] {
            store.insert(&quad).unwrap();
        }
        write_through(&store, &dir).unwrap();
        insert_record(&store, 3);
        std::fs::write(
            canonical_path(&dir),
            nquads(&[label(1), status(1, "superseded")]),
        )
        .unwrap();
        (store, dir)
    }

    #[test]
    fn startup_divergence_with_a_base_merges_three_way() {
        let (store, dir) = diverged_fixture("diverged-base");
        let sync = sync_on_startup(&store, &dir).unwrap();
        assert_eq!(sync.action, StartupAction::MergeDiverged);
        assert!(has(&store, &status(1, "superseded")));
        assert!(
            !has(&store, &status(1, "accepted")),
            "no resurrected status"
        );
        assert!(!has(&store, &label(2)), "theirs' removal stays removed");
        assert!(has(&store, &label(3)), "ours' addition is kept");
        assert_synced_to_store(&store, &dir);
    }

    #[test]
    fn startup_divergence_without_a_base_falls_back_to_union() {
        let (store, dir) = diverged_fixture("diverged-union");
        std::fs::remove_file(base_path(&dir)).unwrap();
        let sync = sync_on_startup(&store, &dir).unwrap();
        assert_eq!(sync.action, StartupAction::MergeDiverged);
        // The union keeps everything, including what theirs removed.
        for quad in [
            status(1, "superseded"),
            status(1, "accepted"),
            label(2),
            label(3),
        ] {
            assert!(has(&store, &quad), "{quad}");
        }
        assert_synced_to_store(&store, &dir);
    }

    #[test]
    fn startup_divergence_with_conflicts_falls_back_to_union() {
        let (store, dir) = diverged_fixture("diverged-conflict");
        // Ours also replaced rec1's status, competing with theirs.
        store.remove(&status(1, "accepted")).unwrap();
        store.insert(&status(1, "retracted")).unwrap();
        sync_on_startup(&store, &dir).unwrap();
        assert!(has(&store, &status(1, "superseded")) && has(&store, &status(1, "retracted")));
        assert!(
            has(&store, &label(2)),
            "union fallback re-adds theirs' removal"
        );
        assert_synced_to_store(&store, &dir);
    }
}
