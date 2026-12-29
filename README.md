<p align="center">
  <img src="assets/gpui-notes-banner.svg" alt="gpui-notes logo" width="600">
</p>

# gpui-notes

A Rust + [GPUI](https://www.gpui.rs/) note-taking app inspired by [Logseq](https://github.com/logseq/logseq). It is not aiming at full Logseq parity — only the parts of logseq I use day-to-day. Uses GPUI for the GUI framework, the same one created for the [Zed](https://github.com/zed-industries/zed) editor.

## Features

- **Daily journals** — the app opens on today's journal, with earlier days beneath it. A day's file is created once you write something in it.
- **Outliner / block-based editing** — every line is a collapsible, nestable bullet block. Click a bullet to zoom in on it.
- **Markdown editing with rendered preview** — blocks render as formatted markdown, and switch to raw markdown while you edit them. Code is highlighted, pasted images are shown, and `calc` code blocks do arithmetic.
- **Bidirectional page links & backlinks** — `[[Page Name]]` links to a page, whose file is created once it has content. Each page lists the blocks that link to it, and they can be edited in place.
- **Search** — a page picker and full-text search over all notes.
- **Slash commands** — type `/` while editing to link today, tomorrow, yesterday or a the next of any weekday or a day picked from a calendar, or to insert the time, a calculator block or a code block, or to make the block a quote or heading.
- **Spell check and auto-correct** while editing.
- **Local-first plain-markdown storage** — notes are saved automatically as plain `.md` files in Logseq's layout, syncable via Git, Dropbox, iCloud, or any other file sync.

Press `?` outside the editor to see the keyboard shortcuts.

Logseq's `#tags` are plain text here: use `[[Page]]` links instead. Its `key:: value` properties are kept in the file but have no effect.

Not currently planned (may be revisited later): graph view, query blocks, task states, flashcards, PDF annotation, whiteboards, and a plugin ecosystem.

## Installing

Install or upgrade with either command (`--git` is required because gpui-notes isn't published to crates.io):

```sh
# Prebuilt binary via cargo-binstall (https://github.com/cargo-bins/cargo-binstall).
# Covers aarch64-apple-darwin, x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu
# and x86_64-pc-windows-msvc; other targets fall back to building from source.
cargo binstall --git https://github.com/natemcintosh/gpui-notes gpui-notes

# Or build from source with plain cargo. Slow the first time, and needs the
# platform setup below. Add `--tag v<version>` to pin a release instead of main.
cargo install --locked --git https://github.com/natemcintosh/gpui-notes gpui-notes
```

Upgrading replaces only the binary. Your notes and settings are kept, because neither is stored next to the binary.

### Linux requirements

The Linux binaries need:

- **A Wayland session.** Only GPUI's Wayland backend is compiled in by default, and under X11 the app starts with no window and no error message. For X11, use the `x11` build (see below).
- **glibc 2.39 or newer** (Ubuntu 24.04, Fedora 40, Debian 13 or later), because the binaries are built on Ubuntu 24.04. Older systems fail at launch with `GLIBC_2.39 not found`; build from source there instead.
- **A Vulkan driver** (`libvulkan.so.1` plus Mesa's or your GPU vendor's driver), or EGL as a fallback. These are loaded at runtime, so `ldd` won't list them.
- **`libxkbcommon` and `libwayland-client`**, which any Wayland desktop already has.

Fonts are read straight from the system font directories, so the fontconfig library isn't needed at runtime.

#### X11 (opt-in)

X11 support is behind the `x11` Cargo feature. `cargo binstall` always installs the default Wayland-only build, so either download the x11 build from the [releases page](https://github.com/natemcintosh/gpui-notes/releases) (`gpui-notes-<target>-x11-v<version>.tar.gz`, for `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`) and put the `gpui-notes` binary on your `PATH`, or build from source:

```sh
cargo install --locked --features x11 --git https://github.com/natemcintosh/gpui-notes gpui-notes
```

That build includes both backends and picks one at startup: Wayland if `WAYLAND_DISPLAY` is set, otherwise X11 through `DISPLAY`. It also changes the requirements above:

- **`libxcb` and `libxkbcommon-x11` are required in every session, Wayland included.** The binary links them directly, so without them it won't start at all (`error while loading shared libraries`). Most desktops already have them.
- **Building needs their development packages:** `libxcb1-dev` and `libxkbcommon-x11-dev` on Debian/Ubuntu, `libxcb-devel` and `libxkbcommon-x11-devel` on Fedora.

X11 is community-supported. CI builds the `x11` feature and runs the tests with it, but the tests are headless and never open an X11 window, and the maintainer runs Wayland, so X11-specific bugs (input methods, clipboard, scaling) may go unnoticed.

## Notes storage and settings

Pages are stored as plain `.md` files in a notes root directory. The app picks the first of these that applies:

1. the `GPUI_NOTES_ROOT` environment variable (must be an absolute path);
2. `notes_root` in `config.toml` (absolute, or starting with `~/`), read by release builds only, so a bare `cargo run` during development never touches your real graph;
3. `gpui-notes` in the per-user data directory (`~/.local/share/gpui-notes` on Linux, `~/Library/Application Support/gpui-notes` on macOS, `%APPDATA%\gpui-notes` on Windows), created empty on first run.

To point an installed copy at your Logseq graph, create `config.toml`:

```toml
# ~/.config/gpui-notes/config.toml   (%APPDATA%\gpui-notes\config.toml on Windows)
notes_root = "~/logseq"
```

The same directory also holds `dictionary.txt`, the words added with "Add to dictionary".

### Using Logseq or file sync alongside

The app picks up notes that were changed, added or removed outside it whenever you switch back to its window. If a page was changed both outside and here, the app's version is saved and the outside one is kept beside it, as `<name> (conflict <date and time>)`.

### Auto-correct

Auto-correct does nothing until you add rules. Each rule replaces a typo once you finish the word (type a space, punctuation or Enter after it). Matching is case-sensitive, and code, links and URLs are left alone. Add rules under `[autocorrect]` in `config.toml`, one `typo = "replacement"` per line (quote keys that contain symbols):

```toml
[autocorrect]
teh = "the"
adn = "and"
"->" = "→"
```

Or edit them in the app: press `ctrl-,` (`cmd-,` on macOS) or click **auto-correct** in the header. Type the typo, press Tab, type the replacement and press Enter. Click a rule to change it, or `×` to remove it. The app saves each change to `config.toml` and keeps your comments and other settings. It reads the file only at startup, so restart it after editing the file by hand. As with `notes_root`, only release builds read and save the rules.

## Releasing

`just release patch` (or `minor`, `major`) bumps the version in `Cargo.toml` (e.g. 0.2.1 => 0.2.2), commits, tags `v0.2.2` and pushes. Pushing the tag runs `.github/workflows/release.yml`, which creates the GitHub release and uploads one `gpui-notes-<target>-v<version>.tar.gz` (`.zip` on Windows) per target (plus a `.sha256`). Those names are what `[package.metadata.binstall]` in `Cargo.toml` expects, so change both together.

## macOS setup

Building on macOS requires the **full Xcode** plus the **Metal Toolchain** — the Command Line Tools alone are not enough. `gpui_platform_apple` invokes `xcrun metal` at build time to compile its shaders, and that compiler ships only inside Xcode.app, with the Metal Toolchain as an on-demand component.

One-time setup:

```sh
# 1. Install Xcode from the App Store, then:
sudo xcode-select -s /Applications/Xcode.app/Contents/Developer
sudo xcodebuild -license accept
sudo xcodebuild -runFirstLaunch
xcodebuild -downloadComponent MetalToolchain
```

Verify with `xcrun metal --version` — you should see `Apple metal version ...`. If you instead see `unable to find utility "metal"` or `missing Metal Toolchain`, one of the steps above hasn't completed.

## Windows setup

Build natively with the MSVC Rust toolchain (`stable-x86_64-pc-windows-msvc`). You need the Visual Studio Build Tools ("Desktop development with C++") and a Windows 10/11 SDK: `gpui_renderer_d3d11` compiles its HLSL shaders with the SDK's `fxc.exe` at build time (override its location with `GPUI_FXC_PATH`). WSL is not recommended: WSLg has no hardware Vulkan driver, so GPUI falls back to slower rendering paths.

## GPUI dependency

We depend on the `gpui` and `gpui_platform` crates from crates.io. They're developed in [`zed-industries/gpui`](https://github.com/zed-industries/gpui), which records each release's API changes in [`RELEASE_NOTES.md`](https://github.com/zed-industries/gpui/blob/main/RELEASE_NOTES.md). GPUI is pre-1.0, so a minor release (0.3 → 0.4) can break the API, and it makes no MSRV promise: it tracks the latest stable Rust.

Rules of the road:

- Both crates must be on the same version. GPUI's crates require each other's exact version (`=0.3.0`), so mismatched versions fail to resolve.
- `gpui_platform` is declared per-target so each OS gets the right backend features: `runtime_shaders` + `font-kit` on macOS, `wayland` on Linux/FreeBSD (plus `x11` through this crate's opt-in `x11` feature), none on Windows. The `font-kit` feature is **required on macOS** — without it `gpui_platform_macos` falls back to a `NoopTextSystem` and text shapes but never paints (cursor still renders, so it looks like a styling bug).
- To bump: read the release notes' **Breaking changes**, set the new version on every `gpui` and `gpui_platform` entry in `Cargo.toml` (including the `gpui` dev-dependency), then run `cargo check` to update `Cargo.lock` and find API breakage. [`crates/gpui/examples/`](https://github.com/zed-industries/gpui/tree/main/crates/gpui/examples) shows current idiomatic usage; diff `input.rs` and `window_shadow.rs` there against the version named at the top of `src/text_input.rs` and `src/window_frame.rs`.
- Commit the resulting `Cargo.lock` change alongside the `Cargo.toml` bump.
