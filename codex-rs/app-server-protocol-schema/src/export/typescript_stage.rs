//! Owns the generation of the TypeScript tree before it is published.

use std::path::Path;
use std::path::PathBuf;
use std::thread;

use anyhow::Result;
use anyhow::anyhow;
use codex_app_server_protocol_types as types;
use ts_rs::TS;
use types::ClientNotification;
use types::ClientRequest;
use types::ServerNotification;
use types::ServerRequest;
use types::export_client_responses;
use types::export_server_responses;

use super::GenerateTsOptions;
use super::ensure_dir;
use super::formatter::run_prettier;
use super::typescript::filter_experimental_ts;
use super::typescript::generate_index_ts;
use super::typescript::normalize_ts_files;
use super::typescript::prepare_ts_with_header;
use super::typescript;

pub(super) fn generate_ts_files(out_dir: &Path, options: GenerateTsOptions) -> Result<()> {
    let v2_out_dir = out_dir.join("v2");
    ensure_dir(out_dir)?;
    ensure_dir(&v2_out_dir)?;

    let config = ts_rs::Config::from_env().with_out_dir(out_dir).with_large_int("number");
    types::JSONRPCMessage::export_all(&config)?;
    types::JSONRPCRequest::export_all(&config)?;
    types::JSONRPCNotification::export_all(&config)?;
    types::JSONRPCResponse::export_all(&config)?;
    types::JSONRPCError::export_all(&config)?;
    ClientRequest::export_all(&config)?;
    export_client_responses(out_dir)?;
    ClientNotification::export_all(&config)?;

    ServerRequest::export_all(&config)?;
    export_server_responses(out_dir)?;
    ServerNotification::export_all(&config)?;
    types::StdioConnectionRetiredNotification::export_all(&config)?;

    types::OverloadErrorData::export_all(&config)?;
    types::PluginRemoteErrorData::export_all(&config)?;
    types::ThreadErrorData::export_all(&config)?;

    if !options.experimental_api {
        filter_experimental_ts(out_dir)?;
    }

    typescript::apply_wire_constraints(&v2_out_dir, options.experimental_api)?;

    if options.generate_indices {
        generate_index_ts(out_dir, Some(&v2_out_dir))?;
        generate_index_ts(&v2_out_dir, None)?;
    }

    Ok(())
}

pub(super) fn finish_ts_export(
    ts_files: &[PathBuf],
    prettier: Option<&Path>,
    options: GenerateTsOptions,
) -> Result<()> {
    let prettier = prettier.filter(|_| options.run_prettier && !ts_files.is_empty());
    if options.ensure_headers {
        let worker_count = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(ts_files.len().max(1));
        let chunk_size = ts_files.len().div_ceil(worker_count);
        thread::scope(|scope| -> Result<()> {
            let mut workers = Vec::new();
            for chunk in ts_files.chunks(chunk_size.max(1)) {
                workers.push(scope.spawn(move || -> Result<()> {
                    for file in chunk {
                        prepare_ts_with_header(file, prettier.is_none())?;
                    }
                    Ok(())
                }));
            }

            for worker in workers {
                worker.join().map_err(|payload| {
                    let message = payload
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| payload.downcast_ref::<&str>().copied())
                        .unwrap_or("non-string panic payload");
                    anyhow!("TypeScript header worker panicked: {message}")
                })??;
            }

            Ok(())
        })?;
    }

    // Prettier sees the header before formatting, as on the separate-pass path.
    if let Some(prettier_bin) = prettier {
        run_prettier(prettier_bin, ts_files)?;
    }

    if !options.ensure_headers || prettier.is_some() {
        normalize_ts_files(ts_files)?;
    }

    Ok(())
}
