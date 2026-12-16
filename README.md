<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/amp-dark.webp">
    <img src="docs/images/amp-light.webp" width="100%" alt="physicals: 3D printing for coding agents in T3 Code. An orange replacement volume knob on an amplifier.">
  </picture>
</h1>

**Install with your agent.** Paste this into a T3 Code thread:

```text
Install https://github.com/eliancode/physicals in T3 Code.
If I have several T3 Code devices, ask me which ones first.
```

**Design and 3D print parts from a [T3 Code](https://github.com/pingdotgg/t3code) chat.**
physicals is a local MCP server that lets your agent write a CAD model, slice it, run your printer and, when a question
needs it, simulate the part with off-the-shelf solvers.
You can rotate the model, inspect each layer and decide when to print without leaving the thread.

Printing, the queue and filament tracking work today, and simulation is built with 17 engines. **CAD is in active development.** Already have an STL or 3MF? Start with [slicing](#inspect-the-layers).

[Set up T3 Code](#set-up-t3-code) &nbsp; / &nbsp; [Example part](docs/knob.py) &nbsp; / &nbsp; [Safety](docs/safety.md) &nbsp; / &nbsp; [Roadmap](docs/roadmap.md)

## Replace a missing volume knob

> **You** &nbsp; I lost the volume knob on my amp. Make me a ribbed one, 32 mm across.
>
> **Agent** &nbsp; Is the shaft round or flat on one side? Can you measure its diameter, the distance from the flat to the opposite edge, and how far it sticks out?
>
> **You** &nbsp; One flat side. 6 mm diameter, 4.5 mm across the flat, 12 mm long.

<p>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/knob-dark.webp">
    <img src="docs/images/knob-light.webp" width="100%" alt="A dimensioned 32 mm knob and its CAD model, viewed from behind. The D-shaped socket engages the flat on the shaft.">
  </picture>
</p>

The flat stops the knob from spinning on the shaft. The agent puts those measurements in
[knob.py](docs/knob.py) and leaves a little room for the fit. If it's too tight, the next revision is a one-line change:

```diff
- CLEARANCE = 0.1
+ CLEARANCE = 0.2
```

`cad_build` runs the Python model, checks the solid and exports STEP and STL files. Ask to see the model and you can rotate it in chat.
The agent records measurements, decisions and test fits beside the source so the next session can pick up there.

## Inspect the layers

The agent calls `slice_model` with **PLA, standard quality, supports off**. OrcaSlicer uses the printer's preset.
The knob prints face down, so the socket stays open at the top. Scrub through the layers on the print request card to see where it starts.

<p>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/layers-dark.webp">
    <img src="docs/images/layers-light.webp" width="100%" alt="Toolpaths at layers 4, 42 and 80: the recessed pointer, sparse infill around the socket, then the closed back with its D-shaped opening.">
  </picture>
</p>

**80 layers at 0.20 mm · 14 min 14 s · ~5.8 g PLA**

When the agent calls `file_print_request`, the server reads the G-code itself. It checks bed limits, temperatures,
extrusion, heater shutdown and more. If any of the [13 checks](docs/safety.md#the-layers) fail, it refuses the request.
If they pass, the request waits for you: **Print**, **Add to queue** or **Decline** on its card, the only card a
print adds to the chat.

*Fictional chat and queue. Estimates come from slicing [this model](docs/knob.py) for an Elegoo Centauri Carbon 2.
The fit hasn't been tested on hardware.*

## Queue it now, print it later

> **You** &nbsp; Put the knob after the cable clips. I'll clear the bed when I get home.

| Printer queue | Part | What happens next |
| :--- | :--- | :--- |
| Printing | Cable clips | 8 minutes left |
| First in line | **Volume knob** | Waits for a clear bed |
| Second in line | Desk feet | Drag to reorder, or remove it |

Approving `queue_print` reserves a place. **Finishing the clips doesn't start the knob.** Remove the clips, check the
filament and press start on the print's card, the queue card or the desktop notification. You can also approve `start_print` in chat,
including a one-off start time like *not before 7 pm*.

When the job ends, the server updates the spool balance and [messages the original T3 Code thread](docs/agents.md#calling-the-agent-back-when-a-print-ends).

> **Agent** &nbsp; The knob finished printing. Does it slide on, and does the flat catch when you turn it?

## Set up T3 Code

You'll need Linux with systemd, Rust, [uv](https://docs.astral.sh/uv/), `jq` and an [OrcaSlicer](https://github.com/SoftFever/OrcaSlicer) AppImage in `~/Applications`.

1. [Configure your printer](server/docs/install.md#describe-your-printer) and install the server. Keep its access code outside the repo.

   ```sh
   git clone https://github.com/eliancode/physicals
   cd physicals/server
   deploy/install.sh --dry-run
   deploy/install.sh --enable
   physical-server doctor
   ```

2. In **T3 Code → Settings → MCP servers**, add `physical` at `http://127.0.0.1:7878/mcp`.
3. Try a read-only request: **“What's on the printer, and how much filament is left?”**

**Updates.** Run `physical-update` for the latest release, or `physical-update --track dev` to follow `main`.
Enable [hourly updates](server/docs/install.md#updates), which wait until a restart is safe, with `physical-update --auto on`.

**Approvals.** The installer adds a Claude Code hook that asks before each queue, start, cancel or camera call.
This is verified with Claude Code in T3 Code. Check other clients before enabling print control. The local HTTP API
has no authentication. [Read the safety limits](docs/safety.md#what-this-does-not-protect-against).

**Hardware.** The built-in driver controls an Elegoo Centauri Carbon 2 in LAN-only mode. The 50 bundled printer
presets are for slicing. To control another printer, [add a device plugin](server/docs/device-plugin-protocol.md).

<details>
<summary><strong>Tool reference and implementation</strong></summary>

| Task | MCP tools |
| --- | --- |
| Get oriented | `physical_briefing`, `list_devices`, `printer_status`, `list_presets` |
| Design and slice | `cad_build`, `slice_model` |
| Review requests | `file_print_request`, `withdraw_print_request`, `decline_print_request` |
| Manage the queue | `queue_status`, `reorder_queue`, `remove_from_queue`, `unschedule_print` |
| Show you something | `show_card` (queue, printers, filament or model) |
| Control the printer | `queue_print`, `start_print`, `cancel_print`, `printer_snapshot` |
| Track filament | `list_filament`, `add_spool`, `load_spool`, `remove_spool` |
| Simulate | `list_simulators`, `simulator_info`, `install_simulator`, `uninstall_simulator`, `run_simulation`, `simulation_status`, `cancel_simulation`, `clean_simulator_cache` |
| Show a simulation result | `show_simulation` |
| Remember the physical world | `recall_observations`, `record_observation` |
| Give feedback | `file_feedback`, `list_feedback` |

One Rust service with SQLite, [build123d](https://github.com/gumyr/build123d) for CAD,
OrcaSlicer for slicing and [three.js](https://threejs.org) for the in-chat viewer.
Other MCP clients can use the tools without the embedded viewer. Thanks to the elegoo-homeassistant project
for its notes on the Centauri Carbon protocol.

[Architecture](docs/architecture.md) · [Agent workflow](docs/agents.md) · [Server](server/README.md) · [HTTP API](server/docs/api-v1.md)

</details>

[Install guide](server/docs/install.md) · [Contributing](CONTRIBUTING.md) · [MIT license](LICENSE) ·
[OrcaSlicer presets](server/presets/) retain their AGPL-3.0 license.
