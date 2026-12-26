#!/usr/bin/env bash
# Print what failed in one GitHub Actions job, read from its log: the Rust failures a reviewer acts
# on, not the whole log. Used by the CI review comment and the main-is-red tracker.
#   - cargo test: each failed test and where it panicked;
#   - rustc and clippy: each error with the file and line it points at;
#   - cargo-mutants: each change no test noticed (MISSED) or that hung the tests (TIMEOUT);
#   - scripts/check-rust-only.sh, cargo audit / cargo deny, gitleaks and ::error:: annotations.
# A failure none of these recognise falls back to the last lines before the step failed.
#
# Usage: scripts/ci-failures.sh <owner/repo> <job-id> [max-lines]
set -euo pipefail
repo=$1
job=$2
max=${3:-40}

# curl, not gh api: gh refuses to print a response with terminal escape codes, and logs carry colours.
token=${GH_TOKEN:-$(gh auth token)}
log=$(curl -fsSL --retry 2 -H "Authorization: Bearer $token" -H "Accept: application/vnd.github+json" \
  "${GITHUB_API_URL:-https://api.github.com}/repos/$repo/actions/jobs/$job/logs" 2>/dev/null || true)
[[ -n "$log" ]] || { echo "(log not available)"; exit 0; }

# Each log line starts with an ISO timestamp; colours come through as escape codes.
clean=$(sed -E 's/^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+Z ?//; s/\x1b\[[0-9;]*[A-Za-z]//g' <<<"$log")

found=$(awk '
  function emit(s) { if (!(s in seen)) { seen[s] = 1; print s } }
  /^test [^ ]+ \.\.\. FAILED$/          { emit("failed test: " $2); next }
  /panicked at /                        { sub(/^.*panicked at /, ""); emit("  panicked at " $0); want_msg = 1; next }
  want_msg && NF                        { if ($0 !~ /^note: /) emit("    " $0); want_msg = 0; next }
  /^error(\[E[0-9]+\])?: /              { if ($0 ~ /could not compile|test failed, to rerun|aborting due to/) next
                                          err = $0; want_at = 1; next }
  want_at && /^ *--> /                  { sub(/^ *--> /, ""); emit(err " (" $0 ")"); want_at = 0; next }
  want_at && /^error/                   { emit(err); err = $0; next }
  /^(MISSED|TIMEOUT) +[^ ]+:[0-9]+/     { kind = $1; line = $0; sub(/^[A-Z]+ +/, "", line); sub(/ in [0-9.]+s build.*$/, "", line)
                                          emit(tolower(kind) " mutant: " line); next }
  /^Not Rust-only:/                     { emit($0); rust_only = 1; next }
  rust_only && /^  - /                  { emit($0); next }
  { rust_only = 0 }
  /^(Crate|ID|Title|Solution): /        { emit("audit: " $0); next }
  /^error\[[a-z-]+\]: /                 { emit("deny: " $0); next }
  /^Finding: |leaks found: [1-9]/       { emit("gitleaks: " $0); next }
  /^::error|^##\[error\]/               { if ($0 ~ /Process completed with exit code/) next
                                          sub(/^(::error[^:]*::|##\[error\])/, ""); emit($0); next }
  END { if (want_at) emit(err) }
' <<<"$clean")

if [[ -z "$found" ]]; then
  # Nothing recognised: show the end of the output that failed the step.
  found=$(awk '/##\[error\]Process completed with exit code/ { exit } NF { buf[n++ % 15] = $0 }
               END { for (i = (n > 15 ? n - 15 : 0); i < n; i++) print buf[i % 15] }' <<<"$clean")
fi

# Keep the fallback context as well as the timeout status for the review reporter.
if grep -Fqx '##[error]Process completed with exit code 124.' <<<"$clean"; then
  echo 'Process completed with exit code 124.'
fi
total=$(grep -c . <<<"$found" || true)
head -n "$max" <<<"$found"
if (( total > max )); then echo "... and $((total - max)) more lines in the job log"; fi
