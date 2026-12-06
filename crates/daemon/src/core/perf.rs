//! Jamming, phase 3 (RFC 0014): performance events.
//!
//! A note played on one replica (its source) plays there at once, as any
//! note does, and travels as a `perf.event` stamped with when it was
//! played on the authority's clock: from a bridge up its link, from the
//! authority (and on, from a bridge's, to the others) as `perf_event`
//! events to the bridges following it. Every other replica plays it at
//! `t + D` (`jam.delay`) with a timed engine command, or at once if it
//! arrives later than that, counting it late. Each replica holds it for
//! the player: `perf:<user>/<device>`, so that player's note-off releases
//! it; when the authority loses a bridge, it releases that bridge's
//! players' notes everywhere, stamped when it noticed.
//!
//! A knob a player moves (a CC or a controller's knob, a `param` event) is
//! performance too (a `param.set` stays an edit: confirmed by the
//! authority, one op each): the replica where it moves sets it at once and sends a
//! `param` event; every other replica's engine takes the value at `t + D`
//! and shows it then. The authority holds back the ops of a moving knob
//! (a "gesture") and sends its final value as one op once it has been
//! still for `D` + 0.25 s, so the journal on the bridges has one entry per
//! gesture and nothing jumps ahead of the delayed values; until then a
//! replica keeps a knob it has values due for, or that its own player is
//! turning, out of the ops it applies.
//!
//! Recording places a note at its stamp, not where it plays: the engine
//! is told when each note was played (`Command::NoteFrom`), a key's driver
//! timestamp included, so a take lands where the keys were hit, on the
//! authority as on a solo daemon.

use super::*;
use fours_engine::Command;
use std::collections::{BTreeSet, VecDeque};

/// Notes are due at the engine at least this far ahead to play on time.
const MARGIN: f64 = 0.002;
/// How far from now a client's stamp may be, in seconds.
const STAMP_RANGE: f64 = 10.0;
/// Played events kept waiting for their feedback (for `last_perf`).
const WAITING: usize = 64;
/// A knob still for `D` plus this long has ended its gesture.
const STILL: f64 = 0.25;
/// A bridge's own player's knob: others' values for it, and ops' (which
/// may be older), are not applied for `2 D` plus this long after a move.
const OWN_HOLD: f64 = 0.75;

/// A bridge's player's event on its way up the link, and whether it is
/// stamped on this daemon's clock (played before the first clock
/// estimate: the link puts it on the authority's when it sends it).
pub type Up = (PerfEvent, bool);

#[derive(Default)]
pub(crate) struct Perf {
    /// A bridge: its link, which sends its players' events up.
    up: Option<tokio::sync::mpsc::UnboundedSender<Up>>,
    /// A bridge: its link is connected (events sent while it is down are
    /// lost: its players' moves are then edits, sent when it is back).
    link_up: bool,
    /// The input being handled: who played it, where, and when.
    src: Option<Source>,
    /// Other players' events played here, and the late ones.
    events: u64,
    late: u64,
    last: Option<PerfPlayed>,
    /// Others' notes scheduled, by the session sample they were played at,
    /// until the engine reports playing them.
    waiting: VecDeque<(u64, PerfPlayed)>,
    /// An authority: the holders each bridge's players play under.
    peers: HashMap<u64, BTreeSet<String>>,
    /// An authority: the knobs a hand moved lately (local session time of
    /// the last move, by whom); their ops wait for the gesture's end.
    gestures: HashMap<String, (f64, String)>,
    /// Others' knob moves not yet shown (their engine commands are queued).
    due: VecDeque<DueParam>,
    /// A bridge: the knobs its own players are turning, until when.
    own: HashMap<String, f64>,
    /// Applying a due value: its engine command is queued already, and it
    /// is not sent on as a player's.
    applying: bool,
    last_param: Option<PerfPlayed>,
}

