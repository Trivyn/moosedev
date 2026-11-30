//! `moosedev merge-kg`: the git merge driver for `.moosedev/kg.nq`.
//!
//! Git configures it as `driver = moosedev merge-kg %O %A %B %P` and expects the result in
//! the **ours** file (`%A`): exit 0 for a clean merge, non-zero to leave the path unmerged
//! with `%A`'s content. `%O` may be empty (no common ancestor); `%P` is only for messages.
//!
//! The merge itself is [`crate::kg_merge`]. This module adds I/O, a SHACL check that turns
//! violations the merge *introduced* into conflicts, and a fail-closed error path.
//!
//! # Fail closed
//! An internal error (an input that does not parse, such as one still carrying conflict
//! markers; an ontology that does not load; I/O) must never leave `%A` as plain ours behind
//! an error: a user who `git add`s it silently drops theirs. Instead the driver writes git's
//! own text merge (`git merge-file`) into `%A` and exits 1 even when that merge is
//! textually clean, because nothing verified it. Only if that also fails is `%A` left
//! untouched, with exit 2.
//!
//! The driver never opens the RocksDB store or the data dir, never starts a server, and
//! needs no LLM, so it runs while a daemon holds the store lock.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::Context as _;
use moose::shacl::{ShaclSeverity, ShaclViolation};
use oxigraph::model::{BlankNode, NamedNode, NamedNodeRef, NamedOrBlankNode, Quad};
use oxigraph::store::Store;

use crate::graph::PROJECT_KG_GRAPH_IRI;
use crate::kg_merge::{self, Conflict, ConflictReason, MergeInputs, MergeOutcome};

/// What the driver did, and the process exit code git should see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverOutcome {
    /// The canonical merge result was written into ours.
    Clean,
    /// The merge result, with conflict blocks, was written into ours.
    Conflicted { conflicts: usize },
    /// An internal error; git's text merge was written into ours instead.
    FellBack { error: String },
    /// An internal error, and the text merge failed too; ours is untouched.
    Failed { error: String },
}

impl DriverOutcome {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Clean => 0,
            Self::Conflicted { .. } | Self::FellBack { .. } => 1,
            Self::Failed { .. } => 2,
        }
    }
}

/// Run the driver: merge `base`/`ours`/`theirs`, write the result into `ours`, and report
/// on `log` (stderr in production). `display` is git's `%P`, used only in messages.
/// Total: every error is folded into [`DriverOutcome::FellBack`] or
/// [`DriverOutcome::Failed`] (see the module docs).
pub fn run(
    base: &Path,
    ours: &Path,
    theirs: &Path,
    display: Option<&str>,
    ontology_dir: &Path,
    log: &mut dyn Write,
) -> DriverOutcome {
    let shown = display
        .map(str::to_owned)
        .unwrap_or_else(|| ours.display().to_string());
    let merged = merge_files(base, ours, theirs, ontology_dir)
        .and_then(|merged| write_atomically(ours, merged.text.as_bytes()).map(|()| merged));
    match merged {
        Ok(merged) if merged.outcome.is_clean() => DriverOutcome::Clean,
        Ok(merged) => {
            report_conflicts(log, &shown, &merged.outcome, &merged.inputs);
            DriverOutcome::Conflicted {
                conflicts: merged.outcome.conflicts.len(),
            }
        }
        Err(error) => fall_back(base, ours, theirs, &shown, error, log),
    }
}

struct Merged {
    text: String,
    outcome: MergeOutcome,
    inputs: MergeInputs,
}

fn merge_files(
    base: &Path,
    ours: &Path,
    theirs: &Path,
    ontology_dir: &Path,
) -> anyhow::Result<Merged> {
    let read = |path: &Path, side: &str| {
        std::fs::read_to_string(path).with_context(|| format!("reading {side} {}", path.display()))
    };
    let (mut outcome, inputs) = kg_merge::merge_texts(
        &read(base, "base")?,
        &read(ours, "ours")?,
        &read(theirs, "theirs")?,
    )?;
    // A structural conflict already sends the file to a human; SHACL adds nothing then.
    if outcome.is_clean() {
        let checker = ShaclChecker::new(ontology_dir)?;
        outcome.conflicts = checker.new_violations(&outcome.result, &inputs)?;
    }
    let text = kg_merge::render(&outcome, &inputs.ours, &inputs.theirs)?;
    Ok(Merged {
        text,
        outcome,
        inputs,
    })
}

