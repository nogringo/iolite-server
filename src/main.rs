use std::io::Write;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use iolite_server::config::Config;
use iolite_server::{Server, Timings, backup};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    version,
    about = "An inbox relay and a push server for private messages on Nostr"
)]
struct Cli {
    /// Every command reads it.
    #[arg(short, long, global = true, default_value = "config.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server. The first start makes its keys.
    Run,
    /// Check the configuration, then exit.
    CheckConfig,
    /// Write the keys, the inboxes and the push subscriptions to the standard output. Not the messages.
    Backup,
    /// Read a backup from the standard input, into an empty data folder.
    Restore,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,nostr_lmdb=warn")),
        )
        // A backup goes to the standard output.
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let config = Config::load(&cli.config)?;
    match cli.command {
        Command::Run => run(config).await,
        Command::CheckConfig => {
            println!("configuration ok for {}", config.http_url());
            Ok(())
        }
        Command::Backup => {
            let backup = backup::save(&config.data_dir).await?;
            std::io::stdout().write_all(backup.text.as_bytes())?;
            eprintln!("saved the keys and {} events", backup.events);
            Ok(())
        }
        Command::Restore => {
            let text = std::io::read_to_string(std::io::stdin())?;
            let count = backup::restore(&text, &config.data_dir).await?;
            eprintln!(
                "restored the keys and {count} events in {}",
                config.data_dir.display()
            );
            Ok(())
        }
    }
}

async fn run(config: Config) -> anyhow::Result<()> {
    let (relay, push) = (config.relay.enabled, config.push.enabled);
    let (relay_url, push_url) = (config.relay_url()?, config.push_url());
    let server = Server::open(config, Timings::default()).await?;
    tracing::info!("listening on {}", server.addr);
    if relay {
        tracing::info!("inbox relay: {relay_url}");
    }
    if push {
        tracing::info!("push server: {push_url}");
    }
    server.run(shutdown_signal()).await?;
    tracing::info!("stopped");
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("cannot listen for SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
