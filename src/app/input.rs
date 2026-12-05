use anyhow::Result;
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::time::{Duration, Instant};

use super::{Action, App, ClipboardMode, Mode};
use crate::{config::DoubleClick, ui::HELP_PAGES_LEN};

impl App {
    pub(super) fn on_key_normal(&mut self, key: KeyEvent) -> Result<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('q') if !ctrl && !alt => self.should_quit = true,
            KeyCode::Char('c') if ctrl => self.should_quit = true,
            KeyCode::Down | KeyCode::Char('s') if !ctrl && !alt => self.tree_move(1),
            KeyCode::Up | KeyCode::Char('w') if !ctrl && !alt => self.tree_move(-1),
            KeyCode::Char('d') if ctrl => self.tree_move(10),
            KeyCode::Char('u') if ctrl => self.tree_move(-10),
            KeyCode::PageDown => self.tree_move(10),
            KeyCode::PageUp => self.tree_move(-10),
            KeyCode::Home | KeyCode::Char('g') if !ctrl && !alt => self.selected = 0,
            KeyCode::End | KeyCode::Char('G') if !ctrl && !alt && !self.tree.visible.is_empty() => {
                self.selected = self.tree.visible.len() - 1;
            }
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right | KeyCode::Char('l')
                if !ctrl && !alt =>
            {
                if let Some(idx) = self.selected_node() {
                    if self.tree.nodes[idx].is_dir {
                        if let Err(e) = self.toggle_and_reselect(idx) {
                            self.flash(format!("expand failed: {e}"));
                        }
                    } else if key.code == KeyCode::Enter {
                        return self.activate_selected();
                    }
                }
            }
            KeyCode::Left | KeyCode::Char('u') if !ctrl && !alt => {
                if let Some(idx) = self.selected_node() {
                    if idx == 0 {
                        match self.ascend_root() {
                            Ok(Some(new_root)) => {
                                self.flash(format!("root: {}", new_root.display()));
                                return Ok(Action::RootChanged);
                            }
                            Ok(None) => self.flash("already at filesystem root"),
                            Err(e) => self.flash(format!("ascend failed: {e}")),
                        }
                    } else if self.tree.nodes[idx].is_dir && self.tree.nodes[idx].expanded {
                        if let Err(e) = self.toggle_and_reselect(idx) {
                            self.flash(format!("collapse failed: {e}"));
                        }
                    } else if let Some(parent) = self.tree.nodes[idx].parent
                        && let Some(pos) = self.tree.visible.iter().position(|&i| i == parent)
                    {
                        self.selected = pos;
                    }
                }
            }
            KeyCode::Char('f') if !ctrl && !alt => match self.descend_root() {
                Ok(Some(new_root)) => {
                    self.flash(format!("root: {}", new_root.display()));
                    return Ok(Action::RootChanged);
                }
                Ok(None) => self.flash("select a subdirectory to focus"),
                Err(e) => self.flash(format!("focus failed: {e}")),
            },
            KeyCode::Char('o') if !ctrl && !alt => {
                if let Some(idx) = self.selected_node()
                    && !self.tree.nodes[idx].is_dir
                {
                    return Ok(Action::OpenInEditor(self.tree.nodes[idx].path.clone()));
                }
            }
            KeyCode::Char('n') if !ctrl && !alt => self.start_new_file(),
            KeyCode::Char('N') if !ctrl && !alt => self.start_new_folder(),
            KeyCode::Char('R') if !ctrl && !alt => self.start_rename(),
            KeyCode::Char('D') if !ctrl && !alt => self.start_delete(),
            KeyCode::Char('v') if !ctrl && !alt => self.toggle_mark_current(),
            KeyCode::Char('S') if !ctrl && !alt => self.mark_range_to_current(),
            KeyCode::Char('I') if !ctrl && !alt => self.invert_visible_marks(),
            KeyCode::Char('V') if !ctrl && !alt => self.clear_marks(),
            KeyCode::Char('A') if !ctrl && !alt => self.mark_visible(),
            KeyCode::Char('y') if !ctrl && !alt => self.stage_clipboard(ClipboardMode::Copy),
            KeyCode::Char('x') if !ctrl && !alt => self.stage_clipboard(ClipboardMode::Move),
            KeyCode::Char('p') if !ctrl && !alt => self.paste_clipboard(),
            KeyCode::Char('z') if !ctrl && !alt => self.undo_last(),
            KeyCode::Char('C') if !ctrl && !alt => self.cycle_conflict_policy(),
            KeyCode::Char('m') if !ctrl && !alt => self.add_bookmark(),
            KeyCode::Char('\'') if !ctrl && !alt => return Ok(self.jump_bookmark()),
            KeyCode::Char('M') if !ctrl && !alt => return Ok(self.open_selected_in_filemanager()),
            KeyCode::Char(':') if !ctrl && !alt => self.start_command(),
            KeyCode::Char('/') if !ctrl && !alt => self.enter_search(),
            KeyCode::Char('h') if !ctrl && !alt => self.show_help = true,
            KeyCode::Char('.') if !ctrl && !alt => {
                self.tree.opts.show_hidden = !self.tree.opts.show_hidden;
                if let Err(e) = self.tree.rescan() {
                    self.flash(format!("rescan failed: {e}"));
                    return Ok(Action::None);
                }
                self.selected = self.selected.min(self.tree.visible.len().saturating_sub(1));
                self.preview.invalidate();
                self.flash(if self.tree.opts.show_hidden {
                    "hidden files: shown"
                } else {
                    "hidden files: hidden"
                });
            }
            KeyCode::Char('i') if !ctrl && !alt => {
                self.tree.opts.respect_gitignore = !self.tree.opts.respect_gitignore;
                if let Err(e) = self.tree.rescan() {
                    self.flash(format!("rescan failed: {e}"));
                    return Ok(Action::None);
                }
                self.selected = self.selected.min(self.tree.visible.len().saturating_sub(1));
                self.preview.invalidate();
                self.flash(if self.tree.opts.respect_gitignore {
                    "gitignore: respected"
                } else {
                    "gitignore: disabled"
                });
            }
            KeyCode::Char('r') if !ctrl && !alt => {
                if let Err(e) = self.tree.rescan() {
                    self.flash(format!("rescan failed: {e}"));
                    return Ok(Action::None);
                }
                self.selected = self.selected.min(self.tree.visible.len().saturating_sub(1));
                self.preview.invalidate();
                self.flash("rescanned");
            }
            _ => {}
        }
        Ok(Action::None)
    }

    pub(super) fn on_key_search(&mut self, key: KeyEvent) -> Result<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => self.exit_search(),
            KeyCode::Enter => return self.activate_selected(),
            KeyCode::Char('o') if ctrl => {
                if let Some(path) = self.search.selected_match().map(|m| m.path.clone()) {
                    self.exit_search();
                    if let Some(node_idx) = self.tree.ensure_loaded(&path) {
                        self.reveal(node_idx);
                    }
                }
            }
            KeyCode::Char('v') if alt => self.toggle_mark_current(),
            KeyCode::Char('t') if ctrl => self.toggle_mark_current(),
            KeyCode::Char('s') | KeyCode::Char('S') if alt => self.mark_range_to_current(),
            KeyCode::Char('i') | KeyCode::Char('I') if alt => self.invert_visible_marks(),
            KeyCode::Char('a') | KeyCode::Char('A') if alt || ctrl => self.mark_search_matches(),
            KeyCode::Char('y') | KeyCode::Char('Y') if alt || ctrl => {
                self.stage_clipboard(ClipboardMode::Copy)
            }
            KeyCode::Char('x') | KeyCode::Char('X') if alt || ctrl => {
                self.stage_clipboard(ClipboardMode::Move)
            }
            KeyCode::Char('p') | KeyCode::Char('P') if alt || ctrl => self.paste_clipboard(),
            KeyCode::Tab => {
                self.search.cycle_kind();
                self.flash(format!("search: {:?}", self.search.kind).to_lowercase());
            }
            KeyCode::Down => self.search.move_selection(1),
            KeyCode::Up => self.search.move_selection(-1),
            KeyCode::PageDown => self.search.move_selection(10),
            KeyCode::PageUp => self.search.move_selection(-10),
            KeyCode::Backspace => self.search.mutate_query(|q| {
                q.pop();
            }),
            KeyCode::Char('c') if ctrl => self.exit_search(),
            KeyCode::Char('w') if ctrl => {
                self.search.mutate_query(|q| {
                    while matches!(q.chars().last(), Some(c) if c.is_whitespace()) {
                        q.pop();
                    }
                    while matches!(q.chars().last(), Some(c) if !c.is_whitespace()) {
                        q.pop();
                    }
                });
            }
            KeyCode::Char(c) if !ctrl && !alt => self.search.mutate_query(|q| q.push(c)),
            _ => {}
        }
        Ok(Action::None)
    }

    pub(super) fn on_key(&mut self, key: KeyEvent) -> Result<Action> {
        if key.kind == KeyEventKind::Release {
            return Ok(Action::None);
        }
        if self.show_help {
            match key.code {
                KeyCode::Tab => {
                    self.help_tab = (self.help_tab + 1) % HELP_PAGES_LEN;
                }
                KeyCode::BackTab => {
                    self.help_tab = (self.help_tab + HELP_PAGES_LEN - 1) % HELP_PAGES_LEN;
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.should_quit = true;
                }
                _ => {
                    self.show_help = false;
                }
            }
            return Ok(Action::None);
        }
        if self.input.is_some() {
            return self.on_key_prompt(key);
        }
        if self.menu.is_some() {
            return self.on_key_menu(key);
        }
        match self.mode {
            Mode::Normal => self.on_key_normal(key),
            Mode::Search => self.on_key_search(key),
        }
    }

    pub(super) fn on_mouse(&mut self, m: MouseEvent) -> Result<Action> {
        if self.menu.is_some() {
            return self.on_mouse_menu(m);
        }
        let area = match self.list_area {
            Some(a) => a,
            None => return Ok(Action::None),
        };
        let inside = m.column >= area.x
            && m.column < area.x + area.width
            && m.row >= area.y
            && m.row < area.y + area.height;

        match m.kind {
            MouseEventKind::ScrollDown if inside => {
                self.move_in_current_mode(3);
            }
            MouseEventKind::ScrollUp if inside => {
                self.move_in_current_mode(-3);
            }
            MouseEventKind::Down(MouseButton::Right) if inside && self.mode == Mode::Normal => {
                let row_offset = (m.row - area.y) as usize;
                let target_row = self.list_scroll + row_offset;
                let target = if target_row < self.tree.visible.len() {
                    self.selected = target_row;
                    let idx = self.tree.visible[target_row];
                    Some(self.tree.nodes[idx].path.clone())
                } else {
                    None
                };
                self.open_context_menu((m.column, m.row), target);
            }
            MouseEventKind::Down(MouseButton::Left) if inside => {
                let row_offset = (m.row - area.y) as usize;
                let target_row = self.list_scroll + row_offset;

                let now = Instant::now();
                let is_double = matches!(self.last_click, Some((t, col, row))
                    if row == m.row
                        && col.abs_diff(m.column) <= 1
                        && now.duration_since(t) < Duration::from_millis(400));
                self.last_click = Some((now, m.column, m.row));

                match self.mode {
                    Mode::Normal => {
                        if target_row < self.tree.visible.len() {
                            self.selected = target_row;
                            if is_double {
                                return self.activate_selected();
                            }
                        }
                    }
                    Mode::Search => {
                        if target_row < self.search.matches.len() {
                            self.search.selected = target_row;
                            if is_double {
                                return self.activate_selected();
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(Action::None)
    }

    pub(super) fn move_in_current_mode(&mut self, delta: isize) {
        match self.mode {
            Mode::Normal => self.tree_move(delta),
            Mode::Search => self.search.move_selection(delta),
        }
    }

    fn toggle_and_reselect(&mut self, idx: usize) -> Result<()> {
        self.tree.toggle_expand(idx)?;
        if let Some(pos) = self.tree.visible.iter().position(|&i| i == idx) {
            self.selected = pos;
        }
        Ok(())
    }

    /// Activate handler for double-click. Files honor `cfg.double_click`;
    /// directories always toggle expansion (matching the normal Enter flow).
    pub(super) fn activate_selected(&mut self) -> Result<Action> {
        let file_action = |path: std::path::PathBuf, dc: &DoubleClick| -> Action {
            match dc {
                DoubleClick::Editor => Action::OpenInEditor(path),
                DoubleClick::Gui => Action::OpenInGui(path),
            }
        };
        match self.mode {
            Mode::Normal => {
                if let Some(idx) = self.selected_node() {
                    if self.tree.nodes[idx].is_dir {
                        self.toggle_and_reselect(idx)?;
                    } else {
                        return Ok(file_action(
                            self.tree.nodes[idx].path.clone(),
                            &self.cfg.double_click,
                        ));
                    }
                }
            }
            Mode::Search => {
                if let Some(m) = self.search.selected_match() {
                    let is_dir = m.is_dir;
                    let path = m.path.clone();
                    self.exit_search();
                    if is_dir {
                        if let Some(node_idx) = self.tree.find_by_path(&path) {
                            let _ = self.tree.expand(node_idx);
                            self.tree.rebuild_visible();
                            if let Some(pos) = self.tree.visible.iter().position(|&i| i == node_idx)
                            {
                                self.selected = pos;
                            }
                        }
                    } else {
                        return Ok(file_action(path, &self.cfg.double_click));
                    }
                }
            }
        }
        Ok(Action::None)
    }
}
