// Riot Client 與 LoL 客戶端（LCU）的正式實作。
// 端點與欄位以 2026-11-01 在這台電腦上的唯讀實測為準：
//   Riot Client  /player-session-lifecycle/v1/session → puuid、loginState、userInfo.acct.game_name/tag_line、
//                userInfo.region.id、userInfo.preferred_username；/rso-auth/v1/session → type == "authenticated"
//   LCU          /lol-gameflow/v1/gameflow-phase、/lol-ranked/v1/current-ranked-stats → queueMap.RANKED_SOLO_5x5／RANKED_FLEX_SR
//                （未定級時 tier 是空字串、division 是 "NA"）；/lol-summoner/v1/current-summoner → puuid（核對 LCU 的資料是誰的）
//   帳號狀態     等級、錢包、英雄、造型、榮譽、停權與限制、行為警告
// 切帳機制（換 RiotGamesPrivateSettings.yaml、只需關 RiotClientServices）來自 LeagueSwitcher 的實測紀錄，實驗程式在 examples/spike0.rs。
use std::collections::HashSet;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::Value;

use super::system::{ProcessInfo, process_age, process_path, processes, terminate};
use crate::model::{Decay, GameBan, Penalty, RankValue, TIERS};
use crate::platform::{
    AccountStatus, ChatLimit, ClientState, Clock, FromLeague, Identity, LEAGUE_NOT_RUNNING, LeaguePatch,
    LeagueSettings, LeagueState, NO_LEAGUE_LOCKFILE, PatchError, RankedStats, RiotPlatform, SettingsKind, SettingsRead,
    SystemClock, VoiceSettings, Wallet, Warnings,
};

const RIOT_SERVICES: &str = "RiotClientServices.exe";
/// Riot Client 與 LoL 客戶端有畫面的程序。不含 crash handler：它們沒有視窗，關掉客戶端後也可能留著
const RIOT_UI_PROCS: [&str; 3] = ["Riot Client.exe", "RiotClientUx.exe", "RiotClientUxRender.exe"];
const LEAGUE_UI_PROCS: [&str; 3] = ["LeagueClient.exe", "LeagueClientUx.exe", "LeagueClientUxRender.exe"];
const RIOT_PROCS: [&str; 5] =
    [RIOT_SERVICES, RIOT_UI_PROCS[0], RIOT_UI_PROCS[1], RIOT_UI_PROCS[2], "RiotClientCrashHandler.exe"];
const LEAGUE_CLIENT_PROCS: [&str; 4] =
    [LEAGUE_UI_PROCS[0], LEAGUE_UI_PROCS[1], LEAGUE_UI_PROCS[2], "LeagueCrashHandler64.exe"];
/// 背景服務跑超過這麼久、還是沒有任何視窗，才當成只剩背景服務（剛啟動的客戶端幾秒內就會出視窗）
const BACKGROUND_AFTER: Duration = Duration::from_secs(20);
/// 帳號的隊伍語音設定
const VOICE_ACCOUNT: &str = "/lol-settings/v2/account/LCUPreferences/lol-premade-voice";
const LEAGUE_GAME: &str = "League of Legends.exe";
const SETTINGS_FILE: &str = "PersistedSettings.json";
const OTHER_GAMES: [(&str, &str); 2] = [("VALORANT-Win64-Shipping.exe", "VALORANT"), ("LoR.exe", "符文大地傳說")];

const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

struct Lock {
    port: u16,
    password: String,
}

/// 當機留下的登入狀態暫存檔（寫到一半）。裡面是登入狀態，啟動時刪掉
pub fn clean_login_tmp(session_path: &Path) {
    let _ = std::fs::remove_file(session_path.with_extension("yaml.lam-tmp"));
}

/// 登入狀態檔能不能在客戶端重開後自動登入：要有 ssid，而且 cookie 標成 persistent，或檔裡有 refresh_token。
/// 沒勾「保持登入」的檔通常沒有這些，不能拿來蓋掉可用的快速登入
fn yaml_can_auto_login(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("refresh_token:") {
        return true;
    }
    let mut ssid = false;
    let mut persistent = false;
    for line in lower.lines() {
        let trimmed = line.trim().trim_start_matches('-').trim();
        if trimmed.starts_with("name:") && trimmed.contains("ssid") {
            ssid = true;
        }
        if ssid && trimmed.starts_with("persistent:") && trimmed.contains("true") {
            persistent = true;
        }
        if trimmed.starts_with("name:") && !trimmed.contains("ssid") && ssid && !persistent {
            ssid = false;
        }
    }
    persistent
}

fn read_lockfile(path: &Path) -> Option<Lock> {
    let text = std::fs::read_to_string(path).ok()?;
    let parts: Vec<&str> = text.trim().split(':').collect();
    if parts.len() < 5 {
        return None;
    }
    Some(Lock { port: parts[2].parse().ok()?, password: parts[3].to_string() })
}

pub struct WinRiot {
    agent: ureq::Agent,
    riot_dir: PathBuf,
    /// 上次看到執行中的 RiotClientServices.exe 在哪；關掉客戶端之後啟動時用
    known_exe: Mutex<Option<PathBuf>>,
}

impl Default for WinRiot {
    fn default() -> Self {
        // 只連 127.0.0.1 上 Riot 自簽憑證的本機 API，所以關掉憑證驗證
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .disable_verification(true)
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(3)))
            // 只連本機：使用者設了 HTTP(S)_PROXY 也不能把 127.0.0.1 的請求送去 proxy
            .proxy(None)
            .build()
            .into();
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
        WinRiot { agent, riot_dir: local.join("Riot Games").join("Riot Client"), known_exe: Mutex::new(None) }
    }
}

