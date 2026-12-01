# crabwave 🦀🌊

Listen to a shared music queue with friends, peer to peer, from your terminal.
Like a Discord music bot, but without Discord: every peer downloads and plays the
tracks locally, and only small sync messages travel between you.

**Status:** early. The sync core is done and tested in simulation; networking, mpv
and yt-dlp adapters are next. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Requirements (runtime, from milestone 1)

- [mpv](https://mpv.io) and [yt-dlp](https://github.com/yt-dlp/yt-dlp) on your `PATH`.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```
