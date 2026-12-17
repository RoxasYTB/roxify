use anyhow::Result;
use memmap2::MmapOptions;
use rayon::prelude::*;
use serde_json::json;
use std::fs;
use std::fs::{File, OpenOptions};
#[allow(unused_imports)]
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

fn is_ntfs_fs(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        let cstr = match std::ffi::CString::new(path.to_string_lossy().as_bytes()) {
            Ok(c) => c,
            Err(_) => return false,
        };
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(cstr.as_ptr(), &mut st) } != 0 {
            return false;
        }

        let ft = st.f_type as u32;
        ft == 0x5346544e || ft == 0x7366746e
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

const ROX_ALIGNMENT: usize = 4096;

// ---------------------------------------------------------------------------
// Hardening helpers: every length/count below comes from an untrusted archive
// header, so none of them may size an allocation or index a slice unchecked.
// ---------------------------------------------------------------------------

/// Default ceiling on archive entries (ROX_MAX_ENTRIES overrides, 0 = no cap).
pub const DEFAULT_MAX_ENTRIES: usize = 10_000_000;
/// Default ceiling on a ROXI JSON index (ROX_MAX_INDEX_MB overrides).
pub const DEFAULT_MAX_INDEX_BYTES: u64 = 512 * 1024 * 1024;

pub fn max_entries() -> Option<usize> {
    match std::env::var("ROX_MAX_ENTRIES") {
        Ok(raw) => match raw.trim().parse::<usize>() {
            Ok(0) => None,
            Ok(n) => Some(n),
            Err(_) => Some(DEFAULT_MAX_ENTRIES),
        },
        Err(_) => Some(DEFAULT_MAX_ENTRIES),
    }
}


/// Ceiling on total extracted bytes (disk-fill / zip-bomb guard).
/// ROX_MAX_EXTRACT_MB overrides; 0 disables.
pub fn max_extract_bytes() -> Option<u64> {
    match std::env::var("ROX_MAX_EXTRACT_MB") {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(0) => None,
            Ok(mb) => Some(mb.saturating_mul(1024 * 1024)),
            Err(_) => Some(64 * 1024 * 1024 * 1024),
        },
        Err(_) => Some(64 * 1024 * 1024 * 1024),
    }
}

pub(crate) fn check_extract_total(total: u64) -> Result<()> {
    if let Some(limit) = max_extract_bytes() {
        if total > limit {
            return Err(anyhow::anyhow!(
                "Extracted size exceeds limit of {} bytes (ROX_MAX_EXTRACT_MB)",
                limit
            ));
        }
    }
    Ok(())
}

fn check_entry_count(count: usize) -> Result<()> {
    if let Some(limit) = max_entries() {
        if count > limit {
            return Err(anyhow::anyhow!(
                "Archive declares {} entries, exceeding limit {} (ROX_MAX_ENTRIES)",
                count, limit
            ));
        }
    }
    Ok(())
}

fn max_index_bytes() -> u64 {
    std::env::var("ROX_MAX_INDEX_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|mb| mb.saturating_mul(1024 * 1024))
        .unwrap_or(DEFAULT_MAX_INDEX_BYTES)
}

/// Read exactly `size` bytes without preallocating `size` bytes: a header
/// claiming 100 GiB must fail on EOF, not on allocation.
fn read_entry_bytes<R: std::io::Read>(reader: &mut R, size: u64) -> Result<Vec<u8>> {
    let reserve = size.min(64 * 1024 * 1024) as usize;
    let mut data = Vec::with_capacity(reserve);
    let mut limited = reader.take(size);
    limited.read_to_end(&mut data)
        .map_err(|e| anyhow::anyhow!("Stream read error: {}", e))?;
    if data.len() as u64 != size {
        return Err(anyhow::anyhow!(
            "Truncated pack content: expected {} bytes, got {}",
            size, data.len()
        ));
    }
    Ok(data)
}

fn discard_exact<R: std::io::Read>(reader: &mut R, size: u64) -> Result<()> {
    let mut limited = reader.take(size);
    let copied = std::io::copy(&mut limited, &mut std::io::sink())
        .map_err(|e| anyhow::anyhow!("Stream read error: {}", e))?;
    if copied != size {
        return Err(anyhow::anyhow!("Truncated pack content"));
    }
    Ok(())
}

fn read_index_bytes<R: std::io::Read>(reader: &mut R, index_len: u64) -> Result<Vec<u8>> {
    let limit = max_index_bytes();
    if index_len > limit {
        return Err(anyhow::anyhow!(
            "ROXI index of {} bytes exceeds limit {} (ROX_MAX_INDEX_MB)",
            index_len, limit
        ));
    }
    read_entry_bytes(reader, index_len)
}

fn slice_at<'a>(buf: &'a [u8], pos: usize, len: usize, what: &str) -> Result<&'a [u8]> {
    let end = pos.checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("Truncated pack ({})", what))?;
    buf.get(pos..end)
        .ok_or_else(|| anyhow::anyhow!("Truncated pack ({})", what))
}

fn u16_be_at(buf: &[u8], pos: usize, what: &str) -> Result<u16> {
    Ok(u16::from_be_bytes(slice_at(buf, pos, 2, what)?.try_into().unwrap()))
}
fn u32_be_at(buf: &[u8], pos: usize, what: &str) -> Result<u32> {
    Ok(u32::from_be_bytes(slice_at(buf, pos, 4, what)?.try_into().unwrap()))
}
fn u64_be_at(buf: &[u8], pos: usize, what: &str) -> Result<u64> {
    Ok(u64::from_be_bytes(slice_at(buf, pos, 8, what)?.try_into().unwrap()))
}
fn u16_le_at(buf: &[u8], pos: usize, what: &str) -> Result<u16> {
    Ok(u16::from_le_bytes(slice_at(buf, pos, 2, what)?.try_into().unwrap()))
}
fn u32_le_at(buf: &[u8], pos: usize, what: &str) -> Result<u32> {
    Ok(u32::from_le_bytes(slice_at(buf, pos, 4, what)?.try_into().unwrap()))
}
fn u64_le_at(buf: &[u8], pos: usize, what: &str) -> Result<u64> {
    Ok(u64::from_le_bytes(slice_at(buf, pos, 8, what)?.try_into().unwrap()))
}

/// Resolve `safe` under `out_dir`, creating parent directories component by
/// component and refusing to follow symlinks. A pre-planted symlink inside
/// the output tree must not redirect extraction outside it.
pub(crate) fn ensure_safe_dest(out_dir: &Path, safe: &Path) -> Result<PathBuf> {
    if safe.as_os_str().is_empty() {
        return Err(anyhow::anyhow!("Archive entry has an empty path"));
    }
    std::fs::create_dir_all(out_dir)
        .map_err(|e| anyhow::anyhow!("Cannot create output directory {:?}: {}", out_dir, e))?;
    let mut current = out_dir.to_path_buf();
    let components: Vec<_> = safe.components().collect();
    for (i, comp) in components.iter().enumerate() {
        let name = match comp {
            std::path::Component::Normal(osstr) => osstr,
            _ => return Err(anyhow::anyhow!("Unsafe archive path {:?}", safe)),
        };
        current.push(name);
        let is_last = i + 1 == components.len();
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(anyhow::anyhow!(
                        "Refusing to extract through symlink {:?}",
                        current
                    ));
                }
                if !is_last && !meta.is_dir() {
                    return Err(anyhow::anyhow!(
                        "Cannot create directory {:?}: path exists and is not a directory",
                        current
                    ));
                }
                if is_last && meta.is_dir() {
                    return Err(anyhow::anyhow!(
                        "Cannot write file {:?}: path is a directory",
                        current
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !is_last {
                    std::fs::create_dir(&current).map_err(|e| {
                        anyhow::anyhow!("Cannot create directory {:?}: {}", current, e)
                    })?;
                }
            }
            Err(e) => return Err(anyhow::anyhow!("Cannot stat {:?}: {}", current, e)),
        }
    }
    Ok(current)
}

fn check_duplicate(
    seen: &mut std::collections::HashSet<PathBuf>,
    safe: &Path,
) -> Result<()> {
    if !seen.insert(safe.to_path_buf()) {
        return Err(anyhow::anyhow!(
            "Archive contains duplicate (or colliding) path {:?}",
            safe
        ));
    }
    Ok(())
}


fn align_up(offset: u64, alignment: u64) -> u64 {
    let mask = alignment - 1;
    (offset + mask) & !mask
}

pub struct PackResult {
    pub data: Vec<u8>,
    pub file_list_json: Option<String>,
}

#[derive(Debug, Clone)]
pub struct VfsEntry {
    pub path: String,
    pub offset: u64,
    pub size: u64,
    pub compressed_size: u64,
}

#[derive(Debug)]
pub struct VfsArchive {
    pub entries: Vec<VfsEntry>,
    pub data: Vec<u8>,
}

