# RFC 0015: Preview mode

- Status: accepted
- Author: Sam (dreel), drafted with Claude
- Created: 2026-12-05
- Discussion: the `preview-rfc` PR; design agreed in the project thread
  (Sam, 2026-12-06: notes stay live, send has no review step, no partial
  send for now)

## Summary

A player can enter **preview mode**. While it is on, their edits apply
where they are, so they hear and see them, but nobody else gets them:
the edits are **held**. Everything else keeps flowing. The others' edits
still arrive, live notes and performance are still shared, and the
transport stays the jam's. When the player is happy, **send** delivers
every held edit at once, as one change and one undo step. **Cancel**
drops them and puts back what everyone else has. Preview works in a jam
(on a bridge or on the authority) and solo, where it is a try-it-and-A/B
mode.

## Motivation

In a jam, every edit reaches the band about one network delay later
(RFC 0014). That is what you want while playing, but not while reworking
a pattern or sweeping a filter until it sounds right. Today the band
hears every intermediate step, and the only way to try something
privately is to leave the jam.

Solo, there is no way to try a batch of changes and then take or drop
them as a whole. Undo walks back one step at a time, and it cannot hold
two versions to compare.

## Design

### The model

Preview builds on the split phase 4 introduced on bridges: the
**shared** state is what the authority has ordered, and what a replica
**shows** is the shared state with its own uncommitted edits on top.
Phase 4's overlay is a queue of edits in flight that drains as the
authority answers. Preview adds a second overlay, the **held** overlay,
that does not drain: nothing in it is sent until the player sends it.

While preview is on, a daemon keeps, for every key the player has edited:

- `held[key]`: the value the player gave it. This is what is shown and
  heard here.
- `base[key]`: the shared value underneath it. On a bridge this is the
  key's confirmed value; on an authority it is kept from the journal.
- `conflict[key]`: set when the shared value under a held key changes
  after the key was first held. It records who changed it, and to what.

Keys are the state keys of the undo doc, the same keys ops and undo use.
A preview holds only keys of things that already exist: parameters
(`param:`), clip and pattern contents (`event:`), automation lanes
(`lane:`), and an existing clip's length and name (`clip:`). So a
held edit is whatever its request changed, however it was made: a
request, a knob drag, a Block press, or a mapped CC.

Preview is a mode of the daemon. Every client of that daemon (the app,
the CLI, the daemon's MIDI devices) previews together. Clients of other
daemons are not affected. On an authority, only edits from the
authority's own clients are held. Edits that bridges send in (`bridge:`
clients, and moves played on bridges) are shared as always.

### What is held, what stays live, what is refused

| While previewing | Requests |
|---|---|
| **Held** (applied here, not sent) | `param.set` (but not the tempo); `pattern.*` edits; `step.set`; `clip.set`, `clip.add`, `clip.remove`, `clip.update`, `clip.length`, `clip.clear`, `clip.quantize`, `clip.rename`, `clip.lane.set`, `clip.lane.remove`; a `perf.event` that moves a knob; the edits that MIDI input, the Block, and `controller.press`/`controller.knob` make |
| **Live** (as without preview) | reads and renders; notes and other performance (`voice.*`, note `perf.event`s); `clip.launch`, `song.back`, and launches made from the Block; `clip.select` (which clip the editors edit: navigation, kept with launching rather than held, so the selection shown is the shared one); the transport and the tempo; seat focus and pages; MIDI connections; `project.save` (which writes the shared state, without the held edits) |
| **Refused** ("send or cancel the preview first") | anything that adds or removes something (instruments, channels, devices, clips, placements, modulation routes, sampler pads); seat bindings and CC maps; project load, new and import; recording; undo and redo; joining a jam |

Structural edits are refused rather than held. Holding one would mean
allocating an id (an instrument, clip, or device) that the authority has
not ordered. By the time it is sent, someone else may have taken that
id, and two different things would merge under one key. Edits of things
that already exist have stable keys, so they can be held and sent by
key. A later phase can hold structural edits by allocating ids at send
time; see Open questions.

