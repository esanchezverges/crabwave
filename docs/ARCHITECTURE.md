# Architecture

## Idea

No audio travels between peers. Every client downloads each track itself (yt-dlp) and
plays it locally (mpv). The network only carries small messages: chat, the queue, and
"track X is at position P at host time T". Playback is synced by syncing *clocks*.

## Host-authoritative over P2P

The room creator runs the **leader**: the single owner of queue order and timing. Peers
send requests (`Add`, `Skip`, `Pause`, ...); the leader applies them in arrival order and
broadcasts the full `QueueState`. This avoids conflict resolution between peers while
keeping direct peer connections and no server. Host migration is a later milestone.

```
 ┌──────────── host ─────────────────┐         ┌──────────── friend ───────────┐
 │ Leader (queue, timing)            │◄───────►│                               │
 │ Peer   (clock, downloads, player) │  P2P    │ Peer (clock, downloads, player)│
 │ adapters: net · mpv · yt-dlp · TUI│         │ adapters: net · mpv · yt-dlp · TUI│
 └───────────────────────────────────┘         └───────────────────────────────┘
```

The host is also a normal `Peer`, talking to its own `Leader` over a loopback.

## Layers

| Crate | Role | I/O? |
|---|---|---|
| `crabwave-core` | `Leader`, `Peer`, protocol, clock sync. Pure state machines: inputs → effects. | No |
| `crabwave-cli` | Binary: wires core to adapters, runs the tick loop, TUI (see below). | Yes |
| `crabwave-net` | iroh transport: tickets, handshake, framing; runs the host's `Leader` task. `Link::connections()` reports each connection as direct/relayed with its RTT. Host identity files (`load_host_keys`). | Yes |
| `crabwave-mpv` | Executes `PlayerCmd` over mpv JSON IPC, reports `time-pos`. | Yes |
| `crabwave-fetch` | yt-dlp: resolve a query to a `TrackRef`, download to `~/.cache/crabwave`. | Yes |

## Room client (`crabwave-cli`)

- `room`: the session loop. Feeds `Peer` (messages, ticks with mpv's position, finished
  downloads), carries out its effects, and reports everything to an `App`.
