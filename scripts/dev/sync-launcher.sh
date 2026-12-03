#!/usr/bin/env bash
# Put ../launcher (the vesta-sandbox source beside this repo) at the commit pinned in
# launcher-revision, the same one CI checks out. Run from the server repo root.
#
# First time: either clone it,
#   git clone https://github.com/vesta-project/launcher ../launcher
# or, with a launcher checkout elsewhere, add a worktree:
#   git -C <launcher checkout> worktree add --detach "$(pwd)/../launcher" "$(cat launcher-revision)"
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
rev=$(tr -d '[:space:]' < "$root/launcher-revision")
launcher="$root/../launcher"

if ! git -C "$launcher" rev-parse --git-dir > /dev/null 2>&1; then
  echo "No launcher git checkout at $launcher. See the comment at the top of this script." >&2
  exit 1
fi
if [[ -n $(git -C "$launcher" status --porcelain) ]]; then
  echo "$launcher has uncommitted changes; leaving it as it is." >&2
  exit 1
fi
if ! git -C "$launcher" cat-file -e "$rev^{commit}" 2> /dev/null; then
  git -C "$launcher" fetch --quiet origin "$rev"
fi
git -C "$launcher" checkout --quiet --detach "$rev"
echo "launcher at $(git -C "$launcher" log -1 --format='%h %s')"