fn installs() -> Option<Value> {
    let base = std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
    let text = std::fs::read_to_string(base.join("Riot Games").join("RiotClientInstalls.json")).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

fn running(names: &[&str]) -> Vec<u32> {
    processes().into_iter().filter(|p| names.iter().any(|n| p.name.eq_ignore_ascii_case(n))).map(|p| p.pid).collect()
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter().try_fold(v, |v, k| v.get(k))?.as_str().filter(|s| !s.is_empty())
}

impl WinRiot {
    fn get(&self, lock: &Lock, path: &str) -> Result<(u16, Value), String> {
        let auth = base64::engine::general_purpose::STANDARD.encode(format!("riot:{}", lock.password));
        let mut res = self
            .agent
            .get(&format!("https://127.0.0.1:{}{path}", lock.port))
            .header("Authorization", &format!("Basic {auth}"))
            .call()
            .map_err(|e| e.to_string())?;
        let status = res.status().as_u16();
        let body = res.body_mut().read_to_string().map_err(|e| e.to_string())?;
        Ok((status, serde_json::from_str(&body).unwrap_or(Value::Null)))
    }

    fn post(&self, lock: &Lock, path: &str) -> Result<u16, String> {
        let auth = base64::engine::general_purpose::STANDARD.encode(format!("riot:{}", lock.password));
        let res = self
            .agent
            .post(&format!("https://127.0.0.1:{}{path}", lock.port))
            .header("Authorization", &format!("Basic {auth}"))
            .send_empty()
            .map_err(|e| e.to_string())?;
        Ok(res.status().as_u16())
    }

    fn patch(&self, lock: &Lock, path: &str, body: &Value) -> Result<u16, String> {
        let auth = base64::engine::general_purpose::STANDARD.encode(format!("riot:{}", lock.password));
        let res = self
            .agent
            .patch(&format!("https://127.0.0.1:{}{path}", lock.port))
            .header("Authorization", &format!("Basic {auth}"))
            .send_json(body)
            .map_err(|e| e.to_string())?;
        Ok(res.status().as_u16())
    }

    /// LCU 目前登入的是誰（puuid）
    fn summoner(&self, lock: &Lock) -> Result<String, String> {
        match self.get(lock, "/lol-summoner/v1/current-summoner")? {
            (200, v) => summoner_puuid(&v),
            (s, _) => Err(format!("讀不到召喚師資料：回應 {s}")),
        }
    }

    fn riot_lock(&self) -> Option<Lock> {
        read_lockfile(&self.riot_dir.join("Config").join("lockfile"))
    }

    fn session_path(&self) -> PathBuf {
        self.riot_dir.join("Data").join("RiotGamesPrivateSettings.yaml")
    }

    /// LoL 可能的安裝位置，依序：執行中的 LeagueClientUx、RiotClientInstalls.json、預設位置
    fn league_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        for pid in running(&["LeagueClientUx.exe", "LeagueClient.exe"]) {
            if let Some(dir) = process_path(pid).and_then(|p| p.parent().map(Path::to_path_buf)) {
                dirs.push(dir);
            }
        }
        if let Some(Value::Object(map)) = installs().and_then(|v| v.get("associated_client").cloned()) {
            dirs.extend(map.keys().map(PathBuf::from));
        }
        dirs.push(PathBuf::from(r"C:\Riot Games\League of Legends"));
        dirs
    }

    /// LCU 的 lockfile：優先從執行中的 LeagueClientUx 找安裝位置
    fn league_lock(&self) -> Option<Lock> {
        self.league_dirs().iter().find_map(|d| read_lockfile(&d.join("lockfile")))
    }

    /// 依序找：執行中的程序、上次看到的位置、RiotClientInstalls.json、預設安裝位置。
    fn client_exe(&self) -> Result<PathBuf, String> {
        let mut known = self.known_exe.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(p) = running(&["RiotClientServices.exe"]).into_iter().find_map(process_path) {
            *known = Some(p.clone());
            return Ok(p);
        }
        let from_installs: Vec<PathBuf> = installs()
            .map(|v| ["rc_default", "rc_live"].iter().filter_map(|k| v.get(*k)?.as_str().map(PathBuf::from)).collect())
            .unwrap_or_default();
        let candidates = known
            .iter()
            .cloned()
            .chain(from_installs)
            .chain([PathBuf::from(r"C:\Riot Games\Riot Client\RiotClientServices.exe")]);
        let mut tried = Vec::new();
        for p in candidates {
            if p.exists() {
                return Ok(p);
            }
            tried.push(p.display().to_string());
        }
        Err(format!("找不到 Riot Client（找過 {}），請先安裝並開啟一次 Riot Client", tried.join("、")))
    }

    fn launch(&self) -> Result<(), String> {
        let exe = self.client_exe()?;
        Command::new(&exe)
            .args(["--launch-product=league_of_legends", "--launch-patchline=live"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("{}：{e}", exe.display()))
    }
}

/// 客戶端「開始遊戲」按鈕走的本機 API（swagger 沒列）
const LAUNCH_LEAGUE: &str = "/product-launcher/v1/products/league_of_legends/patchlines/live";
/// LoL 的更新狀態（patch-proxy 外掛，swagger 沒列；欄位與 state 的值見 `/help` 的 ProductPatchlineStatus、PatchProxyState）
const LEAGUE_PATCH: &str = "/patch-proxy/v2/patch-states/products/league_of_legends/patchlines/live";
/// LoL 在 product registry 的更新紀錄：`user_cancelled_patching` 是使用者取消了更新（實機只看過 false）
const LEAGUE_REGISTRY: &str = "/rnet-product-registry/v4/patch-states/products/league_of_legends/patchlines/live";

/// 判讀 LoL 的更新狀態。讀不到、看不懂的一律當成不用更新：開 LoL 失敗就照原本的錯誤回報，不會卡在等更新
fn league_patch(status: u16, v: &Value) -> LeaguePatch {
    if status != 200 {
        return LeaguePatch::Ready;
    }
    let launchable = v.get("launchable").and_then(Value::as_bool) == Some(true);
    match v.get("state").and_then(Value::as_str).unwrap_or("") {
        "Updating" | "CheckingForUpdate" | "DependencyUpdate" | "Repairing" => {
            let progress = v.get("progress");
            let percent = progress
                .and_then(|p| p.get("overallProgress"))
                .and_then(Value::as_f64)
                .filter(|p| p.is_finite())
                .map(|p| p.clamp(0.0, 100.0) as u8);
            let remaining_secs = progress
                .and_then(|p| p.get("totalTimeRemainingMs"))
                .and_then(Value::as_u64)
                .filter(|ms| *ms > 0)
                .map(|ms| ms.div_ceil(1000));
            let done_bytes = progress.and_then(|p| p.get("totalBytesDone")).and_then(Value::as_u64);
            LeaguePatch::Updating { percent, remaining_secs, done_bytes }
        }
        "OutOfDate" => LeaguePatch::Waiting,
        // 暫停的是不影響開 LoL 的背景更新：照常開
        "Paused" if launchable => LeaguePatch::Ready,
        "Paused" => LeaguePatch::Paused,
        "NeedsRepair" => LeaguePatch::Stuck("LoL 需要修復，請在 Riot Client 修復".into()),
        "NotInstalled" => LeaguePatch::Stuck("Riot Client 說 LoL 沒有安裝".into()),
        "StatusError" => {
            let detail = str_at(v, &["error", "message"]).map(|m| format!("（{m}）")).unwrap_or_default();
            LeaguePatch::Stuck(format!("LoL 更新出錯{detail}，請到 Riot Client 看看"))
        }
        _ => LeaguePatch::Ready,
    }
}

const WALLET: &str = "/lol-inventory/v1/wallet?currencyTypes=%5B%22RP%22%2C%22lol_blue_essence%22%5D";

/// champions-minimal 裡的正式英雄（id 大於 0、不是別的模式用的英雄複本）
struct PrimeChampions {
    /// 全部正式英雄的 id，不管有沒有擁有
    ids: HashSet<i64>,
    owned: u32,
}

/// 2026-07 起每個帳號都有一批「經典」英雄複本（實測 id 60001 起、名字跟正式英雄一樣），帶 `relatedPrimeContentId`
/// 指向正式英雄，連同它們的「經典 X」造型自動擁有；正式英雄這欄是空字串，舊版客戶端沒有這欄也當正式英雄。
/// 這欄變成字串以外的東西時當成複本：寧可少算，也不要讓複本悄悄算回來。
fn prime_champions(v: &Value) -> Result<PrimeChampions, String> {
    let list = v.as_array().ok_or("英雄清單格式不對")?;
    let primes: Vec<&Value> = list
        .iter()
        .filter(|c| c["id"].as_i64().is_some_and(|id| id > 0))
        .filter(|c| match &c["relatedPrimeContentId"] {
            Value::Null => true,
            Value::String(s) => s.is_empty(),
            _ => false,
        })
        .collect();
    Ok(PrimeChampions {
        ids: primes.iter().filter_map(|c| c["id"].as_i64()).collect(),
        owned: primes.iter().filter(|c| c["ownership"]["owned"] == true).count() as u32,
    })
}

/// 造型數：正式英雄的非預設造型裡，已擁有的加上戰利品裡有永久造型的（英雄沒擁有的也算；碎片 `SKIN_RENTAL` 不算）。
/// 都以 skins-minimal 為準：炫彩不在這個清單裡、「經典」英雄複本的造型被英雄篩掉，
/// 戰利品裡的造型要在清單裡找得到、而且還沒擁有才算，同一個造型有好幾份或已擁有都不重算。
/// 客戶端收藏頁的數字含大部分「經典」造型，跟這裡對不上是正常的。
fn count_skins(skins: &Value, primes: &HashSet<i64>, loot: &Value) -> Result<u32, String> {
    let skins = skins.as_array().ok_or("造型清單格式不對")?;
    let loot = loot.as_array().ok_or("戰利品清單格式不對")?;
    let in_loot: HashSet<i64> = loot
        .iter()
        .filter(|l| l["type"] == "SKIN" && l["count"].as_i64().is_some_and(|n| n > 0))
        .filter_map(|l| l["storeItemId"].as_i64())
        .collect();
    let counted = skins
        .iter()
        .filter(|s| s["isBase"] == false && s["championId"].as_i64().is_some_and(|c| primes.contains(&c)))
        .filter(|s| s["ownership"]["owned"] == true || s["id"].as_i64().is_some_and(|id| in_loot.contains(&id)))
        .count();
    Ok(counted as u32)
}

/// 插件回「沒有這筆」是 404 RPC_ERROR（實測 "Not found"、"Restrictions not enabled"）；
/// 插件還沒載入時路徑不存在，是 404 RESOURCE_NOT_FOUND，要當成讀取失敗讓背景重試，不能當成沒有限制。
fn plugin_says_none(status: u16, v: &Value) -> bool {
    status == 404 && v["errorCode"] == "RPC_ERROR"
}

fn field_i64(v: &Value, field: &str) -> Result<i64, String> {
    v[field].as_i64().ok_or_else(|| format!("缺少 {field}"))
}

/// 排位限制。200 的形狀照 LCU 型別 LolLeaverBusterRankedRestrictionInfo：剩 0 場就是沒有限制。
fn ranked_restriction(status: u16, v: &Value) -> Result<bool, String> {
    match status {
        200 => Ok(field_i64(v, "punishedGamesRemaining")? > 0),
        _ if plugin_says_none(status, v) => Ok(false),
        s => Err(format!("回應 {s}")),
    }
}

/// 聊天限制。200 的形狀照 LCU 型別 LolPlayerBehaviorRestrictionNotification：到期時間（還沒到才有）與剩餘場數
/// （大於 0 才有；實測按時間算的限制 `gamesRemaining` 是 -1），兩個都沒有就是沒有限制。
fn chat_limit(status: u16, v: &Value, now_ms: i64) -> Result<ChatLimit, String> {
    match status {
        200 => {
            let games = field_i64(v, "gamesRemaining")?;
            let until = field_i64(v, "expirationMillis")?;
            Ok(ChatLimit {
                until: Some(until).filter(|t| *t > now_ms),
                games: u32::try_from(games).ok().filter(|n| *n > 0),
            })
        }
        _ if plugin_says_none(status, v) => Ok(ChatLimit::default()),
        s => Err(format!("回應 {s}")),
    }
}

/// 警告卡帶的處罰（LoL 的卡才算，同 `warning_kinds`）。只是補充說明，形狀不對的略過、不當成讀取失敗。
/// 還沒上線的處罰類型（實測有 `_DARK_LAUNCH` 結尾的）不列
fn penalties(status: u16, v: &Value) -> Vec<Penalty> {
    let Some(cards) = v.as_object().filter(|_| status == 200) else { return Vec::new() };
    let level = |p: &Value, key: &str| p["context"][key].as_str().and_then(|s| s.parse().ok());
    cards
        .values()
        .filter(|c| c["product"].as_str().is_none_or(|p| p == "league_of_legends"))
        .flat_map(|c| {
            let category = c["data"]["transgressionCategory"].as_str().map(str::to_string);
            c["data"]["penalties"].as_array().into_iter().flatten().filter_map(move |p| {
                let kind = p["penaltyType"].as_str().filter(|k| !k.ends_with("_DARK_LAUNCH"))?;
                let at = p["penaltyTimestamp"].as_i64();
                let lasts = p["penaltyDurationMillis"].as_i64().filter(|d| *d > 0);
                Some(Penalty {
                    kind: kind.to_string(),
                    category: category.clone(),
                    at,
                    until: at.zip(lasts).map(|(at, d)| at.saturating_add(d)),
                    permanent: p["isPermanent"] == true,
                    games: p["redemptionsRequired"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|r| r["redemptionCountRequired"].as_u64())
                        .filter_map(|n| u32::try_from(n).ok())
                        .max(),
                    level: level(p, "level"),
                    prev_level: level(p, "prevLevel"),
                })
            })
        })
        .collect()
}

/// reform-cards 是「卡片 id → 卡片」的物件；取 LoL 的每張卡的違規類別。
/// 行為系統是整個 Riot 帳號共用的，別的遊戲的卡不算。
fn warning_kinds(status: u16, v: &Value) -> Result<Vec<String>, String> {
    match status {
        204 => Ok(Vec::new()),
        _ if plugin_says_none(status, v) => Ok(Vec::new()),
        200 => {
            let cards = v.as_object().ok_or("警告卡格式不對")?;
            Ok(cards
                .values()
                .filter(|c| c["product"].as_str().is_none_or(|p| p == "league_of_legends"))
                .map(|c| c["data"]["transgressionCategory"].as_str().unwrap_or("UNKNOWN").to_string())
                .collect())
        }
        s => Err(format!("回應 {s}")),
    }
}

/// LCU 回報的登入者（`/lol-summoner/v1/current-summoner` 的 puuid）。沒有這個欄位就核對不了是誰的資料，當成讀取失敗
fn summoner_puuid(summoner: &Value) -> Result<String, String> {
    summoner["puuid"]
        .as_str()
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "讀不到 LoL 目前登入的是誰（召喚師資料沒有 puuid）".to_string())
}

