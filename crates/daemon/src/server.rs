//! JSON-RPC 2.0 over WebSocket. One task per connection; requests are parsed
//! into the typed `Request` enum from `fours-protocol` and dispatched to the
//! core. Events are pushed as `event` notifications to subscribed connections.

use crate::core::preview::PreviewRoute;
use crate::core::replica::Route;
use crate::core::{RpcError, Shared, error_json};
use crate::link::Jam;
use fours_engine::{offline, params};
use fours_protocol::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

/// Process-level context for connection handlers.
pub struct Daemon {
    pub info: Arc<DaemonInfo>,
    pub shutdown: Arc<Notify>,
    pub started: std::time::Instant,
    /// The jam: a bridge's link, an authority's bridges (RFC 0014).
    pub jam: Arc<Jam>,
    pub clock: Arc<crate::clock::SessionClock>,
}

/// How often an authority sends bridges its hash.
const HASH_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

pub async fn serve(
    core: Shared,
    listener: TcpListener,
    token: Option<String>,
    info: Arc<DaemonInfo>,
    shutdown: Arc<Notify>,
    jam: Arc<Jam>,
) {
    let ids = Arc::new(AtomicU64::new(1));
    {
        let (core, jam) = (core.clone(), jam.clone());
        tokio::spawn(async move {
            let mut every = tokio::time::interval(HASH_EVERY);
            loop {
                every.tick().await;
                if jam.has_peers() {
                    core.lock().unwrap().replica_tick();
                }
            }
        });
    }
    {
        // Knob moves due, and gestures that ended (`Core::perf_tick`).
        let core = core.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_millis(10));
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                every.tick().await;
                core.lock().unwrap().perf_tick();
            }
        });
    }
    let clock = core.lock().unwrap().session_clock();
    {
        // The authority's clock moving at once reaches its bridges at once.
        let (core, jam, clock) = (core.clone(), jam.clone(), clock.clone());
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_millis(20));
            let mut last = clock.moves();
            loop {
                every.tick().await;
                let moves = clock.moves();
                if moves != last {
                    last = moves;
                    if jam.has_peers() {
                        core.lock().unwrap().clock_shifted(clock.shift(), moves);
                    }
                }
            }
        });
    }
    let daemon = Arc::new(Daemon { info, shutdown, started: std::time::Instant::now(), jam, clock });
    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!("accept failed: {e}");
                continue;
            }
        };
        let id = ids.fetch_add(1, Ordering::Relaxed);
        tracing::debug!("connection {id} from {addr}");
        let local = addr.ip().to_canonical().is_loopback();
        tokio::spawn(handle_connection(core.clone(), daemon.clone(), stream, id, local, token.clone()));
    }
}

struct Conn {
    id: u64,
    name: String,
    /// Connected from the engine host itself.
    local: bool,
    /// Owner of this connection's undo history (None: the host user).
    user: Option<String>,
    authed: bool,
    subscription: Option<JoinHandle<()>>,
    /// The seat it asked for at hello.
    seat: Option<String>,
    /// On a bridge: it sent requests to the authority (which seated it there).
    forwarded: bool,
    /// It said hello as a bridge (a peer once it follows).
    bridge: bool,
}

