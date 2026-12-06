#!/usr/bin/env bash
# Jamming, phase 3 (RFC 0014): time. An authority and two bridges on
# localhost (one behind a simulated 30 ms link), headless, driven through
# the CLI. On one machine every daemon's session clock can be put on the
# system clock (`4s clock`'s epoch_unix), which is the truth the bridges'
# estimates and starts are checked against.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || export PATH="$HOME/.cargo/bin:$PATH"
cargo build -q -p fours-daemon -p fours-cli

BIN=target/debug/4s
TMP=$(mktemp -d)
unset FOURS_URL FOURS_DATA_DIR FOURS_TOKEN FOURS_JOIN_TOKEN
who() { case $1 in a) echo ann ;; b) echo bob ;; c) echo cat ;; d) echo dan ;; esac; }
on() { # on <a|b|c> <4s args...>
  local d=$1; shift
  FOURS_DATA_DIR="$TMP/$d" FOURS_USER="$(who "$d")" "$BIN" "$@"
}
s() { on "$@" >/dev/null; }
trap 'for d in a b c d; do on $d daemon stop --force >/dev/null 2>&1 || true; done; rm -rf "$TMP"' EXIT
pass=0
check() { # check <description> <expected substring> <command...>
  local desc=$1 want=$2; shift 2
  local got; got=$("$@" 2>&1) || true
  if [[ "$got" == *"$want"* ]]; then pass=$((pass + 1)); echo "ok   $desc ($got)";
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

# Python over the daemons' `4s --json clock` (and `jam`), with helpers.
py() { # py <script> <daemons...>: `clock(d)`, `jam(d)`, `wall(d)`, `wait(pred)`
  local script=$1; shift
  python3 - "$BIN" "$TMP" "$@" <<EOF
import json, os, subprocess, sys, time
bin, tmp, *ds = sys.argv[1:]
who = {"a": "ann", "b": "bob", "c": "cat", "d": "dan"}
def run(d, *args):
    env = dict(os.environ, FOURS_DATA_DIR=f"{tmp}/{d}", FOURS_USER=who[d])
    return json.loads(subprocess.check_output([bin, "--json", *args], env=env))
def clock(d): return run(d, "clock")
def jam(d): return run(d, "jam")
def wall(d):
    c = clock(d)
    return c["epoch_unix"] + c["started"] if c["started"] is not None else None
def wait(pred, secs=20):
    end = time.time() + secs
    while time.time() < end:
        if pred(): return True
        time.sleep(0.2)
    return False
$script
EOF
}

# |estimated offset - true offset| for each bridge, in ms (after enough
# exchanges for the estimate).
offset_errors() {
  py '
wait(lambda: all(clock(d)["exchanges"] >= 10 for d in ds[1:]), 30)
a = clock("a")["epoch_unix"]
out = []
for d in ds[1:]:
    c = clock(d)
    if c["offset_ms"] is None:
        out.append(f"{d} OVER (no estimate yet)")
        continue
    err = abs(c["offset_ms"] - (c["epoch_unix"] - a) * 1000)
    out.append(f"{d} " + ("ok" if err < 1 else "OVER") + f" ({err:.3f} ms)")
print(", ".join(out) + (": all ok" if all(" ok " in o for o in out) else ": OVER"))
' "$@"
}

# When the authority's transport last started, by the system clock.
last_start() { py 'print(wall("a") or 0)' a; }

# The transport started again (after $SINCE) on every daemon within 1 ms
# of the authority, by the system clock: "same <ms>" or "differ".
same_start() {
  SINCE=${SINCE:-0} py '
since = float(os.environ["SINCE"])
wait(lambda: all((wall(d) or 0) > since + 0.01 for d in ds), 10)
walls = {d: wall(d) for d in ds}
spread = max(abs(w - walls["a"]) for w in walls.values()) * 1000
late = ", ".join("%s %d" % (d, clock(d)["late_changes"]) for d in ds[1:])
print(("same" if spread < 1 else "differ") + f" within {spread:.3f} ms of the authority (late changes: {late})")
' "$@"
}

# Each bridge keeps the beat: phase under 1 ms, measured after a few beats.
in_phase() {
  py '
time.sleep(2.5)
wait(lambda: all(clock(d)["phase_ms"] is not None for d in ds), 10)
out = []
for d in ds:
    p = clock(d)["phase_ms"]
    out.append(f"{d} OFF (none yet)" if p is None else f"{d} " + ("ok" if abs(p) < 1 else "OFF") + f" ({p:+.3f} ms)")
print(", ".join(out) + (": all ok" if all(" ok " in o for o in out) else ": OFF"))
' "$@"
}

start a
URL=$(python3 -c "import json; print(json.load(open('$TMP/a/4sd.json'))['url'])")
start b --join "$URL"
start c --join "$URL" --sim-network 30,1,0

check "each bridge estimates the authority's clock within 1 ms (the slow link too)" "all ok" offset_errors a b c
# A stall moves a clock later at once (the engine catches up on the
# samples it missed): bob's bridge stopped for 300 ms keeps its estimate,
# its exchanges from before the stall put on its clock as it is now.
check "a bridge stalled for 300 ms still estimates the clock within 1 ms" "b ok" py '
pid = json.load(open(f"{tmp}/b/4sd.json"))["pid"]
before = clock("b")["shift"]
sig = __import__("signal")
os.kill(pid, sig.SIGSTOP); time.sleep(0.3); os.kill(pid, sig.SIGCONT)
wait(lambda: clock("b")["shift"] > before + 0.2, 10)
n = clock("b")["exchanges"]
wait(lambda: clock("b")["exchanges"] > n, 10)
a = clock("a")["epoch_unix"]
c = clock("b")
err = abs(c["offset_ms"] - (c["epoch_unix"] - a) * 1000)
moved = (c["shift"] - before) * 1000
print("b " + ("ok" if err < 1 else "OVER") + f" ({err:.3f} ms; its clock moved {moved:.0f} ms)")
' a b
s a device add lfo
s a set lfo.1.sync 0
# (Once the engine has reported the LFO's anchor.)
check "a snapshot carries the beat clock and free LFO phases" "1 free lfo anchor" soon "1 free lfo anchor" on a jam follow
check "the playout delay defaults to 40 ms" "delay 40 ms" on b jam delay
s b jam delay 60ms
check "a bridge sets it on the authority" "delay 60 ms" on a jam delay
check "and every bridge has it" "delay 60 ms" soon "delay 60 ms" on c jam delay
# From here a playout delay with room for a loaded machine: a change that
# reaches a bridge after its time is not lost (it jumps onto the beat, a
# bar later), but these checks are of changes that arrive in time.
s b jam delay 300ms
py 'wait(lambda: all(run(d, "jam")["delay_ms"] == 300 for d in ds))' a b c

s b play
check "play starts on the same sample everywhere" "same within" same_start a b c
check "the bridges keep the authority's beat" "all ok" in_phase b c
check "nobody had to jump" "jumps 0" on c clock
s a tempo 133
check "a tempo change lands on the same bar line" "all ok" in_phase b c
SINCE=$(last_start) && s c play
check "a restart while playing starts together again" "same within" same_start a b c
sleep 2 # into the bar after the restart
s c daemon stop --force
start c --join "$URL" --sim-network 30,1,0
check "a bridge that joins while playing jumps onto the beat" "all ok" in_phase c
# The jump is to the authority's bar line exactly, mapped to this engine
# through the clock estimate the bridge has when it joins (a few exchanges
# over a jittery link): within 2 ms. The PLL then holds the beat within
# 1 ms (the check above).
check "on one of the authority's bar lines (within 2 ms)" "ok, bar line" py '
wait(lambda: clock("c")["started"] is not None and clock("c")["relocations"] > 0, 15)
bar = 4 * 60 / 133
k = (wall("c") - wall("a")) / bar
off = abs(k - round(k)) * bar * 1000
print(("ok" if k > 0.5 and off < 2 else "OFF") + f", bar line {round(k)} after the start, off by {off:.3f} ms ({k:.4f} bars)")
' a c
# Where each daemon's song is: the time (on the authority's clock) its
# song was at tick 0, from its engine's last step report (exact: no CLI
# latency in it), and the timed changes that reached each bridge late.
song_zero() { # TOL: ms (default 1)
  TOL=${TOL:-1} py '
wait(lambda: all(clock(d)["song_zero"] is not None for d in ds), 25)
cs = {d: clock(d) for d in ds}
z = {d: cs[d]["song_zero"] for d in ds}
if any(v is None for v in z.values()):
    print("apart: no song position yet on", [d for d in ds if z[d] is None]); sys.exit()
spread = max(abs(z[d] - z[ds[0]]) for d in ds) * 1000
late = ", ".join("%s %d" % (d, cs[d]["late_changes"]) for d in ds[1:])
print(("together" if spread < float(os.environ["TOL"]) else "apart") + f" within {spread:.3f} ms", {d: round((z[d] - z[ds[0]]) * 1000, 3) for d in ds}, f"(late changes: {late})")
' "$@"
}
# A playout delay well over the slow link's 31 ms, so the locate reaches
# c in time on a loaded machine too (that it lands together is the point).
s a jam delay 250ms
s a locate 3
sleep 2.5
check "a locate while playing lands on the same bar line everywhere" "together" song_zero a b c
check "(without a jump: it arrived in time)" "jumps 1, late 0" py '
c = clock("c")
print("jumps %d, late %d" % (c["relocations"], c["late_changes"]))' c
# The authority stalls for 300 ms while playing (its engine loses that
# time: its clock moves later at once). Its bridges hear of the move at
# once and keep to its song.
stall() { # stall <daemon> <seconds>
  py '
sig = __import__("signal")
pid = json.load(open(f"{tmp}/{ds[0]}/4sd.json"))["pid"]
os.kill(pid, sig.SIGSTOP); time.sleep(float(ds[1])); os.kill(pid, sig.SIGCONT)
' "$@"
}
stall a 0.3
s a locate 2
sleep 2.5
check "an authority stalled for 300 ms: a locate still lands together everywhere" "together" song_zero a b c
stall b 0.3
s a locate 3
sleep 2.5
check "a bridge stalled for 300 ms: so does the next" "together" song_zero a b c

# A bridge that joins while playing queues its start on a bar line; a stop
# that comes first must not be overtaken by it.
s c daemon stop --force
s a tempo 40 # a bar is 6 s
sleep 2.5 # (a tempo change lands on the next bar line, 1.8 s at 133)
# c joins just after one of the authority's bar lines, so its queued
# start, on the next one, is 6 s away: the stop comes well before it.
py '
def phase():
    c = clock("a")
    return (c["now"] - c["song_zero"]) % 6.0 if c["song_zero"] is not None else 9
wait(lambda: phase() < 0.3, 10)' a
start c --join "$URL" --sim-network 30,1,0
py 'wait(lambda: run("c", "state")["transport"]["playing"], 15)' c
check "(c joined with its start queued, not yet started)" "queued" py '
print("queued" if clock("c")["started"] is None else "ALREADY STARTED: %s" % clock("c"))' c
s a stop
sleep 7
check "a stop before a joining bridge's queued start keeps it stopped" "engine stopped" py '
st = clock("c")["started"]
print("engine stopped" if st is None else f"engine playing since {st}")
' c
check "stop reaches everyone" "stopped" py 'print("stopped" if wait(lambda: not any(run(d, "state")["transport"]["playing"] for d in ds)) else "playing")' a b c

# A bridge that joins during the authority's count-in starts the rest of
# it on the count-in's bar lines, and the song together with everyone.
s c daemon stop --force
s a tempo 60 # a bar is 4 s
s a record --count-in 4
sleep 0.5
start c --join "$URL" --sim-network 30,1,0
# (Placed through the clock estimate it has when it joins: within 2 ms,
# as for a bridge that joins while playing.)
TOL=2 check "a bridge that joins during a count-in starts the song together" "together" song_zero a c
check "(it started in the count-in)" "in the count-in" py '
c = clock("c")
print("started in the count-in" if c["started_authority"] < c["song_zero"] - 1 else "started with the song (joined too late to test the count-in)", c["started_authority"], c["song_zero"])' c
s a record --off
s a stop

# The authority restarts at the same address: its bridges reconnect to a
# process with another clock, and estimate it afresh (not mixed with
# exchanges against the old one).
RESYNCS=$(py 'print(",".join(str(run(d, "jam")["resyncs"]) for d in ds))' b c)
PORT=$(python3 -c "import json; print(json.load(open('$TMP/a/4sd.json'))['url'].rsplit(':', 1)[1])")
kill -9 "$(python3 -c "import json; print(json.load(open('$TMP/a/4sd.json'))['pid'])")"
sleep 1
on a daemon start --no-audio --no-midi --listen "127.0.0.1:$PORT" >/dev/null
RESYNCS=$RESYNCS py '
before = dict(zip(ds, map(int, os.environ["RESYNCS"].split(","))))
wait(lambda: all(run(d, "jam")["resyncs"] > before[d] for d in ds), 30)' b c
check "after the authority restarts, each bridge estimates its new clock within 1 ms" "all ok" offset_errors a b c
SINCE=$(last_start) s a play
check "and play starts together again" "same within" same_start a b c
s a stop

# A bridge that leaves while playing goes on with the beat it had, now on
# its own clock: dan (younger than the authority, so on another clock)
# leaves ann's jam, and cat, joining dan, lands with him.
start d --join "$URL"
py 'wait(lambda: clock("d")["exchanges"] >= 8, 30)' d
s a play
py 'wait(lambda: clock("d")["started"] is not None, 10); time.sleep(2)' d
s d jam leave
DURL=$(python3 -c "import json; print(json.load(open('$TMP/d/4sd.json'))['url'])")
s c daemon stop --force
start c --join "$DURL"
py 'wait(lambda: clock("c")["started"] is not None, 20); time.sleep(3)' c
TOL=2 check "a bridge that left while playing: one that joins it lands with it" "together" song_zero d c
check "and keeps its beat" "all ok" in_phase c
s a stop
s d stop

echo "all $pass checks passed"
