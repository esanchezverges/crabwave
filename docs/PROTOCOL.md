# Protocol

Source of truth: `crates/crabwave-core/src/protocol.rs`. Update this file with it.

Messages are JSON objects tagged by `"type"` (snake_case). Times are integer
milliseconds: `HostMs` on the leader's clock, `LocalMs` on the sender's own clock.

## Peer → leader

| type | fields | effect |
|---|---|---|
| `chat` | `from`, `text` | Relayed to everyone. Leader **replaces `from`** with the real sender, sanitizes `text` (see Rules) and truncates it to 1000 chars. |
| `add` | `track: TrackRef` | Appended to `upcoming`. The *requesting peer* resolves the query (yt-dlp) first, so the leader does no I/O. Dropped if invalid (see Limits) or if `upcoming` already holds 32 tracks. |
| `skip` | | Advance to the next track (or stop if none). |
| `pause` | | Freeze the anchor at the current position. |
| `resume` | | Re-anchor at `now + 500 ms`. |
| `ready` | `track: TrackId` | This peer has the file. A track starts when all peers are ready, or after 15 s. Ignored unless the track is queued; the leader forgets it when the track leaves the queue, so peers send it again if that track is queued again. |
| `ping` | `sent_at: LocalMs` | Clock sync request. |
| `hello` | `name` | Handshake only: must be the first frame, and only then. |

## Leader → peer(s)

| type | fields | when |
|---|---|---|
| `chat` | `from`, `text` | Relay of a chat message. |
| `pong` | `sent_at`, `host_time` | Reply to `ping`, to the sender only. |
| `queue` | `QueueState` | On join (to the joiner) and after every change (to all). |
| `welcome` | `you: PeerId` | Handshake reply to `hello`, always the first frame from the host. |
| `roster` | `peers: [PeerId]` | Everyone in the room (sorted), on every join and leave. |

## Types

```text
TrackRef   { id: TrackId, url, title, duration_ms: Option<i64> }
QueueItem  { track: TrackRef, added_by: PeerId }
Anchor     { at: HostMs, position_ms, paused }
NowPlaying { item: QueueItem, anchor: Option<Anchor> }   // None = waiting for Ready
QueueState { version: u64, now_playing: Option<NowPlaying>, upcoming: [QueueItem] }
```

`version` increases on every change; peers ignore a `queue` older than the one they have.

## Rules

- The leader ignores every message from a peer that has not joined.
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

## Transport (`crates/crabwave-net`)

- **iroh 1.5** QUIC, ALPN `crabwave/0`. Internet mode uses n0's relays and address lookup
  (hole-punching, relay fallback); `--local` mode is 127.0.0.1 only.
- **Ticket:** `cw1` + base64url(JSON `EndpointAddr`). Internet tickets keep only the host id
  and relay URL (~180 chars); local tickets carry the direct address.
- **One bi-directional stream per joiner.** Frames are a `u32` big-endian length followed by a
  JSON `Message`. Bodies over **64 KiB** get the connection closed.
- **Handshake:** the joiner opens the stream and sends `hello { name }`. The host validates the
  name (trimmed, 1–32 chars, no control or invisible formatting characters), makes it unique (`ana`, `ana-2`, ...)
  and replies `welcome { you }`, followed by `queue` and `roster`. Anything else first, or
  no `hello` within 10 s, closes the connection.
- **Identity:** `PeerId` is the unique display name. The mapping from iroh endpoint id to
  `PeerId` lives in the network layer only.
- **Leaving:** closing the stream or connection leads to `peer_left` and a new `roster`. A
  peer whose 1024-message outgoing buffer is full is disconnected rather than waited for.