async fn handle_connection(
    core: Shared,
    daemon: Arc<Daemon>,
    stream: TcpStream,
    id: u64,
    local: bool,
    token: Option<String>,
) {
    let ws = match tokio_tungstenite::accept_async(stream).await {
        Ok(ws) => ws,
        Err(e) => {
            tracing::debug!("websocket handshake failed: {e}");
            return;
        }
    };
    let (mut sink, mut source) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if sink.send(Message::text(m)).await.is_err() {
                break;
            }
        }
    });

    let mut conn =
        Conn {
            id,
            name: format!("client-{id}"),
            local,
            user: None,
            authed: token.is_none(),
            subscription: None,
            seat: None,
            forwarded: false,
            bridge: false,
        };
    while let Some(msg) = source.next().await {
        match msg {
            Ok(Message::Text(text)) => {
                let (resp, then_shutdown) = handle_text(&core, &daemon, &mut conn, &tx, token.as_deref(), text.as_str()).await;
                if let Some(resp) = resp {
                    let _ = tx.send(resp);
                }
                if then_shutdown {
                    // Let the writer flush the response before the process exits.
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    daemon.shutdown.notify_one();
                }
            }
            Ok(Message::Close(_)) | Err(_) => break,
            _ => {}
        }
    }
    if let Some(h) = conn.subscription.take() {
        h.abort();
    }
    // An undo group left open ends with the connection (journaled as its
    // `history.group_end`). Notes this connection was holding end with it,
    // and it leaves its seat.
    {
        let client = format!("conn:{}", conn.id);
        let mut c = core.lock().unwrap();
        if c.has_group(&client) {
            let _ = c.handle(Request::HistoryGroupEnd(Empty {}), &conn.name, &client, conn.user.as_deref());
        }
        c.client_gone(&client);
        // A bridge that went: its clients leave too.
        if daemon.jam.peer_gone(conn.id) {
            tracing::info!("bridge {} left the jam", conn.name);
            // Its players' keys are up now, everywhere.
            c.perf_peer_gone(conn.id);
        }
        c.perf_conn_gone(conn.id);
        for b in c.bridged_clients(&format!("bridge:{}/", conn.id)) {
            c.bridged_gone(&b);
        }
        if conn.forwarded {
            let user = conn.user.clone().unwrap_or_else(|| c.host_user().to_string());
            daemon.jam.client_gone(&client, &conn.name, &user);
        }
    }
    drop(tx);
    let _ = writer.await;
    tracing::debug!("connection {id} closed");
}

fn response(id: &Value, result: Result<Value, RpcError>) -> String {
    let body = match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": error_json(e.code, &e.message) }),
    };
    body.to_string()
}

