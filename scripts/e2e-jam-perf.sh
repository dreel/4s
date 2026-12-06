#!/usr/bin/env bash
# Jamming, phase 3 (RFC 0014): performance. An authority and two bridges on
# localhost (one behind a simulated 30 ms link), headless, driven through
# the CLI: live notes (`4s perf`) play at once where they are played and
# at t + D everywhere else, late ones are counted, a lost bridge's held
# notes end, and a take records notes where they were played. As in
# e2e-jam-time.sh, every daemon's session clock is put on the system clock
# (`4s clock`'s epoch_unix) to check times against the truth.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || export PATH="$HOME/.cargo/bin:$PATH"
cargo build -q -p fours-daemon -p fours-cli

BIN=target/debug/4s
TMP=$(mktemp -d)
unset FOURS_URL FOURS_DATA_DIR FOURS_TOKEN FOURS_JOIN_TOKEN
who() { case $1 in a) echo ann ;; b) echo bob ;; c) echo cat ;; s) echo sol ;; r) echo rex ;; esac; }
on() { # on <a|b|c|s> <4s args...>
  local d=$1; shift
  FOURS_DATA_DIR="$TMP/$d" FOURS_USER="$(who "$d")" "$BIN" "$@" </dev/null
}
s() { on "$@" >/dev/null; }
trap 'for d in a b c s r; do on $d daemon stop --force >/dev/null 2>&1 || true; done; rm -rf "$TMP"' EXIT
pass=0
check() { # check <description> <expected substring> <command...>
  local desc=$1 want=$2; shift 2
  local got; got=$("$@" 2>&1) || true
  if [[ "$got" == *"$want"* && ( -n "${ERR_OK:-}" || "$got" != *"Error"* ) && "$got" != *"Traceback"* ]]; then pass=$((pass + 1)); echo "ok   $desc ($got)";
  else echo "FAIL $desc"; echo "  wanted: $want"; echo "  got: $got"; exit 1; fi
}
start() { # start <daemon> [4sd options...]
  local d=$1; shift
  on "$d" daemon start --no-audio --no-midi --listen 127.0.0.1:0 "$@" >/dev/null
}

# Python over the daemons' `4s --json ...`, with helpers.
py() { # py <script> <daemons...>
  local script=$1; shift
  python3 - "$BIN" "$TMP" "$@" <<EOF
import json, os, subprocess, sys, time
bin, tmp, *ds = sys.argv[1:]
who = {"a": "ann", "b": "bob", "c": "cat", "s": "sol", "r": "rex"}
def run(d, *args):
    env = dict(os.environ, FOURS_DATA_DIR=f"{tmp}/{d}", FOURS_USER=who[d])
    return json.loads(subprocess.check_output([bin, "--json", *args], env=env, stdin=subprocess.DEVNULL))
def clock(d): return run(d, "clock")
def wait(pred, secs=20):
    end = time.time() + secs
    while time.time() < end:
        if pred(): return True
        time.sleep(0.1)
    return False
SR = 48000
$script
EOF
}

start a
URL=$(python3 -c "import json; print(json.load(open('$TMP/a/4sd.json'))['url'])")
start b --join "$URL"
start c --join "$URL" --sim-network 30,1,0
py 'print(wait(lambda: all(clock(d)["exchanges"] >= 10 for d in ds[1:]), 30))' a b c >/dev/null
s a instrument add poly
# A playout delay well over cat's 31 ms link, so nobody's notes are late
# on a loaded machine either (where they play, to the sample, is the point).
s a jam delay 100ms
py 'print(wait(lambda: all(run(d, "jam")["hash"] == run("a", "jam")["hash"] for d in ds) and all(run(d, "jam")["delay_ms"] == 100 for d in ds)))' a b c >/dev/null

# A note from bob's bridge: on the authority and on cat's bridge, at
# t + D, on the sample it is due; by the system clock, within 1 ms.
on_time() { # on_time <player> <note>: each other daemon's last_perf
  py '
src, note, others = ds[0], ds[1], ds[2:]
t = run(src, "perf", note, "--instrument", "synth")["t"]
run(src, "perf", note, "--off", "--instrument", "synth")
delay = run("a", "jam")["delay_ms"] / 1000
ea = clock("a")["epoch_unix"]
out = []
for d in others:
    wait(lambda: (clock(d)["last_perf"] or {}).get("t") == t, 5)
    c = clock(d)
    p = c["last_perf"]
    if p is None or p["t"] != t:
        out.append(f"{d} never played it"); continue
    samples = round((p["at"] - p["due"]) * SR)
    truth = ((c["epoch_unix"] + p["at"]) - (ea + t + delay)) * 1000
    ok = samples == 0 and abs(truth) < 1 and not p["late"]
    out.append(f"{d} at t+D {samples:+d} samples, {truth:+.3f} ms by the clock" + (" ok" if ok else " OFF"))
print(("all ok: " if all(o.endswith(" ok") for o in out) else "OFF: ") + ", ".join(out))
' "$@"
}
check "bob's note plays on the authority and on cat's bridge at t + D" "all ok" on_time b C4 a c
check "cat's note, from the slow link, plays on time for the others" "all ok" on_time c G4 a b
check "the authority's own note too" "all ok" on_time a C5 b c
ERR_OK=1 check "a stamp far from now is refused" "within 10 s of now" on a perf C3 --at 1000000
check "nobody's notes were late" "none late" py '
wait(lambda: all(p["events"] >= 6 for p in run("a", "peers")["peers"]), 5)
ps = run("a", "peers")["peers"]
def show(p): return "%s %d/%d" % (p["user"], p["late"], p["events"])
print(("none late: " if all(p["late"] == 0 for p in ps) else "LATE: ") + ", ".join(show(p) for p in ps))
' a

