// 我的遊戲設定：把 LoL 的 Config\PersistedSettings.json（遊戲內設定與快捷鍵）整檔存一份，之後套到目前登入的帳號。
// 套用是把不一樣的項目寫進這個檔，再請 LoL 客戶端重讀（`reload_game_settings`，每場打完它自己也會重讀一次）：
// LCU 管的項目換進記憶體、推上帳號雲端；LCU 沒開放的（開局鎖定視角 `CameraMode`、聊天這類）留在檔案裡給遊戲開局讀。
// 只寫檔不叫重讀沒用：客戶端記憶體裡拿著設定，開局、打完、關 LoL 時都拿它蓋回檔案（實測過）。
// LoL 載入完這個帳號的設定（`ready`）之前不存也不寫：那時檔案可能還是上一個帳號的。
// 存的時候照原樣存位元組（開頭有 BOM），不重新序列化。只存一份，放在 meta（還原備份時 meta 以目前為準，不會被舊備份蓋掉）。
// 檔案位置預設自動找（`RiotPlatform::default_persisted_settings`），使用者可以在設定裡改成別處（meta `PATH_KEY`）。
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::app::{App, AppError, AppResult, ErrorKind, Event, err};
use crate::platform::{
    ClientState, FromLeague, LeagueSettings, LeagueState, PatchError, SettingsKind, SettingsRead, VoiceSettings,
};
use crate::store::Store;
use crate::voice_settings;

const META_KEY: &str = "game_settings";
/// 使用者指定的設定檔完整路徑；沒有就自動找
const PATH_KEY: &str = "persisted_settings_path";
const FILE_NAME: &str = "PersistedSettings.json";
const NOT_FOUND: &str = "找不到 LoL 的設定檔（PersistedSettings.json）：到「設定與備份 → 我的遊戲設定」指定它的位置";

/// 設定檔位置：`custom` 是使用者指定的；`path` 是實際用的（自動也找不到時是 null）
#[derive(Clone, Debug, Serialize)]
pub struct Location {
    pub path: Option<String>,
    pub custom: bool,
    /// 自動找到的位置（給畫面說明「清空就回到這裡」）
    pub detected: Option<String>,
    /// 實際用的位置上有沒有這個檔
    pub exists: bool,
}

fn settings_path(app: &App) -> AppResult<Option<PathBuf>> {
    let custom = app.store().meta(PATH_KEY)?;
    Ok(custom.map(PathBuf::from).or_else(|| app.riot.default_persisted_settings()))
}

pub fn location(app: &App) -> AppResult<Location> {
    let custom = app.store().meta(PATH_KEY)?;
    let detected = app.riot.default_persisted_settings();
    let path = custom.clone().map(PathBuf::from).or_else(|| detected.clone());
    Ok(Location {
        exists: path.as_deref().is_some_and(Path::is_file),
        path: path.map(|p| p.display().to_string()),
        custom: custom.is_some(),
        detected: detected.map(|p| p.display().to_string()),
    })
}

/// 使用者輸入的位置換成設定檔的完整路徑：可以是檔案本身、`Config` 資料夾或 LoL 安裝資料夾
fn resolve(input: &str) -> AppResult<PathBuf> {
    let p = PathBuf::from(input.trim().trim_matches('"'));
    if !p.is_absolute() {
        return err(ErrorKind::BadRequest, "請填完整路徑，例如 D:\\Games\\League of Legends");
    }
    if p.is_file() {
        return Ok(p);
    }
    if p.is_dir() {
        for candidate in [p.join("Config").join(FILE_NAME), p.join(FILE_NAME)] {
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        return err(ErrorKind::BadRequest, format!("這個資料夾裡找不到 {FILE_NAME}（也看了裡面的 Config）"));
    }
    err(ErrorKind::BadRequest, "找不到這個位置")
}

/// 改設定檔位置；null 或空白回到自動找
pub fn set_location(app: &App, input: Option<&str>) -> AppResult<Location> {
    let path = match input.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => Some(resolve(s)?.display().to_string()),
    };
    app.store().set_meta(PATH_KEY, path.as_deref())?;
    location(app)
}

