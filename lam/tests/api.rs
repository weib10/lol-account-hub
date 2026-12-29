// 驗收情境：從管理頁會打的 HTTP API 進入，外部世界換成 fakes，只驗證使用者看得到的結果。
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use lam::app::{App, Deps};
use lam::fakes::{self, FakeClock, FakeKeystore, FakeOs, FakeRiot, identity};
use lam::model::{Decay, RankValue};
use lam::platform::{
    ClientState, LeaguePatch, LeagueSettings, LeagueState, PatchError, PresenceResult, RankedStats, VoiceSettings,
};
use serde_json::{Value, json};
use tower::ServiceExt;

const PORT: u16 = 41739;
const T0: i64 = 1_790_000_000_000;

struct H {
    app: Arc<App>,
    router: Router,
    riot: Arc<FakeRiot>,
    os: Arc<FakeOs>,
    clock: Arc<FakeClock>,
    dir: tempfile::TempDir,
    token: String,
}

fn build(dir: tempfile::TempDir) -> H {
    let riot = Arc::new(FakeRiot::default());
    let os = Arc::new(FakeOs::default());
    let clock = Arc::new(FakeClock(AtomicI64::new(T0)));
    let app = App::new(Deps {
        riot: riot.clone(),
        os: os.clone(),
        keystore: Arc::new(FakeKeystore),
        clock: clock.clone(),
        timing: fakes::fast_timing(),
        data_dir: dir.path().to_path_buf(),
    })
    .unwrap();
    let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
    let token = app.redeem_bootstrap_code(&code).unwrap();
    let router = lam::api::router(app.clone(), PORT);
    H { app, router, riot, os, clock, dir, token }
}

fn h() -> H {
    build(tempfile::tempdir().unwrap())
}

#[tokio::test]
async fn an_account_lock_preserves_credentials_and_blocks_switch_open_and_link() {
    let h = h();
    h.unlock().await;
    let id = h.linked("SyntheticLocked", "synthetic-lock-id", b"synthetic-lock-session").await;
    h.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": "synthetic-password" }))).await;
    let path = format!("/api/accounts/{id}");
    h.ok("PATCH", &path, Some(json!({ "lock_reason": "等改名" }))).await;
    h.riot.s().calls.clear();
    assert_eq!(h.call("POST", "/api/switch", Some(json!({ "account_id": id }))).await.0, StatusCode::CONFLICT);
    assert_eq!(h.call("POST", "/api/link", Some(json!({ "account_id": id }))).await.0, StatusCode::CONFLICT);
    assert!(h.riot.s().calls.is_empty(), "locked requests must not touch the client");
    let other = h.create(json!({ "nickname": "SyntheticDestination" })).await;
    assert_eq!(h.call("POST", "/api/link", Some(json!({ "account_id": other }))).await.0, StatusCode::CONFLICT);
    h.ok("PATCH", &path, Some(json!({ "notes": "仍可補充備註" }))).await;
    let a = h.account(&id).await;
    assert_eq!(a["has_password"], true);
    assert_eq!(a["session"], "Linked");
    let h = h.restart();
    h.unlock().await;
    assert_eq!(h.account(&id).await["lock_reason"], "等改名");
    h.ok("PATCH", &path, Some(json!({ "lock_reason": null, "expect": { "lock_reason": "等改名" } }))).await;
    h.ok("POST", "/api/link", Some(json!({ "account_id": id }))).await;
}

#[tokio::test]
async fn a_running_switch_cannot_be_silently_locked_mid_flight() {
    let h = h();
    h.unlock().await;
    let id = h.linked("SyntheticBusy", "synthetic-busy-id", b"synthetic-busy-session").await;
    {
        let mut state = h.riot.s();
        state.signed_in = None;
        state.shutdown_delay = Duration::from_millis(100);
    }
    h.ok("POST", "/api/switch", Some(json!({ "account_id": id }))).await;
    let (status, _) = h.call("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "lock_reason": "先別開" }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    h.wait_job().await;
    assert_eq!(h.account(&id).await["lock_reason"], Value::Null);
}

/// 這個檔（資料庫或備份）裡這筆的密碼、登入狀態，用 `dir` 裡的金鑰圈解得開嗎
fn readable(dir: &std::path::Path, file: &std::path::Path, id: &str) -> (bool, bool) {
    let keys = lam::vault::Keys::load(dir, Arc::new(FakeKeystore)).unwrap();
    let rows = lam::store::read_backup(file).unwrap();
    let a = rows.iter().find(|a| a.id == id).unwrap();
    (
        a.password_enc.as_ref().is_some_and(|s| keys.open(s).is_ok()),
        a.session.as_ref().is_some_and(|s| keys.open(&s.blob_enc).is_ok()),
    )
}

/// 部署前複製的資料夾（旁邊的 `<資料夾>-backup-<時間>`，見 tools/deploy-lam.ps1）也是手上的東西。腳本不複製金鑰檔，
/// 複本裡的密文要用資料夾裡的金鑰圈才解得開：永久刪除之後，複本的主檔與它 backups 裡這筆的密碼與登入都解不開，別筆照樣解得開。
#[tokio::test]
async fn deleting_an_account_leaves_nothing_in_the_deploy_copies_that_opens_its_credentials() {
    fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let target = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                copy_tree(&e.path(), &target);
            } else if e.file_name() != lam::vault::KEYRING_FILE {
                std::fs::copy(e.path(), target).unwrap();
            }
        }
    }
    struct RemoveOnDrop(std::path::PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let h = h();
    h.unlock().await;
    let gone = h.linked("SyntheticGone", "synthetic-gone", b"synthetic-gone-session").await;
    h.ok("PUT", &format!("/api/accounts/{gone}/password"), Some(json!({ "password": "synthetic-pw" }))).await;
    let kept = h.create(json!({ "nickname": "SyntheticKept", "password": "synthetic-kept-pw" })).await;

    let data = h.dir.path().to_path_buf();
    let name = data.file_name().unwrap().to_string_lossy().into_owned();
    let copy = data.with_file_name(format!("{name}-backup-20261109-000000"));
    let _cleanup = RemoveOnDrop(copy.clone());
    copy_tree(&data, &copy);
    assert!(!copy.join(lam::vault::KEYRING_FILE).exists());
    let copied_db = copy.join("accounts.db");
    assert_eq!(readable(&data, &copied_db, &gone), (true, true), "the copy opens with the folder's keyring");

    h.ok("POST", &format!("/api/accounts/{gone}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    assert_eq!(readable(&data, &copied_db, &gone), (true, true), "archiving destroys nothing");
    h.ok("DELETE", &format!("/api/accounts/{gone}"), None).await;

    assert_eq!(readable(&data, &copied_db, &gone), (false, false), "nothing in the folder opens the copy any more");
    assert_eq!(readable(&data, &copied_db, &kept), (true, false), "other accounts still open");
    for b in std::fs::read_dir(copy.join("backups")).unwrap() {
        let p = b.unwrap().path();
        if p.extension().is_some_and(|e| e == "db") {
            assert_eq!(readable(&data, &p, &gone), (false, false), "{}", p.display());
        }
    }
}

/// 還原換掉了每一筆保存的登入：之前「磁碟上的登入檔是從這筆保存的登入自動登入出來的」這個判斷不再成立。
/// 不然還原後按「開啟 LoL」（已是這筆 → 重存）會拿一份不能自動登入的檔（手動登入沒勾保持登入）蓋掉還原回來的可用登入（旅程 seed 12 I9）
#[tokio::test]
async fn restoring_a_backup_does_not_let_an_unverified_client_file_replace_the_restored_login() {
    let h = h();
    h.unlock().await;
    let a = h.linked("SyntheticAlpha", "synthetic-alpha", b"synthetic-alpha-session").await;
    h.ok("POST", "/api/import", Some(json!({ "text": "SyntheticOther\tsynthetic-other" }))).await;
    let backups = h.ok("GET", "/api/backups", None).await;
    let snapshot = backups.as_array().unwrap().iter().find(|b| b["label"] == "before-import").unwrap()["name"]
        .as_str()
        .unwrap()
        .to_string();
    {
        // 手動登入、沒勾保持登入：客戶端顯示已登入，但這份檔寫回去不會自動登入
        let mut s = h.riot.s();
        s.running = true;
        s.session_file = Some(b"synthetic-manual".to_vec());
        s.signed_in = Some(identity("synthetic-alpha", "SyntheticAlpha#TW2"));
    }
    h.ok("POST", "/api/link", Some(json!({ "account_id": a }))).await;
    // 還原回連結手動登入之前：保存的又是可用的那份
    h.ok("POST", &format!("/api/backups/{snapshot}/restore"), None).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    h.riot.s().running = false;
    h.riot.s().signed_in = None;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(h.riot.s().session_file.as_deref(), Some(&b"synthetic-alpha-session"[..]), "{job}");
    assert_eq!(job["stage"], "Done", "{job}");
}

/// 背景監看（助手每 5 秒叫一次 `watch_client`）：客戶端登入、登出時通知分頁，之後讀狀態就是新的目前帳號；沒變就不通知
#[tokio::test]
async fn the_background_watch_notifies_tabs_only_when_the_client_login_changes() {
    let h = h();
    h.unlock().await;
    let id = h.linked("SyntheticWatch", "synthetic-watch-id", b"synthetic-watch-session").await;
    let mut events = h.app.subscribe();
    let mut notified = || {
        let mut n = 0;
        while let Ok(e) = events.try_recv() {
            n += usize::from(matches!(e, lam::app::Event::Status));
        }
        n
    };
    h.app.watch_client();
    assert_eq!(notified(), 1, "the first look always tells the tabs");
    assert_eq!(h.ok("GET", "/api/status", None).await["current_account_id"], id.as_str());
    h.app.watch_client();
    h.app.watch_client();
    assert_eq!(notified(), 0, "nothing changed, nothing sent");

    h.riot.s().signed_in = None;
    h.app.watch_client();
    assert_eq!(notified(), 1, "signing out is a change");
    let status = h.ok("GET", "/api/status", None).await;
    assert_eq!(status["current_account_id"], Value::Null);
    assert_ne!(status["client"], "signed_in");

    h.riot.sign_in_with(b"synthetic-watch-session");
    h.app.watch_client();
    assert_eq!(notified(), 1, "signing back in is a change");
    assert_eq!(h.ok("GET", "/api/status", None).await["current_account_id"], id.as_str());
}

/// 封存與復原兩個方向都不動密碼與快速登入，所以鎖著也能做；復原後密碼照樣能複製、快速登入照樣能切
#[tokio::test]
async fn archiving_and_restoring_keeps_the_password_and_quick_login_without_unlocking() {
    let h = h();
    h.unlock().await;
    let id = h.linked("SyntheticOwn", "synthetic-own", b"synthetic-own-session").await;
    h.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": "synthetic-own-pw" }))).await;
    let path = format!("/api/accounts/{id}/lifecycle");

    h.ok("POST", "/api/lock", None).await;
    let v = h.ok("POST", &path, Some(json!({ "to": "Archived" }))).await;
    assert_eq!(
        (v["lifecycle"].as_str(), v["has_password"].clone(), v["session"].clone()),
        (Some("Archived"), json!(true), json!("Linked"))
    );
    let v = h.ok("POST", &path, Some(json!({ "to": "Active" }))).await;
    assert_eq!(
        (v["lifecycle"].as_str(), v["has_password"].clone(), v["session"].clone()),
        (Some("Active"), json!(true), json!("Linked"))
    );

    h.unlock().await;
    h.ok("POST", &format!("/api/accounts/{id}/copy"), Some(json!({ "field": "password" }))).await;
    assert_eq!(h.os.s().clipboard, Some(("synthetic-own-pw".into(), true)));
    h.riot.s().signed_in = None;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": id }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(&b"synthetic-own-session"[..]));
}

/// 還原一定要帶預覽 token：沒帶（或 body 是空的物件）就拒絕，資料不動
#[tokio::test]
async fn restoring_without_a_preview_token_is_refused() {
    let h = h();
    h.unlock().await;
    h.create(json!({ "nickname": "SyntheticKept" })).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "SyntheticImported\tsynthetic-no-token" }))).await;
    let backups = h.ok("GET", "/api/backups", None).await;
    let name =
        backups.as_array().unwrap().iter().find(|b| b["label"] == "before-import").unwrap()["name"].as_str().unwrap();
    let before = h.ok("GET", "/api/accounts", None).await;
    let path = format!("/api/backups/{name}/restore");
    for body in [None, Some(json!({}))] {
        let (status, v) = h.call_once("POST", &path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert!(v["error"].as_str().unwrap().contains("預覽"), "{v}");
    }
    assert_eq!(h.ok("GET", "/api/accounts", None).await, before);
}

/// 使用者花時間閱讀差異，不代表資料被改動：預覽之後時間過去，預覽 token 照樣能還原
#[tokio::test]
async fn a_backup_can_be_restored_after_time_passes_since_preview() {
    let h = h();
    h.unlock().await;
    let id = h.linked("SyntheticKept", "synthetic-kept", b"synthetic-kept-session").await;
    h.ok("POST", "/api/import", Some(json!({ "text": "SyntheticOther\tsynthetic-time-preview" }))).await;
    let backups = h.ok("GET", "/api/backups", None).await;
    let name =
        backups.as_array().unwrap().iter().find(|b| b["label"] == "before-import").unwrap()["name"].as_str().unwrap();
    h.clock.advance(2000);
    let preview = h.ok("GET", &format!("/api/backups/{name}/preview"), None).await;
    assert_eq!(preview["removed"], 1, "{preview}");

    h.clock.advance(5000);
    h.ok("POST", &format!("/api/backups/{name}/restore"), Some(json!({ "preview_token": preview["token"] }))).await;
    assert_eq!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().len(), 1);
    let restored = h.account(&id).await;
    assert_eq!((restored["lifecycle"].as_str(), restored["session"].as_str()), (Some("Active"), Some("Linked")));
}

#[tokio::test]
async fn restore_preview_shows_actual_fields_and_rejects_changes_after_preview() {
    let h = h();
    h.unlock().await;
    let id = h.linked("SyntheticDiff", "synthetic-diff-id", b"synthetic-diff-session").await;
    let path = format!("/api/accounts/{id}");
    h.ok("PUT", &format!("{path}/password"), Some(json!({ "password": "synthetic-old-secret" }))).await;
    let city = h.field("縣市").await;
    h.ok(
        "PATCH",
        &path,
        Some(json!({ "notes": "備份備註", "custom_fields": { &city: "台北市" }, "lock_reason": "等改名" })),
    )
    .await;
    h.ok("POST", "/api/import", Some(json!({ "text": "SyntheticOther\tsynthetic-other-diff" }))).await;
    let snapshot = h
        .ok("GET", "/api/backups", None)
        .await
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["label"] == "before-import")
        .unwrap()["name"]
        .as_str()
        .unwrap()
        .to_string();
    h.ok(
        "PATCH",
        &path,
        Some(json!({ "notes": "目前備註", "custom_fields": { &city: "高雄市" }, "lock_reason": null })),
    )
    .await;
    h.ok("PUT", &format!("{path}/password"), Some(json!({ "password": "synthetic-new-secret" }))).await;
    let preview_path = format!("/api/backups/{snapshot}/preview");
    let restore_path = format!("/api/backups/{snapshot}/restore");
    let p = h.ok("GET", &preview_path, None).await;
    let detail = p["details"].as_array().unwrap().iter().find(|d| d["name"] == "SyntheticDiff").unwrap();
    let fields = detail["fields"].as_array().unwrap();
    let note = fields.iter().find(|d| d["field"] == "notes").unwrap();
    assert_eq!(note["before"], "目前備註");
    assert_eq!(note["after"], "備份備註");
    assert!(fields.iter().any(|d| d["field"] == "custom:縣市" && d["before"] == "高雄市" && d["after"] == "台北市"));
    assert!(fields.iter().any(|d| d["field"] == "lock_reason" && d["after"] == "等改名"));
    assert!(!p.to_string().contains("synthetic-diff-id"));
    assert!(!p.to_string().contains("synthetic-diff-session"));
    assert!(!p.to_string().contains("synthetic-old-secret"));
    assert!(!p.to_string().contains("synthetic-new-secret"));
    assert!(fields.iter().any(|d| d["field"] == "password"));
    h.ok("PATCH", &path, Some(json!({ "notes": "預覽之後有變動" }))).await;
    let (code, error) = h.call("POST", &restore_path, Some(json!({ "preview_token": p["token"] }))).await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(error["stale"], true);
    assert_eq!(h.account(&id).await["notes"], "預覽之後有變動");
    let fresh = h.ok("GET", &preview_path, None).await;
    h.ok("POST", &restore_path, Some(json!({ "preview_token": fresh["token"] }))).await;
    assert_eq!(h.account(&id).await["lock_reason"], "等改名");
}

#[tokio::test]
async fn moving_a_login_refreshes_the_sources_automatic_name_and_preserves_manual_names() {
    for (manual, destination_has_login, expected) in [
        (None, false, "未命名帳號"),
        (None, true, "login-synthetic-owner"),
        (Some("自己取的暱稱"), false, "自己取的暱稱"),
    ] {
        let h = h();
        h.unlock().await;
        let source = h
            .create(
                json!({ "nickname": manual, "riot_id": "SyntheticOwner#TEST", "login_name": "login-synthetic-owner" }),
            )
            .await;
        h.riot.register(b"synthetic-moving-login", identity("synthetic-owner", "SyntheticOwner#TEST"));
        h.riot.sign_in_with(b"synthetic-moving-login");
        h.ok("POST", "/api/link", Some(json!({ "account_id": source }))).await;
        let destination = h.create(json!({ "nickname": "SyntheticDestination", "login_name": destination_has_login.then_some("synthetic-destination-login") })).await;
        let (status, prompt) = h.call("POST", "/api/link", Some(json!({ "account_id": destination }))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(prompt["confirm"]["kind"], "displace");
        h.ok(
            "POST",
            "/api/link",
            Some(json!({ "account_id": destination, "confirmed": { "displace": prompt["confirm"]["token"] } })),
        )
        .await;

        let after = h.account(&source).await;
        assert_eq!(after["riot_id"], Value::Null);
        assert_eq!(after["nickname"], expected);
        assert_eq!(after["nickname_auto"], manual.is_none());
    }
}

#[tokio::test]
async fn automatic_nickname_follows_full_riot_id_and_can_be_overridden_or_reset() {
    let h = h();
    let id = h.create(json!({ "login_name": "synthetic-login" })).await;
    assert_eq!(h.account(&id).await["nickname"], "synthetic-login");
    let path = format!("/api/accounts/{id}");
    h.ok("PATCH", &path, Some(json!({ "riot_id": "Synthetic#TEST" }))).await;
    assert_eq!(h.account(&id).await["nickname"], "Synthetic#TEST");
    h.ok("PATCH", &path, Some(json!({ "nickname": "自己命名", "riot_id": "Changed#TEST" }))).await;
    assert_eq!(h.account(&id).await["nickname"], "自己命名");
    h.ok("PATCH", &path, Some(json!({ "nickname": "" }))).await;
    assert_eq!(h.account(&id).await["nickname"], "Changed#TEST");
    assert_eq!(h.account(&id).await["nickname_auto"], true);
    let h = h.restart();
    assert_eq!(h.account(&id).await["nickname"], "Changed#TEST");
}

#[tokio::test]
async fn custom_fields_survive_restart_and_restore_and_reject_stale_updates() {
    let h = h();
    let (city, usage) = (h.field("縣市").await, h.field("用途").await);
    let id = h.create(json!({ "nickname": "Synthetic", "custom_fields": { &city: "台北市" } })).await;
    let path = format!("/api/accounts/{id}");
    let backup = h.ok("GET", "/api/backups", None).await[0]["name"].as_str().unwrap().to_string();
    // 用匯入前快照保存這個版本，daily 之後會隨每次變更重寫。
    h.ok("POST", "/api/import", Some(json!({ "text": "Other\tsynthetic-other" }))).await;
    let snapshot = h
        .ok("GET", "/api/backups", None)
        .await
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["label"] == "before-import")
        .unwrap()["name"]
        .as_str()
        .unwrap()
        .to_string();
    h.ok("PATCH", &path, Some(json!({ "custom_fields": { &city: "高雄市", &usage: "練習" } }))).await;
    // 別處改過這一欄：擋下
    assert_eq!(
        h.call(
            "PATCH",
            &path,
            Some(json!({ "custom_fields": { &city: "新竹市" }, "expect": { "custom_fields": { &city: "台北市" } } }))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let h = h.restart();
    assert_eq!(h.account(&id).await["custom_fields"][&city], "高雄市");
    h.unlock().await;
    h.ok("POST", &format!("/api/backups/{snapshot}/restore"), None).await;
    assert_eq!(h.account(&id).await["custom_fields"], json!({ &city: "台北市" }));
    assert!(h.call("PATCH", &path, Some(json!({ "custom_fields": { &city: 42 } }))).await.0.is_client_error());
    let long = "長".repeat(1001);
    assert!(h.call("PATCH", &path, Some(json!({ "custom_fields": { &city: long } }))).await.0.is_client_error());
    assert!(!backup.is_empty());
}

#[tokio::test]
async fn shared_fields_apply_to_every_account_and_editing_one_field_leaves_the_others() {
    let h = h();
    let (city, usage) = (h.field("縣市").await, h.field("用途").await);
    let a = h.create(json!({ "nickname": "A" })).await;
    let b = h.create(json!({ "nickname": "B" })).await;
    let (pa, pb) = (format!("/api/accounts/{a}"), format!("/api/accounts/{b}"));
    h.ok("PATCH", &pa, Some(json!({ "custom_fields": { &city: "台北市", &usage: "練習" } }))).await;
    h.ok("PATCH", &pb, Some(json!({ "custom_fields": { &city: "台中市" } }))).await;

    // 就地編輯一次只送一欄、只比對那一欄：另一個分頁剛改了「用途」，改「縣市」照常成功、也不會蓋掉「用途」
    h.ok("PATCH", &pa, Some(json!({ "custom_fields": { &usage: "上分" } }))).await;
    let v = h
        .ok(
            "PATCH",
            &pa,
            Some(json!({ "custom_fields": { &city: "高雄市" }, "expect": { "custom_fields": { &city: "台北市" } } })),
        )
        .await;
    assert_eq!(v["custom_fields"], json!({ &city: "高雄市", &usage: "上分" }));
    // 沒填過的欄位，舊值是空字串；清空用空字串
    h.ok(
        "PATCH",
        &pb,
        Some(json!({ "custom_fields": { &usage: "練習" }, "expect": { "custom_fields": { &usage: "" } } })),
    )
    .await;
    h.ok("PATCH", &pb, Some(json!({ "custom_fields": { &usage: "" } }))).await;
    assert_eq!(h.account(&b).await["custom_fields"], json!({ &city: "台中市" }));

    // 改名、排序不動帳號的值；欄位清單照順序
    h.ok("PATCH", &format!("/api/fields/{city}"), Some(json!({ "name": "城市" }))).await;
    let ids = [usage.parse::<i64>().unwrap(), city.parse::<i64>().unwrap()];
    h.ok("PUT", "/api/fields/order", Some(json!({ "ids": ids }))).await;
    let fields = h.ok("GET", "/api/fields", None).await;
    assert_eq!(fields, json!([{ "id": ids[0], "name": "用途" }, { "id": ids[1], "name": "城市" }]));
    assert_eq!(h.account(&a).await["custom_fields"][&city], "高雄市");
    // 排序要剛好是全部欄位（別處剛新增過就重排）
    assert_eq!(h.call("PUT", "/api/fields/order", Some(json!({ "ids": [ids[0]] }))).await.0, StatusCode::CONFLICT);

    // 名稱重複（含非 ASCII 的大小寫）、空白、太長都擋
    assert_eq!(h.call("POST", "/api/fields", Some(json!({ "name": "城市" }))).await.0, StatusCode::CONFLICT);
    h.field("Ｒank").await;
    assert_eq!(h.call("POST", "/api/fields", Some(json!({ "name": "ｒank" }))).await.0, StatusCode::CONFLICT);
    assert!(h.call("POST", "/api/fields", Some(json!({ "name": "  " }))).await.0.is_client_error());
    assert!(h.call("POST", "/api/fields", Some(json!({ "name": "名".repeat(31) }))).await.0.is_client_error());

    // 刪欄位：所有帳號在這一欄的值一起清掉；之後送這一欄的值回 Stale（別的分頁剛刪的）
    h.ok("DELETE", &format!("/api/fields/{city}"), None).await;
    assert_eq!(h.account(&a).await["custom_fields"], json!({ &usage: "上分" }));
    assert_eq!(h.account(&b).await["custom_fields"], json!({}));
    assert_eq!(h.call("PATCH", &pa, Some(json!({ "custom_fields": { &city: "x" } }))).await.0, StatusCode::CONFLICT);
    assert_eq!(h.call("DELETE", &format!("/api/fields/{city}"), None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn field_ids_are_never_reused_even_after_restoring_an_older_backup() {
    let h = h();
    h.unlock().await;
    h.field("縣市").await;
    h.ok("POST", "/api/import", Some(json!({ "text": "Other\tsynthetic-other" }))).await;
    let snapshot = h
        .ok("GET", "/api/backups", None)
        .await
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["label"] == "before-import")
        .unwrap()["name"]
        .as_str()
        .unwrap()
        .to_string();
    // 備份之後才新增、又刪掉的欄位：它的 id 在備份裡不存在
    let later: i64 = h.field("用途").await.parse().unwrap();
    h.ok("DELETE", &format!("/api/fields/{later}"), None).await;
    // 沒有帳號填過的欄位，還原預覽也要說它會消失
    h.field("說明").await;
    let preview = h.ok("GET", &format!("/api/backups/{snapshot}/preview"), None).await;
    assert_eq!(
        preview["field_changes"],
        json!([{ "name": "說明", "action": "removed", "fields": [{ "field": "field_name", "before": "說明", "after": null }] }])
    );
    h.ok("POST", &format!("/api/backups/{snapshot}/restore"), None).await;
    let next: i64 = h.field("來源").await.parse().unwrap();
    assert!(next > later, "{next} reuses {later} after the restore");
}

#[tokio::test]
async fn at_most_30_shared_fields() {
    let h = h();
    for i in 0..30 {
        h.field(&format!("欄位{i}")).await;
    }
    assert!(h.call("POST", "/api/fields", Some(json!({ "name": "第31個" }))).await.0.is_client_error());
}

#[tokio::test]
async fn deleting_a_backup_requires_unlock_and_preserves_current_accounts() {
    let h = h();
    let id = h.create(json!({ "nickname": "Synthetic" })).await;
    let name = h.ok("GET", "/api/backups", None).await[0]["name"].as_str().unwrap().to_string();
    let path = format!("/api/backups/{name}");
    assert!(h.call("DELETE", &path, None).await.0.is_client_error());
    assert!(h.dir.path().join("backups").join(&name).exists());
    h.unlock().await;
    h.ok("DELETE", &path, None).await;
    assert!(!h.dir.path().join("backups").join(&name).exists());
    assert_eq!(h.account(&id).await["nickname"], "Synthetic");
    assert!(h.call("DELETE", "/api/backups/..%5Caccounts.db", None).await.0.is_client_error());
    assert!(!h.call("GET", &format!("{path}/preview"), None).await.0.is_success());
    h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "notes": "next change" }))).await;
    assert!(!h.ok("GET", "/api/backups", None).await.as_array().unwrap().is_empty());
}

