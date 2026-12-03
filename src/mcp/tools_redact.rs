//! The `redact_text` domain tool — redacts arbitrary text through the same
//! xberg pipeline as document extraction.
//!
//! Flow: obtain content (inline `text`, or `file_path` extracted by xberg —
//! any format incl. images via OCR) → snapshot the original content →
//! `redact_capturing_rehydration_map` (rewrites the document and captures the
//! token map) → return `{redacted_text, rehydration_map, detections}` so the
//! caller can store the map and send redacted text onward.

use std::collections::HashMap;
use std::time::Instant;

use rmcp::ErrorData as McpError;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{schemars, tool};
use serde::{Deserialize, Serialize};

use super::BasemindServer;
use super::DEFAULT_NER_TIME_BUDGET_SECS;
use super::helpers::record_call;
use super::tools_redact_timeout::{extract_file_with_deadline, file_extraction_timeout};
use crate::config::{RedactionConfig, RedactionCustomPattern, RedactionCustomTerm, RedactionStrategy};
use crate::extract::doc::ocr_fallback::{
    dictionary_filter_warnings_from_extraction, plain_text_ocr_fallback_config, preserve_dictionary_filter_warnings,
    preserve_original_ocr_text,
};
use xberg::text::redaction;
use xberg::{ExtractInput, ExtractedDocument};

#[path = "redact_legal_fr.rs"]
mod redact_legal_fr;
#[path = "tools_redact_filters.rs"]
mod tools_redact_filters;
use self::redact_legal_fr::should_skip_legal_fr_v2_ner_span_with_categories;
use self::tools_redact_filters::{
    is_false_positive_pattern as is_legal_fr_false_positive_pattern, overlapping_replacement_tokens,
    rebuild_redacted_text, valid_fr_nir_patterns,
};
/// Resolve the OCR languages for redaction: use the per-call override if provided and non-empty,
/// otherwise fall back to the configured default OCR languages.
fn resolve_ocr_languages(override_langs: Option<Vec<String>>, default_langs: &[String]) -> Vec<String> {
    override_langs
        .filter(|langs| !langs.is_empty())
        .unwrap_or_else(|| default_langs.to_vec())
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct RedactTextParams {
    /// Text to redact. Mutually exclusive with `file_path`.
    #[serde(default)]
    pub text: String,
    /// File to extract and redact instead of `text` — any format xberg
    /// supports (PDF, Office, HTML, email, images via OCR). Filesystem path.
    #[serde(default)]
    pub file_path: Option<String>,
    /// PII categories to redact (for example `email`, `phone`). Empty = all
    /// categories supported by the engine.
    #[serde(default)]
    pub categories: Vec<String>,
    /// Redaction strategy: `token-replace` (default, reversible), `mask`,
    /// `hash`, or `drop`.
    #[serde(default)]
    pub strategy: Option<String>,
    /// Custom literal terms to redact. Each entry is `["label", "value"]`.
    #[serde(default)]
    pub custom_terms: Vec<Vec<String>>,
    /// Custom regex patterns to redact. Each entry is `["label", "regex"]`.
    #[serde(default)]
    pub custom_patterns: Vec<Vec<String>>,
    /// Case dictionary: each entry is `["value", "code_name"]`.
    ///
    /// The value is the one that must not reach the agent — the real name of a party, the
    /// name of the project, an address — and the code name is what stands in for it. Each
    /// value is replaced by its code name in the redacted text, whether the detection engine
    /// found it or not; and a code name the engine did redact on its own is put back. The
    /// rehydration map is left untouched, so the caller keeps a reversible record.
    #[serde(default)]
    pub pseudonyms: Vec<Vec<String>>,
    /// Local directory holding GLiNER2 artifacts (`model.safetensors`,
    /// `tokenizer.json`, `encoder_config/config.json`). When set, NER labels
    /// every entry in `GLI_NER2_PII_LABELS` plus `AI_ACT_NER_LABELS` for
    /// redaction; a missing or unloadable model degrades to pattern-only
    /// redaction instead of failing.
    #[serde(default)]
    pub ner_model_dir: Option<String>,
    /// Named, versioned NER label profile. `full@1` preserves the historical
    /// label set; `legal-fr@1` is the original French legal profile and
    /// `legal-fr@2` adds named private places plus document dates. The resolved
    /// profile and ordered labels are returned in the response so callers can
    /// reproduce coverage and latency measurements.
    #[serde(default)]
    pub ner_profile: Option<String>,
    /// Fail with an error when NER did not run (no `ner_model_dir`, model
    /// missing or unloadable, inference error, build without `ner-candle`)
    /// instead of degrading to pattern-only redaction. For callers that must
    /// not release text whose names, companies or places went undetected.
    #[serde(default)]
    pub require_ner: bool,
    /// Soft wall-clock budget for NER, capped at 3600 seconds. Includes model setup and planning;
    /// an active inference window is allowed to finish. Defaults to 600 seconds; zero is invalid.
    #[serde(default)]
    pub ner_time_budget_secs: Option<u64>,
    /// Tesseract language packs to use for OCR (ISO 639-3 codes like `"fra"`, `"eng"`).
    /// Overrides the `[documents.ocr] languages` config when set. Only used when
    /// `file_path` points to an image or scanned PDF.
    #[serde(default)]
    pub ocr_languages: Option<Vec<String>>,
}
#[rmcp::tool_router(vis = "pub(super)", router = "tool_router_redact_text")]
impl BasemindServer {
    #[tool(
        title = "Redact text",
        description = "Redact arbitrary text (inline `text`, or a document `file_path` extracted by xberg — PDF/Office/HTML/images via OCR). Returns redacted_text, rehydration_map (token to original), detections (category, start, end, text; start/end are UTF-8 byte offsets into the text as sent for inline text, or into the extracted text for a file_path), `nir_patterns_truncated` (true when the bounded French NIR pass hit its candidate or pattern caps before the text was fully scanned, so additional identifiers may be missing; callers must inspect it before trusting the output as complete), the resolved named/versioned `ner_profile` and `ner_ran` (false when NER did not run and only pattern redaction applied; set require_ner to fail instead). Set `ner_time_budget_secs` to override the 600-second soft NER wall-clock budget (maximum 3600 seconds; zero is invalid). The timer includes model setup, planning and inference, and an active inference window is allowed to finish. When NER runs it windows internally (#71) and reports planned and completed window counts, the largest window size and truncation status. A truncated run reports `ner_truncation_reason`, including `ner_budget_exceeded` when timing estimates exceed the budget. `require_ner` fails on truncation.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub(crate) async fn redact_text(
        &self,
        Parameters(p): Parameters<RedactTextParams>,
        _peer: rmcp::Peer<rmcp::RoleServer>,
        _meta: rmcp::model::RequestMetaObject,
    ) -> Result<CallToolResult, McpError> {
        let started = std::time::Instant::now();
        if p.text.len() > MAX_BYTES {
            let result: Result<CallToolResult, McpError> = Err(oversized_err(p.text.len()));
            record_call(&self.state, "redact_text", &serde_json::Value::Null, started, &result);
            return result;
        }
        let params_json = serde_json::to_value(&p).unwrap_or(serde_json::Value::Null);
        let ocr_languages = resolve_ocr_languages(
            p.ocr_languages.clone(),
            &self.state.shared.config.documents.ocr.languages,
        );
        let result = run_redact(p, &ocr_languages).await;
        record_call(&self.state, "redact_text", &params_json, started, &result);
        result
    }
}
impl BasemindServer {
    pub(crate) async fn redact_text_cli(&self, p: RedactTextParams) -> Result<CallToolResult, McpError> {
        let started = std::time::Instant::now();
        let params_json = serde_json::to_value(&p).unwrap_or(serde_json::Value::Null);
        let ocr_languages = resolve_ocr_languages(
            p.ocr_languages.clone(),
            &self.state.shared.config.documents.ocr.languages,
        );
        let result = run_redact(p, &ocr_languages).await;
        record_call(&self.state, "redact_text", &params_json, started, &result);
        result
    }
}

