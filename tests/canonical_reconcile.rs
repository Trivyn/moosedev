//! Runtime write-through against a `kg.nq` that changed underneath a running
//! server (Constraint c031d086): a `git pull` is three-way merged into the
//! store instead of being clobbered by the next capture's export, and a file
//! that cannot be merged (conflict markers) is refused and left untouched
//! while the capture itself still succeeds.

use std::path::{Path, PathBuf};

use chrono::Utc;
use moosedev::canonical;
use moosedev::graph::{self, AppState, RecordInput, PROJECT_KG_GRAPH_IRI};
use moosedev::graph_import::parse_canonical;
use oxigraph::model::{GraphNameRef, NamedNodeRef, Quad};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("moosedev-reconcile-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn ontology_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("ontologies")
}

/// Record a decision through the graph layer and run the same post-write hook
/// the MCP/HTTP write surfaces call.
fn record(state: &AppState, title: &str) -> String {
    let class_iri = state
        .resolve_class("ArchitecturalDecision")
        .expect("ArchitecturalDecision is a known class");
    let input = RecordInput {
        class_iri,
        class_local: "ArchitecturalDecision".to_string(),
        properties: vec![
            (moose::RDFS_LABEL.to_string(), title.to_string()),
            (
                state.capture.description.clone(),
                format!("{title} — reconcile integration fixture"),
            ),
            (state.capture.status.clone(), "accepted".to_string()),
        ],
    };
    let iri = graph::record_instance(state, &input, "test-agent", Utc::now()).expect("record");
    state.note_project_write();
    iri
}

fn kg_text(dir: &Path) -> String {
    std::fs::read_to_string(canonical::canonical_path(dir)).expect("kg.nq")
}

fn store_has(state: &AppState, quad: &Quad) -> bool {
    state.store.contains(quad).unwrap()
}

fn subject_quads(state: &AppState, iri: &str) -> usize {
    let graph = GraphNameRef::NamedNode(NamedNodeRef::new(PROJECT_KG_GRAPH_IRI).unwrap());
    state
        .store
        .quads_for_pattern(
            Some(NamedNodeRef::new(iri).unwrap().into()),
            None,
            None,
            Some(graph),
        )
        .count()
}

/// (kg.nq, base, stamp) bytes.
fn sync_files(dir: &Path) -> [Option<Vec<u8>>; 3] {
    [
        canonical::canonical_path(dir),
        canonical::base_path(dir),
        canonical::stamp_path(dir),
    ]
    .map(|p| std::fs::read(p).ok())
}

#[test]
fn pulled_kg_nq_is_reconciled_not_clobbered() {
    let onto = ontology_dir();

    // A foreign record, captured in another clone.
    let dir_other = temp_dir("other");
    let other = AppState::bootstrap(&dir_other, &onto).expect("bootstrap other");
    let foreign_iri = record(&other, "Foreign decision from a pulled branch");
    let foreign = parse_canonical(&kg_text(&dir_other)).unwrap();
    drop(other);

    let dir = temp_dir("local");
    let state = AppState::bootstrap(&dir, &onto).expect("bootstrap");
    let local_iri = record(&state, "Local decision before the pull");
    let base = parse_canonical(&kg_text(&dir)).unwrap();

    // `git pull` while the server runs: the base plus the foreign record,
    // minus the local record's description (removed upstream).
    let dropped = base
        .iter()
        .find(|q| {
            q.subject.to_string() == format!("<{local_iri}>")
                && q.predicate.as_str() == state.capture.description
        })
        .expect("local record has a description quad")
        .clone();
    let pulled: Vec<Quad> = base
        .iter()
        .chain(&foreign)
        .filter(|q| **q != dropped)
        .cloned()
        .collect();
    std::fs::write(
        canonical::canonical_path(&dir),
        moosedev::export::canonical_nquads(pulled).unwrap(),
    )
    .unwrap();

    // The next capture reconciles instead of overwriting the pulled file.
    let generation = state.project_write_generation();
    let new_iri = record(&state, "Local decision after the pull");
    assert_eq!(
        state.project_write_generation(),
        generation + 2,
        "the capture and the reconcile hook each bump the write generation"
    );

    let text = kg_text(&dir);
    for quad in &foreign {
        assert!(text.contains(&quad.to_string()), "pulled quad kept: {quad}");
        assert!(store_has(&state, quad), "pulled quad in the store: {quad}");
    }
    assert!(subject_quads(&state, &foreign_iri) > 0);
    assert!(text.contains("Local decision after the pull"));
    assert!(subject_quads(&state, &new_iri) > 0);
    assert!(
        !text.contains(&dropped.to_string()) && !store_has(&state, &dropped),
        "the upstream removal stays removed"
    );
    assert_eq!(
        text,
        moosedev::export::export_canonical_project(&state.store)
            .unwrap()
            .text,
        "kg.nq is the canonical export of the reconciled store"
    );

    // Conflict markers (a merge in progress): the capture succeeds, the file
    // and its base/stamp are left byte-for-byte alone.
    std::fs::write(
        canonical::canonical_path(&dir),
        format!("<<<<<<< HEAD\n{text}=======\n>>>>>>> theirs\n"),
    )
    .unwrap();
    let before = sync_files(&dir);
    let blocked_iri = record(&state, "Local decision during a merge");
    assert!(
        subject_quads(&state, &blocked_iri) > 0,
        "the capture landed"
    );
    assert_eq!(sync_files(&dir), before, "kg.nq/base/stamp untouched");

    drop(state);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir_other);
}
