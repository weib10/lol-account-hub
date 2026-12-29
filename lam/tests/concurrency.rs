// 併發旅程（第 7 輪 CONC 收進來的）：journeys.rs 的併發版。多執行緒 runtime 同時送 API、tick、切帳、同步、還原、匯入、生命週期、link、lock/unlock；
// FakeRiot 外面包一層 SlowRiot，在每個呼叫前後插入延遲或固定的掛鉤，擴大交錯的時間窗。每一輪結束後檢查安全、活性與併發不變式（C0–C7）。
// 預設跑量很小（seed 1–2、每個 10 輪 × 10 個操作），平常的 cargo test 多花幾秒；要大量跑時用環境變數加大：
//   $env:CONC_SEEDS='1-60'; $env:CONC_ROUNDS='20'; $env:CONC_OPS='20'; cargo test --release --test concurrency -- --nocapture
//   CONC_DELAY_US：每次呼叫前後最多插多少微秒（預設 3000）；CONC_TAIL：失敗時印最後幾步；CONC_STATS：印各操作的回應統計
#![allow(clippy::too_many_lines)]
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use lam::app::{App, Deps};
use lam::fakes::{FakeClock, FakeKeystore, FakeOs, FakeRiot, identity};
use lam::model::RankValue;
use lam::platform::{
    AccountStatus, ClientState, FromLeague, Identity, LeagueState, RankedStats, RiotPlatform, Timing, Wallet,
};
use serde_json::{Value, json};
use tower::ServiceExt;

const PORT: u16 = 41739;
const T0: i64 = 1_790_000_000_000;
const NID: usize = 5;

fn timing() -> Timing {
    Timing {
        poll: Duration::from_millis(2),
        shutdown: Duration::from_secs(1),
        verify: Duration::from_millis(300),
        awaiting_user: Duration::from_millis(400),
        identity_settle: Duration::from_millis(200),
        rank_retry: Duration::from_millis(1),
        rank_retries: 1,
        starting_grace: Duration::from_millis(100),
        login_settle: Duration::ZERO,
        client_restarts: 2,
        patch_stall: Duration::from_millis(300),
        settings_flush: Duration::from_millis(100),
    }
}

fn ident(k: usize) -> Identity {
    identity(&format!("p{k}"), &format!("N{k}#TW2"))
}

fn ident_of_puuid(p: &str) -> Option<usize> {
    p.strip_prefix('p')?.parse().ok()
}

fn ident_of_riot(r: &str) -> Option<usize> {
    r.strip_prefix('N')?.split_once('#')?.0.parse().ok()
}

// ---- SlowRiot：延遲與掛鉤 ----

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum When {
    Before,
    After,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Arg {
    Any,
    WriteSome,
    WriteNone,
}

struct Hook {
    method: &'static str,
    when: When,
    arg: Arg,
    f: Box<dyn FnOnce() + Send>,
}

/// LCU 回報的牌位與等級把「是誰的、第幾版」編進數字：lp = 1000*k + 版本
struct SlowRiot {
    inner: Arc<FakeRiot>,
    seed: AtomicU64,
    max_delay_us: AtomicU64,
    n: AtomicU64,
    hooks: Mutex<Vec<Hook>>,
    version: AtomicI64,
    /// 牌位讀取：（讀到時的版本、puuid）
    reads: Mutex<Vec<(i64, String)>>,
}

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

impl SlowRiot {
    fn new(inner: Arc<FakeRiot>) -> SlowRiot {
        SlowRiot {
            inner,
            seed: AtomicU64::new(1),
            max_delay_us: AtomicU64::new(0),
            n: AtomicU64::new(0),
            hooks: Mutex::new(Vec::new()),
            version: AtomicI64::new(1),
            reads: Mutex::new(Vec::new()),
        }
    }

    /// 在 `method` 之前或之後跑一次 `f`：寫固定交錯的劇本用（隨機跑量不用它）
    #[allow(dead_code)]
    fn hook(&self, method: &'static str, when: When, arg: Arg, f: impl FnOnce() + Send + 'static) {
        self.hooks.lock().unwrap().push(Hook { method, when, arg, f: Box::new(f) });
    }

    fn run_hooks(&self, method: &'static str, when: When, arg: Arg) {
        let hook = {
            let mut hooks = self.hooks.lock().unwrap();
            let i =
                hooks.iter().position(|h| h.method == method && h.when == when && (h.arg == Arg::Any || h.arg == arg));
            i.map(|i| hooks.remove(i))
        };
        if let Some(h) = hook {
            (h.f)();
        }
    }

    fn jitter(&self, method: &str) {
        let max = self.max_delay_us.load(Ordering::Relaxed);
        if max == 0 {
            return;
        }
        let n = self.n.fetch_add(1, Ordering::Relaxed);
        let mh = method.bytes().fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(u64::from(b)));
        let h = mix(self.seed.load(Ordering::Relaxed) ^ mix(n) ^ mh);
        // 一半的呼叫不延遲，另一半延遲 0..max
        if h & 1 == 0 {
            std::thread::sleep(Duration::from_micros((h >> 1) % max));
        }
    }

    fn wrap<T>(&self, method: &'static str, arg: Arg, f: impl FnOnce() -> T) -> T {
        self.run_hooks(method, When::Before, arg);
        self.jitter(method);
        let v = f();
        self.jitter(method);
        self.run_hooks(method, When::After, arg);
        v
    }

    fn league_who(&self) -> Result<(String, i64), String> {
        let s = self.inner.s();
        if !s.running {
            return Err("LoL 尚未開啟".into());
        }
        let id = s.signed_in.as_ref().ok_or("LoL 沒有登入")?;
        Ok((id.puuid.clone(), self.version.load(Ordering::SeqCst)))
    }
}

