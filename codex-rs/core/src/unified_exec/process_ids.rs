//! Owns issuing each numeric process handle at most once, with its keyed incarnation.

use std::collections::HashSet;

use rand::RngExt;
use rand::rng;
use sha2::Digest;
use sha2::Sha256;

const FIRST_PROCESS_ID: u32 = 1_000;

const PROCESS_ID_COUNT: u64 = (u32::MAX - FIRST_PROCESS_ID) as u64 + 1;

/// Issue every numeric handle at most once, without a tombstone per launch.
/// The random starting point separates independent managers' handle ranges;
/// restored IDs outside the issued range are explicitly skipped.
pub(super) struct ProcessIdHistory {
    start: u32,
    consumed: u64,
    restored: HashSet<u32>,
    incarnation_key: [u8; 32],
}

impl Default for ProcessIdHistory {
    fn default() -> Self {
        let mut rng = rng();
        Self {
            start: rng.random_range(FIRST_PROCESS_ID..=u32::MAX),
            consumed: 0,
            restored: HashSet::new(),
            incarnation_key: rng.random(),
        }
    }
}

impl ProcessIdHistory {
    pub(super) fn offset(&self, id: u32) -> Option<u64> {
        if id < FIRST_PROCESS_ID {
            return None;
        }
        let id = u64::from(id);
        let start = u64::from(self.start);
        Some((id + PROCESS_ID_COUNT - start) % PROCESS_ID_COUNT)
    }

    pub(super) fn exclude_restored(&mut self, id: u32) {
        // Already consumed candidates can never be reassigned. Don't invalidate
        // a handle that this manager already issued.
        if self.offset(id).is_some_and(|offset| offset >= self.consumed) {
            self.restored.insert(id);
        }
    }

    pub(super) fn allocate(&mut self) -> Option<u32> {
        let start = u64::from(self.start - FIRST_PROCESS_ID);
        while self.consumed < PROCESS_ID_COUNT {
            let id = FIRST_PROCESS_ID + ((start + self.consumed) % PROCESS_ID_COUNT) as u32;
            self.consumed += 1;
            if !self.restored.contains(&id) {
                return Some(id);
            }
        }
        None
    }

    pub(super) fn incarnation(&self, id: u32) -> uuid::Uuid {
        // The keyed digest over a fixed-width ID lets an issued incarnation
        // authenticate even after its output expires, without accepting IDs
        // paired with an arbitrary UUID. Only a stored process gets this tag.
        let digest = Sha256::new()
            .chain_update(self.incarnation_key)
            .chain_update(id.to_be_bytes())
            .finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&digest[..16]);
        uuid::Builder::from_random_bytes(bytes).into_uuid()
    }

    pub(super) fn issued_incarnation(&self, id: u32) -> Option<uuid::Uuid> {
        (self.offset(id)? < self.consumed && !self.restored.contains(&id))
            .then(|| self.incarnation(id))
    }
}
