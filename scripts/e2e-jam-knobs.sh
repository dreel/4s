#!/usr/bin/env bash
# Jamming, phase 3 (RFC 0014): knob moves. An authority and two bridges
# on localhost (one behind a simulated 30 ms link), headless, driven
# through the CLI: a knob a player turns (`4s perf <value> --param <path>`,
# as a controller's knob or a CC does) moves at once where it is turned and at t + D everywhere else, never
# ahead of that; the gesture reaches the bridges' journals as one op, and
# the replicas' hashes agree after it. As in e2e-jam-time.sh, every
# daemon's session clock is put on the system clock (`4s clock`'s
# epoch_unix) to check times against the truth.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || export PATH="$HOME/.cargo/bin:$PATH"
cargo build -q -p fours-daemon -p fours-cli

BIN=target/debug/4s
TMP=$(mktemp -d)
unset FOURS_URL FOURS_DATA_DIR FOURS_TOKEN FOURS_JOIN_TOKEN
who() { case $1 in a) echo ann ;; b) echo bob ;; c) echo cat ;; s) echo sol ;; esac; }
on() { # on <a|b|c|s> <4s args...>
  local d=$1; shift
  FOURS_DATA_DIR="$TMP/$d" FOURS_USER="$(who "$d")" "$BIN" "$@" </dev/null
}
s() { on "$@" >/dev/null; }
trap 'for d in a b c s; do on $d daemon stop --force >/dev/null 2>&1 || true; done; rm -rf "$TMP"' EXIT
pass=0
check() { # check <description> <expected substring> <command...>
  local desc=$1 want=$2; shift 2
  local got; got=$("$@" 2>&1) || true
  if [[ "$got" == *"$want"* && "$got" != *"Error"* && "$got" != *"Traceback"* ]]; then pass=$((pass + 1)); echo "ok   $desc ($got)";
  else echo "FAIL $desc"; echo "  wanted: $want"; echo "  got: $got"; exit 1; fi
}
# The command's output once it has <expected> (polling up to 10 s): a
# gesture's op goes when the knob has been still a moment.
soon() { # soon <expected> <command...>
  local want=$1; shift; local got
  for _ in $(seq 100); do got=$("$@" 2>&1) || true; [[ "$got" == *"$want"* ]] && break; sleep 0.1; done
  echo "$got"
}
start() { # start <daemon> [4sd options...]
  local d=$1; shift
  on "$d" daemon start --no-audio --no-midi --listen 127.0.0.1:0 "$@" >/dev/null
}

# Python over the daemons' `4s --json ...`, with helpers.
py() { # py <script> <daemons...>
  local script=$1; shift
  python3 - "$BIN" "$TMP" "$@" <<EOF
import json, os, subprocess, sys, threading, time
bin, tmp, *ds = sys.argv[1:]
who = {"a": "ann", "b": "bob", "c": "cat", "s": "sol"}
class Ws:
    """One connection to daemon d, as its user (the standard library has
    no WebSocket client: the handshake and masked text frames by hand)."""
    def __init__(self, d):
        import base64, re, socket
        url = json.load(open(f"{tmp}/{d}/4sd.json"))["url"]
        host, port = url.split("//")[1].split(":")
        self.sock = socket.create_connection((host, int(port.split("/")[0])))
        key = base64.b64encode(os.urandom(16)).decode()
        self.sock.sendall(f"GET / HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n".encode())
        head = b""
        while b"\r\n\r\n" not in head:
            head += self.sock.recv(1)
        assert b" 101 " in head.split(b"\r\n")[0], head
        self.buf, self.id = b"", 0
        version = int(re.search(r"PROTOCOL_VERSION: u32 = (\d+)", open("crates/protocol/src/lib.rs").read()).group(1))
        self.call("session.hello", {"client_name": "e2e", "protocol_version": version, "user": who[d]})
    def send(self, text):
        data = text.encode()
        n = len(data)
        head = bytes([0x81]) + (bytes([0x80 | n]) if n < 126 else bytes([0x80 | 126]) + n.to_bytes(2, "big"))
        mask = os.urandom(4)
        self.sock.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))
    def recv(self):
        def need(k):
            while len(self.buf) < k:
                self.buf += self.sock.recv(65536)
        need(2)
        n, at = self.buf[1] & 0x7F, 2
        if n == 126:
            need(4); n, at = int.from_bytes(self.buf[2:4], "big"), 4
        elif n == 127:
            need(10); n, at = int.from_bytes(self.buf[2:10], "big"), 10
        need(at + n)
        frame, self.buf = self.buf[at:at + n], self.buf[at + n:]
        return frame.decode(errors="replace")
    def call(self, method, params):
        self.id += 1
        self.send(json.dumps({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params}))
        while True:
            m = json.loads(self.recv())
            if m.get("id") == self.id:
                assert "error" not in m, m
                return m.get("result")
    def close(self):
        self.sock.close()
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
# A playout delay well over cat's 31 ms link, so no move is late on a
# loaded machine either (when it is due, to the sample, is the point).
s a jam delay 100ms
py 'print(wait(lambda: all(run(d, "jam")["hash"] == run("a", "jam")["hash"] for d in ds) and all(run(d, "jam")["delay_ms"] == 100 for d in ds)))' a b c >/dev/null

