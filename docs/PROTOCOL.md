# Protocol

Source of truth: `crates/crabwave-core/src/protocol.rs`. Update this file with it.

Messages are JSON objects tagged by `"type"` (snake_case). Times are integer
milliseconds: `HostMs` on the leader's clock, `LocalMs` on the sender's own clock.

## Peer → leader

| type | fields | effect |
|---|---|---|
| `chat` | `from`, `text` | Relayed to everyone. Leader **replaces `from`** with the real sender and truncates `text` to 1000 chars. |
| `add` | `track: TrackRef` | Appended to `upcoming`. The *requesting peer* resolves the query (yt-dlp) first, so the leader does no I/O. |
| `skip` | | Advance to the next track (or stop if none). |
| `pause` | | Freeze the anchor at the current position. |
| `resume` | | Re-anchor at `now + 500 ms`. |
| `ready` | `track: TrackId` | This peer has the file. A track starts when all peers are ready, or after 15 s. |
| `ping` | `sent_at: LocalMs` | Clock sync request. |

## Leader → peer(s)

| type | fields | when |
|---|---|---|
| `chat` | `from`, `text` | Relay of a chat message. |
| `pong` | `sent_at`, `host_time` | Reply to `ping`, to the sender only. |
| `queue` | `QueueState` | On join (to the joiner) and after every change (to all). |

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
- Transport (planned): one iroh QUIC connection per peer to the leader, length-prefixed
  JSON frames. Peer identity = iroh node id.
