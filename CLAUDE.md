# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

`zegit` is a minimalist Git GUI client written in Rust using [GPUI](https://www.gpui.rs/) (the UI framework from the Zed editor, `gpui` crate on crates.io). It is licensed GPL-3.0.

**Status:** Early scaffold. `src/main.rs` opens a GPUI window rendering the planned five-button toolbar (Load, Close, Commit, Push, Pull) as static placeholders — no git logic is wired up yet. The scope below is the intended design.

## Intended scope

The client shells out to the `git` command line and relies on the user's SSH key for remote auth (no embedded git library, no credential management).

Deliberately minimal — the following are explicitly **out of scope**: diffing, file browsing, and per-file/staged operations.

What it does:
- Shows the status of files in the working tree.
- Commits by adding and committing **all tracked files** (no selective staging).
- Pushes to and pulls from the remote.

The UI is five buttons:
- **Load** — open a git folder.
- **Close** — close the current git folder.
- **Commit** — add and commit all tracked files.
- **Push** — push changes to the remote.
- **Pull** — pull changes from the remote.

## Commands

```bash
cargo build              # build
cargo run                # build and run the app
cargo test               # run all tests
cargo test <name>        # run a single test by name substring
cargo fmt                # format (rustfmt; *.rs.bk backups are gitignored)
cargo clippy             # lint
```

## Display backend (X11 only)

`Cargo.toml` disables GPUI's default `wayland` feature and builds the **X11
backend only**. Reason: under WSLg the Wayland compositor reports an
unsupported global version and GPUI panics at startup with
`UnsupportedVersion`. X11 (via WSLg's X server) works. Do not re-enable the
`wayland` feature unless the target environment has a compatible compositor.

## Linux build dependencies

GPUI links against system graphics/input libraries. On Ubuntu/Debian the
build needs (beyond a default desktop install):

```bash
sudo apt-get install -y libvulkan-dev libxkbcommon-dev libxkbcommon-x11-dev
```

If a fresh build fails at the **link** step with `unable to find library -l...`,
it's a missing `-dev` package — install it rather than touching the code.
Note the debug binary is large (~440 MB) due to GPUI's dependency tree.
