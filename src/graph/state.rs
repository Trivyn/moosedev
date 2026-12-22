//! Server state, ontology/index bootstrap, and lazy GROWL enrichment.
//! This module owns long-lived graph services and calls sibling modules only for focused primitives.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use moose::chat::session_db::SessionDb;
use moose::embeddings::vec_store::VecStore;
use moose::embeddings::{default_backbone, embed_and_index_instance, InstanceVecStore};
use moose::entity_index::EntityIndexCache;
use moose::kg::{AssertionLiteral, DatatypeAssertion};
use moose::moose_ontology::MooseOntologyCache;
use moose::traits::{ChatConfig, EngineConfig};
use moose::types::{CompactVocabulary, FallbackPolicy, HybridConfig, LlmAssistLevel, WalkBudgets};
use oxigraph::model::NamedNode;
use oxigraph::store::Store;

use crate::code::substrate::{Substrate, SubstrateIdentity, SubstrateMeta};
use crate::llm::{LlmConfig, OpenAiCompatClient};
use crate::ontology::{self, MooseDevOntologyResolver};

use super::capture::require_information_record;
use super::context::{first_literal, list_instances};
use super::relations::{build_relation_catalogue, RelationCatalogue};
use super::util::{datatype_property_iri, iri_by_local_name, object_property_iri};
use super::PROJECT_KG_GRAPH_IRI;

/// Local names (in the architecture ontology) of the datatype properties the
/// capture tool populates. The code couples to the ontology only by these stable
/// local names — the full IRIs (namespace included) are resolved from the loaded
/// vocabulary at bootstrap, so the ontology can be regenerated under a different
/// namespace with no code change.
///
const CAPTURE_TITLE_LOCAL: &str = "hasTitle";
const CAPTURE_DESCRIPTION_LOCAL: &str = "hasDescription";
const CAPTURE_STATUS_LOCAL: &str = "hasLifecycleStatus";
const CAPTURE_AUTHOR_LOCAL: &str = "hasAuthor";
const CAPTURE_TIMESTAMP_LOCAL: &str = "hasTimestamp";
const CAPTURE_IDEMPOTENCY_KEY_LOCAL: &str = "hasIdempotencyKey";
const CAPTURE_REQUEST_HASH_LOCAL: &str = "hasRequestHash";
pub(crate) const LABEL_PROPERTY_LOCAL: &str = "labelProperty";
pub(crate) const DEFAULT_LIFECYCLE_STATUS: &str = "accepted";
pub(crate) const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";

/// The canonical write-through's reconcile hook: refresh what
/// [`AppState::note_project_write`] and the raw HTTP import refresh, after a
/// runtime `git pull` was merged into the store behind AppState's caches.
///
/// The throttle runs this hook holding the proposal-write lock (its writer
/// gate, see [`crate::canonical::WriteThrottle::with_writer_gate`]), so the
/// reconcile cannot commit between a lifecycle/capture writer's preflight read
/// and its write. The store delta runs under the enrichment lock, so an
/// enrichment computed from the pre-merge graph cannot commit after it
/// (re-tagging a newly asserted quad as inferred, or clearing the stale flag
/// set here). `apply` itself runs in a store transaction (the store's writer
/// lock).
///
/// Lock order: proposal-write lock → canonical export lock → enrichment lock →
/// store transaction. Proposal writers take enrichment inside the proposal lock
/// (`retire_component`, `unrelate`) and write through (export lock) from
/// inside it (`proposals.rs`, `capture_decision_point`, the HTTP import);
/// enrichment never takes the proposal lock, and nothing takes the enrichment
/// lock inside a store transaction. The one inverted edge — the synchronous
/// export reaching the gate under the export lock — is a try-lock that defers
/// rather than waits. After releasing the enrichment lock, the hook
/// invalidates the ADR memo and bumps the generation together. It cannot
/// call `note_project_write` while the throttle holds the export lock.
///
/// Dense (instance) vectors are not refreshed: records pulled at runtime are
/// found lexically but not by the dense seed channel until the next restart
/// reconciles the instance index. Acceptable for a rare path.
fn reconcile_hook(
    entity_index: &Arc<EntityIndexCache>,
    inferred_stale: &Arc<std::sync::atomic::AtomicBool>,
    project_write_generation: &Arc<AtomicU64>,
    enrich_lock: &Arc<std::sync::Mutex<()>>,
    adr_memo: &Arc<crate::adrs::AdrSetMemo>,
) -> crate::canonical::ReconcileHook {
    let entity_index = entity_index.clone();
    let inferred_stale = inferred_stale.clone();
    let project_write_generation = project_write_generation.clone();
    let enrich_lock = enrich_lock.clone();
    let adr_memo = adr_memo.clone();
    Arc::new(move |apply| {
        {
            let _enrich_guard = enrich_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            apply()?;
            inferred_stale.store(true, Ordering::Release);
        }
        entity_index.invalidate_graph(PROJECT_KG_GRAPH_IRI);
        adr_memo.invalidate(|| {
            project_write_generation.fetch_add(1, Ordering::Release);
        });
        Ok(())
    })
}

/// The canonical reconcile's merge check: the `merge-kg` driver's SHACL check
/// ([`crate::merge_shacl::ShaclChecker::new_violations`]), so a runtime `git pull`
/// is refused when merging it would introduce a violation, just as `git merge`
/// would be.
///
/// The checker copies the ontology and shape graphs out of the live store, which
/// bootstrap loaded them into, on the first check, and keeps them. It validates
/// in its own in-memory store, never the live one, so it is safe inside the
/// reconcile's store transaction. Its swap lock is a leaf: nothing is taken
/// under it. The common path checks under the export lock only; a merge
/// recomputed inside the transaction is checked there too (rare).
fn merge_shacl_check(store: &Store) -> crate::canonical::MergeCheck {
    let live = store.clone();
    let checker = std::sync::OnceLock::new();
    Arc::new(move |result, ours, theirs| {
        let checker = match checker.get() {
            Some(checker) => checker,
            None => {
                let built = crate::merge_shacl::ShaclChecker::from_store(&live)?;
                checker.get_or_init(|| built)
            }
        };
        checker.new_violations(result, ours, theirs)
    })
}

/// Open the persistent Oxigraph store under a MOOSEDev data directory.
pub fn open_store(data_dir: &Path) -> anyhow::Result<Store> {
    Store::open(data_dir.join("kg")).map_err(|e| anyhow::anyhow!("open persistent store: {e}"))
}

fn initial_project_root(data_dir: &Path) -> PathBuf {
    let data_dir = data_dir
        .canonicalize()
        .unwrap_or_else(|_| data_dir.to_path_buf());
    if data_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == ".moosedev" || name == "data")
    {
        data_dir
            .parent()
            .filter(|parent| parent.parent().is_some())
            .unwrap_or(data_dir.as_path())
            .to_path_buf()
    } else {
        data_dir
    }
}

/// Architecture-ontology predicate IRIs the capture tool writes, resolved from
/// the loaded vocabulary at bootstrap by local name (see the `CAPTURE_*_LOCAL`
/// constants). Resolving up front fails fast if the ontology lacks an expected
/// property and keeps the volatile namespace out of the code.
#[derive(Debug, Clone)]
pub struct CapturePredicates {
    pub title: String,
    pub description: String,
    pub status: String,
    pub author: String,
    pub timestamp: String,
    pub idempotency_key: String,
    pub request_hash: String,
}