fn number<T: TryFrom<i64>>(v: &Value, field: &str) -> Result<T, String> {
    v[field].as_i64().and_then(|n| T::try_from(n).ok()).ok_or_else(|| format!("缺少 {field}"))
}

/// 只有 LCU 明確回未定級（tier 是空字串、NONE 或 UNRANKED）才算未定級；缺佇列或缺欄位是讀取異常，
/// 回 Err 讓同步保留舊牌位，不把讀不到誤當成未定級蓋掉。
fn parse_queue(map: &Value, queue: &str) -> Result<Option<RankValue>, String> {
    let entry = map.get(queue).filter(|e| e.is_object()).ok_or_else(|| format!("排位資料缺少 {queue}"))?;
    let tier = entry.get("tier").and_then(Value::as_str).ok_or_else(|| format!("{queue} 缺少 tier"))?.to_uppercase();
    if tier.is_empty() || tier == "NONE" || tier == "UNRANKED" {
        return Ok(None);
    }
    if !TIERS.contains(&tier.as_str()) {
        return Err(format!("無法辨識的牌位 {tier}"));
    }
    let division = entry
        .get("division")
        .and_then(Value::as_str)
        .filter(|d| ["I", "II", "III", "IV"].contains(d))
        .filter(|_| !matches!(tier.as_str(), "MASTER" | "GRANDMASTER" | "CHALLENGER"))
        .map(str::to_string);
    // 超出範圍、負數、小數都不是正常的 LP，不截斷成看似合理的數字
    let lp = entry
        .get("leaguePoints")
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
        .filter(|n| *n >= 0)
        .ok_or_else(|| format!("{queue} 的 LP 數值不對"))?;
    // 勝敗場只是附帶的：缺欄位或數字不對就留空，不讓牌位跟著讀不到
    let count = |key: &str| entry.get(key).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
    let decay = decay_of(&tier, entry);
    Ok(Some(RankValue { tier, division, lp, wins: count("wins"), losses: count("losses"), decay }))
}

/// 別人的牌位。敗場一律回 0、`warnings` 是空的（2026-12-29 台服實機），先拿掉，免得當成真的
fn others_ranks(mut v: Value) -> Result<RankedStats, String> {
    let map = v.get_mut("queueMap").and_then(Value::as_object_mut).ok_or("排位資料缺少 queueMap")?;
    for queue in map.values_mut().filter_map(Value::as_object_mut) {
        queue.remove("losses");
        queue.remove("warnings");
    }
    let map = &v["queueMap"];
    Ok(RankedStats { solo: parse_queue(map, "RANKED_SOLO_5x5"), flex: parse_queue(map, "RANKED_FLEX_SR") })
}

/// 還有幾天開始扣分（`warnings.daysUntilDecay`）。鑽石以上才會衰退；負數是不會扣；缺這個數字是還沒載入
fn decay_of(tier: &str, entry: &Value) -> Decay {
    if !matches!(tier, "DIAMOND" | "MASTER" | "GRANDMASTER" | "CHALLENGER") {
        return Decay::None;
    }
    match entry["warnings"]["daysUntilDecay"].as_i64() {
        Some(n) => u32::try_from(n).map_or(Decay::None, Decay::Days),
        None => Decay::Unread,
    }
}

