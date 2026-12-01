#!/usr/bin/env bash
# Builds the Windows bundle folder: crabwave.exe plus a pinned mpv and yt-dlp.
#
#   packaging/windows/bundle.sh <crabwave.exe> <output dir>
#
# Every download is checked against packaging/windows/versions.txt; any mismatch fails.
# Needs bash, curl, sha256sum and 7z (all on GitHub's Windows runners, in Git Bash).
set -euo pipefail

exe=$1
out=$2
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
dl=$(mktemp -d)
trap 'rm -rf "$dl"' EXIT

# fetch <name>: downloads the versions.txt entry to $dl/<name> and checks its SHA-256.
fetch() {
    local line version sha url
    line=$(grep -E "^$1 " "$here/versions.txt") || { echo "no '$1' in versions.txt" >&2; exit 1; }
    read -r _ version sha url <<<"$line"
    echo "fetching $1 $version"
    curl -fsSL --retry 3 --proto '=https' --proto-redir '=https' -o "$dl/$1" "$url"
    echo "$sha  $dl/$1" | sha256sum -c --quiet - || { echo "SHA-256 mismatch for $1 ($url)" >&2; exit 1; }
}

for name in mpv mpv-license-gpl mpv-license-lgpl mpv-copyright vulkan-runtime yt-dlp; do
    fetch "$name"
done

mkdir -p "$out/mpv/vulkan"
cp "$exe" "$out/crabwave.exe"
cp "$dl/yt-dlp" "$out/yt-dlp.exe"

# mpv: only the player. Its installer, updater, d3dcompiler_43.dll (video shaders only,
# loaded on demand) and docs aren't needed to play audio.
# Relative paths: 7z is a native Windows program and would not understand /tmp/... .
(cd "$dl" && 7z x -y -ompv-x mpv mpv.exe mpv.com >/dev/null)
cp "$dl/mpv-x/mpv.exe" "$dl/mpv-x/mpv.com" "$out/mpv/"
cp "$dl/mpv-license-gpl" "$out/mpv/LICENSE.GPL"
cp "$dl/mpv-license-lgpl" "$out/mpv/LICENSE.LGPL"
cp "$dl/mpv-copyright" "$out/mpv/Copyright"

(cd "$dl" && 7z x -y -ovk vulkan-runtime >/dev/null)
cp "$dl"/vk/*/x64/vulkan-1.dll "$out/mpv/vulkan/"
cp "$dl"/vk/*/VulkanRT-License.txt "$out/mpv/vulkan/LICENSE.txt"

cp "$here/crabwave.cmd" "$here/crabwave-sandbox.cmd" "$here/sandbox-start.cmd" "$out/"
cp "$here/THIRD-PARTY.md" "$repo/README.md" "$repo/LICENSE" "$out/"

# THIRD-PARTY.md must name the exact versions bundled.
while read -r name version _; do
    [[ -z $name || $name == \#* ]] && continue
    grep -qF -- "$version" "$here/THIRD-PARTY.md" ||
        { echo "THIRD-PARTY.md doesn't mention $name $version" >&2; exit 1; }
done <"$here/versions.txt"

echo "bundle ready in $out"
