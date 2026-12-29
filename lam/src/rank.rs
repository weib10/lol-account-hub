// 牌位同步：同步目前登入且已連結的帳號，順便更新同伺服器其他帳號的牌位（見 `sync_others`）。單雙與彈性各自寫入；失敗只記錯誤，不動舊值與成功時間。
// 觸發點：切帳完成、LoL 客戶端開起來、賽後（gameflow 進入 EndOfGame）、使用者手動。
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::app::{App, AppResult, ErrorKind, Event, LeagueSeen, err};
use crate::model::{Decay, RankError, RankSnapshot, RankState, RankValue};
use crate::platform::{ClientState, LeagueState};

/// 讀 LoL 的途中切了帳號：讀到的不是要同步的那個帳號的資料。回 Conflict，背景重試就停（切帳完成後會另外同步）
pub(crate) const SWITCHED: &str = "讀取途中切換了帳號，這次沒有更新";

/// LCU 路徑裡的 puuid 只允許識別碼字元，避免 `../` 或查詢字串打到別的端點。測試用的合成 id 也符合這條
pub fn safe_puuid(puuid: &str) -> bool {
    let n = puuid.len();
    (1..=128).contains(&n) && puuid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 把 puuid 放進 URL 路徑。RFC 3986 的 unreserved 字元原樣保留；已通過 `safe_puuid` 的識別碼會原樣通過
pub fn encode_puuid(puuid: &str) -> String {
    let mut out = String::with_capacity(puuid.len());
    for b in puuid.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 同一個帳號的兩次同步重疊時（賽後同步、手動同步、切帳後同步），先開始的那次可能最後才寫，把舊的值蓋回去（併發 C7）。
/// 讀 LoL 之前拿一個遞增的序號，寫入時（握著 store 鎖）**逐項**比：這一項（單雙、彈性、帳號狀態的每個欄位）
/// 已經有較晚開始的讀取寫進讀到的值，這次讀到的這一項就是舊的，不寫（連錯誤也不記）。
/// 記錄已寫入的成功讀值與確認停權的牌位原因。暫時性讀取失敗不佔用序號，較早那次還能補寫讀到的值（閘門 C1）。
/// 只在記憶體裡：重開之後沒有還在進行的讀取
#[derive(Default)]
pub(crate) struct ReadOrder {
    next: AtomicU64,
    /// （項目、puuid）→ 寫進讀到的值的那次讀取的序號
    written: Mutex<HashMap<(&'static str, String), u64>>,
}

impl ReadOrder {
    /// 開始讀之前呼叫
    pub(crate) fn start(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 握著 store 鎖呼叫：`field` 已經有較晚開始的讀取寫進值了（這次讀到的這一項是舊的）
    pub(crate) fn superseded(&self, field: &'static str, puuid: &str, seq: u64) -> bool {
        let written = self.written.lock().unwrap_or_else(|p| p.into_inner());
        written.get(&(field, puuid.to_string())).is_some_and(|last| *last > seq)
    }

    /// 握著 store 鎖呼叫：這次讀到的 `field` 寫進去了
    pub(crate) fn wrote(&self, field: &'static str, puuid: &str, seq: u64) {
        let mut written = self.written.lock().unwrap_or_else(|p| p.into_inner());
        let last = written.entry((field, puuid.to_string())).or_insert(0);
        *last = (*last).max(seq);
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SyncOutcome {
    pub account_id: String,
    pub solo_ok: bool,
    pub flex_ok: bool,
    pub changed: bool,
    /// 有佇列的本季勝敗跟上次不同（兩次都讀到勝敗才比）
    pub record_changed: bool,
    /// 有佇列這次跟上次都讀到勝敗：沒有的話賽後同步不等勝敗（舊資料、LCU 沒給）
    pub record_tracked: bool,
    pub message: String,
    /// 有項目因為同時進行、較晚開始的另一次同步已經寫進值而沒寫（見 `ReadOrder`）。`solo_ok`／`flex_ok` 照舊只說讀到沒有；
    /// 背景同步看到它就再試一次（`request_sync`）
    pub superseded: bool,
    /// 這個帳號登入階段就被停權，讀不到牌位是因為這個（見 `login_banned`）：不用再重試
    pub banned: bool,
    /// 有佇列的牌位會衰退、這次卻沒讀到天數（LoL 剛開，天數晚到）：背景同步再試（`request_sync`）
    pub decay_unread: bool,
}

/// 讀不到時多問一次：登入階段就被停權的帳號，LoL 永遠是「沒有登入」，要靠 `active-ban` 認出來。
/// 一併確認 Riot Client 現在登入的還是 `puuid`（問的途中切了帳號，LoL 也跟著換了，這個訊號就不是這個帳號的）
pub(crate) fn login_banned(app: &App, puuid: &str) -> bool {
    app.riot.login_banned() && matches!(app.riot.client_state(), ClientState::SignedIn(id) if id.puuid == puuid)
}

/// 登入階段被停權時，牌位讀不到的原因（取代「讀不到召喚師資料：回應 404」）
pub(crate) const BANNED_NO_RANK: &str = "帳號被停權，Riot 不讓它登入遊戲，所以讀不到牌位";

/// 這次讀到的跟上次比：牌位（`rank`）、本季勝敗（`record`，兩次都有勝敗才比，`record_tracked`）各自有沒有變
#[derive(Clone, Copy, Default)]
struct Change {
    rank: bool,
    record: bool,
    record_tracked: bool,
}

fn apply(
    snapshot: &mut RankSnapshot,
    result: &Result<Option<RankValue>, String>,
    now: i64,
    record_error: bool,
) -> Change {
    match result {
        Ok(value) => {
            let next = match value {
                Some(v) => RankSnapshot {
                    state: RankState::Ranked,
                    tier: Some(v.tier.clone()),
                    division: v.division.clone(),
                    lp: Some(v.lp),
                    wins: v.wins,
                    losses: v.losses,
                    decay_days: match v.decay {
                        Decay::Days(n) => Some(n),
                        Decay::Unread => snapshot.decay_days,
                        Decay::None => None,
                    },
                    decay_read_at: match v.decay {
                        Decay::Days(_) => Some(now),
                        Decay::Unread => snapshot.decay_read_at,
                        Decay::None => None,
                    },
                    ..Default::default()
                },
                None => RankSnapshot { state: RankState::Unranked, ..Default::default() },
            };
            // 牌位與勝敗分開算：賽後同步兩邊都等（`request_sync`），LP、勝敗哪邊先更新都不會停在舊的那邊
            let rank = (&snapshot.state, &snapshot.tier, &snapshot.division, snapshot.lp)
                != (&next.state, &next.tier, &next.division, next.lp);
            let before = snapshot.wins.zip(snapshot.losses);
            let after = next.wins.zip(next.losses);
            let record_tracked = before.is_some() && after.is_some();
            let change = Change { rank, record: record_tracked && before != after, record_tracked };
            *snapshot = RankSnapshot { synced_at: Some(now), last_error: None, ..next };
            change
        }
        Err(message) => {
            if record_error {
                snapshot.last_error = Some(RankError { at: now, message: message.clone() });
            }
            Change::default()
        }
    }
}

/// 同步一次。`record_error = false` 用在還會重試的中間嘗試，避免畫面閃出暫時性錯誤。
pub fn sync_current(app: &App, record_error: bool) -> AppResult<SyncOutcome> {
    let ClientState::SignedIn(id) = app.riot.client_state() else {
        return err(ErrorKind::Conflict, "目前沒有已登入的帳號");
    };
    app.saw_signed_in(&id.puuid);
    if app.store().find_by_puuid(&id.puuid)?.is_none() {
        return err(ErrorKind::Conflict, "目前登入的帳號還沒連結到任何紀錄");
    }
    // 先問 LoL 再拿 store 鎖：這個請求最多等幾秒，持鎖等會卡住所有 API 和切帳。
    // 這段期間可能切了帳號：LoL 回報的登入者不是一開始問到的那個，讀到的就是別人的牌位，不寫進這筆
    // 讀之前 LoL 就沒開，讀不到是預期的、不記錯誤（見 `App::league_closed`）；只有要記錯誤的那次才問。
    // 問到的狀態留著給 `App::league_was_closing`：讀之前 LCU 有回應，讀的時候才找不到 lockfile，才是關閉途中
    let before = record_error.then(|| app.riot.league_state());
    let record_error = before.as_ref().is_some_and(|b| !matches!(b, LeagueState::NotRunning));
    let seq = app.league_reads.start();
    let (mut banned, mut closing) = (false, false);
    let (solo, flex) = match app.riot.ranked_stats() {
        Ok(read) if read.puuid == id.puuid => (read.data.solo, read.data.flex),
        Ok(_) => return err(ErrorKind::Conflict, SWITCHED),
        Err(e) => {
            banned = login_banned(app, &id.puuid);
            closing = record_error && !banned && before.as_ref().is_some_and(|b| app.league_was_closing(&e, b));
            let e = if banned { BANNED_NO_RANK.to_string() } else { e };
            (Err(e.clone()), Err(e))
        }
    };
    // 停權不是暫時的、認出來背景就不再重試：中間嘗試也要把原因記下來，不然畫面上留著上一次的 404
    // 讀的時候 LoL 正在關（`App::league_was_closing`）：跟讀之前就沒開一樣不記
    let record_error = record_error && !closing || banned;
    let store = app.store();
    let Some(mut account) = store.find_by_puuid(&id.puuid)? else {
        return err(ErrorKind::Conflict, "目前登入的帳號還沒連結到任何紀錄");
    };
    // 逐項：同時還有一次較晚開始的同步、已經把這一項寫進去了，這次讀到的這一項比較舊，不蓋掉它（連錯誤也不記，見 `ReadOrder`）
    let now = app.now();
    let (mut change, mut writes, mut superseded) = (Change::default(), false, false);
    let mut observed_fields = Vec::new();
    for (field, snapshot, result) in
        [("rank_solo", &mut account.rank_solo, &solo), ("rank_flex", &mut account.rank_flex, &flex)]
    {
        if app.league_reads.superseded(field, &id.puuid, seq) {
            superseded = true;
            continue;
        }
        if result.is_ok() || record_error {
            let c = apply(snapshot, result, now, record_error);
            change = Change {
                rank: change.rank || c.rank,
                record: change.record || c.record,
                record_tracked: change.record_tracked || c.record_tracked,
            };
            writes = true;
        }
        if result.is_ok() || banned {
            observed_fields.push(field);
        }
    }
    let outcome = SyncOutcome {
        superseded,
        banned,
        decay_unread: [&solo, &flex].iter().any(|r| matches!(r, Ok(Some(v)) if v.decay == Decay::Unread)),
        account_id: account.id.clone(),
        solo_ok: solo.is_ok(),
        flex_ok: flex.is_ok(),
        changed: change.rank,
        record_changed: change.record,
        record_tracked: change.record_tracked,
        message: match (&solo, &flex) {
            (Ok(_), Ok(_)) => "牌位已更新".into(),
            (Err(e), Ok(_)) => format!("單雙更新失敗：{e}"),
            (Ok(_), Err(e)) => format!("彈性更新失敗：{e}"),
            (Err(e), Err(_)) => format!("牌位更新失敗：{e}"),
        },
    };
    if writes {
        account.updated_at = now;
        store.save(&account)?;
        for field in observed_fields {
            app.league_reads.wrote(field, &id.puuid, seq);
        }
        app.changed(&store, vec![account.id.clone()]);
    }
    drop(store);
    if writes && (solo.is_ok() && flex.is_ok() || record_error) {
        app.emit(Event::Sync {
            account_id: outcome.account_id.clone(),
            ok: solo.is_ok() && flex.is_ok(),
            message: outcome.message.clone(),
        });
    }
    Ok(outcome)
}

/// 用目前登入的 LoL 查同伺服器其他帳號的牌位，不必切過去。回傳更新了幾筆。
/// 沒讀到就維持原樣、不記錯誤：這是順便做的，那個帳號自己登入時照常同步。
/// 每一筆查之前、查之後都核對還是同一個登入與區服；切帳進行中就停，避免把新客戶端的結果寫進舊的那次。
pub fn sync_others(app: &App) -> AppResult<usize> {
    if app.job().is_some_and(|j| !j.finished()) {
        return Ok(0);
    }
    let ClientState::SignedIn(id) = app.riot.client_state() else {
        return Ok(0);
    };
    let Some(region) = id.region.filter(|r| !r.is_empty()) else { return Ok(0) };
    let others: Vec<String> = app
        .store()
        .list()?
        .into_iter()
        .filter(|a| a.region.as_ref().is_some_and(|r| r.trim().eq_ignore_ascii_case(region.trim())))
        .filter_map(|a| a.session.map(|s| s.puuid))
        .filter(|p| *p != id.puuid && safe_puuid(p))
        .collect();
    let mut updated = 0;
    for puuid in others {
        // 切帳進行中、或登入者／區服已經不是開始時那個：後面的查詢會走新客戶端，停下來，已寫入的維持原樣
        if !same_login(app, &id.puuid, &region) {
            break;
        }
        // 跟 `sync_current` 一樣先問 LoL 再拿 store 鎖，寫入前逐項比先後
        let seq = app.league_reads.start();
        let Ok(read) = app.riot.ranked_stats_of(&puuid) else {
            if !same_login(app, &id.puuid, &region) {
                break;
            }
            continue;
        };
        // 查的途中切了帳號，或 LCU 登入的不是 Riot Client 那個帳號：這筆不能寫
        if read.puuid != id.puuid || !same_login(app, &id.puuid, &region) {
            break;
        }
        let read = read.data;
        let store = app.store();
        let Some(mut account) = store.find_by_puuid(&puuid)? else { continue };
        let now = app.now();
        let mut fields = Vec::new();
        for (field, snapshot, result) in
            [("rank_solo", &mut account.rank_solo, read.solo), ("rank_flex", &mut account.rank_flex, read.flex)]
        {
            // 空的分不出是未定級還是 LoL 沒給（2026-12-29 實機有一筆保存著白銀、查到是空的），不拿來蓋掉保存的
            let Ok(Some(mut value)) = result else { continue };
            if app.league_reads.superseded(field, &puuid, seq) || lags_behind(snapshot, &value, now) {
                continue;
            }
            value.losses = losses_still_true(snapshot, &value);
            apply(snapshot, &Ok(Some(value)), now, false);
            fields.push(field);
        }
        if fields.is_empty() {
            continue;
        }
        account.updated_at = now;
        store.save(&account)?;
        for field in fields {
            app.league_reads.wrote(field, &puuid, seq);
        }
        app.changed(&store, vec![account.id]);
        updated += 1;
    }
    Ok(updated)
}

/// 還是開始查其他帳號時的那個登入、同一個區服，而且沒有切帳在跑
fn same_login(app: &App, puuid: &str, region: &str) -> bool {
    if app.job().is_some_and(|j| !j.finished()) {
        return false;
    }
    match app.riot.client_state() {
        ClientState::SignedIn(now) => {
            now.puuid == puuid && now.region.as_ref().is_some_and(|r| r.trim().eq_ignore_ascii_case(region.trim()))
        }
        _ => false,
    }
}

/// 一天內才讀過的保存值，這次查到的比較舊就不寫。
/// 同一季勝場只會變多：勝場變少就是 LoL 還沒跟上。
/// 敗場被拿掉了，輸掉或衰退時勝場可以不變、牌位只會往下（或不動）。勝場相同、這次牌位卻比較高，也是還沒跟上。
/// 隔更久才變少或變低的當成換季
fn lags_behind(saved: &RankSnapshot, read: &RankValue, now: i64) -> bool {
    let recent = saved.synced_at.is_some_and(|t| now - t < 86_400_000);
    if !recent {
        return false;
    }
    if matches!((saved.wins, read.wins), (Some(saved), Some(read)) if read < saved) {
        return true;
    }
    matches!((saved.wins, read.wins), (Some(saved), Some(read)) if read == saved) && rank_above(read, saved)
}

/// 這次讀到的牌位比保存的高（牌位、階級或 LP）。用三欄比，不用加總：大師以上 LP 可以超過 400，加總會跨到下一個牌位
fn rank_above(read: &RankValue, saved: &RankSnapshot) -> bool {
    let Some(now) = rank_key(&read.tier, read.division.as_deref(), read.lp) else { return false };
    let (Some(tier), Some(lp)) = (saved.tier.as_deref(), saved.lp) else { return false };
    rank_key(tier, saved.division.as_deref(), lp).is_some_and(|was| now > was)
}

fn rank_key(tier: &str, division: Option<&str>, lp: i32) -> Option<(usize, usize, i32)> {
    let t = crate::model::TIERS.iter().position(|x| *x == tier)?;
    if matches!(tier, "MASTER" | "GRANDMASTER" | "CHALLENGER") {
        return Some((t, 0, lp));
    }
    let d = crate::model::DIVISIONS.iter().position(|x| Some(*x) == division)?;
    Some((t, d, lp))
}

/// LoL 不給別人的敗場。牌位、LP、勝場都跟保存的一樣，就當成之後沒打過、保存的敗場還對；
/// 0 LP 輸掉可能什麼都不變，所以 0 LP 不算。其他情況留空，畫面就不顯示勝敗與勝率
fn losses_still_true(saved: &RankSnapshot, read: &RankValue) -> Option<u32> {
    let same = read.lp > 0
        && saved.lp == Some(read.lp)
        && saved.tier.as_ref() == Some(&read.tier)
        && saved.division == read.division
        && read.wins.is_some()
        && saved.wins == read.wins;
    saved.losses.filter(|_| same)
}

/// 在背景更新其他帳號的牌位；已經有一次在跑就不再跑
pub fn request_sync_others(app: &Arc<App>) {
    if app.syncing_others.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        // 中途 panic 也要放開，不然之後都不會再更新
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sync_others(&app)));
        app.syncing_others.store(false, Ordering::SeqCst);
        match result {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => crate::log(&format!("更新其他帳號的牌位失敗：{}", e.message)),
            Err(_) => crate::log("更新其他帳號的牌位時發生內部錯誤"),
        }
    });
}

/// 在背景跑 `attempt(app, last)`，回 true 就停；否則以加倍間隔重試，有上限。牌位與帳號狀態共用。
/// `last` 是最後一次嘗試：這次才把錯誤記下來，避免畫面閃出暫時性錯誤。
pub(crate) fn retry_in_background(app: &Arc<App>, attempt: impl Fn(&Arc<App>, bool) -> bool + Send + 'static) {
    let app = app.clone();
    std::thread::spawn(move || {
        let retries = app.timing.rank_retries;
        for n in 0..=retries {
            let last = n == retries;
            if attempt(&app, last) || last {
                return;
            }
            std::thread::sleep(app.timing.rank_retry * 2u32.pow(n));
        }
    });
}

/// 在背景同步，失敗、（賽後）這場還沒反映出來、或有項目被同時進行的另一次同步蓋過（`superseded`）時重試。
/// 賽後要牌位跟本季勝敗都動了才算反映出來（跨幾次嘗試累計）：LP 先到就再等勝敗，不然勝敗落後一場；勝敗先到就再等 LP，不然停在舊的 LP。
/// 讀不到勝敗（舊資料、LCU 沒給）只等牌位。勝敗動了、再試一次 LP 還是沒動，就是這場本來不動 LP（0 LP 輸掉、降級保護），停
pub fn request_sync(app: &Arc<App>, expect_change: bool) {
    // (牌位動過, 勝敗動過)
    let seen = std::cell::Cell::new((false, false));
    let others = std::cell::Cell::new(false);
    retry_in_background(app, move |app, last| match sync_current(app, last) {
        Ok(o) => {
            let (rank_before, record_before) = seen.get();
            let (rank, record) = (rank_before || o.changed, record_before || o.record_changed);
            seen.set((rank, record));
            let reflected = rank && (record || !o.record_tracked) || record_before;
            let done =
                o.banned || o.solo_ok && o.flex_ok && (reflected || !expect_change) && !o.superseded && !o.decay_unread;
            // 登入或 LoL 剛開：自己的讀到了，LoL 就查得到別人的。賽後只有自己的會變，不查
            if !expect_change && !others.get() && o.solo_ok && o.flex_ok {
                others.set(true);
                request_sync_others(app);
            }
            done
        }
        Err(e) => e.kind == ErrorKind::Conflict,
    });
}

/// 對局中到結算的 phase。從這些離開到其他 phase，就是一場打完了
const GAME_PHASES: [&str; 6] = ["GameStart", "InProgress", "Reconnect", "WaitingForStats", "PreEndOfGame", "EndOfGame"];

/// 背景監看：記住 gameflow phase，LoL 開起來或一場結束時觸發牌位與帳號狀態同步。
/// 也記住 LoL 開著沒、遊戲本體在不在跑（畫面停用按鈕用），有變就通知畫面。
pub fn game_tick(app: &Arc<App>) {
    let state = app.riot.league_state();
    let open = !matches!(state, LeagueState::NotRunning);
    let seen = LeagueSeen { open, game_running: open && app.riot.game_running() };
    let phase = match state {
        LeagueState::Phase(p) => Some(p),
        _ => None,
    };
    let seen_before = std::mem::replace(&mut *app.last_league.lock().unwrap_or_else(|p| p.into_inner()), seen);
    let prev = std::mem::replace(&mut *app.last_phase.lock().unwrap_or_else(|p| p.into_inner()), phase.clone());
    if prev == phase {
        if seen_before != seen {
            app.emit(Event::Status);
        }
        return;
    }
    app.emit(Event::Status);
    match (prev.as_deref(), phase.as_deref()) {
        (None, Some(_)) => {
            request_sync(app, false);
            crate::status::request_sync(app);
        }
        (Some(p), Some("EndOfGame")) if p != "EndOfGame" => request_sync(app, true),
        // 藍粉、等級在結算畫面之後才更新，離開對局時再讀。每 5 秒才看一次 phase，
        // 結算畫面停不到 5 秒就離開時看不到 EndOfGame，所以看「離開對局」而不是「離開 EndOfGame」
        // 牌位同理：沒看到 EndOfGame 就離開了，賽後同步也在這裡補做
        (Some(p), Some(q)) if GAME_PHASES.contains(&p) && !GAME_PHASES.contains(&q) => {
            if p != "EndOfGame" {
                request_sync(app, true);
            }
            crate::status::request_sync(app);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Decay, RankState};

    fn ranked(lp: i32, wins: u32) -> RankSnapshot {
        RankSnapshot {
            state: RankState::Ranked,
            tier: Some("EMERALD".into()),
            division: Some("III".into()),
            lp: Some(lp),
            wins: Some(wins),
            losses: Some(9),
            synced_at: Some(1_000),
            ..Default::default()
        }
    }

    fn read(lp: i32, wins: u32) -> RankValue {
        RankValue {
            tier: "EMERALD".into(),
            division: Some("III".into()),
            lp,
            wins: Some(wins),
            losses: None,
            decay: Decay::None,
        }
    }

    #[test]
    fn a_same_day_lookup_with_fewer_wins_or_a_higher_rank_at_the_same_wins_is_stale() {
        let saved = ranked(20, 10);
        assert!(lags_behind(&saved, &read(40, 9), 1_000));
        assert!(lags_behind(&saved, &read(40, 10), 1_000), "a loss can leave wins unchanged and drop LP");
        assert!(!lags_behind(&saved, &read(8, 10), 1_000), "same wins and lower LP is a new loss or decay");
        assert!(!lags_behind(&saved, &read(40, 11), 1_000), "more wins is a new game");
        assert!(!lags_behind(&saved, &read(40, 10), 1_000 + 86_400_000), "after a day a higher LP is kept");
    }

    #[test]
    fn a_typical_puuid_is_left_unchanged_in_the_lcu_path() {
        assert_eq!(encode_puuid("puuid-a"), "puuid-a");
        assert_eq!(encode_puuid("synthetic-main"), "synthetic-main");
        assert_eq!(encode_puuid("puuid/a"), "puuid%2Fa");
    }

    #[test]
    fn apex_lp_does_not_spill_into_the_next_tier() {
        let gm = RankSnapshot {
            state: RankState::Ranked,
            tier: Some("GRANDMASTER".into()),
            division: None,
            lp: Some(200),
            wins: Some(10),
            synced_at: Some(1_000),
            ..Default::default()
        };
        let master = RankValue { tier: "MASTER".into(), division: None, lp: 700, wins: Some(10), ..Default::default() };
        assert!(!rank_above(&master, &gm), "MASTER 700 is below GRANDMASTER 200");
        let diamond =
            RankSnapshot { tier: Some("DIAMOND".into()), division: Some("I".into()), lp: Some(100), ..gm.clone() };
        let master0 = RankValue { tier: "MASTER".into(), division: None, lp: 0, wins: Some(10), ..Default::default() };
        assert!(rank_above(&master0, &diamond), "MASTER 0 is above DIAMOND I 100");
    }
}
