use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use gpui::{
    AnyElement, App, Application, Bounds, ClickEvent, Context, Div, Entity, FocusHandle, Focusable,
    KeyDownEvent, MouseButton, MouseDownEvent, PathPromptOptions, SharedString, TitlebarOptions,
    Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size,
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

    /// Run a git subcommand in the repo off the UI thread, then refresh the
    /// pending-file list (a pull can change the working tree). The outcome is
    /// shown in the status bar.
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

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    async move { run_git(&path, args) }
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
                    Ok(()) => Status::info(format!("{label} succeeded")),
                    Err(err) => Status::error(format!("{label} failed: {err}")),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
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
}

impl TextField {
    fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            value: String::new(),
            placeholder: placeholder.into(),
            focus_handle: cx.focus_handle(),
        }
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
