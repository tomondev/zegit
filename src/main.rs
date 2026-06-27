use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use gpui::{
    AnyElement, App, Application, AsyncApp, Bounds, ClickEvent, Context, Div, Entity, FocusHandle,
    Focusable, KeyDownEvent, MouseButton, MouseDownEvent, PathPromptOptions, SharedString,
    TitlebarOptions, Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};

/// How long to wait after a filesystem event before refreshing, so a burst of
/// events (e.g. an editor's atomic save) collapses into a single git query.
const REFRESH_DEBOUNCE: Duration = Duration::from_millis(150);

/// Root view of the zegit window.
///
/// A toolbar of five action buttons (Load, Close, Commit, Push, Pull) over a
/// body that shows the open repository and its pending tracked files.
#[derive(Default)]
struct Zegit {
    /// The folder the user has opened, if any. Shown at the top regardless of
    /// whether it is a valid git repository.
    repo: Option<PathBuf>,
    /// Set when the opened folder can't be used (e.g. not a git repository).
    /// While present, the action buttons stay disabled.
    error: Option<SharedString>,
    /// Tracked files with pending changes, as `git status --porcelain` lines
    /// (e.g. " M src/main.rs"). Empty when the tree is clean.
    pending: Vec<SharedString>,
    /// Filesystem watcher for the open repo. Held to keep it alive; dropping it
    /// (e.g. when another folder is loaded) stops the associated refresh task.
    watcher: Option<RecommendedWatcher>,
    /// Transient result of the last action (commit/push/pull), shown in a status
    /// bar. Unlike `error`, this does not disable the buttons.
    status: Option<Status>,
}

/// A one-line status message for the bar at the bottom of the window.
#[derive(Clone)]
struct Status {
    text: SharedString,
    is_error: bool,
}

impl Status {
    fn error(text: impl Into<SharedString>) -> Self {
        Self { text: text.into(), is_error: true }
    }

    fn info(text: impl Into<SharedString>) -> Self {
        Self { text: text.into(), is_error: false }
    }
}