struct DueParam {
    /// Local session time.
    at: f64,
    path: String,
    value: f64,
    played: PerfPlayed,
    /// On the authority: the bridge, user and seat it came from (it is
    /// applied as their `param.set`).
    by: Option<(u64, String, Option<String>)>,
    /// Its bridge has gone: applied as `jam`'s, in the player's name.
    orphan: bool,
}

#[derive(Clone)]
struct Source {
    /// On the authority's clock.
    t: f64,
    user: String,
    seat: String,
    device: String,
}

/// Who holds another player's notes on a replica.
fn holder(user: &str, device: &str) -> String {
    format!("perf:{user}/{device}")
}

impl Core {
    /// A bridge's link to send its players' events up (none: not a bridge).
    pub fn set_perf_up(&mut self, up: Option<tokio::sync::mpsc::UnboundedSender<Up>>) {
        self.perf.up = up;
    }

    /// A bridge's link connected (`true`) or went down.
    pub fn set_link_up(&mut self, up: bool) {
        self.perf.link_up = up;
    }

    /// A bridge's player's event, to send up now: on the authority's clock
    /// (none if there is no estimate to put it there yet).
    pub fn perf_stamped(&self, (mut event, local): Up) -> Option<PerfEvent> {
        if local {
            let offset = self.clock_offset()?;
            event.t = event.t.map(|t| t + offset);
        }
        Some(event)
    }

    /// Others' events played here, and how many were late.
    pub fn perf_counts(&self) -> (u64, u64) {
        (self.perf.events, self.perf.late)
    }

    pub(super) fn perf_last(&self) -> Option<PerfPlayed> {
        self.perf.last
    }

    pub(super) fn perf_last_param(&self) -> Option<PerfPlayed> {
        self.perf.last_param
    }

    /// Applying a due value (`set_param` leaves the engine alone).
    pub(super) fn perf_applying(&self) -> bool {
        self.perf.applying
    }

    /// A player here moves a knob and the jam takes it as performance.
    pub(super) fn perf_player_shared(&self) -> bool {
        self.perf.src.is_some() && !self.perf.applying && self.perf_moves_shared()
    }

    /// Performance travels: a bridge's link is up, or bridges follow.
    fn perf_shared(&self) -> bool {
        match self.replica.role {
            Role::Bridge => self.perf.up.is_some(),
            Role::Authority => self.replica.replicating,
        }
    }

    /// Knob moves travel: as `perf_shared`, and on a bridge only while its
    /// link is connected with a clock estimate (a move is due on the
    /// others at its stamp; one that cannot go now is an edit instead,
    /// sent when the link is back).
    pub(super) fn perf_moves_shared(&self) -> bool {
        match self.replica.role {
            Role::Bridge => self.perf.up.is_some() && self.perf.link_up && self.clock_offset().is_some(),
            Role::Authority => self.replica.replicating,
        }
    }

    /// Now, on the authority's clock (this daemon's, before an estimate).
    fn authority_now(&self) -> f64 {
        let now = self.timing.clock.now();
        now + self.clock_offset().unwrap_or(0.0)
    }

    /// A session sample of this daemon's for the authority's time `t`.
    fn sample_of(&self, t: f64) -> u64 {
        self.timing
            .clock
            .sample(t - self.clock_offset().unwrap_or(0.0))
    }

    /// Input from a player here is handled between `perf_begin` and
    /// `perf_end`: the notes it starts and ends are stamped `at` (local
    /// session time: a key's driver timestamp, or now) and, in a jam, sent
    /// to the others.
    pub(super) fn perf_begin(&mut self, at: f64, user: &str, seat: &str, device: &str) {
        let t = at + self.clock_offset().unwrap_or(0.0);
        self.perf.src = Some(Source {
            t,
            user: user.into(),
            seat: seat.into(),
            device: device.into(),
        });
    }

    /// The stamp exactly as the source gave it (not through local time).
    fn perf_stamp(&mut self, t: f64) {
        if let Some(src) = &mut self.perf.src {
            src.t = t;
        }
    }

