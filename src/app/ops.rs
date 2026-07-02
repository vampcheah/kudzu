use std::{
    fs,
    path::{Path, PathBuf},
    thread,
};

use anyhow::{Context, Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::prompt::{Prompt, PromptKind};
use super::{
    Action, App, Clipboard, ClipboardMode, ConflictPolicy, OperationProgress, OperationResult,
    UndoAction,
};
use crate::filetype;

impl App {
    /// Resolve the directory that should host a new file/folder, or that the
    /// "open in file manager" action should target. If a directory is
    /// selected, it's used directly; if a file is selected, its parent is
    /// used. Returns `None` if nothing sensible is available.
    pub(super) fn target_dir(&self) -> Option<PathBuf> {
        let idx = self.selected_node()?;
        let node = &self.tree.nodes[idx];
        if node.is_dir {
            Some(node.path.clone())
        } else {
            node.parent
                .map(|p| self.tree.nodes[p].path.clone())
                .or_else(|| node.path.parent().map(|p| p.to_path_buf()))
        }
    }

    pub(super) fn start_new_file(&mut self) {
        self.start_new(PromptKind::NewFile);
    }

    pub(super) fn start_new_folder(&mut self) {
        self.start_new(PromptKind::NewFolder);
    }

    fn start_new(&mut self, kind: PromptKind) {
        match self.target_dir() {
            Some(dir) => {
                self.input = Some(Prompt {
                    kind,
                    buffer: String::new(),
                    cursor: 0,
                    target: dir,
                });
            }
            None => self.flash("no target directory"),
        }
    }

    pub(super) fn start_rename(&mut self) {
        let idx = match self.selected_node() {
            Some(i) => i,
            None => {
                self.flash("nothing selected");
                return;
            }
        };
        if idx == 0 {
            self.flash("cannot rename the root");
            return;
        }
        let node = &self.tree.nodes[idx];
        let name = node.name.clone();
        let cursor = name.chars().count();
        self.input = Some(Prompt {
            kind: PromptKind::Rename,
            buffer: name,
            cursor,
            target: node.path.clone(),
        });
    }

    pub(super) fn start_delete(&mut self) {
        if !self.marked.is_empty() {
            self.input = Some(Prompt {
                kind: PromptKind::Delete,
                buffer: String::new(),
                cursor: 0,
                target: self.tree.root.clone(),
            });
            return;
        }
        let idx = match self.selected_node() {
            Some(i) => i,
            None => {
                self.flash("nothing selected");
                return;
            }
        };
        if idx == 0 {
            self.flash("cannot delete the root");
            return;
        }
        let node = &self.tree.nodes[idx];
        self.input = Some(Prompt {
            kind: PromptKind::Delete,
            buffer: String::new(),
            cursor: 0,
            target: node.path.clone(),
        });
    }

    pub(super) fn open_selected_in_filemanager(&mut self) -> Action {
        match self.target_dir() {
            Some(dir) => Action::OpenInFileManager(dir),
            None => {
                self.flash("no target directory");
                Action::None
            }
        }
    }

    pub(super) fn current_path(&self) -> Option<PathBuf> {
        match self.mode {
            super::Mode::Normal => {
                let idx = self.selected_node()?;
                Some(self.tree.nodes[idx].path.clone())
            }
            super::Mode::Search => self.search.selected_match().map(|m| m.path.clone()),
        }
    }

    pub(super) fn current_dir_for_paste(&self) -> Option<PathBuf> {
        match self.mode {
            super::Mode::Normal => self.target_dir(),
            super::Mode::Search => self
                .search
                .selected_match()
                .and_then(|m| {
                    if m.is_dir {
                        Some(m.path.clone())
                    } else {
                        m.path.parent().map(Path::to_path_buf)
                    }
                })
                .or_else(|| Some(self.tree.root.clone())),
        }
    }

    pub(super) fn selected_or_marked_paths(&self) -> Vec<PathBuf> {
        if !self.marked.is_empty() {
            let mut paths: Vec<PathBuf> = self.marked.iter().cloned().collect();
            paths.sort();
            return paths;
        }
        self.current_path().into_iter().collect()
    }

    pub(super) fn toggle_mark_current(&mut self) {
        let Some(path) = self.current_path() else {
            self.flash("nothing selected");
            return;
        };
        self.toggle_mark_path(path);
    }

    pub(super) fn toggle_mark_path(&mut self, path: PathBuf) {
        if self.marked.remove(&path) {
            self.flash(format!("unmarked {}", short_path(&path)));
        } else {
            self.marked.insert(path.clone());
            self.flash(format!("marked {}", short_path(&path)));
        }
        self.mark_anchor = Some(path);
    }

    pub(super) fn clear_marks(&mut self) {
        let count = self.marked.len();
        self.marked.clear();
        self.mark_anchor = None;
        self.flash(format!("cleared {count} marks"));
    }

    pub(super) fn mark_visible(&mut self) {
        if self.mode != super::Mode::Normal {
            self.flash("mark all is only available in tree mode");
            return;
        }
        for &idx in &self.tree.visible {
            if idx != 0 {
                self.marked.insert(self.tree.nodes[idx].path.clone());
            }
        }
        self.flash(format!("marked {}", self.marked.len()));
    }

    pub(super) fn mark_range_to_current(&mut self) {
        let Some(current) = self.current_path() else {
            self.flash("nothing selected");
            return;
        };
        let Some(anchor) = self.mark_anchor.clone() else {
            self.marked.insert(current.clone());
            self.mark_anchor = Some(current.clone());
            self.flash(format!("marked {}", short_path(&current)));
            return;
        };

        let paths = match self.mode {
            super::Mode::Normal => {
                let anchor_pos = self
                    .tree
                    .visible
                    .iter()
                    .position(|&idx| self.tree.nodes[idx].path == anchor);
                let current_pos = self
                    .tree
                    .visible
                    .iter()
                    .position(|&idx| self.tree.nodes[idx].path == current);
                match (anchor_pos, current_pos) {
                    (Some(a), Some(c)) => {
                        let (start, end) = if a <= c { (a, c) } else { (c, a) };
                        self.tree.visible[start..=end]
                            .iter()
                            .filter(|&&idx| idx != 0)
                            .map(|&idx| self.tree.nodes[idx].path.clone())
                            .collect::<Vec<_>>()
                    }
                    _ => {
                        self.mark_anchor = Some(current.clone());
                        self.marked.insert(current.clone());
                        self.flash("range anchor is no longer visible");
                        return;
                    }
                }
            }
            super::Mode::Search => {
                let anchor_pos = self.search.matches.iter().position(|m| m.path == anchor);
                let current_pos = self.search.matches.iter().position(|m| m.path == current);
                match (anchor_pos, current_pos) {
                    (Some(a), Some(c)) => {
                        let (start, end) = if a <= c { (a, c) } else { (c, a) };
                        self.search.matches[start..=end]
                            .iter()
                            .map(|m| m.path.clone())
                            .collect::<Vec<_>>()
                    }
                    _ => {
                        self.mark_anchor = Some(current.clone());
                        self.marked.insert(current.clone());
                        self.flash("range anchor is no longer in matches");
                        return;
                    }
                }
            }
        };

        let count = paths.len();
        self.marked.extend(paths);
        self.mark_anchor = Some(current);
        self.flash(format!("marked {count} item(s) in range"));
    }

    pub(super) fn invert_visible_marks(&mut self) {
        let paths = match self.mode {
            super::Mode::Normal => self
                .tree
                .visible
                .iter()
                .filter(|&&idx| idx != 0)
                .map(|&idx| self.tree.nodes[idx].path.clone())
                .collect::<Vec<_>>(),
            super::Mode::Search => self
                .search
                .matches
                .iter()
                .map(|m| m.path.clone())
                .collect::<Vec<_>>(),
        };
        if paths.is_empty() {
            self.flash("nothing to invert");
            return;
        }
        for path in paths {
            if !self.marked.remove(&path) {
                self.marked.insert(path);
            }
        }
        self.flash(format!("{} marked", self.marked.len()));
    }

    pub(super) fn mark_search_matches(&mut self) {
        if self.search.matches.is_empty() {
            self.flash("no search matches");
            return;
        }
        for m in &self.search.matches {
            self.marked.insert(m.path.clone());
        }
        self.flash(format!("marked {} match(es)", self.search.matches.len()));
    }

    pub(super) fn stage_clipboard(&mut self, mode: ClipboardMode) {
        let paths = self.selected_or_marked_paths();
        if paths.is_empty() {
            self.flash("nothing selected");
            return;
        }
        let count = paths.len();
        self.clipboard = Some(Clipboard { mode, paths });
        let verb = match mode {
            ClipboardMode::Copy => "copied",
            ClipboardMode::Move => "cut",
        };
        self.flash(format!("{verb} {count} item(s)"));
    }

    pub(super) fn paste_clipboard(&mut self) -> Result<()> {
        if self.operation.is_some() {
            self.flash("operation already running");
            return Ok(());
        }
        let Some(clipboard) = self.clipboard.clone() else {
            self.flash("clipboard empty");
            return Ok(());
        };
        let Some(target_dir) = self.current_dir_for_paste() else {
            self.flash("no paste target");
            return Ok(());
        };
        if !target_dir.is_dir() {
            self.flash("paste target is not a directory");
            return Ok(());
        }
        let tx = self.tx.clone();
        let policy = self.conflict_policy;
        let label = match clipboard.mode {
            ClipboardMode::Copy => "copy",
            ClipboardMode::Move => "move",
        }
        .to_string();
        self.operation = Some(OperationProgress {
            label: label.clone(),
            done: 0,
            total: clipboard.paths.len(),
            current: None,
        });
        thread::spawn(move || {
            let result = run_paste_operation(label, clipboard, target_dir, policy, tx.clone());
            let _ = tx.send(crate::event::AppEvent::OperationDone(result));
        });
        Ok(())
    }

    pub(super) fn cycle_conflict_policy(&mut self) {
        self.conflict_policy = match self.conflict_policy {
            ConflictPolicy::Rename => ConflictPolicy::Skip,
            ConflictPolicy::Skip => ConflictPolicy::Overwrite,
            ConflictPolicy::Overwrite => ConflictPolicy::Rename,
        };
        self.flash(format!("conflicts: {}", self.conflict_policy.label()));
    }

    pub(super) fn add_bookmark(&mut self) {
        let dir = self
            .current_dir_for_paste()
            .unwrap_or_else(|| self.tree.root.clone());
        if !self.bookmarks.contains(&dir) {
            self.bookmarks.push(dir.clone());
        }
        self.flash(format!("bookmarked {}", dir.display()));
    }

    pub(super) fn jump_bookmark(&mut self) -> Result<()> {
        if self.bookmarks.is_empty() {
            self.flash("no bookmarks");
            return Ok(());
        }
        let dir = self.bookmarks.remove(0);
        self.bookmarks.push(dir.clone());
        self.replace_root(dir.clone())?;
        self.selected = 0;
        self.flash(format!("root: {}", dir.display()));
        Ok(())
    }

    pub(super) fn undo_last(&mut self) -> Result<()> {
        let Some(undo) = self.undo.take() else {
            self.flash("nothing to undo");
            return Ok(());
        };
        match undo {
            UndoAction::Move { pairs } => {
                let mut changed = Vec::new();
                for (from, to) in pairs {
                    if let Some(parent) = from.parent() {
                        changed.push(parent.to_path_buf());
                    }
                    if let Some(parent) = to.parent() {
                        changed.push(parent.to_path_buf());
                    }
                    fs::rename(&from, &to).with_context(|| {
                        format!("undo move {} to {}", from.display(), to.display())
                    })?;
                }
                refresh_dirs(self, changed);
                self.flash("undo complete");
            }
            UndoAction::Delete { paths } => {
                let mut changed = Vec::new();
                for path in paths {
                    if let Some(parent) = path.parent() {
                        changed.push(parent.to_path_buf());
                    }
                    // Recoverable: send to trash rather than hard-deleting, to
                    // match the delete command and keep undo reversible.
                    if path.exists() {
                        trash::delete(&path)
                            .with_context(|| format!("undo delete {}", path.display()))?;
                    }
                }
                refresh_dirs(self, changed);
                self.flash("undo complete");
            }
        }
        Ok(())
    }

    pub(super) fn start_command(&mut self) {
        self.input = Some(Prompt {
            kind: PromptKind::Command,
            buffer: String::new(),
            cursor: 0,
            target: self.tree.root.clone(),
        });
    }

    pub(super) fn cancel_prompt(&mut self) {
        self.input = None;
    }

    pub(super) fn on_key_prompt(&mut self, key: KeyEvent) -> Result<Action> {
        let prompt = match self.input.as_mut() {
            Some(p) => p,
            None => return Ok(Action::None),
        };
        if prompt.kind == PromptKind::Delete {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => return self.confirm_prompt(),
                _ => {
                    self.cancel_prompt();
                    self.flash("trash cancelled");
                }
            }
            return Ok(Action::None);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('c') if ctrl || key.code == KeyCode::Esc => {
                self.cancel_prompt();
                return Ok(Action::None);
            }
            KeyCode::Enter => return self.confirm_prompt(),
            KeyCode::Left | KeyCode::Char('b') if key.code == KeyCode::Left || ctrl => {
                prompt.move_left()
            }
            KeyCode::Right | KeyCode::Char('f') if key.code == KeyCode::Right || ctrl => {
                prompt.move_right()
            }
            KeyCode::Home | KeyCode::Char('a') if key.code == KeyCode::Home || ctrl => {
                prompt.move_home()
            }
            KeyCode::End | KeyCode::Char('e') if key.code == KeyCode::End || ctrl => {
                prompt.move_end()
            }
            KeyCode::Backspace => prompt.delete_before(),
            KeyCode::Delete => prompt.delete_at(),
            KeyCode::Char('w') if ctrl => prompt.delete_word_before(),
            KeyCode::Char('u') if ctrl => prompt.kill_to_start(),
            KeyCode::Char(c) => prompt.insert_char(c),
            _ => {}
        }
        Ok(Action::None)
    }

    pub(super) fn confirm_prompt(&mut self) -> Result<Action> {
        let prompt = match self.input.take() {
            Some(p) => p,
            None => return Ok(Action::None),
        };
        if prompt.kind == PromptKind::Delete {
            return self.perform_delete(&prompt.target);
        }
        if prompt.kind == PromptKind::Command {
            return self.execute_command(prompt.buffer.trim());
        }
        let name = prompt.buffer.trim().to_string();
        if name.is_empty() {
            self.flash("cancelled: empty name");
            return Ok(Action::None);
        }
        if name.contains('/') || name.contains('\\') {
            self.flash("name may not contain path separators");
            return Ok(Action::None);
        }

        match prompt.kind {
            PromptKind::NewFile => {
                let new_path = prompt.target.join(&name);
                if new_path.exists() {
                    self.flash(format!("exists: {}", name));
                    return Ok(Action::None);
                }
                if let Err(e) = fs::File::create(&new_path) {
                    self.flash(format!("create failed: {}", e));
                    return Ok(Action::None);
                }
                self.post_mutation(&prompt.target, Some(&new_path));
                self.flash(format!("created {}", name));
            }
            PromptKind::NewFolder => {
                let new_path = prompt.target.join(&name);
                if new_path.exists() {
                    self.flash(format!("exists: {}", name));
                    return Ok(Action::None);
                }
                if let Err(e) = fs::create_dir(&new_path) {
                    self.flash(format!("mkdir failed: {}", e));
                    return Ok(Action::None);
                }
                self.post_mutation(&prompt.target, Some(&new_path));
                self.flash(format!("created {}/", name));
            }
            PromptKind::Delete => unreachable!("handled above"),
            PromptKind::Command => unreachable!("handled above"),
            PromptKind::Rename => {
                let parent = match prompt.target.parent() {
                    Some(p) => p.to_path_buf(),
                    None => {
                        self.flash("cannot rename: no parent");
                        return Ok(Action::None);
                    }
                };
                if prompt
                    .target
                    .file_name()
                    .map(|s| s == name.as_str())
                    .unwrap_or(false)
                {
                    return Ok(Action::None);
                }
                let new_path = parent.join(&name);
                if new_path.exists() {
                    self.flash(format!("exists: {}", name));
                    return Ok(Action::None);
                }
                if let Err(e) = fs::rename(&prompt.target, &new_path) {
                    self.flash(format!("rename failed: {}", e));
                    return Ok(Action::None);
                }
                self.undo = Some(UndoAction::Move {
                    pairs: vec![(new_path.clone(), prompt.target.clone())],
                });
                self.post_mutation(&parent, Some(&new_path));
                self.flash(format!("renamed → {}", name));
            }
        }
        Ok(Action::None)
    }

    fn execute_command(&mut self, command: &str) -> Result<Action> {
        let mut parts = command.split_whitespace();
        match parts.next().unwrap_or("") {
            "" => self.flash("cancelled"),
            "q" | "quit" => self.should_quit = true,
            "help" => self.show_help = true,
            "rescan" | "r" => {
                self.tree.rescan()?;
                self.flash("rescanned");
            }
            "copy" | "yank" => self.stage_clipboard(ClipboardMode::Copy),
            "cut" => self.stage_clipboard(ClipboardMode::Move),
            "paste" => self.paste_clipboard()?,
            "mark" => match parts.next() {
                None => self.toggle_mark_current(),
                Some("visible") | Some("all") => {
                    if self.mode == super::Mode::Search {
                        self.mark_search_matches();
                    } else {
                        self.mark_visible();
                    }
                }
                Some("matches") => self.mark_search_matches(),
                Some("range") => self.mark_range_to_current(),
                Some("invert") => self.invert_visible_marks(),
                Some(other) => self.flash(format!("unknown mark command: {other}")),
            },
            "invert" => self.invert_visible_marks(),
            "clear" => self.clear_marks(),
            "bookmark" => self.add_bookmark(),
            "jump" => self.jump_bookmark()?,
            "undo" => self.undo_last()?,
            "conflict" => match parts.next() {
                Some("rename") => self.conflict_policy = ConflictPolicy::Rename,
                Some("skip") => self.conflict_policy = ConflictPolicy::Skip,
                Some("overwrite") => self.conflict_policy = ConflictPolicy::Overwrite,
                _ => self.cycle_conflict_policy(),
            },
            "open" => {
                if let Some(path) = self.current_path() {
                    return Ok(Action::OpenInEditor(path));
                }
            }
            other => self.flash(format!("unknown command: {other}")),
        }
        Ok(Action::None)
    }

    pub(super) fn perform_delete(&mut self, target: &Path) -> Result<Action> {
        let targets = if self.marked.is_empty() {
            vec![target.to_path_buf()]
        } else {
            let mut paths: Vec<PathBuf> = self.marked.iter().cloned().collect();
            paths.sort();
            paths
        };
        let parent = match targets.first().and_then(|p| p.parent()) {
            Some(p) => p.to_path_buf(),
            None => {
                self.flash("cannot delete: no parent");
                return Ok(Action::None);
            }
        };
        let name = targets[0]
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| targets[0].display().to_string());
        let prev_pos = self.selected;
        for path in &targets {
            if let Err(e) = trash::delete(path) {
                self.flash(format!("trash failed: {}", e));
                return Ok(Action::None);
            }
        }
        self.marked.clear();
        self.post_mutation(&parent, None);
        if !self.tree.visible.is_empty() {
            self.selected = prev_pos.min(self.tree.visible.len() - 1);
        } else {
            self.selected = 0;
        }
        if targets.len() == 1 {
            self.flash(format!("moved to trash: {}", name));
        } else {
            self.flash(format!("moved {} items to trash", targets.len()));
        }
        Ok(Action::None)
    }

    /// After creating/renaming on disk, refresh the affected directory and
    /// place the selection on the new node when possible.
    pub(super) fn post_mutation(&mut self, parent_dir: &Path, select_path: Option<&PathBuf>) {
        if let Some(parent_idx) = self
            .tree
            .find_by_path(parent_dir)
            .filter(|&idx| self.tree.nodes[idx].is_dir && !self.tree.nodes[idx].expanded)
            && let Err(e) = self.tree.expand(parent_idx)
        {
            self.flash(format!("expand failed: {}", e));
            return;
        }
        if let Err(e) = self.tree.refresh_dir(parent_dir) {
            self.flash(format!("refresh failed: {}", e));
            return;
        }
        self.tree.rebuild_visible();
        if let Some(path) = select_path
            && let Some(node_idx) = self.tree.find_by_path(path)
            && let Some(pos) = self.tree.visible.iter().position(|&i| i == node_idx)
        {
            self.selected = pos;
        }
        if self.selected >= self.tree.visible.len() {
            self.selected = self.tree.visible.len().saturating_sub(1);
        }
    }
}

