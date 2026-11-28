//! Main agent daemon binary

use clap::Parser;
use smotra::{Agent, AgentConfig, Claim, Endpoint, Result};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use tracing::{error, info};

#[derive(Parser)]
#[command(name = "smotra")]
#[command(about = "Smotra Agent - Distributed monitoring daemon", long_about = None)]
#[command(version)]
struct Cli {
    /// Configuration file path
    #[arg(short, long, default_value = "config.toml")]
    config: PathBuf,

    /// Log level (trace, debug, info, warn, error)
    #[arg(short, long, default_value = "info")]
    log_level: String,

    /// Write logs to a file (append mode) instead of stdout.
    /// Useful when not running under systemd or when a persistent log file is preferred.
    #[arg(long)]
    log_file: Option<PathBuf>,

    /// Generate default configuration and exit
    #[arg(long)]
    gen_config: bool,
}

/// Builds a tracing subscriber configured with local-timezone RFC 3339 timestamps.
fn build_tracing_subscriber<W>(
    filter: tracing_subscriber::EnvFilter,
    ansi: bool,
    writer: W,
) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'writer> tracing_subscriber::fmt::MakeWriter<'writer> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_timer(tracing_subscriber::fmt::time::ChronoLocal::rfc_3339())
        .with_target(true)
        .with_thread_ids(true)
        .with_line_number(true)
        .with_ansi(ansi)
        .with_writer(writer)
        .finish()
}

/// Initializes the tracing subscriber.
///
/// Timestamps are formatted in the host's local timezone using RFC 3339.
/// When `log_file` is provided, logs are appended to that file with ANSI disabled.
/// When logging to stdout, ANSI colours are enabled only when stdout is a TTY so
/// that journal entries (under systemd `StandardOutput=journal`) remain clean.
/// `RUST_LOG` environment variable takes precedence over `log_level`.
fn init_tracing(log_level: &str, log_file: Option<&Path>) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(log_level));

    if let Some(path) = log_file {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap_or_else(|e| panic!("Failed to open log file {}: {}", path.display(), e));

        let subscriber = build_tracing_subscriber(filter, false, std::sync::Mutex::new(file));
        tracing_subscriber::util::SubscriberInitExt::init(subscriber);
    } else {
        let subscriber =
            build_tracing_subscriber(filter, std::io::stderr().is_terminal(), std::io::stdout);
        tracing_subscriber::util::SubscriberInitExt::init(subscriber);
    }
}

/// Generates a default configuration file at `path` with a sample endpoint and exits.
async fn generate_config(path: &Path) -> Result<()> {
    let mut config = AgentConfig::default();
    config
        .endpoints
        .push(Endpoint::new("8.8.8.8").with_tags(vec!["DNS".to_string(), "google".to_string()]));
    config.save_to_file_secure(path).await?;
    info!("Generated default configuration at: {}", path.display());
    Ok(())
}

/// Loads the configuration from `path`.
/// Exits the process with an error message if the file does not exist.
async fn load_config(path: &Path) -> Result<AgentConfig> {
    if !path.exists() {
        info!("Configuration file not found at: {}", path.display());
        info!("Generating default configuration ...");
        generate_config(path).await?;
    }

    info!("Loading configuration from: {}", path.display());
    AgentConfig::from_file(path).map_err(|e| {
        error!("Failed to load configuration: {}", e);
        e
    })
}

/// Ensures the agent is claimed.
///
/// If the server API key is already present in `config`, this is a no-op.
/// Otherwise, it runs the interactive claiming workflow, applies the result
/// to `config`, and persists the updated config to `config_path`.
async fn ensure_claimed(config: &mut AgentConfig, config_path: &Path) -> Result<()> {
    if config.server.url.is_empty() {
        error!("Server URL not configured. Please set 'server.url' in the configuration file.");
        std::process::exit(1);
    }

    info!("Starting agent claiming workflow, due to missing API key ...");

    let claim = Claim::new(config);
    let claim_result = claim.run().await.map_err(|e| {
        error!("Claiming workflow failed: {}", e);
        e
    })?;

    info!("Claiming workflow completed successfully");
    info!("Agent ID: {}", claim_result.agent_id);

    config.apply_claim_result(claim_result);
    config.save_to_file_secure(config_path).await?;
    info!("Configuration saved to: {}", config_path.display());

    Ok(())
}