    pub(super) fn perf_end(&mut self) {
        self.perf.src = None;
    }

    /// Before a note a player here starts or ends: when it was played.
    pub(super) fn perf_note_from(&mut self) {
        if let Some(t) = self.perf.src.as_ref().map(|s| s.t) {
            let at = self.sample_of(t);
            self.send(Command::NoteFrom { at });
        }
    }

    /// Who plays through `holder` here: (user, seat, device). A device
    /// or client here plays as its user (the host user for a device here);
    /// another replica's player is named in its holder (no seat).
    fn player_name(&self, holder: &str) -> Option<(String, String, String)> {
        let client_user = |c: &str| {
            self.clients
                .get(c)
                .and_then(|c| c.user.clone())
                .unwrap_or_else(|| self.host_user.clone())
        };
        let client_seat = |c: &str| {
            self.client_seat(c)
                .unwrap_or_else(|| self.host_seat.clone())
        };
        if let Some((user, device)) = holder.strip_prefix("perf:").and_then(|x| x.split_once('/')) {
            Some((user.to_string(), String::new(), device.to_string()))
        } else if let Some(d) = holder.strip_prefix("midi:") {
            Some((
                self.host_user.clone(),
                self.host_seat.clone(),
                d.to_string(),
            ))
        } else if let Some((c, d)) = holder
            .strip_prefix("input:")
            .and_then(|x| x.rsplit_once(':'))
        {
            Some((client_user(c), client_seat(c), d.to_string()))
        } else if holder.starts_with("conn:") {
            Some((client_user(holder), client_seat(holder), "app".to_string()))
        } else {
            None
        }
    }

    /// Who plays through `holder` here, now: a device's or a client's
    /// player (none for another replica's player, whose own replica tells
    /// the others).
    fn player_of(&self, holder: &str) -> Option<Source> {
        if holder.starts_with("perf:") {
            return None;
        }
        let (user, seat, device) = self.player_name(holder)?;
        Some(Source {
            t: self.authority_now(),
            user,
            seat,
            device,
        })
    }

    /// A note a player here started or ended (through `holder`): to the
    /// others.
    pub(super) fn perf_share(
        &mut self,
        kind: PerfKind,
        slot: u8,
        note: u8,
        velocity: f32,
        holder: &str,
    ) {
        if !self.perf_shared() {
            return;
        }
        let Some(src) = self.perf.src.clone().or_else(|| self.player_of(holder)) else {
            return;
        };
        let Some(instrument) = self
            .instruments
            .iter()
            .find(|i| i.slot == slot)
            .map(|i| i.id.clone())
        else {
            return;
        };
        let event = PerfEvent {
            t: Some(src.t),
            user: Some(src.user),
            seat: Some(src.seat),
            device: Some(src.device),
            kind,
            data: PerfData {
                instrument: Some(instrument),
                note: Some(note),
                velocity: (kind == PerfKind::NoteOn).then_some(velocity),
                ..Default::default()
            },
        };
        self.perf_send(event, "perf");
    }

    fn perf_send(&mut self, event: PerfEvent, origin: &str) {
        match self.replica.role {
            Role::Bridge => {
                let local = self.clock_offset().is_none();
                if let Some(up) = &self.perf.up {
                    let _ = up.send((event, local));
                }
            }
            Role::Authority => self.emit(origin, Event::PerfEvent { event }),
        }
    }