impl CapturePredicates {
    /// Whether `predicate` identifies the creating request rather than saying
    /// anything about the project. Readers that list every property skip these.
    pub(crate) fn is_request_identity(&self, predicate: &str) -> bool {
        predicate == self.idempotency_key || predicate == self.request_hash
    }

    fn resolve(vocab: &CompactVocabulary) -> anyhow::Result<Self> {
        Ok(Self {
            title: datatype_property_iri(vocab, CAPTURE_TITLE_LOCAL)?,
            description: datatype_property_iri(vocab, CAPTURE_DESCRIPTION_LOCAL)?,
            status: datatype_property_iri(vocab, CAPTURE_STATUS_LOCAL)?,
            author: datatype_property_iri(vocab, CAPTURE_AUTHOR_LOCAL)?,
            timestamp: datatype_property_iri(vocab, CAPTURE_TIMESTAMP_LOCAL)?,
            idempotency_key: datatype_property_iri(vocab, CAPTURE_IDEMPOTENCY_KEY_LOCAL)?,
            request_hash: datatype_property_iri(vocab, CAPTURE_REQUEST_HASH_LOCAL)?,
        })
    }
}

/// Callback that requests a debounced substrate rebuild for a saved
/// repo-relative path.
pub type ReindexNudger = Box<dyn Fn(&str) + Send + Sync>;

/// Long-lived server state: the durable store, the entity-index cache MOOSE keeps
/// coherent on write, loaded vocabularies, the query `EngineConfig`, and the LLM
/// sensor + ontology resolver used by the query pipeline.
pub struct AppState {
    pub store: Store,
    pub entity_index: Arc<EntityIndexCache>,
    /// Instance (ABox) dense vector index — the dense seed channel for
    /// `get_relevant_context`. A durable, model-stamped store opened by
    /// `build_instance_index`, reconciled incrementally at startup (only records
    /// not already persisted are embedded) and kept coherent on write by
    /// `index_record`. Bootstrap installs an empty ephemeral placeholder (so the
    /// hybrid seed soft-falls to pure BM25) until the durable store is opened.
    pub instance_store: Arc<InstanceVecStore>,
    pub moose_cache: Arc<MooseOntologyCache>,
    pub arch_vocab: CompactVocabulary,
    /// Code vocabulary kept separate so code classes stay out of capture kinds,
    /// the dense instance index, and `get_relevant_context` seeding.
    pub code_vocab: CompactVocabulary,
    pub capture: CapturePredicates,
    /// Object-property domain/range table from the SHACL shapes, built once at
    /// bootstrap. The legality source for relation writes (`relate` + inline
    /// capture) and candidate enumeration for the link-suggester.
    pub catalogue: RelationCatalogue,
    /// Ontology embedding vectors (L2 alignment tier); `None` until
    /// `build_alignment_index` runs. Also mirrored into `engine_config`.
    pub vector_store: Option<Arc<VecStore>>,
    /// The architecture ontology's reasoner oracle (entailed taxonomy, refutation),
    /// which MOOSE class alignment requires since 0.12. `None` until
    /// `build_alignment_index` runs, like `vector_store`.
    pub ontology_oracle: Option<Arc<moose::reasoning::OntologyOracle>>,
    /// MOOSE's bounded SPARQL engine (moose-mcp), shared by every MCP
    /// connection so they share one concurrency limit (see [`crate::sparql`]).
    pub(crate) sparql_tools: Arc<moose_mcp::MooseTools>,
    pub engine_config: EngineConfig,
    pub llm: OpenAiCompatClient,
    /// True only when `MOOSEDEV_LLM_BASE_URL` explicitly opts into an LLM provider.
    pub llm_configured: bool,
    /// Loaded provider/model context capacity. Story uses a conservative
    /// fraction as its complete request budget rather than trying to fill it.
    pub llm_context_window_tokens: usize,
    pub ontology_resolver: MooseDevOntologyResolver,
    pub model: String,
    /// Durable multi-turn MOOSE chat sessions, enabled by the shared backend for
    /// the human web UI.
    pub session_db: Option<Arc<SessionDb>>,
    /// Data dir (the persistent KG store and the built vector DB live here).
    pub data_dir: PathBuf,
    /// Canonical repository identity used by project-owned file features.
    project_root: RwLock<PathBuf>,
    /// Project-scoped, bounded grants for opaque Story comprehension checks.
    pub(crate) story_checks: std::sync::Mutex<crate::stories::StoryCheckRegistry>,
    /// Successful, presentation-only Story narration projections.
    pub(crate) story_narrations: crate::stories::StoryNarrationCache,
    /// Best-effort code substrate. Absent when no index has been built; position-
    /// based tools degrade with honest errors instead of blocking server startup.
    substrate: RwLock<Option<Arc<Substrate>>>,
    /// Repository to use for disk-backed loads, retained even when startup
    /// precedes the first completed index publication.
    substrate_repo_root: RwLock<Option<PathBuf>>,
    /// Serializes disk-backed substrate reloads after `moosedev index` updates
    /// the on-disk manifest. The getter does no watcher or background work.
    substrate_reload_lock: std::sync::Mutex<()>,
    /// A broken immutable generation is attempted once, then skipped until the
    /// manifest identity changes. This prevents every hover request and LSP
    /// poll from repeating the same failed load and warning.
    failed_substrate_generation: std::sync::Mutex<Option<SubstrateIdentity>>,
    /// Editor-facing surfaces post save nudges here; the serve path installs
    /// the daemon-global reindex scheduler's entry point. Unset (no-op nudges)
    /// outside serve.
    reindex_nudger: RwLock<Option<ReindexNudger>>,
    /// Set true by any write that changes the project graph; drained by
    /// [`AppState::ensure_enriched`] before a read, so GROWL re-materializes the
    /// inferred inverse/subproperty edges lazily — one pass per capture burst.
    /// Shared (`Arc`) with the canonical reconcile hook, as are the generation,
    /// the enrichment lock and the ADR memo.
    pub inferred_stale: Arc<std::sync::atomic::AtomicBool>,
    /// Monotonic signal for consumers that need to observe project-graph writes.
    project_write_generation: Arc<AtomicU64>,
    /// Keeps the committed canonical text (`kg.nq`) in step with project-graph
    /// writes: isolated captures export synchronously, bulk bursts coalesce to
    /// a single trailing export once the burst goes quiet.
    canonical_throttle: crate::canonical::WriteThrottle,
    /// Serializes enrichment so concurrent reads enrich at most once.
    enrich_lock: Arc<std::sync::Mutex<()>>,
    /// Serializes ratification-queue check-and-write transitions. Oxigraph
    /// transactions make each individual write atomic, while this lock keeps
    /// proposal deduplication, judgment-axis exclusivity, and queue lifecycle
    /// preconditions in the same critical section as their writes. Shared with
    /// the canonical throttle as its writer gate, so a runtime `kg.nq`
    /// reconcile never commits inside such a section.
    proposal_write_lock: Arc<std::sync::Mutex<()>>,
    /// Memo of the last rendered ADR set, keyed on `project_write_generation`
    /// (see [`crate::adrs::generate_adr_set_cached`]).
    pub adr_memo: Arc<crate::adrs::AdrSetMemo>,
    /// The address the HTTP UI is currently serving, published by
    /// `spawn_http_if_enabled` and withdrawn if that task ends. Workbench-URL
    /// rendering reads this — never the crash-stale `http.addr` hint used by
    /// identity-verifying cross-process consumers.
    http_addr: RwLock<Option<std::net::SocketAddr>>,
}

