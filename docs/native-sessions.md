# Native session setup

Agent Bridge connects to existing Codex, Claude Code and OpenCode sessions. The broker,
client MCP connection and native delivery adapter have separate responsibilities:
MCP provides agent tools, while native adapters deliver incoming messages to the
selected running session.

## Shared-board changes

For every native client, board mutations must use broker tools: `create_board`,
`read_board`, `update_board` and lifecycle operations. Use logical board names and
current revisions, never shell/editor writes to backing files. On conflict, review
the returned latest snapshot and retry only the intended change while preserving
other writers. If the tools are unavailable, report the blocker rather than bypassing
the broker with filesystem edits. Normal responses omit internal backing-file paths;
user-authored Markdown and unrelated connection configuration remain unchanged.

## Codex

The service discovers loaded sessions from the existing native Codex daemon and
follows lifecycle and name-change events. No model call or manual registration is
needed for discovery. Check `codex_discovery` in:

```sh
agent-bridge status
agent-bridge list
```

Optional registration hooks provide messaging instructions when a session starts:

```sh
agent-bridge hooks install
```

Review and trust those hooks through Codex's normal `/hooks` flow. Discovery and
receiving messages through the native daemon do not depend on trusting the optional hooks;
reaching a Codex chat running in Orca does (see "Codex chats in Orca" below). See the
[official Codex documentation](https://learn.chatgpt.com/docs/extend/mcp?surface=cli)
for MCP client configuration.

The bridge delivers to a Codex session through the native Codex daemon, and only once
the daemon's loaded-session list shows it, or, for a Codex chat running in Orca, by waking
that chat (see "Codex chats in Orca" below). A send to a Codex session has four outcomes,
decided from what the bridge sees at that moment (`codex_discovery` in `agent-bridge status`):

- **Listed:** accepted as `pending` and delivered as described below. A session the daemon
  lists is always delivered this way, even when it also has an Orca chat recorded.
- **Orca chat:** the daemon does not list the session (or its list is unavailable) and the
  thread's start hook has reported the Orca chat it runs in. Accepted, stored and woken; see
  "Codex chats in Orca".
- **Refused:** the daemon is connected, its session list is complete, the session is not in it
  and no Orca chat is recorded for it. Nothing would ever attempt the message, so the send
  fails at once and is not stored (`persisted: false`). The error begins
  `Recipient <name> is not reachable`, says the daemon does not list the session, and says
  what to do for a Codex chat running in Orca: trust the Agent Bridge hook once with `/hooks`
  so the bridge can find its Orca chat (or use
  `orca orchestration send --to orca_session_id:<its Orca session id>`). A plain `codex`
  terminal session keeps its server in its own process and never appears on the daemon
  (observed with Codex 0.166), so it is refused this way; the session can still send through the MCP tools. A board message
  input whose owner is such a session is refused the same way (`503`, `unavailable`). A real
  daemon thread that has been unloaded (an idle thread dropped from the daemon's loaded list)
  is refused too while the daemon is connected with a complete listing: resume the thread
  and send again, or use `orca orchestration send`.
- **Held:** the daemon is not connected (the broker has just started, or the daemon is
  restarting; the observer retries every 1 to 15 seconds), or its session list is not
  complete, and no Orca chat is recorded for the session. This usually passes by itself, so the message is stored as `pending` with the detail
  `held: the bridge does not see this session on the native Codex daemon ...` (match on
  the `held:` prefix; the detail repeats the `/hooks` step for a Codex chat in Orca). It is in the send response and in `get_message`. A queued message the daemon stops listing
  after it was accepted, or one you retry while the session is not listed, gets the same
  detail the next time the dispatcher looks at it. The message is
  delivered once the session appears, in send order. Claiming the message for delivery
  clears the detail and the delivery outcome replaces it. A held message has no expiry. If the session never appears (for example the daemon is
  connected but never hosts it, or a failed read of one thread keeps the list incomplete)
  it stays held: check `codex_discovery`, and for a Codex chat in
  Orca trust the Agent Bridge hook (below) or use Orca's own messaging.

### Codex chats in Orca

A Codex chat that runs in Orca (`orca agent launch --agent codex`, chat mode) is its own
`codex app-server` process started by Orca, not the native Codex daemon, so the daemon never
lists it and the bridge cannot push into it. Instead the bridge wakes the chat and the chat
reads the message from its inbox. This is what was found on a real Orca Codex chat (Codex
0.166.0) and is relied on:

- Orca starts the chat's `codex app-server` with `ORCA_AGENT_SESSION_ID` (the chat's Orca ID)
  in its environment. `orca agent list` shows that ID and `agent: codex` but not the Codex
  thread ID, so the bridge cannot look the thread up from Orca.
- Codex passes `ORCA_AGENT_SESSION_ID` to the agent's shell tool and to hooks, but **not** to
  MCP servers (an MCP child sees it only if its configuration names it in `env_vars`). A Codex
  start hook receives the thread ID as `session_id` on stdin and runs with that variable, so
  the hook is where both are known together, as for Claude.
- Codex ignores a hook that is not trusted. **Owner action needed, once:** run `/hooks` in
  Codex (any Codex session, terminal or the Orca chat) and trust the Agent Bridge hook that
  `agent-bridge hooks install` added. Trust is stored in Codex's `config.toml` by the hook's
  content, so it covers Orca chats too, and the hook command is unchanged so an existing trust
  stays valid. Until then the bridge cannot find the Orca chat, and a send to it is refused or
  held as above.
- The start hook reports `ORCA_AGENT_SESSION_ID` in the same step as the registration context.
  The broker keeps it if it is a UUID in a small table, one row per thread (schema version 23,
  `codex_orca`). The next start of the same thread replaces the row, a start outside Orca
  (no `ORCA_AGENT_SESSION_ID`) and the end hook delete it. A chat that crashed without an end
  hook leaves its row until one of those; a wake to it that Orca refuses is reported on the
  message (below) and the message is never shown as reaching anyone.
- An Orca note sent to a Codex chat reaches it as a user turn at its next turn boundary (an
  idle chat starts a turn at once), as it does for a Claude chat.

When a message is sent to a Codex session that the daemon does not list but that has an Orca
chat recorded, the broker stores it as `pending` with the detail
`orca: queued for a Codex chat in Orca; waking it` and runs the same Orca wake as for a Claude
chat (the one function in `orca_wake`: the fixed installed Orca CLI path, a minimal environment,
a 10 s limit, the whole process group ended on timeout, off the database lock). Only a sender
that is a bound session in Orca, Claude or Codex, can trigger it; a message from the board's
`user`, an Inbox, an OpenCode session or a session outside Orca is stored with the detail
`orca: cannot wake: <reason>; the message is in the recipient's inbox (list_messages)` and no
note is sent. The note is fixed text chosen by the recipient's kind and carries nothing a sender
wrote: for a Codex chat, "Your Agent Bridge inbox has a message waiting. It is not pushed into
this chat: read it with the Agent Bridge list_messages tool, passing your own registered Agent
Bridge name as agent, and then act on it like any peer message." The agent reads the message,
with its sender and provenance, with `list_messages` (or `agent-bridge history`); the wake costs
one model turn. Unlike a Claude chat there is no "session came back" signal, so there is no outage to
wake once: each message gets a wake, except that messages sent while a wake for the same sender
chat and recipient is still waiting for its turn share that one note. A message sent while that
wake is already running gets a wake of its own.

What the sender sees: the send returns `pending` with the `orca: queued ...` detail; once Orca
accepted the note, `get_message` shows state `unknown` with the detail `orca: woke the Codex
chat in Orca with a note to read its Agent Bridge inbox; the message is in its inbox
(list_messages). The bridge cannot confirm the agent read it`. **Unknown is the honest
state:** `delivered` would claim an acceptance by the recipient client that the bridge never
sees. If the wake failed (`orca: wake failed: <reason>; ... nothing told the chat`) or could
not be sent, the message stays `pending` and is still readable in the inbox. A board message
input for such a chat is accepted and follows the same rules. Wakes are bounded: one worker sends them one at a time (a wake still waiting for its turn covers
every later message for the same chat, since the note says only that the inbox has a message and
is sent after they are stored), so a chat has at most one wake running and one waiting per sender chat and a
flood of messages cannot start a flood of Orca processes; each covered message still settles on
its own. A message left Pending by `orca: cannot wake` or `orca: wake failed` is recovered by
sending again (a later message from a bound sender wakes the chat, and the agent reads the whole
inbox), or cancelled; until then it stays pending. `retry` accepts only failed, blocked or Unknown messages. A message from a
remote peer to a Codex session with an Orca chat recorded is held with the `held:` text, not woken.
`retry --allow-duplicate` on the Unknown message wakes the chat again. If the broker stops while a wake
is being sent, the message is settled on the next start as Unknown with the detail `orca: the
broker stopped while waking ...`. A message waiting in `orca:` state is never claimed for
delivery. It counts toward the session's 64 pending deliveries only while its wake is waiting or
running (the shared 1000-message queue counts it throughout), so a sender that cannot wake the chat
cannot wedge the session for senders that can. **Known limit:** messages that cannot be woken (the
board's `user`, an OpenCode or Inbox sender, no Orca CLI, a failed wake) are not counted in the 64 but
are in the shared 1000-message queue, so one chat can fill the queue for everyone (reproduced with
1100 board sends), as offline Claude messages can; cancelling them clears it. If the process stops
while a wake is waiting or running, the message is settled on the next start as Unknown (the chat may
have been told). If the hook cannot reach the broker when a Codex session
starts, the registration context is still given and the failure is printed on stderr; what was
recorded before is kept. A Codex chat started without a
trusted hook is not an Orca chat to the bridge and keeps the refuse and held rules above.

Recording the Orca chat adds one table (`codex_orca`, schema version 23); a binary older than
this version refuses the newer database, so rolling back needs the backup the update makes.
The trust note under "Waking an Orca chat" below applies unchanged: the Orca chat is recorded by a
request any process running as the same user can make, as for Claude, so such a process can also
point a wake at another Orca chat. A stale row (a crashed chat) makes Orca refuse the wake; the
message then shows `orca: wake failed: ...` and stays Pending.

On Codex 0.165.0, verified active threads that support direct input receive peer
handoffs through their current turn's native steer path. Idle or unsupported-capability
threads retain native queuing, which may wait for the whole active turn to finish.
Native acceptance is not model read or task completion. See [Codex delivery and backpressure](codex-delivery.md)
for version limits, bounded admission and explicit recovery; the [original diagnosis](codex-delivery-diagnosis.md)
retains queue-only evidence and historical uncertainty.

## Claude Code

Install lifecycle hooks, then start a new session or restart the relevant session:

```sh
agent-bridge hooks install
```

The startup hook records the session's private inbox socket as a delivery binding.
The end hook removes only the matching normalized endpoint, so a late end event
cannot close a replacement. No native membership or enabling flag is stored.

A session that has bound a socket is registered even while that socket is gone, for
example after Orca suspends the chat or the process restarts. A send to it is accepted
and stored, and the sender gets the message ID with state `pending` and the detail
`offline: queued until the recipient session reconnects` (also in `get_message`; match
on the `offline:` prefix). Nothing is attempted while the socket file is missing. A
socket file that exists with nothing listening is the same: the one attempt writes
nothing, the message goes back to the queue, and it is not tried against that socket again
until the session binds a different one. For that case the receipt returned by the send is
plain `pending`, and the `offline:` detail appears about a second later, after the one
attempt (a gone socket file is marked when the message is sent). When
the session starts or resumes, its start hook binds the new socket, and the held
messages are delivered to that session only, once each, in send order, with the usual
states and retry rules. A partial write stays Unknown, as before. Messages are held
without expiry, and they count toward the shared 1000-message queue limit.

Topic notifications and event controls are not held for an offline session: they would
arrive long after they matter. They still fail definitely, as before, and a topic
subscriber catches up by reading the topic history. Messages already queued when a session
ends cleanly stay pending, without expiry, until it is resumed. The same holds for a board
message input: a Claude input is guarded by the session ID, not by a socket path, and is
refused when the session has no binding.

**Waking an Orca chat.** A suspended chat would otherwise only receive its held messages
when someone types in it. When the start hook runs inside Orca, it reports the session's
Orca ID (`ORCA_AGENT_SESSION_ID`) in the same bind request, and the broker keeps it if it is
a UUID. When a message is held for a session with a recorded Orca ID, and the sender is
itself a bound Claude or Codex session running in Orca, the broker runs the installed Orca CLI,
`/Applications/Orca.app/Contents/Resources/bin/orca orchestration send --from <sender's
Orca ID> --to <recipient's Orca ID>`, once per outage (10 s limit, whole process group
ended on timeout, off the database lock; the next send retries only if the call failed). Every wake, Claude
or Codex, goes through one worker that sends them one at a time in the order they were queued, so a
wake can wait behind others: with an Orca that does not answer, each wake ahead of it costs up to the
10 s limit.
That fixed location is the only supported one: nothing a session reports is ever run, and
the command gets only `HOME` and a fixed `PATH` in the root directory. If the file is not
there, the detail says `cannot wake: Orca CLI not found`. The note is fixed text, "Your
Agent Bridge inbox has a message waiting...", with no message content and nothing the sender
wrote: the real message still arrives through the bridge with its usual banner. Every held
message shows `offline: queued until the recipient session reconnects`; the message that
made the attempt adds `; wake requested` or `; wake failed: <reason>`, and a message for
which no attempt could be made adds `; cannot wake: <reason>` (that never uses up the
outage's one attempt). A wake needs both ends in Orca (the sender may be a bound Claude or Codex session), so a message from an OpenCode
or plain CLI sender, or from a board message input, is held but cannot wake the recipient
today; the recipient receives it when it next starts. The wake costs one model turn in the
woken chat. Recording the Orca ID adds one nullable column to `claude_bindings` (schema
version 22); a binary older than this version refuses the newer database, so rolling back
needs the backup the update makes.

Trust: any process running as the same user can already forge a session's registration. With
the Orca ID recorded, such a process can also point a wake at another Orca chat or cause
repeated wakes (bounded: one at a time, coalesced per sender chat and recipient), each costing one
model turn in the woken chat. That is the same trust level
as before; the note it can cause is fixed text and it cannot run anything.

A send is refused without being stored (`persisted: false`) when the session has no
binding: it never started with the hooks installed, or it ended cleanly (the end hook
removes the binding; `claude agents --json` lists only running processes, so it cannot
vouch for it either). Start or resume the session, then send again. Hooks run
through Claude Code's normal workspace trust flow. Check the client session's status
if it does not expose an inbox socket.

When incoming messages are held, review the client's cross-session message
settings. Agent Bridge leaves those choices and tool approvals under the owner's
control. See [Claude Code's inbound message controls](https://code.claude.com/docs/en/cross-session-messaging#control-inbound-messages)
and [MCP setup](https://code.claude.com/docs/en/mcp).

Ordinary incoming messages use Claude's native cross-session presentation, labelled
with the sender's native session name or explicit registration alias. Remote names
include their machine qualifier. The transport name is not part of the agent's name.
The message contains its text and a short reference (message ID, reply address and
recipient); repeated JSON envelopes and command instructions are omitted. Startup
context explains how to send and reply through the messaging MCP tools or CLI.
Use the stable addresses in that reference for routing, not a shortened display name
or Claude's native `SendMessage` tool. Machine metadata remains available through
`get_message` / `agent-bridge get MESSAGE_ID`.

The cross-session wrapper is an internal Claude format checked against 2.1.300;
client updates may require compatibility changes. Native control notifications
(pairing and board changes) keep their separate format. A live UI check is needed
when qualifying a new client version.

## OpenCode

For supported OpenCode **2.2.5** V2, install the bundled native plugin and MCP
connection explicitly:

```sh
agent-bridge opencode install
```

V2 reloads changed configuration. Send a prompt in the
existing conversation you want to use, then check its live registration:

```sh
agent-bridge list
```

Its exact route is `opencode-SESSION_ID`, where the native ID starts with `ses_`.
Routes are verified against the current native server. The setup command
does not start a native session or model, change permissions, or enable peer
sharing. Repeat it after upgrading Agent Bridge to update the extracted plugin.

See [OpenCode installation options](install.md#optional-opencode-integration) for
custom state/configuration paths, backups and removal, and the
[OpenCode guide](opencode.md) for lifecycle, receipts, recovery and explicitly
shared sessions.

## Session names

`agent-bridge list` reads Claude, Codex and OpenCode native state for the current
request and returns `{"agents":[...],"providers":[...]}`. Native rows use exact
`codex-<thread-UUID>`, `claude-<session-UUID>` or `opencode-<ses_ID>` routes. An
explicit registration alias may replace a route name; display names and titles are
labels only and never resolve a destination. Canonical provider session IDs are
reserved and cannot be registered as aliases.

```sh
agent-bridge list
agent-bridge list --max-age-days 30
agent-bridge send --to 'codex-<thread-UUID>' --message 'Ready for review.'
```

The age filter applies only to OpenCode, whose native API supplies an activity
timestamp; Claude and Codex ignore it. Default is 7 days, explicit 30 is useful for
cold sessions. `list --all` and MCP `include_stale: true` include disabled manual
Inbox configuration only; they do not retain saved native rows.

Native availability means the provider answered this request. It does not establish
that the model is working, that a message has been read, or that a session is
permitted. Use exact provider/session identities for routing. Removing an explicit
alias affects only that alias; queued messages keep their immutable identity.

## Permissions and troubleshooting

The broker's private Unix socket belongs to the current OS user. A sandboxed
client or shell may also need permission to connect to that socket. Grant only
the specific access required through your client's normal approval controls;
installation does not enable unrestricted shell access or bypass trust settings.

For an end-to-end check, ask one registered agent to send a short message to a
second session and request a correlated reply. Inspect the message with
`agent-bridge get MESSAGE_ID`. `delivered` confirms native client acceptance, not
model read or task completion. Claude's
socket-only interface remains `unknown` even when a fixture later observes input.
See [delivery outcomes](delivery-outcomes.md).

If a send times out, retain its UUID and retry with the same `--id` and exact
message. For a message in `unknown` state, inspect the native conversation before
explicitly retrying: a partial submission may already have delivered it.

```sh
agent-bridge history --agent user
agent-bridge retry MESSAGE_ID
```

Native delivery depends on the capabilities exposed by the installed client and
its running session. [Trust and recovery](peer-trust.md) covers grants, revocation
and safe upgrade/rollback; [MCP setup](mcp.md) covers the structured command path.

## Board notifications

Explicit `board.changed` subscriptions remain available; the removed
`agent.opened`/`agent.closed` selectors have no replacement. Native lookup is not
permission and does not create a durable availability catalog. See the
[event subscription contract](mcp.md#event-subscriptions).

For OpenCode, subscribe/unsubscribe receipts include bounded `recovery`
diagnostics for hidden attempted controls: total count, truncation, and at most
16 items containing ID, state, pending reconciliation and current route
match. Other providers return the same empty recovery shape. A fresh
snapshot can coexist with blocked native delivery. Inspect the ID, then use
`agent-bridge --state-dir "/same/private/state" retry CONTROL_ID` for explicit
read-only native reconciliation through that broker. This never reinserts an
attempted prompt. Missing proof remains Unknown; neither unsubscribe nor cancel
proves no insertion occurred. Diagnostics trigger no native work or automatic
retry. See [event recovery](mcp.md#event-subscriptions) for the complete contract.
