// SQLite 帳號庫：帳號紀錄的唯一正本。敏感欄位進來時已經是密文（連同它用的金鑰編號，見 `vault`），這層不碰明文與金鑰。
use std::collections::HashSet;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row, named_params, params};

use crate::model::{
    DEFAULT_GROUP, FieldDef, Goal, Group, Lifecycle, MAX_FIELD_NAME, RankSnapshot, SessionStatus, StatusSnapshot,
};
use crate::vault::Sealed;

#[derive(Clone, Debug)]
pub struct Session {
    pub blob_enc: Sealed,
    pub puuid: String,
    pub captured_at: i64,
    pub last_verified_at: Option<i64>,
    pub status: SessionStatus,
}

#[derive(Clone, Debug)]
pub struct AccountRow {
    pub id: String,
    pub nickname: String,
    pub nickname_auto: bool,
    pub lock_reason: Option<String>,
    /// 欄位 id（`field_defs.id`）→ 值；空字串不存
    pub custom_fields: std::collections::BTreeMap<i64, String>,
    pub riot_id: Option<String>,
    pub region: Option<String>,
    pub login_name: Option<String>,
    pub password_enc: Option<Sealed>,
    pub group_id: i64,
    pub lifecycle: Lifecycle,
    pub pinned: bool,
    pub notes: String,
    pub opgg_url: Option<String>,
    pub goal_solo: Option<Goal>,
    pub goal_flex: Option<Goal>,
    pub rank_solo: RankSnapshot,
    pub rank_flex: RankSnapshot,
    pub status: StatusSnapshot,
    pub session: Option<Session>,
    pub last_used_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl AccountRow {
    pub fn refresh_nickname(&mut self) {
        if self.nickname_auto {
            self.nickname =
                self.riot_id.clone().or_else(|| self.login_name.clone()).unwrap_or_else(|| "未命名帳號".into());
        }
    }

    pub fn new(id: String, nickname: String, lifecycle: Lifecycle, now: i64) -> AccountRow {
        AccountRow {
            id,
            nickname,
            nickname_auto: false,
            lock_reason: None,
            custom_fields: Default::default(),
            riot_id: None,
            region: None,
            login_name: None,
            password_enc: None,
            group_id: DEFAULT_GROUP,
            lifecycle,
            pinned: false,
            notes: String::new(),
            opgg_url: None,
            goal_solo: None,
            goal_flex: None,
            rank_solo: RankSnapshot::default(),
            rank_flex: RankSnapshot::default(),
            status: StatusSnapshot::default(),
            session: None,
            last_used_at: None,
            created_at: now,
            updated_at: now,
        }
    }
}

/// 資料庫的版本記在 `PRAGMA user_version`。改結構時版本加一，舊版的資料庫與備份由 `OLDEST` 決定認不認得。
const VERSION: i64 = 11;
/// 認得的最舊版本。更舊的資料庫與備份不升級，請使用者先用舊版助手升到這一版（見 `too_old`）。
/// 第 8–10 版的升級碼在 2026-12（第二階段）拿掉，跟設計檢視 D12 同一個做法
const OLDEST: i64 = 11;
/// 共用自訂欄位。名稱只記在這張表，帳號的 `custom_fields` 用欄位 id 當鍵。
/// AUTOINCREMENT：刪掉的欄位 id 不再配給新欄位。不然別的分頁刪了「縣市」又新增「用途」、拿到同一個 id，
/// 還開著的「縣市」草稿（送出時只帶 id 與舊值）就會寫進「用途」
const FIELD_DEFS: &str = "
CREATE TABLE IF NOT EXISTS field_defs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    position INTEGER NOT NULL
);
";

/// 全新資料庫直接建成最新版。`password_key`、`session_key` 是密文用的金鑰編號（見 `vault`）
const SCHEMA: &str = "
CREATE TABLE groups (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE
);
INSERT INTO groups (id, name) VALUES (1, '預設');
CREATE TABLE accounts (
    id TEXT PRIMARY KEY,
    nickname TEXT NOT NULL,
    riot_id TEXT,
    region TEXT,
    login_name TEXT,
    password_enc BLOB,
    lifecycle TEXT NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0,
    notes TEXT NOT NULL DEFAULT '',
    opgg_url TEXT,
    goal_solo TEXT,
    goal_flex TEXT,
    rank_solo TEXT NOT NULL,
    rank_flex TEXT NOT NULL,
    session_blob_enc BLOB,
    session_puuid TEXT,
    session_captured_at INTEGER,
    session_verified_at INTEGER,
    session_status TEXT,
    last_used_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    status TEXT,
    group_id INTEGER NOT NULL DEFAULT 1,
    nickname_auto INTEGER NOT NULL DEFAULT 0,
    custom_fields TEXT NOT NULL DEFAULT '{}',
    lock_reason TEXT,
    password_key TEXT,
    session_key TEXT
);
";

const AUTH_TOKENS: &str = "
CREATE TABLE IF NOT EXISTS auth_tokens (
    hash TEXT PRIMARY KEY,
    created_at INTEGER NOT NULL
);
";
/// 助手自己的小狀態
const META: &str = "
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
";
/// 配對過的手機（通行金鑰的公鑰，不是祕密）與手機的工作階段（只存 token 雜湊）。
/// 跟分頁授權一樣是簿記表：不升資料庫版本（舊版助手照樣開得了，多的表不理），開資料庫時沒有就建
const PHONE: &str = "
CREATE TABLE IF NOT EXISTS phone_devices (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    credential_id BLOB NOT NULL UNIQUE,
    public_key BLOB NOT NULL,
    sign_count INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER
);
CREATE TABLE IF NOT EXISTS phone_sessions (
    hash TEXT PRIMARY KEY,
    device_id TEXT NOT NULL,
    expires_at INTEGER NOT NULL
);
";
/// 手機的兩張表：簿記表，備份比對內容時也不算（配對、登入不該讓備份看起來變了）
const PHONE_TABLES: [&str; 2] = ["phone_devices", "phone_sessions"];
/// 不是帳號資料、還原時以目前為準的表（分頁授權、助手自己的小狀態、手機）
const BOOKKEEPING: [&str; 4] = ["auth_tokens", "meta", PHONE_TABLES[0], PHONE_TABLES[1]];

const COLUMNS: &str = "id, nickname, riot_id, region, login_name, password_enc, group_id, lifecycle, pinned, notes,
    opgg_url, goal_solo, goal_flex, rank_solo, rank_flex, session_blob_enc, session_puuid, session_captured_at,
    session_verified_at, session_status, last_used_at, created_at, updated_at,
    status, nickname_auto, custom_fields, lock_reason, password_key, session_key";

fn select() -> String {
    format!("SELECT {COLUMNS} FROM accounts")
}

/// 開資料庫時的錯誤。`App::new` 依種類決定訊息：不見了與壞了要附上從備份還原的步驟，較新版本要更新助手（設計檢視 D14）
#[derive(Debug)]
pub enum OpenError {
    /// 不准新建、資料庫卻是空的（不存在、0 位元組，或一張表都沒有）
    NoData,
    /// 比這個助手新建立的：要更新助手，不是從備份還原（還原的話會丟掉新版做的變更）
    Newer(String),
    /// 打不開、壞了、版本號不對或太舊
    Broken(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::NoData => f.write_str("帳號資料庫不見了或是空的"),
            OpenError::Newer(m) | OpenError::Broken(m) => f.write_str(m),
        }
    }
}

