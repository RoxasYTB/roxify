use cipher::{KeyIvInit, StreamCipher};
use flate2::read::ZlibDecoder;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

const PIXEL_MAGIC: &[u8] = b"PXL1";
const HEADER_VERSION_V1: u8 = 1;
const HEADER_VERSION_V2: u8 = 2;

type Aes256Ctr = ctr::Ctr64BE<aes::Aes256>;

fn effective_budget_mb() -> u64 {
    std::env::var("ROX_RAM_BUDGET_MB_EFFECTIVE")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(2048)
}

fn decode_writer_capacity() -> usize {
    let mb = (effective_budget_mb() / 24).max(16);
    (mb * 1024 * 1024) as usize
}

fn decode_read_buffer_size() -> usize {
    let mb = (effective_budget_mb() / 32).max(16);
    (mb * 1024 * 1024) as usize
}

pub type DecodeProgressCallback = Box<dyn Fn(u64, u64, &str) + Send>;

pub fn streaming_decode_to_dir(png_path: &Path, out_dir: &Path) -> Result<Vec<String>, String> {
    streaming_decode_selected_to_dir_encrypted_with_progress(png_path, out_dir, None, None, None)
}

pub fn streaming_decode_to_dir_encrypted(
    png_path: &Path,
    out_dir: &Path,
    passphrase: Option<&str>,
) -> Result<Vec<String>, String> {
    streaming_decode_selected_to_dir_encrypted_with_progress(
        png_path, out_dir, None, passphrase, None,
    )
}

pub fn streaming_decode_to_dir_encrypted_with_progress(
    png_path: &Path,
    out_dir: &Path,
    passphrase: Option<&str>,
    progress: Option<DecodeProgressCallback>,
) -> Result<Vec<String>, String> {
    streaming_decode_selected_to_dir_encrypted_with_progress(
        png_path, out_dir, None, passphrase, progress,
    )
}

