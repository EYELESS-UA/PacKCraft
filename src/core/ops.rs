//! High-level archive operations executed on worker threads.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use super::error::{ArchiveError, Result};
use super::names::{archive_name_for, auto_rename, entry_file_name, entry_join, safe_relative_path};
use super::volume::VolumeWriter;
use super::{
    ArchiveFormat, DiskFile, EntryInfo, EntryMeta, Level, OpenedArchive, Visit, WriteOptions,
    handler_for,
};
use crate::worker::{OverwriteMode, Question, TaskCtx};

/// A set of in-archive paths; a directory selects everything inside it.
#[derive(Clone, Debug, Default)]
pub struct Selection {
    items: HashSet<String>,
}

impl Selection {
    pub fn new(items: impl IntoIterator<Item = String>) -> Self {
        Selection {
            items: items.into_iter().collect(),
        }
    }

    pub fn matches(&self, path: &str) -> bool {
        if self.items.contains(path) {
            return true;
        }
        let mut p = path;
        while let Some(i) = p.rfind('/') {
            p = &p[..i];
            if self.items.contains(p) {
                return true;
            }
        }
        false
    }
}

fn selected<'a>(sel: Option<&'a Selection>) -> impl Fn(&str) -> bool + 'a {
    move |p| sel.is_none_or(|s| s.matches(p))
}

pub struct ExtractRequest {
    pub archive: OpenedArchive,
    pub dest: PathBuf,
    pub selection: Option<Selection>,
    /// In-archive directory the user is looking at; it is stripped from output paths.
    pub strip_prefix: String,
    pub keep_paths: bool,
    pub overwrite: OverwriteMode,
}

#[derive(Debug, Default)]
pub struct ExtractStats {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub skipped: u64,
    pub last_file: Option<PathBuf>,
}

fn relative_output(path: &str, prefix: &str, keep_paths: bool) -> String {
    if !keep_paths {
        return entry_file_name(path).to_owned();
    }
    if !prefix.is_empty()
        && let Some(rest) = path.strip_prefix(prefix)
        && let Some(rest) = rest.strip_prefix('/')
    {
        return rest.to_owned();
    }
    path.to_owned()
}

fn set_times_and_attrs(path: &Path, modified: Option<SystemTime>, attributes: Option<u32>) {
    if let Some(t) = modified
        && let Ok(f) = File::options().write(true).open(path)
    {
        let _ = f.set_modified(t);
    }
    if attributes.is_some_and(|a| a & 1 != 0)
        && let Ok(meta) = fs::metadata(path)
    {
        let mut perm = meta.permissions();
        perm.set_readonly(true);
        let _ = fs::set_permissions(path, perm);
    }
}

fn clear_readonly(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        let mut perm = meta.permissions();
        if perm.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = fs::set_permissions(path, perm);
        }
    }
}

