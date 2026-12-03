# Protocol

Source of truth: `crates/crabwave-core/src/protocol.rs`. Update this file with it.

Messages are JSON objects tagged by `"type"` (snake_case). Times are integer
milliseconds: `HostMs` on the leader's clock, `LocalMs` on the sender's own clock.

**Version:** protocol 1 (ALPN `crabwave/1`), from crabwave 0.2. crabwave 0.1.x spoke
`crabwave/0` and **cannot join 0.2 rooms** (nor can 0.2 join 0.1 rooms): see Transport for
what each side sees.

## Peer → leader

| type | fields | effect |
|---|---|---|
| `chat` | `from`, `text` | Relayed to everyone. Leader **replaces `from`** with the real sender, sanitizes `text` (see Rules) and truncates it to 1000 chars. Rate-limited per peer (token bucket: bursts of 5, then 1 per second, `CHAT_BURST` / `CHAT_INTERVAL_MS`); excess is dropped and the sender gets one `notice` per flood. |
| `add` | `track: TrackRef` | Appended to `upcoming`. The *requesting peer* resolves the query (yt-dlp) first, so the leader does no I/O. Dropped if invalid (see Limits) or if `upcoming` already holds 32 tracks. Longer than the room's `max_track_ms`: dropped, and the sender gets a `notice` saying the limit. |
| | | `add`, `skip`, `pause` and `resume` are rate-limited per peer together (bursts of 5, then 1 per second, `REQUEST_BURST` / `REQUEST_INTERVAL_MS`): each one sends the whole queue to everyone. Excess is dropped and the sender gets one `notice` per flood. |
| `skip` | | Advance to the next track (or stop if none). |
| `pause` | | Freeze the anchor at the current position. |
| `resume` | | Re-anchor at `now + 500 ms`. |
| `ready` | `track: TrackId` | This peer has the file. A track starts when all peers are ready, or after 15 s. Ignored unless the track is queued; the leader forgets it when the track leaves the queue or the peer leaves the room, so peers send it again if that track is queued again (or after rejoining). |
| `ping` | `sent_at: LocalMs` | Clock sync request. |
| `max_length` | `ms` | **Host only** (ignored from anyone else, and outside 1 min–12 h): sets the room's track length limit, `QueueState.max_track_ms`, and broadcasts the queue. Tracks already queued stay. |
| `kick` | `peer: PeerId` | **Host only** (ignored from anyone else, and for the host itself): `peer` gets a `notice`, then its connection is closed and everyone gets a new `roster`. Kicked peers can rejoin with the ticket. To lock out a hostile ex-member, restart with `crabwave host --new-ticket` (a new secret *and* endpoint id): `--new-secret` keeps the endpoint id, so they could still occupy handshake slots. |
| `hello` | `name`, `secret` | Handshake only: must be the first frame, and only then. `secret` is the room secret from the ticket (32 lowercase hex chars). |

## Leader → peer(s)

| type | fields | when |
|---|---|---|
| `chat` | `from`, `text` | Relay of a chat message. |
| `pong` | `sent_at`, `host_time` | Reply to `ping`, to the sender only. |
| `notice` | `text` | To one peer only: something the room tells it (chat throttled, kicked, replaced by a newer connection). Display only, sanitized. |
| `queue` | `QueueState` | On join (to the joiner) and after every change (to all). |
| `welcome` | `you: PeerId` | Handshake reply to `hello`, always the first frame from the host. |
| `roster` | `peers: [PeerId]`, `host: PeerId` | Everyone in the room (sorted) and which of them hosts it, on every join and leave. |
| `readiness` | `track: Option<TrackId>`, `ready: [PeerId]` | Who has the current track (`now_playing`) downloaded, sorted; `track` is `null` when nothing is current. To the joiner on join (after `queue`), and to all whenever the current track or its ready set changes (`ready`, skip/advance, a ready peer leaving). Kept after the track starts, so late joiners show up as they finish. Built only from the leader's own state: peers can't send it. |

## Types

```text
TrackRef   { id: TrackId, url, title, duration_ms: Option<i64> }
QueueItem  { track: TrackRef, added_by: PeerId }
Anchor     { at: HostMs, position_ms, paused }
NowPlaying { item: QueueItem, anchor: Option<Anchor> }   // None = waiting for Ready
QueueState { version: u64, now_playing: Option<NowPlaying>, upcoming: [QueueItem],
             max_track_ms: i64 }
```