fn read_file(path: &Path) -> AppResult<Vec<u8>> {
    match std::fs::read(path) {
        Ok(b) => Ok(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => err(ErrorKind::Conflict, NOT_FOUND),
        Err(e) => err(ErrorKind::Conflict, format!("讀不到 LoL 的設定檔：{e}")),
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    captured_at: i64,
    /// 擷取時登入的是哪一筆紀錄（沒連結就是 null）；畫面顯示它當時的暱稱
    source_account_id: Option<String>,
    /// PersistedSettings.json 的原始位元組（base64）
    data: String,
    /// 寫過卻沒改成的項目（LoL 寫回來還是原本的值，例如 2026-11-20 實測快捷鍵 `[0]`）：之後套用不再寫、不算不一樣。
    /// 重新存設定時清掉
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    refused: Vec<Refused>,
    /// 隊伍語音設定（見 `voice_settings`）。2026-12-28 以前存的沒有，存的時候讀不到也沒有
    #[serde(default, skip_serializing_if = "Option::is_none")]
    voice: Option<VoiceSettings>,
}

impl Saved {
    /// 套用設定檔時不寫的項目：LoL 不收的；有存語音設定時，按鍵說話的鍵交給語音設定寫
    fn skip(&self, refused: &[Refused]) -> Vec<Refused> {
        let owned = if self.voice.is_some() { voice_settings::owned_keys() } else { Vec::new() };
        refused.iter().cloned().chain(owned).collect()
    }
}

/// 設定裡的一項：哪一份（`game`＝Game.cfg、`input`＝Input.ini、`voice`＝隊伍語音）、區段、名稱
pub(crate) type Refused = (String, String, String);

/// 狀態裡只放摘要，不放檔案本身
#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub captured_at: i64,
    /// 來源紀錄目前的暱稱；沒連結或那筆已經刪掉是 null
    pub source: Option<String>,
    pub source_account_id: Option<String>,
    /// 有沒有存到隊伍語音設定
    pub voice: bool,
}

fn load(store: &Store) -> AppResult<Option<Saved>> {
    Ok(store.meta(META_KEY)?.and_then(|v| serde_json::from_str(&v).ok()))
}

pub fn summary(store: &Store) -> Option<Summary> {
    let saved = load(store).ok().flatten()?;
    let source = saved.source_account_id.as_deref().and_then(|id| store.get(id).ok().flatten()).map(|a| a.nickname);
    Some(Summary {
        captured_at: saved.captured_at,
        source,
        source_account_id: saved.source_account_id,
        voice: saved.voice.is_some(),
    })
}

/// 看起來是 LoL 的設定檔：JSON 物件、有 files 陣列
fn looks_like_settings(data: &[u8]) -> bool {
    let text = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    serde_json::from_slice::<Value>(text).is_ok_and(|v| v.get("files").is_some_and(Value::is_array))
}

/// 設定檔裡某個檔（`Game.cfg`、`Input.ini`）的設定，照 LCU 的形狀排：`{ 區段: { 名稱: "字串值" } }`
fn file_section_values(file: &Value, name: &str) -> Value {
    let mut out = serde_json::Map::new();
    let files = file.get("files").and_then(Value::as_array).into_iter().flatten();
    for f in files.filter(|f| f.get("name").and_then(Value::as_str) == Some(name)) {
        for s in f.get("sections").and_then(Value::as_array).into_iter().flatten() {
            let Some(section) = s.get("name").and_then(Value::as_str) else { continue };
            let entry = out.entry(section).or_insert_with(|| Value::Object(serde_json::Map::new()));
            for kv in s.get("settings").and_then(Value::as_array).into_iter().flatten() {
                if let (Some(k), Some(v), Some(map)) =
                    (kv.get("name").and_then(Value::as_str), kv.get("value"), entry.as_object_mut())
                {
                    map.insert(k.to_string(), v.clone());
                }
            }
        }
    }
    Value::Object(out)
}

/// 存著的設定檔換成要給 LCU 的兩份目標：`Game.cfg` 對 `/lol-game-settings/v1/game-settings`，`Input.ini` 對 `input-settings`
fn targets(data: &[u8]) -> Option<(Value, Value)> {
    let text = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    let file: Value = serde_json::from_slice(text).ok()?;
    file.get("files")?.as_array()?;
    Some((file_section_values(&file, "Game.cfg"), file_section_values(&file, "Input.ini")))
}

/// 已登入、LoL 客戶端開著：這時的設定檔才是目前這個帳號的（客戶端登入時下載過）。回傳登入者與 LoL 的狀態
fn signed_in_with_client(app: &App, what: &str) -> AppResult<(String, LeagueState)> {
    let ClientState::SignedIn(id) = app.riot.client_state() else {
        return err(ErrorKind::Conflict, "Riot Client 目前沒有已登入的帳號");
    };
    let league = app.riot.league_state();
    if matches!(league, LeagueState::NotRunning) {
        return err(
            ErrorKind::Conflict,
            format!("先開啟 LoL 客戶端再{what}（客戶端登入時會從雲端下載這個帳號的設定）"),
        );
    }
    Ok((id.puuid, league))
}

fn nickname_of(app: &App, puuid: &str) -> AppResult<Option<(String, String)>> {
    Ok(app.store().find_by_puuid(puuid)?.map(|a| (a.id, a.nickname)))
}

/// LoL 客戶端記憶體裡、目前登入帳號的設定。LCU 的登入者要是 Riot Client 的這個人（舊的 LoL 還沒關時會對不上），
/// 也要已經載入完這個帳號的設定（實測 LoL 開好後 5–10 秒才載入；在那之前設定檔也還是上一個帳號的）
pub(crate) fn loaded_settings(app: &App, puuid: &str, what: &str) -> AppResult<LeagueSettings> {
    let mismatch = || {
        err(ErrorKind::Conflict, format!("LoL 登入的帳號跟 Riot Client 對不上（可能還在換帳號），等 LoL 開好再{what}"))
    };
    match app.riot.game_settings() {
        Err(e) => err(ErrorKind::Conflict, format!("讀不到 LoL 客戶端的設定，沒有{what}：{e}")),
        Ok(SettingsRead::Starting) => err(ErrorKind::Conflict, format!("LoL 還在開，等幾秒再{what}")),
        Ok(SettingsRead::Loading { puuid: lcu }) if lcu != puuid => mismatch(),
        Ok(SettingsRead::Loading { .. }) => {
            err(ErrorKind::Conflict, format!("LoL 還在載入這個帳號的設定，等幾秒再{what}"))
        }
        Ok(SettingsRead::Loaded(FromLeague { puuid: lcu, .. })) if lcu != puuid => mismatch(),
        Ok(SettingsRead::Loaded(FromLeague { data, .. })) => Ok(data),
    }
}

/// 記下沒改成的項目。存的設定在這中間被換掉（重新存過）就不記：那是別份設定的結果
fn remember_refused(store: &Store, data: &str, refused: Vec<Refused>) -> AppResult<()> {
    let Some(mut saved) = load(store)? else { return Ok(()) };
    if saved.data != data || saved.refused == refused {
        return Ok(());
    }
    saved.refused = refused;
    let json = serde_json::to_string(&saved).map_err(|e| e.to_string())?;
    Ok(store.set_meta(META_KEY, Some(&json))?)
}

/// 把目前登入帳號的設定檔存成「我的遊戲設定」（蓋掉舊的）。整個檔都存（含 LCU 沒開放的區段）
pub fn capture(app: &App) -> AppResult<Summary> {
    let (puuid, _) = signed_in_with_client(app, "存設定")?;
    loaded_settings(app, &puuid, "存設定")?;
    let Some(path) = settings_path(app)? else { return err(ErrorKind::Conflict, NOT_FOUND) };
    let data = read_file(&path)?;
    if !looks_like_settings(&data) {
        return err(ErrorKind::Conflict, "LoL 的設定檔格式看不懂，沒有存");
    }
    let source = nickname_of(app, &puuid)?;
    // 語音設定讀不到不擋存：其他設定照存，畫面說這份沒有語音
    let voice =
        voice_settings::read(app, &puuid).inspect_err(|e| crate::log(&format!("存遊戲設定時讀不到隊伍語音：{e}"))).ok();
    let saved = Saved {
        captured_at: app.now(),
        source_account_id: source.as_ref().map(|(id, _)| id.clone()),
        data: base64::engine::general_purpose::STANDARD.encode(&data),
        refused: Vec::new(),
        voice,
    };
    let json = serde_json::to_string(&saved).map_err(|e| e.to_string())?;
    app.store().set_meta(META_KEY, Some(&json))?;
    settle_reminder(app, Some(&puuid));
    crate::log("已存下我的遊戲設定");
    app.emit(Event::Status);
    Ok(Summary {
        captured_at: saved.captured_at,
        source: source.map(|(_, n)| n),
        source_account_id: saved.source_account_id,
        voice: saved.voice.is_some(),
    })
}

#[derive(Serialize)]
pub struct Applied {
    /// 寫進去的是哪一筆紀錄（沒連結是 null）
    pub target: Option<String>,
    /// 套用前把這個帳號原本的設定備份下來了（見 `restore`）
    pub backed_up: bool,
    /// 真的改到幾項（LoL 寫回設定檔後讀回來確認過）。0 是本來就一樣、什麼都沒做，或全都沒能確認
    pub changed: usize,
    /// LoL 沒收下、還跟存的設定不一樣的項目數（之後套用不再寫，重新存設定才會再試）
    pub refused: usize,
    /// 寫進設定檔、LoL 也重讀了，但等不到它寫回檔案，不知道收下沒有的項數
    pub unconfirmed: usize,
    /// 隊伍語音沒有寫進去的原因（其他設定照樣套用了）；項數已經算在上面
    pub voice_error: Option<String>,
    /// 使用者退出了遊戲、正等重新連線：畫面提醒他可以連回去了
    pub reconnect: bool,
}

/// 套用前的帳號設定備份索引（帳號 id → 備份時間），狀態裡帶這份；內容各存一個 meta（`BACKUP_PREFIX` + id）
const BACKUP_INDEX: &str = "game_settings_backups";
const BACKUP_PREFIX: &str = "game_settings_backup:";

pub fn backups(store: &Store) -> HashMap<String, i64> {
    store.meta(BACKUP_INDEX).ok().flatten().and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default()
}

fn save_backup(store: &Store, account_id: &str, data: &[u8], now: i64) -> AppResult<()> {
    let mut index = backups(store);
    index.insert(account_id.to_string(), now);
    let index = serde_json::to_string(&index).map_err(|e| e.to_string())?;
    let data = base64::engine::general_purpose::STANDARD.encode(data);
    store.atomic(|s| {
        s.set_meta(&format!("{BACKUP_PREFIX}{account_id}"), Some(&data))?;
        AppResult::Ok(s.set_meta(BACKUP_INDEX, Some(&index))?)
    })
}

/// 備份裡的兩份（`{ 區段: { 名稱: 值 } }`）：2026-11-19 到 11-21 的備份是 LCU 的兩份（`{"lcu":{"game":…,"input":…}}`，有型別），其餘是整個設定檔
fn backup_targets(data: &[u8]) -> Option<(Value, Value)> {
    if looks_like_settings(data) {
        return targets(data);
    }
    let v: Value = serde_json::from_slice(data).ok()?;
    let lcu = v.get("lcu")?;
    Some((lcu.get("game")?.clone(), lcu.get("input")?.clone()))
}

/// 永久刪除帳號時一起清掉它的設定備份（在刪除的交易裡呼叫）
pub fn forget(store: &Store, account_id: &str) -> AppResult<()> {
    let mut index = backups(store);
    if index.remove(account_id).is_none() {
        return Ok(());
    }
    store.set_meta(&format!("{BACKUP_PREFIX}{account_id}"), None)?;
    store.set_meta(&voice_settings::backup_key(account_id), None)?;
    let index = serde_json::to_string(&index).map_err(|e| e.to_string())?;
    Ok(store.set_meta(BACKUP_INDEX, Some(&index))?)
}

/// 寫設定前的共同檢查：已登入、客戶端開著、不在對局中。回傳登入者與目前登入的紀錄（id、暱稱；沒連結是 None）
fn writable_target(app: &App, what: &str) -> AppResult<(String, Option<(String, String)>)> {
    let (puuid, league) = signed_in_with_client(app, what)?;
    not_in_game(app, &league, what)?;
    let target = nickname_of(app, &puuid)?;
    Ok((puuid, target))
}

/// 遊戲開著或正在載入時不寫；退出遊戲、等重新連線時可以（見 `write_lock`）
pub(crate) fn not_in_game(app: &App, league: &LeagueState, what: &str) -> AppResult<()> {
    let phase = match league {
        LeagueState::Phase(p) => Some(p.as_str()),
        _ => None,
    };
    match write_lock(phase, app.riot.game_running(), what) {
        Some(why) => err(ErrorKind::Conflict, why),
        None => Ok(()),
    }
}

/// 設定現在不能寫的原因；可以寫是 None。遊戲本體開起來時讀設定，所以開著、正在載入時寫了這次也讀不到。
/// 使用者退出遊戲、等重新連線（`Reconnect`）時可以寫：重新連線會再開一次遊戲本體。
/// 退出後 LoL 一律進 `Reconnect`（2026-12-27 客戶端紀錄），所以 `InProgress` 而遊戲沒在跑是正在載入。
/// 結算時 LoL 自己會重讀設定檔，不跟它搶著寫。
/// 寫之前用當下讀到的狀態擋（`writable_target`），畫面用背景監看看到的狀態停用選單（`Status::game_settings_lock`）
pub fn write_lock(phase: Option<&str>, game_running: bool, what: &str) -> Option<String> {
    if game_running {
        return Some(format!("遊戲開著，先退出遊戲，{what}後再重新連線"));
    }
    match phase? {
        "GameStart" | "InProgress" => Some(format!("遊戲正在載入，先退出遊戲，{what}後再重新連線")),
        "WaitingForStats" => Some(format!("等待結算，等幾秒再{what}")),
        _ => None,
    }
}

/// 使用者退出了遊戲、等重新連線：寫完設定要提醒他可以連回去了
fn waiting_to_reconnect(app: &App) -> bool {
    matches!(app.riot.league_state(), LeagueState::Phase(p) if p == "Reconnect")
}

/// 設定檔裡的兩個檔，與它們在項目代號裡的寫法（`Refused` 的第一欄）
const FILES: [(&str, &str); 2] = [("game", "Game.cfg"), ("input", "Input.ini")];

/// 設定檔的每一項：(代號 `game`／`input`, 區段, 名稱) → 值
type Entries = BTreeMap<Refused, Value>;

/// `{ 區段: { 名稱: 值 } }` 形狀的兩份（Game.cfg、Input.ini 各一份）攤平成每一項
fn flatten(game: &Value, input: &Value) -> Entries {
    let mut out = Entries::new();
    for ((tag, _), part) in FILES.iter().zip([game, input]) {
        for (section, kv) in part.as_object().into_iter().flatten() {
            for (name, v) in kv.as_object().into_iter().flatten() {
                out.insert(((*tag).to_string(), section.clone(), name.clone()), v.clone());
            }
        }
    }
    out
}

fn entries(data: &[u8]) -> Option<Entries> {
    let (game, input) = targets(data)?;
    Some(flatten(&game, &input))
}

/// 設定檔的兩個字串值算不算一樣：都是數字就差在 5e-5 內算（"0.75" 與 "0.7500"；檔案存到小數第四位，差一格 1e-4 要算不一樣），
/// 其他照字面
fn same_text(a: &Value, b: &Value) -> bool {
    let num = |v: &Value| v.as_str().and_then(|t| t.trim().parse::<f64>().ok());
    match (num(a), num(b)) {
        (Some(x), Some(y)) => (x - y).abs() < 5e-5,
        _ => a == b,
    }
}

/// 要寫進設定檔的：`want` 裡跟 `now` 不一樣的項目。版本號 `CfgVersion` 與商店分頁 `ItemShop` 不帶，`skip`（LoL 不收的）也不帶
fn changes(now: &Entries, want: &Entries, skip: &[Refused]) -> Entries {
    want.iter()
        .filter(|((_, section, name), _)| section != "ItemShop" && name != "CfgVersion")
        .filter(|(k, _)| !skip.contains(k))
        .filter(|(k, v)| !now.get(*k).is_some_and(|n| same_text(n, v)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// 把 `changes` 寫進設定檔（沒有的檔、區段、項目就加上），回傳新檔的位元組：開頭帶 BOM、緊湊格式。
/// 2026-11-21 實測重新序列化的檔 LoL 照收，之後寫回時換回它自己的縮排格式
fn merged_file(data: &[u8], changes: &Entries) -> Option<Vec<u8>> {
    let text = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    let mut file: Value = serde_json::from_slice(text).ok()?;
    let files = file.get_mut("files")?.as_array_mut()?;
    for ((tag, section, name), value) in changes {
        let fname = FILES.iter().find(|(t, _)| t == tag)?.1;
        let f = match files.iter().position(|f| f["name"] == fname) {
            Some(i) => &mut files[i],
            None => {
                files.push(json!({ "name": fname, "sections": [] }));
                files.last_mut()?
            }
        };
        let sections = f.get_mut("sections")?.as_array_mut()?;
        let s = match sections.iter().position(|s| s["name"] == section.as_str()) {
            Some(i) => &mut sections[i],
            None => {
                sections.push(json!({ "name": section, "settings": [] }));
                sections.last_mut()?
            }
        };
        let settings = s.get_mut("settings")?.as_array_mut()?;
        match settings.iter_mut().find(|kv| kv["name"] == name.as_str()) {
            Some(kv) => kv["value"] = value.clone(),
            None => settings.push(json!({ "name": name, "value": value })),
        }
    }
    let body = serde_json::to_vec(&file).ok()?;
    Some([b"\xEF\xBB\xBF".as_slice(), &body].concat())
}

/// LCU 的值照設定檔裡同一項的寫法換成字串：布林 1/0、數字照原本的小數位數（原本沒有小數、值卻有，照 LoL 寫浮點的四位）
fn as_text(v: &Value, like: &str) -> Option<String> {
    match v {
        Value::Bool(b) => Some(if *b { "1" } else { "0" }.to_string()),
        Value::Number(n) => {
            let f = n.as_f64()?;
            let mut places = like.split_once('.').map_or(0, |(_, d)| d.len());
            if places == 0 && f.fract() != 0.0 {
                places = 4;
            }
            Some(format!("{f:.places$}"))
        }
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// 設定檔的每一項，LCU 管得到的換成 LoL 記憶體裡的值：設定檔可能還是助手寫了、LoL 卻沒收下的樣子（請它重讀時沒能確認），
/// 拿那份比對會把沒套上的說成已經一樣。LCU 沒開放的項目讀不到記憶體，只能照檔案。
/// 2026-11-21 實測同步時 281 項 LCU 的值換成字串都跟檔案一樣
fn with_memory(mut now: Entries, memory: &LeagueSettings) -> Entries {
    let memory = flatten(&memory.game, &memory.input);
    for (k, v) in &mut now {
        if let (Some(m), Some(like)) = (memory.get(k), v.as_str())
            && let Some(text) = as_text(m, like)
        {
            *v = Value::String(text);
        }
    }
    now
}

/// 備份裡的每一項。2026-11-19 到 11-21 的備份是 LCU 的兩份（`{"lcu":…}`，有型別），照目前設定檔的寫法換成字串；
/// 設定檔裡沒有的項目換不了，略過
fn backup_entries(data: &[u8], now: &Entries) -> Option<Entries> {
    if looks_like_settings(data) {
        return entries(data);
    }
    let (game, input) = backup_targets(data)?;
    Some(
        flatten(&game, &input)
            .into_iter()
            .filter_map(|(k, v)| {
                let text = as_text(&v, now.get(&k)?.as_str()?)?;
                Some((k, Value::String(text)))
            })
            .collect(),
    )
}

/// 套用前要存的備份：目前的設定檔整份，每一項換成帳號現在真正的值（`now`，LCU 管得到的是記憶體裡的），
/// 但已經是目標值、舊備份裡還有別的值的項目換回舊備份的值：上次套用到一半失敗、或之前套用過的項目，
/// 帳號原本的值只剩在舊備份裡；整份換成目前的樣子，還原就回不去了
fn backup_file(current: &[u8], now: &Entries, want: &Entries, old: Option<&[u8]>) -> Option<Vec<u8>> {
    let in_file = entries(current)?;
    let old = old.and_then(|o| backup_entries(o, now)).unwrap_or_default();
    let mut fix: Entries = now
        .iter()
        .filter(|(k, v)| !in_file.get(*k).is_some_and(|f| same_text(f, v)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (k, w) in want {
        if let (Some(n), Some(o)) = (now.get(k), old.get(k))
            && same_text(n, w)
            && !same_text(n, o)
        {
            fix.insert(k.clone(), o.clone());
        }
    }
    merged_file(current, &fix)
}

/// 某筆紀錄目前的備份：內容（`key` 那個 meta；設定檔是 base64、語音是 JSON）與時間
pub(crate) type BackupEntry = (Option<String>, Option<i64>);

pub(crate) fn backup_entry(store: &Store, id: &str, key: &str) -> AppResult<BackupEntry> {
    Ok((store.meta(key)?, backups(store).get(id).copied()))
}

/// 把備份換回之前那份（之前沒有就刪掉）：套用最後沒寫成時用
pub(crate) fn put_back_backup(store: &Store, id: &str, key: &str, (data, at): BackupEntry) -> AppResult<()> {
    let mut index = backups(store);
    match at {
        Some(t) => index.insert(id.to_string(), t),
        None => index.remove(id),
    };
    let index = serde_json::to_string(&index).map_err(|e| e.to_string())?;
    store.atomic(|s| {
        s.set_meta(key, data.as_deref())?;
        AppResult::Ok(s.set_meta(BACKUP_INDEX, Some(&index))?)
    })
}

/// 先寫到同資料夾的暫存檔再換名：寫到一半當掉、或 LoL 同時在讀，都不會留下或讀到半個檔。換名失敗就維持原檔，不直接覆寫
fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("json.lam-tmp");
    std::fs::write(&tmp, data)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// 套用、還原要寫的設定檔：執行中 LoL 自己的那份（它只重讀自己那份）；找不到才用設定裡的位置
fn write_path(app: &App) -> AppResult<PathBuf> {
    if let Some(p) = app.riot.running_persisted_settings() {
        return Ok(p);
    }
    settings_path(app)?.map_or_else(|| err(ErrorKind::Conflict, NOT_FOUND), Ok)
}

fn conflict(message: String) -> AppError {
    AppError { kind: ErrorKind::Conflict, message }
}

/// 寫完設定檔、LoL 重讀之後的結果
struct Put {
    backed_up: bool,
    /// 寫進設定檔的項數（0 是本來就一樣，什麼都沒做）
    written: usize,
    /// 寫了、LoL 寫回來卻還是原本值的項目（它不收那個值）
    left: Vec<Refused>,
    /// 等不到 LoL 把記憶體寫回檔案，不知道哪些收下了
    unconfirmed: bool,
}

/// LoL 的設定檔與帳號現在真正的值（LCU 管得到的是記憶體裡的）。切帳中、還沒載入完、檔案看不懂都不讀
fn current(app: &App, puuid: &str, what: &str) -> AppResult<(PathBuf, Vec<u8>, Entries)> {
    let path = write_path(app)?;
    if app.job().is_some_and(|j| !j.finished()) {
        return err(ErrorKind::Conflict, format!("切帳進行中，完成後再{what}"));
    }
    let memory = loaded_settings(app, puuid, what)?;
    let file = read_file(&path)?;
    let now = entries(&file)
        .map(|n| with_memory(n, &memory))
        .ok_or_else(|| conflict(format!("LoL 的設定檔格式看不懂，沒有{what}")))?;
    Ok((path, file, now))
}

/// 寫語音設定之後，快捷鍵裡跟寫之前不一樣的項目（原本的值）：按鍵說話的鍵被別的快捷鍵用著時，LoL 會把那個快捷鍵解除。
/// 按鍵說話自己的鍵由語音設定的備份管，不算
fn taken_shortcuts(before: &Entries, now: &Entries) -> Entries {
    let owned = voice_settings::owned_keys();
    before
        .iter()
        .filter(|(k, v)| k.0 == "input" && !owned.contains(k) && !now.get(*k).is_some_and(|n| same_text(n, v)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// 把 `want` 裡不一樣的項目寫進 LoL 的設定檔、請它重讀，再讓它把記憶體寫回檔案、讀回來看哪些沒收下。
/// `backup_for` 是要先備份原本設定的紀錄 id：有要改的項目才備份（已經一樣就不動，不蓋掉較早的備份）。
/// 備份要拿 store 的鎖，不在拿著工作鎖時拿（跟切帳的順序一樣，免得互鎖），所以先備份、再拿工作鎖寫；
/// 最後沒寫成（切帳開始了、開局了、LoL 拒絕…）就把備份換回原本那份。
/// `before` 是寫語音設定之前的值：被語音拿走鍵的快捷鍵，備份要存原本的
#[allow(clippy::too_many_arguments)]
fn put(
    app: &App,
    puuid: &str,
    want: &Entries,
    skip: &[Refused],
    backup_for: Option<&str>,
    before: Option<&Entries>,
    what: &str,
    hint: &str,
) -> AppResult<Put> {
    let (path, first, mut now) = current(app, puuid, what)?;
    let todo = changes(&now, want, skip);
    let taken = before.map(|b| taken_shortcuts(b, &now)).unwrap_or_default();
    if todo.is_empty() && taken.is_empty() {
        return Ok(Put { backed_up: false, written: 0, left: Vec::new(), unconfirmed: false });
    }
    let voice_touched = !taken.is_empty();
    now.extend(taken);
    let previous = match backup_for {
        Some(id) => {
            let store = app.store();
            let previous = backup_entry(&store, id, &format!("{BACKUP_PREFIX}{id}"))?;
            let old = previous.0.as_deref().and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok());
            let backup = backup_file(&first, &now, want, old.as_deref())
                .ok_or_else(|| conflict(format!("LoL 的設定檔格式看不懂，沒有{what}")))?;
            save_backup(&store, id, &backup, app.now())?;
            Some((id, previous))
        }
        None => None,
    };
    if previous.is_some() {
        app.emit(Event::Status);
    }
    let (result, touched) = match put_locked(app, puuid, &path, want, skip, what, hint) {
        Ok(p) => {
            let touched = p.written > 0;
            (Ok(p), touched)
        }
        Err((e, touched)) => (Err(e), touched),
    };
    let touched = touched || voice_touched;
    let backed_up = previous.is_some() && touched;
    if let Some((id, previous)) = previous
        && !touched
    {
        if let Err(e) = put_back_backup(&app.store(), id, &format!("{BACKUP_PREFIX}{id}"), previous) {
            crate::log(&format!("{what}沒寫成，換不回原本的設定備份：{}", e.message));
        }
        app.emit(Event::Status);
    }
    result.map(|p| Put { backed_up, ..p })
}

/// `put` 拿著工作鎖的那段（切帳不會在寫到一半時開始，它會關客戶端）。失敗時另外回報設定可能已經改了沒有
fn put_locked(
    app: &App,
    puuid: &str,
    path: &Path,
    want: &Entries,
    skip: &[Refused],
    what: &str,
    hint: &str,
) -> Result<Put, (AppError, bool)> {
    let untouched = |e: AppError| (e, false);
    let slot = app.job.lock().unwrap_or_else(|p| p.into_inner());
    if slot.as_ref().is_some_and(|(j, _)| !j.finished()) {
        return Err(untouched(conflict(format!("切帳進行中，完成後再{what}"))));
    }
    // 拿到鎖後再確認一次：中間可能開局了、LoL 換了人，或寫過檔
    not_in_game(app, &app.riot.league_state(), what).map_err(untouched)?;
    let memory = loaded_settings(app, puuid, what).map_err(untouched)?;
    let before = read_file(path).map_err(untouched)?;
    let unreadable = || untouched(conflict(format!("LoL 的設定檔格式看不懂，沒有{what}")));
    let now = entries(&before).map(|n| with_memory(n, &memory)).ok_or_else(unreadable)?;
    let todo = changes(&now, want, skip);
    if todo.is_empty() {
        return Ok(Put { backed_up: false, written: 0, left: Vec::new(), unconfirmed: false });
    }
    // 按鍵說話的鍵剛由語音設定換過，LoL 可能還沒寫回檔案：照記憶體的寫，免得重讀時吃到舊的
    let mut write = todo.clone();
    for k in voice_settings::owned_keys().into_iter().filter(|k| skip.contains(k)) {
        if let Some(v) = memory.input.get(&k.1).and_then(|s| s.get(&k.2)) {
            write.insert(k, if v.is_null() { json!("[<Unbound>]") } else { v.clone() });
        }
    }
    let merged = merged_file(&before, &write).ok_or_else(unreadable)?;
    write_atomic(path, &merged).map_err(|e| untouched(conflict(format!("寫不進 LoL 的設定檔，沒有{what}：{e}"))))?;
    match app.riot.reload_game_settings(puuid) {
        Ok(()) => {}
        Err(PatchError::NotSent(e)) => {
            // 換回原本的檔：不然 LoL 之後重讀（每場打完）還是會吃進去
            if let Err(w) = write_atomic(path, &before) {
                crate::log(&format!("{what}失敗後換不回原本的設定檔：{w}"));
            }
            crate::log(&format!("{what}失敗：{e}"));
            return Err(untouched(conflict(format!("LoL 沒有接受，設定沒有改：{e}"))));
        }
        Err(PatchError::Unconfirmed(e)) => {
            crate::log(&format!("{what}：請 LoL 重讀設定後沒能確認：{e}"));
            return Err((conflict(format!("請 LoL 重讀設定後沒能確認結果（{e}），設定可能已經改了{hint}")), true));
        }
    }
    // 重讀完就放掉工作鎖：等 LoL 寫檔不必擋切帳（LoL 關掉時一樣會把記憶體寫回檔案）
    drop(slot);
    Ok(match flushed(app, puuid, path, &merged).as_deref().and_then(entries) {
        Some(after) => Put {
            backed_up: false,
            written: todo.len(),
            left: changes(&after, &todo, &[]).into_keys().collect(),
            unconfirmed: false,
        },
        None => Put { backed_up: false, written: todo.len(), left: Vec::new(), unconfirmed: true },
    })
}

/// 讓 LoL 把記憶體寫回設定檔：送一個不改值的設定（實測 PATCH 後約 0.25 秒寫檔），等檔案變成 LoL 寫的樣子再讀回來。
/// 寫回來的就是它記憶體裡的設定，所以 LCU 沒開放的項目也看得出有沒有收下。讀不到 LoL、或等不到寫檔是 None
fn flushed(app: &App, puuid: &str, path: &Path, written: &[u8]) -> Option<Vec<u8>> {
    let Ok(SettingsRead::Loaded(FromLeague { puuid: lcu, data })) = app.riot.game_settings() else { return None };
    if lcu != puuid {
        return None;
    }
    let (section, (name, value)) =
        data.game.as_object()?.iter().find_map(|(s, kv)| Some((s, kv.as_object()?.iter().next()?)))?;
    let mut kv = serde_json::Map::new();
    kv.insert(name.clone(), value.clone());
    let mut body = serde_json::Map::new();
    body.insert(section.clone(), Value::Object(kv));
    app.riot.patch_game_settings(puuid, SettingsKind::Game, &Value::Object(body)).ok()?;
    let deadline = Instant::now() + app.timing.settings_flush;
    loop {
        // 讀到 LoL 寫到一半的檔會解析失敗：看得懂才算寫好
        if let Ok(now) = std::fs::read(path)
            && now != written
            && looks_like_settings(&now)
        {
            return Some(now);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50).min(app.timing.settings_flush));
    }
}

/// 改到與沒能確認的項數，設定檔與語音合計。`done.left` 要先併入語音沒收下的
fn totals(done: &Put, voice: &voice_settings::Put) -> (usize, usize) {
    let left = done.left.len() - voice.left.len();
    let (changed, unconfirmed) = if done.unconfirmed { (0, done.written) } else { (done.written - left, 0) };
    (changed + voice.changed, unconfirmed + voice.unconfirmed)
}

/// 語音已經寫進去、設定檔才失敗：錯誤訊息要說清楚哪一半已經改了
fn with_voice_note(mut e: AppError, voice: &voice_settings::Put, done: &str) -> AppError {
    if voice.changed + voice.unconfirmed > 0 {
        e.message = format!("{}（隊伍語音設定已經{done}了）", e.message);
    }
    e
}

/// 把「我的遊戲設定」套到目前登入的帳號：不一樣的項目寫進設定檔、請 LoL 客戶端重讀（見檔頭）。
/// 有要改的、而且是已連結的帳號，先把它原本的設定備份下來
pub fn apply(app: &App) -> AppResult<Applied> {
    let Some(saved) = load(&app.store())? else {
        return err(ErrorKind::Conflict, "還沒存過遊戲設定：先登入設定好的帳號，選「存成我的遊戲設定」");
    };
    let broken = || "存著的遊戲設定壞了，請重新存一次".to_string();
    let data = base64::engine::general_purpose::STANDARD.decode(&saved.data).map_err(|_| broken())?;
    let want = entries(&data).ok_or_else(broken)?;
    let (puuid, target) = writable_target(app, "套用設定")?;
    let id = target.as_ref().map(|(id, _)| id.as_str());
    let hint = if id.is_some() { "，可以在「更多」還原上次套用前的設定" } else { "" };
    // 語音先寫：LoL 會把按鍵說話的鍵從別的快捷鍵上拿掉，之後再寫快捷鍵才會是存的樣子
    let before = match &saved.voice {
        Some(_) => Some(current(app, &puuid, "套用設定")?.2),
        None => None,
    };
    let voice = match &saved.voice {
        Some(v) => voice_settings::put(app, &puuid, v, &saved.refused, id, "套用設定")?,
        None => voice_settings::Put::default(),
    };
    let mut done = put(app, &puuid, &want, &saved.skip(&saved.refused), id, before.as_ref(), "套用設定", hint)
        .map_err(|e| with_voice_note(e, &voice, "套用"))?;
    done.backed_up |= voice.backed_up;
    done.left.extend(voice.left.iter().cloned());
    let mut refused = saved.refused.clone();
    refused.extend(done.left.iter().cloned());
    if !done.left.is_empty() {
        // 設定已經改了：記不下來只是下次會再寫一次，不把這次說成失敗
        if let Err(e) = remember_refused(&app.store(), &saved.data, refused.clone()) {
            crate::log(&format!("記不下 LoL 沒接受的設定項目：{}", e.message));
        }
    }
    let (changed, unconfirmed) = totals(&done, &voice);
    if done.written > 0 || changed > 0 || unconfirmed > 0 {
        let mut notes = Vec::new();
        if !done.left.is_empty() {
            notes.push(format!("LoL 沒有接受 {} 項", done.left.len()));
        }
        if unconfirmed > 0 {
            notes.push(format!("{unconfirmed} 項沒能確認"));
        }
        if done.backed_up {
            notes.push("先備份了原本的".to_string());
        }
        let notes = if notes.is_empty() { String::new() } else { format!("，{}", notes.join("，")) };
        crate::log(&format!("已套用我的遊戲設定（{changed} 項{notes}）"));
    }
    settle_reminder(app, Some(&puuid));
    app.emit(Event::Status);
    Ok(Applied {
        target: target.map(|(_, n)| n),
        backed_up: done.backed_up,
        changed,
        refused: refused.len(),
        unconfirmed,
        voice_error: voice.error,
        reconnect: waiting_to_reconnect(app),
    })
}

#[derive(Serialize)]
pub struct Restored {
    pub target: String,
    pub saved_at: i64,
    /// 真的改回去的項數（LoL 寫回設定檔後讀回來確認過）；0 是本來就跟備份一樣，或全都沒能確認
    pub changed: usize,
    /// LoL 沒收下、還跟備份不一樣的項數
    pub refused: usize,
    /// 寫進設定檔、LoL 也重讀了，但等不到它寫回檔案、不知道收下沒有的項數
    pub unconfirmed: usize,
    /// 隊伍語音沒有還原成的原因（其他設定照樣還原了）
    pub voice_error: Option<String>,
    /// 使用者退出了遊戲、正等重新連線：畫面提醒他可以連回去了
    pub reconnect: bool,
}

/// 把目前登入帳號的設定還原成上次套用前備份的那份（跟套用一樣寫設定檔、請 LoL 重讀）
pub fn restore(app: &App) -> AppResult<Restored> {
    let (puuid, target) = writable_target(app, "還原設定")?;
    let Some((id, nickname)) = target else {
        return err(ErrorKind::Conflict, "目前登入的帳號還沒連結到任何紀錄，沒有它的設定備份");
    };
    let voice_backup = voice_settings::backup(app, &id)?;
    let (saved_at, data) = {
        let store = app.store();
        let saved_at = backups(&store).get(&id).copied();
        let data = store.meta(&format!("{BACKUP_PREFIX}{id}"))?;
        (saved_at, data)
    };
    let (Some(saved_at), true) = (saved_at, data.is_some() || voice_backup.is_some()) else {
        return err(ErrorKind::Conflict, format!("「{nickname}」還沒有設定備份（套用我的遊戲設定時才會備份）"));
    };
    let broken = || "設定備份壞了".to_string();
    // 套用時只有語音不一樣的話，沒有設定檔的備份
    let want = match data {
        Some(data) => {
            let data = base64::engine::general_purpose::STANDARD.decode(&data).map_err(|_| broken())?;
            // 11-19 到 11-21 的舊備份有型別，要照目前設定檔的寫法換成字串
            let now = entries(&read_file(&write_path(app)?)?)
                .ok_or_else(|| conflict("LoL 的設定檔格式看不懂，沒有還原設定".to_string()))?;
            backup_entries(&data, &now).ok_or_else(broken)?
        }
        None => Entries::new(),
    };
    let voice = match &voice_backup {
        Some(v) => voice_settings::put(app, &puuid, v, &[], None, "還原設定")?,
        None => voice_settings::Put::default(),
    };
    // 語音還原成功時，按鍵說話的鍵只由語音設定管。語音沒寫回去（失敗或沒能確認）時，設定檔要把原本的鍵寫回去，
    // 不然會停在套用後的鍵
    let voice_held = voice_backup.is_some() && voice.error.is_none() && voice.unconfirmed == 0 && voice.left.is_empty();
    let skip = if voice_held { voice_settings::owned_keys() } else { Vec::new() };
    // 套用時語音先寫，設定檔備份裡的按鍵說話已經是套用後的鍵。原本的鍵在語音備份裡
    let mut want = want;
    if let Some(saved_voice) = voice_backup.as_ref()
        && !voice_held
    {
        overlay_push_to_talk(&mut want, saved_voice);
    }
    let mut done = put(app, &puuid, &want, &skip, None, None, "還原設定", "，可以再按一次還原")
        .map_err(|e| with_voice_note(e, &voice, "還原"))?;
    // LoL 重讀設定檔時按鍵說話仍以語音為準，檔案寫回去也會被換回套用後的鍵，`put` 會把它們算成沒接受。
    // 語音沒還原成，再把語音備份裡的鍵寫進快捷鍵；寫回去的就不再算沒接受
    if voice_backup.is_some() && !voice_held && restore_push_to_talk(app, &puuid, &want, voice_backup.as_ref()) {
        let owned = voice_settings::owned_keys();
        done.left.retain(|k| !owned.contains(k));
    }
    done.left.extend(voice.left.iter().cloned());
    let (changed, unconfirmed) = totals(&done, &voice);
    crate::log(&format!(
        "還原帳號原本的遊戲設定：改回 {changed} 項{}{}",
        if done.left.is_empty() { String::new() } else { format!("，LoL 沒有接受 {} 項", done.left.len()) },
        if unconfirmed > 0 { format!("，{unconfirmed} 項沒能確認") } else { String::new() }
    ));
    // 剛改回自己原本的設定：這次登入不再提醒跟存的不一樣
    settle_reminder(app, Some(&puuid));
    app.emit(Event::Status);
    Ok(Restored {
        target: nickname,
        saved_at,
        changed,
        refused: done.left.len(),
        unconfirmed,
        voice_error: voice.error,
        reconnect: waiting_to_reconnect(app),
    })
}

/// 語音備份裡的按鍵說話，寫成快捷鍵／設定檔用的字串。沒設按鍵的幾種寫法都當成 `[<Unbound>]`
fn shortcut_key(value: &Value) -> Value {
    let unset = value.is_null() || matches!(value.as_str(), Some("" | "[<Unbound>]"));
    if unset { json!("[<Unbound>]") } else { value.clone() }
}

/// 把語音備份裡的按鍵說話蓋回要還原的設定檔項目。設定檔備份是語音套用之後才拍的，裡面是套用後的鍵
fn overlay_push_to_talk(want: &mut Entries, voice: &VoiceSettings) {
    for (voice_name, event) in [("pushToTalkKey", "evtPushToTalk"), ("pushToTalkTeamKey", "evtPushToTalkTeam")] {
        if let Some(v) = voice.get(voice_name) {
            want.insert(("input".to_string(), "GameEvents".to_string(), event.to_string()), shortcut_key(v));
        }
    }
}

/// 語音沒還原成時，把語音備份裡的按鍵說話的鍵寫回快捷鍵。成功回 true。
/// 語音設定仍是套用後的值時，LoL 之後可能再換回去，所以畫面仍報語音錯誤
fn restore_push_to_talk(app: &App, puuid: &str, want: &Entries, voice: Option<&VoiceSettings>) -> bool {
    let mut events = serde_json::Map::new();
    for (voice_name, event) in [("pushToTalkKey", "evtPushToTalk"), ("pushToTalkTeamKey", "evtPushToTalkTeam")] {
        let key = ("input".to_string(), "GameEvents".to_string(), event.to_string());
        let value = voice
            .and_then(|v| v.get(voice_name).cloned())
            .map(|v| shortcut_key(&v))
            .or_else(|| want.get(&key).cloned());
        if let Some(v) = value {
            events.insert(event.to_string(), v);
        }
    }
    if events.is_empty() {
        return false;
    }
    let slot = app.job.lock().unwrap_or_else(|p| p.into_inner());
    if slot.as_ref().is_some_and(|(j, _)| !j.finished()) {
        crate::log("還原設定：切帳進行中，按鍵說話的鍵沒有寫回快捷鍵");
        return false;
    }
    if not_in_game(app, &app.riot.league_state(), "還原設定").is_err()
        || loaded_settings(app, puuid, "還原設定").is_err()
    {
        crate::log("還原設定：現在不能寫快捷鍵，按鍵說話的鍵沒有寫回");
        return false;
    }
    match app.riot.patch_game_settings(puuid, SettingsKind::Input, &json!({ "GameEvents": events })) {
        Ok(()) => true,
        Err(e) => {
            let message = match e {
                PatchError::NotSent(m) | PatchError::Unconfirmed(m) => m,
            };
            crate::log(&format!("還原設定：語音沒還原成，按鍵說話的鍵也沒寫回快捷鍵：{message}"));
            false
        }
    }
}

/// 跟「我的遊戲設定」不一樣的一項
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Difference {
    /// `game`（Game.cfg）、`input`（Input.ini，快捷鍵）或 `voice`（隊伍語音）
    pub file: String,
    pub section: String,
    pub name: String,
    /// 目前登入帳號的值；設定檔裡沒有這項是 null
    pub now: Option<String>,
    pub saved: String,
}

#[derive(Serialize)]
pub struct Differences {
    pub account_id: Option<String>,
    pub items: Vec<Difference>,
}

/// 現在按套用會改掉的項目（跟 `put` 用同一套比對：LoL 不收的、版本號、商店分頁不算）。只讀，不寫任何東西
fn compare(app: &App, puuid: &str, saved: &Saved, memory: &LeagueSettings) -> AppResult<Vec<Difference>> {
    let data = base64::engine::general_purpose::STANDARD.decode(&saved.data).ok();
    let Some(want) = data.as_deref().and_then(entries) else {
        return err(ErrorKind::Conflict, "存著的遊戲設定壞了，請重新存一次");
    };
    let now = entries(&read_file(&write_path(app)?)?)
        .map(|n| with_memory(n, memory))
        .ok_or_else(|| conflict("LoL 的設定檔格式看不懂，沒辦法比對".to_string()))?;
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let mut items: Vec<Difference> = changes(&now, &want, &saved.skip(&saved.refused))
        .into_iter()
        .map(|(key, value)| Difference {
            now: now.get(&key).map(text),
            saved: text(&value),
            file: key.0,
            section: key.1,
            name: key.2,
        })
        .collect();
    // 語音讀不到就只比其他設定
    if let Some(want) = &saved.voice
        && let Ok(now) = voice_settings::read(app, puuid)
    {
        items.extend(voice_settings::changes(&now, want, &saved.refused).into_iter().map(|(name, value)| Difference {
            file: voice_settings::TAG.to_string(),
            section: voice_settings::SECTION.to_string(),
            now: now.get(&name).filter(|v| !v.is_null()).map(text),
            saved: text(&value),
            name,
        }));
    }
    Ok(items)
}

/// 目前登入的帳號跟「我的遊戲設定」差在哪（畫面的差異詳情）。提醒還掛著就順便更新它的項數
pub fn differences(app: &App) -> AppResult<Differences> {
    let round = app.settings_check().round;
    let Some(saved) = load(&app.store())? else {
        return err(ErrorKind::Conflict, "還沒存過遊戲設定，沒有東西可以比對");
    };
    let (puuid, _) = signed_in_with_client(app, "比對設定")?;
    let memory = loaded_settings(app, &puuid, "比對設定")?;
    let items = compare(app, &puuid, &saved, &memory)?;
    let changed = {
        let mut check = app.settings_check();
        match check.differing {
            Some(n) if check.round == round && check.puuid.as_deref() == Some(&puuid) && n != items.len() => {
                check.differing = (!items.is_empty()).then_some(items.len());
                true
            }
            _ => false,
        }
    };
    if changed {
        app.emit(Event::Status);
    }
    Ok(Differences { account_id: nickname_of(app, &puuid)?.map(|(id, _)| id), items })
}

/// 登入後的比對：每次登入（LoL 載入完這個帳號的設定）只比一次，不一樣就在畫面提醒。
/// 只記在記憶體：助手重開後會對目前的登入再比一次
#[derive(Default)]
pub struct LoginCheck {
    /// 這次登入比過了的 puuid；登出、換人、LoL 關掉或切帳中就清掉，下次登入再比
    puuid: Option<String>,
    /// 還沒處理的提醒：不一樣的項數
    differing: Option<usize>,
    /// 設定檔讀不到或看不懂的次數（LoL 正在寫的時候會這樣）：試幾次還不行，這次登入就不比了
    failures: u8,
    /// 存、套用、還原、關掉提醒都加一：比對途中發生這些事，比出來的結果就是舊的、不能用
    round: u64,
}

const CHECK_ATTEMPTS: u8 = 3;

/// 狀態裡的提醒：目前登入的帳號跟「我的遊戲設定」有幾項不一樣
#[derive(Clone, Debug, Serialize)]
pub struct Reminder {
    pub account_id: String,
    pub count: usize,
}

/// 要提醒的項數；`puuid` 是目前登入的人（提醒是別人的就不算）
pub fn reminder(app: &App, puuid: Option<&str>) -> Option<usize> {
    let check = app.settings_check();
    check.differing.filter(|_| puuid.is_some() && check.puuid.as_deref() == puuid)
}

/// 背景監看每 5 秒叫一次。回傳提醒有沒有變（要通知分頁）。
/// 還沒連結紀錄的登入、還沒存過設定時先不算比過：之後連結了、存了再比
pub fn check_login(app: &App, state: &ClientState) -> bool {
    let league_open = app.last_league.lock().unwrap_or_else(|p| p.into_inner()).open;
    let switching = app.job().is_some_and(|j| !j.finished());
    let puuid = match state {
        _ if !league_open || switching => None,
        ClientState::SignedIn(id) => Some(id.puuid.as_str()),
        ClientState::NeedsLogin => None,
        // LoL 還開著，只是暫時讀不到登入的是誰（例如 Riot Client 收進系統匣）：還是同一次登入，不重新比
        _ => return false,
    };
    let (round, dropped) = {
        let mut check = app.settings_check();
        if check.puuid.is_some() && check.puuid.as_deref() == puuid {
            return false;
        }
        let dropped = check.differing.take().is_some();
        check.puuid = None;
        if puuid.is_none() {
            check.failures = 0;
        }
        (check.round, dropped)
    };
    let Some(puuid) = puuid else { return dropped };
    let (saved, linked) = {
        let store = app.store();
        (load(&store).ok().flatten(), store.find_by_puuid(puuid).ok().flatten().is_some())
    };
    let Some(saved) = saved.filter(|_| linked) else { return dropped };
    // LoL 還在開、還在載入這個帳號的設定、或還是上一個人的：下一輪再看
    let Ok(memory) = loaded_settings(app, puuid, "比對設定") else { return dropped };
    let found = compare(app, puuid, &saved, &memory);
    let mut check = app.settings_check();
    if check.round != round {
        return dropped;
    }
    let count = match found {
        Ok(items) => items.len(),
        Err(e) => {
            check.failures += 1;
            if check.failures < CHECK_ATTEMPTS {
                return dropped;
            }
            crate::log(&format!("登入後沒辦法比對我的遊戲設定：{}", e.message));
            0
        }
    };
    check.failures = 0;
    check.puuid = Some(puuid.to_string());
    check.differing = (count > 0).then_some(count);
    dropped || count > 0
}

/// 收掉提醒，到下次登入才再比：使用者按了「這次不用」，或剛存、套用、還原、刪掉設定（`handled` 是那時登入的人）
fn settle_reminder(app: &App, handled: Option<&str>) {
    let mut check = app.settings_check();
    check.round += 1;
    check.differing = None;
    if let Some(puuid) = handled {
        check.puuid = Some(puuid.to_string());
    }
}

pub fn dismiss_reminder(app: &App) {
    settle_reminder(app, None);
    app.emit(Event::Status);
}

pub fn clear(app: &App) -> AppResult<()> {
    app.store().set_meta(META_KEY, None)?;
    settle_reminder(app, None);
    app.emit(Event::Status);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    /// 合成的設定檔（不是任何真帳號的）：值一律是字串，跟 PersistedSettings.json 一樣
    fn file(game: Value, input: Value) -> Vec<u8> {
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
        let body = json!({ "files": [
            { "name": "Game.cfg", "sections": sections(&game) },
            { "name": "Input.ini", "sections": sections(&input) },
        ] });
        [b"\xEF\xBB\xBF".as_slice(), body.to_string().as_bytes()].concat()
    }

    fn key(tag: &str, section: &str, name: &str) -> Refused {
        (tag.to_string(), section.to_string(), name.to_string())
    }

    #[test]
    fn what_league_holds_in_memory_overrides_the_file_for_settings_lcu_exposes() {
        // 設定檔是助手寫了、LoL 卻沒收下的樣子；記憶體裡還是原本的
        let now = entries(&file(
            json!({ "General": { "CursorScale": "0.7500", "EnableX": "1", "Null": "x" }, "Chat": { "Transparency": "0.2" } }),
            json!({ "GameEvents": { "evtX": "[a]" } }),
        ))
        .unwrap();
        let memory = LeagueSettings {
            game: json!({ "General": { "CursorScale": 0.5, "EnableX": false, "Null": null } }),
            input: json!({ "GameEvents": { "evtX": "[q]" } }),
        };
        let now = with_memory(now, &memory);
        assert_eq!(now[&key("game", "General", "CursorScale")], json!("0.5000"), "same decimals as the file");
        assert_eq!(now[&key("game", "General", "EnableX")], json!("0"));
        assert_eq!(now[&key("input", "GameEvents", "evtX")], json!("[q]"));
        // LCU 沒開放的、或記憶體的值換不成字串的，照檔案
        assert_eq!(now[&key("game", "Chat", "Transparency")], json!("0.2"));
        assert_eq!(now[&key("game", "General", "Null")], json!("x"));
    }

    #[test]
    fn numbers_from_league_keep_their_precision_as_text() {
        assert_eq!(as_text(&json!(0.75), "0.5000").as_deref(), Some("0.7500"));
        assert_eq!(as_text(&json!(1920), "1280").as_deref(), Some("1920"));
        // 檔案裡剛好是整數的浮點欄位：0.5 不能變成 "0" 或 "1"
        assert_eq!(as_text(&json!(0.5), "1").as_deref(), Some("0.5000"));
        assert_eq!(as_text(&json!(true), "0").as_deref(), Some("1"));
        assert_eq!(as_text(&json!(null), "0"), None);
    }

    #[test]
    fn backups_from_the_league_client_and_whole_file_backups_both_become_file_values() {
        let now = entries(&file(json!({ "HUD": { "Scale": "0.2500" } }), json!({ "GameEvents": { "evtX": "[w]" } })))
            .unwrap();
        // 11-19 到 11-21 的備份是 LCU 的兩份（有型別）：照目前設定檔的寫法換成字串，檔案裡沒有的項目略過
        let lcu = json!({ "lcu": { "game": { "HUD": { "Scale": 0.5, "Gone": 1 } }, "input": { "GameEvents": { "evtX": "[q]" } } } });
        let got = backup_entries(lcu.to_string().as_bytes(), &now).unwrap();
        assert_eq!(
            got,
            [(key("game", "HUD", "Scale"), json!("0.5000")), (key("input", "GameEvents", "evtX"), json!("[q]"))]
                .into_iter()
                .collect::<Entries>()
        );
        // 其餘的備份是整個設定檔
        let whole = file(json!({ "HUD": { "Scale": "0.7500" } }), json!({}));
        assert_eq!(backup_entries(&whole, &now), entries(&whole));
        assert_eq!(backup_entries(b"not json", &now), None);
    }

    #[test]
    fn only_differing_values_are_written_and_the_version_and_shop_tab_stay() {
        let now = entries(&file(
            json!({ "General": { "CursorScale": "0.5000", "CfgVersion": "16.22", "Same": "0.75" },
                    "ItemShop": { "Tab": "1" } }),
            json!({ "GameEvents": { "evtX": "[q]", "evtTeam": "[<Unbound>]" } }),
        ))
        .unwrap();
        let want = entries(&file(
            json!({ "General": { "CursorScale": "0.7500", "CfgVersion": "15.1", "Same": "0.7500", "CameraMode": "0" },
                    "ItemShop": { "Tab": "2" } }),
            json!({ "GameEvents": { "evtX": "[a]", "evtTeam": "[0]" } }),
        ))
        .unwrap();
        let todo = changes(&now, &want, &[key("input", "GameEvents", "evtTeam")]);
        // 數值相同（0.75 與 0.7500）不寫；檔案裡沒有的項目（CameraMode）要寫；LoL 不收的不寫
        assert_eq!(
            todo.keys().cloned().collect::<Vec<_>>(),
            [
                key("game", "General", "CameraMode"),
                key("game", "General", "CursorScale"),
                key("input", "GameEvents", "evtX")
            ]
        );
    }

    #[test]
    fn changes_are_merged_into_the_file_adding_what_is_missing() {
        let current = file(json!({ "General": { "CursorScale": "0.5000", "Other": "x" } }), json!({}));
        let todo: Entries = [
            (key("game", "General", "CursorScale"), json!("0.7500")),
            (key("game", "General", "CameraMode"), json!("0")),
            (key("game", "Chat", "Transparency"), json!("0.2")),
            (key("input", "GameEvents", "evtX"), json!("[a]")),
        ]
        .into_iter()
        .collect();
        let merged = merged_file(&current, &todo).unwrap();
        assert!(merged.starts_with(b"\xEF\xBB\xBF"), "keeps the BOM LoL writes");
        let got = entries(&merged).unwrap();
        for (k, v) in &todo {
            assert_eq!(got.get(k), Some(v), "{k:?}");
        }
        assert_eq!(got.get(&key("game", "General", "Other")), Some(&json!("x")), "untouched values stay");
        assert_eq!(merged_file(b"not json", &todo), None);
    }

    #[test]
    fn a_backup_keeps_the_original_value_of_items_already_changed_by_an_earlier_apply() {
        // 上次套用到一半：CursorScale 已經是目標值，帳號原本的 0.5000 只剩在舊備份裡
        let current = file(json!({ "General": { "CursorScale": "0.7500", "CameraMode": "2" } }), json!({}));
        let want =
            entries(&file(json!({ "General": { "CursorScale": "0.7500", "CameraMode": "0" } }), json!({}))).unwrap();
        let old = file(json!({ "General": { "CursorScale": "0.5000", "CameraMode": "2" } }), json!({}));
        let now = entries(&current).unwrap();
        let backup = entries(&backup_file(&current, &now, &want, Some(&old)).unwrap()).unwrap();
        assert_eq!(backup[&key("game", "General", "CursorScale")], json!("0.5000"));
        assert_eq!(backup[&key("game", "General", "CameraMode")], json!("2"));
        // 11-19 到 11-21 的舊備份是 LCU 的兩份（有型別）：照設定檔的寫法換成字串
        let lcu_old = json!({ "lcu": { "game": { "General": { "CursorScale": 0.5 } }, "input": {} } }).to_string();
        let backup = entries(&backup_file(&current, &now, &want, Some(lcu_old.as_bytes())).unwrap()).unwrap();
        assert_eq!(backup[&key("game", "General", "CursorScale")], json!("0.5000"));
        // 沒有舊備份：就是目前的樣子
        assert_eq!(entries(&backup_file(&current, &now, &want, None).unwrap()), entries(&current));
        // 設定檔跟帳號真正的值（記憶體）不一樣時，備份記真正的值
        let mut real = now.clone();
        real.insert(key("game", "General", "CameraMode"), json!("1"));
        let backup = entries(&backup_file(&current, &real, &want, None).unwrap()).unwrap();
        assert_eq!(backup[&key("game", "General", "CameraMode")], json!("1"));
    }

    #[test]
    fn only_json_objects_with_a_files_array_count_as_settings() {
        assert!(looks_like_settings(b"\xEF\xBB\xBF{\"description\":\"x\",\"files\":[]}"));
        assert!(looks_like_settings(b"{\"files\":[]}"));
        assert!(!looks_like_settings(b"{\"files\":{}}"));
        assert!(!looks_like_settings(b"[]"));
        assert!(!looks_like_settings(b""));
    }

    /// 照 LoL 寫出來的格式合成的設定檔：LoL 自己的區段與設定名、鍵順序、縮排與 CRLF，沒有 BOM；值是合成的，不屬於任何帳號
    const REAL_FILE: &[u8] = include_bytes!("../tests/fixtures/PersistedSettings.json");

    #[test]
    fn a_settings_file_written_by_league_itself_is_read_whole_and_survives_a_merge() {
        assert!(looks_like_settings(REAL_FILE));
        let all = entries(REAL_FILE).unwrap();
        assert_eq!(all.len(), 325);
        let merged = merged_file(REAL_FILE, &Entries::new()).unwrap();
        assert_eq!(entries(&merged).unwrap(), all);
    }
}
