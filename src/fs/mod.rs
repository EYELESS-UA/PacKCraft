//! Navigation of the local filesystem and of the virtual filesystem inside an archive.

pub mod ops;
pub mod vfs;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::core::error::{ArchiveError, Result};
use crate::core::looks_like_archive;

/// Where the file panel is pointing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    /// List of drives ("This PC").
    Drives,
    Dir(PathBuf),
    /// A folder inside an archive (`inner` uses `/`, empty = root).
    Archive { file: PathBuf, inner: String },
}

impl Location {
    pub fn display(&self) -> String {
        match self {
            Location::Drives => String::new(),
            Location::Dir(p) => p.display().to_string(),
            Location::Archive { file, inner } => {
                let sep = std::path::MAIN_SEPARATOR;
                if inner.is_empty() {
                    format!("{}{sep}", file.display())
                } else {
                    format!(
                        "{}{sep}{}{sep}",
                        file.display(),
                        inner.replace('/', &sep.to_string())
                    )
                }
            }
        }
    }

    /// Location one level up.
    pub fn parent(&self) -> Option<Location> {
        match self {
            Location::Drives => None,
            Location::Dir(p) => match p.parent() {
                Some(parent) => Some(Location::Dir(parent.to_path_buf())),
                None if cfg!(windows) => Some(Location::Drives),
                None => None,
            },
            Location::Archive { file, inner } => {
                if inner.is_empty() {
                    file.parent().map(|p| Location::Dir(p.to_path_buf()))
                } else {
                    Some(Location::Archive {
                        file: file.clone(),
                        inner: crate::core::names::entry_parent(inner).to_owned(),
                    })
                }
            }
        }
    }

    /// Parse a path typed into the address bar, including paths that go
    /// through an archive (`C:\Docs\a.7z\folder`).
    pub fn parse(text: &str) -> Option<Location> {
        let text = text.trim().trim_matches('"');
        if text.is_empty() {
            return Some(Location::Drives);
        }
        let path = PathBuf::from(text);
        if path.is_dir() {
            return Some(Location::Dir(path));
        }
        // Walk up until an existing file is found: that's the archive.
        let mut cur = path.clone();
        let mut rest: Vec<String> = Vec::new();
        loop {
            if cur.is_file() {
                rest.reverse();
                return Some(Location::Archive {
                    file: cur,
                    inner: rest.join("/"),
                });
            }
            let name = cur.file_name()?.to_string_lossy().into_owned();
            rest.push(name);
            cur = cur.parent()?.to_path_buf();
        }
    }
}

/// Kind of a row in the file table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowTarget {
    Parent,
    Drive(PathBuf),
    Fs(PathBuf),
    /// Full in-archive path.
    Entry(String),
}

/// One row of the file table.
#[derive(Clone, Debug)]
pub struct Row {
    pub name: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub packed: Option<u64>,
    pub kind: String,
    pub modified: Option<SystemTime>,
    pub attributes: String,
    pub crc32: Option<u32>,
    pub encrypted: bool,
    pub target: RowTarget,
}

impl Row {
    pub fn parent() -> Row {
        Row {
            name: "..".into(),
            is_dir: true,
            size: None,
            packed: None,
            kind: String::new(),
            modified: None,
            attributes: String::new(),
            crc32: None,
            encrypted: false,
            target: RowTarget::Parent,
        }
    }

    pub fn is_parent(&self) -> bool {
        self.target == RowTarget::Parent
    }

    pub fn is_archive(&self) -> bool {
        !self.is_dir && looks_like_archive(Path::new(&self.name))
    }
}

/// Human readable type of a file by extension.
pub fn kind_of(name: &str, is_dir: bool) -> String {
    if is_dir {
        return tr!("Папка", "Folder").into();
    }
    let lower = name.to_lowercase();
    if looks_like_archive(Path::new(&lower)) {
        return tr!("Архів", "Archive").into();
    }
    match Path::new(&lower).extension().and_then(|e| e.to_str()) {
        Some(ext) => {
            let desc = match ext {
                "txt" | "md" | "log" | "ini" | "cfg" => tr!("Текст", "Text Document"),
                "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "svg" | "ico" => tr!("Зображення", "Image"),
                "mp3" | "wav" | "flac" | "ogg" | "m4a" => tr!("Аудіо", "Audio"),
                "mp4" | "mkv" | "avi" | "mov" | "webm" => tr!("Відео", "Video"),
                "pdf" => "PDF",
                "doc" | "docx" | "odt" | "rtf" => tr!("Документ", "Document"),
                "xls" | "xlsx" | "ods" | "csv" => tr!("Таблиця", "Spreadsheet"),
                "exe" | "msi" | "bat" | "cmd" | "com" => tr!("Програма", "Application"),
                "dll" | "so" | "dylib" => tr!("Бібліотека", "Library"),
                "rs" | "c" | "cpp" | "h" | "py" | "js" | "ts" | "java" | "go" | "cs" => tr!("Код", "Source Code"),
                "html" | "htm" | "css" | "json" | "xml" | "toml" | "yaml" | "yml" => tr!("Розмітка", "Markup"),
                _ => "",
            };
            if desc.is_empty() {
                trf!("Файл {}", "{} File", ext.to_uppercase())
            } else {
                format!("{desc} ({})", ext.to_uppercase())
            }
        }
        None => tr!("Файл", "File").into(),
    }
}