    /// `perf.event` from a client here: this is its source. It plays at
    /// once (stamped `t`, for recording) and goes to the jam.
    pub(super) fn perf_event(
        &mut self,
        p: PerfEvent,
        origin: &str,
        client: &str,
        user: Option<&str>,
    ) -> Result<PerfEventResult, RpcError> {
        if let Some(t) = p.t {
            // Within a few seconds of now: a stamp far off would hold the
            // note everywhere and play it elsewhere much later.
            if !t.is_finite() || (t - self.authority_now()).abs() > STAMP_RANGE {
                return Err(RpcError::invalid(format!(
                    "t is when it was played, on the authority's clock, within {STAMP_RANGE} s of now (`4s clock`)"
                )));
            }
        }
        // A client plays as its own user (a bridge's players reach the
        // authority through `perf_remote`).
        let user = user
            .map(str::to_string)
            .unwrap_or_else(|| self.host_user.clone());
        let device = p.device.unwrap_or_else(|| "cli".into());
        let seat = match p.seat {
            Some(s) => s,
            None => self
                .client_seat(client)
                .unwrap_or_else(|| self.host_seat.clone()),
        };
        let t = p.t.unwrap_or_else(|| self.authority_now());
        let local = t - self.clock_offset().unwrap_or(0.0);
        if p.kind == PerfKind::Param {
            let path = p
                .data
                .path
                .ok_or_else(|| RpcError::invalid("a param event names its path"))?;
            let value = p
                .data
                .value
                .ok_or_else(|| RpcError::invalid("a param event has a value"))?;
            // The tempo moves the jam's beat grid: an edit, timed by the
            // authority (others drop it in `perf_remote_param` too).
            if path == "transport.tempo" {
                return Err(RpcError::invalid("the tempo is an edit, not a knob move: `4s set transport.tempo`"));
            }
            self.perf_begin(local, &user, &seat, &device);
            self.perf_stamp(t);
            let r = self.set_param_by_hand(&path, value, origin);
            self.perf_end();
            return r.map(|_| PerfEventResult { t });
        }
        let note = p
            .data
            .note
            .ok_or_else(|| RpcError::invalid("a note event names its note"))?;
        if note > 127 {
            return Err(RpcError::invalid("note must be 0..127"));
        }
        let id = match &p.data.instrument {
            Some(id) => self.find_instrument(id)?.id.clone(),
            None => self.default_instrument(client)?,
        };
        let slot = self.slot(&id)?;
        let holder = holder(&user, &device);
        self.perf_begin(local, &user, &seat, &device);
        self.perf_stamp(t);
        let r = match p.kind {
            PerfKind::NoteOn => self.hold_note(
                &holder,
                seats::input_key(0, note),
                slot,
                note,
                p.data.velocity.unwrap_or(1.0),
            ),
            PerfKind::NoteOff => {
                self.release_note(&holder, seats::input_key(0, note), Some(slot));
                Ok(())
            }
            // (Handled above.)
            PerfKind::Param => Ok(()),
        };
        self.perf_end();
        r.map(|_| PerfEventResult { t })
    }

