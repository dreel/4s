//! The jam around this daemon (RFC 0014 phase 2): as a bridge, its link to
//! the authority; as an authority, the bridges following it.
//!
//! The link is one WebSocket to the authority. It says hello as a bridge,
//! follows (a snapshot, or the ops since its last), and from then on
//! applies the `replica_op` events in order and checks `replica_hash`
//! against the hashes it had. A gap, a mismatch, or a project the authority
//! replaced makes it follow again for a snapshot. Its clients' edits go up
//! as `replica.submit`, each with an op id; one waits for its answer and
//! then for the op that carries it, so the client sees its change applied
//! here when it is answered. Down, it reconnects with backoff and resends
//! what was not answered (the authority runs an op id once), resuming from
//! its last op when the authority still has the ops since.

use crate::core::{RpcError, Shared};
use fours_protocol::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;

/// The origin of changes the link applies, in events and the journal's
/// snapshot entries.
const ORIGIN: &str = "jam";
/// How long a client waits for the authority to answer and for the op.
const ANSWER_WAIT: Duration = Duration::from_secs(30);
/// `replica.hold`'s states.
const HOLD_NONE: u8 = 0;
const HOLD_BOTH: u8 = 1;
const HOLD_UP: u8 = 2;
/// How long `jam leave` waits for the link to close its connection.
const LEAVE_WAIT: Duration = Duration::from_secs(2);
const PING_EVERY: Duration = Duration::from_secs(2);
/// Clock exchanges before following (so a snapshot can be placed on the
/// authority's clock), then one a second for a while, then every few.
const CLOCK_FIRST: usize = 6;
const CLOCK_FAST: u64 = 15;
const CLOCK_EVERY: u64 = 3;
const BACKOFF_MAX: Duration = Duration::from_secs(5);

type Reply<T> = oneshot::Sender<Result<T, RpcError>>;

enum Ctl {
    Submit(ReplicaSubmitParams, Option<Reply<ReplicaSubmitResult>>),
    /// Any other request on the link's own connection (`session.peers`).
    Call(Value, Reply<Value>),
    Resync,
    /// `jam leave`: close the connection (the authority sees it go before
    /// the leave answers), then end.
    Leave,
}

/// How the core sends an edit it already shows (RFC 0014 phase 4): the
/// authority's answer comes back to `Core::replica_answered`.
pub struct Submitter(mpsc::UnboundedSender<Ctl>);

impl Submitter {
    pub fn send(&self, p: ReplicaSubmitParams) {
        let _ = self.0.send(Ctl::Submit(p, None));
    }
}

#[derive(Default)]
struct LinkStatus {
    connected: bool,
    error: Option<String>,
    pending: u32,
}

struct Link {
    url: String,
    ctl: mpsc::UnboundedSender<Ctl>,
    confirmed: watch::Receiver<u64>,
    status: Arc<Mutex<LinkStatus>>,
    task: tokio::task::JoinHandle<()>,
}

/// A bridge following this authority.
struct PeerState {
    name: String,
    user: Option<String>,
    since: Instant,
    rtt_ms: Option<f64>,
    /// Its performance events that reached the authority, and the late ones.
    sent: (u64, u64),
    /// Others' events it played, and the late ones, as it last reported.
    received: (u64, u64),
}

/// A slow, unreliable network for testing a bridge (`4sd --sim-network`):
/// every message the link sends or receives arrives `delay` ms plus up to
/// `jitter` ms after it was sent (in order, and without waiting for the
/// ones before: see `wire`), and each one received drops the connection
/// with probability `loss` (TCP hides a lost packet; a dropped connection
/// is what the link sees of a bad one).
#[derive(Debug, Clone, Copy, Default)]
pub struct SimNet {
    pub delay_ms: f64,
    pub jitter_ms: f64,
    pub loss: f64,
}

impl SimNet {
    /// `delay,jitter,loss`: ms, ms, and a fraction (e.g. `40,10,0.02`).
    pub fn parse(s: &str) -> Result<Self, String> {
        let v: Vec<f64> = s
            .split(',')
            .map(|x| x.trim().parse::<f64>().map_err(|_| format!("--sim-network: '{x}' is not a number")))
            .collect::<Result<_, _>>()?;
        let n = |i: usize| v.get(i).copied().unwrap_or(0.0);
        let sim = SimNet { delay_ms: n(0), jitter_ms: n(1), loss: n(2) };
        if v.len() > 3 || sim.delay_ms < 0.0 || sim.jitter_ms < 0.0 || !(0.0..1.0).contains(&sim.loss) {
            return Err("--sim-network takes delay,jitter,loss: ms, ms, and a fraction under 1".into());
        }
        Ok(sim)
    }
}

/// A small xorshift for the simulated network (no crate for it).
struct Dice(u64);

