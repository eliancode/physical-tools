#!/usr/bin/env python3
"""Build one agent-written build123d part and export it; print measurements as one JSON line.

    python cad_build.py --source /abs/path/part.py --out-dir /abs/dir [--name part] [--timeout-s 120]

The source runs with its directory as cwd. Its result is the module-level variable `result`, else `part`, else the
single Part/Compound/Solid (or BuildPart) defined at module level. Writes <name>.step and <name>.stl into out-dir.
stdout carries exactly one JSON object as its last line; anything the script prints goes to stderr.
"""

import argparse
import contextlib
import json
import os
import re
import runpy
import signal
import struct
import sys
import traceback
from collections import Counter
from pathlib import Path

PLA_DENSITY_G_PER_CM3 = 1.24
BED_MM = 256.0
MIN_DIM_MM = 0.4
STL_TOLERANCE_MM = 0.01
STL_ANGULAR_TOLERANCE_RAD = 0.1
NAME_RE = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9_.-]{0,99}$")


class BuildError(Exception):
    """A failure the agent can act on; its message goes back verbatim."""


def _on_alarm(signum, frame):
    # Raised between Python bytecodes; a long OCC call finishes before the timeout takes effect.
    raise BuildError("timed out (the --timeout-s limit was reached)")


@contextlib.contextmanager
def stdout_to_stderr():
    """Point fd 1 (and sys.stdout) at stderr so stray prints never reach the JSON channel."""
    sys.stdout.flush()
    saved = os.dup(1)
    os.dup2(2, 1)
    real_stdout = sys.stdout
    sys.stdout = sys.stderr
    try:
        yield
    finally:
        sys.stdout.flush()
        sys.stdout = real_stdout
        os.dup2(saved, 1)
        os.close(saved)


def _shape_types():
    from build123d import BuildPart, Compound, Part, Solid

    return BuildPart, (Part, Compound, Solid)


def _as_shape(value):
    """Return the Part/Compound/Solid for value, or None if it is not a shape."""
    BuildPart, shape_types = _shape_types()
    if isinstance(value, BuildPart):
        value = value.part
    return value if isinstance(value, shape_types) else None


def find_result(namespace):
    for key in ("result", "part"):
        if key in namespace:
            shape = _as_shape(namespace[key])
            if shape is None:
                raise BuildError(
                    f"`{key}` is {type(namespace[key]).__name__}, not a build123d Part, Compound or Solid"
                )
            return shape
    BuildPart, shape_types = _shape_types()
    found = {}
    for key, value in namespace.items():
        if key.startswith("_"):
            continue
        shape = _as_shape(value)
        if shape is not None:
            found[id(shape)] = shape
    if len(found) == 1:
        return next(iter(found.values()))
    if not found:
        raise BuildError("no result found: assign the final shape to a module-level variable named `result`")
    raise BuildError(
        f"{len(found)} shapes at module level and none named `result`: assign the final shape to `result`"
    )


def run_source(source: Path):
    """Execute the agent's file and return the result shape. Raises BuildError or any exception it raised."""
    os.chdir(source.parent)
    sys.path.insert(0, str(source.parent))
    with stdout_to_stderr():
        namespace = runpy.run_path(str(source), run_name="__main__")
        return find_result(namespace)


def read_stl_triangles(path: Path):
    """Return a list of triangles, each a tuple of three (x, y, z) tuples. Handles binary and ASCII STL."""
    data = path.read_bytes()
    if len(data) >= 84:
        (count,) = struct.unpack_from("<I", data, 80)
        if len(data) == 84 + 50 * count:
            triangles = []
            offset = 84
            for _ in range(count):
                vals = struct.unpack_from("<12f", data, offset)
                triangles.append(
                    (tuple(vals[3:6]), tuple(vals[6:9]), tuple(vals[9:12]))
                )
                offset += 50
            return triangles
    triangles, verts = [], []
    for line in data.decode("ascii", errors="replace").splitlines():
        parts = line.split()
        if len(parts) == 4 and parts[0] == "vertex":
            verts.append(tuple(float(v) for v in parts[1:]))
            if len(verts) == 3:
                triangles.append(tuple(verts))
                verts = []
    return triangles


def mesh_is_watertight(triangles) -> bool:
    """Every undirected edge must be shared by exactly two triangles. Vertices are matched after rounding."""
    if not triangles:
        return False
    key = lambda v: tuple(round(c, 5) for c in v)  # noqa: E731
    edges = Counter()
    for a, b, c in triangles:
        ka, kb, kc = key(a), key(b), key(c)
        for u, v in ((ka, kb), (kb, kc), (kc, ka)):
            if u == v:
                continue  # degenerate edge
            edges[(u, v) if u < v else (v, u)] += 1
    return bool(edges) and all(n == 2 for n in edges.values())


