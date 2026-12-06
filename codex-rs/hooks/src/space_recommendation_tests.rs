use super::*;
use pretty_assertions::assert_eq;
use std::sync::Arc;

struct FixtureTokenizer(u32);

impl ExactTokenizer for FixtureTokenizer {
    fn count(&self, model: &str, text: &str) -> Option<u32> {
        assert_eq!(model, "test-exact-model");
        assert!(text.starts_with("<space_recommendation>\n"));
        assert!(text.ends_with("\n</space_recommendation>"));
        Some(self.0)
    }
}

fn capabilities() -> Capabilities {
    Capabilities {
        prompt_input: true,
        context_injection: true,
        request_scoped_context: true,
        exact_token_count: true,
        usage_observation: true,
        transport_reservations: true,
        shared_root_identity: true,
        atomic_shared_ledger: true,
        restart_recovery: true,
    }
}

fn candidate(reference: &str) -> Candidate {
    Candidate {
        r#ref: serde_json::json!({"kind":"tool", "name":reference}),
        title: "기억 검색".to_owned(),
        summary: "이전 결정 조회".to_owned(),
        availability: "ready".to_owned(),
        semantic_revision: "meaning-v1".to_owned(),
        search_terms: vec!["기억".to_owned(), "이전 결정".to_owned()],
    }
}

fn card(reference: &str, scope: &str) -> Card {
    Card::create(
        capabilities(),
        &FixtureTokenizer(128),
        "test-exact-model",
        scope,
        &Intent {
            goal: "회상",
            target: "설계",
            phase: "근거 조회",
        },
        &candidate(reference),
    )
    .unwrap()
}

#[test]
fn missing_any_live_capability_disables_automatic_injection() {
    let full = capabilities();
    assert!(full.automatic());
    let variants = [
        Capabilities {
            prompt_input: false,
            ..full
        },
        Capabilities {
            context_injection: false,
            ..full
        },
        Capabilities {
            request_scoped_context: false,
            ..full
        },
        Capabilities {
            exact_token_count: false,
            ..full
        },
        Capabilities {
            usage_observation: false,
            ..full
        },
        Capabilities {
            transport_reservations: false,
            ..full
        },
        Capabilities {
            shared_root_identity: false,
            ..full
        },
        Capabilities {
            atomic_shared_ledger: false,
            ..full
        },
        Capabilities {
            restart_recovery: false,
            ..full
        },
    ];
    for capabilities in variants {
        assert!(!capabilities.automatic());
        assert_eq!(capabilities.status().blocked_reasons.len(), 1);
        assert!(
            Card::create(
                capabilities,
                &FixtureTokenizer(128),
                "test-exact-model",
                "scope",
                &Intent {
                    goal: "goal",
                    target: "target",
                    phase: "phase"
                },
                &candidate("ref")
            )
            .is_none()
        );
    }
}

#[test]
fn full_wrapper_is_counted_and_oversized_or_missing_tokenizer_is_rejected() {
    let intent = Intent {
        goal: "goal",
        target: "target",
        phase: "phase",
    };
    assert!(
        Card::create(
            capabilities(),
            &FixtureTokenizer(129),
            "test-exact-model",
            "scope",
            &intent,
            &candidate("ref")
        )
        .is_none()
    );
    struct Missing;
    impl ExactTokenizer for Missing {
        fn count(&self, _: &str, _: &str) -> Option<u32> {
            None
        }
    }
    assert!(
        Card::create(
            capabilities(),
            &Missing,
            "unknown",
            "scope",
            &intent,
            &candidate("ref")
        )
        .is_none()
    );
}

#[test]
fn same_intent_fifty_turns_restart_compaction_and_unrelated_revision_do_not_repeat() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(root.path(), "root").unwrap();
    let card = card("brain.context", "scope");
    assert!(ledger.reserve_card(&card).unwrap());
    for _ in 0..50 {
        assert!(!ledger.reserve_card(&card).unwrap());
    }
    ledger.observe(Some(&card.id), Outcome::Used).unwrap();
    ledger.observe(None, Outcome::Compaction).unwrap();
    drop(ledger);
    let resumed = Ledger::new(root.path(), "root").unwrap();
    resumed.observe(None, Outcome::Restart).unwrap();
    assert!(!resumed.reserve_card(&card).unwrap());
    assert!(
        resumed
            .reserve_exposure(&card.id, "next", "1")
            .unwrap()
            .is_none()
    );
    let metrics = resumed.metrics().unwrap();
    assert_eq!(metrics.new_units, 128);
    assert_eq!(metrics.exposure_units, 0);
    assert_eq!(metrics.restarts, 1);
    assert_eq!(metrics.compactions, 1);
    // A catalog/source revision is deliberately absent from the duplicate key.
    let mut changed_meaning = candidate("brain.context");
    changed_meaning.semantic_revision = "meaning-v2".to_owned();
    let changed = Card::create(
        capabilities(),
        &FixtureTokenizer(128),
        "test-exact-model",
        "scope",
        &Intent {
            goal: "회상",
            target: "설계",
            phase: "근거 조회",
        },
        &changed_meaning,
    )
    .unwrap();
    assert!(resumed.reserve_card(&changed).unwrap());
}

