use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::num::NonZeroU64;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use rayon::prelude::*;
use sevenz_rust2::encoder_options::Lzma2Options;
use sevenz_rust2::{ArchiveEntry, ArchiveReader, ArchiveWriter, Password};
use walkdir::WalkDir;
use unrar::error::{Code as UnrarCode, UnrarError};
use zip::write::SimpleFileOptions;
use zip::CompressionMethod;

use crate::config::{ArchiveFormat, CompressionLevel};
use crate::ui::{VerifyReport, WorkerMessage};
use crate::{
    BAD_PASSWORD_MARKER, CANCELLED_MARKER, PASSWORD_REQUIRED_MARKER, ZIP64_THRESHOLD_BYTES,
    ZIP_PARALLEL_BATCH_BYTES, ZIP_PARALLEL_MAX_FILE_SIZE,
};

fn build_thread_pool(threads: usize) -> Result<rayon::ThreadPool, String> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .build()
        .map_err(|e| e.to_string())
}

struct FileEntry {
    src_path: PathBuf,
    archive_path: String,
    is_dir: bool,
    size: u64,
}

// ---------- Многотомные архивы (.001, .002, .003...) и определение шифрования ----------

#[derive(Clone, Copy, PartialEq, Eq)]
enum VolumeScheme {
    NumericSplit,
    RarPart,
}

pub(crate) struct ParsedVolume {
    pub(crate) base_path: PathBuf,
    digits_len: usize,
    format: ArchiveFormat,
    scheme: VolumeScheme,
}

pub(crate) struct InspectedArchive {
    pub(crate) base_path: PathBuf,
    pub(crate) format: ArchiveFormat,
    pub(crate) volumes: Vec<PathBuf>,
    pub(crate) encrypted: bool,
}

fn parse_rar_part_name(file_name: &str) -> Option<(&str, &str, usize)> {
    let lower = file_name.to_ascii_lowercase();
    if !lower.ends_with(".rar") {
        return None;
    }
    let stem_len = file_name.len() - 4;
    let stem = &file_name[..stem_len];
    let stem_lower = &lower[..stem_len];
    let part_pos = stem_lower.rfind(".part")?;
    let stem_prefix = &stem[..part_pos];
    if stem_prefix.is_empty() {
        return None;
    }
    let digits = &stem[part_pos + 5..];
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let part_num: usize = digits.parse().ok()?;
    if part_num == 0 {
        return None;
    }
    Some((stem_prefix, digits, part_num))
}

pub(crate) fn parse_volume_path(path: &Path) -> Option<ParsedVolume> {
    let file_name = path.file_name()?.to_string_lossy();
    if let Some(dot_pos) = file_name.rfind('.') {
        let suffix = &file_name[dot_pos + 1..];
        if suffix.len() >= 3 && suffix.chars().all(|c| c.is_ascii_digit()) {
            let part_num: usize = suffix.parse().ok()?;
            if part_num > 0 {
                let base_name = &file_name[..dot_pos];
                if let Some(format) = ArchiveFormat::from_name(base_name) {
                    let base_path = path
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map(|p| p.join(base_name))
                        .unwrap_or_else(|| PathBuf::from(base_name));

                    return Some(ParsedVolume {
                        base_path,
                        digits_len: suffix.len(),
                        format,
                        scheme: VolumeScheme::NumericSplit,
                    });
                }
            }
        }
    }

    if let Some((stem_prefix, digits, _)) = parse_rar_part_name(&file_name) {
        let base_name = format!("{stem_prefix}.rar");
        let base_path = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join(&base_name))
            .unwrap_or_else(|| PathBuf::from(&base_name));

        return Some(ParsedVolume {
            base_path,
            digits_len: digits.len(),
            format: ArchiveFormat::Rar,
            scheme: VolumeScheme::RarPart,
        });
    }

    None
}

pub(crate) fn all_belong_to_same_split_archive(paths: &[PathBuf]) -> bool {
    if paths.len() < 2 {
        return false;
    }
    let Some(first) = parse_volume_path(&paths[0]) else {
        return false;
    };
    paths[1..].iter().all(|p| {
        parse_volume_path(p)
            .map(|v| v.base_path == first.base_path)
            .unwrap_or(false)
    })
}

fn volume_part_path(base_path: &Path, part_num: usize, digits_len: usize) -> PathBuf {
    let mut os = base_path.as_os_str().to_os_string();
    os.push(format!(".{part_num:0width$}", width = digits_len));
    PathBuf::from(os)
}

fn detect_zip_encrypted(volumes: &[PathBuf]) -> bool {
    let Ok(reader) = MultiVolumeReader::open(volumes) else {
        return false;
    };
    let Ok(mut archive) = zip::ZipArchive::new(reader) else {
        return false;
    };
    let check_limit = archive.len().min(64);
    for i in 0..check_limit {
        if let Ok(entry) = archive.by_index_raw(i) {
            if !entry.is_dir() && entry.encrypted() {
                return true;
            }
        }
    }
    false
}

fn detect_7z_encrypted(volumes: &[PathBuf]) -> bool {
    let Ok(reader) = MultiVolumeReader::open(volumes) else {
        return false;
    };
    let mut archive = match ArchiveReader::new(reader, Password::empty()) {
        Ok(a) => a,
        Err(e) => {
            let lower = e.to_string().to_ascii_lowercase();
            return lower.contains("password")
                || lower.contains("decrypt")
                || lower.contains("aes")
                || lower.contains("encrypted");
        }
    };

    let mut read_pw_err = false;
    let res = archive.for_each_entries(|_entry, entry_reader| {
        let mut buf = [0u8; 1];
        match entry_reader.read(&mut buf) {
            Ok(0) => Ok(true),
            Ok(_) => Ok(false),
            Err(e) => {
                let lower = e.to_string().to_ascii_lowercase();
                if lower.contains("password")
                    || lower.contains("decrypt")
                    || lower.contains("aes")
                    || lower.contains("encrypted")
                {
                    read_pw_err = true;
                }
                Ok(false)
            }
        }
    });

    if read_pw_err {
        return true;
    }
    if let Err(e) = res {
        let lower = e.to_string().to_ascii_lowercase();
        return lower.contains("password")
            || lower.contains("decrypt")
            || lower.contains("aes")
            || lower.contains("encrypted");
    }
    false
}

fn detect_rar_encrypted(volumes: &[PathBuf]) -> bool {
    let Some(first) = volumes.first() else {
        return false;
    };
    if is_raw_rar_split_volumes(volumes) {
        return false;
    }
    let archive = match unrar::Archive::new(first).open_for_listing() {
        Ok(a) => a,
        Err(e) => {
            return matches!(
                e.code,
                UnrarCode::MissingPassword | UnrarCode::BadPassword
            );
        }
    };
    if archive.has_encrypted_headers() {
        return true;
    }
    for item in archive.take(64) {
        match item {
            Ok(entry) => {
                if entry.is_encrypted() {
                    return true;
                }
            }
            Err(e) => {
                if matches!(
                    e.code,
                    UnrarCode::MissingPassword | UnrarCode::BadPassword
                ) {
                    return true;
                }
                break;
            }
        }
    }
    false
}

pub(crate) fn detect_archive_encrypted(volumes: &[PathBuf], format: ArchiveFormat) -> bool {
    match format {
        ArchiveFormat::Zip => detect_zip_encrypted(volumes),
        ArchiveFormat::SevenZ => detect_7z_encrypted(volumes),
        ArchiveFormat::Rar => detect_rar_encrypted(volumes),
        _ => false,
    }
}

pub(crate) fn inspect_archive_candidate(path: &Path) -> Result<Option<InspectedArchive>, String> {
    if !path.is_file() {
        return Ok(None);
    }

    if let Some(parsed) = parse_volume_path(path) {
        let parent = parsed
            .base_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let base_name = parsed
            .base_path
            .file_name()
            .ok_or_else(|| "Некорректное имя многотомного архива.".to_string())?
            .to_string_lossy()
            .to_string();

        let (ordered, base_width, stem_prefix) = match parsed.scheme {
            VolumeScheme::NumericSplit => {
                let prefix = format!("{base_name}.");
                let mut candidates: Vec<(usize, String, PathBuf)> = Vec::new();
                if let Ok(read_dir) = fs::read_dir(parent) {
                    for entry in read_dir.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name.len() > prefix.len()
                            && name.is_char_boundary(prefix.len())
                            && name[..prefix.len()].eq_ignore_ascii_case(&prefix)
                        {
                            let suffix = &name[prefix.len()..];
                            if suffix.len() >= 3 && suffix.chars().all(|c| c.is_ascii_digit()) {
                                if let Ok(num) = suffix.parse::<usize>() {
                                    if num >= 1 {
                                        candidates.push((num, suffix.to_string(), entry.path()));
                                    }
                                }
                            }
                        }
                    }
                }

                let base_width = candidates
                    .iter()
                    .filter(|(num, _, _)| *num == 1)
                    .map(|(_, suffix, _)| suffix.len())
                    .min()
                    .unwrap_or_else(|| parsed.digits_len.min(3));

                let mut found: BTreeMap<usize, PathBuf> = BTreeMap::new();
                for (num, suffix, entry_path) in candidates {
                    if suffix == format!("{num:0width$}", width = base_width) {
                        found.insert(num, entry_path);
                    }
                }

                let max_num = *found.keys().next_back().unwrap_or(&0);
                if max_num == 0 || !found.contains_key(&1) {
                    let missing_name = format!("{base_name}.{:0width$}", 1, width = base_width);
                    return Err(format!("Не найдена первая часть архива: {missing_name}"));
                }

                let mut ordered = Vec::with_capacity(max_num);
                for num in 1..=max_num {
                    if let Some(p) = found.get(&num) {
                        ordered.push(p.clone());
                    } else {
                        let missing_name =
                            format!("{base_name}.{:0width$}", num, width = base_width);
                        return Err(format!("Не хватает части архива: {missing_name}"));
                    }
                }
                (ordered, base_width, None)
            }
            VolumeScheme::RarPart => {
                let stem_prefix = base_name
                    .strip_suffix(".rar")
                    .or_else(|| base_name.strip_suffix(".RAR"))
                    .unwrap_or(&base_name[..base_name.len().saturating_sub(4)])
                    .to_string();
                let stem_lower = stem_prefix.to_lowercase();
                let mut candidates: Vec<(usize, String, PathBuf)> = Vec::new();
                if let Ok(read_dir) = fs::read_dir(parent) {
                    for entry in read_dir.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if let Some((entry_stem, digits, num)) = parse_rar_part_name(&name) {
                            if entry_stem.to_lowercase() == stem_lower {
                                candidates.push((num, digits.to_string(), entry.path()));
                            }
                        }
                    }
                }

                let base_width = candidates
                    .iter()
                    .filter(|(num, _, _)| *num == 1)
                    .map(|(_, suffix, _)| suffix.len())
                    .min()
                    .unwrap_or(parsed.digits_len);

                let mut found: BTreeMap<usize, PathBuf> = BTreeMap::new();
                for (num, suffix, entry_path) in candidates {
                    if suffix == format!("{num:0width$}", width = base_width) {
                        found.insert(num, entry_path);
                    }
                }

                let max_num = *found.keys().next_back().unwrap_or(&0);
                if max_num == 0 || !found.contains_key(&1) {
                    let missing_name =
                        format!("{stem_prefix}.part{:0width$}.rar", 1, width = base_width);
                    return Err(format!("Не найдена первая часть архива: {missing_name}"));
                }

                let mut ordered = Vec::with_capacity(max_num);
                for num in 1..=max_num {
                    if let Some(p) = found.get(&num) {
                        ordered.push(p.clone());
                    } else {
                        let missing_name =
                            format!("{stem_prefix}.part{:0width$}.rar", num, width = base_width);
                        return Err(format!("Не хватает части архива: {missing_name}"));
                    }
                }
                (ordered, base_width, Some(stem_prefix))
            }
        };

        let _ = (base_width, stem_prefix);
        let encrypted = detect_archive_encrypted(&ordered, parsed.format);
        return Ok(Some(InspectedArchive {
            base_path: parsed.base_path,
            format: parsed.format,
            volumes: ordered,
            encrypted,
        }));
    }

    if let Some(fmt) = ArchiveFormat::from_path(path) {
        let volumes = vec![path.to_path_buf()];
        let encrypted = detect_archive_encrypted(&volumes, fmt);
        return Ok(Some(InspectedArchive {
            base_path: path.to_path_buf(),
            format: fmt,
            volumes,
            encrypted,
        }));
    }

    Ok(None)
}

pub(crate) fn detect_batch_archives(paths: &[PathBuf]) -> Result<Option<Vec<InspectedArchive>>, String> {
    if paths.len() < 2 {
        return Ok(None);
    }

    for path in paths {
        if !path.is_file() {
            return Ok(None);
        }
        if ArchiveFormat::from_path(path).is_none() && parse_volume_path(path).is_none() {
            return Ok(None);
        }
    }

    let mut seen_bases: HashSet<PathBuf> = HashSet::new();
    let mut archives: Vec<InspectedArchive> = Vec::new();
    for path in paths {
        let key = parse_volume_path(path)
            .map(|v| v.base_path)
            .unwrap_or_else(|| path.clone());
        if !seen_bases.insert(key) {
            continue;
        }
        if let Some(inspected) = inspect_archive_candidate(path)? {
            archives.push(inspected);
        } else {
            return Ok(None);
        }
    }

    if archives.len() >= 2 {
        Ok(Some(archives))
    } else {
        Ok(None)
    }
}

struct VolumePart {
    path: PathBuf,
    start: u64,
    len: u64,
}

struct MultiVolumeReader {
    parts: Vec<VolumePart>,
    total_len: u64,
    pos: u64,
    current_idx: Option<usize>,
    current_file: Option<File>,
    current_offset: u64,
}

impl MultiVolumeReader {
    fn open(paths: &[PathBuf]) -> io::Result<Self> {
        let mut parts = Vec::with_capacity(paths.len());
        let mut offset = 0u64;
        for p in paths {
            let len = fs::metadata(p)?.len();
            parts.push(VolumePart {
                path: p.clone(),
                start: offset,
                len,
            });
            offset = offset.saturating_add(len);
        }
        Ok(Self {
            parts,
            total_len: offset,
            pos: 0,
            current_idx: None,
            current_file: None,
            current_offset: 0,
        })
    }

    fn total_len(&self) -> u64 {
        self.total_len
    }

    fn find_part_index(&self, pos: u64) -> Option<usize> {
        self.parts
            .iter()
            .position(|p| pos >= p.start && pos < p.start + p.len)
    }
}

impl Read for MultiVolumeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.total_len {
            return Ok(0);
        }
        let Some(idx) = self.find_part_index(self.pos) else {
            return Ok(0);
        };
        let target_offset = self.pos - self.parts[idx].start;
        let remain_in_part = (self.parts[idx].len - target_offset) as usize;
        let to_read = buf.len().min(remain_in_part);

        if self.current_idx != Some(idx) {
            let mut f = File::open(&self.parts[idx].path)?;
            if target_offset > 0 {
                f.seek(SeekFrom::Start(target_offset))?;
            }
            self.current_file = Some(f);
            self.current_idx = Some(idx);
            self.current_offset = target_offset;
        } else if self.current_offset != target_offset {
            if let Some(f) = self.current_file.as_mut() {
                f.seek(SeekFrom::Start(target_offset))?;
            }
            self.current_offset = target_offset;
        }

        let file = self.current_file.as_mut().unwrap();
        let n = file.read(&mut buf[..to_read])?;
        self.pos += n as u64;
        self.current_offset += n as u64;
        Ok(n)
    }
}