/// Returns the response (if the request had an id) and whether the daemon
/// should shut down after sending it.
async fn handle_text(
    core: &Shared,
    daemon: &Daemon,
    conn: &mut Conn,
    tx: &mpsc::UnboundedSender<String>,
    token: Option<&str>,
    text: &str,
) -> (Option<String>, bool) {
    let v: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return (Some(response(&Value::Null, Err(RpcError { code: -32700, message: e.to_string() }))), false),
    };
    let id = v.get("id").cloned();
    let reply = |r: Result<Value, RpcError>| id.as_ref().map(|id| response(id, r));
    let Some(method) = v.get("method").and_then(Value::as_str) else {
        return (reply(Err(RpcError { code: -32600, message: "missing method".into() })), false);
    };
    let req = match parse_request(method, v.get("params").cloned()) {
        Ok(r) => r,
        Err(e) => {
            let code = if METHODS.contains(&method) { -32602 } else { -32601 };
            return (reply(Err(RpcError { code, message: e })), false);
        }
    };
    if !conn.authed && !matches!(req, Request::Hello(_)) {
        let err = RpcError { code: -32001, message: "unauthorized: call session.hello with a token first".into() };
        return (reply(Err(err)), false);
    }
    let shutdown = matches!(req, Request::DaemonShutdown(_));

    let result = match req {
        Request::Hello(p) => hello(core, conn, token, p),
        r if !conn.local && matches!(r.kind(), Method::ReplicaJoin | Method::ReplicaLeave | Method::ReplicaResync | Method::ReplicaHold) => {
            Err(RpcError::failed("only a client on this machine can change its place in a jam"))
        }
        Request::EventsSubscribe(p) => Ok(subscribe(core, conn, tx, p)),
        Request::EventsUnsubscribe(_) => {
            if let Some(h) = conn.subscription.take() {
                h.abort();
            }
            Ok(json!({}))
        }
        Request::RenderOffline(p) => render(core, p, &format!("conn:{}", conn.id)).await,
        Request::SampleAnalyze(p) => analyze(core, p).await,
        Request::DaemonInfo(_) => {
            let mut info = (*daemon.info).clone();
            info.uptime = daemon.started.elapsed().as_secs_f64();
            info.role = core.lock().unwrap().role();
            Ok(serde_json::to_value(info).unwrap())
        }
        Request::DaemonShutdown(_) => {
            tracing::info!("shutdown requested by {}", conn.name);
            Ok(json!({}))
        }
        Request::ReplicaStatus(_) => Ok(serde_json::to_value(daemon.jam.status(core)).unwrap()),
        // Local clients only: refused above.
        Request::ReplicaJoin(p) => {
            daemon.jam.join(core, p.url, p.token, p.force.unwrap_or(false)).map(|i| serde_json::to_value(i).unwrap())
        }
        Request::ReplicaLeave(_) => daemon.jam.leave(core).await.map(|i| serde_json::to_value(i).unwrap()),
        Request::ReplicaResync(_) => daemon.jam.resync(core).map(|i| serde_json::to_value(i).unwrap()),
        Request::ReplicaHold(p) => daemon.jam.hold(core, p.on, p.up_only).map(|i| serde_json::to_value(i).unwrap()),
        Request::ReplicaFollow(p) => follow(core, daemon, conn, tx, p),
        Request::ReplicaSubmit(p) => {
            let client = format!("bridge:{}/{}", conn.id, p.client);
            let origin = format!("{}/{}", conn.name, p.origin);
            let mut c = core.lock().unwrap();
            let r = match c.replica_done(&p.op) {
                Some(r) => r,
                None => c.replica_submit(p, &client, &origin),
            };
            Ok(serde_json::to_value(r).unwrap())
        }
        Request::ClockPing(p) => {
            // Stamped before taking the core lock, which may be busy.
            let now = daemon.clock.now();
            Ok(serde_json::to_value(core.lock().unwrap().clock_info(p.sent, now)).unwrap())
        }
        Request::ReplicaPing(p) => {
            daemon.jam.peer_ping(conn.id, &p);
            Ok(json!({}))
        }
        // A bridge's player: play it at t + D and pass it on to the others.
        Request::PerfEvent(p) if daemon.jam.is_peer(conn.id) => {
            let t = p.t;
            if let Some(late) = core.lock().unwrap().perf_remote(p, Some(conn.id)) {
                daemon.jam.peer_perf(conn.id, late);
            }
            Ok(json!({ "t": t }))
        }
        // A bridge's player before it follows: not on the jam's clock yet
        // (its link holds them back until then).
        Request::PerfEvent(_) if conn.bridge => Err(RpcError::failed("a bridge's performance waits until it follows")),
        Request::SessionPeers(_) if daemon.jam.bridged() => {
            daemon.jam.call(json!({ "method": "session.peers", "params": {} })).await
        }
        Request::SessionPeers(_) => {
            let c = core.lock().unwrap();
            Ok(serde_json::to_value(PeersResult { authority: Some(daemon.info.url.clone()), peers: daemon.jam.peers(&c) }).unwrap())
        }
        // A bridge's preview send (RFC 0015) waits for its op.
        Request::PreviewCommit(_) if core.lock().unwrap().role() == Role::Bridge => {
            let client = format!("conn:{}", conn.id);
            let user = conn.user.clone().unwrap_or_else(|| core.lock().unwrap().host_user().to_string());
            conn.forwarded = true;
            bridge_preview_commit(core, daemon, &client, &conn.name, &user, conn.seat.clone()).await
        }
        other => {
            // Holder key: the connection id alone, which a renaming
            // `session.hello` cannot change.
            let client = format!("conn:{}", conn.id);
            // Decided and, when local, handled under one lock, so a preview
            // that ends meanwhile cannot route it differently in `handle`.
            let routed = {
                let mut c = core.lock().unwrap();
                let route = match c.preview_route(&other, &client) {
                    // Held here (`Core::handle`), or refused while previewing.
                    PreviewRoute::Hold => Route::Local,
                    PreviewRoute::Refuse(why) => Route::Refuse(why),
                    PreviewRoute::Pass if c.role() == Role::Bridge => c.bridge_route(&other, &client),
                    PreviewRoute::Pass => Route::Local,
                };
                match route {
                    Route::Local => Err(c.handle(other, &conn.name, &client, conn.user.as_deref())),
                    route => Ok((route, other)),
                }
            };
            match routed {
                Err(done) => done,
                Ok((route, other)) => match route {
                    Route::Local => unreachable!("handled above"),
                    Route::Refuse(why) => Err(RpcError::failed(why)),
                    // Shown here at once, then ordered by the authority.
                    Route::Predict => {
                        let mut c = core.lock().unwrap();
                        let user = conn.user.clone().unwrap_or_else(|| c.host_user().to_string());
                        conn.forwarded = true;
                        c.replica_predict(other, &conn.name, &client, &user, conn.seat.clone())
                    }
                    Route::Forward => {
                        // Named, so the authority never takes it for its own host's.
                        let user = conn.user.clone().unwrap_or_else(|| core.lock().unwrap().host_user().to_string());
                        conn.forwarded = true;
                        let request = serde_json::to_value(&other).unwrap();
                        daemon.jam.forward(request, &client, &conn.name, &user, conn.seat.clone()).await
                    }
                    Route::Upload => {
                        let Request::SamplerLoad(p) = other else { unreachable!("only a sampler load is uploaded") };
                        let user = conn.user.clone().unwrap_or_else(|| core.lock().unwrap().host_user().to_string());
                        conn.forwarded = true;
                        bridge_sampler_load(core, daemon, p, &client, &conn.name, &user, conn.seat.clone()).await
                    }
                },
            }
        }
    };
    (reply(result), shutdown)
}

