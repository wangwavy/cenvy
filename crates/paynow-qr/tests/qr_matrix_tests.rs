use paynow_qr::{
    PayNowError, PayNowPayloadOptions, PayNowProxy, QrMatrix, build_paynow_payload,
    encode_qr_matrix,
};

#[test]
fn rejects_empty_and_overlong_inputs() {
    assert_eq!(encode_qr_matrix(b""), Err(PayNowError::EmptyQrInput));
    let overlong = vec![b'A'; 214];
    assert_eq!(
        encode_qr_matrix(&overlong),
        Err(PayNowError::PayloadTooLong)
    );
}

#[test]
fn selects_minimum_version_for_ecc_m_capacities() {
    let cases: &[(usize, u8, usize)] = &[
        (1, 1, 21),
        (5, 1, 21),    // "HELLO"
        (14, 1, 21),   // v1 max
        (15, 2, 25),   // v2 min
        (26, 2, 25),   // v2 max
        (27, 3, 29),   // v3 min
        (42, 3, 29),   // v3 max
        (43, 4, 33),   // v4 min
        (62, 4, 33),   // v4 max
        (63, 5, 37),   // v5 min
        (84, 5, 37),   // v5 max
        (85, 6, 41),   // v6 min
        (106, 6, 41),  // v6 max
        (107, 7, 45),  // v7 min
        (122, 7, 45),  // v7 max
        (123, 8, 49),  // v8 min
        (152, 8, 49),  // v8 max
        (153, 9, 53),  // v9 min
        (180, 9, 53),  // v9 max
        (181, 10, 57), // v10 min
        (213, 10, 57), // v10 max
    ];

    for &(len, expected_ver, expected_size) in cases {
        let input = vec![b'X'; len];
        let matrix = encode_qr_matrix(&input).expect("input within capacity");
        assert_eq!(matrix.version(), expected_ver, "len={len}");
        assert_eq!(matrix.size(), expected_size, "len={len}");
        assert_eq!(matrix.modules().len(), expected_size * expected_size);
        assert!(
            matrix.modules().iter().all(|&m| m == 0 || m == 1),
            "modules must only contain 0 or 1"
        );
        // Out-of-bounds is_dark must return false without panicking.
        assert!(!matrix.is_dark(expected_size, 0));
        assert!(!matrix.is_dark(0, expected_size));
        assert!(!matrix.is_dark(usize::MAX, usize::MAX));
    }
}

fn assert_finder_and_separators(m: &QrMatrix) {
    let s = m.size();
    let origins = [(0usize, 0usize), (s - 7, 0), (0, s - 7)];

    for (ox, oy) in origins {
        for dy in 0..7usize {
            for dx in 0..7usize {
                let dist = dx.abs_diff(3).max(dy.abs_diff(3));
                let expected = dist != 2;
                assert_eq!(
                    m.is_dark(ox + dx, oy + dy),
                    expected,
                    "finder mismatch at ({}, {}) for origin ({ox}, {oy})",
                    ox + dx,
                    oy + dy
                );
            }
        }
    }

    // 1-module white separators around each finder
    for i in 0..8 {
        // Top-left separator
        assert!(!m.is_dark(7, i), "TL sep (7, {i})");
        assert!(!m.is_dark(i, 7), "TL sep ({i}, 7)");
        // Top-right separator
        assert!(!m.is_dark(s - 8, i), "TR sep ({}, {i})", s - 8);
        assert!(!m.is_dark(s - 1 - i, 7), "TR sep ({}, 7)", s - 1 - i);
        // Bottom-left separator
        assert!(!m.is_dark(7, s - 1 - i), "BL sep (7, {})", s - 1 - i);
        assert!(!m.is_dark(i, s - 8), "BL sep ({i}, {})", s - 8);
    }

    // Timing patterns (row 6 and col 6 between separators)
    for i in 8..(s - 8) {
        let expected = i % 2 == 0;
        assert_eq!(m.is_dark(i, 6), expected, "horizontal timing ({i}, 6)");
        assert_eq!(m.is_dark(6, i), expected, "vertical timing (6, {i})");
    }

    // Dark module at (8, 4 * version + 9)
    let dark_y = 4 * usize::from(m.version()) + 9;
    assert_eq!(dark_y, s - 8);
    assert!(m.is_dark(8, dark_y), "dark module missing at (8, {dark_y})");
}

