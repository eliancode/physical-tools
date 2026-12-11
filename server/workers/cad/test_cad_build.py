"""Runs cad_build.py as the server does: a child process, JSON on the last stdout line, files in an out dir."""

import json
import subprocess
import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent
CLI = HERE / "cad_build.py"
EXAMPLE = HERE / "examples" / "bracket.py"


def run_cli(source: Path, out_dir: Path, *extra: str):
    proc = subprocess.run(
        [sys.executable, str(CLI), "--source", str(source), "--out-dir", str(out_dir), *extra],
        capture_output=True,
        text=True,
        timeout=300,
    )
    lines = [line for line in proc.stdout.splitlines() if line.strip()]
    assert lines, f"no stdout; stderr: {proc.stderr[-2000:]}"
    return proc.returncode, json.loads(lines[-1]), proc


def write(tmp: Path, name: str, text: str) -> Path:
    path = tmp / name
    path.write_text(text)
    return path


def test_example_builds_and_exports(tmp_path):
    out = tmp_path / "out"
    code, data, proc = run_cli(EXAMPLE, out)
    assert code == 0, proc.stderr
    assert data["ok"] is True
    assert data["name"] == "bracket"
    assert Path(data["step"]) == out / "bracket.step" and Path(data["step"]).stat().st_size > 0
    assert Path(data["stl"]) == out / "bracket.stl" and Path(data["stl"]).stat().st_size > 0
    assert data["bbox"]["size"] == pytest.approx([40.0, 20.0, 30.0], abs=1e-6)
    assert data["bbox"]["min"] == pytest.approx([0.0, 0.0, 0.0], abs=1e-6)
    assert data["solids"] == 1
    assert data["valid"] is True
    assert data["watertight"] is True
    assert data["triangles"] > 0
    # Volume is about 3983 mm^3 (foot + upright - overlap - holes + fillet), so roughly 4.9 g upper bound.
    assert data["volume_mm3"] == pytest.approx(3983, rel=0.01)
    assert data["solid_mass_pla_g"] == pytest.approx(data["volume_mm3"] / 1000 * 1.24)
    assert data["warnings"] == []


def test_stdout_is_only_json_when_script_prints(tmp_path):
    src = write(
        tmp_path,
        "chatty.py",
        "print('hello from the agent script')\n"
        "from build123d import Box\n"
        "result = Box(10, 10, 10)\n",
    )
    code, data, _ = run_cli(src, tmp_path / "out")
    assert code == 0
    assert data["ok"] is True


def test_syntax_error_reports_json(tmp_path):
    src = write(tmp_path, "broken.py", "from build123d import Box\nresult = Box(10, 10\n")
    code, data, _ = run_cli(src, tmp_path / "out")
    assert code == 1
    assert data["ok"] is False
    assert "SyntaxError" in data["error"]
    assert data["traceback_tail"]
    assert not (tmp_path / "out" / "broken.step").exists()


def test_no_result_asks_for_result_variable(tmp_path):
    src = write(
        tmp_path,
        "noresult.py",
        "from build123d import Box, Cylinder\na = Box(10, 10, 10)\nb = Cylinder(2, 5)\n",
    )
    code, data, _ = run_cli(src, tmp_path / "out")
    assert code == 1
    assert data["ok"] is False
    assert "result" in data["error"]


def test_single_module_level_shape_is_found_without_result(tmp_path):
    src = write(tmp_path, "single.py", "from build123d import Box\nmy_box = Box(5, 6, 7)\n")
    code, data, _ = run_cli(src, tmp_path / "out", "--name", "single_box")
    assert code == 0
    assert data["name"] == "single_box"
    assert data["bbox"]["size"] == pytest.approx([5, 6, 7], abs=1e-6)
    assert (tmp_path / "out" / "single_box.stl").exists()


def test_oversized_part_gets_bed_warning(tmp_path):
    src = write(tmp_path, "big.py", "from build123d import Box\nresult = Box(300, 10, 10)\n")
    code, data, _ = run_cli(src, tmp_path / "out")
    assert code == 0
    assert any("256" in w for w in data["warnings"])


def test_missing_source_reports_json(tmp_path):
    code, data, _ = run_cli(tmp_path / "nope.py", tmp_path / "out")
    assert code == 1
    assert data["ok"] is False
    assert "not found" in data["error"]


def test_timeout_is_enforced(tmp_path):
    src = write(tmp_path, "slow.py", "import time\ntime.sleep(30)\nfrom build123d import Box\nresult = Box(1, 1, 1)\n")
    code, data, _ = run_cli(src, tmp_path / "out", "--timeout-s", "1")
    assert code == 1
    assert data["ok"] is False
    assert "timed out" in data["error"]


def test_degenerate_triangles_are_not_watertight():
    import cad_build

    degenerate = [((0.0, 0.0, 0.0), (0.0, 0.0, 0.0), (0.0, 0.0, 0.0))]
    assert cad_build.mesh_is_watertight(degenerate) is False
