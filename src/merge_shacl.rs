//! The SHACL layer of a kg.nq three-way merge, shared by the `moosedev merge-kg` git driver
//! ([`crate::merge_driver`]) and the running server's runtime reconcile
//! ([`crate::canonical`]).
//!
//! [`crate::kg_merge`] is purely structural. Two sides can each conform while their union
//! breaks a shape (two `playsRole` values against `sh:maxCount 1`), so a structurally clean
//! merge is validated too: a violation present in the result but in neither input is one the
//! merge *introduced*, and becomes a [`ConflictReason::NewShaclViolation`] conflict. A
//! violation already on one side was there before the merge and never blocks it.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Context as _;
use moose::shacl::{ShaclSeverity, ShaclViolation};
use oxigraph::model::{BlankNode, GraphNameRef, NamedNode, NamedNodeRef, NamedOrBlankNode, Quad};
use oxigraph::store::Store;

use crate::graph::authoritative::ONTOLOGY_GRAPH_IRIS;
use crate::graph::PROJECT_KG_GRAPH_IRI;
use crate::kg_merge::{Conflict, ConflictReason};

/// Identity of a SHACL violation across validation runs, from the report's structured
/// fields (never the message text). Blank-node shapes (anonymous property shapes) are
/// dropped from the key: their labels are not guaranteed stable between runs, and
/// (focus, path, component, value) already identifies the finding.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ViolationKey {
    pub focus_node: String,
    pub path: Option<String>,
    pub component: String,
    pub value: Option<String>,
    pub shape: Option<String>,
}

impl ViolationKey {
    pub fn of(v: &ShaclViolation) -> Self {
        Self {
            focus_node: v.focus_node.clone(),
            path: v.result_path.clone(),
            component: v.source_constraint_component.clone(),
            value: v.value.clone(),
            shape: (!v.source_shape.starts_with("_:")).then(|| v.source_shape.clone()),
        }
    }
}

/// The result violations whose key occurs on neither side: the ones the merge introduced.
/// A violation already present in ours or theirs was there before the merge and does not
/// block it.
pub fn introduced<'a, V>(
    result: &'a BTreeMap<ViolationKey, V>,
    ours: &BTreeMap<ViolationKey, V>,
    theirs: &BTreeMap<ViolationKey, V>,
) -> Vec<(&'a ViolationKey, &'a V)> {
    result
        .iter()
        .filter(|(key, _)| !ours.contains_key(*key) && !theirs.contains_key(*key))
        .collect()
}

/// An in-memory store with the ontologies loaded once; each check swaps the project graph.
/// Safe to share between threads: checks are serialized on the swap.
pub struct ShaclChecker {
    store: Store,
    /// Held across a project-graph swap and its validation, so concurrent checks cannot
    /// validate each other's quads.
    swap: Mutex<()>,
}

impl ShaclChecker {
    /// Load the shipped ontologies and shapes from `ontology_dir` (the merge driver, which
    /// never opens the data dir).
    pub fn from_ontology_dir(ontology_dir: &Path) -> anyhow::Result<Self> {
        let store = Store::new()?;
        crate::ontology::load_ontologies(&store, ontology_dir)
            .with_context(|| format!("loading ontologies from {}", ontology_dir.display()))?;
        Ok(Self::over(store))
    }

    /// Copy the domain and shape graphs from a store that already holds them (the running
    /// server's live store, loaded at bootstrap). Only those graphs are read.
    pub fn from_store(live: &Store) -> anyhow::Result<Self> {
        let store = Store::new()?;
        for graph in ONTOLOGY_GRAPH_IRIS {
            let name = GraphNameRef::NamedNode(NamedNodeRef::new(graph)?);
            let quads = live
                .quads_for_pattern(None, None, None, Some(name))
                .collect::<Result<Vec<_>, _>>()
                .with_context(|| format!("copying ontology graph {graph}"))?;
            anyhow::ensure!(!quads.is_empty(), "ontology graph {graph} is not loaded");
            store.extend(quads)?;
        }
        Ok(Self::over(store))
    }

    fn over(store: Store) -> Self {
        Self {
            store,
            swap: Mutex::new(()),
        }
    }

    /// Violation-severity results for `quads` as the project graph, by key. Warnings are
    /// advisories and never affect conformance (as in `validate_project`). Unlike
    /// `validate_project`, this includes the code shapes (see `run_merge_shacl_on`).
    pub fn violations(
        &self,
        quads: &[Quad],
    ) -> anyhow::Result<BTreeMap<ViolationKey, ShaclViolation>> {
        // The guard protects no data, so a poisoned one is still usable: the next swap
        // starts by clearing the graph.
        let _swap = self
            .swap
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let graph = NamedNodeRef::new(PROJECT_KG_GRAPH_IRI)?;
        self.store.clear_graph(graph)?;
        self.store.extend(quads.iter().cloned())?;
        let report = crate::validation::run_merge_shacl_on(&self.store)?;
        Ok(report
            .violations
            .into_iter()
            .filter(|v| v.severity == ShaclSeverity::Violation)
            .map(|v| (ViolationKey::of(&v), v))
            .collect())
    }

