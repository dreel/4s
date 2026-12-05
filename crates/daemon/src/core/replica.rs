//! Jamming, phase 2 (RFC 0014): the authority's side.
//!
//! Every daemon is the authority of its own project. Bridges follow it
//! (`replica.follow`): it sends each journal entry to them as a
//! `replica_op`, the keys it changed in the replicated state
//! (`replica_doc`: the undo doc, the metronome, and the transport), for
//! them to set by key (as undo does) without running the request. A
//! bridge's own clients' edits come as `replica.submit`, run here as
//! clients of their own and journaled under their users.
//!
//! Every 2 s the authority sends the hash of the replicated state at its
//! last op (`replica_hash`), for bridges to check theirs against.

use super::*;
use std::collections::VecDeque;

/// Ops an authority keeps for bridges that reconnect.
const OPS_KEPT: usize = 4096;
/// Answers to bridge requests kept, so a request sent again runs once.
const DONE_KEPT: usize = 1024;

pub(crate) struct Replica {
    pub role: Role,
    /// This authority's run: ops from another do not follow on.
    epoch: String,
    /// Bridges have followed: every journal entry is diffed and sent.
    replicating: bool,
    /// The replicated state as of the last op sent.
    sent: Doc,
    /// The last op's seq: sent (authority) or applied (bridge).
    seq: u64,
    ops: VecDeque<ReplicaOp>,
    /// The op id of the bridge request being handled.
    current_op: Option<String>,
    done: HashMap<String, ReplicaSubmitResult>,
    done_order: VecDeque<String>,
}

impl Replica {
    pub fn new() -> Self {
        Self {
            role: Role::Authority,
            epoch: new_epoch(),
            replicating: false,
            sent: Doc::new(),
            seq: 0,
            ops: VecDeque::new(),
            current_op: None,
            done: HashMap::new(),
            done_order: VecDeque::new(),
        }
    }
}

fn new_epoch() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{:x}-{:x}", std::process::id(), nanos)
}

/// The hash bridges and their authority compare: the replicated state
/// without sample files, which a bridge may not have (they travel in
/// phase 5).
fn hash_of(doc: &Doc) -> String {
    let d: Doc = doc.iter().filter(|(k, _)| !k.starts_with("sample:")).map(|(k, v)| (k.clone(), v.clone())).collect();
    journal::digest(&d)
}

/// Methods a bridge's client cannot have the authority run for it: the
/// connection's own, and the jam's.
pub fn connection_level(m: Method) -> bool {
    use Method::*;
    matches!(
        m,
        Hello
            | EventsSubscribe
            | EventsUnsubscribe
            | RenderOffline
            | SampleAnalyze
            | DaemonInfo
            | DaemonShutdown
            | ReplicaStatus
            | ReplicaFollow
            | ReplicaSubmit
            | ReplicaPing
            | SessionPeers
    )
}

impl Core {
    pub fn role(&self) -> Role {
        self.replica.role
    }

    /// The state bridges replicate: the undo doc, plus the metronome and
    /// the transport.
    pub(crate) fn replica_doc(&self) -> Doc {
        let mut d = self.doc();
        for p in self.params.iter().filter(|p| p.info.path.starts_with("metronome.")) {
            if p.value != p.info.default {
                d.insert(format!("param:{}", p.info.path), json!(p.value));
            }
        }
        d.insert("transport:playing".into(), json!(self.playing));
        if self.locate != 0 {
            d.insert("transport:locate".into(), json!(self.locate));
        }
        d
    }

    pub fn replica_info(&self) -> ReplicaInfo {
        let r = &self.replica;
        ReplicaInfo {
            role: r.role,
            url: None,
            connected: r.role == Role::Authority,
            seq: if r.role == Role::Authority && !r.replicating { self.journal.seq() } else { r.seq },
            hash: hash_of(&self.replica_doc()),
            checked: None,
            agree: None,
            pending: 0,
            resyncs: 0,
            peers: 0,
            error: None,
        }
    }

    // ---- the authority -----------------------------------------------------

    /// After a journal entry: send what it changed to the bridges.
    pub(super) fn replica_entry(&mut self, entry: &JournalEntry, origin: &str) {
        let r = &self.replica;
        if r.role != Role::Authority || !r.replicating {
            return;
        }
        // Notes only play (performance is phase 3): skipped without
        // building the doc, which matters for a stream of notes. Notes a
        // take records reach clips when the take is written, as an entry
        // of its own.
        if matches!(entry.method.as_str(), "voice.note_on" | "voice.note_off" | "voice.trigger") {
            return;
        }
        let fresh = matches!(entry.method.as_str(), "project.new" | "project.load" | "project.import") && entry.error.is_none();
        let now = self.replica_doc();
        let changes = if fresh { Vec::new() } else { journal::diff(&self.replica.sent, &now) };
        if changes.is_empty() && !fresh {
            return;
        }
        let op = ReplicaOp {
            seq: entry.seq,
            prev: self.replica.seq,
            op: self.replica.current_op.clone(),
            user: entry.user.clone(),
            origin: entry.origin.clone(),
            method: entry.method.clone(),
            changes,
            resync: fresh,
        };
        self.replica.sent = now;
        self.replica.seq = entry.seq;
        if self.replica.ops.len() == OPS_KEPT {
            self.replica.ops.pop_front();
        }
        self.replica.ops.push_back(op.clone());
        self.emit(origin, Event::ReplicaOp { op });
    }

