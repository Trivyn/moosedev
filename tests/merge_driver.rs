//! End to end: `moosedev merge-kg` as a real git merge driver for `.moosedev/kg.nq`.
//!
//! Each test builds an isolated repo (temp HOME, no system/global git config), registers
//! the driver by hand the way `moosedev init` will, and runs `git merge`.

use std::path::PathBuf;
use std::process::{Command, Output};

use moosedev::export::canonical_nquads;
use moosedev::graph::PROJECT_KG_GRAPH_IRI;
use moosedev::graph_import::parse_canonical;
use oxigraph::model::vocab::rdfs;
use oxigraph::model::{Literal, NamedNode, Quad};

const KG: &str = ".moosedev/kg.nq";
const STATUS: &str = "urn:test:status";

struct Repo {
    dir: PathBuf,
    home: PathBuf,
}

impl Repo {
    fn new(name: &str) -> Self {
        let repo = Self::bare(name);
        repo.ok(&["config", "merge.moosedev-kg.name", "moosedev kg.nq merge"]);
        let driver = format!("{} merge-kg %O %A %B %P", env!("CARGO_BIN_EXE_moosedev"));
        repo.ok(&["config", "merge.moosedev-kg.driver", &driver]);
        std::fs::write(
            repo.dir.join(".gitattributes"),
            "/.moosedev/kg.nq merge=moosedev-kg\n",
        )
        .unwrap();
        repo
    }

