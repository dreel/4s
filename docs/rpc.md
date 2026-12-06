# RPC Layer

Status: implemented (protocol version 2, RFC 0004). Run `4s methods` for the live method list.

## Decision

- **Protocol**: JSON-RPC 2.0.
- **Transport**: WebSocket, used by the CLI, the UI, and (later) daemon-to-daemon
  links (see [topology.md](topology.md)). Listens on `127.0.0.1:4440` by
  default; see "Remote operation" below.
- **Server**: a small hand-rolled JSON-RPC layer on `tokio-tungstenite`
  (`crates/daemon/src/server.rs`). We started with `jsonrpsee` as the plan but
  went hand-rolled so that the API is one typed `Request` enum: that gives us
  generated TS method types and a mechanical CLI parity test for free (below),
  with less dependency surface.
- **Types**: defined once in Rust, generated for TypeScript with `ts-rs`.

## Single source of truth

- `crates/protocol` holds every request, response, event, state, and project
  type, using `serde`.
- Every method is declared exactly once, in the `api!` macro in
  `crates/protocol/src/api.rs`. The macro generates the `Request` enum, the
  `METHODS` list, and the TypeScript `Methods` map (method -> params/result).
- The daemon and the CLI depend on `protocol` directly.
- `cargo run -p fours-protocol --bin gen-bindings` writes:
  - `ui/src/generated/*.ts` -- one file per type, plus `methods.ts`.
  - `schema/4s.schema.json` -- JSON Schema for requests, events, snapshots,
    and project files. This is the language-neutral contract; any TS runtime
    validators (e.g. Zod) must be generated from it, never hand-written. It
    also lists the method classes (`read_only_methods`: not journaled;
    `batchable_methods`: what `batch` accepts), from `Method::read_only` /
    `Method::batchable` in `crates/protocol/src/api.rs`, which the daemon
    journals by and the in-app assistant allows `rpc` calls by.
- Generated files are committed; `scripts/check.sh` regenerates them and fails
  if anything changed.
- **The doc comments are the API's documentation** for every reader: `4s
  methods`, the schema, and the in-app assistant's `describe`, which agents
  read instead of the code. So a param's doc says what its values mean
  (drum step levels are 0 off, 1 on, 2 accent; a clip event's velocity is
  MIDI 1..127, `note.on`'s is 0..1), and the range the daemon enforces
  goes in the schema too, as `#[schemars(range(...))]` /
  `#[schemars(length(...))]`. A doc may name a constant in backticks
  (`` `PPQ` ``); gen-bindings writes its value next to it in the schema
  (`` `PPQ` (96) ``) from `crates/protocol/src/doc_constants.rs`, and fails
  on a name that table does not know. Prefer that to writing the number,
  which drifts.

## Wire format

Request: `{"jsonrpc": "2.0", "id": 1, "method": "param.set", "params": {"path": "mixer.2.volume", "value": 0.35}}`

Events are notifications: `{"jsonrpc": "2.0", "method": "event", "params": {"seq": 42, "origin": "cli", "event": {"type": "param_changed", "path": "mixer.2.volume", "value": 0.35}}}`

Missing `params` are treated as `{}`. Error codes: -32700 parse, -32600 invalid
request, -32601 unknown method, -32602 invalid params, -32000 failed,
-32001 unauthorized, -32002 unanswered (a bridge forwarded the request and
lost the answer: it may or may not have been applied).

## API shape

### Structural methods

