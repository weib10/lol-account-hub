// 帳號狀態同步：只同步目前登入且已連結的帳號，只動 status 欄位。讀不到的項目保留舊值。
// 觸發點：LoL 客戶端開起來、一場結束後離開 EndOfGame、使用者手動（和牌位一起）。
use std::sync::Arc;

use serde::Serialize;

use crate::app::{App, AppResult, ErrorKind, err};
use crate::model::{GameBan, RankError, StatusSnapshot};
use crate::platform::{AccountStatus, ClientState};

#[derive(Clone, Debug, Serialize)]
pub struct StatusOutcome {
    pub account_id: String,
    /// 每一項都讀到
    pub ok: bool,
    pub message: String,
    /// 有項目因為同時進行、較晚開始的另一次同步已經寫進值而沒寫（見 `rank::ReadOrder`）。`ok` 照舊只說讀到沒有；
    /// 背景同步看到它就再試一次（`request_sync`）
    pub superseded: bool,
    /// 這個帳號登入階段就被停權（LoL 登不進去，其他項目讀不到）；已寫進「停權」，不用再重試
    pub banned: bool,
}

/// 帳號狀態的每一項（也是 `rank::ReadOrder` 逐項比先後的鍵）
const FIELDS: [&str; 10] =
    ["等級", "藍粉", "RP", "英雄", "造型", "榮譽等級", "停權", "聊天限制", "排位限制", "行為警告"];

/// 登入階段被停權時帳號狀態的說明（取代「讀不到召喚師資料：回應 404」）
const BANNED_MESSAGE: &str = "帳號被停權，Riot 不讓它登入遊戲，只記下停權、其他項目沿用舊值";

/// 一次讀取併進快照的結果
struct Merge<'a> {
    /// 這一項已經有較晚開始的讀取寫進值了（這次讀到的這一項是舊的，不寫）
    stale: &'a dyn Fn(&'static str) -> bool,
    read: usize,
    failed: Vec<String>,
    /// 寫進去的項目
    written: Vec<&'static str>,
    /// 沒讀到、也沒被較新的讀取蓋過的項目（錯誤要記的）
    fresh_failed: bool,
    superseded: bool,
}

impl Merge<'_> {
    fn take<T>(&mut self, slot: &mut Option<T>, result: Result<T, String>, label: &'static str) {
        self.take_with(result, label, |v| *slot = Some(v));
    }

    /// 一項有好幾個欄位時用：讀到、而且沒被較晚那次蓋過，才呼叫 `write` 一次寫完，欄位不會各走各的
    fn take_with<T>(&mut self, result: Result<T, String>, label: &'static str, write: impl FnOnce(T)) {
        let stale = (self.stale)(label);
        self.superseded |= stale;
        match result {
            Ok(v) => {
                self.read += 1;
                if !stale {
                    write(v);
                    self.written.push(label);
                }
            }
            Err(e) => {
                self.failed.push(format!("{label}：{e}"));
                self.fresh_failed |= !stale;
            }
        }
    }
}

/// 把讀到的項目併進快照，沒讀到的保留舊值並記下原因；`stale` 的項目不動（見 `Merge`）。
/// `ban` 是 Riot Client 說的停權期限（LCU 只說有沒有）。
fn apply<'a>(
    s: &mut StatusSnapshot,
    r: AccountStatus,
    ban: Option<GameBan>,
    now: i64,
    stale: &'a dyn Fn(&'static str) -> bool,
) -> Merge<'a> {
    let mut m =
        Merge { stale, read: 0, failed: Vec::new(), written: Vec::new(), fresh_failed: false, superseded: false };
    let (be, rp) = match r.wallet {
        Ok(w) => (Ok(w.blue_essence), Ok(w.rp)),
        Err(e) => (Err(e.clone()), Err(e)),
    };
    m.take(&mut s.level, r.level, "等級");
    m.take(&mut s.blue_essence, be, "藍粉");
    m.take(&mut s.rp, rp, "RP");
    m.take(&mut s.champions, r.champions, "英雄");
    m.take(&mut s.skins, r.skins, "造型");
    m.take(&mut s.honor_level, r.honor_level, "榮譽等級");
    m.take_with(r.banned, "停權", |b| s.set_ban(b, ban, now));
    // 細節跟「有沒有」是同一項：一起寫，沒讀到或被較晚那次蓋過就一起留著舊的，不會出現「有限制」配上別次的到期時間
    m.take_with(r.chat, "聊天限制", |c| {
        s.chat_restricted = Some(c.restricted());
        s.chat_until = c.until;
        s.chat_games = c.games;
    });
    m.take(&mut s.ranked_restricted, r.ranked_restricted, "排位限制");
    m.take_with(r.warnings, "行為警告", |w| {
        s.warnings = Some(w.kinds);
        s.penalties = w.penalties;
    });
    m
}