    /// Another player's event: from a bridge (`peer`, on the authority,
    /// which passes it on to the other bridges) or from the authority (on
    /// a bridge). Plays at `t + D`; whether it arrived too late for that
    /// (none: dropped, it plays nowhere).
    pub fn perf_remote(&mut self, ev: PerfEvent, peer: Option<u64>) -> Option<bool> {
        // A bridge without a clock estimate yet cannot place it.
        self.clock_offset()?;
        if ev.kind == PerfKind::Param {
            return self.perf_remote_param(ev, peer);
        }
        let (Some(t), Some(note)) = (ev.t, ev.data.note) else {
            return None;
        };
        let user = ev.user.clone().unwrap_or_default();
        let device = ev.device.clone().unwrap_or_default();
        let holder = holder(&user, &device);
        let slot = ev.data.instrument.as_deref().and_then(|i| self.slot_of(i))?;
        if note > 127 || !t.is_finite() || (t - self.authority_now()).abs() > STAMP_RANGE {
            return None;
        }
        let offset = self.clock_offset().unwrap_or(0.0);
        let now = self.timing.clock.now();
        let due = t + self.timing.delay - offset;
        let late = due < now + MARGIN;
        let from = self.timing.clock.sample(t - offset);
        // A late one goes on the timed queue too (due now), behind any
        // earlier event still waiting there.
        let at = if late { now } else { due };
        let send = |c: &mut Core, cmd: Command| {
            c.send_at(at, cmd);
        };
        let mut again = false;
        match ev.kind {
            PerfKind::NoteOn => {
                let velocity = ev.data.velocity.unwrap_or(1.0).clamp(0.0, 1.0);
                let key = seats::input_key(0, note);
                // Already held for them (from a catch-up): not again.
                again = self.held.iter().any(|h| {
                    h.remote && h.holder == holder && h.key == key && h.slot == slot
                });
                self.held.retain(|h| {
                    !(h.remote && h.holder == holder && h.key == key && h.slot == slot)
                });
                self.held.push(seats::Held {
                    holder: holder.clone(),
                    key,
                    slot,
                    note,
                    velocity,
                    remote: true,
                });
                if !again {
                    send(self, Command::NoteFrom { at: from });
                    send(
                        self,
                        Command::NoteOn {
                            slot,
                            note,
                            velocity,
                            gate: false,
                        },
                    );
                }
            }
            PerfKind::NoteOff => {
                let key = seats::input_key(0, note);
                let before = self.held.len();
                // Only another replica's player's (a player here by that
                // name, after a bridge came back, is not ended by it).
                self.held.retain(|h| {
                    !(h.remote && h.holder == holder && h.key == key && h.slot == slot)
                });
                let released = self.held.len() < before;
                if released && !self.held.iter().any(|h| h.slot == slot && h.note == note) {
                    send(self, Command::NoteFrom { at: from });
                    send(self, Command::NoteOff { slot, note });
                }
            }
            PerfKind::Param => {}
        }
        self.perf.events += 1;
        self.perf.late += late as u64;
        // `last_perf` is the last note started.
        if ev.kind == PerfKind::NoteOn && !again {
            let played = PerfPlayed {
                t,
                due,
                at: if late { now } else { due },
                late,
            };
            if self.perf.waiting.len() == WAITING {
                self.perf.waiting.pop_front();
            }
            self.perf.waiting.push_back((from, played));
        }
        if let Some(conn) = peer {
            self.perf.peers.entry(conn).or_default().insert(holder);
            self.perf_send(ev, &format!("bridge:{conn}"));
        }
        Some(late)
    }

    /// The engine played a note stamped `from` at session time `time`.
    pub(super) fn perf_played(&mut self, from: u64, time: f64) {
        if let Some(i) = self.perf.waiting.iter().position(|(f, _)| *f == from) {
            let (_, mut p) = self.perf.waiting.remove(i).unwrap();
            self.perf.waiting.drain(..i);
            p.at = time;
            self.perf.last = Some(p);
        }
    }

    /// A connection that went (whether or not it was a peer yet): knob
    /// moves from it still waiting are applied when due all the same (the
    /// engine here has them queued, and the other bridges were sent them),
    /// but no longer as its player's client, which would seat that player
    /// again after its clients were cleaned up.
    pub fn perf_conn_gone(&mut self, conn: u64) {
        for d in self.perf.due.iter_mut() {
            if matches!(d.by, Some((c, ..)) if c == conn) {
                d.orphan = true;
            }
        }
    }

