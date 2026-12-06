# Validation

## Principle: close the loop

Every component must be drivable and verifiable end-to-end by an agent, without
a human listening, looking, or pressing buttons. A change is not done until it
has been exercised through its real interface and the result observed.

## Running it

```
scripts/check.sh        # everything below, in order
cargo test              # Rust unit/integration tests
scripts/e2e-cli.sh      # headless 4sd driven only through the 4s CLI
scripts/e2e-determinism.sh  # same audio at any buffer size (RFC 0014)
scripts/e2e-jam-authority.sh  # what an authority offers bridges (RFC 0014)
scripts/e2e-jam.sh      # an authority and two bridges agree (RFC 0014)
scripts/e2e-jam-time.sh # their clocks, and play on the same sample (RFC 0014)
scripts/e2e-jam-perf.sh # live notes at t + D, held notes, takes (RFC 0014)
scripts/e2e-jam-knobs.sh # knob moves at t + D, one op per gesture (RFC 0014)
scripts/e2e-jam-optimistic.sh # a bridge's edits shown first, rollback (RFC 0014)
cd ui && npm run test:e2e   # Electron app + real 4sd via Playwright
```

What exists today:

- **Engine** (`crates/engine`): every voice sounds and decays to silence;
  sequencer triggers land within 2 samples of the expected time; swing timing;
  offline render onsets match sequencer triggers, including dense
  mixed patterns and long tails that must not re-trigger.
- **Protocol** (`crates/protocol`): wire formats, project file round trip,
  the v2 fixture loads; v1 (dropped with RFC 0004) and future versions are
  rejected.
- **Daemon** (`crates/daemon`): Livid Block LED paging and playhead
  inversion.
- **CLI** (`crates/cli`): every RPC method has a CLI command
  (`cli_covers_every_method`); stale runtime-file handling.
- **CLI e2e** (`scripts/e2e-cli.sh`): checks covering the daemon
  lifecycle (start/status/stop/restart, single instance, runtime-file
  discovery, logs), params, patterns, virtual pads/knobs, transport events,
  offline render analysis (including that mute and solo are audible),
  project save/load, and MIDI hotplug with a virtual
  device (`crates/daemon/examples/virtual_block.rs`): appears after startup,
  connects, pad input edits the pattern, LED output arrives, unplug is
  pruned. Uses an isolated data dir and random port.
- **UI e2e** (`ui/e2e`): UI edits verified over RPC, RPC edits verified in the
  UI, transport, Block mirror, project round trip, render; writes
  `ui/test-results/groove.png` (console + 808 editor) and `bass.png` (303
  editor) for visual review. Lifecycle tests: the app
  starts and stops an owned daemon, an owned daemon exits when the app is
  killed, a detached daemon survives the app, and an existing daemon is never
  stopped.

Recording (RFC 0008) is checked offline with `4s render --input ...
--record` (sample-accurate, so tick positions and quantize are exact) and
live with `4s record` plus `4s key` in the CLI e2e and the Electron e2e.

Determinism (RFC 0014): `scripts/e2e-determinism.sh` renders one project
(drums, a noisy poly, free, synced, and sample-and-hold LFOs, a delay,
swing) with live input at block sizes 64, 256, 1024, odd sizes, and
shifted block starts (`4s render --block-size N --block-offset K`), and
checks every WAV is bit-identical.