Explicit methods for things that are not a single parameter: transport
(`transport.play/stop/locate`), recording (`transport.record`, RFC 0008),
devices (`device.*`, RFC 0010: the registry of every device type, and
audio effects added to, moved in, and removed from insert chains; return
buses are channels added with `kind: "return"`, fed by the
`mixer.<n>.send.<m>` parameters; modulators sit in the rack and
`mod.route` / `mod.unroute` connect their outputs to continuous
parameters; `sampler.load` reads an audio file on the engine host, or a
region of one, into a pad, RFC 0011; `sample.upload` sends a file from a
client in chunks (the last answer has the file's SHA-256; given a `hash`,
bytes that do not have it are refused), and a load of it is journaled as
the load of the stored file; `preview.begin` / `preview.status` /
`preview.commit` / `preview.cancel` hold this daemon's clients' edits
back from the jam and the journal until they are sent as one
`preview.apply` (RFC 0015: one change and one undo step, all or nothing;
a bridge's send is answered once its op is in); `blob.get` reads a sample file by its
SHA-256, a chunk at a time (RFC 0014 phase 5: a jam's bridges fetch the
samples its state names with it; on a bridge, `sampler.load` sends the
file to the authority first); `sample.info` and `sample.peaks` describe a file and its waveform,
`sample.analyze` its tempo, bar grid, key and sections (the analysis
runs off the core lock; a first decode does not yet), and
`sample.play` / `sample.stop` audition a region outside the mix),
the
song (`song.*`: each track's arrangement, RFC 0008, and `song.back`
from launched clips, RFC 0009), the
instrument graph (`instrument.*`, `channel.*`,
`route.set`), clips (`clip.*`: timed note events, RFC 0007; `clip.lane.set` /
`clip.lane.remove`: automation lanes, RFC 0010, whose live values, and
modulation's, are `moving` in the snapshot, the `moving` event, and
`param.get`; `clip.update`
removes and adds in one step, and is how recorded takes are journaled;
`clip.quantize` takes `events` to quantize only those notes, as
`4s clip quantize --notes` does;
`clip.new/duplicate/rename/delete/select` manage each instrument's pool,
`clip.launch` loops a clip on its track instead of its arrangement, from
the next `transport.launch_quantize` boundary while playing,
and the others take an optional `clip`, default the selected one),
`batch` (several requests as one journal entry and undo step) and their step
views (`step.get` / `step.set`: any clip through its instrument's note
layout at a resolution, RFC 0009; the older `pattern.*` drum and note
steps),
auditioning (`voice.trigger`), the controller (`controller.*`;
`controller.set_mode` also takes `grid`, steps or launch, and a pitched
focus's `base_note`), MIDI (`midi.*`),
seats and their bindings (`seat.*`, RFC 0007), undo and the journal
(`history.*`, including connection-scoped undo groups
`history.group_begin` / `history.group_end`, see
[journal.md](journal.md#undo-groups); `journal.get`, `journal.export`), projects (`project.*`,
including `project.import` to load a project sent inline), rendering
(`render.offline`), status (`engine.status`), and the
daemon itself (`daemon.info`, `daemon.shutdown`; see [lifecycle.md](lifecycle.md)).

### Generic parameters

Everything that is a value is a parameter with a stable path, e.g.
`transport.tempo`, `song.loop`, `drums.kick.decay`, `bass.cutoff`,
`mixer.2.volume`, `mixer.master.volume`. Three methods cover them all:

- `param.list {prefix?}` -- the registry: path, label, kind (continuous /
  integer / toggle) with range, default, unit.
- `param.get {path}`
- `param.set {path, value}` -- clamped to range; returns the applied value.
  While the caller records a take, the move also goes into the playing
  clip's automation lane (RFC 0010).

Clients build their controls from the registry, so new parameters appear in
the UI and CLI without client changes. See [engine.md](engine.md) for the
current parameter set.

### Events and sync

- `events.subscribe {types?}` starts `event` notifications (optionally
  filtered by type); `events.unsubscribe` stops them.
- Every event has a `seq`. `state.get` returns a snapshot with the current
  `seq`. Clients **subscribe first, then fetch the snapshot**, then apply only
  buffered events with `seq` greater than the snapshot's -- nothing is missed or
  applied twice. The UI does exactly this on every (re)connect.
- `reset` (project loaded/new), `graph` (instruments, channels, or routes
  changed, so parameters may have been added or removed), and `lagged`
  (subscriber fell behind) mean "refetch `state.get`" (and `param.list` for
  `graph` and `reset`).
- Pattern and trigger events name their instrument (`step_changed`,
  `pattern_changed`, `notes_changed`, `trigger`), so clients know which
  instrument an edit or hit belongs to. `clip_changed` carries a whole clip
  after any edit to it (`clip_deleted` when one goes), `track` a pool,
  selection, or arrangement change, `located` a new song start point,
  `take_notes` the notes a take has not written yet (for drawing them),
  `seats` the seats and who sits where, and `record`
  the recording state (a take running, and the next take's settings), which
  is also in the snapshot. Record settings are shared by everyone on the
  engine (session state, not saved), and one take runs at a time.
- **Connection-scoped state: held notes and seats.** `voice.note_on` (and
  a note-on sent with `midi.input`) holds a note for the calling connection
  until it sends the note-off for that note, or until the connection closes
  (the daemon then releases it). Other connections cannot release it. A
  connection also sits in a seat (RFC 0007): `session.hello` joins the seat
  matching its `user` if exactly one does (and returns `choose_seat` when
  the user should be asked), and `seat.claim` / `seat.create` /
  `seat.leave` change it. Seat edits without a `seat` act on the caller's.
  Everything else is shared. A bridge must therefore track holders per
  local client (see [topology.md](topology.md)).
- High-rate events: `playhead` (per step), `trigger` (per hit), `meters`
  (~30 Hz, suppressed while silent), `moving` (~30 Hz while modulation or
  automation moves anything, which an LFO route does even while stopped;
  once when it stops). JSON is fine at these
  rates.

## Parity guarantees

Enforced mechanically:

- **CLI coverage**: `cli_covers_every_method` (in `crates/cli`) parses a list of
  real CLI commands, maps them to `Request`s, and fails if any method in
  `METHODS` has no dedicated CLI command. `4s call <method> <json>` additionally
  reaches any method generically.
- **Codegen check**: `scripts/check.sh` regenerates TS types and the schema and
  fails on any diff.
- **Wire-format tests** in `crates/protocol` pin the JSON shape of requests,
  events, and project files.
- **End-to-end**: `scripts/e2e-cli.sh` drives a real daemon only through the
  CLI; `ui/e2e` drives the real Electron app and verifies results over RPC (and
  vice versa).

## Remote operation

The engine may run on a different machine from its clients (see
[topology.md](topology.md)). The protocol never assumes a shared machine.

Implemented:

- **Listen address**: `4sd --listen ADDR`. Default `127.0.0.1:4440`; a
  non-loopback address without a token logs a warning.
- **Auth**: `4sd --token T` (or `FOURS_TOKEN`) requires `session.hello` with
  that token before any other call (browser WebSockets cannot set headers).
  Encryption: use Tailscale or an SSH tunnel for now; native `wss://` later.
- **Version handshake**: `session.hello` carries `protocol_version`; a
  mismatch is refused.
- **Identity**: `hello` carries a client name; events carry `origin` (client
  name, `midi:<port>`, or `engine`). `hello` may also carry a `user`, which
  owns the connection's undo history (default: the engine host's user); see
  [RFC 0006](rfcs/0006-journal-and-undo.md).
- **Journal**: every request that could change state is journaled with its
  user, origin, and changes (`journal.get`, `journal` events); MIDI input is
  journaled as its equivalent RPC.
- **Resync**: snapshot + sequence-numbered events, as above.
- **Files**: projects and renders are engine-side paths; relative paths
  resolve under the daemon's data dir.

- **Jams** (RFC 0014): `session.hello` says the daemon's `role`
  (`authority` or `bridge`), and a daemon joining as a bridge says
  `role: "bridge"` (not enforced yet). Bridges use `replica.follow`, `replica.submit`, and
  `replica.ping` on the authority, and receive `replica_op` and
  `replica_hash` events; see the RFC's "Phase 2 as built".
  `clock.ping` (`4s clock`) gives a daemon's session clock, and a bridge's
  link calls it on the authority with `sent` to estimate its offset; ops
  that change the transport or tempo carry `timing` (when, on the
  authority's clock), and `jam.delay` sets the playout delay; see "Phase 3
  as built". `perf.event` (`4s perf`) plays a live note, or moves a knob
  (`kind: "param"`), stamped with when it was played; the authority sends
  players' events to bridges as `perf_event` events, and each replica but
  the source plays them at `t + D`. A knob's moves reach the bridges'
  state as one op when it is still (a `param.set` stays an edit: one op;
  with `gesture: true`, as the app's knob and fader drags send it, it is
  such a move). On a bridge, set-like edits are shown at once and sent
  on (phase 4, see "Phase 4 as built"): their answer is the bridge's own
  result; a `rollback` event says when one came back with other values.
  A `preview` event carries this daemon's preview status (RFC 0015)
  whenever it changes: begun, an edit held, a conflict, sent, cancelled.

## Alternatives considered

- **jsonrpsee**: mature, but we get stronger typing and parity checks from a
  single `Request` enum, and the server is ~200 lines. Revisit if we need
  HTTP transport, batching, or other features it provides.
- **Protobuf + gRPC/Connect**: schema-first and language-neutral, but heavier
  tooling, awkward mapping to Rust enums, binary by default, and needs a proxy
  or Connect for Electron renderers. Revisit if we need clients in other
  languages.
- **rspc / specta-based RPC**: nice ergonomics but uneven maintenance and
  Tauri-oriented.
- **OSC as the primary API**: untyped. Planned instead as a future bridge that
  maps OSC addresses onto parameter paths (e.g. for TouchOSC or Max).
