//! `idempotency_key` on `record_important_decision` (issue #86): a client that
//! lost the reply repeats its request and gets the original record, whatever
//! happened to the server or the graph in between.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use moosedev::export::export_canonical_project;
use moosedev::graph::{AppState, RecordInput, RecordedOnce, RequestIdentity, PROJECT_KG_GRAPH_IRI};
use moosedev::mcp::MooseDevServer;
use moosedev::{provenance, runtime};
use oxigraph::model::{GraphNameRef, Literal, NamedNode, NamedNodeRef, Quad, Term};
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{json, Value};
use tokio::net::UnixStream;

const TOOL: &str = "record_important_decision";

fn fresh_data_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("moosedev-idem-{tag}-{}", uuid::Uuid::new_v4()))
}

fn bootstrap(data_dir: &Path) -> anyhow::Result<AppState> {
    let ontologies = Path::new(env!("CARGO_MANIFEST_DIR")).join("ontologies");
    AppState::bootstrap(data_dir, &ontologies)
}

struct Backend {
    state: Arc<AppState>,
    socket: PathBuf,
    data_dir: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl Backend {
    async fn start(data_dir: &Path) -> Self {
        // A previous backend in this test may still be letting go of the store.
        let mut attempts = 0;
        let state = loop {
            match bootstrap(data_dir) {
                Ok(state) => break Arc::new(state),
                Err(error) if attempts >= 100 => panic!("bootstrap: {error:#}"),
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
            attempts += 1;
        };
        let socket = runtime::socket_path_for(data_dir);
        let server = MooseDevServer::new(state.clone());
        let path = socket.clone();
        let task = tokio::spawn(async move {
            if let Err(error) = runtime::serve_unix(server, &path).await {
                eprintln!("backend exited: {error}");
            }
        });
        Self {
            state,
            socket,
            data_dir: data_dir.to_path_buf(),
            task,
        }
    }

    async fn client(&self) -> RunningService<RoleClient, ()> {
        for _ in 0..200 {
            if let Ok(stream) = UnixStream::connect(&self.socket).await {
                return ().serve(stream).await.expect("client handshake");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("backend never became ready");
    }

    fn export(&self) -> String {
        export_canonical_project(&self.state.store).unwrap().text
    }

    fn labelled(&self, title: &str) -> usize {
        self.state
            .store
            .quads_for_pattern(
                None,
                Some(NamedNodeRef::new(moose::RDFS_LABEL).unwrap()),
                Some(Literal::new_simple_literal(title).as_ref().into()),
                Some(GraphNameRef::NamedNode(
                    NamedNodeRef::new(PROJECT_KG_GRAPH_IRI).unwrap(),
                )),
            )
            .count()
    }

    async fn stop(self, client: RunningService<RoleClient, ()>) {
        client.cancel().await.ok();
        self.task.abort();
        self.task.await.ok();
    }

    async fn finish(self, client: RunningService<RoleClient, ()>) {
        let data_dir = self.data_dir.clone();
        self.stop(client).await;
        let _ = std::fs::remove_dir_all(data_dir);
    }
}

fn labelled_iri(state: &AppState, title: &str) -> String {
    let quad = state
        .store
        .quads_for_pattern(
            None,
            Some(NamedNodeRef::new(moose::RDFS_LABEL).unwrap()),
            Some(Literal::new_simple_literal(title).as_ref().into()),
            None,
        )
        .next()
        .expect("a record with that title")
        .unwrap();
    quad.subject
        .to_string()
        .trim_matches(['<', '>'])
        .to_string()
}

/// How many provenance entries say who created `iri`.
fn provenance_entries(state: &AppState, iri: &str) -> usize {
    state
        .store
        .quads_for_pattern(
            Some(NamedNodeRef::new(iri).unwrap().into()),
            Some(NamedNodeRef::new("http://www.w3.org/ns/prov#wasGeneratedBy").unwrap()),
            None,
            Some(GraphNameRef::NamedNode(
                NamedNodeRef::new(provenance::PROVENANCE_GRAPH_IRI).unwrap(),
            )),
        )
        .count()
}

async fn send(client: &RunningService<RoleClient, ()>, tool: &str, args: Value) -> CallToolResult {
    client
        .call_tool(
            CallToolRequestParams::new(tool.to_string())
                .with_arguments(args.as_object().cloned().unwrap()),
        )
        .await
        .expect("call tool")
}

fn text(reply: &CallToolResult) -> &str {
    &reply.content[0].as_text().expect("text reply").text
}

async fn ok(client: &RunningService<RoleClient, ()>, tool: &str, args: Value) -> String {
    let reply = send(client, tool, args).await;
    assert_ne!(reply.is_error, Some(true), "{}", text(&reply));
    text(&reply).to_string()
}

async fn refused(client: &RunningService<RoleClient, ()>, args: Value) -> String {
    let reply = send(client, TOOL, args).await;
    assert_eq!(reply.is_error, Some(true), "{}", text(&reply));
    text(&reply).to_string()
}

/// The IRI in "Recorded Kind → IRI" or "Already recorded Kind → IRI (…)".
fn iri(reply: &str) -> String {
    let rest = reply.split_once("→ ").expect("an IRI").1;
    rest.split_whitespace().next().unwrap().to_string()
}

fn linked(reply: &str) -> Vec<String> {
    let mut links: Vec<String> = reply
        .lines()
        .find_map(|line| line.strip_prefix("Linked: "))
        .expect("a Linked line")
        .split(", ")
        .map(str::to_string)
        .collect();
    links.sort();
    links
}

fn with(mut request: Value, changes: Value) -> Value {
    for (field, value) in changes.as_object().unwrap() {
        request[field] = value.clone();
    }
    request
}

/// A component to link to, and a request that uses every kind of link.
async fn component_and_request(client: &RunningService<RoleClient, ()>) -> (String, Value) {
    let component = iri(&ok(
        client,
        TOOL,
        json!({"kind": "SystemComponent", "title": "pipeline"}),
    )
    .await);
    let request = json!({
        "title": "Stream the ingest",
        "description": "Ingest streams its input.",
        "status": "accepted",
        "relations": [{"predicate": "concerns", "target": "pipeline"}],
        "alternatives_considered": ["Buffer it", "Batch it"],
        "consequences": ["No random access"],
        "idempotency_key": "publish-1",
    });
    (component, request)
}

#[tokio::test]
async fn a_repeat_returns_the_original_record_and_links() {
    let backend = Backend::start(&fresh_data_dir("repeat")).await;
    let client = backend.client().await;
    let (component, request) = component_and_request(&client).await;
    let first = ok(&client, TOOL, request.clone()).await;
    assert!(
        first.starts_with("Recorded ArchitecturalDecision"),
        "{first}"
    );
    assert_eq!(linked(&first).len(), 4, "{first}");
    let before = backend.export();

    // From another session, with inferred edges present, list order changed, and
    // the default kind spelled out.
    backend.state.ensure_enriched();
    let other = backend.client().await;
    let again = ok(
        &other,
        TOOL,
        with(
            request.clone(),
            json!({"alternatives_considered": ["Batch it", "Buffer it"],
                   "kind": "ArchitecturalDecision"}),
        ),
    )
    .await;
    assert!(again.starts_with("Already recorded"), "{again}");
    assert_eq!(iri(&again), iri(&first));
    assert_eq!(linked(&again), linked(&first));
    assert!(again.contains("Status: accepted"), "{again}");
    assert_eq!(backend.export(), before, "a repeat must not write");

    // The link target was given by name. Renaming it does not lose the record.
    ok(
        &client,
        "rename_component",
        json!({"component": component, "new_name": "data pipeline"}),
    )
    .await;
    assert_eq!(iri(&ok(&client, TOOL, request).await), iri(&first));
    other.cancel().await.ok();
    backend.finish(client).await;
}

/// Straight at the domain layer, where threads released together all look the key
/// up before any of them has written.
#[test]
fn racing_threads_make_one_record() {
    let data_dir = fresh_data_dir("threads");
    let state = bootstrap(&data_dir).unwrap();
    let input = RecordInput {
        class_iri: state.resolve_class("Lesson").unwrap(),
        class_local: "Lesson".to_string(),
        properties: vec![(state.capture.title.clone(), "Raced".to_string())],
    };
    for round in 0..5 {
        let request = RequestIdentity {
            key: format!("race-{round}"),
            hash: "same".to_string(),
        };
        let barrier = std::sync::Barrier::new(8);
        let created = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        let now = chrono::Utc::now();
                        let recorded = moosedev::graph::record_decision_once(
                            &state,
                            &input,
                            &[],
                            &[],
                            "racer",
                            now,
                            &request,
                        )
                        .unwrap();
                        let (iri, created) = match recorded {
                            RecordedOnce::Created(outcome, _) => (outcome.iri, true),
                            RecordedOnce::Existing(existing) => (existing.iri, false),
                        };
                        moosedev::graph::ensure_capture_provenance(&state, &iri).unwrap();
                        assert_eq!(provenance_entries(&state, &iri), 1);
                        created
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| usize::from(thread.join().unwrap()))
                .sum::<usize>()
        });
        assert_eq!(created, 1, "round {round}");
    }
    drop(state);
    let _ = std::fs::remove_dir_all(data_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn simultaneous_submits_make_one_record() {
    let backend = Backend::start(&fresh_data_dir("race")).await;
    let client = backend.client().await;
    let (_, request) = component_and_request(&client).await;
    let mut calls = Vec::new();
    for _ in 0..6 {
        let session = backend.client().await;
        let request = request.clone();
        calls.push(tokio::spawn(async move {
            let reply = ok(&session, TOOL, request).await;
            session.cancel().await.ok();
            reply
        }));
    }
    let mut iris = Vec::new();
    let mut created = 0;
    for call in calls {
        let reply = call.await.unwrap();
        created += usize::from(reply.starts_with("Recorded"));
        iris.push(iri(&reply));
    }
    iris.dedup();
    assert_eq!((iris.len(), created), (1, 1));
    for title in [
        "Stream the ingest",
        "Buffer it",
        "Batch it",
        "No random access",
    ] {
        assert_eq!(backend.labelled(title), 1, "{title}");
    }
    backend.finish(client).await;
}

#[tokio::test]
async fn a_reused_key_is_a_conflict_and_a_missing_key_creates() {
    let backend = Backend::start(&fresh_data_dir("conflict")).await;
    let client = backend.client().await;
    let (_, request) = component_and_request(&client).await;
    let first = iri(&ok(&client, TOOL, request.clone()).await);
    let before = backend.export();
    for change in [
        json!({"title": "Stream the ingest."}),
        json!({"description": null}),
        json!({"kind": "Lesson"}),
        json!({"status": "proposed"}),
        json!({"relations": []}),
        json!({"alternatives_considered": ["Buffer it"]}),
        json!({"consequences": ["No random access", "Less memory"]}),
        json!({"author": "someone"}),
        json!({"timestamp": "2026-01-01T00:00:00Z"}),
    ] {
        let reply = refused(&client, with(request.clone(), change.clone())).await;
        assert!(reply.starts_with("CONFLICT: "), "{change}: {reply}");
        assert!(reply.contains(&first), "{change}: {reply}");
    }
    for key in [String::new(), "  ".to_string(), "k".repeat(201)] {
        let reply = refused(
            &client,
            with(request.clone(), json!({"idempotency_key": key})),
        )
        .await;
        assert!(reply.contains("1 to 200 characters"), "{reply}");
    }
    assert_eq!(backend.export(), before, "refusals must not write");

    // A refused first request does not use the key up.
    let bad = with(
        request.clone(),
        json!({"idempotency_key": "publish-2",
               "relations": [{"predicate": "concerns", "target": "no such component"}]}),
    );
    let reply = refused(&client, bad).await;
    assert!(reply.starts_with("failed to record: "), "{reply}");
    let second = with(request.clone(), json!({"idempotency_key": "publish-2"}));
    assert_ne!(iri(&ok(&client, TOOL, second).await), first);

    let unkeyed = with(request, json!({"idempotency_key": null}));
    let a = iri(&ok(&client, TOOL, unkeyed.clone()).await);
    let b = iri(&ok(&client, TOOL, unkeyed).await);
    assert!(a != b && a != first && b != first);
    backend.finish(client).await;
}

#[tokio::test]
async fn a_key_survives_a_restart_and_a_clone() {
    let data_dir = fresh_data_dir("restart");
    let backend = Backend::start(&data_dir).await;
    let client = backend.client().await;
    let (_, request) = component_and_request(&client).await;
    let first = ok(&client, TOOL, request.clone()).await;
    let export = backend.export();
    backend.stop(client).await;

    let restarted = Backend::start(&data_dir).await;
    let client = restarted.client().await;
    let again = ok(&client, TOOL, request.clone()).await;
    assert!(again.starts_with("Already recorded"), "{again}");
    assert_eq!((iri(&again), linked(&again)), (iri(&first), linked(&first)));
    restarted.finish(client).await;

    // A clone has only the committed text.
    let clone_dir = fresh_data_dir("clone");
    std::fs::create_dir_all(&clone_dir).unwrap();
    std::fs::write(moosedev::canonical::canonical_path(&clone_dir), export).unwrap();
    let clone = Backend::start(&clone_dir).await;
    let client = clone.client().await;
    let again = ok(&client, TOOL, request).await;
    assert_eq!((iri(&again), linked(&again)), (iri(&first), linked(&first)));
    clone.finish(client).await;
}

#[tokio::test]
async fn a_repeat_reports_what_became_of_the_record() {
    let backend = Backend::start(&fresh_data_dir("superseded")).await;
    let client = backend.client().await;
    let request = json!({"kind": "Constraint", "title": "Ingest in order",
                         "idempotency_key": "constraint-1"});
    let first = iri(&ok(&client, TOOL, request.clone()).await);
    // Replacements of a Constraint wait for ratification.
    let replace =
        |title: &str| json!({"superseded_iri": first, "title": title, "rationale": "Simpler."});

    // A proposal that was turned down keeps its edge but replaced nothing.
    ok(&client, "supersede_decision", replace("Drop the ingest")).await;
    let declined = labelled_iri(&backend.state, "Drop the ingest");
    moosedev::graph::reject_proposal(&backend.state, &declined, "reviewer").unwrap();
    let again = ok(&client, TOOL, request.clone()).await;
    assert!(again.ends_with("Status: accepted"), "{again}");

    ok(&client, "supersede_decision", replace("Batch the ingest")).await;
    let successor = labelled_iri(&backend.state, "Batch the ingest");
    let pending = ok(&client, TOOL, request.clone()).await;
    assert!(pending.ends_with("Status: accepted"), "{pending}");
    moosedev::graph::accept_proposal(&backend.state, &successor, "reviewer").unwrap();
    let again = ok(&client, TOOL, request).await;
    assert_eq!(iri(&again), first);
    assert!(
        again.ends_with(&format!("Status: superseded, replaced by {successor}")),
        "{again}"
    );
    backend.finish(client).await;
}

/// Links that only lifecycle tools normally write are still links the first
/// reply listed.
#[tokio::test]
async fn a_repeat_lists_supersession_and_rationale_links() {
    let backend = Backend::start(&fresh_data_dir("lifecycle")).await;
    let client = backend.client().await;
    let old = iri(&ok(&client, TOOL, json!({"title": "Old way"})).await);
    let why = iri(&ok(&client, TOOL, json!({"kind": "Rationale", "title": "Why"})).await);
    let request = json!({
        "title": "New way",
        "status": "proposed",
        "relations": [{"predicate": "supersedes", "target": old},
                      {"predicate": "hasRationale", "target": why}],
        "idempotency_key": "lifecycle-1",
    });
    let first = ok(&client, TOOL, request.clone()).await;
    backend.state.ensure_enriched();
    let again = ok(&client, TOOL, request).await;
    assert_eq!(linked(&first).len(), 2, "{first}");
    assert_eq!(linked(&again), linked(&first));
    backend.finish(client).await;
}

/// Two branches that used one key and were merged leave it on two records.
/// Neither is "the" original, so the server must not pick one.
#[tokio::test]
async fn a_key_on_two_records_is_a_conflict_naming_both() {
    let backend = Backend::start(&fresh_data_dir("two")).await;
    let client = backend.client().await;
    let (component, request) = component_and_request(&client).await;
    let first = iri(&ok(&client, TOOL, request.clone()).await);
    let predicate = NamedNode::new(&backend.state.capture.idempotency_key).unwrap();
    backend
        .state
        .store
        .insert(&Quad::new(
            NamedNode::new(&component).unwrap(),
            predicate,
            Literal::new_simple_literal("publish-1"),
            NamedNode::new(PROJECT_KG_GRAPH_IRI).unwrap(),
        ))
        .unwrap();
    let reply = refused(&client, request).await;
    assert!(reply.starts_with("CONFLICT: "), "{reply}");
    assert!(
        reply.contains(&first) && reply.contains(&component),
        "{reply}"
    );
    backend.finish(client).await;
}

/// The capture commits before its provenance is written; a crash in between
/// leaves a record nobody is on file for, which the repeat puts right.
#[tokio::test]
async fn a_repeat_restores_provenance_an_interruption_lost() {
    let backend = Backend::start(&fresh_data_dir("provenance")).await;
    let client = backend.client().await;
    let (_, request) = component_and_request(&client).await;
    let request = with(
        request,
        json!({"author": "desktop", "timestamp": "2026-01-02T03:04:05Z"}),
    );
    let first = iri(&ok(&client, TOOL, request.clone()).await);
    let store = &backend.state.store;
    let subject = NamedNode::new(&first).unwrap();
    let graph = NamedNodeRef::new(provenance::PROVENANCE_GRAPH_IRI).unwrap();
    let quads: Vec<Quad> = store
        .quads_for_pattern(
            Some(subject.as_ref().into()),
            None,
            None,
            Some(GraphNameRef::NamedNode(graph)),
        )
        .map(Result::unwrap)
        .collect();
    assert!(!quads.is_empty());
    for quad in &quads {
        store.remove(quad).unwrap();
    }
    assert!(provenance::read_provenance(store, &first)
        .unwrap()
        .is_none());

    for _ in 0..2 {
        ok(&client, TOOL, request.clone()).await;
    }
    let restored = provenance::read_provenance(store, &first).unwrap().unwrap();
    assert_eq!(restored.agent, "desktop");
    assert!(restored.time.starts_with("2026-01-02T03:04:05"));
    let activities = store
        .quads_for_pattern(
            Some(subject.as_ref().into()),
            None,
            None,
            Some(GraphNameRef::NamedNode(graph)),
        )
        .count();
    assert_eq!(activities, quads.len(), "one provenance entry, not two");
    backend.finish(client).await;
}

#[tokio::test]
async fn the_key_is_stored_but_not_recalled() {
    let backend = Backend::start(&fresh_data_dir("hidden")).await;
    let client = backend.client().await;
    let (_, request) = component_and_request(&client).await;
    let first = iri(&ok(&client, TOOL, request).await);
    let recall = ok(
        &client,
        "get_relevant_context",
        json!({"include_history": true}),
    )
    .await;
    assert!(recall.contains(&first), "{recall}");
    for hidden in ["publish-1", "hasIdempotencyKey", "hasRequestHash"] {
        assert!(!recall.contains(hidden), "{hidden} in {recall}");
        if hidden != "publish-1" {
            assert!(backend.export().contains(hidden));
        }
    }
    let report = moosedev::validation::validate_project(&backend.state).unwrap();
    assert!(report.conforms(), "{:?}", report.violations);
    // `query` and web chat read this view, whose literals reach the LLM.
    let view = moosedev::graph::authoritative::authoritative_view(&backend.state, None).unwrap();
    for (store, expected) in [(&view, 0), (&backend.state.store, 1)] {
        let keys = store.quads_for_pattern(
            Some(NamedNodeRef::new(&first).unwrap().into()),
            Some(NamedNodeRef::new(&backend.state.capture.idempotency_key).unwrap()),
            None,
            None,
        );
        assert_eq!(keys.count(), expected);
    }
    // An exact read still finds it.
    let hash = backend
        .state
        .store
        .quads_for_pattern(
            Some(NamedNodeRef::new(&first).unwrap().into()),
            Some(NamedNodeRef::new(&backend.state.capture.request_hash).unwrap()),
            None,
            None,
        )
        .map(|quad| quad.unwrap().object)
        .collect::<Vec<Term>>();
    assert_eq!(hash.len(), 1);
    backend.finish(client).await;
}
