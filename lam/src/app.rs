// 助手的核心：所有使用者操作都經過 App，HTTP 層只負責轉譯。
// 狀態（帳號庫、解鎖階段、切帳工作、目前登入身分）都在這裡，外部世界只透過 platform 的 trait。
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;

use crate::backup::{BackupInfo, Backups};
use crate::model::{self, AccountView, DEFAULT_GROUP, Goal, Group, Lifecycle, SessionStatus};
use crate::platform::{ClientState, Clock, Keystore, OsPlatform, PresenceResult, RiotPlatform, Timing};
use crate::restore_diff::{Side, build_restore_preview};
use crate::store::{self, AccountRow, OpenError, Session, Store};
use crate::switch::{Job, JobControl};
use crate::vault::{Keys, Sealed, Unopened};

const DEFAULT_IDLE_LOCK_MINUTES: u64 = 15;
// 0 只停用閒置鎖定。保留舊版可存的自訂時間。
const IDLE_LOCK_MINUTES_RANGE: std::ops::RangeInclusive<u64> = 0..=1440;
const BOOTSTRAP_TTL_MS: i64 = 60_000;

// meta 表裡助手自己的狀態
/// 磁碟上客戶端登入狀態檔是誰的（puuid）：看到客戶端登入、或助手把登入狀態檔寫進客戶端時更新
const LAST_SEEN: &str = "last_seen_puuid";
/// 跟 `LAST_SEEN` 一起寫的隨機標記，同一個值也寫在資料夾的 `OWNER_STAMP_FILE`（見 `LoginOwnerState::owner_unknown`）
const OWNER_STAMP: &str = "login_owner_stamp";
/// 不在資料庫裡、不跟著資料庫回捲的那一份標記。內容只有隨機字串，沒有帳號資料
pub const OWNER_STAMP_FILE: &str = "login-owner.stamp";
/// 設定：每列戰績圖示用哪個網站（`match_history::SITES` 的 id）。還原備份時 meta 以目前為準，所以設定不會被舊備份換掉
const MATCH_HISTORY_SITE: &str = "match_history_site";
const IDLE_LOCK_MINUTES: &str = "idle_lock_minutes";

fn idle_lock_minutes(store: &Store) -> u64 {
    store
        .meta(IDLE_LOCK_MINUTES)
        .ok()
        .flatten()
        .and_then(|value| value.parse().ok())
        .filter(|minutes| IDLE_LOCK_MINUTES_RANGE.contains(minutes))
        .unwrap_or(DEFAULT_IDLE_LOCK_MINUTES)
}

/// 磁碟上的登入狀態檔確定是從這個 puuid 保存的登入自動登入出來的（見 `LoginOwnerState::verified_login`）
const LOGIN_VERIFIED: &str = "login_verified_puuid";
/// 資料夾裡記「確定是已驗證那個帳號的登入狀態檔」的修改時間（毫秒）：重開後對得上，才確定檔案在助手沒在跑時沒被改過
/// （見 `LoginOwnerState::own_file`）。不放資料庫：token 每次輪換都會變，放進去會讓今天的 daily 跟資料庫對不上（見 `Backups::adopt_if_unchanged`）
const OWN_FILE_SEEN: &str = "login-file.seen";
/// 金鑰圈的編號（見 `vault::Ring`）：啟動時跟資料夾裡的金鑰圈對得上，才確定金鑰圈是這個資料庫的
const KEYRING_ID: &str = "keyring_id";

#[derive(Debug, PartialEq, Eq)]
pub enum ErrorKind {
    BadRequest,
    NotFound,
    Conflict,
    /// 送來的舊值跟目前的不同（別的分頁或切帳流程改過）：409，回應帶 `stale: true` 讓畫面重新載入
    Stale,
    /// 使用者確認後可以繼續的衝突：409，回應帶 `confirm: {kind, token}`；同意時把 `token` 放進 `confirmed[kind]` 重送。
    /// 只有這種 409 能確認，`token` 綁定當時看到的對象（見 `App::link_current`）
    Confirm {
        kind: &'static str,
        token: String,
    },
    /// 需要先解鎖
    Locked,
    Forbidden,
    Internal,
}

#[derive(Debug)]
pub struct AppError {
    pub kind: ErrorKind,
    pub message: String,
}

pub type AppResult<T> = Result<T, AppError>;

pub fn err<T>(kind: ErrorKind, message: impl Into<String>) -> AppResult<T> {
    Err(AppError { kind, message: message.into() })
}

fn needs_confirm<T>(kind: &'static str, token: &str, message: String) -> AppResult<T> {
    err(ErrorKind::Confirm { kind, token: token.to_string() }, message)
}

impl From<String> for AppError {
    fn from(message: String) -> Self {
        AppError { kind: ErrorKind::Internal, message }
    }
}

/// 讀到的客戶端登入狀態檔（見 `App::read_login_file_of`）
pub(crate) enum LoginFile {
    /// 讀檔前後客戶端都登入著同一個帳號：是它的檔
    Of(Vec<u8>),
    Missing,
    /// 讀完時客戶端登入的是別的帳號：讀到的多半是那個帳號的檔
    Changed,
    /// 讀完時看不出客戶端登入的是誰（狀態暫時讀不到、剛關掉或登出）：讀到的檔不一定是誰的
    Unconfirmed,
}

/// 推給所有分頁的通知（SSE）
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Job {
        job: Job,
    },
    /// 帳號資料變了。分頁一律整份重新讀清單（沒變的列畫面會沿用，見 app.js 的 renderList），
    /// 所以改到哪幾筆不送出去（呼叫端照舊傳 `ids`，目前沒有人讀）
    Accounts {
        #[serde(skip)]
        ids: Vec<String>,
    },
    Groups,
    /// 共用自訂欄位新增、改名、排序或刪除了
    Fields,
    Lock {
        unlocked: bool,
    },
    Status,
    Sync {
        account_id: String,
        ok: bool,
        message: String,
    },
}

pub struct Deps {
    pub riot: Arc<dyn RiotPlatform>,
    pub os: Arc<dyn OsPlatform>,
    pub keystore: Arc<dyn Keystore>,
    pub clock: Arc<dyn Clock>,
    pub timing: Timing,
    pub data_dir: PathBuf,
}

#[derive(Default)]
struct UnlockState {
    unlocked: bool,
}

struct LoginOwnerState {
    /// meta 的 last_seen_puuid（磁碟上登入狀態檔的擁有者），在記憶體裡留一份免得每次都寫資料庫
    last_seen: Option<String>,
    /// `last_seen` 信不得：資料庫裡的標記跟資料夾裡的對不上，代表資料庫不是上次記下擁有者時的那一份
    /// （照拒絕啟動訊息手動換回備份、當機後變更遺失、換回部署複本），`last_seen` 可能是舊值，跟它一起回來的「已驗證」也不能信
    /// （啟動時清掉，見 `LoginOwner::load`）。看到客戶端登入、或助手自己寫過檔之後就知道了
    owner_unknown: bool,
    /// 這份資料庫已經有標記，或這次執行已經試過補上（還沒有的話，下一次記擁有者時補，值沒變也補）
    owner_stamped: bool,
    /// 磁碟上的登入狀態檔確定是從這個 puuid 保存的登入「自動登入」出來的：助手寫入它保存的檔、客戶端自己登入成它，
    /// 之後沒看到登出或換人。只有這時切走前才拿檔案更新它保存的登入（token 輪換）；檔案內容核對不了是誰的、
    /// 能不能自動登入，使用者自己登入（可能沒勾保持登入）的檔不能蓋掉可用的快速登入。
    /// 存在 meta（LOGIN_VERIFIED）：助手開機時啟動、客戶端用助手上次寫的檔自動登入，重開後仍要繼續更新 token。
    /// 殘留風險：助手沒在跑時客戶端被登出又手動登入，重開後無從得知，旗標仍有效
    verified_login: Option<String>,
    /// 確定是 `verified_login` 的那份登入狀態檔的修改時間；檔案現在的時間不是這個，內容就可能是別人的。
    /// 只管客戶端讀不到登入者時（關著、只剩背景服務）能不能拿檔案更新；看得到登入者時身分當下就核對得了
    own_file: Option<i64>,
    /// 上次看客戶端之後，檔案再變也一定還是 `verified_login` 的：那時它登入著，或之後只剩背景服務（沒有視窗，換不了人）。
    /// 啟動中、讀不到狀態時可能有人在換帳號，就不成立
    owner_stays: bool,
}

/// 客戶端登入狀態檔的擁有者與「已驗證自動登入」狀態。
/// 兩把鎖：
/// - `write`：序列化 `login-owner.stamp` 寫檔與資料庫寫入（`set_owner`、`set_verified`、`wrote_client_login`），絕不在持有 `store` 鎖時取得。
/// - `state`：單一鎖保護四個記憶體欄位，讓 `is_verified_for` 與擁有者一次鎖定就一致，絕不跨檔案 I/O 或在取 `store` 鎖時持有。
///
/// 嚴格鎖順序：`write -> store -> state`（`forget` 與 `restore_checked` 已持有 `store` 鎖時只能碰 `state`）。
struct LoginOwner {
    write: Mutex<()>,
    state: Mutex<LoginOwnerState>,
}

