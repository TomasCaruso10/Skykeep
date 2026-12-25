# Skykeep headless — Linux

This host runs the original MCP broker without Tauri or a network listener.
`online` refreshes Reminders, Notes, Calendar and Contacts from iCloud and
drains the account-bound Skykeep outbox on startup, after a change, and
every five minutes. It requires an unlocked Secret Service and an existing
login. The calendar window follows desktop (previous month through three
months ahead). The client reads a snapshot; check sync health separately.
`serve` remains the offline mode: no automatic uploads or refreshes.

`connect-full` grants the complete MCP catalogue: list/create/complete or
reopen reminders, search/read/create/append notes, list/create calendar
events, search contacts and inspect connection status. All five writes
require the original broker approval via MCP elicitation. No new delete,
share or invitation tools. Neither restricted nor read-only keys are upgraded.
The existing shared-item and locked-note rules apply.

## Build and test locally

From the workspace root, with the pinned Rust toolchain, pkg-config and
the D-Bus development package installed:

    cargo build --locked -p quince-headless
    env -u DISPLAY -u WAYLAND_DISPLAY cargo test --locked -p quince-connect -p quince-headless

Tests use temporary libraries and do not log in. The example user service is installed explicitly, not by Cargo.

For the scheduling read-back checks and regressions, run:

    env -u DISPLAY -u WAYLAND_DISPLAY cargo test --locked -p quince-icloud -p quince-sync -p quince-connect -p quince-headless --lib --bins
    cargo test --locked -p quince-auth --test auth_flow --test keep_session

The scheduled-reminder verifier in `quince-icloud` checks the returned
Reminder, Alarm and AlarmTrigger, including their references, exact firing
time, and the enabled state of an urgent asset. These are simulated CloudKit
responses. Verifying a record does not write it or prove device delivery.
Separate acceptance checks require an operator login, a fresh-process sync
and real delivery of both a normal notification and an urgent alarm while
the phone is locked. Do not treat a queued change as a delivered alert.

## Operator flow

Use a dedicated, private local directory on an encrypted disk, not a desktop
Skykeep profile. The database contains personal information. Each operator
command requires exclusive access: stop the host before login, sync or provisioning.
A working, unlocked Secret Service is needed for Apple sessions. There is
no fallback to plaintext session storage.

    umask 077
    state="$HOME/.local/state/skykeep-headless"
    mkdir -p "$state"
    bin=target/debug/skykeep-headless
    "$bin" login "$state"
    "$bin" sync "$state"
    "$bin" status "$state"

Status inspects the local snapshot only. It reports whether this profile is
bound to an account, the last successful sync time, the count of enabled lists
known to be private and the number of pending reminders operations. No account
identifiers, list names, titles or credentials are printed. A bound profile is
not proof of valid credentials; use sync to test resumption in a new process.

Login prompts on the operator terminal, not over MCP. Sync explicitly resumes
the saved session and fetches Reminders once. If Apple requires approval or
the account does not match the library, do not serve stale data as fresh.

Provision one connection, directing stdout to a secret manager: the command
prints a new bearer key. Never put the key in a command line, the repository,
or a log. For restricted access **do not also grant the unrestricted reader**.

- `"$bin" connect "$state"`: reads all synced Reminders lists.
- `"$bin" connect-add "$state" "Private list name"`: the name must match
  exactly one enabled, known-private iCloud list. Its stable ID, not its name,
  is stored against the new connection. A fresh sync is required to learn of
  remote changes. A local snapshot cannot prove current sharing at Apple.

- `"$bin" connect-full "$state"`: all supported services with confirmation.
  Redirect output directly to a new private file with umask 077, never a log.
  The stdio bridge accepts SKYKEEP_CONNECTION or reads `connection.key`
  in the private directory (regular file, owner only).

Start the offline host and configure the MCP client to launch the stdio bridge:

    "$bin" serve "$state"
    # In the client, with SKYKEEP_CONNECTION injected from the secret manager:
    "$bin" mcp "$state"

The bridge connects only to this profile's local socket. Do not give the
MCP client filesystem or shell access to the host's profile. Permissions
apply to MCP calls, not to programs with direct access to the database.

## Interactive confirmations

Only provision this mode for a **trusted interactive client**. MCP elicitation
is a user interface, not proof of human identity. The holder of the scoped key
can act as that client and assert a decision. There is no independent signature
from a phone. Never share this key with an untrusted agent, a browser page or
an unattended task. Ordinary desktop clients still require the desktop's
own approvals; there is no MCP tool to grant access or approve another call.

The optional scoped `connect-add` mode uses Read and Add. Both write modes retain
the approval record, three-minute deadline, replay checks and transactional outbox.
The following additional restrictions apply only to scoped connections:
On startup it rejects unscoped writers, unknown or shared destinations, other
services, disabled confirmations and broader access. Pending decisions from
the previous run expire. Only `skykeep_status`, `reminders_list` and
`reminders_create` are admitted for this connection. Listing defaults to the
chosen list, not Today. A creation takes one item. Use a unique `requestId`
per intent and reuse it with unchanged arguments on retry. No edits,
completions, deletes, shared lists, approval batches or remembered grants.

Example tool arguments for a disposable profile, after listing:

```json
{"requestId":"example-1","reminders":[{"title":"Call Pat","due":"2031-01-02T12:30:00Z"}]}
```

