use clap::Parser;
use log::{info, warn};
use stacked_errors::StackableErr;

use tgpi::cli::Cli;
use tgpi::config;
use tgpi::version;

fn main() -> stacked_errors::Result<()> {
    let cli = Cli::parse();
    let (cfg, warnings) = config::load_config(cli.config.as_deref()).stack()?;

    // Proxy is configured on reqwest::Client in bot/mod.rs.
    // smol drives the executor; async-compat gives reqwest the tokio
    // reactor it needs underneath.
    smol::block_on(async_compat::Compat::new(async move {
        // Initialize logging with config log level.
        env_logger::Builder::new()
            .parse_filters(&cfg.log_level)
            .init();

        for warning in warnings {
            warn!("{warning}");
        }

        info!(
            "starting tgpi {} commit={} dirty={}",
            version::VERSION,
            version::COMMIT,
            version::DIRTY
        );
        info!(
            "loading configuration...: proxy={:?} log_level={}",
            cfg.proxy, cfg.log_level
        );
        info!(
            "configuration loaded: workspace={} allowed_users={}",
            cfg.workspace.display(),
            cfg.telegram_allowed_user_ids.len()
        );
        tgpi::bot::run(cfg).await
    }))
    .stack()?;

    Ok(())
}
