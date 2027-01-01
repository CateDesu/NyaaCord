#!/bin/sh
# Installs NyaaCord for Linux desktop Phoenix from a NyaaCord AppImage, a cloned
# checkout, a local loader, or the latest GitHub release.
set -eu

data=${XDG_DATA_HOME:-$HOME/.local/share}
home=$data/sunbird
entry=$data/applications/com.discord.libdiscord.desktop
legacy_entry=$data/applications/sunbird.desktop
repo=${NYAACORD_REPO:-CateDesu/NyaaCord}
local_loader=${SUNBIRD_LOCAL_LOADER:-}
install_version=${NYAACORD_INSTALL_VERSION:-}

DEFAULT_PLUGINS="clear-urls dearrow fakenitro favorite-media fix-embeds global-badges message-latency message-logger no-gift-button no-profile-themes no-quest-ads no-reply-mention silent-typing spoiler-mode text-replace translate view-raw"

refresh_desktop_cache() {
   if [ -d "$1" ] && command -v update-desktop-database >/dev/null 2>&1; then
      update-desktop-database "$1" || true
   fi
   if command -v kbuildsycoca6 >/dev/null 2>&1; then
      kbuildsycoca6 >/dev/null 2>&1 || true
   elif command -v kbuildsycoca5 >/dev/null 2>&1; then
      kbuildsycoca5 >/dev/null 2>&1 || true
   fi
}

usage() {
   cat <<'EOF'
Usage: scripts/nyaacord-linux.sh [options] [AppImage-or-discord-phoenix-path]

Options:
  --uninstall           Remove NyaaCord launcher, data files, and desktop entry
  --no-runtime          Configure desktop entry to launch with gate only
  --gate-only           Alias for --no-runtime
  --version <ver>       Seed installed version metadata for local checkout installs
  -h, --help            Show this help message
EOF
}

no_runtime=
uninstall=0
arg_path=

while [ "$#" -gt 0 ]; do
   case "$1" in
      --uninstall)
         uninstall=1
         shift
         ;;
      --no-runtime|--gate-only)
         no_runtime=1
         shift
         ;;
      --version)
         [ "$#" -ge 2 ] || { echo "--version requires a value" >&2; exit 1; }
         install_version=$2
         shift 2
         ;;
      -h|--help)
         usage
         exit 0
         ;;
      --)
         shift
         [ "$#" -gt 0 ] && arg_path=$1
         break
         ;;
      -*)
         echo "Unknown option: $1" >&2
         usage >&2
         exit 1
         ;;
      *)
         if [ -z "$arg_path" ]; then
            arg_path=$1
         else
            echo "Unexpected argument: $1" >&2
            exit 1
         fi
         shift
         ;;
   esac
done

is_nyaacord_desktop_entry() {
   [ -f "$1" ] || return 1
   grep -Fxq "X-NyaaCord-Managed=true" "$1" 2>/dev/null \
      || grep -Fxq "X-Nyaacord-Managed=true" "$1" 2>/dev/null \
      || grep -Fq "$home/sunbird" "$1" 2>/dev/null \
      || grep -Eq '^Name=Nyaa[Cc]ord$' "$1" 2>/dev/null
}

if [ "$uninstall" = 1 ]; then
   rm -rf "$home" "$legacy_entry"
   if is_nyaacord_desktop_entry "$entry"; then
      rm -f "$entry"
   fi
   refresh_desktop_cache "$data/applications"
   echo "NyaaCord is uninstalled. Discord itself was not changed."
   exit 0
fi

validate_repo() {
   r=$1
   owner=${r%%/*}
   name=${r#*/}
   if [ "$owner" = "$r" ] || [ -z "$owner" ] || [ -z "$name" ] || [ "$owner" = "." ] || [ "$owner" = ".." ] || [ "$name" = "." ] || [ "$name" = ".." ]; then
      return 1
   fi
   case "$name" in
      */*) return 1 ;;
   esac
   case "$owner$name" in
      *[!A-Za-z0-9._-]*) return 1 ;;
   esac
   return 0
}

if ! validate_repo "$repo"; then
   echo "Invalid NYAACORD_REPO '$repo': expected owner/name" >&2
   exit 1
fi

# LD_PRELOAD splits on spaces and colons, and desktop Exec needs quoting for the rest.
case $home in
   *[[:space:]:\"\$\`\\\']*)
      echo "NyaaCord can't be installed under $home: set XDG_DATA_HOME to a path without spaces, colons or quotes." >&2
      exit 1
      ;;
esac

script_dir=
repo_root=
if [ -f "$0" ]; then
   script_dir=$(cd "$(dirname -- "$0")" && pwd)
   if [ -f "$script_dir/../Cargo.toml" ]; then
      repo_root=$(cd "$script_dir/.." && pwd)
   fi
fi

parse_workspace_version() {
   if [ -n "$repo_root" ] && [ -f "$repo_root/Cargo.toml" ] && command -v python3 >/dev/null 2>&1; then
      python3 - "$repo_root/Cargo.toml" <<'PY'
import re, sys
text = open(sys.argv[1], encoding="utf-8").read()
m = re.search(r"(?ms)^\[workspace\.package\]\s*(.*?)(?:^\[|\Z)", text)
if m:
    vm = re.search(r'(?m)^\s*version\s*=\s*"([^"]+)"', m.group(1))
    if vm:
        print(vm.group(1))
        sys.exit(0)
print("0.1.0")
PY
   else
      printf '%s\n' "0.1.0"
   fi
}

normalize_version() {
   v=$(printf '%s' "$1" | tr -d '\r\n' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//;s/^[vV]//')
   printf '%s\n' "$v"
}

seed_version=$(normalize_version "$install_version")
if [ -z "$seed_version" ]; then
   seed_version=$(normalize_version "$(parse_workspace_version)")
fi
if [ -z "$seed_version" ]; then
   seed_version="0.1.0"
fi

if [ -n "$local_loader" ] && { [ ! -f "$local_loader" ] || [ ! -r "$local_loader" ]; }; then
   echo "Cannot read local loader at $local_loader" >&2
   exit 1
fi

if [ -n "$arg_path" ]; then
   if [ ! -f "$arg_path" ]; then
      echo "No file at $arg_path" >&2
      exit 1
   fi
   arg_path=$(realpath "$arg_path")
fi

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# Single-quotes a value for the generated launcher.
q() { printf "'%s'" "$(printf %s "$1" | sed "s/'/'\\\\''/g")"; }

is_type2_appimage() {
   [ -f "$1" ] && [ -r "$1" ] || return 1
   hex=$(od -An -tx1 -N11 "$1" 2>/dev/null | tr -d ' \t\r\n')
   case "$hex" in
      7f454c46????????414902) return 0 ;;
      *) return 1 ;;
   esac
}

appimage_exec_src() {
   src=$1
   if [ -x "$src" ]; then
      printf '%s\n' "$src"
      return 0
   fi
   cache_key=$(printf '%s' "$src" | cksum | awk '{print $1"-"$2}')
   cached="$WORK/exec-$cache_key.AppImage"
   if [ ! -x "$cached" ]; then
      cp "$src" "$cached"
      chmod +x "$cached"
   fi
   printf '%s\n' "$cached"
}

extract_batch_from_appimage() {
   src=$1
   out_root=$2
   shift 2
   is_type2_appimage "$src" || return 1
   rm -rf "$out_root"
   mkdir -p "$out_root"
   exec_src=$(appimage_exec_src "$src")
   if command -v unsquashfs >/dev/null 2>&1; then
      off=$(env -u LD_PRELOAD -u APPIMAGE -u APPDIR -u OWD -u ARGV0 -u APPIMAGE_EXTRACT_AND_RUN "$exec_src" --appimage-offset 2>/dev/null || true)
      case "$off" in
         ''|*[!0-9]*) ;;
         *)
            if env -u LD_PRELOAD unsquashfs -n -q -f -o "$off" -d "$out_root/squashfs-root" "$exec_src" "$@" >/dev/null 2>&1 &&
               [ -d "$out_root/squashfs-root" ]; then
               return 0
            fi
            rm -rf "$out_root/squashfs-root"
            ;;
      esac
   fi
   (
      cd "$out_root" || exit 1
      for rel in "$@"; do
         env -u LD_PRELOAD -u APPIMAGE -u APPDIR -u OWD -u ARGV0 -u APPIMAGE_EXTRACT_AND_RUN "$exec_src" --appimage-extract "$rel" >/dev/null 2>&1 || exit 1
      done
   )
}

extract_from_appimage() {
   src=$1
   rel=$2
   dst=$3
   if extract_batch_from_appimage "$src" "$WORK/extract" "$rel" &&
      [ -f "$WORK/extract/squashfs-root/$rel" ]; then
      cp "$WORK/extract/squashfs-root/$rel" "$dst"
      return
   fi
   return 1
}

is_nyaacord_appimage() {
   is_type2_appimage "$1" || return 1
   if ! extract_batch_from_appimage "$1" "$WORK/client" usr/lib/nyaacord/version usr/lib/nyaacord/channel usr/bin/nyaacord-updater; then
      echo "Could not verify the AppImage channel" >&2
      exit 1
   fi
   metadata=$WORK/client/squashfs-root/usr/lib/nyaacord
   [ -e "$metadata/version" ] || [ -e "$metadata/channel" ] || [ -e "$WORK/client/squashfs-root/usr/bin/nyaacord-updater" ]
}

stable_package() {
   [ ! -L "$1/channel" ] || return 1
   if [ -e "$1/channel" ]; then
      [ -f "$1/channel" ] && [ "$(cat "$1/channel")" = stable ]
   else
      # A successful probe with no marker can be a legacy Stable package.
      helper_path="$1/../../bin/nyaacord-updater"
      [ -f "$helper_path" ] && [ ! -L "$helper_path" ] && [ -s "$helper_path" ] || return 1
      [ -f "$1/version" ] && [ ! -L "$1/version" ] || return 1
      legacy_version=$(sed 's/^[[:space:]]*//;s/[[:space:]]*$//' "$1/version") || return 1
      case "$legacy_version" in ''|*+canary) return 1 ;; esac
   fi
}

