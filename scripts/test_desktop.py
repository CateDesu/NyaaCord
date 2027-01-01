import hashlib
import io
import json
import os
import shutil
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import desktop


class DesktopTest(unittest.TestCase):
    def test_desktop_packages_and_installer_include_all_plugins(self):
        scripts = Path(__file__).resolve().parent
        names = sorted(p.parent.parent.name for p in (scripts.parent / "plugins").glob("*/src/index.ts"))
        self.assertTrue(names)
        for script in ("build-appimage.sh", "build-windows.sh", "nyaacord-linux.sh"):
            with self.subTest(script=script):
                value = (scripts / script).read_text().split("DEFAULT_PLUGINS=", 1)[1]
                closing = ")" if value.startswith("(") else '"'
                self.assertEqual(sorted(value[1:].split(closing, 1)[0].split()), names)

    def test_invalid_download_cannot_replace_cached_package(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(desktop, "CACHE", Path(tmp)):
            digest = hashlib.sha256(b"expected").hexdigest()
            cache = Path(tmp) / digest
            cache.write_bytes(b"old")

            def bad_download(args, **kwargs):
                Path(args[args.index("-o") + 1]).write_bytes(b"unexpected")

            with patch.object(subprocess, "run", bad_download), self.assertRaises(SystemExit):
                desktop.download("https://example.invalid/fixture", digest)
            self.assertEqual(cache.read_bytes(), b"old")

    def test_expiry_check_rejects_a_missing_banner(self):
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.object(desktop, "CACHE", Path(tmp)),
            patch.object(desktop, "prepare"),
            patch.object(subprocess, "check_output") as scan,
            patch("sys.stdout", io.StringIO()),
        ):
            scan.return_value = "ok    build expiry    [BuildExpiry { state: 1, tail: 2, len: 3 }]"
            with self.assertRaisesRegex(SystemExit, "countdown banner"):
                desktop.check_expiry(Path("Discord.exe"))
            scan.return_value = "ok    build expiry    [BuildExpiry { ... }, BuildExpiry { ... }]"
            desktop.check_expiry(Path("Discord.exe"))

    def test_unpack_only_client_files(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(desktop, "CACHE", Path(tmp)):
            root = Path(tmp)
            archive = root / "fixture.tar"
            with tarfile.open(archive, "w") as out:
                for name in ("files/bin/discord-phoenix", "files/lib/fixture", "metadata"):
                    entry = tarfile.TarInfo(name)
                    entry.size = 4
                    out.addfile(entry, io.BytesIO(b"test"))
            package = subprocess.check_output(["brotli", "-c", archive])
            digest = hashlib.sha256(package).hexdigest()
            (root / digest).write_bytes(package)
            runtime = hashlib.sha256(b"runtime").hexdigest()
            (root / runtime).write_bytes(b"runtime")
            dest = root / "usr"
            with patch.dict(desktop.DISTROS, linux=("2.0.1", digest)), patch.object(desktop, "RUNTIME", runtime):
                desktop.unpack("linux", dest, root / "runtime")
            self.assertEqual((dest / "bin/discord-phoenix").read_bytes(), b"test")
            self.assertEqual((dest / "lib/fixture").read_bytes(), b"test")
            self.assertFalse((dest / "metadata").exists())
            self.assertEqual((root / "runtime").read_bytes(), b"runtime")

    def test_canary_download_uses_its_platform_pin(self):
        for channel in ("stable", "canary"):
            for platform in ("linux", "win"):
                with self.subTest(channel=channel, platform=platform), patch.object(desktop, "download") as fetch:
                    version, digest = desktop.CHANNELS[channel][platform]
                    fetch.side_effect = OSError("offline")
                    with self.assertRaisesRegex(OSError, "offline"):
                        if channel == "stable":
                            desktop.unpack(platform, None, None)
                        else:
                            desktop.unpack(platform, None, None, channel)
                    fetch.assert_called_once_with(
                        f"https://{channel}.dl2.discordapp.net/distro/phoenix/"
                        f"{channel}/{platform}/x64/{version}/full.distro", digest,
                    )

    def test_windows_canary_preserves_executable_and_rejects_collisions(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(desktop, "CACHE", Path(tmp)):
            root = Path(tmp)
            files = {
                "DiscordCanary.exe": b"signed executable",
                "discord-packaging.json": b'{"channel":"canary","runtime_executable":"DiscordCanary.exe"}',
            }
            for collision in (False, True):
                if collision:
                    files["Discord.exe"] = b"unexpected"
                archive = root / "fixture.tar"
                with tarfile.open(archive, "w") as out:
                    for name, data in files.items():
                        entry = tarfile.TarInfo("files/" + name)
                        entry.size = len(data)
                        out.addfile(entry, io.BytesIO(data))
                package = subprocess.check_output(["brotli", "-c", archive])
                digest = hashlib.sha256(package).hexdigest()
                (root / digest).write_bytes(package)
                dest = root / ("collision" if collision else "working")
                with patch.dict(desktop.CHANNELS["canary"], win=("2.0.1", digest)):
                    if collision:
                        with self.assertRaisesRegex(SystemExit, "layout"):
                            desktop.unpack("win", dest, None, "canary")
                        self.assertEqual((dest / "Discord.exe").read_bytes(), b"unexpected")
                    else:
                        desktop.unpack("win", dest, None, "canary")
                        self.assertEqual((dest / "Discord.exe").read_bytes(), files["DiscordCanary.exe"])
                        self.assertFalse((dest / "DiscordCanary.exe").exists())
                        info = json.loads((dest / "discord-packaging.json").read_text())
                        self.assertEqual(info, {"channel": "canary", "runtime_executable": "Discord.exe"})

    def test_canary_requires_a_full_verified_client(self):
        scripts = Path(__file__).resolve().parent
        for name, skip in (("appimage", "--skip-cargo"), ("windows", "--no-client")):
            for flags in ([skip], ["--client", "fixture"]):
                with self.subTest(name=name, flags=flags):
                    result = subprocess.run(
                        [scripts / f"build-{name}.sh", "--canary", *flags],
                        env=dict(os.environ, DISCORD_PHOENIX_APPIMAGE="", DISCORD_PHOENIX_WINDOWS_SETUP=""),
                        capture_output=True, text=True, timeout=5,
                    )
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("--canary requires a full build", result.stderr)

    def test_windows_launcher_channel_is_independent_of_version(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / "scripts"
            scripts.mkdir()
            build = scripts / "build-windows.sh"
            shutil.copy(desktop.ROOT / "scripts" / build.name, build)
            (root / "assets").mkdir()
            shutil.copy(desktop.ROOT / "assets/nyaacord.png", root / "assets")
            (scripts / "desktop.py").write_text("")
            (root / "llvm-rc").touch(mode=0o755)
            cargo = root / "cargo"
            cargo.write_text("""#!/bin/sh
if [ "$2" = --version ]; then exit 0; fi
echo "$NYAACORD_CHANNEL" > channel
echo "$NYAACORD_EMBED_DLL" >> channel
while [ "$#" -gt 1 ]; do
    if [ "$1" = --target-dir ]; then echo "$2" >> channel; break; fi
    shift
done
exit 42
""")
            cargo.chmod(0o755)
            for channel, flags in (("stable", []), ("canary", ["--canary"])):
                with self.subTest(channel=channel):
                    target = root / "target"
                    if channel == "canary":
                        target /= channel
                    dll = target / "x86_64-pc-windows-msvc/release/phoenix.dll"
                    dll.parent.mkdir(parents=True)
                    dll.touch()
                    result = subprocess.run(
                        [build, *flags, "--skip-plugins", "--version", "1.2.3"],
                        env=dict(os.environ, PATH=f"{root}:{os.environ['PATH']}",
                                 NYAACORD_CHANNEL="ignored", DISCORD_PHOENIX_WINDOWS_SETUP=""),
                        capture_output=True, text=True, timeout=15,
                    )
                    self.assertEqual(result.returncode, 42, result.stderr)
                    self.assertEqual((root / "channel").read_text().splitlines(),
                                     [channel, str(dll), str(target)])

    def test_sunbird_release_stamp_uses_the_pinned_commit(self):
        git = ["git", "-C", desktop.ROOT]
        if subprocess.run([*git, "cat-file", "-e", desktop.SUNBIRD], stderr=subprocess.DEVNULL).returncode:
            self.skipTest("Sunbird commit unavailable locally")
        date = subprocess.check_output(
            [*git, "log", "-1", "--no-show-signature", "--format=%cd",
             "--date=format-local:%Y.%m.%d.%H%M", desktop.SUNBIRD],
            env=dict(os.environ, TZ="UTC0"), text=True,
        ).strip()
        with tempfile.TemporaryDirectory() as tmp:
            stamp = desktop.prepare(Path(tmp) / "sunbird")
            self.assertEqual(stamp, f"{date}-{desktop.SUNBIRD[:9]}")

    def test_canary_loader_uses_its_pin_and_leaves_the_stable_loader_alone(self):
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.object(desktop, "ROOT", Path(tmp)),
            patch.object(desktop, "CACHE", Path(tmp)),
            patch.object(desktop, "prepare", return_value="2027.01.01.1557-7d8e234ae"),
            patch.dict(os.environ, SUNBIRD_VERSION="future", SUNBIRD_PRERELEASE="42"),
            patch.object(subprocess, "run") as run,
            patch.object(desktop.shutil, "copy2") as copy,
            patch.object(desktop.shutil, "copyfile"),
        ):
            for platform, output in (("linux", "release/libphoenix.so"),
                                     ("win", "x86_64-pc-windows-msvc/release/phoenix.dll")):
                with self.subTest(platform=platform):
                    desktop.build(platform, "1.0.0+canary", "canary")
                    env = run.call_args.kwargs["env"]
                    self.assertEqual(env["NYAACORD_CHANNEL"], "canary")
                    self.assertEqual(env["NYAACORD_VERSION"], "1.0.0+canary")
                    self.assertEqual(env["SUNBIRD_VERSION"], "2027.01.01.1557-7d8e234ae")
                    self.assertNotIn("SUNBIRD_PRERELEASE", env)
                    self.assertEqual(env["NYAACORD_DISCORD_VERSION"], desktop.CHANNELS["canary"][platform][0])
                    self.assertEqual(copy.call_args.args[1], Path(tmp) / "target/canary" / output)
                    desktop.build(platform, "1.0.0")
                    env = run.call_args.kwargs["env"]
                    self.assertEqual(env["NYAACORD_CHANNEL"], "stable")
                    self.assertEqual(env["NYAACORD_VERSION"], "1.0.0")
                    self.assertEqual(env["SUNBIRD_VERSION"], "2027.01.01.1557-7d8e234ae")
                    self.assertNotIn("SUNBIRD_PRERELEASE", env)
                    self.assertEqual(copy.call_args.args[1], Path(tmp) / "target" / output)


if __name__ == "__main__":
    unittest.main()
