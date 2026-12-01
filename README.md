# crabwave 🦀🌊

Listen to a shared music queue with friends, peer to peer, from your terminal.
Like a Discord music bot, but without Discord: every peer downloads and plays the
tracks locally, and only small sync messages travel between you.

**Status:** early. The sync core is done and tested in simulation, and local playback
works, and rooms with chat work peer to peer. Shared queue is next. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Requirements (runtime, from milestone 1)

- [mpv](https://mpv.io) and [yt-dlp](https://github.com/yt-dlp/yt-dlp) on your `PATH`.

## Try it

```sh
cargo run -- play "https://www.youtube.com/watch?v=jNQXAC9IVRw"
cargo run -- play daft punk around the world      # search terms work too
```

Controls: `p` pause/resume, `s <seconds>` seek, enter shows the position, `q` quits.

Open a room and chat with friends (no server, no port forwarding):

```sh
cargo run -- host --name eric          # prints a cw1… ticket
cargo run -- join <ticket> --name ana  # on a friend's machine
```

`--local` keeps everything on 127.0.0.1 for testing.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```
