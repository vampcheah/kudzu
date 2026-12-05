mod input;
mod menu;
mod ops;
mod prompt;

pub use menu::ContextMenu;
pub use prompt::{Prompt, PromptKind};

use std::{
    collections::HashSet,
    env, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use crossbeam_channel::Sender;
use crossterm::{
    event::{DisableMouseCapture, EnableMouseCapture},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::Backend, layout::Rect};

use crate::{
    config::Config,
    event::{AppEvent, EventLoop},
    filetype,
    preview::PreviewState,
    search::Search,
    tree::{ScanOptions, Tree, WatchDelta},
    ui,
    watcher::FsWatcher,
};

use crossterm::event::Event as CtEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Search,
}

pub(super) enum Action {
    None,
    OpenInEditor(PathBuf),
    OpenInGui(PathBuf),
    OpenInFileManager(PathBuf),
    RootChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardMode {
    Copy,
    Move,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    Rename,
    Skip,
    Overwrite,
}

impl ConflictPolicy {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rename => "rename",
            Self::Skip => "skip",
            Self::Overwrite => "overwrite",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Clipboard {
    pub mode: ClipboardMode,
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct OperationProgress {
    pub label: String,
    pub done: usize,
    pub total: usize,
    pub current: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct OperationResult {
    pub label: String,
    pub changed_dirs: Vec<PathBuf>,
    pub moved_paths: Vec<PathBuf>,
    pub undo: Option<UndoAction>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum UndoAction {
    Move { pairs: Vec<(PathBuf, PathBuf)> },
    Delete { paths: Vec<PathBuf> },
}

pub struct App {
    pub tree: Tree,
    pub selected: usize,
    pub scroll: usize,
    pub status: String,
    pub status_until: Option<Instant>,
    pub should_quit: bool,
    pub mode: Mode,
    pub search: Search,
    pub cfg: Config,
    pub tx: Sender<AppEvent>,
    pub show_help: bool,
    pub help_tab: usize,
    /// Inner rect of the currently rendered list (set by the UI each frame);
    /// used by mouse handlers to map screen coordinates to row indices.
    pub list_area: Option<Rect>,
    /// Scroll offset used by the last frame (for search mode, which
    /// recomputes scroll in the renderer).
    pub list_scroll: usize,
    pub input: Option<Prompt>,
    pub menu: Option<ContextMenu>,
    pub marked: HashSet<PathBuf>,
    pub mark_anchor: Option<PathBuf>,
    pub clipboard: Option<Clipboard>,
    pub conflict_policy: ConflictPolicy,
    pub operation: Option<OperationProgress>,
    pub undo: Option<UndoAction>,
    pub bookmarks: Vec<PathBuf>,
    pub preview: PreviewState,
    /// Screen rect of the context menu popup (set by UI each frame while
    /// the menu is visible). Used by mouse handlers to hit-test clicks.
    pub menu_rect: Option<Rect>,
    pub(super) last_click: Option<(Instant, u16, u16)>,
    pub(super) watcher: FsWatcher,
}

impl App {
    pub fn new(root: PathBuf, cfg: Config, tx: Sender<AppEvent>) -> Result<Self> {
        let opts = ScanOptions {
            show_hidden: cfg.show_hidden,
            respect_gitignore: cfg.respect_gitignore,
        };
        let mut tree = Tree::new(root, opts)?;
        let mut watcher = FsWatcher::new(tx.clone())?;
        apply_watch_delta(&mut watcher, tree.take_watch_delta());
        Ok(Self {
            tree,
            selected: 0,
            scroll: 0,
            status: String::new(),
            status_until: None,
            should_quit: false,
            mode: Mode::Normal,
            search: Search::new(tx.clone()),
            cfg,
            tx,
            show_help: false,
            help_tab: 0,
            list_area: None,
            list_scroll: 0,
            input: None,
            menu: None,
            marked: HashSet::new(),
            mark_anchor: None,
            clipboard: None,
            conflict_policy: ConflictPolicy::Rename,
            operation: None,
            undo: None,
            bookmarks: Vec::new(),
            preview: PreviewState::default(),
            menu_rect: None,
            last_click: None,
            watcher,
        })
    }

    pub(super) fn drain_watch(&mut self) {
        let delta = self.tree.take_watch_delta();
        apply_watch_delta(&mut self.watcher, delta);
    }

    pub(super) fn replace_root(&mut self, new_root: PathBuf) -> Result<()> {
        let opts = self.tree.opts;
        self.watcher.unwatch_all();
        self.tree = Tree::new(new_root, opts)?;
        self.drain_watch();
        self.scroll = 0;
        if self.mode == Mode::Search {
            self.exit_search();
        }
        Ok(())
    }

    /// Replace the tree root with its parent directory.
    pub(super) fn ascend_root(&mut self) -> Result<Option<PathBuf>> {
        let parent = match self.tree.root.parent() {
            Some(p) if p != self.tree.root.as_path() && !p.as_os_str().is_empty() => {
                p.to_path_buf()
            }
            _ => return Ok(None),
        };
        let prev_root = self.tree.root.clone();
        self.replace_root(parent.clone())?;
        if let Some(prev_idx) = self.tree.find_by_path(&prev_root) {
            if let Some(pos) = self.tree.visible.iter().position(|&i| i == prev_idx) {
                self.selected = pos;
            }
        } else {
            self.selected = 0;
        }
        Ok(Some(parent))
    }

    /// Make the currently selected directory the new tree root.
    pub(super) fn descend_root(&mut self) -> Result<Option<PathBuf>> {
        let idx = match self.selected_node() {
            Some(i) => i,
            None => return Ok(None),
        };
        if idx == 0 || !self.tree.nodes[idx].is_dir {
            return Ok(None);
        }
        let new_root = self.tree.nodes[idx].path.clone();
        self.replace_root(new_root.clone())?;
        self.selected = 0;
        Ok(Some(new_root))
    }

    pub(super) fn flash(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_until = Some(Instant::now() + Duration::from_secs(3));
    }

    pub(super) fn expire_status(&mut self) {
        if let Some(t) = self.status_until
            && Instant::now() > t
        {
            self.status.clear();
            self.status_until = None;
        }
    }

    pub fn tree_move(&mut self, delta: isize) {
        let len = self.tree.visible.len() as isize;
        if len == 0 {
            return;
        }
        let new = (self.selected as isize + delta).clamp(0, len - 1);
        self.selected = new as usize;
    }

    pub fn selected_node(&self) -> Option<usize> {
        match self.mode {
            Mode::Normal => self.tree.visible.get(self.selected).copied(),
            Mode::Search => None,
        }
    }

    pub(super) fn enter_search(&mut self) {
        self.mode = Mode::Search;
        self.search.set_query("");
        self.search
            .start_indexing(self.tree.root.clone(), self.tree.opts);
        self.flash("indexing\u{2026}");
    }

    pub(super) fn exit_search(&mut self) {
        self.search.cancel_indexing();
        self.mode = Mode::Normal;
        let selected_path = self.search.selected_match().map(|m| m.path.clone());
        if let Some(path) = selected_path
            && let Some(node_idx) = self.tree.ensure_loaded(&path)
        {
            self.reveal(node_idx);
        }
        self.search.set_query("");
        self.search.matches.clear();
        self.search.selected = 0;
        self.search.indexing = false;
    }

    /// Expand all ancestors of `node_idx` and place selection on it.
    pub(super) fn reveal(&mut self, node_idx: usize) {
        let mut chain = Vec::new();
        let mut cur = Some(node_idx);
        while let Some(i) = cur {
            chain.push(i);
            cur = self.tree.nodes[i].parent;
        }
        chain.reverse();
        for &i in &chain[..chain.len().saturating_sub(1)] {
            if self.tree.nodes[i].is_dir {
                let _ = self.tree.expand(i);
            }
        }
        self.tree.rebuild_visible();
        if let Some(pos) = self.tree.visible.iter().position(|&i| i == node_idx) {
            self.selected = pos;
        }
    }

    pub fn on_fs_changed(&mut self, paths: Vec<PathBuf>) {
        let mut refreshed = 0usize;
        let preview_path = self.preview.current.as_ref().map(|p| p.path.clone());
        let mut invalidate_preview = false;
        for p in paths {
            if let Some(ref cur) = preview_path
                && (cur == &p || cur.parent() == Some(p.as_path()))
            {
                invalidate_preview = true;
            }
            if self.tree.find_by_path(&p).is_some() {
                if let Err(e) = self.tree.refresh_dir(&p) {
                    self.flash(format!("refresh error: {e}"));
                } else {
                    refreshed += 1;
                }
            }
        }
        if invalidate_preview {
            self.preview.invalidate();
        }
        if refreshed > 0 && self.selected >= self.tree.visible.len() {
            self.selected = self.tree.visible.len().saturating_sub(1);
        }
    }

    pub(super) fn selected_preview_path(&self) -> Option<PathBuf> {
        match self.mode {
            Mode::Normal => self
                .tree
                .visible
                .get(self.selected)
                .map(|&idx| self.tree.nodes[idx].path.clone()),
            Mode::Search => self.search.selected_match().map(|m| m.path.clone()),
        }
    }

    pub(super) fn request_preview(&mut self) {
        if let Some(path) = self.selected_preview_path() {
            self.preview.request(path, self.tx.clone());
        }
    }

    pub(super) fn accept_operation_result(&mut self, result: OperationResult) {
        for dir in &result.changed_dirs {
            let _ = self.tree.refresh_dir(dir);
        }
        self.tree.rebuild_visible();
        self.drain_watch();
        if self.selected >= self.tree.visible.len() {
            self.selected = self.tree.visible.len().saturating_sub(1);
        }
        self.preview.invalidate();
        for p in &result.moved_paths {
            self.marked.remove(p);
        }
        if !result.moved_paths.is_empty()
            && let Some(clip) = self.clipboard.as_mut()
            && clip.mode == ClipboardMode::Move
        {
            let moved: HashSet<&PathBuf> = result.moved_paths.iter().collect();
            clip.paths.retain(|p| !moved.contains(p));
            if clip.paths.is_empty() {
                self.clipboard = None;
            }
        }
        if let Some(undo) = result.undo {
            self.undo = Some(undo);
        }
        self.operation = None;
        if result.errors.is_empty() {
            self.flash(format!("{} done", result.label));
        } else {
            self.flash(format!(
                "{} done with {} errors",
                result.label,
                result.errors.len()
            ));
        }
    }
}

pub fn run<B: Backend + io::Write>(
    terminal: &mut Terminal<B>,
    root: PathBuf,
    cfg: Config,
) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    let events = EventLoop::new()?;
    let mut app = App::new(root, cfg, events.tx.clone())?;

    // Request initial preview before the first frame so wide terminals populate immediately.
    app.request_preview();
    terminal.draw(|f| ui::draw(f, &mut app))?;
    if app.cfg.osc7 {
        emit_osc7(terminal.backend_mut(), &app.tree.root.clone());
    }

    loop {
        if app.should_quit {
            break;
        }

        // Returns true when a redraw is needed after processing.
        let (action, needs_draw) = match events.rx.recv()? {
            AppEvent::Input(CtEvent::Key(key)) => (app.on_key(key)?, true),
            AppEvent::Input(CtEvent::Mouse(m)) => (app.on_mouse(m)?, true),
            AppEvent::Input(CtEvent::Resize(_, _)) => (Action::None, true),
            AppEvent::Input(_) => (Action::None, true),
            AppEvent::FsChanged(paths) => {
                app.on_fs_changed(paths);
                (Action::None, true)
            }
            AppEvent::SearchUpdate => {
                let changed = app.search.tick();
                (Action::None, changed)
            }
            AppEvent::IndexDone(generation) => {
                if generation == app.search.current_generation() {
                    app.search.indexing = false;
                    if app.status == "indexing\u{2026}" {
                        app.status.clear();
                        app.status_until = None;
                    }
                }
                (Action::None, true)
            }
            AppEvent::PreviewReady {
                generation,
                path,
                lines,
            } => (Action::None, app.preview.accept(generation, path, lines)),
            AppEvent::ContentSearchDone {
                generation,
                matches,
            } => (
                Action::None,
                app.search.accept_content_results(generation, matches),
            ),
            AppEvent::OperationProgress(progress) => {
                app.operation = Some(progress);
                (Action::None, true)
            }
            AppEvent::OperationDone(result) => {
                app.accept_operation_result(result);
                (Action::None, true)
            }
            AppEvent::Tick => {
                // Tick only redraws when a flash status just expired or search updated.
                let had_status = !app.status.is_empty();
                app.expire_status();
                let status_cleared = had_status && app.status.is_empty();
                let search_changed = if app.mode == Mode::Search {
                    app.search.tick()
                } else {
                    false
                };
                (Action::None, status_cleared || search_changed)
            }
        };
        app.drain_watch();

        match action {
            Action::None => {}
            Action::RootChanged => {
                if app.cfg.osc7 {
                    emit_osc7(terminal.backend_mut(), &app.tree.root.clone());
                }
            }
            Action::OpenInEditor(path) => {
                if should_use_file_opener(&path) {
                    match spawn_detached(app.cfg.opener_for_path(&path), &path) {
                        Ok(bin) => app.flash(format!("opened {} in {}", path.display(), bin)),
                        Err(e) => app.flash(e),
                    }
                } else {
                    // Stop the input thread from stealing stdin while the
                    // editor owns the terminal, waiting until it has parked.
                    events.pause_input();
                    let result = suspend_and_run(terminal, |_| {
                        let editor = env::var("EDITOR")
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| env::var("VISUAL").ok().filter(|s| !s.trim().is_empty()))
                            .unwrap_or_else(|| crate::config::default_editor().to_string());
                        // Parse `$EDITOR` so values like "code -w" or
                        // "emacsclient -nw" launch instead of being treated as
                        // a single binary name.
                        let msg = match split_command(&editor) {
                            Ok((bin, extra)) => {
                                match Command::new(&bin).args(&extra).arg(&path).status() {
                                    Ok(_) => format!("opened {}", path.display()),
                                    Err(e) => format!("{bin}: {e}"),
                                }
                            }
                            Err(e) => e,
                        };
                        Ok(msg)
                    });
                    events.resume_input();
                    app.preview.invalidate();
                    if let Some(parent) = path.parent() {
                        let _ = app.tree.refresh_dir(parent);
                        app.drain_watch();
                    }
                    app.flash(result?);
                }
            }
            Action::OpenInGui(path) => {
                let opener = if should_use_file_opener(&path) {
                    app.cfg.opener_for_path(&path)
                } else {
                    &app.cfg.gui_editor
                };
                match spawn_detached(opener, &path) {
                    Ok(bin) => app.flash(format!("opened {} in {}", path.display(), bin)),
                    Err(e) => app.flash(e),
                }
            }
            Action::OpenInFileManager(path) => match spawn_detached(&app.cfg.file_manager, &path) {
                Ok(bin) => app.flash(format!("opened {} in {}", path.display(), bin)),
                Err(e) => app.flash(e),
            },
        }

        app.request_preview();
        if needs_draw {
            terminal.draw(|f| ui::draw(f, &mut app))?;
        }
    }

    Ok(())
}

fn should_use_file_opener(path: &Path) -> bool {
    filetype::detect_path(path).should_use_file_opener()
}

/// Spawn a detached process with all stdio connected to /dev/null.
/// Reaps the child on a background thread to avoid leaving zombie processes.
/// Returns the binary name on success or a `"bin: err"` string on failure.
fn spawn_detached(cmd: &str, path: &Path) -> Result<String, String> {
    let (bin, extra) = split_command(cmd)?;
    let mut child = Command::new(&bin)
        .args(&extra)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{}: {}", bin, e))?;
    let _ = thread::Builder::new()
        .name("kudzu-reaper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(bin)
}

fn apply_watch_delta(watcher: &mut FsWatcher, delta: WatchDelta) {
    let added: HashSet<&Path> = delta.added.iter().map(PathBuf::as_path).collect();
    for p in &delta.removed {
        if !added.contains(p.as_path()) {
            watcher.unwatch_dir(p);
        }
    }
    for p in &delta.added {
        let _ = watcher.watch_dir(p);
    }
}

/// Split a small shell-ish command string. Supports whitespace, single quotes,
/// double quotes, and `\"` / `\\` escapes inside double quotes.
fn split_command(cmd: &str) -> Result<(String, Vec<String>), String> {
    let parts = parse_command(cmd)?;
    let mut parts = parts.into_iter();
    let bin = parts.next().ok_or_else(|| "empty command".to_string())?;
    Ok((bin, parts.collect()))
}

fn parse_command(cmd: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();

    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some('"') if c == '\\' && matches!(chars.peek(), Some('"') | Some('\\')) => {
                current.push(chars.next().expect("peeked char exists"));
            }
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c.is_whitespace() => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            None => current.push(c),
        }
    }

    if let Some(q) = quote {
        return Err(format!("unterminated quote `{}` in command", q));
    }
    if !current.is_empty() {
        out.push(current);
    }
    Ok(out)
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{:02X}", b);
            }
        }
    }
    out
}

