// 攻防回歸：紅隊找到過的繞過手法。每個測試描述應有的行為，修正前會失敗。
use std::os::windows::fs::OpenOptionsExt;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use lam::app::{App, Deps};
use lam::fakes::{FakeClock, FakeKeystore, FakeOs, FakeRiot, fast_timing, identity};
use lam::platform::{ClientState, Timing};
use serde_json::{Value, json};
use tower::ServiceExt;

const PORT: u16 = 41739;
const T0: i64 = 1_790_000_000_000;
const DAY: i64 = 86_400_000;

struct H {
    app: Arc<App>,
    router: Router,
    riot: Arc<FakeRiot>,
    clock: Arc<FakeClock>,
    dir: tempfile::TempDir,
    token: String,
}

fn deps(dir: &std::path::Path, riot: Arc<FakeRiot>, clock: Arc<FakeClock>) -> Deps {
    Deps {
        riot,
        os: Arc::new(FakeOs::default()),
        keystore: Arc::new(FakeKeystore),
        clock,
        timing: fast_timing(),
        data_dir: dir.to_path_buf(),
    }
}

fn h() -> H {
    h_timed(fast_timing())
}

fn h_timed(timing: Timing) -> H {
    let dir = tempfile::tempdir().unwrap();
    let riot = Arc::new(FakeRiot::default());
    let clock = Arc::new(FakeClock(AtomicI64::new(T0)));
    let app = App::new(Deps { timing, ..deps(dir.path(), riot.clone(), clock.clone()) }).unwrap();
    let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
    let token = app.redeem_bootstrap_code(&code).unwrap();
    let router = lam::api::router(app.clone(), PORT);
    H { app, router, riot, clock, dir, token }
}

impl H {
    /// 還原一定要帶預覽 token（跟管理頁一樣先預覽）：沒帶 body 的還原先 GET 預覽拿 token；
    /// 預覽被拒時帶空 token，讓還原照常走到它自己的檢查、回它的錯誤。
    /// 預覽與還原之間背景同步改到資料（例如剛切完帳的牌位同步）會回「預覽之後資料已變更」：跟使用者一樣重新預覽再還原，最多三次
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        if body.is_none() && method == "POST" && path.starts_with("/api/backups/") && path.ends_with("/restore") {
            let preview = format!("{}/preview", path.trim_end_matches("/restore"));
            let mut out = (StatusCode::INTERNAL_SERVER_ERROR, Value::Null);
            for _ in 0..3 {
                let (_, v) = self.call_once("GET", &preview, None).await;
                let body = serde_json::json!({ "preview_token": v["token"].as_str().unwrap_or("") });
                out = self.call_once(method, path, Some(body)).await;
                if out.1["stale"] != true {
                    break;
                }
            }
            return out;
        }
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
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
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

    async fn account(&self, id: &str) -> Value {
        let list = self.ok("GET", "/api/accounts", None).await;
        list.as_array().unwrap().iter().find(|a| a["id"] == id).cloned().expect("account in list")
    }

    /// 刪掉這筆存的密碼：銷毀那份密碼（刪金鑰），所有備份與快照裡的那份同時解不開
    async fn remove_password(&self, id: &str) {
        self.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": null }))).await;
    }

    /// 封存再永久刪除（使用中的帳號）：紀錄刪掉，密碼與登入狀態一起銷毀（刪金鑰），所有備份裡的那份同時解不開
    async fn delete_for_good(&self, id: &str) {
        self.ok("POST", &format!("/api/accounts/{id}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
        self.ok("DELETE", &format!("/api/accounts/{id}"), None).await;
    }

    async fn restore(&self, name: &str) -> (StatusCode, Value) {
        self.call("POST", &format!("/api/backups/{name}/restore"), None).await
    }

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

    fn backups_dir(&self) -> std::path::PathBuf {
        self.dir.path().join("backups")
    }

    fn backup_files(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.backups_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    fn snap(&self) -> String {
        self.backup_files().into_iter().find(|f| f.starts_with("snap-")).unwrap()
    }

    /// 把今天的備份另存成快照名稱（今天的備份會被之後的變更覆寫）
    fn keep_daily(&self, name: &str) -> String {
        let daily = self.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
        std::fs::copy(self.backups_dir().join(daily), self.backups_dir().join(name)).unwrap();
        name.to_string()
    }

    /// 把這份備份另存到備份資料夾外（例如部署前複製的資料夾）。之後用 `put_back` 放回去再還原：
    /// 不管檔案在哪裡、有沒有被動過，銷毀之後它的密文都解不開（金鑰刪了）
    fn stash(&self, name: &str) -> std::path::PathBuf {
        let out = self.dir.path().join(format!("outside-{name}"));
        std::fs::copy(self.backups_dir().join(name), &out).unwrap();
        out
    }

    fn put_back(&self, stashed: &std::path::Path, name: &str) {
        std::fs::copy(stashed, self.backups_dir().join(name)).unwrap();
    }

    /// 資料夾裡的金鑰圈。銷毀＝刪金鑰，「還在不在」都用它來看
    fn keys(&self) -> lam::vault::Keys {
        lam::vault::Keys::load(self.dir.path(), Arc::new(FakeKeystore)).unwrap()
    }

    /// 這份密文用資料夾裡還在的金鑰解得開嗎
    fn opens(&self, s: Option<&lam::vault::Sealed>) -> bool {
        s.is_some_and(|s| self.keys().open(s).is_ok())
    }

    /// 這筆現在保存的密碼與登入狀態（密文），之後拿來看還解不解得開
    fn sealed_of(&self, id: &str) -> (Option<lam::vault::Sealed>, Option<lam::vault::Sealed>) {
        let rows = lam::store::read_backup(&self.dir.path().join("accounts.db")).unwrap();
        let a = rows.into_iter().find(|a| a.id == id).unwrap();
        (a.password_enc, a.session.map(|s| s.blob_enc))
    }

    /// 這份備份裡有沒有任何解得開的密碼或登入狀態
    fn holds_credentials(&self, name: &str) -> bool {
        lam::store::read_backup(&self.backups_dir().join(name))
            .unwrap()
            .iter()
            .any(|a| self.opens(a.password_enc.as_ref()) || self.opens(a.session.as_ref().map(|s| &s.blob_enc)))
    }

    /// 模擬防毒／同步軟體開著備份：可讀，不能寫、不能刪或換掉
    fn hold(&self, name: &str) -> std::fs::File {
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ
            .open(self.backups_dir().join(name))
            .unwrap()
    }

    async fn switch(&self, id: &str) -> Value {
        self.ok("POST", "/api/switch", Some(json!({ "account_id": id }))).await;
        self.wait_job().await
    }

    /// 客戶端輪換 token：磁碟上的檔換成新的，舊的失效
    fn rotate(&self, old: &[u8], new: &[u8], puuid: &str, riot_id: &str) {
        self.riot.register(new, identity(puuid, riot_id));
        let mut s = self.riot.s();
        s.session_file = Some(new.to_vec());
        s.sessions.remove(old);
    }

    fn set_clock(&self, ms: i64) {
        self.clock.0.store(ms, std::sync::atomic::Ordering::SeqCst);
    }

    /// 停掉這個助手、用同一個資料夾重開（`f` 在兩者之間改資料夾）。起不來時資料夾留在 `Refused` 裡，還能檢查
    fn restart(self, f: impl FnOnce(&std::path::Path)) -> Result<H, Refused> {
        let H { app, router, riot, clock, dir, .. } = self;
        stop(router, app);
        f(dir.path());
        let app = match App::new(deps(dir.path(), riot.clone(), clock.clone())) {
            Ok(app) => app,
            Err(message) => return Err(Refused { message, _dir: dir }),
        };
        let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
        let token = app.redeem_bootstrap_code(&code).unwrap();
        Ok(H { router: lam::api::router(app.clone(), PORT), app, riot, clock, dir, token })
    }
}

#[derive(Debug)]
struct Refused {
    message: String,
    _dir: tempfile::TempDir,
}

fn local_date(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).single().unwrap().format("%Y-%m-%d").to_string()
}

/// 模擬助手結束。舊 App 的背景執行緒（例如切帳完成後的牌位同步重試）各自握著 `Arc<App>` 與它的資料庫連線，
/// 真的行程結束時會一起消失；測試裡要等它們跑完，不然會跟接著開的新 App 搶同一個資料庫檔（database is locked）
fn stop(router: Router, app: Arc<App>) {
    drop(router);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while Arc::strong_count(&app) > 1 {
        assert!(std::time::Instant::now() < deadline, "background work of the old app did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---- 銷毀紀錄（SEC-1a、SEC-1b）----

#[tokio::test]
async fn a_password_saved_again_before_its_removal_does_not_come_back_from_an_older_snapshot() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "nickname": "要刪密碼", "riot_id": "Give#TW2", "password": "pw-real" })).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await; // 快照裡是第一份密文
    // 同一個密碼再存一次：換了 nonce，密文跟快照裡的不同
    h.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": "pw-real" }))).await;
    let snap = h.snap();
    // 銷毀時就地清過的備份本來就沒有它；這裡驗第二層：銷毀時不在資料夾裡的副本放回來，還原時照樣清掉
    let outside = h.stash(&snap);
    h.remove_password(&id).await;
    assert!(!h.holds_credentials(&snap), "nothing in the snapshot opens any more");
    h.put_back(&outside, &snap);

    h.ok("POST", &format!("/api/backups/{snap}/restore"), None).await;
    assert_eq!(h.account(&id).await["has_password"], false);
    let (status, _) = h.call("POST", &format!("/api/accounts/{id}/copy"), Some(json!({ "field": "password" }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_login_refreshed_before_a_permanent_deletion_does_not_come_back_from_an_older_snapshot() {
    let h = h();
    h.unlock().await;
    let id = h.linked("Solo", "puuid-s", b"blob-s").await;
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await;
    // 再連結一次（等同切走時順手更新 token）：登入狀態重新加密
    h.ok("POST", "/api/link", Some(json!({ "account_id": id }))).await;
    let snap = h.snap();
    let outside = h.stash(&snap);
    h.delete_for_good(&id).await;
    h.put_back(&outside, &snap);

    // 帳號跟著快照回來（快照裡是使用中），登入狀態不回來
    h.ok("POST", &format!("/api/backups/{snap}/restore"), None).await;
    let v = h.account(&id).await;
    assert_eq!(v["lifecycle"], "Active");
    assert_eq!(v["session"], Value::Null, "{v}");
}

#[tokio::test]
async fn credentials_set_again_after_a_destruction_survive_restoring_a_later_backup() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "nickname": "a", "login_name": "acc-a", "password": "pw-1" })).await;
    let early = h.keep_daily("snap-1000000000000-early.db");
    let outside = h.stash(&early); // 刪除密碼會就地清掉舊備份；放回一份沒清過的
    h.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": null }))).await;
    h.put_back(&outside, &early);
    // 刪除後又設了新密碼：之後的備份裡這份是有效的
    h.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": "pw-2" }))).await;
    let later = h.keep_daily("snap-1000000000001-later.db");
    h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "notes": "之後" }))).await;

    h.ok("POST", &format!("/api/backups/{later}/restore"), None).await;
    assert_eq!(
        h.account(&id).await["has_password"],
        true,
        "the password set after the deletion is not a destroyed one"
    );
    h.ok("POST", &format!("/api/backups/{early}/restore"), None).await;
    let v = h.account(&id).await;
    assert_eq!(v["has_password"], false, "the deleted pw-1 stays deleted even though pw-2 was set later");
}

#[tokio::test]
async fn a_deleted_account_restored_from_a_backup_comes_back_without_credentials() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "nickname": "a", "login_name": "acc-a", "password": "pw-1" })).await;
    let snap = h.keep_daily("snap-1000000000000-early.db");
    h.ok("POST", &format!("/api/accounts/{id}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    // 封存不銷毀密碼；永久刪除才會
    assert_eq!(h.account(&id).await["has_password"], true);
    let outside = h.stash(&snap);
    h.ok("DELETE", &format!("/api/accounts/{id}"), None).await;
    // 舊備份留著（作者 的決定）：帳號回來，但沒有密碼與登入狀態
    assert!(h.backup_files().contains(&snap));
    h.ok("POST", &format!("/api/backups/{snap}/restore"), None).await;
    let v = h.account(&id).await;
    assert_eq!((v["login_name"].as_str(), v["has_password"].as_bool()), (Some("acc-a"), Some(false)), "{v}");
    // 第二層：刪除時不在資料夾裡的副本放回來，還原時也照樣清掉
    h.put_back(&outside, &snap);
    h.ok("POST", &format!("/api/backups/{snap}/restore"), None).await;
    assert_eq!(h.account(&id).await["has_password"], false);
}

// ---- 還原（STATE-1、STATE-2、SEC-2）----

#[tokio::test]
async fn a_restore_that_fails_on_a_newer_version_leaves_current_data_untouched() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "A", "login_name": "acc-a", "password": "pw-a" })).await;
    let kept = h.dir.path().join("old-copy.db");
    std::fs::copy(h.backups_dir().join(h.keep_daily("snap-1000000000000-x.db")), &kept).unwrap();
    let later = h.create(json!({ "nickname": "之後新增", "login_name": "acc-later" })).await;
    h.ok("POST", &format!("/api/accounts/{a}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    h.remove_password(&a).await;

    for (name, version) in [("snap-1000000000001-newer.db", 99), ("snap-1000000000002-negative.db", -1)] {
        std::fs::copy(&kept, h.backups_dir().join(name)).unwrap();
        rusqlite::Connection::open(h.backups_dir().join(name))
            .unwrap()
            .execute_batch(&format!("PRAGMA user_version = {version}"))
            .unwrap();
        let (status, v) = h.restore(name).await;
        assert_ne!(status, StatusCode::OK, "{name}: {v}");
        assert!(!h.backup_files().iter().any(|f| f.contains("before-restore")), "a failed restore takes no snapshot");
        let list = h.ok("GET", "/api/accounts", None).await;
        assert!(list.as_array().unwrap().iter().any(|x| x["id"] == later.as_str()), "{name}");
        let av = h.account(&a).await;
        assert_eq!((av["lifecycle"].as_str(), av["has_password"].as_bool()), (Some("Archived"), Some(false)));
    }

    stop(h.router, h.app);
    assert!(App::new(deps(h.dir.path(), h.riot.clone(), h.clock.clone())).is_ok(), "still starts");
}

#[tokio::test]
async fn a_backup_missing_bookkeeping_tables_restores_without_bringing_destroyed_secrets_back() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "A", "login_name": "acc-a", "password": "pw-a" })).await;
    let snap = h.keep_daily("snap-1000000000000-notomb.db");
    rusqlite::Connection::open(h.backups_dir().join(&snap)).unwrap().execute_batch("DROP TABLE meta;").unwrap();
    // 少了記帳表也一樣：金鑰刪了，備份裡的密文解不開
    h.remove_password(&a).await;
    assert!(!h.holds_credentials(&snap));

    h.ok("GET", &format!("/api/backups/{snap}/preview"), None).await;
    let (status, v) = h.restore(&snap).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let av = h.account(&a).await;
    assert_eq!((av["lifecycle"].as_str(), av["has_password"].as_bool()), (Some("Active"), Some(false)));
}

#[tokio::test]
async fn a_backup_with_a_broken_accounts_table_is_refused_and_changes_nothing() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "A", "login_name": "acc-a" })).await;
    let snap = h.keep_daily("snap-1000000000000-broken.db");
    rusqlite::Connection::open(h.backups_dir().join(&snap))
        .unwrap()
        .execute_batch("ALTER TABLE accounts DROP COLUMN notes;")
        .unwrap();
    h.ok("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "notes": "目前的" }))).await;
    let (status, _) = h.restore(&snap).await;
    assert_ne!(status, StatusCode::OK);
    assert_eq!(h.account(&a).await["notes"], "目前的");
}

#[tokio::test]
async fn restoring_does_not_bring_back_stale_reminders_that_would_wipe_the_undo_snapshot() {
    let h = h();
    h.unlock().await;
    let x = h.create(json!({ "nickname": "要刪密碼的號", "login_name": "acc-x", "password": "pw-x" })).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await;
    let held = h.hold(&h.snap());
    h.remove_password(&x).await;
    drop(held);
    h.app.tick();
    let day1 = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();

    h.clock.advance(DAY);
    h.create(json!({ "nickname": "隔天的工作", "login_name": "acc-work" })).await;
    h.ok("POST", &format!("/api/backups/{day1}/restore"), None).await;
    let undo: Vec<String> = h.backup_files().into_iter().filter(|f| f.contains("before-restore")).collect();
    assert_eq!(undo.len(), 1);
    h.app.tick();
    assert!(h.backup_files().contains(&undo[0]), "the before-restore snapshot is still there");
}

// ---- 客戶端的登入狀態檔（SEC-3）----

/// 登入擁有者紀錄（資料庫的 last_seen 與跟它一起寫的標記；標記也寫在資料夾的 login-owner.stamp，兩邊對得上才可信）
fn login_owner(dir: &std::path::Path) -> (Option<String>, bool) {
    let db = dir.join("accounts.db");
    let file = std::fs::read_to_string(dir.join(lam::app::OWNER_STAMP_FILE)).ok().map(|s| s.trim().to_string());
    (meta_of(&db, "last_seen_puuid"), meta_of(&db, "login_owner_stamp") == file)
}

/// 切帳卡住（助手已經把 A 的登入狀態檔寫進客戶端，客戶端卻一直沒起來）：助手照樣記下磁碟上的檔是 A 的，重開後也一樣可信
#[tokio::test]
async fn the_login_file_owner_written_by_a_stuck_switch_survives_a_restart() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let _p = h.linked("Prev", "puuid-p", b"blob-p").await; // 客戶端最後登入的是 P
    h.riot.s().shutdown_delay = Duration::from_millis(200);
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    h.wait_stage("Preparing").await;
    h.riot.s().client_override = Some(ClientState::Starting); // 客戶端卡在啟動
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed", "{job}");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(&b"blob-a"[..]));
    {
        let mut s = h.riot.s();
        s.client_override = None;
        s.running = false;
        s.signed_in = None;
    }
    assert_eq!(login_owner(h.dir.path()), (Some("puuid-a".to_string()), true));
    let h = h.restart(|_| {}).unwrap();
    h.unlock().await;
    h.app.tick();
    assert_eq!(login_owner(h.dir.path()), (Some("puuid-a".to_string()), true), "the owner record survives a restart");
}

// ---- 匯入與不重複（STATE-3、STATE-4）----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_tabs_importing_the_same_list_at_once_do_not_create_duplicates() {
    let h = Arc::new(h());
    h.unlock().await;
    let text: String = (0..300).map(|i| format!("號{i},login{i},pw{i},Name{i}#TW2,TW2,\n")).collect();
    let (h1, h2) = (h.clone(), h.clone());
    let (t1, t2) = (text.clone(), text.clone());
    let (r1, r2) = tokio::join!(
        tokio::spawn(async move { h1.call("POST", "/api/import", Some(json!({ "text": t1 }))).await }),
        tokio::spawn(async move { h2.call("POST", "/api/import", Some(json!({ "text": t2 }))).await }),
    );
    let (r1, r2) = (r1.unwrap(), r2.unwrap());
    let total = r1.1["imported"].as_i64().unwrap() + r2.1["imported"].as_i64().unwrap();
    assert_eq!(total, 300, "{r1:?} / {r2:?}");
    assert_eq!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().len(), 300);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_tabs_adding_the_same_login_at_once_create_only_one_record() {
    let h = Arc::new(h());
    for round in 0..20 {
        let login = format!("same-{round}");
        let (h1, h2) = (h.clone(), h.clone());
        let (l1, l2) = (login.clone(), login.clone());
        let (r1, r2) = tokio::join!(
            tokio::spawn(async move { h1.call("POST", "/api/accounts", Some(json!({ "login_name": l1 }))).await }),
            tokio::spawn(async move { h2.call("POST", "/api/accounts", Some(json!({ "login_name": l2 }))).await }),
        );
        let ok = [r1.unwrap().0, r2.unwrap().0].iter().filter(|s| **s == StatusCode::OK).count();
        assert_eq!(ok, 1, "round {round}");
    }
}

#[tokio::test]
async fn adding_and_importing_agree_on_duplicates_with_non_ascii_case_and_composition() {
    let h = h();
    h.create(json!({ "nickname": "a", "riot_id": "Äpfel#TW2", "login_name": "Ärger" })).await;
    let p = h.ok("POST", "/api/import/preview", Some(json!({ "text": "b,,,äpfel#TW2,," }))).await;
    assert_eq!(p[0]["status"], "duplicate");
    let (status, v) = h.call("POST", "/api/accounts", Some(json!({ "nickname": "b", "riot_id": "äpfel#TW2" }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    // 分解形式（A + 結合用分音符）也是同一個
    let decomposed = "A\u{0308}pfel#TW2";
    let (status, _) = h.call("POST", "/api/accounts", Some(json!({ "nickname": "c", "riot_id": decomposed }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let p = h.ok("POST", "/api/import/preview", Some(json!({ "text": "c,a\u{0308}rger,,,," }))).await;
    assert_eq!(p[0]["status"], "duplicate");
}

#[tokio::test]
async fn group_names_differing_only_in_non_ascii_case_or_composition_are_duplicates() {
    let h = h();
    h.ok("POST", "/api/groups", Some(json!({ "name": "Äpfel" }))).await;
    let (status, _) = h.call("POST", "/api/groups", Some(json!({ "name": "äpfel" }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = h.call("POST", "/api/groups", Some(json!({ "name": "A\u{0308}pfel" }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let other = h.ok("POST", "/api/groups", Some(json!({ "name": "別的" }))).await["id"].as_i64().unwrap();
    let (status, _) = h.call("PATCH", &format!("/api/groups/{other}"), Some(json!({ "name": "äPFEL" }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

/// 改狀態時多帶的欄位不理：照常封存（不動密碼）、不記下來；PATCH 不認得的欄位照樣 400
#[tokio::test]
async fn extra_fields_in_a_state_change_are_ignored_and_unknown_patch_fields_are_refused() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "a", "login_name": "acc-a", "password": "pw" })).await;
    let v =
        h.ok("POST", &format!("/api/accounts/{a}/lifecycle"), Some(json!({ "to": "Archived", "extra": 1200 }))).await;
    assert_eq!((v["lifecycle"].clone(), v["has_password"].clone()), (json!("Archived"), json!(true)), "{v}");
    assert!(v.get("extra").is_none(), "{v}");
    let (status, _) = h.call("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "extra": 5 }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

// ---- 網頁的安全標頭（WEB-01）----

#[tokio::test]
async fn pages_cannot_be_framed_or_sniffed_and_api_responses_are_not_cached() {
    let h = h();
    let get = |path: &str, cookie: bool| {
        let mut b = Request::builder().uri(path).header("host", format!("127.0.0.1:{PORT}"));
        if cookie {
            b = b.header("cookie", format!("lam_token={}", h.token));
        }
        b.body(Body::empty()).unwrap()
    };
    for (path, cookie) in
        [("/", false), ("/app.js", false), ("/crests/gold.svg", false), ("/api/accounts", true), ("/api/status", false)]
    {
        let res = h.router.clone().oneshot(get(path, cookie)).await.unwrap();
        let hd = res.headers();
        assert_eq!(hd["x-frame-options"], "DENY", "{path}");
        assert_eq!(hd["x-content-type-options"], "nosniff", "{path}");
        let csp = hd["content-security-policy"].to_str().unwrap();
        assert!(csp.contains("frame-ancestors 'none'") && csp.contains("default-src 'self'"), "{path}: {csp}");
        if path.starts_with("/api/") {
            assert_eq!(hd["cache-control"], "no-store", "{path}");
        }
    }
}

// ==== 第 2 輪 ====

// ---- 序號不倒退、不溢位（BYP-1、BYP-2）----

#[tokio::test]
async fn restoring_an_older_backup_then_removing_the_password_leaves_the_undo_snapshot_unreadable() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "nickname": "A", "login_name": "acc-a", "password": "p1" })).await;
    h.clock.advance(1000);
    h.ok("POST", "/api/import", Some(json!({ "text": "x,acc-x,,,," }))).await; // 快照 S_old：A 的密碼是第一份
    let s_old = h.snap();
    for p in ["p2", "p3", "p4", "p5", "p6"] {
        h.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": p }))).await;
    }
    h.clock.advance(1000);
    // 還原較舊的備份；還原前快照裡 A 的密碼比它新
    h.ok("POST", &format!("/api/backups/{s_old}/restore"), None).await;
    let s_br = h.backup_files().into_iter().find(|f| f.contains("before-restore")).unwrap();
    // 刪密碼時不在資料夾裡的那份放回來也一樣：還原前快照裡 A 的密碼是最新的那份，金鑰是 A 拿過的，刪密碼時一起刪了
    let outside = h.stash(&s_br);
    h.clock.advance(1000);
    h.remove_password(&id).await;
    h.put_back(&outside, &s_br);
    // 想「復原剛才的還原」：刪密碼前寫過的密碼都不能回來
    h.ok("POST", &format!("/api/backups/{s_br}/restore"), None).await;
    let v = h.account(&id).await;
    let (status, _) = h.call("POST", &format!("/api/accounts/{id}/copy"), Some(json!({ "field": "password" }))).await;
    assert_eq!(v["has_password"], false, "{v}");
    assert_eq!(status, StatusCode::CONFLICT);
}

// ---- 還原失敗不動快照、並行還原（BYP-3、BYP-5）----

/// 被別的工具改過的備份（頁面大小不同、多了 trigger）：只帶資料進助手自己的結構，照常還原；
/// trigger 不會跟過來，之後的銷毀照常（設計檢視 D13：不再擋「被改過」的備份）
#[tokio::test]
async fn backups_altered_by_other_tools_restore_into_the_assistants_own_schema() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "nickname": "A", "login_name": "acc-a", "password": "pw" })).await;
    let good = h.keep_daily("snap-1000000000000-good.db");
    let crafted = [
        // 頁面大小不同
        ("snap-1000000000001-pagesize.db", "PRAGMA journal_mode=DELETE; PRAGMA page_size=1024; VACUUM;"),
        // 多了 trigger（帶過來的話，清掉的密碼會被寫回去）
        (
            "snap-1000000000002-trigger.db",
            "CREATE TRIGGER keep AFTER UPDATE OF password_enc ON accounts WHEN new.password_enc IS NULL
             BEGIN UPDATE accounts SET password_enc = old.password_enc WHERE id = old.id; END;",
        ),
    ];
    for (name, sql) in crafted {
        std::fs::copy(h.backups_dir().join(&good), h.backups_dir().join(name)).unwrap();
        rusqlite::Connection::open(h.backups_dir().join(name)).unwrap().execute_batch(sql).unwrap();
    }
    for (name, _) in crafted {
        h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "notes": "之後改的" }))).await;
        h.clock.advance(1000);
        let (status, v) = h.restore(name).await;
        assert_eq!(status, StatusCode::OK, "{name}: {v}");
        let a = h.account(&id).await;
        assert_eq!((a["notes"].as_str(), a["has_password"].as_bool()), (Some(""), Some(true)), "{name}: {a}");
    }
    // 最後還原的是多了 trigger 的那份：清掉密碼照常清得掉
    h.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": null }))).await;
    assert_eq!(h.account(&id).await["has_password"], false, "the trigger did not come along");
}

#[test]
fn two_tabs_restoring_different_backups_at_once_each_get_the_backup_they_chose() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let h = h();
    rt.block_on(h.unlock());
    let notes = "x".repeat(512 * 1024); // 讓複製備份花一點時間
    let make = |name: &str| {
        for a in h.app.accounts().unwrap() {
            if a.lifecycle != lam::model::Lifecycle::Archived {
                h.app.change_lifecycle(&a.id, "Archived").unwrap();
            }
            h.app.delete_account(&a.id).unwrap();
        }
        let input = json!({ "nickname": name, "login_name": name, "notes": notes });
        h.app.create_account(input.as_object().unwrap()).unwrap();
    };
    let a_copy = h.dir.path().join("a-copy.db");
    for round in 0..10 {
        // 刪帳號會清掉所有舊備份：A 的備份先放到資料夾外，做完 B 再放回去
        make("onlyA");
        let snap_a = format!("snap-10000000{round:02}000-A.db");
        std::fs::copy(h.backups_dir().join(h.keep_daily(&snap_a)), &a_copy).unwrap();
        make("onlyB");
        let snap_b = h.keep_daily(&format!("snap-10000000{round:02}001-B.db"));
        std::fs::copy(&a_copy, h.backups_dir().join(&snap_a)).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let spawn = |name: String| {
            let (app, b) = (h.app.clone(), barrier.clone());
            std::thread::spawn(move || {
                b.wait();
                app.restore(&name).map_err(|e| e.message)
            })
        };
        let (ta, tb) = (spawn(snap_a), spawn(snap_b));
        let (ra, rb) = (ta.join().unwrap(), tb.join().unwrap());
        let names: Vec<String> = h.app.accounts().unwrap().into_iter().map(|a| a.nickname).collect();
        assert!(ra.is_ok() && rb.is_ok(), "round {round}: A={ra:?} B={rb:?}");
        assert!(names == ["onlyA"] || names == ["onlyB"], "round {round}: {names:?}");
    }
}

#[tokio::test]
async fn restore_errors_do_not_show_local_paths() {
    let h = h();
    h.unlock().await;
    h.create(json!({ "nickname": "A", "login_name": "acc-a" })).await;
    // 壞掉的檔，以及打不開的項目（資料夾，SQLite 開檔失敗的訊息會附上完整路徑）
    std::fs::write(h.backups_dir().join("snap-1000000000000-junk.db"), b"not a database at all, just junk bytes")
        .unwrap();
    std::fs::create_dir(h.backups_dir().join("snap-1000000000001-dir.db")).unwrap();
    let dir = h.dir.path().to_string_lossy().to_string();
    for name in ["snap-1000000000000-junk.db", "snap-1000000000001-dir.db"] {
        for (method, action) in [("POST", "restore"), ("GET", "preview")] {
            let (status, v) = h.call(method, &format!("/api/backups/{name}/{action}"), None).await;
            assert_ne!(status, StatusCode::OK);
            let msg = v["error"].as_str().unwrap();
            assert!(!msg.contains(&dir) && !msg.contains(":\\"), "{name} {action}: {msg}");
        }
    }
}

// ---- 切走前更新上一個帳號的登入狀態（FLOW-1）----

#[tokio::test]
async fn switching_away_does_not_replace_a_working_saved_login_with_an_unverified_file() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    {
        // 使用者自己登入 A、沒勾保持登入：磁碟上的檔不能自動登入（沒註冊的 blob）
        let mut s = h.riot.s();
        s.running = true;
        s.signed_in = Some(identity("puuid-a", "Alpha#TW2"));
        s.session_file = Some(b"blob-nopersist".to_vec());
    }
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "A's working saved login was replaced: {job}");
    assert_eq!(h.account(&a).await["session"], "Linked");
}

#[tokio::test]
async fn the_previous_record_never_receives_another_accounts_login_file() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let _b = h.linked("Beta", "puuid-b", b"blob-b").await;
    let c = h.linked("Gamma", "puuid-c", b"blob-c").await;
    {
        let mut s = h.riot.s();
        s.running = true;
        s.signed_in = Some(identity("puuid-a", "Alpha#TW2")); // 客戶端回報 A
        s.session_file = Some(b"blob-b".to_vec()); // 檔案卻是 B 的
    }
    h.ok("POST", "/api/switch", Some(json!({ "account_id": c }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "A was saved with B's login: {job}");
}

#[tokio::test]
async fn switching_to_the_signed_in_account_keeps_its_saved_login_when_the_file_is_unverified() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    // 連結當下磁碟上的檔就是 B 保存的那份（之後輪換 token 照常更新，見 a_login_saved_by_linking_…）；
    // 使用者登出（背景監看看到登入畫面）再自己登入 B、沒勾保持登入：檔案核對不了
    h.riot.s().signed_in = None;
    h.ok("GET", "/api/status", None).await;
    {
        let mut s = h.riot.s();
        s.signed_in = Some(identity("puuid-b", "Beta#TW2"));
        s.session_file = Some(b"blob-nopersist".to_vec());
    }
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await; // 「已是這個帳號」
    assert_eq!(h.wait_job().await["stage"], "Done");
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "B's saved login was replaced by the unverified file: {job}");
}