#[test]
fn finder_separator_timing_and_dark_module_present_across_all_versions() {
    let sample_lens = [5, 20, 35, 50, 70, 95, 115, 140, 165, 200];
    for len in sample_lens {
        let data: Vec<u8> = (0..len).map(|i| b'A' + (i % 26) as u8).collect();
        let matrix = encode_qr_matrix(&data).expect("valid matrix");
        assert_finder_and_separators(&matrix);
    }
}

#[test]
fn version_info_blocks_match_bch_18_6_for_v7_to_v10() {
    let cases: &[(usize, u8, u32)] = &[
        (122, 7, 0x07C94),
        (152, 8, 0x085BC),
        (180, 9, 0x09A99),
        (213, 10, 0x0A4D3),
    ];

    for &(len, expected_ver, expected_bits) in cases {
        let data = vec![b'0'; len];
        let m = encode_qr_matrix(&data).expect("valid v7-v10 matrix");
        assert_eq!(m.version(), expected_ver);
        let s = m.size();

        let mut tr_bits: u32 = 0;
        let mut bl_bits: u32 = 0;
        for i in 0..18u32 {
            let a = s - 11 + (i as usize % 3);
            let b = i as usize / 3;
            if m.is_dark(a, b) {
                tr_bits |= 1 << i;
            }
            if m.is_dark(b, a) {
                bl_bits |= 1 << i;
            }
        }
        assert_eq!(
            tr_bits, expected_bits,
            "top-right version info mismatch for v{expected_ver}: got {tr_bits:#07x}"
        );
        assert_eq!(
            bl_bits, expected_bits,
            "bottom-left version info mismatch for v{expected_ver}: got {bl_bits:#07x}"
        );
    }
}

fn read_format_copies(m: &QrMatrix) -> (u16, u16) {
    let s = m.size();
    // Copy 1: bit 0 at (8,0) .. bit 5 at (8,5), bit 6 at (8,7), bit 7 at (8,8),
    // bit 8 at (7,8), bit 9..14 at (5,8)..(0,8)
    let copy1_coords = [
        (8, 0),
        (8, 1),
        (8, 2),
        (8, 3),
        (8, 4),
        (8, 5),
        (8, 7),
        (8, 8),
        (7, 8),
        (5, 8),
        (4, 8),
        (3, 8),
        (2, 8),
        (1, 8),
        (0, 8),
    ];
    let mut c1: u16 = 0;
    for (i, &(x, y)) in copy1_coords.iter().enumerate() {
        if m.is_dark(x, y) {
            c1 |= 1 << i;
        }
    }

    // Copy 2: bits 0..7 at (s-1, 8) .. (s-8, 8); bits 8..14 at (8, s-7) .. (8, s-1)
    let mut c2: u16 = 0;
    for i in 0..8 {
        if m.is_dark(s - 1 - i, 8) {
            c2 |= 1 << i;
        }
    }
    for i in 8..15 {
        if m.is_dark(8, s - 15 + i) {
            c2 |= 1 << i;
        }
    }
    (c1, c2)
}

fn bch_format_ecc_m(mask: u8) -> u16 {
    let data = u16::from(mask & 0x07); // ECC-M = 0b00
    let mut rem = data << 10;
    for i in (0..5).rev() {
        if (rem & (1 << (i + 10))) != 0 {
            rem ^= 0x537 << i;
        }
    }
    ((data << 10) | rem) ^ 0x5412
}