const MAX_NER_TIME_BUDGET_SECS: u64 = 60 * 60;
const MAX_BYTES: usize = 1 << 20; // 1 MiB
/// Raw `file_path` input cap, checked before extraction. MAX_BYTES bounds only
/// the extracted text; without this, a huge file reaches xberg's PDF/image/OCR
/// work before the post-extraction check can reject it.
const MAX_FILE_BYTES: u64 = 64 << 20; // 64 MiB
/// Case-dictionary bounds. Every entry is compiled into a `Regex` and swept over
/// the whole (up to MAX_BYTES) document, so an unbounded entry count or an
/// unbounded value length would make a single call an unbounded CPU sink.
/// Fail the call outright — a value the caller meant to hide must never be
/// partially handled.
const MAX_PSEUDONYM_ENTRIES: usize = 64;
const MAX_PSEUDONYM_VALUE_CHARS: usize = 512;
fn oversized_err(len: usize) -> McpError {
    McpError::internal_error(
        format!("redact_text input too large: {len} bytes (max {MAX_BYTES})"),
        None,
    )
}
/// Where the text to redact comes from.
enum Source {
    /// A file xberg extracts (any format).
    File(Box<ExtractInput>),
    /// Text the caller sent. It is used as is: xberg's plain-text extractor
    /// trims every paragraph, collapses blank-line runs, turns CRLF into LF and
    /// folds decomposed accents, so offsets reported on its output no longer
    /// index what the caller sent (#70).
    Inline(String),
}

/// Extraction settings for a `file_path`. The text is extracted before it is redacted, so none of
/// it may reach xberg's on-disk caches: `use_cache: false` skips the whole-extraction cache, and the
/// `use_cache` backend option skips Tesseract's OCR result cache, which xberg 1.3.9 leaves on for
/// scanned PDFs whatever the top-level flag says. OCR reads the root's indexing languages from the
/// bundled tessdata, exactly as document indexing does, so a scan is read offline.
fn file_extraction_config(ocr_languages: &[String]) -> Result<xberg::core::config::ExtractionConfig, String> {
    use crate::extract::ocr_assets;
    let tessdata = ocr_assets::bundled_tessdata_for(ocr_languages)?;
    let mut ocr = ocr_assets::xberg_ocr_config(ocr_languages, tessdata.as_deref());
    ocr.backend_options = Some(serde_json::json!({ "use_cache": false }));
    Ok(xberg::core::config::ExtractionConfig {
        use_cache: false,
        ocr: Some(ocr),
        redaction: None,
        ..Default::default()
    })
}