require_stable_package() {
   if ! stable_package "$1"; then
      echo "Only Stable supports managed installation. Run Canary as a portable AppImage." >&2
      exit 1
   fi
}

stable_backup() (
   [ -f "$1" ] && [ ! -L "$1" ] || exit 1
   extract_batch_from_appimage "$1" "$WORK/backup" usr/lib/nyaacord/version usr/lib/nyaacord/channel usr/bin/nyaacord-updater || exit 1
   files=$WORK/backup/squashfs-root/usr
   [ -s "$files/lib/nyaacord/version" ] && [ -s "$files/bin/nyaacord-updater" ] &&
      stable_package "$files/lib/nyaacord"
)

find_discord_phoenix() {
   found=
   found=$(command -v discord-phoenix 2>/dev/null || true)
   if [ -z "$found" ] && command -v python3 >/dev/null 2>&1; then
      found=$(python3 - "$PWD" "$HOME/Applications" "$HOME/Downloads" "$HOME/Desktop" <<'PY'
import glob, os, sys
candidates = []
for base in sys.argv[1:]:
    if not base or not os.path.isdir(base):
        continue
    for pat in ("discord-phoenix*.AppImage", "*[Dd]iscord*.AppImage"):
        for path in glob.glob(os.path.join(base, pat)):
            name = os.path.basename(path)
            if name.lower().startswith("nyaacord"):
                continue
            if os.path.isfile(path):
                candidates.append((os.path.getmtime(path), os.path.realpath(path)))
if candidates:
    candidates.sort(key=lambda item: item[0], reverse=True)
    print(candidates[0][1])
PY
)
   fi
   if [ -z "$found" ]; then
      for dir in "$PWD" "$HOME/Applications" "$HOME/Downloads" "$HOME/Desktop"; do
         [ -d "$dir" ] || continue
         for candidate in "$dir"/discord-phoenix*.AppImage "$dir"/*[Dd]iscord*.AppImage; do
            [ -f "$candidate" ] || continue
            case "$(basename -- "$candidate")" in
               [Nn]yaa[Cc]ord*) continue ;;
            esac
            found=$candidate
            break 2
         done
      done
   fi
   if [ -n "$found" ]; then
      realpath "$found"
   fi
}

install_updater_binary() {
   if [ -n "$repo_root" ] && [ -x "$repo_root/target/release/nyaacord-updater" ]; then
      tmp=$(mktemp "$stage/nyaacord-updater.XXXXXX")
      if cp "$repo_root/target/release/nyaacord-updater" "$tmp" && chmod +x "$tmp" && mv -f "$tmp" "$stage/nyaacord-updater"; then
         return 0
      fi
      rm -f "$tmp"
   fi
   if [ -n "$repo_root" ] && [ -f "$repo_root/dist/NyaaCord-x86_64.AppImage" ] &&
      extract_from_appimage "$repo_root/dist/NyaaCord-x86_64.AppImage" "usr/bin/nyaacord-updater" "$WORK/nyaacord-updater"; then
      tmp=$(mktemp "$stage/nyaacord-updater.XXXXXX")
      if cp "$WORK/nyaacord-updater" "$tmp" && chmod +x "$tmp" && mv -f "$tmp" "$stage/nyaacord-updater"; then
         return 0
      fi
      rm -f "$tmp"
   fi
   if [ -n "$local_loader" ] && [ -x "$(dirname -- "$local_loader")/nyaacord-updater" ]; then
      tmp=$(mktemp "$stage/nyaacord-updater.XXXXXX")
      if cp "$(dirname -- "$local_loader")/nyaacord-updater" "$tmp" && chmod +x "$tmp" && mv -f "$tmp" "$stage/nyaacord-updater"; then
         return 0
      fi
      rm -f "$tmp"
   fi
   if [ -f "$home/nyaacord-updater" ] && [ -s "$home/nyaacord-updater" ] && [ -x "$home/nyaacord-updater" ]; then
      cp -p "$home/nyaacord-updater" "$stage/nyaacord-updater" && return 0
   fi
   if [ -n "$repo_root" ] && command -v cargo >/dev/null 2>&1; then
      echo "Building nyaacord-updater from checkout..."
      (cd "$repo_root" && NYAACORD_VERSION="$seed_version" cargo build --release -p phoenix-updater)
      if [ -x "$repo_root/target/release/nyaacord-updater" ]; then
         tmp=$(mktemp "$stage/nyaacord-updater.XXXXXX")
         if cp "$repo_root/target/release/nyaacord-updater" "$tmp" && chmod +x "$tmp" && mv -f "$tmp" "$stage/nyaacord-updater"; then
            return 0
         fi
         rm -f "$tmp"
      fi
   fi
   return 1
}

install_plugin_bundle() {
   loader_path=$1
   beside="$(dirname -- "$loader_path")/libplm.plugins.so"
   if [ -r "$beside" ]; then
      tmp=$(mktemp "$stage/libplm.plugins.so.XXXXXX")
      cp "$beside" "$tmp"
      chmod 0644 "$tmp"
      mv -f "$tmp" "$stage/libplm.plugins.so"
      return 0
   fi
   [ -n "$repo_root" ] || return 0
   command -v python3 >/dev/null 2>&1 || return 0

   esbuild_bin=${ESBUILD:-}
   if [ -z "$esbuild_bin" ] || [ ! -x "$esbuild_bin" ]; then
      esbuild_bin=$(command -v esbuild 2>/dev/null || true)
   fi
   if [ -z "$esbuild_bin" ] && [ -x "$repo_root/.cache/esbuild/node_modules/.bin/esbuild" ]; then
      esbuild_bin="$repo_root/.cache/esbuild/node_modules/.bin/esbuild"
   fi

   mkdir -p "$WORK/plugins"
   bundled_count=0
   for name in $DEFAULT_PLUGINS; do
      entry_ts="$repo_root/plugins/$name/src/index.ts"
      pre_js="$repo_root/target/plugins/$name.js"
      if [ -n "$esbuild_bin" ] && [ -f "$entry_ts" ]; then
         header=$(python3 - "$entry_ts" <<'PY'
import sys
out = []
for line in open(sys.argv[1], encoding="utf-8").read().splitlines():
    if line.startswith("// @"):
        out.append(line)
    else:
        break
sys.stdout.write("\n".join(out))
PY
)
         "$esbuild_bin" "$entry_ts" --bundle --format=iife --target=es2023 \
            --log-level=warning "--banner:js=$header" "--outfile=$WORK/plugins/$name.js"
         bundled_count=$((bundled_count + 1))
      elif [ -r "$pre_js" ]; then
         cp "$pre_js" "$WORK/plugins/$name.js"
         bundled_count=$((bundled_count + 1))
      fi
   done

   if [ "$bundled_count" -gt 0 ]; then
      tmp=$(mktemp "$stage/libplm.plugins.so.XXXXXX")
      if python3 - "$WORK/plugins" "$tmp" <<'PY'
import json, os, sys
src_dir, out_path = sys.argv[1], sys.argv[2]
bundle = {}
for fname in sorted(os.listdir(src_dir)):
    if fname.endswith(".js"):
        with open(os.path.join(src_dir, fname), encoding="utf-8") as fh:
            bundle[fname[:-3]] = fh.read()
with open(out_path, "w", encoding="utf-8") as fh:
    json.dump(bundle, fh, ensure_ascii=False)
PY
      then
         chmod 0644 "$tmp"
         mv -f "$tmp" "$stage/libplm.plugins.so"
      else
         rm -f "$tmp"
         return 1
      fi
   fi
}

verify_sha256sums_file() {
   sums_file=$1
   target_file=$2
   asset_name=$3
   expected=$(awk -v target="$asset_name" '
      /^[[:space:]]*#/ || /^[[:space:]]*$/ { next }
      {
         h = tolower($1)
         if (length(h) != 64 || h ~ /[^0-9a-f]/) next
         f = $2
         sub(/\r$/, "", f)
         sub(/^\*/, "", f)
         sub(/^\.\//, "", f)
         if (f == target) {
            print h
            exit 0
         }
      }
   ' "$sums_file")
   if [ -z "$expected" ]; then
      echo "SHA256SUMS.txt does not contain a valid checksum for $asset_name" >&2
      return 1
   fi
   actual=
   if command -v sha256sum >/dev/null 2>&1; then
      actual=$(sha256sum "$target_file" | awk '{print tolower($1)}')
   elif command -v python3 >/dev/null 2>&1; then
      actual=$(python3 - "$target_file" <<'PY'
import hashlib, sys
h = hashlib.sha256()
with open(sys.argv[1], "rb") as fh:
    for chunk in iter(lambda: fh.read(65536), b""):
        h.update(chunk)
print(h.hexdigest())
PY
)
   else
      echo "sha256sum or python3 is required to verify download integrity" >&2
      return 1
   fi
   if [ "$actual" != "$expected" ]; then
      echo "Checksum mismatch for $asset_name: expected $expected, got $actual" >&2
      return 1
   fi
   return 0
}

