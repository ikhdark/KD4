//! `config_manager` loads effective configuration under the current policy generation.
//! `config_manager_service` implements the RPC views, redaction and persisted edits.

#![recursion_limit = "256"]
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod config_layer;
mod config_requirements;
pub use config_requirements::requirements as config_requirements_to_api;
pub mod config_manager;
pub mod config_manager_service;
pub mod config_warnings;