def measure(shape, stl_path: Path, name: str, step_path: Path):
    bb = shape.bounding_box()
    mn = [bb.min.X, bb.min.Y, bb.min.Z]
    mx = [bb.max.X, bb.max.Y, bb.max.Z]
    size = [mx[i] - mn[i] for i in range(3)]
    volume = float(shape.volume)
    area = float(shape.area)
    solids = len(shape.solids())
    valid = bool(shape.is_valid)
    triangles = read_stl_triangles(stl_path)
    watertight = mesh_is_watertight(triangles)

    warnings = []
    if not valid:
        warnings.append("shape is not valid (build123d is_valid is false); check for self-intersections or bad booleans")
    if not watertight:
        warnings.append("STL mesh is not watertight: some edges are not shared by exactly two triangles")
    if solids > 1:
        warnings.append(f"{solids} solids: the part is several disconnected bodies")
    if max(size) > BED_MM:
        warnings.append(f"a bounding box dimension exceeds the {BED_MM:g} mm print bed (max {max(size):.2f} mm)")
    if min(size) < MIN_DIM_MM:
        warnings.append(f"a bounding box dimension is under {MIN_DIM_MM:g} mm (min {min(size):.3f} mm)")

    return {
        "ok": True,
        "name": name,
        "step": str(step_path),
        "stl": str(stl_path),
        "bbox": {"min": mn, "max": mx, "size": size},
        "volume_mm3": volume,
        "area_mm2": area,
        "solids": solids,
        "valid": valid,
        "watertight": watertight,
        "triangles": len(triangles),
        # Upper bound: a solid part at PLA density, no infill or walls.
        "solid_mass_pla_g": volume / 1000.0 * PLA_DENSITY_G_PER_CM3,
        "warnings": warnings,
    }


def build(source: Path, out_dir: Path, name: str) -> dict:
    from build123d import export_step, export_stl

    shape = run_source(source)
    if not shape.solids():
        raise BuildError("the result is empty: it contains no solids")

    out_dir.mkdir(parents=True, exist_ok=True)
    step_path = out_dir / f"{name}.step"
    stl_path = out_dir / f"{name}.stl"
    with stdout_to_stderr():
        export_step(shape, str(step_path))
        export_stl(
            shape,
            str(stl_path),
            tolerance=STL_TOLERANCE_MM,
            angular_tolerance=STL_ANGULAR_TOLERANCE_RAD,
        )
        return measure(shape, stl_path, name, step_path)


def parse_args(argv):
    p = argparse.ArgumentParser(description="Build a build123d part and export STEP + STL.")
    p.add_argument("--source", required=True, help="absolute path to the part .py file")
    p.add_argument("--out-dir", required=True, help="absolute directory for the outputs")
    p.add_argument("--name", help="output base name (default: the source file's stem)")
    p.add_argument("--timeout-s", type=int, default=120)
    return p.parse_args(argv)


def fail(message: str, tb: str = "") -> int:
    tail = "\n".join(tb.rstrip().splitlines()[-15:]) if tb else ""
    print(json.dumps({"ok": False, "error": message, "traceback_tail": tail}), flush=True)
    return 1


def main(argv=None) -> int:
    try:
        args = parse_args(argv)
    except SystemExit:
        return fail("usage: cad_build.py --source /abs/part.py --out-dir /abs/dir [--name n] [--timeout-s 120]")

    try:
        source = Path(args.source).resolve()
        out_dir = Path(args.out_dir).resolve()
        if not source.is_file():
            return fail(f"source file not found: {source}")
        if source.suffix != ".py":
            return fail(f"source must be a .py file: {source}")
        name = args.name or source.stem
        if not NAME_RE.match(name):
            return fail(f"invalid --name {name!r}: use letters, digits, '_', '-', '.'")
        if args.timeout_s <= 0:
            return fail("--timeout-s must be positive")

        signal.signal(signal.SIGALRM, _on_alarm)
        signal.alarm(args.timeout_s)
        result = build(source, out_dir, name)
        signal.alarm(0)
    except BaseException as exc:  # the agent gets JSON for every outcome, including the user's sys.exit
        signal.alarm(0)
        if isinstance(exc, KeyboardInterrupt):
            raise
        if isinstance(exc, BuildError):
            return fail(str(exc))
        if isinstance(exc, SystemExit):
            return fail(f"the script called sys.exit({exc.code!r})", traceback.format_exc())
        return fail(f"{type(exc).__name__}: {exc}", traceback.format_exc())

    print(json.dumps(result), flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
