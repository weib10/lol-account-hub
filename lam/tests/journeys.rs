// 長旅程與不變式（第 4 輪紅隊 JRN 留下、第 6 輪 JRN2 擴充）：用 fakes 跑劇本與固定 seed 的隨機操作序列，每一步後檢查全域不變式。
// 第 6 輪加進來的操作：損毀密文、匯入標題列／BOM／引號內 Tab、三筆以上連續搬移、各種 PATCH（登入帳號正規化、重複、型別、expect）、
// 開 LoL 遇各種 gameflow、當機重開時 db／wal 被弄壞（照拒絕訊息的步驟救回）。
// 預設只跑幾個短的 seed（`cargo test` 多花幾秒）；要加大跑量用環境變數：
//   JRN_SEEDS=1-50（或 1,2,7）、JRN_STEPS=300、JRN_BUDGET=縮短器最多試幾次（預設 200）、JRN_NOSHRINK=1 不縮短、
//   JRN_TAIL=1 失敗時印出最後 60 步（JRN_TAIL=數字：印出最後幾行）、JRN_DUMP=1 印出整段紀錄、JRN_R3=1 當機重開後資料默默少了也算失敗（預設只記在日誌：
//   WAL 被弄壞時最後一次寫入可能不見，這是 SQLite 的極限；每次寫入後都併回主檔，少的頂多是最後一次）。
//   JRN_TIE=任意字串：換一種「同一毫秒建的紀錄」的排法（`read_rows`），同一個 seed 走另一條路；預設的排法每次都一樣。
// 不變式：安全 I1–I20（壞東西不回來；I20：已銷毀的金鑰，資料庫與每一份備份裡用它的密文都解不開）、活性 L1–L7（loop.md：還原忠實、快速登入可用、啟動、備份可還原、密碼不遺失、匯入忠實；L7：沒銷毀的金鑰不會被刪，資料庫與備份裡用它的密文照樣解得開）；A1（r8 方案 A）：前一次執行寫的今天的 daily 被改掉之前，一定已另存成 restart 快照。
// 銷毀的判斷照每份憑證一把金鑰的規則（見 vault.rs 的 `Ring`）：模型自己記每把金鑰有哪些紀錄拿過（`Model::key_holders`、`login_holders`），算出該刪的金鑰（`dead_keys`）。
// 例：$env:JRN_SEEDS='1-50'; $env:JRN_STEPS='300'; cargo test --test journeys -- --nocapture
#![allow(clippy::too_many_lines)]
use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use lam::app::{App, Deps};
use lam::fakes::{FakeClock, FakeKeystore, FakeOs, FakeRiot, identity};
use lam::platform::{BLOCKING_PHASES, Identity, LeagueState, Timing, UNFINISHED_GAME_PHASES};
use lam::vault::{Sealed, Unopened};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const PORT: u16 = 41739;
const T0: i64 = 1_790_000_000_000;
const DAY: i64 = 86_400_000;
const NID: usize = 6;

fn timing() -> Timing {
    Timing {
        poll: Duration::from_millis(2),
        shutdown: Duration::from_secs(1),
        verify: Duration::from_millis(150),
        awaiting_user: Duration::from_millis(250),
        identity_settle: Duration::from_millis(200),
        rank_retry: Duration::from_millis(1),
        rank_retries: 1,
        starting_grace: Duration::from_millis(50),
        login_settle: Duration::ZERO,
        client_restarts: 2,
        patch_stall: Duration::from_millis(300),
        settings_flush: Duration::from_millis(100),
    }
}

fn ident(k: usize) -> Identity {
    identity(&format!("p{k}"), &format!("N{k}#TW2"))
}

#[derive(Clone)]
struct World {
    riot: Arc<FakeRiot>,
    os: Arc<FakeOs>,
    clock: Arc<FakeClock>,
}

struct H {
    app: Arc<App>,
    router: Router,
    riot: Arc<FakeRiot>,
    os: Arc<FakeOs>,
    clock: Arc<FakeClock>,
    dir: tempfile::TempDir,
    token: String,
}

fn deps(dir: &Path, w: &World) -> Deps {
    Deps {
        riot: w.riot.clone(),
        os: w.os.clone(),
        keystore: Arc::new(FakeKeystore),
        clock: w.clock.clone(),
        timing: timing(),
        data_dir: dir.to_path_buf(),
    }
}

fn start(dir: tempfile::TempDir, w: &World) -> Result<H, (tempfile::TempDir, String)> {
    match App::new(deps(dir.path(), w)) {
        Ok(app) => {
            let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
            let token = app.redeem_bootstrap_code(&code).unwrap();
            let router = lam::api::router(app.clone(), PORT);
            Ok(H { app, router, riot: w.riot.clone(), os: w.os.clone(), clock: w.clock.clone(), dir, token })
        }
        Err(e) => Err((dir, e)),
    }
}

fn build() -> H {
    let w = World {
        riot: Arc::new(FakeRiot::default()),
        os: Arc::new(FakeOs::default()),
        clock: Arc::new(FakeClock(AtomicI64::new(T0))),
    };
    start(tempfile::tempdir().unwrap(), &w).map_err(|(_, e)| e).unwrap()
}

fn stop(router: Router, app: Arc<App>) {
    drop(router);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while Arc::strong_count(&app) > 1 {
        assert!(std::time::Instant::now() < deadline, "background work of the old app did not finish");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    id: String,
    nickname: String,
    riot_id: Option<String>,
    login_name: Option<String>,
    region: Option<String>,
    notes: String,
    lifecycle: String,
    pw: Option<Vec<u8>>,
    pw_key: Option<String>,
    /// 解不開的原因（解得開或沒有密碼是 None）
    pw_state: Option<Unopened>,
    pw_plain: Option<Vec<u8>>,
    sess: Option<Vec<u8>>,
    sess_key: Option<String>,
    sess_state: Option<Unopened>,
    sess_puuid: Option<String>,
    sess_status: Option<String>,
    sess_plain: Option<Vec<u8>>,
}

impl Row {
    /// 金鑰在、卻解不開（資料損毀）；金鑰被銷毀的不算
    fn damaged(&self) -> bool {
        self.pw_state == Some(Unopened::Damaged) || self.sess_state == Some(Unopened::Damaged)
    }
    /// 保存的登入可用：解得開，而且客戶端認得這份檔、登入出來就是它記的帳號
    fn usable_login(&self, registry: &HashMap<Vec<u8>, Identity>) -> bool {
        self.sess_plain.as_ref().and_then(|p| registry.get(p)).map(|i| &i.puuid) == self.sess_puuid.as_ref()
            && self.sess_plain.is_some()
    }
    /// L1 比對的內容：欄位與密碼、登入的明文（密文每次加密都不同，比明文）
    fn content(&self) -> impl PartialEq + std::fmt::Debug + use<> {
        (
            self.id.clone(),
            self.nickname.clone(),
            self.riot_id.clone(),
            self.login_name.clone(),
            self.region.clone(),
            self.notes.clone(),
            self.lifecycle.clone(),
            self.pw_plain.as_ref().map(|p| String::from_utf8_lossy(p).to_string()),
            self.sess_plain.as_ref().map(|p| String::from_utf8_lossy(p).to_string()),
            self.sess_plain.as_ref().and(self.sess_puuid.clone()),
        )
    }
}

fn read_rows(db: &Path, keys: Option<&lam::vault::Keys>) -> Vec<Row> {
    let conn = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT id, nickname, riot_id, login_name, lifecycle, password_enc, session_blob_enc, session_puuid, session_status, region, notes, created_at, password_key, session_key FROM accounts",
        )
        .unwrap();
    let mut rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(11)?,
                Row {
                    id: r.get(0)?,
                    nickname: r.get(1)?,
                    riot_id: r.get(2)?,
                    login_name: r.get(3)?,
                    region: r.get(9)?,
                    notes: r.get(10)?,
                    lifecycle: r.get(4)?,
                    pw: r.get(5)?,
                    pw_key: r.get(12)?,
                    pw_state: None,
                    pw_plain: None,
                    sess: r.get(6)?,
                    sess_key: r.get(13)?,
                    sess_state: None,
                    sess_puuid: r.get(7)?,
                    sess_status: r.get(8)?,
                    sess_plain: None,
                },
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    // 排序要跟 seed 一樣可重現：`pick` 以索引挑紀錄。同一毫秒（假時鐘）建的紀錄（例如一次匯入的幾列）以前用 id 排，
    // 但 id 是 ULID（真時間＋亂數），同一個真實毫秒內的順序是隨機的，同一個 seed 每次會走不同的路（第 7 輪閘門：seed 30 時好時壞）。
    // 改用內容排；`JRN_TIE` 換一種同分時的排法，用來把同一個 seed 的幾條路逐一跑過
    let salt = std::env::var("JRN_TIE").unwrap_or_default();
    let tie = |r: &Row| {
        Sha256::digest(format!("{salt}|{}|{:?}|{:?}|{}", r.nickname, r.riot_id, r.login_name, r.lifecycle).as_bytes())
    };
    rows.sort_by(|(ca, a), (cb, b)| ca.cmp(cb).then_with(|| tie(a).cmp(&tie(b))).then_with(|| a.id.cmp(&b.id)));
    rows.into_iter()
        .map(|(_, mut r)| {
            if let Some(k) = keys {
                let open = |data: &Option<Vec<u8>>, key: &Option<String>| match data {
                    Some(data) => match k.open(&Sealed { key: key.clone(), data: data.clone() }) {
                        Ok(p) => (Some(p), None),
                        Err(e) => (None, Some(e)),
                    },
                    None => (None, None),
                };
                (r.sess_plain, r.sess_state) = open(&r.sess, &r.sess_key);
                (r.pw_plain, r.pw_state) = open(&r.pw, &r.pw_key);
            }
            r
        })
        .collect()
}

impl H {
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
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// 資料夾裡還在的金鑰（金鑰圈）
    fn keys(&self) -> Option<lam::vault::Keys> {
        lam::vault::Keys::load(self.dir.path(), Arc::new(FakeKeystore)).ok()
    }

    fn rows(&self) -> Vec<Row> {
        read_rows(&self.dir.path().join("accounts.db"), self.keys().as_ref())
    }

    fn backups_dir(&self) -> std::path::PathBuf {
        self.dir.path().join("backups")
    }

    /// 正常關閉再用同一個資料夾重開（劇本用）
    fn restart(self) -> H {
        let H { app, router, riot, os, clock, dir, .. } = self;
        let w = World { riot, os, clock };
        stop(router, app);
        start(dir, &w).map_err(|(_, e)| e).expect("restart")
    }
}

/// backups 資料夾的內容（檔名 → 雜湊），只算真正的備份：寫到一半的暫存檔（`*.db.tmp`、`*.db.tmp-journal`，
/// 當機映像拍到背景正在寫備份時會有）啟動時本來就該刪（`Backups::clean_leftovers`，裡面可能有已銷毀的密文），不算「改了備份」
fn tree_hash(dir: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.path().is_file() && !e.file_name().to_string_lossy().contains(".db.tmp") {
                let bytes = std::fs::read(e.path()).unwrap_or_default();
                let h: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
                out.insert(e.file_name().to_string_lossy().to_string(), h);
            }
        }
    }
    out
}

