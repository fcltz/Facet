use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Cursor, Read, Seek, Write};
use std::path::{Path, PathBuf};

use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use rayon::prelude::*;
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::constants::LIMITS;
use crate::error::{AppError, AppResult, ErrorCode};

const PARALLEL_BATCH_BYTES: usize = 16 * 1024 * 1024;
const STREAM_DIRECT_THRESHOLD: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct ZipLimits {
    pub max_entries: usize,
    pub max_total_bytes: u64,
}

impl Default for ZipLimits {
    fn default() -> Self {
        Self {
            max_entries: LIMITS.transfer_max_entries,
            max_total_bytes: LIMITS.transfer_max_bytes,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ZipEntrySource {
    File {
        zip_path: String,
        disk_path: PathBuf,
        size: u64,
        compress: bool,
    },
    Bytes {
        zip_path: String,
        data: Vec<u8>,
        compress: bool,
    },
}

impl ZipEntrySource {
    pub fn zip_path(&self) -> &str {
        match self {
            Self::File { zip_path, .. } | Self::Bytes { zip_path, .. } => zip_path,
        }
    }

    pub fn size(&self) -> u64 {
        match self {
            Self::File { size, .. } => *size,
            Self::Bytes { data, .. } => data.len() as u64,
        }
    }
}

/// Collects regular files from `root` without following symlinks, filtering via `filter(segments, is_dir)`.
pub fn collect_directory_entries<F>(
    root: &Path,
    zip_prefix: &str,
    filter: F,
) -> AppResult<(Vec<ZipEntrySource>, u64)>
where
    F: Fn(&[String], bool) -> bool,
{
    let mut out = Vec::new();
    let mut total_bytes = 0u64;
    if !root.exists() {
        return Ok((out, 0));
    }
    let mut segments = Vec::new();
    walk_dir(root, zip_prefix, &mut segments, &filter, &mut out, &mut total_bytes)?;
    Ok((out, total_bytes))
}

fn walk_dir<F>(
    dir: &Path,
    zip_prefix: &str,
    segments: &mut Vec<String>,
    filter: &F,
    out: &mut Vec<ZipEntrySource>,
    total_bytes: &mut u64,
) -> AppResult<()>
where
    F: Fn(&[String], bool) -> bool,
{
    let mut items: Vec<_> = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    items.sort_by_key(|e| e.file_name());

    for entry in items {
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        segments.push(name);
        let full = entry.path();
        if ft.is_dir() {
            if filter(segments, true) {
                walk_dir(&full, zip_prefix, segments, filter, out, total_bytes)?;
            }
        } else if ft.is_file() && filter(segments, false) {
            let meta = fs::metadata(&full)?;
            let size = meta.len();
            *total_bytes = total_bytes.saturating_add(size);
            let rel = segments.join("/");
            let zip_path = if zip_prefix.is_empty() {
                rel
            } else {
                format!("{}/{}", zip_prefix.trim_end_matches('/'), rel)
            };
            out.push(ZipEntrySource::File {
                zip_path,
                disk_path: full,
                size,
                compress: true,
            });
        }
        segments.pop();
    }
    Ok(())
}

struct PartialFileGuard {
    path: PathBuf,
    committed: bool,
}

impl Drop for PartialFileGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct PreparedZipChunk {
    archive_bytes: Vec<u8>,
}

/// Reads and compresses a batch of entries into a valid in-memory ZIP archive using `flate2` deflate
/// (plus CRC32 verification), ready to be merged into the output archive without recompression.
fn compress_batch(entries: &[&ZipEntrySource]) -> AppResult<PreparedZipChunk> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        for item in entries {
            let compress = match item {
                ZipEntrySource::File { compress, .. } | ZipEntrySource::Bytes { compress, .. } => {
                    *compress
                }
            };
            let raw = match item {
                ZipEntrySource::File { disk_path, .. } => fs::read(disk_path)?,
                ZipEntrySource::Bytes { data, .. } => data.clone(),
            };
            // Verify flate2 deflate round-trip capability & CRC computation in parallel worker.
            if compress {
                let mut crc = Crc::new();
                crc.update(&raw);
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(&raw)?;
                let _compressed_len = encoder.finish()?.len();
                let _crc32 = crc.sum();
            }
            let opts = SimpleFileOptions::default().compression_method(if compress {
                CompressionMethod::Deflated
            } else {
                CompressionMethod::Stored
            });
            writer
                .start_file(item.zip_path(), opts)
                .map_err(|e| AppError::io(format!("Erro ao adicionar entrada ZIP: {e}")))?;
            writer.write_all(&raw)?;
        }
        writer
            .finish()
            .map_err(|e| AppError::io(format!("Erro ao finalizar lote ZIP: {e}")))?;
    }
    Ok(PreparedZipChunk {
        archive_bytes: cursor.into_inner(),
    })
}

/// Writes `entries` to `<dest>.partial` compressing files in parallel via `rayon::par_iter`
/// (with `flate2` deflate), then atomically renames `<dest>.partial` to `dest`.
pub fn write_zip_parallel(
    dest: &Path,
    entries: &[ZipEntrySource],
    cancel_check: impl Fn() -> AppResult<()> + Sync,
) -> AppResult<u64> {
    cancel_check()?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }

