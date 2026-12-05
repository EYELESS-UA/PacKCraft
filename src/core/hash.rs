//! CRC32 / SHA-256 checksums of files (computed in parallel with rayon).

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::PathBuf;

use rayon::prelude::*;
use sha2::{Digest, Sha256};

use super::error::{ArchiveError, Result};
use crate::worker::TaskCtx;

#[derive(Clone, Debug)]
pub struct FileHash {
    pub path: PathBuf,
    pub size: u64,
    pub crc32: u32,
    pub sha256: String,
}

pub fn hash_reader(r: &mut dyn Read) -> std::io::Result<(u64, u32, String)> {
    let mut crc = crc32fast::Hasher::new();
    let mut sha = Sha256::new();
    let mut buf = vec![0u8; 1 << 18];
    let mut total = 0u64;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        crc.update(&buf[..n]);
        sha.update(&buf[..n]);
        total += n as u64;
    }
    let digest = sha.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok((total, crc.finalize(), hex))
}

/// Hash all regular files among `paths` (directories are walked recursively).
pub fn hash_files(paths: &[PathBuf], ctx: &TaskCtx) -> Result<Vec<FileHash>> {
    let mut files = Vec::new();
    for p in paths {
        crate::fs::walk_files(p, &mut |path, meta| {
            files.push((path.to_path_buf(), meta.len()));
            Ok(())
        })?;
    }
    let total: u64 = files.iter().map(|(_, s)| *s).sum();
    ctx.progress
        .total
        .store(total, std::sync::atomic::Ordering::Relaxed);
    ctx.progress
        .files_total
        .store(files.len() as u64, std::sync::atomic::Ordering::Relaxed);

    let results: Vec<Result<FileHash>> = files
        .par_iter()
        .map(|(path, _)| {
            ctx.checkpoint()?;
            ctx.progress.set_current(path.display().to_string(), 0);
            let f = File::open(path)
                .map_err(|e| ArchiveError::io(trf!("Не вдалося відкрити {}", "Cannot open {}", path.display()), e))?;
            let mut r = ctx.reader(BufReader::with_capacity(1 << 18, f));
            let (size, crc32, sha256) = hash_reader(&mut r)?;
            ctx.progress.file_finished();
            Ok(FileHash {
                path: path.clone(),
                size,
                crc32,
                sha256,
            })
        })
        .collect();
    results.into_iter().collect()
}
