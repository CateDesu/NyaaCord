# AGENTS.md

NyaaCord packages Discord Phoenix for x86-64 Linux and Windows.
Read this file before changing code.

## Hard rules

- Credentials. Never log, print or save request headers, session tokens, invoke frames or
  dispatch frames. Filter before writing anything to disk. Delete captures containing tokens.
- Secrets in logs. Plugin settings of `type: "secret"` are scrubbed from every console line by
  `console.rs`. A new credential-bearing setting must use that type.
- Privacy. Screenshots and logs from users show private chats, emails and accounts.
  Never quote them in commits or replies, never commit them, delete them after use.
- Real accounts. Never send account-mutating requests (friend adds, settings PATCHes, guild
  joins) to test something. Test `phoenix.discord` writes against paths that return 404.
  Never inject fake messages into real channels.
- Plugin API lives in Rust. UI ops, patch targets, settings pages, stores and HTTP live in the
  crates and reach plugins through the `phoenix` object. Plugins are thin TypeScript. No JS
  prelude in the runtime.
- Typed boundaries. Plugins get opaque handles (`phoenix.gateway.messageCreate`), not strings
  like `"MESSAGE_CREATE"`. Read lists of events, props and handlers live from the binary. Never
  add a hand-maintained list file.
- Keep build output out of Git. Test the desktop bridge on a real client before pushing.

## Releases

- Publish a new stable GitHub release for every push to `main`, including documentation
  and maintenance changes. The in-app updater checks GitHub Releases.
- Before pushing, bump the workspace version in `Cargo.toml` and `Cargo.lock`. Include
  the version bump in the same commit as the changes. Build and verify both packages below.
- After pushing, tag the pushed commit as `v<version>` and publish it as the latest release
  with release notes, `NyaaCord-x86_64.AppImage`, `NyaaCord-x86_64.exe` and `SHA256SUMS.txt`.
- Verify the published tag, downloads and checksums. Confirm the previous version's
  updater offers the new release before reporting the push complete.

## Layout

- `scripts/desktop.py` downloads and verifies the official stable clients. It prepares a
  pinned Sunbird checkout with `scripts/desktop.patch` and the local updater for release builds.
- `crates/inject` launches Windows builds. `crates/updater` handles release updates.
- `crates/loader`, `crates/runtime`, `crates/runtime-desktop` and `crates/ui-desktop` support
  the legacy desktop development build. Changes there do not patch the pinned release runtime.
- `crates/hook`, `crates/sigs` and `crates/sigscan` hold desktop hooks and diagnostic tools.
- `plugins/*/src/index.ts` contains the bundled plugins. Keep both package lists and the
  Linux installer in sync. Preserve permission banners when bundling.
- `assets/` holds the desktop icons.

## Building and testing

Use the prerequisites and package commands in README.md. Run the following from the program root.

```sh
RUSTUP_TOOLCHAIN=1.99.0 cargo test --locked --workspace
node --test plugins/*/src/*.test.mjs
python3 -m unittest discover -s scripts
python3 -m unittest discover -s .github
```

The Windows development loop uses `scripts/dev.ps1 -Desktop`. Test release builds with
`scripts/build-appimage.sh` and `scripts/build-windows.sh`. Verify the executable versions
and both entries in `dist/SHA256SUMS.txt` before publishing.

## Code style

- Rust is edition 2024, three-space indent, width 100, pinned in `.rustfmt.toml`. Run
  `rustfmt --edition 2024 <files you touched>`. Never run `cargo fmt`, it reformats the whole tree.
- Clippy must stay clean on desktop.
  Never widen the workspace lint list. Scope an `#[expect(lint, reason = "...")]` to the one function that needs it.
- Errors use `flub` in libraries and `misstep` in binaries. Untrusted input, including anything
  read from Phoenix, returns an error and never panics. A panic inside Discord's process kills the
  app.
- Code that finds something in Discord's binaries lives in `crates/sigs` and returns `Found`, so
  `sigscan check` covers it on every new build. Never fall back to an
  offset seen on one build: when it does not decode, leave that feature off.
- Return named enums over nested `Option`s. Use serde structs over raw `serde_json::Value`.
- Comments say why, and only when the reason is not in the code: a host quirk, a measured number,
  a version. No comments that restate the code or narrate history.
- Use short, plain commit and release titles. Omit area prefixes such as `desktop:` and
  `runtime:`. Use the commit body to explain why when useful.