/// 同步一次。`record_error = false` 用在還會重試的中間嘗試，避免畫面閃出暫時性錯誤。
pub fn sync_current(app: &App, record_error: bool) -> AppResult<StatusOutcome> {
    let ClientState::SignedIn(id) = app.riot.client_state() else {
        return err(ErrorKind::Conflict, "目前沒有已登入的帳號");
    };
    if app.store().find_by_puuid(&id.puuid)?.is_none() {
        return err(ErrorKind::Conflict, "目前登入的帳號還沒連結到任何紀錄");
    }
    // 先問 LoL 再拿 store 鎖：要讀好幾個端點，持鎖等會卡住所有 API 和切帳。
    // 這段期間可能切了帳號：LoL 回報的登入者不是一開始問到的那個，讀到的就是別人的狀態，不寫進這筆（同 `rank::sync_current`）
    // 讀之前 LoL 就沒開，讀不到是預期的、不記錯誤（見 `App::league_closed`）；只有要記錯誤的那次才問。
    // 問到的狀態留著給 `App::league_was_closing`：讀之前 LCU 有回應，讀的時候才找不到 lockfile，才是關閉途中
    let before = record_error.then(|| app.riot.league_state());
    let record_error = before.as_ref().is_some_and(|b| !matches!(b, crate::platform::LeagueState::NotRunning));
    let seq = app.league_reads.start();
    let read = match app.riot.account_status() {
        Ok(r) if r.puuid == id.puuid => Ok(r.data),
        Ok(_) => return err(ErrorKind::Conflict, crate::rank::SWITCHED),
        Err(e) => Err(e),
    };
    // 讀不到時多問一次：登入階段就被停權的帳號，LoL 永遠是「沒有登入」，其他項目全讀不到，只有 active-ban 看得到
    let banned = read.is_err() && crate::rank::login_banned(app, &id.puuid);
    // 讀的時候 LoL 正在關（`App::league_was_closing`）：跟讀之前就沒開一樣不記
    let record_error = record_error
        && !(!banned && matches!(&read, Err(e) if before.as_ref().is_some_and(|b| app.league_was_closing(e, b))));
    // LCU 只說有沒有停權，到什麼時候要問 Riot Client；問不到就只記有停權
    let ban = if banned || matches!(&read, Ok(r) if r.banned == Ok(true)) {
        app.riot.riot_ban(&id.puuid).ok().flatten()
    } else {
        None
    };
    let store = app.store();
    let Some(mut account) = store.find_by_puuid(&id.puuid)? else {
        return err(ErrorKind::Conflict, "目前登入的帳號還沒連結到任何紀錄");
    };
    let now = app.now();
    // 逐項：同時還有一次較晚開始的同步、已經把這一項寫進去了，這次讀到的這一項比較舊，不蓋掉它（見 `rank::ReadOrder`）
    let stale = |field: &'static str| app.league_reads.superseded(field, &id.puuid, seq);
    let (written, fresh_failed, superseded, ok, message) = match read {
        Ok(r) => {
            let m = apply(&mut account.status, r, ban, now, &stale);
            let message = match (m.failed.is_empty(), m.read > 0) {
                (true, _) => "帳號狀態已更新".to_string(),
                (false, true) => format!("部分項目沒讀到，沿用舊值：{}", m.failed.join("；")),
                (false, false) => format!("帳號狀態讀取失敗：{}", m.failed.join("；")),
            };
            (m.written, m.fresh_failed, m.superseded, m.failed.is_empty(), message)
        }
        Err(_) if banned => {
            // 停權就是讀不到的原因：寫進「停權」（這一項被較晚那次讀到的蓋過就不動），其他項目保留舊值，也不記成讀取錯誤
            let superseded = stale("停權");
            if !superseded {
                account.status.set_ban(true, ban, now);
            }
            let written = if superseded { Vec::new() } else { vec!["停權"] };
            (written, false, superseded, false, BANNED_MESSAGE.to_string())
        }
        Err(e) => {
            let superseded = FIELDS.iter().any(|f| stale(f));
            let fresh_failed = !FIELDS.iter().all(|f| stale(f));
            (Vec::new(), fresh_failed, superseded, false, format!("帳號狀態讀取失敗：{e}"))
        }
    };
    let any = !written.is_empty();
    if any {
        account.status.synced_at = Some(now);
    }
    // 停權與限制各自記讀到的時間：這次沒讀到（或被較晚那次蓋過）的那項保留它自己的時間
    let r = &mut account.status.read_at;
    for (label, slot) in [
        ("停權", &mut r.banned),
        ("聊天限制", &mut r.chat_restricted),
        ("排位限制", &mut r.ranked_restricted),
        ("行為警告", &mut r.warnings),
    ] {
        if written.contains(&label) {
            *slot = Some(now);
        }
    }
    // 沒有「這次沒讀到、也沒有較晚那次讀到」的項目：每一項現在都是讀到的值（這次的，或較晚那次的），舊錯誤清掉、這次的也不記（D1：
    // 原本只在這次每一項都讀到時才清，沒讀到的剛好都被較晚那次補上時，舊錯誤會一直掛著）
    let record = !ok && record_error && fresh_failed;
    // 只確認到停權時，必須真的寫進停權結果，才能清掉舊的讀取錯誤。
    let clear_error = !fresh_failed && (!banned || any);
    let cleared = clear_error && account.status.last_error.take().is_some();
    if record {
        account.status.last_error = Some(RankError { at: now, message: message.clone() });
    }
    for field in written {
        app.league_reads.wrote(field, &id.puuid, seq);
    }
    let outcome = StatusOutcome { account_id: account.id.clone(), ok, message, superseded, banned };
    if any || record || cleared {
        account.updated_at = now;
        store.save(&account)?;
        app.changed(&store, vec![account.id.clone()]);
    }
    Ok(outcome)
}

/// 在背景同步，有項目沒讀到、或被同時進行的另一次同步蓋過（`superseded`）就重試（和牌位共用重試設定）。
/// LoL 剛開起來時庫存、行為插件還沒載入，前幾次常常讀不到。
pub fn request_sync(app: &Arc<App>) {
    crate::rank::retry_in_background(app, |app, last| match sync_current(app, last) {
        Ok(o) => (o.ok || o.banned) && !o.superseded,
        Err(e) => e.kind == ErrorKind::Conflict,
    });
}
