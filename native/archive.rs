use std::io::Cursor;
use std::path::Path;
use rayon::prelude::*;
use tar::{Archive, Builder, Header};

pub struct TarPackResult {
    pub data: Vec<u8>,
    pub file_list: Vec<(String, u64)>,
}

pub fn tar_pack_directory_with_list(dir_path: &Path) -> Result<TarPackResult, String> {
    let base = dir_path;
    // Deterministic order and propagated errors: silently dropping an
    // unreadable file produces an archive that looks complete but is not.
    let mut dirs: Vec<String> = Vec::new();
    let mut files: Vec<(String, std::path::PathBuf, u32)> = Vec::new();
    let mut skipped_links = 0usize;
    for entry in walkdir::WalkDir::new(dir_path).follow_links(false) {
        let entry = entry.map_err(|e| format!("walk {:?}: {}", dir_path, e))?;
        if entry.file_type().is_symlink() {
            skipped_links += 1;
            continue;
        }
        let rel = entry.path().strip_prefix(base).unwrap_or(entry.path());
        if rel.as_os_str().is_empty() {
            continue;
        }
        let rel_str = rel.to_str()
            .ok_or_else(|| format!("non-UTF-8 path {:?}", entry.path()))?
            .replace('\\', "/");
        if entry.file_type().is_dir() {
            dirs.push(rel_str);
        } else if entry.file_type().is_file() {
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                let perms = entry.metadata()
                    .map_err(|e| format!("stat {:?}: {}", entry.path(), e))?
                    .permissions().mode();
                if perms & 0o111 != 0 { 0o755 } else { 0o644 }
            };
            #[cfg(not(unix))]
            let mode = 0o644;
            files.push((rel_str, entry.into_path(), mode));
        }
    }
    if skipped_links > 0 {
        eprintln!(
            "roxify: warning: skipped {} symlink(s) under {:?} (not stored in archive)",
            skipped_links, dir_path
        );
    }
    dirs.sort();
    files.sort_by(|a, b| a.0.cmp(&b.0));

    // Read in parallel, keep sorted order for a reproducible archive.
    let file_data: Vec<(String, Vec<u8>, u32)> = files
        .par_iter()
        .map(|(rel_str, full, mode)| {
            std::fs::read(full)
                .map(|data| (rel_str.clone(), data, *mode))
                .map_err(|e| format!("read {:?}: {}", full, e))
        })
        .collect::<Result<Vec<_>, String>>()?;

    let file_list: Vec<(String, u64)> = file_data.iter()
        .map(|(name, data, _)| (name.clone(), data.len() as u64))
        .collect();

    let total_estimate: usize = file_data.iter()
        .try_fold(1024usize, |acc, (n, d, _)| {
            acc.checked_add(1024 + d.len() + n.len())
        })
        .ok_or_else(|| "directory too large to pack in memory".to_string())?;
    let mut buf = Vec::with_capacity(total_estimate);
    {
        let mut builder = Builder::new(&mut buf);
        // Directory entries preserve empty directories (standard tar).
        for dir in &dirs {
            let mut header = Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o755);
            header.set_entry_type(tar::EntryType::Directory);
            header.set_cksum();
            builder.append_data(&mut header, format!("{}/", dir), &[][..])
                .map_err(|e| format!("tar append dir {}: {}", dir, e))?;
        }
        for (rel_str, data, mode) in &file_data {
            let mut header = Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(*mode);
            header.set_cksum();
            builder.append_data(&mut header, rel_str, &data[..])
                .map_err(|e| format!("tar append {}: {}", rel_str, e))?;
        }
        builder.finish().map_err(|e| format!("tar finish: {}", e))?;
    }
    Ok(TarPackResult { data: buf, file_list })
}

pub fn tar_pack_directory(dir_path: &Path) -> Result<Vec<u8>, String> {
    tar_pack_directory_with_list(dir_path).map(|r| r.data)
}

