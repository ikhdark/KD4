//! Starts a cold Cargo build from the dependencies that earlier builds already compiled.
//!
//! Agents build in fresh target directories, and each one compiles the same unchanged
//! dependencies again. Cargo names a compiled unit by everything that went into it, so a unit
//! of the same name from another target directory is the same unit. This crate only offers
//! such units; Cargo still checks each of them and compiles whatever does not fit.

mod cargo_launch;
mod donors;
mod lockfile;
mod recipe;
mod seed;
mod units;

pub use cargo_launch::CargoBuild;
pub use cargo_launch::CargoLaunch;
pub use seed::SeedOutcome;
pub use seed::SeedReport;
pub use seed::seed;