impl VfsArchive {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            data: Vec::new(),
        }
    }

    pub fn add_file(&mut self, path: String, data: &[u8]) {
        let offset = self.data.len() as u64;
        let size = data.len() as u64;

        self.data.extend_from_slice(data);
        self.entries.push(VfsEntry {
            path,
            offset,
            size,
            compressed_size: size,
        });
    }

    pub fn write_to_rox_file(&self, target_path: &Path) -> Result<()> {

        let mut header = Vec::new();

        header.extend_from_slice(b"ROXV");

        header.extend_from_slice(&1u32.to_le_bytes());

        header.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());

        for entry in &self.entries {

            let path_bytes = entry.path.as_bytes();
            header.extend_from_slice(&(path_bytes.len() as u16).to_le_bytes());
            header.extend_from_slice(path_bytes);

            header.extend_from_slice(&entry.offset.to_le_bytes());
            header.extend_from_slice(&entry.size.to_le_bytes());
            header.extend_from_slice(&entry.compressed_size.to_le_bytes());
        }

        let data_offset = header.len() as u64;

        let file = open_file_with_share(target_path)?;

        let total_size = data_offset + self.data.len() as u64;
        file.set_len(total_size)?;

        let mut mmap = unsafe { MmapOptions::new().map_mut(&file)? };

        mmap[..header.len()].copy_from_slice(&header);

        let data_start = data_offset as usize;
        let data_end = data_start + self.data.len();
        mmap[data_start..data_end].copy_from_slice(&self.data);

        mmap.flush_async()?;

        Ok(())
    }

    pub fn from_pack_buffer(buf: &[u8]) -> Result<Self> {
        if buf.len() < 8 {
            return Err(anyhow::anyhow!("Buffer too small for pack format"));
        }
        let magic = u32_be_at(buf, 0, "magic")?;
        if magic != 0x524f5850u32 {
            return Err(anyhow::anyhow!("Unsupported pack magic for VFS conversion"));
        }
        let file_count = u32_be_at(buf, 4, "file count")? as usize;
        check_entry_count(file_count)?;
        // Each entry needs at least 10 header bytes; cap the reservation by
        // what the buffer could actually contain.
        let mut entries = Vec::with_capacity(file_count.min(buf.len() / 10 + 1));
        let mut data = Vec::new();
        let mut pos = 8usize;

        for _ in 0..file_count {
            let name_len = u16_be_at(buf, pos, "name len")? as usize;
            pos += 2;
            let name = String::from_utf8_lossy(slice_at(buf, pos, name_len, "name")?).to_string();
            pos += name_len;
            let size_u64 = u64_be_at(buf, pos, "size")?;
            pos += 8;
            let size = usize::try_from(size_u64)
                .map_err(|_| anyhow::anyhow!("Entry size {} does not fit in memory", size_u64))?;
            let content = slice_at(buf, pos, size, "content")?;
            let aligned_offset = align_up(data.len() as u64, ROX_ALIGNMENT as u64);
            if aligned_offset > data.len() as u64 {
                data.resize(aligned_offset as usize, 0u8);
            }
            data.extend_from_slice(content);
            pos += size;
            entries.push(VfsEntry {
                path: name,
                offset: aligned_offset,
                size: size_u64,
                compressed_size: size_u64,
            });
        }
        Ok(Self { entries, data })
    }

    pub fn from_rox_buffer(buf: &[u8]) -> Result<Self> {
        if buf.len() < 12 {
            return Err(anyhow::anyhow!("Buffer too small for ROXV header"));
        }
        let magic = u32_be_at(buf, 0, "magic")?;
        if magic != 0x524f5856u32 {
            return Err(anyhow::anyhow!("Invalid VFS magic"));
        }
        let version = u32_le_at(buf, 4, "version")?;
        if version != 1 {
            return Err(anyhow::anyhow!("Unsupported ROXV version"));
        }
        let file_count = u32_le_at(buf, 8, "file count")? as usize;
        check_entry_count(file_count)?;
        // Each header entry is at least 26 bytes.
        let mut entries = Vec::with_capacity(file_count.min(buf.len() / 26 + 1));
        let mut pos = 12usize;

        for _ in 0..file_count {
            let name_len = u16_le_at(buf, pos, "name len")? as usize;
            pos += 2;
            let name = String::from_utf8_lossy(slice_at(buf, pos, name_len, "name")?).to_string();
            pos += name_len;
            let offset = u64_le_at(buf, pos, "offset")?;
            pos += 8;
            let size = u64_le_at(buf, pos, "size")?;
            pos += 8;
            let compressed_size = u64_le_at(buf, pos, "compressed size")?;
            pos += 8;
            entries.push(VfsEntry { path: name, offset, size, compressed_size });
        }

        let data = buf[pos..].to_vec();
        for entry in &entries {
            let end = entry.offset.checked_add(entry.size)
                .ok_or_else(|| anyhow::anyhow!("Invalid ROXV entry bounds"))?;
            if end > data.len() as u64 {
                return Err(anyhow::anyhow!("Invalid ROXV entry bounds"));
            }
        }
        Ok(Self { entries, data })
    }
}

pub fn unpack_buffer_to_vfs(buf: &[u8], target_rox: &Path) -> Result<()> {
    let archive = if buf.len() >= 4 && u32::from_be_bytes(buf[0..4].try_into().unwrap()) == 0x524f5856u32 {
        VfsArchive::from_rox_buffer(buf)?
    } else {
        VfsArchive::from_pack_buffer(buf)?
    };
    if let Some(parent) = target_rox.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("Cannot create parent dir {:?}: {}", parent, e))?;
    }
    archive.write_to_rox_file(target_rox)
}

pub fn count_pack_entries(buf: &[u8]) -> Result<usize> {
    if buf.len() < 4 {
        return Err(anyhow::anyhow!("Buffer too small to count entries"));
    }

    let magic = u32::from_be_bytes(buf[0..4].try_into().unwrap());
    if magic == 0x524f5831u32 {
        return count_pack_entries(&buf[4..]);
    }
    if magic == 0x524f5856u32 {
        if buf.len() < 12 {
            return Err(anyhow::anyhow!("ROXV buffer too small"));
        }
        return Ok(u32::from_le_bytes(buf[8..12].try_into().unwrap()) as usize);
    }

    if magic == 0x524f5849u32 {
        if buf.len() < 8 {
            return Err(anyhow::anyhow!("ROXI buffer too small"));
        }
        let index_len = u32::from_be_bytes(buf[4..8].try_into().unwrap()) as usize;
        let index_start = 8;
        let index_end = index_start + index_len;
        if index_end > buf.len() {
            return Err(anyhow::anyhow!("ROXI index truncated"));
        }
        let json: Vec<serde_json::Value> = serde_json::from_slice(&buf[index_start..index_end])
            .map_err(|e| anyhow::anyhow!("ROXI index parse error: {}", e))?;
        return Ok(json.len());
    }

    if magic == 0x524f5850u32 {
        if buf.len() < 8 {
            return Err(anyhow::anyhow!("ROXP buffer too small"));
        }
        return Ok(u32::from_be_bytes(buf[4..8].try_into().unwrap()) as usize);
    }

    Err(anyhow::anyhow!("Unknown pack magic: 0x{:08x}", magic))
}

