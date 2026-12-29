// 切帳協調器：全域只有一個工作，跑在自己的執行緒，每換一個階段就推給所有分頁。
// 沒有保存登入狀態的帳號走「設定快速登入」：清掉登入狀態讓客戶端停在登入畫面，等使用者登入後核對並保存。
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::app::{App, AppResult, ErrorKind, Event, LoginFile, apply_identity, err};
use crate::model::{self, GameBan, SessionStatus};
use crate::platform::{
    BLOCKING_PHASES, ClientState, Identity, LeaguePatch, LeagueState, UNFINISHED_GAME_PHASES, phase_label,
};
use crate::store::{AccountRow, Session, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Stage {
    Checking,
    Preparing,
    Restoring,
    Launching,
    Verifying,
    AwaitingUser,
    Recapturing,
    OpenLoL,
    Done,
    Blocked,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum JobKind {
    /// 已有登入狀態：還原後切換
    Switch,
    /// 沒有登入狀態：等使用者登入後保存
    Enroll,
}

#[derive(Clone, Debug, Serialize)]
pub struct Job {
    pub id: String,
    pub account_id: String,
    pub account_name: String,
    pub kind: JobKind,
    pub stage: Stage,
    pub message: String,
    /// 客戶端是否已被這個工作動過（之後取消不承諾回到原帳號）
    pub touched_client: bool,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    /// 「等你登入」的期限（毫秒時間戳）：只有 AwaitingUser 階段有值，畫面拿來顯示剩餘時間
    pub login_deadline: Option<i64>,
    /// 結束時客戶端登入的就是這個帳號（結束才填）。畫面拿來判斷失敗後是不是自己解決了：
    /// 結束時就已經登入它的（例如只是開 LoL 失敗），之後看到它登入不代表解決了。
    /// 不能讓畫面自己看：工作結束的事件比狀態更新先到，畫面上的目前帳號那時還是切之前的
    pub target_signed_in: bool,
    /// 停下來等使用者確認的事（結束在 Blocked 時才有）："restart_starting"：Riot Client 一直停在啟動中，
    /// 要不要關掉重開（規格 v1.4）。畫面顯示確認按鈕，按了就帶 `confirm_restart_starting` 重送
    pub confirm: Option<String>,
}

impl Job {
    pub fn finished(&self) -> bool {
        matches!(self.stage, Stage::Done | Stage::Blocked | Stage::Failed | Stage::Cancelled)
    }
}

#[derive(Default)]
pub struct JobControl {
    cancel: AtomicBool,
    /// 結束訊息要寫進日誌的版本：畫面上的訊息帶帳號名稱（暱稱、Riot ID）時，日誌改用紀錄編號指名（見 `named_stop`）
    log_message: Mutex<Option<String>>,
    /// 使用者確定要在對局還沒結束（遊戲本體已關掉）時切換；遊戲本體又開著的話照樣擋
    confirm_unfinished_game: bool,
    /// 使用者確定 Riot Client 一直停在啟動中時，要關掉重開
    confirm_restart_starting: bool,
    /// 沒解鎖就起的工作（S34：客戶端登入的已經是這筆，只開 LoL）：客戶端換了人、要走別的路時停下來請使用者解鎖
    started_locked: bool,
}

/// 切帳時使用者已經確認過的事（`POST /api/switch` 帶來的）
#[derive(Clone, Copy, Debug, Default)]
pub struct SwitchConfirmed {
    pub unfinished_game: bool,
    pub restart_starting: bool,
}

type Stop = (Stage, String);

impl App {
    /// 建立切帳工作；已有進行中的工作就回傳它，不另起一個。
    /// `confirmed`：使用者看過警告、確定要做的事——遊戲本體已關掉但對局還沒結束時照樣切換（見 `UNFINISHED_GAME_PHASES`）、
    /// Riot Client 一直停在啟動中時關掉重開
    pub fn start_switch(self: &Arc<Self>, account_id: &str, confirmed: SwitchConfirmed) -> AppResult<Job> {
        let account = match self.store().get(account_id)? {
            Some(a) => a,
            None => {
                self.require_unlocked()?;
                return err(ErrorKind::NotFound, "找不到這個帳號");
            }
        };
        // 客戶端登入的已經是這筆、保存的快速登入也還能用：這次只是開 LoL（不關客戶端、不碰登入狀態），
        // 跟在 Riot Client 按「開始遊戲」一樣，不用 Windows Hello（決策 S34）。其他情況照 S10 先解鎖；
        // 工作途中客戶端換了人、要走關客戶端的路時，drive 的鎖定檢查會停下來
        // 已解鎖時不先問客戶端（本機 API 一次讀取可能要好幾秒），只有下面「LoL 已經開著」要看時才問
        let signed_in_here = || {
            account.session.as_ref().is_some_and(|s| {
                s.status != SessionStatus::Expired
                    && self.keys.open(&s.blob_enc).is_ok()
                    && matches!(self.riot.client_state(), ClientState::SignedIn(id) if id.puuid == s.puuid)
            })
        };
        let mut started_locked = !self.is_unlocked();
        if started_locked && !signed_in_here() {
            // 剛好在這之間解鎖了（別的分頁跑完 Windows Hello）就照已解鎖的工作跑，不記成沒解鎖起的
            self.require_unlocked()?;
            started_locked = false;
        }
        if account.lock_reason.is_some() {
            return err(ErrorKind::Conflict, "這個帳號已鎖定，先解除帳號鎖定再登入");
        }
        // 第一次登入要拿 Riot ID 或登入帳號核對是不是這筆；兩個都沒有就別先關客戶端讓人白登一次
        if account.session.is_none() && account.riot_id.is_none() && account.login_name.is_none() {
            return err(
                ErrorKind::BadRequest,
                "這筆紀錄沒有登入帳號或 Riot ID 可以核對：先在「編輯資料」補上登入帳號；已經登入這個帳號的話，改用「更多 → 連結目前登入」",
            );
        }
        // 已經登入這筆、LoL 也開著：沒有事要做（畫面上這時是「LoL 已開啟」，按了只叫出 LoL 視窗、不送切換；這裡擋的是別的分頁或晚到的點擊）。
        // 只看保存的登入是不是客戶端目前的帳號、而且還能用；還沒保存（靠名稱認出來）、已失效、解不開的照常進工作，
        // 只保存磁碟上的登入、不再開 LoL（畫面上是「更新快速登入」）
        if (started_locked || signed_in_here()) && !matches!(self.riot.league_state(), LeagueState::NotRunning) {
            return err(ErrorKind::Conflict, format!("已是「{}」，LoL 已經開著", account.nickname));
        }
        let mut slot = self.job.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((job, _)) = slot.as_ref()
            && !job.finished()
        {
            return Ok(job.clone());
        }
        let job = Job {
            id: ulid::Ulid::generate().to_string(),
            account_id: account.id.clone(),
            account_name: account.nickname.clone(),
            kind: if account.session.is_some() { JobKind::Switch } else { JobKind::Enroll },
            stage: Stage::Checking,
            message: "檢查 Riot Client 狀態".into(),
            touched_client: false,
            started_at: self.now(),
            finished_at: None,
            login_deadline: None,
            confirm: None,
            target_signed_in: false,
        };
        let ctl = Arc::new(JobControl {
            confirm_unfinished_game: confirmed.unfinished_game,
            confirm_restart_starting: confirmed.restart_starting,
            started_locked,
            ..JobControl::default()
        });
        *slot = Some((job.clone(), ctl.clone()));
        drop(slot);
        self.emit(Event::Job { job: job.clone() });
        let app = self.clone();
        let id = account.id;
        std::thread::spawn(move || run(app, ctl, id));
        Ok(job)
    }

    /// 取消進行中的工作。客戶端已被動過時只停止後續步驟。
    pub fn cancel_job(&self) -> AppResult<Job> {
        let slot = self.job.lock().unwrap_or_else(|p| p.into_inner());
        match slot.as_ref() {
            Some((job, ctl)) if !job.finished() => {
                ctl.cancel.store(true, Ordering::SeqCst);
                Ok(job.clone())
            }
            _ => err(ErrorKind::Conflict, "目前沒有進行中的切帳"),
        }
    }

    /// 這個工作停下來要等使用者確認哪件事（見 `Job::confirm`）；在回傳 Blocked 之前呼叫
    fn set_job_confirm(&self, what: &str) {
        if let Some((job, _)) = self.job.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            job.confirm = Some(what.to_string());
        }
    }

    fn set_stage(&self, stage: Stage, message: impl Into<String>, touched: bool) {
        self.set_stage_until(stage, message, touched, None);
    }

    /// 同 `set_stage`，另外記下這個階段的期限（只有「等你登入」用；換到別的階段就清掉）
    fn set_stage_until(&self, stage: Stage, message: impl Into<String>, touched: bool, deadline: Option<i64>) {
        // 目前帳號要查 store：在拿工作鎖之前查，不在持有工作鎖時拿 store 鎖
        let current = matches!(stage, Stage::Done | Stage::Blocked | Stage::Failed | Stage::Cancelled)
            .then(|| self.current_account_id())
            .flatten();
        let job = {
            let mut slot = self.job.lock().unwrap_or_else(|p| p.into_inner());
            let Some((job, _)) = slot.as_mut() else { return };
            job.stage = stage;
            job.message = message.into();
            job.touched_client |= touched;
            job.login_deadline = deadline;
            if job.finished() {
                job.finished_at = Some(self.clock.now_ms());
                job.target_signed_in = current.as_deref() == Some(job.account_id.as_str());
            }
            job.clone()
        };
        self.emit(Event::Job { job });
    }
}

fn run(app: Arc<App>, ctl: Arc<JobControl>, account_id: String) {
    // 任何一步 panic 都要把工作結束掉，否則它永遠停在進行中，之後的切帳全被它擋住
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drive(&app, &ctl, &account_id)));
    let (stage, message) = match result {
        Ok(Ok(m)) => (Stage::Done, m),
        Ok(Err(stop)) => stop,
        Err(_) => (Stage::Failed, "切換時發生內部錯誤，已停止；詳情記在 lam.log".into()),
    };
    if stage != Stage::Done {
        // 連原因一起記：工作只留在記憶體裡最後一筆，之前失敗的原因事後就查不到了。
        // 帶帳號名稱的結束另外放了日誌版（見 `named_stop`），其他結束訊息本來就不含名稱，照原樣記
        let logged = ctl.log_message.lock().unwrap_or_else(|p| p.into_inner()).take();
        crate::log(&format!("切帳（紀錄 #{account_id}）結束於 {stage:?}：{}", logged.as_deref().unwrap_or(&message)));
    }
    app.set_stage(stage, message, false);
    app.emit(Event::Status);
    if stage == Stage::Done {
        crate::rank::request_sync(&app, false);
    }
}