pub fn tar_file_list_fast(tar_data: &[u8]) -> Vec<(String, u64)> {
    let mut list = Vec::new();
    let mut pos = 0usize;
    while let Some(header) = tar_data.get(pos..pos.saturating_add(512)) {
        if header.len() < 512 || header.iter().all(|&b| b == 0) {
            break;
        }
        let name_end = header[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = String::from_utf8_lossy(&header[..name_end]).to_string();
        // ustar prefix field (bytes 345..500) holds long path prefixes.
        let prefix_end = header[345..500].iter().position(|&b| b == 0).unwrap_or(155);
        let prefix = String::from_utf8_lossy(&header[345..345 + prefix_end]).to_string();
        let full_name = if prefix.is_empty() { name } else { format!("{}/{}", prefix, name) };
        let size_str = String::from_utf8_lossy(&header[124..136]);
        let size = u64::from_str_radix(size_str.trim().trim_matches('\0'), 8).unwrap_or(0);
        // File list semantics: skip directory entries (typeflag '5').
        if !full_name.is_empty() && header[156] != b'5' {
            list.push((full_name, size));
        }
        let data_blocks = size.div_ceil(512);
        let advance = 512u64.saturating_add(data_blocks.saturating_mul(512));
        match usize::try_from(advance).ok().and_then(|a| pos.checked_add(a)) {
            Some(next) if next > pos => pos = next,
            _ => break,
        }
    }
    list
}

/// Extract a tar archive with hard bounds. Entries are streamed to disk
/// (never all held in RAM), only regular files and directories are accepted
/// (symlinks, hardlinks, devices and fifos are rejected), traversal outside
/// `output_dir` is rejected rather than silently remapped, duplicate paths
/// are rejected, and write errors propagate instead of being dropped.
pub fn tar_unpack(tar_data: &[u8], output_dir: &Path) -> Result<Vec<String>, String> {
    tar_unpack_with_limits(tar_data, output_dir, TarLimits::from_env())
}

#[derive(Clone, Copy)]
pub struct TarLimits {
    pub max_entries: usize,
    pub max_total_bytes: u64,
    pub max_file_bytes: u64,
}

impl TarLimits {
    pub fn from_env() -> Self {
        fn env_u64(name: &str, default: u64) -> u64 {
            std::env::var(name).ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(default)
        }
        Self {
            max_entries: env_u64("ROX_MAX_ENTRIES", 10_000_000) as usize,
            max_total_bytes: env_u64("ROX_MAX_EXTRACT_MB", 64 * 1024) * 1024 * 1024,
            max_file_bytes: env_u64("ROX_MAX_FILE_MB", 64 * 1024) * 1024 * 1024,
        }
    }
}

pub fn tar_unpack_with_limits(
    tar_data: &[u8],
    output_dir: &Path,
    limits: TarLimits,
) -> Result<Vec<String>, String> {
    use std::io::{Read, Write};
    let mut archive = Archive::new(Cursor::new(tar_data));
    let mut written = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut total_bytes: u64 = 0;
    let mut count = 0usize;

    let entries = archive.entries().map_err(|e| format!("tar entries: {}", e))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("tar entry: {}", e))?;
        count += 1;
        if count > limits.max_entries {
            return Err(format!("tar entry count exceeds limit {}", limits.max_entries));
        }
        let entry_type = entry.header().entry_type();
        let path = entry.path().map_err(|e| format!("tar entry path: {}", e))?.to_path_buf();

        // Reject absolute paths and parent traversal explicitly; allow "./".
        let mut safe = std::path::PathBuf::new();
        for comp in path.components() {
            match comp {
                std::path::Component::Normal(osstr) => safe.push(osstr),
                std::path::Component::CurDir => {}
                _ => return Err(format!("unsafe tar path {:?}", path)),
            }
        }
        if safe.as_os_str().is_empty() {
            continue;
        }

        if entry_type.is_dir() {
            crate::packer::ensure_safe_dest(output_dir, &safe.join(".keep"))
                .map_err(|e| e.to_string())?;
            // ensure_safe_dest created parents; create the dir itself.
            let dest = output_dir.join(&safe);
            std::fs::create_dir_all(&dest)
                .map_err(|e| format!("mkdir {:?}: {}", dest, e))?;
            continue;
        }
        if !entry_type.is_file() {
            return Err(format!(
                "unsupported tar entry type {:?} for {:?} (only files/directories)",
                entry_type, path
            ));
        }
        let size = entry.size();
        if size > limits.max_file_bytes {
            return Err(format!(
                "tar entry {:?} is {} bytes, exceeding per-file limit {}",
                path, size, limits.max_file_bytes
            ));
        }
        total_bytes = total_bytes.checked_add(size)
            .ok_or_else(|| "tar total size overflow".to_string())?;
        if total_bytes > limits.max_total_bytes {
            return Err(format!(
                "tar total size exceeds limit {} bytes (ROX_MAX_EXTRACT_MB)",
                limits.max_total_bytes
            ));
        }
        if !seen.insert(safe.clone()) {
            return Err(format!("duplicate tar path {:?}", safe));
        }
        let dest = crate::packer::ensure_safe_dest(output_dir, &safe)
            .map_err(|e| e.to_string())?;
        let file = std::fs::File::create(&dest)
            .map_err(|e| format!("create {:?}: {}", dest, e))?;
        let mut writer = std::io::BufWriter::new(file);
        let copied = std::io::copy(&mut entry.by_ref().take(size), &mut writer)
            .map_err(|e| format!("tar read {:?}: {}", safe, e))?;
        if copied != size {
            return Err(format!("truncated tar entry {:?}", safe));
        }
        writer.flush().map_err(|e| format!("write {:?}: {}", dest, e))?;
        // Preserve the executable bit only; never apply setuid/sticky modes.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(mode) = entry.header().mode() {
                if mode & 0o111 != 0 {
                    let _ = std::fs::set_permissions(
                        &dest,
                        std::fs::Permissions::from_mode(0o755),
                    );
                }
            }
        }
        written.push(safe.to_string_lossy().to_string());
    }
    Ok(written)
}