pub fn streaming_decode_selected_to_dir_encrypted_with_progress(
    png_path: &Path,
    out_dir: &Path,
    files_opt: Option<&[String]>,
    passphrase: Option<&str>,
    progress: Option<DecodeProgressCallback>,
) -> Result<Vec<String>, String> {
    let mut meta_file = File::open(png_path).map_err(|e| format!("open: {}", e))?;
    let (width, height, idat_ranges, total_expected) = parse_png_metadata(&mut meta_file)?;

    if let Some(ref cb) = progress {
        cb(2, 100, "parsing_png");
    }

    if let Some(ref cb) = progress {
        cb(5, 100, "reading_header");
    }

    let data_file = File::open(png_path).map_err(|e| format!("open data: {}", e))?;
    let idat_reader = IdatRangeReader::new(data_file, idat_ranges)
        .map_err(|e| format!("init IDAT reader: {}", e))?;
    let buf_idat = std::io::BufReader::with_capacity(4 * 1024 * 1024, idat_reader);
    let zlib_decoder = ZlibDecoder::new(buf_idat);
    let mut reader = ScanlinePixelReader::new(zlib_decoder, width, height);

    let mut head_buf = [0u8; 24];
    reader
        .read_exact(&mut head_buf)
        .map_err(|e| format!("read head: {}", e))?;

    let pxl1_end = if &head_buf[12..16] == PIXEL_MAGIC {
        16
    } else if &head_buf[20..24] == PIXEL_MAGIC && &head_buf[0..4] == PIXEL_MAGIC {
        24
    } else {
        return Err(format!(
            "Expected PXL1 at pixel offset 12 (clean) or 20 (legacy), got head {:?}",
            &head_buf[..16]
        ));
    };

    let leftover_prefix = head_buf[pxl1_end..].to_vec();
    let mut reader = std::io::Cursor::new(leftover_prefix).chain(reader);

    let mut hdr = [0u8; 2];
    reader
        .read_exact(&mut hdr)
        .map_err(|e| format!("read hdr: {}", e))?;
    let _version = hdr[0];
    let name_len = hdr[1] as usize;

    let payload_name: Option<String> = if name_len > 0 {
        let mut name_buf = vec![0u8; name_len];
        reader
            .read_exact(&mut name_buf)
            .map_err(|e| format!("read name: {}", e))?;
        Some(String::from_utf8_lossy(&name_buf).to_string())
    } else {
        None
    };

    let payload_len = read_payload_len(&mut reader, hdr[0])?;

    if let Some(ref cb) = progress {
        cb(8, 100, "decrypting");
    }

    let mut enc_byte = [0u8; 1];
    reader
        .read_exact(&mut enc_byte)
        .map_err(|e| format!("read first byte: {}", e))?;
    let remaining_payload_len = payload_len.saturating_sub(1);

    match enc_byte[0] {
        0x00 => {
            if let Some(ref cb) = progress {
                cb(10, 100, "decompressing");
            }
            let mut decoder = zstd::stream::Decoder::new(reader.take(remaining_payload_len))
                .map_err(|e| format!("zstd decoder: {}", e))?;

            let _ = decoder.window_log_max(31);
            read_rox1_and_unpack_with_progress(
                decoder,
                out_dir,
                files_opt,
                progress,
                total_expected,
                payload_name.as_deref(),
            )
        }
        0x03 => {
            let pass = passphrase.ok_or("Passphrase required for AES-CTR decryption")?;
            // header(1) + salt(16) + iv(16) + hmac(32) minimum.
            if payload_len < 65 {
                return Err(format!("Invalid AES-CTR payload length {}", payload_len));
            }
            let mut salt = [0u8; 16];
            let mut iv = [0u8; 16];
            let mut r = reader.take(remaining_payload_len);
            r.read_exact(&mut salt).map_err(|e| format!("read salt: {}", e))?;
            r.read_exact(&mut iv).map_err(|e| format!("read iv: {}", e))?;

            let encrypted_data_len = remaining_payload_len - 16 - 16 - 32;

            // Authenticity first: spool the ciphertext through the HMAC
            // verifier (decrypting into a temp file) and only extract after
            // the tag checks out. Previously the trailer was never verified,
            // so tampered ciphertext was extracted unchecked.
            let mut header = Vec::with_capacity(33);
            header.push(0x03);
            header.extend_from_slice(&salt);
            header.extend_from_slice(&iv);
            let mut verifier = crate::crypto::StreamingHmacVerifier::new(pass, &salt, &header)
                .map_err(|e| e.to_string())?;
            let mut key = crate::crypto::derive_aes_ctr_key(pass, &salt);
            let mut cipher = Aes256Ctr::new_from_slices(&key, &iv)
                .map_err(|e| format!("AES-CTR init: {}", e))?;
            key.fill(0);

            let spool = SpoolFile::create()?;
            {
                let mut writer = std::io::BufWriter::with_capacity(
                    decode_writer_capacity(),
                    spool.file()?,
                );
                let mut remaining = encrypted_data_len;
                let mut buf = vec![0u8; decode_read_buffer_size()];
                while remaining > 0 {
                    let take = remaining.min(buf.len() as u64) as usize;
                    r.read_exact(&mut buf[..take])
                        .map_err(|e| format!("read ciphertext: {}", e))?;
                    verifier.update(&buf[..take]);
                    cipher.apply_keystream(&mut buf[..take]);
                    writer.write_all(&buf[..take])
                        .map_err(|e| format!("spool write: {}", e))?;
                    remaining -= take as u64;
                }
                writer.flush().map_err(|e| format!("spool flush: {}", e))?;
            }
            let mut tag = [0u8; 32];
            r.read_exact(&mut tag).map_err(|e| format!("read HMAC tag: {}", e))?;
            verifier.verify(&tag).map_err(|e| e.to_string())?;

            if let Some(ref cb) = progress {
                cb(10, 100, "decompressing");
            }
            let spool_reader = std::io::BufReader::with_capacity(
                decode_read_buffer_size(),
                spool.reopen()?,
            );
            let mut decoder = zstd::stream::Decoder::new(spool_reader)
                .map_err(|e| format!("zstd decoder: {}", e))?;
            let _ = decoder.window_log_max(31);
            let result = read_rox1_and_unpack_with_progress(
                decoder,
                out_dir,
                files_opt,
                progress,
                total_expected,
                payload_name.as_deref(),
            );
            drop(spool);
            result
        }
        _ => Err(format!(
            "Unsupported encryption (enc=0x{:02x}) in streaming decode",
            enc_byte[0]
        )),
    }
}

