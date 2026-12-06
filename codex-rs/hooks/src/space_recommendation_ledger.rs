use super::BudgetUnit;
use super::CARD_LIMIT;
use super::Card;
use super::REQUEST_LIMIT;
use super::digest;
use anyhow::Context;
use anyhow::ensure;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

const LOCK_DEADLINE: Duration = Duration::from_millis(150);
const LEDGER_BYTE_LIMIT: u64 = 256 * 1_024;

#[derive(Debug, Default, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Metrics {
    pub budget_unit: Option<BudgetUnit>,
    pub new_units: u32,
    pub exposure_units: u32,
    pub cards: u32,
    pub reservations: u64,
    pub sent: u64,
    pub cancelled_before_send: u64,
    pub failed: u64,
    pub used: u64,
    pub rejected: u64,
    pub restarts: u64,
    pub compactions: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub skipped: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Copy)]
pub enum Outcome {
    Failed,
    Used,
    Rejected,
    Restart,
    Compaction,
}

#[derive(Debug, Clone)]
pub struct Reservation {
    key: String,
}

/// A root run owns one file and one lock, across all agents and visibility scopes.
/// Uncertain reservations survive crashes as charged exposure, never as free budget.
#[derive(Debug, Clone)]
pub struct Ledger {
    path: PathBuf,
    root_digest: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct State {
    version: u32,
    root_digest: String,
    metrics: Metrics,
    cards: BTreeMap<String, CardRecord>,
    attempts: BTreeMap<String, Attempt>,
}

#[derive(Debug, Deserialize, Serialize)]
struct CardRecord {
    visibility_scope: String,
    intent_digest: String,
    candidate_ref: String,
    semantic_revision: String,
    units: u32,
    active: bool,
    requests: u32,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
enum AttemptStatus {
    Reserved,
    Sent,
    Cancelled,
}

#[derive(Debug, Deserialize, Serialize)]
struct Attempt {
    card_id: String,
    status: AttemptStatus,
    units: u32,
}

impl Ledger {
    pub fn new(directory: &Path, root_run_id: &str) -> anyhow::Result<Self> {
        ensure!(!root_run_id.is_empty(), "missing root run identity");
        let root_digest = digest(&[root_run_id]);
        let ledger = Self {
            path: directory.join(format!("space-recommendations-{root_digest}.json")),
            root_digest,
        };
        // Prove the common store is writable and recoverable before enabling a slot.
        ledger.update(|_| Ok(()))?;
        Ok(ledger)
    }

    pub fn reserve_card(&self, card: &Card) -> anyhow::Result<bool> {
        ensure!(
            card.units > 0 && card.units <= card.budget_unit.limits().0,
            "invalid card budget units"
        );
        self.update(|state| {
            ensure!(
                state
                    .metrics
                    .budget_unit
                    .is_none_or(|unit| unit == card.budget_unit),
                "root budget unit mismatch"
            );
            state.metrics.budget_unit = Some(card.budget_unit);
            if state.cards.contains_key(&card.id) {
                state.skip("duplicate");
                return Ok(false);
            }
            if state.metrics.cards >= CARD_LIMIT
                || state.metrics.new_units + card.units > card.budget_unit.limits().1
            {
                state.skip("new_budget");
                return Ok(false);
            }
            state.metrics.cards += 1;
            state.metrics.new_units += card.units;
            state.cards.insert(
                card.id.clone(),
                CardRecord {
                    visibility_scope: card.visibility_scope.clone(),
                    intent_digest: card.intent_digest.clone(),
                    candidate_ref: card.candidate_ref.clone(),
                    semantic_revision: card.semantic_revision.clone(),
                    units: card.units,
                    active: true,
                    requests: 0,
                },
            );
            Ok(true)
        })
    }