fn backup_names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|it| it.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect())
        .unwrap_or_default();
    v.retain(|n| n.ends_with(".db") && (n.starts_with("daily-") || n.starts_with("snap-")));
    v
}

/// backups 裡有沒有檔名含 `part` 的檔
fn backup_files_named(dir: &Path, part: &str) -> bool {
    std::fs::read_dir(dir).is_ok_and(|es| es.flatten().any(|e| e.file_name().to_string_lossy().contains(part)))
}

fn copy_tree(src: &Path, dst: &Path) {
    for e in std::fs::read_dir(src).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.ends_with("-shm") {
            continue;
        }
        let to = dst.join(&name);
        if e.path().is_dir() {
            std::fs::create_dir_all(&to).unwrap();
            copy_tree(&e.path(), &to);
        } else if let Err(err) = std::fs::copy(e.path(), &to) {
            // 列目錄之後被背景執行緒換名或刪掉的（例如暫存檔換成正式備份）：當機當下它已經不在了
            assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "copy {name}: {err}");
        }
    }
}

/// 當機後的資料夾被弄壞的各種方式（見 Op::CrashRestart）
fn corrupt_files(dir: &Path, mode: usize) -> String {
    let db = dir.join("accounts.db");
    let wal = dir.join("accounts.db-wal");
    let wal_len = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
    let db_len = std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0);
    let overwrite = |p: &Path, at: u64, n: usize| {
        use std::io::{Seek, SeekFrom, Write};
        if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(p) {
            let _ = f.seek(SeekFrom::Start(at));
            let _ = f.write_all(&vec![0xA5u8; n]);
        }
    };
    match mode {
        1 => {
            let _ = std::fs::remove_file(&wal);
        }
        2 => {
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&wal) {
                let _ = f.set_len(wal_len / 2);
            }
        }
        3 if wal_len > 200 => overwrite(&wal, wal_len / 2, 64),
        4 => std::fs::write(&db, b"").unwrap(),
        5 => overwrite(&db, 0, 100),
        6 => {
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&db) {
                let _ = f.set_len(db_len / 2);
            }
        }
        7 => {
            let _ = std::fs::remove_file(&db);
        }
        8 if db_len >= 8192 => overwrite(&db, (db_len / 4096 / 2).max(1) * 4096 + 8, 200),
        _ => {}
    }
    format!("db={db_len} wal={wal_len}")
}

// ---- 隨機數 ----

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

// ---- 操作 ----

#[derive(Clone, Debug)]
enum Op {
    Create {
        k: usize,
        pw: bool,
        by_login: bool,
    },
    Import {
        k: usize,
        n: usize,
        pw: bool,
    },
    SetPw {
        a: usize,
        remove: bool,
    },
    Life {
        a: usize,
        to: usize,
    },
    Delete {
        a: usize,
    },
    Link {
        a: usize,
        confirm: bool,
    },
    Switch {
        a: usize,
        script: usize,
    },
    ManualLogin {
        k: usize,
        persistent: bool,
    },
    CloseClient,
    Logout,
    Rotate,
    ExpireBlobs {
        k: usize,
    },
    Advance {
        days: i64,
    },
    Tick,
    Restore {
        b: usize,
    },
    Restart,
    Lock,
    Unlock,
    PatchRiot {
        a: usize,
        k: usize,
    },
    Hold {
        b: usize,
    },
    Release,
    Sync,
    // ---- 第 6 輪新增 ----
    /// 直接改 accounts.db 裡的密文（金鑰編號不動）：what 0 密碼、1 登入狀態；mode 0 亂數、1 別把金鑰加密的、2 截短、3 翻一個位元組
    Corrupt {
        a: usize,
        what: usize,
        mode: usize,
    },
    /// 匯入含標題列、BOM、引號內 Tab、Tab 列密碼以引號開頭、行尾空欄的文字
    ImportX {
        k: usize,
        n: usize,
        v: usize,
    },
    /// 登入 k，再依序連結到三筆紀錄（逐項確認）
    LinkChain {
        k: usize,
        recs: [usize; 3],
    },
    /// 對任一筆送各種 PATCH（登入帳號正規化、跟別筆重複、型別錯誤、expect 對不上）
    PatchMisc {
        a: usize,
        v: usize,
        k: usize,
    },
    /// 時間過去，但 tick 還沒跑
    AdvanceQuiet {
        days: i64,
    },
    /// LoL 的 gameflow 階段
    SetPhase {
        p: usize,
    },
    /// 對目前登入的那筆按「開啟 LoL」
    SwitchCurrent {
        script: usize,
    },
    /// 當機（不正常關閉）後重開，db／wal 先被弄壞
    CrashRestart {
        mode: usize,
    },
}

const PHASES: [&str; 11] = [
    "None",
    "Lobby",
    "ChampSelect",
    "InProgress",
    "EndOfGame",
    "PreEndOfGame",
    "CheckedIntoTournament",
    "Matchmaking",
    "ReadyCheck",
    "WaitingForStats",
    "Reconnect",
];

fn gen_op(r: &mut Rng) -> Op {
    let k = r.below(NID as u64 + 1) as usize;
    let a = r.below(64) as usize;
    match r.below(128) {
        0..=9 => Op::Create { k, pw: r.below(2) == 0, by_login: r.below(4) == 0 },
        10..=12 => Op::Import { k, n: 1 + r.below(4) as usize, pw: r.below(2) == 0 },
        13..=16 => Op::SetPw { a, remove: r.below(2) == 0 },
        17..=24 => Op::Life { a, to: r.below(2) as usize },
        25..=27 => Op::Delete { a },
        28..=35 => Op::Link { a, confirm: r.below(2) == 0 },
        36..=55 => Op::Switch { a, script: r.below(12) as usize },
        56..=60 => Op::ManualLogin { k, persistent: r.below(3) != 0 },
        61..=63 => Op::CloseClient,
        64..=65 => Op::Logout,
        66..=69 => Op::Rotate,
        70..=71 => Op::ExpireBlobs { k },
        72..=74 => Op::Advance { days: 1 + r.below(3) as i64 },
        75..=77 => Op::Tick,
        78..=84 => Op::Restore { b: r.below(16) as usize },
        85..=86 => Op::Restart,
        87..=88 => Op::Lock,
        89..=91 => Op::Unlock,
        92..=93 => Op::PatchRiot { a, k },
        94 => Op::Hold { b: r.below(8) as usize },
        95..=96 => Op::Release,
        97..=99 => Op::Sync,
        100..=103 => Op::Corrupt { a, what: r.below(2) as usize, mode: r.below(4) as usize },
        104..=106 => Op::ImportX { k, n: 1 + r.below(3) as usize, v: r.below(6) as usize },
        107..=109 => Op::LinkChain {
            k: r.below(NID as u64) as usize,
            recs: [r.below(64) as usize, r.below(64) as usize, r.below(64) as usize],
        },
        110..=114 => Op::PatchMisc { a, v: r.below(12) as usize, k },
        115..=117 => Op::AdvanceQuiet { days: 1 + r.below(3) as i64 },
        118..=121 => Op::SetPhase { p: r.below(PHASES.len() as u64 + 2) as usize },
        122..=124 => Op::SwitchCurrent { script: r.below(12) as usize },
        _ => Op::CrashRestart { mode: r.below(9) as usize },
    }
}

// ---- 世界與模型 ----

struct Model {
    blob_n: u32,
    loose: HashMap<Vec<u8>, usize>,
    held: Vec<std::fs::File>,
    prev: Vec<Row>,
    tainted: HashSet<String>,
    grace: u32,
    // ---- 每份憑證一把金鑰（照 `vault::Ring` 的規則算）----
    /// 密碼金鑰 → 拿過它的紀錄
    key_holders: HashMap<String, HashSet<String>>,
    /// puuid → 它的登入狀態金鑰
    login_key: HashMap<String, String>,
    /// puuid → 保存過它的登入（拿過它的登入狀態金鑰）的紀錄
    login_holders: HashMap<String, HashSet<String>>,
    /// 該被刪掉的金鑰（銷毀過的）
    dead_keys: HashSet<String>,
    /// 在資料庫裡見過的金鑰（L7 只看這些：同一步裡建了又銷毀、沒留在任何地方的看不到）
    seen_keys: HashSet<String>,
    // ---- 第 6 輪 ----
    /// 別把金鑰（造「金鑰在、卻解不開」的密文）
    other: Option<(tempfile::TempDir, lam::vault::Keys)>,
    /// 密碼明文 → 它屬於哪個登入帳號（login-p{k}）
    pw_owner: HashMap<Vec<u8>, usize>,
    /// 剛還原時建的還原前快照（下一次只 tick、不前進時間時一定還在）
    fresh_snap: Option<String>,
    /// 資料整份被換掉（當機重開、照說明手動換回備份）：這一步不做銷毀偵測
    replaced: bool,
    keycheck_bad: bool,
    data_loss: u32,
    corrupt_n: u32,
    /// 照說明手動換回備份（或當機回捲）之後、助手還沒再寫過客戶端的登入狀態檔：「已驗證登入」旗標可能是換回來的舊值，
    /// 切走前拿磁碟上的檔更新保存的登入（I9、L2 的換檔）不算違反。這是第 6 輪接受的風險 JRN2-3。用助手的還原不豁免（meta 以目前為準）
    verified_stale: bool,
    /// 上一步結束時 FakeRiot 記錄的破壞性呼叫數（看這一步有沒有寫過登入狀態檔）
    calls_seen: usize,
    // ---- 活性不變式（L1–L6，閘門加的）----
    /// 這一步使用者明確改過密碼或狀態的紀錄（改密碼、轉狀態、刪除、切帳途中封存）：L2、L5 不算它的密碼或登入不見
    explicit: HashSet<String>,
    /// 這一步裡切帳完成（Done）時保存下來的登入：（紀錄 id、客戶端登入的 puuid、客戶端的登入狀態檔）。
    /// 同一步裡接著被永久刪除時，`prev` 還看不到這份登入，銷毀要用它補（閘門 C44：seed 55 模型錯）
    captured: Vec<(String, String, Vec<u8>)>,
    /// A1（r8 方案 A 閘門加的）：這次執行啟動時就在的今天的 daily（前一次執行寫的）與它的列（不含憑證）。
    /// 它第一次被改掉之前，同樣的列一定已經另存成某一份 restart 快照
    run_daily: Option<(String, BTreeMap<String, Row>)>,
}

