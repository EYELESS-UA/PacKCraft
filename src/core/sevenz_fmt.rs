//! 7z support via `sevenz-rust2` (LZMA2 / LZMA / PPMd / BZip2 / Deflate, AES-256).

use std::io::{BufReader, BufWriter, Cursor, Read};
use std::time::SystemTime;

use sevenz_rust2::encoder_options::{
    AesEncoderOptions, Bzip2Options, DeflateOptions, Lzma2Options, LzmaOptions, PpmdOptions,
};
use sevenz_rust2::{
    Archive, ArchiveEntry, ArchiveReader, ArchiveWriter, EncoderConfiguration, EncoderMethod,
    NtTime, Password, SourceReader,
};

use super::error::{ArchiveError, Result};
use super::names::normalize_entry_path;
use super::volume::{ArchiveSource, VolumeReader, VolumeWriter};
use super::{
    ArchiveFormat, ArchiveHandler, ArchiveInfo, EntryInfo, EntryMeta, EntryVisitor, EntryWriter,
    Level, Method, ReadOptions, Visit, WriteOptions, default_threads,
};

pub struct SevenZHandler;

fn password(opts: &ReadOptions) -> Password {
    match opts.password.as_deref() {
        Some(p) if !p.is_empty() => Password::from(p),
        _ => Password::empty(),
    }
}

fn basic_info(index: usize, e: &ArchiveEntry) -> EntryInfo {
    let (attributes, unix_mode) = if e.has_windows_attributes {
        let a = e.windows_attributes;
        let unix = (a & 0x8000 != 0).then_some(a >> 16);
        (Some(a & 0x7FFF), unix)
    } else {
        (None, None)
    };
    EntryInfo {
        index,
        path: normalize_entry_path(e.name()),
        is_dir: e.is_directory(),
        size: e.size,
        packed_size: (e.compressed_size > 0 || e.size == 0).then_some(e.compressed_size),
        modified: e
            .has_last_modified_date
            .then(|| SystemTime::from(e.last_modified_date)),
        attributes,
        unix_mode,
        crc32: (e.has_crc && !e.is_directory()).then_some(e.crc as u32),
        encrypted: false,
        method: String::new(),
    }
}

fn open_reader(src: &ArchiveSource) -> Result<BufReader<VolumeReader>> {
    Ok(BufReader::with_capacity(1 << 16, src.open()?))
}

impl ArchiveHandler for SevenZHandler {
    fn list(&self, src: &ArchiveSource, opts: &ReadOptions) -> Result<ArchiveInfo> {
        let mut r = open_reader(src)?;
        let pw = password(opts);
        let archive = Archive::read(&mut r, &pw)?;

        let block_methods: Vec<(String, bool)> = archive
            .blocks
            .iter()
            .map(|b| {
                let mut encrypted = false;
                let names: Vec<&str> = b
                    .coders
                    .iter()
                    .map(|c| {
                        let id = c.encoder_method_id();
                        if id == EncoderMethod::ID_AES256_SHA256 {
                            encrypted = true;
                        }
                        EncoderMethod::by_id(id).map(|m| m.name()).unwrap_or("?")
                    })
                    .collect();
                (names.join(" "), encrypted)
            })
            .collect();

        let mut entries = Vec::with_capacity(archive.files.len());
        for (i, f) in archive.files.iter().enumerate() {
            let mut info = basic_info(i, f);
            if info.path.is_empty() {
                continue;
            }
            if let Some(Some(b)) = archive.stream_map.file_block_index.get(i)
                && let Some((m, enc)) = block_methods.get(*b)
            {
                info.method = m.clone();
                info.encrypted = *enc;
            }
            entries.push(info);
        }
        let has_encrypted = block_methods.iter().any(|(_, e)| *e);
        Ok(ArchiveInfo {
            format: ArchiveFormat::SevenZ,
            entries,
            solid: archive.is_solid,
            encrypted_headers: has_encrypted && opts.password.is_some() && {
                // Header is encrypted if it can't be read without the password.
                let mut r2 = open_reader(src)?;
                matches!(
                    Archive::read(&mut r2, &Password::empty()),
                    Err(sevenz_rust2::Error::PasswordRequired)
                )
            },
            has_encrypted,
            physical_size: 0,
            comment: String::new(),
        })
    }

    fn read_entries(
        &self,
        src: &ArchiveSource,
        opts: &ReadOptions,
        visit: &mut EntryVisitor<'_>,
    ) -> Result<()> {
        let r = open_reader(src)?;
        let mut reader = ArchiveReader::new(r, password(opts))?;
        reader.set_thread_count(default_threads());
        let mut err: Option<ArchiveError> = None;
        let mut index = 0usize;
        let res = reader.for_each_entries(|entry, data| {
            let info = basic_info(index, entry);
            index += 1;
            if info.path.is_empty() {
                return Ok(true);
            }
            let r = if info.is_dir {
                visit(&info, None)
            } else {
                visit(&info, Some(data))
            };
            match r {
                Ok(Visit::Continue) => Ok(true),
                Ok(Visit::Stop) => Ok(false),
                Err(e) => {
                    err = Some(e);
                    Ok(false)
                }
            }
        });
        if let Some(e) = err {
            return Err(e);
        }
        res.map_err(|e| match e {
            sevenz_rust2::Error::ChecksumVerificationFailed if opts.password.is_some() => {
                ArchiveError::WrongPassword
            }
            other => other.into(),
        })
    }

