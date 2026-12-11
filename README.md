# physical-tools

**Let coding agents design, slice and print real parts on your 3D printer, with you approving every print.**

`physical-tools` is an [MCP](https://modelcontextprotocol.io) server that gives an AI agent (Claude Code, or any MCP
client) the tools for physical work: build a CAD part, slice it, check the G-code, file a print request, track
filament, watch the queue. It is built as a companion for [T3 Code](https://github.com/pingdotgg/t3code), but nothing
about the server is specific to it.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/viewer-gcode-dark.png">
    <img alt="The G-code viewer inside the agent's thread: print summary, 13 passing safety checks, the sliced bracket in 3D with a layer slider" src="docs/images/viewer-gcode-light.png" width="720">
  </picture>
</p>

*The G-code review the person sees under the agent's tool call: summary, the server's own safety checks, and the
sliced part layer by layer. The part and print here are the bundled
[bracket example](server/workers/cad/examples/bracket.py).*

## What it does

- **CAD from a script.** The agent writes a [build123d](https://github.com/gumyr/build123d) file; `cad_build` runs it in
  a child process with a hard time limit and returns the STEP and STL plus size, volume, mass, watertightness and warnings.
- **Slicing that does not need slicer knowledge.** `slice_model` drives OrcaSlicer with the printer maker's stock
  presets. The agent picks a material and a quality (`draft` … `fine`), not 400 slicer settings.
- **A G-code review the agent cannot skip.** The server parses the G-code itself and refuses to file a print request
  that fails its 13 checks (fits the bed, homes first, sane temperatures for the material, no skipped layers, heaters
  off at the end, and so on).
- **A person approves every real print.** Queueing, starting or cancelling a print, and taking a photo with the
  printer camera, are separate tools that your agent harness asks you about every time. See [Safety](#safety).
- **A print queue that carries on when you say so.** Queue prints while one runs. Once you have cleared the bed, start
  the next from a desktop notification, a button on the queue card in the chat, the printer's own screen, or by
  telling the agent, now or "not before 7:00".
- **Filament tracking.** Spools, weight deducted when a print ends.
- **A 3D viewer inline in the chat.** The server ships an MCP App (a `ui://` resource,
  `ui://physical/viewer`), so the model and every G-code layer render under the tool call. No hosted page.
- **The agent is called back when a print ends**, even if its turn ended hours earlier.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/viewer-model-dark.png">
    <img alt="The model viewer after cad_build: size, mass and validity of an L-bracket, rendered on the print bed" src="docs/images/viewer-model-light.png" width="720">
  </picture>
</p>

## How it works

```
 MCP client (T3 Code, Claude Code, ...)
        │  MCP over HTTP: http://127.0.0.1:7878/mcp
        ▼
 physical-server (one Rust binary, runs as a systemd user service)
   ├─ tools        permission checked at every call
   ├─ print manager  requests → review → queue → one job per printer
   ├─ G-code checks  the server reads the file itself
   ├─ store          SQLite event log + content-addressed files
   ├─ devices        Elegoo Centauri Carbon 2 built in; plugins for others
   └─ workers        supervised child processes
        ├─ CAD worker (Python, build123d)
        └─ OrcaSlicer
```

The server owns the real-world state (printers, queue, filament), so a print keeps going when no chat is open. Agents
only ever see tools. Details: [docs/architecture.md](docs/architecture.md).

A typical run:

> **You:** I need a 3 mm L-bracket, 40 × 20 × 30 mm, two M3 holes in the foot. Print it in PLA.
>
> The agent calls `physical_briefing`, writes `bracket.py`, runs `cad_build` (you see the part), `slice_model`
> (standard quality), then `file_print_request`. The viewer shows the layers and the checks. It tells you the request
> is waiting. When you say "go", it calls `start_print`, your harness shows an approval prompt ("Approving confirms
> the bed is clear and the filament is loaded"), and the print starts. When it ends, the agent is called back and
> reports.

## Tools

| Tool | What it does | Needs approval |
|---|---|---|
| `physical_briefing` | The agent's instructions for physical work | no |
| `list_devices`, `printer_status`, `queue_status`, `list_filament`, `list_presets` | Read state | no |
| `cad_build` | Run a build123d part file, export STEP and STL | no |
| `slice_model` | Slice an STL or 3MF with OrcaSlicer | no |
| `file_print_request`, `withdraw_print_request`, `decline_print_request`, `reorder_queue`, `unschedule_print` | Plan prints | no |
| `add_spool`, `load_spool`, `remove_spool` | Track filament | no |
| `file_feedback`, `list_feedback` | Report and read complaints and feature requests about these tools | no |
| `queue_print` | Add a print to the queue without starting it | **every call** |
| `start_print`, `cancel_print` | Start (now or later) and stop | **every call** |
| `printer_snapshot` | One JPEG from the printer's camera | **every call** |

## Safety

Real-world tools need stricter rules than code tools. The short version:

1. **The agent cannot start a print by itself.** `queue_print` and `start_print` need a capability that no permission
   mode grants, and the install adds a Claude Code hook so your harness asks you on every call, also in "full access"
   mode. Every start needs a person's "the bed is clear".
2. **The G-code is checked by the server, not by the agent.** A request that fails the checks is never filed.
3. **Files are fenced.** Agents pass absolute paths; anything outside the configured `roots` (after resolving `..`
   and symlinks) is refused.
4. **The server binds to loopback** (and optionally your Tailscale address), never `0.0.0.0`. The printer's access
   code lives in a mode-600 file, not in the config.

Be clear about the limit: the agent runs as your OS user, so these rules protect against mistakes, not against an agent
set on editing your config files. [docs/safety.md](docs/safety.md) covers the model, what it does not cover, and how to
harden it.

## Quick start

Linux with systemd. You need a Rust toolchain, [uv](https://docs.astral.sh/uv/), `jq`, and an OrcaSlicer AppImage in
`~/Applications` (or set `[slicer] orca_path`).

```sh
git clone https://github.com/eliancode/physical-tools && cd physical-tools/server

# Tell it about your printer (Elegoo Centauri Carbon 2, in LAN-only mode)
mkdir -p ~/.config/physical-tools
cat > ~/.config/physical-tools/printer.env <<'EOF'
PHYSICAL_PRINTER_HOST=192.168.1.50
PHYSICAL_PRINTER_ACCESS_CODE=12345678
EOF

deploy/install.sh --dry-run   # shows every step, changes nothing
deploy/install.sh --enable    # builds, installs, starts the service

# Connect an MCP client
claude mcp add --transport http --scope user physical http://127.0.0.1:7878/mcp
# T3 Code: Settings → MCP servers → add `physical` with the same URL
```

Then ask an agent for something physical. `physical-server doctor` checks the config, the folders and the tools it
uses; `physical-server health` summarises a running server. Full instructions, including what the installer changes
on your machine: [server/docs/install.md](server/docs/install.md).

## Hardware and status

**Printers:** the Elegoo Centauri Carbon 2 (LAN-only MQTT) is built in; other printers can be added without forking
through the [device plugin protocol](server/docs/device-plugin-protocol.md). Stock OrcaSlicer presets for 50 common
printers (Bambu Lab, Prusa, Creality, Elegoo, Voron, Qidi, Anycubic, Sovol, Flashforge, RatRig) are bundled in
`server/presets/`.

**Status: early (v0.0.1), used for real prints on one machine.** Verified against a real printer: discovery, login,
status, upload, start, a complete print and the filament deduction. Not yet verified against hardware: pause, resume
and stop. Not built yet: simulation, a project system, other printers and non-Claude harnesses' approval rules. See
[docs/roadmap.md](docs/roadmap.md).

## Documentation

- [docs/architecture.md](docs/architecture.md): what the server owns and the decisions behind it.
- [docs/safety.md](docs/safety.md): permissions, approvals, the camera, and the known limits.
- [docs/agents.md](docs/agents.md): how agents are briefed, the print flow, the print-end callback.
- [docs/roadmap.md](docs/roadmap.md): what is missing and what is undecided.
- [server/README.md](server/README.md): the crates, config and commands.
- [server/docs/install.md](server/docs/install.md), [server/docs/api-v1.md](server/docs/api-v1.md),
  [server/docs/device-plugin-protocol.md](server/docs/device-plugin-protocol.md).

## Contributing

Issues and pull requests are welcome; see [CONTRIBUTING.md](CONTRIBUTING.md). New printers are the most useful
contribution: write a plugin or a driver.

## License

[MIT](LICENSE) for the code. The printer presets in `server/presets/` are flattened from
[OrcaSlicer](https://github.com/SoftFever/OrcaSlicer)'s stock printer profiles and stay under OrcaSlicer's license (AGPL-3.0).

## Credits

[T3 Code](https://github.com/pingdotgg/t3code) (the harness this is built to work inside),
[OrcaSlicer](https://github.com/SoftFever/OrcaSlicer) and its stock printer presets,
[build123d](https://github.com/gumyr/build123d), [three.js](https://threejs.org) for the viewer, and the
elegoo-homeassistant project's notes on the Centauri
Carbon's protocol.
