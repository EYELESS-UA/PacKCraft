//! tar, tar.gz / tar.bz2 / tar.xz / tar.zst and bare .gz / .bz2 / .xz / .zst streams.

use std::io::{self, BufReader, BufWriter, Read, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::error::{ArchiveError, Result};
use super::names::{decode_name, normalize_entry_path};
use super::volume::{ArchiveSource, VolumeWriter};
use super::{
    ArchiveFormat, ArchiveHandler, ArchiveInfo, Codec, EntryInfo, EntryMeta, EntryVisitor,
    EntryWriter, Level, ReadOptions, Visit, WriteOptions,
};

pub struct TarHandler {
    format: ArchiveFormat,
}

impl TarHandler {
    pub fn new(format: ArchiveFormat) -> Self {
        TarHandler { format }
    }
}

/// Wrap a raw stream into the decompressor for `codec`.
pub fn decoder<'a>(codec: Codec, r: Box<dyn Read + 'a>) -> Result<Box<dyn Read + 'a>> {
    Ok(match codec {
        Codec::Gzip => Box::new(flate2::read::MultiGzDecoder::new(r)),
        Codec::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(r)),
        Codec::Xz => Box::new(lzma_rust2::XzReader::new(r, true)),
        Codec::Zstd => Box::new(
            zstd::stream::read::Decoder::new(r)
                .map_err(|e| ArchiveError::io(tr!("Помилка zstd", "zstd error"), e))?,
        ),
    })
}

fn open_stream(src: &ArchiveSource, format: ArchiveFormat) -> Result<Box<dyn Read>> {
    let raw: Box<dyn Read> = Box::new(BufReader::with_capacity(1 << 16, src.open()?));
    match format.codec() {
        Some(c) => decoder(c, raw),
        None => Ok(raw),
    }
}

fn unix_time(secs: u64) -> Option<SystemTime> {
    (secs > 0).then(|| UNIX_EPOCH + Duration::from_secs(secs))
}

fn tar_entry_info<R: Read>(index: usize, e: &tar::Entry<'_, R>, opts: &ReadOptions) -> Option<EntryInfo> {
    let header = e.header();
    let kind = header.entry_type();
    let is_dir = kind.is_dir();
    if !(is_dir || kind.is_file() || kind == tar::EntryType::Continuous) {
        // Skip symlinks, hard links, devices, pax headers...
        return None;
    }
    let raw = e.path_bytes();
    let name = decode_name(&raw, opts.encoding);
    let path = normalize_entry_path(&name);
    if path.is_empty() {
        return None;
    }
    Some(EntryInfo {
        index,
        path,
        is_dir,
        size: if is_dir { 0 } else { header.size().unwrap_or(0) },
        packed_size: None,
        modified: header.mtime().ok().and_then(unix_time),
        attributes: None,
        unix_mode: header.mode().ok(),
        crc32: None,
        encrypted: false,
        method: String::new(),
    })
}

/// Name of the single file inside a bare `.gz` / `.xz` ... stream.
fn bare_name(src: &ArchiveSource) -> String {
    let name = src.logical_name();
    let lower = name.to_lowercase();
    for ext in [".gz", ".bz2", ".xz", ".zst"] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            return name[..name.len() - ext.len()].to_owned();
        }
    }
    format!("{name}.out")
}

