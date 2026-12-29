// 測試用的外部世界：可程式化的 Riot 客戶端、作業系統、金鑰保護與時鐘。
// 正式版不會用到；放在 lib 裡讓整合測試（tests/）也能用。
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::model::GameBan;
use crate::platform::{
    AccountStatus, ChatLimit, ClientState, Clock, FromLeague, Identity, Keystore, LeaguePatch, LeagueSettings,
    LeagueState, OsPlatform, PatchError, PresenceResult, RankedStats, RiotPlatform, SettingsKind, SettingsRead, Timing,
    VoiceSettings, Wallet, Warnings,
};

/// 設定檔裡的一項：(檔名 `Game.cfg`／`Input.ini`, 區段, 名稱)
pub type FileKey = (String, String, String);

fn empty_settings() -> LeagueSettings {
    LeagueSettings { game: serde_json::json!({}), input: serde_json::json!({}) }
}

/// 設定檔裡的檔名對 LCU 的哪一份
fn lcu_part<'a>(s: &'a LeagueSettings, file: &str) -> Option<&'a serde_json::Value> {
    match file {
        "Game.cfg" => Some(&s.game),
        "Input.ini" => Some(&s.input),
        _ => None,
    }
}

fn exposed<'a>(lcu: &'a LeagueSettings, (file, section, name): &FileKey) -> Option<&'a serde_json::Value> {
    lcu_part(lcu, file)?.get(section)?.get(name)
}

/// 假 LoL 的設定檔，看得懂才回（檔案不在或不是設定檔就當成沒有）
fn read_league_file(s: &FakeRiotState) -> Option<(std::path::PathBuf, serde_json::Value)> {
    let path = s.league_file.clone().or_else(|| s.persisted_settings_default.clone())?;
    let bytes = std::fs::read(&path).ok()?;
    let file: serde_json::Value = serde_json::from_slice(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes)).ok()?;
    file.get("files")?.as_array()?;
    Some((path, file))
}

fn file_entries(file: &serde_json::Value) -> Vec<(FileKey, serde_json::Value)> {
    let mut out = Vec::new();
    for f in file["files"].as_array().into_iter().flatten() {
        let Some(fname) = f["name"].as_str() else { continue };
        for sec in f["sections"].as_array().into_iter().flatten() {
            let Some(sname) = sec["name"].as_str() else { continue };
            for kv in sec["settings"].as_array().into_iter().flatten() {
                if let (Some(n), Some(v)) = (kv["name"].as_str(), kv.get("value")) {
                    out.push(((fname.to_string(), sname.to_string(), n.to_string()), v.clone()));
                }
            }
        }
    }
    out
}

