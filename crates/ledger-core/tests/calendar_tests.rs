use ledger_core::{
    Cadence, CivilDate, LedgerError, advance_cycle_date, days_in_month, format_utc_rfc3339,
    is_leap_year, rewind_cycle_date, sgt_date_and_hour_from_unix_secs, sgt_date_from_utc_rfc3339,
};

#[test]
fn leap_year_rules() {
    assert!(!is_leap_year(1900));
    assert!(is_leap_year(2000));
    assert!(is_leap_year(2024));
    assert!(!is_leap_year(2027));
    assert!(is_leap_year(2028));
    assert!(!is_leap_year(2100));
    assert!(is_leap_year(2400));
}

#[test]
fn days_in_month_validation_and_counts() {
    assert_eq!(days_in_month(2027, 1), Ok(31));
    assert_eq!(days_in_month(2027, 2), Ok(28));
    assert_eq!(days_in_month(2028, 2), Ok(29));
    assert_eq!(days_in_month(2027, 4), Ok(30));
    assert_eq!(days_in_month(2027, 12), Ok(31));
    assert_eq!(days_in_month(2027, 0), Err(LedgerError::InvalidDate));
    assert_eq!(days_in_month(2027, 13), Err(LedgerError::InvalidDate));
}

#[test]
fn civil_date_parse_display_and_cycle_key() {
    let date = CivilDate::parse("2027-01-31").expect("valid civil date");
    assert_eq!(date.year(), 2027);
    assert_eq!(date.month(), 1);
    assert_eq!(date.day(), 31);
    assert_eq!(date.to_string(), "2027-01-31");
    assert_eq!(date.format(), "2027-01-31");
    assert_eq!(date.cycle_key(), "2027-01");

    let min_date = CivilDate::parse("1970-01-01").expect("min date");
    assert_eq!(min_date, CivilDate::new(1970, 1, 1).unwrap());
    let max_date = CivilDate::parse("9999-12-31").expect("max date");
    assert_eq!(max_date, CivilDate::new(9999, 12, 31).unwrap());
}

#[test]
fn civil_date_rejects_invalid_inputs() {
    assert_eq!(
        CivilDate::parse("2027-02-29"),
        Err(LedgerError::InvalidDate)
    );
    assert_eq!(
        CivilDate::parse("2027-13-01"),
        Err(LedgerError::InvalidDate)
    );
    assert_eq!(CivilDate::parse("2027-1-01"), Err(LedgerError::InvalidDate));
    assert_eq!(
        CivilDate::parse("2027/01/01"),
        Err(LedgerError::InvalidDate)
    );
    assert_eq!(
        CivilDate::parse("2027-01-01 "),
        Err(LedgerError::InvalidDate)
    );
    assert_eq!(
        CivilDate::parse("1969-12-31"),
        Err(LedgerError::InvalidDate)
    );
    assert_eq!(CivilDate::parse(""), Err(LedgerError::InvalidDate));
    assert_eq!(CivilDate::new(1969, 12, 31), Err(LedgerError::InvalidDate));
    assert_eq!(CivilDate::new(10000, 1, 1), Err(LedgerError::InvalidDate));
    assert_eq!(CivilDate::new(2027, 0, 1), Err(LedgerError::InvalidDate));
    assert_eq!(CivilDate::new(2027, 4, 31), Err(LedgerError::InvalidDate));
}