/// A bridge's preview send (RFC 0015): every held edit goes to the
/// authority as one `preview.apply`, answered once its op is here; then
/// preview ends (the held keys show the shared values, which are the sent
/// ones). Refused: the preview stays as it was.
async fn bridge_preview_commit(
    core: &Shared,
    daemon: &Daemon,
    client: &str,
    origin: &str,
    user: &str,
    seat: Option<String>,
) -> Result<Value, RpcError> {
    let sets = core.lock().unwrap().preview_sending(true)?;
    if sets.is_empty() {
        return core.lock().unwrap().preview_end(origin).map(|i| serde_json::to_value(i).unwrap());
    }
    let request = serde_json::to_value(Request::PreviewApply(PreviewApplyParams { sets })).unwrap();
    let sent = daemon.jam.forward(request, client, origin, user, seat).await;
    let mut c = core.lock().unwrap();
    match sent {
        // Sent. A new project meanwhile may have ended the preview already.
        Ok(_) if !c.previewing() => Ok(serde_json::to_value(c.preview_info()).unwrap()),
        Ok(_) => c.preview_end(origin).map(|i| serde_json::to_value(i).unwrap()),
        Err(e) => {
            let _ = c.preview_sending(false);
            // A dropped link or a timeout (not the authority's refusal) may
            // come after it went in.
            if e.code != crate::core::UNANSWERED {
                return Err(e);
            }
            Err(RpcError { message: format!("{} (the send may still have reached the authority: check the jam before sending again)", e.message), ..e })
        }
    }
}

