"""Compare the planned pins with Boat manifests; only prepare decides actual reuse."""

import json
from pathlib import Path
import sys


def read(name):
    return json.loads((work / name).read_text())


def check():
    plan = read("plan")
    catalog = read("catalog")
    if catalog["version"] != 2 or not isinstance(catalog["manifests"], list):
        raise ValueError
    pins = {"rust": plan["rust"], "bcode": plan["bcode"], "bmux": plan["bmux"]}
    latest = {}
    for m in catalog["manifests"]:
        if m["pack"]["provider"] != "boat" or m["name"] not in pins:
            continue
        if m["generation"] > generation:
            if mode == "verify":
                raise ValueError
            return "superseded"
        latest[m["name"]] = m

    rust = latest.get("rust", {})
    for name, pin in pins.items():
        m = latest.get(name)
        if (
            not m
            or m["platform"] != rust["platform"]
            or m["dependencies"]
            != ({} if name == "rust" else {"rust": rust["build_id"]})
            or m["input" if name == "rust" else "revision"] != pin
            or (force and m["generation"] != generation)
        ):
            if mode == "verify":
                raise ValueError
            return "prepare"
    # A complete graph at the same commits also pins every CI script and recipe.
    # A partial publication may still need receipts after a lost acknowledgement.
    if mode == "plan" and all(m["generation"] < generation for m in latest.values()):
        return "unchanged"
    for name, m in latest.items():
        path = f"{name}.json"
        if mode == "plan" and not (work / path).exists():
            return "prepare"
        receipt = read(path)
        fields = ("name", "build_id", "revision", "input", "platform", "dependencies")
        size = m["pack"]["bytes"] + (m["pack"].get("later") or {}).get("bytes", 0)
        if (
            any(receipt[k] != m[k] for k in fields)
            or receipt["generation"] != generation
            or receipt["bytes"] != size
        ):
            if mode == "verify":
                raise ValueError
            return "prepare"
    return "verified"


if __name__ == "__main__":
    _, mode, directory, number, forced = sys.argv
    work, generation, force = Path(directory), int(number), forced == "true"
    try:
        print(check())
    except (ValueError, KeyError, TypeError, OSError):
        sys.exit("::error::Invalid layer catalog or unverified publication receipts")
