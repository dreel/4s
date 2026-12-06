#!/usr/bin/env bash
# Jamming, phase 2 (RFC 0014): what an authority offers its bridges, driven
# as a bridge would through the CLI's debugging commands (`4s jam follow`,
# `4s jam submit`) against a headless 4sd on a random port in its own data
# dir.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || export PATH="$HOME/.cargo/bin:$PATH"
cargo build -q -p fours-daemon -p fours-cli

BIN=target/debug/4s
TMP=$(mktemp -d)
export FOURS_DATA_DIR="$TMP/data"
unset FOURS_URL FOURS_TOKEN
export FOURS_USER=ann
trap '"$BIN" daemon stop --force >/dev/null 2>&1 || true; rm -rf "$TMP"' EXIT
s() { "$BIN" "$@" >/dev/null; }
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
field() { python3 -c "import json, sys; print(json.load(sys.stdin)['$1'])"; }

s daemon start --no-audio --no-midi --listen 127.0.0.1:0
check "a daemon is its own authority" "authority (0 bridges)" "$BIN" jam
check "a follower gets a snapshot" "snapshot: 1 instruments, 1 channels, stopped" "$BIN" jam follow
EPOCH=$("$BIN" --json jam follow | field epoch)
SEQ=$("$BIN" --json jam | field seq)

# Edits become ops: the keys they changed, under their user.
s pattern set kick "x---x---x---x---"
s set drums.clap.level 0.3
s trigger kick
s play
s locate 4
s stop
s metronome on
check "the ops since a seq catch a bridge up: one per edit, none for a note" $'\n6 ops' "$BIN" jam follow --epoch "$EPOCH" --since "$SEQ"
check "each with the keys it changed" "ann param.set" "$BIN" jam follow --epoch "$EPOCH" --since "$SEQ"
check "transport and metronome travel too" "transport:locate" "$BIN" jam follow --epoch "$EPOCH" --since "$SEQ"
check "an older epoch gets a snapshot" "snapshot:" "$BIN" jam follow --epoch old --since "$SEQ"
check "so does a seq the authority no longer has" "snapshot:" "$BIN" jam follow --epoch "$EPOCH" --since 999999
NOW=$("$BIN" --json jam | field seq)
check "nothing new: no ops" $'\n0 ops' "$BIN" jam follow --epoch "$EPOCH" --since "$NOW"
check "the status hash is the follow's" "$("$BIN" --json jam | field hash)" "$BIN" jam follow --epoch "$EPOCH" --since "$NOW"

# A bridge's request runs as its client and user, once per op id.
P='{"path":"drums.kick.tune","value":0.3}'
FIRST=$(FOURS_USER=bob "$BIN" --json jam submit dup-1 param.set "$P")
check "a bridge's request runs" '"value": 0.3' echo "$FIRST"
check "sent again with its op id, it runs once" "$FIRST" env FOURS_USER=bob "$BIN" --json jam submit dup-1 param.set "$P"
check "(one journal entry)" "one" sh -c "'$BIN' journal --limit 200 | grep -c drums.kick.tune | sed 's/^1$/one/'"
check "journaled as its user, from the bridge's client (bridge/client)" "bob  cli/cli" "$BIN" journal --limit 3
check "connection methods are not run for a bridge's client" "is not run for a bridge's client" "$BIN" jam submit x-1 daemon.info
check "a bridged undo is that user's undo" '"user": "bob"' env FOURS_USER=bob "$BIN" --json jam submit undo-1 history.undo
check "(the authority's own user still has theirs)" "param.set drums.clap.level" "$BIN" history

# A project that is replaced makes followers take a snapshot.
NOW=$("$BIN" --json jam | field seq)
s project new
check "a new project is an op that asks for a snapshot" "snapshot:" "$BIN" jam follow --epoch "$EPOCH" --since "$NOW"
check "no bridges stay after their connection goes" "(no bridges)" soon "(no bridges)" "$BIN" peers

echo "all $pass checks passed"