/// A sampler load on a bridge (RFC 0014 phase 5): the file is here (a path
/// on this host, or an upload to it). Its bytes go into this bridge's blob
/// cache and up to the authority (`sample.upload`, in small chunks, the
/// authority checking they hash as they should), then the load goes there,
/// naming that upload. The op it makes names the sample by its hash, which
/// this bridge has; the other replicas fetch it (`blob.get`).
async fn bridge_sampler_load(
    core: &Shared,
    daemon: &Daemon,
    mut p: SamplerLoadParams,
    client: &str,
    origin: &str,
    user: &str,
    seat: Option<String>,
) -> Result<Value, RpcError> {
    let (known, here) = {
        let c = core.lock().unwrap();
        let known = c.bridge_load_check(&p)?;
        (known, p.path.as_deref().is_some_and(|path| c.resolve_data_path(path).is_file()))
    };
    if known || (p.path.is_some() && !here) {
        // A sample the jam has (the sample editor's region of a pad's
        // file), or a path that is not a file here: one the authority
        // reads on its host, as before phase 5.
        let request = serde_json::to_value(Request::SamplerLoad(p)).unwrap();
        return daemon.jam.forward(request, client, origin, user, seat).await;
    }
    let file = {
        let c = core.lock().unwrap();
        match (&p.path, &p.upload) {
            (Some(path), None) => c.resolve_data_path(path),
            (None, Some(token)) => c.upload_file(token)?,
            _ => return Err(RpcError::invalid("give a path or an upload")),
        }
    };
    let meta = tokio::fs::metadata(&file).await.map_err(|e| RpcError::invalid(format!("{}: {e}", file.display())))?;
    if !meta.is_file() || meta.len() > MAX_UPLOAD_TOTAL_BYTES {
        return Err(RpcError::invalid(format!(
            "{}: not a file, or over {} MB",
            file.display(),
            MAX_UPLOAD_TOTAL_BYTES / 1024 / 1024
        )));
    }
    let bytes = tokio::fs::read(&file).await.map_err(|e| RpcError::invalid(format!("{}: {e}", file.display())))?;
    let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "sample.wav".into());
    let hash = core.lock().unwrap().blob_keep_own(&name, &bytes).map_err(RpcError::failed)?;
    tracing::info!("sampler.load: sending {name} ({} bytes, sha256 {hash}) to the authority", bytes.len());
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let token = format!("bridge-{}-{nanos:x}", std::process::id());
    let chunks: Vec<&[u8]> = if bytes.is_empty() { vec![&bytes[..]] } else { bytes.chunks(BLOB_CHUNK_BYTES).collect() };
    let (mut offset, last) = (0u64, chunks.len() - 1);
    let mut done: Option<SampleUploadResult> = None;
    for (i, chunk) in chunks.iter().enumerate() {
        let up = SampleUploadParams {
            upload: token.clone(),
            name: name.clone(),
            offset,
            data: base64_encode(chunk),
            done: i == last,
            hash: (i == last).then(|| hash.clone()),
        };
        let r = daemon.jam.call(json!({ "method": "sample.upload", "params": up })).await?;
        offset += chunk.len() as u64;
        if i == last {
            done = serde_json::from_value(r).ok();
        }
    }
    if done.as_ref().and_then(|d| d.hash.as_deref()) != Some(hash.as_str()) {
        return Err(RpcError::failed("the authority did not keep the sample as sent (its hash differs)"));
    }
    (p.path, p.upload) = (None, Some(token));
    let request = serde_json::to_value(Request::SamplerLoad(p)).unwrap();
    daemon.jam.forward(request, client, origin, user, seat).await
}

fn hello(core: &Shared, conn: &mut Conn, token: Option<&str>, p: HelloParams) -> Result<Value, RpcError> {
    if p.protocol_version != PROTOCOL_VERSION {
        return Err(RpcError::failed(format!(
            "protocol version mismatch: client {} vs daemon {PROTOCOL_VERSION}",
            p.protocol_version
        )));
    }
    if let Some(t) = token
        && p.token.as_deref() != Some(t)
    {
        return Err(RpcError { code: -32001, message: "unauthorized: bad token".into() });
    }
    conn.authed = true;
    if !p.client_name.trim().is_empty() {
        conn.name = p.client_name.trim().to_string();
    }
    conn.user = p.user.clone().map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    conn.seat = p.seat.clone();
    conn.bridge = p.role == Some(Role::Bridge);
    let client_id = format!("{}#{}", conn.name, conn.id);
    let mut c = core.lock().unwrap();
    let role = c.role();
    let (seat, choose_seat) = c.client_hello(
        &format!("conn:{}", conn.id),
        &client_id,
        p.user,
        p.seat,
        p.auto_seat.unwrap_or(true),
        conn.local,
        &conn.name,
    )?;
    Ok(serde_json::to_value(HelloResult {
        protocol_version: PROTOCOL_VERSION,
        server_version: env!("CARGO_PKG_VERSION").into(),
        client_id,
        role,
        seat,
        choose_seat,
    })
    .unwrap())
}

