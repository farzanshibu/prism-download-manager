#!/usr/bin/env bash
# Brings the newest Prism release into this fork: merge, test on every system, tag. The tag
# starts release.yml, which builds and publishes it. Run by .github/workflows/follow.yml.
#
# Needs git with push access (a deploy key: GitHub's own token may not push changed workflows),
# and GH_TOKEN with "actions: write". Safe to run again at any point.
set -euo pipefail

UPSTREAM=FortoGraphy/prism-download-manager
FORK=${GITHUB_REPOSITORY:?}

say() { echo "$*"; echo "$*" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"; }
fail() { echo "::error::$*"; echo "$*" >> "${GITHUB_STEP_SUMMARY:-/dev/null}"; exit 1; }

# The newest run of a workflow for a branch or tag: "<id> <status> <conclusion> <attempt>".
run_of() {
  gh run list -R "$FORK" --workflow "$1" --branch "$2" --limit 1 \
    --json databaseId,status,conclusion,attempt \
    --jq '.[] | "\(.databaseId) \(.status) \(.conclusion) \(.attempt)"'
}

wait_for_run() { # workflow, branch or tag, id of an older run
  local run
  for _ in {1..24}; do
    run=$(run_of "$1" "$2")
    if [ -n "$run" ] && [ "${run%% *}" != "${3:-}" ]; then echo "${run%% *}"; return; fi
    sleep 5
  done
  return 1
}

passed() { # run id; waits for the end
  local state
  while :; do
    # An unreachable API isn't a failed run.
    state=$(gh api "repos/$FORK/actions/runs/$1" --jq '"\(.status) \(.conclusion)"' || echo unknown)
    case $state in
      "completed success") return 0 ;;
      completed*) return 1 ;;
    esac
    sleep 60
  done
}

# GitHub switches schedules off after 60 days without a commit; this starts the count anew.
gh workflow enable follow.yml -R "$FORK" || echo "::warning::The schedule could not be renewed."

tag=$(gh api "repos/$UPSTREAM/releases/latest" --jq .tag_name)
[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "Unexpected release name: $tag"

if gh release view "$tag" -R "$FORK" --json tagName > /dev/null 2>&1; then
  say "Prism $tag is the newest release, and it is published here."
  exit 0
fi

git fetch --quiet --no-tags "https://github.com/$UPSTREAM" "+refs/tags/$tag:refs/upstream/$tag"
release=$(git rev-parse "refs/upstream/$tag^{commit}")

# A tag of that name here is either a copy of Prism's (from when the fork was made) or this
# fork's own: then the release was started already.
own=$(git ls-remote origin "refs/tags/$tag" "refs/tags/$tag^{}" | tail -1 | cut -f1)
if [ -n "$own" ] && [ "$own" != "$release" ]; then
  read -r id status conclusion attempt <<< "$(run_of release.yml "$tag")" || true
  if [ -z "${id:-}" ]; then
    gh workflow run release.yml -R "$FORK" --ref "$tag"
    say "Prism $tag was tagged but not built: started the build."
  elif [ "$status" != completed ]; then
    say "Prism $tag is being built."
  elif [ "$conclusion" != success ] && [ "$attempt" -lt 3 ]; then
    gh run rerun "$id" -R "$FORK" --failed
    say "The build of Prism $tag failed: trying again."
  else
    fail "The build of Prism $tag doesn't get through: https://github.com/$FORK/actions/runs/$id"
  fi
  exit 0
fi

branch="follow/$tag"
# Tested before, with the same two versions? Then only a person asking for it tests again.
tried=$(git ls-remote origin "refs/heads/$branch" | cut -f1)
if [ -n "$tried" ] && [ "${GITHUB_EVENT_NAME:-}" = schedule ]; then
  git fetch --quiet --no-tags origin "$tried"
  if [ "$(git log -1 --format=%P "$tried")" = "$(git rev-parse HEAD) $release" ]; then
    read -r id status conclusion _ <<< "$(run_of ci.yml "$branch")" || true
    if [ "${status:-}" = completed ] && [ "$conclusion" != success ]; then
      fail "The tests of Prism $tag still fail: https://github.com/$FORK/actions/runs/$id"
    fi
  fi
fi

python3 scripts/fork/merge-release.py "$release" "$tag" || fail "Prism $tag can't be merged by itself."
version=$(python3 -c 'import json; print(json.load(open("app/src-tauri/tauri.conf.json"))["version"])')
[ "v$version" = "$tag" ] || fail "The merged version is $version, not $tag."

older=$(run_of ci.yml "$branch" | cut -d' ' -f1)
git push --quiet --force origin "HEAD:refs/heads/$branch"
gh workflow run ci.yml -R "$FORK" --ref "$branch"
id=$(wait_for_run ci.yml "$branch" "$older") || fail "The tests of Prism $tag didn't start."
say "Tests of Prism $tag: https://github.com/$FORK/actions/runs/$id"
# Twice more: some tests depend on how busy the runner is.
for again in 1 2 no; do
  if passed "$id"; then break; fi
  [ "$again" != no ] || fail "The tests of Prism $tag fail: https://github.com/$FORK/actions/runs/$id"
  gh run rerun "$id" -R "$FORK" --failed
  sleep 60
done

git tag --force "$tag" > /dev/null
git push --quiet --atomic origin HEAD:refs/heads/main "+refs/tags/$tag:refs/tags/$tag"
git push --quiet origin --delete "$branch"
wait_for_run release.yml "$tag" > /dev/null || gh workflow run release.yml -R "$FORK" --ref "$tag"
say "Prism $tag is merged and tested; release.yml builds it."
