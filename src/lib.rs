pub mod backup;
pub mod config;
pub mod http;
pub mod keys;
pub mod metrics;
pub mod relay;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use nostr::types::Timestamp;
use nostr_push_server::PushServer;
use tokio::net::TcpListener;

use crate::config::Config;
use crate::http::AppState;
use crate::keys::Keys;
use crate::metrics::Metrics;
use crate::relay::InboxRelay;

const PURGE_EVERY: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, Default)]
pub struct Timings {
    pub callbacks: relay::Timings,
    pub push: nostr_push_server::delivery::Timings,
}

pub struct Server {
    pub addr: SocketAddr,
    pub relay: Option<Arc<InboxRelay>>,
    listener: TcpListener,
    state: AppState,
}

impl Server {
    pub async fn open(config: Config, timings: Timings) -> anyhow::Result<Self> {
        // nostr-sdk brings one TLS library and reqwest another: rustls wants one to be chosen.
        // An error only says that one is there already.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        std::fs::create_dir_all(&config.data_dir)
            .with_context(|| format!("cannot create {}", config.data_dir.display()))?;
        let keys = Keys::load_or_create(&config.data_dir)?;
        let metrics = Arc::new(Metrics::default());
        let push = match config.push.enabled {
            true => Some(PushServer::new(
                config.push_settings(),
                &keys.push,
                timings.push,
            )?),
            false => None,
        };
        let relay = match config.relay.enabled {
            true => {
                let opened =
                    InboxRelay::open(&config, push.clone(), timings.callbacks, metrics.clone());
                Some(Arc::new(opened.await?))
            }
            false => None,
        };
        let listener = TcpListener::bind(config.listen)
            .await
            .with_context(|| format!("cannot listen on {}", config.listen))?;
        Ok(Self {
            addr: listener.local_addr()?,
            relay: relay.clone(),
            listener,
            state: AppState {
                config,
                relay,
                push,
                metrics,
            },
        })
    }

    pub async fn run(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> anyhow::Result<()> {
        let purge = self
            .relay
            .clone()
            .map(|relay| tokio::spawn(purge_hourly(relay)));
        let app = http::router(self.state).into_make_service_with_connect_info::<SocketAddr>();
        axum::serve(self.listener, app)
            .with_graceful_shutdown(shutdown)
            .await?;
        if let Some(purge) = purge {
            purge.abort();
        }
        if let Some(relay) = self.relay {
            relay.local.shutdown();
        }
        Ok(())
    }
}

async fn purge_hourly(relay: Arc<InboxRelay>) {
    loop {
        match relay.purge(Timestamp::now()).await {
            Ok(0) => {}
            Ok(count) => tracing::info!("deleted {count} events past their time"),
            Err(e) => tracing::error!("cannot delete what is past its time: {e:#}"),
        }
        tokio::time::sleep(PURGE_EVERY).await;
    }
}