fn osc7_uri(dir: &Path) -> String {
    let raw = dir.to_string_lossy();
    let normalized = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!("/{}", rest.replace('\\', "/"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let slashed = rest.replace('\\', "/");
        if slashed.starts_with('/') {
            slashed
        } else {
            format!("/{slashed}")
        }
    } else if cfg!(windows) {
        let slashed = raw.replace('\\', "/");
        if slashed.starts_with('/') {
            slashed
        } else {
            format!("/{slashed}")
        }
    } else {
        raw.into_owned()
    };
    let encoded = percent_encode_path(&normalized);
    format!("file://{encoded}")
}

fn emit_osc7(w: &mut impl io::Write, dir: &Path) {
    let uri = osc7_uri(dir);
    let _ = write!(w, "\x1b]7;{uri}\x07");
    let _ = w.flush();
}

/// Leave the alternate screen / raw mode, run `f`, then restore. Returns
/// whatever `f` produced (after the terminal is restored).
fn suspend_and_run<B: Backend + io::Write, F, T>(terminal: &mut Terminal<B>, f: F) -> Result<T>
where
    F: FnOnce(&mut Terminal<B>) -> Result<T>,
    B::Error: Send + Sync + 'static,
{
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    let res = f(terminal);

    enable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture
    )?;
    terminal.clear()?;
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_command_supports_quotes() {
        let (bin, args) = split_command(r#""/opt/My Editor/bin/edit" -n "--flag=value""#).unwrap();
        assert_eq!(bin, "/opt/My Editor/bin/edit");
        assert_eq!(args, vec!["-n", "--flag=value"]);
    }

    #[test]
    fn split_command_preserves_windows_backslashes() {
        let (bin, args) = split_command(r#"C:\Tools\editor.exe "C:\Program Files""#).unwrap();
        assert_eq!(bin, r#"C:\Tools\editor.exe"#);
        assert_eq!(args, vec![r#"C:\Program Files"#]);
    }

    #[test]
    fn split_command_rejects_unterminated_quote() {
        assert!(split_command(r#""editor"#).is_err());
    }

    #[test]
    fn split_command_rejects_empty() {
        assert!(split_command("   ").is_err());
    }

    #[test]
    fn osc7_uri_strips_windows_verbatim_prefix() {
        assert_eq!(
            osc7_uri(Path::new(r"\\?\C:\Users\me\my dir")),
            "file:///C%3A/Users/me/my%20dir"
        );
        assert_eq!(
            osc7_uri(Path::new("/home/me/my dir")),
            "file:///home/me/my%20dir"
        );
    }

    #[test]
    fn binary_sample_detection() {
        assert_eq!(
            filetype::detect_sample(Path::new("plain.txt"), b"plain utf-8 text\n"),
            filetype::FileKind::Text
        );
        assert_eq!(
            filetype::detect_sample(Path::new("image"), b"\x89PNG\r\n\x1a\n\0"),
            filetype::FileKind::Image
        );
        assert_eq!(
            filetype::detect_sample(Path::new("bin"), &[0xff, 0xfe, 0xfd]),
            filetype::FileKind::Binary
        );
    }
}
