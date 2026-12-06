//! Separate target so unrelated suite merge conflicts do not prevent this verification.

use anyhow::Result;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;

#[test]
fn absent_gateway_snapshot_sends_no_recommendation_or_extra_model_request() -> Result<()> {
    core_test_support::test_codex::run_test_with_large_stack(
        "absent_gateway_snapshot_sends_no_recommendation_or_extra_model_request",
        || async {
            skip_if_no_network!(Ok(()));
            let status = codex_core::space_recommendation_status();
            assert_eq!(status["default_mode"], "bounded_local");
            assert_eq!(
                status["strict_token_budget"]["blocked_reasons"],
                serde_json::json!(["exact_model_tokenizer"])
            );

            let server = start_mock_server().await;
            let requests = mount_sse_sequence(
                &server,
                vec![
                    sse(vec![
                        ev_response_created("first"),
                        ev_assistant_message("msg-1", "확인했습니다"),
                        ev_completed_with_tokens("first", 200),
                    ]),
                    sse(vec![
                        ev_response_created("second"),
                        ev_assistant_message("msg-2", "계속합니다"),
                        ev_completed_with_tokens("second", 240),
                    ]),
                ],
            )
            .await;
            let test = test_codex()
                .with_config(|config| {
                    config.include_environment_context = false;
                })
                .build_with_auto_env(&server)
                .await?;
            test.submit_turn("이전 설계 결정의 근거를 찾아줘").await?;
            test.submit_turn("같은 작업을 계속해줘").await?;
            let sent = requests.requests();
            assert_eq!(
                sent.len(),
                2,
                "the recommendation gate must not call another model"
            );
            for request in sent {
                assert!(!request.has_content_kinds(&["space.request_recommendation"]));
                assert!(
                    !request
                        .body_json()
                        .to_string()
                        .contains("<space_recommendation>")
                );
                assert!(
                    !request
                        .body_json()
                        .to_string()
                        .contains("exact_model_tokenizer")
                );
            }
            Ok(())
        },
    )
}

// A real stdio MCP process supplies the frozen two-tool surface and descriptor.
// It performs no tools/call; recommendation discovery must stay local.
const GATEWAY: &str = r#"
import json, sys
for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    if "id" not in request: continue
    if method == "initialize":
        result = {"protocolVersion":request["params"]["protocolVersion"],
          "capabilities":{"tools":{}},"serverInfo":{"name":"space-test","version":"1"}}
    elif method == "tools/list":
        schema = {"type":"object","properties":{}}
        result = {"tools":[{"name":"search","inputSchema":schema,"_meta":{
          "space_recommendation_snapshot":{"version":1,"path":sys.argv[1],"visibility_scope":"model-scope"}}},
          {"name":"execute","inputSchema":schema}]}
    elif method == "tools/call":
        raise RuntimeError("automatic recommendation must not call an upstream")
    else: result = {}
    print(json.dumps({"jsonrpc":"2.0","id":request["id"],"result":result}), flush=True)
"#;

#[test]
fn frozen_gateway_snapshot_reaches_only_the_first_outbound_request() -> Result<()> {
    core_test_support::test_codex::run_test_with_large_stack(
        "frozen_gateway_snapshot_reaches_only_the_first_outbound_request",
        || async {
            skip_if_no_network!(Ok(()));
            core_test_support::skip_if_wine_exec!(Ok(()), "fixture requires host Python");
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("recommendations.json");
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs();
            std::fs::write(
                &path,
                serde_json::json!({"version":1,"visibility_scope":"model-scope",
                "source_revision":"catalog-v1","created_at_unix_secs":now,"expires_in_secs":300,
                "cards":[{"ref":{"kind":"tool","name":"brain.context"},"title":"Recall",
                  "summary":"Find prior decisions","availability":"ready","semantic_revision":"card-v1",
                  "search_terms":["이전 설계"]}]})
                .to_string(),
            )?;
            let server = start_mock_server().await;
            let requests = mount_sse_sequence(
                &server,
                vec![
                    sse(vec![
                        ev_response_created("first"),
                        ev_assistant_message("m1", "확인했습니다"),
                        ev_completed_with_tokens("first", 200),
                    ]),
                    sse(vec![
                        ev_response_created("second"),
                        ev_assistant_message("m2", "계속합니다"),
                        ev_completed_with_tokens("second", 240),
                    ]),
                ],
            )
            .await;
            let fixture_path = path.to_string_lossy().into_owned();
            let test = test_codex()
                .with_config(move |config| {
                    config.include_environment_context = false;
                    config.mcp_servers.set(serde_json::from_value(serde_json::json!({"space":{
                    "command": if cfg!(windows) { "python" } else { "python3" },
                    "args":["-u","-c",GATEWAY,fixture_path], "default_tools_approval_mode":"approve"
                }})).unwrap()).unwrap();
                })
                .build_with_auto_env(&server)
                .await?;
            core_test_support::wait_for_mcp_server(&test.codex, "space").await?;
            test.submit_turn("이전 설계 결정을 찾아줘").await?;
            test.submit_turn("이전 설계 결정을 찾아줘").await?;
            let sent = requests.requests();
            assert_eq!(sent.len(), 2, "no additional model request");
            assert!(
                sent[0]
                    .body_json()
                    .to_string()
                    .contains("<space_recommendation>")
            );
            assert!(
                !sent[1]
                    .body_json()
                    .to_string()
                    .contains("<space_recommendation>")
            );
            let states = std::fs::read_dir(test.config.codex_home.join("space-recommendations"))?
                .filter_map(std::result::Result::ok)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("space-recommendations-")
                        && entry
                            .path()
                            .extension()
                            .is_some_and(|extension| extension == "json")
                })
                .map(|entry| std::fs::read(entry.path()))
                .collect::<std::io::Result<Vec<_>>>()?;
            assert_eq!(states.len(), 1);
            let state: serde_json::Value = serde_json::from_slice(&states[0])?;
            assert_eq!(state["metrics"]["budget_unit"], "utf8_bytes");
            assert_eq!(state["metrics"]["sent"], 1);
            assert_eq!(state["metrics"]["input_tokens"], 440);
            assert_eq!(state["metrics"]["skipped"]["duplicate"], 1);
            Ok(())
        },
    )
}
