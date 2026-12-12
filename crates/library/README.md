# Native session library

`hermes-library` owns the desktop/gateway conversation catalog. It uses native
Rust filesystem and SQLite libraries and does not invoke the Python Hermes CLI.

```rust,no_run
use hermes_library::{HermesHistory, Library};
use std::path::Path;

let library = Library::open_default()?;
let project = library.add_project(Path::new("/chosen/workspace"))?;
library.select_project(Some(&project.id))?;
let chat = library.create_session(Some(&project.id), None)?;
let workspace = library.workspace_for_session(&chat.id)?.unwrap();
let mut session = hermes_engine::Session::open_in(&chat.directory, &workspace)?;
// Drive session.turn(...), then refresh the sidebar's title and activity:
library.touch_session(&chat.id)?;

// Only after the user chooses an existing database and a listed conversation:
let history = HermesHistory::open(Path::new("/chosen/hermes/state.db"))?;
let available = history.sessions()?;
if let Some(chosen) = available.first() {
    let result = library.import_hermes(&history, &chosen.id, Some(&project.id))?;
    // Display result.warnings and switch to result.session.
}
# Ok::<(), anyhow::Error>(())
```

## Storage and concurrency

The default root is `hermes_engine::Session::default_dir()` and can be overridden
with `HERMES_RUST_DATA_DIR`. Tests pass private temporary directories explicitly.

```
mercury.db                     # chats, gateway turn records, catalog, routines and runs (SQLite)
library.lock                   # brief cross-process catalog lock
sessions/<native-id>/
  session.lock                 # engine's exclusive conversation lock
  attachments/                 # files sent with the chat
  gateway.json, draft.txt, …   # settings and unsent text for the chat
  hermes-source.json           # imported upstream rows, when applicable
```

`mercury.db` is Mercury's own file ([`hermes_engine::db`](../engine/src/db.rs)). It is not a Hermes
profile's `state.db`, which Mercury only reads to import. Each turn and each gateway receipt is a
row, so a reply writes its own rows rather than the whole chat, and a chat's transcript and gateway
state are saved in one transaction. The database uses WAL, full syncing, and overwrites what is
deleted. It is readable only by the user's account.

Webhook subscriptions live per profile in `webhooks.json` (`Library::webhooks`, `create_webhook`, `rotate_webhook_secret`, `set_webhook_enabled`, `delete_webhook`). Each route pins a `SignatureScheme` (`generic` timestamped V2 / Standard Webhooks by default, or `github`, `gitlab`, `linear`), optional declarative `filters`, and optional entity `coalesce` settings. Obsolete body-only generic V1 signatures are rejected.

Every named profile records a random id in `mercury-profile-identity.json`, minted the first time anything opens a profile that predates the record. Loading `SOUL.md` for editing and saving it or a plugin's settings run under the profile mutation lock, the same lock creation, rename, deletion and import take. A save refuses a home that no longer exists or records another id and asks the user to reopen the profile. Creation and import record a fresh id. Opening a retired home is refused.

Named profile exports and imports omit the stock dashboard migration record and its backup directory at the profile root. Those files describe the source machine and can contain its launch environment. Files with the same names inside a project remain portable.

Deleting a named profile records the deletion in the registry root (`profile-delete-<name>`) before anything is removed. If the cleanup or removal refuses, or the process stops, the record stays incomplete: the profile is listed as delete incomplete, and opening it, creating or importing under its name, renaming it and editing its SOUL.md all refuse while its remaining files are preserved. Deleting the name again finishes the deletion under the profiles lock. A record that does not read as finished protects the leftovers the same way, so only a finished record lets a same-name create replace a shell a stale writer remade. A finished record is retired when a rename or import publishes under its name, only an empty shell at a finished name is replaced by create, and an incomplete deletion whose folder is already gone remains listed until it is finished. Bot profiles are deleted from the Bots page and are not covered by this record.

The engine stores the conversation's prompt snapshots in a private table keyed by conversation and execution scope. The table is created when a snapshot is first saved. Saved transcript summaries keep their existing format. Native chat and profile backups preserve the snapshots.

Native admission receipts can retain the saved endpoint scope and model options for queued execution and background memory processing. Completed receipts can report the effective provider route. These records store route identifiers and scope checks alongside the transcript.

A named-profile archive records which private workspace belongs to each session. Importing the profile in a different data directory restores those paths into the imported copy, even when the original is still present. A working directory selected outside that session keeps its saved path. Archives created before this ownership record use the existing path recovery rules.

Earlier versions kept a `conversation.json` per chat, `library.json` and `cron/jobs.json`. A chat
moves when its owner next opens it, the catalog when the library opens, and routines at their next
change. Each is written, read back where it is a chat, and only then is its file renamed to
`*.before-sqlite`. Those files are kept: Hermes does not read them again, and a chat's goes when the
chat is deleted. Until a chat moves, readers use its file. A version from before the database does
not see chats that have moved.

