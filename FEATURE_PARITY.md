# Hermes Desktop feature parity

Audit of the Rust port, updated 25 November 2026. The reference is the public NousResearch source release **v0.23.3**, commit `caafe5389ae585ef77387a962aee05b1bcf17029`. The migration branch started at `0284ce17d9bf9ed2f1832ad8950dfac2394d45ab`. The published source tag and its desktop guide define the comparison. Installer release timing can differ by platform. [Release notes](https://github.com/NousResearch/hermes-agent/releases/tag/v0.23.3) · [Desktop guide](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/website/docs/user-guide/desktop.md)

## What runs

The bundle holds two Cargo-built native programs: `hermes-desktop` (Iced 0.14, a multi-window daemon, which also runs the profile gateway and the embedded Herdr terminal core) and `hermes-python-host`. The Rust engine runs turns, streams replies, asks for approval and saves results. There is no Electron, Tauri or Node runtime. HTML artifacts preview in the OS webview (wry: WKWebView, WebView2, WebKitGTK); the global ⌘⇧Space hotkey uses the `global-hotkey` crate. Python plugins run in `hermes-python-host`, which embeds the CPython runtime shipped in the package (python-build-standalone 3.13: `libpython3.13.dylib` on macOS, `libpython3.13.so` on Linux, `python313.dll` on Windows) and supplies `PluginHost` as the positional plugin registration object. Existing Python plugins can use `register(ctx)`. A plugin's `python_dependencies` install as wheels into its data folder. The profile gateway keeps embedded workers available for tools, supported hooks, plugin slash commands, and selected memory providers. The installed-agent bridge remains a legacy tool path. The "hey hermes" wake-word model still needs that agent (`desktop/assets/wake_listener.py`); without it the wake word falls back to spotting the phrase in live dictation.

Evidence levels below: **verified live** means driven against real services or the real window on Apple Silicon macOS; **tested** means automated behaviour tests (`cargo test --workspace`); **built** means compiled and reviewed but not exercised end to end. Windows and Linux are built, tested and started (the packaged app must show its window) in CI (`.github/workflows/build.yml`) and have not been driven by hand.

## Shell

Dark mode is the redesign's portal shell (`desktop/src/portal_shell.rs`): the global rail (Chats, Agents, Messaging, Capabilities, Library, Routines, Star map, plugin pages; notifications, usage and Settings at the foot), one rounded workspace frame over the artwork holding the agent sidebar (machine card, agent cards, chats) and the stage, the developer rail (files, terminal, review, library, agents), and the status bar on the canvas, whose menus are Backend, Approval mode, Customize, Context usage (the conversation's estimated tokens by kind against the model's window, with Compact conversation running /compress) and System resources (memory, GPU busy and GPU memory: macOS reads the accelerator's statistics through ioreg, where GPU memory is the unified RAM it holds; an NVIDIA card is read through nvidia-smi with its VRAM total; the GPU is sampled only while the menu is open). A new chat is the composer alone, centred; for someone who has been through the introduction it carries the redesign's landing (discovery/starter-ideas.tsx): "Welcome to Hermes" before a first finished task, "Welcome back." after one, "Good to see you again." after a month away (with Continue a recent chat), and four starter ideas under the composer that send like a typed message, with Hide ideas / Show ideas; they leave on their own after two chats finish a task. Once two chats have finished a task, the landing asks "How’s Hermes going so far?" (check-in.tsx: two tasks to try, the introduction again, Going well / Could be better, Dismiss), and a dismissed check-in waits in the notifications tray. Someone whose library already held chats meets "Hermes got a new look" (rename-splash.tsx: Sessions → Chats, Profiles → Agents, Artifacts → Library, Cron jobs → Routines, Gateways → Machines, with their counts; a row goes to its new home, Esc closes it, the tray reopens it) instead of the newcomer welcome, and gets no starter ideas. When Nous Portal is the provider but is not signed in and the free tier cannot carry the chat, a message is held instead of sent (held-exchange.tsx): "I can do that", with Sign up to start, which runs the Portal sign in and then sends the held message. "Share usage stats?" is offered from the notifications tray until answered, explained in "Help improve Hermes" (Share stats / Not now / No thanks, See what's shared), and switched off in Settings › About. Only on a yes, once a day, it posts one shared-metrics v3 package to Nous's telemetry endpoint: a random install ID, OS family, architecture, app version and a single hermes.client.active counter (checked against hermes.shared_metrics.v3.schema.json); a finished UTC day also posts its own shared-metrics v4 package with the long-frame histogram (`hermes.desktop.long_frames.sum`: uncapped frame counts in the 50 ms–100 ms, 100 ms–250 ms, 250 ms–1 s, 1 s–5 s and 5 s+ buckets, plus the day's visible-time bucket, from frames iced drew while the window was visible), kept in `usage-frames.json` and sent apart so a backend that refuses the histogram still takes the day's activity; upstream's richer counters (tasks, tools, models, skills) are not collected by this build; a conversation is one centred column. Pages (Settings, Capabilities, Library, Agents, Routines) fill the frame in place of the chat sidebar. The list→detail pages carry their list in the frame's leading panel, as Chats does: Routines groups routines under NEEDS ATTENTION / SCHEDULED / PAUSED with status-tone dots and opens one under its breadcrumb and header (Run now, Pause/Resume, Edit, Delete); Agents lists every profile with its tile and DEFAULT chip and opens one under the agent header (tile, machine, folder, Open chat, Overview/Settings tabs) with its stats and SOUL.md; its Settings tab trades the panel's agent list for the agent's settings menu (Back to agents, then Agent / Behavior / Capabilities / Access / Runtime sections) and draws each section in the stage: General and Instructions (SOUL.md) natively, Model, Chat, Memory, Voice, Safety, Browser (vault), Providers (custom endpoints), Workspace and Limits as the app's own settings pages, and Tools, Skills, Connectors, Plugins, Messaging and Routines as links to their pages. Chat, Memory, Safety, Workspace and Limits edit any agent in place: the page reads and writes that agent's own settings file (its memory provider through that agent's own local gateway), never this window's, and the agent uses them from its next chat. Model, Voice, Browser and Providers edit another agent in place too (`desktop/src/agent_prefs.rs`): Model picks Nous Portal or one of that agent's saved endpoints and its model ID (its desktop-preferences.json), Voice sets read-aloud, wake word, speed and language (its voice-settings.json), Providers lists, adds and removes its custom endpoints (keys sealed in its own store, never shown back), and Browser is its own credential vault. Adjustment: upstream reaches another agent's model and keys through that agent's backend; here they are that agent's local files, so its window need not be running, and voice choice by name is left to its own window, where the system voices are listed. Every page uses one page header (display-face H1, description, actions) and one tab bar (equal-width tabs, 2px brand underline). User prompts are right-aligned bubbles in the conversation column.