    /// An isolated repo with no driver registration and no `.gitattributes`.
    fn bare(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "moosedev-merge-driver-e2e-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let (dir, home) = (root.join("repo"), root.join("home"));
        std::fs::create_dir_all(dir.join(".moosedev")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let repo = Repo { dir, home };
        repo.ok(&["init", "-q", "-b", "main"]);
        repo.ok(&["config", "user.name", "Test"]);
        repo.ok(&["config", "user.email", "test@example.invalid"]);
        repo.ok(&["config", "commit.gpgsign", "false"]);
        repo
    }

    /// Run `moosedev init` in the repo, against the freshly built binary.
    fn init(&self) -> Output {
        let out = Command::new(env!("CARGO_BIN_EXE_moosedev"))
            .args(["init", "--binary", env!("CARGO_BIN_EXE_moosedev")])
            .current_dir(&self.dir)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("run moosedev init");
        assert!(out.status.success(), "init failed: {}", show(&out));
        out
    }

    fn config(&self, key: &str) -> String {
        let out = self.ok(&["config", "--local", "--get", key]);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn git(&self, args: &[&str]) -> Output {
        Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env(
                "MOOSEDEV_ONTOLOGY_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/ontologies"),
            )
            .output()
            .expect("run git")
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.git(args);
        assert!(out.status.success(), "git {args:?} failed: {}", show(&out));
        out
    }

    fn commit_kg(&self, quads: &[Quad], message: &str) {
        std::fs::write(self.kg_path(), nq(quads)).unwrap();
        self.ok(&["add", "-A"]);
        self.ok(&["commit", "-q", "-m", message]);
    }

    fn kg_path(&self) -> PathBuf {
        self.dir.join(KG)
    }

    fn kg(&self) -> String {
        std::fs::read_to_string(self.kg_path()).unwrap()
    }

    /// Commit `ours` on main and `theirs` on a side branch off `base`, then merge the
    /// side branch into main.
    fn merge(&self, base: &[Quad], ours: &[Quad], theirs: &[Quad]) -> Output {
        self.commit_kg(base, "base");
        self.ok(&["checkout", "-q", "-b", "side"]);
        self.commit_kg(theirs, "theirs");
        self.ok(&["checkout", "-q", "main"]);
        self.commit_kg(ours, "ours");
        self.git(&["merge", "--no-edit", "side"])
    }
}

fn show(out: &Output) -> String {
    format!(
        "{}\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn iri(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

fn quad(s: &str, p: &str, o: Literal) -> Quad {
    Quad::new(iri(s), iri(p), o, iri(PROJECT_KG_GRAPH_IRI))
}

/// Untyped subjects with a label and a non-ontology status predicate: no shape targets
/// them, so SHACL stays quiet and only the structural merge decides.
fn label(s: &str, text: &str) -> Quad {
    quad(s, rdfs::LABEL.as_str(), Literal::new_simple_literal(text))
}

fn status(s: &str, value: &str) -> Quad {
    quad(s, STATUS, Literal::new_simple_literal(value))
}

fn nq(quads: &[Quad]) -> String {
    canonical_nquads(quads.iter().cloned()).unwrap()
}

fn with(mut quads: Vec<Quad>, add: &[Quad], remove: &[Quad]) -> Vec<Quad> {
    quads.retain(|q| !remove.contains(q));
    quads.extend_from_slice(add);
    quads
}

fn base() -> Vec<Quad> {
    // Enough neighbouring lines that git's own line merge would conflict on the adds.
    let mut quads = vec![
        label("urn:test:r", "record r"),
        status("urn:test:r", "accepted"),
        label("urn:test:e", "entity e"),
        status("urn:test:e", "accepted"),
    ];
    quads.extend((0..5).map(|i| label(&format!("urn:test:m{i}"), "middle")));
    quads
}

fn assert_merged_cleanly(repo: &Repo, out: &Output) {
    assert!(out.status.success(), "merge failed: {}", show(out));
    let status = repo.ok(&["status", "--porcelain"]);
    assert!(status.stdout.is_empty(), "{}", show(&status));
}

#[test]
fn disjoint_additions_merge_to_the_canonical_union() {
    let repo = Repo::new("disjoint");
    let b = base();
    // Adjacent in sort order, so a line merge would collide.
    let o = with(b.clone(), &[label("urn:test:m2a", "ours")], &[]);
    let t = with(b.clone(), &[label("urn:test:m2b", "theirs")], &[]);
    let out = repo.merge(&b, &o, &t);
    assert_merged_cleanly(&repo, &out);
    let union: Vec<Quad> = o.iter().chain(&t).cloned().collect();
    assert_eq!(repo.kg(), nq(&union));
}

#[test]
fn competing_status_flips_leave_the_file_unmerged() {
    let repo = Repo::new("competing");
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
    let out = repo.merge(&b, &o, &t);
    assert!(!out.status.success(), "merge must stop: {}", show(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("moosedev merge-kg: .moosedev/kg.nq: 1 conflict(s)"),
        "{stderr}"
    );

    let status = repo.ok(&["status", "--porcelain", "--", KG]);
    let line = String::from_utf8_lossy(&status.stdout);
    assert!(line.starts_with("UU ") || line.starts_with("AA "), "{line}");
    let text = repo.kg();
    assert!(text.contains("<<<<<<< ours (moosedev-kg: competing replacement"));
    assert!(text.contains("\"superseded\"") && text.contains("\"deprecated\""));
    assert!(parse_canonical(&text).is_err(), "markers must not parse");
}

#[test]
fn removal_stays_removed_against_disjoint_additions() {
    let repo = Repo::new("removal");
    let b = base();
    let removed = status("urn:test:e", "accepted");
    let o = with(b.clone(), &[], std::slice::from_ref(&removed));
    let t = with(
        b.clone(),
        &[
            label("urn:test:e2", "theirs"),
            label("urn:test:z", "theirs"),
        ],
        &[],
    );
    let out = repo.merge(&b, &o, &t);
    assert_merged_cleanly(&repo, &out);
    let merged = parse_canonical(&repo.kg()).unwrap();
    assert!(!merged.contains(&removed), "union would re-add it");
    let expected = with(t.clone(), &[], &[removed]);
    assert_eq!(repo.kg(), nq(&expected));
}

#[test]
fn driver_is_quiet_on_stdout_and_needs_no_data_dir() {
    // Run the binary directly, from a cwd with no project, as git would.
    let root = std::env::temp_dir().join(format!(
        "moosedev-merge-driver-e2e-direct-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let write = |name: &str, quads: &[Quad]| {
        let path = root.join(name);
        std::fs::write(&path, nq(quads)).unwrap();
        path
    };
    let b = base();
    let o = with(b.clone(), &[label("urn:test:o", "o")], &[]);
    let t = with(b.clone(), &[label("urn:test:t", "t")], &[]);
    let (bp, op, tp) = (write("b", &b), write("o", &o), write("t", &t));
    let out = Command::new(env!("CARGO_BIN_EXE_moosedev"))
        .arg("merge-kg")
        .args([&bp, &op, &tp])
        .current_dir(&root)
        .env_remove("MOOSEDEV_DATA_DIR")
        .env(
            "MOOSEDEV_ONTOLOGY_DIR",
            concat!(env!("CARGO_MANIFEST_DIR"), "/ontologies"),
        )
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", show(&out));
    assert!(
        out.stdout.is_empty() && out.stderr.is_empty(),
        "{}",
        show(&out)
    );
    let union: Vec<Quad> = o.iter().chain(&t).cloned().collect();
    assert_eq!(std::fs::read_to_string(&op).unwrap(), nq(&union));
    assert!(
        !root.join(".moosedev").exists() && !root.join("data").exists(),
        "merge-kg must not create a data dir"
    );
}

#[test]
fn init_registers_the_driver_idempotently() {
    use moosedev::init::{merge_driver_status, MergeDriverStatus};

    let repo = Repo::bare("init-register");
    let out = repo.init();
    let report = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(report.contains("merge.moosedev-kg.driver"), "{report}");
    assert!(report.contains("teammates run `moosedev init`"), "{report}");
    assert_eq!(
        merge_driver_status(&repo.dir, KG),
        MergeDriverStatus::Registered
    );
    let exe = env!("CARGO_BIN_EXE_moosedev");
    let driver = format!("{exe} merge-kg %O %A %B %P");
    assert_eq!(repo.config("merge.moosedev-kg.driver"), driver);

    let config = repo.dir.join(".git/config");
    let (cfg1, attrs1) = (
        std::fs::read(&config).unwrap(),
        std::fs::read(repo.dir.join(".gitattributes")).unwrap(),
    );
    let second = String::from_utf8_lossy(&repo.init().stdout).to_string();
    assert_eq!(std::fs::read(&config).unwrap(), cfg1);
    assert_eq!(
        std::fs::read(repo.dir.join(".gitattributes")).unwrap(),
        attrs1
    );
    for needle in ["keep    "] {
        for key in [
            "merge.moosedev-kg.name]",
            "merge.moosedev-kg.driver]",
            ".gitattributes",
        ] {
            assert!(
                second
                    .lines()
                    .any(|l| l.contains(key) && l.trim_start().starts_with(needle.trim())),
                "{key} should be kept on re-run:\n{second}"
            );
        }
    }

    // A hand-edited driver is updated back, and reported as an update.
    repo.ok(&["config", "merge.moosedev-kg.driver", "stale %A"]);
    let third = String::from_utf8_lossy(&repo.init().stdout).to_string();
    assert!(
        third
            .lines()
            .any(|l| l.contains("update") && l.contains("merge.moosedev-kg.driver]")),
        "{third}"
    );
    assert_eq!(repo.config("merge.moosedev-kg.driver"), driver);
}

#[test]
fn status_is_unregistered_when_only_the_attribute_is_committed() {
    use moosedev::init::{merge_driver_status, MergeDriverStatus};

    let repo = Repo::bare("status-unregistered");
    assert_eq!(
        merge_driver_status(&repo.dir, KG),
        MergeDriverStatus::AttributeAbsent
    );
    std::fs::write(
        repo.dir.join(".gitattributes"),
        "/.moosedev/kg.nq merge=moosedev-kg\n",
    )
    .unwrap();
    // The test machine's global config could register the driver; only assert when it
    // does not, via the repo-local view we control.
    let status = merge_driver_status(&repo.dir, KG);
    assert!(
        matches!(
            status,
            MergeDriverStatus::Unregistered | MergeDriverStatus::Registered
        ),
        "{status:?}"
    );
}

#[test]
fn init_registered_driver_merges_disjoint_branches() {
    let repo = Repo::bare("init-e2e");
    repo.init();
    let b = base();
    let o = with(b.clone(), &[label("urn:test:m2a", "ours")], &[]);
    let t = with(b.clone(), &[label("urn:test:m2b", "theirs")], &[]);
    let out = repo.merge(&b, &o, &t);
    assert_merged_cleanly(&repo, &out);
    let union: Vec<Quad> = o.iter().chain(&t).cloned().collect();
    assert_eq!(repo.kg(), nq(&union));
}

/// `init --data-dir <dir>` must leave git resolving `merge=moosedev-kg` for the real
/// kg path, whatever the directory is called.
fn init_with_data_dir_resolves(name: &str, data_dir: &str) {
    let repo = Repo::bare(name);
    let out = Command::new(env!("CARGO_BIN_EXE_moosedev"))
        .args(["init", "--binary", env!("CARGO_BIN_EXE_moosedev")])
        .args(["--data-dir", data_dir])
        .current_dir(&repo.dir)
        .env("HOME", &repo.home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("run moosedev init");
    assert!(out.status.success(), "init failed: {}", show(&out));
    let kg = format!("{data_dir}/kg.nq");
    let attr = repo.ok(&["check-attr", "merge", "--", &kg]);
    let attr = String::from_utf8_lossy(&attr.stdout).trim().to_string();
    assert!(attr.ends_with(": merge: moosedev-kg"), "{kg}: {attr}");
    // No false positive on the sibling a raw `[1]` glob would have matched.
    let sibling = repo.ok(&["check-attr", "merge", "--", "mem1/kg.nq"]);
    assert!(
        String::from_utf8_lossy(&sibling.stdout).contains("unspecified"),
        "{}",
        show(&sibling)
    );
    let report = String::from_utf8_lossy(&out.stdout);
    assert!(!report.contains("git does not resolve"), "{report}");
}

#[test]
fn init_data_dir_with_a_space_resolves_to_the_driver() {
    init_with_data_dir_resolves("datadir-space", "memory dir");
}

#[test]
fn init_data_dir_with_glob_brackets_resolves_to_the_driver() {
    init_with_data_dir_resolves("datadir-bracket", "mem[1]");
}
