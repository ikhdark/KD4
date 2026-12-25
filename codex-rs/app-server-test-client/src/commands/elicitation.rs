//! Owns the elicitation lease commands.

use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use codex_app_server_protocol_types::ThreadDecrementElicitationParams;
use codex_app_server_protocol_types::ThreadIncrementElicitationParams;

use crate::Endpoint;
use crate::client::CodexClient;
use crate::client::HOLD_TOO_LONG;

fn increment_response(response: &impl std::fmt::Debug) -> String {
    format!("< thread/incrementElicitation response: {response:?}")
}

pub(super) fn thread_increment_elicitation(url: &str, thread_id: String) -> Result<()> {
    let endpoint = Endpoint::ConnectWs(url.to_string());
    let mut client = CodexClient::connect(&endpoint, &[])?;

    let initialize = client.initialize()?;
    println!("< initialize response: {initialize:?}");

    let response = client.thread_increment_elicitation(ThreadIncrementElicitationParams {
        thread_id,
        hold_dispatch: false,
    })?;
    println!("{}", increment_response(&response));

    Ok(())
}

fn decrement_response(response: &impl std::fmt::Debug) -> String {
    format!("< thread/decrementElicitation response: {response:?}")
}

pub(super) fn thread_decrement_elicitation(url: &str, thread_id: String, lease_id: String) -> Result<()> {
    let endpoint = Endpoint::ConnectWs(url.to_string());
    let mut client = CodexClient::connect(&endpoint, &[])?;

    let initialize = client.initialize()?;
    println!("< initialize response: {initialize:?}");

    let response = client.thread_decrement_elicitation(ThreadDecrementElicitationParams {
        thread_id,
        lease_id,
    })?;
    println!("{}", decrement_response(&response));

    Ok(())
}

pub(super) fn thread_hold_elicitation(url: &str, thread_id: String, hold_seconds: u64) -> Result<()> {
    let endpoint = Endpoint::ConnectWs(url.to_string());
    let mut client = CodexClient::connect(&endpoint, &[])?;
    client.observe_only = true;

    let initialize = client.initialize()?;
    println!("< initialize response: {initialize:?}");
    let hold_duration = Duration::from_secs(hold_seconds);
    // Check before acquiring a lease that could not be held as requested.
    Instant::now()
        .checked_add(hold_duration)
        .context(HOLD_TOO_LONG)?;
    let response = client.thread_increment_elicitation(ThreadIncrementElicitationParams {
        thread_id: thread_id.clone(),
        hold_dispatch: false,
    })?;
    println!("{}", increment_response(&response));
    client.service_lease_connection(hold_duration)?;
    let response = client.thread_decrement_elicitation(ThreadDecrementElicitationParams {
        thread_id,
        lease_id: response.lease_id,
    })?;
    println!("{}", decrement_response(&response));
    Ok(())
}
