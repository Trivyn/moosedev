//! Three-way merge of canonical `.moosedev/kg.nq` quad sets.
//!
//! kg.nq is sorted, so git's line merge conflicts on nearly every pull even when the two
//! sides added disjoint quads. This module merges at the quad level instead and reports
//! *semantic* conflicts. It is pure: no store, no ontology, no knowledge of any particular
//! predicate (a recorded Constraint forbids hardcoding ontology IRIs). Callers (the git
//! merge driver, write-through reconciliation) add I/O and SHACL on top.
//!
//! # Merge
//! With B = base, O = ours, T = theirs as quad sets:
//!
//! ```text
//! result = (O ∩ T) ∪ (O − B) ∪ (T − B)
//! ```
//!
//! Every addition on either side is kept and every removal on either side stays removed.
//! (`merge=union` would be wrong: it re-adds quads a supersession deliberately removed.)
//!
//! # Conflicts
//! Let addsX = X − B and remX = B − X. Identical additions on both sides never conflict.
//!
//! - **Competing replacement** on (subject, predicate): side X *replaced* the key (remX and
//!   addsX both have a quad with it) and the other side added a value for the key that X did
//!   not. Set-merging would leave both new values, e.g. a record that one side superseded and
//!   the other retracted ends with two lifecycle-status literals. A plain removal against an
//!   addition (unrelate `concerns A` vs relate `concerns B`) and edits to *different*
//!   predicates of one record are deliberately not conflicts: both merge to what each side
//!   meant.
//! - **Dangling reference**: side X deleted subject S (S had quads as subject in B and has
//!   none in X) while the other side added a quad that mentions S as subject or object. The
//!   conflict is attributed to the added quad's subject.
//! - **Dangling reference, deleted by the merge**: S had quads as subject in B, *both* sides
//!   still have some, and the result has none: each side removed the quads of S the other
//!   kept. Neither side deleted S, so the rule above never fires, yet every quad of the
//!   result that mentions S as object now dangles, though each side alone was consistent.
//!   Each such quad is a conflict on its subject. (A side that deleted S entirely is the rule
//!   above, so the two rules never report the same deletion.)
//! - **Blank node**: blank-node identity is not stable across files, so any input quad that
//!   contains one (as subject, object, or inside a triple term) **fails closed** as a
//!   [`ConflictReason::BlankNode`] conflict on that quad's subject. Conflicts rather than an
//!   error so that [`three_way`] stays total and the result is still rendered with markers for
//!   a human. Records use named UUID IRIs, so this should never fire in practice.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use oxigraph::model::vocab::rdfs;
use oxigraph::model::{NamedNode, NamedOrBlankNode, NamedOrBlankNodeRef, Quad, Term};

use crate::export::canonical_nquads;
use crate::graph_import::parse_canonical;

/// One side of a three-way merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Side {
    Ours,
    Theirs,
}

impl Side {
    pub fn name(self) -> &'static str {
        match self {
            Side::Ours => "ours",
            Side::Theirs => "theirs",
        }
    }
}

/// A semantic conflict, attributed to the subject whose lines get conflict markers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub subject: NamedOrBlankNode,
    pub reason: ConflictReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictReason {
    /// Both sides set different new values for `predicate` and at least one side replaced
    /// the old value. `ours` / `theirs` are the values only that side added (sorted).
    CompetingReplacement {
        predicate: NamedNode,
        replaced_on: Vec<Side>,
        ours: Vec<Term>,
        theirs: Vec<Term>,
    },
    /// A statement in the result mentions `deleted`, a subject that was deleted.
    /// `Some(side)`: that side removed every quad of `deleted`, and the other side added the
    /// statement. `None`: no single side deleted it; each removed the quads of it the other
    /// kept, so only the merge result lacks it, and the statement may come from either side
    /// or from base.
    DanglingReference {
        deleted: NamedOrBlankNode,
        deleted_on: Option<Side>,
    },
    /// An input quad with this subject contains a blank node (fail closed).
    BlankNode,
    /// Added by the merge driver for SHACL violations the merge itself introduced.
    NewShaclViolation { message: String },
}

