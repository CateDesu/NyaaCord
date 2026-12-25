import hashlib
import io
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


if __name__ == "__main__":
    unittest.main()
