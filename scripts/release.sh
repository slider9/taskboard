#!/bin/bash
# Cut a release: set the version, commit, tag and push.
#
#   ./scripts/release.sh 1.1.0          a public release, from main
#   ./scripts/release.sh 1.2.0-beta.1   a beta, from main or a release/* branch
#   ./scripts/release.sh v1.2.0-beta.1  the same; one leading v is dropped
#
# After pushing the v1.1.0 tag this runs .github/workflows/release.yml by hand
# (gh workflow run; a tag push no longer starts it), which builds,
# signs and notarizes Taskboard.app and publishes the GitHub release with the
# DMG attached. The website's Download button reads that release.
#
# A beta is published as a prerelease, which the website still offers while
# it's the newest.
#
# plugin-version.sh sets the Claude Code plugin's version from a hash of its
# files, so it changes only in a release that changes the skill or /start
# (plugin/README.md, "The version").
#
# tb release cut runs this with TB_RELEASE set and records the release on the
# board when it succeeds, so run that instead. --force runs it without the
# board (when the board is down).
#
# A release whose workflow failed is marked failed on the board (tb release fail
# R<n>); cutting the same name again sets TB_RELEASE_REPLACE, and this script
# then moves the tag to HEAD and drops any GitHub release the failed run left,
# instead of refusing the existing tag.
set -euo pipefail

force=
args=()
for a in "$@"; do
  if [ "$a" = --force ]; then force=1; else args+=("$a"); fi
done
set -- ${args[@]+"${args[@]}"}
if [ -z "${TB_RELEASE:-}" ] && [ -z "$force" ]; then
  v="${1:-<version>}"
  echo "Run tb release cut v${v#v} instead; it runs this script and records the release. (--force to run it without the board.)" >&2
  exit 1
fi

cd "$(dirname "$0")/.."

# Take the tag name too, so a release name can be passed straight through.
version="${1:-}"
version="${version#v}"
if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-beta\.[0-9]+)?$ ]]; then
  echo "Usage: $0 <major.minor.patch[-beta.N]>" >&2
  exit 1
fi
tag="v$version"

branch=$(git rev-parse --abbrev-ref HEAD)
# The version commit lands on the branch it's cut from, so a feature branch (even one already merged)
# would leave main on the old version. tb release cut and the board's pending cut refuse it too.
if [[ "$version" != *-beta.* && "$branch" != main ]]; then
  echo "Release from main (on $branch). A beta can also go from a release/* branch." >&2
  exit 1
fi
if [[ "$branch" != main && "$branch" != release/* ]]; then
  echo "A beta goes from main or a release/* branch (on $branch). Switch to one and cut again." >&2
  exit 1
fi
if [ -n "$(git status --porcelain)" ]; then
  echo "Commit or stash your changes first." >&2
  exit 1
fi
# Cut from the latest: origin may have merged work since this checkout last fetched, and a version
# commit on a stale base can't be pushed. Fast-forward only; a branch with commits of its own stops here.
git fetch --tags origin
if [ "$branch" != HEAD ] && git rev-parse -q --verify "refs/remotes/origin/$branch" >/dev/null; then
  if ! git merge --ff-only -q "origin/$branch"; then
    echo "$branch has commits origin/$branch doesn't, so it can't fast-forward. Bring it in line with origin/$branch and cut again." >&2
    exit 1
  fi
fi
# main only takes PRs. The release commit is the one direct push, made with a deploy key
# the repo's main-branch ruleset lets past. Set it up: README.md, "Developing".
deploy_key=${TB_RELEASE_DEPLOY_KEY:-$HOME/.ssh/taskboard-release}
if [ ! -f "$deploy_key" ]; then
  echo "No release deploy key at $deploy_key (see README.md, \"Developing\")." >&2
  exit 1
fi
# --atomic: the branch and the tag go together or not at all, so a rejected branch never leaves a
# published tag (whose release workflow would ship without the branch's commit).
push() {
  GIT_SSH_COMMAND="ssh -i $deploy_key -o IdentitiesOnly=yes" git push --atomic git@github.com:mrgnhnt96/taskboard.git "$@"
  git fetch -q origin
}
replace=
if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
  if [ -z "${TB_RELEASE_REPLACE:-}" ]; then
    echo "$tag already exists. If its release failed, mark it failed (tb release fail R<n>) and cut it again." >&2
    exit 1
  fi
  # Out of the way locally, so the newer-than check below doesn't count it.
  replace=1
  git tag -d "$tag" >/dev/null
fi
# A public release only has to be newer than the last public one, so a
# hotfix can go out while a newer beta is out. A beta has to be newer than
# everything.
tags=$(git tag --list 'v[0-9]*' | sed 's/^v//' | grep -E '^[0-9]+\.[0-9]+\.[0-9]+(-beta\.[0-9]+)?$' || true)
[[ "$version" == *-beta.* ]] || tags=$(echo "$tags" | grep -v -- '-beta\.' || true)
latest=
[ -z "$tags" ] || latest="v$(./scripts/newest-version.py $tags)"
if [ -n "$latest" ] && [ "$(./scripts/newest-version.py "${latest#v}" "$version")" != "$version" ]; then
  echo "$tag isn't newer than $latest." >&2
  exit 1
fi

./scripts/set-version.sh "$version"
./scripts/plugin-version.sh
git add Cargo.toml Cargo.lock plugin/task-board/.claude-plugin/plugin.json
# A replaced release usually has its version commit already.
git diff --cached --quiet || TB_RELEASE_COMMIT=1 git commit -m "chore: release $tag"
git tag -a "$tag" -m "Taskboard $version"
if [ -n "$replace" ]; then
  # The failed run may have published before it failed; the new run creates the release again.
  if gh release view "$tag" >/dev/null 2>&1; then
    echo "Deleting the failed run's GitHub release $tag."
    gh release delete "$tag" --yes
  fi
  push "$branch" "+refs/tags/$tag:refs/tags/$tag"
else
  push "$branch" "$tag"
fi

# Workflows no longer start on a tag push, so start the release one by hand.
gh workflow run release.yml --repo mrgnhnt96/taskboard --ref main -f "tag=$tag"

echo
echo "Pushed $tag and started the release workflow, which builds the app and publishes the release."
