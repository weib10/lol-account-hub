// 助手對外的兩個出口：Riot 平台與作業系統。正式版接 Windows 與 Riot 本機 API（src/win），
// 測試接 src/fakes。核心邏輯只透過這裡的 trait 碰外部世界。
use std::time::Duration;

use crate::model::{GameBan, RankValue};

/// Riot Client 回報的已登入身分。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub puuid: String,
    pub riot_id: Option<String>,
    pub region: Option<String>,
    pub login_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientState {
    NotRunning,
    /// 客戶端在開機中，還不能判斷登入狀態
    Starting,
    /// 只剩背景服務：`RiotClientServices` 已經跑了一陣子，Riot Client 與 LoL 客戶端都沒有視窗程序，本機 API 又讀不到登入者。
    /// 多半是使用者關了視窗、背景服務留著（實機 2026-11-12）；沒有人在用客戶端，切帳直接關掉重開、不問（決策 S33）。
    /// 剛啟動、視窗還沒出來的客戶端是 Starting，不是這個
    Background,
    /// 停在登入畫面
    NeedsLogin,
    SignedIn(Identity),
    /// 客戶端在跑，但讀不到它的狀態
    Unknown(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeagueState {
    NotRunning,
    /// LCU gameflow phase 原字串，例如 Lobby、ChampSelect、InProgress
    Phase(String),
    /// LoL 在跑，但讀不到它的狀態
    Unknown(String),
}

/// LoL 的更新狀態（Riot Client `/patch-proxy/v2/patch-states/products/league_of_legends/patchlines/live`，實機 2026-11-18）。
/// LoL 要更新時，要求開 LoL 會被拒絕（424 `launch_failed_product_not_up_to_date`），同時排進優先更新
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeaguePatch {
    /// 已是最新，或讀不到
    Ready,
    /// 正在更新（含檢查更新、裝相依元件、修復中）。`percent` 是整體進度，換到下一段時可能往回掉；
    /// `done_bytes` 是已處理的量，拿來判斷有沒有進度（1% 約 1.3 GB，網路慢時好幾分鐘才動一格；剩餘時間會自己跳，不算進度）
    Updating { percent: Option<u8>, remaining_secs: Option<u64>, done_bytes: Option<u64> },
    /// 要更新、但還沒開始（OutOfDate）。要求開 LoL 會排進更新；剛排進去、還沒開始跑時也是這個
    Waiting,
    /// 要更新、沒在跑，而且是使用者在 Riot Client 取消了更新（product registry 的 `user_cancelled_patching`）
    Cancelled,
    /// 使用者在 Riot Client 按了暫停（實機 2026-11-18），LoL 開不了。要求開 LoL 會讓它接著更新（實測），
    /// 等於蓋掉使用者的決定，所以不送。暫停的是不影響開 LoL 的背景更新（`launchable`）時回 Ready
    Paused,
    /// 要使用者在 Riot Client 處理：需要修復、更新出錯、沒有安裝。內容是給人看的原因
    Stuck(String),
}

/// 這些 phase 代表正在排隊、選角或對局，禁止破壞性切帳。
pub const BLOCKING_PHASES: [&str; 8] = [
    "Matchmaking",
    "ReadyCheck",
    "ChampSelect",
    "GameStart",
    "InProgress",
    "Reconnect",
    "WaitingForStats",
    // Clash 報到中：關客戶端會掉出報到
    "CheckedIntoTournament",
];

/// 擋切帳的 phase 裡，遊戲本體已經關掉（使用者關了遊戲、對局還沒結束）時可以在警告、確認後照樣切換的：
/// 切走只是可能被算掛網或離開對局。排隊、選角、Clash 報到會直接打斷別人，沒有例外；遊戲本體還開著也照樣擋
pub const UNFINISHED_GAME_PHASES: [&str; 3] = ["InProgress", "Reconnect", "WaitingForStats"];

/// 遊戲本體已經關掉、對局還沒結束（使用者關了遊戲）：切換前要先警告、確認後才切
pub fn unfinished_game(phase: Option<&str>, game_running: bool) -> bool {
    phase.is_some_and(|p| UNFINISHED_GAME_PHASES.contains(&p)) && !game_running
}

/// 現在不能切換帳號（要關客戶端的那種）的原因：排隊、選角、對局中。可以切、或確認後可以切（`unfinished_game`）時是 None。
/// 給畫面停用按鈕、寫提示用（`Status::switch_lock`）；真的切的時候 switch.rs 會用當下重新讀到的狀態再擋一次
pub fn switch_lock(phase: Option<&str>, game_running: bool) -> Option<String> {
    let p = phase.filter(|p| BLOCKING_PHASES.contains(p))?;
    (!unfinished_game(phase, game_running)).then(|| format!("{}，現在不能切換帳號", phase_label(p)))
}

pub fn phase_label(phase: &str) -> &str {
    match phase {
        "Matchmaking" => "排隊中",
        "ReadyCheck" => "等待接受對戰",
        "ChampSelect" => "選角中",
        "GameStart" | "InProgress" => "對局中",
        "Reconnect" => "等待重新連線",
        "WaitingForStats" => "等待結算",
        "CheckedIntoTournament" => "Clash 報到中",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 擋下切帳的原因會顯示在畫面上：每個擋下的 phase 都要有中文說法，不能露出 LCU 的原字串
    #[test]
    fn every_blocking_phase_has_a_chinese_label() {
        for p in BLOCKING_PHASES {
            let label = phase_label(p);
            assert!(label != p && !label.is_ascii(), "{p} -> {label}");
        }
    }

    /// 確認後可以照樣切換的只有對局中到結算這幾個，而且都在擋切帳的清單裡（不確認就照樣擋）
    #[test]
    fn unfinished_game_phases_are_blocking_phases() {
        for p in UNFINISHED_GAME_PHASES {
            assert!(BLOCKING_PHASES.contains(&p), "{p}");
        }
    }

    /// 畫面拿到的「不能切的原因」：排隊、選角擋；對局中遊戲本體還開著擋，關掉了改成確認後可切；大廳、沒開都可以切
    #[test]
    fn switch_lock_for_the_page() {
        assert_eq!(switch_lock(Some("ChampSelect"), false).as_deref(), Some("選角中，現在不能切換帳號"));
        assert_eq!(switch_lock(Some("InProgress"), true).as_deref(), Some("對局中，現在不能切換帳號"));
        assert_eq!(switch_lock(Some("InProgress"), false), None);
        assert!(unfinished_game(Some("InProgress"), false));
        assert!(!unfinished_game(Some("InProgress"), true));
        assert!(!unfinished_game(Some("ChampSelect"), false));
        assert_eq!(switch_lock(Some("Lobby"), false), None);
        assert_eq!(switch_lock(None, false), None);
    }
}

/// 單雙與彈性各自的結果：`Ok(None)` 是未定級，`Err` 是這個佇列讀取失敗。
#[derive(Clone, Debug)]
pub struct RankedStats {
    pub solo: Result<Option<RankValue>, String>,
    pub flex: Result<Option<RankValue>, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wallet {
    pub blue_essence: i64,
    pub rp: i64,
}

/// 從 LoL 讀到的帳號狀態，每一項各自成功或失敗。
#[derive(Clone, Debug)]
pub struct AccountStatus {
    pub level: Result<u32, String>,
    pub wallet: Result<Wallet, String>,
    /// 擁有的正式英雄數，不含「經典」這類模式的英雄複本
    pub champions: Result<u32, String>,
    /// 擁有的造型數加上戰利品裡的永久造型，不含預設造型、炫彩、碎片與「經典」英雄複本的造型
    pub skins: Result<u32, String>,
    pub honor_level: Result<i32, String>,
    pub banned: Result<bool, String>,
    pub chat: Result<ChatLimit, String>,
    pub ranked_restricted: Result<bool, String>,
    pub warnings: Result<Warnings, String>,
}

/// 聊天限制：到期時間（毫秒，還沒到才有）與剩餘場數（大於 0 才有）。兩個都沒有就是沒有限制
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChatLimit {
    pub until: Option<i64>,
    pub games: Option<u32>,
}

impl ChatLimit {
    pub fn restricted(&self) -> bool {
        self.until.is_some() || self.games.is_some()
    }
}

/// 行為警告卡：每張卡的類別（例如 INAPPROPRIATE_TEXT）與卡上帶的處罰
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Warnings {
    pub kinds: Vec<String>,
    pub penalties: Vec<crate::model::Penalty>,
}

/// 從 LoL 客戶端（LCU）讀到的資料，連同 LCU 自己回報的登入者（`/lol-summoner/v1/current-summoner` 的 puuid）。
/// Riot Client 的身分跟 LCU 的資料是分開問的，中間可能切了帳號；同步只在兩邊是同一個 puuid 時才寫入（見 `rank::sync_current`）
#[derive(Clone, Debug)]
pub struct FromLeague<T> {
    pub puuid: String,
    pub data: T,
}

/// LoL 客戶端記憶體裡的遊戲設定：LCU `/lol-game-settings/v1/game-settings`（對應設定檔的 `Game.cfg`）與
/// `input-settings`（對應 `Input.ini`），形狀是 `{ 區段: { 名稱: 值 } }`，值有型別（布林、數字、字串）
#[derive(Clone, Debug, PartialEq)]
pub struct LeagueSettings {
    pub game: serde_json::Value,
    pub input: serde_json::Value,
}

/// 帳號的隊伍語音設定：名稱（照帳號設定 `LCUPreferences/lol-premade-voice` 的寫法）→ 值。只有跟著帳號走的項目，見 `VOICE_FIELDS`
pub type VoiceSettings = std::collections::BTreeMap<String, serde_json::Value>;

/// 跟著帳號走的語音項目：帳號設定裡的名稱、LoL 正在用的那份（`/lol-premade-voice/v1/settings`）裡的名稱
const VOICE_FIELDS: [(&str, &str); 6] = [
    ("autoJoin", "autoJoin"),
    ("autoJoinTeamVoice", "autoJoinTeamVoice"),
    ("inputMode", "inputMode"),
    ("muteOnConnect", "muteOnConnect"),
    ("pushToTalkKey", "pttKey"),
    ("pushToTalkTeamKey", "pushToTalkTeamKey"),
];

/// 挑出語音項目：以帳號設定為準（LoL 剛開好時正在用的那份可能還是空白），帳號沒存過的項目（2026-12-28 實測真的會缺）看正在用的值
pub fn voice_settings_from(account: &serde_json::Value, live: &serde_json::Value) -> VoiceSettings {
    VOICE_FIELDS
        .iter()
        .filter_map(|(name, live_name)| {
            let v = account.pointer(&format!("/data/{name}")).or_else(|| live.get(live_name))?;
            Some(((*name).to_string(), v.clone()))
        })
        .collect()
}

/// 要寫哪一份 LCU 設定
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsKind {
    Game,
    Input,
}

/// 讀 LoL 客戶端裡的遊戲設定讀到哪一步
#[derive(Clone, Debug)]
pub enum SettingsRead {
    /// LoL 客戶端還在開：LCU 還沒回應，或還沒有召喚師資料（實測剛開 4 秒連線被拒、8 秒召喚師回 404）
    Starting,
    /// LCU 回應了，但還沒載入完這個帳號的設定（`/lol-game-settings/v1/ready` 不是 true；這時設定檔可能還是上一個帳號的）
    Loading {
        puuid: String,
    },
    Loaded(FromLeague<LeagueSettings>),
}

/// 寫 LCU 設定失敗：確定沒送出（或 LoL 拒絕），還是送出了卻沒能確認結果（逾時、寫完核對登入者時讀不到或換了人）
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatchError {
    NotSent(String),
    Unconfirmed(String),
}

pub trait RiotPlatform: Send + Sync {
    fn client_state(&self) -> ClientState;
    /// LCU 的 gameflow phase。遊戲本體（League of Legends.exe）在跑時一律回 InProgress，不問 LCU
    fn league_state(&self) -> LeagueState;
    /// 遊戲本體（League of Legends.exe）在跑。跟 `league_state` 分開問：LCU 說 InProgress 不代表遊戲還開著（使用者關了遊戲）
    fn game_running(&self) -> bool;
    /// 正在使用同一個 Riot Client 的其他遊戲（例如 VALORANT）
    fn other_riot_game(&self) -> Option<String>;
    /// 只關閉 Riot／LoL 相關程序，等到全部結束或逾時
    fn shutdown(&self, timeout: Duration) -> Result<(), String>;
    /// 找得到可以啟動的 Riot Client；找不到時回傳試過哪些位置
    fn client_installed(&self) -> Result<(), String>;
    /// 目前的登入狀態檔；檔案不存在時回 None
    fn read_session(&self) -> Result<Option<Vec<u8>>, String>;
    /// 登入狀態檔最後改動的時間（毫秒時間戳）；檔案不存在或讀不到時回 None
    fn session_modified_at(&self) -> Option<i64>;
    /// 目前這份登入狀態檔能不能在客戶端重開後自動登入。沒勾「保持登入」的檔不能拿來蓋掉可用的快速登入
    fn session_can_auto_login(&self) -> bool {
        false
    }
    /// 清掉當機留下的登入狀態暫存檔
    fn clean_session_leftovers(&self) {}
    /// 寫入登入狀態檔；None 代表移除（讓客戶端停在登入畫面）
    fn write_session(&self, blob: Option<&[u8]>) -> Result<(), String>;
    fn launch_league(&self) -> Result<(), String>;
    /// 已登入時開啟或帶到前景 LoL。LoL 要更新時 Riot Client 會拒絕開、改排更新，這裡回 Err（等更新見 `league_patch`）
    fn open_league(&self) -> Result<(), String>;
    /// LoL 的更新狀態；讀不到就當成不用更新（開 LoL 失敗時照原本的錯誤回報）
    fn league_patch(&self) -> LeaguePatch;
    /// 讀不到 LCU 的登入者、或讀取途中登入者換了，回 Err（核對不了就不寫）
    fn ranked_stats(&self) -> Result<FromLeague<RankedStats>, String>;
    /// 用目前登入的 LoL 查同伺服器另一個帳號的牌位。LoL 不給別人的敗場與衰退天數，這兩項一律當成沒讀到；
    /// 沒牌位時分不出是未定級還是沒給。`FromLeague::puuid` 是 LCU 當時的登入者，呼叫端要核對它就是 Riot Client 登入的那個
    fn ranked_stats_of(&self, puuid: &str) -> Result<FromLeague<RankedStats>, String>;
    /// 請 LoL 客戶端把自己的視窗叫到前景（LCU `/riotclient/ux-show`，由 LoL 自己顯示，助手不碰視窗、不模擬輸入）。
    /// LoL 沒開或 LCU 拒絕時回 Err
    fn show_league(&self) -> Result<(), String>;
    /// LoL 沒開或讀不到登入者時回 Err；個別項目失敗放在各自的欄位
    fn account_status(&self) -> Result<FromLeague<AccountStatus>, String>;
    /// 這個帳號登入階段就被停權，LoL 客戶端因此登不進去：LCU 說「沒有登入」（召喚師資料 404），但 `active-ban` 是 true
    /// （2026-11-25 實測永久停權、`ILLEGITIMATE_ACCOUNT_TRANSFER`）。這時召喚師、牌位、帳號狀態通通讀不到，只剩這個訊號。
    /// 兩個條件缺一個（例如剛開機召喚師還沒載入）都不算；LoL 沒開或讀不到也是 false
    fn login_banned(&self) -> bool {
        false
    }
    /// 這個帳號的 LoL 有沒有被停權、到什麼時候。問的是 Riot Client，登入後、LoL 開起來之前就讀得到。
    /// Riot Client 登入的不是 `puuid` 或讀不到時回 Err。Ok(None) 是沒看到停權，不拿來清掉 LCU 讀到的停權
    fn riot_ban(&self, _puuid: &str) -> Result<Option<GameBan>, String> {
        Ok(None)
    }
    /// 自動找到的 LoL 遊戲內設定檔（`<安裝位置>\Config\PersistedSettings.json`）：第一個有 Config 資料夾的安裝位置。
    /// 使用者可以在設定裡改成別的位置（見 `game_settings`）
    fn default_persisted_settings(&self) -> Option<std::path::PathBuf>;
    /// 執行中 LoL 客戶端自己的設定檔（從程序的位置找，套用時寫這份：LoL 只重讀自己那份）；LoL 沒開或找不到是 None
    fn running_persisted_settings(&self) -> Option<std::path::PathBuf>;
    /// LoL 客戶端記憶體裡的遊戲設定與 LCU 回報的登入者（實測 LoL 開好後 5–10 秒才載入完）。LoL 沒開、或讀到一半出錯時回 Err
    fn game_settings(&self) -> Result<SettingsRead, String>;
    /// 請 LoL 客戶端改設定（PATCH，只帶要改的項目；跟在遊戲「選項」裡改一樣，LoL 自己寫設定檔）。
    /// LCU 的登入者不是 `puuid` 就不寫；寫完再核對一次，途中換了人回 Err
    fn patch_game_settings(&self, puuid: &str, kind: SettingsKind, body: &serde_json::Value) -> Result<(), PatchError>;
    /// 請 LoL 客戶端重讀設定檔（LCU `POST /lol-game-settings/v1/reload-post-game`，每場打完它自己也會做一次）：
    /// 檔案裡 LCU 管的項目換進記憶體並推上帳號雲端，LCU 沒開放的項目留在記憶體與檔案裡給遊戲讀。登入者的核對同 `patch_game_settings`
    fn reload_game_settings(&self, puuid: &str) -> Result<(), PatchError>;
    /// 目前登入帳號的隊伍語音設定；讀不到的項目不在裡面
    fn voice_settings(&self) -> Result<FromLeague<VoiceSettings>, String>;
    /// 改帳號的隊伍語音設定（只帶要改的項目，LoL 會合併，也會換進正在用的那份與快捷鍵）。登入者的核對同 `patch_game_settings`
    fn patch_voice_settings(&self, puuid: &str, changes: &VoiceSettings) -> Result<(), PatchError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresenceResult {
    Verified,
    Cancelled,
    /// 這台電腦沒有可用的 Windows Hello
    Unavailable,
}

pub trait OsPlatform: Send + Sync {
    /// 寫入剪貼簿。secret = true 時排除剪貼簿歷程與雲端同步，30 秒後若內容沒被換掉就清除。
    fn copy_text(&self, text: &str, secret: bool) -> Result<(), String>;
    /// 跳出 Windows Hello 確認有人在電腦前（會阻塞直到使用者回應）
    fn verify_presence(&self, message: &str) -> PresenceResult;
    fn idle_seconds(&self) -> u64;
    /// 電腦鎖定時回原因（寫進日誌，看得出是哪種情況判成鎖定），沒鎖回 None
    fn session_locked(&self) -> Option<String>;
    /// 上次呼叫之後電腦是否睡眠或休眠過
    fn resumed_from_sleep(&self) -> bool;
}

pub trait Keystore: Send + Sync {
    /// 用作業系統保護包裝資料金鑰（正式版是 DPAPI）
    fn protect(&self, data: &[u8]) -> Result<Vec<u8>, String>;
    fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, String>;
}

pub trait Clock: Send + Sync {
    /// UTC 毫秒
    fn now_ms(&self) -> i64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
    }
}

/// 讀 LoL 時找不到它的 lockfile。LoL 關閉途中先刪 lockfile、程序晚幾秒才結束，這段時間讀就是這個錯誤（見 `App::league_was_closing`）
pub const NO_LEAGUE_LOCKFILE: &str = "找不到 LoL 的 lockfile";

/// 讀 LoL 時它的程序已經不在了（讀之前問還在、讀的時候已經結束：見 `App::league_was_closing`）
pub const LEAGUE_NOT_RUNNING: &str = "LoL 客戶端沒有開啟";

/// 切帳流程的等待上限與輪詢間隔。測試會把它縮短。
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub poll: Duration,
    pub shutdown: Duration,
    pub verify: Duration,
    pub awaiting_user: Duration,
    /// 剛登入時 Riot Client 的 userInfo 可能還沒填好（有 puuid、還沒有登入帳號或 Riot ID）：
    /// 核對身分缺欄位時，最多再等這麼久重讀
    pub identity_settle: Duration,
    /// 賽後 LP 尚未更新時的重試間隔（逐次加倍）與次數
    pub rank_retry: Duration,
    pub rank_retries: u32,
    /// 切帳開始時客戶端停在啟動中，等這麼久還是啟動中就當成卡住、照常關掉重開
    pub starting_grace: Duration,
    /// 寫回保存的登入、重開客戶端之後，客戶端要連續停在登入畫面這麼久才當成登入失效：
    /// 自動登入完成前它可能短暫回報登入畫面，讀到一次就判失效會把還能用的登入標成失效
    pub login_settle: Duration,
    /// 重開後客戶端一直起不來（`verify` 內沒登入也沒停在登入畫面）時，最多再關掉重開幾次；第 n 輪等 `verify` × n
    pub client_restarts: u32,
    /// 開 LoL 時碰到 LoL 在更新：進度有在動就一直等，這麼久沒有進度才放棄
    pub patch_stall: Duration,
    /// 套用遊戲設定後，等 LoL 把記憶體裡的設定寫回設定檔最多這麼久（實測 PATCH 後約 0.25 秒）；等不到就講沒能確認
    pub settings_flush: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            poll: Duration::from_millis(500),
            // 先請 Riot Client 自己結束（約 6 秒），10 秒後才強制結束剩下的
            shutdown: Duration::from_secs(15),
            verify: Duration::from_secs(60),
            awaiting_user: Duration::from_secs(300),
            identity_settle: Duration::from_secs(5),
            rank_retry: Duration::from_secs(10),
            rank_retries: 3,
            // 電腦慢的話 Riot Client 開機要比較久；等不到也只是關掉重開
            starting_grace: Duration::from_secs(30),
            login_settle: Duration::from_secs(3),
            // 60 → 120 → 180 秒，最久約 6 分鐘才放棄
            client_restarts: 2,
            // 下載慢也還是有進度（看已處理的量）；這段時間都沒動多半是卡住了
            patch_stall: Duration::from_secs(300),
            settings_flush: Duration::from_secs(3),
        }
    }
}