mkdir -p "$home" "$data/applications"
stage=$(mktemp -d "$home/.install.XXXXXX")
entry_tmp=
changed=
cleanup_install() {
   rc=$?
   trap - EXIT INT TERM HUP
   keep_stage=0
   if [ "$rc" -ne 0 ]; then
      for key in $changed; do
         dest=$home/$key
         [ "$key" != com.discord.libdiscord.desktop ] || dest=$entry
         if [ -e "$stage/old/$key" ] || [ -L "$stage/old/$key" ]; then
            if ! same_entry "$stage/old/$key" "$dest"; then
               mv -fT "$stage/old/$key" "$dest" || keep_stage=1
            fi
         else
            rm -f "$dest" || keep_stage=1
         fi
      done
   fi
   if [ "$keep_stage" -eq 0 ]; then
      rm -rf "$stage"
   else
      echo "Install recovery files remain in $stage/old" >&2
   fi
   [ -z "$entry_tmp" ] || rm -f "$entry_tmp"
   rm -rf "$WORK"
   if [ "${install_lock_dir:-}" ]; then rm -rf "$install_lock_dir"; fi
   exit "$rc"
}
install_lock_dir=
trap cleanup_install EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP
mkdir "$stage/old"

same_entry() {
   [ -e "$1" ] || [ -L "$1" ] || return 1
   [ -e "$2" ] || [ -L "$2" ] || return 1
   [ "$(stat -c '%d:%i' "$1")" = "$(stat -c '%d:%i' "$2")" ]
}