impl Zegit {
    /// Open a native folder picker and load the chosen directory as the repo.
    fn load_repo(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open".into()),
        });

        cx.spawn(async move |this, cx| {
            let path = match paths.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                // User cancelled the dialog, or the channel was dropped.
                Ok(Ok(None)) | Err(_) => None,
                Ok(Err(err)) => {
                    eprintln!("zegit: could not open folder picker: {err:#}");
                    None
                }
            };
            let Some(path) = path else { return };

            // Inspect off the UI thread: `git` is a blocking subprocess.
            let inspected = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    async move { inspect_repo(&path) }
                })
                .await;

            this.update(cx, move |this, cx| {
                this.status = None;
                match inspected {
                    Some(pending) => {
                        this.error = None;
                        this.pending = pending;
                        this.repo = Some(path.clone());
                        this.start_watching(path, cx);
                    }
                    None => {
                        this.error = Some("Not a git repository".into());
                        this.pending.clear();
                        this.repo = Some(path);
                        this.watcher = None;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Watch the repo for filesystem changes and refresh the pending-file list
    /// whenever the working tree or `.git` changes. Replaces any prior watcher,
    /// which stops the previous repo's refresh task.
    fn start_watching(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let (tx, rx) = async_channel::unbounded::<()>();

        let mut watcher =
            match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if res.is_ok() {
                    // Best-effort: a full channel already has a pending refresh.
                    let _ = tx.try_send(());
                }
            }) {
                Ok(watcher) => watcher,
                Err(err) => {
                    eprintln!("zegit: file watching unavailable: {err}");
                    self.watcher = None;
                    return;
                }
            };

        if let Err(err) = watcher.watch(&path, RecursiveMode::Recursive) {
            eprintln!("zegit: could not watch {}: {err}", path.display());
            self.watcher = None;
            return;
        }
        self.watcher = Some(watcher);

        cx.spawn(async move |this, cx| {
            while rx.recv().await.is_ok() {
                // Collapse a burst of events into one refresh.
                cx.background_executor().timer(REFRESH_DEBOUNCE).await;
                while rx.try_recv().is_ok() {}

                let pending = cx
                    .background_executor()
                    .spawn({
                        let path = path.clone();
                        async move { pending_files(&path) }
                    })
                    .await;

                let still_current = this
                    .update(cx, |this, cx| {
                        // Bail if the user has since loaded a different folder.
                        if this.repo.as_deref() != Some(path.as_path()) {
                            return false;
                        }
                        if this.pending != pending {
                            this.pending = pending;
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(false);

                if !still_current {
                    break;
                }
            }
        })
        .detach();
    }

    /// Commit all tracked changes with a fixed message. The pending list is
    /// refreshed afterwards (and the watcher will also catch the `.git` change).
    fn commit(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.repo.clone() else {
            return;
        };
        self.status = None;

        cx.spawn(async move |this, cx| {
            // A commit needs a configured identity; otherwise prompt for one and
            // stop here (the user can commit again once it's set).
            let configured = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    async move { has_git_identity(&path) }
                })
                .await;
            if !configured {
                this.update(cx, |_this, cx| open_identity_window(path.clone(), cx))
                    .ok();
                return;
            }

            let result = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    async move { commit_all(&path) }
                })
                .await;

            let pending = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    async move { pending_files(&path) }
                })
                .await;

            this.update(cx, |this, cx| {
                if this.repo.as_deref() != Some(path.as_path()) {
                    return;
                }
                this.pending = pending;
                this.status = Some(match result {
                    Ok(()) => Status::info("Committed"),
                    Err(err) => Status::error(format!("Commit failed: {err}")),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Push commits to the remote (relies on the user's SSH key for auth).
    fn push(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.run_git_then_refresh("Push", &["push"], cx);
    }

    /// Pull changes from the remote (relies on the user's SSH key for auth).
    fn pull(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.run_git_then_refresh("Pull", &["pull"], cx);
    }

    /// Run a remote git subcommand (push/pull) off the UI thread, then refresh
    /// the pending-file list. An SSH key passphrase prompt, if any, is surfaced
    /// in the UI via an askpass bridge. The outcome is shown in the status bar.
    fn run_git_then_refresh(
        &mut self,
        label: &'static str,
        args: &'static [&'static str],
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.repo.clone() else {
            return;
        };
        self.status = None;

        // Stand up the askpass bridge; on any failure, git just runs without it
        // (an SSH passphrase prompt would then fail rather than appear).
        let askpass = setup_askpass();
        let incoming = askpass.as_ref().map(|a| a.incoming.clone());
        let shutdown = askpass.as_ref().map(|a| a.shutdown.clone());
        let git_env = askpass.as_ref().map(|a| (a.sock_path.clone(), a.exe.clone()));
        let cleanup_sock = askpass.as_ref().map(|a| a.sock_path.clone());

        cx.spawn(async move |this, cx| {
            // While git runs, service passphrase prompts by opening an input window.
            let prompt_task = incoming.map(|incoming| {
                let this = this.clone();
                cx.spawn(async move |cx: &mut AsyncApp| {
                    while let Ok((prompt, reply)) = incoming.recv().await {
                        let reply_for_window = reply.clone();
                        let opened = this.update(cx, move |this, cx| {
                            this.prompt_passphrase(prompt.into(), reply_for_window, cx);
                        });
                        if opened.is_err() {
                            break;
                        }
                    }
                })
            });

            let result = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    async move {
                        match git_env {
                            Some((sock, exe)) => run_git_remote(&path, args, &sock, &exe),
                            None => run_git(&path, args),
                        }
                    }
                })
                .await;

            // Tear down the bridge.
            if let Some(shutdown) = shutdown {
                shutdown.store(true, Ordering::Relaxed);
            }
            drop(prompt_task);
            if let Some(sock) = cleanup_sock {
                let _ = std::fs::remove_file(sock);
            }

            let pending = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    async move { pending_files(&path) }
                })
                .await;

            this.update(cx, |this, cx| {
                if this.repo.as_deref() != Some(path.as_path()) {
                    return;
                }
                this.pending = pending;
                this.status = Some(match result {
                    Ok(()) => Status::info(format!("{label} succeeded")),
                    Err(err) => Status::error(format!("{label} failed: {err}")),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Open a window prompting for an SSH key passphrase. The typed value (or
    /// `None` if cancelled) is sent back over `reply` to the askpass helper.
    fn prompt_passphrase(
        &mut self,
        prompt: SharedString,
        reply: async_channel::Sender<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        let bounds = Bounds::centered(None, size(px(480.), px(200.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("SSH passphrase".into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        if let Err(err) = cx.open_window(options, move |window, cx| {
            cx.new(|cx| Passphrase::new(prompt, reply, window, cx))
        }) {
            // `reply` was moved into the (failed) builder and dropped; the helper
            // sees the closed channel as a cancel.
            eprintln!("zegit: could not open passphrase window: {err}");
            return;
        }
        cx.activate(true);
    }

    /// Close the current folder, returning to the initial empty state. Dropping
    /// the watcher stops its refresh task.
    fn close_repo(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.repo = None;
        self.error = None;
        self.pending.clear();
        self.watcher = None;
        self.status = None;
        cx.notify();
    }

    /// A toolbar button that is clickable when `enabled` and grayed out (inert)
    /// otherwise.
    fn action_button(
        &self,
        label: &'static str,
        id: &'static str,
        enabled: bool,
        handler: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let base = button(label, enabled);
        if enabled {
            base.id(id)
                .cursor_pointer()
                .hover(|style| style.bg(rgb(0x3a3a3a)))
                .on_click(cx.listener(handler))
                .into_any_element()
        } else {
            base.into_any_element()
        }
    }
}

impl Render for Zegit {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let repo_path: SharedString = match &self.repo {
            Some(path) => path.display().to_string().into(),
            None => "No repository loaded".into(),
        };
        // The action buttons only make sense once a valid repo is open.
        let actions_enabled = self.repo.is_some() && self.error.is_none();
        // Commit additionally requires something to commit.
        let commit_enabled = actions_enabled && !self.pending.is_empty();

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0x1e1e1e))
            .text_color(rgb(0xe0e0e0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .p_3()
                    .border_b_1()
                    .border_color(rgb(0x333333))
                    .child(self.action_button("Load", "load", true, Self::load_repo, cx))
                    .child(self.action_button(
                        "Close",
                        "close",
                        actions_enabled,
                        Self::close_repo,
                        cx,
                    ))
                    .child(self.action_button(
                        "Commit",
                        "commit",
                        commit_enabled,
                        Self::commit,
                        cx,
                    ))
                    .child(self.action_button("Push", "push", actions_enabled, Self::push, cx))
                    .child(self.action_button("Pull", "pull", actions_enabled, Self::pull, cx))
                    .child(
                        // Current folder path, filling the rest of the toolbar.
                        div()
                            .flex_1()
                            .px_2()
                            .text_color(rgb(0x808080))
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(repo_path),
                    ),
            )
            .child(self.body())
            .children(self.status.clone().map(|status| {
                div()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(rgb(0x333333))
                    .text_color(if status.is_error {
                        rgb(0xff6b6b)
                    } else {
                        rgb(0x9ca3af)
                    })
                    .child(status.text)
            }))
    }
}

impl Zegit {
    /// The body below the toolbar: an error, the list of pending files, a
    /// clean-tree message, or empty when no folder is open.
    fn body(&self) -> Div {
        let base = div().flex_1().flex().flex_col().p_3().overflow_hidden();

        if let Some(error) = &self.error {
            base.items_center()
                .justify_center()
                .text_color(rgb(0xff6b6b))
                .child(error.clone())
        } else if self.repo.is_none() {
            base
        } else if self.pending.is_empty() {
            base.items_center()
                .justify_center()
                .text_color(rgb(0x808080))
                .child("No pending changes")
        } else {
            base.gap_1().children(
                self.pending
                    .iter()
                    .map(|file| div().child(file.clone())),
            )
        }
    }
}

/// Inspect a folder as a git repository. Returns the list of pending tracked
/// files, or `None` if the folder is not a git repository. Shells out to
/// `git` (matching the project's no-embedded-library design).
fn inspect_repo(path: &Path) -> Option<Vec<SharedString>> {
    is_git_repo(path).then(|| pending_files(path))
}

/// Whether `path` is inside a git working tree.
fn is_git_repo(path: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Stage and commit all tracked changes (`git commit -a`) with a fixed message.
/// Returns the git error output on failure.
fn commit_all(path: &Path) -> Result<(), String> {
    run_git(path, &["commit", "-a", "-m", "zegit update"])
}

/// Run a git subcommand in `path`. Returns git's error output on failure.
fn run_git(path: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .map_err(|err| err.to_string())?;

    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// A pending SSH passphrase request: the prompt ssh wants shown, and a channel
/// to deliver the user's answer (`None` = cancelled).
type AskpassRequest = (String, async_channel::Sender<Option<String>>);

/// A live askpass bridge: a unix socket our binary (re-invoked as `SSH_ASKPASS`)
/// connects to, plus the channel that forwards prompts to the UI.
struct Askpass {
    sock_path: PathBuf,
    /// Path to our own binary, used as the `SSH_ASKPASS` helper.
    exe: PathBuf,
    incoming: async_channel::Receiver<AskpassRequest>,
    shutdown: Arc<AtomicBool>,
}

/// Run a remote git subcommand with the SSH askpass bridge wired in so a key
/// passphrase prompt is routed to the UI. `SSH_ASKPASS_REQUIRE=force` makes ssh
/// use the helper regardless of any controlling terminal (OpenSSH >= 8.4).
fn run_git_remote(path: &Path, args: &[&str], sock_path: &Path, askpass: &Path) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .env("SSH_ASKPASS", askpass)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("ZEGIT_ASKPASS_SOCK", sock_path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| err.to_string())?;

    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// Create the askpass bridge: bind a unix socket and spawn a thread that serves
/// passphrase requests from the askpass helper. Returns `None` if setup fails.
fn setup_askpass() -> Option<Askpass> {
    let exe = std::env::current_exe().ok()?;
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let sock_path =
        std::env::temp_dir().join(format!("zegit-askpass-{}-{unique}.sock", std::process::id()));

    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).ok()?;

    let (req_tx, req_rx) = async_channel::unbounded::<AskpassRequest>();
    let shutdown = Arc::new(AtomicBool::new(false));
    thread::spawn({
        let shutdown = shutdown.clone();
        move || serve_askpass_thread(listener, req_tx, shutdown)
    });

    Some(Askpass { sock_path, exe, incoming: req_rx, shutdown })
}

/// Accept connections from the askpass helper, forward each prompt to the UI,
/// and write back the answer. Runs until `shutdown` is set.
fn serve_askpass_thread(
    listener: UnixListener,
    requests: async_channel::Sender<AskpassRequest>,
    shutdown: Arc<AtomicBool>,
) {
    listener.set_nonblocking(true).ok();
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false).ok();
                let prompt = {
                    let mut reader = BufReader::new(&stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        continue;
                    }
                    line.trim_end().to_string()
                };

                let (reply_tx, reply_rx) = async_channel::bounded::<Option<String>>(1);
                if requests.send_blocking((prompt, reply_tx)).is_err() {
                    break; // UI side is gone
                }
                let answer = reply_rx.recv_blocking().ok().flatten();

                let response = match answer {
                    Some(passphrase) => format!("O{passphrase}\n"),
                    None => "C\n".to_string(),
                };
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
            Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }
}

/// `SSH_ASKPASS` entry point: our binary, re-invoked by ssh. Connects to the
/// app's socket, relays the prompt, and prints the passphrase on stdout (exit 0)
/// or aborts (exit 1) if the user cancels.
fn run_askpass(sock_path: &str) -> i32 {
    let prompt = std::env::args().nth(1).unwrap_or_default();
    let Ok(mut stream) = UnixStream::connect(sock_path) else {
        return 1;
    };
    if writeln!(stream, "{prompt}").is_err() {
        return 1;
    }

    let mut response = String::new();
    if BufReader::new(&stream).read_line(&mut response).is_err() {
        return 1;
    }
    match response.trim_end_matches('\n').strip_prefix('O') {
        Some(passphrase) => {
            print!("{passphrase}");
            std::io::stdout().flush().ok();
            0
        }
        None => 1, // cancelled or malformed
    }
}

/// Whether both `user.name` and `user.email` resolve for this repo (from any
/// config scope: local, global, or system).
fn has_git_identity(path: &Path) -> bool {
    git_config_get(path, "user.name").is_some() && git_config_get(path, "user.email").is_some()
}

/// Read an effective git config value for `path`, or `None` if unset.
fn git_config_get(path: &Path, key: &str) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["config", key])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

/// Set the repo-local `user.name` and `user.email`. Returns git's error output
/// on failure.
fn set_git_identity(path: &Path, name: &str, email: &str) -> Result<(), String> {
    git_config_set(path, "user.name", name)?;
    git_config_set(path, "user.email", email)
}

fn git_config_set(path: &Path, key: &str, value: &str) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["config", key, value])
        .output()
        .map_err(|err| err.to_string())?;

    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// Tracked files with pending changes, as `git status --porcelain` lines.
/// Untracked files are excluded. Returns empty on a clean tree or git error.
fn pending_files(path: &Path) -> Vec<SharedString> {
    let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
    else {
        return Vec::new();
    };

    if !output.status.success() {
        return Vec::new();
    }

    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| SharedString::from(line.to_string()))
        .collect()
}

/// Shared button styling. Returns a plain `Div`; call `.id(...)` on it to make
/// it interactive (clickable). A disabled button is grayed out.
fn button(label: impl Into<SharedString>, enabled: bool) -> Div {
    let (bg, border, text) = if enabled {
        (rgb(0x2d2d2d), rgb(0x444444), rgb(0xe0e0e0))
    } else {
        (rgb(0x242424), rgb(0x333333), rgb(0x555555))
    };

    div()
        .px_4()
        .py_2()
        .bg(bg)
        .border_1()
        .border_color(border)
        .rounded_md()
        .text_color(text)
        .child(label.into())
}

/// A minimal single-line text field: typing, backspace, and paste. No cursor
/// movement or selection — enough for entering a name and an email.
struct TextField {
    value: String,
    placeholder: SharedString,
    focus_handle: FocusHandle,
    /// When set, the value is rendered as bullets (for passwords/passphrases).
    mask: bool,
}

impl TextField {
    fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            value: String::new(),
            placeholder: placeholder.into(),
            focus_handle: cx.focus_handle(),
            mask: false,
        }
    }

    fn masked(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self { mask: true, ..Self::new(placeholder, cx) }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;

        // Paste (cmd/ctrl-v).
        if keystroke.modifiers.secondary() && keystroke.key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                self.value
                    .extend(text.chars().filter(|c| !c.is_control()));
                cx.notify();
            }
            return;
        }

        // Ignore other shortcut combinations (but allow shift/alt for symbols).
        if keystroke.modifiers.control || keystroke.modifiers.platform || keystroke.modifiers.function
        {
            return;
        }

        match keystroke.key.as_str() {
            "backspace" => {
                self.value.pop();
                cx.notify();
            }
            _ => {
                if let Some(text) = &keystroke.key_char {
                    if !text.chars().any(|c| c.is_control()) {
                        self.value.push_str(text);
                        cx.notify();
                    }
                }
            }
        }
    }
}

impl Focusable for TextField {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TextField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        let (text, color): (SharedString, _) = if self.value.is_empty() {
            (self.placeholder.clone(), rgb(0x666666))
        } else if self.mask {
            ("•".repeat(self.value.chars().count()).into(), rgb(0xe0e0e0))
        } else {
            (self.value.clone().into(), rgb(0xe0e0e0))
        };

        div()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, _| {
                    this.focus_handle.focus(window);
                }),
            )
            .w_full()
            .px_2()
            .py_1()
            .bg(rgb(0x141414))
            .border_1()
            .border_color(if focused { rgb(0x3b82f6) } else { rgb(0x444444) })
            .rounded_md()
            .text_color(color)
            .child(text)
    }
}

