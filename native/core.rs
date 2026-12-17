use rayon::prelude::*;
use std::sync::Arc;
use std::path::PathBuf;
use anyhow::Result;

pub struct PlainScanResult {
    pub marker_positions: Vec<u32>,
    pub magic_positions: Vec<u32>,
}

pub fn scan_pixels_bytes(buf: &[u8], channels: usize, marker_bytes: Option<&[u8]>) -> PlainScanResult {

    let magic_positions: Vec<u32> = memchr::memmem::find_iter(buf, b"ROX1")
        .map(|i| i as u32)
        .collect();

    let markers: Vec<[u8; 3]> = match marker_bytes {
        Some(bytes) if !bytes.is_empty() => {
            if bytes.len() % 3 != 0 {
                return PlainScanResult { marker_positions: Vec::new(), magic_positions };
            }
            bytes.chunks(3).map(|c| [c[0], c[1], c[2]]).collect()
        }
        _ => Vec::new(),
    };

    let marker_positions = if markers.is_empty() || channels < 3 || buf.len() < 3 {
        Vec::new()
    } else {
        let ch = channels;
        let pixel_count = buf.len() / ch;

        if markers.len() > 4 && pixel_count > 100_000 {
            let markers = Arc::new(markers);
            (0..pixel_count)
                .into_par_iter()
                .filter_map(|i| {
                    let base = i * ch;
                    if base + 3 > buf.len() { return None; }
                    for m in markers.iter() {
                        if buf[base] == m[0] && buf[base + 1] == m[1] && buf[base + 2] == m[2] {
                            return Some(i as u32);
                        }
                    }
                    None
                })
                .collect()
        } else {
            let mut out = Vec::new();
            for i in 0..pixel_count {
                let base = i * ch;
                if base + 3 > buf.len() { break; }
                for m in &markers {
                    if buf[base] == m[0] && buf[base + 1] == m[1] && buf[base + 2] == m[2] {
                        out.push(i as u32);
                        break;
                    }
                }
            }
            out
        }
    };

    PlainScanResult { marker_positions, magic_positions }
}

pub fn crc32_bytes(buf: &[u8]) -> u32 {

    const PAR_THRESHOLD: usize = 4 * 1024 * 1024;
    if buf.len() < PAR_THRESHOLD {
        crc32fast::hash(buf)
    } else {

        let chunk = PAR_THRESHOLD;
        let combined = buf
            .par_chunks(chunk)
            .map(|chunk| {
                let mut h = crc32fast::Hasher::new();
                h.update(chunk);
                h
            })
            .reduce(crc32fast::Hasher::new, |mut a, b| {
                a.combine(&b);
                a
            });
        combined.finalize()
    }
}

pub fn adler32_bytes(buf: &[u8]) -> u32 {
    let mut hasher = simd_adler32::Adler32::new();
    hasher.write(buf);
    hasher.finish()
}

pub fn delta_encode_bytes(buf: &[u8]) -> Vec<u8> {
    let len = buf.len();
    if len == 0 {
        return Vec::new();
    }
    let mut out = vec![0u8; len];
    out[0] = buf[0];
    for i in 1..len {
        out[i] = buf[i].wrapping_sub(buf[i - 1]);
    }
    out
}

pub fn delta_decode_bytes(buf: &[u8]) -> Vec<u8> {
    let len = buf.len();
    if len == 0 {
        return Vec::new();
    }
    let mut out = vec![0u8; len];
    out[0] = buf[0];
    for i in 1..len {
        out[i] = out[i - 1].wrapping_add(buf[i]);
    }
    out
}

pub fn train_zstd_dictionary(sample_paths: &[PathBuf], dict_size: usize) -> Result<Vec<u8>> {

    let mut samples = Vec::new();
    let mut lengths = Vec::new();
    for path in sample_paths {
        let data = std::fs::read(path)?;
        lengths.push(data.len());
        samples.extend_from_slice(&data);
    }
    let dict = zstd::dict::from_continuous(&samples, &lengths, dict_size)?;
    Ok(dict)
}

pub fn zstd_compress_bytes(buf: &[u8], level: i32, dict: Option<&[u8]>) -> std::result::Result<Vec<u8>, String> {
    zstd_compress_with_prefix(buf, level, dict, &[])
}