publish_file() {
   source_file=$1
   dest=$2
   key=${dest##*/}
   if [ -n "$source_file" ] && same_entry "$source_file" "$dest"; then
      return 0
   fi
   if [ -L "$dest" ] || [ -e "$dest" ]; then
      if [ ! -L "$dest" ] && [ ! -f "$dest" ]; then
         echo "Expected a file at $dest" >&2
         return 1
      fi
      ln -P "$dest" "$stage/old/$key" 2>/dev/null || cp -pP "$dest" "$stage/old/$key"
   elif [ -z "$source_file" ]; then
      return 0
   fi
   changed="$key $changed"
   if [ -n "$source_file" ]; then
      mv -fT "$source_file" "$dest"
   else
      rm -f "$dest"
   fi
}

managed_appimage="$stage/NyaaCord-x86_64.AppImage"
legacy_appimage="$home/Nyaacord-x86_64.AppImage"
discord=
mode=

if [ -n "$local_loader" ]; then
   mode=local_loader
   [ -z "$arg_path" ] || discord=$arg_path
elif [ -n "$arg_path" ]; then
   if is_nyaacord_appimage "$arg_path"; then
      mode=appimage_file
   else
      mode=local_loader
      discord=$arg_path
   fi
elif [ -n "$repo_root" ] && [ -f "$repo_root/dist/NyaaCord-x86_64.AppImage" ] &&
   is_nyaacord_appimage "$repo_root/dist/NyaaCord-x86_64.AppImage"; then
   arg_path="$repo_root/dist/NyaaCord-x86_64.AppImage"
   mode=appimage_file
elif [ -n "$repo_root" ] && [ -r "$repo_root/target/release/libphoenix.so" ]; then
   mode=local_loader
else
   mode=download_release
fi

case "$mode" in
   appimage_file)
      tmp=$(mktemp "$stage/NyaaCord-x86_64.AppImage.XXXXXX")
      if ! cp "$arg_path" "$tmp" || ! chmod +x "$tmp" || ! mv -f "$tmp" "$managed_appimage"; then
         rm -f "$tmp"
         echo "Failed to install AppImage to $managed_appimage" >&2
         exit 1
      fi
      ;;
   local_loader)
      loader_src=$local_loader
      if [ -z "$loader_src" ] && [ -n "$repo_root" ] && [ -r "$repo_root/target/release/libphoenix.so" ]; then
         loader_src="$repo_root/target/release/libphoenix.so"
      fi
      if [ -z "$loader_src" ]; then
         echo "No local libphoenix.so found. Build it first or pass a NyaaCord AppImage." >&2
         exit 1
      fi
      if [ -z "$discord" ]; then
         discord=$(find_discord_phoenix || true)
      fi
      if [ -z "$discord" ]; then
         cat >&2 <<EOF
Couldn't find Discord Phoenix. Looked for discord-phoenix on PATH and for a
Discord AppImage in $PWD, ~/Applications, ~/Downloads and ~/Desktop.

Pass the path to Discord Phoenix's AppImage:
  $0 /path/to/discord-phoenix.AppImage
EOF
         exit 1
      fi
      if [ ! -f "$discord" ] || [ ! -r "$discord" ]; then
         echo "Cannot read Discord Phoenix at $discord" >&2
         exit 1
      fi
      if is_nyaacord_appimage "$discord"; then
         require_stable_package "$WORK/client/squashfs-root/usr/lib/nyaacord"
      fi
      [ -x "$discord" ] || chmod +x "$discord"
      tmp=$(mktemp "$stage/libphoenix.so.XXXXXX")
      if ! cp "$loader_src" "$tmp" || ! mv -f "$tmp" "$stage/libphoenix.so"; then
         rm -f "$tmp"
         echo "Failed to install loader to $stage/libphoenix.so" >&2
         exit 1
      fi
      install_plugin_bundle "$loader_src"
      printf '%s\n' "$seed_version" > "$stage/version"
      install_updater_binary || true
      echo "Prepared local loader $loader_src (version $seed_version) for $discord"
      ;;
   download_release)
      echo "Downloading latest NyaaCord release from $repo..."
      if install_updater_binary && [ -x "$stage/nyaacord-updater" ]; then
         "$stage/nyaacord-updater" update --current "0.0.0" --target "$managed_appimage" --repo "$repo"
      else
         sums_url="https://github.com/$repo/releases/latest/download/SHA256SUMS.txt"
         sums_file="$WORK/SHA256SUMS.txt"
         if ! curl -fsSL --proto =https --proto-redir =https -o "$sums_file" "$sums_url" || [ ! -s "$sums_file" ]; then
            echo "Failed to download $sums_url" >&2
            exit 1
         fi
         asset=$(awk '
            /^[[:space:]]*#/ || length($1) != 64 || $1 ~ /[^0-9a-fA-F]/ { next }
            {f=$2; sub(/\r$/, "", f); sub(/^\*/, "", f); sub(/^\.\//, "", f)}
            f == "NyaaCord-x86_64.AppImage" {print f; found=1; exit}
            f == "Nyaacord-x86_64.AppImage" {old=f}
            END {if (!found) print old}' "$sums_file")
         [ -n "$asset" ] || { echo "AppImage missing from SHA256SUMS.txt" >&2; exit 1; }
         url="https://github.com/$repo/releases/latest/download/$asset"
         tmp=$(mktemp "$stage/NyaaCord-x86_64.AppImage.XXXXXX")
         if ! curl -fsSL --proto =https --proto-redir =https -o "$tmp" "$url" || [ ! -s "$tmp" ]; then
            rm -f "$tmp"
            echo "Failed to download $url" >&2
            exit 1
         fi
         if ! verify_sha256sums_file "$sums_file" "$tmp" "$asset" || ! is_type2_appimage "$tmp"; then
            rm -f "$tmp"
            echo "Downloaded release failed verification" >&2
            exit 1
         fi
         chmod +x "$tmp"
         mv -f "$tmp" "$managed_appimage"
      fi
      ;;
esac

if [ "$mode" != local_loader ]; then
   files=$WORK/package/squashfs-root
   if ! extract_batch_from_appimage "$managed_appimage" "$WORK/package" usr/lib/nyaacord/version usr/lib/nyaacord/channel usr/bin/nyaacord-updater; then
      echo "Could not read the NyaaCord AppImage" >&2
      exit 1
   fi
   require_stable_package "$files/usr/lib/nyaacord"
   if [ ! -s "$files/usr/lib/nyaacord/version" ] || [ ! -f "$files/usr/bin/nyaacord-updater" ] || [ ! -s "$files/usr/bin/nyaacord-updater" ]; then
      echo "NyaaCord AppImage is missing its version or updater" >&2
      exit 1
   fi
   detected_ver=$(normalize_version "$(cat "$files/usr/lib/nyaacord/version")")
   [ -n "$detected_ver" ] || { echo "Empty NyaaCord AppImage version" >&2; exit 1; }
   printf '%s\n' "$detected_ver" > "$stage/version"
   cp "$files/usr/bin/nyaacord-updater" "$stage/nyaacord-updater"
   chmod +x "$stage/nyaacord-updater"
fi

icon_tmp=$(mktemp "$stage/nyaacord.png.XXXXXX")
if [ -f "$managed_appimage" ] && extract_from_appimage "$managed_appimage" "nyaacord.png" "$icon_tmp" && [ -s "$icon_tmp" ]; then
   chmod 0644 "$icon_tmp" && mv -f "$icon_tmp" "$stage/nyaacord.png"
elif [ -n "$repo_root" ] && [ -r "$repo_root/assets/nyaacord.png" ]; then
   cp "$repo_root/assets/nyaacord.png" "$icon_tmp" && chmod 0644 "$icon_tmp" && mv -f "$icon_tmp" "$stage/nyaacord.png"
fi
rm -f "$icon_tmp"

gif_tmp=$(mktemp "$stage/nyaacord.gif.XXXXXX")
if [ -n "$repo_root" ] && [ -r "$repo_root/assets/nyaacord.gif" ]; then
   cp "$repo_root/assets/nyaacord.gif" "$gif_tmp" && chmod 0644 "$gif_tmp" && mv -f "$gif_tmp" "$stage/nyaacord.gif"
elif [ -f "$managed_appimage" ] && extract_from_appimage "$managed_appimage" "usr/share/nyaacord/nyaacord.gif" "$gif_tmp" && [ -s "$gif_tmp" ]; then
   chmod 0644 "$gif_tmp" && mv -f "$gif_tmp" "$stage/nyaacord.gif"
fi
rm -f "$gif_tmp"

icon=com.discord.libdiscord
if [ -f "$stage/nyaacord.png" ] || [ -f "$home/nyaacord.png" ]; then
   icon=$home/nyaacord.png
fi

launcher_tmp=$(mktemp "$stage/sunbird.XXXXXX")
cat > "$launcher_tmp" <<EOF
#!/bin/sh
set -eu

home=$(q "$home")
discord=$(q "$discord")
default_repo=$(q "$repo")
managed="\$home/NyaaCord-x86_64.AppImage"
updater="\$home/nyaacord-updater"

export NYAACORD_MANAGED_APPIMAGE="\$managed"
export NYAACORD_LAUNCHER="\$home/sunbird"
export NYAACORD_ICON="\$home/nyaacord.png"
export NYAACORD_REPO="\${NYAACORD_REPO:-\$default_repo}"

managed_version() {
   env -u LD_PRELOAD -u APPIMAGE -u APPDIR -u OWD -u ARGV0 NYAACORD_AUTO_UPDATE=0 "\$managed" --version 2>/dev/null \
      | sed -n 's/^Nyaa[Cc]ord //p' | head -n 1 | tr -d '\r' | sed 's/^[vV]//' || true
}

current_version() {
   if [ -x "\$managed" ]; then
      v=\$(managed_version)
      if [ -n "\$v" ]; then
         printf '%s\n' "\$v"
         return 0
      fi
   fi
   if [ -f "\$home/version" ]; then
      v=\$(tr -d '\r\n' < "\$home/version" | sed 's/^[vV]//')
      if [ -n "\$v" ]; then
         printf '%s\n' "\$v"
         return 0
      fi
   fi
   printf '%s\n' "0.0.0"
}

is_type2_appimage() {
   [ -f "\$1" ] && [ -r "\$1" ] || return 1
   hex=\$(od -An -tx1 -N11 "\$1" 2>/dev/null | tr -d ' \t\r\n')
   case "\$hex" in
      7f454c46????????414902) return 0 ;;
      *) return 1 ;;
   esac
}

stable_package() {
   [ ! -L "\$1/channel" ] || return 1
   if [ -e "\$1/channel" ]; then
      [ -f "\$1/channel" ] && [ "\$(cat "\$1/channel")" = stable ]
   else
      # A successful probe with no marker can be a legacy Stable package.
      helper_path="\$1/../../bin/nyaacord-updater"
      [ -f "\$helper_path" ] && [ ! -L "\$helper_path" ] && [ -s "\$helper_path" ] || return 1
      [ -f "\$1/version" ] && [ ! -L "\$1/version" ] || return 1
      legacy_version=\$(sed 's/^[[:space:]]*//;s/[[:space:]]*\$//' "\$1/version") || return 1
      case "\$legacy_version" in ''|*+canary) return 1 ;; esac
   fi
}