fn cancelled(ctl: &JobControl) -> bool {
    ctl.cancel.load(Ordering::SeqCst)
}

fn load(app: &App, id: &str) -> Result<AccountRow, Stop> {
    match app.store().get(id) {
        Ok(Some(a)) if a.lock_reason.is_some() => Err((Stage::Blocked, "這個帳號已鎖定，沒有繼續登入".into())),
        Ok(Some(a)) => Ok(a),
        Ok(None) => Err((Stage::Failed, "找不到這個帳號".into())),
        Err(e) => Err((Stage::Failed, e)),
    }
}

/// 在同一把鎖裡重讀最新的紀錄、套用 `f` 再存回。切帳要跑好幾秒到幾分鐘，
/// 這段期間使用者改的備註、刪除都要留著，不能被工作開頭讀到的舊資料蓋掉或寫回。
/// `f` 拿到的 store 是同一把鎖裡的，可以查別筆（不能再呼叫 `app.store()`，會自鎖）；`f` 只讀與改這筆紀錄，不寫資料庫。
fn modify(
    app: &App,
    id: &str,
    f: impl FnOnce(&Store, &mut AccountRow) -> Result<(), Stop>,
) -> Result<AccountRow, Stop> {
    let store = app.store();
    let mut a = match store.get(id) {
        Ok(Some(a)) => a,
        Ok(None) => return Err((Stage::Failed, "這個帳號在切換途中被刪除了".into())),
        Err(e) => return Err((Stage::Failed, e)),
    };
    f(&store, &mut a)?;
    a.updated_at = app.now();
    store.save(&a).map_err(|e| (Stage::Failed, e))?;
    app.changed(&store, vec![a.id.clone()]);
    Ok(a)
}

fn same(a: &Option<String>, b: &Option<String>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if model::same_name(a, b))
}

/// 沒有登入狀態的紀錄，用 Riot ID 或登入帳號判斷目前登入的是不是它。
fn matches_record(a: &AccountRow, id: &Identity) -> bool {
    same(&a.riot_id, &id.riot_id) || same(&a.login_name, &id.login_name)
}

/// 紀錄填了、客戶端卻還沒回報的欄位（剛登入時 userInfo 可能還沒填好）
fn missing_for_check(a: &AccountRow, id: &Identity) -> bool {
    (a.login_name.is_some() && id.login_name.is_none()) || (a.riot_id.is_some() && id.riot_id.is_none())
}