fn read_payload_len<R: Read>(reader: &mut R, version: u8) -> Result<u64, String> {
    match version {
        HEADER_VERSION_V1 => {
            let mut plen_buf = [0u8; 4];
            reader
                .read_exact(&mut plen_buf)
                .map_err(|e| format!("read payload_len: {}", e))?;
            Ok(u32::from_be_bytes(plen_buf) as u64)
        }
        HEADER_VERSION_V2 => {
            let mut plen_buf = [0u8; 8];
            reader
                .read_exact(&mut plen_buf)
                .map_err(|e| format!("read payload_len64: {}", e))?;
            Ok(u64::from_be_bytes(plen_buf))
        }
        other => Err(format!("Unsupported header version {}", other)),
    }
}

fn read_rox1_and_unpack_with_progress<R: Read>(
    mut decoder: R,
    out_dir: &Path,
    files_opt: Option<&[String]>,
    progress: Option<DecodeProgressCallback>,
    total_expected: u64,
    payload_name: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut magic = [0u8; 4];
    decoder
        .read_exact(&mut magic)
        .map_err(|e| format!("read ROX1: {}", e))?;
    if &magic != b"ROX1" {
        return Err(format!("Expected ROX1, got {:?}", magic));
    }
    std::fs::create_dir_all(out_dir).map_err(|e| format!("mkdir: {}", e))?;

    let mut peek = [0u8; 4];
    let mut read_so_far = 0usize;
    while read_so_far < peek.len() {
        let n = decoder
            .read(&mut peek[read_so_far..])
            .map_err(|e| format!("peek magic: {}", e))?;
        if n == 0 {
            break;
        }
        read_so_far += n;
    }

    let peek_magic = if read_so_far == 4 {
        u32::from_be_bytes(peek)
    } else {
        0
    };

    let is_pack_magic = matches!(peek_magic, 0x524f5850 | 0x524f5856 | 0x524f5849);

    if is_pack_magic {
        let mut chained = std::io::Cursor::new(peek[..read_so_far].to_vec()).chain(decoder);
        return crate::packer::unpack_stream_to_dir_parallel(
            &mut chained,
            out_dir,
            files_opt,
            progress.as_deref(),
            total_expected,
        )
        .map_err(|e| format!("pack unpack: {}", e));
    }

    let name = payload_name.unwrap_or("file");
    let safe_name = sanitize_legacy_name(name);
    let should_write = match files_opt {
        Some(filter) => filter.iter().any(|f| f == &safe_name || f == name),
        None => true,
    };

    if !should_write {
        std::io::copy(&mut decoder, &mut std::io::sink())
            .map_err(|e| format!("drain legacy payload: {}", e))?;
        if let Some(cb) = progress {
            cb(100, 100, "done");
        }
        return Ok(Vec::new());
    }

    let dest = crate::packer::ensure_safe_dest(out_dir, Path::new(&safe_name))
        .map_err(|e| e.to_string())?;

    let file = std::fs::File::create(&dest).map_err(|e| format!("create {:?}: {}", dest, e))?;
    let mut writer = std::io::BufWriter::with_capacity(decode_writer_capacity(), file);

    writer
        .write_all(&peek[..read_so_far])
        .map_err(|e| format!("write legacy prefix: {}", e))?;

    let mut buf = vec![0u8; decode_read_buffer_size()];
    let mut written_bytes: u64 = read_so_far as u64;
    let mut last_pct: u64 = 10;
    loop {
        let n = decoder
            .read(&mut buf)
            .map_err(|e| format!("read legacy payload: {}", e))?;
        if n == 0 {
            break;
        }
        written_bytes += n as u64;
        crate::packer::check_extract_total(written_bytes).map_err(|e| e.to_string())?;
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("write legacy payload: {}", e))?;

        if let Some(ref cb) = progress {
            let pct = if total_expected > 0 {
                10 + (written_bytes.saturating_mul(85) / total_expected).min(85)
            } else {
                90
            };
            if pct > last_pct {
                last_pct = pct;
                cb(pct, 100, "writing");
            }
        }
    }

    writer
        .flush()
        .map_err(|e| format!("flush legacy payload: {}", e))?;
    drop(writer);

    if let Some(cb) = progress {
        cb(100, 100, "done");
    }

    Ok(vec![safe_name])
}