    /// The authority lost bridge `conn`: the notes its players hold end,
    /// here and on every other bridge, stamped now.
    pub fn perf_peer_gone(&mut self, conn: u64) {
        let Some(holders) = self.perf.peers.remove(&conn) else {
            return;
        };
        let t = self.authority_now();
        let gone: Vec<seats::Held> = self
            .held
            .iter()
            .filter(|h| holders.contains(&h.holder))
            .cloned()
            .collect();
        self.held.retain(|h| !holders.contains(&h.holder));
        for h in &gone {
            if !self
                .held
                .iter()
                .any(|x| x.slot == h.slot && x.note == h.note)
            {
                self.release_after_queued(h.slot, h.note);
            }
        }
        for h in gone {
            let Some((user, device)) = h
                .holder
                .strip_prefix("perf:")
                .and_then(|x| x.split_once('/'))
            else {
                continue;
            };
            let Some(instrument) = self
                .instruments
                .iter()
                .find(|i| i.slot == h.slot)
                .map(|i| i.id.clone())
            else {
                continue;
            };
            let event = PerfEvent {
                t: Some(t),
                user: Some(user.into()),
                seat: None,
                device: Some(device.into()),
                kind: PerfKind::NoteOff,
                data: PerfData {
                    instrument: Some(instrument),
                    note: Some(h.note),
                    velocity: None,
                    ..Default::default()
                },
            };
            self.perf_send(event, "jam");
        }
    }

    /// End a note another player held, after anything still queued for it
    /// (its note-on may be waiting on the timed queue for up to `D`).
    fn release_after_queued(&mut self, slot: u8, note: u8) {
        let at = self.timing.clock.now() + self.timing.delay + MARGIN;
        self.send_at(at, Command::NoteOff { slot, note });
    }

    /// The notes held here for players, by (user, device), as
    /// `player_name` names them. On the authority, for bridge `follower`:
    /// all but its own players' (it holds those itself).
    pub(super) fn held_notes(&self, follower: Option<u64>) -> Vec<HeldNote> {
        let own = follower.and_then(|c| self.perf.peers.get(&c));
        self.held
            .iter()
            .filter(|h| !own.is_some_and(|o| o.contains(&h.holder)))
            .filter_map(|h| {
                let (user, _, device) = self.player_name(&h.holder)?;
                let instrument = self
                    .instruments
                    .iter()
                    .find(|i| i.slot == h.slot)?
                    .id
                    .clone();
                Some(HeldNote {
                    user,
                    device,
                    instrument,
                    note: h.note,
                    velocity: h.velocity,
                })
            })
            .collect()
    }

    /// A bridge caught up (a snapshot, or ops after its link was down):
    /// hold exactly the notes the authority holds for other players,
    /// ending any whose note-off it missed. Its own players' stay.
    pub(super) fn perf_hold_exactly(&mut self, held: Vec<HeldNote>) {
        let want: Vec<seats::Held> = held
            .into_iter()
            .filter(|n| n.note <= 127)
            .filter_map(|n| {
                Some(seats::Held {
                    holder: holder(&n.user, &n.device),
                    key: seats::input_key(0, n.note),
                    slot: self.slot_of(&n.instrument)?,
                    note: n.note,
                    velocity: n.velocity.clamp(0.0, 1.0),
                    remote: true,
                })
            })
            .collect();
        let same = |a: &seats::Held, b: &seats::Held| {
            a.holder == b.holder && a.key == b.key && a.slot == b.slot && a.note == b.note
        };
        let stale: Vec<seats::Held> = self
            .held
            .iter()
            .filter(|h| h.remote && !want.iter().any(|w| same(w, h)))
            .cloned()
            .collect();
        self.held
            .retain(|h| !(h.remote && !want.iter().any(|w| same(w, h))));
        for h in stale {
            if !self.held.iter().any(|x| x.slot == h.slot && x.note == h.note) {
                self.release_after_queued(h.slot, h.note);
            }
        }
        for w in want {
            if !self.held.iter().any(|h| same(h, &w)) {
                // (A note already sounding here is not started twice.)
                if self.held.iter().any(|h| h.slot == w.slot && h.note == w.note) {
                    self.held.push(w);
                    continue;
                }
                self.send(Command::NoteOn {
                    slot: w.slot,
                    note: w.note,
                    velocity: w.velocity,
                    gate: false,
                });
                self.held.push(w);
            }
        }
    }

