#!/usr/bin/env python3
"""Refresh the Rust graph and enforce Mercury's Pitlord policy."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
POLICY = Path("tools/pitlord/policy.json")


def executable(flag: str | None, name: str) -> str:
    if flag is not None:
        return str(Path(flag).resolve(strict=True))
    found = shutil.which(name)
    if not found:
        raise RuntimeError(f"Missing {name}. Pass --{name} or put the pinned executable on PATH.")
    return found


def run(command: list[str], repo: Path, deadline: float) -> str:
    timeout = min(120, deadline - time.monotonic())
    if timeout <= 0:
        raise RuntimeError("Semantic architecture check reached its overall timeout")
    print("+ " + subprocess.list2cmdline(command), flush=True)
    group = {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP} if os.name == "nt" else {"start_new_session": True}
    with subprocess.Popen(command, cwd=repo, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, encoding="utf-8", errors="replace", **group) as process:
        try:
            output, errors = process.communicate(timeout=timeout)
        except subprocess.TimeoutExpired as error:
            if os.name == "nt":
                subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"], capture_output=True)
            else:
                os.killpg(process.pid, signal.SIGKILL)
            process.communicate()
            raise RuntimeError(f"{Path(command[0]).name} timed out after {timeout:.0f}s") from error
    if errors:
        print(errors, file=sys.stderr, end="")
    if process.returncode != 0:
        print(output, end="")
        raise RuntimeError(f"{Path(command[0]).name} exited with {process.returncode}")
    return output


def require_evidence(analysis: dict, policy: Path) -> None:
    if analysis.get("schema") != "pitlord.area-analysis.v1":
        raise RuntimeError("Unknown Pitlord area-analysis schema")
    required = {area["id"] for area in json.loads(policy.read_text(encoding="utf-8"))["areas"]} - {"support"}
    seen = {area["id"] for area in analysis["areas"] if area["kind_counts"].get("file", 0)}
    ownership = analysis["ownership"]
    summary = analysis["summary"]
    if (required - seen or not ownership["checked_nodes"] or ownership["unowned_nodes"]
            or ownership["overlapping_nodes"] or not summary["relationships_selected"]
            or not summary["dependency_count"]):
        raise RuntimeError(f"Incomplete graph evidence. Missing populated areas: {sorted(required - seen)}. Ownership: {ownership}")
    print(f"Verified {ownership['checked_nodes']} graph-owned files across {len(seen)} areas")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=ROOT)
    for name in ("lexicon", "arcana", "pitlord"):
        parser.add_argument(f"--{name}", help=f"pinned {name} executable")
    parser.add_argument("--adapters", type=Path, required=True, help="adapter directory from the pinned Lexicon source")
    args = parser.parse_args()

    repo = args.repo.resolve(strict=True)
    policy = repo / POLICY
    deadline = time.monotonic() + 300
    try:
        lexicon = executable(args.lexicon, "lexicon")
        arcana = executable(args.arcana, "arcana")
        pitlord = executable(args.pitlord, "pitlord")
        print(run([pitlord, "validate", "--policy", str(policy)], repo, deadline), end="")
        lexicon_state = repo / ".lexicon"
        arcana_state = repo / ".arcana"
        if (lexicon_state / "config.json").is_file():
            scan = [lexicon, "scan", "--repo", str(repo)]
        else:
            scan = [lexicon, "init", "--repo", str(repo), "--languages", "rust",
                    "--adapters", str(args.adapters.resolve(strict=True))]
        print(run(scan, repo, deadline), end="")
        print(run([arcana, "sync", "--lexicon", str(lexicon_state), "--state", str(arcana_state)], repo, deadline), end="")
        snapshot_id = (lexicon_state / "CURRENT").read_text(encoding="utf-8").strip()
        if (arcana_state / "CURRENT").read_text(encoding="utf-8").strip() != snapshot_id:
            raise RuntimeError("Arcana did not consume the current Lexicon snapshot")
        digest = snapshot_id.removeprefix("sha256:")
        if len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest):
            raise RuntimeError("Invalid Lexicon snapshot identity")
        snapshot = arcana_state / "snapshots" / digest
        graph_args = ["--repo", str(repo), "--arcana", arcana, "--snapshot", str(snapshot), "--timeout", "90s"]
        analysis = run([pitlord, "analyze", *graph_args, "--policy", str(policy), "--scope", "crates",
                        "--relations", "imports,depends-on", "--ownership-kinds", "file", "--format", "json"], repo, deadline)
        require_evidence(json.loads(analysis), policy.with_name("semantic.json"))
        print(run([pitlord, "check", *graph_args, "--policy", str(policy)], repo, deadline), end="")

        return 0
    except (OSError, ValueError, KeyError, RuntimeError) as error:
        print(error, file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
