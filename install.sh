#!/bin/sh
# Installs nucleoctl on Linux or macOS: picks the binary for this platform from a release of
# azuretek/nucleoctl, checks it against the release's SHA256SUMS, and puts it in ~/.local/bin.
# It needs no root and changes nothing else.
#
#   curl -fsSL https://nucleo.azuretek.com/install.sh | sh -s -- --channel dev
#
# Options:
#   --channel stable|dev  stable (the default) takes full releases; dev takes the newest release of any kind
#   --version <tag>       installs that release exactly, for example v0.1.0-dev.51
#   --dir <path>          where to put nucleoctl (default: $NUCLEOCTL_INSTALL_DIR, or ~/.local/bin)
#
# The channel is saved where nucleoctl self-update reads it, so a later self-update follows the same one;
# --version alone pins a release and saves no channel.
# Set GITHUB_TOKEN to read the releases without GitHub's anonymous rate limit.

set -eu

REPO="azuretek/nucleoctl"
channel=stable
channel_named=
version=
dir="${NUCLEOCTL_INSTALL_DIR:-${HOME:-}/.local/bin}"

say() { printf '%s\n' "$*"; }
fail() { printf 'nucleoctl install: %s\n' "$*" >&2; exit 1; }
usage() {
  say "Usage: install.sh [--channel stable|dev] [--version <tag>] [--dir <path>]"
  say "Installs nucleoctl from a release of $REPO, checked against its SHA256SUMS."
}

while [ $# -gt 0 ]; do
  case "$1" in
    --channel) [ $# -ge 2 ] || fail "--channel needs stable or dev"; channel="$2"; channel_named=1; shift 2 ;;
    --channel=*) channel="${1#*=}"; channel_named=1; shift ;;
    --version) [ $# -ge 2 ] || fail "--version needs a release tag"; version="$2"; shift 2 ;;
    --version=*) version="${1#*=}"; shift ;;
    --dir) [ $# -ge 2 ] || fail "--dir needs a path"; dir="$2"; shift 2 ;;
    --dir=*) dir="${1#*=}"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) fail "unknown option $1" ;;
  esac
done
case "$channel" in stable|dev) ;; *) fail "--channel must be stable or dev, not $channel" ;; esac
[ -n "$dir" ] || fail "cannot tell where to install; pass --dir"

if command -v curl >/dev/null 2>&1; then
  if [ -n "${GITHUB_TOKEN:-}" ]; then
    fetch() { curl -fsSL --retry 3 -H "Authorization: Bearer $GITHUB_TOKEN" -o "$2" "$1"; }
  else
    fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }
  fi
elif command -v wget >/dev/null 2>&1; then
  if [ -n "${GITHUB_TOKEN:-}" ]; then
    fetch() { wget -q --header="Authorization: Bearer $GITHUB_TOKEN" -O "$2" "$1"; }
  else
    fetch() { wget -q -O "$2" "$1"; }
  fi
else
  fail "needs curl or wget"
fi
if command -v sha256sum >/dev/null 2>&1; then
  sha256() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
  sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
  fail "needs sha256sum or shasum to check the download"
fi

# The asset CI publishes for this platform, the same names nucleoctl self-update uses.
os=$(uname -s)
arch=$(uname -m)
case "$arch" in
  x86_64|amd64) arch=x86_64 ;;
  aarch64|arm64) arch=aarch64 ;;
  *) fail "nucleoctl publishes no build for $arch" ;;
esac
case "$os" in
  Linux) target="$arch-unknown-linux-musl" ;;
  Darwin)
    # A shell under Rosetta reports x86_64 on Apple silicon; take the native build there.
    if [ "$arch" = x86_64 ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ]; then arch=aarch64; fi
    target="$arch-apple-darwin" ;;
  *) fail "this script is for Linux and macOS; on Windows use install.ps1" ;;
esac
asset="nucleoctl-$target"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

version_pinned=$version
if [ -z "$version" ]; then
  fetch "https://api.github.com/repos/$REPO/releases?per_page=100" "$tmp/releases.json" ||
    fail "could not read the releases of $REPO"
  # The newest published release the channel takes. The API lists newest first and drafts are not public.
  version=$(awk -v channel="$channel" '
    /^    "tag_name":/ { tag = $2; gsub(/[",]/, "", tag) }
    /^    "prerelease":/ { if (tag != "" && (channel == "dev" || $2 ~ /^false/)) { print tag; exit } tag = "" }
  ' "$tmp/releases.json")
  if [ -z "$version" ]; then
    [ "$channel" = stable ] && fail "no stable release of $REPO yet; pass --channel dev for the newest dev build"
    fail "$REPO has no published release"
  fi
fi

base="https://github.com/$REPO/releases/download/$version"
say "Downloading $asset from release $version"
fetch "$base/$asset" "$tmp/$asset" || fail "release $version has no $asset"
fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || fail "release $version has no SHA256SUMS"
expected=$(awk -v name="$asset" '{ f = $2; sub(/^\*/, "", f) } f == name { print tolower($1); exit }' "$tmp/SHA256SUMS")
[ -n "$expected" ] || fail "SHA256SUMS in $version does not list $asset"
actual=$(sha256 "$tmp/$asset")
[ "$actual" = "$expected" ] || fail "$asset does not match SHA256SUMS ($actual, expected $expected); nothing was installed"

chmod +x "$tmp/$asset"
"$tmp/$asset" --version >/dev/null 2>&1 || fail "the downloaded nucleoctl does not run on this machine; nothing was installed"
mkdir -p "$dir"
# Moved in from the same folder, so a running nucleoctl is never half-written.
cp "$tmp/$asset" "$dir/.nucleoctl.new"
mv -f "$dir/.nucleoctl.new" "$dir/nucleoctl"

# Where nucleoctl keeps its state, the same rule it uses itself, so self-update follows this channel.
if [ -n "${NUCLEOCTL_STATE_DIR:-}" ]; then state="$NUCLEOCTL_STATE_DIR"
elif [ "$os" = Darwin ]; then state="$HOME/Library/Application Support/nucleoctl"
else state="${XDG_STATE_HOME:-$HOME/.local/state}/nucleoctl"
fi
if { [ -z "$version_pinned" ] || [ -n "$channel_named" ]; } && mkdir -p "$state" 2>/dev/null; then printf '%s\n' "$channel" > "$state/self-update-channel" || true; fi

say "Installed $("$dir/nucleoctl" --version) at $dir/nucleoctl"
case ":${PATH:-}:" in
  *":$dir:"*) ;;
  *) say "$dir is not on your PATH; add it, for example: export PATH=\"$dir:\$PATH\"" ;;
esac
if [ "$channel" = dev ]; then say "Next: nucleoctl install --channel dev"; else say "Next: nucleoctl install"; fi
