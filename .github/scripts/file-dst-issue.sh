#!/usr/bin/env bash
# Files the nightly DST failure as a GitHub issue, or comments on the open
# one so a failure that persists stays one issue. Called by
# .github/workflows/dst-nightly.yml when its run fails.
#
# Needs: GH_TOKEN (issues: write), GITHUB_REPOSITORY, RUN_URL, GITHUB_SHA.
# Reads: $REPORT (default dst-report.md), the failure report the DST
# harness writes; if it is missing, the run failed outside DST (a build
# error, say) and the issue says so.
set -euo pipefail

report="${REPORT:-dst-report.md}"
label="dst-nightly"
body="$(mktemp)"
today="$(date -u +%Y-%m-%d)"

{
  if [[ -s "$report" ]]; then
    cat "$report"
  else
    echo "The nightly deterministic simulation run failed before DST reported a seed (build or setup failure). See the run log."
  fi
  echo
  echo "Run: ${RUN_URL}"
  echo "Commit: ${GITHUB_SHA}"
  echo
  echo "Filed automatically by the Nightly DST workflow (ADR 0007)."
} > "$body"

gh label create "$label" --repo "$GITHUB_REPOSITORY" --color B60205 \
  --description "Nightly deterministic simulation failure" 2>/dev/null || true

existing="$(gh issue list --repo "$GITHUB_REPOSITORY" --label "$label" --state open \
  --json number --jq '.[0].number // empty')"

if [[ -n "$existing" ]]; then
  gh issue comment "$existing" --repo "$GITHUB_REPOSITORY" --body-file "$body"
  echo "commented on #$existing"
else
  gh issue create --repo "$GITHUB_REPOSITORY" --label "$label" \
    --title "Nightly DST failure ($today)" --body-file "$body"
fi