impl H {
    fn restart(self) -> H {
        let H { app, router, riot, os, clock, dir, token } = self;
        drop(router);
        drop(app);
        let app = App::new(Deps {
            riot: riot.clone(),
            os: os.clone(),
            keystore: Arc::new(FakeKeystore),
            clock: clock.clone(),
            timing: fakes::fast_timing(),
            data_dir: dir.path().to_path_buf(),
        })
        .unwrap();
        let router = lam::api::router(app.clone(), PORT);
        H { app, router, riot, os, clock, dir, token }
    }

    async fn raw(&self, req: Request<Body>) -> (StatusCode, Value) {
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// 還原一定要帶預覽 token（跟管理頁一樣先預覽）：沒帶 body 的還原先 GET 預覽拿 token；
    /// 預覽被拒時帶空 token，讓還原照常走到它自己的檢查、回它的錯誤
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let body = match body {
            None if method == "POST" && path.starts_with("/api/backups/") && path.ends_with("/restore") => {
                let preview = format!("{}/preview", path.trim_end_matches("/restore"));
                let (_, v) = self.call_once("GET", &preview, None).await;
                Some(serde_json::json!({ "preview_token": v["token"].as_str().unwrap_or("") }))
            }
            b => b,
        };
        self.call_once(method, path, body).await
    }

    async fn call_once(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", format!("127.0.0.1:{PORT}"))
            .header("origin", format!("http://127.0.0.1:{PORT}"))
            .header("x-lam", "1")
            .header("cookie", format!("lam_token={}", self.token))
            .header("content-type", "application/json")
            .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
            .unwrap();
        self.raw(req).await
    }

    async fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, v) = self.call(method, path, body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path} -> {v}");
        v
    }

    async fn unlock(&self) {
        self.ok("POST", "/api/unlock", None).await;
    }

    async fn create(&self, body: Value) -> String {
        self.ok("POST", "/api/accounts", Some(body)).await["id"].as_str().unwrap().to_string()
    }

    /// 新增一個共用自訂欄位，回傳它的 id（帳號 `custom_fields` 的鍵）
    async fn field(&self, name: &str) -> String {
        self.ok("POST", "/api/fields", Some(json!({ "name": name }))).await["id"].as_i64().unwrap().to_string()
    }

    async fn account(&self, id: &str) -> Value {
        let list = self.ok("GET", "/api/accounts", None).await;
        list.as_array().unwrap().iter().find(|a| a["id"] == id).cloned().expect("account in list")
    }

    /// 建一筆帳號並把 `blob` 的登入狀態連結上去（模擬已設定快速登入）
    async fn linked(&self, nickname: &str, puuid: &str, blob: &[u8]) -> String {
        let riot_id = format!("{nickname}#TW2");
        let id = self.create(json!({ "nickname": nickname, "riot_id": riot_id })).await;
        self.riot.register(blob, identity(puuid, &riot_id));
        self.riot.sign_in_with(blob);
        self.ok("POST", "/api/link", Some(json!({ "account_id": id }))).await;
        id
    }

    async fn wait_job(&self) -> Value {
        for _ in 0..600 {
            let job = self.ok("GET", "/api/job", None).await;
            if ["Done", "Blocked", "Failed", "Cancelled"].contains(&job["stage"].as_str().unwrap_or("")) {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("job did not finish");
    }

    async fn wait_stage(&self, stage: &str) {
        for _ in 0..600 {
            if self.ok("GET", "/api/job", None).await["stage"] == stage {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("job never reached {stage}");
    }

    fn backup_files(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.dir.path().join("backups"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }
}

fn rank(tier: &str, div: Option<&str>, lp: i32) -> Result<Option<RankValue>, String> {
    Ok(Some(RankValue { tier: tier.into(), division: div.map(Into::into), lp, ..Default::default() }))
}

// ---- 本機安全 ----

#[tokio::test]
async fn foreign_host_origin_or_missing_cookie_is_rejected() {
    let h = h();
    let base = || {
        Request::builder()
            .method("POST")
            .uri("/api/accounts")
            .header("content-type", "application/json")
            .header("cookie", format!("lam_token={}", h.token))
    };
    let body = || Body::from(json!({ "nickname": "x" }).to_string());

    // DNS rebinding：Host 是別的網域
    let req =
        base().header("host", "evil.example:41739").header("origin", "http://evil.example:41739").header("x-lam", "1");
    assert_eq!(h.raw(req.body(body()).unwrap()).await.0, StatusCode::FORBIDDEN);
    // 其他網站發的跨站 POST
    let req = base().header("host", "127.0.0.1:41739").header("origin", "https://evil.example").header("x-lam", "1");
    assert_eq!(h.raw(req.body(body()).unwrap()).await.0, StatusCode::FORBIDDEN);
    // 少了自訂標頭（simple request 不會帶）
    let req = base().header("host", "127.0.0.1:41739").header("origin", "http://127.0.0.1:41739");
    assert_eq!(h.raw(req.body(body()).unwrap()).await.0, StatusCode::FORBIDDEN);
    // 沒有 cookie
    let req = Request::builder().uri("/api/accounts").header("host", "127.0.0.1:41739").body(Body::empty()).unwrap();
    assert_eq!(h.raw(req).await.0, StatusCode::UNAUTHORIZED);

    assert!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().is_empty(), "nothing was written");
}

/// 送出的 app.js 帶著這一版的 build（換版後舊分頁比對 /healthz 才知道要重新整理），佔位字串不留在裡面
#[tokio::test]
async fn app_js_carries_the_build_it_was_served_by() {
    let h = h();
    let req = Request::builder().uri("/app.js").header("host", "127.0.0.1:41739").body(Body::empty()).unwrap();
    let res = h.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let js = String::from_utf8(body.to_vec()).unwrap();
    assert!(js.contains(&format!("const PAGE_BUILD = {:?};", lam::BUILD)), "the build is not in app.js");
    assert!(!js.contains("\"__LAM_BUILD__\""));
}

#[tokio::test]
async fn shared_js_and_tokens_css_are_served_locally_and_phone_routes_are_404() {
    let h = h();
    for (uri, content_type, marker) in [
        ("/shared.js", "text/javascript; charset=utf-8", "export function webUrl"),
        ("/tokens.css", "text/css; charset=utf-8", "--bg:"),
    ] {
        let req = Request::builder().uri(uri).header("host", "127.0.0.1:41739").body(Body::empty()).unwrap();
        let res = h.router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        assert_eq!(res.headers()["content-type"], content_type, "{uri}");
        let body =
            String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        assert!(body.contains(marker), "{uri}");
    }
    for phone_uri in ["/m/shared.js", "/m/tokens.css"] {
        let req = Request::builder().uri(phone_uri).header("host", "127.0.0.1:41739").body(Body::empty()).unwrap();
        let res = h.router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{phone_uri}");
    }
}

#[tokio::test]
async fn bootstrap_code_is_single_use_and_expires() {
    let h = h();
    let code = h.app.issue_bootstrap_code(h.app.launcher_secret()).unwrap();
    let get = |c: &str| {
        Request::builder()
            .uri(format!("/bootstrap?code={c}"))
            .header("host", "localhost:41739")
            .body(Body::empty())
            .unwrap()
    };
    let res = h.router.clone().oneshot(get(&code)).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let cookie = res.headers()["set-cookie"].to_str().unwrap();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    assert_eq!(h.raw(get(&code)).await.0, StatusCode::FORBIDDEN, "second use");

    let late = h.app.issue_bootstrap_code(h.app.launcher_secret()).unwrap();
    h.clock.advance(61_000);
    assert_eq!(h.raw(get(&late)).await.0, StatusCode::FORBIDDEN, "expired");
    assert!(h.app.issue_bootstrap_code("wrong").is_err());

    // 失效的連結是使用者在瀏覽器裡直接看到的：回一頁說明（狀態碼照舊 403），不是一行 JSON。
    // 頁面只能用自己的 /tokens.css 與 /style.css：CSP 不准行內的 style 與 script；網址裡的 code 不放進頁面
    let res = h.router.clone().oneshot(get("synthetic-stale-code")).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(res.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(res.headers()["cache-control"], "no-store");
    assert!(res.headers().get("set-cookie").is_none());
    let page = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(page.contains("這個開啟連結已失效") && page.contains("「開啟帳號管理」捷徑"), "{page}");
    let tokens_pos = page.find(r#"<link rel="stylesheet" href="/tokens.css">"#).expect("tokens.css link missing");
    let style_pos = page.find(r#"<link rel="stylesheet" href="/style.css">"#).expect("style.css link missing");
    assert!(tokens_pos < style_pos, "tokens.css must be linked before style.css");
    // 已經授權過的分頁點這個連結就能回到清單
    assert!(page.contains(r#"<a href="/">回到帳號管理</a>"#), "{page}");
    for banned in ["<script", "<style", "style=", "synthetic-", "http://", "https://"] {
        assert!(!page.contains(banned), "the page must not contain {banned}");
    }
}

// ---- 清單、複製、保護 ----

#[tokio::test]
async fn password_is_never_returned_and_copy_requires_unlock() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "nickname": "主號", "login_name": "acc1", "password": "S3cret!pw" })).await;
    h.ok("POST", "/api/lock", None).await;

    let list = h.ok("GET", "/api/accounts", None).await.to_string();
    assert!(!list.contains("S3cret!pw"));
    assert_eq!(h.account(&id).await["has_password"], true);

    h.ok("POST", &format!("/api/accounts/{id}/copy"), Some(json!({ "field": "login_name" }))).await;
    assert_eq!(h.os.s().clipboard, Some(("acc1".into(), false)));

    let (status, _) = h.call("POST", &format!("/api/accounts/{id}/copy"), Some(json!({ "field": "password" }))).await;
    assert_eq!(status, StatusCode::LOCKED);
    h.unlock().await;
    h.ok("POST", &format!("/api/accounts/{id}/copy"), Some(json!({ "field": "password" }))).await;
    assert_eq!(h.os.s().clipboard, Some(("S3cret!pw".into(), true)), "copied as secret");

    let bare = h.create(json!({ "nickname": "沒密碼" })).await;
    let (status, v) = h.call("POST", &format!("/api/accounts/{bare}/copy"), Some(json!({ "field": "password" }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(v["error"], "未儲存密碼");
}

#[tokio::test]
async fn unlock_is_revoked_by_lock_sleep_or_15_minutes_idle() {
    let h = h();
    h.unlock().await;
    h.os.s().idle_seconds = 899;
    h.app.tick();
    assert!(h.app.is_unlocked(), "still within 15 minutes");
    h.os.s().idle_seconds = 900;
    h.app.tick();
    assert!(!h.app.is_unlocked());

    h.os.s().idle_seconds = 0;
    h.unlock().await;
    h.os.s().locked = true;
    h.app.tick();
    assert!(!h.app.is_unlocked(), "workstation locked");

    h.os.s().locked = false;
    h.unlock().await;
    h.os.s().resumed = true;
    h.app.tick();
    assert!(!h.app.is_unlocked(), "resumed from sleep");

    h.os.s().presence = PresenceResult::Cancelled;
    let (status, _) = h.call("POST", "/api/unlock", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!h.app.is_unlocked());
}

#[tokio::test]
async fn unlocking_needs_the_workstation_itself_to_be_unlocked() {
    let h = h();
    // 鎖定畫面上 Hello 要等有人回到電腦前才跳得出來：不讓請求乾等，直接說原因
    h.os.s().locked = true;
    let (status, v) = h.call("POST", "/api/unlock", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(v["error"], "電腦停在鎖定畫面，先解鎖電腦再試");
    assert_eq!(h.os.s().presence_calls, 0, "no Hello that nobody can see");

    // Hello 通過時電腦是鎖著的：這時解鎖，下一次 tick 就會鎖回，切帳會停在客戶端已關閉之後
    h.os.s().locked = false;
    h.os.s().locks_during_presence = true;
    let (status, v) = h.call("POST", "/api/unlock", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(v["error"], "電腦停在鎖定畫面，先解鎖電腦再試");
    assert_eq!(h.os.s().presence_calls, 1);
    assert!(!h.app.is_unlocked());

    h.os.s().locks_during_presence = false;
    h.os.s().locked = false;
    h.unlock().await;
    assert!(h.app.is_unlocked(), "works once the workstation is unlocked");
}

#[tokio::test]
async fn idle_lock_setting_requires_unlock_and_persists_across_restarts() {
    let h = h();
    let path = "/api/settings/idle-lock";
    let setting = Some(json!({ "idle_lock_minutes": 1440 }));
    assert_eq!(h.ok("GET", "/api/status", None).await["idle_lock_minutes"], 15);
    assert_eq!(h.call("PUT", path, setting.clone()).await.0, StatusCode::LOCKED);
    h.unlock().await;
    h.ok("PUT", "/api/settings", Some(json!({ "match_history_site": "deeplol" }))).await;
    assert_eq!(h.ok("PUT", path, setting).await["idle_lock_minutes"], 1440);
    let bad = Some(json!({ "idle_lock_minutes": 1441 }));
    assert_eq!(h.call("PUT", path, bad).await.0, StatusCode::BAD_REQUEST);
    h.os.s().idle_seconds = 86_399;
    h.app.tick();
    assert!(h.app.is_unlocked());
    h.os.s().idle_seconds = 86_400;
    h.app.tick();
    assert!(!h.app.is_unlocked());

    let h = h.restart();
    let status = h.ok("GET", "/api/status", None).await;
    assert_eq!(status["idle_lock_minutes"], 1440);
    assert_eq!(status["match_history_site"], "deeplol");
}

#[tokio::test]
async fn disabling_idle_lock_still_allows_manual_lock_and_revocation_on_lock_or_resume() {
    let h = h();
    h.unlock().await;
    h.ok("PUT", "/api/settings/idle-lock", Some(json!({ "idle_lock_minutes": 0 }))).await;
    let h = h.restart();
    let status = h.ok("GET", "/api/status", None).await;
    assert_eq!(status["idle_lock_minutes"], 0);
    assert_eq!(status["unlocked"], false);

    h.unlock().await;
    h.os.s().idle_seconds = 86_400;
    h.app.tick();
    assert!(h.app.is_unlocked());
    h.ok("POST", "/api/lock", None).await;
    assert!(!h.app.is_unlocked());

    h.unlock().await;
    h.os.s().locked = true;
    h.app.tick();
    assert!(!h.app.is_unlocked());

    h.os.s().locked = false;
    h.unlock().await;
    h.os.s().resumed = true;
    h.app.tick();
    assert!(!h.app.is_unlocked());
}

#[tokio::test]
async fn goals_reject_impossible_combinations_and_report_progress() {
    let h = h();
    let id = h.create(json!({ "nickname": "a" })).await;
    let (status, _) = h
        .call(
            "PATCH",
            &format!("/api/accounts/{id}"),
            Some(json!({ "goal_solo": { "tier": "MASTER", "division": "I" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let v = h
        .ok(
            "PATCH",
            &format!("/api/accounts/{id}"),
            Some(json!({ "goal_solo": { "tier": "GOLD", "division": "II" }, "notes": "週末打" })),
        )
        .await;
    assert_eq!(v["goal_solo"]["tier"], "GOLD");
    assert_eq!(v["goal_solo_met"], Value::Null, "rank not fetched yet");
    assert_eq!(v["rank_solo"]["state"], "NotFetched");
    let v = h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "goal_solo": null }))).await;
    assert_eq!(v["goal_solo"], Value::Null);
    assert_eq!(v["notes"], "週末打");
}

// ---- 切帳 ----

#[tokio::test]
async fn switch_restores_target_session_and_verifies_identity() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().calls.clear();

    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.riot.calls(), ["shutdown", "write", "launch", "open"], "LoL is opened after verifying identity");
    assert_eq!(h.riot.s().signed_in.as_ref().unwrap().puuid, "puuid-b");
    let status = h.ok("GET", "/api/status", None).await;
    assert_eq!(status["current_account_id"], b.as_str());
    assert!(h.account(&b).await["last_used_at"].is_i64());

    // 再切回去：沒有圖片辨識、沒有輸入密碼，只靠保存的登入狀態
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    assert_eq!(h.riot.s().signed_in.as_ref().unwrap().puuid, "puuid-a");
}

#[tokio::test]
async fn already_signed_in_target_opens_league_without_restart() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().calls.clear();
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    assert_eq!(h.riot.calls(), ["open"]);
    assert_eq!(h.ok("GET", "/api/status", None).await["league_open"], true, "marked open right away (S32)");
}

/// 解鎖後才起的工作途中被鎖：照舊停下來說沒有保存，不因為 S34 默默只開 LoL（「更新快速登入」不能看起來成功了卻沒修好）
#[tokio::test]
async fn a_job_started_unlocked_and_locked_midway_does_not_pretend_to_have_saved() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().calls.clear();
    // 工作先停在「啟動中，等它一下」，這段期間被鎖，之後客戶端才回報登入的是這筆
    h.riot.s().client_override = Some(ClientState::Starting);
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    h.app.lock();
    h.riot.s().client_override = None;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Cancelled", "{job}");
    assert!(job["message"].as_str().unwrap().contains("沒有保存"), "{job}");
    assert!(h.riot.calls().is_empty(), "LoL is not opened: {:?}", h.riot.calls());
}

#[tokio::test]
async fn switching_is_blocked_while_queueing_selecting_or_in_game() {
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().calls.clear();
    for phase in ["Matchmaking", "ReadyCheck", "ChampSelect", "InProgress", "Reconnect"] {
        h.riot.s().league = LeagueState::Phase(phase.into());
        h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
        let job = h.wait_job().await;
        assert_eq!(job["stage"], "Blocked", "{phase}");
        // 遊戲本體已經關掉（fake 預設）的對局中、等待重新連線：說明對局還沒結束、要確認才切（見 hardening 的界面批次測試）
        let msg = job["message"].as_str().unwrap();
        assert!(msg.contains("不能切換") || msg.contains("對局還沒結束"), "{job}");
    }
    // 遊戲本體開著：真的在對局中
    h.riot.s().game_running = true;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    let job = h.wait_job().await;
    assert_eq!((job["stage"].as_str(), job["message"].as_str()), (Some("Blocked"), Some("對局中，現在不能切換帳號")));
    h.riot.s().game_running = false;
    h.riot.s().league = LeagueState::Unknown("lockfile".into());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(h.wait_job().await["stage"], "Blocked");
    h.riot.s().league = LeagueState::NotRunning;
    h.riot.s().client_override = Some(ClientState::Unknown("no lockfile".into()));
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(h.wait_job().await["stage"], "Blocked");
    assert!(h.riot.calls().is_empty(), "client was never touched");

    // 閒置大廳直接切，不多問
    h.riot.s().client_override = None;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
}

/// 帳號變了的通知不帶改到哪幾筆：分頁一律整份重新讀清單（見 app.js）
#[test]
fn accounts_event_does_not_carry_ids() {
    let e = lam::app::Event::Accounts { ids: vec!["synthetic".into()] };
    assert_eq!(serde_json::to_value(&e).unwrap(), json!({ "type": "accounts" }));
}

/// 畫面不自己判斷 phase：狀態直接帶「現在不能切的原因」「確認後可切」「遊戲設定不能套用的原因」，用背景監看看到的 LoL 狀態算
#[tokio::test]
async fn status_tells_the_page_why_switching_or_applying_settings_is_off() {
    let h = h();
    let seen = |phase: Option<&str>, game: bool| {
        h.riot.s().league = phase.map_or(LeagueState::NotRunning, |p| LeagueState::Phase(p.into()));
        h.riot.s().game_running = game;
        lam::rank::game_tick(&h.app);
    };
    let locks = || async {
        let st = h.ok("GET", "/api/status", None).await;
        (st["switch_lock"].clone(), st["unfinished_game"].clone(), st["game_settings_lock"].clone())
    };
    seen(Some("Lobby"), false);
    assert_eq!(locks().await, (Value::Null, json!(false), Value::Null));
    seen(Some("ChampSelect"), false);
    assert_eq!(locks().await, (json!("選角中，現在不能切換帳號"), json!(false), Value::Null));
    // 遊戲本體還沒開起來：這次開遊戲讀不到新寫的設定
    seen(Some("InProgress"), false);
    assert_eq!(locks().await, (Value::Null, json!(true), json!("遊戲正在載入，先退出遊戲，套用後再重新連線")));
    // 退出遊戲、等重新連線：確認後可以切，設定也可以套用
    seen(Some("Reconnect"), false);
    assert_eq!(locks().await, (Value::Null, json!(true), Value::Null));
    seen(Some("WaitingForStats"), false);
    assert_eq!(locks().await, (Value::Null, json!(true), json!("等待結算，等幾秒再套用")));
    seen(Some("InProgress"), true);
    assert_eq!(
        locks().await,
        (json!("對局中，現在不能切換帳號"), json!(false), json!("遊戲開著，先退出遊戲，套用後再重新連線"))
    );
    seen(None, false);
    assert_eq!(locks().await, (Value::Null, json!(false), Value::Null));
}

#[tokio::test]
async fn switching_requires_unlock() {
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.ok("POST", "/api/lock", None).await;
    let (status, _) = h.call("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(status, StatusCode::LOCKED);
    assert_eq!(h.ok("GET", "/api/job", None).await, Value::Null);
}

/// S34：客戶端登入的已經是這筆，「開啟 LoL」跟在 Riot Client 按開始遊戲一樣，不跳 Windows Hello；
/// 也不保存登入狀態（那要解鎖），不關客戶端，結束後仍是鎖定
#[tokio::test]
async fn opening_lol_for_the_signed_in_account_does_not_need_unlock() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.ok("POST", "/api/lock", None).await;
    h.riot.s().calls.clear();
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.riot.calls(), ["open"], "only opens LoL, never touches the client or its login file");
    let status = h.ok("GET", "/api/status", None).await;
    assert_eq!(status["unlocked"], false);
    assert_eq!(status["league_open"], true, "LoL is marked open as soon as it is launched (S32)");
    assert!(h.account(&a).await["last_used_at"].is_i64(), "opening LoL counts as using the account");

    // 客戶端已經不是登入著（收進系統匣、登出）：要切帳，照舊先解鎖
    h.riot.s().league = LeagueState::NotRunning;
    h.riot.s().signed_in = None;
    let (status, _) = h.call("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(status, StatusCode::LOCKED, "not signed in as the target any more: switching needs unlock");
}

/// S34 只放行「客戶端登入的是這筆、而且保存的快速登入還能用」：還登入著但快速登入已失效時，按下去要修它（會保存登入），照舊先解鎖
#[tokio::test]
async fn a_signed_in_account_whose_quick_login_expired_still_needs_unlock() {
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().sessions.remove(b"blob-b".as_slice());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    h.wait_stage("AwaitingUser").await;
    assert_eq!(h.account(&b).await["session"], "Expired");
    h.ok("DELETE", "/api/job", None).await;
    h.wait_job().await;
    // 使用者自己在客戶端登入 Beta：登入的是這筆，但保存的那份已失效
    let mut beta = h.riot.s().sessions[b"blob-a".as_slice()].clone();
    beta.puuid = "puuid-b".into();
    h.riot.register(b"blob-b2", beta);
    h.riot.sign_in_with(b"blob-b2");
    h.ok("POST", "/api/lock", None).await;
    let (status, _) = h.call("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(status, StatusCode::LOCKED);
}

/// 沒解鎖起的工作只開 LoL：起完工作客戶端就收進系統匣（只剩背景服務）時，不關掉重開，請使用者解鎖再按，不說成「已重新鎖定」
#[tokio::test]
async fn a_locked_open_lol_job_stops_when_the_client_is_no_longer_signed_in() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.ok("POST", "/api/lock", None).await;
    h.riot.s().calls.clear();
    // 帶著「已登入這筆」的判斷起工作，工作開始讀客戶端時已經只剩背景服務
    let alpha = h.riot.s().sessions[b"blob-a".as_slice()].clone();
    h.riot.s().client_override = Some(ClientState::SignedIn(alpha));
    h.riot.s().client_override_next = Some(ClientState::Background);
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Cancelled", "{job}");
    let msg = job["message"].as_str().unwrap();
    assert!(msg.contains("先解鎖") && msg.contains("沒有登入") && !msg.contains("重新鎖定"), "{msg}");
    assert!(h.riot.calls().is_empty(), "never touches the client: {:?}", h.riot.calls());
}

#[tokio::test]
async fn concurrent_requests_share_one_job_and_can_be_cancelled() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().sessions.remove(b"blob-b".as_slice()); // B 的登入已失效 → 會停在等使用者登入
    let first = h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    let second = h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(first["id"], second["id"], "second tab sees the same job");
    h.wait_stage("AwaitingUser").await;
    h.ok("DELETE", "/api/job", None).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Cancelled");
    assert_eq!(job["touched_client"], true);
}

#[tokio::test]
async fn expired_session_waits_for_user_login_and_recaptures() {
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().sessions.remove(b"blob-b".as_slice());

    let started = h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(started["login_deadline"], Value::Null, "only the AwaitingUser stage has a deadline");
    h.wait_stage("AwaitingUser").await;
    assert_eq!(h.account(&b).await["session"], "Expired");
    // 畫面拿期限顯示剩餘時間：進「等你登入」當下的時間＋awaiting_user
    let now = h.clock.0.load(Ordering::SeqCst);
    assert_eq!(h.ok("GET", "/api/job", None).await["login_deadline"], json!(now + 1500));
    h.riot.user_logs_in(b"blob-b2", identity("puuid-b", "Beta#TW2"));
    let done = h.wait_job().await;
    assert_eq!(done["stage"], "Done");
    assert_eq!(done["login_deadline"], Value::Null, "leaving AwaitingUser clears the deadline");
    assert_eq!(h.account(&b).await["session"], "Linked");

    // 新保存的是 blob-b2：之後切回 B 不用再登入
    h.ok("POST", "/api/switch", Some(json!({ "account_id": _a }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-b2".as_slice()));
}

/// 工作結束時客戶端登入的是不是這個工作要切的帳號（畫面據此判斷失敗之後是不是自己解決了：
/// 結束時就已經登入它的，之後看到它登入不代表解決了）
#[tokio::test]
async fn a_finished_job_records_whether_its_account_was_signed_in() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().open_league_error = Some("沒有回應".into());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed", "{job}");
    assert_eq!(job["target_signed_in"], true, "{job}");

    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().sessions.remove(b"blob-b".as_slice());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    h.wait_stage("AwaitingUser").await;
    assert_eq!(h.app.job().map(|j| j.target_signed_in), Some(false), "unfinished");
    h.riot.user_logs_in(b"blob-x", identity("puuid-x", "Other#TW2"));
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed", "{job}");
    assert_eq!(job["target_signed_in"], false, "{job}");
}

fn updating(percent: u8) -> LeaguePatch {
    LeaguePatch::Updating {
        percent: Some(percent),
        remaining_secs: Some(90),
        done_bytes: Some(u64::from(percent) << 30),
    }
}

/// LoL 要更新時 Riot Client 不讓開（實機 2026-11-18）：等它更新完再開。等的時候不再送開啟請求，
/// 更新換段時短暫回到 OutOfDate 也只是等，更新完才再要求開一次
#[tokio::test]
async fn opening_lol_waits_for_its_update_then_opens_it() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    {
        let mut s = h.riot.s();
        s.calls.clear();
        s.patch = LeaguePatch::Waiting;
        s.patch_next = [updating(40), updating(80), LeaguePatch::Waiting, updating(95), LeaguePatch::Ready].into();
    }
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "{job}");
    let s = h.riot.s();
    assert_ne!(s.league, LeagueState::NotRunning, "LoL opened after the update");
    // 一開始（排進更新）、更新完：各要求開一次
    assert_eq!(s.calls.iter().filter(|c| *c == "open").count(), 2, "{:?}", s.calls);
    assert!(!s.calls.iter().any(|c| c == "shutdown"), "waiting for an update never restarts the client: {:?}", s.calls);
}

/// 切到別的帳號之後才碰到更新：照樣等完再開；客戶端要使用者處理（例如要修復）時，切帳算成功、說明 LoL 為什麼沒開
#[tokio::test]
async fn a_switch_waits_for_the_update_and_reports_an_update_it_cannot_finish() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    {
        let mut s = h.riot.s();
        s.patch = updating(10);
        s.patch_next = [updating(10), updating(60), LeaguePatch::Ready].into();
    }
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert!(!job["message"].as_str().unwrap().contains("但"), "{job}");
    assert_ne!(h.riot.s().league, LeagueState::NotRunning);

    h.riot.s().league = LeagueState::NotRunning;
    h.riot.s().patch = LeaguePatch::Stuck("LoL 需要修復，請在 Riot Client 修復".into());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "{job}");
    let message = job["message"].as_str().unwrap();
    assert!(message.contains("已登入") && message.contains("修復"), "{job}");
    assert_eq!(h.riot.s().signed_in.as_ref().unwrap().puuid, "puuid-a");
}

/// 更新一直沒有進度就不等了；等的途中可以取消。兩種都沒開 LoL、也沒動客戶端
/// 使用者在 Riot Client 暫停了更新：不送開 LoL 的要求（那會讓更新接著跑），停下來說明；等的途中才暫停也一樣
#[tokio::test]
async fn a_paused_update_is_left_paused() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    {
        let mut s = h.riot.s();
        s.calls.clear();
        s.patch = LeaguePatch::Paused;
    }
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed", "{job}");
    assert!(job["message"].as_str().unwrap().contains("暫停"), "{job}");
    assert!(!h.riot.s().calls.iter().any(|c| c == "open"), "{:?}", h.riot.s().calls);

    {
        let mut s = h.riot.s();
        s.calls.clear();
        s.patch = updating(30);
        s.patch_next = [updating(30), updating(40), LeaguePatch::Paused].into();
    }
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed", "{job}");
    assert!(job["message"].as_str().unwrap().contains("暫停"), "{job}");
    let s = h.riot.s();
    assert!(!s.calls.iter().any(|c| c == "open"), "no request while updating or paused: {:?}", s.calls);
    assert_eq!(s.league, LeagueState::NotRunning);
}

/// 使用者在等的途中到 Riot Client 取消了更新：不重新開始，停下來說明。
/// 還沒看到更新在跑時的取消紀錄是之前留下的（這次的要求剛把更新排進去），照樣等
#[tokio::test]
async fn an_update_cancelled_by_the_user_is_not_restarted() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    {
        let mut s = h.riot.s();
        s.calls.clear();
        s.patch = LeaguePatch::Waiting;
        s.patch_next = [LeaguePatch::Cancelled, updating(20), updating(30), LeaguePatch::Cancelled].into();
    }
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed", "{job}");
    assert!(job["message"].as_str().unwrap().contains("取消"), "{job}");
    let s = h.riot.s();
    assert_eq!(s.calls.iter().filter(|c| *c == "open").count(), 1, "only the user's own request: {:?}", s.calls);
    assert_eq!(s.league, LeagueState::NotRunning);
}

/// 切到別的帳號之後才在等更新時按停止：切帳已經完成，算完成、說明 LoL 沒開
#[tokio::test]
async fn stopping_the_update_wait_after_a_switch_still_counts_as_switched() {
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().patch_next = (0..=255).map(|p| updating(p % 100)).collect();
    h.riot.s().patch = updating(1);
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    for _ in 0..600 {
        if h.ok("GET", "/api/job", None).await["message"].as_str().unwrap_or("").contains("正在更新") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    h.ok("DELETE", "/api/job", None).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "{job}");
    let message = job["message"].as_str().unwrap();
    assert!(message.contains("已登入") && message.contains("停止等 LoL 更新"), "{job}");
    assert_eq!(h.riot.s().signed_in.as_ref().unwrap().puuid, "puuid-b");
}

#[tokio::test]
async fn waiting_for_an_update_stops_when_it_stalls_or_is_cancelled() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    // 剩餘時間一直在跳、已處理的量沒動：不算進度
    h.riot.s().patch = updating(50);
    h.riot.s().patch_next = (0..200)
        .map(|s| LeaguePatch::Updating { percent: Some(50), remaining_secs: Some(s), done_bytes: Some(1 << 35) })
        .collect();
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed", "{job}");
    assert!(job["message"].as_str().unwrap().contains("沒有進度"), "{job}");

    // 進度一直在動：不會因為等太久停下來，只能取消
    h.riot.s().patch_next = (0..=255).map(|p| updating(p % 100)).collect();
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    h.wait_stage("OpenLoL").await;
    h.ok("DELETE", "/api/job", None).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Cancelled", "{job}");
    assert!(job["message"].as_str().unwrap().contains("更新"), "{job}");
    let s = h.riot.s();
    assert_eq!(s.league, LeagueState::NotRunning);
    assert!(!s.calls.iter().any(|c| c == "shutdown"), "{:?}", s.calls);
}