/// A separate window prompting for the git identity used when committing.
struct GitConfig {
    repo: PathBuf,
    name: Entity<TextField>,
    email: Entity<TextField>,
}

impl GitConfig {
    fn new(repo: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| TextField::new("Your name", cx));
        let email = cx.new(|cx| TextField::new("you@example.com", cx));
        // Start with the name field focused.
        name.read(cx).focus_handle.clone().focus(window);
        Self { repo, name, email }
    }

    fn save(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name.read(cx).value.trim().to_string();
        let email = self.email.read(cx).value.trim().to_string();
        if name.is_empty() || email.is_empty() {
            return;
        }
        if let Err(err) = set_git_identity(&self.repo, &name, &email) {
            eprintln!("zegit: could not set git identity: {err}");
            return;
        }
        window.remove_window();
    }
}

impl Render for GitConfig {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let field_row = |label: &str, field: Entity<TextField>| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_color(rgb(0x808080)).child(label.to_string()))
                .child(field)
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .size_full()
            .bg(rgb(0x1e1e1e))
            .text_color(rgb(0xe0e0e0))
            .child(div().text_color(rgb(0xe0e0e0)).child("Configure Git identity"))
            .child(
                div()
                    .text_color(rgb(0x808080))
                    .child("Set the name and email used for commits in this repository."),
            )
            .child(field_row("Name", self.name.clone()))
            .child(field_row("Email", self.email.clone()))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        button("Cancel", true)
                            .id("cancel")
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(0x3a3a3a)))
                            .on_click(cx.listener(|_this, _, window, _| window.remove_window())),
                    )
                    .child(
                        button("Save", true)
                            .id("save")
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(0x3a3a3a)))
                            .on_click(cx.listener(Self::save)),
                    ),
            )
    }
}