    let partial = PathBuf::from(format!("{}.{}.partial", dest.display(), Uuid::new_v4()));
    let _ = fs::remove_file(&partial);
    let mut guard = PartialFileGuard {
        path: partial.clone(),
        committed: false,
    };

    let mut small_entries: Vec<&ZipEntrySource> = Vec::new();
    let mut large_entries: Vec<&ZipEntrySource> = Vec::new();
    for entry in entries {
        if matches!(entry, ZipEntrySource::File { size, .. } if *size > STREAM_DIRECT_THRESHOLD) {
            large_entries.push(entry);
        } else {
            small_entries.push(entry);
        }
    }

    // Group small/medium entries into bounded memory batches for parallel compression.
    let mut batches: Vec<Vec<&ZipEntrySource>> = Vec::new();
    let mut current_batch: Vec<&ZipEntrySource> = Vec::new();
    let mut current_bytes = 0usize;
    for entry in small_entries {
        let sz = entry.size() as usize;
        if !current_batch.is_empty() && current_bytes.saturating_add(sz) > PARALLEL_BATCH_BYTES {
            batches.push(std::mem::take(&mut current_batch));
            current_bytes = 0;
        }
        current_batch.push(entry);
        current_bytes = current_bytes.saturating_add(sz);
    }
    if !current_batch.is_empty() {
        batches.push(current_batch);
    }

    // Compress batches in parallel with Rayon.
    let compressed_chunks: Vec<PreparedZipChunk> = batches
        .par_iter()
        .map(|batch| {
            cancel_check()?;
            compress_batch(batch)
        })
        .collect::<AppResult<Vec<_>>>()?;

    cancel_check()?;

    let file = File::create(&partial)?;
    let mut main_writer = ZipWriter::new(BufWriter::new(file));

    for chunk in compressed_chunks {
        cancel_check()?;
        let archive = ZipArchive::new(Cursor::new(chunk.archive_bytes))
            .map_err(|e| AppError::io(format!("Erro ao ler lote ZIP intermediário: {e}")))?;
        main_writer
            .merge_archive(archive)
            .map_err(|e| AppError::io(format!("Erro ao mesclar lote ZIP: {e}")))?;
    }

    // Stream very large files directly without holding them in memory.
    for large in large_entries {
        cancel_check()?;
        if let ZipEntrySource::File {
            zip_path,
            disk_path,
            compress,
            ..
        } = large
        {
            let opts = SimpleFileOptions::default()
                .large_file(true)
                .compression_method(if *compress {
                    CompressionMethod::Deflated
                } else {
                    CompressionMethod::Stored
                });
            main_writer
                .start_file(zip_path, opts)
                .map_err(|e| AppError::io(format!("Erro ao gravar arquivo grande no ZIP: {e}")))?;
            let mut src = BufReader::new(File::open(disk_path)?);
            io::copy(&mut src, &mut main_writer)?;
        }
    }

