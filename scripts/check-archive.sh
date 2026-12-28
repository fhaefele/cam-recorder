#!/bin/sh
# Installs an archive, updates to another one and back, and uninstalls it.
#
#   scripts/check-archive.sh OLD NEW
#
# For a computer or container without Rust, HDF5, the camera SDK or an earlier
# installation. Only needs the tools of busybox.
set -eu

old=$1 new=$2
home=$(printf %s "$HOME" | sed 's/[].[*^$\\]/\\&/g')
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export HOME="$work/home"
export XDG_DATA_HOME="$HOME/.local/share" XDG_CONFIG_HOME="$HOME/.config" ZDOTDIR="$HOME"
export XDG_CACHE_HOME="$HOME/.cache" XDG_STATE_HOME="$HOME/.local/state" XDG_RUNTIME_DIR="$HOME/run"
export XDG_DATA_DIRS="$HOME/data" XDG_CONFIG_DIRS="$HOME/etc"
mkdir "$HOME" "$work/old" "$work/new"

fail() {
    echo "error: $1" >&2
    exit 1
}

for archive in "$old" "$new"; do
    for name in $(tar -tzf "$archive" | sed 's,^[^/]*/,,'); do
        case $name in
        manifest.json | LICENSE | LICENSE-APACHE | LICENSE-MIT) ;;
        LICENSE-DEPENDENCIES | LICENSE-RUST-LIBRARY.html) ;;
        cam-recorder | cam-recorder-viewer | cam-recorder-install) ;;
        *) fail "$archive contains $name" ;;
        esac
    done
done
tar -xzf "$old" -C "$work/old"
tar -xzf "$new" -C "$work/new"
release=$(echo "$work"/old/*)
for directory in "$work"/old/* "$work"/new/*; do
    for name in LICENSE LICENSE-DEPENDENCIES LICENSE-RUST-LIBRARY.html; do
        [ -s "$directory/$name" ] || fail "an archive has no $name"
    done
done
# Names the files that match. Without -F, because that option of busybox ignores
# everything after a zero byte.
find_text() {
    grep -r -l "$@"
}
printf 'program\000 /home/somebody/\n' >"$work/sample"
find_text /home/ "$work/sample" >/dev/null || fail "grep cannot search programs here"
# The installer checks these paths on the target. Remove only that exact
# list before looking for separate imports, even on the same line.
sdk_files='include/basler_fg[.]h include/siso_genicam[.]h lib64/libfglib5[.]so lib64/libsiso_genicam[.]so bin/impl/gpioTool'
if find_text -i -e fglib5 -e siso_genicam "$work/old" "$work/new" >"$work/matches"; then
    while IFS= read -r program; do
        # BusyBox sed needs text without embedded zero bytes.
        tr '\000' '\n' <"$program" >"$work/strings"
        LC_ALL=C sed "s|$sdk_files||" "$work/strings" >"$work/checked"
        if grep -i -e fglib5 -e siso_genicam "$work/checked" >/dev/null; then
            fail "these files use the camera SDK"
        fi
    done <"$work/matches"
fi
if find_text Fg_Init "$work/old" "$work/new"; then
    fail "these files use the camera SDK"
fi
# The home directory of this computer, and those of the usual build computers. In
# a container the first one is not where the programs were built.
for path in "$home/" /home/ /Users/ "\\\\Users\\\\"; do
    if [ "$path" != // ] && find_text "$path" "$work/old" "$work/new"; then
        fail "these files contain the path $path of a build computer"
    fi
done
commit_of() {
    tar -xzOf "$1" "$(tar -tzf "$1" | head -n 1)" | sed -n 's/.*"commit": "\(.*\)".*/\1/p'
}

# The name of a command must lead to the version from this archive.
expect() {
    commit=$(commit_of "$1")
    [ -n "$commit" ] || fail "$1 does not name its commit"
    status=$("$installer" status) || fail "status finds a problem: $status"
    case $status in
    *"  commit $commit,"*) ;;
    *) fail "the active version is not that of $1" ;;
    esac
    for command in "$release"/cam-recorder*; do
        command=$(basename "$command")
        version=$("$HOME/.local/bin/$command" --version) || fail "$command fails"
        case $version in
        "$command "*) ;;
        *) fail "$command does not print its version" ;;
        esac
    done
}

export PATH="$HOME/.local/bin:$PATH"
installer="$HOME/.local/bin/cam-recorder-install"
"$release/cam-recorder-install" install --non-interactive "$release"
expect "$old"
"$installer" install --non-interactive "$new"
expect "$new"
"$installer" install --non-interactive "$old"
expect "$old"
"$installer" uninstall --yes
if [ -e "$HOME/.local/share/cam-recorder-install" ] || [ -n "$(ls "$HOME/.local/bin")" ]; then
    fail "something is left of the installation"
fi
echo "The archives work on this computer."
