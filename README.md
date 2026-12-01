# crabwave 🦀🌊

Listen to a shared music queue with friends, peer to peer, from your terminal.
Like a Discord music bot, but without Discord: every peer downloads and plays the
tracks locally, and only small sync messages travel between you.

**Status:** early. The sync core is done and tested in simulation, and local playback
works, and rooms with chat work peer to peer. Shared queue is next. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Install

1. Download the latest build for your system from
   [Releases](https://github.com/esanchezverges/crabwave/releases):
   - **Linux** (any distro): `crabwave-…-x86_64-unknown-linux-musl.tar.gz`
   - **Windows**: `crabwave-…-x86_64-pc-windows-msvc.zip`

   Unpack it and put `crabwave` / `crabwave.exe` somewhere on your `PATH`.
2. Install the two tools crabwave drives:

   | System | Command |
   |---|---|
   | Arch | `sudo pacman -S mpv yt-dlp` |
   | Debian/Ubuntu | `sudo apt install mpv pipx && pipx install yt-dlp` (apt's yt-dlp is too old) |
   | Fedora | `sudo dnf install mpv yt-dlp` |
   | Windows | `winget install shinchiro.mpv` and `winget install yt-dlp.yt-dlp`, then open a new terminal |

3. Run `crabwave doctor`. It checks both tools and tells you what's missing.
   If a tool is installed but not on `PATH`, point to it with `CRABWAVE_MPV` / `CRABWAVE_YTDLP`.

Windows: use Windows Terminal. SmartScreen may warn about an unsigned `.exe`
(More info → Run anyway). Linux and Windows can be in the same room.

Keep yt-dlp updated (`winget upgrade yt-dlp.yt-dlp`, or your package manager): sites change
often and old versions stop working.

## Try it

```sh
cargo run -- play "https://www.youtube.com/watch?v=jNQXAC9IVRw"
cargo run -- play daft punk around the world      # search terms work too
```

Controls: `p` pause/resume, `s <seconds>` seek, enter shows the position, `q` quits.

Open a room and listen together (no server, no port forwarding):

```sh
cargo run -- host --name eric          # prints a cw1… ticket
cargo run -- join <ticket> --name ana  # on a friend's machine
```

In a room, type to chat, or:

| command | |
|---|---|
| `!add <url or search terms>` | queue a track (everyone downloads it, it starts when all are ready) |
| `!skip` | skip the current track |
| `!pause` / `!resume` | pause or resume for everyone |
| `!queue` | show the queue |
| `/quit` | leave |

`--local` keeps everything on 127.0.0.1 for testing. `scripts/dev-room.sh [joiners] [--silent]`
opens a host and joiners in tmux, each with its own cache.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

CI runs both on Linux and Windows for every PR. To publish a release, push a version tag:
`git tag v0.1.0 && git push origin v0.1.0`. GitHub Actions builds the Linux and Windows
binaries and attaches them to a new Release (tags with a dash, like `v0.2.0-rc1`, become
pre-releases).
