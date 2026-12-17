//! Helper bodies for the 6 memory + document-search MCP tools.

#[cfg(feature = "documents")]
use std::num::NonZeroUsize;
use std::sync::Arc;
#[cfg(feature = "documents")]
use std::sync::{Mutex, OnceLock};

use rmcp::ErrorData as McpError;
#[cfg(any(feature = "memory", feature = "documents"))]
use rmcp::model::CallToolResult;

use super::ServerState;
#[cfg(any(feature = "memory", feature = "documents"))]
use super::helpers::elapsed_us;
#[cfg(feature = "memory")]
use super::helpers::json_result;
#[cfg(feature = "documents")]
use super::types::{DocumentSearchHit, SearchDocumentsResponse};
#[cfg(feature = "memory")]
use super::types_memory::{
    MemoryDeleteParams, MemoryDeleteResponse, MemoryEntry, MemoryGetParams, MemoryListParams, MemoryListResponse,
    MemoryPutParams, MemoryPutResponse, MemorySearchHit, MemorySearchParams, MemorySearchResponse, Visibility,
};
#[cfg(feature = "documents")]
use crate::extract::doc::{DocEntity, DocKeyword, DocSummary};
#[cfg(feature = "documents")]
use lru::LruCache;

/// Ranked-list memo for `docs_search`. Upstream v0.34 keeps a query's ranked list for two
/// minutes so a page or a repeated call skips retrieval and the cross-encoder reranker. We use
/// a bounded LRU (16 entries / 4 MiB) keyed on the query fingerprint plus the document-index
/// generation and cursor; `cache_generation` is bumped by rescan, so stale pages cannot be served.
/// No workspace state is touched: this is a pure read-stack memo, shared process-wide.
#[cfg(feature = "documents")]
const DOCS_SEARCH_CACHE_CAPACITY: usize = 16;
#[cfg(feature = "documents")]
const DOCS_SEARCH_CACHE_BYTES: usize = 4 * 1024 * 1024;

#[cfg(feature = "documents")]
struct CachedDocsSearch {
    response: SearchDocumentsResponse,
    bytes: usize,
}

#[cfg(feature = "documents")]
struct DocsSearchMemo {
    entries: LruCache<String, CachedDocsSearch>,
    bytes: usize,
}

#[cfg(feature = "documents")]
static DOCS_SEARCH_MEMO: OnceLock<Mutex<DocsSearchMemo>> = OnceLock::new();

#[cfg(feature = "documents")]
fn docs_search_memo() -> &'static Mutex<DocsSearchMemo> {
    DOCS_SEARCH_MEMO.get_or_init(|| {
        Mutex::new(DocsSearchMemo {
            entries: LruCache::new(NonZeroUsize::new(DOCS_SEARCH_CACHE_CAPACITY).expect("nonzero cache capacity")),
            bytes: 0,
        })
    })
}

/// A cached response, cloned cheaply (hits are small strings). The caller rewrites `elapsed_us`
/// so a cache hit does not claim the original retrieval latency.
#[cfg(feature = "documents")]
fn docs_search_cache_get(key: &str) -> Option<SearchDocumentsResponse> {
    let mut memo = docs_search_memo()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    memo.entries.get(key).map(|entry| entry.response.clone())
}

#[cfg(feature = "documents")]
fn docs_search_cache_put(key: String, response: &SearchDocumentsResponse) {
    let bytes = response
        .hits
        .iter()
        .map(|hit| hit.path.len() + hit.text.len() + 256)
        .sum::<usize>()
        + 256;
    if bytes > DOCS_SEARCH_CACHE_BYTES {
        return;
    }
    let mut memo = docs_search_memo()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(older) = memo.entries.put(
        key,
        CachedDocsSearch {
            response: response.clone(),
            bytes,
        },
    ) {
        memo.bytes = memo.bytes.saturating_sub(older.bytes);
    }
    memo.bytes = memo.bytes.saturating_add(bytes);
    while memo.bytes > DOCS_SEARCH_CACHE_BYTES {
        match memo.entries.pop_lru() {
            Some((_, evicted)) => memo.bytes = memo.bytes.saturating_sub(evicted.bytes),
            None => break,
        }
    }
}