fn newer(version: i64) -> String {
    format!("這份資料是較新版本（第 {version} 版）建立的，請更新助手")
}

/// 比 `OLDEST` 舊的備份：說清楚是哪一份、為什麼讀不了、怎麼辦（不加相容碼，見設計檢視 D12）
fn too_old_backup(name: &str, version: i64) -> String {
    format!(
        "備份 {name} 是很舊的格式（第 {version} 版），這個版本的助手只讀得懂第 {OLDEST} 版以後的，所以沒有預覽也沒有還原。\
         要拿回它裡面的資料，得用還認得這個格式的舊版助手開它；不需要的話，請改選較新的備份。"
    )
}

/// 比 `OLDEST` 舊的資料庫（含加版本號之前、user_version 還是 0 卻已經有表的）
fn too_old(version: i64) -> String {
    format!(
        "這份資料是很舊的版本（第 {version} 版），這個助手只讀得懂第 {OLDEST} 版以後的；要用它的話，請先用舊版助手開啟一次，讓它升到第 {OLDEST} 版"
    )
}

/// 看資料庫的版本：全新的空資料庫就建成最新版（`may_create = false` 時回 `OpenError::NoData`，什麼都不建），太新或太舊就拒絕。
/// 回傳是不是這次才建的
fn check_version(conn: &mut Connection, may_create: bool) -> Result<bool, OpenError> {
    let broken = |e| OpenError::Broken(db_err(e));
    let tx = conn.transaction().map_err(broken)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(broken)?;
    if version > VERSION {
        return Err(OpenError::Newer(newer(version)));
    }
    if version < 0 {
        return Err(OpenError::Broken(format!("這份資料的版本號不對（{version}），不是助手建立的")));
    }
    let empty = version == 0
        && tx.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0)).map_err(broken)? == 0;
    if !empty {
        return if version < OLDEST { Err(OpenError::Broken(too_old(version))) } else { Ok(false) };
    }
    if !may_create {
        return Err(OpenError::NoData);
    }
    for sql in [SCHEMA, FIELD_DEFS, META, AUTH_TOKENS, PHONE] {
        tx.execute_batch(sql).map_err(broken)?;
    }
    tx.execute_batch(&format!("PRAGMA user_version = {VERSION}")).map_err(broken)?;
    tx.commit().map_err(broken)?;
    Ok(true)
}

/// 空的最新版結構（帳號、群組與記帳用的表）。還原與預覽把備份的資料倒進這裡，不沿用備份裡的表定義：
/// 被改過的備份可能少了主鍵、多了 CHECK 或 `ON CONFLICT REPLACE`、欄位型別不同，照搬的話之後的寫入會失敗或默默刪資料。
fn fresh_schema(conn: &Connection) -> Result<(), String> {
    for sql in [SCHEMA, FIELD_DEFS, META, AUTH_TOKENS, PHONE] {
        conn.execute_batch(sql).map_err(db_err)?;
    }
    conn.execute_batch(&format!("DELETE FROM groups; PRAGMA user_version = {VERSION};")).map_err(db_err)
}

/// 把 `src` 的 `table` 的這幾欄逐列倒進 `dst` 的同名表（`dst` 用自己的結構與約束）。
fn copy_rows(src: &Connection, dst: &Connection, table: &str, columns: &str) -> Result<(), String> {
    let mut stmt = src
        .prepare(&format!("SELECT {columns} FROM {table}"))
        .map_err(|e| format!("這份備份的內容不完整，不能使用（{e}）"))?;
    let n = stmt.column_count();
    let rows = stmt
        .query_map([], |r| (0..n).map(|i| r.get::<_, rusqlite::types::Value>(i)).collect::<rusqlite::Result<Vec<_>>>())
        .map_err(db_err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db_err)?;
    let marks = vec!["?"; n].join(", ");
    let mut insert = dst.prepare(&format!("INSERT INTO {table} ({columns}) VALUES ({marks})")).map_err(db_err)?;
    for row in rows {
        // 重複的 id、該有值卻是空的：助手自己做的備份不會這樣
        insert
            .execute(rusqlite::params_from_iter(row))
            .map_err(|e| format!("這份備份的內容被改過（{e}），不能使用"))?;
    }
    Ok(())
}

/// 倒進助手自己的結構之後，確認每一列都讀得懂；看不懂的備份不拿來還原或預覽。
fn validate(conn: &Connection) -> Result<(), String> {
    // 型別不對的值（例如日期欄是文字）表的 affinity 轉不過來就原樣留著，之後列清單會失敗
    let rows = list_rows(conn).map_err(|e| format!("這份備份的內容被改過（{e}），不能使用"))?;
    // 帳號的值只能指到存在的欄位：刪欄位時同一筆交易清掉所有帳號的值，助手自己做的備份不會有落單的值
    let defs = list_fields(conn).map_err(db_err)?;
    if defs
        .iter()
        .any(|f| f.name.trim().is_empty() || f.name.trim() != f.name || f.name.chars().count() > MAX_FIELD_NAME)
    {
        return Err("這份備份的內容被改過（自訂欄位名稱不對），不能使用".into());
    }
    let fields: HashSet<i64> = defs.into_iter().map(|f| f.id).collect();
    if rows.iter().any(|a| a.custom_fields.keys().any(|k| !fields.contains(k))) {
        return Err("這份備份的內容被改過（自訂欄位的值指到不存在的欄位），不能使用".into());
    }
    Ok(())
}

pub struct Store {
    conn: Connection,
    /// 這次啟動才新建的空資料庫
    created: bool,
    /// 已經記過「有別的程式開著資料庫、WAL 截斷不了」（見 `checkpoint`）：同一段期間只記一次，截斷成功後重設
    checkpoint_busy_logged: std::cell::Cell<bool>,
}

/// 別的連線（例如掃描或備份軟體開著資料庫檔）短暫持有鎖時等多久
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn json<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_string(v).expect("model types always serialize")
}

fn from_json<T: serde::de::DeserializeOwned>(s: Option<String>) -> Option<T> {
    s.and_then(|s| serde_json::from_str(&s).ok())
}