#[tokio::test]
async fn a_login_the_client_refreshed_after_an_automatic_login_is_still_saved_when_switching_away() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await; // 助手寫入 A 的檔、自動登入成 A
    assert_eq!(h.wait_job().await["stage"], "Done");
    // 客戶端輪換了 token：檔案換成新的，舊的失效
    h.riot.register(b"blob-a2", identity("puuid-a", "Alpha#TW2"));
    h.riot.s().session_file = Some(b"blob-a2".to_vec());
    h.riot.s().sessions.remove(b"blob-a".as_slice());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-a2".as_slice()));
}

#[tokio::test]
async fn the_token_refresh_still_happens_after_the_assistant_restarts() {
    // 實機：助手開機時啟動，客戶端用助手上次寫的檔自動登入；重開後第一次切走也要更新 token
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    stop(h.router, h.app);
    // 助手沒在跑的期間客戶端輪換了 token
    h.riot.register(b"blob-a2", identity("puuid-a", "Alpha#TW2"));
    h.riot.s().session_file = Some(b"blob-a2".to_vec());
    h.riot.s().sessions.remove(b"blob-a".as_slice());
    let app = App::new(deps(h.dir.path(), h.riot.clone(), h.clock.clone())).unwrap();
    let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
    let token = app.redeem_bootstrap_code(&code).unwrap();
    let h = H { router: lam::api::router(app.clone(), PORT), app, token, ..h };
    h.unlock().await;
    h.ok("GET", "/api/status", None).await; // 背景監看看到客戶端登入的還是 A
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "the refreshed token was not saved after the restart: {job}");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-a2".as_slice()));
}

#[tokio::test]
async fn a_sign_out_seen_after_a_restart_still_stops_the_refresh() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    h.riot.s().signed_in = None; // 登出：停在登入畫面
    h.ok("GET", "/api/status", None).await;
    stop(h.router, h.app);
    {
        // 重開前使用者自己登入 A、沒勾保持登入
        let mut s = h.riot.s();
        s.signed_in = Some(identity("puuid-a", "Alpha#TW2"));
        s.session_file = Some(b"blob-nopersist".to_vec());
    }
    let app = App::new(deps(h.dir.path(), h.riot.clone(), h.clock.clone())).unwrap();
    let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
    let token = app.redeem_bootstrap_code(&code).unwrap();
    let h = H { router: lam::api::router(app.clone(), PORT), app, token, ..h };
    h.unlock().await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done", "A's working login was replaced");
}

#[tokio::test]
async fn a_sign_out_seen_after_an_automatic_login_stops_the_refresh() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    // 使用者登出（背景監看看到登入畫面），再自己登入 A、沒勾保持登入
    h.riot.s().signed_in = None;
    h.ok("GET", "/api/status", None).await;
    {
        let mut s = h.riot.s();
        s.signed_in = Some(identity("puuid-a", "Alpha#TW2"));
        s.session_file = Some(b"blob-nopersist".to_vec());
    }
    h.ok("GET", "/api/status", None).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(h.wait_job().await["stage"], "Done");
}

// ---- 等使用者登入時鎖定（FLOW-2）----

#[tokio::test]
async fn locking_while_waiting_for_the_user_stops_the_job_before_saving_a_login() {
    let h = h();
    h.unlock().await;
    let c = h.create(json!({ "nickname": "Gamma", "riot_id": "Gamma#TW2" })).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": c }))).await;
    h.wait_stage("AwaitingUser").await;
    h.ok("POST", "/api/lock", None).await;
    h.riot.user_logs_in(b"blob-c", identity("puuid-c", "Gamma#TW2"));
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Cancelled", "{job}");
    assert_eq!(h.account(&c).await["session"], Value::Null);
}

// ---- 設定快速登入、連結時的 Riot ID 不重複（FLOW-3）----

#[tokio::test]
async fn enrolling_does_not_create_two_records_with_the_same_riot_id() {
    let h = h();
    h.unlock().await;
    let _r1 = h.create(json!({ "nickname": "主號", "riot_id": "Same#TW2" })).await;
    let r2 = h.create(json!({ "login_name": "login-puuid-s" })).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": r2 }))).await;
    h.wait_stage("AwaitingUser").await;
    h.riot.user_logs_in(b"blob-s", identity("puuid-s", "Same#TW2")); // 登入帳號跟 r2 相同
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert!(job["message"].as_str().unwrap().contains("主號"), "the result says which record has that Riot ID: {job}");
    let list = h.ok("GET", "/api/accounts", None).await;
    let same = list.as_array().unwrap().iter().filter(|a| a["riot_id"] == "Same#TW2").count();
    assert_eq!(same, 1, "{list}");
    assert_eq!(h.account(&r2).await["session"], "Linked");
}

#[tokio::test]
async fn linking_does_not_give_a_record_a_riot_id_another_record_already_has() {
    let h = h();
    h.unlock().await;
    let _r1 = h.create(json!({ "nickname": "主號", "riot_id": "Same#TW2" })).await;
    let r2 = h.create(json!({ "login_name": "other-login" })).await;
    h.riot.register(b"blob-s", identity("puuid-s", "Same#TW2"));
    h.riot.sign_in_with(b"blob-s");
    for confirm in [false, true] {
        let (status, v) = h.call("POST", "/api/link", Some(json!({ "account_id": r2, "confirm": confirm }))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        assert!(v["error"].as_str().unwrap().contains("主號"), "{v}");
    }
    assert_eq!(h.account(&r2).await["session"], Value::Null);
}

// ---- 設定快速登入失敗後的登入狀態檔擁有者（BYP-4）----

#[tokio::test]
async fn an_enroll_that_ends_with_another_saved_account_signed_in_still_records_who_owns_the_login_file() {
    let h = h();
    h.unlock().await;
    let _y = h.linked("Yee", "puuid-y", b"blob-y").await;
    let t = h.create(json!({ "nickname": "T", "login_name": "t-login" })).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": t }))).await;
    h.wait_stage("AwaitingUser").await;
    // 使用者在登入畫面登入的是 Y（勾保持登入），客戶端把 Y 的登入狀態寫進檔案
    h.riot.user_logs_in(b"blob-y2", identity("puuid-y", "Yee#TW2"));
    assert_eq!(h.wait_job().await["stage"], "Failed");
    {
        // 沒有分頁打過 /api/status 就關掉客戶端
        let mut s = h.riot.s();
        s.running = false;
        s.signed_in = None;
    }
    assert_eq!(h.riot.s().session_file.as_deref(), Some(&b"blob-y2"[..]));
    assert_eq!(login_owner(h.dir.path()), (Some("puuid-y".to_string()), true), "the file left in the client is Y's");
}

// ---- 編輯資料不蓋掉別處的變更（UI-1）、OP.GG 連結（UI-5）----

#[tokio::test]
async fn an_edit_based_on_stale_values_is_refused_and_changes_nothing() {
    let h = h();
    let id = h.create(json!({ "nickname": "副號", "riot_id": "Alt#TW2", "region": "TW2" })).await;
    // 對話框開著時另一個分頁改了 Riot ID
    h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "riot_id": "Renamed#TW2" }))).await;
    let (status, v) = h
        .call(
            "PATCH",
            &format!("/api/accounts/{id}"),
            Some(json!({ "nickname": "副號2", "riot_id": "Alt#TW2", "expect": { "nickname": "副號", "riot_id": "Alt#TW2" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["stale"], true);
    let a = h.account(&id).await;
    assert_eq!((a["nickname"].clone(), a["riot_id"].clone()), (json!("副號"), json!("Renamed#TW2")));
    // 只送改過的欄位、舊值對得上：照常儲存，別的欄位不動
    h.ok(
        "PATCH",
        &format!("/api/accounts/{id}"),
        Some(json!({ "nickname": "副號2", "expect": { "nickname": "副號" } })),
    )
    .await;
    let a = h.account(&id).await;
    assert_eq!((a["nickname"].clone(), a["riot_id"].clone()), (json!("副號2"), json!("Renamed#TW2")));
}

#[tokio::test]
async fn opgg_links_must_name_a_host_when_adding_or_editing() {
    let h = h();
    for bad in ["https://", "http://", "https:///x", "https://a b", "https://:80"] {
        let (status, v) = h.call("POST", "/api/accounts", Some(json!({ "login_name": "x", "opgg_url": bad }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {v}");
    }
    let id = h.create(json!({ "login_name": "x", "opgg_url": "https://op.gg/lol/summoners/tw/A-TW2" })).await;
    let (status, _) = h.call("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "opgg_url": "https://" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "opgg_url": "HTTPS://op.gg:443/x?y#z" }))).await;
    let (status, _) = h
        .call("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "opgg_url": "HTTPS://user@op.gg:443/x?y#z" })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "userinfo hides the real host");
}

// ==== 第 3 輪 ====

// ---- 剛保存的登入之後照樣更新 token（BYP3-1、BYP3-1b）----

#[tokio::test]
async fn a_login_saved_by_enrolling_is_still_refreshed_when_switching_away() {
    let h = h();
    h.unlock().await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    let e = h.create(json!({ "nickname": "Echo", "riot_id": "Echo#TW2" })).await;
    // 設定快速登入：助手清掉登入檔、開登入畫面，使用者登入（勾保持登入）
    h.ok("POST", "/api/switch", Some(json!({ "account_id": e }))).await;
    h.wait_stage("AwaitingUser").await;
    h.riot.user_logs_in(b"blob-e1", identity("puuid-e", "Echo#TW2"));
    assert_eq!(h.wait_job().await["stage"], "Done");
    assert_eq!(h.account(&e).await["session"], "Linked");
    // 玩了一陣子，客戶端輪換 token；切走再切回，全程不用重打密碼
    h.rotate(b"blob-e1", b"blob-e2", "puuid-e", "Echo#TW2");
    assert_eq!(h.switch(&b).await["stage"], "Done");
    let job = h.switch(&e).await;
    assert_eq!(job["stage"], "Done", "Echo's saved login was never refreshed: {job}");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-e2".as_slice()));
}

#[tokio::test]
async fn a_login_saved_after_signing_in_again_is_still_refreshed_when_switching_away() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    // A 保存的登入失效：切過去停在登入畫面，使用者重登（勾保持登入）
    h.riot.s().sessions.remove(b"blob-a".as_slice());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    h.wait_stage("AwaitingUser").await;
    h.riot.user_logs_in(b"blob-a1", identity("puuid-a", "Alpha#TW2"));
    assert_eq!(h.wait_job().await["stage"], "Done");
    h.rotate(b"blob-a1", b"blob-a2", "puuid-a", "Alpha#TW2");
    assert_eq!(h.switch(&b).await["stage"], "Done");
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "Alpha's re-saved login was never refreshed: {job}");
}

#[tokio::test]
async fn a_login_saved_by_linking_is_still_refreshed_when_switching_away() {
    let h = h();
    h.unlock().await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await; // 客戶端現在是 A，剛連結
    h.rotate(b"blob-a", b"blob-a2", "puuid-a", "Alpha#TW2");
    assert_eq!(h.switch(&b).await["stage"], "Done");
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "Alpha's linked login was never refreshed: {job}");
}

#[tokio::test]
async fn a_login_saved_while_already_signed_in_is_still_refreshed_when_switching_away() {
    let h = h();
    h.unlock().await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    let a = h.create(json!({ "nickname": "Alpha", "riot_id": "Alpha#TW2" })).await;
    h.riot.register(b"blob-a", identity("puuid-a", "Alpha#TW2"));
    h.riot.sign_in_with(b"blob-a");
    // 還沒保存登入的紀錄，客戶端已經登入它：「已是這個帳號」直接保存
    assert_eq!(h.switch(&a).await["stage"], "Done");
    assert_eq!(h.account(&a).await["session"], "Linked");
    h.rotate(b"blob-a", b"blob-a2", "puuid-a", "Alpha#TW2");
    assert_eq!(h.switch(&b).await["stage"], "Done");
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "{job}");
}

#[tokio::test]
async fn signing_in_again_after_the_wait_timed_out_replaces_the_expired_saved_login() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    // A 保存的登入失效：切過去停在登入畫面，使用者登入得太慢，助手等到逾時
    h.riot.s().sessions.remove(b"blob-a".as_slice());
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Failed", "{job}");
    assert_eq!(h.account(&a).await["session"], "Expired");
    // 使用者還是在那個登入畫面登入了（勾保持登入），照提示「再按一次」
    h.riot.user_logs_in(b"blob-a1", identity("puuid-a", "Alpha#TW2"));
    assert_eq!(h.switch(&a).await["stage"], "Done");
    assert_eq!(h.account(&a).await["session"], "Linked", "the expired saved login was kept");
    assert_eq!(h.switch(&b).await["stage"], "Done");
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "{job}");
}

// ---- 還原一律倒進助手自己的表結構（BYP3-2）----

#[tokio::test]
async fn a_backup_whose_accounts_table_lost_its_constraints_is_restored_into_the_assistants_own_schema() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "nickname": "A", "login_name": "acc-a", "password": "pw" })).await;
    let t = h.create(json!({ "nickname": "T", "login_name": "acc-t" })).await;
    h.riot.register(b"blob-t", identity("puuid-t", "T#TW2"));
    h.riot.sign_in_with(b"blob-t");
    h.ok("POST", "/api/link", Some(json!({ "account_id": t }))).await;
    let crafted = [
        // 欄位一個不少，只是沒有 PRIMARY KEY 與 NOT NULL（例如被別的工具匯出再匯入）
        "ALTER TABLE accounts RENAME TO old; CREATE TABLE accounts AS SELECT * FROM old; DROP TABLE old;",
        // 擋掉封存的 CHECK、存檔時默默刪別筆的 ON CONFLICT REPLACE、全部變成 TEXT 的欄位
        "ALTER TABLE accounts RENAME TO old;
         CREATE TABLE accounts (id TEXT PRIMARY KEY, nickname TEXT UNIQUE ON CONFLICT REPLACE, riot_id TEXT,
           region TEXT, login_name TEXT, password_enc BLOB, lifecycle TEXT CHECK (lifecycle <> 'Archived'),
           pinned TEXT, notes TEXT, opgg_url TEXT, goal_solo TEXT, goal_flex TEXT, rank_solo TEXT,
           rank_flex TEXT, session_blob_enc BLOB, session_puuid TEXT, session_captured_at TEXT,
           session_verified_at TEXT, session_status TEXT,
           last_used_at TEXT, created_at TEXT, updated_at TEXT, status TEXT, group_id TEXT,
           nickname_auto TEXT, custom_fields TEXT, lock_reason TEXT, password_key TEXT, session_key TEXT);
         INSERT INTO accounts SELECT * FROM old;
         DROP TABLE old;",
    ];
    for (i, sql) in crafted.iter().enumerate() {
        let name = h.keep_daily(&format!("snap-100000000000{i}-crafted.db"));
        rusqlite::Connection::open(h.backups_dir().join(&name)).unwrap().execute_batch(sql).unwrap();
        h.ok("GET", &format!("/api/backups/{name}/preview"), None).await;
        let (status, v) = h.restore(&name).await;
        assert_eq!(status, StatusCode::OK, "{i}: {v}");
        // 之後的寫入照常，也不會默默刪掉別筆
        h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "nickname": "T", "expect": { "nickname": "A" } })))
            .await;
        h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "nickname": "A" }))).await;
        assert_eq!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().len(), 2, "{i}: no record vanished");
    }
    // 封存（CHECK 不再擋）、刪密碼與永久刪除的銷毀照常
    h.ok("POST", &format!("/api/accounts/{id}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    let v = h.account(&id).await;
    assert_eq!((v["lifecycle"].clone(), v["has_password"].clone()), (json!("Archived"), json!(true)), "{v}");
    h.remove_password(&id).await;
    assert_eq!(h.account(&id).await["has_password"], false);
    let (_, t_login) = h.sealed_of(&t);
    assert!(h.opens(t_login.as_ref()));
    h.delete_for_good(&t).await;
    assert!(!h.opens(t_login.as_ref()), "T's login is destroyed");
    assert_eq!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().len(), 1);
    // 下一份每日備份也是助手自己的結構
    let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    let pk: i64 = rusqlite::Connection::open(h.backups_dir().join(daily))
        .unwrap()
        .query_row("SELECT pk FROM pragma_table_info('accounts') WHERE name = 'id'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(pk, 1);
}

#[tokio::test]
async fn a_backup_with_duplicate_ids_or_unreadable_values_is_refused_before_taking_a_snapshot() {
    let h = h();
    h.unlock().await;
    h.create(json!({ "nickname": "A", "login_name": "acc-a" })).await;
    let crafted = [
        (
            "snap-1000000000000-dup.db",
            "ALTER TABLE accounts RENAME TO old; CREATE TABLE accounts AS SELECT * FROM old;
             INSERT INTO accounts SELECT * FROM old; DROP TABLE old;",
        ),
        (
            "snap-1000000000001-type.db",
            "ALTER TABLE accounts RENAME TO old; CREATE TABLE accounts AS SELECT * FROM old; DROP TABLE old;
             UPDATE accounts SET created_at = 'yesterday';",
        ),
    ];
    for (name, sql) in crafted {
        h.keep_daily(name);
        rusqlite::Connection::open(h.backups_dir().join(name)).unwrap().execute_batch(sql).unwrap();
    }
    let before = h.backup_files();
    for (name, _) in crafted {
        let (status, v) = h.restore(name).await;
        assert_ne!(status, StatusCode::OK, "{name}: {v}");
        assert!(v["error"].as_str().unwrap().contains("被改過"), "{name}: {v}");
    }
    assert_eq!(h.backup_files(), before);
}

// ---- 就地編輯也帶舊值（BYP3-3：前端送 expect，這裡驗後端對備註與目標的比對）----

#[tokio::test]
async fn notes_and_goals_edited_in_place_are_refused_when_changed_elsewhere() {
    let h = h();
    let id = h.create(json!({ "nickname": "主號", "notes": "舊的" })).await;
    h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "notes": "另一分頁寫的" }))).await;
    let (status, v) = h
        .call("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "notes": "草稿", "expect": { "notes": "舊的" } })))
        .await;
    assert_eq!((status, v["stale"].clone()), (StatusCode::CONFLICT, json!(true)), "{v}");
    assert_eq!(h.account(&id).await["notes"], "另一分頁寫的");
    let gold = json!({ "tier": "GOLD", "division": "IV", "lp": null });
    h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "goal_solo": gold }))).await;
    let (status, _) = h
        .call(
            "PATCH",
            &format!("/api/accounts/{id}"),
            Some(json!({ "goal_solo": { "tier": "SILVER" }, "expect": { "goal_solo": null } })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let seen = h.account(&id).await["goal_solo"].clone();
    h.ok(
        "PATCH",
        &format!("/api/accounts/{id}"),
        Some(json!({ "goal_solo": { "tier": "SILVER" }, "expect": { "goal_solo": seen } })),
    )
    .await;
    assert_eq!(h.account(&id).await["goal_solo"]["tier"], "SILVER");
}

// ---- 連結目前登入：每一種確認各自明確同意（FRESH-2）----

#[tokio::test]
async fn a_conflict_that_cannot_be_confirmed_does_not_offer_confirmation() {
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    let c = h.create(json!({ "nickname": "Gamma", "riot_id": "Gamma#TW2" })).await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().shutdown_delay = Duration::from_millis(300);
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    let (status, v) = h.call("POST", "/api/link", Some(json!({ "account_id": c }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    assert!(v["confirm"].is_null(), "a running switch is not something to confirm: {v}");
    // 等切帳完成，舊版前端會送 confirm: true：不算同意任何一種衝突
    assert_eq!(h.wait_job().await["stage"], "Done");
    let (status, v) = h.call("POST", "/api/link", Some(json!({ "account_id": c, "confirm": true }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["confirm"]["kind"], "displace", "{v}");
    assert_eq!(h.account(&b).await["session"], "Linked", "Beta's saved login stays");
    // 客戶端沒登入：也不給確認
    h.riot.s().signed_in = None;
    let (_, v) = h.call("POST", "/api/link", Some(json!({ "account_id": c }))).await;
    assert!(v["confirm"].is_null(), "{v}");
}

#[tokio::test]
async fn each_kind_of_link_confirmation_must_be_given_for_the_identity_that_was_shown() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    let c = h.create(json!({ "nickname": "Gamma", "riot_id": "Gamma#TW2" })).await;
    h.riot.sign_in_with(b"blob-a");
    // 第一步：A 已連到別筆
    let (_, v) = h.call("POST", "/api/link", Some(json!({ "account_id": c }))).await;
    assert_eq!(v["confirm"]["kind"], "displace", "{v}");
    let displace_a = v["confirm"]["token"].clone();
    // 只同意 Riot ID 不同，不算同意搬走別筆的登入
    let body = json!({ "account_id": c, "confirmed": { "riot_id": "Alpha#TW2" } });
    let (_, v) = h.call("POST", "/api/link", Some(body)).await;
    assert_eq!(v["confirm"]["kind"], "displace", "{v}");
    // 同意之後客戶端換成 B：當時同意的是搬走 A 的，B 要重新問
    h.riot.sign_in_with(b"blob-b");
    let body = json!({ "account_id": c, "confirmed": { "displace": displace_a } });
    let (_, v) = h.call("POST", "/api/link", Some(body.clone())).await;
    assert_eq!(v["confirm"]["kind"], "displace", "{v}");
    assert_ne!(v["confirm"]["token"], displace_a);
    assert_eq!(h.account(&b).await["session"], "Linked");
    // 回到 A：同意搬走後還有第二種（Riot ID 不同），要另外同意
    h.riot.sign_in_with(b"blob-a");
    let (_, v) = h.call("POST", "/api/link", Some(body)).await;
    assert_eq!(v["confirm"]["kind"], "riot_id", "{v}");
    assert_eq!(h.account(&a).await["session"], "Linked");
    let confirmed = json!({ "displace": displace_a, "riot_id": v["confirm"]["token"] });
    let v = h.ok("POST", "/api/link", Some(json!({ "account_id": c, "confirmed": confirmed }))).await;
    assert_eq!((v["session"].clone(), v["riot_id"].clone()), (json!("Linked"), json!("Alpha#TW2")));
    assert_eq!(h.account(&a).await["session"], Value::Null);
}

// ---- 日誌不寫別人的 Riot ID（FRESH-4）----

/// 日誌路徑一個行程只能設一次（`lam::set_log_path`）：要看日誌的測試共用這一份，各自只找自己寫的字
fn shared_log() -> std::path::PathBuf {
    static LOG: std::sync::OnceLock<(tempfile::TempDir, std::path::PathBuf)> = std::sync::OnceLock::new();
    let (_, path) = LOG.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lam.log");
        lam::set_log_path(path.clone());
        (dir, path)
    });
    path.clone()
}

#[tokio::test]
async fn the_log_does_not_name_the_other_account_when_the_wrong_one_signs_in() {
    let path = shared_log();
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    let c = h.create(json!({ "nickname": "Gamma", "riot_id": "Gamma#TW2" })).await;
    for (target, stranger) in [(&b, "SomeoneElse#KR1"), (&c, "Another#KR1")] {
        h.riot.sign_in_with(b"blob-a");
        h.riot.s().sessions.remove(b"blob-b".as_slice());
        h.ok("POST", "/api/switch", Some(json!({ "account_id": target }))).await;
        h.wait_stage("AwaitingUser").await;
        h.riot.user_logs_in(format!("blob-{stranger}").as_bytes(), identity(&format!("puuid-{stranger}"), stranger));
        let job = h.wait_job().await;
        assert_eq!(job["stage"], "Failed");
        assert!(job["message"].as_str().unwrap().contains(stranger), "the page still says who signed in: {job}");
    }
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(text.contains("結束於 Failed"), "{text}");
    assert!(!text.contains("SomeoneElse#KR1") && !text.contains("Another#KR1"), "{text}");
}

/// 規格 v1.4：日誌指名帳號只寫紀錄編號，不寫暱稱（暱稱預設就是 Riot ID）；JSON 格式錯誤不記使用者輸入的內容
#[tokio::test]
async fn the_log_names_accounts_by_record_id_and_never_echoes_request_input() {
    let path = shared_log();
    let h = h();
    h.unlock().await;
    let alpha = h.linked("LogNickAlpha", "puuid-log-a", b"blob-log-a").await;
    let beta = h.linked("LogNickBeta", "puuid-log-b", b"blob-log-b").await;
    // 切到 Beta，結果登進來的是已保存的 Alpha：日誌要說是哪一筆，但用編號
    h.riot.sign_in_with(b"blob-log-a");
    h.riot.s().sessions.remove(b"blob-log-b".as_slice());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": beta }))).await;
    h.wait_stage("AwaitingUser").await;
    h.riot.user_logs_in(b"blob-log-a2", identity("puuid-log-a", "LogNickAlpha#TW2"));
    assert_eq!(h.wait_job().await["stage"], "Failed");
    // 格式不對的請求（群組要是數字）：serde 的錯誤原文會帶出送來的值
    let (status, _) = h.call("POST", "/api/accounts/from-riot", Some(json!({ "group_id": "LogSnippetXYZ" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(text.contains(&alpha), "the other saved account is named by its record id: {text}");
    assert!(!text.contains("LogNickAlpha") && !text.contains("LogNickBeta"), "{text}");
    assert!(text.contains("請求格式不對"), "{text}");
    assert!(!text.contains("LogSnippetXYZ"), "{text}");
}

/// 切帳結束的訊息帶暱稱時（設定快速登入時登入的帳號已經保存在別筆）：畫面照樣指名，日誌用紀錄編號組自己的一句
#[tokio::test]
async fn switch_endings_that_name_accounts_are_logged_by_record_id() {
    let path = shared_log();
    let h = h();
    h.unlock().await;
    let own = h.linked("LogOwnMain", "puuid-log-own", b"log-own-blob").await;
    let e = h.create(json!({ "nickname": "LogEnrollNick", "riot_id": "LogEnroll#TW2" })).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": e }))).await;
    h.wait_stage("AwaitingUser").await;
    // 在登入畫面登入的是已經保存在「LogOwnMain」的帳號：不重複保存，結束訊息指名那筆
    h.riot.user_logs_in(b"log-own-blob2", identity("puuid-log-own", "LogOwnMain#TW2"));
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed", "{job}");
    assert!(job["message"].as_str().unwrap().contains("LogOwnMain"), "the page names it: {job}");
    assert_eq!(h.account(&e).await["session"], Value::Null);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(text.contains(&format!("已連結到紀錄 #{own}")), "{text}");
    for name in ["LogOwnMain", "login-puuid-log-own", "LogEnrollNick", "LogEnroll#TW2"] {
        assert!(!text.contains(name), "{name} in the log: {text}");
    }
}

// ---- 備份輪替（DUR-1、FRESH-3、DUR-4）----

#[tokio::test]
async fn after_the_clock_is_corrected_backwards_todays_backup_still_exists() {
    let h = h();
    let id = h.create(json!({ "nickname": "主號", "notes": "v0" })).await;
    // 時鐘錯跑到快一年後，期間有 3 天各改過一次資料
    for d in 0..3 {
        h.set_clock(T0 + 300 * DAY + d * DAY);
        h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "notes": format!("future-{d}") }))).await;
    }
    let real = T0 + DAY;
    h.set_clock(real);
    h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "notes": "after-correction" }))).await;
    let today = format!("daily-{}.db", local_date(real));
    assert!(h.backup_files().contains(&today), "{:?}", h.backup_files());
    // 之後真實的日子一天天過去，未來日期的那幾份讓位：有 3 份真實日期的之後就刪掉，真實日期的照 14 天保留
    for d in 2..5 {
        h.set_clock(T0 + d * DAY);
        h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "notes": format!("day-{d}") }))).await;
    }
    let dailies: Vec<String> = h.backup_files().into_iter().filter(|f| f.starts_with("daily-")).collect();
    let want: Vec<String> = (1..5).map(|d| format!("daily-{}.db", local_date(T0 + d * DAY))).collect();
    assert_eq!(dailies, want);
}

#[tokio::test]
async fn after_the_clock_goes_back_a_restore_still_leaves_an_undo_snapshot() {
    let h = h();
    h.unlock().await;
    h.create(json!({ "nickname": "原本" })).await;
    for (i, name) in ["甲", "乙", "丙"].iter().enumerate() {
        h.ok("POST", "/api/import", Some(json!({ "text": format!("{name},acc{i},,,,") }))).await;
        h.clock.advance(1000);
    }
    h.clock.0.fetch_sub(5 * 60_000, std::sync::atomic::Ordering::SeqCst);
    let first = h.snap();
    h.ok("POST", &format!("/api/backups/{first}/restore"), None).await;
    let snaps: Vec<String> = h.backup_files().into_iter().filter(|f| f.starts_with("snap-")).collect();
    assert!(snaps.iter().any(|n| n.ends_with("-before-restore.db")), "{snaps:?}");
    // 匯入前與還原前的快照各自輪替（SPEC-2）
    assert_eq!(snaps.iter().filter(|n| n.ends_with("-before-import.db")).count(), 3, "{snaps:?}");
}

#[tokio::test]
async fn one_undeletable_daily_backup_does_not_stop_rotation_and_shows_up_in_status() {
    let h = h();
    let id = h.create(json!({ "nickname": "主號" })).await;
    let first = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    let held = h.hold(&first);
    for d in 1..=20 {
        h.set_clock(T0 + d * DAY);
        h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "notes": format!("day {d}") }))).await;
    }
    let dailies: Vec<String> = h.backup_files().into_iter().filter(|f| f.starts_with("daily-")).collect();
    assert_eq!(dailies.len(), 15, "days 7–20 (14 days counting today) plus the stuck one: {dailies:?}");
    let status = h.ok("GET", "/api/status", None).await;
    assert!(status["backup_error"].as_str().is_some_and(|m| m.contains(&first)), "{status}");
    drop(held);
    h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "notes": "after" }))).await;
    assert_eq!(h.ok("GET", "/api/status", None).await["backup_error"], Value::Null);
    assert!(!h.backup_files().contains(&first));
}

/// 第 11 版以前的備份（第 8–10 版的升級碼在 2026-12 拿掉）：預覽與還原都拒絕並說明要用舊版助手，
/// 不拍還原前快照，目前的資料不動
#[tokio::test]
async fn backups_older_than_v11_are_refused_and_leave_the_current_data_alone() {
    let h = h();
    h.unlock().await;
    let id = h.create(json!({ "nickname": "A", "login_name": "acc-a", "password": "pw-a" })).await;
    for (name, sql) in [
        ("snap-1000000000000-v10.db", "PRAGMA user_version = 10;"),
        ("snap-1000000000001-v8.db", "PRAGMA user_version = 8;"),
    ] {
        let old = h.keep_daily(name);
        rusqlite::Connection::open(h.backups_dir().join(&old)).unwrap().execute_batch(sql).unwrap();
        let (status, v) = h.call("GET", &format!("/api/backups/{old}/preview"), None).await;
        let e = v["error"].as_str().unwrap_or_default();
        assert!(
            !status.is_success() && e.contains(&old) && e.contains("舊版助手") && e.contains("第 11 版"),
            "{status} {v}"
        );
        assert!(!h.restore(&old).await.0.is_success());
    }
    assert!(!h.backup_files().iter().any(|f| f.contains("before-restore")), "a refused restore takes no snapshot");
    let a = h.account(&id).await;
    assert_eq!((a["lifecycle"].clone(), a["has_password"].clone()), (json!("Active"), json!(true)), "{a}");
}

