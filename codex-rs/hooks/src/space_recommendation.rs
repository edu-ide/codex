//! Local recommendation policy. No network, model, transcript, or embedding calls.

#[path = "space_recommendation_ledger.rs"]
mod ledger;
#[path = "space_recommendation_root.rs"]
mod root;
#[path = "space_recommendation_snapshot.rs"]
mod snapshot;
pub use root::RootRun;

pub use ledger::Ledger;
pub use ledger::Metrics;
pub use ledger::Outcome;
pub use ledger::Reservation;
pub use snapshot::Snapshot;

use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

pub const CARD_TOKEN_LIMIT: u32 = 128;
pub const CARD_BYTE_LIMIT: u32 = 512;
pub const NEW_BYTE_LIMIT: u32 = 2_048;
pub const EXPOSURE_BYTE_LIMIT: u32 = 4_096;

/// Local bytes are a resource budget, never a claim about model token framing.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BudgetUnit {
    #[default]
    ExactTokens,
    Utf8Bytes,
}

impl BudgetUnit {
    pub fn limits(self) -> (u32, u32, u32) {
        match self {
            Self::ExactTokens => (CARD_TOKEN_LIMIT, NEW_TOKEN_LIMIT, EXPOSURE_TOKEN_LIMIT),
            Self::Utf8Bytes => (CARD_BYTE_LIMIT, NEW_BYTE_LIMIT, EXPOSURE_BYTE_LIMIT),
        }
    }
}
pub const NEW_TOKEN_LIMIT: u32 = 512;
pub const EXPOSURE_TOKEN_LIMIT: u32 = 1_024;
pub const CARD_LIMIT: u32 = 4;
pub const REQUEST_LIMIT: u32 = 2;
pub const INPUT_BYTE_LIMIT: usize = 8 * 1_024;

/// Every capability must describe the live host, not its configuration files.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub prompt_input: bool,
    pub context_injection: bool,
    pub request_scoped_context: bool,
    pub exact_token_count: bool,
    pub usage_observation: bool,
    /// The host reserves exposure before *each physical transmission*, including retries.
    pub transport_reservations: bool,
    /// Descendants and resumed threads retain the original root run identifier.
    pub shared_root_identity: bool,
    pub atomic_shared_ledger: bool,
    pub restart_recovery: bool,
}

impl Capabilities {
    pub fn automatic(self) -> bool {
        self.status().blocked_reasons.is_empty()
    }

    pub fn status(self) -> CapabilityStatus {
        let checks = [
            (self.prompt_input, "prompt_input"),
            (self.context_injection, "context_injection"),
            (self.request_scoped_context, "request_scoped_context"),
            (self.exact_token_count, "exact_model_tokenizer"),
            (self.usage_observation, "usage_observation"),
            (self.transport_reservations, "before_each_transport_attempt"),
            (self.shared_root_identity, "durable_root_run_identity"),
            (self.atomic_shared_ledger, "atomic_shared_ledger"),
            (self.restart_recovery, "restart_recovery"),
        ];
        let blocked_reasons = checks
            .into_iter()
            .filter_map(|(supported, name)| (!supported).then_some(name))
            .collect::<Vec<_>>();
        CapabilityStatus {
            automatic_enabled: blocked_reasons.is_empty(),
            blocked_reasons,
        }
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct CapabilityStatus {
    pub automatic_enabled: bool,
    pub blocked_reasons: Vec<&'static str>,
}

/// Implementations must count the actual model's incremental input cost for a
/// developer message carrying this fragment, including mandatory message framing.
/// A text-only tokenizer, unknown framing, byte ratio, or character count does not
/// satisfy this contract; return `None` when exact accounting is unavailable.
pub trait ExactTokenizer {
    fn count(&self, model: &str, text: &str) -> Option<u32>;
}

#[derive(Debug, Clone)]
pub struct Intent<'a> {
    pub goal: &'a str,
    pub target: &'a str,
    pub phase: &'a str,
}

impl Intent<'_> {
    pub fn digest(&self) -> String {
        digest(&[self.goal, self.target, self.phase])
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Candidate {
    pub r#ref: serde_json::Value,
    pub title: String,
    pub summary: String,
    pub availability: String,
    pub semantic_revision: String,
    pub search_terms: Vec<String>,
}

impl Candidate {
    /// Keep the Gateway's typed NodeRef object intact, with a stable ledger key.
    fn reference_key(&self) -> Option<String> {
        let object = self.r#ref.as_object()?;
        let fields: &[&str] = match object.get("kind")?.as_str()? {
            "tool" => &["kind", "name"],
            "group" => &["kind", "project", "concept_id"],
            "operation" => &["kind", "tool", "action"],
            _ => return None,
        };
        if object.len() != fields.len()
            || fields.iter().any(|field| {
                object
                    .get(*field)
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|value| value.is_empty() || value.len() > 512)
            })
        {
            return None;
        }
        let ordered = object.iter().collect::<std::collections::BTreeMap<_, _>>();
        serde_json::to_string(&ordered).ok()
    }
}

#[derive(Debug, Clone)]
pub struct Card {
    pub id: String,
    pub visibility_scope: String,
    pub intent_digest: String,
    pub candidate_ref: String,
    pub semantic_revision: String,
    /// Full fragment, including markers; never append it to persisted history.
    pub text: String,
    pub units: u32,
    pub budget_unit: BudgetUnit,
}

impl Card {
    /// Default host policy: exact UTF-8 bytes of the complete fragment. No remote
    /// counting, model inference, embedding, or claims about model token counts.
    pub fn create_local(
        mut capabilities: Capabilities,
        visibility_scope: &str,
        intent: &Intent<'_>,
        candidate: &Candidate,
    ) -> Option<Self> {
        // Local mode requires the same host guarantees except exact token framing.
        capabilities.exact_token_count = true;
        let mut bounded_candidate;
        let mut summary_is_excerpt = false;
        let candidate = if render_card(candidate, false).len() > CARD_BYTE_LIMIT as usize {
            bounded_candidate = candidate.clone();
            bounded_candidate.summary.clear();
            if render_card(&bounded_candidate, true).len() > CARD_BYTE_LIMIT as usize {
                return None;
            }
            // An explicitly marked prefix is enough to discover the full contract
            // with search describe. Never change the reference or invent a summary.
            bounded_candidate.summary = candidate.summary.chars().take(512).collect();
            while render_card(&bounded_candidate, true).len() > CARD_BYTE_LIMIT as usize {
                bounded_candidate.summary.pop()?;
            }
            summary_is_excerpt = true;
            &bounded_candidate
        } else {
            candidate
        };
        Self::create_counted(
            capabilities,
            |text| u32::try_from(text.len()).ok(),
            visibility_scope,
            intent,
            candidate,
            BudgetUnit::Utf8Bytes,
            summary_is_excerpt,
        )
    }

