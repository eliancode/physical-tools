# Architecture

What the server owns, and why it is built the way it is. Decisions are written down with their reasons so they can be
challenged; where something is a pick rather than a hard requirement, it says so.

## The idea: tools, not an app

An agent harness (T3 Code, Claude Code, others) already provides the agent loop, the chat, providers, subagents and
approval prompts. What it lacks is the real world. So `physical-tools` is **only the missing part**: a server that
offers physical work as MCP tools, a briefing that tells agents how to use them, and one embedded viewer.

Consequences:

- **No UI of our own.** Every feature is a tool that answers in chat. Filament tracking is `add_spool` and
  `list_filament`; the queue is `queue_status`; a print request is a structured result. The only graphics are the
  model and G-code viewer, shipped as an MCP App so the harness renders it under the tool call.
- **No hosted pages.** The viewer pulls its data through an app-only tool (`preview_data`), which also works from
  another device. T3 Code refuses that once the thread's session has stopped, so the viewer then fetches the same pages
  from `GET /viewer/data` on the listen address.
- **The same server works from a terminal, another harness or a phone**, because nothing depends on one client.

Alternatives that were rejected: building a separate agent development environment (months spent matching an existing
harness's chat, steering and provider support), and forking a harness (a diff to carry against a fast-moving
upstream). A fork remains the last resort if a feature ever needs a native panel.

## The server

One Rust binary, `physical-server` (Tokio and Axum). Rust was chosen for reliability and performance, and because its
strictness suits code that agents help write. This is software for one person's workshop, not a scaled service, which
is why the database is SQLite and why there is no auth layer.

- **The server owns the real-world state**: devices, the print queue, filament. A print keeps going when no chat is
  open, and "an agent prints on its own" has exactly one place to live.
- **External programs are supervised child processes** behind a JSON protocol: the slicer and the Python geometry
  worker. A hung or crashing worker cannot take the server down.
- **Protocols:** MCP over Streamable HTTP at `/mcp` for agents; HTTP + JSON and a WebSocket stream at `/v1/...` for
  other clients; `/health` for whoever connects. The API can serve several versions, and a caller picks one. Version
  differences live in the API layer, never in stored data.
- **Storage:** an append-only SQLite event log, and a content-addressed blob store for large files (STEP, G-code,
  meshes). The database only references blobs, and the store sits behind an interface so a NAS or object store is a
  swap, not a rewrite. Events are additive: a breaking change is a new variant, and old rows are read as written.
- **Network:** loopback by default; `tailscale = true` also binds the machine's tailnet address. Never `0.0.0.0`.
  Anything on the loopback or tailnet is trusted; there are no tokens on top.

### Crates

| Crate | Role |
|---|---|
| `physical-types` | The contract: ids, events, permissions, print-request state machine, API bodies |
| `physical-store` | SQLite event log, content-addressed blob store |
| `physical-device`, `physical-device-cc2` | The device standard, registry and plugin driver; the Elegoo CC2 driver |
| `physical-gcode` | G-code analysis and the safety checks |
| `physical-printing` | Print requests, queue, filament, one job per printer |
| `physical-workers` | Supervised worker pool, OrcaSlicer wrapper, vendored presets |
| `physical-tools` | The agent tools, the per-call permission check, the `/mcp` endpoint |
| `physical-api`, `physical-server` | HTTP and WebSocket API; the binary, config, health, systemd unit |

Python lives in `server/workers/cad/`: the build123d worker (Python 3.12, build123d pinned).

## Devices

Printers implement one standard. Some drivers are compiled in (the Elegoo Centauri Carbon 2 is the first); others are
**plugins**, executables the server runs and talks to over stdin/stdout, so a rare printer can be supported without
forking. See [the plugin protocol](../server/docs/device-plugin-protocol.md). Other appliances can follow the same
standard later.

The CC2 driver talks LAN-only MQTT for control and its camera's MJPEG stream for snapshots. The G-code for the CC2
always comes from OrcaSlicer with Elegoo's stock CC2 presets (vendored in `server/presets/`), so the checks and the
slicer agree about the machine.

## Print requests

The state machine of a print request. The planning tools take a request as far as `awaiting_review`; only
`start_print`, which needs the gated capability, goes further.

`drafted → awaiting_review → approved → armed → running → done`, ending in `failed`, `declined`, `cancelled` or
`expired`.

In the current tools, `start_print` approves a filed request, moves it to the front of its printer's queue and starts
it in one call. That call is the one a person approves in their harness; see [safety.md](safety.md). The server
refuses to start a request whose G-code changed since it was reviewed.

## Permissions: capabilities, not roles

An agent's reach is a set of capabilities (`read_workspace`, `write_workspace`, `run_cad`, `slice`, `simulate`,
`read_devices`, `request_print`, `manage_filament`, `feedback`, and the gated `start_print` and `camera`), granted by a mode in
`server.toml`:

- `ask`: read only (workspace and devices) plus feedback; the default of the permission type
- `design`: ask plus writing files, CAD, slicing and filament
- `plan`: design plus filing and managing print requests. This is the config default.

`extra = [...]` adds capabilities on top. **No mode grants `start_print` or `camera`**: full autonomy is meant to be a
later, deliberate change, not a setting someone drifts into. The server enforces this at the tool call.

## Workers

- **CAD:** `cad_build` runs the agent's build123d file in a child process with a hard 180 s limit and writes `.step`
  and `.stl` next to it, with bounding box, volume, mass (an upper bound, solid PLA), watertightness and warnings.
- **Slicing:** OrcaSlicer behind one trait so nothing else knows about Orca. It arranges the part on the plate itself
  (a part built at the origin would otherwise hang off the bed's corner).

## Choices that were considered and dropped

Desktop and mobile clients, a web client served by the server, and generated client types were all part of an earlier
plan to build a separate environment; none is needed while a harness is the front end. Revisit a phone client only if a
harness's own phone access turns out to be insufficient.
