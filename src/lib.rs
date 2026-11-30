//! MOOSEDev library crate.
//!
//! Houses the MCP server surface, the durable knowledge-graph plumbing, and
//! ontology handling. The `moosedev` binary (`src/main.rs`) is a thin wrapper
//! that serves [`mcp::MooseDevServer`] over stdio. Keeping the logic in a lib
//! makes every module reachable from integration tests in `tests/`.

pub mod adrs;
pub mod alignment;
pub mod api;
mod artifacts;
pub mod canonical;
pub mod code;
pub mod constraints;
pub mod export;
pub mod graph;
pub mod graph_import;
pub mod init;
pub mod kg_merge;
pub mod lessons;
pub mod llm;
pub mod lsp;
pub mod mcp;
pub mod merge_driver;
pub mod merge_shacl;
pub mod ontology;
pub mod policy;
pub mod project;
pub mod provenance;
pub mod reasoning;
pub mod requirements;
pub mod runtime;
pub mod sparql;
pub mod stories;
pub mod validation;
pub mod vectors;
