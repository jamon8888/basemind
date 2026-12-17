//! Fjall-side cores for the CORE memory operations, shared by the local serve path and the daemon
//! dispatch path (DRY).
//!
//! These functions own the `memory_by_key` read-modify-write / range-scan logic and nothing else:
//! no LanceDB, no embedder, no MCP response shaping. Both callers — the local `run_memory_*` helpers
//! in [`super::memory`] and the daemon's `on_memory` dispatch — feed the same [`MemoryOp`] through
//! [`run_memory_op`] so the fjall behavior is identical whether the write happens in-process or in
//! the machine daemon.
//!
//! The put core is a bare read-then-write: it does NOT take a per-key lock. Serialization is the
//! caller's job — the local path holds `memory_put_lock`, and the daemon path is serialized by the
//! workspace pool's per-workspace store `Mutex` (one writer per workspace), which makes the RMW
//! atomic. That is why this module carries no synchronization of its own.

#![cfg(feature = "memory")]

use serde::{Deserialize, Serialize};

use crate::index::IndexDb;

use super::types_memory::{MemoryRecord, MemorySource, Provenance, VerifyState};

/// One memory entry as the cores yield it (and as it crosses the daemon wire): the durable record
/// fields, with `value` already preview-truncated for `List` results (never truncated for `Get`).
///
/// Defined here — rather than in `comms::memory_proto` — so the cores compile on a `memory`-only
/// build (no `comms`). `comms::memory_proto` re-exports this type so the wire protocol reuses the
/// exact same shape. Float-free, so `Eq` is derivable and the protocol enums keep their `Eq` bound.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireMemoryEntry {
    /// The memory key.
    pub key: String,
    /// The value (preview-truncated for `List`).
    pub value: String,
    /// The record's tags.
    pub tags: Vec<String>,
    /// Micros when the record was first created.
    pub created_at: i64,
    /// Micros of the last write.
    pub updated_at: i64,
    /// Micros when this fact became true.
    pub valid_at: i64,
    /// Micros when the fact was contradicted (`0` = still valid).
    pub invalid_at: i64,
    /// Where the fact came from, derived at read time from stored tags/provenance.
    pub source: Option<MemorySource>,
}

/// Maximum characters of a value surfaced in a `List` entry preview before it is truncated with an
/// ellipsis. Mirrors the constant the MCP `memory_list` tool used before the extraction.
pub(crate) const MEMORY_PREVIEW_CHARS: usize = 200;

/// Result of a `memory_put` core: timestamps, plus whether the content was already stored under a
/// different key (content-hash dedup). When deduplicated no new row is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PutOutcome {
    pub created_at: i64,
    pub updated_at: i64,
    pub deduplicated: bool,
    pub existing_key: Option<String>,
}

/// Content fingerprint for dedup: blake3 over `value` plus the sorted tag list, so tag order does
/// not matter. Per-namespace (scope + visibility + owner).
fn content_hash(value: &str, tags: &[String]) -> [u8; 32] {
    let mut sorted = tags.to_vec();
    sorted.sort();
    let mut material = Vec::with_capacity(value.len() + sorted.iter().map(|t| t.len() + 1).sum::<usize>());
    material.extend_from_slice(value.as_bytes());
    for tag in sorted {
        material.push(0);
        material.extend_from_slice(tag.as_bytes());
    }
    blake3::hash(&material).into()
}