fn subscribe(core: &Shared, conn: &mut Conn, tx: &mpsc::UnboundedSender<String>, p: SubscribeParams) -> Value {
    if let Some(h) = conn.subscription.take() {
        h.abort();
    }
    let (rx, seq) = core.lock().unwrap().subscribe();
    conn.subscription = Some(forward_events(rx, p.types, tx));
    serde_json::to_value(SubscribeResult { seq }).unwrap()
}

/// `replica.follow`: catch a bridge up and send it the jam's events from
/// then on, both under the core lock so none fall between.
fn follow(
    core: &Shared,
    daemon: &Daemon,
    conn: &mut Conn,
    tx: &mpsc::UnboundedSender<String>,
    p: ReplicaFollowParams,
) -> Result<Value, RpcError> {
    if let Some(h) = conn.subscription.take() {
        h.abort();
    }
    let mut c = core.lock().unwrap();
    daemon.jam.peer_followed(conn.id, &conn.name, conn.user.clone());
    let peers = daemon.jam.peers(&c);
    let r = c.replica_follow(&p, peers, conn.id);
    if r.is_err() && daemon.jam.peer_gone(conn.id) {
        c.perf_peer_gone(conn.id);
    }
    let r = r?;
    let (rx, _) = c.subscribe();
    drop(c);
    let types = vec!["replica_op".to_string(), "replica_hash".to_string(), "perf_event".to_string(), "clock_shift".to_string()];
    // Not its own performance back.
    conn.subscription = Some(forward_events_but(rx, Some(types), tx, Some(format!("bridge:{}", conn.id))));
    if r.snapshot.is_some() {
        tracing::info!("bridge {} follows from a snapshot at {}", conn.name, r.seq);
    }
    Ok(serde_json::to_value(r).unwrap())
}

/// Send a connection the events it subscribed to.
fn forward_events(
    rx: broadcast::Receiver<Arc<EventEnvelope>>,
    types: Option<Vec<String>>,
    tx: &mpsc::UnboundedSender<String>,
) -> JoinHandle<()> {
    forward_events_but(rx, types, tx, None)
}

/// The same, leaving out performance events from `skip` (a bridge's own,
/// relayed to the others).
fn forward_events_but(
    mut rx: broadcast::Receiver<Arc<EventEnvelope>>,
    types: Option<Vec<String>>,
    tx: &mpsc::UnboundedSender<String>,
    skip: Option<String>,
) -> JoinHandle<()> {
    let tx = tx.clone();
    tokio::spawn(async move {
        loop {
            let env = match rx.recv().await {
                Ok(env) => env,
                Err(broadcast::error::RecvError::Lagged(n)) => Arc::new(EventEnvelope {
                    seq: 0,
                    origin: "engine".into(),
                    event: Event::Lagged { missed: n as u32 },
                }),
                Err(broadcast::error::RecvError::Closed) => break,
            };
            if let Some(types) = &types
                && !matches!(env.event, Event::Lagged { .. })
                && !types.iter().any(|t| t == env.event.type_name())
            {
                continue;
            }
            if matches!(env.event, Event::PerfEvent { .. }) && skip.as_deref() == Some(env.origin.as_str()) {
                continue;
            }
            let msg = json!({ "jsonrpc": "2.0", "method": EVENT_NOTIFICATION, "params": &*env });
            if tx.send(msg.to_string()).is_err() {
                break;
            }
        }
    })
}