#[test]
fn add_days_and_diff_days() {
    let jan_31 = CivilDate::new(2027, 1, 31).unwrap();
    let feb_28 = jan_31.add_days(28).unwrap();
    assert_eq!(feb_28, CivilDate::new(2027, 2, 28).unwrap());
    assert_eq!(
        feb_28.add_days(1).unwrap(),
        CivilDate::new(2027, 3, 1).unwrap()
    );
    assert_eq!(jan_31.diff_days(feb_28), 28);
    assert_eq!(feb_28.diff_days(jan_31), -28);
    assert_eq!(jan_31.diff_days(jan_31), 0);

    let leap_feb_28 = CivilDate::new(2028, 2, 28).unwrap();
    let leap_feb_29 = leap_feb_28.add_days(1).unwrap();
    assert_eq!(leap_feb_29, CivilDate::new(2028, 2, 29).unwrap());
    assert_eq!(leap_feb_29.add_days(-1).unwrap(), leap_feb_28);
    assert_eq!(leap_feb_29.add_days(0).unwrap(), leap_feb_29);

    let min_date = CivilDate::new(1970, 1, 1).unwrap();
    assert_eq!(min_date.add_days(-1), Err(LedgerError::InvalidDate));
    let max_date = CivilDate::new(9999, 12, 31).unwrap();
    assert_eq!(max_date.add_days(1), Err(LedgerError::InvalidDate));
    assert_eq!(min_date.diff_days(max_date), 2_932_896);
}

#[test]
fn advance_cycle_date_clamps_and_snaps_back() {
    // Monthly anchor_day = 31: 2027-01-31 -> 2027-02-28 -> 2027-03-31
    let jan_31_2027 = CivilDate::new(2027, 1, 31).unwrap();
    let feb_28_2027 = advance_cycle_date(31, jan_31_2027, Cadence::Monthly).unwrap();
    assert_eq!(feb_28_2027, CivilDate::new(2027, 2, 28).unwrap());
    let mar_31_2027 = advance_cycle_date(31, feb_28_2027, Cadence::Monthly).unwrap();
    assert_eq!(mar_31_2027, CivilDate::new(2027, 3, 31).unwrap());

    // Leap year monthly anchor_day = 31: 2028-01-31 -> 2028-02-29
    let jan_31_2028 = CivilDate::new(2028, 1, 31).unwrap();
    assert_eq!(
        advance_cycle_date(31, jan_31_2028, Cadence::Monthly).unwrap(),
        CivilDate::new(2028, 2, 29).unwrap()
    );

    // Quarterly: 2027-01-31 -> 2027-04-30
    assert_eq!(
        advance_cycle_date(31, jan_31_2027, Cadence::Quarterly).unwrap(),
        CivilDate::new(2027, 4, 30).unwrap()
    );

    // Semiannual: 2027-08-31 -> 2028-02-29
    let aug_31_2027 = CivilDate::new(2027, 8, 31).unwrap();
    assert_eq!(
        advance_cycle_date(31, aug_31_2027, Cadence::Semiannual).unwrap(),
        CivilDate::new(2028, 2, 29).unwrap()
    );

    // Yearly: 2028-02-29 -> 2029-02-28
    let feb_29_2028 = CivilDate::new(2028, 2, 29).unwrap();
    assert_eq!(
        advance_cycle_date(31, feb_29_2028, Cadence::Yearly).unwrap(),
        CivilDate::new(2029, 2, 28).unwrap()
    );

    // Reject invalid anchor_day
    assert_eq!(
        advance_cycle_date(0, jan_31_2027, Cadence::Monthly),
        Err(LedgerError::InvalidAnchorDay)
    );
    assert_eq!(
        advance_cycle_date(32, jan_31_2027, Cadence::Monthly),
        Err(LedgerError::InvalidAnchorDay)
    );

    // Reject year overflow beyond 9999
    let dec_2099 = CivilDate::new(9999, 12, 1).unwrap();
    assert_eq!(
        advance_cycle_date(1, dec_2099, Cadence::Monthly),
        Err(LedgerError::InvalidDate)
    );
}

