# Backlog

Things noticed but not done: possible bugs, follow-ups, docs that disagree
with the code, review suggestions left for later. A plain list until a better
tracker exists (AGENTS.md, "Log what you notice but don't do").

- Add an item in the branch you are working on when you notice it; don't
  stop to fix something outside your change's scope.
- One bullet per item: `(date, source) area: what, and where in the code`.
  The source is a PR, a review, or what you were doing when you noticed.
- Delete the item in the PR that fixes it (git history keeps the record). If
  it turns out not to matter, delete it and say why in the commit message.
- Unverified is fine: say "possible" and what would confirm it.

## Bugs

- (2026-12-05, RFC 0014 phase 2 review) jam forward timeout: when a
  forwarded request times out ("did not answer in time"), its submit stays
  in the link's `waiting` and is resent on the next reconnect, so the edit
  can still land after the client was told it failed (and a retry applies
  it twice). Cancel the entry on timeout if unanswered (`link.rs`,
  `Jam::forward`), or say the change may still apply.
- (2026-12-05, RFC 0014 phase 2 review) jam join with followers: an
  authority that has bridges can itself join another jam; its followers
  stay subscribed but get no more ops and their submits fail, with nothing
  telling them. Refuse the join while it has peers, or send them a
  `resync` op / close them (`replica_become_bridge`).