/// 對不上時說清楚是哪一項不同（只寫紀錄有填的項目；不含任何帳號的值，日誌也用這句）
fn mismatch_reason(a: &AccountRow, id: &Identity) -> String {
    let mut parts = Vec::new();
    if a.login_name.is_some() {
        parts.push(if id.login_name.is_some() {
            "登入帳號跟這筆紀錄填的不同"
        } else {
            "Riot Client 沒有回報登入帳號，無法核對"
        });
    }
    if a.riot_id.is_some() {
        parts.push(if id.riot_id.is_some() {
            "Riot ID 不同"
        } else {
            "Riot Client 沒有回報 Riot ID，無法核對"
        });
    }
    if parts.is_empty() { "這筆紀錄沒有 Riot ID 或登入帳號可以核對".into() } else { parts.join("、") }
}

fn who(id: &Identity) -> String {
    id.riot_id.clone().unwrap_or_else(|| "另一個帳號".into())
}

/// 結束訊息帶帳號名稱（暱稱、Riot ID）時用：畫面上照樣指名，日誌改記 `logged`，只用紀錄編號指名
/// （日誌會在除錯時被讀進對話；暱稱預設就是 Riot ID）。其他結束訊息不含名稱，日誌照原樣記（見 `run`）
fn named_stop(ctl: &JobControl, stage: Stage, shown: String, logged: String) -> Stop {
    *ctl.log_message.lock().unwrap_or_else(|p| p.into_inner()) = Some(logged);
    (stage, shown)
}

/// 登錯號的結束：畫面上照樣說是哪個 Riot ID（使用者要知道登成了誰），日誌不寫別人的 Riot ID，
/// 只寫「另一個帳號」，是已保存的帳號就寫它的紀錄編號
fn wrong_account(
    app: &App,
    ctl: &JobControl,
    id: &Identity,
    shown: String,
    logged: impl FnOnce(&str) -> String,
) -> Stop {
    let other = match app.store().find_by_puuid(&id.puuid) {
        Ok(Some(a)) => format!("已保存的紀錄 #{}", a.id),
        _ => "另一個帳號".into(),
    };
    named_stop(ctl, Stage::Failed, shown, logged(&other))
}

/// 這次登入的帳號已經連結到別筆 `other`：不重複保存
fn linked_elsewhere(ctl: &JobControl, other: &AccountRow) -> Stop {
    named_stop(
        ctl,
        Stage::Failed,
        format!("這次登入的帳號已連結到「{}」，沒有重複保存", other.nickname),
        format!("這次登入的帳號已連結到紀錄 #{}，沒有重複保存", other.id),
    )
}

/// 保存目前登入的狀態到紀錄、更新最近使用時間，回傳最新的紀錄與要附在結果後面的說明（沒有就是空字串）。
/// `replace_login = false`：紀錄已有可用的保存登入時留著它，不拿磁碟上核對不了的檔蓋掉（見 `App::verified_login`）；
/// 沒有保存登入、保存的已失效（Expired）或解不開（資料損毀），換成磁碟上的檔不會更糟，照樣換。
/// 換掉了就記成「磁碟上的檔就是它保存的那份」：之後客戶端輪換 token，切走前照常更新（同一條 lineage）。
fn capture(
    app: &App,
    ctl: &JobControl,
    account_id: &str,
    id: &Identity,
    replace_login: bool,
) -> Result<(AccountRow, String), Stop> {
    // 等使用者登入可能等好幾分鐘：這段期間被鎖定（按鎖頭、Windows 鎖定、閒置）就不保存
    if !app.is_unlocked() {
        return Err((Stage::Cancelled, "已重新鎖定，已停止後續步驟；沒有保存這次登入".into()));
    }
    let file = app.read_login_file_of(&id.puuid);
    let blob = match file {
        Ok(LoginFile::Of(b)) => b,
        Ok(LoginFile::Missing) => return Err((Stage::Failed, "登入成功，但讀不到登入狀態檔，沒有保存".into())),
        Ok(LoginFile::Changed) => {
            return Err((Stage::Failed, "保存登入狀態時 Riot Client 換了帳號，沒有保存這次登入".into()));
        }
        Ok(LoginFile::Unconfirmed) => {
            return Err((
                Stage::Failed,
                "讀不到 Riot Client 目前登入的帳號（可能剛關閉或登出），沒有保存這次登入；可以再按一次重試".into(),
            ));
        }
        Err(e) => return Err((Stage::Failed, format!("登入成功，但保存登入狀態失敗：{e}"))),
    };
    let mut note = String::new();
    let mut replaced = false;
    let a = modify(app, account_id, |store, a| {
        // 「這個帳號沒有連結到別筆」跟存回在同一把鎖裡核對（drive 前面看過一次，那是給畫面的說明）：
        // 那之後，切帳開始前就送出的「連結目前登入」可能已經把它搬到別筆，再存回這筆就變成兩筆都有（併發旅程 I4）
        if let Some(other) = store.find_by_puuid(&id.puuid).map_err(|e| (Stage::Failed, e))?
            && other.id != a.id
        {
            return Err(linked_elsewhere(ctl, &other));
        }
        let others = store.list().map_err(|e| (Stage::Failed, e))?;
        let now = app.now();
        if let Some(n) = apply_identity(a, id, &others) {
            note = format!("；{n}");
        }
        if replace_login
            || a.session
                .as_ref()
                .is_none_or(|s| s.status == SessionStatus::Expired || app.keys.open(&s.blob_enc).is_err())
        {
            replaced = true;
            // 這個帳號（puuid）的登入金鑰：有就沿用，金鑰圈先落盤再寫資料庫
            let sealed = app.keys.seal_login(&id.puuid, &a.id, &blob).map_err(|e| (Stage::Failed, e))?;
            a.session = Some(Session {
                blob_enc: sealed,
                puuid: id.puuid.clone(),
                captured_at: now,
                last_verified_at: Some(now),
                status: SessionStatus::Linked,
            });
        }
        a.last_used_at = Some(now);
        Ok(())
    })?;
    app.saw_signed_in(&id.puuid);
    if replaced {
        app.mark_login_verified(&id.puuid);
    }
    Ok((a, note))
}

