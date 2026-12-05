//! ZIP support (Deflate / BZip2 / Zstd, AES-256 encryption, parallel compression).

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read};
use std::time::SystemTime;

use chrono::{Local, NaiveDateTime, TimeZone};
use rayon::prelude::*;
use zip::write::{SimpleFileOptions, ZipFileBuilder};
use zip::{AesMode, CompressionMethod, System, ZipArchive, ZipWriter};

use super::error::{ArchiveError, Result};
use super::names::{decode_name, normalize_entry_path};
use super::volume::{ArchiveSource, VolumeWriter};
use super::{
    ArchiveFormat, ArchiveHandler, ArchiveInfo, DiskFile, EntryInfo, EntryMeta, EntryVisitor,
    EntryWriter, Level, Method, ReadOptions, Visit, WriteOptions,
};
use crate::worker::TaskCtx;

pub struct ZipHandler;

fn open_zip(src: &ArchiveSource) -> Result<ZipArchive<BufReader<super::volume::VolumeReader>>> {
    let r = src.open()?;
    Ok(ZipArchive::new(BufReader::with_capacity(1 << 16, r))?)
}

fn zip_time_to_system(dt: zip::DateTime) -> Option<SystemTime> {
    let ndt: NaiveDateTime = dt.try_into().ok()?;
    let local = Local.from_local_datetime(&ndt).earliest()?;
    Some(local.into())
}

fn system_to_zip_time(t: SystemTime) -> Option<zip::DateTime> {
    let local: chrono::DateTime<Local> = t.into();
    zip::DateTime::try_from(local.naive_local()).ok()
}

fn entry_info(
    index: usize,
    raw_name: &[u8],
    e: &zip::read::ZipFileEntry<'_>,
    opts: &ReadOptions,
) -> EntryInfo {
    let name = decode_name(raw_name, opts.encoding);
    let is_dir = e.is_dir();
    let (attributes, unix_mode) = match e.system() {
        System::Unix => (None, e.unix_mode()),
        _ => (Some(e.external_attributes() & 0xFF), None),
    };
    EntryInfo {
        index,
        path: normalize_entry_path(&name),
        is_dir,
        size: e.size(),
        packed_size: Some(e.compressed_size()),
        modified: e.last_modified().and_then(zip_time_to_system),
        attributes,
        unix_mode,
        crc32: (!is_dir).then(|| e.crc32()),
        encrypted: e.encrypted(),
        method: if is_dir {
            String::new()
        } else {
            let m = e.compression().to_string();
            if e.encrypted() { format!("{m} AES") } else { m }
        },
    }
}

impl ArchiveHandler for ZipHandler {
    fn list(&self, src: &ArchiveSource, opts: &ReadOptions) -> Result<ArchiveInfo> {
        let zip = open_zip(src)?;
        let mut entries = Vec::with_capacity(zip.len());
        for i in 0..zip.len() {
            let e = zip.by_index_data(i)?;
            let raw = e.name_raw().to_vec();
            let info = entry_info(i, &raw, &e, opts);
            if info.path.is_empty() {
                continue;
            }
            entries.push(info);
        }
        let has_encrypted = entries.iter().any(|e| e.encrypted);
        Ok(ArchiveInfo {
            format: ArchiveFormat::Zip,
            entries,
            solid: false,
            encrypted_headers: false,
            has_encrypted,
            physical_size: 0,
            comment: String::from_utf8_lossy(zip.comment()).into_owned(),
        })
    }

    fn read_entries(
        &self,
        src: &ArchiveSource,
        opts: &ReadOptions,
        visit: &mut EntryVisitor<'_>,
    ) -> Result<()> {
        let mut zip = open_zip(src)?;
        for i in 0..zip.len() {
            let info = {
                let e = zip.by_index_data(i)?;
                let raw = e.name_raw().to_vec();
                entry_info(i, &raw, &e, opts)
            };
            if info.path.is_empty() {
                continue;
            }
            if info.is_dir {
                if let Visit::Stop = visit(&info, None)? {
                    break;
                }
                continue;
            }
            let mut file = if info.encrypted {
                let Some(pw) = opts.password.as_deref() else {
                    return Err(ArchiveError::PasswordRequired);
                };
                zip.by_index_decrypt(i, pw.as_bytes())?
            } else {
                zip.by_index(i)?
            };
            if let Visit::Stop = visit(&info, Some(&mut file))? {
                break;
            }
        }
        Ok(())
    }

    fn writer(&self, dst: VolumeWriter, opts: &WriteOptions) -> Result<Box<dyn EntryWriter>> {
        let zip = ZipWriter::new(BufWriter::with_capacity(1 << 20, dst)).set_auto_large_file();
        Ok(Box::new(ZipEntryWriter {
            zip,
            opts: opts.clone(),
        }))
    }
}

struct ZipEntryWriter {
    zip: ZipWriter<BufWriter<VolumeWriter>>,
    opts: WriteOptions,
}

/// Files larger than this are compressed in a streaming fashion on the writer thread.
const PARALLEL_FILE_LIMIT: u64 = 32 << 20;
/// Upper bound of uncompressed data handled by one parallel batch (bounds memory use).
const PARALLEL_BATCH_BYTES: u64 = 192 << 20;

