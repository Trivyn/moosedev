//! NLQ query path: record a couple of decisions, then query the project KG in
//! pure-symbolic mode (no LLM) and confirm MOOSE's query pipeline runs
//! end-to-end and returns an execution trace. Forcing `PureSymbolic` keeps the
//! test hermetic — it never reaches out to an LLM endpoint.

use std::path::Path;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::Utc;
use moose::traits::LlmClient;
use moose::types::{EngineError, LlmAssistLevel, LlmParams};
use moosedev::graph::{self, AppState, RecordInput};
use moosedev::llm::LlmConfig;

struct MetaIntentLlm;

struct RecordingListLlm {
    prompts: Mutex<Vec<String>>,
}

impl RecordingListLlm {
    fn new() -> Self {
        Self {
            prompts: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl LlmClient for MetaIntentLlm {
    async fn chat_completion(
        &self,
        _model: &str,
        prompt: &str,
        _params: Option<&LlmParams>,
    ) -> Result<String, EngineError> {
        if prompt.contains("Respond with ONLY a JSON object")
            && prompt.contains("\"intent\"")
            && prompt.contains("\"object\"")
        {
            return Ok(
                r#"{"intent":"meta","object":"architectural decisions","modifiers":[]}"#
                    .to_string(),
            );
        }
        // MOOSE's controlled-English rewrite (since its CNL NLQ work) asks for the
        // question as one controlled-English sentence, as a model would give it.
        if prompt.contains("You rewrite one English question") {
            return Ok("List architectural decisions.".to_string());
        }

        Ok(r#"{"summary":"synthetic answer","relevant_iris":[],"confidence":"high","unanswered_aspects":[]}"#.to_string())
    }
}

#[async_trait]
impl LlmClient for RecordingListLlm {
    async fn chat_completion(
        &self,
        _model: &str,
        prompt: &str,
        _params: Option<&LlmParams>,
    ) -> Result<String, EngineError> {
        self.prompts.lock().unwrap().push(prompt.to_string());
        if prompt.contains("Respond with ONLY a JSON object")
            && prompt.contains("\"intent\"")
            && prompt.contains("\"object\"")
        {
            return Ok(
                r#"{"intent":"list","object":"system components","modifiers":[]}"#.to_string(),
            );
        }
        Ok(r#"{"summary":"synthetic answer","relevant_iris":[],"confidence":"high","unanswered_aspects":[]}"#.to_string())
    }
}

#[tokio::test]
async fn query_runs_pure_symbolic_over_recorded_decisions() {
    let dir = std::env::temp_dir().join(format!("moosedev-query-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let ontology_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ontologies");

    let state = AppState::bootstrap_with_llm_config(
        &dir,
        &ontology_dir,
        LlmConfig {
            base_url: "http://localhost:1234/v1".to_string(),
            api_key: "test".to_string(),
            model: "fake-model".to_string(),
            configured: false,
            context_window_tokens: moosedev::llm::DEFAULT_LLM_CONTEXT_WINDOW_TOKENS,
            structured_output: moosedev::llm::StructuredOutputMode::Auto,
        },
    )
    .expect("bootstrap app state");

    let class_iri = state.resolve_class("ArchitecturalDecision").unwrap();
    for title in [
        "Adopt rmcp for the MCP transport",
        "Use the oxigraph on-disk store for the durable KG",
    ] {
        graph::record_instance(
            &state,
            &RecordInput {
                class_iri: class_iri.clone(),
                class_local: "ArchitecturalDecision".to_string(),
                properties: vec![
                    (moose::RDFS_LABEL.to_string(), title.to_string()),
                    (state.capture.status.clone(), "accepted".to_string()),
                ],
            },
            "test-agent",
            Utc::now(),
        )
        .expect("record decision");
    }

    let result = graph::query(&state, "list the architectural decisions")
        .await
        .expect("query should run without error in pure-symbolic mode");

    // The pipeline ran symbolically (no LLM sensors fired) and produced a trace.
    assert!(
        result.trace.contains("pure symbolic"),
        "trace should show no LLM sensors fired; got:\n{}",
        result.trace
    );
    for title in [
        "Adopt rmcp for the MCP transport",
        "Use the oxigraph on-disk store for the durable KG",
    ] {
        assert!(
            result.answer.contains(title),
            "missing {title}: {}",
            result.answer
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn query_does_not_surface_schema_spec_internal_error_for_project_records() {
    let dir = std::env::temp_dir().join(format!(
        "moosedev-query-schema-regression-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let ontology_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ontologies");

    let mut state = AppState::bootstrap(&dir, &ontology_dir).expect("bootstrap app state");
    state.engine_config.llm_assist_level = LlmAssistLevel::Sensor;

    let class_iri = state.resolve_class("ArchitecturalDecision").unwrap();
    graph::record_instance(
        &state,
        &RecordInput {
            class_iri,
            class_local: "ArchitecturalDecision".to_string(),
            properties: vec![
                (
                    moose::RDFS_LABEL.to_string(),
                    "Keep project knowledge in the durable graph".to_string(),
                ),
                (state.capture.status.clone(), "accepted".to_string()),
            ],
        },
        "test-agent",
        Utc::now(),
    )
    .expect("record decision");

    let result = graph::query_with_llm_client(
        &state,
        &MetaIntentLlm,
        "fake-model",
        "What are the current architectural decisions for this project?",
    )
    .await
    .expect("query should run");

    assert!(
        !result
            .answer
            .contains("Schema query intent set but no SchemaQuerySpec"),
        "internal schema contract violation leaked to query answer:\n{}",
        result.answer
    );
    // Since MOOSE's controlled-English question rewrite, this question is read as a
    // list query before any intent classification, so it no longer reaches the
    // schema contract and the PureSymbolic retry in graph/query.rs does not fire.
    // The retry stays for any route that still raises the contract error; here the
    // query must simply run at the configured level without the leak above.
    assert!(
        result.trace.contains("assist level: Sensor"),
        "query should run at the configured assist level; trace:\n{}",
        result.trace
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn query_prompts_never_receive_proposed_or_rejected_incident_records() {
    let dir = std::env::temp_dir().join(format!(
        "moosedev-query-lifecycle-projection-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let ontology_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ontologies");
    let mut state = AppState::bootstrap(&dir, &ontology_dir).expect("bootstrap app state");
    state.engine_config.llm_assist_level = LlmAssistLevel::Sensor;

    let record = |kind: &str, title: &str, status: &str| {
        graph::record_instance(
            &state,
            &RecordInput {
                class_iri: state.resolve_class(kind).unwrap(),
                class_local: kind.to_string(),
                properties: vec![
                    (state.capture.title.clone(), title.to_string()),
                    (state.capture.status.clone(), status.to_string()),
                ],
            },
            "test-agent",
            Utc::now(),
        )
        .unwrap()
    };
    let component = record("SystemComponent", "Lifecycle projection target", "accepted");
    let proposed = record(
        "ArchitecturalDecision",
        "PROPOSED-SECRET-QUERY-TITLE",
        "proposed",
    );
    let rejected = record(
        "ArchitecturalDecision",
        "REJECTED-SECRET-QUERY-TITLE",
        "rejected",
    );
    graph::relate(&state, &proposed, "concerns", &component).unwrap();
    graph::relate(&state, &rejected, "concerns", &component).unwrap();

    let llm = RecordingListLlm::new();
    graph::query_with_llm_client(&state, &llm, "fake-model", "List the system components")
        .await
        .expect("query should run");

    let prompts = llm.prompts.lock().unwrap().join("\n");
    assert!(!prompts.contains("PROPOSED-SECRET-QUERY-TITLE"));
    assert!(!prompts.contains("REJECTED-SECRET-QUERY-TITLE"));
    assert!(!prompts.contains(&proposed));
    assert!(!prompts.contains(&rejected));

    let _ = std::fs::remove_dir_all(&dir);
}
