use std::fmt;

use crate::error::PayNowError;
use crate::payload::{PayNowPayloadOptions, build_paynow_payload};
use crate::qr_matrix::{QrMatrix, encode_qr_matrix};

const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const MAX_SCALE: u32 = 32;
const MAX_QUIET_ZONE: u32 = 16;
const MAX_MATRIX_SIZE: usize = 57; // Version 10: 17 + 4 * 10
const MAX_ROW_BYTES: usize = 357; // 1 filter byte + ceil(((57 + 2 * 16) * 32) / 8)
const _: () = assert!(
    MAX_ROW_BYTES
        == 1 + ((MAX_MATRIX_SIZE + 2 * MAX_QUIET_ZONE as usize) * MAX_SCALE as usize).div_ceil(8)
);
const ZLIB_MAX_STORED_BLOCK: usize = 65_535;
const ADLER32_MOD: u32 = 65_521;
const ADLER32_NMAX: usize = 5_552;

const CRC32_TABLES: [[u32; 256]; 4] = build_crc32_tables();

const fn build_crc32_tables() -> [[u32; 256]; 4] {
    let mut tables = [[0u32; 256]; 4];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = 0xEDB8_8320 ^ (crc >> 1);
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }
    let mut t = 1usize;
    while t < 4 {
        let mut j = 0usize;
        while j < 256 {
            let prev = tables[t - 1][j];
            tables[t][j] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            j += 1;
        }
        t += 1;
    }
    tables
}

/// Options controlling 1-bit PNG rasterization of a [`QrMatrix`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PngOptions {
    /// Pixel width/height per QR module (`1..=32`, default `8`).
    pub scale: u32,
    /// Quiet-zone border width in QR modules (`0..=16`, default `4`).
    pub quiet_zone: u32,
}

impl Default for PngOptions {
    fn default() -> Self {
        Self {
            scale: 8,
            quiet_zone: 4,
        }
    }
}

/// Output of end-to-end PayNow QR generation (`payload` + 1-bit PNG bytes).
///
/// Its [`fmt::Debug`] implementation redacts `payload` and summarizes `png` by byte length
/// so raw PayNow proxy details and binary image payloads are never leaked in logs.
#[derive(Clone, PartialEq, Eq)]
pub struct GeneratedPayNowQr {
    pub payload: String,
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub qr_version: u8,
}

impl fmt::Debug for GeneratedPayNowQr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let payload_summary = format!("<redacted {} bytes>", self.payload.len());
        let png_summary = format!("<{} bytes>", self.png.len());
        f.debug_struct("GeneratedPayNowQr")
            .field("payload", &payload_summary)
            .field("png", &png_summary)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("qr_version", &self.qr_version)
            .finish()
    }
}

/// Renders a [`QrMatrix`] as a 1-bit grayscale PNG (`bit_depth = 1`, `color_type = 0`).
///
/// # Errors
/// Returns [`PayNowError::InvalidPngOptions`] if `opts.scale` is not in `1..=32`
/// or `opts.quiet_zone` is greater than `16`.
pub fn render_qr_png(matrix: &QrMatrix, opts: PngOptions) -> Result<Vec<u8>, PayNowError> {
    validate_png_options(opts)?;
    Ok(render_qr_png_validated(matrix, opts))
}

