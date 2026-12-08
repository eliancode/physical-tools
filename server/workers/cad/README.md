# physical-cad-worker

Runs an agent's build123d part file and exports `<name>.step` and `<name>.stl` next to it, then prints measurements
as JSON. The Rust server runs it as a child process; agents never run it themselves. Pinned: build123d 0.14.0, Python 3.12.

Setup: `./setup.sh` (needs [uv](https://docs.astral.sh/uv/); creates `.venv`, prints its python path). Tests: `.venv/bin/python -m pytest -q`.

```
.venv/bin/python cad_build.py --source /abs/path/part.py --out-dir /abs/dir [--name part] [--timeout-s 120]
```

- Result: the module-level `result`, else `part`, else the single Part/Compound/Solid at module level (a `BuildPart` works too).
- stdout: exactly one JSON object as the last line. Anything the script prints goes to stderr.
- Success: `{"ok": true, "name", "step", "stl", "bbox": {"min","max","size"}, "volume_mm3", "area_mm2", "solids", "valid", "watertight", "triangles", "solid_mass_pla_g", "warnings": [...]}`. `solid_mass_pla_g` is an upper bound (solid, 1.24 g/cm^3).
- Failure, exit code 1: `{"ok": false, "error": "...", "traceback_tail": "..."}`.
- Warnings: invalid shape, not watertight, more than one solid, any dimension over 256 mm (bed), any dimension under 0.4 mm.
- `--timeout-s` is checked between Python steps; a single long OCC call finishes before it takes effect.

Example: `examples/bracket.py` (40 x 20 x 30 mm L-bracket, two 3.4 mm holes, fillet).