    pub fn reserve_exposure(
        &self,
        card_id: &str,
        request_id: &str,
        attempt_id: &str,
    ) -> anyhow::Result<Option<Reservation>> {
        ensure!(
            !request_id.is_empty() && !attempt_id.is_empty(),
            "missing transmission identity"
        );
        let key = digest(&[card_id, request_id, attempt_id]);
        self.update(|state| {
            if state.attempts.contains_key(&key) {
                state.skip("duplicate_delivery");
                return Ok(None);
            }
            let Some(card) = state.cards.get_mut(card_id) else {
                state.skip("unreserved_card");
                return Ok(None);
            };
            if !card.active || card.requests >= REQUEST_LIMIT {
                state.skip("expired");
                return Ok(None);
            }
            if state.metrics.exposure_units + card.units
                > state
                    .metrics
                    .budget_unit
                    .context("missing budget unit")?
                    .limits()
                    .2
            {
                state.skip("exposure_budget");
                return Ok(None);
            }
            card.requests += 1;
            state.metrics.exposure_units += card.units;
            state.metrics.reservations += 1;
            state.attempts.insert(
                key.clone(),
                Attempt {
                    card_id: card_id.to_owned(),
                    status: AttemptStatus::Reserved,
                    units: card.units,
                },
            );
            Ok(Some(Reservation { key: key.clone() }))
        })
    }

    /// Call immediately before send. Once committed, failure does not refund exposure.
    pub fn mark_sent(&self, reservation: &Reservation) -> anyhow::Result<()> {
        self.update(|state| {
            let attempt = state
                .attempts
                .get_mut(&reservation.key)
                .context("unknown reservation")?;
            ensure!(
                attempt.status != AttemptStatus::Cancelled,
                "cancelled transmission"
            );
            if attempt.status == AttemptStatus::Reserved {
                attempt.status = AttemptStatus::Sent;
                state.metrics.sent += 1;
            }
            Ok(())
        })
    }

    /// Only a caller that knows transmission has not started may return this reservation.
    pub fn cancel_before_send(&self, reservation: &Reservation) -> anyhow::Result<()> {
        self.update(|state| {
            let attempt = state
                .attempts
                .get_mut(&reservation.key)
                .context("unknown reservation")?;
            ensure!(
                attempt.status != AttemptStatus::Sent,
                "sent transmission cannot be refunded"
            );
            if attempt.status == AttemptStatus::Reserved {
                attempt.status = AttemptStatus::Cancelled;
                state.metrics.exposure_units -= attempt.units;
                state.metrics.cancelled_before_send += 1;
                let card = state
                    .cards
                    .get_mut(&attempt.card_id)
                    .context("missing reserved card")?;
                card.requests -= 1;
            }
            Ok(())
        })
    }

    /// Resolving a card suppresses it permanently for this intent/ref/semantic revision.
    pub fn observe(&self, card_id: Option<&str>, outcome: Outcome) -> anyhow::Result<()> {
        self.update(|state| {
            match outcome {
                Outcome::Failed => state.metrics.failed += 1,
                Outcome::Used => state.metrics.used += 1,
                Outcome::Rejected => state.metrics.rejected += 1,
                Outcome::Restart => state.metrics.restarts += 1,
                Outcome::Compaction => state.metrics.compactions += 1,
            }
            if matches!(outcome, Outcome::Used | Outcome::Rejected)
                && let Some(card) = card_id.and_then(|id| state.cards.get_mut(id))
            {
                card.active = false;
            }
            Ok(())
        })
    }

    /// Provider-observed values; callers must not pass local byte estimates as usage.
    pub fn observe_usage(
        &self,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
    ) -> anyhow::Result<()> {
        self.update(|state| {
            state.metrics.input_tokens = state.metrics.input_tokens.saturating_add(input);
            state.metrics.output_tokens = state.metrics.output_tokens.saturating_add(output);
            state.metrics.cache_read_tokens =
                state.metrics.cache_read_tokens.saturating_add(cache_read);
            state.metrics.cache_write_tokens =
                state.metrics.cache_write_tokens.saturating_add(cache_write);
            Ok(())
        })
    }

