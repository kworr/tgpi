use std::path::PathBuf;

use clap::Parser;

/// tgpi — Telegram bridge for the Pi coding agent.
#[derive(Parser, Debug)]
#[command(name = "tgpi", version = crate::version::VERSION, about, long_about = None)]
pub struct Cli {
    /// Path to the TOML configuration file
    #[arg(short = 'c', long = "config", value_name = "PATH")]
    pub config: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_flag_accepts_short_and_long_forms() {
        let cli = Cli::try_parse_from(["tgpi", "-c", "/tmp/tgpi.toml"]).expect("short config");
        assert_eq!(cli.config, Some(PathBuf::from("/tmp/tgpi.toml")));

        let cli =
            Cli::try_parse_from(["tgpi", "--config", "/tmp/other.toml"]).expect("long config");
        assert_eq!(cli.config, Some(PathBuf::from("/tmp/other.toml")));

        let cli = Cli::try_parse_from(["tgpi"]).expect("default invocation");
        assert!(cli.config.is_none());
    }

    #[test]
    fn start_is_the_default_and_subcommands_are_gone() {
        assert!(Cli::try_parse_from(["tgpi", "start"]).is_err());
        assert!(Cli::try_parse_from(["tgpi", "gateway"]).is_err());
        assert!(Cli::try_parse_from(["tgpi", "setup"]).is_err());
        assert!(Cli::try_parse_from(["tgpi", "status"]).is_err());
    }
}
