use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::Sender;
use ignore::WalkBuilder;
use nucleo::pattern::{CaseMatching, Normalization};
use nucleo::{Config, Matcher, Nucleo, Utf32Str};

use crate::{event::AppEvent, filetype, tree::ScanOptions};

/// Data stored per item inside the nucleo index.
pub struct NodeHandle {
    pub generation: u64,
    pub name: String,
    pub rel_path: String,
    pub parent_rel: String,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub is_symlink: bool,
    pub path: PathBuf,
}

/// A pre-rendered snapshot of a single nucleo match, rebuilt on every tick.
#[derive(Debug, Clone)]
pub struct SearchMatch {
    pub indices: Vec<u32>,
    pub parent_indices: Vec<u32>,
    pub parent_rel: String,
    pub name: String,
    pub is_dir: bool,
    pub is_hidden: bool,
    pub is_symlink: bool,
    pub path: PathBuf,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchKind {
    Name,
    Path,
    Content,
}

pub struct Search {
    pub query: String,
    pub selected: usize,
    pub kind: SearchKind,
    /// True while the background walker thread is still running.
    pub indexing: bool,
    /// Pre-built list of matches for this frame (rebuilt by tick()).
    pub matches: Vec<SearchMatch>,
    nucleo: Nucleo<NodeHandle>,
    cancel: Arc<AtomicBool>,
    content_cancel: Arc<AtomicBool>,
    pending_content_search: Option<Instant>,
    /// Reusable fuzzy matcher for computing highlight indices.
    matcher: Matcher,
    /// Scratch buffer for highlight indices during rebuild.
    indices_buf: Vec<u32>,
    tx: Sender<AppEvent>,
    generation: u64,
    content_generation: u64,
    root: Option<PathBuf>,
    opts: ScanOptions,
}

impl Search {
    pub fn new(tx: Sender<AppEvent>) -> Self {
        let notify_tx = tx.clone();
        let notify: Arc<dyn Fn() + Sync + Send> = Arc::new(move || {
            notify_tx.send(AppEvent::SearchUpdate).ok();
        });
        let workers = thread::available_parallelism()
            .map(|n| n.get().clamp(2, 4))
            .unwrap_or(2) as u32;
        let nucleo = Nucleo::new(Config::DEFAULT.match_paths(), notify, None, workers);
        Self {
            query: String::new(),
            selected: 0,
            kind: SearchKind::Name,
            indexing: false,
            matches: Vec::new(),
            nucleo,
            cancel: Arc::new(AtomicBool::new(false)),
            content_cancel: Arc::new(AtomicBool::new(false)),
            pending_content_search: None,
            matcher: Matcher::new(Config::DEFAULT.match_paths()),
            indices_buf: Vec::new(),
            tx,
            generation: 0,
            content_generation: 0,
            root: None,
            opts: ScanOptions::default(),
        }
    }

