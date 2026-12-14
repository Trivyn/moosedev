//! Deterministic ADR artifact rendering from the project knowledge graph.
//!
//! The graph remains the source of truth. This module renders a read-only ADR
//! view for UI/API callers; writing `docs/adr` is intentionally left to the
//! checked-in script/skill workflow.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Write};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use anyhow::Context;
use chrono::{SecondsFormat, Utc};
use oxigraph::model::Term;
use serde::Serialize;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::artifacts::{
    capitalize, date_only, md_cell, nonempty, not_recorded, select_solutions, term_text,
};
use crate::graph::{AppState, PROJECT_KG_GRAPH_IRI};

pub const INDEX_FILENAME: &str = "0000-index.md";

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct AdrGenerationOptions {
    /// Retained for Rust callers that configured the previous batched reader.
    /// The bulk reader always takes one graph snapshot.
    pub batch_size: usize,
}

impl Default for AdrGenerationOptions {
    fn default() -> Self {
        Self { batch_size: 20 }
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct AdrSet {
    pub generated_at: String,
    pub graph_decisions: usize,
    pub adr_files: usize,
    pub index_filename: String,
    pub index_markdown: String,
    pub adrs: Vec<AdrDocument>,
    pub warnings: AdrWarnings,
}

impl AdrSet {
    pub fn summaries(&self) -> Vec<AdrSummary> {
        self.adrs.iter().map(AdrDocument::summary).collect()
    }

    pub fn find_by_num(&self, num: &str) -> Option<&AdrDocument> {
        self.adrs.iter().find(|adr| adr.num == num)
    }

    pub fn zip_archive(&self) -> anyhow::Result<Vec<u8>> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            let options = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o644);

            writer.start_file(INDEX_FILENAME, options)?;
            writer.write_all(self.index_markdown.as_bytes())?;
            for adr in &self.adrs {
                writer.start_file(adr.filename.as_str(), options)?;
                writer.write_all(adr.markdown.as_bytes())?;
            }
            writer.finish()?;
        }
        Ok(cursor.into_inner())
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct AdrSummary {
    pub num: String,
    pub title: String,
    pub status: String,
    pub date: String,
    pub author: String,
    pub iri: String,
    pub filename: String,
    /// Complete rendered detail content used by list clients for local search.
    ///
    /// Keeping relationship-derived Markdown here lets clients search the same
    /// content they display without issuing one detail request per ADR.
    pub search_text: String,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct AdrDocument {
    pub num: String,
    pub title: String,
    pub status: String,
    pub date: String,
    pub author: String,
    pub iri: String,
    pub filename: String,
    pub markdown: String,
}

impl AdrDocument {
    pub fn summary(&self) -> AdrSummary {
        AdrSummary {
            num: self.num.clone(),
            title: self.title.clone(),
            status: self.status.clone(),
            date: self.date.clone(),
            author: self.author.clone(),
            iri: self.iri.clone(),
            filename: self.filename.clone(),
            search_text: self.markdown.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, Eq, PartialEq, Serialize)]
pub struct AdrWarnings {
    pub missing_context: Vec<String>,
    pub missing_decision: Vec<String>,
    pub missing_successor: Vec<String>,
    pub missing_reciprocal: Vec<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct Meta {
    num: String,
    iri: String,
    title: String,
    status: String,
    ts: String,
    author: String,
    slug: String,
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
struct Cluster {
    rows: BTreeMap<String, Vec<Row>>,
}

impl Cluster {
    fn get(&self, rel: &str) -> &[Row] {
        self.rows.get(rel).map(Vec::as_slice).unwrap_or(&[])
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct Row {
    node: String,
    nlabel: String,
    ndesc: String,
}

/// Daemon-owned memo for the current project write generation. Publication
/// and invalidation share a short lock, separate from the single-flight build.
#[derive(Default)]
pub struct AdrSetMemo {
    cached: Mutex<Option<(AdrGenerationOptions, Arc<AdrSet>)>>,
    rebuild: Mutex<()>,
    http_rebuild: Arc<tokio::sync::Mutex<()>>,
}

impl AdrSetMemo {
    /// Run a generation bump while holding the same lock as cached reads, then
    /// discard the old value. Once this returns, no reader can still obtain a
    /// memo from before the bump.
    pub(crate) fn invalidate(&self, bump_generation: impl FnOnce()) {
        let mut memo = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        bump_generation();
        *memo = None;
    }

    fn get(&self, options: &AdrGenerationOptions) -> Option<Arc<AdrSet>> {
        self.cached
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|(cached_options, _)| cached_options == options)
            .map(|(_, set)| Arc::clone(set))
    }

    fn get_or_build(
        &self,
        options: &AdrGenerationOptions,
        generation: impl Fn() -> u64,
        render: impl Fn() -> anyhow::Result<AdrSet>,
    ) -> anyhow::Result<Arc<AdrSet>> {
        if let Some(set) = self.get(options) {
            return Ok(set);
        }
        let _rebuild = self.rebuild.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(set) = self.get(options) {
            return Ok(set);
        }
        let mut may_retry = true;
        loop {
            let started = Instant::now();
            let version = generation();
            let rendered = render();
            let mut memo = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
            let current = generation() == version;
            if !current && may_retry {
                may_retry = false;
                continue;
            }
            let set = Arc::new(rendered?);
            // During a sustained write burst, serve the last coherent snapshot
            // to this caller so the build cannot starve. Only cache a current set.
            if current {
                *memo = Some((options.clone(), Arc::clone(&set)));
            }
            drop(memo);
            tracing::debug!(
                generation = version,
                adr_files = set.adr_files,
                elapsed_ms = started.elapsed().as_millis(),
                cached = current,
                "rendered ADR set"
            );
            return Ok(set);
        }
    }
}

/// Read through the daemon's single-flight ADR memo.
pub fn generate_adr_set_cached(
    state: &AppState,
    options: AdrGenerationOptions,
) -> anyhow::Result<Arc<AdrSet>> {
    state.adr_memo.get_or_build(
        &options,
        || state.project_write_generation(),
        || generate_adr_set(state, options.clone()),
    )
}

pub(crate) async fn load_adr_set(state: Arc<AppState>) -> anyhow::Result<Arc<AdrSet>> {
    let options = AdrGenerationOptions::default();
    if let Some(set) = state.adr_memo.get(&options) {
        return Ok(set);
    }
    let rebuild = state.adr_memo.http_rebuild.clone().lock_owned().await;
    if let Some(set) = state.adr_memo.get(&options) {
        return Ok(set);
    }
    tokio::task::spawn_blocking(move || {
        // Hold the gate even if the HTTP request is cancelled mid-build.
        let _rebuild = rebuild;
        generate_adr_set_cached(&state, options)
    })
    .await?
}

pub fn generate_adr_set(state: &AppState, options: AdrGenerationOptions) -> anyhow::Result<AdrSet> {
    if options.batch_size == 0 {
        anyhow::bail!("ADR generation batch size must be >= 1");
    }

    let AdrInputs {
        records,
        clusters,
        count,
    } = read_adr_inputs(state)?;
    let by_iri: HashMap<String, Meta> = records
        .iter()
        .map(|record| (record.iri.clone(), record.clone()))
        .collect();
    let generated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);

    if records.is_empty() {
        return Ok(AdrSet {
            generated_at,
            graph_decisions: count,
            adr_files: 0,
            index_filename: INDEX_FILENAME.to_string(),
            index_markdown:
                "# Architecture Decision Records\n\nNo architectural decisions recorded yet.\n"
                    .to_string(),
            adrs: Vec::new(),
            warnings: AdrWarnings::default(),
        });
    }

    let adrs: Vec<AdrDocument> = records
        .iter()
        .map(|meta| render_adr_document(meta, &clusters, &by_iri))
        .collect();
    let warnings = summarize_warnings(&records, &clusters, &by_iri);
    let index_markdown = render_index(&records, &clusters, &by_iri, &generated_at);

    Ok(AdrSet {
        generated_at,
        graph_decisions: count,
        adr_files: adrs.len(),
        index_filename: INDEX_FILENAME.to_string(),
        index_markdown,
        adrs,
        warnings,
    })
}

struct AdrInputs {
    records: Vec<Meta>,
    clusters: HashMap<String, Cluster>,
    count: usize,
}

#[derive(Default)]
struct NodeText {
    labels: Vec<String>,
    descriptions: Vec<String>,
}

fn read_adr_inputs(state: &AppState) -> anyhow::Result<AdrInputs> {
    let rows = select_solutions(&state.store, &adr_input_query(state)?)?;
    let mut records = Vec::new();
    let mut seen_slugs = HashMap::<String, usize>::new();
    let mut edges = Vec::new();
    let mut adr_subjects = HashSet::new();
    let mut text_by_node = HashMap::<Term, NodeText>::new();

    for row in rows {
        let row = row?;
        let value = |name: &str| row.get(name).map(term_text).unwrap_or_default();
        let Some(Term::Literal(kind)) = row.get("kind") else {
            anyhow::bail!("missing ADR input row kind");
        };
        match kind.value() {
            "metadata" => {
                let decision = row.get("ad").context("missing ADR subject")?;
                adr_subjects.insert(decision.clone());
                let title = value("title");
                let base_slug = slugify(&title);
                let count = seen_slugs.entry(base_slug.clone()).or_default();
                *count += 1;
                let slug = if *count == 1 {
                    base_slug
                } else {
                    format!("{base_slug}-{count}")
                };
                records.push(Meta {
                    num: format!("{:04}", records.len() + 1),
                    iri: term_text(decision),
                    title,
                    status: value("status"),
                    ts: value("ts"),
                    author: value("author"),
                    slug,
                });
            }
            "edge" => edges.push((
                value("ad"),
                value("rel"),
                row.get("node").context("missing ADR edge target")?.clone(),
            )),
            "text" => {
                let text = text_by_node
                    .entry(row.get("node").context("missing ADR text subject")?.clone())
                    .or_default();
                if value("p") == moose::RDFS_LABEL {
                    text.labels.push(value("value"));
                } else {
                    text.descriptions.push(value("value"));
                }
            }
            _ => anyhow::bail!("unknown ADR input row kind"),
        }
    }

    let mut clusters = HashMap::<String, Cluster>::new();
    let empty = [String::new()];
    for (decision, relation, node) in edges {
        let text = text_by_node.get(&node);
        let labels = text
            .map(|text| text.labels.as_slice())
            .filter(|labels| !labels.is_empty())
            .unwrap_or(&empty);
        let descriptions = text
            .map(|text| text.descriptions.as_slice())
            .filter(|descriptions| !descriptions.is_empty())
            .unwrap_or(&empty);
        let node = term_text(&node);
        let rows = clusters
            .entry(decision)
            .or_default()
            .rows
            .entry(relation)
            .or_default();
        // Match the optional joins for absent or multi-valued node text.
        for label in labels {
            for description in descriptions {
                rows.push(Row {
                    node: node.clone(),
                    nlabel: label.clone(),
                    ndesc: description.clone(),
                });
            }
        }
    }
    for decision in &adr_subjects {
        if let Some(text) = text_by_node
            .get(decision)
            .filter(|text| !text.descriptions.is_empty())
        {
            let iri = term_text(decision);
            clusters
                .entry(iri.clone())
                .or_default()
                .rows
                .entry("hasDescription".to_owned())
                .or_default()
                .extend(text.descriptions.iter().map(|description| Row {
                    node: iri.clone(),
                    nlabel: String::new(),
                    ndesc: description.clone(),
                }));
        }
    }
    Ok(AdrInputs {
        records,
        clusters,
        count: adr_subjects.len(),
    })
}

fn adr_input_query(state: &AppState) -> anyhow::Result<String> {
    let decision_class = state.resolve_class("ArchitecturalDecision")?;
    let edge_values = [
        "isMotivatedBy",
        "weighs",
        "resultsIn",
        "concerns",
        "hasRationale",
        "supersedes",
        "isSupersededBy",
    ]
    .into_iter()
    .map(|local| {
        state
            .resolve_object_property(local)
            .map(|iri| format!("(<{iri}> \"{local}\")"))
    })
    .collect::<anyhow::Result<Vec<_>>>()?
    .join(" ");
    let constrains = state.resolve_object_property("constrains")?;
    let label = moose::RDFS_LABEL;
    let description = &state.capture.description;

    // The linked-node OPTIONALs made each VALUES batch expensive on the
    // deployed Oxigraph version. Read raw edges and node text once, then
    // join them inside the renderer.
    Ok(format!(
        r#"
SELECT ?kind ?ad ?title ?status ?ts ?author ?rel ?node ?p ?value WHERE {{
  GRAPH <{PROJECT_KG_GRAPH_IRI}> {{
    {{
      ?ad a <{decision_class}> .
      OPTIONAL {{ ?ad <{label}> ?title }}
      OPTIONAL {{ ?ad <{}> ?status }}
      OPTIONAL {{ ?ad <{}> ?ts }}
      OPTIONAL {{ ?ad <{}> ?author }}
      BIND("metadata" AS ?kind)
    }} UNION {{
      ?ad a <{decision_class}> .
      VALUES (?p ?rel) {{ {edge_values} }}
      ?ad ?p ?node . FILTER(isIRI(?node))
      BIND("edge" AS ?kind)
    }} UNION {{
      ?ad a <{decision_class}> .
      ?node <{constrains}> ?ad .
      BIND("constrains" AS ?rel)
      BIND("edge" AS ?kind)
    }} UNION {{
      VALUES ?p {{ <{label}> <{description}> }}
      ?node ?p ?value .
      BIND("text" AS ?kind)
    }}
  }}
}} ORDER BY ?kind ?ts ?ad ?rel ?node ?value ?title ?status ?author
"#,
        state.capture.status, state.capture.timestamp, state.capture.author,
    ))
}

fn render_adr_document(
    meta: &Meta,
    clusters: &HashMap<String, Cluster>,
    by_iri: &HashMap<String, Meta>,
) -> AdrDocument {
    let markdown = render_adr(meta, clusters, by_iri);
    AdrDocument {
        num: meta.num.clone(),
        title: meta.title.clone(),
        status: render_status_label(meta, clusters, by_iri),
        date: date_only(&meta.ts),
        author: not_recorded(&meta.author),
        iri: meta.iri.clone(),
        filename: filename(meta),
        markdown,
    }
}

fn render_adr(
    meta: &Meta,
    clusters: &HashMap<String, Cluster>,
    by_iri: &HashMap<String, Meta>,
) -> String {
    let cluster = cluster_for(clusters, meta);
    let mut lines = vec![
        format!("# {}. {}", meta.num, meta.title),
        String::new(),
        format!("- Status: {}", render_status(meta, clusters, by_iri)),
        format!("- Date: {}", date_only(&meta.ts)),
        format!("- Author: {}", not_recorded(&meta.author)),
    ];

    for older in cluster
        .get("supersedes")
        .iter()
        .filter_map(|row| by_iri.get(&row.node))
    {
        lines.push(format!("- Supersedes: {}", adr_link(older)));
    }

    lines.extend([String::new(), "## Context".to_string()]);
    let context_rows = cluster
        .get("isMotivatedBy")
        .iter()
        .chain(cluster.get("constrains").iter());
    let mut context_written = false;
    for row in context_rows {
        lines.push(node_bullet(row));
        context_written = true;
    }
    if !context_written {
        lines.push("No motivating requirement or constraint recorded.".to_string());
    }

    lines.extend([String::new(), "## Decision".to_string()]);
    let self_descs: Vec<&str> = cluster
        .get("hasDescription")
        .iter()
        .filter_map(|row| nonempty(&row.ndesc))
        .collect();
    let rationales: Vec<&str> = cluster
        .get("hasRationale")
        .iter()
        .filter_map(|row| nonempty(&row.ndesc))
        .collect();
    if self_descs.is_empty() {
        lines.push("No decision description recorded.".to_string());
    } else {
        lines.push(self_descs.join("\n\n"));
    }
    lines.push(String::new());
    if rationales.is_empty() {
        lines.push("No separate rationale recorded.".to_string());
    } else {
        lines.push(rationales.join("\n\n"));
    }

    lines.extend([String::new(), "## Considered Options".to_string()]);
    if cluster.get("weighs").is_empty() {
        lines.push("No alternatives recorded.".to_string());
    } else {
        lines.extend(cluster.get("weighs").iter().map(node_bullet));
    }

    lines.extend([String::new(), "## Consequences".to_string()]);
    if cluster.get("resultsIn").is_empty() {
        lines.push("No consequences recorded.".to_string());
    } else {
        lines.extend(cluster.get("resultsIn").iter().map(node_bullet));
    }

    if !cluster.get("concerns").is_empty() {
        lines.extend([String::new(), "## Affects".to_string()]);
        for row in cluster.get("concerns") {
            let label = nonempty(&row.nlabel).unwrap_or(&row.node);
            lines.push(format!("- {} (`{}`)", label, row.node));
        }
    }

    lines.extend([
        String::new(),
        "---".to_string(),
        format!(
            "Source: graph record `{}`. Generated view - regenerate from the graph; do not hand-edit.",
            meta.iri
        ),
        String::new(),
    ]);
    lines.join("\n")
}

fn render_index(
    records: &[Meta],
    clusters: &HashMap<String, Cluster>,
    by_iri: &HashMap<String, Meta>,
    generated_at: &str,
) -> String {
    let date = generated_at.split('T').next().unwrap_or(generated_at);
    let mut lines = vec![
        "# Architecture Decision Records".to_string(),
        String::new(),
        format!("> **Generated view.** Rendered from the MOOSEDev knowledge graph on {date}."),
        "> The graph is the source of truth - **regenerate, do not hand-edit.** Scope: architectural"
            .to_string(),
        "> decisions only; constraints, patterns, and lessons are rendered by sibling artifact skills."
            .to_string(),
        String::new(),
        "| # | Title | Status | Date |".to_string(),
        "|---|-------|--------|------|".to_string(),
    ];

    for meta in records {
        let status = render_status_label(meta, clusters, by_iri);
        lines.push(format!(
            "| {} | [{}]({}) | {} | {} |",
            meta.num,
            md_cell(&meta.title),
            filename(meta),
            md_cell(&status),
            date_only(&meta.ts)
        ));
    }
    lines.push(String::new());
    lines.join("\n")
}

fn summarize_warnings(
    records: &[Meta],
    clusters: &HashMap<String, Cluster>,
    by_iri: &HashMap<String, Meta>,
) -> AdrWarnings {
    let mut warnings = AdrWarnings::default();
    for meta in records {
        let cluster = cluster_for(clusters, meta);

        for row in cluster.get("supersedes") {
            if let Some(older) = by_iri.get(&row.node) {
                let older_cluster = cluster_for(clusters, older);
                if !older_cluster
                    .get("isSupersededBy")
                    .iter()
                    .any(|inverse| inverse.node == meta.iri)
                {
                    warnings
                        .missing_reciprocal
                        .push(format!("{} -> {}", older.num, meta.num));
                }
            }
        }

        if cluster.get("isMotivatedBy").is_empty() && cluster.get("constrains").is_empty() {
            warnings.missing_context.push(meta.num.clone());
        }
        if cluster.get("hasDescription").is_empty() {
            warnings.missing_decision.push(meta.num.clone());
        }
        if meta.status.eq_ignore_ascii_case("superseded")
            && cluster.get("isSupersededBy").is_empty()
        {
            warnings.missing_successor.push(meta.num.clone());
        }
    }
    warnings
}

fn render_status(
    meta: &Meta,
    clusters: &HashMap<String, Cluster>,
    by_iri: &HashMap<String, Meta>,
) -> String {
    if meta.status.eq_ignore_ascii_case("superseded") {
        return cluster_for(clusters, meta)
            .get("isSupersededBy")
            .iter()
            .find_map(|row| by_iri.get(&row.node))
            .map(|successor| format!("Superseded by {}", adr_link(successor)))
            .unwrap_or_else(|| "Superseded (successor not recorded)".to_string());
    }
    render_plain_status(&meta.status)
}

fn render_status_label(
    meta: &Meta,
    clusters: &HashMap<String, Cluster>,
    by_iri: &HashMap<String, Meta>,
) -> String {
    if meta.status.eq_ignore_ascii_case("superseded") {
        return cluster_for(clusters, meta)
            .get("isSupersededBy")
            .iter()
            .find_map(|row| by_iri.get(&row.node))
            .map(|successor| format!("Superseded by ADR-{}", successor.num))
            .unwrap_or_else(|| "Superseded (successor not recorded)".to_string());
    }
    render_plain_status(&meta.status)
}

fn render_plain_status(status: &str) -> String {
    match status.to_ascii_lowercase().as_str() {
        "accepted" => "Accepted".to_string(),
        "proposed" => "Proposed".to_string(),
        "deprecated" => "Deprecated".to_string(),
        "" => "not recorded".to_string(),
        other => capitalize(other),
    }
}

fn cluster_for<'a>(clusters: &'a HashMap<String, Cluster>, meta: &Meta) -> &'a Cluster {
    static EMPTY_CLUSTER: std::sync::OnceLock<Cluster> = std::sync::OnceLock::new();
    clusters
        .get(&meta.iri)
        .unwrap_or_else(|| EMPTY_CLUSTER.get_or_init(Cluster::default))
}

fn filename(meta: &Meta) -> String {
    format!("{}-{}.md", meta.num, meta.slug)
}

fn adr_link(meta: &Meta) -> String {
    format!("[ADR-{}]({})", meta.num, filename(meta))
}

fn slugify(title: &str) -> String {
    crate::artifacts::slugify(title, "decision")
}

fn node_bullet(row: &Row) -> String {
    match (nonempty(&row.nlabel), nonempty(&row.ndesc)) {
        (Some(label), Some(desc)) => format!("- {label}: {desc} (`{}`)", row.node),
        (Some(label), None) => format!("- {label} (`{}`)", row.node),
        (None, Some(desc)) => format!("- {desc} (`{}`)", row.node),
        (None, None) => format!("- `{}`", row.node),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn slugify_disambiguates_empty_and_repeated_titles() {
        assert_eq!(
            slugify("ADR generation uses a checked-in script"),
            "adr-generation-uses-a-checked-in-script"
        );
        assert_eq!(slugify(""), "decision");
    }

    #[test]
    fn render_status_links_superseded_successor() {
        let old = Meta {
            num: "0001".to_string(),
            iri: "https://example.test/old".to_string(),
            title: "Old".to_string(),
            status: "superseded".to_string(),
            ts: "2026-06-25T00:00:00Z".to_string(),
            author: "test".to_string(),
            slug: "old".to_string(),
        };
        let new = Meta {
            num: "0002".to_string(),
            iri: "https://example.test/new".to_string(),
            title: "New".to_string(),
            status: "accepted".to_string(),
            ts: "2026-06-26T00:00:00Z".to_string(),
            author: "test".to_string(),
            slug: "new".to_string(),
        };
        let mut clusters = HashMap::new();
        let old_cluster = Cluster {
            rows: BTreeMap::from([(
                "isSupersededBy".to_string(),
                vec![Row {
                    node: new.iri.clone(),
                    nlabel: String::new(),
                    ndesc: String::new(),
                }],
            )]),
        };
        clusters.insert(old.iri.clone(), old_cluster);
        clusters.insert(new.iri.clone(), Cluster::default());
        let by_iri = HashMap::from([(old.iri.clone(), old.clone()), (new.iri.clone(), new)]);

        assert_eq!(
            render_status(&old, &clusters, &by_iri),
            "Superseded by [ADR-0002](0002-new.md)"
        );
    }

    #[test]
    fn project_write_invalidates_an_in_flight_build_without_waiting() {
        let dir = std::env::temp_dir().join(format!(
            "moosedev-adr-lock-race-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let ontology_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ontologies");
        let state = Arc::new(AppState::bootstrap(&dir, &ontology_dir).expect("bootstrap"));
        let (snapshot_tx, snapshot_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let builds = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let state = &state;
            let builds = &builds;
            let builder = scope.spawn(move || {
                let options = AdrGenerationOptions::default();
                state.adr_memo.get_or_build(
                    &options,
                    || state.project_write_generation(),
                    || {
                        let rendered = generate_adr_set(state, options.clone())?;
                        if builds.fetch_add(1, Ordering::Relaxed) == 0 {
                            snapshot_tx.send(()).expect("announce old snapshot");
                            resume_rx.recv().expect("resume build");
                        }
                        Ok(rendered)
                    },
                )
            });
            snapshot_rx.recv().expect("first snapshot was rendered");
            scope.spawn(move || {
                use oxigraph::model::{NamedNode, Quad};
                let node = |iri: &str| NamedNode::new(iri).unwrap();
                state
                    .store
                    .insert(&Quad::new(
                        node("urn:test:new-adr"),
                        node(moose::RDF_TYPE),
                        node(
                            state
                                .resolve_class("ArchitecturalDecision")
                                .unwrap()
                                .as_str(),
                        ),
                        node(PROJECT_KG_GRAPH_IRI),
                    ))
                    .expect("insert ADR");
                state.note_project_write();
                done_tx.send(()).expect("announce completed write hook");
            });
            let write_completed = done_rx.recv_timeout(Duration::from_secs(5));
            let waiter = scope
                .spawn(move || generate_adr_set_cached(state, AdrGenerationOptions::default()));
            resume_tx.send(()).expect("finish the build");
            assert!(write_completed.is_ok(), "write waited for the ADR rebuild");
            let refreshed = builder.join().expect("builder").expect("refreshed set");
            let shared = waiter.join().expect("waiter").expect("same refreshed set");
            assert_eq!(refreshed.graph_decisions, 1);
            assert!(Arc::ptr_eq(&refreshed, &shared));
            assert_eq!(builds.load(Ordering::Relaxed), 2);
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_writes_return_a_snapshot_without_caching_it() {
        let memo = AdrSetMemo::default();
        let options = AdrGenerationOptions::default();
        let generation = std::cell::Cell::new(0);
        let snapshot = memo
            .get_or_build(
                &options,
                || generation.get(),
                || {
                    let version = generation.get();
                    if version < 3 {
                        memo.invalidate(|| generation.set(version + 1));
                    }
                    Ok(AdrSet {
                        generated_at: version.to_string(),
                        graph_decisions: 0,
                        adr_files: 0,
                        index_filename: INDEX_FILENAME.to_string(),
                        index_markdown: String::new(),
                        adrs: Vec::new(),
                        warnings: AdrWarnings::default(),
                    })
                },
            )
            .unwrap();
        assert_eq!(generation.get(), 2);
        assert_eq!(snapshot.generated_at, "1");
        assert!(memo.get(&options).is_none());
    }
}
