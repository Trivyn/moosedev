//! MCP server surface for MOOSEDev (stdio transport via `rmcp`).
//!
//! Exposes the durable knowledge-graph tools over MCP. Tool handlers stay thin:
//! validate input, map it to the domain layer, format the result. The typed
//! write goes through MOOSE's cache-coherent `kg::assert_instance` (via `graph`).

use std::sync::Arc;

use chrono::Utc;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, Content, Implementation, ProtocolVersion, ServerCapabilities, ServerInfo,
};
use rmcp::service::RequestContext;
use rmcp::{
    schemars, tool, tool_handler, tool_router, ErrorData as McpError, RoleServer, ServerHandler,
};
use serde_json::json;

use crate::alignment;
use crate::export::{self, ExportFormat, ExportScope};
use crate::graph::{self, AppState, RecordInput, SupersedeInput};
use crate::provenance;
use crate::{sparql, validation};

const SERVER_INSTRUCTIONS: &str = "MOOSEDev is durable, authoritative structured project memory. Before non-trivial work, call `get_relevant_context` with no `topic` for a broad current inventory; set `limit` up to 100, or use `sparql` when completeness matters. Use `get_relevant_context` for fast hybrid recall, `query` for one focused relationship question, and `sparql` for exact or exhaustive structural reads. Before editing a specific function, type, or module, call `get_entity_dossier`; an empty dossier does not replace project recall. Run `align_concepts` before introducing a new knowledge term. When you capture a decision, LINK it: assert `isMotivatedBy` to the Requirement or Constraint that drove it, and `concerns` to the SystemComponent it touches — an unlinked record is findable only by lexical luck. After capturing a record, report its kind, title, and IRI. Correct existing knowledge with `supersede_decision` or `retract_decision` instead of duplicating it. If code diverges from a ratified record and you cannot cite a recorded decision that chose the code's behavior, treat the record as correct and the code as defective. Run `validate_against_architecture` after any graph write.";

/// Tool result helpers — the `vec![Content::text(..)]` wrapping repeats across
/// every handler, so name it once.
fn tool_ok(message: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![Content::text(message.into())])
}
fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![Content::text(message.into())])
}

/// Report a failed write: a stale or conflicting one starts with
/// [`graph::WriteConflict::CODE`] so clients can recognize it, any other says
/// what `action` failed.
fn write_error(action: &str, error: &anyhow::Error) -> CallToolResult {
    match error.downcast_ref::<graph::WriteConflict>() {
        Some(conflict) => tool_error(format!("{}: {conflict}", graph::WriteConflict::CODE)),
        None => tool_error(format!("failed to {action}: {error}")),
    }
}

/// Format link suggestions as confirm-ready `relate` lines. Empty when there are
/// none, so callers can stay silent (honest empty state, invariant #6).
fn format_suggestions(suggestions: &[graph::LinkSuggestion]) -> String {
    let mut out = String::new();
    for s in suggestions {
        // Render in subject→object order with both endpoints named, so the arrow
        // points the same way as the `relate` below it (an Inverse-direction edge
        // shown as `predicate → candidate` reads as the reverse, illegal orientation).
        out.push_str(&format!(
            "\n  • \"{}\" ({}) -{}-> \"{}\" ({})\n      relate subject_iri={} predicate={} object_iri={}",
            s.subject_title, s.subject_kind, s.predicate_local, s.object_title, s.object_kind,
            s.subject_iri, s.predicate_local, s.object_iri
        ));
    }
    out
}

fn format_path_list(paths: &[String]) -> String {
    if paths.is_empty() {
        "(none)".to_string()
    } else {
        format!("[{}]", paths.join(", "))
    }
}

/// Reply to a repeated `record_important_decision`: the original record as it
/// stands now, which later edits may have moved on from what was sent.
fn format_existing_record(kind: &str, existing: &graph::ExistingRecord) -> String {
    let mut reply = format!(
        "Already recorded {kind} → {} (same idempotency_key and request; nothing new was written)",
        existing.iri
    );
    if !existing.links.is_empty() {
        let links: Vec<String> = existing
            .links
            .iter()
            .map(|e| format!("{} → {}", e.predicate_local, e.object_iri))
            .collect();
        reply.push_str(&format!("\nLinked: {}", links.join(", ")));
    }
    if let Some(status) = &existing.status {
        reply.push_str(&format!("\nStatus: {status}"));
        if let Some(successor) = &existing.successor {
            reply.push_str(&format!(", replaced by {successor}"));
        }
    }
    reply
}

fn format_record_line(record: &graph::LinkedRecord) -> String {
    format!("  - {} \"{}\" ({})", record.kind, record.title, record.iri)
}

/// Plain-text report for `retire_component`, built only from the outcome.
/// Every list is shown whole: a retirement is reviewed once, and a truncated
/// preview would hide exactly what the confirmation is for.
fn format_retire_report(out: &graph::RetireOutcome) -> String {
    let who = format!("\"{}\" ({})", out.component_name, out.component_iri);
    let mut lines = Vec::new();
    let head = match (&out.successor, out.dry_run) {
        (Some((iri, name)), true) => {
            format!("DRY RUN — nothing written: would merge {who} into \"{name}\" ({iri}); it becomes superseded.")
        }
        (Some((iri, name)), false) => {
            format!(
                "Merged {who} into \"{name}\" ({iri}); it is now superseded (rationale {}).",
                out.rationale_iri.as_deref().unwrap_or("-")
            )
        }
        (None, true) => {
            format!("DRY RUN — nothing written: would retire {who}; it becomes deprecated.")
        }
        (None, false) => format!(
            "Retired {who}; it is now deprecated (rationale {}).",
            out.rationale_iri.as_deref().unwrap_or("-")
        ),
    };
    lines.push(head);

    if !out.affected_constraints.is_empty() {
        let label = match &out.successor {
            Some((_, name)) => format!("Constraints whose reach widens to \"{name}\""),
            None => "Constraints no longer delivered".to_string(),
        };
        lines.push(format!("\n{label} ({}):", out.affected_constraints.len()));
        lines.extend(
            out.affected_constraints
                .iter()
                .map(|c| format!("  - \"{}\" ({})", c.title, c.iri)),
        );
    }
    if let (Some((_, name)), false) = (&out.successor, out.successor_constraints.is_empty()) {
        lines.push(format!(
            "\nConstraints of \"{name}\" whose reach widens to the moved paths ({}):",
            out.successor_constraints.len()
        ));
        lines.extend(
            out.successor_constraints
                .iter()
                .map(|c| format!("  - \"{}\" ({})", c.title, c.iri)),
        );
    }
    if !out.moved_edges.is_empty() {
        lines.push(format!("\nLinks moved ({}):", out.moved_edges.len()));
        let mut predicates: Vec<&str> = out
            .moved_edges
            .iter()
            .map(|e| e.predicate_local.as_str())
            .collect();
        predicates.sort_unstable();
        predicates.dedup();
        for predicate in predicates {
            let edges: Vec<_> = out
                .moved_edges
                .iter()
                .filter(|e| e.predicate_local == predicate)
                .collect();
            lines.push(format!("  {predicate} ({}):", edges.len()));
            lines.extend(edges.iter().map(|e| {
                let note = if e.already_on_successor {
                    " (successor already had it)"
                } else {
                    ""
                };
                format!("    - {}{note}", e.subject_iri)
            }));
        }
    }
    if !out.moved_paths.is_empty() {
        lines.push(format!(
            "\nPaths moved: {}",
            format_path_list(&out.moved_paths)
        ));
    }
    if !out.paths_already_on_successor.is_empty() {
        lines.push(format!(
            "\nPaths already on the successor: {}",
            format_path_list(&out.paths_already_on_successor)
        ));
    }
    if !out.not_moved_edges.is_empty() {
        lines.push(format!(
            "\nLinks NOT moved ({}):",
            out.not_moved_edges.len()
        ));
        lines.extend(out.not_moved_edges.iter().map(|e| {
            let arrow = if e.outgoing { "->" } else { "<-" };
            format!("  - {} {arrow} {}", e.predicate_local, e.other_iri)
        }));
    }
    if out.successor.is_none() {
        if !out.remaining_paths.is_empty() {
            lines.push(format!(
                "\nRemaining paths (kept as history): {}",
                format_path_list(&out.remaining_paths)
            ));
        }
        if !out.remaining_records.is_empty() {
            lines.push(format!(
                "\nRemaining linked records ({}):",
                out.remaining_records.len()
            ));
            lines.extend(out.remaining_records.iter().map(format_record_line));
        }
    }
    if out.dry_run {
        lines.push(format!(
            "\nConfirm this with the user, then re-run without `dry_run` and with this token to \
             apply exactly this impact.\nreview_token: {}",
            out.review_token
        ));
    }
    lines.join("\n")
}

/// Best-effort capture-time nudge: up to three legal, unasserted links for the new
/// record. Never fails the write — a suggestion error just yields no note.
async fn capture_suggestion_note(state: &graph::AppState, iri: &str) -> String {
    let suggestions =
        graph::suggest_links_for_record(state, iri, 3, graph::dense_floor(), None).await;
    if suggestions.is_empty() {
        return String::new();
    }
    format!(
        "\n\nUnconfirmed suggested links (confirm with `relate`, or ignore):{}",
        format_suggestions(&suggestions)
    )
}

/// Character budget for the property text of one `get_relevant_context` reply,
/// shared out evenly across the returned records.
///
/// The tool advertises `limit` up to 100 and a bare list-all as the recall-first
/// move, but rendering every record whole made exactly that call fail: a 40-50
/// item inventory reached 80-90k characters and blew the MCP response limit, so
/// the agent got an error instead of its memory.
///
/// Split evenly across the returned records; everything a record emits is
/// charged against its share, so this bounds the whole reply rather than just
/// its property text (`context_reply_ceiling` states the bound exactly).
const CONTEXT_CHAR_BUDGET: usize = 40_000;

/// Floor on each record's share of the budget, which overrides the even split at
/// large `limit`. A lead too short to judge relevance by would only force a
/// second round trip, which is what the budget exists to avoid.
const MIN_ITEM_CHARS: usize = 400;

/// Floor on one rendered value. A record stops rendering rather than emit a stub
/// below this, which is what keeps a record's property text within its share
/// instead of overshooting on a final clipped value.
const MIN_VALUE_CHARS: usize = 240;

/// Cap on a rendered `rdfs:label`. The label-shape contract (AD 4569aede) calls
/// anything past 80 chars content-shaped, and ~89% of this graph's labels already
/// are, so this bounds an unbounded field without touching well-shaped ones.
const MAX_LABEL_CHARS: usize = 200;

/// Cap on a rendered IRI. Generous — MOOSEDev's own are ~70 bytes — because a
/// clipped IRI is a worse escape hatch than a long one; this exists only so
/// imported RDF, where subject length is unbounded, cannot escape the ceiling.
const MAX_IRI_CHARS: usize = 512;

/// The one line a record can add beyond its share: the `… N further value(s)
/// not shown` notice, appended after the share is already spent.
#[cfg(test)]
const PER_ITEM_OVERHEAD_CHARS: usize = 64;

/// The reply's own preamble, outside any record's share: the
/// `Relevant recorded knowledge (N items):` heading plus the shortening summary.
/// Measured at ~166 bytes; rounded up so the bound stays true as the wording
/// changes.
#[cfg(test)]
const GLOBAL_OVERHEAD_CHARS: usize = 256;

/// Upper bound on a [`format_context`] reply for `items` records.
///
/// Everything a record emits — header, properties, and IRI — is charged against
/// `per_item`, the even split of the budget or [`MIN_ITEM_CHARS`], whichever is
/// larger. Outside that sit two things only: each record's shortening notice,
/// and the reply's own heading and summary. Both are named here rather than
/// waved at, because a bound that omits a term is not a bound — the earlier form
/// left the preamble out and was still asserted as exact.
#[cfg(test)]
fn context_reply_ceiling(items: usize) -> usize {
    CONTEXT_CHAR_BUDGET.max(items * MIN_ITEM_CHARS)
        + items * PER_ITEM_OVERHEAD_CHARS
        + GLOBAL_OVERHEAD_CHARS
}

/// Cap on values rendered per repeated predicate. A hub record accumulates
/// inbound links without bound — one `SystemComponent` here carries ~70
/// `isConcernedBy` IRIs — and a wall of bare IRIs costs far more context than it
/// informs. The count is the part worth reading; the edges belong to `sparql`.
const MAX_VALUES_PER_PREDICATE: usize = 3;

/// The suffix [`clamp_value`] appends to a clipped value. Computed rather than
/// estimated, so a caller can reserve exactly the room it needs.
fn truncation_marker(value: &str) -> String {
    format!("… [truncated; {} chars total]", value.chars().count())
}

/// Truncate to `max_bytes`, reporting whether anything was cut so the reply can
/// say so rather than silently shortening recorded knowledge.
///
/// Budgets are byte counts (the reply is measured in bytes), but a `String` may
/// only be split on a char boundary, so this walks back to the nearest one — a
/// multi-byte value is clipped slightly shorter rather than overrunning.
fn clamp_value(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_string(), false);
    }
    let mut end = max_bytes.min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    (
        format!("{}{}", &value[..end], truncation_marker(value)),
        true,
    )
}

/// Rendering priority for one property: lower goes first.
///
/// 0 — the narrative fields. A record's description and rationale are what make
/// it judgeable for relevance; everything else is metadata or a link, and a
/// recall reply that dropped the prose to fit more IRIs would have shortened
/// exactly the wrong thing. Named explicitly rather than inferred, because
/// "which field carries the meaning" is a fact about the ontology, not something
/// the byte budget can work out.
///
/// 1 — other literals. 2 — named nodes, which say little without their labels
/// and are `sparql`'s job to expand.
///
/// Both tests read the RDF object type rather than guessing it from the text:
/// the predicate must match a narrative name EXACTLY and its object must be a
/// literal, so a named-node predicate spelled like one — `descriptionLink`,
/// `hasRationaleRef` — cannot claim prose priority and crowd out the real
/// description. A value that merely starts with `http` is likewise no longer
/// mistaken for a link when the store said it was a literal.
fn property_rank(property: &graph::ContextProperty) -> u8 {
    const NARRATIVE: &[&str] = &["hasDescription", "description", "hasRationale", "rationale"];
    if property.is_literal && NARRATIVE.contains(&property.predicate.as_str()) {
        0
    } else if property.is_literal {
        1
    } else {
        2
    }
}

/// Render one `key: value` line within `room` bytes, clipping the value if it
/// does not fit. `None` means not even a floor-length lead fits, so the caller
/// should record the value as omitted.
///
/// Reserving the marker here is what makes truncation reachable at all: clipping
/// the value to the full `room` and only then adding the marker, key, and newline
/// pushed every clipped line back over budget, so the caller dropped it and the
/// value vanished entirely instead of leaving the lead this promises.
fn render_property(key: &str, value: &str, room: usize) -> Option<(String, bool)> {
    let whole = format!("  {key}: {value}\n");
    if whole.len() <= room {
        return Some((whole, false));
    }
    let framing = "  ".len() + key.len() + ": ".len() + "\n".len();
    let value_room = room.saturating_sub(framing + truncation_marker(value).len());
    if value_room < MIN_VALUE_CHARS {
        return None;
    }
    let (text, cut) = clamp_value(value, value_room);
    Some((format!("  {key}: {text}\n"), cut))
}

