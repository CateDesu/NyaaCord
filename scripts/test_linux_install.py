"""Exercise the standalone installer with disposable Type 2 runtime fixtures."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


class InstallTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.home = self.root / "data/sunbird"
        self.entry = self.root / "data/applications/com.discord.libdiscord.desktop"
        self.env = dict(os.environ, HOME=tmp.name, XDG_DATA_HOME=str(self.root / "data"),
                        PATH=f"{self.bin}:{os.environ['PATH']}", NYAACORD_NO_AUTO_UPDATE="1",
                        SUNBIRD_LOCAL_LOADER="", NYAACORD_INSTALL_VERSION="")
        self.script = self.root / "installer.sh"
        shutil.copyfile(Path(__file__).with_name("nyaacord-linux.sh"), self.script)
        (self.bin / "unsquashfs").symlink_to("/bin/false")
        for tool in ("kbuildsycoca6", "update-desktop-database"):
            (self.bin / tool).symlink_to("/bin/true")

    def image(self, version, *, empty_updater=False):
        path = self.root / f"NyaaCord-{version}.AppImage"
        # The installer uses the runtime's extraction command when unsquashfs is unavailable.
        source = r"""
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
int main(int n, char **a) {
    if (n == 2 && strcmp(a[1], "--version") == 0) { puts("NyaaCord " VERSION); return 0; }
    if (n != 3 || strcmp(a[1], "--appimage-extract") != 0) return 1;
    mkdir("squashfs-root", 0700);
    mkdir("squashfs-root/usr", 0700);
    mkdir("squashfs-root/usr/bin", 0700);
    mkdir("squashfs-root/usr/lib", 0700);
    mkdir("squashfs-root/usr/lib/nyaacord", 0700);
    char path[256];
    snprintf(path, sizeof(path), "squashfs-root/%s", a[2]);
    const char *data;
    if (!strcmp(a[2], "usr/lib/nyaacord/version")) data = VERSION;
    else if (!strcmp(a[2], "usr/bin/nyaacord-updater")) data = EMPTY_UPDATER ? "" :
        "#!/bin/sh\nif [ \"$1\" = rollback ]; then ln -f \"$3.previous\" \"$3\"; else echo helper-" VERSION "; fi\n";
    else return 1;
    FILE *file = fopen(path, "w");
    if (!file) return 1;
    fputs(data, file);
    return fclose(file);
}
"""
        subprocess.run(["cc", "-x", "c", "-", f'-DVERSION="{version}"',
                        f"-DEMPTY_UPDATER={int(empty_updater)}", "-o", path],
                       input=source, text=True, check=True)
        with path.open("r+b") as binary:
            binary.seek(8)
            binary.write(b"AI\x02")
        return path

    def install(self, image, success=True):
        result = subprocess.run(["sh", self.script, image], env=self.env,
                                capture_output=True, text=True, timeout=15)
        self.assertEqual(result.returncode == 0, success, result.stderr)

    def test_local_loader_replaces_managed_package_and_uses_its_version(self):
        self.install(self.image("1.0.0"))
        loader = self.root / "libphoenix.so"
        loader.write_bytes(b"local loader")
        self.env.update(SUNBIRD_LOCAL_LOADER=str(loader), NYAACORD_INSTALL_VERSION="2.0.0")
        self.install(Path("/bin/true"))
        self.assertFalse((self.home / "NyaaCord-x86_64.AppImage").exists())
        self.assertEqual((self.home / "libphoenix.so").read_bytes(), b"local loader")
        self.assertEqual(subprocess.check_output([self.home / "sunbird", "--version"],
                                                 env=self.env, text=True).strip(), "NyaaCord 2.0.0")

    def test_background_check_respects_the_directory_lock_without_flock(self):
        self.install(self.image("1.0.0"))
        for name in ("mkdir", "cat", "stat", "date", "env", "sed", "tr", "head", "rm", "mktemp",
                     "od", "cp", "chmod", "mv"):
            (self.bin / name).symlink_to(shutil.which(name))
        self.env["PATH"] = str(self.bin)
        lock = self.home / ".update.lock.d"
        lock.mkdir()
        (lock / "pid").write_text(str(os.getpid()))
        def background():
            return subprocess.check_output([self.home / "sunbird", "--background-update"],
                                           env=self.env, text=True, timeout=5)
        self.assertEqual(background(), "")
        self.assertTrue(lock.exists())
        shutil.rmtree(lock)
        self.assertEqual(background().strip(), "helper-1.0.0")
        self.assertFalse(lock.exists())

    def test_rollback_to_older_file_resyncs_its_updater(self):
        one = self.image("1.0.0")
        two = self.image("2.0.0")
        self.install(one)
        self.install(two)
        launcher = self.home / "sunbird"
        package = self.home / "NyaaCord-x86_64.AppImage"
        previous = self.home / (package.name + ".previous")
        def check():
            return subprocess.check_output([launcher, "--check-update"], env=self.env, text=True).strip()
        self.assertEqual(check(), "helper-2.0.0")
        os.replace(previous, package)
        os.utime(package, (1, 1))
        self.assertEqual(check(), "helper-1.0.0")
        self.assertEqual((self.home / "version").read_text().strip(), "1.0.0")

    def test_rollback_recovers_missing_helper_and_allows_another_install(self):
        one = self.image("1.0.0")
        two = self.image("2.0.0")
        self.install(one)
        self.install(two)
        package = self.home / "NyaaCord-x86_64.AppImage"
        previous = self.home / (package.name + ".previous")
        package.write_bytes(b"broken runtime")
        (self.home / "nyaacord-updater").write_bytes(b"")
        subprocess.run([self.home / "sunbird", "--rollback"], env=self.env, check=True, timeout=5)
        self.assertTrue(package.samefile(previous))
        self.assertEqual((self.home / "version").read_text().strip(), "1.0.0")
        self.install(two)
        self.assertEqual(package.read_bytes(), two.read_bytes())
        self.assertEqual(previous.read_bytes(), one.read_bytes())

    def test_incomplete_image_preserves_existing_package_and_helper(self):
        one = self.image("1.0.0")
        self.install(one)
        self.install(self.image("2.0.0", empty_updater=True), success=False)
        self.assertEqual((self.home / "NyaaCord-x86_64.AppImage").read_bytes(), one.read_bytes())
        self.assertEqual(subprocess.check_output([self.home / "sunbird", "--check-update"],
                                                 env=self.env, text=True).strip(), "helper-1.0.0")

    def test_obsolete_icon_name_can_be_an_unrelated_directory(self):
        self.home.mkdir(parents=True)
        icon = self.home / "sunbird-old.png"
        icon.mkdir()
        (icon / "keep").write_bytes(b"personal")
        self.install(self.image("1.0.0"))
        self.assertEqual((icon / "keep").read_bytes(), b"personal")

    def test_reinstall_backup_and_failed_publication(self):
        one = self.image("1.0.0")
        two = self.image("2.0.0")
        three = self.image("3.0.0")
        self.install(one)
        self.install(two)
        self.install(two)
        package = self.home / "NyaaCord-x86_64.AppImage"
        prev = self.home / (package.name + ".previous")
        self.assertEqual(prev.read_bytes(), one.read_bytes())
        self.assertEqual(package.read_bytes(), two.read_bytes())
        self.assertIn(str(self.home / "sunbird"), self.entry.read_text())
        self.assertEqual(subprocess.check_output([self.home / "sunbird", "--version"],
                                                 env=self.env, text=True).strip(), "NyaaCord 2.0.0")

        def snapshot():
            return {p.name: p.read_bytes() for p in self.home.iterdir() if p.is_file()}

        before = snapshot()
        cmp = self.bin / "cmp"
        cmp.write_text("#!/bin/sh\nexit 2\n")
        cmp.chmod(0o755)
        self.install(three, success=False)
        self.assertEqual(snapshot(), before)
        cmp.unlink()

        self.entry.unlink()
        self.entry.mkdir()
        self.install(three, success=False)
        self.assertEqual(snapshot(), before)
        self.assertTrue(self.entry.is_dir())
        self.assertFalse(list(self.home.glob(".install.*")))

    def test_replaces_and_rolls_back_dangling_symlinks(self):
        one = self.image("1.0.0")
        two = self.image("2.0.0")
        self.entry.parent.mkdir(parents=True, exist_ok=True)
        self.entry.symlink_to("/nonexistent/stale-nyaacord.desktop")
        self.install(one)
        self.assertFalse(self.entry.is_symlink())
        self.assertTrue(self.entry.is_file())

        # A failing publish restores a dangling symlink at an earlier destination.
        launcher = self.home / "sunbird"
        launcher.unlink()
        launcher.symlink_to("/nonexistent/stale-launcher")
        self.entry.unlink()
        self.entry.mkdir()
        self.install(two, success=False)
        self.assertTrue(launcher.is_symlink())
        self.assertEqual(os.readlink(launcher), "/nonexistent/stale-launcher")
        self.assertTrue(self.entry.is_dir())


if __name__ == "__main__":
    unittest.main()
