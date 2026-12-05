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
const PING_EVERY: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(5);

type Reply<T> = oneshot::Sender<Result<T, RpcError>>;

enum Ctl {
    Submit(ReplicaSubmitParams, Option<Reply<ReplicaSubmitResult>>),
    /// Any other request on the link's own connection (`session.peers`).
    Call(Value, Reply<Value>),
    Resync,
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
}

/// A slow, unreliable network for testing a bridge (`4sd --sim-network`):
/// every message the link sends or receives waits `delay` ms plus up to
/// `jitter` ms, and each one received drops the connection with
/// probability `loss` (TCP hides a lost packet; a dropped connection is
/// what the link sees of a bad one).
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
            drop(c);
            let (ctl, rx) = mpsc::unbounded_channel();
            let (confirmed_tx, confirmed) = watch::channel(0);
            let status = Arc::new(Mutex::new(LinkStatus::default()));
            let task = tokio::spawn(run(core.clone(), url.clone(), token, rx, confirmed_tx, status.clone(), self.sim));
            *link = Some(Link { url: url.clone(), ctl, confirmed, status, task });
        }
        tracing::info!("joining the jam at {url}");
        Ok(self.status(core))
    }

    /// `replica.leave`: back to an authority of its own, keeping the state.
    pub fn leave(&self, core: &Shared) -> Result<ReplicaInfo, RpcError> {
        let Some(link) = self.link.lock().unwrap().take() else {
            return Err(RpcError::failed("not in a jam: this daemon is its own authority"));
        };
        link.task.abort();
        core.lock().unwrap().replica_become_authority();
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

    pub fn status(&self, core: &Shared) -> ReplicaInfo {
        let mut info = core.lock().unwrap().replica_info();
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
        let unreachable = || RpcError::failed("the jam's authority did not answer in time (is it reachable? see `4s jam`)");
        let r = tokio::time::timeout(ANSWER_WAIT, rx)
            .await
            .map_err(|_| unreachable())?
            .map_err(|_| RpcError::failed("this daemon left the jam before the authority answered"))??;
        tokio::time::timeout(ANSWER_WAIT, confirmed.wait_for(|s| *s >= r.seq))
            .await
            .map_err(|_| unreachable())?
            .map_err(|_| RpcError::failed("this daemon left the jam before the change arrived"))?;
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

/// The link task: sessions with the authority, reconnecting with backoff
/// until the bridge leaves (the control channel closes) or is aborted.
async fn run(
    core: Shared,
    url: String,
    token: Option<String>,
    mut ctl: mpsc::UnboundedReceiver<Ctl>,
    confirmed: watch::Sender<u64>,
    status: Arc<Mutex<LinkStatus>>,
    sim: Option<SimNet>,
) {
    let mut dice = Dice::new();
    let mut waiting: Vec<(ReplicaSubmitParams, Option<Reply<ReplicaSubmitResult>>)> = Vec::new();
    let mut backoff = Duration::from_millis(250);
    loop {
        let mut s = Session { core: &core, confirmed: &confirmed, status: &status, waiting: &mut waiting, sim, dice: &mut dice };
        match s.run(&url, token.as_deref(), &mut ctl, &mut backoff).await {
            Ok(()) => return,
            Err(e) => {
                tracing::warn!("jam link to {url}: {e}; retrying in {:.1} s", backoff.as_secs_f64());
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
                },
            }
            status.lock().unwrap().pending = waiting.len() as u32;
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

enum Pending {
    Hello,
    Follow,
    Submit(String),
    Call(Reply<Value>),
    Ping(Instant),
}

struct Session<'a> {
    core: &'a Shared,
    confirmed: &'a watch::Sender<u64>,
    status: &'a Mutex<LinkStatus>,
    waiting: &'a mut Vec<(ReplicaSubmitParams, Option<Reply<ReplicaSubmitResult>>)>,
    sim: Option<SimNet>,
    dice: &'a mut Dice,
}

impl Session<'_> {
    /// The simulated network's wait for one message.
    async fn lag(&mut self) {
        if let Some(sim) = self.sim {
            let ms = sim.delay_ms + sim.jitter_ms * self.dice.roll();
            if ms > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(ms / 1000.0)).await;
            }
        }
    }
}

