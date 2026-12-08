#!/usr/bin/env bash
# Keep one comment on a pull request that says where its CI stands: what failed and why, what is
# still running, and how much passed. Each failed job lists its Rust failures
# (scripts/ci-failures.sh), so a contributor sees the failed test, the compiler error or the missed
# mutant without opening the log.
#
# The comment carries a marker and is edited in place. It is first posted when a job fails, so a
# pull request whose CI passes gets no comment; one posted earlier is updated to say it now passes.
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

if [[ -z "$pr" ]]; then
  # A pull request from a fork has no pull_requests in its workflow_run event: look it up.
  pr=$(gh api "repos/$repo/commits/$sha/pulls" --jq '[.[] | select(.state == "open")][0].number // empty' 2>/dev/null || true)
  [[ -n "$pr" ]] || pr=$(gh pr list -R "$repo" --state open --search "$sha" --json number --jq '.[0].number // empty')
fi
[[ -n "$pr" ]] || { echo "No open pull request has $sha as its head."; exit 0; }
# Report only on the pull request's current head: an older push's results would mislead.
head=$(gh api "repos/$repo/pulls/$pr" --jq .head.sha)
[[ "$head" == "$sha" ]] || { echo "PR #$pr has moved on to $head; not reporting on $sha."; exit 0; }

# The newest run of each reported workflow for this commit, then every job in it (latest attempt).
runs=$(gh api "repos/$repo/actions/runs?head_sha=$sha&per_page=100" --paginate \
  --jq '.workflow_runs[] | select(.event == "pull_request") | [.name, .id, .run_number, .run_attempt] | @tsv' |
  sort -t$'\t' -k1,1 -k3,3nr -k4,4nr | awk -F'\t' '!seen[$1]++')
jobs=$(while IFS=$'\t' read -r name id _ _; do
  [[ -n "$name" ]] && grep -qxF "$name" <<<"$workflows" || continue
  WF=$name gh api "repos/$repo/actions/runs/$id/jobs?filter=latest&per_page=100" --paginate \
    --jq '.jobs[] | [env.WF, .name, .status, (.conclusion // ""), .html_url, .id] | @tsv'
done <<<"$runs")
[[ -n "$jobs" ]] || { echo "No CI jobs yet for $sha."; exit 0; }

# The aggregate gate repeats what its jobs already say; leave it out.
jobs=$(awk -F'\t' '$2 != "Build passed"' <<<"$jobs")
failed=$(awk -F'\t' '$3 == "completed" && ($4 == "failure" || $4 == "timed_out" || $4 == "startup_failure")' <<<"$jobs")
running=$(awk -F'\t' '$3 != "completed"' <<<"$jobs")
passed=$(awk -F'\t' '$4 == "success"' <<<"$jobs" | grep -c . || true)
skipped=$(awk -F'\t' '$4 == "skipped" || $4 == "neutral"' <<<"$jobs" | grep -c . || true)
cancelled=$(awk -F'\t' '$4 == "cancelled"' <<<"$jobs" | grep -c . || true)
n_failed=$(grep -c . <<<"$failed" || true)
n_running=$(grep -c . <<<"$running" || true)

existing=$(gh api "repos/$repo/issues/$pr/comments" --paginate \
  --jq ".[] | select(.user.type == \"Bot\" and (.body | contains(\"$marker\"))) | .id" | tail -1)
if (( n_failed == 0 )) && [[ -z "$existing" ]]; then
  echo "Nothing has failed and there is no comment to update."; exit 0
fi

# Text from a log goes inside a fence; a fence in the log must not close it.
fence() { sed 's/```/` ` `/g'; }

{
  echo "$marker"
  if (( n_failed > 0 )); then
    echo "### ❌ CI: $n_failed failing"
  elif (( n_running > 0 )); then
    echo "### ⏳ CI: nothing failing so far, $n_running still running"
  else
    echo "### ✅ CI passed"
  fi
  echo
  echo "Commit \`${sha:0:7}\` · $passed passed · $n_failed failed · $n_running running · $skipped skipped$( ((cancelled)) && echo " · $cancelled cancelled")"
  if (( n_failed > 0 )); then
    echo
    while IFS=$'\t' read -r wf name _ conclusion url id; do
      echo "<details open><summary><b>$wf / $name</b> ($conclusion) · <a href=\"$url\">log</a></summary>"
      echo
      echo '```text'
      "$here/ci-failures.sh" "$repo" "$id" 25 | fence
      echo '```'
      echo "</details>"
    done <<<"$failed"
  fi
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
