//! Document-search cursor helpers and metadata filtering.

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;

use super::super::helpers::{elapsed_us, format_response};
use super::super::types::{DocumentSearchHit, SearchDocumentsParams, SearchDocumentsResponse};
use super::ServerState;
use super::{
    basemind_exact, basemind_lexical, basemind_phrase, docs_search_cache_get, docs_search_cache_put, embed_query,
    facets_to_wire, lance_store, lance_store_lexical, lexical_hit_to_document_hit,
};

pub(super) const MAX_DOCUMENT_CURSOR_OFFSET: u64 = 10_000;

pub(super) fn document_query_fingerprint(
    params: &SearchDocumentsParams,
    scope: &str,
    lexical_only: bool,
    max_relaxations: u32,
    reranker_enabled: bool,
    reranker_top_k: usize,
    reranker_model: Option<&str>,
) -> u64 {
    let max_relaxations = max_relaxations.to_string();
    let reranker_top_k = reranker_top_k.to_string();
    let max_tokens = params.max_tokens.unwrap_or_default().to_string();
    let fields = [
        scope,
        if lexical_only { "lexical" } else { "vector" },
        max_relaxations.as_str(),
        if reranker_enabled {
            "reranker-on"
        } else {
            "reranker-off"
        },
        reranker_top_k.as_str(),
        params.query.as_str(),
        if params.mime_type.is_some() {
            "mime-set"
        } else {
            "mime-unset"
        },
        params.mime_type.as_deref().unwrap_or_default(),
        params.entity_category.as_deref().unwrap_or_default(),
        params.keywords_contains.as_deref().unwrap_or_default(),
        reranker_model.unwrap_or_default(),
        max_tokens.as_str(),
    ];
    let mut material = Vec::new();
    for field in fields {
        material.extend_from_slice(&(field.len() as u64).to_le_bytes());
        material.extend_from_slice(field.as_bytes());
    }
    let digest = blake3::hash(&material);
    u64::from_le_bytes(digest.as_bytes()[..8].try_into().expect("blake3 digest has 8 bytes"))
}

pub(super) fn document_cursor_offset(
    cursor: Option<&crate::mcp::cursor::Cursor>,
    generation: u64,
    query_fingerprint: u64,
) -> Result<(usize, bool), McpError> {
    let Some(cursor) = cursor else {
        return Ok((0, false));
    };
    let (offset, cursor_generation, cursor_fingerprint) = cursor.decode_documents()?;
    if cursor_generation != generation || cursor_fingerprint != query_fingerprint {
        return Ok((0, true));
    }
    if offset > MAX_DOCUMENT_CURSOR_OFFSET {
        return Err(McpError::invalid_params(
            format!("document cursor offset exceeds {MAX_DOCUMENT_CURSOR_OFFSET}"),
            None,
        ));
    }
    Ok((offset as usize, false))
}

/// Apply parent-document facet filters to the retrieved hits before reranking.
pub(super) async fn attach_doc_metadata(
    _state: &ServerState,
    hits: &mut Vec<DocumentSearchHit>,
    entity_category: Option<&str>,
    keywords_contains: Option<&str>,
) -> Result<(), McpError> {
    let cat_needle = entity_category.map(str::to_lowercase);
    let kw_needle = keywords_contains.map(str::to_lowercase);
    hits.retain_mut(|hit| {
        if let Some(needle) = cat_needle.as_deref()
            && !hit.entities.iter().any(|e| e.category.to_lowercase().contains(needle))
        {
            return false;
        }
        if let Some(needle) = kw_needle.as_deref()
            && !hit.keywords.iter().any(|k| k.text.to_lowercase().contains(needle))
        {
            return false;
        }
        true
    });
    Ok(())
}