Undo and redo are refused in preview to keep one rule simple: the undo
history only holds what was sent. To take back a held edit, set it
again or cancel. Undoing held edits one by one is a possible follow-up.

### Others' edits during preview

Shared changes keep arriving: ops on a bridge, and on an authority the
bridges' requests, their knob moves, and their undos. For a key nobody
holds, nothing changes: it shows as it does today. For a held key:

- the shared value goes into `base[key]`, and the shown value stays the
  player's: it never flips under them;
- the key is flagged as conflicted. `preview.status` lists it with who
  changed it and the shared value now, the app marks the control, and
  the banner counts conflicts.

On an authority, the journal entry and the op for that change are in
shared terms: they go from the old `base` to the new value. An undo of
that change by the other player therefore restores the shared value, not
the held one. A bridge's state hash already covers the confirmed values,
not what it shows, so a bridge in preview agrees with its authority.

An authority in preview shows and plays the held values, so every path
that leaves it, or that records the project, uses the shared state
instead: held keys are replaced by their `base` values (or, for a
project file, the base values are put back while it is written and the
held ones after). Those paths are:

- the ops it sends (`replica_op`), including a knob gesture's ops held
  back until the gesture ends;
- the hashes it sends and reports (`replica_hash`, `replica.status`);
- the state it starts replicating from;
- snapshots for bridges that join or resync (their project and hash);
- `project.save`, and the base of each journal segment that
  `journal export` and replay start from;
- the `changes` of journal entries and undo steps, as above.

Bridges take nothing else from an authority's events: they follow only
`replica_op`, `replica_hash`, and performance events. So the authority's
own `param_changed` and similar events, which do carry held values, stay
with its own clients.

### Send

`preview.commit` (`4s preview send`) sends every held key's value as one
request, `preview.apply {sets}`. There is no review step, as Sam asked.
At the authority, `preview.apply` sets the keys the same way undo does
(`apply_sets`), with two guards that make it all or nothing. Before
setting anything, it refuses a key that is not one a preview holds, and
a `clip:` key whose clip no longer exists (setting one would create the
clip again). After setting, any key `apply_sets` skipped (because what
it belongs to is gone) makes it put back the keys it did set and refuse. It is one journal entry, one undo step for the sender
(labelled "preview (N changes)"), and one op to every bridge.

- **Last writer wins**, key by key. A held value replaces whatever the
  shared value is when the send arrives, conflicted or not. That is the
  rest of RFC 0014's rule, and the conflict flags are there so the player
  sends knowingly.
- **All or nothing.** If any key cannot be applied because what it
  belongs to was removed meanwhile (an instrument, device, or clip), the
  authority applies none of it. It
  refuses the send and names the keys. The preview stays on, unchanged,
  so the player can cancel or edit and send again. This is more
  predictable than dropping some keys, and partial sends are out of
  scope for now.
- On a bridge, `preview.commit` is forwarded: it is answered once the
  op is applied here, and only then does preview end. Every held key
  then shows its shared value, which is the sent one unless someone
  changed it again right after.
- On an authority, the shared values are put back silently, the
  request runs as the player, and preview ends. If it is refused, the
  held values go back on.
- With nothing held, send just ends preview.

### Cancel

`preview.cancel` (`4s preview cancel`) shows every held key's shared
value again (`base`), and preview ends. Nothing is sent or journaled:
the held edits were never in the shared state.

### Diagrams

A bridge player (Bob) previews while Alice keeps editing on the
authority, then sends:

```mermaid
sequenceDiagram
    participant Bob as Bob's app
    participant B as Bob's bridge
    participant A as Authority
    participant C as Cat's bridge
    Bob->>B: preview.begin
    Bob->>B: param.set bass.cutoff 0.8
    Note over B: held[cutoff]=0.8, base[cutoff]=0.5<br/>Bob hears 0.8; nothing sent
    Note over A,C: still 0.5
    A->>A: Alice: param.set bass.cutoff 0.3
    A->>B: op: cutoff 0.5 -> 0.3
    A->>C: op: cutoff 0.5 -> 0.3
    Note over B: base[cutoff]=0.3, shown stays 0.8<br/>conflict: cutoff (alice, 0.3)
    B-->>Bob: preview event: 1 conflict (knob marked)
    Bob->>B: preview.commit
    B->>A: replica.submit preview.apply {cutoff: 0.8, ...}
    A->>A: apply all keys: one journal entry, one undo step (bob)
    A->>B: op: cutoff 0.3 -> 0.8, ...
    A->>C: op: cutoff 0.3 -> 0.8, ...
    B-->>Bob: answered; preview ends (shows the shared 0.8)
```

