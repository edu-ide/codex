//! Optional request-local additions, charged at every physical transport attempt.
//! A dropped, uncommitted permit must release its reservation. The baseline request
//! remains usable when preparation or commit fails.
use codex_client::EncodedJsonBody;

/// One local reservation; Drop cancels an uncommitted attempt.
pub trait RequestAttemptPermit: Send {
    /// Called immediately before transport I/O, after preparation and authentication.
    fn commit(&mut self) -> bool;
}

/// An ephemeral body and the reservation required to transmit it.
pub struct GuardedRequestBody {
    pub body: EncodedJsonBody,
    pub permit: Box<dyn RequestAttemptPermit>,
}

/// Produces request-local additions without changing the persisted baseline.
pub trait RequestBodyGuard: Send + Sync {
    /// Local only. `baseline` never contains the temporary addition.
    fn prepare(&self, baseline: &[u8]) -> Option<GuardedRequestBody>;
}
