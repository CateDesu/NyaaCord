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
        for tool in ("kbuildsycoca6", "update-desktop-database", "notify-send"):
            (self.bin / tool).symlink_to("/bin/true")

    def image(self, version, *, empty_updater=False, broken_updater=False, channel=""):
        path = self.root / f"NyaaCord-{version}.AppImage"
        # The installer uses the runtime's extraction command when unsquashfs is unavailable.
        source = r"""
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
int main(int n, char **a) {
    if (n == 1 && getenv("FIXTURE_EXIT")) { puts(VERSION); return atoi(getenv("FIXTURE_EXIT")); }
    if (n == 2 && strcmp(a[1], "--version") == 0) { puts("NyaaCord " VERSION); return 0; }
    if (n != 3 || strcmp(a[1], "--appimage-extract") != 0) return 1;
    if (!strcmp(CHANNEL, "raw-phoenix")) return 0;
    mkdir("squashfs-root", 0700);
    mkdir("squashfs-root/usr", 0700);
    mkdir("squashfs-root/usr/bin", 0700);
    mkdir("squashfs-root/usr/lib", 0700);
    mkdir("squashfs-root/usr/lib/nyaacord", 0700);
    char path[256];
    snprintf(path, sizeof(path), "squashfs-root/%s", a[2]);
    const char *data;
    if (!strcmp(a[2], "usr/lib/nyaacord/version")) {
        if (!strcmp(CHANNEL, "missing-version")) return 0;
        data = VERSION;
    } else if (!strcmp(a[2], "usr/lib/nyaacord/channel")) {
        if (!strcmp(CHANNEL, "failed")) return 1;
        if (!CHANNEL[0] || !strcmp(CHANNEL, "missing-version")) return 0;
        data = CHANNEL;
    }
    else if (!strcmp(a[2], "usr/bin/nyaacord-updater")) data = EMPTY_UPDATER ? "" :
        BROKEN_UPDATER ? "#!/bin/sh\nexit 43\n" :
        "#!/bin/sh\nif [ \"$1\" = rollback ]; then chmod +x \"$3.previous\" && ln -f \"$3.previous\" \"$3\"; "
        "else echo helper-" VERSION "; fi\n";
    else return 1;
    FILE *file = fopen(path, "w");
    if (!file) return 1;
    fputs(data, file);
    return fclose(file);
}
"""
        subprocess.run(["cc", "-x", "c", "-", f'-DVERSION="{version}"',
                        f'-DCHANNEL="{channel}"', f"-DEMPTY_UPDATER={int(empty_updater)}",
                        f"-DBROKEN_UPDATER={int(broken_updater)}", "-o", path],
                       input=source, text=True, check=True)
        with path.open("r+b") as binary:
            binary.seek(8)
            binary.write(b"AI\x02")
        return path

    def install(self, image, success=True):
        result = subprocess.run(["sh", self.script, image], env=self.env,
                                capture_output=True, text=True, timeout=15)
        self.assertEqual(result.returncode == 0, success, result.stderr)

    def test_portable_channel_drives_apprun_with_a_plain_version(self):
        build = Path(__file__).with_name("build-appimage.sh").read_text()
        start = build.index('if [ "$channel" = stable ]; then\n   install')
        metadata = build[start:build.index('echo "Generating metadata-free icons', start)]
        # Exercise the packaged dispatch before any client or process handling.
        wrapper = build.split('cat > "$APPDIR/AppRun" <<\'EOF\'\n', 1)[1].split('norm_dir() {', 1)[0]
        launcher = self.root / "AppRun"
        launcher.write_text(wrapper + 'echo "launch-$NYAACORD_CHANNEL"\n')
        launcher.chmod(0o755)
        (self.root / "usr/lib/nyaacord").mkdir(parents=True)
        helper = self.root / "usr/bin/nyaacord-updater"
        helper.parent.mkdir(parents=True)
        calls = self.root / "calls"
        fake = self.bin / "fake"
        fake.write_text('#!/bin/sh\necho "$1" >> "$HOME/calls"\n')
        fake.chmod(0o755)
        for channel in ("stable", "canary"):
            env = dict(self.env, APPDIR=str(self.root), APPIMAGE=str(launcher), version="0.2.18",
                       channel=channel, updater_bin=str(fake), NYAACORD_AUTO_UPDATE="1",
                       NYAACORD_CHANNEL="stable" if channel == "canary" else "canary")
            subprocess.run(["sh", "-ec", metadata], env=env, check=True)
            self.assertEqual(helper.exists(), channel == "stable")
            # A stray helper must never make Canary updatable.
            shutil.copy(fake, helper)
            for args in (["--check-update"], ["--update"], ["--rollback"], []):
                result = subprocess.run([launcher, *args], env=env, capture_output=True,
                                        text=True, timeout=5)
                if args and channel == "canary":
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("portable", result.stderr)
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                if not args:
                    self.assertEqual(result.stdout.strip(), f"launch-{channel}")
            if channel == "stable":
                self.assertEqual(calls.read_text().splitlines(), ["check", "update", "rollback", "update"])
                calls.unlink()
            else:
                self.assertFalse(calls.exists())
                launcher.write_text(wrapper + (
                    'echo "${SUNBIRD:-}|${NYAACORD_LAUNCHER:-}|'
                    '${NYAACORD_CANARY_IMAGE_ID:-}|${NYAACORD_MANAGED_APPIMAGE:-}"\n'
                ))
                env.update(SUNBIRD="/stable", NYAACORD_LAUNCHER="/stable",
                           NYAACORD_MANAGED_APPIMAGE="/stable", NYAACORD_CANARY_IMAGE_ID="stale")
                identity = subprocess.check_output(["stat", "-Lc", "%d:%i:%s:%Y", launcher], text=True).strip()
                def binding():
                    return subprocess.check_output([launcher], env=env, text=True, timeout=5).strip()
                self.assertEqual(binding(), f"{launcher}|{launcher}|{identity}|")
                del env["APPIMAGE"]
                self.assertEqual(binding(), "|||")

    def test_canary_cannot_replace_or_use_managed_stable(self):
        stable = self.image("0.2.19", channel="stable")
        canary = self.image("0.2.18", channel="canary")
        self.install(stable)
        package = self.home / "NyaaCord-x86_64.AppImage"
        launcher = self.home / "sunbird"
        helper = self.home / "nyaacord-updater"
        before = {p: p.read_bytes() for p in (package, launcher, helper, self.entry)}
        self.install(canary, success=False)
        self.install(self.image("0.2.18+canary"), success=False)
        loader = self.root / "libphoenix.so"
        loader.write_bytes(b"fixture")
        self.env["SUNBIRD_LOCAL_LOADER"] = str(loader)
        self.install(canary, success=False)
        self.assertEqual({p: p.read_bytes() for p in before}, before)
        self.assertFalse((self.home / (package.name + ".previous")).exists())
        # Simulate copying a portable image over an already managed install.
        shutil.copy(canary, package)
        for args in ([], ["--background-update"], ["--check-update"], ["--update"], ["--rollback"]):
            result = subprocess.run([launcher, *args], env=dict(self.env, NYAACORD_NO_AUTO_UPDATE="0"),
                                    capture_output=True, text=True, timeout=5)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("portable", result.stderr)
            self.assertNotIn("helper-", result.stdout)
            self.assertEqual(helper.read_bytes(), before[helper])
            self.assertEqual(package.read_bytes(), canary.read_bytes())

    def test_failed_channel_probe_and_incomplete_legacy_package_block_managed_paths(self):
        current = self.image("0.2.18")
        self.install(current)
        package = self.home / "NyaaCord-x86_64.AppImage"
        previous = package.with_name(package.name + ".previous")
        launcher = self.home / "sunbird"
        helper = self.home / "nyaacord-updater"
        before = helper.read_bytes()
        loader = self.root / "libphoenix.so"
        loader.write_bytes(b"fixture")
        for image in (self.image("0.2.19", channel="failed"),
                      self.image("0.2.20", empty_updater=True),
                      self.image("0.2.21", channel="missing-version")):
            self.install(image, success=False)
            self.env["SUNBIRD_LOCAL_LOADER"] = str(loader)
            self.install(image, success=False)
            self.env["SUNBIRD_LOCAL_LOADER"] = ""
            self.assertEqual(package.read_bytes(), current.read_bytes())
            shutil.copy(image, previous)
            result = subprocess.run([launcher, "--rollback"], env=self.env, capture_output=True,
                                    text=True, timeout=5)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(package.read_bytes(), current.read_bytes())
            shutil.copy(current, previous)
            shutil.copy(image, package)
            for args in ([], ["--check-update"], ["--background-update"], ["--rollback"]):
                result = subprocess.run([launcher, *args], env=self.env, capture_output=True,
                                        text=True, timeout=5)
                self.assertNotEqual(result.returncode, 0, (image, args, result.stdout))
                self.assertNotIn("helper-", result.stdout)
                self.assertEqual(helper.read_bytes(), before)
                self.assertEqual(package.read_bytes(), image.read_bytes())
            shutil.copy(current, package)

    def test_plain_version_alone_cannot_resync_a_managed_install(self):
        self.install(self.image("0.2.18"))
        package = self.home / "NyaaCord-x86_64.AppImage"
        package.write_text('#!/bin/sh\necho "NyaaCord 0.2.19"\n')
        for args in ([], ["--check-update"], ["--background-update"]):
            result = subprocess.run([self.home / "sunbird", *args], env=self.env,
                                    capture_output=True, text=True, timeout=5)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Could not verify", result.stderr)
            self.assertEqual((self.home / "version").read_text().strip(), "0.2.18")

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

    def test_local_loader_checks_discovered_clients_before_replacing_stable(self):
        self.install(self.image("0.2.17", channel="stable"))
        self.install(self.image("0.2.18", channel="stable"))
        package = self.home / "NyaaCord-x86_64.AppImage"
        previous = package.with_name(package.name + ".previous")
        protected = (package, previous, self.entry, self.home / "sunbird",
                     self.home / "version", self.home / "nyaacord-updater")
        before = {p: p.read_bytes() for p in protected}
        loader = self.root / "libphoenix.so"
        loader.write_bytes(b"fixture")
        canary = self.image("0.2.19", channel="canary")
        raw = self.image("0.2.20", channel="raw-phoenix")
        # Keep discovery inside the fixture even on systems with a real client on PATH.
        for name in ("sh", "dirname", "basename", "sed", "tr", "mkdir", "mktemp", "rm", "realpath",
                     "python3", "od", "env", "cat", "chmod", "cp", "mv", "ln", "flock", "stat",
                     "cksum", "awk"):
            (self.bin / name).symlink_to(shutil.which(name))
        env = dict(self.env, SUNBIRD_LOCAL_LOADER=str(loader), PATH=str(self.bin))

        def discover():
            return subprocess.run(["sh", self.script], cwd=self.root, env=env,
                                  capture_output=True, text=True, timeout=10)

        on_path = self.bin / "discord-phoenix"
        on_path.symlink_to(canary)
        renamed = self.root / "Downloads/Discord Preview.AppImage"
        renamed.parent.mkdir()
        for location in (on_path, renamed):
            if location == renamed:
                on_path.unlink()
                shutil.copy(canary, renamed)
                renamed.chmod(0o640)
            with self.subTest(location=location):
                result = discover()
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("portable", result.stderr)
                self.assertEqual({p: p.read_bytes() for p in protected}, before)
                self.assertFalse((self.home / loader.name).exists())
        self.assertFalse(os.access(renamed, os.X_OK))
        shutil.copy(raw, renamed)
        result = discover()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(str(renamed), result.stdout)
        self.assertEqual((self.home / loader.name).read_bytes(), loader.read_bytes())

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

    def test_reinstall_skips_displaced_canary_and_preserves_good_backup(self):
        old = self.image("0.2.16")
        current = self.image("0.2.19", channel="stable")
        self.install(old)
        self.install(current)
        package = self.home / "NyaaCord-x86_64.AppImage"
        previous = package.with_name(package.name + ".previous")
        for image in (self.image("0.2.17", channel="canary"), self.image("0.2.18+canary")):
            shutil.copy(image, package)
            self.install(current)
            self.assertEqual(package.read_bytes(), current.read_bytes())
            self.assertEqual(previous.read_bytes(), old.read_bytes())
        subprocess.run([self.home / "sunbird", "--rollback"], env=self.env, check=True, timeout=5)
        self.assertEqual(package.read_bytes(), old.read_bytes())
        self.assertEqual((self.home / "version").read_text().strip(), "0.2.16")

    def test_manual_and_early_exit_rollback_check_backup_before_replacing(self):
        current = self.image("0.2.19", channel="stable")
        self.install(current)
        launcher = self.home / "sunbird"
        package = self.home / "NyaaCord-x86_64.AppImage"
        previous = package.with_name(package.name + ".previous")
        for image in (self.image("0.2.18", channel="canary"), self.image("0.2.18+canary"),
                      self.image("0.2.17", channel="unknown"), self.image("0.2.16", empty_updater=True)):
            shutil.copy(image, previous)
            for args in (["--rollback"], []):
                result = subprocess.run([launcher, *args], env=self.env, timeout=5,
                                        capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Stable NyaaCord backup", result.stderr)
                self.assertEqual(package.read_bytes(), current.read_bytes())
                self.assertEqual(previous.read_bytes(), image.read_bytes())
                self.assertEqual((self.home / "version").read_text().strip(), "0.2.19")

        # A missing helper must not cause the launcher to use Canary's helper.
        package.write_bytes(b"broken runtime")
        (self.home / "nyaacord-updater").write_bytes(b"")
        shutil.copy(self.image("0.2.15", channel="canary"), previous)
        result = subprocess.run([launcher, "--rollback"], env=self.env, timeout=5,
                                capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Stable NyaaCord backup", result.stderr)
        self.assertEqual(package.read_bytes(), b"broken runtime")

    def test_early_exit_can_restore_stable(self):
        old = self.image("0.2.16", channel="stable")
        self.install(old)
        self.install(self.image("0.2.19", channel="stable"))
        # The fixtures exit with an error on normal launch, including the retry.
        result = subprocess.run([self.home / "sunbird"], env=self.env, timeout=5)
        self.assertEqual(result.returncode, 1)
        self.assertEqual((self.home / "NyaaCord-x86_64.AppImage").read_bytes(), old.read_bytes())
        self.assertEqual((self.home / "version").read_text().strip(), "0.2.16")

    def test_launcher_does_not_retry_or_notify_for_an_identical_backup(self):
        self.install(self.image("0.2.18", channel="stable"))
        launcher = self.home / "sunbird"
        package = self.home / "NyaaCord-x86_64.AppImage"
        previous = package.with_name(package.name + ".previous")
        shutil.copy(package, previous)
        previous.chmod(0o640)
        self.assertFalse(package.samefile(previous))
        inode = package.stat().st_ino
        notify = self.bin / "notify-send"
        notify.unlink()
        notify.write_text('#!/bin/sh\necho notified >> "$HOME/events"\n')
        notify.chmod(0o755)
        compare = self.bin / "cmp"
        compare.write_text('#!/bin/sh\necho compared >> "$HOME/events"\n'
                           f'exec "{shutil.which("cmp")}" "$@"\n')
        compare.chmod(0o755)
        events = self.root / "events"
        for status in (0, 1, 1):
            result = subprocess.run([launcher], env=dict(self.env, FIXTURE_EXIT=str(status)),
                                    capture_output=True, text=True, timeout=5)
            self.assertEqual(result.returncode, status, result.stderr)
            self.assertEqual(result.stdout.splitlines(), ["0.2.18"])
            self.assertEqual(package.stat().st_ino, inode)
            self.assertEqual(previous.stat().st_mode & 0o777, 0o640)
            if status == 0:
                self.assertFalse(events.exists())
        self.assertEqual(events.read_text().splitlines(), ["compared", "compared"])
        # A comparison error must not count as a different backup.
        compare.write_text("#!/bin/sh\nexit 2\n")
        result = subprocess.run([launcher], env=dict(self.env, FIXTURE_EXIT="1"),
                                capture_output=True, text=True, timeout=5)
        self.assertEqual(result.stdout.splitlines(), ["0.2.18"])
        self.assertEqual(package.stat().st_ino, inode)
        helper = self.home / "nyaacord-updater"
        helper.write_text('#!/bin/sh\necho "$1" >> "$HOME/events"\n')
        subprocess.run([launcher, "--rollback"], env=self.env, check=True, timeout=5)
        self.assertEqual(events.read_text().splitlines(), ["compared", "compared", "rollback"])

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

    def test_rollback_uses_the_working_helper_before_syncing(self):
        previous = self.image("0.2.17", channel="stable")
        self.install(previous)
        self.install(self.image("0.2.18", channel="stable"))
        package = self.home / "NyaaCord-x86_64.AppImage"
        shutil.copy(self.image("0.2.19", channel="stable", broken_updater=True), package)
        launcher = self.home / "sunbird"
        subprocess.run([launcher, "--rollback"], env=self.env, check=True, timeout=5)
        self.assertEqual(package.read_bytes(), previous.read_bytes())
        self.assertEqual((self.home / "version").read_text().strip(), "0.2.17")
        self.assertEqual(subprocess.check_output([launcher, "--check-update"],
                                                 env=self.env, text=True).strip(), "helper-0.2.17")

    def test_rollback_probes_non_executable_backups_without_changing_rejected_files(self):
        stable = self.image("0.2.17", channel="stable")
        current = self.image("0.2.19", channel="stable")
        self.install(current)
        package = self.home / "NyaaCord-x86_64.AppImage"
        previous = package.with_name(package.name + ".previous")
        launcher = self.home / "sunbird"
        for image in (self.image("0.2.18", channel="canary"), stable):
            shutil.copy(image, previous)
            previous.chmod(0o644)
            result = subprocess.run([launcher, "--rollback"], env=self.env, capture_output=True,
                                    text=True, timeout=5)
            if image == stable:
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(package.read_bytes(), stable.read_bytes())
                self.assertTrue(os.access(package, os.X_OK))
                self.assertEqual((self.home / "version").read_text().strip(), "0.2.17")
            else:
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Stable NyaaCord backup", result.stderr)
                self.assertFalse(os.access(previous, os.X_OK))
                self.assertEqual(package.read_bytes(), current.read_bytes())
                self.assertEqual(previous.read_bytes(), image.read_bytes())

    def test_rollback_recovers_truncated_type2_without_losing_the_damaged_file(self):
        old = self.image("0.2.17", channel="stable")
        self.install(old)
        current = self.image("0.2.18", channel="stable")
        self.install(current)
        package = self.home / "NyaaCord-x86_64.AppImage"
        previous = package.with_name(package.name + ".previous")
        damaged = current.read_bytes()[:11]
        package.write_bytes(damaged)
        (self.home / "nyaacord-updater").unlink()
        launcher = self.home / "sunbird"
        shutil.copy(self.image("0.2.16", channel="canary"), previous)
        failed = subprocess.run([launcher, "--rollback"], env=self.env, timeout=5,
                                capture_output=True, text=True)
        self.assertNotEqual(failed.returncode, 0)
        self.assertEqual(package.read_bytes(), damaged)
        self.assertFalse(list(self.home.glob("*.damaged.*")))
        shutil.copy(old, previous)
        automatic = subprocess.run([launcher, "--rollback"], timeout=5, capture_output=True,
                                   env=dict(self.env, NYAACORD_ROLLBACK_IF_CURRENT="guarded"))
        self.assertNotEqual(automatic.returncode, 0)
        self.assertEqual(package.read_bytes(), damaged)
        self.assertFalse(list(self.home.glob("*.damaged.*")))
        result = subprocess.run([launcher, "--rollback"], env=self.env, timeout=5,
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(package.read_bytes(), old.read_bytes())
        self.assertEqual(previous.read_bytes(), old.read_bytes())
        saved, = self.home.glob("*.damaged.*")
        self.assertEqual(saved.read_bytes(), damaged)
        self.assertIn(str(saved), result.stderr)
        self.assertEqual((self.home / "version").read_text().strip(), "0.2.17")
        self.assertEqual(subprocess.check_output([launcher, "--check-update"],
                                                 env=self.env, text=True).strip(), "helper-0.2.17")

    def test_rollback_refuses_a_symlink_to_an_unrelated_file(self):
        self.install(self.image("0.2.17", channel="stable"))
        self.install(self.image("0.2.18", channel="stable"))
        package = self.home / "NyaaCord-x86_64.AppImage"
        other = self.root / "other"
        other.write_bytes(b"unrelated")
        package.unlink()
        package.symlink_to(other)
        result = subprocess.run([self.home / "sunbird", "--rollback"], env=self.env,
                                capture_output=True, timeout=5)
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(package.is_symlink())
        self.assertEqual(other.read_bytes(), b"unrelated")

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