fn read_row(r: &Row) -> rusqlite::Result<AccountRow> {
    let lifecycle: String = r.get("lifecycle")?;
    let session_blob: Option<Vec<u8>> = r.get("session_blob_enc")?;
    let session = match session_blob {
        Some(data) => Some(Session {
            blob_enc: Sealed { key: r.get("session_key")?, data },
            puuid: r.get("session_puuid")?,
            captured_at: r.get("session_captured_at")?,
            last_verified_at: r.get("session_verified_at")?,
            status: match r.get::<_, String>("session_status")?.as_str() {
                "Linked" => SessionStatus::Linked,
                _ => SessionStatus::Expired,
            },
        }),
        None => None,
    };
    let password: Option<Vec<u8>> = r.get("password_enc")?;
    Ok(AccountRow {
        id: r.get("id")?,
        nickname: r.get("nickname")?,
        nickname_auto: r.get("nickname_auto")?,
        lock_reason: r.get("lock_reason")?,
        custom_fields: serde_json::from_str(&r.get::<_, String>("custom_fields")?)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e)))?,
        riot_id: r.get("riot_id")?,
        region: r.get("region")?,
        login_name: r.get("login_name")?,
        password_enc: match password {
            Some(data) => Some(Sealed { key: r.get("password_key")?, data }),
            None => None,
        },
        group_id: r.get("group_id")?,
        lifecycle: Lifecycle::parse(&lifecycle).unwrap_or(Lifecycle::Archived),
        pinned: r.get("pinned")?,
        notes: r.get("notes")?,
        opgg_url: r.get("opgg_url")?,
        goal_solo: from_json(r.get("goal_solo")?),
        goal_flex: from_json(r.get("goal_flex")?),
        rank_solo: from_json(r.get("rank_solo")?).unwrap_or_default(),
        rank_flex: from_json(r.get("rank_flex")?).unwrap_or_default(),
        status: from_json(r.get("status")?).unwrap_or_default(),
        session,
        last_used_at: r.get("last_used_at")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
    })
}

fn save_row(conn: &Connection, a: &AccountRow) -> rusqlite::Result<()> {
    let s = a.session.as_ref();
    conn.execute(
        &format!(
            "INSERT INTO accounts ({COLUMNS}) VALUES
             (:id, :nickname, :riot_id, :region, :login_name, :password_enc, :group_id, :lifecycle,
              :pinned, :notes, :opgg_url, :goal_solo, :goal_flex, :rank_solo, :rank_flex, :session_blob_enc,
              :session_puuid, :session_captured_at, :session_verified_at, :session_status,
              :last_used_at, :created_at, :updated_at, :status, :nickname_auto, :custom_fields, :lock_reason,
              :password_key, :session_key)
             ON CONFLICT(id) DO UPDATE SET
             nickname=:nickname, nickname_auto=:nickname_auto, custom_fields=:custom_fields, lock_reason=:lock_reason, riot_id=:riot_id, region=:region, login_name=:login_name,
             password_enc=:password_enc, group_id=:group_id, lifecycle=:lifecycle,
             pinned=:pinned, notes=:notes, opgg_url=:opgg_url, goal_solo=:goal_solo, goal_flex=:goal_flex,
             rank_solo=:rank_solo, rank_flex=:rank_flex, session_blob_enc=:session_blob_enc,
             session_puuid=:session_puuid, session_captured_at=:session_captured_at,
             session_verified_at=:session_verified_at, session_status=:session_status,
             last_used_at=:last_used_at,
             created_at=:created_at, updated_at=:updated_at, status=:status,
             password_key=:password_key, session_key=:session_key"
        ),
        named_params! {
            ":id": a.id,
            ":nickname": a.nickname,
            ":nickname_auto": a.nickname_auto,
            ":lock_reason": a.lock_reason,
            ":custom_fields": json(&a.custom_fields),
            ":riot_id": a.riot_id,
            ":region": a.region,
            ":login_name": a.login_name,
            ":password_enc": a.password_enc.as_ref().map(|p| &p.data),
            ":password_key": a.password_enc.as_ref().and_then(|p| p.key.as_ref()),
            ":group_id": a.group_id,
            ":lifecycle": a.lifecycle.as_str(),
            ":pinned": a.pinned,
            ":notes": a.notes,
            ":opgg_url": a.opgg_url,
            ":goal_solo": a.goal_solo.as_ref().map(json),
            ":goal_flex": a.goal_flex.as_ref().map(json),
            ":rank_solo": json(&a.rank_solo),
            ":rank_flex": json(&a.rank_flex),
            ":session_blob_enc": s.map(|s| &s.blob_enc.data),
            ":session_key": s.and_then(|s| s.blob_enc.key.as_ref()),
            ":session_puuid": s.map(|s| s.puuid.clone()),
            ":session_captured_at": s.map(|s| s.captured_at),
            ":session_verified_at": s.and_then(|s| s.last_verified_at),
            ":session_status": s.map(|s| match s.status {
                SessionStatus::Linked => "Linked",
                SessionStatus::Expired => "Expired",
            }),
            ":last_used_at": a.last_used_at,
            ":created_at": a.created_at,
            ":updated_at": a.updated_at,
            ":status": json(&a.status),
        },
    )?;
    Ok(())
}

/// 資料庫本身出錯時訊息的開頭
const DB_ERROR: &str = "資料庫錯誤";

fn db_err(e: rusqlite::Error) -> String {
    format!("{DB_ERROR}：{e}")
}

fn is_unique_violation(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
}

/// 配出去過的最大欄位 id（AUTOINCREMENT 的序號；還沒配過就是 0）
fn field_seq(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'field_defs'), 0)", [], |r| r.get(0))
}

/// 欄位 id 的序號至少到 `floor`（只升不降），之後新增的欄位從它之後配號。
fn raise_field_seq(conn: &Connection, floor: i64) -> rusqlite::Result<()> {
    let seq = field_seq(conn)?.max(floor);
    conn.execute("DELETE FROM sqlite_sequence WHERE name = 'field_defs'", [])?;
    conn.execute("INSERT INTO sqlite_sequence (name, seq) VALUES ('field_defs', ?1)", [seq])?;
    Ok(())
}

fn list_fields(conn: &Connection) -> rusqlite::Result<Vec<FieldDef>> {
    let mut stmt = conn.prepare("SELECT id, name FROM field_defs ORDER BY position, id")?;
    let rows = stmt.query_map([], |r| Ok(FieldDef { id: r.get(0)?, name: r.get(1)? }))?;
    rows.collect()
}

fn list_rows(conn: &Connection) -> Result<Vec<AccountRow>, String> {
    let mut stmt = conn.prepare(&select()).map_err(db_err)?;
    let rows = stmt.query_map([], read_row).map_err(db_err)?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)
}

/// 開檔時檢查資料庫檔案的結構（`quick_check`：頁、索引與表的對應，不逐列比對索引內容）。
/// 當機或磁碟問題寫壞的頁，照常開起來會在之後的讀寫才出怪錯，也可能被寫進備份；這裡就擋下，讓啟動照「從備份還原」的步驟走
fn check_intact(conn: &Connection) -> Result<(), String> {
    let mut stmt = conn.prepare("PRAGMA quick_check(3)").map_err(db_err)?;
    // 查不了（例如被別的程式鎖著）照一般的資料庫錯誤回報，不說成損毀：損毀的訊息會叫人從備份還原
    let found = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(db_err)?;
    if found.len() == 1 && found[0] == "ok" {
        return Ok(());
    }
    crate::log(&format!("開啟資料庫時發現損毀：{}", found.join("；")));
    Err("資料庫檔案損毀（詳情記在 lam.log）".into())
}

/// 配對過的手機。`credential_id` 是通行金鑰的編號，`public_key` 是它的公鑰（SPKI DER，P-256）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoneDevice {
    pub id: String,
    pub name: String,
    pub credential_id: Vec<u8>,
    pub public_key: Vec<u8>,
    pub sign_count: i64,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