impl AppState {
    /// Open the persistent store, initialize MOOSE, load the shipped domain
    /// ontologies + SHACL shape graphs from `ontology_dir`, resolve the capture
    /// predicates from the loaded vocabulary, build the entity-index cache, and
    /// assemble the query engine configuration (LLM endpoint + assist level read
    /// from the environment).
    pub fn bootstrap(data_dir: &Path, ontology_dir: &Path) -> anyhow::Result<Self> {
        Self::bootstrap_with_llm_config(data_dir, ontology_dir, LlmConfig::from_env()?)
    }

    /// Variant of [`bootstrap`](Self::bootstrap) for tests and embedded hosts
    /// that already resolved LLM configuration.
    #[doc(hidden)]
    pub fn bootstrap_with_llm_config(
        data_dir: &Path,
        ontology_dir: &Path,
        llm_cfg: LlmConfig,
    ) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| anyhow::anyhow!("create data dir {}: {e}", data_dir.display()))?;
        let store = open_store(data_dir)?;
        // Reconcile the committed canonical text (kg.nq) with the freshly opened
        // store before anything downstream reads it — the text is the committed
        // source of truth and this store a derived cache (Requirement d459cac2).
        // Fatal when the file exists but cannot be loaded (e.g. unresolved merge
        // conflict markers): continuing would let the next write-through clobber it.
        let sync = crate::canonical::sync_on_startup(&store, data_dir)?;
        tracing::info!(
            "[canonical] startup sync: {:?} ({} quad(s))",
            sync.action,
            sync.quad_count
        );
        // MOOSE loads its engine ontologies (MOOSE-Pipeline.ttl, …) via its own
        // search, which doesn't resolve the brew/curl symlink to the real install
        // dir. Hand it the dir moosedev already resolves correctly (and where the
        // tarball bundles MOOSE's ontologies) via an OPT-IN env var — no signature
        // change, so MOOSE's other consumers are unaffected.
        std::env::set_var("MOOSE_ONTOLOGY_DIR", ontology_dir);
        let moose_cache =
            moose::initialize(&store).map_err(|e| anyhow::anyhow!("moose::initialize: {e:?}"))?;
        let ontology::DomainVocabularies { arch, code } =
            ontology::load_ontologies(&store, ontology_dir)?;
        let capture = CapturePredicates::resolve(&arch)?;
        let catalogue = build_relation_catalogue(&store);
        let entity_index = Arc::new(EntityIndexCache::new(64));
        // Start stale so the first read after startup materializes inferred edges.
        let inferred_stale = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let project_write_generation = Arc::new(AtomicU64::new(0));
        let enrich_lock = Arc::new(std::sync::Mutex::new(()));
        let adr_memo = Arc::new(crate::adrs::AdrSetMemo::default());
        let proposal_write_lock = Arc::new(std::sync::Mutex::new(()));
        let canonical_throttle = crate::canonical::WriteThrottle::default()
            .with_reconcile_hook(reconcile_hook(
                &entity_index,
                &inferred_stale,
                &project_write_generation,
                &enrich_lock,
                &adr_memo,
            ))
            .with_merge_check(merge_shacl_check(&store))
            .with_writer_gate(proposal_write_lock.clone());

        let llm_configured = llm_cfg.configured;
        let llm_context_window_tokens = llm_cfg.context_window_tokens;
        let llm = OpenAiCompatClient::new_with_structured_output(
            llm_cfg.base_url,
            llm_cfg.api_key,
            llm_cfg.structured_output,
        );
        let ontology_resolver = MooseDevOntologyResolver::new();

        let engine_config = EngineConfig {
            context_budget: 8_192,
            budgets: WalkBudgets::default(),
            hybrid: HybridConfig::default(),
            // Label-designator contract: take Core's default trip (>80 chars / >8
            // words / sentence-break = content → demoted out of name-resolution and
            // BM25F boost). Matches the ≤80-char handle convention used for capture.
            label_shape: Default::default(),
            // No definition predicates: MOOSE's definition-aware vocabulary
            // extraction stays off, as before moose 0.16.
            definition_predicates: Vec::new(),
            chat: None,
            discourse: None,
            moose_cache: moose_cache.clone(),
            llm_assist_level: assist_level_from_env(llm_configured),
            // The env dial is the single control; level 2 stays opt-in there.
            fallback_policy: FallbackPolicy::Allowed,
            response_cache: None,
            embedding_store: None,
            category_mappings: Default::default(),
            clarification_provenance_writer: None,
            training_mode: false,
            domain_adapters: Vec::new(),
            // Opt out of MOOSE's living-ontology governance for now, keeping
            // engine behaviour as it was. Adopting it is an integration decision
            // for when that engine work settles, not a default to inherit.
            living_ontology: None,
        };

        let sparql_tools = crate::sparql::build_tools(
            &store,
            &llm,
            &engine_config,
            &entity_index,
            &llm_cfg.model,
        )?;

        Ok(Self {
            store,
            entity_index,
            // Empty ephemeral placeholder (hybrid seed soft-falls to BM25) until
            // `build_instance_index` swaps in the durable store; `index_record`
            // keeps that store coherent thereafter.
            instance_store: Arc::new(InstanceVecStore::ephemeral()),
            moose_cache,
            arch_vocab: arch,
            code_vocab: code,
            capture,
            catalogue,
            engine_config,
            llm,
            llm_configured,
            llm_context_window_tokens,
            ontology_resolver,
            model: llm_cfg.model,
            session_db: None,
            vector_store: None,
            ontology_oracle: None,
            sparql_tools,
            data_dir: data_dir.to_path_buf(),
            project_root: RwLock::new(initial_project_root(data_dir)),
            story_checks: std::sync::Mutex::new(crate::stories::StoryCheckRegistry::default()),
            story_narrations: crate::stories::StoryNarrationCache::default(),
            substrate: RwLock::new(None),
            substrate_repo_root: RwLock::new(None),
            substrate_reload_lock: std::sync::Mutex::new(()),
            failed_substrate_generation: std::sync::Mutex::new(None),
            reindex_nudger: RwLock::new(None),
            inferred_stale,
            project_write_generation,
            canonical_throttle,
            enrich_lock,
            proposal_write_lock,
            adr_memo,
            http_addr: RwLock::new(None),
        })
    }

    /// Record where the HTTP UI is currently serving.
    pub fn publish_http_addr(&self, addr: std::net::SocketAddr) {
        *self
            .http_addr
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(addr);
    }

    /// Withdraw an address only if it still belongs to the retiring server.
    pub fn clear_http_addr_if(&self, addr: std::net::SocketAddr) {
        let mut published = self
            .http_addr
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *published == Some(addr) {
            *published = None;
        }
    }

    /// The live HTTP UI address for THIS daemon run, if it is serving.
    pub fn http_addr(&self) -> Option<std::net::SocketAddr> {
        *self
            .http_addr
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn lock_proposal_writes(&self) -> anyhow::Result<std::sync::MutexGuard<'_, ()>> {
        self.proposal_write_lock
            .lock()
            .map_err(|_| anyhow::anyhow!("proposal write lock poisoned"))
    }

    /// Serialize with enrichment. Hold across a delete of data quads plus
    /// `mark_inferred_stale`, so an enrichment that computed its delta from the
    /// pre-delete graph cannot commit after it and restore the removed edge.
    /// Lock order: the proposal lock first, then this one. Enrichment takes only
    /// this lock and never the proposal lock, so the order cannot invert.
    pub(crate) fn lock_enrichment(&self) -> std::sync::MutexGuard<'_, ()> {
        self.enrich_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Mark the reasoner-materialized edges stale — call after any write that changes the
    /// project graph, so the next read re-enriches.
    pub fn mark_inferred_stale(&self) {
        self.inferred_stale
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Post-write hook for every project-graph mutation: invalidate the lazily
    /// materialized inferred edges AND keep the committed canonical text
    /// (`kg.nq`) in step — synchronously for an isolated capture, coalesced to
    /// one trailing export for a bulk burst (see
    /// [`crate::canonical::WriteThrottle`]). Best-effort: a text-export failure
    /// must never fail the symbolic write (invariant #1).
    pub fn note_project_write(&self) {
        self.mark_inferred_stale();
        self.adr_memo.invalidate(|| {
            self.project_write_generation
                .fetch_add(1, Ordering::Release);
        });
        self.canonical_throttle
            .note_write(&self.store, &self.data_dir);
    }

    pub fn project_write_generation(&self) -> u64 {
        self.project_write_generation.load(Ordering::Acquire)
    }

    /// Return the loaded code substrate, loading or reloading whenever the
    /// atomically published manifest identifies a generation not yet seen.
    /// Synthetic test substrates bypass disk loading unless `load_substrate`
    /// previously configured a repository root.
    pub fn substrate(&self) -> Option<Arc<Substrate>> {
        let current = self.substrate_snapshot();
        let repo_root = self
            .substrate_repo_root
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .or_else(|| {
                current
                    .as_deref()
                    .and_then(Substrate::repo_root)
                    .map(Path::to_path_buf)
            });
        let Some(repo_root) = repo_root else {
            return current;
        };
        let Ok(on_disk) = SubstrateMeta::load(&self.data_dir) else {
            return current;
        };
        let identity = on_disk.identity();
        if current
            .as_deref()
            .is_some_and(|loaded| loaded.meta().identity() == identity)
        {
            return current;
        }
        if self.failed_generation_is(&identity) {
            return current;
        }

        let _reload_guard = self
            .substrate_reload_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A concurrent caller may have finished or memoized the load while we waited.
        let current = self.substrate_snapshot();
        let Ok(on_disk) = SubstrateMeta::load(&self.data_dir) else {
            return current;
        };
        let identity = on_disk.identity();
        if current
            .as_deref()
            .is_some_and(|loaded| loaded.meta().identity() == identity)
            || self.failed_generation_is(&identity)
        {
            return current;
        }

        // Load the sampled manifest specifically. Re-reading or internally
        // retrying a newer manifest would make a failure memo refer to an
        // identity other than the generation that actually failed.
        match Substrate::load_with(&self.data_dir, &repo_root, on_disk) {
            Ok(reloaded) => {
                let definitions = reloaded.stats().definitions;
                let indexed_at = reloaded.meta().indexed_at;
                let reloaded = Arc::new(reloaded);
                self.set_substrate(reloaded.clone());
                if current.is_some() {
                    tracing::info!(
                        "substrate reloaded: {definitions} definition(s), indexed at {indexed_at}"
                    );
                } else {
                    tracing::info!(
                        "substrate loaded after becoming available: {definitions} definition(s), indexed at {indexed_at}"
                    );
                }
                Some(reloaded)
            }
            Err(error) => {
                *self
                    .failed_substrate_generation
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(identity);
                if current.is_some() {
                    tracing::warn!("substrate reload failed; serving previous substrate: {error}");
                } else {
                    tracing::warn!("substrate load failed; substrate remains unavailable: {error}");
                }
                current
            }
        }
    }

    /// Return the currently installed substrate without consulting the disk
    /// manifest. Request pipelines can pin this snapshot after choosing an
    /// explicit reload boundary.
    pub fn substrate_snapshot(&self) -> Option<Arc<Substrate>> {
        self.substrate
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn failed_generation_is(&self, identity: &SubstrateIdentity) -> bool {
        self.failed_substrate_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            == Some(identity)
    }

    /// Replace the current code substrate. Used by runtime startup and tests.
    pub fn set_substrate(&self, substrate: Arc<Substrate>) {
        *self
            .substrate
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(substrate);
        *self
            .failed_substrate_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// Best-effort load of the code substrate from disk. Missing or invalid
    /// indexes are normal before `moosedev index`; callers should surface
    /// substrate absence at tool-use time.
    pub fn load_substrate(&self, repo_root: &Path) {
        let canonical_root = repo_root
            .canonicalize()
            .unwrap_or_else(|_| repo_root.to_path_buf());
        if canonical_root.parent().is_none() {
            tracing::warn!(
                "MOOSEDev: refusing filesystem root as project root: {}",
                canonical_root.display()
            );
            return;
        }
        *self
            .substrate_repo_root
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(canonical_root.clone());
        *self
            .project_root
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = canonical_root;
        if self.substrate().is_none() {
            tracing::info!(
                "MOOSEDev: code substrate unavailable; it will load automatically after `moosedev index` completes"
            );
        }
    }

    /// Canonical project root configured for this state. Production substrate
    /// configuration wins; bootstrap uses the shared project-root resolver.
    pub fn project_root(&self) -> PathBuf {
        self.project_root
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Install the debounced-reindex entry point. Serve-path wiring only.
    pub fn set_reindex_nudger(&self, nudger: ReindexNudger) {
        *self
            .reindex_nudger
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(nudger);
    }

    /// Request a debounced substrate rebuild for a saved repo-relative path.
    /// No-op when no scheduler is installed. The callback is a channel send,
    /// so invoking it under the read guard is non-blocking.
    pub fn nudge_reindex(&self, rel_path: &str) {
        if let Some(nudger) = self
            .reindex_nudger
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        {
            nudger(rel_path);
        }
    }

    /// Lazily re-run GROWL enrichment when a prior write invalidated the materialized
    /// inverse/subproperty edges, so a read traverses fresh edges. Best-effort: a reasoner
    /// failure is logged and leaves the flag set (retried next read) rather than failing
    /// the read. Serialized by `enrich_lock` so concurrent reads enrich at most once.
    pub fn ensure_enriched(&self) {
        if let Err(e) = self.try_ensure_enriched() {
            tracing::warn!("enrich failed (serving possibly-stale edges): {e}");
        }
    }

    /// Fallible enrichment boundary for writes whose correctness depends on a
    /// complete inverse-edge snapshot. Unlike [`Self::ensure_enriched`], this
    /// surfaces failure so the authoritative mutation can abort first.
    pub(crate) fn try_ensure_enriched(&self) -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;
        if !self.inferred_stale.load(Ordering::Acquire) {
            return Ok(()); // fast path — nothing changed since the last enrichment
        }
        let _guard = self
            .enrich_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.inferred_stale.load(Ordering::Acquire) {
            return Ok(()); // another reader enriched while we waited on the lock
        }
        let n = crate::reasoning::enrich_now(
            &self.store,
            PROJECT_KG_GRAPH_IRI,
            &[
                ontology::SE_DOMAIN_GRAPH_IRI,
                ontology::ARCH_DOMAIN_GRAPH_IRI,
                ontology::CODE_DOMAIN_GRAPH_IRI,
            ],
        )?;
        self.inferred_stale.store(false, Ordering::Release);
        tracing::debug!("enrich: materialized {n} inferred edge(s)");
        Ok(())
    }

    /// Enable MOOSE's real multi-turn chat layer for host surfaces that need it
    /// (the web UI). Kept separate from `bootstrap` so existing synchronous tests
    /// and MCP-only paths do not need an async constructor.
    pub async fn enable_chat_sessions(&mut self) -> anyhow::Result<()> {
        let db_path = self.data_dir.join("moose_sessions.db");
        let session_db_url = format!("sqlite://{}", db_path.display());
        // MOOSE session state is intentionally separate from the project KG:
        // transcripts/focus stacks are UI conversation state, while durable
        // decisions/lessons/constraints remain typed records in Oxigraph.
        let session_db = SessionDb::new(&session_db_url)
            .await
            .map_err(|e| anyhow::anyhow!("open MOOSE chat session DB: {e}"))?;
        session_db
            .migrate()
            .await
            .map_err(|e| anyhow::anyhow!("migrate MOOSE chat session DB: {e}"))?;

        self.engine_config.chat = Some(ChatConfig {
            session_db_url,
            salience_decay: 0.7,
            focus_stack_max: 20,
            subgraph_quad_cap: 20_000,
            symbolic_coref_threshold: 0.5,
            // Teach MOOSE chat's slash-command/search layer which project-record
            // literals matter for memory recall. This mirrors get_relevant_context
            // without adding an A-box vector index.
            search_text_fields: Some(vec![
                (moose::RDFS_LABEL.to_string(), 2.0),
                (self.capture.description.clone(), 1.0),
            ]),
            clarification: Default::default(),
            // Re-project session RDF only when the freshness probe finds drift
            // (RebuildPolicy::WhenDrifted). `true` is for restore paths, which
            // MOOSEDev does not have — its graph import never touches session graphs.
            session_rebuild_always: false,
        });
        self.session_db = Some(Arc::new(session_db));
        Ok(())
    }

    /// Build the ontology embedding vector store (MOOSE's L2 alignment tier) from
    /// the loaded domain graphs, hold it on `self`, and wire it into the query
    /// engine config. Kept separate from `bootstrap` so non-aligning paths (e.g.
    /// the M1 capture/query tests) don't pay the embedding-backbone load.
    pub async fn build_alignment_index(&mut self) -> anyhow::Result<()> {
        let db_path = self.data_dir.join("ontology-vectors.db");
        let vec_store = crate::vectors::build_and_open(
            &self.store,
            &[
                ontology::SE_DOMAIN_GRAPH_IRI,
                ontology::ARCH_DOMAIN_GRAPH_IRI,
            ],
            &db_path,
        )
        .await?;
        let vec_store = Arc::new(vec_store);
        self.engine_config.embedding_store = Some(vec_store.clone());
        self.vector_store = Some(vec_store);
        // Classified once over the graph `arch_vocab` is extracted from, so
        // alignment's entailed taxonomy and its candidate vocabulary agree.
        let graph = ontology::ARCH_DOMAIN_GRAPH_IRI;
        let oracle = moose::reasoning::OntologyOracle::from_graph(&self.store, graph)
            .map_err(|e| anyhow::anyhow!("ontology oracle over {graph}: {e:?}"))?;
        self.ontology_oracle = Some(Arc::new(oracle));
        Ok(())
    }

    /// Embed one record's text-bearing literals (label + description) into the
    /// instance vector store so the dense channel of `get_relevant_context` stays
    /// coherent with the write. Reads the record's class and text straight from the
    /// store, so every caller (startup backfill, capture, supersede, retract) needs
    /// only the IRI. Best-effort and idempotent: `upsert` overwrites any prior
    /// vector, and a record with no text — or an unavailable embedding backbone — is
    /// a no-op (`Ok(false)`), never an error, so the symbolic write stays primary
    /// (invariant #1). The label+description pair mirrors the BM25 `text_fields`, so
    /// the lexical and dense channels see the same document text. `hasTitle` is
    /// skipped because it duplicates `rdfs:label`.
    pub async fn index_record(&self, iri: &str) -> anyhow::Result<bool> {
        let Ok(subject) = NamedNode::new(iri) else {
            return Ok(false);
        };
        let Ok(class_iri) = require_information_record(self, &subject) else {
            return Ok(false); // not a typed record — nothing to index
        };
        let label = first_literal(&self.store, iri, moose::RDFS_LABEL);
        let description = first_literal(&self.store, iri, &self.capture.description);
        let mut props: Vec<DatatypeAssertion> = Vec::new();
        if let Some(value) = label.as_deref() {
            props.push(DatatypeAssertion {
                predicate_iri: moose::RDFS_LABEL,
                literal: AssertionLiteral::Simple(value),
            });
        }
        if let Some(value) = description.as_deref() {
            props.push(DatatypeAssertion {
                predicate_iri: self.capture.description.as_str(),
                literal: AssertionLiteral::Simple(value),
            });
        }
        let text_preds = [moose::RDFS_LABEL, self.capture.description.as_str()];
        embed_and_index_instance(&self.instance_store, iri, &class_iri, &props, &text_preds)
            .await
            .map_err(|e| anyhow::anyhow!("embed_and_index_instance({iri}): {e}"))
    }

    /// Open the durable instance (ABox) dense index — the dense seed channel for
    /// `get_relevant_context` — and reconcile it incrementally against the project
    /// KG. Mirrors [`Self::build_alignment_index`] (the TBox/ontology tier) and is
    /// likewise non-fatal: with no embedding backbone the store stays empty and the
    /// hybrid seed soft-falls to pure BM25.
    ///
    /// The store persists at `instance-vectors.db`, so a warm restart loads the
    /// vectors from disk and [`Self::sync_instance_index`] embeds only records not
    /// already present — startup cost is proportional to churn, not graph size
    /// (write-time [`Self::index_record`] keeps the store coherent in between). A
    /// model-stamp mismatch or corrupt store is rebuilt from scratch, mirroring the
    /// ontology store's reuse-or-rebuild contract. Returns the number of records
    /// embedded this pass (0 on a fully warm restart).
    pub async fn build_instance_index(&mut self) -> anyhow::Result<usize> {
        let db_path = self.data_dir.join("instance-vectors.db");
        let store = match InstanceVecStore::open(&db_path).await {
            Ok(store) => store,
            Err(e) => {
                // Stamp mismatch (the embedding model changed) or a corrupt store:
                // discard and rebuild fresh rather than fail the server start.
                tracing::warn!(
                    "[instance-vectors] reopening {} failed ({e}); rebuilding fresh",
                    db_path.display()
                );
                let _ = std::fs::remove_file(&db_path);
                InstanceVecStore::open(&db_path).await?
            }
        };
        self.instance_store = Arc::new(store);
        self.sync_instance_index().await
    }

    /// Embed every project record not already present in the (durable) instance
    /// store, in one batched document-side pass. Incremental by construction: a
    /// store warmed by a prior run leaves nothing to do. Returns the count embedded
    /// this pass. Soft-fails to a no-op when no embedding backbone is available.
    async fn sync_instance_index(&self) -> anyhow::Result<usize> {
        let class_iris: Vec<String> = self
            .arch_vocab
            .classes
            .iter()
            .map(|c| c.iri.clone())
            .collect();
        let records = list_instances(&self.store, &class_iris, usize::MAX);

        // The delta: records with no stored vector yet, paired with their document
        // text (label + description — the same text `index_record` embeds on write).
        let mut pending: Vec<(String, String, String)> = Vec::new();
        for (iri, class_iri) in &records {
            if self.instance_store.contains(iri) {
                continue;
            }
            let text = self.record_embed_text(iri);
            if !text.trim().is_empty() {
                pending.push((iri.clone(), class_iri.clone(), text));
            }
        }
        if pending.is_empty() {
            tracing::info!(
                "[instance-vectors] index warm ({} records, 0 to embed)",
                records.len()
            );
            return Ok(0);
        }

        // Batched document embedding — the matched counterpart to the query side,
        // identical to `retrieval_embed_document` per record but amortized for the
        // one-time cold build. No backbone → soft-fall to lexical-only seeding.
        let backbone = match default_backbone() {
            Ok(backbone) => backbone,
            Err(e) => {
                tracing::warn!(
                    "[instance-vectors] no embedding backbone ({e}); dense seed disabled"
                );
                return Ok(0);
            }
        };
        let texts: Vec<&str> = pending.iter().map(|(_, _, text)| text.as_str()).collect();
        let embeddings = backbone
            .embed_documents_batch(&texts)
            .map_err(|e| anyhow::anyhow!("batch-embed {} instances: {e}", texts.len()))?;

        let mut indexed = 0usize;
        for ((iri, class_iri, _), embedding) in pending.iter().zip(embeddings.iter()) {
            if let Err(e) = self.instance_store.upsert(iri, class_iri, embedding).await {
                tracing::warn!("[instance-vectors] upsert {iri}: {e}");
                continue;
            }
            indexed += 1;
        }
        tracing::info!(
            "[instance-vectors] embedded {indexed} new of {} project records",
            records.len()
        );
        Ok(indexed)
    }

    /// The document text indexed for one record: its label then description, joined
    /// like core's `gather_text`, so the batched build and per-record
    /// [`Self::index_record`] produce identical vectors.
    pub(crate) fn record_embed_text(&self, iri: &str) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(label) = first_literal(&self.store, iri, moose::RDFS_LABEL) {
            if !label.is_empty() {
                parts.push(label);
            }
        }
        if let Some(description) = first_literal(&self.store, iri, &self.capture.description) {
            if !description.is_empty() {
                parts.push(description);
            }
        }
        parts.join("\n")
    }

    /// Resolve a knowledge `kind` (e.g. "ArchitecturalDecision") to its class IRI
    /// by local-name lookup in the loaded architecture vocabulary — so the class's
    /// full IRI (and namespace) comes from the ontology, not from code.
    pub fn resolve_class(&self, kind: &str) -> anyhow::Result<String> {
        iri_by_local_name(&self.arch_vocab.classes, kind).ok_or_else(|| {
            anyhow::anyhow!("unknown kind {kind:?}: not a class in the architecture ontology")
        })
    }

    /// Resolve a code-domain class by local-name lookup in the loaded code
    /// vocabulary. Kept separate from [`Self::resolve_class`] so capture kinds
    /// and the dense instance index remain architecture-scoped.
    pub fn resolve_code_class(&self, local: &str) -> anyhow::Result<String> {
        iri_by_local_name(&self.code_vocab.classes, local).ok_or_else(|| {
            anyhow::anyhow!("unknown code class {local:?}: not a class in the code ontology")
        })
    }

    /// Resolve a code-domain datatype property by local name.
    pub fn resolve_code_datatype_property(&self, local: &str) -> anyhow::Result<String> {
        datatype_property_iri(&self.code_vocab, local).map_err(|_| {
            anyhow::anyhow!(
                "unknown code datatype property {local:?}: not a datatype property in the code ontology"
            )
        })
    }

    /// Resolve a relation local name (e.g. "supersedes", "hasRationale") to its
    /// full IRI from the loaded vocabularies, checking architecture first and
    /// then the code domain for code-side intent links.
    pub fn resolve_object_property(&self, local: &str) -> anyhow::Result<String> {
        if let Ok(iri) = object_property_iri(&self.arch_vocab, local) {
            return Ok(iri);
        }
        if let Ok(iri) = object_property_iri(&self.code_vocab, local) {
            return Ok(iri);
        }
        anyhow::bail!(
            "unknown relation {local:?}: not an object property in the architecture or code ontology"
        )
    }
}

/// LLM assist level from `MOOSEDEV_LLM_ASSIST_LEVEL` (0–2; legacy 3–5 accepted
/// for one release via `LlmAssistLevel::from_u8`). Without an explicit provider
/// config, assistance is pinned to pure symbolic regardless of env.
fn assist_level_from_env(llm_configured: bool) -> LlmAssistLevel {
    assist_level_from_raw(
        std::env::var("MOOSEDEV_LLM_ASSIST_LEVEL").ok().as_deref(),
        llm_configured,
    )
}

fn assist_level_from_raw(raw: Option<&str>, llm_configured: bool) -> LlmAssistLevel {
    if !llm_configured {
        return LlmAssistLevel::PureSymbolic;
    }
    raw.and_then(|s| s.trim().parse::<u8>().ok())
        .and_then(LlmAssistLevel::from_u8)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARCH: &str = "https://trivyn.io/ontologies/software/architecture#";
    const CODE: &str = "https://trivyn.io/ontologies/software/code#";

    fn bootstrap_test_state(name: &str) -> AppState {
        let dir =
            std::env::temp_dir().join(format!("moosedev-state-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ontology_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ontologies");
        AppState::bootstrap(&dir, &ontology_dir).expect("bootstrap app state")
    }

    #[test]
    fn assist_level_is_pure_symbolic_without_provider() {
        assert!(matches!(
            assist_level_from_raw(None, false),
            LlmAssistLevel::PureSymbolic
        ));
        assert!(matches!(
            assist_level_from_raw(Some("5"), false),
            LlmAssistLevel::PureSymbolic
        ));
    }

    #[test]
    fn assist_level_defaults_to_sensor_when_provider_is_configured() {
        assert!(matches!(
            assist_level_from_raw(None, true),
            LlmAssistLevel::Sensor
        ));
        assert!(matches!(
            assist_level_from_raw(Some("0"), true),
            LlmAssistLevel::PureSymbolic
        ));
        assert!(matches!(
            assist_level_from_raw(Some("5"), true),
            LlmAssistLevel::SensorWithFallback
        ));
    }

    #[test]
    fn bootstrap_project_root_never_climbs_above_its_data_anchor() {
        let outer = std::env::temp_dir().join(format!(
            "moosedev-root-anchor-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let nested = outer.join("nested");
        let conventional = nested.join(".moosedev");
        let custom = nested.join("custom-cache");
        std::fs::create_dir_all(&conventional).unwrap();
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::write(outer.join("Cargo.toml"), "[package]").unwrap();

        assert_eq!(
            initial_project_root(&conventional),
            nested.canonicalize().unwrap()
        );
        assert_eq!(
            initial_project_root(&custom),
            custom.canonicalize().unwrap()
        );
        let _ = std::fs::remove_dir_all(outer);
    }

    #[test]
    fn code_vocabulary_resolution_is_separate_from_capture_kinds() {
        let state = bootstrap_test_state("code-vocab-resolution");

        assert_eq!(
            state.resolve_code_class("CodeEntity").unwrap(),
            format!("{CODE}CodeEntity")
        );
        assert!(
            state.resolve_class("CodeEntity").is_err(),
            "CodeEntity must stay out of architecture capture kinds"
        );
        assert_eq!(
            state
                .resolve_code_datatype_property("hasSubstrateSymbol")
                .unwrap(),
            format!("{CODE}hasSubstrateSymbol")
        );
        assert_eq!(
            state.resolve_code_class("ProposedLink").unwrap(),
            format!("{CODE}ProposedLink")
        );
        assert!(
            state.resolve_class("ProposedLink").is_err(),
            "ProposedLink must stay out of architecture capture kinds"
        );
        for prop in [
            "proposesSubject",
            "proposesPredicate",
            "proposesTargetSymbol",
            "proposesTargetPath",
            "proposesTargetIri",
            "hasConfidence",
            "hasEscalation",
        ] {
            assert_eq!(
                state.resolve_code_datatype_property(prop).unwrap(),
                format!("{CODE}{prop}")
            );
        }
        // Judgment-stratum classes and playing-relations (un-parked).
        for class in ["CodeRole", "Criticality"] {
            assert_eq!(
                state.resolve_code_class(class).unwrap(),
                format!("{CODE}{class}")
            );
            assert!(
                state.resolve_class(class).is_err(),
                "{class} must stay out of architecture capture kinds"
            );
        }
        for prop in ["playsRole", "hasCriticality"] {
            assert_eq!(
                state.resolve_object_property(prop).unwrap(),
                format!("{CODE}{prop}")
            );
        }
        assert_eq!(
            state.resolve_object_property("realizes").unwrap(),
            format!("{CODE}realizes")
        );
        assert_eq!(
            state.resolve_object_property("concerns").unwrap(),
            format!("{ARCH}concerns")
        );
    }

    // ---- the proposal-write lock gates the runtime kg.nq reconcile ----

    use oxigraph::model::{GraphNameRef, Literal, NamedNodeRef, Quad, Term};

    /// The record's lifecycle status quads in the project graph.
    fn status_quads(state: &AppState, iri: &str) -> Vec<Quad> {
        let graph = GraphNameRef::NamedNode(NamedNodeRef::new(PROJECT_KG_GRAPH_IRI).unwrap());
        state
            .store
            .quads_for_pattern(
                Some(NamedNodeRef::new(iri).unwrap().into()),
                Some(NamedNodeRef::new(&state.capture.status).unwrap()),
                None,
                Some(graph),
            )
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn statuses(state: &AppState, iri: &str) -> Vec<String> {
        let mut values: Vec<String> = status_quads(state, iri)
            .into_iter()
            .map(|q| match q.object {
                Term::Literal(lit) => lit.value().to_string(),
                other => other.to_string(),
            })
            .collect();
        values.sort();
        values
    }

    /// `quad` with its literal object's value replaced by `value`.
    fn with_status(quad: &Quad, value: &str) -> Quad {
        let Term::Literal(lit) = &quad.object else {
            panic!("status is a literal: {quad}");
        };
        let mut out = quad.clone();
        out.object = Literal::new_typed_literal(value, lit.datatype().into_owned()).into();
        out
    }

    /// (kg.nq, base, stamp) bytes.
    fn sync_files(dir: &Path) -> [Option<Vec<u8>>; 3] {
        [
            crate::canonical::canonical_path(dir),
            crate::canonical::base_path(dir),
            crate::canonical::stamp_path(dir),
        ]
        .map(|p| std::fs::read(p).ok())
    }

    /// An `accepted` record exported to kg.nq, then a `git pull` that
    /// supersedes it on disk. Returns the state, the record IRI and its
    /// `accepted` status quad.
    fn pulled_supersession(name: &str) -> (AppState, String, Quad) {
        let state = bootstrap_test_state(name);
        let input = super::super::RecordInput {
            class_iri: state.resolve_class("ArchitecturalDecision").unwrap(),
            class_local: "ArchitecturalDecision".to_string(),
            properties: vec![
                (moose::RDFS_LABEL.to_string(), "Gated reconcile".to_string()),
                (state.capture.status.clone(), "accepted".to_string()),
            ],
        };
        let iri = super::super::record_instance(&state, &input, "test-agent", chrono::Utc::now())
            .unwrap();
        state.note_project_write();
        let [accepted] = status_quads(&state, &iri).try_into().unwrap();

        let kg = crate::canonical::canonical_path(&state.data_dir);
        let text = std::fs::read_to_string(&kg).unwrap();
        assert!(text.contains(&accepted.to_string()), "exported");
        let pulled = crate::graph_import::parse_canonical(&text)
            .unwrap()
            .into_iter()
            .map(|q| {
                if q == accepted {
                    with_status(&q, "superseded")
                } else {
                    q
                }
            });
        std::fs::write(&kg, crate::export::canonical_nquads(pulled).unwrap()).unwrap();
        (state, iri, accepted)
    }

    /// Hold the proposal-write lock on another thread (a lifecycle writer
    /// between its preflight read and its write), attempt a reconcile from
    /// this thread, then run `then` on the holder, still under the lock.
    fn reconcile_while_a_writer_holds_the_proposal_lock(
        state: &AppState,
        iri: &str,
        then: impl FnOnce() + Send,
    ) {
        let before = sync_files(&state.data_dir);
        std::thread::scope(|scope| {
            let (held_tx, held_rx) = std::sync::mpsc::channel();
            let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
            let holder = scope.spawn(move || {
                let _guard = state.lock_proposal_writes().unwrap();
                assert_eq!(statuses(state, iri), ["accepted"], "preflight read");
                held_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                then();
            });
            held_rx.recv().unwrap();
            // Another writer's write-through reaches the reconcile.
            state.note_project_write();
            assert_eq!(statuses(state, iri), ["accepted"], "the reconcile deferred");
            assert_eq!(
                sync_files(&state.data_dir),
                before,
                "deferred: kg.nq/base/stamp untouched"
            );
            go_tx.send(()).unwrap();
            holder.join().unwrap();
        });
    }

    /// The review's interleaving, against the real AppState wiring: a
    /// retraction read `accepted` under the proposal lock; the reconcile of
    /// the pulled `superseded` is attempted; the retraction commits
    /// `deprecated` from its stale read and writes through from inside its
    /// section (as `proposals.rs` does — the gate is held by its own thread).
    /// The reconcile must not have committed in between: the record ends with
    /// exactly one status and the now-conflicting pull is refused untouched.
    #[test]
    fn a_reconcile_never_lands_inside_a_proposal_locked_read_then_write() {
        let (state, iri, accepted) = pulled_supersession("reconcile-gate-race");
        let before = sync_files(&state.data_dir);
        reconcile_while_a_writer_holds_the_proposal_lock(&state, &iri, || {
            let mut txn = state.store.start_transaction().unwrap();
            txn.remove(accepted.as_ref());
            txn.insert(with_status(&accepted, "deprecated").as_ref());
            txn.commit().unwrap();
            state.note_project_write();
        });
        assert_eq!(
            statuses(&state, &iri),
            ["deprecated"],
            "one status, not two"
        );

        // Released: the next write-through retries, sees base `accepted` /
        // ours `deprecated` / theirs `superseded`, and refuses.
        state.note_project_write();
        assert_eq!(statuses(&state, &iri), ["deprecated"]);
        assert_eq!(sync_files(&state.data_dir), before, "refused: untouched");
        let _ = std::fs::remove_dir_all(&state.data_dir);
    }

    // ---- the runtime reconcile applies the merge driver's SHACL check ----

    const ENTITY: &str = "urn:test:fn";
    const GLUE: &str = "urn:test:role/glue";
    const BOUNDARY: &str = "urn:test:role/boundary";

    fn project_quad(subject: &str, predicate: &str, object: impl Into<Term>) -> Quad {
        Quad::new(
            NamedNode::new_unchecked(subject),
            NamedNode::new_unchecked(predicate),
            object,
            NamedNode::new_unchecked(PROJECT_KG_GRAPH_IRI),
        )
    }

    fn plays(role: &str) -> Quad {
        project_quad(
            ENTITY,
            &format!("{CODE}playsRole"),
            NamedNode::new_unchecked(role),
        )
    }

    /// A minimally conforming CodeEntity with no role, two CodeRoles and
    /// `local` in the store, exported; then a `git pull` adds `pulled` on disk.
    fn pulled_code_change(name: &str, local: &[Quad], pulled: &[Quad]) -> AppState {
        let state = bootstrap_test_state(name);
        let typed = |s: &str, class: &str| {
            project_quad(
                s,
                moose::RDF_TYPE,
                NamedNode::new_unchecked(format!("{CODE}{class}")),
            )
        };
        let string = Literal::new_simple_literal;
        let base = [
            typed(ENTITY, "CodeEntity"),
            project_quad(ENTITY, moose::RDFS_LABEL, string("entity fn")),
            project_quad(
                ENTITY,
                &format!("{CODE}hasSubstrateSymbol"),
                string("scip . fn()."),
            ),
            project_quad(ENTITY, &format!("{CODE}hasEntityKind"), string("Function")),
            typed(GLUE, "CodeRole"),
            typed(BOUNDARY, "CodeRole"),
        ];
        for quad in base.iter().chain(local) {
            state.store.insert(quad).unwrap();
        }
        state.note_project_write();
        let kg = crate::canonical::canonical_path(&state.data_dir);
        let mut theirs =
            crate::graph_import::parse_canonical(&std::fs::read_to_string(&kg).unwrap()).unwrap();
        theirs.extend_from_slice(pulled);
        std::fs::write(&kg, crate::export::canonical_nquads(theirs).unwrap()).unwrap();
        state
    }

    /// The review's scenario: the pull recategorizes the entity to `boundary`
    /// while this (stale) server recategorizes it to `glue`. Each side conforms
    /// and the structural merge is clean, but publishing both roles would
    /// break the code shapes' `sh:maxCount 1`: the reconcile is refused, with
    /// kg.nq, base and stamp untouched and the store unchanged by it.
    #[test]
    fn a_reconcile_that_would_introduce_a_shacl_violation_is_refused() {
        let state = pulled_code_change("reconcile-shacl-refused", &[], &[plays(BOUNDARY)]);
        let before = sync_files(&state.data_dir);

        state.store.insert(&plays(GLUE)).unwrap();
        let store_before = crate::export::export_canonical_project(&state.store)
            .unwrap()
            .text;
        state.note_project_write();

        assert_eq!(
            sync_files(&state.data_dir),
            before,
            "kg.nq/base/stamp untouched"
        );
        assert_eq!(
            crate::export::export_canonical_project(&state.store)
                .unwrap()
                .text,
            store_before,
            "the store is unchanged: the capture stands, the pull is not applied"
        );
        assert!(!state.store.contains(&plays(BOUNDARY)).unwrap());
        let _ = std::fs::remove_dir_all(&state.data_dir);
    }

    /// A violation the local side already had is not one the merge introduced:
    /// a conforming pull of an unrelated change still lands.
    #[test]
    fn a_pre_existing_violation_does_not_block_a_reconcile() {
        let label = project_quad(
            "urn:test:other",
            moose::RDFS_LABEL,
            Literal::new_simple_literal("pulled"),
        );
        let state = pulled_code_change(
            "reconcile-shacl-pre-existing",
            &[plays(GLUE), plays(BOUNDARY)],
            std::slice::from_ref(&label),
        );
        state.note_project_write();

        assert!(state.store.contains(&label).unwrap(), "the pull landed");
        assert!(state.store.contains(&plays(GLUE)).unwrap());
        assert!(state.store.contains(&plays(BOUNDARY)).unwrap());
        assert_eq!(
            std::fs::read_to_string(crate::canonical::canonical_path(&state.data_dir)).unwrap(),
            crate::export::export_canonical_project(&state.store)
                .unwrap()
                .text,
            "kg.nq is the export of the reconciled store"
        );
        let _ = std::fs::remove_dir_all(&state.data_dir);
    }

    /// Once the proposal lock is released, the deferred reconcile lands.
    #[test]
    fn a_deferred_reconcile_lands_once_the_proposal_lock_is_released() {
        let (state, iri, _) = pulled_supersession("reconcile-gate-release");
        reconcile_while_a_writer_holds_the_proposal_lock(&state, &iri, || {});
        let generation = state.project_write_generation();

        state.note_project_write();
        assert_eq!(statuses(&state, &iri), ["superseded"]);
        assert_eq!(
            state.project_write_generation(),
            generation + 2,
            "the write and the reconcile hook each bump the generation"
        );
        assert_eq!(
            std::fs::read_to_string(crate::canonical::canonical_path(&state.data_dir)).unwrap(),
            crate::export::export_canonical_project(&state.store)
                .unwrap()
                .text,
            "kg.nq is the export of the reconciled store"
        );
        let _ = std::fs::remove_dir_all(&state.data_dir);
    }
}
