#!/usr/bin/env python3
"""Build a starter through pb init, Cargo and pb bundle.

An explicit isolated offline fixture issuer signs this temporary profile's
packages. The iOS qualification seeder signs the Little List template in its
own fresh profile. Only the .pbapp is copied into the iOS app.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import tomllib

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("app", choices=("little-list", "shared-note", "ui-gallery", "micro-kart"))
parser.add_argument("output", type=Path)
parser.add_argument("--qualification", action="store_true", help="Prepare the starter for the offline iOS qualification seeder")
parser.add_argument("--kit", type=Path, required=True)
parser.add_argument("--profile", choices=("debug", "release"), required=True)
args = parser.parse_args()
repo = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(repo / "scripts"))
from offline_fixture import prepare_offline_profile
guest, destination = args.app, args.output.resolve()
flags = ["--release"] if args.profile == "release" else []
if args.qualification and guest == "little-list":
    flags.append("--template")
binary = args.kit.resolve() / "Contents/MacOS"
engine_path = args.kit.resolve() / "Contents/Helpers/playbit-engine.app/Contents/MacOS/playbit-engine"
for tool in (binary / "pb", engine_path):
    if not tool.is_file():
        parser.error(f"kit is missing {tool}")
# Profile-owned Unix sockets must fit macOS SUN_LEN even when TMPDIR is long.
with tempfile.TemporaryDirectory(prefix="playbit-ios-source-", dir="/tmp") as temporary:
    work = Path(temporary).resolve()
    init_kit = args.kit.resolve()
    if guest != "little-list":
        init_kit = work / "Playbit.app"
        subprocess.run([sys.executable, str(repo / "playbit/platform/macos/developer-resources.py"),
                        "--note-fixture", str(args.kit.resolve()), str(init_kit)], check=True)
    source = work / "source"
    source.mkdir()
    profile = work / "profile"
    prepare_offline_profile(profile)
    environment = dict(os.environ, PLAYBIT_PROFILE=str(profile))
    environment.pop("PLAYBIT_TESTING_CREDENTIALS", None)
    policy = '(version 1) (allow default) (deny network-outbound (remote ip "*:*"))'
    sandbox = ["/usr/bin/sandbox-exec", "-p", policy]
    ready, output = socket.socketpair()
    with (work / "engine.stderr").open("wb") as log:
        engine = subprocess.Popen(sandbox + [str(engine_path)],
            env=environment, stdout=output, stderr=log)
        output.close()
        try:
            with ready:
                ready.settimeout(10)
                expected = b'{"ready":true}\n'
                observed = bytearray()
                while len(observed) < len(expected):
                    chunk = ready.recv(len(expected) - len(observed))
                    if not chunk:
                        raise RuntimeError("fixture engine exited before readiness: " + (work / "engine.stderr").read_text())
                    observed.extend(chunk)
                assert observed == expected
            subprocess.run(sandbox + [str(init_kit / "Contents/MacOS/pb"), "init", "--name", guest],
                cwd=source, env=environment, check=True, stdout=subprocess.DEVNULL)
            guest_source = repo / "guests" / guest
            if guest == "shared-note" and args.qualification:
                # The offline iOS seeder opens an explicit retained Root.
                wrapper = source / "src/app.rs"
                original = wrapper.read_text()
                role = "const VOLUME_ROLE: VolumeRole = VolumeRole::Session;"
                if original.count(role) != 1:
                    raise ValueError("Shared Note fixture is missing its declared Session role")
                wrapper.write_text(original.replace(role, "const VOLUME_ROLE: VolumeRole = VolumeRole::Root;"))
                manifest = source / "playbit-volumes.json"
                volumes = json.loads(manifest.read_bytes())
                volumes["root"] = volumes.pop("session")
                manifest.write_text(json.dumps(volumes, indent=4) + "\n")
            if guest in ("ui-gallery", "micro-kart"):
                shutil.copyfile(guest_source / "src/lib.rs", source / "src/app.rs")
                shutil.copyfile(guest_source / "playbit-volumes.json", source / "playbit-volumes.json")
            if (guest_source / "assets").is_dir():
                shutil.copytree(guest_source / "assets", source / "assets", dirs_exist_ok=True)
            if guest == "micro-kart":
                manifest = source / "playbit.toml"
                features = tomllib.loads((guest_source / "playbit.toml").read_text())["required_host_features"]
                lines = manifest.read_text().splitlines(keepends=True)
                for index, line in enumerate(lines):
                    if line.startswith("required_host_features"):
                        lines[index] = "required_host_features = " + json.dumps(features) + "\n"
                        break
                else:
                    lines.insert(0, "required_host_features = " + json.dumps(features) + "\n")
                manifest.write_text("".join(lines))
            result = subprocess.run([str(binary / "pb"), "build", *flags],
                cwd=source, env=environment, check=True, stdout=subprocess.PIPE)
            bundle = json.loads(result.stdout)
            destination.parent.mkdir(parents=True, exist_ok=True)
            if Path(bundle["bundle"]).resolve() != destination:
                shutil.copyfile(bundle["bundle"], destination)
            print(json.dumps({**bundle, "bundle": str(destination), "guest": guest}))
        finally:
            engine.terminate()
            engine.wait(timeout=5)
