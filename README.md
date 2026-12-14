# NyaaCord

Linux & Windows · [Downloads](https://github.com/CateDesu/NyaaCord/releases) · [Discord](https://discord.com/invite/TQJrbZcgKF)

<img src="assets/nyaacord.gif" alt="NyaaCord icon" width="96">

NyaaCord is a community fork of [Sunbird](https://github.com/sunbird-tools/sunbird) for Discord Phoenix on Linux and Windows. Each release packages Discord Phoenix, the NyaaCord native runtime, default desktop plugins, and an updater into a single executable.

Set `SUNBIRD_TRAY=1` if you want the extra NyaaCord tray menu.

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

- Discord Phoenix Linux x86-64 stable 2.0.101321
- NyaaCord launcher and whole-AppImage updater: `AppRun` and `nyaacord-updater`
- NyaaCord native runtime `libphoenix.so` with native plugin settings and one tray by default
- 16 bundled default desktop plugins: `clear-urls`, `dearrow`, `fakenitro`, `favorite-media`, `fix-embeds`, `global-badges`, `message-latency`, `message-logger`, `no-gift-button`, `no-profile-themes`, `no-reply-mention`, `silent-typing`, `spoiler-mode`, `text-replace`, `translate`, `view-raw`

**Windows executable (`NyaaCord-x86_64.exe`)**

- Discord Phoenix Windows x86-64 stable 2.0.101321
- Self-contained launcher, updater, and app icon in one static-CRT executable
- NyaaCord native runtime `phoenix.dll` with native plugin settings and one tray by default
- Same 16 bundled default desktop plugins (`libplm.plugins.so`)

The desktop packages use the same 16 TypeScript plugins in `plugins/*/src/index.ts`. Each plugin declares the permissions it needs in its banner. See the [desktop plugin API](https://github.com/sunbird-tools/sunbird/blob/635b57c973bbc1cc0122b0184b2c209019bac8d2/crates/runtime/phoenix.d.ts).

Silent Typing hides your local typing dots and blocks outgoing typing requests. The request filter stays active if the local hook is unavailable.

Favorite Media adds Discord’s favorite star to still images, inline videos and video posters. Turn it off in **Settings → Sunbird → Plugins** to keep Discord’s default stars.

To uninstall a plugin you added, open **Settings → Sunbird → Plugins**, select **Remove** on its card and confirm. You can leave it enabled. If you replaced a bundled plugin, removing your copy restores the bundled version.

## Updates

Installed Linux and Windows launchers check `CateDesu/NyaaCord` GitHub Releases automatically on startup, while the standalone AppImage checks on startup when `NYAACORD_AUTO_UPDATE=1` is set. Both platforms support manual updates in **Settings → Sunbird → Updater** and on the command line.

```sh
./NyaaCord-x86_64.AppImage --check-update
./NyaaCord-x86_64.AppImage --update
./NyaaCord-x86_64.AppImage --rollback
```

Updates replace the whole package so the client, launcher, runtime, and default plugins always stay on the same version. Your Discord data, NyaaCord settings, and installed plugins stay untouched. Before replacing the package, the updater saves a `.previous` backup on both platforms. The installed Linux launcher also rolls back automatically if a new version exits early with an error after startup. Older superseded GitHub Releases are automatically pruned when a new stable release is published while keeping their git tags.

The native settings tab keeps the **Sunbird** label.

<details>
<summary>Build and install from source</summary>

Run the package scripts from the checkout. They download the pinned Discord stable packages and verify Discord’s SHA256 values. They no longer pick up old installers from Downloads.

Desktop builds use [Sunbird 635b57c9](https://github.com/sunbird-tools/sunbird/tree/635b57c973bbc1cc0122b0184b2c209019bac8d2) under [EUPL 1.2](https://github.com/sunbird-tools/sunbird/blob/635b57c973bbc1cc0122b0184b2c209019bac8d2/LICENSE). `scripts/desktop.py` applies `scripts/desktop.patch` in a temporary directory and includes the local updater. The older runtime in `crates/` still serves legacy builds. Running Cargo on that directory alone will not produce the stable desktop runtime.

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

The installed launcher in `~/.local/share/sunbird/sunbird` checks for updates automatically on startup and supports manual CLI checks:

```sh
~/.local/share/sunbird/sunbird --check-update
~/.local/share/sunbird/sunbird --update
~/.local/share/sunbird/sunbird --rollback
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

See [AGENTS.md](AGENTS.md) for the repository layout and additional build commands.

</details>

## Upstream contributors

- [mantikafasi](https://github.com/mantikafasi)
- [Amaan Qureshi](https://github.com/amaanq)
