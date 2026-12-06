//! Local Space recommendations. Temporary context never enters conversation history.
use crate::client_common::Prompt;
use crate::context::ContextualUserFragment;
use crate::context::SpaceRecommendation;
use codex_api::GuardedRequestBody;
use codex_api::RequestAttemptPermit;
use codex_api::RequestBodyGuard;
use codex_hooks::space_recommendation::Capabilities;
use codex_hooks::space_recommendation::Card;
use codex_hooks::space_recommendation::Intent;
use codex_hooks::space_recommendation::Ledger;
use codex_hooks::space_recommendation::Outcome;
use codex_hooks::space_recommendation::Reservation;
use codex_hooks::space_recommendation::RootRun;
use codex_hooks::space_recommendation::Snapshot;
use codex_protocol::ThreadId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use serde_json::Value;
use serde_json::json;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) fn live_codex_capabilities() -> Capabilities {
    Capabilities {
        prompt_input: true,
        context_injection: true,
        request_scoped_context: true,
        exact_token_count: false,
        usage_observation: true,
        transport_reservations: true,
        shared_root_identity: true,
        atomic_shared_ledger: true,
        restart_recovery: true,
    }
}

/// Local diagnostics, never repeated in model context. Live binding/cache/storage
/// availability is checked per request; compiled support is not a connection claim.
pub fn space_recommendation_status() -> Value {
    json!({
        "default_mode":"bounded_local", "budget_unit":"utf8_bytes",
        "card_byte_limit":512, "new_byte_limit":2048, "exposure_byte_limit":4096,
        "card_limit":4, "physical_attempts_per_card":2,
        "additional_remote_count_requests":0, "additional_model_requests":0,
        "bounded_local":"requires_live_local_gateway_snapshot_and_writable_root_ledger",
        "strict_token_budget":live_codex_capabilities().status(),
        "usage_source":"provider_response_completed; whole_root_run_not_estimated_savings",
        "hard_filesystem_deadline":false,
    })
}

pub(crate) fn root_ledger(
    home: &Path,
    thread: ThreadId,
    parent: Option<ThreadId>,
    resumed: bool,
) -> Option<Ledger> {
    let directory = home.join("space-recommendations");
    let parent = parent.map(|id| id.to_string());
    let result = (|| -> anyhow::Result<Ledger> {
        let root = RootRun::resolve(&directory, &thread.to_string(), parent.as_deref())?;
        let ledger = Ledger::new(&directory, &root.root_id)?;
        if resumed {
            ledger.observe(None, Outcome::Restart)?;
        }
        Ok(ledger)
    })();
    match result {
        Ok(ledger) => Some(ledger),
        Err(error) => {
            tracing::debug!(%error, "Space root ledger unavailable");
            None
        }
    }
}

/// One sampling request may expose at most one card. Each physical retry reserves
/// separately through RequestBodyGuard; a later sampling request cannot revive it.
pub(crate) struct LiveRecommendation {
    ledger: Ledger,
    card: Card,
}