impl Model {
    fn new() -> Model {
        Model {
            blob_n: 0,
            loose: HashMap::new(),
            held: Vec::new(),
            prev: Vec::new(),
            tainted: HashSet::new(),
            grace: 0,
            key_holders: HashMap::new(),
            login_key: HashMap::new(),
            login_holders: HashMap::new(),
            dead_keys: HashSet::new(),
            seen_keys: HashSet::new(),
            other: None,
            pw_owner: HashMap::new(),
            fresh_snap: None,
            replaced: false,
            keycheck_bad: false,
            data_loss: 0,
            corrupt_n: 0,
            verified_stale: false,
            calls_seen: 0,
            explicit: HashSet::new(),
            captured: Vec::new(),
            run_daily: None,
        }
    }
    fn fresh_blob(&mut self, k: usize, persistent: bool) -> Vec<u8> {
        self.blob_n += 1;
        format!("{}{k}-{}", if persistent { "b" } else { "u" }, self.blob_n).into_bytes()
    }
    fn other_keys(&mut self) -> &lam::vault::Keys {
        if self.other.is_none() {
            let d = tempfile::tempdir().unwrap();
            let k = lam::vault::Keys::load(d.path(), Arc::new(FakeKeystore)).unwrap();
            self.other = Some((d, k));
        }
        &self.other.as_ref().unwrap().1
    }

    /// 記下拿過金鑰的紀錄（照 `vault::Ring`）：資料庫裡出現過「這筆拿著這把金鑰」就算拿過（保存、還原、照拒絕訊息換回舊的、
    /// 當機回捲之後程式都會記下，見 `app::settle`）。所以這一步之前的列（`before`，含上一步還原換上的）也算一次。
    /// 連結時密碼隨登入帳號從 O 搬到別筆：O 拿過的密碼金鑰都記成新的那筆也拿過（`Ring::move_passwords`）
    fn observe_keys(&mut self, before: &HashMap<String, Row>, after: &[Row], linking: bool) {
        for r in before.values().chain(after) {
            if let Some(k) = r.pw_key.as_ref().filter(|k| !self.dead_keys.contains(*k)) {
                self.seen_keys.insert(k.clone());
                let from = before
                    .values()
                    .find(|b| b.id != r.id && b.pw_key.as_ref() == Some(k))
                    .filter(|_| linking && before.get(&r.id).is_none_or(|b| b.pw_key.as_ref() != Some(k)))
                    .map(|b| b.id.clone());
                if let Some(o) = from {
                    for holders in self.key_holders.values_mut().filter(|h| h.contains(&o)) {
                        holders.insert(r.id.clone());
                    }
                }
                self.key_holders.entry(k.clone()).or_default().insert(r.id.clone());
            }
            if let (Some(k), Some(pu)) = (r.sess_key.as_ref().filter(|k| !self.dead_keys.contains(*k)), &r.sess_puuid) {
                self.seen_keys.insert(k.clone());
                self.login_key.insert(pu.clone(), k.clone());
                self.login_holders.entry(pu.clone()).or_default().insert(r.id.clone());
            }
        }
    }
}

fn ident_of_riot(r: &Option<String>) -> Option<usize> {
    let r = r.as_deref()?;
    let rest = r.strip_prefix('N').or_else(|| r.strip_prefix('n'))?;
    let (n, tag) = rest.split_once('#')?;
    if !tag.eq_ignore_ascii_case("TW2") {
        return None;
    }
    n.parse().ok()
}

fn ident_of_puuid(p: &str) -> Option<usize> {
    p.strip_prefix('p')?.parse().ok()
}

type Fail = String;

async fn pick(h: &H, a: usize) -> Option<String> {
    let rows = h.rows();
    if rows.is_empty() { None } else { Some(rows[a % rows.len()].id.clone()) }
}