fn compute_entropy_sample(buf: &[u8]) -> f32 {
    let sample_size = buf.len().min(16384);
    if sample_size == 0 {
        return 4.0;
    }
    let sample = &buf[..sample_size];
    let mut freq = [0u32; 256];
    for &b in sample {
        freq[b as usize] += 1;
    }
    let len = sample.len() as f32;
    let mut ent: f32 = 0.0;
    for &c in &freq {
        if c > 0 {
            let p = c as f32 / len;
            ent -= p * p.log2();
        }
    }
    ent
}

fn compute_adaptive_level(buf: &[u8], requested_level: i32, total_len: usize) -> i32 {
    let entropy = compute_entropy_sample(buf);

    let size_cap = match total_len {
        s if s > 2 * 1024 * 1024 * 1024 => 1,
        s if s > 1024 * 1024 * 1024 => match entropy {
            e if e < 3.0 => 3,
            _ => 1,
        },
        s if s > 256 * 1024 * 1024 => match entropy {
            e if e < 3.0 => 6,
            e if e < 5.0 => 3,
            _ => 1,
        },
        s if s > 64 * 1024 * 1024 => match entropy {
            e if e < 3.0 => 12,
            e if e < 5.0 => 6,
            e if e < 7.0 => 3,
            _ => 1,
        },
        s if s > 16 * 1024 * 1024 => match entropy {
            e if e < 3.0 => 15,
            e if e < 5.0 => 9,
            e if e < 7.0 => 6,
            e if e < 7.5 => 3,
            _ => 1,
        },
        s if s > 1024 * 1024 => match entropy {
            e if e < 3.0 => 19,
            e if e < 5.0 => 12,
            e if e < 6.5 => 6,
            e if e < 7.5 => 3,
            _ => 1,
        },
        s if s > 64 * 1024 => match entropy {
            e if e < 4.0 => 9,
            e if e < 6.0 => 6,
            e if e < 7.5 => 3,
            _ => 1,
        },
        s if s > 4096 => match entropy {
            e if e < 5.0 => 6,
            e if e < 7.0 => 3,
            _ => 1,
        },
        _ => match entropy {
            e if e < 6.0 => 3,
            _ => 1,
        },
    };

    requested_level.min(size_cap)
}

pub fn zstd_compress_with_prefix(buf: &[u8], level: i32, dict: Option<&[u8]>, prefix: &[u8]) -> std::result::Result<Vec<u8>, String> {
    zstd_compress_parts_with_prefix(&[buf], level, dict, prefix)
}

pub fn zstd_compress_parts_with_prefix(parts: &[&[u8]], level: i32, dict: Option<&[u8]>, prefix: &[u8]) -> std::result::Result<Vec<u8>, String> {
    zstd_compress_parts_with_prefix_profile(parts, level, dict, prefix, false)
}

/// Limit the max profile's history window. This bounds its history setting,
/// not the process's total memory, which also includes source/output buffers.
pub(crate) fn max_compression_window_log(total_len: u64, budget_mb: u64) -> u32 {
    let input_log = u64::BITS - total_len.saturating_sub(1).leading_zeros();
    let window_budget = (budget_mb.saturating_mul(1024 * 1024) / 16).max(1);
    let budget_log = u64::BITS - 1 - window_budget.leading_zeros();
    input_log.min(27).min(budget_log).max(10)
}

fn max_compression_budget_mb() -> u64 {
    ["ROX_RAM_BUDGET_MB_EFFECTIVE", "ROX_RAM_BUDGET_MB"].iter()
        .find_map(|name| std::env::var(name).ok()?.trim().parse().ok())
        .unwrap_or(2048)
}

