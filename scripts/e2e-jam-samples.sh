#!/usr/bin/env bash
# Jamming, phase 5 (RFC 0014): samples travel. An authority and two
# bridges on simulated 40 ms links, then a third that joins late, driven
# only through the CLI. A file loaded on one bridge goes to the authority
# first (its SHA-256 checked) and then into the jam's state by hash; the
# other replicas fetch it (`blob.get`) and play it, bit-identically. A pad
# whose blob has not arrived is silent and says it is downloading; an
# upload that does not hash as claimed is refused; a bridge's blob cache
# keeps to its cap by dropping what no pad plays. No check reads inside a
# timing window: the downloading pad is seen with the bridge's requests
# held (`4s jam hold --up`), and everything else is waited for.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || export PATH="$HOME/.cargo/bin:$PATH"
cargo build -q -p fours-daemon -p fours-cli

BIN=target/debug/4s
TMP=$(mktemp -d)
unset FOURS_URL FOURS_DATA_DIR FOURS_TOKEN FOURS_JOIN_TOKEN FOURS_BLOB_CACHE_MB
who() { case $1 in a) echo ann ;; b) echo bob ;; c) echo cat ;; d) echo dan ;; e) echo eve ;; esac; }
on() { # on <a|b|c|d> <4s args...>: run the CLI against that daemon, as its user
  local d=$1; shift
  FOURS_DATA_DIR="$TMP/$d" FOURS_USER="$(who "$d")" "$BIN" "$@"
}
s() { on "$@" >/dev/null; }
trap 'for d in a b c d e; do on $d daemon stop --force </dev/null >/dev/null 2>&1 || true; done; rm -rf "$TMP"' EXIT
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
import hashlib, json, os, subprocess, sys, time
bin, tmp = sys.argv[1:3]
who = {"a": "ann", "b": "bob", "c": "cat", "d": "dan", "e": "eve"}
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
def sha(name):
    return hashlib.sha256(open(f"{tmp}/files/{name}", "rb").read()).hexdigest()
def pad(d, n):
    return next((p for p in js(d, "sampler")["pads"] if p["pad"] == n), None)
def blobs(d):
    try:
        return sorted(f.split(".")[0] for f in os.listdir(f"{tmp}/{d}/blobs") if not f.startswith("."))
    except FileNotFoundError:
        return []
$(cat)
EOF
}