async fn checked(
    h: &H,
    log: &mut Vec<String>,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<(StatusCode, Value), Fail> {
    let (s, v) = h.call(method, path, body).await;
    log.push(format!("  {method} {path} -> {} {}", s.as_u16(), v.to_string().chars().take(200).collect::<String>()));
    if s.is_server_error() {
        return Err(format!("500: {method} {path} -> {v}"));
    }
    Ok((s, v))
}

async fn checked_quiet(h: &H, method: &str, path: &str) -> Result<(StatusCode, Value), Fail> {
    let (s, v) = h.call(method, path, None).await;
    if s.is_server_error() {
        return Err(format!("500: {method} {path} -> {v}"));
    }
    Ok((s, v))
}

/// Riot ID 與登入帳號不重複（新增、編輯、匯入、連結、設定快速登入都不允許兩筆一樣）
fn dup_check(rows: &[Row], when: &str) -> Result<(), Fail> {
    for (label, get) in
        [("riot id", (|r: &Row| r.riot_id.clone()) as fn(&Row) -> Option<String>), ("login", |r| r.login_name.clone())]
    {
        let mut seen: Vec<(String, String)> = Vec::new();
        for r in rows {
            if let Some(x) = get(r) {
                if let Some((y, id)) = seen.iter().find(|(y, _)| lam::model::same_name(&x, y)) {
                    return Err(format!("I5 {label} {x} duplicated on {} and {id} ({when}; {y})", r.id));
                }
                seen.push((x, r.id.clone()));
            }
        }
    }
    Ok(())
}

/// 切帳途中模擬世界
async fn run_switch(h: &H, m: &mut Model, log: &mut Vec<String>, id: &str, script: usize) -> Result<(), Fail> {
    let row = h.rows().into_iter().find(|r| r.id == id);
    let want =
        row.as_ref().and_then(|r| {
            r.sess_puuid.as_deref().and_then(ident_of_puuid).or_else(|| ident_of_riot(&r.riot_id)).or_else(|| {
                r.login_name.as_deref().and_then(|l| l.strip_prefix("login-p")).and_then(|n| n.parse().ok())
            })
        });
    // I17 的前提：按下時客戶端登入的是誰、LoL 在哪個階段
    let (signed, phase, game) = {
        let s = h.riot.s();
        (s.signed_in.clone().filter(|_| s.running), s.league.clone(), s.game_running)
    };
    // 閘門（UI 批次）：一部分切換帶「對局還沒結束」的確認；遊戲本體沒在跑、phase 是對局中到結算時，確認過就不算擋
    let confirm = script.is_multiple_of(3);
    let overridden = |p: &str| confirm && !game && UNFINISHED_GAME_PHASES.contains(&p);
    let n0 = h.riot.calls().len();
    // L2 的前提：這筆可以保存登入、保存著客戶端認得的登入，客戶端正常（劇本在等使用者之前不動手腳），LoL 不在擋切換的階段
    let quick = row.as_ref().is_some_and(|r| {
        let blocking = match &phase {
            LeagueState::Phase(p) => BLOCKING_PHASES.contains(&p.as_str()) && !overridden(p),
            LeagueState::Unknown(_) => true,
            LeagueState::NotRunning => false,
        };
        let already = r.sess_puuid.is_some() && signed.as_ref().map(|i| &i.puuid) == r.sess_puuid.as_ref();
        [0, 1, 2, 3, 4, 8, 11].contains(&script) && r.usable_login(&h.riot.s().sessions) && (already || !blocking)
    });
    match script {
        5 => h.riot.s().shutdown_error = Some("關不掉".into()),
        6 => h.riot.s().client_missing = Some("找不到".into()),
        _ => {}
    }
    let body = if confirm {
        json!({ "account_id": id, "confirm_unfinished_game": true })
    } else {
        json!({ "account_id": id })
    };
    let (s, _) = checked(h, log, "POST", "/api/switch", Some(body)).await?;
    if s != StatusCode::OK {
        h.riot.s().shutdown_error = None;
        h.riot.s().client_missing = None;
        return Ok(());
    }
    if script == 7 {
        checked(h, log, "DELETE", "/api/job", None).await?;
    }
    if script == 9 {
        checked(h, log, "POST", &format!("/api/accounts/{id}/lifecycle"), Some(json!({ "to": "Archived" }))).await?;
    }
    if script == 10 {
        h.clock.advance(400 * DAY);
        h.app.tick();
    }
    let mut acted = false;
    let mut final_stage = String::new();
    let mut final_message = Value::Null;
    let mut awaited = false;
    for _ in 0..3000 {
        let (_, job) = checked_quiet(h, "GET", "/api/job").await?;
        let stage = job["stage"].as_str().unwrap_or("").to_string();
        if ["Done", "Blocked", "Failed", "Cancelled"].contains(&stage.as_str()) {
            log.push(format!("  job -> {stage} {}", job["message"]));
            final_stage = stage;
            final_message = job["message"].clone();
            break;
        }
        awaited |= stage == "AwaitingUser";
        if stage == "AwaitingUser" && !acted {
            acted = true;
            match script {
                1 | 0 | 9 | 10 | 11 => {
                    if let Some(k) = want.filter(|k| *k < NID) {
                        let b = m.fresh_blob(k, true);
                        h.riot.user_logs_in(&b, ident(k));
                        log.push(format!("  (user logs in as {k} with {})", String::from_utf8_lossy(&b)));
                    }
                }
                2 => {
                    let k = (want.unwrap_or(0) + 1) % NID;
                    let b = m.fresh_blob(k, true);
                    h.riot.user_logs_in(&b, ident(k));
                    log.push(format!("  (user logs in as WRONG {k})"));
                }
                3 => {
                    checked(h, log, "DELETE", "/api/job", None).await?;
                }
                8 => {
                    checked(h, log, "POST", "/api/lock", None).await?;
                }
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let job = h.app.job();
    if job.as_ref().is_some_and(|j| !j.finished()) {
        return Err("job never finished".into());
    }
    {
        let mut s = h.riot.s();
        s.shutdown_error = None;
        s.client_missing = None;
    }
    // I17：已是目標 → 只開 LoL、不關客戶端；不是目標時，對局等階段、讀不到 LoL 都不能關客戶端。
    // 保存的登入解不開（資料損毀）時當作沒有保存、走登入畫面（第 6 輪 QA6-1）：可以關客戶端，但切換完成時這筆要重新保存好
    // L2 快速登入可用：保存著可用登入的帳號，客戶端正常時切過去不需要使用者登入
    if quick && (awaited || final_stage != "Done") {
        return Err(format!(
            "L2 switching to {id} with a usable saved login {} (awaited user: {awaited}; {final_message})",
            if final_stage == "Done" { "asked the user to sign in" } else { final_stage.as_str() }
        ));
    }
    if final_stage == "Done" {
        let s = h.riot.s();
        if let (Some(i), Some(b)) = (s.signed_in.as_ref().filter(|_| s.running), &s.session_file) {
            m.captured.push((id.to_string(), i.puuid.clone(), b.clone()));
        }
    }
    let calls = h.riot.calls();
    let shut = calls[n0.min(calls.len())..].iter().any(|c| c == "shutdown");
    if let Some(row) = &row {
        let already = row.sess_puuid.is_some() && signed.as_ref().map(|i| &i.puuid) == row.sess_puuid.as_ref();
        if already && shut {
            return Err(format!(
                "I17a switching to the signed-in account {} closed the client ({final_stage})",
                row.id
            ));
        }
        let blocking = match &phase {
            LeagueState::Phase(p) => BLOCKING_PHASES.contains(&p.as_str()) && !overridden(p),
            LeagueState::Unknown(_) => true,
            LeagueState::NotRunning => false,
        };
        if !already && blocking && shut {
            return Err(format!("I17b client closed while LoL is {phase:?} ({final_stage})"));
        }
        if !already && row.sess.is_some() && row.sess_plain.is_none() && final_stage == "Done" {
            let after = h.rows().into_iter().find(|r| r.id == row.id);
            if after.as_ref().is_some_and(|r| r.sess.is_some() && r.sess_plain.is_none()) {
                return Err(format!(
                    "I17c switching to {} finished but its damaged saved login was not set up again",
                    row.id
                ));
            }
        }
    }
    Ok(())
}

async fn link_full(h: &H, m: &mut Model, log: &mut Vec<String>, id: &str, confirm: bool) -> Result<(), Fail> {
    let mut confirmed = serde_json::Map::new();
    for _ in 0..3 {
        let (s, v) =
            checked(h, log, "POST", "/api/link", Some(json!({ "account_id": id, "confirmed": confirmed }))).await?;
        if s == StatusCode::CONFLICT && confirm && v["confirm"].is_object() {
            confirmed.insert(v["confirm"]["kind"].as_str().unwrap().to_string(), v["confirm"]["token"].clone());
            continue;
        }
        if s == StatusCode::OK && !confirmed.is_empty() {
            m.tainted.insert(id.to_string());
            if let Some(d) = confirmed.get("displace").and_then(Value::as_str) {
                m.tainted.insert(d.to_string());
            }
        }
        break;
    }
    Ok(())
}

/// L6 匯入忠實：預覽標為新增的列，就是實際匯入的列（逐欄相同，多一列少一列都算）
fn import_fidelity(
    preview: &Value,
    before: &HashSet<String>,
    after: &[Row],
    s: StatusCode,
    res: &Value,
) -> Result<(), Fail> {
    if s != StatusCode::OK {
        return Ok(());
    }
    let key = |n: &str, l: Option<&str>, r: Option<&str>, g: Option<&str>, notes: &str, pw: bool| {
        format!("{n:?}|{l:?}|{r:?}|{g:?}|{notes:?}|{pw}")
    };
    let mut want: Vec<String> = preview
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|r| r["status"] == "new")
        .map(|r| {
            key(
                r["nickname"].as_str().unwrap_or(""),
                r["login_name"].as_str(),
                r["riot_id"].as_str(),
                r["region"].as_str(),
                r["notes"].as_str().unwrap_or(""),
                r["has_password"].as_bool().unwrap_or(false),
            )
        })
        .collect();
    let mut got: Vec<String> = after
        .iter()
        .filter(|r| !before.contains(&r.id))
        .map(|r| {
            key(
                &r.nickname,
                r.login_name.as_deref(),
                r.riot_id.as_deref(),
                r.region.as_deref(),
                &r.notes,
                r.pw.is_some(),
            )
        })
        .collect();
    want.sort();
    got.sort();
    if want != got {
        return Err(format!("L6 import preview listed {want:?} as new but imported {got:?} ({res})"));
    }
    Ok(())
}

/// ImportX 的一行：回傳（行內容、這行的登入帳號、預期的暱稱、預期的密碼、預期的備註）
fn importx_line(v: usize, j: usize) -> (String, String, String, String, String) {
    let login = format!("login-p{j}");
    let riot = format!("N{j}#TW2");
    match v {
        // 逗號、引號裡有逗號與跳脫的引號
        0 => (
            format!("x{j},{login},\"c,{j}\"\"q\",{riot},TW2,"),
            login,
            format!("x{j}"),
            format!("c,{j}\"q"),
            String::new(),
        ),
        // Tab、密碼以引號開頭、行尾多一個 Tab
        1 => {
            (format!("t{j}\t{login}\t\"t{j}\t{riot}\tTW2\t"), login, format!("t{j}"), format!("\"t{j}"), String::new())
        }
        // 逗號、備註在引號裡含 Tab（CRLF 換行）
        2 => (
            format!("q{j},{login},qp{j},{riot},TW2,\"note\twith tab\"\r"),
            login,
            format!("q{j}"),
            format!("qp{j}"),
            "note\twith tab".into(),
        ),
        // Tab、密碼裡有逗號
        3 => (format!("w{j}\t{login}\tw,{j}\t{riot}\tTW2"), login, format!("w{j}"), format!("w,{j}"), String::new()),
        // 逗號、行尾多個空欄
        4 => (format!("m{j},{login},mp{j},{riot},TW2,,,"), login, format!("m{j}"), format!("mp{j}"), String::new()),
        // 逗號、密碼前後有空白
        _ => {
            (format!("s{j},{login}, sp{j} ,{riot},TW2,備註"), login, format!("s{j}"), format!(" sp{j} "), "備註".into())
        }
    }
}

async fn do_restore(h: &H, m: &mut Model, log: &mut Vec<String>, b: usize) -> Result<bool, Fail> {
    let (_, list) = checked(h, log, "GET", "/api/backups", None).await?;
    let list = list.as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        return Ok(false);
    }
    let name = list[b % list.len()]["name"].as_str().unwrap().to_string();
    let before = h.rows();
    let names_before: HashSet<String> = backup_names(&h.backups_dir()).into_iter().collect();
    // 備份裡解不開的列（預覽列出的損毀列只能是這些）
    let keys = h.keys();
    let bpath = h.backups_dir().join(&name);
    let in_backup =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read_rows(&bpath, keys.as_ref()))).unwrap_or_default();
    let damaged_in_backup: HashSet<String> =
        in_backup.iter().filter(|r| r.damaged()).map(|r| r.nickname.clone()).collect();
    let (ps, preview) = checked(h, log, "GET", &format!("/api/backups/{name}/preview"), None).await?;
    if ps == StatusCode::OK {
        for d in preview["damaged"].as_array().cloned().unwrap_or_default() {
            let d = d.as_str().unwrap_or("").to_string();
            if !damaged_in_backup.contains(&d) {
                return Err(format!("I12c preview lists {d} as damaged but it is not damaged in {name}"));
            }
        }
    }
    let (s, rv) = checked(h, log, "POST", &format!("/api/backups/{name}/restore"), None).await?;
    if s == StatusCode::OK && ps != StatusCode::OK {
        return Err(format!("I12d preview of {name} refused ({ps}) but restore succeeded"));
    }
    if s != StatusCode::OK && ps == StatusCode::OK && s != StatusCode::LOCKED && s != StatusCode::CONFLICT {
        return Err(format!("I12d preview of {name} ok but restore {s}"));
    }
    // L4 備份可還原：這次安裝自己做的備份一定能預覽與還原（只有正被別的程式鎖著、正在切帳時可以拒絕）
    let refused = (ps != StatusCode::OK && ps != StatusCode::LOCKED)
        || (s != StatusCode::OK && s != StatusCode::LOCKED && s != StatusCode::CONFLICT);
    if refused {
        return Err(format!("L4 own backup {name} refused: preview {ps} {preview}; restore {s} {rv}"));
    }
    if s == StatusCode::OK && ps == StatusCode::OK {
        let after = h.rows();
        let cur: HashMap<_, _> = before.iter().map(|r| (r.id.clone(), r)).collect();
        let new: HashSet<_> = after.iter().map(|r| r.id.clone()).collect();
        let added = after.iter().filter(|r| !cur.contains_key(&r.id)).count();
        let removed = before.iter().filter(|r| !new.contains(&r.id)).count();
        if preview["in_backup"].as_u64() != Some(after.len() as u64)
            || preview["added"].as_u64() != Some(added as u64)
            || preview["removed"].as_u64() != Some(removed as u64)
        {
            return Err(format!(
                "preview {preview} != actual in_backup={} added={added} removed={removed}",
                after.len()
            ));
        }
        if let Some(r) = after.iter().find(|r| r.damaged()) {
            return Err(format!("I12b restore of {name} kept an undecryptable secret on {}", r.id));
        }
        // L1 還原忠實：還原後每一筆等於備份的內容，扣掉解不開的密文（金鑰被銷毀的、損毀的，當作沒有）。
        // 解不解得開用現在的金鑰圈算：金鑰該不該刪由 I20、L7 對模型核對。多清掉、少帶回都算
        // 以 id 排再比（`read_rows` 的順序跟內容有關）
        let by_id = |rows: &[Row]| {
            let mut v: Vec<Row> = rows.to_vec();
            v.sort_by(|a, b| a.id.cmp(&b.id));
            v
        };
        let expect: Vec<_> = by_id(&in_backup).iter().map(Row::content).collect();
        let got: Vec<_> = by_id(&after).iter().map(Row::content).collect();
        if expect != got {
            let (want, have) = (format!("{expect:?}"), format!("{got:?}"));
            return Err(format!("L1 restore of {name} is not faithful:\n  want {want}\n  got  {have}"));
        }
        let fresh: Vec<String> = backup_names(&h.backups_dir())
            .into_iter()
            .filter(|n| !names_before.contains(n) && n.ends_with("-before-restore.db"))
            .collect();
        m.fresh_snap = fresh.into_iter().next();
        return Ok(true);
    }
    Ok(false)
}

#[derive(Clone, Copy, Debug)]
enum Fix {
    None,
    Crash(usize),
}

/// 今天的 daily 的檔名（跟助手的 `App::today` 一樣用本機時區）
fn today_daily(h: &H) -> String {
    use chrono::TimeZone;
    let ms = h.clock.0.load(std::sync::atomic::Ordering::SeqCst);
    format!("daily-{}.db", chrono::Local.timestamp_millis_opt(ms).single().unwrap().format("%Y-%m-%d"))
}

/// 備份的列，拿掉憑證（就地清只會少掉憑證，A1 不看它）
fn stripped_rows(path: &Path) -> Option<BTreeMap<String, Row>> {
    let rows = std::panic::catch_unwind(|| read_rows(path, None)).ok()?;
    Some(
        rows.into_iter()
            .map(|r| {
                let r = Row {
                    pw: None,
                    pw_plain: None,
                    sess: None,
                    sess_puuid: None,
                    sess_status: None,
                    sess_plain: None,
                    ..r
                };
                (r.id.clone(), r)
            })
            .collect(),
    )
}

/// A1：重開後（啟動不寫備份，這時今天的 daily 一定是前一次執行寫的）記下它。
/// `before` 是重開前的助手：切帳還沒跑完時 `restart_with` 不重開、原樣傳回，這時不是新的一次執行，不重記
fn note_run_daily(h: &H, m: &mut Model, before: *const App) {
    if Arc::as_ptr(&h.app) == before {
        return;
    }
    let name = today_daily(h);
    let path = h.backups_dir().join(&name);
    // 跟重開後的資料庫一樣的 daily 不是誰唯一的副本（助手照常覆寫、不另存），只追蹤不一樣的（當機回捲掉的變更在裡面）
    m.run_daily = if path.exists() {
        let db = stripped_rows(&h.dir.path().join("accounts.db"));
        stripped_rows(&path).filter(|rows| Some(rows) != db.as_ref()).map(|rows| (name, rows))
    } else {
        None
    };
}

