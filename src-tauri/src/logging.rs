use std::path::Path;

use anyhow::{Result, anyhow};
use tracing_subscriber::EnvFilter;

pub fn init(log_dir: &Path) -> Result<()> {
    let appender = tracing_appender::rolling::never(log_dir, "app.log");
    let (writer, guard) = tracing_appender::non_blocking(appender);
    // The guard flushes buffered logs on process exit. Leaking it keeps the
    // writer alive for the lifetime of this desktop process.
    Box::leak(Box::new(guard));

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .with_ansi(false)
        .try_init()
        .map_err(|err| anyhow!("initialize logging: {err}"))?;
    Ok(())
}