Jamming (RFC 0014): `scripts/e2e-jam-authority.sh` drives an authority
the way a bridge would, through the CLI's debugging commands (`4s jam
follow`, `4s jam submit`): snapshots, the ops since a seq (one per edit,
none for notes), epochs, op-id deduplication, and requests journaled
under the bridge's user. `scripts/e2e-jam.sh` starts an authority and
two bridges in their own data dirs on random ports. Edits from all three,
concurrent ones on the same and on different keys, an undo from a bridge,
a bridge killed and restarted, and one on a slow, lossy link
(`--sim-network 40,20,0.1`) must leave all three at the same seq and hash
(`4s jam`, each bridge's hash checked against the authority's) and
rendering bit-identical WAVs. A bridge that leaves keeps the jam's state.
`scripts/e2e-jam-time.sh` checks time between daemons on one machine,
where each one's session clock can be put on the system clock (`4s clock`
reports `epoch_unix`): each bridge's estimate of the authority's clock
within 1 ms (one on a simulated 30 ms link), play, a restart, and a tempo
change landing within 1 ms of the authority's sample, each bridge's beat
phase under 1 ms, and a bridge joining while playing starting on one of
the authority's bar lines. `scripts/e2e-jam-perf.sh` plays live notes
(`4s perf`) from each daemon and checks that the others play them at
`t + D` on the sample they were due (and within 1 ms by the system
clock), that a player's held note is held everywhere until their bridge
is killed, that late notes under jitter are counted in `4s peers`, and
that a take recorded on the authority from a bridge's notes matches one
played into a solo daemon tick for tick. A held key survives a resync
of its own bridge and is held exactly once on the others.
`scripts/e2e-jam-knobs.sh` checks that a knob turned on one replica
never shows elsewhere before `t + D`, reaches the bridges as one op per
gesture, and leaves the hashes equal (`4s set --gesture` too).
`scripts/e2e-jam-optimistic.sh` runs two bridges on simulated 80 ms
links: a bridge's own edit reads back and renders before the authority
has it, a toggle goes up as a set, a structural edit waits a round trip,
two bridges setting one step end in the authority's order with no
flicker on the winner, a refused edit rolls back (journaled), Block
presses and knobs on a bridge show at once and converge, and the hashes
and renders agree at the end. `ui/e2e/jam.spec.ts` drags a knob in the
app on a bridge: another bridge takes the moves `D` behind and gets one
op.

`scripts/e2e-jam-samples.sh` (RFC 0014 phase 5) loads files on one
bridge and checks that the authority gets them first by SHA-256 and
journals the load, that the other bridge fetches them and all three
render bit-identically with the hashes (samples in them) agreeing, that a
pad whose blob is still on its way says `downloading` and is silent (its
fetch held with `4s jam hold --up`), that an upload not hashing as
claimed is refused and leaves nothing, that `4s blob get` returns the
same bytes, that a region of a pad applied on a bridge (a load of the
pad's own path, as the app's sample editor sends it) goes up as it is
without the file sent again, that a bridge's blob cache over its cap drops the sample no
pad plays and keeps the rest, that a bridge joining late fetches every
sample, that a bridge whose engine runs at 44.1 kHz (the others at 48)
plays them and agrees on the hash, regions in it, and that a save writes hashes (format 9) and a format-8 bundle
is hashed as it loads.

`scripts/e2e-preview.sh` (RFC 0015) checks preview mode solo and in a
jam. Held edits change the render where they are made, and nothing else:
the journal, the other replicas' state and renders, and the jam's hashes
stay as they were. Others' edits still arrive, and one to a held key is
flagged as a conflict while the held value stays. A note played in
preview is held on the authority. A send is one journal entry and one
undo step (the undo takes all of it back, bit for bit), and everyone then
renders what the sender heard. A cancel restores the shared state. A
send whose instrument was removed meanwhile is refused whole and keeps
the preview. An authority in preview holds its own edits, a bridge's step toggle
there acts on the shared step (not the held accent), and a bridge
that joins then gets the shared state. A new project, made on a bridge
or the authority, ends a preview anywhere with nothing of it kept, also
on a bridge whose link was held meanwhile, and so does an authority
restart. `ui/e2e/preview.spec.ts` drives the
banner, a held and then conflicted knob, send, and cancel in the app.

No jam check reads inside a timing window: a CI runner is slow and
uneven, and a check that needs an edit still in flight (or another's op
not yet arrived) holds the bridge's link while it looks (`4s jam hold`,
then `4s jam hold --off`: the simulated network delivers nothing either
way meanwhile, then all of it in order), and one that needs something to
have arrived polls until it has (`soon`, `until`, `wait` in the scripts).
Real-time margins are set wide where timing is not what is checked (the
playout delay is 100 ms in the perf and knob scripts, and 250 ms for the
locate in the time script). MIDI driver timestamps
(`DriverClock`) are covered by a unit test only (`midi::tests`): no
harness drives real MIDI ports.

Not yet: golden renders, spectral checks.

## By component

### Daemon

- End-to-end tests that start a daemon and drive it via the CLI/RPC,
  asserting on returned state, emitted events, and rendered audio.
- Unit tests only for complex logic (DSP, timing, parsing) and silent
  invariants; see [testing.md](testing.md).

- **Recordings** ([journal.md](journal.md)). `4s journal export` saves a
  session (the base project and every request, with its changes), and
  `4s journal replay` re-sends it to an isolated daemon, comparing each
  step and the final state digest. Use them to reproduce a person's session
  and as regression fixtures (`tests/journals/`).

### Audio

- A **headless/offline render mode**: render N bars of a pattern to a WAV file
  faster than real time, no audio device needed.
- Assertions on rendered audio: not silent, onsets land on expected steps,
  levels within range, basic spectral checks (e.g. kick energy is low-frequency).
- Golden renders where useful, compared with a tolerance.

### Hardware / MIDI

- A **virtual controller** (simulated Livid Block) that can inject button and
  knob events, so controller flows are testable without the device.
- Controller output (LED state) is observable via the CLI.
- Real-device checks stay possible but are never the only way to validate.

### Multi-daemon

- Run an engine and one or more bridges on one machine over loopback, so
  remote and collaborative setups are testable without extra hardware.
- Inject latency, jitter, and disconnects between daemons; assert live input
  still lands on time (within the latency buffer), LEDs reconcile, and clients
  resync correctly after reconnect.

### UI

- Playwright (with Electron support) drives the app.
- Tests assert the UI reflects daemon state, and that UI actions produce the
  expected RPCs and resulting state changes.
- Screenshots are available for agents to inspect visually.

## Definition of done

- Tests pass.
- The change was exercised through its real interface (CLI, render, UI test).
- What was actually observed is reported, including failures.