#[cfg(all(test, feature = "documents"))]
mod docs_search_cache_tests {
    use super::*;

    fn response(query: &str, elapsed: u64) -> SearchDocumentsResponse {
        SearchDocumentsResponse {
            query: query.to_string(),
            budgeted: false,
            hits: Vec::new(),
            next_cursor: None,
            cursor_invalidated: false,
            elapsed_us: elapsed,
        }
    }

    #[test]
    fn replays_a_stored_response_and_stays_bounded() {
        let key = "test|scope|0|fingerprint|None".to_string();
        docs_search_cache_put(key.clone(), &response("docket 2024-123", 100));
        let replayed = docs_search_cache_get(&key).expect("cached response");
        assert_eq!(replayed.query, "docket 2024-123");
        assert_eq!(replayed.elapsed_us, 100);

        for i in 0..20 {
            docs_search_cache_put(format!("key-{i}"), &response(&format!("q-{i}"), i));
        }
        let memo = docs_search_memo()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(memo.entries.len() <= DOCS_SEARCH_CACHE_CAPACITY);
        assert!(memo.bytes <= DOCS_SEARCH_CACHE_BYTES);
    }
}

#[cfg(feature = "intelligence")]
pub(super) async fn embed_query(state: &ServerState, text: &str) -> Result<Vec<f32>, McpError> {
    embed_query_shared(&state.shared, text).await
}

/// Embed one query text through the workspace's shared embedder (lazy-loaded once).
#[cfg(feature = "intelligence")]
pub(super) async fn embed_query_shared(
    shared: &crate::mcp::shared_state::SharedReadStack,
    text: &str,
) -> Result<Vec<f32>, McpError> {
    let preset = shared.config.documents.embedding_preset.clone();
    let max_embed_threads = shared
        .config
        .resources
        .effective_embed_threads(shared.config.documents.embed_max_threads);
    let embed_batch_size = shared.config.resources.embed_batch_size;
    let provider = shared.config.resources.onnx_provider;
    let embedder = shared
        .embedder
        .get_or_try_init(|| async {
            crate::embeddings::SharedEmbedder::load_with_provider(
                &preset,
                max_embed_threads,
                embed_batch_size,
                provider,
            )
            .map(Arc::new)
            .map_err(|e| format!("load embedder: {e}"))
        })
        .await
        .map_err(|e| McpError::internal_error(e.clone(), None))?;
    let embedder = Arc::clone(embedder);
    let text = text.to_string();
    tokio::task::spawn_blocking(move || embedder.embed(&text))
        .await
        .map_err(|e| McpError::internal_error(format!("spawn_blocking: {e}"), None))?
        .map_err(|e| McpError::internal_error(format!("embed: {e}"), None))
}

#[cfg(any(feature = "memory", feature = "documents", feature = "code-search"))]
pub(super) async fn lance_store(state: &ServerState) -> Result<Arc<crate::lance::LanceStore>, McpError> {
    let preset = state.shared.config.documents.embedding_preset.clone();
    let max_embed_threads = state
        .shared
        .config
        .resources
        .effective_embed_threads(state.shared.config.documents.embed_max_threads);
    let embed_batch_size = state.shared.config.resources.embed_batch_size;
    let provider = state.shared.config.resources.onnx_provider;
    state
        .shared
        .lance
        .get_or_try_init(|| async {
            let embedder = state
                .shared
                .embedder
                .get_or_try_init(|| async {
                    crate::embeddings::SharedEmbedder::load_with_provider(
                        &preset,
                        max_embed_threads,
                        embed_batch_size,
                        provider,
                    )
                    .map(Arc::new)
                    .map_err(|e| format!("load embedder: {e}"))
                })
                .await
                .map_err(|e| format!("embedder init: {e}"))?;
            let dim = embedder.dim();
            let model = embedder.model().to_string();
            let lance_dir = state
                .shared
                .store
                .read()
                .await
                .basemind_dir
                .join(crate::store::LANCE_DIR);
            let model_for_open = model.clone();
            tokio::task::spawn_blocking(move || crate::lance::LanceStore::open(&lance_dir, dim, &model_for_open))
                .await
                .map_err(|e| format!("lance open join: {e}"))?
                .map(Arc::new)
                .map_err(|e| format!("open LanceStore: {e}"))
        })
        .await
        .cloned()
        .map_err(|e| McpError::internal_error(e.clone(), None))
}

