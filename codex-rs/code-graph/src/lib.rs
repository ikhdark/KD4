//! A graph of the symbols of a source tree and how they use each other, kept in step with
//! the files on disk. It answers questions that text search cannot: which symbol a use
//! means, what reaches it, and what a change touches.

pub mod facts;
pub mod flow;
pub mod graph;
pub mod index;
pub mod packages;
pub mod queries;
pub mod runtime;

mod extract;
mod focus;
mod link;
mod members;
mod scopes;
mod search;
mod types;

/// Threads for one index. Other work on the machine keeps the rest.
fn workers() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from).div_ceil(2).clamp(1, 16)
}