/// Body of the `redact_text` tool: reads the inline text or extracts the
/// file, turns NER mentions into boundary-aware custom patterns, then lets
/// xberg redact them together with its own pattern detectors in one pass.
/// When NER cannot run it falls back to pattern-only redaction and reports
/// `ner_ran: false`, or returns an error if `require_ner` is set.
/// `ocr_languages` is the call's `ocr_languages`, else the root's `[documents.ocr] languages`, used
/// for a scanned `file_path`.
async fn run_redact(args: RedactTextParams, ocr_languages: &[String]) -> Result<CallToolResult, McpError> {
    if args.ner_time_budget_secs == Some(0) {
        return Err(McpError::invalid_params(
            "ner_time_budget_secs must be greater than zero".to_string(),
            None,
        ));
    }
    let ner_profile =
        resolve_ner_profile(args.ner_profile.as_deref()).map_err(|reason| McpError::invalid_params(reason, None))?;
    let source = match args.file_path.as_deref() {
        Some(path) => {
            if !args.text.is_empty() {
                return Err(McpError::internal_error(
                    "redact_text accepts either text or file_path, not both".to_string(),
                    None,
                ));
            }
            let meta = std::fs::metadata(path)
                .map_err(|e| McpError::internal_error(format!("cannot read {path}: {e}"), None))?;
            if !meta.is_file() {
                return Err(McpError::internal_error(format!("{path} is not a regular file"), None));
            }
            if meta.len() > MAX_FILE_BYTES {
                return Err(McpError::internal_error(
                    format!("{path} too large: {} bytes (max {MAX_FILE_BYTES})", meta.len()),
                    None,
                ));
            }
            Source::File(Box::new(ExtractInput::from_uri(path.to_string())))
        }
        None => {
            if args.text.len() > MAX_BYTES {
                return Err(oversized_err(args.text.len()));
            }
            if args.text.is_empty() {
                return Err(McpError::internal_error(
                    "redact_text requires non-empty text or file_path".to_string(),
                    None,
                ));
            }
            Source::Inline(args.text)
        }
    };
    let strategy = match args.strategy.as_deref() {
        None | Some("token-replace") => RedactionStrategy::TokenReplace,
        Some("mask") => RedactionStrategy::Mask,
        Some("hash") => RedactionStrategy::Hash,
        Some("drop") => RedactionStrategy::Drop,
        Some(other) => {
            return Err(McpError::internal_error(
                format!("unknown strategy: {other} (expected token-replace|mask|hash|drop)"),
                None,
            ));
        }
    };
    let custom_terms: Vec<RedactionCustomTerm> = args
        .custom_terms
        .into_iter()
        .filter_map(|t| {
            if t.len() == 2 {
                Some(RedactionCustomTerm {
                    label: t[0].clone(),
                    value: t[1].clone(),
                    case_sensitive: false,
                })
            } else {
                None
            }
        })
        .collect();
    let mut custom_patterns: Vec<RedactionCustomPattern> = args
        .custom_patterns
        .into_iter()
        .filter_map(|p| {
            if p.len() == 2 {
                Some(RedactionCustomPattern {
                    label: p[0].clone(),
                    pattern: p[1].clone(),
                    case_sensitive: false,
                })
            } else {
                None
            }
        })
        .collect();
    // Phone formats xberg's built-in pattern misses (international `+CC`
    // grouping, French pairs) — always on, like the pattern engine itself.
    custom_patterns.extend(RedactionConfig::phone_patterns());

    let mut doc = match source {
        Source::File(input) => {
            let input = *input;
            let extraction_config =
                file_extraction_config(ocr_languages).map_err(|error| McpError::internal_error(error, None))?;
            let budget_start = Instant::now();
            let deadline = budget_start + file_extraction_timeout();
            let mut extraction = extract_file_with_deadline(input.clone(), &extraction_config, budget_start, deadline)
                .await
                .map_err(|error| McpError::internal_error(error, None))?;
            if let Some(dictionary_warnings) = dictionary_filter_warnings_from_extraction(&extraction)
                && let Some(fallback_config) = plain_text_ocr_fallback_config(&extraction_config)
            {
                let original = std::mem::take(&mut extraction);
                extraction = match extract_file_with_deadline(input, &fallback_config, budget_start, deadline).await {
                    Ok(fallback)
                        if fallback.results.is_empty()
                            || fallback
                                .results
                                .last()
                                .is_some_and(|result| result.content.trim().is_empty()) =>
                    {
                        tracing::warn!(
                            "plain-text OCR retry returned no document; refusing to redact incomplete file content"
                        );
                        return Err(McpError::internal_error(
                            "xberg plain-text OCR retry returned no document after dictionary filtering",
                            None,
                        ));
                    }
                    Ok(mut fallback) => {
                        // `budget_start` measures the shared retry budget; the helper captures
                        // a fresh attempt start for the per-attempt timeout diagnostic.
                        preserve_original_ocr_text(&original, &mut fallback);
                        preserve_dictionary_filter_warnings(&mut fallback, dictionary_warnings);
                        fallback
                    }
                    Err(error) => {
                        tracing::warn!(%error, "plain-text OCR retry failed; refusing to redact incomplete file content");
                        return Err(McpError::internal_error(
                            "xberg plain-text OCR retry failed after dictionary filtering; refusing to redact incomplete file content",
                            None,
                        ));
                    }
                };
            }
            extraction
                .results
                .pop()
                .ok_or_else(|| McpError::internal_error("xberg returned no extracted document".to_string(), None))?
        }
        Source::Inline(text) => {
            // The struct has private fields, so it is built by default and then filled in.
            let mut doc = ExtractedDocument::default();
            doc.content = text;
            doc.mime_type = "text/plain".into();
            doc
        }
    };
    // Extracted content (e.g. OCR of a large image) must honor the same cap
    // as inline text — checked after extraction because only then is the
    // byte length known.
    if doc.content.len() > MAX_BYTES {
        return Err(oversized_err(doc.content.len()));
    }
    if doc.content.is_empty() {
        return Err(McpError::internal_error(
            "redact_text extracted no text from the given input".to_string(),
            None,
        ));
    }
    let source_content = doc.content.clone();
    let pdf_offsets = if doc.mime_type.as_ref() == "application/pdf" {
        let trimmed = trim_pdf_line_padding_with_map(&doc.content);
        doc.content = trimmed.text;
        Some(trimmed.offsets)
    } else {
        None
    };
    let original = doc.content.clone();

    // The built-in pattern engine can only express the shape of a French NIR;
    // checksum validation belongs at this boundary. Add exact patterns only
    // for valid candidates so the complete identifier wins over a shorter
    // overlapping phone match without turning every 15-digit run into a NIR.
    let (nir_patterns, nir_patterns_truncated) = valid_fr_nir_patterns(&original);
    custom_patterns.extend(nir_patterns);

    // #37 GLiNER2: label mentions before redaction — the model's 42 PII labels
    // plus AI_ACT_NER_LABELS, with organization/location kept as extra
    // zero-shot labels so the three categories redaction claimed before #37
    // keep working (neither is among the 42).
    // Every failure mode (missing model dir, unloadable model, inference error,
    // build without `ner-candle`) degrades to pattern-only redaction, reported
    // as `ner_ran: false` — or refused outright under `require_ner`.
    // #71: the backend reads only the encoder's first few hundred tokens, so
    // `run_ner_windowed` hands it the text in windows and reports exactly what
    // ran: window count, largest window and whether planning had to stop.
    let mut ner_run = match run_ner_windowed(
        args.ner_model_dir.as_deref(),
        &original,
        &ner_profile,
        args.ner_time_budget_secs.unwrap_or(DEFAULT_NER_TIME_BUDGET_SECS),
    )
    .await
    {
        Ok(run) => run,
        Err(reason) if args.require_ner => {
            return Err(McpError::internal_error(
                format!("NER required but did not run: {reason}"),
                None,
            ));
        }
        Err(_) => NerRun::default(),
    };
    if ner_run.truncated && args.require_ner {
        return Err(McpError::internal_error(
            format!(
                "NER required but the whole text could not be read: {}, detection stops after {} of {} windows at byte {}",
                ner_run.truncation_reason.as_deref().unwrap_or("ner_truncated"),
                ner_run.windows,
                ner_run.planned_windows,
                ner_run.cut_off.unwrap_or(0),
            ),
            None,
        ));
    }
    ner_run.entities = merge_span_windows(&original, std::mem::take(&mut ner_run.mentions));
    let ner_confidence: std::collections::HashMap<(u32, u32), f32> = ner_run
        .entities
        .iter()
        .filter_map(|entity| Some(((entity.start, entity.end), entity.confidence?)))
        .collect();
    let preserve_document_dates = args.categories.iter().any(|category| category == "document_date");
    let legal_fr_policy = LegalFrPolicy::for_profile(&ner_profile, preserve_document_dates);
    let mut seen_terms: std::collections::HashSet<(String, String)> = custom_terms
        .iter()
        .map(|term| (term.label.clone(), term.value.clone()))
        .collect();
    for entity in &ner_run.entities {
        let Some(label) = ner_label(&entity.category) else {
            continue;
        };
        if entity.text.chars().count() < MIN_NER_SPAN_CHARS {
            continue;
        }
        if legal_fr_policy.v2
            && should_skip_legal_fr_v2_ner_span_with_categories(
                &original,
                entity.start as usize,
                entity.end as usize,
                &label,
                legal_fr_policy.preserve_document_dates,
            )
        {
            continue;
        }
        if label == "tax_id" && !crate::pii::is_fr_tax_id(&entity.text) {
            // French legal profiles ask the model for tax IDs, but a low-confidence
            // model span is not a tax identifier by itself. Keep the format
            // gate here so invoice references do not become tax-id tokens.
            continue;
        }
        if seen_terms.insert((label.clone(), entity.text.clone())) {
            // Boundary-aware regex, not a literal term: xberg matches terms as
            // substrings, so a span like "US" would corrupt every "because".
            custom_patterns.push(RedactionCustomPattern {
                label,
                pattern: ner_span_pattern(&entity.text),
                case_sensitive: false,
            });
        }
    }

    // AI Act citations ride the same seam: exact literals, so a regex rather
    // than a zero-shot label. Custom patterns are retained even when the caller
    // asks for a narrow `categories` list (xberg keeps every `Custom` match).
    custom_patterns.push(RedactionCustomPattern {
        label: "ai_act_citation".to_string(),
        pattern: AI_ACT_CITATION_REGEX.to_string(),
        case_sensitive: false,
    });

    let basemind_config = RedactionConfig {
        enabled: true,
        categories: args.categories,
        strategy,
        custom_terms,
        custom_patterns,
        ..Default::default()
    };
    let redaction_config = basemind_config
        .to_xberg()
        .ok_or_else(|| McpError::internal_error("failed to convert redaction config".to_string(), None))?;

    // xberg's report includes findings from metadata, chunks, and other secondary fields whose
    // offsets are relative to those fields, not `content`. Redact a content-only document so the
    // returned detections and rehydration map use one coordinate system.
    let mut content_doc = ExtractedDocument::default();
    content_doc.content = original.clone();
    content_doc.mime_type = doc.mime_type.clone();
    let map = redaction::redact_capturing_rehydration_map(&mut content_doc, &redaction_config)
        .await
        .map_err(|e| McpError::internal_error(format!("xberg redaction failed: {e}"), None))?;

    let mut findings = content_doc
        .redaction_report
        .map(|report| report.findings)
        .unwrap_or_default();
    let mut rehydration_map: std::collections::BTreeMap<String, String> = map.into_iter().collect();
    let mut redacted_text = content_doc.content;

    // xberg's built-in phone/BIC regexes intentionally favour recall. The
    // legal profile uses a conservative boundary for obvious date and
    // prose-shaped matches; rebuild the content from the original after
    // dropping only those findings, preserving every accepted replacement and
    // its caller-owned token map.
    let before_filter = findings.len();
    findings.retain(|finding| {
        !is_legal_fr_false_positive_pattern(
            &original,
            finding,
            legal_fr_policy.filters,
            legal_fr_policy.v2,
            legal_fr_policy.preserve_document_dates,
        )
    });
    if findings.len() != before_filter {
        redacted_text = rebuild_redacted_text(&original, &findings);
        // Overlapping findings can be skipped while rebuilding the text. Drop only those findings'
        // map entries; authored token literals in the source remain rehydratable.
        let overlapping_tokens = overlapping_replacement_tokens(&original, &findings);
        rehydration_map.retain(|token, _| !overlapping_tokens.contains(token));
    }

    // A French company identifier (SIREN, SIRET) is a run of digits the engine files as a
    // phone number. The legal caller acts on the label, so it has to be `tax_id`.
    crate::pii::relabel_in_text(&mut findings, &original);
    // …and the token in the text carries that label too: a company identifier is not
    // `[PHONE_3]`.
    crate::pii::rename_tokens(&mut redacted_text, &mut rehydration_map, &findings);

    // The case dictionary: the value becomes its code name, whether the engine found it or
    // not. Fail closed: an entry the caller meant to hide must never be silently dropped —
    // a malformed pair aborts the call rather than leaving the real value standing in the
    // text the agent receives.
    let mut pseudonyms_applied: Option<serde_json::Value> = None;
    // The bounds: beyond them the call is refused, not truncated — a value the caller
    // meant to hide must never be partially handled.
    if args.pseudonyms.len() > MAX_PSEUDONYM_ENTRIES {
        return Err(McpError::invalid_params(
            format!(
                "too many pseudonyms: {} entries (max {MAX_PSEUDONYM_ENTRIES})",
                args.pseudonyms.len()
            ),
            None,
        ));
    }
    let dictionary: Vec<crate::pii::Pseudonym> = args
        .pseudonyms
        .iter()
        .map(|entry| {
            if entry.len() != 2 {
                return Err(McpError::invalid_params(
                    format!(
                        "each pseudonym entry is a [value, code_name] pair; got {} element(s)",
                        entry.len()
                    ),
                    None,
                ));
            }
            for element in [&entry[0], &entry[1]] {
                if element.chars().count() > MAX_PSEUDONYM_VALUE_CHARS {
                    return Err(McpError::invalid_params(
                        format!(
                            "pseudonym entry too long: {} characters (max {MAX_PSEUDONYM_VALUE_CHARS})",
                            element.chars().count()
                        ),
                        None,
                    ));
                }
            }
            crate::pii::Pseudonym::new(entry[0].clone(), entry[1].clone()).ok_or_else(|| {
                McpError::invalid_params(
                    "a pseudonym's value and code name must both be non-empty".to_string(),
                    None,
                )
            })
        })
        .collect::<Result<Vec<_>, McpError>>()?;
    if !dictionary.is_empty() {
        // How many occurrences the engine produced per token: the bound the dictionary
        // sweep replaces under, so token notation the document itself quotes ("then
        // read [PERSON_1] here") is not silently rewritten into a code name.
        let mut token_counts: HashMap<String, usize> = HashMap::new();
        for finding in &findings {
            *token_counts.entry(finding.replacement_token.clone()).or_default() += 1;
        }
        let (substituted, applied) =
            crate::pii::apply_pseudonyms_with_counts(&redacted_text, &rehydration_map, &dictionary, &token_counts);
        redacted_text = substituted;
        // recorded in the payload below, beside the NER coverage fields
        pseudonyms_applied = Some(serde_json::json!({
            "tokens": applied.tokens,
            "literals": applied.literals,
        }));
    }

    let detections: Vec<serde_json::Value> = findings
        .iter()
        .map(|finding| {
            let start = finding.start as usize;
            let end = finding.end as usize;
            let source_start = pdf_offsets
                .as_ref()
                .and_then(|offsets| offsets.get(start).copied())
                .unwrap_or(start);
            let source_end = pdf_offsets
                .as_ref()
                .and_then(|offsets| offsets.get(end).copied())
                .unwrap_or(end);
            let mut detection = serde_json::json!({
                "category": detection_category(&finding.category),
                "start": source_start,
                "end": source_end,
                "text": source_content.get(source_start..source_end).unwrap_or("")
            });
            // Honest confidence: only NER-derived spans carry one, keyed by the
            // exact span the model reported; anything else omits the field.
            if let Some(confidence) = ner_confidence.get(&(finding.start, finding.end)) {
                detection["confidence"] = serde_json::json!(confidence);
            }
            detection
        })
        .collect();

    let mut payload = serde_json::json!({
        "redacted_text": redacted_text,
        "rehydration_map": rehydration_map,
        "detections": detections,
        "nir_patterns_truncated": nir_patterns_truncated,
        "ner_ran": ner_run.ran,
        "ner_profile": {
            "name": ner_profile.name,
            "labels": ner_profile.labels,
        },
    });
    // #71 coverage contract: a result that carries `ner_windows` and
    // `ner_window_chars` vouches that the model read (only) those windows — with
    // `ner_truncated: false` that is the whole text. A nonexistent model keeps
    // the fields off: only `ner_ran: false` is honest about what happened.
    add_ner_coverage_fields(&mut payload, &ner_run);
    // The dictionary substitutions, when any: engine redaction (a token,
    // rehydrated through `rehydration_map`) is told apart from dictionary
    // substitution (the lawyer's code name), so a dispute over what the agent
    // was shown has an auditable record.
    if let Some(applied) = pseudonyms_applied {
        payload["pseudonyms_applied"] = applied;
    }
    Ok(CallToolResult::structured(payload))
}