fn mask_condition(mask: u8, x: usize, y: usize) -> bool {
    match mask {
        0 => (y + x).is_multiple_of(2),
        1 => y.is_multiple_of(2),
        2 => x.is_multiple_of(3),
        3 => (y + x).is_multiple_of(3),
        4 => (y / 2 + x / 3).is_multiple_of(2),
        5 => (y * x).is_multiple_of(2) && (y * x).is_multiple_of(3),
        6 => (((y * x) % 2) + ((y * x) % 3)).is_multiple_of(2),
        7 => (((y + x) % 2) + ((y * x) % 3)).is_multiple_of(2),
        _ => unreachable!(),
    }
}

fn alignment_centers(version: u8) -> &'static [usize] {
    match version {
        1 => &[],
        2 => &[6, 18],
        3 => &[6, 22],
        4 => &[6, 26],
        5 => &[6, 30],
        6 => &[6, 34],
        7 => &[6, 22, 38],
        8 => &[6, 24, 42],
        9 => &[6, 26, 46],
        10 => &[6, 28, 50],
        _ => unreachable!(),
    }
}

fn rs_spec(version: u8) -> (usize, usize, usize, usize, usize) {
    match version {
        1 => (1, 16, 0, 0, 10),
        2 => (1, 28, 0, 0, 16),
        3 => (1, 44, 0, 0, 26),
        4 => (2, 32, 0, 0, 18),
        5 => (2, 43, 0, 0, 24),
        6 => (4, 27, 0, 0, 16),
        7 => (4, 31, 0, 0, 18),
        8 => (2, 38, 2, 39, 22),
        9 => (3, 36, 2, 37, 22),
        10 => (4, 43, 1, 44, 26),
        _ => unreachable!(),
    }
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            p ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    p
}

fn gf_pow2(exp: usize) -> u8 {
    let mut v = 1u8;
    for _ in 0..exp {
        v = gf_mul(v, 2);
    }
    v
}

