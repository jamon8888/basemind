//! `basemind docs search` — the CLI half of the first-class document-search surface.
//!
//! Mirrors the MCP `docs_search` tool one-to-one: builds [`SearchDocumentsParams`],
//! calls the same `BasemindServer::docs_search` method an MCP client dispatches, and
//! renders the returned `CallToolResult`. No retrieval logic lives here.
//!
//! `basemind memory documents` stays as a compatibility alias of the same tool.

use std::io::Write;

use anyhow::Result;
use clap::Subcommand;

use crate::mcp::BasemindServer;
use crate::mcp::cursor::Cursor;
use crate::mcp::params::{Lenient, Parameters, SearchDocumentsParams};

use super::render::{Emit, WireFormat, emit, wire};
use super::run_tool;

#[derive(Subcommand, Debug)]
pub enum DocsCmd {
    /// Search indexed documents (PDF, Office, HTML, email, OCR, markdown, JSON/YAML/…).
    Search {
        query: String,
        /// Maximum number of hits (the tool applies its own cap).
        #[arg(long)]
        limit: Option<u32>,
        /// Exact MIME type filter, e.g. `application/pdf`.
        #[arg(long)]
        mime_type: Option<String>,
        /// Curated document type facet (`pleading`, `contract`, `memo`, …).
        #[arg(long)]
        doc_type: Option<String>,
        /// Section facet derived from a heading breadcrumb.
        #[arg(long)]
        section: Option<String>,
        /// Jurisdiction facet.
        #[arg(long)]
        jurisdiction: Option<String>,
        /// ISO-8601 document date facet (`YYYY-MM-DD`).
        #[arg(long)]
        doc_date: Option<String>,
        /// Ingestion scope. Defaults to this repo's; scraped pages live under `web:<host>`.
        #[arg(long)]
        scope: Option<String>,
        /// Case-insensitive substring match against the NER entity category.
        #[arg(long, alias = "entity")]
        entity_category: Option<String>,
        /// Case-insensitive substring match against an extracted keyword.
        #[arg(long, alias = "keywords")]
        keywords_contains: Option<String>,
        /// Resume token from a previous page's `next_cursor`.
        #[arg(long)]
        cursor: Option<String>,
        /// Token budget for the returned hits; overflow is dropped and flagged `budgeted`.
        #[arg(long)]
        max_tokens: Option<u32>,
        /// Response encoding: `json` (default) or `toon` (compact tabular).
        #[arg(long, value_enum)]
        format: Option<WireFormat>,
    },
}

pub async fn run(server: &BasemindServer, cmd: DocsCmd, opts: &Emit, out: &mut impl Write) -> Result<()> {
    let p = match cmd {
        DocsCmd::Search {
            query,
            limit,
            mime_type,
            doc_type,
            section,
            jurisdiction,
            doc_date,
            scope,
            entity_category,
            keywords_contains,
            cursor,
            max_tokens,
            format,
        } => SearchDocumentsParams {
            query,
            limit,
            max_tokens,
            format: wire(format),
            mime_type,
            doc_type,
            section,
            jurisdiction,
            doc_date,
            scope,
            entity_category,
            keywords_contains,
            cursor: cursor.map(Cursor),
            overrides: Default::default(),
        },
    };

    let key = "docs_search";
    let r = run_tool(key, server.docs_search(Parameters(Lenient(p))).await)?;
    emit(key, &r, opts, out)
}
