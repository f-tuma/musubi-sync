#!/usr/bin/env bash
# Builds LazyFS (docs/plan/phase3.md, chapter 9) from pinned sources.
#
#   scripts/powerloss/build-lazyfs.sh <work-dir>
#
# <work-dir> must be missing or empty. Every tarball is pinned to a commit and
# checked against its SHA-256 before it is unpacked; the CMake FetchContent
# downloads of libpcache (toml11, spdlog) are replaced by the same pinned
# tarballs, so the build fetches nothing unchecked. Needs curl, cmake, g++ and
# the fuse3 headers (Ubuntu: libfuse3-dev). Prints the path of the binary.
set -euo pipefail

work=${1:?usage: build-lazyfs.sh <work-dir>}
if [ -e "$work" ] && [ -n "$(ls -A "$work")" ]; then
  echo "build-lazyfs: $work is not empty" >&2
  exit 1
fi
mkdir -p "$work/dl" "$work/src"
work=$(cd "$work" && pwd)

# name commit sha256 of https://codeload.github.com/<repo>/tar.gz/<commit>
fetch() {
  local name=$1 repo=$2 commit=$3 sha=$4 dest=$5
  curl -sSLf --retry 3 -o "$work/dl/$name.tar.gz" "https://codeload.github.com/$repo/tar.gz/$commit"
  echo "$sha  $work/dl/$name.tar.gz" | sha256sum -c --quiet -
  mkdir -p "$dest"
  tar -xzf "$work/dl/$name.tar.gz" -C "$dest" --strip-components=1
}

# LazyFS main of 2026-11-12 ("Keep file sizes intact when listing a directory; implement statfs").
fetch lazyfs dsrhaslab/lazyfs 3edad01aa936b81fed9bd64e47e725fc5ef6c977 \
  9c5004c4f704f059120daa2934a38a45002bda67ebd9e2d16a066a3499f5959d "$work/src"
pcache=$work/src/libs/libpcache
# The versions libpcache's CMakeLists.txt asks for: toml11 v3.7.1, spdlog v1.10.0.
fetch toml11 ToruNiina/toml11 dcfe39a783a94e8d52c885e5883a6fbb21529019 \
  948b8bffc7cf3d10cbdcf718b2441943e599e61a92f1146a919de6a09cb912f9 "$work/deps/toml11"
# lazyfs/CMakeLists.txt includes spdlog from libpcache's build tree, so it goes there.
fetch spdlog gabime/spdlog 76fb40d95455f249bd70824ecfcae7a8f0930fa3 \
  4530d53b86d45228a5b8982a8f4fe7d95d3ba8e1944858d3f663732c7e949cb7 "$pcache/build/_deps/spdlog-src"

# toml11 v3.7.1 declares cmake_minimum_required < 3.5, which CMake 4 refuses.
cmake -S "$pcache" -B "$pcache/build" -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_POLICY_VERSION_MINIMUM=3.5 \
  -DFETCHCONTENT_FULLY_DISCONNECTED=ON \
  -DFETCHCONTENT_SOURCE_DIR_TOML="$work/deps/toml11" \
  -DFETCHCONTENT_SOURCE_DIR_SPDLOG="$pcache/build/_deps/spdlog-src" >&2
cmake --build "$pcache/build" -j "$(nproc)" >&2
cmake -S "$work/src/lazyfs" -B "$work/src/lazyfs/build" -DCMAKE_BUILD_TYPE=Release \
  -DLAZYFS_BUILD_TESTS=OFF -DCMAKE_POLICY_VERSION_MINIMUM=3.5 >&2
cmake --build "$work/src/lazyfs/build" -j "$(nproc)" >&2
echo "$work/src/lazyfs/build/lazyfs"
