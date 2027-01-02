use crate::PayNowError;

/// Byte-mode capacities for QR Versions 1–10 at ECC Level M (ISO/IEC 18004 Table 7).
/// Versions 1–9 use an 8-bit character count indicator; Version 10 uses 16 bits.
const BYTE_CAPACITIES: [usize; 10] = [14, 26, 42, 62, 84, 106, 122, 152, 180, 213];

/// Maximum payload length supported by this Version 1–10 ECC-M encoder.
const MAX_PAYLOAD_LEN: usize = BYTE_CAPACITIES[9];

/// Maximum ECC codewords per RS block across Versions 1–10 ECC-M (v3 and v10 use 26).
const MAX_ECC_PER_BLOCK: usize = 26;

/// Maximum RS block count across Versions 1–10 ECC-M (v9 and v10 use 5).
const MAX_RS_BLOCKS: usize = 5;

/// Maximum QR matrix side length across Versions 1–10 (`17 + 4 * 10`).
const MAX_SIZE: usize = 57;

/// Maximum QR module count across Versions 1–10 (`57 * 57`).
const MAX_MODULES: usize = MAX_SIZE * MAX_SIZE;

/// Maximum data codewords across Versions 1–10 ECC-M (v10 uses `4 * 43 + 44 = 216`).
const MAX_DATA_CODEWORDS: usize = RS_SPECS[9].total_data_codewords();

/// Maximum interleaved codewords (data + ECC) across Versions 1–10 ECC-M (v10 uses `346`).
const MAX_TOTAL_CODEWORDS: usize = RS_SPECS[9].total_codewords();

/// Reed-Solomon block geometry for a QR version at ECC Level M.
#[derive(Clone, Copy)]
struct RsBlockSpec {
    g1_blocks: usize,
    g1_data: usize,
    g2_blocks: usize,
    g2_data: usize,
    ecc_per_block: usize,
}

impl RsBlockSpec {
    const fn total_data_codewords(self) -> usize {
        self.g1_blocks * self.g1_data + self.g2_blocks * self.g2_data
    }

    const fn total_blocks(self) -> usize {
        self.g1_blocks + self.g2_blocks
    }

    const fn total_codewords(self) -> usize {
        self.total_data_codewords() + self.total_blocks() * self.ecc_per_block
    }
}

/// ISO/IEC 18004 Table 9 Reed-Solomon block definitions for Versions 1–10, ECC Level M.
const RS_SPECS: [RsBlockSpec; 10] = [
    RsBlockSpec {
        g1_blocks: 1,
        g1_data: 16,
        g2_blocks: 0,
        g2_data: 0,
        ecc_per_block: 10,
    },
    RsBlockSpec {
        g1_blocks: 1,
        g1_data: 28,
        g2_blocks: 0,
        g2_data: 0,
        ecc_per_block: 16,
    },
    RsBlockSpec {
        g1_blocks: 1,
        g1_data: 44,
        g2_blocks: 0,
        g2_data: 0,
        ecc_per_block: 26,
    },
    RsBlockSpec {
        g1_blocks: 2,
        g1_data: 32,
        g2_blocks: 0,
        g2_data: 0,
        ecc_per_block: 18,
    },
    RsBlockSpec {
        g1_blocks: 2,
        g1_data: 43,
        g2_blocks: 0,
        g2_data: 0,
        ecc_per_block: 24,
    },
    RsBlockSpec {
        g1_blocks: 4,
        g1_data: 27,
        g2_blocks: 0,
        g2_data: 0,
        ecc_per_block: 16,
    },
    RsBlockSpec {
        g1_blocks: 4,
        g1_data: 31,
        g2_blocks: 0,
        g2_data: 0,
        ecc_per_block: 18,
    },
    RsBlockSpec {
        g1_blocks: 2,
        g1_data: 38,
        g2_blocks: 2,
        g2_data: 39,
        ecc_per_block: 22,
    },
    RsBlockSpec {
        g1_blocks: 3,
        g1_data: 36,
        g2_blocks: 2,
        g2_data: 37,
        ecc_per_block: 22,
    },
    RsBlockSpec {
        g1_blocks: 4,
        g1_data: 43,
        g2_blocks: 1,
        g2_data: 44,
        ecc_per_block: 26,
    },
];

