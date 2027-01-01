#![forbid(unsafe_code)]

mod error;
mod payload;
mod png;
mod proxy;
mod qr_matrix;

pub use error::PayNowError;
pub use payload::{PayNowPayloadOptions, build_paynow_payload, crc16_ccitt_false, format_crc16};
pub use png::{GeneratedPayNowQr, PngOptions, generate_paynow_qr_png, render_qr_png};
pub use proxy::{PayNowProxy, ProxyKind};
pub use qr_matrix::{QrMatrix, encode_qr_matrix};