/// Find another live key in this namespace with the same content hash.
fn find_duplicate(
    idx: &IndexDb,
    scope: &str,
    vis_byte: u8,
    owner: &str,
    key: &str,
    hash: &[u8; 32],
) -> Result<Option<String>, MemoryOpError> {
    use std::ops::Bound;

    use super::cursor::prefix_upper_bound;

    let ns_prefix = crate::index::keys::memory_by_key_ns_prefix(scope, vis_byte, owner);
    let lower: Bound<Vec<u8>> = Bound::Included(ns_prefix.clone());
    let upper_bound: Bound<Vec<u8>> = match prefix_upper_bound(&ns_prefix) {
        Some(bound) => Bound::Excluded(bound),
        None => Bound::Unbounded,
    };
    let mut duplicate = None;
    for guard in idx.memory_by_key.range::<Vec<u8>, _>((lower, upper_bound)) {
        let (raw_key, raw_val) = guard
            .into_inner()
            .map_err(|source| MemoryOpError::Fjall { op: "iter", source })?;
        let Some(other_key) = crate::index::keys::parse_memory_key_only(&raw_key) else {
            continue;
        };
        if other_key == key {
            continue;
        }
        let Ok(record): Result<MemoryRecord, _> = rmp_serde::from_slice(&raw_val) else {
            continue;
        };
        if &content_hash(&record.value, &record.tags) == hash {
            duplicate = Some(other_key.to_string());
            break;
        }
    }
    Ok(duplicate)
}

/// A fjall-side memory operation failed. Kept small and stringly so it maps cleanly to both an
/// [`McpError`](rmcp::ErrorData) on the local path and a `CommsResponse::Error` on the daemon path.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MemoryOpError {
    /// The read-write `memory_by_key` index was not available (should never happen daemon-side).
    /// Constructed only when the daemon resolves a workspace whose store has no index, so it is
    /// gated on the daemon build — under a `memory`-only (no-`comms`) build there is no daemon path
    /// and the variant would be dead.
    #[cfg(all(feature = "comms", any(unix, windows)))]
    #[error("memory_by_key index not available")]
    IndexUnavailable,
    /// A fjall get / insert / remove failed.
    #[error("fjall {op}: {source}")]
    Fjall {
        /// The fjall verb that failed (`get` / `insert` / `remove` / `iter`).
        op: &'static str,
        /// The underlying fjall error.
        source: fjall::Error,
    },
    /// Serializing a [`MemoryRecord`] to msgpack failed.
    #[error("serialize memory record: {0}")]
    Serialize(rmp_serde::encode::Error),
    /// Deserializing a stored [`MemoryRecord`] from msgpack failed.
    #[error("deserialize memory record: {0}")]
    Deserialize(rmp_serde::decode::Error),
}

impl From<MemoryOpError> for rmcp::ErrorData {
    fn from(error: MemoryOpError) -> Self {
        rmcp::ErrorData::internal_error(error.to_string(), None)
    }
}

/// Read the raw record for `(scope, vis_byte, owner, key)`, or `None` when absent / undecodable.
fn read_record(
    idx: &IndexDb,
    scope: &str,
    vis_byte: u8,
    owner: &str,
    key: &str,
) -> Result<Option<MemoryRecord>, MemoryOpError> {
    let raw_key = crate::index::keys::memory_by_key(scope, vis_byte, owner, key);
    let bytes = idx
        .memory_by_key
        .get(raw_key)
        .map_err(|source| MemoryOpError::Fjall { op: "get", source })?;
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    match rmp_serde::from_slice(&bytes) {
        Ok(record) => Ok(Some(record)),
        Err(e) => Err(MemoryOpError::Deserialize(e)),
    }
}

/// Serialize + insert `record` at `(scope, vis_byte, owner, key)`.
fn write_record(
    idx: &IndexDb,
    scope: &str,
    vis_byte: u8,
    owner: &str,
    key: &str,
    record: &MemoryRecord,
) -> Result<(), MemoryOpError> {
    let raw_key = crate::index::keys::memory_by_key(scope, vis_byte, owner, key);
    let bytes = rmp_serde::to_vec_named(record).map_err(MemoryOpError::Serialize)?;
    idx.memory_by_key
        .insert(raw_key, bytes)
        .map_err(|source| MemoryOpError::Fjall { op: "insert", source })
}

