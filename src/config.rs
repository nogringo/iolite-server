use std::net::{Ipv4Addr, SocketAddr};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, ensure};
use nostr::prelude::{PublicKey, RelayUrl};
use nostr_push_server::config as push;
use nostr_push_server::limits::Rate;
use scheduler_dvm::publisher::Proxy;
use serde::Deserialize;
use serde::de::Error;

use crate::keys::parse_pubkey;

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
    /// Who may open the web admin, as npub or in hex. Without any, it is not served.
    #[serde(default)]
    pub admins: Vec<String>,
    /// Who runs the server, as npub or in hex. Public, unlike `admins` and `contact`.
    #[serde(default)]
    pub operator: Option<String>,
    #[serde(default)]
    pub relay: Relay,
    #[serde(default)]
    pub push: Push,
    #[serde(default)]
    pub scheduler: Scheduler,
    #[serde(default)]
    pub files: Files,
    #[serde(default)]
    pub turn: Turn,
}

/// A size such as `"50 GB"`, where 1 GB is 1000 MB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bytes(pub u64);

impl Bytes {
    const fn mega(count: u64) -> Self {
        Self(count * 1_000_000)
    }

    const fn giga(count: u64) -> Self {
        Self::mega(count * 1000)
    }
}

impl std::str::FromStr for Bytes {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        let digits = text.trim_end_matches(|c: char| !c.is_ascii_digit());
        let unit = match text[digits.len()..].trim() {
            "MB" => Self::mega(1),
            "GB" => Self::giga(1),
            "TB" => Self::giga(1000),
            _ => anyhow::bail!("expected a size in MB, GB or TB, such as \"50 GB\": {text}"),
        };
        let count: u64 = digits.trim().parse().context("invalid size")?;
        let bytes = count.checked_mul(unit.0).context("invalid size")?;
        ensure!(bytes > 0, "a size cannot be zero");
        Ok(Self(bytes))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(D::Error::custom)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Relay {
    pub enabled: bool,
    pub name: String,
    /// How long a message is kept after its date. Its date may be two days early.
    pub retention_days: u32,
    /// All messages together, in pages of the disk.
    pub max_storage: Bytes,
    /// The same for the data of apps, which stays until its author deletes it.
    pub max_data_storage: Bytes,
    /// Per address, or IPv6 /64 network.
    pub events_burst: u32,
    pub events_per_second: u32,
    /// In a day, as the next one.
    pub bytes_per_address: Bytes,
    pub bytes_per_recipient: Bytes,
    /// The data of apps, per address too.
    pub data_bytes_per_address: Bytes,
    pub subscriptions_per_pubkey: usize,
    /// Also takes callbacks in `http` and on private addresses.
    pub allow_private_callbacks: bool,
}

impl Default for Relay {
    fn default() -> Self {
        Self {
            enabled: true,
            name: "iolite".into(),
            retention_days: 30,
            max_storage: Bytes::giga(24),
            max_data_storage: Bytes::giga(20),
            events_burst: 300,
            events_per_second: 10,
            bytes_per_address: Bytes::mega(500),
            bytes_per_recipient: Bytes::mega(200),
            data_bytes_per_address: Bytes::mega(100),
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
    /// Apple devices, for the apps whose key the operator holds.
    pub apns: Option<push::ApnsSettings>,
}

impl Default for Push {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_private_endpoints: false,
            limits: push::Limits::default(),
            apns: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Scheduler {
    pub enabled: bool,
    /// Tells public relays about the scheduler, and takes the requests that come there.
    pub announce: bool,
    /// What is sent to other relays goes through it, such as Tor: `socks5://127.0.0.1:9050`.
    pub publish_proxy: Option<String>,
    /// Per address, or IPv6 /64 network, in a day.
    pub bytes_per_address: Bytes,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self {
            enabled: true,
            announce: false,
            publish_proxy: None,
            bytes_per_address: Bytes::mega(100),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Files {
    pub enabled: bool,
    pub retention_days: u32,
    /// All files together.
    pub max_storage: Bytes,
    /// One file, before its encryption.
    pub max_file: Bytes,
    /// Per address, or IPv6 /64 network, in a day.
    pub bytes_per_address: Bytes,
}

impl Default for Files {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: 28,
            max_storage: Bytes::giga(50),
            max_file: Bytes::mega(100),
            bytes_per_address: Bytes::giga(1),
        }
    }
}

impl Files {
    pub fn retention(&self) -> Duration {
        Duration::from_secs(u64::from(self.retention_days) * 24 * 3600)
    }
}

/// Such as `"61000-61049"`, both included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ports(pub RangeInclusive<u16>);

impl std::str::FromStr for Ports {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        let ends = text.split_once('-');
        let ends = ends.and_then(|(first, last)| {
            Some((first.trim().parse().ok()?, last.trim().parse().ok()?))
        });
        let (first, last): (u16, u16) =
            ends.with_context(|| format!("expected ports such as \"61000-61049\": {text}"))?;
        ensure!(
            1024 <= first && first <= last,
            "the ports start at 1024 at least, and the last one comes last: {text}"
        );
        Ok(Self(first..=last))
    }
}

impl<'de> Deserialize<'de> for Ports {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(D::Error::custom)
    }
}

/// The relay of calls. The reverse proxy does not carry it.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Turn {
    pub enabled: bool,
    /// In UDP and in TCP.
    pub listen: SocketAddr,
    /// In UDP, one for each relay.
    pub ports: Ports,
    /// Where they are reached. The one of the domain when it is not set.
    pub address: Option<Ipv4Addr>,
    /// In a day, both ways.
    pub bytes_per_person: Bytes,
    /// Also reaches devices on private addresses.
    pub allow_private_peers: bool,
}

impl Default for Turn {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: ([0, 0, 0, 0], 3478).into(),
            ports: Ports(61000..=61049),
            address: None,
            bytes_per_person: Bytes::giga(10),
            allow_private_peers: false,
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
        if let Ok(admins) = std::env::var("IOLITE_SERVER_ADMINS") {
            let admins = admins.split(',').map(str::trim);
            self.admins = admins.filter(|a| !a.is_empty()).map(String::from).collect();
        }
        if let Ok(operator) = std::env::var("IOLITE_SERVER_OPERATOR") {
            self.operator = Some(operator).filter(|o| !o.is_empty());
        }
        if let Ok(proxy) = std::env::var("IOLITE_SERVER_PUBLISH_PROXY") {
            self.scheduler.publish_proxy = Some(proxy).filter(|p| !p.is_empty());
        }
        if let Ok(size) = std::env::var("IOLITE_SERVER_FILES_MAX_STORAGE") {
            let size = size.parse();
            self.files.max_storage = size.context("invalid IOLITE_SERVER_FILES_MAX_STORAGE")?;
        }
        for (name, value) in [
            (
                "IOLITE_SERVER_TRUST_PROXY_HEADERS",
                &mut self.trust_proxy_headers,
            ),
            ("IOLITE_SERVER_HTTPS", &mut self.https),
            ("IOLITE_SERVER_RELAY", &mut self.relay.enabled),
            ("IOLITE_SERVER_PUSH", &mut self.push.enabled),
            ("IOLITE_SERVER_SCHEDULER", &mut self.scheduler.enabled),
            ("IOLITE_SERVER_FILES", &mut self.files.enabled),
            ("IOLITE_SERVER_TURN", &mut self.turn.enabled),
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
        ensure!(
            (relay.max_storage.0).saturating_add(relay.max_data_storage.0) <= 56_000_000_000,
            "the relay cannot hold more than 56 GB, messages and data together"
        );
        ensure!(
            self.files.retention_days > 0 && self.files.max_storage.0 >= self.files.max_file.0,
            "a limit of the files is too low"
        );
        ensure!(
            self.relay.enabled || !self.turn.enabled,
            "the relay of calls is for those who have an inbox here: it needs the inbox relay"
        );
        self.admin_keys()?;
        self.operator_key()?;
        self.publish_proxy()?;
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

    /// The domain without a port.
    pub fn host(&self) -> &str {
        match self.domain.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
            _ => &self.domain,
        }
    }