/// ISO/IEC 18004 Annex E alignment pattern center coordinates for Versions 1–10.
const ALIGNMENT_CENTERS: [&[usize]; 10] = [
    &[],
    &[6, 18],
    &[6, 22],
    &[6, 26],
    &[6, 30],
    &[6, 34],
    &[6, 22, 38],
    &[6, 24, 42],
    &[6, 26, 46],
    &[6, 28, 50],
];

/// ISO/IEC 18004 Table D.1 BCH(18, 6) version information bit sequences for Versions 7–10.
const VERSION_INFO_BITS: [u32; 4] = [0x07C94, 0x085BC, 0x09A99, 0x0A4D3];

/// Compile-time GF(256) exp/log tables using primitive polynomial `0x11D` (x^8 + x^4 + x^3 + x^2 + 1).
const fn build_gf_tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut val: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = val as u8;
        log[val as usize] = i as u8;
        val <<= 1;
        if (val & 0x100) != 0 {
            val ^= 0x11D;
        }
        i += 1;
    }
    let mut j = 255;
    while j < 512 {
        exp[j] = exp[j - 255];
        j += 1;
    }
    (exp, log)
}

const GF_TABLES: ([u8; 512], [u8; 256]) = build_gf_tables();
const GF_EXP: [u8; 512] = GF_TABLES.0;
const GF_LOG: [u8; 256] = GF_TABLES.1;

/// Computes the 15-bit BCH(15, 5) format information word for ECC Level M (`0b00`) and `mask` (0..8).
#[inline]
const fn format_info_bits_ecc_m(mask: u8) -> u16 {
    // ECC Level M format indicator bits are 0b00, so 5-bit data is just (0b00 << 3) | (mask & 7).
    let data = (mask & 0x07) as u16;
    let mut rem = data << 10;
    let mut i: i32 = 4;
    while i >= 0 {
        let shift = i as u32;
        if (rem & (1u16 << (shift + 10))) != 0 {
            rem ^= 0x537u16 << shift;
        }
        i -= 1;
    }
    ((data << 10) | rem) ^ 0x5412
}

/// A rendered ISO/IEC 18004 QR code module matrix (Versions 1–10, ECC Level M).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrMatrix {
    version: u8,
    size: usize,
    modules: Vec<u8>,
}

impl QrMatrix {
    /// Returns the QR symbol version (`1..=10`).
    #[must_use]
    pub fn version(&self) -> u8 {
        self.version
    }

    /// Returns the matrix width and height in modules (`17 + 4 * version`).
    #[must_use]
    pub fn size(&self) -> usize {
        self.size
    }

    /// Returns `true` if the module at `(x, y)` is dark (`1`).
    ///
    /// Out-of-bounds coordinates safely return `false`.
    #[must_use]
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        if x >= self.size || y >= self.size {
            return false;
        }
        self.modules[y * self.size + x] != 0
    }

    /// Returns the flat row-major module buffer (`1` = dark, `0` = light, length `size * size`).
    #[must_use]
    pub fn modules(&self) -> &[u8] {
        &self.modules
    }
}

