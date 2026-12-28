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

# As the compiler sees the path of a directory.
path_of() {
    (cd "$1" && if [[ $target == *-windows-* ]]; then pwd -W | sed 's,/,\\,g'; else pwd; fi)
}

cargo_home=${CARGO_HOME:-$HOME/.cargo}
mkdir -p "$cargo_home" "${CARGO_TARGET_DIR:=target}"
export CARGO_TARGET_DIR
# Every program prints it, and the installer only accepts programs of one commit.
CAM_RECORDER_COMMIT=$(git rev-parse HEAD)
export CAM_RECORDER_COMMIT
private=("$HOME" "$cargo_home" . "$CARGO_TARGET_DIR")
# Programs contain the paths of their source, for messages about errors. Those of
# this computer would tell the name of its user, and make every archive different.
# The last one that fits counts.
flags=(
    "--remap-path-prefix=$(path_of "$(rustc --print sysroot)")=/rust"
    "--remap-path-prefix=$(path_of "$cargo_home")=/cargo"
    "--remap-path-prefix=$(path_of .)=/cam-recorder"
    "--remap-path-prefix=$(path_of "$CARGO_TARGET_DIR")=/target"
)
suffix=
if [[ $target == x86_64-unknown-linux-musl ]]; then
    # HDF5 also puts its source paths in error messages and debug information.
    flags=("--remap-path-prefix=$HOME=/build" "${flags[@]}")
    # cc splits CFLAGS and cmake-rs joins them again. Keep the maps separate
    # until both have finished preparing the compiler's arguments.
    cflags=("${flags[@]/--remap-path-prefix=/-ffile-prefix-map=}")
    CAM_RECORDER_PREFIX_MAPS=$(IFS=$'\x1f' && printf %s "${cflags[*]}")
    export CAM_RECORDER_PREFIX_MAPS
    export CAM_RECORDER_CC=${CC_x86_64_unknown_linux_musl:-musl-gcc}
    export CC_x86_64_unknown_linux_musl="$PWD/scripts/archive-cc.sh"
    export CMAKE_TOOLCHAIN_FILE_x86_64_unknown_linux_musl="$PWD/scripts/archive.cmake"
fi
if [[ $target == *-windows-* ]]; then
    suffix=.exe
    # Otherwise it needs the Visual C++ runtime, which not every computer has.
    flags+=(-C target-feature=+crt-static)
fi
if [[ $target == *-apple-* ]]; then
    # The linker writes the paths of all object files there, for a debugger that
    # would need these files.
    flags+=(-C strip=debuginfo)
fi
# Unlike RUSTFLAGS, this allows spaces in paths.
CARGO_ENCODED_RUSTFLAGS=$(IFS=$'\x1f' && printf %s "${flags[*]}")
export CARGO_ENCODED_RUSTFLAGS
release=$CARGO_TARGET_DIR/$target/release

packages=() files=() options=()
for program in "$@"; do
    packages+=(--package "$program")
    files+=("$release/$program$suffix")
done
cargo build --locked --release --target "$target" --bins \
    --package cam-recorder-install "${packages[@]}" >&2
for path in "${private[@]}"; do
    options+=(--private "$(path_of "$path")")
done
mkdir -p "$directory"
"$release/cam-recorder-package$suffix" \
    --commit "$CAM_RECORDER_COMMIT" --target "$target" --output "$directory" \
    "${options[@]}" "${files[@]}"