/// Remove the record at `(scope, vis_byte, owner, key)`; returns whether it existed.
fn remove_record(idx: &IndexDb, scope: &str, vis_byte: u8, owner: &str, key: &str) -> Result<bool, MemoryOpError> {
    let raw_key = crate::index::keys::memory_by_key(scope, vis_byte, owner, key);
    let existed = idx
        .memory_by_key
        .get(raw_key.as_slice())
        .map_err(|source| MemoryOpError::Fjall { op: "get", source })?
        .is_some();
    if existed {
        idx.memory_by_key
            .remove(raw_key)
            .map_err(|source| MemoryOpError::Fjall { op: "remove", source })?;
    }
    Ok(existed)
}

/// Micro-timestamp source shared with the LanceDB row stamping so both stores agree.
fn now_micros() -> i64 {
    crate::lance::now_micros()
}

/// Read-modify-write core for `memory_put`: preserve any prior `created_at`, stamp a fresh
/// `updated_at`, and write. No lock — the caller serializes same-key writes.
pub(crate) fn put_core(
    idx: &IndexDb,
    scope: &str,
    vis_byte: u8,
    owner: &str,
    key: &str,
    value: &str,
    tags: &[String],
) -> Result<PutOutcome, MemoryOpError> {
    let hash = content_hash(value, tags);
    if let Some(existing_key) = find_duplicate(idx, scope, vis_byte, owner, key, &hash)? {
        let record =
            read_record(idx, scope, vis_byte, owner, &existing_key)?.expect("duplicate key was just read by the scan");
        return Ok(PutOutcome {
            created_at: record.created_at,
            updated_at: record.updated_at,
            deduplicated: true,
            existing_key: Some(existing_key),
        });
    }

    let now = now_micros();
    let existing = read_record(idx, scope, vis_byte, owner, key)?;
    let created_at = existing.as_ref().map(|r| r.created_at).unwrap_or(now);

    // A different value contradicts the old fact. Invalidate it rather than overwriting it in
    // place: the old record moves to `memory_archive` with `invalid_at = now`, so history stays
    // queryable and the live key holds only the current fact.
    if let Some(old) = &existing {
        if old.value != value {
            let mut invalidated = old.clone();
            invalidated.invalid_at = now;
            let raw_key = crate::index::keys::memory_by_key(scope, vis_byte, owner, key);
            let bytes = rmp_serde::to_vec_named(&invalidated).map_err(MemoryOpError::Serialize)?;
            idx.memory_archive
                .insert(raw_key, bytes)
                .map_err(|source| MemoryOpError::Fjall { op: "insert", source })?;
        }
    }

    // Preserve the prior tags only when the value is unchanged.
    let tags_out = match existing.as_ref() {
        Some(old) if old.value == value => old.tags.clone(),
        _ => tags.to_vec(),
    };

    let record = MemoryRecord {
        value: value.to_string(),
        tags: tags_out,
        created_at,
        updated_at: now,
        provenance: Provenance::default(),
        verified: VerifyState::Unverified,
        last_verified: 0,
        importance: 0.0,
        valid_at: now,
        invalid_at: 0,
    };
    write_record(idx, scope, vis_byte, owner, key, &record)?;
    Ok(PutOutcome {
        created_at,
        updated_at: now,
        deduplicated: false,
        existing_key: None,
    })
}

/// Read core for `memory_get`: the full (untruncated) record as a wire entry, or `None`.
/// Invalidated records live in `memory_archive`; they are only returned when explicitly requested.
pub(crate) fn get_core(
    idx: &IndexDb,
    scope: &str,
    vis_byte: u8,
    owner: &str,
    key: &str,
    include_invalidated: bool,
) -> Result<Option<WireMemoryEntry>, MemoryOpError> {
    let record = match read_record(idx, scope, vis_byte, owner, key)? {
        Some(record) => Some(record),
        None if include_invalidated => {
            let raw_key = crate::index::keys::memory_by_key(scope, vis_byte, owner, key);
            let bytes = idx
                .memory_archive
                .get(raw_key.as_slice())
                .map_err(|source| MemoryOpError::Fjall { op: "get", source })?;
            bytes.and_then(|b| rmp_serde::from_slice(&b).ok())
        }
        None => None,
    };
    Ok(record.map(|r| {
        let source = Some(MemorySource::from_record(&r.tags, &r.provenance.files, r.importance));
        WireMemoryEntry {
            key: key.to_string(),
            value: r.value,
            tags: r.tags,
            created_at: r.created_at,
            updated_at: r.updated_at,
            valid_at: r.valid_at,
            invalid_at: r.invalid_at,
            source,
        }
    }))
}