/// Plain-string detection category. Native PII categories serialise to
/// `"person"` already; custom labels (NER terms, `--custom-term`) serialise to
/// `{"custom": …}`, which naive `as_str` handling would report as "unknown".
fn detection_category(category: &xberg::types::redaction::PiiCategory) -> String {
    match serde_json::to_value(category) {
        Ok(serde_json::Value::String(label)) => label,
        Ok(serde_json::Value::Object(map)) => map
            .get("custom")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| "unknown".to_string()),
        _ => "unknown".to_string(),
    }
}

/// PDF text extraction pads short lines to a page-width column. Those spaces
/// contain no document information and otherwise multiply the NER windows.
struct TrimmedPdfText {
    text: String,
    /// For every UTF-8 byte boundary in `text`, the corresponding boundary in
    /// the original extracted PDF text.
    offsets: Vec<usize>,
}

/// Trim PDF column padding while retaining a byte-boundary map to the extracted source.
fn trim_pdf_line_padding_with_map(text: &str) -> TrimmedPdfText {
    let mut normalized = String::with_capacity(text.len());
    let mut offsets = vec![0];
    let mut source_start = 0;
    for line in text.split_inclusive('\n') {
        let has_newline = line.ends_with('\n');
        let line_without_newline = line.strip_suffix('\n').unwrap_or(line);
        let has_carriage_return = line_without_newline.ends_with('\r');
        let body = line_without_newline.strip_suffix('\r').unwrap_or(line_without_newline);
        let body_end = source_start + body.len();
        let trimmed_end = text[source_start..body_end]
            .trim_end_matches([' ', '\t'])
            .len()
            .saturating_add(source_start);

        normalized.push_str(&text[source_start..trimmed_end]);
        offsets.extend((source_start + 1)..=trimmed_end);
        if has_carriage_return {
            normalized.push('\r');
            offsets.push(body_end + 1);
        }
        if has_newline {
            normalized.push('\n');
            offsets.push(source_start + line.len());
        }
        source_start += line.len();
    }
    TrimmedPdfText {
        text: normalized,
        offsets,
    }
}