`max_track_ms` is the room's track length limit: 3 h unless the host sets another
(`max_length`), 1 min to 12 h. Added in 0.2.1 without a protocol bump: a queue without it
comes from an older host, which allowed 30 min (serde default), and older peers ignore the
field. Those still refuse queues with tracks over 30 min, so mixed rooms only work with
shorter tracks.

`version` increases on every change; peers ignore a `queue` older than the one they have.
`readiness` carries no version: it names its track, and clients show it only while that
track is `now_playing` (a `queue` moving on arrives before the matching `readiness`).

## Rules

- The leader ignores every message from a peer that has not joined, and every
  leader → peer message (`pong`, `queue`, `welcome`, `roster`, `readiness`, `notice`) from a
  peer.
- Peers never act on requests (`add`, `skip`, ...) from anyone; only the leader does.
- Chat text and track titles have control characters (terminal escape injection) and
  invisible formatting characters (bidi overrides, zero-width: text spoofing) stripped by the
  leader (`protocol::sanitize_display`). Clients sanitize again before printing, so they don't
  have to trust the host with their terminal.
- Peers don't trust the host with what they download either: a `queue` with a track that
  breaks the limits below (link, duration up to the 12 h ceiling, whatever the room's
  limit), a `max_track_ms` outside 1 min–12 h, more than 32 upcoming tracks or a negative
  position is ignored whole (the user sees one warning, at most once a minute), and each
  peer checks the link again before running yt-dlp.
  A `pong` counts only if it echoes the `sent_at` of a ping this peer sent.

## Limits

Chosen so that every message, including a full `queue`, fits in one 64 KiB frame
(`protocol::MAX_FRAME`; a test checks the worst case).

| what | limit |
|---|---|
| `upcoming` | 32 tracks (`MAX_UPCOMING`) |
| `TrackRef.id` | 1–64 bytes of printable ASCII, starting with `youtube:`, `soundcloud:` or `bandcamp:` (`link::ALLOWED_ID_PREFIXES`), otherwise the `add` is dropped |
| `TrackRef.url` | 1–512 bytes of printable ASCII, and an allowed link: `https://` on YouTube (`youtube.com`, `www.`/`m.`/`music.youtube.com`, `youtu.be`), SoundCloud (`soundcloud.com`, `www.`/`m.`) or Bandcamp (`bandcamp.com`, `<artist>.bandcamp.com`), with no userinfo, port, IP literal or punycode (`link::ALLOWED_HOSTS`). Otherwise the `add` is dropped |
| `TrackRef.duration_ms` | required, 1 ms to the room's `max_track_ms` (3 h by default), and never over 12 h (`MAX_TRACK_MS`, checked by every peer): no live streams. Otherwise the `add` is dropped |
| `TrackRef.title` | sanitized, truncated to 100 chars |
| chat `text` | sanitized, truncated to 1000 chars |
| name | 1–32 chars, no control or invisible characters |
| people in a room | 64, host included (`MAX_PEERS`): a full `roster` / `readiness` fits a frame; more joiners are turned away |

## Transport (`crates/crabwave-net`)

- **iroh 1.5** QUIC, ALPN `crabwave/1`. Internet mode uses n0's relays and address lookup
  (hole-punching, relay fallback); `--local` mode is 127.0.0.1 only.
- **Versions:** the host also accepts the old ALPNs (`OLD_ALPNS`: `crabwave/0`) only to close
  those connections with the reason `incompatible crabwave version: this room needs crabwave
  0.2 or newer, please upgrade`. A 0.1 joiner prints that reason in its error chain. A 0.2
  joiner reaching a host without `crabwave/1` gets TLS alert 120 (`no_application_protocol`)
  and says "the host runs an incompatible crabwave version". On the next bump, move
  `crabwave/1` into `OLD_ALPNS`.
- **Ticket:** `cw2` + base64url(JSON `{ "addr": EndpointAddr, "secret": "<32 hex>" }`).
  Internet tickets keep only the host id and relay URL (~250 chars); local tickets carry the
  direct address. 0.1 tickets (`cw1`, no secret) are refused with "this ticket is from
  crabwave 0.1; ask the host for a new one".
