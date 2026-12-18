//! Capability negotiation and process messages shared by execution backends.
//! Process launch, output replay and lifetime management belong to the execution server.

mod capabilities;
mod process_id;
mod messages;

pub use capabilities::*;
pub use messages::*;
pub use process_id::ProcessId;