- (2026-12-05, RFC 0014 phase 2 review) jam undo groups: on a bridge,
  `Core::handle` refuses every forwardable request, internal ones too, so
  a local undo group opened before the join is never ended when its client
  disconnects (the close path's `history.group_end` is refused silently).
  Clear local groups in `replica_become_bridge`, and log refused internal
  calls.

- (2026-10-09, #24 review) seats: a client whose `session.hello` has no user
  counts as the host user, so a remote UI opened without `?user=` joins the
  host's seat and can change its focus and bindings
  (`crates/daemon/src/core/seats.rs`, hello handling). Limit the default to
  local clients and add an e2e for a remote client with no user.
- (2026-10-09, #25 review) pitch bend: a bend held through a focus change,
  a target that resolves elsewhere, or an unplug leaves the old instrument
  bent; the wheel's return to center goes to the new target
  (`input_pitch_bend`). Remember the slot each device bent and reset it.
- (2026-10-09, #25 review) relative CCs: raw 64 moves by -64 steps; many
  encoders send 64 for "no change" (`cc_to`, `CcMode::Relative`).
- (2026-10-09, #25 review) relative CCs on a toggle parameter move it in
  1/200 steps; flip it instead, or reject relative mode for toggles.
- (2026-10-09, #25 review) auto-connect connects every port whose name
  contains "block" with the `livid_block` profile (`block`, `block_2`, ...);
  before, at most one Block. Confirm or restore the one-Block guard
  (`midi_autoconnect`); `main.rs`'s comment still mentions only the Block.
- (2026-10-09, #24 follow-up) `set_step` rewrites an unchanged step's event
  (velocity 100 becomes 89 when setting an "on" step to on); return early
  when the level is the same.
- (2026-10-09, #24 review) project load: one unreadable voice string fails
  the whole drum pattern for that instrument; before, only that voice was
  reported (`crates/daemon/src/core/clips.rs`, `from_project`).
- (2026-10-09, #24 follow-up) a held key and a clip note on the same pitch
  end each other's notes (documented); revisit with recording.
- (2026-10-09, #25 review) `midi.rename` rewrites every `input:*:<old>`
  holder, including notes held by a remote bridge that uses the same device
  name; its later note-off under the old name then misses them.
- (2026-10-09, #24 follow-up) a remote `midi.input` without `profile` takes
  the profile (and now the model) of a local device with the same name; use
  the local device's only for input from this machine.
- (2026-10-09, #25 review) `seat.apply_layout` with `model` and an empty
  `ports` list applies nothing without an error.
- (2026-10-09, #25 review) an invalid `midi-devices.json` is moved to
  `.json.bak`, overwriting any earlier `.bak` (`crates/daemon/src/hardware.rs`).
- (2026-10-09, #25 follow-up) remote clients can call `midi.set_seat` and
  `midi.rename`; `seat create`/`claim` on the host by another `--user` moves
  the host's devices; pickup keys don't follow a device rename;
  `midi.input` doesn't cap its length.
- (2026-10-09, #25 follow-up) a seat-level `pitch_bend` is ignored for a
  model device until its layout is applied (the layout's own target wins).
- (2026-10-10, recording branch review) recording: `Feedback::Live` is sent even
  when the instrument ignores the note (a non-GM note on a `tr808`), so
  recording into a drum machine stores silent events
  (`crates/engine/src/engine.rs`, `Command::NoteOn`).
- (2026-10-10, recording branch review) recording: dropped feedback (a full
  feedback ring) can leave `starting` set (playhead frozen until the next
  play) or a note open until the take ends (recorded take-long).
- (2026-10-10, recording branch review) recording: a write that fails when a take
  ends or restarts is lost (only pass writes are retried); `write_take`
  tells a busy engine from an invalid clip by comparing error codes; name
  the codes.
- (2026-10-10, recording branch review) recording: in `replace` mode the
  write when a take ends or restarts clears up to the end of the current
  step (`play_tick + TICKS_PER_STEP`), including the part the playhead had
  not reached (during a count-in, the first step); bound the cleared span
  by the heard tick (`crates/daemon/src/core/record.rs`,
  `end_take`/`restart_take`).
- (2026-10-10, recording branch review) recording: `transport_record` saves
  the new settings before `self.slot(&id)?`, so a request that fails there
  still changes them (`crates/daemon/src/core/record.rs`).
- (2026-10-10, recording branch review) recording, replace mode: a clip
  event at or past the loop length (left after shortening a clip) is only
  cleared by a pass that covers the whole loop (`Take::flush`); decide and
  document.
- (2026-10-10, recording branch review) quantize: `snap_tick`'s wrap at the
  loop's end can still leave a tick past the loop when the loop is shorter
  than the grid (a 10-tick clip, 1/16 grid); wrap with `%`
  (`crates/protocol/src/clip.rs`).
- (2026-10-10, recording branch review) recording: `settle_take` runs after
  only the settings are checked, so `transport.record {arm: false,
  instrument: "nope"}` ends the take and then fails on the instrument.
- (2026-10-10, recording branch review) recording: while the command queue
  stays full, a pass write is retried every step and each failed try is a
  journal entry; retry at the next pass instead, or journal only the first
  failure.

## Follow-ups

- (2026-12-06, #79 gate review, left for later) (1) `preview.begin`,
  `commit`, and `cancel` are in `read_only()` to skip journaling, and
  `read_only_methods` is exported; a separate predicate would keep
  "cannot change state" true. (2) `preview.apply` takes a `clip:` key set
  to `null`, which removes the clip: refuse it or document it. (3)
  `routed` in `server.rs` carries a handled result through `Err`; a small
  enum would read plainly. (4) `scripts/e2e-preview.sh` has no MIDI-input
  cases (a mapped CC held, MIDI learn refused, a Block launch live);
  `virtual_block` could cover them. (5) The RFC 0015 leftovers entry
  below is one long paragraph; split it into a list.
- (2026-12-06, #77 gate review, left for later) (1) A bridge client's
  `sampler.load` copies any readable file into the blob cache and sends
  it before anything checks it is audio; decode-check on the bridge
  first. (2) A `sample.upload` that fails partway leaves the authority's
  unfinished upload counting against the limit until it is evicted. (3)
  Every load hashes the whole source file under the core lock. (4) The
  app's `downloading` and `unavailable` badges have no Electron e2e. (5)
  `docs/api-parity.md` lacks `blob.get` / `4s blob get` and `replica.hold
  --up`. (6) `blobs.find` lists the cache directory on every lookup; keep
  an index. (7) A bridge gives up on a blob over its limit (`4sd
  --blob-max-mb`, at most 256 MB): a region of a long file on the
  authority is not sent as its region alone. (8) A blob given up on
  after bad transfers stays given up across link reconnects (only a
  size failure need); clear the others on a new link. (9)
  `docs/engine.md` should say how `Locate` and `Play { count_in }`
  interact on a bridge.
- (2026-12-06, #73 gate review, left for later) (1) `NoteFrom` is its
  own command: a timed one drained before its `NoteOn` arrives stamps
  the next untimed note (the app's) with the other player's time, and
  `last_perf` matches it; carry `from` on `NoteOn` / `NoteOff`. (2) On a
  bridge with no clock estimate yet, `4s perf --at t` takes `t` as local
  and the link adds the offset again; refuse `--at` there until it has
  one. (3) The authority trusts the `user` and `device` a bridge sends,
  so a bridge can end another player's held notes; check them against
  the bridge's users. (4) After a link drops and comes back, keys the
  bridge still holds are not sent again (the authority released them),
  so they stay silent elsewhere until released. (5) `docs/api-parity.md`
  does not list `perf.event` / `4s perf` or the other jam methods.
- (2026-12-06, #72 gate review, left for later) (1) A locate that lands
  within half a tick after a tick fired replays that tick from the new
  position, solo too (`engine.rs`, locate refire); say so in
  `docs/engine.md`. (2) A scheduled tempo change while playing sets the
  tempo parameter at once but the grid at the bar line, so the
  authority's `song_zero` uses the new tempo against the old grid until
  then. (3) `jam:delay` is replicated but not saved: an authority restart
  resets D to 40 ms; say in `docs/rpc.md` that `jam.delay` is session
  state, and that the authority's own clients get no event when it
  changes (they read `replica.status`). `docs/engine.md` should also
  describe `Rate`, `BeatAnchor`, `LfoAnchor` and their feedback. (4) `sleep_until_precisely` in `link.rs` busy-yields up to 2 ms
  a message, but without `--sim-network` every arrival is now, so it
  returns at once; a comment should say so. (5)
  `take_op_timing` relies on every request that sets `timing.op` being
  journaled; clearing it at the start of each request would not.
- (2026-12-05, RFC 0014 phase 1) determinism: some instrument state still
  carries history from earlier notes, so a replica that joins late can
  differ until its voices start fresh: 808 hat and cowbell oscillator
  phases (`voices.rs`, `Hat`, `Cowbell`), voice filters left mid-decay
  when a voice goes quiet (`Kick::click_lp`, `Snare`, `Clap`, `Tom`), the
  poly's vibrato LFO and bend glide (`poly.rs`, `lfo_phase`, `bend`), and
  the 303's oscillator and filter (`tb303.rs`). Restart each from a fixed
  state on a fresh note, or derive it from session time like the LFOs.
- (2026-12-05, RFC 0014 phase 3) jam LFOs: a snapshot carries the free
  LFOs' anchors and the beat clock (`core/timing.rs`), but a free LFO's
  rate change after that re-anchors on each replica when its op arrives,
  not at one time, so their phases drift apart by the rate change times
  the link's delay. Time rate changes like tempo changes (or carry the
  anchor in the op). The same holds for a device added live: `AddModulator`
  and its `SetParam`s (`core/devices.rs`) can land in different cells, so
  its first advance anchors at the default rate and the set rate
  re-anchors later.
- (2026-12-05, #69 review) sample and hold: `held(k, cycle)`
  (`modulator.rs`) hashes only the LFO's index and the cycle, so two lfo
  devices with the same settings move in lockstep. Seed each modulator
  from its device id, as `instrument::make` does with `dsp::id_seed`.
- (2026-12-05, #69 review) offline renders trim steps and triggers past
  their end (`offline.rs`), but not the `Live` feedback of an input note
  clamped to the render's end, so a take can hold a note that starts at
  the very end.
- (2026-12-05, RFC 0014 phase 5) jam samples, leftovers: (1) the app's
  `downloading` badge on a pad has no UI e2e (the CLI e2e checks
  `sampler.get`'s flag). (2) A bridge that leaves the jam while pads are
  still downloading keeps them silent; it should drop them or keep
  fetching. (3) Recording on a bridge is still refused (a take's
  samples are not involved, but its notes are the phase-3 item below).
  (4) The fetcher asks for one blob at a time; a jam with many large
  samples fills a late joiner slowly, and a hash the authority can never
  serve (its pad's file changed on disk) holds up the ones after it
  (move it to the back after a few failures). (5) Disk work under the core lock:
  `blob.get` reads its chunk there (up to 256 KiB a call; the first call
  for a pad's file also hashes it), a bridge's own load is hashed and
  written to its cache there, every `sampler.load` and finished upload
  reads and hashes its file there (on a cache miss), and `Blobs::find`
  lists `blobs/` on each
  lookup (hash and write off the lock; keep an index). The source cache
  hashes each file it decodes too, with its own hash and memo: one
  SHA-256 for both would read it once; and a project save hashes each
  bundle file again after writing it. (6) On a bridge,
  the sample editor shows a region's source (`origin.path`, a file on
  the authority's host) only if that file is on the bridge's host too:
  only the region's own bytes travel. (7) A bridge's `sampler.load`
  refused by the authority after its upload leaves the blob in the
  bridge's cache and the upload on the authority (the pad and sampler
  are checked on the bridge first, against its focus). (8) A bridge's
  load copies its file into its blob cache and sends it before checking
  that it decodes (the authority refuses non-audio only after the last
  chunk): decode-check it on the bridge first. (9) `Blobs::touch` marks
  use by mtime, which the source cache and `hash_file` take as a changed
  file: each later load of that blob decodes and hashes it again (keep
  the LRU order in memory). (10) A blob that arrives but does not decode
  leaves its pads `downloading` for good (clear them or mark them
  failed). (11) A blob in the cache under another extension is written
  again under the wanted one. (12) On a bridge at another engine rate a
  whole-file pad can count as a region (`whole()` compares the
  authority's end with the bridge's `file_seconds`), so a save there
  writes a region WAV. (13) A relative path in a bridge's `sampler.load`
  is read in the bridge's data dir if it is a file there (else the
  authority's): say so in `docs/rpc.md`. (14) A bridge's own blob
  (`blob_keep_own`) is protected from eviction only while it is
  inserted: another blob arriving before the load's op lands can evict
  it if the cache is over its cap, and the bridge then fetches back what
  it just sent (protect blobs in flight until their op lands).
- (2026-12-05, RFC 0015) preview mode, leftovers: (1) held and
  conflicted marks are on parameter knobs only; steps, notes, lanes, and
  faders show only in the banner's counts. (2) Undo inside preview
  (taking back one held edit) is refused; cancel or set again. (3)
  Structural edits (adds, removes) are refused in preview; holding them
  would need ids allocated at send time. (4) Preview is per daemon: two
  apps on one bridge preview together. (5) An authority in preview
  swaps the held keys to their shared values and back around every
  other player's state-changing request, and around a save or a
  snapshot for a joining bridge (`preview_shared_in`/`out`,
  `with_shared`): two `apply_sets` passes, so its engine and its own
  clients see the held keys flick to the shared value and back (a
  possible short blip in the sound). Skipping keys that end where they
  started, or writing from a copy of the doc, would avoid it. (6) A recording cannot start in preview, and preview
  cannot start while recording. (7) `scripts/e2e-preview.sh` does not
  cover MIDI input in preview (a mapped edit held, MIDI learn refused, a
  Block-press launch still live) or a held note or lane whose clip was
  removed; `virtual_block` or `4s midi send` could. (8) A bridge's send
  ends whatever preview is on when its answer comes: if a new project
  ended the sending one and the player began another meanwhile, the new
  one is ended too (give a preview an id and end only that one). (9) A
  held batch is not all or nothing: a failing item leaves the items
  before it held (put back the changed keys on an error). (10) On an
  authority, a launch from a Block press in preview runs, is put back,
  and runs again through `handle_as`: its clients see the launch twice
  (keep it and journal it instead).
- (2026-12-05, #75 and #76 gate reviews, left for later) (1) A rollback
  settled inside `replica_apply` is journaled twice: in the
  `replica.rollback` entry and in the op entry's `changes` (take the op's
  diff before settling). (2) A `pattern.toggle_step` whose result does not
  parse stays shown and is never sent (send the toggle, or roll it back).
  (3) A predicted request whose dispatch fails partway leaves the keys it
  changed shown, neither overlaid nor sent. (4) `PROTOCOL_VERSION` skips
  16 on the stack. (5) `replica_become_bridge` does not reset `link_up`
  (`set_link_up(false)` next to `clock_reset()`). (6) MIDI learn refused
  on a bridge has no e2e check. (7) `docs/rpc.md` does not say that on a
  bridge `controller.press|knob` act on the bridge's own host seat, focus
  and page. (8) `core.rs`'s gesture arm is also the solo path; a comment
  would say so.
- (2026-12-05, RFC 0014 phase 3) jam performance: pitch bend and
  `voice.trigger` (a gated note) play only where they are played. A bridge still refuses
  `transport.record`, so only the authority records takes. The app's
  notes (`voice.note_on`) go out as device `app`, so two of one user's
  apps on one bridge release each other's notes elsewhere. Late events
  are counted, but `D` is not tuned from them. Holders are
  `perf:<user>/<device>` with no bridge in them: one user playing the
  same device name from two bridges (the CLI's default `cli`) shares
  one holder, and losing either bridge ends both's notes.
- (2026-12-05, RFC 0014 phase 3) jam knob moves: a bridge player's move
  is recorded into the authority's take when it is applied there (at
  `t + D`), not at its stamp. A gesture's op goes when any knob is still:
  it carries the other knobs' current values and other users' held-back
  edits too, labelled `param.set` by the last gesture's user (the bridges
  keep knobs out while values are due for them). The authority's CC and
  controller-knob gesture path (through `4s midi input`) has no e2e
  check. A `param.set` with `gesture` on a bridge runs there (as
  `perf.event` does) and is journaled and kept in the bridge's own undo
  history, which nobody uses there (history is the authority's).
- (2026-12-05, PR C review) jam knob moves, consistency: (1) a bridge
  keeps its own player's knob out of ops for `2 D` + 0.75 s after a move,
  which usually covers the gesture's own op too, so when two players turn
  one knob that bridge stays different until a hash check resyncs it
  (lift the hold when the gesture's op arrives). (2) An unrelated edit
  during a gesture carries the knob's current value; a bridge with values
  still due for it keeps the key out and stores its hash for that seq
  with the older value, and if no newer entry follows (`replica_flush`
  sends only past the last op), the next hash check forces a snapshot
  (hash with the op's values for kept keys, or hold every op while a
  gesture is open). (3) The engine's `SetParam` is queued before the
  authority applies a bridge's move as its `param.set`; if that fails
  (the project was replaced between the queue and the show, so the path
  is gone), or `perf_reset` drops values still due, the engine keeps a
  value the state does not have (send the state's value again). There is
  no per-seat permission check on `param.set`.
- (2026-12-05, #72 CI-fix review) jam clock e2e: in
  `scripts/e2e-jam-time.sh` the clock-estimate and beat-phase checks
  match `"b "`, `"c "` and `" ok, c"`, which every output contains, so the
  slow-link bridge `c` is never really checked (docs/validation.md says it
  is). Have `offset_errors` and `in_phase` print one verdict (`all ok`
  only when no entry is over or off) and check that.
- (2026-12-05, #72 CI-fix review) jam delay: `jam.delay` (`set_jam_delay`,
  `core/timing.rs`) emits no event, nor does a bridge applying `jam:delay`,
  so other clients' `replica.status` goes stale. Emit one.
- (2026-12-05, #72 CI-fix review) jam beat clock: a bridge's
  `Command::Rate` is reset only in `clock_reset`; after a stop the next
  start runs at the last trimmed rate (up to 0.05%) until the first beat
  corrects it. Reset it to 1 on stop and start.
- (2026-12-05, #72 CI-fix review) jam simulated network:
  `sleep_until_precisely` (`link.rs`) spins on `yield_now` for up to 2 ms
  per message; acceptable only for `--sim-network`. Say so in a comment.
- (2026-12-05, #74 re-gate review) jam knob moves: on the authority a
  local player's move is journaled as `perf.event`, while a bridge
  player's move is applied as that player's `param.set`, so the two
  journal and undo differently. Apply local moves the same way, or say
  so in the RFC.
- (2026-12-05, #74 review) jam knob moves on a bridge: `perf.event` with
  `kind: param` always runs locally on a bridge and sets the project
  through `set_param_by_hand` (`core/perf.rs`, `perf_param`); only the
  queued event reaches the authority. With the link down the state
  diverges, the reconnect snapshot overwrites it, and the queued move
  may land on the authority up to 10 s late. Refuse it on a bridge that
  is not following, or skip the local set until the link is up.
- (2026-12-05, #74 review) jam knob moves: `perf_reset` is the only
  place that clears `gestures` and `due`, and it runs only on joining or
  leaving. A `project.load`/`project.new` on the authority mid-gesture
  applies the moves still due to the new project as `param.set` (and
  journals them), and stale gesture keys can hold back its first ops.
  Clear `due`, `gestures` and `own` when the project is replaced.
- (2026-12-05, #74 review) jam knob moves: the `Role::Bridge` arm under
  `applying` in `perf_param` (`core/perf.rs`) and its doc comment say a
  bridge records a gesture when another player's move is applied, but a
  bridge's `perf_show` calls `set_param`, not `set_param_by_hand`, so
  the arm is unreachable. Fix the comment or drop the arm.
- (2026-12-05, #74 review) jam knob e2e: two checks in
  `scripts/e2e-jam-knobs.sh` depend on machine speed: `len(between) >= 3`
  (the watcher's CLI reads must see three intermediate values) and
  `0 <= shown < 25` ms against a 10 ms tick taken under the core lock.
  Loosen them, or read `last_param` and the journal instead of polling.
- (2026-12-05, #73 review) jam held notes: a deferred note-off (a lost
  bridge's, a stale one's after a catch-up, or on leaving; scheduled
  `D` + 2 ms ahead so it follows a queued note-on) can cut another
  player's note-on for the same instrument and note that is due before it
  (`perf_hold_exactly` releases stale notes before holding the wanted
  ones, so one catch-up can do this itself). Holding first, or cancelling
  the off when a new hold arrives, would fix it. And a note played through
  `4s midi input` on a bridge (an `input:` holder) has no e2e check.
- (2026-12-05, PR B review) jam performance: `Command::NoteFrom` is engine
  state the next note takes; if the timed queue is full and one of the
  pair goes untimed, or the note is dropped, a later note gets its stamp.
  Carrying `from` on `NoteOn` / `NoteOff` would remove the pairing.
- (2026-12-05, PR B review) jam performance tests: a key held through a
  connection or a MIDI device (`conn:`, `input:`, `midi:` holders) across
  a bridge's resync, and a bridge catching up after its link was down
  (missed note-offs), have no e2e check: the CLI cannot hold a key past
  its own connection, and no harness drops a link for a while. The e2e
  covers the same code with `perf.event` holders and `jam resync`.
- (2026-12-05, RFC 0014 phase 4) jam optimistic edits, leftovers: (1)
  `seat.focus` waits for the authority (seat focus is not replicated, see
  the seats item). (2) A bridge still refuses `transport.record`, so a
  take is recorded on the authority only. (3) Requests that name no
  instrument (`step.set`, `clip.add`, ...) are resolved by the authority
  against the client's focus there, which can differ from the bridge's:
  the edit then rolls back (send them resolved, as `clip.launch` is). (4)
  Only knobs flash on a rollback (`data-rolled-back`); steps and clips
  get the header notice only. (5) A set overwritten by a later edit from
  someone else is no rollback (the RFC's conflict rule): the bridge that
  lost shows the winner's value with no flash. (6) An input that makes
  several requests puts all its predicted keys on the last one. (7) An
  edit answered while the authority holds its op back for a knob gesture
  settles at the answer's (older) seq and can show the old value until
  the gesture's op arrives. (8) `controller.press` and Block presses go
  up as `step.set` / `clip.launch` / `song.back`, so the authority's
  journal shows those, not the press.
- (2026-12-06, #75 final review) jam optimistic edits: the route is
  decided under one core lock and `replica_predict` runs under another,
  so a `jam leave` in between predicts on what is now an authority (no
  journal entry, an overlay entry never settled; decide and predict under
  one lock, or check `can_predict()` again). A bridge's own ops journal
  as "no change" (the values were shown already), so its journal does not
  record what its players changed (record the predicted sets as the op
  entry's changes). `clip.add` answers with the id the bridge allocated,
  which the authority may allocate differently. `useRecent`
  (`ui/src/store.ts`) resets its timer on every render (depend on `at`
  and `ms` only).
- (2026-12-06, part 2 review) jam MIDI: `controller.knob` on a bridge
  (`page_knob` with no key, captured as a predicted `param.set`) has no
  e2e check; e2e-jam-optimistic.sh covers the Block-knob MIDI path only.
  An edit shown first on a bridge whose authority restarted can be
  settled against the answer's seq from the new journal and flash a
  rollback before its op arrives (seen in the link-down check: it ends
  right). A gesture accepted while the link still counts as up (before
  the session ends with an error) can be queued as performance and lost
  when the connection drops; the bridge then shows the moved value until
  a hash mismatch resyncs it (send its last value as a predicted
  `param.set` when the session ends with moves in flight). The link-down
  check kills the authority and waits up to 30 s for it to come back:
  slow on a loaded runner.
- (2026-12-06, #75/#76 CI) jam e2e timing: the jam scripts as they are
  on #71-#74's own branches still read inside timing windows (fixed from
  #75 up: `4s jam hold`, polling, wider playout delays); a CI run of one
  of those branches alone can flake until the stack merges. The clock
  checks in `e2e-jam-time.sh` (within 1 ms) and the sample-exact `t + D`
  checks measure real time by design: a very loaded runner can still
  fail them.
- (2026-12-06, #75 CI) jam optimistic edits: an edit that changes
  nothing here (a step set to what it already is) holds no key, so an op
  from someone else for that key that the authority orders before it
  shows here until the edit's own op comes back (a flicker; it ends
  right). Hold the keys the request names even when unchanged.
- (2026-12-06, part 1 re-gate review) jam optimistic edits: a
  `clip.launch` / `song.back` shown first switches the bridge's engine
  about half a round trip before the authority runs it, so near a launch
  boundary they can switch a boundary apart with no rollback (forward
  them, or time launches by the op). A rollback inside `replica_apply` is
  journaled twice: in the `replica.rollback` entry and in the op entry's
  `changes` (take the op's diff before settling). The overlay has no cap
  while the link is down (like `waiting`). The knob flash and the
  rollback notice have no Electron e2e (the jam spec could refuse a
  bridge's edit as e2e-jam-optimistic.sh does).
- (2026-12-05, #73 re-gate review) jam performance: a bridge can set any
  `user`/`device` on a `perf.event` (`server.rs`), so it can release
  another player's notes or act under their name; check `user` against
  the users seated through that bridge. `hold_note` (`core/seats.rs`)
  calls `ensure_room(1)` but pushes `NoteFrom` + `NoteOn`; use 2.
  `perf.events` counts duplicate note-ons and note-offs that released
  nothing, which inflates the late rate's denominator in `4s peers`.
- (2026-12-05, #74 re-gate review) jam knob moves: when several gestures
  end in one tick only the last user labels the flushed op (collect
  them, or label it `perf`); `due` is shown in arrival order while the
  engine applies timed `SetParam`s in time order, so under jitter the
  shown value and the engine can briefly disagree (sort `due` by `at`).
- (2026-12-05, #73 re-gate) e2e: the jam branches lack `0b4a7d0` (the
  long-song sampler test waits up to 20 s), so that test can time out on
  a loaded machine; it did once during the #73 gates while other e2e
  ran, and on GitHub's runner for #73 at 125f531 (ui/e2e/app.spec.ts
  "sampler: a song longer than a pad plays loads its first 60 s...":
  pad-cut-3 still "3empty" after the 5 s expect while uploading a 150 s
  WAV; passed on a re-run). To look into: how long the upload and decode
  take against that timeout, and whether the sampler panel should show
  a load in progress (it shows the pad empty until the load is done).
- (2026-12-05, RFC 0014 phase 2) jam seats: a bridge's clients sit on the
  authority (`seat.list` is forwarded), but `state.get` on a bridge shows
  the bridge's own seats, and seat focus and knob pages are not
  replicated. Its clients do not receive `history` events for their user
  (undo labels in the app go stale; `history.get` is forwarded). An undo
  group open on a bridge's client ends when the link reconnects (its
  client on the authority belonged to the old connection).
- (2026-12-05, RFC 0014 phase 3) jam transport: launches (`clip.launch`,
  `song.back`) are not timed: each replica switches at the next launch
  boundary after the op arrives, so one that arrives within the link's
  delay of a boundary switches a boundary later there. A song end that
  stops the transport stops each replica's engine on its own, as before
  (no op). A count-in recorded on the authority plays its clicks on
  bridges only when the op arrives in time (a late bridge jumps in at the
  song's bar lines). With bridges following, a stop ends a take and
  settles waiting launches when it is asked for, D before the engines
  stop: notes played in between are not in the take.
- (2026-12-05, #72 review) jam timing: an op carries one timing, so a
  `batch` with several tempo changes sends bridges only the last one's
  grid (the authority scheduled each). And a bridge queues each transport
  change no earlier than the last it queued, so a timed restart or locate
  that arrives while a jump's start is queued (up to a bar ahead) lands
  later there than on the authority (the PLL or the next jump puts it
  back on the beat, not on the song position).
- (2026-12-05, RFC 0014 phase 3) jam clock: the clock estimate assumes the
  link's two directions take as long; an asymmetric route (a slow uplink)
  offsets it by half the difference, which no ping exchange can see.
  Only a bridge's sequencer keeps the authority's beat; a bridge that is
  stopped has its clock offset but nothing to slew.
- (2026-12-05, RFC 0014 phase 2) jam link: a refused hello (bad token,
  another protocol version) is retried every 5 s like a network error;
  stop and report it in `4s jam` instead. No `wss://` yet (the RFC wants
  TLS for a non-local authority), and no `peers.changed` event.
- (2026-12-05, RFC 0014 phase 2 review) jam e2e: the lossy-link step
  checks `resyncs 0` but not that the link dropped at all; at loss 0.1 it
  always has so far, but the check should require drops > 0.
- (2026-12-06, #74 re-gate review) jam knob moves: a `param` perf
  event on a bridge whose link is down (or one the authority refuses)
  still changes the bridge's replicated state through
  `set_param_by_hand`, and the link drops the event, so the bridge
  differs until a hash check resyncs it (refuse it there, or roll it
  back). When several gestures end in one tick, the flushed op's user is
  whichever `retain` visited last (HashMap order: arbitrary). `perf_tick`
  takes due moves out with `position` + `remove`, O(n^2) on a long queue
  (pop from the front: `at` is nearly in order). On the authority each
  move a bridge's player makes is its own `param.set` in that player's
  undo history (a 12-value gesture is 12 undo steps; group a gesture).
  A plain `param.set` from a bridge's client on a knob in someone else's
  gesture is held back with the gesture's ops, so the bridge is answered
  at the old seq and shows its edit only at the flush.
- (2026-12-05, part 1 review) jam hashes: `replica_tick` sends no hash
  while the replicated state has changed without a journal entry (none
  known today: the transport stops only on request), so checks would pause
  until the next edit. If the daemon ever changes it on its own (a song
  end that stops), emit an op for it.
- (2026-12-05, part 1 review) jam: once anything has followed or
  submitted, an authority keeps replicating for the rest of its run, with
  no bridges left too; stop when the last peer goes (the next follow takes
  a snapshot). `replica.status`'s hash is of the state now while its seq
  is the last op's; use the sent state's hash while replicating. The
  runtime file of a pre-RFC daemon (role `engine`) is read by a text
  replace (`daemon_ctl::read_runtime`); a serde alias would be sturdier,
  but ts-rs warns on it. `replica.submit` trusts the user a connection
  names, as `session.hello` does: say so in rpc.md before remote bridges
  rely on it. `4s peers` with a connected bridge is checked only in
  `e2e-jam.sh`.
- (2026-12-05, RFC 0014 phase 2) jam cost: once replicating, the
  authority builds the whole replicated doc after every journal entry to
  diff it (`Core::replica_entry`), and a bridge hashes it after every op.
  Fine for projects this size; diff only the keys a request touched if it
  shows up in profiles.

- (2026-12-05, RFC 0014 phase 1) live MIDI: notes from a device still play
  and record at the next cell after the core thread forwards them, not by
  their arrival time: the input callback ignores its timestamp
  (`crates/daemon/src/midi.rs`, `connect`). Stamp arrival in the callback
  and map it to the engine's session sample (a clock the audio thread
  publishes), so a take is placed by when the key was hit, not by buffer
  phase. Belongs with phase 3's `perf.event` stamping, which needs the same
  mapping.
- (2026-12-05, RFC 0014 phase 1) timed commands live: the jam's transport
  and tempo (`core/timing.rs`, `send_at`) send none that hand objects
  back. One that does (removals, auditions) must be counted in the core's
  in-flight return budget (`rt.rs`, `RtEngine::process`).

- (2026-11-07, #60 review) assistant `rpc` path params: `PATH_PARAMS` in
  `ui/assistant/schema.cjs` lists the engine-host path params by hand (a
  test scans the schema's descriptions to catch new ones). Deny by default
  instead: mark path params in the protocol (a schema attribute) and refuse
  any marked param.
- (2026-11-07, #60 review) `ui/assistant/daemon.cjs`: `call` after the
  socket closed but before `onclose` ran can `send` on a closing socket and
  leave its promise pending forever; check `readyState` in `call` and
  reject.
- (2026-11-07, #60 review) assistant Stop: a stopped stream's partial text
  is dropped from the conversation (`(stopped by the user)` replaces it in
  `loop.cjs`), so the next turn does not know what was already said; keep
  the text streamed so far.
- (2026-11-07, #60 review) `ui/assistant/settings.cjs`:
  `FOURS_ASSISTANT_SESSION_KEY` spreads Electron's `safeStorage` into a new
  object, which drops its prototype methods; it works only because they
  are never called in that mode. Use a small wrapper object instead.
- (2026-11-07, assistant-panel branch) assistant panel: clicking a param
  chip should focus that control (RFC 0013); chips are plain text now.
  Two replies with the same text get the same undo label, so a reply's
  Undo cannot tell them apart (`undoTurn` in `ui/src/assistant.ts`).
- (2026-11-07, #60 review) assistant parity: there is no CLI equivalent
  (`4s ask "make the kick punchier"`) of the panel; RFC 0013 open question
  4. It would need the loop outside Electron (a Node CLI over
  `ui/assistant/`, or the loop in the daemon).
- (2026-11-07, assistant-loop branch) assistant packaging: `ui/assistant/`
  reads `schema/4s.schema.json` from the repo, or from
  `<resources>/schema/` when packaged; there is no packaging config yet, so
  a packaged app must ship the schema there (`schema.cjs`).
- (2026-11-07, assistant-loop branch) assistant `describe`: returns a
  method's params schema only; the schema has no result types (they are
  only in `ui/src/generated/methods.ts`). Add results to the schema if the
  model needs them.
- (2026-11-22, assistant tool failures) schema bounds: the music-editing
  params (patterns, steps, clips, notes, record, pads, knobs) now carry the
  ranges the daemon enforces; others still say a range only in prose or
  not at all (seat CC numbers and MIDI channels, `device.add` position,
  `sampler.pad`'s other params). Add
  `#[schemars(range(...))]` where the daemon checks one.
- (2026-11-22, assistant tool failures, review) assistant session log: the
  Electron e2e does not check the production wiring (a file under
  `<data dir>/assistant/sessions` after a turn, a new one after New chat);
  `assistant.test.cjs` covers the log with an injected `SessionLog`.
- (2026-11-22, assistant tool failures) assistant session log: written in
  Electron main, so `4s` cannot show it, and a remote engine's host never
  has it. If agents need it, a `4s assistant log` would have to read the
  UI host's data dir.
- (2026-11-07, assistant-loop branch) assistant conversation: kept in memory
  in main and lost on restart; RFC 0013 phase C persists it per project and
  trims it past a token budget (no trimming yet, so a very long chat grows
  every request).

- (2026-10-18, midi-focus branch) MPK: the mod wheel moves `focus.cutoff`,
  so with the drums focused and the keys playing a synth through
  `@pitched`, the wheel moves nothing; a `@pitched.cutoff` CC target would
  follow the keys (`crates/daemon/devices/akai-mpk-mini-iv.json`).
- (2026-10-18, midi-focus branch) UI: changing a device's bindings still
  means the seat panel's binding list; a "this keyboard plays: [synth v]"
  picker per connected device would cover the common case in one control.

- (2026-10-17, polysynth branch) synth: no presets, no glide or mono
  mode, no per-voice LFO or second filter mode (high/band pass), and no
  keyboard tracking of the cutoff; `crates/engine/src/poly.rs`.
- (2026-10-17, polysynth branch) step view: a polyphonic instrument's
  pitch rows are as tall as drum rows, so C3..C5 (25 rows) takes a full
  screen; compact rows or an octave scroller would fit it
  (`StepView.tsx`, the pitched branch).

- (2026-10-17, compressor branch) dynamics: no brickwall limiter for the
  master yet (the master only soft-clips above 0.8); a `limiter` device
  type with lookahead would be the next Extension.
- (2026-10-17, compressor branch) compressor: no filter on the sidechain
  key (a high-pass so the bass's own lows do not pump it), and only a peak
  detector (no RMS mode); `Compressor::run` in
  `crates/engine/src/effect.rs`.
- (2026-10-17, compressor branch) sidechain: a return bus keys silence,
  because sends reach it after the keys are taken
  (`Engine::process`, the key copy before the channel loop). Taking a
  return's key after the track channels would let a reverb bus key
  something; nobody has asked yet.
- (2026-10-17, compressor review) sidechain: `param.set` takes any
  channel number 0..32 for `<id>.sidechain`, including a return or a
  missing channel, which key silence with no warning over the CLI (the UI
  shows "ch N (silent)"). Refuse them in a device-aware check, minding
  project loads and undo, which set it before or with its channel. Also
  the key copy runs for every channel each block even with no sidechain
  in use (`Engine::process`); cheap, but skippable.
- (2026-10-17, compressor branch) UI: the compressor's knobs move
  linearly over ranges like 0.1..100 ms attack, so the short attacks that
  matter most get a sliver of the knob; a log taper for time parameters in
  `ParamKnob` would help (the delay avoids it with a 0..1 `time`).

- (2026-10-09, #24 review) UI constants `TICKS_PER_STEP` and the GM drum
  notes are copied by hand into `ui/src/components/Editor.tsx` and
  `voices.ts` (and the record quantize grids into `Transport.tsx`, from
  `clip.rs`'s `GRIDS`); export them through the generated bindings.
- (2026-10-09, #24 review) editor: the hidden-note count misses extra 303
  chord notes on a step's first tick.
- (2026-10-09, #25 review) `Seat.defaults` is a display string; the UI gets
  the device name with `d.split(" ")[0]` (`ui/src/components/Seats.tsx`).
  Make it structured (`{device, model, label}`).
- (2026-10-09, #25 review) the Livid Block (empty layout) shows as a
  "default layout" in every seat with an "edit" that applies nothing; list
  only devices whose layout has entries for their role, in the seat they
  play in. A device with only CC maps or knobs is left out of `defaults`
  though its notes still play the model's bindings.
- (2026-10-09, #25 review) no RPC or CLI sets or clears a seat's
  `pitch_bend` (only `seat.apply_layout` and project files).
- (2026-10-09, #25 review) no e2e shows pitch bend bending what the keys
  play (only that it isn't journaled).
- (2026-10-09, #24/#25 follow-up) CC and Block input build the full journal
  doc (one key per clip event) twice per message; diff only the touched keys.
- (2026-10-09, #25 follow-up) `cc learn` from an endless encoder stores an
  absolute map; add a way to learn relative mode, or say so in the help.
- (2026-11-22, MIDI scan fix) `midi.ports`, `midi.connect` (and its
  `replaces` check), `find_input` and auto-connect's own `connect` still call
  CoreMIDI while holding the core lock, and `list_ports` serializes on its
  kept clients' mutex; if the system MIDI service stops answering, a scan
  stuck inside CoreMIDI holds that mutex, and those requests (and everything
  queued behind the core lock) hang. List ports before taking the core lock
  there too, or bound the CoreMIDI calls with a timeout.
- (2026-11-22, MIDI scan fix) the scan's kept CoreMIDI clients are made new
  only when every connected port vanishes at once; a daemon with nothing
  connected keeps clients made before a MIDIServer restart, which list no
  ports, so a device plugged in later is not auto-connected until the daemon
  restarts. Rebuild them when the list has been empty for a while. And when
  the scan does rebuild them and the connected ports are listed again, their
  connections (made under the old server) are likely dead but still count as
  connected, so auto-connect skips them; drop and remake them there.
- (2026-11-22, MIDI scan fix) the CLI e2e covers the scan (`virtual_block`
  unplugged and pruned), but not the MIDIServer hang or restart that
  motivated the fix: no harness reproduces those.
- (2026-10-09, #24/#25 follow-up) auto-connect of model ports and
  auto-reconnect of hand-connected ports have no e2e (the e2e daemons run
  with `--no-midi`).
- (2026-10-09, #25 follow-up) the 303 note-stack unit test duplicates the
  e2e legato checks.
- (2026-10-10, recording branch review) record UI: while someone else's take
  runs, the Rec button ends it (any client can); show the owner
  (`RecordState.user`) in its title, and say so in `docs/rpc.md`.
- (2026-10-10, recording branch review) the `parse_grid` asserts in
  `clip.rs`'s unit test restate `GRIDS`; drop them and add a CLI e2e check
  that `--quantize 1/8t` is a 32-tick grid.
- (2026-10-10, recording branch review) render input: a note with
  `duration` 0 sends its note-off on the same frame as its note-on (a
  silent, 1-tick recorded note); require a positive duration.
- (2026-10-10, recording branch review) recording: when the connection that
  armed a take closes, the take keeps running and later passes are
  journaled with that gone client's context (no seat); end the take, or
  keep the seat on the take.
- (2026-10-10, recording branch review) `4s render --replace/--quantize/...`
  without `--record` or `--to` ignores those flags silently; require one.
- (2026-10-10, recording branch review) `4s render --to` alone turns on
  recording; there is no way to play `--input` into a non-focus instrument
  without recording.
- (2026-10-10, recording branch) SMF import/export (RFC 0007 phase 3) is not
  built.

- (2026-10-10, song branch review) a song-mode take is written as a
  `batch` that is not atomic: if `clip.new` succeeds and a later request
  fails with a busy engine, the retry next pass makes another clip, leaving
  an empty, unplaced one (`crates/daemon/src/core/record.rs`,
  `write_take`). Make `batch` all or nothing, or check room for the whole
  write first.
- (2026-10-10, song branch review) a song-mode take's `Write::New` relies
  on `clip.new` giving the id `make_clip` computed (`next_id`); a partial
  write that failed shifts it (same fix as the item above).
- (2026-10-10, song branch review) recording: a note heard in the output
  latency just after a `transport.locate` jump gets a song position before
  the new point (the engine's heard position does not know the jump); the
  restarted take then places it before where it starts.
- (2026-10-10, song branch review) `song.loop_start` and `song.loop_end`
  are set separately, so `start >= end` is accepted and the loop silently
  does nothing; the CLI checks it, the UI inputs and `param.set` do not.
- (2026-10-10, song branch review) `apply_sets`' clip-table check counts a
  restored instrument's clip 1 twice (conservative: with exactly enough
  free entries the undo is refused); `validate_project` covers the load's
  `Locate` and per-instrument select commands only by slack.
- (2026-10-10, song branch review) a project load resets the song start to
  bar 1 without a `located` event (clients catch up through `reset`).
- (2026-10-10, song branch review) `batch` allows `project.save`,
  `midi.input`, `seat.claim/leave`, and `voice.*`; `BatchParams` docs don't
  say so.
- (2026-10-10, song branch review) `apply_clip_sets` renames a clip before
  `edit_clip`, which can still fail (full queue), leaving the name changed;
  `new_clip` with `select` sends `track` twice; `ADD_COMMANDS` (96) should
  be re-checked against the largest instrument plus the track's commands.
- (2026-10-10, song branch review) recording, smaller cases: the offline
  recorder skips the live `offset_ms` loop-wrap correction
  (`record_feedback`); `settle_take` writes a take before a
  `transport.locate` is validated; a song loop of 2 steps or less is due at
  its end tick, after it wrapped; if the clip a take made is deleted or
  moved during the take, later grow writes fail as invalid and drop that
  pass.
- (2026-10-10, song branch review) `delete_clip` selects another clip
  before `set_arrangement`, which can still fail (full queue).
- (2026-10-10, song branch) `song.loop` is an integer parameter (0 off, 1
  song, 2 bars); the registry has no enum kind, so `4s params` and generic
  controls show a number. Add a choice kind with labels.
- (2026-10-10, song branch) the transport row is crowded (record, song, and
  tempo controls in one line); give it a layout pass with the arrangement
  view.

- (2026-10-10, piano-roll branch review) take notes are only events, not
  in the snapshot: a client that reconnects during a take shows none until
  the next note or step; the CLI e2e's `take_notes` check waits a fixed
  0.2 s for `watch` to subscribe.
- (2026-10-10, piano-roll branch review) smaller piano roll and take
  cases: held take notes are drawn `offset_ms` too long (the step tick goes
  to `emit_take_notes` without the offset, `record.rs`); `clip.quantize
  --notes` ignores keys that are not in the clip instead of rejecting them;
  dragging a selection against the grid's edge can land two notes on one
  `tick:note`; take notes outside the rows (non-drum clips) are not drawn
  until written; resizing is not clamped to the loop; the roll has its own
  text-field check for Delete instead of sharing `App.tsx`'s
  `inTextField()` (which does not skip `<select>`).
- (2026-10-10, piano-roll branch) the piano roll has no copy/paste,
  keyboard nudging, or scroll-to-notes; its 808 view still shows the step
  editor below it (with the voices' knobs).
- (2026-10-10, arrangement-edit branch) the arrangement has no box
  select or keyboard nudging; resizing acts on the grabbed placement only
  (not the selection); the header's clip pool is cut off when a track has
  more clips than fit in 128 px.
- (2026-10-11, arrangement-multi review) a group move or copy is captured
  at pointer-down; if another client moves or removes one of them during
  the drag, the `batch` stops at that request (it does not roll back), so
  some move and some do not. An atomic `batch` (or a `song.move` taking
  several placements) would fix it. The same holds for a move to another
  track: if its `song.place` fails (a full track), the new clip stays in
  that pool, selected (the batch stops before `clip.select`), and the
  placement where it was.
- (2026-10-11, #33 review) a piano roll that is mounted but draws nothing
  (its clip briefly missing) can still hold Delete and Escape; Delete
  right after double-clicking a placement removes the placement (the
  arrangement keeps the focus until the panel is clicked); the panel
  test clicks the roll's grid by page coordinates.
- (2026-10-10, arrangement-edit review) the UI copies protocol bounds by
  hand (`MAX_TICKS` = `MAX_SONG_TICKS` in `Arrangement.tsx`, `MAX_TICKS` =
  `MAX_CLIP_TICKS` in `PianoRoll.tsx`); export them through the generated
  bindings. The arrangement's hint line crowds its header at narrow widths
  (join the transport layout pass). Its e2e's negative checks (a drop on
  another lane, Delete with nothing selected) wait a fixed 100 ms.
- (2026-10-11, arrangement-loop branch) song loops are whole bars
  (`song.loop_start`/`song.loop_end` are integer bar parameters), so the
  brace ignores a beat or off snap. Clicking the brace off sets
  `song.loop` to 0 even if it was 1 (the whole song) before.
- (2026-10-11, #32 review) loop brace polish: the lanes' loop tint shows
  the committed range, not the drag preview (and only while `song.loop` =
  2); a brace dragged past the visible bars draws outside the grid until
  the view grows.
- (2026-10-11, arrangement-roll branch) the arrangement's piano roll panel
  and the editor's piano roll view can show the same clip at once, with
  the same `data-testid`s (e2e locators must scope to `arr-roll`), and
  each keeps its own note selection.
- (2026-10-11, #32 CI) the Electron e2e mouse drags use page coordinates
  and fail when the window is small: at 800x600 the arrangement editing
  test (#31) misses (the loop brace test was hardened for #32's CI). A
  harness option to run the suite at a small size would catch these.
- (2026-10-11, arrangement-loop branch) `ui/package-lock.json` lacks the
  `"license": "MIT"` that `ui/package.json` has, so any `npm install`
  adds it and leaves the tree dirty; commit the regenerated lockfile.
- (2026-10-11, #34 review) a selection dragged further against the song's
  start or end gets no distance, so the drag counts as a click and the
  selection shrinks to the grabbed placement; the multi-select e2e drags
  placements on one track only.
- (2026-10-11, arrangement-cross review) moving a placement to another
  track is five requests the UI composes (agents reach it only as a raw
  `4s batch`), and the batch makes the new clip the target's selected clip
  for a moment (a playing pattern-mode track can switch to it). A daemon
  `clip.copy { from, clip, instrument, select }` returning the new id,
  with a CLI command, would make it one request. A drop whose clip or
  track has just gone does nothing.
- (2026-10-11, arrangement-cross branch) only a placement dragged alone
  goes to another track (a selection stays on its tracks), and each move
  or copy there adds a clip to that pool, even if it already has the same
  notes; a drum clip's notes on a 303 play as pitches (and the reverse).

- (2026-10-12, clip launching) a clip length change while it is launched
  keeps its loop counted from when it started (`(tick - start) % length`),
  so shortening it can jump into the middle of the new loop; recording
  into it maps notes the same way, which stays consistent.
- (2026-10-12, clip launching) `song.back` with no instrument returns every
  track that has a launch, even one launched by someone else; a per-seat
  scope may be wanted once several performers launch at once.
- (2026-10-12, clip launching) a launch that is pending when its clip is
  deleted goes back at once (`delete_clip`); a pending launch of another
  clip on the same track is dropped too (the engine keeps one pending
  switch per slot).
- (2026-10-12, clip launching) undoing an edit by another user that
  deleted a launched clip restores the launch even if the track was
  launched elsewhere since: `launched:<id>` has no per-user conflict check
  beyond the doc's (`apply_clip_sets`).
- (2026-10-12, clip launching review) deleting a launched clip frees its
  engine clip-table entry at once, while the engine plays it until the
  `now` return lands on the next tick; a `clip.new` in the same batch that
  reuses the entry could sound for that tick on the deleted clip's track.
  Free the entry on `Feedback::Launched` (`delete_clip`).
- (2026-10-12, step view) the Block has no hardware control for launch
  mode or moving a pitched focus's rows (`controller.set_mode` only); map
  spare Block buttons or a knob page when the device is probed
  (`crates/daemon/src/controller.rs`, `BlockMap`).
- (2026-10-12, step view) `pattern.*` (drum and note step views) are kept
  for scripts and the journal; retire them for `step.*` once nothing uses
  them (`crates/daemon/src/core/clips.rs`, `crates/cli`).
- (2026-10-12, step view) the step view's pitch-row layout (pitched, not
  mono) has no instrument yet; it shows C1..C4 only, with no scrolling.

- (2026-10-12, #37 review) the launch quantize labels (none, 1 beat, 1 bar,
  2 bars, 4 bars) are spelled out in the CLI (`print_song`) and the UI
  (`Transport.tsx`); export them from the protocol with
  `LAUNCH_QUANTIZE_TICKS`, as for the record grids.

- (2026-10-12, step view review) every engine step builds a full
  `ControllerState` to compare with the last one sent
  (`refresh_controller`); cache the rows and length, or compare only what
  can change in a tick.

- (2026-10-12, #41 review) un-bypassing a delay clears both 2 s buffers in
  one callback (about 768 KB at 48 kHz): no allocation, but a CPU spike;
  clear only what the delay time can read, or over several blocks
  (`crates/engine/src/effect.rs`, `Delay::reset`).
- (2026-10-12, #41 review) undo's ownership blocking covers `instrument:`
  keys only (`crates/daemon/src/journal.rs`, `plan`): undoing a device's
  add removes it even if another user edited its parameters since.

- (2026-10-12, #42 review) a new effect settling at the engine's tempo
  (`Command::AddEffect`) only matters live: offline renders snap every
  effect at the render's tempo, so no render check can see it; a live check
  would need the audio output (or engine feedback of the delay time).

- (2026-10-12, modulators review) undo's ownership (`journal.rs`,
  `owner`) does not know `mod:` keys: undoing an instrument's add removes
  another user's routes to it without reporting them as skipped.
- (2026-10-12, modulators review) the LFO bank's four outputs are spelled
  out in `DeviceType::ports`, `modulator::LFOS`, and the UI's map buttons;
  derive the UI's from the registry's ports and share one constant.

- (2026-10-12, #43 review) routes to a removed target are pruned once at
  the end of a change; if the same undo/redo then adds a device in the
  same engine slot, the old route can touch it until the prune, which then
  writes the old base into the new parameter (`graph_changed`,
  `prune_routes`). Prune right after teardowns, or re-push the parameters.

- (2026-10-12, sampler) a pad keeps the path it was loaded from until the
  project is reloaded, even after a save copied it into the bundle (the
  undo doc must not change on save); if that original is deleted, an undo
  that reloads the pad fails (skipped). Point undo at the bundle copy, or
  keep decoded samples by content.

- (2026-10-12, automation lanes review) lanes: a lane whose engine
  commands did not fit the queue is marked unsent and resent only at the
  next edit or graph change (`sync_lanes`); until then it may play stale
  points. Resend unsent lanes when the queue drains.
- (2026-10-12, live values review) moving: `note_moved` scans the block's
  list on each write (up to ~192x192 a block when routes and lanes are
  full; bounded, no allocation); key it by route/lane slot if profiling
  shows it. If the feedback ring drops some `Moved` but not `MovedDone`,
  the daemon publishes a partial set for one period (markers flicker).
  The CLI e2e checks for `moving` wait a fixed 0.3 s; poll instead if CI
  gets flaky.
- (2026-10-12, automation lanes review) lanes, engine cost: every
  `SetParam` scans all clips' lanes to update bases, and `automate`'s
  let-go loop is quadratic in `MAX_AUTOMATED` and routes. Bounded and
  real-time safe, but worth a per-target "automated" count or bitset
  before dense CC input or more instruments.
- (2026-10-12, automation lanes) lanes: points are linear only (no curves
  or steps). The step views set points on their steps only (a lane's
  points between steps show as the value there, editable in the roll).
- (2026-10-13, #48 review) lanes: no e2e for a pass at `MAX_EVENTS` still
  writing its lanes; no Electron check for another client's edit during a
  lane-point drag.
  RFC 0010's play-start note says the target's smoother snaps; it is the
  whole strip or device (`snap_target`).
- (2026-10-12, knob recording) lanes: a knob moved before a take's first
  step is not recorded (no playhead yet, `record_move`); moves are on the
  1/16 grid; a recorded lane plays back over the knob while the take goes
  on recording the next pass (no "touch" mode that lets go while a knob is
  held). Moves on a track with nothing under the playhead are not
  recorded (no clip is made for them, unlike notes).
- (2026-10-13, e2e playhead waits) the knob-recording checks wait for the
  playhead (`at.py`) to place their moves, but still space moves and wait
  for a last move with short sleeps; if one gets flaky, wait for the
  playhead there too.
- (2026-10-12, knob recording review) unwritten knob moves have no
  preview (notes have `take_notes`), so a take's automation
  shows up only when its pass is written.
- (2026-10-12, knob recording review) only requests record knob moves
  (`acting` is unset otherwise): pitch bend, which is not a request, never
  reaches a lane (it is not a parameter today).
- (2026-10-12, knob recording review) hardware CCs are handled as the
  host user, so a remote user's take never records moves made on a
  hardware controller, even one driving their seat. Resolve the acting
  user from the seat the device plays in.
- (2026-10-12, #46 review) moving: a report from before a graph change can
  land on the slot's new occupant for one meter period (tag reports with
  a graph generation).

- (2026-10-17, sample sources) decoding a long file (and hashing it the
  first time) runs on the core thread under the core lock, so everything
  waits for it, live MIDI and controllers included (a few hundred ms for a
  song, more for the 20-minute limit). Decode on a worker and answer when
  done.
- (2026-10-17, sample editor) a finished audition stays in the engine
  until the next `sample.play`/`sample.stop` (up to ~23 MB for a 60 s
  region); stop it once its length has passed. There is no event for the
  audition, so another client's playhead runs on after it is cut off.
- (2026-10-17, #53 review) uploads: ids are chosen by clients and shared,
  so a client sending offset 0 with another's id restarts that upload.
  Scope them to the connection.
- (2026-10-17, #53 review) sources: decoding a 20-minute source holds the
  decoded channels, their resampled copies, and the interleaved buffer at
  once (about 3x its 460 MB), and the cache keeps the newest source even
  past its budget. Free as it goes, or refuse what cannot fit. A file
  rewritten in place with the same size within the filesystem's mtime
  resolution is taken for the old one (`by_path`).
- (2026-10-17, sample sources) `4s sampler load` / `4s sample upload`
  encode every chunk of a file before sending the first (about 1.3x the
  file in memory); stream them one at a time.
- (2026-10-17, sample sources) saving a pad's new cut under a fresh name
  (never over a file an undo could load) leaves older cuts that nothing
  uses in the bundle's `samples/`; prune unreferenced files after a save.
- (2026-10-17, sample sources) files sent to the engine host (uploads,
  and `4s sample info|peaks` of a file on the CLI's machine) stay in
  `<data dir>/samples/` whether or not a pad uses them; nothing cleans
  them up.

## Mismatches

- (2026-10-10, recording branch review) RFC 0008 says live-note ticks are
  "counted in the unswung tick grid"; `heard_tick` follows the swung clock
  (each swung step's ticks evenly spaced). Fix the RFC wording.
- (2026-10-09, #24/#25 follow-up) RFC 0007's main "Migration" section
  predates the v3/v4 split (still says v3/protocol 3 and clip swapping); the
  implementation notes override it.
- (2026-10-09, #25 review) the daemon's fallback host user is now `local`
  (was `me`); check `docs/journal.md` and the seats docs, which talk about
  the host user.
- (2026-10-10, arrangement branch) with `USER` unset (a CI container), the
  daemon's host seat is `local` but Electron's user is
  `os.userInfo().username` (`root`): no seat matches, the seat chooser
  covers the app, and nearly every Electron e2e times out. Have both use
  the same fallback, or set `FOURS_USER` in the harness.
- (2026-11-23, sampler long files) the UI's 60 s pad limit
  (`MAX_REGION` in `SampleEditor.tsx`) copies the daemon's
  `sources::MAX_REGION_SECONDS`; put it in `crates/protocol` and
  `generated/limits.ts` so they cannot drift.
- (2026-11-23, sample editor) typing a start past the selection's end
  swaps the two (the selection is kept sorted), so typing 70 then 70.3
  into a 0..60 selection gives 60..70.3. Keep the length or move the end
  along instead.
- (2026-11-23, sample analysis) neural extras, left out of the classic
  DSP in `crates/daemon/src/analysis.rs`: a beat and downbeat tracker
  (Beat This!) for swung, live or odd-meter music where autocorrelation
  plus dynamic programming drifts, and stem separation (Demucs) to cut
  drums out from under a full mix. Both are large models: decide where they
  run (engine host, a sidecar) and their licenses first.
- (2026-11-23, sample analysis) the meter is only what `beats_per_bar`
  says (default 4); a 3/4 or 6/8 song gets 4-beat bars. Guess it from the
  beat-level self-similarity, or let the UI and assistant ask.
- (2026-11-23, sample analysis) a song is decoded under the core lock the
  first time it is analyzed (as for `sample.info`/`peaks`; the analysis
  itself runs off it). A first analysis of a long FLAC holds the lock for
  the decode, about a second for 6 minutes. Decode off the lock too.
- (2026-11-23, sample analysis) the bar phase (which beat is "1") comes
  from kick flux plus where the band balance changes; a song that keeps
  its kick on 1 and 3 and never changes parts on a bar line can come out
  two beats off. A "shift the grid by a beat" option on `cut_sample` and
  `sample.analyze` would let the user correct it. Also, bar lines are
  every Nth tracked beat, and the tracker allows a gap of up to two
  periods: a beat it drops or adds mid-song shifts every later bar line
  by a beat. Fill gaps over 1.5 periods before stepping, or re-anchor bars
  to the nearest tracked beat on a `first_downbeat + k * bar` grid.
- (2026-11-23, sample analysis review) the assistant's `padFile` checks a
  pad's `origin` with `sample.info` on every analyze and cut (a decode
  under the lock the first time); cache it per path for the chat. And
  consider limiting `origin` paths the assistant reads to the data dir or
  to sources already in the cache (files the user opened).

## Process
