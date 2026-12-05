//! Local file operations: copy / move / delete with progress and overwrite prompts.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use crate::core::error::{ArchiveError, Result};
use crate::core::names::auto_rename;
use crate::worker::{OverwriteMode, Question, TaskCtx};

fn copy_file(src: &Path, dst: &Path, ctx: &TaskCtx, mode: OverwriteMode) -> Result<()> {
    let meta = fs::metadata(src)
        .map_err(|e| ArchiveError::io(trf!("Не вдалося прочитати {}", "Cannot read {}", src.display()), e))?;
    let mut dst = dst.to_path_buf();
    if let Ok(existing) = fs::metadata(&dst) {
        let decision = ctx.resolve_overwrite(
            mode,
            Question::Overwrite {
                path: dst.clone(),
                existing_size: Some(existing.len()),
                existing_modified: existing.modified().ok(),
                new_size: meta.len(),
                new_modified: meta.modified().ok(),
            },
        )?;
        match decision {
            OverwriteMode::Skip => {
                ctx.progress.done.fetch_add(meta.len(), Ordering::Relaxed);
                ctx.progress.file_finished();
                return Ok(());
            }
            OverwriteMode::AutoRename => dst = auto_rename(&dst),
            _ => {}
        }
    }
    ctx.progress.set_current(src.display().to_string(), meta.len());
    let input = File::open(src)
        .map_err(|e| ArchiveError::io(trf!("Не вдалося відкрити {}", "Cannot open {}", src.display()), e))?;
    let output = File::create(&dst)
        .map_err(|e| ArchiveError::io(trf!("Не вдалося створити {}", "Cannot create {}", dst.display()), e))?;
    let mut w = BufWriter::with_capacity(1 << 20, output);
    let res = io::copy(&mut ctx.reader(BufReader::with_capacity(1 << 20, input)), &mut w)
        .and_then(|_| w.flush());
    if let Err(e) = res {
        drop(w);
        let _ = fs::remove_file(&dst);
        return Err(ArchiveError::io(trf!("Помилка копіювання {}", "Error copying {}", src.display()), e));
    }
    drop(w);
    if let Ok(t) = meta.modified()
        && let Ok(f) = File::options().write(true).open(&dst)
    {
        let _ = f.set_modified(t);
    }
    ctx.progress.file_finished();
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path, ctx: &TaskCtx, mode: OverwriteMode) -> Result<()> {
    ctx.checkpoint()?;
    let meta = fs::metadata(src)
        .map_err(|e| ArchiveError::io(trf!("Не вдалося прочитати {}", "Cannot read {}", src.display()), e))?;
    if meta.is_dir() {
        if dst.starts_with(src) {
            return Err(ArchiveError::other(trf!(
                "Не можна копіювати папку {} саму в себе",
                "Cannot copy folder {} into itself",
                src.display()
            )));
        }
        fs::create_dir_all(dst)
            .map_err(|e| ArchiveError::io(trf!("Не вдалося створити {}", "Cannot create {}", dst.display()), e))?;
        let rd = fs::read_dir(src)
            .map_err(|e| ArchiveError::io(trf!("Не вдалося відкрити {}", "Cannot open {}", src.display()), e))?;
        for e in rd.flatten() {
            copy_tree(&e.path(), &dst.join(e.file_name()), ctx, mode)?;
        }
        Ok(())
    } else {
        copy_file(src, dst, ctx, mode)
    }
}

fn measure(paths: &[PathBuf], ctx: &TaskCtx) -> Result<()> {
    let st = super::dir_stats(paths, ctx)?;
    ctx.progress.total.store(st.bytes, Ordering::Relaxed);
    ctx.progress.files_total.store(st.files, Ordering::Relaxed);
    Ok(())
}

pub fn copy_paths(sources: &[PathBuf], dest_dir: &Path, mode: OverwriteMode, ctx: &TaskCtx) -> Result<()> {
    ctx.progress.set_phase(tr!("Підрахунок", "Counting"));
    measure(sources, ctx)?;
    ctx.progress.set_phase(tr!("Копіювання", "Copying"));
    for src in sources {
        let Some(name) = src.file_name() else { continue };
        copy_tree(src, &dest_dir.join(name), ctx, mode)?;
    }
    Ok(())
}

pub fn move_paths(sources: &[PathBuf], dest_dir: &Path, mode: OverwriteMode, ctx: &TaskCtx) -> Result<()> {
    ctx.progress.set_phase(tr!("Переміщення", "Moving"));
    let mut need_copy = Vec::new();
    for src in sources {
        let Some(name) = src.file_name() else { continue };
        let dst = dest_dir.join(name);
        if dst == *src {
            continue;
        }
        if dst.exists() || fs::rename(src, &dst).is_err() {
            // Different volume or conflict: fall back to copy + delete.
            need_copy.push(src.clone());
        }
    }
    if need_copy.is_empty() {
        return Ok(());
    }
    measure(&need_copy, ctx)?;
    for src in &need_copy {
        let Some(name) = src.file_name() else { continue };
        copy_tree(src, &dest_dir.join(name), ctx, mode)?;
        remove_path(src)?;
    }
    Ok(())
}

fn remove_path(p: &Path) -> Result<()> {
    let r = if fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()) {
        fs::remove_dir_all(p)
    } else {
        fs::remove_file(p)
    };
    r.map_err(|e| ArchiveError::io(trf!("Не вдалося видалити {}", "Cannot delete {}", p.display()), e))
}

pub fn delete_paths(paths: &[PathBuf], permanent: bool, ctx: &TaskCtx) -> Result<()> {
    ctx.progress.set_phase(tr!("Видалення", "Deleting"));
    ctx.progress
        .files_total
        .store(paths.len() as u64, Ordering::Relaxed);
    if !permanent {
        match trash::delete_all(paths) {
            Ok(()) => return Ok(()),
            Err(e) => {
                return Err(ArchiveError::other(trf!(
                    "Не вдалося перемістити до кошика: {e}",
                    "Cannot move to Recycle Bin: {e}"
                )));
            }
        }
    }
    for p in paths {
        ctx.checkpoint()?;
        ctx.progress.set_current(p.display().to_string(), 0);
        remove_path(p)?;
        ctx.progress.file_finished();
    }
    Ok(())
}