/// `sample.analyze`: the file is decoded (or found in the cache) under
/// the lock; the analysis runs off it.
async fn analyze(core: &Shared, p: SampleAnalyzeParams) -> Result<Value, RpcError> {
    // One analysis at a time, its decode included: a 20-minute song takes
    // a few hundred MB while it runs. The permit goes with the work, so a
    // dropped request does not free it while the analysis still runs.
    static RUNNING: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    let running = RUNNING.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(1))).clone();
    let one = running.acquire_owned().await.map_err(|e| RpcError::failed(format!("analysis: {e}")))?;
    let (path, data, rate) = core.lock().unwrap().analysis_source(&p.path)?;
    let seconds = data.len() as f64 / 2.0 / rate.max(1) as f64;
    let start = p.start.unwrap_or(0.0);
    let end = p.end.unwrap_or(seconds).min(seconds);
    if !(start.is_finite() && end.is_finite()) || start < 0.0 || end <= start {
        return Err(RpcError::invalid(format!("the span runs from a start to a later end, in seconds (the file is {seconds:.3} s)")));
    }
    if let Some(b) = p.beats_per_bar
        && !(1..=16).contains(&b)
    {
        return Err(RpcError::invalid("beats_per_bar must be 1..16"));
    }
    tokio::task::spawn_blocking(move || {
        let _one = one;
        let a = crate::analysis::analyze(&crate::analysis::Request {
            path: path.to_string_lossy().into_owned(),
            data: &data,
            rate,
            start,
            end,
            beats_per_bar: p.beats_per_bar.unwrap_or(4),
            list_onsets: p.onsets,
            list_beats: p.beats,
        });
        serde_json::to_value(a).unwrap()
    })
    .await
    .map_err(|e| RpcError::failed(format!("analysis failed: {e}")))
}

async fn render(core: &Shared, p: RenderParams, client: &str) -> Result<Value, RpcError> {
    let (mut spec, path, input) = {
        let c = core.lock().unwrap();
        let path = match &p.path {
            Some(path) => c.resolve_data_path(path),
            None => {
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                c.data_dir().join("renders").join(format!("render-{ts}.wav"))
            }
        };
        (c.render_spec(), path, c.render_input(&p, client)?)
    };
    // The click is heard only when asked for, whatever `metronome.on` is.
    spec.globals[params::METRONOME] = if p.metronome == Some(true) { 1.0 } else { 0.0 };
    if let Some(from) = p.from {
        if from >= MAX_SONG_TICKS {
            return Err(RpcError::invalid(format!("from must be under tick {MAX_SONG_TICKS}")));
        }
        spec.start = from;
    }
    let bars = p.bars.unwrap_or(1.0);
    if !(0.0..=64.0).contains(&bars) {
        return Err(RpcError::invalid("bars must be 0..64"));
    }
    let tail = p.tail.unwrap_or(0.0).clamp(0.0, 30.0);
    let sr = p.sample_rate.unwrap_or(48000).clamp(8000, 192000);
    let size = p.block_size.unwrap_or(1024);
    let first = p.block_offset.unwrap_or(0);
    if !(1..=8192).contains(&size) || first > 8192 {
        return Err(RpcError::invalid("block_size must be 1..8192 and block_offset 0..8192"));
    }
    let blocks = offline::Blocks { size: size as usize, first: first as usize };
    tokio::task::spawn_blocking(move || {
        let r = offline::render_graph(&spec, sr, bars, tail, &input.notes, blocks);
        let recorded = input.record.map(|rec| rec.clips(&r.feedback)).unwrap_or_default();
        let a = offline::analyze(&r.samples, sr);
        let (lp, lr) = offline::lane_level(&r.samples, 0);
        let (rp, rr) = offline::lane_level(&r.samples, 1);
        offline::write_wav(&path, &r.samples, sr).map_err(|e| RpcError::failed(format!("write wav: {e}")))?;
        let result = RenderResult {
            path: path.to_string_lossy().into_owned(),
            sample_rate: sr,
            duration: r.samples.len() as f64 / 2.0 / sr as f64,
            peak: a.peak,
            rms: a.rms,
            left: Level { peak: lp, rms: lr },
            right: Level { peak: rp, rms: rr },
            onsets: a.onsets,
            triggers: r.triggers,
            recorded,
        };
        Ok(serde_json::to_value(result).unwrap())
    })
    .await
    .map_err(|e| RpcError::failed(format!("render task failed: {e}")))?
}