    pub fn turn_url(&self) -> String {
        format!("{}{}", self.http_url(), crate::turn::PATH)
    }

    pub fn push_url(&self) -> String {
        format!("{}/push", self.http_url())
    }

    pub fn admin_url(&self) -> String {
        format!("{}/admin", self.http_url())
    }

    pub fn scheduler_url(&self) -> anyhow::Result<RelayUrl> {
        let scheme = if self.https { "wss" } else { "ws" };
        Ok(RelayUrl::parse(&format!(
            "{scheme}://{}/scheduler",
            self.domain
        ))?)
    }

    pub fn publish_proxy(&self) -> anyhow::Result<Option<Proxy>> {
        let proxy = self.scheduler.publish_proxy.as_deref();
        proxy.map(Proxy::parse).transpose()
    }

    pub fn admin_keys(&self) -> anyhow::Result<Vec<PublicKey>> {
        let admins = self.admins.iter();
        admins
            .map(|a| parse_pubkey(a).with_context(|| format!("invalid admin: {a}")))
            .collect()
    }

    pub fn operator_key(&self) -> anyhow::Result<Option<PublicKey>> {
        let operator = self.operator.as_deref();
        operator
            .map(|o| parse_pubkey(o).with_context(|| format!("invalid operator: {o}")))
            .transpose()
    }

