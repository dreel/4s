#!/usr/bin/env bash
# Preview mode (RFC 0015), driven only through the CLI: first solo (an
# authority with nobody following), then in a jam (that authority and two
# bridges on simulated 40 ms links, and a third that joins late). Edits
# made in preview apply where they are made (a render there hears them)
# but are held: not journaled, not sent. Others' edits keep arriving, and
# one to a held key flags it as conflicted while the held value stays.
# Notes stay live. A send is one change and one undo step everywhere; a
# cancel puts the shared state back. Hashes agree throughout. No check
# reads inside a timing window: everything is waited for.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || export PATH="$HOME/.cargo/bin:$PATH"
cargo build -q -p fours-daemon -p fours-cli

BIN=target/debug/4s
TMP=$(mktemp -d)
unset FOURS_URL FOURS_DATA_DIR FOURS_TOKEN FOURS_JOIN_TOKEN
who() { case $1 in a) echo ann ;; b) echo bob ;; c) echo cat ;; d) echo dan ;; esac; }
on() { # on <a|b|c|d> <4s args...>: run the CLI against that daemon, as its user
  local d=$1; shift
  FOURS_DATA_DIR="$TMP/$d" FOURS_USER="$(who "$d")" "$BIN" "$@"
}
s() { on "$@" >/dev/null; }
trap 'for d in a b c d; do on $d daemon stop --force </dev/null >/dev/null 2>&1 || true; done; rm -rf "$TMP"' EXIT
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
# Python with the CLI at hand: run(d, *args) -> output, js(d, *args) ->
# JSON, until(pred), render(d) -> the digest of a 2-bar render there.
py() {
  python3 - "$BIN" "$TMP" "$@" <<EOF
import hashlib, json, os, subprocess, sys, time
bin, tmp = sys.argv[1:3]
who = {"a": "ann", "b": "bob", "c": "cat", "d": "dan"}
def run(d, *args):
    env = dict(os.environ, FOURS_DATA_DIR=f"{tmp}/{d}", FOURS_USER=who[d])
    p = subprocess.run([bin, *args], env=env, capture_output=True, text=True)
    return (p.stdout + p.stderr).strip()
def js(d, *args):
    return json.loads(run(d, "--json", *args))
def until(pred, secs=20):
    end = time.time() + secs
    while True:
        v = pred()
        if v or time.time() > end:
            return v
        time.sleep(0.1)
def get(d, path):
    return js(d, "get", path)["value"]
def render(d):
    run(d, "render", "--bars", "2", "--tail", "0.5", "--out", "renders/p.wav")
    return hashlib.sha256(open(f"{tmp}/{d}/renders/p.wav", "rb").read()).hexdigest()[:16]
def remember(name, v):
    open(f"{tmp}/{name}", "w").write(json.dumps(v))
def recall(name):
    return json.loads(open(f"{tmp}/{name}").read())
$(cat)
EOF
}