#[test]
fn rewind_cycle_date_clamps_snaps_back_and_rejects_underflow() {
    // Monthly anchor_day = 31: 2027-03-31 -> 2027-02-28 -> 2027-01-31 -> 2026-12-31
    let mar_31_2027 = CivilDate::new(2027, 3, 31).unwrap();
    let feb_28_2027 = rewind_cycle_date(31, mar_31_2027, Cadence::Monthly).unwrap();
    assert_eq!(feb_28_2027, CivilDate::new(2027, 2, 28).unwrap());
    let jan_31_2027 = rewind_cycle_date(31, feb_28_2027, Cadence::Monthly).unwrap();
    assert_eq!(jan_31_2027, CivilDate::new(2027, 1, 31).unwrap());
    let dec_31_2026 = rewind_cycle_date(31, jan_31_2027, Cadence::Monthly).unwrap();
    assert_eq!(dec_31_2026, CivilDate::new(2026, 12, 31).unwrap());

    // Leap year monthly anchor_day = 31: 2028-03-31 -> 2028-02-29 -> 2028-01-31
    let mar_31_2028 = CivilDate::new(2028, 3, 31).unwrap();
    let feb_29_2028 = rewind_cycle_date(31, mar_31_2028, Cadence::Monthly).unwrap();
    assert_eq!(feb_29_2028, CivilDate::new(2028, 2, 29).unwrap());
    assert_eq!(
        rewind_cycle_date(31, feb_29_2028, Cadence::Monthly).unwrap(),
        CivilDate::new(2028, 1, 31).unwrap()
    );

    // Quarterly: 2027-04-30 -> 2027-01-31, 2027-02-28 -> 2026-11-30
    assert_eq!(
        rewind_cycle_date(31, CivilDate::new(2027, 4, 30).unwrap(), Cadence::Quarterly).unwrap(),
        CivilDate::new(2027, 1, 31).unwrap()
    );
    assert_eq!(
        rewind_cycle_date(31, feb_28_2027, Cadence::Quarterly).unwrap(),
        CivilDate::new(2026, 11, 30).unwrap()
    );

    // Semiannual: 2028-02-29 -> 2027-08-31
    assert_eq!(
        rewind_cycle_date(31, feb_29_2028, Cadence::Semiannual).unwrap(),
        CivilDate::new(2027, 8, 31).unwrap()
    );

    // Yearly: 2029-02-28 (anchor 31) -> 2028-02-29 -> 2027-02-28
    let feb_28_2029 = CivilDate::new(2029, 2, 28).unwrap();
    assert_eq!(
        rewind_cycle_date(31, feb_28_2029, Cadence::Yearly).unwrap(),
        feb_29_2028
    );
    assert_eq!(
        rewind_cycle_date(31, feb_29_2028, Cadence::Yearly).unwrap(),
        feb_28_2027
    );

    // Reject invalid anchor_day
    assert_eq!(
        rewind_cycle_date(0, mar_31_2027, Cadence::Monthly),
        Err(LedgerError::InvalidAnchorDay)
    );
    assert_eq!(
        rewind_cycle_date(32, mar_31_2027, Cadence::Monthly),
        Err(LedgerError::InvalidAnchorDay)
    );

    // Reject year underflow below 1970, while allowing 1970-02 -> 1970-01
    assert_eq!(
        rewind_cycle_date(15, CivilDate::new(1970, 2, 15).unwrap(), Cadence::Monthly),
        Ok(CivilDate::new(1970, 1, 15).unwrap())
    );
    assert_eq!(
        rewind_cycle_date(15, CivilDate::new(1970, 1, 15).unwrap(), Cadence::Monthly),
        Err(LedgerError::InvalidDate)
    );
    assert_eq!(
        rewind_cycle_date(15, CivilDate::new(1970, 3, 15).unwrap(), Cadence::Quarterly),
        Err(LedgerError::InvalidDate)
    );
    assert_eq!(
        rewind_cycle_date(15, CivilDate::new(1970, 12, 15).unwrap(), Cadence::Yearly),
        Err(LedgerError::InvalidDate)
    );
}

