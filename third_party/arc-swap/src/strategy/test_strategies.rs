#![deprecated(note = "Only for internal testing. Do not use")]
#![allow(deprecated)] // We need to allow ourselves the stuff we deprecate here.
//! Some strategies for internal testing.
//!
//! # Warning
//!
//! They come with no guarantees of correctness, stability, performance or anything at all. *DO NOT
//! USE*.

use super::hybrid::{Config, HybridStrategy};

/// Config for no fast slots.
#[derive(Clone, Copy, Default)]
pub struct NoFastSlots;

impl Config for NoFastSlots {
    const USE_FAST: bool = false;
}

/// A strategy that bypasses the fast path to exercise the helping fallback.
#[deprecated(note = "Only for internal testing. Do not use")]
pub type FillFastSlots = HybridStrategy<NoFastSlots>;