fn render_qr_png_validated(matrix: &QrMatrix, opts: PngOptions) -> Vec<u8> {
    let dim_u32 = (matrix.size() as u32 + 2 * opts.quiet_zone) * opts.scale;
    let dim = dim_u32 as usize;
    let scale = opts.scale as usize;
    let quiet_modules = opts.quiet_zone as usize;
    let quiet_px = quiet_modules * scale;
    let row_bytes = dim.div_ceil(8);
    let scanline_len = 1 + row_bytes;
    debug_assert!(scanline_len <= MAX_ROW_BYTES);
    let raw_len = dim * scanline_len;

    let num_blocks = if raw_len == 0 {
        1
    } else {
        raw_len.div_ceil(ZLIB_MAX_STORED_BLOCK)
    };
    let zlib_len = 2 + num_blocks * 5 + raw_len + 4;
    let total_png_len = PNG_SIGNATURE.len() + (12 + 13) + (12 + zlib_len) + 12;

    let mut out = Vec::with_capacity(total_png_len);
    out.extend_from_slice(&PNG_SIGNATURE);

    // IHDR chunk
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&dim_u32.to_be_bytes());
    ihdr[4..8].copy_from_slice(&dim_u32.to_be_bytes());
    ihdr[8] = 1; // bit depth = 1
    ihdr[9] = 0; // color type = 0 (grayscale)
    ihdr[10] = 0; // compression = 0 (deflate)
    ihdr[11] = 0; // filter = 0
    ihdr[12] = 0; // interlace = 0 (none)
    write_chunk(&mut out, *b"IHDR", &ihdr);

    // IDAT chunk (RFC 1950 stored-block zlib stream, streamed directly into `out`)
    let mut idat = ZlibIdatWriter::begin(&mut out, raw_len, zlib_len);
    let mut row_storage = [0xFFu8; MAX_ROW_BYTES];
    let row_buf = &mut row_storage[..scanline_len];
    row_buf[0] = 0x00; // PNG filter type 0 (None)

    // Top quiet zone
    for _ in 0..quiet_px {
        idat.write_bytes(row_buf);
    }

    // Matrix module rows
    let matrix_size = matrix.size();
    for module_row in matrix.modules().chunks_exact(matrix_size) {
        if scale == 8 {
            // Quiet-zone bytes remain 0xFF from initialization; write module bytes branchlessly.
            let pixels = &mut row_buf[1 + quiet_modules..1 + quiet_modules + matrix_size];
            for (dst, &cell) in pixels.iter_mut().zip(module_row.iter()) {
                *dst = cell.wrapping_sub(1);
            }
        } else {
            row_buf[1..].fill(0xFF);
            for (mx, &cell) in module_row.iter().enumerate() {
                if cell != 0 {
                    clear_bit_range(&mut row_buf[1..], quiet_px + mx * scale, scale);
                }
            }
        }
        for _ in 0..scale {
            idat.write_bytes(row_buf);
        }
    }

    // Bottom quiet zone
    if quiet_px > 0 {
        row_buf[1..].fill(0xFF);
        for _ in 0..quiet_px {
            idat.write_bytes(row_buf);
        }
    }

    idat.finish();

    // IEND chunk
    write_chunk(&mut out, *b"IEND", &[]);

    out
}

/// Builds an EMVCo PayNow payload, encodes it into a QR matrix, and renders a 1-bit PNG.
///
/// # Errors
/// Returns [`PayNowError`] if PNG options are invalid, payload construction fails,
/// or the payload exceeds QR Version 10 ECC-M capacity.
pub fn generate_paynow_qr_png(
    opts: &PayNowPayloadOptions<'_>,
    png_opts: PngOptions,
) -> Result<GeneratedPayNowQr, PayNowError> {
    validate_png_options(png_opts)?;

    let payload = build_paynow_payload(opts)?;
    let matrix = encode_qr_matrix(payload.as_bytes())?;
    let qr_version = matrix.version();
    let dim = (matrix.size() as u32 + 2 * png_opts.quiet_zone) * png_opts.scale;
    let png = render_qr_png_validated(&matrix, png_opts);

    Ok(GeneratedPayNowQr {
        payload,
        png,
        width: dim,
        height: dim,
        qr_version,
    })
}

fn validate_png_options(opts: PngOptions) -> Result<(), PayNowError> {
    if !(1..=MAX_SCALE).contains(&opts.scale) || opts.quiet_zone > MAX_QUIET_ZONE {
        return Err(PayNowError::InvalidPngOptions);
    }
    Ok(())
}

fn clear_bit_range(pixels: &mut [u8], start_bit: usize, count: usize) {
    let end_bit = start_bit + count;
    let mut bit = start_bit;
    while bit < end_bit {
        let byte_idx = bit / 8;
        let bit_in_byte = bit % 8;
        let bits_left = 8 - bit_in_byte;
        let take = (end_bit - bit).min(bits_left);
        let shift = bits_left - take;
        let mask = (((1u16 << take) - 1) as u8) << shift;
        pixels[byte_idx] &= !mask;
        bit += take;
    }
}

fn write_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    let len = data.len() as u32;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);

    let mut crc = 0xFFFF_FFFFu32;
    crc = crc32_update(crc, &chunk_type);
    crc = crc32_update(crc, data);
    out.extend_from_slice(&(!crc).to_be_bytes());
}

struct ZlibIdatWriter<'a> {
    out: &'a mut Vec<u8>,
    crc_start: usize,
    remaining_total: usize,
    remaining_in_block: usize,
    adler: Adler32,
}