    pub fn metrics(&self) -> anyhow::Result<Metrics> {
        self.update(|state| Ok(state.metrics.clone()))
    }

    fn update<T>(&self, action: impl FnOnce(&mut State) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let parent = self.path.parent().context("ledger has no parent")?;
        std::fs::create_dir_all(parent)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.path.with_extension("lock"))?;
        let deadline = Instant::now() + LOCK_DEADLINE;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "recommendation ledger unavailable: {error}"
                    ));
                }
            }
        }
        let mut state = if self.path.exists() {
            ensure!(
                std::fs::metadata(&self.path)?.len() <= LEDGER_BYTE_LIMIT,
                "ledger too large"
            );
            let state: State = serde_json::from_slice(&std::fs::read(&self.path)?)?;
            ensure!(
                state.version == 2 && state.root_digest == self.root_digest,
                "ledger identity mismatch"
            );
            state.validate()?;
            state
        } else {
            State {
                version: 2,
                root_digest: self.root_digest.clone(),
                metrics: Metrics::default(),
                cards: BTreeMap::new(),
                attempts: BTreeMap::new(),
            }
        };
        let result = action(&mut state)?;
        state.validate()?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut temp, &state)?;
        temp.flush()?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path).map_err(|error| error.error)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        // Dropping the separate, stable lock file releases the cross-process lock.
        drop(lock);
        Ok(result)
    }
}

impl State {
    fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            self.cards.len() <= CARD_LIMIT as usize,
            "invalid card count"
        );
        ensure!(
            self.cards.is_empty() || self.metrics.budget_unit.is_some(),
            "missing recovered budget unit"
        );
        let limits = self.metrics.budget_unit.unwrap_or_default().limits();
        let mut new_units = 0_u32;
        let mut exposure_units = 0_u32;
        let mut sent = 0_u64;
        let mut cancelled = 0_u64;
        let mut requests = BTreeMap::<&str, u32>::new();
        for (id, card) in &self.cards {
            ensure!(
                card.units > 0 && card.units <= limits.0 && card.requests <= REQUEST_LIMIT,
                "invalid recovered card"
            );
            ensure!(
                *id == digest(&[
                    &card.visibility_scope,
                    &card.intent_digest,
                    &card.candidate_ref,
                    &card.semantic_revision
                ]),
                "invalid recovered card identity"
            );
            new_units += card.units;
            requests.insert(id, 0);
        }
        for attempt in self.attempts.values() {
            let card = self
                .cards
                .get(&attempt.card_id)
                .context("unknown recovered card")?;
            ensure!(attempt.units == card.units, "invalid recovered exposure");
            if attempt.status == AttemptStatus::Cancelled {
                cancelled += 1;
                continue;
            }
            let count = requests
                .get_mut(attempt.card_id.as_str())
                .context("unknown request card")?;
            *count += 1;
            ensure!(
                *count <= REQUEST_LIMIT,
                "invalid recovered request lifetime"
            );
            exposure_units += attempt.units;
            if attempt.status == AttemptStatus::Sent {
                sent += 1;
            }
        }
        for (id, count) in requests {
            ensure!(
                self.cards[id].requests == count,
                "inconsistent recovered request count"
            );
        }
        ensure!(
            new_units <= limits.1
                && exposure_units <= limits.2
                && self.metrics.cards as usize == self.cards.len()
                && self.metrics.new_units == new_units
                && self.metrics.exposure_units == exposure_units
                && self.metrics.reservations == self.attempts.len() as u64
                && self.metrics.sent == sent
                && self.metrics.cancelled_before_send == cancelled,
            "inconsistent recovered budget"
        );
        Ok(())
    }

    fn skip(&mut self, reason: &str) {
        let counter = self.metrics.skipped.entry(reason.to_owned()).or_default();
        *counter = counter.saturating_add(1);
    }
}
