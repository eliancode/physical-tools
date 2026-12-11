#!/usr/bin/env python3
"""Flatten OrcaSlicer preset inheritance chains into self-contained JSON files.

Reads `server/presets/manifest.json` and resolves each printer's machine, process,
and filament profiles (following `inherits` and `include` chains) from an
OrcaSlicer `resources/profiles` directory into `server/presets/<family>/`.

Usage:
    python3 server/scripts/extract-presets.py /path/to/OrcaSlicer/resources/profiles
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Any

META_SKIP_ON_INCLUDE = {
    "type",
    "name",
    "from",
    "instantiation",
    "inherits",
    "include",
    "setting_id",
    "description",
}


class ProfileLibrary:
    def __init__(self, profiles_root: Path) -> None:
        self.root = profiles_root
        self._stores: dict[str, dict[tuple[str, str], dict[str, Any]]] = {}
        self._cache: dict[tuple[str, str, str], dict[str, Any]] = {}

    def _store(self, vendor: str) -> dict[tuple[str, str], dict[str, Any]]:
        if vendor not in self._stores:
            vdir = self.root / vendor
            store: dict[tuple[str, str], dict[str, Any]] = {}
            for kind in ("machine", "process", "filament"):
                kdir = vdir / kind
                if not kdir.is_dir():
                    continue
                for path in sorted(kdir.rglob("*.json")):
                    data = json.loads(path.read_text(encoding="utf-8"))
                    name = data.get("name")
                    if name:
                        store[(kind, name)] = data
            self._stores[vendor] = store
        return self._stores[vendor]

    def _lookup(self, vendor: str, kind: str, name: str) -> tuple[dict[str, Any], str]:
        for candidate in (vendor, "OrcaFilamentLibrary", "BBL"):
            if candidate == "OrcaFilamentLibrary" and kind != "filament":
                continue
            store = self._store(candidate)
            if (kind, name) in store:
                return store[(kind, name)], candidate
        raise KeyError(f"missing OrcaSlicer preset ({vendor}, {kind}, {name!r})")

    def flatten(
        self, vendor: str, kind: str, name: str, seen: frozenset[str] = frozenset()
    ) -> dict[str, Any]:
        key = (vendor, kind, name)
        if key in self._cache:
            return dict(self._cache[key])
        if name in seen:
            raise RuntimeError(f"inheritance cycle at {name!r}")
        next_seen = seen | {name}
        raw, found_vendor = self._lookup(vendor, kind, name)
        own = dict(raw)
        parent = own.pop("inherits", None)
        includes = own.pop("include", None)

        merged: dict[str, Any] = (
            self.flatten(found_vendor, kind, parent, next_seen) if parent else {}
        )
        if includes:
            for inc_name in includes:
                inc = self.flatten(found_vendor, kind, inc_name, next_seen)
                for k, v in inc.items():
                    if k not in META_SKIP_ON_INCLUDE:
                        merged[k] = v
        merged.update(own)
        merged.pop("instantiation", None)
        self._cache[key] = merged
        return dict(merged)


def dump_json(data: dict[str, Any]) -> str:
    return json.dumps(data, indent=2, sort_keys=True, ensure_ascii=False) + "\n"


def extract(profiles_root: Path, presets_dir: Path) -> None:
    manifest_path = presets_dir / "manifest.json"
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    lib = ProfileLibrary(profiles_root)

    printers = manifest["printers"]
    for entry in printers:
        family = entry["family"]
        vendor = entry["vendor"]
        out_dir = presets_dir / family
        out_dir.mkdir(parents=True, exist_ok=True)

        expected_files: set[str] = set()

        machine = lib.flatten(vendor, "machine", entry["machine"])
        (out_dir / "machine.json").write_text(dump_json(machine), encoding="utf-8")
        expected_files.add("machine.json")

        for quality, proc_name in entry["processes"].items():
            fname = f"process_{quality}.json"
            proc = lib.flatten(vendor, "process", proc_name)
            (out_dir / fname).write_text(dump_json(proc), encoding="utf-8")
            expected_files.add(fname)

        for material, fil_spec in entry["filaments"].items():
            if isinstance(fil_spec, dict):
                fil_vendor, fil_name = fil_spec["vendor"], fil_spec["name"]
            else:
                fil_vendor, fil_name = vendor, fil_spec
            fname = f"filament_{material}.json"
            fil = lib.flatten(fil_vendor, "filament", fil_name)
            (out_dir / fname).write_text(dump_json(fil), encoding="utf-8")
            expected_files.add(fname)

        for existing in out_dir.glob("*.json"):
            if existing.name not in expected_files:
                existing.unlink()

    print(f"Extracted {len(printers)} printer preset families into {presets_dir}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "profiles_root",
        type=Path,
        help="Path to OrcaSlicer resources/profiles directory",
    )
    parser.add_argument(
        "--presets-dir",
        type=Path,
        default=Path(__file__).resolve().parent.parent / "presets",
        help="Destination presets directory (default: server/presets)",
    )
    args = parser.parse_args()
    extract(args.profiles_root, args.presets_dir)


if __name__ == "__main__":
    main()
