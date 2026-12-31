// 舊版助手寫的帳號庫與備份，換了資料庫套件（rusqlite／SQLite）之後照樣開得起來、讀得到、還原得了。
// `fixtures/accounts-v0.1.1.bin`、`fixtures/backup-v0.1.1.bin` 是 v0.1.1（rusqlite 0.41.1、SQLite 3.54.1）用最下面的 `write_fixtures`
// 寫的，內容全是假的。副檔名不用 .db：.gitignore 擋掉所有 .db，真的帳號庫才不會誤進 repo
use std::path::{Path, PathBuf};

use lam::model::{DEFAULT_GROUP, Goal, Group, Lifecycle, RankSnapshot, RankState, SessionStatus, StatusSnapshot};
use lam::store::{AccountRow, PhoneDevice, Session, Store, read_backup};
use lam::vault::Sealed;

const T0: i64 = 1_790_000_000_000;
const ALT_GROUP: i64 = 2;
const USAGE: i64 = 1;
const CITY: i64 = 2;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

/// 不是真的密文：0–255 每個位元組都有，長度可以超過一頁（4096）
fn sealed(key: &str, len: usize) -> Sealed {
    Sealed { key: Some(key.into()), data: (0..=255u8).cycle().take(len).collect() }
}

/// 備份當時的三筆：每欄都有值的、幾乎都空的、封存的
fn rows() -> Vec<AccountRow> {
    let mut full = AccountRow::new("a-full".into(), "主號 🎮 \"引號\" 'x'".into(), Lifecycle::Active, T0);
    full.nickname_auto = true;
    full.lock_reason = Some("借給朋友".into());
    full.custom_fields = [(USAGE, "主力上分".to_string()), (CITY, "台北市".to_string())].into();
    full.riot_id = Some("Main#TW2".into());
    full.region = Some("TW2".into());
    full.login_name = Some("main-login".into());
    full.password_enc = Some(sealed("k-password", 45));
    full.group_id = ALT_GROUP;
    full.pinned = true;
    full.notes = "第一行\n第二行\t結尾".into();
    full.opgg_url = Some("https://example.com/main".into());
    full.goal_solo = Some(Goal { tier: "DIAMOND".into(), division: Some("IV".into()), lp: Some(50) });
    full.rank_solo = RankSnapshot {
        state: RankState::Ranked,
        tier: Some("EMERALD".into()),
        division: Some("II".into()),
        lp: Some(73),
        wins: Some(120),
        losses: Some(98),
        synced_at: Some(T0 - 1),
        ..Default::default()
    };
    full.status = StatusSnapshot {
        level: Some(312),
        blue_essence: Some(i64::from(i32::MAX) + 1),
        warnings: Some(vec!["警告".into()]),
        ..Default::default()
    };
    full.session = Some(Session {
        blob_enc: sealed("k-login", 9000),
        puuid: "p-main".into(),
        captured_at: T0,
        last_verified_at: Some(T0 + 1),
        status: SessionStatus::Linked,
    });
    full.last_used_at = Some(T0 + 2);
    let empty = AccountRow::new("b-empty".into(), "副號".into(), Lifecycle::Active, T0 + 3);
    let mut archived = AccountRow::new("c-archived".into(), "舊帳號".into(), Lifecycle::Archived, T0 + 4);
    archived.password_enc = Some(sealed("k-archived", 28));
    vec![full, empty, archived]
}

/// 備份之後又改過的：現在的資料
fn rows_now() -> Vec<AccountRow> {
    let mut rows = rows();
    rows[0].notes = "備份之後改的".into();
    rows[0].updated_at = T0 + 10;
    rows.pop();
    rows
}

fn phone() -> PhoneDevice {
    PhoneDevice {
        id: "phone-1".into(),
        name: "手機".into(),
        credential_id: vec![0, 1, 2, 255],
        public_key: vec![7; 91],
        sign_count: 3,
        created_at: T0,
        last_used_at: Some(T0 + 5),
    }
}

#[track_caller]
fn assert_rows(mut got: Vec<AccountRow>, want: Vec<AccountRow>) {
    got.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(format!("{got:#?}"), format!("{want:#?}"));
}

/// 舊版寫的帳號庫（複本）
fn old_store(dir: &Path) -> Store {
    let path = dir.join("accounts.db");
    std::fs::copy(fixture("accounts-v0.1.1.bin"), &path).unwrap();
    Store::open_with(&path, false).unwrap()
}

