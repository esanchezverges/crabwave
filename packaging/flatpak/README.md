# crabwave Flatpak

`io.github.esanchezverges.Crabwave.yml` builds crabwave with its own mpv (audio only) and
yt-dlp. The app gets the network and PulseAudio (PipeWire's pulse socket) and nothing else:
no home directory, no other files, no devices, no session bus. Its config (room identity)
and download cache live in `~/.var/app/io.github.esanchezverges.Crabwave/`.

## Install or update from a release

`crabwave-update` (in this folder) installs the newest release's bundle for your user,
after checking its SHA-256, and adds a `crabwave` command in `~/.local/bin`. Copy it to
`~/.local/bin` and run it again to update; `--stable` skips release candidates, `--force`
reinstalls. It remembers the installed tag in `~/.local/state/crabwave-update/`, since an
rc's Flatpak version is that of its final release.

## Build and install locally

No sudo needed; everything goes to your user installation.

```sh
flatpak install --user flathub org.flatpak.Builder
flatpak run org.flatpak.Builder --user --install-deps-from=flathub --install --force-clean \
    build-dir packaging/flatpak/io.github.esanchezverges.Crabwave.yml
flatpak run io.github.esanchezverges.Crabwave doctor
```

Remove it with `flatpak uninstall --user --delete-data io.github.esanchezverges.Crabwave`.

## What's inside

- **crabwave**, built offline from the crates pinned in `cargo-sources.json`.
- **mpv** with LuaJIT, plus minimal libass and libplacebo (mpv requires them). Video, GPU,
  disc and network-stream support is turned off. Lua stays because crabwave passes
  `--ytdl=no`, an option of mpv's built-in Lua ytdl hook: without Lua, mpv rejects it.
- **FFmpeg** comes from the Freedesktop runtime. AAC and the other patented codecs come
  from its `org.freedesktop.Platform.codecs-extra` extension, which Flatpak installs with it.
- **yt-dlp**: the official zipapp, run by the runtime's Python. It can't update itself
  inside the Flatpak; a new crabwave release brings a new one.

## Updating

- **Rust crates**, after `Cargo.lock` changes: regenerate the sources and commit them.
  ```sh
  flatpak run --command=flatpak-cargo-generator --filesystem="$PWD" org.flatpak.Builder \
      "$PWD/Cargo.lock" -o "$PWD/packaging/flatpak/cargo-sources.json"
  ```
- **yt-dlp**: its source has `x-checker-data`, so
  [flatpak-external-data-checker](https://github.com/flathub-infra/flatpak-external-data-checker)
  can bump the URL and SHA-256 to the latest release:
  ```sh
  flatpak install --user flathub org.flathub.flatpak-external-data-checker
  flatpak run --filesystem="$PWD" org.flathub.flatpak-external-data-checker --update \
      "$PWD/packaging/flatpak/io.github.esanchezverges.Crabwave.yml"
  ```
  Or by hand: set the new release's URL, and get its sum with `curl -fsSL <url> | sha256sum`.
  Bump it before each release: `crabwave doctor` warns when yt-dlp is over 60 days old.
- **mpv, libplacebo, libass, LuaJIT**: change `tag` and `commit` together. Get the commit
  with `git ls-remote <url> 'refs/tags/<tag>^{}'`.
- **Runtime**: bump `runtime-version` (Freedesktop releases one each August) and rebuild.

Pull requests that change `packaging/` run the release workflow without publishing anything.
It builds the bundle, installs it, runs `doctor`, and checks that the app can't see `$HOME`.