impl Seek for MultiVolumeReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let new_pos: i128 = match style {
            SeekFrom::Start(offset) => offset as i128,
            SeekFrom::End(offset) => self.total_len as i128 + offset as i128,
            SeekFrom::Current(offset) => self.pos as i128 + offset as i128,
        };
        if new_pos < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid seek to a negative position",
            ));
        }
        self.pos = new_pos as u64;
        Ok(self.pos)
    }
}

fn temp_archive_path(output_path: &Path) -> PathBuf {
    let mut os = output_path.as_os_str().to_os_string();
    os.push(".rustarch_tmp");
    PathBuf::from(os)
}

pub(crate) fn cleanup_compress_artifacts(output_path: &Path) {
    let tmp_base = temp_archive_path(output_path);
    let _ = fs::remove_file(&tmp_base);
    for idx in 1..100_000usize {
        let part = volume_part_path(&tmp_base, idx, 3);
        if part.exists() {
            let _ = fs::remove_file(&part);
        } else {
            break;
        }
    }
}

fn split_file_into_volumes(
    src_path: &Path,
    temp_base: &Path,
    display_base: &Path,
    part_limit: u64,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMessage>,
    ctx: egui::Context,
) -> Result<usize, String> {
    let total_size = fs::metadata(src_path).map_err(|e| e.to_string())?.len();
    let total_parts = total_size.div_ceil(part_limit).max(1) as usize;
    let tracker = ProgressTracker::new(total_size, cancel, tx, ctx);

    let mut src = BufReader::with_capacity(
        4 * 1024 * 1024,
        File::open(src_path).map_err(|e| e.to_string())?,
    );
    let mut buf = vec![0u8; 2 * 1024 * 1024];

    let mut part_idx = 0usize;
    let mut remaining_total = total_size;

    while remaining_total > 0 {
        if tracker.is_cancelled() {
            return Err(CANCELLED_MARKER.to_string());
        }
        part_idx += 1;
        let part_path = volume_part_path(temp_base, part_idx, 3);
        let display_path = volume_part_path(display_base, part_idx, 3);
        let part_name = display_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        tracker.set_label(format!(
            "Разбиение на части ({part_idx}/{total_parts}): {part_name}"
        ));

        let out_file = File::create(&part_path).map_err(|e| e.to_string())?;
        let mut dst = BufWriter::with_capacity(2 * 1024 * 1024, out_file);
        let mut to_copy = remaining_total.min(part_limit);

        while to_copy > 0 {
            if tracker.is_cancelled() {
                return Err(CANCELLED_MARKER.to_string());
            }
            let chunk_len = (to_copy as usize).min(buf.len());
            let n = src
                .read(&mut buf[..chunk_len])
                .map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            to_copy -= n as u64;
            remaining_total -= n as u64;
            tracker.add_bytes(n as u64);
        }
        dst.flush().map_err(|e| e.to_string())?;
    }

    drop(src);
    let _ = fs::remove_file(src_path);
    Ok(part_idx)
}

// ---------- Адаптивные буферы, трекер прогресса (с ETA) и отмена ----------

fn adaptive_buffer_size(file_size: u64) -> usize {
    if file_size >= 200 * 1024 * 1024 {
        4 * 1024 * 1024
    } else if file_size >= 16 * 1024 * 1024 {
        512 * 1024
    } else {
        64 * 1024
    }
}

fn is_incompressible_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4"
            | "mkv"
            | "avi"
            | "mov"
            | "webm"
            | "jpg"
            | "jpeg"
            | "png"
            | "webp"
            | "gif"
            | "heic"
            | "mp3"
            | "aac"
            | "ogg"
            | "opus"
            | "flac"
            | "zip"
            | "7z"
            | "rar"
            | "gz"
            | "zst"
            | "lz4"
            | "xz"
            | "bz2"
            | "br"
            | "apk"
            | "jar"
            | "pdf"
    )
}

fn is_safe_relative_entry_path(name: &str) -> bool {
    let p = Path::new(name);
    if p.is_absolute() {
        return false;
    }
    for comp in p.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
            _ => {}
        }
    }
    true
}

#[derive(Clone, Default)]
pub(crate) struct ExtractOptions {
    pub(crate) strip_duplicate_root: bool,
    pub(crate) selected_paths: Option<HashSet<String>>,
}

#[derive(Clone)]
pub(crate) struct ArchiveEntryInfo {
    pub(crate) path: String,
    pub(crate) is_dir: bool,
    pub(crate) unpacked_size: u64,
    pub(crate) compressed_size: Option<u64>,
    pub(crate) encrypted: bool,
}

fn normalized_entry_segments(raw_name: &str) -> Option<Vec<String>> {
    if !is_safe_relative_entry_path(raw_name) {
        return None;
    }
    let mut segs = Vec::new();
    for part in raw_name.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(':') {
            return None;
        }
        segs.push(part.to_string());
    }
    Some(segs)
}

fn join_normalized_path(segs: &[String]) -> String {
    segs.join("/")
}

fn segments_to_rel_path(segs: &[String]) -> PathBuf {
    let mut out = PathBuf::new();
    for seg in segs {
        out.push(seg);
    }
    out
}

pub(crate) fn detect_single_root_folder<'a, I>(entries: I) -> Option<String>
where
    I: IntoIterator<Item = (&'a str, bool)>,
{
    let mut root: Option<String> = None;
    let mut has_any = false;
    for (name, is_dir) in entries {
        let Some(segs) = normalized_entry_segments(name) else {
            continue;
        };
        if segs.is_empty() {
            continue;
        }
        has_any = true;
        if segs.len() == 1 && !is_dir {
            return None;
        }
        let first = &segs[0];
        match &root {
            None => root = Some(first.clone()),
            Some(existing) if !existing.eq_ignore_ascii_case(first) && existing.to_lowercase() != first.to_lowercase() => {
                return None;
            }
            Some(_) => {}
        }
    }
    if has_any {
        root
    } else {
        None
    }
}

fn is_entry_selected(segs: &[String], selected_paths: &HashSet<String>) -> bool {
    let mut prefix = String::new();
    for (idx, seg) in segs.iter().enumerate() {
        if idx > 0 {
            prefix.push('/');
        }
        prefix.push_str(seg);
        if selected_paths.contains(&prefix) {
            return true;
        }
    }
    false
}

/// Возвращает:
/// - `None` — запись небезопасна или отфильтрована выборочной распаковкой;
/// - `Some(None)` — это сама схлопываемая корневая папка (создавать подкаталог не нужно);
/// - `Some(Some(subpath))` — относительный путь для распаковки внутри `extract_dir`.
fn resolve_extract_subpath(
    raw_name: &str,
    is_dir: bool,
    strip_root: Option<&str>,
    selected_paths: Option<&HashSet<String>>,
) -> Option<Option<PathBuf>> {
    let segs = normalized_entry_segments(raw_name)?;
    if segs.is_empty() {
        return Some(None);
    }
    if let Some(sel) = selected_paths {
        if !is_entry_selected(&segs, sel) {
            return None;
        }
    }
    if let Some(root) = strip_root {
        let same_root = segs[0].eq_ignore_ascii_case(root)
            || segs[0].to_lowercase() == root.to_lowercase();
        if same_root {
            let rest = &segs[1..];
            if rest.is_empty() {
                return Some(None);
            }
            return Some(Some(segments_to_rel_path(rest)));
        }
    }
    let rel = segments_to_rel_path(&segs);
    if !is_dir && rel.as_os_str().is_empty() {
        return None;
    }
    Some(Some(rel))
}

fn ensure_safe_dir_inside_root(root: &Path, rel_dir: &Path) -> Result<(), String> {
    let mut cur = root.to_path_buf();
    for comp in rel_dir.components() {
        match comp {
            Component::Normal(part) => {
                cur.push(part);
                if let Ok(meta) = fs::symlink_metadata(&cur) {
                    if meta.file_type().is_symlink() {
                        return Err(format!("Отклонена символическая ссылка на пути: {}", cur.display()));
                    }
                    if !meta.is_dir() {
                        fs::remove_file(&cur).map_err(|e| e.to_string())?;
                        fs::create_dir(&cur).map_err(|e| e.to_string())?;
                    }
                } else {
                    fs::create_dir(&cur).map_err(|e| e.to_string())?;
                }
            }
            Component::CurDir => {}
            _ => {
                return Err("Некорректный относительный путь внутри архива.".to_string());
            }
        }
    }
    Ok(())
}

struct ProgressTracker {
    bytes_done: AtomicU64,
    total_bytes: u64,
    started: Instant,
    cancel: Arc<AtomicBool>,
    last_emit: Mutex<Instant>,
    label: Mutex<String>,
    tx: Mutex<Sender<WorkerMessage>>,
    ctx: egui::Context,
}

impl ProgressTracker {
    fn new(
        total_bytes: u64,
        cancel: Arc<AtomicBool>,
        tx: Sender<WorkerMessage>,
        ctx: egui::Context,
    ) -> Arc<Self> {
        Arc::new(Self {
            bytes_done: AtomicU64::new(0),
            total_bytes,
            started: Instant::now(),
            cancel,
            last_emit: Mutex::new(Instant::now() - Duration::from_secs(1)),
            label: Mutex::new("Обработка...".to_string()),
            tx: Mutex::new(tx),
            ctx,
        })
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn set_label(&self, text: String) {
        if let Ok(mut lbl) = self.label.lock() {
            *lbl = text;
        }
        self.emit(false);
    }

    fn add_bytes(&self, n: u64) {
        self.bytes_done.fetch_add(n, Ordering::Relaxed);
        self.emit(false);
    }

    fn emit(&self, force: bool) {
        let should_send = if force {
            true
        } else if let Ok(mut last) = self.last_emit.lock() {
            if last.elapsed() >= Duration::from_millis(60) {
                *last = Instant::now();
                true
            } else {
                false
            }
        } else {
            false
        };

        if !should_send {
            return;
        }

        let done = self.bytes_done.load(Ordering::Relaxed);
        let elapsed = self.started.elapsed().as_secs_f64().max(0.001);
        let speed_mbps = (done as f64 / (1024.0 * 1024.0)) / elapsed;
        let fraction = if self.total_bytes > 0 {
            Some((done as f64 / self.total_bytes as f64) as f32)
        } else {
            None
        };
        let eta_secs = if self.total_bytes > 0 && done > 0 && elapsed >= 0.4 {
            let remaining = self.total_bytes.saturating_sub(done) as f64;
            let bps = done as f64 / elapsed;
            if bps > 1.0 {
                Some(remaining / bps)
            } else {
                None
            }
        } else {
            None
        };
        let status = self
            .label
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "Обработка...".to_string());

        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(WorkerMessage::Progress {
                fraction,
                bytes_done: done,
                total_bytes: self.total_bytes,
                speed_mbps,
                eta_secs,
                status,
            });
        }
        self.ctx.request_repaint();
    }
}

struct ProgressReader<R> {
    inner: R,
    tracker: Arc<ProgressTracker>,
}

impl<R: Read> ProgressReader<R> {
    fn new(inner: R, tracker: Arc<ProgressTracker>) -> Self {
        Self { inner, tracker }
    }
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.tracker.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, CANCELLED_MARKER));
        }
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.tracker.add_bytes(n as u64);
        }
        Ok(n)
    }
}

fn copy_with_progress<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    buf_size: usize,
    tracker: &ProgressTracker,
) -> Result<(), String> {
    let mut buf = vec![0u8; buf_size];
    loop {
        if tracker.is_cancelled() {
            return Err(CANCELLED_MARKER.to_string());
        }
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        tracker.add_bytes(n as u64);
    }
    Ok(())
}

// ---------- Многопоточный GZIP (RFC 1952, zlib-rs + управляемый пул потоков) ----------

struct ParallelGzipWriter<W: Write> {
    inner: W,
    level: flate2::Compression,
    chunk_size: usize,
    batch_limit: usize,
    current_chunk: Vec<u8>,
    pending_chunks: Vec<Vec<u8>>,
    wrote_any: bool,
    cancel: Arc<AtomicBool>,
    pool: Arc<rayon::ThreadPool>,
}

impl<W: Write> ParallelGzipWriter<W> {
    fn new(
        inner: W,
        level: flate2::Compression,
        threads: usize,
        pool: Arc<rayon::ThreadPool>,
        cancel: Arc<AtomicBool>,
    ) -> Self {
        let batch_limit = threads.clamp(1, 32);
        let chunk_size = 1024 * 1024;
        Self {
            inner,
            level,
            chunk_size,
            batch_limit,
            current_chunk: Vec::with_capacity(chunk_size),
            pending_chunks: Vec::with_capacity(batch_limit),
            wrote_any: false,
            cancel,
            pool,
        }
    }

