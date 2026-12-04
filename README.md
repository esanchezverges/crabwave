# crabwave 🦀🌊

Listen to a shared music queue with friends, peer to peer, from your terminal.
Like a Discord music bot, but without Discord: every peer downloads and plays the
tracks locally, and only small sync messages travel between you.

**Status:** early. Rooms work peer to peer: chat, a shared queue and synced playback, in
a full-screen terminal UI. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Install

Download from [Releases](https://github.com/esanchezverges/crabwave/releases). Optional:
check that a download really came from this repo's CI (needs the GitHub CLI):
`gh attestation verify <downloaded file> --repo esanchezverges/crabwave`.

### Windows Pro, Enterprise or Education: in Windows Sandbox

1. Download `crabwave-…-x86_64-pc-windows-msvc.zip` and unpack it. It includes mpv and yt-dlp.
2. Turn on Windows Sandbox once: Start → "Turn Windows features on or off" → tick
   **Windows Sandbox** → restart.
3. Double-click `crabwave-sandbox.cmd`. A throwaway Windows opens with crabwave ready:
   `crabwave join <ticket>` or `crabwave host`. Right-click pastes a ticket.

**Isolated:** crabwave, mpv and yt-dlp run in the sandbox. They see the unpacked folder
read-only, and nothing else of your files. Closing the window wipes everything.
**Not isolated:** the network (crabwave needs it) and the clipboard (to paste tickets in and
copy yours out). **Trade-offs:** nothing persists, so as a host your ticket is new every
session, and songs are downloaded again each time.

### Windows Home (or no sandbox): portable

Same zip. Double-click `crabwave.cmd`: a console opens with crabwave and the bundled mpv
and yt-dlp ready to use (or run `crabwave.cmd join <ticket>` from a terminal).

**Not sandboxed:** crabwave runs as you, like any program. **Nothing is installed:** delete the
folder to remove it. crabwave keeps your room identity and its download cache in
`%LOCALAPPDATA%\crabwave`; delete that too to remove everything. Update the bundled yt-dlp
with `yt-dlp -U` in that console when downloads start failing.

### Linux: Flatpak

The simplest way: save [`packaging/flatpak/crabwave-update`](packaging/flatpak/crabwave-update)
as `~/.local/bin/crabwave-update`, make it executable, and run it. It downloads the newest
release's Flatpak, checks its SHA-256, installs it for your user, and adds a `crabwave`
command. Run it again to update (`--stable` skips release candidates):

```sh
curl -fsSL -o ~/.local/bin/crabwave-update \
  https://raw.githubusercontent.com/esanchezverges/crabwave/main/packaging/flatpak/crabwave-update
chmod +x ~/.local/bin/crabwave-update
crabwave-update
crabwave join <ticket>
```

Or by hand: download `crabwave-…-x86_64.flatpak` (it includes mpv and yt-dlp), then

```sh
flatpak install --user crabwave-…-x86_64.flatpak   # pulls the Freedesktop runtime from Flathub
flatpak run io.github.esanchezverges.Crabwave join <ticket>
```

**Isolated:** crabwave sees none of your files, devices or desktop session; it only gets the
network and sound. Its room identity and cache live in
`~/.var/app/io.github.esanchezverges.Crabwave/`, so your ticket stays the same.
**Updates:** yt-dlp can't update itself inside the Flatpak; run `crabwave-update` (or install
the next release's bundle) when downloads start failing.

### Linux: plain binary

Download `crabwave-…-x86_64-unknown-linux-musl.tar.gz` (any distro), unpack it, put
`crabwave` on your `PATH`, and install mpv and yt-dlp (below). **Not sandboxed:** it runs
as you.

### Plain binary (Linux, or Windows with your own mpv and yt-dlp)

1. Put `crabwave` / `crabwave.exe` somewhere on your `PATH`.
2. Install the two tools crabwave drives:

   | System | Command |
   |---|---|
   | Arch | `sudo pacman -S mpv yt-dlp` |
   | Debian/Ubuntu | `sudo apt install mpv pipx && pipx install yt-dlp` (apt's yt-dlp is too old) |
   | Fedora | `sudo dnf install mpv yt-dlp` |
   | Windows | `winget install shinchiro.mpv` and `winget install yt-dlp.yt-dlp`, then open a new terminal |

3. Run `crabwave doctor`. It checks both tools and tells you what's missing.
   If a tool is installed but not on `PATH`, point to it with `CRABWAVE_MPV` / `CRABWAVE_YTDLP`.

Windows: SmartScreen may warn about the unsigned `.exe` or `.cmd` files (More info → Run
anyway). Outside the sandbox, Windows Terminal shows the UI best. Linux and Windows can be in
the same room.

Keep yt-dlp updated (`winget upgrade yt-dlp.yt-dlp`, your package manager, or `yt-dlp -U` for
the one in the Windows zip): sites change often and old versions stop working.

## Try it

```sh
cargo run -- play "https://www.youtube.com/watch?v=jNQXAC9IVRw"
cargo run -- play daft punk around the world      # search terms work too
```

Controls: `p` pause/resume, `s <seconds>` seek, enter shows the position, `q` quits.

Open a room and listen together (no server, no port forwarding):

```sh
cargo run -- host --name eric          # prints a cw2… ticket
cargo run -- join <ticket> --name ana  # on a friend's machine
```

**The ticket stays the same** every time you host, so friends can keep it. It holds your
room's address and a secret: anyone with it can join, so share it like a password.
- `crabwave host --new-secret` makes a new ticket for the same room: old tickets stop working
  (e.g. if the ticket leaked).
- `crabwave host --new-ticket` starts over with a completely new identity. Use this one to
  lock out someone hostile you kicked: with `--new-secret` they still know your room's
  address, and can tie up its connection slots.
- The identity lives in `~/.config/crabwave` (`%LOCALAPPDATA%\crabwave` on Windows), readable
  only by you. crabwave refuses to use the files if other users can read them, and tells
  you how to fix it. Only one `crabwave host` can run with it at a time; for a second room
  at the same time, use another config dir (`XDG_CONFIG_HOME=/tmp/room2 crabwave host`).
- crabwave 0.2 and 0.1 can't be in the same room: everyone needs the same version (you get
  a clear error, and 0.1 tickets are rejected).
- **Track length:** a room takes tracks of up to 3 hours. `crabwave host --max-length 90m`
  (1m to 12h, like `3h`, `90m` or `1h30m`) sets another limit, and `/maxlength <length>`
  changes it while the room runs; it shows in the Queue pane's title. Tracks already queued
  stay. Whatever the host sets, every member refuses tracks over 12 hours. Members on
  crabwave 0.2.0 or 0.2.1-rc2 still refuse anything over 30 min, so everyone should update.

The room opens a full-screen UI: now playing with a progress bar, the queue (with your
download state: `↓` downloading, `✓` ready, `↻` failed and retrying, `✗` failed), chat and
room events, and who's in the room: the host is marked `(host)`, and while a track is
current a `✓` shows who has downloaded it (`·` not yet; "2/3 ready" while waiting). Tracks
download one at a time, the next one while the
current one plays, so skipping is usually instant. A failed download is retried three times
(after 2, 5 and 15 s).
Each connection shows **Direct** (peer to peer) or **Relay** (through an iroh relay, when
the NATs don't allow a direct path) and its round-trip time; the host sees every peer,
a joiner its link to the host.

Type to chat, or:

| command | |
|---|---|
| `!add <url or search terms>` | queue a track (everyone downloads it, it starts when all are ready). Links: YouTube, SoundCloud or Bandcamp (`https`); anything else is a YouTube search. One track at a time: a video link from a playlist or radio plays just that video; playlist links are refused. Up to the room's limit (3 h unless the host changes it), no live streams |
| `!skip` | skip the current track |
| `!pause` / `!resume` | pause or resume for everyone |
| `!queue` | list the queue in the chat |
| `/ticket` | show the ticket again, alone on screen so it's easy to copy |
| `/offset [ms]` | play ahead to make up for slow audio output (see below); alone, shows it |
| `/volume [0-100]` | your own volume (nobody else's changes); alone, shows it. Below 100 % it shows in the header |
| `/maxlength [length]` | show the longest track the room takes; the host can set it (`3h`, `90m`, `1h30m`; 1m to 12h) |
| `/clear-cache` | delete your downloaded tracks, except the ones in the queue |
| `/kick <name>` | host only: remove someone (they can rejoin with the ticket; restart with `--new-ticket` to lock them out) |
| `!help` | list the commands |
| `/quit` or Ctrl-C | leave |

A room holds up to 64 people. Chat is limited to bursts of 5 messages, then about one per
second per person; the rest is dropped (you're told once).

Up/Down recall what you typed, PgUp/PgDn scroll the chat. The ticket is also printed before
the UI starts, so it's still in your terminal after you quit.

**Bluetooth headphones?** They play sound 100–300 ms late, so you'd hear everyone else's
music slightly ahead of yours. `--offset <ms>` (on `host` or `join`) or `/offset <ms>` in
the room makes your player run that much ahead: try `/offset 200` and adjust by ear, e.g.
next to a friend on speakers. 0–1000 ms; it only affects you and shows in the header.

`--plain` keeps the old line-based client (also used automatically when stdin or stdout is
not a terminal): handy for scripts and `tmux capture-pane`.

`--local` keeps everything on 127.0.0.1 for testing. `scripts/dev-room.sh [joiners] [--silent] [--plain] [--session NAME]`
opens a host and joiners in a new tmux session (named `crabwave-dev-<pid>` unless you pick
one; it prints the name), each with its own cache.

## Troubleshooting

- **Sound in only one ear, or too quiet:** your system mixer can remember a volume or
  balance per app. crabwave shows up there as *crabwave* (pavucontrol, KDE/GNOME sound
  settings, the Windows volume mixer). Reset its balance to the centre.
- **A track never starts:** run `crabwave doctor`, and update yt-dlp.
- **"only https links from YouTube … can be queued":** crabwave only plays links from
  YouTube, SoundCloud and Bandcamp, because every peer downloads what anyone queues. Type
  search terms instead to find it on YouTube.
- **Disk use:** downloads are cached (`~/.cache/crabwave`, `%LOCALAPPDATA%\crabwave` on
  Windows) and trimmed to 2 GiB, oldest first. Each launch starts with an empty cache (unless
  another crabwave is running, whose tracks it keeps), and `/clear-cache` deletes everything
  but the queue's tracks. Delete the folder any time.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

CI runs both on Linux and Windows for every PR. The Windows zip's bundled mpv and yt-dlp are
pinned in `packaging/windows/versions.txt` (how to bump them is explained there). To publish a release, first set the version in a PR:
`version` in `Cargo.toml` (`0.2.1-rc.3` for tag `v0.2.1-rc3`, so `crabwave -V` matches) and a
`<release>` at the top of `packaging/flatpak/io.github.esanchezverges.Crabwave.metainfo.xml`
(`0.2.1~rc3` with `type="development"` for an rc; the Flatpak's version comes from it). Once
merged, push the tag: `git tag v0.2.1-rc3 origin/main && git push origin v0.2.1-rc3`. GitHub Actions builds the Linux and Windows
binaries and attaches them to a new Release (tags with a dash, like `v0.2.0-rc1`, become
pre-releases).