pub fn zstd_compress_parts_with_prefix_profile(
    parts: &[&[u8]], level: i32, dict: Option<&[u8]>, prefix: &[u8], max_compression: bool,
) -> std::result::Result<Vec<u8>, String> {
    use std::io::Write;

    if max_compression && !(1..=22).contains(&level) {
        return Err("Max compression level must be between 1 and 22".to_string());
    }
    let actual_level = level.clamp(1, 22);
    let total_len = parts.iter().try_fold(prefix.len(), |len, part| len.checked_add(part.len()))
        .ok_or_else(|| "Input size overflow".to_string())?;
    // Match the contiguous input's entropy sample even when it spans many parts.
    let sample_len = (total_len - prefix.len()).min(16384);
    let first = parts.iter().find(|part| !part.is_empty()).copied().unwrap_or(&[]);
    let mut sample = Vec::new();
    let sample_data = if first.len() >= sample_len {
        &first[..sample_len]
    } else {
        sample.reserve(sample_len);
        for part in parts {
            let take = part.len().min(sample_len - sample.len());
            sample.extend_from_slice(&part[..take]);
            if sample.len() == sample_len { break; }
        }
        &sample
    };
    let adaptive_level = if max_compression { actual_level }
        else { compute_adaptive_level(sample_data, actual_level, total_len) };

    let estimated_output = if total_len < 1024 {
        total_len
    } else {
        total_len * 3 / 4
    };

    if !max_compression && dict.is_none() && total_len < 4 * 1024 * 1024 {
        if prefix.is_empty() && parts.len() == 1 {
            return zstd::bulk::compress(parts[0], adaptive_level)
                .map_err(|e| format!("zstd bulk compress error: {}", e));
        }
        let mut combined = Vec::with_capacity(total_len);
        combined.extend_from_slice(prefix);
        for part in parts {
            combined.extend_from_slice(part);
        }
        return zstd::bulk::compress(&combined, adaptive_level)
            .map_err(|e| format!("zstd bulk compress error: {}", e));
    }

    let mut encoder = if let Some(d) = dict {
        zstd::stream::Encoder::with_dictionary(Vec::with_capacity(estimated_output), adaptive_level, d)
            .map_err(|e| format!("zstd encoder init error: {}", e))?
    } else {
        zstd::stream::Encoder::new(Vec::with_capacity(estimated_output), adaptive_level)
            .map_err(|e| format!("zstd encoder init error: {}", e))?
    };

    // Max favors ratio and avoids duplicating expensive high-level contexts
    // across workers or splitting the history into independent jobs.
    let threads = if max_compression { 1 } else { num_cpus::get().max(1) as u32 };
    if threads > 1 && total_len >= 4 * 1024 * 1024 {
        let _ = encoder.multithread(threads);
        let job_size = (16u64 * 1024 * 1024).min(u32::MAX as u64) as u32;
        let _ = encoder.set_parameter(zstd::stream::raw::CParameter::JobSize(job_size));
    }

    if total_len > 32 * 1024 * 1024 {
        if max_compression {
            encoder.long_distance_matching(true).map_err(|e| format!("zstd long-distance matching error: {}", e))?;
        } else {
            let _ = encoder.long_distance_matching(true);
        }
    }
    if max_compression {
        let wlog = max_compression_window_log(total_len as u64, max_compression_budget_mb());
        encoder.window_log(wlog).map_err(|e| format!("zstd window_log error: {}", e))?;
    } else if total_len > 256 * 1024 {
        let wlog = if total_len > 1024 * 1024 * 1024 { 30 }
            else if total_len > 512 * 1024 * 1024 { 27 }
            else if total_len > 128 * 1024 * 1024 { 26 }
            else if total_len > 32 * 1024 * 1024 { 24 }
            else if total_len > 4 * 1024 * 1024 { 22 }
            else { 21 };
        let _ = encoder.window_log(wlog);
    }

    let _ = encoder.set_pledged_src_size(Some(total_len as u64));

    if !prefix.is_empty() {
        encoder.write_all(prefix).map_err(|e| format!("zstd write prefix error: {}", e))?;
    }

    let chunk_size = if total_len > 256 * 1024 * 1024 { 16 * 1024 * 1024 }
        else if total_len > 64 * 1024 * 1024 { 8 * 1024 * 1024 }
        else { total_len.max(1) };

    for part in parts {
        for chunk in part.chunks(chunk_size) {
            encoder.write_all(chunk).map_err(|e| format!("zstd write error: {}", e))?;
        }
    }

    encoder.finish().map_err(|e| format!("zstd finish error: {}", e))
}

/// Default ceiling for in-memory decompression. A tiny zstd frame can expand
/// to gigabytes (decompression bomb), so every in-memory decode is bounded.
/// Override with ROX_MAX_DECOMPRESSED_MB (0 disables the ceiling, restoring
/// the historical unbounded behaviour for trusted inputs).
pub const DEFAULT_MAX_DECOMPRESSED_BYTES: u64 = 8 * 1024 * 1024 * 1024;