#[tokio::test]
async fn logging_in_as_the_wrong_account_does_not_overwrite_the_record() {
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().sessions.remove(b"blob-b".as_slice());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    h.wait_stage("AwaitingUser").await;
    h.riot.user_logs_in(b"blob-x", identity("puuid-x", "Other#TW2"));
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed");
    assert!(job["message"].as_str().unwrap().contains("Other#TW2"), "{job}");
    assert_eq!(h.account(&b).await["riot_id"], "Beta#TW2");
    assert_eq!(h.account(&b).await["session"], "Expired");
}

#[tokio::test]
async fn adding_from_riot_confirms_identity_and_reuses_the_linked_record() {
    let h = h();
    let url = "/api/accounts/from-riot";
    let request = json!({ "riot_id": "New#TW2", "group_id": 1 });
    h.riot.register(b"new", identity("synthetic-new", "New#TW2"));
    h.riot.sign_in_with(b"new");
    assert_ne!(h.call("POST", url, Some(request.clone())).await.0, StatusCode::OK);
    h.unlock().await;
    assert_eq!(h.ok("GET", "/api/status", None).await["current_riot_id"], "New#TW2");
    let stale = json!({ "riot_id": "Old#TW2", "group_id": 1 });
    assert_eq!(h.call("POST", url, Some(stale)).await.0, StatusCode::CONFLICT);
    assert!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().is_empty());
    let added = h.ok("POST", url, Some(request.clone())).await;
    assert_eq!(added["nickname"], "New#TW2");
    assert_eq!(added["session"], "Linked");
    assert_eq!(added["login_name"], "login-synthetic-new");
    assert_eq!(added["has_password"], false);
    assert_eq!(h.ok("POST", url, Some(request)).await["id"], added["id"]);
    assert_eq!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn adding_a_login_without_a_riot_id_respects_game_state() {
    let h = h();
    let mut player = identity("synthetic-no-riot-id", "NoRiotId#TW2");
    player.riot_id = None;
    h.riot.register(b"no-riot-id", player);
    h.riot.sign_in_with(b"no-riot-id");
    h.unlock().await;
    let status = h.ok("GET", "/api/status", None).await;
    assert!(status["current_riot_id"].is_null());
    assert_eq!(status["current_login_name"], "login-synthetic-no-riot-id");
    let url = "/api/accounts/from-riot";
    let mut body = json!({"login_name":"previous-name","group_id":1});
    assert_eq!(h.call("POST", url, Some(body.clone())).await.0, StatusCode::CONFLICT, "stale login name");
    body["login_name"] = status["current_login_name"].clone();
    h.riot.s().league = LeagueState::Phase("ChampSelect".into());
    assert_eq!(h.call("POST", url, Some(body.clone())).await.0, StatusCode::CONFLICT, "in champ select");
    assert!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().is_empty());
    h.riot.s().league = LeagueState::NotRunning;
    let row = h.ok("POST", url, Some(body.clone())).await;
    assert_eq!((row["lifecycle"].as_str(), row["session"].as_str()), (Some("Active"), Some("Linked")));
    assert_eq!(row["login_name"], "login-synthetic-no-riot-id");
    // 已經有紀錄的登入直接回那一筆，不必再看遊戲狀態
    h.riot.s().league = LeagueState::Phase("ChampSelect".into());
    assert_eq!(h.ok("POST", url, Some(body)).await["id"], row["id"]);
}

#[tokio::test]
async fn enrolling_waits_for_a_normal_login_then_links_it() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let c = h.create(json!({ "nickname": "Gamma", "riot_id": "Gamma#TW2" })).await;
    assert_eq!(h.account(&c).await["session"], Value::Null);
    h.riot.s().calls.clear();

    h.ok("POST", "/api/switch", Some(json!({ "account_id": c }))).await;
    h.wait_stage("AwaitingUser").await;
    assert_eq!(h.riot.calls(), ["shutdown", "write", "launch"]);
    assert_eq!(h.riot.s().session_file, None, "client sits at the login screen");
    h.riot.user_logs_in(b"blob-c", identity("puuid-c", "Gamma#TW2"));
    assert_eq!(h.wait_job().await["stage"], "Done");
    assert_eq!(h.account(&c).await["session"], "Linked");
    assert_eq!(h.account(&a).await["session"], "Linked", "previous account untouched");
}

