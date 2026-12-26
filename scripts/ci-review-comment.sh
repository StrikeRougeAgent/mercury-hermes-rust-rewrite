#!/usr/bin/env bash
# Keep one comment on a pull request that says where its CI stands: what failed and why, what is
# still running, and how much passed. Each failed job lists its Rust failures
# (scripts/ci-failures.sh), so a contributor sees the failed test, the compiler error or the missed
# mutant without opening the log.
#
# The comment is edited in place after a failure or cancellation. A
# pull request that passes without failures or cancellations gets no comment.
#
# Usage: scripts/ci-review-comment.sh <owner/repo> <head-sha> [pr-number]
# WORKFLOWS (newline-separated names) picks the workflows reported; DRY_RUN=1 prints the comment.
set -euo pipefail
repo=$1
sha=$2
pr=${3:-}
workflows=${WORKFLOWS:-$'Build\nStandards\nSecurity'}
marker='<!-- mercury-ci-review -->'
here=$(dirname "$0")

# A workflow event can suggest an upstream PR number for a fork run. Resolve
# repository-local associations before looking up a number or editing a comment.
candidates=$(TARGET_REPO=$repo HEAD_COMMIT=$sha gh api "repos/$repo/commits/$sha/pulls" --paginate \
  --jq '.[] | select(.state == "open" and .head.sha == env.HEAD_COMMIT and (.base.repo.full_name | ascii_downcase) == (env.TARGET_REPO | ascii_downcase)) | .number')
if [[ -z "$candidates" ]]; then
  candidates=$(HEAD_COMMIT=$sha gh pr list -R "$repo" --state open --search "$sha" --json number,headRefOid \
    --jq '.[] | select(.headRefOid == env.HEAD_COMMIT) | .number')
fi
# Preserve the supplied target if several local PRs share this commit.
pr=$(awk -v hint="$pr" 'NR == 1 { first = $1 } $1 == hint { first = $1; exit } END { print first }' <<<"$candidates")
[[ -n "$pr" ]] || { echo "No open pull request has $sha as its head."; exit 0; }
# Report only on the pull request's current head: an older push's results would mislead.
head=$(gh api "repos/$repo/pulls/$pr" --jq .head.sha)
[[ "$head" == "$sha" ]] || { echo "PR #$pr has moved on to $head; not reporting on $sha."; exit 0; }