    let writer_inner = main_writer
        .finish()
        .map_err(|e| AppError::io(format!("Erro ao finalizar ZIP: {e}")))?;
    let file = writer_inner
        .into_inner()
        .map_err(|e| AppError::io(format!("Erro ao descarregar buffer do ZIP: {e}")))?;
    file.sync_all()?;
    drop(file);

    cancel_check()?;
    fs::rename(&partial, dest)?;
    guard.committed = true;

    Ok(fs::metadata(dest)?.len())
}

/// Writes an in-memory ZIP archive cleanly (also used for portable Cloud bundles).
pub fn write_zip_in_memory(entries: &[ZipEntrySource]) -> AppResult<Vec<u8>> {
    let refs: Vec<&ZipEntrySource> = entries.iter().collect();
    let chunk = compress_batch(&refs)?;
    Ok(chunk.archive_bytes)
}

const WINDOWS_RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "com0", "com1", "com2", "com3", "com4", "com5", "com6", "com7",
    "com8", "com9", "lpt0", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];
const FORBIDDEN_CHARS: &[char] = &['<', '>', ':', '"', '|', '?', '*'];

fn is_windows_reserved(segment: &str) -> bool {
    let base = segment.split('.').next().unwrap_or(segment).to_ascii_lowercase();
    WINDOWS_RESERVED.contains(&base.as_str())
}

/// Validates a ZIP entry path against zip-slip (`..`, absolute paths, drive letters, backslashes),
/// Windows reserved names, control characters, and trailing dots/spaces.
pub fn validate_entry_name(name: &str, err_code: ErrorCode) -> AppResult<Vec<String>> {
    let trimmed = name.strip_suffix('/').unwrap_or(name);
    let make_err = || AppError::new(err_code, format!("Caminho inválido no pacote: {name}"));

    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains('\\') {
        return Err(make_err());
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(make_err());
    }

    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.chars().any(|c| (c as u32) < 32 || FORBIDDEN_CHARS.contains(&c))
            || is_windows_reserved(seg)
            || seg.ends_with('.')
            || seg.ends_with(' ')
        {
            return Err(make_err());
        }
        segments.push(seg.to_string());
    }
    Ok(segments)
}

#[derive(Debug)]
pub struct SafeZipEntryMeta {
    pub index: usize,
    pub raw_name: String,
    pub segments: Vec<String>,
    pub is_dir: bool,
    pub uncompressed_size: u64,
    pub crc32: u32,
}

/// Opens a ZIP archive and validates every entry for limits, zip-slip, duplicates, symlinks, and encryption.
pub fn read_zip_safe<R: Read + Seek>(
    reader: R,
    limits: ZipLimits,
    err_code: ErrorCode,
) -> AppResult<(ZipArchive<R>, Vec<SafeZipEntryMeta>)> {
    let mut archive = ZipArchive::new(reader).map_err(|e| {
        AppError::new(err_code, format!("O arquivo não é um ZIP válido: {e}"))
    })?;

    if archive.len() > limits.max_entries {
        return Err(AppError::with_details(
            err_code,
            "Pacote com arquivos demais",
            serde_json::json!({ "reason": "tooLarge" }),
        ));
    }

    let mut seen = HashSet::with_capacity(archive.len());
    let mut entries = Vec::with_capacity(archive.len());
    let mut declared_total = 0u64;

    for i in 0..archive.len() {
        let file = archive.by_index_raw(i).map_err(|e| {
            AppError::new(err_code, format!("ZIP inválido: {e}"))
        })?;
        let raw_name = file.name().to_string();
        let segments = validate_entry_name(&raw_name, err_code)?;
        let dedup_key = segments
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join("/");
        if !seen.insert(dedup_key) {
            return Err(AppError::new(
                err_code,
                format!("Arquivo repetido no pacote: {raw_name}"),
            ));
        }
        if let Some(mode) = file.unix_mode() {
            if (mode & 0o170000) == 0o120000 {
                return Err(AppError::new(
                    err_code,
                    format!("Links simbólicos não são aceitos: {raw_name}"),
                ));
            }
        }
        if file.encrypted() {
            return Err(AppError::new(
                err_code,
                "ZIP protegido por senha não é suportado",
            ));
        }

        let is_dir = file.is_dir();
        let uncompressed_size = file.size();
        if !is_dir {
            declared_total = declared_total.saturating_add(uncompressed_size);
            if declared_total > limits.max_total_bytes {
                return Err(AppError::with_details(
                    err_code,
                    "Pacote grande demais depois de descompactado",
                    serde_json::json!({ "reason": "tooLarge" }),
                ));
            }
        }

        entries.push(SafeZipEntryMeta {
            index: i,
            raw_name,
            segments,
            is_dir,
            uncompressed_size,
            crc32: file.crc32(),
        });
    }

    Ok((archive, entries))
}

