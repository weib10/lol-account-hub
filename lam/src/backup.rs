// 本機備份：有變更的日子每天一份（保留 14 天，最新 3 份不論多舊都留）＋匯入前、還原前、升級前的快照（各保留 3 份）＋重開前的 daily（見 `Backups::after_change`）。
// 備份是資料庫的一致副本：敏感欄位是密文，金鑰在資料夾裡的金鑰圈（不進備份，見 `vault`）。
// 銷毀憑證時不動備份：金鑰刪掉之後，每一份備份裡的那份密文都解不開。
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;

use crate::store::Store;

/// daily 依時間輪替，不限份數：含今天在內的 14 天都留（一天最多一份，正常最多 14 份）；更舊的刪掉，
/// 但最新 3 份不論多舊都留（很久沒動資料時，下一次變更不會把之前的備份全部刪光）
const KEEP_DAILY_DAYS: u64 = 14;
const KEEP_DAILY_ALWAYS: usize = 3;
/// 份數上限只用來收拾日期在未來（時鐘調過）或檔名讀不懂的 daily；照日期排在最後，正常的 daily 碰不到
const KEEP_DAILY_CAP: usize = 30;
const KEEP_SNAPSHOTS: usize = 3;
/// 前一次執行寫的今天的 daily，這次執行第一次寫 daily 之前另存成的快照（`snap-<ms>-restart.db`，見 `Backups::after_change`）
const RESTART_REASON: &str = "restart";
/// restart 快照依時間輪替：最新的 3 份不論時間都留（時鐘暫時跑快幾天，也不會把當機回捲前的那份刪掉，A-GATE R-3），
/// 再來是最近 3 天的，最多 10 份。同一天重開幾次都不會把當機回捲前的那份擠掉
const KEEP_RESTART: usize = 10;
const KEEP_RESTART_MS: i64 = 3 * 86_400_000;
const KEEP_RESTART_ALWAYS: usize = 3;

#[derive(Clone, Debug, Serialize)]
pub struct BackupInfo {
    pub name: String,
    /// daily 或 snapshot
    pub kind: &'static str,
    /// daily 是日期（本機時區），snapshot 是建立原因（before-import、before-restore、before-upgrade、restart；舊版另存的 kept）
    pub label: String,
    pub created_at: i64,
}

pub struct Backups {
    dir: PathBuf,
    /// 這次執行寫過的 daily（檔名）。不在這裡的同名檔是別次執行寫的，不覆寫它（見 `after_change`）
    written: Mutex<HashSet<String>>,
}

impl Backups {
    pub fn new(dir: PathBuf) -> Result<Backups, String> {
        if dir.is_file() {
            return Err(format!("備份資料夾的位置（{}）是一個檔案，不是資料夾：請把它改名或移走再啟動", dir.display()));
        }
        std::fs::create_dir_all(&dir).map_err(|e| format!("建不了備份資料夾 {}：{e}", dir.display()))?;
        Ok(Backups { dir, written: Mutex::new(HashSet::new()) })
    }

    /// 有成功的變更後呼叫（變更、匯入、還原、銷毀都走這裡）：照目前的資料庫寫今天的 daily，只留最近 14 天。
    /// 今天的 daily 已經在、又不是這次執行寫的（前一次執行寫的：同一天重開，或當機後重開），先把它改名成
    /// `snap-<now>-restart.db` 另存，再寫新的：當機回捲時，前一次執行寫的那份是回捲掉的變更唯一的副本，
    /// 另存起來就不會被回捲後的資料庫蓋掉。啟動時跟資料庫比過、內容一樣的（正常重開）已經當成這次執行寫的
    /// （見 `adopt_if_unchanged`），照常覆寫、不另存。
    /// 改名失敗（多半是被別的程式開著）就回錯誤、這次不寫今天的 daily，下次寫入再試：永遠不覆寫別次執行的檔。
    pub fn after_change(&self, store: &Store, today: &str, now_ms: i64) -> Result<(), String> {
        let name = format!("daily-{today}.db");
        let path = self.dir.join(&name);
        let mut written = self.written.lock().unwrap_or_else(|p| p.into_inner());
        let mut errors = Vec::new();
        if !written.contains(&name) && path.exists() {
            match self.set_aside(&name, now_ms) {
                Ok(Err(e)) => errors.push(e),
                Ok(Ok(())) => {}
                Err(e) => return Err(e),
            }
        }
        if let Err(e) = store.backup_to(&path) {
            errors.insert(0, e);
            return Err(errors.join("；"));
        }
        written.insert(name.clone());
        drop(written);
        // 最舊留到 13 天前：今天＋前 13 天＝14 天
        let aged = days_before_key(today, KEEP_DAILY_DAYS - 1).map(|oldest| Aged {
            oldest,
            always: KEEP_DAILY_ALWAYS,
            future_too: true,
        });
        if let Err(e) =
            self.prune("daily-", KEEP_DAILY_CAP, &name, today_key(today).unwrap_or(i64::MAX), aged, daily_key, |_| true)
        {
            errors.push(e);
        }
        if errors.is_empty() { Ok(()) } else { Err(errors.join("；")) }
    }