fn phone_device(r: &rusqlite::Row<'_>) -> rusqlite::Result<PhoneDevice> {
    Ok(PhoneDevice {
        id: r.get(0)?,
        name: r.get(1)?,
        credential_id: r.get(2)?,
        public_key: r.get(3)?,
        sign_count: r.get(4)?,
        created_at: r.get(5)?,
        last_used_at: r.get(6)?,
    })
}

/// 把 `src` 這張表的內容整份複製到 `dst` 的同名表（兩邊欄位相同）。
fn copy_table(src: &Connection, dst: &Connection, table: &str) -> Result<(), String> {
    let mut stmt = src.prepare(&format!("SELECT * FROM {table}")).map_err(db_err)?;
    let n = stmt.column_count();
    let rows = stmt
        .query_map([], |r| (0..n).map(|i| r.get::<_, rusqlite::types::Value>(i)).collect::<rusqlite::Result<Vec<_>>>())
        .map_err(db_err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db_err)?;
    let marks = vec!["?"; n].join(", ");
    let mut insert = dst.prepare(&format!("INSERT INTO {table} VALUES ({marks})")).map_err(db_err)?;
    for row in rows {
        insert.execute(rusqlite::params_from_iter(row)).map_err(db_err)?;
    }
    Ok(())
}

/// 備份正被別的 SQLite 程式鎖著（例如資料庫檢視工具存檔到一半）時讀它的錯誤（見 `copy_into_memory`）
pub const BACKUP_BUSY: &str =
    "這份備份正被別的程式使用（例如資料庫檢視工具開著它），現在讀不了；請關掉那個程式再試，或先選別的備份";

/// 把一份資料庫檔原樣複製進記憶體（不升級、不改結構），檔案本身只讀。一步複製完，不等也不重試：
/// 別的程式鎖著它時馬上回 `BACKUP_BUSY`（呼叫端都握著 store 鎖，等的話整個助手都停住；
/// backup API 的 `run_to_completion` 遇到鎖會無限重試，連線預設的 busy_timeout 也會等 5 秒）。
/// 錯誤訊息不帶檔案路徑：SQLite 開檔失敗的訊息會附上完整的本機路徑，而這段會顯示在畫面上
fn copy_into_memory(path: &Path) -> Result<Connection, String> {
    const UNREADABLE: &str = "讀不了這份備份（檔案可能壞了，或正被別的程式使用）";
    let unreadable = |_| UNREADABLE.to_string();
    let src = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(unreadable)?;
    src.busy_timeout(std::time::Duration::ZERO).map_err(unreadable)?;
    let mut copy = Connection::open_in_memory().map_err(db_err)?;
    {
        let backup = rusqlite::backup::Backup::new(&src, &mut copy).map_err(unreadable)?;
        match backup.step(-1) {
            Ok(rusqlite::backup::StepResult::Done) => {}
            Ok(rusqlite::backup::StepResult::Busy | rusqlite::backup::StepResult::Locked) => {
                return Err(BACKUP_BUSY.into());
            }
            Err(rusqlite::Error::SqliteFailure(f, _))
                if matches!(f.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) =>
            {
                return Err(BACKUP_BUSY.into());
            }
            Ok(_) | Err(_) => return Err(UNREADABLE.into()),
        }
    }
    Ok(copy)
}

/// 把一份資料庫檔讀進記憶體（不落地），把帳號與群組倒進一份助手自己建的空結構並檢查內容讀得懂。
/// 只帶資料、不帶備份裡的表定義（trigger、view、改過的約束都不會跟過來），所以不另外擋「被改過」的備份（設計檢視 D13）。
/// 檔案本身不動。`page_size`：新結構的頁面大小（還原時要跟正式資料庫相同才換得上去）。
fn load_copy(path: &Path, page_size: Option<i64>) -> Result<Connection, String> {
    let copy = copy_into_memory(path)?;
    let version: i64 = copy.query_row("PRAGMA user_version", [], |r| r.get(0)).map_err(db_err)?;
    if version > VERSION {
        return Err(newer(version));
    }
    if version < OLDEST {
        let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        return Err(too_old_backup(&name, version));
    }
    let mut conn = Connection::open_in_memory().map_err(db_err)?;
    if let Some(p) = page_size {
        conn.execute_batch(&format!("PRAGMA page_size = {p};")).map_err(db_err)?;
    }
    let tx = conn.transaction().map_err(db_err)?;
    fresh_schema(&tx)?;
    copy_rows(&copy, &tx, "groups", "id, name")?;
    copy_rows(&copy, &tx, "field_defs", "id, name, position")?;
    copy_rows(&copy, &tx, "accounts", COLUMNS)?;
    // 預設群組一定要在；指到不存在群組的帳號放回預設群組
    tx.execute("INSERT OR IGNORE INTO groups (id, name) VALUES (?1, '預設')", [DEFAULT_GROUP]).map_err(db_err)?;
    let has_default =
        tx.prepare("SELECT 1 FROM groups WHERE id = ?1").and_then(|mut q| q.exists([DEFAULT_GROUP])).map_err(db_err)?;
    if !has_default {
        return Err("這份備份的內容被改過（沒有預設群組），不能使用".into());
    }
    tx.execute("UPDATE accounts SET group_id = ?1 WHERE group_id NOT IN (SELECT id FROM groups)", [DEFAULT_GROUP])
        .map_err(db_err)?;
    validate(&tx)?;
    tx.commit().map_err(db_err)?;
    Ok(conn)
}

impl Store {
    pub fn open(path: &Path) -> Result<Store, String> {
        Self::open_with(path, true).map_err(|e| e.to_string())
    }

    /// `may_create = false`：資料庫不存在、是 0 位元組或一張表都沒有時回 `OpenError::NoData`，不建新的空資料庫
    /// （資料夾之前用過時，空資料庫多半是原本的檔不見了；當成全新安裝，之後會用空的資料蓋掉備份）。
    pub fn open_with(path: &Path, may_create: bool) -> Result<Store, OpenError> {
        if !may_create && !std::fs::metadata(path).is_ok_and(|m| m.len() > 0) {
            return Err(OpenError::NoData);
        }
        let broken = |e| OpenError::Broken(db_err(e));
        let mut conn = Connection::open(path).map_err(broken)?;
        // 別的連線（例如掃描或備份軟體開著資料庫檔）短暫持有鎖時等一下，不要馬上回 database is locked
        conn.busy_timeout(BUSY_TIMEOUT).map_err(broken)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;").map_err(broken)?;
        check_intact(&conn).map_err(OpenError::Broken)?;
        let created = check_version(&mut conn, may_create)?;
        // 手機的表是後來加的簿記表：既有的資料庫開的時候補建（不動版本號）
        conn.execute_batch(PHONE).map_err(broken)?;
        Ok(Store { conn, created, checkpoint_busy_logged: std::cell::Cell::new(false) })
    }