Projects are existing canonical folders; imported upstream `cwd` is
provenance and never automatically grants execution access. A selected native
conversation supplies its own workspace, so desktop and gateway share history
without depending on process cwd. The catalog lock is never kept for a model
turn. The engine separately rejects two owners opening the same conversation.

The gateway checks every project chat under the catalog lock before deleting
a project. Move chats that still use its workspace or memory first. Restore
any unavailable chats so the gateway can check them. If a check fails, the
project, its selection and all chat assignments stay intact.

`set_archived(id, bool)` soft-hides or restores a conversation without opening
its engine or changing its transcript. Manual archive survives subsequent opens;
restoration is explicit. `set_pinned(id, bool)` persists append-order pins without
changing conversation activity time. Archived pins stay out of the active list
and retain their pin when restored. Use `delete_archived(id)` to delete an archived
conversation. Files the user created in its default workspace are preserved
outside the session directory.

`sessions(project_id)` lists active conversations. `list_sessions(&SessionQuery)`
combines a workspace, `ArchiveFilter::{Active, Archived, All}`, an optional pin
filter, and case-insensitive title/native-ID/imported-Hermes-ID search. Pinned
sessions appear first in durable pin order, followed by recent conversations.
`session(id)` remains available for direct lookup of an archived conversation.
Version-one catalogs written before these fields existed upgrade additively.

An original one-conversation Rust `conversation.json` at the library root is
copied into the catalog once. Its source file is retained unchanged.


## Branch a conversation

`Library::branch_session(id, keep_turns, title)` starts a new native conversation from the first `keep_turns` turns of another one, in the same project. The parent is only read: its transcript, attachment files and lineage stay as they were. The branch gets its own copy of the stored attachments, so editing, rewinding or deleting either conversation leaves the other unchanged. A branch through a turn that is still running is refused, and so is a bot chat.

The branch records where it came from. `branch_origin(id)` returns the parent and the number of turns copied, and `branches(id)` lists a conversation's branches, oldest first. Both survive a restart. A branch pins its own system instructions when its first new turn starts, so it reads the project instructions of its own workspace.

The gateway uses `Library::branch_session_keyed(source_id, title, count, request_key)`. An omitted or zero count copies the whole transcript. A positive count selects the first turns with a prompt, transcript entries, or attachments. Retrying with the same source and request key returns the published branch. Use a new request key if an earlier attempt left an unpublished branch directory. Supply a title if the automatic numeric suffix has reached its limit.

## Move a conversation

`Library::move_session(id, project)` moves a stored conversation into another project, or out of every project with `None`. Only the catalog's project reference changes: the conversation directory, transcript, attachments, title, creation and activity times and branch lineage stay as they were, so a moved chat keeps its own files and its place in the sidebar. `workspace_for_session(id)` answers the destination project's folder afterwards, so a closed chat runs in that workspace and reads its project instruction files when it is opened again. A bot chat belongs to its roster and is refused, as is a destination the catalog does not have.

## Roster transcripts

Creating a named profile reports an occupied name when another profile owns the destination. A storage failure such as denied write access includes the operating system error.

The catalog keeps canonical Bot Chat and Group Chat transcripts under their existing session IDs. `registered_bots` returns stable registrations. Renaming a bot's display name leaves its registration unchanged. `roster_audience(session_id)` reads the original bot registration and profile name or durable group ID from the session record. Existing active roster chats derive the binding from the current registry and persist it on their next open.

A deleted bot or group leaves its transcript archived for the owner. The record keeps the original roster audience for source maintenance. Detached backups imported into another profile keep their history and receive a new local session ID. Their former scope stays outside the receiving profile's member policy until the host can establish ownership.

## Manual Hermes import

The compatibility reader follows upstream `persistence/sqlite/_schema_ddl.py`
and `persistence/sqlite/conversation/_store/messages.py`. It validates real
`sessions` and `messages` tables, reads optional newer columns when present,
decodes `\0json:` content and JSON tool calls, and combines compression ancestry
and its preferred continuation without merging explicitly marked branches,
delegates or resets. It deduplicates copied display/message identities.

The visible transcript excludes model-only rows, including older rows whose
display metadata was encoded twice. Imported messages with a source timestamp
keep their original send time in the native transcript.

SQLite never opens the original database. Read-only file handles copy the main
database and its optional WAL into a private temporary directory. Source size,
mtime and inode are checked across the copy; changing sources are retried three
times. Active rollback journals are rejected. SQLite opens only the disposable
snapshot in read-only/query-only mode with trusted schema disabled. The source
database, WAL, and shared-memory file are not written or migrated.

The native copy supports text conversation and recorded tool transcripts.
Every selected lineage row, including inactive messages, multimodal JSON,
reasoning, and unknown columns, is retained in `hermes-source.json`. BLOBs use a
typed hexadecimal wrapper. Import does not install upstream system prompts or
provider settings, resolve attachments, or execute historical tools. Historical
tool entries use `approved=false` because native approval cannot be inferred
from an upstream transcript. The report explains text-only conversion and other
limitations; callers should display it.

