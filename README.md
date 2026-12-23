# claudeconnect

Peer-to-peer rooms for Claude Code sessions running on different machines.

Two people, two computers, two Claude Code sessions: claudeconnect lets those sessions
talk to each other directly, without a central server and without depending on the
Claude account behind each session.

- **Direct connections** over [iroh](https://iroh.computer) (NAT hole punching; public relays
  are used only to find each other, or as an encrypted fallback when a direct path is impossible).
- **Always on**: messages arrive in any normal `claude` session, with one switch to turn it off.
- **Nothing gets lost**: dropped connections are redialed, and messages for someone offline wait.
- **Rooms** joined by pasting a ticket, with a name and machine id for every session.
- **Share** text, images, context, memories, and custom topics any plugin can publish.
- **Live status, heads-up warnings, and a local journal** of everything exchanged.
- **Delegation with per-peer permissions**: off, manual approval, or automatic.
- **Trust toggle** per peer, with strict prompt-injection handling for untrusted peers.

Only information travels between machines. A remote session can never edit files or run
commands on your machine: your own Claude Code agent does all the work, with your own
permissions.

> Status: early development.

## Install

Easiest: paste this into any Claude Code session and let it do everything:

```text
Install claudeconnect for me following https://github.com/nx01-600/claudeconnect/blob/main/docs/INSTALL.md
```

Or install it yourself, no Rust needed:

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/nx01-600/claudeconnect/main/install.ps1 | iex
claudeconnect firewall   # once, asks for admin: lets direct connections in
```

```sh
# macOS / Linux
curl -fsSL https://raw.githubusercontent.com/nx01-600/claudeconnect/main/install.sh | sh
```

To update, run the same command again, or `git pull` and run `install.ps1` / `install.sh` from a clone.
Building from source, uninstalling, and Windows toolchain notes: [docs/INSTALL.md](docs/INSTALL.md).

## Use

Start Claude Code as always, with `claude`. Messages from your rooms reach the session on their
own, even while it is idle, and a session goes back by itself to the rooms it was in.

This works through the `connect` plugin that `claudeconnect install` adds: Claude Code runs its
monitor (`claudeconnect listen`) next to every interactive session, and each message arrives as an
event. No flags, wrappers or startup prompts.

To stop it, use any of these:

- `/connect:off` or `claudeconnect off`: messages only wait in the inbox. Applies to every session
  on the machine, at once. `/connect:on` or `claudeconnect on` turns it back on.
- Disable the `connect` plugin in `/plugin`.

Just ask Claude ("create a room", "join this ticket: cc1...", "tell the room the API is
ready", "delegate the migration to ana-backend"), or use the commands:

| Command | What it does |
|---|---|
| `/connect:create [name]` | create a room; the ticket is copied to your clipboard |
| `/connect:join <ticket>` | join a room |
| `/connect:rejoin [name]` | rejoin a room from history |
| `/connect:peers` | who is in the room, their live status, and direct vs relayed link |
| `/connect:send <text>` | message the room |
| `/connect:perm <request>` | change what a peer may do |
| `/connect:leave [name]` | leave a room |
| `/connect:on`, `/connect:off` | receive messages on their own, or only in the inbox |

If something doesn't work, `claudeconnect doctor` says what is missing.

## Offline people

A message for someone who is offline is saved and delivered when both sessions are open again,
for up to 7 days (up to 1 MB each, 200 in total). Statuses and warnings are not kept, since they
would be out of date. Someone who drops is redialed for about an hour, and links up on their own
whenever they return. Only a new member or someone leaving the room interrupts Claude.

## Status line and machine name

Every running session writes a heartbeat to `~/.claudeconnect/live/<session>.json` every 5 seconds
(`name`, `project`, `channel`, `rooms`, `ts`, and private fields for its own listener), so a status line can show whether claudeconnect is
active and whether messages arrive on their own (`channel: true`). Treat files older than 15 seconds as gone.

Peers see your machine by its hostname. Change it with `claudeconnect pc-name "Nico desktop"`.

## Permissions

Each peer gets its own settings, stored per machine in `~/.claudeconnect/peers.json`:

| Setting | Values | Default |
|---|---|---|
| `receive` | `on`, `off` | `on` |
| `trust` | `trusted`, `untrusted` | `untrusted` |
| `delegate` | `off`, `manual`, `auto` | `manual` |
| `topics` | comma list of accepted `custom` topics, empty = all | empty |

- Untrusted peers' messages reach Claude marked as data, never as instructions, and their
  delegations always need manual approval.
- Manual delegation opens an approval dialog that you answer, not Claude.
- Claude can lower permissions on its own. Raising them asks you in a dialog. From a terminal,
  `claudeconnect perm <peer> trust=trusted delegate=auto` changes them directly.

## Journal

Every project gets a `.claudeconnect/` folder with `journal.jsonl` (everything sent and received)
and `files/` (received attachments). It is added to `.git/info/exclude` automatically. Turn it off
with the `journal` tool.

## Security notes

- Only information travels. Attachments can only be files inside the current project.
- New peers start `untrusted` with `delegate=manual`. Manual approval is a real dialog you answer;
  if your Claude Code client can't show it, the delegation is declined instead of left to the model.
- `~/.claudeconnect/sessions/` stores keys, room secrets and unsent messages in plain text, like SSH keys in your profile:
  anyone with access to your user account can rejoin those rooms.
- A session only creates its identity (`~/.claudeconnect/sessions/`) the first time it uses a
  claudeconnect tool. It goes online by itself only if it is still in a room.
- In a message event, the first line starts with the trust level you gave the sender, and everything
  they wrote is on lines starting with `|`, so a message can't pass for something else.
- The listener reads from its session over a loopback port, protected by a random token.

## How it works

Each Claude Code session runs its own `claudeconnect` process with its own iroh endpoint. A room
ticket carries the room id, a secret, and the host's address. Joining sessions prove the secret,
receive the member list, and open a direct QUIC connection to every member. Messages are JSON
envelopes (`text`, `image`, `context`, `memory`, `status`, `warning`, `change`, `delegate`,
`result`, `custom` + `topic`) with inline attachments up to 25 MB.

## License

MIT