/// Write `bytes` to a sibling temp file and rename it over `path`, so a failed write never
/// leaves `path` truncated (the fallback re-reads it).
fn write_atomically(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".moosedev-merge-kg.tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let written = std::fs::write(&tmp, bytes)
        .and_then(|()| std::fs::rename(&tmp, path))
        .with_context(|| format!("writing merge result to {}", path.display()));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn report_conflicts(
    log: &mut dyn Write,
    shown: &str,
    outcome: &MergeOutcome,
    inputs: &MergeInputs,
) {
    // Labels: the result first, then each side (a conflicted subject's lines may be absent
    // from the result).
    let labels: Vec<Quad> = outcome
        .result
        .iter()
        .chain(&inputs.ours)
        .chain(&inputs.theirs)
        .cloned()
        .collect();
    let n = outcome.conflicts.len();
    let _ = writeln!(log, "moosedev merge-kg: {shown}: {n} conflict(s)");
    for conflict in &outcome.conflicts {
        let _ = writeln!(log, "  {}", kg_merge::describe(conflict, &labels));
    }
    let _ = writeln!(
        log,
        "To resolve: edit each `<<<<<<< ours (moosedev-kg: …)` block in {shown}, keep the \
         lines that should survive (ours, theirs, or a mix), delete the marker lines, then \
         `git add {shown}`. A server will not start on a file that still has markers."
    );
}

/// The fail-closed path: write `git merge-file`'s text merge into ours (exit 1), or leave
/// ours untouched if even that fails (exit 2).
fn fall_back(
    base: &Path,
    ours: &Path,
    theirs: &Path,
    shown: &str,
    error: anyhow::Error,
    log: &mut dyn Write,
) -> DriverOutcome {
    let error = format!("{error:#}");
    let _ = writeln!(log, "moosedev merge-kg: {shown}: error: {error}");
    match text_merge(base, ours, theirs).and_then(|text| write_atomically(ours, &text)) {
        Ok(()) => {
            let _ = writeln!(
                log,
                "moosedev merge-kg: {shown}: fell back to a text merge (git merge-file). The \
                 result is unverified: review it, resolve any <<<<<<< blocks, then \
                 `git add {shown}`."
            );
            DriverOutcome::FellBack { error }
        }
        Err(fallback) => {
            let _ = writeln!(
                log,
                "moosedev merge-kg: {shown}: the text-merge fallback failed too ({fallback:#}). \
                 {shown} still holds only OURS: do not `git add` it as is, or theirs is lost. \
                 Merge by hand from `git show :1:{shown}` (base), `:2:` (ours) and `:3:` (theirs)."
            );
            DriverOutcome::Failed {
                error: format!("{error}; fallback: {fallback:#}"),
            }
        }
    }
}

/// `git merge-file -p` over the three inputs. Its exit status is the conflict count
/// (capped at 127) or negative on error.
fn text_merge(base: &Path, ours: &Path, theirs: &Path) -> anyhow::Result<Vec<u8>> {
    let output = Command::new("git")
        .args([
            "merge-file",
            "-p",
            "-L",
            "ours",
            "-L",
            "base",
            "-L",
            "theirs",
        ])
        .arg(ours)
        .arg(base)
        .arg(theirs)
        .stdin(Stdio::null())
        .output()
        .context("running git merge-file")?;
    match output.status.code() {
        Some(0..=127) => Ok(output.stdout),
        _ => anyhow::bail!(
            "git merge-file failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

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
struct ShaclChecker {
    store: Store,
}

impl ShaclChecker {
    fn new(ontology_dir: &Path) -> anyhow::Result<Self> {
        let store = Store::new()?;
        crate::ontology::load_ontologies(&store, ontology_dir)
            .with_context(|| format!("loading ontologies from {}", ontology_dir.display()))?;
        Ok(Self { store })
    }

    /// Violation-severity results for `quads` as the project graph, by key. Warnings are
    /// advisories and never affect conformance (as in `validate_project`). Unlike
    /// `validate_project`, this includes the code shapes (see `run_merge_shacl_on`).
    fn violations(&self, quads: &[Quad]) -> anyhow::Result<BTreeMap<ViolationKey, ShaclViolation>> {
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

    /// SHACL violations in `result` that neither side had, as conflicts on their focus node.
    /// Ours and theirs are validated only when the result has violations at all.
    fn new_violations(
        &self,
        result: &[Quad],
        inputs: &MergeInputs,
    ) -> anyhow::Result<Vec<Conflict>> {
        let in_result = self.violations(result)?;
        if in_result.is_empty() {
            return Ok(Vec::new());
        }
        let in_ours = self.violations(&inputs.ours)?;
        let in_theirs = self.violations(&inputs.theirs)?;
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
    use crate::export::canonical_nquads;
    use crate::graph_import::parse_canonical;
    use oxigraph::model::vocab::{rdf, rdfs, xsd};
    use oxigraph::model::{Literal, Term};
    use std::path::PathBuf;

    const STATUS: &str = "urn:test:status";
    const ARCH: &str = "https://trivyn.io/ontologies/software/architecture#";

    fn ontology_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("ontologies")
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "moosedev-merge-driver-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn iri(s: &str) -> NamedNode {
        NamedNode::new_unchecked(s)
    }

    fn arch(local: &str) -> NamedNode {
        iri(&format!("{ARCH}{local}"))
    }

    fn quad(s: &str, p: NamedNode, o: impl Into<Term>) -> Quad {
        Quad::new(iri(s), p, o, iri(PROJECT_KG_GRAPH_IRI))
    }

    fn label(s: &str, text: &str) -> Quad {
        quad(
            s,
            rdfs::LABEL.into_owned(),
            Literal::new_simple_literal(text),
        )
    }

    fn status(s: &str, value: &str) -> Quad {
        quad(s, iri(STATUS), Literal::new_simple_literal(value))
    }

    fn typed(s: &str, class: &str) -> Quad {
        quad(s, rdf::TYPE.into_owned(), arch(class))
    }

    /// A typed record carrying what the InformationRecord shape requires.
    fn record(s: &str, class: &str, title: &str) -> Vec<Quad> {
        let string = |v: &str| Literal::new_simple_literal(v);
        vec![
            typed(s, class),
            label(s, title),
            quad(s, arch("hasAuthor"), string("test")),
            quad(s, arch("hasLifecycleStatus"), string("accepted")),
            quad(
                s,
                arch("hasTimestamp"),
                Literal::new_typed_literal("2026-11-30T00:00:00Z", xsd::DATE_TIME),
            ),
        ]
    }

    fn with(mut quads: Vec<Quad>, add: &[Quad], remove: &[Quad]) -> Vec<Quad> {
        quads.retain(|q| !remove.contains(q));
        quads.extend_from_slice(add);
        quads
    }

    fn base() -> Vec<Quad> {
        vec![
            label("urn:test:r", "record r"),
            status("urn:test:r", "accepted"),
            label("urn:test:e", "entity e"),
        ]
    }

    struct Files {
        base: PathBuf,
        ours: PathBuf,
        theirs: PathBuf,
    }

    fn write_files(name: &str, b: &str, o: &str, t: &str) -> Files {
        let dir = scratch(name);
        let files = Files {
            base: dir.join("base.nq"),
            ours: dir.join("ours.nq"),
            theirs: dir.join("theirs.nq"),
        };
        std::fs::write(&files.base, b).unwrap();
        std::fs::write(&files.ours, o).unwrap();
        std::fs::write(&files.theirs, t).unwrap();
        files
    }

    fn nq(quads: &[Quad]) -> String {
        canonical_nquads(quads.iter().cloned()).unwrap()
    }

    fn drive(files: &Files) -> (DriverOutcome, String, String) {
        let mut log = Vec::new();
        let outcome = run(
            &files.base,
            &files.ours,
            &files.theirs,
            Some(".moosedev/kg.nq"),
            &ontology_dir(),
            &mut log,
        );
        let written = std::fs::read_to_string(&files.ours).unwrap();
        (outcome, written, String::from_utf8(log).unwrap())
    }

    #[test]
    fn clean_merge_writes_the_canonical_union_into_ours() {
        let b = base();
        let o = with(b.clone(), &[label("urn:test:o1", "o1")], &[]);
        let t = with(b.clone(), &[label("urn:test:t1", "t1")], &[]);
        let files = write_files("clean", &nq(&b), &nq(&o), &nq(&t));
        let (outcome, written, log) = drive(&files);
        assert_eq!(outcome, DriverOutcome::Clean);
        assert_eq!(outcome.exit_code(), 0);
        let union: Vec<Quad> = o.iter().chain(&t).cloned().collect();
        assert_eq!(written, nq(&union));
        assert!(log.is_empty(), "clean merge is quiet: {log}");
    }

    #[test]
    fn conflict_writes_markers_and_reports() {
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
            &[accepted],
        );
        let files = write_files("conflict", &nq(&b), &nq(&o), &nq(&t));
        let (outcome, written, log) = drive(&files);
        assert_eq!(outcome, DriverOutcome::Conflicted { conflicts: 1 });
        assert_eq!(outcome.exit_code(), 1);
        assert!(written.contains("<<<<<<< ours (moosedev-kg: competing replacement"));
        assert!(written.contains("\"superseded\"") && written.contains("\"deprecated\""));
        assert!(parse_canonical(&written).is_err());
        assert!(
            log.starts_with("moosedev merge-kg: .moosedev/kg.nq: 1 conflict(s)\n"),
            "{log}"
        );
        assert!(
            log.contains("\"record r\"") && log.contains("git add .moosedev/kg.nq"),
            "{log}"
        );
    }

    #[test]
    fn empty_base_merges() {
        let o = vec![label("urn:test:o1", "o1")];
        let t = vec![label("urn:test:t1", "t1")];
        let files = write_files("empty-base", "", &nq(&o), &nq(&t));
        let (outcome, written, _) = drive(&files);
        assert_eq!(outcome, DriverOutcome::Clean);
        assert_eq!(written, nq(&[o[0].clone(), t[0].clone()]));
    }

    #[test]
    fn unparseable_ours_falls_back_to_git_merge_file() {
        let b = base();
        let marked = format!("<<<<<<< ours\n{}=======\n>>>>>>> theirs\n", nq(&b));
        let t = with(b.clone(), &[label("urn:test:t1", "t1")], &[]);
        let files = write_files("fallback", &nq(&b), &marked, &nq(&t));
        let expected = Command::new("git")
            .args([
                "merge-file",
                "-p",
                "-L",
                "ours",
                "-L",
                "base",
                "-L",
                "theirs",
            ])
            .arg(&files.ours)
            .arg(&files.base)
            .arg(&files.theirs)
            .output()
            .unwrap()
            .stdout;
        let (outcome, written, log) = drive(&files);
        assert!(
            matches!(outcome, DriverOutcome::FellBack { .. }),
            "{outcome:?}"
        );
        assert_eq!(outcome.exit_code(), 1);
        assert_eq!(written.as_bytes(), expected.as_slice());
        assert!(
            log.contains("parsing ours kg.nq") && log.contains("fell back to a text merge"),
            "{log}"
        );
    }

    #[test]
    fn missing_ontologies_fail_closed_even_when_the_text_merge_is_clean() {
        let b = base();
        let o = with(b.clone(), &[label("urn:test:o1", "o1")], &[]);
        let files = write_files("no-onto", &nq(&b), &nq(&o), &nq(&b));
        let mut log = Vec::new();
        let outcome = run(
            &files.base,
            &files.ours,
            &files.theirs,
            None,
            Path::new("/nonexistent/moosedev-ontologies"),
            &mut log,
        );
        assert!(
            matches!(outcome, DriverOutcome::FellBack { .. }),
            "{outcome:?}"
        );
        assert_eq!(outcome.exit_code(), 1);
        // git merge-file's clean merge of (b, o, b) is o.
        assert_eq!(std::fs::read_to_string(&files.ours).unwrap(), nq(&o));
    }

    #[test]
    fn failed_fallback_leaves_ours_untouched() {
        let dir = scratch("failed");
        let ours = dir.join("ours.nq");
        let marked = "<<<<<<< not n-quads\n";
        std::fs::write(&ours, marked).unwrap();
        let mut log = Vec::new();
        let outcome = run(
            &dir.join("missing-base.nq"),
            &ours,
            &dir.join("missing-theirs.nq"),
            Some("kg.nq"),
            &ontology_dir(),
            &mut log,
        );
        assert!(
            matches!(outcome, DriverOutcome::Failed { .. }),
            "{outcome:?}"
        );
        assert_eq!(outcome.exit_code(), 2);
        assert_eq!(std::fs::read_to_string(&ours).unwrap(), marked);
        let log = String::from_utf8(log).unwrap();
        assert!(log.contains("do not `git add` it"), "{log}");
    }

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

    /// C is a Constraint and X an AntiPattern in base. Ours retypes C to Requirement; theirs
    /// adds `X violates C`. Each side conforms; the structural merge is clean; the union has
    /// an AntiPattern violating a non-Constraint.
    fn interaction() -> (Vec<Quad>, Vec<Quad>, Vec<Quad>) {
        let mut b = record("urn:test:C", "Constraint", "constraint C");
        b.extend(record("urn:test:X", "AntiPattern", "antipattern X"));
        let o = with(
            b.clone(),
            &[typed("urn:test:C", "Requirement")],
            &[typed("urn:test:C", "Constraint")],
        );
        let t = with(
            b.clone(),
            &[quad("urn:test:X", arch("violates"), iri("urn:test:C"))],
            &[],
        );
        (b, o, t)
    }

    #[test]
    fn interaction_only_shacl_violation_is_a_conflict() {
        let (b, o, t) = interaction();
        let checker = ShaclChecker::new(&ontology_dir()).unwrap();
        for side in [&b, &o, &t] {
            let v = checker.violations(side).unwrap();
            assert!(v.is_empty(), "side must conform: {v:#?}");
        }
        assert!(
            kg_merge::three_way(&b, &o, &t).is_clean(),
            "structurally clean"
        );

        let files = write_files("shacl-new", &nq(&b), &nq(&o), &nq(&t));
        let (outcome, written, log) = drive(&files);
        assert_eq!(outcome, DriverOutcome::Conflicted { conflicts: 1 }, "{log}");
        assert!(
            written.contains("<<<<<<< ours (moosedev-kg: SHACL: "),
            "{written}"
        );
        assert!(
            log.contains("<urn:test:X> \"antipattern X\": new SHACL violation: ClassConstraintComponent on violates"),
            "{log}"
        );
    }

    const CODE: &str = "https://trivyn.io/ontologies/software/code#";

    fn code(local: &str) -> NamedNode {
        iri(&format!("{CODE}{local}"))
    }

    /// Base: a CodeEntity carrying what CodeEntityShape requires, with no role, and two
    /// CodeRole individuals. Ours gives it one role and theirs the other.
    fn role_interaction() -> (Vec<Quad>, Vec<Quad>, Vec<Quad>) {
        let string = |v: &str| Literal::new_simple_literal(v);
        let entity = "urn:test:fn";
        let mut b = vec![
            quad(entity, rdf::TYPE.into_owned(), code("CodeEntity")),
            label(entity, "entity fn"),
            quad(entity, code("hasSubstrateSymbol"), string("scip . fn().")),
            quad(entity, code("hasEntityKind"), string("Function")),
        ];
        for role in ["urn:test:role/glue", "urn:test:role/boundary"] {
            b.push(quad(role, rdf::TYPE.into_owned(), code("CodeRole")));
        }
        let plays = |role: &str| quad(entity, code("playsRole"), iri(role));
        let o = with(b.clone(), &[plays("urn:test:role/glue")], &[]);
        let t = with(b.clone(), &[plays("urn:test:role/boundary")], &[]);
        (b, o, t)
    }

    #[test]
    fn code_shape_max_count_broken_only_by_the_merge_is_a_conflict() {
        let (b, o, t) = role_interaction();
        let checker = ShaclChecker::new(&ontology_dir()).unwrap();
        for side in [&b, &o, &t] {
            let v = checker.violations(side).unwrap();
            assert!(v.is_empty(), "side must conform: {v:#?}");
        }
        // No side removed a playsRole value, so this is not a competing replacement: only
        // the SHACL layer can catch it.
        assert!(
            kg_merge::three_way(&b, &o, &t).is_clean(),
            "structurally clean"
        );

        let files = write_files("shacl-code", &nq(&b), &nq(&o), &nq(&t));
        let (outcome, written, log) = drive(&files);
        assert_eq!(outcome, DriverOutcome::Conflicted { conflicts: 1 }, "{log}");
        assert!(
            written.contains("<<<<<<< ours (moosedev-kg: SHACL: MaxCountConstraintComponent"),
            "{written}"
        );
        assert!(
            log.contains("<urn:test:fn> \"entity fn\": new SHACL violation: MaxCountConstraintComponent on playsRole"),
            "{log}"
        );
    }

    #[test]
    fn violation_already_on_one_side_does_not_block_the_merge() {
        // Ours already carries the dangling-class violation; theirs adds an unrelated label.
        let (_, _, t) = interaction();
        let o = with(
            t.clone(),
            &[typed("urn:test:C", "Requirement")],
            &[typed("urn:test:C", "Constraint")],
        );
        let checker = ShaclChecker::new(&ontology_dir()).unwrap();
        assert_eq!(checker.violations(&o).unwrap().len(), 1, "ours violates");
        let t2 = with(t.clone(), &[label("urn:test:t1", "t1")], &[]);
        let files = write_files("shacl-old", &nq(&t), &nq(&o), &nq(&t2));
        let (outcome, written, log) = drive(&files);
        assert_eq!(outcome, DriverOutcome::Clean, "{log}");
        let expected: Vec<Quad> = o
            .iter()
            .cloned()
            .chain([label("urn:test:t1", "t1")])
            .collect();
        assert_eq!(written, nq(&expected));
    }
}