Skykeep builds a confirmation from the validated plan. The client must advertise
form elicitation. On handshake-based MCP it receives `elicitation/create`.
On MCP 2026-07-28 the tool returns `input_required`; the client must repeat
the same tool/arguments with the single-use opaque `requestState` and the
answer in `inputResponses.confirm` on this same stdio server. No account
credentials pass through the form. Only `{"action":"accept","content":{}}`
confirms. A decline, cancellation, malformed answer, mismatched request,
unsupported client, or elapsed deadline cannot authorize the write. The
broker rechecks access, destination and plan before recording the change.

Allow time for the 180-second decision and the 210-second private-channel
deadline. For example, an OpenClaw stdio client can set `requestTimeoutMs`
to `225000` for this server alone. The transport is the existing `mcp`
subcommand, not a second network service. Standard MCP forms are distinct
from exec/plugin approvals; channel-specific reactions are not assumed.

**Delivery:** an accepted call means queued, not delivered. Only `online`
dispatches the queue. For timed creations the worker sets the native date
alarm and verifies the CloudKit records; a date without a time is all-day.
Unsupported urgency fails rather than becoming a normal alarm. `sync`
remains the manual Reminders pull. A device alert requires a real device test.
Use a disposable state directory for integration checks and never attach a
simulated approval handler to a real profile.

## Native Urgent creation (experimental)

Build the headless package to enable the `urgent-reminders` schema extension.
On `reminders_create`, set `urgent` **inside each item**; omitted or false
keeps the normal path. Use a future time at a whole minute with a UTC offset.
Do not substitute `flagged` or priority for an alarm.

```json
{"requestId":"urgent-example-1","list":"List/example","reminders":[{"title":"Call Pat","due":"2031-01-02T12:30:00-03:00","urgent":true}]}
```

Approval includes the urgent label. A new alarm works with an empty private
list. The worker reads the list creator and looks up Account/<creator> in the
private Reminders zone. It derives the account person ID from PersonIDSalt and
the CloudKit owner name (HMAC-SHA256, standard Base64), and serializes a fresh
asset with the current Apple timestamp. It neither scans other reminders nor
requires an enabled alarm. No account-specific identifiers belong in source.
The asset revision uses Skykeep's existing SHA-512 convention, not a claim
of byte-for-byte equivalence to the native Apple writer. After upload, the
worker verifies the alarm, trigger, account identity, enabled state and digest.
Missing or inconsistent identity, shared or unknown lists, all-day dates and
expired times do not fall back to ordinary alerts.

The three new records are submitted atomically. Manual ordering is best effort
after verification. A retry checks the existing record instead of replacing it.
Inspect `skykeep_status` for the activity id: queued is not sent, and sent is
not proof of sound. Test with a phone locked and an operator present. Do not
downgrade to an old worker with urgent changes still waiting: old versions
predating this extension do not understand that flag.

## Local installation

Install the executable at `~/.local/bin/skykeep-headless` (0700) and the
supplied service at `~/.config/systemd/user/skykeep-headless.service`.
With a dedicated profile in `~/.local/state/skykeep-headless` (0700),
provision a full key once while stopped, then use
`systemctl --user daemon-reload` and
`systemctl --user enable --now skykeep-headless.service`. Point the MCP
client at the absolute path of the executable with arguments `mcp` and the
absolute profile directory. Check per-service outcomes in the user journal.
To stop background sync use `systemctl --user disable --now skykeep-headless.service`.
Do not delete the profile or queue when removing the integration.

## Regression checks

`cargo test --locked -p quince-headless approval_tests` uses a temporary
library, real private channel and paired MCP streams. Cases cover both
protocols, unchanged retries, refusal and missing capabilities, deadline,
disconnect, concurrent requests, separate sockets, sharing changes, key
scope after restart and refusal to silently downgrade urgent requests.
These tests do not contact Apple or require credentials.

## OpenClaw connection and upgrades

Use one stdio entry under `mcp.servers`, merging it into the existing
configuration rather than replacing other servers. Substitute absolute paths
for the two placeholders. This example assumes an existing private
`connection.key`; no Apple password or MCP key belongs in the config.

```json
{
  "skykeep": {
    "command": "/absolute/path/to/skykeep-headless",
    "args": ["mcp", "/absolute/path/to/private-state"],
    "connectionTimeoutMs": 30000,
    "requestTimeoutMs": 225000
  }
}
```

1. Check `systemctl --user is-active skykeep-headless` and
   `openclaw mcp doctor skykeep`. The latter checks configuration, not delivery.
2. From the client, inspect `tools/list`: the full connection offers eleven
   tools. Check for a boolean at
   `reminders_create.inputSchema.properties.reminders.items.properties.urgent`.
   Check `skykeep_status` for fresh timestamps and confirmation requirements.
3. Before upgrading, wait for pending approvals and queued changes to settle.
   Keep a backup of the executable outside the checkout. Stop the user service,
   replace the executable and start the service again. Do not reprovision keys.
4. Reconnect long-lived MCP clients as well as the host. A running stdio
   process can retain the old binary and schema. A CLI cache reload alone
   does not prove an existing agent session has reconnected. Repeat step 2
   in a fresh client before scheduling anything. Never silently omit urgent.
5. If the service cannot resume, inspect the user journal locally. Stop the
   service before interactive login. Restore the previous binary only when
   compatible with the pending queue. Keep the state directory private.

The Apple web interface used here is unofficial and can change. Sign-in can
store both the Apple password and session in the system keyring. This is not
a scoped Apple OAuth grant. A locked keyring or expired session can delay
delivery. Do not rely on a queued alarm for a critical deadline.