check_managed_channel() {
   stable_package "\$1" && return 0
   echo "Only Stable supports managed launches. Run Canary as a portable AppImage." >&2
   return 1
}

sync_from_managed() {
   [ -x "\$managed" ] || return 0
   signature=\$(stat -Lc '%d:%i:%s:%y' "\$managed") || return 1
   rm -f "\$home/.managed-image" || return 1
   if ! is_type2_appimage "\$managed"; then
      echo "Could not verify the managed AppImage. Use --rollback to restore a backup." >&2
      return 1
   fi
   tmpd=\$(mktemp -d)
   synced_version=0
   synced_updater=0
   extracted=0
   if command -v unsquashfs >/dev/null 2>&1; then
      off=\$(env -u LD_PRELOAD -u APPIMAGE -u APPDIR -u OWD -u ARGV0 -u APPIMAGE_EXTRACT_AND_RUN "\$managed" --appimage-offset 2>/dev/null || true)
      case "\$off" in
         ''|*[!0-9]*) ;;
         *)
            if env -u LD_PRELOAD unsquashfs -n -q -f -o "\$off" -d "\$tmpd/squashfs-root" "\$managed" \
               usr/lib/nyaacord/version usr/lib/nyaacord/channel usr/bin/nyaacord-updater nyaacord.png usr/share/nyaacord/nyaacord.gif >/dev/null 2>&1 &&
               [ -f "\$tmpd/squashfs-root/usr/bin/nyaacord-updater" ]; then
               extracted=1
            else
               rm -rf "\$tmpd/squashfs-root"
            fi
            ;;
      esac
   fi
   if [ "\$extracted" -eq 0 ]; then
      # type2-runtime accepts one fnmatch pattern per call and a full extract unpacks the entire image.
      if ! (
         cd "\$tmpd" || exit 1
         for rel in usr/lib/nyaacord/version usr/lib/nyaacord/channel usr/bin/nyaacord-updater nyaacord.png usr/share/nyaacord/nyaacord.gif; do
            env -u LD_PRELOAD -u APPIMAGE -u APPDIR -u OWD -u ARGV0 -u APPIMAGE_EXTRACT_AND_RUN "\$managed" --appimage-extract "\$rel" >/dev/null 2>&1 ||
               case "\$rel" in *.png|*.gif) ;; *) exit 1 ;; esac
         done
      ); then
         rm -rf "\$tmpd"
         echo "Could not verify the managed AppImage channel" >&2
         return 1
      fi
   fi
   v=
   if [ -f "\$tmpd/squashfs-root/usr/lib/nyaacord/version" ]; then
      v=\$(tr -d '\r\n' < "\$tmpd/squashfs-root/usr/lib/nyaacord/version" | sed 's/^[[:space:]]*//;s/[[:space:]]*\$//;s/^[vV]//')
   fi
   if ! check_managed_channel "\$tmpd/squashfs-root/usr/lib/nyaacord"; then
      rm -rf "\$tmpd"
      return 1
   fi
   if [ -n "\$v" ]; then
      vtmp=\$(mktemp "\$home/version.XXXXXX")
      if printf '%s\n' "\$v" > "\$vtmp" && chmod 0644 "\$vtmp" && mv -fT "\$vtmp" "\$home/version"; then
         synced_version=1
      else
         rm -f "\$vtmp"
      fi
   fi
   if [ -f "\$tmpd/squashfs-root/usr/bin/nyaacord-updater" ] && [ -s "\$tmpd/squashfs-root/usr/bin/nyaacord-updater" ]; then
      utmp=\$(mktemp "\$home/nyaacord-updater.XXXXXX")
      if cp "\$tmpd/squashfs-root/usr/bin/nyaacord-updater" "\$utmp" && chmod +x "\$utmp" && mv -fT "\$utmp" "\$updater"; then
         synced_updater=1
      else
         rm -f "\$utmp"
      fi
   fi
   if [ -s "\$tmpd/squashfs-root/nyaacord.png" ]; then
      itmp=\$(mktemp "\$home/nyaacord.png.XXXXXX")
      if cp "\$tmpd/squashfs-root/nyaacord.png" "\$itmp" && chmod 0644 "\$itmp" && mv -fT "\$itmp" "\$home/nyaacord.png"; then
         :
      else
         rm -f "\$itmp"
      fi
   fi
   if [ -s "\$tmpd/squashfs-root/usr/share/nyaacord/nyaacord.gif" ]; then
      gtmp=\$(mktemp "\$home/nyaacord.gif.XXXXXX")
      if cp "\$tmpd/squashfs-root/usr/share/nyaacord/nyaacord.gif" "\$gtmp" && chmod 0644 "\$gtmp" && mv -fT "\$gtmp" "\$home/nyaacord.gif"; then
         :
      else
         rm -f "\$gtmp"
      fi
   fi
   if [ "\$synced_version" = 1 ] && [ "\$synced_updater" = 1 ] &&
      [ "\$signature" = "\$(stat -Lc '%d:%i:%s:%y' "\$managed")" ]; then
      stamp=\$(mktemp "\$home/.managed-image.XXXXXX")
      printf '%s\n' "\$signature" > "\$stamp" && mv -fT "\$stamp" "\$home/.managed-image" || rm -f "\$stamp"
   fi
   rm -rf "\$tmpd"
}