/// Encodes `data` into the smallest ISO/IEC 18004 QR matrix (Versions 1–10, Byte mode, ECC Level M).
///
/// # Errors
/// - [`PayNowError::EmptyQrInput`] if `data` is empty.
/// - [`PayNowError::PayloadTooLong`] if `data.len() > 213`.
pub fn encode_qr_matrix(data: &[u8]) -> Result<QrMatrix, PayNowError> {
    if data.is_empty() {
        return Err(PayNowError::EmptyQrInput);
    }
    if data.len() > MAX_PAYLOAD_LEN {
        return Err(PayNowError::PayloadTooLong);
    }

    let ver_idx = select_version_index(data.len()).ok_or(PayNowError::PayloadTooLong)?;
    let version = (ver_idx + 1) as u8;
    let size = 17 + 4 * usize::from(version);
    let module_count = size * size;
    let spec = RS_SPECS[ver_idx];

    let mut data_cw_buf = [0u8; MAX_DATA_CODEWORDS];
    let data_codewords = &mut data_cw_buf[..spec.total_data_codewords()];
    build_byte_mode_codewords(data, version, data_codewords);

    let mut interleaved_buf = [0u8; MAX_TOTAL_CODEWORDS];
    let interleaved_len = interleave_with_ecc(data_codewords, spec, &mut interleaved_buf);
    let interleaved = &interleaved_buf[..interleaved_len];

    let mut base_buf = [0u8; MAX_MODULES];
    let mut is_function_buf = [false; MAX_MODULES];
    let base = &mut base_buf[..module_count];
    let is_function = &mut is_function_buf[..module_count];

    place_function_patterns(base, is_function, version, size);
    place_data_bits(base, is_function, size, interleaved);

    // Evaluate all 8 standard masks on stack scratch buffers, swapping slice refs on a new best
    // to avoid a 9th mask pass.
    let mut best_buf = [0u8; MAX_MODULES];
    let mut candidate_buf = [0u8; MAX_MODULES];
    let mut best: &mut [u8] = &mut best_buf[..module_count];
    let mut candidate: &mut [u8] = &mut candidate_buf[..module_count];
    let mut best_penalty = u32::MAX;

    for mask in 0..8u8 {
        apply_mask_into(base, candidate, is_function, size, mask);
        write_format_info(candidate, size, format_info_bits_ecc_m(mask));
        let penalty = evaluate_penalty(candidate, size);
        if penalty < best_penalty {
            best_penalty = penalty;
            std::mem::swap(&mut best, &mut candidate);
        }
    }

    Ok(QrMatrix {
        version,
        size,
        modules: best.to_vec(),
    })
}

fn select_version_index(len: usize) -> Option<usize> {
    BYTE_CAPACITIES.iter().position(|&cap| len <= cap)
}

fn push_bits(buf: &mut [u8], bit_pos: &mut usize, val: u32, count: usize) {
    for shift in (0..count).rev() {
        let bit = ((val >> shift) & 1) as u8;
        let byte_idx = *bit_pos / 8;
        let bit_offset = 7 - (*bit_pos % 8);
        if let Some(slot) = buf.get_mut(byte_idx) {
            *slot |= bit << bit_offset;
        }
        *bit_pos += 1;
    }
}

fn build_byte_mode_codewords(data: &[u8], version: u8, buf: &mut [u8]) {
    let total_data_cw = buf.len();
    let mut bit_pos = 0usize;

    // Mode indicator: Byte mode = 0100 (4 bits)
    push_bits(buf, &mut bit_pos, 0b0100, 4);

    // Character count indicator: 8 bits for v1–v9, 16 bits for v10
    let count_bits = if version <= 9 { 8 } else { 16 };
    push_bits(buf, &mut bit_pos, data.len() as u32, count_bits);

    // Payload bytes
    for &byte in data {
        push_bits(buf, &mut bit_pos, u32::from(byte), 8);
    }

    // Terminator: up to 4 zero bits (buffer is already zeroed)
    let total_bits = total_data_cw * 8;
    let terminator_bits = total_bits.saturating_sub(bit_pos).min(4);
    bit_pos += terminator_bits;

    // Pad to next byte boundary with zero bits
    let align_bits = (8 - (bit_pos % 8)) % 8;
    bit_pos += align_bits;

    // Alternating pad codewords 0xEC, 0x11 up to total_data_cw
    let mut byte_idx = bit_pos / 8;
    let mut use_11 = false;
    while byte_idx < total_data_cw {
        buf[byte_idx] = if use_11 { 0x11 } else { 0xEC };
        use_11 = !use_11;
        byte_idx += 1;
    }
}

/// Builds the Reed-Solomon generator polynomial `prod_{i=0..ecc_len} (x + alpha^i)`
/// stored as coefficients of `x^(ecc_len-1)` down to `x^0` in `gen[0..ecc_len]`.
const fn rs_generator_poly(ecc_len: usize) -> [u8; MAX_ECC_PER_BLOCK] {
    let mut poly = [0u8; MAX_ECC_PER_BLOCK + 1];
    poly[0] = 1;
    let mut i = 0;
    while i < ecc_len {
        let root = GF_EXP[i];
        let mut j = i + 1;
        while j >= 1 {
            let prev = poly[j - 1];
            if prev != 0 && root != 0 {
                poly[j] ^= GF_EXP[GF_LOG[prev as usize] as usize + GF_LOG[root as usize] as usize];
            }
            j -= 1;
        }
        i += 1;
    }
    let mut generator = [0u8; MAX_ECC_PER_BLOCK];
    let mut k = 0;
    while k < ecc_len {
        generator[k] = poly[k + 1];
        k += 1;
    }
    generator
}