fn short_path(path: &Path) -> String {
    filetype::short_path(path)
}

fn unique_destination(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "copy".to_string());
    let ext = path.extension().map(|e| e.to_string_lossy().into_owned());
    for i in 1.. {
        let name = match &ext {
            Some(ext) if !ext.is_empty() => format!("{stem} copy {i}.{ext}"),
            _ => format!("{stem} copy {i}"),
        };
        let candidate = parent.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("unbounded loop returns")
}

fn run_paste_operation(
    label: String,
    clipboard: Clipboard,
    target_dir: PathBuf,
    policy: ConflictPolicy,
    tx: crossbeam_channel::Sender<crate::event::AppEvent>,
) -> OperationResult {
    let total = clipboard.paths.len();
    let mut errors = Vec::new();
    let mut undo_pairs = Vec::new();
    let mut copied_paths = Vec::new();
    let mut changed_dirs = vec![target_dir.clone()];
    let mut moved_paths = Vec::new();
    for (i, src) in clipboard.paths.iter().enumerate() {
        let _ = tx.send(crate::event::AppEvent::OperationProgress(
            OperationProgress {
                label: label.clone(),
                done: i,
                total,
                current: Some(src.clone()),
            },
        ));
        let Some(name) = src.file_name() else {
            errors.push(format!("cannot paste {}", src.display()));
            continue;
        };
        // Refuse to paste a directory into itself or one of its descendants:
        // the copy would recurse into the destination it is creating and fill
        // the disk.
        if target_dir == *src || target_dir.starts_with(src) {
            errors.push(format!("{}: cannot paste into itself", src.display()));
            continue;
        }
        let Some((dest, overwrite)) = resolve_destination(&target_dir.join(name), policy) else {
            continue;
        };
        let res = place(src, &dest, clipboard.mode, overwrite);
        match res {
            Ok(()) => {
                copied_paths.push(dest.clone());
                if clipboard.mode == ClipboardMode::Move {
                    moved_paths.push(src.clone());
                    undo_pairs.push((dest, src.clone()));
                    if let Some(parent) = src.parent() {
                        changed_dirs.push(parent.to_path_buf());
                    }
                }
            }
            Err(e) => errors.push(format!("{}: {}", src.display(), e)),
        }
    }
    let _ = tx.send(crate::event::AppEvent::OperationProgress(
        OperationProgress {
            label: label.clone(),
            done: total,
            total,
            current: None,
        },
    ));
    changed_dirs.sort();
    changed_dirs.dedup();
    let undo = match clipboard.mode {
        ClipboardMode::Copy if !copied_paths.is_empty() => Some(UndoAction::Delete {
            paths: copied_paths,
        }),
        ClipboardMode::Move if !undo_pairs.is_empty() => {
            Some(UndoAction::Move { pairs: undo_pairs })
        }
        _ => None,
    };
    OperationResult {
        label,
        changed_dirs,
        moved_paths,
        undo,
        errors,
    }
}

