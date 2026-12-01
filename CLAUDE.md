# crabwave

Listen to a shared music queue with friends, peer to peer. Terminal app in Rust.
Read `docs/ARCHITECTURE.md` and `docs/PROTOCOL.md` before changing behaviour.

## Commands

- `cargo test`: all tests (unit + simulated multi-peer rooms). Must pass before every commit.
- `cargo clippy --all-targets -- -D warnings`: must be clean.
- `cargo fmt --all`: runs automatically after edits via `.claude/settings.json`.

## Rules

- **`crabwave-core` stays pure.** No I/O, no async, no real clocks, no threads, no new
  dependencies beyond serde without asking. Time comes in as an argument (`HostMs` /
  `LocalMs`); work goes out as effects (`LeaderEffect`, `PeerEffect`, `PlayerCmd`).
- **Every behaviour change to sync/queue logic gets a scenario in
  `crates/crabwave-core/tests/room_sync.rs`** using the `Sim` harness in `tests/common/`.
  Extend the harness (lossy links, reordering, leaving peers...) rather than testing by hand.
- Adapters (network, mpv, yt-dlp, TUI) live in their own crates and only translate
  between the real world and core's inputs/effects. Keep logic out of them.
- Protocol changes: update `docs/PROTOCOL.md` in the same change.
- Everything received from the network is untrusted: the leader ignores unknown peers and
  overwrites `from` on chat. Keep it that way; validate sizes when adding fields.

## External crates and tools

- Fast-moving APIs (iroh especially): pin exact versions in `Cargo.toml` and read the
  actual source in `~/.cargo/registry/src/` or docs.rs for that version. Do not rely on
  memory of the API.
- Runtime tools: `mpv` (controlled over its JSON IPC socket) and `yt-dlp` (subprocess).
  For headless tests: `mpv --idle --ao=null --input-ipc-server=<socket>`.

## Things only the human can verify

Real NAT traversal across different networks, and whether playback *sounds* in sync.
When a change touches those, say so and describe how to test it manually.