/// The Lance store opened **without** constructing an embedder.
///
/// [`lance_store`] eagerly loads the ONNX embedder (`SharedEmbedder::load`) and derives the store's
/// dimension from it, so every caller pays for a model download even when it only wants to read
/// rows. For the lexical lane that is the whole cost of the query and none of the benefit: the
/// answer does not depend on a vector.
///
/// The dimension is resolved from the configured preset by name instead
/// ([`crate::scanner_docs::preset_dim`]), which is the same lookup the scanner uses. It refuses to
/// guess for an unknown preset, so an unresolvable preset errors here exactly as it would during a
/// scan — rather than opening a store at a wrong dimension and triggering a wipe.
///
/// Shares the same `state.shared.lance` cache as [`lance_store`], so the two paths cannot open the
/// directory at different dimensions: whichever runs first wins, and a mismatch is caught by
/// `LanceStore::open`'s `wipe_on_mismatch` rather than producing two stores.
#[cfg(feature = "documents")]
pub(super) async fn lance_store_lexical(state: &ServerState) -> Result<Arc<crate::lance::LanceStore>, McpError> {
    let preset = state.shared.config.documents.embedding_preset.clone();
    let dim = crate::scanner_docs::preset_dim(&preset)
        .map_err(|e| McpError::internal_error(format!("resolve embedding preset '{preset}': {e}"), None))?;
    state
        .shared
        .lance
        .get_or_try_init(|| async {
            let lance_dir = state
                .shared
                .store
                .read()
                .await
                .basemind_dir
                .join(crate::store::LANCE_DIR);
            let model_for_open = preset.clone();
            tokio::task::spawn_blocking(move || crate::lance::LanceStore::open(&lance_dir, dim, &model_for_open))
                .await
                .map_err(|e| format!("lance open join: {e}"))?
                .map(Arc::new)
                .map_err(|e| format!("open LanceStore: {e}"))
        })
        .await
        .cloned()
        .map_err(|e| McpError::internal_error(e.clone(), None))
}

/// Run the lexical lane on the `spawn_blocking` thread.
///
/// Named rather than inlined because that closure must be `'static`; building the term list and
/// the scope predicate inside it keeps the borrowed config out of the captured environment.
#[cfg(feature = "documents")]
fn basemind_lexical(
    lance: &crate::lance::LanceStore,
    terms: &[String],
    predicate: &str,
    limit: usize,
    max_relaxations: u32,
) -> anyhow::Result<Vec<crate::lance::fts::LexicalHit>> {
    crate::lance::fts::search_relaxed_on(lance, terms, predicate, limit, max_relaxations)
}

#[cfg(feature = "documents")]
fn basemind_phrase(
    lance: &crate::lance::LanceStore,
    phrase: &str,
    predicate: &str,
    limit: usize,
) -> anyhow::Result<Vec<crate::lance::fts::LexicalHit>> {
    crate::lance::fts::search_phrase_on(lance, phrase, predicate, limit)
}

#[cfg(feature = "documents")]
fn basemind_exact(
    lance: &crate::lance::LanceStore,
    term: &str,
    predicate: &str,
    limit: usize,
) -> anyhow::Result<Vec<crate::lance::fts::LexicalHit>> {
    crate::lance::fts::search_exact_on(lance, term, predicate, limit)
}

#[cfg(feature = "documents")]
fn facets_to_wire(facets: crate::lance::DocumentFacets) -> (Vec<DocKeyword>, Vec<DocEntity>, Option<DocSummary>) {
    let keywords = facets
        .keywords
        .unwrap_or_default()
        .into_iter()
        .map(|text| DocKeyword {
            text,
            score: 0.0,
            algorithm: "stored".to_string(),
        })
        .collect();
    let entities = facets
        .entities
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entity| {
            let (category, text) = entity.split_once(':')?;
            Some(DocEntity {
                category: category.to_string(),
                text: text.to_string(),
                start: 0,
                end: text.len() as u32,
                confidence: None,
            })
        })
        .collect();
    let summary = facets.summary.map(|text| DocSummary {
        text,
        // Lance stores the normalized summary text; the current document
        // pipeline only persists extractive summaries, so preserve the wire
        // contract expected by existing clients.
        strategy: "extractive".to_string(),
        token_count: None,
    });
    (keywords, entities, summary)
}