Cancel:

```mermaid
sequenceDiagram
    participant Bob as Bob's app
    participant B as Bob's bridge
    participant A as Authority
    Bob->>B: preview.begin
    Bob->>B: step.set kick 5 on
    Note over B: held[event:...]=on, base=absent<br/>Bob hears it; nothing sent
    A->>B: ops for others' edits (unheld keys show as usual)
    Bob->>B: preview.cancel
    Note over B: every held key shows base again<br/>nothing sent, nothing journaled
    B-->>Bob: preview event: off
```

### RPC, CLI, UI

| RPC | CLI | What |
|---|---|---|
| `preview.begin` | `4s preview on` | Enter preview mode (refused if it is already on, or while joining). |
| `preview.status` | `4s preview` / `4s preview status` | `{active, since, user, held: [key], conflicts: [{key, by, value}]}`. |
| `preview.commit` | `4s preview send` | Send every held edit as one `preview.apply`, then end preview. |
| `preview.cancel` | `4s preview cancel` | Drop the held edits and end preview. |
| `preview.apply` | `4s preview apply '<sets json>'` | Set state keys as one change and one undo step, all or nothing. It is what a send becomes (and what the journal records); clients rarely call it. |

An event, `preview {info}`, carries the same `PreviewInfo` whenever it
changes: on begin, on each held edit, on a conflict, and on send or
cancel.

