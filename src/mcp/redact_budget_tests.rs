//! Regression tests for NER budget projection and coverage diagnostics.

use rmcp::model::CallToolResult;

use super::{NerRun, RedactTextParams, add_ner_coverage_fields, projected_ner_duration_secs};

async fn run_redact(
    args: RedactTextParams,
    ocr_languages: Option<Vec<String>>,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let languages = super::resolve_ocr_languages(ocr_languages, &crate::config::OcrConfig::default().languages);
    super::run_redact(args, &languages).await
}

fn text_params(text: &str) -> RedactTextParams {
    RedactTextParams {
        text: text.to_string(),
        file_path: None,
        categories: vec![],
        strategy: None,
        custom_terms: vec![],
        custom_patterns: vec![],
        pseudonyms: vec![],
        ner_model_dir: None,
        ner_profile: None,
        require_ner: false,
        ner_time_budget_secs: None,
        ocr_languages: None,
    }
}

#[test]
fn budget_projection_truncates_with_a_custom_budget_after_three_windows() {
    assert!(
        projected_ner_duration_secs(
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(3),
            100,
            3,
        )
        .expect("projection starts after three windows")
            > 60.0
    );
    assert!(
        projected_ner_duration_secs(
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(1),
            100,
            3,
        )
        .expect("projection starts after three windows")
            < 120.0
    );
    assert!(
        projected_ner_duration_secs(
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(2),
            100,
            4,
        )
        .expect("projection is refreshed after each completed window")
            > 120.0
    );
    assert!(
        projected_ner_duration_secs(
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(3),
            100,
            2,
        )
        .is_none()
    );
    assert!(
        projected_ner_duration_secs(
            std::time::Duration::from_secs(40),
            std::time::Duration::from_secs(3),
            10,
            3,
        )
        .expect("projection starts after three windows")
            > 60.0
    );
}

#[test]
fn budget_truncation_reports_planned_and_completed_windows() {
    let run = NerRun {
        ran: true,
        windows: 3,
        planned_windows: Some(100),
        truncated: true,
        truncation_reasons: vec!["ner_budget_exceeded"],
        ..Default::default()
    };
    let mut payload = serde_json::json!({"ner_ran": true});
    add_ner_coverage_fields(&mut payload, &run);
    assert_eq!(payload["ner_windows"], 3);
    assert_eq!(payload["ner_windows_planned"], 100);
    assert_eq!(payload["ner_truncated"], true);
    assert_eq!(payload["ner_truncation_reason"], "ner_budget_exceeded");
}

#[test]
fn pre_inference_budget_timeout_keeps_diagnostics_without_claiming_ner_ran() {
    let run = NerRun {
        planned_windows: Some(10),
        truncated: true,
        truncation_reasons: vec!["ner_time_budget_reached"],
        ..Default::default()
    };
    let mut payload = serde_json::json!({"ner_ran": false});
    add_ner_coverage_fields(&mut payload, &run);
    assert_eq!(payload["ner_ran"], false);
    assert_eq!(payload["ner_windows"], 0);
    assert_eq!(payload["ner_windows_planned"], 10);
    assert_eq!(payload["ner_truncated"], true);
    assert_eq!(payload["ner_truncation_reason"], "ner_time_budget_reached");

    let mut unavailable_payload = serde_json::json!({"ner_ran": false});
    add_ner_coverage_fields(&mut unavailable_payload, &NerRun::default());
    assert!(unavailable_payload.get("ner_windows").is_none());

    let planning_timeout = NerRun {
        truncated: true,
        truncation_reasons: vec!["ner_time_budget_reached"],
        ..Default::default()
    };
    let mut planning_timeout_payload = serde_json::json!({"ner_ran": false});
    add_ner_coverage_fields(&mut planning_timeout_payload, &planning_timeout);
    assert_eq!(planning_timeout_payload["ner_windows"], 0);
    assert!(planning_timeout_payload.get("ner_windows_planned").is_none());
    assert_eq!(planning_timeout_payload["ner_truncated"], true);
    assert_eq!(
        planning_timeout_payload["ner_truncation_reason"],
        "ner_time_budget_reached"
    );
}

#[test]
fn planning_truncation_reports_coverage_when_no_inference_window_ran() {
    let run = NerRun {
        planned_windows: Some(4),
        truncated: true,
        cut_off: Some(512),
        truncation_reasons: vec!["ner_window_plan_truncated"],
        ..Default::default()
    };
    let mut payload = serde_json::json!({"ner_ran": false});
    add_ner_coverage_fields(&mut payload, &run);
    assert_eq!(payload["ner_ran"], false);
    assert_eq!(payload["ner_windows"], 0);
    assert_eq!(payload["ner_windows_planned"], 4);
    assert_eq!(payload["ner_truncated"], true);
    assert_eq!(payload["ner_truncation_reason"], "ner_window_plan_truncated");
}

#[tokio::test]
async fn zero_ner_budget_is_rejected_before_model_initialization() {
    let error = run_redact(
        RedactTextParams {
            ner_time_budget_secs: Some(0),
            ..text_params("Alice Smith")
        },
        None,
    )
    .await
    .expect_err("zero NER budgets are invalid");
    assert!(error.message.contains("must be greater than zero"), "{}", error.message);
}

#[tokio::test]
async fn over_maximum_ner_budget_is_rejected_instead_of_silently_clamped() {
    let error = run_redact(
        RedactTextParams {
            ner_time_budget_secs: Some(super::MAX_NER_TIME_BUDGET_SECS + 1),
            ..text_params("Alice Smith")
        },
        None,
    )
    .await
    .expect_err("budgets above the documented maximum are invalid");
    assert!(error.message.contains("must not exceed"), "{}", error.message);
}
