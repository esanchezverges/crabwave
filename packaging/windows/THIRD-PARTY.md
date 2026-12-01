# Third-party software in this bundle

crabwave itself (`crabwave.exe`, the `.cmd` scripts) is MIT licensed: see `LICENSE`.
The bundle also ships these programs, unmodified, under their own licenses. crabwave runs
them as separate programs (mpv over its JSON IPC, yt-dlp as a subprocess); it doesn't link
to them.

## mpv: `mpv\mpv.exe`, `mpv\mpv.com`

- **Version:** the x86_64 Windows build `mpv-x86_64-20261108-git-55d3feb45c`, mpv at commit
  [`55d3feb45c`](https://github.com/mpv-player/mpv/commit/55d3feb45c3dda1afd02b3087d3463c57d6514f7).
- **License:** GPL-2.0-or-later. This build is made with GPL parts enabled; see
  `mpv\Copyright`, `mpv\LICENSE.GPL` and `mpv\LICENSE.LGPL` (taken from mpv's source at
  that commit).
- **Built by:** [shinchiro/mpv-winbuild-cmake](https://github.com/shinchiro/mpv-winbuild-cmake),
  release `20261108` (also mirrored on
  [SourceForge](https://sourceforge.net/projects/mpv-player-windows/files/64bit/), where this
  exact file was downloaded from). `mpv.exe` is statically linked with the libraries that
  build recipe lists (FFmpeg, libass, libplacebo, LuaJIT and others), each under its own
  license; their sources and versions are pinned in that repository's `packages/`.
- **Source:** mpv: <https://github.com/mpv-player/mpv/tree/55d3feb45c3dda1afd02b3087d3463c57d6514f7>.
  Build recipe and dependency sources: <https://github.com/shinchiro/mpv-winbuild-cmake>.
- Left out of the original archive: the installer and updater scripts, the manual,
  `d3dcompiler_43.dll` (only used for video shaders) and `fonts.conf` (subtitles).

## Vulkan loader: `mpv\vulkan\vulkan-1.dll`

- **Version:** Vulkan Runtime 1.3.296.0 from [LunarG](https://vulkan.lunarg.com/), the
  Khronos [Vulkan-Loader](https://github.com/KhronosGroup/Vulkan-Loader).
- **License:** Apache-2.0 (and MIT parts): see `mpv\vulkan\LICENSE.txt`.
- **Why:** `mpv.exe` can't start without a `vulkan-1.dll`, which normally comes with
  graphics drivers. Windows Sandbox and some PCs don't have one. The scripts add this folder
  at the end of `PATH`, so an installed one is always preferred. crabwave plays audio only,
  so Vulkan is never actually used.

## yt-dlp: `yt-dlp.exe`

- **Version:** 2026.11.23, the official standalone Windows build from
  <https://github.com/yt-dlp/yt-dlp/releases/tag/2026.11.23>.
- **License:** [The Unlicense](https://github.com/yt-dlp/yt-dlp/blob/master/LICENSE) (public
  domain). The standalone exe also contains Python and other libraries under their own
  licenses, listed in yt-dlp's
  [THIRD_PARTY_LICENSES.txt](https://github.com/yt-dlp/yt-dlp/blob/master/THIRD_PARTY_LICENSES.txt).
- `yt-dlp -U` updates it in place (the sandbox does this on every start).

All of these files are checked against SHA-256 sums pinned in crabwave's repository
(`packaging/windows/versions.txt`) when the release is built.