#[cfg(feature = "documents")]
fn lexical_hit_to_document_hit(hit: crate::lance::fts::LexicalHit, distance: f32) -> DocumentSearchHit {
    let (keywords, entities, summary) = facets_to_wire(hit.facets);
    DocumentSearchHit {
        path: hit.path,
        chunk_idx: hit.chunk_idx,
        text: hit.text,
        mime_type: hit.mime_type,
        byte_start: hit.byte_start,
        byte_end: hit.byte_end,
        distance,
        matched_lanes: vec!["lexical".to_string()],
        retrieval_mode: "lexical".to_string(),
        citation: hit.cites.lines().next().map(str::to_string),
        rerank_score: None,
        keywords,
        entities,
        summary,
    }
}

/// Push `memory_put` concurrency docs anchor.
/// `memory_put` is a read-modify-write across two stores (Fjall + LanceDB).
/// Without serialization, two concurrent puts for the same key both read "no
/// existing record" and stamp different `created_at` values, and their two-phase
/// (Fjall, then async Lance) writes can interleave so the stores disagree.
///
/// We serialize per key — unrelated keys still write in parallel — by handing
/// out a per-key `tokio::sync::Mutex` from a process-global registry. The
/// registry itself is guarded by a short-lived `std::sync::Mutex` (held only to
/// clone an `Arc`, never across an `.await`).
///
/// The registry is an `LruCache` bounded at [`MEMORY_PUT_LOCK_CAP`] so it cannot
/// grow without limit as distinct `(scope, key)` pairs are written over the
/// process lifetime. The cap is generous enough that realistic key counts never
/// evict. Eviction is safe for correctness: any task already holding the `Arc`
/// keeps its mutex alive after the entry is dropped from the cache. The single
/// rare-eviction caveat is that if a key's lock is evicted while one put holds
/// it and a *second* put for the same key arrives, the second put mints a fresh
/// mutex and the two no longer serialize — a window only reachable when more
/// than [`MEMORY_PUT_LOCK_CAP`] distinct keys are written between two racing
/// puts on the same key.
#[cfg(feature = "memory")]
const MEMORY_PUT_LOCK_CAP: std::num::NonZeroUsize = std::num::NonZeroUsize::new(4096).unwrap();

#[cfg(feature = "memory")]
type MemoryPutLockKey = (String, u8, String, String);

#[cfg(feature = "memory")]
type MemoryPutLockRegistry = std::sync::Mutex<lru::LruCache<MemoryPutLockKey, Arc<tokio::sync::Mutex<()>>>>;

#[cfg(feature = "memory")]
fn memory_put_lock(scope: &str, vis_byte: u8, owner: &str, key: &str) -> Arc<tokio::sync::Mutex<()>> {
    use std::sync::OnceLock;
    static LOCKS: OnceLock<MemoryPutLockRegistry> = OnceLock::new();
    let registry = LOCKS.get_or_init(|| std::sync::Mutex::new(lru::LruCache::new(MEMORY_PUT_LOCK_CAP)));
    let mut guard = registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let registry_key = (scope.to_string(), vis_byte, owner.to_string(), key.to_string());
    Arc::clone(guard.get_or_insert(registry_key, || Arc::new(tokio::sync::Mutex::new(()))))
}

/// String form of a [`Visibility`] for the LanceDB `visibility` column. Matches the serde
/// `rename_all = "lowercase"` discriminants so the column reads back as the same enum.
#[cfg(feature = "memory")]
fn lance_visibility(visibility: Visibility) -> &'static str {
    match visibility {
        Visibility::Group => "group",
        Visibility::Individual => "individual",
    }
}

/// Resolve the `(vis_byte, owner)` namespace coordinates for a memory call.
///
/// `group` → `owner = ""` (shared tier, today's behavior). `individual` → `owner` is the
/// server's resolved `agent_id`, which was validated through `AgentId` at boot and is
/// therefore NUL-free — safe to embed in the length-prefixed Fjall key segment.
#[cfg(feature = "memory")]
fn namespace(state: &ServerState, visibility: Visibility) -> (u8, &str) {
    let owner: &str = match visibility {
        Visibility::Individual => &state.agent_id,
        Visibility::Group => "",
    };
    (visibility.vis_byte(), owner)
}