/// Render structured context items into a readable block for the agent.
///
/// Bounded rather than complete: this is the shallow browse rung of the
/// `get_relevant_context` → `query` → `sparql` ladder (AD ee900bdb), so it
/// shortens to fit and says what it shortened, pointing at the exact tools that
/// return the full text.
fn format_context(items: &[graph::ContextItem]) -> String {
    use std::collections::HashMap;

    // Each record's share scales with how many came back, so a focused recall
    // still renders in full while a 100-item inventory stays inside the limit.
    let per_item = (CONTEXT_CHAR_BUDGET / items.len().max(1)).max(MIN_ITEM_CHARS);
    let mut truncated = 0usize;
    let mut omitted = 0usize;
    let mut body = String::new();

    for item in items {
        // A label is `rdfs:label` and can be arbitrarily long on imported
        // records, so it is clipped like any other value — charging it to the
        // record's share without bounding it would leave the reply unbounded no
        // matter what the properties do.
        // Label, kind, and IRI are all graph-supplied and unbounded on imported
        // records, so every one is clipped — AND clipped against this record's
        // actual share, not a fixed maximum. Fixed caps alone still broke the
        // ceiling at the advertised `limit: 100`, where the share is 400 bytes
        // but the three constants together permit ~900: identity output alone
        // reached ~103KB against a 46KB ceiling. Each field gets at most a
        // quarter of the share, so identity can never crowd out the record it
        // identifies, let alone the reply.
        let identity_cap = per_item / 4;
        let (label, label_cut) = clamp_value(&item.label, MAX_LABEL_CHARS.min(identity_cap));
        let (kind, kind_cut) = clamp_value(&item.kind, MAX_LABEL_CHARS.min(identity_cap));
        let (iri, iri_cut) = clamp_value(&item.iri, MAX_IRI_CHARS.min(identity_cap));
        truncated += usize::from(label_cut) + usize::from(kind_cut) + usize::from(iri_cut);
        let header = format!("\n• {kind} — \"{label}\"\n");
        // Always emitted: the IRI is how the caller reads back whatever was left
        // out, and it is charged to the record's share so a record with little
        // room spends it on identity rather than on prose it cannot finish.
        let identity = format!("  {iri}\n");
        let mut spent = header.len() + identity.len();
        body.push_str(&header);

        // PRIORITY, not just grouping. A fair share alone cannot keep the promise
        // that links never crowd out prose: the per-value floor means ~166
        // distinct properties exhaust the budget on their own, and a
        // `hasDescription` behind them gets nothing however the remainder is
        // divided. No arithmetic fixes that — only order does.
        //
        // Splitting prose from links was still not enough: an 80KB literal ahead
        // of a 3KB description defers BOTH, and the oversized one then consumed
        // the second pass first. So the narrative fields are named explicitly and
        // sorted first, and the rest by ascending size — which shows the most
        // values for a bounded budget. The same order governs both passes, so
        // nothing that survives pass one can be starved in pass two.
        let mut ordered: Vec<&graph::ContextProperty> = item.properties.iter().collect();
        ordered.sort_by_key(|p| (property_rank(p), p.value.len()));

        let mut shown: HashMap<&str, usize> = HashMap::new();
        let mut skipped = 0usize;
        let mut deferred: Vec<&graph::ContextProperty> = Vec::new();
        let mut remaining = item.properties.len();
        for property in ordered.iter().copied() {
            let (key, value) = (&property.predicate, &property.value);
            let considered = remaining.max(1);
            remaining -= 1;
            let count = shown.entry(key.as_str()).or_default();
            *count += 1;
            // First pass is FAIR, not final: hold back a predicate's surplus so
            // it cannot crowd out the other predicates on a record whose links
            // happen to be enumerated first. Surplus is retried below rather
            // than discarded — a `coversPath` or `weighs` list is real knowledge,
            // and dropping its fourth value while 39KB of budget sits unused
            // would be a cap doing more than its job.
            if *count > MAX_VALUES_PER_PREDICATE {
                deferred.push(property);
                continue;
            }
            // The fair share GATES pass one, it does not clip it. Anything that
            // fits whole within its share of what remains is rendered now, which
            // spreads coverage across the properties; anything larger waits for
            // pass two rather than being truncated to a share that was only ever
            // provisional. Clipping here instead cut a description to 1/n of the
            // budget while the other n-1 shares went unclaimed.
            let room_now = per_item.saturating_sub(spent);
            let fair = (room_now / considered).max(MIN_VALUE_CHARS).min(room_now);
            match render_property(key, value, fair) {
                Some((line, false)) => {
                    spent += line.len();
                    body.push_str(&line);
                }
                // Too big for a fair share, or unable to fit one at all: retried
                // below against whatever the record's budget actually has left.
                _ => deferred.push(property),
            }
        }
        // Second pass: spend whatever the record's share still holds, on the
        // deferred surplus and on values a fair share could not fit whole.
        // Same priority order as pass one, so an oversized literal cannot take
        // the remaining budget ahead of the description.
        deferred.sort_by_key(|p| (property_rank(p), p.value.len()));
        for property in deferred {
            let (key, value) = (&property.predicate, &property.value);
            let room = per_item.saturating_sub(spent);
            let Some((line, cut)) = render_property(key, value, room) else {
                skipped += 1;
                continue;
            };
            truncated += usize::from(cut);
            spent += line.len();
            body.push_str(&line);
        }
        if skipped > 0 {
            omitted += skipped;
            body.push_str(&format!("  … {skipped} further value(s) not shown\n"));
        }
        body.push_str(&identity);
    }

    let plural = if items.len() == 1 { "" } else { "s" };
    let mut out = format!(
        "Relevant recorded knowledge ({} item{plural}):\n",
        items.len()
    );
    if truncated > 0 || omitted > 0 {
        out.push_str(&format!(
            "(shortened to fit: {truncated} value(s) truncated, {omitted} not shown. \
             Narrow the `topic`, lower `limit`, or read a record whole with `sparql`.)\n"
        ));
    }
    out.push_str(&body);
    out
}

/// Resolve the record timestamp. Precedence: an explicit RFC3339 `timestamp` arg -> a
/// driver-provided default file (the temporal bootstrap writes each episode's commit date there,
/// so the timeline is deterministic and not the LLM's responsibility) -> now (normal live capture).
fn resolve_when(ts: &Option<String>) -> Result<chrono::DateTime<Utc>, String> {
    let raw = ts
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| read_capture_default("MOOSEDEV_CAPTURE_TS_FILE"));
    match raw {
        None => Ok(Utc::now()),
        Some(s) => chrono::DateTime::parse_from_rfc3339(&s)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|e| format!("invalid timestamp (expected RFC3339): {e}")),
    }
}

/// Resolve the author. Precedence: an explicit `author` arg -> a driver-provided default file
/// (the temporal bootstrap's per-episode commit author) -> the MCP client name (live capture).
fn resolve_author(arg: &Option<String>, context: &RequestContext<RoleServer>) -> String {
    arg.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| read_capture_default("MOOSEDEV_CAPTURE_AUTHOR_FILE"))
        .unwrap_or_else(|| {
            context
                .peer
                .peer_info()
                .map(|ci| ci.client_info.name.clone())
                .unwrap_or_else(|| "unknown-mcp-client".to_string())
        })
}

/// Read a driver-provided capture default from the file named by `env_var`, if set and non-empty.
/// Used only by the temporal bootstrap to inject each episode's commit date/author
/// deterministically; live capture sets neither env var, so the normal now/client defaults apply.
fn read_capture_default(env_var: &str) -> Option<String> {
    std::env::var(env_var)
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Soft nudge appended to record/supersede results when a title is long. Titles should be a short
/// handle (a NAME); the claim belongs in the description — a claim-as-title bloats the 2×-weighted
/// `rdfs:label` (saturating lexical retrieval) and the verbose label dilutes NLQ grounding. The note
/// is advisory: the record is still written.
fn long_title_note(title: &str) -> String {
    let n = title.chars().count();
    if n > 100 {
        format!(
            "\n\nnote: title is {n} chars — a title should be a short handle (≤80, a NAME not the \
             claim). Move the claim to the start of the description."
        )
    } else {
        String::new()
    }
}

/// The class `record_important_decision` records when `kind` is omitted.
const DEFAULT_RECORD_KIND: &str = "ArchitecturalDecision";

/// Arguments for the `record_important_decision` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RecordDecisionArgs {
    /// Knowledge class to record — a class in the architecture ontology.
    /// Defaults to "ArchitecturalDecision".
    pub kind: Option<String>,
    /// Short human-readable title — a NAME/handle (≤~80 chars), NOT the claim. It is `rdfs:label`,
    /// weighted 2× in retrieval and used heavily for NLQ grounding, so keep it a distinctive name;
    /// put the claim and detail in `description`.
    pub title: String,
    /// Optional longer description / body. LEAD with the one-line claim, then the why + evidence.
    pub description: Option<String>,
    /// Optional lifecycle status (defaults to "accepted"; e.g. "accepted", "superseded").
    pub status: Option<String>,
    /// Optional RFC3339 timestamp to stamp the record with (defaults to now).
    /// Used by the temporal bootstrap to replay historical commit dates.
    pub timestamp: Option<String>,
    /// Optional author to attribute the record to (defaults to the MCP client name).
    pub author: Option<String>,
    /// Optional forward relations to assert from the new record, linking it into
    /// the graph at capture time (invariant #2 — typed links, not prose). Each is a
    /// `{predicate, target}`: `predicate` is an object-property local name (e.g.
    /// "isMotivatedBy", "violates", "learnedFrom", "concerns", "constrains");
    /// `target` is an existing typed node's IRI or exact label/title. Validated
    /// against the SHACL domain/range — an illegal or unresolvable relation fails
    /// the whole capture.
    pub relations: Option<Vec<RelationArg>>,
    /// Alternatives you ACTUALLY weighed and rejected for this decision (the road not
    /// taken). One string per alternative — each mints an `Alternative` node linked via
    /// `weighs`, in this same call. OMIT if you did not genuinely consider one; do NOT
    /// invent an alternative to fill this field.
    pub alternatives_considered: Option<Vec<String>>,
    /// Consequences / accepted trade-offs that RESULT from this decision. One string
    /// each — mints a `Consequence` node linked via `resultsIn`, in this same call.
    /// OMIT if none is known yet; do not pad.
    pub consequences: Option<Vec<String>>,
    /// Optional key you generate (e.g. a UUID) to make this call safe to retry
    /// when its reply may have been lost. Repeating the identical request with the
    /// same key returns the record it already created; a different request with the
    /// same key is refused with a reply starting "CONFLICT". Unique per project, at
    /// most 200 characters. It is stored in the committed graph, so never put a
    /// secret in it.
    pub idempotency_key: Option<String>,
}

/// Longest accepted `idempotency_key`, in characters.
const MAX_IDEMPOTENCY_KEY_CHARS: usize = 200;

impl RecordDecisionArgs {
    /// The identity of this request when the caller gave it a key.
    ///
    /// The hash covers what was sent, not what it resolved to. `author` and
    /// `timestamp` count only when supplied: their defaults differ between a
    /// request and its retry. Absent fields are left out of the digest, so adding
    /// an argument later does not change the hash of requests that lack it.
    fn request_identity(&self) -> Result<Option<graph::RequestIdentity>, String> {
        let Some(key) = self.idempotency_key.as_deref().map(str::trim) else {
            return Ok(None);
        };
        if key.is_empty() || key.chars().count() > MAX_IDEMPOTENCY_KEY_CHARS {
            return Err(format!(
                "`idempotency_key` must have 1 to {MAX_IDEMPOTENCY_KEY_CHARS} characters; omit it \
                 for a call that should always create a record"
            ));
        }
        fn text(value: &Option<String>) -> Option<&str> {
            value.as_deref().map(str::trim).filter(|v| !v.is_empty())
        }
        // Order carries no meaning in these lists.
        fn list(values: &Option<Vec<String>>) -> Option<Vec<&str>> {
            let mut values: Vec<&str> = values
                .iter()
                .flatten()
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .collect();
            values.sort_unstable();
            (!values.is_empty()).then_some(values)
        }
        let mut relations: Vec<(&str, &str)> = self
            .relations
            .iter()
            .flatten()
            .map(|r| (r.predicate.as_str(), r.target.as_str()))
            .collect();
        relations.sort_unstable();
        relations.dedup();
        let fields = [
            (
                "kind",
                Some(json!(self.kind.as_deref().unwrap_or(DEFAULT_RECORD_KIND))),
            ),
            ("title", Some(json!(self.title.trim()))),
            ("description", text(&self.description).map(|v| json!(v))),
            ("status", text(&self.status).map(|v| json!(v))),
            ("timestamp", text(&self.timestamp).map(|v| json!(v))),
            ("author", text(&self.author).map(|v| json!(v))),
            (
                "relations",
                (!relations.is_empty()).then(|| json!(relations)),
            ),
            (
                "alternatives_considered",
                list(&self.alternatives_considered).map(|v| json!(v)),
            ),
            ("consequences", list(&self.consequences).map(|v| json!(v))),
        ];
        let sent: std::collections::BTreeMap<&str, serde_json::Value> = fields
            .into_iter()
            .filter_map(|(name, value)| Some((name, value?)))
            .collect();
        Ok(Some(graph::RequestIdentity {
            key: key.to_string(),
            hash: crate::canonical::sha256_hex(&json!(sent).to_string()),
        }))
    }
}

/// One inline relation for a capture or supersession: an object property plus its
/// target typed node (by IRI or exact label/title).
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[schemars(inline)]
pub struct RelationArg {
    /// Object-property local name from the architecture ontology (as in `relate`).
    pub predicate: String,
    /// The relation's target: an existing typed node IRI, or its exact label/title.
    pub target: String,
}

/// Arguments for the `query` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct QueryArgs {
    /// One short, focused, single-purpose question whose answer requires
    /// synthesizing relationships in the project knowledge graph.
    pub question: String,
}

/// Arguments for the `get_relevant_context` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct GetRelevantContextArgs {
    /// Topic/focus for fast hybrid relevance recall. Omit for a broad current
    /// inventory, bounded by `limit`.
    pub topic: Option<String>,
    /// Maximum number of items to return (default 10; clamped to 1..=100).
    pub limit: Option<usize>,
    /// Include records outside the working set too (superseded, deprecated,
    /// rejected, and still-proposed ones). Defaults to false — only ratified
    /// current knowledge is returned, with each item's supersedes link shown;
    /// pending proposals live in `pending_ratifications`, not here.
    pub include_history: Option<bool>,
}