acquire_update_lock() {
   lock_file="\$home/.update.lock"
   lock_dir="\$home/.update.lock.d"
   if command -v flock >/dev/null 2>&1; then
      exec 9>>"\$lock_file"
      if [ "\${1:-}" = background ]; then flock -n 9; else flock 9; fi
      return
   fi
   i=0
   while ! mkdir "\$lock_dir" 2>/dev/null; do
      old_pid=\$(cat "\$lock_dir/pid" 2>/dev/null || true)
      now=\$(date +%s 2>/dev/null || printf 0)
      mtime=\$(stat -c '%Y' "\$lock_dir" 2>/dev/null || printf 0)
      age=\$((now - mtime))
      stale=0
      case "\$old_pid" in
         ''|*[!0-9]*)
            [ "\$mtime" -gt 0 ] && [ "\$age" -gt 60 ] && stale=1
            ;;
         *)
            if ! kill -0 "\$old_pid" 2>/dev/null; then
               stale=1
            fi
            ;;
      esac
      i=\$((i + 1))
      if [ "\$stale" -eq 1 ]; then
         cur_pid=\$(cat "\$lock_dir/pid" 2>/dev/null || true)
         if [ "\$cur_pid" = "\$old_pid" ]; then
            stale_dir="\$lock_dir.stale.\$\$"
            rm -rf "\$stale_dir" 2>/dev/null || true
            if mv "\$lock_dir" "\$stale_dir" 2>/dev/null; then
               rm -rf "\$stale_dir" 2>/dev/null || true
               [ "\$i" -lt 60 ] && continue
            fi
         fi
      fi
      [ "\${1:-}" != background ] || return 1
      if [ "\$i" -ge 60 ]; then
         echo "Another NyaaCord update is already in progress." >&2
         return 1
      fi
      sleep 0.5
   done
   printf '%s\n' "\$\$" > "\$lock_dir/pid" 2>/dev/null || true
   trap 'rm -rf "\$lock_dir"' EXIT
   trap 'exit 130' INT
   trap 'exit 143' TERM
}

has_updater() {
   [ -f "\$updater" ] && [ -s "\$updater" ] && [ -x "\$updater" ]
}

extract_for_rollback() (
   image=\$1
   dest=\$2
   mkdir "\$dest" && cd "\$dest" || exit 1
   if [ ! -x "\$image" ]; then
      # Probe a copy so a rejected backup keeps its permissions.
      cp "\$image" probe.AppImage && chmod 0700 probe.AppImage || exit 1
      image=./probe.AppImage
   fi
   extract_metadata() {
      env -u LD_PRELOAD -u APPIMAGE -u APPDIR -u OWD -u ARGV0 -u APPIMAGE_EXTRACT_AND_RUN "\$image" --appimage-extract "\$1" >/dev/null 2>&1
   }
   if ! extract_metadata usr/lib/nyaacord/channel; then
      # A working runtime with an unreadable channel is not a recovery candidate.
      [ "\$3" = current ] || exit 1
      [ ! -e squashfs-root ] || exit 1
      extract_metadata usr/lib/nyaacord/version && exit 1
      extract_metadata usr/bin/nyaacord-updater && exit 1
      [ ! -e squashfs-root ] || exit 1
      exit 2
   fi
   if [ "\$3" = backup ] || [ ! -e squashfs-root/usr/lib/nyaacord/channel ]; then
      extract_metadata usr/lib/nyaacord/version && extract_metadata usr/bin/nyaacord-updater || exit 1
   fi
)

backup_differs() {
   [ -f "\$managed.previous" ] && [ ! -L "\$managed.previous" ] || return 1
   different=0
   cmp -s "\$managed" "\$managed.previous" || different=\$?
   [ "\$different" -eq 1 ]
}

rollback_managed() (
   tmpd=\$(mktemp -d "\$home/.rollback.XXXXXX") || exit 1
   trap 'rm -rf "\$tmpd"' EXIT
   damaged=0
   if [ -L "\$managed" ] || { [ -e "\$managed" ] && [ ! -f "\$managed" ]; }; then
      echo "Rollback requires a regular managed AppImage." >&2
      exit 1
   fi
   if is_type2_appimage "\$managed"; then
      if extract_for_rollback "\$managed" "\$tmpd/current" current; then
         check_managed_channel "\$tmpd/current/squashfs-root/usr/lib/nyaacord" || exit 1
      elif [ "\$?" -eq 2 ]; then
         damaged=1
      else
         echo "Could not verify the managed AppImage channel." >&2
         exit 1
      fi
   elif [ -f "\$managed" ]; then
      damaged=1
   fi
   previous="\$managed.previous"
   if [ -L "\$previous" ] || ! is_type2_appimage "\$previous"; then
      echo "No valid NyaaCord rollback image." >&2
      exit 1
   fi
   helper=usr/bin/nyaacord-updater
   extract_for_rollback "\$previous" "\$tmpd/backup" backup || exit 1
   meta="\$tmpd/backup/squashfs-root/usr/lib/nyaacord"
   path="\$tmpd/backup/squashfs-root/\$helper"
   if [ ! -s "\$meta/version" ] || [ ! -s "\$path" ] || ! stable_package "\$meta"; then
      echo "Rollback requires a complete Stable NyaaCord backup." >&2
      exit 1
   fi
   if [ "\$damaged" -eq 1 ]; then
      # Only an explicit rollback may displace an unidentified image.
      [ -z "\${NYAACORD_ROLLBACK_IF_CURRENT:-}" ] || exit 1
      saved=\$(mktemp "\$managed.damaged.XXXXXX") || exit 1
      cp -p "\$managed" "\$saved" || { rm -f "\$saved"; exit 1; }
      echo "Kept the damaged image at \$saved" >&2
   fi
   if ! has_updater; then
      # A broken current image may be unable to restore its own helper.
      chmod +x "\$path" || exit 1
      updater=\$path
   fi
   "\$updater" rollback --target "\$managed" "\$@"
)