#[cfg(feature = "memory")]
pub(super) async fn run_memory_put(state: &ServerState, params: MemoryPutParams) -> Result<CallToolResult, McpError> {
    let (vis_byte, owner) = namespace(state, params.visibility);
    let tags = params.tags.clone().unwrap_or_default();

    let outcome = memory_put_fjall(state, vis_byte, owner, &params.key, &params.value, &tags).await?;
    let created_at = outcome.created_at;
    let updated_at = outcome.updated_at;
    let deduplicated = outcome.deduplicated;
    let existing_key = outcome.existing_key;

    // A duplicate already has a LanceDB row under the existing key; writing another one would
    // create two vectors for the same fact.
    if params.embed && !deduplicated {
        let embedding = embed_query(state, &params.value).await?;
        let lance = lance_store(state).await?;
        let row = crate::lance::MemoryRow {
            scope: state.shared.scope.clone(),
            key: params.key.clone(),
            value: params.value.clone(),
            tags,
            visibility: lance_visibility(params.visibility).to_string(),
            agent_id: owner.to_string(),
            embedding,
            created_at,
            updated_at,
        };
        let lance_clone = Arc::clone(&lance);
        tokio::task::spawn_blocking(move || lance_clone.upsert_memory(row))
            .await
            .map_err(|e| McpError::internal_error(format!("spawn_blocking: {e}"), None))?
            .map_err(|e| McpError::internal_error(format!("upsert_memory: {e}"), None))?;
    }
    json_result(&MemoryPutResponse {
        key: params.key,
        created_at,
        updated_at,
        deduplicated,
        existing_key,
    })
}

/// Run the fjall half of `memory_put`, returning the resolved `(created_at, updated_at)`.
///
/// `daemon_writer` builds a [`MemoryOp::Put`] and forwards it (the daemon serializes same-workspace
/// writes, so the RMW is atomic without a per-key lock). Every other build takes the per-key
/// [`memory_put_lock`] and calls [`put_core`](super::memory_ops::put_core) against the local index.
#[cfg(feature = "memory")]
async fn memory_put_fjall(
    state: &ServerState,
    vis_byte: u8,
    owner: &str,
    key: &str,
    value: &str,
    tags: &[String],
) -> Result<super::memory_ops::PutOutcome, McpError> {
    #[cfg(all(feature = "comms", any(unix, windows)))]
    if state.shared.daemon_writer {
        use crate::comms::memory_proto::{MemoryOp, MemoryOutcome};

        let op = MemoryOp::Put {
            vis_byte,
            owner: owner.to_string(),
            key: key.to_string(),
            value: value.to_string(),
            tags: tags.to_vec(),
        };
        let outcome = super::helpers_comms::dispatch_memory_op(state, op).await?;
        return match outcome {
            MemoryOutcome::Put {
                created_at,
                updated_at,
                deduplicated,
                existing_key,
            } => Ok(super::memory_ops::PutOutcome {
                created_at,
                updated_at,
                deduplicated,
                existing_key,
            }),
            other => Err(McpError::internal_error(
                format!("memory_put: unexpected daemon outcome {other:?}"),
                None,
            )),
        };
    }

    let key_lock = memory_put_lock(&state.shared.scope, vis_byte, owner, key);
    let _put_guard = key_lock.lock().await;
    let store = state.shared.store.read().await;
    let idx = store
        .index_db
        .as_ref()
        .ok_or_else(|| McpError::internal_error("memory_by_key index not available", None))?;
    Ok(super::memory_ops::put_core(
        idx,
        &state.shared.scope,
        vis_byte,
        owner,
        key,
        value,
        tags,
    )?)
}