# Until every daemon named reports the same seq and hash, each bridge has
# checked it against the authority's, and none has edits in flight.
agree() { # agree <daemons...>
  py "$@" <<'EOF'
ds = sys.argv[3:]
deadline = time.time() + 30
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

start a
s a pattern set kick "x---x---x---x---"

# ---- solo ------------------------------------------------------------------
check "solo: before preview, ann's render" "rendered" py <<'EOF'
remember("r0", render("a"))
print("rendered", recall("r0"))
EOF
check "ann enters preview" "preview on (by ann)" on a preview on
check "her edits apply and are heard here, but are not journaled" "keys held; render changed; journal unchanged" py <<'EOF'
seq = js("a", "jam")["seq"]
run("a", "pattern", "set", "kick", "x-x-x-x-x-x-x-x-")
run("a", "set", "mixer.1.pan", "-0.5")
p = js("a", "preview")
remember("r1", render("a"))
print("%s keys held; render %s; journal %s" % ("pan and kick" if "param:mixer.1.pan" in p["held"] and len(p["held"]) > 1 else "WRONG %s" % p["held"], "changed" if recall("r1") != recall("r0") else "SAME", "unchanged" if js("a", "jam")["seq"] == seq else "GREW"))
EOF
check "adding an instrument is refused in preview" "not held in preview mode" on a instrument add poly
check "and so is undo" "not held in preview mode" on a undo
check "a save in preview writes the shared state (the held pan is not in it)" "pan saved as 0.0, not the held -0.5" py <<'EOF'
run("a", "project", "save", f"{tmp}/solo.4s")
f = json.load(open(f"{tmp}/solo.4s/project.json"))
pan = f.get("params", {}).get("mixer.1.pan")
print("pan saved as %s, not the held -0.5" % pan if pan == 0 else "SAVED THE HELD %s" % pan)
EOF
check "send: one journal entry, as ann" "preview.apply" py <<'EOF'
seq = js("a", "jam")["seq"]
print(run("a", "preview", "send"))
print("%d new entries:" % (js("a", "jam")["seq"] - seq), [l for l in run("a", "journal", "--limit", "1").splitlines()][-1])
EOF
check "it is one undo step" "undo: preview (" on a history
check "and it plays what she heard" "same as in preview" py <<'EOF'
print("same as in preview" if render("a") == recall("r1") else "DIFFERENT")
EOF
check "one undo takes all of it back, bit for bit" "back to before" py <<'EOF'
run("a", "undo")
print("back to before" if render("a") == recall("r0") and get("a", "mixer.1.pan") == 0 else "NOT BACK (pan %s)" % get("a", "mixer.1.pan"))
EOF
check "redo brings it back" "sent again" py <<'EOF'
run("a", "redo")
print("sent again" if render("a") == recall("r1") else "NOT AGAIN")
EOF
check "cancel puts back the shared state, bit for bit" "preview off; render as before" py <<'EOF'
run("a", "preview", "on")
run("a", "pattern", "set", "kick", "xxxxxxxxxxxxxxxx")
run("a", "set", "mixer.1.pan", "0.9")
changed = render("a") != recall("r1")
off = run("a", "preview", "cancel")
print("%s; render %s" % (off, "as before" if changed and render("a") == recall("r1") and get("a", "mixer.1.pan") == -0.5 else "NOT RESTORED"))
EOF

# ---- in a jam --------------------------------------------------------------
URL=$(python3 -c "import json; print(json.load(open('$TMP/a/4sd.json'))['url'])")
start b --join "$URL" --sim-network 40,0,0
start c --join "$URL" --sim-network 40,0,0
s a instrument add poly
check "everyone has the authority's project" "agree at seq" agree a b c

check "bob previews on his bridge: held there, heard there, nobody else gets it" "bob: pan and snare held, render changed; ann and cat: unchanged, same render" py <<'EOF'
seq = js("a", "jam")["seq"]
base = render("a")
run("b", "preview", "on")
run("b", "pattern", "set", "snare", "----x-------x---")
run("b", "set", "mixer.1.pan", "0.25")
held = "pan and snare" if len(js("b", "preview")["held"]) > 1 else "WRONG"
mine = render("b")
# Nothing of it reaches the authority (or cat): their seq and renders.
time.sleep(0.5)
others = js("a", "jam")["seq"] == seq and render("a") == base and render("c") == base
print("bob: %s held, render %s; ann and cat: %s" % (held, "changed" if mine != base else "SAME", "unchanged, same render" if others else "CHANGED"))
EOF
check "the jam still agrees (a bridge hashes the shared state)" "agree at seq" agree a b c
check "ann's edit to a key bob holds: it reaches cat; bob keeps his, flagged" "cat 0.7; bob 0.25, CONFLICT: ann set it to 0.7" py <<'EOF'
run("a", "set", "mixer.1.pan", "0.7")
until(lambda: get("c", "mixer.1.pan") == 0.7)
until(lambda: js("b", "preview")["conflicts"])
print("cat %s; bob %s, %s" % (get("c", "mixer.1.pan"), get("b", "mixer.1.pan"), [l.strip() for l in run("b", "preview").splitlines() if "CONFLICT" in l][0].split("  ")[-1]))
EOF
check "others' edits to keys he does not hold arrive as usual" "bob has ann's volume" py <<'EOF'
run("a", "set", "mixer.1.volume", "0.6")
print("bob has ann's volume" if until(lambda: get("b", "mixer.1.volume") == 0.6) else "NOT ARRIVED")
EOF
# A fresh snapshot of the same project (a resync) while bob previews:
# he keeps what he holds, flagged as before, and the jam still agrees.
check "a resync while bob previews: he still holds pan and snare, pan 0.25, flagged" "held as before, pan 0.25, conflict" py <<'EOF'
before = sorted(js("b", "preview")["held"], key=json.dumps)
n = js("b", "jam")["resyncs"]
run("b", "jam", "resync")
assert until(lambda: js("b", "jam")["resyncs"] > n), "no resync"
p = js("b", "preview")
print("held %s, pan %s, %s" % ("as before" if sorted(p["held"], key=json.dumps) == before else "%s, was %s" % (p["held"], before), get("b", "mixer.1.pan"), "conflict" if any("pan" in c["key"] for c in p["conflicts"]) else "NO CONFLICT %s" % p["conflicts"]))
EOF
check "and the jam agrees after it" "agree at seq" agree a b c
check "notes stay live in preview: bob's held key is down on the authority" "held: bob/keys 48" py <<'EOF'
run("b", "perf", "C3", "--instrument", "synth", "--device", "keys")
until(lambda: js("a", "clock")["held"], 10)
print("held: " + ", ".join("%s/%s %d" % (h["user"], h["device"], h["note"]) for h in js("a", "clock")["held"]))
run("b", "perf", "C3", "--off", "--instrument", "synth", "--device", "keys")
EOF
check "agreed" "agree at seq" agree a b c
check "bob sends: one op, journaled once on the authority, as bob" "1 entry: bob" py <<'EOF'
seq = js("a", "jam")["seq"]
remember("bob_heard", render("b"))
print(run("b", "preview", "send"))
entries = js("a", "journal", "--limit", "20")["entries"]
new = [e for e in entries if e["seq"] > seq]
print("%d entry: %s %s (%d changes)" % (len(new), new[0]["user"], new[0]["method"], len(new[0]["changes"])))
EOF
check "his values win, and everyone hears what he heard" "pan 0.25 everywhere; renders identical" py <<'EOF'
until(lambda: all(get(d, "mixer.1.pan") == 0.25 for d in "abc"))
r = {d: render(d) for d in "abc"}
print("pan %s everywhere; renders %s" % (get("c", "mixer.1.pan"), "identical" if len(set(r.values())) == 1 and r["a"] == recall("bob_heard") else "DIFFER %s" % r))
EOF
check "the jam agrees" "agree at seq" agree a b c
check "it is one undo step for bob" "undo: preview (" on b history
check "bob's undo takes the whole send back everywhere (to ann's pan)" "pan 0.7 everywhere, no snare" py <<'EOF'
run("b", "undo")
until(lambda: all(get(d, "mixer.1.pan") == 0.7 for d in "abc"))
snare = [l for l in run("c", "pattern", "show", "snare").splitlines() if "x" in l.lower()]
print("pan %s everywhere, %s" % (get("a", "mixer.1.pan"), "no snare" if not snare else "SNARE %s" % snare))
EOF
check "cancel on a bridge: the shared value shows again, nothing sent" "bob 0.7, cancelled, nothing sent" py <<'EOF'
seq = js("a", "jam")["seq"]
run("b", "preview", "on")
run("b", "set", "mixer.1.pan", "-1")
was = get("b", "mixer.1.pan")
run("b", "preview", "cancel")
time.sleep(0.3)
print("bob %s, %s, %s" % (get("b", "mixer.1.pan"), "cancelled" if was == -1 and not js("b", "preview")["active"] else "NOT", "nothing sent" if js("a", "jam")["seq"] == seq else "SENT"))
EOF
check "a send whose target was removed meanwhile is refused as a whole" "no longer applies" py <<'EOF'
run("b", "preview", "on")
run("b", "set", "mixer.1.pan", "-0.3")
run("b", "set", "synth.cutoff", "0.9")
run("a", "instrument", "rm", "synth")
until(lambda: "synth" not in run("b", "instrument", "list"))
print(run("b", "preview", "send"))
EOF
check "nothing of it was applied, and bob's preview stays as it was" "pan 0.7 at the authority; bob still previews 2 keys" py <<'EOF'
p = js("b", "preview")
print("pan %s at the authority; bob %s %d keys" % (get("a", "mixer.1.pan"), "still previews" if p["active"] else "NOT PREVIEWING", len(p["held"])))
run("b", "preview", "cancel")
EOF
check "the jam agrees" "agree at seq" agree a b c

# ---- the authority previews ------------------------------------------------
check "ann previews on the authority: the bridges do not get her edit" "ann 0.2 held; bob and cat still 0.6" py <<'EOF'
run("a", "preview", "on")
run("a", "set", "mixer.1.volume", "0.2")
time.sleep(0.5)
print("ann %s held; bob and cat %s" % (get("a", "mixer.1.volume"), "still 0.6" if get("b", "mixer.1.volume") == 0.6 == get("c", "mixer.1.volume") else "CHANGED"))
EOF
check "cat's edit to the key ann holds reaches bob; ann keeps hers, flagged" "bob 0.9; ann 0.2, CONFLICT: cat set it to 0.9" py <<'EOF'
run("c", "set", "mixer.1.volume", "0.9")
until(lambda: get("b", "mixer.1.volume") == 0.9)
until(lambda: js("a", "preview")["conflicts"])
print("bob %s; ann %s, %s" % (get("b", "mixer.1.volume"), get("a", "mixer.1.volume"), [l.strip() for l in run("a", "preview").splitlines() if "CONFLICT" in l][0].split("  ")[-1]))
EOF
check "bob's step toggle runs on the shared step, not ann's held accent" "shared: on (bob on, cat on); ann: accent, CONFLICT" py <<'EOF'
run("a", "pattern", "step", "snare", "3", "accent")
run("b", "pattern", "toggle", "snare", "3")
def step(d):
    line = [l for l in run(d, "pattern", "show", "snare").splitlines() if "snare" in l][-1]
    return line.split("snare", 1)[1].replace(" ", "").replace("|", "")[2]
until(lambda: step("c") != "-")
until(lambda: len(js("a", "preview")["conflicts"]) > 1)
lv = {"x": "on", "X": "accent", "-": "off"}
conf = any(c["key"].startswith("event:drums.1.") and c["by"] == "bob" for c in js("a", "preview")["conflicts"])
print("shared: %s (bob %s, cat %s); ann: %s, %s" % (lv.get(step("c")), lv.get(step("b")), lv.get(step("c")), lv.get(step("a")), "CONFLICT" if conf else "no conflict %s" % js("a", "preview")["conflicts"]))
EOF
check "the jam agrees (the authority hashes the shared state)" "agree at seq" agree a b c
start d --join "$URL" --sim-network 40,0,0
check "a bridge joining while ann previews gets the shared state" "dan 0.9" py <<'EOF'
until(lambda: js("d", "jam")["checked"] is not None, 30)
print("dan %s" % get("d", "mixer.1.volume"))
EOF
check "everyone agrees" "agree at seq" agree a b c d
check "ann sends: her value reaches everyone" "0.2 everywhere" py <<'EOF'
run("a", "preview", "send")
until(lambda: all(get(d, "mixer.1.volume") == 0.2 for d in "abcd"))
print("%s everywhere" % get("d", "mixer.1.volume"))
EOF
check "and the jam agrees" "agree at seq" agree a b c d

# ---- a held clip removed meanwhile -----------------------------------------
check "cat adds a second drums clip" "2 clips" py <<'EOF'
run("c", "clip", "new", "drums", "--keep")
print("%d clips" % len(js("c", "clip", "list", "drums")["tracks"][0]["clips"]))
EOF
check "everyone has it" "agree at seq" agree a b c d
check "a clip removed while held: flagged, not made again (authority and bridge)" "ann: 1 clip, conflict; bob: 1 clip, conflict; cat: 1 clip" py <<'EOF'
n = lambda d: len(js(d, "clip", "list", "drums")["tracks"][0]["clips"])
run("a", "preview", "on")
run("a", "clip", "length", "drums", "12", "--clip", "2")
run("b", "preview", "on")
run("b", "clip", "rename", "drums", "held", "--clip", "2")
run("c", "clip", "del", "drums", "--clip", "2")
until(lambda: any(c["key"].startswith("clip:") for c in js("a", "preview")["conflicts"]))
until(lambda: any(c["key"].startswith("clip:") for c in js("b", "preview")["conflicts"]))
# Another request runs on the authority meanwhile (the held values go under
# it and come back): the clip is still not made again.
run("c", "set", "mixer.1.volume", "0.5")
until(lambda: get("a", "mixer.1.volume") == 0.5 and get("b", "mixer.1.volume") == 0.5)
fl = lambda d: "conflict" if any(c["key"].startswith("clip:") for c in js(d, "preview")["conflicts"]) else "NO CONFLICT"
print("ann: %d clip, %s; bob: %d clip, %s; cat: %d clip" % (n("a"), fl("a"), n("b"), fl("b"), n("c")))
EOF
check "ann's send of it is refused, and the clip still is not made again" "ann: refused, 1 clip, still previewing" py <<'EOF'
n = lambda d: len(js(d, "clip", "list", "drums")["tracks"][0]["clips"])
out = run("a", "preview", "send")
print("ann: %s, %d clip, %s" % ("refused" if "no longer applies" in out else "NOT REFUSED: " + out, n("a"), "still previewing" if js("a", "preview")["active"] else "NOT PREVIEWING"))
run("a", "preview", "cancel")
run("b", "preview", "cancel")
EOF
check "everyone agrees after both cancel" "agree at seq" agree a b c d

# ---- a new project ends a preview ------------------------------------------
check "bob's new project ends ann's preview on the authority; nothing of hers is kept" "ann: not previewing, volume as bob's" py <<'EOF'
run("a", "preview", "on")
run("a", "set", "mixer.master.volume", "0.33")
run("b", "project", "new")
until(lambda: not js("a", "preview")["active"])
print("ann: %s, volume %s" % ("not previewing" if not js("a", "preview")["active"] else "STILL PREVIEWING", "as bob's" if until(lambda: get("a", "mixer.master.volume") == get("b", "mixer.master.volume") != 0.33) else "%s, bob %s" % (get("a", "mixer.master.volume"), get("b", "mixer.master.volume"))))
EOF
check "everyone agrees" "agree at seq" agree a b c d
check "ann's new project ends bob's preview on his bridge" "bob: not previewing, volume as ann's" py <<'EOF'
run("b", "preview", "on")
run("b", "set", "mixer.master.volume", "0.44")
run("a", "project", "new")
until(lambda: not js("b", "preview")["active"])
print("bob: %s, volume %s" % ("not previewing" if not js("b", "preview")["active"] else "STILL PREVIEWING", "as ann's" if until(lambda: get("b", "mixer.master.volume") == get("a", "mixer.master.volume") != 0.44) else "%s, ann %s" % (get("b", "mixer.master.volume"), get("a", "mixer.master.volume"))))
EOF
check "and everyone agrees" "agree at seq" agree a b c d
check "a new project while bob's link is held ends his preview once it is back" "bob: not previewing, volume as ann's" py <<'EOF'
run("b", "preview", "on")
run("b", "set", "mixer.master.volume", "0.55")
assert js("b", "jam", "hold")["held"]
run("a", "set", "mixer.master.volume", "0.66")
run("a", "project", "new")
assert not js("b", "jam", "hold", "--off")["held"]
until(lambda: not js("b", "preview")["active"])
print("bob: %s, volume %s" % ("not previewing" if not js("b", "preview")["active"] else "STILL PREVIEWING", "as ann's" if until(lambda: get("b", "mixer.master.volume") == get("a", "mixer.master.volume") != 0.55) else "%s, ann %s" % (get("b", "mixer.master.volume"), get("a", "mixer.master.volume"))))
EOF
check "and then everyone agrees" "agree at seq" agree a b c d
# The authority restarts while bob previews: its project may be another
# (a snapshot from a new epoch), so his preview ends when he follows again.
s b preview on
s b set mixer.master.volume 0.12
PORT=$(python3 -c "import json; print(json.load(open('$TMP/a/4sd.json'))['url'].rsplit(':', 1)[1])")
kill -9 "$(python3 -c "import json; print(json.load(open('$TMP/a/4sd.json'))['pid'])")"
on a daemon start --no-audio --no-midi --listen "127.0.0.1:$PORT" >/dev/null
check "an authority restarted while bob previews: his preview ends when he follows again" "bob: not previewing, volume as ann's" py <<'EOF'
until(lambda: not js("b", "preview")["active"], 30)
print("bob: %s, volume %s" % ("not previewing" if not js("b", "preview")["active"] else "STILL PREVIEWING", "as ann's" if until(lambda: get("b", "mixer.master.volume") == get("a", "mixer.master.volume") != 0.12) else "%s, ann %s" % (get("b", "mixer.master.volume"), get("a", "mixer.master.volume"))))
EOF
check "and everyone agrees again" "agree at seq" agree a b c d
echo "all $pass checks passed"