/// 很舊的備份（v7）不升級：預覽與還原都拒絕並說明要用舊版助手，目前的資料不動
#[tokio::test]
async fn a_very_old_backup_is_refused_with_an_explanation_and_a_value_without_a_field_is_refused() {
    let h = h();
    h.unlock().await;
    let city = h.ok("POST", "/api/fields", Some(json!({ "name": "縣市" }))).await["id"].as_i64().unwrap();
    let key = city.to_string();
    let id = h.create(json!({ "nickname": "A", "custom_fields": { &key: "台北市" } })).await;
    let old = h.keep_daily("snap-1000000000000-v7.db");
    rusqlite::Connection::open(h.backups_dir().join(&old))
        .unwrap()
        .execute_batch(r#"DROP TABLE field_defs; UPDATE accounts SET custom_fields = '{"縣市":"新北市"}'; PRAGMA user_version = 7;"#)
        .unwrap();
    let (status, v) = h.call("GET", &format!("/api/backups/{old}/preview"), None).await;
    let e = v["error"].as_str().unwrap_or_default();
    assert!(
        !status.is_success() && e.contains(&old) && e.contains("第 7 版") && e.contains("舊版助手"),
        "{status} {v}"
    );
    assert!(!h.restore(&old).await.0.is_success());
    assert!(!h.backup_files().iter().any(|f| f.contains("before-restore")), "a refused restore takes no snapshot");
    assert_eq!(h.account(&id).await["custom_fields"], json!({ &key: "台北市" }));

    // 值指到不存在的欄位：助手做的備份不會這樣，被改過的不拿來預覽或還原
    let orphan = h.keep_daily("snap-1000000000001-orphan.db");
    rusqlite::Connection::open(h.backups_dir().join(&orphan))
        .unwrap()
        .execute_batch(r#"UPDATE accounts SET custom_fields = '{"999":"x"}';"#)
        .unwrap();
    let (status, v) = h.call("GET", &format!("/api/backups/{orphan}/preview"), None).await;
    // 跟其他被改過的備份一樣回 500（Internal），訊息說明原因
    assert!(!status.is_success() && v.to_string().contains("不存在的欄位"), "{status} {v}");
    assert!(!h.restore(&orphan).await.0.is_success());
    assert_eq!(h.account(&id).await["custom_fields"], json!({ &key: "台北市" }), "nothing changed");
}

#[tokio::test]
async fn daily_backups_are_kept_for_14_days_and_the_newest_three_survive_a_long_break() {
    let h = h();
    let id = h.create(json!({ "nickname": "主號" })).await;
    let dailies = |h: &H| h.backup_files().into_iter().filter(|f| f.starts_with("daily-")).collect::<Vec<_>>();
    for d in 1..=5 {
        h.set_clock(T0 + d * DAY);
        h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "notes": format!("day {d}") }))).await;
    }
    let mut before = dailies(&h);
    before.sort();
    assert_eq!(before.len(), 6, "no count limit inside 14 days: {before:?}");
    // 隔了好幾個月才再改：14 天前的照理都該刪，但最新 3 份（含剛寫的）一律留著，改錯了還有前兩份可以還原
    h.set_clock(T0 + 100 * DAY);
    h.ok("PATCH", &format!("/api/accounts/{id}"), Some(json!({ "notes": "after a break" }))).await;
    let left = dailies(&h);
    assert_eq!(left.len(), 3, "{left:?}");
    assert!(left.contains(&before[4]) && left.contains(&before[5]), "the two newest old ones stay: {left:?}");
}

// ---- 當機殘留的暫存檔（DUR-2）----

/// 寫到一半被結束的備份暫存檔與金鑰圈暫存檔，啟動時刪掉（備份暫存檔是完整的資料庫副本，又不在輪替裡）
#[tokio::test]
async fn crash_leftovers_are_removed_at_startup() {
    let h = h();
    h.unlock().await;
    h.create(json!({ "nickname": "有密碼的", "riot_id": "Give#TW2", "password": "pw" })).await;
    let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    let leftovers = [
        h.backups_dir().join("daily-2026-01-01.db.tmp"),
        h.backups_dir().join("snap-1793672078076-before-import.db.tmp-journal"),
        h.dir.path().join(format!("{}.tmp", lam::vault::KEYRING_FILE)),
    ];
    for f in &leftovers {
        std::fs::copy(h.backups_dir().join(&daily), f).unwrap();
    }
    let h = h.restart(|_| {}).unwrap();
    for f in &leftovers {
        assert!(!f.exists(), "{} survives a restart", f.display());
    }
    // 還原不再把備份複製一份到資料夾裡
    h.unlock().await;
    h.ok("POST", &format!("/api/backups/{daily}/restore"), None).await;
    let staged =
        std::fs::read_dir(h.dir.path()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().contains("staging"));
    assert!(!staged);
}

// ---- 啟動時的資料夾狀態（DUR-5、DUR-6、DUR-7）----

#[tokio::test]
async fn a_lost_database_does_not_silently_start_empty_and_overwrite_todays_backup() {
    for variant in ["deleted", "zero bytes", "an empty shell"] {
        let h = h();
        h.unlock().await;
        for n in ["主號", "副號", "小號"] {
            h.create(json!({ "nickname": n, "password": "pw" })).await;
        }
        let backups = h.backups_dir();
        let started = h.restart(|dir| {
            for f in ["accounts.db-wal", "accounts.db-shm"] {
                let _ = std::fs::remove_file(dir.join(f));
            }
            let db = dir.join("accounts.db");
            std::fs::remove_file(&db).unwrap();
            match variant {
                "deleted" => {}
                "zero bytes" => std::fs::write(&db, b"").unwrap(),
                // WAL 遺失、主檔只剩沒有帳號表的空殼
                _ => rusqlite::Connection::open(&db)
                    .unwrap()
                    .execute_batch("CREATE TABLE junk (a); DROP TABLE junk;")
                    .unwrap(),
            }
        });
        let refused = started.err().unwrap_or_else(|| panic!("{variant}: started as a new install"));
        let e = &refused.message;
        assert!(e.contains("daily-") && e.contains("accounts.db"), "{variant}: says how to restore: {e}");
        let best = std::fs::read_dir(&backups)
            .unwrap()
            .map(|e| lam::store::read_backup(&e.unwrap().path()).map(|r| r.len()).unwrap_or(0))
            .max()
            .unwrap();
        assert_eq!(best, 3, "{variant}");
    }
    // 真的全新的資料夾照常啟動
    let fresh = tempfile::tempdir().unwrap();
    assert!(App::new(deps(fresh.path(), Arc::default(), Arc::new(FakeClock(T0.into())))).is_ok());
}

#[tokio::test]
async fn a_fresh_database_sets_a_fuller_backup_of_today_aside_instead_of_overwriting_it() {
    // 金鑰與資料庫都不見、備份也不在原處（看起來是全新安裝），之後才把今天那份備份放回來：
    // 它不是這次執行寫的，第一次寫 daily 前先另存成 restart 快照，不會被新的資料庫蓋掉
    let h = h();
    for n in ["主號", "副號"] {
        h.create(json!({ "nickname": n })).await;
    }
    let name = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    let h = h
        .restart(|dir| {
            for f in ["accounts.db", "accounts.db-wal", "accounts.db-shm", lam::vault::KEYRING_FILE] {
                let _ = std::fs::remove_file(dir.join(f));
            }
            std::fs::rename(dir.join("backups"), dir.join("moved")).unwrap();
        })
        .unwrap();
    let daily = h.backups_dir().join(&name);
    std::fs::copy(h.dir.path().join("moved").join(&name), &daily).unwrap();
    h.create(json!({ "nickname": "新的" })).await;
    let aside = restart_snaps(&h);
    assert_eq!(aside.len(), 1, "{:?}", h.backup_files());
    assert_eq!(daily_ids(&h, &aside[0]).len(), 2, "the fuller backup of today is kept");
    assert_eq!(lam::store::read_backup(&daily).unwrap().len(), 1, "today's daily follows the database");
    assert_eq!(h.ok("GET", "/api/status", None).await["backup_error"], Value::Null);
}

#[tokio::test]
async fn a_plain_restart_does_not_set_aside_a_daily_that_matches_the_database() {
    // 正常重開（部署換版）：前一次執行寫的今天的 daily 跟資料庫一樣，不是誰唯一的副本，
    // 不另存成 restart 快照，照常覆寫
    let mut h = h();
    h.create(json!({ "nickname": "主號" })).await;
    for _ in 0..3 {
        h = h.restart(|_| {}).unwrap();
        h.create(json!({ "nickname": "又一筆" })).await;
    }
    assert!(restart_snaps(&h).is_empty(), "{:?}", h.backup_files());
    let daily = h.backups_dir().join(h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap());
    assert_eq!(lam::store::read_backup(&daily).unwrap().len(), 4, "today's daily follows the database");

    // 資料庫跟 daily 不一樣（當機回捲：daily 有、資料庫沒有的變更）照樣另存
    let h = h
        .restart(|dir| {
            let c = rusqlite::Connection::open(dir.join("accounts.db")).unwrap();
            c.execute("DELETE FROM accounts WHERE nickname = '主號'", []).unwrap();
        })
        .unwrap();
    h.create(json!({ "nickname": "回捲後" })).await;
    let aside = restart_snaps(&h);
    assert_eq!(aside.len(), 1, "{:?}", h.backup_files());
    assert_eq!(daily_ids(&h, &aside[0]).len(), 4, "the rolled-back rows are kept");

    // 只有欄位 id 的高水位（sqlite_sequence）回捲也算不一樣：那份 daily 是較高序號唯一的副本，還原時靠它不重用欄位 id
    let f = h.ok("POST", "/api/fields", Some(json!({ "name": "暫時" }))).await;
    h.ok("DELETE", &format!("/api/fields/{}", f["id"]), None).await;
    let h = h
        .restart(|dir| {
            let c = rusqlite::Connection::open(dir.join("accounts.db")).unwrap();
            c.execute("UPDATE sqlite_sequence SET seq = seq - 1 WHERE name = 'field_defs'", []).unwrap();
        })
        .unwrap();
    h.create(json!({ "nickname": "序號回捲後" })).await;
    assert_eq!(restart_snaps(&h).len(), 2, "{:?}", h.backup_files());
}

#[tokio::test]
async fn a_periodic_checkpoint_keeps_the_main_database_file_up_to_date() {
    let h = h();
    h.create(json!({ "nickname": "主號", "notes": "checkpoint-marker" })).await;
    h.app.tick();
    let copy = tempfile::tempdir().unwrap();
    std::fs::copy(h.dir.path().join("accounts.db"), copy.path().join("accounts.db")).unwrap();
    let rows = lam::store::read_backup(&copy.path().join("accounts.db")).unwrap();
    assert_eq!(rows.len(), 1, "the main file alone (without the WAL) has the account");
}

/// 把資料夾裡的金鑰圈換成別次安裝的（同一個 Windows 使用者打得開，但裡面沒有這個資料庫的金鑰）
fn other_keyring(dir: &std::path::Path) {
    let other = tempfile::tempdir().unwrap();
    lam::vault::Keys::load(other.path(), Arc::new(FakeKeystore)).unwrap().ensure_ring().unwrap();
    std::fs::copy(other.path().join(lam::vault::KEYRING_FILE), dir.join(lam::vault::KEYRING_FILE)).unwrap();
}

fn forget_keyring_id(dir: &std::path::Path) {
    sql(&dir.join("accounts.db"), "DELETE FROM meta WHERE key = 'keyring_id'");
}

#[tokio::test]
async fn a_keyring_that_does_not_belong_to_the_database_is_refused_at_startup() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "有密碼", "login_name": "acc", "password": "pw-old-key" })).await;
    let saved = std::fs::read(h.dir.path().join(lam::vault::KEYRING_FILE)).unwrap();
    let refused = h.restart(other_keyring).err().expect("refuses a keyring that is not this database's");
    assert!(refused.message.contains("keyring.dpapi") && refused.message.contains("取代"), "{}", refused.message);
    // 換回原本的金鑰圈就好了，什麼都沒被清掉
    let dir = refused._dir;
    std::fs::write(dir.path().join(lam::vault::KEYRING_FILE), &saved).unwrap();
    let app = App::new(deps(dir.path(), Arc::default(), Arc::new(FakeClock(T0.into())))).expect("starts again");
    app.unlock().unwrap();
    app.copy(&a, "password").expect("the password still opens");
}

/// 把資料庫的版本號改回第 10 版（拒絕只看版本號）
fn as_v10(dir: &std::path::Path) {
    rusqlite::Connection::open(dir.join("accounts.db")).unwrap().execute_batch("PRAGMA user_version = 10;").unwrap();
}

/// 第 10 版的資料庫（第 8–10 版的升級碼在 2026-12 拿掉）：拒絕啟動、說明要用舊版助手，檔案一個字都不動
#[tokio::test]
async fn a_v10_database_is_refused_at_startup_and_left_untouched() {
    let h = h();
    h.unlock().await;
    h.create(json!({ "nickname": "有密碼", "login_name": "acc", "password": "pw-v10" })).await;
    let refused = h.restart(as_v10).err().expect("refused");
    assert!(refused.message.contains("舊版助手") && refused.message.contains("第 11 版"), "{}", refused.message);
    let conn = rusqlite::Connection::open(refused._dir.path().join("accounts.db")).unwrap();
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    let rows: i64 =
        conn.query_row("SELECT COUNT(*) FROM accounts WHERE password_enc IS NOT NULL", [], |r| r.get(0)).unwrap();
    assert_eq!((version, rows), (10, 1), "the file is as it was");
}

/// 資料庫沒記金鑰圈的編號（升級中途當機之類）：有任何一份密文解得開才收下這個金鑰圈，全部解不開就拒絕
#[tokio::test]
async fn a_database_without_a_recorded_keyring_id_is_checked_against_its_secrets() {
    let h = h();
    h.unlock().await;
    h.create(json!({ "nickname": "有密碼", "login_name": "acc", "password": "pw" })).await;
    let h = h.restart(forget_keyring_id).expect("the secret opens with this keyring");
    assert!(meta_of(&h.dir.path().join("accounts.db"), "keyring_id").is_some(), "recorded again");
    let e = h
        .restart(|dir| {
            forget_keyring_id(dir);
            other_keyring(dir);
        })
        .err()
        .expect("refused")
        .message;
    assert!(e.contains("keyring.dpapi"), "{e}");
}

#[tokio::test]
async fn a_read_only_launcher_secret_does_not_stop_the_assistant_from_starting() {
    let h = h();
    h.create(json!({ "nickname": "主號" })).await;
    let h = h
        .restart(|dir| {
            let secret = dir.join("launcher.secret");
            let mut p = std::fs::metadata(&secret).unwrap().permissions();
            p.set_readonly(true);
            std::fs::set_permissions(&secret, p).unwrap();
        })
        .expect("starts");
    let on_disk = std::fs::read_to_string(h.dir.path().join("launcher.secret")).unwrap();
    assert_eq!(on_disk, h.app.launcher_secret(), "the shortcut gets this run's secret");
}

#[tokio::test]
async fn a_misplaced_folder_or_file_gives_a_clear_startup_error() {
    let secret_is_a_folder: fn(&std::path::Path) = |d| {
        std::fs::remove_file(d.join("launcher.secret")).unwrap();
        std::fs::create_dir(d.join("launcher.secret")).unwrap();
        std::fs::write(d.join("launcher.secret").join("x"), b"x").unwrap();
    };
    let backups_is_a_file: fn(&std::path::Path) = |d| {
        std::fs::remove_dir_all(d.join("backups")).unwrap();
        std::fs::write(d.join("backups"), b"x").unwrap();
    };
    for (what, make) in [("launcher.secret", secret_is_a_folder), ("backups", backups_is_a_file)] {
        let h = h();
        h.create(json!({ "nickname": "主號" })).await;
        let e = h.restart(make).err().expect("refused").message;
        assert!(e.contains(what) && e.contains("資料夾"), "{what}: {e}");
    }
}

// ==== 第 4 輪 ====

// ---- 金鑰檢查只在有密文時擋啟動（BYP4-1、BYP4-2）----

#[tokio::test]
async fn a_lost_key_with_no_secrets_to_protect_does_not_lock_the_user_out() {
    let h = h();
    let id = h.create(json!({ "nickname": "主號", "riot_id": "Main#TW2", "notes": "重要筆記" })).await;
    // 金鑰圈不見：建新的照常啟動（沒有任何密文會解不開）
    let h = h
        .restart(|dir| std::fs::remove_file(dir.join(lam::vault::KEYRING_FILE)).unwrap())
        .expect("starts with a new keyring");
    // 換成別次安裝的金鑰圈：一樣照常啟動
    let h = h.restart(other_keyring).expect("starts with whatever keyring is there");
    assert_eq!(h.account(&id).await["notes"], "重要筆記");
    // 編號換成目前這個：之後存的密碼重開照樣解得開
    h.unlock().await;
    let pw = h.create(json!({ "nickname": "新號", "login_name": "acc", "password": "pw-new" })).await;
    let h = h.restart(|_| {}).expect("restarts");
    h.unlock().await;
    h.ok("POST", &format!("/api/accounts/{pw}/copy"), Some(json!({ "field": "password" }))).await;
    // 有密文之後換成別次安裝的金鑰圈就擋
    assert!(h.restart(other_keyring).is_err());
}

#[tokio::test]
async fn a_database_without_a_keyring_id_starts_when_any_of_its_secrets_opens_with_the_keyring() {
    let h = h();
    h.unlock().await;
    for i in 0..6 {
        h.create(json!({ "nickname": format!("號{i}"), "login_name": format!("acc{i}"), "password": "pw" })).await;
    }
    let damage = |n: i64| {
        move |dir: &std::path::Path| {
            let c = rusqlite::Connection::open(dir.join("accounts.db")).unwrap();
            c.execute("DELETE FROM meta WHERE key = 'keyring_id'", []).unwrap();
            c.execute(
                "UPDATE accounts SET password_enc = randomblob(40)
                 WHERE rowid IN (SELECT rowid FROM accounts ORDER BY rowid LIMIT ?1)",
                [n],
            )
            .unwrap();
        }
    };
    // 前 5 份壞了、第 6 份解得開：金鑰是對的
    let h = h.restart(damage(5)).expect("one secret opens, so the key is the right one");
    // 全部解不開才拒絕，而且說得出下一步怎麼做
    let e = h.restart(damage(6)).err().expect("refused").message;
    assert!(
        e.contains("keyring.dpapi") && e.contains("daily-") && e.contains("前一份") && e.contains("port.txt"),
        "{e}"
    );
}

#[tokio::test]
async fn the_lost_database_message_says_to_try_an_older_backup_and_keep_the_port_file() {
    let h = h();
    h.create(json!({ "nickname": "主號" })).await;
    let e = h
        .restart(|dir| {
            for f in ["accounts.db", "accounts.db-wal", "accounts.db-shm"] {
                let _ = std::fs::remove_file(dir.join(f));
            }
        })
        .err()
        .expect("refused")
        .message;
    assert!(e.contains("前一份") && e.contains("port.txt"), "{e}");
}

// ---- 還原別次安裝的備份（BYP4-3；每份憑證一把金鑰之後改成當作沒有憑證）----

/// 別台電腦或別次安裝的備份：金鑰都不在這個金鑰圈裡，帳號回來、密碼不回來（預覽看得出來）；
/// 之後新存的密碼配新的金鑰，跟它們不會混在一起，重開後照樣解得開
#[tokio::test]
async fn restoring_a_backup_from_another_installation_brings_the_accounts_back_without_their_credentials() {
    let old_pc = h();
    old_pc.unlock().await;
    let old = old_pc.create(json!({ "nickname": "舊電腦的號", "login_name": "old", "password": "pw-old" })).await;
    let daily = old_pc.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();

    let h = h();
    h.unlock().await;
    h.create(json!({ "nickname": "新電腦的號", "login_name": "new", "password": "pw-new" })).await;
    let name = "daily-2026-01-01.db";
    std::fs::copy(old_pc.backups_dir().join(&daily), h.backups_dir().join(name)).unwrap();
    let p = h.ok("GET", &format!("/api/backups/{name}/preview"), None).await;
    assert_eq!(p["damaged"], json!([]), "not damage: the keys were never here");
    h.ok("POST", &format!("/api/backups/{name}/restore"), None).await;
    assert_eq!(h.account(&old).await["has_password"], false);
    h.ok("PUT", &format!("/api/accounts/{old}/password"), Some(json!({ "password": "pw-again" }))).await;
    let h = h.restart(|_| {}).unwrap();
    h.unlock().await;
    h.ok("POST", &format!("/api/accounts/{old}/copy"), Some(json!({ "field": "password" }))).await;
}

// ---- 搬走的登入與永久刪除（JRN-2、JRN-4）----

/// 把目前登入連結到 `id`，畫面問什麼都同意
async fn link_confirming(h: &H, id: &str) {
    let mut confirmed = serde_json::Map::new();
    for _ in 0..3 {
        let (s, v) = h.call("POST", "/api/link", Some(json!({ "account_id": id, "confirmed": confirmed }))).await;
        if s == StatusCode::OK {
            return;
        }
        assert!(v["confirm"].is_object(), "{v}");
        confirmed.insert(v["confirm"]["kind"].as_str().unwrap().to_string(), v["confirm"]["token"].clone());
    }
    panic!("link kept asking");
}

#[tokio::test]
async fn a_login_moved_to_another_record_and_then_deleted_does_not_come_back_under_the_old_record() {
    let h = h();
    h.unlock().await;
    let r = h.create(json!({ "nickname": "R", "riot_id": "N0#TW2" })).await;
    h.riot.register(b"b0-0", identity("p0", "N0#TW2"));
    h.riot.sign_in_with(b"b0-0");
    h.ok("POST", "/api/link", Some(json!({ "account_id": r }))).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await;
    let snap = h.snap();
    let a = h.create(json!({ "nickname": "A", "riot_id": "A#TW2" })).await;
    link_confirming(&h, &a).await;
    assert_eq!(h.account(&a).await["session"], "Linked");
    // 兩份各驗一次：資料夾裡的那份，以及刪除時不在資料夾裡、之後放回來的副本（金鑰屬於 p0 這個帳號，刪 A 時刪了）
    let outside = h.stash(&snap);
    h.delete_for_good(&a).await;
    for layer in ["left in place", "put back from outside"] {
        if layer == "put back from outside" {
            h.put_back(&outside, &snap);
        }
        h.ok("POST", &format!("/api/backups/{snap}/restore"), None).await;
        assert_eq!(
            h.account(&r).await["session"],
            Value::Null,
            "{layer}: the deleted account's login came back under R"
        );
    }
}

#[tokio::test]
async fn a_deleted_accounts_login_does_not_come_back_under_any_record() {
    let h = h();
    h.unlock().await;
    h.riot.register(b"b0-0", identity("p0", "N0#TW2"));
    // R 保存了 p0 的登入，匯入前快照 S 裡有它
    let r = h.create(json!({ "nickname": "R", "login_name": "r-login" })).await;
    let before_link = h.keep_daily("snap-1789999999000-before-import.db");
    h.riot.sign_in_with(b"b0-0");
    h.ok("POST", "/api/link", Some(json!({ "account_id": r }))).await;
    h.clock.advance(1000);
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await;
    let s = h.backup_files().into_iter().filter(|f| f.ends_with("-before-import.db")).max().unwrap();
    // 還原到連結前（R 的登入沒經過銷毀就消失了），再把 p0 連到 A，A 被永久刪除
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{before_link}/restore"), None).await;
    let a = h.create(json!({ "nickname": "A" })).await;
    h.ok("POST", "/api/link", Some(json!({ "account_id": a }))).await;
    let outside = h.stash(&s);
    h.delete_for_good(&a).await;
    for layer in ["left in place", "put back from outside"] {
        if layer == "put back from outside" {
            h.put_back(&outside, &s);
        }
        h.ok("POST", &format!("/api/backups/{s}/restore"), None).await;
        assert_eq!(h.account(&r).await["session"], Value::Null, "{layer}: p0's login came back under R");
    }
}

#[tokio::test]
async fn moving_a_login_by_link_moves_its_riot_id_too() {
    let h = h();
    h.unlock().await;
    let r = h.create(json!({ "nickname": "R", "riot_id": "N0#TW2" })).await;
    h.riot.register(b"b0-0", identity("p0", "N0#TW2"));
    h.riot.sign_in_with(b"b0-0");
    h.ok("POST", "/api/link", Some(json!({ "account_id": r }))).await;
    let a = h.create(json!({ "nickname": "A", "riot_id": "A#TW2" })).await;
    link_confirming(&h, &a).await;
    assert_eq!(h.account(&a).await["riot_id"], "N0#TW2");
    let old = h.account(&r).await;
    assert_eq!((&old["riot_id"], &old["login_name"], &old["session"]), (&Value::Null, &Value::Null, &Value::Null));
}

// ---- 輪替刪不掉的舊快照（JRN-3）----

#[tokio::test]
async fn an_old_snapshot_that_cannot_be_deleted_does_not_break_import() {
    let h = h();
    h.unlock().await;
    for (i, line) in ["甲,acc1,,,,", "乙,acc2,,,,", "丙,acc3,,,,"].iter().enumerate() {
        h.clock.advance(1000 + i as i64);
        h.ok("POST", "/api/import", Some(json!({ "text": line }))).await;
    }
    let oldest = h.snap();
    let held = h.hold(&oldest);
    h.clock.advance(1000);
    h.ok("POST", "/api/import", Some(json!({ "text": "丁,acc4,,,," }))).await;
    let e = h.ok("GET", "/api/status", None).await["backup_error"].clone();
    assert!(e.as_str().is_some_and(|e| e.contains(&oldest)), "{e}");
    drop(held);
}

// ---- 規格核對（SPEC-2、SPEC-3、SPEC-4、SPEC-6）----

#[tokio::test]
async fn restores_do_not_push_out_the_before_import_snapshot() {
    let h = h();
    h.unlock().await;
    h.create(json!({ "nickname": "原有" })).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "新號,new1,,New#TW2,TW2," }))).await;
    for _ in 0..4 {
        h.clock.advance(1_000);
        let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
        h.ok("POST", &format!("/api/backups/{daily}/restore"), None).await;
    }
    let files = h.backup_files();
    assert_eq!(files.iter().filter(|f| f.ends_with("-before-import.db")).count(), 1, "{files:?}");
    assert_eq!(files.iter().filter(|f| f.ends_with("-before-restore.db")).count(), 3, "{files:?}");
}

/// 已經登入這筆：LoL 開著（任何階段，含對局中、Clash 報到中、讀不到 phase）就沒有事要做，說「LoL 已經開著」、
/// 不說成「不能切換帳號」，也不動客戶端；LoL 沒開時（其他 Riot 遊戲在跑也一樣）照常只開 LoL
#[tokio::test]
async fn opening_lol_on_the_signed_in_account_is_not_refused_as_a_switch() {
    use lam::platform::LeagueState;
    let open = [
        LeagueState::Phase("InProgress".into()),
        LeagueState::Phase("CheckedIntoTournament".into()),
        LeagueState::Phase("Lobby".into()),
        LeagueState::Unknown("剛啟動".into()),
    ];
    for league in open {
        let h = h();
        h.unlock().await;
        let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
        {
            let mut s = h.riot.s();
            s.league = league.clone();
            s.calls.clear();
        }
        let (status, v) = h.call("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{league:?}: {v}");
        let msg = v["error"].as_str().unwrap();
        assert!(msg.contains("LoL 已經開著") && !msg.contains("不能切換"), "{league:?}: {v}");
        assert!(h.riot.calls().is_empty(), "{league:?}: the client is not touched");
        assert!(h.app.job().is_none(), "{league:?}: no job was started");
    }
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    {
        let mut s = h.riot.s();
        s.other_game = Some("VALORANT".into());
        s.calls.clear();
    }
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.riot.calls(), ["open"], "LoL closed: it is opened, the client is not touched");
}

#[tokio::test]
async fn a_clash_block_reason_is_shown_in_chinese() {
    use lam::platform::LeagueState;
    let h = h();
    h.unlock().await;
    h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().league = LeagueState::Phase("CheckedIntoTournament".into());
    let job = h.switch(&b).await;
    assert_eq!(job["stage"], "Blocked");
    assert_eq!(job["message"], "Clash 報到中，現在不能切換帳號");
}

#[tokio::test]
async fn tab_separated_rows_keep_quote_characters_and_broken_csv_quotes_are_errors() {
    let h = h();
    h.unlock().await;
    let text = "Q1\tlq1\t\"ab\"cd\tQ1#TW2\tTW2\t\nQ2\tlq2\t\"open\tQ2#TW2\tTW2\t備註\n\
                Q3,lq3,\"open,Q3#TW2,TW2,\nQ4,lq4,\"a,b\",Q4#TW2,TW2,x,y";
    let rows = h.ok("POST", "/api/import/preview", Some(json!({ "text": text }))).await;
    let rows = rows.as_array().unwrap();
    assert_eq!((rows[1]["riot_id"].as_str(), rows[1]["notes"].as_str()), (Some("Q2#TW2"), Some("備註")), "{}", rows[1]);
    assert_eq!(rows[2]["status"], "error", "an unclosed CSV quote is not imported: {}", rows[2]);
    assert!(rows[2]["message"].as_str().unwrap().contains("引號"), "{}", rows[2]);
    // 欄位比 6 欄多：預覽看得出來（併進備註）
    assert_eq!((rows[3]["status"].as_str(), rows[3]["columns"].as_u64()), (Some("new"), Some(7)), "{}", rows[3]);
    assert!(rows[3]["message"].as_str().is_some_and(|m| m.contains("7 欄")), "{}", rows[3]);
    assert_eq!(h.ok("POST", "/api/import", Some(json!({ "text": text }))).await["imported"], 3);
    let keys = h.keys();
    let conn = rusqlite::Connection::open(h.dir.path().join("accounts.db")).unwrap();
    let pw = |login: &str| {
        let (data, key): (Vec<u8>, Option<String>) = conn
            .query_row("SELECT password_enc, password_key FROM accounts WHERE login_name = ?1", [login], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        keys.open_string(&lam::vault::Sealed { key, data }).unwrap()
    };
    assert_eq!(pw("lq1"), "\"ab\"cd");
    assert_eq!(pw("lq2"), "\"open");
    assert_eq!(pw("lq4"), "a,b", "CSV quoting still works in comma mode");
}

// ==== 第 5 輪 ====

// ---- 用還原復原一次連結：搬走不是銷毀（QA5-1）----

#[tokio::test]
async fn undoing_a_link_by_restoring_an_earlier_backup_brings_the_login_back_to_the_original_record() {
    let h = h();
    h.unlock().await;
    let r = h.create(json!({ "nickname": "R", "riot_id": "N0#TW2" })).await;
    h.riot.register(b"b0", identity("p0", "N0#TW2"));
    h.riot.sign_in_with(b"b0");
    h.ok("POST", "/api/link", Some(json!({ "account_id": r }))).await;
    let before = h.keep_daily("snap-1789999990000-before-import.db");
    let a = h.create(json!({ "nickname": "A" })).await;
    link_confirming(&h, &a).await;
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{before}/restore"), None).await;
    let rr = h.account(&r).await;
    assert_eq!((rr["riot_id"].as_str(), rr["session"].as_str()), (Some("N0#TW2"), Some("Linked")), "{rr}");
}

#[tokio::test]
async fn a_login_moved_across_three_records_restores_to_whoever_held_it_in_that_backup() {
    let h = h();
    h.unlock().await;
    let r = h.create(json!({ "nickname": "R", "riot_id": "N0#TW2" })).await;
    h.riot.register(b"b0", identity("p0", "N0#TW2"));
    h.riot.sign_in_with(b"b0");
    h.ok("POST", "/api/link", Some(json!({ "account_id": r }))).await;
    let a = h.create(json!({ "nickname": "A" })).await;
    link_confirming(&h, &a).await;
    let a_holds = h.keep_daily("snap-1789999991000-before-import.db");
    let b = h.create(json!({ "nickname": "B" })).await;
    link_confirming(&h, &b).await;
    assert_eq!(h.account(&b).await["session"], "Linked");
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{a_holds}/restore"), None).await;
    assert_eq!(h.account(&a).await["session"], "Linked", "A held p0 in that backup; nothing was destroyed");
    // 永久刪除 A 之後，再還原那份備份，p0 不會回到任何一筆（B 不在那份備份裡）：資料夾裡的那份、與刪除時不在資料夾裡、放回來的都一樣
    let outside = h.stash(&a_holds);
    h.delete_for_good(&a).await;
    for layer in ["left in place", "put back from outside"] {
        if layer == "put back from outside" {
            h.put_back(&outside, &a_holds);
        }
        h.ok("POST", &format!("/api/backups/{a_holds}/restore"), None).await;
        for id in [&r, &a] {
            assert_eq!(h.account(id).await["session"], Value::Null, "{layer}");
        }
    }
}

// ---- 解不開的密文：有任一份解得開就是資料損毀，不是別把金鑰（QA5-2、QA5-3）----

fn corrupt_password(path: &std::path::Path, login: &str) {
    let c = rusqlite::Connection::open(path).unwrap();
    c.busy_timeout(Duration::from_secs(5)).unwrap();
    c.execute("UPDATE accounts SET password_enc = randomblob(40) WHERE login_name = ?1", [login]).unwrap();
    c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
}

#[tokio::test]
async fn a_backup_with_one_damaged_secret_restores_it_as_missing_and_lists_it_in_the_preview() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "甲", "login_name": "acc1", "password": "pw1" })).await;
    let b = h.create(json!({ "nickname": "乙", "login_name": "acc2", "password": "pw2" })).await;
    let name = h.keep_daily("snap-1789999994000-before-import.db");
    corrupt_password(&h.backups_dir().join(&name), "acc1");
    let (s, p) = h.call("GET", &format!("/api/backups/{name}/preview"), None).await;
    assert_eq!(s, StatusCode::OK, "partial damage is not a key mismatch: {p}");
    assert_eq!(p["damaged"], json!(["甲"]), "{p}");
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{name}/restore"), None).await;
    assert_eq!(h.account(&a).await["has_password"], false, "the damaged password is restored as missing");
    h.ok("POST", &format!("/api/accounts/{b}/copy"), Some(json!({ "field": "password" }))).await;
    // 全部壞了也照樣是資料損毀（金鑰都在），預覽列出每一筆、照常還原
    corrupt_password(&h.backups_dir().join(&name), "acc2");
    let p = h.ok("GET", &format!("/api/backups/{name}/preview"), None).await;
    assert_eq!(p["damaged"], json!(["甲", "乙"]), "{p}");
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{name}/restore"), None).await;
}

