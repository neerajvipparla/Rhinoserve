#!/bin/sh
# Installs Rhino Serve on this server, or updates the program if it is already there:
#
#   curl -fsSL https://github.com/neerajvipparla/rhinoserve/releases/latest/download/install.sh | sudo sh
#
# Options of `rhinoserve install` go after `sh -s --`, for example:
#
#   curl -fsSL https://.../install.sh | sudo sh -s -- --swap 2G
#
# To install a certain version instead of the newest, name it after sudo, which would drop a variable
# set before it:
#
#   curl -fsSL https://.../install.sh | sudo RHINOSERVE_VERSION=0.1.0 sh
#
# Everything is in a function that the last line calls, so a download that was cut off does nothing.

RELEASES=https://github.com/neerajvipparla/rhinoserve/releases

fail() {
  echo "Rhino Serve was not installed: $1" >&2
  exit 1
}

# -q: ignore ~/.curlrc, which could turn certificate checks off.
fetch() {
  curl -q --fail --silent --show-error --location --proto '=https' --tlsv1.2 --max-time 600 --output "$2" "$1" ||
    fail "could not download $1"
}

main() {
  set -eu
  [ "$(uname -s)" = Linux ] || fail "it runs on Linux servers, and this is $(uname -s)"
  [ "$(id -u)" = 0 ] || fail "this needs root. Put sudo in front of sh: curl ... | sudo sh"
  case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) fail "there is no version for this processor ($(uname -m)), only for x86-64 and ARM64" ;;
  esac
  for tool in curl tar sha256sum mktemp awk; do
    command -v "$tool" >/dev/null 2>&1 || fail "$tool is missing. Install it first"
  done

  version=${RHINOSERVE_VERSION:-}
  case "$version" in
    '') from=$RELEASES/latest/download ;;
    *[!0-9A-Za-z.-]*) fail "RHINOSERVE_VERSION is not a version number such as 0.1.0" ;;
    *) from=$RELEASES/download/v${version#v} ;;
  esac
  file=rhinoserve-$arch-unknown-linux-musl.tar.gz

  # Not in /tmp: some servers do not allow programs to run from there.
  work=$(mktemp -d "${TMPDIR:-/var/lib}/rhinoserve-install.XXXXXX")
  trap 'rm -rf "$work"' EXIT
  trap 'exit 1' HUP INT TERM

  echo "Downloading Rhino Serve for $arch"
  fetch "$from/SHA256SUMS" "$work/SHA256SUMS"
  fetch "$from/$file" "$work/$file"
  expected=$(awk -v file="$file" '$2 == file { print $1; exit }' "$work/SHA256SUMS")
  [ "${#expected}" = 64 ] || fail "$file is not in the release's list of checksums"
  actual=$(sha256sum "$work/$file")
  [ "${actual%% *}" = "$expected" ] || fail "the download does not match its published checksum. Try again; if it keeps happening, please report it"
  tar -xzf "$work/$file" -C "$work" rhinoserve

  # Standard input is this script, so questions have to be asked on the terminal itself.
  if (exec </dev/tty) 2>/dev/null; then
    "$work/rhinoserve" install "$@" </dev/tty
  else
    "$work/rhinoserve" install "$@" </dev/null
  fi
}

{ main "$@"; }