impl Dice {
    fn new() -> Self {
        let nanos =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(1);
        Dice((nanos as u64) | 1)
    }
    fn roll(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

pub struct Jam {
    link: Mutex<Option<Link>>,
    sim: Option<SimNet>,
    /// `replica.hold` (tests, on a simulated network): the link's messages
    /// wait while this is set (`HOLD_BOTH`: both ways; `HOLD_UP`: only
    /// those it sends).
    hold: watch::Sender<u8>,
    next_op: AtomicU64,
    /// Unique to this daemon process, so op ids never repeat.
    instance: String,
    peers: Mutex<BTreeMap<u64, PeerState>>,
}

impl Jam {
    pub fn new(sim: Option<SimNet>) -> Arc<Self> {
        let nanos =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        Arc::new(Self {
            link: Mutex::new(None),
            sim,
            hold: watch::channel(HOLD_NONE).0,
            next_op: AtomicU64::new(1),
            instance: format!("{:x}.{:x}", std::process::id(), nanos),
            peers: Mutex::new(BTreeMap::new()),
        })
    }

    /// `replica.join`: become a bridge of the authority at `url`.
    pub fn join(&self, core: &Shared, url: String, token: Option<String>, force: bool) -> Result<ReplicaInfo, RpcError> {
        if !(url.starts_with("ws://") || url.starts_with("wss://")) {
            return Err(RpcError::invalid("the authority's URL starts with ws:// (e.g. ws://studio.local:4440)"));
        }
        {
            // The core before the link, as everywhere (a closing
            // connection holds the core while it asks the link).
            let mut c = core.lock().unwrap();
            let mut link = self.link.lock().unwrap();
            if link.is_some() {
                return Err(RpcError::failed("already in a jam: `4s jam leave` first"));
            }
            c.replica_become_bridge(force)?;
            // Live notes played here go up as they happen.
            let (perf_tx, perf_rx) = mpsc::unbounded_channel();
            c.set_perf_up(Some(perf_tx));
            let (ctl, rx) = mpsc::unbounded_channel();
            // Edits shown here first go up through the same queue as the
            // others, so a client's requests reach the authority in order.
            c.set_submitter(Some(Submitter(ctl.clone())));
            // Samples the jam's state names and this bridge lacks are
            // fetched through the link (phase 5).
            let (blob_tx, blob_rx) = mpsc::unbounded_channel();
            c.set_blob_fetch(Some(blob_tx));
            tokio::spawn(fetch_blobs(core.clone(), ctl.clone(), blob_rx));
            drop(c);
            let (confirmed_tx, confirmed) = watch::channel(0);
            let status = Arc::new(Mutex::new(LinkStatus::default()));
            let task =
                tokio::spawn(run(
                core.clone(),
                url.clone(),
                token,
                rx,
                perf_rx,
                confirmed_tx,
                status.clone(),
                self.sim,
                self.hold.subscribe(),
            ));
            *link = Some(Link { url: url.clone(), ctl, confirmed, status, task });
        }
        tracing::info!("joining the jam at {url}");
        Ok(self.status(core))
    }

    /// `replica.leave`: back to an authority of its own, keeping the state.
    pub async fn leave(&self, core: &Shared) -> Result<ReplicaInfo, RpcError> {
        let Some(mut link) = self.link.lock().unwrap().take() else {
            return Err(RpcError::failed("not in a jam: this daemon is its own authority"));
        };
        // The link closes its connection and ends; if it does not in time,
        // it is stopped.
        let _ = link.ctl.send(Ctl::Leave);
        if tokio::time::timeout(LEAVE_WAIT, &mut link.task).await.is_err() {
            link.task.abort();
        }
        {
            let mut c = core.lock().unwrap();
            c.set_submitter(None);
            c.set_blob_fetch(None);
            c.replica_become_authority();
        }
        tracing::info!("left the jam at {}", link.url);
        Ok(self.status(core))
    }

    /// `replica.resync`: follow again for a snapshot.
    pub fn resync(&self, core: &Shared) -> Result<ReplicaInfo, RpcError> {
        match &*self.link.lock().unwrap() {
            Some(l) => {
                let _ = l.ctl.send(Ctl::Resync);
            }
            None => return Err(RpcError::failed("not in a jam: there is no authority to resync from")),
        }
        Ok(self.status(core))
    }

    /// `replica.hold`: on a simulated network (`4sd --sim-network`), hold
    /// every message the link sends or receives until released, then
    /// deliver them in order. Tests use it to have an edit in flight, or
    /// another's op not here yet, for as long as they look.
    pub fn hold(&self, core: &Shared, on: bool, up_only: bool) -> Result<ReplicaInfo, RpcError> {
        if self.sim.is_none() {
            return Err(RpcError::failed("holding the link is for testing on a simulated network (4sd --sim-network)"));
        }
        let state = match (on, up_only) {
            (false, _) => HOLD_NONE,
            (true, false) => HOLD_BOTH,
            (true, true) => HOLD_UP,
        };
        self.hold.send_replace(state);
        tracing::info!("jam link {}", ["released", "held", "held going up"][state as usize]);
        Ok(self.status(core))
    }

    pub fn status(&self, core: &Shared) -> ReplicaInfo {
        let mut info = core.lock().unwrap().replica_info();
        info.held = *self.hold.borrow() != HOLD_NONE;
        if let Some(l) = &*self.link.lock().unwrap() {
            let s = l.status.lock().unwrap();
            info.url = Some(l.url.clone());
            info.connected = s.connected;
            info.error = s.error.clone();
            info.pending = s.pending;
        }
        info.peers = self.peers.lock().unwrap().len() as u32;
        info
    }

    pub fn bridged(&self) -> bool {
        self.link.lock().unwrap().is_some()
    }

    fn link_parts(&self) -> Result<(mpsc::UnboundedSender<Ctl>, watch::Receiver<u64>), RpcError> {
        match &*self.link.lock().unwrap() {
            Some(l) => Ok((l.ctl.clone(), l.confirmed.clone())),
            None => Err(RpcError::failed("this daemon left the jam; send the request again")),
        }
    }

    /// Have the authority run a client's request; answer once the op it
    /// made is applied here.
    pub async fn forward(
        &self,
        request: Value,
        client: &str,
        origin: &str,
        user: &str,
        seat: Option<String>,
    ) -> Result<Value, RpcError> {
        let (ctl, mut confirmed) = self.link_parts()?;
        let op = format!("{}:{}", self.instance, self.next_op.fetch_add(1, Ordering::Relaxed));
        let p = ReplicaSubmitParams {
            op,
            client: client.to_string(),
            origin: origin.to_string(),
            user: user.to_string(),
            seat,
            request: Some(request),
            close: false,
        };
        let (tx, rx) = oneshot::channel();
        ctl.send(Ctl::Submit(p, Some(tx))).map_err(|_| RpcError::failed("this daemon left the jam"))?;
        let unreachable = || RpcError::unanswered("the jam's authority did not answer in time (is it reachable? see `4s jam`)");
        let r = tokio::time::timeout(ANSWER_WAIT, rx)
            .await
            .map_err(|_| unreachable())?
            .map_err(|_| RpcError::unanswered("this daemon left the jam before the authority answered"))??;
        tokio::time::timeout(ANSWER_WAIT, confirmed.wait_for(|s| *s >= r.seq))
            .await
            .map_err(|_| unreachable())?
            .map_err(|_| RpcError::unanswered("this daemon left the jam before the change arrived"))?;
        match r.error {
            Some(e) => Err(RpcError { code: e.code, message: e.message }),
            None => Ok(r.result.unwrap_or(Value::Null)),
        }
    }

    /// A client that sent requests through the link went away: its group
    /// and seat on the authority end too.
    pub fn client_gone(&self, client: &str, origin: &str, user: &str) {
        let Ok((ctl, _)) = self.link_parts() else { return };
        let op = format!("{}:{}", self.instance, self.next_op.fetch_add(1, Ordering::Relaxed));
        let p = ReplicaSubmitParams {
            op,
            client: client.to_string(),
            origin: origin.to_string(),
            user: user.to_string(),
            seat: None,
            request: None,
            close: true,
        };
        let _ = ctl.send(Ctl::Submit(p, None));
    }

    /// A request on the link's own connection (`session.peers`).
    pub async fn call(&self, request: Value) -> Result<Value, RpcError> {
        let (ctl, _) = self.link_parts()?;
        let (tx, rx) = oneshot::channel();
        ctl.send(Ctl::Call(request, tx)).map_err(|_| RpcError::failed("this daemon left the jam"))?;
        tokio::time::timeout(ANSWER_WAIT, rx)
            .await
            .map_err(|_| RpcError::failed("the jam's authority did not answer in time"))?
            .map_err(|_| RpcError::failed("the jam's authority disconnected before it answered"))?
    }

    // ---- an authority's bridges ---------------------------------------------

    pub fn peer_followed(&self, conn: u64, name: &str, user: Option<String>) {
        self.peers.lock().unwrap().entry(conn).or_insert(PeerState {
            name: name.to_string(),
            user,
            since: Instant::now(),
            rtt_ms: None,
            sent: (0, 0),
            received: (0, 0),
        });
    }

    /// A bridge's `replica.ping`.
    pub fn peer_ping(&self, conn: u64, p: &ReplicaPingParams) {
        if let Some(peer) = self.peers.lock().unwrap().get_mut(&conn) {
            peer.rtt_ms = p.rtt_ms.or(peer.rtt_ms);
            if let (Some(e), Some(l)) = (p.events, p.late) {
                peer.received = (e, l);
            }
        }
    }

    /// Whether connection `conn` is a bridge following this authority.
    pub fn is_peer(&self, conn: u64) -> bool {
        self.peers.lock().unwrap().contains_key(&conn)
    }

    /// One of a bridge's performance events reached this authority.
    pub fn peer_perf(&self, conn: u64, late: bool) {
        if let Some(p) = self.peers.lock().unwrap().get_mut(&conn) {
            p.sent.0 += 1;
            p.sent.1 += late as u64;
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
                events: p.sent.0 + p.received.0,
                late: p.sent.1 + p.received.1,
            })
            .collect()
    }
}

/// The link task: sessions with the authority, reconnecting with backoff
/// until the bridge leaves (the control channel closes) or is aborted.
#[allow(clippy::too_many_arguments)]
async fn run(
    core: Shared,
    url: String,
    token: Option<String>,
    mut ctl: mpsc::UnboundedReceiver<Ctl>,
    mut perf: mpsc::UnboundedReceiver<crate::core::Up>,
    confirmed: watch::Sender<u64>,
    status: Arc<Mutex<LinkStatus>>,
    sim: Option<SimNet>,
    hold: watch::Receiver<u8>,
) {
    let mut dice = Dice::new();
    let mut waiting: Vec<(ReplicaSubmitParams, Option<Reply<ReplicaSubmitResult>>)> = Vec::new();
    let mut backoff = Duration::from_millis(250);
    loop {
        let mut s = Session {
            core: &core,
            confirmed: &confirmed,
            status: &status,
            waiting: &mut waiting,
            sim,
            hold: hold.clone(),
            dice: &mut dice,
        };
        match s.run(&url, token.as_deref(), &mut ctl, &mut perf, &mut backoff).await {
            Ok(()) => return,
            Err(e) => {
                tracing::warn!("jam link to {url}: {e}; retrying in {:.1} s", backoff.as_secs_f64());
                core.lock().unwrap().set_link_up(false);
                let mut st = status.lock().unwrap();
                st.connected = false;
                st.error = Some(e);
            }
        }
        // Down: requests wait for the next session.
        let sleep = tokio::time::sleep(backoff);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                c = ctl.recv() => match c {
                    None => return,
                    Some(Ctl::Submit(p, reply)) => waiting.push((p, reply)),
                    Some(Ctl::Call(_, reply)) => {
                        let _ = reply.send(Err(RpcError::failed("the jam's authority is not connected")));
                    }
                    Some(Ctl::Resync) => core.lock().unwrap().replica_forget(),
                    Some(Ctl::Leave) => return,
                },
                // Played while down: too late for anyone else. (Note-offs
                // too: the authority ended this bridge's players' notes
                // when it saw the link go, `perf_peer_gone`.)
                Some(_) = perf.recv() => {}
            }
            status.lock().unwrap().pending = waiting.len() as u32;
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

enum Pending {
    Hello,
    Clock,
    Follow,
    Submit(String),
    Call(Reply<Value>),
    Ping(Instant),
    Perf,
}

struct Session<'a> {
    core: &'a Shared,
    confirmed: &'a watch::Sender<u64>,
    status: &'a Mutex<LinkStatus>,
    waiting: &'a mut Vec<(ReplicaSubmitParams, Option<Reply<ReplicaSubmitResult>>)>,
    sim: Option<SimNet>,
    hold: watch::Receiver<u8>,
    dice: &'a mut Dice,
}

/// What a session sends: requests (and what each one's answer is for),
/// and clock exchanges, stamped as they go.
#[derive(Default)]
struct Outbox {
    next_id: u64,
    pending: HashMap<u64, Pending>,
    msgs: Vec<Out>,
}

enum Out {
    Text(String),
    Clock(u64),
}

impl Outbox {
    fn call(&mut self, method: &str, params: Value, kind: Pending) {
        self.next_id += 1;
        self.pending.insert(self.next_id, kind);
        self.msgs.push(Out::Text(json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params }).to_string()));
    }

    fn clock(&mut self) {
        self.next_id += 1;
        self.pending.insert(self.next_id, Pending::Clock);
        self.msgs.push(Out::Clock(self.next_id));
    }
}