The app shows a banner across the top while preview is on ("Preview:
your edits are not sent", with the number of held edits and conflicts)
and **Send** and **Cancel** buttons. A control whose key is held shows a
held mark, and one that is conflicted shows a conflict mark with a title
naming who changed it and to what. As built, these marks are on
parameter knobs only; see "As built". A **Preview** toggle in the header
enters the mode. The assistant can call the same RPCs as any client.

### As built

`crates/daemon/src/core/preview.rs`, with hooks in `core.rs` (`handle`,
`handle_as`, `journaled`, `history_step`, `project_save`, the journal
segment base), `core/replica.rs` (the authority's ops, hashes, start and
snapshots use `shared_doc`; a bridge's `held_keys` adds the preview's to
its edits in flight, for its hash, its ops, and settling), `core/perf.rs`
(a held move is not played to the others; another player's move of a
held key leaves it alone), and `server.rs` (the route, and a bridge's
send).

- The route is decided once per request (`preview_route`): in the server
  before a bridge's own routing, and in `Core::handle` for what reaches
  the core directly (MIDI from this machine's devices). A held edit runs
  here (`preview_edit`) with nothing journaled or sent. What it changed
  is held by key. Changes to keys a preview does not hold, a launch from a
  Block press, say, are put back and run as without preview.
- In the app, held and conflicted marks are on parameter knobs
  (`data-held`, `data-conflicted`). Steps, notes, and faders show only
  in the banner's counts for now.
- An authority in preview runs every other request that may change
  state on the shared state: the held keys show their shared values
  while it runs (`preview_shared_in` / `preview_shared_out`), so a
  bridge's step toggle, quantize, or relative knob move acts on what
  everyone else sees, not on the held values.
- A bridge that gets a new snapshot (a resync) re-flags its conflicts
  against it and shows the held values again. A preview is not kept
  across a daemon restart.
- A new, loaded, or imported project, here or at the authority, ends a
  preview with nothing put back or sent: what was held belonged to the
  old project. A bridge sees it as a resync op, or, when its link was
  down meanwhile, as a snapshot of another project: each snapshot says
  how many times the authority's project was replaced
  (`ReplicaSnapshot.generation`), and one from another epoch (a
  restarted authority) counts as another project too.
- On a bridge, the server decides a request's preview route and, for a
  held edit, makes it under one lock. A send whose forward fails says it
  may still have reached the authority.
- A held `clip:` key whose clip someone else removed is flagged as a
  conflict and not made again here (on an authority or a bridge);
  sending it is refused.
- `preview.cancel` is refused while a bridge's send is on its way.
- The in-app assistant may read a preview (`preview.status`) but not
  start, send, or cancel one (`ui/assistant/schema.cjs`).
- Known limit: an authority in preview writes the held keys' shared
  values to its engine and back around each other player's change (and
  a save or a snapshot), which can be heard as a short blip in live
  play. The backlog has it and the other leftovers.
- A send refused at the authority keeps the preview. While a bridge's
  send is on its way, new edits are refused rather than held, because
  they would be dropped when it ends.
- Tests: `scripts/e2e-preview.sh` (49 checks, solo and in a jam) and
  `ui/e2e/preview.spec.ts` (`ui/test-results/preview.png` shows the
  banner with a conflicted knob).

## Impact on the principles

- **Agent-drivable / API parity**: every action is an RPC with a CLI
  command (`4s preview on|status|send|cancel|apply`), and the UI only
  calls those RPCs. `preview.status` and the event let an agent see what
  is held and what conflicts.
- **Multiplayer / network transparency**: held edits never leave the
  daemon. Shared state, hashes, ops, and snapshots stay exactly what the
  authority ordered, so the others are unaffected and the jam keeps
  agreeing. A send is an ordinary bridged request, ordered by the
  authority like any other.
- **Real-time safety**: no change. Held edits reach the engine the same
  way any edit does. A send or cancel applies its keys through
  `apply_sets` off the audio thread.
- **Validation**: e2e scripts drive it solo and in a jam through the CLI
  and check renders, hashes, journals, and undo. An Electron test drives
  the banner and its buttons.
- **Modularity**: preview works on state keys, so new instruments,
  devices, and parameters are held with no extra code.

## Alternatives

- **A private copy of the project** (fork, edit, merge back): this needs
  a real merge, and the copy stops hearing the band.
- **Holding requests instead of keys**: replaying them at send time
  against a state that has moved on can change their meaning (a toggle,
  an added note). Keys are what the player saw.
- **A review step on send** (keep or drop each conflicted key): Sam
  chose to just send, or cancel.
- **Holding notes too** (a private "cue" for your own ears): Sam chose to
  keep notes live. This could come later.
- **Holding structural edits with ids allocated at send time**:
  deferred; see Open questions.

## Migration and compatibility

`PROTOCOL_VERSION` goes up: there are new methods and a new event, and
`preview.apply` has to be understood by an authority that a bridge sends
it to. Neither the project format nor saved projects change, since a save
in preview writes the shared state. Daemons not in preview behave as
before.

## Validation plan

- `scripts/e2e-preview.sh` covers both settings. Solo: held edits change a render here; a
  send is one journal entry and one undo step, and undo takes all of it
  back; cancel restores the render bit for bit; structural edits and
  undo are refused while previewing; a save in preview writes the shared
  state.
- In a jam (the same authority, now with two bridges on simulated
  links):
  - Edits held on a bridge are invisible to the others (their state and
    renders do not change) but audible in its own render.
  - Others' edits still arrive, and one on a held key is flagged as a
    conflict (`4s preview status`) while the held value is kept.
  - A send is one op and one undo step everywhere, and the sent values
    win.
  - Cancel restores the shared state.
  - Notes played during preview still reach the others.
  - Hashes agree throughout.
  - A send whose target was removed meanwhile is refused as a whole,
    with the preview kept.
  - An authority in preview holds its own edits while the bridges'
    edits apply, and a bridge joining it gets the shared state.
- `ui/e2e/preview.spec.ts`: Preview on shows the banner. A knob drag
  shows a held mark. Send and Cancel do what they say, and the banner
  goes away.

## Open questions

- Holding structural edits (adding an instrument or a clip) by
  allocating ids when the preview is sent.
- Undoing held edits one at a time inside preview.
- A private "cue" for notes played during preview.
- Partial sends (choosing which held edits to send).