Where Iced differs from the browser the port adjusts rather than drops:

| Browser feature | Port |
|---|---|
| Letter-spacing on UPPERCASE captions | Set in the mono face, whose fixed advance spaces the caps evenly (Iced 0.14 does not pass letter-spacing to cosmic-text). |
| sRGB alpha blending (`color-mix`, translucent ink ladder) | Iced blends in linear light, where 5% white reads near 25%; the palette and `Palette::ink` resolve the ladder to opaque colours mixed in sRGB. |
| Backdrop blur, blend modes and masks on the artwork | The redesign keeps blur off; the artwork's blends are baked into the shipped images. |
| Markdown `**strong**` at weight 700 | Mona Sans ships Regular/Medium/SemiBold and cosmic-text's fallback takes another family's exact 700 face, so replies map strong spans to SemiBold (`ui.rs` `Reply` viewer). |
| Neutral surface steps (`--portal-raw-ink-*` fields, scrollbars, pick lists) | Iced derives its weak/strong surfaces by lightening the base in Oklch with the hue kept, which turns them saturated blue on the navy stage; `ui::theme_for` replaces the steps with the ink ladder. |
| Motion (tokens/motion.css: reveals at 180ms, scrims at 240ms, one quick-settle easing) | `motion.rs` animates overlay cards, the model picker, the layout menu and status-bar menus: the scrim fades in, the surface rises 6px and fades in, frames are requested only while a reveal runs, and closing is instant. Iced has no subtree opacity, so a surface fades in under a veil of its own colour. Navigation, selection and folds stay unanimated, as the redesign rules. Hover-return fades are not ported: iced buttons keep no transition state, so hover paints and clears at once. The OS reduced-motion setting is not read. |
| Pinned chats reorder by drag (dnd-kit sortable, keyboard sensor) | In the local profile, grab a pinned chat's pin icon and drop it on another pinned row. A brand line marks the slot and the chat lands above it. Order persists through `Library::move_pinned` (app-created chats go through the gateway's `catalog.session.move_pin`, so every viewer sees it). A strip under the last pinned row takes drops to the end; releasing anywhere else cancels. No keyboard reorder, since Iced has no sortable primitive. |
| Rounded clip of the frame's children | Iced clips to rectangles, so the sidebar, stage and tool pane each carry the frame's 15px corners on their outer side. |