impl ConflictReason {
    /// Short single-line reason, used in the conflict marker.
    pub fn summary(&self) -> String {
        match self {
            Self::CompetingReplacement { predicate, .. } => {
                format!("competing replacement of {predicate}")
            }
            Self::DanglingReference {
                deleted,
                deleted_on: Some(side),
            } => format!("references {deleted}, deleted on {}", side.name()),
            Self::DanglingReference {
                deleted,
                deleted_on: None,
            } => format!("references {deleted}, deleted by the merge"),
            Self::BlankNode => "blank node".to_string(),
            Self::NewShaclViolation { message } => format!("SHACL: {}", one_line(message)),
        }
    }
}

/// The merged quad set plus any semantic conflicts. `result` is a set in no canonical
/// order; [`render`] (via `canonical_nquads`) canonicalizes it. `conflicts` is public so a
/// caller can append [`ConflictReason::NewShaclViolation`]s before rendering.
#[derive(Debug, Clone)]
pub struct MergeOutcome {
    pub result: Vec<Quad>,
    pub conflicts: Vec<Conflict>,
}

impl MergeOutcome {
    pub fn is_clean(&self) -> bool {
        self.conflicts.is_empty()
    }
}

/// The parsed inputs of [`merge_texts`], for rendering and for SHACL comparisons.
#[derive(Debug, Clone)]
pub struct MergeInputs {
    pub base: Vec<Quad>,
    pub ours: Vec<Quad>,
    pub theirs: Vec<Quad>,
}

/// Parse three canonical kg.nq texts and merge them. Errors if any side is unparseable
/// (including a side that still carries conflict markers); an empty base is fine.
pub fn merge_texts(
    base: &str,
    ours: &str,
    theirs: &str,
) -> anyhow::Result<(MergeOutcome, MergeInputs)> {
    use anyhow::Context as _;
    let inputs = MergeInputs {
        base: parse_canonical(base).context("parsing base kg.nq")?,
        ours: parse_canonical(ours).context("parsing ours kg.nq")?,
        theirs: parse_canonical(theirs).context("parsing theirs kg.nq")?,
    };
    let outcome = three_way(&inputs.base, &inputs.ours, &inputs.theirs);
    Ok((outcome, inputs))
}

type Key<'a> = (&'a NamedOrBlankNode, &'a NamedNode);

fn key(quad: &Quad) -> Key<'_> {
    (&quad.subject, &quad.predicate)
}

/// Three-way quad-set merge with semantic conflict detection (see the module docs).
pub fn three_way(base: &[Quad], ours: &[Quad], theirs: &[Quad]) -> MergeOutcome {
    let b: HashSet<&Quad> = base.iter().collect();
    let o: HashSet<&Quad> = ours.iter().collect();
    let t: HashSet<&Quad> = theirs.iter().collect();

    // Iterate the slices, not the hash sets, so `result` order is deterministic.
    let result: Vec<Quad> = ours
        .iter()
        .filter(|q| t.contains(q) || !b.contains(q))
        .chain(theirs.iter().filter(|q| !b.contains(q) && !o.contains(q)))
        .cloned()
        .collect();

    let adds_o: HashSet<&Quad> = o.difference(&b).copied().collect();
    let adds_t: HashSet<&Quad> = t.difference(&b).copied().collect();
    let only_o: Vec<&Quad> = adds_o.difference(&adds_t).copied().collect();
    let only_t: Vec<&Quad> = adds_t.difference(&adds_o).copied().collect();

    let replaced_o = replaced_keys(&b, &o, &adds_o);
    let replaced_t = replaced_keys(&b, &t, &adds_t);
    let mut conflicts = competing_replacements(&replaced_o, &replaced_t, &only_o, &only_t);
    conflicts.extend(dangling_references(base, ours, &only_t, Side::Ours));
    conflicts.extend(dangling_references(base, theirs, &only_o, Side::Theirs));
    conflicts.extend(merge_deleted_references(base, ours, theirs, &result));
    conflicts.extend(blank_node_conflicts([base, ours, theirs]));

    conflicts.sort_by_cached_key(|c| (c.subject.to_string(), c.reason.summary()));
    conflicts.dedup();
    MergeOutcome { result, conflicts }
}