# Until every daemon named reports the same seq and hash (samples in it),
# each bridge has checked it against the authority's, none has edits in
# flight, and none is still fetching a sample.
agree() { # agree <daemons...>
  py "$@" <<'EOF'
ds = sys.argv[3:]
deadline = time.time() + 30
while True:
    st = {d: js(d, "jam") for d in ds}
    same = len({(s["seq"], s["hash"]) for s in st.values()}) == 1
    settled = all(s["role"] == "authority" or (s["checked"] == s["seq"] and s["agree"] and s["overlay"] == 0 and s["blobs_wanted"] == 0) for s in st.values())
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

# Bit-identical renders from every daemon named, and they are not silent.
renders_match() { # renders_match <daemons...>
  local d sums=() peak
  for d in "$@"; do
    peak=$(on "$d" --json render --bars 2 --tail 0.5 --out renders/jam.wav | python3 -c "import json, sys; print(json.load(sys.stdin)['peak'])")
    sums+=("$(shasum -a 256 "$TMP/$d/renders/jam.wav" | cut -c1-16)")
  done
  if [[ $(printf '%s\n' "${sums[@]}" | sort -u | wc -l) -eq 1 ]]; then echo "identical (${sums[0]}, peak $peak)"; else echo "differ: ${sums[*]}"; fi
}

# Test files, on "bob's machine" (none of them is in any data dir).
mkdir -p "$TMP/files"
python3 - "$TMP/files" <<'EOF'
import math, struct, sys, wave
def tone(name, secs, hz):
    n = int(48000 * secs)
    with wave.open(f"{sys.argv[1]}/{name}", "wb") as w:
        w.setnchannels(2); w.setsampwidth(2); w.setframerate(48000)
        w.writeframes(b"".join(struct.pack("<hh", v, v) for v in (int(12000 * math.sin(2 * math.pi * hz * i / 48000) * (1 - i / n)) for i in range(n))))
tone("kick.wav", 0.2, 110)   # 38 KB
tone("snare.wav", 0.3, 330)  # 58 KB
tone("big1.wav", 0.5, 440)   # 96 KB
tone("big2.wav", 0.4, 550)   # 77 KB
tone("tiny.wav", 0.1, 660)   # 19 KB
EOF

start a
URL=$(python3 -c "import json; print(json.load(open('$TMP/a/4sd.json'))['url'])")
start b --join "$URL" --sim-network 40,0,0
# Cat's blob cache holds 150 KB: the samples her pads play, and little more.
FOURS_BLOB_CACHE_MB=0.15 start c --join "$URL" --sim-network 40,0,0
s a instrument add sampler
s a clip add sampler 0 C2 --len 24
s a clip add sampler 48 C#2 --len 24
s a song place sampler --at 1 --bars 4
check "everyone has the authority's project" "agree at seq" agree a b c

# ---- a sample from a bridge -----------------------------------------------
check "bob loads a file from his machine into pad 1, from his bridge" "kick.wav" on b sampler load 1 "$TMP/files/kick.wav"
check "the authority has it, named by its SHA-256" "hash ok" py <<'EOF'
p = pad("a", 1)
print("pad 1 %s, hash %s" % (p["name"], "ok" if p["hash"] == sha("kick.wav") else "WRONG: %s" % p["hash"]))
EOF
check "and journals bob's load of the file it stored (no audio in the journal)" "bob  bridge:bob/" py <<'EOF'
print([l for l in run("a", "journal", "--limit", "200").splitlines() if "sampler.load" in l][-1])
EOF
check "bob's bridge had it already (it sent it): no fetch, playing" "bob: not downloading, in the cache" py <<'EOF'
p = until(lambda: pad("b", 1))
print("bob: %s, %s" % ("downloading" if p["downloading"] else "not downloading", "in the cache" if sha("kick.wav") in blobs("b") else "NOT CACHED"))
EOF
check "cat's bridge fetches it from the authority and plays it" "cat: playing, fetched into her cache" py <<'EOF'
p = until(lambda: (lambda p: p if p and not p["downloading"] else None)(pad("c", 1)))
print("cat: %s, %s" % ("playing" if p and p["hash"] == sha("kick.wav") else "NOT PLAYING %s" % p, "fetched into her cache" if sha("kick.wav") in blobs("c") else "NOT CACHED"))
EOF
check "the hashes agree, samples in them" "agree at seq" agree a b c
check "and all three render the same audio, bit for bit" "identical" renders_match a b c

# ---- a pad waiting for its blob -------------------------------------------
# Cat's requests are held (what comes down still arrives): bob's next load
# reaches her bridge, and its blob.get waits.
check "while cat's fetch waits, her pad 2 says it is downloading and is silent" "downloading, silent" py <<'EOF'
assert js("c", "jam", "hold", "--up")["held"]
run("b", "sampler", "load", "2", f"{tmp}/files/snare.wav")
p = until(lambda: pad("c", 2), 10)
# Silent: her render is not the authority's (which plays the snare).
def digest(d):
    run(d, "render", "--bars", "2", "--tail", "0.5", "--out", "renders/waiting.wav")
    return hashlib.sha256(open(f"{tmp}/{d}/renders/waiting.wav", "rb").read()).hexdigest()
print("pad 2 %s, %s (fetching %d)" % ("downloading" if p and p["downloading"] else "NOT DOWNLOADING %s" % p, "silent" if digest("c") != digest("a") else "NOT SILENT", js("c", "jam")["blobs_wanted"]))
EOF
check "released, it arrives and plays" "pad 2 playing" py <<'EOF'
assert not js("c", "jam", "hold", "--off")["held"]
p = until(lambda: (lambda p: p if p and not p["downloading"] else None)(pad("c", 2)))
print("pad 2 %s" % ("playing" if p and p["hash"] == sha("snare.wav") else "NOT PLAYING %s" % pad("c", 2)))
EOF
check "the jam agrees" "agree at seq" agree a b c
check "and renders the same" "identical" renders_match a b c

# ---- a region of a pad's sample, from a bridge -------------------------------
# The sample editor loads a region of a pad by the pad's path, which in a
# jam is a path on the authority's host: the bridge sends that load up as
# it is (it neither reads the path here nor uploads the file again).
check "bob's region of pad 1 (a load of the pad's own path) goes up as it is" "region 0.02-0.12 on a, b, c; nothing uploaded again" py <<'EOF'
def sent():
    return open(f"{tmp}/b/logs/4sd.log").read().count("sampler.load: sending")
before = sent()
src = pad("b", 1)["path"]
# As the app sends it (the CLI would upload a file it can read here).
out = run("b", "call", "sampler.load", json.dumps({"pad": 1, "path": src, "start": 0.02, "end": 0.12}))
def region(d):
    p = pad(d, 1)
    return p and abs(p["start"] - 0.02) < 1e-6 and abs(p["end"] - 0.12) < 1e-6 and not p["downloading"]
ok = [d for d in "abc" if until(lambda: region(d), 10)]
print("region 0.02-0.12 on %s; %s" % (", ".join(ok) or "NONE (%s)" % out, "nothing uploaded again" if before >= 2 and sent() == before else "SENT %d -> %d" % (before, sent())))
EOF
check "the jam agrees" "agree at seq" agree a b c
check "and renders the same" "identical" renders_match a b c

# ---- what is refused ------------------------------------------------------
check "an upload whose bytes do not hash as claimed is refused" "refused" on a sample upload "$TMP/files/kick.wav" --hash 0000000000000000000000000000000000000000000000000000000000000000
check "(and nothing of it is kept)" "not kept" py <<'EOF'
left = os.listdir(f"{tmp}/a/uploads") if os.path.isdir(f"{tmp}/a/uploads") else []
print("not kept" if not left else left)
EOF
check "a blob nobody has is not found" "no sample here has the hash" on a blob get 1111111111111111111111111111111111111111111111111111111111111111
check "\`4s blob get\` fetches one by hash, checked" "same bytes" py <<'EOF'
run("c", "blob", "get", sha("kick.wav"), "-o", f"{tmp}/kick-back.wav")
print("same bytes" if open(f"{tmp}/kick-back.wav", "rb").read() == open(f"{tmp}/files/kick.wav", "rb").read() else "DIFFERENT")
EOF

# ---- the cache cap ---------------------------------------------------------
# Pad 3 plays big1, then big2: big1 is then played by nobody and is the
# one to go when cat's cache is over its cap; what pads play stays.
check "cat's cache drops the sample no pad plays, and keeps the ones they do" "big1 evicted; kick, snare, big2 kept" py <<'EOF'
run("b", "sampler", "load", "3", f"{tmp}/files/big1.wav")
until(lambda: sha("big1.wav") in blobs("c") and not pad("c", 3)["downloading"])
run("b", "sampler", "load", "3", f"{tmp}/files/big2.wav")
until(lambda: (lambda p: p and p["hash"] == sha("big2.wav") and not p["downloading"])(pad("c", 3)))
have = blobs("c")
kept = [n for n in ("kick", "snare", "big2") if sha(n + ".wav") in have]
print(("big1 evicted" if sha("big1.wav") not in have else "big1 KEPT") + "; " + ", ".join(kept) + " kept")
EOF
check "(cat's log says so)" "blob cache: evicted" grep -h "blob cache: evicted" "$TMP/c/logs/4sd.log"
check "the jam agrees" "agree at seq" agree a b c

# A region that falls between frames at 44.1 kHz (for eve, below).
check "ann plays a region of pad 2 (from the authority)" "pad 2 region set" py <<'EOF'
src = pad("a", 2)["path"]
run("a", "call", "sampler.load", json.dumps({"pad": 2, "path": src, "start": 0.0123, "end": 0.2345}))
p = pad("a", 2)
print("pad 2 region set" if abs(p["start"] - 0.0123) < 1e-4 and abs(p["end"] - 0.2345) < 1e-4 else "NOT SET %s" % p)
EOF

# ---- a late joiner ---------------------------------------------------------
start d --join "$URL" --sim-network 40,0,0
check "a bridge that joins late fetches every sample the pads play" "3 of 3 fetched" py <<'EOF'
want = [sha(n) for n in ("kick.wav", "snare.wav", "big2.wav")]
until(lambda: all(h in blobs("d") for h in want) and all(not p["downloading"] for p in js("d", "sampler")["pads"]), 30)
print("%d of 3 fetched" % sum(h in blobs("d") for h in want))
EOF
check "everyone agrees" "agree at seq" agree a b c d
check "and all four render the same audio" "identical" renders_match a b c d

# ---- a bridge at another engine rate --------------------------------------
# Eve's engine runs at 44.1 kHz: her pads cut their frames at her rate, but
# the state she hashes keeps the regions as the authority names them.
FOURS_NULL_SAMPLE_RATE=44100 start e --join "$URL" --sim-network 40,0,0
check "eve's bridge, at 44.1 kHz, fetches the samples and plays them" "3 pads playing at 44100 Hz" py <<'EOF'
def pads():
    try:
        return js("e", "sampler")["pads"]
    except ValueError:  # not joined yet: no sampler here
        return []
until(lambda: (lambda ps: len(ps) == 3 and all(not p["downloading"] for p in ps))(pads()), 30)
ps = pads()
print("%d pads playing at %d Hz" % (sum(1 for p in ps if not p["downloading"] and p["seconds"] > 0), js("e", "state")["audio"]["sample_rate"]))
EOF
check "and her hash agrees with everyone's, regions in it" "agree at seq" agree a b c d e

# ---- a sample too large to fetch -------------------------------------------
# Eve joins again fetching at most 70 KB: pad 3's sample (77 KB) is given
# up on at once (its pad silent, saying why), and samples loaded after it
# still arrive.
s e daemon stop --force
rm -rf "$TMP/e/blobs"
FOURS_BLOB_MAX_MB=0.07 start e --join "$URL" --sim-network 40,0,0
check "a sample over the bridge's limit is given up on, and says why" "pad 3 unavailable (over the 0.07 MB limit), not downloading; pads 1 and 2 playing" py <<'EOF'
def p3():
    try:
        return pad("e", 3)
    except ValueError:
        return None
here = lambda n: (lambda p: p and not p["downloading"] and not p["unavailable"])(pad("e", n))
until(lambda: (p3() or {}).get("unavailable") and here(1) and here(2), 30)
p = pad("e", 3)
ok12 = here(1) and here(2)
print("pad 3 %s (%s), %s; pads 1 and 2 %s" % ("unavailable" if p["unavailable"] else "AVAILABLE", (p["unavailable"] or "").split(": ")[-1], "downloading" if p["downloading"] else "not downloading", "playing" if ok12 else "NOT PLAYING"))
EOF
check "a sample loaded after it (pad 4) still arrives" "pad 4 playing on eve" py <<'EOF'
run("b", "sampler", "load", "4", f"{tmp}/files/tiny.wav")
until(lambda: (lambda p: p and p["hash"] == sha("tiny.wav") and not p["downloading"])(pad("e", 4)), 30)
p = pad("e", 4)
print("pad 4 %s on eve" % ("playing" if p and p["hash"] == sha("tiny.wav") and not p["downloading"] and not p["unavailable"] else "NOT PLAYING %s" % p))
run("b", "sampler", "clear", "4")
EOF
check "and her hash still agrees (a pad waiting or given up on is the same state)" "agree at seq" agree a b c d e

# ---- the project format ------------------------------------------------------
# A save writes each sample's hash (format 9); a format-8 bundle (no
# hashes) is hashed as it loads.
check "a saved project names each sample's SHA-256 (format 9)" "format 9: 3 samples, each with the hash of its bundle file" py <<'EOF'
run("a", "project", "save", f"{tmp}/song.4s")
f = json.load(open(f"{tmp}/song.4s/project.json"))
pads = [e for pads in f["samples"].values() for e in pads.values()]
ok = all(isinstance(e, dict) and e.get("hash") == hashlib.sha256(open(f"{tmp}/song.4s/" + e["path"], "rb").read()).hexdigest() for e in pads)
print("format %d: %d samples, %s" % (f["format_version"], len(pads), "each with the hash of its bundle file" if ok else "WRONG %s" % pads))
EOF
check "a format-8 project (no hashes) gets them as it loads" "3 pads hashed" py <<'EOF'
f = json.load(open(f"{tmp}/song.4s/project.json"))
f["format_version"] = 8
for pads in f["samples"].values():
    for e in pads.values():
        e.pop("hash")
json.dump(f, open(f"{tmp}/song.4s/project.json", "w"))
run("a", "project", "load", f"{tmp}/song.4s")
ps = js("a", "sampler")["pads"]
print("%d pads hashed" % sum(1 for p in ps if p["hash"] == hashlib.sha256(open(p["path"], "rb").read()).hexdigest()))
EOF
check "and the jam agrees on it, samples fetched" "agree at seq" agree a b c d
echo "all $pass checks passed"
