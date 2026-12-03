#!/usr/bin/env python3
"""Check application startup without opening audio or MIDI devices."""

import argparse
import json
import os
from pathlib import Path
import subprocess


ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--engine", type=Path, default=ROOT / "target/debug/meldritch2")
    parser.add_argument(
        "--lua-root", type=Path,
        default=Path(os.environ.get("MELDRITCH_LUA_ROOT", ROOT.parent / "meldritch-lua")),
    )
    parser.add_argument("--portable", action="store_true", help="skip VST3 applications")
    args = parser.parse_args()
    engine = args.engine.resolve()
    lua_root = args.lua_root.resolve()
    catalog = lua_root / "libraries/catalog.json"
    manifests = sorted((lua_root / "applications").glob("*/application.json"))
    if not engine.is_file() or not os.access(engine, os.X_OK):
        parser.error(f"engine is missing or is not executable: {engine}")
    if not manifests or not catalog.is_file():
        parser.error(f"expected application manifests and a library catalog in {lua_root}")

    env = os.environ | {"MELDRITCH_LUA_CATALOG": str(catalog)}
    if args.portable:
        env["MELDRITCH_PLAYGROUND_NATIVE_ONLY"] = "1"

    failures = 0
    skipped = 0
    for manifest in manifests:
        app = manifest.parent
        try:
            if args.portable and "vst3.host" in json.loads(manifest.read_text())["capabilities"]:
                print(f"SKIP {app.name} (VST3)", flush=True)
                skipped += 1
                continue
            result = subprocess.run(
                [engine, "perform", app, "--check"], cwd=ROOT, env=env,
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=60,
            )
            if result.returncode == 0:
                print(f"PASS {app.name}", flush=True)
                continue
            print(f"FAIL {app.name} (exit {result.returncode})\n{result.stdout}", flush=True)
        except subprocess.TimeoutExpired:
            print(f"FAIL {app.name} (startup exceeded 60 seconds)", flush=True)
        except (OSError, ValueError, KeyError) as error:
            print(f"FAIL {app.name} ({error})", flush=True)
        failures += 1

    passed = len(manifests) - failures - skipped
    print(f"Startup checks: {passed} passed, {failures} failed, {skipped} skipped")
    return int(failures > 0 or passed == 0)


if __name__ == "__main__":
    raise SystemExit(main())