/// Keys `side` replaced: it removed a base value AND added a value for the same key.
fn replaced_keys<'a>(
    base: &HashSet<&'a Quad>,
    side: &HashSet<&'a Quad>,
    adds: &HashSet<&'a Quad>,
) -> HashSet<Key<'a>> {
    let added: HashSet<Key<'a>> = adds.iter().map(|q| key(q)).collect();
    base.iter()
        .filter(|q| !side.contains(*q))
        .map(|q| key(q))
        .filter(|k| added.contains(k))
        .collect()
}

/// A replaced key conflicts when the *other* side added a value for it that the replacing
/// side did not (`only_*` = additions unique to that side).
fn competing_replacements(
    replaced_o: &HashSet<Key<'_>>,
    replaced_t: &HashSet<Key<'_>>,
    only_o: &[&Quad],
    only_t: &[&Quad],
) -> Vec<Conflict> {
    let values_o = values_by_key(only_o);
    let values_t = values_by_key(only_t);
    let mut conflicts = Vec::new();
    for k in replaced_o.union(replaced_t) {
        let by_o = replaced_o.contains(k);
        let by_t = replaced_t.contains(k);
        let competing = (by_o && values_t.contains_key(k)) || (by_t && values_o.contains_key(k));
        if !competing {
            continue;
        }
        let replaced_on = [(by_o, Side::Ours), (by_t, Side::Theirs)]
            .into_iter()
            .filter_map(|(hit, side)| hit.then_some(side))
            .collect();
        conflicts.push(Conflict {
            subject: k.0.clone(),
            reason: ConflictReason::CompetingReplacement {
                predicate: k.1.clone(),
                replaced_on,
                ours: values_o.get(k).cloned().unwrap_or_default(),
                theirs: values_t.get(k).cloned().unwrap_or_default(),
            },
        });
    }
    conflicts
}

/// Objects per (subject, predicate), each list sorted canonically.
fn values_by_key<'a>(quads: &[&'a Quad]) -> HashMap<Key<'a>, Vec<Term>> {
    let mut map: HashMap<Key<'a>, Vec<Term>> = HashMap::new();
    for q in quads {
        map.entry(key(q)).or_default().push(q.object.clone());
    }
    for values in map.values_mut() {
        values.sort_by_cached_key(Term::to_string);
    }
    map
}

/// Subjects `side` deleted entirely, referenced by quads only the other side added.
fn dangling_references(
    base: &[Quad],
    side: &[Quad],
    other_only_adds: &[&Quad],
    deleted_on: Side,
) -> Vec<Conflict> {
    let present = subjects(side);
    let deleted: HashSet<NamedOrBlankNodeRef<'_>> = base
        .iter()
        .map(|q| q.subject.as_ref())
        .filter(|s| !present.contains(s))
        .collect();
    references_to(&deleted, other_only_adds.iter().copied(), Some(deleted_on))
}

/// Subjects both sides kept but the result lost (each side removed what the other kept),
/// referenced by any quad of the result.
fn merge_deleted_references(
    base: &[Quad],
    ours: &[Quad],
    theirs: &[Quad],
    result: &[Quad],
) -> Vec<Conflict> {
    let (in_o, in_t, in_result) = (subjects(ours), subjects(theirs), subjects(result));
    let deleted: HashSet<NamedOrBlankNodeRef<'_>> = base
        .iter()
        .map(|q| q.subject.as_ref())
        .filter(|s| !in_result.contains(s) && in_o.contains(s) && in_t.contains(s))
        .collect();
    references_to(&deleted, result, None)
}

fn subjects(quads: &[Quad]) -> HashSet<NamedOrBlankNodeRef<'_>> {
    quads.iter().map(|q| q.subject.as_ref()).collect()
}

/// A [`ConflictReason::DanglingReference`] for each quad that mentions a `deleted` node as
/// subject or object, attributed to the quad's subject.
fn references_to<'a>(
    deleted: &HashSet<NamedOrBlankNodeRef<'_>>,
    quads: impl IntoIterator<Item = &'a Quad>,
    deleted_on: Option<Side>,
) -> Vec<Conflict> {
    if deleted.is_empty() {
        return Vec::new();
    }
    let mut conflicts = Vec::new();
    for q in quads {
        let mentioned = std::iter::once(Some(q.subject.as_ref())).chain([object_node(&q.object)]);
        for node in mentioned.flatten().filter(|n| deleted.contains(n)) {
            conflicts.push(Conflict {
                subject: q.subject.clone(),
                reason: ConflictReason::DanglingReference {
                    deleted: node.into_owned(),
                    deleted_on,
                },
            });
        }
    }
    conflicts
}