/// Extract (all or selected) entries to `dest`.
pub fn extract(req: &ExtractRequest, ctx: &TaskCtx) -> Result<ExtractStats> {
    let info = &req.archive.info;
    let is_selected = selected(req.selection.as_ref());
    let (total, count) = info
        .entries
        .iter()
        .filter(|e| !e.is_dir && is_selected(&e.path))
        .fold((0u64, 0u64), |(s, c), e| (s + e.size, c + 1));
    ctx.progress.total.store(total, Ordering::Relaxed);
    ctx.progress.files_total.store(count, Ordering::Relaxed);
    ctx.progress.set_phase(tr!("Видобування", "Extracting"));

    fs::create_dir_all(&req.dest)
        .map_err(|e| ArchiveError::io(trf!("Не вдалося створити {}", "Cannot create {}", req.dest.display()), e))?;

    let handler = handler_for(info.format)?;
    let mut stats = ExtractStats::default();
    let mut dir_times: Vec<(PathBuf, SystemTime)> = Vec::new();
    // Sizes from the listing (bare .gz streams report 0 while streaming).
    let listed_size = |p: &str| info.entries.iter().find(|e| e.path == p).map(|e| e.size);

    handler.read_entries(&req.archive.source, &req.archive.read, &mut |entry, data| {
        ctx.checkpoint()?;
        if !is_selected(&entry.path) {
            return Ok(Visit::Continue);
        }
        let rel = relative_output(&entry.path, &req.strip_prefix, req.keep_paths);
        let Some(rel_path) = safe_relative_path(&rel) else {
            return Ok(Visit::Continue);
        };
        let target = req.dest.join(rel_path);
        if entry.is_dir {
            if req.keep_paths {
                fs::create_dir_all(&target).map_err(|e| {
                    ArchiveError::io(trf!("Не вдалося створити {}", "Cannot create {}", target.display()), e)
                })?;
                if let Some(t) = entry.modified {
                    dir_times.push((target, t));
                }
                stats.dirs += 1;
            }
            return Ok(Visit::Continue);
        }
        let Some(data) = data else {
            return Ok(Visit::Continue);
        };
        let size = if entry.size > 0 {
            entry.size
        } else {
            listed_size(&entry.path).unwrap_or(0)
        };
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                ArchiveError::io(trf!("Не вдалося створити {}", "Cannot create {}", parent.display()), e)
            })?;
        }
        let mut target = target;
        if let Ok(existing) = fs::metadata(&target) {
            let decision = ctx.resolve_overwrite(
                req.overwrite,
                Question::Overwrite {
                    path: target.clone(),
                    existing_size: Some(existing.len()),
                    existing_modified: existing.modified().ok(),
                    new_size: size,
                    new_modified: entry.modified,
                },
            )?;
            match decision {
                OverwriteMode::Skip => {
                    stats.skipped += 1;
                    ctx.progress.done.fetch_add(size, Ordering::Relaxed);
                    ctx.progress.file_finished();
                    return Ok(Visit::Continue);
                }
                OverwriteMode::AutoRename => target = auto_rename(&target),
                OverwriteMode::Overwrite | OverwriteMode::Ask => clear_readonly(&target),
            }
        }
        ctx.progress.set_current(entry.path.clone(), size);
        let n = write_entry_file(&target, data, ctx, &entry.path)?;
        set_times_and_attrs(&target, entry.modified, entry.attributes);
        stats.files += 1;
        stats.bytes += n;
        stats.last_file = Some(target);
        ctx.progress.file_finished();
        Ok(Visit::Continue)
    })?;

    for (dir, t) in dir_times.into_iter().rev() {
        set_times_and_attrs(&dir, Some(t), None);
    }
    Ok(stats)
}

fn write_entry_file(target: &Path, data: &mut dyn io::Read, ctx: &TaskCtx, name: &str) -> Result<u64> {
    let file = File::create(target)
        .map_err(|e| ArchiveError::io(trf!("Не вдалося створити {}", "Cannot create {}", target.display()), e))?;
    let mut w = BufWriter::with_capacity(1 << 20, file);
    let res = io::copy(&mut ctx.reader(data), &mut w).and_then(|n| w.flush().map(|_| n));
    match res {
        Ok(n) => Ok(n),
        Err(e) => {
            drop(w);
            let _ = fs::remove_file(target);
            if e.to_string().to_lowercase().contains("password") {
                return Err(ArchiveError::WrongPassword);
            }
            Err(ArchiveError::io(trf!("Помилка під час видобування «{name}»", "Error extracting \"{name}\""), e))
        }
    }
}

#[derive(Debug, Default)]
pub struct TestReport {
    pub files: u64,
    pub bytes: u64,
    pub errors: Vec<String>,
}