/// Precomputes `GF_LOG[coeff]` for a compile-time Reed-Solomon generator polynomial.
const fn rs_generator_logs(ecc_len: usize) -> [u8; MAX_ECC_PER_BLOCK] {
    let gen_poly = rs_generator_poly(ecc_len);
    let mut logs = [0u8; MAX_ECC_PER_BLOCK];
    let mut i = 0;
    while i < ecc_len {
        assert!(gen_poly[i] != 0);
        logs[i] = GF_LOG[gen_poly[i] as usize];
        i += 1;
    }
    logs
}

const RS_GEN_LOGS_10: [u8; MAX_ECC_PER_BLOCK] = rs_generator_logs(10);
const RS_GEN_LOGS_16: [u8; MAX_ECC_PER_BLOCK] = rs_generator_logs(16);
const RS_GEN_LOGS_18: [u8; MAX_ECC_PER_BLOCK] = rs_generator_logs(18);
const RS_GEN_LOGS_22: [u8; MAX_ECC_PER_BLOCK] = rs_generator_logs(22);
const RS_GEN_LOGS_24: [u8; MAX_ECC_PER_BLOCK] = rs_generator_logs(24);
const RS_GEN_LOGS_26: [u8; MAX_ECC_PER_BLOCK] = rs_generator_logs(26);

fn rs_generator_logs_for(ecc_len: usize) -> &'static [u8] {
    match ecc_len {
        10 => &RS_GEN_LOGS_10[..10],
        16 => &RS_GEN_LOGS_16[..16],
        18 => &RS_GEN_LOGS_18[..18],
        22 => &RS_GEN_LOGS_22[..22],
        24 => &RS_GEN_LOGS_24[..24],
        26 => &RS_GEN_LOGS_26[..26],
        _ => unreachable!("unsupported QR ECC block length"),
    }
}

fn rs_compute_ecc(data: &[u8], gen_logs: &[u8]) -> [u8; MAX_ECC_PER_BLOCK] {
    let ecc_len = gen_logs.len();
    let mut rem = [0u8; MAX_ECC_PER_BLOCK];
    for &byte in data {
        let factor = byte ^ rem[0];
        rem.copy_within(1..ecc_len, 0);
        rem[ecc_len - 1] = 0;
        if factor != 0 {
            let log_factor = usize::from(GF_LOG[factor as usize]);
            for (r, &g_log) in rem[..ecc_len].iter_mut().zip(gen_logs.iter()) {
                *r ^= GF_EXP[usize::from(g_log) + log_factor];
            }
        }
    }
    rem
}

fn interleave_with_ecc(data_codewords: &[u8], spec: RsBlockSpec, out: &mut [u8]) -> usize {
    let total_blocks = spec.total_blocks();
    let gen_logs = rs_generator_logs_for(spec.ecc_per_block);

    let mut block_slices: [&[u8]; MAX_RS_BLOCKS] = [&[]; MAX_RS_BLOCKS];
    let mut ecc_blocks = [[0u8; MAX_ECC_PER_BLOCK]; MAX_RS_BLOCKS];

    let mut offset = 0usize;
    for i in 0..total_blocks {
        let block_len = if i < spec.g1_blocks {
            spec.g1_data
        } else {
            spec.g2_data
        };
        let slice = &data_codewords[offset..(offset + block_len)];
        block_slices[i] = slice;
        ecc_blocks[i] = rs_compute_ecc(slice, gen_logs);
        offset += block_len;
    }

    let mut written = 0usize;

    // Interleave data codewords column-by-column across all blocks
    let max_data = spec.g1_data.max(spec.g2_data);
    for col in 0..max_data {
        for slice in &block_slices[..total_blocks] {
            if let Some(&b) = slice.get(col) {
                out[written] = b;
                written += 1;
            }
        }
    }

    // Interleave ECC codewords column-by-column across all blocks
    for col in 0..spec.ecc_per_block {
        for ecc in &ecc_blocks[..total_blocks] {
            out[written] = ecc[col];
            written += 1;
        }
    }

    written
}

