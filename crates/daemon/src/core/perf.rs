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

/// A bridge's player's event on its way up the link, and whether it is
/// stamped on this daemon's clock (played before the first clock
/// estimate: the link puts it on the authority's when it sends it).
pub type Up = (PerfEvent, bool);

#[derive(Default)]
pub(crate) struct Perf {
    /// A bridge: its link, which sends its players' events up.
    up: Option<tokio::sync::mpsc::UnboundedSender<Up>>,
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

    /// Performance travels: a bridge's link is up, or bridges follow.
    fn perf_shared(&self) -> bool {
        match self.replica.role {
            Role::Bridge => self.perf.up.is_some(),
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
        client: &str,
        user: Option<&str>,
    ) -> Result<PerfEventResult, RpcError> {
        let note = p
            .data
            .note
            .ok_or_else(|| RpcError::invalid("a note event names its note"))?;
        if note > 127 {
            return Err(RpcError::invalid("note must be 0..127"));
        }
        if let Some(t) = p.t {
            // Within a few seconds of now: a stamp far off would hold the
            // note everywhere and play it elsewhere much later.
            if !t.is_finite() || (t - self.authority_now()).abs() > STAMP_RANGE {
                return Err(RpcError::invalid(format!(
                    "t is when it was played, on the authority's clock, within {STAMP_RANGE} s of now (`4s clock`)"
                )));
            }
        }
        let id = match &p.data.instrument {
            Some(id) => self.find_instrument(id)?.id.clone(),
            None => self.default_instrument(client)?,
        };
        let slot = self.slot(&id)?;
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
        let holder = holder(&user, &device);
        self.perf_begin(local, &user, &seat, &device);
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
}