    fn flush_batch(&mut self) -> io::Result<()> {
        if self.pending_chunks.is_empty() {
            return Ok(());
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, CANCELLED_MARKER));
        }

        let batch = std::mem::take(&mut self.pending_chunks);
        let level = self.level;
        let compressed: io::Result<Vec<Vec<u8>>> = self.pool.install(|| {
            batch
                .into_par_iter()
                .map(|raw| {
                    let mut enc = GzEncoder::new(Vec::with_capacity(raw.len() / 2), level);
                    enc.write_all(&raw)?;
                    enc.finish()
                })
                .collect()
        });

        for member in compressed? {
            self.inner.write_all(&member)?;
            self.wrote_any = true;
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<W> {
        if !self.current_chunk.is_empty() {
            let tail = std::mem::take(&mut self.current_chunk);
            self.pending_chunks.push(tail);
        }
        self.flush_batch()?;
        if !self.wrote_any {
            let enc = GzEncoder::new(Vec::new(), self.level);
            let empty_member = enc.finish()?;
            self.inner.write_all(&empty_member)?;
        }
        self.inner.flush()?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for ParallelGzipWriter<W> {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, CANCELLED_MARKER));
        }
        let total = buf.len();
        while !buf.is_empty() {
            let space = self.chunk_size - self.current_chunk.len();
            let take = space.min(buf.len());
            self.current_chunk.extend_from_slice(&buf[..take]);
            buf = &buf[take..];

            if self.current_chunk.len() == self.chunk_size {
                let full =
                    std::mem::replace(&mut self.current_chunk, Vec::with_capacity(self.chunk_size));
                self.pending_chunks.push(full);
                if self.pending_chunks.len() >= self.batch_limit {
                    self.flush_batch()?;
                }
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

// ---------- Классификация ошибок паролей ----------

fn map_zip_open_err(err: zip::result::ZipError, has_password: bool) -> String {
    match err {
        zip::result::ZipError::InvalidPassword => BAD_PASSWORD_MARKER.to_string(),
        zip::result::ZipError::UnsupportedArchive(msg)
            if msg.to_ascii_lowercase().contains("password") =>
        {
            if has_password {
                BAD_PASSWORD_MARKER.to_string()
            } else {
                PASSWORD_REQUIRED_MARKER.to_string()
            }
        }
        other => other.to_string(),
    }
}

fn classify_7z_error(msg: &str, has_password: bool, on_header: bool) -> String {
    let lower = msg.to_ascii_lowercase();
    let explicit_pw = lower.contains("password")
        || lower.contains("decrypt")
        || lower.contains("aes")
        || lower.contains("encrypted");

    if explicit_pw {
        return if has_password {
            BAD_PASSWORD_MARKER.to_string()
        } else {
            PASSWORD_REQUIRED_MARKER.to_string()
        };
    }

    if has_password {
        let likely_bad_pw = on_header
            || lower.contains("checksum")
            || lower.contains("crc")
            || lower.contains("corrupt")
            || lower.contains("invalid")
            || lower.contains("lzma")
            || lower.contains("eof")
            || lower.contains("stream")
            || lower.contains("bad");
        if likely_bad_pw {
            return BAD_PASSWORD_MARKER.to_string();
        }
    }

    msg.to_string()
}

// ---------- Логика сжатия, распаковки и проверки целостности ----------

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_compress(
    inputs: &[PathBuf],
    output_path: &Path,
    format: ArchiveFormat,
    level: CompressionLevel,
    split_bytes: Option<u64>,
    password: Option<&str>,
    smart_skip_media_zip: bool,
    verify_after_compress: bool,
    threads: usize,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMessage>,
    ctx: egui::Context,
) -> Result<(String, PathBuf, Option<VerifyReport>), String> {
    let pool = Arc::new(build_thread_pool(threads)?);

    let scan_tracker = ProgressTracker::new(0, Arc::clone(&cancel), tx.clone(), ctx.clone());
    scan_tracker.set_label("Сканирование файлов...".to_string());
    scan_tracker.emit(true);

    let work_path = temp_archive_path(output_path);
    cleanup_compress_artifacts(output_path);

    let mut entries = collect_entries(inputs, &pool, &cancel)?;
    entries.retain(|e| e.src_path != work_path && e.src_path != output_path);
    if entries.is_empty() {
        return Err("Нет файлов для сжатия.".to_string());
    }

    let raw_size: u64 = entries.iter().map(|e| e.size).sum();
    let tracker = ProgressTracker::new(raw_size, Arc::clone(&cancel), tx.clone(), ctx.clone());

    match format {
        ArchiveFormat::Zip => compress_zip_parallel(
            &entries,
            &work_path,
            level,
            password,
            smart_skip_media_zip,
            threads,
            &pool,
            &tracker,
        )?,
        ArchiveFormat::SevenZ => {
            compress_7z(&entries, &work_path, level, password, threads, &tracker)?
        }
        ArchiveFormat::TarZst => compress_tar_zst(&entries, &work_path, level, threads, &tracker)?,
        ArchiveFormat::TarXz => compress_tar_xz(&entries, &work_path, level, threads, &tracker)?,
        ArchiveFormat::TarBr => compress_tar_br(&entries, &work_path, level, &tracker)?,
        ArchiveFormat::TarGz => compress_tar_gz(
            &entries,
            &work_path,
            level,
            threads,
            Arc::clone(&pool),
            &tracker,
            Arc::clone(&cancel),
        )?,
        ArchiveFormat::TarLz4 => compress_tar_lz4(&entries, &work_path, &tracker)?,
        ArchiveFormat::Tar => compress_tar(&entries, &work_path, &tracker)?,
        ArchiveFormat::TarBz2 => {
            return Err("Формат .tar.bz2 поддерживается только для распаковки.".to_string());
        }
        ArchiveFormat::Rar => {
            return Err(
                "Формат .rar поддерживается только для распаковки и проверки целостности."
                    .to_string(),
            );
        }
    }

    let out_size = fs::metadata(&work_path).map(|m| m.len()).unwrap_or(0);
    let ratio = if raw_size > 0 {
        let diff = ((out_size as f64 / raw_size as f64) - 1.0) * 100.0;
        format!(" ({:+.1}%)", diff)
    } else {
        String::new()
    };

    let (mut summary_detail, final_path, parts_count, verify_stats) =
        if let Some(limit) = split_bytes.filter(|&limit| out_size > limit) {
            let parts_count = split_file_into_volumes(
                &work_path,
                &work_path,
                output_path,
                limit,
                Arc::clone(&cancel),
                tx.clone(),
                ctx.clone(),
            )?;
            let temp_vols: Vec<PathBuf> = (1..=parts_count)
                .map(|i| volume_part_path(&work_path, i, 3))
                .collect();
            let final_vols: Vec<PathBuf> = (1..=parts_count)
                .map(|i| volume_part_path(output_path, i, 3))
                .collect();

            let verify_stats = if verify_after_compress {
                let verify_started = Instant::now();
                let (entries_count, checked_bytes) = run_verify(
                    &temp_vols,
                    format,
                    password,
                    threads,
                    Arc::clone(&cancel),
                    tx,
                    ctx,
                )
                .map_err(|err| {
                    if err.contains(CANCELLED_MARKER) {
                        err
                    } else {
                        format!("Автопроверка выявила повреждение архива: {err}")
                    }
                })?;
                Some((
                    entries_count,
                    checked_bytes,
                    verify_started.elapsed().as_secs_f64(),
                ))
            } else {
                None
            };

            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED_MARKER.to_string());
            }

            for idx in 1..100_000usize {
                let old_part = volume_part_path(output_path, idx, 3);
                if old_part.exists() {
                    fs::remove_file(&old_part).map_err(|e| e.to_string())?;
                } else {
                    break;
                }
            }
            for (tmp_part, final_part) in temp_vols.iter().zip(final_vols.iter()) {
                fs::rename(tmp_part, final_part).map_err(|e| e.to_string())?;
            }

            (
                format!(
                    "{} -> {}{} • частей: {parts_count}",
                    format_bytes(raw_size),
                    format_bytes(out_size),
                    ratio
                ),
                final_vols[0].clone(),
                parts_count,
                verify_stats,
            )
        } else {
            let verify_stats = if verify_after_compress {
                let verify_started = Instant::now();
                let (entries_count, checked_bytes) = run_verify(
                    std::slice::from_ref(&work_path),
                    format,
                    password,
                    threads,
                    Arc::clone(&cancel),
                    tx,
                    ctx,
                )
                .map_err(|err| {
                    if err.contains(CANCELLED_MARKER) {
                        err
                    } else {
                        format!("Автопроверка выявила повреждение архива: {err}")
                    }
                })?;
                Some((
                    entries_count,
                    checked_bytes,
                    verify_started.elapsed().as_secs_f64(),
                ))
            } else {
                None
            };

            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED_MARKER.to_string());
            }

            if output_path.exists() {
                fs::remove_file(output_path).map_err(|e| e.to_string())?;
            }
            fs::rename(&work_path, output_path).map_err(|e| e.to_string())?;

            let detail = if split_bytes.is_some() {
                format!(
                    "{} -> {}{} • уместился в 1 файл",
                    format_bytes(raw_size),
                    format_bytes(out_size),
                    ratio
                )
            } else {
                format!(
                    "{} -> {}{}",
                    format_bytes(raw_size),
                    format_bytes(out_size),
                    ratio
                )
            };

            (detail, output_path.to_path_buf(), 1usize, verify_stats)
        };

    let verify_report =
        if let Some((entries_count, checked_bytes, elapsed_secs)) = verify_stats {
            let archive_name = output_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| output_path.display().to_string());
            summary_detail.push_str(" • целостность ОК");
            Some(VerifyReport {
                title: "Автопроверка целостности".to_string(),
                headline: "Автоматическая проверка не выявила нарушений и повреждений."
                    .to_string(),
                archive_name,
                format_label: format.short_label().to_string(),
                parts_count,
                entries_count,
                checked_bytes,
                elapsed_secs,
            })
        } else {
            None
        };

    Ok((summary_detail, final_path, verify_report))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_extract(
    volumes: &[PathBuf],
    extract_dir: &Path,
    format: ArchiveFormat,
    password: Option<&str>,
    delete_source_after_extract: bool,
    options: ExtractOptions,
    threads: usize,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMessage>,
    ctx: egui::Context,
) -> Result<String, String> {
    let pool = build_thread_pool(threads)?;

    let res = match format {
        ArchiveFormat::Zip => extract_zip_parallel(
            volumes,
            extract_dir,
            password,
            &options,
            &pool,
            cancel,
            tx,
            ctx,
        ),
        ArchiveFormat::SevenZ => {
            extract_7z(volumes, extract_dir, password, &options, cancel, tx, ctx)
        }
        ArchiveFormat::TarZst
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarBr
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarLz4
        | ArchiveFormat::Tar
        | ArchiveFormat::TarBz2 => {
            extract_tar_stream(volumes, extract_dir, format, &options, cancel, tx, ctx)
        }
        ArchiveFormat::Rar => {
            extract_rar(volumes, extract_dir, password, &options, cancel, tx, ctx)
        }
    };

    match res {
        Ok(()) => {
            let mut summary = format!("Распаковано в {}", extract_dir.display());
            if options.selected_paths.is_some() {
                summary.push_str(" • выборочно");
            }
            if delete_source_after_extract {
                let mut deleted = 0usize;
                let mut failed = 0usize;
                for vol in volumes {
                    match fs::remove_file(vol) {
                        Ok(()) => deleted += 1,
                        Err(_) => failed += 1,
                    }
                }
                if failed == 0 && deleted > 0 {
                    if deleted > 1 {
                        summary.push_str(&format!(" • исходные части удалены ({deleted})"));
                    } else {
                        summary.push_str(" • исходный архив удалён");
                    }
                } else if failed > 0 {
                    summary.push_str(" • не удалось удалить исходный архив (файл занят)");
                }
            }
            Ok(summary)
        }
        Err(err)
            if err.contains(CANCELLED_MARKER)
                || err.contains(PASSWORD_REQUIRED_MARKER)
                || err.contains(BAD_PASSWORD_MARKER)
                || err.contains("Сырые части .rar.001") =>
        {
            Err(err)
        }
        Err(err) if format == ArchiveFormat::Rar && volumes.len() > 1 => Err(format!(
            "{err} (Проверь, что все тома .part1.rar, .part2.rar... скачаны в одну папку)"
        )),
        Err(err) if volumes.len() > 1 => Err(format!(
            "{err} (Проверь, что все части архива .001, .002... скачаны в одну папку)"
        )),
        Err(err) => Err(err),
    }
}

