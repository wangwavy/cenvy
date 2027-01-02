use std::io::Cursor;
use std::time::Instant;

use paynow_qr::{
    PayNowError, PayNowPayloadOptions, PayNowProxy, PngOptions, encode_qr_matrix,
    generate_paynow_qr_png, render_qr_png,
};

fn decode_1bit_png_to_qr(png_bytes: &[u8]) -> String {
    let decoder = png::Decoder::new(Cursor::new(png_bytes));
    let mut reader = decoder.read_info().expect("valid PNG header");
    let mut buf = vec![0; reader.output_buffer_size().expect("image size")];
    let info = reader.next_frame(&mut buf).expect("valid PNG frame");

    assert_eq!(info.color_type, png::ColorType::Grayscale);
    assert_eq!(info.bit_depth, png::BitDepth::One);
    assert_eq!(info.width, info.height);

    let width = info.width as usize;
    let height = info.height as usize;
    let row_bytes = width.div_ceil(8);
    assert_eq!(info.buffer_size(), height * row_bytes);

    let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(width, height, |x, y| {
        let byte = buf[y * row_bytes + (x / 8)];
        let bit = (byte >> (7 - (x % 8))) & 1;
        if bit == 1 { 255u8 } else { 0u8 }
    });

    let grids = prepared.detect_grids();
    assert_eq!(grids.len(), 1, "expected exactly 1 QR grid");
    let (_meta, content) = grids[0].decode().expect("QR decode should succeed");
    content
}

#[test]
fn roundtrip_paynow_qr_variants() {
    // 1) Dynamic mobile PayNow QR (with reference + expiry_sgt)
    let mobile = PayNowProxy::parse("+6591234567").unwrap();
    let dyn_mobile = generate_paynow_qr_png(
        &PayNowPayloadOptions {
            proxy: &mobile,
            amount_cents: Some(1250),
            editable: false,
            expiry_sgt: Some("20271231"),
            merchant_name: Some("Kopitiam Pte Ltd"),
            reference: Some("INV-2027-001"),
        },
        PngOptions::default(),
    )
    .unwrap();
    assert!(
        (8..=9).contains(&dyn_mobile.qr_version),
        "unexpected version {}",
        dyn_mobile.qr_version
    );
    assert_eq!(decode_1bit_png_to_qr(&dyn_mobile.png), dyn_mobile.payload);

    // 2) Dynamic UEN PayNow QR (with reference, no expiry)
    let uen = PayNowProxy::parse("201912345A").unwrap();
    let dyn_uen = generate_paynow_qr_png(
        &PayNowPayloadOptions {
            proxy: &uen,
            amount_cents: Some(8880),
            editable: false,
            expiry_sgt: None,
            merchant_name: Some("Hawker Stall #04"),
            reference: Some("ORDER-9942"),
        },
        PngOptions::default(),
    )
    .unwrap();
    assert_eq!(decode_1bit_png_to_qr(&dyn_uen.png), dyn_uen.payload);

    // 3) Static open-amount mobile PayNow QR
    let static_mobile = generate_paynow_qr_png(
        &PayNowPayloadOptions {
            proxy: &mobile,
            amount_cents: None,
            editable: true,
            expiry_sgt: None,
            merchant_name: Some("Neighborhood Cafe"),
            reference: None,
        },
        PngOptions::default(),
    )
    .unwrap();
    assert!(
        (6..=7).contains(&static_mobile.qr_version),
        "unexpected version {}",
        static_mobile.qr_version
    );
    assert_eq!(
        decode_1bit_png_to_qr(&static_mobile.png),
        static_mobile.payload
    );

    // 4) Max-length UEN+suffix + 25-char merchant + 25-char reference + expiry
    let uen_suffix = PayNowProxy::parse("201912345ABCD").unwrap();
    let max_uen = generate_paynow_qr_png(
        &PayNowPayloadOptions {
            proxy: &uen_suffix,
            amount_cents: Some(99_999_999),
            editable: true,
            expiry_sgt: Some("20280101"),
            merchant_name: Some("1234567890123456789012345"),
            reference: Some("ABCDEFGHIJKLMNO1234567890"),
        },
        PngOptions::default(),
    )
    .unwrap();
    assert!(
        (9..=10).contains(&max_uen.qr_version),
        "unexpected version {}",
        max_uen.qr_version
    );
    assert_eq!(decode_1bit_png_to_qr(&max_uen.png), max_uen.payload);
}