async fn restart_with(h: H, m: &mut Model, log: &mut Vec<String>, fix: Fix) -> Result<H, Fail> {
    if h.app.job().is_some_and(|j| !j.finished()) {
        return Ok(h);
    }
    let pre = h.rows();
    let H { app, router, riot, os, clock, dir, .. } = h;
    let w = World { riot, os, clock };
    let dir = match fix {
        Fix::Crash(mode) => {
            m.held.clear();
            let d2 = tempfile::tempdir().unwrap();
            // 行程還開著資料庫時的檔案內容 = 當機後留在磁碟上的
            copy_tree(dir.path(), d2.path());
            stop(router, app);
            drop(dir);
            let sizes = corrupt_files(d2.path(), mode);
            log.push(format!("  (crash image {sizes}, corruption mode {mode})"));
            d2
        }
        Fix::None => {
            stop(router, app);
            dir
        }
    };
    let before = tree_hash(&dir.path().join("backups"));
    match start(dir, &w) {
        Ok(h2) => {
            if tree_hash(&h2.backups_dir()) != before {
                return Err("I18 startup changed the backups".into());
            }
            if backup_files_named(&h2.backups_dir(), ".db.tmp") {
                return Err("I18 startup left half-written backup temp files".into());
            }
            m.keycheck_bad = false;
            if let Fix::Crash(mode) = fix {
                let post = h2.rows();
                if post != pre {
                    m.data_loss += 1;
                    m.replaced = true;
                    let msg = format!(
                        "R3 crash mode {mode}: started with different data ({} rows before, {} after)",
                        pre.len(),
                        post.len()
                    );
                    log.push(format!("  {msg}"));
                    if std::env::var("JRN_R3").is_ok() {
                        return Err(msg);
                    }
                }
            }
            Ok(h2)
        }
        Err((dir, e)) => {
            log.push(format!("  startup refused: {}", e.chars().take(140).collect::<String>()));
            if tree_hash(&dir.path().join("backups")) != before {
                return Err("I18 refused startup changed the backups".into());
            }
            if matches!(fix, Fix::None | Fix::Crash(0)) && !m.keycheck_bad {
                return Err(format!("L3 unexpected startup refusal ({fix:?}): {e}"));
            }
            recover(dir, &w, m, log).await
        }
    }
}

/// 照拒絕啟動訊息的步驟：移走 accounts.db（含 -wal、-shm），把最新的 daily 複製成 accounts.db 重開；不行就換前一份
async fn recover(mut dir: tempfile::TempDir, w: &World, m: &mut Model, log: &mut Vec<String>) -> Result<H, Fail> {
    let names = backup_names(&dir.path().join("backups"));
    let mut daily: Vec<_> = names.iter().filter(|n| n.starts_with("daily-")).cloned().collect();
    daily.sort();
    daily.reverse();
    let mut snaps: Vec<(i64, String)> = names
        .iter()
        .filter_map(|n| n.strip_prefix("snap-")?.split_once('-')?.0.parse().ok().map(|ms: i64| (ms, n.clone())))
        .collect();
    snaps.sort();
    snaps.reverse();
    let cands: Vec<String> = daily.into_iter().chain(snaps.into_iter().map(|(_, n)| n)).collect();
    for (n, name) in cands.iter().enumerate() {
        let moved = dir.path().join(format!("moved-{n}"));
        std::fs::create_dir_all(&moved).unwrap();
        for f in ["accounts.db", "accounts.db-wal", "accounts.db-shm"] {
            let _ = std::fs::rename(dir.path().join(f), moved.join(f));
        }
        std::fs::copy(dir.path().join("backups").join(name), dir.path().join("accounts.db")).unwrap();
        let before = tree_hash(&dir.path().join("backups"));
        match start(dir, w) {
            Ok(h2) => {
                if tree_hash(&h2.backups_dir()) != before {
                    return Err("I18 startup after manual recovery changed the backups".into());
                }
                log.push(format!("  (recovered from {name})"));
                m.replaced = true;
                m.keycheck_bad = false;
                return Ok(h2);
            }
            Err((d, e)) => {
                if tree_hash(&d.path().join("backups")) != before {
                    return Err("I18 refused startup (manual recovery) changed the backups".into());
                }
                log.push(format!("  recovery from {name} refused: {}", e.chars().take(100).collect::<String>()));
                dir = d;
            }
        }
    }
    if cands.is_empty() {
        // 沒有任何備份：照「從頭開始」移走 accounts.db、keyring.dpapi、backups
        let moved = dir.path().join("moved-start-over");
        std::fs::create_dir_all(&moved).unwrap();
        for f in ["accounts.db", "accounts.db-wal", "accounts.db-shm", lam::vault::KEYRING_FILE, "backups"] {
            let _ = std::fs::rename(dir.path().join(f), moved.join(f));
        }
        match start(dir, w) {
            Ok(h2) => {
                log.push("  (started over)".into());
                m.replaced = true;
                m.keycheck_bad = false;
                return Ok(h2);
            }
            Err((_, e)) => return Err(format!("R2 starting over is refused too: {e}")),
        }
    }
    Err(format!("R2 no backup brings the assistant back by the documented steps ({} tried)", cands.len()))
}

