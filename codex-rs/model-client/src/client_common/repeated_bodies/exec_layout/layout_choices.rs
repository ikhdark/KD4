//! Keeps one thread's layout choices while the exact bytes that decide them repeat.
//! Every request revisits its whole history, so without this each old output is
//! laid out again for each new request.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use sha2::Digest;
use sha2::Sha256;

use super::Packet;
use super::Reuse;

pub(super) type TextDigest = [u8; 32];

/// One request formats its history a few times: to price a retirement, for
/// admission, and for each rewrite it tries.
const PASSES_PER_GENERATION: u32 = 8;

pub(super) fn text_digest(text: &str) -> TextDigest {
    Sha256::digest(text.as_bytes()).into()
}

/// Covers every argument of `select`: the output, which layouts compete, and
/// the name and bytes of every owner in search order. Its limits are constants
/// and its tokenizer has one fixed vocabulary, so nothing else can change a choice.
/// An argument that does not follow from these must be added to the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct SelectionKey(TextDigest);

impl SelectionKey {
    /// For a protected or oversized output. No owner takes part, and the output alone decides
    /// which of the layouts that keep its fields compete.
    pub(super) fn receipts(text: &TextDigest) -> Self {
        Self(Sha256::new().chain_update([0u8]).chain_update(text).finalize().into())
    }

    pub(super) fn all<'a>(
        text: &TextDigest,
        owners: impl Iterator<Item = (&'a str, &'a TextDigest)>,
    ) -> Self {
        let mut hash = Sha256::new().chain_update([1u8]).chain_update(text);
        for (id, digest) in owners {
            hash.update((id.len() as u64).to_le_bytes());
            hash.update(id);
            hash.update(digest);
        }
        Self(hash.finalize().into())
    }
}

/// `None` records that no layout was worth sending.
type Choice = Option<(Box<str>, Reuse)>;

#[derive(Debug, Default)]
struct Generations {
    current: HashMap<SelectionKey, Choice>,
    previous: HashMap<SelectionKey, Choice>,
    passes: u32,
}

/// Owned by the thread. A choice that no pass of a whole generation used is
/// dropped, so this holds displays of the live history only.
#[derive(Debug, Default)]
pub struct LayoutChoices(Mutex<Generations>);

impl LayoutChoices {
    fn lock(&self) -> MutexGuard<'_, Generations> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Call before formatting a complete history.
    pub(crate) fn begin_pass(&self) {
        let mut generations = self.lock();
        generations.passes += 1;
        if generations.passes > PASSES_PER_GENERATION {
            generations.passes = 1;
            generations.previous = std::mem::take(&mut generations.current);
        }
    }

    /// Never holds the lock while choosing. Two passes that miss together only
    /// repeat the work.
    pub(super) fn reuse_or_select(
        &self,
        key: SelectionKey,
        select: impl FnOnce() -> Option<Packet>,
    ) -> Option<Packet> {
        {
            let mut generations = self.lock();
            if let Some(choice) = generations.previous.remove(&key) {
                generations.current.insert(key, choice);
            }
            if let Some(choice) = generations.current.get(&key) {
                return choice.as_ref().map(|(display, reuse)| Packet {
                    display: display.to_string(),
                    reuse: *reuse,
                });
            }
        }
        let packet = select();
        let choice = packet.as_ref().map(|packet| (Box::from(packet.display.as_str()), packet.reuse));
        self.lock().current.insert(key, choice);
        packet
    }
}