/// Validates config, logs a summary, then creates and runs the agent.
fn print_info(config: &AgentConfig) -> Result<()> {
    config.validate().map_err(|e| {
        error!("Configuration validation failed: {}", e);
        e
    })?;

    info!("Configuration loaded successfully");
    info!("Agent ID: {}", config.agent_id);
    info!("Tags: {:?}", config.tags);
    info!("Monitoring {} endpoints", config.endpoints.len());

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    init_tracing(&cli.log_level, cli.log_file.as_deref());

    if cli.gen_config {
        return generate_config(&cli.config).await;
    }

    // Scoping is only to make sure that config is dropped before we start the agent,
    // since Agent::new() will re-open the config file for reading and writing
    {
        let mut config = load_config(&cli.config).await?;
        if config.server.is_claim_required() {
            ensure_claimed(&mut config, &cli.config).await?;
        }
        print_info(&config)?;
    }

    info!("Starting the agent, version: {}", env!("CARGO_PKG_VERSION"));

    let agent = Agent::new(cli.config)?;
    agent.start().await.map_err(|e| {
        error!("Agent error: {}", e);
        e
    })?;

    info!("Agent stopped gracefully");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    mod generate_config_tests {
        use super::*;

        #[tokio::test]
        async fn creates_file_at_given_path() {
            let dir = tempdir().unwrap();
            let path = dir.path().join("config.toml");

            let result = generate_config(&path).await;

            assert!(result.is_ok(), "generate_config should succeed");
            assert!(path.exists(), "config file should be created");
        }

        #[tokio::test]
        async fn written_file_is_valid_config() {
            let dir = tempdir().unwrap();
            let path = dir.path().join("config.toml");

            generate_config(&path).await.unwrap();

            let config = AgentConfig::from_file(&path);
            assert!(
                config.is_ok(),
                "generated file should parse as valid Config"
            );
        }

        #[tokio::test]
        async fn generated_config_has_sample_endpoint() {
            let dir = tempdir().unwrap();
            let path = dir.path().join("config.toml");

            generate_config(&path).await.unwrap();

            let config = AgentConfig::from_file(&path).unwrap();
            assert!(
                !config.endpoints.is_empty(),
                "generated config should contain at least one sample endpoint"
            );
        }
    }

    mod load_config_tests {
        use super::*;

        #[tokio::test]
        async fn loads_valid_config_file() {
            let dir = tempdir().unwrap();
            let path = dir.path().join("config.toml");
            generate_config(&path).await.unwrap();

            let result = load_config(&path).await;

            assert!(
                result.is_ok(),
                "load_config should succeed for a valid file"
            );
        }

        #[tokio::test]
        async fn returns_error_for_malformed_toml() {
            let dir = tempdir().unwrap();
            let path = dir.path().join("bad.toml");
            std::fs::write(&path, b"not valid toml ][[[").unwrap();

            let result = load_config(&path).await;

            assert!(
                result.is_err(),
                "load_config should fail for malformed TOML"
            );
        }
    }

    mod tracing_tests {
        use super::*;
        use std::io;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

        impl io::Write for SharedBuffer {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedBuffer {
            type Writer = SharedBuffer;

            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        /// Verifies that the tracing subscriber emits RFC 3339 timestamps using the host's local timezone offset.
        #[test]
        fn formats_timestamps_in_local_timezone() {
            let buffer = SharedBuffer::default();
            let filter = tracing_subscriber::EnvFilter::new("info");
            let subscriber = build_tracing_subscriber(filter, false, buffer.clone());

            let expected_offset = *chrono::Local::now().offset();

            tracing::subscriber::with_default(subscriber, || {
                info!("local timezone test");
            });

            let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
            let timestamp_token = output
                .split_whitespace()
                .next()
                .expect("log line should start with a timestamp");

            let parsed =
                chrono::DateTime::parse_from_rfc3339(timestamp_token).unwrap_or_else(|e| {
                    panic!("timestamp '{timestamp_token}' should be valid RFC 3339: {e}")
                });

            assert_eq!(
                *parsed.offset(),
                expected_offset,
                "timestamp '{timestamp_token}' should use the host's local timezone offset ({expected_offset})"
            );
        }
    }
}
