# Simulation

> **Planned, not built.** This page is the design. No simulation tool ships yet; the `simulate` capability exists
> (the `design` and `plan` modes grant it) but nothing uses it. It describes current direction, not a commitment; see
> the [roadmap](roadmap.md).

A part exists twice: once as a physical object, and once as its digital model, simulations and the models of what it
touches. The two should stay closely connected. Simulation is one way to learn something about the physical part
before printing it. It is **optional**: an agent uses it when it can answer a real question about the part, and skips it
otherwise.

## When to simulate

The agent decides, following the rules below. Nobody approves a run, but every run states why it exists (see
[Every run says why](#every-run-says-why)), and the person sees that on the card.

Simulating everything would give the best answers, but it would usually not be worth it. Setting up a model costs
tokens, a run costs time and computing power, and some problems cannot be simulated well at all. So simulation is used
**partially**: only where it proves something that matters for this part.

### Skip it

- **Parts with no technical function.** Decorations, figures, signs, a Christmas ornament. If it only has to look
  right, look at it in the CAD viewer.
- **Simple parts that existing designs already solve.** A cable clip, a spacer, a hook for a light coat. Proven
  dimensions and the design rules in the briefing are enough.
- **When a test print answers faster.** A 10 minute print of the critical section often beats an hour of setting up a
  model. Fit is almost always checked this way ([context modeling and fit tests](#context-modeling-and-fit-tests)).
- **When the result would change nothing.** If no outcome of the run would change the design, the material or the
  print orientation, do not run it.

### Use it

- **The part carries a load and a failure matters**: a bracket, a hinge, a mount, something that holds weight or
  takes impact, or a part that is expensive or slow to reprint.
- **The question is hard to test by printing**: airflow through a duct, heat near a motor or a lamp, a snap fit's
  strain, how a flexible part deforms.
- **Comparing variants**: rib or no rib, 3 or 4 walls, which of two shapes guides the air better. A relative answer
  is often more reliable than an absolute one.

### How much

The smallest model that answers the question:

1. A hand calculation, if one settles it (a beam formula, a pressure drop).
2. Only the critical feature, not the whole assembly: the clip, the hinge pin, the duct's bend.
3. Linear and static before nonlinear or transient, 2D before 3D when the geometry allows it, a coarse mesh before a
   fine one.

### Every run says why

`run_simulation` refuses a run without a `question` (what the run should find out), a `decision` (what changes
depending on the answer) and its `assumptions` (load, fixation, material values). A short limit applies to each, so
they stay readable. The card shows them next to the result, with a verdict.

### Results are estimates

A printed part is not the solid, uniform material most solvers assume. It is weaker between layers, and its infill
and walls matter. So the agent uses the weaker values for the layer direction and a safety factor, and says so in the
assumptions. A simulation narrows the choice. A print still decides.

## Context modeling and fit tests

This is a modeling technique, not a simulation, and it belongs to every part that has to fit something.

**Model what the part fits around, then the part.** For a phone case, the agent first models the phone and the cable
plug as their own CAD bodies, from measurements the person takes. It then designs the case around them: the case is
built from those bodies plus clearance, never from numbers typed into the case alone. Example: a phone case needed two
prints with feedback in between. With the phone and the plug modeled first, the cutouts follow from where the port and
buttons really are.

- **The context models are CAD like the part.** By default they live next to it (`cad/<part>/context/<object>.py`),
  with each measurement and where it came from in the part's log. A context model that several parts use can move to
  a shared place in the project. Measured objects can later become part of the [digital twin](roadmap.md).
- **Check the fit in CAD first.** The part and its context must not intersect, and the clearance at each interface
  (port, buttons, the snap edge) is measured in the model, not guessed.
- **Then a fit test.** Print only the critical section (a ring around the buttons, the corner with the port, a short
  piece of the snap edge) before the whole part. It takes minutes, and it tests the printer's real tolerances, which no
  model knows. One change per fit test, so the log says what helped.

## The runner

The server installs and runs off-the-shelf simulation engines itself. It must be a reliable runner, not a thin
wrapper. Agents write the simulation inputs themselves, using the engines' own formats. There are no tools for one kind
of object and no custom solvers.

### Principles

- **Our own installer, in Rust.** No `pixi`, `conda` or `pip` process. The server resolves and installs packages
  itself with the [rattler](https://github.com/conda/rattler) crates (the library `pixi` is built on). Engines that are
  only on PyPI (Genesis, Warp, Taichi) need a PyPI backend next to it (rattler's PyPI interop or uv's crates). Writing
  our own solver or package format reader would add nothing.
- **Nothing implicit.** `run_simulation` on an engine that is not installed fails with `not_installed` and the exact
  install call. It never downloads anything. Only `install_simulator` installs.
- **Installed means verified.** An engine counts as installed only after its smoke check passes and a receipt (exact
  packages and hashes) is written. An interrupted install shows as `broken`, never as installed.
- **One store per user, no sudo.** Under the server's data directory. Every agent, project and the CLI see the same
  installs. A copy found on the system (`/usr/bin/ccx`) is reported, never used or changed.
- **Agents may do everything the CLI can**: list, install, run, cancel, uninstall, clean the cache. Limits are
  enforced at the call, for agents and the person alike: not enough disk space, removing an engine a run is using, too
  many runs at once, a working folder outside the project.
- **Not a sandbox.** A run is a program from the engine's own environment, run as the person's OS user. It starts with
  a clean environment, so the server's tokens and secrets do not reach it. The limits prevent mistakes, not a
  determined attacker.

### Catalog

One TOML file per engine, compiled into the binary and checked by a test: id, pinned version, packages, the programs a
run may start, the smoke check, GPU need, approximate size, and short usage notes for agents (input format, how to
run, what it writes). It also names how the engine's results become the card's [result format](#the-simulation-card).

### Runs

- The program runs directly (no shell), in its own process group, with its logs written to the run's folder. Time
  limit: 600 s by default, at most 24 h. At the limit it is stopped.
- States: `running`, `succeeded`, `failed`, `timed_out`, `cancelled`, `lost` (gone after a server restart).
- The result lists the files the run created or changed, the exit code, the duration and the end of each log. The call
  waits up to `wait_s` and then returns the run id, so a long run does not block the agent.

### Tools

| Tool | Capability | What it does |
|---|---|---|
| `list_simulators` | `read_workspace` | The catalog with status, size and GPU need, filtered by domain |
| `simulator_info` | `read_workspace` | One engine: version, programs, status, receipt, usage notes |
| `install_simulator` | `simulate` | Installs one engine (reinstall with `force`) |
| `uninstall_simulator` | `simulate` | Removes it; refused while a run uses it |
| `run_simulation` | `simulate` | Starts a run, with its question, decision and assumptions |
| `simulation_status` | `read_workspace` | One run, or the recent ones |
| `cancel_simulation` | `simulate` | Stops a run |
| `show_simulation` | `read_workspace` | Draws the result card for the person |

The person gets the same as `physical-server sim …` on the command line, which works with the server down.

## The simulation card

The result is shown in a pre-built element of the viewer, like the print card. It is the same MCP App, so it follows
the theme (see [cards follow the theme](agents.md#the-viewer)) and updates itself. The agent does not write HTML: it
chooses what to show, and the card does the drawing.

**One card per question.** Runs are many while the agent iterates; the card is drawn by `show_simulation` when there
is a result worth showing, not on every run.

**The result format.** Each engine's output (VTU, CalculiX `.frd`, an OpenFOAM case, a MuJoCo trajectory) is turned
into one common format: a mesh with fields per time step, or poses over time for motion. The card pages it like the G-code
view, so large results stay usable.

**Views**, one per kind of simulation:

| View | For | What it draws |
|---|---|---|
| `field` | Structural and thermal FEA | A field on the part (stress, displacement, temperature), optionally the deformed shape |
| `flow` | CFD | Section planes, streamlines, pressure or speed on surfaces |
| `motion` | Multibody and soft bodies | The bodies or particles over time, with a timeline |
| `plot` | Any | Values over time or over a parameter (force against displacement, temperature against time) |
| `compare` | Any | Up to four variants side by side, on one shared scale |

**What the agent configures**, all optional, each with limits:

- The field and component, the unit, and the scale: automatic, fixed, or relative to a limit (the material's
  allowable stress), with values over the limit highlighted.
- Deformation scale, section planes, the time step or animation, the camera.
- Context models shown faintly around the part (the phone in its case).
- Up to five short labels on points ("max 18 MPa"), and the summary: question, decision, assumptions, and a verdict
  (`ok`, `fails`, `unclear`) with one line of reason.

The card's frame and text follow the theme. The colour scale for values is the one exception: a fixed, perceptually
even scale (diverging for signed values) that reads the same in light and dark themes, because a stress plot must not
change meaning with the theme. This is a default and can change.

## Engines

Three domains to start with, as catalog files. Meshing and conversion tools come with them, because almost every run
needs a mesh first.

| Domain | Engines |
|---|---|
| Structural and thermal FEA | CalculiX, FEniCSx, Code_Aster, scikit-fem, SfePy, Elmer FEM |
| Fluids (CFD) | OpenFOAM, SU2 |
| Motion and soft bodies | MuJoCo, Project Chrono, PyBullet, Genesis (soft bodies, uses the GPU), NVIDIA Warp, Taichi |
| Meshing and results | Gmsh, meshio, PyVista |

Coupling between them (fluid and structure, through preCICE) can come later. Engines that are not packaged for conda or
PyPI (Elmer) need a source or binary backend.

## The print itself is not simulated

Predicting how the printer prints a part (warping, sagging overhangs, weak layers) is not simulated. The slicer
already says whether a part can be printed, and no available model predicts the rest well enough to be worth it.

Instead, there will be an **opt-in print log**, off by default: when the person turns it on in `server.toml`, the
server keeps, for each print, how it turned out in a few words (from the person, through the agent) together with
its metadata: printer, filament, preset, settings changed, weight, time and size. It builds on the
[memory of the physical world](agents.md#the-memory-of-the-physical-world) and stays on the machine. Later, it could
help build a model of how this printer prints.
