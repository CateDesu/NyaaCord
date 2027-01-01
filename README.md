# NyaaCord

Linux & Windows · [Downloads](https://github.com/CateDesu/NyaaCord/releases) · [Discord](https://discord.com/invite/TQJrbZcgKF)

<img src="assets/nyaacord.gif" alt="NyaaCord icon" width="96">

Modified Discord Phoenix for Linux and Windows.

Set `NYAACORD_TRAY=1` if you want the extra NyaaCord tray menu.

## Download

- Latest Linux AppImage: [NyaaCord-x86_64.AppImage](https://github.com/CateDesu/NyaaCord/releases/latest/download/NyaaCord-x86_64.AppImage)
- Latest Windows executable: [NyaaCord-x86_64.exe](https://github.com/CateDesu/NyaaCord/releases/latest/download/NyaaCord-x86_64.exe)
- [Latest published release](https://github.com/CateDesu/NyaaCord/releases/latest)
- Checksums: [SHA256SUMS.txt](https://github.com/CateDesu/NyaaCord/releases/latest/download/SHA256SUMS.txt)

On Linux, make the AppImage executable and run it:

```sh
chmod +x NyaaCord-x86_64.AppImage
./NyaaCord-x86_64.AppImage
```

On Windows, download and run `NyaaCord-x86_64.exe`. It extracts itself and Discord Phoenix into `%LOCALAPPDATA%\NyaaCord`, creates Start Menu and Desktop shortcuts, and keeps your Discord logins and settings in `%LOCALAPPDATA%\DiscordPhoenix`.

## What each package includes

**Linux AppImage (`NyaaCord-x86_64.AppImage`)**

- Discord Phoenix Linux x86-64 stable 2.0.102204
- NyaaCord launcher and whole-AppImage updater: `AppRun` and `nyaacord-updater`
- NyaaCord native runtime `libphoenix.so` with native plugin settings and one tray by default
- 17 bundled desktop plugins: `clear-urls`, `dearrow`, `fakenitro`, `favorite-media`, `fix-embeds`, `global-badges`, `message-latency`, `message-logger`, `no-gift-button`, `no-profile-themes`, `no-quest-ads`, `no-reply-mention`, `silent-typing`, `spoiler-mode`, `text-replace`, `translate`, `view-raw`

**Windows executable (`NyaaCord-x86_64.exe`)**

- Discord Phoenix Windows x86-64 stable 2.0.102170
- Self-contained launcher, updater, and app icon in one static-CRT executable
- NyaaCord native runtime `phoenix.dll` with native plugin settings and one tray by default
- Same 17 bundled desktop plugins (`libplm.plugins.so`)

Bundled and newly installed plugins start off. Turn them on in **Settings → NyaaCord → Plugins**. Updates remember your choices. If you upgrade from 0.2.17 or earlier, turn on any plugins that previously ran by default. Older versions did not save those as enabled.

The desktop packages use the same 17 TypeScript plugins in `plugins/*/src/index.ts`. Each plugin declares the permissions it needs in its banner. See the [desktop plugin API](https://github.com/sunbird-tools/sunbird/blob/7d8e234aef672aebeb762bd130f5050b68880f87/crates/runtime/phoenix.d.ts).

No Quest Ads hides the collapsed and expanded Quest bar above the voice controls. The Quests page stays available. Disable the plugin in **Settings → NyaaCord → Plugins** to see active Quest progress in the sidebar again.

Silent Typing hides your local typing dots and blocks outgoing typing requests. The request filter stays active if the local hook is unavailable.

Favorite Media adds Discord’s favorite star to still images, inline videos and video posters. Turn it off in **Settings → NyaaCord → Plugins** to keep Discord’s default stars.

To uninstall a Sunbird plugin you added, open **Settings → NyaaCord → Plugins**, select **Remove** on its card and confirm. You can leave it enabled. If you replaced a bundled plugin, removing your copy restores the bundled version.

## Installing desktop plugins

In **Settings → NyaaCord → Plugins**, select the folder icon labeled **Open Plugins Folder** on Linux or Windows. Copy a bundled Sunbird `.js` file with its permission banner or a compatible `.wasm` component there and restart NyaaCord. Build TypeScript first. The toolbar also offers **Install from File** and **Install from URL**.

The default folders are `~/.local/share/discord-phoenix/sunbird/plugins` on Linux and `%LOCALAPPDATA%\DiscordPhoenix\sunbird\plugins` on Windows. **Open Plugins Folder** follows the active profile, including `PHOENIX_HOME`.

## Updates

NyaaCord disables the Phoenix build expiration timer, warning banner and expired build screen. Update checks still work as usual.

Installed Stable launchers on Linux and Windows check `CateDesu/NyaaCord` GitHub Releases automatically on startup, while the standalone Stable AppImage checks on startup when `NYAACORD_AUTO_UPDATE=1` is set. Both platforms support manual updates in **Settings → NyaaCord → Updater** and on the command line.

```sh
./NyaaCord-x86_64.AppImage --check-update
./NyaaCord-x86_64.AppImage --update
./NyaaCord-x86_64.AppImage --rollback
```

Updates replace the entire Linux AppImage or Windows executable, including the client, bundled launcher, runtime, and bundled plugins. Updating the AppImage leaves the separately installed Linux wrapper unchanged. Your Discord data, NyaaCord settings, and installed plugins stay untouched. Before replacing the package, the updater saves a `.previous` backup on both platforms. The installed Linux wrapper also rolls back automatically if a new version exits early with an error after startup. Older superseded GitHub Releases are automatically pruned when a new stable release is published while keeping their git tags.

If you already use the Stable Linux wrapper, rerun the installer once from the current checkout **while your installed AppImage still works** to add recovery for damaged images.

```sh
./scripts/nyaacord-linux.sh "${XDG_DATA_HOME:-$HOME/.local/share}/sunbird/NyaaCord-x86_64.AppImage"
```

If the AppImage later becomes too damaged to read its metadata, run `"${XDG_DATA_HOME:-$HOME/.local/share}/sunbird/sunbird" --rollback`. The updated wrapper keeps the damaged file as `NyaaCord-x86_64.AppImage.damaged.*` and restores a verified Stable `.previous` backup.

<details>
<summary>Build and install from source</summary>

Run the package scripts from the checkout. They download the pinned Discord stable packages and verify Discord’s SHA256 values. Standard builds scan each pinned client for both expiry checks and stop if either is missing.

For local testing, pass `--canary` to either package script to build with Discord Phoenix Canary 2.0.102281. The default version gains `+canary` and the packages and checksums go to `dist/canary/`.

Linux Canary runs directly as a portable AppImage. Restart uses that same image. If you move or replace it, launch it again manually. The managed installer and rollback accept only Stable images. Canary has no automatic updates, manual update checks or rollback, even with a custom version. Run a different Canary AppImage to change versions. Use a disposable profile on Linux, where both builds use the same NyaaCord plugin folder by default.

Windows Canary uses its own shortcuts and installs in `%LOCALAPPDATA%\NyaaCord Canary`. Its Discord data and plugins stay in `%LOCALAPPDATA%\NyaaCord Canary Data`, even after `--uninstall`. Canary requires the bundled client and runtime. Leave `NYAACORD_DISCORD_EXE` unset. Automatic updates, manual update checks and rollback are disabled on Windows Canary. Run the desired Canary package with `--install-only` to change versions.

The pinned runtime cannot render NyaaCord's native settings or dialogs on this Canary build. Some plugin features are also unavailable.

Desktop builds use [upstream runtime 7d8e234a](https://github.com/sunbird-tools/sunbird/tree/7d8e234aef672aebeb762bd130f5050b68880f87) under [EUPL 1.2](https://github.com/sunbird-tools/sunbird/blob/7d8e234aef672aebeb762bd130f5050b68880f87/LICENSE). `scripts/desktop.py` applies `scripts/desktop.patch` to that revision and adds the local updater. The older runtime in `crates/` still serves legacy builds. Use the package scripts to build the desktop runtime.

The desktop patch adapts [Phoenix 101989 support from Venix](https://github.com/socram03/venix/commit/2898ae99ef6c9551a378721f2e10d30eb23210f8), [both expiry checks from Sunbird](https://github.com/sunbird-tools/sunbird/commit/220e94fc747a22fed05198b339833e2dec00d930) and [workspace dialog handling from Sunbird](https://github.com/sunbird-tools/sunbird/commit/115f782b0add721d2d93dfa3f1b9820428c7152c).

Use Python 3.11 or newer, Git, patch, curl, Brotli, tar, Node, esbuild, Rust 1.99.0 and SquashFS tools. Windows builds also need cargo-xwin, llvm-rc and the Rust MSVC target.

Build the Linux AppImage from the program root.

```sh
./scripts/build-appimage.sh
```

Output goes to `dist/NyaaCord-x86_64.AppImage` along with `dist/SHA256SUMS.txt`. Pass `--version`, `--out`, `--comp gzip|zstd`, or `--skip-cargo` as needed.

Install the launcher and desktop entry from a local checkout, a built AppImage, or the latest release:

```sh
./scripts/nyaacord-linux.sh
```

Cross-compile the self-contained Windows x86-64 executable from Linux.

```sh
./scripts/build-windows.sh
```

Output goes to `dist/NyaaCord-x86_64.exe` along with `dist/NyaaCord-x86_64.exe.sha256` and `dist/SHA256SUMS.txt`. Run `./scripts/build-windows.sh --no-client` for a thin launcher-only build. `NyaaCord-x86_64.exe` supports `--install-only`, `--check-update`, `--update`, `--rollback`, and `--uninstall`.

Run these checks from the program root.

```sh
node --test plugins/*/src/*.test.mjs
python3 -m unittest discover -s scripts
python3 .github/test_discord_notify.py
python3 .github/test_prune_releases.py
```

Prune older superseded releases manually after verifying `dist/`:

```sh
python3 .github/prune_releases.py --dir dist
```

</details>

## Upstream contributors

- [mantikafasi](https://github.com/mantikafasi)
- [Amaan Qureshi](https://github.com/amaanq)
