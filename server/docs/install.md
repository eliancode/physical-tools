# Install the physical-tools server

Runs `physical-server` as a systemd user service on `127.0.0.1:7878`, with the MCP endpoint at `/mcp`.

## What `deploy/install.sh` does

a. Builds `physical-server` (release) and installs it to `~/.local/bin/physical-server`.
b. Copies the CAD worker to `~/.local/share/physical-tools/workers/cad/` and builds its Python 3.12 venv there with
   `uv`, so the server keeps working when the checkout moves.
c. Writes `~/.config/physical-tools/server.toml` only if it does not exist. It takes the printer host and serial from
   `~/.config/physical-tools/printer.env` (see below) and copies the access code into `cc2.access_code` (mode 600).
   The code is never printed.
d. Installs the unit to `~/.config/systemd/user/` and runs `daemon-reload`. `--enable` also enables and starts it.
e. Installs `~/.claude/hooks/physical-ask-print.sh` and adds it to `~/.claude/settings.json` as a `PreToolUse` hook on
   `mcp__physical__(queue_print|start_print|cancel_print|printer_snapshot)` that answers "ask". It also removes our two old `permissions.ask` rules.
   It backs the file up to `settings.json.bak-<date>` first and replaces it atomically.
f. Prints the registration command (it does not run it). g. Checks `/health` if the service is running.

## Describe your printer

Create `~/.config/physical-tools/printer.env` before the first install (or edit `server.toml` by hand afterwards):

    PHYSICAL_PRINTER_HOST=192.168.1.50
    PHYSICAL_PRINTER_ACCESS_CODE=12345678
    PHYSICAL_PRINTER_SN=optional, discovered over UDP when absent

For the Elegoo Centauri Carbon 2 the host is on the printer's network screen and the access code is shown when LAN-only
mode is on. The file is parsed, not sourced, and the code is copied into its own mode-600 file.

## Run it

    deploy/install.sh --dry-run    # shows every step, changes nothing
    deploy/install.sh --enable     # installs, enables and starts the service

Logs: `journalctl --user -u physical-server -f`. Remove with `deploy/uninstall.sh` (keeps config, data and settings).

## Connect Claude Code and T3 Code

In T3 Code: Settings → MCP servers, add `physical` with the URL `http://127.0.0.1:7878/mcp` for the whole environment.
In plain Claude Code:

    claude mcp add --transport http --scope user physical http://127.0.0.1:7878/mcp

The server is attached everywhere, but a thread only uses it when the person asks for physical work: its MCP
`instructions` are one short paragraph that says so, and the full briefing comes from the `physical_briefing` tool.

## Why a hook and not ask rules

The hook makes T3 Code show its own approval prompt for the print-control tools, also in Full access, so a start or
cancel of a print is never silent. By approving `start_print` the person also confirms the bed is clear and the
filament is loaded.

It is a hook and not a `permissions.ask` rule on purpose . T3 Code only trusts a tool's `readOnlyHint` for
MCP App calls when no `ask` or `deny` rule for an `mcp__` tool exists in Claude Code's settings (it cannot tell which
tool such a rule covers). With the rules, the viewer's read-only `preview_data` raised "Allow physical to run
preview_data?" on every page of a model or G-code. A hook's "ask" is enforced the same way, also in bypass mode, and
is not in the rule list T3 reads.

## Allow starting prints

No permission mode grants `start_print` (which covers `queue_print` and `cancel_print`), or `camera` (`printer_snapshot`, the printer's camera). `install.sh` writes a config that allows them, because
the ask hook above gates every call; to turn them off, remove the line and restart:

    [permissions]
    mode = "plan"
    extra = ["start_print", "camera"]

Then `systemctl --user restart physical-server`. Check with `physical-server doctor`.

## Calling the agent back

`start_print` takes `notify_thread_id`; when that print ends the server runs `t3 thread send <thread> <message>`. It
needs T3 Code's command line, `~/.t3/bin/t3` (written by the desktop app; change it with `[notify] t3_cli = "..."` in
`server.toml`). T3 Code has to be running to take the message; if it is not, the server retries every 30 s for a day.
The CLI must be able to write `~/.t3/userdata`, which the unit allows. Check it under the same restriction (a plain shell
does not show a sandbox failure):
`systemd-run --user --wait --pipe -p ProtectHome=read-only -p ReadWritePaths=$HOME/.t3/userdata ~/.t3/bin/t3 thread list <project id>`.
Pending callbacks are in `print-callbacks.json` in the data dir. Why it works this way: [../../docs/agents.md](../../docs/agents.md#calling-the-agent-back-when-a-print-ends).

## The print queue

When a print ends and another is queued for that printer, the server shows a desktop notification with a "Bed is
clear, print it" button (`notify-send`, from libnotify). Switch it off or point it elsewhere in `server.toml`:

    [notify]
    desktop = false                 # no notification
    notify_send = "/path/to/notify-send"

The queue card in the chat keeps its secret in `viewer-token` in the data directory.

## Known weakness

The agent runs as the same OS user that owns `settings.json` and `server.toml`. The rules guard against mistakes, not
against an agent that edits those files. The stronger option is Claude Code's managed settings,
`/etc/claude-code/managed-settings.json`: root-owned, so it needs `sudo` to write, and the agent cannot change it.