/// Pick the ingestion scope to search: the caller's if they named one, else this repo's.
///
/// Documents are partitioned by ingestion scope, and the lanes do not agree on one: the scanner
/// writes under the repo scope while `web_scrape` / `web_crawl` write under `web:<host>`. Reading
/// only `state.shared.scope`, with no way to ask for another, made every scraped page permanently
/// invisible — the write landed, LanceDB grew on disk, and the query filtered it out and returned
/// an empty, error-free, 14 ms answer.
#[cfg(feature = "documents")]
fn resolve_doc_scope(requested: Option<&str>, repo_scope: &str) -> String {
    requested.unwrap_or(repo_scope).to_string()
}

#[cfg(feature = "documents")]
pub(crate) async fn run_search_documents(
    state: &ServerState,
    params: SearchDocumentsParams,
) -> Result<CallToolResult, McpError> {
    let __body = std::time::Instant::now();
    // An explicit Mcp preset override always means a compiled-in preset;
    // otherwise the workspace `custom_model` (if any) wins over the default.
    let explicit_preset = params.overrides.reranker_preset.clone();
    let (output_format, reranker_enabled, _reranker_preset, reranker_top_k) = if params.overrides.any() {
        let mut effective = (*state.shared.config).clone();
        crate::config::layered::apply_documents_overrides(
            &mut effective,
            &params.overrides,
            crate::config::ConfigSource::Mcp,
            None,
        );
        let r = &effective.documents.reranker;
        (effective.documents.output.format, r.enabled, r.preset.clone(), r.top_k)
    } else {
        let r = &state.shared.config.documents.reranker;
        (
            state.shared.config.documents.output.format,
            r.enabled,
            r.preset.clone(),
            r.top_k,
        )
    };

    let limit = params.limit.unwrap_or(10).min(100) as usize;
    let scope = resolve_doc_scope(params.scope.as_deref(), &state.shared.scope);
    let facet_filter = crate::lance::DocumentFacetFilter {
        doc_type: crate::extract::doc::facets::doc_type(params.doc_type.as_deref()),
        section: crate::extract::doc::facets::section(params.section.as_deref()),
        jurisdiction: crate::extract::doc::facets::jurisdiction(params.jurisdiction.as_deref()),
        doc_date: crate::extract::doc::facets::doc_date(params.doc_date.as_deref()),
    };
    let facet_sql = {
        let mut clauses = Vec::new();
        for (column, value) in [
            ("doc_type", facet_filter.doc_type.as_deref()),
            ("section", facet_filter.section.as_deref()),
            ("jurisdiction", facet_filter.jurisdiction.as_deref()),
            ("doc_date", facet_filter.doc_date.as_deref()),
        ] {
            if let Some(value) = value {
                clauses.push(format!(
                    "({column} IS NULL OR {column} = '{}')",
                    crate::lance::escape_sql_literal(value)
                ));
            }
        }
        clauses.join(" AND ")
    };

    // With `embed = false` there are no vectors, so the vector lane cannot run at all — and
    // reaching for it would embed the query and download a model to answer a question that does
    // not need one. The lexical lane is not a fallback here; on a lexical-only store it is the only
    // lane, and it answers through a store opened without an embedder.
    let lexical_only = !state.shared.config.documents.embed;
    let has_metadata_filters = params.entity_category.is_some() || params.keywords_contains.is_some();
    let candidate_limit = if has_metadata_filters {
        limit.saturating_mul(8).clamp(limit, 1_000)
    } else {
        limit
    };
    let reranker_model = if reranker_enabled {
        match state
            .shared
            .config
            .documents
            .reranker
            .resolve_model(explicit_preset.as_deref())
        {
            crate::config::ResolvedRerankerModel::Preset { name } => Some(format!("preset:{name}")),
            crate::config::ResolvedRerankerModel::Custom { model_id, model_file } => {
                Some(format!("custom:{model_id}:{model_file}"))
            }
        }
    } else {
        None
    };
    let query_fingerprint = document_query_fingerprint(
        &params,
        &scope,
        lexical_only,
        state.shared.config.documents.fusion.max_relaxations,
        reranker_enabled,
        reranker_top_k,
        reranker_model.as_deref(),
    );

    // Resolve the per-call format override before consulting the memo, so a replay answers in
    // the caller's encoding rather than the encoding of the call that first filled the entry.
    let effective_format = match params.format.as_deref().map(str::trim) {
        Some(f) if f.eq_ignore_ascii_case("toon") => crate::config::OutputFormat::Toon,
        Some(f) if f.eq_ignore_ascii_case("json") => crate::config::OutputFormat::Json,
        _ => output_format,
    };

    // `document_query_fingerprint` does not cover the facet filters or the cursor, so they are
    // part of the key here. Per-call overrides can change knobs it also does not cover, so
    // overridden calls are never replayed.
    let cache_key = (!params.overrides.any()).then(|| {
        format!(
            "{}|{}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
            scope,
            state.shared.cache_generation.load(std::sync::atomic::Ordering::Relaxed),
            query_fingerprint,
            params.limit,
            params.cursor,
            params.doc_type,
            params.section,
            params.jurisdiction,
            params.doc_date,
        )
    });
    if let Some(key) = cache_key.as_ref()
        && let Some(mut cached) = docs_search_cache_get(key)
    {
        cached.elapsed_us = elapsed_us(__body);
        return format_response(&cached, effective_format);
    }

    let (mut hits, cursor_generation, cursor_offset, raw_page_len, has_more, cursor_invalidated) = if lexical_only {
        let max_relaxations = state.shared.config.documents.fusion.max_relaxations;
        let lance = lance_store_lexical(state).await?;
        let query = params.query.clone();
        let scope_for_lane = scope.clone();
        let facet_sql_for_lane = facet_sql.clone();
        let mime_for_lane = params.mime_type.clone();
        let generation = lance.document_generation();
        let (offset, invalidated) = document_cursor_offset(params.cursor.as_ref(), generation, query_fingerprint)?;
        let fetch_limit = offset
            .checked_add(candidate_limit)
            .and_then(|value| value.checked_add(1))
            .ok_or_else(|| McpError::invalid_params("document cursor offset is too large", None))?;
        let hits_raw = tokio::task::spawn_blocking(move || {
            if invalidated {
                return Ok(Vec::new());
            }
            let mut predicate = format!("scope = '{}'", crate::lance::escape_sql_literal(&scope_for_lane));
            if let Some(mime) = mime_for_lane.as_deref() {
                predicate.push_str(" AND mime_type = '");
                predicate.push_str(&crate::lance::escape_sql_literal(mime));
                predicate.push('\'');
            }
            if !facet_sql_for_lane.is_empty() {
                predicate.push_str(" AND ");
                predicate.push_str(&facet_sql_for_lane);
            }
            let phrases = crate::lance::fts::quoted_phrases(&query);
            let terms: Vec<String> = query.replace('"', " ").split_whitespace().map(str::to_string).collect();
            let mut merged = Vec::new();
            let mut seen = std::collections::HashSet::new();
            if let Some(candidate) = crate::lance::fts::exact_candidate(&query) {
                match basemind_exact(&lance, &candidate, &predicate, fetch_limit) {
                    Ok(hits) => {
                        for hit in hits {
                            if !crate::extract::doc::citations::extract_citations(&hit.cites, 64)
                                .iter()
                                .any(|cite| cite.eq_ignore_ascii_case(&candidate))
                            {
                                continue;
                            }
                            if seen.insert((hit.path.clone(), hit.chunk_idx)) {
                                merged.push(hit);
                            }
                            if merged.len() >= fetch_limit {
                                break;
                            }
                        }
                    }
                    Err(error) => tracing::warn!(?error, "exact citation lane failed; continuing"),
                }
            }
            for phrase in phrases {
                if merged.len() >= fetch_limit {
                    break;
                }
                match basemind_phrase(&lance, &phrase, &predicate, fetch_limit) {
                    Ok(hits) => {
                        for hit in hits {
                            if seen.insert((hit.path.clone(), hit.chunk_idx)) {
                                merged.push(hit);
                            }
                            if merged.len() >= fetch_limit {
                                break;
                            }
                        }
                    }
                    Err(error) => tracing::warn!(?error, "phrase lane failed; continuing"),
                }
            }
            if !terms.is_empty() && merged.len() < fetch_limit {
                for hit in basemind_lexical(&lance, &terms, &predicate, fetch_limit, max_relaxations)? {
                    if seen.insert((hit.path.clone(), hit.chunk_idx)) {
                        merged.push(hit);
                    }
                }
            }
            merged.truncate(fetch_limit);
            Ok::<Vec<crate::lance::fts::LexicalHit>, anyhow::Error>(merged)
        })
        .await
        .map_err(|e| McpError::internal_error(format!("spawn_blocking: {e}"), None))?
        .map_err(|e| McpError::internal_error(format!("lexical search: {e}"), None))?;
        let has_more = hits_raw.len() > offset.saturating_add(candidate_limit);
        let hits: Vec<DocumentSearchHit> = hits_raw
            .into_iter()
            .skip(offset)
            .take(candidate_limit)
            // No meaning for a lexical hit: FTS returns a relevance score, not a distance.
            .map(|h| lexical_hit_to_document_hit(h, 0.0))
            .collect();
        let raw_page_len = hits.len();
        (
            hits,
            generation,
            offset as u64 + raw_page_len as u64,
            raw_page_len,
            has_more,
            invalidated,
        )
    } else {
        let embedding = embed_query(state, &params.query).await?;
        let lance = lance_store(state).await?;
        let mime = params.mime_type.clone();
        let scope_for_lane = scope.clone();
        let query = params.query.clone();
        let facet_filter_for_lane = facet_filter.clone();
        let generation = lance.document_generation();
        let (offset, invalidated) = document_cursor_offset(params.cursor.as_ref(), generation, query_fingerprint)?;
        let fetch_limit = offset
            .checked_add(candidate_limit)
            .and_then(|value| value.checked_add(1))
            .ok_or_else(|| McpError::invalid_params("document cursor offset is too large", None))?;
        let hits_raw = tokio::task::spawn_blocking(move || {
            if invalidated {
                return Ok(Vec::new());
            }
            let mut predicate = format!("scope = '{}'", crate::lance::escape_sql_literal(&scope_for_lane));
            if let Some(mime) = mime.as_deref() {
                predicate.push_str(" AND mime_type = '");
                predicate.push_str(&crate::lance::escape_sql_literal(mime));
                predicate.push('\'');
            }
            if !facet_sql.is_empty() {
                predicate.push_str(" AND ");
                predicate.push_str(&facet_sql);
            }
            let mut merged = Vec::with_capacity(fetch_limit);
            let mut seen = std::collections::HashSet::new();
            if let Some(candidate) = crate::lance::fts::exact_candidate(&query) {
                match basemind_exact(&lance, &candidate, &predicate, fetch_limit) {
                    Ok(hits) => {
                        for hit in hits {
                            if !crate::extract::doc::citations::extract_citations(&hit.cites, 64)
                                .iter()
                                .any(|cite| cite.eq_ignore_ascii_case(&candidate))
                            {
                                continue;
                            }
                            if seen.insert((hit.path.clone(), hit.chunk_idx)) {
                                merged.push(lexical_hit_to_document_hit(hit, 0.0));
                            }
                            if merged.len() >= fetch_limit {
                                break;
                            }
                        }
                    }
                    Err(error) => tracing::warn!(?error, "exact citation lane failed; continuing"),
                }
            }
            for phrase in crate::lance::fts::quoted_phrases(&query) {
                if merged.len() >= fetch_limit {
                    break;
                }
                match basemind_phrase(&lance, &phrase, &predicate, fetch_limit) {
                    Ok(hits) => {
                        for hit in hits {
                            if seen.insert((hit.path.clone(), hit.chunk_idx)) {
                                merged.push(lexical_hit_to_document_hit(hit, 0.0));
                            }
                            if merged.len() >= fetch_limit {
                                break;
                            }
                        }
                    }
                    Err(error) => tracing::warn!(?error, "phrase lane failed; continuing"),
                }
            }
            if merged.len() < fetch_limit {
                for hit in lance.search_documents_filtered(
                    &scope_for_lane,
                    embedding,
                    fetch_limit,
                    mime.as_deref(),
                    Some(&facet_filter_for_lane),
                )? {
                    if seen.insert((hit.path.clone(), hit.chunk_idx)) {
                        let (keywords, entities, summary) = facets_to_wire(hit.facets.clone());
                        merged.push(DocumentSearchHit {
                            path: hit.path,
                            chunk_idx: hit.chunk_idx,
                            text: hit.text,
                            mime_type: hit.mime_type,
                            byte_start: hit.byte_start,
                            byte_end: hit.byte_end,
                            distance: hit.distance,
                            matched_lanes: vec!["vector".to_string()],
                            retrieval_mode: "vector".to_string(),
                            citation: None,
                            rerank_score: None,
                            keywords,
                            entities,
                            summary,
                        });
                    }
                    if merged.len() >= fetch_limit {
                        break;
                    }
                }
            }
            merged.truncate(fetch_limit);
            Ok::<Vec<DocumentSearchHit>, anyhow::Error>(merged)
        })
        .await
        .map_err(|e| McpError::internal_error(format!("spawn_blocking: {e}"), None))?
        .map_err(|e| McpError::internal_error(format!("search_documents: {e}"), None))?;
        let has_more = hits_raw.len() > offset.saturating_add(candidate_limit);
        let hits: Vec<DocumentSearchHit> = hits_raw.into_iter().skip(offset).take(candidate_limit).collect();
        let raw_page_len = hits.len();
        (
            hits,
            generation,
            offset as u64 + raw_page_len as u64,
            raw_page_len,
            has_more,
            invalidated,
        )
    };

    attach_doc_metadata(
        state,
        &mut hits,
        params.entity_category.as_deref(),
        params.keywords_contains.as_deref(),
    )
    .await?;

    if reranker_enabled && !hits.is_empty() {
        let cfg = &state.shared.config.documents.reranker;
        let krz_model = match cfg.resolve_model(explicit_preset.as_deref()) {
            crate::config::ResolvedRerankerModel::Preset { name } => {
                if xberg::get_reranker_preset(&name).is_none() {
                    return Err(McpError::invalid_params(
                        format!("unknown reranker preset: {name:?}"),
                        None,
                    ));
                }
                xberg::core::config::RerankerModelType::Preset { name }
            }
            crate::config::ResolvedRerankerModel::Custom { model_id, model_file } => {
                xberg::core::config::RerankerModelType::Custom {
                    model_id,
                    model_file: Some(model_file),
                    additional_files: Vec::new(),
                    max_length: None,
                    head: xberg::core::config::RerankerHead::CrossEncoder,
                }
            }
        };
        let krz_config = xberg::core::config::RerankerConfig {
            model: krz_model,
            top_k: Some(reranker_top_k),
            ..Default::default()
        };
        let documents: Vec<String> = hits.iter().map(|h| h.text.clone()).collect();
        let reranked = xberg::rerank_async(params.query.clone(), documents, &krz_config)
            .await
            .map_err(|e| {
                let msg = e.to_string();
                let kind = if msg.contains("download") || msg.contains("HuggingFace") || msg.contains("model") {
                    "rerank model load"
                } else {
                    "rerank inference"
                };
                McpError::internal_error(format!("{kind}: {msg}"), None)
            })?;
        let original_hits = std::mem::take(&mut hits);
        hits = reranked
            .into_iter()
            .map(|r| {
                original_hits
                    .get(r.index)
                    .cloned()
                    .map(|mut hit| {
                        hit.rerank_score = Some(r.score);
                        hit
                    })
                    .ok_or_else(|| {
                        McpError::internal_error(
                            format!(
                                "reranker returned out-of-range index {} (got {} hits)",
                                r.index,
                                original_hits.len()
                            ),
                            None,
                        )
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
    }

    hits.truncate(limit);

    let budget = super::super::budget::apply_budget(hits, params.max_tokens);
    let budgeted = budget.budgeted;
    let budget_kept_len = budget.items.len();
    let page_start = cursor_offset.saturating_sub(raw_page_len as u64);
    let next_offset = if budgeted {
        page_start.saturating_add(budget_kept_len as u64)
    } else {
        cursor_offset
    };
    let next_cursor = if !cursor_invalidated && (has_more || budgeted) && next_offset <= MAX_DOCUMENT_CURSOR_OFFSET {
        Some(crate::mcp::cursor::Cursor::encode_documents(
            next_offset,
            cursor_generation,
            query_fingerprint,
        ))
    } else {
        None
    };
    let response = SearchDocumentsResponse {
        query: params.query,
        budgeted,
        hits: budget.items,
        next_cursor,
        cursor_invalidated,
        elapsed_us: elapsed_us(__body),
    };
    if let Some(key) = cache_key {
        docs_search_cache_put(key, &response);
    }
    format_response(&response, effective_format)
}

#[cfg(all(test, feature = "crawl"))]
mod scope_tests {
    use super::resolve_doc_scope;
    use crate::web::ingest::default_scope;

    #[test]
    fn defaults_to_the_repo_scope_when_the_caller_names_none() {
        assert_eq!(resolve_doc_scope(None, "repo-abc123"), "repo-abc123");
    }

    #[test]
    fn a_scraped_page_is_reachable_only_by_naming_its_web_scope() {
        let url = crate::url::Url::parse("https://example.com/page").unwrap();
        let write_scope = default_scope(&url);
        assert_eq!(write_scope, "web:example.com");

        let repo_scope = "repo-abc123";
        assert_ne!(resolve_doc_scope(None, repo_scope), write_scope);

        assert_eq!(resolve_doc_scope(Some(&write_scope), repo_scope), write_scope);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::cursor::Cursor;

    fn params() -> SearchDocumentsParams {
        SearchDocumentsParams {
            query: "alpha".to_string(),
            limit: Some(10),
            max_tokens: None,
            format: None,
            mime_type: None,
            doc_type: None,
            section: None,
            jurisdiction: None,
            doc_date: None,
            scope: Some("repo".to_string()),
            entity_category: None,
            keywords_contains: None,
            cursor: None,
            overrides: Default::default(),
        }
    }

    #[test]
    fn cursor_generation_and_query_mismatch_invalidates() {
        let params = params();
        let fingerprint = document_query_fingerprint(&params, "repo", false, 0, false, 0, None);
        let cursor = Cursor::encode_documents(10, 4, fingerprint);
        assert_eq!(
            document_cursor_offset(Some(&cursor), 4, fingerprint).unwrap(),
            (10, false)
        );
        assert_eq!(
            document_cursor_offset(Some(&cursor), 5, fingerprint).unwrap(),
            (0, true)
        );
        assert_eq!(
            document_cursor_offset(Some(&cursor), 4, fingerprint.wrapping_add(1)).unwrap(),
            (0, true)
        );
        let oversized = Cursor::encode_documents(MAX_DOCUMENT_CURSOR_OFFSET + 1, 4, fingerprint);
        assert!(document_cursor_offset(Some(&oversized), 4, fingerprint).is_err());
        let mut newline_params = params;
        newline_params.query = "alpha\nrepo".to_string();
        let first = document_query_fingerprint(&newline_params, "repo", false, 0, false, 0, None);
        let mut shifted = newline_params;
        shifted.query = "alpha".to_string();
        shifted.mime_type = Some("repo\n".to_string());
        let second = document_query_fingerprint(&shifted, "repo", false, 0, false, 0, None);
        assert_ne!(first, second);
    }
}