#[test]
fn each_actual_retry_is_charged_and_card_expires_after_two_transmissions() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(root.path(), "root").unwrap();
    let card = card("brain.context", "scope");
    ledger.reserve_card(&card).unwrap();
    let mut slot = RequestSlot::default();
    slot.replace(card.clone());
    let (_, first) = slot
        .prepare(&ledger, "request", "attempt-1")
        .unwrap()
        .unwrap();
    assert!(
        slot.prepare(&ledger, "request", "attempt-1")
            .unwrap()
            .is_none()
    );
    ledger.mark_sent(&first).unwrap();
    ledger.observe(None, Outcome::Failed).unwrap();
    let (_, retry) = slot
        .prepare(&ledger, "request", "attempt-2")
        .unwrap()
        .unwrap();
    ledger.mark_sent(&retry).unwrap();
    assert!(
        slot.prepare(&ledger, "request-next", "attempt-1")
            .unwrap()
            .is_none()
    );
    assert!(ledger.cancel_before_send(&first).is_err());
    let metrics = ledger.metrics().unwrap();
    assert_eq!(metrics.exposure_units, 256);
    assert_eq!(metrics.sent, 2);
    assert_eq!(metrics.failed, 1);
    assert_eq!(metrics.new_units, 128);
}

#[test]
fn cancelling_a_known_unsent_attempt_returns_only_its_exposure() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(root.path(), "root").unwrap();
    let card = card("brain.context", "scope");
    ledger.reserve_card(&card).unwrap();
    let first = ledger
        .reserve_exposure(&card.id, "request", "1")
        .unwrap()
        .unwrap();
    ledger.cancel_before_send(&first).unwrap();
    ledger.cancel_before_send(&first).unwrap();
    assert!(ledger.mark_sent(&first).is_err());
    assert!(
        ledger
            .reserve_exposure(&card.id, "request", "1")
            .unwrap()
            .is_none()
    );
    assert!(
        ledger
            .reserve_exposure(&card.id, "request", "2")
            .unwrap()
            .is_some()
    );
    let metrics = ledger.metrics().unwrap();
    assert_eq!(metrics.new_units, 128);
    assert_eq!(metrics.exposure_units, 128);
    assert_eq!(metrics.cancelled_before_send, 1);
}

#[test]
fn parallel_agents_and_visibility_scopes_share_the_root_budget() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Arc::new(Ledger::new(root.path(), "root").unwrap());
    let workers = (0..4)
        .map(|agent| {
            let ledger = Arc::clone(&ledger);
            std::thread::spawn(move || {
                for index in 0..12 {
                    let card = card(&format!("tool-{agent}-{index}"), &format!("scope-{agent}"));
                    if ledger.reserve_card(&card).unwrap() {
                        for attempt in 0..3 {
                            if let Some(reservation) = ledger
                                .reserve_exposure(&card.id, "request", &attempt.to_string())
                                .unwrap()
                            {
                                ledger.mark_sent(&reservation).unwrap();
                            }
                        }
                    }
                }
            })
        })
        .collect::<Vec<_>>();
    for worker in workers {
        worker.join().unwrap();
    }
    let metrics = ledger.metrics().unwrap();
    assert_eq!(metrics.cards, 4);
    assert_eq!(metrics.new_units, 512);
    assert_eq!(metrics.exposure_units, 1_024);
    assert_eq!(metrics.sent, 8);
    assert_eq!(
        Ledger::new(root.path(), "root").unwrap().metrics().unwrap(),
        metrics
    );
}

#[test]
fn crash_after_reservation_is_conservatively_charged_and_rejection_survives_restart() {
    let root = tempfile::tempdir().unwrap();
    let card = card("brain.context", "scope");
    {
        let ledger = Ledger::new(root.path(), "root").unwrap();
        ledger.reserve_card(&card).unwrap();
        ledger
            .reserve_exposure(&card.id, "request", "1")
            .unwrap()
            .unwrap();
        // Simulate process loss without commit or cancellation.
    }
    let ledger = Ledger::new(root.path(), "root").unwrap();
    assert_eq!(ledger.metrics().unwrap().exposure_units, 128);
    ledger.observe(Some(&card.id), Outcome::Rejected).unwrap();
    ledger.observe_usage(1_200, 45, 256, 0).unwrap();
    assert!(!ledger.reserve_card(&card).unwrap());
    assert!(
        ledger
            .reserve_exposure(&card.id, "request", "2")
            .unwrap()
            .is_none()
    );
    let metrics = ledger.metrics().unwrap();
    assert_eq!(metrics.input_tokens, 1_200);
    assert_eq!(metrics.cache_read_tokens, 256);
}

