use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    thread,
    time::SystemTime,
};

use crossbeam_channel::{Sender, unbounded};

use crate::{event::AppEvent, filetype};

#[derive(Debug, Clone)]
pub struct Preview {
    pub path: PathBuf,
    pub generation: u64,
    pub lines: Vec<String>,
    pub loading: bool,
}

struct PreviewJob {
    generation: u64,
    path: PathBuf,
}

#[derive(Default)]
pub struct PreviewState {
    pub current: Option<Preview>,
    generation: u64,
    /// Lazily-spawned single worker; requests that pile up are collapsed to the
    /// latest so fast scrolling doesn't spawn a thread (and blocking I/O) per row.
    worker: Option<Sender<PreviewJob>>,
}

impl PreviewState {
    pub fn request(&mut self, path: PathBuf, tx: Sender<AppEvent>) {
        if self
            .current
            .as_ref()
            .map(|p| p.path == path)
            .unwrap_or(false)
        {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.current = Some(Preview {
            path: path.clone(),
            generation,
            lines: vec!["loading...".to_string()],
            loading: true,
        });
        let worker = self.worker.get_or_insert_with(|| spawn_worker(tx));
        let _ = worker.send(PreviewJob { generation, path });
    }

    pub fn accept(&mut self, generation: u64, path: PathBuf, lines: Vec<String>) -> bool {
        let Some(current) = self.current.as_mut() else {
            return false;
        };
        if current.generation != generation || current.path != path {
            return false;
        }
        current.lines = lines;
        current.loading = false;
        true
    }

    /// Drop the cached preview so the next `request()` reloads from disk.
    pub fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.current = None;
    }
}

fn spawn_worker(tx: Sender<AppEvent>) -> Sender<PreviewJob> {
    let (job_tx, job_rx) = unbounded::<PreviewJob>();
    thread::spawn(move || {
        while let Ok(mut job) = job_rx.recv() {
            // Collapse any queued requests to the most recent one.
            while let Ok(newer) = job_rx.try_recv() {
                job = newer;
            }
            let lines = build_preview(&job.path, 120);
            if tx
                .send(AppEvent::PreviewReady {
                    generation: job.generation,
                    path: job.path,
                    lines,
                })
                .is_err()
            {
                break;
            }
        }
    });
    job_tx
}

pub fn build_preview(path: &Path, max_lines: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let name = filetype::sanitize_for_terminal(&filetype::short_path(path));
    lines.push(name);
    let Ok(sym_meta) = fs::symlink_metadata(path) else {
        lines.push("unreadable".to_string());
        return lines;
    };
    let is_symlink = sym_meta.file_type().is_symlink();
    let meta = if is_symlink {
        if let Ok(target) = fs::read_link(path) {
            lines.push(format!(
                "→ {}",
                filetype::sanitize_for_terminal(&target.display().to_string())
            ));
        }
        match fs::metadata(path) {
            Ok(m) => m,
            Err(_) => {
                lines.push("broken symlink".to_string());
                return lines;
            }
        }
    } else {
        sym_meta
    };
    let kind = filetype::detect_path(path);
    lines.push(format!("{} · {}", kind.label(), human_size(meta.len())));
    if let Ok(modified) = meta.modified()
        && let Ok(age) = modified.elapsed()
    {
        lines.push(format!("modified {} ago", human_duration(age.as_secs())));
    }
    if let Ok(created) = meta.created()
        && let Some(label) = system_time_label(created)
    {
        lines.push(format!("created {label}"));
    }
    lines.push(String::new());

    if meta.is_dir() {
        let mut dirs = 0usize;
        let mut files = 0usize;
        if let Ok(read_dir) = fs::read_dir(path) {
            for entry in read_dir.flatten().take(1000) {
                if entry.path().is_dir() {
                    dirs += 1;
                } else {
                    files += 1;
                }
            }
        }
        lines.push(format!("{dirs} dirs · {files} files"));
        return lines;
    }

    if !meta.is_file() {
        lines.push(format!("{} file", kind.label()));
        return lines;
    }
    if kind.should_use_file_opener() {
        lines.push(format!("{} content", kind.label()));
        return lines;
    }
    let mut file = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) => {
            lines.push("unreadable".to_string());
            return lines;
        }
    };
    let mut buf = vec![0; 32 * 1024];
    let n = match file.read(&mut buf) {
        Ok(n) => n,
        Err(_) => {
            lines.push("unreadable".to_string());
            return lines;
        }
    };
    buf.truncate(n);
    if filetype::detect_sample(path, &buf).should_use_file_opener() {
        lines.push("binary content".to_string());
        return lines;
    }
    let trimmed = filetype::trim_incomplete_utf8_tail(&buf);
    let text = String::from_utf8_lossy(trimmed);
    for line in text.lines().take(max_lines.saturating_sub(lines.len())) {
        lines.push(filetype::sanitize_for_terminal(line));
    }
    lines
}

fn system_time_label(time: SystemTime) -> Option<String> {
    time.elapsed()
        .ok()
        .map(|age| format!("{} ago", human_duration(age.as_secs())))
}

fn human_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "K", "M", "G", "T"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit + 1 < UNITS.len() {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{}{}", bytes, UNITS[0])
    } else {
        format!("{:.1}{}", v, UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tmp(tag: &str) -> TempDir {
        let d = std::env::temp_dir().join(format!("kudzu-preview-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        TempDir(d)
    }

    #[test]
    fn previews_text_without_binary_dump() {
        let root = tmp("text");
        let file = root.0.join("note.txt");
        fs::write(&file, "hello\nworld\n").unwrap();
        let lines = build_preview(&file, 20);
        assert!(lines.iter().any(|l| l == "hello"));
    }

    #[test]
    fn previews_binary_as_kind() {
        let root = tmp("bin");
        let file = root.0.join("image");
        fs::write(&file, b"\x89PNG\r\n\x1a\nmore").unwrap();
        let lines = build_preview(&file, 20);
        assert!(lines.iter().any(|l| l.contains("image content")));
    }

    #[test]
    fn previews_json_text_and_sanitizes_control_chars() {
        let root = tmp("json");
        let file = root.0.join("data.json");
        fs::write(&file, "{\n\t\"key\": \"\x1b[31mred\"\n}\n").unwrap();
        let lines = build_preview(&file, 20);
        assert!(lines.iter().any(|l| l.contains("\"key\"")));
        assert!(lines.iter().all(|l| !l.contains('\x1b')));
    }
}