/// 帳號資訊裡還在生效的 LoL 停權。`userinfo` 回應的 `userInfo` 是包在字串裡的 JSON。
/// `ban.restrictions` 也列聊天、排位限制和別的遊戲的，只認 LoL 的停權；好幾筆取最久的，永久最久
fn league_ban(v: &Value, puuid: &str, now_ms: i64) -> Result<Option<GameBan>, String> {
    let info: Value = match &v["userInfo"] {
        Value::String(s) => serde_json::from_str(s).map_err(|_| "帳號資訊格式不對")?,
        other => other.clone(),
    };
    if info["sub"].as_str() != Some(puuid) {
        return Err("帳號資訊不是這個帳號的".into());
    }
    let mut ban: Option<GameBan> = None;
    for r in info["ban"]["restrictions"].as_array().into_iter().flatten() {
        if r["scope"] != "lol" {
            continue;
        }
        let until = match r["type"].as_str() {
            Some("PERMANENT_BAN") => None,
            Some("TIME_BAN") => match r["dat"]["expirationMillis"].as_i64() {
                Some(t) if t > now_ms => Some(t),
                _ => continue,
            },
            _ => continue,
        };
        ban = Some(GameBan { until: ban.map_or(until, |b| b.until.zip(until).map(|(a, b)| a.max(b))) });
    }
    Ok(ban)
}

impl RiotPlatform for WinRiot {
    fn client_state(&self) -> ClientState {
        let procs = processes();
        let named = |p: &ProcessInfo, names: &[&str]| names.iter().any(|n| p.name.eq_ignore_ascii_case(n));
        let Some(services) = procs.iter().find(|p| named(p, &[RIOT_SERVICES])) else { return ClientState::NotRunning };
        // 讀不到登入者時：沒有任何視窗、背景服務又跑了一陣子，是只剩背景服務；否則是啟動中（S33）
        let starting = || {
            let windowless = !procs.iter().any(|p| named(p, &RIOT_UI_PROCS) || named(p, &LEAGUE_UI_PROCS));
            if windowless && process_age(services.pid).is_some_and(|age| age >= BACKGROUND_AFTER) {
                ClientState::Background
            } else {
                ClientState::Starting
            }
        };
        let Some(lock) = self.riot_lock() else { return starting() };
        let session = match self.get(&lock, "/player-session-lifecycle/v1/session") {
            Ok((200, v)) => v,
            Ok((401 | 403, _)) => return ClientState::Unknown("本機 API 拒絕授權".into()),
            _ => return starting(),
        };
        // RSO 還沒初始化時回 404，那是「還在開機」而不是錯誤
        let rso = self.get(&lock, "/rso-auth/v1/session");
        let authenticated =
            matches!(&rso, Ok((200, v)) if v.get("type").and_then(Value::as_str) == Some("authenticated"));
        if authenticated && let Some(puuid) = str_at(&session, &["puuid"]) {
            let riot_id = match (
                str_at(&session, &["userInfo", "acct", "game_name"]),
                str_at(&session, &["userInfo", "acct", "tag_line"]),
            ) {
                (Some(name), Some(tag)) => Some(format!("{name}#{tag}")),
                _ => None,
            };
            return ClientState::SignedIn(Identity {
                puuid: puuid.to_string(),
                riot_id,
                region: str_at(&session, &["userInfo", "region", "id"]).map(str::to_string),
                login_name: str_at(&session, &["userInfo", "preferred_username"]).map(str::to_string),
            });
        }
        let rso_ready = matches!(&rso, Ok((status, _)) if *status != 404);
        if session.get("loginState").and_then(Value::as_str) == Some("PendingLoginStrategy") && rso_ready {
            ClientState::NeedsLogin
        } else {
            starting()
        }
    }

    fn game_running(&self) -> bool {
        !running(&[LEAGUE_GAME]).is_empty()
    }

    fn league_state(&self) -> LeagueState {
        // 遊戲本體在跑就一定是對局中，不必問 LCU（遊戲本體是不是還開著另外用 game_running 問）
        if self.game_running() {
            return LeagueState::Phase("InProgress".into());
        }
        if running(&["LeagueClientUx.exe", "LeagueClient.exe"]).is_empty() {
            return LeagueState::NotRunning;
        }
        let Some(lock) = self.league_lock() else { return LeagueState::Unknown(NO_LEAGUE_LOCKFILE.into()) };
        match self.get(&lock, "/lol-gameflow/v1/gameflow-phase") {
            Ok((200, Value::String(phase))) => LeagueState::Phase(phase),
            Ok((status, _)) => LeagueState::Unknown(format!("gameflow 回應 {status}")),
            Err(e) => LeagueState::Unknown(e),
        }
    }

    fn other_riot_game(&self) -> Option<String> {
        let procs = processes();
        OTHER_GAMES
            .iter()
            .find(|(exe, _)| procs.iter().any(|p| p.name.eq_ignore_ascii_case(exe)))
            .map(|(_, name)| name.to_string())
    }

    fn client_installed(&self) -> Result<(), String> {
        self.client_exe().map(|_| ())
    }