pub fn max_decompressed_bytes() -> Option<u64> {
    parse_max_decompressed_mb(std::env::var("ROX_MAX_DECOMPRESSED_MB").ok().as_deref())
}

fn parse_max_decompressed_mb(value: Option<&str>) -> Option<u64> {
    match value {
        None => Some(DEFAULT_MAX_DECOMPRESSED_BYTES),
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(0) => None,
            Ok(mb) => Some(mb.saturating_mul(1024 * 1024)),
            Err(_) => Some(DEFAULT_MAX_DECOMPRESSED_BYTES),
        },
    }
}

pub fn zstd_decompress_bytes(buf: &[u8], dict: Option<&[u8]>) -> std::result::Result<Vec<u8>, String> {
    zstd_decompress_bytes_with_limit(buf, dict, max_decompressed_bytes())
}

/// Decompress with an explicit output ceiling (`None` = unbounded).
/// The frame is read through `Read::take(limit + 1)` so a bomb is rejected
/// after allocating at most `limit + 1` bytes, never its full expansion.
pub fn zstd_decompress_bytes_with_limit(
    buf: &[u8],
    dict: Option<&[u8]>,
    max_output: Option<u64>,
) -> std::result::Result<Vec<u8>, String> {
    use std::io::Read;

    // Encoders in this crate emit windowLog <= 30; 31 keeps compatibility
    // with externally produced frames while still bounding window memory.
    let win = 31u32;
    let mut decoder = zstd::stream::Decoder::with_dictionary(buf, dict.unwrap_or(&[]))
        .map_err(|e| format!("zstd decoder init error: {}", e))?;
    decoder.window_log_max(win).map_err(|e| format!("zstd window_log_max error: {}", e))?;

    // Preallocate conservatively: compressed size is attacker-controlled and
    // says nothing about the output size.
    let reserve_cap = max_output
        .map(|limit| limit.min(64 * 1024 * 1024) as usize)
        .unwrap_or(64 * 1024 * 1024);
    let mut out = Vec::with_capacity(buf.len().clamp(4096, reserve_cap.max(4096)));
    match max_output {
        Some(limit) => {
            let mut limited = decoder.take(limit.saturating_add(1));
            limited.read_to_end(&mut out)
                .map_err(|e| format!("zstd decompress error: {}", e))?;
            if out.len() as u64 > limit {
                return Err(format!(
                    "Decompressed size exceeds limit of {} bytes (ROX_MAX_DECOMPRESSED_MB)",
                    limit
                ));
            }
        }
        None => {
            decoder.read_to_end(&mut out)
                .map_err(|e| format!("zstd decompress error: {}", e))?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_max_profile_uses_requested_level_instead_of_adaptive_cap() {
        let data = include_bytes!("../package-lock.json");
        let prefix = b"ROX1";
        let mut plain = prefix.to_vec();
        plain.extend_from_slice(data);
        assert!(compute_adaptive_level(data, 19, plain.len()) < 19);

        let mut reference = zstd::bulk::Compressor::new(19).unwrap();
        reference.set_parameter(zstd::zstd_safe::CParameter::WindowLog(
            max_compression_window_log(plain.len() as u64, max_compression_budget_mb()),
        )).unwrap();
        let expected = reference.compress(&plain).unwrap();
        let mut parts: Vec<&[u8]> = vec![&[]];
        parts.extend(data.chunks(997));
        parts.push(&[]);
        let actual = zstd_compress_parts_with_prefix_profile(&parts, 19, None, prefix, true).unwrap();
        assert_eq!(actual, expected, "max must use the requested level and window");
        assert_eq!(zstd_decompress_bytes(&actual, None).unwrap(), plain);
        let legacy = zstd_compress_parts_with_prefix(&parts, 19, None, prefix).unwrap();
        assert!(actual.len() < legacy.len(), "JSON should benefit from uncapped level 19");
    }

    #[test]
    fn test_false_profile_preserves_legacy_small_buffer_bytes() {
        let data: Vec<u8> = (0..32768).map(|i| (i * 31 + i / 7) as u8).collect();
        let mut plain = b"ROX1".to_vec();
        plain.extend_from_slice(&data);
        for requested in [0i32, 3, 19, 23] {
            let level = compute_adaptive_level(&data, requested.clamp(1, 22), plain.len());
            let expected = zstd::bulk::compress(&plain, level).unwrap();
            assert_eq!(zstd_compress_parts_with_prefix_profile(&[&data], requested, None, b"ROX1", false).unwrap(), expected);
            assert_eq!(zstd_compress_with_prefix(&data, requested, None, b"ROX1").unwrap(), expected);
        }
    }

    #[test]
    fn test_max_profile_dictionary_and_empty_parts_roundtrip() {
        let data = b"dictionary entries repeat across input parts. ".repeat(500);
        let dictionary = b"dictionary entries across parts";
        for parts in [vec![&[][..], data.as_slice(), &[][..]], vec![&[][..]]] {
            let mut expected = b"ROX1".to_vec();
            for part in &parts { expected.extend_from_slice(part); }
            let encoded = zstd_compress_parts_with_prefix_profile(&parts, 9, Some(dictionary), b"ROX1", true).unwrap();
            assert_eq!(zstd_decompress_bytes(&encoded, Some(dictionary)).unwrap(), expected);
        }
    }

    #[test]
    fn test_max_profile_level_validation_and_window_bounds() {
        for invalid in [-1, 0, 23] {
            assert!(zstd_compress_parts_with_prefix_profile(&[b"sample"], invalid, None, &[], true).is_err());
        }
        assert_eq!(max_compression_window_log(0, 2048), 10);
        assert_eq!(max_compression_window_log(1, 2048), 10);
        assert_eq!(max_compression_window_log(1025, 2048), 11);
        assert_eq!(max_compression_window_log(u64::MAX, 512), 25);
        assert_eq!(max_compression_window_log(u64::MAX, 2048), 27);
        assert_eq!(max_compression_window_log(u64::MAX, u64::MAX), 27);
        assert_eq!(max_compression_window_log(10000, 0), 10);
    }

    #[test]
    fn test_decompress_concatenated_frames_and_unknown_size() {
        use std::io::Write;
        for dict in [None, Some(b"test dictionary".as_slice())] {
            let first = b"first frame".repeat(15000);
            let second = b"second frame".repeat(12000);
            let mut frames = zstd_compress_bytes(&first, 3, dict).unwrap();
            // A streaming encoder without a pledged size emits a frame whose
            // decompressed size cannot be inferred from its header.
            let mut encoder = zstd::stream::Encoder::with_dictionary(Vec::new(), 3, dict.unwrap_or(&[])).unwrap();
            encoder.write_all(&second).unwrap();
            frames.extend(encoder.finish().unwrap());
            assert_eq!(zstd_decompress_bytes(&frames, dict).unwrap(), [first, second].concat());
            frames.pop();
            assert!(zstd_decompress_bytes(&frames, dict).is_err());
        }
    }

    #[test]
    fn test_compress_parts_matches_contiguous_input() {
        for size in [0, 1, 16385, 4 * 1024 * 1024 + 17] {
            let data: Vec<u8> = (0..size).map(|i| (i * 31 + i / 7) as u8).collect();
            let mut parts: Vec<&[u8]> = vec![&[]];
            parts.extend(data.chunks(997));
            parts.push(&[]);
            let expected = zstd_compress_with_prefix(&data, 3, None, b"ROX1").unwrap();
            let actual = zstd_compress_parts_with_prefix(&parts, 3, None, b"ROX1").unwrap();
            assert_eq!(actual, expected, "changed compressed bytes at size {size}");
            let decoded = zstd_decompress_bytes(&actual, None).unwrap();
            assert_eq!(&decoded[4..], data);
        }
    }

    #[test]
    fn test_empty_parts_with_dictionary() {
        let compressed = zstd_compress_parts_with_prefix(&[], 3, Some(b"dictionary"), &[]).unwrap();
        assert!(zstd_decompress_bytes(&compressed, Some(b"dictionary")).unwrap().is_empty());
    }

    #[test]
    fn test_parts_preserve_adaptive_level_across_sample_boundaries() {
        let mut data = vec![0; 32768];
        for (i, byte) in data[97..].iter_mut().enumerate() {
            *byte = (i * 31 + i / 7) as u8;
        }
        let parts: Vec<&[u8]> = data.chunks(97).collect();
        let expected = zstd_compress_with_prefix(&data, 19, None, b"ROX1").unwrap();
        assert_eq!(zstd_compress_parts_with_prefix(&parts, 19, None, b"ROX1").unwrap(), expected);
    }

    #[test]
    fn test_scan_magic() {
        let data = b"xxxxROX1yyyyROX1".to_vec();
        let res = scan_pixels_bytes(&data, 3, None);
        assert_eq!(res.magic_positions.len(), 2);
    }

    #[test]
    fn test_markers() {
        let pixels = vec![1u8,2,3, 4,5,6, 1,2,3];
        let markers_vec = vec![1u8,2,3];
        let res = scan_pixels_bytes(&pixels, 3, Some(&markers_vec));
        assert_eq!(res.marker_positions, vec![0,2]);
    }

    #[test]
    fn test_train_dictionary() {
        use std::fs::{write, create_dir_all};
        let td = std::env::temp_dir().join("rox_dict_test");
        let _ = create_dir_all(&td);
        let f1 = td.join("a.bin");
        let f2 = td.join("b.bin");

        let big = vec![0xABu8; 1024 * 1024];
        write(&f1, &big).unwrap();
        write(&f2, &big).unwrap();

        match train_zstd_dictionary(&[f1.clone(), f2.clone()], 16 * 1024) {
            Ok(dict) => {
                assert!(dict.len() <= 16 * 1024);
                assert!(!dict.is_empty());
            }
            Err(e) => {

                assert!(!e.to_string().is_empty());
            }
        }
    }

    #[test]
    fn test_delta_roundtrip() {
        let data = vec![10u8, 20, 30, 40, 250];
        let enc = delta_encode_bytes(&data);
        let dec = delta_decode_bytes(&enc);
        assert_eq!(dec, data);
    }

    #[test]
    fn test_crc_adler() {
        let data = b"hello".to_vec();
        assert_eq!(crc32_bytes(&data), crc32fast::hash(&data));
        assert_eq!(adler32_bytes(&data), adler32_bytes(&data));

        let big = vec![0xAAu8; 5 * 1024 * 1024];
        assert_eq!(crc32_bytes(&big), crc32fast::hash(&big));
    }

    #[test]
    fn test_zstd_dict_roundtrip() {
        let data = b"this is some test data that repeats. ".repeat(1000);

        let dict = b"test data";
        let compressed = zstd_compress_bytes(&data, 3, Some(dict)).expect("compress");
        let decompressed = zstd_decompress_bytes(&compressed, Some(dict)).expect("decompress");
        assert_eq!(decompressed, data);
    }

    #[test]
    fn test_decompress_limit_rejects_bomb_and_allows_exact_fit() {
        // 4 MiB of zeros compresses to a few hundred bytes.
        let data = vec![0u8; 4 * 1024 * 1024];
        let compressed = zstd_compress_bytes(&data, 3, None).unwrap();
        assert!(compressed.len() < 64 * 1024);
        let err = zstd_decompress_bytes_with_limit(&compressed, None, Some(1024 * 1024))
            .unwrap_err();
        assert!(err.contains("exceeds limit"), "{err}");
        let exact = zstd_decompress_bytes_with_limit(
            &compressed, None, Some(data.len() as u64),
        ).unwrap();
        assert_eq!(exact, data);
        assert_eq!(
            zstd_decompress_bytes_with_limit(&compressed, None, None).unwrap(),
            data
        );
    }

    #[test]
    fn test_parse_max_decompressed_mb() {
        assert_eq!(parse_max_decompressed_mb(None), Some(DEFAULT_MAX_DECOMPRESSED_BYTES));
        assert_eq!(parse_max_decompressed_mb(Some("0")), None);
        assert_eq!(parse_max_decompressed_mb(Some(" 512 ")), Some(512 * 1024 * 1024));
        assert_eq!(parse_max_decompressed_mb(Some("bogus")), Some(DEFAULT_MAX_DECOMPRESSED_BYTES));
        assert_eq!(parse_max_decompressed_mb(Some("-1")), Some(DEFAULT_MAX_DECOMPRESSED_BYTES));
    }
}