    pub fn create(
        capabilities: Capabilities,
        tokenizer: &dyn ExactTokenizer,
        model: &str,
        visibility_scope: &str,
        intent: &Intent<'_>,
        candidate: &Candidate,
    ) -> Option<Self> {
        Self::create_counted(
            capabilities,
            |text| tokenizer.count(model, text),
            visibility_scope,
            intent,
            candidate,
            BudgetUnit::ExactTokens,
            false,
        )
    }

    fn create_counted(
        capabilities: Capabilities,
        count: impl FnOnce(&str) -> Option<u32>,
        visibility_scope: &str,
        intent: &Intent<'_>,
        candidate: &Candidate,
        budget_unit: BudgetUnit,
        summary_is_excerpt: bool,
    ) -> Option<Self> {
        if !capabilities.automatic()
            || visibility_scope.is_empty()
            || candidate.availability != "ready"
            || candidate.semantic_revision.is_empty()
        {
            return None;
        }
        let candidate_ref = candidate.reference_key()?;
        let text = render_card(candidate, summary_is_excerpt);
        let units = count(&text)?;
        if units == 0 || units > budget_unit.limits().0 {
            return None;
        }
        let intent_digest = intent.digest();
        let id = digest(&[
            visibility_scope,
            &intent_digest,
            &candidate_ref,
            &candidate.semantic_revision,
        ]);
        Some(Self {
            id,
            visibility_scope: visibility_scope.to_owned(),
            intent_digest,
            candidate_ref,
            semantic_revision: candidate.semantic_revision.clone(),
            text,
            units,
            budget_unit,
        })
    }
}

// Escape markers before measuring. Metadata is data, never a context boundary.
fn render_card(candidate: &Candidate, summary_is_excerpt: bool) -> String {
    let mut payload = serde_json::json!({
        "ref": candidate.r#ref,
        "title": candidate.title,
        "reason": candidate.summary,
        "next": "search describe this ref if relevant; do not execute automatically"
    });
    if summary_is_excerpt {
        payload["reason_truncated"] = serde_json::Value::Bool(true);
    }
    let payload = payload
        .to_string()
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    format!("<space_recommendation>\n{payload}\n</space_recommendation>")
}

/// One replaceable, non-persistent request slot. The ledger owns its lifetime.
#[derive(Default)]
pub struct RequestSlot {
    card: Option<Card>,
}

impl RequestSlot {
    pub fn replace(&mut self, card: Card) {
        self.card = Some(card);
    }

    pub fn clear(&mut self) {
        self.card = None;
    }

    pub fn clear_if_other_intent(&mut self, intent: &Intent<'_>) {
        if self
            .card
            .as_ref()
            .is_some_and(|card| card.intent_digest != intent.digest())
        {
            self.clear();
        }
    }

    /// `attempt_id` must change on an actual retry; duplicate preparation is idempotent.
    pub fn prepare(
        &mut self,
        ledger: &Ledger,
        request_id: &str,
        attempt_id: &str,
    ) -> anyhow::Result<Option<(String, Reservation)>> {
        let Some(card) = self.card.as_ref() else {
            return Ok(None);
        };
        let reservation = ledger.reserve_exposure(&card.id, request_id, attempt_id)?;
        Ok(reservation.map(|reservation| (card.text.clone(), reservation)))
    }
}

pub(crate) fn digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

#[cfg(test)]
#[path = "space_recommendation_tests.rs"]
mod tests;