/// Entity category → the redaction label safe/ redaction claims.
///
/// GLiNER2 is asked for `GLI_NER2_PII_LABELS` and `AI_ACT_NER_LABELS` as
/// `Custom(label)`, so every span it finds arrives here under the label it
/// was requested with. Only `person`, `organization`, `location` and `email`
/// round-trip through `EntityCategory::from` to a named variant; `None` covers
/// the remaining named variants (date, url, …) the model was never asked for.
fn ner_label(category: &xberg::types::entity::EntityCategory) -> Option<String> {
    use xberg::types::entity::EntityCategory;
    match category {
        EntityCategory::Person => Some("person".to_string()),
        EntityCategory::Organization => Some("organization".to_string()),
        EntityCategory::Location => Some("location".to_string()),
        EntityCategory::Email => Some("email".to_string()),
        EntityCategory::Custom(label) if !label.is_empty() => Some(label.clone()),
        _ => None,
    }
}

/// The 42 labels `fastino/gliner2-privacy-filter-PII-multi` was trained on
/// (7 languages: en, fr, es, de, it, pt, nl). GLiNER2 conditions on the label
/// list given at inference time, so this list — not the model — decides what
/// NER can find.
const GLI_NER2_PII_LABELS: &[&str] = &[
    // person / names
    "person",
    "full_name",
    "first_name",
    "middle_name",
    "last_name",
    "date_of_birth",
    // contact / address
    "email",
    "phone_number",
    "address",
    "street_address",
    "city",
    "state_or_region",
    "postal_code",
    "country",
    // government / tax IDs
    "government_id",
    "national_id_number",
    "passport_number",
    "drivers_license_number",
    "license_number",
    "tax_id",
    "tax_number",
    // banking / payment
    "bank_account",
    "account_number",
    "routing_number",
    "iban",
    "payment_card",
    "card_number",
    "card_expiry",
    "card_cvv",
    // digital identity
    "username",
    "ip_address",
    "account_id",
    "sensitive_account_id",
    // secrets / credentials
    "password",
    "secret",
    "api_key",
    "access_token",
    "recovery_code",
    // sensitive dates
    "sensitive_date",
    "document_date",
    "expiration_date",
    "transaction_date",
];

