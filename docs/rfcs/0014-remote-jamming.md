# RFC 0014: Remote jamming with replicated daemons

- Status: accepted
- Author: Sam (dreel), drafted with Claude
- Created: 2026-12-05
- Revised: 2026-12-05 (Sam: local daemon is the authority by default;
  interval mode, track claims or locks, and NAT traversal deferred)
- Discussion: the `jam-rfc` PR

## Summary

Let several people play one 4S project together over the internet. Every
`4sd` becomes a **replica** of the session's state, and one replica is the
**authority**: it orders every edit and settles conflicts. A replica on a
player's laptop is a **bridge**. It applies that player's edits at once
(optimistically) and renders the audio locally, so you hear your own
playing with no network delay; it reconciles when the authority's answer
comes back. Sequenced material plays identically on every replica because
every replica has the same state and the same clock, so only edits and live
performance events cross the network, never audio. Live notes are
timestamped and played on other replicas a fixed delay later, tens of
milliseconds within a region. Every daemon is its own authority by default,
which is today's solo setup; joining someone else's authority (another
player's laptop, or a headless one in the cloud) turns it into a bridge.

This would replace the planned audio-less bridge in [topology.md](../topology.md),
which forwards everything upstream and so can only play sound at the
engine.

## Motivation

[topology.md](../topology.md) already promises remote and collaborative
setups, but the design there has one engine that renders all audio and thin
bridges that only proxy RPCs and MIDI. That works for one person driving a
remote engine from the same room as its speakers. It does not work for a
jam: a player in another city has no audio unless the engine streams it to
them, and then their own keypresses take a full round trip (bridge to
engine, render, stream back) before they hear them. Above roughly 20 to 30
ms that feels broken to a performer, and it is more than that between most
cities.

Rendering locally fixes the player's own latency, but only if every replica
agrees on the state, the clock, and what the DSP does with them. The
pieces that make this possible mostly exist: the journal already records
each edit as `{method, params, changes}` keyed by stable state keys, undo is
per user and already skips keys someone else changed (RFC 0006), seats keep
each player's focus and bindings (RFC 0007), and the engine is a pure
function of its parameters and commands apart from a few places listed
under [Determinism](#determinism). Without this RFC, "collaboration"
means taking turns on one machine.

## Design

### Roles and terms

| Term | What it is |
|------|------------|
| **Client** | The UI, the CLI, the assistant, an agent. Unchanged: talks JSON-RPC to one daemon. |
| **Replica** | Any `4sd` in a session. Holds the full project state, runs the sequencer clock, and renders audio if it has an audio device (`--no-audio` makes it headless). |
| **Authority** | The one replica that orders edits, allocates ids, and settles conflicts. Its journal is the session's history. May be headless (in the cloud). |
| **Bridge** | A replica that follows an authority. Owns its local MIDI gear, serves local clients, applies their edits optimistically, and plays everyone's events locally. |

**Default: your own daemon is the authority.** A daemon starts as an
authority, exactly as today, and other players can join it. It becomes a
bridge only when you choose to join another authority (`4s jam join
<url>`): another player's laptop or a headless authority in the cloud.
`4s jam leave` makes it an authority again, keeping the state it had (a
local copy of the jam to carry on with or save). The player whose daemon is
the authority hears and sees everything with no network delay and never
has an edit rolled back; the others go through their bridges.

`Role::Engine` becomes `Role::Authority`, and the unused `Role::Bridge`
gets its meaning here. Audio is orthogonal to role. A solo daemon is an
authority with audio, exactly as today.

### Topologies

Solo, or one person driving a remote engine directly (an agent on a
headless authority, or debugging with `--host`):

```mermaid
flowchart LR
  subgraph laptop["Laptop"]
    UI[UI] --> A
    CLI[CLI] --> A
    MIDI[Akai / Block] --> A
    A["4sd authority<br/>state + clock + audio"] --> OUT((speakers))
  end
```

```mermaid
flowchart LR
  UI[UI / CLI / agent] -- "JSON-RPC over WAN<br/>no local audio" --> A["4sd authority<br/>(cloud, --no-audio)"]
```

A jam, default setup: Alice's daemon stays the authority, and Bob joins
it, which makes his daemon a bridge.

```mermaid
flowchart LR
  subgraph alice["Alice's laptop (hosting)"]
    UIa[UI / CLI] --> Aa
    Ma[Akai] --> Aa
    Aa["4sd authority<br/>orders edits, settles conflicts<br/>replica + audio"] --> Sa((speakers))
  end
  subgraph bob["Bob's laptop (joined)"]
    UIb[UI / CLI] --> Bb
    Mb[Block] --> Bb
    Bb["4sd bridge<br/>replica + audio"] --> Sb((speakers))
  end
  Bb <-- "ops, perf events,<br/>clock pings, blobs" --> Aa
```

Or everyone joins a headless authority in the cloud, which keeps the paths
even when no player is in the middle:

```mermaid
flowchart LR
  subgraph alice["Alice's laptop"]
    UIa[UI / CLI] --> Ba
    Ma[Akai] --> Ba
    Ba["4sd bridge<br/>replica + audio"] --> Sa((speakers))
  end
  subgraph bob["Bob's laptop"]
    UIb[UI / CLI] --> Bb
    Mb[Block] --> Bb
    Bb["4sd bridge<br/>replica + audio"] --> Sb((speakers))
  end
  subgraph cloud["Cloud"]
    AS["4sd authority (--no-audio)<br/>orders edits, settles conflicts"]
  end
  Ba <-- "ops, perf events,<br/>clock pings, blobs" --> AS
  Bb <-- "ops, perf events,<br/>clock pings, blobs" --> AS
```

Hub and spoke stays: bridges only talk to the authority, so there is one
order of edits and no merging between peers. Clients still talk only to
their local daemon, so the UI is identical in every setup.

### What crosses the network

Three kinds of traffic, each with its own rules:

1. **Ops**: edits to project state (params, steps, clip notes, devices,
   seats, the song, transport). Ordered by the authority, journaled,
   replicated to every bridge. Optimistic on the bridge where safe.
2. **Performance events**: live notes, pad hits, and knob moves while
   performing. Timestamped at their source in session time and played on
   every other replica at `timestamp + playout delay`. They do not
   conflict (two people's notes simply both sound), so they are never
   rolled back.
3. **Session plumbing**: clock pings, snapshots and state hashes,
   sample blobs, presence (who is connected, their latency).

Audio never crosses the network, except for the optional listener stream
in [Open questions](#open-questions).

### Clock and session time

The authority's clock defines **session time**, in seconds since the
session's epoch. Each bridge estimates its offset to it with an NTP-style
exchange (`clock.ping`: bridge send time, authority receive and send
times, bridge receive time), every second at first and then every few
seconds, keeping the estimate from the lowest-RTT samples of the last
minute. Expected error is under 1 ms on a stable link.

Musical time is a function of session time: the transport's start time,
start beat, and tempo map are replicated state, so every replica computes
the same beat for the same session time. Each replica's sequencer runs off
its own audio device clock (it must, to stay glitch-free), and audio
clocks differ by tens of ppm. A bridge therefore runs a phase-locked loop:
it compares its beat position against the beat session time implies and
trims its effective sample rate by at most 0.05% (inaudible) until the
error is back under one millisecond. A jump larger than 50 ms (a laptop
waking from sleep) relocates instead of slewing.

Transport changes are scheduled, not immediate: `transport.play` from any
player is stamped by the authority to start on the next bar boundary at
least `D` in the future, so every replica starts on the same downbeat.
Tempo changes take effect on the next bar the same way.

### Timestamped playout

Every live event is stamped at its source with the session time it was
played (the bridge reads MIDI timestamps from the driver and converts) and
travels as `perf.event {t, user, seat, device, kind, data}`. The source
replica plays it immediately. Every other replica schedules it for
`t + D`, where `D` is the playout delay, and renders it at that exact
sample (see [sample-accurate commands](#determinism)). An event that
arrives after `t + D` is played immediately and counted as late; the
presence panel shows each peer's late rate so `D` can be tuned.

```mermaid
sequenceDiagram
  autonumber
  participant A as Alice's bridge
  participant AS as Authority
  participant B as Bob's bridge
  Note over A: Alice hits C3 at t = 10.000
  A->>A: play now (Alice hears it at once)
  A->>AS: perf.event {t: 10.000, note C3}
  Note over AS: arrives t ≈ 10.018
  AS->>AS: schedule at t + D = 10.040 (if it renders audio)
  AS->>B: relay
  Note over B: arrives t ≈ 10.031
  B->>B: schedule at t + D = 10.040
  Note over B: Bob hears C3 at 10.040, 40 ms after Alice played it
```

The same timeline as a chart, with `D` = 40 ms:

```mermaid
gantt
  title Playout with D = 40 ms (times in ms after Alice plays)
  dateFormat x
  axisFormat %L ms
  section Alice
  plays and hears C3          :milestone, 0, 0
  section Network
  Alice to authority (18 ms)  :0, 18
  authority to Bob (13 ms)    :18, 31
  jitter margin               :31, 40
  section Bob
  hears C3                    :milestone, 40, 40
```

`D` is set per session (`jam.delay`), default 40 ms, from the measured
worst one-way path plus a jitter margin. Each player hears the others `D`
late relative to their own beat. That is fine for most parts at regional
distances and is how it feels to play in a big room. Sequenced clips are
not delayed: they are state, so they play in sync everywhere. `D` replaces
RFC 0007's per-bridge remote-input delay (`4sd --input-latency`, default
20 ms), which was the same idea for a bridge with no audio.

Recording uses the source timestamp, never the playout time, so a take
lands where its player played it, on every replica (this extends RFC
0008's output-latency placement to network time). As today, notes and
lane points are written into the clip while the take runs: on a bridge
each is an op (optimistic on the recording bridge), so the other players
see the take appear as it is played.

Knob moves while performing are both: the source replica applies them at
once, they travel as timestamped `perf.event`s so other replicas apply them
at `t + D` as automation would, and the gesture's final value becomes one
op so the state converges. Ops still apply to the confirmed state in
`seq` order as soon as they arrive (so state hashes always agree), but
until the gesture's last `perf.event` has played (`t_last + D`), what a
remote replica plays and shows for that key follows the delayed events,
so a control never jumps to the final value and then steps back through
the gesture. On the source
bridge the gesture's ops are ordinary pending ops, so an early
confirmation never pulls the knob back while later moves are pending (rule
3 under [Optimistic edits](#optimistic-edits-and-reconciliation)). Held notes belong to `(user, device)`: when the
authority loses a bridge, it emits note-offs for that bridge's held notes
stamped at the moment it noticed, to every replica.

### Latency realities

Light in fiber covers about 200 km per millisecond, and real routes are
longer than straight lines; add each player's audio buffer (3 to 10 ms) and
some jitter. Rough one-way figures:

| Distance | Typical one-way | Playable? |
|----------|-----------------|------|
| Same building / LAN | under 2 ms | yes, D = 10 to 20 ms |
| Same city | 3 to 10 ms | yes, D = 20 to 30 ms |
| Region (up to ~1,500 km) | 10 to 30 ms | yes, D = 30 to 60 ms |
| Across a continent | 35 to 60 ms | slow or sparse parts only |
| Intercontinental | 70 to 150 ms | not for tight playing; needs interval mode (deferred) |

Players can tolerate roughly 20 to 30 ms of delay between each other
before tight rhythmic playing suffers (this is the range networked-music
studies keep finding). `D` covers the worst path through the authority,
so with the default (the host's laptop as authority) it is the host's link
to the farthest player; between two players that is just the link between
them. With three or more spread out, a cloud authority in a central region
keeps paths even.

### Replicated state

**Join.** A bridge connects with `session.hello {role: "bridge"}` and calls
`replica.join`, which returns a **snapshot**: the project document (as
saved, with sample references as hashes), the journal sequence number it
reflects, the transport and tempo map, held notes, seats, and peers. The
bridge loads it as it would a project and then follows the op stream from
that sequence number. Delay tails and voices in flight are not part of the
snapshot; a late joiner starts hearing from the join point.

**Op stream.** The authority executes each op as today and journals it.
The journal entry already says exactly what changed: `changes: [{key,
before, after}]`. That entry (plus the client op id below) is what
replicas receive as `replica.op`. Bridges apply the `changes` by key; they
do not re-execute the method. This keeps replicas in lockstep with the
authority even where executing a method depends on hidden state (id
allocation, "next free channel") and makes replay and replication the same
code path.

**Drift detection.** Every few seconds the authority publishes
`replica.hash {seq, hash}` over the canonical state. Bridges compare it
with the hash of their confirmed state at that `seq`, never including
their pending overlay: a bridge that has not reached that `seq` yet keeps
the hash until it does, and one already past it ignores it. A bridge that
disagrees at the same `seq` logs it (with `4s journal export` material for
a bug report) and re-snapshots. A mismatch is always a bug; this turns it
into a visible, reproducible one instead of a silent divergence.

**Reconnect.** A bridge that drops reconnects and asks for ops since its
last confirmed `seq`; the authority keeps enough journal in memory to
serve that, and falls back to a snapshot when it doesn't. Pending ops are
resent with their original op ids, which the authority deduplicates.

### Optimistic edits and reconciliation

A bridge keeps two layers: the **confirmed** state (everything the
authority has sent) and a **pending overlay**: the local player's
unconfirmed ops, in the order they were made, each with its predicted
changes. What the bridge plays and its UI shows is confirmed state with the
pending ops applied on top, oldest first.

Rules:

1. A local op is executed against the displayed state to predict its
   `changes`. The predicted `after` values go into the overlay under a
   fresh op id, and the op is sent upstream with that id. The player hears
   and sees it now.
2. A remote `replica.op` is applied to the confirmed state. If it touches
   a key in the overlay, the overlay keeps winning locally for now: the
   authority has not ordered our op yet, so ours may still come after it.
3. When our own op comes back confirmed, that op leaves the overlay. The
   confirmed state already holds the authority's result. A key stays
   overlaid while a later pending op still touches it (a knob gesture or
   quick toggles leave several ops on one key in flight), so confirming an
   early one never flickers back to an older value. If the result matches
   the prediction (the usual case) nothing audible happens.
4. If the authority rejects the op, or its `changes` differ from the
   prediction, the op leaves the overlay all the same and the bridge now
   shows the authority's values (under any later pending ops): that is the
   rollback. The UI flashes the
   control, and the journal entry says who won.

Because the authority applies ops in arrival order and the overlay holds
only until our op is ordered, every bridge ends with the authority's
result. That is the convergence argument; the hash check catches anything
that escapes it.

Edits that touch different keys never conflict, which is the common case
in a jam (different tracks, different seats).

```mermaid
sequenceDiagram
  autonumber
  participant UI as Alice's UI
  participant A as Alice's bridge
  participant AS as Authority
  participant B as Bob's bridge
  UI->>A: param.set bass.cutoff 0.7
  A->>A: predict changes, put in overlay (op a17)
  Note over A: Alice hears the new cutoff now
  A-->>UI: ok (state: 0.7, pending)
  A->>AS: op a17: param.set bass.cutoff 0.7
  AS->>AS: execute, journal seq 412
  AS->>A: replica.op seq 412 (op a17, changes)
  AS->>B: replica.op seq 412
  A->>A: confirm: drop a17 from overlay
  B->>B: apply changes: Bob hears 0.7
```

A conflict: Alice and Bob set the same step at nearly the same time. The
authority receives Bob's first, so Alice's is ordered last and wins
everywhere, including on Bob's bridge, which briefly showed its own value.

```mermaid
sequenceDiagram
  autonumber
  participant A as Alice's bridge
  participant AS as Authority
  participant B as Bob's bridge
  A->>A: overlay: step drums.kick.3 = on (a18)
  B->>B: overlay: step drums.kick.3 = off (b9)
  B->>AS: op b9
  A->>AS: op a18
  AS->>AS: seq 413 = b9 (off)
  AS->>AS: seq 414 = a18 (on)
  AS->>A: seq 413 (b9: off)
  Note over A: key is in Alice's overlay: keep showing on
  AS->>B: seq 413 (b9: off)
  B->>B: confirm b9, drop overlay: off
  AS->>A: seq 414 (a18: on)
  A->>A: confirm a18: on
  AS->>B: seq 414 (a18: on)
  Note over B: Bob's step flips to on (Alice's edit came last)
```

**Which ops are optimistic.** An op is optimistic only if its result is a
pure function of the displayed state and its params:

- Yes: `param.set`, step and note set/clear with explicit values, seat
  focus, mute/solo, lane points, clip launch (it is scheduled anyway).
  Relative ops are rewritten into absolute ones at the bridge before
  sending: a pad *toggle* is sent as *set to on/off*, which is what the
  player saw.
- No (wait for the authority, about one round trip; the UI shows them as
  pending): ops that allocate ids or reshape structure (`instrument.add`,
  `clip.new`, `channel.add`, `device.add`, moves), undo/redo, project load
  and import, and anything that touches files. Bridges may later get id
  blocks reserved from the authority to make `clip.new` and friends
  optimistic; not in the first version.

**No claims or locks in the first version.** Every key is last writer
wins at the authority, knobs included: if two people drag one knob at
once, it jumps between their values until one lets go. Gesture leases on a
key and track claims per seat are possible later additions (see
[Deferred](#deferred)).

**Undo** runs on the authority, unchanged: per user, skipping keys someone
else changed since (RFC 0006). Its result reaches everyone as an op.

### Seats and MIDI

A bridge has the whole project, seats included, so it resolves its local
devices' input itself instead of forwarding raw bytes: a Block press
becomes the same `controller.press` op it would be on a solo daemon (sent
as an op, so it is optimistic), and keys become `perf.event`s. LEDs come
from the bridge's own displayed state, so local feedback is instant by
construction. Each player joins a seat as today; the journal keeps
`user` and `origin` (`midi:<port>@<bridge>`), so `4s journal --for bob`
still answers "what did Bob do". `midi.input` keeps working against a
daemon directly.

### Samples

Sample files are content-addressed. A project's sample reference gains a
`hash` (SHA-256 of the bytes saved in the bundle), and replicas keep a
blob cache under `<data_dir>/blobs/<hash>`. A bridge missing a blob fetches
it from the authority with `blob.get` (chunked); a bridge loading a new
sample uploads the bytes with the existing chunked `sample.upload` (its
`MAX_UPLOAD_BYTES` and `MAX_UPLOAD_TOTAL_BYTES` caps apply), which now
also returns the content hash, *before* sending the op that refers to
them. The authority checks that the bytes hash to the claimed
SHA-256 and caps each blob's size and the cache's total size (oldest
unreferenced blobs go first). Until a blob arrives, the pad is silent on that replica
and its UI shows it downloading. Analysis results (RFC 0011's decode cache,
song analysis) are recomputed locally from the bytes; they are a function
of them.

### Determinism

Replicas render the same audio only if the engine is a pure function of
state plus timestamped events. Before phase 1 it nearly was; the gaps,
all in the engine crate, and how phase 1 closed them:

| Gap | Fix (phase 1) |
|-----|-----|
| Commands applied at the start of the next audio block (`RtEngine::process` drained the ring, then rendered), so timing depended on each machine's buffer size. | Timed commands (`Engine::schedule`, `EngineLink::timed`) carry a target session-sample and apply at that exact frame. The engine renders whole 64-frame cells aligned to the session clock and hands them out at any block size, so its internal blocks end only at cell edges, ticks, and timed commands: buffer size never changes the audio. Untimed local commands apply at the next cell. |
| Free LFOs accumulated cycles from engine start (`modulator.rs`, `l.free`), and the synced-LFO `beat` counter accumulated block by block too. | Both are functions of session time: a free LFO's cycles are `rate × session time`, re-anchored only when its rate changes so the phase stays continuous (a replica that joins after a rate change needs the anchor from the snapshot: phase 3, once a bridge's session clock maps onto the authority's); the beat is the transport's, from play's session sample and the tempo (re-anchored at tempo changes). |
| Sample-and-hold LFOs drew from a running xorshift state. | The value for cycle N is a hash of (LFO, N), so it is the same everywhere. |
| `dsp::Noise` (poly voices, 808 voices) was seeded once per voice and ran forever, so its sequence depended on everything that voice played before. | Each note reseeds its voice's noise from a hash of `(instrument id, note, note-on session-sample)`: the note, not the voice index, so voice allocation does not matter; the event's session time, never the local device's sample count. The poly's noise moved from the instrument into each voice. |
| Events on the same sample applied in arrival order. | Timed commands on one sample apply in the order they were scheduled; a replica schedules them by `(time, user, seq)` (phase 3). Offline renders order notes by `(frame, off before on, slot, note)`. |

Other per-instrument state still carries history and only matches on a
replica that heard the same notes since the instrument was added: 808
hat and cowbell oscillator phases, filter memories of voices that went
quiet, the poly's vibrato LFO and pitch-bend glide, the 303's oscillator
and filter. None of it changes timing; a late joiner may differ in those
until its voices next start fresh. Making each restart from a fixed state
or from session time is a follow-up (docs/backlog.md).

Floating point: the same build on the same CPU architecture renders
bit-identically, which `4s render` comparisons can check. Across
architectures (an ARM Mac and an x86 cloud authority) libm functions may
differ in the last bit; that is inaudible, and it is not a correctness
problem because replicas never exchange audio or derive state from it. The
correctness bar is "identical state, identical event timing"; audio
equality is a test tool, exact on one architecture and within a tolerance
across them.

### Protocol and CLI

New methods (each with a CLI command, per API parity):

| Method | CLI | Purpose |
|--------|-----|---------|
| `replica.join` | `4s jam join <url>` (and `4s daemon start --join <url>` as a shortcut) | This daemon joins another authority and becomes its bridge; returns a snapshot. Refuses while the local project has unsaved changes, like `4s journal replay` (`--force` to discard). Only local clients may call it, since it makes the daemon connect to a URL the caller gives. |
| `replica.leave` | `4s jam leave` | Back to being its own authority, keeping the current state. |
| `replica.status` | `4s jam` | Role, authority, seq, hash agreement, clock offset, pending ops. |
| `replica.resync` | `4s jam resync` | Force a fresh snapshot. |
| `replica.hold` | `4s jam hold [--up] [--off]` | Tests, on a `--sim-network` bridge: hold the link's messages both ways (`--up`: only those it sends), then release them in order. |
| `clock.ping` | `4s clock` | Offset/RTT exchange; the CLI prints the estimate. |
| `perf.event` | `4s perf C3 --at <t>` | A timestamped live event (also used by `4s render --input`). |
| `jam.delay` | `4s jam delay 40ms` | The session's playout delay `D`, an authority op. |
| `blob.get` | `4s blob get <hash> [-o file]` | Fetch sample bytes by hash, a chunk at a time (the CLI checks the SHA-256). Uploads reuse `sample.upload`, which now returns the hash, and refuses bytes that do not have a `hash` it was given. |
| `session.peers` | `4s peers` | Who is connected, their seat, RTT, late-event rate. |

Events added: `replica.op`, `replica.hash`, `perf.event` (relayed), and
`peers.changed`. `session.hello` gains `role`. Authentication uses the
existing `--token`; TLS (`wss://`) is required for a non-local authority.

**Identity.** A bridge is one connection carrying several players' local
clients, so every op and `perf.event` it forwards names the `user` (and
seat) of the local client that made it, and the authority journals it
under that user. A bridge must name a user for each of its clients; the
"no user means the host's user" default (an open backlog bug for remote
clients) never applies to bridged traffic. In the first version the
authority trusts what an authenticated bridge says about its users:
anyone with the token is a trusted player.

### Phases

1. **Deterministic engine**: timestamped, sample-accurate commands; LFO
   phases and noise derived from session time and seeds. Testable on one
   machine: the same events at different buffer sizes render identical
   audio.
2. **Replication, not optimistic**: roles, `replica.join` snapshots, the op
   stream applied by key, state hashes, reconnect. A bridge works as a
   correct but laggy remote (every edit takes a round trip).
3. **Clock and performance events**: clock sync, PLL, scheduled transport,
   `perf.event` and the playout delay, held-note cleanup.
4. **Optimistic overlay**: prediction, confirmation, rollback, op rewriting
   (toggle to set), local seat resolution for MIDI.
5. **Samples**: content hashes, blob cache, `blob.get`, hashes from `sample.upload`.
6. Later: id-block reservation for optimistic structure edits, a listener
   audio stream, and `topology.md` rewritten to describe what was built.

### Phase 2 as built

Where the build differs from the design above, or settles what it left
open (`crates/daemon/src/core/replica.rs`, `crates/daemon/src/link.rs`):

- **Two join calls.** `replica.join {url}` is what a local client asks of
  the daemon that becomes the bridge. That daemon then says
  `session.hello {role: "bridge"}` to the authority and calls
  `replica.follow {epoch, since}` there, which answers with a snapshot or,
  when the authority still has them and its epoch (one per authority run)
  is the same, the ops since `since`, and subscribes the connection to
  the op stream under the same lock. Reconnects use the same call.
- **Replicated state** is the undo doc plus the metronome parameters and
  the transport (`transport:playing`, `transport:locate`). The authority
  diffs it after every journal entry, against what it last sent, so
  launches and transport changes travel too; entries that change none of
  it (notes) send no op. An op carries its journal `seq` and the `prev` op's
  seq, so a bridge sees a gap. A project load, new, or import is an op
  with `resync`: bridges follow again for a snapshot.
- **Events** are `replica_op {op}` and `replica_hash {seq, hash}` (event
  types are snake case). The authority sends the hash every 2 s while
  bridges follow, and skips it while its state has moved on without an op.
  A bridge keeps its hash at each of its last 256 ops, so a hash for an
  older seq is still checked. The hash leaves out `sample:` keys (see
  below). A mismatch re-snapshots, at most three times in a row before
  waiting for the next op.
- **The snapshot** is the project file, the transport, and the peers. Held
  notes and the free-LFO and beat-clock anchors wait for phase 3: they are
  positions on the authority's session clock, which a bridge cannot map to
  its own before clock sync.
- **Edits from a bridge** go up as `replica.submit {op, client, user,
  seat, request}`. The authority runs the request as a client of its own
  (`bridge:<connection>/<client>`), seated by the seat it asked for or its
  user, journals it under that user, and answers with the seq of the op
  it made; the bridge answers its client once it has applied that op. A
  bridge always names the user: its client's, or its host's. Op ids are
  deduplicated (the last 1024 answers are kept), so the link resends
  unanswered requests after a reconnect. When the client disconnects, the
  bridge sends `close` and the authority ends its undo group and seat.
- **What a bridge keeps local**: reads of the replicated state (except
  `history.get` and `seat.list`, which are the authority's), notes and
  triggers (performance is phase 3), its MIDI ports, controller mode, and
  `project.save` (a copy of the jam). It refuses `project.load`,
  `transport.record`, MIDI input that would edit (mapped knobs, a Block's
  pads), and a sampler load from an upload. The rest goes to the
  authority.
- **RTT**: the link pings every 2 s (`replica.ping`) and reports its last
  round trip; `session.peers` lists each bridge, its user, where its
  clients sit, and that RTT. On a bridge it asks the authority.
- **Testing**: `4sd --sim-network delay,jitter,loss` (and `4s daemon start
  --sim-network`) delays each message on the link and drops the
  connection on a lost one; `4s jam hold` (`replica.hold`) holds its
  messages both ways until `--off`, so a test can look while an edit is
  in flight without racing the link. `scripts/e2e-jam.sh` runs an
  authority and two bridges.

### Phase 3 as built

Clock and transport (`crates/daemon/src/clock.rs`,
`crates/daemon/src/core/timing.rs`):

- **Session clock.** A daemon's session time is its engine's sample
  clock, readable from any thread: the audio callback stamps the sample
  it hands out with the instant it does, and the clock keeps the earliest
  line through those stamps (callbacks run late, never early), moving it
  later only slowly (a slow audio clock) or at once after a 20 ms gap (a
  machine that slept). The authority's epoch is its engine's start.
- **`clock.ping {sent}`** answers with `ClockInfo`: the daemon's session
  time, its Unix epoch, and on a bridge its estimate of the authority's
  clock and how it keeps the beat (`4s clock`). The link exchanges six
  pings before it follows (so a snapshot can be placed on the
  authority's clock), then one a second for 15 s, then every 3 s. The
  estimate is the offset of the lowest-RTT exchange of the last minute,
  or, once exchanges within 0.5 ms of it span 10 s, a line through them
  (drift). The authority stamps a ping before it takes the core lock.
  When either session clock moves at once (its engine's first run, a
  stall over 20 ms, and the move back earlier when the first callback
  after a stall ran late), the older exchanges are put on the clock as
  it is now: each daemon reports the moves it has made, in all
  (`ClockInfo.shift`) and how many (`moves`), and the bridge keeps both
  its own and the authority's with each exchange. The authority also
  sends a `clock_shift` event to its bridges when it moves, so they
  need not wait for the next exchange; of two shifts from it, the one
  with more moves is the newer (an answer made before a move can arrive
  after the event). Without this, a bridge stalled for 300 ms kept an
  estimate 300 ms off until its best exchanges aged out, and a stalled
  authority's locate landed 300 ms (later, a few ms) apart on its
  bridges (`scripts/e2e-jam-time.sh` stalls each).
- **Scheduled transport.** Once bridges follow, the authority schedules
  its transport on its own engine with timed commands too: play from
  stopped and stop at now + `D`; play while playing, locate while
  playing, and tempo changes while playing at the first bar line at
  least `D` ahead; each after the last one scheduled, so they reach the
  engine in order. Stop is not moved to a bar line (it should feel
  immediate). Bar lines count from where play started (a count-in's
  first bar), every four beats. A solo daemon still applies them at
  once.
- **Ops carry timing.** `ReplicaOp.timing {at, count_in, grid}` says when
  the change takes effect on the authority's clock and the beat clock
  from then (`BeatGrid`: beat `beat` at `from`, `tempo`, the song tick as
  `beat * PPQ + shift`, bar lines from `bar`); the timing is not part of
  the replicated state, so the hash does not change. A play while
  playing (a restart) is an op with timing and no keys, and so is a
  locate while playing to where the song last located. A tempo change
  while stopped carries its time too, so a bridge sets the synced LFOs'
  beat clock where the authority's is.
- **A bridge** applies a timed change at its local sample for `at`. One
  that arrives too late (a slow link, a reconnect) and joining while
  playing jump onto the authority's beat instead: at its first bar line
  at least 100 ms ahead, from the song position it will be at then
  (wrapped by the song's loop), with the beat clock set to the
  authority's. `D` must cover the link's one-way delay, or play starts a
  bar late on that bridge (still on the beat). A bridge queues each
  transport change no earlier than the last one it queued (the engine
  applies timed commands in time order), so a stop or locate that
  arrives before a jump's start is not overtaken by it. A snapshot while
  playing (a resync) leaves a bridge that is on the beat playing. The
  song's end stops each engine at once, unscheduled. A locate lands the
  song on the tick nearest its sample (a bridge's ticks fall a sample
  either side of the authority's bar line, which otherwise put it a
  tick, 5 ms, behind). `4s clock` counts the timed changes that arrived
  late (`late_changes`) and gives where the song is, exactly
  (`song_zero`: when it was at tick 0 at the tempo now, on the
  authority's clock, from the engine's last step), which the e2e
  compares across replicas instead of reading ticks through the CLI.
- **The PLL.** On each beat a bridge's sequencer plays, it compares the
  local time (put on the authority's clock) with when the authority's
  beat clock says that beat is, and runs its sequencer and beat clock
  faster or slower by the error over 2 s, at most 0.05%
  (`Command::Rate`). An error over 50 ms jumps instead. `4s clock` shows
  the last phase error, the rate, and the jumps.
- **Snapshots** carry the authority's beat grid, its free LFOs' anchors
  (from the engine's `BeatAnchor`/`LfoAnchor` feedback), and `D`; a
  bridge maps them to its samples.
- **`jam.delay {ms}`** (`4s jam delay 40ms`) sets `D`, an authority
  edit (journaled, replicated as `jam:delay`), 0 to 500 ms;
  `replica.status` reports it.
- **`--sim-network`** now delivers each message its delay after it was
  sent without waiting for the ones before (messages pipeline), and
  sleeps precisely (tokio's timer rounds up to whole milliseconds, which
  skewed the clock estimate).
- **Testing**: `scripts/e2e-jam-time.sh` checks each bridge's offset
  against the truth on one machine (each daemon's `epoch_unix`), that
  play, a restart, and a tempo change land on the same sample everywhere,
  the PLL's phase, and a bridge that joins while playing landing on a bar
  line. A joiner's start is the authority's bar line exactly, mapped to
  its engine through the clock estimate it has then (a few exchanges):
  the e2e allows 2 ms there, and 1 ms for the beat the PLL holds after.

Performance (`crates/daemon/src/core/perf.rs`):

- **`perf.event {t, user, seat, device, kind, data}`** (`4s perf C3
  --at <t>`): `kind` is `note_on` or `note_off`, `data` the instrument,
  note, and velocity. The daemon that gets it from a client is its
  source: it plays it at once, as any note, and sends it on. Live MIDI is
  the same, from every device and from `midi.input` (and the app's notes,
  `voice.note_on`): what a key plays goes out as a `perf.event` stamped
  with when it was played, on the authority's clock. A bridge sends its
  players' events up its link; the authority sends its own, and each
  bridge's on to the other bridges, as `perf_event` events (`replica.follow`
  subscribes to them; a bridge never gets its own back).
- **Playout.** Every other replica plays an event at `t + D` with timed
  engine commands, so on the sample `t + D` falls on there. One that
  arrives later than 2 ms before that plays at once and counts as late.
  Each daemon counts the others' events it played and the late ones
  (`4s clock`); a bridge reports its counts on `replica.ping`, and
  `session.peers` (`4s peers`) shows each bridge's late rate: its events
  that reached the authority late plus the others' that reached it late,
  over both.
- **Stamps.** A MIDI device's notes are stamped with the driver's
  timestamp, put on the daemon's clock by the smallest lag seen between a
  stamp and its callback (`midi.rs`, `DriverClock`). `Command::NoteFrom`
  tells the engine when a note was played, and its `Feedback::Live`
  places it there, so a take records each note where it was played: a
  key hit while the daemon was busy, and a bridge's player's note on the
  authority (which records; a bridge still refuses `transport.record`),
  whether it played on time or late.
- **Held notes** belong to (user, device): another replica holds a
  player's note as `perf:<user>/<device>`, and that player's note-off
  releases it. When the authority loses a bridge, it releases that
  bridge's players' notes and sends their note-offs, stamped when it
  noticed, to the other bridges. Every follow answer (a snapshot or ops)
  carries the notes the authority holds for the other replicas' players
  (`held`), and the bridge holds exactly those, ending any whose note-off
  it missed while its link was down; its own players' keys stay down
  through a snapshot. `4s clock` lists the notes a daemon holds for
  players.
- **Knob moves.** A player's knob move (a CC or a controller's knob on
  the authority, a `perf.event` of kind `param` anywhere) is performance:
  it sets the knob at once where it was made and goes out as a `param`
  event; every other replica's engine takes the value at `t + D` (a timed
  `SetParam`) and shows it then (`perf_tick`, every 10 ms); the authority
  applies a bridge's move then as that player's `param.set` (journaled
  and undoable as theirs). The authority holds back the ops of a knob in
  a gesture and sends what they changed as one op once the knob has been
  still for `D` + 0.25 s, so a bridge's journal has one entry per
  gesture. Until then a bridge keeps a knob out of the ops it applies
  while values are due for it, or while its own player turns it (for
  `2 D` + 0.75 s after a move), so nothing jumps ahead of the delayed
  values, and the hashes agree once the op lands. A `param.set` stays an
  edit (confirmed by the authority, one op each). `4s clock` shows the
  last move shown (`last_param`).
- **Testing**: `scripts/e2e-jam-perf.sh` checks, against the system
  clock on one machine, that a note from either bridge (one on a 30 ms
  link) and from the authority plays at `t + D` on the others, on the
  sample it was due, and within 1 ms by the clock; that a held note is
  held everywhere, by a bridge that joins meanwhile too, until its
  bridge is killed; that late events under jitter are counted and shown
  in `4s peers`; and that a take recorded on the authority from a
  bridge's notes is the same, tick for tick, as one played into a solo
  daemon. `scripts/e2e-jam-knobs.sh` turns a knob through twelve values
  from a bridge and from the authority and reads another replica as fast
  as the CLI can: no value shows before it was sent plus `D`, the values
  in between show, each gesture is one op on the bridges, and the hashes
  agree with no resync; a move from the slow link is due at `t + D` on
  the others within 1 ms by the clock.

### Phase 4 as built

Where the build differs from the design above, or settles what it left
open (`crates/daemon/src/core/replica.rs`):

- **Which edits.** `Route::Predict` takes `param.set`, the pattern's
  set/step/note calls, `step.set`, `clip.set|add|remove|update`, lane
  set/remove, `clip.launch`, `song.back`, `controller.press|knob`, and
  MIDI input that edits, once the bridge has its first snapshot (before
  that they wait for the authority as in phase 2). Everything else waits
  as before, `seat.focus` included (focus is not replicated yet).
- **Prediction** runs the request here, unjournaled (the authority's op
  is the bridge's journal entry), and diffs the replicated state around
  it: the changed keys and their values are the edit's overlay entry.
  The client is answered at once with the bridge's own result. What goes
  up (`replica.submit`, through the link's queue, so one client's
  requests stay in order) is the absolute request: a `pattern.toggle_step`
  as the `pattern.set_step` it became, a launch with its clip resolved,
  and a Block press, `controller.press`, a mapped CC or a controller knob
  as the `step.set`, `clip.launch`, `song.back` or `param.set` it made
  (captured as it runs, `replica_capture`).
- **Knob moves** from a player here (MIDI, `perf.event`, and a
  `param.set` with `gesture`, which the app's knob and fader drags send
  and `4s set --gesture` too) are performance, as in phase 3, not
  predicted edits; a knob moved through `controller.knob`, or while the
  link is down or has no clock estimate yet (its events would be lost),
  is a predicted `param.set`, sent when the link is back. The tempo is
  never shown first: a tempo move goes up as a `param.set`. MIDI learn
  is refused on a bridge (seats are the authority's).
- **Confirmed state.** A bridge keeps the authority's replicated state
  apart (`confirmed`, with who set each key last); ops update it in
  full and the live state only for keys no edit of ours holds. Hashes
  are of the state shown with the keys our edits in flight hold put
  back to their confirmed values (so anything else shown that the
  authority does not have still mismatches and resyncs). The tempo is
  never shown first: it moves the beat grid, which the authority times.
  An edit leaves the overlay when its op
  arrives (by op id) or, if it made none, once the bridge reaches the seq
  the authority answered at; its keys then show the confirmed values
  unless a later edit of ours holds them. A refusal, or a confirmed value
  other than the predicted one, is a **rollback**: a `replica.rollback`
  journal entry (the keys, predicted and authority values, who set them
  and at which seq, the refusal) and a `rollback` event; the app flashes
  the knob and says so in its header. A snapshot (a resync or reconnect)
  puts the overlay back on top; the link resends the edits with their
  ids and the authority runs each once.
- **Conflicts.** As the diagram above: two sets of one key end in the
  authority's order, the later bridge never shows the earlier value, and
  neither is a rollback.
- **`4s jam`** shows how many edits were shown first, how many are in
  flight, and how many were rolled back (`replica.status`: `predicted`,
  `overlay`, `rollbacks`).
- **Testing**: `scripts/e2e-jam-optimistic.sh` (two bridges on 80 ms
  links) and `ui/e2e/jam.spec.ts` (a knob dragged in the app on a
  bridge); see `docs/validation.md`.

### Phase 5 as built

Samples (`crates/daemon/src/core/blobs.rs`, `samples.rs`, `link.rs`,
`server.rs`):

- **Hashes.** Every loaded sample has the SHA-256 of its file's bytes
  (hashed once per file while its size and modification time stay the
  same). It is in the pad's state value (`sample:<id>.<pad>` is
  `{path, start, end, origin?, hash}`), in `sampler.get`'s pads, and in
  the project file (format 9, `{path, start?, end?, origin?, hash}`).
  Bridges and their authority now hash the replicated state samples and
  all: the `sample:` exclusion is gone.
- **What names the file.** `path` stays the authority's path everywhere
  (it is part of the state the hashes compare); a bridge plays its own
  copy, by hash. A replicated snapshot gives each pad its region
  explicitly (`start`, `end`), so a bridge whose pad still waits for its
  blob has exactly the authority's value.
- **The blob cache** is `<data dir>/blobs/<hash><.ext>` (the file's
  extension, which tells the decoder its format). A bridge fetches each
  sample the state names that is not in it: the link's fetcher calls
  `blob.get` (256 KiB chunks, `BLOB_CHUNK_BYTES`, so a sample on its way
  does not hold up the live events on the same link for long), one
  sample at a time, trying again with a backoff while a pad still waits,
  then checks the bytes' SHA-256 before keeping them. Meanwhile the pad
  is silent (the engine has no sample for it) and `sampler.get` says
  `downloading` (the app's pad shows it; `replica.status` counts
  `blobs_wanted`). The cache has a size cap (`4sd --blob-cache-mb`,
  default 1024): past it, the least recently used blobs that no pad plays
  are removed; what pads play stays even over the cap.
- **`blob.get`** answers from the blob cache or from a file a pad plays
  here (if it still has that hash), so an authority serves the files its
  pads were loaded from without copying them.
- **A load on a bridge** (`sampler.load` with a path on the bridge's host
  or an upload to it; `Route::Upload`) keeps the bytes in the bridge's
  blob cache, sends them to the authority with `sample.upload` in
  `BLOB_CHUNK_BYTES` chunks naming their SHA-256 (the authority refuses
  an upload whose bytes hash otherwise, and the usual upload caps apply),
  then forwards the load naming that upload. The op that comes back names
  the hash, which the bridge has. This lifts phase 2's refusal. A load
  of a path the jam already names (a pad's file, or its region's source:
  the sample editor applying a region), or of a path that is no file on
  the bridge's host, goes up as it is, for the authority to read. A
  bridge whose engine runs at another rate cuts a pad's frames at its own
  rate but keeps the region's seconds as the authority names them, so
  their hashes agree (`4sd --null-sample-rate` runs a headless daemon at
  another rate for the e2e).
- **Projects.** A save writes the hash of each bundle file (a region is a
  new WAV, with its own hash); a format-8 project (no hashes) is hashed
  as it loads. An authority loading a state value whose file is gone
  uses the blob of that hash if it has one.
- **Tests**: `replica.hold` takes `up_only` (`4s jam hold --up`): only
  what the bridge sends waits, so a test sees a pad downloading while its
  `blob.get` is held. `scripts/e2e-jam-samples.sh`; see
  `docs/validation.md`.
- Not yet: recording on a bridge (refused, as before), and a bridge that
  leaves the jam with pads still downloading keeps them silent.

## Impact on the principles

- **Agent-drivable / API parity**: every new method has a CLI command
  above; an agent can run a whole jam headlessly with two bridges and an
  authority, and observe it through `4s jam`, `4s peers`, and the journal.
- **Multiplayer / network transparency**: this is the principle's main
  delivery. Clients still talk only to their local daemon, so the UI does
  not change between solo and jam.
- **Real-time safety**: the audio thread gains block splitting at event
  times and hash-based seeding, both allocation-free and lock-free.
  Replication, the overlay, hashing, and the clock PLL run on the control
  side; the PLL hands the audio thread one rate trim through the existing
  command ring.
- **Validation**: see the validation plan; the key property (replicas
  converge, and render the same) is checkable through real interfaces.
- **Modularity**: replication is keyed by the same state keys the journal
  uses, so new instruments and devices replicate without extra work as
  long as their state is keyed and their DSP follows the determinism rules
  (added to [extending.md](../extending.md) as a requirement).

## Alternatives

- **One engine streams audio to everyone** (JackTrip / the current
  topology.md plan plus streaming). Everyone hears one identical mix, but
  your own playing comes back a full round trip late, plus encode and
  buffer delay. Fine for listeners, wrong for performers. Kept as a
  possible listener feature.
- **Lockstep** (every replica waits for everyone's input for a tick before
  rendering, as in RTS games). Perfectly identical output, but it adds the
  slowest round trip to your own playing.
- **Peer-to-peer CRDT state.** No authority to host, but merging
  structural edits (instrument removal against a concurrent note edit in
  it) needs per-type merge rules, undo gets much harder, and the journal
  stops being one history. The hub keeps one order of events; revisit only
  if hosting an authority becomes a real obstacle.
- **Bridges re-execute ops instead of applying changes.** Smaller
  messages, but every hidden input to execution (id counters, file
  access, decoded samples) would have to be replicated exactly. Changes are
  already in the journal.

## Migration and compatibility

`PROTOCOL_VERSION` bumps (roles, new methods and events, timestamps on
commands). `PROJECT_FORMAT_VERSION` bumps for sample hashes: the
migration hashes existing bundle samples on load. A solo daemon behaves as
today apart from the determinism fixes, which change noise and LFO phase
slightly; render fixtures and journal recordings that depend on them get
re-accepted (`4s journal replay --accept`) in phase 1. topology.md's
"bridge" section and `midi.input` forwarding description are superseded
and rewritten when phase 4 lands.

## Validation plan

- **Determinism (phase 1)**: render the same project and event list with
  buffer sizes 64, 256, and 1024 and different start offsets; outputs must
  be bit-identical. LFO and noise behavior checked the same way.
- **Convergence (phases 2 and 4)**: `scripts/e2e-jam.sh` starts an
  authority and two bridges in isolated data dirs on localhost, with a
  bridge flag `--sim-network 40ms,10ms,1%` (delay, jitter, loss) for
  testing. Two CLI agents edit concurrently (the same keys and different
  ones, scripted for conflicts), then all three must report the same
  `replica.status` hash at the same `seq`, and `4s render` from that state
  must match across replicas.
- **Rollback**: a scripted conflict where the bridge's prediction loses;
  check the bridge shows the authority's value and the journal shows both
  ops in authority order.
- **Timing**: `perf.event`s from one bridge, rendered on another, land at
  `t + D` within one sample (offline render of the recorded session).
- **Recording**: a remote take recorded through the jam has the same note
  positions as the same input recorded solo.
- **Reconnect and held notes**: kill a bridge mid-note; the others get a
  note-off; the bridge rejoins and converges.
- **Manual**: Sam and a second player on two networks, first with Sam's
  laptop as the authority and then with a cloud one, with `4s peers` showing RTT and late rates.

## Deferred

Decided against for the first version (Sam, 2026-12-05); the design leaves
room for each.

- **Interval mode** (NINJAM-style): `D` becomes one interval (say a bar),
  so what Alice plays in bar 5 Bob hears in bar 6, in time with his bar 6.
  It makes intercontinental jams playable. It needs only a different `D`
  and transport scheduling bounded by the network delay rather than the
  interval.
- **Network connectivity**: a laptop authority behind a home router is
  not reachable without a port forward, a tunnel, or a VPN. Getting
  there is left to the players (or they use a cloud authority); no relay
  or NAT hole punching in 4S for now.
- **Claims and locks**: gesture leases on a key while someone drags it, and
  seats claiming tracks so others' conflicting edits are rejected.
- **Preview mode** (holding your edits from the others until you send
  them) builds on phase 4's overlay: see
  [RFC 0015](0015-preview-mode.md).

## Open questions

- Listener stream: a compressed mix from the authority (or a player) for
  people who listen without a replica. Deferred.
- Ableton Link for tempo sync with other software on each laptop, slaved
  to session time.
