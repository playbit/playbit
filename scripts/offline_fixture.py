#!/usr/bin/env python3
"""Prepare isolated offline signing authority for local examples and tests.

The root test hook uses a synthetic fixture issuer with valid certificates and
production package validation. It does not enroll an AP account or grant consent.
Production builds never invoke this helper implicitly.
"""
from pathlib import Path
import json
import os
import subprocess
import sys


def prepare_offline_profile(profile):
    """Create exactly this fresh profile under the caller's private directory."""
    profile = Path(profile)
    if not profile.is_absolute():
        raise ValueError("offline fixture profile must be absolute")
    if profile.exists() or profile.is_symlink():
        raise ValueError("offline fixture profile must not exist")
    repo = Path(__file__).resolve().parents[1]
    environment = dict(os.environ, PLAYBIT_PACKAGED_WORKFLOW_PROFILE=str(profile))
    environment.setdefault("SCCACHE_SERVER_UDS", str(repo / "_sccache.sock"))
    environment["CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS"] = "true"
    environment["CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS"] = "true"
    # This profile generator also builds native-runtime dependencies and CLI
    # targets through Cargo's integration-test graph. Link fixture utilities
    # without LTO, retaining the release optimization level and correctness checks.
    environment["CARGO_PROFILE_RELEASE_LTO"] = "off"
    command = ["cargo", "test", "--release", "--locked", "-p", "playbit",
        "--no-default-features", "--features", "network,test-support",
        "--test", "packaged_workflow"]
    # Cold release compilation includes the native runtime. Give compilation its
    # own bounded allowance; it must not consume the fixture's execution deadline.
    subprocess.run([*command, "--no-run"], cwd=repo, env=environment, check=True,
        stdout=sys.stderr, timeout=1200)
    subprocess.run([*command, "prepare_offline_signer_profile", "--",
        "--exact", "--ignored"], cwd=repo, env=environment, check=True,
        stdout=sys.stderr, timeout=600)
    if not profile.is_dir() or (profile / "instance.json").exists():
        raise RuntimeError("offline fixture did not retain its expected local-only authority")


def build_note_fixture(app, directory, environment, sandbox):
    """Build Shared Note with the installed SDK and the active fixture profile."""
    repo = Path(__file__).resolve().parents[1]
    kit = directory / "fixture/Playbit.app"
    subprocess.run([sys.executable, str(repo / "playbit/platform/macos/developer-resources.py"),
                    "--note-fixture", str(app), str(kit)], check=True)
    source = directory / "source"
    source.mkdir()
    subprocess.run([*sandbox, str(kit / "Contents/MacOS/pb"), "init", "--name", "Shared Note"],
                   cwd=source, env=environment, check=True, stdout=sys.stderr)
    result = subprocess.run([*sandbox, str(app / "Contents/MacOS/pb"), "build"],
                            cwd=source, env=environment, check=True, capture_output=True)
    return Path(json.loads(result.stdout)["bundle"])


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile", type=Path, help="new absolute profile path in a private directory")
    prepare_offline_profile(parser.parse_args().profile)
