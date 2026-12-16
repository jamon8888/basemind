//! The opt-in `memory_capture` tool: distil durable facts from session text into memory proposals.
//!
//! This is deliberately proposal-only: nothing becomes searchable memory until the operator
//! accepts it via `memory accept`. It reuses the existing checkpoint extractor and proposal
//! machinery — no new model, no network, no new store.

#![cfg(feature = "memory")]

use rmcp::ErrorData as McpError;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::tool;
use serde::{Deserialize, Serialize};
use rmcp::schemars;

use super::BasemindServer;
use super::helpers::json_result;
use super::lenient::Lenient;
use super::types_governance::ProposalRecord;

/// Input to `memory_capture`.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct CaptureParams {
    /// Session text (transcript chunk or concatenated tool output) to distil.
    pub text: String,
    /// Extract and count candidates without writing proposals.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub(crate) struct CaptureResponse {
    /// Number of candidate facts extracted.
    pub proposed: usize,
    /// True when nothing was written.
    pub dry_run: bool,
    /// True when the extractor found more decision lines than it emitted.
    pub truncated: bool,
}

fn opt_in_enabled() -> bool {
    std::env::var("BASEMIND_MEMORY_AUTOCAPTURE")
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
}

#[rmcp::tool_router(vis = "pub(super)", router = "tool_router_capture")]
impl BasemindServer {
    #[tool(
        title = "Capture durable memory from session text",
        description = "Opt-in distillation of durable decisions from a transcript chunk. Requires \\
        BASEMIND_MEMORY_AUTOCAPTURE=1. Produces proposals only — call `memory accept` to make any \\
        of them searchable. Use `dry_run: true` to preview the count without writing.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub(crate) async fn memory_capture(
        &self,
        Parameters(Lenient(p)): Parameters<Lenient<CaptureParams>>,
    ) -> Result<CallToolResult, McpError> {
        if !opt_in_enabled() {
            return Err(McpError::invalid_params(
                "memory_capture requires BASEMIND_MEMORY_AUTOCAPTURE=1 in the MCP host environment",
                None,
            ));
        }

        let checkpoint = crate::textcompress::checkpoint::extract_checkpoint(&p.text, Vec::new());
        let now = crate::lance::now_micros();
        let mut candidates = Vec::new();
        for decision in checkpoint.decisions.into_iter().take(3) {
            let digest = blake3::hash(decision.as_bytes());
            let id = format!("auto-{}", hex::encode(&digest.as_bytes()[..6]));
            candidates.push((
                id,
                ProposalRecord {
                    kind: crate::index::keys::PROPOSAL_KIND_MEMORY,
                    files: Vec::new(),
                    support: 1,
                    window: 1,
                    confidence: 0.5,
                    description: decision,
                    importance: 0.2,
                    created_at: now,
                },
            ));
        }
        let proposed = candidates.len();
        if !p.dry_run && !candidates.is_empty() {
            super::helpers_proposals::apply_mined_candidates(&self.state, candidates).await?;
        }
        json_result(&CaptureResponse {
            proposed,
            dry_run: p.dry_run,
            truncated: checkpoint.decisions_truncated || proposed == 3,
        })
    }
}
