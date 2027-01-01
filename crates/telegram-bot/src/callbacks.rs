const MAX_CALLBACK_BYTES: usize = 64;

/// Compact inline keyboard callback actions bounded to Telegram's 64-byte `callback_data` limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackAction {
    Join { plan_id: String },
    Qr { plan_id: String },
    Paid { plan_id: String },
    ConfirmClaim { claim_id: String },
    RejectClaim { claim_id: String },
    BulkConfirm { plan_id: String },
    Snooze { plan_id: String },
    Setup { key: String, value: String },
    Edit { plan_id: String, field: String },
    Nav { target: String },
    BillNow { plan_id: String },
}

fn validate_field(field: &str) -> Result<(), &'static str> {
    if field.is_empty() {
        return Err("callback field must not be empty");
    }
    if field.contains(':') {
        return Err("callback field must not contain ':'");
    }
    Ok(())
}

/// Encodes a [`CallbackAction`] into a compact `<= 64`-byte UTF-8 `callback_data` payload.
pub fn encode_callback(action: &CallbackAction) -> Result<String, &'static str> {
    let encoded = match action {
        CallbackAction::Join { plan_id } => {
            validate_field(plan_id)?;
            format!("join:{plan_id}")
        }
        CallbackAction::Qr { plan_id } => {
            validate_field(plan_id)?;
            format!("qr:{plan_id}")
        }
        CallbackAction::Paid { plan_id } => {
            validate_field(plan_id)?;
            format!("paid:{plan_id}")
        }
        CallbackAction::ConfirmClaim { claim_id } => {
            validate_field(claim_id)?;
            format!("ok:{claim_id}")
        }
        CallbackAction::RejectClaim { claim_id } => {
            validate_field(claim_id)?;
            format!("no:{claim_id}")
        }
        CallbackAction::BulkConfirm { plan_id } => {
            validate_field(plan_id)?;
            format!("bulk:{plan_id}")
        }
        CallbackAction::Snooze { plan_id } => {
            validate_field(plan_id)?;
            format!("snz:{plan_id}")
        }
        CallbackAction::Setup { key, value } => {
            validate_field(key)?;
            validate_field(value)?;
            format!("st:{key}:{value}")
        }
        CallbackAction::Edit { plan_id, field } => {
            validate_field(plan_id)?;
            validate_field(field)?;
            format!("ed:{plan_id}:{field}")
        }
        CallbackAction::Nav { target } => {
            validate_field(target)?;
            format!("nav:{target}")
        }
        CallbackAction::BillNow { plan_id } => {
            validate_field(plan_id)?;
            format!("bill:{plan_id}")
        }
    };

    if encoded.len() > MAX_CALLBACK_BYTES {
        return Err("callback_data exceeds 64 UTF-8 bytes");
    }

    Ok(encoded)
}

/// Decodes a `callback_data` string back into a [`CallbackAction`], returning `None` if malformed.
pub fn decode_callback(data: &str) -> Option<CallbackAction> {
    if data.is_empty() || data.len() > MAX_CALLBACK_BYTES {
        return None;
    }

    let mut parts = data.split(':');
    let prefix = parts.next()?;
    let first = parts.next()?;
    if first.is_empty() {
        return None;
    }

    match prefix {
        "join" | "qr" | "paid" | "ok" | "no" | "bulk" | "snz" | "nav" | "bill" => {
            if parts.next().is_some() {
                return None;
            }
            let val = first.to_string();
            Some(match prefix {
                "join" => CallbackAction::Join { plan_id: val },
                "qr" => CallbackAction::Qr { plan_id: val },
                "paid" => CallbackAction::Paid { plan_id: val },
                "ok" => CallbackAction::ConfirmClaim { claim_id: val },
                "no" => CallbackAction::RejectClaim { claim_id: val },
                "bulk" => CallbackAction::BulkConfirm { plan_id: val },
                "snz" => CallbackAction::Snooze { plan_id: val },
                "nav" => CallbackAction::Nav { target: val },
                "bill" => CallbackAction::BillNow { plan_id: val },
                _ => return None,
            })
        }
        "st" | "ed" => {
            let second = parts.next()?;
            if second.is_empty() || parts.next().is_some() {
                return None;
            }
            match prefix {
                "st" => Some(CallbackAction::Setup {
                    key: first.to_string(),
                    value: second.to_string(),
                }),
                "ed" => Some(CallbackAction::Edit {
                    plan_id: first.to_string(),
                    field: second.to_string(),
                }),
                _ => None,
            }
        }
        _ => None,
    }
}