managed_helpers_current() {
   has_updater &&
      [ -s "\$home/version" ] && [ -f "\$home/.managed-image" ] &&
      [ "\$(cat "\$home/.managed-image")" = "\$(stat -Lc '%d:%i:%s:%y' "\$managed")" ]
}

usage() {
   cat <<'USAGE'
Usage: NyaaCord [options] [-- Discord arguments]

Options:
  --check-update        Check GitHub Releases for a newer NyaaCord version
  --update              Download and install the latest NyaaCord AppImage
  --rollback            Restore the previous NyaaCord AppImage backup
  --no-runtime          Launch with only the access gate opened
  --version             Print installed NyaaCord version
  --help                Show this help message
USAGE
}

case "\${1:-}" in
   --background-update)
      trap '' HUP
      acquire_update_lock background || exit 0
      if [ -x "\$managed" ] && ! managed_helpers_current; then sync_from_managed 9>&-; fi
      before_ver=\$(current_version 9>&-)
      env -u LD_PRELOAD "\$updater" update --current "\$before_ver" --target "\$managed" --timeout 5 --quiet 9>&- || exit 0
      if [ -x "\$managed" ] && ! managed_helpers_current; then sync_from_managed 9>&-; fi
      exit 0
      ;;
   --version|--help|-h|--rollback) ;;
   *)
      if [ -x "\$managed" ] && ! managed_helpers_current; then
         ( acquire_update_lock && { managed_helpers_current || sync_from_managed 9>&-; } )
      fi
      ;;
esac

case "\${1:-}" in
   --version)
      cur_ver=\$(current_version)
      printf 'NyaaCord %s\n' "\$cur_ver"
      exit 0
      ;;
   --help|-h)
      usage
      exit 0
      ;;
   --check-update)
      shift
      if ! has_updater; then
         echo "nyaacord-updater is missing at \$updater" >&2
         exit 1
      fi
      cur_ver=\$(current_version)
      exec "\$updater" check --current "\$cur_ver" "\$@"
      ;;
   --update)
      shift
      if ! has_updater; then
         echo "nyaacord-updater is missing at \$updater" >&2
         exit 1
      fi
      acquire_update_lock
      cur_ver=\$(current_version 9>&-)
      set +e
      "\$updater" update --current "\$cur_ver" --target "\$managed" "\$@" 9>&-
      rc=\$?
      set -e
      if [ "\$rc" -eq 0 ]; then
         sync_from_managed 9>&-
      fi
      exit "\$rc"
      ;;
   --rollback)
      shift
      acquire_update_lock
      set +e
      rollback_managed "\$@" 9>&-
      rc=\$?
      set -e
      if [ "\$rc" -eq 0 ]; then
         sync_from_managed 9>&-
      fi
      exit "\$rc"
      ;;
esac

while [ "\${1:-}" = "--no-runtime" ] || [ "\${1:-}" = "--gate-only" ]; do
   export SUNBIRD_GATE_ONLY=1
   shift
done
if [ "\${1:-}" = "--" ]; then
   shift
fi

if [ "\${NYAACORD_NO_AUTO_UPDATE:-0}" != "1" ] && has_updater; then
   "\$home/sunbird" --background-update </dev/null >/dev/null 2>&1 &
fi

if [ -x "\$managed" ]; then
   if [ -f "\$managed.previous" ]; then
      m_id=\$(stat -Lc '%d:%i' "\$managed" 2>/dev/null || true)
      p_id=\$(stat -Lc '%d:%i' "\$managed.previous" 2>/dev/null || true)
      if [ -n "\$m_id" ] && [ "\$m_id" != "\$p_id" ]; then
         before_sig=\$(stat -Lc '%d:%i:%Y' "\$managed" 2>/dev/null || true)
         start_ts=\$(date +%s)
         set +e
         NYAACORD_AUTO_UPDATE=0 "\$managed" "\$@"
         rc=\$?
         set -e
         end_ts=\$(date +%s)
         elapsed=\$((end_ts - start_ts))
         after_sig=\$(stat -Lc '%d:%i:%Y' "\$managed" 2>/dev/null || true)
         if [ "\$rc" -ne 0 ] && [ "\$elapsed" -le 4 ] && [ "\$after_sig" = "\$before_sig" ]; then
            if ( acquire_update_lock &&
               [ "\$(stat -Lc '%d:%i:%Y' "\$managed" 2>/dev/null)" = "\$before_sig" ] &&
               backup_differs &&
               NYAACORD_ROLLBACK_IF_CURRENT="\$before_sig" rollback_managed 9>&- &&
               sync_from_managed 9>&- ); then
               if command -v notify-send >/dev/null 2>&1; then
                  if [ -f "\$home/nyaacord.png" ]; then
                     notify-send --app-name=NyaaCord --hint=string:desktop-entry:com.discord.libdiscord -i "\$home/nyaacord.png" "NyaaCord" "Update failed to start. Rolled back to previous version." || true
                  else
                     notify-send --app-name=NyaaCord --hint=string:desktop-entry:com.discord.libdiscord "NyaaCord" "Update failed to start. Rolled back to previous version." || true
                  fi
               fi
               exec env NYAACORD_AUTO_UPDATE=0 "\$managed" "\$@"
            fi
         fi
         exit "\$rc"
      fi
   fi
   exec env NYAACORD_AUTO_UPDATE=0 "\$managed" "\$@"
fi

if [ -z "\$discord" ] || [ ! -x "\$discord" ]; then
   echo "No managed NyaaCord AppImage and no Discord Phoenix client found." >&2
   exit 1
fi
if [ ! -r "\$home/libphoenix.so" ]; then
   echo "Cannot read the NyaaCord loader at \$home/libphoenix.so" >&2
   exit 1
fi

norm_dir() {
   d=\$1
   resolved=\$(readlink -m "\$d" 2>/dev/null || printf '%s' "\$d")
   while [ "\${resolved%/}" != "\$resolved" ] && [ "\$resolved" != "/" ]; do
      resolved=\${resolved%/}
   done
   printf '%s' "\$resolved"
}