async fn apply(h: H, m: &mut Model, log: &mut Vec<String>, op: &Op) -> Result<H, Fail> {
    match op.clone() {
        Op::Create { k, pw, by_login } => {
            let mut body = if by_login {
                json!({ "login_name": format!("login-p{k}") })
            } else {
                json!({ "nickname": format!("nick{k}"), "riot_id": format!("N{k}#TW2") })
            };
            if pw {
                body["password"] = json!(format!("pw-{k}"));
                m.pw_owner.insert(format!("pw-{k}").into_bytes(), k);
            }
            checked(&h, log, "POST", "/api/accounts", Some(body)).await?;
        }
        Op::Import { k, n, pw } => {
            let text: String = (0..n)
                .map(|i| {
                    let j = (k + i) % (NID + 2);
                    if pw {
                        m.pw_owner.insert(format!("ipw{j}").into_bytes(), j);
                    }
                    format!("imp{j},login-p{j},{},N{j}#TW2,TW2,\n", if pw { format!("ipw{j}") } else { String::new() })
                })
                .collect();
            let (_, preview) = checked(&h, log, "POST", "/api/import/preview", Some(json!({ "text": text }))).await?;
            let before: HashSet<String> = h.rows().into_iter().map(|r| r.id).collect();
            let (s, res) = checked(&h, log, "POST", "/api/import", Some(json!({ "text": text }))).await?;
            import_fidelity(&preview, &before, &h.rows(), s, &res)?;
        }
        Op::ImportX { k, n, v } => {
            let mut text = String::new();
            if v == 0 || v == 3 {
                text.push('\u{feff}');
            }
            match v {
                0 => text.push_str("暱稱,登入帳號,密碼,Riot ID,區服,備註\n"),
                1 => text.push_str("暱稱\t登入帳號\t密碼\tRiot ID\t區服\t備註\n"),
                4 => text.push_str("名稱,帳號,密碼\n"),
                _ => {}
            }
            let mut expect = HashMap::new();
            for i in 0..n {
                let j = (k + i) % (NID + 2);
                let (line, login, nick, pw, notes) = importx_line(v, j);
                text.push_str(&line);
                text.push('\n');
                expect.insert(login, (nick, pw.clone(), notes));
                m.pw_owner.insert(pw.into_bytes(), j);
            }
            let (_, preview_v) = checked(&h, log, "POST", "/api/import/preview", Some(json!({ "text": text }))).await?;
            let preview = preview_v.as_array().cloned().unwrap_or_default();
            if [0, 1, 4].contains(&v) && preview.first().and_then(|r| r["status"].as_str()) != Some("header") {
                return Err(format!("I19 header row not recognised (variant {v}): {:?}", preview.first()));
            }
            let new_logins: Vec<String> = preview
                .iter()
                .filter(|r| r["status"] == "new")
                .filter_map(|r| r["login_name"].as_str().map(str::to_string))
                .collect();
            let before: HashSet<String> = h.rows().into_iter().map(|r| r.id).collect();
            let (s, res) = checked(&h, log, "POST", "/api/import", Some(json!({ "text": text }))).await?;
            import_fidelity(&preview_v, &before, &h.rows(), s, &res)?;
            if s == StatusCode::OK {
                if res["imported"].as_u64() != Some(new_logins.len() as u64) {
                    return Err(format!(
                        "I19 imported {} but preview had {} new rows",
                        res["imported"],
                        new_logins.len()
                    ));
                }
                let rows = h.rows();
                for r in rows.iter().filter(|r| !before.contains(&r.id)) {
                    if ["暱稱", "名稱"].contains(&r.nickname.as_str())
                        || r.login_name.as_deref().is_some_and(|l| ["登入帳號", "帳號"].contains(&l))
                    {
                        return Err(format!("I19 header row imported as an account {}", r.id));
                    }
                    if r.nickname.contains('\u{feff}') || r.nickname.contains('\t') || r.nickname.contains(',') {
                        return Err(format!("I19 nickname {:?} carries separators/BOM", r.nickname));
                    }
                    let Some(l) = &r.login_name else {
                        return Err(format!("I19 imported row {} lost its login", r.id));
                    };
                    let Some((nick, pw, _notes)) = expect.get(l) else {
                        return Err(format!("I19 imported row with unexpected login {l:?}"));
                    };
                    if &r.nickname != nick {
                        return Err(format!("I19 nickname {:?} != {nick:?}", r.nickname));
                    }
                    if r.pw_plain.as_deref() != Some(pw.as_bytes()) {
                        return Err(format!(
                            "I19 password of {l} is {:?}, expected {pw:?}",
                            r.pw_plain.as_ref().map(|p| String::from_utf8_lossy(p).to_string())
                        ));
                    }
                }
            }
        }
        Op::SetPw { a, remove } => {
            if let Some(id) = pick(&h, a).await {
                let row = h.rows().into_iter().find(|r| r.id == id);
                let owner = row
                    .and_then(|r| r.login_name)
                    .and_then(|l| l.strip_prefix("login-p").and_then(|n| n.parse::<usize>().ok()));
                let pw = format!("set-{}-{}", owner.map_or("x".into(), |o| o.to_string()), m.blob_n);
                m.blob_n += 1;
                if let Some(o) = owner {
                    m.pw_owner.insert(pw.clone().into_bytes(), o);
                }
                let body = if remove { json!({ "password": null }) } else { json!({ "password": pw }) };
                m.explicit.insert(id.clone());
                checked(&h, log, "PUT", &format!("/api/accounts/{id}/password"), Some(body)).await?;
            }
        }
        Op::Life { a, to } => {
            if let Some(id) = pick(&h, a).await {
                let to = ["Active", "Archived"][to];
                let body = json!({ "to": to });
                // 封存與復原不動憑證：不放進 `explicit`，L2、L5 照樣檢查這一筆
                checked(&h, log, "POST", &format!("/api/accounts/{id}/lifecycle"), Some(body)).await?;
            }
        }
        Op::Delete { a } => {
            if let Some(id) = pick(&h, a).await {
                m.explicit.insert(id.clone());
                checked(&h, log, "DELETE", &format!("/api/accounts/{id}"), None).await?;
            }
        }
        Op::Link { a, confirm } => {
            if let Some(id) = pick(&h, a).await {
                link_full(&h, m, log, &id, confirm).await?;
            }
        }
        Op::LinkChain { k, recs } => {
            {
                let mut s = h.riot.s();
                s.running = true;
                s.signed_in = None;
                s.session_file = None;
                s.league = LeagueState::NotRunning;
                s.game_running = false;
            }
            checked_quiet(&h, "GET", "/api/status").await?;
            let b = m.fresh_blob(k, true);
            h.riot.user_logs_in(&b, ident(k));
            h.riot.s().running = true;
            log.push(format!("  (user signs in as {k})"));
            for ra in recs {
                if let Some(id) = pick(&h, ra).await {
                    let before: HashMap<String, Row> = h.rows().into_iter().map(|r| (r.id.clone(), r)).collect();
                    link_full(&h, m, log, &id, true).await?;
                    let after = h.rows();
                    m.observe_keys(&before, &after, true);
                    dup_check(&after, "inside a link chain")?;
                }
            }
        }
        Op::Switch { a, script } => {
            if let Some(id) = pick(&h, a).await {
                run_switch(&h, m, log, &id, script).await?;
            }
        }
        Op::SwitchCurrent { script } => {
            let cur = h.riot.s().signed_in.clone();
            if let Some(i) = cur
                && let Some(r) = h.rows().into_iter().find(|r| r.sess_puuid.as_deref() == Some(i.puuid.as_str()))
            {
                run_switch(&h, m, log, &r.id, script).await?;
            }
        }
        Op::ManualLogin { k, persistent } => {
            let k = k % NID;
            {
                let mut s = h.riot.s();
                s.running = true;
                s.signed_in = None;
                s.session_file = None;
                s.league = LeagueState::NotRunning;
                s.game_running = false;
            }
            checked_quiet(&h, "GET", "/api/status").await?;
            let b = m.fresh_blob(k, persistent);
            if persistent {
                h.riot.user_logs_in(&b, ident(k));
                h.riot.s().running = true;
            } else {
                m.loose.insert(b.clone(), k);
                let mut s = h.riot.s();
                s.running = true;
                s.session_file = Some(b.clone());
                s.signed_in = Some(ident(k));
            }
        }
        Op::CloseClient => {
            let mut s = h.riot.s();
            s.running = false;
            s.signed_in = None;
            s.league = LeagueState::NotRunning;
            s.game_running = false;
        }
        Op::Logout => {
            let mut s = h.riot.s();
            if s.running {
                s.signed_in = None;
                s.session_file = None;
                s.league = LeagueState::NotRunning;
                s.game_running = false;
            }
        }
        Op::SetPhase { p } => {
            {
                let mut s = h.riot.s();
                s.league = if !(s.running && s.signed_in.is_some()) || p == PHASES.len() + 1 {
                    LeagueState::NotRunning
                } else if p == PHASES.len() {
                    LeagueState::Unknown("讀不到".into())
                } else {
                    LeagueState::Phase(PHASES[p].into())
                };
                s.game_running = matches!(&s.league, LeagueState::Phase(x) if x == "InProgress");
            }
            lam::rank::game_tick(&h.app);
        }
        Op::Rotate => {
            let cur = {
                let s = h.riot.s();
                s.signed_in.clone().zip(s.session_file.clone())
            };
            if let Some((id, old)) = cur
                && h.riot.s().sessions.contains_key(&old)
            {
                let k = ident_of_puuid(&id.puuid).unwrap();
                let b = m.fresh_blob(k, true);
                h.riot.register(&b, id);
                let mut s = h.riot.s();
                s.session_file = Some(b);
                s.sessions.remove(&old);
            }
        }
        Op::ExpireBlobs { k } => {
            let p = format!("p{}", k % NID);
            let mut s = h.riot.s();
            let cur = s.session_file.clone();
            s.sessions.retain(|b, id| id.puuid != p || Some(b) == cur.as_ref());
        }
        Op::Advance { days } => {
            h.clock.advance(days * DAY);
            h.app.tick();
        }
        Op::AdvanceQuiet { days } => h.clock.advance(days * DAY),
        Op::Tick => h.app.tick(),
        Op::Restore { b } => {
            do_restore(&h, m, log, b).await?;
        }
        Op::Restart => {
            let before = Arc::as_ptr(&h.app);
            let h = restart_with(h, m, log, Fix::None).await?;
            note_run_daily(&h, m, before);
            return Ok(h);
        }
        Op::CrashRestart { mode } => {
            let before = Arc::as_ptr(&h.app);
            let h = restart_with(h, m, log, Fix::Crash(mode)).await?;
            note_run_daily(&h, m, before);
            return Ok(h);
        }
        Op::Lock => {
            checked(&h, log, "POST", "/api/lock", None).await?;
        }
        Op::Unlock => {
            checked(&h, log, "POST", "/api/unlock", None).await?;
        }
        Op::PatchRiot { a, k } => {
            if let Some(id) = pick(&h, a).await {
                m.tainted.insert(id.clone());
                checked(
                    &h,
                    log,
                    "PATCH",
                    &format!("/api/accounts/{id}"),
                    Some(json!({ "riot_id": format!("N{k}#TW2") })),
                )
                .await?;
            }
        }
        Op::PatchMisc { a, v, k } => {
            let rows = h.rows();
            if !rows.is_empty() {
                let r = &rows[a % rows.len()];
                // 使用者手動改登入帳號、Riot ID：密碼還是這一筆的（I14、I9 不算它）
                m.tainted.insert(r.id.clone());
                let other =
                    rows.iter().find(|o| o.id != r.id && o.login_name.is_some()).and_then(|o| o.login_name.clone());
                let cur = r.login_name.clone();
                let body = match v {
                    0 => json!({ "login_name": format!("login-x{a}") }),
                    1 => json!({ "login_name": null }),
                    2 => json!({ "login_name": cur }),
                    3 => json!({ "login_name": cur.as_deref().map_or("LOGIN-X".into(), str::to_uppercase) }),
                    4 => json!({ "login_name": format!("  {}  ", cur.as_deref().unwrap_or("login-z")) }),
                    5 => json!({ "riot_id": format!("N{k}#TW2") }),
                    6 => json!({ "nickname": format!("改名{a}") }),
                    7 => json!({ "login_name": 123 }),
                    8 => json!({ "expect": { "login_name": cur }, "login_name": "login-y" }),
                    9 => json!({ "login_name": other }),
                    10 => json!({ "login_name": "" }),
                    _ => json!({ "login_name": cur.as_deref().map(|c| format!("{c}\u{301}")), "notes": "x" }),
                };
                checked(&h, log, "PATCH", &format!("/api/accounts/{}", r.id), Some(body)).await?;
            }
        }
        Op::Corrupt { a, what, mode } => {
            let db = h.dir.path().join("accounts.db");
            let c = rusqlite::Connection::open(&db).unwrap();
            c.busy_timeout(Duration::from_secs(5)).unwrap();
            m.corrupt_n += 1;
            let junk: Vec<u8> =
                Sha256::digest(format!("junk{}", m.corrupt_n)).iter().chain([1u8; 12].iter()).copied().collect();
            {
                let rows = h.rows();
                if !rows.is_empty() {
                    let r = &rows[a % rows.len()];
                    let (col, cur, plain) = if what == 0 {
                        ("password_enc", r.pw.clone(), r.pw_plain.clone())
                    } else {
                        ("session_blob_enc", r.sess.clone(), r.sess_plain.clone())
                    };
                    if let Some(cur) = cur {
                        let new = match mode {
                            0 => junk,
                            1 => {
                                m.other_keys().seal_password("x", &plain.unwrap_or_else(|| b"x".to_vec())).unwrap().data
                            }
                            2 => cur[..cur.len().min(5)].to_vec(),
                            _ => {
                                let mut c2 = cur.clone();
                                let n = c2.len() - 1;
                                c2[n] ^= 0x01;
                                c2
                            }
                        };
                        c.execute(
                            &format!("UPDATE accounts SET {col} = ?1 WHERE id = ?2"),
                            rusqlite::params![new, r.id],
                        )
                        .unwrap();
                        log.push(format!("  ({col} of {} damaged, mode {mode})", r.id));
                    }
                }
            }
        }
        Op::Hold { b } => {
            let mut names: Vec<_> = std::fs::read_dir(h.backups_dir())
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "db"))
                .collect();
            names.sort();
            if !names.is_empty()
                && let Ok(f) = std::fs::OpenOptions::new().read(true).share_mode(1).open(&names[b % names.len()])
            {
                m.held.push(f);
            }
        }
        Op::Release => m.held.clear(),
        Op::Sync => {
            checked(&h, log, "POST", "/api/sync", None).await?;
        }
    }
    Ok(h)
}