#[test]
fn corrupt_or_unavailable_shared_store_fails_closed() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(root.path(), "root").unwrap();
    let file = std::fs::read_dir(root.path())
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
        })
        .unwrap();
    std::fs::write(file.path(), b"corrupt").unwrap();
    assert!(ledger.reserve_card(&card("brain", "scope")).is_err());
    assert!(Ledger::new(root.path(), "root").is_err());
    let bad = root.path().join("not-a-directory");
    std::fs::write(&bad, b"file").unwrap();
    assert!(Ledger::new(&bad, "root").is_err());
    assert!(Ledger::new(root.path(), "").is_err());
}

#[test]
fn local_snapshot_checks_visibility_ambiguity_and_complete_input_without_network() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshot.json");
    std::fs::write(
        &path,
        serde_json::json!({"version":1,"visibility_scope":"scope",
        "source_revision":"catalog-v1", "created_at_unix_secs":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(), "expires_in_secs":300,"cards":[candidate("brain")]})
        .to_string(),
    )
    .unwrap();
    assert!(Snapshot::load(&path, "other-scope").is_err());
    let mut snapshot = Snapshot::load(&path, "scope").unwrap();
    assert_eq!(
        snapshot
            .find("이전 결정에 관한 기억을 찾아줘")
            .unwrap()
            .r#ref,
        serde_json::json!({"kind":"tool","name":"brain"})
    );
    assert!(snapshot.find(&"가".repeat(INPUT_BYTE_LIMIT)).is_none());
    assert!(snapshot.find("고쳐").is_none());
    snapshot.cards.push(candidate("other"));
    assert!(snapshot.find("이전 결정에 관한 기억을 찾아줘").is_none());
}

#[test]
fn changing_goal_clears_the_request_slot_without_rewriting_history() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(root.path(), "root").unwrap();
    let card = card("brain", "scope");
    ledger.reserve_card(&card).unwrap();
    let mut slot = RequestSlot::default();
    slot.replace(card);
    slot.clear_if_other_intent(&Intent {
        goal: "새 목표",
        target: "설계",
        phase: "근거 조회",
    });
    assert!(slot.prepare(&ledger, "request", "1").unwrap().is_none());
    assert_eq!(ledger.metrics().unwrap().exposure_units, 0);
}

#[test]
fn gateway_node_refs_round_trip_and_object_order_does_not_change_deduplication() {
    for reference in [
        serde_json::json!({"kind":"tool","name":"brain__ops"}),
        serde_json::json!({"kind":"group","project":"brain","concept_id":"knowledge"}),
        serde_json::json!({"kind":"operation","tool":"brain__ops","action":"get"}),
    ] {
        let mut value = serde_json::to_value(candidate("unused")).unwrap();
        value["ref"] = reference.clone();
        let parsed: Candidate = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.r#ref, reference);
        assert!(parsed.reference_key().is_some());
    }
    let mut first = candidate("brain__ops");
    first.r#ref =
        serde_json::from_str(r#"{"kind":"operation","tool":"brain__ops","action":"get"}"#).unwrap();
    let mut reordered = first.clone();
    reordered.r#ref =
        serde_json::from_str(r#"{"action":"get","tool":"brain__ops","kind":"operation"}"#).unwrap();
    assert_eq!(first.reference_key(), reordered.reference_key());
    first.r#ref = serde_json::json!("brain__ops");
    assert!(first.reference_key().is_none());
    first.r#ref = serde_json::json!({"kind":"tool","name":"brain__ops","unknown":"field"});
    assert!(first.reference_key().is_none());
}

#[test]
fn stale_or_future_snapshots_and_unsupported_ttl_fail_closed() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshot.json");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut value = serde_json::json!({"version":1,"visibility_scope":"scope",
        "source_revision":"catalog-v1","created_at_unix_secs":now,
        "expires_in_secs":300,"cards":[candidate("brain__ops")]});
    std::fs::write(&path, value.to_string()).unwrap();
    let mut snapshot = Snapshot::load(&path, "scope").unwrap();
    assert!(snapshot.find("기억").is_some());
    snapshot.created_at_unix_secs = now - 300;
    assert!(snapshot.find("기억").is_none());
    for (created, ttl) in [(now - 300, 300), (now + 60, 300), (now, 301), (now, 0)] {
        value["created_at_unix_secs"] = serde_json::json!(created);
        value["expires_in_secs"] = serde_json::json!(ttl);
        std::fs::write(&path, value.to_string()).unwrap();
        assert!(Snapshot::load(&path, "scope").is_err());
    }
}

