#!/usr/bin/env bash
# Opens a local room in tmux: a host plus N joiners, each with its own cache dir.
#
#   scripts/dev-room.sh [joiners=2] [--silent]
#
# --silent plays through mpv's null audio output (no sound, timing still real).
# Attach with `tmux attach -t crabwave-dev`; quit everything with
# `tmux kill-session -t crabwave-dev`.
set -euo pipefail

joiners=2
silent=0
for arg in "$@"; do
  case "$arg" in
    --silent) silent=1 ;;
    ''|*[!0-9]*) echo "usage: $0 [joiners] [--silent]" >&2; exit 2 ;;
    *) joiners=$arg ;;
  esac
done

root=$(cd "$(dirname "$0")/.." && pwd)
cargo build --quiet --manifest-path "$root/Cargo.toml"
bin="$root/target/debug/crabwave"
session=crabwave-dev
work=$(mktemp -d -t crabwave-dev.XXXXXX)

path="$PATH"
if [ "$silent" = 1 ]; then
  mkdir -p "$work/bin"
  printf '#!/bin/sh\nexec %s --ao=null "$@"\n' "$(command -v mpv)" > "$work/bin/mpv"
  chmod +x "$work/bin/mpv"
  path="$work/bin:$PATH"
fi

# Separate caches: peers on one machine would otherwise download into the same files.
peer() { echo "PATH='$path' XDG_CACHE_HOME='$work/$1' '$bin' $2 --name $1 --local; read -r -p 'press enter to close'"; }

tmux kill-session -t "$session" 2>/dev/null || true
tmux new-session -d -s "$session" -x 200 -y 50 "$(peer host host)"

ticket=
for _ in $(seq 50); do
  ticket=$(tmux capture-pane -p -t "$session" | grep -m1 '^cw1' || true)
  [ -n "$ticket" ] && break
  sleep 0.2
done
[ -n "$ticket" ] || { echo "host did not print a ticket" >&2; exit 1; }

for i in $(seq "$joiners"); do
  tmux split-window -t "$session" "$(peer "peer$i" "join $ticket")"
  tmux select-layout -t "$session" tiled >/dev/null
done
tmux select-pane -t "$session.0"

echo "room running in tmux session '$session' (caches in $work)"
echo "attach: tmux attach -t $session"