#[tokio::test]
async fn linking_a_mismatched_identity_needs_confirmation() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "nickname": "Delta", "riot_id": "Delta#TW2" })).await;
    h.riot.register(b"blob-z", identity("puuid-z", "Zeta#TW2"));
    h.riot.sign_in_with(b"blob-z");
    let (status, v) = h.call("POST", "/api/link", Some(json!({ "account_id": id }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    assert_eq!((v["confirm"]["kind"].as_str(), v["confirm"]["token"].as_str()), (Some("riot_id"), Some("Zeta#TW2")));
    assert_eq!(h.account(&id).await["session"], Value::Null);
    let confirmed = json!({ "riot_id": v["confirm"]["token"] });
    let v = h.ok("POST", "/api/link", Some(json!({ "account_id": id, "confirmed": confirmed }))).await;
    assert_eq!(v["session"], "Linked");
    assert_eq!(v["riot_id"], "Zeta#TW2", "record follows the real identity");
}

// ---- 牌位 ----

#[tokio::test]
async fn solo_and_flex_sync_independently_and_failures_keep_old_values() {
    let h = h();
    h.unlock().await;
    // 讀不到時 LoL 開著（LoL 沒開時讀不到不記錯誤）
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().ranked = Ok(RankedStats { solo: rank("GOLD", Some("II"), 40), flex: Ok(None) });
    h.ok("POST", "/api/sync", None).await;
    let first = h.account(&a).await;
    assert_eq!(first["rank_solo"]["tier"], "GOLD");
    assert_eq!(first["rank_flex"]["state"], "Unranked", "unranked is not 0 LP");

    h.clock.advance(60_000);
    h.riot.s().ranked = Ok(RankedStats { solo: rank("GOLD", Some("I"), 10), flex: Err("讀取逾時".into()) });
    let v = h.ok("POST", "/api/sync", None).await;
    assert_eq!(v["solo_ok"], true);
    assert_eq!(v["flex_ok"], false);
    let now = h.account(&a).await;
    assert_eq!(now["rank_solo"]["division"], "I");
    assert_eq!(now["rank_solo"]["synced_at"], T0 + 60_000);
    assert_eq!(now["rank_flex"]["state"], "Unranked", "old value kept");
    assert_eq!(now["rank_flex"]["synced_at"], first["rank_flex"]["synced_at"], "success time kept");
    assert_eq!(now["rank_flex"]["last_error"]["message"], "讀取逾時");
}

#[tokio::test]
async fn season_wins_and_losses_are_kept_with_the_rank_but_only_the_rank_counts_as_a_change() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let gold = |wins, losses| {
        Ok(Some(RankValue {
            tier: "GOLD".into(),
            division: Some("IV".into()),
            lp: 75,
            wins,
            losses,
            ..Default::default()
        }))
    };
    h.riot.s().ranked = Ok(RankedStats { solo: gold(Some(4), Some(3)), flex: Ok(None) });
    h.ok("POST", "/api/sync", None).await;
    let acc = h.account(&a).await;
    assert_eq!((&acc["rank_solo"]["wins"], &acc["rank_solo"]["losses"]), (&json!(4), &json!(3)), "{acc}");
    assert_eq!(
        (&acc["rank_flex"]["wins"], &acc["rank_flex"]["losses"]),
        (&Value::Null, &Value::Null),
        "unranked: no record"
    );

    // 勝敗先變、LP 還沒到：照樣存起來，但不算牌位有變，賽後同步會繼續等 LP（`request_sync` 看 changed 決定停不停）
    h.riot.s().ranked = Ok(RankedStats { solo: gold(Some(4), Some(4)), flex: Ok(None) });
    let v = h.ok("POST", "/api/sync", None).await;
    assert_eq!(v["changed"], false, "{v}");
    assert_eq!(h.account(&a).await["rank_solo"]["losses"], 4);

    // 這次讀不到勝敗（缺欄位）：牌位照常更新，勝敗留空，不沿用舊的數字假裝是新的
    h.riot.s().ranked = Ok(RankedStats { solo: gold(None, None), flex: Ok(None) });
    h.ok("POST", "/api/sync", None).await;
    let acc = h.account(&a).await;
    assert_eq!((&acc["rank_solo"]["lp"], &acc["rank_solo"]["wins"]), (&json!(75), &Value::Null), "{acc}");
}

/// 每次讀 LoL 依序換成 `reads` 的下一筆（讀完了就停在最後一筆），`count` 記讀了幾次
fn scripted_ranked(reads: Arc<Vec<RankedStats>>, count: Arc<std::sync::atomic::AtomicUsize>) -> fakes::LeagueReadHook {
    Box::new(move |s| {
        let n = count.fetch_add(1, Ordering::SeqCst);
        s.ranked = Ok(reads[n.min(reads.len() - 1)].clone());
        s.during_league_read = Some(scripted_ranked(reads, count));
    })
}

/// 賽後同步要牌位跟本季勝敗都反映這場才停：LP 先到、勝敗還沒到時停下來，勝敗會落後一場；
/// 勝敗先到就再等 LP；勝敗動了、LP 再試一次還是沒動（0 LP 輸掉、降級保護）就停，不把重試用完
#[tokio::test]
async fn after_a_game_the_sync_waits_for_both_the_lp_and_the_record() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let gold = |lp, wins, losses| RankedStats {
        solo: Ok(Some(RankValue {
            tier: "GOLD".into(),
            division: Some("IV".into()),
            lp,
            wins: Some(wins),
            losses: Some(losses),
            ..Default::default()
        })),
        flex: Ok(None),
    };
    h.riot.s().ranked = Ok(gold(75, 4, 3));
    h.ok("POST", "/api/sync", None).await;
    let after_game = |reads: Vec<RankedStats>| {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        h.riot.s().during_league_read = Some(scripted_ranked(Arc::new(reads), count.clone()));
        lam::rank::request_sync(&h.app, true);
        count
    };
    let wait_reads = |reads: &Arc<std::sync::atomic::AtomicUsize>, want: usize| {
        let reads = reads.clone();
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while reads.load(Ordering::SeqCst) < want && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // 等最後一次寫入落盤，並確認背景重試已經停下來、沒有繼續多讀
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    // LP 先到，下一次才讀到勝敗
    let reads = after_game(vec![gold(94, 4, 3), gold(94, 5, 3)]);
    wait_reads(&reads, 2).await;
    let acc = h.account(&a).await;
    assert_eq!((&acc["rank_solo"]["lp"], &acc["rank_solo"]["wins"]), (&json!(94), &json!(5)), "{acc}");
    assert_eq!(reads.load(Ordering::SeqCst), 2, "stops once both moved");

    // 勝敗先到，下一次才讀到 LP
    let reads = after_game(vec![gold(94, 5, 4), gold(70, 5, 4)]);
    wait_reads(&reads, 2).await;
    let acc = h.account(&a).await;
    assert_eq!((&acc["rank_solo"]["lp"], &acc["rank_solo"]["losses"]), (&json!(70), &json!(4)), "{acc}");
    assert_eq!(reads.load(Ordering::SeqCst), 2);

    // 輸了 LP 不動：勝敗動了、再一次 LP 還是一樣就停（fast_timing 最多試 3 次）
    let reads = after_game(vec![gold(70, 5, 5)]);
    wait_reads(&reads, 2).await;
    assert_eq!(h.account(&a).await["rank_solo"]["losses"], 5);
    assert_eq!(reads.load(Ordering::SeqCst), 2, "does not use up every retry when the game moved no LP");
}

#[tokio::test]
async fn show_league_asks_lol_to_show_itself_only_when_open() {
    let h = h();
    // 不用解鎖：只是顯示視窗
    let (status, v) = h.call("POST", "/api/league/show", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "LoL closed");
    assert!(v["error"].as_str().unwrap().contains("沒有開啟"));
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    h.ok("POST", "/api/league/show", None).await;
    assert_eq!(h.riot.s().calls.iter().filter(|c| *c == "show").count(), 2);
    h.riot.s().show_league_error = Some("LoL 回應 500".into());
    let (status, v) = h.call("POST", "/api/league/show", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(v["error"], "LoL 回應 500");
}

#[tokio::test]
async fn manual_sync_is_only_for_a_linked_signed_in_account() {
    let h = h();
    let (status, _) = h.call("POST", "/api/sync", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    h.riot.register(b"blob-q", identity("puuid-q", "Q#TW2"));
    h.riot.sign_in_with(b"blob-q");
    let (status, v) = h.call("POST", "/api/sync", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("連結"));
}

fn emerald(lp: i32, wins: u32, losses: Option<u32>) -> RankValue {
    RankValue {
        tier: "EMERALD".into(),
        division: Some("III".into()),
        lp,
        wins: Some(wins),
        losses,
        ..Default::default()
    }
}

/// Beta 自己登入讀過一次（鑽石以下、有敗場），再切到 Alpha 登入著
async fn beta_read_then_alpha_signed_in(h: &H, solo: RankValue, flex: Option<RankValue>) -> (String, String) {
    h.unlock().await;
    h.riot.s().league = LeagueState::Phase("None".into());
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.s().ranked = Ok(RankedStats { solo: Ok(Some(solo)), flex: Ok(flex) });
    h.ok("POST", "/api/sync", None).await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().ranked = Ok(RankedStats { solo: Ok(None), flex: Ok(None) });
    h.clock.advance(60_000);
    (a, b)
}

#[tokio::test]
async fn the_signed_in_client_also_updates_the_other_accounts_ranks() {
    let h = h();
    let (_, b) = beta_read_then_alpha_signed_in(&h, emerald(40, 10, Some(9)), Some(emerald(5, 3, Some(2)))).await;
    // 單雙打過（敗場 LoL 不給）、彈性查到是空的
    h.riot
        .s()
        .ranked_others
        .insert("puuid-b".into(), RankedStats { solo: Ok(Some(emerald(61, 11, None))), flex: Ok(None) });
    h.ok("POST", "/api/sync", None).await;
    for _ in 0..200 {
        if h.account(&b).await["rank_solo"]["lp"] == 61 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let acc = h.account(&b).await;
    let solo = &acc["rank_solo"];
    assert_eq!(
        (&solo["lp"], &solo["wins"], &solo["synced_at"]),
        (&json!(61), &json!(11), &json!(T0 + 60_000)),
        "{acc}"
    );
    assert_eq!(solo["losses"], Value::Null, "unknown, not 0 and not the old number");
    assert_eq!(
        (&acc["rank_flex"]["lp"], &acc["rank_flex"]["synced_at"]),
        (&json!(5), &json!(T0)),
        "blank keeps the saved rank"
    );
}

#[tokio::test]
async fn another_accounts_losses_are_kept_only_while_nothing_was_played() {
    let h = h();
    let (_, b) = beta_read_then_alpha_signed_in(&h, emerald(40, 10, Some(9)), Some(emerald(0, 3, Some(2)))).await;
    h.riot.s().ranked_others.insert(
        "puuid-b".into(),
        RankedStats { solo: Ok(Some(emerald(40, 10, None))), flex: Ok(Some(emerald(0, 3, None))) },
    );
    assert_eq!(lam::rank::sync_others(&h.app).ok(), Some(1));
    let acc = h.account(&b).await;
    assert_eq!(acc["rank_solo"]["losses"], 9, "{acc}");
    assert_eq!(acc["rank_flex"]["losses"], Value::Null, "a loss at 0 LP changes nothing else");
}

#[tokio::test]
async fn another_accounts_decay_countdown_survives_a_rank_read_from_outside() {
    let h = h();
    let diamond = |lp, decay| RankValue { tier: "DIAMOND".into(), decay, ..emerald(lp, 10, None) };
    let (_, b) = beta_read_then_alpha_signed_in(&h, diamond(40, Decay::Days(9)), None).await;
    h.riot
        .s()
        .ranked_others
        .insert("puuid-b".into(), RankedStats { solo: Ok(Some(diamond(20, Decay::Unread))), flex: Ok(None) });
    assert_eq!(lam::rank::sync_others(&h.app).ok(), Some(1));
    let solo = h.account(&b).await["rank_solo"].clone();
    assert_eq!((&solo["lp"], &solo["decay_days"], &solo["decay_read_at"]), (&json!(20), &json!(9), &json!(T0)));
}

#[tokio::test]
async fn a_rank_that_lags_behind_the_accounts_own_last_games_is_not_saved_until_a_day_later() {
    let h = h();
    let (_, b) = beta_read_then_alpha_signed_in(&h, emerald(40, 10, Some(9)), None).await;
    let lagging = RankedStats { solo: Ok(Some(emerald(20, 9, None))), flex: Ok(None) };
    h.riot.s().ranked_others.insert("puuid-b".into(), lagging);
    assert_eq!(lam::rank::sync_others(&h.app).ok(), Some(0));
    let solo = h.account(&b).await["rank_solo"].clone();
    assert_eq!((&solo["lp"], &solo["wins"], &solo["losses"]), (&json!(40), &json!(10), &json!(9)));
    // 隔久了還是比較少，就是換季
    h.clock.advance(86_400_000);
    assert_eq!(lam::rank::sync_others(&h.app).ok(), Some(1));
    assert_eq!(h.account(&b).await["rank_solo"]["wins"], 9);
}

/// 輸掉只扣 LP、勝場不變。一天內讀到比較高的 LP，是 LoL 還沒跟上剛打完的那場，不能蓋掉已存的較新資料
#[tokio::test]
async fn a_loss_that_only_drops_lp_is_not_overwritten_by_an_older_lookup() {
    let h = h();
    let (_, b) = beta_read_then_alpha_signed_in(&h, emerald(20, 10, Some(10)), None).await;
    h.riot
        .s()
        .ranked_others
        .insert("puuid-b".into(), RankedStats { solo: Ok(Some(emerald(40, 10, None))), flex: Ok(None) });
    assert_eq!(lam::rank::sync_others(&h.app).ok(), Some(0));
    let solo = h.account(&b).await["rank_solo"].clone();
    assert_eq!((&solo["lp"], &solo["wins"], &solo["losses"]), (&json!(20), &json!(10), &json!(10)));
    // 真的又讀到比較低的 LP（同一天、勝場不變）要存：那是新的敗場或衰退
    h.riot
        .s()
        .ranked_others
        .insert("puuid-b".into(), RankedStats { solo: Ok(Some(emerald(8, 10, None))), flex: Ok(None) });
    assert_eq!(lam::rank::sync_others(&h.app).ok(), Some(1));
    assert_eq!(h.account(&b).await["rank_solo"]["lp"], 8);
}

/// 查其他帳號的途中切了帳號：之後的查詢走新登入的客戶端，結果不能寫進任何人
#[tokio::test]
async fn switching_accounts_mid_refresh_does_not_save_ranks_looked_up_after_the_switch() {
    let h = h();
    h.unlock().await;
    h.riot.s().league = LeagueState::Phase("None".into());
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.s().ranked = Ok(RankedStats { solo: Ok(Some(emerald(40, 10, Some(9)))), flex: Ok(None) });
    h.ok("POST", "/api/sync", None).await;
    let g = h.linked("Gamma", "puuid-g", b"blob-g").await;
    h.riot.s().ranked = Ok(RankedStats { solo: Ok(Some(emerald(15, 4, Some(3)))), flex: Ok(None) });
    h.ok("POST", "/api/sync", None).await;
    h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().ranked = Ok(RankedStats { solo: Ok(None), flex: Ok(None) });
    h.clock.advance(60_000);
    h.riot
        .s()
        .ranked_others
        .insert("puuid-b".into(), RankedStats { solo: Ok(Some(emerald(61, 11, None))), flex: Ok(None) });
    h.riot
        .s()
        .ranked_others
        .insert("puuid-g".into(), RankedStats { solo: Ok(Some(emerald(22, 5, None))), flex: Ok(None) });
    h.riot.s().during_ranked_others = Some(std::sync::Arc::new(|_, s| {
        s.during_ranked_others = None;
        let mut other = identity("puuid-x", "Other#KR");
        other.region = Some("KR".into());
        s.signed_in = Some(other);
    }));
    assert_eq!(lam::rank::sync_others(&h.app).ok(), Some(0));
    assert_eq!(h.account(&b).await["rank_solo"]["lp"], 40, "lookup finished after the switch");
    assert_eq!(h.account(&g).await["rank_solo"]["lp"], 15, "later lookups used the new login");
}

/// Riot Client 已是 Alpha，LoL 卻還登著別人：查到的牌位不能寫
#[tokio::test]
async fn other_account_ranks_are_not_saved_when_league_is_still_on_another_login() {
    let h = h();
    let (_, b) = beta_read_then_alpha_signed_in(&h, emerald(40, 10, Some(9)), None).await;
    h.riot
        .s()
        .ranked_others
        .insert("puuid-b".into(), RankedStats { solo: Ok(Some(emerald(61, 11, None))), flex: Ok(None) });
    h.riot.s().league_puuid_override = Some("puuid-b".into());
    assert_eq!(lam::rank::sync_others(&h.app).ok(), Some(0));
    assert_eq!(h.account(&b).await["rank_solo"]["lp"], 40);
}

/// 切帳進行中不查其他帳號：客戶端正在關、換人，查到的不能當準
#[tokio::test]
async fn other_account_ranks_are_not_refreshed_while_a_switch_is_running() {
    let h = h();
    let (_, b) = beta_read_then_alpha_signed_in(&h, emerald(40, 10, Some(9)), None).await;
    h.riot
        .s()
        .ranked_others
        .insert("puuid-b".into(), RankedStats { solo: Ok(Some(emerald(61, 11, None))), flex: Ok(None) });
    h.riot.s().shutdown_delay = Duration::from_millis(500);
    let dest = h.linked("Gamma", "puuid-g", b"blob-g").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().league = LeagueState::Phase("None".into());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": dest }))).await;
    assert_eq!(lam::rank::sync_others(&h.app).ok(), Some(0));
    assert_eq!(h.account(&b).await["rank_solo"]["lp"], 40);
    h.wait_job().await;
}

#[tokio::test]
async fn opening_league_updates_the_other_accounts_but_the_end_of_a_game_does_not() {
    let h = h();
    let (a, b) = beta_read_then_alpha_signed_in(&h, emerald(40, 10, Some(9)), None).await;
    // 40 LP／10 勝之後打贏一場：勝場變成 11。勝場不變、LP 變高的是輸掉之後 LoL 還沒跟上，不能當成這次的新資料
    let others = |lp, wins| RankedStats { solo: Ok(Some(emerald(lp, wins, None))), flex: Ok(None) };
    h.riot.s().ranked_others.insert("puuid-b".into(), others(61, 11));
    // 登入中的帳號不從這條路查（查得到也不寫）
    h.riot.s().ranked_others.insert("puuid-a".into(), others(99, 10));
    h.riot.s().league = LeagueState::NotRunning;
    lam::rank::game_tick(&h.app);
    h.riot.s().league = LeagueState::Phase("None".into());
    lam::rank::game_tick(&h.app);
    let lp = async |id: &str, want: i64| {
        for _ in 0..200 {
            if h.account(id).await["rank_solo"]["lp"] == want {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    };
    assert!(lp(&b, 61).await, "League just opened: Beta is looked up");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_ne!(h.account(&a).await["rank_solo"]["lp"], 99, "the signed-in account is read its own way");

    h.riot.s().ranked_others.insert("puuid-b".into(), others(80, 12));
    h.riot.s().league = LeagueState::Phase("InProgress".into());
    lam::rank::game_tick(&h.app);
    h.riot.s().ranked = Ok(RankedStats { solo: Ok(Some(emerald(77, 5, Some(4)))), flex: Ok(None) });
    h.riot.s().league = LeagueState::Phase("EndOfGame".into());
    lam::rank::game_tick(&h.app);
    assert!(lp(&a, 77).await, "Alpha's own rank after the game");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.account(&b).await["rank_solo"]["lp"], 61, "a game changes only the player's own rank");
}

#[tokio::test]
async fn a_region_typed_in_lower_case_is_still_the_same_server() {
    let h = h();
    let (_, b) = beta_read_then_alpha_signed_in(&h, emerald(40, 10, Some(9)), None).await;
    let region = h.account(&b).await["region"].as_str().unwrap().to_lowercase();
    h.ok("PATCH", &format!("/api/accounts/{b}"), Some(json!({ "region": region }))).await;
    h.riot
        .s()
        .ranked_others
        .insert("puuid-b".into(), RankedStats { solo: Ok(Some(emerald(61, 11, None))), flex: Ok(None) });
    assert_eq!(lam::rank::sync_others(&h.app).ok(), Some(1));
}

#[tokio::test]
async fn accounts_on_another_server_are_not_looked_up() {
    let h = h();
    let (_, b) = beta_read_then_alpha_signed_in(&h, emerald(40, 10, Some(9)), None).await;
    h.riot.s().signed_in.as_mut().unwrap().region = Some("KR".into());
    h.riot
        .s()
        .ranked_others
        .insert("puuid-b".into(), RankedStats { solo: Ok(Some(emerald(99, 10, None))), flex: Ok(None) });
    assert_eq!(lam::rank::sync_others(&h.app).ok(), Some(0));
    assert_eq!(h.account(&b).await["rank_solo"]["lp"], 40);
}

#[tokio::test]
async fn end_of_game_triggers_a_rank_sync() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().league = LeagueState::Phase("InProgress".into());
    lam::rank::game_tick(&h.app);
    h.riot.s().ranked = Ok(RankedStats { solo: rank("SILVER", Some("I"), 77), flex: Ok(None) });
    h.riot.s().league = LeagueState::Phase("EndOfGame".into());
    lam::rank::game_tick(&h.app);
    for _ in 0..200 {
        if h.account(&a).await["rank_solo"]["lp"] == 77 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("rank not synced after game");
}

// ---- 帳號狀態 ----

#[tokio::test]
async fn sync_captures_account_status_without_touching_other_fields() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.ok("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "notes": "原本的備註" }))).await;
    assert_eq!(h.account(&a).await["status"]["synced_at"], Value::Null, "nothing read yet");
    h.riot.s().status = Ok(fakes::status());
    let v = h.ok("POST", "/api/sync", None).await;
    assert_eq!(v["status_ok"], true);

    let s = h.account(&a).await["status"].clone();
    assert_eq!(
        (
            s["level"].as_i64(),
            s["champions"].as_i64(),
            s["skins"].as_i64(),
            s["blue_essence"].as_i64(),
            s["rp"].as_i64()
        ),
        (Some(120), Some(40), Some(7), Some(8800), Some(0))
    );
    assert_eq!((s["honor_level"].as_i64(), s["banned"].as_bool()), (Some(2), Some(false)));
    assert_eq!((s["chat_restricted"].as_bool(), s["ranked_restricted"].as_bool()), (Some(false), Some(false)));
    assert_eq!(s["warnings"], json!(["INAPPROPRIATE_TEXT"]));
    assert_eq!(s["synced_at"], T0);
    assert_eq!(h.account(&a).await["notes"], "原本的備註");
}

#[tokio::test]
async fn status_fields_that_fail_keep_their_old_values() {
    let h = h();
    h.unlock().await;
    // 讀不到時 LoL 開著（LoL 沒開時讀不到不記錯誤）
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().status = Ok(fakes::status());
    h.ok("POST", "/api/sync", None).await;

    h.clock.advance(60_000);
    let mut next = fakes::status();
    next.level = Ok(121);
    next.wallet = Ok(lam::platform::Wallet { blue_essence: 9000, rp: 0 });
    next.skins = Err("讀取逾時".into());
    h.riot.s().status = Ok(next);
    let v = h.ok("POST", "/api/sync", None).await;
    assert_eq!(v["status_ok"], false);

    let s = h.account(&a).await["status"].clone();
    assert_eq!((s["level"].as_i64(), s["blue_essence"].as_i64()), (Some(121), Some(9000)));
    assert_eq!(s["skins"], 7, "old value kept");
    assert_eq!(s["synced_at"], T0 + 60_000);
    let err = s["last_error"]["message"].as_str().unwrap();
    assert!(err.contains("造型") && err.contains("讀取逾時"), "{err}");

    h.clock.advance(60_000);
    h.riot.s().status = Err("LoL 尚未開啟".into());
    h.ok("POST", "/api/sync", None).await;
    let s2 = h.account(&a).await["status"].clone();
    assert_eq!(s2["synced_at"], T0 + 60_000, "nothing read: success time kept");
    assert_eq!(s2["level"], 121);
}

#[tokio::test]
async fn an_account_banned_at_login_is_recognised_even_though_lol_cannot_read_it() {
    // 2026-11-25 實測：永久停權的帳號登入階段就被擋下，LCU 召喚師資料回 404「沒有登入」，但 active-ban 是 true；
    // 以前只顯示「讀不到召喚師資料：回應 404」，看不出是被停權
    let h = h();
    h.unlock().await;
    h.riot.s().league = LeagueState::Phase("None".into());
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().status = Ok(fakes::status());
    h.ok("POST", "/api/sync", None).await;
    assert_eq!(h.account(&a).await["status"]["banned"], false);

    h.clock.advance(60_000);
    {
        let mut r = h.riot.s();
        r.status = Err("讀不到召喚師資料：回應 404".into());
        r.ranked = Err("讀不到召喚師資料：回應 404".into());
        r.league_login_banned = true;
    }
    let v = h.ok("POST", "/api/sync", None).await;
    assert_eq!(v["banned"], true, "{v}");
    let msg = format!("{}{}", v["message"], v["status_message"]);
    assert!(msg.contains("停權"), "the outcome must say why: {msg}");

    let acc = h.account(&a).await;
    assert_eq!(acc["status"]["banned"], true);
    assert_eq!(acc["status"]["read_at"]["banned"], T0 + 60_000);
    assert_eq!(acc["status"]["level"], 120, "the other items keep their old values");
    assert_eq!(acc["status"]["last_error"], Value::Null, "the ban is the explanation, not a read error");
    let rank_err = acc["rank_solo"]["last_error"]["message"].as_str().unwrap_or_default().to_string();
    assert!(rank_err.contains("停權") && !rank_err.contains("404"), "{rank_err}");
}

/// S36：被停權的帳號登入後先看期限、不開 LoL；沒停權、別的帳號停權、讀不到都照常開
#[tokio::test]
async fn a_banned_account_is_told_until_when_before_lol_opens() {
    use lam::model::GameBan;
    let h = h();
    h.unlock().await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let until = T0 + 3 * 86_400_000;
    h.riot.s().riot_bans.insert("puuid-b".into(), GameBan { until: Some(until) });
    let switch = async |id: &str| {
        h.riot.s().calls.clear();
        h.ok("POST", "/api/switch", Some(json!({ "account_id": id }))).await;
        h.wait_job().await
    };

    let job = switch(&b).await;
    assert_eq!(job["stage"], "Done", "the switch itself worked: {job}");
    let msg = job["message"].as_str().unwrap();
    assert!(msg.contains("停權到") && msg.contains("沒有開啟 LoL"), "{msg}");
    assert!(!h.riot.calls().contains(&"open".to_string()), "{:?}", h.riot.calls());
    let s = h.account(&b).await["status"].clone();
    assert_eq!((&s["banned"], &s["ban_until"], &s["ban_permanent"]), (&json!(true), &json!(until), &json!(false)));
    assert_eq!(s["read_at"]["banned"], T0);

    // 已經登入這筆、再按「開啟 LoL」也一樣；改成永久停權就照新的說
    h.riot.s().riot_bans.insert("puuid-b".into(), GameBan { until: None });
    let job = switch(&b).await;
    assert!(job["message"].as_str().unwrap().contains("永久停權"), "{job}");
    assert!(h.riot.calls().is_empty(), "{:?}", h.riot.calls());
    let s = h.account(&b).await["status"].clone();
    assert_eq!((&s["ban_until"], &s["ban_permanent"]), (&Value::Null, &json!(true)));

    let job = switch(&a).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert!(h.riot.calls().contains(&"open".to_string()), "someone else's ban does not matter");
    assert_eq!(h.account(&a).await["status"]["banned"], Value::Null, "not seeing a ban is not recorded");

    h.riot.s().league = LeagueState::NotRunning;
    h.riot.s().riot_ban_error = Some("回應 404".into());
    let job = switch(&a).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.riot.calls(), ["open"], "unreadable: open as before");
}

/// 保存登入之後、看停權時按了停止：登入算完成，但不再開 LoL
#[tokio::test]
async fn stopping_during_the_ban_check_does_not_open_lol() {
    let h = h();
    h.unlock().await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().riot_ban_error = Some("回應 404".into());
    // 第一次是切過去，第二次是已經登入這筆再按「開啟 LoL」
    for expected in ["Done", "Cancelled"] {
        h.riot.s().calls.clear();
        // 讀登入狀態檔（保存登入）時按停止，下一步就是看停權
        let app = h.app.clone();
        let stop = Box::new(move || {
            app.cancel_job().unwrap();
        });
        if expected == "Done" {
            // 切走前也會讀一次目前帳號的登入狀態檔，那次不按
            h.riot.s().during_session_read.push(Box::new(|| {}));
        }
        h.riot.s().during_session_read.push(stop);
        h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
        let job = h.wait_job().await;
        assert_eq!(job["stage"], expected, "{job}");
        assert!(job["message"].as_str().unwrap().contains("LoL 沒有開啟"), "{job}");
        assert!(!h.riot.calls().contains(&"open".to_string()), "{:?}", h.riot.calls());
        assert_eq!(h.account(&b).await["session"], "Linked", "the login was still saved");
    }
}

/// LCU 只說有沒有停權，期限跟著問 Riot Client；解除後期限一起清掉
#[tokio::test]
async fn a_ban_read_from_lol_gets_its_end_from_the_riot_client() {
    use lam::model::GameBan;
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().league = LeagueState::Phase("None".into());
    let until = T0 + 86_400_000;
    h.riot.s().riot_bans.insert("puuid-a".into(), GameBan { until: Some(until) });
    let banned = |b| lam::platform::AccountStatus { banned: Ok(b), ..fakes::status() };
    h.riot.s().status = Ok(banned(true));
    h.ok("POST", "/api/sync", None).await;
    assert_eq!(h.account(&a).await["status"]["ban_until"], until);

    // 這次問不到期限：還沒到的留著，過了的不留（那是另一次停權）
    h.riot.s().riot_ban_error = Some("回應 404".into());
    h.ok("POST", "/api/sync", None).await;
    assert_eq!(h.account(&a).await["status"]["ban_until"], until);
    h.clock.advance(2 * 86_400_000);
    h.ok("POST", "/api/sync", None).await;
    let s = h.account(&a).await["status"].clone();
    assert_eq!((&s["banned"], &s["ban_until"]), (&json!(true), &Value::Null));

    h.riot.s().status = Ok(banned(false));
    h.ok("POST", "/api/sync", None).await;
    let s = h.account(&a).await["status"].clone();
    assert_eq!((&s["banned"], &s["ban_until"], &s["ban_permanent"]), (&json!(false), &Value::Null, &json!(false)));
}

/// LoL 剛開時牌位先到、衰退天數晚到：先留舊的天數，背景再讀一次；掉出鑽石就清掉
#[tokio::test]
async fn decay_days_that_arrive_late_are_read_again_and_do_not_erase_the_old_ones() {
    use lam::model::Decay;
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let read = |tier: &str, decay| RankedStats {
        solo: Ok(Some(RankValue {
            tier: tier.into(),
            division: Some("IV".into()),
            lp: 10,
            decay,
            ..Default::default()
        })),
        flex: Ok(None),
    };
    h.riot.s().ranked = Ok(read("DIAMOND", Decay::Days(9)));
    h.ok("POST", "/api/sync", None).await;
    h.clock.advance(60_000);
    h.riot.s().ranked = Ok(read("DIAMOND", Decay::Unread));
    h.ok("POST", "/api/sync", None).await;
    let r = h.account(&a).await["rank_solo"].clone();
    assert_eq!((&r["decay_days"], &r["decay_read_at"]), (&json!(9), &json!(T0)), "{r}");
    assert_eq!(r["synced_at"], T0 + 60_000);

    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reads = Arc::new(vec![read("DIAMOND", Decay::Unread), read("DIAMOND", Decay::Days(8))]);
    h.riot.s().during_league_read = Some(scripted_ranked(reads, count.clone()));
    lam::rank::request_sync(&h.app, false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while count.load(Ordering::SeqCst) < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(count.load(Ordering::SeqCst), 2, "reads once more, then stops");
    let r = h.account(&a).await["rank_solo"].clone();
    assert_eq!((&r["decay_days"], &r["decay_read_at"]), (&json!(8), &json!(T0 + 60_000)), "{r}");

    h.riot.s().during_league_read = None;
    h.riot.s().ranked = Ok(read("EMERALD", Decay::None));
    h.ok("POST", "/api/sync", None).await;
    assert_eq!(h.account(&a).await["rank_solo"]["decay_days"], Value::Null);
}

#[tokio::test]
async fn a_summoner_that_cannot_be_read_is_not_called_a_ban_without_the_ban_signal() {
    let h = h();
    h.unlock().await;
    h.riot.s().league = LeagueState::Phase("None".into());
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().status = Ok(fakes::status());
    h.ok("POST", "/api/sync", None).await;
    h.clock.advance(60_000);
    {
        let mut r = h.riot.s();
        r.status = Err("讀不到召喚師資料：回應 404".into());
        r.ranked = Err("讀不到召喚師資料：回應 404".into());
    }
    let v = h.ok("POST", "/api/sync", None).await;
    assert_eq!(v["banned"], false);
    let acc = h.account(&a).await;
    assert_eq!(acc["status"]["banned"], false, "still loading: the old value stays");
    assert!(acc["rank_solo"]["last_error"]["message"].as_str().unwrap().contains("404"));
}

#[tokio::test]
async fn status_is_only_written_to_the_linked_signed_in_account() {
    let h = h();
    let other = h.create(json!({ "nickname": "Other", "riot_id": "Q#TW2" })).await;
    h.riot.register(b"blob-q", identity("puuid-q", "Q#TW2"));
    h.riot.sign_in_with(b"blob-q");
    h.riot.s().status = Ok(fakes::status());
    let (status, _) = h.call("POST", "/api/sync", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(h.account(&other).await["status"]["level"], Value::Null);
}

#[tokio::test]
async fn opening_lol_and_finishing_a_game_refresh_status() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().status = Ok(fakes::status());
    h.riot.s().league = LeagueState::Phase("None".into());
    lam::rank::game_tick(&h.app);
    wait_for(&h, &a, |s| s["level"] == 120).await;

    let mut after = fakes::status();
    after.wallet = Ok(lam::platform::Wallet { blue_essence: 9100, rp: 0 });
    h.riot.s().status = Ok(after);
    for phase in ["InProgress", "EndOfGame", "Lobby"] {
        h.riot.s().league = LeagueState::Phase(phase.into());
        lam::rank::game_tick(&h.app);
    }
    wait_for(&h, &a, |s| s["blue_essence"] == 9100).await;

    // 每 5 秒才看一次 phase：結算畫面停不到 5 秒就離開時看不到 EndOfGame，離開對局也要更新
    let mut quick = fakes::status();
    quick.wallet = Ok(lam::platform::Wallet { blue_essence: 9200, rp: 0 });
    h.riot.s().status = Ok(quick);
    for phase in ["ChampSelect", "InProgress", "WaitingForStats", "Lobby"] {
        h.riot.s().league = LeagueState::Phase(phase.into());
        lam::rank::game_tick(&h.app);
    }
    wait_for(&h, &a, |s| s["blue_essence"] == 9200).await;
}

#[tokio::test]
async fn the_background_sync_explains_a_login_ban_in_the_rank_error_too() {
    // 背景同步的中間幾次嘗試不記錯誤；停權不是暫時的、認出來就不再重試，所以這次就要把原因記下來
    // （2026-11-25 部署後停權帳號的停權標上了，牌位錯誤卻還是舊的 404）
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    {
        let mut r = h.riot.s();
        r.status = Err("讀不到召喚師資料：回應 404".into());
        r.ranked = Err("讀不到召喚師資料：回應 404".into());
        r.league_login_banned = true;
        r.league = LeagueState::Phase("None".into());
    }
    lam::rank::game_tick(&h.app);
    for _ in 0..400 {
        let acc = h.account(&a).await;
        let msg = acc["rank_solo"]["last_error"]["message"].as_str().unwrap_or_default().to_string();
        if acc["status"]["banned"] == true && msg.contains("停權") {
            assert!(!msg.contains("404"), "{msg}");
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the ban was never explained: {}", h.account(&a).await);
}

async fn wait_for(h: &H, id: &str, done: impl Fn(&Value) -> bool) {
    for _ in 0..200 {
        if done(&h.account(id).await["status"]) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("status never updated: {}", h.account(id).await["status"]);
}

// ---- 生命週期 ----

/// 永久刪除封存的帳號：刪掉密碼與登入狀態的金鑰，舊備份與快照照樣留著、帳號資料照舊，但每一份裡這兩項都解不開了。
/// 還原刪除前的快照，帳號回來、憑證不回來
#[tokio::test]
async fn deleting_an_archived_account_destroys_its_credentials_in_every_backup() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "nickname": "要刪的號", "riot_id": "Gone#TW2", "password": "pw-to-destroy" })).await;
    h.riot.register(b"blob-gone", identity("puuid-gone", "Gone#TW2"));
    h.riot.sign_in_with(b"blob-gone");
    h.ok("POST", "/api/link", Some(json!({ "account_id": id }))).await;
    let kept = h.create(json!({ "nickname": "留著的號", "password": "pw-kept" })).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,Other#TW2,TW2," }))).await; // 產生一份匯入前快照
    let before = lam::store::read_backup(&h.dir.path().join("accounts.db")).unwrap();
    let row = before.iter().find(|a| a.id == id).unwrap();
    let (pw_enc, blob_enc) = (row.password_enc.clone().unwrap(), row.session.clone().unwrap().blob_enc);
    assert_eq!(readable(h.dir.path(), &h.dir.path().join("accounts.db"), &id), (true, true));
    let snap = h.backup_files().into_iter().find(|f| f.starts_with("snap-")).unwrap();

    h.ok("POST", &format!("/api/accounts/{id}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    h.ok("DELETE", &format!("/api/accounts/{id}"), None).await;
    assert!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().iter().all(|a| a["id"] != id));

    let files = h.backup_files();
    assert!(files.contains(&snap), "the snapshot is kept: {files:?}");
    for f in &files {
        let path = h.dir.path().join("backups").join(f);
        let backup = lam::store::read_backup(&path).unwrap();
        let Some(row) = backup.iter().find(|a| a.id == id) else {
            assert_ne!(f, &snap, "the snapshot still holds the record");
            continue;
        };
        assert_eq!(row.riot_id.as_deref(), Some("Gone#TW2"), "{f}");
        assert_eq!(readable(h.dir.path(), &path, &id), (false, false), "{f}");
        assert!(readable(h.dir.path(), &path, &kept).0, "other accounts still open: {f}");
    }
    let keys = lam::vault::Keys::load(h.dir.path(), Arc::new(FakeKeystore)).unwrap();
    assert!(keys.open(&pw_enc).is_err() && keys.open(&blob_enc).is_err(), "the ciphertext taken before the deletion");

    h.ok("POST", &format!("/api/backups/{snap}/restore"), None).await;
    let v = h.account(&id).await;
    assert_eq!(v["riot_id"], "Gone#TW2", "the record comes back");
    assert_eq!((v["has_password"].clone(), v["session"].clone()), (json!(false), Value::Null), "credentials do not");
    assert_eq!(h.account(&kept).await["has_password"], true);
}

/// 新增與編輯：型別不對一律 400、訊息指出是哪個欄位，什麼都不動（不默默當成沒給、false 或空字串）；null 照舊是清空
#[tokio::test]
async fn account_fields_of_the_wrong_type_are_rejected_naming_the_field() {
    let h = h();
    for (body, label) in [
        (json!({ "nickname": "合成甲", "riot_id": 5 }), "Riot ID"),
        (json!({ "nickname": "合成甲", "notes": 5 }), "備註"),
        (json!({ "nickname": "合成甲", "password": 123 }), "密碼"),
        (json!({ "nickname": "合成甲", "group_id": "1" }), "群組"),
    ] {
        let (status, v) = h.call("POST", "/api/accounts", Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {v}");
        assert!(v["error"].as_str().unwrap().contains(label), "{body}: {v}");
    }
    assert_eq!(h.ok("GET", "/api/accounts", None).await, json!([]), "nothing was created");

    let id = h.create(json!({ "nickname": "合成乙", "riot_id": "Synth#TW2", "notes": "原本" })).await;
    let before = h.account(&id).await;
    for (body, label) in [
        (json!({ "nickname": 5 }), "暱稱"),
        (json!({ "riot_id": 5 }), "Riot ID"),
        (json!({ "notes": 5 }), "備註"),
        (json!({ "pinned": "yes" }), "置頂"),
        (json!({ "group_id": "1" }), "群組"),
    ] {
        let (status, v) = h.call("PATCH", &format!("/api/accounts/{id}"), Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {v}");
        assert!(v["error"].as_str().unwrap().contains(label), "{body}: {v}");
    }
    assert_eq!(h.account(&id).await, before, "nothing changed");

    h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "riot_id": null, "notes": null, "pinned": null })))
        .await;
    let v = h.account(&id).await;
    assert_eq!((v["riot_id"].clone(), v["notes"].clone(), v["pinned"].clone()), (Value::Null, json!(""), json!(false)));
}

/// PATCH 帶不認得的欄位：整個請求 400、同一次送的其他欄位也不改
#[tokio::test]
async fn patching_an_unknown_field_is_refused_and_changes_nothing() {
    let h = h();
    let id = h.create(json!({ "nickname": "合成丙" })).await;
    let before = h.account(&id).await;
    let (status, v) =
        h.call("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "nickname": "改名", "no_such_field": 1 }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"].as_str().unwrap().contains("不能修改欄位"), "{v}");
    assert_eq!(h.account(&id).await, before, "nothing changed");
}

/// 封存的帳號照樣能存、改、刪密碼（封存只是從主清單隱藏，憑證留著）
#[tokio::test]
async fn an_archived_account_can_still_get_a_password() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "nickname": "封存的號" })).await;
    h.ok("POST", &format!("/api/accounts/{id}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    let v = h.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": "pw-archived" }))).await;
    assert_eq!(v["has_password"], true);
    h.ok("POST", &format!("/api/accounts/{id}/copy"), Some(json!({ "field": "password" }))).await;
    assert_eq!(h.os.s().clipboard, Some(("pw-archived".into(), true)));
    let v = h.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": "" }))).await;
    assert_eq!(v["has_password"], false);
}