/// Decompress everything without writing to disk, verifying checksums.
pub fn test(archive: &OpenedArchive, selection: Option<&Selection>, ctx: &TaskCtx) -> Result<TestReport> {
    let info = &archive.info;
    let is_selected = selected(selection);
    let (total, count) = info
        .entries
        .iter()
        .filter(|e| !e.is_dir && is_selected(&e.path))
        .fold((0u64, 0u64), |(s, c), e| (s + e.size, c + 1));
    ctx.progress.total.store(total, Ordering::Relaxed);
    ctx.progress.files_total.store(count, Ordering::Relaxed);
    ctx.progress.set_phase(tr!("Тестування", "Testing"));
    let handler = handler_for(info.format)?;
    let mut report = TestReport::default();
    let can_continue = matches!(info.format, ArchiveFormat::Zip);

    let res = handler.read_entries(&archive.source, &archive.read, &mut |entry, data| {
        ctx.checkpoint()?;
        let Some(data) = data else {
            return Ok(Visit::Continue);
        };
        if !is_selected(&entry.path) {
            return Ok(Visit::Continue);
        }
        ctx.progress.set_current(entry.path.clone(), entry.size);
        let mut crc = crc32fast::Hasher::new();
        let mut sink = CrcSink(&mut crc);
        match io::copy(&mut ctx.reader(data), &mut sink) {
            Ok(n) => {
                report.bytes += n;
                if let Some(expected) = entry.crc32
                    && !matches!(info.format, ArchiveFormat::Zip | ArchiveFormat::SevenZ)
                    && crc.clone().finalize() != expected
                {
                    report.errors.push(trf!("{}: помилка CRC", "{}: CRC error", entry.path));
                }
            }
            Err(e) => {
                let err = ArchiveError::from(e);
                if matches!(err, ArchiveError::Cancelled) {
                    return Err(err);
                }
                report.errors.push(format!("{}: {err}", entry.path));
                ctx.progress.file_finished();
                return Ok(if can_continue { Visit::Continue } else { Visit::Stop });
            }
        }
        report.files += 1;
        ctx.progress.file_finished();
        Ok(Visit::Continue)
    });
    match res {
        Ok(()) => Ok(report),
        Err(ArchiveError::Cancelled) => Err(ArchiveError::Cancelled),
        Err(e @ (ArchiveError::PasswordRequired | ArchiveError::WrongPassword)) => Err(e),
        Err(e) => {
            report.errors.push(e.to_string());
            Ok(report)
        }
    }
}

struct CrcSink<'a>(&'a mut crc32fast::Hasher);

impl Write for CrcSink<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Files and folders collected from disk for packing.
#[derive(Default, Debug)]
pub struct DiskItems {
    pub dirs: Vec<(String, EntryMeta)>,
    pub files: Vec<DiskFile>,
}

impl DiskItems {
    pub fn total_size(&self) -> u64 {
        self.files.iter().map(|f| f.meta.size).sum()
    }

    pub fn names(&self) -> HashSet<String> {
        self.dirs
            .iter()
            .map(|(n, _)| n.clone())
            .chain(self.files.iter().map(|f| f.name.clone()))
            .collect()
    }
}

pub fn meta_from_fs(m: &fs::Metadata) -> EntryMeta {
    #[cfg(windows)]
    let attributes = {
        use std::os::windows::fs::MetadataExt;
        Some(m.file_attributes() & 0x37)
    };
    #[cfg(not(windows))]
    let attributes = None;
    #[cfg(unix)]
    let unix_mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(m.permissions().mode())
    };
    #[cfg(not(unix))]
    let unix_mode = None;
    EntryMeta {
        size: if m.is_dir() { 0 } else { m.len() },
        modified: m.modified().ok(),
        attributes,
        unix_mode,
    }
}

