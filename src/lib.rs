pub mod admin;
pub mod backup;
pub mod blocks;
pub mod config;
pub mod files;
pub mod http;
pub mod keys;
pub mod limits;
pub mod metrics;
pub mod relay;
pub mod scheduler;
pub mod turn;

use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use nostr::types::Timestamp;
use nostr_push_server::PushServer;
use scheduler_dvm::Dvm;
use tokio::net::TcpListener;

use crate::blocks::Blocks;
use crate::config::Config;
use crate::files::FileServer;
use crate::http::AppState;
use crate::keys::Keys;
use crate::metrics::Metrics;
use crate::relay::InboxRelay;
use crate::turn::TurnServer;

const PURGE_EVERY: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, Default)]
pub struct Timings {
    pub callbacks: relay::Timings,
    pub push: nostr_push_server::delivery::Timings,
    pub files: files::Timings,
}

pub struct Server {
    pub addr: SocketAddr,
    pub relay: Option<Arc<InboxRelay>>,
    pub scheduler: Option<Arc<Dvm>>,
    pub files: Option<Arc<FileServer>>,
    pub turn: Option<Arc<TurnServer>>,
    listener: TcpListener,
    state: AppState,
}

impl Server {
    pub async fn open(config: Config, timings: Timings) -> anyhow::Result<Self> {
        // nostr-sdk brings one TLS library and reqwest another: rustls wants one to be chosen.
        // An error only says that one is there already.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        create_data_dir(&config.data_dir)?;
        let keys = Keys::load_or_create(&config.data_dir)?;
        let blocks = Arc::new(Blocks::load(&config.data_dir)?);
        let metrics = Arc::new(Metrics::default());
        let push = match config.push.enabled {
            true => {
                let mut settings = config.push_settings();
                // Apple devices keep their subscriptions: without the key, relays hear 202, not 404.
                if let Err(error) = config.check_apns_keys() {
                    tracing::error!("Apple devices get no notification: {error:#}");
                    settings.apns = None;
                }
                Some(PushServer::new(settings, &keys.push, timings.push)?)
            }
            false => None,
        };
        let relay = match config.relay.enabled {
            true => {
                let opened = InboxRelay::open(
                    &config,
                    push.clone(),
                    blocks.clone(),
                    timings.callbacks,
                    metrics.clone(),
                );
                Some(Arc::new(opened.await?))
            }
            false => None,
        };
        let files = match config.files.enabled {
            true => {
                let opened =
                    FileServer::open(&config, blocks.clone(), timings.files, metrics.clone());
                Some(Arc::new(opened.await?))
            }
            false => None,
        };
        let turn = match &relay {
            Some(relay) if config.turn.enabled => {
                let opened = TurnServer::open(&config, relay.clone(), blocks.clone());
                Some(Arc::new(opened.await?))
            }
            _ => None,
        };
        let listener = TcpListener::bind(config.listen)
            .await
            .with_context(|| format!("cannot listen on {}", config.listen))?;
        // Last: it sends at once what was due while the server was stopped.
        let scheduler = match config.scheduler.enabled {
            true => {
                let opened =
                    scheduler::open(&config, keys.scheduler()?, relay.clone(), blocks.clone());
                Some(Arc::new(opened.await.context("cannot open the scheduler")?))
            }
            false => None,
        };
        Ok(Self {
            addr: listener.local_addr()?,
            relay: relay.clone(),
            scheduler: scheduler.clone(),
            files: files.clone(),
            turn: turn.clone(),
            listener,
            state: AppState {
                config,
                relay,
                push,
                scheduler,
                files,
                turn,
                blocks,
                metrics,
            },
        })
    }

    pub async fn run(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> anyhow::Result<()> {
        let purge = tokio::spawn(purge_hourly(self.relay.clone(), self.files.clone()));
        let app = http::router(self.state)?.into_make_service_with_connect_info::<SocketAddr>();
        axum::serve(self.listener, app)
            .with_graceful_shutdown(shutdown)
            .await?;
        purge.abort();
        let _ = purge.await;
        // Before the relay, which it sends messages to.
        if let Some(scheduler) = self.scheduler.and_then(Arc::into_inner) {
            scheduler.shutdown().await;
        }
        if let Some(relay) = self.relay {
            relay.local.shutdown();
        }
        if let Some(files) = self.files {
            files.close().await;
        }
        Ok(())
    }
}

/// Only its owner may look inside: the folder has the keys, and who has an inbox.
pub fn create_data_dir(path: &Path) -> anyhow::Result<()> {
    let mut folder = std::fs::DirBuilder::new();
    folder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
    folder
        .create(path)
        .with_context(|| format!("cannot create {}", path.display()))
}

async fn purge_hourly(relay: Option<Arc<InboxRelay>>, files: Option<Arc<FileServer>>) {
    let report = |what: &str, result: anyhow::Result<usize>| match result {
        Ok(0) => {}
        Ok(count) => tracing::info!("deleted {count} {what} past their time"),
        Err(e) => tracing::error!("cannot delete the {what} past their time: {e:#}"),
    };
    loop {
        if let Some(relay) = &relay {
            report("events", relay.purge(Timestamp::now()).await);
        }
        if let Some(files) = &files {
            report("files", files.purge(Timestamp::now()).await);
        }
        tokio::time::sleep(PURGE_EVERY).await;
    }
}