fn sanitize_legacy_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "file".to_string();
    }
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => out.push('_'),
            _ => out.push(ch),
        }
    }
    let trimmed = out.trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() {
        "file".to_string()
    } else {
        trimmed.to_string()
    }
}

fn parse_png_metadata(file: &mut File) -> Result<(usize, usize, Vec<(u64, u64)>, u64), String> {
    let mut sig = [0u8; 8];
    file.read_exact(&mut sig)
        .map_err(|e| format!("read sig: {}", e))?;
    if sig != [137, 80, 78, 71, 13, 10, 26, 10] {
        return Err("Not a PNG file".into());
    }

    let mut width = 0usize;
    let mut height = 0usize;
    let mut idat_ranges = Vec::new();
    let mut total_expected = 0u64;

    loop {
        let mut header = [0u8; 8];
        match file.read_exact(&mut header) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(err) => return Err(format!("read chunk header: {}", err)),
        }

        let chunk_len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
        if chunk_len > 0x7fff_ffff {
            return Err(format!("invalid PNG chunk length {}", chunk_len));
        }
        let chunk_type = &header[4..8];
        let chunk_data_start = file
            .stream_position()
            .map_err(|e| format!("stream position: {}", e))?;
        let chunk_data_end = chunk_data_start
            .checked_add(chunk_len)
            .ok_or_else(|| "PNG chunk length overflow".to_string())?;

        if chunk_type == b"IHDR" {
            if chunk_len < 13 {
                return Err("Invalid IHDR".into());
            }
            let mut ihdr = [0u8; 13];
            file.read_exact(&mut ihdr)
                .map_err(|e| format!("read IHDR: {}", e))?;
            width = u32::from_be_bytes([ihdr[0], ihdr[1], ihdr[2], ihdr[3]]) as usize;
            height = u32::from_be_bytes([ihdr[4], ihdr[5], ihdr[6], ihdr[7]]) as usize;
            if chunk_len > 13 {
                file.seek(SeekFrom::Current((chunk_len - 13) as i64))
                    .map_err(|e| format!("seek IHDR: {}", e))?;
            }
        } else if chunk_type == b"IDAT" {
            idat_ranges.push((chunk_data_start, chunk_data_end));
            file.seek(SeekFrom::Current(chunk_len as i64))
                .map_err(|e| format!("seek IDAT: {}", e))?;
        } else if chunk_type == b"rXFL" {
            if chunk_len > 512 * 1024 * 1024 {
                return Err(format!("rXFL chunk too large: {}", chunk_len));
            }
            let mut json = Vec::with_capacity((chunk_len as usize).min(64 * 1024 * 1024));
            let copied = std::io::copy(&mut std::io::Read::by_ref(file).take(chunk_len), &mut json)
                .map_err(|e| format!("read rXFL: {}", e))?;
            if copied != chunk_len {
                return Err("truncated rXFL chunk".to_string());
            }
            total_expected = parse_rxfl_total_bytes(&json).unwrap_or(total_expected);
        } else if chunk_type == b"IEND" {
            break;
        } else {
            file.seek(SeekFrom::Current(chunk_len as i64))
                .map_err(|e| format!("seek chunk: {}", e))?;
        }

        file.seek(SeekFrom::Current(4))
            .map_err(|e| format!("seek crc: {}", e))?;
    }

    if width == 0 || height == 0 {
        return Err("IHDR not found".into());
    }
    let max_dim = std::env::var("ROX_MAX_IMAGE_DIMENSION").ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(1_000_000);
    if width > max_dim || height > max_dim {
        return Err(format!(
            "PNG dimensions {}x{} exceed limit {} (ROX_MAX_IMAGE_DIMENSION)",
            width, height, max_dim
        ));
    }
    if idat_ranges.is_empty() {
        return Err("IDAT not found".into());
    }

    Ok((width, height, idat_ranges, total_expected))
}