/// Collect `inputs` recursively; names are relative to each input's parent, under `base`.
pub fn collect_disk_items(inputs: &[PathBuf], base: &str, exclude: &[PathBuf], ctx: &TaskCtx) -> Result<DiskItems> {
    let mut items = DiskItems::default();
    let excluded = |p: &Path| exclude.iter().any(|e| same_file(p, e));
    ctx.progress.set_phase(tr!("Пошук файлів", "Scanning files"));
    for input in inputs {
        let parent = input.parent().map(Path::to_path_buf).unwrap_or_default();
        let meta = fs::metadata(input)
            .map_err(|e| ArchiveError::io(trf!("Не вдалося прочитати {}", "Cannot read {}", input.display()), e))?;
        if meta.is_dir() {
            let mut stack = vec![input.clone()];
            while let Some(dir) = stack.pop() {
                ctx.checkpoint()?;
                let dmeta = fs::metadata(&dir)
                    .map_err(|e| ArchiveError::io(trf!("Не вдалося прочитати {}", "Cannot read {}", dir.display()), e))?;
                items
                    .dirs
                    .push((entry_join(base, &archive_name_for(&dir, &parent)), meta_from_fs(&dmeta)));
                let rd = fs::read_dir(&dir)
                    .map_err(|e| ArchiveError::io(trf!("Не вдалося відкрити {}", "Cannot open {}", dir.display()), e))?;
                let mut children: Vec<_> = rd.filter_map(|e| e.ok()).collect();
                children.sort_by_key(|e| e.file_name());
                let mut subdirs = Vec::new();
                for child in children {
                    let path = child.path();
                    let Ok(m) = fs::metadata(&path) else { continue };
                    if m.is_dir() {
                        subdirs.push(path);
                    } else if !excluded(&path) {
                        items.files.push(DiskFile {
                            name: entry_join(base, &archive_name_for(&path, &parent)),
                            meta: meta_from_fs(&m),
                            path,
                        });
                    }
                }
                // Reverse so that popping keeps alphabetical order.
                stack.extend(subdirs.into_iter().rev());
            }
        } else if !excluded(input) {
            items.files.push(DiskFile {
                name: entry_join(base, &archive_name_for(input, &parent)),
                meta: meta_from_fs(&meta),
                path: input.clone(),
            });
        }
    }
    Ok(items)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Write options that reproduce an existing archive as closely as possible.
pub fn rewrite_options(old: &OpenedArchive) -> WriteOptions {
    let mut o = WriteOptions::defaults_for(old.info.format);
    if old.info.has_encrypted {
        o.password = old.read.password.clone();
        o.encrypt_names = old.info.encrypted_headers;
    }
    if old.info.format == ArchiveFormat::Zip
        && !old.info.entries.is_empty()
        && old.info.entries.iter().filter(|e| !e.is_dir).all(|e| e.method.starts_with("Stored"))
    {
        o.level = Level::Store;
    }
    o
}

/// Transformation of existing entries during a rewrite: new path, or `None` to drop.
pub type EntryMap<'a> = dyn FnMut(&EntryInfo) -> Option<String> + 'a;

/// Core writer used by create / update / delete / rename.
pub fn write_archive(
    dest: &Path,
    opts: &WriteOptions,
    split: Option<u64>,
    old: Option<(&OpenedArchive, &mut EntryMap<'_>)>,
    new_items: &DiskItems,
    ctx: &TaskCtx,
) -> Result<Vec<PathBuf>> {
    let handler = handler_for(opts.format)?;
    let old_total: u64 = old
        .as_ref()
        .map(|(a, _)| a.info.entries.iter().map(|e| e.size).sum())
        .unwrap_or(0);
    let old_count = old.as_ref().map(|(a, _)| a.info.entries.len() as u64).unwrap_or(0);
    ctx.progress
        .total
        .store(old_total + new_items.total_size(), Ordering::Relaxed);
    ctx.progress
        .files_total
        .store(old_count + new_items.files.len() as u64, Ordering::Relaxed);

    let sink = VolumeWriter::create(dest, split, ctx.progress.packed.clone())?;
    let mut writer = handler.writer(sink, opts)?;

    if let Some((archive, map)) = old {
        ctx.progress.set_phase(tr!("Копіювання наявних файлів", "Copying existing files"));
        let old_handler = handler_for(archive.info.format)?;
        old_handler.read_entries(&archive.source, &archive.read, &mut |entry, data| {
            ctx.checkpoint()?;
            let Some(new_name) = map(entry) else {
                if !entry.is_dir {
                    ctx.progress.done.fetch_add(entry.size, Ordering::Relaxed);
                    ctx.progress.file_finished();
                }
                return Ok(Visit::Continue);
            };
            let mut meta = EntryMeta::from(entry);
            match data {
                None => writer.add_dir(&new_name, &meta)?,
                Some(data) => {
                    if meta.size == 0
                        && let Some(listed) = archive.info.entries.iter().find(|e| e.path == entry.path)
                    {
                        meta.size = listed.size;
                    }
                    ctx.progress.set_current(new_name.clone(), meta.size);
                    writer.add_file(&new_name, &meta, &mut ctx.reader(data))?;
                    ctx.progress.file_finished();
                }
            }
            Ok(Visit::Continue)
        })?;
    }

    ctx.progress.set_phase(tr!("Стиснення", "Compressing"));
    for (name, meta) in &new_items.dirs {
        ctx.checkpoint()?;
        writer.add_dir(name, meta)?;
    }
    writer.add_disk_files(&new_items.files, ctx)?;

    ctx.progress.set_phase(tr!("Завершення", "Finishing"));
    ctx.progress.set_current("", 0);
    let sink = writer.finish()?;
    ctx.checkpoint()?;
    sink.commit()
}

pub struct CreateRequest {
    pub dest: PathBuf,
    pub write: WriteOptions,
    pub split: Option<u64>,
    pub inputs: Vec<PathBuf>,
    /// Folder inside the archive to put the inputs into.
    pub base_in_archive: String,
    /// Existing archive to add files to (files with equal names are replaced).
    pub update: Option<OpenedArchive>,
    pub delete_sources: bool,
}

/// Create a new archive or add files to an existing one.
pub fn create(req: &CreateRequest, ctx: &TaskCtx) -> Result<Vec<PathBuf>> {
    let exclude = vec![req.dest.clone()];
    let items = collect_disk_items(&req.inputs, &req.base_in_archive, &exclude, ctx)?;
    if items.files.is_empty() && items.dirs.is_empty() {
        return Err(ArchiveError::other(tr!("Немає файлів для додавання", "No files to add")));
    }
    if !req.write.format.is_multi_file() && (items.files.len() != 1 || !items.dirs.is_empty()) {
        return Err(ArchiveError::Unsupported(trf!(
            "{} стискає лише один файл; оберіть формат tar.{}",
            "{} compresses only a single file; choose the tar.{} format",
            req.write.format.label(),
            req.write.format.extension()
        )));
    }
    let new_names = items.names();
    let paths = match &req.update {
        Some(old) => {
            if old.source.is_multivolume() {
                return Err(ArchiveError::Unsupported(
                    tr!("оновлення багатотомних архівів", "updating multi-volume archives").into(),
                ));
            }
            let mut map = |e: &EntryInfo| (!new_names.contains(&e.path)).then(|| e.path.clone());
            write_archive(&req.dest, &req.write, None, Some((old, &mut map)), &items, ctx)?
        }
        None => write_archive(&req.dest, &req.write, req.split, None, &items, ctx)?,
    };
    if req.delete_sources {
        ctx.progress.set_phase(tr!("Видалення вихідних файлів", "Deleting source files"));
        for input in &req.inputs {
            let r = if input.is_dir() {
                fs::remove_dir_all(input)
            } else {
                fs::remove_file(input)
            };
            r.map_err(|e| ArchiveError::io(trf!("Не вдалося видалити {}", "Cannot delete {}", input.display()), e))?;
        }
    }
    Ok(paths)
}

fn ensure_rewritable(old: &OpenedArchive) -> Result<()> {
    if old.source.is_multivolume() {
        return Err(ArchiveError::Unsupported(tr!("зміна багатотомних архівів", "modifying multi-volume archives").into()));
    }
    if !old.info.format.can_write() || !old.info.format.is_multi_file() {
        return Err(ArchiveError::Unsupported(trf!(
            "зміна архівів формату {}",
            "modifying {} archives",
            old.info.format.label()
        )));
    }
    Ok(())
}

/// Remove the selected entries from an archive (the archive is rewritten).
pub fn delete_entries(old: &OpenedArchive, selection: &Selection, ctx: &TaskCtx) -> Result<()> {
    ensure_rewritable(old)?;
    let mut map = |e: &EntryInfo| (!selection.matches(&e.path)).then(|| e.path.clone());
    write_archive(
        &old.source.path,
        &rewrite_options(old),
        None,
        Some((old, &mut map)),
        &DiskItems::default(),
        ctx,
    )?;
    Ok(())
}

/// Rename an entry (file or whole folder) inside an archive.
pub fn rename_entry(old: &OpenedArchive, from: &str, to: &str, ctx: &TaskCtx) -> Result<()> {
    ensure_rewritable(old)?;
    if old.info.entries.iter().any(|e| e.path == to) {
        return Err(ArchiveError::other(trf!("«{to}» уже існує в архіві", "\"{to}\" already exists in the archive")));
    }
    let mut map = |e: &EntryInfo| {
        Some(if e.path == from {
            to.to_owned()
        } else if let Some(rest) = e.path.strip_prefix(from).and_then(|r| r.strip_prefix('/')) {
            format!("{to}/{rest}")
        } else {
            e.path.clone()
        })
    };
    write_archive(
        &old.source.path,
        &rewrite_options(old),
        None,
        Some((old, &mut map)),
        &DiskItems::default(),
        ctx,
    )?;
    Ok(())
}

/// Extract one entry into a private temporary folder (for "open"/"view").
pub fn extract_to_temp(archive: &OpenedArchive, entry_path: &str, ctx: &TaskCtx) -> Result<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let dir = std::env::temp_dir()
        .join("packcraft-preview")
        .join(format!("{}-{stamp}", std::process::id()));
    let req = ExtractRequest {
        archive: archive.clone(),
        dest: dir.clone(),
        selection: Some(Selection::new([entry_path.to_owned()])),
        strip_prefix: String::new(),
        keep_paths: false,
        overwrite: OverwriteMode::Overwrite,
    };
    let stats = extract(&req, ctx)?;
    stats
        .last_file
        .ok_or_else(|| ArchiveError::other(tr!("Файл не знайдено в архіві", "File not found in the archive")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Method, ReadOptions, open_archive};

    fn sample_tree(root: &Path) {
        fs::create_dir_all(root.join("Папка/вкладена")).expect("mkdir");
        fs::write(root.join("Папка/текст.txt"), "Привіт, світ! ".repeat(1000)).expect("w1");
        fs::write(root.join("Папка/вкладена/дані.bin"), (0..50_000u32).map(|i| (i * 7 % 256) as u8).collect::<Vec<_>>()).expect("w2");
        fs::write(root.join("Папка/порожній.txt"), "").expect("w3");
    }

    fn roundtrip(format: ArchiveFormat, method: Method, password: Option<&str>, split: Option<u64>) {
        let ctx = TaskCtx::detached();
        let tmp = std::env::temp_dir().join(format!(
            "packcraft-test-{}-{}-{:?}-{}",
            std::process::id(),
            format.extension(),
            method,
            password.is_some()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let src = tmp.join("src");
        sample_tree(&src);
        let dest = tmp.join(format!("out.{}", format.extension()));
        let mut write = WriteOptions::defaults_for(format);
        write.method = method;
        write.password = password.map(str::to_owned);
        write.encrypt_names = password.is_some();
        let req = CreateRequest {
            dest: dest.clone(),
            write,
            split,
            inputs: vec![src.join("Папка")],
            base_in_archive: String::new(),
            update: None,
            delete_sources: false,
        };
        let paths = create(&req, &ctx).expect("create");
        let read = ReadOptions {
            password: password.map(str::to_owned),
            ..Default::default()
        };
        let opened = open_archive(&paths[0], read).expect("open");
        assert_eq!(opened.info.format, format);
        let names: HashSet<_> = opened.info.entries.iter().map(|e| e.path.clone()).collect();
        assert!(names.contains("Папка/текст.txt"), "{names:?}");
        assert!(names.contains("Папка/вкладена/дані.bin"), "{names:?}");

        let report = test(&opened, None, &ctx).expect("test");
        assert!(report.errors.is_empty(), "{:?}", report.errors);

        let out = tmp.join("out");
        let ereq = ExtractRequest {
            archive: opened.clone(),
            dest: out.clone(),
            selection: None,
            strip_prefix: String::new(),
            keep_paths: true,
            overwrite: OverwriteMode::Overwrite,
        };
        extract(&ereq, &ctx).expect("extract");
        assert_eq!(
            fs::read(out.join("Папка/вкладена/дані.bin")).expect("r"),
            fs::read(src.join("Папка/вкладена/дані.bin")).expect("r")
        );
        assert_eq!(
            fs::read_to_string(out.join("Папка/текст.txt")).expect("r"),
            fs::read_to_string(src.join("Папка/текст.txt")).expect("r")
        );
        assert!(out.join("Папка/порожній.txt").exists());

        if split.is_none() {
            // Delete + rename inside the archive.
            delete_entries(&opened, &Selection::new(["Папка/текст.txt".to_owned()]), &ctx).expect("delete");
            let opened = open_archive(&paths[0], opened.read.clone()).expect("reopen");
            assert!(!opened.info.entries.iter().any(|e| e.path == "Папка/текст.txt"));
            rename_entry(&opened, "Папка/вкладена", "Папка/нова", &ctx).expect("rename");
            let opened = open_archive(&paths[0], opened.read.clone()).expect("reopen2");
            assert!(opened.info.entries.iter().any(|e| e.path == "Папка/нова/дані.bin"));
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn zip_deflate() {
        roundtrip(ArchiveFormat::Zip, Method::Deflate, None, None);
    }

    #[test]
    fn zip_zstd_aes() {
        roundtrip(ArchiveFormat::Zip, Method::Zstd, Some("пароль"), None);
    }

    #[test]
    fn sevenz_lzma2() {
        roundtrip(ArchiveFormat::SevenZ, Method::Lzma2, None, None);
    }

    #[test]
    fn sevenz_encrypted_split() {
        roundtrip(ArchiveFormat::SevenZ, Method::Lzma2, Some("secret"), Some(16 * 1024));
    }

    #[test]
    fn tar_formats() {
        for f in [
            ArchiveFormat::Tar,
            ArchiveFormat::TarGz,
            ArchiveFormat::TarBz2,
            ArchiveFormat::TarXz,
            ArchiveFormat::TarZst,
        ] {
            roundtrip(f, f.methods()[0], None, None);
        }
    }

    #[test]
    fn wrong_password() {
        let ctx = TaskCtx::detached();
        let tmp = std::env::temp_dir().join(format!("packcraft-test-pw-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        sample_tree(&tmp.join("src"));
        let dest = tmp.join("p.7z");
        let mut write = WriteOptions::defaults_for(ArchiveFormat::SevenZ);
        write.password = Some("right".into());
        write.encrypt_names = true;
        create(
            &CreateRequest {
                dest: dest.clone(),
                write,
                split: None,
                inputs: vec![tmp.join("src/Папка")],
                base_in_archive: String::new(),
                update: None,
                delete_sources: false,
            },
            &ctx,
        )
        .expect("create");
        assert!(matches!(
            open_archive(&dest, ReadOptions::default()),
            Err(ArchiveError::PasswordRequired)
        ));
        let _ = fs::remove_dir_all(&tmp);
    }
}