/// 每一步之後的不變式
async fn check(h: &H, m: &mut Model, op: &Op) -> Result<(), Fail> {
    let rows = h.rows();
    let restoring = matches!(op, Op::Restore { .. }) || m.replaced;
    let linking = matches!(op, Op::Link { .. } | Op::LinkChain { .. });
    let captured = std::mem::take(&mut m.captured);
    let prev: HashMap<String, Row> = m.prev.iter().map(|r| (r.id.clone(), r.clone())).collect();
    // 這一步之前就是「還原後、還沒寫過檔」的狀態，才豁免（這一步的換檔發生在寫檔之前）
    let stale = m.verified_stale;
    let calls = h.riot.calls();
    let wrote = calls.get(m.calls_seen.min(calls.len())..).is_some_and(|c| c.iter().any(|c| c == "write"));
    m.calls_seen = calls.len();
    // 只豁免「資料整份被換掉」（照說明手動換回備份、當機回捲）：meta 跟著舊檔回來（JRN2-3，已接受）。
    // 用助手的還原不換 meta，不豁免（閘門：seed 1–60 × 300 步在這個範圍下全部通過）
    m.verified_stale = m.replaced || (stale && !wrote);

    if !restoring {
        for p in prev.values() {
            let now = rows.iter().find(|r| r.id == p.id);
            let pw_gone = p.pw.is_some() && now.is_none_or(|r| r.pw.is_none());
            // 永久刪除：這筆的密碼與登入狀態銷毀（金鑰刪掉），連當下已經沒有的（例如被還原弄不見、只剩在舊備份裡的）
            // 也算（審查紀錄 seed 40）。不能只在「這一步密文不見了」時才算（閘門：seed 55 模型錯）
            let ended_here = now.is_none();
            if !linking {
                // 銷毀當下別筆用著的金鑰不靠「這筆拿過」刪（`Ring::forget_password`、`forget_login` 的 used／held）
                let others = || prev.values().filter(|o| o.id != p.id);
                if ended_here || pw_gone {
                    let used: HashSet<&String> = others().filter_map(|o| o.pw_key.as_ref()).collect();
                    let mut kill: Vec<String> = m
                        .key_holders
                        .iter()
                        .filter(|(k, h)| h.contains(&p.id) && !used.contains(k))
                        .map(|(k, _)| k.clone())
                        .collect();
                    kill.extend(p.pw_key.clone());
                    for k in kill {
                        m.key_holders.remove(&k);
                        m.dead_keys.insert(k);
                    }
                }
                if ended_here {
                    let held: HashSet<&String> = others().filter_map(|o| o.sess_puuid.as_ref()).collect();
                    let mut puuids: Vec<String> = m
                        .login_holders
                        .iter()
                        .filter(|(pu, h)| h.contains(&p.id) && !held.contains(pu))
                        .map(|(pu, _)| pu.clone())
                        .collect();
                    puuids.extend(p.sess_puuid.clone());
                    // 這一步裡先切帳保存了登入、接著才刪掉：上一步的紀錄還沒有這份登入
                    puuids.extend(captured.iter().filter(|(id, _, _)| *id == p.id).map(|(_, pu, _)| pu.clone()));
                    for pu in puuids {
                        if let Some(k) = m.login_key.remove(&pu) {
                            m.dead_keys.insert(k);
                        }
                        m.login_holders.remove(&pu);
                    }
                    if let Some(k) = &p.sess_key {
                        m.dead_keys.insert(k.clone());
                    }
                }
            }
        }
    }
    // 損毀（直接改密文）不是保存：密文換了也不算重新保存登入
    if !restoring && !matches!(op, Op::Corrupt { .. }) {
        m.observe_keys(&prev, &rows, linking);
    }
    for r in &rows {
        // I2 已銷毀的金鑰不回到資料庫：還原、照拒絕訊息換回舊的備份、當機回捲之後，金鑰不在的密文都當作沒有、清掉
        if r.pw_key.as_ref().is_some_and(|k| m.dead_keys.contains(k)) {
            return Err(format!("I2 a password with a destroyed key is back on {}", r.id));
        }
        if r.sess_key.as_ref().is_some_and(|k| m.dead_keys.contains(k)) {
            return Err(format!("I2b a login with a destroyed key is back on {} ({:?})", r.id, r.sess_puuid));
        }
        // I1 只有兩種狀態（第 11 版）
        if !["Active", "Archived"].contains(&r.lifecycle.as_str()) {
            return Err(format!("I1 {} has lifecycle {}", r.id, r.lifecycle));
        }
        // I14 密碼跟著它的登入帳號：明文認得出是哪個登入帳號的，就不能出現在別的登入帳號名下
        if let Some(plain) = &r.pw_plain
            && let Some(k) = m.pw_owner.get(plain)
            && !m.tainted.contains(&r.id)
            && r.login_name.as_ref().is_some_and(|l| *l != format!("login-p{k}"))
        {
            return Err(format!("I14 password of login-p{k} stored on {} whose login is {:?}", r.id, r.login_name));
        }
    }
    let mut puuids = HashSet::new();
    for r in &rows {
        if let Some(p) = &r.sess_puuid
            && !puuids.insert(p.clone())
        {
            return Err(format!("I4 puuid {p} linked twice"));
        }
    }
    // I5（嚴格版）：不分是否確認過，Riot ID 與登入帳號都不重複
    dup_check(&rows, &format!("after {op:?}"))?;
    let registry = h.riot.s().sessions.clone();
    for r in &rows {
        let (Some(plain), Some(pu)) = (&r.sess_plain, &r.sess_puuid) else { continue };
        let owner =
            registry.get(plain).map(|i| i.puuid.clone()).or_else(|| m.loose.get(plain).map(|k| format!("p{k}")));
        if let Some(o) = &owner
            && o != pu
        {
            return Err(format!("I9 {} saved login is {o}'s file but recorded as {pu}", r.id));
        }
        if let (Some(k), Some(j)) = (ident_of_riot(&r.riot_id), ident_of_puuid(pu))
            && k != j
            && !m.tainted.contains(&r.id)
        {
            return Err(format!("I9 {} riot id N{k} but saved login is p{j}", r.id));
        }
        let changed = prev.get(&r.id).is_some_and(|p| p.sess_plain.is_some() && p.sess_plain != r.sess_plain);
        let was_linked = prev.get(&r.id).is_some_and(|p| p.sess_status.as_deref() == Some("Linked"));
        if changed
            && was_linked
            && !linking
            && !restoring
            && r.sess_status.as_deref() == Some("Linked")
            && !registry.contains_key(plain)
            && !stale
        {
            return Err(format!(
                "I9 {} working saved login replaced by an unusable file {}",
                r.id,
                String::from_utf8_lossy(plain)
            ));
        }
    }
    // L2 快速登入不會默默不見、L5 密碼不遺失：除非使用者這一步明確改了那一筆（`Model::explicit`）、
    // 還原或換掉整份資料、連結搬到別筆（L5 要求還在某一筆）、或這一步把密文弄壞。轉狀態（封存、復原）不動憑證，照樣檢查
    if !restoring && !matches!(op, Op::Corrupt { .. }) {
        let cur: HashMap<&str, &Row> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
        for p in prev.values().filter(|p| !m.explicit.contains(&p.id)) {
            let r = cur.get(p.id.as_str()).copied();
            if p.usable_login(&registry)
                && !linking
                && !stale
                && let Some(r) = r
                && r.sess_plain != p.sess_plain
                && !r.usable_login(&registry)
            {
                return Err(format!(
                    "L2 {} lost its usable saved login {} (now {:?}) after {op:?}",
                    r.id,
                    String::from_utf8_lossy(p.sess_plain.as_deref().unwrap_or_default()),
                    r.sess_plain.as_ref().map(|s| String::from_utf8_lossy(s).to_string())
                ));
            }
            if let Some(x) = &p.pw_plain {
                let kept = if linking {
                    rows.iter().any(|o| o.pw_plain.as_ref() == Some(x))
                } else {
                    r.is_some_and(|r| r.pw_plain.as_ref() == Some(x))
                };
                if !kept {
                    return Err(format!(
                        "L5 password {} of {} disappeared after {op:?} (row now {:?})",
                        String::from_utf8_lossy(x),
                        p.id,
                        r.map(|r| (&r.lifecycle, r.pw.is_some()))
                    ));
                }
            }
        }
    }
    m.explicit.clear();
    let (_, st) = checked_quiet(h, "GET", "/api/status").await?;
    // I12 損毀列一定出現在狀態裡（而且只有它們）
    let mut want: Vec<String> = rows.iter().filter(|r| r.damaged()).map(|r| r.nickname.clone()).collect();
    let mut got: Vec<String> = st["damaged_secrets"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    want.sort();
    got.sort();
    if want != got {
        return Err(format!("I12 status.damaged_secrets {got:?} but undecryptable rows are {want:?}"));
    }
    let signed = {
        let s = h.riot.s();
        s.signed_in.clone().filter(|_| s.running)
    };
    let rows2 = h.rows();
    let expect = signed
        .as_ref()
        .and_then(|i| rows2.iter().find(|r| r.sess_puuid.as_deref() == Some(i.puuid.as_str())).map(|r| r.id.clone()));
    if st["current_account_id"].as_str().map(str::to_string) != expect {
        return Err(format!(
            "I6 current_account_id {} but client is {:?} -> {:?}",
            st["current_account_id"],
            signed.map(|i| i.puuid),
            expect
        ));
    }
    // I20 已銷毀的金鑰，資料夾裡哪裡都沒有了：資料庫與每一份備份裡用它的密文都解不開。
    // L7 沒銷毀的金鑰不會被刪：資料庫與每一份備份裡用它（模型見過）的密文照樣找得到金鑰（損毀的另外算，不是金鑰不在）
    let keys = h.keys();
    let mut files: Vec<(String, std::path::PathBuf)> = backup_names(&h.backups_dir())
        .into_iter()
        .map(|n| {
            let p = h.backups_dir().join(&n);
            (n, p)
        })
        .collect();
    files.push(("accounts.db".into(), h.dir.path().join("accounts.db")));
    for (name, path) in files {
        let Ok(rows) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read_rows(&path, keys.as_ref())))
        else {
            continue;
        };
        for r in rows {
            for (what, data, key, state) in
                [("password", &r.pw, &r.pw_key, r.pw_state), ("login", &r.sess, &r.sess_key, r.sess_state)]
            {
                let (Some(_), Some(key)) = (data, key) else { continue };
                if m.dead_keys.contains(key) && state != Some(Unopened::Destroyed) {
                    let ring = std::fs::read(h.dir.path().join(lam::vault::KEYRING_FILE)).unwrap_or_default();
                    let ring = String::from_utf8_lossy(ring.strip_prefix(b"fake:").unwrap_or(&ring)).to_string();
                    let entry = ring.split('{').find(|e| e.contains(key.as_str())).unwrap_or("").to_string();
                    let users: Vec<&String> =
                        rows2.iter().filter(|o| o.pw_key.as_ref() == Some(key)).map(|o| &o.id).collect();
                    return Err(format!(
                        "I20 {name}: the destroyed {what} of {} still opens after {op:?} (keyring entry {entry}; live rows using it {users:?})",
                        r.id
                    ));
                }
                if !m.dead_keys.contains(key) && m.seen_keys.contains(key) && state == Some(Unopened::Destroyed) {
                    return Err(format!(
                        "L7 {name}: the live {what} key of {} was deleted after {op:?} (puuid {:?}, login holders {:?}, key holders {:?})",
                        r.id,
                        r.sess_puuid,
                        r.sess_puuid.as_ref().and_then(|p| m.login_holders.get(p)),
                        m.key_holders.get(key)
                    ));
                }
            }
        }
    }
    // I16 剛還原建的還原前快照，緊接著的 tick（時間沒前進）不會刪掉它
    if matches!(op, Op::Tick)
        && let Some(snap) = &m.fresh_snap
        && !h.backups_dir().join(snap).exists()
    {
        return Err(format!("I16 the undo snapshot {snap} was deleted by the next tick"));
    }
    if !matches!(op, Op::Restore { .. } | Op::Tick) {
        m.fresh_snap = None;
    }
    let mut daily = 0;
    let mut snaps: HashMap<String, usize> = HashMap::new();
    let mut restart = 0;
    for e in std::fs::read_dir(h.backups_dir()).unwrap().flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n.starts_with("daily-") && n.ends_with(".db") {
            daily += 1;
        }
        if let Some(reason) = n.strip_prefix("snap-").and_then(|r| r.split_once('-')).map(|(_, r)| r.to_string()) {
            if reason == "restart.db" {
                restart += 1;
            } else {
                *snaps.entry(reason).or_default() += 1;
            }
        }
    }
    let snaps = snaps.values().copied().max().unwrap_or(0);
    if m.grace > 0 {
        m.grace -= 1;
    }
    if !m.held.is_empty() {
        m.grace = u32::MAX;
    }
    // restart 快照（重開前的 daily，r8 方案 A）依時間輪替、最多 10 份；daily 依時間輪替、最多 30 份（`KEEP_DAILY_CAP`，2026-11-07 起保留 14 天）；其他原因各 3 份
    if (daily > 30 || snaps > 3 || restart > 10) && m.grace == 0 {
        return Err(format!("I10 too many backups daily={daily} snaps={snaps} restart={restart}"));
    }
    // A1 前一次執行寫的今天的 daily 不被覆寫（r8 方案 A）：它的列第一次變了（或它不見了），同樣的列一定在某一份 restart 快照裡。
    // 換日之後它不再是今天的，不會被另存，也不會被覆寫，不再追蹤
    if let Some((name, rows0)) = m.run_daily.clone() {
        if today_daily(h) != name {
            m.run_daily = None;
        } else if stripped_rows(&h.backups_dir().join(&name)).as_ref() != Some(&rows0) {
            let aside = backup_names(&h.backups_dir())
                .into_iter()
                .filter(|n| n.ends_with("-restart.db"))
                .any(|n| stripped_rows(&h.backups_dir().join(&n)).as_ref() == Some(&rows0));
            if !aside {
                return Err(format!(
                    "A1 the previous run's {name} changed after {op:?} but no restart snapshot holds its rows"
                ));
            }
            m.run_daily = None;
        }
    }
    m.prev = rows2;
    m.replaced = false;
    Ok(())
}

