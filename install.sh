#!/bin/sh
# Installs cam-recorder for this user on Linux, with one command:
#
#   curl -fsSL https://raw.githubusercontent.com/fhaefele/cam-recorder/main/install.sh | sh
#
# Without options, it follows the channel of the installed version, or stable. To
# choose something without being asked, add options at the end, for example
# `| sh -s -- --channel main`. All options of `cam-recorder-install install` work.
#
# This script only loads the archive and checks it. The installer inside decides
# everything else.
set -eu

fail() {
    echo "install.sh: error: $*. No program or command was changed" >&2
    exit 1
}

need() {
    command -v "$1" >/dev/null 2>&1 || fail "the program $1 is needed$2"
}

# Loads an address into a file. The rest is for curl. A line can be slow, but if
# almost nothing arrives for a minute, this gives up.
load() {
    address=$1
    target=$2
    shift 2
    case $address in
    https://*) set -- --proto '=https' --proto-redir '=https' "$@" ;;
    esac
    curl -fsSL --connect-timeout 10 --speed-limit 1000 --speed-time 60 "$@" -o "$target" "$address"
}

# Asks GitHub as the user that it knows.
ask() {
    timeout 60 gh api "$@"
}

# Loads a release, which anybody can do.
load_release() {
    if [ -n "$version" ]; then
        place=$github/$repository/releases/download/v${version#v}
    else
        place=$github/$repository/releases/latest/download
    fi
    load "$place/$file.sha256" "$work/checksum" ||
        fail "there is no such release, or it cannot be reached. --channel main installs the newest state of the main branch"
    load "$place/$file" "$work/$file" || fail "the release cannot be loaded"
    checksum=$(cut -c 1-64 "$work/checksum")
}

# Loads the newest build of the main branch that passed all checks. GitHub gives
# it only to users that it knows.
load_main() {
    [ -z "$version" ] || fail "a version names a release, so it cannot come from the channel main"
    need gh " for the channel main. Install it from https://cli.github.com"
    gh auth token --hostname github.com >/dev/null 2>&1 ||
        fail "the channel main is only for GitHub users. Log in with \`gh auth login\` and try again"
    actions=repos/$repository/actions
    run=$(ask "$actions/workflows/ci.yml/runs?branch=main&event=push&status=success&per_page=1" \
        --jq '.workflow_runs[0].id // empty') || fail "GitHub cannot be asked"
    [ -n "$run" ] || fail "no build of the main branch has passed all checks yet"
    found=$(ask "$actions/runs/$run/artifacts?per_page=100" --jq \
        "[.artifacts[] | select(.name == \"$file\" and (.expired | not))][0] // empty | \"\\(.id) \\(.digest)\"") ||
        fail "GitHub cannot be asked"
    [ -n "$found" ] || fail "GitHub stores no build of the newest commit that passed all checks, so the channel main has nothing to install at the moment"
    # gh itself would wait for ever if nothing arrives. The token is not an argument,
    # because other users can see those.
    gh auth token --hostname github.com | sed 's/^/Authorization: Bearer /' |
        load "https://api.github.com/$actions/artifacts/${found%% *}/zip" "$work/$file" -H @- ||
        fail "the build cannot be loaded"
    checksum=${found##*sha256:}
}

# Prints the channel that the installed version follows, if there is one.
saved_channel() {
    case ${XDG_DATA_HOME-} in
    /*) data=$XDG_DATA_HOME ;;
    *) data=${HOME-}/.local/share ;;
    esac
    sed -n 's/^ *"channel": "\([a-z]*\)",\{0,1\}$/\1/p' \
        "$data/cam-recorder-install/settings.json" 2>/dev/null || :
}

# In a function, so that nothing runs if only a part of this script arrives.
main() {
    repository=fhaefele/cam-recorder
    # Tests and mirrors have another address.
    github=${CAM_RECORDER_GITHUB:-https://github.com}
    channel=
    version=
    left=$#
    while [ "$left" -gt 0 ]; do
        option=$1
        shift
        left=$((left - 1))
        case $option in
        --channel | --version)
            [ "$left" -gt 0 ] && [ -n "$1" ] || fail "$option needs a value"
            case $option in
            --channel) channel=$1 ;;
            --version) version=$1 ;;
            esac
            shift
            left=$((left - 1))
            ;;
        --channel= | --version=) fail "${option%=} needs a value" ;;
        --channel=*) channel=${option#*=} ;;
        --version=*) version=${option#*=} ;;
        *) set -- "$@" "$option" ;;
        esac
    done

    [ "$(uname -s) $(uname -m)" = "Linux x86_64" ] ||
        fail "this script is for Linux on x86-64. For macOS and Windows, load cam-recorder-viewer from $github/$repository/releases"
    if [ -z "$channel" ]; then
        # A version names a release.
        [ -n "$version" ] || channel=$(saved_channel)
        channel=${channel:-stable}
    fi
    # The installer compares the version. Without one, it keeps an installed one that
    # is newer.
    if [ -n "$version" ]; then
        set -- --version "$version" "$@"
    else
        set -- --loaded "$@"
    fi
    file=cam-recorder-linux-x86_64.tar.gz
    need tar ""
    need sha256sum ""
    need curl ""
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    trap 'exit 1' HUP INT TERM

    case $channel in
    stable) load_release ;;
    main) load_main ;;
    *) fail "the channel $channel does not exist. There are stable and main" ;;
    esac
    [ "$(sha256sum <"$work/$file" | cut -c 1-64)" = "$checksum" ] ||
        fail "the archive does not have the right checksum. Try again"
    mkdir "$work/release"
    tar -xzf "$work/$file" -C "$work/release"
    release=$(echo "$work"/release/*)
    "$release/cam-recorder-install" install "$release" --channel "$channel" "$@" </dev/null
}

# The braces stop a script whose last characters are missing.
{ main "$@"; }
