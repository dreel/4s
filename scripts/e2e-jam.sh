#!/usr/bin/env bash
# Jamming, phase 2 (RFC 0014): an authority and two bridges on localhost,
# each a headless 4sd in its own data dir on a random port, driven only
# through the CLI. Edits from every daemon end in the same state
# everywhere (same seq, same hash, bit-identical renders), through
# concurrent edits, a bridge killed and restarted, a lossy link, and a
# bridge that leaves.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || export PATH="$HOME/.cargo/bin:$PATH"
cargo build -q -p fours-daemon -p fours-cli

BIN=target/debug/4s
TMP=$(mktemp -d)
unset FOURS_URL FOURS_DATA_DIR FOURS_TOKEN FOURS_JOIN_TOKEN
# Who uses each daemon: the authority's host, and one person per bridge.
who() { case $1 in a) echo ann ;; b) echo bob ;; c) echo cat ;; esac; }
on() { # on <a|b|c> <4s args...>: run the CLI against that daemon, as its user
  local d=$1; shift
  FOURS_DATA_DIR="$TMP/$d" FOURS_USER="$(who "$d")" "$BIN" "$@"
}
s() { on "$@" >/dev/null; }
trap 'for d in a b c; do on $d daemon stop --force >/dev/null 2>&1 || true; done; rm -rf "$TMP"' EXIT
pass=0
check() { # check <description> <expected substring> <command...>
  local desc=$1 want=$2; shift 2
  local got; got=$("$@" 2>&1) || true
  if [[ "$got" == *"$want"* ]]; then pass=$((pass + 1)); echo "ok   $desc";
  else echo "FAIL $desc"; echo "  wanted: $want"; echo "  got: $got"; exit 1; fi
}
# The command's output once it has <expected> (polling up to 10 s): for
# what is on its way, so no check reads inside a timing window.
soon() { # soon <expected> <command...>
  local want=$1; shift; local got
  for _ in $(seq 100); do got=$("$@" 2>&1) || true; [[ "$got" == *"$want"* ]] && break; sleep 0.1; done
  echo "$got"
}
start() { # start <daemon> [4sd options...]
  local d=$1; shift
  on "$d" daemon start --no-audio --no-midi --listen 127.0.0.1:0 "$@" >/dev/null
}

# Until every daemon named reports the same seq and hash, and each bridge
# has checked that hash against the authority's at that seq.
agree() { # agree <daemons...>
  python3 - "$BIN" "$TMP" "$@" <<'EOF'
import json, os, subprocess, sys, time
bin, tmp, *ds = sys.argv[1:]
who = {"a": "ann", "b": "bob", "c": "cat"}
def status(d):
    env = dict(os.environ, FOURS_DATA_DIR=f"{tmp}/{d}", FOURS_USER=who[d])
    return json.loads(subprocess.check_output([bin, "--json", "jam"], env=env))
deadline = time.time() + 20
while True:
    st = {d: status(d) for d in ds}
    same = len({(s["seq"], s["hash"]) for s in st.values()}) == 1
    checked = all(s["role"] == "authority" or (s["checked"] == s["seq"] and s["agree"]) for s in st.values())
    if same and checked:
        s = next(iter(st.values()))
        print(f"agree at seq {s['seq']} (hash {s['hash']})")
        break
    if time.time() > deadline:
        print("no agreement:", json.dumps(st, indent=1))
        break
    time.sleep(0.2)
EOF
}

# Bit-identical renders from every daemon named.
renders_match() { # renders_match <daemons...>
  local d sums=()
  for d in "$@"; do
    on "$d" --json render --bars 2 --tail 0.5 --out renders/jam.wav >/dev/null
    sums+=("$(shasum -a 256 "$TMP/$d/renders/jam.wav" | cut -c1-16)")
  done
  if [[ $(printf '%s\n' "${sums[@]}" | sort -u | wc -l) -eq 1 ]]; then echo "identical (${sums[0]})"; else echo "differ: ${sums[*]}"; fi
}

start a
URL=$(python3 -c "import json; print(json.load(open('$TMP/a/4sd.json'))['url'])")
start b --join "$URL"
# c has a project of its own first.
start c
s c pattern set kick "x-x-x-x-x-x-x-x-"
check "a bridge joins at start (4sd --join)" "bridge of $URL (connected)" soon connected on b jam
check "joining refuses unsaved changes" "unsaved changes" on c jam join "$URL"
s c jam join "$URL" --force
check "and replaces them with the authority's project" "agree at seq" agree a b c
check "the authority lists its bridges, their users, and RTT" "user cat  rtt" on a peers
check "so does a bridge (from the authority)" "bridge:bob  user bob" on c peers