async fn run_ops(ops: &[Op], verbose: bool) -> Result<u32, (usize, Fail, Vec<String>)> {
    let mut h = build();
    let mut m = Model::new();
    let mut log = Vec::new();
    for k in 0..NID {
        h.riot.register(format!("b{k}-0").as_bytes(), ident(k));
    }
    let _ = h.call("POST", "/api/unlock", None).await;
    for (i, op) in ops.iter().enumerate() {
        log.push(format!("#{i} {op:?}"));
        if i == 0 || !matches!(ops[i - 1], Op::Lock) {
            let _ = h.call("POST", "/api/unlock", None).await;
        }
        let r = apply(h, &mut m, &mut log, op).await;
        h = match r {
            Ok(h) => h,
            Err(e) => return Err((i, e, log)),
        };
        tokio::time::sleep(Duration::from_millis(1)).await;
        if let Err(e) = check(&h, &mut m, op).await {
            if verbose {
                eprintln!("{}", log.join("\n"));
            }
            return Err((i, e, log));
        }
    }
    if std::env::var("JRN_DUMP").is_ok() {
        eprintln!("{}", log.join("\n"));
    }
    m.held.clear();
    let H { app, router, .. } = h;
    stop(router, app);
    Ok(m.data_loss)
}

async fn shrink(mut ops: Vec<Op>, kind: &str) -> Vec<Op> {
    let same = |e: &str| e.split_whitespace().next().unwrap_or("") == kind;
    let mut chunk = ops.len() / 2;
    let mut budget: usize = std::env::var("JRN_BUDGET").ok().and_then(|s| s.parse().ok()).unwrap_or(200);
    while chunk >= 1 {
        let mut i = 0;
        while i + chunk <= ops.len() && budget > 0 {
            budget -= 1;
            let mut cand = ops.clone();
            cand.drain(i..i + chunk);
            match run_ops(&cand, false).await {
                Err((_, e, _)) if same(&e) => ops = cand,
                _ => i += 1,
            }
        }
        chunk /= 2;
    }
    ops
}

fn parse_seeds(s: &str) -> Vec<u64> {
    s.split(',')
        .flat_map(|part| match part.trim().split_once('-') {
            Some((a, b)) => match (a.trim().parse::<u64>(), b.trim().parse::<u64>()) {
                (Ok(a), Ok(b)) => (a..=b).collect(),
                _ => Vec::new(),
            },
            None => part.trim().parse().ok().into_iter().collect(),
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn random_journeys_keep_the_invariants() {
    let seeds: Vec<u64> = std::env::var("JRN_SEEDS").ok().map(|s| parse_seeds(&s)).unwrap_or_else(|| vec![1, 2, 3]);
    let steps: usize = std::env::var("JRN_STEPS").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
    let no_shrink = std::env::var("JRN_NOSHRINK").is_ok();
    let mut failures = Vec::new();
    let mut losses = 0;
    for seed in seeds {
        let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
        let ops: Vec<Op> = (0..steps).map(|_| gen_op(&mut r)).collect();
        let t = std::time::Instant::now();
        let res = run_ops(&ops, false).await;
        eprintln!(
            "seed {seed} ran in {:?}: {}",
            t.elapsed(),
            match &res {
                Ok(n) => format!("ok (crash data loss x{n})"),
                Err((i, e, _)) => format!("FAIL at {i}: {e}"),
            }
        );
        match res {
            Ok(n) => losses += n,
            Err((i, e, flog)) => {
                if std::env::var("JRN_TAIL").is_ok() {
                    let n = flog.len();
                    let keep = std::env::var("JRN_TAIL").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
                    eprintln!("---- tail of seed {seed}\n{}\n----", flog[n.saturating_sub(keep)..].join("\n"));
                }
                let kind = e.split_whitespace().next().unwrap_or("").to_string();
                if no_shrink {
                    failures.push(format!("seed {seed}: step {i}: {e}"));
                    continue;
                }
                let short = shrink(ops[..=i].to_vec(), &kind).await;
                let (_, e2, log) =
                    run_ops(&short, false).await.err().unwrap_or((0, "shrunk no longer fails".into(), vec![]));
                eprintln!("seed {seed} shrunk to {} ops: {e2}\n{}", short.len(), log.join("\n"));
                eprintln!("SHORT seed {seed}: {short:?}");
                failures.push(format!("seed {seed}: {e2} ({} ops)", short.len()));
            }
        }
    }
    eprintln!("crash restarts that silently lost data: {losses}");
    assert!(failures.is_empty(), "{failures:#?}");
}

// ---- 劇本 ----

fn id_by(h: &H, riot: &str) -> String {
    h.rows()
        .into_iter()
        .find(|r| r.riot_id.as_deref() == Some(riot))
        .map(|r| r.id)
        .unwrap_or_else(|| panic!("no {riot}"))
}

async fn step(h: &H, m: &mut Model, log: &mut Vec<String>, label: &str) {
    log.push(format!("== {label}"));
    // 劇本的步驟是直接打 API，不經過 `apply`：I16 只看「剛還原」之後緊接著的那一步
    if !label.starts_with("restore") {
        m.fresh_snap = None;
    }
    if let Err(e) = check(h, m, &Op::Tick).await {
        panic!("invariant broken after「{label}」: {e}\n{}", log.join("\n"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_journey_keeps_the_invariants() {
    let mut h = build();
    let mut m = Model::new();
    let mut log = Vec::new();
    let lg = &mut log;
    for k in 0..NID {
        h.riot.register(format!("b{k}-0").as_bytes(), ident(k));
    }
    h.call("POST", "/api/unlock", None).await;
    // 匯入 20 筆：N0–N3 是世界上真的帳號，其餘是只有資料的號
    let mut text = String::new();
    for j in 0..20 {
        let riot = if j < 4 { format!("N{j}#TW2") } else { format!("X{j}#TW2") };
        let pw = if j % 2 == 0 { format!("pw{j}") } else { String::new() };
        text.push_str(&format!("號{j},login-p{j},{pw},{riot},TW2,\n"));
    }
    checked(&h, lg, "POST", "/api/import", Some(json!({ "text": text }))).await.unwrap();
    step(&h, &mut m, lg, "import 20").await;
    let n = |h: &H, k: usize| id_by(h, &format!("N{k}#TW2"));
    // 設定快速登入：成功、登錯號、取消、逾時、再成功
    run_switch(&h, &mut m, lg, &n(&h, 0), 1).await.unwrap();
    step(&h, &mut m, lg, "enroll N0").await;
    for (script, label) in [(2, "wrong"), (3, "cancel"), (4, "timeout"), (1, "ok")] {
        run_switch(&h, &mut m, lg, &n(&h, 1), script).await.unwrap();
        step(&h, &mut m, lg, &format!("enroll N1 {label}")).await;
    }
    for k in [2, 3] {
        run_switch(&h, &mut m, lg, &n(&h, k), 1).await.unwrap();
        step(&h, &mut m, lg, &format!("enroll N{k}")).await;
    }
    // 互切：中間 token 輪換、客戶端被關、LoL 開不起來
    for round in 0..6 {
        for k in [0, 1, 2] {
            match (round + k) % 4 {
                0 => {
                    h = apply(h, &mut m, lg, &Op::Rotate).await.unwrap();
                }
                1 => {
                    h = apply(h, &mut m, lg, &Op::CloseClient).await.unwrap();
                }
                _ => {}
            }
            step(&h, &mut m, lg, &format!("world r{round} k{k}")).await;
            let script = if (round + k) % 5 == 4 { 6 } else { 0 };
            run_switch(&h, &mut m, lg, &n(&h, k), script).await.unwrap();
            step(&h, &mut m, lg, &format!("switch r{round} -> N{k} s{script}")).await;
        }
    }
    // 新增 N4（沒有密碼）、設定快速登入，登入中時間過去
    let (_, v) = checked(&h, lg, "POST", "/api/accounts", Some(json!({ "nickname": "四號", "riot_id": "N4#TW2" })))
        .await
        .unwrap();
    let t = v["id"].as_str().unwrap().to_string();
    run_switch(&h, &mut m, lg, &t, 1).await.unwrap();
    step(&h, &mut m, lg, "enroll N4").await;
    h.clock.advance(2 * DAY);
    h.app.tick();
    step(&h, &mut m, lg, "time passes while signed in").await;
    h = apply(h, &mut m, lg, &Op::CloseClient).await.unwrap();
    h.app.tick();
    step(&h, &mut m, lg, "client closed").await;
    // 封存 N1（客戶端登入著它）：憑證不動
    run_switch(&h, &mut m, lg, &n(&h, 1), 0).await.unwrap();
    let n1 = n(&h, 1);
    checked(&h, lg, "POST", &format!("/api/accounts/{n1}/lifecycle"), Some(json!({ "to": "Archived" }))).await.unwrap();
    step(&h, &mut m, lg, "archive N1").await;
    // 還原到每一份備份（含封存前留下的）
    let (_, list) = checked(&h, lg, "GET", "/api/backups", None).await.unwrap();
    for b in list.as_array().unwrap().clone() {
        h = apply(h, &mut m, lg, &Op::Restore { b: 0 }).await.unwrap();
        let _ = b;
        step(&h, &mut m, lg, "restore").await;
    }
    // 刪掉 N2 存的密碼、刪掉 N1、重開、再還原
    let n2 = n(&h, 2);
    m.explicit.insert(n2.clone());
    checked(&h, lg, "PUT", &format!("/api/accounts/{n2}/password"), Some(json!({ "password": null }))).await.unwrap();
    step(&h, &mut m, lg, "remove N2's password").await;
    checked(&h, lg, "POST", &format!("/api/accounts/{n1}/lifecycle"), Some(json!({ "to": "Archived" }))).await.unwrap();
    step(&h, &mut m, lg, "archive N1 again").await;
    checked(&h, lg, "DELETE", &format!("/api/accounts/{n1}"), None).await.unwrap();
    step(&h, &mut m, lg, "delete N1").await;
    h = h.restart();
    h.call("POST", "/api/unlock", None).await;
    step(&h, &mut m, lg, "restart").await;
    for b in 0..4 {
        h = apply(h, &mut m, lg, &Op::Restore { b }).await.unwrap();
        h.app.tick();
        step(&h, &mut m, lg, &format!("restore #{b} after restart")).await;
    }
    let H { app, router, .. } = h;
    stop(router, app);
}