#[cfg(windows)]
fn fs_attr_string(meta: &fs::Metadata) -> String {
    use std::os::windows::fs::MetadataExt;
    crate::core::attr_string(Some(meta.file_attributes()), None, meta.is_dir())
}

#[cfg(not(windows))]
fn fs_attr_string(meta: &fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        crate::core::attr_string(None, Some(meta.permissions().mode()), meta.is_dir())
    }
    #[cfg(not(unix))]
    {
        String::new()
    }
}

/// Is the file hidden (Windows hidden attribute or dot-file on Unix)?
pub fn is_hidden(path: &Path, meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let _ = path;
        meta.file_attributes() & 0x2 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        path.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('.'))
    }
}

/// List a local directory.
pub fn list_dir(dir: &Path, show_hidden: bool) -> Result<Vec<Row>> {
    let rd = fs::read_dir(dir)
        .map_err(|e| ArchiveError::io(trf!("Не вдалося відкрити {}", "Cannot open {}", dir.display()), e))?;
    let mut rows = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        // Follow symlinks for size/kind; fall back to the link itself.
        let meta = match fs::metadata(&path).or_else(|_| entry.metadata()) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !show_hidden && is_hidden(&path, &meta) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = meta.is_dir();
        rows.push(Row {
            kind: kind_of(&name, is_dir),
            size: (!is_dir).then(|| meta.len()),
            packed: None,
            modified: meta.modified().ok(),
            attributes: fs_attr_string(&meta),
            crc32: None,
            encrypted: false,
            is_dir,
            name,
            target: RowTarget::Fs(path),
        });
    }
    Ok(rows)
}

/// Available drives (Windows) or `/` elsewhere.
pub fn drives() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        (b'A'..=b'Z')
            .map(|c| PathBuf::from(format!("{}:\\", c as char)))
            .filter(|p| fs::metadata(p).is_ok())
            .collect()
    }
    #[cfg(not(windows))]
    {
        vec![PathBuf::from("/")]
    }
}

pub fn list_drives() -> Vec<Row> {
    drives()
        .into_iter()
        .map(|p| Row {
            name: p.display().to_string(),
            is_dir: true,
            size: None,
            packed: None,
            kind: tr!("Диск", "Drive").into(),
            modified: None,
            attributes: String::new(),
            crc32: None,
            encrypted: false,
            target: RowTarget::Drive(p),
        })
        .collect()
}

/// Sub-directories of `dir`, sorted case-insensitively (for the folder tree).
pub fn subdirs(dir: &Path, show_hidden: bool) -> Vec<(String, PathBuf)> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let meta = fs::metadata(&path).ok()?;
            if !meta.is_dir() || (!show_hidden && is_hidden(&path, &meta)) {
                return None;
            }
            Some((e.file_name().to_string_lossy().into_owned(), path))
        })
        .collect();
    out.sort_by_key(|(n, _)| n.to_lowercase());
    out
}

/// Visit every regular file below `root` (or `root` itself if it is a file).
pub fn walk_files(root: &Path, f: &mut dyn FnMut(&Path, &fs::Metadata) -> Result<()>) -> Result<()> {
    let meta = fs::metadata(root)
        .map_err(|e| ArchiveError::io(trf!("Не вдалося прочитати {}", "Cannot read {}", root.display()), e))?;
    if !meta.is_dir() {
        return f(root, &meta);
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(m) = fs::metadata(&p) else { continue };
            if m.is_dir() {
                stack.push(p);
            } else {
                f(&p, &m)?;
            }
        }
    }
    Ok(())
}

/// Recursive statistics of a set of paths.
#[derive(Clone, Debug, Default)]
pub struct DirStats {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
}

pub fn dir_stats(paths: &[PathBuf], ctx: &crate::worker::TaskCtx) -> Result<DirStats> {
    let mut st = DirStats::default();
    for p in paths {
        let mut stack = vec![p.clone()];
        while let Some(cur) = stack.pop() {
            ctx.checkpoint()?;
            let Ok(m) = fs::metadata(&cur) else { continue };
            if m.is_dir() {
                st.dirs += 1;
                if let Ok(rd) = fs::read_dir(&cur) {
                    stack.extend(rd.flatten().map(|e| e.path()));
                }
            } else {
                st.files += 1;
                st.bytes += m.len();
            }
        }
    }
    Ok(st)
}
