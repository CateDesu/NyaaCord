import hashlib
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


PUBLISHER = Path(__file__).with_name("publish-package.py")


class PublishPackageTests(unittest.TestCase):
    def test_parallel_builds_merge_existing_manifest(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            manifest = directory / "SHA256SUMS.txt"
            manifest.write_text("0" * 64 + "  ./NyaaCord.AppImage\n")
            processes = []
            lines = []
            for name in ("NyaaCord.AppImage", "NyaaCord.exe"):
                source = directory / (name + ".stage")
                source.write_bytes(name.encode())
                output = directory / name
                line = f"{hashlib.sha256(source.read_bytes()).hexdigest()}  {name}\n"
                lines.append(line)
                processes.append(subprocess.Popen([
                    sys.executable, PUBLISHER, source, output, "--manifest", "--sidecar"
                ], stdout=subprocess.PIPE))
            for process in processes:
                process.communicate(timeout=10)
                self.assertEqual(process.returncode, 0)
            self.assertEqual(manifest.read_text(), "".join(lines))
            for name, line in zip(("NyaaCord.AppImage", "NyaaCord.exe"), lines):
                self.assertEqual((directory / name).read_bytes(), name.encode())
                self.assertEqual((directory / (name + ".sha256")).read_text(), line)

    def test_late_failure_restores_package_and_metadata(self):
        for failure in ("sidecar", "package"):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as tmp:
                directory = Path(tmp)
                package = directory / "program.exe"
                sidecar = directory / "program.exe.sha256"
                manifest = directory / "SHA256SUMS.txt"
                stage = directory / "stage"
                stage.write_bytes(b"new")
                manifest.write_bytes(b"old manifest\n")
                blocked, other = (sidecar, package) if failure == "sidecar" else (package, sidecar)
                blocked.mkdir()
                other.write_bytes(b"old")
                result = subprocess.run([
                    sys.executable, PUBLISHER, stage, package, "--manifest", "--sidecar"
                ], capture_output=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(manifest.read_bytes(), b"old manifest\n")
                self.assertTrue(blocked.is_dir())
                self.assertEqual(other.read_bytes(), b"old")

    def test_normalizes_manifest_lines_and_dereferences_symlink_stage(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            manifest = directory / "SHA256SUMS.txt"
            manifest.write_text(
                "# header comment\n"
                + "0" * 64 + "  **./NyaaCord-x86_64.exe   \n"
                + "1" * 64 + "  NyaaCord-x86_64.AppImage  \n",
                encoding="utf-8",
            )
            real_stage = directory / "real.exe"
            real_stage.write_bytes(b"real-payload")
            link_stage = directory / "link.exe"
            link_stage.symlink_to(real_stage)
            output = directory / "NyaaCord-x86_64.exe"
            result = subprocess.run(
                [sys.executable, PUBLISHER, link_stage, output, "--manifest", "--sidecar"],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse(output.is_symlink())
            self.assertEqual(output.read_bytes(), b"real-payload")
            expected_sha = hashlib.sha256(b"real-payload").hexdigest()
            self.assertEqual(
                manifest.read_text(encoding="utf-8"),
                "1" * 64 + "  NyaaCord-x86_64.AppImage\n"
                + f"{expected_sha}  NyaaCord-x86_64.exe\n",
            )


if __name__ == "__main__":
    unittest.main()