/// A bridge's fetcher (phase 5): each sample the jam's state names that
/// is not here is fetched from the authority, a chunk at a time
/// (`blob.get`), one sample after another, trying again (backing off) while
/// a pad still waits for it; the core checks its hash, keeps it, and gives
/// it to the pads. Ends when the link is left.
async fn fetch_blobs(core: Shared, ctl: mpsc::UnboundedSender<Ctl>, mut wanted: mpsc::UnboundedReceiver<(String, String)>) {
    // Each hash to fetch, when to try it next, its wait before the try
    // after, and how often its bytes came but were not taken. A hash that
    // waits does not hold up the others.
    struct Try {
        hash: String,
        at: tokio::time::Instant,
        wait: Duration,
        bad: u32,
    }
    let mut queue: Vec<Try> = Vec::new();
    let mut open = true;
    loop {
        // (The link is gone and nothing is left to try: no branch below
        // could run.)
        if !open && queue.is_empty() {
            return;
        }
        let next = queue.iter().map(|t| t.at).min();
        tokio::select! {
            got = wanted.recv(), if open => match got {
                Some((hash, _)) => {
                    if !queue.iter().any(|t| t.hash == hash) {
                        let at = tokio::time::Instant::now();
                        queue.push(Try { hash, at, wait: Duration::from_millis(250), bad: 0 });
                    }
                    continue;
                }
                None => open = false,
            },
            _ = tokio::time::sleep_until(next.unwrap_or_else(tokio::time::Instant::now)), if next.is_some() => {}
        }
        let now = tokio::time::Instant::now();
        let Some(i) = queue.iter().position(|t| t.at <= now) else { continue };
        let mut t = queue.swap_remove(i);
        if !core.lock().unwrap().blob_still_wanted(&t.hash) {
            continue;
        }
        let (cached, max) = {
            let c = core.lock().unwrap();
            (c.blob_cached(&t.hash), c.blob_max())
        };
        let got = match cached {
            Some(file) => tokio::fs::read(&file).await.map_err(|e| Fetch::Again(format!("{}: {e}", file.display()))),
            None => fetch_blob(&ctl, &t.hash, max).await,
        };
        let why = match got {
            Ok(bytes) => match core.lock().unwrap().blob_arrived(&t.hash, &bytes) {
                Ok(()) => continue,
                Err(e) if e.busy => e.why,
                Err(e) => {
                    t.bad += 1;
                    if e.last || t.bad >= BLOB_TRIES {
                        core.lock().unwrap().blob_failed(&t.hash, &e.why);
                        continue;
                    }
                    e.why
                }
            },
            Err(Fetch::Final(why)) => {
                core.lock().unwrap().blob_failed(&t.hash, &why);
                continue;
            }
            Err(Fetch::Again(why)) => why,
        };
        tracing::warn!("blob {}: {why}; trying again in {:.1} s", t.hash, t.wait.as_secs_f64());
        t.at = tokio::time::Instant::now() + t.wait;
        t.wait = (t.wait * 2).min(Duration::from_secs(5));
        queue.push(t);
    }
}

