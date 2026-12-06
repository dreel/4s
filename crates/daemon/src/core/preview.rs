//! Preview mode (RFC 0015): this daemon's clients' edits apply here, so
//! they are seen and heard, but are held: not journaled, not sent to the
//! jam, until `preview.commit` sends them all as one `preview.apply`.
//!
//! What is held is kept by state key (the undo doc's): `held` is the value
//! shown here, `base` the shared value under it. Shared changes to a held
//! key (others' edits; on a bridge, ops) go into `base` and flag the key
//! as conflicted; the value shown stays the player's.

use super::*;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct Preview {
    since: f64,
    user: String,
    /// Each held key: the value shown here (`null`: absent).
    held: BTreeMap<String, Value>,
    /// The shared value under each held key.
    base: BTreeMap<String, Value>,
    /// Held keys whose shared value changed since: who changed it.
    conflicts: BTreeMap<String, Option<String>>,
    /// A bridge's send is on its way: no more edits are held until it is
    /// answered (they would be dropped when it ends).
    sending: bool,
}

/// What preview does with a request from one of this daemon's clients.
pub(crate) enum PreviewRoute {
    /// As without preview.
    Pass,
    /// Applied here and held.
    Hold,
    Refuse(String),
}

/// Keys a preview can hold: of things that exist (parameters, clip and
/// pattern contents, automation lanes, a clip's length and name). Not the
/// tempo or the transport (they move the jam's clock), what is launched
/// or selected (performance and navigation), nor anything added or
/// removed.
fn holdable_key(key: &str) -> bool {
    replica::overlaid(key) && ["param:", "event:", "lane:", "clip:"].iter().any(|p| key.starts_with(p))
}

/// A client of the jam's other replicas (a bridge's client, or a move
/// played there): its edits are shared, never held.
fn shared_client(client: &str) -> bool {
    client.starts_with("bridge:") || client == "jam"
}

impl Core {
    pub fn previewing(&self) -> bool {
        self.preview.is_some()
    }

    pub fn preview_info(&self) -> PreviewInfo {
        match &self.preview {
            None => PreviewInfo::default(),
            Some(p) => PreviewInfo {
                active: true,
                since: Some(p.since),
                user: Some(p.user.clone()),
                held: p.held.keys().cloned().collect(),
                conflicts: p
                    .conflicts
                    .iter()
                    .map(|(k, by)| PreviewConflict {
                        key: k.clone(),
                        by: by.clone(),
                        value: p.base.get(k).cloned().unwrap_or(Value::Null),
                    })
                    .collect(),
            },
        }
    }

    pub(super) fn preview_emit(&mut self, origin: &str) {
        let info = self.preview_info();
        self.emit(origin, Event::Preview { info });
    }

    /// Whether a key is held (a bridge leaves it out of what ops set).
    pub(super) fn preview_holds(&self, key: &str) -> bool {
        self.preview.as_ref().is_some_and(|p| p.held.contains_key(key))
    }

    pub(super) fn preview_keys(&self) -> HashSet<String> {
        self.preview.iter().flat_map(|p| p.held.keys().cloned()).collect()
    }

    /// The shared state: held keys show their shared values.
    pub(super) fn preview_mask(&self, d: &mut journal::Doc) {
        if let Some(p) = &self.preview {
            for (k, v) in &p.base {
                if v.is_null() {
                    d.remove(k);
                } else {
                    d.insert(k.clone(), v.clone());
                }
            }
        }
    }

    /// An authority in preview, before another request that may change
    /// state: show the shared values of the held keys, so the request
    /// reads and changes what everyone else sees (a step toggle, a
    /// quantize, a relative knob move), not this player's held values.
    /// Whether it did; then `preview_shared_out` after.
    pub(super) fn preview_shared_in(&mut self) -> bool {
        let Some(base) = self.preview.as_ref().filter(|p| !p.held.is_empty()).map(|p| p.base.clone().into_iter().collect::<Vec<_>>())
        else {
            return false;
        };
        let _ = self.apply_sets(&base, "preview");
        true
    }