impl ArchiveHandler for TarHandler {
    fn list(&self, src: &ArchiveSource, opts: &ReadOptions) -> Result<ArchiveInfo> {
        let mut entries = Vec::new();
        if !self.format.is_tar() {
            // Bare compressed stream: one file; size requires decompressing.
            let mut r = open_stream(src, self.format)?;
            let size = io::copy(&mut r, &mut io::sink())
                .map_err(|e| ArchiveError::io(tr!("Не вдалося розпакувати потік", "Cannot decompress stream"), e))?;
            let modified = std::fs::metadata(&src.path).and_then(|m| m.modified()).ok();
            entries.push(EntryInfo {
                index: 0,
                path: bare_name(src),
                is_dir: false,
                size,
                packed_size: Some(src.total_size()),
                modified,
                attributes: None,
                unix_mode: None,
                crc32: None,
                encrypted: false,
                method: self.format.label().to_owned(),
            });
        } else {
            let r = open_stream(src, self.format)?;
            let mut ar = tar::Archive::new(r);
            let iter = ar
                .entries()
                .map_err(|e| ArchiveError::io(tr!("Не вдалося прочитати tar", "Cannot read tar"), e))?;
            for (i, e) in iter.enumerate() {
                let e = e.map_err(|e| ArchiveError::io(tr!("Пошкоджений tar-архів", "Corrupted tar archive"), e))?;
                if let Some(info) = tar_entry_info(i, &e, opts) {
                    entries.push(info);
                }
            }
        }
        Ok(ArchiveInfo {
            format: self.format,
            entries,
            solid: self.format.codec().is_some(),
            encrypted_headers: false,
            has_encrypted: false,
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
        if !self.format.is_tar() {
            let mut r = open_stream(src, self.format)?;
            let modified = std::fs::metadata(&src.path).and_then(|m| m.modified()).ok();
            let info = EntryInfo {
                index: 0,
                path: bare_name(src),
                is_dir: false,
                // Unknown without decompressing twice; progress uses the listed size.
                size: 0,
                packed_size: None,
                modified,
                attributes: None,
                unix_mode: None,
                crc32: None,
                encrypted: false,
                method: String::new(),
            };
            visit(&info, Some(&mut r))?;
            return Ok(());
        }
        let r = open_stream(src, self.format)?;
        let mut ar = tar::Archive::new(r);
        let iter = ar
            .entries()
            .map_err(|e| ArchiveError::io(tr!("Не вдалося прочитати tar", "Cannot read tar"), e))?;
        for (i, e) in iter.enumerate() {
            let mut e = e.map_err(|e| ArchiveError::io(tr!("Пошкоджений tar-архів", "Corrupted tar archive"), e))?;
            let Some(info) = tar_entry_info(i, &e, opts) else {
                continue;
            };
            let flow = if info.is_dir {
                visit(&info, None)?
            } else {
                visit(&info, Some(&mut e))?
            };
            if let Visit::Stop = flow {
                break;
            }
        }
        Ok(())
    }

    fn writer(&self, dst: VolumeWriter, opts: &WriteOptions) -> Result<Box<dyn EntryWriter>> {
        let sink = CodecWriter::new(self.format.codec(), dst, opts)?;
        if self.format.is_tar() {
            let mut builder = tar::Builder::new(sink);
            builder.mode(tar::HeaderMode::Complete);
            Ok(Box::new(TarWriter {
                builder: Some(builder),
            }))
        } else {
            Ok(Box::new(BareWriter {
                sink: Some(sink),
                written: false,
            }))
        }
    }
}

/// Compressing sink over a [`VolumeWriter`].
enum CodecWriter {
    Plain(BufWriter<VolumeWriter>),
    Gzip(flate2::write::GzEncoder<BufWriter<VolumeWriter>>),
    Bzip2(bzip2::write::BzEncoder<BufWriter<VolumeWriter>>),
    Xz(lzma_rust2::XzWriter<BufWriter<VolumeWriter>>),
    XzMt(lzma_rust2::XzWriterMt<BufWriter<VolumeWriter>>),
    Zstd(zstd::stream::write::Encoder<'static, BufWriter<VolumeWriter>>),
}

impl CodecWriter {
    fn new(codec: Option<Codec>, dst: VolumeWriter, opts: &WriteOptions) -> Result<Self> {
        let w = BufWriter::with_capacity(1 << 20, dst);
        let store = opts.level == Level::Store;
        Ok(match codec {
            None => CodecWriter::Plain(w),
            Some(Codec::Gzip) => CodecWriter::Gzip(flate2::write::GzEncoder::new(
                w,
                flate2::Compression::new(if store { 0 } else { opts.level.deflate() }),
            )),
            Some(Codec::Bzip2) => CodecWriter::Bzip2(bzip2::write::BzEncoder::new(
                w,
                bzip2::Compression::new(opts.level.preset9().clamp(1, 9)),
            )),
            Some(Codec::Xz) => {
                let mut xo = lzma_rust2::XzOptions::with_preset(opts.level.preset9());
                if opts.threads > 1 {
                    xo.block_size = std::num::NonZeroU64::new(
                        (xo.lzma_options.dict_size as u64 * 3).max(1 << 20),
                    );
                    CodecWriter::XzMt(
                        lzma_rust2::XzWriterMt::new(w, xo, opts.threads)
                            .map_err(|e| ArchiveError::io(tr!("Помилка xz", "xz error"), e))?,
                    )
                } else {
                    CodecWriter::Xz(
                        lzma_rust2::XzWriter::new(w, xo)
                            .map_err(|e| ArchiveError::io(tr!("Помилка xz", "xz error"), e))?,
                    )
                }
            }
            Some(Codec::Zstd) => CodecWriter::Zstd(
                zstd::stream::write::Encoder::new(w, opts.level.zstd())
                    .map_err(|e| ArchiveError::io(tr!("Помилка zstd", "zstd error"), e))?,
            ),
        })
    }

    fn finish(self) -> Result<VolumeWriter> {
        let ctx = tr!("Не вдалося завершити стиснення", "Cannot finish compression");
        let buf = match self {
            CodecWriter::Plain(w) => w,
            CodecWriter::Gzip(e) => e.finish().map_err(|e| ArchiveError::io(ctx, e))?,
            CodecWriter::Bzip2(e) => e.finish().map_err(|e| ArchiveError::io(ctx, e))?,
            CodecWriter::Xz(e) => e.finish().map_err(|e| ArchiveError::io(ctx, e))?,
            CodecWriter::XzMt(e) => e.finish().map_err(|e| ArchiveError::io(ctx, e))?,
            CodecWriter::Zstd(e) => e.finish().map_err(|e| ArchiveError::io(ctx, e))?,
        };
        buf.into_inner()
            .map_err(|e| ArchiveError::io(tr!("Не вдалося записати архів", "Cannot write archive"), e.into_error()))
    }
}

impl Write for CodecWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            CodecWriter::Plain(w) => w.write(buf),
            CodecWriter::Gzip(w) => w.write(buf),
            CodecWriter::Bzip2(w) => w.write(buf),
            CodecWriter::Xz(w) => w.write(buf),
            CodecWriter::XzMt(w) => w.write(buf),
            CodecWriter::Zstd(w) => w.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            CodecWriter::Plain(w) => w.flush(),
            CodecWriter::Gzip(w) => w.flush(),
            CodecWriter::Bzip2(w) => w.flush(),
            CodecWriter::Xz(w) => w.flush(),
            CodecWriter::XzMt(w) => w.flush(),
            CodecWriter::Zstd(w) => w.flush(),
        }
    }
}