resolve_data_dir() {
   if [ -n "\$1" ]; then
      norm_dir "\$1"
   elif [ -n "\$2" ]; then
      norm_dir "\$2/discord-phoenix"
   elif [ -n "\$3" ]; then
      norm_dir "\$3/.local/share/discord-phoenix"
   else
      printf ''
   fi
}

my_uid=\$(id -u)
cur_data_dir=\$(resolve_data_dir "\${LIBDISCORD_DATA_DIR:-}" "\${XDG_DATA_HOME:-}" "\${HOME:-}")
pids=
patched=
if [ -n "\$cur_data_dir" ]; then
   cand_pids=\$( (env -u QUOTING_STYLE -u TIME_STYLE LC_ALL=C ls -ln /proc/[0-9]*/exe 2>/dev/null || true) | awk -v uid="\$my_uid" -v self="\$\$" '
      \$3 == uid {
         i = index(\$0, " /proc/")
         if (!i) next
         rest = substr(\$0, i + 7)
         sep = index(rest, "/exe -> ")
         if (!sep) next
         pid = substr(rest, 1, sep - 1)
         if (pid == self || pid !~ /^[0-9]+\$/) next
         target = substr(rest, sep + 8)
         if (target ~ /\/discord-phoenix( \(deleted\))?\$/) print pid
      }
   ' )
   for pid in \$cand_pids; do
      p="/proc/\$pid"
      [ -d "\$p" ] || continue
      p_uid=\$(stat -c '%u' "\$p" 2>/dev/null || true)
      [ "\$p_uid" = "\$my_uid" ] || continue
      p_env=\$(tr '\0' '\n' < "\$p/environ" 2>/dev/null || true)
      [ -n "\$p_env" ] || continue
      p_lib=\$(printf '%s\n' "\$p_env" | sed -n 's/^LIBDISCORD_DATA_DIR=//p' | head -n 1)
      p_xdg=\$(printf '%s\n' "\$p_env" | sed -n 's/^XDG_DATA_HOME=//p' | head -n 1)
      p_home=\$(printf '%s\n' "\$p_env" | sed -n 's/^HOME=//p' | head -n 1)
      p_data_dir=\$(resolve_data_dir "\$p_lib" "\$p_xdg" "\$p_home")
      [ "\$p_data_dir" = "\$cur_data_dir" ] || continue
      pids="\$pids \$pid"
      if grep -q libphoenix "\$p/maps" 2>/dev/null; then
         patched=1
      fi
   done
fi

if [ -n "\$pids" ] && [ -z "\$patched" ]; then
   kill \$pids 2>/dev/null || true
   i=0
   while [ "\$i" -lt 10 ]; do
      alive=
      for pid in \$pids; do
         if kill -0 "\$pid" 2>/dev/null; then
            alive=1
         fi
      done
      if [ -z "\$alive" ]; then
         break
      fi
      sleep 0.5
      i=\$((i + 1))
   done
fi

exec env LD_PRELOAD="\$home/libphoenix.so\${LD_PRELOAD:+:\$LD_PRELOAD}" "\$discord" "\$@"
EOF
chmod +x "$launcher_tmp"
mv -f "$launcher_tmp" "$stage/sunbird"

exec_args=
[ -n "$no_runtime" ] && exec_args=" --no-runtime"
# Omit X-Discord-AppImage=true so Phoenix preserves this launcher entry.
entry_tmp=$(mktemp "$data/applications/com.discord.libdiscord.desktop.XXXXXX")
cat > "$entry_tmp" <<EOF
[Desktop Entry]
Type=Application
Name=NyaaCord
GenericName=Internet Messenger
Comment=NyaaCord for Discord Phoenix
Exec="$home/sunbird"$exec_args %U
Icon=$icon
StartupWMClass=com.discord.libdiscord
StartupNotify=true
Terminal=false
Categories=Network;InstantMessaging;
MimeType=x-scheme-handler/discord;
X-NyaaCord-Managed=true
EOF
chmod 0644 "$entry_tmp"
# The launcher takes its update lock before the updater locks the directory.
if command -v flock >/dev/null 2>&1; then
   exec 9>>"$home/.update.lock"
   flock 9
else
   mkdir "$home/.update.lock.d" || { echo "Another update is in progress." >&2; exit 1; }
   install_lock_dir=$home/.update.lock.d
   printf '%s\n' "$$" > "$install_lock_dir/pid"
fi
exec 8<"$home"
if command -v flock >/dev/null 2>&1; then
   flock 8
elif command -v python3 >/dev/null 2>&1; then
   python3 -c 'import fcntl; fcntl.flock(8, fcntl.LOCK_EX)'
else
   echo "The installer needs flock or python3 to lock the install directory." >&2
   exit 1
fi

live_image=$home/NyaaCord-x86_64.AppImage
if [ "$mode" = local_loader ]; then
   publish_file "" "$live_image"
   publish_file "" "$live_image.previous"
else
   old_image=$live_image
   [ -f "$old_image" ] || old_image=$legacy_appimage
   different=0
   if [ -f "$old_image" ]; then
      cmp -s "$old_image" "$managed_appimage" || different=$?
      [ "$different" -le 1 ] || { echo "Could not compare the installed AppImage" >&2; exit 1; }
   fi
   if [ "$different" -eq 1 ] && stable_backup "$old_image"; then
      ln -L "$old_image" "$managed_appimage.previous" 2>/dev/null || cp -p "$old_image" "$managed_appimage.previous"
      publish_file "$managed_appimage.previous" "$live_image.previous"
   elif [ ! -e "$live_image.previous" ] && stable_backup "$legacy_appimage.previous"; then
      cp -p "$legacy_appimage.previous" "$managed_appimage.previous"
      publish_file "$managed_appimage.previous" "$live_image.previous"
   fi
   publish_file "$managed_appimage" "$live_image"
   publish_file "" "$home/libphoenix.so"
   publish_file "" "$home/libplm.plugins.so"
fi
for name in libphoenix.so libplm.plugins.so nyaacord-updater version nyaacord.png nyaacord.gif sunbird; do
   if [ -f "$stage/$name" ]; then
      publish_file "$stage/$name" "$home/$name"
   fi
done
publish_file "$entry_tmp" "$entry"
# On case-folded filesystems both paths can refer to the new installation.
for suffix in '' .previous; do
   if [ ! "$legacy_appimage$suffix" -ef "$live_image$suffix" ]; then
      publish_file "" "$legacy_appimage$suffix"
   fi
done
changed=
exec 8<&- 9>&-
if [ -n "$install_lock_dir" ]; then
   rm -rf "$install_lock_dir"
   install_lock_dir=
fi
for obsolete in "$home"/sunbird.png "$home"/sunbird-*.png "$legacy_entry"; do
   if [ -f "$obsolete" ] || [ -L "$obsolete" ]; then
      rm -f "$obsolete" || echo "Could not remove obsolete file $obsolete" >&2
   fi
done
refresh_desktop_cache "$data/applications"

echo "NyaaCord is installed. Open \"NyaaCord\" from your app menu."
