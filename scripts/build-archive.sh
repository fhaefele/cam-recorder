#!/usr/bin/env bash
# Builds programs for a Rust target and prints the path of their archive.
#
#   scripts/build-archive.sh TARGET DIRECTORY PROGRAM...
#
# Each PROGRAM is the name of a package with a program of the same name. The
# computer must be able to run programs for TARGET.
set -euo pipefail

target=$1 directory=$2
shift 2
cd "$(dirname "$0")/.."

if [[ -n $(git status --porcelain) ]]; then
    echo "The archive names a commit, but this checkout has other changes." >&2
    exit 1
fi

# Otherwise Windows needs the Visual C++ runtime, which not every computer has.
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C target-feature=+crt-static"
[[ $target == *-windows-* ]] && suffix=.exe || suffix=
release=${CARGO_TARGET_DIR:-target}/$target/release

packages=() files=()
for program in "$@"; do
    packages+=(--package "$program")
    files+=("$release/$program$suffix")
done
cargo build --locked --release --target "$target" --bins \
    --package cam-recorder-install "${packages[@]}" >&2
mkdir -p "$directory"
"$release/cam-recorder-package$suffix" \
    --commit "$(git rev-parse HEAD)" --output "$directory" "${files[@]}"