#[tokio::test]
async fn a_damaged_secret_in_the_database_is_shown_at_startup_and_later_backups_still_restore() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "甲", "login_name": "acc1", "password": "pw1" })).await;
    h.create(json!({ "nickname": "乙", "login_name": "acc2", "password": "pw2" })).await;
    let h = h.restart(|dir| corrupt_password(&dir.join("accounts.db"), "acc1")).expect("starts: acc2 still opens");
    assert_eq!(h.ok("GET", "/api/status", None).await["damaged_secrets"], json!(["甲"]));
    h.unlock().await;
    h.clock.advance(1000);
    h.create(json!({ "nickname": "丙" })).await;
    let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    let p = h.ok("GET", &format!("/api/backups/{daily}/preview"), None).await;
    assert_eq!(p["damaged"], json!(["甲"]), "{p}");
    let (s, v) = h.restore(&daily).await;
    assert_eq!(s, StatusCode::OK, "today's own backup restores: {v}");
    assert_eq!(h.account(&a).await["has_password"], false);
    assert_eq!(h.ok("GET", "/api/status", None).await["damaged_secrets"], json!([]));
    // 剛建的還原前快照（帶著壞掉的那份）也能拿來復原
    let undo = h.backup_files().into_iter().find(|f| f.ends_with("-before-restore.db")).unwrap();
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{undo}/restore"), None).await;
}

// ---- 匯入格式（QA5-4、QA5-5）----

async fn import_preview(h: &H, text: &str) -> Vec<Value> {
    h.ok("POST", "/api/import/preview", Some(json!({ "text": text }))).await.as_array().unwrap().clone()
}

#[tokio::test]
async fn a_csv_row_with_a_tab_inside_a_quoted_cell_is_split_on_commas() {
    let h = h();
    let rows = import_preview(&h, "甲,acc1,pw-secret,Riot#TW2,TW2,\"備註\t有 Tab\"").await;
    let r = &rows[0];
    assert_eq!(
        (r["nickname"].as_str(), r["login_name"].as_str(), &r["has_password"], r["notes"].as_str()),
        (Some("甲"), Some("acc1"), &json!(true), Some("備註\t有 Tab")),
        "{r}"
    );
    // 真的 Tab 分隔、格子裡有逗號的照舊
    let rows = import_preview(&h, "庚\tacc7\t\tG#TW2\tTW2\t備註,有逗號").await;
    assert_eq!((rows[0]["login_name"].as_str(), rows[0]["notes"].as_str()), (Some("acc7"), Some("備註,有逗號")));
}

#[tokio::test]
async fn a_header_row_is_skipped_even_after_a_bom_and_shown_as_skipped() {
    let h = h();
    for text in ["\u{feff}暱稱,登入帳號,密碼,Riot ID,區服,備註\n乙,acc2,,,,", "暱稱\t登入帳號\t密碼\n乙\tacc2\t"]
    {
        let rows = import_preview(&h, text).await;
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(
            (rows[0]["status"].as_str(), &rows[0]["has_password"]),
            (Some("header"), &json!(false)),
            "{}",
            rows[0]
        );
        assert_eq!(
            (rows[1]["status"].as_str(), rows[1]["nickname"].as_str()),
            (Some("new"), Some("乙")),
            "{}",
            rows[1]
        );
    }
    h.unlock().await;
    let n = h.ok("POST", "/api/import", Some(json!({ "text": "\u{feff}暱稱,登入帳號,密碼\n乙,acc2,pw" }))).await;
    assert_eq!(n["imported"], 1);
    // 第一行不是標題時，BOM 也不留在暱稱裡
    let rows = import_preview(&h, "\u{feff}丙,acc3").await;
    assert_eq!(rows[0]["nickname"], "丙");
}

#[tokio::test]
async fn trailing_empty_columns_are_ignored() {
    let h = h();
    let rows = import_preview(&h, "戊,acc5,,E#TW2,TW2,,\n辛\tacc8\t\tH#TW2\tTW2\t\t\n壬,acc9,,,,n,,").await;
    for r in &rows {
        assert_eq!(&r["message"], &Value::Null, "{r}");
        assert!(r["columns"].as_u64().unwrap() <= 6, "{r}");
    }
    assert_eq!((rows[0]["notes"].as_str(), rows[2]["notes"].as_str()), (Some(""), Some("n")));
    // 真的多出有內容的欄位才提醒
    let rows = import_preview(&h, "癸,acc10,,,,n,x,").await;
    assert_eq!((rows[0]["columns"].as_u64(), rows[0]["notes"].as_str()), (Some(7), Some("n,x")), "{}", rows[0]);
    assert!(rows[0]["message"].as_str().is_some_and(|m| m.contains("7 欄")));
}

// ---- 搬走登入時，密碼跟著登入帳號走（QA5-6）----

#[tokio::test]
async fn moving_a_login_by_link_moves_its_password_with_the_login_name() {
    let h = h();
    h.unlock().await;
    let r = h
        .create(json!({ "nickname": "R", "riot_id": "N0#TW2", "login_name": "login-p0", "password": "pw-r", "notes": "R 的備註" }))
        .await;
    h.riot.register(b"b0", identity("p0", "N0#TW2"));
    h.riot.sign_in_with(b"b0");
    h.ok("POST", "/api/link", Some(json!({ "account_id": r }))).await;
    let a = h.create(json!({ "nickname": "A" })).await;
    link_confirming(&h, &a).await;
    let (ra, aa) = (h.account(&r).await, h.account(&a).await);
    assert_eq!((aa["login_name"].as_str(), &aa["has_password"]), (Some("login-p0"), &json!(true)), "{aa}");
    assert_eq!(
        (&ra["login_name"], &ra["has_password"], ra["notes"].as_str()),
        (&Value::Null, &json!(false), Some("R 的備註"))
    );
    h.ok("POST", &format!("/api/accounts/{a}/copy"), Some(json!({ "field": "password" }))).await;
    // 這筆已經有自己的密碼時不蓋掉，原本那筆的密碼留著
    let r2 =
        h.create(json!({ "nickname": "R2", "riot_id": "N1#TW2", "login_name": "login-p1", "password": "pw-r2" })).await;
    h.riot.register(b"b1", identity("p1", "N1#TW2"));
    h.riot.sign_in_with(b"b1");
    h.ok("POST", "/api/link", Some(json!({ "account_id": r2 }))).await;
    let a2 = h.create(json!({ "nickname": "A2", "password": "pw-a2" })).await;
    link_confirming(&h, &a2).await;
    assert_eq!(h.account(&r2).await["has_password"], true);
    assert_eq!(h.account(&a2).await["has_password"], true);
}

// ---- 只記了 Riot ID、沒保存登入的帳號（UI5-3）----

/// 客戶端登入的帳號在別筆只記了 Riot ID（沒保存登入，以 puuid 找不到）：連結到另一筆會讓兩筆 Riot ID 重複，
/// 確認了也連不成，所以先擋下，不先問 Riot ID 要不要換
#[tokio::test]
async fn a_link_that_would_duplicate_a_riot_id_is_refused_before_asking_about_the_riot_id() {
    let h = h();
    h.unlock().await;
    let _main = h.create(json!({ "nickname": "Main", "riot_id": "Main#TW2" })).await;
    h.riot.register(b"blob-main", identity("p-main", "Main#TW2"));
    h.riot.sign_in_with(b"blob-main");
    let n = h.create(json!({ "nickname": "新號", "riot_id": "Fresh#TW2" })).await;
    let (s, v) = h.call("POST", "/api/link", Some(json!({ "account_id": n }))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert!(v["confirm"].is_null(), "nothing the user could confirm would make this link work: {v}");
}

// ---- 升級（UPG-1、UPG-2、舊版留下的清除旗標）----

// ==== 第 6 輪 ====

fn sql(path: &std::path::Path, statement: &str) {
    let c = rusqlite::Connection::open(path).unwrap();
    c.busy_timeout(Duration::from_secs(5)).unwrap();
    c.execute_batch(statement).unwrap();
    c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
}

fn meta_of(path: &std::path::Path, key: &str) -> Option<String> {
    use rusqlite::OptionalExtension;
    let c = rusqlite::Connection::open(path).unwrap();
    c.busy_timeout(Duration::from_secs(5)).unwrap();
    c.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional().unwrap()
}

fn gold(lp: i32) -> lam::platform::RankedStats {
    lam::platform::RankedStats {
        solo: Ok(Some(lam::model::RankValue {
            tier: "GOLD".into(),
            division: Some("II".into()),
            lp,
            ..Default::default()
        })),
        flex: Ok(None),
    }
}

// ---- 同步途中切了帳號：讀到的是別人的資料（CDX-1）----

#[tokio::test]
async fn a_rank_or_status_read_that_lands_on_another_account_mid_switch_is_not_written_to_the_first() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "p-a", b"blob-a").await;
    let b = h.linked("Beta", "p-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    // 同步先問到 Riot Client 登入的是 A；讀 LoL 的途中另一個執行緒切到 B，LoL 回的是 B 的牌位與狀態
    let switch_to_b = |s: &mut lam::fakes::FakeRiotState| {
        s.signed_in = Some(identity("p-b", "Beta#TW2"));
        s.session_file = Some(b"blob-b".to_vec());
        s.ranked = Ok(gold(99));
        let mut st = lam::fakes::status();
        st.level = Ok(999);
        s.status = Ok(st);
    };
    h.riot.s().during_league_read = Some(Box::new(switch_to_b));
    let r = lam::rank::sync_current(&h.app, true);
    assert!(r.is_err(), "B's rank was accepted for A: {:?}", r.ok());
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().during_league_read = Some(Box::new(switch_to_b));
    let r = lam::status::sync_current(&h.app, true);
    assert!(r.is_err(), "B's status was accepted for A: {:?}", r.ok());
    let (aa, bb) = (h.account(&a).await, h.account(&b).await);
    assert_eq!(aa["rank_solo"]["lp"], Value::Null, "A got B's rank: {aa}");
    assert_eq!(aa["status"]["level"], Value::Null, "A got B's status: {aa}");
    assert_eq!(bb["rank_solo"]["lp"], Value::Null, "nothing was written anywhere: {bb}");
    // 沒有切帳時照常寫入
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().ranked = Ok(gold(42));
    h.riot.s().status = Ok(lam::fakes::status());
    h.ok("POST", "/api/sync", None).await;
    let aa = h.account(&a).await;
    assert_eq!((&aa["rank_solo"]["lp"], &aa["status"]["level"]), (&json!(42), &json!(120)), "{aa}");
}

// ---- 資料庫裡的快速登入壞了：切換時當作沒有保存，走登入畫面（QA6-1）----

#[tokio::test]
async fn switching_to_a_record_whose_saved_login_is_damaged_sets_up_the_quick_login_again() {
    let h = h();
    h.unlock().await;
    h.linked("Alpha", "p-a", b"blob-a").await;
    let b = h.linked("Beta", "p-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    let h = h
        .restart(|dir| {
            sql(
                &dir.join("accounts.db"),
                "UPDATE accounts SET session_blob_enc = randomblob(40) WHERE nickname = 'Beta'",
            )
        })
        .unwrap();
    assert_eq!(h.ok("GET", "/api/status", None).await["damaged_secrets"], json!(["Beta"]));
    h.unlock().await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b }))).await;
    h.wait_stage("AwaitingUser").await;
    let job = h.ok("GET", "/api/job", None).await;
    let msg = job["message"].as_str().unwrap();
    assert!(msg.contains("資料損毀") && !msg.contains("金鑰"), "{job}");
    assert_eq!(h.riot.s().session_file, None, "the client was given an empty login, not the damaged one");
    h.riot.user_logs_in(b"blob-b2", identity("p-b", "Beta#TW2"));
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.ok("GET", "/api/status", None).await["damaged_secrets"], json!([]));
    // 已登入這個帳號時按「開啟 LoL」（磁碟上的檔沒驗證過）：保存的壞掉了，也照樣換成磁碟上的檔（不會更糟）
    let h = h
        .restart(|dir| {
            sql(
                &dir.join("accounts.db"),
                "UPDATE accounts SET session_blob_enc = randomblob(40) WHERE nickname = 'Beta';
                 DELETE FROM meta WHERE key = 'login_verified_puuid';",
            )
        })
        .unwrap();
    h.unlock().await;
    let job = h.switch(&b).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.ok("GET", "/api/status", None).await["damaged_secrets"], json!([]));
}

// ---- 還原的「他鑰」判斷看備份自己的 key_check（QA6-2）----

#[tokio::test]
async fn when_every_secret_in_the_database_is_damaged_later_backups_still_restore() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "甲", "login_name": "acc1", "password": "pw1" })).await;
    let h = h
        .restart(|dir| {
            sql(&dir.join("accounts.db"), "UPDATE accounts SET password_enc = randomblob(40) WHERE nickname = '甲'")
        })
        .expect("starts: the key check opens");
    assert_eq!(h.ok("GET", "/api/status", None).await["damaged_secrets"], json!(["甲"]));
    h.unlock().await;
    h.clock.advance(1000);
    h.create(json!({ "nickname": "乙" })).await;
    let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    let p = h.ok("GET", &format!("/api/backups/{daily}/preview"), None).await;
    assert_eq!(p["damaged"], json!(["甲"]), "{p}");
    let (s, v) = h.restore(&daily).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(h.account(&a).await["has_password"], false);
    let undo = h.backup_files().into_iter().find(|f| f.ends_with("-before-restore.db")).unwrap();
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{undo}/restore"), None).await;
}

// ---- 匯入：引號沒收尾、標題列（QA6-3、QA6-6）----

#[tokio::test]
async fn an_unclosed_csv_quote_is_an_error_even_with_a_tab_inside_it() {
    let h = h();
    for text in
        ["甲,acc1,pw-secret,R#TW2,TW2,\"第一行\n第二行\"", "甲,acc1,pw-secret,R#TW2,TW2,\"第一行\t縮排\n第二行\""]
    {
        let rows = import_preview(&h, text).await;
        assert_eq!(rows[0]["status"], "error", "{}", rows[0]);
        assert!(!rows.iter().any(|r| r["nickname"].as_str().unwrap_or("").contains("pw-secret")), "{rows:?}");
    }
    // 引號開始之前就有 Tab：Tab 分隔的行（備註剛好寫了 `,"`），照 Tab 拆
    let rows = import_preview(&h, "乙\tacc2\tpw2\t\t\t引用,\"原文").await;
    assert_eq!(
        (rows[0]["status"].as_str(), rows[0]["login_name"].as_str(), rows[0]["notes"].as_str()),
        (Some("new"), Some("acc2"), Some("引用,\"原文")),
        "{}",
        rows[0]
    );
    // Tab 列密碼以引號開頭（不是格子開頭的引號）照舊
    let rows = import_preview(&h, "丙\tacc3\t\"pw3").await;
    assert_eq!((rows[0]["status"].as_str(), rows[0]["login_name"].as_str()), (Some("new"), Some("acc3")));
}

#[tokio::test]
async fn a_header_row_is_recognised_only_when_every_cell_is_a_column_name_in_chinese_or_english() {
    let h = h();
    // 第一格剛好叫「暱稱」的真帳號
    let rows = import_preview(&h, "暱稱,acc-real,pw-real,Real#TW2,TW2,真的帳號\n乙,acc2").await;
    assert_eq!(rows[0]["status"], "new", "{}", rows[0]);
    for header in [
        "nickname,login,password,riot id,region,notes",
        "Nickname\tLogin\tPassword",
        "暱稱,登入帳號,密碼,Riot ID,區服,備註",
        "名稱,帳號,密碼",
    ] {
        let rows = import_preview(&h, &format!("{header}\n乙,acc2,pw2")).await;
        assert_eq!((rows[0]["status"].as_str(), &rows[0]["has_password"]), (Some("header"), &json!(false)), "{header}");
        assert_eq!(rows[1]["status"], "new");
    }
    // 上面多一行表名：標題在第二行也認得
    let rows = import_preview(&h, "我的帳號清單\n暱稱,登入帳號,密碼\n甲,acc1,pw1").await;
    assert_eq!(rows.iter().map(|r| r["status"].as_str().unwrap()).collect::<Vec<_>>(), ["new", "header", "new"]);
    // 登入帳號剛好叫 password、只有一格是欄位名稱：都是帳號
    for text in ["甲,password,pw", "暱稱", "暱稱,acc1,pw1", "暱稱,acc1"] {
        let rows = import_preview(&h, text).await;
        assert_eq!(rows[0]["status"], "new", "{text}: {}", rows[0]);
    }
}

// ---- 閘門退回的合法情況（r6-GATE 的 g01、g02、g04、g07）----

/// 標題列的第 4 格以後用了清單以外的說法（「地區」）：還是標題列
#[tokio::test]
async fn a_header_with_a_common_column_name_outside_the_list_is_still_a_header() {
    let h = h();
    let rows = import_preview(&h, "暱稱,登入帳號,密碼,Riot ID,地區,備註\n主號,acc1,pw1,Main#TW2,TW2,\n").await;
    assert_eq!(rows[0]["status"], "header", "header imported as an account: {}", rows[0]);
    assert_eq!(rows[1]["status"], "new");
}

/// 試算表多一欄（Email）：資料列把第 7 欄併進備註，標題列照樣認得
#[tokio::test]
async fn a_header_with_an_extra_seventh_column_is_still_a_header() {
    let h = h();
    let rows =
        import_preview(&h, "暱稱,登入帳號,密碼,Riot ID,區服,備註,Email\n主號,acc1,pw1,Main#TW2,TW2,,a@example.test\n")
            .await;
    assert_eq!(rows[0]["status"], "header", "header imported as an account: {}", rows[0]);
    assert_eq!(rows[1]["status"], "new");
}

/// 從 Word／Google 文件表格貼上的 Tab 列，暱稱剛好以引號開頭（沒有收尾）：照原樣匯入（SPEC-6）
#[tokio::test]
async fn a_tab_row_whose_nickname_starts_with_a_quote_imports_verbatim() {
    let h = h();
    let rows = import_preview(&h, "\"Ace\tacc-a\tpw-a\n").await;
    assert_eq!(rows[0]["status"], "new", "{}", rows[0]);
    assert_eq!(rows[0]["nickname"], "\"Ace");
    assert_eq!(rows[0]["login_name"], "acc-a");
    assert_eq!(rows[0]["has_password"], true);
}

/// 永久刪除時今天的 daily 被別的程式開著（重寫與清除都失敗、排定重試），重開後第一個動作是一般編輯：
/// daily 裡還有被刪的那筆是因為它本來就要被重寫，不是資料庫遺失了變更。照常備份、不叫使用者去還原它
#[tokio::test]
async fn after_a_deletion_whose_rewrite_was_blocked_the_next_edit_after_restart_is_not_flagged_as_data_loss() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "login_name": "gone", "password": "pw-gone" })).await;
    let b = h.create(json!({ "login_name": "stay" })).await;
    h.ok("POST", &format!("/api/accounts/{a}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    let held = h.hold(&daily);
    h.ok("DELETE", &format!("/api/accounts/{a}"), None).await;
    assert!(backup_error(&h).await.as_str().is_some_and(|e| e.contains(&daily)), "the blocked rewrite is shown");
    drop(held);
    let h = h.restart(|_| {}).unwrap();
    h.ok("PATCH", &format!("/api/accounts/{b}"), Some(json!({ "notes": "edit after restart" }))).await;
    let st = h.ok("GET", "/api/status", None).await;
    assert_eq!(st["backup_error"], Value::Null, "{st}");
    assert_eq!(
        lam::store::read_backup(&h.backups_dir().join(&daily)).unwrap().len(),
        1,
        "the deleted account is gone from today's backup"
    );
    h.app.tick();
    assert_eq!(backup_error(&h).await, Value::Null);
}

// ---- 銷毀時連今天的 daily 都寫不成（QA6-4 的情境；B 之後沒有「整套清除」旗標）----

/// 今天的 daily 寫不成時照樣銷毀（daily 晚點再寫），其他備份裡那份解不開；之後重新設定、才建的快照重開後照樣解得開
#[tokio::test]
async fn a_destruction_whose_daily_cannot_be_written_still_destroys_and_leaves_later_snapshots_alone() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "甲", "login_name": "acc1", "password": "pw1" })).await;
    let old = h.keep_daily("snap-1789999990000-before-import.db");
    let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    std::fs::remove_file(h.backups_dir().join(&daily)).unwrap();
    let blocker = h.backups_dir().join(format!("{daily}.tmp"));
    std::fs::create_dir(&blocker).unwrap();
    h.ok("PUT", &format!("/api/accounts/{a}/password"), Some(json!({ "password": null }))).await;
    assert!(backup_error(&h).await.as_str().is_some_and(|e| e.contains(&daily)), "the daily failure is shown");
    assert!(!h.holds_credentials(&old), "the other backup no longer opens");
    h.clock.advance(1000);
    h.ok("PUT", &format!("/api/accounts/{a}/password"), Some(json!({ "password": "pw-new" }))).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "乙,acc2" }))).await;
    let snap = h.backup_files().into_iter().filter(|f| f.ends_with("-before-import.db")).max().unwrap();
    let h = h.restart(|_| {}).unwrap();
    std::fs::remove_dir(&blocker).unwrap();
    h.app.tick();
    assert!(h.holds_credentials(&snap), "the snapshot made after the destruction still opens");
}

// ---- 當機後資料庫少了最後的變更（JRN2-2）----

#[tokio::test]
async fn every_write_is_folded_into_the_main_file_so_a_lost_wal_loses_nothing() {
    let h = h();
    for i in 0..5 {
        h.create(json!({ "login_name": format!("acc{i}") })).await;
    }
    // 行程還開著時當機、WAL 不見：主檔已經有全部的資料
    let copy = tempfile::tempdir().unwrap();
    std::fs::copy(h.dir.path().join("accounts.db"), copy.path().join("accounts.db")).unwrap();
    assert_eq!(lam::store::read_backup(&copy.path().join("accounts.db")).unwrap().len(), 5);
    let wal = std::fs::metadata(h.dir.path().join("accounts.db-wal")).map_or(0, |m| m.len());
    assert_eq!(wal, 0, "nothing is left only in the WAL after a write");
}

/// 當機後資料庫回到較舊的樣子（WAL 壞掉後 SQLite 只認得前段）：重開後第一次寫入時，前一次執行寫的今天的 daily（比資料庫多）
/// 另存成 restart 快照，今天的 daily 接著照資料庫寫，這次執行之後的變更照常有備份。不主動提醒（方案 A 不做 A2）
#[tokio::test]
async fn a_database_that_lost_its_last_changes_sets_todays_fuller_daily_aside_as_a_restart_snapshot() {
    let (h, daily) = crash_rolled_back().await;
    assert_eq!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().len(), 1);
    h.create(json!({ "login_name": "after-restart" })).await;
    let aside = restart_snaps(&h);
    assert_eq!(aside.len(), 1, "{:?}", h.backup_files());
    assert!(["acc1", "acc2", "acc3"].iter().all(|l| has_login(&h, &aside[0], l)), "the pre-rollback daily was lost");
    assert_eq!(daily_ids(&h, &daily).len(), 2, "today's daily follows the database");
    h.create(json!({ "login_name": "after-2" })).await;
    assert_eq!(daily_ids(&h, &daily).len(), 3, "changes made in this run are backed up");
    assert_eq!(restart_snaps(&h), aside, "only the first write of this run sets the daily aside");
    assert_eq!(backup_error(&h).await, Value::Null);
    // 還原那份：遺失的帳號回來；之後照常更新，同一次執行裡不再另存
    h.unlock().await;
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{}/restore", aside[0]), None).await;
    assert_eq!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().len(), 4);
    h.create(json!({ "login_name": "acc-next" })).await;
    assert_eq!(daily_ids(&h, &daily).len(), 5);
    assert_eq!(restart_snaps(&h), aside);
    assert_eq!(backup_error(&h).await, Value::Null);
}

/// 合法情況：正常重開後的第一次寫入、重開後馬上還原一份較少的備份、重開後永久刪除，今天的備份都照常更新
#[tokio::test]
async fn todays_backup_keeps_following_the_database_after_a_normal_restart() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "login_name": "acc0" })).await;
    let smaller = h.keep_daily("snap-1789999990000-before-import.db");
    for i in 1..4 {
        h.create(json!({ "login_name": format!("acc{i}") })).await;
    }
    let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    let rows = |h: &H| lam::store::read_backup(&h.backups_dir().join(&daily)).unwrap().len();
    let h = h.restart(|_| {}).unwrap();
    h.create(json!({ "login_name": "acc4" })).await;
    assert_eq!(rows(&h), 5);
    // 重開後第一個動作就是還原較少的那份
    let h = h.restart(|_| {}).unwrap();
    h.unlock().await;
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{smaller}/restore"), None).await;
    assert_eq!(rows(&h), 1, "the restored content is today's backup now");
    assert_eq!(h.ok("GET", "/api/status", None).await["backup_error"], Value::Null);
    // 重開後永久刪除（銷毀路徑）
    let h = h.restart(|_| {}).unwrap();
    h.unlock().await;
    h.ok("POST", &format!("/api/accounts/{a}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    let h = h.restart(|_| {}).unwrap();
    h.unlock().await;
    h.ok("DELETE", &format!("/api/accounts/{a}"), None).await;
    assert_eq!(rows(&h), 0);
    h.create(json!({ "login_name": "acc5" })).await;
    assert_eq!(rows(&h), 1);
    assert_eq!(h.ok("GET", "/api/status", None).await["backup_error"], Value::Null);
}

/// CDX-1 的合法情況：切帳完成後的背景同步，把新帳號自己的牌位與狀態寫進新帳號
#[tokio::test]
async fn the_sync_after_a_completed_switch_writes_the_new_accounts_own_rank() {
    let h = h();
    h.unlock().await;
    h.linked("Alpha", "p-a", b"blob-a").await;
    let b = h.linked("Beta", "p-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().ranked = Ok(gold(77));
    let job = h.switch(&b).await;
    assert_eq!(job["stage"], "Done", "{job}");
    for _ in 0..400 {
        if h.account(&b).await["rank_solo"]["lp"] == 77 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("Beta's own rank was not synced after the switch");
}

// ---- 資料庫壞了（不是不見）的拒絕訊息（JRN2-4）----

#[tokio::test]
async fn a_malformed_database_refusal_explains_how_to_restore() {
    for damage in ["header", "truncate"] {
        let h = h();
        for i in 0..40 {
            h.create(json!({ "login_name": format!("acc{i}"), "notes": "n".repeat(300) })).await;
        }
        let r = h.restart(|dir| {
            let path = dir.join("accounts.db");
            let mut bytes = std::fs::read(&path).unwrap();
            match damage {
                "header" => bytes[..100].fill(0x5a),
                _ => bytes.truncate(bytes.len() / 2),
            }
            std::fs::write(&path, bytes).unwrap();
        });
        let message = r.err().map(|r| r.message).unwrap_or_default();
        assert!(message.contains("daily-") && message.contains("壞了"), "{damage}: {message}");
    }
}

// ==== 第 7 輪 ====

fn daily_ids(h: &H, daily: &str) -> Vec<String> {
    lam::store::read_backup(&h.backups_dir().join(daily)).unwrap().into_iter().map(|a| a.id).collect()
}

fn today_daily(h: &H) -> String {
    format!("daily-{}.db", local_date(h.clock.0.load(std::sync::atomic::Ordering::SeqCst)))
}

/// 資料庫回捲：換回 `older` 裡那份較舊的 accounts.db（WAL 不見）
fn roll_back_to(older: &std::path::Path) -> impl FnOnce(&std::path::Path) + '_ {
    move |dir| {
        for f in ["accounts.db-wal", "accounts.db-shm"] {
            let _ = std::fs::remove_file(dir.join(f));
        }
        std::fs::copy(older.join("accounts.db"), dir.join("accounts.db")).unwrap();
    }
}

/// 今天的 daily 有 4 筆（acc0..acc3），資料庫在當機後回到只有 acc0 的樣子。回傳重開後的助手與那份 daily 的檔名。
/// 較舊的 accounts.db 在執行中直接複製（每次寫入後都併回主檔），不另外重開：重開後第一次寫入會多一份 restart 快照
async fn crash_rolled_back() -> (H, String) {
    let h = h();
    h.create(json!({ "login_name": "acc0" })).await;
    let older = tempfile::tempdir().unwrap();
    std::fs::copy(h.dir.path().join("accounts.db"), older.path().join("accounts.db")).unwrap();
    for i in 1..4 {
        h.create(json!({ "login_name": format!("acc{i}") })).await;
    }
    let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    let h = h.restart(roll_back_to(older.path())).unwrap();
    (h, daily)
}

async fn backup_error(h: &H) -> Value {
    h.ok("GET", "/api/status", None).await["backup_error"].clone()
}

/// 在 `account_id` 這筆被寫入時讓寫入失敗（模擬磁碟滿等寫入錯誤），回傳拿掉它的函式
fn fail_writes_to(h: &H, account_id: &str, when: &str) -> impl Fn() + use<> {
    let db = h.dir.path().join("accounts.db");
    sql(
        &db,
        &format!(
            "CREATE TRIGGER inject_failure BEFORE UPDATE ON accounts WHEN new.id = '{account_id}' AND ({when})
             BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;"
        ),
    );
    move || sql(&db, "DROP TRIGGER inject_failure;")
}

// ---- link 搬移的兩筆寫入同一個交易（CDX7-1）----

#[tokio::test]
async fn a_link_whose_second_write_fails_leaves_the_original_record_untouched() {
    let h = h();
    h.unlock().await;
    let own = h.create(json!({ "login_name": "login-p1", "password": "own-pw" })).await;
    h.riot.register(b"b1", identity("p1", "Own#TW2"));
    h.riot.sign_in_with(b"b1");
    h.ok("POST", "/api/link", Some(json!({ "account_id": own }))).await;
    let other = h.create(json!({ "nickname": "新紀錄" })).await;
    let undo = fail_writes_to(&h, &other, "new.session_blob_enc IS NOT NULL");
    let (s, v) =
        h.call("POST", "/api/link", Some(json!({ "account_id": other, "confirmed": { "displace": own } }))).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{v}");
    let oa = h.account(&own).await;
    assert_eq!(
        (&oa["session"], &oa["has_password"], oa["login_name"].as_str(), oa["riot_id"].as_str()),
        (&json!("Linked"), &json!(true), Some("login-p1"), Some("Own#TW2")),
        "the source lost its login, password or identity although the move failed: {oa}"
    );
    assert_eq!(h.account(&other).await["session"], Value::Null);
    // 合法情況：寫得進去時照常搬走，登入、身分與密碼都在新的那筆
    undo();
    let (s, v) =
        h.call("POST", "/api/link", Some(json!({ "account_id": other, "confirmed": { "displace": own } }))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (oa, na) = (h.account(&own).await, h.account(&other).await);
    assert_eq!((&oa["session"], &oa["has_password"]), (&Value::Null, &json!(false)));
    assert_eq!(
        (&na["session"], &na["has_password"], na["login_name"].as_str()),
        (&json!("Linked"), &json!(true), Some("login-p1"))
    );
    h.ok("POST", &format!("/api/accounts/{other}/copy"), Some(json!({ "field": "password" }))).await;
}

/// 同類：刪密碼、永久刪除存得進去才刪金鑰。存不進去時什麼都不銷毀，之後還原自己的備份密碼與快速登入照樣在
#[tokio::test]
async fn a_destruction_that_fails_to_save_destroys_nothing() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "p-a", b"blob-a").await;
    h.ok("PUT", &format!("/api/accounts/{a}/password"), Some(json!({ "password": "pw-a" }))).await;
    let (pw, login) = h.sealed_of(&a);
    let undo = fail_writes_to(&h, &a, "new.password_enc IS NULL");
    let (s, v) = h.call("PUT", &format!("/api/accounts/{a}/password"), Some(json!({ "password": null }))).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{v}");
    assert!(h.opens(pw.as_ref()) && h.opens(login.as_ref()), "a failed removal deleted a key");
    undo();
    // 封存不動憑證；永久刪除寫不進去時也什麼都不銷毀
    h.ok("POST", &format!("/api/accounts/{a}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    let db = h.dir.path().join("accounts.db");
    sql(
        &db,
        &format!(
            "CREATE TRIGGER inject_failure BEFORE DELETE ON accounts WHEN old.id = '{a}'
             BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;"
        ),
    );
    let (s, v) = h.call("DELETE", &format!("/api/accounts/{a}"), None).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{v}");
    assert!(h.opens(pw.as_ref()) && h.opens(login.as_ref()), "a failed deletion deleted a key");
    sql(&db, "DROP TRIGGER inject_failure;");
    // 之後照常使用、還原今天的備份：密碼與快速登入都還在
    h.ok("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "notes": "照常使用" }))).await;
    let snap = h.keep_daily("snap-1789999990000-before-import.db");
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{snap}/restore"), None).await;
    let aa = h.account(&a).await;
    assert_eq!((&aa["session"], &aa["has_password"]), (&json!("Linked"), &json!(true)), "{aa}");
    // 合法情況：寫得進去時照常永久刪除、銷毀
    h.ok("DELETE", &format!("/api/accounts/{a}"), None).await;
    assert!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().is_empty());
    assert!(!h.opens(pw.as_ref()) && !h.opens(login.as_ref()));
}

#[tokio::test]
async fn a_deletion_that_fails_destroys_nothing() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "login_name": "gone", "password": "pw" })).await;
    let (pw, _) = h.sealed_of(&a);
    h.ok("POST", &format!("/api/accounts/{a}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    let db = h.dir.path().join("accounts.db");
    sql(
        &db,
        &format!(
            "CREATE TRIGGER inject_failure BEFORE DELETE ON accounts WHEN old.id = '{a}'
             BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;"
        ),
    );
    let (s, v) = h.call("DELETE", &format!("/api/accounts/{a}"), None).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{v}");
    assert!(h.opens(pw.as_ref()));
    assert_eq!(h.account(&a).await["has_password"], true);
    sql(&db, "DROP TRIGGER inject_failure;");
    h.ok("DELETE", &format!("/api/accounts/{a}"), None).await;
    assert!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().is_empty());
    assert!(!h.opens(pw.as_ref()));
}