fn object_node(object: &Term) -> Option<NamedOrBlankNodeRef<'_>> {
    match object {
        Term::NamedNode(n) => Some(n.as_ref().into()),
        Term::BlankNode(b) => Some(b.as_ref().into()),
        _ => None,
    }
}

fn blank_node_conflicts(inputs: [&[Quad]; 3]) -> Vec<Conflict> {
    let subjects: HashSet<&NamedOrBlankNode> = inputs
        .into_iter()
        .flatten()
        .filter(|q| q.subject.is_blank_node() || term_has_blank(&q.object))
        .map(|q| &q.subject)
        .collect();
    subjects
        .into_iter()
        .map(|s| Conflict {
            subject: s.clone(),
            reason: ConflictReason::BlankNode,
        })
        .collect()
}

fn term_has_blank(term: &Term) -> bool {
    match term {
        Term::BlankNode(_) => true,
        Term::Triple(t) => t.subject.is_blank_node() || term_has_blank(&t.object),
        _ => false,
    }
}

/// Render a merge as kg.nq text.
///
/// Clean: exactly `canonical_nquads(result)`. With conflicts: the same canonical text, except
/// each conflicting subject's lines are replaced, at that subject's sorted position, by a
/// git-style block holding ours' and theirs' lines for the subject. The marked text
/// deliberately fails [`parse_canonical`], so a server refuses to boot on it until resolved.
///
/// Canonical order sorts by (graph, subject, predicate, object) strings, so with every quad in
/// one graph a subject's lines are contiguous and ordered by `subject.to_string()`.
/// Concatenating per-subject `canonical_nquads` in that order reproduces the canonical text;
/// a conflicted render therefore requires a single graph.
pub fn render(outcome: &MergeOutcome, ours: &[Quad], theirs: &[Quad]) -> anyhow::Result<String> {
    if outcome.conflicts.is_empty() {
        return canonical_nquads(outcome.result.iter().cloned());
    }
    let graphs: HashSet<_> = outcome
        .result
        .iter()
        .chain(ours)
        .chain(theirs)
        .map(|q| &q.graph_name)
        .collect();
    anyhow::ensure!(
        graphs.len() <= 1,
        "kg merge render: quads span {} graphs; kg.nq must hold one graph",
        graphs.len()
    );

    let mut reasons: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for c in &outcome.conflicts {
        reasons
            .entry(c.subject.to_string())
            .or_default()
            .insert(c.reason.summary());
    }
    let group = |quads: &[Quad], conflicted: bool| {
        let mut groups: BTreeMap<String, Vec<Quad>> = BTreeMap::new();
        for q in quads {
            let subject = q.subject.to_string();
            if reasons.contains_key(&subject) == conflicted {
                groups.entry(subject).or_default().push(q.clone());
            }
        }
        groups
    };
    let clean = group(&outcome.result, false);
    let (ours_by_s, theirs_by_s) = (group(ours, true), group(theirs, true));

    let mut subjects: BTreeSet<&String> = clean.keys().collect();
    subjects.extend(reasons.keys());
    let lines = |groups: &BTreeMap<String, Vec<Quad>>, s: &String| {
        canonical_nquads(groups.get(s).into_iter().flatten().cloned())
    };
    let mut out = String::new();
    for s in subjects {
        match reasons.get(s) {
            None => out.push_str(&lines(&clean, s)?),
            Some(why) => {
                let why: Vec<&str> = why.iter().map(String::as_str).collect();
                out.push_str(&format!("<<<<<<< ours (moosedev-kg: {})\n", why.join("; ")));
                out.push_str(&lines(&ours_by_s, s)?);
                out.push_str("=======\n");
                out.push_str(&lines(&theirs_by_s, s)?);
                out.push_str(">>>>>>> theirs\n");
            }
        }
    }
    Ok(out)
}