impl LoginOwner {
    /// 啟動時從資料庫與 `login-owner.stamp` 載入；擁有者未知時把資料庫裡的 `LOGIN_VERIFIED` 一併清掉。
    fn load(store: &Store, data_dir: &Path) -> Result<Self, String> {
        let last_seen = store.meta(LAST_SEEN)?;
        let stamp = store.meta(OWNER_STAMP)?;
        let stamp_file = std::fs::read_to_string(data_dir.join(OWNER_STAMP_FILE)).ok().map(|s| s.trim().to_string());
        let owner_unknown = stamp != stamp_file;
        if owner_unknown {
            crate::log(
                "帳號資料不是上次記下客戶端登入狀態檔時的那一份（換回過備份，或變更遺失）：檔案是哪個帳號的先當成未知，切走前不拿它更新保存的登入",
            );
            // 擁有者信不得時，「已驗證」也跟著不信（它是同一份舊資料帶回來的）：連資料庫裡的一起清，免得下次啟動又讀回來
            if store.meta(LOGIN_VERIFIED)?.is_some() {
                store.set_meta(LOGIN_VERIFIED, None)?;
            }
        }
        // 已驗證的一定也是擁有者；兩個對不上（例如舊版只記了擁有者）就不信任
        let verified_login = if owner_unknown {
            None
        } else {
            store.meta(LOGIN_VERIFIED)?.filter(|v| last_seen.as_deref() == Some(v.as_str()))
        };
        let own_file = std::fs::read_to_string(data_dir.join(OWN_FILE_SEEN)).ok().and_then(|s| s.trim().parse().ok());
        Ok(Self {
            write: Mutex::new(()),
            state: Mutex::new(LoginOwnerState {
                last_seen,
                owner_unknown,
                owner_stamped: stamp.is_some(),
                verified_login,
                own_file,
                owner_stays: false,
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, LoginOwnerState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 磁碟上的登入狀態檔是不是確定從 `puuid` 保存的登入自動登入出來、之後沒換過人（見 `LoginOwnerState::verified_login`）。
    fn is_verified_for(&self, puuid: &str) -> bool {
        self.state().verified_login.as_deref() == Some(puuid)
    }

    /// 客戶端關掉之後，磁碟上修改時間是 `modified_at` 的登入狀態檔確定是誰的（見 `LoginOwnerState::own_file`）；確定不了回 None。
    fn owner_of_closed_file(&self, modified_at: Option<i64>) -> Option<String> {
        let state = self.state();
        state.verified_login.clone().filter(|_| modified_at.is_some() && state.own_file == modified_at)
    }

    /// 看過一次客戶端（狀態 `client`、登入狀態檔的修改時間 `modified_at`）：檔案變了的話，判斷是不是還是 `verified_login` 的。
    fn watched(&self, data_dir: &Path, client: &ClientState, modified_at: Option<i64>) {
        let _write = self.write.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self.state();
        let Some(owner) = state.verified_login.as_deref() else {
            state.owner_stays = false;
            return;
        };
        let same_file = modified_at.is_some() && state.own_file == modified_at;
        let still_owner = match client {
            ClientState::SignedIn(id) => id.puuid == owner,
            ClientState::Background | ClientState::NotRunning => state.owner_stays,
            ClientState::Starting | ClientState::NeedsLogin | ClientState::Unknown(_) => false,
        };
        // 關掉之後第一次看到時收下它結束前寫的那份；之後客戶端不會再寫，檔案又變就是別的程式放的
        state.owner_stays = still_owner && !matches!(client, ClientState::NotRunning);
        if same_file || !still_owner || modified_at.is_none() {
            return;
        }
        state.own_file = modified_at;
        drop(state);
        // 寫不成只是下次啟動不信這份檔
        let text = modified_at.map(|m| m.to_string()).unwrap_or_default();
        if let Err(e) = std::fs::write(data_dir.join(OWN_FILE_SEEN), text) {
            crate::log(&format!("記不住登入狀態檔的修改時間：{e}"));
        }
    }

    /// 還原的副本（尚未換上）清掉 `LOGIN_VERIFIED`，避免還原後拿不確定的檔覆蓋可用的登入。
    fn clear_verified_in(store: &Store) -> Result<(), String> {
        store.set_meta(LOGIN_VERIFIED, None)
    }

    /// 還原換上之後清掉記憶體裡的 `verified_login`：`_store` 作為型別層級的見證，保證呼叫端已持有 `store` 鎖且已清掉資料庫裡的 `LOGIN_VERIFIED`。
    /// 絕不拿 `write` 鎖，維持 `write -> store -> state` 鎖順序。
    fn clear_verified_after_restore(&self, _store: &Store) {
        self.state().verified_login = None;
    }

    /// 改「已驗證」旗標（記憶體與 meta，有變才寫資料庫）。呼叫時不能持有 `store` 鎖。
    fn set_verified(&self, store: &Mutex<Store>, puuid: Option<&str>) {
        let _write = self.write.lock().unwrap_or_else(|p| p.into_inner());
        if self.state().verified_login.as_deref() == puuid {
            return;
        }
        self.write_verified(store, puuid);
    }

    fn write_verified(&self, store: &Mutex<Store>, puuid: Option<&str>) {
        let store = store.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = store.set_meta(LOGIN_VERIFIED, puuid) {
            crate::log(&format!("記不住登入狀態檔是否已驗證：{e}"));
        }
        self.state().verified_login = puuid.map(str::to_string);
    }

    /// 更新登入狀態檔的擁有者，並視需要於同一個 `store.atomic` 內清除 `LOGIN_VERIFIED`。呼叫時不能持有 `store` 鎖。
    /// `keep_verified_if_same = false`（`wrote_client_login`）時就算擁有者沒變也會清掉 `verified_login`。
    fn set_owner(&self, store: &Mutex<Store>, data_dir: &Path, puuid: Option<&str>, keep_verified_if_same: bool) {
        let _write = self.write.lock().unwrap_or_else(|p| p.into_inner());
        let (need_owner, clear_verified) = {
            let state = self.state();
            let need_owner = state.last_seen.as_deref() != puuid || !state.owner_stamped || state.owner_unknown;
            let keep_verified =
                keep_verified_if_same && puuid.is_some_and(|p| state.verified_login.as_deref() == Some(p));
            let clear_verified = state.verified_login.is_some() && !keep_verified;
            (need_owner, clear_verified)
        };
        if !need_owner && !clear_verified {
            return;
        }
        if !need_owner {
            self.write_verified(store, None);
            return;
        }
        // 每次都換一個新標記：之前的備份帶著舊標記，換回來就對不上。檔案先寫；兩邊只寫成一邊時下次啟動對不上，當成未知（安全的那一邊）
        let stamp = random_hex(16);
        let file = std::fs::write(data_dir.join(OWNER_STAMP_FILE), &stamp).map_err(|e| e.to_string());
        let store = store.lock().unwrap_or_else(|p| p.into_inner());
        let db = store.atomic(|s| {
            if clear_verified {
                s.set_meta(LOGIN_VERIFIED, None)?;
            }
            s.set_meta(LAST_SEEN, puuid)?;
            s.set_meta(OWNER_STAMP, Some(&stamp))
        });
        if let Err(e) = file.and(db) {
            crate::log(&format!("記不住客戶端登入狀態檔是哪個帳號的：{e}"));
        }
        let mut state = self.state();
        if clear_verified {
            state.verified_login = None;
        }
        state.last_seen = puuid.map(str::to_string);
        // 寫不成也算試過：下次擁有者換人時再試，不在每次看到客戶端時重寫（監看每 5 秒一次）
        state.owner_stamped = true;
        // 這次是親眼看到（或自己寫的）：記憶體裡的是對的
        state.owner_unknown = false;
    }
}

pub struct App {
    pub(crate) store: Mutex<Store>,
    pub(crate) keys: Keys,
    backups: Backups,
    pub(crate) riot: Arc<dyn RiotPlatform>,
    os: Arc<dyn OsPlatform>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) timing: Timing,
    unlock: Mutex<UnlockState>,
    pub(crate) job: Mutex<Option<(Job, Arc<JobControl>)>>,
    /// 最近一次看到的已登入 puuid（由切帳結果與背景監看更新）
    pub(crate) current_puuid: Mutex<Option<String>>,
    login_owner: LoginOwner,
    pub(crate) last_phase: Mutex<Option<String>>,
    /// 背景監看上次看到的客戶端狀態與目前帳號（`watch_client` 用來判斷要不要通知分頁；一開始是空的，第一次一定通知）
    client_seen: Mutex<String>,
    /// 背景監看最近一次看到的：LoL 客戶端開著（phase 讀不到也算）、遊戲本體在跑。給畫面停用「開啟 LoL」與切換用，
    /// 擋不擋以切帳當下重新讀到的為準
    pub(crate) last_league: Mutex<LeagueSeen>,
    /// 登入後跟「我的遊戲設定」的比對與提醒（見 `game_settings::check_login`）
    settings_check: Mutex<crate::game_settings::LoginCheck>,
    /// 最近一次自動備份（每日備份與輪替）失敗的原因；成功一次就清掉。畫面頂端會提醒
    backup_error: Mutex<Option<String>>,
    /// `status` 的「憑證毀損」兩欄（`damaged_secrets`、`damaged_logins`）。要把每一份密文解密一次才算得出來，
    /// 每個分頁每收到一則 Status 通知就打一次 `/api/status`，所以算一次記下來：啟動時先算好，
    /// 之後所有寫入都會經過的 `changed`、`changed_after_snapshot`、`destroyed` 把它清掉，下次 `status` 再算。
    /// 別的程式直接改了資料庫檔（data_version 變了）也重算。拿著 store 鎖讀寫，跟寫入不會交錯
    damaged: Mutex<Option<Damaged>>,
    /// 資料夾本身（`remote.json` 等設定檔在這裡）
    data_dir: PathBuf,
    /// 牌位與帳號狀態同步的讀取先後（重疊時舊的不蓋掉新的，見 `rank::ReadOrder`）
    pub(crate) league_reads: crate::rank::ReadOrder,
    /// 正在更新其他帳號的牌位（見 `rank::request_sync_others`）
    pub(crate) syncing_others: std::sync::atomic::AtomicBool,
    events: broadcast::Sender<Event>,
    launcher_secret: String,
    /// 手機代理與主埠之間的密鑰，只存在這個行程裡
    serve_secret: String,
    bootstrap_codes: Mutex<HashMap<String, i64>>,
    /// 已核對過的分頁授權（token 雜湊），免得每個請求都查資料庫
    tokens: Mutex<HashMap<String, i64>>,
    /// 手機的配對碼與通行金鑰 challenge（只在記憶體，見 `phone`）
    pub(crate) phone: crate::phone::PhoneState,
}

pub(crate) fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).expect("OS random source unavailable");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// 從備份還原資料庫的步驟（啟動時資料庫不見、或金鑰解不開時都附上）
const RESTORE_STEPS: &str = "要從備份還原：確認助手沒在跑，把資料夾裡的 accounts.db、accounts.db-wal、accounts.db-shm（還在的話）移到別處，\
     再把 backups 資料夾裡最新的 daily-日期.db 複製到上一層、改名成 accounts.db，然後重新開啟；\
     這份打不開或還是一樣，就換前一份（較早的 daily-日期.db 或 snap-*.db）再試。金鑰圈 keyring.dpapi 留著不要動。";
/// 確定要從頭開始時要移走的東西。port.txt 留著：改過埠的話，移走它會回到預設埠，多半又撞上當初被占用的那個
const START_OVER: &str = "確定要從頭開始的話，把 accounts.db（連同 -wal、-shm）、keyring.dpapi 和 backups 資料夾移到別處再重新開啟；\
     port.txt 留著不要動（改過埠的話，移走它會回到預設埠）。密碼與快速登入要重新設定。";

/// 資料夾之前用過、資料庫卻不見了（見 `App::new`）
fn lost_database(evidence: &str) -> String {
    format!(
        "找不到帳號資料：accounts.db 不見了、是空的，或還沒寫進去的變更遺失了；但這個資料夾之前用過（{evidence}）。\
         為了不把它當成全新安裝、之後用空的資料蓋掉備份，助手沒有啟動。{RESTORE_STEPS}{START_OVER}"
    )
}

/// 開資料庫時的錯誤（開檔、升級、讀帳號表）：資料夾之前用過時，跟資料庫不見一樣附上從備份還原的步驟。
/// 較新版本建的資料庫例外：要更新助手，不是還原（還原的話會丟掉新版做的變更）
fn broken_database(e: OpenError, used_before: Option<&str>) -> String {
    match e {
        OpenError::NoData => lost_database(used_before.unwrap_or_default()),
        OpenError::Newer(m) => m,
        OpenError::Broken(e) => format!(
            "帳號資料庫 accounts.db 打不開或壞了（{e}）。為了不用壞掉或不完整的資料蓋掉備份，助手沒有啟動，backups 資料夾沒有動。{RESTORE_STEPS}{START_OVER}"
        ),
    }
}

/// 金鑰圈的檢查沒過（見 `check_ring`）
enum RingError {
    /// 讀資料庫出錯：照開資料庫的錯誤處理（附上從備份還原的步驟）
    Database(String),
    /// 金鑰圈不見、不是這個資料庫的、寫不進去：訊息已經說明怎麼救
    Refused(String),
}

/// 金鑰圈要是這個資料庫的。資料庫裡有用金鑰圈加密的密文時才會拒絕啟動：
/// - 金鑰圈不見：不建新的，以免舊密文永遠解不開、新存的又跟它們混在一起。
/// - 金鑰圈的編號跟資料庫記的不同：別次安裝或別台電腦的金鑰圈。照常啟動的話，所有憑證都會被當成已銷毀清掉。
/// - 資料庫沒記編號（被改過、升級中途當機）：有任何一份密文解得開才確定是這個金鑰圈，全部解不開就拒絕。
///
/// 資料庫裡沒有這種密文時照常啟動：金鑰圈不見就建新的，編號改成目前這個。
fn check_ring(store: &Store, keys: &Keys) -> Result<(), RingError> {
    let keyed = store.has_keyed_secrets().map_err(RingError::Database)?;
    let recorded = store.meta(KEYRING_ID).map_err(RingError::Database)?;
    let present = keys.ring_id();
    let unproven = keyed && present.is_some() && recorded.is_none() && {
        let rows = store.list().map_err(RingError::Database)?;
        !rows
            .iter()
            .flat_map(|a| [a.password_enc.as_ref(), a.session.as_ref().map(|s| &s.blob_enc)])
            .flatten()
            .any(|s| s.key.is_some() && keys.open(s).is_ok())
    };
    if keyed && present.is_none() {
        return Err(RingError::Refused(format!(
            "找不到金鑰圈 keyring.dpapi，但資料庫裡有加密的密碼或登入狀態。沒有建新的金鑰圈，以免這些資料永遠解不開。\
             可以這樣處理：一、keyring.dpapi 被移走或改名了：確認助手沒在跑，把它放回資料夾再重新開啟。\
             二、{START_OVER}"
        )));
    }
    if keyed && ((recorded.is_some() && present != recorded) || unproven) {
        return Err(RingError::Refused(format!(
            "資料夾裡的金鑰圈 keyring.dpapi 不是這個資料庫的（可能是別次安裝或別台電腦的）。助手沒有啟動，\
             以免這個資料庫裡的密碼與快速登入被當成已銷毀清掉。可以這樣處理：\
             一、有原本的 keyring.dpapi：確認助手沒在跑，用它取代資料夾裡的那份，再重新開啟。\
             二、資料庫是從別的地方換來的：換回原本的 accounts.db。{RESTORE_STEPS}\
             三、{START_OVER}"
        )));
    }
    let id = keys.ensure_ring().map_err(RingError::Refused)?;
    if recorded.as_deref() != Some(id.as_str()) {
        if recorded.is_some() {
            crate::log("金鑰圈的編號改成目前的（資料庫裡沒有用金鑰圈加密的密文）");
        }
        store.set_meta(KEYRING_ID, Some(&id)).map_err(RingError::Database)?;
    }
    Ok(())
}

/// 一份憑證的狀態（見 `Unreadable`）
fn state_of(keys: &Keys, s: Option<&Sealed>) -> Option<Unopened> {
    s.and_then(|s| keys.open(s).err())
}

/// 帳號裡解不開的密文：金鑰已經刪掉的（`Destroyed`，被銷毀了，當作沒有）與金鑰在卻解不開的（`Damaged`，資料損毀）。
/// 啟動、狀態與還原都用同一套判斷（見 `App::settle`、`App::prepare_restore`）。
struct Unreadable {
    /// 有解不開的帳號：（紀錄、密碼的狀態、登入狀態的狀態）
    rows: Vec<(AccountRow, Option<Unopened>, Option<Unopened>)>,
}

impl Unreadable {
    fn of(keys: &Keys, rows: Vec<AccountRow>) -> Unreadable {
        let mut out = Vec::new();
        for a in rows {
            let pw = state_of(keys, a.password_enc.as_ref());
            let session = state_of(keys, a.session.as_ref().map(|s| &s.blob_enc));
            if pw.is_some() || session.is_some() {
                out.push((a, pw, session));
            }
        }
        Unreadable { rows: out }
    }

    /// 資料損毀的那幾筆
    fn damaged(&self) -> impl Iterator<Item = &(AccountRow, Option<Unopened>, Option<Unopened>)> {
        let bad = Some(Unopened::Damaged);
        self.rows.iter().filter(move |(_, pw, session)| *pw == bad || *session == bad)
    }

    fn count(&self) -> usize {
        let bad = Some(Unopened::Damaged);
        self.rows.iter().map(|(_, pw, session)| usize::from(*pw == bad) + usize::from(*session == bad)).sum()
    }

    fn nicknames(&self) -> Vec<String> {
        self.damaged().map(|(a, _, _)| a.nickname.clone()).collect()
    }
}

/// `status` 的「憑證毀損」兩欄算好的結果（見 `App::damaged`）。只留暱稱與 id，不留密文
struct Damaged {
    /// 算的時候資料庫的 data_version（讀不到是 None，下次照樣重算）
    version: Option<i64>,
    secrets: Vec<String>,
    logins: Vec<String>,
}

impl Damaged {
    fn of(version: Option<i64>, u: &Unreadable) -> Damaged {
        Damaged {
            version,
            secrets: u.nicknames(),
            logins: u
                .rows
                .iter()
                .filter(|(_, _, s)| *s == Some(Unopened::Damaged))
                .map(|(a, _, _)| a.id.clone())
                .collect(),
        }
    }
}

/// 每次啟動重產 launcher.secret（捷徑拿它換一次性開啟碼）。舊檔被設成唯讀（同步軟體、使用者改了屬性）不擋啟動；
/// 先寫暫存檔再換上，捷徑不會讀到寫一半的內容。
fn write_launcher_secret(path: &Path, secret: &str) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("寫不了 launcher.secret：{e}");
    if let Ok(m) = std::fs::symlink_metadata(path) {
        if m.is_dir() {
            return Err(format!("{} 是一個資料夾，不是檔案：請把它改名或移走再啟動", path.display()));
        }
        let mut p = m.permissions();
        if p.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            std::fs::set_permissions(path, p).map_err(fail)?;
        }
    }
    let tmp = path.with_extension("secret.tmp");
    std::fs::write(&tmp, secret).map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        fail(e)
    })
}

fn clean(s: Option<&str>) -> Option<String> {
    s.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// 新增與編輯的欄位名稱（錯誤訊息用）
fn field_label(key: &str) -> &str {
    match key {
        "nickname" => "暱稱",
        "riot_id" => "Riot ID",
        "region" => "區服",
        "login_name" => "登入帳號",
        "password" => "密碼",
        "opgg_url" => "自訂戰績連結",
        "group_id" => "群組",
        "notes" => "備註",
        "pinned" => "置頂",
        "custom_fields" => "自訂欄位",
        other => other,
    }
}

// 新增與編輯送來的欄位：型別不對一律 400、指出是哪個欄位；null（或沒給）是「沒有／清空」

fn text_of<'a>(key: &str, v: Option<&'a Value>) -> AppResult<Option<&'a str>> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => err(ErrorKind::BadRequest, format!("{}要是文字", field_label(key))),
    }
}

fn bool_of(key: &str, v: Option<&Value>) -> AppResult<Option<bool>> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => err(ErrorKind::BadRequest, format!("{}要是 true 或 false", field_label(key))),
    }
}

/// 連結會直接當成管理頁的 href，只收 http(s)，擋掉 `javascript:` 之類的網址。
/// 也要有主機名稱（`https://` 這種打到一半的不收）：跟管理頁的 `type=url` 欄位同一套標準，新增時收下、編輯時卻存不了。
fn web_url(s: Option<String>) -> AppResult<Option<String>> {
    let web = |u: &str| {
        let lower = u.to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://")) else {
            return false;
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = authority.rsplit('@').next().unwrap_or("");
        let host = match host.rsplit_once(':') {
            Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
            _ => host,
        };
        // userinfo（user:pass@host）會讓畫面上的字跟實際連到的主機不一致
        !host.is_empty()
            && !authority.contains('@')
            && !u.chars().any(char::is_whitespace)
            && !host.chars().any(|c| c.is_control() || c == '\\')
    };
    match s {
        Some(u) if !web(&u) => err(ErrorKind::BadRequest, "連結要是完整的網址，以 https:// 或 http:// 開頭"),
        s => Ok(s),
    }
}