#[cfg(feature = "memory")]
pub(super) async fn run_memory_get(state: &ServerState, params: MemoryGetParams) -> Result<CallToolResult, McpError> {
    let (vis_byte, owner) = namespace(state, params.visibility);

    #[cfg(all(feature = "comms", any(unix, windows)))]
    if state.shared.daemon_writer {
        use crate::comms::memory_proto::{MemoryOp, MemoryOutcome};

        let op = MemoryOp::Get {
            vis_byte,
            owner: owner.to_string(),
            key: params.key.clone(),
            include_invalidated: params.include_invalidated,
        };
        let outcome = super::helpers_comms::dispatch_memory_op(state, op).await?;
        let entry = match outcome {
            MemoryOutcome::Got(entry) => entry.map(wire_to_entry),
            other => {
                return Err(McpError::internal_error(
                    format!("memory_get: unexpected daemon outcome {other:?}"),
                    None,
                ));
            }
        };
        return json_result(&entry);
    }

    let store = state.shared.store.read().await;
    let idx = store
        .index_db
        .as_ref()
        .ok_or_else(|| McpError::internal_error("memory_by_key index not available", None))?;
    let entry: Option<MemoryEntry> = super::memory_ops::get_core(
        idx,
        &state.shared.scope,
        vis_byte,
        owner,
        &params.key,
        params.include_invalidated,
    )?
    .map(wire_to_entry);
    json_result(&entry)
}

/// Map a wire memory entry onto the MCP [`MemoryEntry`] response shape.
#[cfg(feature = "memory")]
fn wire_to_entry(w: super::memory_ops::WireMemoryEntry) -> MemoryEntry {
    MemoryEntry {
        key: w.key,
        value: w.value,
        tags: w.tags,
        created_at: w.created_at,
        updated_at: w.updated_at,
        valid_at: w.valid_at,
        invalid_at: w.invalid_at,
        source: w.source,
    }
}

#[cfg(feature = "memory")]
pub(super) async fn run_memory_list(state: &ServerState, params: MemoryListParams) -> Result<CallToolResult, McpError> {
    use super::cursor::Cursor;

    let __body = std::time::Instant::now();
    let limit = params
        .limit
        .unwrap_or(super::helpers::SEARCH_LIMIT_DEFAULT)
        .min(super::helpers::SEARCH_LIMIT_MAX) as usize;
    let (vis_byte, owner) = namespace(state, params.visibility);
    let key_prefix_filter = params.prefix.clone().unwrap_or_default();
    let cursor_bytes = params.cursor.as_ref().map(|c| c.decode_fjall()).transpose()?;

    #[cfg(all(feature = "comms", any(unix, windows)))]
    if state.shared.daemon_writer {
        use crate::comms::memory_proto::{MemoryOp, MemoryOutcome};

        let op = MemoryOp::List {
            vis_byte,
            owner: owner.to_string(),
            prefix: key_prefix_filter,
            tag: params.tag.clone(),
            limit: limit as u32,
            cursor: cursor_bytes,
        };
        let outcome = super::helpers_comms::dispatch_memory_op(state, op).await?;
        return match outcome {
            MemoryOutcome::Listed {
                entries,
                total,
                truncated,
                next_cursor,
            } => json_result(&MemoryListResponse {
                total: total as usize,
                truncated,
                entries: entries.into_iter().map(wire_to_entry).collect(),
                next_cursor: next_cursor.as_deref().map(Cursor::encode_fjall),
                elapsed_us: elapsed_us(__body),
            }),
            other => Err(McpError::internal_error(
                format!("memory_list: unexpected daemon outcome {other:?}"),
                None,
            )),
        };
    }

    let store = state.shared.store.read().await;
    let idx = store
        .index_db
        .as_ref()
        .ok_or_else(|| McpError::internal_error("memory_by_key index not available", None))?;
    let result = super::memory_ops::list_core(
        idx,
        &state.shared.scope,
        &super::memory_ops::ListQuery {
            vis_byte,
            owner,
            key_prefix: &key_prefix_filter,
            tag: params.tag.as_deref(),
            limit,
            cursor: cursor_bytes.as_deref(),
        },
    )?;
    json_result(&MemoryListResponse {
        total: result.total as usize,
        truncated: result.truncated,
        entries: result.entries.into_iter().map(wire_to_entry).collect(),
        next_cursor: result.next_cursor.as_deref().map(Cursor::encode_fjall),
        elapsed_us: elapsed_us(__body),
    })
}