#[inline]
fn set_function(
    modules: &mut [u8],
    is_function: &mut [bool],
    size: usize,
    x: usize,
    y: usize,
    dark: bool,
) {
    let idx = y * size + x;
    modules[idx] = u8::from(dark);
    is_function[idx] = true;
}

fn place_finder_with_separator(
    modules: &mut [u8],
    is_function: &mut [bool],
    size: usize,
    origin_x: usize,
    origin_y: usize,
) {
    let min_x = origin_x.saturating_sub(1);
    let max_x = (origin_x + 7).min(size - 1);
    let min_y = origin_y.saturating_sub(1);
    let max_y = (origin_y + 7).min(size - 1);

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let in_finder = x >= origin_x && x < origin_x + 7 && y >= origin_y && y < origin_y + 7;
            let dark = if in_finder {
                let dx = x - origin_x;
                let dy = y - origin_y;
                dx.abs_diff(3).max(dy.abs_diff(3)) != 2
            } else {
                false
            };
            set_function(modules, is_function, size, x, y, dark);
        }
    }
}

fn place_alignment_patterns(
    modules: &mut [u8],
    is_function: &mut [bool],
    version: u8,
    size: usize,
) {
    let centers = ALIGNMENT_CENTERS[usize::from(version - 1)];
    if centers.is_empty() {
        return;
    }
    let last = centers.len() - 1;

    for (iy, &cy) in centers.iter().enumerate() {
        for (ix, &cx) in centers.iter().enumerate() {
            // Skip the three corners occupied by finder patterns.
            if (ix == 0 && iy == 0) || (ix == last && iy == 0) || (ix == 0 && iy == last) {
                continue;
            }
            for dy in 0..5usize {
                for dx in 0..5usize {
                    let x = cx + dx - 2;
                    let y = cy + dy - 2;
                    let dark = dx.abs_diff(2).max(dy.abs_diff(2)) != 1;
                    set_function(modules, is_function, size, x, y, dark);
                }
            }
        }
    }
}

fn place_function_patterns(modules: &mut [u8], is_function: &mut [bool], version: u8, size: usize) {
    // 1. Timing patterns along row 6 and column 6
    for i in 0..size {
        let dark = i.is_multiple_of(2);
        set_function(modules, is_function, size, i, 6, dark);
        set_function(modules, is_function, size, 6, i, dark);
    }

    // 2. Three 7x7 finder patterns + 1-module white separators
    place_finder_with_separator(modules, is_function, size, 0, 0);
    place_finder_with_separator(modules, is_function, size, size - 7, 0);
    place_finder_with_separator(modules, is_function, size, 0, size - 7);

    // 3. Alignment patterns (v2–v10)
    place_alignment_patterns(modules, is_function, version, size);

    // 4. Reserve format information modules (actual bits written per candidate mask)
    for i in 0..9 {
        is_function[8 * size + i] = true;
        is_function[i * size + 8] = true;
    }
    for i in (size - 8)..size {
        is_function[8 * size + i] = true;
    }
    for i in (size - 7)..size {
        is_function[i * size + 8] = true;
    }

    // 5. Dark module at (8, 4 * version + 9)
    let dark_y = 4 * usize::from(version) + 9;
    set_function(modules, is_function, size, 8, dark_y, true);

    // 6. BCH(18, 6) version info blocks for Versions 7–10
    if version >= 7 {
        let ver_bits = VERSION_INFO_BITS[usize::from(version - 7)];
        for i in 0..18usize {
            let dark = ((ver_bits >> i) & 1) != 0;
            let a = size - 11 + (i % 3);
            let b = i / 3;
            // Top-right 3x6 block (x = a, y = b) and bottom-left 6x3 block (x = b, y = a)
            set_function(modules, is_function, size, a, b, dark);
            set_function(modules, is_function, size, b, a, dark);
        }
    }
}

