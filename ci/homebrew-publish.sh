#!/usr/bin/env bash
# Publishes the Homebrew formula for one nucleoctl release to the tap azuretek/homebrew-nucleo: writes it from
# the release's SHA256SUMS, checks it with brew style and brew audit, installs it and runs its test in
# Homebrew's own container, and only then pushes it.
#
#   ci/homebrew-publish.sh <tag> <stable|dev>
#
# Needs GH_TOKEN to read the release and HOMEBREW_TAP_DEPLOY_KEY, a deploy key with write access to the tap.
# The commit is authored as the repository's owner, read from GitHub rather than written here.
set -euo pipefail

[ $# -eq 2 ] || { echo "usage: $0 <tag> <stable|dev>" >&2; exit 2; }
tag=$1 channel=$2
case "$channel" in
  stable) formula=nucleoctl ;;
  dev) formula=nucleoctl-dev ;;
  *) echo "channel must be stable or dev, not $channel" >&2; exit 2 ;;
esac
[ -n "${HOMEBREW_TAP_DEPLOY_KEY:-}" ] || { echo "HOMEBREW_TAP_DEPLOY_KEY is not set, so the tap cannot be updated" >&2; exit 1; }
here=$(cd "$(dirname "$0")" && pwd)

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
(umask 077 && printf '%s\n' "$HOMEBREW_TAP_DEPLOY_KEY" > "$work/key")
# GitHub's published SSH host key, so the push cannot be redirected.
echo 'github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl' > "$work/known_hosts"
export GIT_SSH_COMMAND="ssh -i $work/key -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile=$work/known_hosts"

gh release download "$tag" --repo azuretek/nucleoctl --pattern SHA256SUMS --dir "$work"
git clone --quiet --depth 1 git@github.com:azuretek/homebrew-nucleo.git "$work/tap"
mkdir -p "$work/tap/Formula"
"$here/homebrew-formula.sh" "$tag" "$channel" "$work/SHA256SUMS" "$work/tap" > "$work/tap/Formula/$formula.rb"

if git -C "$work/tap" ls-files --error-unmatch "Formula/$formula.rb" >/dev/null 2>&1 && git -C "$work/tap" diff --quiet -- "Formula/$formula.rb"; then
  echo "Formula/$formula.rb already describes $tag"
  exit 0
fi

docker run --rm -v "$work/tap/Formula:/formula:ro" -e FORMULA="$formula" homebrew/brew:latest bash -c '
  set -euo pipefail
  export HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_FROM_API=1 HOMEBREW_NO_ENV_HINTS=1
  brew tap-new --no-git local/check >/dev/null
  cp /formula/*.rb "$(brew --repository local/check)/Formula/"
  brew style "local/check/$FORMULA"
  brew audit --formula "local/check/$FORMULA"
  brew install "local/check/$FORMULA"
  brew test "local/check/$FORMULA"
'

owner=${GITHUB_REPOSITORY_OWNER:-azuretek}
read -r id name < <(gh api "users/$owner" --jq '"\(.id) \(.name // .login)"')
export GIT_AUTHOR_NAME="$name" GIT_COMMITTER_NAME="$name"
export GIT_AUTHOR_EMAIL="$id+$owner@users.noreply.github.com" GIT_COMMITTER_EMAIL="$id+$owner@users.noreply.github.com"
git -C "$work/tap" add "Formula/$formula.rb"
git -C "$work/tap" commit --quiet -m "feat($formula): $tag" -m "Written by azuretek/nucleoctl's ci/homebrew-formula.sh from the release's SHA256SUMS, and checked with brew style, brew audit, brew install and brew test before this push."
git -C "$work/tap" push --quiet origin HEAD:main
echo "Published Formula/$formula.rb for $tag"
