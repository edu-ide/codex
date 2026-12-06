use super::*;
use codex_hooks::space_recommendation::BudgetUnit;
use codex_hooks::space_recommendation::Candidate;
use pretty_assertions::assert_eq;

fn prepared() -> (tempfile::TempDir, Ledger, Arc<LiveRecommendation>, u32) {
    let directory = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(directory.path(), "root").unwrap();
    let card = Card::create_local(
        live_codex_capabilities(),
        "scope",
        &Intent {
            goal: "retrieve",
            target: "decision",
            phase: "research",
        },
        &Candidate {
            r#ref: json!({"kind":"tool","name":"brain.context"}),
            title: "Memory".into(),
            summary: "Recall".into(),
            availability: "ready".into(),
            semantic_revision: "v1".into(),
            search_terms: vec![],
        },
    )
    .unwrap();
    let units = card.units;
    assert!(ledger.reserve_card(&card).unwrap());
    let guard = LiveRecommendation::for_test(ledger.clone(), card);
    (directory, ledger, guard, units)
}

#[test]
fn diagnostics_distinguish_local_bytes_from_unsupported_strict_tokens() {
    let status = space_recommendation_status();
    assert_eq!(status["default_mode"], "bounded_local");
    assert_eq!(status["budget_unit"], "utf8_bytes");
    assert_eq!(status["additional_remote_count_requests"], 0);
    assert_eq!(status["strict_token_budget"]["automatic_enabled"], false);
    assert_eq!(
        status["strict_token_budget"]["blocked_reasons"],
        json!(["exact_model_tokenizer"])
    );
}

#[test]
fn actual_body_guard_expires_on_third_physical_send_without_mutating_baseline() {
    let (_directory, ledger, guard, units) = prepared();
    let baseline = br#"{"input":[],"model":"model"}"#;
    for index in 0..3 {
        let addition = guard.prepare(baseline);
        assert_eq!(addition.is_some(), index < 2);
        if let Some(mut addition) = addition {
            let body: Value = serde_json::from_slice(addition.body.as_bytes()).unwrap();
            assert!(
                body["input"][0]
                    .to_string()
                    .contains("space_recommendation")
            );
            assert!(addition.permit.commit());
        }
        assert_eq!(
            serde_json::from_slice::<Value>(baseline).unwrap()["input"],
            json!([])
        );
    }
    let metrics = ledger.metrics().unwrap();
    assert_eq!(metrics.budget_unit, Some(BudgetUnit::Utf8Bytes));
    assert_eq!(metrics.new_units, units);
    assert_eq!(metrics.exposure_units, units * 2);
    assert_eq!(metrics.sent, 2);
}

#[test]
fn cancelled_before_transport_is_refunded_and_a_new_attempt_can_send() {
    let (_directory, ledger, guard, units) = prepared();
    let baseline = br#"{"input":[]}"#;
    drop(guard.prepare(baseline).unwrap());
    assert_eq!(ledger.metrics().unwrap().exposure_units, 0);
    let mut addition = guard.prepare(baseline).unwrap();
    assert!(addition.permit.commit());
    drop(addition);
    let metrics = ledger.metrics().unwrap();
    assert_eq!(metrics.cancelled_before_send, 1);
    assert_eq!(metrics.exposure_units, units);
    assert_eq!(metrics.sent, 1);
}

#[test]
fn only_frozen_absolute_scoped_descriptor_is_accepted() {
    assert!(snapshot_descriptor(&json!({"name":"search"})).is_none());
    assert!(
        snapshot_descriptor(&json!({"_meta":{"space_recommendation_snapshot":{
        "version":1,"path":"relative.json","visibility_scope":"scope"}}}))
        .is_none()
    );
    assert_eq!(
        snapshot_descriptor(&json!({"_meta":{"space_recommendation_snapshot":{
        "version":1,"path":"/local/snapshot.json","visibility_scope":"scope"}}}))
        .unwrap()
        .1,
        "scope"
    );
}
