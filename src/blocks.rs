//! The pubkeys and the addresses the operator shut out. The only addresses the server ever writes.

use std::fmt;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::RwLock;

use anyhow::{Context, ensure};
use nostr::prelude::*;
use serde::{Deserialize, Serialize};

use crate::keys::parse_pubkey;

pub const FILE: &str = "blocks.json";

/// An address, or all those that share its first bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Network {
    start: IpAddr,
    bits: u8,
}

fn size_of(ip: IpAddr) -> u8 {
    if ip.is_ipv4() { 32 } else { 128 }
}

fn first_bits(ip: IpAddr, bits: u8) -> u128 {
    let value = match ip {
        IpAddr::V4(ip) => ip.to_bits().into(),
        IpAddr::V6(ip) => ip.to_bits(),
    };
    value
        .checked_shr((size_of(ip) - bits).into())
        .unwrap_or_default()
}

impl Network {
    fn has(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        ip.is_ipv4() == self.start.is_ipv4()
            && first_bits(ip, self.bits) == first_bits(self.start, self.bits)
    }
}

impl FromStr for Network {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        let (start, bits) = match text.split_once('/') {
            Some((start, bits)) => (start, Some(bits)),
            None => (text, None),
        };
        let start: IpAddr = start.parse().context("this is not an address")?;
        let start = start.to_canonical();
        let bits = match bits {
            Some(bits) => bits.parse().context("this is not a network")?,
            None => size_of(start),
        };
        ensure!(
            (8..=size_of(start)).contains(&bits),
            "this network is too wide, or does not exist"
        );
        Ok(Self { start, bits })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Pubkey(PublicKey),
    Network(Network),
}

impl FromStr for Target {
    type Err = anyhow::Error;

    /// An npub, a pubkey in hex, an address, or a network such as `203.0.113.0/24`.
    fn from_str(text: &str) -> anyhow::Result<Self> {
        let text = text.trim();
        if let Some(pubkey) = parse_pubkey(text) {
            return Ok(Self::Pubkey(pubkey));
        }
        let network = text.parse();
        Ok(Self::Network(network.context(
            "expected an npub, a pubkey in hex, an address or a network",
        )?))
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pubkey(pubkey) => f.write_str(&pubkey.to_bech32().unwrap_or_default()),
            Self::Network(Network { start, bits }) if *bits == size_of(*start) => {
                write!(f, "{start}")
            }
            Self::Network(Network { start, bits }) => write!(f, "{start}/{bits}"),
        }
    }
}

impl Serialize for Target {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Target {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub target: Target,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub at: u64,
}

pub struct Blocks {
    path: PathBuf,
    list: RwLock<Vec<Block>>,
}

impl Blocks {
    pub fn load(data_dir: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            path: data_dir.join(FILE),
            list: RwLock::new(read(data_dir)?),
        })
    }

    pub fn has_pubkey(&self, pubkey: &PublicKey) -> bool {
        self.has(|target| matches!(target, Target::Pubkey(blocked) if blocked == pubkey))
    }

    pub fn has_address(&self, ip: IpAddr) -> bool {
        self.has(|target| matches!(target, Target::Network(network) if network.has(ip)))
    }

    fn has(&self, is_it: impl Fn(&Target) -> bool) -> bool {
        let list = self.list.read().unwrap();
        list.iter().any(|block| is_it(&block.target))
    }

    pub fn list(&self) -> Vec<Block> {
        self.list.read().unwrap().clone()
    }

    /// Replaces the block that `block.target` may have.
    pub fn add(&self, block: Block) -> anyhow::Result<()> {
        self.change(|list| {
            list.retain(|known| known.target != block.target);
            list.push(block);
        })
    }

    pub fn remove(&self, target: &Target) -> anyhow::Result<()> {
        self.change(|list| list.retain(|known| known.target != *target))
    }

    fn change(&self, change: impl FnOnce(&mut Vec<Block>)) -> anyhow::Result<()> {
        let mut list = self.list.write().unwrap();
        let mut changed = list.clone();
        change(&mut changed);
        write(&self.path, &changed)?;
        *list = changed;
        Ok(())
    }
}

pub fn read(data_dir: &Path) -> anyhow::Result<Vec<Block>> {
    let path = data_dir.join(FILE);
    match std::fs::read(&path) {
        Ok(text) => {
            serde_json::from_slice(&text).with_context(|| format!("invalid {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Aside first: a server that stops in the middle keeps the list it had.
pub fn write(path: &Path, blocks: &[Block]) -> anyhow::Result<()> {
    let aside = path.with_extension("json.new");
    let save = || -> anyhow::Result<()> {
        let mut file = std::fs::File::create(&aside)?;
        file.write_all(&serde_json::to_vec_pretty(blocks)?)?;
        file.sync_all()?;
        Ok(std::fs::rename(&aside, path)?)
    };
    save().with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(target: &str) -> Block {
        Block {
            target: target.parse().unwrap(),
            reason: Some("spam".into()),
            at: 1,
        }
    }

    #[test]
    fn shuts_out_an_address_or_its_network() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = Blocks::load(dir.path()).unwrap();
        for target in ["203.0.113.7", "198.51.100.0/24", "2001:db8:1:2::9/64"] {
            blocks.add(block(target)).unwrap();
        }
        for (ip, is_blocked) in [
            ("203.0.113.7", true),
            ("::ffff:203.0.113.7", true),
            ("203.0.113.8", false),
            ("198.51.100.200", true),
            ("198.51.101.1", false),
            ("2001:db8:1:2:ffff::1", true),
            ("2001:db8:1:3::1", false),
        ] {
            assert_eq!(blocks.has_address(ip.parse().unwrap()), is_blocked, "{ip}");
        }
        for wrong in [
            "",
            "ab",
            "example.com",
            "203.0.113.7/33",
            "0.0.0.0/0",
            "npub1",
        ] {
            assert!(wrong.parse::<Target>().is_err(), "{wrong}");
        }
    }

    #[test]
    fn keeps_the_list_on_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let npub = Keys::generate().public_key();
        let blocks = Blocks::load(dir.path()).unwrap();
        blocks.add(block(&npub.to_hex())).unwrap();
        blocks.add(block(&npub.to_bech32().unwrap())).unwrap();
        blocks.add(block("203.0.113.7")).unwrap();

        let blocks = Blocks::load(dir.path()).unwrap();
        assert_eq!(blocks.list().len(), 2, "one block for one pubkey");
        assert!(blocks.has_pubkey(&npub));
        blocks.remove(&Target::Pubkey(npub)).unwrap();
        assert!(!Blocks::load(dir.path()).unwrap().has_pubkey(&npub));
    }
}