#[test]
fn sgt_date_and_hour_from_unix_secs_handles_boundaries_and_overflow() {
    // 2027-01-01T16:30:00Z (1798821000) -> 2027-01-02, hour 0
    assert_eq!(
        sgt_date_and_hour_from_unix_secs(1_798_821_000),
        Ok((CivilDate::new(2027, 1, 2).unwrap(), 0))
    );

    // 2027-01-01T01:05:00Z (1798765500) -> 2027-01-01, hour 9
    assert_eq!(
        sgt_date_and_hour_from_unix_secs(1_798_765_500),
        Ok((CivilDate::new(2027, 1, 1).unwrap(), 9))
    );

    // Epoch boundary in SGT: -28800 is 1970-01-01 00:00:00 SGT
    assert_eq!(
        sgt_date_and_hour_from_unix_secs(-28_800),
        Ok((CivilDate::new(1970, 1, 1).unwrap(), 0))
    );
    assert_eq!(
        sgt_date_and_hour_from_unix_secs(-28_801),
        Err(LedgerError::InvalidDate)
    );

    // Overflow in checked_add(28_800) and out-of-range i64::MIN
    assert_eq!(
        sgt_date_and_hour_from_unix_secs(i64::MAX),
        Err(LedgerError::ArithmeticOverflow)
    );
    assert_eq!(
        sgt_date_and_hour_from_unix_secs(i64::MIN),
        Err(LedgerError::InvalidDate)
    );
}

#[test]
fn format_utc_rfc3339_handles_epoch_leap_day_and_bounds() {
    assert_eq!(format_utc_rfc3339(0), "1970-01-01T00:00:00Z");
    assert_eq!(format_utc_rfc3339(-1), "1970-01-01T00:00:00Z");
    assert_eq!(format_utc_rfc3339(1_709_208_345), "2024-02-29T12:05:45Z");
    assert_eq!(format_utc_rfc3339(1_775_091_600), "2026-04-02T01:00:00Z");
    assert_eq!(format_utc_rfc3339(253_402_300_799), "9999-12-31T23:59:59Z");
    assert_eq!(format_utc_rfc3339(253_402_300_800), "9999-12-31T23:59:59Z");
    assert_eq!(format_utc_rfc3339(i64::MIN), "1970-01-01T00:00:00Z");
    assert_eq!(format_utc_rfc3339(i64::MAX), "9999-12-31T23:59:59Z");
}

#[test]
fn ledger_error_implements_display_and_error() {
    let err: &dyn std::error::Error = &LedgerError::ArithmeticOverflow;
    assert!(!err.to_string().is_empty());
}

#[test]
fn sgt_date_from_utc_rfc3339_handles_rollover_fractional_seconds_and_overflow() {
    // 15:59:59Z stays same SGT day; 16:00:00Z rolls over to next SGT day (including leap day).
    assert_eq!(
        sgt_date_from_utc_rfc3339("2024-02-28T15:59:59Z"),
        Ok(CivilDate::new(2024, 2, 28).unwrap())
    );
    assert_eq!(
        sgt_date_from_utc_rfc3339("2024-02-28T16:00:00Z"),
        Ok(CivilDate::new(2024, 2, 29).unwrap())
    );
    assert_eq!(
        sgt_date_from_utc_rfc3339("2024-02-29T16:00:00.999Z"),
        Ok(CivilDate::new(2024, 3, 1).unwrap())
    );
    assert_eq!(
        sgt_date_from_utc_rfc3339("9999-12-31T15:59:59Z"),
        Ok(CivilDate::new(9999, 12, 31).unwrap())
    );
    // Overflow past 9999-12-31 in SGT returns InvalidDate.
    assert!(sgt_date_from_utc_rfc3339("9999-12-31T16:00:00Z").is_err());
    assert!(sgt_date_from_utc_rfc3339("not-a-date").is_err());
}

#[test]
fn cadence_same_bill_keys_clamps_bounds_and_covers_windows() {
    let jan_1970 = CivilDate::new(1970, 1, 15).unwrap();
    assert_eq!(Cadence::Monthly.same_bill_keys(jan_1970), vec!["1970-01"]);
    assert_eq!(
        Cadence::Quarterly.same_bill_keys(jan_1970),
        vec!["1970-01", "1970-02", "1970-03"]
    );
    let dec_9999 = CivilDate::new(9999, 12, 15).unwrap();
    assert_eq!(
        Cadence::Quarterly.same_bill_keys(dec_9999),
        vec!["9999-10", "9999-11", "9999-12"]
    );
}
