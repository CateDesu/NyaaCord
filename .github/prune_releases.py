#!/usr/bin/env python3
"""Prune superseded NyaaCord GitHub releases after verifying the newest release."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import stat
import struct
import subprocess
import sys
import tempfile
import zipfile
import zlib
from pathlib import Path
from typing import Callable

DEFAULT_REPO = "CateDesu/NyaaCord"
APPIMAGE_ASSET = "NyaaCord-x86_64.AppImage"
LEGACY_APPIMAGE_ASSET = "Nyaacord-x86_64.AppImage"
WINDOWS_ASSET = "NyaaCord-x86_64.exe"
CHECKSUMS_ASSET = "SHA256SUMS.txt"
PACKAGE_ASSETS = (APPIMAGE_ASSET, WINDOWS_ASSET)
# The updater caps package downloads on each platform.
MAX_PACKAGE_BYTES = {APPIMAGE_ASSET: 2 * 1024**3, WINDOWS_ASSET: 1024**3}
RELEASE_PROJECTION = (
    ".[] | {id, tag_name, draft, prerelease, "
    "assets: [.assets[] | {id, name, size, state, digest, updated_at}]}"
)

TAG_PATTERN = re.compile(r"^v(\d+)\.(\d+)\.(\d+)(?:\.(\d+))?$", re.ASCII)
SHA256_PATTERN = re.compile(r"^[0-9a-f]{64}$")
REPO_PATTERN = re.compile(r"^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$")


def validate_repo(repo: str) -> str:
    if not isinstance(repo, str) or not REPO_PATTERN.fullmatch(repo):
        raise ValueError(f"Invalid repository identifier: {repo!r}")
    owner, name = repo.split("/", 1)
    if owner in {".", ".."} or name in {".", ".."}:
        raise ValueError(f"Invalid repository identifier: {repo!r}")
    return repo


def parse_version(tag: str) -> tuple[int, int, int, int]:
    if not isinstance(tag, str):
        raise ValueError("Use a stable numeric v-prefixed tag")
    match = TAG_PATTERN.fullmatch(tag)
    if match is None:
        raise ValueError("Use a stable numeric v-prefixed tag")
    major, minor, patch, revision = match.groups()
    parts = (int(major), int(minor), int(patch), int(revision or 0))
    if max(parts) > 2**64 - 1:
        raise ValueError("Release version exceeds the updater's numeric range")
    return parts


def is_numeric_tag(tag: object) -> bool:
    return isinstance(tag, str) and TAG_PATTERN.fullmatch(tag) is not None


def compare_versions(left: str, right: str) -> int:
    a = parse_version(left)
    b = parse_version(right)
    return (a > b) - (a < b)


def is_stable(release: dict) -> bool:
    return release.get("draft") is False and release.get("prerelease") is False


def is_positive_int(value: object) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value > 0


def has_required_assets(release: dict, *, allow_legacy: bool = False) -> bool:
    assets = release.get("assets")
    if not isinstance(assets, list):
        return False
    uploaded = {
        asset["name"]
        for asset in assets
        if isinstance(asset, dict)
        and isinstance(asset.get("name"), str)
        and asset.get("state") == "uploaded"
        and is_positive_int(asset.get("size"))
    }
    if allow_legacy:
        return bool(uploaded & {APPIMAGE_ASSET, LEGACY_APPIMAGE_ASSET}) and CHECKSUMS_ASSET in uploaded
    return uploaded.issuperset((*PACKAGE_ASSETS, CHECKSUMS_ASSET))


def parse_release_stream(text: str) -> list[dict]:
    decoder = json.JSONDecoder()
    releases: list[dict] = []
    idx = 0
    length = len(text)
    while idx < length:
        while idx < length and text[idx].isspace():
            idx += 1
        if idx >= length:
            break
        obj, next_idx = decoder.raw_decode(text, idx)
        if not isinstance(obj, dict):
            raise ValueError("Expected JSON object in release stream")
        releases.append(obj)
        idx = next_idx
    return releases


def parse_sha256sums(text: str, asset_name: str) -> str:
    matched: str | None = None
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            continue
        digest, name = parts
        normalized_name = name.removeprefix("*").removeprefix("./")
        if normalized_name != asset_name:
            continue
        if SHA256_PATTERN.fullmatch(digest) is None:
            raise ValueError(f"Invalid checksum digest for {asset_name}")
        if matched is not None and matched != digest:
            raise ValueError(f"Conflicting checksum entries for {asset_name}")
        matched = digest
    if matched is None:
        raise ValueError(f"Checksum missing for {asset_name}")
    return matched


def sha256_file(path: Path) -> str:
    hasher = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(65536)
            if not chunk:
                break
            hasher.update(chunk)
    return hasher.hexdigest()


def _elf64_image_end(fh, head: bytes, size: int) -> int | None:
    ph_offset, sh_offset = struct.unpack_from("<QQ", head, 32)
    ph_size, ph_count, sh_size, sh_count = struct.unpack_from("<HHHH", head, 54)
    if not ph_offset and not sh_offset:
        return None
    end = 64
    if ph_offset:
        if ph_offset < 64 or ph_size != 56 or not ph_count:
            return None
        ph_end = ph_offset + ph_size * ph_count
        if ph_end > size:
            return None
        end = max(end, ph_end)
        fh.seek(ph_offset)
        table = fh.read(ph_size * ph_count)
        if len(table) != ph_size * ph_count:
            return None
        for index in range(ph_count):
            seg_off, _, _, file_size = struct.unpack_from("<QQQQ", table, index * ph_size + 8)
            if file_size:
                if seg_off + file_size > size:
                    return None
                end = max(end, seg_off + file_size)
    if sh_offset:
        if sh_offset < 64 or sh_size != 64 or not sh_count:
            return None
        sh_end = sh_offset + sh_size * sh_count
        if sh_end > size:
            return None
        end = max(end, sh_end)
        fh.seek(sh_offset)
        table = fh.read(sh_size * sh_count)
        if len(table) != sh_size * sh_count:
            return None
        for index in range(sh_count):
            sec_type, = struct.unpack_from("<I", table, index * sh_size + 4)
            sec_off, sec_size = struct.unpack_from("<QQ", table, index * sh_size + 24)
            if sec_type != 8 and sec_size:
                if sec_off + sec_size > size:
                    return None
                end = max(end, sec_off + sec_size)
    return end


def is_valid_appimage_header(path: Path) -> bool:
    # Type 2 AppImages append SquashFS directly after the ELF runtime image.
    size = path.stat().st_size
    with path.open("rb") as fh:
        head = fh.read(64)
        if (len(head) != 64 or head[:7] != b"\x7fELF\x02\x01\x01"
                or head[8:11] != b"AI\x02" or head[18:20] != b"\x3e\x00"):
            return False
        offset = _elf64_image_end(fh, head, size)
        if offset is None or offset + 96 > size:
            return False
        fh.seek(offset)
        block = fh.read(96)
    if len(block) != 96 or block[:4] != b"hsqs" or block[28:32] != b"\x04\x00\x00\x00":
        return False
    used, = struct.unpack_from("<Q", block, 40)
    inode_table, directory_table = struct.unpack_from("<QQ", block, 64)
    return 96 <= inode_table < used and 96 <= directory_table < used <= size - offset


def _is_safe_archive_path(name: str) -> bool:
    if not name or name.startswith("/") or "\\" in name or "\x00" in name:
        return False
    parts = [part for part in name.split("/") if part]
    if not parts:
        return False
    if ":" in parts[0]:
        return False
    return all(part not in (".", "..") for part in parts)


def is_bundled_windows_exe(path: Path) -> bool:
    size = path.stat().st_size
    with path.open("rb") as fh:
        dos = fh.read(64)
        if len(dos) < 64 or dos[:2] != b"MZ":
            return False
        offset = int.from_bytes(dos[60:64], "little")
        if offset < 64 or offset + 26 > size:
            return False
        fh.seek(offset)
        pe = fh.read(26)
        if len(pe) != 26 or pe[:6] != b"PE\x00\x00\x64\x86":
            return False
        num_sections = int.from_bytes(pe[6:8], "little")
        optional_size = int.from_bytes(pe[20:22], "little")
        characteristics = int.from_bytes(pe[22:24], "little")
        if (
            not 2 <= optional_size <= size - offset - 24
            or pe[24:26] != b"\x0b\x02"
            or characteristics & 0x2000
        ):
            return False
        sec_table = offset + 24 + optional_size
        sec_end = sec_table + num_sections * 40
        if sec_end > size:
            return False
        pe_end = sec_end
        if num_sections:
            fh.seek(sec_table)
            raw_sections = fh.read(num_sections * 40)
            if len(raw_sections) != num_sections * 40:
                return False
            for index in range(num_sections):
                raw_size, raw_ptr = struct.unpack_from("<II", raw_sections, index * 40 + 16)
                if raw_size:
                    pe_end = max(pe_end, raw_ptr + raw_size)
        if pe_end >= size:
            return False
    try:
        with zipfile.ZipFile(path) as archive:
            stamp = archive.getinfo("nyaacord-client.stamp")
            discord = archive.getinfo("Discord.exe")
            if (
                stamp.is_dir()
                or stamp.file_size > 128
                or discord.is_dir()
                or discord.file_size == 0
            ):
                return False
            entries = sorted(archive.infolist(), key=lambda entry: entry.filename)
            if len({entry.filename for entry in entries}) != len(entries):
                return False
            manifest = hashlib.sha256()
            for entry in entries:
                if (
                    entry.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED)
                    or stat.S_ISLNK(entry.external_attr >> 16)
                    or not _is_safe_archive_path(entry.filename)
                ):
                    return False
                if entry.is_dir() or entry == stamp:
                    continue
                with archive.open(entry) as stream:
                    digest = hashlib.sha256()
                    actual_size = 0
                    for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                        actual_size += len(chunk)
                        digest.update(chunk)
                if actual_size != entry.file_size:
                    return False
                manifest.update(f"{entry.filename}\0{actual_size}\0{digest.hexdigest()}\n".encode("utf-8"))
            stamp_raw = archive.read(stamp)
            if len(stamp_raw) > 128:
                return False
            return stamp_raw.strip() == b"v1:" + manifest.hexdigest().encode("ascii")
    except (
        KeyError,
        zipfile.BadZipFile,
        zipfile.LargeZipFile,
        zlib.error,
        EOFError,
        RuntimeError,
        NotImplementedError,
    ):
        return False


def retention_plan(releases: list[dict], tag: str | None = None) -> dict:
    if tag:
        parse_version(tag)
        matches = [r for r in releases if r.get("tag_name") == tag]
        if len(matches) != 1:
            raise ValueError("Published NyaaCord release with required assets is required")
        keep = matches[0]
        if not is_stable(keep) or not has_required_assets(keep):
            raise ValueError("Published NyaaCord release with required assets is required")
        keep_tag = tag
    else:
        candidates = [
            r
            for r in releases
            if is_stable(r) and is_numeric_tag(r.get("tag_name")) and has_required_assets(r)
        ]
        if not candidates:
            raise ValueError("Published NyaaCord release with required assets is required")
        keep = max(candidates, key=lambda r: parse_version(r["tag_name"]))
        keep_tag = keep["tag_name"]

    if any(
        is_stable(r)
        and is_numeric_tag(r.get("tag_name"))
        and compare_versions(r["tag_name"], keep_tag) > 0
        for r in releases
    ):
        raise ValueError("Only the newest stable release may prune older releases")

    remove = [
        r
        for r in releases
        if is_stable(r)
        and is_numeric_tag(r.get("tag_name"))
        and compare_versions(r["tag_name"], keep_tag) < 0
        and has_required_assets(r, allow_legacy=True)
    ]

    if any(not is_positive_int(r.get("id")) for r in [keep, *remove]):
        raise ValueError("Release identity is missing")

    remove.sort(key=lambda r: (parse_version(r["tag_name"]), r["id"]))
    return {"keep": keep, "remove": remove}


def release_identity(release: dict) -> str:
    assets = release.get("assets") or []
    canonical_assets = [
        [asset.get(field) for field in ("id", "name", "size", "state", "digest", "updated_at")]
        for asset in assets
    ]
    return json.dumps(
        [
            release.get("id"),
            release.get("tag_name"),
            release.get("draft"),
            release.get("prerelease"),
            canonical_assets,
        ],
        separators=(",", ":"),
    )


def gh(args: list[str]) -> str:
    result = subprocess.run(["gh", *args], check=False, capture_output=True, text=True)
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or f"gh exited with {result.returncode}"
        raise RuntimeError(detail)
    return result.stdout.strip()


def _single_uploaded_asset(keep: dict, name: str) -> dict:
    matches = [
        asset
        for asset in keep.get("assets", [])
        if isinstance(asset, dict) and asset.get("name") == name
    ]
    if len(matches) != 1:
        raise ValueError(f"Expected single {name} asset on release {keep.get('tag_name')}")
    asset = matches[0]
    if asset.get("state") != "uploaded" or not is_positive_int(asset.get("size")):
        raise ValueError(f"Release asset {name} is incomplete")
    return asset


def verify_published_release(
    repo: str,
    keep: dict,
    local_dir: Path | None,
    verify_package_bytes: bool,
    execute: Callable[[list[str]], str],
) -> None:
    sums_asset = _single_uploaded_asset(keep, CHECKSUMS_ASSET)
    packages = {name: _single_uploaded_asset(keep, name) for name in PACKAGE_ASSETS}
    for name, asset in packages.items():
        if asset["size"] > MAX_PACKAGE_BYTES[name]:
            raise ValueError(f"Published {name} exceeds the updater's download limit")
    patterns = [CHECKSUMS_ASSET, *packages] if verify_package_bytes else [CHECKSUMS_ASSET]

    with tempfile.TemporaryDirectory(prefix="nyaacord-release-retention-") as tmp_dir:
        published = Path(tmp_dir) / "published"
        published.mkdir()
        download_args = [
            "release",
            "download",
            keep["tag_name"],
            "--repo",
            repo,
            "--dir",
            str(published),
        ]
        for pattern in patterns:
            download_args.extend(["--pattern", pattern])
        execute(download_args)

        sums_path = published / CHECKSUMS_ASSET
        if not sums_path.is_file() or sums_path.stat().st_size == 0:
            raise ValueError(f"Missing downloaded {CHECKSUMS_ASSET}")
        if sums_path.stat().st_size != sums_asset["size"]:
            raise ValueError(f"Published asset size mismatch for {CHECKSUMS_ASSET}")

        sums = sums_path.read_text(encoding="utf-8")
        sums_digest = sums_asset.get("digest")
        if sums_digest and sums_digest != f"sha256:{sha256_file(sums_path)}":
            raise ValueError(f"Published digest does not match {CHECKSUMS_ASSET}")

        if local_dir is not None:
            local_sums = local_dir / CHECKSUMS_ASSET
            if not local_sums.is_file():
                raise ValueError(f"Local verified assets missing in {local_dir}")
            if local_sums.read_bytes() != sums_path.read_bytes():
                raise ValueError(f"Published asset differs from local build: {CHECKSUMS_ASSET}")

        for name, asset in packages.items():
            expected_sha = parse_sha256sums(sums, name)
            digest = asset.get("digest")
            if digest and digest != f"sha256:{expected_sha}":
                raise ValueError(f"Published digest does not match {name}")
            if verify_package_bytes:
                path = published / name
                if not path.is_file() or path.stat().st_size != asset["size"]:
                    raise ValueError(f"Published asset size mismatch for {name}")
                if sha256_file(path) != expected_sha:
                    raise ValueError(f"Published {name} checksum mismatch")
                validate = is_valid_appimage_header if name == APPIMAGE_ASSET else is_bundled_windows_exe
                if not validate(path):
                    raise ValueError(f"Published {name} has an invalid package")
            if local_dir is not None:
                if not verify_package_bytes:
                    raise ValueError("Cannot compare local packages without downloading published bytes")
                local_pkg = local_dir / name
                if not local_pkg.is_file():
                    raise ValueError(f"Local verified assets missing in {local_dir}")
                if sha256_file(local_pkg) != expected_sha:
                    raise ValueError(f"Published asset differs from local build: {name}")


def prune_releases(
    tag: str | None = None,
    local_dir: str | Path | None = None,
    *,
    repo: str | None = None,
    dry_run: bool = False,
    execute: Callable[[list[str]], str] = gh,
) -> dict:
    target_repo = validate_repo(repo or os.environ.get("GITHUB_REPOSITORY") or DEFAULT_REPO)
    local_path = Path(local_dir).resolve() if local_dir is not None else None

    def list_releases() -> list[dict]:
        raw = execute(
            [
                "api",
                "--paginate",
                "--jq",
                RELEASE_PROJECTION,
                f"repos/{target_repo}/releases?per_page=100",
            ]
        )
        return parse_release_stream(raw)

    initial = retention_plan(list_releases(), tag)
    keep_tag = initial["keep"]["tag_name"]
    verify_bytes = bool(initial["remove"] or local_path is not None)
    verify_published_release(target_repo, initial["keep"], local_path, verify_bytes, execute)

    if dry_run:
        return {
            "kept": keep_tag,
            "wouldRemove": [release["tag_name"] for release in initial["remove"]],
            "removed": [],
            "tagsRetained": True,
        }

    removed: list[str] = []
    for candidate in initial["remove"]:
        current = retention_plan(list_releases(), keep_tag)
        target = next((r for r in current["remove"] if r["id"] == candidate["id"]), None)
        if (
            release_identity(current["keep"]) != release_identity(initial["keep"])
            or target is None
            or release_identity(target) != release_identity(candidate)
        ):
            raise RuntimeError("Release assets changed during cleanup; nothing further was deleted")

        execute(["api", "--method", "DELETE", f"repos/{target_repo}/releases/{target['id']}"])
        if any(r.get("id") == target["id"] for r in list_releases()):
            raise RuntimeError(f"Release deletion did not land: {target['tag_name']}")
        removed.append(target["tag_name"])
        print(f"Removed superseded release {target['tag_name']}; tag retained", file=sys.stderr)

    return {"kept": keep_tag, "removed": removed, "tagsRetained": True}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Prune superseded NyaaCord GitHub releases.")
    parser.add_argument("--tag", default=None, help="Published tag to keep; defaults to newest stable release")
    parser.add_argument("--dir", dest="local_dir", default=None, help="Optional local dist directory to compare against")
    parser.add_argument("--repo", default=None, help="GitHub owner/name override")
    parser.add_argument("--dry-run", action="store_true", help="Plan and verify without deleting releases")
    args = parser.parse_args(argv)

    try:
        result = prune_releases(
            args.tag or None,
            args.local_dir,
            repo=args.repo or None,
            dry_run=args.dry_run,
        )
    except Exception as exc:  # noqa: BLE001
        print(str(exc), file=sys.stderr)
        return 1

    print(json.dumps(result))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