    /// Cancel any running indexer, clear nucleo state, and start a fresh walk.
    pub fn start_indexing(&mut self, root: PathBuf, opts: ScanOptions) -> u64 {
        self.cancel.store(true, Ordering::Relaxed);
        self.root = Some(root.clone());
        self.opts = opts;
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        self.indexing = true;
        self.matches.clear();
        self.selected = 0;
        self.nucleo.restart(true);

        let injector = self.nucleo.injector();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let walker = WalkBuilder::new(&root)
                .hidden(!opts.show_hidden)
                .git_ignore(opts.respect_gitignore)
                .git_global(opts.respect_gitignore)
                .git_exclude(opts.respect_gitignore)
                .parents(opts.respect_gitignore)
                .require_git(false)
                .build();

            for result in walker {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let entry = match result {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                if entry.depth() == 0 {
                    continue; // skip root
                }
                let path = entry.path().to_path_buf();
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let rel_path = path
                    .strip_prefix(&root)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| name.clone());
                let parent_rel = path
                    .strip_prefix(&root)
                    .ok()
                    .and_then(|p| p.parent())
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let ft = entry.file_type();
                let is_dir = ft.map(|t| t.is_dir()).unwrap_or(false);
                let is_symlink = ft.map(|t| t.is_symlink()).unwrap_or(false);
                let is_hidden = name.starts_with('.');
                let handle = NodeHandle {
                    generation,
                    name,
                    rel_path,
                    parent_rel,
                    is_dir,
                    is_hidden,
                    is_symlink,
                    path,
                };
                injector.push(handle, |h, cols| {
                    cols[0] = h.name.as_str().into();
                    cols[1] = h.rel_path.as_str().into();
                });
            }
            drop(injector);
            tx.send(AppEvent::IndexDone(generation)).ok();
        });
        generation
    }

    /// Update the search query and reparse the nucleo pattern.
    pub fn set_query(&mut self, new_query: &str) {
        self.set_query_inner(new_query, false);
    }

    fn set_query_inner(&mut self, new_query: &str, force_full_reparse: bool) {
        let append = !force_full_reparse && new_query.starts_with(self.query.as_str());
        self.query = new_query.to_string();
        if self.kind == SearchKind::Content {
            self.schedule_content_search();
            self.selected = 0;
            return;
        }
        self.cancel_content_search();
        let name_query = if self.kind == SearchKind::Name {
            new_query
        } else {
            ""
        };
        let path_query = if self.kind == SearchKind::Path {
            new_query
        } else {
            ""
        };
        self.nucleo.pattern.reparse(
            0,
            name_query,
            CaseMatching::Smart,
            Normalization::Smart,
            append && self.kind == SearchKind::Name,
        );
        self.nucleo.pattern.reparse(
            1,
            path_query,
            CaseMatching::Smart,
            Normalization::Smart,
            append && self.kind == SearchKind::Path,
        );
        self.selected = 0;
    }

    pub fn cycle_kind(&mut self) {
        self.kind = match self.kind {
            SearchKind::Name => SearchKind::Path,
            SearchKind::Path => SearchKind::Content,
            SearchKind::Content => SearchKind::Name,
        };
        let query = self.query.clone();
        self.matches.clear();
        self.set_query_inner(&query, true);
        if self.kind == SearchKind::Content {
            // Switching directly into content search should start right away.
            self.pending_content_search = None;
            self.start_content_search();
        }
    }

    /// Modify the current query in-place while preserving the previous value for
    /// accurate incremental (`append`) detection.
    pub fn mutate_query(&mut self, f: impl FnOnce(&mut String)) {
        let mut q = self.query.clone();
        f(&mut q);
        self.set_query(&q);
    }

    /// Drive the nucleo worker for up to 10ms; returns true if the snapshot changed.
    pub fn tick(&mut self) -> bool {
        if self.kind == SearchKind::Content {
            return self.poll_pending_content_search();
        }
        let changed = self.nucleo.tick(10).changed;
        if changed {
            self.rebuild_matches();
        }
        changed
    }

    pub fn selected_match(&self) -> Option<&SearchMatch> {
        self.matches.get(self.selected)
    }

    pub fn move_selection(&mut self, delta: isize) {
        let len = self.matches.len() as isize;
        if len == 0 {
            return;
        }
        let new = (self.selected as isize + delta).clamp(0, len - 1);
        self.selected = new as usize;
    }

    pub fn cancel_indexing(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.content_cancel.store(true, Ordering::Relaxed);
    }

    fn cancel_content_search(&mut self) {
        self.content_cancel.store(true, Ordering::Relaxed);
        self.pending_content_search = None;
    }

    pub fn current_generation(&self) -> u64 {
        self.generation
    }

    /// Total number of items in the nucleo index (not just matches).
    pub fn nucleo_item_count(&self) -> u32 {
        self.nucleo.snapshot().item_count()
    }

    /// Rebuild self.matches from the current nucleo snapshot.
    fn rebuild_matches(&mut self) {
        self.matches.clear();
        if self.query.is_empty() {
            return;
        }

        // Phase 1: clone raw data out of the snapshot (releases the borrow before
        // we need &mut self.matcher and &mut self.indices_buf).
        let pat = self
            .nucleo
            .pattern
            .column_pattern(match self.kind {
                SearchKind::Name => 0,
                SearchKind::Path => 1,
                SearchKind::Content => 0,
            })
            .clone();
        let raw: Vec<(String, String, String, bool, bool, bool, PathBuf)> = {
            let snapshot = self.nucleo.snapshot();
            let count = (snapshot.matched_item_count() as usize).min(5000);
            (0..count as u32)
                .filter_map(|i| {
                    let item = snapshot.get_matched_item(i)?;
                    let h = item.data;
                    (h.generation == self.generation).then(|| {
                        (
                            h.name.clone(),
                            h.rel_path.clone(),
                            h.parent_rel.clone(),
                            h.is_dir,
                            h.is_hidden,
                            h.is_symlink,
                            h.path.clone(),
                        )
                    })
                })
                .collect()
        };

        // Phase 2: compute highlight indices with the cloned pattern.
        let mut text_buf = Vec::new();
        for (name, rel_path, parent_rel, is_dir, is_hidden, is_symlink, path) in raw {
            self.indices_buf.clear();
            text_buf.clear();
            let (indices, parent_indices) = match self.kind {
                SearchKind::Path => {
                    pat.indices(
                        Utf32Str::new(&rel_path, &mut text_buf),
                        &mut self.matcher,
                        &mut self.indices_buf,
                    );
                    split_path_indices(&parent_rel, &rel_path, &name, &self.indices_buf)
                }
                SearchKind::Name | SearchKind::Content => {
                    pat.indices(
                        Utf32Str::new(&name, &mut text_buf),
                        &mut self.matcher,
                        &mut self.indices_buf,
                    );
                    (self.indices_buf.clone(), Vec::new())
                }
            };
            self.matches.push(SearchMatch {
                indices,
                parent_indices,
                parent_rel,
                name,
                is_dir,
                is_hidden,
                is_symlink,
                path,
                detail: None,
            });
        }
    }

    fn schedule_content_search(&mut self) {
        self.content_cancel.store(true, Ordering::Relaxed);
        self.matches.clear();
        if self.query.trim().is_empty() {
            self.pending_content_search = None;
            self.indexing = false;
            return;
        }
        self.indexing = true;
        self.pending_content_search = Some(Instant::now() + Duration::from_millis(120));
    }

    fn poll_pending_content_search(&mut self) -> bool {
        if let Some(deadline) = self.pending_content_search
            && Instant::now() >= deadline
        {
            self.pending_content_search = None;
            self.start_content_search();
            return true;
        }
        false
    }

    fn start_content_search(&mut self) {
        self.content_cancel.store(true, Ordering::Relaxed);
        self.matches.clear();
        let query = self.query.trim().to_lowercase();
        if query.is_empty() {
            self.indexing = false;
            return;
        }
        let Some(root) = self.root.clone() else {
            self.indexing = false;
            return;
        };
        self.indexing = true;
        self.content_generation = self.content_generation.wrapping_add(1);
        let generation = self.content_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.content_cancel = cancel.clone();
        let opts = self.opts;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let matches = content_matches_cancelable(&root, opts, &query, 500, &cancel);
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(AppEvent::ContentSearchDone {
                    generation,
                    matches,
                });
            }
        });
    }

    pub fn accept_content_results(&mut self, generation: u64, matches: Vec<SearchMatch>) -> bool {
        if self.kind != SearchKind::Content || generation != self.content_generation {
            return false;
        }
        self.matches = matches;
        self.selected = self.selected.min(self.matches.len().saturating_sub(1));
        self.indexing = false;
        true
    }
}

