//! Owns running long downloads outside the runtime, which waits for its own workers at shutdown.

/// An abandoned download leaves only private staging folders behind, so neither the
/// server's shutdown nor a cancelled request has to wait for it.
pub(super) async fn on_own_thread<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let _ = done.send(work());
        })
        .map_err(|err| format!("failed to start {name}: {err}"))?;
    result.await.map_err(|_| format!("{name} ended without a result"))
}