fn write_format_info(modules: &mut [u8], size: usize, bits: u16) {
    // Copy 1 (around top-left finder):
    // bit 0..=5 at (8, 0)..=(8, 5), bit 6 at (8, 7), bit 7 at (8, 8),
    // bit 8 at (7, 8), bit 9..=14 at (5, 8) down to (0, 8).
    for i in 0..=5usize {
        modules[i * size + 8] = ((bits >> i) & 1) as u8;
    }
    modules[7 * size + 8] = ((bits >> 6) & 1) as u8;
    modules[8 * size + 8] = ((bits >> 7) & 1) as u8;
    modules[8 * size + 7] = ((bits >> 8) & 1) as u8;
    for i in 9..15usize {
        let x = 14 - i;
        modules[8 * size + x] = ((bits >> i) & 1) as u8;
    }

    // Copy 2 (split top-right and bottom-left):
    // bits 0..=7 at (size - 1, 8) left to (size - 8, 8),
    // bits 8..=14 at (8, size - 7) down to (8, size - 1).
    for i in 0..8usize {
        modules[8 * size + (size - 1 - i)] = ((bits >> i) & 1) as u8;
    }
    for i in 8..15usize {
        modules[(size - 15 + i) * size + 8] = ((bits >> i) & 1) as u8;
    }
}