    /// `replica.follow`: a snapshot, or the ops since the bridge's last.
    /// Taken under the lock with the subscription, so nothing falls
    /// between them.
    pub fn replica_follow(&mut self, p: &ReplicaFollowParams, peers: Vec<Peer>) -> Result<ReplicaFollowResult, RpcError> {
        if self.replica.role != Role::Authority {
            return Err(RpcError::failed("this daemon is a bridge: follow its authority instead"));
        }
        self.replica_start();
        let r = &self.replica;
        let epoch = r.epoch.clone();
        let ops = match (p.epoch.as_deref(), p.since) {
            (Some(e), Some(since)) if e == epoch && since == r.seq => Some(Vec::new()),
            (Some(e), Some(since)) if e == epoch => r.ops.iter().position(|o| o.prev == since).and_then(|i| {
                let ops: Vec<ReplicaOp> = r.ops.iter().skip(i).cloned().collect();
                (!ops.iter().any(|o| o.resync)).then_some(ops)
            }),
            _ => None,
        };
        let now = self.replica_doc();
        let (snapshot, hash) = match ops {
            Some(_) => (None, hash_of(&self.replica.sent)),
            None => (
                Some(ReplicaSnapshot { project: self.to_project_file(), playing: self.playing, locate: self.locate, peers }),
                hash_of(&now),
            ),
        };
        Ok(ReplicaFollowResult { epoch, seq: self.replica.seq, hash, snapshot, ops: ops.unwrap_or_default() })
    }

    /// Start sending ops (the first follow or bridged request).
    fn replica_start(&mut self) {
        if !self.replica.replicating {
            self.replica.replicating = true;
            self.replica.sent = self.replica_doc();
            self.replica.seq = self.journal.seq();
        }
    }

    /// Every 2 s while bridges follow: the hash at the last op. Skipped
    /// while the state has moved on without an op (the next one carries
    /// it).
    pub fn replica_tick(&mut self) {
        if self.replica.role != Role::Authority || !self.replica.replicating {
            return;
        }
        if self.replica_doc() != self.replica.sent {
            return;
        }
        let (seq, hash) = (self.replica.seq, hash_of(&self.replica.sent));
        self.emit("engine", Event::ReplicaHash { seq, hash });
    }

    /// The answer already given to a bridge request sent again.
    pub fn replica_done(&self, op: &str) -> Option<ReplicaSubmitResult> {
        self.replica.done.get(op).cloned()
    }

    /// Run a request a bridge forwards for one of its clients, as that
    /// client (`client`: `bridge:<conn>/<its conn>`) and user, seated as
    /// it asked (or by its user). Its ops carry the op id.
    pub fn replica_submit(&mut self, p: ReplicaSubmitParams, client: &str, origin: &str) -> ReplicaSubmitResult {
        // Only a request that ran is kept by its op id: one refused before
        // can be fixed and sent again with the same id.
        let mut ran = false;
        let result = (|| {
            if self.replica.role != Role::Authority {
                return Err(RpcError::failed("this daemon is a bridge, not an authority"));
            }
            let user = p.user.trim();
            if user.is_empty() {
                return Err(RpcError::invalid("a bridged request names its user"));
            }
            if p.close {
                ran = true;
                self.bridged_gone(client);
                return Ok(json!({}));
            }
            let v = p.request.clone().unwrap_or(Value::Null);
            let method = v.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
            let req = parse_request(&method, v.get("params").cloned()).map_err(RpcError::invalid)?;
            if connection_level(req.kind()) {
                return Err(RpcError::invalid(format!("'{method}' is not run for a bridge's client")));
            }
            self.replica_start();
            self.bridged_hello(client, origin, user, p.seat.clone());
            self.replica.current_op = Some(p.op.clone());
            ran = true;
            let r = self.handle(req, origin, client, Some(user));
            self.replica.current_op = None;
            r
        })();
        let (result, error) = match result {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(ReplicaError { code: e.code, message: e.message })),
        };
        let done = ReplicaSubmitResult { seq: self.replica.seq, result, error };
        if !ran {
            return done;
        }
        if self.replica.done_order.len() == DONE_KEPT
            && let Some(old) = self.replica.done_order.pop_front()
        {
            self.replica.done.remove(&old);
        }
        self.replica.done_order.push_back(p.op.clone());
        self.replica.done.insert(p.op, done.clone());
        done
    }

    /// Seat a bridge's client the first time it sends something: as its
    /// user, in the seat it asked for if this project has it, else by user.
    fn bridged_hello(&mut self, client: &str, label: &str, user: &str, seat: Option<String>) {
        if self.clients.contains_key(client) {
            return;
        }
        let seat = seat.filter(|s| self.seats.contains_key(s));
        let _ = self.client_hello(client, label, Some(user.to_string()), seat, true, false, label);
    }

    /// A bridge's client went away: its undo group ends and it leaves its
    /// seat, as for a connection.
    pub fn bridged_gone(&mut self, client: &str) {
        if self.has_group(client) {
            let user = self.clients.get(client).and_then(|c| c.user.clone());
            let _ = self.handle(Request::HistoryGroupEnd(Empty {}), "bridge", client, user.as_deref());
        }
        self.client_gone(client);
    }

    /// Every client a bridge connection brought (`bridge:<conn>/`).
    pub fn bridged_clients(&self, prefix: &str) -> Vec<String> {
        let mut v: Vec<String> = self.clients.keys().filter(|k| k.starts_with(prefix)).cloned().collect();
        v.sort();
        v
    }

    /// Where a bridge's clients sit: `user@seat`.
    pub fn bridged_seats(&self, prefix: &str) -> Vec<String> {
        self.bridged_clients(prefix)
            .iter()
            .filter_map(|k| self.clients.get(k))
            .map(|c| format!("{}@{}", c.user.as_deref().unwrap_or("?"), c.seat.as_deref().unwrap_or("-")))
            .collect()
    }
}