fn parse_rxfl_total_bytes(json_bytes: &[u8]) -> Option<u64> {
    if let Ok(entries) = serde_json::from_slice::<Vec<serde_json::Value>>(json_bytes) {
        return Some(
            entries
                .iter()
                .filter_map(|e| e.get("size").and_then(|s| s.as_u64()))
                .sum(),
        );
    }
    None
}

struct IdatRangeReader {
    file: File,
    idat_ranges: Vec<(u64, u64)>,
    range_index: usize,
    offset: u64,
    range_end: u64,
    dropped_until: u64,
}

impl IdatRangeReader {
    fn new(mut file: File, idat_ranges: Vec<(u64, u64)>) -> Result<Self, String> {
        let Some(&(offset, range_end)) = idat_ranges.first() else {
            return Err("IDAT not found".to_string());
        };
        crate::io_advice::advise_file_sequential(&file);
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("seek first IDAT: {}", e))?;
        Ok(Self {
            file,
            idat_ranges,
            range_index: 0,
            offset,
            range_end,
            dropped_until: offset,
        })
    }

    fn advance_range(&mut self) -> Result<bool, std::io::Error> {
        while self.offset >= self.range_end {
            crate::io_advice::advise_drop(
                &self.file,
                self.dropped_until,
                self.range_end.saturating_sub(self.dropped_until),
            );
            self.dropped_until = self.range_end;
            self.range_index += 1;
            let Some(&(offset, end)) = self.idat_ranges.get(self.range_index) else {
                return Ok(false);
            };
            self.file.seek(SeekFrom::Start(offset))?;
            self.offset = offset;
            self.range_end = end;
            self.dropped_until = offset;
        }
        Ok(true)
    }

    fn maybe_drop_consumed(&mut self) {
        let consumed = self.offset.saturating_sub(self.dropped_until);
        if consumed >= crate::io_advice::INPUT_DROP_GRANULARITY {
            crate::io_advice::advise_drop(&self.file, self.dropped_until, consumed);
            self.dropped_until = self.offset;
        }
    }

    fn read_stream_bytes(&mut self, buf: &mut [u8]) -> Result<usize, std::io::Error> {
        let mut written = 0;
        while written < buf.len() {
            if !self.advance_range()? {
                break;
            }
            let available =
                usize::try_from(self.range_end - self.offset).unwrap_or(buf.len() - written);
            if available == 0 {
                continue;
            }
            let take = available.min(buf.len() - written);
            let read = self.file.read(&mut buf[written..written + take])?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            self.offset += read as u64;
            written += read;
            self.maybe_drop_consumed();
        }
        Ok(written)
    }

    fn read_stream_exact(&mut self, buf: &mut [u8]) -> Result<(), std::io::Error> {
        let got = self.read_stream_bytes(buf)?;
        if got == buf.len() {
            return Ok(());
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "failed to fill whole buffer",
        ))
    }
}

impl Read for IdatRangeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.read_stream_bytes(buf)
    }
}

struct ScanlinePixelReader<R: Read> {
    reader: std::io::BufReader<R>,
    height: usize,
    row_bytes: usize,
    current_row: usize,
    col_in_row: usize,
    scanline_filter_pending: bool,
}

impl<R: Read> ScanlinePixelReader<R> {
    fn new(reader: R, width: usize, height: usize) -> Self {
        Self {
            reader: std::io::BufReader::with_capacity(2 * 1024 * 1024, reader),
            height,
            row_bytes: width.saturating_mul(3),
            current_row: 0,
            col_in_row: 0,
            scanline_filter_pending: true,
        }
    }
}

impl<R: Read> Read for ScanlinePixelReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut filled = 0;

        while filled < buf.len() {
            if self.current_row >= self.height {
                break;
            }

            if self.scanline_filter_pending {
                let mut filter = [0u8; 1];
                self.reader.read_exact(&mut filter)?;
                self.scanline_filter_pending = false;
                self.col_in_row = 0;
            }

            if self.col_in_row >= self.row_bytes {
                self.current_row += 1;
                self.scanline_filter_pending = true;
                continue;
            }

            let remaining_in_row = self.row_bytes - self.col_in_row;
            let remaining_in_buf = buf.len() - filled;
            let to_read = remaining_in_row.min(remaining_in_buf);

            let got = self.reader.read(&mut buf[filled..filled + to_read])?;
            if got == 0 {
                break;
            }
            filled += got;
            self.col_in_row += got;
        }

        Ok(filled)
    }
}