# A gesture: <player> turns <path> through twelve values, 0.15 s apart,
# while <watcher> is read as fast as the CLI can. No value shows on the
# watcher before it was sent plus D; it shows the values in between, not
# just the last (each shows for 0.15 s, several CLI reads); the last is
# where it ends. A gesture ends when its knob has been still for D +
# 0.25 s (a MIDI knob has no release), so the moves go from one
# connection: a CLI process each could take longer than that to start on
# a slow machine and split the gesture.
gesture() { # gesture <player> <watcher> <path> <first value>
  py '
player, watcher, path, base = ds
base = float(base)
D = run("a", "jam")["delay_ms"] / 1000
seen, stop = [], []
def watch():
    while not stop:
        v = run(watcher, "get", path)["value"]
        seen.append((time.time(), v))
th = threading.Thread(target=watch)
th.start()
values = [round(base + 0.05 * i, 3) for i in range(12)]
sent = {}
ws = Ws(player)
for v in values:
    sent[v] = time.time()
    ws.call("perf.event", {"kind": "param", "data": {"path": path, "value": v}})
    time.sleep(0.15)
ws.close()
wait(lambda: seen and seen[-1][1] == values[-1], 5)
time.sleep(0.3)
stop.append(1)
th.join()
early = [(v, (w - sent[v] - D) * 1000) for w, v in seen if v in sent and w < sent[v] + D]
between = sorted({v for _, v in seen if v in sent and v != values[-1]})
final = run(watcher, "get", path)["value"]
print(("never early" if not early else "EARLY %r" % early[:3]) + f" in {len(seen)} reads; {len(between)} values in between; ends at {final}" + (" ok" if final == values[-1] and len(between) >= 3 else " WRONG"))
' "$@"
}
# How many ops (journal entries) <daemon> has for <method>, and by whom.
entries() { # entries <daemon> <method>
  py '
d, method = ds
es = [e for e in run(d, "journal", "--limit", "1000")["entries"] if e["method"] == method]
print(f"ops={len(es)} {method}: " + ", ".join(sorted({e["user"] for e in es})))
' "$@"
}
agree() {
  py '
time.sleep(2.5) # the authority sends its hash every 2 s
ok = wait(lambda: len({run(d, "jam")["hash"] for d in ds}) == 1 and all(run(d, "jam")["agree"] is not False for d in ds[1:]), 10)
print(("agree" if ok else "DIFFER") + "; resyncs " + ", ".join(str(run(d, "jam")["resyncs"]) for d in ds[1:]))
' "$@"
}

check "bob turns a knob on his bridge: cat's bridge follows D behind, never ahead" " ok" gesture b c synth.cutoff 0.11
check "and so does the authority" " ok" gesture b a synth.cutoff 0.12
check "the gestures reach cat's journal as one op each" "ops=2 param.set: bob" soon ops=2 entries c param.set
check "the authority journals every move, as bob's" "ops=24 param.set: bob" soon ops=24 entries a param.set
check "the hashes agree after them, without a resync" "agree; resyncs 0, 0" agree a b c
check "ann turns one on the authority: bob's bridge follows D behind" " ok" gesture a b synth.resonance 0.13
check "(one op)" "ops=1 param.set: ann" soon ops=1 py '
es = [e for e in run("b", "journal", "--limit", "1000")["entries"] if e["method"] == "param.set" and e["user"] == "ann"]
print(f"ops={len(es)} param.set: ann")' b
check "the hashes agree" "agree; resyncs 0, 0" agree a b c
# `4s set --gesture` is the app's knob drag: a gesture, not an edit each.
check "bob's \`4s set --gesture\` moves (as the app's drags) reach cat as one op, ending where he did" "1 op; cat has 0.37" py '
before = len([e for e in run("c", "journal", "--limit", "1000")["entries"] if e["method"] == "param.set"])
# From one connection, as the app sends them (a CLI process each could
# outlast the 0.25 s that ends a gesture on a slow machine).
ws = Ws("b")
for v in (0.31, 0.33, 0.35, 0.37):
    ws.call("param.set", {"path": "synth.cutoff", "value": v, "gesture": True})
    time.sleep(0.03)