fn drive(app: &Arc<App>, ctl: &JobControl, account_id: &str) -> Result<String, Stop> {
    let mut target = load(app, account_id)?;
    let riot = app.riot.clone();

    // Checking：規格「已是目標 → OpenLoL」排在最前面。已經登入目標帳號時只是開啟 LoL（已經開著就不重開），
    // 不關客戶端，所以對局中、Clash 報到中、其他 Riot 遊戲在跑都不擋，也不說成「不能切換帳號」
    // 啟動中：先等一下（剛開機的客戶端幾秒內就讀得到）。一直讀不到可能是卡住了（實機 2026-11-08：只剩 RiotClientServices，
    // session 與 quit 端點都 404），但也可能只是本機 API 讀不到、其實登入著沒保存的帳號：先問使用者再關（規格 v1.4），
    // 確認過（`confirm_restart_starting`）才關掉重開
    // 照時間算，不照次數：本機 API 逾時也回報成啟動中，一次讀取就要好幾秒
    let mut client = riot.client_state();
    // 沒解鎖起的工作只做「已是這筆 → 開 LoL」：客戶端已經不是登入著（收進系統匣、啟動中、登出），不等也不關，請使用者解鎖再按
    if ctl.started_locked && !matches!(client, ClientState::SignedIn(_)) {
        return Err(needs_unlock(&client));
    }
    // 每次讀到都記：中間出現過啟動中（可能有人在換帳號），登入狀態檔之後變了就不能再當成原本那個帳號的
    app.observed_client(&client);
    // 只剩背景服務（Background，實機 2026-11-12）：沒有人在用客戶端，跟確認過一樣只再看幾次就關掉重開，不問（決策 S33）。
    // 等的期間視窗出來了（變回 Starting），結束時照 Starting 先問
    let unsettled = |c: &ClientState| matches!(c, ClientState::Starting | ClientState::Background);
    // 使用者已經確認過要關掉重開（上一次等過 30 秒被擋下）：不再等滿一輪，只再看幾次——
    // 確認可能隔了很久，那時客戶端多半已經好了，只是這一次讀取逾時（逾時也回報成啟動中）就不該關
    if unsettled(&client) {
        app.set_stage(Stage::Checking, "Riot Client 啟動中，等它一下", false);
        let short = ctl.confirm_restart_starting || client == ClientState::Background;
        let grace = if short { app.timing.poll * 3 } else { app.timing.starting_grace };
        let deadline = std::time::Instant::now() + grace;
        while unsettled(&client) && std::time::Instant::now() < deadline {
            if cancelled(ctl) {
                return Err((Stage::Cancelled, "已取消，客戶端沒有被動到".into()));
            }
            std::thread::sleep(app.timing.poll);
            client = riot.client_state();
            app.observed_client(&client);
        }
    }
    if client == ClientState::Starting {
        if !ctl.confirm_restart_starting {
            app.set_job_confirm("restart_starting");
            return Err((
                Stage::Blocked,
                "Riot Client 一直停在啟動中、讀不到目前登入的是誰。關掉重開的話，目前沒保存的登入會失效；確定要關閉重開，請按「仍要關閉重開」".into(),
            ));
        }
        crate::log("Riot Client 一直停在啟動中，使用者確認後關掉重開");
    } else if client == ClientState::Background {
        crate::log("Riot Client 視窗已關、只剩背景服務且讀不到登入者，直接關掉重開");
    }
    if let ClientState::SignedIn(id) = &client {
        let linked_elsewhere = app.store().find_by_puuid(&id.puuid).ok().flatten().filter(|a| a.id != target.id);
        let already = target.session.as_ref().is_some_and(|s| s.puuid == id.puuid)
            || target.session.is_none() && linked_elsewhere.is_none() && matches_record(&target, id);
        if already {
            // 沒解鎖起的工作（S34：已登入這筆時開 LoL 不用解鎖）：不保存登入狀態，只記下用過、開 LoL；保存的登入留著，切走前照常更新。
            // 解鎖後才起的工作照舊保存：途中被鎖由 capture 停下來說沒有保存，不默默跳過（「更新快速登入」不能看起來成功了卻沒修好）
            let save = !ctl.started_locked || app.is_unlocked();
            // 已有可用的保存登入時，只有確定磁碟上的檔是從它自動登入出來的才換（使用者自己登入的檔不一定能自動登入）；
            // 沒有或已失效的由 capture 照樣換。只讀登入狀態檔，不動客戶端
            // 原本沒有可用的保存登入（還沒保存、已失效、解不開）：這次就是在保存它
            let repair = save
                && target
                    .session
                    .as_ref()
                    .is_none_or(|s| s.status == SessionStatus::Expired || app.keys.open(&s.blob_enc).is_err());
            let note = if save {
                app.set_stage(Stage::Recapturing, "已是這個帳號，更新保存的登入狀態", false);
                let (t, note) = capture(app, ctl, &target.id, id, app.login_file_verified_for(&id.puuid))?;
                target = t;
                note
            } else {
                let now = app.now();
                target = modify(app, &target.id, |_, a| {
                    a.last_used_at = Some(now);
                    Ok(())
                })?;
                String::new()
            };
            // LoL 已經開著：不再要求開一次（例如靠名稱認出來、剛保存好登入的這筆）
            if !matches!(riot.league_state(), LeagueState::NotRunning) {
                return Ok(if repair {
                    format!("已保存「{}」的快速登入（LoL 已經開著）{note}", target.nickname)
                } else {
                    format!("已是「{}」，LoL 已經開著{note}", target.nickname)
                });
            }
            app.set_stage(Stage::OpenLoL, CHECKING_BAN, false);
            if let Some(ban) = check_ban(app, ctl, &target.id, &id.puuid) {
                return Ok(format!("已是「{}」，但{}，沒有開啟 LoL{note}", target.nickname, ban_text(ban)));
            }
            if cancelled(ctl) {
                return Err((Stage::Cancelled, format!("{STOPPED_OPENING}{note}")));
            }
            app.set_stage(Stage::OpenLoL, "開啟 LoL", false);
            open_league(app, ctl, false)?;
            mark_league_open(app);
            return Ok(format!("已是「{}」，已開啟 LoL{note}", target.nickname));
        }
    }
    if ctl.started_locked {
        return Err(needs_unlock(&client));
    }
    // 要關客戶端的路徑：任何讀不到或正在遊戲中的情況都不動客戶端
    if let Some(game) = riot.other_riot_game() {
        return Err((Stage::Blocked, format!("{game} 正在使用 Riot Client，先關閉它再切換")));
    }
    let mut unfinished_game = false;
    match riot.league_state() {
        LeagueState::Phase(p) if BLOCKING_PHASES.contains(&p.as_str()) => {
            // 使用者關了遊戲、對局還沒結束：確認過就照樣切。遊戲本體是不是還開著在讀完 phase 之後才問，
            // 剛好在這之間重新開起來也擋得到（遊戲本體開著時 league_state 本來就一律是 InProgress）
            let unfinished = UNFINISHED_GAME_PHASES.contains(&p.as_str()) && !riot.game_running();
            if !unfinished {
                return Err((Stage::Blocked, format!("{}，現在不能切換帳號", phase_label(&p))));
            }
            if !ctl.confirm_unfinished_game {
                return Err((
                    Stage::Blocked,
                    "對局還沒結束，切走可能被算掛網或離開對局；確定要切換的話，請在畫面上確認後再切".into(),
                ));
            }
            crate::log(&format!("對局還沒結束（{p}、遊戲本體已關閉），使用者確認後照樣切換"));
            unfinished_game = true;
        }
        LeagueState::Unknown(_) => {
            return Err((Stage::Blocked, "讀不到 LoL 的狀態，請先檢查 Riot Client 再重試".into()));
        }
        _ => {}
    }
    // 啟動中（等過了還是）照樣關掉重開；讀不到狀態才擋
    if let ClientState::Unknown(_) = &client {
        return Err((Stage::Blocked, "讀不到 Riot Client 的狀態，請先檢查 Riot Client 再重試".into()));
    }
    // 關掉客戶端之前，先確定之後開得回來。保存的登入狀態解不開（資料損毀；金鑰在啟動時核對過）的，
    // 跟沒有保存登入一樣走登入畫面：使用者登入後重新保存，跟畫面頂端「重新設定快速登入」的提醒是同一件事
    riot.client_installed().map_err(|e| (Stage::Blocked, e))?;
    if cancelled(ctl) {
        return Err((Stage::Cancelled, "已取消，客戶端沒有被動到".into()));
    }
    if !app.is_unlocked() {
        return Err((Stage::Cancelled, "已重新鎖定，請解鎖後再試".into()));
    }

    // 離開目前帳號前，順手更新它保存的登入狀態（token 會輪換）。只在確定磁碟上的檔是從它保存的登入自動登入出來、
    // 之後沒登出或換人時才更新（見 `App::verified_login`）：檔案內容核對不了是誰的、能不能自動登入，
    // 使用者自己登入（沒勾保持登入）或其實是別的帳號的檔，都會把可用的快速登入換成不能用的。寧可不更新 token
    // 先把查詢結果取出來：if-let 鏈裡的 store guard 會活到整個區塊結束，區塊裡 modify 會自鎖
    let prev = match &client {
        ClientState::SignedIn(id) if app.login_file_verified_for(&id.puuid) => {
            app.store().find_by_puuid(&id.puuid).ok().flatten().map(|p| (p, id.puuid.clone()))
        }
        _ => None,
    };
    // 讀檔前後客戶端都還是它，讀到的才是它的檔：上面看過客戶端之後到這裡隔了好幾個呼叫，使用者可能已經登入別的帳號
    let read = prev.as_ref().map(|(_, puuid)| app.read_login_file_of(puuid));
    match (&prev, &read) {
        (Some((prev, _)), Some(Ok(LoginFile::Changed))) => {
            crate::log(&format!("切走前 Riot Client 換了帳號，沒有更新紀錄 #{} 的登入狀態", prev.id));
        }
        (Some((prev, _)), Some(Ok(LoginFile::Unconfirmed))) => {
            crate::log(&format!(
                "切走前讀不到 Riot Client 目前登入的帳號（可能剛關閉或登出），沒有更新紀錄 #{} 的登入狀態",
                prev.id
            ));
        }
        _ => {}
    }
    if let (Some((prev, puuid)), Some(Ok(LoginFile::Of(blob)))) = (prev, read) {
        // 更新失敗不擋切帳（保存的舊登入多半還能用），但要記下來，不然 token 沒更新的原因事後查不到
        if let Err((_, e)) = modify(app, &prev.id, |_, p| {
            if let Some(s) = p.session.as_mut()
                && s.puuid == puuid
                && app.login_file_verified_for(&s.puuid)
                && app.riot.session_can_auto_login()
            {
                // 同一個帳號沿用同一把金鑰：還原更早的備份時，舊的登入狀態照樣解得開
                s.blob_enc = app.keys.seal_login(&puuid, &p.id, &blob).map_err(|e| (Stage::Failed, e))?;
                s.captured_at = app.now();
            }
            Ok(())
        }) {
            crate::log(&format!("切走前更新紀錄 #{} 的登入狀態失敗：{e}", prev.id));
        }
    }

    // 確認過「對局還沒結束」的：上面檢查完到這裡，使用者可能又重新連線回遊戲。遊戲本體開著就不關客戶端
    if unfinished_game && riot.game_running() {
        return Err((Stage::Blocked, "對局中（遊戲又開起來了），現在不能切換帳號".into()));
    }
    app.set_stage(Stage::Preparing, "關閉 Riot Client", true);
    riot.shutdown(app.timing.shutdown).map_err(|e| (Stage::Failed, format!("關閉 Riot Client 失敗：{e}")))?;
    if cancelled(ctl) {
        return Err((Stage::Cancelled, "已停止後續步驟；客戶端已關閉".into()));
    }
    if !app.is_unlocked() {
        return Err((Stage::Cancelled, "已重新鎖定，已停止後續步驟".into()));
    }
    // 一開始就看得到登入者的，關之前已經更新過；讀不到登入者的（關著、只剩背景服務、卡在啟動中）到這裡才更新：
    // 客戶端已經結束，檔案不會再變。要在重讀目標之前：切回同一個帳號時，寫回去的才是這份
    if !matches!(client, ClientState::SignedIn(_)) {
        save_closed_login(app);
    }

    // 關閉客戶端最多要 10 秒：這段期間帳號可能被改，寫進客戶端前以最新的紀錄為準
    target = load(app, account_id)?;
    // 解不開的保存登入當作沒有：寫入空的登入狀態，客戶端停在登入畫面（身分仍用它記的 puuid 核對）
    let blob = target.session.as_ref().and_then(|s| app.keys.open(&s.blob_enc).ok());
    let damaged = target.session.is_some() && blob.is_none();
    if damaged {
        crate::log(&format!("紀錄 #{} 保存的登入狀態解不開（資料損毀），改走登入畫面", target.id));
    }
    app.set_stage(Stage::Restoring, if blob.is_some() { "還原登入狀態" } else { "準備登入畫面" }, true);
    riot.write_session(blob.as_deref()).map_err(|e| (Stage::Failed, format!("寫入登入狀態失敗：{e}")))?;
    // 檔案現在是目標的了：之後就算卡在啟動、失敗或取消，銷毀它時也要清掉客戶端裡的這份
    app.wrote_client_login(target.session.as_ref().filter(|_| blob.is_some()).map(|s| s.puuid.as_str()));
    if cancelled(ctl) {
        return Err((Stage::Cancelled, "已停止後續步驟".into()));
    }

    // 啟動後一直起不來（沒登入、也沒停在登入畫面）就關掉重開，每輪等更久；停在登入畫面等使用者時不重開
    let restarts = app.timing.client_restarts;
    let mut round = 0;
    let mut identity = loop {
        if round > 0 {
            if cancelled(ctl) {
                return Err((Stage::Cancelled, "已停止後續步驟".into()));
            }
            crate::log(&format!("Riot Client 啟動後一直沒起來，關掉重開（第 {round} 次）"));
            app.set_stage(
                Stage::Preparing,
                format!("Riot Client 沒有起來，關掉重開（第 {round}／{restarts} 次）"),
                true,
            );
            riot.shutdown(app.timing.shutdown).map_err(|e| (Stage::Failed, format!("關閉 Riot Client 失敗：{e}")))?;
            riot.write_session(blob.as_deref()).map_err(|e| (Stage::Failed, format!("寫入登入狀態失敗：{e}")))?;
        }
        app.set_stage(Stage::Launching, "啟動 Riot Client", true);
        riot.launch_league().map_err(|e| (Stage::Failed, format!("啟動 Riot Client 失敗：{e}")))?;
        app.set_stage(Stage::Verifying, "確認登入身分", true);
        match wait_for_sign_in(app, ctl, &mut target, damaged, app.timing.verify * (round + 1))? {
            Some(id) => break id,
            None if round < restarts => round += 1,
            None => {
                return Err((
                    Stage::Failed,
                    format!("Riot Client 啟動後一直沒有起來（重開 {restarts} 次都一樣），請手動開 Riot Client 看看"),
                ));
            }
        }
    };

    // 核對身分：不符就不連結、不覆寫
    match &target.session {
        Some(s) if s.puuid != identity.puuid => {
            let shown = format!("登入的是 {}，不是「{}」；沒有保存這次登入", who(&identity), target.nickname);
            return Err(wrong_account(app, ctl, &identity, shown, |other| {
                format!("登入的是{other}，不是紀錄 #{}；沒有保存這次登入", target.id)
            }));
        }
        None => {
            if let Ok(Some(other)) = app.store().find_by_puuid(&identity.puuid)
                && other.id != target.id
            {
                return Err(linked_elsewhere(ctl, &other));
            }
            // 紀錄沒有 Riot ID 時改比登入帳號；兩個都沒有就無從核對，不默默連上不知道是誰的登入
            if !matches_record(&target, &identity) {
                identity = settle_identity(app, ctl, &target, identity)?;
            }
            if !matches_record(&target, &identity) {
                let why = mismatch_reason(&target, &identity);
                let shown =
                    format!("這次登入的是 {}：{why}，沒有保存；確定是它的話請用「連結目前登入」", who(&identity));
                return Err(wrong_account(app, ctl, &identity, shown, |other| {
                    format!("登入的是{other}，{why}，沒有保存")
                }));
            }
        }
        _ => {}
    }

    app.set_stage(Stage::Recapturing, "保存登入狀態", true);
    // 這次登入是助手剛寫入的檔造成的（自動登入，或使用者在助手開出的登入畫面登入、設定快速登入），拿它換掉舊的
    let (t, note) = capture(app, ctl, &target.id, &identity, true)?;
    target = t;
    app.set_stage(Stage::OpenLoL, CHECKING_BAN, true);
    if let Some(ban) = check_ban(app, ctl, &target.id, &identity.puuid) {
        return Ok(format!("已登入「{}」，但{}，沒有開啟 LoL{note}", target.nickname, ban_text(ban)));
    }
    if cancelled(ctl) {
        return Ok(format!("已登入「{}」，但{STOPPED_OPENING}{note}", target.nickname));
    }
    // 實機：還原登入狀態後，啟動參數裡的 launch-product 不會自動開 LoL，要再要求一次
    app.set_stage(Stage::OpenLoL, "開啟 LoL", true);
    // 切帳與保存都完成了：LoL 沒開（包括使用者停止等更新）也算切好，訊息說明 LoL 為什麼沒開
    if let Err((_, why)) = open_league(app, ctl, true) {
        return Ok(format!("已登入「{}」，但{why}{note}", target.nickname));
    }
    mark_league_open(app);
    Ok(format!("已登入「{}」{note}", target.nickname))
}

