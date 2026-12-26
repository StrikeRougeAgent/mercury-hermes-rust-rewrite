#!/usr/bin/env bash
# Exercise repository selection without GitHub credentials or comment writes.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cat >"$tmp/gh" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
case "$1 $2" in
  "api repos/fork/repo/commits/head/pulls")
    jq -r "${!#}" <<'JSON'
[
  {"number":610,"base":{"repo":{"full_name":"upstream/repo"}},"head":{"sha":"head"},"state":"open"},
  {"number":1,"base":{"repo":{"full_name":"fork/repo"}},"head":{"sha":"old"},"state":"open"},
  {"number":2,"base":{"repo":{"full_name":"fork/repo"}},"head":{"sha":"head"},"state":"closed"},
  {"number":3,"base":{"repo":{"full_name":"Fork/repo"}},"head":{"sha":"head"},"state":"open"},
  {"number":4,"base":{"repo":{"full_name":"fork/repo"}},"head":{"sha":"head"},"state":"open"}
]
JSON
    ;;
  "api repos/fork/repo/pulls/$EXPECTED") echo head ;;
  "api repos/fork/repo/actions/runs?"*)
    if [[ ${WITH_JOBS:-} == 1 ]]; then
      printf 'Build\t42\t1\t1\tcompleted\tfailure\n'
    fi ;;
  "api repos/fork/repo/actions/runs/42/jobs?"*)
    jq -r "${!#}" <<'JSON'
{"jobs":[
  {"id":1,"name":"Build passed","status":"completed","conclusion":"failure","html_url":"https://example.org/gate","runner_id":7,"steps":[]},
  {"id":2,"name":"macOS build","status":"completed","conclusion":"cancelled","html_url":"https://example.org/mac","runner_id":0,"steps":[]},
  {"id":3,"name":"Linux","status":"completed","conclusion":"failure","html_url":"https://example.org/linux","runner_id":5,
   "steps":[{"name":"Set up job","conclusion":"success"},{"name":"Run scripts/ci-apt-install.sh libgtk-3-dev","conclusion":"failure"}]},
  {"id":4,"name":"Windows","status":"in_progress","conclusion":null,"html_url":"https://example.org/win","runner_id":6,"steps":[]}
]}
JSON
    ;;
  "api repos/fork/repo/issues/3/comments") exit 0 ;;
  *) echo "Unexpected GitHub call: $*" >&2; exit 1 ;;
esac
MOCK
chmod +x "$tmp/gh"
export PATH="$tmp:$PATH" DRY_RUN=1
check_target() {
  EXPECTED="$2" bash "$here/ci-review-comment.sh" fork/repo head "$1" |
    grep -q '^No CI workflows yet for head'
}
check_target 610 3
check_target '' 3
check_target 4 4

rustc --edition=2021 --test "$here/ci-review-jobs.rs" -o "$tmp/jobs-tests"
"$tmp/jobs-tests"
cat >"$tmp/curl" <<'MOCK'
#!/usr/bin/env bash
echo '2026-12-24T02:36:24.3393802Z ##[error]Process completed with exit code 124.'
MOCK
chmod +x "$tmp/curl"
report=$(TMPDIR="$tmp" GH_TOKEN=fixture EXPECTED=3 WITH_JOBS=1 bash "$here/ci-review-comment.sh" fork/repo head 3)
grep -Fq '2 failed · 1 running · 0 skipped · 1 cancelled' <<<"$report"
grep -Fq 'cancelled before runner assignment · <a href="https://example.org/mac">' <<<"$report"
grep -Fq 'Ubuntu package setup timed out' <<<"$report"
grep -Fq '<details><summary>Summary check · <b>Build / Build passed</b> (failure)' <<<"$report"
grep -Fq 'Build / Windows' <<<"$report"