/// 本機時區的日期（daily 備份的檔名）
fn local_day(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ms)
        .single()
        .map_or_else(|| "unknown".to_string(), |t| t.format("%Y-%m-%d").to_string())
}

fn sort_default(rows: &mut [AccountView]) {
    // 置頂優先，其餘按最近活動（用過的看最近使用，沒用過的看建立時間），新的在前：
    // 剛新增的跟前端新增後的位置一致排在最上面，不會重新整理就掉到最後
    let recent = |a: &AccountView| a.last_used_at.unwrap_or(a.created_at);
    rows.sort_by(|a, b| {
        b.pinned.cmp(&a.pinned).then_with(|| recent(b).cmp(&recent(a))).then_with(|| b.created_at.cmp(&a.created_at))
    });
}

/// 把 `{欄位 id: 值}` 併進帳號的自訂欄位：只動列出來的欄位（就地編輯一次改一欄，不會蓋掉別的分頁剛改的另一欄），
/// 空字串或 null 清掉那一欄。欄位要存在：別的分頁剛刪掉的欄位回 `Stale`，畫面重新載入。
fn merge_custom_fields(
    target: &mut std::collections::BTreeMap<i64, String>,
    value: &Value,
    defs: &[model::FieldDef],
) -> AppResult<()> {
    let Some(fields) = value.as_object() else {
        return err(ErrorKind::BadRequest, "自訂欄位要是欄位與內容的對照");
    };
    for (key, value) in fields {
        let Some(id) = key.parse::<i64>().ok().filter(|id| defs.iter().any(|f| f.id == *id)) else {
            return err(ErrorKind::Stale, "這個自訂欄位已經被刪除了，已重新載入");
        };
        match value {
            Value::Null => {
                target.remove(&id);
            }
            Value::String(s) if s.chars().count() > model::MAX_FIELD_VALUE => {
                return err(ErrorKind::BadRequest, format!("自訂欄位的內容最多 {} 字", model::MAX_FIELD_VALUE));
            }
            Value::String(s) if s.is_empty() => {
                target.remove(&id);
            }
            Value::String(s) => {
                target.insert(id, s.clone());
            }
            _ => return err(ErrorKind::BadRequest, "自訂欄位的內容要是文字"),
        }
    }
    Ok(())
}

pub fn view(a: &AccountRow) -> AccountView {
    AccountView {
        id: a.id.clone(),
        nickname: a.nickname.clone(),
        nickname_auto: a.nickname_auto,
        lock_reason: a.lock_reason.clone(),
        custom_fields: a.custom_fields.clone(),
        riot_id: a.riot_id.clone(),
        region: a.region.clone(),
        login_name: a.login_name.clone(),
        has_password: a.password_enc.is_some(),
        group_id: a.group_id,
        lifecycle: a.lifecycle,
        pinned: a.pinned,
        notes: a.notes.clone(),
        opgg_url: a.opgg_url.clone(),
        // 舊版存下的不完整連結不當成自訂連結（編輯資料裡會提醒修正）
        match_history: crate::match_history::links(
            a.riot_id.as_deref(),
            a.region.as_deref(),
            a.opgg_url.as_deref().filter(|u| web_url(Some(u.to_string())).is_ok()),
        ),
        goal_solo_met: a.goal_solo.as_ref().and_then(|g| model::goal_met(g, &a.rank_solo)),
        goal_flex_met: a.goal_flex.as_ref().and_then(|g| model::goal_met(g, &a.rank_flex)),
        goal_solo_left: a.goal_solo.as_ref().and_then(|g| model::goal_left(g, &a.rank_solo)),
        goal_flex_left: a.goal_flex.as_ref().and_then(|g| model::goal_left(g, &a.rank_flex)),
        goal_solo: a.goal_solo.clone(),
        goal_flex: a.goal_flex.clone(),
        rank_solo: a.rank_solo.clone(),
        rank_flex: a.rank_flex.clone(),
        status: a.status.clone(),
        session: a.session.as_ref().map(|s| s.status),
        session_verified_at: a.session.as_ref().and_then(|s| s.last_verified_at),
        last_used_at: a.last_used_at,
        created_at: a.created_at,
        updated_at: a.updated_at,
    }
}

/// 背景監看看到的 LoL 狀態（見 `App::last_league`）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeagueSeen {
    pub open: bool,
    pub game_running: bool,
}

enum LinkTarget<'a> {
    Existing(&'a str),
    FromRiot { riot_id: Option<&'a str>, login_name: Option<&'a str>, group_id: i64 },
}