/// Independent ISO/IEC 18004 decoder/verifier for Byte-mode ECC-M v1–v10 matrices.
/// Verifies both format copies, alignment patterns, unmasks zigzag bits, de-interleaves
/// blocks, checks all RS syndromes == 0, and returns the decoded byte payload.
fn decode_and_verify_qr(m: &QrMatrix) -> Vec<u8> {
    let v = m.version();
    let s = m.size();
    assert_finder_and_separators(m);

    // Verify format copies match and decode ECC-M + mask
    let (c1, c2) = read_format_copies(m);
    assert_eq!(
        c1, c2,
        "format info copies disagree: {c1:#06x} vs {c2:#06x}"
    );
    let unmasked_fmt = c1 ^ 0x5412;
    let ec_bits = (unmasked_fmt >> 13) & 0x03;
    let mask = ((unmasked_fmt >> 10) & 0x07) as u8;
    assert_eq!(ec_bits, 0b00, "ECC level bits must be M (0b00)");
    assert_eq!(c1, bch_format_ecc_m(mask), "format BCH mismatch");

    // Build function mask independently
    let mut is_fn = vec![false; s * s];
    // Finders + separators + format
    for y in 0..9 {
        for x in 0..9 {
            is_fn[y * s + x] = true;
        }
    }
    for y in 0..9 {
        for x in (s - 8)..s {
            is_fn[y * s + x] = true;
        }
    }
    for y in (s - 8)..s {
        for x in 0..9 {
            is_fn[y * s + x] = true;
        }
    }
    // Timing
    for i in 0..s {
        is_fn[6 * s + i] = true;
        is_fn[i * s + 6] = true;
    }
    // Alignment patterns + verify module values
    let centers = alignment_centers(v);
    for (iy, &cy) in centers.iter().enumerate() {
        for (ix, &cx) in centers.iter().enumerate() {
            let last = centers.len() - 1;
            if (ix == 0 && iy == 0) || (ix == last && iy == 0) || (ix == 0 && iy == last) {
                continue;
            }
            for dy in -2isize..=2 {
                for dx in -2isize..=2 {
                    let x = (cx as isize + dx) as usize;
                    let y = (cy as isize + dy) as usize;
                    let expected = dx.abs().max(dy.abs()) != 1;
                    assert_eq!(
                        m.is_dark(x, y),
                        expected,
                        "alignment mismatch at ({x},{y}) center ({cx},{cy}) v{v}"
                    );
                    is_fn[y * s + x] = true;
                }
            }
        }
    }
    // Version info for v7..=10
    if v >= 7 {
        for y in 0..6 {
            for x in (s - 11)..(s - 8) {
                is_fn[y * s + x] = true;
                is_fn[x * s + y] = true;
            }
        }
    }

    // Extract zigzag bits with unmasking
    let mut bits = Vec::new();
    let mut right = s - 1;
    let mut upward = true;
    loop {
        if right == 6 {
            right -= 1;
        }
        for vert in 0..s {
            let y = if upward { s - 1 - vert } else { vert };
            for dx in 0..2 {
                let x = right - dx;
                if !is_fn[y * s + x] {
                    let mut bit = m.is_dark(x, y);
                    if mask_condition(mask, x, y) {
                        bit = !bit;
                    }
                    bits.push(u8::from(bit));
                }
            }
        }
        upward = !upward;
        if right < 2 {
            break;
        }
        right -= 2;
    }

    let (g1_b, g1_d, g2_b, g2_d, ecc_len) = rs_spec(v);
    let total_data = g1_b * g1_d + g2_b * g2_d;
    let total_blocks = g1_b + g2_b;
    let total_cw = total_data + total_blocks * ecc_len;

    assert!(
        bits.len() >= total_cw * 8,
        "not enough data modules: {} < {}",
        bits.len(),
        total_cw * 8
    );
    // Remainder bits must all be 0 after unmasking
    for &rem_bit in &bits[total_cw * 8..] {
        assert_eq!(rem_bit, 0, "non-zero unmasked remainder bit in v{v}");
    }

    // Pack codewords
    let mut codewords = Vec::with_capacity(total_cw);
    for i in 0..total_cw {
        let mut byte = 0u8;
        for b in 0..8 {
            byte = (byte << 1) | bits[i * 8 + b];
        }
        codewords.push(byte);
    }

    // De-interleave data blocks and ECC blocks
    let mut data_blocks: Vec<Vec<u8>> = Vec::with_capacity(total_blocks);
    for _ in 0..g1_b {
        data_blocks.push(Vec::with_capacity(g1_d));
    }
    for _ in 0..g2_b {
        data_blocks.push(Vec::with_capacity(g2_d));
    }
    let mut idx = 0usize;
    let max_d = g1_d.max(g2_d);
    for col in 0..max_d {
        for (bi, blk) in data_blocks.iter_mut().enumerate() {
            let cap = if bi < g1_b { g1_d } else { g2_d };
            if col < cap {
                blk.push(codewords[idx]);
                idx += 1;
            }
        }
    }

    let mut ecc_blocks: Vec<Vec<u8>> = (0..total_blocks)
        .map(|_| Vec::with_capacity(ecc_len))
        .collect();
    for _ in 0..ecc_len {
        for blk in &mut ecc_blocks {
            blk.push(codewords[idx]);
            idx += 1;
        }
    }
    assert_eq!(idx, total_cw);

    // Check Reed-Solomon syndromes for EVERY block:
    // Evaluating the block polynomial (data || ecc) at alpha^0 .. alpha^{ecc_len-1} must equal 0!
    for (bi, (db, eb)) in data_blocks.iter().zip(ecc_blocks.iter()).enumerate() {
        for root_exp in 0..ecc_len {
            let x = gf_pow2(root_exp);
            let mut acc = 0u8;
            for &c in db.iter().chain(eb.iter()) {
                acc = gf_mul(acc, x) ^ c;
            }
            assert_eq!(
                acc, 0,
                "RS syndrome non-zero for v{v} block {bi} root alpha^{root_exp}"
            );
        }
    }

    // Reassemble contiguous data stream and parse byte mode bitstream
    let mut stream = Vec::with_capacity(total_data);
    for blk in data_blocks {
        stream.extend_from_slice(&blk);
    }

    let mut bit_pos = 0usize;
    let read_bits = |n: usize, pos: &mut usize| -> u32 {
        let mut val = 0u32;
        for _ in 0..n {
            let b = (stream[*pos / 8] >> (7 - (*pos % 8))) & 1;
            val = (val << 1) | u32::from(b);
            *pos += 1;
        }
        val
    };

    let mode = read_bits(4, &mut bit_pos);
    assert_eq!(mode, 0b0100, "expected Byte mode indicator 0100");
    let count_bits = if v <= 9 { 8 } else { 16 };
    let len = read_bits(count_bits, &mut bit_pos) as usize;
    let mut payload = Vec::with_capacity(len);
    for _ in 0..len {
        payload.push(read_bits(8, &mut bit_pos) as u8);
    }

    // Verify terminator (up to 4 zero bits) and alternating 0xEC, 0x11 pad bytes
    let total_data_bits = total_data * 8;
    let term_bits = (total_data_bits - bit_pos).min(4);
    assert_eq!(
        read_bits(term_bits, &mut bit_pos),
        0,
        "terminator must be 0"
    );
    let pad_to_byte = (8 - (bit_pos % 8)) % 8;
    assert_eq!(
        read_bits(pad_to_byte, &mut bit_pos),
        0,
        "byte-alignment pad bits must be 0"
    );
    let mut pad_idx = 0usize;
    while bit_pos < total_data_bits {
        let expected_pad = if pad_idx.is_multiple_of(2) {
            0xEC
        } else {
            0x11
        };
        assert_eq!(
            read_bits(8, &mut bit_pos) as u8,
            expected_pad,
            "unexpected pad byte at index {pad_idx} for v{v}"
        );
        pad_idx += 1;
    }

    payload
}

