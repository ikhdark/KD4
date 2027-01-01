//! Owns the compact form of a finished turn's timing that loaded threads keep in memory.

use codex_app_server_protocol_types::TurnTiming;

const LEVEL: i32 = 1;

/// Loaded threads keep the timing of every finished turn, but only full turn views and rare
/// recovery paths read one. Decoded, the evidence of one long turn is many times its JSON size.
pub struct PackedTiming(Form);

enum Form {
    Packed(Vec<u8>),
    /// A timing that could not be packed, which no reader may lose.
    Decoded(Box<TurnTiming>),
}

impl PackedTiming {
    pub fn new(timing: &TurnTiming) -> Self {
        Self(match pack(timing) {
            Ok(packed) => Form::Packed(packed),
            Err(error) => {
                tracing::debug!(%error, "keeping a turn timing unpacked");
                Form::Decoded(Box::new(timing.clone()))
            }
        })
    }

    pub fn timing(&self) -> Option<TurnTiming> {
        match &self.0 {
            Form::Packed(packed) => unpack(packed)
                .inspect_err(|error| tracing::warn!(%error, "a packed turn timing is unreadable"))
                .ok(),
            Form::Decoded(timing) => Some(timing.as_ref().clone()),
        }
    }
}

fn pack(timing: &TurnTiming) -> std::io::Result<Vec<u8>> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), LEVEL)?;
    serde_json::to_writer(&mut encoder, timing)?;
    let mut packed = encoder.finish()?;
    packed.shrink_to_fit();
    Ok(packed)
}

fn unpack(packed: &[u8]) -> std::io::Result<TurnTiming> {
    let decoder = zstd::stream::read::Decoder::new(packed)?;
    Ok(serde_json::from_reader(std::io::BufReader::new(decoder))?)
}