pub(crate) fn list_archive_contents(
    volumes: &[PathBuf],
    format: ArchiveFormat,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Vec<ArchiveEntryInfo>, String> {
    let mut entries = match format {
        ArchiveFormat::Zip => list_zip_contents(volumes, cancel)?,
        ArchiveFormat::SevenZ => list_7z_contents(volumes, password, cancel)?,
        ArchiveFormat::Rar => list_rar_contents(volumes, password, cancel)?,
        ArchiveFormat::TarZst
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarBr
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarLz4
        | ArchiveFormat::Tar
        | ArchiveFormat::TarBz2 => list_tar_stream_contents(volumes, format, cancel)?,
    };

    entries.sort_by(|a, b| {
        a.path
            .to_lowercase()
            .cmp(&b.path.to_lowercase())
            .then_with(|| b.is_dir.cmp(&a.is_dir))
    });
    Ok(entries)
}

pub(crate) fn run_verify(
    volumes: &[PathBuf],
    format: ArchiveFormat,
    password: Option<&str>,
    threads: usize,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMessage>,
    ctx: egui::Context,
) -> Result<(usize, u64), String> {
    let pool = build_thread_pool(threads)?;

    let res = match format {
        ArchiveFormat::Zip => verify_zip_parallel(volumes, password, &pool, cancel, tx, ctx),
        ArchiveFormat::SevenZ => verify_7z(volumes, password, cancel, tx, ctx),
        ArchiveFormat::TarZst
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarBr
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarLz4
        | ArchiveFormat::Tar
        | ArchiveFormat::TarBz2 => verify_tar_stream(volumes, format, cancel, tx, ctx),
        ArchiveFormat::Rar => verify_rar(volumes, password, cancel, tx, ctx),
    };

    match res {
        Ok(stats) => Ok(stats),
        Err(err)
            if err.contains(CANCELLED_MARKER)
                || err.contains(PASSWORD_REQUIRED_MARKER)
                || err.contains(BAD_PASSWORD_MARKER)
                || err.contains("Сырые части .rar.001") =>
        {
            Err(err)
        }
        Err(err) if format == ArchiveFormat::Rar && volumes.len() > 1 => Err(format!(
            "Нарушена целостность: {err} (Проверь, что все тома .part1.rar, .part2.rar... скачаны полностью)"
        )),
        Err(err) if volumes.len() > 1 => Err(format!(
            "Нарушена целостность: {err} (Проверь, что все части .001, .002... скачаны полностью)"
        )),
        Err(err) => Err(format!("Нарушена целостность архива: {err}")),
    }
}

pub(crate) fn compute_paths_total_size(
    paths: &[PathBuf],
    expected_gen: u64,
    current_gen: &AtomicU64,
) -> Option<u64> {
    let mut total = 0u64;
    for path in paths {
        if current_gen.load(Ordering::Relaxed) != expected_gen {
            return None;
        }
        if path.is_file() {
            if let Ok(meta) = fs::metadata(path) {
                total = total.saturating_add(meta.len());
            }
        } else if path.is_dir() {
            for entry in WalkDir::new(path).into_iter().flatten() {
                if current_gen.load(Ordering::Relaxed) != expected_gen {
                    return None;
                }
                if entry.file_type().is_file() {
                    if let Ok(meta) = entry.metadata() {
                        total = total.saturating_add(meta.len());
                    }
                }
            }
        }
    }
    Some(total)
}

fn collect_entries(
    inputs: &[PathBuf],
    pool: &rayon::ThreadPool,
    cancel: &AtomicBool,
) -> Result<Vec<FileEntry>, String> {
    let nested: Result<Vec<Vec<FileEntry>>, String> = pool.install(|| {
        inputs
            .par_iter()
            .map(|input| {
                if cancel.load(Ordering::Relaxed) {
                    return Err(CANCELLED_MARKER.to_string());
                }
                let mut local = Vec::new();
                if input.is_file() {
                    let name = input
                        .file_name()
                        .ok_or_else(|| format!("Некорректное имя файла: {}", input.display()))?
                        .to_string_lossy()
                        .into_owned();
                    let size = fs::metadata(input).map(|m| m.len()).unwrap_or(0);
                    local.push(FileEntry {
                        src_path: input.clone(),
                        archive_path: name,
                        is_dir: false,
                        size,
                    });
                } else if input.is_dir() {
                    let base = input.parent().unwrap_or(input);
                    for entry_res in WalkDir::new(input) {
                        if cancel.load(Ordering::Relaxed) {
                            return Err(CANCELLED_MARKER.to_string());
                        }
                        let entry = entry_res.map_err(|e| e.to_string())?;
                        let path = entry.path();
                        let rel = path
                            .strip_prefix(base)
                            .unwrap_or(path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        if rel.is_empty() {
                            continue;
                        }
                        let is_dir = entry.file_type().is_dir();
                        let size = if is_dir {
                            0
                        } else {
                            entry.metadata().map(|m| m.len()).unwrap_or(0)
                        };
                        local.push(FileEntry {
                            src_path: path.to_path_buf(),
                            archive_path: rel,
                            is_dir,
                            size,
                        });
                    }
                }
                Ok(local)
            })
            .collect()
    });

    Ok(nested?.into_iter().flatten().collect())
}

#[allow(clippy::too_many_arguments)]
fn flush_parallel_zip_batch(
    batch: &mut Vec<&FileEntry>,
    writer: &mut zip::ZipWriter<BufWriter<File>>,
    level: CompressionLevel,
    use_zip64_globally: bool,
    done_counter: &Arc<AtomicUsize>,
    total_items: usize,
    threads: usize,
    pool: &rayon::ThreadPool,
    tracker: &Arc<ProgressTracker>,
) -> Result<(), String> {
    if batch.is_empty() {
        return Ok(());
    }

    let compressed_entries: Result<Vec<Cursor<Vec<u8>>>, String> = pool.install(|| {
        batch
            .par_iter()
            .map(|item| {
                if tracker.is_cancelled() {
                    return Err(CANCELLED_MARKER.to_string());
                }
                let opts = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .compression_level(Some(level.zip_level()))
                    .large_file(use_zip64_globally || item.size >= ZIP64_THRESHOLD_BYTES);

                let mut mini_writer = zip::ZipWriter::new(Cursor::new(Vec::with_capacity(
                    (item.size as usize / 2).clamp(1024, 4 * 1024 * 1024),
                )));
                mini_writer
                    .start_file(&item.archive_path, opts)
                    .map_err(|e| e.to_string())?;

                let mut f = File::open(&item.src_path).map_err(|e| e.to_string())?;
                let buf_sz = adaptive_buffer_size(item.size);
                copy_with_progress(&mut f, &mut mini_writer, buf_sz, tracker)?;

                let mut cursor = mini_writer.finish().map_err(|e| e.to_string())?;
                cursor.set_position(0);

                let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                tracker.set_label(format!(
                    "ZIP [{threads} потоков] ({done}/{total_items}): {}",
                    item.archive_path
                ));
                Ok(cursor)
            })
            .collect()
    });

    batch.clear();

    for cursor in compressed_entries? {
        if tracker.is_cancelled() {
            return Err(CANCELLED_MARKER.to_string());
        }
        let mut mini_archive = zip::ZipArchive::new(cursor).map_err(|e| e.to_string())?;
        let zip_file = mini_archive.by_index(0).map_err(|e| e.to_string())?;
        writer.raw_copy_file(zip_file).map_err(|e| e.to_string())?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn compress_zip_parallel(
    entries: &[FileEntry],
    output_path: &Path,
    level: CompressionLevel,
    password: Option<&str>,
    smart_skip_media: bool,
    threads: usize,
    pool: &rayon::ThreadPool,
    tracker: &Arc<ProgressTracker>,
) -> Result<(), String> {
    let clean_password = password.filter(|p| !p.is_empty());
    let out_file = File::create(output_path).map_err(|e| e.to_string())?;
    let buffered_out = BufWriter::with_capacity(4 * 1024 * 1024, out_file);
    let mut writer = zip::ZipWriter::new(buffered_out);

    let use_zip64_globally = tracker.total_bytes >= ZIP64_THRESHOLD_BYTES;
    let total_items = entries.len().max(1);
    let done_counter = Arc::new(AtomicUsize::new(0));

    let mut parallel_batch: Vec<&FileEntry> = Vec::with_capacity(threads * 2);
    let mut batch_bytes: u64 = 0;

    for item in entries {
        if tracker.is_cancelled() {
            return Err(CANCELLED_MARKER.to_string());
        }
        if item.src_path == output_path {
            continue;
        }

        if item.is_dir {
            let dir_name = if item.archive_path.ends_with('/') {
                item.archive_path.clone()
            } else {
                format!("{}/", item.archive_path)
            };
            let dir_opts = SimpleFileOptions::default().large_file(use_zip64_globally);
            writer
                .add_directory(dir_name, dir_opts)
                .map_err(|e| e.to_string())?;
            done_counter.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        let skip_compress = smart_skip_media && is_incompressible_ext(&item.src_path);
        let can_parallel =
            clean_password.is_none() && !skip_compress && item.size <= ZIP_PARALLEL_MAX_FILE_SIZE;

        if can_parallel {
            parallel_batch.push(item);
            batch_bytes += item.size;
            if parallel_batch.len() >= threads * 2 || batch_bytes >= ZIP_PARALLEL_BATCH_BYTES {
                flush_parallel_zip_batch(
                    &mut parallel_batch,
                    &mut writer,
                    level,
                    use_zip64_globally,
                    &done_counter,
                    total_items,
                    threads,
                    pool,
                    tracker,
                )?;
                batch_bytes = 0;
            }
        } else {
            flush_parallel_zip_batch(
                &mut parallel_batch,
                &mut writer,
                level,
                use_zip64_globally,
                &done_counter,
                total_items,
                threads,
                pool,
                tracker,
            )?;
            batch_bytes = 0;

            let large_file = use_zip64_globally || item.size >= ZIP64_THRESHOLD_BYTES;
            let base_options = if skip_compress {
                SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .large_file(large_file)
            } else {
                SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .compression_level(Some(level.zip_level()))
                    .large_file(large_file)
            };
            let options = if let Some(pw) = clean_password {
                base_options.with_aes_encryption(zip::AesMode::Aes256, pw)
            } else {
                base_options
            };

            let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
            let enc_tag = if clean_password.is_some() {
                " [AES-256]"
            } else {
                ""
            };
            let tag = if skip_compress { " [без сжатия]" } else { "" };
            tracker.set_label(format!(
                "ZIP ({done}/{total_items}){enc_tag}{tag}: {}",
                item.archive_path
            ));

            writer
                .start_file(&item.archive_path, options)
                .map_err(|e| e.to_string())?;
            let mut f = File::open(&item.src_path).map_err(|e| e.to_string())?;
            let buf_sz = adaptive_buffer_size(item.size);
            copy_with_progress(&mut f, &mut writer, buf_sz, tracker)?;
        }
    }

    flush_parallel_zip_batch(
        &mut parallel_batch,
        &mut writer,
        level,
        use_zip64_globally,
        &done_counter,
        total_items,
        threads,
        pool,
        tracker,
    )?;

    let mut out = writer.finish().map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn compress_7z(
    entries: &[FileEntry],
    output_path: &Path,
    level: CompressionLevel,
    password: Option<&str>,
    threads: usize,
    tracker: &Arc<ProgressTracker>,
) -> Result<(), String> {
    let clean_password = password.filter(|p| !p.is_empty());
    let mut writer = ArchiveWriter::create(output_path).map_err(|e| e.to_string())?;
    let threads_u32 = threads.max(1) as u32;
    let lzma_opts = Lzma2Options::from_level_mt(level.sevenz_level(), threads_u32, 16 * 1024 * 1024);
    if let Some(pw) = clean_password {
        writer.set_content_methods(vec![
            sevenz_rust2::encoder_options::AesEncoderOptions::new(Password::from(pw)).into(),
            lzma_opts.into(),
        ]);
    } else {
        writer.set_content_methods(vec![lzma_opts.into()]);
    }

    let total_items = entries.len().max(1);
    let enc_tag = if clean_password.is_some() {
        " [AES-256]"
    } else {
        ""
    };

    for (idx, item) in entries.iter().enumerate() {
        if tracker.is_cancelled() {
            return Err(CANCELLED_MARKER.to_string());
        }
        if item.src_path == output_path {
            continue;
        }
        tracker.set_label(format!(
            "7Z [{threads_u32} потоков]{enc_tag} ({}/{total_items}): {}",
            idx + 1,
            item.archive_path
        ));
        let entry = ArchiveEntry::from_path(&item.src_path, item.archive_path.clone());
        if item.is_dir {
            writer
                .push_archive_entry(entry, None::<io::Empty>)
                .map_err(|e| e.to_string())?;
        } else {
            let f = File::open(&item.src_path).map_err(|e| e.to_string())?;
            let buf_sz = adaptive_buffer_size(item.size);
            let reader =
                BufReader::with_capacity(buf_sz, ProgressReader::new(f, Arc::clone(tracker)));
            writer
                .push_archive_entry(entry, Some(reader))
                .map_err(|e| e.to_string())?;
        }
    }

    writer.finish().map_err(|e| e.to_string())?;
    Ok(())
}

fn append_entries_to_tar<W: Write>(
    tar_builder: &mut tar::Builder<W>,
    entries: &[FileEntry],
    output_path: &Path,
    format_tag: &str,
    tracker: &Arc<ProgressTracker>,
) -> Result<(), String> {
    let total_items = entries.len().max(1);

    for (idx, item) in entries.iter().enumerate() {
        if tracker.is_cancelled() {
            return Err(CANCELLED_MARKER.to_string());
        }
        if item.src_path == output_path {
            continue;
        }
        tracker.set_label(format!(
            "{format_tag} ({}/{total_items}): {}",
            idx + 1,
            item.archive_path
        ));

        if item.is_dir {
            tar_builder
                .append_dir(&item.archive_path, &item.src_path)
                .map_err(|e| e.to_string())?;
        } else {
            let meta = fs::metadata(&item.src_path).map_err(|e| e.to_string())?;
            let f = File::open(&item.src_path).map_err(|e| e.to_string())?;
            let buf_sz = adaptive_buffer_size(meta.len());
            let reader =
                BufReader::with_capacity(buf_sz, ProgressReader::new(f, Arc::clone(tracker)));

            let mut header = tar::Header::new_gnu();
            header.set_metadata(&meta);
            header.set_size(meta.len());
            tar_builder
                .append_data(&mut header, &item.archive_path, reader)
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn compress_tar_zst(
    entries: &[FileEntry],
    output_path: &Path,
    level: CompressionLevel,
    threads: usize,
    tracker: &Arc<ProgressTracker>,
) -> Result<(), String> {
    let out_file = File::create(output_path).map_err(|e| e.to_string())?;
    let buffered_out = BufWriter::with_capacity(2 * 1024 * 1024, out_file);
    let mut encoder = zstd::stream::write::Encoder::new(buffered_out, level.zstd_level())
        .map_err(|e| e.to_string())?;

    let threads_u32 = threads.max(1) as u32;
    encoder.multithread(threads_u32).map_err(|e| e.to_string())?;

    let mut tar_builder = tar::Builder::new(encoder);
    let tag = format!("TAR.ZST [{threads_u32} потоков]");
    append_entries_to_tar(&mut tar_builder, entries, output_path, &tag, tracker)?;

    let encoder = tar_builder.into_inner().map_err(|e| e.to_string())?;
    let mut out = encoder.finish().map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn compress_tar_xz(
    entries: &[FileEntry],
    output_path: &Path,
    level: CompressionLevel,
    threads: usize,
    tracker: &Arc<ProgressTracker>,
) -> Result<(), String> {
    let out_file = File::create(output_path).map_err(|e| e.to_string())?;
    let buffered_out = BufWriter::with_capacity(2 * 1024 * 1024, out_file);

    let threads_u32 = threads.max(1) as u32;
    let mut opts = lzma_rust2::XzOptions::with_preset(level.xz_level());
    opts.set_block_size(NonZeroU64::new(16 * 1024 * 1024));
    let encoder =
        lzma_rust2::XzWriterMt::new(buffered_out, opts, threads_u32).map_err(|e| e.to_string())?;

    let mut tar_builder = tar::Builder::new(encoder);
    let tag = format!("TAR.XZ [{threads_u32} потоков]");
    append_entries_to_tar(&mut tar_builder, entries, output_path, &tag, tracker)?;

    let encoder = tar_builder.into_inner().map_err(|e| e.to_string())?;
    let mut out = encoder.finish().map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn compress_tar_br(
    entries: &[FileEntry],
    output_path: &Path,
    level: CompressionLevel,
    tracker: &Arc<ProgressTracker>,
) -> Result<(), String> {
    let out_file = File::create(output_path).map_err(|e| e.to_string())?;
    let buffered_out = BufWriter::with_capacity(2 * 1024 * 1024, out_file);
    let encoder =
        brotli::CompressorWriter::new(buffered_out, 64 * 1024, level.brotli_level(), 22);

    let mut tar_builder = tar::Builder::new(encoder);
    append_entries_to_tar(&mut tar_builder, entries, output_path, "TAR.BR", tracker)?;

    let encoder = tar_builder.into_inner().map_err(|e| e.to_string())?;
    let mut out = encoder.into_inner();
    out.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn compress_tar_gz(
    entries: &[FileEntry],
    output_path: &Path,
    level: CompressionLevel,
    threads: usize,
    pool: Arc<rayon::ThreadPool>,
    tracker: &Arc<ProgressTracker>,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let out_file = File::create(output_path).map_err(|e| e.to_string())?;
    let buffered_out = BufWriter::with_capacity(2 * 1024 * 1024, out_file);
    let gz = ParallelGzipWriter::new(
        buffered_out,
        flate2::Compression::new(level.gzip_level()),
        threads,
        pool,
        cancel,
    );

    let mut tar_builder = tar::Builder::new(gz);
    let tag = format!("TAR.GZ [{threads} потоков]");
    append_entries_to_tar(&mut tar_builder, entries, output_path, &tag, tracker)?;

    let gz = tar_builder.into_inner().map_err(|e| e.to_string())?;
    let mut out = gz.finish().map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn compress_tar_lz4(
    entries: &[FileEntry],
    output_path: &Path,
    tracker: &Arc<ProgressTracker>,
) -> Result<(), String> {
    let out_file = File::create(output_path).map_err(|e| e.to_string())?;
    let buffered_out = BufWriter::with_capacity(4 * 1024 * 1024, out_file);
    let encoder = lz4_flex::frame::FrameEncoder::new(buffered_out);

    let mut tar_builder = tar::Builder::new(encoder);
    append_entries_to_tar(&mut tar_builder, entries, output_path, "TAR.LZ4", tracker)?;

    let encoder = tar_builder.into_inner().map_err(|e| e.to_string())?;
    let mut out = encoder.finish().map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn compress_tar(
    entries: &[FileEntry],
    output_path: &Path,
    tracker: &Arc<ProgressTracker>,
) -> Result<(), String> {
    let out_file = File::create(output_path).map_err(|e| e.to_string())?;
    let buffered_out = BufWriter::with_capacity(4 * 1024 * 1024, out_file);
    let mut tar_builder = tar::Builder::new(buffered_out);
    append_entries_to_tar(&mut tar_builder, entries, output_path, "TAR", tracker)?;

    let mut out = tar_builder.into_inner().map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn precheck_zip_password(
    archive: &mut zip::ZipArchive<MultiVolumeReader>,
    encrypted_files: &[(usize, u64)],
    password: Option<&str>,
) -> Result<(), String> {
    if encrypted_files.is_empty() {
        return Ok(());
    }
    let Some(pw) = password else {
        return Err(PASSWORD_REQUIRED_MARKER.to_string());
    };

    let &(test_idx, test_size) = encrypted_files
        .iter()
        .filter(|(_, sz)| *sz > 0)
        .min_by_key(|(_, sz)| *sz)
        .unwrap_or(&encrypted_files[0]);

    let mut entry = archive
        .by_index_decrypt(test_idx, pw.as_bytes())
        .map_err(|e| map_zip_open_err(e, true))?;

    let check_res = if test_size <= 16 * 1024 * 1024 {
        io::copy(&mut entry, &mut io::sink())
    } else {
        io::copy(&mut entry.take(64 * 1024), &mut io::sink())
    };

    if check_res.is_err() {
        return Err(BAD_PASSWORD_MARKER.to_string());
    }

    Ok(())
}

fn list_zip_contents(
    volumes: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<Vec<ArchiveEntryInfo>, String> {
    let reader = MultiVolumeReader::open(volumes).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(reader).map_err(|e| e.to_string())?;
    let mut entries = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED_MARKER.to_string());
        }
        let entry = archive.by_index_raw(i).map_err(|e| e.to_string())?;
        let Some(segs) = normalized_entry_segments(entry.name()) else {
            continue;
        };
        if segs.is_empty() {
            continue;
        }
        entries.push(ArchiveEntryInfo {
            path: join_normalized_path(&segs),
            is_dir: entry.is_dir(),
            unpacked_size: entry.size(),
            compressed_size: (!entry.is_dir()).then_some(entry.compressed_size()),
            encrypted: !entry.is_dir() && entry.encrypted(),
        });
    }
    Ok(entries)
}

#[allow(clippy::too_many_arguments)]
fn extract_zip_parallel(
    volumes: &[PathBuf],
    extract_dir: &Path,
    password: Option<&str>,
    options: &ExtractOptions,
    pool: &rayon::ThreadPool,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMessage>,
    ctx: egui::Context,
) -> Result<(), String> {
    let mut dirs_to_create: Vec<PathBuf> = Vec::new();
    let mut file_indices: Vec<(usize, bool, PathBuf)> = Vec::new();
    let mut encrypted_files: Vec<(usize, u64)> = Vec::new();
    let mut total_bytes: u64 = 0;

    {
        let reader = MultiVolumeReader::open(volumes).map_err(|e| e.to_string())?;
        let mut archive = zip::ZipArchive::new(reader).map_err(|e| e.to_string())?;

        let mut raw_meta: Vec<(usize, String, bool, bool, u64)> = Vec::with_capacity(archive.len());
        for i in 0..archive.len() {
            let entry = archive.by_index_raw(i).map_err(|e| e.to_string())?;
            if entry.enclosed_name().is_none() {
                continue;
            }
            raw_meta.push((
                i,
                entry.name().to_string(),
                entry.is_dir(),
                entry.encrypted(),
                entry.size(),
            ));
        }

        let strip_root = if options.strip_duplicate_root {
            detect_single_root_folder(
                raw_meta
                    .iter()
                    .map(|(_, name, is_dir, _, _)| (name.as_str(), *is_dir)),
            )
        } else {
            None
        };

        for (i, raw_name, is_dir, is_enc, sz) in raw_meta {
            let Some(subpath_opt) = resolve_extract_subpath(
                &raw_name,
                is_dir,
                strip_root.as_deref(),
                options.selected_paths.as_ref(),
            ) else {
                continue;
            };
            let Some(subpath) = subpath_opt else {
                continue;
            };
            let out_path = extract_dir.join(&subpath);
            if is_dir {
                dirs_to_create.push(out_path);
            } else {
                if let Some(parent) = out_path.parent() {
                    dirs_to_create.push(parent.to_path_buf());
                }
                if is_enc {
                    encrypted_files.push((i, sz));
                }
                total_bytes += sz;
                file_indices.push((i, is_enc, subpath));
            }
        }

        // Проверяем пароль до создания папки, чтобы не оставлять мусор на диске при опечатке
        precheck_zip_password(&mut archive, &encrypted_files, password)?;
    }

    let dir_existed_before = extract_dir.exists();
    fs::create_dir_all(extract_dir).map_err(|e| e.to_string())?;
    for d in dirs_to_create {
        fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    }

    let tracker = ProgressTracker::new(total_bytes, cancel, tx, ctx);
    let total_files = file_indices.len().max(1);
    let done_files = Arc::new(AtomicUsize::new(0));

    let extract_res: Result<(), String> = pool.install(|| {
        file_indices.par_iter().try_for_each_init(
            || -> Result<zip::ZipArchive<MultiVolumeReader>, String> {
                let r = MultiVolumeReader::open(volumes).map_err(|e| e.to_string())?;
                zip::ZipArchive::new(r).map_err(|e| e.to_string())
            },
            |archive_res, (idx, is_encrypted, subpath)| -> Result<(), String> {
                if tracker.is_cancelled() {
                    return Err(CANCELLED_MARKER.to_string());
                }
                let archive = archive_res.as_mut().map_err(|e| e.clone())?;
                let mut entry = if *is_encrypted {
                    let pw = password.ok_or_else(|| PASSWORD_REQUIRED_MARKER.to_string())?;
                    archive
                        .by_index_decrypt(*idx, pw.as_bytes())
                        .map_err(|e| map_zip_open_err(e, true))?
                } else {
                    archive
                        .by_index(*idx)
                        .map_err(|e| map_zip_open_err(e, false))?
                };

                let completed = done_files.fetch_add(1, Ordering::Relaxed) + 1;
                tracker.set_label(format!(
                    "Распаковка ZIP ({completed}/{total_files}): {}",
                    entry.name()
                ));

                let out_path = extract_dir.join(subpath);
                let out_file = File::create(&out_path).map_err(|e| e.to_string())?;
                let buf_sz = adaptive_buffer_size(entry.size());
                let mut out_writer = BufWriter::with_capacity(buf_sz, out_file);
                if let Err(err) = copy_with_progress(&mut entry, &mut out_writer, buf_sz, &tracker)
                {
                    if err.contains(CANCELLED_MARKER) {
                        return Err(err);
                    }
                    if *is_encrypted {
                        return Err(BAD_PASSWORD_MARKER.to_string());
                    }
                    return Err(err);
                }
                out_writer.flush().map_err(|e| e.to_string())?;
                Ok(())
            },
        )
    });

    if let Err(err) = extract_res {
        if !dir_existed_before {
            let _ = fs::remove_dir_all(extract_dir);
        }
        return Err(err);
    }

    Ok(())
}

fn list_7z_contents(
    volumes: &[PathBuf],
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Vec<ArchiveEntryInfo>, String> {
    let has_password = password.is_some();
    let pw = password.map(Password::from).unwrap_or_else(Password::empty);
    let reader = MultiVolumeReader::open(volumes).map_err(|e| e.to_string())?;
    let archive = match ArchiveReader::new(reader, pw) {
        Ok(a) => a,
        Err(e) => return Err(classify_7z_error(&e.to_string(), has_password, true)),
    };

    let meta = archive.archive();
    let mut entries = Vec::with_capacity(meta.files.len());
    for (idx, entry) in meta.files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED_MARKER.to_string());
        }
        let Some(segs) = normalized_entry_segments(entry.name()) else {
            continue;
        };
        if segs.is_empty() {
            continue;
        }
        entries.push(ArchiveEntryInfo {
            path: join_normalized_path(&segs),
            is_dir: entry.is_directory,
            unpacked_size: entry.size,
            compressed_size: (!entry.is_directory && entry.has_stream)
                .then_some(entry.compressed_size),
            encrypted: !entry.is_directory && meta.is_file_encrypted(idx),
        });
    }
    Ok(entries)
}

fn extract_7z(
    volumes: &[PathBuf],
    extract_dir: &Path,
    password: Option<&str>,
    options: &ExtractOptions,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMessage>,
    ctx: egui::Context,
) -> Result<(), String> {
    let has_password = password.is_some();
    let pw = password.map(Password::from).unwrap_or_else(Password::empty);

    let reader = MultiVolumeReader::open(volumes).map_err(|e| e.to_string())?;
    let mut archive = match ArchiveReader::new(reader, pw) {
        Ok(a) => a,
        Err(e) => return Err(classify_7z_error(&e.to_string(), has_password, true)),
    };

    let strip_root = if options.strip_duplicate_root {
        detect_single_root_folder(
            archive
                .archive()
                .files
                .iter()
                .map(|e| (e.name.as_str(), e.is_directory)),
        )
    } else {
        None
    };

    let total_bytes: u64 = archive
        .archive()
        .files
        .iter()
        .filter(|entry| {
            !entry.is_directory
                && matches!(
                    resolve_extract_subpath(
                        entry.name(),
                        false,
                        strip_root.as_deref(),
                        options.selected_paths.as_ref(),
                    ),
                    Some(Some(_))
                )
        })
        .map(|entry| entry.size)
        .sum();

    let dir_existed_before = extract_dir.exists();
    fs::create_dir_all(extract_dir).map_err(|e| e.to_string())?;

    let tracker = ProgressTracker::new(total_bytes, cancel, tx, ctx);
    let mut count = 0usize;

    let res = archive.for_each_entries_with_decision(|entry, entry_reader| {
        if tracker.is_cancelled() {
            return Ok(sevenz_rust2::EntryDecision::Stop);
        }
        let Some(Some(subpath)) = resolve_extract_subpath(
            entry.name(),
            entry.is_directory,
            strip_root.as_deref(),
            options.selected_paths.as_ref(),
        ) else {
            return Ok(sevenz_rust2::EntryDecision::Continue);
        };
        count += 1;
        tracker.set_label(format!(
            "Распаковка 7Z (файлов: {count}): {}",
            entry.name()
        ));
        let dest = extract_dir.join(subpath);
        let mut pr = ProgressReader::new(entry_reader, Arc::clone(&tracker));
        sevenz_rust2::default_entry_extract_fn(entry, &mut pr, &dest)?;
        Ok(sevenz_rust2::EntryDecision::Continue)
    });

    if tracker.is_cancelled() {
        if !dir_existed_before {
            let _ = fs::remove_dir_all(extract_dir);
        }
        return Err(CANCELLED_MARKER.to_string());
    }

    match res {
        Ok(()) => Ok(()),
        Err(e) => {
            let classified = classify_7z_error(&e.to_string(), has_password, false);
            if !dir_existed_before {
                let _ = fs::remove_dir_all(extract_dir);
            }
            Err(classified)
        }
    }
}

const RAW_RAR_SPLIT_ERROR: &str =
    "Сырые части .rar.001 не поддерживаются движком UnRAR — для многотомных RAR используются тома .part1.rar, .part2.rar.";

fn is_raw_rar_split_volumes(volumes: &[PathBuf]) -> bool {
    volumes.is_empty()
        || (volumes.len() > 1
            && volumes
                .iter()
                .any(|p| !p.to_string_lossy().to_ascii_lowercase().ends_with(".rar")))
        || !volumes[0]
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".rar")
}

fn classify_unrar_error(err: &UnrarError, has_password: bool) -> String {
    match err.code {
        UnrarCode::MissingPassword => {
            if has_password {
                BAD_PASSWORD_MARKER.to_string()
            } else {
                PASSWORD_REQUIRED_MARKER.to_string()
            }
        }
        UnrarCode::BadPassword => BAD_PASSWORD_MARKER.to_string(),
        UnrarCode::BadData if has_password => BAD_PASSWORD_MARKER.to_string(),
        _ => err.to_string(),
    }
}

fn open_rar_for_listing(
    path: &Path,
    password: Option<&str>,
) -> Result<unrar::OpenArchive<unrar::List, unrar::CursorBeforeHeader>, String> {
    let has_password = password.is_some();
    if let Some(pw) = password {
        if pw.as_bytes().contains(&0) {
            return Err(BAD_PASSWORD_MARKER.to_string());
        }
        unrar::Archive::with_password(path, pw.as_bytes()).open_for_listing()
    } else {
        unrar::Archive::new(path).open_for_listing()
    }
    .map_err(|e| classify_unrar_error(&e, has_password))
}

fn open_rar_for_processing(
    path: &Path,
    password: Option<&str>,
) -> Result<unrar::OpenArchive<unrar::Process, unrar::CursorBeforeHeader>, String> {
    let has_password = password.is_some();
    if let Some(pw) = password {
        if pw.as_bytes().contains(&0) {
            return Err(BAD_PASSWORD_MARKER.to_string());
        }
        unrar::Archive::with_password(path, pw.as_bytes()).open_for_processing()
    } else {
        unrar::Archive::new(path).open_for_processing()
    }
    .map_err(|e| classify_unrar_error(&e, has_password))
}

fn preflight_rar_info(
    first_volume: &Path,
    password: Option<&str>,
    detect_single_root: bool,
    selected_paths: Option<&HashSet<String>>,
    cancel: &AtomicBool,
) -> Result<(u64, Option<String>), String> {
    let has_password = password.is_some();
    let archive = open_rar_for_listing(first_volume, password)?;
    let mut total = 0u64;
    let mut raw_meta: Vec<(String, bool)> = Vec::new();

    for item in archive {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED_MARKER.to_string());
        }
        match item {
            Ok(entry) => {
                let raw_name = entry.filename.to_string_lossy().into_owned();
                let is_dir = entry.is_directory();
                let segs = normalized_entry_segments(&raw_name);
                let is_selected = match (selected_paths, segs.as_ref()) {
                    (Some(sel), Some(s)) if !s.is_empty() => is_entry_selected(s, sel),
                    (Some(_), _) => false,
                    (None, _) => true,
                };
                if !has_password && entry.is_encrypted() && is_selected {
                    return Err(PASSWORD_REQUIRED_MARKER.to_string());
                }
                if !is_dir && is_selected {
                    total = total.saturating_add(entry.unpacked_size);
                }
                if detect_single_root {
                    raw_meta.push((raw_name, is_dir));
                }
            }
            Err(e) => return Err(classify_unrar_error(&e, has_password)),
        }
    }

    let strip_root = if detect_single_root {
        detect_single_root_folder(raw_meta.iter().map(|(name, is_dir)| (name.as_str(), *is_dir)))
    } else {
        None
    };

    Ok((total, strip_root))
}

fn preflight_rar_unpacked_size(
    first_volume: &Path,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<u64, String> {
    preflight_rar_info(first_volume, password, false, None, cancel).map(|(total, _)| total)
}

fn list_rar_contents(
    volumes: &[PathBuf],
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Vec<ArchiveEntryInfo>, String> {
    if is_raw_rar_split_volumes(volumes) {
        return Err(RAW_RAR_SPLIT_ERROR.to_string());
    }
    let first = &volumes[0];
    let has_password = password.is_some();
    let archive = open_rar_for_listing(first, password)?;
    let mut entries = Vec::new();
    for item in archive {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED_MARKER.to_string());
        }
        match item {
            Ok(entry) => {
                let raw_name = entry.filename.to_string_lossy().into_owned();
                let Some(segs) = normalized_entry_segments(&raw_name) else {
                    continue;
                };
                if segs.is_empty() {
                    continue;
                }
                let is_dir = entry.is_directory();
                entries.push(ArchiveEntryInfo {
                    path: join_normalized_path(&segs),
                    is_dir,
                    unpacked_size: if is_dir { 0 } else { entry.unpacked_size },
                    compressed_size: None,
                    encrypted: !is_dir && entry.is_encrypted(),
                });
            }
            Err(e) => return Err(classify_unrar_error(&e, has_password)),
        }
    }
    Ok(entries)
}

fn extract_rar(
    volumes: &[PathBuf],
    extract_dir: &Path,
    password: Option<&str>,
    options: &ExtractOptions,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMessage>,
    ctx: egui::Context,
) -> Result<(), String> {
    if is_raw_rar_split_volumes(volumes) {
        return Err(RAW_RAR_SPLIT_ERROR.to_string());
    }
    let first = &volumes[0];
    let has_password = password.is_some();
    let dir_existed_before = extract_dir.exists();

    let (total_unpacked, strip_root) = preflight_rar_info(
        first,
        password,
        options.strip_duplicate_root,
        options.selected_paths.as_ref(),
        &cancel,
    )?;

    fs::create_dir_all(extract_dir).map_err(|e| e.to_string())?;

    let tracker = ProgressTracker::new(total_unpacked, cancel, tx, ctx);
    let res = (|| -> Result<(), String> {
        let mut archive = open_rar_for_processing(first, password)?;
        let mut count = 0usize;

        loop {
            if tracker.is_cancelled() {
                return Err(CANCELLED_MARKER.to_string());
            }
            let Some(before_file) = archive
                .read_header()
                .map_err(|e| classify_unrar_error(&e, has_password))?
            else {
                break;
            };
            if tracker.is_cancelled() {
                return Err(CANCELLED_MARKER.to_string());
            }

            let (rel_display, is_dir, unpacked_size) = {
                let entry = before_file.entry();
                (
                    entry.filename.to_string_lossy().into_owned(),
                    entry.is_directory(),
                    entry.unpacked_size,
                )
            };

            let Some(Some(subpath)) = resolve_extract_subpath(
                &rel_display,
                is_dir,
                strip_root.as_deref(),
                options.selected_paths.as_ref(),
            ) else {
                archive = before_file
                    .skip()
                    .map_err(|e| classify_unrar_error(&e, has_password))?;
                continue;
            };

            if is_dir {
                let dir_path = extract_dir.join(&subpath);
                fs::create_dir_all(&dir_path).map_err(|e| e.to_string())?;
                archive = before_file
                    .skip()
                    .map_err(|e| classify_unrar_error(&e, has_password))?;
            } else {
                count += 1;
                tracker.set_label(format!("Распаковка RAR (файлов: {count}): {rel_display}"));
                let dest = extract_dir.join(&subpath);
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                archive = before_file
                    .extract_to(&dest)
                    .map_err(|e| classify_unrar_error(&e, has_password))?;
                tracker.add_bytes(unpacked_size);
            }
        }
        Ok(())
    })();

    if let Err(err) = res {
        if !dir_existed_before {
            let _ = fs::remove_dir_all(extract_dir);
        }
        return Err(err);
    }

    Ok(())
}

fn open_tar_decoder<'a, R: Read + 'a>(
    reader: R,
    format: ArchiveFormat,
) -> Result<(Box<dyn Read + 'a>, &'static str), String> {
    match format {
        ArchiveFormat::TarZst => {
            let dec = zstd::stream::read::Decoder::new(reader).map_err(|e| e.to_string())?;
            Ok((Box::new(dec), "TAR.ZST"))
        }
        ArchiveFormat::TarXz => Ok((Box::new(lzma_rust2::XzReader::new(reader, true)), "TAR.XZ")),
        ArchiveFormat::TarBr => Ok((
            Box::new(brotli::Decompressor::new(reader, 64 * 1024)),
            "TAR.BR",
        )),
        ArchiveFormat::TarGz => Ok((Box::new(MultiGzDecoder::new(reader)), "TAR.GZ")),
        ArchiveFormat::TarLz4 => Ok((
            Box::new(lz4_flex::frame::FrameDecoder::new(reader)),
            "TAR.LZ4",
        )),
        ArchiveFormat::Tar => Ok((Box::new(reader), "TAR")),
        ArchiveFormat::TarBz2 => Ok((Box::new(bzip2::read::MultiBzDecoder::new(reader)), "TAR.BZ2")),
        _ => Err("Неподдерживаемый потоковый формат.".to_string()),
    }
}

fn detect_tar_single_root(
    volumes: &[PathBuf],
    format: ArchiveFormat,
    cancel: &AtomicBool,
) -> Result<Option<String>, String> {
    let reader = MultiVolumeReader::open(volumes).map_err(|e| e.to_string())?;
    let buf_sz = adaptive_buffer_size(reader.total_len());
    let buffered = BufReader::with_capacity(buf_sz, reader);
    let (decoder, _) = open_tar_decoder(buffered, format)?;
    let mut archive = tar::Archive::new(decoder);
    let mut root: Option<String> = None;
    let mut has_any = false;

    for entry_res in archive.entries().map_err(|e| e.to_string())? {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED_MARKER.to_string());
        }
        let entry = entry_res.map_err(|e| e.to_string())?;
        let is_dir = entry.header().entry_type().is_dir();
        let raw_name = entry
            .path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(segs) = normalized_entry_segments(&raw_name) else {
            continue;
        };
        if segs.is_empty() {
            continue;
        }
        has_any = true;
        if segs.len() == 1 && !is_dir {
            return Ok(None);
        }
        let first = &segs[0];
        match &root {
            None => root = Some(first.clone()),
            Some(existing)
                if !existing.eq_ignore_ascii_case(first)
                    && existing.to_lowercase() != first.to_lowercase() =>
            {
                return Ok(None);
            }
            Some(_) => {}
        }
    }

    Ok(if has_any { root } else { None })
}

fn list_tar_stream_contents(
    volumes: &[PathBuf],
    format: ArchiveFormat,
    cancel: &AtomicBool,
) -> Result<Vec<ArchiveEntryInfo>, String> {
    let reader = MultiVolumeReader::open(volumes).map_err(|e| e.to_string())?;
    let buf_sz = adaptive_buffer_size(reader.total_len());
    let buffered = BufReader::with_capacity(buf_sz, reader);
    let (decoder, _) = open_tar_decoder(buffered, format)?;
    let mut archive = tar::Archive::new(decoder);
    let mut entries = Vec::new();

    for entry_res in archive.entries().map_err(|e| e.to_string())? {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED_MARKER.to_string());
        }
        let entry = entry_res.map_err(|e| e.to_string())?;
        let is_dir = entry.header().entry_type().is_dir();
        let size = if is_dir {
            0
        } else {
            entry.header().size().unwrap_or(0)
        };
        let raw_name = entry
            .path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(segs) = normalized_entry_segments(&raw_name) else {
            continue;
        };
        if segs.is_empty() {
            continue;
        }
        entries.push(ArchiveEntryInfo {
            path: join_normalized_path(&segs),
            is_dir,
            unpacked_size: size,
            compressed_size: None,
            encrypted: false,
        });
    }
    Ok(entries)
}

fn extract_tar_stream(
    volumes: &[PathBuf],
    extract_dir: &Path,
    format: ArchiveFormat,
    options: &ExtractOptions,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMessage>,
    ctx: egui::Context,
) -> Result<(), String> {
    let strip_root = if options.strip_duplicate_root {
        detect_tar_single_root(volumes, format, &cancel)?
    } else {
        None
    };

    let dir_existed_before = extract_dir.exists();
    fs::create_dir_all(extract_dir).map_err(|e| e.to_string())?;

    let res = (|| -> Result<(), String> {
        let reader = MultiVolumeReader::open(volumes).map_err(|e| e.to_string())?;
        let total_size = reader.total_len();
        let tracker = ProgressTracker::new(total_size, cancel, tx, ctx);

        let buf_sz = adaptive_buffer_size(total_size);
        let progress_reader =
            BufReader::with_capacity(buf_sz, ProgressReader::new(reader, Arc::clone(&tracker)));

        let (decoder, tag) = open_tar_decoder(progress_reader, format)?;
        unpack_tar_entries(
            decoder,
            extract_dir,
            tag,
            strip_root.as_deref(),
            options.selected_paths.as_ref(),
            &tracker,
        )
    })();

    if res.is_err() && !dir_existed_before {
        let _ = fs::remove_dir_all(extract_dir);
    }

    res
}

fn unpack_tar_entry_to<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    extract_dir: &Path,
    subpath: &Path,
    is_dir: bool,
    tracker: &Arc<ProgressTracker>,
) -> Result<(), String> {
    if is_dir {
        ensure_safe_dir_inside_root(extract_dir, subpath)?;
        return Ok(());
    }
    if !entry.header().entry_type().is_file() {
        return Ok(());
    }
    if let Some(parent) = subpath.parent() {
        ensure_safe_dir_inside_root(extract_dir, parent)?;
    }
    let dest = extract_dir.join(subpath);
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() {
            return Err(format!("Отклонена символическая ссылка: {}", dest.display()));
        }
    }
    let out_file = File::create(&dest).map_err(|e| e.to_string())?;
    let mut writer = BufWriter::with_capacity(64 * 1024, out_file);
    let mut buf = [0u8; 64 * 1024];
    loop {
        if tracker.is_cancelled() {
            return Err(CANCELLED_MARKER.to_string());
        }
        let n = entry.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).map_err(|e| e.to_string())?;
    }
    writer.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn unpack_tar_entries<R: Read>(
    decoder: R,
    extract_dir: &Path,
    tag: &str,
    strip_root: Option<&str>,
    selected_paths: Option<&HashSet<String>>,
    tracker: &Arc<ProgressTracker>,
) -> Result<(), String> {
    let mut archive = tar::Archive::new(decoder);
    let mut count = 0usize;
    let needs_custom_target = strip_root.is_some() || selected_paths.is_some();

    for entry_res in archive.entries().map_err(|e| e.to_string())? {
        if tracker.is_cancelled() {
            return Err(CANCELLED_MARKER.to_string());
        }
        let mut entry = entry_res.map_err(|e| e.to_string())?;
        let name = entry
            .path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "файл".to_string());
        if needs_custom_target {
            let is_dir = entry.header().entry_type().is_dir();
            let Some(Some(subpath)) =
                resolve_extract_subpath(&name, is_dir, strip_root, selected_paths)
            else {
                continue;
            };
            count += 1;
            tracker.set_label(format!("Распаковка {tag} (файлов: {count}): {name}"));
            unpack_tar_entry_to(&mut entry, extract_dir, &subpath, is_dir, tracker)?;
        } else {
            count += 1;
            tracker.set_label(format!("Распаковка {tag} (файлов: {count}): {name}"));
            entry.unpack_in(extract_dir).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

// ---------- Проверка целостности архивов в памяти (без записи на диск) ----------

fn verify_zip_parallel(
    volumes: &[PathBuf],
    password: Option<&str>,
    pool: &rayon::ThreadPool,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMessage>,
    ctx: egui::Context,
) -> Result<(usize, u64), String> {
    let mut file_indices: Vec<(usize, bool)> = Vec::new();
    let mut encrypted_files: Vec<(usize, u64)> = Vec::new();
    let mut total_bytes: u64 = 0;
    let total_entries: usize;

    {
        let reader = MultiVolumeReader::open(volumes).map_err(|e| e.to_string())?;
        let mut archive = zip::ZipArchive::new(reader).map_err(|e| e.to_string())?;
        total_entries = archive.len();
        for i in 0..archive.len() {
            let entry = archive.by_index_raw(i).map_err(|e| e.to_string())?;
            if !entry.is_dir() {
                let is_enc = entry.encrypted();
                let sz = entry.size();
                if is_enc {
                    encrypted_files.push((i, sz));
                }
                total_bytes += sz;
                file_indices.push((i, is_enc));
            }
        }
        precheck_zip_password(&mut archive, &encrypted_files, password)?;
    }

    let tracker = ProgressTracker::new(total_bytes, cancel, tx, ctx);
    let total_files = file_indices.len().max(1);
    let done_files = Arc::new(AtomicUsize::new(0));

    pool.install(|| {
        file_indices.par_iter().try_for_each_init(
            || -> Result<zip::ZipArchive<MultiVolumeReader>, String> {
                let r = MultiVolumeReader::open(volumes).map_err(|e| e.to_string())?;
                zip::ZipArchive::new(r).map_err(|e| e.to_string())
            },
            |archive_res, &(idx, is_encrypted)| -> Result<(), String> {
                if tracker.is_cancelled() {
                    return Err(CANCELLED_MARKER.to_string());
                }
                let archive = archive_res.as_mut().map_err(|e| e.clone())?;
                let mut entry = if is_encrypted {
                    let pw = password.ok_or_else(|| PASSWORD_REQUIRED_MARKER.to_string())?;
                    archive
                        .by_index_decrypt(idx, pw.as_bytes())
                        .map_err(|e| map_zip_open_err(e, true))?
                } else {
                    archive
                        .by_index(idx)
                        .map_err(|e| map_zip_open_err(e, false))?
                };
                let completed = done_files.fetch_add(1, Ordering::Relaxed) + 1;
                tracker.set_label(format!(
                    "Проверка ZIP ({completed}/{total_files}): {}",
                    entry.name()
                ));

                let buf_sz = adaptive_buffer_size(entry.size());
                let mut sink = io::sink();
                if let Err(err) = copy_with_progress(&mut entry, &mut sink, buf_sz, &tracker) {
                    if err.contains(CANCELLED_MARKER) {
                        return Err(err);
                    }
                    if is_encrypted {
                        return Err(BAD_PASSWORD_MARKER.to_string());
                    }
                    return Err(err);
                }
                Ok(())
            },
        )
    })?;

    let checked_bytes = tracker.bytes_done.load(Ordering::Relaxed);
    Ok((total_entries, checked_bytes))
}

fn verify_7z(
    volumes: &[PathBuf],
    password: Option<&str>,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMessage>,
    ctx: egui::Context,
) -> Result<(usize, u64), String> {
    let has_password = password.is_some();
    let pw = password.map(Password::from).unwrap_or_else(Password::empty);

    let reader = MultiVolumeReader::open(volumes).map_err(|e| e.to_string())?;
    let mut archive = match ArchiveReader::new(reader, pw) {
        Ok(a) => a,
        Err(e) => return Err(classify_7z_error(&e.to_string(), has_password, true)),
    };

    let tracker = ProgressTracker::new(0, cancel, tx, ctx);
    let mut count = 0usize;
    let mut read_err: Option<String> = None;

    let res = archive.for_each_entries(|entry, entry_reader| {
        if tracker.is_cancelled() {
            return Ok(false);
        }
        count += 1;
        tracker.set_label(format!(
            "Проверка 7Z (объектов: {count}): {}",
            entry.name()
        ));
        let mut pr = ProgressReader::new(entry_reader, Arc::clone(&tracker));
        if let Err(e) = io::copy(&mut pr, &mut io::sink()) {
            read_err = Some(e.to_string());
            return Ok(false);
        }
        Ok(true)
    });

    if tracker.is_cancelled() {
        return Err(CANCELLED_MARKER.to_string());
    }
    if let Some(err) = read_err {
        return Err(classify_7z_error(&err, has_password, false));
    }
    res.map_err(|e| classify_7z_error(&e.to_string(), has_password, false))?;

    let checked_bytes = tracker.bytes_done.load(Ordering::Relaxed);
    Ok((count, checked_bytes))
}

fn verify_rar(
    volumes: &[PathBuf],
    password: Option<&str>,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMessage>,
    ctx: egui::Context,
) -> Result<(usize, u64), String> {
    if is_raw_rar_split_volumes(volumes) {
        return Err(RAW_RAR_SPLIT_ERROR.to_string());
    }
    let first = &volumes[0];
    let has_password = password.is_some();

    let total_unpacked = preflight_rar_unpacked_size(first, password, &cancel)?;
    let tracker = ProgressTracker::new(total_unpacked, cancel, tx, ctx);
    let mut archive = open_rar_for_processing(first, password)?;
    let mut count = 0usize;

    loop {
        if tracker.is_cancelled() {
            return Err(CANCELLED_MARKER.to_string());
        }
        let Some(before_file) = archive
            .read_header()
            .map_err(|e| classify_unrar_error(&e, has_password))?
        else {
            break;
        };
        if tracker.is_cancelled() {
            return Err(CANCELLED_MARKER.to_string());
        }

        count += 1;
        let (rel_display, unpacked_size) = {
            let entry = before_file.entry();
            (
                entry.filename.to_string_lossy().into_owned(),
                entry.unpacked_size,
            )
        };
        tracker.set_label(format!("Проверка RAR (объектов: {count}): {rel_display}"));
        archive = before_file
            .test()
            .map_err(|e| classify_unrar_error(&e, has_password))?;
        tracker.add_bytes(unpacked_size);
    }

    let checked_bytes = tracker.bytes_done.load(Ordering::Relaxed);
    Ok((count, checked_bytes))
}

fn verify_tar_stream(
    volumes: &[PathBuf],
    format: ArchiveFormat,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMessage>,
    ctx: egui::Context,
) -> Result<(usize, u64), String> {
    let reader = MultiVolumeReader::open(volumes).map_err(|e| e.to_string())?;
    let total_size = reader.total_len();
    let tracker = ProgressTracker::new(total_size, cancel, tx, ctx);

    let buf_sz = adaptive_buffer_size(total_size);
    let progress_reader =
        BufReader::with_capacity(buf_sz, ProgressReader::new(reader, Arc::clone(&tracker)));

    let count = match format {
        ArchiveFormat::TarZst => {
            let decoder = zstd::stream::read::Decoder::new(progress_reader)
                .map_err(|e| e.to_string())?;
            verify_tar_entries(decoder, "TAR.ZST", &tracker)?
        }
        ArchiveFormat::TarXz => {
            let decoder = lzma_rust2::XzReader::new(progress_reader, true);
            verify_tar_entries(decoder, "TAR.XZ", &tracker)?
        }
        ArchiveFormat::TarBr => {
            let decoder = brotli::Decompressor::new(progress_reader, 64 * 1024);
            verify_tar_entries(decoder, "TAR.BR", &tracker)?
        }
        ArchiveFormat::TarGz => {
            let decoder = MultiGzDecoder::new(progress_reader);
            verify_tar_entries(decoder, "TAR.GZ", &tracker)?
        }
        ArchiveFormat::TarLz4 => {
            let decoder = lz4_flex::frame::FrameDecoder::new(progress_reader);
            verify_tar_entries(decoder, "TAR.LZ4", &tracker)?
        }
        ArchiveFormat::Tar => verify_tar_entries(progress_reader, "TAR", &tracker)?,
        ArchiveFormat::TarBz2 => {
            let decoder = bzip2::read::MultiBzDecoder::new(progress_reader);
            verify_tar_entries(decoder, "TAR.BZ2", &tracker)?
        }
        _ => return Err("Неподдерживаемый потоковый формат.".to_string()),
    };

    let checked_bytes = tracker.bytes_done.load(Ordering::Relaxed);
    Ok((count, checked_bytes))
}

fn verify_tar_entries<R: Read>(
    decoder: R,
    tag: &str,
    tracker: &Arc<ProgressTracker>,
) -> Result<usize, String> {
    let mut archive = tar::Archive::new(decoder);
    let mut count = 0usize;
    let mut buf = vec![0u8; 256 * 1024];

    for entry_res in archive.entries().map_err(|e| e.to_string())? {
        if tracker.is_cancelled() {
            return Err(CANCELLED_MARKER.to_string());
        }
        let mut entry = entry_res.map_err(|e| e.to_string())?;
        let name = entry
            .path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "файл".to_string());
        count += 1;
        tracker.set_label(format!("Проверка {tag} (объектов: {count}): {name}"));
        loop {
            if tracker.is_cancelled() {
                return Err(CANCELLED_MARKER.to_string());
            }
            let n = entry.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
        }
    }

    // Дочитываем хвост сжатого потока до EOF, чтобы гарантированно проверить финальные контрольные суммы
    let mut inner = archive.into_inner();
    loop {
        if tracker.is_cancelled() {
            return Err(CANCELLED_MARKER.to_string());
        }
        let n = inner.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
    }

    Ok(count)
}

// ---------- Вспомогательные функции ----------

pub(crate) fn strip_archive_ext(path: &Path) -> String {
    let clean_path = parse_volume_path(path)
        .map(|v| v.base_path)
        .unwrap_or_else(|| path.to_path_buf());
    let name = clean_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "extracted".to_string());
    let lower = name.to_lowercase();
    for ext in [
        ".tar.zst", ".tzst", ".tar.xz", ".txz", ".tar.br", ".tbr", ".tar.gz", ".tgz", ".tar.lz4",
        ".tlz4", ".tar.bz2", ".tbz2", ".tbz", ".tar", ".zip", ".7z", ".rar",
    ] {
        if lower.ends_with(ext) {
            let trimmed = &name[..name.len() - ext.len()];
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    format!("{name}_extracted")
}

fn split_name_and_ext(file_name: &str) -> (&str, &str) {
    let lower = file_name.to_lowercase();
    for ext in [
        ".tar.zst", ".tzst", ".tar.xz", ".txz", ".tar.br", ".tbr", ".tar.gz", ".tgz", ".tar.lz4",
        ".tlz4", ".tar.bz2", ".tbz2", ".tbz", ".tar", ".zip", ".7z", ".rar",
    ] {
        if lower.ends_with(ext) {
            let split_at = file_name.len() - ext.len();
            return (&file_name[..split_at], &file_name[split_at..]);
        }
    }
    match file_name.rfind('.') {
        Some(pos) if pos > 0 => (&file_name[..pos], &file_name[pos..]),
        _ => (file_name, ""),
    }
}

fn path_or_first_part_exists(path: &Path, will_split: bool) -> bool {
    path.exists() || (will_split && volume_part_path(path, 1, 3).exists())
}

pub(crate) fn resolve_unique_path(path: &Path, is_dir: bool, will_split: bool) -> PathBuf {
    if !path_or_first_part_exists(path, will_split) {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archive".to_string());

    let (stem, ext) = if is_dir {
        (file_name.as_str(), "")
    } else {
        split_name_and_ext(&file_name)
    };

    for i in 1..10_000 {
        let candidate = parent.join(format!("{stem} ({i}){ext}"));
        if !path_or_first_part_exists(&candidate, will_split) {
            return candidate;
        }
    }
    path.to_path_buf()
}

pub(crate) fn sanitize_name(name: &str) -> String {
    name.trim()
        .chars()
        .filter(|c| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        .collect()
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["Б", "КиБ", "МиБ", "ГиБ", "ТиБ"];
    let mut size = bytes as f64;
    let mut unit_idx = 0;
    while size >= 1024.0 && unit_idx < UNITS.len() - 1 {
        size /= 1024.0;
        unit_idx += 1;
    }
    if unit_idx == 0 {
        format!("{bytes} Б")
    } else {
        format!("{size:.2} {}", UNITS[unit_idx])
    }
}

pub(crate) fn format_eta(secs: f64) -> String {
    if secs < 1.0 {
        "< 1 с".to_string()
    } else if secs < 60.0 {
        format!("~{:.0} с", secs)
    } else if secs < 3600.0 {
        let total = secs.round() as u64;
        let m = total / 60;
        let s = total % 60;
        format!("~{m} м {s:02} с")
    } else {
        let total = secs.round() as u64;
        let h = total / 3600;
        let m = (total % 3600) / 60;
        format!("~{h} ч {m:02} м")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    struct TempTestDir {
        path: PathBuf,
    }

    impl TempTestDir {
        fn new(tag: &str) -> Self {
            let unique = format!(
                "rustarch_test_{tag}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            );
            let path = std::env::temp_dir().join(unique);
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn prepare_sample_source(root: &Path) -> PathBuf {
        let src_dir = root.join("sample_data");
        let sub_dir = src_dir.join("nested");
        fs::create_dir_all(&sub_dir).expect("create nested dir");
        fs::write(
            src_dir.join("hello.txt"),
            b"RustArch v0.8.0 roundtrip payload text!",
        )
        .expect("write text");
        fs::write(sub_dir.join("clip.png"), b"\x89PNG\r\n\x1a\nFAKEPNGDATA123456")
            .expect("write media");
        src_dir
    }

    #[test]
    fn zip_aes256_password_roundtrip() {
        let tmp = TempTestDir::new("zip_aes");
        let src_dir = prepare_sample_source(&tmp.path);
        let archive_path = tmp.path.join("protected.zip");
        let (tx, _rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let ctx = egui::Context::default();

        let (_, final_path, verify_report) = run_compress(
            &[src_dir],
            &archive_path,
            ArchiveFormat::Zip,
            CompressionLevel::Balanced,
            None,
            Some("ZipPass#2026"),
            true,
            true,
            2,
            Arc::clone(&cancel),
            tx.clone(),
            ctx.clone(),
        )
        .expect("compress zip with AES-256");

        assert!(verify_report.is_some());
        assert!(detect_archive_encrypted(
            std::slice::from_ref(&final_path),
            ArchiveFormat::Zip
        ));

        let bad_dir = tmp.path.join("out_bad");
        let bad_err = run_extract(
            std::slice::from_ref(&final_path),
            &bad_dir,
            ArchiveFormat::Zip,
            Some("WrongPass"),
            false,
            ExtractOptions::default(),
            2,
            Arc::clone(&cancel),
            tx.clone(),
            ctx.clone(),
        )
        .expect_err("wrong password must fail");
        assert!(bad_err.contains(BAD_PASSWORD_MARKER));
        assert!(!bad_dir.exists());

        let ok_dir = tmp.path.join("out_ok");
        run_extract(
            &[final_path],
            &ok_dir,
            ArchiveFormat::Zip,
            Some("ZipPass#2026"),
            false,
            ExtractOptions::default(),
            2,
            cancel,
            tx,
            ctx,
        )
        .expect("extract zip with right password");

        assert_eq!(
            fs::read(ok_dir.join("sample_data/hello.txt")).expect("read extracted txt"),
            b"RustArch v0.8.0 roundtrip payload text!"
        );
        assert_eq!(
            fs::read(ok_dir.join("sample_data/nested/clip.png")).expect("read extracted png"),
            b"\x89PNG\r\n\x1a\nFAKEPNGDATA123456"
        );
    }

    #[test]
    fn sevenz_aes256_password_roundtrip() {
        let tmp = TempTestDir::new("7z_aes");
        let src_dir = prepare_sample_source(&tmp.path);
        let archive_path = tmp.path.join("protected.7z");
        let (tx, _rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let ctx = egui::Context::default();

        let (_, final_path, verify_report) = run_compress(
            &[src_dir],
            &archive_path,
            ArchiveFormat::SevenZ,
            CompressionLevel::Fast,
            None,
            Some("7zPass#2026"),
            true,
            true,
            2,
            Arc::clone(&cancel),
            tx.clone(),
            ctx.clone(),
        )
        .expect("compress 7z with AES-256");

        assert!(verify_report.is_some());
        assert!(detect_archive_encrypted(
            std::slice::from_ref(&final_path),
            ArchiveFormat::SevenZ
        ));

        let bad_dir = tmp.path.join("out_bad");
        let bad_err = run_extract(
            std::slice::from_ref(&final_path),
            &bad_dir,
            ArchiveFormat::SevenZ,
            Some("WrongPass"),
            false,
            ExtractOptions::default(),
            2,
            Arc::clone(&cancel),
            tx.clone(),
            ctx.clone(),
        )
        .expect_err("wrong 7z password must fail");
        assert!(bad_err.contains(BAD_PASSWORD_MARKER));
        assert!(!bad_dir.exists());

        let ok_dir = tmp.path.join("out_ok");
        run_extract(
            &[final_path],
            &ok_dir,
            ArchiveFormat::SevenZ,
            Some("7zPass#2026"),
            false,
            ExtractOptions::default(),
            2,
            cancel,
            tx,
            ctx,
        )
        .expect("extract 7z with right password");

        assert_eq!(
            fs::read(ok_dir.join("sample_data/hello.txt")).expect("read extracted txt"),
            b"RustArch v0.8.0 roundtrip payload text!"
        );
        assert_eq!(
            fs::read(ok_dir.join("sample_data/nested/clip.png")).expect("read extracted png"),
            b"\x89PNG\r\n\x1a\nFAKEPNGDATA123456"
        );
    }

    #[test]
    fn tar_uncompressed_roundtrip_and_extensions() {
        assert_eq!(ArchiveFormat::from_name("backup.tar"), Some(ArchiveFormat::Tar));
        assert_eq!(
            ArchiveFormat::from_name("backup.tar.zst"),
            Some(ArchiveFormat::TarZst)
        );
        assert_eq!(
            ArchiveFormat::from_name("backup.tar.bz2"),
            Some(ArchiveFormat::TarBz2)
        );
        assert_eq!(strip_archive_ext(Path::new("backup.tar")), "backup");
        assert_eq!(strip_archive_ext(Path::new("backup.tar.gz")), "backup");
        assert_eq!(split_name_and_ext("backup.tar"), ("backup", ".tar"));
        assert_eq!(split_name_and_ext("backup.tar.xz"), ("backup", ".tar.xz"));

        let tmp = TempTestDir::new("tar_raw");
        let src_dir = prepare_sample_source(&tmp.path);
        let archive_path = tmp.path.join("raw_bundle.tar");
        let (tx, _rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let ctx = egui::Context::default();

        let (_, final_path, verify_report) = run_compress(
            &[src_dir],
            &archive_path,
            ArchiveFormat::Tar,
            CompressionLevel::Fast,
            None,
            None,
            true,
            true,
            2,
            Arc::clone(&cancel),
            tx.clone(),
            ctx.clone(),
        )
        .expect("compress uncompressed tar");

        assert!(verify_report.is_some());

        let ok_dir = tmp.path.join("out_tar");
        run_extract(
            &[final_path],
            &ok_dir,
            ArchiveFormat::Tar,
            None,
            false,
            ExtractOptions::default(),
            2,
            cancel,
            tx,
            ctx,
        )
        .expect("extract uncompressed tar");

        assert_eq!(
            fs::read(ok_dir.join("sample_data/hello.txt")).expect("read tar txt"),
            b"RustArch v0.8.0 roundtrip payload text!"
        );
        assert_eq!(
            fs::read(ok_dir.join("sample_data/nested/clip.png")).expect("read tar png"),
            b"\x89PNG\r\n\x1a\nFAKEPNGDATA123456"
        );
    }

    #[test]
    fn inspect_split_archive_over_1000_volumes() {
        let tmp = TempTestDir::new("split_1001");
        for i in 1..=1001usize {
            let p = tmp.path.join(format!("big.tar.zst.{i:03}"));
            File::create(&p).expect("create part");
        }
        // Несогласованный лишний ноль не должен мешать канонической серии .001..1001
        File::create(tmp.path.join("big.tar.zst.0002")).expect("create stray part");

        let first = tmp.path.join("big.tar.zst.001");
        let part_1000 = tmp.path.join("big.tar.zst.1000");
        let last = tmp.path.join("big.tar.zst.1001");

        let inspected_from_first = inspect_archive_candidate(&first)
            .expect("inspect from .001")
            .expect("some archive");
        assert_eq!(inspected_from_first.volumes.len(), 1001);
        assert_eq!(inspected_from_first.volumes[0], first);
        assert_eq!(inspected_from_first.volumes[999], part_1000);
        assert_eq!(inspected_from_first.volumes[1000], last);

        let inspected_from_last = inspect_archive_candidate(&last)
            .expect("inspect from .1001")
            .expect("some archive");
        assert_eq!(inspected_from_last.volumes.len(), 1001);
        assert_eq!(inspected_from_last.volumes[0], first);
        assert_eq!(inspected_from_last.volumes[1000], last);

        fs::remove_file(&first).expect("remove .001");
        let err = inspect_archive_candidate(&last)
            .err()
            .expect("missing .001 must fail");
        assert!(err.contains("big.tar.zst.001"));
    }

    #[test]
    fn extract_tar_stream_cleans_up_new_dir_on_cancel_and_error() {
        let tmp = TempTestDir::new("tar_cleanup");
        let src_dir = prepare_sample_source(&tmp.path);
        let good_tar = tmp.path.join("good.tar");
        let (tx, _rx) = mpsc::channel();
        let ctx = egui::Context::default();

        run_compress(
            &[src_dir],
            &good_tar,
            ArchiveFormat::Tar,
            CompressionLevel::Fast,
            None,
            None,
            true,
            false,
            2,
            Arc::new(AtomicBool::new(false)),
            tx.clone(),
            ctx.clone(),
        )
        .expect("build valid tar");

        let default_opts = ExtractOptions::default();

        // 1. Отмена распаковки должна удалить вновь созданную папку
        let cancel_dir = tmp.path.join("out_cancelled");
        assert!(!cancel_dir.exists());
        let cancel_err = extract_tar_stream(
            std::slice::from_ref(&good_tar),
            &cancel_dir,
            ArchiveFormat::Tar,
            &default_opts,
            Arc::new(AtomicBool::new(true)),
            tx.clone(),
            ctx.clone(),
        )
        .expect_err("cancelled extract must fail");
        assert!(cancel_err.contains(CANCELLED_MARKER));
        assert!(!cancel_dir.exists());

        // 2. Битый архив также должен удалить вновь созданную папку
        let corrupt_tar = tmp.path.join("corrupt.tar");
        fs::write(&corrupt_tar, b"NOT_A_VALID_TAR_ARCHIVE_BYTES").expect("write corrupt tar");
        let corrupt_dir = tmp.path.join("out_corrupt");
        let corrupt_err = extract_tar_stream(
            std::slice::from_ref(&corrupt_tar),
            &corrupt_dir,
            ArchiveFormat::Tar,
            &default_opts,
            Arc::new(AtomicBool::new(false)),
            tx.clone(),
            ctx.clone(),
        )
        .expect_err("corrupt tar must fail");
        assert!(!corrupt_err.is_empty());
        assert!(!corrupt_dir.exists());

        // 3. Уже существовавшая до запуска папка не должна удаляться
        let existing_dir = tmp.path.join("out_existing");
        fs::create_dir_all(&existing_dir).expect("create existing dir");
        let _ = extract_tar_stream(
            &[corrupt_tar],
            &existing_dir,
            ArchiveFormat::Tar,
            &default_opts,
            Arc::new(AtomicBool::new(false)),
            tx,
            ctx,
        )
        .expect_err("corrupt tar into existing dir must fail");
        assert!(existing_dir.exists());
    }

    #[test]
    fn safe_overwrite_preserves_existing_archive_on_cancel() {
        let tmp = TempTestDir::new("safe_overwrite");
        let old_payload = b"OLD_ARCHIVE_MUST_SURVIVE_CANCEL";
        let output_path = tmp.path.join("existing.zip");
        fs::write(&output_path, old_payload).expect("write existing archive");

        let old_vol_1 = volume_part_path(&output_path, 1, 3);
        fs::write(&old_vol_1, b"OLD_VOLUME_1").expect("write existing volume");

        // 1. Отмена до начала записи + проверка cleanup_compress_artifacts
        let stale_tmp = temp_archive_path(&output_path);
        let stale_tmp_vol = volume_part_path(&stale_tmp, 1, 3);
        fs::write(&stale_tmp, b"STALE_TMP").expect("write stale tmp");
        fs::write(&stale_tmp_vol, b"STALE_TMP_VOL").expect("write stale tmp vol");

        let (tx0, _rx0) = mpsc::channel();
        let early_res = run_compress(
            &[tmp.path.clone()],
            &output_path,
            ArchiveFormat::Zip,
            CompressionLevel::Fast,
            None,
            None,
            false,
            false,
            2,
            Arc::new(AtomicBool::new(true)),
            tx0,
            egui::Context::default(),
        );
        let early_err = match early_res {
            Err(e) => e,
            Ok(_) => panic!("cancelled compress must return error"),
        };
        assert!(early_err.contains(CANCELLED_MARKER));
        cleanup_compress_artifacts(&output_path);
        assert!(!stale_tmp.exists());
        assert!(!stale_tmp_vol.exists());
        assert_eq!(
            fs::read(&output_path).expect("read original archive"),
            old_payload
        );
        assert_eq!(
            fs::read(&old_vol_1).expect("read original volume"),
            b"OLD_VOLUME_1"
        );

        // 2. Отмена прямо во время сжатия (после создания .rustarch_tmp)
        let batch_dir = tmp.path.join("batch_inputs");
        fs::create_dir_all(&batch_dir).expect("create batch dir");
        for i in 0..200usize {
            let f = batch_dir.join(format!("item_{i:03}.txt"));
            fs::write(&f, format!("payload line {i}\n")).expect("write batch file");
        }

        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let ctx = egui::Context::default();

        let cancel_clone = Arc::clone(&cancel);
        let input_clone = batch_dir.clone();
        let out_clone = output_path.clone();
        let handle = std::thread::spawn(move || {
            run_compress(
                &[input_clone],
                &out_clone,
                ArchiveFormat::Zip,
                CompressionLevel::Fast,
                None,
                Some("CancelTestPw"),
                false,
                false,
                1,
                cancel_clone,
                tx,
                ctx,
            )
        });

        while let Ok(msg) = rx.recv() {
            if let WorkerMessage::Progress { status, .. } = msg {
                if status.starts_with("ZIP") {
                    cancel.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }

        let res = handle.join().expect("worker join");
        let err = match res {
            Err(e) => e,
            Ok(_) => panic!("mid-compress cancel must return error"),
        };
        assert!(err.contains(CANCELLED_MARKER));

        cleanup_compress_artifacts(&output_path);

        assert!(!temp_archive_path(&output_path).exists());
        assert_eq!(
            fs::read(&output_path).expect("read original archive after mid-cancel"),
            old_payload
        );
    }

    #[test]
    fn rar_format_detection_and_strip_ext() {
        assert_eq!(ArchiveFormat::from_name("test.rar"), Some(ArchiveFormat::Rar));
        assert_eq!(ArchiveFormat::from_name("TEST.RAR"), Some(ArchiveFormat::Rar));
        assert_eq!(
            ArchiveFormat::from_name("game.part02.rar"),
            Some(ArchiveFormat::Rar)
        );
        assert!(!ArchiveFormat::Rar.can_compress());
        assert!(!ArchiveFormat::COMPRESSIBLE.contains(&ArchiveFormat::Rar));
        assert_eq!(ArchiveFormat::Rar.extension(), ".rar");
        assert_eq!(ArchiveFormat::Rar.short_label(), ".rar");

        assert_eq!(strip_archive_ext(Path::new("test.rar")), "test");
        assert_eq!(strip_archive_ext(Path::new("game.part1.rar")), "game");
        assert_eq!(strip_archive_ext(Path::new("game.part02.rar")), "game");
        assert_eq!(split_name_and_ext("test.rar"), ("test", ".rar"));
    }

    #[test]
    fn inspect_rar_multipart_and_missing_first_part() {
        let tmp = TempTestDir::new("rar_multipart");
        let p1 = tmp.path.join("game.part1.rar");
        let p2 = tmp.path.join("game.part2.rar");
        let p3 = tmp.path.join("game.part3.rar");
        fs::write(&p1, b"Rar!\x1a\x07\x01\x00PART1").expect("write part1");
        fs::write(&p2, b"PART2").expect("write part2");
        fs::write(&p3, b"PART3").expect("write part3");

        let inspected = inspect_archive_candidate(&p2)
            .expect("inspect from part2")
            .expect("some rar archive");
        assert_eq!(inspected.format, ArchiveFormat::Rar);
        assert_eq!(inspected.volumes, vec![p1.clone(), p2.clone(), p3.clone()]);

        fs::remove_file(&p1).expect("remove part1");
        let err = inspect_archive_candidate(&p2)
            .err()
            .expect("missing part1 must fail");
        assert!(err.contains("game.part1.rar"));
    }

    #[test]
    fn extract_rar_corrupt_returns_error_and_removes_created_dir() {
        let tmp = TempTestDir::new("rar_corrupt");
        let bad_rar = tmp.path.join("broken.rar");
        fs::write(&bad_rar, b"NOT_A_VALID_RAR_PAYLOAD_123456").expect("write broken rar");
        let extract_dir = tmp.path.join("broken_out");
        assert!(!extract_dir.exists());

        let (tx, _rx) = mpsc::channel();
        let err = extract_rar(
            std::slice::from_ref(&bad_rar),
            &extract_dir,
            None,
            &ExtractOptions::default(),
            Arc::new(AtomicBool::new(false)),
            tx,
            egui::Context::default(),
        )
        .expect_err("corrupt rar must fail");

        assert!(!err.is_empty());
        assert!(!extract_dir.exists());
    }

    #[test]
    fn detect_single_root_folder_cases() {
        assert_eq!(
            detect_single_root_folder([
                ("ПРОВЕРКА/", true),
                ("ПРОВЕРКА/файл/", true),
                ("ПРОВЕРКА/файл/doc.txt", false),
            ]),
            Some("ПРОВЕРКА".to_string())
        );
        assert_eq!(
            detect_single_root_folder([
                ("./zapret-1.6.1/bin/winws.exe", false),
                ("zapret-1.6.1\\general.bat", false),
            ]),
            Some("zapret-1.6.1".to_string())
        );
        assert_eq!(
            detect_single_root_folder([("Folder/a.txt", false), ("folder/b.txt", false)]),
            Some("Folder".to_string())
        );
        assert_eq!(
            detect_single_root_folder([("folder/", true), ("readme.txt", false)]),
            None
        );
        assert_eq!(
            detect_single_root_folder([("dir_a/1.txt", false), ("dir_b/2.txt", false)]),
            None
        );
    }

    #[test]
    fn strip_duplicate_root_list_and_selective_extract_roundtrips() {
        let tmp = TempTestDir::new("dedup_preview");
        let root_src = tmp.path.join("zapret_pkg");
        fs::create_dir_all(root_src.join("bin")).expect("create src sub");
        fs::write(root_src.join("general.bat"), b"@echo off\n").expect("write bat");
        fs::write(root_src.join("bin/winws.exe"), b"FAKE_EXE_BYTES").expect("write exe");

        let (tx, _rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let ctx = egui::Context::default();

        for (fmt, filename) in [
            (ArchiveFormat::Zip, "zapret.zip"),
            (ArchiveFormat::SevenZ, "zapret.7z"),
            (ArchiveFormat::TarZst, "zapret.tar.zst"),
        ] {
            let archive_path = tmp.path.join(filename);
            let (_, final_path, _) = run_compress(
                std::slice::from_ref(&root_src),
                &archive_path,
                fmt,
                CompressionLevel::Fast,
                None,
                None,
                true,
                false,
                2,
                Arc::clone(&cancel),
                tx.clone(),
                ctx.clone(),
            )
            .expect("compress archive");

            let entries = list_archive_contents(
                std::slice::from_ref(&final_path),
                fmt,
                None,
                &cancel,
            )
            .expect("list archive contents");
            assert!(entries.iter().any(|e| e.path == "zapret_pkg/general.bat"));
            assert!(entries.iter().any(|e| e.path == "zapret_pkg/bin/winws.exe"));

            // 1. Убираем дубликат корневой папки при распаковке
            let flat_dir = tmp.path.join(format!("out_flat_{}", fmt.short_label()));
            run_extract(
                std::slice::from_ref(&final_path),
                &flat_dir,
                fmt,
                None,
                false,
                ExtractOptions {
                    strip_duplicate_root: true,
                    selected_paths: None,
                },
                2,
                Arc::clone(&cancel),
                tx.clone(),
                ctx.clone(),
            )
            .expect("extract flat");

            assert!(!flat_dir.join("zapret_pkg").exists());
            assert_eq!(
                fs::read(flat_dir.join("general.bat")).expect("flat bat"),
                b"@echo off\n"
            );
            assert_eq!(
                fs::read(flat_dir.join("bin/winws.exe")).expect("flat exe"),
                b"FAKE_EXE_BYTES"
            );

            // 2. Выборочная распаковка + снятие корневой обёртки
            let sel_dir = tmp.path.join(format!("out_sel_{}", fmt.short_label()));
            let mut selected = HashSet::new();
            selected.insert("zapret_pkg/bin/winws.exe".to_string());
            run_extract(
                &[final_path],
                &sel_dir,
                fmt,
                None,
                false,
                ExtractOptions {
                    strip_duplicate_root: true,
                    selected_paths: Some(selected),
                },
                2,
                Arc::clone(&cancel),
                tx.clone(),
                ctx.clone(),
            )
            .expect("selective extract");

            assert!(!sel_dir.join("general.bat").exists());
            assert_eq!(
                fs::read(sel_dir.join("bin/winws.exe")).expect("sel exe"),
                b"FAKE_EXE_BYTES"
            );
        }
    }

    #[test]
    fn detect_batch_archives_groups_splits_and_rejects_mixed_files() {
        let tmp = TempTestDir::new("batch_detect");
        let zip_a = tmp.path.join("a.zip");
        let split_1 = tmp.path.join("b.tar.zst.001");
        let split_2 = tmp.path.join("b.tar.zst.002");
        let plain_txt = tmp.path.join("notes.txt");
        fs::write(&zip_a, b"PK\x05\x06").expect("write zip");
        fs::write(&split_1, b"PART1").expect("write split1");
        fs::write(&split_2, b"PART2").expect("write split2");
        fs::write(&plain_txt, b"hello").expect("write txt");

        // Mixed archive + plain file -> None (falls back to compress)
        assert!(detect_batch_archives(&[zip_a.clone(), plain_txt])
            .expect("mixed should not error")
            .is_none());

        // Only 2 parts of the same split archive -> None (handled by single split flow)
        assert!(detect_batch_archives(&[split_1.clone(), split_2.clone()])
            .expect("single split should not error")
            .is_none());

        // Distinct archive + multipart archive -> 2 grouped archives
        let batch = detect_batch_archives(&[zip_a.clone(), split_1.clone(), split_2.clone()])
            .expect("batch detect ok")
            .expect("should detect 2 archives");
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].base_path, zip_a);
        assert_eq!(batch[1].volumes, vec![split_1, split_2]);
    }
}