// ---- 當機回捲後的 daily（QA7-1；第 8 輪方案 A：前一次執行寫的 daily 一律另存成 restart 快照，不再判斷、不提醒）----

/// 回捲後加回同樣筆數的別的帳號（QA7-1 的情境）：回捲前的帳號在 restart 快照裡，這次執行之後的變更在今天的 daily 裡（r8 R3）；
/// 還原 restart 快照後，加回來的那幾筆在還原前快照裡
#[tokio::test]
async fn after_a_crash_rollback_both_the_lost_accounts_and_the_later_changes_have_a_backup() {
    let (h, daily) = crash_rolled_back().await;
    for n in ["new1", "new2", "new3"] {
        h.create(json!({ "login_name": n })).await;
    }
    let aside = restart_snaps(&h);
    assert_eq!(aside.len(), 1, "{:?}", h.backup_files());
    assert!(has_login(&h, &aside[0], "acc1") && !has_login(&h, &aside[0], "new1"));
    assert!(has_login(&h, &daily, "new3") && !has_login(&h, &daily, "acc1"));
    assert_eq!(backup_error(&h).await, Value::Null);
    h.unlock().await;
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{}/restore", aside[0]), None).await;
    let undo = h.backup_files().into_iter().find(|f| f.ends_with("-before-restore.db")).unwrap();
    assert!(has_login(&h, &undo, "new3"), "the accounts added after the rollback are in the undo snapshot");
    h.create(json!({ "login_name": "acc-next" })).await;
    assert_eq!(daily_ids(&h, &daily).len(), 5);
}

/// restart 快照依時間輪替（作者 提的「依時間輪替」）：跨日、重開、匯入與還原的快照輪替都擠不掉它，超過 3 天才輪替掉
#[tokio::test]
async fn a_restart_snapshot_survives_midnight_restarts_and_other_rotations_until_it_is_three_days_old() {
    let (h, _) = crash_rolled_back().await;
    h.create(json!({ "login_name": "new1" })).await;
    let first = restart_snaps(&h);
    assert_eq!(first.len(), 1);
    // 換日：新的一天沒有前一次執行寫的 daily，不另存
    h.clock.advance(DAY);
    h.create(json!({ "login_name": "new2" })).await;
    assert_eq!(restart_snaps(&h), first);
    // 同一天又一次回捲後重開：前一次執行寫的今天的 daily 另存，第一份照樣留著
    let h = h.restart(diverge).unwrap();
    h.create(json!({ "login_name": "new3" })).await;
    assert_eq!(restart_snaps(&h).len(), 2);
    // 匯入前、還原前的快照各自輪替（各留 3 份），擠不掉它
    h.unlock().await;
    for i in 0..4 {
        h.clock.advance(1000);
        h.ok("POST", "/api/import", Some(json!({ "text": format!("再匯入{i},more{i},,") }))).await;
        let imp = h.backup_files().into_iter().rfind(|f| f.ends_with("-before-import.db")).unwrap();
        h.clock.advance(1000);
        h.ok("POST", &format!("/api/backups/{imp}/restore"), None).await;
    }
    assert!(restart_snaps(&h).contains(&first[0]), "{:?}", h.backup_files());
    // 超過 3 天：最新的 3 份不論時間都留；再多的話，超過 3 天的在下一次另存時輪替掉
    h.clock.advance(3 * DAY);
    h.create(json!({ "login_name": "later" })).await;
    let mut h = h.restart(diverge).unwrap();
    h.create(json!({ "login_name": "later2" })).await;
    assert_eq!(restart_snaps(&h).len(), 3, "the newest three stay whatever their age");
    for i in 3..5 {
        h = h.restart(diverge).unwrap();
        h.clock.advance(1000);
        h.create(json!({ "login_name": format!("later{i}") })).await;
    }
    let now = restart_snaps(&h);
    assert_eq!(now.len(), 3, "{now:?}");
    assert!(!now.contains(&first[0]), "{now:?}");
    assert!(now.iter().all(|s| has_login(&h, s, "later")), "only the recent ones stay: {now:?}");
}

/// 隔天重開後才還原 restart 快照：遺失的帳號照樣回來，今天的 daily 跟著還原的內容
#[tokio::test]
async fn the_restart_snapshot_brings_the_lost_accounts_back_on_a_later_day() {
    let (h, _) = crash_rolled_back().await;
    h.create(json!({ "login_name": "new1" })).await;
    let aside = restart_snaps(&h);
    h.clock.advance(DAY);
    let h = h.restart(|_| {}).unwrap();
    h.create(json!({ "login_name": "new2" })).await;
    assert_eq!(restart_snaps(&h), aside, "a new day has no daily of the previous run to set aside");
    h.unlock().await;
    h.ok("POST", &format!("/api/backups/{}/restore", aside[0]), None).await;
    h.create(json!({ "login_name": "new3" })).await;
    assert_eq!(backup_error(&h).await, Value::Null);
    assert_eq!(daily_ids(&h, &today_daily(&h)).len(), 5);
}

/// 合法情況：一般重開、跨日後重開、資料庫比 daily 多（正常的新增），today 的 daily 都照常更新、沒有錯誤。
/// 一般重開時前一次執行寫的 daily 跟資料庫一樣，不另存 restart 快照；跨日重開也不另存
#[tokio::test]
async fn a_normal_restart_on_the_same_or_the_next_day_keeps_todays_backup_following_the_database() {
    let h = h();
    for i in 0..3 {
        h.create(json!({ "login_name": format!("acc{i}") })).await;
    }
    let h = h.restart(|_| {}).unwrap();
    h.create(json!({ "login_name": "acc3" })).await;
    h.create(json!({ "login_name": "acc3b" })).await;
    assert_eq!(daily_ids(&h, &today_daily(&h)).len(), 5);
    let aside = restart_snaps(&h);
    assert!(aside.is_empty(), "{:?}", h.backup_files());
    h.clock.advance(DAY);
    let h = h.restart(|_| {}).unwrap();
    h.create(json!({ "login_name": "acc4" })).await;
    assert_eq!(daily_ids(&h, &today_daily(&h)).len(), 6);
    assert_eq!(restart_snaps(&h), aside, "a restart on the next day sets nothing aside");
    assert_eq!(backup_error(&h).await, Value::Null);
}

// ---- 還原時 daily 寫不進去（QA7-2）----

#[tokio::test]
async fn a_restore_whose_daily_write_was_blocked_is_not_flagged_as_data_loss_after_a_restart() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "login_name": "acc0" })).await;
    let smaller = h.keep_daily("snap-1789999990000-before-import.db");
    for i in 1..4 {
        h.create(json!({ "login_name": format!("acc{i}") })).await;
    }
    let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    let held = h.hold(&daily);
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{smaller}/restore"), None).await;
    drop(held);
    let h = h.restart(|_| {}).unwrap();
    h.ok("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "notes": "edit after restart" }))).await;
    assert_eq!(backup_error(&h).await, Value::Null, "a deliberate restore is reported as lost data");
    assert_eq!(daily_ids(&h, &daily), vec![a.clone()], "today's daily does not follow the restored data");
    // 寫不進去的那份 daily（還原前的內容）是前一次執行寫的：照樣另存成 restart 快照，沒有判斷就沒有誤報
    assert!(restart_snaps(&h).iter().any(|s| daily_ids(&h, s).len() == 4), "{:?}", h.backup_files());
    // 之後再當機回捲：回捲前的 daily 照樣另存（每次重開後的第一次寫入都這樣，不靠判斷），丟掉的變更在 restart 快照裡
    h.create(json!({ "login_name": "acc-b" })).await;
    let older = tempfile::tempdir().unwrap();
    std::fs::copy(h.backups_dir().join(&daily), older.path().join("accounts.db")).unwrap();
    h.create(json!({ "login_name": "acc-c" })).await;
    let h = h.restart(roll_back_to(older.path())).unwrap();
    h.create(json!({ "login_name": "acc-d" })).await;
    assert!(restart_snaps(&h).iter().any(|s| has_login(&h, s, "acc-c")), "{:?}", h.backup_files());
    assert_eq!(backup_error(&h).await, Value::Null);
}

#[tokio::test]
async fn a_restore_whose_daily_write_was_blocked_is_not_flagged_on_the_next_day_either() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "login_name": "acc0" })).await;
    let smaller = h.keep_daily("snap-1789999990000-before-import.db");
    for i in 1..4 {
        h.create(json!({ "login_name": format!("acc{i}") })).await;
    }
    let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    let held = h.hold(&daily);
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{smaller}/restore"), None).await;
    drop(held);
    h.clock.advance(DAY);
    let h = h.restart(|_| {}).unwrap();
    h.ok("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "notes": "next day" }))).await;
    assert_eq!(backup_error(&h).await, Value::Null);
    assert_eq!(daily_ids(&h, &today_daily(&h)), vec![a.clone()]);
    assert!(restart_snaps(&h).is_empty(), "a new day has no daily of the previous run to set aside");
}

/// 合法情況：daily 沒被開著的還原，今天的 daily 當下就照還原的內容寫；同一次執行寫的 daily 照常覆寫，不另存
#[tokio::test]
async fn a_normal_restore_writes_todays_daily_and_sets_nothing_aside() {
    let h = h();
    h.unlock().await;
    h.create(json!({ "login_name": "acc0" })).await;
    let smaller = h.keep_daily("snap-1789999990000-before-import.db");
    h.create(json!({ "login_name": "acc1" })).await;
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{smaller}/restore"), None).await;
    assert_eq!(daily_ids(&h, &today_daily(&h)).len(), 1);
    assert!(restart_snaps(&h).is_empty(), "{:?}", h.backup_files());
    assert_eq!(backup_error(&h).await, Value::Null);
}

// ---- 外部讀者開著資料庫（QA7-3）----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outside_reader_does_not_stall_writes_or_the_tick() {
    let h = h();
    let a = h.create(json!({ "login_name": "acc0" })).await;
    // 例如 DB Browser for SQLite 開著 accounts.db、停在一個讀取交易裡
    let reader = rusqlite::Connection::open(h.dir.path().join("accounts.db")).unwrap();
    reader.execute_batch("BEGIN;").unwrap();
    let _: i64 = reader.query_row("SELECT count(*) FROM accounts", [], |r| r.get(0)).unwrap();
    for i in 0..2 {
        let t = std::time::Instant::now();
        h.ok("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "notes": format!("n{i}") }))).await;
        assert!(t.elapsed() < Duration::from_secs(1), "a write waited for the outside reader: {:?}", t.elapsed());
    }
    let app = h.app.clone();
    let tick = std::thread::spawn(move || {
        let t = std::time::Instant::now();
        app.tick();
        t.elapsed()
    });
    let took = tick.join().unwrap();
    assert!(took < Duration::from_secs(1), "the tick waited for the outside reader: {took:?}");
    // 解除：讀者關掉後，下一次寫入照常把 WAL 併回並截斷
    reader.execute_batch("COMMIT;").unwrap();
    drop(reader);
    h.ok("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "notes": "after" }))).await;
    let wal = std::fs::metadata(h.dir.path().join("accounts.db-wal")).map_or(0, |m| m.len());
    assert_eq!(wal, 0, "the WAL is truncated again once the reader is gone");
    assert_eq!(h.account(&a).await["notes"], "after");
}

// ---- 標題列：舊版認得的寫法都認得（QA7-4）----

#[tokio::test]
async fn every_header_the_previous_rule_recognised_is_still_a_header() {
    let h = h();
    // 727fc8c 的規則：前三格有兩格是欄位名稱（舊清單），另一格什麼都可以
    let names: [&[&str]; 3] = [&["暱稱", "名稱"], &["登入帳號", "帳號"], &["密碼"]];
    let others = ["", "遊戲帳號", "密碼（明文）", "Email", "x"];
    let mut checked = 0;
    for skip in 0..3 {
        let cols: Vec<usize> = (0..3).filter(|c| *c != skip).collect();
        for a in names[cols[0]] {
            for b in names[cols[1]] {
                for other in others {
                    for sep in [",", "\t"] {
                        let mut cells = ["", "", ""];
                        cells[cols[0]] = a;
                        cells[cols[1]] = b;
                        cells[skip] = other;
                        let text = format!("{}\n甲{sep}acc1{sep}pw1", cells.join(sep));
                        let rows = import_preview(&h, &text).await;
                        assert_eq!(rows[0]["status"], "header", "{text:?}: {}", rows[0]);
                        assert_eq!(rows[1]["status"], "new", "{text:?}");
                        checked += 1;
                    }
                }
            }
        }
    }
    assert!(checked >= 60);
    for text in [
        "暱稱,遊戲帳號,密碼\n甲,acc1,pw1",
        "名稱,遊戲帳號,密碼\n甲,acc1,pw1",
        "暱稱\t帳號\t密碼（明文）\n甲\tacc1\tpw1",
    ] {
        assert_eq!(import_preview(&h, text).await[0]["status"], "header", "{text:?}");
    }
    // 合法情況：只有一格像欄位名稱的真帳號照常匯入（第一格剛好叫「暱稱」、登入帳號剛好叫 password）
    for text in [
        "暱稱,acc-real,pw-real,Real#TW2,TW2,真的帳號",
        "暱稱,acc1,pw1",
        "暱稱,acc1",
        "暱稱",
        "甲,password,pw",
        "甲,帳號x,密碼x",
    ] {
        assert_eq!(import_preview(&h, text).await[0]["status"], "new", "{text:?}");
    }
}

// ---- 手動立即更新：牌位寫入後帳號狀態那步衝突（QA7-5）----

#[tokio::test]
async fn a_manual_sync_that_wrote_the_rank_reports_it_even_if_the_status_read_lands_on_another_account() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "p-a", b"blob-a").await;
    h.linked("Beta", "p-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().ranked = Ok(gold(10));
    h.riot.s().status = Ok(lam::fakes::status());
    let during_status: lam::fakes::LeagueReadHook = Box::new(|s: &mut lam::fakes::FakeRiotState| {
        s.signed_in = Some(identity("p-b", "Beta#TW2"));
        s.session_file = Some(b"blob-b".to_vec());
    });
    h.riot.s().during_league_read = Some(Box::new(move |s: &mut lam::fakes::FakeRiotState| {
        s.during_league_read = Some(during_status);
    }));
    let (code, v) = h.call("POST", "/api/sync", None).await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_eq!((&v["solo_ok"], &v["status_ok"]), (&json!(true), &json!(false)), "{v}");
    assert!(v["status_message"].as_str().is_some_and(|m| !m.is_empty()), "{v}");
    assert_eq!(h.account(&a).await["rank_solo"]["lp"], 10);
    // 合法情況：都讀到時照常回成功
    h.riot.sign_in_with(b"blob-a");
    let v = h.ok("POST", "/api/sync", None).await;
    assert_eq!((&v["solo_ok"], &v["status_ok"]), (&json!(true), &json!(true)), "{v}");
}

// ---- 封存的紀錄只留著登入帳號（QA7-6）----

/// 合法情況：封存的紀錄只留著登入帳號（沒有密碼、沒保存登入，例如第 10 版以前留下的），同一個帳號另建一筆時照常連結；
/// 一般的新紀錄照常設定快速登入
#[tokio::test]
async fn a_login_name_left_on_an_archived_record_does_not_stop_another_record_from_linking_or_enrolling() {
    let h = h();
    h.unlock().await;
    let gone = h.create(json!({ "nickname": "封存的", "login_name": "login-p1" })).await;
    h.ok("POST", &format!("/api/accounts/{gone}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    let back = h.create(json!({ "nickname": "拿回來的" })).await;
    h.riot.register(b"b1", identity("p1", "Gone#TW2"));
    h.riot.sign_in_with(b"b1");
    h.ok("POST", "/api/link", Some(json!({ "account_id": back }))).await;
    assert_eq!(h.account(&back).await["session"], "Linked");
    let g = h.account(&gone).await;
    assert_eq!((g["lifecycle"].as_str(), g["login_name"].as_str()), (Some("Archived"), Some("login-p1")), "{g}");
    // 一般的新紀錄：設定快速登入（填了那個帳號的 Riot ID）
    let t3 = h.create(json!({ "nickname": "第三個", "riot_id": "Third#TW2" })).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": t3 }))).await;
    h.wait_stage("AwaitingUser").await;
    h.riot.user_logs_in(b"b3", identity("p3", "Third#TW2"));
    assert_eq!(h.wait_job().await["stage"], "Done");
    assert_eq!(h.account(&t3).await["session"], "Linked");
}

// ---- 閘門退回：當機回捲後的 daily、重開與銷毀（r7-GATE 的 G1、G2、G6；第 8 輪方案 A 改寫成 restart 快照）----

fn has_login(h: &H, backup: &str, login: &str) -> bool {
    lam::store::read_backup(&h.backups_dir().join(backup))
        .map(|rows| rows.into_iter().any(|a| a.login_name.as_deref() == Some(login)))
        .unwrap_or(false)
}

/// 回捲後重開的第一個寫入就是還原別的備份（r8 QA8-1：舊的判斷在這裡被跳過）：前一次執行寫的今天的 daily 照樣先另存成
/// restart 快照；之後的匯入、還原各自輪替，擠不掉它；重開後照樣能還原它
#[tokio::test]
async fn restoring_another_backup_as_the_first_write_after_a_crash_rollback_sets_the_previous_daily_aside_first() {
    let h = h();
    h.create(json!({ "login_name": "acc0" })).await;
    let other = h.keep_daily("snap-1789999990000-before-import.db");
    let older = tempfile::tempdir().unwrap();
    std::fs::copy(h.dir.path().join("accounts.db"), older.path().join("accounts.db")).unwrap();
    for i in 1..4 {
        h.create(json!({ "login_name": format!("acc{i}") })).await;
    }
    let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    let h = h.restart(roll_back_to(older.path())).unwrap();
    h.unlock().await;
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{other}/restore"), None).await;
    let aside = restart_snaps(&h);
    assert_eq!(aside.len(), 1, "{:?}", h.backup_files());
    assert!(has_login(&h, &aside[0], "acc3"), "the only copy of acc1..acc3 was overwritten");
    assert!(!has_login(&h, &daily, "acc1"));
    assert_eq!(backup_error(&h).await, Value::Null);
    for i in 0..4 {
        h.clock.advance(1000);
        h.ok("POST", "/api/import", Some(json!({ "text": format!("再匯入{i},more{i},,") }))).await;
        let imp = h.backup_files().into_iter().rfind(|f| f.ends_with("-before-import.db")).unwrap();
        h.clock.advance(1000);
        h.ok("POST", &format!("/api/backups/{imp}/restore"), None).await;
    }
    assert_eq!(restart_snaps(&h), aside, "the restart snapshot was rotated out by imports and restores");
    let h = h.restart(|_| {}).unwrap();
    h.unlock().await;
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{}/restore", aside[0]), None).await;
    assert_eq!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().len(), 4);
}

/// 合法情況：回捲後直接還原前一次執行寫的今天的 daily：帳號回來；那份同時另存成 restart 快照（內容一樣，沒有損失）
#[tokio::test]
async fn restoring_the_previous_runs_daily_after_a_crash_rollback_brings_its_accounts_back() {
    let (h, daily) = crash_rolled_back().await;
    h.unlock().await;
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{daily}/restore"), None).await;
    assert_eq!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().len(), 4);
    assert_eq!(daily_ids(&h, &daily).len(), 4);
    let aside = restart_snaps(&h);
    assert_eq!(aside.len(), 1, "{:?}", h.backup_files());
    assert_eq!(daily_ids(&h, &aside[0]).len(), 4);
    assert_eq!(backup_error(&h).await, Value::Null);
}

// ==== 第 7 輪閘門第二次審查 ====

#[tokio::test]
async fn a_previous_runs_daily_that_cannot_be_set_aside_is_not_overwritten() {
    // 前一次執行寫的今天的 daily 改名不了（被別的程式獨占）：這次不寫今天的 daily、畫面頂端顯示錯誤，永遠不覆寫它；
    // 放開後的下一次寫入照常先另存再寫
    let (h, daily) = crash_rolled_back().await;
    let excl = std::fs::OpenOptions::new().read(true).share_mode(0).open(h.backups_dir().join(&daily)).unwrap();
    h.create(json!({ "login_name": "new1" })).await;
    let e = backup_error(&h).await;
    assert!(e.as_str().is_some_and(|e| e.contains(&daily)), "{e}");
    drop(excl);
    assert_eq!(daily_ids(&h, &daily).len(), 4, "the previous run's daily was overwritten");
    assert!(restart_snaps(&h).is_empty());
    h.create(json!({ "login_name": "new2" })).await;
    let aside = restart_snaps(&h);
    assert_eq!(aside.len(), 1, "{:?}", h.backup_files());
    assert!(has_login(&h, &aside[0], "acc3"));
    assert_eq!(daily_ids(&h, &daily).len(), 3);
    assert_eq!(backup_error(&h).await, Value::Null);
}

// ==== 第 8 輪：銷毀時就地清掉備份裡的憑證，不再刪光備份（r8-DESIGN 方案 B）====

/// 這份備份裡各筆（id → (登入帳號, 密碼解得開, 解得開的登入狀態的 puuid)），用資料夾裡還在的金鑰解
fn creds_in(h: &H, backup: &str) -> std::collections::HashMap<String, (Option<String>, bool, Option<String>)> {
    lam::store::read_backup(&h.backups_dir().join(backup))
        .unwrap()
        .into_iter()
        .map(|a| {
            let pw = h.opens(a.password_enc.as_ref());
            let login = a.session.filter(|s| h.opens(Some(&s.blob_enc))).map(|s| s.puuid);
            (a.id, (a.login_name, pw, login))
        })
        .collect()
}

/// R1：永久刪除一個帳號不刪掉還原前、匯入前快照：它們都還在，只少了那個帳號的登入；別筆的密碼照舊
#[tokio::test]
async fn a_permanent_deletion_keeps_every_undo_snapshot_and_only_scrubs_that_account() {
    let h = h();
    h.unlock().await;
    let gone = h.linked("Gone", "puuid-gone", b"blob-gone").await;
    let mine = h.create(json!({ "login_name": "mine", "password": "pw-mine" })).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await;
    let import = h.backup_files().into_iter().find(|f| f.contains("before-import")).unwrap();
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{import}/restore"), None).await;
    let before = h.backup_files();
    let undo = before.iter().find(|f| f.contains("before-restore")).unwrap().clone();
    assert_eq!(creds_in(&h, &undo)[&gone].2.as_deref(), Some("puuid-gone"));
    h.clock.advance(DAY);
    h.delete_for_good(&gone).await;
    h.app.tick();
    let after = h.backup_files();
    for f in [&import, &undo] {
        assert!(after.contains(f), "{f} survived the deletion: {after:?}");
    }
    for f in &after {
        let c = creds_in(&h, f);
        assert!(c.get(&gone).is_none_or(|g| g.2.is_none()), "{f}: the deleted account's login no longer opens");
        assert!(c[&mine].1, "{f}: other passwords stay");
    }
}

/// R4：刪掉一個密碼不再刪光所有快照：快照都還在，只少了那一份密碼；別筆的密碼與登入照舊
#[tokio::test]
async fn removing_one_password_keeps_every_snapshot_and_only_scrubs_that_password() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "login_name": "a", "password": "pw-a" })).await;
    let b = h.linked("B", "puuid-b", b"blob-b").await;
    h.ok("PUT", &format!("/api/accounts/{b}/password"), Some(json!({ "password": "pw-b" }))).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await;
    let before = h.backup_files();
    assert!(before.iter().any(|f| f.starts_with("snap-")));
    h.ok("PUT", &format!("/api/accounts/{a}/password"), Some(json!({ "password": null }))).await;
    let after = h.backup_files();
    assert_eq!(after, before, "nothing is deleted");
    for f in &after {
        let c = creds_in(&h, f);
        assert!(!c[&a].1, "{f}: the removed password is scrubbed");
        assert_eq!((c[&b].1, c[&b].2.as_deref()), (true, Some("puuid-b")), "{f}: B keeps its password and login");
    }
    // 之後重新設定的密碼不受銷毀當下的清除指令影響
    h.ok("PUT", &format!("/api/accounts/{a}/password"), Some(json!({ "password": "pw-a2" }))).await;
    h.app.tick();
    let daily = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    assert!(creds_in(&h, &daily)[&a].1);
}

/// R2：回捲後刪掉一個無關的密碼：回捲前的帳號照樣在 restart 快照裡，所有備份都只少了那份密碼
#[tokio::test]
async fn removing_a_password_after_a_crash_rollback_keeps_the_lost_accounts_in_the_restart_snapshot() {
    let (h, _) = crash_rolled_back().await;
    h.unlock().await;
    let id = h.create(json!({ "login_name": "after", "password": "pw" })).await;
    let aside = restart_snaps(&h).remove(0);
    h.ok("PUT", &format!("/api/accounts/{id}/password"), Some(json!({ "password": null }))).await;
    assert!(has_login(&h, &aside, "acc3"), "the lost accounts are still in {aside}");
    assert_eq!(backup_error(&h).await, Value::Null);
    assert!(h.backup_files().iter().all(|f| creds_in(&h, f).get(&id).is_none_or(|c| !c.1)));
}

/// R7：密碼隨「連結目前登入」搬到另一筆後，在那筆刪掉密碼：舊快照裡原本那筆名下的同一份密碼（同一個登入帳號）也解不開
/// （金鑰跟著密碼改成屬於新的那筆，刪密碼時刪了）。快照當時被開著也一樣，還原後原本那筆沒有密碼；
/// 登入狀態只是搬走、沒有銷毀，照常回來
#[tokio::test]
async fn a_password_moved_by_link_then_removed_does_not_come_back_under_the_old_record() {
    let h = h();
    h.unlock().await;
    let r = h.create(json!({ "nickname": "原本", "login_name": "login-p0", "password": "pw-of-p0" })).await;
    h.riot.register(b"blob-p0", identity("p0", "P0#TW2"));
    h.riot.sign_in_with(b"blob-p0");
    h.ok("POST", "/api/link", Some(json!({ "account_id": r }))).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await;
    let snap = h.snap();
    let a = h.create(json!({ "nickname": "新的" })).await;
    link_confirming(&h, &a).await;
    assert_eq!(h.account(&a).await["has_password"], true, "the password moved with the login");
    assert_eq!(h.account(&r).await["has_password"], false);
    let held = h.hold(&snap);
    h.remove_password(&a).await;
    assert_eq!(creds_in(&h, &snap)[&r], (Some("login-p0".to_string()), false, Some("p0".to_string())));
    drop(held);
    h.ok("POST", &format!("/api/backups/{snap}/restore"), None).await;
    let back = h.account(&r).await;
    assert_eq!((back["has_password"].clone(), back["session"].clone()), (json!(false), json!("Linked")), "{back}");
    let (s, _) = h.call("POST", &format!("/api/accounts/{r}/copy"), Some(json!({ "field": "password" }))).await;
    assert_eq!(s, StatusCode::CONFLICT);
}