- **Room secret:** 128 random bits, in the ticket and in `hello`. The host compares it in
  constant time (`RoomSecret::ct_eq`) and closes a mismatch with `wrong or old ticket: ask
  the host for the current one`. The endpoint id says *where* the room is; the secret says
  who may enter, so the two rotate separately.
- **Stable tickets:** the host's identity lives in its config dir, `$XDG_CONFIG_HOME/crabwave`
  (else `~/.config/crabwave`; `%LOCALAPPDATA%\crabwave` on Windows, which is not copied to
  other PCs by roaming profiles):
  - `host.key`: the endpoint's secret key (32 raw bytes); the host id is its public half.
  - `room.secret`: the room secret (16 raw bytes).
  - `host.lock`: locked while a host runs. A second `crabwave host` with the same identity
    fails ("another crabwave host is already running…"): two endpoints with one id would
    fight over the relay and the address lookup record, and joiners would land on either.
    To host two rooms at once, give the second its own config dir (`XDG_CONFIG_HOME=…`).
  - Created on the first `crabwave host`: the dir 0700, the files 0600 on Unix, written via
    a temp file + rename. An existing file that other users can read or write (mode & 0o077)
    is **refused** with a `chmod 600 <path>` hint rather than fixed silently, so the user
    learns it was exposed (and can rotate). A damaged file is an error, never replaced
    silently.
  - `crabwave host --new-secret` replaces `room.secret` (old tickets stop working, the
    address stays); `--new-ticket` replaces both. Against a hostile ex-member, use
    `--new-ticket`: knowing the endpoint id is enough to hold handshake slots (each for
    the QUIC handshake plus 3 s), even without the secret.
  - The printed ticket is identical across sessions while the host's home relay (the
    lowest-latency n0 relay) stays the same. If it changes, the new ticket differs but
    **old tickets keep working**: with `presets::N0` the host publishes its current relay
    to n0's pkarr/DNS server (`PkarrPublisher::n0_dns`), and every `connect` with no
    selected path also starts an address lookup by endpoint id (`PkarrResolver` +
    `DnsAddressLookup`; iroh 1.5 `remote_state.rs`, `trigger_address_lookup`) alongside the
    ticket's relay hint, so the joiner finds the current relay. Checked by
    `old_internet_tickets_find_the_host_by_lookup` (`cargo test -- --ignored`): a ticket with
    the wrong relay, or with no relay at all, still joins. Lookup needs dns.iroh.link to be
    reachable from the joiner.
  - `--local` tickets also carry the port, which is random each run, so they change.
- **One bi-directional stream per joiner.** Frames are a `u32` big-endian length followed by a
  JSON `Message`. Bodies over **64 KiB** get the connection closed.
- **Handshake:** the joiner opens the stream and sends `hello { name, secret }`. The host
  checks the secret first, then validates the name (trimmed, 1–32 chars, no control or
  invisible formatting characters), makes it unique (`ana`, `ana-2`, ...) and replies
  `welcome { you }`, followed by `queue`, `readiness` and `roster`. Anything else first, or
  no `hello` within 3 s of the QUIC handshake (opening the stream included), closes the
  connection.
- **Handshake cap:** at most 16 connections may be between accept and `welcome` at once
  (`MAX_HANDSHAKES`); more are refused at the QUIC level and the joiner says `the host is
  busy, try again in a few seconds`. Each slot is held for at most the QUIC handshake (10 s)
  plus 3 s for `hello`.
- **One connection per device:** a new connection from an endpoint id that is already in the
  room replaces the old one (which gets a `notice` and is closed), so a reconnecting peer
  gets its name back and one device can't take more than one of the 64 seats.
- **Refusals:** the host closes a connection with a QUIC application close whose reason the
  joiner shows: the version message above, the wrong-secret message, `the room is full`, or
  `protocol error`.
- **Identity:** `PeerId` is the unique display name. The mapping from iroh endpoint id to
  `PeerId` lives in the network layer only. The host's room state is keyed by *connection*,
  not by name: a late "left" from an old connection never removes a newer peer that reused
  its name.
- **Leaving:** closing the stream or connection leads to `peer_left` and a new `roster`. A
  peer whose 1024-message outgoing buffer is full is disconnected rather than waited for
  (the host's own in-memory link never is: its outbox is unbounded and drained in order). A
  connection the host removes (kick, replaced, too slow) first delivers what was queued for
  it, e.g. the `notice`, for up to 2 s.
