use std::io::Write;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use iolite_server::config::Config;
use iolite_server::{Server, Timings, backup};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    version,
    about = "An inbox relay, a push server, a scheduler, a file server and a relay of calls for private messages on Nostr"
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
    /// Write the keys, the inboxes, the push subscriptions, the messages to send later and the blocks to
    /// the standard output. Not the messages nor the files that are here.
    Backup,
    /// Read a backup from the standard input, into an empty data folder.
    Restore,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,nostr_lmdb=warn"));
    // They write the addresses of the users.
    for quiet in ["turn=off", "stun=off", "webrtc_util=off"] {
        filter = filter.add_directive(quiet.parse()?);
    }
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        // A backup goes to the standard output.
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let config = Config::load(&cli.config)?;
    match cli.command {
        Command::Run => run(config).await,
        Command::CheckConfig => {
            config.check_apns_keys()?;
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
    let server = Server::open(config.clone(), Timings::default()).await?;
    tracing::info!("listening on {}", server.addr);
    if server.relay.is_some() {
        tracing::info!("inbox relay: {}", config.relay_url()?);
    }
    if config.push.enabled {
        tracing::info!("push server: {}", config.push_url());
    }
    if let Some(scheduler) = &server.scheduler {
        tracing::info!("scheduler: {}", scheduler.address());
    }
    if server.files.is_some() {
        tracing::info!("file server: {}", config.http_url());
    }
    if let Some(turn) = &server.turn {
        tracing::info!("relay of calls: {}", turn.addresses().join(" "));
    }
    if !config.admins.is_empty() {
        tracing::info!("admin: {}", config.admin_url());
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