    /// A project load lets go of every note: the ones this replica's own
    /// players hold (keys still down), by instrument, to hold again after.
    pub(super) fn local_held(&self) -> Vec<(seats::Held, String)> {
        self.held
            .iter()
            .filter(|h| !h.remote)
            .filter_map(|h| {
                let id = self.instruments.iter().find(|i| i.slot == h.slot)?.id.clone();
                Some((h.clone(), id))
            })
            .collect()
    }

    pub(super) fn hold_again(&mut self, local: Vec<(seats::Held, String)>) {
        for (mut h, id) in local {
            let Some(slot) = self.slot_of(&id) else {
                continue;
            };
            h.slot = slot;
            self.send(Command::NoteOn {
                slot,
                note: h.note,
                velocity: h.velocity,
                gate: false,
            });
            self.held.push(h);
        }
    }

    /// Leaving a jam (or another authority): forget its players.
    pub(super) fn perf_reset(&mut self) {
        self.perf.gestures.clear();
        self.perf.due.clear();
        self.perf.own.clear();
        self.perf.peers.clear();
        self.perf.waiting.clear();
        // Other replicas' players' notes (a player here keeps theirs).
        let gone: Vec<seats::Held> = self.held.iter().filter(|h| h.remote).cloned().collect();
        self.held.retain(|h| !h.remote);
        for h in gone {
            if !self.held.iter().any(|x| x.slot == h.slot && x.note == h.note) {
                self.release_after_queued(h.slot, h.note);
            }
        }
    }

    // ---- knob gestures -----------------------------------------------------

    /// A player here moved `path` to `value` (input between `perf_begin`
    /// and `perf_end`), or another's move is applied: in a jam, a gesture
    /// (its ops wait on the authority; a bridge keeps others' values for it
    /// out) and, for a player here, a `param` event to the others.
    pub(super) fn perf_param(&mut self, path: &str, value: f64) {
        // A held edit in preview (RFC 0015) is not played to the others.
        if self.preview_editing() {
            return;
        }
        let player = self.perf.src.is_some() && !self.perf.applying;
        if path == "transport.tempo" || !self.perf_moves_shared() || !(player || self.perf.applying) {
            return;
        }
        let now = self.timing.clock.now();
        let user = self.acting.clone().unwrap_or_else(|| self.host_user.clone());
        match self.replica.role {
            Role::Authority => {
                self.perf.gestures.insert(path.to_string(), (now, user.clone()));
            }
            Role::Bridge => {
                let until = now + 2.0 * self.timing.delay + OWN_HOLD;
                self.perf.own.insert(path.to_string(), until);
            }
        }
        let Some(src) = self.perf.src.clone().filter(|_| player) else {
            return;
        };
        let (t, user, seat, device) = (src.t, src.user, Some(src.seat), src.device);
        let event = PerfEvent {
            t: Some(t),
            user: Some(user),
            seat,
            device: Some(device),
            kind: PerfKind::Param,
            data: PerfData {
                path: Some(path.to_string()),
                value: Some(value),
                ..Default::default()
            },
        };
        self.perf_send(event, "perf");
    }

    /// Another player's knob move: its engine takes the value at `t + D`
    /// and it is shown then (`perf_tick`); on the authority, applied then
    /// as that player's `param.set`. True if it arrived late.
    fn perf_remote_param(&mut self, ev: PerfEvent, peer: Option<u64>) -> Option<bool> {
        let (Some(t), Some(path), Some(value)) = (ev.t, ev.data.path.clone(), ev.data.value) else {
            return None;
        };
        if !t.is_finite()
            || !value.is_finite()
            || path == "transport.tempo"
            || (t - self.authority_now()).abs() > STAMP_RANGE
        {
            return None;
        }
        let id = self.param_id(&path).ok()?;
        let offset = self.clock_offset().unwrap_or(0.0);
        let now = self.timing.clock.now();
        let due = t + self.timing.delay - offset;
        let late = due < now + MARGIN;
        let at = if late { now } else { due };
        self.perf.events += 1;
        self.perf.late += late as u64;
        if let Some(conn) = peer {
            self.perf_send(ev.clone(), &format!("bridge:{conn}"));
        }
        // A knob this replica's own player is turning: theirs, here, until
        // the gesture's op settles it.
        if self.perf.own.get(&path).is_some_and(|until| *until > now) {
            return Some(late);
        }
        let value = self.params[id].info.clamp(value);
        let target = self.params[id].target;
        self.send_at(at, Command::SetParam { target, value: value as f32 });
        let by = peer.map(|conn| (conn, ev.user.clone().unwrap_or_default(), ev.seat.clone()));
        self.perf.due.push_back(DueParam {
            at,
            path,
            value,
            played: PerfPlayed { t, due, at, late },
            by,
            orphan: false,
        });
        if late {
            self.perf_tick();
        }
        Some(late)
    }