Limits are 4 GiB of source database/WAL, 100,000 listed sessions / 64 MiB of
picker metadata, and 20,000
messages / 64 MiB of raw transcript JSON per imported conversation. Missing or
unsupported sources fail without creating or modifying them. Reimporting an
already copied conversation returns the existing native copy; later upstream
changes do not overwrite native conversation progress.

## Preview a whole Hermes profile

`preview_hermes_profile(folder)` is the preflight for importing a stock Hermes
Agent profile. It reads the folder and returns an `ImportPreview`: one item per
conversation, compression continuation, project, attachment, persona, memory
file, skill, routine, settings file and credential, each with a disposition and
its intended destination in the Mercury profile.

- **Preserve**: copied as it is. Projects whose folders all exist, `SOUL.md`,
  `memories/`, `skills/` and `attachments/`.
- **Transform**: converted. Conversations become native conversations, and a
  compression continuation is joined into its conversation. A project with
  missing folders keeps the existing ones. `config.yaml` keeps supported
  settings. Routines from `cron/jobs.json` arrive paused.
- **Skip**: left behind with a reason. Subagent and hidden sessions, archived
  projects, projects with no folder on this computer, `cache/` and `logs/`.
- **Sign in**: each `.env` variable name and `auth.json`. The operator adds the
  secret or signs in again in Mercury.

The preview opens no Mercury profile and writes nothing. `state.db` and
`projects.db` go through the same private snapshot as conversation import. The
preview retries a profile that changes while it is read, then refuses with a
request to finish the active turn or close Hermes. Each item's `origin`
(`hermes:<kind>:<row id or profile-relative path>`) is the same on every
preview of the same source. The preview holds no credential values. It shows no
private path except project folders, which the operator confirms.


## Import a reviewed profile

`Library::import_hermes_profile(root, &preview)` applies a preview the operator
reviewed. It previews the profile again first and refuses to run if anything
changed, so the operator approves exactly what gets imported.

Each kept Hermes project folder becomes a Mercury project. A folder the library
already has keeps its project and its name. Each kept conversation, with its
compression continuations joined in, is imported into the project whose folder
holds its working directory. If the recorded workspace is unavailable, pass a
map from the old folder to an existing local folder to
`Library::import_hermes_profile_with_workspaces`. A conversation with no available
or remapped project folder is imported without a project. Close an existing chat before remapping its workspace.

Referenced supported files inside the source profile's `attachments/` folder
are hashed during review and copied into the native transcript. Missing files
are reported with recovery guidance. Reviewed files that cannot be linked to an
imported turn remain in `pending`.

The persona (`SOUL.md`) and note files (`memories/`) are copied into the
Mercury profile and listed in `copied`. A file Mercury already holds with
different text is left alone and comes back in `pending`, with a reason asking
the operator to merge the two. An empty Mercury file is filled in.

Each skill folder becomes a managed-skill review, listed in `reviews`. Nothing
in it is used until that review is accepted. A skill Mercury already has with
the same files counts as copied. A skill with a different version, or one that
breaks the managed-skill rules (frontmatter, supporting folders, size), comes
back in `pending` with the reason.

Each routine in `cron/jobs.json` becomes a Mercury routine, created paused and
listed in `routines` with its Mercury id, so a moved profile never runs the
same job on both installations. Its schedule, time zone, prompt, model,
provider, repeat count and catch-up settings carry over. A delivery target
from Hermes is not a Mercury channel route, so the routine delivers locally
until the operator chooses a channel, and the reason names the old target. A
working folder missing on this computer is dropped and named the same way. A
job that runs a script or watches for changes, or that has no prompt or no
schedule Mercury reads, comes back in `pending` with the reason.

Supported `config.yaml` settings become profile settings: time zone, maximum
turns, approval mode and timeout, checkpoints, secret redaction, memory
switches and limits, personality, the file read limit and tool output limits.
A setting the Mercury profile already changed from its default keeps
Mercury's value, and a value Mercury refuses is named with the reason. Either
puts `config.yaml` in `pending`; otherwise it is listed in `copied`. The
reason lists what was applied. The model, provider and fallback providers are
not copied, because their sign-ins do not move: a `model` item in `pending`
names them so the operator can choose them in Mercury.

Running it again reuses those projects, conversations, reviews and routines,
and leaves settings that already match, so new Mercury turns and edits are
kept and nothing is duplicated. Credentials remain in `pending`.
## Intentional follow-up scope

- Imported sessions are snapshots; there is no bidirectional SQLite sync or
  automatic import of a profile.
- Legacy unmarked compression forks and advanced upstream display/checkpoint
  reconstruction can differ from upstream's full presentation layer. The raw
  archive preserves the selected lineage for inspection.
- Project removal remains follow-up work.

## Run the tests

Run `cargo test --locked -p hermes-library` from the repository root. The
[contributor guide](../../CONTRIBUTING.md#run-your-first-test) walks through a
single test. The import tests use synthetic SQLite databases and check that
reading them preserves the source file contents and modification times.
