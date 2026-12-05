//! The jam around this daemon (RFC 0014 phase 2): the bridges following
//! it as an authority. (A bridge's own link to its authority comes with
//! `replica.join`.)

use fours_protocol::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// A bridge following this authority.
struct PeerState {
    name: String,
    user: Option<String>,
    since: Instant,
    rtt_ms: Option<f64>,
}

pub struct Jam {
    peers: Mutex<BTreeMap<u64, PeerState>>,
}

impl Jam {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { peers: Mutex::new(BTreeMap::new()) })
    }

    pub fn status(&self, core: &crate::core::Shared) -> ReplicaInfo {
        let mut info = core.lock().unwrap().replica_info();
        info.peers = self.peers.lock().unwrap().len() as u32;
        info
    }

    // ---- an authority's bridges ---------------------------------------------

    pub fn peer_followed(&self, conn: u64, name: &str, user: Option<String>) {
        self.peers.lock().unwrap().entry(conn).or_insert(PeerState {
            name: name.to_string(),
            user,
            since: Instant::now(),
            rtt_ms: None,
        });
    }

    pub fn peer_rtt(&self, conn: u64, rtt_ms: Option<f64>) {
        if let Some(p) = self.peers.lock().unwrap().get_mut(&conn) {
            p.rtt_ms = rtt_ms.or(p.rtt_ms);
        }
    }

    /// A connection closed: it is no longer a peer. True if it was one.
    pub fn peer_gone(&self, conn: u64) -> bool {
        self.peers.lock().unwrap().remove(&conn).is_some()
    }

    pub fn has_peers(&self) -> bool {
        !self.peers.lock().unwrap().is_empty()
    }

    /// The bridges following this authority, with where their clients sit.
    /// Takes the core (locked by the caller) before the peers.
    pub fn peers(&self, core: &crate::core::Core) -> Vec<Peer> {
        self.peers
            .lock()
            .unwrap()
            .iter()
            .map(|(conn, p)| Peer {
                name: p.name.clone(),
                user: p.user.clone(),
                clients: core.bridged_seats(&format!("bridge:{conn}/")),
                rtt_ms: p.rtt_ms,
                connected: p.since.elapsed().as_secs_f64(),
            })
            .collect()
    }
}
