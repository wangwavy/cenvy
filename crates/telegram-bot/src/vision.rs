use std::error::Error;
use std::fmt;
use std::future::Future;

use ledger_core::ExtractedReceipt;

/// Error returned by a [`ReceiptVisionProvider`] implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisionError(pub String);

impl fmt::Display for VisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for VisionError {}

/// Phase-2 AI receipt extraction seam feeding into `ledger_core::verify_receipt_totals`.
#[cfg(not(target_arch = "wasm32"))]
pub trait ReceiptVisionProvider: Send + Sync {
    /// Extracts line items and tax/service breakdown from raw receipt image bytes.
    fn extract_receipt(
        &self,
        image_bytes: &[u8],
        mime_type: &str,
    ) -> impl Future<Output = Result<ExtractedReceipt, VisionError>> + Send;
}

/// Phase-2 AI receipt extraction seam (`wasm32` single-threaded variant).
#[cfg(target_arch = "wasm32")]
pub trait ReceiptVisionProvider {
    /// Extracts line items and tax/service breakdown from raw receipt image bytes.
    fn extract_receipt(
        &self,
        image_bytes: &[u8],
        mime_type: &str,
    ) -> impl Future<Output = Result<ExtractedReceipt, VisionError>>;
}