    /// The held values to show: all but a clip's length or name whose
    /// clip someone else removed meanwhile (flagged, not made again).
    fn preview_shown(&self) -> Vec<(String, Value)> {
        self.preview.as_ref().map(shown_of).unwrap_or_default()
    }

    /// After `preview_shared_in`: the held values show again.
    pub(super) fn preview_shared_out(&mut self) {
        let held = self.preview_shown();
        if !held.is_empty() {
            let _ = self.apply_sets(&held, "preview");
        }
    }

    /// Run `f` on the shared state (a save, a snapshot for a bridge): the
    /// held keys show their shared values meanwhile.
    pub(super) fn with_shared<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let Some(base) = self.preview.as_ref().filter(|p| !p.held.is_empty()).map(|p| p.base.clone().into_iter().collect::<Vec<_>>())
        else {
            return f(self);
        };
        let held = self.preview_shown();
        let _ = self.apply_sets(&base, "preview");
        let r = f(self);
        let _ = self.apply_sets(&held, "preview");
        r
    }

    pub(super) fn preview_begin(&mut self, user: &str, origin: &str) -> Result<PreviewInfo, RpcError> {
        if self.preview.is_some() {
            return Err(RpcError::failed("already in preview mode (`4s preview send` or `4s preview cancel`)"));
        }
        if self.take.is_some() {
            return Err(RpcError::failed("recording: stop the take before previewing"));
        }
        if self.role() == Role::Bridge && !self.replica_caught_up_once() {
            return Err(RpcError::failed("this bridge has not caught up with its authority yet"));
        }
        self.preview = Some(Preview { since: unix_time(), user: user.to_string(), ..Default::default() });
        self.preview_emit(origin);
        Ok(self.preview_info())
    }

    /// `preview.cancel`: not while a bridge's send is on its way (it may
    /// already be in).
    pub(super) fn preview_cancel(&mut self, origin: &str) -> Result<PreviewInfo, RpcError> {
        if self.preview.as_ref().is_some_and(|p| p.sending) {
            return Err(RpcError::failed("a send of this preview is on its way: it cannot be cancelled now"));
        }
        self.preview_end(origin)
    }

    /// The project was replaced (a new, loaded, or imported project, here
    /// or at the authority): what was held belonged to the old one, so the
    /// preview ends with nothing put back or sent.
    pub(super) fn preview_drop(&mut self, origin: &str) {
        if self.preview.take().is_some() {
            tracing::info!("preview: ended, the project was replaced");
            self.preview_emit(origin);
        }
    }

    /// End preview, showing the shared value of every held key: a cancel,
    /// or a bridge's send once its op is in.
    pub fn preview_end(&mut self, origin: &str) -> Result<PreviewInfo, RpcError> {
        let Some(p) = self.preview.take() else {
            return Err(RpcError::failed("not in preview mode (`4s preview on`)"));
        };
        let base: Vec<(String, Value)> = p.base.into_iter().collect();
        if let Err(e) = self.apply_sets(&base, origin) {
            tracing::warn!("preview: the shared values did not all come back: {}", e.message);
        }
        self.preview_emit(origin);
        Ok(self.preview_info())
    }

    /// A bridge's send: the held values to send (and no more edits held
    /// until it is answered). None held: an empty list.
    pub fn preview_sending(&mut self, on: bool) -> Result<Vec<PreviewSet>, RpcError> {
        let p = self.preview.as_mut().ok_or_else(|| RpcError::failed("not in preview mode (`4s preview on`)"))?;
        if on && p.sending {
            return Err(RpcError::failed("a send of this preview is on its way"));
        }
        p.sending = on;
        Ok(p.held.iter().map(|(k, v)| PreviewSet { key: k.clone(), value: v.clone() }).collect())
    }

    /// An authority's send: the shared values go back silently, and the
    /// held ones go in as one `preview.apply` by the player (journaled,
    /// one undo step, one op). Refused: the preview stays as it was.
    pub(super) fn preview_commit_here(&mut self, origin: &str, client: &str, user: &str) -> Result<PreviewInfo, RpcError> {
        let Some(p) = self.preview.take() else {
            return Err(RpcError::failed("not in preview mode (`4s preview on`)"));
        };
        if p.held.is_empty() {
            self.preview_emit(origin);
            return Ok(self.preview_info());
        }
        let base: Vec<(String, Value)> = p.base.clone().into_iter().collect();
        let held: Vec<(String, Value)> = p.held.clone().into_iter().collect();
        // What shows again if the send is refused (not a removed clip).
        let shown = shown_of(&p);
        let _ = self.apply_sets(&base, origin);
        let sets = held.iter().map(|(k, v)| PreviewSet { key: k.clone(), value: v.clone() }).collect();
        match self.handle_as(Request::PreviewApply(PreviewApplyParams { sets }), origin, client, user.to_string()) {
            Ok(_) => {
                self.preview_emit(origin);
                Ok(self.preview_info())
            }
            Err(e) => {
                let _ = self.apply_sets(&shown, origin);
                self.preview = Some(p);
                self.preview_emit(origin);
                Err(e)
            }
        }
    }

    /// `preview.apply`: set state keys, all or nothing.
    pub(super) fn preview_apply(&mut self, p: PreviewApplyParams, origin: &str) -> Result<PreviewApplyResult, RpcError> {
        if let Some(bad) = p.sets.iter().find(|s| !holdable_key(&s.key)) {
            return Err(RpcError::invalid(format!("'{}' is not a key a preview holds", bad.key)));
        }
        if p.sets.is_empty() {
            return Ok(PreviewApplyResult { changed: 0 });
        }
        let before = self.replica_doc();
        // A clip's length or name for a clip that is gone would make it
        // again: refused like any key whose owner is gone.
        let gone: Vec<&str> = p
            .sets
            .iter()
            .filter(|s| s.key.starts_with("clip:") && !s.value.is_null() && !before.contains_key(&s.key))
            .map(|s| s.key.as_str())
            .collect();
        if !gone.is_empty() {
            let (verb, what) = if gone.len() == 1 { ("applies", "it belongs") } else { ("apply", "they belong") };
            return Err(RpcError::failed(format!(
                "not sent: {} no longer {verb} (what {what} to was removed meanwhile); nothing changed",
                gone.join(", ")
            )));
        }
        let sets: Vec<(String, Value)> = p.sets.into_iter().map(|s| (s.key, s.value)).collect();
        let skipped = self.apply_sets(&sets, origin)?;
        if !skipped.is_empty() {
            // Put back what it did set: a send applies whole or not at all.
            let back: Vec<(String, Value)> = sets
                .iter()
                .filter(|(k, _)| !skipped.contains(k))
                .map(|(k, _)| (k.clone(), before.get(k).cloned().unwrap_or(Value::Null)))
                .collect();
            let _ = self.apply_sets(&back, origin);
            let (verb, what) = if skipped.len() == 1 { ("applies", "it belongs") } else { ("apply", "they belong") };
            return Err(RpcError::failed(format!(
                "not sent: {} no longer {verb} (what {what} to was removed meanwhile); nothing changed",
                skipped.join(", ")
            )));
        }
        let changed = journal::diff(&before, &self.replica_doc()).len() as u32;
        Ok(PreviewApplyResult { changed })
    }

    /// Where a request from `client` goes while previewing.
    pub(crate) fn preview_route(&self, req: &Request, client: &str) -> PreviewRoute {
        let Some(p) = &self.preview else { return PreviewRoute::Pass };
        if shared_client(client) {
            return PreviewRoute::Pass;
        }
        let refuse = |what: &str| {
            PreviewRoute::Refuse(format!(
                "{what} is not held in preview mode: send the preview (`4s preview send`) or cancel it (`4s preview cancel`) first"
            ))
        };
        let route = match req {
            Request::ParamSet(p) if p.path == "transport.tempo" => return PreviewRoute::Pass,
            Request::PerfEvent(e) if e.kind == PerfKind::Param => PreviewRoute::Hold,
            Request::PerfEvent(_) => return PreviewRoute::Pass,
            Request::MidiInput(m) if self.input_learns(m, client) => return refuse("MIDI learn"),
            Request::MidiInput(m) => match self.input_effect(m, client) {
                InputEffect::Edits => PreviewRoute::Hold,
                _ => return PreviewRoute::Pass,
            },
            Request::Batch(b) => {
                let all = b.requests.iter().all(|v| {
                    let method = v.get("method").and_then(Value::as_str).unwrap_or_default();
                    parse_request(method, v.get("params").cloned())
                        .is_ok_and(|r| matches!(self.preview_route_of(r.kind()), Some(true)))
                });
                if all { PreviewRoute::Hold } else { return refuse("a batch with edits a preview does not hold") }
            }
            Request::ReplicaJoin(_) => return refuse("joining a jam"),
            _ => match self.preview_route_of(req.kind()) {
                Some(true) => PreviewRoute::Hold,
                Some(false) => return PreviewRoute::Pass,
                None => return refuse(&format!("'{}'", req.method())),
            },
        };
        if p.sending {
            return PreviewRoute::Refuse("a send of this preview is on its way: edit again once it is in".into());
        }
        route
    }

    /// Some(true): held; Some(false): passes (reads, performance, the
    /// transport, the jam's own); None: refused.
    fn preview_route_of(&self, m: Method) -> Option<bool> {
        use Method::*;
        match m {
            ParamSet | PatternSet | PatternSetStep | PatternToggleStep | PatternClear | PatternSetNote | PatternSetNotes
            | StepSet | ClipSet | ClipAdd | ClipRemove | ClipUpdate | ClipLength | ClipClear | ClipQuantize | ClipRename
            | ClipLaneSet | ClipLaneRemove | ControllerPress | ControllerKnob => Some(true),
            HistoryUndo | HistoryRedo | ReplicaJoin => None,
            m if m.read_only() => Some(false),
            VoiceTrigger | VoiceNoteOn | VoiceNoteOff | PerfEvent | ClipLaunch | SongBack | ClipSelect | TransportPlay | TransportStop
            | TransportLocate | SeatFocus | SeatPage | SeatClaim | SeatLeave | MidiConnect | MidiDisconnect | MidiRename
            | MidiSetSeat | ControllerSetMode | ProjectSave | HistoryGroupBegin | HistoryGroupEnd | JamDelay => Some(false),
            _ => None,
        }
    }

    /// Run an edit here and hold what it changed. Launches and tempo moves
    /// it makes (a Block press, a mapped CC) are not held: they are put
    /// back and run as without preview.
    pub(super) fn preview_edit(&mut self, req: Request, origin: &str, client: &str, user: &str) -> RpcResult {
        let req = match req {
            // A knob drag is held like any edit: not sent as performance.
            Request::ParamSet(p) => Request::ParamSet(ParamSetParams { gesture: None, ..p }),
            Request::PerfEvent(e) if e.kind == PerfKind::Param => {
                let (Some(path), Some(value)) = (e.data.path, e.data.value) else {
                    return Err(RpcError::invalid("a param event names its path and value"));
                };
                Request::ParamSet(ParamSetParams { path, value, gesture: None })
            }
            r => r,
        };
        let before = self.replica_doc();
        let acting = self.acting.replace(user.to_string());
        self.replica_capture_begin();
        self.previewing_edit = true;
        self.in_request = true;
        let result = self.dispatch(req, origin, client, user);
        self.in_request = false;
        self.previewing_edit = false;
        let captured = self.replica_capture_take();
        self.acting = acting;
        let changes = journal::diff(&before, &self.replica_doc());
        let (held, live): (Vec<Change>, Vec<Change>) = changes.into_iter().partition(|c| holdable_key(&c.key));
        if !live.is_empty() {
            let back: Vec<(String, Value)> = live.into_iter().map(|c| (c.key, c.before)).collect();
            let _ = self.apply_sets(&back, origin);
        }
        if !held.is_empty()
            && let Some(p) = &mut self.preview
        {
            for c in held {
                let base = p.base.entry(c.key.clone()).or_insert(c.before).clone();
                if c.after == base {
                    p.held.remove(&c.key);
                    p.base.remove(&c.key);
                    p.conflicts.remove(&c.key);
                } else {
                    p.held.insert(c.key, c.after);
                }
            }
            self.preview_emit(origin);
        }
        for r in captured {
            if matches!(&r, Request::ClipLaunch(_) | Request::SongBack(_))
                || matches!(&r, Request::ParamSet(p) if p.path == "transport.tempo")
            {
                let live = match self.role() {
                    Role::Bridge => self.replica_predict(r, origin, client, user, None),
                    Role::Authority => self.handle_as(r, origin, client, user.to_string()),
                };
                if let Err(e) = live {
                    tracing::warn!("preview: a live change from input: {}", e.message);
                }
            }
        }
        result
    }

    /// Shared changes (another player's edit or undo, here on an
    /// authority): a held key keeps showing the player's value, its shared
    /// value goes into `base`, and it is flagged. The changes become the
    /// shared ones (from the old `base`), for the journal, undo, and ops.
    pub(super) fn preview_absorb(&mut self, changes: &mut Vec<Change>, by: &str, origin: &str) {
        let Some(p) = &mut self.preview else { return };
        let mut touched = false;
        for c in changes.iter_mut() {
            let Some(mine) = p.held.get(&c.key).cloned() else { continue };
            touched = true;
            c.before = p.base.get(&c.key).cloned().unwrap_or(Value::Null);
            p.base.insert(c.key.clone(), c.after.clone());
            if c.after.is_null() && c.key.starts_with("clip:") {
                // Its clip was removed: flagged, not made again here (a
                // send of it is refused, a cancel leaves it gone).
                p.conflicts.insert(c.key.clone(), Some(by.to_string()));
            } else if c.after == mine {
                // They set it to the held value: nothing held there now.
                p.held.remove(&c.key);
                p.base.remove(&c.key);
                p.conflicts.remove(&c.key);
            } else {
                // Theirs goes under; the held value shows again when the
                // request is done (`preview_shared_out`).
                p.conflicts.insert(c.key.clone(), Some(by.to_string()));
            }
        }
        changes.retain(|c| c.before != c.after);
        if touched {
            self.preview_emit(origin);
        }
    }

    /// A bridge: a shared change to a held key (an op, or a snapshot).
    pub(super) fn preview_shared(&mut self, key: &str, value: &Value, by: Option<&str>) {
        let Some(p) = &mut self.preview else { return };
        let Some(mine) = p.held.get(key) else { return };
        if p.base.get(key) == Some(value) {
            return;
        }
        p.base.insert(key.to_string(), value.clone());
        if value == mine {
            p.held.remove(key);
            p.base.remove(key);
            p.conflicts.remove(key);
        } else {
            p.conflicts.insert(key.to_string(), by.map(str::to_string));
        }
    }

    /// After a snapshot replaced the state: the held values show again.
    pub(super) fn preview_show_again(&mut self, origin: &str) {
        if self.preview.is_none() {
            return;
        }
        let held = self.preview_shown();
        if !held.is_empty() {
            let _ = self.apply_sets(&held, origin);
        }
        self.preview_emit(origin);
    }

    /// Whether a move here is a held edit (not sent as performance).
    pub(super) fn preview_editing(&self) -> bool {
        self.previewing_edit
    }
}

/// A preview's held values to show: all but a clip's length or name whose
/// clip someone else removed meanwhile (flagged, not made again).
fn shown_of(p: &Preview) -> Vec<(String, Value)> {
    p.held
        .iter()
        .filter(|(k, _)| !(k.starts_with("clip:") && p.base.get(*k).is_some_and(Value::is_null)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}