pub fn is_tar(data: &[u8]) -> bool {
    if data.len() < 263 {
        return false;
    }
    &data[257..262] == b"ustar"
}

pub fn tar_file_list(tar_data: &[u8]) -> Result<Vec<(String, u64)>, String> {
    let mut archive = Archive::new(Cursor::new(tar_data));
    let mut list = Vec::new();
    let entries = archive.entries().map_err(|e| format!("tar entries: {}", e))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("tar entry: {}", e))?;
        if entry.header().entry_type().is_dir() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| format!("tar path: {}", e))?
            .to_string_lossy()
            .to_string();
        let size = entry.size();
        list.push((path, size));
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_tar_roundtrip() {
        let tmp = std::env::temp_dir().join("rox_tar_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("sub")).unwrap();
        fs::write(tmp.join("hello.txt"), b"Hello TAR").unwrap();
        fs::write(tmp.join("sub/nested.txt"), b"Nested!").unwrap();

        let tar_data = tar_pack_directory(&tmp).unwrap();
        assert!(is_tar(&tar_data));

        let list = tar_file_list(&tar_data).unwrap();
        assert_eq!(list.len(), 2);

        let out = std::env::temp_dir().join("rox_tar_test_out");
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).unwrap();

        let written = tar_unpack(&tar_data, &out).unwrap();
        assert_eq!(written.len(), 2);
        assert_eq!(fs::read_to_string(out.join("hello.txt")).unwrap(), "Hello TAR");
        assert_eq!(fs::read_to_string(out.join("sub/nested.txt")).unwrap(), "Nested!");

        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn test_tar_zstd_roundtrip() {
        use std::io::Write;

        let tmp = std::env::temp_dir().join("rox_tar_zstd_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("a/b")).unwrap();
        fs::write(tmp.join("root.txt"), b"root file content").unwrap();
        fs::write(tmp.join("a/mid.txt"), b"mid level").unwrap();
        fs::write(tmp.join("a/b/deep.txt"), b"deep nested file").unwrap();

        let tar_data = tar_pack_directory(&tmp).unwrap();
        assert!(is_tar(&tar_data));

        let mut encoder = zstd::stream::Encoder::new(Vec::new(), 3).unwrap();
        encoder.write_all(&tar_data).unwrap();
        let compressed = encoder.finish().unwrap();

        let decompressed = crate::core::zstd_decompress_bytes(&compressed, None).unwrap();
        assert!(is_tar(&decompressed));

        let out = std::env::temp_dir().join("rox_tar_zstd_test_out");
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).unwrap();

        let written = tar_unpack(&decompressed, &out).unwrap();
        assert_eq!(written.len(), 3);
        assert_eq!(fs::read_to_string(out.join("root.txt")).unwrap(), "root file content");
        assert_eq!(fs::read_to_string(out.join("a/mid.txt")).unwrap(), "mid level");
        assert_eq!(fs::read_to_string(out.join("a/b/deep.txt")).unwrap(), "deep nested file");

        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(&out);
    }

    fn build_tar(entries: &[(&str, &[u8], tar::EntryType)]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut builder = Builder::new(&mut buf);
            for (name, data, kind) in entries {
                let mut header = Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_entry_type(*kind);
                if *kind == tar::EntryType::Symlink {
                    header.set_link_name("/etc/passwd").unwrap();
                }
                header.set_cksum();
                builder.append_data(&mut header, name, &data[..]).unwrap();
            }
            builder.finish().unwrap();
        }
        buf
    }

    #[test]
    fn tar_unpack_rejects_traversal_symlinks_and_duplicates() {
        let out = std::env::temp_dir().join(format!("rox_tar_hard_{}", std::process::id()));
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).unwrap();
        let limits = TarLimits { max_entries: 100, max_total_bytes: 1 << 20, max_file_bytes: 1 << 20 };

        // The tar builder refuses ".." names, so patch one in by hand
        // (name field + header checksum) like a crafted archive would.
        let mut evil = build_tar(&[("aa/escape.txt", b"x", tar::EntryType::Regular)]);
        evil[0..13].copy_from_slice(b"../escape.txt");
        for b in &mut evil[148..156] { *b = b' '; }
        let cksum: u32 = evil[..512].iter().map(|&b| b as u32).sum();
        evil[148..156].copy_from_slice(format!("{:06o}\0 ", cksum).as_bytes());
        assert!(tar_unpack_with_limits(&evil, &out, limits).is_err());
        assert!(!out.parent().unwrap().join("escape.txt").exists());

        let link = build_tar(&[("link", b"", tar::EntryType::Symlink)]);
        assert!(tar_unpack_with_limits(&link, &out, limits).is_err());

        let dup = build_tar(&[
            ("a.txt", b"one", tar::EntryType::Regular),
            ("a.txt", b"two", tar::EntryType::Regular),
        ]);
        assert!(tar_unpack_with_limits(&dup, &out, limits).is_err());
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn tar_unpack_enforces_size_limits() {
        let out = std::env::temp_dir().join(format!("rox_tar_lim_{}", std::process::id()));
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).unwrap();
        let data = vec![7u8; 4096];
        let tar_data = build_tar(&[("big.bin", &data, tar::EntryType::Regular)]);
        let limits = TarLimits { max_entries: 100, max_total_bytes: 1024, max_file_bytes: 1 << 20 };
        assert!(tar_unpack_with_limits(&tar_data, &out, limits).is_err());
        let limits = TarLimits { max_entries: 100, max_total_bytes: 1 << 20, max_file_bytes: 1024 };
        assert!(tar_unpack_with_limits(&tar_data, &out, limits).is_err());
        let limits = TarLimits { max_entries: 0, max_total_bytes: 1 << 20, max_file_bytes: 1 << 20 };
        assert!(tar_unpack_with_limits(&tar_data, &out, limits).is_err());
        let _ = fs::remove_dir_all(&out);
    }

    #[test]
    fn tar_pack_preserves_empty_dirs_and_is_deterministic() {
        let tmp = std::env::temp_dir().join(format!("rox_tar_dirs_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("empty/nested")).unwrap();
        fs::write(tmp.join("file.txt"), b"data").unwrap();
        let first = tar_pack_directory(&tmp).unwrap();
        let second = tar_pack_directory(&tmp).unwrap();
        assert_eq!(first, second);
        let out = std::env::temp_dir().join(format!("rox_tar_dirs_out_{}", std::process::id()));
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).unwrap();
        let written = tar_unpack(&first, &out).unwrap();
        assert_eq!(written, vec!["file.txt"]);
        assert!(out.join("empty/nested").is_dir());
        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(&out);
    }
}
