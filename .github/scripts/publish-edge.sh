#!/usr/bin/env bash
# Publishes the edge prerelease that `cargo xtask edge` built in
# target/edge (ADR 0009): moves the `edge` tag to the release commit and
# replaces the `edge` GitHub release with the new assets and notes.
# Called by .github/workflows/edge.yml; nothing here touches crates.io.
#
# Needs: GH_TOKEN (contents: write; actions: read), GITHUB_REPOSITORY,
# a full clone with tags checked out at the release commit.
# Optional: DIST (default target/edge), FORCE=1 to republish the commit
# the tag already points at, REQUIRED_WORKFLOWS (newline-separated names
# that must have succeeded on this commit; default "CI" and
# "Verify TTM invariants").
set -euo pipefail

dist="${DIST:-target/edge}"
tag="edge"
repo="$GITHUB_REPOSITORY"
sha="$(git rev-parse HEAD)"
version="$(cat "$dist/version.txt")"
required="${REQUIRED_WORKFLOWS:-CI
Verify TTM invariants}"

# Every required workflow must have passed on this commit's trunk push.
# The workflow runs once per required workflow, so the last one to finish
# is the run that publishes.
while IFS= read -r name; do
  [[ -z "$name" ]] && continue
  conclusion="$(gh api "repos/$repo/actions/runs?head_sha=$sha&event=push&per_page=100" \
    --jq "[.workflow_runs[] | select(.name == \"$name\")] | sort_by(.created_at) | last | .conclusion // \"missing\"")"
  if [[ "$conclusion" != "success" ]]; then
    echo "not publishing $sha: workflow \"$name\" is $conclusion"
    exit 0
  fi
done <<< "$required"

# Never move the tag backwards or republish the same commit, e.g. when an
# older trunk commit's checks finish after a newer one's.
if previous="$(git rev-parse -q --verify "refs/tags/$tag^{commit}")"; then
  if [[ "$previous" == "$sha" && "${FORCE:-0}" != "1" ]]; then
    echo "edge already points at $sha"
    exit 0
  fi
  if [[ "$previous" != "$sha" ]] && git merge-base --is-ancestor "$sha" "$previous"; then
    echo "edge is already at $previous, which is newer than $sha"
    exit 0
  fi
fi

(cd "$dist" && sha256sum -- *.crate *.tar.gz > SHA256SUMS)

# A release keeps its tag where it was created, so moving the channel means
# a new release: drop the old one and its tag, then create both at $sha.
gh release delete "$tag" --repo "$repo" --yes --cleanup-tag 2>/dev/null || true
gh api -X DELETE "repos/$repo/git/refs/tags/$tag" 2>/dev/null || true

gh release create "$tag" --repo "$repo" \
  --target "$sha" \
  --prerelease \
  --latest=false \
  --title "Edge $version" \
  --notes-file "$dist/notes.md" \
  "$dist"/*.crate "$dist"/*.tar.gz "$dist/SHA256SUMS"

echo "published edge $version at $sha"