/// EU AI Act terms the PII model never saw in training. Zero-shot, so they ride
/// the same candle backend as the 42 PII labels — no separate model.
///
/// Spans, not concepts: a zero-shot label matches the text it names
/// ("provider of the high-risk AI system"), which is why these read as
/// `ai_act_<thing>` rather than a bare role word that would fire on every
/// "cloud provider" in sight.
const AI_ACT_NER_LABELS: &[&str] = &[
    // actor roles
    "ai_act_provider",
    "ai_act_deployer",
    "ai_act_importer",
    "ai_act_distributor",
    "ai_act_notified_body",
    "ai_act_authorised_representative",
    // risk classes
    "high_risk_ai_system",
    "gpai_model",
    "ai_act_systemic_risk",
    // obligations & penalties
    "ai_act_conformity_assessment",
    "ai_act_technical_documentation",
    "ai_act_market_surveillance",
    "ai_act_penalty",
];

/// AI Act citation literals: the regulation's own number, `2024/1689`.
/// Regex, not NER — an exact string, and a model adds nothing to an exact
/// match. Scoped to that number instead of any `YYYY/NNNN` regulation or the
/// bare phrase "AI Act", so ordinary prose ("the AI Act requires...") and
/// other regulations (`2022/2065` = the Digital Services Act) pass through
/// untouched. The AI Act's roles, obligations and penalties are zero-shot
/// labels, not this pattern — see `AI_ACT_NER_LABELS`.
const AI_ACT_CITATION_REGEX: &str = r"\b2024/1689\b";

/// NER spans shorter than this are dropped: even whole-word, case-insensitive
/// hits on 1-2 char spans ("us", "go") are noise that would shred the mirror.
const MIN_NER_SPAN_CHARS: usize = 3;