#[test]
fn round_trips_and_verifies_rs_syndromes_across_all_versions_1_to_10() {
    let test_lengths = [
        1, 5, 14, 15, 26, 27, 42, 43, 62, 63, 84, 85, 106, 107, 122, 123, 152, 153, 180, 181, 213,
    ];
    for len in test_lengths {
        let payload: Vec<u8> = (0..len)
            .map(|i: usize| ((i.wrapping_mul(37).wrapping_add(13)) & 0xFF) as u8)
            .collect();
        let matrix = encode_qr_matrix(&payload).expect("encode succeeds");
        let decoded = decode_and_verify_qr(&matrix);
        assert_eq!(decoded, payload, "round-trip mismatch for len={len}");
    }
}

#[test]
fn encodes_real_paynow_payloads_end_to_end() {
    let mobile = PayNowProxy::parse("+65 9123 4567").expect("valid mobile");
    let uen = PayNowProxy::parse("201912345A").expect("valid UEN");

    let cases = [
        PayNowPayloadOptions {
            proxy: &mobile,
            amount_cents: Some(350),
            editable: false,
            expiry_sgt: Some("20280229"),
            merchant_name: Some("Spotify Family"),
            reference: Some("SPOT-202701-ALICE"),
        },
        PayNowPayloadOptions {
            proxy: &uen,
            amount_cents: None,
            editable: true,
            expiry_sgt: None,
            merchant_name: Some("Acme Singapore Pte Ltd"),
            reference: Some("INV-2027-00001234567890"),
        },
    ];

    for opts in &cases {
        let payload = build_paynow_payload(opts).expect("valid paynow payload");
        let matrix = encode_qr_matrix(payload.as_bytes()).expect("encode paynow qr");
        assert!(
            (6..=10).contains(&matrix.version()),
            "expected v6..=10 for PayNow payload len {}, got v{}",
            payload.len(),
            matrix.version()
        );
        let decoded = decode_and_verify_qr(&matrix);
        assert_eq!(decoded, payload.as_bytes());
    }
}
