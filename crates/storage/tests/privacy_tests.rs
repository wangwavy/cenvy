//! What is left behind once somebody erases their data, and for how long PayNow details are kept.
use ledger_core::{Cadence, CivilDate, LedgerEntry, LedgerEntryKind, PlanStatus, RoundingMode};
use paynow_qr::PayNowProxy;
use storage::{
    CenvyRepository, CreatePlanInput, PlanPatch, ProxyCipher, SqlExecutor, SqliteExecutor,
    run_migrations,
};

const NOW: &str = "2027-01-01T00:00:00Z";

async fn repo_with_plan(exec: SqliteExecutor) -> CenvyRepository<SqliteExecutor> {
    run_migrations(&exec).await.expect("migrations");
    let repo = CenvyRepository::new(exec, ProxyCipher::from_raw_key(&[7; 32]));
    repo.create_plan(&CreatePlanInput {
        id: "p".to_owned(),
        chat_id: "10".to_owned(),
        chat_title: None,
        name: "Music".to_owned(),
        host_user_id: "10".to_owned(),
        proxy: PayNowProxy::parse("91234567").expect("proxy"),
        total_cents: 1_000,
        cadence: Cadence::Monthly,
        anchor_day: 1,
        rounding_mode: RoundingMode::HostSafeCeil,
        host_participates: false,
        split_seats: None,
        reminder_days: vec![3],
        next_bill_date: CivilDate::new(2027, 2, 1).expect("date"),
        now_iso: NOW.to_owned(),
    })
    .await
    .expect("plan");
    repo
}

#[tokio::test]
async fn an_erased_name_is_gone_from_the_files_too() {
    let dir = std::env::temp_dir().join(format!("cenvy-erase-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("cenvy.db");
    let repo = repo_with_plan(SqliteExecutor::open_file(&path).expect("open")).await;
    let name = "Zebediah Quux";
    repo.upsert_user("20", name, Some("zebediah_q"), Some(true), None, NOW)
        .await
        .expect("user");

    let files_hold_name = || {
        std::fs::read_dir(&dir).expect("dir").any(|file| {
            let bytes = std::fs::read(file.expect("file").path()).expect("read");
            let text = String::from_utf8_lossy(&bytes).to_lowercase();
            text.contains("zebediah")
        })
    };
    assert!(files_hold_name());
    repo.forget_user("20", NOW).await.expect("forget");
    assert!(!files_hold_name());
    drop(repo);
    std::fs::remove_dir_all(&dir).expect("clean up");
}

#[tokio::test]
async fn paynow_details_of_an_archived_plan_go_once_nobody_owes() {
    let repo = repo_with_plan(SqliteExecutor::open_in_memory().expect("open")).await;
    let owe = |id: &str, amount_cents: i64| LedgerEntry {
        id: id.to_owned(),
        plan_id: "p".to_owned(),
        cycle_id: None,
        member_user_id: "20".to_owned(),
        kind: LedgerEntryKind::Adjustment,
        amount_cents,
        note: None,
        actor_user_id: "10".to_owned(),
        created_at: NOW.to_owned(),
    };
    let has_paynow = || async {
        let sql = "SELECT paynow_proxy_enc != '' FROM plans";
        let row = repo.executor().query_one(sql, &[]).await.expect("query");
        row.expect("row").get_i64(0).expect("flag") == 1
    };
    repo.purge_expired(NOW, NOW).await.expect("purge");
    assert!(has_paynow().await, "the plan is still in use");

    let archive = PlanPatch {
        status: Some(PlanStatus::Archived),
        ..PlanPatch::default()
    };
    repo.update_plan("p", &archive, NOW).await.expect("archive");
    repo.append_ledger_entry(&owe("a", 500)).await.expect("owe");
    repo.purge_expired(NOW, NOW).await.expect("purge");
    assert!(has_paynow().await, "someone still has to pay");

    repo.append_ledger_entry(&owe("b", -500))
        .await
        .expect("pay");
    repo.purge_expired(NOW, "2026-12-31T00:00:00Z")
        .await
        .expect("purge");
    assert!(has_paynow().await, "it was archived too recently");
    repo.purge_expired(NOW, NOW).await.expect("purge");
    assert!(!has_paynow().await);
    assert_eq!(repo.latest_paynow_of_host("10").await, Ok(None));
}