/// 永久刪除也讓那個帳號（puuid）存在別筆名下的登入解不開：封存的自己的號，它的登入在舊備份裡記在另一筆名下
#[tokio::test]
async fn a_permanent_deletion_scrubs_that_accounts_login_under_any_record() {
    let h = h();
    h.unlock().await;
    let x = h.linked("X", "p-x", b"blob-x").await;
    let old = h.keep_daily("snap-1789999990000-before-import.db"); // X 名下保存著 p-x 的登入
    let y = h.create(json!({ "nickname": "Y" })).await;
    link_confirming(&h, &y).await; // 搬到 Y
    h.ok("POST", &format!("/api/accounts/{y}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    assert_eq!(h.account(&y).await["session"], "Linked", "an archived own account keeps its login");
    h.ok("DELETE", &format!("/api/accounts/{y}"), None).await;
    assert_eq!(creds_in(&h, &old)[&x].2, None, "p-x's login no longer opens under X either");
    h.ok("POST", &format!("/api/backups/{old}/restore"), None).await;
    assert_eq!(h.account(&x).await["session"], Value::Null);
}

/// 備份裡同一份密碼記在別的紀錄 id 名下（例如之後搬走前的舊紀錄）：金鑰是同一把，一起解不開；別的登入帳號的密碼不動
#[tokio::test]
async fn the_scrub_matches_the_login_name_like_duplicates_do_and_nothing_else() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "login_name": "\u{c4}pfel", "password": "pw-a" })).await;
    let other = h.create(json!({ "login_name": "apfel", "password": "pw-other" })).await;
    let snap = h.keep_daily("snap-1789999990000-before-import.db");
    // 快照裡另一筆（例如之後搬走前的舊紀錄）的登入帳號寫成另一種組字與大小寫（A＋分音符），還是同一個登入帳號
    sql(
        &h.backups_dir().join(&snap),
        &format!("UPDATE accounts SET id = 'old-copy-of-a', login_name = 'A\u{308}PFEL' WHERE id = '{a}'"),
    );
    h.ok("PUT", &format!("/api/accounts/{a}/password"), Some(json!({ "password": null }))).await;
    let c = creds_in(&h, &snap);
    assert!(!c["old-copy-of-a"].1, "the same ciphertext under another record id: unreadable too");
    assert!(c[&other].1, "a different login keeps its password");
}

/// 銷毀不改寫任何備份：每一份的內容與修改時間都不變（舊的就地清除拿掉了），只是被銷毀的那份解不開；
/// 帳號、群組、別筆的憑證都照舊，照常預覽與還原
#[tokio::test]
async fn a_destruction_leaves_every_backup_file_as_it_was() {
    let h = h();
    h.unlock().await;
    let gone = h.create(json!({ "nickname": "要刪的", "login_name": "gone", "password": "pw-gone" })).await;
    let keep =
        h.create(json!({ "nickname": "留著", "login_name": "keep", "password": "pw-keep", "notes": "備註" })).await;
    let yesterday = h.backup_files().into_iter().find(|f| f.starts_with("daily-")).unwrap();
    h.clock.advance(DAY);
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await;
    let read = |h: &H| {
        h.backup_files()
            .into_iter()
            .filter(|f| *f != today_daily(h))
            .map(|f| {
                let p = h.backups_dir().join(&f);
                (f, std::fs::read(&p).unwrap(), std::fs::metadata(&p).unwrap().modified().unwrap())
            })
            .collect::<Vec<_>>()
    };
    let before = read(&h);
    assert!(before.len() >= 2, "{:?}", h.backup_files());
    std::thread::sleep(Duration::from_millis(20));
    h.delete_for_good(&gone).await;
    assert!(read(&h) == before, "a backup was rewritten by the destruction");
    let c = creds_in(&h, &yesterday);
    assert!(!c[&gone].1 && c[&keep].1);
    h.ok("GET", &format!("/api/backups/{yesterday}/preview"), None).await;
    h.ok("POST", &format!("/api/backups/{yesterday}/restore"), None).await;
    let k = h.account(&keep).await;
    assert_eq!((k["has_password"].clone(), k["notes"].clone()), (json!(true), json!("備註")));
    h.ok("POST", &format!("/api/accounts/{keep}/copy"), Some(json!({ "field": "password" }))).await;
}

// ---- 每份憑證一把金鑰（設計檢視 D10）----

/// 旅程 seed 93：密碼隨「連結目前登入」搬到 T（金鑰跟著改屬於 T）之後，還原連結之前的備份，原本那筆 Q 又拿著同一份密碼；
/// Q 改了新密碼、再刪掉密碼。Q 拿過的密碼都算 Q 的：連結之前那份備份裡 Q 名下的舊密碼也要解不開
/// （金鑰圈之前靠銷毀紀錄依紀錄 id 清掉）
#[tokio::test]
async fn a_password_held_again_after_a_restore_is_destroyed_with_the_record_even_if_it_had_moved_away() {
    let h = h();
    h.unlock().await;
    let q = h.create(json!({ "nickname": "Q", "login_name": "login-p4", "password": "pw-1" })).await;
    h.riot.register(b"blob-4", identity("p4", "N4#TW2"));
    h.riot.sign_in_with(b"blob-4");
    h.ok("POST", "/api/link", Some(json!({ "account_id": q }))).await;
    let t = h.create(json!({ "nickname": "T", "riot_id": "T#TW2" })).await;
    let before = h.keep_daily("snap-1789999990000-before-import.db");
    link_confirming(&h, &t).await;
    assert_eq!(h.account(&t).await["has_password"], true, "pw-1 moved with the login name");
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{before}/restore"), None).await;
    assert_eq!(h.account(&q).await["has_password"], true, "Q holds pw-1 again");
    h.ok("PUT", &format!("/api/accounts/{q}/password"), Some(json!({ "password": "pw-2" }))).await;
    h.ok("PUT", &format!("/api/accounts/{q}/password"), Some(json!({ "password": null }))).await;
    assert!(!creds_in(&h, &before)[&q].1, "Q's old password in the earlier backup still opens");
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{before}/restore"), None).await;
    assert_eq!(h.account(&q).await["has_password"], false);
}

/// 決策表審查紀錄的 seed 40：密碼被「還原舊備份」弄不見（資料庫裡沒有、也沒有銷毀過），之後封存再永久刪除。
/// 永久刪除時這筆拿過的密碼金鑰一律刪掉、不看當下有沒有密文：匯入前快照裡那份密碼解不開，還原它也不回來
#[tokio::test]
async fn a_password_lost_to_a_restore_is_still_destroyed_when_the_account_is_deleted() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "自己的號", "login_name": "own" })).await;
    let yesterday = h.keep_daily("snap-1789999990000-before-import.db"); // 還沒有密碼
    h.clock.advance(1000);
    h.ok("PUT", &format!("/api/accounts/{a}/password"), Some(json!({ "password": "pw-own" }))).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await;
    let with_pw = h.backup_files().into_iter().filter(|f| f.ends_with("-before-import.db")).max().unwrap();
    assert!(creds_in(&h, &with_pw)[&a].1);
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{yesterday}/restore"), None).await;
    assert_eq!(h.account(&a).await["has_password"], false, "the restore lost the password, nothing was destroyed");
    assert!(creds_in(&h, &with_pw)[&a].1, "the snapshot's copy still opens");
    h.delete_for_good(&a).await;
    assert!(!creds_in(&h, &with_pw)[&a].1, "deleting the account deletes its password key");
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{with_pw}/restore"), None).await;
    let v = h.account(&a).await;
    assert_eq!((v["login_name"].as_str(), v["has_password"].as_bool()), (Some("own"), Some(false)), "{v}");
}

/// 合法情況：同樣被還原弄不見密碼，之後只是封存再改回使用中（都能保存密碼）：金鑰不刪，還原那份快照密碼照樣回來
#[tokio::test]
async fn a_password_lost_to_a_restore_comes_back_from_a_later_backup_when_nothing_destroyed_it() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "自己的號", "login_name": "own" })).await;
    let yesterday = h.keep_daily("snap-1789999990000-before-import.db");
    h.clock.advance(1000);
    h.ok("PUT", &format!("/api/accounts/{a}/password"), Some(json!({ "password": "pw-own" }))).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await;
    let with_pw = h.backup_files().into_iter().filter(|f| f.ends_with("-before-import.db")).max().unwrap();
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{yesterday}/restore"), None).await;
    h.ok("POST", &format!("/api/accounts/{a}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    h.ok("POST", &format!("/api/accounts/{a}/lifecycle"), Some(json!({ "to": "Active" }))).await;
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{with_pw}/restore"), None).await;
    h.ok("POST", &format!("/api/accounts/{a}/copy"), Some(json!({ "field": "password" }))).await;
}

/// 金鑰圈寫不進去（例如被別的程式獨占）：銷毀失敗、什麼都不動（密碼還在、還解得開），新設定的密碼也存不進去；
/// 寫得進去之後照常
#[tokio::test]
async fn a_keyring_that_cannot_be_written_stops_the_change_and_keeps_everything() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "A", "login_name": "acc-a", "password": "pw-a" })).await;
    let (pw, _) = h.sealed_of(&a);
    let blocker = h.dir.path().join(format!("{}.tmp", lam::vault::KEYRING_FILE));
    std::fs::create_dir(&blocker).unwrap();
    let (s, v) = h.call("PUT", &format!("/api/accounts/{a}/password"), Some(json!({ "password": null }))).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{v}");
    let av = h.account(&a).await;
    assert_eq!((av["lifecycle"].as_str(), av["has_password"].as_bool()), (Some("Active"), Some(true)), "{av}");
    assert!(h.opens(pw.as_ref()));
    let (s, _) = h.call("POST", "/api/accounts", Some(json!({ "nickname": "B", "password": "pw-b" }))).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(h.ok("GET", "/api/accounts", None).await.as_array().unwrap().len(), 1, "nothing half-written");
    std::fs::remove_dir(&blocker).unwrap();
    h.remove_password(&a).await;
    assert_eq!(h.account(&a).await["has_password"], false);
    assert!(!h.opens(pw.as_ref()));
}

/// 永久刪除之後重新連結同一個 Riot 帳號（重新建了一筆紀錄）：配新的金鑰。還原更早的備份不會把舊的登入帶回來，
/// 也不會弄壞新的：再還原回來（還原前快照），新的快速登入照樣能用
#[tokio::test]
async fn a_login_linked_again_after_its_destruction_survives_restoring_an_older_backup() {
    let h = h();
    h.unlock().await;
    let old = h.linked("Alpha", "p-a", b"blob-a").await;
    let before = h.keep_daily("snap-1789999990000-before-import.db");
    h.delete_for_good(&old).await;
    h.riot.register(b"blob-a2", identity("p-a", "Alpha#TW2"));
    h.riot.sign_in_with(b"blob-a2");
    let again = h.create(json!({ "nickname": "重新加入的" })).await;
    h.ok("POST", "/api/link", Some(json!({ "account_id": again }))).await;
    let (_, new_login) = h.sealed_of(&again);
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{before}/restore"), None).await;
    assert_eq!(h.account(&old).await["session"], Value::Null, "the destroyed login stays destroyed");
    assert!(h.opens(new_login.as_ref()), "the new login's key is untouched");
    let undo = h.backup_files().into_iter().find(|f| f.ends_with("-before-restore.db")).unwrap();
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{undo}/restore"), None).await;
    assert_eq!(h.account(&again).await["session"], "Linked");
    h.riot.sign_in_with(b"blob-a2");
    let job = h.switch(&again).await;
    assert_eq!(job["stage"], "Done", "{job}");
}

// ==== 第 8 輪方案 B 閘門退回後補的 ====

/// 別的 SQLite 程式（例如資料庫檢視工具存檔到一半）對這份備份持有寫入鎖；回傳那條連線，`ROLLBACK` 就放開
fn lock_with_sqlite(h: &H, name: &str) -> rusqlite::Connection {
    let other = rusqlite::Connection::open(h.backups_dir().join(name)).unwrap();
    other.execute_batch("BEGIN EXCLUSIVE; UPDATE groups SET name = name;").unwrap();
    other
}

/// 在別的執行緒跑 `f`，回傳結果與花了多久；卡住超過 20 秒就算卡死
fn timed<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> (Option<T>, Duration) {
    let (tx, rx) = std::sync::mpsc::channel();
    let start = std::time::Instant::now();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    let got = rx.recv_timeout(Duration::from_secs(20)).ok();
    (got, start.elapsed())
}

/// 閘門 G10（2b 外部程式干擾）：別的 SQLite 程式鎖著一份舊備份時銷毀，不能握著資料庫鎖等它（整個助手會停住）：
/// 約 1 秒內回來（容許測試平行跑的負載，上限 2 秒；卡死是 20 秒以上、等 busy_timeout 是 5 秒）；銷毀不碰備份，那份照樣解不開
#[tokio::test]
async fn a_backup_locked_by_another_sqlite_program_does_not_stall_a_destruction() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "A", "login_name": "acc-a", "password": "pw-a" })).await;
    h.ok("POST", "/api/import", Some(json!({ "text": "別的號,acc9,,,," }))).await;
    let snap = h.snap();
    let other = lock_with_sqlite(&h, &snap);
    let app = h.app.clone();
    let id = a.clone();
    let (got, took) = timed(move || app.set_password(&id, None).map(|_| ()).map_err(|e| e.message));
    assert!(got.is_some_and(|r| r.is_ok()) && took < Duration::from_secs(2), "took {took:?}");
    // 鎖著的期間背景 tick 也不能卡住
    h.clock.advance(15 * 60_000);
    let app = h.app.clone();
    let (got, took) = timed(move || app.tick());
    assert!(got.is_some() && took < Duration::from_secs(2), "tick took {took:?}");
    other.execute_batch("ROLLBACK;").unwrap();
    drop(other);
    assert!(!creds_in(&h, &snap)[&a].1);
}

/// 閘門 G10 的還原版：別的 SQLite 程式鎖著要預覽或還原的那份備份：約 1 秒內回 409、說清楚原因，不建快照、資料不動
#[tokio::test]
async fn previewing_or_restoring_a_backup_locked_by_another_sqlite_program_answers_at_once() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "A", "login_name": "acc-a", "password": "pw-a" })).await;
    let snap = h.keep_daily("snap-1789999990000-before-import.db");
    h.ok("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "notes": "目前的" }))).await;
    let files = h.backup_files();
    let other = lock_with_sqlite(&h, &snap);
    for restore in [false, true] {
        let app = h.app.clone();
        let name = snap.clone();
        let (got, took) = timed(move || {
            let r = if restore { app.restore(&name) } else { app.restore_preview(&name).map(|_| ()) };
            r.map_err(|e| (e.kind, e.message))
        });
        let got = got.unwrap_or_else(|| panic!("restore={restore} hung"));
        assert!(took < Duration::from_secs(2), "restore={restore} took {took:?}");
        let (kind, message) = got.expect_err("refused while locked");
        assert_eq!(kind, lam::app::ErrorKind::Conflict, "{message}");
        assert!(message.contains("正被別的程式使用") && !message.contains(":\\"), "{message}");
    }
    other.execute_batch("ROLLBACK;").unwrap();
    drop(other);
    assert_eq!(h.backup_files(), files, "a refused restore takes no snapshot");
    assert_eq!(h.account(&a).await["notes"], "目前的");
    h.ok("POST", &format!("/api/backups/{snap}/restore"), None).await;
}

/// 閘門 G5（STATE-1）：少了記帳表、而且銷毀時不在資料夾裡的副本放回來還原，已銷毀的密碼照樣解不開、不回來
#[tokio::test]
async fn a_backup_without_bookkeeping_tables_put_back_from_outside_is_still_scrubbed_on_restore() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "A", "login_name": "acc-a", "password": "pw-a" })).await;
    let snap = h.keep_daily("snap-1000000000000-notomb.db");
    rusqlite::Connection::open(h.backups_dir().join(&snap)).unwrap().execute_batch("DROP TABLE meta;").unwrap();
    let outside = h.stash(&snap);
    h.remove_password(&a).await;
    h.put_back(&outside, &snap);
    let (status, v) = h.restore(&snap).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let av = h.account(&a).await;
    assert_eq!((av["lifecycle"].as_str(), av["has_password"].as_bool()), (Some("Active"), Some(false)));
}

// ==== 併發旅程 I4、I9：保存登入時的併發（C44）====

/// 每一筆保存的登入：（紀錄 id、記的 puuid、解開的登入狀態檔）
fn saved_logins(h: &H) -> Vec<(String, String, Vec<u8>)> {
    let keys = h.keys();
    let conn = rusqlite::Connection::open(h.dir.path().join("accounts.db")).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT id, session_puuid, session_blob_enc, session_key FROM accounts WHERE session_puuid IS NOT NULL ORDER BY id",
        )
        .unwrap();
    stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?, r.get::<_, Option<String>>(3)?))
    })
    .unwrap()
    .map(|r| {
        let (id, puuid, data, key) = r.unwrap();
        (id, puuid, keys.open(&lam::vault::Sealed { key, data }).unwrap())
    })
    .collect()
}

/// 每一筆保存的登入檔都屬於它記的 puuid（I9），而且沒有兩筆記同一個 puuid（I4）
fn assert_saved_logins_consistent(h: &H) {
    let logins = saved_logins(h);
    let registry = h.riot.s().sessions.clone();
    for (id, puuid, blob) in &logins {
        let owner = registry.get(blob).map(|i| i.puuid.clone());
        assert_eq!(owner.as_deref(), Some(puuid.as_str()), "{id} keeps another account's login file as {puuid}");
    }
    let mut seen = std::collections::HashSet::new();
    for (id, puuid, _) in &logins {
        assert!(seen.insert(puuid.clone()), "{puuid} is saved on two records (second: {id})");
    }
}

/// 下一次讀登入狀態檔之前，使用者在客戶端登入了 `puuid`（寫出新的登入狀態檔 `blob`）
fn someone_signs_in_before_the_next_read(h: &H, blob: &'static [u8], puuid: &'static str, riot_id: &'static str) {
    let riot = h.riot.clone();
    h.riot.s().during_session_read.push(Box::new(move || riot.user_logs_in(blob, identity(puuid, riot_id))));
}

/// 下一次讀登入狀態檔之前，客戶端輪換 token：同一個帳號，檔案換成 `new`
fn token_rotates_before_the_next_read(
    h: &H,
    old: &'static [u8],
    new: &'static [u8],
    puuid: &'static str,
    riot_id: &'static str,
) {
    let riot = h.riot.clone();
    h.riot.s().during_session_read.push(Box::new(move || {
        let mut s = riot.s();
        s.sessions.insert(new.to_vec(), identity(puuid, riot_id));
        s.session_file = Some(new.to_vec());
        s.sessions.remove(old);
    }));
}

/// I9：「連結目前登入」看到客戶端登入 A、讀登入狀態檔之前使用者在客戶端登入了 B → 不能把 B 的檔存成 A 的
#[tokio::test]
async fn linking_while_the_client_signs_in_someone_else_does_not_save_their_login_file_as_the_record() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "Alpha", "riot_id": "Alpha#TW2" })).await;
    h.riot.register(b"blob-a", identity("puuid-a", "Alpha#TW2"));
    h.riot.sign_in_with(b"blob-a");
    someone_signs_in_before_the_next_read(&h, b"blob-b", "puuid-b", "Beta#TW2");
    let (status, v) = h.call("POST", "/api/link", Some(json!({ "account_id": a }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("換了帳號")
            && !v["error"].as_str().unwrap().contains("讀不到 Riot Client"),
        "{v}"
    );
    assert_saved_logins_consistent(&h);
    assert_eq!(h.account(&a).await["session"], Value::Null);
}

/// I9：切走前「順手更新上一個帳號的登入狀態」看到的是已驗證的 A，讀檔之前使用者在客戶端登入了 C → A 保存的登入不能換成 C 的檔
#[tokio::test]
async fn refreshing_the_previous_login_while_the_client_signs_in_someone_else_keeps_its_own_file() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    assert_eq!(h.switch(&a).await["stage"], "Done");
    someone_signs_in_before_the_next_read(&h, b"blob-c", "puuid-c", "Gamma#TW2");
    let job = h.switch(&b).await;
    assert_eq!(job["stage"], "Done", "the switch itself still goes through: {job}");
    assert_saved_logins_consistent(&h);
    // A 的快速登入還能用：切回去不用登入
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "Alpha's quick login was replaced by another account's file: {job}");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-a".as_slice()));
}

/// I9：設定快速登入時使用者登入了 E，保存讀檔之前又換成 C → 不把 C 的檔存成 E 的
#[tokio::test]
async fn enrolling_while_the_client_switches_to_someone_else_does_not_save_their_login_file() {
    let h = h();
    h.unlock().await;
    let e = h.create(json!({ "nickname": "Echo", "riot_id": "Echo#TW2" })).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": e }))).await;
    h.wait_stage("AwaitingUser").await;
    someone_signs_in_before_the_next_read(&h, b"blob-c", "puuid-c", "Gamma#TW2");
    h.riot.user_logs_in(b"blob-e", identity("puuid-e", "Echo#TW2"));
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Failed", "{job}");
    let msg = job["message"].as_str().unwrap();
    assert!(msg.contains("換了帳號") && !msg.contains("讀不到 Riot Client"), "{job}");
    assert_saved_logins_consistent(&h);
    assert_eq!(h.account(&e).await["session"], Value::Null);
}

/// I4：連結在切帳開始前送出、在切帳保存之前搬走了目標的登入 → 切帳不能再把同一個帳號存回目標，變成兩筆都有
#[tokio::test]
async fn a_link_that_moves_the_login_away_mid_switch_leaves_it_on_one_record() {
    let h = h();
    h.unlock().await;
    let t = h.linked("Tango", "puuid-t", b"blob-t").await;
    let r = h.create(json!({ "nickname": "Romeo", "login_name": "romeo-login" })).await;
    let (_, v) = h.call("POST", "/api/link", Some(json!({ "account_id": r }))).await;
    assert_eq!(v["confirm"]["kind"], "displace", "{v}");
    let confirmed = json!({ "displace": v["confirm"]["token"] });
    // 連結讀檔時（已過了「切帳進行中」的檢查）切帳開始，走「已是這個帳號」；切帳保存前讀檔時停住，等連結寫完
    let (to_link, link_waits) = std::sync::mpsc::channel::<()>();
    let (to_job, job_waits) = std::sync::mpsc::channel::<()>();
    let app = h.app.clone();
    let t2 = t.clone();
    h.riot.s().during_session_read.push(Box::new(move || {
        app.start_switch(&t2, lam::switch::SwitchConfirmed::default()).unwrap();
        link_waits.recv_timeout(Duration::from_secs(5)).unwrap();
    }));
    h.riot.s().during_session_read.push(Box::new(move || {
        to_link.send(()).unwrap();
        job_waits.recv_timeout(Duration::from_secs(5)).unwrap();
    }));
    let (status, v) = h.call("POST", "/api/link", Some(json!({ "account_id": r, "confirmed": confirmed }))).await;
    to_job.send(()).unwrap();
    assert_eq!(status, StatusCode::OK, "{v}");
    let job = h.wait_job().await;
    assert_saved_logins_consistent(&h);
    assert_eq!(h.account(&r).await["session"], "Linked", "the confirmed link keeps the login: {job}");
    assert_eq!(h.account(&t).await["session"], Value::Null, "{job}");
    assert_eq!(job["stage"], "Failed", "{job}");
    assert!(job["message"].as_str().unwrap().contains("Romeo"), "{job}");
}

/// 合法情況：客戶端沒換人時照常保存，包括讀檔的同時客戶端輪換 token（同一個帳號，存的是輪換後的檔）。
/// 涵蓋三個入口：連結、設定快速登入、切走前更新上一個帳號
#[tokio::test]
async fn the_client_refreshing_its_token_while_the_login_file_is_read_still_saves_the_login() {
    let h = h();
    h.unlock().await;
    // 連結
    let a = h.create(json!({ "nickname": "Alpha", "riot_id": "Alpha#TW2" })).await;
    h.riot.register(b"blob-a1", identity("puuid-a", "Alpha#TW2"));
    h.riot.sign_in_with(b"blob-a1");
    token_rotates_before_the_next_read(&h, b"blob-a1", b"blob-a2", "puuid-a", "Alpha#TW2");
    h.ok("POST", "/api/link", Some(json!({ "account_id": a }))).await;
    assert_eq!(saved_logins(&h), vec![(a.clone(), "puuid-a".to_string(), b"blob-a2".to_vec())]);
    // 切走前更新 A、設定快速登入 E：兩次讀檔都剛好輪換 token
    token_rotates_before_the_next_read(&h, b"blob-a2", b"blob-a3", "puuid-a", "Alpha#TW2");
    let e = h.create(json!({ "nickname": "Echo", "riot_id": "Echo#TW2" })).await;
    h.ok("POST", "/api/switch", Some(json!({ "account_id": e }))).await;
    h.wait_stage("AwaitingUser").await;
    token_rotates_before_the_next_read(&h, b"blob-e1", b"blob-e2", "puuid-e", "Echo#TW2");
    h.riot.user_logs_in(b"blob-e1", identity("puuid-e", "Echo#TW2"));
    assert_eq!(h.wait_job().await["stage"], "Done");
    assert_saved_logins_consistent(&h);
    let logins = saved_logins(&h);
    assert!(logins.contains(&(a.clone(), "puuid-a".to_string(), b"blob-a3".to_vec())), "{logins:?}");
    assert!(logins.contains(&(e.clone(), "puuid-e".to_string(), b"blob-e2".to_vec())), "{logins:?}");
    // 兩個都切得回去，不用登入
    assert_eq!(h.switch(&a).await["stage"], "Done");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-a3".as_slice()));
    assert_eq!(h.switch(&e).await["stage"], "Done");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-e2".as_slice()));
}

// ---- 客戶端讀不到登入者時切帳：先存下磁碟上較新的登入 ----

/// 關掉 Riot Client，登入狀態檔留在磁碟上
fn close_client(h: &H) {
    let mut s = h.riot.s();
    s.running = false;
    s.signed_in = None;
}

/// 切到 `id`，期間客戶端回報 `state`，直到它被關掉
async fn switch_while_unreadable(h: &H, id: &str, state: ClientState, restart_starting: bool) -> Value {
    h.riot.s().client_override = Some(state);
    h.riot.s().calls.clear();
    let riot = h.riot.clone();
    let watcher = std::thread::spawn(move || {
        for _ in 0..5000 {
            if riot.calls().contains(&"shutdown".to_string()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        riot.s().client_override = None;
    });
    let confirmed = lam::switch::SwitchConfirmed { restart_starting, ..Default::default() };
    h.app.start_switch(id, confirmed).unwrap();
    let job = h.wait_job().await;
    watcher.join().unwrap();
    job
}

/// 客戶端關著、只剩背景服務：切走再切回，都不用重新登入
#[tokio::test]
async fn a_login_refreshed_before_the_client_became_unreadable_is_saved_when_switching_away() {
    for state in [ClientState::NotRunning, ClientState::Background] {
        let h = h();
        h.unlock().await;
        let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
        let b = h.linked("Beta", "puuid-b", b"blob-b").await;
        assert_eq!(h.switch(&a).await["stage"], "Done");
        h.rotate(b"blob-a", b"blob-a2", "puuid-a", "Alpha#TW2");
        let job = switch_while_unreadable(&h, &b, state.clone(), false).await;
        assert_eq!(job["stage"], "Done", "{state:?}: {job}");
        let job = h.switch(&a).await;
        assert_eq!(job["stage"], "Done", "{state:?}: Alpha's newer login was overwritten: {job}");
        assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-a2".as_slice()));
        assert_saved_logins_consistent(&h);
    }
}

/// 卡在啟動中、使用者確認重開：卡住之前看到的較新登入照樣存
#[tokio::test]
async fn a_login_refreshed_before_the_client_got_stuck_is_saved_when_the_restart_is_confirmed() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    assert_eq!(h.switch(&a).await["stage"], "Done");
    h.rotate(b"blob-a", b"blob-a2", "puuid-a", "Alpha#TW2");
    h.ok("GET", "/api/status", None).await; // 背景監看看到輪換後登入的還是 A
    assert_eq!(switch_while_unreadable(&h, &b, ClientState::Starting, true).await["stage"], "Done");
    assert_eq!(h.switch(&a).await["stage"], "Done");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-a2".as_slice()));
}

/// 讀不到狀態的期間登出、登入成別人：那份檔不能存成 A 的。之後收成背景服務、關掉再切也一樣
#[tokio::test]
async fn a_login_file_that_changed_while_the_client_was_unreadable_is_not_saved() {
    for later in [ClientState::Starting, ClientState::Background, ClientState::NotRunning] {
        let h = h();
        h.unlock().await;
        let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
        let b = h.linked("Beta", "puuid-b", b"blob-b").await;
        assert_eq!(h.switch(&a).await["stage"], "Done");
        h.riot.s().client_override = Some(ClientState::Starting);
        h.ok("GET", "/api/status", None).await;
        h.riot.user_logs_in(b"blob-c", identity("puuid-c", "Gamma#TW2"));
        h.riot.s().client_override = Some(later.clone());
        h.ok("GET", "/api/status", None).await;
        let job = switch_while_unreadable(&h, &b, later.clone(), later == ClientState::Starting).await;
        assert_eq!(job["stage"], "Done", "{later:?}: {job}");
        assert_saved_logins_consistent(&h);
        let job = h.switch(&a).await;
        assert_eq!(job["stage"], "Done", "{later:?}: Alpha's login was replaced by another account's file: {job}");
    }
}

/// 客戶端關著的時候，別的切帳工具或手動複製換掉了檔案：不能存成 A 的
#[tokio::test]
async fn a_login_file_replaced_while_the_client_is_closed_is_not_saved() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    assert_eq!(h.switch(&a).await["stage"], "Done");
    close_client(&h);
    h.ok("GET", "/api/status", None).await;
    h.riot.register(b"blob-c", identity("puuid-c", "Gamma#TW2"));
    h.riot.s().session_file = Some(b"blob-c".to_vec());
    assert_eq!(h.switch(&b).await["stage"], "Done");
    assert_saved_logins_consistent(&h);
    assert_eq!(h.switch(&a).await["stage"], "Done");
}

/// 空的、寫到一半的、登出後剩的殼：比保存的小很多，不能換掉可用的登入
#[tokio::test]
async fn an_incomplete_login_file_does_not_replace_a_working_saved_login() {
    for file in [b"".as_slice(), b"blo", b"blob-\0\0\0\0\0"] {
        let h = h();
        h.unlock().await;
        let a = h.linked("Alpha", "puuid-a", b"blob-alpha").await;
        h.riot.s().session_file = Some(file.to_vec());
        close_client(&h);
        let job = h.switch(&a).await;
        assert_eq!(job["stage"], "Done", "{file:?}: {job}");
        assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-alpha".as_slice()));
    }
}

/// 關掉客戶端後切回同一個帳號：寫回去的是磁碟上較新的那份，不是保存的舊的
#[tokio::test]
async fn reopening_the_same_account_after_closing_the_client_keeps_its_newer_login() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.rotate(b"blob-a", b"blob-a2", "puuid-a", "Alpha#TW2");
    close_client(&h);
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-a2".as_slice()));
}

/// 看到過登入畫面（登出）之後，檔案不能再當成 A 的：使用者自己登入別的帳號、關掉客戶端，A 保存的登入不動
#[tokio::test]
async fn a_closed_login_file_is_not_saved_after_a_sign_out_was_seen() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    assert_eq!(h.switch(&a).await["stage"], "Done");
    h.riot.s().signed_in = None;
    h.ok("GET", "/api/status", None).await;
    h.riot.user_logs_in(b"blob-c", identity("puuid-c", "Gamma#TW2"));
    close_client(&h);
    assert_eq!(h.switch(&b).await["stage"], "Done");
    assert_saved_logins_consistent(&h);
    assert_eq!(h.switch(&a).await["stage"], "Done");
}

