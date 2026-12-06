use super::Candidate;
use super::INPUT_BYTE_LIMIT;
use anyhow::Context;
use anyhow::ensure;
use serde::Deserialize;
use std::io::Read;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

const SNAPSHOT_BYTE_LIMIT: u64 = 4 * 1_024 * 1_024;
const LOOKUP_DEADLINE: Duration = Duration::from_millis(150);
const SNAPSHOT_TTL_LIMIT: u64 = 300;

#[derive(Debug, Deserialize)]
pub struct Snapshot {
    pub version: u32,
    pub visibility_scope: String,
    pub source_revision: String,
    pub created_at_unix_secs: u64,
    pub expires_in_secs: u64,
    pub cards: Vec<Candidate>,
}

impl Snapshot {
    /// Only an already-published local snapshot is accepted. No refresh is attempted.
    pub fn load(path: &Path, expected_scope: &str) -> anyhow::Result<Self> {
        let started = Instant::now();
        let file = std::fs::File::open(path).context("open recommendation snapshot")?;
        ensure!(
            file.metadata()?.len() <= SNAPSHOT_BYTE_LIMIT,
            "snapshot too large"
        );
        let mut bytes = Vec::new();
        file.take(SNAPSHOT_BYTE_LIMIT + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= SNAPSHOT_BYTE_LIMIT,
            "snapshot too large"
        );
        let snapshot: Self = serde_json::from_slice(&bytes)?;
        ensure!(snapshot.version == 1, "unsupported snapshot version");
        ensure!(
            snapshot.visibility_scope == expected_scope,
            "snapshot visibility mismatch"
        );
        ensure!(
            !snapshot.source_revision.is_empty(),
            "missing snapshot revision"
        );
        ensure!(snapshot.is_fresh(), "snapshot expired or clock invalid");
        // Check elapsed work; synchronous filesystem IO itself has no hard deadline.
        ensure!(
            started.elapsed() <= LOOKUP_DEADLINE,
            "snapshot read deadline"
        );
        Ok(snapshot)
    }

    fn is_fresh(&self) -> bool {
        let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return false;
        };
        self.expires_in_secs > 0
            && self.expires_in_secs <= SNAPSHOT_TTL_LIMIT
            && now
                .as_secs()
                .checked_sub(self.created_at_unix_secs)
                .is_some_and(|age| age < self.expires_in_secs)
    }

    /// Explicit goal/target/phase comes from existing host state. This matcher does not
    /// claim to infer intent from arbitrary conversation or truncated input.
    pub fn find(&self, input: &str) -> Option<&Candidate> {
        if input.is_empty() || input.len() > INPUT_BYTE_LIMIT || !self.is_fresh() {
            return None;
        }
        let started = Instant::now();
        let query = input.to_lowercase();
        let mut best = None;
        let mut best_score = 0;
        let mut ambiguous = false;
        let mut matched = 0;
        for card in &self.cards {
            if started.elapsed() > LOOKUP_DEADLINE {
                return None;
            }
            if card.availability != "ready"
                || card.reference_key().is_none()
                || card.search_terms.len() > 64
            {
                continue;
            }
            let mut score = 0;
            for term in &card.search_terms {
                if started.elapsed() > LOOKUP_DEADLINE {
                    return None;
                }
                let term = term.trim();
                if term.len() <= 512
                    && term.chars().count() >= 2
                    && query.contains(&term.to_lowercase())
                {
                    score += 1;
                }
            }
            if score > 0 {
                matched += 1;
                if matched > 20 {
                    return None;
                }
            }
            if score > best_score {
                best = Some(card);
                best_score = score;
                ambiguous = false;
            } else if score > 0 && score == best_score {
                ambiguous = true;
            }
        }
        // Keep only the winner; equal matches are omitted without another model call.
        (!ambiguous).then_some(best).flatten()
    }
}