const CHECKING_BAN: &str = "開 LoL 前先看帳號有沒有被停權";
const STOPPED_OPENING: &str = "已停止後續步驟，LoL 沒有開啟";

/// 開 LoL 之前先問 Riot Client 這個帳號有沒有被停權（決策 S36）：被停權的開了 LoL 也登不進去。有就記下來並回傳。
/// 剛登入時可能還讀不到，多問幾次；問不到就照常開 LoL，不因為多一項檢查擋住
fn check_ban(app: &App, ctl: &JobControl, account_id: &str, puuid: &str) -> Option<GameBan> {
    let seq = app.league_reads.start();
    let mut read = app.riot.riot_ban(puuid);
    for _ in 0..3 {
        if read.is_ok() || cancelled(ctl) {
            break;
        }
        std::thread::sleep(app.timing.poll);
        read = app.riot.riot_ban(puuid);
    }
    let ban = match read {
        Ok(b) => b?,
        Err(e) => {
            crate::log(&format!("開 LoL 前讀不到紀錄 #{account_id} 有沒有被停權，照常開啟：{e}"));
            return None;
        }
    };
    let saved = modify(app, account_id, |_, a| {
        if !app.league_reads.superseded("停權", puuid, seq) {
            let now = app.now();
            a.status.set_ban(true, Some(ban), now);
            a.status.read_at.banned = Some(now);
            a.status.synced_at = Some(now);
            app.league_reads.wrote("停權", puuid, seq);
        }
        Ok(())
    });
    if let Err((_, e)) = saved {
        crate::log(&format!("記下紀錄 #{account_id} 的停權失敗：{e}"));
    }
    Some(ban)
}

