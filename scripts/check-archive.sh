#!/bin/sh
# Installs an archive, updates to another one and back, and uninstalls it.
#
#   scripts/check-archive.sh OLD NEW
#
# For a computer or container without Rust, HDF5, the camera SDK or an earlier
# installation. Only needs the tools of busybox.
set -eu

old=$1 new=$2
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export HOME="$work/home"
unset XDG_DATA_HOME
mkdir "$HOME" "$work/old"

fail() {
    echo "error: $1" >&2
    exit 1
}

for archive in "$old" "$new"; do
    for name in $(tar -tzf "$archive" | sed 's,^[^/]*/,,'); do
        case $name in
        manifest.json | LICENSE | LICENSE-APACHE | LICENSE-MIT) ;;
        cam-recorder | cam-recorder-viewer | cam-recorder-install) ;;
        *) fail "$archive contains $name" ;;
        esac
    done
done
tar -xzf "$old" -C "$work/old"
release=$(echo "$work"/old/*)
if grep -r -l -e fglib5 -e siso_genicam -e Fg_Init "$release"; then
    fail "these files use the camera SDK"
fi
commit_of() {
    tar -xzOf "$1" "$(tar -tzf "$1" | head -n 1)" | sed -n 's/.*"commit": "\(.*\)".*/\1/p'
}

# The name of a command must lead to the version from this archive.
expect() {
    "$installer" status | grep -A 1 '^active:' | grep -q "$(commit_of "$1")" ||
        fail "the active version is not that of $1"
    for command in "$release"/cam-recorder*; do
        command=$(basename "$command")
        case $("$command" --version) in
        "$command "*) ;;
        *) fail "$command does not print its version" ;;
        esac
    done
}

export PATH="$HOME/.local/bin:$PATH"
installer=cam-recorder-install
"$release/$installer" install --non-interactive "$release"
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