/// A separate window prompting for an SSH key passphrase during push/pull.
struct Passphrase {
    prompt: SharedString,
    field: Entity<TextField>,
    /// Channel back to the askpass helper. `Some` until an answer is sent.
    reply: Option<async_channel::Sender<Option<String>>>,
}

impl Passphrase {
    fn new(
        prompt: SharedString,
        reply: async_channel::Sender<Option<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let field = cx.new(|cx| TextField::masked("Passphrase", cx));
        field.read(cx).focus_handle.clone().focus(window);
        Self { prompt, field, reply: Some(reply) }
    }

    fn submit(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.field.read(cx).value.clone();
        self.answer(Some(value));
        window.remove_window();
    }

    fn cancel(&mut self, _: &ClickEvent, window: &mut Window, _cx: &mut Context<Self>) {
        self.answer(None);
        window.remove_window();
    }

    /// Deliver the answer to the helper exactly once.
    fn answer(&mut self, value: Option<String>) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.try_send(value);
        }
    }
}

impl Drop for Passphrase {
    fn drop(&mut self) {
        // Closing the window without submitting counts as a cancel, so the
        // helper (and ssh) doesn't hang waiting for an answer.
        self.answer(None);
    }
}

impl Render for Passphrase {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .size_full()
            .bg(rgb(0x1e1e1e))
            .text_color(rgb(0xe0e0e0))
            .child(div().text_color(rgb(0xc0c0c0)).child(self.prompt.clone()))
            .child(self.field.clone())
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        button("Cancel", true)
                            .id("cancel")
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(0x3a3a3a)))
                            .on_click(cx.listener(Self::cancel)),
                    )
                    .child(
                        button("Unlock", true)
                            .id("unlock")
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(0x3a3a3a)))
                            .on_click(cx.listener(Self::submit)),
                    ),
            )
    }
}

/// Open the git-identity configuration window for `repo`.
fn open_identity_window(repo: PathBuf, cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(440.), px(240.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Configure Git identity".into()),
            ..Default::default()
        }),
        ..Default::default()
    };

    if let Err(err) = cx.open_window(options, |window, cx| {
        cx.new(|cx| GitConfig::new(repo, window, cx))
    }) {
        eprintln!("zegit: could not open config window: {err}");
        return;
    }
    cx.activate(true);
}

fn main() {
    // When invoked by ssh as the askpass helper (env set by `run_git_remote`),
    // run that role and exit instead of starting the GUI.
    if let Ok(sock_path) = std::env::var("ZEGIT_ASKPASS_SOCK") {
        std::process::exit(run_askpass(&sock_path));
    }

    Application::new().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(640.), px(480.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(|_| Zegit::default()),
        )
        .unwrap();
        cx.activate(true);
    });
}
