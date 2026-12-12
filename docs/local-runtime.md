# Local runtime and recovery

[Mercury documentation](INDEX.md)

## Purpose

Identify the process, account settings and profile files relevant to a local chat, and recover without repeating a possibly completed action.

## Overview

Run the app using [the platform instructions](../README.md#build-from-source). The desktop selects a profile and discovers or starts its local gateway. Use [the gateway guide](../crates/gateway/README.md#run) for a headless owner and [connection instructions](../crates/gateway/README.md#connect) for client authentication. Start a test owner with a disposable data directory when trying changes.

## Configuration and data

| Surface | How to find it |
| --- | --- |
| Active account and model | Choose an account in **Settings → Providers → Accounts** and the model in the chat picker. For a headless owner, the [gateway startup reference](../crates/gateway/README.md#run) documents `HERMES_RUST_BASE_URL`, `HERMES_RUST_MODEL`, `HERMES_RUST_API_KEY`, and `--token-file`. |
| Profile root | Gateway `--data-dir` selects a catalog. `HERMES_RUST_DATA_DIR` overrides [the default data directory](../crates/engine/src/history.rs) for a test process. Share neither the gateway token nor account keys in a bug report. |
| Local chat data | [Storage and concurrency](../crates/library/README.md#storage-and-concurrency) shows `mercury.db`, session attachments and draft files, and how older JSON files migrate. |
| Backups | The desktop [backup screen](../crates/desktop/src/backup.rs) previews native backups before restoring them through [the library](../crates/library/src/native_backup.rs). A restored chat keeps each message's original send time, including across a later backup and restore. |

## Choose an SSH profile

In **Settings → Gateways → SSH**, leave **Remote profile** blank to use the remote machine's default selection. Enter a profile ID to launch that profile with the stock CLI's profile flag. An explicit **default** selects its default home. Both save actions check the name. The launch trims spaces and converts ASCII letters to lowercase. Use 1–64 ASCII letters, digits, hyphens or underscores, starting with a letter or digit. The CLI reserves **hermes**, **test**, **tmp**, **root** and **sudo**.

## Run independent MCP calls on one HTTP session

In the calling profile's `agent-settings.json`, add the server's exact configured URL under `mcp_server_settings`. Enable overlap for an HTTP server whose tools can run independently and whose session runs without sampling or elicitation.

```json
{
  "mcp_server_settings": {
    "https://tools.example.com/mcp": {
      "supports_parallel_tool_calls": true,
      "sampling": { "enabled": false },
      "elicitation": { "enabled": false }
    }
  }
}
```

Mercury connects and discovers tools before sending the batch. It checks permission and approval for each call, then runs consecutive approved calls to the same negotiated Streamable HTTP session together. Each result belongs to its original call and appears in the model's call order. The default, legacy SSE, stdio, and sessions using sampling or elicitation execute serially.

## Choose which of a server's tools the agent can use

Under the same `mcp_server_settings` entry for the profile's MCP server, `tools` limits the tools the agent sees and can call. Use the server's own tool names, either exact or as `*` and `?` patterns. `include` keeps only the matching tools, and an empty list keeps none. `exclude` drops the matching tools. When both are set, `include` decides.

```json
{
  "mcp_server_settings": {
    "https://tools.example.com/mcp": {
      "tools": { "exclude": ["delete_*"] }
    }
  }
}
```

A filtered tool is left out of the next turn's tool list, and a call to it fails as an unknown tool. Changing the filter during a turn invalidates the old connection for subsequent tool calls.

### MCP resources and prompts

Mercury offers `list_resources` and `read_resource` on servers that advertise resources. Servers that advertise prompts get `list_prompts` and `get_prompt`. A server can offer either without a tools service. Use the returned `nextCursor` as `cursor` to request another page.

These tools use the server prefix, approvals and filters above. For example, exclude `read_resource` to keep that tool out of the profile. A server's own named tools take priority on name collisions and count first toward the 128-tool limit.

## Diagnose a gateway startup failure

Open **Settings → Gateways** and select the **Local** connection. If **Start** fails, check whether the profile directory and owner lock are accessible. The launcher waits up to 15 seconds for the control endpoint. Check for an existing owner of the same profile before retrying.

Run the [gateway command](../crates/gateway/README.md#run) against a disposable profile in a terminal to read startup errors directly. A bind failure names the attempted address and keeps the OS socket error. When another profile's own Mercury owner in the same profile store holds that address, the message names its profile and readiness state; retrying cannot succeed until that owner stops or drains. The store is searched (up to 32 candidate homes in sorted path order) from a named profile's home and from the default profile's home alike. When the listener belongs to a shared `gateway host`, the message names the host, because draining one of its profiles leaves the listener bound: stop the host process instead. A plain occupied-address message means the listener is unrelated or could not be verified.

## Check or stop the local gateway after closing the app

The profile gateway can keep running after you close the last window so it can finish turns, serve other clients, and run configured jobs. The installed Windows app can show its status and drain it from PowerShell. Use the same Windows account and sign-in session you used for Hermes. If you started Hermes as administrator, open PowerShell as administrator too.

```powershell
$hermes = Join-Path $env:LOCALAPPDATA 'Programs\Hermes Rust\Hermes.exe'
& $hermes gateway status | Out-Host
& $hermes gateway drain | Out-Host
```

Use the actual installation path if you installed elsewhere. Without `--data-dir`, the commands target the default local profile. For a named profile or custom data directory, add `--data-dir $profile` before the pipe in both commands. Use the directory shown under **Settings → Gateways → Local** as the value of `$profile`. The drain command gives running work time to settle and prints confirmation when the gateway has released the profile.

## Recover a chat without resending

Reconnect to the same profile and open the existing chat. If replay reports a gap, fetch the saved history again. Native clients can look up an accepted request with `prompt.receipt` using the original admission ID. If the outcome is `unknown`, reconcile possible external effects before settling the receipt. Use the current execution generation with `prompt.resolve_unknown` to settle the admission and let queued work proceed. [Gateway recovery contract](../crates/gateway/README.md#persistence-and-limits)

A moved profile can reopen a chat whose private workspace path no longer exists. An existing external working directory remains attached. Once a remote session reports its model, the composer and context meter use that model's capabilities. Edits to reasoning and generation options apply to the gateway session while preserving its model, provider group, and unrelated options.

If the gateway reports `session_busy`, identify the process still holding the conversation, then close it gracefully. Protect the existing profile and try a disposable profile to distinguish setup problems from corrupt or unreadable saved state.

## Configure child agent routes and background work

In the profile's `agent-settings.json`, define named inference routes and the roles that can use them. A route can inherit the chat's backend, choose a saved endpoint with `endpoint:<id>`, or select a managed account with `account:<id>`. Set `allow_profile_fallbacks` on a role to use the profile's existing delegation fallback chain. Each child uses the parent's workspace and a tool grant no broader than its parent's.

```json
{
  "delegation": {
    "default_role": "research",
    "routes": {
      "quick": { "provider": "chat", "model": "your-model-id" }
    },
    "roles": {
      "research": {
        "routes": ["parent", "quick"],
        "max_depth": 1,
        "max_concurrent": 2,
        "max_turns": 5,
        "timeout_seconds": 120,
        "max_output_tokens": 2048,
        "allow_background": true,
        "terminal_tools": false
      }
    }
  }
}
```

Foreground delegation returns the children's answers in task order. Children with depth remaining can delegate within their role and wait for the results. With `background: true`, the conversation's turn returns task IDs while permitted children keep running. A background child declines requests that would need interactive tool approval. The parent can use the tool's `status` and `cancel` actions, and the owner can use `delegation.list` and `delegation.cancel` on the attached conversation. Supply a task ID to cancel only that child, or a delegation ID to cancel its batch.

Reopening the conversation restores the saved child statuses and results. An owner restart marks unfinished children as interrupted so their previous work can be reconciled.

## Related docs

- [How a chat runs](architecture.md)
- [First chat](first-chat.md)
- [Local gateway protocol and limits](../crates/gateway/README.md#persistence-and-limits)

## Notes

An explicit Stop or a gateway shutdown changes the work that can still run. Follow the stored receipt when diagnosing a restart.