/// Resolve where a pasted item should land. Returns the destination and
/// whether an existing entry there must be replaced. Does not touch the disk —
/// removal of the old entry is deferred to `place` so a failed copy never
/// destroys the existing destination first.
fn resolve_destination(path: &Path, policy: ConflictPolicy) -> Option<(PathBuf, bool)> {
    if !path.exists() {
        return Some((path.to_path_buf(), false));
    }
    match policy {
        ConflictPolicy::Rename => Some((unique_destination(path), false)),
        ConflictPolicy::Skip => None,
        ConflictPolicy::Overwrite => Some((path.to_path_buf(), true)),
    }
}

/// Copy or move `src` to `dest`. When `overwrite` and `dest` already exists,
/// the new data is staged into a temp sibling first, and the old destination
/// is only sent to the trash once the staged copy is in place — so an
/// interrupted paste can never leave the destination destroyed.
fn place(src: &Path, dest: &Path, mode: ClipboardMode, overwrite: bool) -> Result<()> {
    let write_to = |target: &Path| -> Result<()> {
        match mode {
            ClipboardMode::Copy => copy_path(src, target),
            ClipboardMode::Move => fs::rename(src, target).or_else(|_| {
                copy_path(src, target)?;
                remove_path(src)
            }),
        }
    };

    if overwrite && dest.exists() {
        let tmp = temp_sibling(dest);
        write_to(&tmp)?;
        // Recoverable: the replaced entry goes to the trash, not a hard delete.
        if let Err(e) = trash::delete(dest) {
            let _ = remove_path(&tmp);
            return Err(anyhow::anyhow!("trash {}: {}", dest.display(), e));
        }
        fs::rename(&tmp, dest).inspect_err(|_| {
            let _ = remove_path(&tmp);
        })?;
        Ok(())
    } else {
        write_to(dest)
    }
}