    /// 啟動時（還沒有任何變更）呼叫：今天的 daily 是前一次執行寫的、但內容跟目前的資料庫一樣（正常重開，例如部署換版），
    /// 它就不是誰唯一的副本，當成這次執行寫的，之後照常覆寫、不另存成 restart 快照。
    /// 不一樣（當機回捲掉的變更、升級前的格式）或讀不了，就照舊在第一次寫 daily 前另存
    pub fn adopt_if_unchanged(&self, store: &Store, today: &str) {
        let name = format!("daily-{today}.db");
        let path = self.dir.join(&name);
        if !path.exists() {
            return;
        }
        match store.same_content_as(&path) {
            Ok(true) => {
                self.written.lock().unwrap_or_else(|p| p.into_inner()).insert(name);
            }
            Ok(false) => {}
            Err(e) => crate::log(&format!("比對 {name} 與資料庫失敗，照舊在第一次寫入前另存：{e}")),
        }
    }

    /// 前一次執行寫的 `name` 另存成 restart 快照（改名：內容與修改時間不變），再輪替 restart 快照。
    /// 改名失敗回 Err（這次不寫今天的 daily）；成功時回傳輪替的結果（失敗不擋寫入，顯示在畫面頂端）
    fn set_aside(&self, name: &str, now_ms: i64) -> Result<Result<(), String>, String> {
        let snap = self.free_snapshot(now_ms, RESTART_REASON);
        let snap_name = file_name(&snap);
        if let Err(e) = std::fs::rename(self.dir.join(name), &snap) {
            crate::log(&format!("{name} 是助手重開前寫的，另存成 {snap_name} 失敗，這次先不更新它：{e}"));
            return Err(format!(
                "今天的每日備份 {name} 是助手重開前寫的，要先另存成快照才能更新，但改名失敗（可能正被別的程式開著），這次沒有更新它，下次變更時會再試（詳情記在 lam.log）"
            ));
        }
        crate::log(&format!("{name} 是助手重開前寫的，另存成 {snap_name} 再照目前的資料寫今天的"));
        Ok(self.prune_snapshots(now_ms, &snap))
    }

    /// 建快照但先不輪替舊的：匯入、還原、升級要等寫入成功才輪替（失敗時呼叫端刪掉這份），輪替失敗也不讓寫入失敗。回傳快照的路徑。
    /// 同一毫秒已有快照就往後挪，不覆寫它（連續還原時，前一份快照才是還原前的狀態）。
    pub fn snapshot_unpruned(&self, store: &Store, now_ms: i64, reason: &str) -> Result<PathBuf, String> {
        let path = self.free_snapshot(now_ms, reason);
        store.backup_to(&path)?;
        Ok(path)
    }

    /// 還沒用過的快照檔名：同一毫秒已有快照就往後挪
    fn free_snapshot(&self, now_ms: i64, reason: &str) -> PathBuf {
        let mut ms = now_ms;
        loop {
            let p = self.dir.join(format!("snap-{ms}-{reason}.db"));
            if !p.exists() {
                return p;
            }
            ms += 1;
        }
    }

    /// 輪替快照；`just_made` 是剛建的那份，一定留著（時鐘往回調時它的時間戳最小，照時間排會先被刪）。
    /// 每種原因各自輪替：連續還原幾次，不會把匯入前的快照擠掉。一般留 3 份；restart 快照留最近 3 天的、最多 10 份。
    pub fn prune_snapshots(&self, now_ms: i64, just_made: &Path) -> Result<(), String> {
        let name = file_name(just_made);
        let reason = name.strip_prefix("snap-").and_then(|r| r.split_once('-')).map_or("", |(_, r)| r);
        let (keep, aged) = if reason.strip_suffix(".db") == Some(RESTART_REASON) {
            (
                KEEP_RESTART,
                Some(Aged {
                    oldest: now_ms.saturating_sub(KEEP_RESTART_MS),
                    always: KEEP_RESTART_ALWAYS,
                    future_too: false,
                }),
            )
        } else {
            (KEEP_SNAPSHOTS, None)
        };
        self.prune("snap-", keep, &name, now_ms, aged, snap_key, |n| n.ends_with(&format!("-{reason}")))
    }