struct TarWriter {
    builder: Option<tar::Builder<CodecWriter>>,
}

fn header_for(meta: &EntryMeta, is_dir: bool) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(if is_dir {
        tar::EntryType::Directory
    } else {
        tar::EntryType::Regular
    });
    h.set_size(if is_dir { 0 } else { meta.size });
    let mode = meta.unix_mode.map(|m| m & 0o7777).unwrap_or({
        let ro = meta.attributes.is_some_and(|a| a & 1 != 0);
        match (is_dir, ro) {
            (true, _) => 0o755,
            (false, true) => 0o444,
            (false, false) => 0o644,
        }
    });
    h.set_mode(mode);
    let mtime = meta
        .modified
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    h.set_mtime(mtime);
    h
}

impl TarWriter {
    fn b(&mut self) -> Result<&mut tar::Builder<CodecWriter>> {
        self.builder
            .as_mut()
            .ok_or_else(|| ArchiveError::other(tr!("tar-архів уже закрито", "tar archive is already closed")))
    }
}

impl EntryWriter for TarWriter {
    fn add_dir(&mut self, name: &str, meta: &EntryMeta) -> Result<()> {
        let mut h = header_for(meta, true);
        self.b()?
            .append_data(&mut h, format!("{name}/"), io::empty())
            .map_err(|e| ArchiveError::io(trf!("Не вдалося додати {name}", "Cannot add {name}"), e))
    }

    fn add_file(&mut self, name: &str, meta: &EntryMeta, data: &mut dyn Read) -> Result<()> {
        let mut h = header_for(meta, false);
        // tar needs the exact size up front; the reader must deliver exactly `meta.size` bytes.
        let mut limited = ExactReader {
            inner: data,
            left: meta.size,
        };
        self.b()?
            .append_data(&mut h, name, &mut limited)
            .map_err(|e| ArchiveError::io(trf!("Не вдалося додати {name}", "Cannot add {name}"), e))
    }

    fn finish(mut self: Box<Self>) -> Result<VolumeWriter> {
        let builder = self
            .builder
            .take()
            .ok_or_else(|| ArchiveError::other(tr!("tar-архів уже закрито", "tar archive is already closed")))?;
        let sink = builder
            .into_inner()
            .map_err(|e| ArchiveError::io(tr!("Не вдалося завершити tar", "Cannot finish tar"), e))?;
        sink.finish()
    }
}

/// Delivers exactly `left` bytes: truncates longer input, zero-pads shorter input
/// (a file that shrank while being archived must not corrupt the tar stream).
struct ExactReader<'a> {
    inner: &'a mut dyn Read,
    left: u64,
}

impl Read for ExactReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let max = buf.len().min(self.left.min(usize::MAX as u64) as usize);
        let n = self.inner.read(&mut buf[..max])?;
        let n = if n == 0 {
            buf[..max].fill(0);
            max
        } else {
            n
        };
        self.left -= n as u64;
        Ok(n)
    }
}

struct BareWriter {
    sink: Option<CodecWriter>,
    written: bool,
}

impl EntryWriter for BareWriter {
    fn add_dir(&mut self, _name: &str, _meta: &EntryMeta) -> Result<()> {
        Err(ArchiveError::Unsupported(
            tr!("цей формат зберігає лише один файл без папок", "this format stores only a single file without folders").into(),
        ))
    }

    fn add_file(&mut self, _name: &str, _meta: &EntryMeta, data: &mut dyn Read) -> Result<()> {
        if self.written {
            return Err(ArchiveError::Unsupported(
                tr!("цей формат може містити лише один файл — використайте tar.*", "this format can contain only a single file; use tar.*").into(),
            ));
        }
        let sink = self
            .sink
            .as_mut()
            .ok_or_else(|| ArchiveError::other(tr!("потік уже закрито", "stream is already closed")))?;
        io::copy(data, sink)?;
        self.written = true;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<VolumeWriter> {
        self.sink
            .take()
            .ok_or_else(|| ArchiveError::other(tr!("потік уже закрито", "stream is already closed")))?
            .finish()
    }
}