    pub fn icon_url(&self) -> String {
        format!("{}/icon.png", self.http_url())
    }

    /// Reads the keys of `[push.apns]`, which `validate` does not open.
    pub fn check_apns_keys(&self) -> anyhow::Result<()> {
        if let Some(apns) = self.push.apns.as_ref().filter(|_| self.push.enabled) {
            apns.key()?;
            apns.sandbox_key()?;
        }
        Ok(())
    }

    pub fn push_settings(&self) -> push::Settings {
        push::Settings {
            public_url: self.push_url(),
            contact: self.contact.clone(),
            trust_proxy_headers: self.trust_proxy_headers,
            allow_private_endpoints: self.push.allow_private_endpoints || !self.https,
            metrics_token: None,
            limits: self.push.limits.clone(),
            apns: self.push.apns.clone(),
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
        let (scheduler, files) = (Scheduler::default(), Files::default());
        assert_eq!(format!("{:?}", shown.scheduler), format!("{scheduler:?}"));
        assert_eq!(format!("{:?}", shown.files), format!("{files:?}"));
        assert_eq!(
            format!("{:?}", shown.turn),
            format!("{:?}", Turn::default())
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
        assert!(refuses(|c| c.relay.max_storage = Bytes::giga(37)));
        assert!(refuses(|c| c.relay.max_data_storage = Bytes::giga(33)));
        assert!(refuses(|c| c.files.max_storage = Bytes::mega(1)));
        assert!(refuses(|c| {
            c.turn.enabled = true;
            c.relay.enabled = false;
        }));
        assert!(refuses(|c| c.admins = vec!["me".into()]));
        assert!(refuses(|c| c.admins = vec!["ab".repeat(31)]));
        assert!(refuses(|c| c.operator = Some("me".into())));
        assert!(refuses(
            |c| c.scheduler.publish_proxy = Some("tor:9050".into())
        ));
        assert!(toml::from_str::<Config>("domian = \"typo\"").is_err());
    }

    #[test]
    fn reads_a_size() {
        let bytes = |text: &str| text.parse::<Bytes>().ok().map(|bytes| bytes.0);
        assert_eq!(bytes("50 GB"), Some(50_000_000_000));
        assert_eq!(bytes("25MB"), Some(25_000_000));
        assert_eq!(bytes("2 TB"), Some(2_000_000_000_000));
        for wrong in ["", "50", "GB", "0 GB", "1.5 GB", "50 GiB", "99999999999 TB"] {
            assert_eq!(bytes(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn reads_ports() {
        let ports = |text: &str| text.parse::<Ports>().ok().map(|ports| ports.0);
        assert_eq!(ports("61000-61049"), Some(61000..=61049));
        assert_eq!(ports("5000 - 5000"), Some(5000..=5000));
        for wrong in ["", "61000", "61049-61000", "80-90", "61000-70000", "a-b"] {
            assert_eq!(ports(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn each_service_has_its_address() {
        let mut config = example();
        assert_eq!(
            config.relay_url().unwrap().as_str(),
            "wss://iolite.example.com"
        );
        assert_eq!(config.push_url(), "https://iolite.example.com/push");
        assert_eq!(
            config.scheduler_url().unwrap().as_str(),
            "wss://iolite.example.com/scheduler"
        );
        assert_eq!(config.turn_url(), "https://iolite.example.com/turn");
        assert_eq!(config.host(), "iolite.example.com");
        config.https = false;
        config.domain = "127.0.0.1:8080".into();
        assert_eq!(config.host(), "127.0.0.1");
        assert_eq!(config.relay_url().unwrap().as_str(), "ws://127.0.0.1:8080");
    }

    #[test]
    fn apple_devices_need_the_key_of_the_app() {
        let text = include_str!("../config.example.toml").replace(
            "# [push.apns]\n# team_id = \"ABCDE12345\"\n# key_id = \"KEY1234567\"",
            "[push.apns]\nteam_id = \"ABCDE12345\"\nkey_id = \"KEY1234567\"",
        );
        let text = text
            .replace("# key_file = ", "key_file = ")
            .replace("# topics = ", "topics = ");
        let config: Config = toml::from_str(&text).unwrap();
        config.validate().unwrap();
        assert_eq!(config.push_settings().apns_topics(), ["com.example.iolite"]);
        assert!(example().push_settings().apns.is_none());
    }
}