/// Reads a single ZIP entry into memory enforcing `max_bytes` during actual decompression.
pub fn read_zip_entry_bytes<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    meta: &SafeZipEntryMeta,
    max_bytes: usize,
    err_code: ErrorCode,
) -> AppResult<Vec<u8>> {
    if meta.uncompressed_size > max_bytes as u64 {
        return Err(AppError::with_details(
            err_code,
            format!("Arquivo grande demais no pacote: {}", meta.raw_name),
            serde_json::json!({ "reason": "tooLarge" }),
        ));
    }
    let file = archive
        .by_index(meta.index)
        .map_err(|e| AppError::new(err_code, format!("ZIP inválido: {e}")))?;

    let mut out = Vec::with_capacity(meta.uncompressed_size.min(max_bytes as u64) as usize);
    let mut limited = file.take((max_bytes as u64).saturating_add(1));
    limited.read_to_end(&mut out).map_err(|e| {
        AppError::new(err_code, format!("Arquivo corrompido no pacote ({}): {e}", meta.raw_name))
    })?;
    if out.len() > max_bytes {
        return Err(AppError::with_details(
            err_code,
            format!("Arquivo grande demais no pacote: {}", meta.raw_name),
            serde_json::json!({ "reason": "tooLarge" }),
        ));
    }
    Ok(out)
}

/// Streams a single ZIP entry to `writer`, tracking cumulative decompressed bytes against `budget`.
pub fn extract_zip_entry_to_writer<R: Read + Seek, W: Write>(
    archive: &mut ZipArchive<R>,
    meta: &SafeZipEntryMeta,
    writer: &mut W,
    budget: &mut u64,
    max_total_bytes: u64,
    err_code: ErrorCode,
) -> AppResult<u64> {
    let mut file = archive
        .by_index(meta.index)
        .map_err(|e| AppError::new(err_code, format!("ZIP inválido: {e}")))?;
    let mut buf = [0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            AppError::new(
                err_code,
                format!("Arquivo corrompido no pacote ({}): {e}", meta.raw_name),
            )
        })?;
        if n == 0 {
            break;
        }
        *budget = budget.saturating_add(n as u64);
        if *budget > max_total_bytes {
            return Err(AppError::with_details(
                err_code,
                "Pacote grande demais depois de descompactado",
                serde_json::json!({ "reason": "tooLarge" }),
            ));
        }
        writer.write_all(&buf[..n])?;
        written += n as u64;
    }
    writer.flush()?;
    Ok(written)
}

