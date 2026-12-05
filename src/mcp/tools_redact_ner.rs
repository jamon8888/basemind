use super::*;

/// Detect PII and AI Act mentions with GLiNER2, windowed (#71): the backend's
/// candle path reads only the encoder's first few hundred tokens (schema
/// prompt included) and silently drops the rest, so a single call covered only
/// the head of any longer text. The text is windowed here — sized from the
/// encoder's own token budget, cut at word boundaries, one window per call —
/// and every span is shifted back onto the caller's offsets (UTF-8 bytes, the
/// #70 contract).
///
/// `Ok` reports coverage and can mean that no inference window ran when setup
/// or budget loading exhausted the time budget. Its `truncated` field records
/// incomplete coverage. `Err` carries why NER could not produce a usable
/// result: no dir, model unavailable, budget unknown, or inference failure.
/// Mentions are all-or-nothing; an inference failure discards mentions from
/// earlier windows because they cannot vouch for the rest of the text.
#[cfg(feature = "ner-candle")]
pub(super) async fn run_ner_windowed(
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
    if started.elapsed() >= time_budget {
        tracing::warn!(
            elapsed_s = started.elapsed().as_secs(),
            budget_s = time_budget_secs,
            "NER time budget exhausted before window planning",
        );
        let mut run = NerRun::default();
        mark_ner_truncated(&mut run, super::NER_TIME_BUDGET_REACHED, 0);
        run.truncated = true;
        return Ok(run);
    }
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
        planned_windows: Some(plan.windows.len()),
        truncated: plan.cut_off.is_some(),
        cut_off: plan.cut_off,
        truncation_reasons: plan
            .cut_off
            .map_or_else(Vec::new, |_| vec!["ner_window_plan_truncated"]),
        ..Default::default()
    };
    let mut read_windows = 0usize;
    let mut last_covered_end = 0;
    let setup_elapsed = started.elapsed();
    let mut longest_inference = Duration::ZERO;
    for (index, window) in plan.windows.iter().enumerate() {
        if started.elapsed() >= time_budget && index + 1 < plan.windows.len() {
            tracing::warn!(
                after_windows = index,
                elapsed_s = started.elapsed().as_secs(),
                remaining = plan.windows.len() - index,
                "NER window deadline reached; windows remain unrun, reporting truncation",
            );
            mark_ner_truncated(&mut run, super::NER_TIME_BUDGET_REACHED, last_covered_end);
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
        longest_inference = longest_inference.max(inference_started.elapsed());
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
                return Err("NER inference failed".to_string());
            }
        }
        run.window_chars = run.window_chars.max(slice.chars().count());
        read_windows += 1;
        last_covered_end = window.end;
        if started.elapsed() >= time_budget {
            tracing::warn!(
                after_windows = read_windows,
                elapsed_s = started.elapsed().as_secs(),
                planned_windows = plan.windows.len(),
                "NER inference exceeded its wall-clock budget; reporting truncation",
            );
            mark_ner_truncated(&mut run, super::NER_TIME_BUDGET_REACHED, last_covered_end);
            break;
        }
        // After three observations, project from the slowest completed window.
        // This avoids very fast startup observations masking the steady-state cost.
        if let Some(projected_secs) =
            projected_ner_duration_secs(setup_elapsed, longest_inference, plan.windows.len(), read_windows)
            && projected_secs > time_budget.as_secs_f64()
        {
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
    // `ner_windows` says how many windows were actually read, so a
    // deadline-stopped run claims fewer than were planned.
    run.windows = read_windows;
    run.truncated = run.cut_off.is_some() || !run.truncation_reasons.is_empty();
    Ok(run)
}

/// Stand-in for builds without `ner-candle`: NER never runs, so this always
/// returns `Err` and the caller degrades or refuses per `require_ner`.
#[cfg(not(feature = "ner-candle"))]
pub(super) async fn run_ner_windowed(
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