ws.close()
# Until cat has its op (sent once the knob has been still a moment).
count = lambda: len([e for e in run("c", "journal", "--limit", "1000")["entries"] if e["method"] == "param.set"])
wait(lambda: count() > before and run("c", "get", "synth.cutoff")["value"] == 0.37, 10)
after = len([e for e in run("c", "journal", "--limit", "1000")["entries"] if e["method"] == "param.set"])
v = run("c", "get", "synth.cutoff")["value"]
print("%d op; cat has %s" % (after - before, v))' c
check "the tempo is no knob move (it moves the beat grid: an edit)" "the tempo is an edit" on b perf 130 --param transport.tempo
check "(on the authority too)" "the tempo is an edit" on a perf 130 --param transport.tempo

# A knob move stamped by its source plays at t + D: the engine has it on
# the sample (by the system clock, within 1 ms), and it shows within a
# tick or two (under 100 ms, for a loaded machine).
check "a move from cat's slow link is due at t + D on the others, and shown then" " ok, b " py '
t = run("c", "perf", "0.42", "--param", "synth.cutoff")["t"]
D = run("a", "jam")["delay_ms"] / 1000
ea = clock("a")["epoch_unix"]
out = []
for d in ("a", "b"):
    same = lambda p: p is not None and abs(p["t"] - t) < 1e-6
    wait(lambda: same(clock(d)["last_param"]), 5)
    c = clock(d)
    p = c["last_param"]
    if not same(p):
        out.append(f"{d} never showed it"); continue
    truth = ((c["epoch_unix"] + p["due"]) - (ea + t + D)) * 1000
    shown = (p["at"] - p["due"]) * 1000
    ok = abs(truth) < 1 and 0 <= shown < 100 and not p["late"] and run(d, "get", "synth.cutoff")["value"] == 0.42
    out.append(f"{d} due {truth:+.3f} ms from t+D by the clock, shown {shown:.1f} ms after" + (" ok" if ok else " OFF"))
print(", ".join(out))
' a b c
check "the hashes agree" "agree; resyncs 0, 0" agree a b c

# A bridge that goes while one of its moves is still due on the authority
# (stamped 1.5 s ahead): the move is still applied when due (the engines
# have it queued and the other bridges were sent it), but not as a client
# of the bridge, which would seat cat's player again once the bridge's
# clients were cleaned up (a seat named for cat would take it).
s a seat create cat
check "a move still due when its bridge goes: applied, and no client of cat's is left" "seat cat: []; synth.cutoff 0.55 on a, 0.55 on b" py '
t = run("c", "perf", "0.5", "--param", "synth.cutoff")["t"]
run("c", "perf", "0.55", "--param", "synth.cutoff", "--at", str(t + 1.5))
subprocess.run([bin, "daemon", "stop", "--force"], env=dict(os.environ, FOURS_DATA_DIR=f"{tmp}/c"), stdin=subprocess.DEVNULL, capture_output=True)
assert wait(lambda: len(run("a", "peers")["peers"]) == 1, 10), "cat never left"
# Until it is due and shown on both (a client it would seat comes then).
wait(lambda: all(run(d, "get", "synth.cutoff")["value"] == 0.55 for d in "ab"), 10)
seat = [s["occupants"] for s in run("a", "seat")["seats"] if s["name"] == "cat"][0]
print("seat cat: %s; synth.cutoff %s on a, %s on b" % (seat, run("a", "get", "synth.cutoff")["value"], run("b", "get", "synth.cutoff")["value"]))
' a b c
check "the hashes agree" "agree; resyncs 0" agree a b

echo "all $pass checks passed"