/// Times a blob's bytes may come but not be taken (they hash wrong, say)
/// before a bridge gives up on it.
const BLOB_TRIES: u32 = 3;

/// Why a fetch failed: worth another try, or not.
enum Fetch {
    Again(String),
    Final(String),
}

/// All of a sample's bytes, from the authority.
async fn fetch_blob(ctl: &mpsc::UnboundedSender<Ctl>, hash: &str, max: u64) -> Result<Vec<u8>, Fetch> {
    use Fetch::Again;
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        let (tx, rx) = oneshot::channel();
        let req = json!({ "method": "blob.get", "params": BlobGetParams { hash: hash.to_string(), offset: bytes.len() as u64 } });
        ctl.send(Ctl::Call(req, tx)).map_err(|_| Again("the link is gone".to_string()))?;
        let r = tokio::time::timeout(ANSWER_WAIT, rx)
            .await
            .map_err(|_| Again("the authority did not answer in time".to_string()))?
            .map_err(|_| Again("the link dropped".to_string()))?
            .map_err(|e| Again(e.message))?;
        let chunk: BlobChunk = serde_json::from_value(r).map_err(|e| Again(format!("blob.get: {e}")))?;
        if chunk.size > max {
            return Err(Fetch::Final(format!("{} bytes: over the {} limit", chunk.size, crate::core::mb(max))));
        }
        let data = base64_decode(&chunk.data).map_err(Again)?;
        if chunk.offset != bytes.len() as u64 || (data.is_empty() && (bytes.len() as u64) < chunk.size) {
            return Err(Again("the authority sent a chunk out of place".into()));
        }
        bytes.extend_from_slice(&data);
        if bytes.len() as u64 >= chunk.size {
            return Ok(bytes);
        }
    }
}

