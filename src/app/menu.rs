use std::path::PathBuf;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use super::prompt::{Prompt, PromptKind};
use super::{Action, App};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuItem {
    NewFolder,
    NewFile,
    Rename,
    Delete,
    ToggleMark,
    MarkRange,
    InvertMarks,
    OpenFile,
    OpenFolder,
}

impl MenuItem {
    pub fn label(self) -> &'static str {
        match self {
            MenuItem::NewFolder => "New Folder",
            MenuItem::NewFile => "New File",
            MenuItem::Rename => "Rename",
            MenuItem::Delete => "Move to Trash",
            MenuItem::ToggleMark => "Mark / Unmark",
            MenuItem::MarkRange => "Mark Range",
            MenuItem::InvertMarks => "Invert Visible Marks",
            MenuItem::OpenFile => "Open File",
            MenuItem::OpenFolder => "Open Folder",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ContextMenu {
    /// Full path of the tree node the menu targets. `None` when the right-click
    /// landed on empty space — in that case actions operate on the tree root.
    /// Storing a path (rather than a Vec index) keeps the menu safe across
    /// asynchronous tree refreshes.
    pub target: Option<PathBuf>,
    pub items: Vec<MenuItem>,
    pub selected: usize,
    pub anchor: (u16, u16),
}

impl App {
    pub(super) fn menu_target_dir(&self, target: Option<&PathBuf>) -> PathBuf {
        match target.and_then(|p| self.tree.find_by_path(p)) {
            Some(idx) => {
                let node = &self.tree.nodes[idx];
                if node.is_dir {
                    node.path.clone()
                } else {
                    node.parent
                        .map(|p| self.tree.nodes[p].path.clone())
                        .unwrap_or_else(|| self.tree.root.clone())
                }
            }
            None => target
                .and_then(|p| {
                    if p.is_dir() {
                        Some(p.clone())
                    } else {
                        p.parent().map(|parent| parent.to_path_buf())
                    }
                })
                .unwrap_or_else(|| self.tree.root.clone()),
        }
    }

    pub(super) fn open_context_menu(&mut self, anchor: (u16, u16), target: Option<PathBuf>) {
        let mut items = vec![MenuItem::NewFolder, MenuItem::NewFile];
        let target_node = target
            .as_deref()
            .and_then(|p| self.tree.find_by_path(p))
            .filter(|&idx| idx != 0);
        match target_node {
            Some(idx) => {
                items.push(MenuItem::ToggleMark);
                items.push(MenuItem::MarkRange);
                items.push(MenuItem::InvertMarks);
                items.push(MenuItem::Rename);
                items.push(MenuItem::Delete);
                if self.tree.nodes[idx].is_dir {
                    items.push(MenuItem::OpenFolder);
                } else {
                    items.push(MenuItem::OpenFile);
                }
            }
            None => {
                items.push(MenuItem::InvertMarks);
                items.push(MenuItem::OpenFolder);
            }
        }
        self.menu = Some(ContextMenu {
            target,
            items,
            selected: 0,
            anchor,
        });
    }

    pub(super) fn on_key_menu(&mut self, key: KeyEvent) -> Result<Action> {
        let menu = match self.menu.as_mut() {
            Some(m) => m,
            None => return Ok(Action::None),
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.menu = None,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.menu = None,
            KeyCode::Up | KeyCode::Char('w') | KeyCode::Char('k') if menu.selected > 0 => {
                menu.selected -= 1;
            }
            KeyCode::Down | KeyCode::Char('s') | KeyCode::Char('j')
                if menu.selected + 1 < menu.items.len() =>
            {
                menu.selected += 1;
            }
            KeyCode::Enter => {
                let item = menu.items[menu.selected];
                let target = menu.target.clone();
                self.menu = None;
                return self.execute_menu_item(item, target);
            }
            _ => {}
        }
        Ok(Action::None)
    }

    pub(super) fn execute_menu_item(
        &mut self,
        item: MenuItem,
        target: Option<PathBuf>,
    ) -> Result<Action> {
        match item {
            MenuItem::NewFile | MenuItem::NewFolder => {
                let kind = if item == MenuItem::NewFile {
                    PromptKind::NewFile
                } else {
                    PromptKind::NewFolder
                };
                let dir = self.menu_target_dir(target.as_ref());
                self.input = Some(Prompt {
                    kind,
                    buffer: String::new(),
                    cursor: 0,
                    target: dir,
                });
            }
            MenuItem::Rename => {
                let Some(idx) = target
                    .as_deref()
                    .and_then(|p| self.tree.find_by_path(p))
                    .filter(|&i| i != 0)
                else {
                    self.flash("item no longer exists");
                    return Ok(Action::None);
                };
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
            MenuItem::Delete => {
                let Some(path) = target.filter(|p| p != &self.tree.root) else {
                    self.flash("cannot delete the root");
                    return Ok(Action::None);
                };
                if self.tree.find_by_path(&path).is_none() {
                    self.flash("item no longer exists");
                    return Ok(Action::None);
                }
                let kind = if self.marked.contains(&path) {
                    PromptKind::DeleteMarked
                } else {
                    PromptKind::Delete
                };
                self.input = Some(Prompt {
                    kind,
                    buffer: String::new(),
                    cursor: 0,
                    target: path,
                });
            }
            MenuItem::ToggleMark => {
                if let Some(path) = target
                    && path != self.tree.root
                {
                    if self.tree.find_by_path(&path).is_some() {
                        self.toggle_mark_path(path);
                    } else {
                        self.flash("item no longer exists");
                    }
                }
            }
            MenuItem::MarkRange => self.mark_range_to_current(),
            MenuItem::InvertMarks => self.invert_visible_marks(),
            MenuItem::OpenFile => {
                let Some(idx) = target.as_deref().and_then(|p| self.tree.find_by_path(p)) else {
                    self.flash("item no longer exists");
                    return Ok(Action::None);
                };
                let node = &self.tree.nodes[idx];
                if !node.is_dir {
                    return Ok(Action::OpenInEditor(node.path.clone()));
                }
            }
            MenuItem::OpenFolder => {
                let dir = self.menu_target_dir(target.as_ref());
                return Ok(Action::OpenInFileManager(dir));
            }
        }
        Ok(Action::None)
    }

    pub(super) fn on_mouse_menu(&mut self, m: MouseEvent) -> Result<Action> {
        let rect = match self.menu_rect {
            Some(r) => r,
            None => {
                self.menu = None;
                return Ok(Action::None);
            }
        };
        let inside = m.column >= rect.x
            && m.column < rect.x + rect.width
            && m.row >= rect.y
            && m.row < rect.y + rect.height;
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if !inside {
                    self.menu = None;
                    return Ok(Action::None);
                }
                let row_in = m.row.saturating_sub(rect.y) as i32 - 1;
                if let Some(menu) = self.menu.as_mut()
                    && row_in >= 0
                    && (row_in as usize) < menu.items.len()
                {
                    let item = menu.items[row_in as usize];
                    let target = menu.target.clone();
                    self.menu = None;
                    return self.execute_menu_item(item, target);
                }
            }
            MouseEventKind::Down(_) => {
                self.menu = None;
            }
            MouseEventKind::Moved if inside => {
                let row_in = m.row.saturating_sub(rect.y) as i32 - 1;
                if let Some(menu) = self.menu.as_mut()
                    && row_in >= 0
                    && (row_in as usize) < menu.items.len()
                {
                    menu.selected = row_in as usize;
                }
            }
            _ => {}
        }
        Ok(Action::None)
    }
}