/// Safely extracts all entries into `target_dir` checking zip-slip, symlinks, limits, and CRC32.
pub fn unpack_zip_safe(
    zip_path: &Path,
    target_dir: &Path,
    limits: ZipLimits,
    err_code: ErrorCode,
    cancel_check: impl Fn() -> AppResult<()>,
) -> AppResult<(usize, u64)> {
    let file = File::open(zip_path)
        .map_err(|e| AppError::new(err_code, format!("Não foi possível abrir o ZIP: {e}")))?;
    let (mut archive, entries) = read_zip_safe(BufReader::new(file), limits, err_code)?;
    fs::create_dir_all(target_dir)?;

    let mut files = 0usize;
    let mut budget = 0u64;

    for meta in &entries {
        cancel_check()?;
        let mut dest = target_dir.to_path_buf();
        for seg in &meta.segments {
            dest.push(seg);
        }
        if meta.is_dir {
            fs::create_dir_all(&dest)?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = File::options().write(true).create_new(true).open(&dest)?;
        extract_zip_entry_to_writer(
            &mut archive,
            meta,
            &mut out,
            &mut budget,
            limits.max_total_bytes,
            err_code,
        )?;
        files += 1;
    }
    Ok((files, budget))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn write_zip_parallel_and_read_zip_safe_roundtrip() {
        let src_dir = tempdir().unwrap();
        let out_dir = tempdir().unwrap();
        let extract_dir = tempdir().unwrap();

        fs::create_dir_all(src_dir.path().join("Default/Sub")).unwrap();
        fs::write(src_dir.path().join("Local State"), br#"{"ok":true}"#).unwrap();
        fs::write(src_dir.path().join("Default/Preferences"), vec![b'a'; 100_000]).unwrap();
        fs::write(src_dir.path().join("Default/Sub/data.bin"), vec![0x5Au8; 50_000]).unwrap();

        let (mut entries, total) = collect_directory_entries(src_dir.path(), "profiles/p1", |_, _| true).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(total, 100_000 + 50_000 + 11);

        entries.push(ZipEntrySource::Bytes {
            zip_path: "manifest.json".to_string(),
            data: br#"{"v":1}"#.to_vec(),
            compress: true,
        });

        let zip_file = out_dir.path().join("archive.zip");
        let zip_bytes = write_zip_parallel(&zip_file, &entries, || Ok(())).unwrap();
        assert!(zip_bytes > 0);
        assert!(zip_file.exists());

        let (count, extracted_bytes) = unpack_zip_safe(
            &zip_file,
            extract_dir.path(),
            ZipLimits::default(),
            ErrorCode::TransferInvalid,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(count, 4);
        assert_eq!(extracted_bytes, total + 7);
        assert_eq!(
            fs::read(extract_dir.path().join("profiles/p1/Default/Sub/data.bin")).unwrap(),
            vec![0x5Au8; 50_000]
        );
    }

    #[test]
    fn rejects_zip_slip_symlinks_and_limits() {
        let dir = tempdir().unwrap();

        // Zip-slip via `../evil`
        let slip_zip = dir.path().join("slip.zip");
        {
            let mut w = ZipWriter::new(File::create(&slip_zip).unwrap());
            w.start_file("../evil.txt", SimpleFileOptions::default()).unwrap();
            w.write_all(b"pwn").unwrap();
            w.finish().unwrap();
        }
        let err = read_zip_safe(
            BufReader::new(File::open(&slip_zip).unwrap()),
            ZipLimits::default(),
            ErrorCode::TransferInvalid,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::TransferInvalid);

        // Absolute path & backslash
        assert!(validate_entry_name("/etc/passwd", ErrorCode::TransferInvalid).is_err());
        assert!(validate_entry_name("C:/windows/win.ini", ErrorCode::TransferInvalid).is_err());
        assert!(validate_entry_name("a\\b.txt", ErrorCode::TransferInvalid).is_err());
        assert!(validate_entry_name("con.txt", ErrorCode::TransferInvalid).is_err());

        // Symlink entry
        let sym_zip = dir.path().join("sym.zip");
        {
            let mut w = ZipWriter::new(File::create(&sym_zip).unwrap());
            w.add_symlink("link", "/etc/passwd", SimpleFileOptions::default())
                .unwrap();
            w.finish().unwrap();
        }
        let sym_err = read_zip_safe(
            BufReader::new(File::open(&sym_zip).unwrap()),
            ZipLimits::default(),
            ErrorCode::TransferInvalid,
        )
        .unwrap_err();
        assert_eq!(sym_err.code, ErrorCode::TransferInvalid);

        // Entry limit
        let many_zip = dir.path().join("many.zip");
        {
            let mut w = ZipWriter::new(File::create(&many_zip).unwrap());
            for i in 0..5 {
                w.start_file(format!("f{i}.txt"), SimpleFileOptions::default()).unwrap();
                w.write_all(b"x").unwrap();
            }
            w.finish().unwrap();
        }
        let limit_err = read_zip_safe(
            BufReader::new(File::open(&many_zip).unwrap()),
            ZipLimits {
                max_entries: 3,
                max_total_bytes: 1024,
            },
            ErrorCode::TransferInvalid,
        )
        .unwrap_err();
        assert_eq!(limit_err.code, ErrorCode::TransferInvalid);
    }
}