## Published routes

| Upstream route | Rust status | Working behavior and outstanding scope |
| --- | --- | --- |
| `/` and conversation IDs | Done | Create, select, rename, pin, archive and resume chats; drafts; streamed Markdown; approvals; cancel; @file/@folder/@diff/@git/@url references; attachments; prompt queue; group chats; subagents (`delegate_task`); "Open in new window"; cross-window sync of the chat list (tested). |
| `/settings` | Done | Accounts (Nous Portal OAuth, OpenAI Codex, xAI, MiniMax, Qwen device sign-ins, Anthropic/Claude Code), API keys, custom endpoints, model catalog and picker, reasoning/fast presets, appearance, shortcuts, voice, status bar, gateways (local, remote with native OAuth, SSH). Device codes verified live. |
| Nous free tier (guest inference, the rail's Sign in square, `free_tier.*` RPCs) | Done | `hermes_engine::free_tier` ports `anon_auth`, `welcome_trial` and `anon_challenge`: the first launch reserves the trial, the boot claims it when no Nous account or other provider is set (`POST /api/anonymous/create`, stamped and marked so it is never claimed twice), and Portal credentials fall back to it last, exchanging the `anon_` credential on the welcome host only and pinning `nous/welcome` there. The account service's refusals map to the Python codes and copy; a failed claim keeps its cooldown unless the user retries. The gateway serves `free_tier.status`, `provision`, `ack_notice` and `challenge_result`; the rail shows the brand Sign in square, which opens Nous sign-in, and a completed sign-in forgets the guest. Adjusted: a `browser-v1` check opens in the user's browser (no hidden window to clear it in), an optional measuring-only check is not announced, connectors do not run on the free tier, the timed sign-in offers (`claim_nudge`) are not shown, and there is no setting to switch guests off. |
| `/session-import` | Done | Import from the Python agent's SQLite store and other sources into independent native copies. |
| `/capabilities` | Done | Skills catalog with enable/disable, MCP servers (HTTP, stdio, OAuth 2.1), plugin catalog (2,848 pinned entries, refreshed from Hermes Agent at launch and daily): install, enable, settings form, sign-in, update, remove. Installed plugins with recorded provenance update daily to the newest reviewed pin for their verified repository and subdirectory: the desktop at each launch and the profile gateway once a day fetch Hermes Agent's published catalog, which also adds newly published plugins and drops withdrawn ones (Settings › Advanced › Update plugins automatically, on by default), keeps a plugin you switched off switched off, and keeps the working copy when an update fails, and defers updates when the live catalog is unavailable; The desktop and gateway share one catalog refresh at a time per profile. Capabilities › Plugins shows the last check and a Check now button. Agent Plugins v1 packages verified live (Aave); Python plugins tested in the built-in Python (tools, async tools, `check_fn`, config, `pre_tool_call`/`transform_tool_result`/`post_tool_call` hooks, PyPI wheel install) and through the installed agent fallback. |
| Notifications tray (discovery/notification-tray.tsx) | Done | The rail's bell opens "Notifications & updates" beside it, with a dot for unseen news: Update available (starts the download from About) and Meet Hermes (reopens the introduction once seen). Opening the tray sees its news, New marks last until Mark all read, and a row's × clears it until it has news again; both are kept in the data folder (`desktop/src/tray.rs`). Adjustments: the hosted Portal's sign up, the browser's reload notice, the usage-stats question and the check-in have no native counterpart, so those rows are not listed. |
| Bot Screen (plugins/hermes-bots screen-hero.tsx, screen-pane.tsx; bots/desktop) | Done | Each bot gets its own headless Xfce desktop, served by Xvnc on a private socket in its folder with upstream's launcher. Its page (and the open bot in the roster) carries the Screen card: status, a thumbnail every four seconds, Start / Open live / Install. The live pane shows the desktop as it changes, with Take over, Hand back and Hand back (force) on a cross-process lease; input reaches the screen only while you hold it, the thumbnail is never taken while a person does, and leaving hands control back (`engine/src/bot_desktop`, `desktop/src/bot_screen.rs`, gateway `display.*`). Adjustments: like upstream it runs on Linux hosts and says so elsewhere; the viewer reads the socket directly instead of `display.observe`'s ticket; a screen inside a Docker/SSH sandbox, the idle self-stop and the in-app sudo install are not run, and Install shows the package command to run on the host. |
| `/artifacts` | Done | Gallery, search, filters, previews including live HTML in the OS webview, origin navigation. In the portal shell, Library is the redesign page (`desktop/src/artifacts/portal.rs`): the page panel lists All / Images / Files / Links with counts and "// N items · Updated" under its title; All shows four images and six files and links with View all; Images is a thumbnail grid and Files / Links a tag · name · path or URL · chat table, each paged (24 / 100) with its own search; an image opens on the stage (zoom steps and Fit, chat / created / path, Copy path, Download to a chosen file, Open chat, a filmstrip; ← → and Escape) and full-window. Adjustments: a link is named from its address (upstream asks the page for its title), and a web image shows as unavailable, since the page reads no network; thumbnails decode only the local files on screen. |
| `/messaging` | Done | Channel setup and live conversations through the gateway adapters the Rust gateway implements. |
| `/webhooks` | Done | Create, enable, delete; HMAC-SHA256 verified deliveries (`/webhooks/{name}`) run the agent into a "Webhook · name" chat (tested). |
| `/cron` | Done | Routines page with 16 templates (searched by every word of title, description or category, grouped Daily / Weekly / Email / General as the redesign orders them), scripts, script-only jobs, change monitors, scheduler, run history, approvals; sidebar "Cron jobs" section with countdowns and run peek; each routine has a chat that shows its run live while it streams. |
| `/profiles` | Done | Create, rename, delete, SOUL editing, export/import (tar.gz). |
| `/agents` | Done | Live subagent tree (`subagent.progress`), open a child's transcript. |
| `/command-center` | Done | Command Center screen and actions. |
| `/starmap` | Done | Canvas graph of enabled skills, related links, clusters and memory cards. |
| Contributed routes | Partial | Plugins add tools, skills and MCP servers. A plugin's desktop page runs in a sandboxed web view with React and the page part of the SDK (tested; checked in WKWebView). Docked panes, themes, palette and composer contributions are not loaded. |

## Workflows within and outside those routes

| Published behavior | Native scope |
| --- | --- |
| HUD mode (⌘⇧H) | Own frameless always-on-top window with native frost (NSVisualEffectView / Windows 11 acrylic), idle fade, click-through while faded, hover or a reply brings it back; composer, + menu, model picker and reasoning menu work inside it. Verified live on macOS with real AppKit click and key events. Linux keeps a solid band. |
| Quick entry, pet, wake pill | ⌘⇧Space quick-entry window, desktop pet (petdex gallery and AI pet generation via Nous Portal), wake indicator. Verified live. |
| Voice | Dictation, read-aloud and voice conversation on macOS (Speech + AVFoundation). Wake word: the Python agent's "hey hermes" openWakeWord model (tested, installs its packages on first use), else phrase spotting. On Windows and Linux, dictation records with the default microphone and transcribes on the computer with faster-whisper (recognition verified live on macOS; the recorder is built, not driven, there). |
| Cloud | Hermes Cloud agent discovery through the Portal (verified live: listing works). Connecting to a cloud agent needs one that is reachable. |
| Connections | Local gateway, remote gateway (token or native OAuth), SSH (remote `hermes serve` + port forward). SSH is tested against a real OpenSSH server on the same machine (keys, token upload, start, forward, cleanup); a remote Hermes has not been driven. |
| Terminal, files, Git | PTY tabs, project file tree and previews, repository status and diffs. |
| Packaging | macOS app and disk image, Windows zip and per-user installer, Linux tarball and Debian package from CI. Signed and notarized only when the workflow has certificates. Settings › About checks for and downloads updates; installing is manual. With automatic checking on, a running app also looks every six hours, so a merge reaches an open app, and announces each new release once. Every merge to main is published from the Mercury repository as a pre-release `v<version>-main.<run>` (signed when the workflow has certificates), and the update button offers the newest by version and then build, so each merge reaches the app. Upstream changes arrive as port PRs: a daily workflow opens a draft PR with the next batch of Hermes Agent commits and a porting brief (`upstream/README.md`), and the Rust-only check (`scripts/check-rust-only.sh`, required by the release job) fails any change that adds another language, package ecosystem or UI stack, and any port PR with no Rust in it. |

## Gateway contract inventory

The pinned stock Hermes v0.23.5 OpenRPC describes **265** regular methods and **54** native methods, with **25** shared names and **294** unique names. Mercury advertises **141** static methods, including **84** names from the stock contract. A shared name establishes dispatch coverage. Stock request schemas, result shapes, and side effects require separate verification. [Pinned OpenRPC contract](https://github.com/NousResearch/hermes-agent/blob/a428f5344f777ccafe389c79d5b09384abef1437/apps/shared/src/gateway-contract.openrpc.json) · [Advertised gateway methods](crates/gateway/src/lib.rs) · [Parity report](API_PARITY_REPORT.md#advertised-methods)

| Published namespace | Advertised names in Mercury | Outstanding published names |
| --- | --- | --- |
| agents | `agents.list` | — |
| approval | `approval.pending`, `approval.received`, `approval.respond` | — |
| billing | — | `billing.auto_reload`, `billing.charge`, `billing.charge_status`, `billing.keep_going_on_credits`, `billing.state`, `billing.step_up` |
| bot_delivery | — | `bot_delivery.list` |
| bot_relay | — | `bot_relay.deliver`, `bot_relay.outbox.drain`, `bot_relay.reply`, `bot_relay.roster.sync` |
| browser | — | `browser.manage` |
| clarify | — | `clarify.lock` |
| cli | — | `cli.exec` |
| client | `client.capabilities` | `client.activity` |
| clipboard | — | `clipboard.paste` |
| command | `command.resolve` | `command.dispatch` |
| commands | `commands.catalog` | — |
| complete | `complete.path` | `complete.slash` |
| config | `config.get`, `config.set`, `config.show` | — |
| connection | — | `connection.respond` |
| connectors | — | `connectors.accounts`, `connectors.accounts.remove`, `connectors.accounts.rename`, `connectors.catalog`, `connectors.connect`, `connectors.list`, `connectors.operation.status`, `connectors.operation.wake`, `connectors.policy.get`, `connectors.policy.set`, `connectors.tools` |
| cron | `cron.manage` | — |
| delegation | — | `delegation.pause`, `delegation.status` |
| diagnostics | — | `diagnostics.share_nous` |
| display | `display.install`, `display.lease.acquire`, `display.lease.release`, `display.start`, `display.status`, `display.stop`, `display.thumbnail` | `display.observe`, `display.switchSandboxImage` |
| file | `file.attach` | — |
| free_tier | `free_tier.ack_notice`, `free_tier.challenge_result`, `free_tier.provision`, `free_tier.status` | `free_tier.claim_nudge` |
| gateway | `gateway.capabilities` | — |
| groups | `groups.create`, `groups.list` | `groups.approve`, `groups.attachment.download`, `groups.attachment.upload`, `groups.capabilities`, `groups.context`, `groups.continue`, `groups.demote`, `groups.disband`, `groups.discard`, `groups.log`, `groups.peer.invite`, `groups.peer.register`, `groups.peer.revoke`, `groups.promote`, `groups.rename`, `groups.replica_state`, `groups.replicate`, `groups.retry`, `groups.send`, `groups.state`, `groups.stop` |
| handoff | — | `handoff.fail`, `handoff.request`, `handoff.state` |
| i18n | `i18n.languages` | `i18n.catalog` |
| image | — | `image.attach`, `image.attach_bytes`, `image.detach`, `image.generate`, `image.render` |
| input | — | `input.detect_drop` |
| insights | `insights.get` | — |
| learning | — | `learning.delete`, `learning.detail`, `learning.edit`, `learning.frames` |
| llm | `llm.oneshot` | — |
| machine | — | `machine.facts` |
| mcp | `mcp.servers.list` | `mcp.catalog`, `mcp.servers.add`, `mcp.servers.oauth.callback`, `mcp.servers.oauth.cancel`, `mcp.servers.oauth.poll`, `mcp.servers.oauth.start`, `mcp.servers.remove`, `mcp.servers.set_api_key`, `mcp.servers.status`, `mcp.servers.test` |
| message | — | `message.react` |
| model | `model.options` | `model.disconnect`, `model.save_key` |
| onboarding | — | `onboarding.set_run`, `onboarding.skip`, `onboarding.start`, `onboarding.state` |
| paste | — | `paste.collapse` |
| pdf | — | `pdf.attach` |
| pet | — | `pet.cancel`, `pet.cells`, `pet.disable`, `pet.export`, `pet.gallery`, `pet.generate`, `pet.generate.status`, `pet.hatch`, `pet.info`, `pet.info.meta`, `pet.remove`, `pet.rename`, `pet.scale`, `pet.select`, `pet.thumb` |
| ping | `ping` | — |
| plugins | `plugins.list` | `plugins.catalog.lookup`, `plugins.manage` |
| preview | — | `preview.restart` |
| process | `process.kill`, `process.list`, `process.stop` | — |
| profiles | `profiles.create`, `profiles.describe`, `profiles.list` | `profiles.configure`, `profiles.get_asset`, `profiles.set_asset` |
| project | — | `project.facts` |
| projects | `projects.create`, `projects.for_cwd`, `projects.get`, `projects.list`, `projects.set_active`, `projects.update` | `projects.add_folder`, `projects.archive`, `projects.delete`, `projects.discover_repos`, `projects.project_sessions`, `projects.record_repos`, `projects.remove_folder`, `projects.set_primary`, `projects.tree` |
| prompt | `prompt.submit` | `prompt.background`, `prompt.btw` |
| reload | `reload.mcp` | `reload.env` |
| request | — | `request.answer` |
| rollback | `rollback.diff`, `rollback.list`, `rollback.restore` | — |
| session | `session.activate`, `session.active_list`, `session.archive`, `session.close`, `session.compress`, `session.context_breakdown`, `session.create`, `session.delete`, `session.events.since`, `session.export`, `session.history`, `session.interrupt`, `session.list`, `session.most_recent`, `session.redirect`, `session.resume`, `session.status`, `session.steer`, `session.title`, `session.usage` | `session.branch`, `session.branch_stored`, `session.branch_whole`, `session.control`, `session.control.read`, `session.cwd.set`, `session.events.stats`, `session.foreign.import`, `session.foreign.list`, `session.foreign.preview`, `session.save`, `session.set_hidden`, `session.undo`, `session.workspace.move` |
| setup | `setup.runtime_check`, `setup.status` | — |
| shared_metrics | — | `shared_metrics.desktop_daily`, `shared_metrics.desktop_dislike`, `shared_metrics.desktop_feature_use`, `shared_metrics.desktop_friction`, `shared_metrics.desktop_long_frames`, `shared_metrics.desktop_onboarding`, `shared_metrics.set`, `shared_metrics.slash_command`, `shared_metrics.startup_latency`, `shared_metrics.status`, `shared_metrics.update_run` |
| shell | `shell.exec` | — |
| skills | `skills.reload` | `skills.manage` |
| slash | `slash.exec` | — |
| spawn_tree | — | `spawn_tree.list`, `spawn_tree.load`, `spawn_tree.save` |
| subagent | — | `subagent.interrupt`, `subagent.list`, `subagent.roster`, `subagent.steer`, `subagent.tail` |
| subscription | — | `subscription.change`, `subscription.preview`, `subscription.resume`, `subscription.state`, `subscription.upgrade` |
| system | `system.battery` | — |
| terminal | — | `terminal.resize` |
| tools | `tools.list`, `tools.show` | `tools.configure` |
| toolsets | `toolsets.list` | — |
| usage | — | `usage.bars` |
| vault | — | `vault.add`, `vault.list`, `vault.lock`, `vault.preview.fill`, `vault.remove`, `vault.source.set`, `vault.sources`, `vault.unlock` |
| verification | — | `verification.status` |
| voice | — | `voice.record`, `voice.toggle`, `voice.tts` |
| wake | — | `wake.feed`, `wake.pause`, `wake.resume`, `wake.start`, `wake.status`, `wake.stop` |

**Native-only names advertised by Mercury.** `clarify.respond`, `prompt.cancel`, `prompt.receipt`, `prompt.replace_queued`, `prompt.resolve_unknown`, `runtime.describe`, `session.info`, `session.mutate`.

**Outstanding native-only names.** `a2a.forward`, `bot_relay.cancel`, `bot_relay.settle`, `command.observe`, `cron.cancel`, `cron.recover`, `cron.status`, `cron.submit`, `kanban.run`, `prompt.steer_queued`, `rollback.session_diff`, `session.account_usage`, `session.automation`, `session.detach`, `session.prune`, `session.stats`, `session.transcript`, `worker.adopt`, `worker.persist`, `worker.register`.

**Mercury methods outside the stock lists.** `bots.list`, `bots.open`, `catalog.archive_inactive`, `catalog.bot.delete`, `catalog.session.delete`, `catalog.session.move_pin`, `catalog.session.set`, `command.complete`, `cron.chat`, `cron.trigger`, `gateway.ping`, `groups.delete`, `groups.get`, `groups.open`, `groups.update`, `memory.provider.set`, `memory.providers`, `messaging.bind_conversation`, `messaging.bind_provisioned_destination`, `messaging.profile.enable`, `messaging.profile.enrollment_begin`, `messaging.profile.enrollment_complete`, `messaging.profile.pair`, `messaging.profile.pending_pairings`, `messaging.profile.policy`, `messaging.profile.settings`, `messaging.profile.unpair`, `messaging.resolve_delivery`, `messaging.restore_route`, `messaging.send`, `messaging.status`, `messaging.wake_target`, `plugins.memory.archive_search`, `plugins.memory.source_read`, `plugins.memory.sync`, `prompt.resume_parked`, `provider.get`, `provider.set`, `rpc.discover`, `session.search`, `session.search.rebuild`, `skill.protect`, `skill.review.approve`, `skill.review.get`, `skill.review.list`, `skill.review.reject`, `teams.apply`, `teams.audit`, `teams.initialize`, `teams.pending`, `teams.policy`, `teams.status`, `telegram.connect`, `telegram.disconnect`, `telegram.resolve_delivery`, `telegram.send`, `telegram.status`.

### Teams scopes and Group Chats

| Workflow | Mercury action and scope | Status |
| --- | --- | --- |
| General and project session listing, replay, transcripts and turns | Session view and use in the catalog-derived General or project scope | Present |
| Bot roster and canonical Bot Chat | Session view in the stable Bot scope. Creating the first chat also needs Create Session | Present in `bots.list`, `bots.open`, and the session methods |
| Group listing, canonical transcript and posting | Session view and use in the durable Group scope. Creating the first chat also needs Create Session | Present in `groups.list`, `groups.get`, `groups.open`, and the session methods |
| Create a group | `mercury.create_group` in General and view access to each selected bot | Present in `groups.create` |
| Edit group name and membership | `mercury.edit_group` in the group and view access to each selected bot | Present in `groups.update` |
| Delete a group | `mercury.delete_group` in the group. The host archives the existing transcript | Present in `groups.delete` |
| Stock group peer invitations, replication, retries, and room controls | Future ports need independently verified peer and destination scopes | Later parity |
| Desktop clipboard, composition, and presentation | Client-local effects | Client-local |
| Agent delegation and worker authority | Agent-authority operations | Outside Teams parity |

The operation catalog maps aliases and nested payloads to grants. The Mercury group workflows use the gateway's registered bots and existing durable group IDs. Stock group schemas for peer invitations and replication require additional implementation. [Mercury action catalog](crates/gateway/src/teams/actions.rs) · [Teams scope checks](crates/gateway/src/teams.rs) · [Roster operations](crates/gateway/src/roster_sessions.rs)

`commands.catalog`, `command.resolve` and `slash.exec` cover commands that plugins register, not the stock built-ins. Usage and context figures are estimates. `i18n.languages` reports English, the app's only language.
