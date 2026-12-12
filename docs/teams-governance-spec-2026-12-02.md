# Teams and gateway governance

[Mercury](../README.md)

## Purpose

People should be able to sign in to a shared Mercury gateway with their own identities, work in the General, project, bot, and group scopes they are allowed to use, and lose that access immediately when an administrator revokes it. The same Teams role should control Mercury operations and the associated REL permissions where Reliquary is enabled. Mercury currently has one gateway owner per running profile, existing owner sign-in, and a local Bot and Group roster. [Gateway ownership](../ONE-GATEWAY-HERDR-PLAN.md) · [Gateway API](../crates/gateway/README.md)

## Overview

Ship stock Mercury OAuth sign-in and a stock **Teams** plugin in its own Rust crate. OAuth belongs to the stock gateway. Teams adds member enrolment, scoped roles and the management UI. The role and its assignment are stored once in the profile database described in the companion `reliquary-governance-spec-2026-12-02.md` in Reliquary.

Teams embeds the Reliquary governance library and works with another memory provider or memory off. With Reliquary enabled, show the REL controls, use the same policy catalog, and pass a verified login binding to the Reliquary service. That service authorizes registered PHYs and holds protected REL keys. Other providers continue through their own memory interfaces.

### Components and call direction

| Owner | Interface and responsibility |
| --- | --- |
| Gateway auth | Verify owner or member identity, issue and revoke Mercury sessions, and bind the authenticated actor and profile to HTTP, WebSocket and native request context. Use Teams for member admission when installed and enabled. |
| `crates/plugins/teams` | Manage members, role definitions, scoped assignments and delegated limits through the shared governance library. Register the Mercury action catalog, resolve policy checks, and publish committed policy changes. Expose Teams management through trusted gateway operations. |
| Gateway and Library | Resolve server-owned scope IDs from sessions, projects, the Bot registry, groups and authenticated adapter routes. Enforce action and resource permissions at admission and effect boundaries. Preserve transcript and capture ownership. |
| Native Reliquary integration | Bind the authorized host scope to its REL and a verified registered PHY. Use Reliquary's governed service APIs for the protected owner. Forward source and delivery state through the existing capture, recall and deletion machinery. |
| Desktop and WebUI | Manage login and selected gateway, render authorized scopes and Teams controls, and remove views and local cached data on revocation. Desktop supports independent simultaneous connections from a Gateways view. |

The gateway calls Teams at the human authorization boundary. Teams uses the governance library without depending on the memory plugin. The memory integration calls Reliquary for owner operations. Desktop, WebUI, model tools, and messaging adapters use the same gateway authorization for their actor and resource. [Stock plugin assembly](../crates/gateway/src/stock_plugins.rs) · [Current connections UI](../crates/desktop/src/connections/mod.rs)

## Login and membership

- **Owner bootstrap.** The existing trusted local setup flow enrols one verified OAuth identity as gateway owner. Normal stock Mercury sign-in admits that owner even without Teams. Preserve supported private owner and local control entry points. A remote member always uses a subject-bound login and scoped session.
- **Desktop OAuth.** Start with Google using Mercury's project-owned Desktop registration. Desktop starts the selected gateway's one-use challenge, opens the provider's system-browser flow with authorization code and PKCE, and receives the loopback response. Bind state and nonce to the request. The gateway checks the signed identity token's issuer, audience, signature, expiry, and challenge binding. Bind the account to issuer and subject and issue Mercury's own revocable session. Use trusted HTTPS for remote sign-in. Gateway owners use the shared Desktop registration at setup.
- **WebUI.** Offer an Open Mercury Desktop action. Bind the request to the initiating browser session and gateway origin. After the user signs in and approves in Desktop, the gateway lets that browser redeem its one-use approval for a normal web session. Keep credentials and reusable tokens out of URLs.
- **Members.** When Teams is enabled, let an authorized administrator approve a verified account, link an existing or explicitly registered PHY for Reliquary use, and grant roles and scopes. The gateway issues a member session after enrolment. A Mercury-only member can access granted gateway resources. REL access requires the matching registered PHY.
- **Reliquary handoff.** Teams hands Reliquary short-lived proof of the existing Mercury login over the trusted host connection. Reliquary resolves the member and registered PHY from the profile policy. Standalone Inspector and CLI sign-in use Reliquary's companion OAuth service. A governed REL's policy and keys remain available from its Reliquary service when Mercury is shut down.

