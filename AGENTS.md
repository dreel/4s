# 4S -- Agent Guide

4S (Sam's Sequencer and Synthesizer Set) is a modular electronic music suite.
The first milestone is a TR-808-style drum sequencer played from a Livid Block
controller (8x8 LED buttons + 8 knobs). The system is built so that both humans
and agents can drive and verify every part of it.

## Core principles

1. **Rust daemon owns everything real.** Audio, sequencing, synthesis, mixing,
   MIDI/controller I/O, and state all live in the daemon.
2. **The UI is thin.** An Electron app (React + Tailwind) renders daemon state
   and sends commands. No business logic in the UI.
3. **One API, two clients.** Every UI action is an RPC that is also available
   from the CLI, 1:1. The CLI is the primary agentic interface. The in-app
   assistant ([docs/assistant.md](docs/assistant.md), RFC 0013) is a
   UI-only client of that same API: it only calls RPCs (each also in the
   CLI), so it adds no capability the CLI lacks.
4. **Close the loop.** Every component must be drivable and verifiable end-to-end
   by an agent: headless audio renders, a virtual controller, scripted UI tests.
5. **Modular by design.** Instruments, mixer channels, effects, and MIDI devices
   are nodes in a graph; every parameter has a stable, addressable path.
   Instruments (808 drums, 303 bass, a polyphonic synth, a sampler) are
   added at runtime and routed into stereo mixer channels (RFC 0004); audio
   effects sit in insert chains on channels and the master (RFC 0010); new
   instrument and effect types are Extensions. See
   [extending](docs/extending.md).
6. **Network-transparent.** Never assume clients, controllers, or files share
   a machine with the engine. See [topology](docs/topology.md).
7. **Docs evolve with the code.** These principles are a starting point; update
   them as we learn.

## Docs

- [Vision](docs/vision.md) -- what 4S is, near-term goal, longer-term direction
- [Architecture](docs/architecture.md) -- daemon / CLI / UI split, graph model
- [API parity](docs/api-parity.md) -- the 1:1 RPC <-> CLI <-> UI rule
- [RPC](docs/rpc.md) -- JSON-RPC over WebSocket, shared types, ts-rs codegen
- [Project format](docs/project-format.md) -- JSON bundle, versioning, migrations
- [Engine](docs/engine.md) -- voices, sequencer, mixer, parameter list
- [Lifecycle](docs/lifecycle.md) -- starting/stopping the daemon; app, dev, and remote modes
- [Topology](docs/topology.md) -- authority/bridge roles, remote and collaborative setups
- [Extending](docs/extending.md) -- recipes: drum voices, parameters, controllers, RPC/CLI/UI features
- [Contributing](CONTRIBUTING.md) and [Gates](docs/gates.md) -- change classes, RFCs, and what every PR must prove
- [RFCs](docs/rfcs/README.md) -- design records for big changes (optional during the build phase, RFC 0005)
- [Testing](docs/testing.md) -- e2e first; which unit tests are worth writing (RFC 0002)
- [Validation](docs/validation.md) -- loop-closing, agent-driven testing
- [Journal](docs/journal.md) -- what happened and who did it, undo/redo, reproducing bugs by replaying recordings, recordings as tests
- [Livid Block](docs/hardware/livid-block.md) -- controller notes and mapping
- [Akai MPK mini IV](docs/hardware/akai-mpk-mini-iv.md) -- device model, ports, default layout
- [Assistant](docs/assistant.md) -- the in-app assistant: loop in Electron main, tools, rpc allowlist, key storage, fake-API tests
- [Backlog](docs/backlog.md) -- noticed but not done: possible bugs, follow-ups, doc/code mismatches

## Build, run, verify

```
scripts/dev.sh                               # build + daemon + UI with hot reload (humans)
scripts/dev.sh --no-ui --headless            # build + current daemon only

cargo build                                  # target/debug/4sd and 4s
target/debug/4s daemon start                 # background daemon on ws://127.0.0.1:4440
target/debug/4s state                        # drive it; `4s --help`, `4s methods`
target/debug/4s daemon stop

# Isolated headless daemon for agent work (does not touch ~/.4s or port 4440):
export FOURS_DATA_DIR=$(mktemp -d)
target/debug/4s daemon start --no-audio --no-midi --listen 127.0.0.1:0
target/debug/4s state                        # found via the runtime file in FOURS_DATA_DIR
target/debug/4s daemon stop

(cd ui && npm install && npm start)          # Electron UI; starts a daemon if none is running
scripts/check.sh                             # all tests: Rust, codegen, CLI e2e, Electron e2e
```

- Prefer an isolated data dir and random port when testing, so you never
  touch a daemon the user is running on the default port.

- Changing anything in `crates/protocol`: run
  `cargo run -p fours-protocol --bin gen-bindings` and commit the generated
  `ui/src/generated/` and `schema/` output.
- Adding an RPC method: add it to the `api!` macro in
  `crates/protocol/src/api.rs`, handle it in `crates/daemon/src/core.rs`, add a
  CLI command (the `cli_covers_every_method` test enforces this), then UI.
- `4s render` writes a WAV on the engine host and reports peak, RMS, detected
  onsets, and sequencer triggers -- use it to verify audio changes without
  listening. `ui/test-results/groove.png` (from the Electron e2e) shows the UI.
- `4s render --input "0.5:C2 1.0:D#2" --record --quantize 1/16` plays notes
  into a render and shows the clip a recording would leave (RFC 0008);
  `4s record` / `4s record --off` record live into your focus (notes,
  and knob moves made meanwhile into the clip's automation lanes).
- `4s song` shows the arrangement, which play always plays;
  `4s song place drums --at 1 --bars 4`, `4s song loop 2 5`, `4s locate 3`,
  and `4s render --from 3` work with it; `4s clip list|new|dup|select`
  manage each instrument's clip pool (RFC 0008). `4s clip launch bass 2`
  makes a track loop a clip instead of its arrangement (from the next bar
  while playing) and `4s song back` returns (RFC 0009).
- `4s device add delay --on 1` (or `--on master`) puts an audio effect in
  a channel's insert chain; `4s device list|mv|rm|types`, and its
  parameters are `<id>.*` (RFC 0010). `4s device add compressor --on 2`
  and `4s set comp.sidechain 1` duck channel 2 under channel 1 (RFC 0012).
  `4s channel add --return` makes a return bus and `4s send 1 3 40%`
  feeds it from channel 1. `4s device add lfo` and `4s mod route lfo.1 bass.cutoff 40%` modulate any continuous
  parameter. `4s instrument add sampler` and `4s sampler load 1 kick.wav`
  play samples on pads (notes 36-51); any common format, and a region of
  a long file: `4s sampler load 1 song.mp3 --from 1:23.40 --to 1:23.65`
  (`4s sample info|peaks|play|analyze <file>`, RFC 0011; `analyze` gives
  tempo, bar grid, key, and sections, `--rows` every bar; the sampler panel has a
  waveform editor for a pad's region). `4s clip lane drums mixer.1.pan
  "0:-1 384:1"` automates a parameter while the clip plays.
- `4s instrument add poly` adds an eight-voice synth (`synth.*`); a chord
  is several notes on one step: `4s clip add synth 0 C4 --len 96`, then the
  same for E4 and G4.
- The app's assistant panel (Cmd-K, [docs/assistant.md](docs/assistant.md))
  runs a Claude tool loop in Electron main; its e2e
  (`ui/e2e/assistant.spec.ts`) uses a fake Anthropic server, so no key.
  Each chat is logged to `<data-dir>/assistant/sessions/*.jsonl` (every
  tool call with its input and result or error); read it when debugging
  the assistant.
- `4s journal` lists every state-changing request (who, from where, what it
  changed), including MIDI input and undo/redo; use it to see what actually
  happened in a session. `4s undo` / `4s redo` act on your own history;
  `4s group "label" 'set a 1' 'set b 2'` makes several commands one undo
  step (`history.group_begin` / `history.group_end`).
- `4s jam join ws://host:4440` makes this daemon a bridge in another
  daemon's jam (RFC 0014): it replicates the authority's state and sends
  its clients' edits there; `4s jam` shows role, seq, and hash, `4s peers`
  the bridges, `4s jam leave` makes it an authority again.
  `scripts/e2e-jam.sh` runs an authority and two bridges on localhost.
  `4s clock` shows a daemon's session clock (on a bridge: its offset to
  the authority's, RTT, and beat phase); `4s jam delay 40ms` sets the
  playout delay; `scripts/e2e-jam-time.sh` checks clocks and that play
  starts on the same sample everywhere. `4s perf C3 --at <t>` plays a
  live note stamped `t` (here at once, elsewhere at `t + D`; `--off` ends
  it), and `4s peers` shows each bridge's late rate;
  `scripts/e2e-jam-perf.sh` checks playout, held notes, and takes.
  `4s perf 0.3 --param synth.cutoff` moves a knob as a player does (as a
  CC or a controller's knob does): elsewhere at `t + D`, and as one op
  once it is still; `scripts/e2e-jam-knobs.sh` checks it (`4s set
  --gesture`, as the app's drags do, is the same). On a bridge, set-like
  edits and its Block's presses show at once and go up as absolute sets;
  `4s jam` counts those shown first and rolled back, and a rollback is a
  `replica.rollback` journal entry; `scripts/e2e-jam-optimistic.sh`
  checks it. Samples travel by SHA-256: a load on a bridge goes to the
  authority first, and the other bridges fetch the file into their blob
  cache (`<data-dir>/blobs/`; `4s blob get <hash> -o file` fetches one
  by hand; a pad on its way says `downloading` in `4s sampler`);
  `scripts/e2e-jam-samples.sh` checks it.
- `4s preview on` (RFC 0015) holds your edits: they apply on your daemon
  (renders hear them) but are not journaled or sent to the jam until
  `4s preview send` (one change, one undo step) or `4s preview cancel`.
  Plain `4s preview` lists what is held and which held keys others
  changed meanwhile (conflicts); adding or removing instruments, clips,
  channels, or devices, and undo, are refused while previewing (notes
  and steps are held). `scripts/e2e-preview.sh` and `ui/e2e/preview.spec.ts`
  check it.
- `4s journal export -o rec.json` saves a session; `4s journal replay rec.json`
  (into an isolated daemon -- it replaces the project) reproduces it and
  checks every step matches. See [docs/journal.md](docs/journal.md).

## How agents should work here

- **Do not claim done until verified.** Exercise changes through their real
  interface (CLI against a running daemon, a headless render, a UI test) and
  report what you actually observed.
- **Test end to end, not implementation details.** Cover new behavior through
  the CLI/UI/render/virtual-MIDI harnesses; unit-test only complex logic and
  silent invariants; never write change-detector tests. See
  [docs/testing.md](docs/testing.md).
- **API first.** New features start as an RPC, then get a CLI command, then UI.
  Never add a capability that only the UI can reach.
- **Reproduce before you fix.** For a reported bug, get the session
  (`4s journal export` from the daemon it happened on, which is read-only, or
  the newest `<data-dir>/journal/*.jsonl`) and replay it into an isolated
  daemon. Read `4s journal` before guessing at what happened. A fixed bug's
  recording can become a regression test in `tests/journals/`. See
  [docs/journal.md](docs/journal.md).
- **Keep the audio thread real-time safe.** No locks, allocations, or I/O on the
  audio callback path.
- **Update docs/** when a change alters a principle or a design decision, and
  keep this index in sync.
- **Stack changes; don't fork them from main.** Unless the user says
  otherwise, assume the work is serial (one person, large changes, one after
  another). Before starting a branch, check `gh pr list` and local unmerged
  branches, branch from the newest unmerged one, and open its PR with
  `--base <parent>`. When the parent gets new commits (review fixes), merge
  them into its children right away and re-run the gates on a child whose
  code changed. When the parent merges, retarget the child to `main`
  (`gh pr edit --base main`) and merge `main` into it. Branches cut from an
  old `main` in parallel end up with conflicts and broken behavior to sort
  out at merge time. Make independent branches only when the user asks.
- **Log what you notice but don't do.** A possible bug, a follow-up, a doc
  that disagrees with the code, a review suggestion left for later: add it to
  [docs/backlog.md](docs/backlog.md) in your current branch rather than
  fixing it outside your change's scope or forgetting it. Check the backlog
  for related items when you start work, and delete an item in the PR that
  fixes it.

## Before you open a PR

1. **Classify the change** (see [CONTRIBUTING.md](CONTRIBUTING.md#change-classes)):
   Fix, Extension, or Architecture / UX. If it is Architecture / UX -- audio
   routing or processing model, real-time model, protocol or sync model,
   lifecycle or topology, project format, the UI's overall structure, the
   principles, or the gates. During the **build phase**
   ([RFC 0005](docs/rfcs/0005-build-phase.md)) an RFC is optional: just
   build it, and write a short RFC from `docs/rfcs/0000-template.md` only
   when a design note helps.
2. **Validate through real interfaces** and keep the commands and output
   (CLI against a daemon in an isolated data dir, `4s render`, UI tests,
   `virtual_block`).
3. **Commit, then run `scripts/gates.sh`.** Fix what it reports and re-run
   until it passes. Do not edit the review output. For a stacked change
   without a PR yet, run `REVIEW_BASE=origin/<parent> scripts/gates.sh`;
   once its PR exists, the review uses the PR's base (found with `gh`;
   without it, set `REVIEW_BASE`).
4. **Open the PR with the template** (`--base <parent>` when stacked),
   pasting `.gates/report.md` and your validation evidence. Put follow-ups
   in [docs/backlog.md](docs/backlog.md), not only in the PR body.

## If you are the independent reviewer

Follow [docs/review/reviewer.md](docs/review/reviewer.md) only. You have no
context from the author by design. Review the given diff against the
principles and docs, stay read-only, and end with the required
`REVIEWED_SHA` / `DIFF_SHA256` / `CHANGE_CLASS` / `VERDICT` lines.
