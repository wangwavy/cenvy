use std::path::{Path, PathBuf};

use paynow_qr::{PayNowPayloadOptions, PayNowProxy, PngOptions, ProxyKind, generate_paynow_qr_png};

use crate::error::RuntimeError;

const BANK_CHECKLIST: &str = "\
Manual Singapore Bank Scan Checklist:
Scan each PNG (01 to 04) with:
  - DBS digibank
  - DBS PayLah!
  - OCBC Digital
  - UOB TMRW

For every app, verify:
  [ ] Locked amount: 01, 02, and 03 lock S$1.00; 04 lets you enter any amount.
  [ ] Reference pre-fill: 01 shows CENVY-TEST-01; 02 shows CENVY-TEST-02; 03 and 04 leave reference blank.
  [ ] Recipient name match: displayed PayNow name matches your registered account.
  [ ] Scan speed: QR decodes cleanly on first pass without zooming or retaking.

Clean up: delete the output directory after testing because the PNG files encode your mobile proxy.";

/// Metadata for a single generated PayNow bank verification QR image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestQrArtifact {
    pub filename: &'static str,
    pub description: &'static str,
    pub path: PathBuf,
    pub png_bytes_len: usize,
    pub qr_version: u8,
    pub payload_crc: String,
}

/// Summary report returned by [`generate_bank_test_qrs`] with redacted proxy details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestQrReport {
    pub proxy_mask: String,
    pub out_dir: PathBuf,
    pub artifacts: Vec<TestQrArtifact>,
    pub checklist: &'static str,
}

struct QrTestCase {
    filename: &'static str,
    description: &'static str,
    amount_cents: Option<u64>,
    editable: bool,
    reference: Option<&'static str>,
    expiry_sgt: Option<&'static str>,
}

const TEST_CASES: [QrTestCase; 4] = [
    QrTestCase {
        filename: "01-fixed-with-ref-and-expiry.png",
        description: "S$1.00 locked, ref CENVY-TEST-01, expiry 2030-12-31",
        amount_cents: Some(100),
        editable: false,
        reference: Some("CENVY-TEST-01"),
        expiry_sgt: Some("20301231"),
    },
    QrTestCase {
        filename: "02-fixed-with-ref-no-expiry.png",
        description: "S$1.00 locked, ref CENVY-TEST-02, no expiry",
        amount_cents: Some(100),
        editable: false,
        reference: Some("CENVY-TEST-02"),
        expiry_sgt: None,
    },
    QrTestCase {
        filename: "03-fixed-no-ref.png",
        description: "S$1.00 locked, no reference, no expiry",
        amount_cents: Some(100),
        editable: false,
        reference: None,
        expiry_sgt: None,
    },
    QrTestCase {
        filename: "04-editable-static.png",
        description: "Editable amount, no reference, no expiry",
        amount_cents: None,
        editable: true,
        reference: None,
        expiry_sgt: None,
    },
];

/// Generates 4 real-bank PayNow QR PNGs for manual verification across SG banking apps.
///
/// Validates `mobile_input` as a Singapore mobile proxy and never includes the raw phone number
/// in errors or the returned [`TestQrReport`].
pub fn generate_bank_test_qrs(
    mobile_input: &str,
    out_dir: &Path,
) -> Result<TestQrReport, RuntimeError> {
    let proxy = PayNowProxy::parse(mobile_input).map_err(|_| {
        RuntimeError::Config(
            "invalid Singapore mobile number: expected +658xxxxxxx or +659xxxxxxx".to_owned(),
        )
    })?;
    if proxy.kind() != ProxyKind::Mobile {
        return Err(RuntimeError::Config(
            "expected a Singapore mobile PayNow proxy (+658xxxxxxx or +659xxxxxxx)".to_owned(),
        ));
    }

    std::fs::create_dir_all(out_dir).map_err(|err| {
        RuntimeError::Io(format!(
            "failed to create output directory {}: {err}",
            out_dir.display()
        ))
    })?;

    let mut artifacts: Vec<TestQrArtifact> = Vec::with_capacity(TEST_CASES.len());
    for case in &TEST_CASES {
        let generated = generate_paynow_qr_png(
            &PayNowPayloadOptions {
                proxy: &proxy,
                amount_cents: case.amount_cents,
                editable: case.editable,
                expiry_sgt: case.expiry_sgt,
                merchant_name: None,
                reference: case.reference,
            },
            PngOptions::default(),
        )
        .map_err(|err| RuntimeError::Io(format!("failed to generate {}: {err}", case.filename)))?;

        let payload_crc = extract_payload_crc(&generated.payload)?;
        let path = out_dir.join(case.filename);
        if let Err(err) = write_private_bytes(&path, &generated.png) {
            for prior in &artifacts {
                let _ = std::fs::remove_file(&prior.path);
            }
            return Err(RuntimeError::Io(format!(
                "failed to write {}: {err}",
                path.display()
            )));
        }

        artifacts.push(TestQrArtifact {
            filename: case.filename,
            description: case.description,
            path,
            png_bytes_len: generated.png.len(),
            qr_version: generated.qr_version,
            payload_crc,
        });
    }

    Ok(TestQrReport {
        proxy_mask: proxy.mask(),
        out_dir: out_dir.to_path_buf(),
        artifacts,
        checklist: BANK_CHECKLIST,
    })
}

fn write_private_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}

fn extract_payload_crc(payload: &str) -> Result<String, RuntimeError> {
    let len = payload.len();
    if len < 8 || payload.get(len - 8..len - 4) != Some("6304") {
        return Err(RuntimeError::Io(
            "generated PayNow payload missing trailing Tag 63 CRC-16".to_owned(),
        ));
    }
    match payload.get(len - 4..) {
        Some(crc) if crc.len() == 4 && crc.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(crc.to_ascii_uppercase())
        }
        _ => Err(RuntimeError::Io(
            "generated PayNow payload contains invalid CRC-16".to_owned(),
        )),
    }
}