# Held notes belong to (user, device): bob's key stays down everywhere
# until he lets go, or until his bridge goes.
s b perf C3 --instrument synth --device keys
check "a held note is held for its player on the authority" "held: C3 for bob/keys on synth" py '
wait(lambda: any(h["note"] == 48 for h in clock("c")["held"]), 5)
for h in clock("a")["held"]: print("held: C3 for %s/%s on %s" % (h["user"], h["device"], h["instrument"]))' a c
# The notes a daemon holds for players (after waiting up to $WAIT s for
# some, or for none with WAIT_NONE).
held() {
  WAIT=${WAIT:-0} WAIT_NONE=${WAIT_NONE:-} py '
def has():
    try: return clock(ds[0])["held"]
    except Exception: return None
if os.environ["WAIT_NONE"]: wait(lambda: has() == [], 5)
else: wait(lambda: has(), float(os.environ["WAIT"]))
print("held: " + (", ".join("%s/%s %d" % (h["user"], h["device"], h["note"]) for h in clock(ds[0])["held"]) or "none"))' "$@"
}
check "and on cat's bridge" "bob/keys 48" held c
# A resync (a snapshot) keeps it: bob's key is still down on his bridge,
# which ends it when he lets go; cat's keeps holding it, exactly once.
s b jam resync
s c jam resync
WAIT=5 check "a bridge's own held key survives its resync" "held: bob/keys 48" held b
check "a resync holds the others' notes exactly once" "bob/keys 48 once" py '
wait(lambda: any(x["note"] == 48 for x in clock("c")["held"]), 5)
h = [x for x in clock("c")["held"] if x["note"] == 48]
print("bob/keys 48 " + ("once" if len(h) == 1 else f"{len(h)} times"))' c
# Resyncs while ann plays: events that overtake the follow answer wait
# for it, so what cat holds is still what ann holds.
s a perf D3 --instrument synth --device pad
for i in 1 2 3 4 5; do
  s c jam resync &
  for n in C4 E4 G4; do s a perf $n --instrument synth --device seq; s a perf $n --off --instrument synth --device seq; done
  wait
done
check "resyncs while ann plays leave cat holding exactly her held key" "ann/pad 50 once, nothing else of hers" py '
# (Once the last offs have played there: a note held too many stays.)
mine = lambda: [x for x in clock("c")["held"] if x["user"] == "ann"]
wait(lambda: [(x["device"], x["note"]) for x in mine()] == [("pad", 50)], 5)
h = [x for x in clock("c")["held"] if x["user"] == "ann"]
pad = [x for x in h if x["device"] == "pad" and x["note"] == 50]
print("ann/pad 50 " + ("once" if len(pad) == 1 else f"{len(pad)} times") + (", nothing else of hers" if len(h) == len(pad) else f", and {h}"))' c
s a perf D3 --off --instrument synth --device pad
s b perf C3 --off --instrument synth --device keys
WAIT_NONE=1 check "letting go after the resync ends it on the authority" "held: none" held a
WAIT_NONE=1 check "and on cat's bridge" "held: none" held c
s b perf C3 --instrument synth --device keys
WAIT=5 check "(held again)" "bob/keys 48" held c
s c daemon stop --force
start c --join "$URL" --sim-network 30,1,0
WAIT=15 check "a bridge that joins meanwhile holds it too (from the snapshot)" "bob/keys 48" held c
s b daemon stop --force
WAIT_NONE=1 check "when bob's bridge goes, the authority lets go of his notes" "held: none" held a
WAIT_NONE=1 check "and so does every other bridge" "held: none" held c