impl LiveRecommendation {
    pub(crate) fn discover(
        ledger: &Ledger,
        binding: &codex_mcp::McpBinding,
        prompt: &Prompt,
    ) -> Option<Arc<Self>> {
        // Strict token mode is opt-in and unsupported hosts skip silently.
        if std::env::var("CODEX_SPACE_RECOMMENDATION_MODE")
            .ok()
            .as_deref()
            == Some("strict_token_budget")
        {
            return None;
        }
        let goal = latest_goal(&prompt.input)?;
        let normalized = goal.trim().to_lowercase();
        if ["계속", "계속해", "진행해", "continue", "go on"].contains(&normalized.as_str())
            || ["추천하지", "추천 그만", "do not recommend"]
                .iter()
                .any(|term| normalized.contains(term))
        {
            return None;
        }
        let configured = codex_mcp::configured_mcp_servers(binding.config());
        let mut found = None;
        for tool in binding
            .tools()
            .iter()
            .filter(|tool| tool.tool.name == "search")
        {
            let server = &tool.server_name;
            let local = configured.get(server).is_some_and(|config| {
                matches!(
                    config.transport,
                    codex_config::McpServerTransportConfig::Stdio { .. }
                )
            });
            if !local
                || binding.prepare_call(server, "search").is_none()
                || binding.prepare_call(server, "execute").is_none()
                || binding
                    .tools()
                    .iter()
                    .filter(|tool| &tool.server_name == server)
                    .count()
                    != 2
            {
                continue;
            }
            let Ok(value) = serde_json::to_value(&tool.tool) else {
                continue;
            };
            let Some((path, scope)) = snapshot_descriptor(&value) else {
                continue;
            };
            let Ok(snapshot) = Snapshot::load(&path, scope) else {
                continue;
            };
            let Some(candidate) = snapshot.find(&goal) else {
                continue;
            };
            let intent = Intent {
                goal: &normalized,
                target: "gateway_catalog",
                phase: "user_request",
            };
            let Some(card) =
                Card::create_local(live_codex_capabilities(), scope, &intent, candidate)
            else {
                continue;
            };
            if found.is_some() {
                return None;
            } // No arbitrary choice between gateways.
            found = Some(card);
        }
        let card = found?;
        if !ledger.reserve_card(&card).ok()? {
            return None;
        }
        Some(Arc::new(Self {
            ledger: ledger.clone(),
            card,
        }))
    }

    #[cfg(test)]
    pub(crate) fn for_test(ledger: Ledger, card: Card) -> Arc<Self> {
        Arc::new(Self { ledger, card })
    }
}

fn snapshot_descriptor(tool: &Value) -> Option<(PathBuf, &str)> {
    let descriptor = tool.get("_meta")?.get("space_recommendation_snapshot")?;
    if descriptor.get("version")?.as_u64()? != 1 {
        return None;
    }
    let path = PathBuf::from(descriptor.get("path")?.as_str()?);
    let scope = descriptor.get("visibility_scope")?.as_str()?;
    (path.is_absolute() && !scope.is_empty()).then_some((path, scope))
}

fn latest_goal(input: &[ResponseItem]) -> Option<String> {
    input.iter().rev().find_map(|item| {
        let ResponseItem::Message { role, content, .. } = item else {
            return None;
        };
        if role != "user" {
            return None;
        }
        let texts = content
            .iter()
            .filter_map(|content| {
                if crate::context::is_contextual_user_fragment(content) {
                    return None;
                }
                match content {
                    ContentItem::InputText { text } => Some(text.as_str()),
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        let text = texts.join("\n");
        (!text.trim().is_empty()).then_some(text)
    })
}

impl RequestBodyGuard for LiveRecommendation {
    fn prepare(&self, baseline: &[u8]) -> Option<GuardedRequestBody> {
        let mut value: Value = serde_json::from_slice(baseline).ok()?;
        // Both HTTP /responses and WS response.create use an input array.
        let input = value.get_mut("input")?.as_array_mut()?;
        let fragment: ResponseItem = SpaceRecommendation(self.card.text.clone())
            .render_fragment()
            .into();
        input.push(serde_json::to_value(fragment).ok()?);
        let body = codex_client::EncodedJsonBody::encode(&value).ok()?;
        let attempt = uuid::Uuid::new_v4().to_string();
        let reservation = self
            .ledger
            .reserve_exposure(&self.card.id, "physical_send", &attempt)
            .ok()??;
        Some(GuardedRequestBody {
            body,
            permit: Box::new(Permit {
                ledger: self.ledger.clone(),
                reservation,
                committed: false,
            }),
        })
    }
}

struct Permit {
    ledger: Ledger,
    reservation: Reservation,
    committed: bool,
}
impl RequestAttemptPermit for Permit {
    fn commit(&mut self) -> bool {
        self.committed = self.ledger.mark_sent(&self.reservation).is_ok();
        self.committed
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.ledger.cancel_before_send(&self.reservation);
        }
    }
}

#[cfg(test)]
#[path = "space_recommendation_tests.rs"]
mod tests;