fn ban_text(ban: GameBan) -> String {
    use chrono::TimeZone;
    match ban.until.map(|t| chrono::Local.timestamp_millis_opt(t).single()) {
        Some(Some(t)) => format!("帳號被停權到 {}", t.format("%Y/%m/%d %H:%M")),
        Some(None) => "帳號被停權".into(),
        None => "帳號被永久停權".into(),
    }
}

/// 客戶端已經關掉、關之前讀不到登入者：磁碟上的登入狀態檔馬上要被蓋掉，先更新到它的擁有者保存的登入
/// （token 會輪換，保存的那份可能已經失效）。擁有者確定不了、內容看起來不完整就不動。失敗不擋切帳，只記日誌
fn save_closed_login(app: &App) {
    let Some(puuid) = app.owner_of_closed_login_file() else { return };
    let owner = app.store().find_by_puuid(&puuid).ok().flatten();
    let Some(owner) = owner else { return };
    let result = app.riot.read_session().and_then(|blob| {
        let Some(blob) = blob else { return Ok(()) };
        modify(app, &owner.id, |_, a| {
            let Some(s) = a.session.as_mut().filter(|s| s.puuid == puuid) else { return Ok(()) };
            // 等鎖的期間可能剛鎖回、或還原了備份
            if !app.is_unlocked() || !app.login_file_verified_for(&puuid) || !app.riot.session_can_auto_login() {
                return Ok(());
            }
            if !looks_complete(&blob, app.keys.open(&s.blob_enc).ok().as_deref()) {
                crate::log(&format!("客戶端關閉後的登入狀態檔不完整（{} bytes），沒有更新紀錄 #{}", blob.len(), a.id));
                return Ok(());
            }
            s.blob_enc = app.keys.seal_login(&puuid, &a.id, &blob).map_err(|e| (Stage::Failed, e))?;
            s.captured_at = app.now();
            Ok(())
        })
        .map(|_| ())
        .map_err(|(_, e)| e)
    });
    if let Err(e) = result {
        crate::log(&format!("客戶端關閉後更新紀錄 #{} 的登入狀態失敗：{e}", owner.id));
    }
}