Use the gateway's existing session and ticket machinery for transport and reconnect with member identity added to the authenticated context. Keep private owner trust distinct from scoped member authority on legacy and native transports. Revalidate on refresh, new tickets and reattach. Keep gateway and profile bindings on every usable credential. Base sign-in, team delegation and Reliquary service authentication have separate operation checks. [Current gateway auth](../crates/gateway/src/auth.rs)

## Scope and role behavior

| Scope | Session and memory routing |
| --- | --- |
| General | Filter and admit to the General session scope and its REL in the selected gateway profile. |
| Project | Use the durable project ID and the existing session assignment and capture binding. Project access is granted individually. |
| Bot | Resolve the roster chat's stable bot registration. Read from and capture to that bot's existing dedicated REL. Use the same REL the bot has as its own persistent profile. |
| Group | Use a durable group ID or a verified messaging route bound to that group. Give each group its own REL with Reliquary enabled. The connected gateway's Group Chats view lists the groups the member can access and opens their authorized transcripts. |
| Additional messaging scope | Bind a room, thread or DM to its verified host scope and stable REL registration where supported. Preserve each scope's own audience. |

Basic **Access** grants session list, search, viewing and participation in the selected scope and the corresponding REL access by default. Teams applies the REL grant through Reliquary governance as part of the same policy update. Restrict optional fine-grained browse, recall and exact source controls where configured. Resolve actual resource identities on the server and filter collections before returning them. A session ID, selected UI scope, project name or existing attachment is only a locator. [Session and project catalog](../crates/library/src/lib.rs)

Use one role record and explicit scoped assignments. **Create Roles**, **Edit Roles**, and **Assign Roles** are independent. Delegated role operations are limited to configured lower tiers and scopes. The shared governance check rejects changes to the delegate's role assignments, held role definitions, or effective permissions. Editing or retiring a role applies to all affected assignments when saved. Membership administration, gateway settings and REL edits are separate operations that can be granted in roles.

### Bot Chat and Group Chats