/// 重開助手後客戶端是關著的：檔案跟助手停掉前最後看到的是同一份才更新；變過的可能是別人的，不能存成 A 的
#[tokio::test]
async fn after_a_restart_a_closed_login_file_is_saved_only_if_it_did_not_change_while_away() {
    // 沒變：助手停掉前看到輪換過（例如整台電腦重開）
    let h1 = h();
    h1.unlock().await;
    let a = h1.linked("Alpha", "puuid-a", b"blob-a").await;
    h1.rotate(b"blob-a", b"blob-a2", "puuid-a", "Alpha#TW2");
    h1.ok("GET", "/api/status", None).await;
    let h1 = h1.restart(|_| {}).unwrap();
    close_client(&h1);
    h1.unlock().await;
    let job = h1.switch(&a).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h1.riot.s().session_file.as_deref(), Some(b"blob-a2".as_slice()));

    // 變過：助手沒在跑時有人登入 C 又關掉。時鐘不動，隔多近都一樣；看過、再重開一次助手也不能忘記
    let h2 = h();
    h2.unlock().await;
    let a = h2.linked("Alpha", "puuid-a", b"blob-a").await;
    let riot = h2.riot.clone();
    let h2 = h2
        .restart(|_| {
            riot.user_logs_in(b"blob-c", identity("puuid-c", "Gamma#TW2"));
            let mut s = riot.s();
            s.running = false;
            s.signed_in = None;
        })
        .unwrap();
    h2.ok("GET", "/api/status", None).await;
    let h2 = h2.restart(|_| {}).unwrap();
    h2.ok("GET", "/api/status", None).await;
    h2.unlock().await;
    let job = h2.switch(&a).await;
    assert_eq!(job["stage"], "Done", "Alpha's login was replaced by another account's file: {job}");
    assert_eq!(h2.riot.s().session_file.as_deref(), Some(b"blob-a".as_slice()));
    assert_saved_logins_consistent(&h2);
}

/// 客戶端開著、token 一直輪換時正常重開助手：今天的 daily 還是跟資料庫一樣，不會多存 restart 快照
#[tokio::test]
async fn token_refreshes_seen_by_the_watcher_do_not_leave_restart_snapshots() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    assert_eq!(h.switch(&a).await["stage"], "Done");
    h.create(json!({ "nickname": "Echo" })).await; // 今天的 daily 是最新的
    h.rotate(b"blob-a", b"blob-a2", "puuid-a", "Alpha#TW2");
    h.set_clock(T0 + 10 * 60_000);
    h.ok("GET", "/api/status", None).await;
    let h = h.restart(|_| {}).unwrap();
    h.unlock().await;
    h.create(json!({ "nickname": "Foxtrot" })).await;
    assert!(restart_snaps(&h).is_empty(), "{:?}", restart_snaps(&h));
}

// ---- C44 閘門退回（G44-1）與讀狀態失敗的說法 ----

/// 接下來第 n 次讀登入狀態檔（從 1 數）之前，客戶端的狀態 API 暫時讀不到（回 `state`）；有 `clear_after` 就在那之後恢復
fn state_blips_at_read(h: &H, n: usize, state: ClientState, clear_after: Option<Duration>) {
    for _ in 1..n {
        h.riot.s().during_session_read.push(Box::new(|| {}));
    }
    let riot = h.riot.clone();
    h.riot.s().during_session_read.push(Box::new(move || {
        riot.s().client_override = Some(state);
        if let Some(d) = clear_after {
            let riot = riot.clone();
            std::thread::spawn(move || {
                std::thread::sleep(d);
                riot.s().client_override = None;
            });
        }
    }));
}

/// 連結：讀完檔時客戶端狀態暫時讀不到 → 說「讀不到…（可能剛關閉或登出）」、不說「換了帳號」，沒有寫入；再按一次就連結
#[tokio::test]
async fn linking_when_the_client_state_blips_says_it_could_not_read_it_and_the_retry_links() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "Alpha", "riot_id": "Alpha#TW2" })).await;
    h.riot.register(b"blob-a", identity("puuid-a", "Alpha#TW2"));
    h.riot.sign_in_with(b"blob-a");
    state_blips_at_read(&h, 1, ClientState::Starting, None);
    let (status, v) = h.call("POST", "/api/link", Some(json!({ "account_id": a }))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    let msg = v["error"].as_str().unwrap();
    assert!(msg.contains("可能剛關閉或登出") && msg.contains("再試一次") && !msg.contains("換了帳號"), "{v}");
    assert_eq!(h.account(&a).await["session"], Value::Null);
    h.riot.s().client_override = None;
    h.ok("POST", "/api/link", Some(json!({ "account_id": a }))).await;
    assert_eq!(saved_logins(&h), vec![(a.clone(), "puuid-a".to_string(), b"blob-a".to_vec())]);
}

/// 切帳保存：快速登入切到 B 成功、保存讀檔後狀態暫時讀不到 → 這次回失敗並說「讀不到…（可能剛關閉或登出）」、不說「換了帳號」；
/// B 保存的登入沒被動到，再按一次走「已是這個帳號」成功，之後 A↔B 互切都不用登入
#[tokio::test]
async fn saving_a_switch_when_the_client_state_blips_says_it_could_not_read_it_and_keeps_both_quick_logins() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    assert_eq!(h.switch(&a).await["stage"], "Done");
    // 第 1 次讀是切走前更新 A，第 2 次是保存 B
    state_blips_at_read(&h, 2, ClientState::Starting, Some(Duration::from_millis(20)));
    let job = h.switch(&b).await;
    assert_eq!(job["stage"], "Failed", "{job}");
    let msg = job["message"].as_str().unwrap();
    assert!(msg.contains("可能剛關閉或登出") && msg.contains("再按一次重試") && !msg.contains("換了帳號"), "{job}");
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(h.account(&b).await["session"], "Linked");
    assert_eq!(h.switch(&b).await["stage"], "Done", "retry");
    for (id, blob) in [(&a, b"blob-a"), (&b, b"blob-b"), (&a, b"blob-a")] {
        assert_eq!(h.switch(id).await["stage"], "Done");
        assert_eq!(h.riot.s().session_file.as_deref(), Some(blob.as_slice()));
    }
    assert_saved_logins_consistent(&h);
}

/// 切走前更新：客戶端換了人與狀態暫時讀不到，日誌各說各的（換了人才說「換了帳號」）；兩種都跳過更新、切帳照樣成功，舊登入可用
#[tokio::test]
async fn skipping_the_refresh_before_switching_away_logs_whether_the_client_changed_or_could_not_be_read() {
    let path = shared_log();
    let h = h();
    h.unlock().await;
    let a = h.linked("Refresh甲", "puuid-a", b"blob-a").await;
    let b = h.linked("Refresh乙", "puuid-b", b"blob-b").await;
    // 狀態暫時讀不到：切走前更新 B 時
    state_blips_at_read(&h, 1, ClientState::Unknown("逾時".into()), Some(Duration::from_millis(20)));
    assert_eq!(h.switch(&a).await["stage"], "Done");
    tokio::time::sleep(Duration::from_millis(40)).await;
    // 換了人：切走前更新 A 時使用者登入了別的帳號
    someone_signs_in_before_the_next_read(&h, b"blob-c", "puuid-c", "Gamma#TW2");
    assert_eq!(h.switch(&b).await["stage"], "Done");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let line = |name: &str| text.lines().find(|l| l.contains("沒有更新") && l.contains(name)).unwrap_or("").to_string();
    // 日誌用紀錄編號指名（規格 v1.4）
    let (blip, changed) = (line(&b), line(&a));
    assert!(!text.contains("Refresh甲") && !text.contains("Refresh乙"), "{text}");
    assert!(blip.contains("可能剛關閉或登出") && !blip.contains("換了帳號"), "{text}");
    assert!(changed.contains("換了帳號") && !changed.contains("可能剛關閉或登出"), "{text}");
    // 兩筆的舊登入都沒被動到
    for (id, blob) in [(&a, b"blob-a"), (&b, b"blob-b")] {
        assert_eq!(h.switch(id).await["stage"], "Done");
        assert_eq!(h.riot.s().session_file.as_deref(), Some(blob.as_slice()));
    }
    assert_saved_logins_consistent(&h);
}

// ==== 第 8 輪方案 A＋J38 ====

/// 前一次執行寫的 daily 另存成的快照（`snap-<ms>-restart.db`），由舊到新
/// 重開前讓資料庫跟今天的 daily 不一樣（模擬當機回捲：daily 有、資料庫沒有的變更），重開後的第一次寫入才會另存 restart 快照。
/// 每次寫不同的值，連續幾次都會不一樣
fn diverge(dir: &std::path::Path) {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    sql(&dir.join("accounts.db"), &format!("INSERT OR REPLACE INTO meta (key, value) VALUES ('test_diverged', '{n}')"));
}

fn restart_snaps(h: &H) -> Vec<String> {
    h.backup_files().into_iter().filter(|f| f.ends_with("-restart.db")).collect()
}

/// r8 R8：當機回捲只丟掉既有帳號的編輯（剛設的密碼、備註），帳號 id 一樣：前一次執行的 daily 照樣另存，那份編輯在 restart 快照裡
#[tokio::test]
async fn an_edit_lost_in_a_crash_rollback_is_in_the_restart_snapshot() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "login_name": "acc0" })).await;
    let older = tempfile::tempdir().unwrap();
    std::fs::copy(h.dir.path().join("accounts.db"), older.path().join("accounts.db")).unwrap();
    h.ok("PUT", &format!("/api/accounts/{a}/password"), Some(json!({ "password": "pw-new" }))).await;
    h.ok("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "notes": "剛改的備註" }))).await;
    let h = h.restart(roll_back_to(older.path())).unwrap();
    assert_eq!(h.account(&a).await["has_password"], false, "the edit was rolled back");
    h.ok("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "notes": "回捲後" }))).await;
    let aside = restart_snaps(&h);
    assert_eq!(aside.len(), 1, "{:?}", h.backup_files());
    assert!(creds_in(&h, &aside[0])[&a].1, "the lost password is in the restart snapshot");
    h.unlock().await;
    h.clock.advance(1000);
    h.ok("POST", &format!("/api/backups/{}/restore", aside[0]), None).await;
    let v = h.account(&a).await;
    assert_eq!((v["has_password"].clone(), v["notes"].clone()), (json!(true), json!("剛改的備註")), "{v}");
    h.ok("POST", &format!("/api/accounts/{a}/copy"), Some(json!({ "field": "password" }))).await;
}

/// 合法情況：同一天回捲後重開很多次（每次都有寫入），每次多一份 restart 快照；最多留 10 份，留最新的
#[tokio::test]
async fn same_day_restarts_keep_at_most_ten_restart_snapshots_and_the_newest_ones() {
    let mut h = h();
    h.create(json!({ "login_name": "acc0" })).await;
    for i in 1..=12 {
        h = h.restart(diverge).unwrap();
        h.clock.advance(1000);
        h.create(json!({ "login_name": format!("acc{i}") })).await;
    }
    let aside = restart_snaps(&h);
    assert_eq!(aside.len(), 10, "{aside:?}");
    assert!(aside.iter().any(|s| daily_ids(&h, s).len() == 12), "the newest is kept");
    assert!(aside.iter().all(|s| daily_ids(&h, s).len() > 2), "the oldest ones go first");
    assert_eq!(backup_error(&h).await, Value::Null);
}

// ==== 方案 A 閘門退回（A-GATE 的 R-1～R-5）====

/// R-3（G-A5）：時鐘暫時跑快 4 天、那天重開兩次又調回來：當機回捲前的那份 restart 快照照樣在（最新的 3 份不論時間都留）
#[tokio::test]
async fn a_clock_running_four_days_fast_for_one_day_keeps_the_restart_snapshot() {
    let (h, _) = crash_rolled_back().await;
    h.create(json!({ "login_name": "new1" })).await;
    let s = restart_snaps(&h);
    assert_eq!(s.len(), 1);
    h.set_clock(T0 + 4 * DAY);
    let h = h.restart(|_| {}).unwrap();
    h.create(json!({ "login_name": "fast1" })).await;
    let h = h.restart(|_| {}).unwrap();
    h.create(json!({ "login_name": "fast2" })).await;
    h.set_clock(T0 + 60_000);
    assert!(restart_snaps(&h).contains(&s[0]), "the only copy of acc1..acc3 is gone: {:?}", h.backup_files());
}

// ---- 第 9 輪閘門退回（r9-GATE-BE）：Unsaved::drop 放回去、C7 部分讀取 ----

/// 永久刪除只刪助手自己的紀錄與金鑰，不碰 Riot Client 自己的登入狀態檔（那是客戶端的「保持登入」）：
/// 刪掉客戶端正登入著的 A，客戶端開著或關掉，檔案都照舊。之後用助手快速切到 B→C→B，B 的檔留著，切換照常不需要使用者登入
#[tokio::test]
async fn deleting_the_signed_in_account_leaves_the_client_login_alone_and_quick_switches_keep_working() {
    let h = h();
    h.unlock().await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    let c = h.linked("Gamma", "puuid-c", b"blob-c").await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().calls.clear();
    h.delete_for_good(&a).await;
    for _ in 0..3 {
        h.clock.advance(5000);
        h.app.tick();
    }
    assert!(h.riot.calls().is_empty(), "the client is not touched: {:?}", h.riot.calls());
    assert_eq!(h.riot.s().session_file.as_deref(), Some(&b"blob-a"[..]));
    h.riot.s().running = false;
    h.riot.s().signed_in = None;
    h.app.tick();
    assert_eq!(h.riot.s().session_file.as_deref(), Some(&b"blob-a"[..]), "the client's own login was cleared");
    for (id, blob) in [(&b, &b"blob-b"[..]), (&c, &b"blob-c"[..]), (&b, &b"blob-b"[..])] {
        let job = h.switch(id).await;
        assert_eq!(job["stage"], "Done", "{job}");
        h.app.tick();
        assert_eq!(h.riot.s().session_file.as_deref(), Some(blob));
    }
    h.riot.s().running = false;
    h.riot.s().signed_in = None;
    h.app.tick();
    assert_eq!(h.riot.s().session_file.as_deref(), Some(&b"blob-b"[..]), "B's login was deleted after closing");
    let job = h.switch(&c).await;
    assert_eq!(job["stage"], "Done", "{job}");
}

type AfterHook = Box<dyn FnOnce() + Send>;

/// 在 FakeRiot 外面包一層：`after` 掛鉤在 LoL 讀取回來之後、回給助手之前跑（不拿著 FakeRiot 的鎖，裡面可以再同步一次）
struct GateRiot {
    inner: Arc<FakeRiot>,
    after: std::sync::Mutex<Vec<(&'static str, AfterHook)>>,
}

impl GateRiot {
    fn hook(&self, method: &'static str, f: impl FnOnce() + Send + 'static) {
        self.after.lock().unwrap().push((method, Box::new(f)));
    }
    fn run(&self, method: &'static str) {
        let f = {
            let mut v = self.after.lock().unwrap();
            v.iter().position(|(m, _)| *m == method).map(|i| v.remove(i).1)
        };
        if let Some(f) = f {
            f();
        }
    }
}

impl lam::platform::RiotPlatform for GateRiot {
    fn client_state(&self) -> ClientState {
        self.inner.client_state()
    }
    fn league_state(&self) -> lam::platform::LeagueState {
        self.inner.league_state()
    }
    fn game_running(&self) -> bool {
        self.inner.game_running()
    }
    fn other_riot_game(&self) -> Option<String> {
        self.inner.other_riot_game()
    }
    fn shutdown(&self, timeout: Duration) -> Result<(), String> {
        self.inner.shutdown(timeout)
    }
    fn client_installed(&self) -> Result<(), String> {
        self.inner.client_installed()
    }
    fn read_session(&self) -> Result<Option<Vec<u8>>, String> {
        self.inner.read_session()
    }
    fn session_modified_at(&self) -> Option<i64> {
        self.inner.session_modified_at()
    }
    fn session_can_auto_login(&self) -> bool {
        self.inner.session_can_auto_login()
    }
    fn clean_session_leftovers(&self) {
        self.inner.clean_session_leftovers()
    }
    fn write_session(&self, blob: Option<&[u8]>) -> Result<(), String> {
        self.inner.write_session(blob)
    }
    fn launch_league(&self) -> Result<(), String> {
        self.inner.launch_league()
    }
    fn open_league(&self) -> Result<(), String> {
        self.inner.open_league()
    }
    fn league_patch(&self) -> lam::platform::LeaguePatch {
        self.inner.league_patch()
    }
    fn show_league(&self) -> Result<(), String> {
        self.inner.show_league()
    }
    fn ranked_stats_of(&self, puuid: &str) -> Result<lam::platform::FromLeague<lam::platform::RankedStats>, String> {
        self.inner.ranked_stats_of(puuid)
    }
    fn ranked_stats(&self) -> Result<lam::platform::FromLeague<lam::platform::RankedStats>, String> {
        let r = self.inner.ranked_stats();
        self.run("ranked_stats");
        r
    }
    fn account_status(&self) -> Result<lam::platform::FromLeague<lam::platform::AccountStatus>, String> {
        let r = self.inner.account_status();
        self.run("account_status");
        r
    }
    fn login_banned(&self) -> bool {
        let banned = self.inner.login_banned();
        self.run("login_banned");
        banned
    }
    fn default_persisted_settings(&self) -> Option<std::path::PathBuf> {
        self.inner.default_persisted_settings()
    }

    fn running_persisted_settings(&self) -> Option<std::path::PathBuf> {
        self.inner.running_persisted_settings()
    }

    fn game_settings(&self) -> Result<lam::platform::SettingsRead, String> {
        self.inner.game_settings()
    }

    fn patch_game_settings(
        &self,
        puuid: &str,
        kind: lam::platform::SettingsKind,
        body: &serde_json::Value,
    ) -> Result<(), lam::platform::PatchError> {
        self.inner.patch_game_settings(puuid, kind, body)
    }

    fn reload_game_settings(&self, puuid: &str) -> Result<(), lam::platform::PatchError> {
        self.inner.reload_game_settings(puuid)
    }

    fn voice_settings(&self) -> Result<lam::platform::FromLeague<lam::platform::VoiceSettings>, String> {
        self.inner.voice_settings()
    }

    fn patch_voice_settings(
        &self,
        puuid: &str,
        changes: &lam::platform::VoiceSettings,
    ) -> Result<(), lam::platform::PatchError> {
        self.inner.patch_voice_settings(puuid, changes)
    }
}

/// 用 `GateRiot` 的助手
fn hg() -> (H, Arc<GateRiot>) {
    let dir = tempfile::tempdir().unwrap();
    let riot = Arc::new(FakeRiot::default());
    let gate = Arc::new(GateRiot { inner: riot.clone(), after: std::sync::Mutex::new(Vec::new()) });
    let clock = Arc::new(FakeClock(AtomicI64::new(T0)));
    let mut d = deps(dir.path(), riot.clone(), clock.clone());
    d.riot = gate.clone();
    let app = App::new(d).unwrap();
    let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
    let token = app.redeem_bootstrap_code(&code).unwrap();
    let router = lam::api::router(app.clone(), PORT);
    (H { app, router, riot, clock, dir, token }, gate)
}

type Rank = Result<Option<lam::model::RankValue>, String>;

fn gold_rank(lp: i32) -> Rank {
    Ok(Some(lam::model::RankValue { tier: "GOLD".into(), division: Some("I".into()), lp, ..Default::default() }))
}

fn set_ranked(h: &H, solo: Rank, flex: Rank) {
    h.riot.s().ranked = Ok(lam::platform::RankedStats { solo, flex });
}

/// 閘門 C1：較早開始、兩項都讀到的那次最後才寫；中間較晚開始的那次只讀到一部分（另一部分失敗）先寫。
/// 較晚那次沒讀到的項目，照樣由較早那次寫進去（牌位的彈性、帳號狀態的英雄數），不整次丟掉；被跳過的項目回報 superseded
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_partial_read_does_not_drop_the_fields_an_earlier_complete_read_got() {
    let (h, gate) = hg();
    h.unlock().await;
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    set_ranked(&h, gold_rank(10), gold_rank(20));
    let (app, riot) = (h.app.clone(), h.riot.clone());
    gate.hook("ranked_stats", move || {
        riot.s().ranked = Ok(lam::platform::RankedStats { solo: gold_rank(11), flex: Err("彈性讀不到".into()) });
        lam::rank::sync_current(&app, true).unwrap();
    });
    let app = h.app.clone();
    let outer = tokio::task::spawn_blocking(move || lam::rank::sync_current(&app, false).unwrap()).await.unwrap();
    let acc = h.account(&id).await;
    assert!(outer.solo_ok && outer.flex_ok && outer.superseded, "{outer:?}");
    h.riot.s().status = Ok(lam::fakes::status());
    let (app, riot) = (h.app.clone(), h.riot.clone());
    gate.hook("account_status", move || {
        let mut st = lam::fakes::status();
        st.champions = Err("英雄還沒載入".into());
        riot.s().status = Ok(st);
        lam::status::sync_current(&app, true).unwrap();
    });
    let app = h.app.clone();
    let outer_s = tokio::task::spawn_blocking(move || lam::status::sync_current(&app, false).unwrap()).await.unwrap();
    let acc2 = h.account(&id).await;
    assert!(outer_s.ok && outer_s.superseded, "{outer_s:?}");
    assert_eq!(acc["rank_solo"]["lp"], 11, "the newer solo read was overwritten: {acc}");
    assert_eq!(acc["rank_flex"]["lp"], 20, "the earlier complete read's flex was dropped: {acc}");
    assert_eq!(acc["rank_flex"]["last_error"], Value::Null, "{acc}");
    assert_eq!(acc2["status"]["champions"], 40, "the earlier complete read's champions were dropped: {acc2}");
    assert_eq!(acc2["status"]["last_error"], Value::Null, "{acc2}");
}

#[tokio::test]
async fn a_newer_login_ban_preserves_the_rank_explanation_against_an_older_404() {
    let (h, gate) = hg();
    h.unlock().await;
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    {
        let mut riot = h.riot.s();
        riot.league = lam::platform::LeagueState::Phase("Lobby".into());
        riot.ranked = Err("召喚師資料回應 404".into());
    }
    let (app, riot) = (h.app.clone(), h.riot.clone());
    gate.hook("login_banned", move || {
        riot.s().league_login_banned = true;
        assert!(lam::rank::sync_current(&app, false).unwrap().banned);
    });

    let older = lam::rank::sync_current(&h.app, true).unwrap();
    let account = h.account(&id).await;
    for field in ["rank_solo", "rank_flex"] {
        let error = &account[field]["last_error"]["message"];
        assert!(error.as_str().is_some_and(|message| message.contains("停權")), "{field}: {error}");
    }
    assert!(older.superseded);
}

#[tokio::test]
async fn a_superseded_login_ban_preserves_the_newer_status_error() {
    let (h, gate) = hg();
    h.unlock().await;
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    {
        let mut riot = h.riot.s();
        riot.league = lam::platform::LeagueState::Phase("Lobby".into());
        riot.status = Err("召喚師資料回應 404".into());
        riot.league_login_banned = true;
    }
    let (app, riot) = (h.app.clone(), h.riot.clone());
    gate.hook("login_banned", move || {
        let mut status = lam::fakes::status();
        status.wallet = Err("錢包還沒載入".into());
        riot.s().status = Ok(status);
        let newer = lam::status::sync_current(&app, true).unwrap();
        assert!(!newer.ok && !newer.banned);
    });

    let older = lam::status::sync_current(&h.app, true).unwrap();
    let status = &h.account(&id).await["status"];
    assert!(older.superseded);
    assert_eq!(status["banned"], false);
    assert!(
        status["last_error"]["message"].as_str().is_some_and(|message| message.contains("RP：錢包還沒載入")),
        "{status}"
    );
}

/// 規格 v1.4：停權、聊天限制、排位限制、行為警告各自記「上次讀到」的時間。這次沒讀到的那項保留它自己較早的時間，
/// 不跟著整份快照的讀取時間往後挪（畫面才不會把舊的限制說成剛讀到的）
#[tokio::test]
async fn each_penalty_keeps_its_own_read_time() {
    let h = h();
    h.unlock().await;
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().league = lam::platform::LeagueState::Phase("Lobby".into());
    let mut st = lam::fakes::status();
    st.ranked_restricted = Ok(true);
    h.riot.s().status = Ok(st);
    let app = h.app.clone();
    tokio::task::spawn_blocking(move || lam::status::sync_current(&app, true).unwrap()).await.unwrap();
    let first = h.account(&id).await["status"].clone();
    let t1 = first["read_at"]["ranked_restricted"].as_i64().expect("read time recorded");
    assert_eq!(first["read_at"]["banned"].as_i64(), Some(t1));

    h.set_clock(t1 + DAY);
    let mut st = lam::fakes::status();
    st.ranked_restricted = Err("限制讀不到".into());
    h.riot.s().status = Ok(st);
    let app = h.app.clone();
    tokio::task::spawn_blocking(move || lam::status::sync_current(&app, true).unwrap()).await.unwrap();
    let second = h.account(&id).await["status"].clone();
    assert_eq!(second["ranked_restricted"], true, "old value kept");
    assert_eq!(
        second["read_at"]["ranked_restricted"].as_i64(),
        Some(t1),
        "not read this time: keeps its own older time"
    );
    assert_eq!(second["read_at"]["banned"].as_i64(), Some(t1 + DAY));
    assert_eq!(second["synced_at"].as_i64(), Some(t1 + DAY));
}

/// 聊天限制的到期時間、警告卡的處罰內容跟著各自那一項走：那一項讀到才換，沒讀到就留著上次的；限制解除後細節一起清掉
#[tokio::test]
async fn penalty_details_follow_the_item_they_belong_to() {
    let h = h();
    h.unlock().await;
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().league = lam::platform::LeagueState::Phase("Lobby".into());
    let sync = |st: lam::platform::AccountStatus| {
        h.riot.s().status = Ok(st);
        let app = h.app.clone();
        tokio::task::spawn_blocking(move || lam::status::sync_current(&app, true).unwrap())
    };
    let until = T0 + 7 * DAY;
    let penalty = lam::model::Penalty {
        kind: "TEXT_CHAT_RESTRICTION".into(),
        category: Some("INAPPROPRIATE_TEXT".into()),
        at: Some(T0),
        until: Some(until),
        ..Default::default()
    };
    let mut st = lam::fakes::status();
    st.chat = Ok(lam::platform::ChatLimit { until: Some(until), games: None });
    st.warnings = Ok(lam::platform::Warnings { kinds: vec!["INAPPROPRIATE_TEXT".into()], penalties: vec![penalty] });
    sync(st).await.unwrap();
    let first = h.account(&id).await["status"].clone();
    assert_eq!(first["chat_until"].as_i64(), Some(until), "{first}");
    assert_eq!(first["penalties"][0]["kind"], "TEXT_CHAT_RESTRICTION", "{first}");
    assert_eq!(first["penalties"][0]["until"].as_i64(), Some(until), "{first}");

    // 這次兩項都沒讀到：細節留著上次的，不換成這次（讀不到時是空的）的
    let mut st = lam::fakes::status();
    st.chat = Err("還沒載入".into());
    st.warnings = Err("還沒載入".into());
    sync(st).await.unwrap();
    let second = h.account(&id).await["status"].clone();
    assert_eq!(second["chat_restricted"], true);
    assert_eq!(second["chat_until"].as_i64(), Some(until), "{second}");
    assert_eq!(second["penalties"].as_array().map(Vec::len), Some(1), "{second}");

    // 限制解除、卡片沒了：細節跟著清掉
    let mut st = lam::fakes::status();
    st.warnings = Ok(lam::platform::Warnings::default());
    sync(st).await.unwrap();
    let third = h.account(&id).await["status"].clone();
    assert_eq!(third["chat_restricted"], false);
    assert_eq!(third["chat_until"], Value::Null, "{third}");
    assert_eq!(third["penalties"].as_array().map(Vec::len), Some(0), "{third}");
}

/// D1：舊的帳號狀態錯誤，在每一項都已經有新讀到的值之後要清掉。
/// 這次沒讀到的項目剛好都被較晚那次讀到（superseded），其他項目這次讀到：每一項都是新的，舊錯誤不該留著
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_status_error_clears_once_every_field_has_a_fresh_value() {
    let (h, gate) = hg();
    h.unlock().await;
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    // 先有一筆舊錯誤（LoL 開著時讀不到才算真的失敗）
    h.riot.s().league = lam::platform::LeagueState::Phase("Lobby".into());
    h.riot.s().status = Err("客戶端還沒好".into());
    let app = h.app.clone();
    tokio::task::spawn_blocking(move || lam::status::sync_current(&app, true).unwrap()).await.unwrap();
    assert_ne!(h.account(&id).await["status"]["last_error"], Value::Null, "setup: an old error is recorded");
    // 這次：英雄數沒讀到；讀的當中較晚的一次只讀到英雄數（其他沒讀到，而且它不記錯誤）
    let mut st = lam::fakes::status();
    st.champions = Err("英雄還沒載入".into());
    h.riot.s().status = Ok(st);
    let (app, riot) = (h.app.clone(), h.riot.clone());
    gate.hook("account_status", move || {
        let only_champions = lam::platform::AccountStatus {
            level: Err("x".into()),
            wallet: Err("x".into()),
            champions: Ok(40),
            skins: Err("x".into()),
            honor_level: Err("x".into()),
            banned: Err("x".into()),
            chat: Err("x".into()),
            ranked_restricted: Err("x".into()),
            warnings: Err("x".into()),
        };
        riot.s().status = Ok(only_champions);
        lam::status::sync_current(&app, false).unwrap();
    });
    let app = h.app.clone();
    tokio::task::spawn_blocking(move || lam::status::sync_current(&app, true).unwrap()).await.unwrap();
    let acc = h.account(&id).await;
    assert_eq!(acc["status"]["champions"], 40, "{acc}");
    assert_eq!(acc["status"]["last_error"], Value::Null, "every field is fresh now, the old error must go: {acc}");
}

/// 閘門 C2（合法情況）：成功寫入之後下一次同步失敗（最後一次嘗試，要記錯誤）：錯誤照樣記下、舊值留著；再成功一次，錯誤清掉、值更新
#[tokio::test]
async fn an_error_after_a_successful_sync_is_recorded_and_a_later_success_clears_it() {
    let h = h();
    h.unlock().await;
    // 讀不到時 LoL 開著（LoL 沒開時讀不到不記錯誤）
    h.riot.s().league = lam::platform::LeagueState::Phase("Lobby".into());
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    set_ranked(&h, gold_rank(10), gold_rank(20));
    h.riot.s().status = Ok(lam::fakes::status());
    lam::rank::sync_current(&h.app, true).unwrap();
    lam::status::sync_current(&h.app, true).unwrap();
    h.riot.s().ranked = Err("LoL 沒回應".into());
    h.riot.s().status = Err("LoL 沒回應".into());
    lam::rank::sync_current(&h.app, true).unwrap();
    lam::status::sync_current(&h.app, true).unwrap();
    let acc = h.account(&id).await;
    assert!(acc["rank_solo"]["last_error"].is_object() && acc["status"]["last_error"].is_object(), "{acc}");
    assert_eq!(acc["rank_solo"]["lp"], 10);
    set_ranked(&h, gold_rank(30), gold_rank(40));
    h.riot.s().status = Ok(lam::fakes::status());
    lam::rank::sync_current(&h.app, true).unwrap();
    lam::status::sync_current(&h.app, true).unwrap();
    let acc = h.account(&id).await;
    assert_eq!((acc["rank_solo"]["lp"].as_i64(), acc["rank_flex"]["lp"].as_i64()), (Some(30), Some(40)), "{acc}");
    assert!(acc["rank_solo"]["last_error"].is_null() && acc["status"]["last_error"].is_null(), "{acc}");
}

/// LoL 沒開時讀不到牌位與帳號狀態是預期的（切過去馬上關掉 LoL、重試還沒做完），不是讀取失敗：不記錯誤，
/// 否則那筆會一直掛著紅字到下次登入它。LoL 開著卻讀不到（Unknown 或在大廳）照樣記
#[tokio::test]
async fn read_failures_while_league_is_closed_are_not_recorded() {
    use lam::platform::LeagueState;
    let h = h();
    h.unlock().await;
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    set_ranked(&h, gold_rank(10), gold_rank(20));
    h.riot.s().status = Ok(lam::fakes::status());
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    lam::rank::sync_current(&h.app, true).unwrap();
    lam::status::sync_current(&h.app, true).unwrap();
    h.riot.s().league = LeagueState::NotRunning;
    h.riot.s().ranked = Err("找不到 LoL 的 lockfile".into());
    h.riot.s().status = Err("找不到 LoL 的 lockfile".into());
    let rank = lam::rank::sync_current(&h.app, true).unwrap();
    let status = lam::status::sync_current(&h.app, true).unwrap();
    assert!(!rank.solo_ok && !status.ok, "the caller still learns the read failed: {rank:?} {status:?}");
    let acc = h.account(&id).await;
    assert!(acc["rank_solo"]["last_error"].is_null() && acc["rank_flex"]["last_error"].is_null(), "{acc}");
    assert!(acc["status"]["last_error"].is_null(), "{acc}");
    assert_eq!(acc["rank_solo"]["lp"], 10, "old value kept");
    for league in [LeagueState::Unknown("剛啟動".into()), LeagueState::Phase("Lobby".into())] {
        h.riot.s().league = league.clone();
        lam::rank::sync_current(&h.app, true).unwrap();
        lam::status::sync_current(&h.app, true).unwrap();
        let acc = h.account(&id).await;
        assert!(
            acc["rank_solo"]["last_error"].is_object() && acc["status"]["last_error"].is_object(),
            "{league:?}: {acc}"
        );
    }
}

/// 讀的時候 LoL 還開著、讀不到之後 LoL 才關（例如逾時後當掉）：是真的讀取失敗，照樣記。
/// 看的是讀之前 LoL 開著沒，不是讀完之後
#[tokio::test]
async fn a_read_that_fails_while_league_is_open_is_recorded_even_if_league_then_closes() {
    use lam::platform::LeagueState;
    let h = h();
    h.unlock().await;
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    h.riot.s().ranked = Err("讀取逾時".into());
    h.riot.s().status = Err("讀取逾時".into());
    let close = |s: &mut lam::fakes::FakeRiotState| s.league = LeagueState::NotRunning;
    h.riot.s().during_league_read = Some(Box::new(close));
    lam::rank::sync_current(&h.app, true).unwrap();
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    h.riot.s().during_league_read = Some(Box::new(close));
    lam::status::sync_current(&h.app, true).unwrap();
    let acc = h.account(&id).await;
    assert_eq!(acc["rank_solo"]["last_error"]["message"], "讀取逾時", "{acc}");
    assert!(acc["status"]["last_error"].is_object(), "{acc}");
}

/// LoL 關閉途中讀（2026-12-14 實機）：LoL 先刪 lockfile、程序晚一點才結束，所以讀之前看 LoL 還在、讀的時候找不到 lockfile。
/// 跟讀之前就沒開一樣不記，不然賽後重試的最後一次碰上，紅字就掛到下次登入它。LoL 一直沒結束的照記（見上面的 Lobby 那段）
#[tokio::test]
async fn a_read_that_finds_no_lockfile_while_league_is_closing_is_not_recorded() {
    use lam::platform::{LeagueState, NO_LEAGUE_LOCKFILE};
    let h = h();
    h.unlock().await;
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    set_ranked(&h, gold_rank(10), gold_rank(20));
    h.riot.s().status = Ok(lam::fakes::status());
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    lam::rank::sync_current(&h.app, true).unwrap();
    lam::status::sync_current(&h.app, true).unwrap();
    h.riot.s().ranked = Err(NO_LEAGUE_LOCKFILE.into());
    h.riot.s().status = Err(NO_LEAGUE_LOCKFILE.into());
    // 讀的途中 lockfile 已經沒了，程序過 50 ms 才結束
    let closes_soon = |riot: Arc<FakeRiot>| -> lam::fakes::LeagueReadHook {
        Box::new(move |_| {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                riot.s().league = LeagueState::NotRunning;
            });
        })
    };
    h.riot.s().during_league_read = Some(closes_soon(h.riot.clone()));
    let rank = lam::rank::sync_current(&h.app, true).unwrap();
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    h.riot.s().during_league_read = Some(closes_soon(h.riot.clone()));
    let status = lam::status::sync_current(&h.app, true).unwrap();
    assert!(!rank.solo_ok && !status.ok, "the caller still learns the read failed: {rank:?} {status:?}");
    let acc = h.account(&id).await;
    assert!(acc["rank_solo"]["last_error"].is_null() && acc["rank_flex"]["last_error"].is_null(), "{acc}");
    assert!(acc["status"]["last_error"].is_null(), "{acc}");
    assert_eq!(acc["rank_solo"]["lp"], 10, "old value kept");
}

