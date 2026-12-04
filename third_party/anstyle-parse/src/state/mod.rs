//! ANSI escape code parsing state machine

#[cfg(test)]
mod codegen;
mod definitions;
mod table;

#[cfg(test)]
pub(crate) use definitions::pack;
pub(crate) use definitions::unpack;
pub use definitions::Action;
pub use definitions::State;

/// Transition to next [`State`]
///
/// [`State::Anywhere`] in the result means the active state does not change.
/// [`State::Utf8`] and [`Action::BeginUtf8`] require out-of-band character
/// accumulation: the byte table does not decode a character or resume Ground.
/// Use [`crate::Parser`] with the `utf8` feature for arbitrary input bytes.
///
/// When using the byte table directly with validated UTF-8, take complete
/// non-ASCII characters from the input in Ground rather than passing their
/// bytes through the table. Leave the state in Ground in that case. Pass
/// ASCII, and bytes in escape/control-string states, to the byte table as
/// usual. This only decodes text in Ground; it does not change the protocol's
/// rules for high bytes in control strings.
///
/// ```
/// use anstyle_parse::state::{state_change, Action, State};
///
/// let mut state = State::Ground;
/// let mut text = String::new();
/// let mut csi = Vec::new();
/// for ch in "é中🦀Z\x1b[31m!".chars() {
///     if state == State::Ground && !ch.is_ascii() {
///         text.push(ch);
///         continue;
///     }
///     for &byte in ch.encode_utf8(&mut [0; 4]).as_bytes() {
///         let (next, action) = state_change(state, byte);
///         if next != State::Anywhere {
///             state = next;
///         }
///         match action {
///             Action::Print => text.push(char::from(byte)),
///             Action::CsiDispatch => csi.push(byte),
///             _ => (),
///         }
///     }
/// }
/// assert_eq!(text, "é中🦀Z!");
/// assert_eq!(csi, b"m");
/// assert_eq!(state, State::Ground);
/// ```
#[inline]
pub const fn state_change(state: State, byte: u8) -> (State, Action) {
    // Handle state changes in the anywhere state before evaluating changes
    // for current state.
    let mut change = state_change_(State::Anywhere, byte);
    if change == 0 {
        change = state_change_(state, byte);
    }

    // Unpack into a state and action
    unpack(change)
}

#[inline]
const fn state_change_(state: State, byte: u8) -> u8 {
    let state_idx = state as usize;
    let byte_idx = byte as usize;

    table::STATE_CHANGES[state_idx][byte_idx]
}
