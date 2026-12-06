#!/usr/bin/env bash
# Jamming, phase 4 (RFC 0014): optimistic edits on bridges. An authority
# and two bridges, each on a simulated 80 ms link (160 ms round trip),
# driven only through the CLI. A bridge's own set-like edits (and its
# Block presses) show and sound at once and converge; a toggle goes up as
# a set; a structural edit waits for the authority; a refused edit rolls
# back; two bridges setting one step end in the authority's order.
#
# Nothing here reads inside a timing window: where a check needs an edit
# still in flight, or another's op not yet arrived, the bridge's link is
# held (`4s jam hold`, a simulated network's test switch) while it looks,
# and where it needs something to have arrived, it waits until it has.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || export PATH="$HOME/.cargo/bin:$PATH"
cargo build -q -p fours-daemon -p fours-cli

BIN=target/debug/4s
TMP=$(mktemp -d)
unset FOURS_URL FOURS_DATA_DIR FOURS_TOKEN FOURS_JOIN_TOKEN
who() { case $1 in a) echo ann ;; b) echo bob ;; c) echo cat ;; esac; }
on() { # on <a|b|c> <4s args...>: run the CLI against that daemon, as its user
  local d=$1; shift
  FOURS_DATA_DIR="$TMP/$d" FOURS_USER="$(who "$d")" "$BIN" "$@"
}
s() { on "$@" >/dev/null; }
trap 'for d in a b c; do on $d daemon stop --force </dev/null >/dev/null 2>&1 || true; done; rm -rf "$TMP"' EXIT
pass=0
check() { # check <description> <expected substring> <command...>
  local desc=$1 want=$2; shift 2
  local got; got=$("$@" 2>&1) || true
  if [[ "$got" == *"$want"* ]]; then pass=$((pass + 1)); echo "ok   $desc ($(echo "$got" | grep -F -m1 -- "$want" | sed 's/^ *//'))";
  else echo "FAIL $desc"; echo "  wanted: $want"; echo "  got: $got"; exit 1; fi
}
start() { # start <daemon> [4sd options...]
  local d=$1; shift
  on "$d" daemon start --no-audio --no-midi --listen 127.0.0.1:0 "$@" >/dev/null
}
# Python with the CLI at hand: run(d, *args) -> stdout, js(d, *args) -> JSON.
py() {
  python3 - "$BIN" "$TMP" "$@" <<EOF
import json, os, subprocess, sys, time
bin, tmp = sys.argv[1:3]
who = {"a": "ann", "b": "bob", "c": "cat"}
def run(d, *args):
    env = dict(os.environ, FOURS_DATA_DIR=f"{tmp}/{d}", FOURS_USER=who[d])
    return subprocess.run([bin, *args], env=env, capture_output=True, text=True).stdout.strip()
def js(d, *args):
    return json.loads(run(d, "--json", *args))
def hold(d, on=True):
    """Hold (or release) bridge d's link: nothing goes up or comes down."""
    assert js(d, "jam", "hold", *([] if on else ["--off"]))["held"] == on
def until(pred, secs=20):
    """Wait until pred() is true (or the time is up); its last value."""
    end = time.time() + secs
    while True:
        v = pred()
        if v or time.time() > end:
            return v
        time.sleep(0.1)
def kick(d):
    """The kick's steps on daemon d: x on, X accent, - off."""
    line = [l for l in run(d, "pattern", "show", "kick").splitlines() if l.strip().startswith("kick")][0]
    return line.split(None, 1)[1].replace(" ", "")
$(cat)
EOF
}