    /// Often (every 10 ms): show the knob moves now due, and on the
    /// authority send the final values of gestures that ended.
    pub fn perf_tick(&mut self) {
        if self.perf.due.is_empty() && self.perf.gestures.is_empty() && self.perf.own.is_empty() {
            return;
        }
        let now = self.timing.clock.now();
        while let Some(i) = self.perf.due.iter().position(|d| d.at <= now) {
            let d = self.perf.due.remove(i).unwrap();
            self.perf_show(d, now);
        }
        self.perf.own.retain(|_, until| *until > now);
        if self.replica.role == Role::Authority && !self.perf.gestures.is_empty() {
            let still = self.timing.delay + STILL;
            let due = &self.perf.due;
            let mut ended = None;
            self.perf.gestures.retain(|path, (last, user)| {
                let moving = now - *last < still || due.iter().any(|d| &d.path == path);
                if !moving {
                    ended = Some(user.clone());
                }
                moving
            });
            if let Some(user) = ended {
                self.replica_flush(user);
            }
        }
    }

    fn perf_show(&mut self, d: DueParam, now: f64) {
        self.perf.applying = true;
        match d.by {
            Some((conn, user, seat)) if self.replica.role == Role::Authority => {
                // One client per player (seated, checked, and grouped as them);
                // it goes with the bridge's (`bridged_clients`).
                let (client, origin) = if d.orphan {
                    ("jam".to_string(), "jam".to_string())
                } else {
                    let client = format!("bridge:{conn}/perf:{user}");
                    let origin = format!("bridge:{conn}");
                    self.bridged_hello(&client, &origin, &user, seat);
                    (client, origin)
                };
                let req = Request::ParamSet(ParamSetParams { path: d.path.clone(), value: d.value, gesture: None });
                if let Err(e) = self.handle(req, &origin, &client, Some(&user)) {
                    tracing::warn!("jam: {user}'s move of {}: {}", d.path, e.message);
                }
            }
            // A key held in preview keeps the player's value (the op at the
            // gesture's end flags it).
            _ if self.preview_holds(&format!("param:{}", d.path)) => {}
            _ => {
                if let Err(e) = self.set_param(&d.path, d.value, "jam") {
                    tracing::warn!("jam: a move of {}: {}", d.path, e.message);
                }
            }
        }
        self.perf.applying = false;
        self.perf.last_param = Some(PerfPlayed { at: now, ..d.played });
    }

    /// An authority: `param:<path>` is a knob in a gesture (its ops wait).
    pub(super) fn perf_gesture_key(&self, key: &str) -> bool {
        key.strip_prefix("param:").is_some_and(|p| self.perf.gestures.contains_key(p))
    }

    /// A bridge: an op's `param:<path>` is left for the moves (values are
    /// due for it, or its own player is turning it).
    pub(super) fn perf_keeps_key(&self, key: &str) -> bool {
        let Some(path) = key.strip_prefix("param:") else {
            return false;
        };
        let now = self.timing.clock.now();
        self.perf.due.iter().any(|d| d.path == path) || self.perf.own.get(path).is_some_and(|until| *until > now)
    }
}