/// The labels sent to GLiNER2 are part of the coverage contract: changing
/// them changes both what the model can detect and the window token budget.
/// Keep profiles named and versioned so a gateway can pin one and reproduce a
/// result instead of relying on an implicit process default.
#[derive(Debug, Clone)]
struct NerProfile {
    name: String,
    labels: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct LegalFrPolicy {
    filters: bool,
    v2: bool,
    preserve_document_dates: bool,
}

impl LegalFrPolicy {
    fn for_profile(profile: &NerProfile, preserve_document_dates: bool) -> Self {
        Self {
            filters: matches!(profile.name.as_str(), LEGAL_FR_PROFILE | "legal-fr@2"),
            v2: profile.name == "legal-fr@2",
            preserve_document_dates,
        }
    }
}

pub(super) const LEGAL_FR_PROFILE: &str = "legal-fr@1";

const LEGAL_FR_LABELS: &[&str] = &[
    "full_name",
    "first_name",
    "last_name",
    "person",
    "organization",
    "address",
    "street_address",
    "city",
    "postal_code",
    "email",
    "phone_number",
    "iban",
    "bank_account",
    "tax_id",
    "national_id_number",
    "date_of_birth",
];

fn resolve_ner_profile(requested: Option<&str>) -> Result<NerProfile, String> {
    let name = requested.unwrap_or("full@1");
    let labels = match name {
        "full@1" => {
            let mut labels = vec!["organization".to_string(), "location".to_string()];
            labels.extend(GLI_NER2_PII_LABELS.iter().map(|label| (*label).to_string()));
            labels.extend(AI_ACT_NER_LABELS.iter().map(|label| (*label).to_string()));
            labels
        }
        "legal-fr@1" => LEGAL_FR_LABELS.iter().map(|label| (*label).to_string()).collect(),
        "legal-fr@2" => {
            let mut labels: Vec<String> = LEGAL_FR_LABELS.iter().map(|label| (*label).to_string()).collect();
            labels.extend(
                ["named_place", "document_date"]
                    .iter()
                    .map(|label| (*label).to_string()),
            );
            labels
        }
        other => {
            return Err(format!(
                "unknown NER profile {other}; expected full@1, legal-fr@1 or legal-fr@2"
            ));
        }
    };
    Ok(NerProfile {
        name: name.to_string(),
        labels,
    })
}

/// Boundary-aware escaped pattern for a NER span, so matches stay whole-word.
/// `\b` is emitted only at edges that start/end a word char — a span ending
/// in punctuation ("Acme Corp.") needs no trailing `\b`, and one there would
/// never match (no boundary exists between `.` and a space).
fn ner_span_pattern(text: &str) -> String {
    let escaped = regex::escape(text);
    let start = if text.starts_with(is_regex_word) { r"\b" } else { "" };
    let end = if text.ends_with(is_regex_word) { r"\b" } else { "" };
    format!("{start}{escaped}{end}")
}

/// Mirrors the regex crate's `\w` (word char) definition for edge decisions.
fn is_regex_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// What one `redact_text` call's NER produced.
///
/// When the model is unavailable (`ran: false`), the coverage fields stay at
/// their defaults. A wall-clock timeout before the first inference still keeps
/// the planned count and reason for diagnosis, while reporting `ner_ran: false`.
/// `truncated` is true when planning or execution leaves text uncovered, so
/// `require_ner` fails the call.
///
/// Until the merge runs, mentions are tagged with the window that found each
/// (`None` once a merged span crosses windows): the merge needs the
/// provenance, the caller does not.
#[derive(Default)]
struct NerRun {
    mentions: Vec<(xberg::types::entity::Entity, Option<usize>)>,
    entities: Vec<xberg::types::entity::Entity>,
    ran: bool,
    windows: usize,
    window_chars: usize,
    truncated: bool,
    cut_off: Option<usize>,
    planned_windows: usize,
    truncation_reason: Option<String>,
}

fn add_ner_coverage_fields(payload: &mut serde_json::Value, run: &NerRun) {
    let timed_out_before_inference = run
        .truncation_reason
        .as_deref()
        .is_some_and(|reason| reason.split(',').any(|item| item == "ner_time_budget_reached"));
    if !run.ran && !timed_out_before_inference {
        return;
    }
    payload["ner_windows"] = serde_json::json!(run.windows);
    payload["ner_windows_planned"] = serde_json::json!(run.planned_windows);
    payload["ner_window_chars"] = serde_json::json!(run.window_chars);
    payload["ner_truncated"] = serde_json::json!(run.truncated);
    if let Some(reason) = &run.truncation_reason {
        payload["ner_truncation_reason"] = serde_json::json!(reason);
    }
}

fn mark_ner_truncated(run: &mut NerRun, reason: &str, covered_end: usize) {
    run.cut_off = Some(run.cut_off.map_or(covered_end, |cut_off| cut_off.min(covered_end)));
    match &mut run.truncation_reason {
        Some(existing) if !existing.split(',').any(|item| item == reason) => {
            existing.push(',');
            existing.push_str(reason);
        }
        Some(_) => {}
        None => run.truncation_reason = Some(reason.to_string()),
    }
}

fn projected_ner_duration_secs(
    setup_elapsed: std::time::Duration,
    inference_elapsed: std::time::Duration,
    planned_windows: usize,
    completed_windows: usize,
) -> Option<f64> {
    if completed_windows < 3 || completed_windows >= planned_windows {
        return None;
    }
    Some(
        setup_elapsed.as_secs_f64()
            + inference_elapsed.as_secs_f64() * planned_windows as f64 / completed_windows as f64,
    )
}

/// Merge mentions across windows into the redaction-claim set: same label to
/// its union, rival labels to the more confident winner (#71). Identity when
/// nothing ran (no `ner-candle` build, no model): the empty list in, the empty
/// list out.
#[cfg(feature = "ner-candle")]
fn merge_span_windows(
    original: &str,
    mentions: Vec<(xberg::types::entity::Entity, Option<usize>)>,
) -> Vec<xberg::types::entity::Entity> {
    super::ner_windowing::merge_window_entities(original, mentions)
}

#[cfg(not(feature = "ner-candle"))]
fn merge_span_windows(
    _original: &str,
    entities: Vec<(xberg::types::entity::Entity, Option<usize>)>,
) -> Vec<xberg::types::entity::Entity> {
    entities.into_iter().map(|(entity, _)| entity).collect()
}

/// The same labels as the categories the candle backend receives. Named
/// variants keep their round-trip labels (`person`, `organization`, …);
/// everything else is a zero-shot `Custom` label.
#[cfg(feature = "ner-candle")]
fn ner_categories(labels: &[String]) -> Vec<xberg::types::entity::EntityCategory> {
    use xberg::types::entity::EntityCategory;
    labels
        .iter()
        .map(|label| match label.as_str() {
            "organization" => EntityCategory::Organization,
            "location" => EntityCategory::Location,
            other => EntityCategory::Custom(other.to_string()),
        })
        .collect()
}

/// Detect PII and AI Act mentions with GLiNER2, windowed (#71): the backend's
/// candle path reads only the encoder's first few hundred tokens (schema
/// prompt included) and silently drops the rest, so a single call covered only
/// the head of any longer text. The text is windowed here — sized from the
/// encoder's own token budget, cut at word boundaries, one window per call —
/// and every span is shifted back onto the caller's offsets (UTF-8 bytes, the
/// #70 contract).
///
/// `Ok` means the model ran; the run's `truncated` field is honest about
/// partial coverage when even windowing could not fit the token budget. `Err`
/// carries why nothing ran: no dir, model unavailable, budget unknown, or an
/// inference failure (the mention set is then all-or-nothing; a mid-window
/// failure cannot vouch for the windows before it, so none is kept).
#[cfg(feature = "ner-candle")]
async fn run_ner_windowed(
    model_dir: Option<&str>,
    text: &str,
    profile: &NerProfile,
    time_budget_secs: u64,
) -> Result<NerRun, String> {
    use crate::mcp::ner_windowing;
    use std::time::{Duration, Instant};
    use xberg::text::ner::NerBackend;
    use xberg::text::ner::candle::CandleBackend;
    let started = Instant::now();
    let time_budget_secs = time_budget_secs.min(MAX_NER_TIME_BUDGET_SECS);
    let time_budget = Duration::from_secs(time_budget_secs);
    let Some(dir) = model_dir else {
        return Err("no ner_model_dir given".to_string());
    };
    let labels = profile.labels.clone();
    let categories = ner_categories(&labels);
    let backend = match CandleBackend::get_or_init(std::path::Path::new(dir), None) {
        Ok(backend) => backend,
        Err(error) => {
            tracing::warn!(%error, dir, "GLiNER2 model unavailable; redacting pattern-only");
            return Err(format!("model unavailable: {error}"));
        }
    };
    let budget = match ner_windowing::load_budget(dir, &labels) {
        Ok(budget) => budget,
        Err(reason) => {
            tracing::warn!(%reason, dir, "NER window budget unknown; redacting pattern-only");
            return Err(reason);
        }
    };
    let plan = match ner_windowing::plan_windows(text, &budget) {
        Ok(plan) => plan,
        Err(reason) => {
            tracing::warn!(%reason, dir, "NER could not window the text; redacting pattern-only");
            return Err(reason);
        }
    };
    tracing::debug!(
        dir,
        text_bytes = text.len(),
        prompt_tokens = budget.prompt_tokens,
        tokens_for_text = budget.tokens_for_text,
        windows = plan.windows.len(),
        truncated = plan.cut_off.is_some(),
        "NER windows planned"
    );
    let mut run = NerRun {
        ran: false,
        windows: 0,
        planned_windows: plan.windows.len(),
        truncated: plan.cut_off.is_some(),
        cut_off: plan.cut_off,
        truncation_reason: plan.cut_off.map(|_| "ner_window_plan_truncated".to_string()),
        ..Default::default()
    };
    let mut read_windows = 0usize;
    let mut last_covered_end = 0;
    let setup_elapsed = started.elapsed();
    let mut inference_elapsed = Duration::ZERO;
    for (index, window) in plan.windows.iter().enumerate() {
        if started.elapsed() >= time_budget {
            tracing::warn!(
                after_windows = index,
                elapsed_s = started.elapsed().as_secs(),
                remaining = plan.windows.len() - index,
                "NER window deadline reached; windows remain unrun, reporting truncation",
            );
            mark_ner_truncated(&mut run, "ner_time_budget_reached", last_covered_end);
            break;
        }
        let Some(slice) = text.get(window.start..window.end) else {
            return Err(format!(
                "window [{}, {}) does not fall on character boundaries",
                window.start, window.end
            ));
        };
        let inference_started = Instant::now();
        let detection = backend.detect(slice, &categories).await;
        inference_elapsed += inference_started.elapsed();
        match detection {
            Ok(entities) => {
                run.ran = true;
                let shifted = entities.into_iter().map(|mut entity| {
                    entity.start += window.start as u32;
                    entity.end += window.start as u32;
                    (entity, Some(index))
                });
                run.mentions.extend(shifted);
            }
            Err(error) => {
                tracing::warn!(%error, "GLiNER2 NER failed; redacting pattern-only");
                return Err(format!("inference failed: {error}"));
            }
        }
        run.window_chars = run.window_chars.max(slice.chars().count());
        read_windows += 1;
        last_covered_end = window.end;
        if started.elapsed() >= time_budget && index + 1 < plan.windows.len() {
            tracing::warn!(
                after_windows = read_windows,
                elapsed_s = started.elapsed().as_secs(),
                planned_windows = plan.windows.len(),
                "NER inference exceeded its wall-clock budget; reporting truncation",
            );
            mark_ner_truncated(&mut run, "ner_time_budget_reached", last_covered_end);
            break;
        }
        // After three observations, estimate the full sequential pass from the
        // measured mean. Stop early when the remaining plan cannot fit.
        if let Some(projected_secs) =
            projected_ner_duration_secs(setup_elapsed, inference_elapsed, plan.windows.len(), read_windows)
        {
            if projected_secs > time_budget.as_secs_f64() {
                tracing::warn!(
                    after_windows = read_windows,
                    planned_windows = plan.windows.len(),
                    projected_s = projected_secs,
                    budget_s = time_budget_secs,
                    "NER projected duration exceeds the configured budget; reporting truncation",
                );
                mark_ner_truncated(&mut run, "ner_budget_exceeded", last_covered_end);
                break;
            }
        }
    }
    // `ner_windows` says how many windows were actually read, so a
    // deadline-stopped run claims fewer than were planned.
    run.windows = read_windows;
    run.truncated = run.cut_off.is_some() || run.truncation_reason.is_some();
    Ok(run)
}

/// Stand-in for builds without `ner-candle`: NER never runs, so this always
/// returns `Err` and the caller degrades or refuses per `require_ner`.
#[cfg(not(feature = "ner-candle"))]
async fn run_ner_windowed(
    model_dir: Option<&str>,
    _text: &str,
    _profile: &NerProfile,
    _time_budget_secs: u64,
) -> Result<NerRun, String> {
    if let Some(dir) = model_dir {
        tracing::warn!(dir, "built without the ner-candle feature; redacting pattern-only");
    }
    Err("built without the ner-candle feature".to_string())
}

#[cfg(test)]
#[path = "redact_file_tests.rs"]
mod redact_file_tests;
