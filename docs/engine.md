# Engine

Status: v4 (RFC 0004, RFC 0007, RFC 0008 phases A and B, RFC 0009 phase 1). Instruments added and removed at runtime (a
TR-808-style drum machine and a TB-303-style bass synth), each played by a
clip of timed note events on a shared tick clock with swing, and a
multi-channel stereo mixer. Code: `crates/engine`.

## Structure

- `Engine` (`engine.rs`) owns a fixed table of instrument slots
  (`MAX_INSTRUMENTS` = 16), a fixed pool of mixer channels (`MAX_CHANNELS` =
  32), the routes between them, one clip per slot, the tick clock, and the
  global parameters.
  `render()` and `apply()` are real-time safe: no allocation, frees, locks,
  or I/O.
- `Instrument` (`instrument.rs`) is the trait every instrument type
  implements: outputs (each mono or stereo), parameters,
  `note_on`/`note_off` (its only input; a drum machine maps GM notes to
  voices; `note_on` gets the session sample the note starts on, and
  anything random in it, noise, is reseeded from a hash of the
  instrument's id, the note, and that sample: RFC 0014), and block `render` into
  preallocated output buffers (at most `MAX_BLOCK` = 256 frames per call).
  `instrument::make`, `params`, and `outputs` describe each type.
- `RtEngine` (`rt.rs`) wraps the engine for the audio thread. The control side
  talks to it only through lock-free SPSC ring buffers (`rtrb`): `Command`s
  in, `Feedback` out, and a return ring for removed instruments.
- **Cells and timed commands** (RFC 0014). The engine renders in cells of
  `CELL` = 64 frames aligned to its sample clock (its session clock; for
  now counted from engine start), whatever block size the audio device or
  an offline render asks for: it renders whole cells and hands them out,
  so it runs at most a cell ahead (up to 1.3 ms at 48 kHz, which recording
  counts as output latency). Inside a cell, blocks split only at ticks and
  at **timed commands**: `Engine::schedule(at, cmd)` (or
  `EngineLink::timed`) applies a command at session sample `at`, at its
  exact frame and before a tick on the same frame; commands on the same
  sample apply in the order they were scheduled. Untimed commands apply
  at the next cell, as before at the next block. So the same state and
  timed events render the same samples at any buffer size:
  `4s render --block-size N --block-offset K` and
  `scripts/e2e-determinism.sh` check it. Offline renders play `--input`
  notes as timed commands. Blocks of at most 64 frames run the per-block
  work (modulation, automation, each slot and effect) more often than
  blocks up to `MAX_BLOCK` did; a 64-bar render of drums, an eight-note
  poly chord, two LFO routes, a delay, and a reverb took the same time
  before and after (about 1.2 s for 128 s of audio, release build).
- **Jam timing** (RFC 0014 phase 3). `Command::Rate` runs the sequencer
  and the beat clock up to 0.1% faster or slower than the sample clock (a
  bridge's PLL); the beat so far stands and the new rate counts from
  then. `Command::BeatAnchor` and `Command::LfoAnchor` put the synced
  LFOs' beat clock and a free LFO's phase where a jam's authority has
  them, and the engine reports its own as `Feedback::BeatAnchor` /
  `Feedback::LfoAnchor` when they change. `Command::NoteFrom { at }` says
  the next note was played at session sample `at` (a key's driver
  timestamp, a jam player's stamp): its `Feedback::Live` places it there,
  so a take records it where it was played, however late it is applied.
- **Adding and removing instruments.** The daemon builds the
  `Box<dyn Instrument>` on the control side and sends it in
  `Command::AddInstrument`. `RemoveInstrument` takes it out of its slot and
  the audio thread pushes it onto the return ring (`RETURN_CAPACITY` = 64);
  the daemon's feedback thread drops it. The daemon never has more removals
  in flight than the ring holds, so the push always has room.
  `crates/engine/tests/no_alloc.rs` checks that the audio thread makes no
  heap operations while instruments are added, routed, played, and removed.
- `offline.rs` renders a `RenderSpec` (a copy of the daemon's graph,
  parameters, and patterns) faster than real time to WAV and analyzes it
  (peak, RMS, per-side levels, onset times). Used by `render.offline`.
- The daemon keeps the authoritative state and forwards every change to the
  engine; the engine never decides state on its own except the playhead.

## Signal flow

```
 808 "drums"                                  Mixer
  kick  level pan mute [main]---+
  snare level pan mute [main]---+--> ch 1 "Drums" (stereo source) --+
  ...                           |                                    |
  hat   level      mute [ch 2]-------> ch 2 "Hat"  (mono source)  ---+--> master
                                                                     |    (soft clip)
 303 "bass"  out ------------------> ch 3 "Bass"  (mono source)  ---+
```

Per block of up to a cell (blocks also split at ticks and timed commands):

1. Each instrument renders its outputs.
2. Each routed output is summed into its channel with its own pan law:
   **constant-power pan** for a mono source (`L = cos a`, `R = sin a`, -3 dB
   per side at center), **balance** for a stereo source (unity at center;
   moving to one side attenuates only the other). Both use the channel's
   `pan`.
3. Each channel runs its **insert chain** of audio effects (RFC 0010; up to
   `MAX_INSERTS` = 8, in order), then applies its fader (squared taper) and
   mute/solo, and is metered (post fader, left and right peaks).
4. Track channels send post-fader to **return** channels
   (`mixer.<n>.send.<m>`, ramped per block, through the return's balance);
   returns then run their chains and faders like any channel, after every
   track (so a send never feeds itself). Track solos gate the tracks and
   return solos the returns: soloing a track keeps the returns (its sends
   reach them); soloing only returns plays just them, the tracks still
   sending but their dry signal leaving the master.
5. Channels sum into the master, which runs its own insert chain, then
   applies its fader and a soft clipper above 0.8.

Gains and pans are smoothed (10 ms) to avoid clicks. Outputs that are not
routed are silent, except an 808 voice's direct out: unrouted, the voice
plays through the 808's main mix ("normalled", like a hardware individual
out). Routing a direct out takes the voice out of the main mix. Its `level`
and `mute` still apply; its `pan` is bypassed (the channel pans it).

With default settings a voice plays at the same level as before RFC 0004:
level 0.8 -> constant-power pan -> balance at unity -> fader at unity.

## Audio effects

Effects (`crates/engine/src/effect.rs`, RFC 0010) are built on the control
side (`effect::make`, which allocates any buffers), sent in with
`AddEffect` into one of `MAX_EFFECTS` = 64 slots, placed in chains with
`SetChain`, and handed back to be dropped with `RemoveEffect`. Each renders
its wet signal in place on the stereo bus; the engine keeps the dry copy
and applies the two parameters every effect has first: `<id>.bypass` (a
bypassed effect fades out and then does not run) and `<id>.mix` (dry/wet,
smoothed).

| Type | Parameters (after `bypass`, `mix`) | Default mix |
|------|-------------------------------------|-------------|
| `filter` | `mode` (0 low, 1 band, 2 high pass), `cutoff` (0..1, 20 Hz..20 kHz), `resonance` | 1.0 |
| `delay` | `sync` (on), `division` (1/32, 1/16, 1/8t, 1/8, 1/8d (default), 1/4, 1/4d, 1/2, 1 bar), `time` (free: 1 ms..2 s), `feedback` (0..0.95), `pingpong`, `damping` (a low-pass in the feedback path) | 0.35 |
| `reverb` | `size`, `damping`, `width` (Freeverb's eight combs and four all-passes per side) | 0.3 |
| `compressor` (default id `comp`) | `threshold` (-60..0 dB), `ratio` (1..20), `attack` (0.1..100 ms), `release` (10..1000 ms), `knee` (0..24 dB, soft), `makeup` (0..24 dB), `sidechain` (0: its own input; `n`: channel `n`) | 1.0 |

**Sidechains** (RFC 0012). After the instruments are summed into channels
and before any chain runs, the engine copies each active track channel's
bus (its instruments, panned, before its inserts and fader) into a
preallocated key buffer. An effect whose `sidechain()` names a channel is
rendered with `process_keyed` and that channel's key; any other effect's
key is its own input. So a muted kick channel still ducks a compressor
keyed by it, and mixer order does not matter. A return (fed by sends while
the chains run) or a missing channel keys silence; removing a channel sets
the sidechains that named it back to 0. A compressor's detector follows
the louder side of its key; its gain reduction (dB, smoothed by attack and
release) is reported per effect slot with the meters (`reduction` in the
`meters` event).

## Modulators

Modulators (`crates/engine/src/modulator.rs`, RFC 0010) sit in
`MAX_MODULATORS` = 8 slots, built and dropped on the control side like
effects. At the start of every rendered block each one advances, and every
**modulation route** (`MAX_MOD_ROUTES` = 64, set by `SetModRoute`) moves its
target to its **base** (the value last set on it with `SetParam`) plus the
sum of its routes' `depth x range x output`, clamped to its range, through
the same `set_param` path as any change. Clearing a route (or removing its
modulator) puts the target back at its base.

- `lfo`: four LFOs (`<id>.<k>.shape`: sine, triangle, saw up, saw down,
  square, sample and hold; `sync` (on) with `division` (1/16 .. 4 bars,
  default a bar) on a beat clock that runs from play (it does not follow
  a loop's wrap or a locate while playing, so a period that does not divide
  the loop drifts across passes), or a free `rate`
  (0.01..20 Hz); `phase`). Outputs `<id>.1` .. `<id>.4`, -1..1.
  Each value is taken at its block's start. Both clocks are functions of
  the session sample (RFC 0014), not sums of blocks: the beat clock from
  play's sample and the tempo (re-anchored when the tempo changes), a
  free LFO's cycles `rate x session time` from the session's start
  (re-anchored when its rate changes, so turning `rate` does not jump the
  phase). Sample and hold takes a hash of (LFO, cycle) per cycle, so cycle
  N has the same value whatever ran before.

## Automation lanes

Each clip-table entry holds up to `MAX_LANES` = 8 **automation lanes**
(`SetLane`, `SetLanePoint`; RFC 0010): a target, its range, its value set
by hand, and up to 64 (tick, value) points. Every block, after
modulation, each track playing a clip writes that clip's lanes' values at
its playhead (linear between points), so automation overrides modulation
on the same target. A target no playing lane covers goes back to its
value set by hand (`SetParam` keeps it current, as it does a route's
base).

## Instruments

### `tr808` (default id `drums`)

Eight voices synthesized from oscillators, noise, filters, and envelopes --
no samples. Outputs: a stereo main, plus one mono direct out per voice
(`drums.kick`, ...). Each voice has three sound macros, interpreted per
voice, and an internal mix strip:

| Voice | Synthesis | tune | decay | tone |
|-------|-----------|------|-------|------|
| kick | sine with fast pitch sweep (49 Hz base), click, drive | pitch | body length 0.15-2 s | click + drive |
| snare | two sines (180/330 Hz) + high-passed noise | pitch | body + snares | snappy (noise vs body) |
| clap | band-passed noise, 4 rapid bursts + tail | filter pitch | tail length | filter brightness |
| closed_hat | 6 square "metal" oscillators -> band-pass -> high-pass | pitch | 30-250 ms | band-pass center |
| open_hat | same source, longer; choked by closed_hat | pitch | 0.25-1.6 s | band-pass center |
| low_tom / high_tom | sine (95/155 Hz) with pitch drop + noise | pitch | 0.15-1.2 s | noise amount |
| cowbell | two squares (540/800 Hz) -> band-pass, two-stage env | pitch | tail length | band-pass center |

Each voice is monophonic: retriggering restarts it (as on the 808). Pattern:
step levels per voice, 0 off, 1 on (velocity 0.7), 2 accent (velocity 1.0).

### `tb303` (default id `bass`)

A monophonic bass synth: band-limited (PolyBLEP) saw or square into a 4-pole
resonant ladder lowpass (24 dB/oct, tanh stages), and a VCA.

- The filter envelope decays from the `env_mod` depth over `decay` (accented
  notes always use the shortest decay, as on the 303).
- Accented notes play louder and add an accent sweep to the filter. The
  sweep comes from a smoothed "capacitor", so consecutive accents build up.
- A note sounds until its note-off: from its clip (a step's note is half a
  step long), a MIDI key, `voice.note_on`, or `4s key C2 --for 1`. Velocity
  only selects accent, at 0.95 (121) and up, as on the 303.
- A note that starts while another is held glides in (~60 ms) without
  retriggering the envelopes: a **slide** step is a note held one tick past
  the next step's start. Releasing the sounding note glides back to the last
  one still held (last-note priority). The clip's notes and keys share this
  stack; stopping the transport releases only the clip's notes. Notes are
  keyed by pitch: a clip note ending on the same pitch as a held key ends
  that key's note too (and the other way round).
- Output: one mono main.

Pattern: per step either a rest or `{note, accent, slide}` (MIDI note,
12-108). String form (CLI, project files): space-separated tokens, `C2` note
(C4 = MIDI 60), `!` accent, `~` slide, `-` rest, e.g.
`"C2! - C2 D#2~ G2 - C2 -"`.

### `poly` (default id `synth`)

An eight-voice analog-style polyphonic synth (`crates/engine/src/poly.rs`),
one stereo output.

- **Voice:** two oscillators (`osc1_wave`, `osc2_wave`: 0 saw, 1 square,
  2 triangle, 3 sine; saw and square band-limited with PolyBLEP), oscillator
  2 at `osc2_tune` (-24..24 st) and `osc2_fine` (-50..50 ct, default +7)
  mixed in at `osc2_level`, plus white `noise` (each voice's own,
  reseeded by every note); then a resonant 12 dB
  state-variable low-pass per side (`cutoff` 0..1 = 20 Hz..18 kHz,
  `resonance`), and an amp.
- **Unison:** every oscillator is a pair detuned apart by `detune` (up to
  25 cents each way); `width` pans the pair's sides apart, so a single note
  is already stereo.
- **Envelopes:** ADSR for the filter (`f_attack`, `f_decay`, `f_sustain`,
  `f_release`; it opens the cutoff by up to 6 octaves times `env_amount`)
  and for the amp (`attack`, `decay`, `sustain`, `release`). Stage times
  are 0..1, mapped exponentially to 1 ms..10 s (0.5 is 100 ms). Attack is
  linear; decay and release fall exponentially. A retriggered or stolen
  voice keeps its oscillator phases and its envelopes start from where they
  are, rather than jumping to silence.
- **Velocity:** `velocity` (0..1) is how much a note's velocity scales its
  level and its filter envelope; 0 plays every note the same.
- **LFO:** one sine shared by all voices at `lfo_rate` (0..1 = 0.1..20 Hz,
  free running): `vibrato` (up to a semitone) and `lfo_cutoff` (up to 2
  octaves). Bigger modulation goes through an `lfo` device (RFC 0010).
- **Voices:** 8. A note already sounding retriggers its own voice; a new one
  takes a free voice, else the oldest released one, else the oldest. A
  note sounds until its note-off (a clip note's length, a key) and then
  releases. Pitch bend moves every voice. Pitches, the LFO, and filter
  coefficients update every 16 frames.
- Overall `level`, then a soft clip. Knob pages: Oscillators, Filter, Amp.

Its note layout is pitched and not mono: the step view shows a row per
pitch (C3..C5, widened to the clip's notes), so a chord is several notes on
one step; the piano roll and a keyboard play it the same way. Its clips are
saved as events.

### `sampler` (default id `sampler`, RFC 0010)

- 16 pads; pad k plays on note `35 + k` (GM drum notes from 36, as its note
  layout's rows), so the step view and the Block treat it as a drum
  machine. Polyphonic (16 voices, the quietest stolen), linear
  interpolation, one stereo output.
- Per pad (`<id>.<k>.*`): `gain`, `pan`, `tune` (-24..24 st), `start` and
  `end` (0..1 of the sample), `attack` (to 0.5 s), `release` (to 2 s),
  `oneshot` (on: plays to the end; off: a held note releases), `choke`
  (0 none, 1..8: a pad stops the others in its group). `gain`, `tune`,
  `start`, `end`, `attack`, and `oneshot` are read when a note starts (a
  knob or an LFO on them changes the next notes); `pan` and `release`
  follow while a note plays.
- Samples are decoded (8/16/24/32-bit integer or 32-bit float WAV, mono
  doubled) and resampled to the engine rate on the control side, sent in
  with `SetSample` as shared buffers, and handed back to be dropped when
  replaced; at most 60 s each.

## Sequencer

- One shared clock: 96 ticks per quarter note (`PPQ`), 24 per 16th step
  (`TICKS_PER_STEP`), on the song timeline: the transport always plays the
  arrangement from the locate point (RFC 0009), and `Feedback::Step`
  reports each step of the song position.
- Swing (`transport.swing` 0..1) delays every second 16th of the song
  position: each pair keeps its length and the first note takes 50%..75%
  of it. Ticks inside a step are spaced evenly.
- **Clips** (RFC 0007): up to `MAX_EVENTS` = 1024 events `{tick, len,
  note, velocity}`, each clip looping at its own length (1 tick to 64
  steps; one bar by default). On every tick the engine releases the notes
  that end there, then starts the events that begin there,
  sample-accurately inside audio blocks.
- Clip storage is preallocated per slot; the daemon edits it with
  `ClearClip`, `AddEvent`, `RemoveEvent`, and `SetClipLength` commands, so
  nothing is allocated or freed on the audio thread.
- **Recording** (RFC 0008): live notes (keys, pads, `voice.*`) emit
  `Feedback::Live` with the song tick the player heard (fractional, output
  latency removed, negative during a count-in). The daemon's take
  (`crates/daemon/src/core/record.rs`) writes them into the clip once per
  loop pass, quantized toward the record grid by its strength.
- **Metronome**: a click (1.5 kHz on the downbeat, 1 kHz on other beats)
  mixed after the master fader and its meter, while `metronome.on`, and
  always during a count-in. `Play { count_in }` runs whole bars of clicks
  before tick 0.
- **Clip table and the song** (RFC 0008 phase B): clips live in one
  preallocated table (`MAX_CLIPS` = 256, each `MAX_EVENTS`) shared by all
  slots; each slot has up to `MAX_PLACEMENTS` = 256 placements `{start,
  length, offset, clip}`. Each slot plays the placement under the song
  position, from `offset` into its clip and looping at the clip's length;
  its notes end with the placement. Play starts from the locate point
  (`Locate`), and at the song's end (the last placement's end) loops the
  whole song (`song.loop` 1), loops bars `song.loop_start..song.loop_end`
  when the playhead reaches the range's end (2), or reports `SongEnd` (0)
  and the daemon stops (unless recording, which goes on past it, or a slot
  plays a launched clip).
- **Clip launching** (RFC 0009): `Launch { slot, clip, now }` makes a slot
  loop a clip instead of its placements (or, with no clip, go back to
  them). While playing it waits in the slot's preallocated state for the
  first tick whose song position is a multiple of
  `transport.launch_quantize` (none, a beat, a bar, two, four), or the
  next tick with `now`; stopped or counting in, it lands at once, and
  every launched clip starts from its beginning when play starts. A
  launched clip loops from the tick it started, whatever the song does (a
  loop's wrap or a locate does not move it); a switch ends the slot's clip
  notes and reports `Feedback::Launched { slot, clip, tick }`, from which
  the daemon knows where the clip is (playheads, recording).
- Step patterns are views over clips (`crates/protocol/src/clip.rs`): a
  drum step is an event on the step's first tick at the voice's GM note,
  velocity 89 (on, 0.7) or 127 (accent), one step long; a 303 step is an
  event half a step long, and a slide holds one tick past the next step, so
  the next note starts while it is held and glides.

## Parameters

| Path | Range | Default |
|------|-------|---------|
| `transport.tempo` | 20-300 bpm | 120 |
| `transport.swing` | 0-1 | 0 |
| `mixer.master.volume` | 0-1 | 0.8 |
| `metronome.on` | toggle (not undone) | off |
| `metronome.level` | 0-1 (squared taper) | 0.6 |
| `song.loop` | 0 off, 1 the song, 2 bars (integer) | 1 |
| `song.loop_start` / `song.loop_end` | bars from 0, end exclusive (integer) | 0 / 4 |
| `transport.launch_quantize` | 0 none, 1 a beat, 2 a bar, 3 two bars, 4 four bars (integer) | 2 |
| `mixer.<n>.volume` | 0-1 (squared taper) | 1.0 (unity) |
| `mixer.<n>.pan` | -1..1 (pan for mono sources, balance for stereo) | 0 |
| `mixer.<n>.mute` / `.solo` | toggle | off |
| `mixer.<n>.send.<m>` | 0-1, track channel `n` to return `m` (post-fader) | 0 |
| `<drums>.<voice>.tune` | -12..12 semitones | 0 |
| `<drums>.<voice>.decay` | 0-1 | per voice |
| `<drums>.<voice>.tone` | 0-1 | 0.5 |
| `<drums>.<voice>.level` | 0-1 (squared taper) | 0.8 |
| `<drums>.<voice>.pan` | -1..1 | 0 |
| `<drums>.<voice>.mute` | toggle | off |
| `<bass>.tune` | -12..12 semitones | 0 |
| `<bass>.waveform` | toggle (off saw, on square) | off |
| `<bass>.cutoff` | 0-1 (exponential, ~40 Hz-6 kHz) | 0.4 |
| `<bass>.resonance` | 0-1 | 0.5 |
| `<bass>.env_mod` | 0-1 (up to 5 octaves) | 0.5 |
| `<bass>.decay` | 0-1 (0.2-2 s) | 0.4 |
| `<bass>.accent` | 0-1 | 0.5 |

`<drums>` and `<bass>` stand for an instrument's id. `n` is a channel number
(1-32), stable while the channel exists. The registry (`param.list`) is
rebuilt whenever instruments or channels change.

## Audio output

`4sd` opens the default output device via `cpal` (f32, i16, or i32 formats)
and builds the engine at the device's sample rate. With `--no-audio`, or if
the device cannot be opened, a "null" backend runs the engine paced to real
time so sequencing, events, and LEDs still work headless.

After the master (and its meter) come two things that are not part of the
mix: the metronome's click, and an audition (`Command::Preview`, RFC 0011),
a sample played once at a fixed level with short fades, handed back to the
control side when replaced.

## Extending

New instrument types implement `Instrument` and are listed in `instrument.rs`
and `InstrumentType`. See the "Add an instrument type" recipe in
[extending.md](extending.md).