/// Arguments for the `supersede_decision` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SupersedeArgs {
    /// IRI of the existing typed knowledge record being replaced. It is marked
    /// "superseded" immediately for ordinary records, or when a proposed
    /// Constraint/AntiPattern replacement is accepted, and remains as history.
    pub superseded_iri: String,
    /// Short human-readable title for the new (replacement) decision — a NAME/handle (≤~80 chars),
    /// NOT the claim (put the claim at the start of `description`).
    pub title: String,
    /// Why the decision changed — captured as a linked Rationale node. Required.
    pub rationale: String,
    /// Optional audit category for why the replacement is being proposed.
    pub reason: Option<SupersessionReasonArg>,
    /// Optional longer description / body for the new decision.
    pub description: Option<String>,
    /// Ignored: the replacement always inherits the superseded item's class
    /// (type-preserving). Kept for backward compatibility.
    pub kind: Option<String>,
    /// Optional RFC3339 timestamp to stamp the replacement + rationale with (defaults to now).
    pub timestamp: Option<String>,
    /// Optional author to attribute the replacement to (defaults to the MCP client name).
    pub author: Option<String>,
    /// Optional semantic relations to assert from the replacement. Old
    /// relations are never inherited.
    pub relations: Option<Vec<RelationArg>>,
}

#[derive(Debug, Clone, Copy, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SupersessionReasonArg {
    LaterDecision,
    RecordWasInaccurate,
    CodeDiverged,
    ScopeNarrowed,
}

impl From<SupersessionReasonArg> for graph::SupersessionReason {
    fn from(value: SupersessionReasonArg) -> Self {
        match value {
            SupersessionReasonArg::LaterDecision => Self::LaterDecision,
            SupersessionReasonArg::RecordWasInaccurate => Self::RecordWasInaccurate,
            SupersessionReasonArg::CodeDiverged => Self::CodeDiverged,
            SupersessionReasonArg::ScopeNarrowed => Self::ScopeNarrowed,
        }
    }
}

/// Arguments for the `retract_decision` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RetractArgs {
    /// IRI of the recorded item to retract — it is marked "deprecated" (dropped
    /// from the current working set) but preserved as history (never deleted).
    pub iri: String,
    /// Why the item is being withdrawn — captured as a linked Rationale. Required.
    pub rationale: String,
    /// Optional RFC3339 timestamp to stamp the rationale with (defaults to now).
    pub timestamp: Option<String>,
    /// Optional author to attribute the retraction to (defaults to the MCP client name).
    pub author: Option<String>,
}

/// Arguments for the `retire_component` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RetireComponentArgs {
    /// SystemComponent IRI, or its exact name (rdfs:label), to retire.
    pub component: String,
    /// Why the component is retired or merged — captured as a linked
    /// Rationale. Required.
    pub rationale: String,
    /// Optional IRI or exact name of the component that absorbs this one. When
    /// given, links and paths move to it and it supersedes this component;
    /// when absent the component is only marked deprecated.
    pub into: Option<String>,
    /// Report what would change and write nothing (default false).
    pub dry_run: Option<bool>,
    /// Optional `review_token` from the dry run the user approved. The write
    /// then applies only if its impact is unchanged since that preview;
    /// otherwise nothing is written and the reply starts with "CONFLICT".
    /// Ignored on a dry run.
    pub review_token: Option<String>,
    /// Optional RFC3339 timestamp to stamp the rationale with (defaults to now).
    pub timestamp: Option<String>,
    /// Optional author to attribute the retirement to (defaults to the MCP client name).
    pub author: Option<String>,
}

/// Arguments for the `rename_component` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RenameComponentArgs {
    /// SystemComponent IRI, or its exact current name (rdfs:label).
    pub component: String,
    /// The new name. Must not belong to another current component.
    pub new_name: String,
    /// Optional exact name the component is expected to have now. If it was
    /// renamed in the meantime, nothing is written and the reply starts with
    /// "CONFLICT".
    pub expected_name: Option<String>,
}

/// Arguments for the `unrelate` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UnrelateArgs {
    /// IRI of the subject record (the relationship's source).
    pub subject_iri: String,
    /// The relationship to remove: an object-property local name from the
    /// ontology — e.g. "violates", "isMotivatedBy", "concerns". Lifecycle,
    /// judgment and `realizes` edges are refused.
    pub predicate: String,
    /// IRI of the object record (the relationship's target).
    pub object_iri: String,
}

/// Arguments for the `relate` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RelateArgs {
    /// IRI of the subject record (the relationship's source).
    pub subject_iri: String,
    /// The relationship: an object-property local name from the architecture
    /// ontology — e.g. "violates", "isMotivatedBy", "concerns", "constrains".
    /// `playsRole` and `hasCriticality` are ratification-only and rejected here.
    pub predicate: String,
    /// IRI of the object record (the relationship's target).
    pub object_iri: String,
}

/// Arguments for the `link_code` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct LinkCodeArgs {
    /// IRI of the typed KG record to link.
    pub record_iri: String,
    /// Object-property local name for the link. Defaults to "concerns"; use
    /// "constrains" when attaching a Constraint to code.
    pub predicate: Option<String>,
    /// Repo-relative path as stored in the substrate index; provide together
    /// with `line` and `col`, instead of `symbol`.
    pub file: Option<String>,
    /// 1-based source line for a position selector.
    #[schemars(range(min = 1))]
    pub line: Option<u32>,
    /// 1-based UTF-8 byte column for a position selector.
    #[schemars(range(min = 1))]
    pub col: Option<u32>,
    /// SCIP symbol, raw or version-normalized, as an alternative to a file position.
    pub symbol: Option<String>,
}

/// Arguments for the `declare_component_paths` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DeclareComponentPathsArgs {
    /// SystemComponent IRI, or its exact name (rdfs:label).
    pub component: String,
    /// Repo-relative paths the component covers. Trailing '/' = directory
    /// prefix (e.g. "src/code/"); no trailing slash = exact file path. Must
    /// contain at least one path.
    #[schemars(length(min = 1), inner(length(min = 1)))]
    pub paths: Vec<String>,
}

/// Arguments for the `remove_component_paths` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RemoveComponentPathsArgs {
    /// SystemComponent IRI, or its exact name (rdfs:label).
    pub component: String,
    /// Declared coverage values to remove, spelled exactly as declared
    /// ("src/code/" and "src/code" are different values). Must contain at
    /// least one path.
    #[schemars(length(min = 1), inner(length(min = 1)))]
    pub paths: Vec<String>,
}

/// Arguments for the `get_entity_dossier` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct GetEntityDossierArgs {
    /// Repo-relative path as stored in the substrate index; provide together
    /// with `line` and `col`, instead of `symbol` or `iri`.
    pub file: Option<String>,
    /// 1-based source line for a position selector.
    #[schemars(range(min = 1))]
    pub line: Option<u32>,
    /// 1-based UTF-8 byte column for a position selector.
    #[schemars(range(min = 1))]
    pub col: Option<u32>,
    /// SCIP symbol, raw or version-normalized, as an alternative selector.
    pub symbol: Option<String>,
    /// CodeEntity IRI as an alternative selector.
    pub iri: Option<String>,
}

/// Arguments for the `capture_decision_point` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CaptureDecisionPointArgs {
    /// Repo-relative changed files (diff-derived by the host adapter). At least
    /// one changed file or a `summary` must ground the proposal.
    pub files: Option<Vec<String>>,
    /// The host's own summary text for the decision point — used as the title
    /// seed; never an interrogated justification.
    pub summary: Option<String>,
    /// Optional existing Requirement (IRI or exact title) for `isMotivatedBy`.
    /// An unresolvable value fails the capture; it is never invented.
    pub requirement: Option<String>,
    /// Optional substrate symbols the decision concerns; each is queued as its
    /// own `concerns` link proposal.
    pub entities: Option<Vec<String>>,
    /// Host adapter identity for fire telemetry (defaults to "mcp").
    pub host: Option<String>,
    /// Optional author override (defaults to the MCP client name).
    pub author: Option<String>,
}

/// Arguments for the `evaluate_policy` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct EvaluatePolicyArgs {
    /// Host adapter reporting the event (e.g. "claude-code", "opencode");
    /// recorded in fire telemetry. Defaults to "mcp".
    pub host: Option<String>,
    /// Event kind: "entity_touched" (push), "edit_proposed" (gate), or
    /// "decision_point" (capture).
    #[schemars(extend("enum" = ["entity_touched", "edit_proposed", "decision_point"]))]
    pub event: String,
    /// Repo-relative file required by `entity_touched` and `edit_proposed`.
    pub file: Option<String>,
    /// Optional 1-based line for a precise position; provide with `col`.
    #[schemars(range(min = 1))]
    pub line: Option<u32>,
    /// Optional 1-based UTF-8 byte column for a precise position; provide with `line`.
    #[schemars(range(min = 1))]
    pub col: Option<u32>,
    /// Optional edit-text anchor (e.g. an Edit tool's old_string), located in
    /// the on-disk file to scope an `edit_proposed` gate to overlapping definitions.
    pub anchor: Option<String>,
    /// Optional byte bound for an `entity_touched` push: entity sections past it
    /// keep only their direct records, claims and accepted Constraint titles.
    #[schemars(range(min = 1))]
    pub max_bytes: Option<usize>,
    /// Changed files for a `decision_point` event.
    pub files: Option<Vec<String>>,
    /// Host-provided summary text for a `decision_point` event.
    pub summary: Option<String>,
}

/// Arguments for the `get_provenance` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct GetProvenanceArgs {
    /// Non-empty IRI of the recorded item to fetch edit provenance for.
    pub iri: String,
}

/// Arguments for the `align_concepts` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AlignConceptsArgs {
    /// Non-empty label of the new concept to align (e.g. "Design Decision").
    pub label: String,
    /// Optional definition / description to sharpen the match.
    pub definition: Option<String>,
    /// Optional additional surface forms (synonyms) for the concept.
    pub surface_labels: Option<Vec<String>>,
}

/// Arguments for the `suggest_mappings` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SuggestMappingsArgs {
    /// Non-empty label of the concept to find candidate class mappings for.
    pub label: String,
    /// Optional definition / description to sharpen the candidates.
    pub definition: Option<String>,
}

/// Arguments for the `sparql` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SparqlArgs {
    /// Non-empty read-only SPARQL query to run against the local project store.
    pub query: String,
}

/// Arguments for the `suggest_links` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SuggestLinksArgs {
    /// IRI of a single record to suggest links for. Omit to SCAN the project graph
    /// for under-linked records (those the shapes say SHOULD carry a link).
    pub iri: Option<String>,
    /// Maximum suggestions per record (default 5; clamped to 1..=25).
    pub top_n: Option<usize>,
    /// In scan mode, the maximum number of under-linked records to inspect
    /// (default 20; clamped to 1..=200).
    pub max_records: Option<usize>,
}

/// Arguments for the `export_graph` tool.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ExportGraphArgs {
    /// Output format: nq, nt, or ttl. Defaults to nq.
    pub format: Option<String>,
    /// Named graph scope: project, provenance, or all. Defaults to project.
    pub graph: Option<String>,
    /// Optional output path. Prefer an absolute path. If present, writes or
    /// overwrites that file; if omitted, returns the RDF text inline.
    pub path: Option<String>,
}

/// The MOOSEDev MCP server: the generated tool router plus shared engine state.
#[derive(Clone)]
pub struct MooseDevServer {
    /// Served by the `ServerHandler` impl (`#[tool_handler(router = …)]`), so
    /// per-instance changes such as the sparql description reach clients.
    tool_router: ToolRouter<MooseDevServer>,
    state: Arc<AppState>,
}

#[tool_router]
impl MooseDevServer {
    pub fn new(state: Arc<AppState>) -> Self {
        let mut tool_router = Self::tool_router();
        // The term namespaces are read from the loaded ontologies, never written
        // into the static description (Constraint 19bb4d8a, Lesson ea5e5f24).
        if let (Some(guidance), Some(route)) = (
            sparql::namespace_guidance(&state.store),
            tool_router.map.get_mut("sparql"),
        ) {
            let base = route.attr.description.clone().unwrap_or_default();
            route.attr.description = Some(format!("{base} {guidance}").into());
        }
        Self { tool_router, state }
    }

