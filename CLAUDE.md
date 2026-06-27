# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

`zegit` is a minimalist Git GUI client written in Rust using [GPUI](https://www.gpui.rs/) (the UI framework from the Zed editor, `gpui` crate on crates.io). It is licensed GPL-3.0.

**Status:** Functional. All five toolbar actions (Load, Close, Commit, Push, Pull) are wired up, plus working-tree status display, auto-refresh on file changes, a git-identity setup window, and an SSH-passphrase prompt. The scope below is the intended design; the Architecture section describes the implementation.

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

## Architecture

Everything lives in `src/main.rs` (no modules yet).

- **`Zegit`** is the root GPUI view. Its state is the open repo `PathBuf`, a load
  `error` (which gates the action buttons), the `pending` tracked-file list, the
  filesystem `watcher`, and a transient `status` message.
- **All git access shells out** to the `git` CLI via `std::process::Command`
  (`run_git`, `commit_all`, `pending_files`, `is_git_repo`, the `git_config_*`
  helpers). There is no embedded git library. Every git call runs on
  `cx.background_executor()` so the UI thread never blocks; results are applied
  back via `this.update(...)`.
- **Button enable/disable is derived in `render`**: `actions_enabled` (valid repo
  open) and `commit_enabled` (also requires pending files). `action_button`
  renders an interactive button when enabled and an inert grayed-out one when not.
- **Auto-refresh:** loading a repo starts a `notify` recursive watcher on the repo
  root (covers the worktree and `.git`). Events are debounced
  (`REFRESH_DEBOUNCE`) and re-run `pending_files`. inotify only fires for repos on
  the Linux filesystem — a repo under `/mnt/c` won't auto-refresh.
- **Text input:** GPUI ships no input widget, so `TextField` is a minimal
  single-line field (type / backspace / paste, plus a `masked` mode for
  passphrases). It backs both the `GitConfig` window (prompts for
  `user.name`/`user.email`, written repo-local, when Commit finds no identity)
  and the `Passphrase` window.

### SSH passphrase bridge (askpass)

A GUI can't answer ssh's terminal passphrase prompt, so the binary plays **two
roles**. The normal launch is the GUI; if `ZEGIT_ASKPASS_SOCK` is set in the
environment, `main()` instead runs `run_askpass` and exits.

During Push/Pull, `run_git_then_refresh` sets up an `Askpass` bridge: it binds a
unix socket and runs `git` with `SSH_ASKPASS=<our own exe>`,
`SSH_ASKPASS_REQUIRE=force` (needed so ssh uses the helper even with a
controlling terminal; OpenSSH ≥ 8.4), `ZEGIT_ASKPASS_SOCK=<socket>`, and
`GIT_TERMINAL_PROMPT=0`. When ssh needs the passphrase it execs our binary, which
connects back to the socket, relays the prompt, and prints the passphrase to
stdout (exit 0) or aborts (exit 1) on cancel. `serve_askpass_thread` accepts the
connection and forwards the prompt to the UI, which opens the masked
`Passphrase` window; closing it without submitting counts as a cancel (see its
`Drop`). The socket protocol is line-based: helper sends the prompt; app replies
`O<passphrase>` or `C` (cancel).

This is Unix-only (`std::os::unix::net`). It was verified by driving
`ssh-keygen -y` against a passphrase-protected key with the binary as
`SSH_ASKPASS` — the same askpass path `git push`/`pull` use.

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
