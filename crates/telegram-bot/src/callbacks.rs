const MAX_CALLBACK_BYTES: usize = 64;

/// Compact inline keyboard callback actions bounded to Telegram's 64-byte `callback_data` limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackAction {
    Join {
        plan_id: String,
    },
    Qr {
        plan_id: String,
    },
    Paid {
        plan_id: String,
    },
    /// I Paid under a message that asked for `cents`. Once they are paid, `owed` cents are, with
    /// what was waiting for the host already when the message was written.
    PaidUpTo {
        plan_id: String,
        cents: u64,
        owed: u64,
    },
    /// I Paid under a QR for bills that have not come yet.
    PaidEarly {
        plan_id: String,
        cents: u64,
    },
    ConfirmClaim {
        claim_id: String,
    },
    RejectClaim {
        claim_id: String,
    },
    BulkConfirm {
        plan_id: String,
    },
    Snooze {
        plan_id: String,
    },
    Setup {
        key: String,
        value: String,
    },
    Edit {
        plan_id: String,
        field: String,
    },
    Nav {
        target: String,
    },
    /// A Bill Now button from before it was removed. Old messages still have them.
    RetiredBillNow,
    ConfirmClaimStep2 {
        claim_id: String,
    },
    ConfirmClaimCustom {
        claim_id: String,
    },
    CancelClaim {
        claim_id: String,
    },
    AttachProof {
        claim_id: String,
    },
    BulkConfirmStep2 {
        plan_id: String,
        /// Names the claims the host was shown. Empty on buttons from before this existed.
        claims: String,
    },
    QrMultiple {
        plan_id: String,
        mult: u8,
    },
    PendingClaims {
        plan_id: String,
    },
    History {
        plan_id: String,
    },
    RemindNow {
        plan_id: String,
    },
    MemberAction {
        plan_id: String,
        action: String,
        user_id: String,
    },
    LeavePlan {
        plan_id: String,
    },
    LeavePlanConfirm {
        plan_id: String,
    },
    /// Opens one plan's own screen.
    OpenPlan {
        plan_id: String,
    },
    /// Brings a plan to the group where this was tapped.
    MoveHere {
        plan_id: String,
    },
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
        CallbackAction::PaidUpTo {
            plan_id,
            cents,
            owed,
        } => {
            validate_field(plan_id)?;
            if !(1..=99_999_999).contains(cents) || !(1..=(i64::MAX as u64)).contains(owed) {
                return Err("PaidUpTo amount out of range");
            }
            format!("pu:{plan_id}:{cents}:{owed}")
        }
        CallbackAction::PaidEarly { plan_id, cents } => {
            validate_field(plan_id)?;
            if !(1..=99_999_999).contains(cents) {
                return Err("PaidEarly amount out of range");
            }
            format!("pe:{plan_id}:{cents}")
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
        CallbackAction::RetiredBillNow => return Err("Bill Now was removed"),
        CallbackAction::ConfirmClaimStep2 { claim_id } => {
            validate_field(claim_id)?;
            format!("ok2:{claim_id}")
        }
        CallbackAction::ConfirmClaimCustom { claim_id } => {
            validate_field(claim_id)?;
            format!("okd:{claim_id}")
        }
        CallbackAction::CancelClaim { claim_id } => {
            validate_field(claim_id)?;
            format!("can:{claim_id}")
        }
        CallbackAction::AttachProof { claim_id } => {
            validate_field(claim_id)?;
            format!("prf:{claim_id}")
        }
        CallbackAction::BulkConfirmStep2 { plan_id, claims } => {
            validate_field(plan_id)?;
            validate_field(claims)?;
            format!("blk2:{plan_id}:{claims}")
        }
        CallbackAction::QrMultiple { plan_id, mult } => {
            validate_field(plan_id)?;
            if !(2..=12).contains(mult) {
                return Err("QR multiplier must be between 2 and 12");
            }
            format!("qrm:{plan_id}:{mult}")
        }
        CallbackAction::PendingClaims { plan_id } => {
            validate_field(plan_id)?;
            format!("pnd:{plan_id}")
        }
        CallbackAction::History { plan_id } => {
            validate_field(plan_id)?;
            format!("hist:{plan_id}")
        }
        CallbackAction::RemindNow { plan_id } => {
            validate_field(plan_id)?;
            format!("rmd:{plan_id}")
        }
        CallbackAction::MemberAction {
            plan_id,
            action,
            user_id,
        } => {
            validate_field(plan_id)?;
            validate_field(action)?;
            validate_field(user_id)?;
            format!("mem:{plan_id}:{action}:{user_id}")
        }
        CallbackAction::LeavePlan { plan_id } => {
            validate_field(plan_id)?;
            format!("lv:{plan_id}")
        }
        CallbackAction::LeavePlanConfirm { plan_id } => {
            validate_field(plan_id)?;
            format!("lv2:{plan_id}")
        }
        CallbackAction::OpenPlan { plan_id } => {
            validate_field(plan_id)?;
            format!("pl:{plan_id}")
        }
        CallbackAction::MoveHere { plan_id } => {
            validate_field(plan_id)?;
            format!("mvh:{plan_id}")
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
        "join" | "qr" | "paid" | "ok" | "no" | "bulk" | "snz" | "nav" | "bill" | "ok2" | "okd"
        | "can" | "prf" | "pnd" | "hist" | "rmd" | "bill2" | "lv" | "lv2" | "pl" | "mvh" => {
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
                "bill" | "bill2" => CallbackAction::RetiredBillNow,
                "ok2" => CallbackAction::ConfirmClaimStep2 { claim_id: val },
                "okd" => CallbackAction::ConfirmClaimCustom { claim_id: val },
                "can" => CallbackAction::CancelClaim { claim_id: val },
                "prf" => CallbackAction::AttachProof { claim_id: val },
                "pnd" => CallbackAction::PendingClaims { plan_id: val },
                "hist" => CallbackAction::History { plan_id: val },
                "rmd" => CallbackAction::RemindNow { plan_id: val },
                "lv" => CallbackAction::LeavePlan { plan_id: val },
                "lv2" => CallbackAction::LeavePlanConfirm { plan_id: val },
                "pl" => CallbackAction::OpenPlan { plan_id: val },
                "mvh" => CallbackAction::MoveHere { plan_id: val },
                _ => return None,
            })
        }
        "blk2" => {
            let claims = parts.next().unwrap_or_default().to_string();
            parts
                .next()
                .is_none()
                .then(|| CallbackAction::BulkConfirmStep2 {
                    plan_id: first.to_string(),
                    claims,
                })
        }
        "pu" | "pe" => {
            const MAX_CENTS: u64 = 99_999_999;
            let mut parse_u64 = |max: u64| {
                let part = parts.next()?;
                let val = part
                    .parse::<u64>()
                    .ok()
                    .filter(|&v| (1..=max).contains(&v))?;
                (part == val.to_string()).then_some(val)
            };
            let plan_id = first.to_string();
            let action = if prefix == "pu" {
                CallbackAction::PaidUpTo {
                    plan_id,
                    cents: parse_u64(MAX_CENTS)?,
                    owed: parse_u64(i64::MAX as u64)?,
                }
            } else {
                CallbackAction::PaidEarly {
                    plan_id,
                    cents: parse_u64(MAX_CENTS)?,
                }
            };
            parts.next().is_none().then_some(action)
        }
        "st" | "ed" | "qrm" => {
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
                "qrm" => {
                    let mult = second.parse::<u8>().ok()?;
                    if !(2..=12).contains(&mult) || second != mult.to_string() {
                        return None;
                    }
                    Some(CallbackAction::QrMultiple {
                        plan_id: first.to_string(),
                        mult,
                    })
                }
                _ => None,
            }
        }
        "mem" => {
            let second = parts.next()?;
            let third = parts.next()?;
            if second.is_empty() || third.is_empty() || parts.next().is_some() {
                return None;
            }
            Some(CallbackAction::MemberAction {
                plan_id: first.to_string(),
                action: second.to_string(),
                user_id: third.to_string(),
            })
        }
        _ => None,
    }
}
