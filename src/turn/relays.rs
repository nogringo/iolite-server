use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, bail};
use async_trait::async_trait;
use nostr::prelude::PublicKey;
use nostr_push_server::endpoint::is_public;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use webrtc_util::conn::Conn;

use super::listeners::Entrance;
use crate::limits::Quota;

/// Two devices, each with two networks, and what a call that broke left for a few minutes.
const MAX_PER_PERSON: usize = 24;

/// What a relay counts before it tells the quota.
const COUNTED_AT_ONCE: u64 = 1_000_000;

/// The packets from another relay of this server that may wait. More are lost, as on a network.
const MAX_WAITING: usize = 512;

type Packet = (Vec<u8>, SocketAddr);

struct Open {
    owner: PublicKey,
    packets: mpsc::Sender<Packet>,
}

/// The sockets that stand for the devices of a call, one port each.
pub struct Relays {
    ports: RangeInclusive<u16>,
    /// Also reaches private addresses.
    allow_private: bool,
    /// Where the others reach them.
    address: Mutex<Option<Ipv4Addr>>,
    open: Mutex<HashMap<u16, Open>>,
    /// In a day.
    carried_for: Quota<PublicKey>,
    carried: AtomicU64,
}

impl Relays {
    pub fn new(ports: RangeInclusive<u16>, allow_private: bool, bytes_per_person: u64) -> Self {
        Self {
            ports,
            allow_private,
            address: Mutex::default(),
            open: Mutex::default(),
            carried_for: Quota::new(bytes_per_person),
            carried: AtomicU64::default(),
        }
    }

    pub fn count(&self) -> usize {
        self.open.lock().unwrap().len()
    }

    pub fn max(&self) -> usize {
        self.ports.len()
    }

    pub fn carried(&self) -> u64 {
        self.carried.load(Relaxed)
    }

    pub fn address(&self) -> Option<Ipv4Addr> {
        *self.address.lock().unwrap()
    }

    pub fn set_address(&self, address: Ipv4Addr) {
        *self.address.lock().unwrap() = Some(address);
    }

    /// Whether some bytes are left for `person` today.
    pub fn has_room_for(&self, person: &PublicKey) -> bool {
        (self.carried_for).has_room(person, COUNTED_AT_ONCE, Instant::now())
    }

    /// `port` is any when it is zero.
    pub async fn open(
        self: &Arc<Self>,
        owner: PublicKey,
        port: u16,
        entrance: Arc<Entrance>,
    ) -> anyhow::Result<Relay> {
        let address = self.address().context("no public address")?;
        if !self.has_room_for(&owner) {
            bail!("too much for this person today");
        }
        let (packets, waiting) = mpsc::channel(MAX_WAITING);
        let candidates: Vec<u16> = match port {
            0 => {
                let (all, count) = (self.ports.clone(), self.ports.len());
                let first = getrandom::u32()? as usize % count;
                all.clone().skip(first).chain(all.take(first)).collect()
            }
            port => self
                .ports
                .contains(&port)
                .then_some(port)
                .into_iter()
                .collect(),
        };
        for port in candidates {
            {
                let mut open = self.open.lock().unwrap();
                if open.values().filter(|o| o.owner == owner).count() >= MAX_PER_PERSON {
                    bail!("too many relays for this person");
                }
                if open.contains_key(&port) {
                    continue;
                }
                let packets = packets.clone();
                open.insert(port, Open { owner, packets });
            }
            let place = Place {
                port,
                relays: self.clone(),
            };
            if let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).await {
                entrance.opened();
                return Ok(Relay {
                    socket,
                    address: SocketAddr::new(address.into(), port),
                    owner,
                    waiting: tokio::sync::Mutex::new(waiting),
                    uncounted: AtomicU64::default(),
                    is_over: AtomicBool::default(),
                    entrance,
                    place,
                });
            }
        }
        bail!("no port is left")
    }

    fn may_reach(&self, ip: IpAddr) -> bool {
        // What listens on this machine may count on its firewall.
        let is_here = self.address().is_some_and(|address| ip == address);
        self.allow_private || is_public(ip) && !is_here
    }
}

/// A port taken in [`Relays::open`].
struct Place {
    port: u16,
    relays: Arc<Relays>,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.relays.open.lock().unwrap().remove(&self.port);
    }
}

pub struct Relay {
    // Closed before `place` gives its port back.
    socket: UdpSocket,
    pub address: SocketAddr,
    owner: PublicKey,
    waiting: tokio::sync::Mutex<mpsc::Receiver<Packet>>,
    uncounted: AtomicU64,
    is_over: AtomicBool,
    entrance: Arc<Entrance>,
    place: Place,
}

impl Relay {
    fn relays(&self) -> &Relays {
        &self.place.relays
    }

    /// Fails once its owner had what a day allows.
    fn count(&self, bytes: usize) -> webrtc_util::Result<()> {
        let bytes = bytes as u64;
        self.relays().carried.fetch_add(bytes, Relaxed);
        if self.uncounted.fetch_add(bytes, Relaxed) + bytes >= COUNTED_AT_ONCE {
            let counted = self.uncounted.swap(0, Relaxed);
            let quota = &self.relays().carried_for;
            if !quota.take(self.owner, counted, Instant::now()) {
                self.is_over.store(true, Relaxed);
            }
        }
        match self.is_over.load(Relaxed) {
            true => Err(webrtc_util::Error::Other("too much for today".into())),
            false => Ok(()),
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        let left = self.uncounted.load(Relaxed);
        self.relays()
            .carried_for
            .take(self.owner, left, Instant::now());
        self.entrance.closed();
    }
}

#[async_trait]
impl Conn for Relay {
    async fn connect(&self, _: SocketAddr) -> webrtc_util::Result<()> {
        Ok(())
    }

    async fn recv(&self, buf: &mut [u8]) -> webrtc_util::Result<usize> {
        Ok(self.recv_from(buf).await?.0)
    }

    async fn recv_from(&self, buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
        let mut waiting = self.waiting.lock().await;
        loop {
            let (size, from) = tokio::select! {
                Some((packet, from)) = waiting.recv() => {
                    let size = packet.len().min(buf.len());
                    buf[..size].copy_from_slice(&packet[..size]);
                    (size, from)
                }
                came = self.socket.recv_from(buf) => match came {
                    Ok((size, from)) if self.relays().may_reach(from.ip()) => (size, from),
                    Ok(_) => continue,
                    Err(e) => return Err(e.into()),
                }
            };
            self.count(size)?;
            return Ok((size, from));
        }
    }

    async fn send(&self, _: &[u8]) -> webrtc_util::Result<usize> {
        Err(webrtc_util::Error::Other("a relay has many peers".into()))
    }

    /// What it may not reach is lost, as on a network.
    async fn send_to(&self, buf: &[u8], target: SocketAddr) -> webrtc_util::Result<usize> {
        self.count(buf.len())?;
        // Many networks do not let a machine reach its own public address.
        if target.ip() == self.address.ip() {
            let open = self.relays().open.lock().unwrap();
            if let Some(other) = open.get(&target.port()) {
                let _ = other.packets.try_send((buf.to_vec(), self.address));
                return Ok(buf.len());
            }
        }
        if self.relays().may_reach(target.ip()) {
            self.socket.send_to(buf, target).await?;
        }
        Ok(buf.len())
    }

    fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
        Ok(self.address)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    /// It closes when nothing holds it any more.
    async fn close(&self) -> webrtc_util::Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}