/// Delete core for `memory_delete`: remove the record, reporting whether it existed.
pub(crate) fn delete_core(
    idx: &IndexDb,
    scope: &str,
    vis_byte: u8,
    owner: &str,
    key: &str,
) -> Result<bool, MemoryOpError> {
    remove_record(idx, scope, vis_byte, owner, key)
}

/// Truncate a value to [`MEMORY_PREVIEW_CHARS`] characters (never bytes), appending an ellipsis when
/// clipped. Char-boundary safe.
fn preview(value: &str) -> String {
    if value.len() > MEMORY_PREVIEW_CHARS {
        format!(
            "{}…",
            value
                .char_indices()
                .nth(MEMORY_PREVIEW_CHARS)
                .map(|(i, _)| &value[..i])
                .unwrap_or(value)
        )
    } else {
        value.to_string()
    }
}

/// Range-scan parameters for [`list_core`]. Bundled into one struct so the core stays under the
/// clippy argument-count cap and the two callers (local serve + daemon dispatch) construct it
/// identically.
pub(crate) struct ListQuery<'a> {
    /// Visibility byte resolved by the caller.
    pub vis_byte: u8,
    /// Owner segment (`""` for group).
    pub owner: &'a str,
    /// Key-prefix filter (`""` = no filter).
    pub key_prefix: &'a str,
    /// Optional exact-tag filter.
    pub tag: Option<&'a str>,
    /// Page size.
    pub limit: usize,
    /// Raw Fjall resume-key bytes from a previous page.
    pub cursor: Option<&'a [u8]>,
}

/// The result of a `List` core scan, mirroring the MCP `memory_list` response fields.
pub(crate) struct ListResult {
    /// The page of preview-truncated entries.
    pub entries: Vec<WireMemoryEntry>,
    /// Total matching records seen this scan.
    pub total: u32,
    /// Whether `total` exceeded `limit`.
    pub truncated: bool,
    /// Raw Fjall resume-key bytes for the next page, when more remain.
    pub next_cursor: Option<Vec<u8>>,
}

/// Range-scan core for `memory_list`: iterate the namespace, applying the key-prefix + tag filters,
/// truncating each surfaced value, and computing pagination. `query.cursor` is the raw last-seen key
/// bytes from a previous page; `next_cursor` is the raw last-emitted key bytes for the next page.
pub(crate) fn list_core(idx: &IndexDb, scope: &str, query: &ListQuery<'_>) -> Result<ListResult, MemoryOpError> {
    use std::ops::Bound;

    use super::cursor::prefix_upper_bound;

    let limit = query.limit;
    let ns_prefix = crate::index::keys::memory_by_key_ns_prefix(scope, query.vis_byte, query.owner);
    let upper = prefix_upper_bound(&ns_prefix);
    let lower: Bound<Vec<u8>> = match query.cursor {
        Some(k) => Bound::Excluded(k.to_vec()),
        None => Bound::Included(ns_prefix.clone()),
    };
    let upper_bound: Bound<Vec<u8>> = match upper {
        Some(b) => Bound::Excluded(b),
        None => Bound::Unbounded,
    };
    let scan_cap = limit.saturating_mul(8).max(2_000);
    let mut entries: Vec<WireMemoryEntry> = Vec::with_capacity(limit.min(64));
    let mut total: usize = 0;
    let mut last_emitted_key: Option<Vec<u8>> = None;
    let mut has_more = false;
    for guard in idx.memory_by_key.range::<Vec<u8>, _>((lower, upper_bound)) {
        let (raw_key, raw_val) = guard
            .into_inner()
            .map_err(|source| MemoryOpError::Fjall { op: "iter", source })?;
        let Some(key) = crate::index::keys::parse_memory_key_only(&raw_key) else {
            continue;
        };
        if !key.starts_with(query.key_prefix) {
            continue;
        }
        let Ok(record): Result<MemoryRecord, _> = rmp_serde::from_slice(&raw_val) else {
            continue;
        };
        if let Some(tag) = query.tag
            && !record.tags.iter().any(|t| t == tag)
        {
            continue;
        }
        total += 1;
        if entries.len() < limit {
            let source = Some(MemorySource::from_record(
                &record.tags,
                &record.provenance.files,
                record.importance,
            ));
            entries.push(WireMemoryEntry {
                key: key.to_string(),
                value: preview(&record.value),
                tags: record.tags,
                created_at: record.created_at,
                updated_at: record.updated_at,
                valid_at: record.valid_at,
                invalid_at: record.invalid_at,
                source,
            });
            last_emitted_key = Some(raw_key.to_vec());
        } else {
            has_more = true;
            if total > scan_cap {
                break;
            }
        }
    }
    let next_cursor = if has_more { last_emitted_key } else { None };
    Ok(ListResult {
        entries,
        total: total as u32,
        truncated: total > limit,
        next_cursor,
    })
}