- `app`: `App`, the screen's state as plain data: queue, roster, connection snapshots
  (`Link::connections()`, polled every tick), the track's position in the room
  (`Peer::room_position`, from the anchor and the synced clock, not mpv's report), per-track download state, a
  bounded log (chat + room events), and the input line. Updated by methods per event,
  including `on_key`, which edits the input and returns `Submit(line)` / `Quit`. No I/O, so
  its transitions are unit-tested.
- `ui`: `render(&App, &mut Frame)` with ratatui: layout and styling only. Tested against
  ratatui's `TestBackend`.
- `input`: parses a submitted line into a command or chat.

Two screens show the same `App`: the TUI (crossterm, alternate screen; a thread forwards
key events; the terminal is restored on drop and by ratatui's panic hook) or `--plain`,
which prints each new log line once. Ctrl-C and `/quit` leave through the same path:
`Link::leave` / host shutdown, mpv quit.

## Sync model

- **Clock:** peers `Ping` the leader; offset = `host_time − (sent_at + rtt/2)`, taking the
  lowest-RTT sample of the last 8 (`sync::ClockSync`).
- **Anchor:** the leader describes playback as `Anchor { at, position_ms, paused }`:
  at host time `at` the track is at `position_ms`. Before `at`, or while paused, peers
  hold at `position_ms`; after, position = `position_ms + (now − at)`.
- **Start:** a new track has no anchor until every peer sent `Ready` (downloaded), or
  `READY_TIMEOUT_MS` passes. Then `at = now + START_LEAD_MS`, so the message reaches
  everyone before it is due. Peers preload the track paused at 0 meanwhile.
- **Late join:** the joiner downloads, then loads straight at the expected position.
- **Drift:** each tick, peers compare the player's reported position with the expected one.
  While playing, "off" is the highest of the last 20 reports (`DRIFT_WINDOW`, 1 s), not one
  report: on a real output mpv's `time-pos` only moves when it writes audio, so it stands
  still and then jumps (a sawtooth up to ~350 ms deep on PulseAudio with a large buffer),
  and the highest report is the one right after a write. Every seek flushes the audio
  output, a gap or skip you hear, so playing drift is corrected by **speed nudges**: past
  80 ms off (`SPEED_START_MS`) the player runs 0.5 % faster or slower (`SetSpeed`, mpv
  with `--audio-pitch-correction=no`, so it resamples: ~9 cents, inaudible) until within
  20 ms (`SPEED_STOP_MS`) or past zero. That catches up 5 ms per second, far more than
  sound cards drift. It also absorbs an output that keeps reporting behind after a seek
  (its buffer and device latency): the player ends up ahead by that much, so what it
  reports, what is heard, is on time. Seeks while playing are left for big jumps: more
  than 1 s off (`DRIFT_THRESHOLD_MS`), or more than 250 ms (`SETTLE_THRESHOLD_MS`) on the
  first check after a load or start, once (e.g. an audio device that took a second to
  wake up), with a 1 s cooldown after each. Before speed nudges, seeks at 250 ms were heard
  as regular stutter. While held, the tolerance is 20 ms; a position the player was already
  told to hold at isn't checked again: real outputs (PulseAudio at least) report a paused
  position ~100 ms below it, and re-seeking every second wouldn't change that.
- **Display:** the time shown is the room's (`Peer::room_position`), not mpv's `time-pos`.
  Right after a seek mpv reports the target, then drops back by its output buffer
  (~0.5 s with PulseAudio) before climbing again, so its report goes back and forth around
  every correction.
- **Output latency (`--offset` / `/offset`):** sync aligns what mpv *decodes*, but a slow
  output (Bluetooth: 100–300 ms) plays it later. A peer with output latency `L` computes its
  expected position at `host_now + L`, so it starts `L` early and stays `L` ahead while
  playing; held positions (paused, waiting to start) are not shifted. Changing `L` mid-track
  re-seeks right away (the jump would otherwise only be nudged away, slowly). Range
  0–1000 ms (`MAX_OUTPUT_LATENCY_MS`, below `START_LEAD_MS` so a start still arrives in
  time). Negative values are refused: playing *behind* only helps someone else's slow output,
  and they should set their own offset. A resume is scheduled only 500 ms ahead, so a large
  `L` can make a peer start late; when a held player starts more than `LATE_START_MS`
  (100 ms) off, it seeks first, while still paused. It's a local setting: nothing goes over the
  network.
- **End of track:** the leader advances when position ≥ `duration_ms`.

## Downloads

`Peer` decides what to download, one track at a time, in queue order: the current track
first, then the next ones. So while a track plays, the next one is being prefetched, and a
skip starts it after `START_LEAD_MS` instead of waiting for downloads (unless the queue
outruns the downloads). The client runs each `PeerEffect::Download` as its own task and
reports back with `download_finished` / `download_failed`.

`crabwave-fetch` kills yt-dlp and reports a failure when a download stalls (no new bytes in
the cache for 60 s, counting from the start) or runs past 15 minutes plus a quarter of the
track's length (`fetch::Limits::total_for`: 60 min for a 3 h mix), so a hung yt-dlp can't
hold the download slot forever. A kill takes yt-dlp's whole process tree
(ffmpeg too): a process group on Unix, a Job Object on Windows. Each attempt writes into its
own `.dl-*` directory in the cache and the finished file is renamed into place, so partial
files (`.part`, `.part-FragN`) are never taken for a track; `Cache::find` also accepts only
`<stem>.<ext>`. When a track leaves the queue mid-download, `Peer` emits `CancelDownload`
and the client aborts the task, which kills yt-dlp's tree, so a skip frees the slot at once.

### What a hostile room member can and can't do

Every peer downloads and plays what any member queues, so downloads are locked down:

- **Links:** only `https` links to YouTube, SoundCloud and Bandcamp (`link::ALLOWED_HOSTS`,
  one list to extend), checked by the leader and again by each peer, including in the
  queues it receives. A strict parser refuses anything ambiguous (userinfo, ports, IP
  literals, punycode, backslashes) rather than guessing like a URL library might. Search
  terms are passed as `ytsearch1:<terms>`, so text that looks like a URL is never fetched.
  YouTube links are rebuilt as `https://www.youtube.com/watch?v=<id>` before resolving
  (`link::single_track`), so a video shared from a playlist or radio (`&list=…`) resolves
  without loading YouTube's playlist extractor; links without a single video are refused,
  except YouTube playlists (below).
- **Playlists:** YouTube playlist links (`list=…`, `link::youtube_playlist`) are read with
  one `yt-dlp --flat-playlist --dump-single-json` run (`Cache::list_playlist`, at most
  500 entries), the only run that may load `youtube:tab` (`fetch::PLAYLIST_EXTRACTORS`).
  Each entry becomes an ordinary track: its link is rebuilt from the 11-character video
  id, and title and duration come from the listing; unavailable, live and too-long entries
  are skipped. Every peer's download still checks the id and the duration, so a listing
  can't claim more than a single `add` could. Mixes and radios (`RD…`, generated and
  nearly endless) and personal lists (`LL`, `LM`, `WL`) are refused. A link to a video
  *in* a playlist queues that video and offers the tracks after it (`!yes` / `!no`). The
  tracks reach the leader as ordinary `add`s, paced by `Peer::add_many` (below).
- **yt-dlp:** `--ignore-config --no-exec`, run inside the cache dir (a `yt-dlp.conf` in the
  working directory could otherwise `--exec` anything). Only the extractors of those sites
  run (`--use-extractors youtube,youtube:search,soundcloud,bandcamp`, `fetch::EXTRACTORS`):
  never the generic one, which would fetch whatever page a link or redirect leads to.
  Residual risk: inside an allowed extractor, yt-dlp still follows the site's own
  redirects and fetches the media URLs the site hands it (e.g. its CDNs), so a peer's IP
  is visible to those sites, as with any visit.
- **Size:** the real bounds are the duration and the download timeouts. Tracks need a
  duration, at most the room's limit (3 h by default, set by the host: `max_track_ms`) and
  never over 12 h (`MAX_TRACK_MS`), which every peer enforces whatever the host says. The
  download must match the duration the track claims (`--match-filter "!is_live & duration
  <= <claimed + 10%, at least + 60 s>"`), so a track can't claim 3 min and download for
  hours. Timeouts: no progress for 60 s, 15 min plus a quarter of the length in total.
  `--max-filesize` (2 MB per minute, at least 50 MB) helps but isn't a hard cap: yt-dlp only
  enforces it when the server sends a size (not for HLS or chunked downloads).
- **One entry, the right one:** `--no-playlist --playlist-items 1`, and yt-dlp must print
  exactly one `extractor:id`, equal to the requested id, or the file is deleted. Track ids
  must name an allowed extractor (`youtube:`, `soundcloud:`, `bandcamp:`;
  `link::ALLOWED_ID_PREFIXES`). So nobody can store other audio under a real track's id,
  not even through a playlist whose second entry is the real video.
- **Cache:** files are named by the hex of the track id (one name per id, case-safe on
  Windows). The cache is trimmed to 2 GiB after each download, least recently used first,
  never touching queued tracks or running downloads; attempt directories untouched for four
  hours (left by a crash; the longest download stops after 3 h 15 min) are deleted.
  Every running crabwave holds a shared lock on `.session.lock` in the cache
  (`Cache::start_session`); a launch that gets it exclusively (no other crabwave runs)
  deletes every track first, so sessions start empty. With another one running it deletes
  nothing: that one may be playing them. It's checked before mpv starts, since a child
  process between fork and exec briefly holds a copy of the lock. `/clear-cache` deletes
  everything but the queued tracks and running downloads (`Cache::clear`).
- **Floods:** chat and queue requests (`add`, `skip`, `pause`, `resume`) are rate-limited
  per peer by the leader, since every accepted request sends the whole queue to everyone.
  The host's own UI never falls behind for good either: it keeps only the latest queue,
  roster and readiness waiting.
- **mpv:** `--ytdl=no --access-references=no --load-unsafe-playlists=no`: a downloaded
  "audio" file that is really a playlist or EDL isn't followed. Its IPC channel has no
  address to find or squat: an inherited socket pair on Unix (`--input-ipc-client=fd://N`),
  a pipe with a random 128-bit name on Windows. IPC lines over 64 KiB are skipped.
- **Display:** every log line is sanitized as it is added, so `--plain` output (which
  prints raw text) can't carry terminal escapes from titles, chat or yt-dlp's errors.

**Queuing a playlist** (`Peer::add_many`): the leader takes about one request per second
(after a burst of 5), so `Peer` keeps a mirror of that budget and sends the pending tracks
as it refills, always leaving 2 requests (`RESERVED_REQUESTS`) for the user's own `skip`
or `pause`; every request goes through `Peer::request` to keep the mirror right. Once the
queue is full (`MAX_UPCOMING`), the rest is dropped and the user told how many
(`PeerEffect::QueueFull`). No protocol change: a 32-track playlist takes about half a
minute to arrive whole, and someone else's `add` meanwhile lands in between.

A failed download is retried after 2 s, 5 s and 15 s (`DOWNLOAD_RETRY_DELAYS_MS`), then given
up. While a track waits for a retry, later tracks keep downloading. A track that leaves the
queue and is queued again gets fresh attempts. `Peer::download_status` feeds the queue pane:
`·` queued, `↓` downloading, `✓` ready, `↻` retrying, `✗` failed.

## Rooms, tickets and trust (`crabwave-net`)

Details in `docs/PROTOCOL.md`; the shape of it:

- **Ticket = address + secret.** The host's endpoint id (public half of `host.key`) says
  where the room is; a 128-bit `room.secret` says who may enter. Both live in the config
  dir and persist, so the ticket survives restarts; they rotate separately
  (`--new-secret`, `--new-ticket`). Old internet tickets keep working after the host's relay
  changes, via n0's pkarr/DNS address lookup.
- **The host's network side is a `Room`:** the core `Leader` plus who is behind each
  *connection* (keyed by connection id, never by name). It admits joiners after the secret
  check, keeps one connection per device, and carries out the leader's effects. Unit-tested
  without a network.
- **Limits that keep one member from hurting the room:** 64 people (`MAX_PEERS`, so a full
  roster fits in a frame), 16 unfinished handshakes, a per-peer chat token bucket in the
  leader, and a 1024-message outbox per joiner (a joiner that falls that far behind is
  dropped; the host's own screen never is). The host can `kick`; the leader emits
  `Disconnect`, and the network flushes a notice before closing.
- **Readiness** (who has the current track) is computed by the leader and broadcast; peers
  only ever report their own `ready`.

## Known limits

- **Output latency is set by hand** (`--offset`). mpv's own `ao` latency estimate could
  fill it in automatically later; whether a value *sounds* right is up to the listener.
- **mpv `--ao=null` (tests only)** reports the position minus a fake ~180 ms buffer while
  paused after a seek. PulseAudio does the same (~110 ms measured), so a held position
  is not re-checked once the player has been told it (see Drift). Don't tune `HOLD_TOLERANCE_MS`
  against `--ao=null` numbers.
- **Direct vs relayed.** `Link::connections()` reads iroh's *selected* path live: a joiner
  sees its connection to the host, the host one entry per joined peer. Over the internet a
  connection usually starts as `Relay` and turns `Direct` once hole-punching succeeds (a few
  seconds); staying `Relay` means the NATs didn't let it through. The RTT is QUIC's smoothed
  estimate for that path. Only a test between real networks shows whether punching works.

## Testing

`crates/crabwave-core/tests/common` is a deterministic simulated room: per-peer clock
offset, latency, download time (and scripted failures), playback rate and audio output
latency, all in one simulated time. Scenarios in `tests/room_sync.rs` cover skewed clocks,
late join, drift, pause/resume, skip, track end, slow downloaders, output latency
compensation, download retries and prefetching, readiness and the host flag, chat floods,
queuing playlists under the request rate limit, kicks and the room's track length limit. They run in milliseconds.

Adapters have real-tool tests: `crabwave-mpv` drives a headless mpv against a generated
WAV (skipped if mpv is missing); `crabwave-fetch` has a network test behind `#[ignore]`
(`cargo test -- --ignored`). `crabwave-net/tests/room.rs` runs real rooms over localhost QUIC:
handshake, dedupe, spoofing, leaving, rogue connections, connection status (direct, with RTT),
version mismatches, wrong/rotated secrets, full rooms, the handshake cap, a device
reconnecting, and kicks. An ignored test checks address lookup over the real internet.

End to end by hand: `scripts/dev-room.sh 2 --silent` (add `--plain` for greppable output; it
prints the tmux session to attach to), `!add` a track in one pane, and read
each mpv's `time-pos` over the extra IPC socket `--silent` gives it (`<work dir>/mpv-<pid>.sock`;
crabwave's own channel has no path). Peers on one machine stay within a few ms of each
other; a late joiner within ~30 ms.

## Milestones

1. ✅ **Local playback:** `crabwave play <url>`: yt-dlp download to cache, mpv IPC adapter
   driving `PlayerCmd`, plus an integration test against headless mpv.
2. ✅ **Two peers, chat:** iroh room ticket, join, framed JSON messages, chat in a plain CLI.
3. ✅ **Shared queue:** `!add <query>` resolves via yt-dlp, leader orders, everyone prefetches.
4. ✅ **Synced playback:** `crabwave-cli`'s `room` module runs `Peer` against the link, mpv
   and a download queue; `!skip`, `!pause`, `!resume`. `scripts/dev-room.sh` spawns
   several local peers in tmux.
5. ✅ **TUI:** ratatui panes for now playing, queue (with download state), chat and room
   events, and people with Direct/Relay + RTT per connection. `--plain` keeps the line mode.
6. ✅ **Protocol 1 (0.2):** host marked in the roster, readiness broadcast, stable tickets
   with a room secret, `/kick`, room and handshake limits, chat rate limit.
7. **Later:** host migration, vote skip, P2P file fallback, GUI (Tauri).
