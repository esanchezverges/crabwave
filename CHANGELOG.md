# Changelog

## Unreleased

### New
- **`/volume 70`** sets your own volume (0–100 %, only yours: nothing goes over the network),
  shown in the header; `/volume` alone shows it. Kept across tracks for the session.
- **Longer tracks, set per room:** rooms take tracks of up to **3 hours** (was 30 min).
  The host picks another limit with `crabwave host --max-length 90m` (1m to 12h) or
  `/maxlength 5h` while the room runs; everyone sees it in the Queue pane's title, and a
  track that's too long is refused with the limit. Members never download tracks over 12
  hours, whatever the host sets. Download size and time limits now grow with the track.
  Members on 0.2.0 or 0.2.1-rc2 still refuse tracks over 30 min: everyone should update.
- **Fresh cache each launch:** crabwave starts by deleting tracks from past sessions (not
  while another crabwave is running). **`/clear-cache`** deletes your downloaded tracks
  except the queued ones.
- **`crabwave-update`** (`packaging/flatpak/crabwave-update`): installs or updates the
  Flatpak from the newest release in one command, checking its SHA-256.

### Packaging
- **The Windows zip includes mpv and yt-dlp** (pinned versions, checked by SHA-256 when the
  release is built; licenses in `THIRD-PARTY.md`), plus a Vulkan loader mpv needs on PCs without one.
- **`crabwave-sandbox.cmd`** runs crabwave in Windows Sandbox (Pro/Enterprise/Education): the
  folder is mapped read-only, and closing the window wipes everything.
- **`crabwave.cmd`** runs it portably with the bundled tools (Windows Home), installing nothing.
- The release workflow also runs on pull requests that touch packaging: it builds and tests the
  bundles without publishing anything.
- **Flatpak for Linux** (`crabwave-…-x86_64.flatpak` on each release). It bundles mpv (audio
  only) and yt-dlp, and gets only the network and sound: no access to your files.
  Built offline from `packaging/flatpak`.

## 0.2.0

**Breaking:** the network protocol is now `crabwave/1`, and tickets start with `cw2`. 0.1.x and 0.2.x
can't share a room. Everyone needs 0.2.0, and hosts must share their new ticket.

### New
- **Audio offset** for Bluetooth headphones: `--offset <ms>` or `/offset <ms>` (0–1000 ms), shown in the UI.
- **Download retries** (after 2, 5 and 15 s). The next tracks download one at a time while the current one plays.
- **The host is marked** in People, and **who's ready** is shown while a track downloads ("2/3 ready").
- **Stable tickets:** the host's identity and the room secret are kept between sessions. `--new-secret`
  revokes old tickets; `--new-ticket` also replaces the host identity.
- **`/kick <name>`** for the host.
- **Rooms hold up to 64 people.**
- **Clear errors** for version mismatches, wrong or old tickets, and full or busy rooms.

### Security (from an external-style audit and a re-audit)
- **Only single tracks from https links** on YouTube, SoundCloud and Bandcamp, plus search terms.
  Every peer re-checks a link before downloading. yt-dlp may use only those sites' extractors.
- **Downloads are bounded:**
  - tracks up to 30 min, no live streams, `--max-filesize 50M`;
  - stall and total timeouts;
  - a 2 GiB cache with LRU eviction;
  - a download is cancelled when its track is skipped;
  - yt-dlp's whole process tree is killed on timeout.
- **Downloads are verified:** cache names are derived from the track id, and the id yt-dlp actually
  downloaded must match exactly, so a fake track can't be stored under another track's name.
- **yt-dlp ignores config files and can't run commands** (`--ignore-config --no-exec`).
- **mpv:**
  - its control channel no longer uses a predictable `/tmp` path (a socket pair on Unix, a random pipe name on Windows);
  - it no longer follows playlists or references inside files;
  - it shows up as "crabwave" in the system mixer.
- **Room tickets carry a 128-bit secret**, compared in constant time.
- **Limits against abuse:**
  - one connection per device;
  - a bounded number of pending handshakes and a short hello deadline;
  - rate limits on chat and on queue/playback requests;
  - the host's own view can't be overflowed.
- **Key and secret files** are created 0600 in a 0700 directory, and files others can read are refused.
  A lock stops two hosts from sharing one identity.
- **Untrusted text is cleaned** before display in every mode, including names, titles, errors and yt-dlp output.
- **Joiners validate what the host sends** (queues, clock replies), and timing math can't overflow.
- **Releases:**
  - GitHub Actions are pinned to commit SHAs, with least-privilege permissions;
  - builds come with signed provenance: `gh attestation verify <file> --repo esanchezverges/crabwave`.

### Known limits
- Redirects inside the allowed sites' own extractors remain a residual risk.
- `--max-filesize` is only enforced when the server sends a size. The duration limit and the timeouts are the real bounds.
- Someone with the ticket can still use up the join slots for a while. If an ex-member is hostile, use `--new-ticket`.

## 0.1.0

The first release: rooms over iroh (relay and hole-punching), a shared queue, synced playback with mpv,
yt-dlp downloads, a terminal UI, `crabwave doctor`, and Linux (static) and Windows builds.