The merged persistent profiles feature already gives each enrolled bot its own REL. The roster opens a Bot Chat in the current gateway's catalog under that bot's profile, and the current native memory paths explicitly skip it. Resolve a server-owned bot capture binding when opening or creating that roster chat. Use that binding for native recall, source validation, completed-turn capture, and later source removal. Reuse the existing bot REL owner and registration. Existing roster transcripts stay in their catalog. Capture future turns on that binding. [Persistent profiles](../crates/gateway/README.md#reliquary-ego) · [Current turn guard](../crates/gateway/src/profile_memory.rs)

Reuse the local Group Chats layout with gateway-backed authorized list, create, open, transcript and message operations. Bind group capture and recall to the group's REL using its stable ID. Grant human group access from Teams policy. Use the existing bot roster as messaging configuration. Preserve source identity on edits and apply normal delete and rewind reporting to the bound REL. Archiving leaves accepted knowledge available. [Group catalog](../crates/library/src/bots.rs) · [Group Chats UI](../crates/desktop/src/bots.rs) · [Source change handling](../crates/gateway/README.md)

For all turns, Core recall uses the active PHY plus the RELs that are in scope for the active REL and accessible to that PHY. Apply this to RAG hints, regular recall, Context packages and exact source reads. PHY writes use the existing capture rules. The gateway verifies the requesting person's permissions on the operation and scope throughout the turn.

## Permission catalog and parity

Use permission umbrellas in the role editor and make their underlying actions independently grantable. Map operations at their effect boundary, including methods with an action payload. In particular, a status view conveys different authority from a mutation exposed by the same method. Link aliases and transports to the same operation check. Integration coverage is against Mercury's actual dispatch inventory and the pinned Hermes OpenRPC action inventory. [Current method inventory](../FEATURE_PARITY.md#gateway-contract-inventory) · [Pinned Hermes OpenRPC contract](https://github.com/NousResearch/hermes-agent/blob/a428f5344f777ccafe389c79d5b09384abef1437/apps/shared/src/gateway-contract.openrpc.json)

### Current Mercury RPC coverage

The table covers all 104 statically advertised methods from the gateway and profile dispatch tables on the checked-out Mercury baseline. Dynamic registered messaging and plugin actions, REST handlers, and local UI operations follow the same catalog.

| Umbrella | Underlying permission checks and current methods |
| --- | --- |
| Gateway discovery and context | Minimal public discovery for `ping` and `gateway.ping`. Gate profile and runtime details behind admission for `rpc.discover`, `runtime.describe`, `gateway.capabilities` and `client.capabilities`. Filter command and diagnostic discovery by supported capabilities and current grants. |
| Session Access and participation | Scope admission, creation, own attachment lifecycle, listing, transcript, live state, replay and submitting turns through `session.create`, `session.resume`, `session.activate`, `session.list`, `session.active_list`, `session.history`, `session.info`, `session.status`, `session.events.since`, `session.close`, `session.most_recent`, `session.context_breakdown`, `session.usage`, `prompt.submit` and `prompt.receipt`. Search and exact source reads resolve the same scope. |
| Turn and session controls | Individually grant **Cancel**, **Interrupt**, **Edit Queued Input**, **Steer**, **Redirect**, **Clarify**, **Resolve Unknown**, **Resume Parked**, **Rename**, **Set Model**, **Rewind**, **Pin Session**, **Archive**, **Delete**, and **Compress**. Cover `prompt.cancel`, `session.interrupt`, `prompt.replace_queued`, `session.steer`, `session.redirect`, `clarify.respond`, `prompt.resolve_unknown`, `prompt.resume_parked`, `session.title`, `session.mutate`, `catalog.session.set`, `catalog.session.delete`, `catalog.archive_inactive`, `session.archive`, `session.delete` and `session.compress`. Check every supplied flag and every affected target in a bulk action. |
| Profile, project, bot and group management | Grant **View Profile**, **Create Profile**, **View Project**, **Create Project**, **Edit Project**, and **Select Project** separately. Bind `profiles.describe`, `profiles.list`, `profiles.create`, `projects.for_cwd`, `projects.get`, `projects.list`, `projects.create`, `projects.update` and `projects.set_active`. Use **View Bots** for `agents.list` and **Delete Bot** for `catalog.bot.delete`. Cover bot create/edit and group create/edit/delete individually when exposing their current local controls through the gateway. Group viewing and posting use group Access. |
| Approvals, files, terminal and rollback | Distinguish **View Approvals**, **Respond to Approval**, **Attach Files**, **Browse Workspace Paths**, **Run Shell**, **List Processes**, **Stop Process**, **Kill Process**, **View Snapshots**, **View Diffs**, and **Restore Snapshot**. Cover `approval.pending`, `approval.received`, `approval.respond`, `file.attach`, `complete.path`, `shell.exec`, `process.list`, `process.stop`, `process.kill`, `rollback.list`, `rollback.diff` and `rollback.restore`. File and process targets must resolve to the permitted workspace or admitted session. |
| Models, configuration and diagnostics | Use separate **View Model Options**, **Invoke Model**, **Read Configuration**, **View Diagnostics**, **View Setup**, **Check Runtime**, and **View System Status** checks for `model.options`, `llm.oneshot`, `config.show`, `insights.get`, `setup.status`, `setup.runtime_check` and `system.battery`. Provider and credential writes exposed through settings receive explicit grants. Redact secret values in read responses. `i18n.languages` is safe static discovery. |
| Commands, tools, plugins, skills and memory | Gate `commands.catalog`, `command.resolve`, `tools.list`, `toolsets.list`, `plugins.list`, `mcp.servers.list` and `memory.providers` as authorized discovery. Classify `slash.exec` by the resolved command and its effect. Use separate grants for `reload.mcp`, `skills.reload`, `memory.provider.set` and `plugins.memory.sync`. `plugins.memory.archive_search` requires scope Access and appropriate REL read grants. Classify plugin and settings edits by the specific managed capability. |
| Routines | Split **View**, **Create**, **Pause**, **Resume**, **Delete**, and **Run** routines by `cron.manage` action. Gate `cron.chat` and `cron.trigger` by the effect and destination. Check delivery routes independently from access to job configuration. |
| Messaging and integrations | Separate **View Connector State**, **View Settings**, **Connect**, **Disconnect**, **Send**, **Resolve Delivery**, **Restore Route**, **Bind Conversation**, **Bind Destination**, **Wake Target**, **Enrol Connector**, **Enable Connector**, **Edit Route Policy**, **Pair**, **View Pairings**, and **Unpair**. Cover `telegram.status`, `telegram.connect`, `telegram.disconnect`, `telegram.send`, `telegram.resolve_delivery`, `messaging.status`, `messaging.resolve_delivery`, `messaging.restore_route`, `messaging.bind_conversation`, `messaging.bind_provisioned_destination`, `messaging.wake_target`, `messaging.send`, `messaging.profile.settings`, `messaging.profile.enrollment_begin`, `messaging.profile.enrollment_complete`, `messaging.profile.enable`, `messaging.profile.policy`, `messaging.profile.pair`, `messaging.profile.pending_pairings` and `messaging.profile.unpair`. Split the dynamic stock adapter methods by list, create and edit. |
| Governance and owner operations | Grant membership review, enrolment and removal, role administration, scope and PHY binding, audit read, backup and restore, and gateway control individually. Keep trusted owner bootstrap and key recovery at their owner-local boundaries. |

Cover authenticated REST profile, sidebar, session and message reads with the same scope checks. File upload, host terminal, native ticket minting, WebSocket subscriptions and replay, adapter webhooks, and plugin RPC or HTTP capabilities go through their respective action checks. Treat raw access to profile files, credentials and unrestricted shell or terminal execution as trusted host administration. For ordinary member commands, enforce scope on workspace file access and each tool effect. Expose member shell execution only with an execution boundary that keeps it inside the granted resources and away from the policy, key and service files. Working directory alone is insufficient. Verify that tool calls, direct RPC, local APIs and approval paths apply the same human authorization rules. [RPC dispatch](../crates/gateway/src/lib.rs) · [Profile dispatch](../crates/gateway/src/methods.rs)

### Hermes parity work during the project

Use the 294 unique method names across the stock v0.23.5 contract and its canonical section as the comparison list. For every method or nested operation, record its Mercury action, scope, and status in the existing parity inventory. Mark each action as present, a port in this project, later parity, client-local behavior, or outside the project for agent-authority work. Port the behavior and its permission together. An alias inherits the effect's policy. Deny access to unclassified server effects.

| Parity area | Action granularity to retain |
| --- | --- |
| Sessions and workspaces | Attach, search, history and replay access, branch, import, export, save, edit, archive, hide, prune, rewind, attachments, workspace folders, repository discovery, and each live turn control. Hermes workspace cwd operations do not change a Mercury session's security scope. |
| Groups, bots and messaging | List, open, create, rename, remove, post, approve, retry, stop, transfer attachments, edit connector rules and pairing, and manage gateway-backed group roster and scope access. Deliver missing operations required for the agreed Group Chats and roster workflows in this project. |
| Runtime and configuration | Model and account view/use/edit, configuration read/write, setup and diagnostics, usage and billing, provider connections, vault operations, and profile credentials or assets. Gate Gateway controls and privileged external effects individually. |
| Automation and integrations | Each routine and webhook action, MCP list/add/test/remove/OAuth actions, plugin list/install/configure/reload/remove, skills and tool configuration, terminal and process control. |
| Client and media capabilities | Inventory client-local settings and presentation. Authorize server-side file, browser, media and other requests by their effect. Agent-to-agent delegation and agent authority belong outside this project. |

Govern all existing Mercury entry points and the new Teams workflows in the first integration. Track wider parity against the stock inventory as feature ports in this project. The Teams release gate exercises implemented operations and the gateway workflows required for Teams. [Backend parity plan](../BACKEND_PARITY_PLAN.md)

### Archive search and source reads

Desktop uses the selected gateway for Archive commands in an authorized chat. The gateway resolves the REL from the stored audience and capture binding. The registered PHY needs scope access and the REL's Archive search grant. General and project chats can include their authorized related scope with `/archive-tree`. Bot and Group searches stay in their own RELs. Each result must still belong to a permitted native chat whose source binding matches and whose rewind or deletion has reached Reliquary. Archiving keeps settled evidence searchable. Exact Archive and Echo reads use the corresponding grants and current copied source receipt. Search and source read responses use the same policy publication fence as recall.

## Revocation and recovery

A membership or role save commits in one policy revision. Immediately block new work under revoked grants, notify connected clients, remove affected resources from lists, close open views and subscriptions, and invalidate cached views for that gateway and member. Revalidate the human grant before dispatching a new protected effect and again before returning a result or committing a protected local effect. Discard late responses or events when the grant is gone. Use the existing cancelled-session mechanics for full revocation, and apply the same policy to REST, native clients, WebUI, tool delivery and REL requests. [Existing cancellation](../crates/gateway/src/auth.rs)

Removing a member revokes their sessions and tickets, kicks them out of that gateway and prevents reconnect. Turning off Teams withdraws all access established through Teams, including its Reliquary handoffs. Stop protected publication to those parties under the shared policy even if the Reliquary service remains up. Desktop clears displayed history and search results on a policy revision. Local drafts are shown again only after the gateway reauthorizes the chat. Sign-out and full membership withdrawal remove the corresponding local gateway cache. The trusted owner retains the stock access path. Startup loads the current profile policy before admitting member traffic. Scheduled work acting on a member's behalf rechecks that member's authority on dispatch. Keep held queued work on its existing durable recovery path. The governance profile backup and restore rules come from the Reliquary spec.

## Stock Hermes workaround

Use stock named profile routes for distinct audiences. Map verified room, thread and DM routes to isolated profiles and their RELs where the installed plugin can verify capture. Keep the default route and operator dashboard scoped to their intended audience. Membership admission comes from the messaging host's authenticated ingress and route rules. [Stock Hermes profile routing](https://github.com/NousResearch/hermes-agent/blob/a428f5344f777ccafe389c79d5b09384abef1437/website/docs/user-guide/multi-profile-gateways.md#routing-shared-bot-chats-to-profiles-profile_routes)

Qualify this on a disposable stock Hermes setup with two audience routes and an unmatched message. Check session search isolation, the actual captured turn and owner, and refusal to disclose across audiences. The checked-in stock Reliquary fallback currently requires a local owner turn for its attribution proof. Audit the installed plugin's actual messaging admission path as part of this test. Record any missing stock messaging evidence and keep support claims to the routes that pass. Any protected REL use also requires an installed client capable of its governance and container format. This qualification uses stock hooks and informs the Hermes deployment notes.

### Stock Hermes qualification

At stock Hermes `a428f5344f777ccafe389c79d5b09384abef1437`, direct routing selected the two fixture audiences and sent the unmatched message to the default profile. All eight stock ingress and session-search fixtures passed. They prove scope isolation for routed secondary profiles and confirm that default and operator search can include other profiles. Keep the default route restricted to trusted operators.

The disposable capture probe loaded checked-out Reliquary Hermes source at `afc528fca3ce39fb063c729dc9cfd240ca8bfda6`. Telegram and Discord turns reached its stock owner fallback, which refused them before capture. This pinned combination qualifies for routed transcript isolation. REL capture and governed REL access require a host and plugin that can establish the matching source and governance contracts.

## Implementation plan and compatibility

| Work | Depends on | Deliverable |
| --- | --- | --- |
| M1. Stock gateway identity | — | Add owner-only OAuth, credential and challenge binding, Desktop initiation and WebUI handoff. Keep the current supported local owner flows. |
| M2. Teams policy and operation coverage | M1, Reliquary R1 | Add the Teams crate, role and member controls, authorization around the current action catalog, revision notifications and revocation. Cover deployments with memory disabled or another provider. |
| M3. Scoped gateway workflows | M2 | Add simultaneous Desktop gateway connections and scope-filtered General, project, Bot and Group views. Port required group and roster operations with their grants. Update the Hermes parity inventory. |
| M4. Native Reliquary integration | M2, M3, Reliquary R3 | Use the same policy profile, pass verified login identity, bind the roster Bot Chat to its enrolled REL and Groups to their own RELs, and reach the governed service at a matching Reliquary development pin. Preserve capture, recall, evidence and delete/rewind behavior. |
| M5. Integration and stock qualification | M4, Reliquary R4 | Pin the verified Reliquary revision, run the end-to-end fixture and normal Mercury build gates, update operator and client docs, and record the stock Hermes routing result. |

The compatibility boundary covers existing gateway clients and persisted Mercury catalogs, roles from the new policy database, and plain Reliquary 2.1 installs. Add opt-in teams admission beside the existing trusted owner entry points. Preserve session IDs and existing project bindings. Update each protected entry point to the final human authorization contract once. The integration branch may carry unexposed intermediate Teams and memory changes until the final gate. Release supported clients together for the Teams workflow.

## Focused verification and completion

1. **Sign in and connect.** Use a disposable gateway and loopback OAuth fixture. Enrol the owner, approve one member, and attach two gateways in Desktop. Exercise the WebUI approval handoff, a wrong-gateway or replayed login, and the build without Reliquary. Verify gateway controls remain usable with a non-Reliquary memory provider.
2. **Role and scope checks.** Give two members different General, Project, Bot and Group scopes. Exercise list, search, attach, turn submit and one sensitive operation through the real gateway. Verify scope filtering on HTTP and WebSocket, granular role delegation and denial of precedence or self-edits. Check that every current dispatch path classifies its effect. Reuse existing profile and adapter fixtures for grouped operations.
3. **Revoke during work.** Stall a scripted reply, revoke its scope, and check that the view disappears, a late result is fenced and other granted scopes still work. Remove membership, then disable Teams with another member connected. Check disconnect and reconnect refusal at Mercury and the Reliquary service.
4. **Native capture and recall.** On the same disposable profile, seed the bot's existing REL, open its roster Bot Chat, recall the Memory, and capture a turn into that owner. Open a Group Chat with its own REL and verify authorized capture there. Verify another group's scope is refused, that recall uses the authorized PHY and REL scope, and that delete or rewind is applied to the bound owner. Use the same fixture to verify Archive search and exact source reads before and after archive, revocation and deletion. Reopen the governing Reliquary service from Inspector or CLI with Mercury stopped. [Governed gateway fixture](../crates/gateway/src/auth/mercury/governed_tests.rs)
5. **Hermes deployment proof.** Run the focused routing and capture check above. Record the tested Hermes and installed plugin revisions, the observed owner bindings and the access limitations.

Complete with the approved dependency direction, the current gateway action classifier coverage, the governing service acceptance, and the normal Mercury locked builds and relevant documentation checks. Use disposable files and scripted inference for acceptance. Test production OAuth registration as a sign-in check during release preparation.

## Out of scope

Session transfers between projects, per-session membership, agent-to-agent authority, changes to PHY capture rules, upstream Hermes changes, and inference benchmarking. Cross-project session transfer is tracked as future work. [Future work](../BACKEND_PARITY_PLAN.md)

## Related docs

- [Gateway API and headless operations](../crates/gateway/README.md)
- [Backend parity plan](../BACKEND_PARITY_PLAN.md)
- [Mercury method inventory](../FEATURE_PARITY.md)
- [Gateway authorization fixtures](../crates/gateway/src/auth/mercury/tests.rs)
- [Desktop interaction fixtures](../crates/desktop/src/interaction_tests.rs)
- [Reliquary governance spec](https://github.com/Lokee86/Reliquary/blob/main/docs/planning/reliquary-governance-spec-2026-12-02.md)

## Notes

The scope inventory starts from the upstream Mercury gateway and stock Hermes `a428f5344f777ccafe389c79d5b09384abef1437`.

Focused Windows fixtures exercised signed owner and member sign-in, browser approval, concurrent Desktop connections, role changes and revocation during a running turn. The stock gateway loaded Teams through its assembly and passed the focused policy, OAuth and roster checks with Reliquary disabled.

The three governed gateway tests passed with Core pinned to `9c07d3d4`. The native roster fixture recalled a seeded Memory from the enrolled Bot's existing protected REL and captured new turns through Mercury into the Bot and Group RELs. It withdrew Group access while keeping the Bot source readable. Archive search found the Group's copied evidence and still found it after archive. Revocation and deletion denied the same request. Rewind removed the Group suffix, and exact reads still found the surviving source until deletion withdrew it from the protected Group REL. The fixture used a disposable service, signed loopback OAuth and scripted model replies. [Governed gateway fixture](../crates/gateway/src/auth/mercury/governed_tests.rs)

Release preparation checks the project OAuth registration and the installed Desktop browser handoff. The macOS URL receiver has an Apple-target type check. LaunchServices activation and signed package startup require macOS validation.