    /// 刪掉當機（寫到一半被結束）留下的暫存副本：備份資料夾裡的 `*.db.tmp` 與它的 `-journal`（寫備份時都先寫它）。
    /// 它們是完整的資料庫副本，又不在 `list()` 裡、不會被輪替。啟動時呼叫，刪不掉就等下次。
    pub fn clean_leftovers(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().contains(".db.tmp") && e.path().is_file() {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    pub fn list(&self) -> Result<Vec<BackupInfo>, String> {
        let mut out: Vec<BackupInfo> = self
            .names()?
            .into_iter()
            .filter_map(|name| {
                let stem = name.strip_suffix(".db")?;
                if let Some(date) = stem.strip_prefix("daily-") {
                    let created_at = modified_ms(&self.dir.join(&name));
                    return Some(BackupInfo { label: date.to_string(), kind: "daily", created_at, name });
                }
                let rest = stem.strip_prefix("snap-")?;
                let (ms, reason) = rest.split_once('-')?;
                let created_at = ms.parse().ok()?;
                Some(BackupInfo { label: reason.to_string(), kind: "snapshot", created_at, name })
            })
            .collect();
        out.sort_by_key(|b| std::cmp::Reverse(b.created_at));
        Ok(out)
    }

    /// 只接受 list() 列得出來的名字，避免路徑跳出備份資料夾。
    pub fn path_of(&self, name: &str) -> Result<PathBuf, String> {
        if self.list()?.iter().any(|b| b.name == name) {
            Ok(self.dir.join(name))
        } else {
            Err(format!("找不到備份 {name}"))
        }
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        let path = self.path_of(name)?;
        std::fs::remove_file(path).map_err(|_| "刪不了這份備份，可能正被其他程式使用".to_string())?;
        self.written.lock().unwrap_or_else(|p| p.into_inner()).remove(name);
        Ok(())
    }

    fn names(&self) -> Result<Vec<String>, String> {
        let entries = std::fs::read_dir(&self.dir).map_err(|e| format!("讀不到備份資料夾：{e}"))?;
        Ok(entries
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.ends_with(".db") && (n.starts_with("daily-") || n.starts_with("snap-")))
            .collect())
    }

    /// 同一類（`prefix` 開頭、`same_kind` 認得的）只留 `keep` 份：剛寫的 `just_written` 一定留，其餘依檔名裡的時間由新到舊。
    /// `aged`：最新的 `always` 份（含剛寫的）之外，時間早於 `oldest` 的（restart 快照超過 3 天、daily 超過 14 天）不論名額都刪。
    /// 時間晚於 `now` 的（時鐘曾經跑快時寫的）排在所有正常的後面，不佔正常備份的名額，有空位才留
    /// （`future_too`：沒有份數名額的 daily 改成跟太舊的一樣，最新 `always` 份之外就刪）；
    /// 看不懂時間的排最後。一份刪不掉不擋其他份，全部試完才把刪不掉的列在錯誤裡。
    #[allow(clippy::too_many_arguments)]
    fn prune(
        &self,
        prefix: &str,
        keep: usize,
        just_written: &str,
        now: i64,
        aged: Option<Aged>,
        key: fn(&str) -> Option<i64>,
        same_kind: impl Fn(&str) -> bool,
    ) -> Result<(), String> {
        let mut rest: Vec<(u8, i64, String)> = self
            .names()?
            .into_iter()
            .filter(|n| n.starts_with(prefix) && n != just_written && same_kind(n))
            .map(|n| match key(&n[prefix.len()..]) {
                Some(k) if k <= now => (0, k, n),
                Some(k) => (1, k, n),
                None => (2, 0, n),
            })
            .collect();
        rest.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        let failed: Vec<String> = rest
            .into_iter()
            .enumerate()
            .filter(|(i, (bucket, k, _))| {
                *i + 1 >= keep
                    || aged.is_some_and(|a| {
                        *i + 1 >= a.always && ((*bucket == 0 && *k < a.oldest) || (a.future_too && *bucket != 0))
                    })
            })
            .filter_map(|(_, (_, _, name))| {
                std::fs::remove_file(self.dir.join(&name)).err().map(|e| format!("{name}（{e}）"))
            })
            .collect();
        if failed.is_empty() { Ok(()) } else { Err(format!("刪不掉舊備份：{}", failed.join("、"))) }
    }
}

/// 依時間輪替的規則（見 `Backups::prune`）
#[derive(Clone, Copy)]
struct Aged {
    oldest: i64,
    always: usize,
    future_too: bool,
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// `daily-` 後面的日期（`2026-11-03.db`）→ 20261103
fn daily_key(rest: &str) -> Option<i64> {
    today_key(rest.strip_suffix(".db")?)
}

/// `date`（`2026-11-07`）往前 `days` 天的日期鍵（20261024）；比它小的 daily 超過保留期
fn days_before_key(date: &str, days: u64) -> Option<i64> {
    let d = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?.checked_sub_days(chrono::Days::new(days))?;
    today_key(&d.format("%Y-%m-%d").to_string())
}

fn today_key(date: &str) -> Option<i64> {
    let digits: String = date.chars().filter(|c| *c != '-').collect();
    if date.len() != 10 || digits.len() != 8 {
        return None;
    }
    digits.parse().ok()
}

/// `snap-` 後面的毫秒（`1790000000000-before-import.db`）。用數值比，不用字典序：位數不同時字典序不等於時間序
fn snap_key(rest: &str) -> Option<i64> {
    rest.split_once('-')?.0.parse().ok()
}

fn modified_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}
