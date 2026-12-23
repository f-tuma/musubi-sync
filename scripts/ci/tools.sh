#!/usr/bin/env bash
# Builds a pinned tool once in $CI_CACHE/tools and prints its path:
#   scripts/ci/tools.sh cargo-deny | cargo-afl | lazyfs | radicale
# Run in the checkout under test. The directory name holds every pin the tool depends on, so
# a changed pin builds a new one. `.complete` is written last: a directory without it is
# removed and built again.
set -euo pipefail

tool=${1:?usage: tools.sh <tool>}
tools=${CI_CACHE:?set by scripts/ci.sh}/tools
mkdir -p "$tools"

hash() { sha256sum | cut -c1-16; }

deny=0.20.2
deny_sha=9f12ed4c49936e09b48bf862b595cde2fe64fcbd9d74dfacac6131ca824c8d5f
afl=0.18.2
# AFL++ v5.03c. The copy inside cargo-afl 0.18.2 refuses LLVM 23 and newer.
aflpp=dbaf11913c1b2702dee5b4d3dcfffd52f1defe50
python=3.12

case $tool in
  cargo-deny) key=$deny ;;
  # AFL++ is built for the rustc and the LLVM it finds.
  cargo-afl) key=$afl-$({ echo $aflpp; rustc -vV; clang --version; } | hash) ;;
  lazyfs) key=$({ cat scripts/powerloss/build-lazyfs.sh; fusermount3 --version; } | hash) ;;
  radicale) key=$({ echo $python; cat crates/musubi-testkit/radicale/requirements.txt; } | hash) ;;
  *) echo "tools.sh: unknown tool $tool" >&2; exit 2 ;;
esac
dir=$tools/$tool-$key

build() {
  case $tool in
    cargo-deny)
      local name=cargo-deny-$deny-x86_64-unknown-linux-musl
      curl -sSLf --retry 3 -o "$dir/dl.tar.gz" \
        "https://github.com/EmbarkStudios/cargo-deny/releases/download/$deny/$name.tar.gz"
      echo "$deny_sha  $dir/dl.tar.gz" | sha256sum -c --quiet -
      mkdir "$dir/bin"
      tar -xzf "$dir/dl.tar.gz" -C "$dir/bin" --strip-components=1 "$name/cargo-deny"
      ;;
    cargo-afl)
      cargo install cargo-afl --locked --version $afl --root "$dir" --target-dir "$dir/target"
      XDG_DATA_HOME=$dir/data "$dir/bin/cargo-afl" afl config --update --force --tag $aflpp
      rm -rf "$dir/target"
      ;;
    lazyfs) scripts/powerloss/build-lazyfs.sh "$dir/build" ;;
    radicale)
      uv venv --python $python "$dir/venv"
      uv pip install --python "$dir/venv/bin/python" --require-hashes --only-binary :all: \
        -r crates/musubi-testkit/radicale/requirements.txt
      ;;
  esac
}

exec 9>"$dir.lock"
flock 9
if [ ! -e "$dir/.complete" ]; then
  rm -rf "$dir"
  mkdir "$dir"
  build >&2 9>&-
  touch "$dir/.complete"
fi
case $tool in
  cargo-deny) echo "$dir/bin/cargo-deny" ;;
  cargo-afl) echo "$dir" ;;
  lazyfs) echo "$dir/build/src/lazyfs/build/lazyfs" ;;
  radicale) echo "$dir/venv" ;;
esac
