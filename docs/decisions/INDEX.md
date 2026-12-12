# Mercury architecture decisions

[Mercury documentation](../INDEX.md)

These records explain why Mercury uses its current ownership and process boundaries. The linked architecture and reference pages describe current behavior.

| Decision | Status | Current owner |
| --- | --- | --- |
| [0001 – One gateway owner per profile](0001-one-gateway-owner-per-profile.md) | Accepted | [Gateway and profile lifecycle](../architecture.md#send-run-and-save) |
| [0002 – Native SQLite owns committed chat state](0002-native-sqlite-chat-state.md) | Accepted | [Storage and concurrency](../../crates/library/README.md#storage-and-concurrency) |
| [0003 – Run each Python plugin in its own host process](0003-python-plugin-host-process.md) | Accepted | [Python host protocol and runtime](../../crates/python-host/README.md) |
| [0004 – Saved gateways are a catalog, not a single selection](0004-saved-gateway-catalog.md) | Accepted | [Docs](0004-saved-gateway-catalog.md) and [desktop parity](../../FEATURE_PARITY.md) |

Add a numbered record when a change establishes or replaces a durable ownership, state, or process boundary. Link both records when a decision is superseded.