#[test]
fn a_database_written_by_v0_1_1_opens_with_every_value_intact_and_takes_new_writes() {
    let dir = tempfile::tempdir().unwrap();
    let store = old_store(dir.path());
    assert_rows(store.list().unwrap(), rows_now());
    let groups = [(DEFAULT_GROUP, "預設"), (ALT_GROUP, "副號")].map(|(id, name)| Group { id, name: name.into() });
    assert_eq!(store.groups().unwrap(), groups);
    let fields: Vec<_> = store.fields().unwrap().into_iter().map(|f| (f.id, f.name)).collect();
    assert_eq!(fields, [(USAGE, "用途".to_string()), (CITY, "縣市".to_string())]);
    assert_eq!(store.meta("note").unwrap().as_deref(), Some("小狀態"));
    assert_eq!(store.auth_token_created_at("token-hash").unwrap(), Some(T0));
    assert_eq!(store.phone_devices().unwrap(), [phone()]);
    assert_eq!(store.phone_session_device("session-hash", T0).unwrap().as_deref(), Some("phone-1"));

    // 名稱重複認得出來，不當成資料庫錯誤
    assert_eq!(store.create_group("副號"), Ok(None));
    assert_eq!(store.rename_group(ALT_GROUP, "預設"), Ok(false));
    assert_eq!(store.create_field("用途"), Ok(None));
    assert_eq!(store.rename_field(CITY, "用途"), Ok(false));

    // 寫得進去、重開還在，寫出來的備份跟資料庫一樣
    let mut want = rows_now();
    want[1].notes = "新版寫的".into();
    store.save(&want[1]).unwrap();
    store.checkpoint().unwrap();
    let backup = dir.path().join("daily.db");
    store.backup_to(&backup).unwrap();
    drop(store);
    let store = Store::open_with(&dir.path().join("accounts.db"), false).unwrap();
    assert_rows(store.list().unwrap(), want);
    assert_eq!(store.same_content_as(&backup), Ok(true));
}

#[test]
fn a_backup_written_by_v0_1_1_previews_and_restores() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = old_store(dir.path());
    let backup = dir.path().join("backup.db");
    std::fs::copy(fixture("backup-v0.1.1.bin"), &backup).unwrap();
    assert_rows(read_backup(&backup).unwrap(), rows());
    assert_eq!(store.same_content_as(&backup), Ok(false));

    store.restore_from(&backup).unwrap();
    drop(store);
    let store = Store::open_with(&dir.path().join("accounts.db"), false).unwrap();
    assert_rows(store.list().unwrap(), rows());
    // 助手自己的狀態不跟著備份回去；欄位 id 不重用
    assert_eq!(store.meta("note").unwrap().as_deref(), Some("小狀態"));
    assert_eq!(store.phone_devices().unwrap(), [phone()]);
    assert_eq!(store.create_field("新欄位"), Ok(Some(CITY + 1)));
}

/// 做 fixtures 用的，平常不跑。要留另一個版本寫的資料時，在那個版本的程式上跑：
/// `cargo test --test old_data -- --ignored`，再把檔名裡的版本改掉
#[test]
#[ignore = "會覆寫 fixtures"]
fn write_fixtures() {
    let dir = tempfile::tempdir().unwrap();
    let (db, backup) = (dir.path().join("accounts.db"), dir.path().join("backup.db"));
    let store = Store::open(&db).unwrap();
    assert_eq!(store.create_group("副號"), Ok(Some(ALT_GROUP)));
    assert_eq!(store.create_field("用途"), Ok(Some(USAGE)));
    assert_eq!(store.create_field("縣市"), Ok(Some(CITY)));
    for row in rows() {
        store.save(&row).unwrap();
    }
    store.backup_to(&backup).unwrap();
    store.save(&rows_now()[0]).unwrap();
    store.delete("c-archived").unwrap();
    store.set_meta("note", Some("小狀態")).unwrap();
    store.add_auth_token("token-hash", T0).unwrap();
    store.add_phone_device(&phone()).unwrap();
    store.add_phone_session("session-hash", "phone-1", T0, i64::MAX).unwrap();
    store.checkpoint().unwrap();
    drop(store);
    std::fs::copy(&db, fixture("accounts-v0.1.1.bin")).unwrap();
    std::fs::copy(&backup, fixture("backup-v0.1.1.bin")).unwrap();
}