impl RiotPlatform for SlowRiot {
    fn client_state(&self) -> ClientState {
        self.wrap("client_state", Arg::Any, || self.inner.client_state())
    }
    fn league_state(&self) -> LeagueState {
        self.wrap("league_state", Arg::Any, || self.inner.league_state())
    }
    fn game_running(&self) -> bool {
        self.wrap("game_running", Arg::Any, || self.inner.game_running())
    }
    fn other_riot_game(&self) -> Option<String> {
        self.wrap("other_riot_game", Arg::Any, || self.inner.other_riot_game())
    }
    fn shutdown(&self, timeout: Duration) -> Result<(), String> {
        self.wrap("shutdown", Arg::Any, || self.inner.shutdown(timeout))
    }
    fn client_installed(&self) -> Result<(), String> {
        self.wrap("client_installed", Arg::Any, || self.inner.client_installed())
    }
    fn read_session(&self) -> Result<Option<Vec<u8>>, String> {
        self.wrap("read_session", Arg::Any, || self.inner.read_session())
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
        let arg = if blob.is_some() { Arg::WriteSome } else { Arg::WriteNone };
        self.wrap("write_session", arg, || self.inner.write_session(blob))
    }
    fn launch_league(&self) -> Result<(), String> {
        self.wrap("launch_league", Arg::Any, || self.inner.launch_league())
    }
    fn open_league(&self) -> Result<(), String> {
        self.wrap("open_league", Arg::Any, || self.inner.open_league())
    }
    fn league_patch(&self) -> lam::platform::LeaguePatch {
        self.wrap("league_patch", Arg::Any, || self.inner.league_patch())
    }
    fn show_league(&self) -> Result<(), String> {
        self.wrap("show_league", Arg::Any, || self.inner.show_league())
    }
    fn ranked_stats_of(&self, puuid: &str) -> Result<FromLeague<RankedStats>, String> {
        self.wrap("ranked_stats_of", Arg::Any, || self.inner.ranked_stats_of(puuid))
    }
    fn ranked_stats(&self) -> Result<FromLeague<RankedStats>, String> {
        self.wrap("ranked_stats", Arg::Any, || {
            let (puuid, v) = self.league_who()?;
            self.reads.lock().unwrap().push((v, puuid.clone()));
            let k = ident_of_puuid(&puuid).unwrap_or(9) as i32;
            let solo = Ok(Some(RankValue {
                tier: "GOLD".into(),
                division: Some("I".into()),
                lp: k * 1000 + v as i32,
                ..Default::default()
            }));
            Ok(FromLeague { puuid, data: RankedStats { solo, flex: Ok(None) } })
        })
    }
    fn account_status(&self) -> Result<FromLeague<AccountStatus>, String> {
        self.wrap("account_status", Arg::Any, || {
            let (puuid, v) = self.league_who()?;
            let k = ident_of_puuid(&puuid).unwrap_or(9) as u32;
            let mut st = lam::fakes::status();
            st.level = Ok(k * 1000 + v as u32);
            st.wallet = Ok(Wallet { blue_essence: i64::from(k) * 1000 + v, rp: 0 });
            Ok(FromLeague { puuid, data: st })
        })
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

// ---- 測試台 ----

struct H {
    app: Arc<App>,
    router: Router,
    slow: Arc<SlowRiot>,
    riot: Arc<FakeRiot>,
    clock: Arc<FakeClock>,
    #[allow(dead_code)]
    os: Arc<FakeOs>,
    dir: tempfile::TempDir,
    token: String,
    events: Arc<Mutex<Vec<Value>>>,
    sse: Option<tokio::task::JoinHandle<()>>,
}

fn build() -> H {
    let riot = Arc::new(FakeRiot::default());
    let slow = Arc::new(SlowRiot::new(riot.clone()));
    let os = Arc::new(FakeOs::default());
    let clock = Arc::new(FakeClock(AtomicI64::new(T0)));
    let dir = tempfile::tempdir().unwrap();
    let app = App::new(Deps {
        riot: slow.clone(),
        os: os.clone(),
        keystore: Arc::new(FakeKeystore),
        clock: clock.clone(),
        timing: timing(),
        data_dir: dir.path().to_path_buf(),
    })
    .unwrap();
    let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
    let token = app.redeem_bootstrap_code(&code).unwrap();
    let router = lam::api::router(app.clone(), PORT);
    H { app, router, slow, riot, clock, os, dir, token, events: Arc::new(Mutex::new(Vec::new())), sse: None }
}

fn req(token: &str, method: &str, path: &str, body: Option<&Value>) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("host", format!("127.0.0.1:{PORT}"))
        .header("origin", format!("http://127.0.0.1:{PORT}"))
        .header("x-lam", "1")
        .header("cookie", format!("lam_token={token}"))
        .header("content-type", "application/json")
        .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
        .unwrap()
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
        let res = self.router.clone().oneshot(req(&self.token, method, path, body.as_ref())).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// 開一條 SSE，收到的事件依序存進 `events`
    async fn open_sse(&mut self) {
        let res = self.router.clone().oneshot(req(&self.token, "GET", "/api/events", None)).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let events = self.events.clone();
        let mut body = res.into_body();
        self.sse = Some(tokio::spawn(async move {
            let mut buf = String::new();
            while let Some(Ok(frame)) = body.frame().await {
                if let Ok(data) = frame.into_data() {
                    buf.push_str(&String::from_utf8_lossy(&data));
                    while let Some(i) = buf.find("\n\n") {
                        let chunk = buf[..i].to_string();
                        buf.drain(..i + 2);
                        for line in chunk.lines() {
                            if let Some(d) = line.strip_prefix("data: ").or_else(|| line.strip_prefix("data:"))
                                && let Ok(v) = serde_json::from_str::<Value>(d)
                            {
                                events.lock().unwrap().push(v);
                            }
                        }
                    }
                }
            }
        }));
    }

    fn vault(&self) -> Option<lam::vault::Keys> {
        lam::vault::Keys::load(self.dir.path(), std::sync::Arc::new(FakeKeystore)).ok()
    }

    fn rows(&self) -> Vec<Row> {
        read_rows(&self.dir.path().join("accounts.db"), self.vault().as_ref())
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    id: String,
    nickname: String,
    riot_id: Option<String>,
    login_name: Option<String>,
    notes: String,
    lifecycle: String,
    pw: Option<Vec<u8>>,
    pw_plain: Option<Vec<u8>>,
    sess: Option<Vec<u8>>,
    sess_puuid: Option<String>,
    sess_status: Option<String>,
    sess_plain: Option<Vec<u8>>,
}

impl Row {
    fn usable_login(&self, registry: &HashMap<Vec<u8>, Identity>) -> bool {
        self.sess_plain.as_ref().and_then(|p| registry.get(p)).map(|i| &i.puuid) == self.sess_puuid.as_ref()
            && self.sess_plain.is_some()
    }
}

fn read_rows(db: &Path, vault: Option<&lam::vault::Keys>) -> Vec<Row> {
    let conn = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT id, nickname, riot_id, login_name, lifecycle, password_enc, session_blob_enc, session_puuid, session_status, notes, password_key, session_key FROM accounts ORDER BY created_at, id",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(10)?,
                r.get::<_, Option<String>>(11)?,
                Row {
                    id: r.get(0)?,
                    nickname: r.get(1)?,
                    riot_id: r.get(2)?,
                    login_name: r.get(3)?,
                    lifecycle: r.get(4)?,
                    pw: r.get(5)?,
                    pw_plain: None,
                    sess: r.get(6)?,
                    sess_puuid: r.get(7)?,
                    sess_status: r.get(8)?,
                    notes: r.get(9)?,
                    sess_plain: None,
                },
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    rows.into_iter()
        .map(|(pw_key, sess_key, mut r)| {
            if let Some(v) = vault {
                let open = |data: &Vec<u8>, key: &Option<String>| {
                    v.open(&lam::vault::Sealed { key: key.clone(), data: data.clone() }).ok()
                };
                r.sess_plain = r.sess.as_ref().and_then(|s| open(s, &sess_key));
                r.pw_plain = r.pw.as_ref().and_then(|s| open(s, &pw_key));
            }
            r
        })
        .collect()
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
    PatchNotes { a: usize },
    SetPw { a: usize, remove: bool },
    Life { a: usize, to: usize },
    Delete { a: usize },
    Link { a: usize, confirm: bool },
    Switch { a: usize },
    Cancel,
    Sync,
    BgSync,
    Phase { p: usize },
    Restore { b: usize },
    Import { k: usize },
    Create { k: usize },
    Lock,
    Unlock,
    Tick,
    Advance { hours: i64 },
    GetStatus,
    GetAccounts,
    Rotate,
    CloseClient,
    Logout,
    ManualLogin { k: usize },
    NewGame,
}

fn gen_op(r: &mut Rng) -> Op {
    let a = r.below(64) as usize;
    let k = r.below(NID as u64) as usize;
    match r.below(100) {
        0..=9 => Op::PatchNotes { a },
        10..=13 => Op::SetPw { a, remove: r.below(3) == 0 },
        14..=18 => Op::Life { a, to: r.below(2) as usize },
        19..=20 => Op::Delete { a },
        21..=26 => Op::Link { a, confirm: r.below(2) == 0 },
        27..=41 => Op::Switch { a },
        42..=44 => Op::Cancel,
        45..=49 => Op::Sync,
        50..=53 => Op::BgSync,
        54..=57 => Op::Phase { p: r.below(5) as usize },
        58..=61 => Op::Restore { b: r.below(16) as usize },
        62..=64 => Op::Import { k },
        65..=66 => Op::Create { k },
        67..=69 => Op::Lock,
        70..=73 => Op::Unlock,
        74..=79 => Op::Tick,
        80..=81 => Op::Advance { hours: 1 + r.below(30) as i64 },
        82..=84 => Op::GetStatus,
        85..=86 => Op::GetAccounts,
        87..=88 => Op::Rotate,
        89 => Op::CloseClient,
        90 => Op::Logout,
        91..=92 => Op::ManualLogin { k },
        93..=95 => Op::NewGame,
        _ => Op::Tick,
    }
}

const PHASES: [&str; 5] = ["None", "Lobby", "InProgress", "EndOfGame", "ChampSelect"];

/// 一輪裡發生了什麼（給不變式判斷豁免）
#[derive(Default)]
struct Round {
    patches: Vec<(String, String, String, u16)>,
    explicit: HashSet<String>,
    linked: HashSet<String>,
    restored: bool,
    world_client: bool,
    manual: HashSet<String>,
    acted_jobs: HashSet<String>,
    five_hundreds: Vec<String>,
    switched: bool,
    lock_ops: bool,
}

struct Ctx {
    h: Arc<H>,
    round: Mutex<Round>,
    blob_n: AtomicU64,
}

impl Ctx {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (s, v) = self.h.call(method, path, body).await;
        let key = format!("{method} {} {}", path.split('/').take(3).collect::<Vec<_>>().join("/"), s.as_u16());
        *STATS.lock().unwrap().entry(key).or_default() += 1;
        if s.is_server_error() {
            self.round.lock().unwrap().five_hundreds.push(format!("{method} {path} -> {s} {v}"));
        }
        (s, v)
    }
    fn fresh_blob(&self, k: usize) -> Vec<u8> {
        format!("b{k}-c{}", self.blob_n.fetch_add(1, Ordering::SeqCst)).into_bytes()
    }
    fn pick(&self, a: usize) -> Option<Row> {
        let rows = self.h.rows();
        if rows.is_empty() { None } else { Some(rows[a % rows.len()].clone()) }
    }
}

fn want_of(r: &Row) -> Option<usize> {
    r.sess_puuid
        .as_deref()
        .and_then(ident_of_puuid)
        .or_else(|| r.riot_id.as_deref().and_then(ident_of_riot))
        .or_else(|| r.login_name.as_deref().and_then(|l| l.strip_prefix("login-p")).and_then(|n| n.parse().ok()))
}

async fn exec(c: Arc<Ctx>, op: Op) {
    let h = c.h.clone();
    match op {
        Op::PatchNotes { a } => {
            if let Some(r) = c.pick(a) {
                let new = format!("n-{}", c.blob_n.fetch_add(1, Ordering::SeqCst));
                let (s, _) = c
                    .call(
                        "PATCH",
                        &format!("/api/accounts/{}", r.id),
                        Some(json!({ "expect": { "notes": r.notes }, "notes": new })),
                    )
                    .await;
                c.round.lock().unwrap().patches.push((r.id, r.notes, new, s.as_u16()));
            }
        }
        Op::SetPw { a, remove } => {
            if let Some(r) = c.pick(a) {
                c.round.lock().unwrap().explicit.insert(r.id.clone());
                let body = if remove {
                    json!({ "password": null })
                } else {
                    json!({ "password": format!("pw-{}", c.blob_n.fetch_add(1, Ordering::SeqCst)) })
                };
                c.call("PUT", &format!("/api/accounts/{}/password", r.id), Some(body)).await;
            }
        }
        Op::Life { a, to } => {
            if let Some(r) = c.pick(a) {
                // 封存與復原不動憑證：不放進 `explicit`，L2、L5 照樣檢查這一筆
                let to = ["Active", "Archived"][to];
                let body = json!({ "to": to });
                c.call("POST", &format!("/api/accounts/{}/lifecycle", r.id), Some(body)).await;
            }
        }
        Op::Delete { a } => {
            if let Some(r) = c.pick(a) {
                c.round.lock().unwrap().explicit.insert(r.id.clone());
                c.call("DELETE", &format!("/api/accounts/{}", r.id), None).await;
            }
        }
        Op::Link { a, confirm } => {
            if let Some(r) = c.pick(a) {
                let mut confirmed = serde_json::Map::new();
                for _ in 0..3 {
                    let (s, v) =
                        c.call("POST", "/api/link", Some(json!({ "account_id": r.id, "confirmed": confirmed }))).await;
                    if s == StatusCode::CONFLICT && confirm && v["confirm"].is_object() {
                        confirmed
                            .insert(v["confirm"]["kind"].as_str().unwrap().to_string(), v["confirm"]["token"].clone());
                        continue;
                    }
                    if s == StatusCode::OK {
                        let mut round = c.round.lock().unwrap();
                        round.linked.insert(r.id.clone());
                        if let Some(d) = confirmed.get("displace").and_then(Value::as_str) {
                            round.linked.insert(d.to_string());
                        }
                    }
                    break;
                }
            }
        }
        Op::Switch { a } => {
            let Some(r) = c.pick(a) else { return };
            c.round.lock().unwrap().switched = true;
            let (s, job) = c.call("POST", "/api/switch", Some(json!({ "account_id": r.id }))).await;
            if s != StatusCode::OK {
                return;
            }
            let job_id = job["id"].as_str().unwrap_or("").to_string();
            let target = job["account_id"].as_str().unwrap_or("").to_string();
            let want = h.rows().into_iter().find(|x| x.id == target).as_ref().and_then(want_of);
            for _ in 0..2000 {
                let Some(j) = h.app.job() else { break };
                if j.id != job_id || j.finished() {
                    break;
                }
                if format!("{:?}", j.stage) == "AwaitingUser" {
                    let first = c.round.lock().unwrap().acted_jobs.insert(job_id.clone());
                    if first && let Some(k) = want {
                        let b = c.fresh_blob(k);
                        h.riot.user_logs_in(&b, ident(k));
                    }
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        Op::Cancel => {
            c.call("DELETE", "/api/job", None).await;
        }
        Op::Sync => {
            c.call("POST", "/api/sync", None).await;
        }
        Op::BgSync => {
            let app = h.app.clone();
            let _ = tokio::task::spawn_blocking(move || {
                lam::rank::request_sync(&app, false);
                lam::status::request_sync(&app);
            })
            .await;
        }
        Op::Phase { p } => {
            {
                let mut s = h.riot.s();
                s.league = if s.running && s.signed_in.is_some() {
                    LeagueState::Phase(PHASES[p].into())
                } else {
                    LeagueState::NotRunning
                };
            }
            let app = h.app.clone();
            let _ = tokio::task::spawn_blocking(move || lam::rank::game_tick(&app)).await;
        }
        Op::Restore { b } => {
            let (_, list) = c.call("GET", "/api/backups", None).await;
            let list = list.as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                return;
            }
            let name = list[b % list.len()]["name"].as_str().unwrap().to_string();
            c.call("GET", &format!("/api/backups/{name}/preview"), None).await;
            let (s, _) = c.call("POST", &format!("/api/backups/{name}/restore"), None).await;
            if s == StatusCode::OK {
                c.round.lock().unwrap().restored = true;
            }
        }
        Op::Import { k } => {
            let n = c.blob_n.fetch_add(1, Ordering::SeqCst);
            let text = format!("imp{n},login-i{n},ipw{n},,TW2,\nimp{k},login-p{k},ipwk{n},N{k}#TW2,TW2,\n");
            c.call("POST", "/api/import/preview", Some(json!({ "text": text }))).await;
            c.call("POST", "/api/import", Some(json!({ "text": text }))).await;
        }
        Op::Create { k } => {
            let body = json!({ "nickname": format!("c{k}"), "riot_id": format!("N{k}#TW2") });
            c.call("POST", "/api/accounts", Some(body)).await;
        }
        Op::Lock => {
            c.round.lock().unwrap().lock_ops = true;
            c.call("POST", "/api/lock", None).await;
        }
        Op::Unlock => {
            c.round.lock().unwrap().lock_ops = true;
            c.call("POST", "/api/unlock", None).await;
        }
        Op::Tick => {
            let app = h.app.clone();
            let _ = tokio::task::spawn_blocking(move || app.tick()).await;
        }
        Op::Advance { hours } => {
            h.clock.advance(hours * 3_600_000);
            let app = h.app.clone();
            let _ = tokio::task::spawn_blocking(move || app.tick()).await;
        }
        Op::GetStatus => {
            c.call("GET", "/api/status", None).await;
        }
        Op::GetAccounts => {
            c.call("GET", "/api/accounts", None).await;
        }
        Op::Rotate => {
            c.round.lock().unwrap().world_client = true;
            // 讀目前登入誰與換檔在同一把鎖裡：分開的話中間插進手動登入，會變成「登入 B、檔案卻是 A 的」這種實際不會有的客戶端
            let mut s = h.riot.s();
            if let Some((id, old)) = s.signed_in.clone().zip(s.session_file.clone())
                && s.sessions.contains_key(&old)
            {
                let k = ident_of_puuid(&id.puuid).unwrap();
                let b = c.fresh_blob(k);
                s.sessions.insert(b.clone(), id);
                s.session_file = Some(b);
                s.sessions.remove(&old);
            }
        }
        Op::CloseClient => {
            c.round.lock().unwrap().world_client = true;
            let mut s = h.riot.s();
            s.running = false;
            s.signed_in = None;
            s.league = LeagueState::NotRunning;
        }
        Op::Logout => {
            c.round.lock().unwrap().world_client = true;
            let mut s = h.riot.s();
            if s.running {
                s.signed_in = None;
                s.session_file = None;
                s.league = LeagueState::NotRunning;
            }
        }
        Op::ManualLogin { k } => {
            {
                let mut round = c.round.lock().unwrap();
                round.world_client = true;
                round.manual.insert(format!("p{k}"));
            }
            let b = c.fresh_blob(k);
            h.riot.user_logs_in(&b, ident(k));
            h.riot.s().running = true;
        }
        Op::NewGame => {
            h.slow.version.fetch_add(1, Ordering::SeqCst);
        }
    }
}

static STATS: Mutex<std::collections::BTreeMap<String, u64>> = Mutex::new(std::collections::BTreeMap::new());

// ---- 不變式 ----

type Fail = String;

async fn settle(h: &H) -> Result<(), Fail> {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if h.app.job().is_none_or(|j| j.finished()) {
            break;
        }
        if std::time::Instant::now() > deadline {
            return Err(format!("C2 job never finished: {:?}", h.app.job()));
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // 背景同步（重試 1 次、間隔 1ms）與 SSE 送達
    tokio::time::sleep(Duration::from_millis(60)).await;
    Ok(())
}

fn check_static(h: &H, before: &[Row], round: &Round, tainted: &HashSet<String>) -> Result<(), Fail> {
    let rows = h.rows();
    let registry = h.riot.s().sessions.clone();
    if let Some(e) = round.five_hundreds.first() {
        return Err(format!("C5 server error: {e}"));
    }
    // I4
    let mut puuids = HashSet::new();
    for r in &rows {
        if let Some(p) = &r.sess_puuid
            && !puuids.insert(p.clone())
        {
            return Err(format!("I4 puuid {p} linked twice"));
        }
    }
    // I5
    for (label, get) in [
        ("riot id", (|r: &Row| r.riot_id.clone()) as fn(&Row) -> Option<String>),
        ("login", |r: &Row| r.login_name.clone()),
    ] {
        let mut seen: Vec<(String, String)> = Vec::new();
        for r in &rows {
            if let Some(x) = get(r) {
                if let Some((_, id)) = seen.iter().find(|(y, _)| lam::model::same_name(&x, y)) {
                    return Err(format!("I5 {label} {x} duplicated on {} and {id}", r.id));
                }
                seen.push((x, r.id.clone()));
            }
        }
    }
    // I9 保存的登入檔屬於記錄的 puuid
    for r in &rows {
        let (Some(plain), Some(pu)) = (&r.sess_plain, &r.sess_puuid) else { continue };
        if let Some(o) = registry.get(plain).map(|i| i.puuid.clone())
            && &o != pu
        {
            return Err(format!("I9 {} saved login is {o}'s file but recorded as {pu}", r.id));
        }
        if !tainted.contains(&r.id)
            && let (Some(k), Some(j)) = (r.riot_id.as_deref().and_then(ident_of_riot), ident_of_puuid(pu))
            && k != j
        {
            return Err(format!("I9 {} riot id N{k} but saved login is p{j}", r.id));
        }
    }
    // L5 密碼不遺失（沒有還原、沒被明確改、沒參與連結）
    if !round.restored {
        let cur: HashMap<&str, &Row> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
        for p in before {
            if round.explicit.contains(&p.id) || round.linked.contains(&p.id) {
                continue;
            }
            let Some(r) = cur.get(p.id.as_str()) else {
                return Err(format!("L5 {} disappeared without being deleted", p.id));
            };
            if p.pw_plain.is_some() && r.pw_plain != p.pw_plain {
                return Err(format!("L5 password of {} changed without an explicit change", p.id));
            }
            // L2 快速登入不會默默不見
            if p.usable_login(&registry) && r.sess_plain != p.sess_plain && !r.usable_login(&registry) {
                return Err(format!("L2 {} lost its usable saved login", p.id));
            }
        }
    }
    // L2b 可用的保存登入被標成失效（助手叫使用者登入），而世界沒有在這一輪動客戶端
    if !round.world_client && !round.restored {
        for r in &rows {
            let was = before.iter().find(|b| b.id == r.id);
            if r.usable_login(&registry)
                && r.sess_status.as_deref() == Some("Expired")
                && was.is_some_and(|b| b.sess_status.as_deref() != Some("Expired"))
            {
                return Err(format!(
                    "L2b {} has a usable saved login but was marked Expired (the user was asked to sign in)",
                    r.id
                ));
            }
        }
    }
    // C3 不遺失更新：同一筆以同一個舊值為基礎的兩次 PATCH 不能都成功；最後的值是某次成功的寫入
    if !round.restored {
        let mut by: HashMap<&str, Vec<&(String, String, String, u16)>> = HashMap::new();
        for p in &round.patches {
            by.entry(p.0.as_str()).or_default().push(p);
        }
        for (id, ps) in by {
            let ok: Vec<_> = ps.iter().filter(|p| p.3 == 200).collect();
            let mut bases = HashSet::new();
            for p in &ok {
                if !bases.insert(p.1.clone()) {
                    return Err(format!("C3 lost update on {id}: two PATCHes based on notes {:?} both succeeded", p.1));
                }
            }
            if let Some(r) = rows.iter().find(|r| r.id == id)
                && !ok.is_empty()
                && !ok.iter().any(|p| p.2 == r.notes)
            {
                let init = before.iter().find(|b| b.id == id).map(|b| b.notes.clone());
                return Err(format!(
                    "C3 notes of {id} is {:?}, not any successful write ({:?}); before {init:?}",
                    r.notes,
                    ok.iter().map(|p| &p.2).collect::<Vec<_>>()
                ));
            }
        }
    }
    Ok(())
}

async fn check_api(h: &H, round: &Round, tainted: &HashSet<String>) -> Result<(), Fail> {
    let (s, st) = h.call("GET", "/api/status", None).await;
    if s.is_server_error() {
        return Err(format!("C5 status 500 {st}"));
    }
    // I6
    let signed = {
        let s = h.riot.s();
        s.signed_in.clone().filter(|_| s.running)
    };
    let rows = h.rows();
    let expect = signed
        .as_ref()
        .and_then(|i| rows.iter().find(|r| r.sess_puuid.as_deref() == Some(i.puuid.as_str())).map(|r| r.id.clone()));
    if st["current_account_id"].as_str().map(str::to_string) != expect {
        return Err(format!(
            "I6 current_account_id {} but client is {:?} -> {expect:?}",
            st["current_account_id"], signed
        ));
    }
    // 牌位與等級寫在對的帳號
    let (_, accounts) = h.call("GET", "/api/accounts", None).await;
    for a in accounts.as_array().cloned().unwrap_or_default() {
        if tainted.contains(a["id"].as_str().unwrap_or("")) || round.restored {
            continue;
        }
        let row = rows.iter().find(|r| Some(r.id.as_str()) == a["id"].as_str());
        let who = row.and_then(|r| {
            r.sess_puuid.as_deref().and_then(ident_of_puuid).or_else(|| r.riot_id.as_deref().and_then(ident_of_riot))
        });
        if let (Some(lp), Some(k)) = (a["rank_solo"]["lp"].as_i64(), who)
            && lp / 1000 != k as i64
        {
            return Err(format!("C6 rank of p{} written onto {} (p{k})", lp / 1000, a["id"]));
        }
        if let (Some(lv), Some(k)) = (a["status"]["level"].as_i64(), who)
            && lv / 1000 != k as i64
        {
            return Err(format!("C6 account status of p{} written onto {} (p{k})", lv / 1000, a["id"]));
        }
    }
    // C7 舊的讀取不能蓋掉新的：客戶端整輪沒換人時，這個帳號存的牌位版本 = 這輪讀到的最新版本
    if !round.restored && !round.switched && !round.world_client {
        let reads = h.slow.reads.lock().unwrap().clone();
        // 這輪才連結過來的紀錄不算：最新的那次讀取可能在連結之前寫進原本持有這個登入的那筆，牌位跟著紀錄走，不跟著登入搬
        for (pu, row) in
            rows.iter().filter(|r| !round.linked.contains(&r.id)).filter_map(|r| r.sess_puuid.clone().map(|p| (p, r)))
        {
            let Some(maxv) = reads.iter().filter(|(_, p)| *p == pu).map(|(v, _)| *v).max() else { continue };
            let a = accounts.as_array().cloned().unwrap_or_default().into_iter().find(|a| a["id"] == row.id.as_str());
            let stored = a.as_ref().and_then(|a| a["rank_solo"]["lp"].as_i64()).map(|lp| lp % 1000);
            if stored.is_some_and(|v| v < maxv) {
                return Err(format!(
                    "C7 {} ({pu}) keeps rank version {stored:?} but the newest read this round was {maxv} (reads {:?})",
                    row.id,
                    reads.iter().filter(|(_, p)| *p == pu).map(|(v, _)| *v).collect::<Vec<_>>()
                ));
            }
        }
    }
    // C4 SSE 最後的狀態等於最終狀態
    let events = h.events.lock().unwrap().clone();
    if events.iter().any(|e| e["type"] == "resync") {
        return Ok(());
    }
    if let Some(last) = events.iter().rev().find(|e| e["type"] == "job") {
        let job = h.app.job();
        let got = (last["job"]["id"].as_str().map(str::to_string), last["job"]["stage"].as_str().map(str::to_string));
        let want = (job.as_ref().map(|j| j.id.clone()), job.as_ref().map(|j| format!("{:?}", j.stage)));
        if got != want {
            return Err(format!("C4 last SSE job event {got:?} but the job is {want:?}"));
        }
    }
    if round.lock_ops
        && let Some(last) = events.iter().rev().find(|e| e["type"] == "lock")
        && last["unlocked"].as_bool() != Some(h.app.is_unlocked())
    {
        return Err(format!("C4 last SSE lock event {last} but unlocked = {}", h.app.is_unlocked()));
    }
    Ok(())
}

async fn setup(h: &mut H) {
    for k in 0..NID {
        h.riot.register(format!("b{k}-0").as_bytes(), ident(k));
    }
    h.call("POST", "/api/unlock", None).await;
    for k in 0..NID {
        let mut body = json!({ "nickname": format!("nick{k}"), "riot_id": format!("N{k}#TW2"), "login_name": format!("login-p{k}") });
        // 最後一筆不存密碼：只有快速登入、沒有密碼的帳號也要照樣保住
        if k != NID - 1 {
            body["password"] = json!(format!("pw{k}"));
        }
        let (s, _) = h.call("POST", "/api/accounts", Some(body)).await;
        assert_eq!(s, StatusCode::OK);
    }
    h.call(
        "POST",
        "/api/accounts",
        Some(json!({ "nickname": "data5", "login_name": "login-d5", "password": "pw-d5" })),
    )
    .await;
    let rows = h.rows();
    for k in 0..NID {
        h.riot.sign_in_with(format!("b{k}-0").as_bytes());
        let id = rows.iter().find(|r| r.riot_id.as_deref() == Some(format!("N{k}#TW2").as_str())).unwrap().id.clone();
        let (s, v) = h.call("POST", "/api/link", Some(json!({ "account_id": id }))).await;
        assert_eq!(s, StatusCode::OK, "{v}");
    }
    h.riot.sign_in_with(b"b0-0");
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    // 實機上背景監看每隔幾秒讀一次狀態，客戶端換成 p0 之後助手很快就會看到（記成登入狀態檔的擁有者）。
    // 不讀的話助手以為檔案還是最後連結的 p4 的，第一輪就結束 p0 時不會排定清掉它的登入（seed 52 的 I3，測試台的錯，不是產品的）
    let (s, _) = h.call("GET", "/api/status", None).await;
    assert_eq!(s, StatusCode::OK);
    h.open_sse().await;
}

async fn run_seed(seed: u64, rounds: usize, per_round: usize) -> Result<(), (usize, Fail, Vec<String>)> {
    let mut h = build();
    setup(&mut h).await;
    h.slow.seed.store(seed, Ordering::Relaxed);
    let max_us: u64 = std::env::var("CONC_DELAY_US").ok().and_then(|s| s.parse().ok()).unwrap_or(3000);
    h.slow.max_delay_us.store(max_us, Ordering::Relaxed);
    let h = Arc::new(h);
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut log = Vec::new();
    let blob_n = Arc::new(AtomicU64::new(0));
    let mut tainted: HashSet<String> = HashSet::new();
    for round_i in 0..rounds {
        let ops: Vec<Op> = (0..per_round).map(|_| gen_op(&mut r)).collect();
        log.push(format!("round {round_i}: {ops:?}"));
        let _ = h.call("POST", "/api/unlock", None).await;
        let before = h.rows();
        h.slow.reads.lock().unwrap().clear();
        let ctx = Arc::new(Ctx {
            h: h.clone(),
            round: Mutex::new(Round::default()),
            blob_n: AtomicU64::new(blob_n.fetch_add(1000, Ordering::SeqCst)),
        });
        let mut tasks = Vec::new();
        for (i, op) in ops.iter().cloned().enumerate() {
            let c = ctx.clone();
            let delay = r.below(4);
            tasks.push((
                i,
                format!("{op:?}"),
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    exec(c, op).await;
                }),
            ));
        }
        // C1 不死結：每個操作 20 秒內結束
        for (i, name, t) in tasks {
            match tokio::time::timeout(Duration::from_secs(20), t).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err((round_i, format!("C0 op #{i} {name} panicked: {e}"), log)),
                Err(_) => return Err((round_i, format!("C1 op #{i} {name} did not finish in 20s (deadlock?)"), log)),
            }
        }
        if let Err(e) = settle(&h).await {
            return Err((round_i, e, log));
        }
        let round = std::mem::take(&mut *ctx.round.lock().unwrap());
        tainted.extend(round.linked.iter().cloned());
        if let Err(e) = check_static(&h, &before, &round, &tainted) {
            return Err((round_i, e, log));
        }
        if let Err(e) = check_api(&h, &round, &tainted).await {
            return Err((round_i, e, log));
        }
    }
    Ok(())
}

fn parse_seeds(s: &str) -> Vec<u64> {
    s.split(',')
        .flat_map(|part| match part.trim().split_once('-') {
            Some((a, b)) => (a.trim().parse::<u64>().unwrap()..=b.trim().parse::<u64>().unwrap()).collect(),
            None => vec![part.trim().parse().unwrap()],
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_journeys_keep_the_invariants() {
    let seeds = std::env::var("CONC_SEEDS").ok().map(|s| parse_seeds(&s)).unwrap_or_else(|| vec![1, 2]);
    let rounds = std::env::var("CONC_ROUNDS").ok().and_then(|s| s.parse().ok()).unwrap_or(10);
    let per = std::env::var("CONC_OPS").ok().and_then(|s| s.parse().ok()).unwrap_or(10);
    let mut failures = Vec::new();
    for seed in seeds {
        let t = std::time::Instant::now();
        match run_seed(seed, rounds, per).await {
            Ok(()) => eprintln!("seed {seed} ok in {:?}", t.elapsed()),
            Err((ri, e, log)) => {
                eprintln!("seed {seed} FAIL round {ri}: {e}");
                if std::env::var("CONC_TAIL").is_ok() {
                    eprintln!("{}", log[log.len().saturating_sub(3)..].join("\n"));
                }
                failures.push(format!("seed {seed} round {ri}: {e}"));
            }
        }
    }
    if std::env::var("CONC_STATS").is_ok() {
        eprintln!("{:#?}", STATS.lock().unwrap());
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

// ---- 固定交錯的劇本（C7：舊的讀取蓋掉新的，seed 53／54）----

/// 已連結的 N0…N{n-1}，客戶端登入著 N0、LoL 開著（在大廳）。回傳各筆的 id
async fn linked(h: &H, n: usize) -> Vec<String> {
    h.call("POST", "/api/unlock", None).await;
    let mut ids = Vec::new();
    for k in 0..n {
        h.riot.register(format!("b{k}-0").as_bytes(), ident(k));
        let body = json!({ "nickname": format!("nick{k}"), "riot_id": format!("N{k}#TW2"), "login_name": format!("login-p{k}") });
        let (s, v) = h.call("POST", "/api/accounts", Some(body)).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let id = v["id"].as_str().unwrap().to_string();
        h.riot.sign_in_with(format!("b{k}-0").as_bytes());
        let (s, v) = h.call("POST", "/api/link", Some(json!({ "account_id": id }))).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        ids.push(id);
    }
    h.riot.sign_in_with(b"b0-0");
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    ids
}

/// 這筆存的牌位與等級是第幾版的讀取（`SlowRiot` 把版本編進 LP 與等級）
async fn versions(h: &H, id: &str) -> (Option<i64>, Option<i64>) {
    let (_, accounts) = h.call("GET", "/api/accounts", None).await;
    let a = accounts.as_array().unwrap().iter().find(|a| a["id"] == id).cloned().unwrap();
    (a["rank_solo"]["lp"].as_i64().map(|v| v % 1000), a["status"]["level"].as_i64().map(|v| v % 1000))
}

async fn sync_now(h: &H) {
    let app = h.app.clone();
    tokio::task::spawn_blocking(move || {
        lam::rank::sync_current(&app, true).unwrap();
        lam::status::sync_current(&app, true).unwrap();
    })
    .await
    .unwrap();
}

/// C7：兩次同步重疊（例如賽後同步與手動同步）。先開始的那次讀到版本 1、還沒寫進去，LP 就變了，
/// 後開始的那次讀到版本 2 先寫進去；先開始的那次最後才寫，不能把版本 1 蓋回去。牌位與帳號狀態都一樣
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_read_that_finishes_last_does_not_overwrite_a_newer_one() {
    for method in ["ranked_stats", "account_status"] {
        let h = build();
        let id = linked(&h, 1).await.remove(0);
        let (app, slow) = (h.app.clone(), h.slow.clone());
        h.slow.hook(method, When::After, Arg::Any, move || {
            slow.version.store(2, Ordering::SeqCst);
            lam::rank::sync_current(&app, true).unwrap();
            lam::status::sync_current(&app, true).unwrap();
        });
        sync_now(&h).await;
        assert_eq!(versions(&h, &id).await, (Some(2), Some(2)), "{method}: the older read overwrote the newer one");
    }
}

/// 合法情況：重疊時較晚開始的那次讀取失敗（只記錯誤、沒有新值）：較早開始、讀成功的那次照樣寫進新值、清掉錯誤，
/// 不因為「已經有較晚的寫入」被當成舊的丟掉
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_failed_read_does_not_block_an_earlier_successful_one() {
    for method in ["ranked_stats", "account_status"] {
        let h = build();
        let id = linked(&h, 1).await.remove(0);
        let (app, riot) = (h.app.clone(), h.riot.clone());
        h.slow.hook(method, When::After, Arg::Any, move || {
            {
                let mut s = riot.s();
                s.client_override = Some(lam::platform::ClientState::SignedIn(ident(0)));
                s.running = false; // LoL 讀不到：這次只記錯誤
            }
            lam::rank::sync_current(&app, true).unwrap();
            lam::status::sync_current(&app, true).unwrap();
            let mut s = riot.s();
            s.client_override = None;
            s.running = true;
        });
        sync_now(&h).await;
        assert_eq!(versions(&h, &id).await, (Some(1), Some(1)), "{method}: the successful read was dropped");
        // 只看重疊的那一類：另一類的外層同步不在重疊裡（牌位先同步完才輪到帳號狀態），掛鉤裡那次真的是較晚的、錯誤照樣記
        let (_, accounts) = h.call("GET", "/api/accounts", None).await;
        let a = accounts.as_array().unwrap().iter().find(|a| a["id"] == id.as_str()).cloned().unwrap();
        let slot = if method == "ranked_stats" { &a["rank_solo"] } else { &a["status"] };
        assert_eq!(slot["last_error"], Value::Null, "{method}: the error of the later failed read stayed: {a}");
    }
}

/// 合法情況：沒有重疊的同步照常寫入新值：手動同步、LP 變了之後再同步（賽後）、背景的賽後同步、切帳後同步另一筆再切回來
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn syncs_that_do_not_overlap_keep_writing_the_newest_values() {
    let h = build();
    let ids = linked(&h, 2).await;
    let (s, v) = h.call("POST", "/api/sync", None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(versions(&h, &ids[0]).await, (Some(1), Some(1)));
    h.slow.version.store(2, Ordering::SeqCst);
    sync_now(&h).await;
    assert_eq!(versions(&h, &ids[0]).await, (Some(2), Some(2)), "a later sync after the LP changed");
    h.slow.version.store(3, Ordering::SeqCst);
    lam::rank::request_sync(&h.app, true);
    lam::status::request_sync(&h.app);
    for _ in 0..200 {
        if versions(&h, &ids[0]).await == (Some(3), Some(3)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(versions(&h, &ids[0]).await, (Some(3), Some(3)), "the background after-game sync");
    h.riot.sign_in_with(b"b1-0");
    sync_now(&h).await;
    assert_eq!(versions(&h, &ids[1]).await, (Some(3), Some(3)), "the sync after switching to N1");
    h.riot.sign_in_with(b"b0-0");
    h.slow.version.store(4, Ordering::SeqCst);
    sync_now(&h).await;
    assert_eq!(versions(&h, &ids[0]).await, (Some(4), Some(4)), "the sync after switching back to N0");
    assert_eq!(versions(&h, &ids[1]).await, (Some(3), Some(3)));
}
