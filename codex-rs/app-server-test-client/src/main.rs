use anyhow::Result;
use tokio::runtime::Builder;

fn main() -> Result<()> {
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let result = runtime.block_on(codex_app_server_test_client::run());
    // Cancellation may leave a native blocking lookup in Tokio's blocking pool.
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
    result
}