#[test]
fn roundtrip_raw_versions_v1_and_v7_to_v10() {
    let cases: &[(u8, Vec<u8>)] = &[
        (1, b"HELLO".to_vec()),
        (7, vec![b'A'; 122]),
        (8, vec![b'B'; 152]),
        (9, vec![b'C'; 180]),
        (10, vec![b'D'; 213]),
    ];

    for (expected_version, payload) in cases {
        let matrix = encode_qr_matrix(payload).unwrap();
        assert_eq!(matrix.version(), *expected_version);
        let png = render_qr_png(&matrix, PngOptions::default()).unwrap();
        let decoded = decode_1bit_png_to_qr(&png);
        assert_eq!(
            decoded.as_bytes(),
            payload.as_slice(),
            "roundtrip failed for version {expected_version}"
        );
    }

    // Multi-block RFC 1950 zlib stored blocks (> 65,535 raw scanline bytes)
    let v10_matrix = encode_qr_matrix(&[b'Z'; 213]).unwrap();
    let large_png = render_qr_png(
        &v10_matrix,
        PngOptions {
            scale: 16,
            quiet_zone: 8,
        },
    )
    .unwrap();
    assert_eq!(decode_1bit_png_to_qr(&large_png).as_bytes(), &[b'Z'; 213]);
}

#[test]
fn invalid_png_options_rejected() {
    let matrix = encode_qr_matrix(b"HELLO").unwrap();

    assert_eq!(
        render_qr_png(
            &matrix,
            PngOptions {
                scale: 0,
                quiet_zone: 4
            }
        ),
        Err(PayNowError::InvalidPngOptions)
    );
    assert_eq!(
        render_qr_png(
            &matrix,
            PngOptions {
                scale: 33,
                quiet_zone: 4
            }
        ),
        Err(PayNowError::InvalidPngOptions)
    );
    assert_eq!(
        render_qr_png(
            &matrix,
            PngOptions {
                scale: 8,
                quiet_zone: 17
            }
        ),
        Err(PayNowError::InvalidPngOptions)
    );
}

#[test]
fn generated_paynow_qr_debug_redacts_payload_and_png() {
    let mobile = PayNowProxy::parse("+6591234567").unwrap();
    let out = generate_paynow_qr_png(
        &PayNowPayloadOptions {
            proxy: &mobile,
            amount_cents: Some(1250),
            editable: false,
            expiry_sgt: Some("20271231"),
            merchant_name: Some("Kopitiam Pte Ltd"),
            reference: Some("INV-2027-001"),
        },
        PngOptions::default(),
    )
    .unwrap();

    let dbg = format!("{out:?}");
    assert!(!dbg.contains("9123"), "Debug leaked mobile prefix: {dbg}");
    assert!(!dbg.contains("4567"), "Debug leaked mobile suffix: {dbg}");
    assert!(
        !dbg.contains("SG.PAYNOW"),
        "Debug leaked payload content: {dbg}"
    );
    assert!(
        !dbg.contains("Kopitiam"),
        "Debug leaked merchant name: {dbg}"
    );
    assert!(
        dbg.contains(&format!("<redacted {} bytes>", out.payload.len())),
        "Debug missing redacted payload length: {dbg}"
    );
    assert!(
        dbg.contains(&format!("<{} bytes>", out.png.len())),
        "Debug missing png byte length: {dbg}"
    );
    assert!(dbg.contains(&format!("width: {}", out.width)));
    assert!(dbg.contains(&format!("height: {}", out.height)));
    assert!(dbg.contains(&format!("qr_version: {}", out.qr_version)));
}

#[test]
fn roundtrip_non_multiple_of_8_scale_and_dimensions() {
    let mobile = PayNowProxy::parse("+6591234567").unwrap();
    let opts = PayNowPayloadOptions {
        proxy: &mobile,
        amount_cents: Some(1250),
        editable: false,
        expiry_sgt: Some("20271231"),
        merchant_name: Some("Kopitiam Pte Ltd"),
        reference: Some("INV-2027-001"),
    };

    for png_opts in [
        PngOptions {
            scale: 3,
            quiet_zone: 4,
        },
        PngOptions {
            scale: 5,
            quiet_zone: 3,
        },
    ] {
        let out = generate_paynow_qr_png(&opts, png_opts).unwrap();
        assert_ne!(
            out.width % 8,
            0,
            "expected non-multiple-of-8 width for {png_opts:?}, got {}",
            out.width
        );
        assert_eq!(out.width, out.height);
        assert_eq!(
            decode_1bit_png_to_qr(&out.png),
            out.payload,
            "roundtrip failed for {png_opts:?}"
        );
    }
}