# Until every daemon named reports the same seq and hash, each bridge has
# checked it against the authority's, and no bridge has edits in flight.
agree() { # agree <daemons...>
  py "$@" <<'EOF'
ds = sys.argv[3:]
deadline = time.time() + 20
while True:
    st = {d: js(d, "jam") for d in ds}
    same = len({(s["seq"], s["hash"]) for s in st.values()}) == 1
    settled = all(s["role"] == "authority" or (s["checked"] == s["seq"] and s["agree"] and s["overlay"] == 0) for s in st.values())
    if same and settled:
        s = next(iter(st.values()))
        print("agree at seq %d (hash %s)" % (s["seq"], s["hash"]))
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
start b --join "$URL" --sim-network 80,0,0
start c --join "$URL" --sim-network 80,0,0
s a instrument add tb303 --id bass
check "everyone has the authority's project" "agree at seq" agree a b c

# ---- a bridge's own edit: at once, before the authority has it -------------
check "bob reads his own edit at once, while it is still on its way" "read 0.2 with 1 in flight; ann has 0.8" py <<'EOF'
hold("b")
run("b", "set", "drums.kick.level", "0.2")
got = run("b", "get", "drums.kick.level").split("=")[-1].strip()
flight = js("b", "jam")["overlay"]
ann = run("a", "get", "drums.kick.level").split("=")[-1].strip()
hold("b", False)
print("read %s with %d in flight; ann has %s" % (got, flight, ann))
EOF
check "and it reaches everyone" "agree at seq" agree a b c
check "ann and cat have it too" "drums.kick.level = 0.2" on c get drums.kick.level
check "bob hears his pattern at once (a render before the authority has it)" "4 kicks with 1 in flight" py <<'EOF'
hold("b")
run("b", "pattern", "set", "kick", "x---x---x---x---")
flight = js("b", "jam")["overlay"]
r = js("b", "render", "--bars", "1", "--out", "renders/now.wav")
hold("b", False)
kicks = [t for t in r["triggers"] if t.get("voice") == "kick"]
print("%d kicks with %d in flight" % (len(kicks), flight))
EOF
check "a toggle goes up as the set bob saw" '"level":1,"step":5,"voice":"kick"' py <<'EOF'
# Waits for the toggle's own entry: bob's edits before it may still be
# arriving, so the authority's latest entry from bob need not be this one.
run("b", "pattern", "toggle", "kick", "6")
toggle = lambda: next((l for l in run("a", "journal", "--limit", "200").splitlines() if " bob " in l and '"step":5' in l), None)
print(until(toggle) or "not on the authority: %s" % [l for l in run("a", "journal").splitlines() if " bob " in l])
EOF

# ---- structure waits for the authority --------------------------------------
check "an instrument bob adds waits for the authority (pending meanwhile)" "pending 1, not here yet; done after" py <<'EOF'
# Held once bob's bridge has it pending, so it is on its way while he
# looks; the command answers only after the release, a round trip later.
env = dict(os.environ, FOURS_DATA_DIR=f"{tmp}/b", FOURS_USER="bob")
hold("b")
p = subprocess.Popen([bin, "instrument", "add", "poly", "--id", "keys"], env=env, stdout=subprocess.DEVNULL)
st = until(lambda: (lambda st: st if st["pending"] else None)(js("b", "jam")), 10) or js("b", "jam")
here = "keys" in run("b", "instrument", "list")
answered = p.poll() is not None
t0 = time.time()
hold("b", False)
p.wait()
took = time.time() - t0
print("pending %d, %s; %s" % (st["pending"], "already here" if here else "not here yet", "ANSWERED WHILE HELD" if answered else "done after the release (%.0f ms)" % (took * 1000)))
EOF
check "and then it is everywhere" "agree at seq" agree a b c

check "the tempo is not shown first (the authority times it): bob's set waits a round trip" "waited a round trip; shown first +0" py <<'EOF'
before = js("b", "jam")["predicted"]
t0 = time.time()
run("b", "set", "transport.tempo", "121")
took = time.time() - t0
after = js("b", "jam")["predicted"]
print("%s; shown first +%d" % ("waited a round trip" if took >= 0.16 else "only %.0f ms" % (took * 1000), after - before))
EOF
check "and it reaches everyone" "agree at seq" agree a b c
s b set transport.tempo 120

# ---- two bridges set one step ----------------------------------------------
# cat sets it first, then bob. The authority orders cat's, then bob's, so
# bob's wins everywhere. On bob's bridge cat's op arrives while his own
# edit is in flight: he keeps seeing his own (no flicker). Bob's link is
# held from before cat's edit until he has made his, so that is how they
# meet however long the CLI takes: cat's op waits on his bridge, and his
# edit waits to go up until cat's is on the authority.
check "cat and bob set one step: the authority orders cat's, then bob's" "cat accent, then bob off" py <<'EOF'
step = 9
# On first everywhere, so bob's "off" changes it (an edit that changes
# nothing holds no key).
run("a", "pattern", "step", "kick", str(step), "on")
until(lambda: all(kick(d)[step - 1] != "-" for d in "bc"))
es = lambda: [e for e in js("a", "journal", "--limit", "1000")["entries"] if e["method"] == "pattern.set_step" and e["params"].get("step") == step - 1]
n = len(es())
hold("b")
run("c", "pattern", "step", "kick", str(step), "accent")
assert until(lambda: len(es()) > n, 10), "cat's edit never reached the authority"
run("b", "pattern", "step", "kick", str(step), "off")
shown = kick("b")[step - 1]
hold("b", False)
until(lambda: len(es()) > n + 1, 10)
open(f"{tmp}/conflict-step", "w").write(str(step - 1))
order = ["%s %s" % (e["user"], "accent" if e["params"].get("level") == 2 else "off") for e in es()[-2:]]
print(", then ".join(order) + " (bob showed %s while held)" % ("off" if shown == "-" else shown))
EOF
check "it ends off everywhere" "off off off" py <<'EOF'
i = int(open(f"{tmp}/conflict-step").read())
until(lambda: all(kick(d)[i] == "-" for d in "abc"), 10)
print(" ".join("off" if kick(d)[i] == "-" else "on" for d in "abc"))
EOF
check "bob never showed cat's value: her op changed nothing on his bridge" "cat's op on bob's bridge: no change" py <<'EOF'
# (Once bob's own edit is confirmed: cat's op, ordered before it, is in.)
until(lambda: js("b", "jam")["overlay"] == 0, 10)
lines = [l for l in run("b", "journal", "--limit", "1000").splitlines() if " cat " in l and "pattern.set_step" in l]
print("cat's op on bob's bridge: %s" % ("no change" if "->" not in lines[-1] else lines[-1]))
EOF
check "cat saw her own value, then bob's" "bob's op on cat's bridge: -> event" py <<'EOF'
until(lambda: js("c", "jam")["overlay"] == 0, 10)
lines = [l for l in run("c", "journal", "--limit", "1000").splitlines() if " bob " in l and "pattern.set_step" in l]
print("bob's op on cat's bridge: %s" % lines[-1][lines[-1].index("->"):])
EOF
check "that is no rollback (bob's edit came last; cat's was ordered as made)" "rolled back 0" on c jam
check "and the jam agrees" "agree at seq" agree a b c

# ---- a refused edit rolls back ----------------------------------------------
check "ann removes the bass while bob's cutoff is on its way: it is refused there" "rolled back 1" py <<'EOF'
# Held, so the removal is on the authority before bob's edit gets there.
hold("b")
run("b", "set", "bass.cutoff", "0.9")
run("a", "instrument", "rm", "bass")
hold("b", False)
st = until(lambda: (lambda st: st if st["rollbacks"] else None)(js("b", "jam")), 10) or js("b", "jam")
print("rolled back %d" % st["rollbacks"])
EOF
check "bob's journal says what was rolled back, and why" "replica.rollback" py <<'EOF'
print([l for l in run("b", "journal").splitlines() if "replica.rollback" in l][-1][:160])
EOF
check "(the authority's refusal)" "unknown parameter 'bass.cutoff'" py <<'EOF'
e = [e for e in js("b", "journal")["entries"] if e["method"] == "replica.rollback"][-1]
print(e["params"]["error"], [k["key"] for k in e["params"]["keys"]])
EOF
check "and the jam agrees" "agree at seq" agree a b c

# ---- a Block on a bridge -----------------------------------------------------
check "bob presses a Block pad: the step and its LED are there at once" "step on, LED 1, 1 in flight" py <<'EOF'
run("b", "pattern", "clear")
until(lambda: js("b", "jam")["overlay"] == 0 and all(set(kick(d)) == {"-"} for d in "ab"))
hold("b")
run("b", "midi", "send", "pad", "90", "10", "7F", "--profile", "block")
steps = kick("b")
leds = js("b", "controller")["leds"]
flight = js("b", "jam")["overlay"]
hold("b", False)
print("step %s, LED %d, %d in flight" % ("off" if steps[2] == "-" else "on", leds[0][2], flight))
EOF
check "it reaches the authority as the step bob set" '"note":36,"on":true,"resolution":24,"step":2' py <<'EOF'
until(lambda: kick("a")[2] != "-")
print([l for l in run("a", "journal").splitlines() if " bob " in l][-1])
EOF
check "pressing it again clears it, the same way" "off off off" py <<'EOF'
run("b", "midi", "send", "pad", "90", "10", "7F", "--profile", "block")
until(lambda: js("b", "jam")["overlay"] == 0 and all(kick(d)[2] == "-" for d in "abc"))
print(" ".join("off" if kick(d)[2] == "-" else "on" for d in "abc"))
EOF
check "bob turns a Block knob: everyone gets the value" "same value everywhere" py <<'EOF'
page = js("b", "controller")["knob_params"]
path = page[0]
was = run("b", "get", path).split("=")[-1].strip()
# From where the knob is (it picks the value up), then on.
for v in ("19", "24", "30"):
    run("b", "midi", "send", "pad", "B0", "01", v, "--profile", "block")
mine = run("b", "get", path).split("=")[-1].strip()
assert mine != was, (was, mine)
vals = lambda: {d: run(d, "get", path).split("=")[-1].strip() for d in "abc"}
until(lambda: set(vals().values()) == {mine})
vals = vals()
print("%s %s -> %s on bob; %s" % (path, was, mine, "same value everywhere" if len(set(vals.values())) == 1 and mine in vals.values() else vals))
EOF
check "a CC bob mapped to the tempo goes up as a param.set, not shown first" "120 at once; 161.1 everywhere after" py <<'EOF'
run("b", "cc", "map", "pad", "21", "transport.tempo", "--no-pickup")
until(lambda: js("b", "jam")["overlay"] == 0 and js("b", "jam")["pending"] == 0)
# Held: the tempo cannot come back before bob reads it.
hold("b")
run("b", "midi", "send", "pad", "B0", "15", "40")
now = float(run("b", "get", "transport.tempo").split("=")[-1])
hold("b", False)
tempo = lambda: {round(float(run(d, "get", "transport.tempo").split("=")[-1]), 1) for d in "abc"}
until(lambda: tempo() == {161.1})
vals = tempo()
print("%g at once; %s" % (now, "%g everywhere after" % vals.pop() if len(vals) == 1 else vals))
EOF
s b cc unmap pad 21
s b set transport.tempo 120
# Something to hear, from both bridges at once.
s b pattern set kick "x---x---x-x-x---" &
s c pattern set sd "----x-------x---"
wait
check "everyone agrees at the end" "agree at seq" agree a b c
check "and renders the same audio" "identical" renders_match a b c
check "bob's bridge counts what it showed first" "rolled back 1" on b jam

# ---- the link down ------------------------------------------------------------
# A knob bob drags while his bridge's link is down cannot go up as
# performance (its events would be lost): it is an edit shown first, sent
# when the link is back, so it survives the resync. The authority stops
# and comes back on its port.
PORT=$(python3 -c "import json; print(json.load(open('$TMP/a/4sd.json'))['url'].rsplit(':', 1)[1])")
kill -9 "$(python3 -c "import json; print(json.load(open('$TMP/a/4sd.json'))['pid'])")"
check "with the link down, bob's drag is shown first and waits" "0.33 with 1 in flight (link down)" py <<'EOF'
deadline = time.time() + 10
while js("b", "jam").get("connected", True) and time.time() < deadline:
    time.sleep(0.1)
run("b", "set", "drums.kick.level", "0.33", "--gesture")
st = js("b", "jam")
print("%s with %d in flight (link %s)" % (run("b", "get", "drums.kick.level").split("=")[-1].strip(), st["overlay"], "up" if st["connected"] else "down"))
EOF
on a daemon start --no-audio --no-midi --listen "127.0.0.1:$PORT" >/dev/null
check "and it reaches the authority when the link is back" "drums.kick.level 0.33 on a, 0.33 on b" py <<'EOF'
level = lambda d: run(d, "get", "drums.kick.level").split("=")[-1].strip()
deadline = time.time() + 30
while time.time() < deadline and not (js("b", "jam").get("connected") and level("a") == level("b") == "0.33"):
    time.sleep(0.2)
print("drums.kick.level %s on a, %s on b" % (level("a"), level("b")))
EOF
check "and the jam agrees" "agree at seq" agree a b c
echo "all $pass checks passed"