/// When a message sent now arrives through the simulated network: its
/// delay later, but never before one sent earlier (messages pipeline, so a
/// busy link does not add up their delays).
fn arrival(sim: Option<SimNet>, dice: &mut Dice, last: &mut tokio::time::Instant) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    let Some(sim) = sim else { return now };
    let ms = sim.delay_ms + sim.jitter_ms * dice.roll();
    *last = (*last).max(now + Duration::from_secs_f64(ms / 1000.0));
    *last
}

/// Sleep until `at`, to well under a millisecond (tokio's timer rounds up
/// to whole ones, which would skew the simulated network's legs unevenly
/// and the clock estimate with them): the timer for most of it, then
/// yielding.
async fn sleep_until_precisely(at: tokio::time::Instant) {
    tokio::time::sleep_until(at - Duration::from_millis(2)).await;
    while tokio::time::Instant::now() < at {
        tokio::task::yield_now().await;
    }
}

/// Aborts the link's socket tasks when a session ends.
struct Tasks(Vec<tokio::task::JoinHandle<()>>);

impl Drop for Tasks {
    fn drop(&mut self) {
        for t in &self.0 {
            t.abort();
        }
    }
}

type Incoming = Result<Message, tokio_tungstenite::tungstenite::Error>;

/// The socket's two directions as tasks, each message delivered when it
/// arrives through the simulated network (at once without one).
fn wire(
    ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    sim: Option<SimNet>,
    hold: watch::Receiver<u8>,
) -> (mpsc::UnboundedSender<String>, mpsc::UnboundedReceiver<Incoming>, oneshot::Receiver<()>, Tasks) {
    let (mut sink, mut source) = ws.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<Incoming>();
    // Fired once the socket is closed (everything sent before is out).
    let (closed_tx, closed) = oneshot::channel();
    let hold_out = hold.clone();
    let writer = tokio::spawn(async move {
        let (mut dice, mut last) = (Dice::new(), tokio::time::Instant::now());
        // Stamped when sent, then held for the network's delay.
        let (delayed_tx, mut delayed) = mpsc::unbounded_channel::<(tokio::time::Instant, String)>();
        let mut held = hold_out;
        let up = |h: &u8| *h == HOLD_NONE;
        let deliver = tokio::spawn(async move {
            while let Some((at, text)) = delayed.recv().await {
                sleep_until_precisely(at).await;
                let _ = held.wait_for(up).await;
                if sink.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
            let _ = closed_tx.send(());
        });
        while let Some(text) = out_rx.recv().await {
            let at = arrival(sim, &mut dice, &mut last);
            if delayed_tx.send((at, text)).is_err() {
                break;
            }
        }
        drop(delayed_tx);
        let _ = deliver.await;
    });
    let reader = tokio::spawn(async move {
        let (mut dice, mut last) = (Dice::new(), tokio::time::Instant::now());
        let (delayed_tx, mut delayed) = mpsc::unbounded_channel::<(tokio::time::Instant, Incoming)>();
        let in_tx2 = in_tx.clone();
        let mut held = hold;
        let down = |h: &u8| *h != HOLD_BOTH;
        let deliver = tokio::spawn(async move {
            while let Some((at, m)) = delayed.recv().await {
                sleep_until_precisely(at).await;
                let _ = held.wait_for(down).await;
                if in_tx2.send(m).is_err() {
                    break;
                }
            }
        });
        while let Some(m) = source.next().await {
            let at = arrival(sim, &mut dice, &mut last);
            let end = m.is_err();
            if delayed_tx.send((at, m)).is_err() || end {
                break;
            }
        }
        drop(delayed_tx);
        let _ = deliver.await;
    });
    (out_tx, in_rx, closed, Tasks(vec![writer, reader]))
}

impl Session<'_> {
    async fn run(
        &mut self,
        url: &str,
        token: Option<&str>,
        ctl: &mut mpsc::UnboundedReceiver<Ctl>,
        perf: &mut mpsc::UnboundedReceiver<crate::core::Up>,
        backoff: &mut Duration,
    ) -> Result<(), String> {
        let (ws, _) = tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::connect_async(url))
            .await
            .map_err(|_| "connect timed out".to_string())?
            .map_err(|e| format!("connect: {e}"))?;
        let (sink, mut source, mut closed, _tasks) = wire(ws, self.sim, self.hold.clone());
        let mut ob = Outbox::default();
        let (user, clock) = {
            let c = self.core.lock().unwrap();
            (c.host_user().to_string(), c.session_clock())
        };
        let hello = HelloParams {
            client_name: format!("bridge:{user}"),
            protocol_version: PROTOCOL_VERSION,
            token: token.map(str::to_string),
            user: Some(user),
            seat: None,
            auto_seat: Some(false),
            role: Some(Role::Bridge),
        };
        ob.call("session.hello", serde_json::to_value(hello).unwrap(), Pending::Hello);
        // The authority may be another process now (restarted at the same
        // address), with another clock: the estimate starts afresh.
        self.core.lock().unwrap().clock_new_link();
        // The follow goes after the first few clock exchanges, so a
        // snapshot can be placed on the authority's clock.
        ob.clock();
        let mut exchanges = 0usize;
        let mut follow_sent = false;
        let mut following = true;
        // Ops that arrive before the follow is answered wait for it.
        let mut early: Vec<ReplicaOp> = Vec::new();
        let mut held_back: Vec<crate::core::Up> = Vec::new();
        // Others' events that arrive before the follow is answered.
        // (With each one's event seq: the follow's answer says up to which
        // its held notes include them.)
        let mut early_perf: Vec<(u64, PerfEvent)> = Vec::new();
        // Requests not yet answered go again: the authority runs an op once.
        for (p, _) in self.waiting.iter() {
            let op = p.op.clone();
            ob.call("replica.submit", serde_json::to_value(p).unwrap(), Pending::Submit(op));
        }
        let mut ping = tokio::time::interval(PING_EVERY);
        let mut clock_tick = tokio::time::interval(Duration::from_secs(1));
        let mut clock_ticks = 0u64;
        let mut rtt: Option<f64> = None;
        loop {
            for m in std::mem::take(&mut ob.msgs) {
                let text = match m {
                    Out::Text(t) => t,
                    // Stamped as it goes (into the simulated network too).
                    Out::Clock(id) => json!({ "jsonrpc": "2.0", "id": id, "method": "clock.ping", "params": { "sent": clock.now() } })
                        .to_string(),
                };
                sink.send(text).map_err(|_| "send: the connection closed".to_string())?;
            }
            self.status.lock().unwrap().pending = self.waiting.len() as u32;
            tokio::select! {
                msg = source.recv() => {
                    let text = match msg {
                        Some(Ok(Message::Text(t))) => t,
                        Some(Ok(Message::Close(_))) | None => return Err("the authority closed the connection".into()),
                        Some(Err(e)) => return Err(format!("receive: {e}")),
                        Some(Ok(_)) => continue,
                    };
                    if let Some(sim) = self.sim && self.dice.roll() < sim.loss {
                        return Err("simulated loss: dropped the connection".into());
                    }
                    let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                    if let Some(id) = v.get("id").and_then(Value::as_u64) {
                        let result = match v.get("error") {
                            Some(e) => Err(RpcError {
                                code: e.get("code").and_then(Value::as_i64).unwrap_or(-32000) as i32,
                                message: e.get("message").and_then(Value::as_str).unwrap_or("error").to_string(),
                            }),
                            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        match ob.pending.remove(&id) {
                            Some(Pending::Hello) => {
                                let r = result.map_err(|e| format!("the authority refused the bridge: {}", e.message))?;
                                if r.get("role").and_then(Value::as_str) != Some("authority") {
                                    return Err("that daemon is a bridge itself: join its authority".into());
                                }
                                *backoff = Duration::from_millis(250);
                                self.core.lock().unwrap().set_link_up(true);
                                let mut st = self.status.lock().unwrap();
                                st.connected = true;
                                st.error = None;
                            }
                            Some(Pending::Clock) => {
                                let received = clock.now();
                                let info = result.ok().and_then(|r| serde_json::from_value::<ClockInfo>(r).ok());
                                match info.as_ref().and_then(|i| Some((i.sent?, i.now, i.shift, i.moves))) {
                                    Some((sent, remote, shift, moves)) => {
                                        self.core.lock().unwrap().clock_exchange(crate::clock::Exchange { sent, remote, received }, shift, moves)
                                    }
                                    None => tracing::warn!("jam: a clock.ping failed"),
                                }
                                // A failed ping counts too: the bridge follows
                                // anyway (with fewer exchanges) rather than stall.
                                exchanges += 1;
                                if !follow_sent {
                                    if exchanges < CLOCK_FIRST {
                                        ob.clock();
                                    } else {
                                        follow_sent = true;
                                        let resume = self.core.lock().unwrap().replica_resume();
                                        ob.call("replica.follow", serde_json::to_value(resume).unwrap(), Pending::Follow);
                                    }
                                }
                            }
                            Some(Pending::Follow) => {
                                let r: ReplicaFollowResult = result
                                    .map_err(|e| format!("follow: {}", e.message))
                                    .and_then(|r| serde_json::from_value(r).map_err(|e| format!("follow: {e}")))?;
                                let mut c = self.core.lock().unwrap();
                                let events = r.events;
                                let caught = c.replica_caught_up(r, ORIGIN) && early.drain(..).all(|op| c.replica_apply(&op, ORIGIN));
                                early.clear();
                                following = !caught;
                                if caught {
                                    // Only those after the answer's held notes: an
                                    // earlier one is in them (and its note-off may
                                    // have been lost as the authority's forwarding
                                    // started again).
                                    for (seq, ev) in early_perf.drain(..) {
                                        if seq > events {
                                            c.perf_remote(ev, None);
                                        }
                                    }
                                    for up in held_back.drain(..) {
                                        if let Some(ev) = c.perf_stamped(up) {
                                            ob.call("perf.event", serde_json::to_value(ev).unwrap(), Pending::Perf);
                                        }
                                    }
                                }
                                if !caught {
                                    c.replica_forget();
                                    let resume = c.replica_resume();
                                    ob.call("replica.follow", serde_json::to_value(resume).unwrap(), Pending::Follow);
                                }
                                self.confirmed.send_replace(c.replica_seq());
                            }
                            Some(Pending::Submit(op)) => {
                                if let Some(i) = self.waiting.iter().position(|(p, _)| p.op == op) {
                                    let (p, reply) = self.waiting.remove(i);
                                    let r = result.and_then(|r| {
                                        serde_json::from_value::<ReplicaSubmitResult>(r).map_err(|e| RpcError::failed(e.to_string()))
                                    });
                                    match reply {
                                        Some(reply) => {
                                            let _ = reply.send(r);
                                        }
                                        // An edit shown here already.
                                        None if !p.close => {
                                            let mut c = self.core.lock().unwrap();
                                            c.replica_answered(&op, r, ORIGIN);
                                            self.confirmed.send_replace(c.replica_seq());
                                        }
                                        None => {}
                                    }
                                }
                            }
                            Some(Pending::Call(reply)) => {
                                let _ = reply.send(result);
                            }
                            Some(Pending::Ping(at)) => rtt = Some(at.elapsed().as_secs_f64() * 1000.0),
                            Some(Pending::Perf) | None => {}
                        }
                    } else if v.get("method").and_then(Value::as_str) == Some(EVENT_NOTIFICATION) {
                        let event = &v["params"]["event"];
                        match event.get("type").and_then(Value::as_str) {
                            Some("replica_op") => {
                                let Ok(op) = serde_json::from_value::<ReplicaOp>(event["op"].clone()) else { continue };
                                if following {
                                    early.push(op);
                                    continue;
                                }
                                let mut c = self.core.lock().unwrap();
                                if !c.replica_apply(&op, ORIGIN) {
                                    tracing::info!("jam: op {} does not follow on from {}; taking a snapshot", op.seq, c.replica_seq());
                                    c.replica_forget();
                                    let resume = c.replica_resume();
                                    following = true;
                                    ob.call("replica.follow", serde_json::to_value(resume).unwrap(), Pending::Follow);
                                }
                                self.confirmed.send_replace(c.replica_seq());
                            }
                            Some("clock_shift") => {
                                if let Some(shift) = event["shift"].as_f64() {
                                    let moves = event["moves"].as_u64().unwrap_or(0);
                                    self.core.lock().unwrap().clock_remote_shift(shift, moves);
                                }
                            }
                            Some("replica_hash") if !following => {
                                let (Some(seq), Some(hash)) = (event["seq"].as_u64(), event["hash"].as_str()) else { continue };
                                let mut c = self.core.lock().unwrap();
                                if c.replica_check(seq, hash) {
                                    c.replica_forget();
                                    following = true;
                                    ob.call("replica.follow", json!({}), Pending::Follow);
                                }
                            }
                            // Missed events: catch up from the last op applied.
                            // Another player's note: it plays here at t + D.
                            // (While it catches up, after the follow answer:
                            // the events can overtake it.)
                            Some("perf_event") => {
                                let Ok(ev) = serde_json::from_value::<PerfEvent>(event["event"].clone()) else { continue };
                                if following {
                                    early_perf.push((v["params"]["seq"].as_u64().unwrap_or(u64::MAX), ev));
                                    continue;
                                }
                                self.core.lock().unwrap().perf_remote(ev, None);
                            }
                            Some("lagged") if !following => {
                                let resume = self.core.lock().unwrap().replica_resume();
                                following = true;
                                ob.call("replica.follow", serde_json::to_value(resume).unwrap(), Pending::Follow);
                            }
                            _ => {}
                        }
                    }
                }
                c = ctl.recv() => match c {
                    None | Some(Ctl::Leave) => {
                        // The socket closes once what was sent is out.
                        drop(sink);
                        let _ = tokio::time::timeout(LEAVE_WAIT, &mut closed).await;
                        return Ok(());
                    }
                    Some(Ctl::Submit(p, reply)) => {
                        let op = p.op.clone();
                        ob.call("replica.submit", serde_json::to_value(&p).unwrap(), Pending::Submit(op));
                        self.waiting.push((p, reply));
                    }
                    Some(Ctl::Call(req, reply)) => {
                        let method = req.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
                        let params = req.get("params").cloned().unwrap_or(json!({}));
                        ob.call(&method, params, Pending::Call(reply));
                    }
                    Some(Ctl::Resync) if !following => {
                        self.core.lock().unwrap().replica_forget();
                        following = true;
                        ob.call("replica.follow", json!({}), Pending::Follow);
                    }
                    Some(Ctl::Resync) => {}
                },
                _ = clock_tick.tick() => {
                    clock_ticks += 1;
                    if follow_sent && (clock_ticks <= CLOCK_FAST || clock_ticks % CLOCK_EVERY == 0) {
                        ob.clock();
                    }
                }
                // Held back while it catches up (the authority takes a
                // bridge's events once it follows), then sent in order.
                Some(up) = perf.recv() => {
                    if following {
                        held_back.push(up);
                    } else if let Some(ev) = self.core.lock().unwrap().perf_stamped(up) {
                        ob.call("perf.event", serde_json::to_value(ev).unwrap(), Pending::Perf);
                    }
                }
                _ = ping.tick() => {
                    let (events, late) = self.core.lock().unwrap().perf_counts();
                    let p = ReplicaPingParams { rtt_ms: rtt, events: Some(events), late: Some(late) };
                    ob.call("replica.ping", serde_json::to_value(p).unwrap(), Pending::Ping(Instant::now()));
                }
            }
        }
    }
}
