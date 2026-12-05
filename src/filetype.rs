use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Directory,
    Text,
    Image,
    Pdf,
    Archive,
    Audio,
    Video,
    Binary,
    Special,
    Unknown,
}

impl FileKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::Text => "text",
            Self::Image => "image",
            Self::Pdf => "pdf",
            Self::Archive => "archive",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Binary => "binary",
            Self::Special => "special",
            Self::Unknown => "unknown",
        }
    }

    pub fn should_use_file_opener(self) -> bool {
        matches!(
            self,
            Self::Image | Self::Pdf | Self::Archive | Self::Audio | Self::Video | Self::Binary
        )
    }
}

pub fn detect_path(path: &Path) -> FileKind {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return FileKind::Unknown;
    };
    if meta.is_dir() {
        return FileKind::Directory;
    }
    if meta.file_type().is_symlink() {
        // Resolve the symlink target before attempting to open it; opening a
        // symlink to a FIFO or device node would block indefinitely.
        let Ok(target_meta) = fs::metadata(path) else {
            return FileKind::Unknown;
        };
        if target_meta.is_dir() {
            return FileKind::Directory;
        }
        if !target_meta.is_file() {
            return FileKind::Special;
        }
    } else if !meta.is_file() {
        return FileKind::Special;
    }
    let mut sample = [0; 8192];
    let Ok(mut file) = fs::File::open(path) else {
        return FileKind::Unknown;
    };
    let Ok(n) = file.read(&mut sample) else {
        return FileKind::Unknown;
    };
    detect_sample(path, &sample[..n])
}

pub fn detect_sample(path: &Path, sample: &[u8]) -> FileKind {
    if sample.starts_with(b"\x89PNG\r\n\x1a\n")
        || sample.starts_with(&[0xff, 0xd8, 0xff])
        || sample.starts_with(b"GIF87a")
        || sample.starts_with(b"GIF89a")
        || (sample.starts_with(b"RIFF") && sample.get(8..12) == Some(b"WEBP"))
        || is_bmp_header(sample)
    {
        return FileKind::Image;
    }
    if sample.starts_with(b"%PDF-") {
        return FileKind::Pdf;
    }
    if sample.starts_with(b"PK\x03\x04")
        || sample.starts_with(b"\x1f\x8b")
        || sample.starts_with(b"Rar!\x1a\x07")
        || sample.starts_with(b"7z\xbc\xaf\x27\x1c")
    {
        return FileKind::Archive;
    }
    if sample.starts_with(b"ID3")
        || sample.starts_with(b"OggS")
        || sample.starts_with(b"fLaC")
        || (sample.starts_with(b"RIFF") && sample.get(8..12) == Some(b"WAVE"))
    {
        return FileKind::Audio;
    }
    if sample.len() >= 12 && sample.get(4..8) == Some(b"ftyp") {
        let brand = &sample[8..12];
        if matches!(
            brand,
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"avif" | b"avis"
        ) {
            return FileKind::Image;
        }
        if matches!(brand, b"M4A " | b"M4B ") {
            return FileKind::Audio;
        }
        return FileKind::Video;
    }
    if sample.contains(&0) || !is_valid_utf8_prefix(sample) {
        return FileKind::Binary;
    }
    if extension_is_image(path) {
        return FileKind::Image;
    }
    if extension_is_media(path, &["pdf"]) {
        return FileKind::Pdf;
    }
    if extension_is_media(path, &["zip", "gz", "tgz", "tar", "rar", "7z", "bz2", "xz"]) {
        return FileKind::Archive;
    }
    if extension_is_media(path, &["mp3", "wav", "flac", "ogg", "m4a"]) {
        return FileKind::Audio;
    }
    if extension_is_media(path, &["mp4", "mkv", "mov", "webm", "avi"]) {
        return FileKind::Video;
    }
    FileKind::Text
}

fn is_bmp_header(sample: &[u8]) -> bool {
    // Standard BMP header is at least 14 bytes with 4 zero reserved bytes at 6..10.
    sample.len() >= 14 && sample.starts_with(b"BM") && sample[6..10] == [0, 0, 0, 0]
}

/// Returns true if `sample` is valid UTF-8, tolerating a truncated multi-byte
/// sequence at the very end of the buffer (e.g. an 8 KiB read boundary).
pub fn is_valid_utf8_prefix(sample: &[u8]) -> bool {
    match std::str::from_utf8(sample) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    }
}

/// Trim any incomplete trailing UTF-8 sequence caused by fixed-size buffer reads.
pub fn trim_incomplete_utf8_tail(sample: &[u8]) -> &[u8] {
    match std::str::from_utf8(sample) {
        Ok(_) => sample,
        Err(e) if e.error_len().is_none() => &sample[..e.valid_up_to()],
        Err(_) => sample,
    }
}

/// Strip or replace terminal control characters (ANSI ESC, CR, etc.) and expand
/// tabs so untrusted file contents or filenames cannot corrupt the TUI layout.
pub fn sanitize_for_terminal(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '\t' => out.push_str("    "),
            '\r' => {}
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

pub fn extension_is_image(path: &Path) -> bool {
    extension_is_media(
        path,
        &[
            "png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "ico", "tiff", "tif", "avif",
            "heic", "heif",
        ],
    )
}

fn extension_is_media(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .map(|e| exts.contains(&e.as_str()))
        .unwrap_or(false)
}

pub fn short_path(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

pub fn parent_dirs(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = paths
        .iter()
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_magic_bytes_before_extension() {
        assert_eq!(
            detect_sample(Path::new("noext"), b"\x89PNG\r\n\x1a\n"),
            FileKind::Image
        );
        assert_eq!(detect_sample(Path::new("doc"), b"%PDF-1.7"), FileKind::Pdf);
        assert_eq!(
            detect_sample(Path::new("zip"), b"PK\x03\x04"),
            FileKind::Archive
        );
    }

    #[test]
    fn detects_text_and_binary_samples() {
        assert_eq!(detect_sample(Path::new("a.txt"), b"hello"), FileKind::Text);
        assert_eq!(
            detect_sample(Path::new("a.bin"), b"\0hello"),
            FileKind::Binary
        );
    }

    #[test]
    fn truncated_utf8_tail_is_still_text() {
        // "中文" in UTF-8 is 6 bytes; truncate the second character mid-sequence.
        let bytes = "中文".as_bytes();
        let truncated = &bytes[..4];
        assert_eq!(
            detect_sample(Path::new("notes.md"), truncated),
            FileKind::Text
        );
        assert_eq!(trim_incomplete_utf8_tail(truncated), "中".as_bytes());
    }

    #[test]
    fn plain_text_starting_with_bm_is_not_bmp() {
        assert_eq!(
            detect_sample(Path::new("bm25.txt"), b"BM25 ranking algorithm notes"),
            FileKind::Text
        );
        let mut bmp = [0u8; 14];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&14u32.to_le_bytes());
        bmp[10..14].copy_from_slice(&14u32.to_le_bytes());
        assert_eq!(detect_sample(Path::new("noext"), &bmp), FileKind::Image);
    }

    #[test]
    fn sanitizes_terminal_control_characters() {
        assert_eq!(sanitize_for_terminal("a\tb\r\x1b[31mred"), "a    b [31mred");
    }
}