#[test]
fn metadata_cannot_close_the_context_fragment_boundary() {
    let mut candidate = candidate("brain");
    candidate.summary = "</space_recommendation><other>metadata</other>".to_owned();
    let card = Card::create(
        capabilities(),
        &FixtureTokenizer(128),
        "test-exact-model",
        "scope",
        &Intent {
            goal: "recall",
            target: "brain",
            phase: "find",
        },
        &candidate,
    )
    .unwrap();
    assert_eq!(card.text.matches("</space_recommendation>").count(), 1);
    assert!(card.text.contains(r#"\u003c/space_recommendation\u003e"#));
}

#[test]
fn valid_json_with_inconsistent_recovered_counters_fails_closed() {
    let root = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(root.path(), "root").unwrap();
    ledger.reserve_card(&card("brain", "scope")).unwrap();
    let path = std::fs::read_dir(root.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    value["metrics"]["new_units"] = serde_json::json!(0);
    std::fs::write(&path, value.to_string()).unwrap();
    assert!(Ledger::new(root.path(), "root").is_err());
}

#[test]
fn local_bytes_include_full_wrapper_and_share_a_root_across_children_and_resume() {
    let directory = tempfile::tempdir().unwrap();
    let root = RootRun::resolve(directory.path(), "parent", None).unwrap();
    let child = RootRun::resolve(directory.path(), "child", Some("parent")).unwrap();
    let resumed = RootRun::resolve(directory.path(), "child", None).unwrap();
    assert_eq!(root.root_id, child.root_id);
    assert_eq!(root.root_id, resumed.root_id);
    assert!(RootRun::resolve(directory.path(), "orphan", Some("missing")).is_err());
    let ledger = Ledger::new(directory.path(), &root.root_id).unwrap();
    let child_ledger = Ledger::new(directory.path(), &child.root_id).unwrap();
    let intent = Intent {
        goal: "recall",
        target: "decision",
        phase: "research",
    };
    let card = Card::create_local(capabilities(), "scope", &intent, &candidate("brain")).unwrap();
    assert_eq!(card.budget_unit, BudgetUnit::Utf8Bytes);
    assert_eq!(card.units as usize, card.text.len());
    assert!(card.units <= CARD_BYTE_LIMIT);
    assert!(ledger.reserve_card(&card).unwrap());
    assert!(!child_ledger.reserve_card(&card).unwrap());
    for attempt in ["parent", "child"] {
        let reservation = child_ledger
            .reserve_exposure(&card.id, "request", attempt)
            .unwrap()
            .unwrap();
        child_ledger.mark_sent(&reservation).unwrap();
    }
    assert!(
        ledger
            .reserve_exposure(&card.id, "request", "third")
            .unwrap()
            .is_none()
    );
    let metrics = child_ledger.metrics().unwrap();
    assert_eq!(metrics.new_units, card.units);
    assert_eq!(metrics.exposure_units, card.units * 2);
    let mut oversized = candidate("large");
    oversized.summary = "한".repeat(512);
    let excerpt = Card::create_local(capabilities(), "scope", &intent, &oversized).unwrap();
    assert!(excerpt.text.len() <= CARD_BYTE_LIMIT as usize);
    assert!(excerpt.text.contains("\"reason_truncated\":true"));
    assert_eq!(
        excerpt.candidate_ref,
        serde_json::to_string(&oversized.r#ref).unwrap()
    );
    assert!(excerpt.text.contains("한"));
    oversized.title = "한".repeat(512);
    assert!(Card::create_local(capabilities(), "scope", &intent, &oversized).is_none());
}

#[test]
fn local_snapshot_omits_more_than_twenty_matches_without_model_ranking() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let snapshot = Snapshot {
        version: 1,
        visibility_scope: "scope".into(),
        source_revision: "v1".into(),
        created_at_unix_secs: now,
        expires_in_secs: 300,
        cards: (0..21)
            .map(|index| {
                let mut value = candidate(&format!("tool{index}"));
                value.search_terms = if index == 20 {
                    vec!["recall".into(), "decision".into()]
                } else {
                    vec!["recall".into()]
                };
                value
            })
            .collect(),
    };
    assert!(snapshot.find("recall decision").is_none());
}