fn split_path_indices(
    parent_rel: &str,
    rel_path: &str,
    name: &str,
    rel_indices: &[u32],
) -> (Vec<u32>, Vec<u32>) {
    if parent_rel.is_empty() {
        return (rel_indices.to_vec(), Vec::new());
    }
    let parent_chars = parent_rel.chars().count() as u32;
    let rel_chars = rel_path.chars().count() as u32;
    let name_chars = name.chars().count() as u32;
    let name_start = rel_chars.saturating_sub(name_chars);
    let mut parent_indices = Vec::new();
    let mut name_indices = Vec::new();
    for &idx in rel_indices {
        if idx < parent_chars {
            parent_indices.push(idx);
        } else if idx >= name_start {
            name_indices.push(idx - name_start);
        }
    }
    (name_indices, parent_indices)
}

pub fn content_matches(
    root: &Path,
    opts: ScanOptions,
    query: &str,
    limit: usize,
) -> Vec<SearchMatch> {
    let never = AtomicBool::new(false);
    content_matches_cancelable(root, opts, query, limit, &never)
}

fn content_matches_cancelable(
    root: &Path,
    opts: ScanOptions,
    query: &str,
    limit: usize,
    cancel: &AtomicBool,
) -> Vec<SearchMatch> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let walker = WalkBuilder::new(root)
        .hidden(!opts.show_hidden)
        .git_ignore(opts.respect_gitignore)
        .git_global(opts.respect_gitignore)
        .git_exclude(opts.respect_gitignore)
        .parents(opts.respect_gitignore)
        .require_git(false)
        .build();
    let mut out = Vec::new();
    for result in walker {
        if cancel.load(Ordering::Relaxed) || out.len() >= limit {
            break;
        }
        let Ok(entry) = result else {
            continue;
        };
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        if meta.len() > 1024 * 1024 {
            continue;
        }
        let Ok(mut file) = fs::File::open(path) else {
            continue;
        };
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() || buf.contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&buf) else {
            continue;
        };
        for (line_no, line) in text.lines().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if !line.to_lowercase().contains(&query) {
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let parent_rel = path
                .strip_prefix(root)
                .ok()
                .and_then(|p| p.parent())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            out.push(SearchMatch {
                indices: Vec::new(),
                parent_indices: Vec::new(),
                parent_rel,
                name,
                is_dir: false,
                is_hidden: path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with('.'))
                    .unwrap_or(false),
                is_symlink: ft.is_symlink(),
                path: path.to_path_buf(),
                detail: Some(format!(
                    "{}: {}",
                    line_no + 1,
                    filetype::sanitize_for_terminal(line.trim())
                )),
            });
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;
    use std::{
        fs,
        path::PathBuf,
        time::{Duration, Instant},
    };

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
        let d = std::env::temp_dir().join(format!("kudzu-search-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        TempDir(d)
    }

    #[test]
    fn fuzzy_finds_nested_file() {
        let root = tmp("nested");
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::write(root.join("src/deep/widget.rs"), "").unwrap();
        fs::write(root.join("README.md"), "").unwrap();

        let (tx, rx) = unbounded::<AppEvent>();
        let mut s = Search::new(tx);
        s.start_indexing(root.0.clone(), ScanOptions::default());
        s.set_query("widget");

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            s.tick();
            if !s.matches.is_empty() {
                break;
            }
            if Instant::now() > deadline {
                break;
            }
            let _ = rx.recv_timeout(Duration::from_millis(10));
        }
        assert!(!s.matches.is_empty(), "should find widget.rs");
        let m = s.selected_match().expect("should have a selection");
        assert!(m.path.ends_with("widget.rs"));
    }

    #[test]
    fn mutate_query_backspace_recovers_matches() {
        let root = tmp("backspace");
        fs::write(root.join("widget.rs"), "").unwrap();

        let (tx, rx) = unbounded::<AppEvent>();
        let mut s = Search::new(tx);
        s.start_indexing(root.0.clone(), ScanOptions::default());

        // Wait for index to complete.
        let deadline = Instant::now() + Duration::from_secs(2);
        while s.nucleo_item_count() == 0 && Instant::now() < deadline {
            s.tick();
            let _ = rx.recv_timeout(Duration::from_millis(10));
        }

        // Type a typo that filters out widget.rs, then backspace it.
        s.mutate_query(|q| q.push_str("widgetz"));
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            s.tick();
            let _ = rx.recv_timeout(Duration::from_millis(10));
            if s.matches.is_empty() {
                break;
            }
        }
        assert!(s.matches.is_empty());

        s.mutate_query(|q| {
            q.pop();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while s.matches.is_empty() && Instant::now() < deadline {
            s.tick();
            let _ = rx.recv_timeout(Duration::from_millis(10));
        }
        assert!(
            !s.matches.is_empty(),
            "backspacing typo should recover widget.rs match"
        );
    }

    #[test]
    fn indexing_generation_increments() {
        let root = tmp("generation");
        fs::write(root.join("file.txt"), "").unwrap();
        let (tx, _rx) = unbounded::<AppEvent>();
        let mut s = Search::new(tx);

        let first = s.start_indexing(root.0.clone(), ScanOptions::default());
        let second = s.start_indexing(root.0.clone(), ScanOptions::default());

        assert_ne!(first, second);
        assert_eq!(s.current_generation(), second);
    }

    #[test]
    fn empty_query_yields_no_matches() {
        let (tx, _rx) = unbounded::<AppEvent>();
        let s = Search::new(tx);
        assert_eq!(s.matches.len(), 0);
    }

    #[test]
    fn content_search_finds_text_file() {
        let root = tmp("content");
        fs::write(root.join("notes.txt"), "alpha\nneedle here\n").unwrap();
        fs::write(root.join("bin.dat"), b"\0needle").unwrap();
        let matches = content_matches(&root, ScanOptions::default(), "needle", 500);

        assert_eq!(matches.len(), 1);
        assert!(matches[0].path.ends_with("notes.txt"));
        assert!(matches[0].detail.as_deref().unwrap().contains("needle"));
    }

    #[test]
    fn split_path_indices_maps_parent_and_name() {
        let (name_idx, parent_idx) =
            split_path_indices("src/app", "src/app/ops.rs", "ops.rs", &[0, 4, 8, 9]);
        assert_eq!(parent_idx, vec![0, 4]);
        assert_eq!(name_idx, vec![0, 1]);
    }

    #[test]
    fn content_search_respects_cancel_flag() {
        let root = tmp("cancel");
        fs::write(root.join("notes.txt"), "needle\n").unwrap();
        let cancel = AtomicBool::new(true);
        let matches =
            content_matches_cancelable(&root, ScanOptions::default(), "needle", 500, &cancel);
        assert!(matches.is_empty());
    }
}