# Ignore skipped label events before selecting the newest run of each workflow.
runs=$(gh api "repos/$repo/actions/runs?head_sha=$sha&per_page=100" --paginate \
  --jq '.workflow_runs[] | select(.event == "pull_request" and .conclusion != "skipped") | [.name, .id, .run_number, .run_attempt, .status, (.conclusion // "")] | @tsv' |
  sort -t$'\t' -k1,1 -k3,3nr -k4,4nr |
  WORKFLOWS="$workflows" awk -F'\t' '
    BEGIN { split(ENVIRON["WORKFLOWS"], names, "\n"); for (i in names) report[names[i]] = 1 }
    report[$1] && !seen[$1]++')
[[ -n "$runs" ]] || { echo "No CI workflows yet for $sha."; exit 0; }
jobs=$(while IFS=$'\t' read -r name id _; do
  WF=$name gh api "repos/$repo/actions/runs/$id/jobs?filter=latest&per_page=100" --paginate \
    --jq '.jobs[] | [env.WF, .name, .status, (.conclusion // ""), .html_url, .id,
      (.runner_id // "-"), (if .steps == null then "-" else (.steps | length) end),
      ([.steps[]? | select(.conclusion == "failure" or .conclusion == "timed_out") | .name][0] // "-")] | @tsv'
done <<<"$runs")

failed=$(awk -F'\t' '$3 == "completed" && ($4 == "failure" || $4 == "timed_out" || $4 == "startup_failure" || $4 == "action_required")' <<<"$jobs")
running=$(awk -F'\t' '$3 != "completed"' <<<"$jobs")
passed=$(awk -F'\t' '$4 == "success"' <<<"$jobs" | grep -c . || true)
skipped=$(awk -F'\t' '$4 == "skipped" || $4 == "neutral"' <<<"$jobs" | grep -c . || true)
cancelled=$(awk -F'\t' '$4 == "cancelled"' <<<"$jobs" | grep -c . || true)
n_failed=$(grep -c . <<<"$failed" || true)
n_running=$(grep -c . <<<"$running" || true)
failed_runs=$(awk -F'\t' '$6 ~ /^(failure|timed_out|startup_failure|action_required)$/ {print $1}' <<<"$runs")
cancelled_runs=$(awk -F'\t' '$6 == "cancelled" {print $1}' <<<"$runs")
pending_runs=$(awk -F'\t' 'NF && $5 != "completed" {print $1}' <<<"$runs")

existing=$(gh api "repos/$repo/issues/$pr/comments" --paginate \
  --jq ".[] | select(.user.type == \"Bot\" and (.body | contains(\"$marker\"))) | .id" | tail -1)
if (( n_failed == 0 && cancelled == 0 )) && [[ -z "$failed_runs" && -z "$cancelled_runs" && -z "$existing" ]]; then
  echo "Nothing has failed and there is no comment to update."; exit 0
fi

if (( n_failed > 0 || cancelled > 0 )); then
  build_dir=$(mktemp -d)
  trap 'rm -rf -- "$build_dir"' EXIT
  rustc --edition=2021 "$here/ci-review-jobs.rs" -o "$build_dir/ci-review-jobs"
fi

{
  echo "$marker"
  if (( n_failed > 0 )); then
    echo "### ❌ CI: $n_failed failing"
  elif [[ -n "$failed_runs" ]]; then
    echo "### ❌ CI: workflow failed"
  elif (( cancelled > 0 )) || [[ -n "$cancelled_runs" ]]; then
    echo "### ⚪ CI cancelled"
  elif (( n_running > 0 )) || [[ -n "$pending_runs" ]]; then
    echo "### ⏳ CI still running"
  else
    echo "### ✅ CI passed"
  fi
  echo
  echo "Commit \`${sha:0:7}\` · $passed passed · $n_failed failed · $n_running running · $skipped skipped$( ((cancelled)) && echo " · $cancelled cancelled")"
  if (( n_failed > 0 || cancelled > 0 )); then
    "$build_dir/ci-review-jobs" "$here/ci-failures.sh" "$repo" <<<"$jobs"
  fi
  if [[ -n "$failed_runs" ]]; then printf '\nFailed workflows: %s\n' "$(tr '\n' ' ' <<<"$failed_runs")"; fi
  if [[ -n "$cancelled_runs" ]]; then printf '\nCancelled workflows: %s\n' "$(tr '\n' ' ' <<<"$cancelled_runs")"; fi
  if (( n_running > 0 )); then
    echo
    echo "<details><summary>Still running ($n_running)</summary>"
    echo
    awk -F'\t' '{ printf "- %s / %s\n", $1, $2 }' <<<"$running"
    echo "</details>"
  fi
  echo
  echo "<sub>Updated $(date -u '+%Y-%m-%d %H:%M UTC') by the CI review workflow (scripts/ci-review-comment.sh).</sub>"
} > "${TMPDIR:-/tmp}/ci-review-$pr.md"

if [[ "${DRY_RUN:-}" == 1 ]]; then cat "${TMPDIR:-/tmp}/ci-review-$pr.md"; exit 0; fi
body=$(jq -Rs '{body: .}' < "${TMPDIR:-/tmp}/ci-review-$pr.md")
if [[ -n "$existing" ]]; then
  gh api -X PATCH "repos/$repo/issues/comments/$existing" --input - <<<"$body" >/dev/null
  echo "Updated comment $existing on PR #$pr."
else
  gh api -X POST "repos/$repo/issues/$pr/comments" --input - <<<"$body" >/dev/null
  echo "Posted a comment on PR #$pr."
fi