/// Temp file holding decrypted (still zstd-compressed) payload while its
/// HMAC is verified. Deleted on drop.
struct SpoolFile {
    path: std::path::PathBuf,
}

impl SpoolFile {
    fn create() -> Result<Self, String> {
        use rand::RngCore;
        for _ in 0..16 {
            let mut nonce = [0u8; 8];
            rand::thread_rng().fill_bytes(&mut nonce);
            let path = std::env::temp_dir().join(format!(
                "roxify-spool-{}-{}",
                std::process::id(),
                u64::from_le_bytes(nonce)
            ));
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    drop(file);
                    return Ok(Self { path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("create spool file: {}", e)),
            }
        }
        Err("could not create spool file".to_string())
    }

    fn file(&self) -> Result<File, String> {
        std::fs::OpenOptions::new().write(true).open(&self.path)
            .map_err(|e| format!("open spool file: {}", e))
    }

    fn reopen(&self) -> Result<File, String> {
        File::open(&self.path).map_err(|e| format!("reopen spool file: {}", e))
    }
}

impl Drop for SpoolFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn parse_png_header_collects_all_idat_ranges() {
        let mut png = Vec::new();
        png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&1u32.to_be_bytes());
        ihdr[4..8].copy_from_slice(&1u32.to_be_bytes());
        ihdr[8] = 8;
        ihdr[9] = 2;

        crate::png_chunk_writer::write_png_chunk(&mut png, b"IHDR", &ihdr).unwrap();
        crate::png_chunk_writer::write_png_chunk(&mut png, b"IDAT", &[1, 2, 3]).unwrap();
        crate::png_chunk_writer::write_png_chunk(&mut png, b"IDAT", &[4, 5]).unwrap();
        crate::png_chunk_writer::write_png_chunk(&mut png, b"IEND", &[]).unwrap();

        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let path = std::env::temp_dir().join(format!("rox_png_header_test_{}.png", ms));
        std::fs::write(&path, &png).unwrap();

        let mut file = File::open(&path).unwrap();
        let (_, _, ranges, _) = parse_png_metadata(&mut file).unwrap();

        assert_eq!(ranges.len(), 2);
        assert_eq!(&png[ranges[0].0 as usize..ranges[0].1 as usize], &[1, 2, 3]);
        assert_eq!(&png[ranges[1].0 as usize..ranges[1].1 as usize], &[4, 5]);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn deflate_reader_reads_across_idat_boundaries() {
        let scanline = [0u8, 10, 11, 12, 13, 14, 15];
        let mut deflate = vec![0x78, 0x01, 0x01, 0x07, 0x00, 0xF8, 0xFF];
        deflate.extend_from_slice(&scanline);
        deflate.extend_from_slice(&crate::core::adler32_bytes(&scanline).to_be_bytes());

        let mut data = Vec::new();
        data.extend_from_slice(&deflate[0..4]);
        data.extend_from_slice(&[200, 201, 202]);
        data.extend_from_slice(&deflate[4..12]);
        data.extend_from_slice(&[203, 204]);
        data.extend_from_slice(&deflate[12..]);

        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let path = std::env::temp_dir().join(format!("rox_deflate_reader_test_{}.bin", ms));
        std::fs::write(&path, &data).unwrap();

        let ranges = vec![(0, 4), (7, 15), (17, 23)];
        let file = File::open(&path).unwrap();
        let idat_reader = IdatRangeReader::new(file, ranges).unwrap();
        let zlib_decoder = ZlibDecoder::new(idat_reader);
        let mut reader = ScanlinePixelReader::new(zlib_decoder, 2, 1);
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();

        assert_eq!(out, vec![10, 11, 12, 13, 14, 15]);

        let _ = std::fs::remove_file(path);
    }
}