# Late events: behind 80 ms with up to 60 ms of jitter, D = 100 ms is too
# short for most of the authority's notes on cat's bridge (bob's, on the
# machine, has 100 ms to spare); the late ones still play, and count in
# the late rate `4s peers` shows.
s c daemon stop --force
start b --join "$URL"
# Played while bob's bridge joins (before it follows): held back, then
# sent, so the authority holds it as his (and lets go when he does).
s b perf E3 --instrument synth --device early
WAIT=15 check "a note played while a bridge joins reaches the authority as its player's" "bob/early 52" held a
check "stamped on the authority's clock (not the joining bridge's own)" "stamped on the authority's clock" py '
p = clock("a")["last_perf"]
off = clock("a")["now"] - p["t"]
print(("stamped on the authority'"'"'s clock" if 0 <= off < 10 else "WRONG CLOCK") + f": {off:.3f} s ago")' a
s b perf E3 --off --instrument synth --device early
WAIT_NONE=1 check "(and ends there)" "held: none" held a
start c --join "$URL" --sim-network 80,60,0
py 'print(wait(lambda: all(clock(d)["exchanges"] >= 8 for d in ds), 30))' b c >/dev/null
for i in $(seq 1 30); do s a perf C4 --instrument synth; s a perf C4 --off --instrument synth; done
check "under heavy jitter, some notes reach cat's bridge late (and none bob's)" "cat late, bob on time" py '
wait(lambda: clock("c")["perf_events"] >= 60, 10)
c = clock("c"); b = clock("b")
ok = c["perf_late"] > 0 and b["perf_late"] == 0
print(("cat late, bob on time: " if ok else "WRONG: ") + "cat played %d, late %d; bob played %d, late %d" % (c["perf_events"], c["perf_late"], b["perf_events"], b["perf_late"]))
' b c
check "the authority's peers show cat's late rate, and bob's is 0" "cat late, bob 0" py '
wait(lambda: all(p["events"] >= 60 for p in run("a", "peers")["peers"]), 10)
ps = {p["user"]: p for p in run("a", "peers")["peers"]}
ok = ps["cat"]["late"] > 0 and ps["bob"]["late"] == 0
print(("cat late, bob 0: " if ok else "WRONG: ") + "  ".join("%s late %d/%d" % (u, p["late"], p["events"]) for u, p in sorted(ps.items())))
' a
peers_late() { # bob's line shows no late events, cat's some
  local out bob cat; out=$(on a peers)
  bob=$(grep "user bob " <<<"$out" || true); cat=$(grep "user cat " <<<"$out" || true)
  if [[ $bob == *"late 0.0% (0/"* && $cat == *" late "* && $cat != *"late 0.0%"* && $cat != *"late -"* ]]; then echo "bob 0.0%, cat late"; else echo "WRONG: $out"; fi
}
check "(as \`4s peers\` prints it)" "bob 0.0%, cat late" peers_late

# A recorded take: bob plays notes on his bridge while the authority
# records; the take is the same, tick for tick, as the same notes played
# into a solo daemon (each placed where it was played, not where it
# arrived or played).
start s
s s instrument add poly
take() { # take <recorder> <player> <daemons...>: the recorded clip's notes
  py '
rec, player = ds[0], ds[1]
run(rec, "record", "--to", "synth", "--count-in", "0", "--quantize", "off")
wait(lambda: clock(rec)["started"] is not None, 5)
# A bridge player starts a playout delay later, once the op is there: its
# start on the authority clock is known only then.
key = "started_authority" if clock(player)["role"] == "bridge" else "started"
wait(lambda: clock(player)[key] is not None, 10)
start = clock(player)[key]
epoch = clock(rec)["epoch_unix"]
# Notes at 0.3, 0.55, 0.8... s from the start, each 0.1 s long, played
# when their time comes (the stamp is when the key went down).
for i, (off, note) in enumerate([(0.3, "C4"), (0.55, "E4"), (0.8, "G4"), (1.05, "C5"), (1.3, "B3")]):
    for t, extra in ((start + off, []), (start + off + 0.1, ["--off"])):
        delay = epoch + t - time.time()
        if delay > 0: time.sleep(delay)
        run(player, "perf", note, "--instrument", "synth", "--velocity", "0.8", "--at", f"{t:.6f}", *extra)
time.sleep(0.6)
run(rec, "record", "--off")
run(rec, "stop")
time.sleep(0.3)
track = next(t for t in run(rec, "clip", "list", "synth")["tracks"] if t["instrument"] == "synth")
n = max(c["id"] for c in track["clips"])
notes = run(rec, "clip", "show", "synth", "--clip", str(n))
print(" ".join("%d:%d:%d" % (e["tick"], e["note"], e["len"]) for e in notes["events"]))
' "$@"
}
SOLO=$(take s s)
echo "     solo take: $SOLO"
check "a take recorded on the authority from bob's bridge matches a solo one" "$SOLO" take a b
check "(and it has the five notes)" "5" bash -c "echo '$SOLO' | wc -w | tr -d ' '"

# The solo session (stamped notes and all) replays into a fresh daemon.
on s journal export -o "$TMP/solo.json" >/dev/null
start r
check "a session with stamped notes replays" "replay matched" on r journal replay "$TMP/solo.json"

echo "all $pass checks passed"