    /// 同一筆交易做完 `f` 裡的所有寫入：`f` 成功才一起寫進去，`f` 失敗（或 panic）就全部撤回。
    /// 彼此相依的幾筆寫入不能只寫成一半：例如 link 搬走登入的來源與目標（只寫了來源，兩筆的登入都沒了）、
    /// 轉換與清掉憑證的那筆、排定登出的兩個 meta。
    /// 用 SAVEPOINT，`f` 裡照常呼叫這個 Store 的方法、也可以再包一層；自己開交易的（`save_all`、`delete_group` 要 `&mut`）叫不到。
    /// 交易裡不做 checkpoint 與備份（`App::changed`、`App::destroyed`），那些在 `atomic` 回來之後才做。
    pub fn atomic<T, E: From<String>>(&self, f: impl FnOnce(&Store) -> Result<T, E>) -> Result<T, E> {
        /// 沒走到 RELEASE（`f` 失敗、panic、RELEASE 本身失敗）就撤回，連線不會留在交易裡
        struct Undo<'a>(&'a Connection, bool);
        impl Drop for Undo<'_> {
            fn drop(&mut self) {
                if !self.1 {
                    let _ = self.0.execute_batch("ROLLBACK TO lam_atomic; RELEASE lam_atomic;");
                }
            }
        }
        self.conn.execute_batch("SAVEPOINT lam_atomic;").map_err(|e| E::from(db_err(e)))?;
        let mut undo = Undo(&self.conn, false);
        let out = f(self)?;
        self.conn.execute_batch("RELEASE lam_atomic;").map_err(|e| E::from(db_err(e)))?;
        undo.1 = true;
        Ok(out)
    }

    /// 這次啟動才新建的空資料庫
    pub fn created(&self) -> bool {
        self.created
    }

    pub fn count(&self) -> Result<usize, String> {
        let n: i64 = self.conn.query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get(0)).map_err(db_err)?;
        Ok(n as usize)
    }

    pub fn list(&self) -> Result<Vec<AccountRow>, String> {
        list_rows(&self.conn)
    }

    pub fn get(&self, id: &str) -> Result<Option<AccountRow>, String> {
        self.conn.query_row(&format!("{} WHERE id = ?1", select()), [id], read_row).optional().map_err(db_err)
    }

    pub fn find_by_puuid(&self, puuid: &str) -> Result<Option<AccountRow>, String> {
        self.conn
            .query_row(&format!("{} WHERE session_puuid = ?1", select()), [puuid], read_row)
            .optional()
            .map_err(db_err)
    }

    pub fn save(&self, row: &AccountRow) -> Result<(), String> {
        save_row(&self.conn, row).map_err(db_err)
    }

    /// 全部成功才寫入；任何一筆失敗就整批回滾。
    pub fn save_all(&mut self, rows: &[AccountRow]) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(db_err)?;
        for r in rows {
            save_row(&tx, r).map_err(db_err)?;
        }
        tx.commit().map_err(db_err)
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        self.conn.execute("DELETE FROM accounts WHERE id = ?1", [id]).map(|_| ()).map_err(db_err)
    }

    // ---- 群組 ----

    /// 依建立順序；預設群組永遠在第一個。
    pub fn groups(&self) -> Result<Vec<Group>, String> {
        let mut stmt = self.conn.prepare("SELECT id, name FROM groups ORDER BY id").map_err(db_err)?;
        let rows = stmt.query_map([], |r| Ok(Group { id: r.get(0)?, name: r.get(1)? })).map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)
    }

    pub fn group_exists(&self, id: i64) -> Result<bool, String> {
        self.conn.prepare("SELECT 1 FROM groups WHERE id = ?1").and_then(|mut s| s.exists([id])).map_err(db_err)
    }

    /// 名稱重複（不分大小寫）回 `Ok(None)`。
    pub fn create_group(&self, name: &str) -> Result<Option<i64>, String> {
        match self.conn.execute("INSERT INTO groups (name) VALUES (?1)", [name]) {
            Ok(_) => Ok(Some(self.conn.last_insert_rowid())),
            Err(e) if is_unique_violation(&e) => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    /// 名稱重複回 `Ok(false)`。
    pub fn rename_group(&self, id: i64, name: &str) -> Result<bool, String> {
        match self.conn.execute("UPDATE groups SET name = ?2 WHERE id = ?1", params![id, name]) {
            Ok(_) => Ok(true),
            Err(e) if is_unique_violation(&e) => Ok(false),
            Err(e) => Err(db_err(e)),
        }
    }

    /// 刪除群組，裡面的帳號移回預設群組；回傳被移動的帳號。
    pub fn delete_group(&mut self, id: i64, now: i64) -> Result<Vec<String>, String> {
        let tx = self.conn.transaction().map_err(db_err)?;
        let ids = {
            let mut stmt = tx.prepare("SELECT id FROM accounts WHERE group_id = ?1").map_err(db_err)?;
            let rows = stmt.query_map([id], |r| r.get::<_, String>(0)).map_err(db_err)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
        };
        tx.execute(
            "UPDATE accounts SET group_id = ?2, updated_at = ?3 WHERE group_id = ?1",
            params![id, DEFAULT_GROUP, now],
        )
        .map_err(db_err)?;
        tx.execute("DELETE FROM groups WHERE id = ?1", [id]).map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(ids)
    }

    // ---- 共用自訂欄位 ----

    /// 依顯示順序
    pub fn fields(&self) -> Result<Vec<FieldDef>, String> {
        list_fields(&self.conn).map_err(db_err)
    }

    /// 加在最後面；名稱重複（ASCII 不分大小寫）回 `Ok(None)`。
    pub fn create_field(&self, name: &str) -> Result<Option<i64>, String> {
        let next: i64 = self
            .conn
            .query_row("SELECT COALESCE(MAX(position), -1) + 1 FROM field_defs", [], |r| r.get(0))
            .map_err(db_err)?;
        match self.conn.execute("INSERT INTO field_defs (name, position) VALUES (?1, ?2)", params![name, next]) {
            Ok(_) => Ok(Some(self.conn.last_insert_rowid())),
            Err(e) if is_unique_violation(&e) => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    /// 名稱重複回 `Ok(false)`；帳號裡的值以 id 對應，不用動。
    pub fn rename_field(&self, id: i64, name: &str) -> Result<bool, String> {
        match self.conn.execute("UPDATE field_defs SET name = ?2 WHERE id = ?1", params![id, name]) {
            Ok(_) => Ok(true),
            Err(e) if is_unique_violation(&e) => Ok(false),
            Err(e) => Err(db_err(e)),
        }
    }

    /// 照 `ids` 的順序排；`ids` 要剛好是全部欄位（呼叫端檢查）。
    pub fn reorder_fields(&mut self, ids: &[i64]) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(db_err)?;
        for (position, id) in ids.iter().enumerate() {
            tx.execute("UPDATE field_defs SET position = ?2 WHERE id = ?1", params![id, position as i64])
                .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)
    }

    /// 刪掉欄位，連同所有帳號在這個欄位的值（同一筆交易）；回傳有值被清掉的帳號。
    pub fn delete_field(&mut self, id: i64, now: i64) -> Result<Vec<String>, String> {
        let tx = self.conn.transaction().map_err(db_err)?;
        let rows: Vec<(String, String)> = tx
            .prepare("SELECT id, custom_fields FROM accounts")
            .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .map_err(db_err)?;
        let mut touched = Vec::new();
        for (account, text) in rows {
            let mut fields: std::collections::BTreeMap<i64, String> =
                serde_json::from_str(&text).map_err(|e| format!("帳號 {account} 的自訂欄位讀不懂（{e}），沒有刪除"))?;
            if fields.remove(&id).is_some() {
                tx.execute(
                    "UPDATE accounts SET custom_fields = ?2, updated_at = ?3 WHERE id = ?1",
                    params![account, json(&fields), now],
                )
                .map_err(db_err)?;
                touched.push(account);
            }
        }
        tx.execute("DELETE FROM field_defs WHERE id = ?1", [id]).map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(touched)
    }

    /// 有沒有任何用金鑰圈加密的密碼或登入狀態（決定金鑰圈不見或換了時能不能建新的，見 `App::new`）
    pub fn has_keyed_secrets(&self) -> Result<bool, String> {
        self.conn
            .prepare("SELECT 1 FROM accounts WHERE password_key IS NOT NULL OR session_key IS NOT NULL")
            .and_then(|mut s| s.exists([]))
            .map_err(db_err)
    }

    // ---- 小狀態 ----

    pub fn meta(&self, key: &str) -> Result<Option<String>, String> {
        self.conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional().map_err(db_err)
    }

    pub fn set_meta(&self, key: &str, value: Option<&str>) -> Result<(), String> {
        match value {
            Some(v) => self.conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)", [key, v]),
            None => self.conn.execute("DELETE FROM meta WHERE key = ?1", [key]),
        }
        .map(|_| ())
        .map_err(db_err)
    }

    // ---- 手機 ----

    pub fn add_phone_device(&self, d: &PhoneDevice) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO phone_devices (id, name, credential_id, public_key, sign_count, created_at, last_used_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![d.id, d.name, d.credential_id, d.public_key, d.sign_count, d.created_at, d.last_used_at],
            )
            .map(|_| ())
            .map_err(db_err)
    }

    pub fn phone_devices(&self) -> Result<Vec<PhoneDevice>, String> {
        self.conn
            .prepare(
                "SELECT id, name, credential_id, public_key, sign_count, created_at, last_used_at
                 FROM phone_devices ORDER BY created_at",
            )
            .and_then(|mut s| s.query_map([], phone_device)?.collect())
            .map_err(db_err)
    }

    pub fn phone_device_by_credential(&self, credential_id: &[u8]) -> Result<Option<PhoneDevice>, String> {
        self.conn
            .query_row(
                "SELECT id, name, credential_id, public_key, sign_count, created_at, last_used_at
                 FROM phone_devices WHERE credential_id = ?1",
                [credential_id],
                phone_device,
            )
            .optional()
            .map_err(db_err)
    }

    pub fn touch_phone_device(&self, id: &str, sign_count: i64, now: i64) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE phone_devices SET sign_count = ?2, last_used_at = ?3 WHERE id = ?1",
                params![id, sign_count, now],
            )
            .map(|_| ())
            .map_err(db_err)
    }

    /// 移除一支手機，連同它的工作階段。回傳有沒有這支
    pub fn remove_phone_device(&self, id: &str) -> Result<bool, String> {
        self.conn.execute("DELETE FROM phone_sessions WHERE device_id = ?1", [id]).map_err(db_err)?;
        self.conn.execute("DELETE FROM phone_devices WHERE id = ?1", [id]).map(|n| n > 0).map_err(db_err)
    }

    /// 新的工作階段；順手刪掉過期的，以及這支手機先前的工作階段（重新登入後舊 cookie 立刻失效）
    pub fn add_phone_session(&self, hash: &str, device_id: &str, now: i64, expires_at: i64) -> Result<(), String> {
        self.conn.execute("DELETE FROM phone_sessions WHERE expires_at <= ?1", [now]).map_err(db_err)?;
        self.conn.execute("DELETE FROM phone_sessions WHERE device_id = ?1", [device_id]).map_err(db_err)?;
        self.conn
            .execute(
                "INSERT OR REPLACE INTO phone_sessions (hash, device_id, expires_at) VALUES (?1, ?2, ?3)",
                params![hash, device_id, expires_at],
            )
            .map(|_| ())
            .map_err(db_err)
    }

    /// 還有效、手機也還在的工作階段是哪支手機的
    pub fn phone_session_device(&self, hash: &str, now: i64) -> Result<Option<String>, String> {
        self.conn
            .query_row(
                "SELECT s.device_id FROM phone_sessions s JOIN phone_devices d ON d.id = s.device_id
                 WHERE s.hash = ?1 AND s.expires_at > ?2",
                params![hash, now],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)
    }

    /// SQLite 的 data_version：別的連線（別的程式）改了資料庫檔就會變，自己這條連線的寫入不會讓它變
    pub fn data_version(&self) -> Result<i64, String> {
        self.conn.query_row("PRAGMA data_version", [], |r| r.get(0)).map_err(db_err)
    }

    // ---- 授權 ----

    pub fn add_auth_token(&self, hash: &str, now: i64) -> Result<(), String> {
        self.conn
            .execute("INSERT OR REPLACE INTO auth_tokens (hash, created_at) VALUES (?1, ?2)", params![hash, now])
            .map(|_| ())
            .map_err(db_err)
    }

    pub fn has_auth_token(&self, hash: &str) -> Result<bool, String> {
        Ok(self.auth_token_created_at(hash)?.is_some())
    }

    /// 分頁授權的發出時間；沒有這筆是 None
    pub fn auth_token_created_at(&self, hash: &str) -> Result<Option<i64>, String> {
        self.conn
            .query_row("SELECT created_at FROM auth_tokens WHERE hash = ?1", [hash], |r| r.get(0))
            .optional()
            .map_err(db_err)
    }

    pub fn delete_auth_token(&self, hash: &str) -> Result<(), String> {
        self.conn.execute("DELETE FROM auth_tokens WHERE hash = ?1", [hash]).map(|_| ()).map_err(db_err)
    }

    /// 把 WAL 併回主檔並截斷：銷毀憑證後（舊內容不留在 WAL 裡）、每次寫入後與定期（見 `App::changed`）。
    /// 小資料庫平常幾乎不會自動 checkpoint，主檔可能只有建表時的空殼；WAL 不見或壞掉就等於資料不見或回捲。
    /// 別的程式（例如資料庫檢視工具）開著讀取交易時，TRUNCATE 要等它讀完才截斷得了；這裡不等：呼叫端握著 store 鎖，
    /// 等的話每次寫入與每次 tick 都卡住 busy_timeout（5 秒），連帶整個管理頁。截斷不了就退回 PASSIVE（不等任何人，能併回的先併回），
    /// WAL 留到下次；第一次遇到記一次日誌（WAL 留著時當機回捲的保護暫時失效），截斷成功後重設。
    /// 這個判斷只在記憶體裡，重開後照樣從頭判斷。
    pub fn checkpoint(&self) -> Result<(), String> {
        self.conn.busy_timeout(std::time::Duration::ZERO).map_err(db_err)?;
        let result = (|| {
            let busy: i64 = self.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
            if busy != 0 {
                self.conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
            }
            Ok(busy != 0)
        })();
        let restored = self.conn.busy_timeout(BUSY_TIMEOUT);
        let busy = result.map_err(db_err)?;
        restored.map_err(db_err)?;
        if !busy {
            self.checkpoint_busy_logged.set(false);
        } else if !self.checkpoint_busy_logged.replace(true) {
            crate::log(
                "WAL 截斷不了：有別的程式開著 accounts.db 在讀取（例如資料庫檢視工具）。先併回能併的部分，關掉那個程式後就會恢復",
            );
        }
        Ok(())
    }

    /// 這份備份跟目前的資料庫內容完全一樣（見 `content_of`）。讀不了就回錯誤，呼叫端當成不一樣
    pub fn same_content_as(&self, path: &Path) -> Result<bool, String> {
        let backup = copy_into_memory(path)?;
        Ok(content_of(&self.conn).map_err(db_err)? == content_of(&backup).map_err(db_err)?)
    }

    /// 把整個資料庫一致地複製成 `path`。先寫暫存檔再換上去，寫失敗時原本的檔案還在。
    pub fn backup_to(&self, path: &Path) -> Result<(), String> {
        let tmp = path.with_extension("db.tmp");
        let _ = std::fs::remove_file(&tmp);
        // 錯誤訊息只帶檔名（會顯示在畫面上）；完整路徑可以從資料夾推得
        let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        self.conn.execute("VACUUM INTO ?1", [tmp.to_string_lossy()]).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            crate::log(&format!("備份寫不進 {}：{e}", path.display()));
            format!("備份寫不進 {name}（詳情記在 lam.log）")
        })?;
        // 系統的錯誤原文（「存取被拒。 (os error 5)」）只進日誌：畫面上的句子不夾一段英文括號與重複的句號
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            crate::log(&format!("備份換不上 {}：{e}", path.display()));
            format!("備份寫不進 {name}（詳情記在 lam.log）")
        })
    }

    /// 用 `path` 的內容整個取代目前的帳號資料；舊版的備份升到最新版的結構。
    /// 先在記憶體裡的副本上做完全部步驟（升級、檢查、換上目前的小狀態與分頁授權），全部成功才一次寫回正式資料庫；
    /// 任何一步失敗，目前的資料完全不變。助手自己的狀態與分頁授權不是帳號資料，整張表以目前為準，不帶回備份裡的舊旗標。
    /// 密文照備份裡的原樣帶回來：金鑰已經刪掉的（銷毀過的）解不開，由呼叫端當作沒有（見 `App::prepare_restore`）
    pub fn restore_from(&mut self, path: &Path) -> Result<(), String> {
        let staged = self.stage_restore(path)?;
        self.apply_restore(staged)
    }

    /// 還原的前半：在記憶體副本上做完所有會失敗的步驟，目前的資料庫只讀不寫。
    pub fn stage_restore(&self, path: &Path) -> Result<StagedRestore, String> {
        let page_size = self.conn.query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0)).map_err(db_err)?;
        let floor = field_seq(&self.conn).map_err(db_err)?;
        // 新結構跟正式資料庫同頁面大小，換得上去（備份檔本身的頁面大小不影響）
        let mut staged = load_copy(path, Some(page_size))?;
        let tx = staged.transaction().map_err(db_err)?;
        for table in BOOKKEEPING {
            tx.execute_batch(&format!("DELETE FROM {table};")).map_err(db_err)?;
            copy_table(&self.conn, &tx, table)?;
        }
        // 欄位 id 只升不降：還原舊備份之後新增的欄位，不會拿到目前資料裡用過的 id（還開著的舊草稿才不會對錯欄位）
        raise_field_seq(&tx, floor).map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(StagedRestore(Store { conn: staged, created: false, checkpoint_busy_logged: std::cell::Cell::new(false) }))
    }

    /// 還原的後半：把準備好的副本一次換上。和 `stage_restore` 之間不能有別的寫入（呼叫端一直持有 store 鎖）。
    pub fn apply_restore(&mut self, staged: StagedRestore) -> Result<(), String> {
        // 一步複製完：整份換上是單一個寫入交易，中途失敗會整個撤回
        let backup = rusqlite::backup::Backup::new(&staged.0.conn, &mut self.conn).map_err(db_err)?;
        match backup.step(-1).map_err(db_err)? {
            rusqlite::backup::StepResult::Done => {}
            other => return Err(format!("還原沒有完成（{other:?}），目前的資料沒有變動")),
        }
        drop(backup);
        self.checkpoint()
    }
}

