"""Publish a verified desktop package and its checksums from a Linux build host."""

import argparse
import fcntl
import hashlib
import os
import shutil
import tempfile
from contextlib import ExitStack
from pathlib import Path


def publish(staged, output, manifest, sidecar):
    directory = output.parent
    if manifest and output.name == "SHA256SUMS.txt":
        raise ValueError("Package and manifest paths must differ")
    directory.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=directory, prefix=".nyaacord-build-") as temp:
        temp = Path(temp)
        package = temp / "package"
        if not staged.is_symlink():
            try:
                os.link(staged, package)
            except OSError:
                shutil.copy2(staged, package)
        else:
            shutil.copy2(staged, package)
        sha = hashlib.sha256()
        with package.open("rb") as stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                sha.update(chunk)
        digest = sha.hexdigest()
        line = f"{digest}  {output.name}\n"
        # Linux and Windows builds can finish in either order in the same dist directory.
        with ExitStack() as stack:
            lock = os.open(directory, os.O_RDONLY)
            stack.callback(os.close, lock)
            fcntl.flock(lock, fcntl.LOCK_EX)
            metadata = []
            if manifest:
                sums = directory / "SHA256SUMS.txt"
                entries = {}
                if sums.exists():
                    for raw in sums.read_text(encoding="utf-8").splitlines():
                        existing = raw.strip()
                        if not existing or existing.startswith("#"):
                            continue
                        fields = existing.split(maxsplit=1)
                        if len(fields) == 2:
                            name = fields[1].lstrip("*").removeprefix("./")
                            entries[name] = existing + "\n"
                entries[output.name] = line
                (temp / "sums").write_text(
                    "".join(entries[name] for name in sorted(entries)),
                    encoding="utf-8",
                )
                metadata.append((temp / "sums", sums))
            if sidecar:
                (temp / "sidecar").write_text(line, encoding="utf-8")
                metadata.append((temp / "sidecar", output.with_name(output.name + ".sha256")))
            # Commit the package last so any failed rename can restore the small checksum files.
            with ExitStack() as restore:
                for source, dest in metadata:
                    backup = source.with_suffix(".old")
                    existed = os.path.lexists(dest)
                    if existed:
                        shutil.copy2(dest, backup, follow_symlinks=False)
                    source.replace(dest)
                    if existed:
                        restore.callback(backup.replace, dest)
                    else:
                        restore.callback(dest.unlink)
                package.replace(output)
                restore.pop_all()
        return digest


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("staged", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--manifest", action="store_true")
    parser.add_argument("--sidecar", action="store_true")
    args = parser.parse_args()
    print(publish(args.staged, args.output, args.manifest, args.sidecar))
