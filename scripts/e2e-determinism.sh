#!/usr/bin/env bash
# The engine is a pure function of state plus timed events (RFC 0014,
# phase 1): the same project and live input render bit-identical audio at
# any buffer size and wherever the buffers start. Starts a headless 4sd on
# a random port in its own data dir and drives it only through the CLI.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || export PATH="$HOME/.cargo/bin:$PATH"
cargo build -q -p fours-daemon -p fours-cli

BIN=target/debug
TMP=$(mktemp -d)
export FOURS_DATA_DIR="$TMP/data"
unset FOURS_URL
export FOURS_USER=e2e
trap '"$BIN/4s" daemon stop --force >/dev/null 2>&1 || true; rm -rf "$TMP"' EXIT
s() { "$BIN/4s" "$@" >/dev/null; }
pass=0
check() { # check <description> <expected substring> <command...>
  local desc=$1 want=$2; shift 2
  local got; got=$("$@" 2>&1) || true
  if [[ "$got" == *"$want"* ]]; then pass=$((pass + 1)); echo "ok   $desc";
  else echo "FAIL $desc"; echo "  wanted: $want"; echo "  got: $got"; exit 1; fi
}

s daemon start --no-audio --no-midi --listen 127.0.0.1:0

# Drums with noise (snare, clap) and a poly synth with its noise up, a
# free sine LFO on its cutoff, a synced sample-and-hold on the drums' pan
# and a free one on the synth's resonance, and a delay with feedback.
s pattern set kick "X---x---X---x---"
s pattern set snare "----x-------x--x"
s pattern set clap "------x-------x-"
s pattern set closed_hat "x-x-x-x-x-x-x-xX"
s instrument add poly
s set synth.noise 0.5
s clip set synth "0:C4:96 96:E4:96 192:G4:48 288:B3:72"
s clip launch synth 1
s device add lfo
s set lfo.1.sync 0
s set lfo.1.rate 0.6
s mod route lfo.1 synth.cutoff 40%
s set lfo.2.shape 5
s set lfo.2.division 0
s mod route lfo.2 mixer.1.pan 50%
s set lfo.3.shape 5
s set lfo.3.sync 0
s set lfo.3.rate 0.7
s mod route lfo.3 synth.resonance 30%
s device add delay --on 2
s tempo 123
s set transport.swing 0.3

# Notes played live during the render land on frames that no block size
# here divides evenly.
INPUT="0.013:C3:0.3 0.7713:E3:0.5:120 1.31:G3:0.2 1.31:C4:0.25:60 2.9:D3:1"
render() { # render <name> <block args...>
  local name=$1; shift
  "$BIN/4s" --json render --bars 2 --tail 1 --to synth --input "$INPUT" --out "renders/$name.wav" "$@" >"$TMP/$name.json"
}
render b1024 --block-size 1024
render b64 --block-size 64
render b256 --block-size 256
render b100o37 --block-size 100 --block-offset 37
render b1024o1 --block-size 1024 --block-offset 1
render b64o63 --block-size 64 --block-offset 63
render b7 --block-size 7

same() { # same <reference> <names...>: every WAV bit-identical to the reference
  python3 - "$FOURS_DATA_DIR/renders" "$@" <<'EOF'
import hashlib, sys
d, ref, *rest = sys.argv[1:]
h = lambda n: hashlib.sha256(open(f"{d}/{n}.wav", "rb").read()).hexdigest()
want = h(ref)
diff = [n for n in rest if h(n) != want]
print(f"identical ({want[:12]})" if not diff else f"differ: {diff}")
EOF
}
check "it plays: drums and the synth" "triggers: 44 (drums 36, synth 8)" \
  "$BIN/4s" render --bars 2 --tail 1 --to synth --input "$INPUT" --out renders/look.wav
check "buffer sizes 64, 256, and 1024 render the same samples" "identical" same b1024 b64 b256
check "so do blocks that start elsewhere, and odd sizes" "identical" same b1024 b100o37 b1024o1 b64o63 b7
check "the take a render leaves does not depend on them either" "same take" python3 -c "
import json
a, b = (json.load(open('$TMP/' + n + '.json'))['recorded'] for n in ('b1024', 'b100o37'))
print('same take' if a == b and a else f'{a} vs {b}')"
check "a render reports nothing past its end" "all before the end" python3 -c "
import json, subprocess
r = json.loads(subprocess.check_output(['$BIN/4s', '--json', 'render', '--bars', '1', '--block-size', '1000', '--out', 'renders/end.wav']))
late = [t['time'] for t in r['triggers'] if t['time'] >= r['duration']]
print('all before the end' if r['triggers'] and not late else late)"
check "block sizes out of range are refused" "block_size must be 1..8192" "$BIN/4s" render --block-size 0

# A note's noise comes from the instrument, the note, and when it starts,
# not from what played before: a fresh voice of a noisy poly on a channel
# of its own sounds the same whether or not another note played earlier.
s instrument add poly --id pad
s set pad.noise 1
"$BIN/4s" --json render --bars 2 --tail 1 --to pad --input "0.1:C3:0.4 2.0:E3:0.5" --out renders/two.wav >/dev/null
"$BIN/4s" --json render --bars 2 --tail 1 --to pad --input "2.0:E3:0.5" --out renders/one.wav >/dev/null
from_two() { # the same samples from 2 s on, and not before
  python3 - "$FOURS_DATA_DIR/renders" <<'EOF'
import struct, sys
def frames(n):
    b = open(f"{sys.argv[1]}/{n}.wav", "rb").read()
    i = b.index(b"data") + 8
    return struct.unpack(f"<{(len(b) - i) // 4}f", b[i:])
two, one = frames("two"), frames("one")
start = 2 * 48000 * 2
print("same from 2 s" if two[start:] == one[start:] and two[:start] != one[:start] else "differ")
EOF
}
check "a note's noise does not depend on the notes before it" "same from 2 s" from_two

echo "all $pass checks passed"
