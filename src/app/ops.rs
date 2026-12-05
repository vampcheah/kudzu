use std::{
    fs,
    path::{Path, PathBuf},
    thread,
};

use anyhow::{Result, bail};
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
        self.marked.remove(&self.tree.root);
        if !self.marked.is_empty() {
            self.input = Some(Prompt {
                kind: PromptKind::DeleteMarked,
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
        if path == self.tree.root {
            self.flash("cannot mark the root");
            return;
        }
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
            if current == self.tree.root {
                self.flash("cannot mark the root");
                return;
            }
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
                        if current != self.tree.root {
                            self.mark_anchor = Some(current.clone());
                            self.marked.insert(current);
                        }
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
        let mut paths = self.selected_or_marked_paths();
        let had_any = !paths.is_empty();
        paths.retain(|p| p != &self.tree.root);
        if paths.is_empty() {
            if had_any {
                self.flash("cannot copy or cut the root");
            } else {
                self.flash("nothing selected");
            }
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

    pub(super) fn paste_clipboard(&mut self) {
        if self.operation.is_some() {
            self.flash("operation already running");
            return;
        }
        let Some(clipboard) = self.clipboard.clone() else {
            self.flash("clipboard empty");
            return;
        };
        let Some(target_dir) = self.current_dir_for_paste() else {
            self.flash("no paste target");
            return;
        };
        if !target_dir.is_dir() {
            self.flash("paste target is not a directory");
            return;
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

    pub(super) fn jump_bookmark(&mut self) -> Action {
        if self.bookmarks.is_empty() {
            self.flash("no bookmarks");
            return Action::None;
        }
        let dir = self.bookmarks.remove(0);
        if !dir.is_dir() {
            self.flash(format!("bookmark missing: {}", dir.display()));
            return Action::None;
        }
        self.bookmarks.push(dir.clone());
        if let Err(e) = self.replace_root(dir.clone()) {
            self.flash(format!("bookmark failed: {e}"));
            return Action::None;
        }
        self.selected = 0;
        self.preview.invalidate();
        self.flash(format!("root: {}", dir.display()));
        Action::RootChanged
    }

    pub(super) fn undo_last(&mut self) {
        let Some(undo) = self.undo.take() else {
            self.flash("nothing to undo");
            return;
        };
        match undo {
            UndoAction::Move { pairs } => {
                let mut changed = Vec::new();
                let mut errors = Vec::new();
                for (from, to) in pairs {
                    if let Some(parent) = from.parent() {
                        changed.push(parent.to_path_buf());
                    }
                    if let Some(parent) = to.parent() {
                        changed.push(parent.to_path_buf());
                    }
                    if !path_exists(&from) {
                        errors.push(format!("missing {}", from.display()));
                        continue;
                    }
                    if path_exists(&to) {
                        errors.push(format!("destination exists: {}", to.display()));
                        continue;
                    }
                    if let Err(e) = move_path(&from, &to) {
                        errors.push(format!("undo move {}: {e}", from.display()));
                    }
                }
                refresh_dirs(self, changed);
                if errors.is_empty() {
                    self.flash("undo complete");
                } else {
                    self.flash(format!("undo failed: {}", errors[0]));
                }
            }
            UndoAction::Delete { paths } => {
                let mut changed = Vec::new();
                let mut errors = Vec::new();
                for path in paths {
                    if let Some(parent) = path.parent() {
                        changed.push(parent.to_path_buf());
                    }
                    // Recoverable: send to trash rather than hard-deleting, to
                    // match the delete command and keep undo reversible.
                    if path_exists(&path)
                        && let Err(e) = trash::delete(&path)
                    {
                        errors.push(format!("undo delete {}: {e}", path.display()));
                    }
                }
                refresh_dirs(self, changed);
                if errors.is_empty() {
                    self.flash("undo complete");
                } else {
                    self.flash(format!("undo failed: {}", errors[0]));
                }
            }
        }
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
        if matches!(prompt.kind, PromptKind::Delete | PromptKind::DeleteMarked) {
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
            return self.perform_delete_paths(vec![prompt.target]);
        }
        if prompt.kind == PromptKind::DeleteMarked {
            let mut paths: Vec<PathBuf> = self.marked.iter().cloned().collect();
            paths.sort();
            return self.perform_delete_paths(paths);
        }
        if prompt.kind == PromptKind::Command {
            return self.execute_command(prompt.buffer.trim());
        }
        let name = prompt.buffer.trim().to_string();
        if let Err(reason) = validate_entry_name(&name) {
            self.flash(reason);
            return Ok(Action::None);
        }

        match prompt.kind {
            PromptKind::NewFile => {
                let new_path = prompt.target.join(&name);
                if path_exists(&new_path) {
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
                if path_exists(&new_path) {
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
            PromptKind::Delete | PromptKind::DeleteMarked => unreachable!("handled above"),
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
                if path_exists(&new_path) {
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
            "rescan" | "r" => match self.tree.rescan() {
                Ok(()) => {
                    self.selected = self.selected.min(self.tree.visible.len().saturating_sub(1));
                    self.preview.invalidate();
                    self.flash("rescanned");
                }
                Err(e) => self.flash(format!("rescan failed: {e}")),
            },
            "copy" | "yank" => self.stage_clipboard(ClipboardMode::Copy),
            "cut" => self.stage_clipboard(ClipboardMode::Move),
            "paste" => self.paste_clipboard(),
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
            "jump" => return Ok(self.jump_bookmark()),
            "undo" => self.undo_last(),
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

    pub(super) fn perform_delete_paths(&mut self, mut targets: Vec<PathBuf>) -> Result<Action> {
        targets.retain(|p| p != &self.tree.root);
        if targets.is_empty() {
            self.flash("cannot delete the root");
            return Ok(Action::None);
        }
        let prev_pos = self.selected;
        let mut deleted = Vec::new();
        let mut changed_dirs = Vec::new();
        let mut errors = Vec::new();
        for path in targets {
            match trash::delete(&path) {
                Ok(()) => {
                    if let Some(parent) = path.parent() {
                        changed_dirs.push(parent.to_path_buf());
                    }
                    self.marked.remove(&path);
                    deleted.push(path);
                }
                Err(e) => errors.push(format!("{}: {}", short_path(&path), e)),
            }
        }
        if !changed_dirs.is_empty() {
            refresh_dirs(self, changed_dirs);
            if !self.tree.visible.is_empty() {
                self.selected = prev_pos.min(self.tree.visible.len() - 1);
            } else {
                self.selected = 0;
            }
        }
        if errors.is_empty() {
            if deleted.len() == 1 {
                self.flash(format!("moved to trash: {}", short_path(&deleted[0])));
            } else {
                self.flash(format!("moved {} items to trash", deleted.len()));
            }
        } else if deleted.is_empty() {
            self.flash(format!("trash failed: {}", errors[0]));
        } else {
            self.flash(format!(
                "trashed {}, {} failed",
                deleted.len(),
                errors.len()
            ));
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
        self.preview.invalidate();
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

fn validate_entry_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("cancelled: empty name");
    }
    if name == "." || name == ".." {
        return Err("invalid entry name");
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err("name may not contain path separators");
    }
    Ok(())
}

/// True if an entry exists at `path`, including broken symlinks.
fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn is_same_or_descendant(src: &Path, target_dir: &Path) -> bool {
    if target_dir == src || target_dir.starts_with(src) {
        return true;
    }
    if let (Ok(c_src), Ok(c_target)) = (fs::canonicalize(src), fs::canonicalize(target_dir)) {
        return c_target == c_src || c_target.starts_with(&c_src);
    }
    false
}

fn paths_refer_to_same_entry(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca == cb;
    }
    false
}

fn unique_destination(path: &Path) -> PathBuf {
    if !path_exists(path) {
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
        if !path_exists(&candidate) {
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
        if is_same_or_descendant(src, &target_dir) {
            errors.push(format!("{}: cannot paste into itself", src.display()));
            continue;
        }
        let Some((dest, overwrite)) = resolve_destination(&target_dir.join(name), policy) else {
            continue;
        };
        if paths_refer_to_same_entry(src, &dest) {
            // Moving or overwriting an entry onto itself is a no-op; never
            // stage-and-trash it (which would destroy the only copy).
            continue;
        }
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
    if !path_exists(path) {
        return Some((path.to_path_buf(), false));
    }
    match policy {
        ConflictPolicy::Rename => Some((unique_destination(path), false)),
        ConflictPolicy::Skip => None,
        ConflictPolicy::Overwrite => Some((path.to_path_buf(), true)),
    }
}

fn move_path(src: &Path, dest: &Path) -> Result<()> {
    fs::rename(src, dest).or_else(|_| {
        copy_path(src, dest)?;
        remove_path(src)
    })
}

/// Copy or move `src` to `dest`. When `overwrite` and `dest` already exists,
/// the new data is staged into a temp sibling first, and the old destination
/// is only sent to the trash once the staged copy is in place — so an
/// interrupted paste can never destroy either `src` or `dest`.
fn place(src: &Path, dest: &Path, mode: ClipboardMode, overwrite: bool) -> Result<()> {
    if paths_refer_to_same_entry(src, dest) {
        return Ok(());
    }
    if overwrite && path_exists(dest) {
        let tmp = temp_sibling(dest);
        match mode {
            ClipboardMode::Copy => {
                copy_path(src, &tmp)?;
                if let Err(e) = trash::delete(dest) {
                    let _ = remove_path(&tmp);
                    return Err(anyhow::anyhow!("trash {}: {}", dest.display(), e));
                }
                fs::rename(&tmp, dest).inspect_err(|_| {
                    let _ = remove_path(&tmp);
                })?;
                Ok(())
            }
            ClipboardMode::Move => {
                // Fast path: same-filesystem rename to staging sibling. On
                // failure later we restore `tmp -> src` instead of deleting it.
                if fs::rename(src, &tmp).is_ok() {
                    if let Err(e) = trash::delete(dest) {
                        let _ = fs::rename(&tmp, src);
                        return Err(anyhow::anyhow!("trash {}: {}", dest.display(), e));
                    }
                    if let Err(e) = fs::rename(&tmp, dest) {
                        let _ = fs::rename(&tmp, src);
                        return Err(anyhow::anyhow!(
                            "rename {} to {}: {}",
                            tmp.display(),
                            dest.display(),
                            e
                        ));
                    }
                    Ok(())
                } else {
                    // Cross-filesystem fallback: keep `src` intact until `dest`
                    // has been replaced cleanly.
                    copy_path(src, &tmp)?;
                    if let Err(e) = trash::delete(dest) {
                        let _ = remove_path(&tmp);
                        return Err(anyhow::anyhow!("trash {}: {}", dest.display(), e));
                    }
                    if let Err(e) = fs::rename(&tmp, dest) {
                        let _ = remove_path(&tmp);
                        return Err(e.into());
                    }
                    remove_path(src)
                }
            }
        }
    } else {
        match mode {
            ClipboardMode::Copy => copy_path(src, dest),
            ClipboardMode::Move => move_path(src, dest),
        }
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
        if !path_exists(&candidate) {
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
    if app.selected >= app.tree.visible.len() {
        app.selected = app.tree.visible.len().saturating_sub(1);
    }
    app.preview.invalidate();
}

fn remove_path(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)?;
    } else {
        #[cfg(windows)]
        {
            if meta.file_type().is_symlink()
                && fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
            {
                fs::remove_dir(path)?;
                return Ok(());
            }
        }
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crossbeam_channel::unbounded;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    impl std::ops::Deref for TempDir {
        type Target = PathBuf;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    fn tmp(tag: &str) -> TempDir {
        let d = std::env::temp_dir().join(format!("kudzu-ops-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        TempDir(d)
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
    fn move_overwrite_onto_self_does_not_destroy_file() {
        let root = tmp("move-self-overwrite");
        let file = root.join("important.txt");
        fs::write(&file, "precious data").unwrap();

        let (tx, _rx) = unbounded();
        let clipboard = Clipboard {
            mode: ClipboardMode::Move,
            paths: vec![file.clone()],
        };
        let result = run_paste_operation(
            "move".into(),
            clipboard,
            root.0.clone(),
            ConflictPolicy::Overwrite,
            tx,
        );
        assert!(result.errors.is_empty());
        assert_eq!(fs::read_to_string(&file).unwrap(), "precious data");
    }

    #[test]
    fn root_cannot_be_marked_or_cut() {
        let root = tmp("no-mark-root");
        fs::write(root.join("a.txt"), "x").unwrap();
        let (tx, _rx) = unbounded();
        let mut app = App::new(root.0.clone(), Config::default(), tx).unwrap();
        // Selection starts on root (index 0).
        app.selected = 0;
        app.toggle_mark_current();
        assert!(app.marked.is_empty());

        app.mark_range_to_current();
        assert!(app.marked.is_empty());

        app.stage_clipboard(ClipboardMode::Move);
        assert!(app.clipboard.is_none());

        app.start_delete();
        assert!(app.input.is_none());
    }

    #[test]
    fn search_mode_accepts_all_letters_without_triggering_actions() {
        let root = tmp("search-typing");
        fs::write(root.join("proxy_view.txt"), "x").unwrap();
        let (tx, _rx) = unbounded();
        let mut app = App::new(root.0.clone(), Config::default(), tx).unwrap();
        app.enter_search();

        for ch in ['v', 'S', 'I', 'A', 'y', 'x', 'p'] {
            let key = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);
            app.on_key(key).unwrap();
        }
        assert_eq!(app.search.query, "vSIAyxp");
        assert!(app.marked.is_empty());
        assert!(app.clipboard.is_none());
        assert!(app.operation.is_none());
    }

    #[test]
    fn context_menu_handles_deleted_target_safely() {
        let root = tmp("menu-refresh");
        let file = root.join("gone.txt");
        fs::write(&file, "x").unwrap();
        let (tx, _rx) = unbounded();
        let mut app = App::new(root.0.clone(), Config::default(), tx).unwrap();
        app.open_context_menu((1, 1), Some(file.clone()));

        // Simulate external deletion & async tree refresh while menu is open.
        fs::remove_file(&file).unwrap();
        app.on_fs_changed(vec![root.0.clone()]);

        // Executing Rename on the stale menu target must not panic.
        let target = app.menu.take().and_then(|m| m.target);
        app.execute_menu_item(super::super::menu::MenuItem::Rename, target)
            .unwrap();
        assert!(app.input.is_none());
        assert!(app.status.contains("no longer exists"));
    }

    #[test]
    fn validate_entry_name_rejects_dot_and_separators() {
        assert!(validate_entry_name("").is_err());
        assert!(validate_entry_name(".").is_err());
        assert!(validate_entry_name("..").is_err());
        assert!(validate_entry_name("a/b").is_err());
        assert!(validate_entry_name("a\\b").is_err());
        assert!(validate_entry_name("ok.txt").is_ok());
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
