# ADR-0004 – Saved gateways are a catalog, not a single selection

[Architecture decisions](INDEX.md)

- **Status** Accepted
- **Recorded** 2026-12-10
- **Owners** The desktop settings store and its Gateways page

## Purpose

Let one profile save several gateways of each kind and switch between them without losing credentials, while the rest of the desktop keeps routing from one live selection.

## Overview

The desktop routes a chat from four live fields: mode, URL, SSH host details and CA certificate. Version one of `connection.json` kept those four fields beside a `saved` array that held only names. The array had no identity, so a row was addressed by position, two rows could name the same gateway, saving a name replaced whichever row already had it, removing a row left its sealed session token on disk, and editing a saved URL either lost the sign-in or reused the previous server's token.

## Decision

Save the gateways in a registry: a list of rows, each with a stable id, a unique label, its kind, target and TLS CA, plus the id of the active row. The live selection stays as the four `Config` fields the desktop routes from, and every write keeps the active row equal to them, so a row can be shown for every state the app can be in. One file (still `connection.json`, still replaced atomically) carries both, so the two cannot disagree across a crash.

Rows are keyed the way the Hermes Agent desktop keys them: one Local, Remote and Cloud rows by their normalized URL (scheme and authority lowercased, trailing slashes dropped, path preserved because a path is case-sensitive), SSH rows by `user@host:port` and remote profile, with the default port explicit and the username kept case-sensitive. Profile names use the CLI’s lowercase form. A blank profile follows the remote selection and stays distinct from an explicit `default`. A row is validated before it reaches the list, an edit that would land on another row is refused instead of replacing it, and a save merges rows another window added since this window loaded the file, under the same duplicate and label rules. Each window applies its edits to the latest locked registry. An unrelated edit preserves deletions and additions from other windows. A conflicting edit leaves the saved row and its sign-in unchanged. Removing a row retires its token only after the registry write succeeds and no saved gateway still uses that target.

Sealed session tokens remain per URL under `connection-tokens/`. A save compares the text of the URL, not only its duplicate key, so retyping a row's path or the case of its host moves the token; retyping its server retires it, because a credential is bound to a host; and a token pasted for the new URL retires the one it replaced. Retirement happens only after the new selection has been written, so a failed save leaves the working token in place.

## Consequences

### Ownership and dependencies

The registry is desktop settings, not gateway authority. It lives in `crates/desktop/src/gateway_registry.rs`, is used only by the Gateways page, and adds no RPC or gateway state. The gateway still receives one origin per request.

### State, lifecycle, and operations

A version one file is migrated on load: its `saved` rows become rows with ids, and the live selection becomes the active row (added if it was never saved). The migrated list is written on the next save; the version one key is read and never written again. Every live selection is a row, so a tab switch, a saved row adopted by id, or the fallback after removing the row in use can never leave the selection off the list.

### Compatibility and migration

An older Mercury reads the same `mode`/`url`/`ssh`/`tls_ca` fields and ignores the new `registry` key, so a downgrade keeps working with the active gateway and loses only the extra saved rows. Per-URL token files are unchanged, so sign-ins survive the migration.

## Alternatives considered

Saving each gateway in its own file couples a row to a path that has to be listed and named, and makes one duplicate rule impossible to enforce. Keeping only the active row and letting the history supply the list loses the labels and the per-row CA choice. Extending the version-one array with more fields leaves position as the only identity and keeps the duplicate and cleanup problems.

## Verification

- `crates/desktop/src/gateway_registry.rs` covers migration, duplicate keys, validation, rename, retargeting, removal, ordering and the file round trip.
- `crates/desktop/src/connections/registry_tests.rs` (`registry_persistence_tests`, `connections_registry_tests`) covers an on-disk version one file, token move versus retirement, refusal of a colliding save, two windows merging their rows, and the fallback to this computer.

## Related docs

- [Desktop feature parity](../../FEATURE_PARITY.md)
- [Desktop behavior in the December 5 upstream batch](../../crates/desktop/FEATURE_PARITY.md)

## Notes

Review this decision if the desktop stops routing from a single live selection, or if gateways gain per-row fields that need their own storage (for example extra request headers for an access proxy).