fn base_options(opts: &WriteOptions, meta: &EntryMeta) -> SimpleFileOptions {
    let (method, level) = if opts.level == Level::Store {
        (CompressionMethod::Stored, None)
    } else {
        match opts.method {
            Method::Zstd => (CompressionMethod::Zstd, Some(opts.level.zstd() as i64)),
            Method::Bzip2 => (
                CompressionMethod::Bzip2,
                Some(opts.level.preset9().clamp(1, 9) as i64),
            ),
            _ => (CompressionMethod::Deflated, Some(opts.level.deflate() as i64)),
        }
    };
    let mut o = SimpleFileOptions::default()
        .compression_method(method)
        .compression_level(level)
        .large_file(meta.size >= 0xFFFF_0000);
    if let Some(t) = meta.modified.and_then(system_to_zip_time) {
        o = o.last_modified_time(t);
    }
    if let Some(mode) = meta.unix_mode {
        o = o.unix_permissions(mode & 0o7777);
    }
    o
}

impl ZipEntryWriter {
    fn add_prepared_batch(&mut self, batch: &[&DiskFile], pool: &rayon::ThreadPool, ctx: &TaskCtx) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let opts = &self.opts;
        let prepared: Vec<Result<zip::PreparedZipFile>> = pool.install(|| {
            batch
                .par_iter()
                .map(|f| -> Result<zip::PreparedZipFile> {
                    ctx.checkpoint()?;
                    ctx.progress.set_current(f.name.clone(), f.meta.size);
                    let file = File::open(&f.path).map_err(|e| {
                        ArchiveError::io(trf!("Не вдалося відкрити {}", "Cannot open {}", f.path.display()), e)
                    })?;
                    let mut builder = ZipFileBuilder::new(&f.name, base_options(opts, &f.meta))?;
                    io::copy(&mut ctx.reader(BufReader::with_capacity(1 << 18, file)), &mut builder)?;
                    Ok(builder.finish()?)
                })
                .collect()
        });
        for p in prepared {
            self.zip.add_prepared_file(p?)?;
            ctx.progress.file_finished();
        }
        Ok(())
    }
}

impl EntryWriter for ZipEntryWriter {
    fn add_dir(&mut self, name: &str, meta: &EntryMeta) -> Result<()> {
        let opts = base_options(&self.opts, meta);
        self.zip.add_directory(format!("{name}/"), opts)?;
        Ok(())
    }

    fn add_file(&mut self, name: &str, meta: &EntryMeta, data: &mut dyn Read) -> Result<()> {
        let password = self.opts.password.clone();
        let base = base_options(&self.opts, meta);
        match password.as_deref() {
            Some(pw) => self
                .zip
                .start_file(name, base.with_aes_encryption(AesMode::Aes256, pw))?,
            None => self.zip.start_file(name, base)?,
        }
        io::copy(data, &mut self.zip)?;
        Ok(())
    }

    fn add_disk_files(&mut self, files: &[DiskFile], ctx: &TaskCtx) -> Result<()> {
        let parallel = self.opts.threads > 1
            && self.opts.password.is_none()
            && self.opts.level != Level::Store
            && files.len() > 1;
        let pool = if parallel {
            rayon::ThreadPoolBuilder::new()
                .num_threads(self.opts.threads as usize)
                .build()
                .ok()
        } else {
            None
        };
        let Some(pool) = pool else {
            for f in files {
                ctx.checkpoint()?;
                ctx.progress.set_current(f.name.clone(), f.meta.size);
                let file = File::open(&f.path).map_err(|e| {
                    ArchiveError::io(trf!("Не вдалося відкрити {}", "Cannot open {}", f.path.display()), e)
                })?;
                self.add_file(&f.name, &f.meta, &mut ctx.reader(BufReader::with_capacity(1 << 20, file)))?;
                ctx.progress.file_finished();
            }
            return Ok(());
        };

        let mut batch: Vec<&DiskFile> = Vec::new();
        let mut batch_bytes = 0u64;
        for f in files {
            if f.meta.size > PARALLEL_FILE_LIMIT {
                self.add_prepared_batch(&batch, &pool, ctx)?;
                batch.clear();
                batch_bytes = 0;
                ctx.checkpoint()?;
                ctx.progress.set_current(f.name.clone(), f.meta.size);
                let file = File::open(&f.path).map_err(|e| {
                    ArchiveError::io(trf!("Не вдалося відкрити {}", "Cannot open {}", f.path.display()), e)
                })?;
                self.add_file(&f.name, &f.meta, &mut ctx.reader(BufReader::with_capacity(1 << 20, file)))?;
                ctx.progress.file_finished();
                continue;
            }
            batch_bytes += f.meta.size;
            batch.push(f);
            if batch_bytes >= PARALLEL_BATCH_BYTES || batch.len() >= 512 {
                self.add_prepared_batch(&batch, &pool, ctx)?;
                batch.clear();
                batch_bytes = 0;
            }
        }
        self.add_prepared_batch(&batch, &pool, ctx)?;
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<VolumeWriter> {
        let buf = self.zip.finish()?;
        buf.into_inner()
            .map_err(|e| ArchiveError::io(tr!("Не вдалося записати архів", "Cannot write archive"), e.into_error()))
    }
}
