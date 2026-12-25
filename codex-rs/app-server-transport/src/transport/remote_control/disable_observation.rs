//! Owns the opt-in probe records of a disable request.

// Default-off observations of the actual disable owner, not public send clocks.
// Full digests bind the private workload's request/account identities without
// recording credentials, account names or message bodies.
pub(super) struct DisableObservation(u64);

impl DisableObservation {
    pub(super) fn new(request_id: Option<&str>) -> Option<Self> {
        let request_id = request_id?;
        let probe = codex_protocol::timing::client_probe::enabled();
        if !probe {
            return None;
        }
        let observation = Self(codex_protocol::timing::client_probe::key(request_id));
        observation.record(700, Some(request_id), false);
        Some(observation)
    }

    pub(super) fn record(&self, stage: u64, identity: Option<&str>, committed: bool) {
        use sha2::Digest;
        let values = identity
            .map(|identity| {
                let digest = sha2::Sha256::digest(identity.as_bytes());
                let (words, _) = digest.as_slice().as_chunks::<8>();
                std::array::from_fn(|index| u64::from_be_bytes(words[index]))
            })
            .unwrap_or([0, 0, 0, u64::from(committed)]);
        codex_protocol::timing::client_probe::record(
            stage, 0, u64::from(committed), 0, self.0, values,
        );
    }
}