/// 轉換表：使用中 ⇄ 封存，不能轉成自己現在的狀態、不認得的狀態；永久刪除只限封存，而且要解鎖
#[tokio::test]
async fn archive_restore_and_delete_follow_the_transition_table() {
    let h = h();
    let id = h.create(json!({ "nickname": "舊號" })).await;
    let path = format!("/api/accounts/{id}/lifecycle");
    let to = |state: &str| h.call("POST", &path, Some(json!({ "to": state })));
    let (status, v) = to("Active").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "already active: {v}");
    let (status, v) = to("Bogus").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unknown state: {v}");
    assert_eq!(h.account(&id).await["lifecycle"], "Active");
    let (status, v) = to("Archived").await;
    assert_eq!((status, v["lifecycle"].as_str()), (StatusCode::OK, Some("Archived")));
    let (status, v) = to("Archived").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "already archived: {v}");
    let (status, v) = to("Active").await;
    assert_eq!((status, v["lifecycle"].as_str()), (StatusCode::OK, Some("Active")));

    let (status, _) = h.call("DELETE", &format!("/api/accounts/{id}"), None).await;
    assert_eq!(status, StatusCode::LOCKED);
    h.unlock().await;
    let (status, _) = h.call("DELETE", &format!("/api/accounts/{id}"), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "only archived accounts can be deleted");
    assert_eq!(h.account(&id).await["lifecycle"], "Active");
    h.ok("POST", &path, Some(json!({ "to": "Archived" }))).await;
    h.ok("POST", "/api/lock", None).await;
    let (status, _) = h.call("DELETE", &format!("/api/accounts/{id}"), None).await;
    assert_eq!(status, StatusCode::LOCKED, "archived but locked");
    h.unlock().await;
    h.ok("DELETE", &format!("/api/accounts/{id}"), None).await;
    assert!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().is_empty());
}

// ---- 群組 ----

