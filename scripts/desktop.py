"""Build the pinned desktop runtime and unpack Discord's stable x64 packages."""

import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CACHE = ROOT / ".cache"
SUNBIRD = "4d6be2c7050f12cef43c08d5af02c4fddac1b4fb"
DISTROS = {
    "linux": ("2.0.102204", "5c07dec9a82f8b5510b1d90e95fb71ce053b2c0067a0a7b23f3b4768f601a46b"),
    "win": ("2.0.102170", "c021712ca57c9ada6001a7b99371de1fa2099c6e1126ea0d4b402d4eb947108a"),
}
RUNTIME = "617aa77314d57c8b8e4fae9c3f0b35af7b30d5529cb69e98f64f92510ed98a46"


def verified(path, digest):
    if not path.is_file():
        return False
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest() == digest


def download(url, digest):
    dest = CACHE / digest
    if not verified(dest, digest):
        with tempfile.TemporaryDirectory(dir=CACHE) as tmp:
            part = Path(tmp) / "download"
            subprocess.run(["curl", "-fsSL", "--proto", "=https", "--retry", "3",
                            "-o", part, url], check=True)
            if not verified(part, digest):
                raise SystemExit(f"Unexpected SHA256 for {url}")
            part.replace(dest)
    return dest


def unpack(platform, dest, runtime_path):
    version, digest = DISTROS[platform]
    url = f"https://stable.dl2.discordapp.net/distro/phoenix/stable/{platform}/x64/{version}/full.distro"
    package = download(url, digest)
    dest.mkdir(parents=True)
    with subprocess.Popen(["brotli", "-dc", package], stdout=subprocess.PIPE) as decoder:
        subprocess.run(["tar", "-x", "--strip-components=1", "-C", dest, "files"],
                       stdin=decoder.stdout, check=True)
        while decoder.stdout.read(1024 * 1024):
            pass
        if decoder.wait():
            raise SystemExit("Discord package failed to decompress")
    if platform == "linux":
        runtime = download("https://github.com/AppImage/type2-runtime/releases/download/"
                           "continuous/runtime-x86_64", RUNTIME)
        shutil.copyfile(runtime, runtime_path)


def prepare(src):
    git = ["git", "-C", ROOT]
    if subprocess.run([*git, "cat-file", "-e", SUNBIRD], stderr=subprocess.DEVNULL).returncode:
        git = ["git", "-C", src.parent]
        subprocess.run([*git, "init", "-q"], check=True)
        subprocess.run([*git, "fetch", "--depth=1", "--no-tags",
                        "https://github.com/sunbird-tools/sunbird.git", SUNBIRD], check=True)
    src.mkdir()
    with subprocess.Popen([*git, "archive", SUNBIRD, "Cargo.toml", "Cargo.lock", "crates",
                           "wit", "LICENSE"], stdout=subprocess.PIPE) as archive:
        subprocess.run(["tar", "-xC", src], stdin=archive.stdout, check=True)
        if archive.wait():
            raise SystemExit("Cannot unpack Sunbird")
    shutil.copytree(ROOT / "crates/updater", src / "crates/updater")
    subprocess.run(["patch", "-s", "-p1", "--fuzz=0", "-i", ROOT / "scripts/desktop.patch"],
                   cwd=src, check=True)


def check_expiry(client):
    env = dict(os.environ, CARGO_TARGET_DIR=str(CACHE / "up/target"),
               CARGO_PROFILE_RELEASE_LTO="false", CARGO_PROFILE_RELEASE_CODEGEN_UNITS="16")
    env.setdefault("RUSTUP_TOOLCHAIN", "1.99.0")
    with tempfile.TemporaryDirectory(dir=CACHE) as tmp:
        src = Path(tmp) / "sunbird"
        prepare(src)
        result = subprocess.check_output([
            "cargo", "run", "--locked", "--release", "-p", "sigscan", "--",
            client.resolve(), "check", "--only", "build expiry",
        ], cwd=src, env=env, text=True)
    print(result, end="")
    if result.count("BuildExpiry {") != 2:
        raise SystemExit("Expected both the build expiry check and the countdown banner")


def build(platform, version):
    windows = platform == "win"
    target = CACHE / "up" / ("target-win" if windows else "target")
    args = ["cargo", *(["xwin"] if windows else []), "build", "--locked", "--release",
            "-p", "phoenix-loader"]
    output = Path("release/libphoenix.so")
    if windows:
        triple = "x86_64-pc-windows-msvc"
        args.extend(["--target", triple])
        output = Path(triple) / "release/phoenix.dll"
    env = dict(os.environ, NYAACORD_VERSION=version, SUNBIRD_VERSION=version,
               NYAACORD_DISCORD_VERSION=DISTROS[platform][0], CARGO_TARGET_DIR=str(target),
               CARGO_PROFILE_RELEASE_LTO="false", CARGO_PROFILE_RELEASE_CODEGEN_UNITS="16")
    env.setdefault("RUSTUP_TOOLCHAIN", "1.99.0")
    with tempfile.TemporaryDirectory(dir=CACHE) as tmp:
        src = Path(tmp) / "sunbird"
        prepare(src)
        subprocess.run(args, cwd=src, env=env, check=True)
        dest = ROOT / "target" / output
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(target / output, dest)
        shutil.copyfile(src / "LICENSE", dest.with_name("Sunbird-LICENSE.txt"))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("platform", choices=DISTROS)
    parser.add_argument("--runtime", type=Path)
    parser.add_argument("--skip-cargo", action="store_true")
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--unpack", type=Path)
    action.add_argument("--build", metavar="VERSION")
    args = parser.parse_args()
    CACHE.mkdir(exist_ok=True)
    if args.unpack:
        if args.platform == "linux" and not args.runtime:
            parser.error("--runtime is required for Linux extraction")
        unpack(args.platform, args.unpack, args.runtime)
        if not args.skip_cargo:
            check_expiry(args.unpack / ("bin/discord-phoenix" if args.platform == "linux" else "Discord.exe"))
    else:
        build(args.platform, args.build)
