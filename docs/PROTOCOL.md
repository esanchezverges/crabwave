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
| `chat` | `from`, `text` | Relayed to everyone. Leader **replaces `from`** with the real sender, sanitizes `text` (see Rules) and truncates it to 1000 chars. |
| `add` | `track: TrackRef` | Appended to `upcoming`. The *requesting peer* resolves the query (yt-dlp) first, so the leader does no I/O. Dropped if invalid (see Limits) or if `upcoming` already holds 32 tracks. |
| `skip` | | Advance to the next track (or stop if none). |
| `pause` | | Freeze the anchor at the current position. |
| `resume` | | Re-anchor at `now + 500 ms`. |
| `ready` | `track: TrackId` | This peer has the file. A track starts when all peers are ready, or after 15 s. Ignored unless the track is queued; the leader forgets it when the track leaves the queue or the peer leaves the room, so peers send it again if that track is queued again (or after rejoining). |
| `ping` | `sent_at: LocalMs` | Clock sync request. |
| `hello` | `name` | Handshake only: must be the first frame, and only then. |

## Leader → peer(s)

| type | fields | when |
|---|---|---|
| `chat` | `from`, `text` | Relay of a chat message. |
| `pong` | `sent_at`, `host_time` | Reply to `ping`, to the sender only. |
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
QueueState { version: u64, now_playing: Option<NowPlaying>, upcoming: [QueueItem] }
```

`version` increases on every change; peers ignore a `queue` older than the one they have.
`readiness` carries no version: it names its track, and clients show it only while that
track is `now_playing` (a `queue` moving on arrives before the matching `readiness`).

## Rules

- The leader ignores every message from a peer that has not joined, and every
  leader → peer message (`pong`, `queue`, `welcome`, `roster`, `readiness`) from a peer.
- Peers never act on requests (`add`, `skip`, ...) from anyone; only the leader does.
- Chat text and track titles have control characters (terminal escape injection) and
  invisible formatting characters (bidi overrides, zero-width: text spoofing) stripped by the
  leader (`protocol::sanitize_display`). Clients sanitize again before printing, so they don't
  have to trust the host with their terminal.

## Limits

Chosen so that every message, including a full `queue`, fits in one 64 KiB frame
(`protocol::MAX_FRAME`; a test checks the worst case).

| what | limit |
|---|---|
| `upcoming` | 32 tracks (`MAX_UPCOMING`) |
| `TrackRef.id` | 1–64 bytes of printable ASCII, otherwise the `add` is dropped |
| `TrackRef.url` | 1–512 bytes of printable ASCII, otherwise the `add` is dropped |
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
- **Ticket:** `cw1` + base64url(JSON `EndpointAddr`). Internet tickets keep only the host id
  and relay URL (~180 chars); local tickets carry the direct address.
- **Stable tickets:** the host id is the public half of the host's secret key, kept in
  `$XDG_CONFIG_HOME/crabwave/host.key` (else `~/.config/crabwave/host.key`;
  `%APPDATA%\crabwave\host.key` on Windows): 32 raw bytes, created on first `crabwave
  host`, owner-only (0600) on Unix. `crabwave host --new-ticket` replaces it, which makes old
  tickets stop working. A damaged file is an error, never silently replaced.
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
- **Handshake:** the joiner opens the stream and sends `hello { name }`. The host validates the
  name (trimmed, 1–32 chars, no control or invisible formatting characters), makes it unique (`ana`, `ana-2`, ...)
  and replies `welcome { you }`, followed by `queue`, `readiness` and `roster`. Anything else
  first, or no `hello` within 10 s, closes the connection.
- **Refusals:** the host closes a connection with a QUIC application close whose reason the
  joiner shows: the version message above, `the room is full`, or `protocol error`.
- **Identity:** `PeerId` is the unique display name. The mapping from iroh endpoint id to
  `PeerId` lives in the network layer only.
- **Leaving:** closing the stream or connection leads to `peer_left` and a new `roster`. A
  peer whose 1024-message outgoing buffer is full is disconnected rather than waited for.
