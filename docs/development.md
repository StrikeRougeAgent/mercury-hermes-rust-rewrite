# Build, test, and ship Mercury

[Mercury documentation](INDEX.md)

## Purpose

Run the smallest useful check for a local change and find the checks a pull request or release will run.

## Overview

The [contributor guide](../CONTRIBUTING.md) starts with a local library test. Use the [maintainer map](maintainer-map.md) to find other focused tests and [Build from source](../README.md#build-from-source) for the platform dependencies and the bundled Python runtime.

## What CI runs

[PR triage](../.github/workflows/pr-triage.yml) updates one comment with the current commit, change size and review prompts. It reads GitHub metadata using [the default branch's script](../scripts/pr_triage.py). Opening, reopening, editing the draft state or pushing to a PR starts no builds. A fork that runs the
workflow set for its own harness may name one advisory to `cargo audit --ignore` while the shared run has
not adopted it; the shared workflow itself never ignores an advisory.

After reviewing the current diff, apply the **run-ci** label in GitHub or run `gh pr edit NUMBER --add-label run-ci`. This requests Build, Standards and Security together on the PR merge revision, including for forks. A fork may also need GitHub's **Approve and run workflows** action. Triage removes the label so it can be applied again. A new push always needs another review and request. If the label is still present, remove and reapply it. Resolve merge conflicts before requesting CI.

Only the label added in that event starts the checks. GitHub may show skipped jobs for other labels. They cannot replace required checks or cancel a reviewed run. Verify the checks for the latest commit before merging. The Actions tab's **Run workflow** runs an individual workflow against a branch or tag and omits PR-only checks. Use the label for PR verification.

- [Build](../.github/workflows/build.yml) runs locked workspace tests on Linux, Windows and macOS, with a Linux Clippy job. Clippy runs first and the slower jobs wait for it, so a change that does not compile fails in minutes. It builds packages and runs install or startup smoke checks: on Linux for a pull request, on every platform for main and tags. A pull request's Linux package is a dev-profile build that reuses the crates its tests just compiled; main and tags package release builds. The Windows job records the resolved default desktop dependency footprint.

  The [Rust size check](../scripts/check-rust-size.sh) compares the pull request's merge commit with its first parent. It rejects a new Rust file over 2,000 lines or a change that crosses the limit after merging with `main`. Main push checks use the previous branch tip.

  A pull request skips macOS only when [the macOS check](../scripts/needs-macos.sh) finds changes limited to known documentation and repository metadata. Rust, build inputs, file moves across that boundary, and an unreadable diff all require the macOS build. The macOS leg runs as `macOS build`, and the `build-macos` job alone reports the required `build (macos-15)` check: it passes when that build passed, or when the change did not need it. `Build passed` includes it. Main and tags always build on macOS. Run `scripts/needs-macos.sh origin/main HEAD` to see what your branch gets.

  A pull request's runs reuse its own compiled dependencies, or main's from [Warm cache](../.github/workflows/warm-cache.yml), and cancel when CI is requested again on that PR. Main and tag builds never restore a cache and are never cancelled; Warm cache only saves one and publishes nothing. Tests run with `--no-fail-fast`, so one run reports every failing test. The `Build passed` job requires every applicable Build job and a successful mutation plan for pull requests. Include new Build jobs in its `needs` list.

  On a pull request, `Changed code is tested` runs [cargo-mutants](https://mutants.rs/) on the Rust lines the pull request changes. Lint lists the mutants for the same merge diff and requests one job per 16 mutants, up to eight jobs per platform. Windows-only modules named `*.windows.rs` run on Windows. All other Rust files keep their existing Linux coverage. Each mutant goes to one job. An empty list needs no mutation runner. The lint summary records both counts. It builds with the `mutants` profile, which keeps incremental compilation on so each mutant rebuilds only what changed. When a CLIProxyAPI launcher entry point changes, its feature is enabled so the mutation tests run the corresponding binary. The job installs Bun 1.4.5 for the linked WhatsApp tests. It breaks each changed function in small ways, such as returning a default value or flipping a comparison, and fails if the tests still pass with the code broken. When it fails, the job summary lists each surviving change: add a test that fails on it, or remove the code if nothing needs it. Include the bundled Python host when running this check locally so the engine tests can find it in the isolated build directory. Warlock-owning packages enable the optional feature in their test builds. Build and mutation jobs verify and unpack the v0.4.0 MCP test executable so both transports run the approval fixtures. Put the same Bun version on PATH or set the MERCURY_BUN environment variable.

  Ubuntu Build and Warm cache jobs use the runner's apt sources first. If updating indexes or downloading packages fails or exceeds its time limit, they retry through the official Ubuntu archive with normal signature verification before starting package installation.

  Linux Build and mutation runners also provision the pinned Whisper assets with `scripts/fetch-native-voice-test-model.sh`. The download is checksum-verified before any inference tests start. The tests use checked-in [synthetic neural speech](../crates/native-speech/tests/fixtures/README.md); neither a microphone nor a text-to-speech installation is needed. To run the same speech checks locally on Linux, fetch the assets into an absolute path of your choice, then run `MERCURY_TEST_WHISPER_MODEL=/path/to/model RAYON_NUM_THREADS=2 cargo test --locked --profile mutants -p mercury-native-speech --lib`. For a local mutation run, export the same model variable first.

  ```sh
  git diff "$(git merge-base origin/main HEAD)" -- '*.rs' > pr.diff
  cargo mutants --workspace --in-diff pr.diff --profile mutants --cargo-arg=--locked --cargo-arg=--package=mercury-python-host
  ```

  Desktop tests that need a fresh process-wide profile start with `if !crate::interaction_tests::in_isolated_profile() { return; }` instead of being `#[ignore]`d (sync tests can wrap their body in `isolated_ui_test`). The call reruns that one test in a child process with a new empty profile, so CI runs it with the rest of the suite. Keep `#[ignore]` only for a test that needs a real account or network service, and say which in its reason.

  The [Discord heartbeat recovery fixture](../crates/plugins/discord/src/fixtures.rs) requests a heartbeat after disabling acknowledgements. Each connection uses the regular fixture interval. Run `cargo test --locked -p mercury-discord-plugin --lib discord_missing_heartbeat_ack_resumes_then_invalid_session_reports_gap` to reproduce the scenario.

  Before packaging, the `Fetch Herdr Zig dependencies` step checks the [bundled translate-c source](../vendor/herdr-translate-c/README.md) against the hash in the pinned Ghostty manifest. A new pin without a bundle uses a 30-second Codeberg Git prefetch. On Windows, the step also downloads Wuffs' lazy archives over HTTPS with bounded retries and verifies their Zig package hashes against the pinned manifest. The step makes up to five attempts to fetch the non-lazy Zig dependencies, with a 75-second timeout per attempt. Zig stores verified packages in the Ghostty checkout selected by `Cargo.lock` for the packaging build to reuse.

  Packaging requires Bun 1.4 or newer. The workflow installs Bun 1.4.5, and [the WhatsApp bridge staging script](../scripts/stage-whatsapp-bridge.py) runs `bun install --frozen-lockfile` before each package script bundles the bridge. A local package build needs the same Bun version on `PATH`, or `MERCURY_BUN` set to its executable.

- The Build workflow's `rust-only` job runs [the Rust-only check](../scripts/check-rust-only.sh). It fails a change that adds source in another language, another ecosystem's package manifest, or a crate from a different UI or runtime stack. A non-Rust file that is genuinely needed goes in [the allowlist](../.github/rust-only-allow) with why. Run `scripts/check-rust-only.sh origin/main HEAD` to reproduce it. The same job runs [the Rust size check](../scripts/check-rust-size.sh): a change that takes a Rust file past 2,000 lines, or adds one over it, fails. A file that was already over the limit gets a warning when it grows; split it into a module folder when you next work in it. Run `scripts/check-rust-size.sh origin/main HEAD` to reproduce it.
- A version tag publishes a release when `Build passed` succeeds. That check requires the platform builds, Clippy, Rust-only, and Bot Screen. It allows the expected skip of pull request mutation jobs on `main` and tags.
- The [prerelease workflow](../.github/workflows/daily-prerelease.yml) targets 9:15 a.m. and 9:15 p.m. Pacific. When GitHub starts a run, it publishes installers from the latest successful push build on `main` if its run number is newer than the last build tag. The `v<version>-main.<run>` tag uses the source build's commit and run number so the app can offer it as an update.
- [Upstream sync](../.github/workflows/upstream-sync.yml) checks Hermes Agent daily and opens one draft PR at a time with up to 1,200 upstream mainline commits. A manual run can set a different batch size. If the brief is too long for the PR description, the description links to the full file written by [the brief script](../scripts/upstream-brief.sh). The Rust-only check requires a Rust change or a line in the brief that starts with `Port: none needed` and gives a reason.
- The Build workflow's `bot-screen` job installs TigerVNC and the Xfce core on Linux and runs the bot Screen tests against a real screen: it starts one, takes its thumbnail, hides it while a viewer holds control, and stops it. Run `cargo test --locked -p mercury-engine bot_desktop -- --include-ignored` on a Linux host with those packages to reproduce it.
- [Security](../.github/workflows/security.yml) checks dependency sources and licenses, credentials and workflows. See the [security policy](../SECURITY.md) for reporting.
- [CI review](../.github/workflows/ci-review.yml) keeps one comment on a pull request when a Build, Standards or Security job or workflow fails or is cancelled. For each failed job it lists what [the failure reader](../scripts/ci-failures.sh) finds in the log: failed tests and where they panicked, compiler and Clippy errors with their file and line, missed or timed-out mutants, Rust-only findings, and audit or secret findings. The comment updates as jobs finish and says so once everything passes. It runs from `main`, so a change to it takes effect after merging. Run `DRY_RUN=1 scripts/ci-review-comment.sh <owner/repo> <head-sha> <pr>` to print the comment.
- [Main red tracker](../.github/workflows/main-red.yml) keeps one issue labelled `main-red` open while main's Build fails, listing the failed jobs the same way, and closes it when main's Build passes again. Run `DRY_RUN=1 scripts/main-red-tracker.sh <owner/repo> <run-id>` to preview it.
- [Standards](../.github/workflows/standards.yml) checks documentation policy and PR impact, section links and orphan pages with Demon Docs, Cargo dependency direction, the [macOS notarization preflight](../scripts/test-notary-preflight.sh), Mercury naming on tracked paths and text, and Rust source boundaries. The two jobs can start independently. Both use the pinned setup-go v7.1.0 action to install Go 1.26.5 without dependency caching for the Demon Docs and Pitlord builds. See [documentation checks](documentation-procedure.md#verify-the-change) and [Pitlord operations](../tools/pitlord/README.md) to run these locally.

Update this page when a workflow change alters what CI runs, when it runs, or how a contributor diagnoses a failure. The PR change-impact check maps workflow files to this development guide. A new analysis tool revision must be available from its upstream repository before hosted CI can check it out.

Configure branch protection on `main` to require `Build passed`, both Standards jobs (`Documentation and crate direction`, `Rust source boundaries`) and the Security checks. Enable the setting that requires branches to be up to date before merging. Wait for these checks to pass on the current pull request before merging. A test that fails without a code change is a bug: fix its cause rather than rerunning it.

The Build workflow passes the repository variable `MERCURY_GOOGLE_DESKTOP_CLIENT_ID` when compiling packages. Set it to the registered Mercury Desktop OAuth client ID for a build that offers Google gateway sign-in. For a local package, set the same environment variable before compiling. See [Teams gateway setup](../crates/gateway/README.md#teams-member-profiles).

## Refresh the gateway inventory

The [Rust inventory test](../crates/gateway/src/gateway_inventory.rs) compares the [method table](../FEATURE_PARITY.md#gateway-contract-inventory) and [counts](../API_PARITY_REPORT.md#advertised-methods) with the compiled registrations used by `rpc.discover`. The default gateway enables Reliquary. The inventory excludes runtime adapter registrations and caller-specific filters. A matching name still needs a client test for its request, response and effects.

The workspace test suite runs this check. To check just the inventory, run the following command from the repository root.

```sh
cargo test --locked -p mercury-gateway-core --features reliquary --lib gateway_inventory
```

After changing a registration, refresh both report sections and review the diff.

```sh
MERCURY_UPDATE_GATEWAY_REPORTS=1 cargo test --locked -p mercury-gateway-core --features reliquary --lib gateway_inventory::reports_are_current
git diff -- API_PARITY_REPORT.md FEATURE_PARITY.md
```

The test checks a digest of the [pinned method names](../crates/gateway/src/gateway_inventory/pinned.rs) offline. To verify them against the [original OpenRPC file](https://github.com/NousResearch/hermes-agent/blob/a428f5344f777ccafe389c79d5b09384abef1437/apps/shared/src/gateway-contract.openrpc.json), set `MERCURY_OPENRPC` to the file's absolute path before running the check.

## Cut a named release

Update the workspace version in `Cargo.toml`, the workspace packages in `Cargo.lock` and `CFBundleShortVersionString` in `packaging/macos/Info.plist`. Verify the lockfile with `cargo metadata --locked --format-version 1`. Keep the Linux upgrade fixture on the previous version.

Put the release title on the first line of `releases/v<version>.md` as `# <name>` and the release notes below it. A tag without a notes file gets GitHub's generated notes. The [Build workflow](../.github/workflows/build.yml) uses the full Rust diff against the merge commit's first parent. A version-only PR with no Rust changes produces an empty mutation matrix. The platform builds and other required checks still run.

After the version PR merges, tag its merge commit `v<version>` and push the tag to build and publish the packages. The updater orders `v<version>` before that version's `-main.<run>` builds, so tag right after the bump merges.

## Refresh the desktop guide captures

Run the desktop with a disposable profile and a test provider. Follow [the first-chat guide](first-chat.md) and capture the welcome screen, a chat reply, a pending tool approval, and **Settings → Keyboard Shortcuts**. Use a scratch workspace for the approval example. Replace the matching PNGs in [the documentation assets](../assets/docs) after checking that the captures show no credentials or personal data.

## Publish and verify a package

The [build instructions](../README.md#build-from-source) list the package scripts and version-tag behavior. Run the focused test and the applicable startup smoke before relying on a binary distribution. The workflow records package and smoke artifacts for each runner. Use a clean temporary profile when reproducing first-launch issues.

Compare the [package names](../README.md#downloads) with the release assets and verify checksums before installation. During the upgrade window, test both the Mercury filenames and the legacy aliases expected by older updaters. Launch `Mercury.exe` on Windows, `Mercury.app/Contents/MacOS/mercury` on macOS and `mercury` on Linux. The bundle and Linux desktop ID are `io.github.itsflownium.mercury`. Test the `mercury://` sign-in callback and verify that the `mercury-desktop` Debian package upgrades `hermes-rust`. Check the [profile migration and rollback procedure](local-runtime.md#upgrade-an-existing-installation) separately with a disposable copy of an older profile.

A signed macOS package with `NOTARY_KEY` set first runs [the notarization preflight](../scripts/notary-preflight.sh), before compiling. It fails at once on a malformed `.p8` or on Apple rejecting the key (HTTP 401 or 403), naming the setting to check. A timeout, network error or other server error only warns, and notarization proceeds as before. Unsigned builds skip it.

## Related docs

- [Current limits](limits.md)
- [Implementation coverage and behavioral contracts](verification.md)

## Notes

Use `cargo test --locked --workspace --features mercury-cliproxyapi-launcher/gateway --no-fail-fast` from the repo root after the setup in the README. The CLIProxyAPI launcher feature runs the gateway startup and local environment precedence tests. Live third-party service checks are described with the relevant adapter.