/// A sibling path of `dest` that does not yet exist, used as a staging target.
fn temp_sibling(dest: &Path) -> PathBuf {
    let base_name = dest
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("kudzu"));
    for i in 0.. {
        let mut name = base_name.to_os_string();
        name.push(format!(".kudzu-tmp{i}"));
        let candidate = dest.with_file_name(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("unbounded loop returns")
}

fn copy_path(src: &Path, dest: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.is_dir() {
        fs::create_dir(dest)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_path(&entry.path(), &dest.join(entry.file_name()))?;
        }
    } else if meta.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let target = fs::read_link(src)?;
            std::os::unix::fs::symlink(target, dest)?;
        }
        #[cfg(not(unix))]
        {
            fs::copy(src, dest)?;
        }
    } else if meta.is_file() {
        fs::copy(src, dest)?;
    } else {
        bail!("unsupported file type: {}", src.display());
    }
    Ok(())
}

fn refresh_dirs(app: &mut App, dirs: Vec<PathBuf>) {
    let mut dirs = dirs;
    dirs.sort();
    dirs.dedup();
    for dir in dirs {
        let _ = app.tree.refresh_dir(&dir);
    }
    app.tree.rebuild_visible();
    app.drain_watch();
}

fn remove_path(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kudzu-ops-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn resolve_destination_respects_policy() {
        let root = tmp("resolve");
        let missing = root.join("new.txt");
        assert_eq!(
            resolve_destination(&missing, ConflictPolicy::Overwrite),
            Some((missing.clone(), false))
        );

        let existing = root.join("have.txt");
        fs::write(&existing, "x").unwrap();
        assert_eq!(resolve_destination(&existing, ConflictPolicy::Skip), None);
        assert_eq!(
            resolve_destination(&existing, ConflictPolicy::Overwrite),
            Some((existing.clone(), true))
        );
        let (renamed, overwrite) = resolve_destination(&existing, ConflictPolicy::Rename).unwrap();
        assert!(!overwrite);
        assert!(!renamed.exists());
        assert_ne!(renamed, existing);
    }

    #[test]
    fn paste_into_self_is_refused_not_runaway() {
        // A directory pasted into itself must error out immediately rather than
        // recursing into the copy it creates and filling the disk.
        let root = tmp("self");
        let dir = root.join("proj");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("a.txt"), "hello").unwrap();

        let (tx, _rx) = unbounded();
        let clipboard = Clipboard {
            mode: ClipboardMode::Copy,
            paths: vec![dir.clone()],
        };
        let result = run_paste_operation(
            "copy".into(),
            clipboard,
            dir.clone(),
            ConflictPolicy::Rename,
            tx,
        );
        assert_eq!(result.errors.len(), 1);
        assert!(result.errors[0].contains("into itself"));
        // Nothing new should have been created inside the directory.
        let entries = fs::read_dir(&dir).unwrap().count();
        assert_eq!(entries, 1);
    }

    #[test]
    fn temp_sibling_is_unique_and_nonexistent() {
        let root = tmp("tmpsib");
        let dest = root.join("file.txt");
        fs::write(&dest, "x").unwrap();
        let sib = temp_sibling(&dest);
        assert!(!sib.exists());
        assert_eq!(sib.parent(), dest.parent());
    }
}
