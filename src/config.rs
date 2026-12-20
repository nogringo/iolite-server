use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, ensure};
use nostr::types::RelayUrl;
use nostr_push_server::config as push;
use nostr_push_server::limits::Rate;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Where the world finds the server, without `https://`.
    pub domain: String,
    /// `mailto:` or `https:`, for the operators of push services (RFC 8292).
    pub contact: String,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    #[serde(default)]
    pub trust_proxy_headers: bool,
    /// Turn it off to try the server on one's own machine, without a certificate.
    #[serde(default = "yes")]
    pub https: bool,
    /// Bearer token for `/metrics`. Without one, `/metrics` is not served.
    #[serde(default)]
    pub metrics_token: Option<String>,
    #[serde(default)]
    pub relay: Relay,
    #[serde(default)]
    pub push: Push,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Relay {
    pub enabled: bool,
    pub name: String,
    /// How long a message is kept after its date. Its date may be two days early.
    pub retention_days: u32,
    /// Per address, or IPv6 /64 network.
    pub events_burst: u32,
    pub events_per_second: u32,
    pub subscriptions_per_pubkey: usize,
    /// Also takes callbacks in `http` and on private addresses.
    pub allow_private_callbacks: bool,
}

impl Default for Relay {
    fn default() -> Self {
        Self {
            enabled: true,
            name: "iolite-server".into(),
            retention_days: 30,
            events_burst: 300,
            events_per_second: 10,
            subscriptions_per_pubkey: 20,
            allow_private_callbacks: false,
        }
    }
}

impl Relay {
    pub fn event_rate(&self) -> Rate {
        Rate {
            capacity: self.events_burst,
            refill: Duration::from_secs(1) / self.events_per_second,
        }
    }

    pub fn retention(&self) -> Duration {
        Duration::from_secs(u64::from(self.retention_days) * 24 * 3600)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Push {
    pub enabled: bool,
    /// Also takes push services in `http` and on private addresses.
    pub allow_private_endpoints: bool,
    pub limits: push::Limits,
}

impl Default for Push {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_private_endpoints: false,
            limits: push::Limits::default(),
        }
    }
}

fn default_data_dir() -> PathBuf {
    "./data".into()
}

fn default_listen() -> SocketAddr {
    ([127, 0, 0, 1], 8080).into()
}

fn yes() -> bool {
    true
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let mut config: Config =
            toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
        config.apply_env()?;
        config.validate()?;
        Ok(config)
    }

    fn apply_env(&mut self) -> anyhow::Result<()> {
        if let Ok(domain) = std::env::var("IOLITE_SERVER_DOMAIN") {
            self.domain = domain;
        }
        if let Ok(contact) = std::env::var("IOLITE_SERVER_CONTACT") {
            self.contact = contact;
        }
        if let Ok(dir) = std::env::var("IOLITE_SERVER_DATA_DIR") {
            self.data_dir = dir.into();
        }
        if let Ok(listen) = std::env::var("IOLITE_SERVER_LISTEN") {
            self.listen = listen.parse().context("invalid IOLITE_SERVER_LISTEN")?;
        }
        if let Ok(token) = std::env::var("IOLITE_SERVER_METRICS_TOKEN") {
            self.metrics_token = Some(token).filter(|t| !t.is_empty());
        }
        for (name, value) in [
            (
                "IOLITE_SERVER_TRUST_PROXY_HEADERS",
                &mut self.trust_proxy_headers,
            ),
            ("IOLITE_SERVER_HTTPS", &mut self.https),
            ("IOLITE_SERVER_RELAY", &mut self.relay.enabled),
            ("IOLITE_SERVER_PUSH", &mut self.push.enabled),
        ] {
            if let Ok(text) = std::env::var(name) {
                *value = text
                    .parse()
                    .with_context(|| format!("{name} must be true or false"))?;
            }
        }
        Ok(())
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        ensure!(
            !self.domain.trim().is_empty(),
            "domain is not set: put it in the config file or in IOLITE_SERVER_DOMAIN"
        );
        ensure!(
            !self.domain.contains("://") && !self.domain.contains('/'),
            "domain is a name alone, such as iolite.example.com"
        );
        self.relay_url()?;
        ensure!(
            self.metrics_token.as_ref().is_none_or(|t| t.len() >= 16),
            "metrics_token must have at least 16 characters"
        );
        let relay = &self.relay;
        ensure!(
            relay.retention_days > 2 && relay.events_burst > 0 && relay.events_per_second > 0,
            "a limit of the relay is too low"
        );
        self.push_settings().validate()
    }

    pub fn relay_url(&self) -> anyhow::Result<RelayUrl> {
        let scheme = if self.https { "wss" } else { "ws" };
        RelayUrl::parse(&format!("{scheme}://{}", self.domain))
            .with_context(|| format!("invalid domain: {}", self.domain))
    }

    pub fn http_url(&self) -> String {
        let scheme = if self.https { "https" } else { "http" };
        format!("{scheme}://{}", self.domain)
    }

    pub fn push_url(&self) -> String {
        format!("{}/push", self.http_url())
    }

    pub fn push_settings(&self) -> push::Settings {
        push::Settings {
            public_url: self.push_url(),
            contact: self.contact.clone(),
            trust_proxy_headers: self.trust_proxy_headers,
            allow_private_endpoints: self.push.allow_private_endpoints || !self.https,
            metrics_token: None,
            limits: self.push.limits.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Config {
        toml::from_str(include_str!("../config.example.toml")).unwrap()
    }

    #[test]
    fn the_examples_are_valid() {
        example().validate().unwrap();
        let mut docker: Config = toml::from_str(include_str!("../deploy/docker.toml")).unwrap();
        assert!(
            docker.validate().is_err(),
            "the image must not run without a domain"
        );
        docker.domain = "iolite.example.com".into();
        docker.contact = "mailto:me@example.com".into();
        docker.validate().unwrap();
        toml::from_str::<Config>(include_str!("../deploy/systemd.toml"))
            .unwrap()
            .validate()
            .unwrap();
    }

    #[test]
    fn the_example_shows_the_defaults() {
        let (shown, default) = (example(), Relay::default());
        assert_eq!(format!("{:?}", shown.relay), format!("{default:?}"));
        assert_eq!(
            format!("{:?}", shown.push),
            format!("{:?}", Push::default())
        );
    }

    #[test]
    fn refuses_what_would_not_work() {
        let refuses = |change: fn(&mut Config)| {
            let mut config = example();
            change(&mut config);
            config.validate().is_err()
        };
        assert!(refuses(|c| c.domain = "https://iolite.example.com".into()));
        assert!(refuses(|c| c.domain = "iolite.example.com/relay".into()));
        assert!(refuses(|c| c.domain = "not a domain".into()));
        assert!(refuses(|c| c.contact = "me@example.com".into()));
        assert!(refuses(|c| c.metrics_token = Some("short".into())));
        assert!(refuses(|c| c.relay.events_per_second = 0));
        assert!(toml::from_str::<Config>("domian = \"typo\"").is_err());
    }

    #[test]
    fn each_service_has_its_address() {
        let mut config = example();
        assert_eq!(
            config.relay_url().unwrap().as_str(),
            "wss://iolite.example.com"
        );
        assert_eq!(config.push_url(), "https://iolite.example.com/push");
        config.https = false;
        config.domain = "127.0.0.1:8080".into();
        assert_eq!(config.relay_url().unwrap().as_str(), "ws://127.0.0.1:8080");
    }
}