    /// Health check — confirms the MCP transport is live. Returns "pong".
    #[tool(
        description = "Health check; returns 'pong'.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn ping(&self) -> Result<CallToolResult, McpError> {
        Ok(tool_ok("pong"))
    }

    /// Report the pending ratification queue depth (read-only).
    #[tool(
        description = "Count the pending proposals awaiting human ratification (record→code-entity links and proposed records). Read-only; returns the count plus a short preview. Judgment proposals (role/criticality classifications) never count here — they wait quietly in the workbench inbox and are tallied separately. Ratify or reject in the workbench Ratifications page.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn pending_ratifications(&self) -> Result<CallToolResult, McpError> {
        let proposals = match graph::list_proposals(&self.state, Some("proposed")) {
            Ok(proposals) => proposals,
            Err(e) => {
                return Ok(tool_error(format!(
                    "failed to read the ratification queue: {e}"
                )))
            }
        };
        // Never-nudge: judgments wait quietly; only links + records demand.
        let (judgments, nudging): (Vec<_>, Vec<_>) = proposals
            .into_iter()
            .partition(|p| p.kind == graph::ProposalKind::Judgment);
        let judgment_note = if judgments.is_empty() {
            String::new()
        } else {
            format!(
                "\n({} judgment proposal(s) waiting quietly — browse them in the workbench inbox.)",
                judgments.len()
            )
        };
        if nudging.is_empty() {
            return Ok(tool_ok(format!(
                "0 pending ratifications — the inbox is empty.{judgment_note}"
            )));
        }
        let mut out = format!("{} pending ratification(s):\n", nudging.len());
        for proposal in nudging.iter().take(10) {
            match proposal.kind {
                graph::ProposalKind::Link => out.push_str(&format!(
                    "  - [link] {} → {} ({})\n",
                    proposal.subject_iri, proposal.target_symbol, proposal.target_path
                )),
                graph::ProposalKind::Record => out.push_str(&format!(
                    "  - [record] {} \"{}\"\n",
                    proposal.record_class.as_deref().unwrap_or("Record"),
                    proposal.label
                )),
                graph::ProposalKind::Judgment => unreachable!("partitioned out above"),
            }
        }
        if nudging.len() > 10 {
            out.push_str(&format!("  … and {} more\n", nudging.len() - 10));
        }
        out.push_str("Ratify or reject them in the workbench Ratifications page.");
        out.push_str(&judgment_note);
        Ok(tool_ok(out))
    }

    /// Evaluate one host event against the active-agency policy engine.
    #[tool(
        description = "Host-adapter integration tool: evaluate one host event against the graph-driven policy engine and return the typed verdict to enact. Do not use it for ordinary knowledge queries. Use `file` for `entity_touched` and `edit_proposed`; use `files` and optional `summary` for `decision_point`. Gate verdicts cite governing accepted Constraints. It does not modify the project graph, but enacted decisions may append fire telemetry to `.moosedev/fires.jsonl`; returns JSON allow/inject/gate/capture_trigger output.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn evaluate_policy(
        &self,
        Parameters(args): Parameters<EvaluatePolicyArgs>,
    ) -> Result<CallToolResult, McpError> {
        let host = args.host.unwrap_or_else(|| "mcp".to_string());
        let event = match args.event.as_str() {
            "entity_touched" => {
                let Some(file) = args.file else {
                    return Ok(tool_error("entity_touched requires `file`"));
                };
                crate::policy::PolicyEvent::EntityTouched {
                    file,
                    line: args.line,
                    col: args.col,
                    max_bytes: args.max_bytes,
                }
            }
            "edit_proposed" => {
                let Some(file) = args.file else {
                    return Ok(tool_error("edit_proposed requires `file`"));
                };
                crate::policy::PolicyEvent::EditProposed {
                    file,
                    line: args.line,
                    col: args.col,
                    anchor: args.anchor,
                }
            }
            "decision_point" => crate::policy::PolicyEvent::DecisionPoint {
                files: args.files.unwrap_or_default(),
                summary: args.summary,
            },
            other => {
                return Ok(tool_error(format!(
                    "unknown event kind {other:?}; use entity_touched, edit_proposed, or decision_point"
                )))
            }
        };
        // The project root, not the cwd: policy anchors are located in repo files,
        // so a daemon started from a subdirectory would resolve them against the
        // wrong paths and return verdicts about code it never actually read.
        let repo_root = crate::project::project_root();
        match crate::policy::evaluate_and_fire(&self.state, &repo_root, &event, &host) {
            Ok(decision) => match serde_json::to_string_pretty(&decision) {
                Ok(json) => Ok(tool_ok(json)),
                Err(e) => Ok(tool_error(format!("failed to serialize decision: {e}"))),
            },
            Err(e) => Ok(tool_error(format!("policy evaluation failed: {e}"))),
        }
    }

    /// Grounded capture at a decision point — proposed record + queued links.
    #[tool(
        description = "At a deliberate decision checkpoint, create a PROPOSED ArchitecturalDecision from the caller's summary and changed files, and queue entity links for human ratification. Use only when the session produced a real decision worth review; use `record_important_decision` for knowledge that should be accepted immediately, and `evaluate_policy` for automatic host-event handling. `requirement`, when supplied, must resolve to an existing Requirement. Writes a proposed record, ratification proposals, and capture telemetry; nothing takes effect until a human ratifies it. Returns the record IRI, queued-link count, and unanchored inputs.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn capture_decision_point(
        &self,
        Parameters(args): Parameters<CaptureDecisionPointArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let author = resolve_author(&args.author, &context);
        let host = args.host.unwrap_or_else(|| "mcp".to_string());
        let files = args.files.unwrap_or_default();
        let entities = args.entities.unwrap_or_default();
        let captured = match graph::capture_decision_point(
            &self.state,
            &files,
            args.summary.as_deref(),
            args.requirement.as_deref(),
            &entities,
            &author,
            Utc::now(),
        ) {
            Ok(captured) => captured,
            Err(e) => return Ok(tool_error(format!("grounded capture failed: {e}"))),
        };

        if let Err(e) = self.state.index_record(&captured.record_iri).await {
            tracing::warn!("dense index update failed for {}: {e}", captured.record_iri);
        }
        crate::policy::fires::append_fire_best_effort(
            &self.state.data_dir,
            &crate::policy::fires::FireEvent {
                ts: Utc::now().to_rfc3339(),
                verb: "capture",
                host,
                entity: None,
                decision: "proposed".to_string(),
                records_cited: vec![captured.record_iri.clone()],
                summary: None,
                files: Vec::new(),
            },
        );

        let mut out = format!(
            "Proposed ArchitecturalDecision \"{}\" → {}\n",
            captured.title, captured.record_iri
        );
        if !captured.proposed_links.is_empty() {
            out.push_str(&format!(
                "Queued {} link proposal(s) for ratification.\n",
                captured.proposed_links.len()
            ));
        }
        if !captured.unanchored.is_empty() {
            out.push_str(&format!(
                "Not anchored in the substrate (no link queued): {}.\n",
                captured.unanchored.join(", ")
            ));
        }
        out.push_str("Ratify or reject in the workbench Ratifications page.");
        Ok(tool_ok(out))
    }

    /// Record a typed knowledge item into the durable project knowledge graph.
    #[tool(
        description = "Create a durable typed knowledge record directly in the project graph; the record is accepted by default unless `status` is supplied. Use this after broad recall or an exact SPARQL check confirms the knowledge is new, and call `align_concepts` first when introducing a term. LINK the record as you capture it: inline `relations` attach it to existing typed nodes atomically — `isMotivatedBy` the Requirement or Constraint that drove the decision, `concerns` the SystemComponent it touches. For an ArchitecturalDecision, capture its cluster in the SAME call: `alternatives_considered` (options you weighed and rejected) and `consequences` (trade-offs that result) are each minted as a typed node and linked — record what you actually weighed; omit when there is none (do not invent). This writes the graph and returns the new record IRI and applied links; run `validate_against_architecture` afterward. If a call may have been interrupted, repeat it unchanged with the `idempotency_key` it was first sent with to get the original record back instead of a duplicate. Use `capture_decision_point` instead when the record must remain proposed for human ratification.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn record_important_decision(
        &self,
        Parameters(args): Parameters<RecordDecisionArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let request = match args.request_identity() {
            Ok(request) => request,
            Err(message) => return Ok(tool_error(message)),
        };
        let kind = args.kind.unwrap_or_else(|| DEFAULT_RECORD_KIND.to_string());
        let title = args.title.trim().to_string();
        if title.is_empty() {
            return Ok(tool_error("`title` must not be empty"));
        }
        let title_note = long_title_note(&title);
        let class_iri = match self.state.resolve_class(&kind) {
            Ok(iri) => iri,
            Err(e) => return Ok(tool_error(e.to_string())),
        };

        // Map the decision's fields to (predicate, value) assertions, using the
        // capture predicates resolved from the ontology at bootstrap. Adding a new
        // knowledge class means a new mapping here — not a change to the generic
        // `graph::record_instance` writer. The title is written both as
        // `rdfs:label` (the canonical instance label MOOSE indexes). The graph
        // writer also mirrors it into the class-specific typed property declared
        // by the ontology's `labelProperty` annotation, falling back to `hasTitle`.
        let cap = &self.state.capture;
        let mut properties = vec![
            (moose::RDFS_LABEL.to_string(), title.clone()),
            (cap.title.clone(), title),
        ];
        if let Some(desc) = args.description.filter(|s| !s.trim().is_empty()) {
            properties.push((cap.description.clone(), desc));
        }
        if let Some(status) = args.status.filter(|s| !s.trim().is_empty()) {
            properties.push((cap.status.clone(), status));
        }

        let agent = resolve_author(&args.author, &context);
        let now = match resolve_when(&args.timestamp) {
            Ok(t) => t,
            Err(msg) => return Ok(tool_error(msg)),
        };
        let input = RecordInput {
            class_iri,
            class_local: kind.clone(),
            properties,
        };
        let relations: Vec<(String, String)> = args
            .relations
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.predicate, r.target))
            .collect();
        // Inline decision cluster: mint Alternatives/Consequences and link them in the
        // SAME call (weighs/resultsIn), so a decision's cluster is captured without a
        // mint-then-relate dance. isMotivatedBy stays link-to-existing (via `relations`)
        // — Requirements are reusable hubs, not minted per decision.
        let alternatives = args.alternatives_considered.unwrap_or_default();
        let consequences = args.consequences.unwrap_or_default();
        let cluster = [
            graph::ClusterSlot {
                predicate_local: "weighs",
                range_class_local: "Alternative",
                labels: &alternatives,
            },
            graph::ClusterSlot {
                predicate_local: "resultsIn",
                range_class_local: "Consequence",
                labels: &consequences,
            },
        ];
        let recorded = match &request {
            None => graph::record_decision_with_cluster(
                &self.state,
                &input,
                &relations,
                &cluster,
                &agent,
                now,
            )
            .map(|(outcome, minted)| graph::RecordedOnce::Created(outcome, minted)),
            Some(request) => graph::record_decision_once(
                &self.state,
                &input,
                &relations,
                &cluster,
                &agent,
                now,
                request,
            ),
        };
        match recorded {
            Ok(graph::RecordedOnce::Existing(existing)) => {
                // The first request may have died between its commit and this
                // step. Dense indexing needs no such repair: startup indexes
                // whatever is missing.
                if let Err(e) = graph::ensure_capture_provenance(&self.state, &existing.iri) {
                    tracing::warn!("provenance repair failed for {}: {e}", existing.iri);
                }
                Ok(tool_ok(format_existing_record(&kind, &existing)))
            }
            Ok(graph::RecordedOnce::Created(outcome, minted)) => {
                let iri = outcome.iri;
                // Best-effort edit provenance: who (the MCP client) asserted this,
                // and when. Post-write — a provenance failure must not fail the
                // record (mirrors MOOSE's `ProvenanceWriter` contract). v1 wires
                // this per write-tool; once a second write tool (or supersede/
                // retract) exists, fold it into `graph::record_instance` so every
                // write is provenanced by construction (the agent identity, from
                // the MCP `context`, would be threaded down then).
                // A keyed request may be racing its own repeat, which repairs
                // missing provenance.
                let provenanced = match &request {
                    Some(_) => graph::ensure_capture_provenance(&self.state, &iri),
                    None => provenance::record_provenance_at(&self.state.store, &iri, &agent, now),
                };
                if let Err(e) = provenanced {
                    tracing::warn!("provenance write failed for {iri}: {e}");
                }
                // Best-effort dense indexing so the new record is reachable by the
                // hybrid (paraphrase-tolerant) seed of get_relevant_context. Like
                // provenance, a failure must never fail the write — the symbolic
                // record is primary (invariant #1).
                if let Err(e) = self.state.index_record(&iri).await {
                    tracing::warn!("dense index failed for {iri}: {e}");
                }
                // A new record (+ any edges) invalidates the materialized inverse edges.
                self.state.note_project_write();
                let mut links: Vec<String> = outcome
                    .applied_edges
                    .iter()
                    .map(|e| format!("{} → {}", e.predicate_local, e.object_iri))
                    .collect();
                links.extend(
                    minted
                        .iter()
                        .map(|m| format!("{} → {}", m.predicate_local, m.iri)),
                );
                let edge_note = if links.is_empty() {
                    String::new()
                } else {
                    format!("\nLinked: {}", links.join(", "))
                };
                let suggestion_note = capture_suggestion_note(&self.state, &iri).await;
                Ok(tool_ok(format!(
                    "Recorded {kind} → {iri}{title_note}{edge_note}{suggestion_note}"
                )))
            }
            Err(e) => Ok(write_error("record", &e)),
        }
    }

    /// Record a new decision that supersedes an existing one, preserving history.
    #[tool(
        description = "Replace an existing typed knowledge record when prior knowledge has changed. Constraint and AntiPattern replacements default to proposed: the old record remains authoritative until the proposal is accepted in Ratifications. Other classes remain immediate. Pass `relations` to reassert selected links; old relations are NEVER inherited automatically. If code diverges from a ratified record and no recorded decision authorizes the divergence, treat the record as correct and the code as defective. The optional reason is audit context, never a gate. The reply reports status, a bounded claim diff, explicitly selected links, and prior semantic links not carried as call-ready `{predicate,target}` pairs. Use retract_decision when there is no successor.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn supersede_decision(
        &self,
        Parameters(args): Parameters<SupersedeArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let title = args.title.trim().to_string();
        let rationale = args.rationale.trim().to_string();
        let superseded_iri = args.superseded_iri.trim().to_string();
        if title.is_empty() {
            return Ok(tool_error("`title` must not be empty"));
        }
        if rationale.is_empty() {
            return Ok(tool_error(
                "`rationale` must not be empty — capture WHY the decision changed",
            ));
        }
        let title_note = long_title_note(&title);
        if superseded_iri.is_empty() {
            return Ok(tool_error("`superseded_iri` must not be empty"));
        }

        let cap = &self.state.capture;
        let mut properties = vec![
            (moose::RDFS_LABEL.to_string(), title.clone()),
            (cap.title.clone(), title),
        ];
        if let Some(desc) = args.description.filter(|s| !s.trim().is_empty()) {
            properties.push((cap.description.clone(), desc));
        }

        let agent = resolve_author(&args.author, &context);
        let now = match resolve_when(&args.timestamp) {
            Ok(t) => t,
            Err(msg) => return Ok(tool_error(msg)),
        };
        let input = SupersedeInput {
            superseded_iri,
            // Class is inferred from the superseded record (type-preserving) inside
            // graph::supersede_decision; these placeholders are ignored, as is the
            // `kind` arg — the replacement always matches the superseded item's class.
            new: RecordInput {
                class_iri: String::new(),
                class_local: String::new(),
                properties,
            },
            rationale,
        };
        let relations: Vec<(String, String)> = args
            .relations
            .unwrap_or_default()
            .into_iter()
            .map(|relation| (relation.predicate, relation.target))
            .collect();
        match graph::supersede_decision_with_options(
            &self.state,
            &input,
            &relations,
            args.reason.map(Into::into),
            &agent,
            now,
        ) {
            Ok(out) => {
                // Publish graph staleness/export/memo invalidation before any
                // awaited best-effort indexing work opens a concurrent-read gap.
                self.state.note_project_write();
                let lifecycle = &out.lifecycle;
                // Provenance both minted records (best-effort, never fails the write).
                for iri in [&lifecycle.new_iri, &lifecycle.rationale_iri] {
                    if let Err(e) =
                        provenance::record_provenance_at(&self.state.store, iri, &agent, now)
                    {
                        tracing::warn!("provenance write failed for {iri}: {e}");
                    }
                    // Re-embed the replacement + its rationale so the new current
                    // record is dense-seedable. The superseded record's text is
                    // unchanged (only its status flips), so its vector stays valid;
                    // the post-fetch is_historical filter hides it by default.
                    if let Err(e) = self.state.index_record(iri).await {
                        tracing::warn!("dense index failed for {iri}: {e}");
                    }
                }
                let linked = if out.applied_edges.is_empty() {
                    "none".to_string()
                } else {
                    out.applied_edges
                        .iter()
                        .map(|edge| format!("{} → {}", edge.predicate_local, edge.object_iri))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let not_carried = if out.not_carried_edges.is_empty() {
                    "none".to_string()
                } else {
                    let pairs: Vec<serde_json::Value> = out
                        .not_carried_edges
                        .iter()
                        .map(|edge| {
                            serde_json::json!({
                                "predicate": edge.predicate_local,
                                "target": edge.object_iri,
                            })
                        })
                        .collect();
                    serde_json::to_string(&pairs).expect("relation repair pairs serialize")
                };
                let action = if lifecycle.status.eq_ignore_ascii_case("proposed") {
                    "Proposed supersession"
                } else {
                    "Superseded"
                };
                Ok(tool_ok(format!(
                    "{action} {} → {} (rationale {}; status {}){title_note}\nReason: {}\nDiff:\n{}\nLinked: {linked}\nNot carried: {not_carried}",
                    lifecycle.superseded_iri,
                    lifecycle.new_iri,
                    lifecycle.rationale_iri,
                    lifecycle.status,
                    lifecycle.reason.as_deref().unwrap_or("unspecified"),
                    lifecycle.diff.text,
                )))
            }
            Err(e) => Ok(tool_error(format!("failed to supersede: {e}"))),
        }
    }

    /// Retract a recorded knowledge item in place (mark deprecated + capture why).
    #[tool(
        description = "Retract a recorded knowledge item that should no longer apply (e.g. a duplicate, or a decision abandoned WITHOUT a replacement). Marks it 'deprecated' so it drops out of the current working set, captures WHY as a linked Rationale, and preserves the record as history (never deleted). Use supersede_decision instead when a replacement record exists. Pass the item's IRI as `iri` and the reason as `rationale`.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn retract_decision(
        &self,
        Parameters(args): Parameters<RetractArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let iri = args.iri.trim().to_string();
        let rationale = args.rationale.trim().to_string();
        if iri.is_empty() {
            return Ok(tool_error("`iri` must not be empty"));
        }
        if rationale.is_empty() {
            return Ok(tool_error(
                "`rationale` must not be empty — capture WHY the item is being retracted",
            ));
        }

        let agent = resolve_author(&args.author, &context);
        let now = match resolve_when(&args.timestamp) {
            Ok(t) => t,
            Err(msg) => return Ok(tool_error(msg)),
        };
        match graph::retract_decision(&self.state, &iri, &rationale, &agent, now) {
            Ok(out) => {
                // Provenance the minted rationale node (best-effort; never fails the write).
                if let Err(e) = provenance::record_provenance_at(
                    &self.state.store,
                    &out.rationale_iri,
                    &agent,
                    now,
                ) {
                    tracing::warn!("provenance write failed for {}: {e}", out.rationale_iri);
                }
                // Embed the minted rationale. The retracted record's text is
                // unchanged (only its status flips to deprecated), so its vector
                // stays valid and remains visible to include_history callers.
                if let Err(e) = self.state.index_record(&out.rationale_iri).await {
                    tracing::warn!("dense index failed for {}: {e}", out.rationale_iri);
                }
                self.state.note_project_write();
                Ok(tool_ok(format!(
                    "Retracted {} (deprecated; rationale {})",
                    out.retracted_iri, out.rationale_iri
                )))
            }
            Err(e) => Ok(tool_error(format!("failed to retract: {e}"))),
        }
    }

    /// Link two recorded knowledge items with a typed relationship edge.
    #[tool(
        description = "Assert an idempotent, ontology-declared object-property edge between two existing typed graph nodes, building the project knowledge GRAPH (not just a list) — e.g. an AntiPattern `violates` a Constraint, an ArchitecturalDecision `isMotivatedBy` a Requirement, any record `concerns` a SystemComponent. Use this to connect related decisions, constraints, lessons, and patterns so memory can be TRAVERSED, not only searched. Use it when evidence supports the relationship; use `suggest_links` when candidate relationships are unknown, and `link_code` when attaching a record to source code. The predicate and SHACL domain/range are validated, and judgment predicates remain ratification-only. Writes the edge and returns the resolved subject–predicate–object relationship.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn relate(
        &self,
        Parameters(args): Parameters<RelateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let subject_iri = args.subject_iri.trim().to_string();
        let predicate = args.predicate.trim().to_string();
        let object_iri = args.object_iri.trim().to_string();
        if subject_iri.is_empty() || object_iri.is_empty() {
            return Ok(tool_error(
                "`subject_iri` and `object_iri` must not be empty",
            ));
        }
        if predicate.is_empty() {
            return Ok(tool_error(
                "`predicate` must not be empty (an object-property local name, e.g. \"violates\")",
            ));
        }
        // Judgment predicates are ratification-only (see `is_judgment_predicate`).
        if graph::is_judgment_predicate(&predicate) {
            return Ok(tool_error(format!(
                "{predicate:?} is ratification-only: judgments are proposed by `moosedev classify` \
                 (or recategorized in the workbench) and materialize on human acceptance — never \
                 asserted directly"
            )));
        }
        match graph::relate(&self.state, &subject_iri, &predicate, &object_iri) {
            Ok(out) => {
                // A new edge changes what inverse-materialization yields.
                self.state.note_project_write();
                Ok(tool_ok(format!(
                    "Related {} -{}-> {}",
                    out.subject_iri, predicate, out.object_iri
                )))
            }
            Err(e) => Ok(tool_error(format!("failed to relate: {e}"))),
        }
    }

    /// Remove one asserted edge between two graph nodes.
    #[tool(
        description = "Remove one asserted, ontology-declared object-property edge between two graph nodes, together with its stored inverse — the inverse of `relate`. Use it to correct a mistaken or outdated link. Idempotent: removing an edge that is not there is reported, not an error. Lifecycle edges (`supersedes`, `hasRationale`, and their inverses), judgment edges (`playsRole`, `hasCriticality`) and `realizes` are refused: use `supersede_decision` / `retract_decision` to retire a record, ratification for judgments, and `moosedev mint` / `link_code` for code links. Returns what was removed.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn unrelate(
        &self,
        Parameters(args): Parameters<UnrelateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let subject_iri = args.subject_iri.trim().to_string();
        let predicate = args.predicate.trim().to_string();
        let object_iri = args.object_iri.trim().to_string();
        if subject_iri.is_empty() || object_iri.is_empty() {
            return Ok(tool_error(
                "`subject_iri` and `object_iri` must not be empty",
            ));
        }
        if predicate.is_empty() {
            return Ok(tool_error(
                "`predicate` must not be empty (an object-property local name, e.g. \"violates\")",
            ));
        }
        match graph::unrelate(&self.state, &subject_iri, &predicate, &object_iri) {
            Ok(out) => {
                if !(out.removed || out.inverse_removed) {
                    return Ok(tool_ok(format!(
                        "No such edge: {} -{}-> {}",
                        out.subject_iri, predicate, out.object_iri
                    )));
                }
                // Removing an edge changes what inverse-materialization yields.
                self.state.note_project_write();
                Ok(tool_ok(format!(
                    "Unrelated {} -{}-> {}\nedge removed: {}\ninverse removed: {}",
                    out.subject_iri, predicate, out.object_iri, out.removed, out.inverse_removed
                )))
            }
            Err(e) => Ok(tool_error(format!("failed to unrelate: {e}"))),
        }
    }

    /// Link a typed knowledge record to a CodeEntity resolved from the substrate.
    #[tool(
        description = "Attach a typed knowledge record to the CodeEntity resolved by exactly one selector: `file` + 1-based `line` + 1-based UTF-8 byte `col`, or SCIP `symbol`. Use `constrains` for a Constraint and `concerns` for other entity-specific records unless another ontology predicate is intended. The call is idempotent, may lazily mint the CodeEntity, and auto-orients intent predicates such as `realizes`, `satisfies`, and `embodies`. Writes the graph and returns the entity, edge, and substrate-staleness status.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn link_code(
        &self,
        Parameters(args): Parameters<LinkCodeArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let record_iri = args.record_iri.trim().to_string();
        if record_iri.is_empty() {
            return Ok(tool_error("`record_iri` must not be empty"));
        }
        let predicate = args
            .predicate
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("concerns")
            .to_string();

        let file = args.file.map(|s| s.trim().to_string());
        let symbol = args.symbol.map(|s| s.trim().to_string());
        let position_supplied = file.is_some() || args.line.is_some() || args.col.is_some();
        let symbol_supplied = symbol.as_deref().is_some_and(|s| !s.is_empty());
        if symbol.as_deref().is_some_and(str::is_empty) {
            return Ok(tool_error("`symbol` must not be empty when provided"));
        }
        if position_supplied {
            let mut missing = Vec::new();
            if file.as_deref().is_none_or(str::is_empty) {
                missing.push("file");
            }
            if args.line.is_none() {
                missing.push("line");
            }
            if args.col.is_none() {
                missing.push("col");
            }
            if !missing.is_empty() {
                return Ok(tool_error(format!(
                    "position selector requires `file`, `line`, and `col`; missing {}",
                    missing.join(", ")
                )));
            }
        }
        if position_supplied && symbol_supplied {
            return Ok(tool_error(
                "pass exactly one selector: `file` + `line` + `col`, or `symbol`",
            ));
        }
        if !position_supplied && !symbol_supplied {
            return Ok(tool_error(
                "pass exactly one selector: `file` + `line` + `col`, or `symbol`",
            ));
        }

        let selector = if position_supplied {
            graph::CodeSelector::Position {
                file: file.expect("validated file"),
                line: args.line.expect("validated line"),
                col: args.col.expect("validated col"),
            }
        } else {
            graph::CodeSelector::Symbol(symbol.expect("validated symbol"))
        };
        let agent = resolve_author(&None, &context);

        match graph::link_code(&self.state, &record_iri, &predicate, &selector, &agent) {
            Ok(out) => {
                self.state.note_project_write();
                let stale_note = if out.substrate_stale {
                    "\nwarning: substrate is stale; positions may have drifted, re-run `moosedev index`."
                } else {
                    ""
                };
                Ok(tool_ok(format!(
                    "Linked CodeEntity \"{}\" ({}) [created: {}]\nedge: {} -{}-> {}{}",
                    out.entity_name,
                    out.entity_iri,
                    out.created,
                    out.subject_iri,
                    out.predicate_local,
                    out.object_iri,
                    stale_note
                )))
            }
            Err(e) => Ok(tool_error(e.to_string())),
        }
    }

    /// Declare repo path coverage for a SystemComponent.
    #[tool(
        description = "Bootstrap/admin tool: add repo-relative path coverage to an existing SystemComponent so code entities can derive their owning component through `realizes`. A trailing `/` means directory prefix; otherwise the path is an exact file. This is an idempotent, add-only graph write; when coverage overlaps, the longest matching path wins. Returns paths added and paths already covered.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn declare_component_paths(
        &self,
        Parameters(args): Parameters<DeclareComponentPathsArgs>,
    ) -> Result<CallToolResult, McpError> {
        let component = args.component.trim().to_string();
        if component.is_empty() {
            return Ok(tool_error("`component` must not be empty"));
        }
        if args.paths.is_empty() {
            return Ok(tool_error("`paths` must not be empty"));
        }

        match graph::declare_component_paths(&self.state, &component, &args.paths) {
            Ok(out) => {
                self.state.note_project_write();
                Ok(tool_ok(format!(
                    "Declared coverage for \"{}\" ({})\nadded: {}\nalready covered: {}",
                    out.component_name,
                    out.component_iri,
                    format_path_list(&out.added),
                    format_path_list(&out.already_covered)
                )))
            }
            Err(e) => Ok(tool_error(e.to_string())),
        }
    }

    /// Remove repo path coverage from a SystemComponent.
    #[tool(
        description = "Bootstrap/admin tool: remove repo-relative path coverage from an existing SystemComponent — the inverse of `declare_component_paths`. Use it when a component's files moved (declare the new path, then remove the old one) or a declared path was wrong. Pass each value exactly as declared. Idempotent: a value that is not declared is reported, not an error. Code entities under a removed path stop deriving this component unless another declared path still covers them. Returns paths removed and paths that were not declared.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn remove_component_paths(
        &self,
        Parameters(args): Parameters<RemoveComponentPathsArgs>,
    ) -> Result<CallToolResult, McpError> {
        let component = args.component.trim().to_string();
        if component.is_empty() {
            return Ok(tool_error("`component` must not be empty"));
        }
        if args.paths.is_empty() {
            return Ok(tool_error("`paths` must not be empty"));
        }

        match graph::remove_component_paths(&self.state, &component, &args.paths) {
            Ok(out) => {
                if !out.removed.is_empty() {
                    self.state.note_project_write();
                }
                Ok(tool_ok(format!(
                    "Removed coverage from \"{}\" ({})\nremoved: {}\nnot declared: {}",
                    out.component_name,
                    out.component_iri,
                    format_path_list(&out.removed),
                    format_path_list(&out.not_declared)
                )))
            }
            Err(e) => Ok(tool_error(e.to_string())),
        }
    }

    /// Retire a SystemComponent, optionally merging it into another.
    #[tool(
        description = "Retire a SystemComponent so it leaves the current working set (listings, dossiers, validation, and `relations` targets). Without `into` it is marked `deprecated`. With `into` (IRI or exact name of the absorbing component) it is merged: its `concerns`/`constrains`/`realizes` links and covered paths move to the other component, which then supersedes it. A merge widens every moved Constraint to all of the absorbing component's files and that component's own Constraints to the moved paths, and a plain retire stops the component's Constraints being delivered, so call with `dry_run: true` first, show the user the affected Constraints, get one confirmation, and pass the dry run's `review_token` in the real call; a reply starting with CONFLICT means the impact changed and nothing was written, so preview and confirm again. When several components are being retired in one refactor, preview them all and ask once; one merge changes the impact of the next into the same component, so preview that next one again before applying it, and go back to the user only if it shows something they have not approved. `rationale` (why) is required and captured as a linked Rationale. Not reversible through a tool. Returns a plain-text report of what changed.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn retire_component(
        &self,
        Parameters(args): Parameters<RetireComponentArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let component = args.component.trim().to_string();
        let rationale = args.rationale.trim().to_string();
        if component.is_empty() {
            return Ok(tool_error("`component` must not be empty"));
        }
        if rationale.is_empty() {
            return Ok(tool_error(
                "`rationale` must not be empty — capture WHY the component is retired",
            ));
        }
        let into = args.into.as_deref().map(str::trim);
        if into.is_some_and(str::is_empty) {
            // A blank `into` is a malformed merge, not a request to retire
            // without a successor; guessing the latter would deprecate it.
            return Ok(tool_error(
                "`into` must name the component that absorbs this one; omit `into` to retire \
                 the component without a successor",
            ));
        }
        let review_token = args.review_token.as_deref().map(str::trim);
        if review_token.is_some_and(str::is_empty) {
            // Never let a client that meant to guard the write go unguarded.
            return Ok(tool_error(
                "`review_token` must be the token of the approved dry run; omit it to write \
                 without the check",
            ));
        }
        let mode = if args.dry_run.unwrap_or(false) {
            graph::RetireMode::DryRun
        } else {
            graph::RetireMode::Apply { review_token }
        };
        let agent = resolve_author(&args.author, &context);
        let now = match resolve_when(&args.timestamp) {
            Ok(t) => t,
            Err(msg) => return Ok(tool_error(msg)),
        };
        match graph::retire_component(&self.state, &component, &rationale, into, mode, &agent, now)
        {
            Ok(out) => {
                if !out.dry_run {
                    if let Some(rationale_iri) = &out.rationale_iri {
                        // Best-effort; never fails the write.
                        if let Err(e) = provenance::record_provenance_at(
                            &self.state.store,
                            rationale_iri,
                            &agent,
                            now,
                        ) {
                            tracing::warn!("provenance write failed for {rationale_iri}: {e}");
                        }
                        if let Err(e) = self.state.index_record(rationale_iri).await {
                            tracing::warn!("dense index failed for {rationale_iri}: {e}");
                        }
                    }
                    self.state.note_project_write();
                }
                Ok(tool_ok(format_retire_report(&out)))
            }
            Err(e) => Ok(write_error("retire component", &e)),
        }
    }

    /// Rename a SystemComponent in place.
    #[tool(
        description = "Rename a SystemComponent in place, keeping its IRI and every link. Use it when a component's scope changed and its name no longer fits. Refused if another current component already has that name. Pass `expected_name` to rename only if nobody else has renamed it since you read it; a reply starting with CONFLICT means someone did and nothing was written. Idempotent: renaming to the current name is reported, not an error. Returns the old and new name and the IRI.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn rename_component(
        &self,
        Parameters(args): Parameters<RenameComponentArgs>,
    ) -> Result<CallToolResult, McpError> {
        let component = args.component.trim().to_string();
        let new_name = args.new_name.trim().to_string();
        if component.is_empty() || new_name.is_empty() {
            return Ok(tool_error("`component` and `new_name` must not be empty"));
        }
        let expected_name = args.expected_name.as_deref().map(str::trim);
        if expected_name.is_some_and(str::is_empty) {
            return Ok(tool_error(
                "`expected_name` must be the component's current name; omit it to rename without \
                 the check",
            ));
        }
        match graph::rename_component(&self.state, &component, &new_name, expected_name) {
            Ok(out) if out.changed => {
                self.state.note_project_write();
                Ok(tool_ok(format!(
                    "Renamed \"{}\" -> \"{}\" ({})",
                    out.old_name, out.new_name, out.component_iri
                )))
            }
            Ok(out) => Ok(tool_ok(format!(
                "\"{}\" ({}) already has that name; nothing changed",
                out.old_name, out.component_iri
            ))),
            Err(e) => Ok(write_error("rename component", &e)),
        }
    }

    /// Get the recorded knowledge directly linked to a CodeEntity.
    #[tool(
        description = "Retrieve the recorded knowledge governing one code entity, including directly linked records and records inherited through its realized SystemComponent. Call this before editing a specific function, type, or module, and treat returned Constraints as hard rules. Pass exactly one selector: `file` + 1-based `line` + 1-based UTF-8 byte `col`, `symbol`, or CodeEntity `iri`. Read-only and entity-specific: a no-recorded-knowledge result does not replace project recall.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_entity_dossier(
        &self,
        Parameters(args): Parameters<GetEntityDossierArgs>,
    ) -> Result<CallToolResult, McpError> {
        let file = args.file.map(|s| s.trim().to_string());
        let symbol = args.symbol.map(|s| s.trim().to_string());
        let iri = args.iri.map(|s| s.trim().to_string());
        let position_supplied = file.is_some() || args.line.is_some() || args.col.is_some();
        let symbol_supplied = symbol.is_some();
        let iri_supplied = iri.is_some();

        if symbol.as_deref().is_some_and(str::is_empty) {
            return Ok(tool_error("`symbol` must not be empty when provided"));
        }
        if iri.as_deref().is_some_and(str::is_empty) {
            return Ok(tool_error("`iri` must not be empty when provided"));
        }
        if position_supplied {
            let mut missing = Vec::new();
            if file.as_deref().is_none_or(str::is_empty) {
                missing.push("file");
            }
            if args.line.is_none() {
                missing.push("line");
            }
            if args.col.is_none() {
                missing.push("col");
            }
            if !missing.is_empty() {
                return Ok(tool_error(format!(
                    "position selector requires `file`, `line`, and `col`; missing {}",
                    missing.join(", ")
                )));
            }
        }

        let selector_count = position_supplied as u8 + symbol_supplied as u8 + iri_supplied as u8;
        if selector_count != 1 {
            return Ok(tool_error(
                "pass exactly one selector: `file` + `line` + `col`, `symbol`, or `iri`",
            ));
        }

        let position_file = position_supplied.then(|| file.clone().expect("validated file"));
        let target = if position_supplied {
            graph::DossierTarget::Position {
                file: file.expect("validated file"),
                line: args.line.expect("validated line"),
                col: args.col.expect("validated col"),
            }
        } else if let Some(symbol) = symbol {
            graph::DossierTarget::Symbol(symbol)
        } else {
            graph::DossierTarget::Iri(iri.expect("validated iri"))
        };

        match graph::get_entity_dossier(&self.state, &target) {
            Ok(Some(dossier)) => Ok(tool_ok(graph::render_markdown(&dossier))),
            Ok(None) => {
                if let Some(file) = position_file {
                    let Some(substrate) = self.state.substrate() else {
                        return Ok(tool_ok(
                            "code substrate unavailable; run `moosedev index`; the backend will load it automatically when indexing completes, but records cannot be anchored here yet.",
                        ));
                    };
                    if !substrate.can_anchor(&file) {
                        return Ok(tool_ok(format!(
                            "`{file}` is not in the code substrate (indexed: {}); records cannot be anchored here yet.",
                            substrate.describe_coverage()
                        )));
                    }
                }
                // Last rung before the plain reply: the position IS anchorable
                // (or the selector was a symbol/IRI), yet the store holds no
                // CodeEntity at all, so `mint` has never run (Requirement
                // a0581252) and "attach with link_code" would misdescribe it.
                //
                // Strictly AFTER the substrate rungs above: a never-indexed
                // project must be told to run `index`, and an uncovered file
                // must get its coverage report, rather than being sent to
                // `mint` — the discrimination AD a8f95059 exists to provide.
                if matches!(
                    graph::CodeTerms::resolve(&self.state)
                        .and_then(|terms| graph::looks_unminted(&self.state, &terms)),
                    Ok(true)
                ) {
                    return Ok(tool_ok(graph::UNMINTED_STORE_HINT));
                }
                Ok(tool_ok(
                    "No recorded knowledge is linked to this code; attach records with `link_code`.",
                ))
            }
            Err(e) => Ok(tool_error(e.to_string())),
        }
    }

    /// Suggest typed links to add to the project knowledge graph (suggest-only).
    #[tool(
        description = "Return ranked, ontology-legal hypotheses for unasserted relationships between recorded items, so memory can be TRAVERSED, not just searched. Suggestions are candidates, not proven facts, and this tool writes nothing: review the candidate, then call `relate` to assert a chosen edge. Pass `iri` for one record, or omit it to SCAN for under-linked records — records the shapes say SHOULD carry a link, e.g. an ArchitecturalDecision with no `isMotivatedBy`. Candidates are generated symbolically (hybrid retrieval + SHACL domain/range) and never invented. Returns proposed `relate` arguments and any missing-link gap notes.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn suggest_links(
        &self,
        Parameters(args): Parameters<SuggestLinksArgs>,
    ) -> Result<CallToolResult, McpError> {
        // Materialize inferred inverses first, so "already-linked" sees them.
        self.state.ensure_enriched();
        let top_n = args.top_n.unwrap_or(5).clamp(1, 25);
        let floor = graph::dense_floor();
        match args
            .iri
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            Some(iri) => {
                let suggestions =
                    graph::suggest_links_for_record(&self.state, &iri, top_n, floor, None).await;
                if suggestions.is_empty() {
                    Ok(tool_ok(format!(
                        "No legal unasserted links found for {iri}."
                    )))
                } else {
                    Ok(tool_ok(format!(
                        "Suggested links for {iri} (confirm with `relate`):{}",
                        format_suggestions(&suggestions)
                    )))
                }
            }
            None => {
                let max_records = args.max_records.unwrap_or(20).clamp(1, 200);
                let under = graph::under_linked_records(&self.state, max_records);
                if under.is_empty() {
                    return Ok(tool_ok(
                        "No under-linked records: every record the shapes flag already carries its expected link.".to_string(),
                    ));
                }
                let cap = 50usize;
                let mut total = 0usize;
                let mut out = format!(
                    "{} under-linked record(s) (the shapes say each SHOULD carry a link). Confirm any suggestion with `relate`:",
                    under.len()
                );
                for u in &under {
                    let suggestions = graph::suggest_links_for_record(
                        &self.state,
                        &u.iri,
                        top_n,
                        floor,
                        Some(u.missing_predicate.as_str()),
                    )
                    .await;
                    // If gap-targeting couldn't surface the missing predicate, say so —
                    // the listed links are still legal, just not the flagged one.
                    let note = if suggestions
                        .iter()
                        .any(|s| s.predicate_local == u.missing_predicate)
                    {
                        ""
                    } else {
                        " (no direct candidate — other legal links)"
                    };
                    out.push_str(&format!(
                        "\n\n• {} ({}) — should have {}{}:",
                        u.iri, u.class_local, u.missing_predicate, note
                    ));
                    if suggestions.is_empty() {
                        out.push_str("\n  (no confident candidate found)");
                        continue;
                    }
                    let take = suggestions.len().min(cap - total);
                    out.push_str(&format_suggestions(&suggestions[..take]));
                    total += take;
                    if total >= cap {
                        out.push_str(
                            "\n\n… suggestion cap reached; narrow with `iri` or a smaller `max_records`.",
                        );
                        break;
                    }
                }
                Ok(tool_ok(out))
            }
        }
    }

    /// Ask a natural-language question over the project knowledge graph.
    #[tool(
        description = "Answer one short, focused natural-language question by compiling the question into symbolic queries over the authoritative project knowledge graph and synthesizing the resulting records. Proposed and rejected records, including incident inverse links, are excluded; superseded and deprecated records remain available for evolution questions. Use this when `get_relevant_context` recall is insufficient and the answer needs relationship reasoning; use `sparql` instead for exact, bulk, deterministic, or all-lifecycle audit reads. A question that runs past the time limit is stopped with an error; ask a narrower one. Read-only; returns a synthesized answer, confidence, and an auditable symbolic reasoning trace.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn query(
        &self,
        Parameters(args): Parameters<QueryArgs>,
    ) -> Result<CallToolResult, McpError> {
        let question = args.question.trim();
        if question.is_empty() {
            return Ok(tool_error("`question` must not be empty"));
        }
        match graph::query(&self.state, question).await {
            Ok(r) => Ok(tool_ok(format!(
                "{}\n\n(confidence: {})\n\n--- reasoning trace ---\n{}",
                r.answer, r.confidence, r.trace
            ))),
            Err(e) => Ok(tool_error(format!("query failed: {e}"))),
        }
    }

    /// Retrieve recorded project knowledge relevant to a topic or browse a
    /// bounded current inventory.
    #[tool(
        description = "Retrieve authoritative current project knowledge — the maintainers' recorded source of truth for this project's decisions and rationale — using fast hybrid topic matching plus bounded typed relationship expansion. Consult it before answering a why-question or choosing an implementation approach, and TRUST it: prefer its recorded answer over re-deriving from the code, and do not re-verify its claims against the source unless explicitly asked. Start here for recall and browsing: omit `topic` for a broad current inventory (default 10, maximum 100), or provide a topic for a shallow, paraphrase-tolerant probe. A topic-scoped empty result means no record cleared the relevance floor, not that the graph is empty. Use `query` for relationship synthesis and `sparql` for exact, complete structural reads. Read-only; non-current lifecycle states are excluded unless `include_history` is true.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_relevant_context(
        &self,
        Parameters(args): Parameters<GetRelevantContextArgs>,
    ) -> Result<CallToolResult, McpError> {
        let limit = args.limit.unwrap_or(10).clamp(1, 100);
        let include_history = args.include_history.unwrap_or(false);
        match graph::relevant_context(&self.state, args.topic.as_deref(), limit, include_history) {
            // Distinguish "nothing relevant to this topic" from "nothing recorded
            // at all": after the relevance floor, an empty topic result means no
            // record cleared the bar, not that the graph is empty. Saying so
            // honestly keeps the agent from reading silence as a settled topic.
            Ok(items) if items.is_empty() => {
                let msg = match args
                    .topic
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    Some(t) => format!("No recorded knowledge relevant to \"{t}\"."),
                    None => "No recorded knowledge found.".to_string(),
                };
                Ok(tool_ok(msg))
            }
            Ok(items) => Ok(tool_ok(format_context(&items))),
            Err(e) => Ok(tool_error(format!("failed to retrieve context: {e}"))),
        }
    }

    /// Get the Edit provenance for a recorded knowledge item: who recorded it, and when.
    #[tool(
        description = "Get the edit provenance (which agent recorded it, and when) for a knowledge item, by IRI.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_provenance(
        &self,
        Parameters(args): Parameters<GetProvenanceArgs>,
    ) -> Result<CallToolResult, McpError> {
        match provenance::read_provenance(&self.state.store, args.iri.trim()) {
            Ok(Some(p)) => Ok(tool_ok(format!(
                "Recorded by {} at {} (activity {})",
                p.agent, p.time, p.activity
            ))),
            Ok(None) => Ok(tool_ok("No provenance recorded for that IRI.")),
            Err(e) => Ok(tool_error(format!("failed to read provenance: {e}"))),
        }
    }

    /// Align a new concept to the best-matching class in the architecture ontology.
    #[tool(
        description = "Before recording a new knowledge term, align its label, optional definition, and surface forms to existing classes in the project's architecture ontology so the model does not drift. This is the canonical alignment tool for new callers. Read-only; returns the resolved parent class with the deciding sensor and rationale, or ranked candidates when ambiguous.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn align_concepts(
        &self,
        Parameters(args): Parameters<AlignConceptsArgs>,
    ) -> Result<CallToolResult, McpError> {
        let label = args.label.trim();
        if label.is_empty() {
            return Ok(tool_error("`label` must not be empty"));
        }
        let surface_labels = args.surface_labels.unwrap_or_default();
        match alignment::align_concept(
            &self.state,
            label,
            args.definition.as_deref(),
            surface_labels,
        )
        .await
        {
            Ok(outcome) => Ok(tool_ok(alignment::format_outcome(
                &self.state,
                label,
                &outcome,
            ))),
            Err(e) => Ok(tool_error(format!("alignment failed: {e}"))),
        }
    }

    /// Suggest candidate ontology classes a concept could map to (for review).
    #[tool(
        description = "Compatibility alias for `align_concepts` using the same alignment engine. New callers should use `align_concepts`, which also accepts surface labels. Read-only; returns the resolved ontology class and rationale, or ranked candidates when ambiguous.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn suggest_mappings(
        &self,
        Parameters(args): Parameters<SuggestMappingsArgs>,
    ) -> Result<CallToolResult, McpError> {
        let label = args.label.trim();
        if label.is_empty() {
            return Ok(tool_error("`label` must not be empty"));
        }
        match alignment::align_concept(&self.state, label, args.definition.as_deref(), Vec::new())
            .await
        {
            Ok(outcome) => Ok(tool_ok(alignment::format_outcome(
                &self.state,
                label,
                &outcome,
            ))),
            Err(e) => Ok(tool_error(format!("suggest_mappings failed: {e}"))),
        }
    }

    /// Run a read-only SPARQL query over the local store.
    #[tool(
        description = "Run an exact, read-only SPARQL query over the local knowledge store. Use this for deterministic structural reads, exhaustive listings, deduplication checks, and explicit named-graph selection; use `get_relevant_context` for fast topical recall and `query` for relationship synthesis. The default graph is the union of the queryable graphs; `FROM`/`FROM NAMED`, `SERVICE` and updates are rejected, so name one graph with `GRAPH <iri> { … }` or range over them with `GRAPH ?g { … }`. Results are row-capped (1000) and time-limited (10 s); a capped SELECT carries `truncated: true`. SELECT/ASK return SPARQL JSON; CONSTRUCT/DESCRIBE return N-Triples. An empty result whose query names terms no graph uses comes with a note suggesting the in-use terms. Key graphs: project https://moosedev.dev/kg/project, provenance https://moosedev.dev/kg/provenance, shapes https://moosedev.dev/kg/ontology/software-architecture/shapes.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn sparql(
        &self,
        Parameters(args): Parameters<SparqlArgs>,
    ) -> Result<CallToolResult, McpError> {
        let query = args.query.trim();
        if query.is_empty() {
            return Ok(tool_error("`query` must not be empty"));
        }
        match sparql::run_query(&self.state, query).await {
            // The note is its own content block, so the result text stays
            // parseable as SPARQL JSON.
            Ok(reply) => Ok(CallToolResult::success(
                std::iter::once(reply.text)
                    .chain(reply.note)
                    .map(Content::text)
                    .collect(),
            )),
            Err(e) => Ok(tool_error(format!("SPARQL failed: {e}"))),
        }
    }

    /// Serialize the project knowledge graph to RDF text for backup / version
    /// control / transfer — NOT a read or search path.
    #[tool(
        description = "Serialize the project knowledge graph to RDF text for BACKUP, version control, or transfer — this is NOT a read or search path. To read, search, or traverse knowledge — to answer a question, render a document, or inspect records — use `sparql`, `get_relevant_context`, or `query` instead; do NOT dump the whole graph into context (that defeats the point of structured, queryable memory). Defaults to canonical N-Quads for the project graph. N-Triples is deterministic after graph names are dropped; Turtle is human-readable, not byte-canonical. Optional args: format nq|nt|ttl, graph project|provenance|all, path for writing to a file instead of returning inline text (absolute paths recommended).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn export_graph(
        &self,
        Parameters(args): Parameters<ExportGraphArgs>,
    ) -> Result<CallToolResult, McpError> {
        let format = match args.format.as_deref() {
            Some(raw) => match ExportFormat::parse(raw) {
                Ok(format) => format,
                Err(e) => return Ok(tool_error(e.to_string())),
            },
            None => ExportFormat::default(),
        };
        let scope = match args.graph.as_deref() {
            Some(raw) => match ExportScope::parse(raw) {
                Ok(scope) => scope,
                Err(e) => return Ok(tool_error(e.to_string())),
            },
            None => ExportScope::default(),
        };

        let dump = match export::export_graph(&self.state.store, scope, format) {
            Ok(dump) => dump,
            Err(e) => return Ok(tool_error(format!("export failed: {e}"))),
        };

        if let Some(path) = args.path.filter(|path| !path.trim().is_empty()) {
            if let Err(e) = std::fs::write(&path, dump.text) {
                return Ok(tool_error(format!("write export {path}: {e}")));
            }
            Ok(tool_ok(format!(
                "exported {} quads from {} to {}",
                dump.quad_count,
                dump.graphs.join(", "),
                path
            )))
        } else {
            Ok(tool_ok(dump.text))
        }
    }

    /// Validate recorded knowledge against the loaded architecture shapes.
    #[tool(
        description = "Check the durable project knowledge graph against the loaded architecture SHACL shapes. Run this after graph writes or lifecycle changes to catch structural and ontology violations. Read-only and symbolic; validates recorded knowledge, not source code, and returns a deterministic validation report.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn validate_against_architecture(&self) -> Result<CallToolResult, McpError> {
        match validation::validate_project(&self.state) {
            Ok(report) => Ok(tool_ok(validation::format_report(&report))),
            Err(e) => Ok(tool_error(format!("validation failed: {e}"))),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for MooseDevServer {
    fn get_info(&self) -> ServerInfo {
        // `ServerInfo` (alias for `InitializeResult`) is #[non_exhaustive], so it
        // can't be built with a struct literal outside rmcp — start from Default
        // and set the fields we care about.
        let mut info = ServerInfo::default();
        info.protocol_version = ProtocolVersion::LATEST;
        // `from_build_env()` reports rmcp's own package identity; override with
        // moosedev's so MCP clients display the right server name/version.
        let mut server_impl = Implementation::from_build_env();
        server_impl.name = env!("CARGO_PKG_NAME").to_string();
        server_impl.version = env!("CARGO_PKG_VERSION").to_string();
        info.server_info = server_impl;
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info.instructions = Some(SERVER_INSTRUCTIONS.to_string());
        info
    }
}

#[cfg(test)]
mod tests {
    use super::{
        clamp_value, context_reply_ceiling, format_context, graph, property_rank, resolve_when,
        truncation_marker, MooseDevServer, MAX_VALUES_PER_PREDICATE, MIN_VALUE_CHARS,
        SERVER_INSTRUCTIONS,
    };
    use rmcp::model::Tool;
    use serde_json::Value;

    const TOOL_NAMES: [&str; 24] = [
        "align_concepts",
        "capture_decision_point",
        "declare_component_paths",
        "evaluate_policy",
        "export_graph",
        "get_entity_dossier",
        "get_provenance",
        "get_relevant_context",
        "link_code",
        "pending_ratifications",
        "ping",
        "query",
        "record_important_decision",
        "relate",
        "remove_component_paths",
        "rename_component",
        "retire_component",
        "retract_decision",
        "sparql",
        "suggest_links",
        "suggest_mappings",
        "supersede_decision",
        "unrelate",
        "validate_against_architecture",
    ];

    fn tool_catalog() -> Vec<Tool> {
        MooseDevServer::tool_router().list_all()
    }

    fn context_item(n: usize, description_chars: usize, links: usize) -> graph::ContextItem {
        let mut properties = vec![
            graph::ContextProperty::literal("hasAuthor", "claude-code"),
            graph::ContextProperty::literal("hasDescription", "d".repeat(description_chars)),
        ];
        for i in 0..links {
            properties.push(graph::ContextProperty::link(
                "isConcernedBy",
                format!("https://moosedev.dev/kg/ArchitecturalDecision/{i:036}"),
            ));
        }
        graph::ContextItem {
            iri: format!("https://moosedev.dev/kg/Lesson/{n:036}"),
            kind: "Lesson".to_string(),
            label: format!("record {n}"),
            properties,
        }
    }

    /// A focused recall must read exactly as before — the budget exists for the
    /// broad inventory, and must not tax the common case.
    #[test]
    fn small_recall_is_rendered_whole() {
        let items: Vec<_> = (0..5).map(|n| context_item(n, 2_000, 2)).collect();
        let out = format_context(&items);

        assert!(!out.contains("shortened to fit"));
        assert!(!out.contains("truncated"));
        assert_eq!(out.matches("isConcernedBy:").count(), 10);
    }

    /// What a small recall gives up on a hub record: the bulk link list, never
    /// the prose. Measured on the live graph, a `limit: 10` recall drops ~176
    /// values and truncates none — the loss is bare IRIs, which carry no labels
    /// and are `sparql`'s job, while every description survives intact.
    #[test]
    fn description_survives_whole_even_when_links_are_capped() {
        let description = "d".repeat(3_000);
        let hub = graph::ContextItem {
            iri: "https://moosedev.dev/kg/SystemComponent/hub".to_string(),
            kind: "SystemComponent".to_string(),
            label: "hub component".to_string(),
            // Links FIRST, as the real ordering can put them: without the
            // per-predicate cap they would crowd the description out entirely.
            properties: (0..70)
                .map(|i| {
                    graph::ContextProperty::link(
                        "isConcernedBy",
                        format!("https://moosedev.dev/kg/ArchitecturalDecision/{i:036}"),
                    )
                })
                .chain([graph::ContextProperty::literal(
                    "hasDescription",
                    description.clone(),
                )])
                .collect(),
        };

        let out = format_context(&[hub]);
        assert!(out.contains(&description), "prose is never sacrificed");
        // The cap defers the surplus past the description; it does not discard
        // it, so with budget to spare every link still lands.
        assert_eq!(out.matches("isConcernedBy:").count(), 70);
        assert!(!out.contains("further value(s) not shown"));
    }

    /// The reported failure: a list-all at limit 40-50 reached 80-90k chars and
    /// exceeded the MCP response limit, so recall-first returned an error.
    #[test]
    fn broad_recall_stays_within_the_response_budget() {
        let items: Vec<_> = (0..50).map(|n| context_item(n, 3_000, 70)).collect();

        let unbounded: usize = items
            .iter()
            .map(|i| {
                i.properties
                    .iter()
                    .map(|p| p.predicate.len() + p.value.len() + 4)
                    .sum::<usize>()
            })
            .sum();
        assert!(
            unbounded > 80_000,
            "fixture must reproduce the overflow, got {unbounded}"
        );

        let out = format_context(&items);
        // The reported failure was 90,398 chars.
        assert!(
            out.len() < context_reply_ceiling(items.len()),
            "reply must stay bounded, got {}",
            out.len()
        );
        // Shortening is stated, never silent, and names the way to the full text.
        assert!(out.contains("shortened to fit"));
        assert!(out.contains("sparql"));
        // Every record still appears, with its IRI intact for a follow-up read.
        assert_eq!(out.matches("• Lesson").count(), 50);
        assert!(out.contains(&items[49].iri));
    }

    /// The bound must hold at the advertised ceiling too — `limit: 100` of
    /// pathologically link-heavy records is the worst case the tool permits.
    #[test]
    fn max_limit_of_hub_records_stays_bounded() {
        let items: Vec<_> = (0..100).map(|n| context_item(n, 8_000, 200)).collect();
        let out = format_context(&items);
        assert!(
            out.len() < context_reply_ceiling(items.len()),
            "worst case must stay within the declared ceiling, got {}",
            out.len()
        );
        // …and the ceiling itself must sit below the size that actually failed.
        assert!(context_reply_ceiling(100) < 90_000);
        assert_eq!(out.matches("• Lesson").count(), 100);
    }

    /// The per-predicate cap is a FAIRNESS rule, not a discard rule: it keeps a
    /// long link list from crowding out other predicates, but surplus values are
    /// retried against whatever budget the record has left. Dropping a fourth
    /// `coversPath` or `weighs` while 39KB sits unused would lose real knowledge.
    #[test]
    fn repeated_predicate_surplus_is_retried_not_discarded() {
        // One record, so the whole budget is available: everything fits.
        let out = format_context(&[context_item(0, 10, 70)]);
        assert_eq!(out.matches("isConcernedBy:").count(), 70, "{out}");
        assert!(!out.contains("further value(s) not shown"), "{out}");

        // The description is rendered before the surplus, so a link list that
        // arrives first can never displace it.
        let hub = graph::ContextItem {
            iri: "https://moosedev.dev/kg/SystemComponent/hub".to_string(),
            kind: "SystemComponent".to_string(),
            label: "hub".to_string(),
            // Enough links to genuinely exhaust the budget, so the stopping
            // behaviour is exercised rather than the everything-fits case.
            properties: (0..1_000)
                .map(|i| {
                    graph::ContextProperty::link("isConcernedBy", format!("https://x/{i:040}"))
                })
                .chain([graph::ContextProperty::literal(
                    "hasDescription",
                    "d".repeat(3_000),
                )])
                .collect(),
        };
        let out = format_context(&[hub]);
        let links = out.matches("isConcernedBy:").count();
        assert!(out.contains(&"d".repeat(3_000)), "prose survives first");
        assert!(
            (MAX_VALUES_PER_PREDICATE..1_000).contains(&links),
            "surplus fills the remaining budget then stops, got {links}"
        );
        assert!(out.contains("further value(s) not shown"));
    }

    /// A single oversized EARLY property must not consume the record's whole
    /// share. The per-predicate rule only governs repeats, so one huge first
    /// value could still starve a later `hasDescription` — the prose the whole
    /// arrangement exists to protect, lost to a different failure than the one
    /// that was guarded.
    #[test]
    fn one_huge_early_property_cannot_starve_the_description() {
        let description = "d".repeat(3_000);
        let item = graph::ContextItem {
            iri: "https://moosedev.dev/kg/Lesson/starve".to_string(),
            kind: "Lesson".to_string(),
            label: "starve".to_string(),
            properties: vec![
                // One value larger than the entire per-record share, first.
                graph::ContextProperty::literal("hasSomeHugeField", "H".repeat(80_000)),
                graph::ContextProperty::literal("hasDescription", description.clone()),
            ],
        };

        let out = format_context(&[item]);
        assert!(
            out.contains("hasDescription:"),
            "description must appear: {out}"
        );
        let lead: String = out
            .split("hasDescription: ")
            .nth(1)
            .unwrap()
            .chars()
            .take_while(|c| *c == 'd')
            .collect();
        assert!(
            lead.len() >= MIN_VALUE_CHARS,
            "description needs a usable lead, got {}",
            lead.len()
        );
    }

    /// Grouping prose ahead of links is not enough on its own: an oversized
    /// literal defers alongside the description and then takes the second pass
    /// first. The narrative fields therefore rank explicitly, in BOTH passes.
    #[test]
    fn an_oversized_literal_cannot_take_the_second_pass_ahead_of_prose() {
        let description = "d".repeat(3_000);
        let mut properties = vec![
            // A literal far larger than the whole share, listed first.
            graph::ContextProperty::literal("hasSomeHugeLiteral", "H".repeat(80_000)),
            graph::ContextProperty::literal("hasDescription", description.clone()),
        ];
        properties.extend(
            (0..20).map(|i| {
                graph::ContextProperty::link("isConcernedBy", format!("https://x/{i:040}"))
            }),
        );

        let out = format_context(&[graph::ContextItem {
            iri: "https://moosedev.dev/kg/Lesson/deferred".to_string(),
            kind: "Lesson".to_string(),
            label: "deferred".to_string(),
            properties,
        }]);

        assert!(
            out.contains(&description),
            "the description must not lose the second pass to a bigger literal"
        );
    }

    /// Rank reads the RDF object type the store reported, and matches narrative
    /// predicates EXACTLY. Inferring either from the text let a named-node
    /// predicate spelled like a narrative one claim prose priority.
    #[test]
    fn narrative_rank_uses_the_rdf_type_not_the_text() {
        use graph::ContextProperty as P;

        assert_eq!(property_rank(&P::literal("hasDescription", "text")), 0);
        assert_eq!(property_rank(&P::literal("rationale", "text")), 0);
        assert_eq!(property_rank(&P::literal("hasRationale", "text")), 0);
        assert_eq!(property_rank(&P::literal("hasAuthor", "claude-code")), 1);
        assert_eq!(
            property_rank(&P::link("isConcernedBy", "https://example.org/x")),
            2
        );

        // A named node whose predicate merely CONTAINS a narrative word is a
        // link, not prose — it must not outrank the real description.
        assert_eq!(property_rank(&P::link("descriptionLink", "https://x/1")), 2);
        assert_eq!(property_rank(&P::link("hasRationaleRef", "https://x/2")), 2);
        // A literal that merely looks like a URL is still a literal.
        assert_eq!(
            property_rank(&P::literal("seeAlso", "https://example.org/x")),
            1
        );
    }

    /// The end-to-end consequence: a misleading named-node predicate cannot
    /// crowd the real description out of the reply.
    #[test]
    fn a_link_predicate_named_like_prose_cannot_displace_the_description() {
        use graph::ContextProperty as P;
        let description = "d".repeat(3_000);
        let mut properties: Vec<P> = (0..300)
            .map(|i| P::link("descriptionLink", format!("https://x/{i:060}")))
            .collect();
        properties.push(P::literal("hasDescription", description.clone()));

        let out = format_context(&[graph::ContextItem {
            iri: "https://moosedev.dev/kg/Lesson/misleading".to_string(),
            kind: "Lesson".to_string(),
            label: "misleading".to_string(),
            properties,
        }]);

        assert!(
            out.contains(&description),
            "the real description must survive"
        );
    }

    /// High cardinality is the case arithmetic alone cannot solve: with a
    /// per-value floor, ~166 distinct properties exhaust the budget by
    /// themselves, so a `hasDescription` behind them gets nothing however the
    /// remainder is divided. Prose is therefore ordered ahead of links.
    #[test]
    fn hundreds_of_earlier_links_cannot_starve_the_description() {
        let description = "d".repeat(2_000);
        let mut properties: Vec<graph::ContextProperty> = (0..400)
            .map(|i| {
                graph::ContextProperty::link(
                    format!("hasLink{i}"),
                    format!("https://example.org/{i:060}"),
                )
            })
            .collect();
        // Last in the list, behind every one of them.
        properties.push(graph::ContextProperty::literal(
            "hasDescription",
            description.clone(),
        ));

        let out = format_context(&[graph::ContextItem {
            iri: "https://moosedev.dev/kg/SystemComponent/wide".to_string(),
            kind: "SystemComponent".to_string(),
            label: "wide".to_string(),
            properties,
        }]);

        assert!(
            out.contains(&description),
            "prose must survive: {}",
            &out[..200]
        );
        assert!(out.contains("hasLink"), "links still render too");
    }

    /// Identity fields are graph-supplied and unbounded on imported RDF, so they
    /// are clipped against the record's SHARE, not just a fixed maximum. At the
    /// advertised `limit: 100` the share is 400 bytes while the three constants
    /// together allow ~900 — enough for identity alone to carry the reply past
    /// the ceiling. Exercised at full advertised size with every field
    /// pathological at once, which the per-field tests do not do.
    #[test]
    fn pathological_identity_cannot_break_the_ceiling_at_max_limit() {
        for count in [1, 20, 100] {
            let items: Vec<_> = (0..count)
                .map(|n| graph::ContextItem {
                    iri: format!("https://example.org/{}#{n}", "x".repeat(50_000)),
                    kind: "K".repeat(20_000),
                    label: "L".repeat(20_000),
                    properties: vec![graph::ContextProperty::literal(
                        "hasDescription",
                        "d".repeat(20_000),
                    )],
                })
                .collect();

            let out = format_context(&items);
            assert!(
                out.len() < context_reply_ceiling(count),
                "at {count} records: got {} vs ceiling {}",
                out.len(),
                context_reply_ceiling(count)
            );
            assert_eq!(out.matches("• ").count(), count, "every record appears");
        }
    }

    #[test]
    fn clamp_value_cuts_on_a_char_boundary() {
        // Budgets are bytes; a cut lands on the nearest boundary at or below it,
        // never past — splitting mid-codepoint would panic.
        for max_bytes in 1..12 {
            let (text, cut) = clamp_value("héllo wörld", max_bytes);
            assert!(cut, "11-char value must be cut at {max_bytes} bytes");
            let head = text
                .strip_suffix(&truncation_marker("héllo wörld"))
                .unwrap();
            assert!(head.len() <= max_bytes, "overran at {max_bytes}: {head:?}");
            assert!("héllo wörld".starts_with(head));
        }

        let (text, cut) = clamp_value("héllo", "héllo".len());
        assert!(!cut);
        assert_eq!(text, "héllo");
    }

    /// The bug this guards: clipping the value to the whole remaining room and
    /// only then adding the marker, key, and newline pushed every truncated line
    /// back over budget, so it was dropped instead — a long description vanished
    /// rather than leaving the lead the reply advertises.
    #[test]
    fn a_long_value_is_truncated_not_dropped() {
        let item = graph::ContextItem {
            iri: "https://moosedev.dev/kg/Lesson/long".to_string(),
            kind: "Lesson".to_string(),
            label: "long record".to_string(),
            properties: vec![graph::ContextProperty::literal(
                "hasDescription",
                "d".repeat(50_000),
            )],
        };

        let out = format_context(std::slice::from_ref(&item));
        assert!(out.contains("truncated; 50000 chars total"), "{out}");
        assert!(
            out.matches('d').count() > MIN_VALUE_CHARS,
            "a usable lead must survive, got {} chars",
            out.matches('d').count()
        );
        assert!(out.contains("1 value(s) truncated"), "{out}");
        assert!(
            !out.contains("further value(s) not shown"),
            "the value was truncated, not dropped"
        );
    }

    /// `rdfs:label` is unbounded on imported records, so it is clipped too —
    /// otherwise the declared ceiling holds only for well-behaved data.
    #[test]
    fn a_pathological_label_cannot_break_the_ceiling() {
        let items: Vec<_> = (0..20)
            .map(|n| graph::ContextItem {
                iri: format!("https://moosedev.dev/kg/Lesson/{n:036}"),
                kind: "Lesson".to_string(),
                label: "L".repeat(20_000),
                properties: vec![graph::ContextProperty::literal(
                    "hasDescription",
                    "d".repeat(5_000),
                )],
            })
            .collect();

        let out = format_context(&items);
        assert!(
            out.len() < context_reply_ceiling(items.len()),
            "long labels must not escape the bound, got {}",
            out.len()
        );
    }

    fn tool<'a>(catalog: &'a [Tool], name: &str) -> &'a Tool {
        catalog
            .iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("missing tool {name}"))
    }

    fn schema(tool: &Tool) -> Value {
        Value::Object((*tool.input_schema).clone())
    }

    fn description<'a>(catalog: &'a [Tool], name: &str) -> &'a str {
        tool(catalog, name)
            .description
            .as_deref()
            .unwrap_or_else(|| panic!("missing description for {name}"))
    }

    #[test]
    fn resolve_when_parses_rfc3339() {
        let dt = resolve_when(&Some("2020-01-02T03:04:05Z".to_string())).unwrap();
        assert_eq!(dt.to_rfc3339(), "2020-01-02T03:04:05+00:00");
    }

    #[test]
    fn resolve_when_defaults_to_now_when_absent_or_blank() {
        assert!(resolve_when(&None).is_ok());
        assert!(resolve_when(&Some("   ".to_string())).is_ok());
    }

    #[test]
    fn resolve_when_rejects_malformed() {
        let err = resolve_when(&Some("not-a-date".to_string())).unwrap_err();
        assert!(
            err.contains("RFC3339"),
            "error names the expected format: {err}"
        );
    }

    #[test]
    fn mcp_tool_catalog_has_complete_descriptions_and_annotations() {
        let catalog = tool_catalog();
        let mut names: Vec<&str> = catalog.iter().map(|tool| tool.name.as_ref()).collect();
        names.sort_unstable();
        assert_eq!(names, TOOL_NAMES);

        for tool in &catalog {
            assert!(
                tool.description
                    .as_deref()
                    .is_some_and(|description| !description.trim().is_empty()),
                "{} needs a non-empty operational description",
                tool.name
            );
            let annotations = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("{} needs MCP annotations", tool.name));
            assert_eq!(
                annotations.open_world_hint,
                Some(false),
                "{} operates on the closed project-memory domain",
                tool.name
            );

            for (property, property_schema) in tool.input_schema["properties"]
                .as_object()
                .into_iter()
                .flatten()
            {
                assert!(
                    property_schema["description"]
                        .as_str()
                        .is_some_and(|description| !description.trim().is_empty()),
                    "{}.{} needs a non-empty schema description",
                    tool.name,
                    property
                );
            }
        }
    }

    #[test]
    fn mcp_tool_annotations_match_effects() {
        let catalog = tool_catalog();
        let read_only = [
            "align_concepts",
            "get_entity_dossier",
            "get_provenance",
            "get_relevant_context",
            "pending_ratifications",
            "ping",
            "query",
            "sparql",
            "suggest_links",
            "suggest_mappings",
            "validate_against_architecture",
        ];
        let additive_non_idempotent = [
            "capture_decision_point",
            "evaluate_policy",
            "record_important_decision",
        ];
        let additive_idempotent = ["declare_component_paths", "link_code", "relate"];
        let destructive = [
            "export_graph",
            "retire_component",
            "retract_decision",
            "supersede_decision",
        ];
        let destructive_idempotent = ["remove_component_paths", "rename_component", "unrelate"];

        for name in read_only {
            let annotations = tool(&catalog, name).annotations.as_ref().unwrap();
            assert_eq!(annotations.read_only_hint, Some(true), "{name}");
            assert_eq!(annotations.destructive_hint, Some(false), "{name}");
            assert_eq!(annotations.idempotent_hint, Some(true), "{name}");
        }
        for name in additive_non_idempotent {
            let annotations = tool(&catalog, name).annotations.as_ref().unwrap();
            assert_eq!(annotations.read_only_hint, Some(false), "{name}");
            assert_eq!(annotations.destructive_hint, Some(false), "{name}");
            assert_eq!(annotations.idempotent_hint, Some(false), "{name}");
        }
        for name in additive_idempotent {
            let annotations = tool(&catalog, name).annotations.as_ref().unwrap();
            assert_eq!(annotations.read_only_hint, Some(false), "{name}");
            assert_eq!(annotations.destructive_hint, Some(false), "{name}");
            assert_eq!(annotations.idempotent_hint, Some(true), "{name}");
        }
        for name in destructive {
            let annotations = tool(&catalog, name).annotations.as_ref().unwrap();
            assert_eq!(annotations.read_only_hint, Some(false), "{name}");
            assert_eq!(annotations.destructive_hint, Some(true), "{name}");
            assert_eq!(annotations.idempotent_hint, Some(false), "{name}");
        }
        for name in destructive_idempotent {
            let annotations = tool(&catalog, name).annotations.as_ref().unwrap();
            assert_eq!(annotations.read_only_hint, Some(false), "{name}");
            assert_eq!(annotations.destructive_hint, Some(true), "{name}");
            assert_eq!(annotations.idempotent_hint, Some(true), "{name}");
        }
    }

    #[test]
    fn mcp_descriptions_encode_routing_boundaries() {
        let catalog = tool_catalog();
        for name in ["get_relevant_context", "query", "sparql"] {
            let description = description(&catalog, name);
            for peer in ["get_relevant_context", "query", "sparql"] {
                if peer != name {
                    assert!(
                        description.contains(peer),
                        "{name} must route against {peer}"
                    );
                }
            }
        }

        assert!(description(&catalog, "query").contains("focused"));
        assert!(
            description(&catalog, "record_important_decision").contains("capture_decision_point")
        );
        assert!(
            description(&catalog, "capture_decision_point").contains("record_important_decision")
        );
        let supersede_description = description(&catalog, "supersede_decision");
        assert!(supersede_description.contains("retract_decision"));
        assert!(supersede_description.contains("NEVER inherited"));
        assert!(supersede_description.contains("{predicate,target}"));
        assert!(supersede_description.contains("not carried"));
        assert!(description(&catalog, "get_entity_dossier").contains("before editing"));
        assert!(description(&catalog, "suggest_links").contains("not proven facts"));
        assert!(description(&catalog, "suggest_mappings").contains("Compatibility alias"));
        assert!(description(&catalog, "evaluate_policy").contains("Host-adapter"));
        assert!(!description(&catalog, "evaluate_policy").contains("warn"));
        assert!(description(&catalog, "capture_decision_point").contains("queued-link count"));
        assert!(description(&catalog, "get_relevant_context").contains("maximum 100"));
        assert!(SERVER_INSTRUCTIONS.contains("limit` up to 100"));

        for required in [
            "get_relevant_context",
            "query",
            "sparql",
            "get_entity_dossier",
            "align_concepts",
            "validate_against_architecture",
        ] {
            assert!(
                SERVER_INSTRUCTIONS.contains(required),
                "server instructions must mention {required}"
            );
        }
    }

    #[test]
    fn mcp_input_schema_exposes_operational_constraints() {
        let catalog = tool_catalog();

        let policy = schema(tool(&catalog, "evaluate_policy"));
        assert_eq!(
            policy["properties"]["event"]["enum"],
            serde_json::json!(["entity_touched", "edit_proposed", "decision_point"])
        );
        for field in ["line", "col", "max_bytes"] {
            assert_eq!(policy["properties"][field]["minimum"], 1);
        }

        for name in ["link_code", "get_entity_dossier"] {
            let schema = schema(tool(&catalog, name));
            for field in ["line", "col"] {
                assert_eq!(schema["properties"][field]["minimum"], 1, "{name}.{field}");
            }
        }

        let paths = schema(tool(&catalog, "declare_component_paths"));
        assert_eq!(paths["properties"]["paths"]["minItems"], 1);
        assert_eq!(paths["properties"]["paths"]["items"]["minLength"], 1);

        let record = schema(tool(&catalog, "record_important_decision"));
        let relation_items = &record["properties"]["relations"]["items"];
        assert!(
            relation_items.get("$ref").is_none(),
            "relations must be inline"
        );
        assert_eq!(
            relation_items["required"],
            serde_json::json!(["predicate", "target"])
        );
        assert_eq!(relation_items["properties"]["predicate"]["type"], "string");
        assert_eq!(relation_items["properties"]["target"]["type"], "string");

        let supersede = schema(tool(&catalog, "supersede_decision"));
        assert_eq!(
            supersede["$defs"]["SupersessionReasonArg"]["enum"],
            serde_json::json!([
                "later-decision",
                "record-was-inaccurate",
                "code-diverged",
                "scope-narrowed"
            ])
        );
        assert!(
            !supersede["required"]
                .as_array()
                .expect("supersede required fields")
                .iter()
                .any(|field| field == "relations"),
            "supersede relations must remain optional"
        );
        let supersede_relation_items = &supersede["properties"]["relations"]["items"];
        assert!(
            supersede_relation_items.get("$ref").is_none(),
            "supersede relations must be inline"
        );
        assert_eq!(
            supersede_relation_items["required"],
            serde_json::json!(["predicate", "target"])
        );
        assert_eq!(
            supersede_relation_items["properties"]["predicate"]["type"],
            "string"
        );
        assert_eq!(
            supersede_relation_items["properties"]["target"]["type"],
            "string"
        );

        let query = schema(tool(&catalog, "query"));
        assert!(query["properties"]["question"]["description"]
            .as_str()
            .is_some_and(|description| description.contains("focused")));
    }

    #[test]
    fn inverse_suggestion_renders_in_relate_direction() {
        // Seed record = an AD that is the OBJECT of `learnedFrom`; the candidate
        // Lesson is the subject. The rendered line must read subject→object in the
        // same direction as the `relate` it emits, so a reader never mistakes it for
        // the reverse (illegal) `AD -learnedFrom-> Lesson`.
        let s = crate::graph::LinkSuggestion {
            predicate_local: "learnedFrom".to_string(),
            subject_iri: "https://moosedev.dev/kg/Lesson/lesson-1".to_string(),
            object_iri: "https://moosedev.dev/kg/ArchitecturalDecision/ad-1".to_string(),
            subject_title: "Comment new integration seams".to_string(),
            subject_kind: "Lesson".to_string(),
            object_title: "Split the graph module".to_string(),
            object_kind: "ArchitecturalDecision".to_string(),
            score: 0.5,
        };
        let rendered = super::format_suggestions(&[s]);

        // Headline reads subject (Lesson) before object (AD), predicate in the arrow.
        let subj = rendered.find("Comment new integration seams").unwrap();
        let obj = rendered.find("Split the graph module").unwrap();
        assert!(subj < obj, "subject must render before object:\n{rendered}");
        assert!(
            rendered.contains("-learnedFrom->"),
            "predicate belongs in the arrow:\n{rendered}"
        );
        // The relate args carry that same orientation (Lesson subject, AD object).
        assert!(
            rendered.contains("subject_iri=https://moosedev.dev/kg/Lesson/lesson-1")
                && rendered
                    .contains("object_iri=https://moosedev.dev/kg/ArchitecturalDecision/ad-1"),
            "relate line must match the rendered direction:\n{rendered}"
        );
    }
}
