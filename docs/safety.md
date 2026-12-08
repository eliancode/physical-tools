# Safety model

A printer heats metal to 250 °C and runs unattended. This server is built so that an agent can do all the *planning* on
its own and cannot do the one irreversible thing, starting a print, without a person.

## The layers

1. **Capabilities at the tool call.** `start_print` (which also covers `cancel_print`) and `camera` are not part of any
   permission mode; only `extra = ["start_print", "camera"]` in `server.toml` grants them. Without that line the server
   refuses the call itself.
2. **The harness asks the person, every call.** `deploy/install.sh` installs a Claude Code `PreToolUse` hook
   (`~/.claude/hooks/physical-ask-print.sh`) on `mcp__physical__(start_print|cancel_print|printer_snapshot)` that
   answers "ask". The harness then shows its own approval prompt in the thread. This holds in "full access" modes too:
   a hook's decision is enforced even when ordinary permission prompts are skipped.
3. **The server's own G-code review.** `file_print_request` parses the G-code itself and refuses to file a request that
   fails any of 13 checks, among them: it extrudes something, fits the bed and the printer's height, homes before the
   first extrusion, uses a sane first layer, has nozzle and bed temperatures that fit the material, waits for heat,
   runs the part fan, has no skipped layers, has plausible extrusion, and switches the heaters off at the end. The
   viewer shows failures in full and passes as one line.
4. **Approval stands for a physical statement.** By approving `start_print`, the person confirms the bed is clear and
   the filament is loaded. The agent cannot make that statement; it is the whole point of the prompt.
5. **File access is fenced.** Tools take absolute paths and refuse anything outside the configured `roots` after
   resolving `..` and symlinks.
6. **Network exposure is small.** Loopback by default, optionally the Tailscale address, never `0.0.0.0`. The printer's
   access code is in its own mode-600 file, never in `server.toml` or the repository.

Why layers 1 and 2 are separate: a mistake in one is caught by the other.

## Why the approval is a harness hook and not a button on the printer

"The person presses start on the printer" sounds safer but enforces nothing here: the printer takes commands over the
LAN, and an agent that can run shell commands could send a start itself. So the real gate is the harness's permission
on the print tool (and on shell access). The server's checks are a second layer, not the first.

## Why a hook and not a `permissions.ask` rule

With any `ask` rule for an `mcp__` tool present, T3 Code stops treating the viewer's read-only `preview_data` as
read-only and prompts for every layer page. A hook's "ask" is enforced the same way, also in bypass mode, but is not in
the rule list T3 Code reads.

## The camera

`printer_snapshot` returns one JPEG from the printer's built-in camera as an image block; nothing is stored. It is a
permission-needed capability, not a free read, because a camera sees the room and an agent that can look will look
unasked. It has the same two layers as `start_print`.

## What this does not protect against

- **An agent that edits its own guardrails.** The agent runs as your OS user, which also owns `~/.claude/settings.json`,
  `server.toml` and the access code. These rules guard against mistakes, not against an agent set on getting round
  them.
  - The stronger place for the ask rule is Claude Code's *managed settings* (`/etc/claude-code/managed-settings.json`),
    which is root-owned, so the agent cannot change it. The installer does not do this because it needs `sudo`.
  - The server's config should likewise not be writable by the agent's user if you rely on the capability layer.
- **Other harnesses.** The ask-every-time guarantee is verified for Claude Code (including through T3 Code). Other
  providers enforce permissions differently; check each before trusting it.
- **"Done" does not mean "good".** The server knows the printer finished the job. Whether the part is any good is the
  person's call, and the callback message says so.
- **Pause, resume and stop** have not been verified against real hardware (see [roadmap.md](roadmap.md)).

## Turning things off

Remove `start_print` or `camera` from `extra` in `server.toml` and run `systemctl --user restart physical-server`;
`physical-server doctor` reports the effective permissions. `deploy/uninstall.sh` removes the service and keeps your
config and data.