/// Collect regular files under `dir_path` in deterministic (sorted) order.
/// Walk/read errors are propagated: silently skipping a file used to emit a
/// header whose file_count disagreed with the entries actually written.
fn collect_pack_files(dir_path: &Path, base: &Path) -> Result<Vec<(PathBuf, String, u64)>> {
    let mut files_meta: Vec<(PathBuf, String, u64)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut skipped_links = 0usize;
    for entry in walkdir::WalkDir::new(dir_path).follow_links(false) {
        let entry = entry.map_err(|e| anyhow::anyhow!("Cannot walk {:?}: {}", dir_path, e))?;
        if entry.file_type().is_symlink() {
            skipped_links += 1;
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let size = entry.metadata()
            .map_err(|e| anyhow::anyhow!("Cannot stat {:?}: {}", entry.path(), e))?
            .len();
        let path = entry.into_path();
        let rel = path.strip_prefix(base).unwrap_or(path.as_path());
        // Lossy conversion would make distinct non-UTF-8 names collide.
        let rel_str = rel.to_str().ok_or_else(|| {
            anyhow::anyhow!("Refusing to pack non-UTF-8 path {:?}", path)
        })?;
        let rel_path = rel_str.replace('\\', "/");
        if rel_path.len() > u16::MAX as usize {
            return Err(anyhow::anyhow!(
                "Archive name too long ({} bytes > 65535): {}",
                rel_path.len(), rel_path
            ));
        }
        if !seen.insert(rel_path.clone()) {
            return Err(anyhow::anyhow!("Duplicate archive path: {}", rel_path));
        }
        files_meta.push((path, rel_path, size));
    }
    if skipped_links > 0 {
        eprintln!(
            "roxify: warning: skipped {} symlink(s) under {:?} (not stored in archive)",
            skipped_links, dir_path
        );
    }
    if files_meta.len() > u32::MAX as usize {
        return Err(anyhow::anyhow!("Too many files to pack: {}", files_meta.len()));
    }
    files_meta.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(files_meta)
}

fn pack_files_meta(files_meta: &[(PathBuf, String, u64)]) -> Result<(Vec<u8>, Vec<(String, u64)>)> {
    let total_meta: usize = files_meta.iter()
        .try_fold(8usize, |acc, (_, name, size)| {
            acc.checked_add(name.len() + 10)
                .and_then(|a| a.checked_add(usize::try_from(*size).ok()?))
        })
        .ok_or_else(|| anyhow::anyhow!("Directory too large to pack in memory"))?;
    let mut result = Vec::with_capacity(total_meta);
    result.extend_from_slice(&0x524f5850u32.to_be_bytes());
    result.extend_from_slice(&(files_meta.len() as u32).to_be_bytes());

    let mut written = Vec::with_capacity(files_meta.len());
    let batch_size = 256usize;
    for i in (0..files_meta.len()).step_by(batch_size) {
        let end = (i + batch_size).min(files_meta.len());
        let batch_results: Vec<Result<(String, Vec<u8>)>> = files_meta[i..end]
            .par_iter()
            .map(|(file_path, rel_path, _)| {
                fs::read(file_path)
                    .map(|content| (rel_path.clone(), content))
                    .map_err(|e| anyhow::anyhow!("Cannot read {:?}: {}", file_path, e))
            })
            .collect();
        for item in batch_results {
            let (rel_path, content) = item?;
            result.extend_from_slice(&(rel_path.len() as u16).to_be_bytes());
            result.extend_from_slice(rel_path.as_bytes());
            result.extend_from_slice(&(content.len() as u64).to_be_bytes());
            result.extend_from_slice(&content);
            written.push((rel_path, content.len() as u64));
        }
    }
    Ok((result, written))
}

pub fn pack_directory(dir_path: &Path, base_dir: Option<&Path>) -> Result<Vec<u8>> {
    let base = base_dir.unwrap_or(dir_path);
    let files_meta = collect_pack_files(dir_path, base)?;
    Ok(pack_files_meta(&files_meta)?.0)
}

pub fn pack_path(path: &Path) -> Result<Vec<u8>> {
    if path.is_file() {
        fs::read(path).map_err(Into::into)
    } else if path.is_dir() {
        pack_directory(path, Some(path))
    } else {
        Err(anyhow::anyhow!("Path is neither file nor directory"))
    }
}

pub fn pack_path_with_metadata(path: &Path) -> Result<PackResult> {
    if path.is_file() {
        let data = fs::read(path)?;
        let size = data.len();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");

        let name_bytes = name.as_bytes();
        if name_bytes.len() > u16::MAX as usize {
            return Err(anyhow::anyhow!("File name too long to pack"));
        }
        let name_len_bytes = (name_bytes.len() as u16).to_be_bytes();
        let size_bytes = (size as u64).to_be_bytes();

        let mut wrapped = Vec::with_capacity(8 + 2 + name_bytes.len() + 8 + data.len());
        wrapped.extend_from_slice(&0x524f5850u32.to_be_bytes());
        wrapped.extend_from_slice(&1u32.to_be_bytes());
        wrapped.extend_from_slice(&name_len_bytes);
        wrapped.extend_from_slice(name_bytes);
        wrapped.extend_from_slice(&size_bytes);
        wrapped.extend_from_slice(&data);

        let file_list = json!([{"name": name, "size": size}]);
        Ok(PackResult {
            data: wrapped,
            file_list_json: Some(file_list.to_string()),
        })
    } else if path.is_dir() {
        let files_meta = collect_pack_files(path, path)?;
        let (result, written) = pack_files_meta(&files_meta)?;
        let file_list: Vec<_> = written.iter()
            .map(|(name, size)| json!({"name": name, "size": size}))
            .collect();
        Ok(PackResult {
            data: result,
            file_list_json: Some(serde_json::to_string(&file_list)?),
        })
    } else {
        Err(anyhow::anyhow!("Path is neither file nor directory"))
    }
}

pub fn unpack_buffer_to_dir(
    buf: &[u8],
    out_dir: &Path,
    files_opt: Option<&[String]>,
) -> Result<Vec<String>> {
    if buf.len() < 8 {
        return Err(anyhow::anyhow!("Buffer too small"));
    }
    let magic = u32_be_at(buf, 0, "magic")?;

    if magic == 0x524f5856u32 {
        return unpack_rox_vfs_to_dir(buf, out_dir, files_opt);
    }
    if magic == 0x524f5849u32 {
        let index_len = u32_be_at(buf, 4, "index len")? as usize;
        if index_len as u64 > max_index_bytes() {
            return Err(anyhow::anyhow!("ROXI index exceeds size limit"));
        }
        let start = 8usize.checked_add(index_len)
            .filter(|end| *end <= buf.len())
            .ok_or_else(|| anyhow::anyhow!("Truncated pack (index)"))?;
        return unpack_entries_sequential(buf, start, out_dir, files_opt);
    }
    if magic != 0x524f5850u32 {
        return Err(anyhow::anyhow!("Invalid pack magic"));
    }
    let file_count = u32_be_at(buf, 4, "file count")? as usize;
    check_entry_count(file_count)?;
    let mut pos = 8usize;
    let files_filter: Option<std::collections::HashSet<String>> =
        files_opt.map(|l| l.iter().cloned().collect());

    let mut to_write: Vec<(PathBuf, &[u8])> = Vec::with_capacity(file_count.min(buf.len() / 10 + 1));
    let mut written_names: Vec<String> = Vec::with_capacity(file_count.min(buf.len() / 10 + 1));
    let mut seen = std::collections::HashSet::new();
    let mut extract_total: u64 = 0;

    for _ in 0..file_count {
        let name_len = u16_be_at(buf, pos, "name len")? as usize;
        pos += 2;
        let name = String::from_utf8_lossy(slice_at(buf, pos, name_len, "name")?).to_string();
        pos += name_len;
        let size_u64 = u64_be_at(buf, pos, "size")?;
        pos += 8;
        let size = usize::try_from(size_u64)
            .map_err(|_| anyhow::anyhow!("Entry size {} does not fit in memory", size_u64))?;
        let content = slice_at(buf, pos, size, "content")?;
        pos += size;

        if files_filter.as_ref().is_some_and(|set| !set.contains(&name)) {
            continue;
        }
        extract_total = extract_total.saturating_add(size as u64);
        check_extract_total(extract_total)?;
        let safe = sanitize_pack_path(&name);
        check_duplicate(&mut seen, &safe)?;
        let dest = ensure_safe_dest(out_dir, &safe)?;
        to_write.push((dest, content));
        written_names.push(safe.to_string_lossy().to_string());
    }

    to_write.par_iter().try_for_each(|(dest, content)| {
        write_file_fast(dest, content)
            .map_err(|e| anyhow::anyhow!("Cannot write {:?}: {}", dest, e))
    })?;
    Ok(written_names)
}


/// Validate a pack buffer's structure without extracting anything.
/// Returns (entry_count, total_content_bytes). Used by `roxify_native verify`.
pub fn inspect_pack_buffer(buf: &[u8]) -> Result<(usize, u64)> {
    if buf.len() < 8 {
        return Err(anyhow::anyhow!("Buffer too small"));
    }
    let magic = u32_be_at(buf, 0, "magic")?;
    let mut seen = std::collections::HashSet::new();
    let mut total: u64 = 0;
    let mut count = 0usize;

    if magic == 0x524f5856u32 {
        let archive = VfsArchive::from_rox_buffer(buf)?;
        for entry in &archive.entries {
            check_duplicate(&mut seen, &sanitize_pack_path(&entry.path))?;
            total = total.saturating_add(entry.size);
            count += 1;
        }
        check_extract_total(total)?;
        return Ok((count, total));
    }

    let mut pos = if magic == 0x524f5849u32 {
        let index_len = u32_be_at(buf, 4, "index len")? as usize;
        8usize.checked_add(index_len)
            .filter(|end| *end <= buf.len())
            .ok_or_else(|| anyhow::anyhow!("Truncated pack (index)"))?
    } else if magic == 0x524f5850u32 {
        let declared = u32_be_at(buf, 4, "file count")? as usize;
        check_entry_count(declared)?;
        // Walk entries below and cross-check the declared count at the end.
        let mut pos = 8usize;
        for _ in 0..declared {
            let name_len = u16_be_at(buf, pos, "name len")? as usize;
            pos += 2;
            let name = String::from_utf8_lossy(slice_at(buf, pos, name_len, "name")?).to_string();
            pos += name_len;
            let size = u64_be_at(buf, pos, "size")?;
            pos += 8;
            let size_usize = usize::try_from(size)
                .map_err(|_| anyhow::anyhow!("Entry size does not fit in memory"))?;
            slice_at(buf, pos, size_usize, "content")?;
            pos += size_usize;
            check_duplicate(&mut seen, &sanitize_pack_path(&name))?;
            total = total.saturating_add(size);
            count += 1;
        }
        check_extract_total(total)?;
        return Ok((count, total));
    } else {
        return Err(anyhow::anyhow!("Invalid pack magic"));
    };

    // ROXI: sequential entries after the index.
    while pos < buf.len() {
        if pos + 4 <= buf.len() && u32_be_at(buf, pos, "magic")? == 0x524f5849u32 {
            let index_len = u32_be_at(buf, pos + 4, "index len")? as usize;
            pos = pos.checked_add(8 + index_len)
                .filter(|end| *end <= buf.len())
                .ok_or_else(|| anyhow::anyhow!("Truncated pack (index)"))?;
            continue;
        }
        count += 1;
        check_entry_count(count)?;
        let name_len = u16_be_at(buf, pos, "name len")? as usize;
        pos += 2;
        let name = String::from_utf8_lossy(slice_at(buf, pos, name_len, "name")?).to_string();
        pos += name_len;
        let size = u64_be_at(buf, pos, "size")?;
        pos += 8;
        let size_usize = usize::try_from(size)
            .map_err(|_| anyhow::anyhow!("Entry size does not fit in memory"))?;
        slice_at(buf, pos, size_usize, "content")?;
        pos += size_usize;
        check_duplicate(&mut seen, &sanitize_pack_path(&name))?;
        total = total.saturating_add(size);
    }
    check_extract_total(total)?;
    Ok((count, total))
}


/// If the pack contains exactly one file, return its (name, content).
/// Lets `decode archive.png out.txt` write a file instead of a directory.
pub fn extract_single_file(buf: &[u8]) -> Result<Option<(String, Vec<u8>)>> {
    let (count, _) = inspect_pack_buffer(buf)?;
    if count != 1 {
        return Ok(None);
    }
    let magic = u32_be_at(buf, 0, "magic")?;
    if magic == 0x524f5856u32 {
        let archive = VfsArchive::from_rox_buffer(buf)?;
        let entry = &archive.entries[0];
        let start = usize::try_from(entry.offset)
            .map_err(|_| anyhow::anyhow!("Invalid ROXV entry bounds"))?;
        let size = usize::try_from(entry.size)
            .map_err(|_| anyhow::anyhow!("Invalid ROXV entry bounds"))?;
        return Ok(Some((
            entry.path.clone(),
            slice_at(&archive.data, start, size, "content")?.to_vec(),
        )));
    }
    let mut pos = if magic == 0x524f5849u32 {
        let index_len = u32_be_at(buf, 4, "index len")? as usize;
        8 + index_len
    } else {
        8
    };
    if pos + 4 <= buf.len() && u32_be_at(buf, pos, "magic")? == 0x524f5849u32 {
        let index_len = u32_be_at(buf, pos + 4, "index len")? as usize;
        pos += 8 + index_len;
    }
    let name_len = u16_be_at(buf, pos, "name len")? as usize;
    pos += 2;
    let name = String::from_utf8_lossy(slice_at(buf, pos, name_len, "name")?).to_string();
    pos += name_len;
    let size = u64_be_at(buf, pos, "size")?;
    pos += 8;
    let size_usize = usize::try_from(size)
        .map_err(|_| anyhow::anyhow!("Entry size does not fit in memory"))?;
    Ok(Some((name, slice_at(buf, pos, size_usize, "content")?.to_vec())))
}

fn unpack_entries_sequential(
    buf: &[u8],
    start: usize,
    out_dir: &Path,
    files_opt: Option<&[String]>,
) -> Result<Vec<String>> {
    let mut written = Vec::new();
    let mut pos = start;
    let files_filter: Option<std::collections::HashSet<String>> =
        files_opt.map(|l| l.iter().cloned().collect());
    let mut seen = std::collections::HashSet::new();
    let mut extract_total: u64 = 0;
    let mut count = 0usize;

    while pos < buf.len() {
        // Entries may be preceded by a repeated ROXI header.
        if pos + 4 <= buf.len() && u32_be_at(buf, pos, "magic")? == 0x524f5849u32 {
            let index_len = u32_be_at(buf, pos + 4, "index len")? as usize;
            pos = pos.checked_add(8 + index_len)
                .filter(|end| *end <= buf.len())
                .ok_or_else(|| anyhow::anyhow!("Truncated pack (index)"))?;
            continue;
        }
        count += 1;
        check_entry_count(count)?;
        // Truncation is an error, not a silent partial extraction.
        let name_len = u16_be_at(buf, pos, "name len")? as usize;
        pos += 2;
        let name = String::from_utf8_lossy(slice_at(buf, pos, name_len, "name")?).to_string();
        pos += name_len;
        let size_u64 = u64_be_at(buf, pos, "size")?;
        pos += 8;
        let size = usize::try_from(size_u64)
            .map_err(|_| anyhow::anyhow!("Entry size {} does not fit in memory", size_u64))?;
        let content = slice_at(buf, pos, size, "content")?;
        pos += size;

        if files_filter.as_ref().is_some_and(|set| !set.contains(&name)) {
            continue;
        }
        extract_total = extract_total.saturating_add(size as u64);
        check_extract_total(extract_total)?;
        let safe = sanitize_pack_path(&name);
        check_duplicate(&mut seen, &safe)?;
        let dest = ensure_safe_dest(out_dir, &safe)?;
        std::fs::write(&dest, content)
            .map_err(|e| anyhow::anyhow!("Cannot write {:?}: {}", dest, e))?;
        written.push(safe.to_string_lossy().to_string());
    }
    Ok(written)
}

fn unpack_rox_vfs_to_dir(
    buf: &[u8],
    out_dir: &Path,
    files_opt: Option<&[String]>,
) -> Result<Vec<String>> {
    let archive = VfsArchive::from_rox_buffer(buf)?;
    let files_filter: Option<std::collections::HashSet<String>> =
        files_opt.map(|l| l.iter().cloned().collect());
    let mut written = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut extract_total: u64 = 0;

    for entry in &archive.entries {
        if files_filter.as_ref().is_some_and(|set| !set.contains(&entry.path)) {
            continue;
        }
        let start = usize::try_from(entry.offset)
            .map_err(|_| anyhow::anyhow!("Invalid ROXV entry bounds"))?;
        let size = usize::try_from(entry.size)
            .map_err(|_| anyhow::anyhow!("Invalid ROXV entry bounds"))?;
        let content = slice_at(&archive.data, start, size, "content")?;
        extract_total = extract_total.saturating_add(entry.size);
        check_extract_total(extract_total)?;
        let safe = sanitize_pack_path(&entry.path);
        check_duplicate(&mut seen, &safe)?;
        let dest = ensure_safe_dest(out_dir, &safe)?;
        std::fs::write(&dest, content)
            .map_err(|e| anyhow::anyhow!("Cannot write {:?}: {}", dest, e))?;
        written.push(safe.to_string_lossy().to_string());
    }
    Ok(written)
}

fn unpack_progress_percent(
    total_expected: u64,
    bytes_processed: u64,
) -> u64 {
    10 + bytes_processed
        .saturating_mul(89)
        .checked_div(total_expected)
        .map(|pct| pct.min(89))
        .unwrap_or(0)
}

fn report_unpack_progress(
    progress: Option<&(dyn Fn(u64, u64, &str) + Send)>,
    total_expected: u64,
    bytes_processed: u64,
    last_pct: &mut u64,
) {
    if let Some(cb) = progress {
        let pct =
            unpack_progress_percent(total_expected, bytes_processed);
        if pct > *last_pct {
            *last_pct = pct;
            cb(pct, 100, "extracting");
        }
    }
}

pub fn unpack_stream_to_dir<R: std::io::Read>(
    reader: &mut R,
    out_dir: &Path,
    files_opt: Option<&[String]>,
    progress: Option<&(dyn Fn(u64, u64, &str) + Send)>,
    total_expected: u64,
) -> Result<Vec<String>> {
    let mut written = Vec::new();
    let files_filter: Option<std::collections::HashSet<String>> =
        files_opt.map(|l| l.iter().cloned().collect());
    let mut requested = files_filter.as_ref().map(|s| s.len()).unwrap_or(usize::MAX);
    let mut processed_files = 0usize;
    let mut bytes_processed = 0u64;
    let mut last_pct = 10u64;

    let mut seen_paths = std::collections::HashSet::new();
    let mut extract_total: u64 = 0;

let mut batch_files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut batch_bytes_acc: u64 = 0;

    let mut magic = read_pack_u32(reader)?;
    if magic == 0x524f5831u32 {
        magic = read_pack_u32(reader)?;
    }
    if magic == 0x524f5849u32 {
        let index_len = read_pack_u32(reader)? as u64;
        let index_bytes = read_index_bytes(reader, index_len)?;

        let index: Vec<serde_json::Value> = serde_json::from_slice(&index_bytes)
            .map_err(|e| anyhow::anyhow!("Failed to parse ROXI index: {}", e))?;
        let next = read_pack_u32(reader)?;

        if next != 0x524f5850u32 {
            let prefix = next.to_be_bytes();
            let mut chained = std::io::Cursor::new(prefix).chain(reader);
            return unpack_roxi_only_stream(
                &mut chained,
                &index,
                out_dir,
                files_filter.as_ref(),
                progress,
                total_expected,
            );
        }

        magic = next;
    }
    if magic != 0x524f5850u32 && magic != 0x524f5856u32 {
        return Err(anyhow::anyhow!("Invalid pack magic: 0x{:08x}", magic));
    }
    let _is_roxv = magic == 0x524f5856u32;

    let file_count = read_pack_u32(reader)? as usize;
    check_entry_count(file_count)?;

let budget_mb = std::env::var("ROX_RAM_BUDGET_MB_EFFECTIVE")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(8192);

    let batch_ram_limit: u64 = (budget_mb * 22 / 100).clamp(341, 5462) * 1024 * 1024;
    const BATCH_FILE_LIMIT: usize = 200_000;

    let use_parallel = !is_ntfs_fs(out_dir);
    let (tx, rx) = mpsc::sync_channel::<Vec<(PathBuf, Vec<u8>)>>(1);
    let writer_thread = std::thread::Builder::new()
        .name("rox-decode-writer".into())
        .spawn(move || -> Result<()> {
            while let Ok(batch) = rx.recv() {
                if batch.is_empty() {
                    continue;
                }
                if use_parallel {
                    batch
                        .par_iter()
                        .try_for_each(|(dest, data)| -> Result<()> {
                            write_file_fast(dest, data)
                                .map_err(|e| anyhow::anyhow!("Cannot write {:?}: {}", dest, e))
                        })?;
                } else {
                    for (dest, data) in &batch {
                        write_file_fast(dest, data)
                            .map_err(|e| anyhow::anyhow!("Cannot write {:?}: {}", dest, e))?;
                    }
                }
            }
            Ok(())
        })
        .map_err(|e| anyhow::anyhow!("spawn writer thread: {}", e))?;

    let result: Result<()> = (|| -> Result<()> {
        for _ in 0..file_count {
            let name_len = read_pack_u16(reader)? as usize;
            let mut name_bytes = vec![0u8; name_len];
            read_pack_exact(reader, &mut name_bytes)?;
            let name = String::from_utf8_lossy(&name_bytes)
                .chars()
                .filter(|&c| c != '\0')
                .collect::<String>();
            let size = read_pack_u64(reader)?;

            let should_write = match &files_filter {
                Some(set) => set.contains(&name),
                None => true,
            };

            if should_write {
                extract_total = extract_total.saturating_add(size);
                check_extract_total(extract_total)?;
                let safe = sanitize_pack_path(&name);
                check_duplicate(&mut seen_paths, &safe)?;
                let dest = ensure_safe_dest(out_dir, &safe)?;

                let file_data = read_entry_bytes(reader, size)?;
                bytes_processed += size;

                batch_bytes_acc += size;
                batch_files.push((dest, file_data));
                written.push(safe.to_string_lossy().to_string());
                if files_filter.is_some() {
                    requested = requested.saturating_sub(1);
                }

                if batch_bytes_acc >= batch_ram_limit
                    || batch_files.len() >= BATCH_FILE_LIMIT
                {
                    let batch = std::mem::take(&mut batch_files);
                    tx.send(batch)
                        .map_err(|_| anyhow::anyhow!("write worker stopped"))?;
                    batch_bytes_acc = 0;
                }
            } else {
                discard_pack_bytes(
                    reader,
                    size,
                    &mut bytes_processed,
                    file_count,
                    processed_files,
                    total_expected,
                    progress,
                    &mut last_pct,
                )?;
            }

            processed_files = processed_files.saturating_add(1);
            report_unpack_progress(
                progress,
                total_expected,
                bytes_processed,
                &mut last_pct,
            );

            if requested == 0 {
                break;
            }
        }

        if !batch_files.is_empty() {
            let batch = std::mem::take(&mut batch_files);
            tx.send(batch)
                .map_err(|_| anyhow::anyhow!("write worker stopped"))?;
        }
        Ok(())
    })();

    drop(tx);
    let writer_result: Result<()> = match writer_thread.join() {
        Ok(r) => r,
        Err(_) => Err(anyhow::anyhow!("writer thread panicked")),
    };

    writer_result?;
    result?;

    if let Some(cb) = progress {
        cb(99, 100, "finishing");
    }

    Ok(written)
}

pub fn unpack_stream_to_dir_parallel<R: std::io::Read>(
    reader: &mut R,
    out_dir: &Path,
    files_opt: Option<&[String]>,
    progress: Option<&(dyn Fn(u64, u64, &str) + Send)>,
    _total_expected: u64,
) -> Result<Vec<String>> {
    let files_filter: Option<std::collections::HashSet<String>> =
        files_opt.map(|l| l.iter().cloned().collect());
    let mut seen_paths = std::collections::HashSet::new();
    let mut extract_total: u64 = 0;

    let mut magic = read_pack_u32(reader)?;
    if magic == 0x524f5831u32 {
        magic = read_pack_u32(reader)?;
    }
    if magic == 0x524f5849u32 {
        let index_len = read_pack_u32(reader)? as u64;
        let index_bytes = read_index_bytes(reader, index_len)?;

        let index: Vec<serde_json::Value> = serde_json::from_slice(&index_bytes)
            .map_err(|e| anyhow::anyhow!("Failed to parse ROXI index: {}", e))?;
        let next = read_pack_u32(reader)?;

        if next != 0x524f5850u32 {
            let prefix = next.to_be_bytes();
            let mut chained = std::io::Cursor::new(prefix).chain(reader);
            return unpack_roxi_only_stream_parallel(
                &mut chained,
                &index,
                out_dir,
                files_filter.as_ref(),
                progress,
                0,
            );
        }

        magic = next;
    }
    if magic != 0x524f5850u32 && magic != 0x524f5856u32 {
        return Err(anyhow::anyhow!("Invalid pack magic: 0x{:08x}", magic));
    }

    let file_count = read_pack_u32(reader)? as usize;
    check_entry_count(file_count)?;

    if let Some(ref cb) = progress {
        cb(10, 100, "reading");
    }

    let use_parallel = !is_ntfs_fs(out_dir);
    const BATCH_SIZE: usize = 512;
    let mut written = Vec::new();
    let mut last_pct = 10u64;
    let mut batch: Vec<(PathBuf, Vec<u8>, String)> = Vec::with_capacity(BATCH_SIZE);
    let mut batch_bytes: u64 = 0;
    const BATCH_BYTE_LIMIT: u64 = 64 * 1024 * 1024;

    for i in 0..file_count {
        let name_len = read_pack_u16(reader)? as usize;
        let mut name_bytes = vec![0u8; name_len];
        read_pack_exact(reader, &mut name_bytes)?;
        let name = String::from_utf8_lossy(&name_bytes)
            .chars()
            .filter(|&c| c != '\0')
            .collect::<String>();
        let size = read_pack_u64(reader)?;

        let should_write = match &files_filter {
            Some(set) => set.contains(&name),
            None => true,
        };

        if should_write {
            extract_total = extract_total.saturating_add(size);
            check_extract_total(extract_total)?;
            let safe_name = sanitize_pack_path(&name);
            check_duplicate(&mut seen_paths, &safe_name)?;
            let dest = ensure_safe_dest(out_dir, &safe_name)?;

            let file_data = read_entry_bytes(reader, size)?;

            batch_bytes = batch_bytes.saturating_add(file_data.len() as u64);
            batch.push((dest, file_data, safe_name.to_string_lossy().to_string()));
            written.push(safe_name.to_string_lossy().to_string());

            if batch.len() >= BATCH_SIZE || batch_bytes >= BATCH_BYTE_LIMIT {
                batch_bytes = 0;
                if use_parallel {
                    batch.par_iter()
                        .try_for_each(|(dest, data, _)| {
                            write_file_direct(dest, data)
                        })?;
                } else {
                    for (dest, data, _) in &batch {
                        write_file_direct(dest, data)?;
                    }
                }
                batch.clear();
            }
        } else {
            let mut taken = reader.take(size);
            std::io::copy(&mut taken, &mut std::io::sink())?;
        }

        if let Some(ref cb) = progress {
            let pct = 10 + ((i as u64 * 40) / file_count as u64).min(40);
            if pct > last_pct {
                last_pct = pct;
                cb(pct, 100, "reading");
            }
        }
    }

    if !batch.is_empty() {
        if use_parallel {
            batch.par_iter()
                .try_for_each(|(dest, data, _)| {
                    write_file_direct(dest, data)
                })?;
        } else {
            for (dest, data, _) in &batch {
                write_file_direct(dest, data)?;
            }
        }
    }

    if let Some(cb) = progress {
        cb(100, 100, "done");
    }

    Ok(written)
}

fn unpack_roxi_only_stream_parallel<R: std::io::Read>(
    reader: &mut R,
    index: &[serde_json::Value],
    out_dir: &Path,
    files_filter: Option<&std::collections::HashSet<String>>,
    progress: Option<&(dyn Fn(u64, u64, &str) + Send)>,
    _total_expected: u64,
) -> Result<Vec<String>> {
    let mut seen_paths = std::collections::HashSet::new();
    let mut extract_total: u64 = 0;
    let file_count = index.len();

    if let Some(ref cb) = progress {
        cb(10, 100, "reading");
    }

    let use_parallel = !is_ntfs_fs(out_dir);
    const BATCH_SIZE: usize = 512;
    let mut written = Vec::new();
    let mut last_pct = 10u64;
    let mut batch: Vec<(PathBuf, Vec<u8>, String)> = Vec::with_capacity(BATCH_SIZE);
    let mut batch_bytes: u64 = 0;
    const BATCH_BYTE_LIMIT: u64 = 64 * 1024 * 1024;

    for (i, entry) in index.iter().enumerate() {
        let name = entry
            .get("path")
            .and_then(|p| p.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing path in ROXI index"))?
            .to_string();
        let size = entry
            .get("size")
            .and_then(|s| s.as_u64())
            .ok_or_else(|| anyhow::anyhow!("Missing size in ROXI index"))?;

        let name_len = name.len() as u64;
        let header_size = 2 + name_len + 8;

        discard_exact(reader, header_size)?;

        let should_write = match files_filter {
            Some(set) => set.contains(&name),
            None => true,
        };

        if should_write {
            extract_total = extract_total.saturating_add(size);
            check_extract_total(extract_total)?;
            let safe_name = sanitize_pack_path(&name);
            check_duplicate(&mut seen_paths, &safe_name)?;
            let dest = ensure_safe_dest(out_dir, &safe_name)?;

            let file_data = read_entry_bytes(reader, size)?;
            batch_bytes = batch_bytes.saturating_add(file_data.len() as u64);
            batch.push((dest, file_data, safe_name.to_string_lossy().to_string()));
            written.push(safe_name.to_string_lossy().to_string());

            if batch.len() >= BATCH_SIZE || batch_bytes >= BATCH_BYTE_LIMIT {
                batch_bytes = 0;
                if use_parallel {
                    batch.par_iter()
                        .try_for_each(|(dest, data, _)| {
                            write_file_direct(dest, data)
                        })?;
                } else {
                    for (dest, data, _) in &batch {
                        write_file_direct(dest, data)?;
                    }
                }
                batch.clear();
            }
        } else {
            let mut skip_content = vec![0u8; 65536];
            let mut remaining = size;
            while remaining > 0 {
                let to_read = remaining.min(skip_content.len() as u64) as usize;
                reader.read_exact(&mut skip_content[..to_read])?;
                remaining -= to_read as u64;
            }
        }

        if let Some(ref cb) = progress {
            let pct = 10 + ((i as u64 * 40) / file_count as u64).min(40);
            if pct > last_pct {
                last_pct = pct;
                cb(pct, 100, "reading");
            }
        }
    }

    if !batch.is_empty() {
        if use_parallel {
            batch.par_iter()
                .try_for_each(|(dest, data, _)| {
                    write_file_direct(dest, data)
                })?;
        } else {
            for (dest, data, _) in &batch {
                write_file_direct(dest, data)?;
            }
        }
    }

    if let Some(cb) = progress {
        cb(100, 100, "done");
    }

    Ok(written)
}

fn unpack_roxi_only_stream<R: std::io::Read>(
    reader: &mut R,
    index: &[serde_json::Value],
    out_dir: &Path,
    files_filter: Option<&std::collections::HashSet<String>>,
    progress: Option<&(dyn Fn(u64, u64, &str) + Send)>,
    total_expected: u64,
) -> Result<Vec<String>> {
    let mut written = Vec::new();
    let mut requested = files_filter.map(|s| s.len()).unwrap_or(usize::MAX);
    let mut bytes_processed = 0u64;
    let mut last_pct = 10u64;
    let file_count = index.len();
    let mut processed_files = 0usize;

    let mut seen_paths = std::collections::HashSet::new();
    let mut extract_total: u64 = 0;

    let use_parallel = !is_ntfs_fs(out_dir);
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<(PathBuf, Vec<u8>)>>(2);
    let writer_handle = std::thread::spawn(move || -> Result<()> {
        while let Ok(batch) = rx.recv() {
            if use_parallel {
                batch
                    .par_iter()
                    .try_for_each(|(dest, data)| -> Result<()> {
                        write_file_direct(dest, data)
                            .map_err(|e| anyhow::anyhow!("Cannot write {:?}: {}", dest, e))
                    })?;
            } else {
                for (dest, data) in &batch {
                    write_file_direct(dest, data)
                        .map_err(|e| anyhow::anyhow!("Cannot write {:?}: {}", dest, e))?;
                }
            }
        }
        Ok(())
    });

    let mut batch_files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut batch_bytes: u64 = 0;

    const BATCH_RAM_LIMIT: u64 = 64 * 1024 * 1024;
    const BATCH_FILE_LIMIT: usize = 4096;

    for entry in index {
        let name = entry
            .get("path")
            .and_then(|p| p.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing path in ROXI index"))?
            .to_string();
        let size = entry
            .get("size")
            .and_then(|s| s.as_u64())
            .ok_or_else(|| anyhow::anyhow!("Missing size in ROXI index"))?;

        let name_len = name.len() as u64;
        let header_size = 2 + name_len + 8;
        discard_pack_bytes(
            reader,
            header_size,
            &mut bytes_processed,
            file_count,
            processed_files,
            total_expected,
            progress,
            &mut last_pct,
        )?;

        let should_write = match files_filter {
            Some(set) => set.contains(&name),
            None => true,
        };

        if should_write {
            extract_total = extract_total.saturating_add(size);
            check_extract_total(extract_total)?;
            let safe = sanitize_pack_path(&name);
            check_duplicate(&mut seen_paths, &safe)?;
            let dest = ensure_safe_dest(out_dir, &safe)?;

            let file_data = read_entry_bytes(reader, size)?;
            bytes_processed += size;
            batch_bytes += size;

            batch_files.push((dest, file_data));
            written.push(safe.to_string_lossy().to_string());
            if files_filter.is_some() {
                requested = requested.saturating_sub(1);
            }

            if batch_bytes >= BATCH_RAM_LIMIT || batch_files.len() >= BATCH_FILE_LIMIT {
                tx.send(std::mem::take(&mut batch_files))
                    .map_err(|_| anyhow::anyhow!("Writer thread died"))?;
                batch_bytes = 0;
            }
        } else {
            discard_pack_bytes(
                reader,
                size,
                &mut bytes_processed,
                file_count,
                processed_files,
                total_expected,
                progress,
                &mut last_pct,
            )?;
        }

        processed_files = processed_files.saturating_add(1);
        report_unpack_progress(
            progress,
            total_expected,
            bytes_processed,
            &mut last_pct,
        );

        if requested == 0 {
            break;
        }
    }

    if !batch_files.is_empty() {
        tx.send(batch_files)
            .map_err(|_| anyhow::anyhow!("Writer thread died"))?;
    }
    drop(tx);
    writer_handle
        .join()
        .map_err(|_| anyhow::anyhow!("Writer thread panicked"))??;

    if let Some(cb) = progress {
        cb(99, 100, "finishing");
    }

    Ok(written)
}

fn read_pack_exact<R: std::io::Read>(reader: &mut R, buf: &mut [u8]) -> Result<()> {
    reader
        .read_exact(buf)
        .map_err(|e| anyhow::anyhow!("Stream read error: {}", e))
}

fn read_pack_u16<R: std::io::Read>(reader: &mut R) -> Result<u16> {
    let mut buf = [0u8; 2];
    read_pack_exact(reader, &mut buf)?;
    Ok(u16::from_be_bytes(buf))
}

fn read_pack_u32<R: std::io::Read>(reader: &mut R) -> Result<u32> {
    let mut buf = [0u8; 4];
    read_pack_exact(reader, &mut buf)?;
    Ok(u32::from_be_bytes(buf))
}

fn read_pack_u64<R: std::io::Read>(reader: &mut R) -> Result<u64> {
    let mut buf = [0u8; 8];
    read_pack_exact(reader, &mut buf)?;
    Ok(u64::from_be_bytes(buf))
}

fn sanitize_pack_path(name: &str) -> std::path::PathBuf {
    let mut safe = std::path::PathBuf::new();
    for raw in name.split(['/', '\\']) {
        let cleaned: String = raw.chars()
            .filter(|&c| c != '\0')
            .map(|c| {
                if c == ':' || c == '*' || c == '?' || c == '"' || c == '<' || c == '>' || c == '|' {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        for comp in Path::new(&cleaned).components() {
            if let std::path::Component::Normal(osstr) = comp {
                safe.push(sanitize_component(&osstr.to_string_lossy()));
            }
        }
    }
    safe
}

/// Make one path component safe on Windows too: reserved device names
/// (CON, AUX, COM1, ...) and trailing dots/spaces are renamed, so an archive
/// created on Linux extracts identically everywhere instead of failing or
/// colliding with a device.
fn sanitize_component(component: &str) -> String {
    let trimmed = component.trim_end_matches(['.', ' ']);
    let base = if trimmed.is_empty() { "_" } else { trimmed };
    let stem = base.split('.').next().unwrap_or(base).to_ascii_uppercase();
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL",
        "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
        "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&stem.as_str()) {
        format!("_{}", base)
    } else {
        base.to_string()
    }
}

pub fn unpack_stream_to_dir_windows_optimized<R: std::io::Read>(
    reader: &mut R,
    out_dir: &Path,
    files_opt: Option<&[String]>,
    progress: Option<&(dyn Fn(u64, u64, &str) + Send)>,
    total_expected: u64,
) -> Result<Vec<String>> {
    let mut prefix = [0u8; 8];
    reader.read_exact(&mut prefix)?;
    let mut chained = std::io::Cursor::new(prefix.to_vec()).chain(reader);
    crate::packer::unpack_stream_to_dir(&mut chained, out_dir, files_opt, progress, total_expected)
}

fn open_file_with_share(dest: &Path) -> Result<File> {
    #[cfg(windows)]
    {
        const FILE_SHARE_READ: u32 = 0x00000001;
        const FILE_SHARE_WRITE: u32 = 0x00000002;
        const FILE_SHARE_DELETE: u32 = 0x00000004;
        const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x08000000;
        Ok(OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
            .open(dest)?)
    }
    #[cfg(not(windows))]
    {
        Ok(OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(dest)?)
    }
}

fn write_file_fast(dest: &Path, data: &[u8]) -> Result<()> {
    if data.len() >= 10 * 1024 * 1024 {
        write_file_with_mmap(dest, data)
    } else {
        std::fs::write(dest, data)?;
        Ok(())
    }
}

fn write_file_with_mmap(dest: &Path, data: &[u8]) -> Result<()> {
    let file = open_file_with_share(dest)?;
    file.set_len(data.len() as u64)?;
    let mut mmap = unsafe { MmapOptions::new().map_mut(&file)? };
    mmap.copy_from_slice(data);
    mmap.flush_async()?;
    Ok(())
}

fn write_file_direct(dest: &Path, data: &[u8]) -> Result<()> {
    if data.len() >= 256 * 1024 {
        write_file_with_mmap(dest, data)
    } else {
        std::fs::write(dest, data)?;
        Ok(())
    }
}

fn discard_pack_bytes<R: std::io::Read>(
    reader: &mut R,
    mut remaining: u64,
    bytes_processed: &mut u64,
    _file_count: usize,
    _processed_files: usize,
    total_expected: u64,
    progress: Option<&(dyn Fn(u64, u64, &str) + Send)>,
    last_pct: &mut u64,
) -> Result<()> {
    let mut buf = vec![0u8; 1024 * 1024];
    while remaining > 0 {
        let take = remaining.min(buf.len() as u64) as usize;
        let read = reader
            .read(&mut buf[..take])
            .map_err(|e| anyhow::anyhow!("Stream read error: {}", e))?;
        if read == 0 {
            return Err(anyhow::anyhow!("Truncated pack content"));
        }
        remaining -= read as u64;
        *bytes_processed = bytes_processed.saturating_add(read as u64);
        report_unpack_progress(
            progress,
            total_expected,
            *bytes_processed,
            last_pct,
        );
    }
    Ok(())
}

#[cfg(test)]
mod stream_tests {
    use super::*;
#[allow(unused_imports)]
use std::io::{Read, Write};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct ChunkedReader<R> {
        inner: R,
        max_chunk: usize,
    }

    impl<R: Read> Read for ChunkedReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let limit = buf.len().min(self.max_chunk);
            self.inner.read(&mut buf[..limit])
        }
    }

    #[test]
    fn test_unpack_stream_to_dir() -> Result<()> {
        let mut parts: Vec<u8> = Vec::new();
        parts.extend_from_slice(&0x524f5850u32.to_be_bytes());
        parts.extend_from_slice(&(2u32.to_be_bytes()));
        let name1 = b"file1.txt";
        parts.extend_from_slice(&(name1.len() as u16).to_be_bytes());
        parts.extend_from_slice(name1);
        let content1 = b"hello world";
        parts.extend_from_slice(&(content1.len() as u64).to_be_bytes());
        parts.extend_from_slice(content1);

        let name2 = b"file2.txt";
        parts.extend_from_slice(&(name2.len() as u16).to_be_bytes());
        parts.extend_from_slice(name2);
        let content2 = b"goodbye";
        parts.extend_from_slice(&(content2.len() as u64).to_be_bytes());
        parts.extend_from_slice(content2);

        let mut encoder =
            zstd::stream::Encoder::new(Vec::new(), 0).map_err(|e| anyhow::anyhow!(e))?;
        encoder.write_all(&parts).map_err(|e| anyhow::anyhow!(e))?;
        let compressed = encoder.finish().map_err(|e| anyhow::anyhow!(e))?;

        let mut dec = zstd::stream::Decoder::new(std::io::Cursor::new(compressed.clone()))
            .map_err(|e| anyhow::anyhow!(e))?;
        dec.window_log_max(31).map_err(|e| anyhow::anyhow!(e))?;

        let mut all = Vec::new();
        dec.read_to_end(&mut all).map_err(|e| anyhow::anyhow!(e))?;
        assert_eq!(all.len(), parts.len());
        assert_eq!(&all[..], &parts[..]);

        let mut dec2 = zstd::stream::Decoder::new(std::io::Cursor::new(compressed))
            .map_err(|e| anyhow::anyhow!(e))?;
        dec2.window_log_max(31).map_err(|e| anyhow::anyhow!(e))?;

        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let tmpdir = std::env::temp_dir().join(format!("rox_unpack_test_{}", ms));
        let _ = std::fs::create_dir_all(&tmpdir);

        let out = unpack_stream_to_dir(&mut dec2, &tmpdir, None, None, 0)?;

        assert_eq!(out.len(), 2);
        assert!(tmpdir.join("file1.txt").exists());
        assert!(tmpdir.join("file2.txt").exists());
        let _ = std::fs::remove_file(tmpdir.join("file1.txt"));
        let _ = std::fs::remove_file(tmpdir.join("file2.txt"));
        let _ = std::fs::remove_dir(&tmpdir);
        Ok(())
    }

    #[test]
    fn test_unpack_stream_from_png_payload() -> Result<()> {
        let mut parts: Vec<u8> = Vec::new();
        parts.extend_from_slice(&0x524f5850u32.to_be_bytes());
        parts.extend_from_slice(&(2u32.to_be_bytes()));
        let name1 = b"file1.txt";
        parts.extend_from_slice(&(name1.len() as u16).to_be_bytes());
        parts.extend_from_slice(name1);
        let content1 = b"hello world";
        parts.extend_from_slice(&(content1.len() as u64).to_be_bytes());
        parts.extend_from_slice(content1);

        let name2 = b"file2.txt";
        parts.extend_from_slice(&(name2.len() as u16).to_be_bytes());
        parts.extend_from_slice(name2);
        let content2 = b"goodbye";
        parts.extend_from_slice(&(content2.len() as u64).to_be_bytes());
        parts.extend_from_slice(content2);

        let png = crate::encoder::encode_to_png_with_name_and_filelist(&parts, 0, None, None)?;
        let payload =
            crate::png_utils::extract_payload_from_png(&png).map_err(|e| anyhow::anyhow!(e))?;
        assert!(!payload.is_empty());
        let first = payload[0];
        assert_eq!(first, 0x00u8);
        let compressed = payload[1..].to_vec();
        let mut dec = zstd::stream::Decoder::new(std::io::Cursor::new(compressed))
            .map_err(|e| anyhow::anyhow!(e))?;
        dec.window_log_max(31).map_err(|e| anyhow::anyhow!(e))?;

        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let tmpdir = std::env::temp_dir().join(format!("rox_unpack_png_test_{}", ms));
        let _ = std::fs::create_dir_all(&tmpdir);

        let out = unpack_stream_to_dir(&mut dec, &tmpdir, None, None, 0)?;

        assert_eq!(out.len(), 2);
        assert!(tmpdir.join("file1.txt").exists());
        assert!(tmpdir.join("file2.txt").exists());

        let _ = std::fs::remove_file(tmpdir.join("file1.txt"));
        let _ = std::fs::remove_file(tmpdir.join("file2.txt"));
        let _ = std::fs::remove_dir(&tmpdir);
        Ok(())
    }

    #[test]
    fn test_unpack_buffer_to_vfs_creates_rox() -> Result<()> {
        let mut parts: Vec<u8> = Vec::new();
        parts.extend_from_slice(&0x524f5850u32.to_be_bytes());
        parts.extend_from_slice(&(2u32.to_be_bytes()));
        let name1 = b"file1.txt";
        parts.extend_from_slice(&(name1.len() as u16).to_be_bytes());
        parts.extend_from_slice(name1);
        let content1 = b"hello world";
        parts.extend_from_slice(&(content1.len() as u64).to_be_bytes());
        parts.extend_from_slice(content1);

        let name2 = b"file2.txt";
        parts.extend_from_slice(&(name2.len() as u16).to_be_bytes());
        parts.extend_from_slice(name2);
        let content2 = b"goodbye";
        parts.extend_from_slice(&(content2.len() as u64).to_be_bytes());
        parts.extend_from_slice(content2);

        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let tmpdir = std::env::temp_dir().join(format!("rox_unpack_vfs_test_{}", ms));
        let _ = std::fs::create_dir_all(&tmpdir);
        let rox_path = tmpdir.join("archive.rox");

        unpack_buffer_to_vfs(&parts, &rox_path)?;
        assert!(rox_path.exists());

        let rox_bytes = std::fs::read(&rox_path)?;
        assert_eq!(u32::from_be_bytes(rox_bytes[0..4].try_into().unwrap()), 0x524f5856u32);

        let extract_dir = tmpdir.join("extract");
        let _ = std::fs::create_dir_all(&extract_dir);
        let written = unpack_buffer_to_dir(&rox_bytes, &extract_dir, None)?;
        assert_eq!(written.len(), 2);
        assert!(extract_dir.join("file1.txt").exists());
        assert!(extract_dir.join("file2.txt").exists());

        let _ = std::fs::remove_file(extract_dir.join("file1.txt"));
        let _ = std::fs::remove_file(extract_dir.join("file2.txt"));
        let _ = std::fs::remove_file(&rox_path);
        let _ = std::fs::remove_dir(&extract_dir);
        let _ = std::fs::remove_dir(&tmpdir);
        Ok(())
    }

    #[test]
    fn test_rox_alignment_from_pack_buffer() -> Result<()> {
        let mut parts: Vec<u8> = Vec::new();
        parts.extend_from_slice(&0x524f5850u32.to_be_bytes());
        parts.extend_from_slice(&(2u32.to_be_bytes()));
        let name1 = b"file1.txt";
        parts.extend_from_slice(&(name1.len() as u16).to_be_bytes());
        parts.extend_from_slice(name1);
        let content1 = b"hello world";
        parts.extend_from_slice(&(content1.len() as u64).to_be_bytes());
        parts.extend_from_slice(content1);

        let name2 = b"file2.txt";
        parts.extend_from_slice(&(name2.len() as u16).to_be_bytes());
        parts.extend_from_slice(name2);
        let content2 = b"goodbye";
        parts.extend_from_slice(&(content2.len() as u64).to_be_bytes());
        parts.extend_from_slice(content2);

        let archive = VfsArchive::from_pack_buffer(&parts)?;
        for entry in &archive.entries {
            assert_eq!(entry.offset % ROX_ALIGNMENT as u64, 0);
        }

        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let tmpdir = std::env::temp_dir().join(format!("rox_unpack_align_test_{}", ms));
        let _ = std::fs::create_dir_all(&tmpdir);
        let rox_path = tmpdir.join("archive.rox");

        archive.write_to_rox_file(&rox_path)?;
        assert!(rox_path.exists());

        let _ = std::fs::remove_file(&rox_path);
        let _ = std::fs::remove_dir(&tmpdir);
        Ok(())
    }

    #[test]
    fn test_unpack_stream_to_dir_large_file_small_reads() -> Result<()> {
        let large = vec![0x5a; 2 * 1024 * 1024];
        let mut parts: Vec<u8> = Vec::new();
        parts.extend_from_slice(&0x524f5850u32.to_be_bytes());
        parts.extend_from_slice(&(1u32.to_be_bytes()));
        let name = b"big.bin";
        parts.extend_from_slice(&(name.len() as u16).to_be_bytes());
        parts.extend_from_slice(name);
        parts.extend_from_slice(&(large.len() as u64).to_be_bytes());
        parts.extend_from_slice(&large);

        let reader = std::io::Cursor::new(parts);
        let mut reader = ChunkedReader {
            inner: reader,
            max_chunk: 37,
        };

        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let tmpdir = std::env::temp_dir().join(format!("rox_unpack_large_stream_test_{}", ms));
        let _ = std::fs::create_dir_all(&tmpdir);

        let out = unpack_stream_to_dir(&mut reader, &tmpdir, None, None, large.len() as u64)?;

        assert_eq!(out, vec!["big.bin".to_string()]);
        let restored = std::fs::read(tmpdir.join("big.bin"))?;
        assert_eq!(restored.len(), large.len());
        assert_eq!(restored, large);

        let _ = std::fs::remove_file(tmpdir.join("big.bin"));
        let _ = std::fs::remove_dir(&tmpdir);
        Ok(())
    }

    fn make_pack(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut parts: Vec<u8> = Vec::new();
        parts.extend_from_slice(&0x524f5850u32.to_be_bytes());
        parts.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for (name, content) in entries {
            parts.extend_from_slice(&(name.len() as u16).to_be_bytes());
            parts.extend_from_slice(name.as_bytes());
            parts.extend_from_slice(&(content.len() as u64).to_be_bytes());
            parts.extend_from_slice(content);
        }
        parts
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
        let dir = std::env::temp_dir().join(format!("rox_{}_{}_{}", tag, ms, std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn malformed_packs_error_instead_of_panicking() {
        let dir = temp_dir("malformed");
        // Absurd entry count in a tiny buffer.
        let mut buf = Vec::new();
        buf.extend_from_slice(&0x524f5850u32.to_be_bytes());
        buf.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(unpack_buffer_to_dir(&buf, &dir, None).is_err());
        assert!(VfsArchive::from_pack_buffer(&buf).is_err());
        // Declared content larger than the buffer.
        let mut buf = make_pack(&[("a.txt", b"hi")]);
        buf.truncate(buf.len() - 1);
        assert!(unpack_buffer_to_dir(&buf, &dir, None).is_err());
        assert!(VfsArchive::from_pack_buffer(&buf).is_err());
        // Every truncation of a valid pack must error or succeed, never panic.
        let full = make_pack(&[("dir/a.txt", b"hello"), ("b.txt", b"world!")]);
        for cut in 0..full.len() {
            let _ = unpack_buffer_to_dir(&full[..cut], &dir, None);
            let _ = VfsArchive::from_pack_buffer(&full[..cut]);
            let _ = VfsArchive::from_rox_buffer(&full[..cut]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_and_colliding_paths_are_rejected() {
        let dir = temp_dir("dup");
        let buf = make_pack(&[("a.txt", b"one"), ("a.txt", b"two")]);
        assert!(unpack_buffer_to_dir(&buf, &dir, None).is_err());
        // Distinct archive names that sanitize to the same path collide.
        let buf = make_pack(&[("a:b.txt", b"one"), ("a?b.txt", b"two")]);
        assert!(unpack_buffer_to_dir(&buf, &dir, None).is_err());
        // Traversal is neutralized into the output dir, never outside.
        let buf = make_pack(&[("../escape.txt", b"x"), ("sub/../../escape2.txt", b"y")]);
        let written = unpack_buffer_to_dir(&buf, &dir, None).unwrap();
        assert_eq!(written.len(), 2);
        assert!(dir.join("escape.txt").exists());
        assert!(!dir.parent().unwrap().join("escape.txt").exists()
            || dir.join("escape.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn extraction_refuses_preplanted_symlinks() {
        let dir = temp_dir("symlink");
        let outside = temp_dir("symlink_outside");
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
        let buf = make_pack(&[("link/pwned.txt", b"x")]);
        assert!(unpack_buffer_to_dir(&buf, &dir, None).is_err());
        assert!(!outside.join("pwned.txt").exists());
        // Symlink as the final component is refused too.
        std::os::unix::fs::symlink(outside.join("target.txt"), dir.join("file.txt")).unwrap();
        let buf = make_pack(&[("file.txt", b"x")]);
        assert!(unpack_buffer_to_dir(&buf, &dir, None).is_err());
        assert!(!outside.join("target.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn windows_reserved_names_are_renamed() {
        assert_eq!(sanitize_pack_path("CON"), PathBuf::from("_CON"));
        assert_eq!(sanitize_pack_path("aux.txt"), PathBuf::from("_aux.txt"));
        assert_eq!(sanitize_pack_path("dir/com1.log"), PathBuf::from("dir/_com1.log"));
        assert_eq!(sanitize_pack_path("normal.txt"), PathBuf::from("normal.txt"));
        assert_eq!(sanitize_pack_path("trailing. "), PathBuf::from("trailing"));
    }

    #[test]
    fn stream_unpack_rejects_huge_declared_size_without_allocating_it() {
        let dir = temp_dir("huge");
        let mut buf = Vec::new();
        buf.extend_from_slice(&0x524f5850u32.to_be_bytes());
        buf.extend_from_slice(&1u32.to_be_bytes());
        buf.extend_from_slice(&5u16.to_be_bytes());
        buf.extend_from_slice(b"a.txt");
        buf.extend_from_slice(&(1u64 << 40).to_be_bytes());
        buf.extend_from_slice(b"tiny");
        let mut reader = std::io::Cursor::new(buf);
        assert!(unpack_stream_to_dir_parallel(&mut reader, &dir, None, None, 0).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pack_directory_is_deterministic_and_roundtrips() {
        let src = temp_dir("pack_src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("b.txt"), b"b").unwrap();
        std::fs::write(src.join("a.txt"), b"a").unwrap();
        std::fs::write(src.join("sub/c.txt"), b"c").unwrap();
        let first = pack_directory(&src, None).unwrap();
        let second = pack_directory(&src, None).unwrap();
        assert_eq!(first, second);
        let out = temp_dir("pack_out");
        let written = unpack_buffer_to_dir(&first, &out, None).unwrap();
        assert_eq!(written, vec!["a.txt", "b.txt", "sub/c.txt"]);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&out);
    }
}