# Edits from the authority's own client and from both bridges.
s a pattern set kick "x---x---x---x---"
s b instrument add tb303 --id bass
s c clip set bass "0:C2:12 24:D#2:12 48:G2:6"
s c set bass.cutoff 0.4
check "an edit on one bridge reaches the other" "bass.cutoff = 0.4" soon 0.4 on b get bass.cutoff
# Concurrent: the same keys from both bridges, and different ones.
for i in 1 2 3 4 5 6; do
  s b set bass.cutoff "0.$i" & s c set bass.cutoff "0.$((9 - i))" &
  s b pattern step kick "$i" accent & s c set "mixer.1.volume" "0.$((i + 2))" &
  s a set bass.resonance "0.$i" & s c tempo "$((120 + i))" &
done
wait
check "after concurrent edits, all three have the same state" "agree at seq" agree a b c
check "and render the same audio, bit for bit" "identical" renders_match a b c
check "a bridge's edit is journaled on the authority as its user and client" "bob  bridge:bob/" on a journal --limit 80

# A bridge's undo is the authority's undo of that user's step.
s b set drums.kick.decay 0.25
s c set drums.snare.tone 0.9
s b undo
check "the authority's state is the bridges' too" "agree at seq" agree a b c
check "a bridge's undo takes back its user's step everywhere" "drums.kick.decay = 0.5" on c get drums.kick.decay
check "and leaves the other user's" "drums.snare.tone = 0.9" on b get drums.snare.tone

# A bridge that reconnects asks for the ops since its last; a request sent
# again (its answer lost) runs once.
EPOCH=$(on a --json jam follow | python3 -c "import json, sys; print(json.load(sys.stdin)['epoch'])")
SEQ=$(on a --json jam | python3 -c "import json, sys; print(json.load(sys.stdin)['seq'])")
s a set drums.clap.level 0.3
s a set drums.clap.decay 0.3
check "the ops since a seq are enough to catch up" $'\n2 ops' on a jam follow --epoch "$EPOCH" --since "$SEQ"
check "an older epoch gets a snapshot" "snapshot:" on a jam follow --epoch old --since "$SEQ"
P='{"path":"drums.kick.tune","value":0.3}'
FIRST=$(on a --json jam submit dup-1 param.set "$P")
check "a request sent twice with one op id runs once" "$FIRST" on a --json jam submit dup-1 param.set "$P"
check "(one journal entry)" "one" sh -c "FOURS_DATA_DIR=$TMP/a $BIN journal --limit 200 | grep -c drums.kick.tune | sed 's/^1$/one/'"

# Kill a bridge; the jam goes on; it comes back and catches up, here over a
# slow, lossy link (40 ms, 20 ms of jitter, one message in ten drops it).
kill -9 "$(python3 -c "import json; print(json.load(open('$TMP/c/4sd.json'))['pid'])")"
s a set drums.kick.tone 0.2
s b clip add bass 96 A#2 --len 6
s b pattern set snare "----x-------x---"
start c --join "$URL" --sim-network 40,20,0.1
check "a killed bridge restarted with --join catches up" "agree at seq" agree a b c
for i in 1 2 3 4 5 6 7 8; do
  s c set "drums.closed_hat.level" "0.$i"
  s b set "bass.decay" "0.$i" &
  s a set "drums.open_hat.level" "0.$((9 - i))" &
done
wait
check "edits over the lossy link land, and all agree" "agree at seq" agree a b c
check "the lossy link dropped and resumed from its last op, without snapshots" "resyncs 0" python3 -c "
import json, os, subprocess
drops = open('$TMP/c/logs/4sd.log').read().count('simulated loss')
s = json.loads(subprocess.check_output(['$BIN', '--json', 'jam'], env=dict(os.environ, FOURS_DATA_DIR='$TMP/c')))
print(f'{drops} drops, resyncs {s[\"resyncs\"]}')"
check "and renders match" "identical" renders_match a b c
s b jam resync
check "a resync takes a fresh snapshot" "resyncs 1" soon "resyncs 1" on b jam
check "and the bridges still agree" "agree at seq" agree a b c

# A bridge refuses what it cannot do yet.
check "a bridge does not load projects" "plays the authority's project" on b project load nope
check "nor record" "record on the authority" on b record

# Leaving: the bridge is its own authority again, with the jam's state.
HASH=$(on a --json jam | python3 -c "import json, sys; print(json.load(sys.stdin)['hash'])")
check "a bridge that leaves is an authority" "authority (0 bridges)" on b jam leave
check "with the jam's state" "$HASH" on b jam
s a set bass.cutoff 0.11
s b set bass.cutoff 0.77
check "the jam goes on without it" "agree at seq" agree a c
check "(the other bridge has the authority's edit)" "bass.cutoff = 0.11" on c get bass.cutoff
check "and its edits are its own" "bass.cutoff = 0.77" on b get bass.cutoff
# (`jam leave` answers once its connection is closed; the authority
# notices that a moment later.)
one_left() { # what `4s jam` on the authority says, once it has one bridge (up to 5 s)
  local out
  for _ in $(seq 50); do out=$(on a jam); [[ "$out" == *"authority (1 bridge)"* ]] && break; sleep 0.1; done
  echo "$out"
}
check "the authority has one bridge left" "authority (1 bridge)" one_left

echo "all $pass checks passed"
