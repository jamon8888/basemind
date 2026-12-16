//! The `docs_search` domain tool shim for `BasemindServer`.
//!
//! A thin wrapper over [`super::memory::run_search_documents`]: the first-class
//! document-search tool. The retrieval itself (multi-lane exact/keyword/facet/vector,
//! RRF fusion, rerank, paging) stays in `memory.rs`; this file only owns the MCP
//! registration so agents can call document search directly instead of going through
//! the `memory` tool's `documents` mode.
//!
//! Registered only with `--features documents`. The CLI `basemind docs search` calls
//! this same method, so the two surfaces cannot drift.

use rmcp::ErrorData as McpError;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::tool;
use serde_json::Value;

use super::BasemindServer;
use super::helpers::record_call;
use super::lenient::Lenient;
use super::types::SearchDocumentsParams;

#[rmcp::tool_router(vis = "pub(super)", router = "tool_router_documents")]
impl BasemindServer {
    #[tool(
        title = "Document search",
        description = "Search the indexed documents of this repository — PDFs, Office files, \
        HTML, email, OCR'd images, markdown, config and data files (JSON/YAML/TOML/XML/CSV), which \
        the code map does not hold. `query` is required. Results are ranked chunks with path and \
        byte range, so read the matching chunk instead of opening the whole file. `mime_type` filters \
        exactly; `entity_category` / `keywords_contains` filter by NER category / extracted keyword; \
        `doc_type`, `section`, `jurisdiction` and `doc_date` filter by document facet. `scope` picks \
        the ingestion scope — pages ingested by the `web` tool live under `web:<host>` and are \
        invisible without it. `limit` caps hits, `max_tokens` budgets them and flags `budgeted`, \
        `cursor` pages through the ranked list, and `format:\"toon\"` returns compact tabular rows. \
        Requires --features documents.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub(crate) async fn docs_search(
        &self,
        Parameters(Lenient(p)): Parameters<Lenient<SearchDocumentsParams>>,
    ) -> Result<CallToolResult, McpError> {
        let started = std::time::Instant::now();
        let key = "docs_search";
        let params_json = serde_json::to_value(&p).unwrap_or(Value::Null);
        let result: Result<CallToolResult, McpError> = super::memory::run_search_documents(&self.state, p).await;
        record_call(&self.state, key, &params_json, started, &result);
        result
    }
}