    /// SHACL violations in `result` (the merge of `ours` and `theirs`) that neither side
    /// had, as conflicts on their focus node. Ours and theirs are validated only when the
    /// result has violations at all, so a conforming merge costs one validation.
    pub fn new_violations(
        &self,
        result: &[Quad],
        ours: &[Quad],
        theirs: &[Quad],
    ) -> anyhow::Result<Vec<Conflict>> {
        let in_result = self.violations(result)?;
        if in_result.is_empty() {
            return Ok(Vec::new());
        }
        let in_ours = self.violations(ours)?;
        let in_theirs = self.violations(theirs)?;
        introduced(&in_result, &in_ours, &in_theirs)
            .into_iter()
            .map(|(key, v)| {
                Ok(Conflict {
                    subject: focus_subject(&key.focus_node)?,
                    reason: ConflictReason::NewShaclViolation {
                        message: violation_message(v),
                    },
                })
            })
            .collect()
    }
}

fn focus_subject(focus: &str) -> anyhow::Result<NamedOrBlankNode> {
    Ok(match focus.strip_prefix("_:") {
        Some(id) => BlankNode::new(id)?.into(),
        None => NamedNode::new(focus)
            .with_context(|| format!("SHACL focus node {focus:?} is not an IRI"))?
            .into(),
    })
}

/// `<component> on <path> (value: <v>): <message>`, with local names for readability.
fn violation_message(v: &ShaclViolation) -> String {
    let mut out = local_name(&v.source_constraint_component).to_string();
    if let Some(path) = &v.result_path {
        out.push_str(&format!(" on {}", local_name(path)));
    }
    if let Some(value) = &v.value {
        out.push_str(&format!(" (value: {value})"));
    }
    if let Some(message) = &v.message {
        out.push_str(&format!(": {message}"));
    }
    out
}

fn local_name(iri: &str) -> &str {
    iri.rsplit(['/', '#']).next().unwrap_or(iri)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(focus: &str) -> ViolationKey {
        ViolationKey {
            focus_node: focus.into(),
            path: Some("urn:p".into()),
            component: "sh:ClassConstraintComponent".into(),
            value: Some("urn:v".into()),
            shape: None,
        }
    }

    #[test]
    fn introduced_is_the_result_minus_both_sides() {
        let map = |focuses: &[&str]| -> BTreeMap<ViolationKey, ()> {
            focuses.iter().map(|f| (key(f), ())).collect()
        };
        let result = map(&["urn:a", "urn:b", "urn:c"]);
        let new = introduced(&result, &map(&["urn:a"]), &map(&["urn:b"]));
        assert_eq!(
            new.into_iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
            vec![key("urn:c")]
        );
        assert!(introduced(&map(&["urn:a"]), &map(&[]), &map(&["urn:a"])).is_empty());
    }

    /// A checker copied from a store that loaded the ontologies reports exactly what one
    /// loaded from the directory reports.
    #[test]
    fn a_checker_copied_from_a_live_store_matches_one_loaded_from_disk() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ontologies");
        let live = Store::new().unwrap();
        crate::ontology::load_ontologies(&live, &dir).unwrap();
        let copied = ShaclChecker::from_store(&live).unwrap();
        let loaded = ShaclChecker::from_ontology_dir(&dir).unwrap();
        // A record with no required fields violates the InformationRecord shape.
        let bare = vec![Quad::new(
            NamedNode::new_unchecked("urn:test:r"),
            NamedNode::new_unchecked(moose::RDF_TYPE),
            NamedNode::new_unchecked(
                "https://trivyn.io/ontologies/software/architecture#ArchitecturalDecision",
            ),
            NamedNode::new_unchecked(PROJECT_KG_GRAPH_IRI),
        )];
        let from_copy = copied.violations(&bare).unwrap();
        assert!(!from_copy.is_empty(), "the bare record violates");
        assert_eq!(
            from_copy.keys().collect::<Vec<_>>(),
            loaded.violations(&bare).unwrap().keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_store_without_ontologies_cannot_build_a_checker() {
        let err = ShaclChecker::from_store(&Store::new().unwrap())
            .err()
            .expect("no ontology graphs");
        assert!(err.to_string().contains("is not loaded"), "{err}");
    }
}