    fn writer(&self, dst: VolumeWriter, opts: &WriteOptions) -> Result<Box<dyn EntryWriter>> {
        let mut w = ArchiveWriter::new(BufWriter::with_capacity(1 << 20, dst))?;
        let mut methods: Vec<EncoderConfiguration> = Vec::new();
        if let Some(pw) = opts.password.as_deref().filter(|p| !p.is_empty()) {
            methods.push(AesEncoderOptions::new(Password::from(pw)).into());
        }
        let level = opts.level.preset9();
        let threads = opts.threads.max(1);
        methods.push(if opts.level == Level::Store {
            EncoderMethod::COPY.into()
        } else {
            match opts.method {
                Method::Lzma => LzmaOptions::from_level(level).into(),
                Method::Ppmd => PpmdOptions::from_level(level).into(),
                Method::Bzip2 => Bzip2Options::from_level(level.max(1)).into(),
                Method::Deflate => DeflateOptions::from_level(level).into(),
                _ => {
                    if threads > 1 {
                        Lzma2Options::from_level_mt(level, threads, 4 << 20).into()
                    } else {
                        Lzma2Options::from_level(level).into()
                    }
                }
            }
        });
        w.set_content_methods(methods);
        w.set_encrypt_header(opts.encrypt_names && opts.password.is_some());
        Ok(Box::new(SevenZWriter {
            w,
            solid: opts.solid && opts.level != Level::Store,
            batch_entries: Vec::new(),
            batch_data: Vec::new(),
            batch_bytes: 0,
        }))
    }
}

/// Files up to this size are collected into solid blocks.
const SOLID_FILE_LIMIT: u64 = 8 << 20;
/// Uncompressed size of one solid block.
const SOLID_BLOCK_BYTES: u64 = 64 << 20;

struct SevenZWriter {
    w: ArchiveWriter<BufWriter<VolumeWriter>>,
    solid: bool,
    batch_entries: Vec<ArchiveEntry>,
    batch_data: Vec<Vec<u8>>,
    batch_bytes: u64,
}

fn apply_meta(entry: &mut ArchiveEntry, meta: &EntryMeta, is_dir: bool) {
    if let Some(t) = meta.modified
        && let Ok(nt) = NtTime::try_from(t)
    {
        entry.last_modified_date = nt;
        entry.has_last_modified_date = true;
    }
    let mut attrs = meta.attributes.unwrap_or(if is_dir { 0x10 } else { 0x20 });
    if let Some(mode) = meta.unix_mode {
        attrs |= 0x8000 | ((mode & 0xFFFF) << 16);
    }
    entry.has_windows_attributes = true;
    entry.windows_attributes = attrs;
}

impl SevenZWriter {
    fn flush_batch(&mut self) -> Result<()> {
        if self.batch_entries.is_empty() {
            return Ok(());
        }
        let entries = std::mem::take(&mut self.batch_entries);
        let readers: Vec<SourceReader<Cursor<Vec<u8>>>> = std::mem::take(&mut self.batch_data)
            .into_iter()
            .map(|d| SourceReader::new(Cursor::new(d)))
            .collect();
        self.batch_bytes = 0;
        self.w.push_archive_entries(entries, readers)?;
        Ok(())
    }
}

impl EntryWriter for SevenZWriter {
    fn add_dir(&mut self, name: &str, meta: &EntryMeta) -> Result<()> {
        let mut e = ArchiveEntry::new_directory(name);
        apply_meta(&mut e, meta, true);
        self.w.push_archive_entry::<&[u8]>(e, None)?;
        Ok(())
    }

    fn add_file(&mut self, name: &str, meta: &EntryMeta, data: &mut dyn Read) -> Result<()> {
        let mut e = ArchiveEntry::new_file(name);
        apply_meta(&mut e, meta, false);
        if meta.size == 0 {
            // Still drain the reader (it may be a stream with unknown size).
            let mut buf = Vec::new();
            data.read_to_end(&mut buf)?;
            if buf.is_empty() {
                self.w.push_archive_entry::<&[u8]>(e, None)?;
            } else {
                self.w.push_archive_entry(e, Some(Cursor::new(buf)))?;
            }
            return Ok(());
        }
        if self.solid && meta.size <= SOLID_FILE_LIMIT {
            let mut buf = Vec::with_capacity(meta.size as usize);
            data.read_to_end(&mut buf)?;
            self.batch_bytes += buf.len() as u64;
            self.batch_entries.push(e);
            self.batch_data.push(buf);
            if self.batch_bytes >= SOLID_BLOCK_BYTES {
                self.flush_batch()?;
            }
            return Ok(());
        }
        self.flush_batch()?;
        self.w.push_archive_entry(e, Some(data))?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<VolumeWriter> {
        self.flush_batch()?;
        let this = *self;
        let buf = this
            .w
            .finish()
            .map_err(|e| ArchiveError::io(tr!("Не вдалося завершити 7z-архів", "Cannot finish 7z archive"), e))?;
        buf.into_inner()
            .map_err(|e| ArchiveError::io(tr!("Не вдалося записати архів", "Cannot write archive"), e.into_error()))
    }
}