impl<'a> ZlibIdatWriter<'a> {
    fn begin(out: &'a mut Vec<u8>, raw_len: usize, zlib_len: usize) -> Self {
        out.extend_from_slice(&(zlib_len as u32).to_be_bytes());
        let crc_start = out.len();
        out.extend_from_slice(b"IDAT");
        // RFC 1950 zlib header: CMF=0x78 (Deflate, 32K window), FLG=0x01 (FCHECK valid)
        out.extend_from_slice(&[0x78, 0x01]);

        let mut writer = Self {
            out,
            crc_start,
            remaining_total: raw_len,
            remaining_in_block: 0,
            adler: Adler32::new(),
        };
        if raw_len == 0 {
            writer.open_block(0);
        }
        writer
    }

    fn open_block(&mut self, block_len: usize) {
        let bfinal = u8::from(block_len == self.remaining_total);
        let len = block_len as u16;
        let nlen = !len;
        self.out.push(bfinal);
        self.out.extend_from_slice(&len.to_le_bytes());
        self.out.extend_from_slice(&nlen.to_le_bytes());
        self.remaining_in_block = block_len;
    }

    fn write_bytes(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.remaining_in_block == 0 {
                let next_block = self.remaining_total.min(ZLIB_MAX_STORED_BLOCK);
                self.open_block(next_block);
            }
            let take = data.len().min(self.remaining_in_block);
            let slice = &data[..take];
            self.out.extend_from_slice(slice);
            self.adler.update(slice);
            self.remaining_in_block -= take;
            self.remaining_total -= take;
            data = &data[take..];
        }
    }

    fn finish(self) {
        debug_assert_eq!(self.remaining_total, 0);
        let checksum = self.adler.finish();
        self.out.extend_from_slice(&checksum.to_be_bytes());
        let crc = !crc32_update(0xFFFF_FFFFu32, &self.out[self.crc_start..]);
        self.out.extend_from_slice(&crc.to_be_bytes());
    }
}

struct Adler32 {
    s1: u32,
    s2: u32,
    bytes_until_mod: usize,
}

impl Adler32 {
    fn new() -> Self {
        Self {
            s1: 1,
            s2: 0,
            bytes_until_mod: ADLER32_NMAX,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let take = data.len().min(self.bytes_until_mod);
            let (chunk, rest) = data.split_at(take);
            let mut s1 = self.s1;
            let mut s2 = self.s2;
            for &b in chunk {
                s1 += u32::from(b);
                s2 += s1;
            }
            self.s1 = s1;
            self.s2 = s2;
            self.bytes_until_mod -= take;
            if self.bytes_until_mod == 0 {
                self.s1 %= ADLER32_MOD;
                self.s2 %= ADLER32_MOD;
                self.bytes_until_mod = ADLER32_NMAX;
            }
            data = rest;
        }
    }

    fn finish(self) -> u32 {
        let s1 = self.s1 % ADLER32_MOD;
        let s2 = self.s2 % ADLER32_MOD;
        (s2 << 16) | s1
    }
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    let (chunks, remainder) = bytes.as_chunks::<4>();
    for &chunk in chunks {
        let word = u32::from_le_bytes(chunk);
        let c = crc ^ word;
        crc = CRC32_TABLES[3][(c & 0xFF) as usize]
            ^ CRC32_TABLES[2][((c >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[1][((c >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[0][((c >> 24) & 0xFF) as usize];
    }
    for &b in remainder {
        crc = CRC32_TABLES[0][((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adler32_matches_rfc1950_known_vector() {
        let mut adler = Adler32::new();
        adler.update(b"Wikipedia");
        assert_eq!(adler.finish(), 0x11E6_0398);
    }

    #[test]
    fn adler32_amortized_streaming_matches_single_shot_across_nmax() {
        let data = vec![0xFFu8; ADLER32_NMAX * 3 + 137];
        let mut single = Adler32::new();
        single.update(&data);

        let mut streamed = Adler32::new();
        for chunk in data.chunks(62) {
            streamed.update(chunk);
        }

        assert_eq!(streamed.finish(), single.finish());
    }

    #[test]
    fn crc32_matches_ieee_known_vector() {
        let crc = !crc32_update(0xFFFF_FFFF, b"123456789");
        assert_eq!(crc, 0xCBF4_3926);
    }
}