/// One-line human description of a conflict for stderr/logs, with the subject's
/// `rdfs:label` from `quads` when present.
pub fn describe(conflict: &Conflict, quads: &[Quad]) -> String {
    let label = quads
        .iter()
        .find(|q| q.subject == conflict.subject && q.predicate.as_ref() == rdfs::LABEL)
        .and_then(|q| match &q.object {
            Term::Literal(l) => Some(format!(" \"{}\"", one_line(l.value()))),
            _ => None,
        })
        .unwrap_or_default();
    let list = |values: &[Term]| {
        let v: Vec<String> = values.iter().map(Term::to_string).collect();
        format!("[{}]", v.join(", "))
    };
    let detail = match &conflict.reason {
        ConflictReason::CompetingReplacement {
            predicate,
            replaced_on,
            ours,
            theirs,
        } => {
            let sides: Vec<&str> = replaced_on.iter().map(|s| s.name()).collect();
            format!(
                "competing replacement of {predicate} (replaced on {}): ours added {}, theirs added {}",
                sides.join(" and "),
                list(ours),
                list(theirs)
            )
        }
        ConflictReason::DanglingReference {
            deleted,
            deleted_on: Some(side),
        } => format!(
            "a new statement references {deleted}, which {} deleted",
            side.name()
        ),
        ConflictReason::DanglingReference {
            deleted,
            deleted_on: None,
        } => format!(
            "references {deleted}, which the merge deleted: each side removed the statements \
             about it that the other kept"
        ),
        ConflictReason::BlankNode => {
            "contains a blank node, whose identity is not stable across files".to_string()
        }
        ConflictReason::NewShaclViolation { message } => {
            format!("new SHACL violation: {}", one_line(message))
        }
    };
    format!("{}{label}: {detail}", conflict.subject)
}

fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::PROJECT_KG_GRAPH_IRI;
    use oxigraph::model::{BlankNode, Literal};

    const STATUS: &str = "urn:test:status";
    const CONCERNS: &str = "urn:test:concerns";
    const OTHER: &str = "urn:test:other";

    fn iri(s: &str) -> NamedNode {
        NamedNode::new_unchecked(s)
    }

    fn lit(s: &str) -> Term {
        Literal::new_simple_literal(s).into()
    }

    fn quad(s: &str, p: &str, o: impl Into<Term>) -> Quad {
        Quad::new(iri(s), iri(p), o, iri(PROJECT_KG_GRAPH_IRI))
    }

    fn label(s: &str, text: &str) -> Quad {
        quad(s, rdfs::LABEL.as_str(), lit(text))
    }

    fn status(s: &str, value: &str) -> Quad {
        quad(s, STATUS, lit(value))
    }

    fn concerns(s: &str, target: &str) -> Quad {
        quad(s, CONCERNS, iri(target))
    }

    /// Base: one accepted record `urn:test:r` concerning A, and an entity `urn:test:e`.
    fn base() -> Vec<Quad> {
        vec![
            label("urn:test:r", "record r"),
            status("urn:test:r", "accepted"),
            concerns("urn:test:r", "urn:test:A"),
            label("urn:test:e", "entity e"),
            quad("urn:test:e", OTHER, lit("x")),
        ]
    }

    fn with(mut quads: Vec<Quad>, add: &[Quad], remove: &[Quad]) -> Vec<Quad> {
        quads.retain(|q| !remove.contains(q));
        quads.extend_from_slice(add);
        quads
    }

    fn set(quads: &[Quad]) -> HashSet<Quad> {
        quads.iter().cloned().collect()
    }

    /// Asserts a clean merge, its symmetry under swapping sides, and that render is the
    /// canonical text of the result. Returns the result set.
    fn clean_merge(b: &[Quad], o: &[Quad], t: &[Quad]) -> HashSet<Quad> {
        let outcome = three_way(b, o, t);
        assert!(
            outcome.is_clean(),
            "unexpected conflicts: {:?}",
            outcome.conflicts
        );
        let swapped = three_way(b, t, o);
        assert!(swapped.is_clean());
        assert_eq!(
            set(&outcome.result),
            set(&swapped.result),
            "merge not symmetric"
        );
        assert_eq!(
            render(&outcome, o, t).unwrap(),
            canonical_nquads(outcome.result.clone()).unwrap()
        );
        assert_eq!(
            render(&outcome, o, t).unwrap(),
            render(&swapped, t, o).unwrap()
        );
        set(&outcome.result)
    }

    #[test]
    fn disjoint_additions_merge_to_the_union() {
        let b = base();
        let o = with(b.clone(), &[label("urn:test:o1", "o1")], &[]);
        let t = with(b.clone(), &[label("urn:test:t1", "t1")], &[]);
        let result = clean_merge(&b, &o, &t);
        let union: HashSet<Quad> = set(&o).union(&set(&t)).cloned().collect();
        assert_eq!(result, union);
    }

    #[test]
    fn removal_stays_removed_against_unrelated_additions() {
        let b = base();
        let removed = quad("urn:test:e", OTHER, lit("x"));
        let o = with(b.clone(), &[], std::slice::from_ref(&removed));
        let t = with(b.clone(), &[label("urn:test:t1", "t1")], &[]);
        let result = clean_merge(&b, &o, &t);
        assert!(
            !result.contains(&removed),
            "union semantics would re-add it"
        );
        assert!(result.contains(&label("urn:test:t1", "t1")));
    }

    #[test]
    fn identical_status_flip_on_both_sides_is_clean() {
        let b = base();
        let flip = |q: Vec<Quad>| {
            with(
                q,
                &[status("urn:test:r", "superseded")],
                &[status("urn:test:r", "accepted")],
            )
        };
        let result = clean_merge(&b, &flip(b.clone()), &flip(b.clone()));
        assert!(result.contains(&status("urn:test:r", "superseded")));
        assert!(!result.contains(&status("urn:test:r", "accepted")));
    }

    #[test]
    fn supersede_vs_retract_is_a_competing_replacement() {
        let b = base();
        let accepted = status("urn:test:r", "accepted");
        let o = with(
            b.clone(),
            &[status("urn:test:r", "superseded")],
            std::slice::from_ref(&accepted),
        );
        let t = with(
            b.clone(),
            &[status("urn:test:r", "deprecated")],
            std::slice::from_ref(&accepted),
        );
        let outcome = three_way(&b, &o, &t);
        assert_eq!(
            outcome.conflicts,
            vec![Conflict {
                subject: iri("urn:test:r").into(),
                reason: ConflictReason::CompetingReplacement {
                    predicate: iri(STATUS),
                    replaced_on: vec![Side::Ours, Side::Theirs],
                    ours: vec![lit("superseded")],
                    theirs: vec![lit("deprecated")],
                },
            }]
        );
        let line = describe(&outcome.conflicts[0], &o);
        assert!(
            line.contains("\"record r\"") && line.contains("competing replacement"),
            "{line}"
        );
    }

    #[test]
    fn status_flip_vs_other_predicate_edit_is_clean() {
        let b = base();
        let o = with(
            b.clone(),
            &[status("urn:test:r", "superseded")],
            &[status("urn:test:r", "accepted")],
        );
        let t = with(b.clone(), &[concerns("urn:test:r", "urn:test:B")], &[]);
        let result = clean_merge(&b, &o, &t);
        assert!(result.contains(&status("urn:test:r", "superseded")));
        assert!(result.contains(&concerns("urn:test:r", "urn:test:B")));
    }

    #[test]
    fn unrelate_vs_relate_on_same_predicate_is_clean() {
        let b = base();
        let o = with(b.clone(), &[], &[concerns("urn:test:r", "urn:test:A")]);
        let t = with(b.clone(), &[concerns("urn:test:r", "urn:test:B")], &[]);
        let result = clean_merge(&b, &o, &t);
        assert!(!result.contains(&concerns("urn:test:r", "urn:test:A")));
        assert!(result.contains(&concerns("urn:test:r", "urn:test:B")));
    }

    #[test]
    fn reference_to_deleted_entity_is_dangling() {
        let b = base();
        let o: Vec<Quad> = b
            .iter()
            .filter(|q| q.subject != iri("urn:test:e").into())
            .cloned()
            .collect();
        let t = with(b.clone(), &[concerns("urn:test:x", "urn:test:e")], &[]);
        let outcome = three_way(&b, &o, &t);
        assert_eq!(
            outcome.conflicts,
            vec![Conflict {
                subject: iri("urn:test:x").into(),
                reason: ConflictReason::DanglingReference {
                    deleted: iri("urn:test:e").into(),
                    deleted_on: Some(Side::Ours),
                },
            }]
        );
        // Mirrored orientation, and a new statement *about* the deleted subject.
        let t2 = with(b.clone(), &[quad("urn:test:e", OTHER, lit("y"))], &[]);
        let outcome = three_way(&b, &t2, &o);
        assert_eq!(outcome.conflicts.len(), 1);
        assert_eq!(outcome.conflicts[0].subject, iri("urn:test:e").into());
        assert!(matches!(
            outcome.conflicts[0].reason,
            ConflictReason::DanglingReference {
                deleted_on: Some(Side::Theirs),
                ..
            }
        ));
    }

    /// Ours removes e's label, theirs removes e's other quad: neither deletes e, the result
    /// has none of it.
    fn split_deletion_of_e(b: &[Quad]) -> (Vec<Quad>, Vec<Quad>) {
        let o = with(b.to_vec(), &[], &[label("urn:test:e", "entity e")]);
        let t = with(b.to_vec(), &[], &[quad("urn:test:e", OTHER, lit("x"))]);
        (o, t)
    }

    #[test]
    fn reference_to_an_entity_the_merge_deleted_is_dangling() {
        let b = base();
        let (o, t) = split_deletion_of_e(&b);
        let t = with(t, &[concerns("urn:test:x", "urn:test:e")], &[]);
        let expected = vec![Conflict {
            subject: iri("urn:test:x").into(),
            reason: ConflictReason::DanglingReference {
                deleted: iri("urn:test:e").into(),
                deleted_on: None,
            },
        }];
        let outcome = three_way(&b, &o, &t);
        assert_eq!(outcome.conflicts, expected);
        assert_eq!(three_way(&b, &t, &o).conflicts, expected, "symmetric");
        assert!(
            !outcome
                .result
                .iter()
                .any(|q| q.subject == iri("urn:test:e").into()),
            "the merge deleted e"
        );
        assert_eq!(
            outcome.conflicts[0].reason.summary(),
            "references <urn:test:e>, deleted by the merge"
        );
        assert!(describe(&outcome.conflicts[0], &t).contains("which the merge deleted"));

        // A reference both sides kept from base dangles the same way.
        let b2 = with(b.clone(), &[concerns("urn:test:y", "urn:test:e")], &[]);
        let (o2, t2) = split_deletion_of_e(&b2);
        let outcome = three_way(&b2, &o2, &t2);
        assert_eq!(outcome.conflicts.len(), 1, "{:?}", outcome.conflicts);
        assert_eq!(outcome.conflicts[0].subject, iri("urn:test:y").into());
    }

    #[test]
    fn split_deletion_without_references_is_clean() {
        let b = base();
        let (o, t) = split_deletion_of_e(&b);
        let result = clean_merge(&b, &o, &t);
        assert!(!result.iter().any(|q| q.subject == iri("urn:test:e").into()));
    }

    #[test]
    fn whole_deletion_is_reported_once_by_the_side_rule() {
        // Ours deletes e entirely; theirs removes part of e and references it. The result
        // lacks e too, but the side rule owns this deletion: one conflict, not two.
        let b = base();
        let o: Vec<Quad> = b
            .iter()
            .filter(|q| q.subject != iri("urn:test:e").into())
            .cloned()
            .collect();
        let t = with(
            b.clone(),
            &[concerns("urn:test:x", "urn:test:e")],
            &[label("urn:test:e", "entity e")],
        );
        let outcome = three_way(&b, &o, &t);
        assert_eq!(outcome.conflicts.len(), 1, "{:?}", outcome.conflicts);
        assert!(matches!(
            outcome.conflicts[0].reason,
            ConflictReason::DanglingReference {
                deleted_on: Some(Side::Ours),
                ..
            }
        ));
    }

    #[test]
    fn empty_base_merges_by_the_same_rules() {
        let o = canonical_nquads([label("urn:test:o1", "o1"), status("urn:test:r", "accepted")])
            .unwrap();
        let t = canonical_nquads([label("urn:test:t1", "t1"), status("urn:test:r", "proposed")])
            .unwrap();
        let (outcome, inputs) = merge_texts("", &o, &t).unwrap();
        assert!(inputs.base.is_empty());
        // Nothing was removed, so nothing was replaced: both values survive, cleanly.
        let result = clean_merge(&inputs.base, &inputs.ours, &inputs.theirs);
        assert_eq!(result, set(&outcome.result));
        assert_eq!(result.len(), 4);
    }

    #[test]
    fn conflicted_render_marks_only_the_subject_and_fails_to_parse() {
        let b = base();
        let accepted = status("urn:test:r", "accepted");
        let extra = [
            label("urn:test:a0", "before"),
            label("urn:test:z9", "after"),
        ];
        let o = with(
            b.clone(),
            &[status("urn:test:r", "superseded")],
            std::slice::from_ref(&accepted),
        );
        let t = with(
            b.clone(),
            &[
                status("urn:test:r", "deprecated"),
                extra[0].clone(),
                extra[1].clone(),
            ],
            std::slice::from_ref(&accepted),
        );
        let outcome = three_way(&b, &o, &t);
        assert_eq!(outcome.conflicts.len(), 1);
        let text = render(&outcome, &o, &t).unwrap();
        assert!(
            parse_canonical(&text).is_err(),
            "marked text must not parse"
        );

        let (start, mid, end) = (
            text.find("<<<<<<< ours (moosedev-kg: competing replacement of <urn:test:status>)\n")
                .unwrap(),
            text.find("=======\n").unwrap(),
            text.find(">>>>>>> theirs\n").unwrap(),
        );
        let ours_block = &text[text[start..].find('\n').unwrap() + start + 1..mid];
        let theirs_block = &text[mid + "=======\n".len()..end];
        let side_lines = |side: &[Quad]| {
            canonical_nquads(
                side.iter()
                    .filter(|q| q.subject == iri("urn:test:r").into())
                    .cloned(),
            )
            .unwrap()
        };
        assert_eq!(ours_block, side_lines(&o));
        assert_eq!(theirs_block, side_lines(&t));
        assert!(ours_block.contains("\"superseded\"") && theirs_block.contains("\"deprecated\""));

        // Outside the block: exactly the canonical result minus the subject's lines, in order.
        let outside = format!(
            "{}{}",
            &text[..start],
            &text[end + ">>>>>>> theirs\n".len()..]
        );
        let expected = canonical_nquads(
            outcome
                .result
                .iter()
                .filter(|q| q.subject != iri("urn:test:r").into())
                .cloned(),
        )
        .unwrap();
        assert_eq!(outside, expected);
        assert!(text[..start].contains("urn:test:a0") && text[end..].contains("urn:test:z9"));
    }

    #[test]
    fn clean_render_is_byte_identical_to_store_export() -> anyhow::Result<()> {
        let b = base();
        let o = with(
            b.clone(),
            &[label("urn:test:o1", "o1")],
            &[quad("urn:test:e", OTHER, lit("x"))],
        );
        let t = with(b.clone(), &[concerns("urn:test:r", "urn:test:B")], &[]);
        let outcome = three_way(&b, &o, &t);
        assert!(outcome.is_clean());
        let store = oxigraph::store::Store::new()?;
        for q in &outcome.result {
            store.insert(q)?;
        }
        assert_eq!(
            crate::export::export_canonical_project(&store)?.text,
            render(&outcome, &o, &t)?
        );
        Ok(())
    }

    #[test]
    fn blank_nodes_fail_closed_as_conflicts() {
        let b = base();
        let blank = quad("urn:test:r", OTHER, BlankNode::new_unchecked("b1"));
        let o = with(b.clone(), &[blank], &[]);
        let outcome = three_way(&b, &o, &b);
        assert_eq!(
            outcome.conflicts,
            vec![Conflict {
                subject: iri("urn:test:r").into(),
                reason: ConflictReason::BlankNode
            }]
        );
        assert!(parse_canonical(&render(&outcome, &o, &b).unwrap()).is_err());
    }

    #[test]
    fn shacl_conflicts_added_by_a_caller_are_rendered() {
        let b = base();
        let mut outcome = three_way(&b, &b, &b);
        outcome.conflicts.push(Conflict {
            subject: iri("urn:test:missing").into(),
            reason: ConflictReason::NewShaclViolation {
                message: "bad\nshape".into(),
            },
        });
        let text = render(&outcome, &b, &b).unwrap();
        assert!(text
            .contains("<<<<<<< ours (moosedev-kg: SHACL: bad shape)\n=======\n>>>>>>> theirs\n"));
        assert!(parse_canonical(&text).is_err());
    }
}
