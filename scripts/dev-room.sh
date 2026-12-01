#!/usr/bin/env bash
# Opens a local room in tmux: a host plus N joiners, each with its own cache dir.
#
#   scripts/dev-room.sh [joiners=2] [--silent] [--plain] [--session NAME]
#
# --silent plays through mpv's null audio output (no sound, timing still real), and gives
#   each mpv an extra IPC socket, <work dir>/mpv-<pid>.sock, to read `time-pos` from
#   (crabwave's own IPC channel has no path).
# --plain runs the line-based client instead of the full-screen UI (easier to grep).
# --session names the tmux session (default: $CRABWAVE_DEV_SESSION, else crabwave-dev-<pid>,
# so several rooms can run side by side). An existing session is never touched: the script
# stops instead. It prints the session name to attach to and to kill when done.
set -euo pipefail

joiners=2
silent=0
plain=
session=${CRABWAVE_DEV_SESSION:-crabwave-dev-$$}
usage() { echo "usage: $0 [joiners] [--silent] [--plain] [--session NAME]" >&2; exit 2; }
while [ "$#" -gt 0 ]; do
  case "$1" in
    --silent) silent=1 ;;
    --plain) plain=--plain ;;
    --session) [ "$#" -ge 2 ] && [ -n "$2" ] || usage; session=$2; shift ;;
    ''|*[!0-9]*) usage ;;
    *) joiners=$1 ;;
  esac
  shift
done
if tmux has-session -t "=$session" 2>/dev/null; then
  echo "tmux session '$session' already exists; pick another with --session NAME" >&2
  exit 1
fi

root=$(cd "$(dirname "$0")/.." && pwd)
cargo build --quiet --manifest-path "$root/Cargo.toml"
bin="$root/target/debug/crabwave"
work=$(mktemp -d -t crabwave-dev.XXXXXX)

path="$PATH"
if [ "$silent" = 1 ]; then
  mkdir -p "$work/bin"
  printf '#!/bin/sh\nexec %s --ao=null --input-ipc-server="%s/mpv-$$.sock" "$@"\n' \
    "$(command -v mpv)" "$work" > "$work/bin/mpv"
  chmod +x "$work/bin/mpv"
  path="$work/bin:$PATH"
fi

# Separate caches: peers on one machine would otherwise download into the same files.
# Separate config dirs too, so the dev host doesn't use (or create) your real host key.
peer() { echo "PATH='$path' XDG_CACHE_HOME='$work/$1' XDG_CONFIG_HOME='$work/$1-config' '$bin' $2 --name $1 --local $plain; read -r -p 'press enter to close'"; }

tmux new-session -d -s "$session" -x 200 -y 50 "$(peer host host)"

ticket=
for _ in $(seq 50); do
  # The host prints the ticket before its UI takes over the screen: -a reads the screen
  # saved behind the UI, -J joins the ticket if it wrapped.
  ticket=$( { tmux capture-pane -p -J -t "$session"; tmux capture-pane -p -J -a -t "$session" 2>/dev/null; } \
    | grep -m1 '^cw2' || true)
  [ -n "$ticket" ] && break
  sleep 0.2
done
[ -n "$ticket" ] || { echo "host did not print a ticket" >&2; tmux kill-session -t "=$session"; exit 1; }

for i in $(seq "$joiners"); do
  tmux split-window -t "$session" "$(peer "peer$i" "join $ticket")"
  tmux select-layout -t "$session" tiled >/dev/null
done
tmux select-pane -t "$session.0"

echo "room running in tmux session '$session' (caches in $work)"
echo "attach: tmux attach -t $session"
echo "stop:   tmux kill-session -t $session"