fn place_data_bits(modules: &mut [u8], is_function: &[bool], size: usize, codewords: &[u8]) {
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0usize;
    let mut right = size - 1;
    let mut upward = true;

    loop {
        if right == 6 {
            right -= 1;
        }
        for vert in 0..size {
            let y = if upward { size - 1 - vert } else { vert };
            for dx in 0..2usize {
                let x = right - dx;
                let idx = y * size + x;
                if !is_function[idx] {
                    let bit = if bit_idx < total_bits {
                        (codewords[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1
                    } else {
                        0
                    };
                    modules[idx] = bit;
                    bit_idx += 1;
                }
            }
        }
        upward = !upward;
        if right < 2 {
            break;
        }
        right -= 2;
    }
}

#[inline(always)]
fn apply_mask_with<F: Fn(usize, usize) -> bool>(
    base: &[u8],
    dst: &mut [u8],
    is_function: &[bool],
    size: usize,
    pred: F,
) {
    for (y, ((dst_row, base_row), fn_row)) in dst
        .chunks_exact_mut(size)
        .zip(base.chunks_exact(size))
        .zip(is_function.chunks_exact(size))
        .enumerate()
    {
        for (x, ((dst_cell, &base_cell), &is_fn)) in dst_row
            .iter_mut()
            .zip(base_row.iter())
            .zip(fn_row.iter())
            .enumerate()
        {
            let flip = u8::from((!is_fn) & pred(x, y));
            *dst_cell = base_cell ^ flip;
        }
    }
}

fn apply_mask_into(base: &[u8], dst: &mut [u8], is_function: &[bool], size: usize, mask: u8) {
    match mask {
        0 => apply_mask_with(base, dst, is_function, size, |x, y| {
            (y + x).is_multiple_of(2)
        }),
        1 => apply_mask_with(base, dst, is_function, size, |_x, y| y.is_multiple_of(2)),
        2 => apply_mask_with(base, dst, is_function, size, |x, _y| x.is_multiple_of(3)),
        3 => apply_mask_with(base, dst, is_function, size, |x, y| {
            (y + x).is_multiple_of(3)
        }),
        4 => apply_mask_with(base, dst, is_function, size, |x, y| {
            (y / 2 + x / 3).is_multiple_of(2)
        }),
        5 => apply_mask_with(base, dst, is_function, size, |x, y| {
            (y * x).is_multiple_of(6)
        }),
        6 => apply_mask_with(base, dst, is_function, size, |x, y| ((y * x) % 6) < 3),
        7 => apply_mask_with(base, dst, is_function, size, |x, y| {
            (((y + x) & 1) + ((y * x) % 3)).is_multiple_of(2)
        }),
        _ => dst.copy_from_slice(base),
    }
}

/// Evaluates ISO/IEC 18004 Section 7.8.3.1 mask penalty score (N1 + N2 + N3 + N4).
///
/// Keeps horizontal, vertical, and N2 passes separate and branchless so LLVM auto-vectorizes
/// vertical N1/N3 (`u8` runs + `u16` rolling windows) and N2 2×2 blocks across columns.
fn evaluate_penalty(modules: &[u8], size: usize) -> u32 {
    if size == 0 || size > MAX_SIZE {
        return 0;
    }
    let Some(modules) = modules.get(..size * size) else {
        return 0;
    };
    let mut penalty = 0u32;

    // N1 (horizontal runs >= 5) + N3 (horizontal finder-like patterns) + dark count for N4.
    let mut dark_count = 0usize;
    let prefix_end = size.min(10);
    for row in modules.chunks_exact(size) {
        let mut run_color = row[0];
        let mut run_len = 1u32;
        let mut bits = u16::from(run_color);
        dark_count += usize::from(run_color);

        for &cell in &row[1..prefix_end] {
            dark_count += usize::from(cell);
            let same = cell == run_color;
            penalty += u32::from(!same & (run_len >= 5)) * run_len.saturating_sub(2);
            run_len = if same { run_len + 1 } else { 1 };
            run_color = cell;
            bits = ((bits << 1) | u16::from(cell)) & 0x7FF;
        }
        for &cell in &row[prefix_end..] {
            dark_count += usize::from(cell);
            let same = cell == run_color;
            penalty += u32::from(!same & (run_len >= 5)) * run_len.saturating_sub(2);
            run_len = if same { run_len + 1 } else { 1 };
            run_color = cell;
            bits = ((bits << 1) | u16::from(cell)) & 0x7FF;
            penalty += u32::from(bits == 0x5D0 || bits == 0x05D) * 40;
        }
        if run_len >= 5 {
            penalty += run_len - 2;
        }
    }

    // N1 (vertical runs >= 5) + N3 (vertical finder-like patterns) in cache-linear row-major SIMD passes.
    let mut col_run_buf = [1u8; MAX_SIZE];
    let mut col_bits_buf = [0u16; MAX_SIZE];
    let col_run = &mut col_run_buf[..size];
    let col_bits = &mut col_bits_buf[..size];

    let mut rows = modules.chunks_exact(size);
    let Some(first_row) = rows.next() else {
        return 0;
    };
    for (dst_b, &c) in col_bits.iter_mut().zip(first_row.iter()) {
        *dst_b = u16::from(c);
    }

    let mut prev_row = first_row;
    let mut v_n1_penalty = 0u32;
    let mut v_n3_matches = 0u32;
    for (idx, row) in rows.enumerate() {
        if idx < 9 {
            for (((&cell, &up), run_len), bits) in row
                .iter()
                .zip(prev_row.iter())
                .zip(col_run.iter_mut())
                .zip(col_bits.iter_mut())
            {
                let same = cell == up;
                let ended_long = !same & (*run_len >= 5);
                v_n1_penalty += u32::from(ended_long) * u32::from(run_len.saturating_sub(2));
                *run_len = if same { *run_len + 1 } else { 1 };
                *bits = ((*bits << 1) | u16::from(cell)) & 0x7FF;
            }
        } else {
            for (((&cell, &up), run_len), bits) in row
                .iter()
                .zip(prev_row.iter())
                .zip(col_run.iter_mut())
                .zip(col_bits.iter_mut())
            {
                let same = cell == up;
                let ended_long = !same & (*run_len >= 5);
                v_n1_penalty += u32::from(ended_long) * u32::from(run_len.saturating_sub(2));
                *run_len = if same { *run_len + 1 } else { 1 };

                let next_bits = ((*bits << 1) | u16::from(cell)) & 0x7FF;
                *bits = next_bits;
                v_n3_matches += u32::from(next_bits == 0x5D0 || next_bits == 0x05D);
            }
        }
        prev_row = row;
    }
    penalty += v_n1_penalty + v_n3_matches * 40;
    for &run_len in &*col_run {
        if run_len >= 5 {
            penalty += u32::from(run_len) - 2;
        }
    }

    // N2: 2x2 blocks of identical color (+3 each), SIMD-friendly row pairs.
    let mut n2_blocks = 0u32;
    let mut rows = modules.chunks_exact(size);
    if let Some(mut prev) = rows.next() {
        for curr in rows {
            for (((&p0, &p1), &c0), &c1) in prev[..size - 1]
                .iter()
                .zip(&prev[1..])
                .zip(&curr[..size - 1])
                .zip(&curr[1..])
            {
                let sum = p0 + p1 + c0 + c1;
                n2_blocks += u32::from(sum == 0 || sum == 4);
            }
            prev = curr;
        }
    }
    penalty += n2_blocks * 3;

    // N4: balance of dark modules vs 50% in steps of 5% (+10 per step)
    let total = size * size;
    let deviation_steps = (dark_count * 20).abs_diff(total * 10) / total;
    penalty += (deviation_steps as u32) * 10;

    penalty
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rs_ecc_matches_iso_18004_annex_i_v1_m_vector() {
        // ISO/IEC 18004 Annex I Version 1-M data codewords for "01234567"
        let data: [u8; 16] = [
            0x10, 0x20, 0x0C, 0x56, 0x61, 0x80, 0xEC, 0x11, 0xEC, 0x11, 0xEC, 0x11, 0xEC, 0x11,
            0xEC, 0x11,
        ];
        let expected_ecc: [u8; 10] = [0xA5, 0x24, 0xD4, 0xC1, 0xED, 0x36, 0xC7, 0x87, 0x2C, 0x55];
        let gen_logs = rs_generator_logs_for(10);
        let ecc = rs_compute_ecc(&data, gen_logs);
        assert_eq!(&ecc[..10], &expected_ecc);
    }

    #[test]
    fn format_info_matches_iso_18004_table_c1_for_ecc_m() {
        // ISO/IEC 18004 Table C.1 masked 15-bit format strings for ECC Level M (00), masks 0..=7
        let expected: [u16; 8] = [
            0x5412, 0x5125, 0x5E7C, 0x5B4B, 0x45F9, 0x40CE, 0x4F97, 0x4AA0,
        ];
        for (mask, &exp) in expected.iter().enumerate() {
            assert_eq!(
                format_info_bits_ecc_m(mask as u8),
                exp,
                "mask {mask} format info mismatch"
            );
        }
    }

    #[test]
    fn penalty_n1_n2_n3_n4_sanity() {
        // 5x5 all-dark matrix:
        // N1: 5 rows * (5-2=3) + 5 cols * (5-2=3) = 30
        // N2: 4*4 = 16 blocks * 3 = 48
        // N3: 0 (size < 11)
        // N4: 100% dark -> |500 - 250| / 25 = 10 -> 100
        let all_dark = vec![1u8; 25];
        assert_eq!(evaluate_penalty(&all_dark, 5), 30 + 48 + 100);
    }

    #[test]
    fn penalty_n3_detects_horizontal_and_vertical_finder_like_patterns() {
        const FINDER_LIKE_A: [u8; 11] = [1, 0, 1, 1, 1, 0, 1, 0, 0, 0, 0];
        const FINDER_LIKE_B: [u8; 11] = [0, 0, 0, 0, 1, 0, 1, 1, 1, 0, 1];

        let size = 11;
        let mut baseline = vec![0u8; size * size];
        for y in 0..size {
            for x in 0..size {
                baseline[y * size + x] = ((x + y) % 2) as u8;
            }
        }
        let base_score = evaluate_penalty(&baseline, size);

        for (label, pattern) in [("A", FINDER_LIKE_A), ("B", FINDER_LIKE_B)] {
            let mut horiz = baseline.clone();
            horiz[..size].copy_from_slice(&pattern);
            let with_horiz = evaluate_penalty(&horiz, size);
            assert!(
                with_horiz >= base_score + 40,
                "expected N3 horizontal {label} penalty >= +40 (base={base_score}, with_horiz={with_horiz})"
            );

            let mut vert = baseline.clone();
            for (y, &bit) in pattern.iter().enumerate() {
                vert[y * size] = bit;
            }
            let with_vert = evaluate_penalty(&vert, size);
            assert!(
                with_vert >= base_score + 40,
                "expected N3 vertical {label} penalty >= +40 (base={base_score}, with_vert={with_vert})"
            );
        }
    }
}