/// 讀之前 LoL 還在、讀的時候程序已經結束（讀自己再看一次時回「LoL 客戶端沒有開啟」）：也是關閉途中，不記
#[tokio::test]
async fn a_read_that_finds_league_already_gone_is_not_recorded() {
    use lam::platform::{LEAGUE_NOT_RUNNING, LeagueState};
    let h = h();
    h.unlock().await;
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    h.riot.s().ranked = Err(LEAGUE_NOT_RUNNING.into());
    h.riot.s().status = Err(LEAGUE_NOT_RUNNING.into());
    let close = |s: &mut lam::fakes::FakeRiotState| s.league = LeagueState::NotRunning;
    h.riot.s().during_league_read = Some(Box::new(close));
    lam::rank::sync_current(&h.app, true).unwrap();
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    h.riot.s().during_league_read = Some(Box::new(close));
    lam::status::sync_current(&h.app, true).unwrap();
    let acc = h.account(&id).await;
    assert!(acc["rank_solo"]["last_error"].is_null() && acc["status"]["last_error"].is_null(), "{acc}");
}

/// LoL 剛啟動、還沒寫 lockfile（讀之前就沒有 lockfile）：不是關閉途中，不等 LoL 結束，直接記。
/// 原本牌位、帳號狀態各等一輪 `shutdown`，按「立即更新」要卡上半分鐘
#[tokio::test]
async fn no_lockfile_before_the_read_does_not_wait_for_league_to_close() {
    use lam::platform::{LeagueState, NO_LEAGUE_LOCKFILE};
    let h = h_timed(Timing { shutdown: Duration::from_secs(5), ..fast_timing() });
    h.unlock().await;
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.riot.s().league = LeagueState::Unknown(NO_LEAGUE_LOCKFILE.into());
    h.riot.s().ranked = Err(NO_LEAGUE_LOCKFILE.into());
    h.riot.s().status = Err(NO_LEAGUE_LOCKFILE.into());
    let started = std::time::Instant::now();
    h.ok("POST", "/api/sync", None).await;
    // shutdown 設為 5 秒：如果卡去等 LoL 關閉會遠超過 3 秒，同時保留足夠餘裕給忙碌的 CI 機器
    assert!(started.elapsed() < std::time::Duration::from_secs(3), "waited {:?}", started.elapsed());
    let acc = h.account(&id).await;
    assert!(acc["rank_solo"]["last_error"].is_object() && acc["status"]["last_error"].is_object(), "{acc}");
}

/// 閘門 C3（合法情況）：重開之後序號從頭算（只在記憶體）：重開前寫過的值，重開後的同步照樣蓋上新的
#[tokio::test]
async fn syncs_after_a_restart_keep_writing_new_values() {
    let h = h();
    h.unlock().await;
    let id = h.linked("Alpha", "puuid-a", b"blob-a").await;
    for i in 0..5 {
        set_ranked(&h, gold_rank(i), gold_rank(i));
        lam::rank::sync_current(&h.app, true).unwrap();
    }
    let h = h.restart(|_| {}).unwrap();
    h.unlock().await;
    set_ranked(&h, gold_rank(77), gold_rank(78));
    let o = lam::rank::sync_current(&h.app, true).unwrap();
    assert!(o.changed, "{o:?}");
    let acc = h.account(&id).await;
    assert_eq!((acc["rank_solo"]["lp"].as_i64(), acc["rank_flex"]["lp"].as_i64()), (Some(77), Some(78)));
}

// ---- 界面批次（2026-11-04）：LoL 開著、遊戲中鎖、關掉遊戲本體後確認再切、設定、更新時間 ----

/// 合法情況：LoL 沒開時一般切帳照常（關客戶端、還原、啟動、開 LoL），不用確認
#[tokio::test]
async fn a_normal_switch_with_lol_closed_still_works() {
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().calls.clear();
    let job = h.switch(&b).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.riot.calls(), ["shutdown", "write", "launch", "open"]);
    assert_eq!(h.riot.s().signed_in.as_ref().unwrap().puuid, "puuid-b");
}

/// 合法情況：大廳、主畫面、結算畫面（LoL 開著、不在對局）切到別的號照常，不用確認
#[tokio::test]
async fn switching_from_the_lobby_or_home_screen_still_works() {
    use lam::platform::LeagueState;
    for phase in ["Lobby", "None", "EndOfGame"] {
        let h = h();
        h.unlock().await;
        let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
        let b = h.linked("Beta", "puuid-b", b"blob-b").await;
        h.riot.sign_in_with(b"blob-a");
        h.riot.s().league = LeagueState::Phase(phase.into());
        let job = h.switch(&b).await;
        assert_eq!(job["stage"], "Done", "{phase}: {job}");
        assert_eq!(h.riot.s().signed_in.as_ref().unwrap().puuid, "puuid-b", "{phase}");
    }
}

/// 合法情況：還沒保存登入、靠名稱認出是目前登入的那筆（設定快速登入），LoL 開著也照樣保存登入；不關客戶端、不再開 LoL
#[tokio::test]
async fn enrolling_the_signed_in_account_by_name_still_saves_its_login_while_lol_is_open() {
    use lam::platform::LeagueState;
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "Alpha", "riot_id": "Alpha#TW2" })).await;
    h.riot.register(b"blob-a", identity("puuid-a", "Alpha#TW2"));
    h.riot.sign_in_with(b"blob-a");
    {
        let mut s = h.riot.s();
        s.league = LeagueState::Phase("Lobby".into());
        s.calls.clear();
    }
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert!(job["message"].as_str().unwrap().contains("LoL 已經開著"), "{job}");
    assert_eq!(h.account(&a).await["session"], "Linked");
    assert!(h.riot.calls().is_empty(), "the client is not touched: {:?}", h.riot.calls());
}

/// 畫面用的訊號：LoL 開著（讀不到 phase 也算）、遊戲本體在跑，背景監看看到就寫進狀態
#[tokio::test]
async fn status_tells_lol_open_and_game_running_apart_from_the_phase() {
    use lam::platform::LeagueState;
    let h = h();
    let cases = [
        (LeagueState::NotRunning, false, false, false),
        (LeagueState::Unknown("剛啟動".into()), false, true, false),
        (LeagueState::Phase("Lobby".into()), false, true, false),
        (LeagueState::Phase("InProgress".into()), false, true, false),
        (LeagueState::Phase("Reconnect".into()), true, true, true),
    ];
    for (league, game, open, running) in cases {
        {
            let mut s = h.riot.s();
            s.league = league.clone();
            s.game_running = game;
        }
        lam::rank::game_tick(&h.app);
        let st = h.ok("GET", "/api/status", None).await;
        assert_eq!(
            (st["league_open"].as_bool(), st["game_running"].as_bool()),
            (Some(open), Some(running)),
            "{league:?}"
        );
    }
    // 遊戲本體在跑時 phase 一律是對局中（跟正式版一樣不問 LCU）
    assert_eq!(h.ok("GET", "/api/status", None).await["league_phase"], "InProgress");
}

/// 遊戲本體已經關掉、對局還沒結束：不確認就擋（說明對局還沒結束），確認了就照常切過去
#[tokio::test]
async fn a_closed_game_with_an_unfinished_match_switches_only_after_confirmation() {
    use lam::platform::LeagueState;
    for phase in ["InProgress", "Reconnect", "WaitingForStats"] {
        let h = h();
        h.unlock().await;
        let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
        let b = h.linked("Beta", "puuid-b", b"blob-b").await;
        h.riot.sign_in_with(b"blob-a");
        {
            let mut s = h.riot.s();
            s.league = LeagueState::Phase(phase.into());
            s.calls.clear();
        }
        let job = h.switch(&b).await;
        assert_eq!(job["stage"], "Blocked", "{phase}: {job}");
        assert!(job["message"].as_str().unwrap().contains("對局還沒結束"), "{phase}: {job}");
        assert!(h.riot.calls().is_empty(), "{phase}: the client is not touched");
        h.ok("POST", "/api/switch", Some(json!({ "account_id": b, "confirm_unfinished_game": true }))).await;
        let job = h.wait_job().await;
        assert_eq!(job["stage"], "Done", "{phase}: {job}");
        assert_eq!(h.riot.s().signed_in.as_ref().unwrap().puuid, "puuid-b", "{phase}");
    }
}

/// 確認過也不行的：遊戲本體還開著（真的在對局中），或排隊、選角、Clash 報到等會打斷別人的階段
#[tokio::test]
async fn the_unfinished_game_override_is_refused_while_the_game_runs_or_outside_a_match() {
    use lam::platform::LeagueState;
    let h = h();
    h.unlock().await;
    let _a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.sign_in_with(b"blob-a");
    h.riot.s().calls.clear();
    let confirmed = json!({ "account_id": b, "confirm_unfinished_game": true });
    h.riot.s().game_running = true;
    for phase in ["InProgress", "Reconnect", "Lobby"] {
        h.riot.s().league = LeagueState::Phase(phase.into());
        h.ok("POST", "/api/switch", Some(confirmed.clone())).await;
        let job = h.wait_job().await;
        assert_eq!(
            (job["stage"].as_str(), job["message"].as_str()),
            (Some("Blocked"), Some("對局中，現在不能切換帳號")),
            "{phase}"
        );
    }
    h.riot.s().game_running = false;
    for phase in ["Matchmaking", "ReadyCheck", "ChampSelect", "GameStart", "CheckedIntoTournament"] {
        h.riot.s().league = LeagueState::Phase(phase.into());
        h.ok("POST", "/api/switch", Some(confirmed.clone())).await;
        let job = h.wait_job().await;
        assert_eq!(job["stage"], "Blocked", "{phase}: {job}");
        assert!(job["message"].as_str().unwrap().contains("不能切換"), "{phase}: {job}");
    }
    assert!(h.riot.calls().is_empty(), "the client was never touched");
}

/// 確認過「對局還沒結束」之後、關客戶端之前，使用者又重新連線回遊戲：遊戲本體開著就不關客戶端
#[tokio::test]
async fn the_unfinished_game_override_is_rechecked_before_closing_the_client() {
    use lam::platform::LeagueState;
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    // 切到 A：之後切走前會讀一次 A 的登入狀態檔（在檢查 phase 之後、關客戶端之前）
    assert_eq!(h.switch(&a).await["stage"], "Done");
    h.riot.s().league = LeagueState::Phase("Reconnect".into());
    let riot = h.riot.clone();
    h.riot.s().during_session_read.push(Box::new(move || riot.s().game_running = true));
    h.riot.s().calls.clear();
    h.ok("POST", "/api/switch", Some(json!({ "account_id": b, "confirm_unfinished_game": true }))).await;
    let job = h.wait_job().await;
    assert_eq!(job["stage"], "Blocked", "{job}");
    assert!(!h.riot.calls().contains(&"shutdown".to_string()), "{:?}", h.riot.calls());
}

/// 戰績網站的設定存在資料庫（換瀏覽器也在），改了會通知其他分頁；只收短的小寫 id，清空就回到預設
#[tokio::test]
async fn the_match_history_site_setting_is_stored_and_validated() {
    let h = h();
    assert!(h.ok("GET", "/api/status", None).await["match_history_site"].is_null());
    let mut events = h.app.subscribe();
    let v = h.ok("PUT", "/api/settings", Some(json!({ "match_history_site": "deeplol" }))).await;
    assert_eq!(v["match_history_site"], "deeplol");
    assert!(matches!(events.try_recv(), Ok(lam::app::Event::Status)));
    assert_eq!(h.ok("GET", "/api/status", None).await["match_history_site"], "deeplol");
    let long = "x".repeat(40);
    for bad in ["OP.GG", "a b", "<x>", long.as_str()] {
        let (status, _) = h.call("PUT", "/api/settings", Some(json!({ "match_history_site": bad }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(h.ok("GET", "/api/status", None).await["match_history_site"], "deeplol", "a bad value is not stored");
    h.ok("PUT", "/api/settings", Some(json!({ "match_history_site": null }))).await;
    assert!(h.ok("GET", "/api/status", None).await["match_history_site"].is_null());
}

/// 畫面靠每筆的 updated_at 丟掉晚到的舊回應（CDX8-2）：每個會改帳號的入口回傳的那筆，updated_at 都是這次寫入的時間
#[tokio::test]
async fn every_account_mutation_returns_a_newer_updated_at() {
    let h = h();
    h.unlock().await;
    let a = h.create(json!({ "nickname": "Alpha", "riot_id": "Alpha#TW2", "login_name": "la" })).await;
    h.riot.register(b"blob-a", identity("puuid-a", "Alpha#TW2"));
    h.riot.sign_in_with(b"blob-a");
    let mut last = h.account(&a).await["updated_at"].as_i64().unwrap();
    let steps: Vec<(&str, String, Value)> = vec![
        ("PATCH", format!("/api/accounts/{a}"), json!({ "pinned": true })),
        ("PATCH", format!("/api/accounts/{a}"), json!({ "notes": "n1" })),
        ("PUT", format!("/api/accounts/{a}/password"), json!({ "password": "pw" })),
        ("PUT", format!("/api/accounts/{a}/password"), json!({ "password": null })),
        ("POST", "/api/link".to_string(), json!({ "account_id": a })),
        ("POST", format!("/api/accounts/{a}/lifecycle"), json!({ "to": "Archived" })),
        ("POST", format!("/api/accounts/{a}/lifecycle"), json!({ "to": "Active" })),
    ];
    for (method, path, body) in steps {
        h.clock.advance(1);
        let v = h.ok(method, &path, Some(body.clone())).await;
        let now = v["updated_at"].as_i64().unwrap();
        assert!(now > last, "{method} {path} {body}: {now} <= {last}");
        last = now;
    }
}

// ---- 一次性遷移：清掉舊版前端自動填的 OP.GG 連結 ----

/// 還原要忠實帶回備份當時的內容，連跟自動產生的一樣的自訂戰績連結也照樣帶回
#[tokio::test]
async fn restoring_a_backup_keeps_its_op_gg_links_as_they_were() {
    let h = h();
    h.unlock().await;
    let a = h
        .create(json!({ "nickname": "tw", "riot_id": "Alpha#TW2", "region": "TW2",
        "opgg_url": "https://op.gg/lol/summoners/tw/Alpha-TW2" }))
        .await;
    let h = h.restart(|_| {}).unwrap();
    assert_eq!(h.account(&a).await["opgg_url"], "https://op.gg/lol/summoners/tw/Alpha-TW2");
    h.unlock().await;
    // 匯入前快照：這時的內容（含這個連結）
    h.ok("POST", "/api/import", Some(json!({ "text": "imp,login-imp,pw-imp,,TW2," }))).await;
    let list = h.ok("GET", "/api/backups", None).await;
    let name = list.as_array().unwrap().iter().find(|b| b["label"] == "before-import").expect("snapshot")["name"]
        .as_str()
        .unwrap()
        .to_string();
    h.ok("PATCH", &format!("/api/accounts/{a}"), Some(json!({ "opgg_url": "" }))).await;
    assert_eq!(h.account(&a).await["opgg_url"], Value::Null);
    let (status, v) = h.restore(&name).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        h.account(&a).await["opgg_url"],
        "https://op.gg/lol/summoners/tw/Alpha-TW2",
        "the restore brought it back"
    );
}

// ---- 閘門 O-1：目前登入的這筆快速登入壞了（失效、解不開），LoL 開著也能「更新快速登入」 ----

/// 快速登入失效（Expired）的那筆，使用者自己在 Riot Client 登入了它、LoL 開著：按下去只保存磁碟上的登入，
/// 不關客戶端、不再開 LoL；之後切走再切回來不用登入
#[tokio::test]
async fn an_expired_quick_login_of_the_signed_in_account_can_be_saved_again_while_lol_is_open() {
    use lam::platform::LeagueState;
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    // A 保存的登入失效：切過去停在登入畫面、使用者沒登入就逾時 → 標成失效
    h.riot.s().sessions.remove(b"blob-a".as_slice());
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Failed", "{job}");
    assert_eq!(h.account(&a).await["session"], "Expired");
    // 使用者自己在 Riot Client 登入 A，開了 LoL
    h.riot.user_logs_in(b"blob-a2", identity("puuid-a", "Alpha#TW2"));
    {
        let mut s = h.riot.s();
        s.running = true;
        s.league = LeagueState::Phase("Lobby".into());
        s.calls.clear();
    }
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert!(job["message"].as_str().unwrap().contains("已保存「Alpha」的快速登入"), "{job}");
    assert!(h.riot.calls().is_empty(), "the client is not touched: {:?}", h.riot.calls());
    assert_eq!(h.account(&a).await["session"], "Linked");
    // 修好了：LoL 開著時再按就是「LoL 已經開著」；切走再切回來不用登入
    let (status, _) = h.call("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    h.riot.s().league = LeagueState::NotRunning;
    assert_eq!(h.switch(&b).await["stage"], "Done");
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-a2".as_slice()));
}

/// 保存的登入解不開（資料損毀）的那筆，客戶端登入著它、LoL 開著：狀態列出它（畫面給按「更新快速登入」），按下去重新保存
#[tokio::test]
async fn a_damaged_quick_login_of_the_signed_in_account_can_be_saved_again_while_lol_is_open() {
    use lam::platform::LeagueState;
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let h = h
        .restart(|dir| {
            sql(
                &dir.join("accounts.db"),
                "UPDATE accounts SET session_blob_enc = randomblob(40) WHERE nickname = 'Alpha'",
            )
        })
        .unwrap();
    h.unlock().await;
    {
        let mut s = h.riot.s();
        s.league = LeagueState::Phase("Lobby".into());
        s.calls.clear();
    }
    assert_eq!(h.ok("GET", "/api/status", None).await["damaged_logins"], json!([a]));
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert!(h.riot.calls().is_empty(), "the client is not touched: {:?}", h.riot.calls());
    assert_eq!(h.ok("GET", "/api/status", None).await["damaged_logins"], json!([]));
    assert_eq!(saved_logins(&h), vec![(a.clone(), "puuid-a".to_string(), b"blob-a".to_vec())]);
}

/// 切到 `id`，回傳途中看過的階段（依序、不重複相鄰的）與最後的工作
async fn switch_stages(h: &H, id: &str) -> (Vec<String>, Value) {
    h.ok("POST", "/api/switch", Some(json!({ "account_id": id }))).await;
    let mut seen: Vec<String> = Vec::new();
    loop {
        let job = h.ok("GET", "/api/job", None).await;
        let stage = job["stage"].as_str().unwrap_or("").to_string();
        if seen.last() != Some(&stage) {
            seen.push(stage.clone());
        }
        if ["Done", "Failed", "Cancelled", "Blocked"].contains(&stage.as_str()) {
            return (seen, job);
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// 寫回保存的登入、重開客戶端之後，客戶端在自動登入完成前短暫回報「停在登入畫面」：不當成登入失效
/// （不跳「等你登入」、不把保存的登入標成失效）。持續超過 `login_settle` 才算
#[tokio::test]
async fn a_brief_login_screen_before_the_automatic_sign_in_is_not_an_expired_login() {
    let h = h_timed(Timing { login_settle: Duration::from_millis(1500), ..fast_timing() });
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.s().login_screen_flash = Some(Duration::from_millis(120));
    let (stages, job) = switch_stages(&h, &a).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert!(!stages.iter().any(|s| s == "AwaitingUser"), "never asked the user to sign in: {stages:?}");
    assert_eq!(h.account(&a).await["session"], "Linked");

    // 一直停在登入畫面（保存的登入真的失效了）：過了 login_settle 照舊等使用者登入、標成失效
    let h = h_timed(Timing { login_settle: Duration::from_millis(60), ..fast_timing() });
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.linked("Beta", "puuid-b", b"blob-b").await;
    h.riot.s().sessions.remove(b"blob-a".as_slice());
    h.ok("POST", "/api/switch", Some(json!({ "account_id": a }))).await;
    h.wait_stage("AwaitingUser").await;
    assert_eq!(h.account(&a).await["session"], "Expired");
    h.ok("DELETE", "/api/job", None).await;
    h.wait_job().await;
}

/// 切帳完成的同時就知道 LoL 開了：不用等背景監看（每 5 秒）下一次看，那一列才不會先顯示成可按的「開啟 LoL」
#[tokio::test]
async fn a_finished_switch_already_knows_lol_is_open() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    h.linked("Beta", "puuid-b", b"blob-b").await;
    assert_eq!(h.ok("GET", "/api/status", None).await["league_open"], false);
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "{job}");
    assert_eq!(h.ok("GET", "/api/status", None).await["league_open"], true, "no watcher tick has run");
}

/// 旅程 seed 35：照拒絕啟動訊息手動換回較早的資料庫之後，那份資料庫記的「磁碟上的登入檔是從 B 保存的登入自動登入出來的」
/// 是舊的（之後客戶端換成了 A，登入擁有者的標記也換了），不能信：重開前使用者自己登入了 B、沒勾保持登入（檔案不能自動登入）。
/// 重開後切走時不拿這份核對不了的檔蓋掉 B 可用的快速登入，切回 B 不用重打密碼
#[tokio::test]
async fn an_older_database_swapped_in_does_not_bring_back_trust_in_the_client_login_file() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    assert_eq!(h.switch(&a).await["stage"], "Done");
    assert_eq!(h.switch(&b).await["stage"], "Done"); // 助手寫入 B 的檔、客戶端自動登入成 B
    h.ok("PATCH", &format!("/api/accounts/{b}"), Some(json!({ "notes": "n" }))).await; // 今天的 daily 帶著這時的狀態
    let kept = h.stash(&h.keep_daily("snap-1000000000000-x.db"));
    assert_eq!(
        meta_of(&kept, "login_verified_puuid").as_deref(),
        Some("puuid-b"),
        "the older database trusts B's file"
    );
    assert_eq!(h.switch(&a).await["stage"], "Done");
    let riot = h.riot.clone();
    let h = h
        .restart(move |dir| {
            {
                // 助手沒在跑的期間，使用者自己在客戶端登入 B、沒勾保持登入
                let mut s = riot.s();
                s.signed_in = Some(identity("puuid-b", "Beta#TW2"));
                s.session_file = Some(b"blob-nopersist".to_vec());
            }
            for f in ["accounts.db-wal", "accounts.db-shm"] {
                let _ = std::fs::remove_file(dir.join(f));
            }
            std::fs::copy(&kept, dir.join("accounts.db")).unwrap();
        })
        .unwrap();
    assert_eq!(meta_of(&h.dir.path().join("accounts.db"), "login_verified_puuid"), None, "the stale trust was dropped");
    h.unlock().await;
    h.ok("GET", "/api/status", None).await; // 背景監看看到客戶端登入的是 B
    assert_eq!(h.switch(&a).await["stage"], "Done");
    let (stages, job) = switch_stages(&h, &b).await;
    assert_eq!(job["stage"], "Done", "B's working saved login was replaced: {job}");
    assert!(!stages.iter().any(|s| s == "AwaitingUser"), "{stages:?}");
}

/// 用助手的「還原」不算資料庫被換過：還原時小狀態以目前為準，登入擁有者紀錄跟資料夾裡的標記照樣對得上，重開後照樣可信
#[tokio::test]
async fn restoring_a_backup_through_the_assistant_does_not_make_the_file_owner_unknown() {
    let h = h();
    h.unlock().await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let snap = h.keep_daily("snap-1000000000000-x.db");
    assert_eq!(h.switch(&b).await["stage"], "Done");
    assert_eq!(h.switch(&a).await["stage"], "Done");
    let (status, v) = h.restore(&snap).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(login_owner(h.dir.path()), (Some("puuid-a".to_string()), true));
    {
        let mut s = h.riot.s();
        s.running = false;
        s.signed_in = None;
        s.league = lam::platform::LeagueState::NotRunning;
    }
    let h = h.restart(|_| {}).unwrap();
    assert_eq!(login_owner(h.dir.path()), (Some("puuid-a".to_string()), true));
    assert_eq!(h.riot.s().session_file.as_deref(), Some(b"blob-a".as_slice()), "Alpha's login stays in the client");
}

/// 標記檔寫不了（這裡是同名的資料夾）：助手照常運作，也不會每次看到客戶端就重寫一次資料庫
#[tokio::test]
async fn an_unwritable_owner_stamp_is_not_rewritten_on_every_look_at_the_client() {
    let h = h();
    h.unlock().await;
    h.linked("Alpha", "puuid-a", b"blob-a").await;
    let h = h
        .restart(|dir| {
            // 還沒有標記的資料庫（升級前的版本留下的）加上寫不了的檔：第一次看到客戶端時補標記、寫檔失敗
            sql(&dir.join("accounts.db"), "DELETE FROM meta WHERE key = 'login_owner_stamp'");
            let f = dir.join(lam::app::OWNER_STAMP_FILE);
            std::fs::remove_file(&f).unwrap();
            std::fs::create_dir(&f).unwrap();
        })
        .unwrap();
    let db = h.dir.path().join("accounts.db");
    h.app.watch_client();
    let first = meta_of(&db, "login_owner_stamp");
    assert!(first.is_some(), "the database got its stamp even though the file could not be written");
    h.app.watch_client();
    h.app.watch_client();
    assert_eq!(meta_of(&db, "login_owner_stamp"), first);
    assert_eq!(meta_of(&db, "last_seen_puuid").as_deref(), Some("puuid-a"));
}

/// 永久刪除到一半當機：金鑰已經刪了，資料庫的變更（刪掉紀錄）沒寫進去。下次啟動把那份登入當作沒有（帳號還在、快速登入不在）；
/// 客戶端自己的登入狀態檔照舊不碰，別筆保存的登入照常
#[tokio::test]
async fn a_login_whose_key_was_deleted_before_a_crash_counts_as_absent_at_startup() {
    let h = h();
    h.unlock().await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let job = h.switch(&b).await;
    assert_eq!(job["stage"], "Done", "{job}");
    {
        let mut s = h.riot.s();
        s.running = false;
        s.signed_in = None;
        s.league = lam::platform::LeagueState::NotRunning;
    }
    h.ok("POST", &format!("/api/accounts/{b}/lifecycle"), Some(json!({ "to": "Archived" }))).await;
    let before = h.dir.path().join("before-deletion.db");
    let keep = before.clone();
    let h = h.restart(move |dir| std::fs::copy(dir.join("accounts.db"), &keep).map(|_| ()).unwrap()).unwrap();
    h.unlock().await;
    h.ok("DELETE", &format!("/api/accounts/{b}"), None).await;
    let h = h
        .restart(move |dir| {
            for f in ["accounts.db-wal", "accounts.db-shm"] {
                let _ = std::fs::remove_file(dir.join(f));
            }
            std::fs::copy(&before, dir.join("accounts.db")).unwrap();
        })
        .unwrap();
    let v = h.account(&b).await;
    assert_eq!(
        (v["lifecycle"].as_str(), &v["session"]),
        (Some("Archived"), &Value::Null),
        "the login whose key is gone counts as absent: {v}"
    );
    assert_eq!(h.account(&a).await["session"], "Linked");
    h.app.tick();
    assert_eq!(h.riot.s().session_file.as_deref(), Some(&b"blob-b"[..]), "the client's own login is not touched");
}
