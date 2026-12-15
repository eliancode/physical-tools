# Roadmap

Direction, not commitment. This is what is missing and what is undecided; priorities can change, and anything here
can be dropped. If you want to work on something listed, open an issue first so the design can be agreed.

## Not built yet

- **Digital twins.** The next big direction: a model of the person's physical world (the printers, the parts that
  exist, the room) that agents can reason and simulate against. It starts small, with the shared
  [memory of the physical world](agents.md#the-memory-of-the-physical-world): a plain list of observations every
  thread on the machine reads and adds to. How that grows into a structured twin (objects with geometry, where they
  are, links to their CAD and prints) is open. The context models agents make for fits (the phone a case goes around,
  see [simulation.md](simulation.md#context-modeling-and-fit-tests)) are a natural source of such objects.

- **Simulation**, designed in [simulation.md](simulation.md). Optional: agents simulate only when a run can answer a
  real question about the part, and say why on every run. The pieces, in a sensible order:
  - **Context modeling and fit tests** in the briefing: model what a part fits around (the phone, the cable plug),
    design the part around it, check the fit in CAD, then print only the critical section. This needs no new tools.
  - **The runner**: our own Rust installer (rattler, plus a PyPI backend) and runner for off-the-shelf engines, with a
    catalog file per engine.
  - **The simulation card**: a pre-built view in the viewer (field, flow, motion, plot, compare) that the agent
    configures and that follows the theme.
  - **The engines**: structural and thermal FEA, CFD, motion and soft bodies, with meshing and result conversion.

  No simulation tools ship today; the `simulate` capability exists but nothing uses it.
- **Opt-in print log.** Off by default. When turned on, the server keeps how each print turned out in a few words,
  with its printer, filament, preset and settings, on the machine. The print itself is not simulated; this data could
  later help build a model of how a printer prints. See [simulation.md](simulation.md#the-print-itself-is-not-simulated).
- **A project system.** v1 only has the default layout in the briefing. Open question: should a project-init tool
  write the project's chosen layout into its docs once, so later agents read it instead of guessing?
- **More printers.** The Elegoo Centauri Carbon 2 is the only built-in driver. Support is meant to grow gradually,
  mostly through the [plugin protocol](../server/docs/device-plugin-protocol.md).
- **Other harnesses.** Approval-on-every-call is verified for Claude Code (including via T3 Code). Codex, Cursor and
  others enforce permissions differently and need checking. The briefing's delivery to non-Claude providers is also open.
- **Network access.** Binding to a tailnet address exists in the config but has not been exercised end to end.
- **A NAS or object store** behind the blob-store interface.
- **Printer camera as a person-armed "watch the first layer" mode.** It would need a repeated, still
  person-approved, camera call. Undecided.

## Needs verification on hardware

- Pause, resume and stop on a real Centauri Carbon 2 (upload, start and a complete print have been checked).
- Starting a queued file on the CC2's own screen: that the screen lists uploaded files by name, and that the printer
  then reports that name, which is how the server recognizes the print.
- Whether the CC2 takes an upload while it still shows the previous print as finished.
- Whether the CC2 driver's wire format for resume (method 1023) is right; it comes from protocol notes only.

## Open design questions

- **Is the event log still the right shape?** It was designed to replay agent runs, which a harness now owns. It may
  still make sense for print and device state. If kept, events stay append-only and additive.
- **Exact auto-permission levels.** Starting a print is gated by the harness's ask-every-time with the server's
  capabilities as a second layer. Whether any future mode should grant more, and under what proof, is open. Full
  autonomy is meant to be a later, deliberate change.
- **Stronger separation between agent and guardrails**, such as shipping managed-settings instructions or running the
  server as a separate OS user. See [safety.md](safety.md).
- **Where the viewer's data limits sit** (decimated layers, page size) as parts get larger.