    fn shutdown(&self, timeout: Duration) -> Result<(), String> {
        let targets: Vec<&str> = LEAGUE_CLIENT_PROCS.iter().chain(RIOT_PROCS.iter()).copied().collect();
        for pid in running(&LEAGUE_CLIENT_PROCS) {
            terminate(pid);
        }
        // 先請 Riot Client 自己結束（跟在它的選單按「結束」一樣）：它的介面是內嵌瀏覽器，hCaptcha 也跑在裡面，
        // 每次都硬砍可能讓它的瀏覽器資料寫不完整。實機（2026-11-03）正常結束約 6 秒；給它最多 10 秒，沒結束的再強制結束。
        let start = Instant::now();
        let graceful = self
            .riot_lock()
            .is_some_and(|lock| matches!(self.post(&lock, "/process-control/v1/process/quit"), Ok(s) if s < 300));
        let kill_from = if graceful { start + Duration::from_secs(10).min(timeout / 2 + timeout / 4) } else { start };
        let deadline = start + timeout;
        loop {
            let left: Vec<String> = processes()
                .into_iter()
                .filter(|p| targets.iter().any(|n| p.name.eq_ignore_ascii_case(n)))
                .map(|p| p.name)
                .collect();
            if left.is_empty() {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(format!("仍有程序沒有結束：{}", left.join("、")));
            }
            // 每一輪都重砍：結束途中 Riot Client 可能又叫起新的子程序，只砍一次會留下來（2026-11-03 實機：Riot Client.exe 撐過 10 秒）
            if Instant::now() >= kill_from {
                for pid in running(&targets) {
                    terminate(pid);
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn read_session(&self) -> Result<Option<Vec<u8>>, String> {
        match std::fs::read(self.session_path()) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn session_modified_at(&self) -> Option<i64> {
        let modified = std::fs::metadata(self.session_path()).ok()?.modified().ok()?;
        i64::try_from(modified.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis()).ok()
    }

    fn session_can_auto_login(&self) -> bool {
        let Ok(bytes) = std::fs::read(self.session_path()) else { return false };
        let Ok(text) = std::str::from_utf8(&bytes) else { return false };
        yaml_can_auto_login(text)
    }

    fn clean_session_leftovers(&self) {
        clean_login_tmp(&self.session_path());
    }

    fn write_session(&self, blob: Option<&[u8]>) -> Result<(), String> {
        let path = self.session_path();
        match blob {
            None => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            },
            Some(b) => {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                }
                let tmp = path.with_extension("yaml.lam-tmp");
                std::fs::write(&tmp, b).map_err(|e| e.to_string())?;
                std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
            }
        }
    }

    fn launch_league(&self) -> Result<(), String> {
        self.launch()
    }

    fn open_league(&self) -> Result<(), String> {
        // 客戶端「開始遊戲」按鈕走的本機 API（swagger 沒列，但實測 1 秒內開出 LoL）。只靠啟動參數的話，
        // 還原登入狀態後 LoL 不會自己開。剛登入時它會回 200 卻不理會，所以要等 LoL 真的出現，沒出現就重送。
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if !running(&LEAGUE_CLIENT_PROCS).is_empty() {
                return Ok(());
            }
            // 每次送之前都看一次：開啟請求會讓暫停的更新接著跑（實測），使用者途中按了暫停也不能蓋掉。
            // 正在更新、要使用者處理的也不送，交給呼叫端
            let before = self.league_patch();
            if matches!(before, LeaguePatch::Paused | LeaguePatch::Updating { .. } | LeaguePatch::Stuck(_)) {
                return Err("LoL 正在更新或暫停中，Riot Client 不讓開".into());
            }
            // LoL 要更新：424，Riot Client 同時排進優先更新（實機 2026-11-18），交給呼叫端等更新。
            // 剛開的客戶端頭幾秒也會回 424、更新狀態還讀不到（實機 2026-11-15：連續 20 秒，之後照常開出 LoL）：那就照舊重送
            if let Some(lock) = self.riot_lock()
                && let Ok(424) = self.post(&lock, LAUNCH_LEAGUE)
                && (before != LeaguePatch::Ready || self.league_patch() != LeaguePatch::Ready)
            {
                return Err("LoL 要先更新，Riot Client 不讓開".into());
            }
            for _ in 0..6 {
                std::thread::sleep(Duration::from_millis(500));
                if !running(&LEAGUE_CLIENT_PROCS).is_empty() {
                    return Ok(());
                }
            }
        }
        Err("30 秒內 LoL 沒有開起來".into())
    }

    fn league_patch(&self) -> LeaguePatch {
        let Some(lock) = self.riot_lock() else { return LeaguePatch::Ready };
        let patch = match self.get(&lock, LEAGUE_PATCH) {
            Ok((status, v)) => league_patch(status, &v),
            Err(_) => LeaguePatch::Ready,
        };
        // 沒在跑的更新再問 product registry 是不是使用者取消的；讀不到就當成不是
        let cancelled = || matches!(self.get(&lock, LEAGUE_REGISTRY), Ok((200, v)) if v.get("user_cancelled_patching") == Some(&Value::Bool(true)));
        if patch == LeaguePatch::Waiting && cancelled() { LeaguePatch::Cancelled } else { patch }
    }

    fn show_league(&self) -> Result<(), String> {
        if running(&["LeagueClientUx.exe", "LeagueClient.exe"]).is_empty() {
            return Err(LEAGUE_NOT_RUNNING.into());
        }
        let lock = self.league_lock().ok_or(NO_LEAGUE_LOCKFILE)?;
        match self.post(&lock, "/riotclient/ux-show")? {
            s if s < 300 => Ok(()),
            s => Err(format!("LoL 回應 {s}")),
        }
    }

    fn ranked_stats(&self) -> Result<FromLeague<RankedStats>, String> {
        if running(&["LeagueClientUx.exe", "LeagueClient.exe"]).is_empty() {
            return Err(LEAGUE_NOT_RUNNING.into());
        }
        let lock = self.league_lock().ok_or(NO_LEAGUE_LOCKFILE)?;
        // 排位資料本身不帶是誰的：前後各問一次 LCU 的登入者，兩次一樣才收（中間切了帳號，新的 LoL 是另一份 lockfile，
        // 舊的連線問不到；同一份 lockfile 換人的話前後兩次對不上）
        let before = self.summoner(&lock)?;
        let (status, v) = self.get(&lock, "/lol-ranked/v1/current-ranked-stats")?;
        if status != 200 {
            return Err(format!("排位資料回應 {status}"));
        }
        let map = v.get("queueMap").ok_or("排位資料缺少 queueMap")?;
        let data = RankedStats { solo: parse_queue(map, "RANKED_SOLO_5x5"), flex: parse_queue(map, "RANKED_FLEX_SR") };
        if self.summoner(&lock)? != before {
            return Err("讀取途中 LoL 換了登入的帳號".into());
        }
        Ok(FromLeague { puuid: before, data })
    }

    fn ranked_stats_of(&self, puuid: &str) -> Result<FromLeague<RankedStats>, String> {
        if !crate::rank::safe_puuid(puuid) {
            return Err("帳號識別碼格式不對".into());
        }
        if running(&["LeagueClientUx.exe", "LeagueClient.exe"]).is_empty() {
            return Err(LEAGUE_NOT_RUNNING.into());
        }
        let lock = self.league_lock().ok_or(NO_LEAGUE_LOCKFILE)?;
        // 跟自己的牌位一樣：前後各問一次 LCU 登入者，兩次一樣才收。呼叫端再核對這個 puuid 就是 Riot Client 登入的那個
        let before = self.summoner(&lock)?;
        let path = format!("/lol-ranked/v1/ranked-stats/{}", crate::rank::encode_puuid(puuid));
        let data = match self.get(&lock, &path)? {
            (200, v) => {
                if let Some(found) = v.get("puuid").and_then(Value::as_str)
                    && found != puuid
                {
                    return Err("排位資料不是這個帳號的".into());
                }
                others_ranks(v)?
            }
            (s, _) => return Err(format!("排位資料回應 {s}")),
        };
        if self.summoner(&lock)? != before {
            return Err("讀取途中 LoL 換了登入的帳號".into());
        }
        Ok(FromLeague { puuid: before, data })
    }

    fn login_banned(&self) -> bool {
        if running(&["LeagueClientUx.exe", "LeagueClient.exe"]).is_empty() {
            return false;
        }
        let Some(lock) = self.league_lock() else { return false };
        // 實測（2026-11-25，永久停權的帳號）：登入階段被 Riot 擋下，LoL 的登入工作階段不存在，
        // current-summoner 回 404「You are not logged in.」，active-ban 卻是 200 true
        matches!(self.get(&lock, "/lol-summoner/v1/current-summoner"), Ok((404, _)))
            && matches!(self.get(&lock, "/lol-player-behavior/v1/active-ban"), Ok((200, Value::Bool(true))))
    }

    fn riot_ban(&self, puuid: &str) -> Result<Option<GameBan>, String> {
        let lock = self.riot_lock().ok_or("找不到 Riot Client 的 lockfile")?;
        match self.get(&lock, "/rso-auth/v1/authorization/userinfo")? {
            (200, v) => league_ban(&v, puuid, SystemClock.now_ms()),
            (s, _) => Err(format!("帳號資訊回應 {s}")),
        }
    }

    fn account_status(&self) -> Result<FromLeague<AccountStatus>, String> {
        if running(&["LeagueClientUx.exe", "LeagueClient.exe"]).is_empty() {
            return Err(LEAGUE_NOT_RUNNING.into());
        }
        let lock = self.league_lock().ok_or(NO_LEAGUE_LOCKFILE)?;
        let ok = |path: &str| match self.get(&lock, path)? {
            (200, v) => Ok(v),
            (s, _) => Err(format!("回應 {s}")),
        };
        // 召喚師讀不到代表 LoL 還沒載入完，整份當失敗（背景會重試）
        let summoner = ok("/lol-summoner/v1/current-summoner").map_err(|e| format!("讀不到召喚師資料：{e}"))?;
        let puuid = summoner_puuid(&summoner)?;
        let sid = summoner["summonerId"].as_u64().ok_or("讀不到 summonerId")?;
        let inventory = |what: &str| format!("/lol-champions/v1/inventories/{sid}/{what}");
        // 造型要靠正式英雄清單篩掉「經典」複本，英雄清單讀不到時造型也一起當失敗（背景會重試，期間沿用舊值）
        let primes =
            ok(&inventory("champions-minimal")).and_then(|v| prime_champions(&v)).map_err(|e| format!("英雄清單：{e}"));
        let skins = |primes: &PrimeChampions| {
            let list = ok(&inventory("skins-minimal")).map_err(|e| format!("造型清單：{e}"))?;
            let loot = ok("/lol-loot/v1/player-loot").map_err(|e| format!("戰利品：{e}"))?;
            count_skins(&list, &primes.ids, &loot)
        };
        let data = AccountStatus {
            level: number(&summoner, "summonerLevel"),
            wallet: ok(WALLET)
                .and_then(|v| Ok(Wallet { blue_essence: number(&v, "lol_blue_essence")?, rp: number(&v, "RP")? })),
            champions: primes.as_ref().map(|p| p.owned).map_err(Clone::clone),
            skins: primes.as_ref().map_err(Clone::clone).and_then(skins),
            honor_level: ok("/lol-honor-v2/v1/profile").and_then(|v| number(&v, "honorLevel")),
            banned: ok("/lol-player-behavior/v1/active-ban").and_then(|v| v.as_bool().ok_or("格式不對".into())),
            chat: self
                .get(&lock, "/lol-player-behavior/v1/chat-restriction")
                .and_then(|(s, v)| chat_limit(s, &v, SystemClock.now_ms())),
            ranked_restricted: self
                .get(&lock, "/lol-leaver-buster/v1/ranked-restriction")
                .and_then(|(s, v)| ranked_restriction(s, &v)),
            warnings: self
                .get(&lock, "/lol-player-behavior/v3/reform-cards")
                .and_then(|(s, v)| Ok(Warnings { kinds: warning_kinds(s, &v)?, penalties: penalties(s, &v) })),
        };
        // 讀完再問一次登入者：讀到一半切了帳號，後面幾項就是別人的
        if self.summoner(&lock)? != puuid {
            return Err("讀取途中 LoL 換了登入的帳號".into());
        }
        Ok(FromLeague { puuid, data })
    }

    fn default_persisted_settings(&self) -> Option<PathBuf> {
        self.league_dirs().into_iter().map(|d| d.join("Config")).find(|c| c.is_dir()).map(|c| c.join(SETTINGS_FILE))
    }

    fn running_persisted_settings(&self) -> Option<PathBuf> {
        running(&["LeagueClientUx.exe", "LeagueClient.exe"])
            .into_iter()
            .filter_map(|pid| Some(process_path(pid)?.parent()?.join("Config").join(SETTINGS_FILE)))
            .find(|p| p.is_file())
    }

    fn game_settings(&self) -> Result<SettingsRead, String> {
        if running(&["LeagueClientUx.exe", "LeagueClient.exe"]).is_empty() {
            return Err(LEAGUE_NOT_RUNNING.into());
        }
        let Some(lock) = self.league_lock() else { return Ok(SettingsRead::Starting) };
        // 剛開的 LoL：先是連線被拒（或還是上一次留下的 lockfile），接著召喚師回 404（2026-11-20 實測）
        let puuid = match self.get(&lock, "/lol-summoner/v1/current-summoner") {
            Ok((200, v)) => summoner_puuid(&v)?,
            Ok(_) | Err(_) => return Ok(SettingsRead::Starting),
        };
        let ready = matches!(self.get(&lock, "/lol-game-settings/v1/ready")?, (200, Value::Bool(true)));
        if !ready {
            return Ok(SettingsRead::Loading { puuid });
        }
        let read = |path: &str| match self.get(&lock, path)? {
            (200, v) if v.is_object() => Ok(v),
            (s, _) => Err(format!("讀不到 LoL 的設定：回應 {s}")),
        };
        let data = LeagueSettings {
            game: read("/lol-game-settings/v1/game-settings")?,
            input: read("/lol-game-settings/v1/input-settings")?,
        };
        // 讀完再問一次登入者：讀到一半換了人，設定就是別人的
        if self.summoner(&lock)? != puuid {
            return Err("讀取途中 LoL 換了登入的帳號".into());
        }
        Ok(SettingsRead::Loaded(FromLeague { puuid, data }))
    }

    fn patch_game_settings(&self, puuid: &str, kind: SettingsKind, body: &Value) -> Result<(), PatchError> {
        let lock = self.league_lock().ok_or_else(|| PatchError::NotSent(NO_LEAGUE_LOCKFILE.into()))?;
        // 舊的 lockfile 可能還留著（實測 Riot Client 重開後會殘留到新的 LoL 起來）：寫之前先核對登入者
        if self.summoner(&lock).map_err(PatchError::NotSent)? != puuid {
            return Err(PatchError::NotSent("LoL 登入的不是這個帳號".into()));
        }
        let path = match kind {
            SettingsKind::Game => "/lol-game-settings/v1/game-settings",
            SettingsKind::Input => "/lol-game-settings/v1/input-settings",
        };
        // 連線層的錯（逾時、斷線）分不出 LoL 收到了沒有
        let status = self.patch(&lock, path, body).map_err(PatchError::Unconfirmed)?;
        if status >= 300 {
            return Err(PatchError::NotSent(format!("LoL 回應 {status}")));
        }
        match self.summoner(&lock) {
            Ok(p) if p == puuid => Ok(()),
            Ok(_) => Err(PatchError::Unconfirmed("寫入途中 LoL 換了登入的帳號".into())),
            Err(e) => Err(PatchError::Unconfirmed(e)),
        }
    }

    fn voice_settings(&self) -> Result<FromLeague<VoiceSettings>, String> {
        let lock = self.league_lock().ok_or(NO_LEAGUE_LOCKFILE)?;
        let puuid = self.summoner(&lock)?;
        // 剛寫過語音設定時偶爾會有一次讀不到（2026-12-28 實測）：隔一下再讀
        let read = |path: &str| {
            for wait in [0, 200, 400] {
                std::thread::sleep(Duration::from_millis(wait));
                match self.get(&lock, path) {
                    Ok((200, v)) if v.is_object() => return v,
                    // 帳號從沒存過語音設定
                    Ok((404, _)) if path == VOICE_ACCOUNT => return Value::Null,
                    _ => {}
                }
            }
            Value::Null
        };
        let data = crate::platform::voice_settings_from(&read(VOICE_ACCOUNT), &read("/lol-premade-voice/v1/settings"));
        if data.is_empty() {
            return Err("讀不到 LoL 的語音設定".into());
        }
        if self.summoner(&lock)? != puuid {
            return Err("讀取途中 LoL 換了登入的帳號".into());
        }
        Ok(FromLeague { puuid, data })
    }

    fn patch_voice_settings(&self, puuid: &str, changes: &VoiceSettings) -> Result<(), PatchError> {
        let lock = self.league_lock().ok_or_else(|| PatchError::NotSent(NO_LEAGUE_LOCKFILE.into()))?;
        if self.summoner(&lock).map_err(PatchError::NotSent)? != puuid {
            return Err(PatchError::NotSent("LoL 登入的不是這個帳號".into()));
        }
        // 實測只送要改的項目，帳號裡其他項目會留著；直接 PATCH 正在用的那份回 405
        let body = serde_json::json!({ "schemaVersion": 1, "data": changes });
        let status = self.patch(&lock, VOICE_ACCOUNT, &body).map_err(PatchError::Unconfirmed)?;
        if status >= 300 {
            return Err(PatchError::NotSent(format!("LoL 回應 {status}")));
        }
        match self.summoner(&lock) {
            Ok(p) if p == puuid => Ok(()),
            Ok(_) => Err(PatchError::Unconfirmed("寫入途中 LoL 換了登入的帳號".into())),
            Err(e) => Err(PatchError::Unconfirmed(e)),
        }
    }

    fn reload_game_settings(&self, puuid: &str) -> Result<(), PatchError> {
        let lock = self.league_lock().ok_or_else(|| PatchError::NotSent(NO_LEAGUE_LOCKFILE.into()))?;
        if self.summoner(&lock).map_err(PatchError::NotSent)? != puuid {
            return Err(PatchError::NotSent("LoL 登入的不是這個帳號".into()));
        }
        // 實測回 204 時記憶體已經換好（2026-11-21，三次都是回應後第一次讀就是新值）
        let status = self.post(&lock, "/lol-game-settings/v1/reload-post-game").map_err(PatchError::Unconfirmed)?;
        if status >= 300 {
            return Err(PatchError::NotSent(format!("LoL 回應 {status}")));
        }
        match self.summoner(&lock) {
            Ok(p) if p == puuid => Ok(()),
            Ok(_) => Err(PatchError::Unconfirmed("重讀途中 LoL 換了登入的帳號".into())),
            Err(e) => Err(PatchError::Unconfirmed(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 欄位照 2026-11-18 實機更新途中讀到的回應（數字是合成的）
    #[test]
    fn league_patch_reads_the_patch_proxy_state() {
        let updating = json!({
            "error": null, "launchable": false, "previousState": "Updating", "state": "Updating",
            "progress": { "overallProgress": 82.78, "phase": "update", "totalTimeRemainingMs": 31_000 },
            "newInstallSizeBytes": 52_000_000_000_u64
        });
        assert_eq!(
            league_patch(200, &updating),
            LeaguePatch::Updating { percent: Some(82), remaining_secs: Some(31), done_bytes: None }
        );
        // 剛開始還算不出剩多久（0）、進度不像數字：照樣是更新中，只是不顯示
        let early =
            json!({ "state": "CheckingForUpdate", "progress": { "overallProgress": "?", "totalTimeRemainingMs": 0 } });
        assert_eq!(
            league_patch(200, &early),
            LeaguePatch::Updating { percent: None, remaining_secs: None, done_bytes: None }
        );
        let over = json!({ "state": "Repairing", "progress": { "overallProgress": 140.0, "totalTimeRemainingMs": 1, "totalBytesDone": 7 } });
        assert_eq!(
            league_patch(200, &over),
            LeaguePatch::Updating { percent: Some(100), remaining_secs: Some(1), done_bytes: Some(7) }
        );

        assert_eq!(league_patch(200, &json!({ "state": "Paused", "launchable": false })), LeaguePatch::Paused);
        assert_eq!(league_patch(200, &json!({ "state": "Paused", "launchable": true })), LeaguePatch::Ready);
        assert_eq!(league_patch(200, &json!({ "state": "OutOfDate", "launchable": false })), LeaguePatch::Waiting);
        assert_eq!(league_patch(200, &json!({ "state": "UpToDate", "launchable": true })), LeaguePatch::Ready);

        let error = json!({ "state": "StatusError", "error": { "code": 3, "message": "NotEnoughDiskSpace" } });
        assert!(matches!(league_patch(200, &error), LeaguePatch::Stuck(m) if m.contains("NotEnoughDiskSpace")));
        assert!(
            matches!(league_patch(200, &json!({ "state": "NeedsRepair" })), LeaguePatch::Stuck(m) if m.contains("修復"))
        );
        assert!(matches!(league_patch(200, &json!({ "state": "NotInstalled" })), LeaguePatch::Stuck(_)));

        // 讀不到、看不懂：當成不用更新，開 LoL 失敗照原本的錯誤回報，不會卡在等更新
        assert_eq!(league_patch(404, &json!({ "errorCode": "RESOURCE_NOT_FOUND" })), LeaguePatch::Ready);
        assert_eq!(league_patch(200, &json!({ "state": "Unknown" })), LeaguePatch::Ready);
        assert_eq!(league_patch(200, &Value::Null), LeaguePatch::Ready);
    }

    #[test]
    fn queue_parsing_handles_unranked_apex_and_divisions() {
        let map = json!({
            "RANKED_SOLO_5x5": { "tier": "GOLD", "division": "III", "leaguePoints": 41, "wins": 4, "losses": 3 },
            "RANKED_FLEX_SR": { "tier": "", "division": "NA", "leaguePoints": 0 },
            "APEX": { "tier": "MASTER", "division": "NA", "leaguePoints": 120 },
            "ODD": { "tier": "WOOD", "division": "I", "leaguePoints": 1 },
        });
        assert_eq!(
            parse_queue(&map, "RANKED_SOLO_5x5"),
            Ok(Some(RankValue {
                tier: "GOLD".into(),
                division: Some("III".into()),
                lp: 41,
                wins: Some(4),
                losses: Some(3),
                decay: Decay::None
            }))
        );
        assert_eq!(parse_queue(&map, "RANKED_FLEX_SR"), Ok(None));
        assert_eq!(
            parse_queue(&map, "APEX"),
            Ok(Some(RankValue { tier: "MASTER".into(), lp: 120, decay: Decay::Unread, ..Default::default() }))
        );
        assert!(parse_queue(&map, "ODD").is_err());
    }

    #[test]
    fn another_accounts_rank_has_no_losses_or_decay() {
        let read = others_ranks(json!({ "queueMap": {
            "RANKED_SOLO_5x5": { "tier": "DIAMOND", "division": "IV", "leaguePoints": 12, "wins": 133, "losses": 0,
                                 "warnings": { "daysUntilDecay": -1 } },
            "RANKED_FLEX_SR": { "tier": "", "division": "NA", "leaguePoints": 0, "wins": 0, "losses": 0 },
        } }))
        .unwrap();
        let solo = read.solo.unwrap().unwrap();
        assert_eq!((solo.lp, solo.wins, solo.losses, solo.decay), (12, Some(133), None, Decay::Unread));
        assert_eq!(read.flex, Ok(None));
        assert!(others_ranks(json!({ "errorCode": "RPC_ERROR" })).is_err());
    }

    #[test]
    fn decay_is_read_only_where_a_rank_can_decay() {
        let days = |tier: &str, n: Value| decay_of(tier, &json!({ "warnings": { "daysUntilDecay": n } }));
        assert_eq!(days("DIAMOND", json!(9)), Decay::Days(9));
        assert_eq!(days("MASTER", json!(0)), Decay::Days(0), "already losing LP");
        assert_eq!(days("CHALLENGER", json!(-1)), Decay::None);
        assert_eq!(days("EMERALD", json!(9)), Decay::None);
        assert_eq!(decay_of("DIAMOND", &json!({ "warnings": null })), Decay::Unread, "not loaded yet");
    }

    #[test]
    fn a_league_ban_is_read_from_the_riot_client_account_info() {
        let read = |list: Value| {
            let info = json!({ "sub": "p", "ban": { "restrictions": list } }).to_string();
            league_ban(&json!({ "userInfo": info }), "p", 1000)
        };
        let timed =
            |scope: &str, t: i64| json!({ "type": "TIME_BAN", "scope": scope, "dat": { "expirationMillis": t } });
        assert_eq!(read(json!([])), Ok(None));
        assert_eq!(read(json!([timed("lol", 5000)])), Ok(Some(GameBan { until: Some(5000) })));
        assert_eq!(read(json!([timed("lol", 900)])), Ok(None), "over");
        assert_eq!(read(json!([timed("valorant", 5000)])), Ok(None), "another game");
        assert_eq!(read(json!([{ "type": "TEXT_CHAT_RESTRICTION", "scope": "lol" }])), Ok(None), "can still play");
        assert_eq!(read(json!([timed("lol", 5000), timed("lol", 3000)])), Ok(Some(GameBan { until: Some(5000) })));
        let permanent = json!({ "type": "PERMANENT_BAN", "scope": "lol" });
        assert_eq!(read(json!([permanent, timed("lol", 5000)])), Ok(Some(GameBan { until: None })));
        assert!(league_ban(&json!({ "userInfo": "{\"sub\":\"other\"}" }), "p", 1000).is_err());
        assert!(league_ban(&json!({}), "p", 1000).is_err());
    }

    #[test]
    fn queue_parsing_does_not_turn_missing_or_odd_data_into_unranked_or_a_truncated_lp() {
        // 缺佇列、缺 tier、queueMap 不是物件：讀取異常，不是未定級（同步會保留舊牌位）
        let map = json!({ "NO_TIER": { "division": "I", "leaguePoints": 3 }, "NOT_OBJECT": 5 });
        assert!(parse_queue(&map, "RANKED_SOLO_5x5").is_err());
        assert!(parse_queue(&map, "NO_TIER").is_err());
        assert!(parse_queue(&map, "NOT_OBJECT").is_err());
        assert!(parse_queue(&json!([]), "RANKED_SOLO_5x5").is_err());
        // LP 超出 i32、負數、小數、缺少：不截斷（4294967301 as i32 會變成 5）
        for lp in [json!(4_294_967_301_i64), json!(-5), json!(12.5), Value::Null] {
            let map = json!({ "Q": { "tier": "GOLD", "division": "II", "leaguePoints": lp } });
            assert!(parse_queue(&map, "Q").is_err(), "{lp}");
        }
    }

    #[test]
    fn champions_count_owned_prime_champions_not_classic_copies() {
        let champ = |id: i64, owned: bool, prime: Value| json!({ "id": id, "relatedPrimeContentId": prime, "ownership": { "owned": owned } });
        let list = json!([
            champ(-1, true, json!("")), // 「無」那筆
            champ(1, true, json!("")),
            champ(2, false, json!("")),
            { "id": 3, "ownership": { "owned": true } }, // 舊版客戶端沒有 relatedPrimeContentId
            champ(4, true, Value::Null),
            champ(60001, true, json!("0b95894e")), // 經典安妮：正式安妮的複本
            champ(60002, false, json!("1c2d")),
            champ(60003, true, json!(7)), // 格式變了：當成複本，不悄悄算回來
        ]);
        let primes = prime_champions(&list).unwrap();
        assert_eq!(primes.owned, 3);
        assert_eq!(primes.ids, HashSet::from([1, 2, 3, 4]));
        assert!(prime_champions(&json!({})).is_err());
    }

    #[test]
    fn skins_count_owned_prime_skins_plus_permanent_skins_in_loot() {
        let primes = HashSet::from([1, 2]);
        let skin = |id: i64, champ: i64, owned: bool, base: bool| json!({ "id": id, "championId": champ, "isBase": base, "ownership": { "owned": owned } });
        let skins = json!([
            skin(1000, 1, true, true),          // 預設造型
            skin(1002, 1, true, false),         // 已擁有
            skin(2001, 2, true, false),         // 已擁有
            skin(2002, 2, false, false),        // 戰利品有
            skin(2003, 2, false, false),        // 戰利品有兩筆
            skin(2004, 2, false, false),        // 戰利品裡只有碎片
            skin(2005, 2, false, false),        // 戰利品那筆數量 0
            skin(2006, 2, false, false),        // 沒有
            skin(60001301, 60001, true, false), // 經典複本的造型
            skin(60001302, 60001, false, false),
        ]);
        let loot_item =
            |store: i64, kind: &str, count: i64| json!({ "storeItemId": store, "type": kind, "count": count });
        let loot = json!([
            loot_item(2002, "SKIN", 1),
            loot_item(2003, "SKIN", 1),
            loot_item(2003, "SKIN", 2),
            loot_item(1002, "SKIN", 1), // 已擁有，不重算
            loot_item(2004, "SKIN_RENTAL", 1),
            loot_item(2005, "SKIN", 0),
            loot_item(60001302, "SKIN", 1), // 經典複本的造型
            loot_item(2099, "SKIN", 1),     // 清單裡沒有（例如炫彩）
        ]);
        assert_eq!(count_skins(&skins, &primes, &loot), Ok(4));
        assert_eq!(count_skins(&skins, &primes, &json!([])), Ok(2));
        assert!(count_skins(&json!({}), &primes, &loot).is_err());
        assert!(count_skins(&skins, &primes, &json!({})).is_err());
    }

    #[test]
    fn restrictions_read_the_body_and_tell_none_from_not_loaded() {
        // 實測：沒有限制時是插件回的 404 RPC_ERROR；插件還沒載入時路徑不存在，是 404 RESOURCE_NOT_FOUND
        let none = json!({ "errorCode": "RPC_ERROR", "httpStatus": 404, "message": "Restrictions not enabled" });
        let not_loaded =
            json!({ "errorCode": "RESOURCE_NOT_FOUND", "httpStatus": 404, "message": "Invalid URI format" });
        assert_eq!(ranked_restriction(404, &none), Ok(false));
        assert!(ranked_restriction(404, &not_loaded).is_err());
        assert!(ranked_restriction(500, &Value::Null).is_err());
        // 200 照 LCU 型別 LolLeaverBusterRankedRestrictionInfo 判讀：剩 0 場就是沒有限制
        assert_eq!(ranked_restriction(200, &json!({ "punishedGamesRemaining": 0, "needsAck": false })), Ok(false));
        assert_eq!(ranked_restriction(200, &json!({ "punishedGamesRemaining": 5, "needsAck": true })), Ok(true));
        assert!(ranked_restriction(200, &json!({})).is_err());

        // LolPlayerBehaviorRestrictionNotification：還有場數或還沒到期才算限制中
        let now = 1_790_000_000_000_i64;
        let chat = |games: i64, exp: i64| json!({ "id": 1, "gamesRemaining": games, "expirationMillis": exp });
        assert_eq!(chat_limit(404, &none, now), Ok(ChatLimit::default()));
        assert!(chat_limit(404, &not_loaded, now).is_err());
        assert_eq!(chat_limit(200, &chat(0, 0), now).map(|c| c.restricted()), Ok(false));
        assert_eq!(chat_limit(200, &chat(0, now - 1), now).map(|c| c.restricted()), Ok(false));
        assert_eq!(chat_limit(200, &chat(3, 0), now).map(|c| c.restricted()), Ok(true));
        assert_eq!(chat_limit(200, &chat(0, now + 60_000), now).map(|c| c.restricted()), Ok(true));
        assert!(chat_limit(200, &json!({ "id": 1 }), now).is_err());
        // 細節：按時間算的限制 gamesRemaining 是 -1（實測），只有到期時間；按場數算的只有場數
        assert_eq!(
            chat_limit(200, &chat(-1, now + 60_000), now),
            Ok(ChatLimit { until: Some(now + 60_000), games: None })
        );
        assert_eq!(chat_limit(200, &chat(3, 0), now), Ok(ChatLimit { until: None, games: Some(3) }));
    }

    #[test]
    fn warning_cards_yield_their_penalties() {
        // 形狀照實機讀到的卡（數字是合成的）
        let cards = json!({
            "card-1": { "product": "league_of_legends", "data": { "transgressionCategory": "INAPPROPRIATE_TEXT", "penalties": [
                { "context": {}, "isPermanent": false, "penaltyDurationMillis": 604_800_000_i64,
                  "penaltyTimestamp": 1_790_000_000_000_i64, "penaltyType": "TEXT_CHAT_RESTRICTION", "redemptionsRequired": [] },
                { "context": { "level": "2", "prevLevel": "4", "severity": "REPUTATION_LIMIT_2" }, "isPermanent": false,
                  "penaltyDurationMillis": 0, "penaltyTimestamp": 1_790_000_000_000_i64, "penaltyType": "REPUTATION_LIMIT",
                  "redemptionsRequired": [{ "redemptionCountRequired": 10, "redemptionEventType": "REPUTATION_ELIGIBLE_GAME_PLAYED" }] },
                { "context": {}, "isPermanent": false, "penaltyDurationMillis": 604_800_000_i64,
                  "penaltyTimestamp": 1_790_000_000_000_i64, "penaltyType": "REPUTATION_LOCK_DARK_LAUNCH", "redemptionsRequired": [] },
                { "penaltyDurationMillis": 5 },
            ] } },
            "card-2": { "product": "valorant", "data": { "penalties": [{ "penaltyType": "TEXT_CHAT_RESTRICTION" }] } },
            "card-3": { "data": {} },
        });
        let list = penalties(200, &cards);
        assert_eq!(
            list,
            [
                Penalty {
                    kind: "TEXT_CHAT_RESTRICTION".into(),
                    category: Some("INAPPROPRIATE_TEXT".into()),
                    at: Some(1_790_000_000_000),
                    until: Some(1_790_604_800_000),
                    ..Penalty::default()
                },
                Penalty {
                    kind: "REPUTATION_LIMIT".into(),
                    category: Some("INAPPROPRIATE_TEXT".into()),
                    at: Some(1_790_000_000_000),
                    games: Some(10),
                    level: Some(2),
                    prev_level: Some(4),
                    ..Penalty::default()
                },
            ],
            "other products, unreleased kinds and malformed entries are left out"
        );
        assert!(penalties(204, &Value::Null).is_empty());
        assert!(penalties(200, &json!([])).is_empty());
    }

    #[test]
    fn warning_cards_yield_their_categories() {
        let cards = json!({
            "card-1": { "data": { "transgressionCategory": "INAPPROPRIATE_TEXT", "penalties": [] }, "product": "league_of_legends" },
            "card-2": { "data": {} },
            "card-3": { "data": { "transgressionCategory": "INAPPROPRIATE_TEXT" }, "product": "valorant" },
        });
        let mut kinds = warning_kinds(200, &cards).unwrap();
        kinds.sort();
        assert_eq!(kinds, ["INAPPROPRIATE_TEXT", "UNKNOWN"], "other products' cards are not League warnings");
        assert_eq!(warning_kinds(200, &json!({})), Ok(vec![]));
        assert_eq!(warning_kinds(204, &Value::Null), Ok(vec![]));
        assert_eq!(warning_kinds(404, &json!({ "errorCode": "RPC_ERROR" })), Ok(vec![]));
        assert!(warning_kinds(404, &json!({ "errorCode": "RESOURCE_NOT_FOUND" })).is_err());
        assert!(warning_kinds(500, &Value::Null).is_err());
    }

    #[test]
    fn numbers_reject_missing_or_out_of_range_fields() {
        let v = json!({ "summonerLevel": 33, "neg": -1 });
        assert_eq!(number::<u32>(&v, "summonerLevel"), Ok(33));
        assert!(number::<u32>(&v, "neg").is_err());
        assert!(number::<u32>(&v, "missing").is_err());
    }
}