impl Session<'_> {
    async fn run(
        &mut self,
        url: &str,
        token: Option<&str>,
        ctl: &mut mpsc::UnboundedReceiver<Ctl>,
        backoff: &mut Duration,
    ) -> Result<(), String> {
        let (ws, _) = tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::connect_async(url))
            .await
            .map_err(|_| "connect timed out".to_string())?
            .map_err(|e| format!("connect: {e}"))?;
        let (mut sink, mut source) = ws.split();
        let mut next_id = 0u64;
        let mut pending: HashMap<u64, Pending> = HashMap::new();
        let mut send = |sink_msgs: &mut Vec<String>, pending: &mut HashMap<u64, Pending>, method: &str, params: Value, kind: Pending| {
            next_id += 1;
            pending.insert(next_id, kind);
            sink_msgs.push(json!({ "jsonrpc": "2.0", "id": next_id, "method": method, "params": params }).to_string());
        };
        let mut out: Vec<String> = Vec::new();
        let user = self.core.lock().unwrap().host_user().to_string();
        let hello = HelloParams {
            client_name: format!("bridge:{user}"),
            protocol_version: PROTOCOL_VERSION,
            token: token.map(str::to_string),
            user: Some(user),
            seat: None,
            auto_seat: Some(false),
            role: Some(Role::Bridge),
        };
        send(&mut out, &mut pending, "session.hello", serde_json::to_value(hello).unwrap(), Pending::Hello);
        let resume = self.core.lock().unwrap().replica_resume();
        send(&mut out, &mut pending, "replica.follow", serde_json::to_value(resume).unwrap(), Pending::Follow);
        let mut following = true;
        // Ops that arrive before the follow is answered wait for it.
        let mut early: Vec<ReplicaOp> = Vec::new();
        // Requests not yet answered go again: the authority runs an op once.
        for (p, _) in self.waiting.iter() {
            let op = p.op.clone();
            send(&mut out, &mut pending, "replica.submit", serde_json::to_value(p).unwrap(), Pending::Submit(op));
        }
        let mut ping = tokio::time::interval(PING_EVERY);
        let mut rtt: Option<f64> = None;
        loop {
            for m in std::mem::take(&mut out) {
                self.lag().await;
                sink.send(Message::text(m)).await.map_err(|e| format!("send: {e}"))?;
            }
            self.status.lock().unwrap().pending = self.waiting.len() as u32;
            tokio::select! {
                msg = source.next() => {
                    let text = match msg {
                        Some(Ok(Message::Text(t))) => t,
                        Some(Ok(Message::Close(_))) | None => return Err("the authority closed the connection".into()),
                        Some(Err(e)) => return Err(format!("receive: {e}")),
                        Some(Ok(_)) => continue,
                    };
                    self.lag().await;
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
                        match pending.remove(&id) {
                            Some(Pending::Hello) => {
                                let r = result.map_err(|e| format!("the authority refused the bridge: {}", e.message))?;
                                if r.get("role").and_then(Value::as_str) != Some("authority") {
                                    return Err("that daemon is a bridge itself: join its authority".into());
                                }
                                *backoff = Duration::from_millis(250);
                                let mut st = self.status.lock().unwrap();
                                st.connected = true;
                                st.error = None;
                            }
                            Some(Pending::Follow) => {
                                let r: ReplicaFollowResult = result
                                    .map_err(|e| format!("follow: {}", e.message))
                                    .and_then(|r| serde_json::from_value(r).map_err(|e| format!("follow: {e}")))?;
                                let mut c = self.core.lock().unwrap();
                                let caught = c.replica_caught_up(r, ORIGIN) && early.drain(..).all(|op| c.replica_apply(&op, ORIGIN));
                                early.clear();
                                following = !caught;
                                if !caught {
                                    c.replica_forget();
                                    let resume = c.replica_resume();
                                    send(&mut out, &mut pending, "replica.follow", serde_json::to_value(resume).unwrap(), Pending::Follow);
                                }
                                self.confirmed.send_replace(c.replica_seq());
                            }
                            Some(Pending::Submit(op)) => {
                                if let Some(i) = self.waiting.iter().position(|(p, _)| p.op == op) {
                                    let (_, reply) = self.waiting.remove(i);
                                    let r = result.and_then(|r| {
                                        serde_json::from_value::<ReplicaSubmitResult>(r).map_err(|e| RpcError::failed(e.to_string()))
                                    });
                                    if let Some(reply) = reply {
                                        let _ = reply.send(r);
                                    }
                                }
                            }
                            Some(Pending::Call(reply)) => {
                                let _ = reply.send(result);
                            }
                            Some(Pending::Ping(at)) => rtt = Some(at.elapsed().as_secs_f64() * 1000.0),
                            None => {}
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
                                    send(&mut out, &mut pending, "replica.follow", serde_json::to_value(resume).unwrap(), Pending::Follow);
                                }
                                self.confirmed.send_replace(c.replica_seq());
                            }
                            Some("replica_hash") if !following => {
                                let (Some(seq), Some(hash)) = (event["seq"].as_u64(), event["hash"].as_str()) else { continue };
                                let mut c = self.core.lock().unwrap();
                                if c.replica_check(seq, hash) {
                                    c.replica_forget();
                                    following = true;
                                    send(&mut out, &mut pending, "replica.follow", json!({}), Pending::Follow);
                                }
                            }
                            // Missed events: catch up from the last op applied.
                            Some("lagged") if !following => {
                                let resume = self.core.lock().unwrap().replica_resume();
                                following = true;
                                send(&mut out, &mut pending, "replica.follow", serde_json::to_value(resume).unwrap(), Pending::Follow);
                            }
                            _ => {}
                        }
                    }
                }
                c = ctl.recv() => match c {
                    None => {
                        let _ = sink.close().await;
                        return Ok(());
                    }
                    Some(Ctl::Submit(p, reply)) => {
                        let op = p.op.clone();
                        send(&mut out, &mut pending, "replica.submit", serde_json::to_value(&p).unwrap(), Pending::Submit(op));
                        self.waiting.push((p, reply));
                    }
                    Some(Ctl::Call(req, reply)) => {
                        let method = req.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
                        let params = req.get("params").cloned().unwrap_or(json!({}));
                        send(&mut out, &mut pending, &method, params, Pending::Call(reply));
                    }
                    Some(Ctl::Resync) if !following => {
                        self.core.lock().unwrap().replica_forget();
                        following = true;
                        send(&mut out, &mut pending, "replica.follow", json!({}), Pending::Follow);
                    }
                    Some(Ctl::Resync) => {}
                },
                _ = ping.tick() => {
                    send(&mut out, &mut pending, "replica.ping", json!({ "rtt_ms": rtt }), Pending::Ping(Instant::now()));
                }
            }
        }
    }
}