#[test]
fn roundtrip_boundary_valid_png_options() {
    let mobile = PayNowProxy::parse("+6591234567").unwrap();
    let opts = PayNowPayloadOptions {
        proxy: &mobile,
        amount_cents: Some(1250),
        editable: false,
        expiry_sgt: Some("20271231"),
        merchant_name: Some("Kopitiam Pte Ltd"),
        reference: Some("INV-2027-001"),
    };

    // Minimum valid boundary: scale = 1, quiet_zone = 0.
    // Decode PNG pixels and add a 4px white quiet zone in memory if needed for rqrr detection.
    let min_out = generate_paynow_qr_png(
        &opts,
        PngOptions {
            scale: 1,
            quiet_zone: 0,
        },
    )
    .unwrap();
    assert_eq!(min_out.width, (17 + 4 * min_out.qr_version) as u32);
    assert_eq!(min_out.height, min_out.width);
    {
        let decoder = png::Decoder::new(Cursor::new(&min_out.png));
        let mut reader = decoder.read_info().expect("valid PNG header");
        let mut buf = vec![0; reader.output_buffer_size().expect("image size")];
        let info = reader.next_frame(&mut buf).expect("valid PNG frame");
        assert_eq!(info.color_type, png::ColorType::Grayscale);
        assert_eq!(info.bit_depth, png::BitDepth::One);
        assert_eq!(info.width, min_out.width);
        assert_eq!(info.height, min_out.height);

        let w = info.width as usize;
        let row_bytes = w.div_ceil(8);
        let pad = 4usize;
        let mut prepared =
            rqrr::PreparedImage::prepare_from_greyscale(w + 2 * pad, w + 2 * pad, |x, y| {
                if x < pad || y < pad || x >= w + pad || y >= w + pad {
                    return 255u8;
                }
                let sx = x - pad;
                let sy = y - pad;
                let byte = buf[sy * row_bytes + (sx / 8)];
                let bit = (byte >> (7 - (sx % 8))) & 1;
                if bit == 1 { 255u8 } else { 0u8 }
            });
        let grids = prepared.detect_grids();
        assert_eq!(
            grids.len(),
            1,
            "expected 1 QR grid at scale=1, quiet_zone=0"
        );
        let (_meta, decoded) = grids[0].decode().expect("QR decode should succeed");
        assert_eq!(decoded, min_out.payload);
    }

    // Valid large quiet zone boundary: scale = 8, quiet_zone = 16.
    let wide_qz = generate_paynow_qr_png(
        &opts,
        PngOptions {
            scale: 8,
            quiet_zone: 16,
        },
    )
    .unwrap();
    assert_eq!(
        wide_qz.width,
        ((17 + 4 * wide_qz.qr_version) as u32 + 32) * 8
    );
    assert_eq!(wide_qz.height, wide_qz.width);
    assert_eq!(decode_1bit_png_to_qr(&wide_qz.png), wide_qz.payload);

    // Maximum stack row buffer boundary (MAX_ROW_BYTES = 357): v10, scale = 32, quiet_zone = 16.
    let v10_matrix = encode_qr_matrix(&[b'M'; 213]).unwrap();
    assert_eq!(v10_matrix.version(), 10);
    let max_png = render_qr_png(
        &v10_matrix,
        PngOptions {
            scale: 32,
            quiet_zone: 16,
        },
    )
    .unwrap();
    let decoder = png::Decoder::new(Cursor::new(&max_png));
    let mut reader = decoder.read_info().expect("valid max PNG header");
    let mut buf = vec![0; reader.output_buffer_size().expect("image size")];
    let info = reader.next_frame(&mut buf).expect("valid max PNG frame");
    assert_eq!(info.width, (57 + 32) * 32);
    assert_eq!(info.height, info.width);
    assert_eq!(info.buffer_size(), 2848 * 356);
}

#[test]
fn generate_paynow_qr_png_performance_budget() {
    let proxy = PayNowProxy::parse("+6591234567").unwrap();
    let opts = PayNowPayloadOptions {
        proxy: &proxy,
        amount_cents: Some(1250),
        editable: false,
        expiry_sgt: Some("20271231"),
        merchant_name: Some("Kopitiam Pte Ltd"),
        reference: Some("INV-2027-001"),
    };
    let png_opts = PngOptions::default();

    // Warm up
    let sample = generate_paynow_qr_png(&opts, png_opts).unwrap();
    assert_eq!(sample.width, sample.height);

    // The fastest of many runs, because a busy machine slows down the others.
    let best = (0..200)
        .map(|_| {
            let start = Instant::now();
            std::hint::black_box(generate_paynow_qr_png(&opts, png_opts).unwrap());
            start.elapsed()
        })
        .min()
        .unwrap();
    let best_us = best.as_secs_f64() * 1_000_000.0;

    eprintln!(
        "generate_paynow_qr_png best: {best_us:.2} us (png_bytes={}, dim={}x{}, v{})",
        sample.png.len(),
        sample.width,
        sample.height,
        sample.qr_version
    );

    if cfg!(debug_assertions) {
        assert!(
            best_us < 15_000.0,
            "debug performance budget exceeded: {best_us:.2} us"
        );
    } else {
        assert!(
            best_us < 1_000.0,
            "release performance budget exceeded: {best_us:.2} us"
        );
    }
}
