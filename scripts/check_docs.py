#!/usr/bin/env python3
"""Check the standards snapshot and authored links outside its docs root."""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
STANDARDS = ROOT / ".standards"
sys.path.insert(0, str(STANDARDS / "docs_policy"))
from markdown import local_target, markdown_targets

ENTRYPOINTS = [
    "README.md", "AGENTS.md", "CONTRIBUTING.md", "crates/gateway/README.md",
    "crates/gateway/ADAPTER_CONTRACT.md", "crates/library/README.md",
    "crates/python-host/README.md", "tools/pitlord/README.md",
]


def main() -> int:
    findings = []
    manifest = json.loads((STANDARDS / "manifest.json").read_text(encoding="utf-8"))
    for name, digest in sorted(manifest["files"].items()):
        path = STANDARDS / name
        if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            findings.append(f"Standards snapshot differs at {name}. Refresh it with sync_checker.py.")
    for name in ENTRYPOINTS:
        source = ROOT / name
        if not source.is_file():
            findings.append(f"Missing entry point: {name}")
            continue
        for target in markdown_targets(source.read_text(encoding="utf-8")):
            resolved = local_target(source, target, ROOT)
            if resolved is not None and not resolved.exists():
                findings.append(f"{name}: broken link {target}")
    for finding in findings:
        print(finding, file=sys.stderr)
    if findings:
        return 1
    print("Standards snapshot and contributor entry-point links passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
