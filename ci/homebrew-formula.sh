#!/usr/bin/env bash
# Writes the Homebrew formula for one nucleoctl release to stdout, from the release's SHA256SUMS.
#
#   ci/homebrew-formula.sh <tag> <stable|dev> <path to SHA256SUMS> <tap checkout>
#
# The stable channel is the formula nucleoctl, the dev channel nucleoctl-dev; the two conflict, so a machine
# follows one. Both live in the tap azuretek/homebrew-nucleo. The conflict is declared only once the other
# formula exists in the tap, because Homebrew refuses a conflict with a formula it cannot find.
set -euo pipefail

[ $# -eq 4 ] || { echo "usage: $0 <tag> <stable|dev> <SHA256SUMS> <tap checkout>" >&2; exit 2; }
tag=$1 channel=$2 sums=$3 tap=$4
case "$channel" in
  stable) class=Nucleoctl other=nucleoctl-dev ;;
  dev) class=NucleoctlDev other=nucleoctl ;;
  *) echo "channel must be stable or dev, not $channel" >&2; exit 2 ;;
esac
version=${tag#v}

sum() {
  local found
  found=$(awk -v n="$1" '{ f = $2; sub(/^\*/, "", f) } f == n { print tolower($1); exit }' "$sums")
  [[ "$found" =~ ^[0-9a-f]{64}$ ]] || { echo "$sums lists no checksum for $1" >&2; exit 1; }
  echo "$found"
}
mac_arm=$(sum nucleoctl-aarch64-apple-darwin)
mac_intel=$(sum nucleoctl-x86_64-apple-darwin)
linux_arm=$(sum nucleoctl-aarch64-unknown-linux-musl)
linux_intel=$(sum nucleoctl-x86_64-unknown-linux-musl)
base="https://github.com/azuretek/nucleoctl/releases/download/$tag"
conflict=
if [ -f "$tap/Formula/$other.rb" ]; then
  conflict=$(printf '\n  conflicts_with "%s", because: "both install nucleoctl"\n' "$other")
fi

cat <<EOF
# Written by azuretek/nucleoctl's ci/homebrew-formula.sh for $tag.
# A change made here is overwritten by the next release.
class $class < Formula
  desc "Install, update, back up and roll back a Núcleo gateway"
  homepage "https://nucleo.azuretek.com"
  version "$version"
  license "MIT"

  on_macos do
    on_arm do
      url "$base/nucleoctl-aarch64-apple-darwin"
      sha256 "$mac_arm"
    end
    on_intel do
      url "$base/nucleoctl-x86_64-apple-darwin"
      sha256 "$mac_intel"
    end
  end

  on_linux do
    on_arm do
      url "$base/nucleoctl-aarch64-unknown-linux-musl"
      sha256 "$linux_arm"
    end
    on_intel do
      url "$base/nucleoctl-x86_64-unknown-linux-musl"
      sha256 "$linux_intel"
    end
  end
$conflict
  def install
    bin.install Dir["nucleoctl-*"].first => "nucleoctl"
  end

  test do
    assert_equal "nucleoctl $version", shell_output("#{bin}/nucleoctl --version").strip
  end
end
EOF