#[tokio::test]
async fn groups_can_be_created_renamed_and_deleted() {
    let h = h();
    assert_eq!(h.ok("GET", "/api/groups", None).await, json!([{ "id": 1, "name": "預設" }]));
    let g = h.ok("POST", "/api/groups", Some(json!({ "name": " 積分 " }))).await;
    assert_eq!(g["name"], "積分", "name trimmed");
    let gid = g["id"].as_i64().unwrap();
    assert_eq!(h.call("POST", "/api/groups", Some(json!({ "name": "積分" }))).await.0, StatusCode::CONFLICT);
    assert_eq!(h.call("POST", "/api/groups", Some(json!({ "name": "  " }))).await.0, StatusCode::BAD_REQUEST);

    let plain = h.create(json!({ "nickname": "預設的號" })).await;
    assert_eq!(h.account(&plain).await["group_id"], 1, "new accounts start in the default group");
    let id = h.create(json!({ "nickname": "分組的號", "group_id": gid })).await;
    assert_eq!(h.account(&id).await["group_id"], gid);
    let (status, _) = h.call("POST", "/api/accounts", Some(json!({ "nickname": "X", "group_id": 999 }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = h.call("PATCH", &format!("/api/accounts/{plain}"), Some(json!({ "group_id": 999 }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    h.ok("PATCH", &format!("/api/accounts/{plain}"), Some(json!({ "group_id": gid }))).await;

    h.ok("PATCH", "/api/groups/1", Some(json!({ "name": "主號" }))).await;
    let (status, _) = h.call("PATCH", &format!("/api/groups/{gid}"), Some(json!({ "name": "主號" }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(h.call("DELETE", "/api/groups/1", None).await.0, StatusCode::BAD_REQUEST, "default group stays");
    h.ok("DELETE", &format!("/api/groups/{gid}"), None).await;
    assert_eq!(h.ok("GET", "/api/groups", None).await, json!([{ "id": 1, "name": "主號" }]));
    assert_eq!(h.account(&id).await["group_id"], 1, "accounts move back to the default group");
    assert_eq!(h.account(&plain).await["group_id"], 1);
    assert_eq!(h.call("DELETE", &format!("/api/groups/{gid}"), None).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn import_puts_new_accounts_into_the_chosen_group() {
    let h = h();
    let gid = h.ok("POST", "/api/groups", Some(json!({ "name": "新號" }))).await["id"].clone();
    let r = h.ok("POST", "/api/import", Some(json!({ "text": "甲,acc1,,,,\n乙,acc2,,,,", "group_id": gid }))).await;
    assert_eq!(r["imported"], 2);
    let list = h.ok("GET", "/api/accounts", None).await;
    assert!(list.as_array().unwrap().iter().all(|a| a["group_id"] == gid));
    let (status, _) = h.call("POST", "/api/import", Some(json!({ "text": "丙,acc3,,,,", "group_id": 999 }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

// ---- 匯入、備份、重啟 ----

#[tokio::test]
async fn import_previews_skips_duplicates_and_writes_atomically() {
    let h = h();
    h.create(json!({ "nickname": "已存在", "login_name": "dup1" })).await;
    let text = "暱稱\t登入帳號\t密碼\tRiot ID\t區服\t備註\n新號\tnew1\tpw1\tNew#TW2\tTW2\t備註, 有逗號\n重複\tdup1\t\t\t\t\n\t\t\t\t\t\n只有RiotID\t\t\tOnly#TW2\t\t";
    let preview = h.ok("POST", "/api/import/preview", Some(json!({ "text": text }))).await;
    let statuses: Vec<&str> = preview.as_array().unwrap().iter().map(|r| r["status"].as_str().unwrap()).collect();
    assert_eq!(statuses, ["header", "new", "duplicate", "new"], "the header row is shown as skipped");
    assert!(!preview.to_string().contains("pw1"), "preview masks passwords");

    let (status, _) = h.call("POST", "/api/import", Some(json!({ "text": text }))).await;
    assert_eq!(status, StatusCode::LOCKED, "rows with passwords need unlock");
    assert_eq!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().len(), 1, "nothing half-written");
    h.unlock().await;
    assert_eq!(h.ok("POST", "/api/import", Some(json!({ "text": text }))).await["imported"], 2);
    let list = h.ok("GET", "/api/accounts", None).await;
    let new = list.as_array().unwrap().iter().find(|a| a["login_name"] == "new1").unwrap();
    assert_eq!(new["has_password"], true);
    assert_eq!(new["notes"], "備註, 有逗號");
    assert!(h.backup_files().iter().any(|f| f.starts_with("snap-") && f.ends_with("before-import.db")));
}

#[tokio::test]
async fn restore_previews_impact_then_replaces_data() {
    let h = h();
    h.unlock().await;
    let keep = h.create(json!({ "nickname": "保留" })).await;
    let daily = h.ok("GET", "/api/backups", None).await[0]["name"].as_str().unwrap().to_string();
    // 今天的備份會被後續變更覆寫，所以先把它複製成快照名稱再操作
    std::fs::copy(h.dir.path().join("backups").join(&daily), h.dir.path().join("backups/snap-1000000000000-test.db"))
        .unwrap();
    h.create(json!({ "nickname": "之後新增" })).await;
    h.ok("PATCH", &format!("/api/accounts/{keep}"), Some(json!({ "notes": "改過" }))).await;

    let p = h.ok("GET", "/api/backups/snap-1000000000000-test.db/preview", None).await;
    assert_eq!(
        (p["in_backup"].as_i64(), p["current"].as_i64(), p["removed"].as_i64(), p["changed"].as_i64()),
        (Some(1), Some(2), Some(1), Some(1))
    );
    h.ok("POST", "/api/backups/snap-1000000000000-test.db/restore", None).await;
    let list = h.ok("GET", "/api/accounts", None).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["notes"], "");
    let (status, _) = h.call("GET", "/api/backups/..%2Faccounts.db/preview", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn restart_starts_locked_and_does_not_replay_jobs() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let H { dir, .. } = h;
    let h2 = build(dir);
    assert!(!h2.app.is_unlocked());
    assert_eq!(h2.ok("GET", "/api/job", None).await, Value::Null);
    assert_eq!(h2.account(&a).await["session"], "Linked", "data and key survive restart");
    h2.unlock().await;
    h2.riot.register(b"blob-a", identity("puuid-a", "Alpha#TW2"));
    h2.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(h2.wait_job().await["stage"], "Done", "stored session decrypts after restart");
}

// ---- 切帳途中的其他寫入 ----

#[tokio::test]
async fn edits_made_during_a_switch_survive_it() {
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let c = h.create(json!({ "nickname": "Gamma", "riot_id": "Gamma#TW2" })).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": c }))).await;
    h.wait_stage("AwaitingUser").await;
    h.ok("PATCH", &format!("/api/accounts/{c}"), Some(json!({ "notes": "切換中改的", "pinned": true }))).await;
    h.riot.user_logs_in(b"blob-c", identity("puuid-c", "Gamma#TW2"));
    assert_eq!(h.wait_job().await["stage"], "Done");
    let v = h.account(&c).await;
    assert_eq!(v["session"], "Linked");
    assert_eq!(v["notes"], "切換中改的");
    assert_eq!(v["pinned"], true);
}

#[tokio::test]
async fn an_account_being_switched_to_cannot_be_deleted() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "nickname": "舊號", "riot_id": "Old#TW2" })).await;
    h.ok("POST", &format!("/api/accounts/{id}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": id }))).await;
    h.wait_stage("AwaitingUser").await;
    let (status, _) = h.call("DELETE", &format!("/api/accounts/{id}"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    h.ok("DELETE", "/api/job", None).await;
    h.wait_job().await;
    h.ok("DELETE", &format!("/api/accounts/{id}"), None).await;
    assert!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn opgg_link_must_be_a_web_address() {
    let h = h();
    let (status, _) =
        h.call("POST", "/api/accounts", Some(json!({ "nickname": "X", "opgg_url": "javascript:alert(1)" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let id = h.create(json!({ "nickname": "X", "opgg_url": "https://op.gg/lol/summoners/tw/X-TW2" })).await;
    let (status, _) =
        h.call("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "opgg_url": " JavaScript:alert(1)" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(h.account(&id).await["opgg_url"], "https://op.gg/lol/summoners/tw/X-TW2");
    h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "opgg_url": null }))).await;
}

// ---- 銷毀與資料安全 ----

/// 銷毀時有備份被別的程式開著（防毒、同步軟體）：銷毀不用碰備份，照常完成；那份備份之後照常能預覽與還原，
/// 帳號回到快照的樣子，被銷毀的密碼不回來。只刪密碼時，同一筆保存的登入不受影響
#[tokio::test]
async fn a_backup_held_by_another_program_while_removing_a_password_still_restores_without_it() {
    use std::os::windows::fs::OpenOptionsExt;
    let h = h();
    h.unlock().await;
    let id = h.linked("SyntheticHeld", "synthetic-held", b"synthetic-held-session").await;
    h.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": "pw-gone" }))).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await; // 產生一份含密碼的快照
    let snap = h.backup_files().into_iter().find(|f| f.starts_with("snap-")).unwrap();
    // 模擬防毒或同步軟體開著這份快照：可以讀，不能寫、不能換掉
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ
        .open(h.dir.path().join("backups").join(&snap))
        .unwrap();

    let v = h.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": "" }))).await;
    assert_eq!(v["has_password"], false, "the removal itself succeeds");
    let status = h.ok("GET", "/api/status", None).await;
    assert_eq!(status["backup_error"], Value::Null, "{status}");
    assert!(status.get("purge_pending").is_none(), "{status}");
    assert_eq!(readable(h.dir.path(), &h.dir.path().join("backups").join(&snap), &id), (false, true));

    h.ok("GET", &format!("/api/backups/{snap}/preview"), None).await;
    drop(held);
    h.ok("POST", &format!("/api/backups/{snap}/restore"), None).await;
    let v = h.account(&id).await;
    assert_eq!(v["lifecycle"], "Active", "the record goes back to the snapshot");
    assert_eq!(v["has_password"], false, "the destroyed password stays destroyed");
    assert_eq!(v["session"], "Linked", "the saved login was not destroyed");
    let (status, _) = h.call("POST", &format!("/api/accounts/{id}/copy"), Some(json!({ "field": "password" }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_missing_key_file_is_not_silently_replaced_when_secrets_exist() {
    let h = h();
    h.unlock().await;
    h.create(json!({ "nickname": "有密碼", "password": "pw" })).await;
    let H { dir, app, router, .. } = h;
    drop((app, router));
    let key = dir.path().join(lam::vault::KEYRING_FILE);
    std::fs::remove_file(&key).unwrap();
    let deps = || Deps {
        riot: Arc::new(FakeRiot::default()),
        os: Arc::new(FakeOs::default()),
        keystore: Arc::new(FakeKeystore),
        clock: Arc::new(FakeClock(AtomicI64::new(T0))),
        timing: fakes::fast_timing(),
        data_dir: dir.path().to_path_buf(),
    };
    let e = App::new(deps()).err().expect("refuses to start");
    assert!(e.contains("金鑰圈") && e.contains("放回"), "{e}");
    assert!(!key.exists(), "no new keyring generated");
}

#[tokio::test]
async fn enrolling_a_record_with_nothing_to_compare_does_not_link_whoever_logs_in() {
    let h = h();
    h.unlock().await;
    h.riot.register(b"blob-x", identity("puuid-x", "X#TW2"));
    h.riot.sign_in_with(b"blob-x");
    let c = h.create(json!({ "nickname": "沒填身分" })).await;
    // 擋在動客戶端之前：不然要先被登出、白登一次才知道
    let (status, v) = h.call("POST", "/api/switch", Some(json!({ "account_id": c }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"].as_str().unwrap().contains("連結目前登入"), "{v}");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(&b"blob-x"[..]), "client untouched");
    assert_eq!(h.account(&c).await["session"], Value::Null);

    // 只有登入帳號也能核對
    let d = h.create(json!({ "nickname": "只有帳號", "login_name": "LOGIN-puuid-y" })).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": d }))).await;
    h.wait_stage("AwaitingUser").await;
    h.riot.user_logs_in(b"blob-y", identity("puuid-y", "Y#TW2"));
    assert_eq!(h.wait_job().await["stage"], "Done");
    let v = h.account(&d).await;
    assert_eq!((v["session"].as_str(), v["riot_id"].as_str()), (Some("Linked"), Some("Y#TW2")));
}

#[tokio::test]
async fn the_list_puts_the_most_recent_activity_first_and_a_new_account_counts_as_activity() {
    let h = h();
    h.unlock().await;
    let order = || async {
        let list = h.ok("GET", "/api/accounts", None).await;
        list.as_array().unwrap().iter().map(|a| a["nickname"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    let old = h.create(json!({ "nickname": "舊的", "login_name": "login-puuid-o" })).await;
    h.clock.advance(1000);
    h.create(json!({ "nickname": "中間" })).await;
    h.clock.advance(1000);
    // 用過「舊的」：它變成最近活動
    h.ok("POST", "/api/switch", Some(json!({ "account_id": old }))).await;
    h.wait_stage("AwaitingUser").await;
    h.riot.user_logs_in(b"blob-o", identity("puuid-o", "Old#TW2"));
    assert_eq!(h.wait_job().await["stage"], "Done");
    assert_eq!(order().await, ["舊的", "中間"]);
    // 剛新增、還沒用過的排在最前面，不是掉到最後
    h.clock.advance(1000);
    h.create(json!({ "nickname": "剛新增" })).await;
    assert_eq!(order().await, ["剛新增", "舊的", "中間"]);
}

#[tokio::test]
async fn a_login_name_reported_a_moment_after_sign_in_still_matches_the_record() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "login_name": "login-puuid-y" })).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": id }))).await;
    h.wait_stage("AwaitingUser").await;
    // 剛登入的瞬間 Riot Client 還沒填好 userInfo：有 puuid 和 Riot ID，登入帳號還沒有
    let mut partial = identity("puuid-y", "Yuki#TW2");
    partial.login_name = None;
    h.riot.user_logs_in(b"blob-y", partial);
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.riot.s().signed_in = Some(identity("puuid-y", "Yuki#TW2"));
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.account(&id).await["session"], "Linked");
}

#[tokio::test]
async fn a_different_login_name_says_it_was_the_login_name_that_differed() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "login_name": "someone-else" })).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": id }))).await;
    h.wait_stage("AwaitingUser").await;
    h.riot.user_logs_in(b"blob-y", identity("puuid-y", "Yuki#TW2"));
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed", "{job}");
    let msg = job["message"].as_str().unwrap();
    assert!(msg.contains("登入帳號跟這筆紀錄填的不同") && !msg.contains("Riot ID 不同"), "{msg}");
    assert_eq!(h.account(&id).await["session"], Value::Null);
}

#[tokio::test]
async fn an_account_added_with_only_login_and_password_fills_in_after_the_first_login() {
    let h = h();
    h.unlock().await;
    let (status, _) = h.call("POST", "/api/accounts", Some(json!({ "password": "pw" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "nothing to identify it by");
    let id = h.create(json!({ "login_name": "login-puuid-y", "password": "pw" })).await;
    let v = h.account(&id).await;
    assert_eq!((v["nickname"].as_str(), v["has_password"].as_bool()), (Some("login-puuid-y"), Some(true)));

    h.ok("POST", "/api/switch", Some(json!({ "account_id": id }))).await;
    h.wait_stage("AwaitingUser").await;
    h.riot.user_logs_in(b"blob-y", identity("puuid-y", "Yuki#TW2"));
    assert_eq!(h.wait_job().await["stage"], "Done");
    let v = h.account(&id).await;
    assert_eq!(v["nickname"], "Yuki#TW2", "automatic name follows the full Riot ID");
    assert_eq!((v["riot_id"].as_str(), v["region"].as_str()), (Some("Yuki#TW2"), Some("TW2")));

    // 自己取的暱稱不會被蓋掉
    let named = h.create(json!({ "nickname": "主號", "login_name": "login-puuid-z" })).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": named }))).await;
    h.wait_stage("AwaitingUser").await;
    h.riot.user_logs_in(b"blob-z", identity("puuid-z", "Zed#TW2"));
    assert_eq!(h.wait_job().await["stage"], "Done");
    assert_eq!(h.account(&named).await["nickname"], "主號");
}

#[tokio::test]
async fn import_accepts_rows_with_only_a_login_name() {
    let h = h();
    let n = h.ok("POST", "/api/import", Some(json!({ "text": ",acc7,,,," }))).await;
    assert_eq!(n["imported"], 1);
    let list = h.ok("GET", "/api/accounts", None).await;
    assert_eq!(list[0]["nickname"], "acc7");
}

#[tokio::test]
async fn import_keeps_passwords_intact_and_understands_spreadsheet_csv() {
    let h = h();
    h.unlock().await;
    let text = "\n暱稱,登入帳號,密碼\n\"逗號\",\"l1\",\"pa,ss\",\"A#TW2\",TW2\nq2\tl2\t  spaced pw  \tB#TW2\n\"引號\",l3,\"say \"\"hi\"\"\",,,\n";
    let rows = h.ok("POST", "/api/import/preview", Some(json!({ "text": text }))).await;
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(rows[0]["status"], "header", "header after a blank first line skipped: {rows:?}");
    assert_eq!((rows[1]["nickname"].as_str(), rows[1]["riot_id"].as_str()), (Some("逗號"), Some("A#TW2")));
    assert_eq!(h.ok("POST", "/api/import", Some(json!({ "text": text }))).await["imported"], 3);
    let list = h.ok("GET", "/api/accounts", None).await;
    let id_of = |l: &str| {
        list.as_array().unwrap().iter().find(|a| a["login_name"] == l).unwrap()["id"].as_str().unwrap().to_string()
    };
    let mut pws = std::collections::HashMap::new();
    for l in ["l1", "l2", "l3"] {
        h.ok("POST", &format!("/api/accounts/{}/copy", id_of(l)), Some(json!({ "field": "password" }))).await;
        pws.insert(l, h.os.s().clipboard.clone().unwrap().0);
    }
    let pw = |l: &str| pws[l].clone();
    assert_eq!(pw("l1"), "pa,ss");
    assert_eq!(pw("l2"), "  spaced pw  ");
    assert_eq!(pw("l3"), "say \"hi\"");
}

#[tokio::test]
async fn adding_or_editing_into_a_duplicate_login_or_riot_id_is_refused() {
    let h = h();
    let a = h.create(json!({ "nickname": "主號", "riot_id": "Main#TW2", "login_name": "acc1" })).await;
    let (status, v) = h.call("POST", "/api/accounts", Some(json!({ "riot_id": "main#tw2" }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    let (status, _) = h.call("POST", "/api/accounts", Some(json!({ "login_name": "ACC1" }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let b = h.create(json!({ "nickname": "副號" })).await;
    let (status, _) = h.call("PATCH", &format!("/api/accounts/{b}"), Some(json!({ "login_name": "acc1" }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    // 自己存回自己的值不算重複
    h.ok("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "riot_id": "Main#TW2", "login_name": "acc1" }))).await;
}

#[tokio::test]
async fn malformed_json_gets_a_readable_400() {
    let h = h();
    let id = h.create(json!({ "nickname": "x" })).await;
    let path = format!("/api/accounts/{id}/lifecycle");
    let (status, v) = h.call("POST", &path, Some(json!({ "to": 12.5 }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(v["error"].as_str().unwrap().contains("格式不對"), "{v}");
    let req = Request::builder()
        .method("POST")
        .uri(&path)
        .header("host", format!("127.0.0.1:{PORT}"))
        .header("origin", format!("http://127.0.0.1:{PORT}"))
        .header("x-lam", "1")
        .header("cookie", format!("lam_token={}", h.token))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"to": "Archived""#))
        .unwrap();
    let (status, v) = h.raw(req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(v["error"].as_str().unwrap().contains("格式不對"), "{v}");
    assert_eq!(h.account(&id).await["lifecycle"], "Active", "nothing changed");
}

/// 永久刪除只刪助手自己的紀錄與金鑰，不碰 Riot Client 自己的登入狀態檔（那是客戶端的「保持登入」）：
/// 客戶端開著時不會被關掉，之後客戶端關掉、助手重開也不會清掉它
#[tokio::test]
async fn deleting_the_signed_in_account_never_touches_the_clients_own_login_file() {
    for running in [true, false] {
        let h = h();
        h.unlock().await;
        let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
        h.riot.s().running = running;
        h.riot.s().calls.clear();
        h.ok("POST", &format!("/api/accounts/{a}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
        h.ok("DELETE", &format!("/api/accounts/{a}"), None).await;
        h.app.tick();
        assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-a".as_slice()), "running={running}");
        assert!(h.riot.calls().is_empty(), "the client is never touched: {:?}", h.riot.calls());

        h.riot.s().running = false;
        h.riot.s().signed_in = None;
        h.app.tick();
        let h = h.restart();
        h.app.tick();
        assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-a".as_slice()), "running={running}");
    }
}

#[tokio::test]
async fn deleting_an_account_that_is_not_the_last_login_leaves_the_client_alone() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let _b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.s().running = false;
    h.ok("POST", &format!("/api/accounts/{a}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    h.ok("DELETE", &format!("/api/accounts/{a}"), None).await;
    h.app.tick();
    assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-b".as_slice()));
}

#[tokio::test]
async fn a_panic_during_a_switch_fails_the_job_instead_of_leaving_it_stuck() {
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().shutdown_panics = true;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed");
    assert!(job["message"].as_str().unwrap().contains("內部錯誤"), "{job}");

    h.riot.s().shutdown_panics = false;
    let next = h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_ne!(next["id"], job["id"], "a new job starts");
    assert_eq!(h.wait_job().await["stage"], "Done");
}

#[tokio::test]
async fn switching_is_blocked_before_closing_the_client_when_it_cannot_be_restarted() {
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().calls.clear();

    h.riot.s().client_missing = Some("找不到 Riot Client".into());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(h.wait_job().await["stage"], "Blocked");
    assert!(h.riot.calls().is_empty(), "client was never touched");
    // 保存的登入解不開（資料損毀）不再擋：當作沒有保存登入、走登入畫面（見 hardening.rs 第 6 輪 QA6-1）
}

#[tokio::test]
async fn leaving_a_game_without_seeing_the_end_screen_still_syncs_rank() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().league = LeagueState::Phase("InProgress".into());
    lam::rank::game_tick(&h.app);
    h.riot.s().ranked = Ok(RankedStats { solo: rank("SILVER", Some("I"), 66), flex: Ok(None) });
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    lam::rank::game_tick(&h.app);
    for _ in 0..200 {
        if h.account(&a).await["rank_solo"]["lp"] == 66 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("rank not synced after leaving the game");
}

// ---- 牌位徽章 ----

#[tokio::test]
async fn tier_crests_are_served_and_unknown_names_are_not() {
    let h = h();
    let get = |path: &str| {
        Request::builder().uri(path).header("host", format!("127.0.0.1:{PORT}")).body(Body::empty()).unwrap()
    };
    let res = h.router.clone().oneshot(get("/crests/gold.svg")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "image/svg+xml");
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert!(body.starts_with(b"<svg"));
    for bad in ["/crests/wood.svg", "/crests/gold.png", "/crests/..%2Fapp.js", "/crests/GOLD.svg"] {
        let res = h.router.clone().oneshot(get(bad)).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{bad}");
    }
}

#[tokio::test]
async fn favicon_is_served_without_a_session() {
    let h = h();
    let req =
        Request::builder().uri("/favicon.ico").header("host", format!("127.0.0.1:{PORT}")).body(Body::empty()).unwrap();
    let res = h.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "image/x-icon");
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert!(body.starts_with(&[0, 0, 1, 0]), "ICO 檔頭");
}

#[tokio::test]
async fn inter_font_is_served_as_woff2() {
    let h = h();
    let req = Request::builder()
        .uri("/fonts/InterVariable.woff2")
        .header("host", format!("127.0.0.1:{PORT}"))
        .body(Body::empty())
        .unwrap();
    let res = h.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "font/woff2");
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert!(body.starts_with(b"wOF2"), "WOFF2 檔頭");
}

// ---- 我的遊戲設定（LoL 的 Config\PersistedSettings.json）----

/// 合成的設定檔：開頭帶 BOM（正式檔案就是這樣），內容不是任何真帳號的
fn persisted(tag: &str) -> Vec<u8> {
    let body = json!({ "description": "synthetic", "files": [{ "name": "Game.cfg", "sections": [{ "name": "General", "settings": [{ "name": "Tag", "value": tag }] }] }] });
    [b"\xEF\xBB\xBF".as_slice(), body.to_string().as_bytes()].concat()
}

/// 合成的設定檔，照 Game.cfg／Input.ini 的區段排（值一律是字串，跟真的檔一樣；內容不是任何真帳號的）
fn persisted_with(game: Value, input: Value) -> Vec<u8> {
    let sections = |v: &Value| -> Vec<Value> {
        v.as_object()
            .unwrap()
            .iter()
            .map(|(s, kv)| {
                let settings: Vec<Value> =
                    kv.as_object().unwrap().iter().map(|(k, v)| json!({ "name": k, "value": v })).collect();
                json!({ "name": s, "settings": settings })
            })
            .collect()
    };
    let body = json!({ "description": "synthetic", "files": [
        { "name": "Game.cfg", "sections": sections(&game) },
        { "name": "Input.ini", "sections": sections(&input) },
    ] });
    [b"\xEF\xBB\xBF".as_slice(), body.to_string().as_bytes()].concat()
}

/// 主號存下的設定（字串，跟檔案一樣）
fn main_file() -> Vec<u8> {
    persisted_with(
        json!({ "General": { "CursorScale": "0.7500", "EnableTargetedAttackMove": "1" }, "Chat": { "Transparency": "0.2" } }),
        json!({ "GameEvents": { "evtCastSpell1": "[a]" } }),
    )
}

/// 小號在 LoL 客戶端裡原本的設定（有型別，跟 LCU 一樣）
fn smurf_lcu() -> LeagueSettings {
    LeagueSettings {
        game: json!({ "General": { "CursorScale": 0.5, "EnableTargetedAttackMove": false, "Untouched": 3 } }),
        input: json!({ "GameEvents": { "evtCastSpell1": "[q]", "evtChat": "[Return]" } }),
    }
}

/// 小號自己的設定檔（LoL 載入時寫的）
fn smurf_file() -> Vec<u8> {
    persisted_with(
        json!({ "General": { "CursorScale": "0.5000", "EnableTargetedAttackMove": "0" }, "Chat": { "Transparency": "0.9" } }),
        json!({ "GameEvents": { "evtCastSpell1": "[q]" } }),
    )
}

/// 小號套用主號設定後，LoL 客戶端裡應該是的樣子（LCU 沒有的聊天區段不在這裡）
fn smurf_lcu_applied() -> LeagueSettings {
    LeagueSettings {
        game: json!({ "General": { "CursorScale": 0.75, "EnableTargetedAttackMove": true, "Untouched": 3 } }),
        input: json!({ "GameEvents": { "evtCastSpell1": "[a]", "evtChat": "[Return]" } }),
    }
}

/// 設定檔裡某一項的值（沒有這項是空字串）
fn file_value(file: &std::path::Path, f: &str, section: &str, name: &str) -> String {
    let bytes = std::fs::read(file).unwrap();
    let v: Value = serde_json::from_slice(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes)).unwrap();
    v["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["name"] == f)
        .flat_map(|x| x["sections"].as_array().unwrap())
        .filter(|s| s["name"] == section)
        .flat_map(|s| s["settings"].as_array().unwrap())
        .find(|kv| kv["name"] == name)
        .map(|kv| kv["value"].as_str().unwrap().to_string())
        .unwrap_or_default()
}

/// 假的 LoL 安裝資料夾（有 Config），並讓自動偵測指到它；回傳資料夾與設定檔路徑
fn fake_league(h: &H) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("Config")).unwrap();
    let file = dir.path().join("Config").join("PersistedSettings.json");
    h.riot.s().persisted_settings_default = Some(file.clone());
    (dir, file)
}

#[tokio::test]
async fn my_game_settings_are_captured_from_one_account_and_applied_to_another_through_the_league_client() {
    let h = h();
    h.unlock().await;
    let (_lol, file) = fake_league(&h);
    let main = h.linked("SyntheticMain", "synthetic-main", b"synthetic-main-session").await;
    assert_eq!(h.ok("GET", "/api/status", None).await["game_settings"], Value::Null);

    // LoL 客戶端開著、而且載入完這個帳號的設定才擷取：在那之前檔案可能還是上一個帳號的
    std::fs::write(&file, main_file()).unwrap();
    let (status, _) = h.call("POST", "/api/game-settings/capture", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "LoL closed: the file may belong to someone else");
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    h.riot.s().league_settings_ready = false;
    let (status, v) = h.call("POST", "/api/game-settings/capture", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "still loading this account's settings: {v}");
    assert!(v["error"].as_str().unwrap().contains("載入"), "{v}");
    h.riot.s().league_settings_ready = true;
    let v = h.ok("POST", "/api/game-settings/capture", None).await;
    assert_eq!(v["captured_at"], T0);
    assert_eq!(v["source"], "SyntheticMain");
    let st = h.ok("GET", "/api/status", None).await;
    assert_eq!(st["game_settings"]["source"], "SyntheticMain");
    assert!(st["game_settings"].get("data").is_none(), "status never carries the file itself");

    // 切到小號：它的客戶端載入了自己的設定。套用是把不一樣的項目寫進設定檔、請 LoL 重讀（每場打完它自己也會重讀），
    // 所以 LCU 沒開放的聊天設定也套得上；之後讓 LoL 把記憶體寫回檔案，讀回來確認
    let alt = h.linked("SyntheticAlt", "synthetic-alt", b"synthetic-alt-session").await;
    assert_ne!(alt, main);
    h.riot.s().league_settings.insert("synthetic-alt".into(), smurf_lcu());
    std::fs::write(&file, smurf_file()).unwrap();
    h.riot.s().calls.clear();
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(v["target"], "SyntheticAlt");
    assert_eq!(v["changed"], 4, "three the client exposes plus the chat setting it does not: {v}");
    assert_eq!(v["unconfirmed"], 0, "{v}");
    assert_eq!(h.riot.s().league_settings["synthetic-alt"], smurf_lcu_applied());
    assert_eq!(
        h.riot.calls(),
        ["reload", "patch_game"],
        "reload the file, then an unchanged value so LoL writes it back"
    );
    assert_eq!(
        file_value(&file, "Game.cfg", "Chat", "Transparency"),
        "0.2",
        "still there after LoL wrote its memory back"
    );

    // 已經一樣：不再送
    h.riot.s().calls.clear();
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(v["changed"], 0);
    assert!(h.riot.calls().is_empty());

    // 重開助手還在；刪掉就沒了
    let h = h.restart();
    assert_eq!(h.ok("GET", "/api/status", None).await["game_settings"]["source"], "SyntheticMain");
    h.ok("DELETE", "/api/game-settings", None).await;
    assert_eq!(h.ok("GET", "/api/status", None).await["game_settings"], Value::Null);
    let (status, v) = h.call("POST", "/api/game-settings/apply", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("還沒"), "{v}");
}

#[tokio::test]
async fn game_settings_are_not_written_during_a_game_a_switch_or_with_the_client_closed() {
    let h = h();
    h.unlock().await;
    let (_lol, file) = fake_league(&h);
    let id = h.linked("SyntheticGamer", "synthetic-gamer", b"synthetic-gamer-session").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    std::fs::write(&file, main_file()).unwrap();
    h.ok("POST", "/api/game-settings/capture", None).await;
    h.riot.s().league_settings.insert("synthetic-gamer".into(), smurf_lcu());
    h.riot.s().calls.clear();
    let untouched = || {
        assert_eq!(h.riot.s().league_settings["synthetic-gamer"], smurf_lcu());
        assert!(!h.riot.calls().iter().any(|c| c.starts_with("patch") || c == "reload"), "{:?}", h.riot.calls());
    };

    // 遊戲正在載入、等待結算
    for phase in ["GameStart", "InProgress", "WaitingForStats"] {
        h.riot.s().league = LeagueState::Phase(phase.into());
        assert_eq!(h.call("POST", "/api/game-settings/apply", None).await.0, StatusCode::CONFLICT, "{phase}");
    }
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    h.riot.s().game_running = true;
    assert_eq!(h.call("POST", "/api/game-settings/apply", None).await.0, StatusCode::CONFLICT, "game process running");
    h.riot.s().game_running = false;

    // 客戶端沒開
    h.riot.s().league = LeagueState::NotRunning;
    assert_eq!(h.call("POST", "/api/game-settings/apply", None).await.0, StatusCode::CONFLICT, "client closed");
    untouched();

    // 切帳進行中不寫
    {
        let mut s = h.riot.s();
        s.league = LeagueState::Phase("Lobby".into());
        s.signed_in = None;
        s.shutdown_delay = Duration::from_millis(100);
    }
    h.ok("POST", "/api/switch", Some(json!({ "account_id": id }))).await;
    assert_eq!(h.call("POST", "/api/game-settings/apply", None).await.0, StatusCode::CONFLICT);
    h.wait_job().await;
    untouched();

    // 選角中可以（遊戲開始時才讀設定）
    h.riot.sign_in_with(b"synthetic-gamer-session");
    h.riot.s().league = LeagueState::Phase("ChampSelect".into());
    h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(h.riot.s().league_settings["synthetic-gamer"], smurf_lcu_applied());
}

#[tokio::test]
async fn a_file_that_is_not_a_league_settings_file_is_not_captured() {
    let h = h();
    let (_lol, file) = fake_league(&h);
    h.riot.register(b"synthetic-unlinked", identity("synthetic-unlinked", "Unlinked#TW2"));
    h.riot.sign_in_with(b"synthetic-unlinked");
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    let (status, v) = h.call("POST", "/api/game-settings/capture", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "missing file");
    assert!(v["error"].as_str().unwrap().contains("指定"), "points at the location setting: {v}");
    for bad in [&b"not json"[..], b"{\"foo\":1}"] {
        std::fs::write(&file, bad).unwrap();
        assert_eq!(h.call("POST", "/api/game-settings/capture", None).await.0, StatusCode::CONFLICT);
    }
    assert_eq!(h.ok("GET", "/api/status", None).await["game_settings"], Value::Null);
    // 沒連結的登入也能擷取（不寫 Riot ID 或登入帳號進去）
    std::fs::write(&file, persisted("x")).unwrap();
    assert_eq!(h.ok("POST", "/api/game-settings/capture", None).await["source"], Value::Null);
}

#[tokio::test]
async fn the_settings_file_location_defaults_to_the_detected_install_and_can_be_moved() {
    let h = h();
    h.unlock().await;
    let (_lol, detected) = fake_league(&h);
    let loc = h.ok("GET", "/api/game-settings/location", None).await;
    assert_eq!(loc["path"], detected.display().to_string());
    assert_eq!(loc["custom"], false);
    assert_eq!(loc["exists"], false);

    // 別人把設定檔放在別處：填安裝資料夾、Config 資料夾或檔案本身都行
    let elsewhere = tempfile::tempdir().unwrap();
    let config = elsewhere.path().join("LoL").join("Config");
    std::fs::create_dir_all(&config).unwrap();
    let file = config.join("PersistedSettings.json");
    std::fs::write(&file, persisted("elsewhere")).unwrap();
    for input in [elsewhere.path().join("LoL"), config.clone(), file.clone()] {
        let loc =
            h.ok("PUT", "/api/game-settings/location", Some(json!({ "path": input.display().to_string() }))).await;
        assert_eq!(loc["path"], file.display().to_string(), "{}", input.display());
        assert_eq!(loc["custom"], true);
        assert_eq!(loc["exists"], true);
        assert_eq!(loc["detected"], detected.display().to_string());
    }
    // 看不懂的位置不收，原本的設定照舊
    let missing = elsewhere.path().join("nope").display().to_string();
    let empty_dir = elsewhere.path().display().to_string();
    for bad in ["relative\\path", missing.as_str(), empty_dir.as_str()] {
        let (status, _) = h.call("PUT", "/api/game-settings/location", Some(json!({ "path": bad }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(h.ok("GET", "/api/game-settings/location", None).await["path"], file.display().to_string());

    // 存與套用都走指定的位置，自動找到的那份不動
    h.linked("SyntheticElsewhere", "synthetic-elsewhere", b"synthetic-elsewhere-session").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    h.riot.s().league_file = Some(file.clone());
    h.ok("POST", "/api/game-settings/capture", None).await;
    let tag = |v: &str| LeagueSettings { game: json!({ "General": { "Tag": v } }), input: json!({}) };
    h.riot.s().league_settings.insert("synthetic-elsewhere".into(), tag("changed"));
    h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(
        h.riot.s().league_settings["synthetic-elsewhere"],
        tag("elsewhere"),
        "what was saved from the chosen file"
    );
    assert!(!detected.exists());

    // 清空回到自動找；重開助手也記得
    let h = h.restart();
    assert_eq!(h.ok("GET", "/api/game-settings/location", None).await["custom"], true);
    let loc = h.ok("PUT", "/api/game-settings/location", Some(json!({ "path": "  " }))).await;
    assert_eq!(loc["custom"], false);
    assert_eq!(loc["path"], detected.display().to_string());

    // 自動也找不到、又沒指定：存的時候叫人去指定
    h.riot.s().persisted_settings_default = None;
    let loc = h.ok("GET", "/api/game-settings/location", None).await;
    assert_eq!(loc["path"], Value::Null);
    let (status, v) = h.call("POST", "/api/game-settings/capture", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("指定"), "{v}");
}

#[tokio::test]
async fn a_failed_settings_write_is_reported_and_the_saved_copy_is_kept() {
    let h = h();
    h.unlock().await;
    let (_lol, file) = fake_league(&h);
    let writer = h.linked("SyntheticWriter", "synthetic-writer", b"synthetic-writer-session").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    std::fs::write(&file, main_file()).unwrap();
    h.ok("POST", "/api/game-settings/capture", None).await;
    h.riot.s().league_settings.insert("synthetic-writer".into(), smurf_lcu());

    // LoL 拒絕重讀：說原因、設定檔換回原本的（不然它下次重讀還是會吃進去），存著的那份照留
    h.riot.s().settings_reload_error = Some(PatchError::NotSent("LoL 回應 500".into()));
    let (status, v) = h.call("POST", "/api/game-settings/apply", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let msg = v["error"].as_str().unwrap();
    assert!(msg.contains("500") && msg.contains("沒有改"), "{v}");
    assert_eq!(h.riot.s().league_settings["synthetic-writer"], smurf_lcu());
    assert_eq!(file_value(&file, "Game.cfg", "General", "CursorScale"), "0.5000", "the file is put back");
    let st = h.ok("GET", "/api/status", None).await;
    assert_eq!(st["game_settings"]["source"], "SyntheticWriter");
    assert!(st["game_settings_backups"].get(&writer).is_none(), "nothing was applied, so no backup is left behind");

    // 送出了卻沒能確認（逾時、核對不到登入者）：不能說「沒有改」，講「可能已經改了」、可以還原
    h.riot.s().settings_reload_error = Some(PatchError::Unconfirmed("逾時".into()));
    let (status, v) = h.call("POST", "/api/game-settings/apply", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let msg = v["error"].as_str().unwrap();
    assert!(msg.contains("可能已經改了") && msg.contains("還原") && !msg.contains("沒有改"), "{v}");
    assert_eq!(
        h.ok("GET", "/api/status", None).await["game_settings_backups"][&writer],
        T0,
        "may have changed: keep it"
    );

    // 再按一次套用：已經改了就不再備份，備份不能被「改過」的樣子蓋掉，還原要回到真正原本的設定
    h.riot.s().settings_reload_error = None;
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(v["backed_up"], false, "{v}");
    assert_eq!(h.riot.s().league_settings["synthetic-writer"], smurf_lcu_applied());
    h.ok("POST", "/api/game-settings/restore", None).await;
    assert_eq!(h.riot.s().league_settings["synthetic-writer"], smurf_lcu());

    // LoL 重讀了卻一直沒把記憶體寫回檔案：寫進去的不算確認改到，另外講
    h.riot.s().league_flush_stalls = true;
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!((v["changed"].clone(), v["unconfirmed"].clone()), (json!(0), json!(3)), "{v}");
    // 還原也一樣：沒能確認就照實講，不說成已還原
    let v = h.ok("POST", "/api/game-settings/restore", None).await;
    assert_eq!((v["changed"].clone(), v["unconfirmed"].clone()), (json!(0), json!(3)), "{v}");
}

/// 請 LoL 重讀時逾時、LoL 其實沒處理到：設定檔留著助手寫的樣子，再按一次套用不能拿它說「已經一樣」
#[tokio::test]
async fn a_reload_league_never_handled_is_retried_instead_of_reported_as_already_applied() {
    let h = h();
    h.unlock().await;
    let (_lol, file) = fake_league(&h);
    h.linked("SyntheticMain", "synthetic-main", b"synthetic-main-session").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    std::fs::write(&file, main_file()).unwrap();
    h.ok("POST", "/api/game-settings/capture", None).await;
    h.linked("SyntheticAlt", "synthetic-alt", b"synthetic-alt-session").await;
    h.riot.s().league_settings.insert("synthetic-alt".into(), smurf_lcu());
    std::fs::write(&file, smurf_file()).unwrap();

    h.riot.s().settings_reload_lost = true;
    let (status, v) = h.call("POST", "/api/game-settings/apply", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("可能已經改了"), "{v}");
    assert_eq!(h.riot.s().league_settings["synthetic-alt"], smurf_lcu(), "LoL never took it");

    h.riot.s().settings_reload_lost = false;
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(v["changed"], 3, "what LoL holds in memory still differs, so it is written again: {v}");
    assert_eq!(h.riot.s().league_settings["synthetic-alt"], smurf_lcu_applied());
    assert_eq!(file_value(&file, "Game.cfg", "Chat", "Transparency"), "0.2");
}

/// 設定裡指定了別的設定檔位置（例如一份複本）：存設定照指定的讀，套用寫執行中 LoL 自己那份（它只重讀自己那份）
#[tokio::test]
async fn applying_writes_the_running_clients_own_file_even_when_another_location_is_set() {
    let h = h();
    h.unlock().await;
    let (_lol, file) = fake_league(&h);
    h.linked("SyntheticMain", "synthetic-main", b"synthetic-main-session").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    let elsewhere = tempfile::tempdir().unwrap();
    let copy = elsewhere.path().join("PersistedSettings.json");
    std::fs::write(&copy, main_file()).unwrap();
    h.ok("PUT", "/api/game-settings/location", Some(json!({ "path": copy.display().to_string() }))).await;
    h.ok("POST", "/api/game-settings/capture", None).await;

    h.linked("SyntheticAlt", "synthetic-alt", b"synthetic-alt-session").await;
    h.riot.s().league_settings.insert("synthetic-alt".into(), smurf_lcu());
    std::fs::write(&file, smurf_file()).unwrap();
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!((v["changed"].clone(), v["unconfirmed"].clone()), (json!(4), json!(0)), "{v}");
    assert_eq!(h.riot.s().league_settings["synthetic-alt"], smurf_lcu_applied());
    assert_eq!(std::fs::read(&copy).unwrap(), main_file(), "the copy is left alone");
}

// ---- Riot Client 卡在啟動中 ----

#[tokio::test]
/// 規格 v1.4：Riot Client 一直停在啟動中（讀不到目前登入的是誰）時先問，不自動關掉；確認了才關掉重開
async fn a_riot_client_stuck_starting_is_closed_and_restarted_only_after_confirmation() {
    let h = h();
    h.unlock().await;
    let a = h.linked("SyntheticStuckA", "synthetic-stuck-a", b"synthetic-stuck-a-session").await;
    let b = h.linked("SyntheticStuckB", "synthetic-stuck-b", b"synthetic-stuck-b-session").await;
    assert_ne!(a, b);
    // 客戶端視窗開著、本機 API 一直讀不到（回報成啟動中）：可能登入著沒保存的帳號
    h.riot.s().client_override = Some(ClientState::Starting);
    h.riot.s().calls.clear();
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Blocked", "{job}");
    assert_eq!(job["confirm"], "restart_starting", "{job}");
    assert!(h.riot.calls().is_empty(), "client untouched without confirmation: {:?}", h.riot.calls());
    // 關掉之後重開的客戶端是正常的
    let riot = h.riot.clone();
    let watcher = std::thread::spawn(move || {
        for _ in 0..2000 {
            if riot.calls().contains(&"shutdown".to_string()) {
                riot.s().client_override = None;
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a, "confirm_restart_starting": true }))).await;
    let job = h.wait_job().await;
    watcher.join().unwrap();
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(job["confirm"], Value::Null);
    assert_eq!(h.riot.calls(), ["shutdown", "write", "launch", "open"]);
    assert_eq!(h.ok("GET", "/api/status", None).await["current_account_id"], a);
}

#[tokio::test]
/// 決策 S33（2026-11-12 實機）：Riot Client 視窗關掉後只剩背景服務（Background）時，不等 30 秒、不問，直接關掉重開；
/// 狀態列不說成「啟動中」
async fn leftover_riot_background_services_without_a_window_are_restarted_without_asking() {
    let h = h();
    h.unlock().await;
    let a = h.linked("SyntheticLeftoverA", "synthetic-leftover-a", b"synthetic-leftover-a-session").await;
    let b = h.linked("SyntheticLeftoverB", "synthetic-leftover-b", b"synthetic-leftover-b-session").await;
    assert_ne!(a, b);
    h.riot.s().client_override = Some(ClientState::Background);
    h.riot.s().calls.clear();
    assert_eq!(h.ok("GET", "/api/status", None).await["client"], "background");
    let riot = h.riot.clone();
    let watcher = std::thread::spawn(move || {
        for _ in 0..2000 {
            if riot.calls().contains(&"shutdown".to_string()) {
                riot.s().client_override = None;
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    watcher.join().unwrap();
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(job["confirm"], Value::Null);
    assert_eq!(h.riot.calls(), ["shutdown", "write", "launch", "open"]);
    assert_eq!(h.ok("GET", "/api/status", None).await["current_account_id"], a);
}

#[tokio::test]
/// S33 的界線：一開始只剩背景服務，等的期間視窗出來了（變回啟動中、可能有人在用）：照 S26 先問，不自動關
async fn background_services_that_grow_a_window_during_the_grace_still_ask_before_restarting() {
    let h = h();
    h.unlock().await;
    // 沒有保存登入的紀錄：送出切帳時不先讀客戶端，第一次讀就是切帳流程開頭那次
    let a = h.create(json!({ "nickname": "SyntheticWindowA", "login_name": "synthetic-window-a" })).await;
    {
        let mut s = h.riot.s();
        s.client_override = Some(ClientState::Background);
        s.client_override_next = Some(ClientState::Starting);
        s.calls.clear();
    }
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(h.riot.s().client_override_next, None, "the switch read the client at least once");
    assert_eq!(job["stage"], "Blocked", "{job}");
    assert_eq!(job["confirm"], "restart_starting", "{job}");
    assert!(h.riot.calls().is_empty(), "client untouched without confirmation: {:?}", h.riot.calls());
}

#[tokio::test]
async fn a_riot_client_that_finishes_starting_during_the_grace_is_not_restarted() {
    let h = h();
    h.unlock().await;
    let a = h.linked("SyntheticGraceA", "synthetic-grace-a", b"synthetic-grace-a-session").await;
    h.riot.s().league = LeagueState::NotRunning;
    // 剛開機：短暫讀不到，之後讀到已經登入目標帳號
    h.riot.s().client_override = Some(ClientState::Starting);
    h.riot.s().calls.clear();
    let riot = h.riot.clone();
    let settle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        riot.s().client_override = None;
    });
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    settle.join().unwrap();
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.riot.calls(), ["open"], "already signed in: only opens LoL, never closes the client");
}

#[tokio::test]
async fn applying_backs_up_the_accounts_own_settings_and_they_can_be_restored() {
    let h = h();
    h.unlock().await;
    let (_lol, file) = fake_league(&h);
    let main = h.linked("SyntheticOwner", "synthetic-owner", b"synthetic-owner-session").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    std::fs::write(&file, main_file()).unwrap();
    h.ok("POST", "/api/game-settings/capture", None).await;

    let alt = h.linked("SyntheticSmurf", "synthetic-smurf", b"synthetic-smurf-session").await;
    h.riot.s().league_settings.insert("synthetic-smurf".into(), smurf_lcu());
    std::fs::write(&file, smurf_file()).unwrap();
    // 還沒套用過：沒有備份可以還原
    let (status, v) = h.call("POST", "/api/game-settings/restore", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("還沒有設定備份"), "{v}");

    // 套用前先把小號在 LoL 裡原本的設定備份下來
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(v["backed_up"], true);
    assert_eq!(h.ok("GET", "/api/status", None).await["game_settings_backups"][&alt], T0);
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"], smurf_lcu_applied());

    // 再套用一次（已經一樣）：不拿套用後的樣子蓋掉原本的備份
    h.clock.advance(60_000);
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(v["backed_up"], false);
    assert_eq!(h.ok("GET", "/api/status", None).await["game_settings_backups"][&alt], T0);

    // 還原：小號在 LoL 裡回到原本的設定，LCU 沒開放的聊天設定也回去
    assert_eq!(file_value(&file, "Game.cfg", "Chat", "Transparency"), "0.2");
    let v = h.ok("POST", "/api/game-settings/restore", None).await;
    assert_eq!(v["target"], "SyntheticSmurf");
    assert_eq!(v["saved_at"], T0);
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"], smurf_lcu());
    assert_eq!(file_value(&file, "Game.cfg", "Chat", "Transparency"), "0.9");

    // 對局中不還原
    h.ok("POST", "/api/game-settings/apply", None).await;
    h.riot.s().league = LeagueState::Phase("InProgress".into());
    assert_eq!(h.call("POST", "/api/game-settings/restore", None).await.0, StatusCode::CONFLICT);
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"], smurf_lcu_applied());

    // 退出遊戲、等重新連線：還原、套用都可以，並告訴畫面可以連回去了；遊戲又開起來就不行
    h.riot.s().league = LeagueState::Phase("Reconnect".into());
    let v = h.ok("POST", "/api/game-settings/restore", None).await;
    assert_eq!(v["reconnect"], true);
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"], smurf_lcu());
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!((&v["reconnect"], &v["backed_up"]), (&json!(true), &json!(true)));
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"], smurf_lcu_applied());
    h.riot.s().game_running = true;
    assert_eq!(h.call("POST", "/api/game-settings/restore", None).await.0, StatusCode::CONFLICT);
    h.riot.s().game_running = false;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    assert_eq!(h.ok("POST", "/api/game-settings/apply", None).await["reconnect"], false);

    // 主號自己沒有備份
    let st = h.ok("GET", "/api/status", None).await;
    assert!(st["game_settings_backups"].get(&main).is_none());

    // 重開助手還在；刪掉小號就清掉它的備份
    let h = h.restart();
    h.unlock().await;
    // 還原後又套用了一次（T0 + 60 秒），備份換成那次套用前的
    assert_eq!(h.ok("GET", "/api/status", None).await["game_settings_backups"][&alt], T0 + 60_000);
    h.ok("POST", &format!("/api/accounts/{alt}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    h.ok("DELETE", &format!("/api/accounts/{alt}"), None).await;
    assert!(h.ok("GET", "/api/status", None).await["game_settings_backups"].get(&alt).is_none());
}

/// 合成的隊伍語音設定
fn voice(v: Value) -> VoiceSettings {
    serde_json::from_value(v).unwrap()
}

fn main_voice() -> VoiceSettings {
    voice(json!({ "autoJoin": true, "autoJoinTeamVoice": false, "inputMode": "pushToTalk", "muteOnConnect": false,
                  "pushToTalkKey": "[c]", "pushToTalkTeamKey": "[z]" }))
}

fn smurf_voice() -> VoiceSettings {
    voice(json!({ "autoJoin": false, "autoJoinTeamVoice": false, "inputMode": "voiceActivity", "muteOnConnect": false,
                  "pushToTalkKey": "[v]", "pushToTalkTeamKey": null }))
}

/// 主號存好設定（含語音），登入小號：兩邊的語音設定不一樣，按鍵說話的鍵在快捷鍵裡也各有一份
async fn voice_setup(h: &H) -> (tempfile::TempDir, std::path::PathBuf, String) {
    h.unlock().await;
    let (lol, file) = fake_league(h);
    h.linked("SyntheticOwner", "synthetic-owner", b"synthetic-owner-session").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    h.riot.s().league_voice.insert("synthetic-owner".into(), main_voice());
    let keys = |cast: &str, ptt: &str, team: &str| json!({ "GameEvents": { "evtCastSpell1": cast, "evtPushToTalk": ptt, "evtPushToTalkTeam": team } });
    std::fs::write(&file, persisted_with(json!({ "General": { "CursorScale": "0.5000" } }), keys("[a]", "[c]", "[z]")))
        .unwrap();
    assert_eq!(h.ok("POST", "/api/game-settings/capture", None).await["voice"], true);

    let alt = h.linked("SyntheticSmurf", "synthetic-smurf", b"synthetic-smurf-session").await;
    h.riot.s().league_voice.insert("synthetic-smurf".into(), smurf_voice());
    h.riot.s().league_settings.insert(
        "synthetic-smurf".into(),
        LeagueSettings { game: json!({ "General": { "CursorScale": 0.5 } }), input: keys("[c]", "[v]", "[<Unbound>]") },
    );
    std::fs::write(
        &file,
        persisted_with(json!({ "General": { "CursorScale": "0.5000" } }), keys("[c]", "[v]", "[<Unbound>]")),
    )
    .unwrap();
    h.riot.s().calls.clear();
    (lol, file, alt)
}

/// 語音先寫、設定檔後寫：小號原本用 C 施放 Q，語音拿走 C 之後，快捷鍵還是要變成存的那樣
#[tokio::test]
async fn team_voice_settings_are_saved_compared_applied_and_restored_with_the_game_settings() {
    let h = h();
    let (_lol, file, alt) = voice_setup(&h).await;
    watch(&h);
    assert_eq!(reminder(&h).await, json!({ "account_id": alt, "count": 5 }));
    let v = h.ok("GET", "/api/game-settings/differences", None).await;
    assert_eq!(
        v["items"],
        json!([
            { "file": "input", "section": "GameEvents", "name": "evtCastSpell1", "now": "[c]", "saved": "[a]" },
            { "file": "voice", "section": "lol-premade-voice", "name": "autoJoin", "now": "false", "saved": "true" },
            { "file": "voice", "section": "lol-premade-voice", "name": "inputMode", "now": "voiceActivity", "saved": "pushToTalk" },
            { "file": "voice", "section": "lol-premade-voice", "name": "pushToTalkKey", "now": "[v]", "saved": "[c]" },
            { "file": "voice", "section": "lol-premade-voice", "name": "pushToTalkTeamKey", "now": null, "saved": "[z]" },
        ]),
        "the push-to-talk keys are listed once, as voice settings"
    );

    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!((&v["changed"], &v["refused"], &v["unconfirmed"]), (&json!(5), &json!(0), &json!(0)), "{v}");
    assert_eq!((&v["voice_error"], &v["backed_up"]), (&Value::Null, &json!(true)), "{v}");
    assert_eq!(h.riot.calls(), ["patch_voice", "reload", "patch_game"], "voice first");
    assert_eq!(h.riot.s().league_voice["synthetic-smurf"], main_voice());
    assert_eq!(
        h.riot.s().league_settings["synthetic-smurf"].input["GameEvents"],
        json!({ "evtCastSpell1": "[a]", "evtPushToTalk": "[c]", "evtPushToTalkTeam": "[z]" })
    );
    assert_eq!(file_value(&file, "Input.ini", "GameEvents", "evtPushToTalk"), "[c]");
    assert_eq!(reminder(&h).await, Value::Null);

    // 已經一樣：什麼都不送
    h.riot.s().calls.clear();
    assert_eq!(h.ok("POST", "/api/game-settings/apply", None).await["changed"], 0);
    assert!(h.riot.calls().is_empty());

    h.ok("POST", "/api/game-settings/restore", None).await;
    assert_eq!(h.riot.s().league_voice["synthetic-smurf"], smurf_voice());
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"].input["GameEvents"]["evtCastSpell1"], "[c]");
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"].input["GameEvents"]["evtPushToTalk"], "[v]");
}

/// 語音的值改到了，快捷鍵那份按鍵說話卻一直沒跟上：不能回報全部成功
#[tokio::test]
async fn apply_reports_when_push_to_talk_shortcuts_never_catch_up_with_the_voice_settings() {
    let h = h();
    let (_lol, _file, _alt) = voice_setup(&h).await;
    h.riot.s().voice_shortcuts_stall = true;
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(h.riot.s().league_voice["synthetic-smurf"]["pushToTalkKey"], "[c]");
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"].input["GameEvents"]["evtPushToTalk"], "[v]");
    assert_ne!(
        (&v["changed"], &v["refused"], &v["unconfirmed"]),
        (&json!(5), &json!(0), &json!(0)),
        "shortcut copy never followed: {v}"
    );
    assert!(v["unconfirmed"].as_u64().unwrap_or(0) > 0 || v["refused"].as_u64().unwrap_or(0) > 0, "{v}");
}

/// 另一項語音沒改到時，按鍵說話的快捷鍵沒跟上仍要算沒能確認
#[tokio::test]
async fn a_refused_voice_item_does_not_hide_push_to_talk_shortcuts_that_never_caught_up() {
    let h = h();
    let (_lol, _file, _alt) = voice_setup(&h).await;
    h.riot.s().league_ignores = vec![("lol-premade-voice".into(), "autoJoin".into())];
    h.riot.s().voice_shortcuts_stall = true;
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert!(v["unconfirmed"].as_u64().unwrap_or(0) > 0, "{v}");
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"].input["GameEvents"]["evtPushToTalk"], "[v]");
}

/// 還原時語音寫不回去：設定檔仍要把原本的按鍵說話的鍵寫回去，畫面也要說語音沒還原
#[tokio::test]
async fn restore_puts_push_to_talk_keys_back_when_the_voice_restore_fails() {
    let h = h();
    let (_lol, file, _alt) = voice_setup(&h).await;
    h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(file_value(&file, "Input.ini", "GameEvents", "evtPushToTalk"), "[c]");
    h.riot.s().voice_patch_error = Some(PatchError::NotSent("LoL 回應 500".into()));
    let v = h.ok("POST", "/api/game-settings/restore", None).await;
    assert_eq!(v["voice_error"], "LoL 回應 500", "{v}");
    assert_eq!(v["refused"], 0, "keys written back through shortcuts are not a refusal: {v}");
    assert_eq!(h.riot.s().league_voice["synthetic-smurf"], main_voice(), "voice write failed, applied values stay");
    assert_eq!(
        h.riot.s().league_settings["synthetic-smurf"].input["GameEvents"]["evtPushToTalk"],
        "[v]",
        "original push-to-talk must come back even when voice restore failed"
    );
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"].input["GameEvents"]["evtPushToTalkTeam"], "[<Unbound>]");
    assert_eq!(file_value(&file, "Input.ini", "GameEvents", "evtPushToTalk"), "[v]");
}

#[tokio::test]
async fn only_the_voice_settings_differing_still_leaves_a_backup_to_restore() {
    let h = h();
    let (_lol, file, alt) = voice_setup(&h).await;
    h.ok("POST", "/api/game-settings/apply", None).await;
    let other = h.linked("SyntheticThird", "synthetic-third", b"synthetic-third-session").await;
    let same = h.riot.s().league_settings["synthetic-smurf"].clone();
    h.riot.s().league_settings.insert("synthetic-third".into(), same);
    let mut own = main_voice();
    own.insert("autoJoin".into(), json!(false));
    h.riot.s().league_voice.insert("synthetic-third".into(), own.clone());
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!((&v["changed"], &v["backed_up"]), (&json!(1), &json!(true)), "{v}");
    let backups = h.ok("GET", "/api/status", None).await["game_settings_backups"].clone();
    assert!(backups.get(&other).is_some() && backups.get(&alt).is_some(), "{backups}");
    assert_eq!(h.ok("POST", "/api/game-settings/restore", None).await["changed"], 1);
    assert_eq!(h.riot.s().league_voice["synthetic-third"], own);
    assert_eq!(file_value(&file, "Input.ini", "GameEvents", "evtCastSpell1"), "[a]");
}

#[tokio::test]
async fn voice_problems_do_not_stop_the_other_settings_and_what_league_refuses_is_not_asked_again() {
    let h = h();
    let (_lol, _file, alt) = voice_setup(&h).await;
    // LoL 拒絕語音：其他設定照樣套用，說出原因
    h.riot.s().voice_patch_error = Some(PatchError::NotSent("LoL 回應 500".into()));
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!((&v["changed"], &v["voice_error"]), (&json!(1), &json!("LoL 回應 500")), "{v}");
    assert_eq!(h.riot.s().league_voice["synthetic-smurf"], smurf_voice());
    // 送出了但沒有回應：算沒能確認，備份留著
    h.riot.s().voice_patch_error = Some(PatchError::Unconfirmed("逾時".into()));
    h.riot.s().league_ignores = vec![("lol-premade-voice".into(), "pushToTalkTeamKey".into())];
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!((&v["unconfirmed"], &v["backed_up"]), (&json!(4), &json!(true)), "{v}");
    // LoL 收了卻沒改的項目：記下來，之後不再寫、也不再提醒
    h.riot.s().voice_patch_error = None;
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!((&v["changed"], &v["refused"]), (&json!(0), &json!(1)), "{v}");
    relaunch_league(&h);
    watch(&h);
    assert_eq!(reminder(&h).await, Value::Null);
    // 刪掉紀錄，語音備份也一起清掉
    h.riot.s().league = LeagueState::NotRunning;
    h.ok("POST", &format!("/api/accounts/{alt}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    h.ok("DELETE", &format!("/api/accounts/{alt}"), None).await;
    let left: i64 = rusqlite::Connection::open(h.dir.path().join("accounts.db"))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM meta WHERE key LIKE 'game_settings_%backup:%'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

/// 語音寫進去之後設定檔才失敗：說清楚語音已經改了，備份留著，兩邊都還原得回去
#[tokio::test]
async fn when_the_file_fails_after_voice_was_written_the_message_says_so_and_the_backup_stays() {
    let h = h();
    let (_lol, _file, alt) = voice_setup(&h).await;
    h.riot.s().settings_reload_error = Some(PatchError::NotSent("LoL 回應 500".into()));
    let (status, v) = h.call("POST", "/api/game-settings/apply", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("隊伍語音設定已經套用了"), "{v}");
    assert!(h.ok("GET", "/api/status", None).await["game_settings_backups"].get(&alt).is_some());
    h.riot.s().settings_reload_error = None;
    h.ok("POST", "/api/game-settings/restore", None).await;
    assert_eq!(h.riot.s().league_voice["synthetic-smurf"], smurf_voice());
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"].input["GameEvents"]["evtCastSpell1"], "[c]");
}

/// 被語音拿走鍵的快捷鍵不在存的設定裡：設定檔沒有要改的，還是要備份那個快捷鍵，才還原得回來
#[tokio::test]
async fn a_shortcut_that_loses_its_key_to_push_to_talk_can_be_restored_even_when_nothing_else_differs() {
    let h = h();
    let (_lol, file, _alt) = voice_setup(&h).await;
    let events = json!({ "evtCastSpell1": "[a]", "evtOwnShortcut": "[c]", "evtPushToTalk": "[v]", "evtPushToTalkTeam": "[<Unbound>]" });
    h.riot.s().league_settings.get_mut("synthetic-smurf").unwrap().input = json!({ "GameEvents": events });
    std::fs::write(
        &file,
        persisted_with(json!({ "General": { "CursorScale": "0.5000" } }), json!({ "GameEvents": events })),
    )
    .unwrap();
    let shortcut = |h: &H| h.riot.s().league_settings["synthetic-smurf"].input["GameEvents"]["evtOwnShortcut"].clone();
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!((&v["changed"], &v["backed_up"]), (&json!(4), &json!(true)), "{v}");
    assert_eq!(shortcut(&h), "[<Unbound>]");
    h.ok("POST", "/api/game-settings/restore", None).await;
    assert_eq!(shortcut(&h), "[c]");
}

/// 存的時候讀不到語音：其他照存，套用時語音與按鍵說話的鍵照以前的方式（寫設定檔）
#[tokio::test]
async fn settings_saved_without_voice_leave_the_voice_settings_alone() {
    let h = h();
    let (_lol, file, _alt) = voice_setup(&h).await;
    h.riot.s().league_voice.clear();
    assert_eq!(h.ok("POST", "/api/game-settings/capture", None).await["voice"], false);
    assert_eq!(h.ok("GET", "/api/status", None).await["game_settings"]["voice"], false);
    h.riot.s().league_voice.insert("synthetic-smurf".into(), main_voice());
    std::fs::write(&file, persisted_with(json!({}), json!({ "GameEvents": { "evtCastSpell1": "[q]" } }))).unwrap();
    h.riot.s().calls.clear();
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(v["voice_error"], Value::Null);
    assert!(!h.riot.calls().contains(&"patch_voice".to_string()));
}

/// 背景監看的一輪（正式版每 5 秒一次）
fn watch(h: &H) {
    lam::rank::game_tick(&h.app);
    h.app.watch_client();
}

async fn reminder(h: &H) -> Value {
    h.ok("GET", "/api/status", None).await["game_settings_reminder"].clone()
}

/// 關掉 LoL 再開：下一次登入
fn relaunch_league(h: &H) {
    h.riot.s().league = LeagueState::NotRunning;
    watch(h);
    h.riot.s().league = LeagueState::Phase("Lobby".into());
}

/// 登入後（不管怎麼登入的）等 LoL 載入完設定比一次，不一樣就提醒；處理過或按「這次不用」就到下次登入才再提醒
#[tokio::test]
async fn each_login_is_compared_with_the_saved_settings_once_and_a_difference_is_reported() {
    let h = h();
    h.unlock().await;
    let (_lol, file) = fake_league(&h);
    let main = h.linked("SyntheticOwner", "synthetic-owner", b"synthetic-owner-session").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    std::fs::write(&file, main_file()).unwrap();
    watch(&h);
    assert_eq!(reminder(&h).await, Value::Null, "nothing saved yet");
    h.ok("POST", "/api/game-settings/capture", None).await;
    watch(&h);
    assert_eq!(reminder(&h).await, Value::Null, "just captured: the same");

    // 換成小號：LoL 還在載入時檔案可能是上一個帳號的，不比；載入完下一輪就比
    let alt = h.linked("SyntheticSmurf", "synthetic-smurf", b"synthetic-smurf-session").await;
    h.riot.s().league_settings.insert("synthetic-smurf".into(), smurf_lcu());
    std::fs::write(&file, smurf_file()).unwrap();
    h.riot.s().league_settings_ready = false;
    watch(&h);
    assert_eq!(reminder(&h).await, Value::Null, "still loading");
    h.riot.s().league_settings_ready = true;
    let mut events = h.app.subscribe();
    watch(&h);
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|e| matches!(e, lam::app::Event::Status)),
        "tabs are told"
    );
    assert_eq!(reminder(&h).await, json!({ "account_id": alt, "count": 4 }));

    // 詳情：每一項現在的值與存的值，LCU 沒開放的（聊天）也在；看了不會動到設定
    let v = h.ok("GET", "/api/game-settings/differences", None).await;
    assert_eq!(v["account_id"], alt.as_str());
    assert_eq!(
        v["items"],
        json!([
            { "file": "game", "section": "Chat", "name": "Transparency", "now": "0.9", "saved": "0.2" },
            { "file": "game", "section": "General", "name": "CursorScale", "now": "0.5000", "saved": "0.7500" },
            { "file": "game", "section": "General", "name": "EnableTargetedAttackMove", "now": "0", "saved": "1" },
            { "file": "input", "section": "GameEvents", "name": "evtCastSpell1", "now": "[q]", "saved": "[a]" },
        ])
    );
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"], smurf_lcu());

    // 「這次不用」：同一次登入不再提醒，看詳情也不會讓它回來；LoL 重開（下一次登入）才再提醒
    h.ok("DELETE", "/api/game-settings/reminder", None).await;
    watch(&h);
    h.ok("GET", "/api/game-settings/differences", None).await;
    assert_eq!(reminder(&h).await, Value::Null, "dismissed for this login");
    // Riot Client 收進系統匣、一時讀不到登入的是誰，LoL 還開著：不是新的登入
    h.riot.s().client_override = Some(ClientState::Background);
    watch(&h);
    h.riot.s().client_override = None;
    watch(&h);
    assert_eq!(reminder(&h).await, Value::Null, "the same login, seen again");
    relaunch_league(&h);
    watch(&h);
    assert_eq!(reminder(&h).await["count"], 4, "the next login asks again");

    // 開了遊戲提醒還在（退出、等重新連線時還能套用）
    h.riot.s().league = LeagueState::Phase("InProgress".into());
    watch(&h);
    assert_eq!(reminder(&h).await["count"], 4);
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    watch(&h);

    // 套用後收掉，下次登入也一樣；還原是使用者自己要的，這次登入不提醒
    h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(reminder(&h).await, Value::Null);
    relaunch_league(&h);
    watch(&h);
    assert_eq!(reminder(&h).await, Value::Null, "applied: the same now");
    h.ok("POST", "/api/game-settings/restore", None).await;
    watch(&h);
    assert_eq!(reminder(&h).await, Value::Null, "restoring was the user's own choice");

    // 存設定的那個帳號自己改了設定：也提醒，重新存一次就收掉
    h.riot.sign_in_with(b"synthetic-owner-session");
    std::fs::write(&file, main_file()).unwrap();
    h.riot.s().league_settings.insert(
        "synthetic-owner".into(),
        LeagueSettings { game: json!({ "General": { "CursorScale": 0.9 } }), input: json!({}) },
    );
    watch(&h);
    assert_eq!(reminder(&h).await, json!({ "account_id": main, "count": 1 }));
    h.ok("POST", "/api/game-settings/capture", None).await;
    assert_eq!(reminder(&h).await, Value::Null);
    relaunch_league(&h);
    watch(&h);
    assert_eq!(reminder(&h).await, Value::Null, "captured again: the same");
}

/// 還沒連結紀錄的登入不提醒；登出或 LoL 關掉，提醒跟著收掉
#[tokio::test]
async fn the_settings_reminder_is_only_for_the_linked_account_that_is_signed_in_with_league_open() {
    let h = h();
    h.unlock().await;
    let (_lol, file) = fake_league(&h);
    h.linked("SyntheticOwner", "synthetic-owner", b"synthetic-owner-session").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    std::fs::write(&file, main_file()).unwrap();
    h.ok("POST", "/api/game-settings/capture", None).await;

    h.riot.register(b"synthetic-guest-session", identity("synthetic-guest", "SyntheticGuest#TW2"));
    h.riot.sign_in_with(b"synthetic-guest-session");
    h.riot.s().league_settings.insert("synthetic-guest".into(), smurf_lcu());
    std::fs::write(&file, smurf_file()).unwrap();
    watch(&h);
    assert_eq!(reminder(&h).await, Value::Null, "not linked to any record");

    let alt = h.linked("SyntheticSmurf", "synthetic-smurf", b"synthetic-smurf-session").await;
    h.riot.s().league_settings.insert("synthetic-smurf".into(), smurf_lcu());
    watch(&h);
    assert_eq!(reminder(&h).await["account_id"], alt.as_str());
    h.riot.s().league = LeagueState::NotRunning;
    watch(&h);
    assert_eq!(reminder(&h).await, Value::Null, "LoL closed");
    assert_eq!(h.call("GET", "/api/game-settings/differences", None).await.0, StatusCode::CONFLICT);
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    watch(&h);
    assert_eq!(reminder(&h).await["account_id"], alt.as_str());
    h.riot.s().signed_in = None;
    watch(&h);
    assert_eq!(reminder(&h).await, Value::Null, "signed out");
}

/// LoL 還沒載入這個帳號的設定，或 LoL 登入的不是 Riot Client 的那個人（舊的 LoL 還沒關）：不寫、不備份
#[tokio::test]
async fn settings_are_not_written_before_league_has_loaded_the_signed_in_account() {
    let h = h();
    h.unlock().await;
    let (_lol, file) = fake_league(&h);
    h.linked("SyntheticOwner", "synthetic-owner", b"synthetic-owner-session").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    std::fs::write(&file, main_file()).unwrap();
    h.ok("POST", "/api/game-settings/capture", None).await;

    let alt = h.linked("SyntheticSmurf", "synthetic-smurf", b"synthetic-smurf-session").await;
    h.riot.s().league_settings.insert("synthetic-smurf".into(), smurf_lcu());
    h.riot.s().calls.clear();
    // LoL 剛開、LCU 還沒回應：講白話，不把連線錯誤丟給使用者
    h.riot.s().league_starting = true;
    let (status, v) = h.call("POST", "/api/game-settings/apply", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "LoL 還在開，等幾秒再套用設定");
    h.riot.s().league_starting = false;
    h.riot.s().league_settings_ready = false;
    let (status, v) = h.call("POST", "/api/game-settings/apply", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    assert!(v["error"].as_str().unwrap().contains("載入"), "{v}");
    h.riot.s().league_settings_ready = true;
    h.riot.s().league_puuid_override = Some("synthetic-owner".into());
    assert_eq!(h.call("POST", "/api/game-settings/apply", None).await.0, StatusCode::CONFLICT);
    assert!(h.riot.calls().is_empty(), "{:?}", h.riot.calls());
    assert!(h.ok("GET", "/api/status", None).await["game_settings_backups"].get(&alt).is_none());
    assert_eq!(h.riot.s().league_settings["synthetic-smurf"], smurf_lcu());

    h.riot.s().league_puuid_override = None;
    assert_eq!(h.ok("POST", "/api/game-settings/apply", None).await["backed_up"], true);
}

#[tokio::test]
async fn an_unlinked_login_gets_no_backup_and_cannot_restore() {
    let h = h();
    let (_lol, file) = fake_league(&h);
    h.riot.register(b"synthetic-loose", identity("synthetic-loose", "Loose#TW2"));
    h.riot.sign_in_with(b"synthetic-loose");
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    std::fs::write(&file, main_file()).unwrap();
    h.ok("POST", "/api/game-settings/capture", None).await;
    h.riot.s().league_settings.insert("synthetic-loose".into(), smurf_lcu());
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(v["backed_up"], false);
    assert_eq!(v["changed"], 3, "applied even without a backup: {v}");
    assert_eq!(h.ok("GET", "/api/status", None).await["game_settings_backups"], json!({}));
    let (status, v) = h.call("POST", "/api/game-settings/restore", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("連結"), "{v}");
}

/// LoL 回了成功卻沒改成（不收這個值）：不算改到、另外報；之後不再送，其餘一樣就回 0
#[tokio::test]
async fn values_league_does_not_take_are_reported_and_not_sent_again() {
    let h = h();
    h.unlock().await;
    let (_lol, file) = fake_league(&h);
    h.linked("SyntheticMain", "synthetic-main", b"synthetic-main-session").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    let saved = persisted_with(
        json!({ "General": { "CursorScale": "0.7500" } }),
        json!({ "GameEvents": { "evtCastSpell1": "[a]", "evtVoiceTeam": "[0]" } }),
    );
    std::fs::write(&file, &saved).unwrap();
    h.ok("POST", "/api/game-settings/capture", None).await;

    h.linked("SyntheticAlt", "synthetic-alt", b"synthetic-alt-session").await;
    let original = LeagueSettings {
        game: json!({ "General": { "CursorScale": 0.5 } }),
        input: json!({ "GameEvents": { "evtCastSpell1": "[q]", "evtVoiceTeam": "[<Unbound>]" } }),
    };
    h.riot.s().league_settings.insert("synthetic-alt".into(), original);
    h.riot.s().league_ignores = vec![("GameEvents".into(), "evtVoiceTeam".into())];
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(v["changed"], 2, "cursor and spell key really changed: {v}");
    assert_eq!(v["refused"], 1, "{v}");
    assert_eq!(v["backed_up"], true);

    // 再按一次：LoL 不收的不再送，其餘已經一樣
    h.riot.s().calls.clear();
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(v["changed"], 0, "{v}");
    assert_eq!(v["refused"], 1, "{v}");
    assert_eq!(v["backed_up"], false);
    assert!(h.riot.calls().is_empty(), "{:?}", h.riot.calls());

    // 回主號重新存一次設定，就重新試
    h.riot.sign_in_with(b"synthetic-main-session");
    h.ok("POST", "/api/game-settings/capture", None).await;
    h.riot.sign_in_with(b"synthetic-alt-session");
    h.riot.s().calls.clear();
    let v = h.ok("POST", "/api/game-settings/apply", None).await;
    assert_eq!(h.riot.calls(), ["reload", "patch_game"]);
    assert_eq!((v["changed"].clone(), v["refused"].clone()), (json!(0), json!(1)), "{v}");
}

#[tokio::test]
async fn a_relaunched_client_that_never_comes_up_is_restarted_a_limited_number_of_times() {
    let h = h();
    h.unlock().await;
    let a = h.linked("SyntheticSlowA", "synthetic-slow-a", b"synthetic-slow-a-session").await;
    h.linked("SyntheticSlowB", "synthetic-slow-b", b"synthetic-slow-b-session").await;
    h.riot.s().calls.clear();
    // 關掉之後重開的客戶端一直起不來（每次都停在啟動中）
    h.riot.s().launch_stalls = u32::MAX;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed", "{job}");
    assert!(job["message"].as_str().unwrap().contains("重開 2 次"), "{job}");
    assert_eq!(
        h.riot.calls(),
        ["shutdown", "write", "launch", "shutdown", "write", "launch", "shutdown", "write", "launch"],
        "first launch plus two restarts, each writing the target's login back, then it gives up"
    );
    assert_eq!(h.riot.s().session_file.as_deref(), Some(&b"synthetic-slow-a-session"[..]));
}

#[tokio::test]
async fn a_client_that_comes_up_after_one_restart_finishes_the_switch() {
    let h = h();
    h.unlock().await;
    let a = h.linked("SyntheticLateA", "synthetic-late-a", b"synthetic-late-a-session").await;
    h.linked("SyntheticLateB", "synthetic-late-b", b"synthetic-late-b-session").await;
    h.riot.s().calls.clear();
    // 第一次啟動卡住，重開之後正常
    h.riot.s().launch_stalls = 1;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.riot.calls(), ["shutdown", "write", "launch", "shutdown", "write", "launch", "open"]);
    assert_eq!(h.ok("GET", "/api/status", None).await["current_account_id"], a);
}

#[tokio::test]
async fn a_client_waiting_for_the_users_password_is_never_restarted() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "SyntheticFresh", "login_name": "synthetic-fresh-login" })).await;
    h.riot.register(b"synthetic-other-session", identity("synthetic-other", "Other#TW2"));
    h.riot.sign_in_with(b"synthetic-other-session");
    h.riot.s().calls.clear();
    // 沒有保存登入：重開後停在登入畫面等使用者，等到逾時也不重開
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed", "{job}");
    assert_eq!(h.riot.calls().iter().filter(|c| *c == "launch").count(), 1, "{:?}", h.riot.calls());
}