/// LCU 的值寫進設定檔的樣子（布林 1/0、浮點到小數第四位，跟 LoL 一樣）
fn as_file_text(v: &serde_json::Value) -> serde_json::Value {
    serde_json::Value::String(match v {
        serde_json::Value::Bool(b) => if *b { "1" } else { "0" }.to_string(),
        serde_json::Value::Number(n) if n.is_f64() => format!("{:.4}", n.as_f64().unwrap_or_default()),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

/// 設定檔的字串照 LCU 那一項的型別讀；看不懂回 None
fn from_file_text(text: &str, like: &serde_json::Value) -> Option<serde_json::Value> {
    match like {
        serde_json::Value::Bool(_) => match text {
            "1" | "true" => Some(true.into()),
            "0" | "false" => Some(false.into()),
            _ => None,
        },
        serde_json::Value::Number(n) => {
            let f: f64 = text.parse().ok()?;
            if n.is_f64() || f.fract() != 0.0 {
                serde_json::Number::from_f64(f).map(serde_json::Value::Number)
            } else {
                // 上面確定是整數；測試資料的值都很小
                #[allow(clippy::cast_possible_truncation)]
                Some((f as i64).into())
            }
        }
        _ => Some(serde_json::Value::String(text.to_string())),
    }
}

/// 第一次碰到這個帳號時，把設定檔裡 LCU 沒有的項目當成它記憶體裡的（模擬 LoL 登入時從設定檔載入）
fn ensure_local(s: &mut FakeRiotState, puuid: &str) {
    if s.league_local.contains_key(puuid) {
        return;
    }
    let Some((_, file)) = read_league_file(s) else { return };
    let lcu = s.league_settings.get(puuid).cloned().unwrap_or_else(empty_settings);
    let local = file_entries(&file).into_iter().filter(|(k, _)| exposed(&lcu, k).is_none()).collect();
    s.league_local.insert(puuid.to_string(), local);
}

/// LoL 用記憶體裡的設定蓋掉設定檔（載入完、改設定後、開局、關閉時都會）：檔案裡的每一項換成記憶體裡的值。
/// `always` 是改了設定（一定寫）；不是的話只在換了帳號、或記憶體跟上次寫的不一樣時寫（當成 LoL 載入了這個帳號、或測試直接改了記憶體）。
/// 寫成縮排的樣子（真的 LoL 也是），跟助手寫的緊湊格式分得出來
fn write_from_memory(s: &mut FakeRiotState, puuid: &str, always: bool) {
    if s.league_flush_stalls {
        return;
    }
    let Some((path, mut file)) = read_league_file(s) else { return };
    let empty = empty_settings();
    let lcu = s.league_settings.get(puuid).unwrap_or(&empty);
    let local = s.league_local.get(puuid);
    let snapshot = format!("{:?}{:?}", lcu, local);
    let mark = (puuid.to_string(), snapshot);
    if !always && s.league_written.as_ref() == Some(&mark) {
        return;
    }
    for f in file["files"].as_array_mut().into_iter().flatten() {
        let fname = f["name"].as_str().unwrap_or_default().to_string();
        for sec in f["sections"].as_array_mut().into_iter().flatten() {
            let sname = sec["name"].as_str().unwrap_or_default().to_string();
            for kv in sec["settings"].as_array_mut().into_iter().flatten() {
                let key = (fname.clone(), sname.clone(), kv["name"].as_str().unwrap_or_default().to_string());
                let value = exposed(lcu, &key).map(as_file_text).or_else(|| local.and_then(|l| l.get(&key)).cloned());
                if let Some(v) = value {
                    kv["value"] = v;
                }
            }
        }
    }
    let body = serde_json::to_vec_pretty(&file).unwrap_or_default();
    let _ = std::fs::write(path, [b"\xEF\xBB\xBF".as_slice(), &body].concat());
    s.league_written = Some(mark);
}

/// 讀 LoL 途中對客戶端做的事（見 `FakeRiotState::during_league_read`）
pub type LeagueReadHook = Box<dyn FnOnce(&mut FakeRiotState) + Send>;

/// 查其他帳號牌位時對客戶端做的事（見 `FakeRiotState::during_ranked_others`）
pub type RankedOthersHook = Arc<dyn Fn(&str, &mut FakeRiotState) + Send + Sync>;

/// 讀登入狀態檔之前跑的事（見 `FakeRiotState::during_session_read`）
pub type SessionReadHook = Box<dyn FnOnce() + Send>;

/// 模擬 Riot Client：登入狀態檔決定啟動後登入成誰。
pub struct FakeRiot {
    pub state: Mutex<FakeRiotState>,
}

pub struct FakeRiotState {
    pub running: bool,
    pub signed_in: Option<Identity>,
    pub session_file: Option<Vec<u8>>,
    /// 上次問修改時間時的檔案內容與回報的時間：內容變了，時間就往前
    session_seen: (Option<Vec<u8>>, i64),
    /// 哪一份登入狀態檔會登入成哪個身分；不在表裡的檔案 = 失效，停在登入畫面
    pub sessions: HashMap<Vec<u8>, Identity>,
    pub league: LeagueState,
    /// 遊戲本體（League of Legends.exe）在跑：跟正式版一樣，這時 `league_state` 一律回 InProgress。
    /// `league` 設成 InProgress 而這個是 false，就是 LCU 說對局中、遊戲本體已經關掉（使用者關了遊戲）
    pub game_running: bool,
    /// 強制回報這個狀態（模擬讀不到、開機中）
    pub client_override: Option<ClientState>,
    /// 下一次讀客戶端狀態、照 `client_override` 回報之後，把強制狀態換成這個（模擬兩次讀取之間狀態變了）
    pub client_override_next: Option<ClientState>,
    pub other_game: Option<String>,
    pub ranked: Result<RankedStats, String>,
    /// 登入著別的帳號時查得到的牌位（puuid → 牌位）；不在表裡的查不到
    pub ranked_others: HashMap<String, RankedStats>,
    /// 每次查其他帳號的牌位、回傳之前先跑：模擬查到一半切了帳號
    pub during_ranked_others: Option<RankedOthersHook>,
    pub status: Result<AccountStatus, String>,
    pub shutdown_error: Option<String>,
    /// 模擬要求開 LoL 失敗
    pub open_league_error: Option<String>,
    /// LoL 的更新狀態：不是 Ready 時要求開 LoL 會失敗（跟正式版一樣，Riot Client 不讓開、改排更新）
    pub patch: LeaguePatch,
    /// 之後每次讀更新狀態，依序先把 `patch` 換成下一個（模擬更新的進度；用完就停在最後一個）
    pub patch_next: VecDeque<LeaguePatch>,
    pub show_league_error: Option<String>,
    /// 模擬找不到 Riot Client 的執行檔
    pub client_missing: Option<String>,
    /// 模擬關閉客戶端時程式出錯（panic）
    pub shutdown_panics: bool,
    /// 模擬關閉客戶端要花的時間（測試在這段期間插入別的操作）
    pub shutdown_delay: Duration,
    /// 接下來這麼多次啟動會卡在啟動中（模擬電腦很慢或 Riot Client 卡住）
    pub launch_stalls: u32,
    /// 上一次啟動卡住了（下一次沒卡時要恢復）
    pub stalled: bool,
    /// 下一次啟動後，客戶端先回報「停在登入畫面」這麼久才照實回報（模擬自動登入完成前閃過登入畫面）
    pub login_screen_flash: Option<Duration>,
    /// 閃過登入畫面到什麼時候（`login_screen_flash` 在啟動時換算成的）
    pub login_screen_until: Option<std::time::Instant>,
    /// 依序記錄被呼叫的破壞性操作：shutdown / write / launch / open
    pub calls: Vec<String>,
    /// 下一次讀 LoL（牌位或帳號狀態）時、回傳之前先跑一次：模擬讀到一半切了帳號
    pub during_league_read: Option<LeagueReadHook>,
    /// 接下來每次讀登入狀態檔，依序在讀之前先跑一個（不拿著這把鎖跑，裡面可以再操作客戶端或等別的執行緒）：
    /// 模擬「看到客戶端登入誰」與「讀檔」之間客戶端換了人，或把兩個操作的交錯釘在這一點
    pub during_session_read: Vec<SessionReadHook>,
    /// 自動找到的 LoL 設定檔位置（測試指到暫存資料夾裡；None 是找不到安裝位置）
    pub persisted_settings_default: Option<std::path::PathBuf>,
    /// 各帳號（puuid）在 LoL 客戶端記憶體裡的遊戲設定；沒設的帳號當成兩份都是空的
    pub league_settings: HashMap<String, LeagueSettings>,
    /// LoL 已經載入目前帳號的設定（`/lol-game-settings/v1/ready`）
    pub league_settings_ready: bool,
    /// LoL 客戶端還在開（LCU 還沒回應）
    pub league_starting: bool,
    /// LoL 客戶端因為帳號被停權而登不進去：召喚師資料讀不到（404），但 active-ban 是 true（見 `RiotPlatform::login_banned`）
    pub league_login_banned: bool,
    /// Riot Client 回報的停權（帳號 puuid → 期限）；不在表裡的是沒有停權
    pub riot_bans: HashMap<String, GameBan>,
    /// 模擬讀不到帳號資訊
    pub riot_ban_error: Option<String>,
    /// LoL 收到 PATCH 回成功、卻不改的項目（區段、名稱），模擬它不收某些值
    pub league_ignores: Vec<(String, String)>,
    /// LCU 回報的登入者跟 Riot Client 不一樣（模擬舊的 LoL 還沒關、或剛換人還沒載入完）
    pub league_puuid_override: Option<String>,
    /// 寫設定失敗：哪一份（None 是兩份都會失敗）、怎麼失敗。`Unconfirmed` 時照樣寫進去（模擬送到了卻沒能確認）
    pub settings_patch_error: Option<(Option<SettingsKind>, PatchError)>,
    /// LoL 自己的設定檔（它載入、寫回的那份）；None 是自動找到的那份（`persisted_settings_default`）
    pub league_file: Option<std::path::PathBuf>,
    /// 各帳號的隊伍語音設定；沒設的帳號讀不到語音設定
    pub league_voice: HashMap<String, VoiceSettings>,
    /// 寫語音設定失敗：怎麼失敗。`Unconfirmed` 時照樣寫進去
    pub voice_patch_error: Option<PatchError>,
    /// 寫了語音設定，快捷鍵裡那份按鍵說話的鍵卻一直沒跟上
    pub voice_shortcuts_stall: bool,
    /// 各帳號在 LoL 記憶體裡、LCU 沒開放的設定（(檔名, 區段, 名稱) → 字串值）。第一次碰到這個帳號時從設定檔載入
    pub league_local: HashMap<String, BTreeMap<FileKey, serde_json::Value>>,
    /// 請 LoL 重讀設定檔失敗：怎麼失敗。`Unconfirmed` 時照樣重讀（模擬送到了卻沒能確認）
    pub settings_reload_error: Option<PatchError>,
    /// LoL 不把記憶體寫回設定檔（模擬寫檔慢到等不到）
    pub league_flush_stalls: bool,
    /// 請 LoL 重讀時回「沒能確認」、而且其實沒重讀（模擬送出後逾時、LoL 沒處理到）
    pub settings_reload_lost: bool,
    /// 上次寫進設定檔的是哪個帳號的哪份記憶體：讀設定時換了帳號、或記憶體變了才寫檔（真的 LoL 是載入、改了設定才寫）
    pub league_written: Option<(String, String)>,
}

impl Default for FakeRiot {
    fn default() -> Self {
        FakeRiot {
            state: Mutex::new(FakeRiotState {
                running: false,
                signed_in: None,
                session_file: None,
                session_seen: (None, 0),
                sessions: HashMap::new(),
                league: LeagueState::NotRunning,
                game_running: false,
                client_override: None,
                client_override_next: None,
                login_screen_flash: None,
                login_screen_until: None,
                other_game: None,
                ranked: Err("LoL 尚未開啟".into()),
                ranked_others: HashMap::new(),
                during_ranked_others: None,
                status: Err("LoL 尚未開啟".into()),
                shutdown_error: None,
                open_league_error: None,
                patch: LeaguePatch::Ready,
                patch_next: VecDeque::new(),
                show_league_error: None,
                client_missing: None,
                shutdown_panics: false,
                shutdown_delay: Duration::ZERO,
                launch_stalls: 0,
                stalled: false,
                calls: Vec::new(),
                during_league_read: None,
                during_session_read: Vec::new(),
                persisted_settings_default: None,
                league_settings: HashMap::new(),
                league_settings_ready: true,
                league_starting: false,
                league_login_banned: false,
                riot_bans: HashMap::new(),
                riot_ban_error: None,
                league_ignores: Vec::new(),
                league_puuid_override: None,
                settings_patch_error: None,
                league_file: None,
                league_voice: HashMap::new(),
                voice_patch_error: None,
                voice_shortcuts_stall: false,
                league_local: HashMap::new(),
                settings_reload_error: None,
                league_flush_stalls: false,
                settings_reload_lost: false,
                league_written: None,
            }),
        }
    }
}

pub fn identity(puuid: &str, riot_id: &str) -> Identity {
    Identity {
        puuid: puuid.into(),
        riot_id: Some(riot_id.into()),
        region: Some("TW2".into()),
        login_name: Some(format!("login-{puuid}")),
    }
}

/// 每一項都讀得到的帳號狀態（合成的數字，不是任何真帳號的資料）
pub fn status() -> AccountStatus {
    AccountStatus {
        level: Ok(120),
        wallet: Ok(Wallet { blue_essence: 8800, rp: 0 }),
        champions: Ok(40),
        skins: Ok(7),
        honor_level: Ok(2),
        banned: Ok(false),
        chat: Ok(ChatLimit::default()),
        ranked_restricted: Ok(false),
        warnings: Ok(Warnings { kinds: vec!["INAPPROPRIATE_TEXT".into()], penalties: Vec::new() }),
    }
}

impl FakeRiot {
    pub fn s(&self) -> std::sync::MutexGuard<'_, FakeRiotState> {
        self.state.lock().unwrap()
    }

    /// 讓一份登入狀態檔對應到一個帳號
    pub fn register(&self, blob: &[u8], id: Identity) {
        self.s().sessions.insert(blob.to_vec(), id);
    }

    /// 模擬客戶端正開著、以 `blob` 登入中
    pub fn sign_in_with(&self, blob: &[u8]) {
        let mut s = self.s();
        s.running = true;
        s.session_file = Some(blob.to_vec());
        s.signed_in = s.sessions.get(blob).cloned();
    }

    /// 模擬使用者在登入畫面手動登入：客戶端寫出新的登入狀態檔
    pub fn user_logs_in(&self, blob: &[u8], id: Identity) {
        let mut s = self.s();
        s.sessions.insert(blob.to_vec(), id.clone());
        s.session_file = Some(blob.to_vec());
        s.signed_in = Some(id);
    }

    pub fn calls(&self) -> Vec<String> {
        self.s().calls.clone()
    }

    /// 讀 LoL：LCU 回報的登入者就是客戶端目前登入的人（讀取途中換人的話，是換過之後的那個）
    fn league_read<T: Clone>(
        &self,
        pick: impl Fn(&FakeRiotState) -> Result<T, String>,
    ) -> Result<FromLeague<T>, String> {
        let mut s = self.s();
        if let Some(f) = s.during_league_read.take() {
            f(&mut s);
        }
        let data = pick(&s)?;
        let puuid = s.signed_in.as_ref().map(|id| id.puuid.clone()).ok_or("LoL 沒有登入")?;
        Ok(FromLeague { puuid, data })
    }
}

impl RiotPlatform for FakeRiot {
    fn client_state(&self) -> ClientState {
        let mut s = self.s();
        if let Some(o) = s.client_override.clone() {
            if let Some(next) = s.client_override_next.take() {
                s.client_override = Some(next);
            }
            return o;
        }
        if s.running && s.login_screen_until.is_some_and(|t| std::time::Instant::now() < t) {
            return ClientState::NeedsLogin;
        }
        match (s.running, &s.signed_in) {
            (false, _) => ClientState::NotRunning,
            (true, Some(id)) => ClientState::SignedIn(id.clone()),
            (true, None) => ClientState::NeedsLogin,
        }
    }

    fn league_state(&self) -> LeagueState {
        let s = self.s();
        if s.game_running { LeagueState::Phase("InProgress".into()) } else { s.league.clone() }
    }

    fn game_running(&self) -> bool {
        self.s().game_running
    }

    fn other_riot_game(&self) -> Option<String> {
        self.s().other_game.clone()
    }

    fn client_installed(&self) -> Result<(), String> {
        match &self.s().client_missing {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    fn shutdown(&self, _timeout: Duration) -> Result<(), String> {
        let (delay, panics) = {
            let s = self.s();
            (s.shutdown_delay, s.shutdown_panics)
        };
        std::thread::sleep(delay);
        assert!(!panics, "fake shutdown panic");
        let mut s = self.s();
        s.calls.push("shutdown".into());
        if let Some(e) = &s.shutdown_error {
            return Err(e.clone());
        }
        s.running = false;
        s.signed_in = None;
        s.league = LeagueState::NotRunning;
        Ok(())
    }

    fn read_session(&self) -> Result<Option<Vec<u8>>, String> {
        let hook = {
            let mut s = self.s();
            if s.during_session_read.is_empty() { None } else { Some(s.during_session_read.remove(0)) }
        };
        if let Some(f) = hook {
            f();
        }
        Ok(self.s().session_file.clone())
    }

    fn session_modified_at(&self) -> Option<i64> {
        let mut s = self.s();
        if s.session_seen.0 != s.session_file {
            s.session_seen = (s.session_file.clone(), s.session_seen.1 + 1);
        }
        s.session_file.as_ref().map(|_| s.session_seen.1)
    }

    fn session_can_auto_login(&self) -> bool {
        let s = self.s();
        s.session_file.as_ref().is_some_and(|blob| s.sessions.contains_key(blob))
    }

    fn write_session(&self, blob: Option<&[u8]>) -> Result<(), String> {
        let mut s = self.s();
        s.calls.push("write".into());
        s.session_file = blob.map(<[u8]>::to_vec);
        Ok(())
    }

    fn launch_league(&self) -> Result<(), String> {
        let mut s = self.s();
        s.calls.push("launch".into());
        s.running = true;
        s.signed_in = s.session_file.as_ref().and_then(|b| s.sessions.get(b).cloned());
        s.login_screen_until = s.login_screen_flash.take().map(|d| std::time::Instant::now() + d);
        // 這次啟動卡在啟動中；上次卡住、這次沒卡的話恢復正常
        if s.launch_stalls > 0 {
            s.launch_stalls -= 1;
            s.client_override = Some(ClientState::Starting);
            s.stalled = true;
        } else if std::mem::take(&mut s.stalled) {
            s.client_override = None;
        }
        Ok(())
    }

    fn open_league(&self) -> Result<(), String> {
        let mut s = self.s();
        // 跟正式版一樣：正在更新、暫停中、要使用者處理的不送開啟請求（`calls` 裡的 "open" 是有送出的請求）
        if matches!(s.patch, LeaguePatch::Paused | LeaguePatch::Updating { .. } | LeaguePatch::Stuck(_)) {
            return Err("LoL 正在更新或暫停中".into());
        }
        s.calls.push("open".into());
        if let Some(e) = s.open_league_error.clone() {
            return Err(e);
        }
        if s.patch != LeaguePatch::Ready {
            return Err("LoL 要先更新".into());
        }
        // 真的客戶端要等 LoL 的行程出現才回成功：成功之後 LoL 就是開著的。
        // 真的 LoL 剛啟動時 phase 還讀不到、會擋下一次切帳；這裡直接當成已經到主畫面，測試接著切帳才不用先等
        if s.league == LeagueState::NotRunning {
            s.league = LeagueState::Phase("None".into());
        }
        Ok(())
    }

    fn league_patch(&self) -> LeaguePatch {
        let mut s = self.s();
        if let Some(next) = s.patch_next.pop_front() {
            s.patch = next;
        }
        s.patch.clone()
    }

    fn show_league(&self) -> Result<(), String> {
        let mut s = self.s();
        s.calls.push("show".into());
        // 跟正式版一樣只看 LoL 客戶端（不看遊戲本體）
        if matches!(s.league, LeagueState::NotRunning) {
            return Err(crate::platform::LEAGUE_NOT_RUNNING.into());
        }
        s.show_league_error.clone().map_or(Ok(()), Err)
    }

    fn ranked_stats(&self) -> Result<FromLeague<RankedStats>, String> {
        self.league_read(|s| s.ranked.clone())
    }

    fn ranked_stats_of(&self, puuid: &str) -> Result<FromLeague<RankedStats>, String> {
        let mut s = self.s();
        if let Some(hook) = s.during_ranked_others.clone() {
            hook(puuid, &mut s);
        }
        let data = s.ranked_others.get(puuid).cloned().ok_or_else(|| "排位資料回應 404".to_string())?;
        let signed_in = s.signed_in.as_ref().map(|id| id.puuid.clone()).ok_or("LoL 沒有登入")?;
        let lcu = s.league_puuid_override.clone().unwrap_or(signed_in);
        Ok(FromLeague { puuid: lcu, data })
    }

    fn account_status(&self) -> Result<FromLeague<AccountStatus>, String> {
        self.league_read(|s| s.status.clone())
    }

    fn login_banned(&self) -> bool {
        let s = self.s();
        !matches!(s.league, LeagueState::NotRunning) && s.league_login_banned
    }

    fn riot_ban(&self, puuid: &str) -> Result<Option<GameBan>, String> {
        let s = self.s();
        if let Some(e) = &s.riot_ban_error {
            return Err(e.clone());
        }
        match &s.signed_in {
            Some(id) if id.puuid == puuid => Ok(s.riot_bans.get(puuid).copied()),
            _ => Err("登入的不是這個帳號".into()),
        }
    }

    fn default_persisted_settings(&self) -> Option<std::path::PathBuf> {
        self.s().persisted_settings_default.clone()
    }

    fn running_persisted_settings(&self) -> Option<std::path::PathBuf> {
        let s = self.s();
        if matches!(s.league, LeagueState::NotRunning) {
            return None;
        }
        s.league_file.clone().or_else(|| s.persisted_settings_default.clone()).filter(|p| p.is_file())
    }

    fn game_settings(&self) -> Result<SettingsRead, String> {
        let mut s = self.s();
        if matches!(s.league, LeagueState::NotRunning) {
            return Err(crate::platform::LEAGUE_NOT_RUNNING.into());
        }
        if s.league_starting {
            return Ok(SettingsRead::Starting);
        }
        let signed_in = s.signed_in.as_ref().map(|id| id.puuid.clone()).ok_or("LoL 沒有登入")?;
        let puuid = s.league_puuid_override.clone().unwrap_or(signed_in);
        if !s.league_settings_ready {
            return Ok(SettingsRead::Loading { puuid });
        }
        // 真的 LoL 是載入完、改設定後寫檔；假的每次讀都寫一次，讓設定檔一直是記憶體的樣子，測試不用另外模擬載入
        ensure_local(&mut s, &puuid);
        write_from_memory(&mut s, &puuid, false);
        let data = s.league_settings.get(&puuid).cloned().unwrap_or_else(empty_settings);
        Ok(SettingsRead::Loaded(FromLeague { puuid, data }))
    }

    fn patch_game_settings(&self, puuid: &str, kind: SettingsKind, body: &serde_json::Value) -> Result<(), PatchError> {
        let mut s = self.s();
        s.calls.push(match kind {
            SettingsKind::Game => "patch_game".into(),
            SettingsKind::Input => "patch_input".into(),
        });
        let fail = s.settings_patch_error.clone().filter(|(which, _)| which.is_none_or(|w| w == kind)).map(|(_, e)| e);
        if let Some(e @ PatchError::NotSent(_)) = &fail {
            return Err(e.clone());
        }
        let lcu = s.league_puuid_override.clone().or_else(|| s.signed_in.as_ref().map(|id| id.puuid.clone()));
        if lcu.as_deref() != Some(puuid) {
            return Err(PatchError::NotSent("LoL 登入的不是這個帳號".into()));
        }
        ensure_local(&mut s, puuid);
        let ignores = s.league_ignores.clone();
        let entry = s
            .league_settings
            .entry(puuid.to_string())
            .or_insert_with(|| LeagueSettings { game: serde_json::json!({}), input: serde_json::json!({}) });
        let target = match kind {
            SettingsKind::Game => &mut entry.game,
            SettingsKind::Input => &mut entry.input,
        };
        // 跟 LCU 一樣是合併：只改帶來的項目
        for (section, kv) in body.as_object().into_iter().flatten() {
            let Some(sec) =
                target.as_object_mut().map(|t| t.entry(section.clone()).or_insert_with(|| serde_json::json!({})))
            else {
                continue;
            };
            for (k, v) in kv.as_object().into_iter().flatten() {
                if ignores.iter().any(|(is, ik)| is == section && ik == k) {
                    continue;
                }
                if let Some(sec) = sec.as_object_mut() {
                    sec.insert(k.clone(), v.clone());
                }
            }
        }
        // 改完 LoL 把記憶體寫回設定檔（實測 0.6 秒內）
        write_from_memory(&mut s, puuid, true);
        fail.map_or(Ok(()), Err)
    }

    fn voice_settings(&self) -> Result<FromLeague<VoiceSettings>, String> {
        let s = self.s();
        if matches!(s.league, LeagueState::NotRunning) {
            return Err(crate::platform::LEAGUE_NOT_RUNNING.into());
        }
        let signed_in = s.signed_in.as_ref().map(|id| id.puuid.clone()).ok_or("LoL 沒有登入")?;
        let puuid = s.league_puuid_override.clone().unwrap_or(signed_in);
        let data = s.league_voice.get(&puuid).cloned().ok_or("讀不到 LoL 的語音設定")?;
        Ok(FromLeague { puuid, data })
    }

    fn patch_voice_settings(&self, puuid: &str, changes: &VoiceSettings) -> Result<(), PatchError> {
        let mut s = self.s();
        s.calls.push("patch_voice".into());
        let fail = s.voice_patch_error.clone();
        if let Some(e @ PatchError::NotSent(_)) = &fail {
            return Err(e.clone());
        }
        let lcu = s.league_puuid_override.clone().or_else(|| s.signed_in.as_ref().map(|id| id.puuid.clone()));
        if lcu.as_deref() != Some(puuid) {
            return Err(PatchError::NotSent("LoL 登入的不是這個帳號".into()));
        }
        ensure_local(&mut s, puuid);
        let ignores = s.league_ignores.clone();
        for (name, v) in changes {
            if ignores.iter().any(|(section, n)| section == "lol-premade-voice" && n == name) {
                continue;
            }
            s.league_voice.entry(puuid.to_string()).or_default().insert(name.clone(), v.clone());
            // 按鍵說話的鍵也換進快捷鍵；別的快捷鍵用了同一個鍵就解除
            let event = match name.as_str() {
                "pushToTalkKey" => "evtPushToTalk",
                "pushToTalkTeamKey" => "evtPushToTalkTeam",
                _ => continue,
            };
            if s.voice_shortcuts_stall {
                continue;
            }
            let settings = s.league_settings.entry(puuid.to_string()).or_insert_with(empty_settings);
            if let Some(events) = settings.input.get_mut("GameEvents").and_then(serde_json::Value::as_object_mut) {
                for (_, taken) in events.iter_mut().filter(|(_, x)| *x == v && v != "[<Unbound>]") {
                    *taken = serde_json::json!("[<Unbound>]");
                }
                events.insert(event.to_string(), v.clone());
            }
        }
        write_from_memory(&mut s, puuid, true);
        fail.map_or(Ok(()), Err)
    }

    fn reload_game_settings(&self, puuid: &str) -> Result<(), PatchError> {
        let mut s = self.s();
        s.calls.push("reload".into());
        let fail = s.settings_reload_error.clone();
        if let Some(e @ PatchError::NotSent(_)) = &fail {
            return Err(e.clone());
        }
        let lcu_puuid = s.league_puuid_override.clone().or_else(|| s.signed_in.as_ref().map(|id| id.puuid.clone()));
        if lcu_puuid.as_deref() != Some(puuid) {
            return Err(PatchError::NotSent("LoL 登入的不是這個帳號".into()));
        }
        if s.settings_reload_lost {
            return Err(PatchError::Unconfirmed("逾時".into()));
        }
        ensure_local(&mut s, puuid);
        // 檔案裡 LCU 有的項目照型別換進記憶體（不收的值照舊），其餘的放進沒開放的那份
        if let Some((_, file)) = read_league_file(&s) {
            let ignores = s.league_ignores.clone();
            let mut lcu = s.league_settings.get(puuid).cloned().unwrap_or_else(empty_settings);
            let mut local = s.league_local.get(puuid).cloned().unwrap_or_default();
            for (key, value) in file_entries(&file) {
                let Some(like) = exposed(&lcu, &key).cloned() else {
                    local.insert(key, value);
                    continue;
                };
                // 按鍵說話的鍵以語音設定為準：從設定檔改會被換回去
                let voice_key = s.league_voice.contains_key(puuid) && key.2.starts_with("evtPushToTalk");
                if voice_key || ignores.iter().any(|(is, ik)| *is == key.1 && *ik == key.2) {
                    continue;
                }
                let part = if key.0 == "Game.cfg" { &mut lcu.game } else { &mut lcu.input };
                if let (Some(v), Some(slot)) = (
                    value.as_str().and_then(|t| from_file_text(t, &like)),
                    part.get_mut(&key.1).and_then(|sec| sec.get_mut(&key.2)),
                ) {
                    *slot = v;
                }
            }
            s.league_settings.insert(puuid.to_string(), lcu);
            s.league_local.insert(puuid.to_string(), local);
        }
        fail.map_or(Ok(()), Err)
    }
}

#[derive(Default)]
pub struct FakeOs {
    pub state: Mutex<FakeOsState>,
}

pub struct FakeOsState {
    /// 最後寫入剪貼簿的內容與是否為敏感資料
    pub clipboard: Option<(String, bool)>,
    pub presence: PresenceResult,
    pub presence_calls: u32,
    /// Windows Hello 還開著的時候電腦鎖定了（或 Hello 疊在鎖定畫面上）
    pub locks_during_presence: bool,
    pub idle_seconds: u64,
    pub locked: bool,
    pub resumed: bool,
}

impl Default for FakeOsState {
    fn default() -> Self {
        FakeOsState {
            clipboard: None,
            presence: PresenceResult::Verified,
            presence_calls: 0,
            locks_during_presence: false,
            idle_seconds: 0,
            locked: false,
            resumed: false,
        }
    }
}

impl FakeOs {
    pub fn s(&self) -> std::sync::MutexGuard<'_, FakeOsState> {
        self.state.lock().unwrap()
    }
}

impl OsPlatform for FakeOs {
    fn copy_text(&self, text: &str, secret: bool) -> Result<(), String> {
        self.s().clipboard = Some((text.to_string(), secret));
        Ok(())
    }

    fn verify_presence(&self, _message: &str) -> PresenceResult {
        let mut s = self.s();
        s.presence_calls += 1;
        s.locked |= s.locks_during_presence;
        s.presence
    }

    fn idle_seconds(&self) -> u64 {
        self.s().idle_seconds
    }

    fn session_locked(&self) -> Option<String> {
        self.s().locked.then(|| "測試設定的鎖定".into())
    }

    fn resumed_from_sleep(&self) -> bool {
        std::mem::take(&mut self.s().resumed)
    }
}

/// 不做真的保護，只加上標記，確認金鑰圈與舊金鑰有經過 Keystore。
pub struct FakeKeystore;

impl Keystore for FakeKeystore {
    fn protect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        Ok([b"fake:".as_slice(), data].concat())
    }

    fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        data.strip_prefix(b"fake:").map(<[u8]>::to_vec).ok_or_else(|| "不是 FakeKeystore 保護的資料".to_string())
    }
}

pub struct FakeClock(pub AtomicI64);

impl FakeClock {
    pub fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// 整合測試用的短等待設定；需要個別測逾時或閃現時再用 `..fast_timing()` 覆寫。
pub fn fast_timing() -> Timing {
    Timing {
        poll: Duration::from_millis(5),
        shutdown: Duration::from_secs(1),
        verify: Duration::from_millis(400),
        awaiting_user: Duration::from_millis(1500),
        identity_settle: Duration::from_millis(200),
        rank_retry: Duration::from_millis(5),
        rank_retries: 2,
        starting_grace: Duration::from_millis(100),
        login_settle: Duration::ZERO,
        client_restarts: 2,
        patch_stall: Duration::from_millis(300),
        settings_flush: Duration::from_millis(100),
    }
}