/// 準備好、還沒換上的還原內容（見 `Store::stage_restore`）。換上之前呼叫端還能讀、改它（例如清掉解不開的密文、
/// 清掉「磁碟上的登入檔是從哪份保存的登入登入的」），改的結果跟還原一起換上：同一個寫入交易，不會只換了帳號、沒記到 meta。
pub struct StagedRestore(Store);

impl StagedRestore {
    /// 副本本身：跟正式資料庫同一套讀寫（帳號、meta），寫的東西跟還原一起換上
    pub fn store(&self) -> &Store {
        &self.0
    }

    pub fn list(&self) -> Result<Vec<AccountRow>, String> {
        self.0.list()
    }

    pub fn save(&self, row: &AccountRow) -> Result<(), String> {
        self.0.save(row)
    }
}

/// 讀一份備份的內容，只用來預覽。先複製進記憶體再升級，備份檔本身不動。
pub fn read_backup(path: &Path) -> Result<Vec<AccountRow>, String> {
    list_rows(&load_copy(path, None)?)
}

/// 一個資料庫的全部內容（結構、版本、每張表的每一列），用來判斷兩份是不是一樣。
/// `sqlite_sequence`（AUTOINCREMENT 的高水位，欄位 id 不重用靠它）要算：只有它回捲的資料庫也不一樣
fn content_of(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut out = vec![format!("user_version={}", conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?)];
    let skip = PHONE_TABLES.map(|t| format!("'{t}'")).join(", ");
    let tables: Vec<(String, Option<String>)> = conn
        .prepare(&format!("SELECT name, sql FROM sqlite_master WHERE type = 'table' AND (name NOT LIKE 'sqlite_%' OR name = 'sqlite_sequence') AND name NOT IN ({skip}) ORDER BY name"))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (table, sql) in tables {
        out.push(format!("table {table}: {}", sql.unwrap_or_default()));
        let mut stmt = conn.prepare(&format!("SELECT * FROM \"{}\"", table.replace('"', "\"\"")))?;
        let n = stmt.column_count();
        let mut rows: Vec<String> = stmt
            .query_map([], |r| {
                (0..n).map(|i| r.get::<_, rusqlite::types::Value>(i)).collect::<rusqlite::Result<Vec<_>>>()
            })?
            .map(|row| row.map(|row| format!("{row:?}")))
            .collect::<rusqlite::Result<_>>()?;
        rows.sort();
        out.extend(rows);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 比第 11 版舊的（含加版本號之前、user_version 是 0 卻有表的）不升級：說明要先用舊版助手升到第 11 版，檔案不動。
    /// 第 8–10 版是 2026-12 拿掉升級碼之後才拒絕的（之前會自動升級）
    #[test]
    fn databases_older_than_v11_are_refused_and_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        for version in [0, 3, 7, 8, 9, 10] {
            let path = dir.path().join(format!("v{version}.db"));
            {
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch(&format!(
                    "CREATE TABLE accounts (id TEXT PRIMARY KEY); PRAGMA user_version = {version};"
                ))
                .unwrap();
            }
            let e = Store::open(&path).err().expect("too old");
            assert!(e.contains("舊版助手") && e.contains("第 11 版"), "{e}");
            let conn = Connection::open(&path).unwrap();
            assert_eq!(conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(), version);
        }
    }

    #[test]
    fn newer_or_negative_database_versions_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.db");
        drop(Store::open(&path).unwrap());
        Connection::open(&path).unwrap().execute_batch("PRAGMA user_version = -3").unwrap();
        assert!(Store::open(&path).err().unwrap().contains("版本號不對"));
    }

    /// 當機或磁碟問題把資料庫中間某頁寫壞：照常開起來的話，之後讀到壞頁才出怪錯（例如還原預覽回 500
    /// 「UNIQUE constraint failed」），還可能把壞資料寫進備份。開檔時就要擋下來
    #[test]
    fn damaged_database_page_is_refused_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.db");
        let (root, page_size) = {
            let store = Store::open(&path).unwrap();
            for i in 0..400 {
                store
                    .conn
                    .execute("INSERT INTO meta (key, value) VALUES (?1, ?2)", [format!("k{i:04}"), "v".repeat(60)])
                    .unwrap();
            }
            store.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
            let root: i64 = store
                .conn
                .query_row("SELECT rootpage FROM sqlite_master WHERE name = 'meta'", [], |r| r.get(0))
                .unwrap();
            let page_size: i64 = store.conn.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap();
            (root as u64, page_size as u64)
        };
        // meta 跨好幾頁，根頁是內部頁：蓋掉它頁首之後的格子指標
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.seek(SeekFrom::Start((root - 1) * page_size + 12)).unwrap();
            f.write_all(&[0xA5; 200]).unwrap();
        }
        let e = Store::open(&path).err().expect("壞掉的資料庫不該開得起來");
        assert!(e.contains("損毀"), "{e}");
    }

    #[test]
    fn newer_database_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.db");
        drop(Store::open(&path).unwrap());
        Connection::open(&path).unwrap().execute_batch("PRAGMA user_version = 99").unwrap();
        assert!(Store::open(&path).err().unwrap().contains("較新版本"));
    }

    #[test]
    fn deleting_a_group_moves_its_accounts_to_the_default_group() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("accounts.db")).unwrap();
        let g = store.create_group("積分").unwrap().unwrap();
        assert_eq!(store.create_group("積分").unwrap(), None);
        let mut a = AccountRow::new("a".into(), "a".into(), Lifecycle::Active, 1);
        a.group_id = g;
        store.save(&a).unwrap();
        assert_eq!(store.delete_group(g, 2).unwrap(), vec!["a".to_string()]);
        assert_eq!(store.get("a").unwrap().unwrap().group_id, DEFAULT_GROUP);
        assert!(!store.group_exists(g).unwrap());
    }

    #[test]
    fn deleting_a_field_clears_it_from_every_account_in_one_go() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("accounts.db")).unwrap();
        let city = store.create_field("縣市").unwrap().unwrap();
        let usage = store.create_field("用途").unwrap().unwrap();
        assert_eq!(store.create_field("縣市").unwrap(), None);
        let mut a = AccountRow::new("a".into(), "a".into(), Lifecycle::Active, 1);
        a.custom_fields = [(city, "台北市".to_string()), (usage, "練習".to_string())].into();
        store.save(&a).unwrap();
        store.save(&AccountRow::new("b".into(), "b".into(), Lifecycle::Active, 1)).unwrap();
        assert_eq!(store.delete_field(city, 5).unwrap(), vec!["a".to_string()]);
        let a = store.get("a").unwrap().unwrap();
        assert_eq!((a.custom_fields, a.updated_at), ([(usage, "練習".to_string())].into(), 5));
        assert_eq!(store.fields().unwrap(), vec![FieldDef { id: usage, name: "用途".into() }]);
        // 刪掉的 id 不再配出去（連最後一個也一樣），還開著的舊草稿不會對到新欄位
        store.delete_field(usage, 6).unwrap();
        let next = store.create_field("來源").unwrap().unwrap();
        assert!(next > usage && next > city, "{next} reuses a deleted id");
    }

    #[test]
    fn atomic_writes_all_or_nothing_and_nests() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("accounts.db")).unwrap();
        let row = |id: &str| AccountRow::new(id.into(), id.into(), Lifecycle::Active, 1);
        let failed: Result<(), String> = store.atomic(|s| {
            s.save(&row("a"))?;
            s.set_meta("k", Some("v"))?;
            Err("second write failed".into())
        });
        assert!(failed.is_err());
        assert!(store.get("a").unwrap().is_none() && store.meta("k").unwrap().is_none(), "the first write was kept");
        // 一層失敗、外層照常：只撤回裡面那層
        store
            .atomic(|s| {
                s.save(&row("b"))?;
                let _ = s.atomic(|s| -> Result<(), String> {
                    s.save(&row("c"))?;
                    Err("inner".into())
                });
                Ok::<_, String>(())
            })
            .unwrap();
        assert!(store.get("b").unwrap().is_some() && store.get("c").unwrap().is_none());
        // panic 也撤回，連線不會留在交易裡
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Result<(), String> = store.atomic(|s| {
                s.save(&row("d")).unwrap();
                panic!("boom")
            });
        }));
        assert!(store.get("d").unwrap().is_none());
        assert!(store.conn.is_autocommit());
    }

    #[test]
    fn a_checkpoint_does_not_wait_for_an_outside_reader_and_recovers_when_it_leaves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.db");
        let store = Store::open(&path).unwrap();
        store.save(&AccountRow::new("a".into(), "a".into(), Lifecycle::Active, 1)).unwrap();
        store.checkpoint().unwrap();
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN;").unwrap();
        let _: i64 = reader.query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get(0)).unwrap();
        store.save(&AccountRow::new("b".into(), "b".into(), Lifecycle::Active, 1)).unwrap();
        let t = std::time::Instant::now();
        store.checkpoint().unwrap();
        store.checkpoint().unwrap();
        assert!(t.elapsed() < std::time::Duration::from_millis(500), "{:?}", t.elapsed());
        assert!(store.checkpoint_busy_logged.get(), "the busy checkpoint is noticed (and logged once)");
        // 還原等待時間：一般的鎖照樣等
        let timeout: i64 = store.conn.query_row("PRAGMA busy_timeout", [], |r| r.get(0)).unwrap();
        assert_eq!(timeout, 5000);
        reader.execute_batch("COMMIT;").unwrap();
        store.checkpoint().unwrap();
        assert!(!store.checkpoint_busy_logged.get());
        assert_eq!(std::fs::metadata(dir.path().join("accounts.db-wal")).map_or(0, |m| m.len()), 0);
    }
}