/// 關掉的客戶端留下的登入狀態檔能不能拿來換掉保存的那份：寫到一半的、登出後剩的殼（實機約 533 bytes，登入著的約 3.7 KB）
/// 都比保存的小很多。看不懂檔案格式，只比大小；保存的解不開時沒得比，不是空的就收
fn looks_complete(file: &[u8], saved: Option<&[u8]>) -> bool {
    !file.is_empty() && !file.contains(&0) && saved.is_none_or(|s| file.len() >= s.len() / 2)
}

/// 開 LoL；LoL 要更新就等 Riot Client 更新完再開。實機 2026-11-18：要求開 LoL 回 424、同時排進優先更新。
/// 等的時候不再送開啟請求（那會讓暫停或取消的更新又跑起來），更新完才再要求開一次。進度有在動就一直等（使用者可以取消），
/// `Timing::patch_stall` 內都沒動才放棄。使用者按了暫停、等的途中取消了更新，就停下來說明。
/// 不需要解鎖：沒解鎖起的工作（S34）也會走到這裡，只是開 LoL。Err 的訊息是一個子句，呼叫端自己接前後文
fn open_league(app: &App, ctl: &JobControl, touched: bool) -> Result<(), Stop> {
    let riot = &app.riot;
    let mut key: Option<LeaguePatch> = None;
    let mut moved_at = Instant::now();
    let mut shown = String::new();
    loop {
        let err = match riot.open_league() {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        // 這一輪看過更新在跑：之後回到 Ready 是更新完了，再要求開一次；沒看過就是跟更新無關的失敗
        let mut seen_update = false;
        loop {
            let patch = riot.league_patch();
            let k = progress_key(&patch);
            if key.as_ref() != Some(&k) {
                key = Some(k);
                moved_at = Instant::now();
            }
            let message = match patch {
                LeaguePatch::Ready if seen_update => break,
                LeaguePatch::Ready => {
                    return Err((Stage::Failed, format!("開啟 LoL 失敗：{err}（可以在 Riot Client 手動開）")));
                }
                LeaguePatch::Paused => return Err((Stage::Failed, PAUSED.into())),
                LeaguePatch::Stuck(why) => return Err((Stage::Failed, why)),
                LeaguePatch::Cancelled if seen_update => return Err((Stage::Failed, CANCELLED.into())),
                LeaguePatch::Waiting | LeaguePatch::Cancelled => "LoL 要先更新，等 Riot Client 開始更新".into(),
                LeaguePatch::Updating { percent, remaining_secs, .. } => {
                    seen_update = true;
                    updating_message(percent, remaining_secs)
                }
            };
            show(app, &mut shown, message, touched);
            wait_patch(app, ctl, moved_at)?;
        }
    }
}

const PAUSED: &str = "LoL 的更新暫停中，沒有幫你繼續；在 Riot Client 繼續更新，更新完再開";
const CANCELLED: &str = "LoL 的更新在 Riot Client 被取消了，沒有幫你重新開始；要玩的話在 Riot Client 更新";
/// 使用者在等更新時按了停止。切帳之後才停的，切帳照樣算完成，只是 LoL 沒開
const STOPPED_WAITING: &str = "已停止等 LoL 更新，LoL 沒有開啟";

/// 拿來判斷更新有沒有進度的部分：剩餘時間會自己跳，不算進度
fn progress_key(patch: &LeaguePatch) -> LeaguePatch {
    match patch {
        LeaguePatch::Updating { percent, done_bytes, .. } => {
            LeaguePatch::Updating { percent: *percent, remaining_secs: None, done_bytes: *done_bytes }
        }
        other => other.clone(),
    }
}

fn updating_message(percent: Option<u8>, remaining_secs: Option<u64>) -> String {
    let left = match remaining_secs {
        Some(s) if s < 60 => "，不到 1 分鐘".to_string(),
        Some(s) => format!("，約剩 {} 分鐘", s.div_ceil(60)),
        None => String::new(),
    };
    let progress = match percent {
        Some(p) => format!("（{p}%{left}）"),
        None if !left.is_empty() => format!("（{}）", &left["，".len()..]),
        None => String::new(),
    };
    format!("LoL 正在更新{progress}，更新完會自動開啟")
}

/// 訊息有變才推給畫面：進度每次讀都可能一樣
fn show(app: &App, shown: &mut String, message: String, touched: bool) {
    if *shown != message {
        app.set_stage(Stage::OpenLoL, message.clone(), touched);
        *shown = message;
    }
}

/// 等一輪再看更新狀態；被取消或太久沒進度就停
fn wait_patch(app: &App, ctl: &JobControl, moved_at: Instant) -> Result<(), Stop> {
    if moved_at.elapsed() >= app.timing.patch_stall {
        let minutes = app.timing.patch_stall.as_secs().div_ceil(60).max(1);
        return Err((Stage::Failed, format!("LoL 更新 {minutes} 分鐘沒有進度，已停止等待")));
    }
    // 本機 API 一次讀取很快，但更新進度每秒才變一次：隔幾輪再讀
    for _ in 0..4 {
        if cancelled(ctl) {
            return Err((Stage::Cancelled, STOPPED_WAITING.into()));
        }
        std::thread::sleep(app.timing.poll);
    }
    Ok(())
}

/// LoL 開了沒，本來要等背景監看（每 5 秒）才知道：送出開啟、成功後當下就記下來，那一列才不會先顯示成可按的「開啟 LoL」（S32）
fn mark_league_open(app: &App) {
    if !matches!(app.riot.league_state(), LeagueState::NotRunning) {
        app.last_league.lock().unwrap_or_else(|p| p.into_inner()).open = true;
    }
}

/// 沒解鎖起的工作（S34）碰到要做的不只是開 LoL：不說成「已重新鎖定」，使用者根本沒解鎖過
fn needs_unlock(client: &ClientState) -> Stop {
    let why = match client {
        ClientState::SignedIn(_) => "Riot Client 登入的已經不是這個帳號",
        _ => "Riot Client 目前沒有登入",
    };
    (Stage::Cancelled, format!("{why}，要切換得先解鎖；請再按一次"))
}

/// 對不上、而且是因為客戶端還沒回報紀錄填的欄位：同一個 puuid 再讀幾次，等 userInfo 填好。
/// 換了人或登出就不等了，照原本的身分核對（換人的情況由下一次切帳處理，不在這裡追）
fn settle_identity(app: &App, ctl: &JobControl, target: &AccountRow, mut identity: Identity) -> Result<Identity, Stop> {
    if !missing_for_check(target, &identity) {
        return Ok(identity);
    }
    let started = Instant::now();
    let deadline = started + app.timing.identity_settle;
    while missing_for_check(target, &identity) && Instant::now() < deadline {
        if cancelled(ctl) {
            return Err((Stage::Cancelled, "已停止後續步驟；客戶端維持目前狀態".into()));
        }
        std::thread::sleep(app.timing.poll);
        match app.riot.client_state() {
            ClientState::SignedIn(id) if id.puuid == identity.puuid => identity = id,
            // 偶爾一次讀不到（本機 API 非 200 會回 Starting／Unknown）不算換人，繼續等
            ClientState::Starting | ClientState::Background | ClientState::Unknown(_) => {}
            _ => break,
        }
    }
    // 只記有沒有等到、等了多久，不寫任何帳號資料：日後實機判斷「欄位晚到」這個推測對不對
    crate::log(&format!(
        "核對身分時客戶端缺欄位，等了 {} ms，{}",
        started.elapsed().as_millis(),
        if missing_for_check(target, &identity) { "仍然缺" } else { "補齊了" }
    ));
    Ok(identity)
}

/// 等客戶端登入（自動登入，或使用者在登入畫面登入），回傳身分。`damaged`：保存的登入解不開，寫進客戶端的是空的。
/// 等客戶端登入。`window` 內沒登入、也沒停在登入畫面（一直起不來）回 Ok(None)，由呼叫端決定要不要重開；
/// 停在登入畫面等使用者時改等 `awaiting_user`，逾時是 Err
fn wait_for_sign_in(
    app: &App,
    ctl: &JobControl,
    target: &mut AccountRow,
    damaged: bool,
    window: Duration,
) -> Result<Option<Identity>, Stop> {
    let mut deadline = Instant::now() + window;
    let mut awaiting = false;
    // 寫回去的是保存的登入：客戶端該自己登入，短暫回報登入畫面不算（見 `Timing::login_settle`）
    let auto_login = target.session.is_some() && !damaged;
    let mut login_screen_since: Option<Instant> = None;
    let mut flickered = false;
    loop {
        if cancelled(ctl) {
            return Err((Stage::Cancelled, "已停止後續步驟；客戶端維持目前狀態".into()));
        }
        if !app.is_unlocked() {
            return Err((Stage::Cancelled, "已重新鎖定，已停止後續步驟；沒有保存這次登入".into()));
        }
        let state = app.riot.client_state();
        if !matches!(state, ClientState::NeedsLogin) {
            flickered |= login_screen_since.take().is_some();
        }
        match state {
            ClientState::SignedIn(id) => {
                // 不管之後核對結果如何，磁碟上的登入狀態檔現在就是這個身分的（使用者可能登入了別的已保存帳號）
                app.saw_signed_in(&id.puuid);
                if flickered && !awaiting {
                    // 不含帳號資料：日後判斷「自動登入前會短暫回報登入畫面」這件事實際上有沒有發生
                    crate::log("自動登入完成前客戶端短暫回報過登入畫面，沒有當成登入失效");
                }
                return Ok(Some(id));
            }
            ClientState::NeedsLogin
                if !awaiting
                    && auto_login
                    && login_screen_since.get_or_insert_with(Instant::now).elapsed() < app.timing.login_settle => {}
            ClientState::NeedsLogin if !awaiting => {
                awaiting = true;
                deadline = Instant::now() + app.timing.awaiting_user;
                if target.session.is_some() {
                    *target = modify(app, &target.id, |_, a| {
                        if let Some(s) = a.session.as_mut() {
                            s.status = SessionStatus::Expired;
                        }
                        Ok(())
                    })?;
                }
                let msg = if damaged {
                    "保存的快速登入壞掉了（資料損毀）：請在 Riot Client 登入這個帳號（勾選保持登入），登入後會重新保存"
                } else if target.session.is_some() {
                    "登入已失效：請在 Riot Client 重新登入（勾選保持登入）"
                } else {
                    "請在 Riot Client 登入這個帳號（勾選保持登入）"
                };
                let ms = i64::try_from(app.timing.awaiting_user.as_millis()).unwrap_or(i64::MAX);
                app.set_stage_until(Stage::AwaitingUser, msg, true, Some(app.clock.now_ms().saturating_add(ms)));
            }
            _ => {}
        }
        if Instant::now() > deadline {
            if !awaiting {
                return Ok(None);
            }
            return Err((Stage::Failed, "等你登入逾時，已停止；可以再按一次重試".into()));
        }
        std::thread::sleep(app.timing.poll);
    }
}

#[cfg(test)]
mod tests {
    use super::updating_message;

    #[test]
    fn updating_message_shows_what_is_known() {
        assert_eq!(updating_message(Some(84), Some(31)), "LoL 正在更新（84%，不到 1 分鐘），更新完會自動開啟");
        assert_eq!(updating_message(Some(5), Some(61)), "LoL 正在更新（5%，約剩 2 分鐘），更新完會自動開啟");
        assert_eq!(updating_message(None, Some(600)), "LoL 正在更新（約剩 10 分鐘），更新完會自動開啟");
        assert_eq!(updating_message(None, None), "LoL 正在更新，更新完會自動開啟");
    }
}