#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub unlocked: bool,
    pub idle_lock_minutes: u64,
    /// not_running / starting / background（視窗都關了、只剩背景服務且讀不到登入者，S33）/ needs_login / signed_in / unknown
    pub client: &'static str,
    pub current_account_id: Option<String>,
    pub current_riot_id: Option<String>,
    pub current_login_name: Option<String>,
    pub league_phase: Option<String>,
    /// LoL 客戶端開著（phase 讀不到也算，例如剛啟動）。目前登入的那筆這時不給按「開啟 LoL」
    pub league_open: bool,
    /// 遊戲本體在跑。對局還沒結束、遊戲本體已經關掉（`league_phase` 是對局中但這個是 false）時，警告後可以照樣切換
    pub game_running: bool,
    /// 現在不能切換帳號（要關客戶端）的原因，例如「選角中，現在不能切換帳號」；可以切或確認後可以切是 null（見 `platform::switch_lock`）。
    /// 畫面照它停用切換、設定快速登入、連結目前登入，不自己判斷 phase
    pub switch_lock: Option<String>,
    /// 遊戲本體已關、對局還沒結束：切換前要先警告，使用者確認後才切（見 `platform::unfinished_game`）
    pub unfinished_game: bool,
    /// 「我的遊戲設定」現在不能套用或還原的原因；可以是 null（見 `game_settings::write_lock`）
    pub game_settings_lock: Option<String>,
    /// 每列戰績圖示用哪個網站（設定裡選的；沒選過是 null，畫面用預設的）
    pub match_history_site: Option<String>,
    /// 可以選的戰績網站（第一個是預設）
    pub match_history_sites: Vec<crate::match_history::SiteInfo>,
    pub job: Option<Job>,
    /// 最近一次自動備份失敗的原因（成功後是 null）
    pub backup_error: Option<String>,
    /// 密碼或登入狀態解不開（資料損毀）的帳號暱稱：要重新設定，或還原較早的備份
    pub damaged_secrets: Vec<String>,
    /// 保存的登入狀態解不開的帳號 id（畫面用：目前登入的這筆壞了時，LoL 開著也給按「更新快速登入」）
    pub damaged_logins: Vec<String>,
    /// 存著的「我的遊戲設定」摘要（沒存過是 null），見 `game_settings`
    pub game_settings: Option<crate::game_settings::Summary>,
    /// 有套用前設定備份的帳號（id → 備份時間），見 `game_settings::restore`
    pub game_settings_backups: std::collections::HashMap<String, i64>,
    /// 目前登入的帳號跟「我的遊戲設定」不一樣、使用者還沒處理；沒有是 null
    pub game_settings_reminder: Option<crate::game_settings::Reminder>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ImportRow {
    pub line: usize,
    pub nickname: String,
    pub login_name: Option<String>,
    pub has_password: bool,
    pub riot_id: Option<String>,
    pub region: Option<String>,
    pub notes: String,
    /// 這行實際有幾欄（超過 6 欄時多出來的併進備註；引號沒收尾時是那一格的欄號）
    pub columns: usize,
    /// new / duplicate / error / header（第一行是標題列，不匯入）
    pub status: &'static str,
    pub message: Option<String>,
    #[serde(skip)]
    password: Option<String>,
    #[serde(skip)]
    nickname_auto: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct RestorePreview {
    pub name: String,
    pub in_backup: usize,
    pub current: usize,
    pub added: usize,
    pub removed: usize,
    pub changed: usize,
    /// 備份裡密碼或登入狀態壞掉、解不開的帳號暱稱：還原後當作沒有密碼／快速登入
    pub damaged: Vec<String>,
    pub details: Vec<RestoreDifference>,
    pub group_changes: Vec<RestoreDifference>,
    /// 共用自訂欄位本身的差異（新增、改名、刪除）；沒有帳號填過的欄位只有這裡看得到
    pub field_changes: Vec<RestoreDifference>,
    pub token: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RestoreDifference {
    pub name: String,
    pub action: &'static str,
    pub fields: Vec<RestoreFieldDifference>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RestoreFieldDifference {
    pub field: String,
    pub before: Value,
    pub after: Value,
}

/// 準備好、還沒換上的還原（見 `App::prepare_restore`）
struct PreparedRestore {
    staged: store::StagedRestore,
    /// 密文解不開、當作沒有的帳號暱稱
    damaged: Vec<String>,
}

/// `settle` 做了什麼
struct Settled {
    /// 金鑰已經刪掉、清掉的密文份數
    cleared: usize,
    /// 解不開（資料損毀）的帳號暱稱
    damaged: Vec<String>,
}

/// 把資料庫裡的憑證整理成能用的樣子（啟動、還原時）：
/// - 金鑰已經刪掉的（被銷毀了）：清掉，當作沒有。
/// - 解不開的（資料損毀）：`clear_damaged`（還原）時清掉，否則留著（啟動時列在畫面頂端，提醒使用者重新設定）。
/// - `hold` 時把每一筆拿著的金鑰記進金鑰圈（`vault::Ring::hold`）：還原、換回舊的資料庫之後，同一份密文可能回到別筆名下。
///   預覽（`hold = false`）不寫金鑰圈。
///
/// 呼叫端包在 `Store::atomic` 裡（或是還沒換上的還原副本）。
fn settle(store: &Store, keys: &Keys, hold: bool, clear_damaged: bool) -> Result<Settled, String> {
    let mut out = Settled { cleared: 0, damaged: Vec::new() };
    let mut changed: Vec<AccountRow> = Vec::new();
    for mut a in store.list()? {
        let (mut touched, mut bad) = (false, false);
        if let Some(s) = &a.password_enc {
            match keys.open(s) {
                Err(Unopened::Destroyed) => {
                    a.password_enc = None;
                    out.cleared += 1;
                    touched = true;
                }
                Err(Unopened::Damaged) => {
                    bad = true;
                    if clear_damaged {
                        a.password_enc = None;
                        touched = true;
                    }
                }
                Ok(_) => {}
            }
        }
        if let Some(s) = a.session.as_ref().map(|x| &x.blob_enc) {
            match keys.open(s) {
                Err(Unopened::Destroyed) => {
                    a.session = None;
                    out.cleared += 1;
                    touched = true;
                }
                Err(Unopened::Damaged) => {
                    bad = true;
                    if clear_damaged {
                        a.session = None;
                        touched = true;
                    }
                }
                Ok(_) => {}
            }
        }
        if bad {
            out.damaged.push(a.nickname.clone());
        }
        if touched {
            changed.push(a);
        }
    }
    for a in &changed {
        store.save(a)?;
    }
    if hold {
        let held: Vec<(String, String)> = store
            .list()?
            .into_iter()
            .flat_map(|a| {
                [a.password_enc.and_then(|s| s.key), a.session.and_then(|s| s.blob_enc.key)]
                    .into_iter()
                    .flatten()
                    .map(move |k| (k, a.id.clone()))
            })
            .collect();
        keys.update(|ring| ring.hold(&held))?;
    }
    Ok(out)
}

impl App {
    pub fn new(deps: Deps) -> Result<Arc<App>, String> {
        std::fs::create_dir_all(&deps.data_dir).map_err(|e| format!("建不了資料夾：{e}"))?;
        let backups = Backups::new(deps.data_dir.join("backups"))?;
        let keys = Keys::load(&deps.data_dir, deps.keystore.clone()).map_err(|e| {
            format!(
                "{e}。助手沒有啟動。可以這樣處理：一、有原本的 keyring.dpapi：確認助手沒在跑，用它取代資料夾裡的那份，再重新開啟。二、{START_OVER}"
            )
        })?;
        // 資料夾之前用過（有金鑰檔，或有讀得開的備份）卻沒有資料庫：原本的檔不見了（防毒隔離、斷電、只搬了一半）。
        // 不當成全新安裝：空的資料庫一寫入，今天的備份就被蓋掉
        let used_before = if keys.ring_id().is_some() {
            Some("有金鑰圈 keyring.dpapi")
        } else if backups.list()?.iter().any(|b| backups.path_of(&b.name).and_then(|p| store::read_backup(&p)).is_ok())
        {
            Some("backups 裡有讀得開的備份")
        } else {
            None
        };
        let db_path = deps.data_dir.join("accounts.db");
        let store = Store::open_with(&db_path, used_before.is_none()).map_err(|e| broken_database(e, used_before))?;
        // 當機留下的暫存副本（備份與金鑰圈寫到一半的）
        backups.clean_leftovers();
        keys.clean_leftovers();
        deps.riot.clean_session_leftovers();
        check_ring(&store, &keys).map_err(|e| match e {
            RingError::Database(e) => broken_database(OpenError::Broken(e), used_before),
            RingError::Refused(m) => m,
        })?;
        // 金鑰已經刪掉（銷毀時中途當機、照拒絕啟動訊息換回了舊的備份）的密文清掉，當作沒有
        let settled = store
            .atomic(|s| settle(s, &keys, true, false))
            .map_err(|e| broken_database(OpenError::Broken(e), used_before))?;
        if settled.cleared > 0 {
            crate::log(&format!("啟動時清掉 {} 份金鑰已經銷毀的密碼或登入狀態", settled.cleared));
        }
        // 金鑰在、卻有幾份解不開：資料損毀。照常啟動，記進日誌，畫面頂端也會列出是哪幾筆（`Status::damaged_secrets`）
        let damaged =
            Unreadable::of(&keys, store.list().map_err(|e| broken_database(OpenError::Broken(e), used_before))?);
        if damaged.count() > 0 {
            crate::log(&format!(
                "有 {} 份密碼或登入狀態解不開（資料損毀），共 {} 筆帳號",
                damaged.count(),
                damaged.damaged().count()
            ));
        }
        let login_owner = LoginOwner::load(&store, &deps.data_dir)?;
        // 最後才比：上面啟動時改到資料庫的（升級、清掉金鑰已銷毀的密文）都算進去，有改就不一樣、照舊另存
        backups.adopt_if_unchanged(&store, &local_day(deps.clock.now_ms()));
        // 啟動時算好的「憑證毀損」直接給 `status` 用（上面啟動時的寫入不碰暱稱與還解得開的密文）
        let damaged = Damaged::of(store.data_version().ok(), &damaged);
        let launcher_secret = random_hex(32);
        write_launcher_secret(&deps.data_dir.join("launcher.secret"), &launcher_secret)?;
        crate::phone::remove_legacy_serve_secret(&deps.data_dir);
        let serve_secret = random_hex(32);
        let (events, _) = broadcast::channel(256);
        Ok(Arc::new(App {
            store: Mutex::new(store),
            keys,
            backups,
            riot: deps.riot,
            os: deps.os,
            clock: deps.clock,
            timing: deps.timing,
            unlock: Mutex::new(UnlockState::default()),
            job: Mutex::new(None),
            current_puuid: Mutex::new(None),
            login_owner,
            last_phase: Mutex::new(None),
            client_seen: Mutex::new(String::new()),
            last_league: Mutex::new(LeagueSeen::default()),
            settings_check: Mutex::default(),
            backup_error: Mutex::new(None),
            damaged: Mutex::new(Some(damaged)),
            data_dir: deps.data_dir.clone(),
            league_reads: crate::rank::ReadOrder::default(),
            syncing_others: std::sync::atomic::AtomicBool::new(false),
            events,
            launcher_secret,
            serve_secret,
            bootstrap_codes: Mutex::new(HashMap::new()),
            tokens: Mutex::new(HashMap::new()),
            phone: crate::phone::PhoneState::default(),
        }))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub(crate) fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    /// 通知分頁重新讀取狀態（例如背景發現客戶端換了帳號）
    pub fn emit_status(&self) {
        self.emit(Event::Status);
    }

    /// 拿著它的時候不拿 store 或工作的鎖
    pub(crate) fn settings_check(&self) -> MutexGuard<'_, crate::game_settings::LoginCheck> {
        self.settings_check.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn now(&self) -> i64 {
        self.clock.now_ms()
    }

    fn today(&self) -> String {
        local_day(self.now())
    }

    /// 每次成功的寫入後更新今天的備份並通知分頁。備份失敗不讓寫入失敗，但記在日誌、顯示在畫面頂端。
    /// 先把 WAL 併回主檔並截斷（見 `Store::checkpoint`）：WAL 裡只留最後一次寫入之後的東西，當機後 WAL 壞掉或不見，
    /// 頂多少掉最後一次寫入，不會回捲到很久以前（WAL 一直留著舊頁框時，壞掉後 SQLite 只認得前段較舊的那些）。
    /// 成本：每次寫入多一次併回與兩次 fsync，比接著整份寫一次的每日備份小得多。
    pub(crate) fn changed(&self, store: &Store, ids: Vec<String>) {
        self.forget_damaged();
        if let Err(e) = store.checkpoint() {
            crate::log(&format!("WAL 併回主檔失敗：{e}"));
        }
        self.backup_result(self.backups.after_change(store, &self.today(), self.now()));
        self.emit(Event::Accounts { ids });
    }

    /// 建了快照的變更（匯入、還原）：輪替舊快照的結果跟每日備份一起記，任一個失敗都顯示在畫面頂端。
    fn changed_after_snapshot(&self, store: &Store, ids: Vec<String>, pruned: Result<(), String>) {
        self.forget_damaged();
        if let Err(e) = store.checkpoint() {
            crate::log(&format!("WAL 併回主檔失敗：{e}"));
        }
        let daily = self.backups.after_change(store, &self.today(), self.now());
        let result = match (pruned, daily) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(e), Ok(())) | (Ok(()), Err(e)) => Err(e),
            (Err(a), Err(b)) => Err(format!("{a}；{b}")),
        };
        self.backup_result(result);
        self.emit(Event::Accounts { ids });
    }

    /// 寫入之後清掉算好的「憑證毀損」（見 `damaged`）。呼叫端拿著 store 鎖
    fn forget_damaged(&self) {
        *self.damaged.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// `status` 的「憑證毀損」兩欄：算好的還能用（之後沒有寫入、資料庫檔沒被別的程式改過）就直接用，否則重算一次記下來。
    /// 拿著 store 鎖呼叫：讀帳號、解密、記下來之間不會夾進寫入。讀不到帳號時不記，下次再算
    fn damaged(&self, store: &Store) -> (Vec<String>, Vec<String>) {
        let version = store.data_version().ok();
        let mut cache = self.damaged.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(d) = cache.as_ref().filter(|d| d.version.is_some() && d.version == version) {
            return (d.secrets.clone(), d.logins.clone());
        }
        let Ok(rows) = store.list() else { return (Vec::new(), Vec::new()) };
        let d = Damaged::of(version, &Unreadable::of(&self.keys, rows));
        let out = (d.secrets.clone(), d.logins.clone());
        *cache = Some(d);
        out
    }

    fn backup_result(&self, result: Result<(), String>) {
        let next = result.err();
        if let Some(e) = &next {
            crate::log(&format!("備份失敗：{e}"));
        }
        let mut current = self.backup_error.lock().unwrap_or_else(|p| p.into_inner());
        if *current != next {
            *current = next;
            drop(current);
            self.emit(Event::Status);
        }
    }

    /// 銷毀 `a`（銷毀前的樣子）的密碼及／或登入狀態：刪掉金鑰（見 `vault::Ring::forget_password`、`forget_login`），
    /// 所有備份裡的那份密文同時解不開。客戶端自己的登入狀態檔不碰（那是 Riot Client 的「保持登入」，不是助手保存的）。
    /// 不看資料庫當下有沒有密文：被還原舊備份弄不見、只剩在舊快照裡的那份，金鑰照樣刪（這筆拿過的金鑰，見 `vault::Owner`）。
    ///
    /// 在 `Store::atomic` 裡、把清掉的那筆存回去（或刪掉）之後呼叫：存回失敗時不會走到這裡，金鑰不刪。
    /// 金鑰圈先落盤、資料庫的交易後寫進去：中間當機只會留下「有密文沒金鑰」，下次啟動當作沒有（見 `settle`）
    fn forget(&self, store: &Store, a: &AccountRow, password: bool, session: bool) -> AppResult<()> {
        if !password && !session {
            return Ok(());
        }
        // 別筆現在用著的金鑰不靠「這筆拿過」刪：同一份密碼搬過、還原過，好幾筆都拿過同一把金鑰
        let others: Vec<AccountRow> = store.list()?.into_iter().filter(|o| o.id != a.id).collect();
        let used: HashSet<String> =
            others.iter().filter_map(|o| o.password_enc.as_ref().and_then(|p| p.key.clone())).collect();
        let held: HashSet<String> = others.iter().filter_map(|o| o.session.as_ref().map(|s| s.puuid.clone())).collect();
        self.keys.update(|ring| {
            if password {
                ring.forget_password(&a.id, a.password_enc.as_ref().and_then(|p| p.key.as_deref()), &used);
            }
            if session {
                ring.forget_login(&a.id, a.session.as_ref().map(|s| s.puuid.as_str()), &held);
            }
        })?;
        Ok(())
    }

    /// 銷毀憑證後（金鑰已刪、資料庫已寫進去）：跟一般的變更一樣更新今天的 daily；狀態列的「憑證毀損」可能跟著變
    fn destroyed(&self, store: &Store, ids: Vec<String>) {
        self.changed(store, ids);
        self.emit(Event::Status);
    }

    /// 讀客戶端的登入狀態檔，要存成 `puuid` 的登入時用（連結、切帳保存、切走前更新）。呼叫端讀檔前看到客戶端登入的是 `puuid`；
    /// 讀完再看一次，還是它，讀到的才是它的檔。中間使用者在客戶端登入了別的帳號，讀到的就是那個帳號的檔，
    /// 存成 `puuid` 的話快速登入會登入成別人（併發旅程 I9）。看到的狀態照常記下來（見 `observed_client`）。呼叫時不能持有 store 鎖。
    pub(crate) fn read_login_file_of(&self, puuid: &str) -> Result<LoginFile, String> {
        let blob = self.riot.read_session()?;
        let state = self.riot.client_state();
        self.observed_client(&state);
        Ok(match (state, blob) {
            (ClientState::SignedIn(id), _) if id.puuid != puuid => LoginFile::Changed,
            (ClientState::SignedIn(_), Some(b)) => LoginFile::Of(b),
            (ClientState::SignedIn(_), None) => LoginFile::Missing,
            _ => LoginFile::Unconfirmed,
        })
    }

    /// 客戶端回報已登入：記住目前身分，也記成登入狀態檔的擁有者（換人時才寫資料庫）。呼叫時不能持有 store 鎖。
    pub(crate) fn saw_signed_in(&self, puuid: &str) {
        *self.current_puuid.lock().unwrap_or_else(|p| p.into_inner()) = Some(puuid.to_string());
        self.login_owner.set_owner(&self.store, &self.data_dir, Some(puuid), true);
    }

    /// 助手把登入狀態檔寫進客戶端（`None` 是清掉）之後馬上呼叫，不等客戶端回報登入：
    /// 切帳寫入後卡在啟動、失敗或取消，磁碟上的檔案也已經是 `puuid` 的。呼叫時不能持有 store 鎖。
    pub(crate) fn wrote_client_login(&self, puuid: Option<&str>) {
        // 檔案換掉了：要等客戶端用它自動登入成功才再信任（`mark_login_verified`）
        self.login_owner.set_owner(&self.store, &self.data_dir, puuid, false);
    }

    /// 看到客戶端的狀態：登入就記成目前身分；停在登入畫面代表登出過，檔案不再是自動登入出來的那份。
    pub(crate) fn observed_client(&self, state: &ClientState) {
        match state {
            ClientState::SignedIn(id) => self.saw_signed_in(&id.puuid),
            ClientState::NeedsLogin => self.login_owner.set_verified(&self.store, None),
            _ => {}
        }
        self.login_owner.watched(&self.data_dir, state, self.riot.session_modified_at());
    }

    /// 助手剛寫入 `puuid` 保存的登入狀態檔，客戶端就自己登入成它（沒有等使用者輸入）。
    pub(crate) fn mark_login_verified(&self, puuid: &str) {
        self.login_owner.set_verified(&self.store, Some(puuid));
        let id = crate::platform::Identity { puuid: puuid.to_string(), riot_id: None, region: None, login_name: None };
        self.login_owner.watched(&self.data_dir, &ClientState::SignedIn(id), self.riot.session_modified_at());
    }

    /// 客戶端剛關掉：磁碟上的登入狀態檔確定是誰的（見 `LoginOwner::owner_of_closed_file`）。呼叫時不能持有 store 鎖
    pub(crate) fn owner_of_closed_login_file(&self) -> Option<String> {
        self.observed_client(&ClientState::NotRunning);
        self.login_owner.owner_of_closed_file(self.riot.session_modified_at())
    }

    /// 磁碟上的登入狀態檔是不是確定從 `puuid` 保存的登入自動登入出來、之後沒換過人（見 `LoginOwnerState::verified_login`）。
    pub(crate) fn login_file_verified_for(&self, puuid: &str) -> bool {
        self.login_owner.is_verified_for(puuid)
    }

    /// 資料夾（`remote.json` 等設定檔在這裡）
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 手機代理用的密鑰。每次啟動重新產生，只留在記憶體
    pub fn serve_secret(&self) -> &str {
        &self.serve_secret
    }

    pub fn serve_secret_matches(&self, given: &str) -> bool {
        crate::phone::serve_secret_matches(&self.serve_secret, given)
    }

    pub(crate) fn load(&self, store: &Store, id: &str) -> AppResult<AccountRow> {
        match store.get(id)? {
            Some(a) => Ok(a),
            None => err(ErrorKind::NotFound, "找不到這個帳號"),
        }
    }

    // ---- 解鎖 ----

    pub fn is_unlocked(&self) -> bool {
        self.unlock.lock().unwrap_or_else(|p| p.into_inner()).unlocked
    }

    pub(crate) fn require_unlocked(&self) -> AppResult<()> {
        if self.is_unlocked() { Ok(()) } else { err(ErrorKind::Locked, "需要先解鎖") }
    }

    /// 會跳出 Windows Hello 並阻塞到使用者回應。電腦停在鎖定畫面時拒絕：Hello 要等有人回到電腦前才跳得出來，
    /// 就算通過了，下一次 `tick` 也會鎖回，剛開始的切帳會停在客戶端已關閉之後。
    pub fn unlock(&self) -> AppResult<()> {
        if self.is_unlocked() {
            return Ok(());
        }
        let refuse_if_locked = || match self.os.session_locked() {
            Some(why) => {
                crate::log(&format!("沒有解鎖：電腦鎖定（{why}）"));
                err(ErrorKind::Forbidden, "電腦停在鎖定畫面，先解鎖電腦再試")
            }
            None => Ok(()),
        };
        refuse_if_locked()?;
        match self.os.verify_presence("確認是你本人，以使用帳號管理的敏感操作") {
            PresenceResult::Verified => {
                refuse_if_locked()?;
                self.unlock.lock().unwrap_or_else(|p| p.into_inner()).unlocked = true;
                self.emit(Event::Lock { unlocked: true });
                Ok(())
            }
            PresenceResult::Cancelled => err(ErrorKind::Forbidden, "已取消解鎖"),
            PresenceResult::Unavailable => {
                err(ErrorKind::Forbidden, "這台電腦沒有可用的 Windows Hello，請先在 Windows 設定 PIN")
            }
        }
    }

    pub fn lock(&self) {
        let mut u = self.unlock.lock().unwrap_or_else(|p| p.into_inner());
        if u.unlocked {
            u.unlocked = false;
            drop(u);
            self.emit(Event::Lock { unlocked: false });
        }
    }

    /// 背景維護：電腦鎖定、休眠或閒置太久就撤銷解鎖。
    pub fn tick(&self) {
        let resumed = self.os.resumed_from_sleep();
        if self.is_unlocked() {
            let reason = if resumed {
                Some("電腦睡眠或休眠過".to_string())
            } else if let Some(why) = self.os.session_locked() {
                Some(format!("電腦鎖定（{why}）"))
            } else {
                let minutes = idle_lock_minutes(&self.store());
                (minutes != 0 && self.os.idle_seconds() >= minutes * 60).then(|| format!("閒置 {minutes} 分鐘"))
            };
            if let Some(reason) = reason {
                crate::log(&format!("自動鎖回：{reason}"));
                self.lock();
            }
        }
        // 定期把 WAL 併回主檔並截斷（只寫小狀態、不經過 `changed` 的寫入也涵蓋到）：WAL 不見或壞掉時不至於回捲（見 `App::changed`）
        let _ = self.store().checkpoint();
    }

    // ---- 啟動授權（捷徑 → bootstrap 碼 → cookie） ----

    pub fn launcher_secret(&self) -> &str {
        &self.launcher_secret
    }

    pub fn issue_bootstrap_code(&self, secret: &str) -> AppResult<String> {
        if secret != self.launcher_secret {
            return err(ErrorKind::Forbidden, "launcher secret 不符");
        }
        let code = random_hex(16);
        let now = self.now();
        let mut codes = self.bootstrap_codes.lock().unwrap_or_else(|p| p.into_inner());
        codes.retain(|_, issued| now - *issued < BOOTSTRAP_TTL_MS);
        codes.insert(code.clone(), now);
        Ok(code)
    }

    /// 一次性、60 秒內有效；換到長效 token。
    pub fn redeem_bootstrap_code(&self, code: &str) -> AppResult<String> {
        let issued = self.bootstrap_codes.lock().unwrap_or_else(|p| p.into_inner()).remove(code);
        match issued {
            Some(t) if self.now() - t < BOOTSTRAP_TTL_MS => {}
            _ => return err(ErrorKind::Forbidden, "這個開啟連結已失效，請重新用「開啟帳號管理」捷徑"),
        }
        let token = random_hex(32);
        let hash = sha256_hex(&token);
        let now = self.now();
        self.store().add_auth_token(&hash, now)?;
        self.tokens.lock().unwrap_or_else(|p| p.into_inner()).insert(hash, now);
        Ok(token)
    }

    /// 這個 token 是發出過、而且還沒超過 cookie 壽命的分頁授權（資料庫只存雜湊）。
    /// 快取沒有時才查資料庫，查的時候不拿著快取的鎖（store 鎖可能被還原、匯入握很久，不能連帶卡住快取命中的請求）
    pub fn check_token(&self, token: &str) -> bool {
        let hash = sha256_hex(token);
        let ttl_ms = i64::from(crate::api::COOKIE_MAX_AGE) * 1000;
        let fresh = |created: i64| self.now().saturating_sub(created) <= ttl_ms;
        // if-let 的暫時 guard 會活到整個分支結束；過期時再鎖一次會自鎖，所以查與刪用同一把 guard
        let cached = {
            let mut tokens = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
            match tokens.get(&hash).copied() {
                Some(created) if fresh(created) => Some(true),
                Some(_) => {
                    tokens.remove(&hash);
                    Some(false)
                }
                None => None,
            }
        };
        match cached {
            Some(true) => return true,
            Some(false) => {
                let _ = self.store().delete_auth_token(&hash);
                return false;
            }
            None => {}
        }
        let created = self.store().auth_token_created_at(&hash).ok().flatten();
        match created {
            Some(created) if fresh(created) => {
                self.tokens.lock().unwrap_or_else(|p| p.into_inner()).insert(hash, created);
                true
            }
            Some(_) => {
                let _ = self.store().delete_auth_token(&hash);
                false
            }
            None => false,
        }
    }

    // ---- 讀取 ----

    pub fn accounts(&self) -> AppResult<Vec<AccountView>> {
        let mut rows: Vec<AccountView> = self.store().list()?.iter().map(view).collect();
        sort_default(&mut rows);
        Ok(rows)
    }

    pub fn account(&self, id: &str) -> AppResult<AccountView> {
        Ok(view(&self.load(&self.store(), id)?))
    }

    /// 問一次客戶端現在的狀態並記下來：登入就記成目前身分，沒登入就清掉目前身分。回傳狀態與給畫面的代號。
    /// `status` 與背景監看（`watch_client`）共用
    fn look_at_client(&self) -> (ClientState, &'static str) {
        let state = self.riot.client_state();
        self.observed_client(&state);
        let client = match state {
            ClientState::NotRunning => "not_running",
            ClientState::Background => "background",
            ClientState::Starting => "starting",
            ClientState::NeedsLogin => "needs_login",
            ClientState::SignedIn(_) => "signed_in",
            ClientState::Unknown(_) => "unknown",
        };
        if client != "signed_in" {
            *self.current_puuid.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
        (state, client)
    }

    /// 背景監看（每 5 秒）：客戶端登入、登出或換了帳號時通知分頁更新「目前帳號」，沒變就不通知。
    /// 只問客戶端、查目前帳號是哪一筆；不組整份 `status`（那會讀好幾個 meta 與遊戲設定、解密所有憑證）。
    /// 每次登入另外比一次遊戲設定（`game_settings::check_login`）
    pub fn watch_client(&self) {
        let (state, client) = self.look_at_client();
        let reminder_changed = crate::game_settings::check_login(self, &state);
        let now = format!("{client}|{:?}", self.current_account_id());
        let mut seen = self.client_seen.lock().unwrap_or_else(|p| p.into_inner());
        if *seen != now || reminder_changed {
            *seen = now;
            drop(seen);
            self.emit_status();
        }
    }

    pub fn status(&self) -> Status {
        let (state, client) = self.look_at_client();
        let puuid = self.current_puuid.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let settings_differ = crate::game_settings::reminder(self, puuid.as_deref());
        // 先各自讀完再組：同一個運算式裡的 store guard 會活到整句結束，第二次取鎖會自鎖
        let (
            match_history_site,
            idle_lock_minutes,
            (damaged_secrets, damaged_logins),
            game_settings,
            game_settings_backups,
            current_account_id,
        ) = {
            let store = self.store();
            (
                store.meta(MATCH_HISTORY_SITE).ok().flatten(),
                idle_lock_minutes(&store),
                self.damaged(&store),
                crate::game_settings::summary(&store),
                crate::game_settings::backups(&store),
                puuid.and_then(|p| store.find_by_puuid(&p).ok().flatten().map(|a| a.id)),
            )
        };
        let league = *self.last_league.lock().unwrap_or_else(|p| p.into_inner());
        let league_phase = self.last_phase.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let game_settings_reminder = match (&current_account_id, settings_differ) {
            (Some(id), Some(count)) if league.open => {
                Some(crate::game_settings::Reminder { account_id: id.clone(), count })
            }
            _ => None,
        };
        Status {
            game_settings_reminder,
            switch_lock: crate::platform::switch_lock(league_phase.as_deref(), league.game_running),
            unfinished_game: crate::platform::unfinished_game(league_phase.as_deref(), league.game_running),
            game_settings_lock: crate::game_settings::write_lock(league_phase.as_deref(), league.game_running, "套用"),
            unlocked: self.is_unlocked(),
            idle_lock_minutes,
            client,
            current_login_name: match &state {
                ClientState::SignedIn(id) if id.riot_id.is_none() => id.login_name.clone(),
                _ => None,
            },
            current_riot_id: match state {
                ClientState::SignedIn(id) => id.riot_id,
                _ => None,
            },
            current_account_id,
            league_phase,
            league_open: league.open,
            game_running: league.game_running,
            match_history_site,
            match_history_sites: crate::match_history::sites(),
            job: self.job(),
            backup_error: self.backup_error.lock().unwrap_or_else(|p| p.into_inner()).clone(),
            damaged_secrets,
            damaged_logins,
            game_settings,
            game_settings_backups,
        }
    }

    /// LoL 沒開。牌位與帳號狀態同步在讀之前問：這時讀不到是預期的（例如切過去馬上關掉 LoL、重試還沒做完），
    /// 不當成讀取失敗記下來，否則那筆會一直顯示紅字到下次登入它；下次 LoL 開起來 `game_tick` 會再同步。
    /// 讀之前問、不是讀失敗之後問：讀的時候還開著、之後才關（例如逾時後當掉）是真的失敗，要記
    pub(crate) fn league_closed(&self) -> bool {
        matches!(self.riot.league_state(), crate::platform::LeagueState::NotRunning)
    }

    /// 讀之前 LoL 還在（`before`），讀的時候卻已經不在或找不到它的 lockfile：這次讀剛好碰上 LoL 關閉途中
    /// （LoL 先刪 lockfile、程序晚幾秒才結束；2026-12-14 賽後重試的最後一次碰上，紅字掛在畫面上），跟讀之前就沒開一樣不記。
    /// 只認這兩種：讀到一半逾時、LCU 回錯誤之後才關的，讀的時候 LoL 是開著的，照樣記（見 `league_closed`）。
    /// 找不到 lockfile 時最多等 `shutdown` 看 LoL 結束，而且只在讀之前 LCU 有回應（`Phase`，lockfile 還在）時才等：
    /// 讀之前就沒有 lockfile（LoL 剛啟動、還沒寫，或上一次同步已經等過一輪）不是關閉途中，不等，手動同步才不會卡上半分鐘。
    /// LoL 還在跑就是真的讀不到（例如裝在找不到的位置），照樣記
    pub(crate) fn league_was_closing(&self, error: &str, before: &crate::platform::LeagueState) -> bool {
        if error == crate::platform::LEAGUE_NOT_RUNNING {
            return true;
        }
        if error != crate::platform::NO_LEAGUE_LOCKFILE || !matches!(before, crate::platform::LeagueState::Phase(_)) {
            return false;
        }
        let deadline = std::time::Instant::now() + self.timing.shutdown;
        loop {
            if self.league_closed() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(self.timing.poll);
        }
    }

    pub(crate) fn current_account_id(&self) -> Option<String> {
        let puuid = self.current_puuid.lock().unwrap_or_else(|p| p.into_inner()).clone()?;
        self.store().find_by_puuid(&puuid).ok().flatten().map(|a| a.id)
    }

    pub fn job(&self) -> Option<Job> {
        self.job.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|(j, _)| j.clone())
    }

    /// 改戰績網站（見 `match_history::SITES`）。null 回到預設。
    /// 存著的 id 之後從網站表拿掉的話，畫面改用預設的網站
    pub fn set_match_history_site(&self, site: Option<&str>) -> AppResult<Option<String>> {
        let site = site.map(str::trim).filter(|s| !s.is_empty());
        if site.is_some_and(|s| !crate::match_history::known(s)) {
            return err(ErrorKind::BadRequest, "不認得這個戰績網站");
        }
        self.store().set_meta(MATCH_HISTORY_SITE, site)?;
        // 其他分頁跟著換圖示
        self.emit(Event::Status);
        Ok(site.map(str::to_string))
    }

    pub fn set_idle_lock_minutes(&self, minutes: u64) -> AppResult<u64> {
        if !IDLE_LOCK_MINUTES_RANGE.contains(&minutes) {
            return err(ErrorKind::BadRequest, "閒置鎖定時間須為 1 到 1440 分鐘，或設為 0 停用閒置鎖定");
        }
        let store = self.store();
        self.require_unlocked()?;
        store.set_meta(IDLE_LOCK_MINUTES, Some(&minutes.to_string()))?;
        drop(store);
        self.emit_status();
        Ok(minutes)
    }

    // ---- 新增與編輯 ----

    /// 群組要存在；沒給就放預設群組。
    fn group_of(&self, store: &Store, v: Option<&Value>) -> AppResult<i64> {
        let id = match v {
            None | Some(Value::Null) => return Ok(DEFAULT_GROUP),
            Some(v) => match v.as_i64() {
                Some(id) => id,
                None => return err(ErrorKind::BadRequest, "群組要是群組編號（整數）"),
            },
        };
        if store.group_exists(id)? { Ok(id) } else { err(ErrorKind::BadRequest, "沒有這個群組") }
    }

    /// `input` 欄位：nickname, riot_id, region, login_name, password, notes, opgg_url, group_id, custom_fields。
    /// 型別不對回 400（見 `text_of` 等）；不認得的欄位不理
    pub fn create_account(&self, input: &Map<String, Value>) -> AppResult<AccountView> {
        let s = |k: &str| text_of(k, input.get(k)).map(clean);
        let nickname = s("nickname")?;
        let riot_id = s("riot_id")?;
        let login_name = s("login_name")?;
        let region = s("region")?;
        let opgg_url = s("opgg_url")?;
        let notes = text_of("notes", input.get("notes"))?.unwrap_or("").to_string();
        let password = text_of("password", input.get("password"))?.filter(|p| !p.is_empty());
        // 只填登入帳號也行：先拿它當名稱，第一次登入後換成遊戲內名稱（apply_identity）
        let Some(display) = nickname.clone().or_else(|| riot_id.clone()).or_else(|| login_name.clone()) else {
            return err(ErrorKind::BadRequest, "登入帳號、暱稱、Riot ID 至少要填一個");
        };
        // 檢查不重複到寫入都在同一把鎖裡：兩個分頁同時新增同一個號，只有一個會成功
        let store = self.store();
        Self::reject_duplicate(&store, None, login_name.as_deref(), riot_id.as_deref())?;
        if password.is_some() {
            self.require_unlocked()?;
        }
        let now = self.now();
        let mut row = AccountRow::new(
            ulid::Ulid::generate().to_string(),
            nickname.clone().unwrap_or(display),
            Lifecycle::Active,
            now,
        );
        row.nickname_auto = nickname.is_none();
        if let Some(fields) = input.get("custom_fields") {
            merge_custom_fields(&mut row.custom_fields, fields, &store.fields()?)?;
        }
        row.group_id = self.group_of(&store, input.get("group_id"))?;
        row.riot_id = riot_id;
        row.region = region;
        row.login_name = login_name;
        row.notes = notes;
        row.opgg_url = web_url(opgg_url)?;
        row.refresh_nickname();
        // 金鑰圈先落盤再寫資料庫：中間失敗只留下沒人用的金鑰
        row.password_enc = password.map(|p| self.keys.seal_password(&row.id, p.as_bytes())).transpose()?;
        store.save(&row)?;
        self.changed(&store, vec![row.id.clone()]);
        Ok(view(&row))
    }

    /// 登入帳號與 Riot ID 不分大小寫不能重複（跟匯入同一套比對規則，見 `model::name_key`）；`except` 是正在編輯的那筆。
    fn reject_duplicate(
        store: &Store,
        except: Option<&str>,
        login_name: Option<&str>,
        riot_id: Option<&str>,
    ) -> AppResult<()> {
        let same = |a: &Option<String>, b: Option<&str>| matches!((a, b), (Some(a), Some(b)) if model::same_name(a, b));
        for other in store.list()? {
            if Some(other.id.as_str()) == except {
                continue;
            }
            if same(&other.login_name, login_name) {
                return err(ErrorKind::Conflict, format!("「{}」已經用這個登入帳號", other.nickname));
            }
            if same(&other.riot_id, riot_id) {
                return err(ErrorKind::Conflict, format!("「{}」已經是這個 Riot ID", other.nickname));
            }
        }
        Ok(())
    }

    /// 只改非敏感欄位。值為 null 代表清空。
    /// `expect`（選填）是畫面開啟時看到的舊值 `{欄位: 值}`：任何一個跟目前的不同（別的分頁或切帳流程改過），
    /// 整筆都不改、回 `Stale`，畫面重新載入後再讓使用者改，不默默蓋掉別處的變更。
    pub fn update_account(&self, id: &str, patch: &Map<String, Value>) -> AppResult<AccountView> {
        let store = self.store();
        let mut a = self.load(&store, id)?;
        if let Some(expect) = patch.get("expect") {
            let Some(expect) = expect.as_object() else { return err(ErrorKind::BadRequest, "expect 要是物件") };
            let current = serde_json::to_value(view(&a)).map_err(|e| e.to_string())?;
            // 自訂欄位只比對列出來的欄位（就地編輯一次改一欄）；沒填的欄位等於空字串
            let differs = |k: &str, v: &Value| match (k, v.as_object()) {
                ("custom_fields", Some(listed)) => listed.iter().any(|(id, want)| {
                    let now = id.parse::<i64>().ok().and_then(|id| a.custom_fields.get(&id)).map_or("", String::as_str);
                    now != want.as_str().unwrap_or("")
                }),
                _ => current.get(k).unwrap_or(&Value::Null) != v,
            };
            if let Some((field, _)) = expect.iter().find(|(k, v)| differs(k, v)) {
                let label = field_label(field);
                return err(ErrorKind::Stale, format!("這筆資料的{label}在別處被改過，已重新載入，請確認後再儲存一次"));
            }
        }
        for (key, value) in patch {
            // 型別不對回 400、指出是哪個欄位；null 是清空
            let text = || text_of(key, Some(value)).map(clean);
            match key.as_str() {
                "expect" => {}
                "nickname" => {
                    let n = text()?;
                    a.nickname_auto = n.is_none();
                    if let Some(n) = n {
                        a.nickname = n;
                    }
                }
                "custom_fields" => merge_custom_fields(&mut a.custom_fields, value, &store.fields()?)?,
                "lock_reason" => {
                    if self.job().is_some_and(|j| !j.finished() && j.account_id == a.id) {
                        return err(ErrorKind::Conflict, "這個帳號正在切換，完成或取消後再修改鎖定");
                    }
                    a.lock_reason = match value {
                        Value::Null => None,
                        Value::String(s) if s.trim().chars().count() <= 80 => Some(s.trim().to_string()),
                        _ => return err(ErrorKind::BadRequest, "鎖定原因限 80 字以內的文字"),
                    };
                }
                "riot_id" => a.riot_id = text()?,
                "region" => a.region = text()?,
                "login_name" => a.login_name = text()?,
                "opgg_url" => a.opgg_url = web_url(text()?)?,
                "notes" => a.notes = text_of(key, Some(value))?.unwrap_or("").to_string(),
                "pinned" => a.pinned = bool_of(key, Some(value))?.unwrap_or(false),
                "group_id" => a.group_id = self.group_of(&store, Some(value))?,
                "goal_solo" | "goal_flex" => {
                    let goal: Option<Goal> = if value.is_null() {
                        None
                    } else {
                        let g: Goal = serde_json::from_value(value.clone())
                            .map_err(|_| AppError {
                                kind: ErrorKind::BadRequest, message: "目標格式不對".into()
                            })?;
                        g.validate().map_err(|m| AppError { kind: ErrorKind::BadRequest, message: m })?;
                        Some(g)
                    };
                    if key == "goal_solo" { a.goal_solo = goal } else { a.goal_flex = goal }
                }
                other => return err(ErrorKind::BadRequest, format!("不能修改欄位 {other}")),
            }
        }
        a.refresh_nickname();
        if patch.contains_key("login_name") || patch.contains_key("riot_id") {
            Self::reject_duplicate(&store, Some(&a.id), a.login_name.as_deref(), a.riot_id.as_deref())?;
        }
        a.updated_at = self.now();
        store.save(&a)?;
        self.changed(&store, vec![a.id.clone()]);
        Ok(view(&a))
    }

    pub fn set_password(&self, id: &str, password: Option<&str>) -> AppResult<AccountView> {
        self.require_unlocked()?;
        let store = self.store();
        let mut a = self.load(&store, id)?;
        let password = password.filter(|p| !p.is_empty());
        let removed = a.password_enc.is_some() && password.is_none();
        let old = a.clone();
        // 新密碼配新的金鑰（金鑰圈先落盤）；舊密碼的金鑰留著，改密碼前的備份照樣解得開
        a.password_enc = password.map(|p| self.keys.seal_password(&a.id, p.as_bytes())).transpose()?;
        a.updated_at = self.now();
        store.atomic(|store| {
            store.save(&a)?;
            self.forget(store, &old, removed, false)
        })?;
        if removed {
            self.destroyed(&store, vec![a.id.clone()]);
        } else {
            self.changed(&store, vec![a.id.clone()]);
        }
        Ok(view(&a))
    }

    /// 封存（從主清單隱藏）或復原成使用中。兩個方向都不動密碼與快速登入，所以不必解鎖。
    pub fn change_lifecycle(&self, id: &str, to: &str) -> AppResult<AccountView> {
        let Some(to) = Lifecycle::parse(to) else { return err(ErrorKind::BadRequest, "沒有這個狀態") };
        let store = self.store();
        let mut a = self.load(&store, id)?;
        a.lifecycle =
            model::transition(a.lifecycle, to).map_err(|m| AppError { kind: ErrorKind::BadRequest, message: m })?;
        if self.job().is_some_and(|j| !j.finished() && j.account_id == a.id) {
            return err(ErrorKind::Conflict, "這個帳號正在切換中");
        }
        a.updated_at = self.now();
        store.save(&a)?;
        self.changed(&store, vec![a.id.clone()]);
        Ok(view(&a))
    }

    /// 永久刪除，只開放給封存的帳號（使用中的要先封存，避免誤刪）。
    pub fn delete_account(&self, id: &str) -> AppResult<()> {
        self.require_unlocked()?;
        let store = self.store();
        let a = self.load(&store, id)?;
        if a.lifecycle != Lifecycle::Archived {
            return err(ErrorKind::BadRequest, "只有封存的帳號可以永久刪除");
        }
        if self.job().is_some_and(|j| !j.finished() && j.account_id == a.id) {
            return err(ErrorKind::Conflict, "這個帳號正在切換中");
        }
        store.atomic(|store| {
            crate::game_settings::forget(store, &a.id)?;
            store.delete(&a.id)?;
            self.forget(store, &a, true, true)
        })?;
        // 舊備份裡的這筆照樣留著：還原比刪除更早的備份時帳號會回來，但它的密碼與登入狀態（這個帳號 puuid 的）金鑰已經刪了，解不開
        self.destroyed(&store, vec![a.id.clone()]);
        Ok(())
    }

    /// 登入帳號與解開的密碼，給驗過本人的手機看（見 `phone::reveal`）。呼叫端負責驗證本人，這裡不看電腦的鎖頭
    pub(crate) fn reveal_login(&self, id: &str) -> AppResult<(Option<String>, Option<String>)> {
        let store = self.store();
        let a = self.load(&store, id)?;
        let password = match &a.password_enc {
            Some(enc) => Some(self.keys.open_string(enc)?),
            None => None,
        };
        Ok((a.login_name, password))
    }

    pub fn copy(&self, id: &str, field: &str) -> AppResult<()> {
        let store = self.store();
        let a = self.load(&store, id)?;
        match field {
            "login_name" => match a.login_name {
                Some(n) => Ok(self.os.copy_text(&n, false)?),
                None => err(ErrorKind::Conflict, "未儲存登入帳號"),
            },
            "password" => {
                let Some(enc) = a.password_enc else { return err(ErrorKind::Conflict, "未儲存密碼") };
                self.require_unlocked()?;
                let plain = self.keys.open_string(&enc)?;
                Ok(self.os.copy_text(&plain, true)?)
            }
            _ => err(ErrorKind::BadRequest, "只能複製登入帳號或密碼"),
        }
    }

    /// 把目前已登入且核對過的登入狀態連結到這筆紀錄。
    /// 要使用者確認的情況有兩種，各自要在 `confirmed` 裡明確同意，而且綁定當時畫面上說的對象（`ErrorKind::Confirm`）：
    /// 搬走別筆的登入（`displace` = 那筆的 id）、Riot ID 跟紀錄不同（`riot_id` = 實際登入的 Riot ID）。
    /// 問與答之間客戶端換了帳號，同意的就對不上，會再問一次。其他衝突（切帳中、沒登入、Riot ID 重複）不能確認。
    pub fn link_current(&self, id: &str, confirmed: &HashMap<String, String>) -> AppResult<AccountView> {
        self.save_current_login(LinkTarget::Existing(id), confirmed)
    }

    pub fn add_current_login(
        &self,
        riot_id: Option<&str>,
        login_name: Option<&str>,
        group_id: i64,
    ) -> AppResult<AccountView> {
        self.save_current_login(LinkTarget::FromRiot { riot_id, login_name, group_id }, &HashMap::new())
    }

    fn save_current_login(
        &self,
        target: LinkTarget<'_>,
        confirmed: &HashMap<String, String>,
    ) -> AppResult<AccountView> {
        self.require_unlocked()?;
        if self.job().is_some_and(|j| !j.finished()) {
            return err(ErrorKind::Conflict, "切帳進行中，完成後再連結");
        }
        let ClientState::SignedIn(identity) = self.riot.client_state() else {
            return err(ErrorKind::Conflict, "Riot Client 目前沒有已登入的帳號");
        };
        if let LinkTarget::FromRiot { riot_id, login_name, .. } = target {
            if identity.riot_id.as_deref() != riot_id
                || (riot_id.is_none() && (login_name.is_none() || identity.login_name.as_deref() != login_name))
            {
                return err(ErrorKind::Conflict, "目前登入的帳號已變更，請重新確認");
            }
            if let Some(existing) = self.store().find_by_puuid(&identity.puuid)? {
                return Ok(view(&existing));
            }
        }
        if let crate::platform::LeagueState::Phase(phase) = self.riot.league_state()
            && crate::platform::BLOCKING_PHASES.contains(&phase.as_str())
            && (!crate::platform::UNFINISHED_GAME_PHASES.contains(&phase.as_str()) || self.riot.game_running())
        {
            return err(ErrorKind::Conflict, format!("{}，請稍後再連結登入", crate::platform::phase_label(&phase)));
        }
        let blob = match self.read_login_file_of(&identity.puuid)? {
            LoginFile::Of(b) => b,
            LoginFile::Missing => {
                return err(ErrorKind::Conflict, "讀不到登入狀態檔，請在 Riot Client 勾選「保持登入」後重新登入");
            }
            LoginFile::Changed => {
                return err(
                    ErrorKind::Conflict,
                    "讀登入狀態檔時 Riot Client 換了帳號，沒有連結；確認目前登入的帳號後再試一次",
                );
            }
            LoginFile::Unconfirmed => {
                return err(
                    ErrorKind::Conflict,
                    "讀不到 Riot Client 目前登入的帳號（可能剛關閉或登出），沒有連結；請再試一次",
                );
            }
        };
        let store = self.store();
        let mut a = match target {
            LinkTarget::Existing(id) => self.load(&store, id)?,
            LinkTarget::FromRiot { riot_id, login_name, group_id } => {
                if let Some(existing) = store.find_by_puuid(&identity.puuid)? {
                    return Ok(view(&existing));
                }
                Self::reject_duplicate(&store, None, identity.login_name.as_deref(), riot_id).map_err(
                    |mut error| {
                        error.message.push_str("。請開啟既有紀錄，選「更多 → 連結目前登入」");
                        error
                    },
                )?;
                let Some(display) = riot_id.or(login_name) else {
                    return err(ErrorKind::Conflict, "讀不到目前登入的名稱");
                };
                let mut row =
                    AccountRow::new(ulid::Ulid::generate().to_string(), display.into(), Lifecycle::Active, self.now());
                row.nickname_auto = true;
                row.group_id = self.group_of(&store, Some(&Value::from(group_id)))?;
                row
            }
        };
        if a.lock_reason.is_some() {
            return err(ErrorKind::Conflict, "這個帳號已鎖定，先解除帳號鎖定再連結登入");
        }
        let mut displaced = None;
        if let Some(other) = store.find_by_puuid(&identity.puuid)?
            && other.id != a.id
        {
            if other.lock_reason.is_some() {
                return err(ErrorKind::Conflict, "目前登入屬於已鎖定的帳號，先解除原帳號鎖定再移動連結");
            }
            if confirmed.get("displace") != Some(&other.id) {
                return needs_confirm("displace", &other.id, format!("目前登入的帳號已連結到「{}」", other.nickname));
            }
            displaced = Some(other);
        }
        // 換上客戶端的 Riot ID 會跟別筆重複：同一個帳號建了兩筆，不默默變成兩筆一樣的 Riot ID。
        // 被搬走登入的那筆是使用者確認過要換掉的，不算。這個擋下來的情況確認了也連不成，所以先檢查、再問 Riot ID 要不要換
        let others: Vec<AccountRow> =
            store.list()?.into_iter().filter(|o| displaced.as_ref().is_none_or(|d| d.id != o.id)).collect();
        if let Some(note) = apply_identity(&mut a.clone(), &identity, &others) {
            return err(ErrorKind::Conflict, format!("{note}：先刪掉或改掉其中一筆再連結"));
        }
        if let (Some(mine), Some(actual)) = (&a.riot_id, &identity.riot_id)
            && !model::same_name(mine, actual)
            && !confirmed.get("riot_id").is_some_and(|c| model::same_name(c, actual))
        {
            return needs_confirm("riot_id", actual, format!("目前登入的是 {actual}，這筆紀錄是 {mine}"));
        }
        let had_login_name = a.login_name.is_some();
        apply_identity(&mut a, &identity, &others);
        let now = self.now();
        let mut ids = vec![a.id.clone()];
        // 密碼隨登入帳號搬過來的話，原本那筆拿過的密碼金鑰都記成這筆也拿過（見 `vault::Ring::move_passwords`）
        let mut password_from = None;
        let moved = displaced.map(|mut other| {
            // 登入與身分一起搬走：原本那筆留著同一個 Riot ID／登入帳號的話，就有兩筆一樣的
            let same =
                |x: &Option<String>, y: &Option<String>| matches!((x, y), (Some(x), Some(y)) if model::same_name(x, y));
            if same(&other.riot_id, &a.riot_id) {
                other.riot_id = None;
            }
            // 密碼屬於登入帳號：登入帳號搬過來、這筆又還沒有自己的密碼，就一起搬（只是換一筆存，不是銷毀）。
            // 金鑰記成這筆也拿過：之後銷毀這筆的密碼時，舊備份裡原本那筆名下的同一個登入帳號的密碼一起解不開
            // 這筆原本就有登入帳號（搬不過來）或有自己的密碼時，原本那筆的密碼留著
            if same(&other.login_name, &a.login_name) {
                other.login_name = None;
                if !had_login_name && a.password_enc.is_none() {
                    a.password_enc = other.password_enc.take();
                    if a.password_enc.is_some() {
                        password_from = Some(other.id.clone());
                    }
                }
            }
            // 搬走不是銷毀：金鑰不刪。還原舊備份（例如復原這次連結）時，原本那筆保存的登入照常回來
            other.session = None;
            other.refresh_nickname();
            other.updated_at = now;
            ids.push(other.id.clone());
            other
        });
        // 金鑰圈先落盤再寫資料庫：中間失敗只留下沒人用的金鑰（或擁有者跟資料庫對不上，見 `forget`）
        let sealed = self.keys.update(|ring| {
            if let Some(from) = &password_from {
                ring.move_passwords(from, &a.id);
            }
            ring.seal_login(&identity.puuid, &a.id, &blob)
        })?;
        a.session = Some(Session {
            blob_enc: sealed,
            puuid: identity.puuid.clone(),
            captured_at: now,
            last_verified_at: Some(now),
            status: SessionStatus::Linked,
        });
        a.updated_at = now;
        // 來源（清掉登入、身分、密碼）與目標同一個交易：只寫成來源的話，兩筆的登入、密碼都沒了
        store.atomic(|store| {
            if let Some(other) = &moved {
                store.save(other)?;
            }
            store.save(&a)
        })?;
        self.changed(&store, ids);
        drop(store);
        self.saw_signed_in(&identity.puuid);
        // 保存的登入就是磁碟上這份檔：之後客戶端輪換 token，切走前照常更新它（同一條 lineage）
        self.mark_login_verified(&identity.puuid);
        Ok(view(&a))
    }

    // ---- 群組 ----

    pub fn groups(&self) -> AppResult<Vec<Group>> {
        Ok(self.store().groups()?)
    }

    fn group_name(input: Option<&str>) -> AppResult<String> {
        match clean(input) {
            Some(n) if n.chars().count() <= 30 => Ok(n),
            Some(_) => err(ErrorKind::BadRequest, "群組名稱最多 30 個字"),
            None => err(ErrorKind::BadRequest, "群組名稱不能空白"),
        }
    }

    /// 資料庫的 NOCASE 只認 ASCII；非 ASCII 的大小寫與組字方式在這裡擋（同 `model::name_key`）。
    fn reject_duplicate_group(store: &Store, except: Option<i64>, name: &str) -> AppResult<()> {
        match store.groups()?.into_iter().find(|g| Some(g.id) != except && model::same_name(&g.name, name)) {
            Some(g) => err(ErrorKind::Conflict, format!("已經有「{}」這個群組", g.name)),
            None => Ok(()),
        }
    }

    pub fn create_group(&self, name: Option<&str>) -> AppResult<Group> {
        let name = Self::group_name(name)?;
        let store = self.store();
        Self::reject_duplicate_group(&store, None, &name)?;
        let Some(id) = store.create_group(&name)? else {
            return err(ErrorKind::Conflict, format!("已經有「{name}」這個群組"));
        };
        self.changed(&store, vec![]);
        self.emit(Event::Groups);
        Ok(Group { id, name })
    }

    pub fn rename_group(&self, id: i64, name: Option<&str>) -> AppResult<Group> {
        let name = Self::group_name(name)?;
        let store = self.store();
        if !store.group_exists(id)? {
            return err(ErrorKind::NotFound, "找不到這個群組");
        }
        Self::reject_duplicate_group(&store, Some(id), &name)?;
        if !store.rename_group(id, &name)? {
            return err(ErrorKind::Conflict, format!("已經有「{name}」這個群組"));
        }
        self.changed(&store, vec![]);
        self.emit(Event::Groups);
        Ok(Group { id, name })
    }

    /// 刪除群組，裡面的帳號移回預設群組。預設群組不能刪。
    pub fn delete_group(&self, id: i64) -> AppResult<()> {
        if id == DEFAULT_GROUP {
            return err(ErrorKind::BadRequest, "預設群組不能刪除");
        }
        let mut store = self.store();
        if !store.group_exists(id)? {
            return err(ErrorKind::NotFound, "找不到這個群組");
        }
        let moved = store.delete_group(id, self.now())?;
        self.changed(&store, moved);
        self.emit(Event::Groups);
        Ok(())
    }

    // ---- 共用自訂欄位 ----

    pub fn fields(&self) -> AppResult<Vec<model::FieldDef>> {
        Ok(self.store().fields()?)
    }

    fn field_name(input: Option<&str>) -> AppResult<String> {
        match clean(input) {
            Some(n) if n.chars().count() <= model::MAX_FIELD_NAME => Ok(n),
            Some(_) => err(ErrorKind::BadRequest, format!("欄位名稱最多 {} 個字", model::MAX_FIELD_NAME)),
            None => err(ErrorKind::BadRequest, "欄位名稱不能空白"),
        }
    }

    /// 資料庫的 NOCASE 只認 ASCII；非 ASCII 的大小寫與組字方式在這裡擋（同群組）
    fn reject_duplicate_field(store: &Store, except: Option<i64>, name: &str) -> AppResult<()> {
        match store.fields()?.into_iter().find(|f| Some(f.id) != except && model::same_name(&f.name, name)) {
            Some(f) => err(ErrorKind::Conflict, format!("已經有「{}」這個欄位", f.name)),
            None => Ok(()),
        }
    }

    fn field_exists(store: &Store, id: i64) -> AppResult<()> {
        if store.fields()?.iter().any(|f| f.id == id) {
            Ok(())
        } else {
            err(ErrorKind::NotFound, "找不到這個欄位，可能已經被刪除了")
        }
    }

    /// 新增欄位（加在最後面），全部帳號都有這一欄
    pub fn create_field(&self, name: Option<&str>) -> AppResult<model::FieldDef> {
        let name = Self::field_name(name)?;
        let store = self.store();
        if store.fields()?.len() >= model::MAX_FIELDS {
            return err(ErrorKind::BadRequest, format!("自訂欄位最多 {} 個", model::MAX_FIELDS));
        }
        Self::reject_duplicate_field(&store, None, &name)?;
        let Some(id) = store.create_field(&name)? else {
            return err(ErrorKind::Conflict, format!("已經有「{name}」這個欄位"));
        };
        self.changed(&store, vec![]);
        self.emit(Event::Fields);
        Ok(model::FieldDef { id, name })
    }

    pub fn rename_field(&self, id: i64, name: Option<&str>) -> AppResult<model::FieldDef> {
        let name = Self::field_name(name)?;
        let store = self.store();
        Self::field_exists(&store, id)?;
        Self::reject_duplicate_field(&store, Some(id), &name)?;
        if !store.rename_field(id, &name)? {
            return err(ErrorKind::Conflict, format!("已經有「{name}」這個欄位"));
        }
        self.changed(&store, vec![]);
        self.emit(Event::Fields);
        Ok(model::FieldDef { id, name })
    }

    /// `ids` 要剛好是目前全部的欄位：別的分頁剛新增或刪除過就回 `Stale`，不照舊清單排
    pub fn reorder_fields(&self, ids: &[i64]) -> AppResult<Vec<model::FieldDef>> {
        let mut store = self.store();
        let mut now: Vec<i64> = store.fields()?.iter().map(|f| f.id).collect();
        let mut want = ids.to_vec();
        now.sort_unstable();
        want.sort_unstable();
        if now != want {
            return err(ErrorKind::Stale, "欄位在別處被新增或刪除過，已重新載入，請再排一次");
        }
        store.reorder_fields(ids)?;
        self.changed(&store, vec![]);
        self.emit(Event::Fields);
        Ok(store.fields()?)
    }

    /// 刪除欄位，連同所有帳號在這個欄位的值
    pub fn delete_field(&self, id: i64) -> AppResult<()> {
        let mut store = self.store();
        Self::field_exists(&store, id)?;
        let touched = store.delete_field(id, self.now())?;
        self.changed(&store, touched);
        self.emit(Event::Fields);
        Ok(())
    }

    // ---- 匯入 ----

    /// 每行一筆：暱稱, 登入帳號, 密碼, Riot ID, 區服, 備註（Tab 或逗號分隔，多出來的欄位併進備註）
    pub fn import_preview(&self, text: &str) -> AppResult<Vec<ImportRow>> {
        Ok(Self::parse_import(&self.store().list()?, text))
    }

    /// 與 `existing` 比對不重複（同 `model::name_key`）
    fn parse_import(existing: &[AccountRow], text: &str) -> Vec<ImportRow> {
        let key = |s: &String| model::name_key(s);
        let mut seen_login: HashSet<String> = existing.iter().filter_map(|a| a.login_name.as_ref().map(key)).collect();
        let mut seen_riot: HashSet<String> = existing.iter().filter_map(|a| a.riot_id.as_ref().map(key)).collect();
        let mut out = Vec::new();
        for (i, raw) in text.lines().enumerate() {
            // 記事本存成「UTF-8 (BOM)」的檔案整份複製時，第一行開頭會帶著 U+FEFF（`trim` 不會去掉它）
            let raw = raw.trim_start_matches('\u{feff}');
            if raw.trim().is_empty() {
                continue;
            }
            let sep = separator(raw);
            let (cells, columns) = match split_cells(raw, sep) {
                Ok(split) => split,
                Err(col) => {
                    out.push(ImportRow {
                        line: i + 1,
                        nickname: String::new(),
                        nickname_auto: false,
                        login_name: None,
                        has_password: false,
                        riot_id: None,
                        region: None,
                        notes: String::new(),
                        columns: col,
                        status: "error",
                        message: Some(format!("第 {col} 欄的引號沒有收尾，這行不匯入：檢查那一格，或改用 Tab 分隔")),
                        password: None,
                    });
                    continue;
                }
            };
            let cell = |n: usize| cells.get(n).map(|c| c.trim()).filter(|s| !s.is_empty()).map(str::to_string);
            // 標題列：每一格都是那一欄的欄位名稱（見 `is_header`）。預覽列出來（不匯入），看得出它被略過了；
            // 不限第一行（上面多一行表名時，標題在第二行）
            if is_header(&cells) {
                out.push(ImportRow {
                    line: i + 1,
                    nickname: cell(0).unwrap_or_default(),
                    nickname_auto: false,
                    login_name: cell(1),
                    has_password: false,
                    riot_id: cell(3),
                    region: cell(4),
                    notes: String::new(),
                    columns,
                    status: "header",
                    message: Some("標題列，不匯入".into()),
                    password: None,
                });
                continue;
            }
            // 密碼不 trim：前後的空白也可能是密碼的一部分
            let password = cells.get(2).filter(|p| !p.trim().is_empty()).cloned();
            let (nickname, login_name, riot_id) = (cell(0), cell(1), cell(3));
            let mut row = ImportRow {
                line: i + 1,
                nickname_auto: nickname.is_none(),
                nickname: nickname
                    .clone()
                    .or_else(|| riot_id.clone())
                    .or_else(|| login_name.clone())
                    .unwrap_or_default(),
                has_password: password.is_some(),
                login_name: login_name.clone(),
                riot_id: riot_id.clone(),
                region: cell(4),
                notes: cells.get(5).map(|c| c.trim().to_string()).unwrap_or_default(),
                columns,
                status: "new",
                // 欄位比規定的多：多出來的併進備註，預覽要看得出來（多半是某一格裡有分隔符號）
                message: (columns > 6).then(|| format!("有 {columns} 欄（規定 6 欄），第 6 欄之後都併進備註")),
                password,
            };
            if row.nickname.is_empty() {
                row.status = "error";
                row.message = Some("登入帳號、暱稱、Riot ID 至少要有一個".into());
            } else if login_name.as_ref().is_some_and(|l| seen_login.contains(&key(l)))
                || riot_id.as_ref().is_some_and(|r| seen_riot.contains(&key(r)))
            {
                row.status = "duplicate";
                row.message = Some("登入帳號或 Riot ID 已存在，略過".into());
            } else {
                if let Some(l) = &login_name {
                    seen_login.insert(key(l));
                }
                if let Some(r) = &riot_id {
                    seen_riot.insert(key(r));
                }
            }
            out.push(row);
        }
        out
    }

    /// 只寫入 status = new 的列，全部放進 `group_id`；先建快照，整批成功或整批不寫。
    /// 判斷重複、檢查群組到寫入都在同一把鎖裡：兩個分頁同時匯入、或同時刪掉群組，都不會寫出重複或孤兒紀錄。
    pub fn import(&self, text: &str, group_id: Option<&Value>) -> AppResult<usize> {
        let mut store = self.store();
        let rows: Vec<ImportRow> =
            Self::parse_import(&store.list()?, text).into_iter().filter(|r| r.status == "new").collect();
        if rows.is_empty() {
            return Ok(0);
        }
        if rows.iter().any(|r| r.password.is_some()) {
            self.require_unlocked()?;
        }
        let group_id = self.group_of(&store, group_id)?;
        let now = self.now();
        let accounts: Vec<AccountRow> = rows
            .iter()
            .map(|r| {
                let mut a =
                    AccountRow::new(ulid::Ulid::generate().to_string(), r.nickname.clone(), Lifecycle::Active, now);
                a.group_id = group_id;
                a.login_name = r.login_name.clone();
                a.riot_id = r.riot_id.clone();
                a.nickname_auto = r.nickname_auto;
                a.refresh_nickname();
                a.region = r.region.clone();
                a.notes = r.notes.clone();
                a
            })
            .collect();
        let mut accounts = accounts;
        // 每筆的密碼各配一把金鑰，一次寫進金鑰圈（先落盤，再寫資料庫）
        if rows.iter().any(|r| r.password.is_some()) {
            let sealed = self.keys.update(|ring| {
                rows.iter()
                    .zip(&accounts)
                    .map(|(r, a)| r.password.as_ref().map(|p| ring.seal_password(&a.id, p.as_bytes())))
                    .collect::<Vec<_>>()
            })?;
            for (a, s) in accounts.iter_mut().zip(sealed) {
                a.password_enc = s;
            }
        }
        // 快照一定要建成才匯入；輪替舊快照失敗（例如被防毒開著）不擋匯入，記下來顯示在畫面頂端
        let snap = self.backups.snapshot_unpruned(&store, now, "before-import")?;
        if let Err(e) = store.save_all(&accounts) {
            let _ = std::fs::remove_file(&snap);
            return Err(e.into());
        }
        let pruned = self.backups.prune_snapshots(now, &snap);
        let ids = accounts.into_iter().map(|a| a.id).collect();
        self.changed_after_snapshot(&store, ids, pruned);
        Ok(rows.len())
    }

    // ---- 備份 ----

    pub fn delete_backup(&self, name: &str) -> AppResult<()> {
        self.require_unlocked()?;
        let _store = self.store(); // 與寫備份、還原及憑證清除共用鎖
        if !self.backups.list()?.iter().any(|b| b.name == name) {
            return err(ErrorKind::NotFound, "找不到這份備份");
        }
        self.backups.delete(name)?;
        Ok(())
    }

    pub fn backups(&self) -> AppResult<Vec<BackupInfo>> {
        let _store = self.store(); // 與寫備份、還原共用鎖
        Ok(self.backups.list()?)
    }

    /// 預覽走跟還原同一條準備流程（升級、檢查、清掉解不開的密文），只是不換上：
    /// 還原會拒絕的備份預覽也拒絕，數字就是還原後的樣子。
    pub fn restore_preview(&self, name: &str) -> AppResult<RestorePreview> {
        let store = self.store();
        let PreparedRestore { staged, damaged } = self.prepare_restore(&store, name)?;
        let backup = staged.list()?;
        let current = store.list()?;
        let (store_groups, store_fields) = (store.groups()?, store.fields()?);
        let (backup_groups, backup_fields) = (staged.store().groups()?, staged.store().fields()?);
        drop(store);
        build_restore_preview(
            name,
            &Side { rows: &current, groups: &store_groups, fields: &store_fields },
            &Side { rows: &backup, groups: &backup_groups, fields: &backup_fields },
            damaged,
        )
    }

    /// 還原的準備（預覽與還原共用）：在記憶體副本上做完所有檢查與處理，目前的資料庫只讀不寫、金鑰圈不動。
    /// 1. 檢查內容（比第 11 版舊的備份拒絕）、換上目前的小狀態（`Store::stage_restore`）。
    /// 2. 解不開的密文在副本裡當作沒有（`settle`）：金鑰已經刪掉的（銷毀過的）照規則不回來，帳號回來、憑證不回來；
    ///    金鑰在卻解不開的（資料損毀）不整份拒絕，預覽列出是哪幾筆。不刪金鑰（沒有東西被銷毀，只是本來就用不了）。
    ///    別台電腦或別次安裝的備份，金鑰都不在這個金鑰圈裡，同樣當作沒有憑證；之後新存的配新金鑰，不會跟它們混在一起。
    fn prepare_restore(&self, store: &Store, name: &str) -> AppResult<PreparedRestore> {
        let not_found = |m| AppError { kind: ErrorKind::NotFound, message: m };
        let path = self.backups.path_of(name).map_err(not_found)?;
        // 被別的程式鎖著：馬上回 409，不等（見 `store::BACKUP_BUSY`）
        let staged = store.stage_restore(&path).map_err(|e| {
            let kind = if e == store::BACKUP_BUSY { ErrorKind::Conflict } else { ErrorKind::Internal };
            AppError { kind, message: e }
        })?;
        let damaged = settle(staged.store(), &self.keys, false, true)?.damaged;
        Ok(PreparedRestore { staged, damaged })
    }

    /// 用備份整個取代目前的資料；先替目前狀態建快照。
    /// 備份讀不了、升級或檢查失敗時，目前的資料與快照都不動（不會因為反覆還原失敗把舊快照擠掉）；
    /// 換上那一步失敗時，剛建的快照也刪掉，舊快照要等還原成功才輪替。
    pub fn restore(&self, name: &str) -> AppResult<()> {
        self.restore_checked(name, None)
    }

    pub fn restore_checked(&self, name: &str, expected: Option<&str>) -> AppResult<()> {
        self.require_unlocked()?;
        if self.job().is_some_and(|j| !j.finished()) {
            return err(ErrorKind::Conflict, "切帳進行中，完成後再還原");
        }
        // 拿著鎖把備份直接讀進記憶體（不在資料夾裡留暫存副本）：兩個分頁同時還原不同備份時，各自換上的就是自己選的那份
        let mut store = self.store();
        let PreparedRestore { staged, damaged } = self.prepare_restore(&store, name)?;
        if let Some(expected) = expected {
            let (current, backup) = (store.list()?, staged.list()?);
            let (store_groups, store_fields) = (store.groups()?, store.fields()?);
            let (backup_groups, backup_fields) = (staged.store().groups()?, staged.store().fields()?);
            let preview = build_restore_preview(
                name,
                &Side { rows: &current, groups: &store_groups, fields: &store_fields },
                &Side { rows: &backup, groups: &backup_groups, fields: &backup_fields },
                damaged,
            )?;
            if preview.token != expected {
                return err(ErrorKind::Stale, "預覽之後資料或備份已變更，請重新預覽差異再還原");
            }
        }
        // 保存的登入整份換了：磁碟上的登入檔不再算是「從它保存的那份自動登入出來的」。不清的話，之後重存（開啟 LoL、切走前更新 token）
        // 會拿一份不一定能自動登入的檔蓋掉還原回來的可用登入。跟帳號一起換上，記憶體那份等換上之後再清
        LoginOwner::clear_verified_in(staged.store())?;
        let now = self.now();
        // 還原回來的每一筆拿著的金鑰記進金鑰圈（同一份密文可能回到別筆名下，見 `settle`）
        settle(staged.store(), &self.keys, true, false)?;
        let snap = self.backups.snapshot_unpruned(&store, now, "before-restore")?;
        if let Err(e) = store.apply_restore(staged) {
            let _ = std::fs::remove_file(&snap);
            return Err(e.into());
        }
        // 正持有 store 鎖且上面已清掉副本裡的 LOGIN_VERIFIED：傳入 &store 見證，只清記憶體不拿 write 鎖
        self.login_owner.clear_verified_after_restore(&store);
        let pruned = self.backups.prune_snapshots(now, &snap);
        self.changed_after_snapshot(&store, vec![], pruned);
        // 群組、自訂欄位與「目前登入是哪一筆」也跟著備份換了
        self.emit(Event::Groups);
        self.emit(Event::Fields);
        self.emit(Event::Status);
        Ok(())
    }
}

/// 每一欄的欄位名稱（標題列的判斷，見 `is_header`）。英文不分大小寫
const HEADER_NAMES: [&[&str]; 3] = [
    &["暱稱", "名稱", "nickname", "name"],
    &["登入帳號", "帳號", "login", "login name", "account", "username", "user name"],
    &["密碼", "password"],
];

/// 這一行是不是標題列：前三格（暱稱、登入帳號、密碼）至少有兩格是那一欄的欄位名稱。
/// 另一格用清單以外的說法（「遊戲帳號」、「密碼（明文）」）也還是標題列；第 4 格以後不看（「地區」、多一欄 Email）。
/// 一個真帳號的三格裡剛好有兩格等於欄位名稱，幾乎不可能；只有一格的（第一格剛好叫「暱稱」的真帳號）照常匯入
fn is_header(cells: &[String]) -> bool {
    cells
        .iter()
        .take(3)
        .zip(HEADER_NAMES)
        .filter(|(c, names)| names.contains(&c.trim().to_lowercase().as_str()))
        .count()
        >= 2
}

/// 這一行用哪種分隔符號。Tab 是從 Word／Google 文件的表格貼上的，逗號是試算表匯出的 CSV；
/// CSV 的某一格可能用引號包著 Tab（例如備註），所以 Tab 全在引號裡、引號外又有逗號的，照逗號拆。
/// 只看「有沒有 Tab」的話，這種行整行被當成一格，帳號密碼以明文進了暱稱。
/// 照 CSV 拆時引號沒收尾：引號之前有逗號、引號外面又沒有 Tab 的，是 CSV 的多行儲存格斷在這一行（格子裡有 Tab），
/// 照 CSV 報錯，不然整行被當成 Tab 分隔，前面幾格的帳號密碼以明文進了暱稱。其他的照 Tab 拆：
/// 引號之前就有 Tab（某一格剛好有 `,"`，例如備註寫了 `x,"y`），或引號之前沒有逗號（Tab 列的暱稱以 `"` 開頭），
/// 照 Tab 拆時帳密各在自己的格子裡。暱稱含 `,"` 的 Tab 列跟前一種分不出來，報錯（已接受）。
fn separator(raw: &str) -> char {
    if !raw.contains('\t') {
        return ',';
    }
    match scan_csv(raw) {
        Ok(csv) if csv.cells.len() > 1 && !csv.tab_outside_quotes => ',',
        Err(open) if !open.tab_before && open.col > 1 => ',',
        _ => '\t',
    }
}

/// 匯入的一行拆成格子，回傳格子與實際有幾欄。超過 6 欄時第 6 欄之後併進備註（用原本的分隔符號接起來）；
/// 行尾多出來的空格子（試算表多選了一欄空白）不算欄數，也不併進備註。
/// Tab 分隔每格原樣保留（表格複製出來不加引號，以 `"` 開頭的密碼不能被改寫）；
/// 逗號分隔才支援雙引號欄位（`"a,b"`、`""` 代表一個引號）；引號沒收尾回 `Err(第幾欄)`，不把後面的欄位全吞進那一格。
fn split_cells(raw: &str, sep: char) -> Result<(Vec<String>, usize), usize> {
    let raw = raw.trim_end_matches('\r');
    let mut cells: Vec<String> = if sep == '\t' {
        raw.split('\t').map(str::to_string).collect()
    } else {
        scan_csv(raw).map_err(|o| o.col)?.cells
    };
    let columns = cells.iter().rposition(|c| !c.trim().is_empty()).map_or(1, |i| i + 1);
    cells.truncate(columns);
    if cells.len() > 6 {
        let notes = cells.split_off(5).join(&sep.to_string());
        cells.push(notes);
    }
    Ok((cells, columns))
}

/// CSV 的引號沒收尾（見 `scan_csv`）
struct Unclosed {
    /// 第幾欄
    col: usize,
    /// 引號開始之前，引號外面就有 Tab
    tab_before: bool,
}

/// 照 CSV 規則拆一行（見 `split_cells`）
struct Csv {
    cells: Vec<String>,
    /// 有 Tab 不在引號格子裡（這行其實是 Tab 分隔的）
    tab_outside_quotes: bool,
}

fn scan_csv(raw: &str) -> Result<Csv, Unclosed> {
    let mut cells = vec![String::new()];
    let mut tab_outside_quotes = false;
    let mut open = Unclosed { col: 0, tab_before: false };
    let mut chars = raw.chars().peekable();
    let mut quoted = false;
    let mut at_start = true;
    while let Some(c) = chars.next() {
        let cur = cells.last_mut().expect("at least one cell");
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    quoted = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && at_start {
            quoted = true;
            open = Unclosed { col: cells.len(), tab_before: tab_outside_quotes };
            at_start = false;
        } else if c == ',' {
            cells.push(String::new());
            at_start = true;
        } else {
            tab_outside_quotes |= c == '\t';
            cur.push(c);
            at_start = false;
        }
    }
    if quoted {
        return Err(open);
    }
    Ok(Csv { cells, tab_outside_quotes })
}

/// 以客戶端回報的身分補齊或更新紀錄（Riot ID 會改名，以客戶端為準）。
/// `others` 是其他紀錄（含不含自己都可以）：客戶端的 Riot ID 或登入帳號已經屬於別筆時不換上（同一個帳號建了兩筆，
/// 新增、編輯、匯入都不允許兩筆一樣），回傳說明讓呼叫端告訴使用者。
pub(crate) fn apply_identity(
    a: &mut AccountRow,
    id: &crate::platform::Identity,
    others: &[AccountRow],
) -> Option<String> {
    let owner = |pick: fn(&AccountRow) -> &Option<String>, value: &Option<String>| {
        let value = value.as_deref()?;
        others.iter().find(|o| o.id != a.id && pick(o).as_deref().is_some_and(|v| model::same_name(v, value)))
    };
    let riot_owner = owner(|o| &o.riot_id, &id.riot_id).map(|o| o.nickname.clone());
    let login_owner = owner(|o| &o.login_name, &id.login_name).is_some();
    if id.riot_id.is_some() && riot_owner.is_none() {
        a.riot_id = id.riot_id.clone();
    }
    if id.region.is_some() {
        a.region = id.region.clone();
    }
    if a.login_name.is_none() && !login_owner {
        a.login_name = id.login_name.clone();
    }
    a.refresh_nickname();
    riot_owner.map(|other| {
        format!(
            "Riot ID {} 已經是「{other}」的，這筆沒有改 Riot ID（同一個帳號可能建了兩筆）",
            id.riot_id.as_deref().unwrap_or("")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_test_store(dir: &Path) -> Mutex<Store> {
        Mutex::new(Store::open_with(&dir.join("accounts.db"), true).unwrap())
    }

    #[test]
    fn login_owner_set_owner_and_wrote_client_login_unify_meta_and_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        let owner = {
            let s = store.lock().unwrap();
            LoginOwner::load(&s, dir.path()).unwrap()
        };

        // 剛建好還沒有標記，看得到帳號就寫檔並補標記
        owner.set_owner(&store, dir.path(), Some("puuid-a"), true);
        owner.set_verified(&store, Some("puuid-a"));
        assert!(owner.is_verified_for("puuid-a"));
        assert!(!owner.state().owner_unknown);
        let stamp_a = std::fs::read_to_string(dir.path().join(OWNER_STAMP_FILE)).unwrap();
        {
            let s = store.lock().unwrap();
            assert_eq!(s.meta(LAST_SEEN).unwrap().as_deref(), Some("puuid-a"));
            assert_eq!(s.meta(OWNER_STAMP).unwrap().as_deref(), Some(stamp_a.as_str()));
            assert_eq!(s.meta(LOGIN_VERIFIED).unwrap().as_deref(), Some("puuid-a"));
        }

        // wrote_client_login（keep_verified_if_same = false）即使同一個 puuid 也清掉 verified_login，但不重寫標記
        owner.set_owner(&store, dir.path(), Some("puuid-a"), false);
        assert!(!owner.is_verified_for("puuid-a"));
        assert_eq!(std::fs::read_to_string(dir.path().join(OWNER_STAMP_FILE)).unwrap(), stamp_a);
        assert_eq!(store.lock().unwrap().meta(LOGIN_VERIFIED).unwrap(), None);

        // 換另一個帳號時，在同一次寫入一起清掉 verified、更新 last_seen 與換新 stamp
        owner.set_verified(&store, Some("puuid-a"));
        owner.set_owner(&store, dir.path(), Some("puuid-b"), true);
        assert!(!owner.is_verified_for("puuid-a"));
        assert!(!owner.is_verified_for("puuid-b"));
        assert!(!owner.state().owner_unknown);
        assert_eq!(owner.state().last_seen.as_deref(), Some("puuid-b"));
        let stamp_b = std::fs::read_to_string(dir.path().join(OWNER_STAMP_FILE)).unwrap();
        assert_ne!(stamp_a, stamp_b);
        {
            let s = store.lock().unwrap();
            assert_eq!(s.meta(LAST_SEEN).unwrap().as_deref(), Some("puuid-b"));
            assert_eq!(s.meta(OWNER_STAMP).unwrap().as_deref(), Some(stamp_b.as_str()));
            assert_eq!(s.meta(LOGIN_VERIFIED).unwrap(), None);
        }
    }

    #[test]
    fn login_owner_load_handles_stamp_mismatch_and_restore_clear() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        let owner = {
            let s = store.lock().unwrap();
            LoginOwner::load(&s, dir.path()).unwrap()
        };
        owner.set_owner(&store, dir.path(), Some("puuid-a"), true);
        owner.set_verified(&store, Some("puuid-a"));

        // 標記對不上時當成未知，並清掉資料庫裡的 LOGIN_VERIFIED
        std::fs::write(dir.path().join(OWNER_STAMP_FILE), "stale-stamp").unwrap();
        let reloaded = {
            let s = store.lock().unwrap();
            LoginOwner::load(&s, dir.path()).unwrap()
        };
        assert!(reloaded.state().owner_unknown, "a stamp that does not match makes the owner unknown");
        assert!(!reloaded.is_verified_for("puuid-a"));
        assert_eq!(store.lock().unwrap().meta(LOGIN_VERIFIED).unwrap(), None);

        // 即使標記檔寫失敗，仍更新資料庫與記憶體（不再未知、不重複寫）
        std::fs::remove_file(dir.path().join(OWNER_STAMP_FILE)).unwrap();
        std::fs::create_dir(dir.path().join(OWNER_STAMP_FILE)).unwrap();
        reloaded.set_owner(&store, dir.path(), Some("puuid-a"), true);
        assert!(!reloaded.state().owner_unknown, "seeing the owner again makes it known");
        assert_eq!(store.lock().unwrap().meta(LAST_SEEN).unwrap().as_deref(), Some("puuid-a"));

        // clear_verified_after_restore 在拿著 store 鎖時清記憶體，不會自鎖
        reloaded.set_verified(&store, Some("puuid-a"));
        assert!(reloaded.is_verified_for("puuid-a"));
        {
            let s = store.lock().unwrap();
            LoginOwner::clear_verified_in(&s).unwrap();
            reloaded.clear_verified_after_restore(&s);
        }
        assert!(!reloaded.is_verified_for("puuid-a"));
    }
}