/// Dispatch a wire [`MemoryOp`](crate::comms::memory_proto::MemoryOp) against a workspace's
/// read-write index, returning the wire outcome. This is the entry point the daemon calls; the local
/// serve path calls the per-op cores directly so it can interleave the LanceDB half without a second
/// match. Gated on `comms` because the wire enums live in `comms::memory_proto`.
#[cfg(all(feature = "comms", any(unix, windows)))]
pub(crate) fn run_memory_op(
    idx: &IndexDb,
    scope: &str,
    op: &crate::comms::memory_proto::MemoryOp,
) -> Result<crate::comms::memory_proto::MemoryOutcome, MemoryOpError> {
    use crate::comms::memory_proto::{MemoryOp, MemoryOutcome};

    match op {
        MemoryOp::Get {
            vis_byte,
            owner,
            key,
            include_invalidated,
        } => Ok(MemoryOutcome::Got(get_core(
            idx,
            scope,
            *vis_byte,
            owner,
            key,
            *include_invalidated,
        )?)),
        MemoryOp::Put {
            vis_byte,
            owner,
            key,
            value,
            tags,
        } => {
            let outcome = put_core(idx, scope, *vis_byte, owner, key, value, tags)?;
            Ok(MemoryOutcome::Put {
                created_at: outcome.created_at,
                updated_at: outcome.updated_at,
                deduplicated: outcome.deduplicated,
                existing_key: outcome.existing_key,
            })
        }
        MemoryOp::List {
            vis_byte,
            owner,
            prefix,
            tag,
            limit,
            cursor,
        } => {
            let result = list_core(
                idx,
                scope,
                &ListQuery {
                    vis_byte: *vis_byte,
                    owner,
                    key_prefix: prefix,
                    tag: tag.as_deref(),
                    limit: *limit as usize,
                    cursor: cursor.as_deref(),
                },
            )?;
            Ok(MemoryOutcome::Listed {
                entries: result.entries,
                total: result.total,
                truncated: result.truncated,
                next_cursor: result.next_cursor,
            })
        }
        MemoryOp::Delete { vis_byte, owner, key } => Ok(MemoryOutcome::Deleted {
            deleted: delete_core(idx, scope, *vis_byte, owner, key)?,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::content_hash;

    #[test]
    fn content_hash_is_tag_order_independent_and_value_sensitive() {
        let a = content_hash("docket 2024-123", &["legal".into(), "fr".into()]);
        let b = content_hash("docket 2024-123", &["fr".into(), "legal".into()]);
        let c = content_hash("docket 2024-124", &["legal".into(), "fr".into()]);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }
}