#[cfg(feature = "memory")]
pub(super) async fn run_memory_search(
    state: &ServerState,
    params: MemorySearchParams,
) -> Result<CallToolResult, McpError> {
    let __body = std::time::Instant::now();
    let limit = params.limit.unwrap_or(10).min(100) as usize;
    if limit == 0 {
        return Err(McpError::invalid_params(
            "document search limit must be greater than zero",
            None,
        ));
    }
    let (_, owner) = namespace(state, params.visibility);
    let visibility = lance_visibility(params.visibility).to_string();
    let agent_id = owner.to_string();
    let embedding = embed_query(state, &params.query).await?;
    let lance = lance_store(state).await?;
    let scope = state.shared.scope.clone();
    let tag = params.tag.clone();
    let hits_raw = tokio::task::spawn_blocking(move || {
        lance.search_memory(&scope, &visibility, &agent_id, embedding, limit, tag.as_deref())
    })
    .await
    .map_err(|e| McpError::internal_error(format!("spawn_blocking: {e}"), None))?
    .map_err(|e| McpError::internal_error(format!("search_memory: {e}"), None))?;
    let hits = hits_raw
        .into_iter()
        .map(|h| MemorySearchHit {
            key: h.key,
            value: h.value,
            source: Some(super::types_memory::MemorySource::from_tags(&h.tags)),
            tags: h.tags,
            distance: h.distance,
        })
        .collect();
    json_result(&MemorySearchResponse {
        query: params.query,
        hits,
        elapsed_us: elapsed_us(__body),
    })
}

#[cfg(feature = "memory")]
pub(super) async fn run_memory_delete(
    state: &ServerState,
    params: MemoryDeleteParams,
) -> Result<CallToolResult, McpError> {
    let (vis_byte, owner) = namespace(state, params.visibility);
    let deleted_fjall = memory_delete_fjall(state, vis_byte, owner, &params.key).await?;
    if let Some(lance) = state.shared.lance.get() {
        let lance = Arc::clone(lance);
        let scope = state.shared.scope.clone();
        let key = params.key.clone();
        let visibility = lance_visibility(params.visibility).to_string();
        let agent_id = owner.to_string();
        match tokio::task::spawn_blocking(move || lance.delete_memory(&scope, &visibility, &agent_id, &key)).await {
            Ok(Ok(_rows_deleted)) => {}
            Ok(Err(error)) => {
                tracing::warn!(
                    key = %params.key,
                    ?error,
                    "lance delete_memory failed; embedding may be stale relative to Fjall"
                );
            }
            Err(join_error) => {
                tracing::warn!(
                    key = %params.key,
                    ?join_error,
                    "lance delete_memory task panicked; embedding may be stale relative to Fjall"
                );
            }
        }
    }
    json_result(&MemoryDeleteResponse { deleted: deleted_fjall })
}

/// Run the fjall half of `memory_delete`, returning whether a record existed.
///
/// `daemon_writer` forwards a [`MemoryOp::Delete`]; every other build calls
/// [`delete_core`](super::memory_ops::delete_core) against the local index.
#[cfg(feature = "memory")]
async fn memory_delete_fjall(state: &ServerState, vis_byte: u8, owner: &str, key: &str) -> Result<bool, McpError> {
    #[cfg(all(feature = "comms", any(unix, windows)))]
    if state.shared.daemon_writer {
        use crate::comms::memory_proto::{MemoryOp, MemoryOutcome};

        let op = MemoryOp::Delete {
            vis_byte,
            owner: owner.to_string(),
            key: key.to_string(),
        };
        let outcome = super::helpers_comms::dispatch_memory_op(state, op).await?;
        return match outcome {
            MemoryOutcome::Deleted { deleted } => Ok(deleted),
            other => Err(McpError::internal_error(
                format!("memory_delete: unexpected daemon outcome {other:?}"),
                None,
            )),
        };
    }

    let store = state.shared.store.read().await;
    let idx = store
        .index_db
        .as_ref()
        .ok_or_else(|| McpError::internal_error("memory_by_key index not available", None))?;
    Ok(super::memory_ops::delete_core(
        idx,
        &state.shared.scope,
        vis_byte,
        owner,
        key,
    )?)
}

#[path = "memory_documents.rs"]
#[cfg(feature = "documents")]
mod document_helpers;
#[cfg(feature = "documents")]
pub(super) use document_helpers::run_search_documents;
