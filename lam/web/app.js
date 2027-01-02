// @ts-check
// 管理頁：所有資料都向本機助手要；畫面狀態（排序、草稿、捲動）只留在這個分頁。
import { TIER_ZH, TIER_COLOR, webUrl, fieldAction, rankText, recordText, readDay, banText, decayText } from "./shared.js";

/** @typedef {{state:string,tier:string|null,division:string|null,lp:number|null,wins?:number|null,losses?:number|null,decay_days?:number|null,decay_read_at?:number|null,synced_at:number|null,last_error:{at:number,message:string}|null}} Rank */
/** @typedef {{tier:string,division?:string|null,lp?:number|null}} Goal */
/** @typedef {{level:number|null,blue_essence:number|null,rp:number|null,champions:number|null,skins:number|null,honor_level:number|null,banned:boolean|null,ban_until?:number|null,ban_permanent?:boolean,chat_restricted:boolean|null,ranked_restricted:boolean|null,warnings:string[]|null,synced_at:number|null,last_error:{at:number,message:string}|null,read_at?:{banned:number|null,chat_restricted:number|null,ranked_restricted:number|null,warnings:number|null},chat_until?:number|null,chat_games?:number|null,penalties?:Penalty[]}} AccountStatus */
/** 警告卡上的一項處罰（助手從 LoL 讀到的） @typedef {{kind:string,category:string|null,at:number|null,until:number|null,permanent:boolean,games:number|null,level:number|null,prev_level:number|null}} Penalty */
/** @typedef {{id:string,nickname:string,nickname_auto:boolean,lock_reason:string|null,custom_fields:Record<string,string>,riot_id:string|null,region:string|null,login_name:string|null,has_password:boolean,group_id:number,lifecycle:string,pinned:boolean,notes:string,opgg_url:string|null,match_history:MatchLink[],goal_solo:Goal|null,goal_flex:Goal|null,goal_solo_met:boolean|null,goal_flex_met:boolean|null,goal_solo_left?:number|null,goal_flex_left?:number|null,rank_solo:Rank,rank_flex:Rank,status:AccountStatus,session:string|null,session_verified_at:number|null,last_used_at:number|null,created_at:number,updated_at:number}} Account */
/** @typedef {{site:string,name:string,url:string,custom:boolean,live:boolean}} MatchLink */
/** @typedef {{id:string,account_id:string,account_name:string,kind:string,stage:string,message:string,touched_client:boolean,finished_at:number|null,login_deadline:number|null,target_signed_in:boolean,confirm?:string|null}} Job */
/** @typedef {{id:number,name:string}} Group */
/** 全部帳號共用的自訂欄位；帳號的 custom_fields 以欄位 id（字串）對應值 @typedef {{id:number,name:string}} FieldDef */
/** @typedef {{unlocked:boolean,client:string,current_riot_id:string|null,current_login_name:string|null,current_account_id:string|null,league_phase:string|null,league_open:boolean,game_running:boolean,switch_lock?:string|null,unfinished_game?:boolean,game_settings_lock?:string|null,match_history_site:string|null,match_history_sites:{id:string,name:string,live:boolean}[],job:Job|null,backup_error:string|null,damaged_secrets:string[],damaged_logins:string[],game_settings:GameSettings|null,game_settings_backups:Record<string,number>,game_settings_reminder?:{account_id:string,count:number}|null,idle_lock_minutes:number}} Status */
/** 存著的「我的遊戲設定」（LoL 的 PersistedSettings.json）摘要 @typedef {{captured_at:number,source:string|null,source_account_id:string|null,voice?:boolean}} GameSettings */
/** 目前登入的帳號跟「我的遊戲設定」不一樣的一項：now 是帳號現在的值（設定檔裡沒有是 null） @typedef {{file:string,section:string,name:string,now:string|null,saved:string}} SettingDiff */

// 牌位與階級的選單選項（顯示用）。能不能存、達標沒、還差多少 LP 都由助手判斷（model.rs 的 Goal::validate、goal_met、goal_left）
const TIERS = Object.keys(TIER_ZH);
/** 大師以上沒有階級：目標編輯器照這個停用階級與 LP 欄（助手存的時候也會擋） */
const APEX = ["MASTER", "GRANDMASTER", "CHALLENGER"];
const DIVISIONS = ["IV", "III", "II", "I"];
const SAVED_PASSWORD_HINT = "只加密存在這台電腦，供你複製。切換帳號使用 Riot Client 的登入狀態，這裡填的密碼不會送到 Riot 驗證或修改。";
const LIFECYCLE_ZH = { Active: "使用中", Archived: "封存" };
/** 預設群組的 id；不能刪除 */
const DEFAULT_GROUP = 1;
const STAGE_ZH = {
  Checking: "檢查狀態", Preparing: "關閉 Riot Client", Restoring: "還原登入狀態", Launching: "啟動 Riot Client",
  Verifying: "確認身分", AwaitingUser: "等你登入", Recapturing: "保存登入狀態", OpenLoL: "開啟 LoL",
  Done: "完成", Blocked: "無法切換", Failed: "失敗", Cancelled: "已取消",
};
const PHASE_ZH = { None: "主畫面", Lobby: "大廳", Matchmaking: "排隊中", ReadyCheck: "等待接受", ChampSelect: "選角中", GameStart: "對局中", InProgress: "對局中", Reconnect: "等待重新連線", WaitingForStats: "等待結算", PreEndOfGame: "結算中", EndOfGame: "結算畫面", CheckedIntoTournament: "Clash 報到中", FailedToLaunch: "啟動失敗", TerminatedInError: "異常結束" };
/** 行為警告卡的類別；沒列到的照原文顯示 */
const WARNING_ZH = { INAPPROPRIATE_TEXT: "不當言論" };
const warningZh = (/** @type {string} */ w) => WARNING_ZH[w] ?? "其他行為";
// 現在能不能切帳、能不能套用遊戲設定，由助手依 LoL 的狀態判斷後放在 /api/status（switch_lock、unfinished_game、game_settings_lock），
// 畫面照著停用按鈕、寫提示；真的去做時助手會再用當下的狀態檢查一次

const S = {
  /** @type {Map<string, Account>} */ accounts: new Map(),
  /** @type {string[]} 目前的列順序：只在初次載入、換檢視、改搜尋時重算 */ order: [],
  /** @type {string[]} 最近一次讀到的清單順序（助手排好的，見 reposition） */ serverOrder: [],
  /** @type {Status|null} */ status: null,
  view: "active",
  /** @type {Group[]} */ groups: [],
  /** @type {FieldDef[]} 依顯示順序 */ fields: [],
  /** @type {number|null} 只看這個群組；null 是全部。記在這個瀏覽器 */ group: null,
  query: "",
  /** @type {Map<string, {kind:string, field?:string}>} 正在就地編輯的列 */ editing: new Map(),
  /** @type {string|null} 剛切換完成的帳號，狀態重新讀到之前先當成目前登入（見 currentId） */ doneJustNow: null,
  connected: true,
  authorized: true,
  /** @type {string|null} 使用者關掉的結果通知 */ dismissedJob: null,
  /** @type {string|null} */ openMenu: null,
  /** 清單或卡片；記在這個瀏覽器 */
  layout: "list",
  /** @type {string|null} 助手換成了別的版本（這個分頁還是舊版網頁） */ newBuild: null,
  /** @type {string|null} 這個分頁送出切換、助手還沒回應的帳號：回應前就鎖住按鈕，連點不會送好幾次 */ pending: null,
};

/** 這份網頁是哪一版助手送的：伺服器送出 app.js 時換成 build。助手換版後重新連線，版本不同就提醒重新整理 */
const PAGE_BUILD = "__LAM_BUILD__";

async function checkBuild() {
  try {
    const r = await fetch("/healthz", { cache: "no-store" });
    const { build } = await r.json();
    if (build && build !== PAGE_BUILD && !PAGE_BUILD.startsWith("__")) {
      S.newBuild = build;
      renderBanners();
    }
  } catch {}
}

const $ = (/** @type {string} */ sel) => /** @type {HTMLElement} */ (document.querySelector(sel));

/** @type {WeakMap<EventTarget, Record<string, ((e: any) => unknown) | undefined>>} 用 h() 掛上的事件處理（類型 → 函式） */
const handlers = new WeakMap();

/** 掛事件處理。每種事件只掛一個轉接的 listener，真正的處理放在 handlers：清單就地更新（morph）時直接換成新建那份的處理 */
function on(/** @type {EventTarget} */ el, /** @type {string} */ type, /** @type {((e: any) => unknown) | undefined} */ fn) {
  let map = handlers.get(el);
  if (!map) handlers.set(el, (map = {}));
  if (!(type in map)) {
    const own = map;
    el.addEventListener(type, (e) => own[type]?.(e));
  }
  map[type] = fn;
}

/** 建立元素的小工具：h("button", {class:"x", onclick}, "文字") */
function h(tag, props = {}, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (v === undefined || v === null || v === false) continue;
    if (k.startsWith("on")) on(el, k.slice(2), v);
    else if (k === "class") el.className = v;
    else if (k === "dataset") Object.assign(el.dataset, v);
    // CSP 不允許 style 屬性（setAttribute）；改走 CSSOM，效果一樣
    else if (k === "style") el.style.cssText = String(v);
    else if (v === true) el.setAttribute(k, "");
    else el.setAttribute(k, String(v));
  }
  for (const c of children.flat()) if (c !== null && c !== undefined && c !== false) el.append(c instanceof Node ? c : String(c));
  return el;
}

class ApiError extends Error {
  /**
   * stale：送出的舊值跟助手上的不同（別的分頁或切帳流程改過），要重新載入再改。
   * confirm：使用者同意後可以繼續的衝突（只有助手標成這種的 409 才問「確定嗎」）；同意時把 token 放進 confirmed[kind] 重送。
   * @param {number} status
   * @param {string} message
   * @param {boolean} [stale]
   * @param {{kind:string,token:string}|null} [confirm]
   */
  constructor(status, message, stale = false, confirm = null) { super(message); this.status = status; this.stale = stale; this.confirm = confirm; }
}

/** 呼叫助手；需要解鎖（423）時跳 Windows Hello，成功後重送同一個請求。 */
async function api(method, path, body, retryUnlock = true) {
  const started = seq.accounts;
  let res;
  try {
    res = await fetch(path, {
      method,
      headers: { "content-type": "application/json", "x-lam": "1" },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
  } catch {
    setConnected(false);
    throw new ApiError(0, "助手未連線");
  }
  const data = await res.json().catch(() => null);
  if (res.status === 401) {
    S.authorized = false;
    renderBanners();
    throw new ApiError(401, data?.error ?? "尚未授權");
  }
  if (res.status === 423 && retryUnlock) {
    await unlock();
    return api(method, path, body, false);
  }
  if (!res.ok) throw new ApiError(res.status, data?.error ?? `錯誤 ${res.status}`, data?.stale === true, data?.confirm ?? null);
  if (data && typeof data === "object") accountResponses.set(data, started);
  return data;
}

const HELLO_HINT = "請在 Windows Hello 視窗確認身分";

/** @type {Promise<void>|null} 進行中的 Windows Hello：同時要解鎖的請求共用這一次，不疊好幾個 Hello 視窗 */
let unlocking = null;

function unlock() {
  if (!unlocking) {
    unlocking = api("POST", "/api/unlock", undefined, false)
      .then(() => setUnlocked(true))
      .finally(() => {
        unlocking = null;
        renderLock();
        if ($("#toast").textContent === HELLO_HINT) hideToast();
      });
    toast(HELLO_HINT, true);
    renderLock();
  }
  return unlocking;
}

/** 這個分頁自己知道的解鎖狀態（解鎖、鎖回、SSE 推來的）比還在路上的 GET /api/status 新 */
function setUnlocked(/** @type {boolean} */ unlocked) {
  if (S.status) S.status.unlocked = unlocked;
  seq.statusShown = ++seq.status;
  renderLock();
}

// ---- 格式 ----

function goalText(/** @type {Goal} */ g) {
  return `${TIER_ZH[g.tier] ?? g.tier}${g.division ? " " + g.division : ""}${g.lp != null ? ` ${g.lp} LP` : ""}`;
}

function ago(/** @type {number} */ ms) {
  const s = Math.max(0, (Date.now() - ms) / 1000);
  if (s < 60) return "剛剛";
  if (s < 3600) return `${Math.floor(s / 60)} 分鐘前`;
  if (s < 86400) return `${Math.floor(s / 3600)} 小時前`;
  return `${Math.floor(s / 86400)} 天前`;
}

const exact = (/** @type {number} */ ms) => new Date(ms).toLocaleString("zh-TW", { hour12: false });
const dateOnly = (/** @type {number} */ ms) => new Date(ms).toLocaleDateString("zh-TW");
const finished = (/** @type {Job|null|undefined} */ j) => !!j && ["Done", "Blocked", "Failed", "Cancelled"].includes(j.stage);

/** 切帳階段的先後（同 switch.rs 的 Stage）；結束的階段都排在最後 */
const STAGE_ORDER = ["Checking", "Preparing", "Restoring", "Launching", "Verifying", "AwaitingUser", "Recapturing", "OpenLoL"];

/** 同一個工作的階段只會往前走：晚到的回應（GET /api/status、POST /api/switch）不能蓋掉 SSE 已推來的較新階段 */
function newerJob(/** @type {Job|null|undefined} */ cur, /** @type {Job|null} */ next) {
  const rank = (/** @type {Job} */ j) => (finished(j) ? STAGE_ORDER.length : STAGE_ORDER.indexOf(j.stage));
  return cur && next && cur.id === next.id && rank(cur) > rank(next) ? cur : next;
}

/** 自訂戰績連結欄位：空白或完整網址才能送出（瀏覽器的 type=url 會收 `https:///x` 這種主機是空的）。
 * keep：原本存的值，沒改就不擋（只改別的欄位時不送它，見 editDialog） */
function checkUrlField(/** @type {HTMLInputElement} */ el, keep = "") {
  const check = () => {
    const v = el.value.trim();
    el.setCustomValidity(!v || v === keep || webUrl(v) ? "" : "請輸入完整的網址，以 https:// 或 http:// 開頭");
  };
  el.addEventListener("input", check);
  // 新增對話框的自訂戰績連結欄位在收合的「其他資料」裡：擋下送出時要展開，瀏覽器才看得到、提示得出來
  el.addEventListener("invalid", () => { const d = el.closest("details"); if (d) d.open = true; });
  check();
  return el;
}

let toastTimer = 0;
function hideToast() {
  const t = $("#toast");
  clearTimeout(toastTimer);
  if ("hidePopover" in t && t.matches(":popover-open")) t.hidePopover();
  t.hidden = true;
}
/** 後進 top layer 的蓋在上面：提示還在時又打開對話框（刪完群組回到設定），提示要重新進一次才不會被蓋住 */
function liftToast() {
  const t = $("#toast");
  if (!("showPopover" in t) || !t.matches(":popover-open")) return;
  t.hidePopover();
  t.showPopover();
}
/** stay：不自動消失，由呼叫的人收掉（還在等使用者做某件事的提示） */
function toast(/** @type {string} */ text, stay = false) {
  const t = $("#toast");
  t.textContent = text;
  t.title = "按一下關閉";
  t.onclick = hideToast;
  clearTimeout(toastTimer);
  // 讀得完再消失：中文一般每秒讀 5–8 字，所以每個字 150 毫秒、最少 4 秒、最多 20 秒；按一下就關
  const ms = Math.min(20_000, Math.max(4000, text.length * 150));
  // 對話框是 showModal（top layer）：一般的 z-index 會被遮罩蓋住，toast 也要進 top layer 才看得到
  if ("showPopover" in t) {
    t.setAttribute("popover", "manual");
    t.hidden = false;
    if (t.matches(":popover-open")) t.hidePopover();
    t.showPopover();
  } else {
    // 型別上 HTMLElement 一定有 showPopover，這支是給沒有 popover 的舊瀏覽器
    /** @type {HTMLElement} */ (t).hidden = false;
  }
  if (!stay) toastTimer = window.setTimeout(hideToast, ms);
}

// ---- 載入 ----

// 晚到的回應：同時有好幾個請求在路上時，誰先回來不一定。助手的回應沒有「這是第幾版」可以比，
// 帳號的 updated_at 只是毫秒時間：同一毫秒的兩次寫入分不出先後，還原備份會把它帶回比較舊的值，刪掉的帳號更沒有它。
// 所以分頁自己記先後（seq.accounts：每送出一個清單請求、收到一筆寫入結果、刪掉一筆都加一），各擋一種情況：
// - seq.accounts／accountsShown：較早送出的清單比較晚回來，整份不用（不能把較新清單裡的修改、刪除、新增蓋回去）。
// - accountWrites：這個分頁剛寫入、拿到最新一筆之後，比它早送出的清單只對這一筆失效（別筆照樣更新）；
//   清單裡沒有、但是在清單送出後才新增的，不當成被刪掉。
// - accountDeletions：刪掉的帳號，刪除前送出的寫入晚回來不能把它變回來，比刪除早送出的清單也不能；
//   之後還原備份讓它回來時解除隱藏，但刪除前送出的寫入仍然不算。
// - accountResponses：上面判斷「比刪除早送出」要知道每個回應的請求是什麼時候送出的；不改 HTTP 契約，記在回應物件上。
// 同一筆兩份都有時才比 updated_at（新的贏）。狀態另外用 seq.status／statusShown：這個分頁自己知道的解鎖狀態比還在路上的 GET 新。
// 要只靠 updated_at 判斷，助手得保證每筆每次寫入都嚴格遞增、還原與刪除也帶版本，那要改切帳與資料庫層（switch.rs、store.rs），這次不動。
const seq = { accounts: 0, accountsShown: 0, status: 0, statusShown: 0 };
/** @type {Map<string, number>} 單筆寫入的序號：只保護這一筆，不把其他帳號的清單更新一起丟掉。 */
const accountWrites = new Map();
/** @type {Map<string, {at:number, hidden:boolean}>} 刪除世代：還原只解除隱藏，刪除前開始的寫入仍失效。 */
const accountDeletions = new Map();
/** @type {WeakMap<object, number>} 回應所屬請求開始時的序號；所有回傳帳號的操作共用，不改 HTTP 契約。 */
const accountResponses = new WeakMap();

function markAccountDeleted(/** @type {string} */ id) {
  const at = ++seq.accounts;
  accountDeletions.set(id, { at, hidden: true });
  expandedCustomFields.delete(id);
  return at;
}

/** 套用這個分頁剛寫入後拿到的最新一筆；比它早送出的 GET 只保護這一筆。
 * 回應晚到（CDX8-2）：畫面上這一筆已經是更新的（updated_at 比較大，例如之後的寫入或 GET 已經先回來）就不套用，
 * 已刪除的也不套用。updated_at 一樣的照樣套用（同一毫秒內的兩次寫入，之後的 GET 會再更正） */
function putAccount(/** @type {Account} */ a) {
  const deletion = accountDeletions.get(a.id);
  const started = accountResponses.get(a);
  if (deletion && (deletion.hidden || (started !== undefined && started < deletion.at))) return;
  const cur = S.accounts.get(a.id);
  if (cur && cur.updated_at > a.updated_at) return;
  S.accounts.set(a.id, a);
  accountWrites.set(a.id, ++seq.accounts);
}

/** 這一筆變了位置（自己按星號、新增、切帳完成）：重新讀清單，照助手的排序把它插回去，其他列不動。
 * 排序規則只在助手（app.rs 的 sort_default）：清單本來就照它排好，這裡只看那份順序，排在它在助手清單裡前面、最接近的那筆之後。
 * 背景更新不呼叫這個，列不會在游標底下跳 */
async function reposition(/** @type {string} */ id) {
  await loadAccounts(false).catch(() => {});
  const i = S.serverOrder.indexOf(id);
  if (i < 0) return;
  const rest = S.order.filter((x) => x !== id);
  let at = 0;
  for (let j = i - 1; j >= 0; j--) {
    const before = rest.indexOf(S.serverOrder[j]);
    if (before >= 0) { at = before + 1; break; }
  }
  S.order = [...rest.slice(0, at), id, ...rest.slice(at)];
}

/** 按星號：自己按的，卡片當下就移進（或移出）前面的置頂區；背景更新時順序照舊不動 */
function togglePin(/** @type {Account} */ a) {
  return patch(a, { pinned: !a.pinned }).then(() => reposition(a.id)).then(renderList).catch((e) => toast(e.message));
}

function dropAccount(/** @type {string} */ id) {
  S.accounts.delete(id);
  accountWrites.set(id, markAccountDeleted(id));
}

async function loadAccounts(reorder) {
  const n = ++seq.accounts;
  const known = new Set(S.accounts.keys());
  /** @type {Account[]} */
  const list = await api("GET", "/api/accounts");
  if (n < seq.accountsShown) return;
  seq.accountsShown = n;
  const next = new Map(list.map((a) => [a.id, a]));
  for (const [id, written] of accountWrites) {
    if (written <= n) continue;
    const cur = S.accounts.get(id);
    const incoming = next.get(id);
    if (!cur) next.delete(id);
    // 查詢開始時已存在、清單卻沒有的，是伺服器刪掉了；只有期間新增的才補進去。
    else if (incoming ? cur.updated_at >= incoming.updated_at : !known.has(id)) next.set(id, cur);
  }
  for (const id of S.accounts.keys()) if (!next.has(id)) markAccountDeleted(id);
  for (const id of next.keys()) {
    const deletion = accountDeletions.get(id);
    if (deletion) deletion.hidden = false;
  }
  S.accounts = next;
  S.serverOrder = list.map((a) => a.id);
  const ids = new Set(next.keys());
  // 去重：同一筆不能排兩次（畫面會出現兩列一樣的帳號）
  if (reorder) S.order = [...ids];
  else S.order = [...new Set([...S.order.filter((id) => ids.has(id)), ...ids])];
}

async function loadGroups() {
  S.groups = await api("GET", "/api/groups");
  if (S.group != null && !S.groups.some((g) => g.id === S.group)) setGroupFilter(null);
}

const groupName = (/** @type {number} */ id) => S.groups.find((g) => g.id === id)?.name ?? "";

async function loadFields() {
  S.fields = await api("GET", "/api/fields");
  // 正在編輯的欄位被（別的分頁）刪掉了：值也一起刪了，草稿存不回去，說一聲再收起來
  for (const [id, e] of [...S.editing]) {
    if (e.kind !== "custom" || S.fields.some((f) => String(f.id) === e.field)) continue;
    S.editing.delete(id);
    stashedEditors.delete(id);
    toast("正在編輯的自訂欄位已經被刪除了，草稿沒有儲存");
  }
}

async function refreshStatus() {
  const n = ++seq.status;
  // 這次讀到的狀態是在切換完成之後才問的：套用後就以它為準
  const done = S.doneJustNow;
  // 問的時候已經看過的工作，助手卻說沒有，才是它重新啟動過；問了之後才開始的工作，這份回應本來就不知道
  const asked = S.status?.job?.id;
  try {
    /** @type {Status} */
    const st = await api("GET", "/api/status");
    if (n < seq.statusShown) return;
    seq.statusShown = n;
    const job = S.status?.job ?? null;
    st.job = newerJob(job, st.job ?? (job?.id === asked ? interrupted(job) : job));
    S.status = st;
    if (S.doneJustNow === done) S.doneJustNow = null;
  } catch {
    return;
  }
  renderLock();
  renderBanners();
  renderClientLine();
  renderList();
}

/** 助手回報沒有工作：工作只放在助手的記憶體，它重新啟動過就不記得了。沿用這個分頁最後看到的；那時還沒結束的，就是被重啟打斷了 */
function interrupted(/** @type {Job|null|undefined} */ last) {
  if (!last || finished(last)) return last ?? null;
  return { ...last, stage: "Failed", message: `助手重新啟動，「${last.account_name}」的切換中斷了。要再試，按它的按鈕重新開始`,
    finished_at: Date.now(), login_deadline: null, confirm: null, target_signed_in: false };
}

async function loadAll(reorder) {
  try {
    await Promise.all([loadAccounts(reorder), loadGroups(), loadFields()]);
    S.authorized = true;
  } catch (e) {
    renderBanners();
    return;
  }
  await refreshStatus();
}

/** 重新讀取帳號清單，回傳這一筆最新的資料（已經被刪掉就是 undefined） */
async function reloadAccount(/** @type {string} */ id) {
  await loadAccounts(false).catch(() => {});
  renderList();
  return S.accounts.get(id);
}

let accountsTimer = 0;
function scheduleAccounts() {
  clearTimeout(accountsTimer);
  accountsTimer = window.setTimeout(async () => {
    try {
      await loadAccounts(false);
      renderList();
      renderClientLine();
    } catch {}
  }, 150);
}

function setConnected(/** @type {boolean} */ ok) {
  if (S.connected === ok) return;
  S.connected = ok;
  renderBanners();
  renderClientLine();
  renderList();
}

function connectEvents() {
  const es = new EventSource("/api/events");
  es.onopen = () => {
    if (!S.connected) {
      setConnected(true);
      loadAll(false);
      checkBuild();
    }
  };
  es.onerror = () => setConnected(false);
  es.onmessage = (m) => {
    const e = JSON.parse(m.data);
    if (e.type === "job") {
      if (S.status) S.status.job = newerJob(S.status.job, e.job);
      if (e.job?.stage === "Done" && S.status?.job?.id === e.job.id) {
        S.doneJustNow = e.job.account_id;
        // 剛切過去的帳號就是最近使用的：照助手的排序移過去（助手在完成前就記好最近使用）。其他時候順序不動，列不會在游標底下跳
        if (e.job.account_id) reposition(e.job.account_id).then(renderList);
        refreshStatus();
      }
      renderBanners();
      renderList();
    } else if (e.type === "accounts") scheduleAccounts(); // 整份重新讀：事件不帶改到哪幾筆，沒變的列畫面沿用、不重建
    else if (e.type === "groups") loadGroups().then(() => { renderGroups(); renderList(); }).catch(() => {});
    else if (e.type === "fields") loadFields().then(() => { renderList(); refreshFieldList?.(); }).catch(() => {});
    else if (e.type === "lock") setUnlocked(e.unlocked);
    else if (e.type === "status") refreshStatus();
    else if (e.type === "sync" && !e.ok) toast(e.message);
    // 這個分頁收得太慢、漏掉了幾則通知：整份重新載入
    else if (e.type === "resync") loadAll(false);
  };
}

// ---- 頂端與通知 ----

/** 選單依觸發鈕定位；靠底部往上開，避免長選單伸出視窗。 */
function positionMenu(/** @type {HTMLElement} */ menu, /** @type {HTMLElement} */ trigger) {
  const edge = 8;
  const r = trigger.getBoundingClientRect();
  // 視窗底部固定著橫幅時，可用的底邊是橫幅上緣：選單不往下長進橫幅底下
  const floor = window.innerHeight - ($("#banners")?.offsetHeight ?? 0);
  const below = floor - r.bottom - edge * 2;
  const above = r.top - edge * 2;
  menu.style.maxHeight = `${Math.max(0, Math.max(below, above))}px`;
  const m = menu.getBoundingClientRect();
  menu.style.left = `${Math.max(edge, Math.min(r.right - m.width, window.innerWidth - m.width - edge))}px`;
  menu.style.top = `${Math.max(edge, below >= m.height || below >= above ? r.bottom + edge : r.top - m.height - edge)}px`;
}

/** 頁首與帳號選單共用鍵盤操作；Tab 正常離開，Escape 返回觸發鈕。 */
function menuKeys(/** @type {KeyboardEvent} */ e, /** @type {HTMLElement} */ menu, close) {
  if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); close(true); return; }
  if (e.key === "Tab") {
    e.preventDefault();
    const trigger = /** @type {HTMLElement} */ (menu.previousElementSibling);
    const controls = /** @type {HTMLElement[]} */ ([...document.querySelectorAll("button:not([disabled]), a[href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]")])
      .filter((el) => el.tabIndex >= 0 && el.getClientRects().length && !el.closest(".menu-list"));
    const target = e.shiftKey ? trigger : controls[controls.indexOf(trigger) + 1] ?? controls[0];
    // 關選單會重畫那一列，但其他控制項都是原地沿用的節點（見 morph），關完直接移過去
    close(false);
    target?.focus();
    return;
  }
  if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(e.key)) return;
  e.preventDefault();
  const items = /** @type {HTMLElement[]} */ ([...menu.querySelectorAll("button:not([disabled]), a[href]")]);
  const i = items.indexOf(/** @type {HTMLElement} */ (document.activeElement));
  const next = e.key === "Home" ? 0 : e.key === "End" ? items.length - 1
    : (i + (e.key === "ArrowDown" ? 1 : items.length - 1)) % items.length;
  items[next]?.focus();
}

function renderLayout() {
  $("#list").classList.toggle("cards", S.layout === "cards");
  for (const b of document.querySelectorAll(".layout button")) b.setAttribute("aria-pressed", String(/** @type {HTMLElement} */ (b).dataset.layout === S.layout));
}

function renderLock() {
  const b = $("#lock");
  const unlocked = !!S.status?.unlocked;
  const minutes = S.status?.idle_lock_minutes ?? 15;
  const autoLock = minutes === 0
    ? "閒置時不鎖定，電腦鎖定時仍會鎖回"
    : `電腦鎖定或閒置 ${minutes} 分鐘也會自動鎖回`;
  b.dataset.unlocked = String(unlocked);
  if (unlocking) {
    b.replaceChildren(icon("lock"), "等待 Windows Hello…");
    b.title = HELLO_HINT;
    return;
  }
  b.replaceChildren(icon(unlocked ? "unlock" : "lock"), unlocked ? "已解鎖" : "已鎖定");
  b.title = unlocked ? `敏感操作已解鎖，按一下鎖回（切帳中鎖回會停止切換）。${autoLock}。` : "複製密碼、切帳等操作前會用 Windows Hello 確認";
}

/** 頂端的鎖頭：鎖定時解鎖；已解鎖時鎖回，切帳進行中會讓它停下來，先問 */
async function toggleLock() {
  try {
    if (!S.status?.unlocked) return void (await unlock());
    const job = S.status.job;
    if (job && !finished(job) && !(await confirmDialog("鎖回", `正在切換「${job.account_name}」，鎖回會停止這次切換。`, "仍要鎖回"))) return;
    await api("POST", "/api/lock");
    setUnlocked(false);
  } catch (e) { toast(e.message); }
}

/** 上次畫出來的橫幅（倒數文字以外的結構）。內容沒變就不重畫：狀態更新很頻繁，每次重畫都會換掉按鈕，
 * 「等你登入」橫幅上複製鈕的「已複製」會被洗掉，按到一半的點擊也可能落空 */
let bannersShown = "";
/** 上次畫出來的常駐提示，同上 */
let noticesShown = "";

/** 系統設定要求減少動態：列不滑、橫幅不浮入 */
const reduceMotion = () => typeof matchMedia === "function" && matchMedia("(prefers-reduced-motion: reduce)").matches;

/** 切帳的橫幅（帶 data-job）固定在視窗底部，來來去去不推清單；其他提示（斷線、新版、備份失敗…）常駐、沒有關閉鈕，放在清單上方 */
function renderBanners() {
  // 尚未授權時這幾顆按了只會失敗：一起停用
  for (const id of ["#add", "#import", "#settings"]) /** @type {HTMLButtonElement} */ ($(id)).disabled = !S.authorized;
  const items = bannerItems();
  // 切帳與遊戲設定的提醒放底部：它們自己冒出來，放清單上方會把整張表往下推
  const docks = (/** @type {HTMLElement} */ b) => b.dataset.job != null || b.dataset.dock != null;
  const docked = items.filter(docks);
  noticesShown = showIfChanged($("#notices"), items.filter((b) => !docks(b)), noticesShown);
  const wasEmpty = bannersShown === "";
  bannersShown = showIfChanged($("#banners"), docked, bannersShown);
  // 從沒有橫幅變成有：從底下浮上來，不要瞬間蓋住最下面那一列（換內容時不再動）
  if (wasEmpty && docked.length && !reduceMotion()) {
    $("#banners").animate?.([{ transform: "translateY(12px)", opacity: 0 }, { transform: "none", opacity: 1 }], { duration: 160, easing: "cubic-bezier(.2, 0, 0, 1)" });
  }
  trackDockHeight();
  tickCountdowns();
}

/** 內容（結構）跟上次一樣就不動畫面上的節點；回傳這次的結構，下次比對用 */
function showIfChanged(/** @type {HTMLElement} */ box, /** @type {HTMLElement[]} */ items, /** @type {string} */ shown) {
  const now = h("div", {}, ...items).innerHTML;
  if (now !== shown) box.replaceChildren(...items);
  return now;
}

/** @type {ResizeObserver|null} */
let dockObserver = null;
/** 底部橫幅現在的高度，與 body 底下實際留的空白 */
let dockHeight = 0, dockReserved = 0;

/** 量底部橫幅的高度：--dock-h 給 toast 墊高、選單的可用底邊、鍵盤捲動的對齊；--dock-reserve 是 body 底下的留白，最後一列捲得出來。
 * 用 ResizeObserver 是因為視窗變窄時橫幅會折行變高，不只在換內容時變 */
function trackDockHeight() {
  if (dockObserver || typeof ResizeObserver !== "function") return;
  const dock = $("#banners");
  dockObserver = new ResizeObserver(() => {
    dockHeight = dock.offsetHeight;
    applyDock();
    repositionOpenMenus();
  });
  dockObserver.observe(dock);
  // 變矮時暫時留著的空白，等往上捲到收掉也看不出來再收
  addEventListener("scroll", () => { if (dockReserved > dockHeight) applyDock(); }, { passive: true });
}

function applyDock() {
  const root = document.documentElement.style;
  root.setProperty("--dock-h", `${dockHeight}px`);
  const next = dockReserve(dockHeight, dockReserved);
  if (next !== dockReserved) root.setProperty("--dock-reserve", `${(dockReserved = next)}px`);
}

/** body 底下要留多少空白。橫幅變高立刻跟上；變矮時，收掉會讓已經捲到最底的頁面被瀏覽器往上夾（整頁往下掉，捲動事件還會收掉開著的選單），
 * 那就先留著 */
function dockReserve(/** @type {number} */ height, /** @type {number} */ reserved) {
  if (height >= reserved) return height;
  // 收掉之後頁面短到不用捲時，最多只能捲到 0
  const maxScrollAfter = Math.max(0, document.documentElement.scrollHeight - (reserved - height) - window.innerHeight);
  return window.scrollY > maxScrollAfter ? reserved : height;
}

/** 底部橫幅出現或變高時，開著的選單重新照可用空間擺（見 positionMenu） */
function repositionOpenMenus() {
  const menu = /** @type {HTMLElement|null} */ ($("#list").querySelector(".menu-list"));
  if (menu) positionMenu(menu, /** @type {HTMLElement} */ (menu.previousElementSibling));
}

/** 要顯示的提示與橫幅（還沒放進畫面；renderBanners 分成清單上方與視窗底部兩處）。切帳完成改用 toast、不放橫幅：它幾秒後就該消失，不必等人按關閉 */
function bannerItems() {
  /** @type {HTMLElement[]} */
  const items = [];
  const warn = (/** @type {string} */ text) => items.push(h("div", { class: "banner warn" }, h("span", { class: "grow" }, text)));
  if (!S.authorized) {
    warn("尚未授權：請用「開啟帳號管理」捷徑開啟一次，之後這個書籤就能直接使用。");
    return items;
  }
  if (!S.connected) {
    items.push(h("div", { class: "banner bad" }, h("span", { class: "grow" }, "助手未連線：畫面與未儲存的草稿會保留，重新連線前無法儲存。助手沒在跑的話，用「開啟帳號管理」捷徑重新啟動。")));
  }
  if (S.newBuild) {
    items.push(h("div", { class: "banner info" },
      h("span", { class: "grow" }, "助手已經更新，這個分頁還是舊版的畫面（新功能看不到、有些操作可能不對）。先儲存手上的編輯，再重新整理。"),
      h("button", { onclick: () => location.reload() }, "重新整理")));
  }
  if (S.status?.backup_error) {
    warn(`自動備份沒有成功：${S.status.backup_error.replace(/[。.]\s*$/, "")}。資料本身已經存好，助手會在下一次變更時再試${S.status.backup_error.includes("lam.log") ? "" : "；詳情記在 lam.log"}。`);
  }
  if (S.status?.damaged_secrets?.length) {
    warn(`「${S.status.damaged_secrets.join("」、「")}」保存的密碼或快速登入壞掉了、解不開（資料損毀，不是金鑰不對）。重新儲存密碼或設定快速登入就好；也可以還原較早的備份。`);
  }
  const job = S.status?.job;
  if (job && !finished(job)) {
    const kind = job.stage === "AwaitingUser" ? "warn" : "info";
    // 倒數的文字由 tickCountdowns 每秒填，不算進「內容有沒有變」
    // 助手斷線時不知道工作還在不在跑：倒數拿掉、取消停用，標成最後已知（同 renderClientLine）
    const countdown = S.connected && job.stage === "AwaitingUser" && job.login_deadline
      ? h("span", { class: "countdown", dataset: { deadline: String(job.login_deadline) } }) : null;
    // 進行中的步驟，階段名與訊息說的是同一件事（「關閉客戶端：關閉 Riot 客戶端」）：只留訊息。等你登入的訊息是要人照著做的一句話，標題留著
    const text = job.stage === "AwaitingUser"
      ? [h("strong", {}, `「${job.account_name}」${STAGE_ZH.AwaitingUser}`), "：", job.message, countdown]
      : [h("strong", {}, `「${job.account_name}」`), job.message];
    // 按了取消到工作真的停下來，可能要等手上那一步做完（例如關閉 Riot Client）：先改成「停止中…」，不再收第二次
    const stopping = cancelledHere === job.id;
    items.push(
      h("div", { class: `banner ${kind}`, dataset: { job: job.id } },
        h("span", { class: "grow" }, S.connected ? null : "最後已知（助手未連線）：", ...text),
        ...loginHelpers(job),
        h("button", { disabled: stopping || !S.connected, title: S.connected ? undefined : "助手未連線", onclick: () => cancelJob(job) },
          stopping ? (job.touched_client ? "停止中…" : "取消中…") : job.touched_client ? "停止後續步驟" : "取消")),
    );
  } else if (job?.stage === "Done") {
    announceDone(job);
  } else if (job?.stage === "Cancelled" && job.id === cancelledHere) {
    // 自己剛在這個分頁按的取消：不需要一條要手動關的收據，用 toast 說一聲結果（客戶端有沒有被動到）就好。
    // 別的原因的取消（重新鎖定、別的分頁按的）照舊留橫幅：那是這個分頁的人不知道的事
    announceCancelled(job);
  } else if (job && job.id !== S.dismissedJob && showFailure(job)) {
    // 失敗與取消留著等使用者按關閉：原因要讀完、可能要照著處理；切帳時人常在 Riot Client 的視窗，自己消失就錯過了
    const kind = job.stage === "Cancelled" ? "info" : "bad";
    items.push(
      h("div", { class: `banner ${kind}`, dataset: { job: job.id } },
        h("span", { class: "grow" }, ...(job.stage === "Cancelled" ? [cancelledText(job)] : [h("strong", {}, `${STAGE_ZH[job.stage] ?? job.stage}`), "：", job.message])),
        // Riot Client 一直停在啟動中：使用者確認後才關掉重開（規格 v1.4）
        job.confirm === "restart_starting"
          ? h("button", { class: "danger", onclick: () => restartStartingClient(job) }, "仍要關閉重開")
          : null,
        h("button", { onclick: () => dismissJob(job.id) }, "關閉")),
    );
  }
  const reminder = settingsReminder();
  if (reminder) items.push(reminder);
  return items;
}

/** 登入的帳號跟「我的遊戲設定」不一樣（助手每次登入比一次）。別的帳號是還沒套用；
 * 存設定的那個帳號多半是自己改過設定，主要的動作是重新存一份，其他帳號才套得到新的 */
function settingsReminder() {
  const r = S.status?.game_settings_reminder, g = S.status?.game_settings, job = S.status?.job;
  const a = r && S.accounts.get(r.account_id);
  if (!r || !g || !a || currentId() !== a.id || (job && !finished(job))) return null;
  const own = g.source_account_id === a.id;
  const lock = own ? null : S.status?.game_settings_lock;
  const offline = S.connected ? undefined : "助手未連線";
  const text = own
    ? `的遊戲設定跟你之前從它存的不一樣（${r.count} 項）。要讓其他帳號也用現在這份，就重新存一次。`
    : `的遊戲設定跟你存的不一樣（${r.count} 項）。${lock ? `${lock}。` : ""}`;
  return h("div", { class: "banner info", dataset: { dock: "settings" } },
    h("span", { class: "grow" }, h("strong", {}, `「${a.nickname}」`), text),
    h("button", { disabled: !S.connected, title: offline, onclick: () => settingsDiffDialog(a) }, "看差異"),
    own ? h("button", { disabled: !S.connected, title: offline, onclick: () => captureGameSettings(a) }, "存成我的遊戲設定")
      : h("button", { disabled: !S.connected || !!lock, title: offline ?? lock ?? undefined, onclick: () => applyGameSettings(a) }, "套用"),
    h("button", { disabled: !S.connected, title: offline ?? "下次登入這個帳號才會再提醒", onclick: dismissSettingsReminder }, "這次不用"));
}

async function dismissSettingsReminder() {
  try {
    await api("DELETE", "/api/game-settings/reminder");
    if (S.status) S.status.game_settings_reminder = null;
    renderBanners();
  } catch (e) { toast(e.message); }
}

/** 看得懂的設定名稱；沒列到的照 LoL 設定檔裡的原名顯示（原名本來就會一起列出來） */
const SETTING_ZH = /** @type {Record<string, string>} */ ({
  CameraMode: "開局鎖定視角", CameraLockMode: "鎖定視角模式", CursorScale: "游標大小", GameMouseSpeed: "滑鼠速度",
  EnableScreenShake: "畫面震動", SnapCameraOnRespawn: "重生時視角移回英雄", MapScrollSpeed: "視角移動速度（滑鼠）", KeyboardScrollSpeed: "視角移動速度（鍵盤）",
  AutoAcquireTarget: "自動攻擊", EnableTargetedAttackMove: "攻擊移動以游標附近為目標", RelativeTeamColors: "相對隊伍顏色", PredictMovement: "移動預測",
  GlobalScale: "介面大小", MinimapScale: "小地圖大小", ShopScale: "商店大小", ChatScale: "聊天視窗大小", DeathRecapScale: "死亡回顧大小",
  FlipMiniMap: "小地圖放左邊", ShowTeamFramesOnLeft: "隊友頭像放左邊", MinimapMoveSelf: "點小地圖移動", ShowTimestamps: "聊天顯示時間", ShowAllChannelChat: "顯示全頻聊天",
  ShowAttackRadius: "顯示攻擊範圍", ShowSpellCosts: "顯示技能消耗", ShowSummonerNames: "顯示召喚師名稱", DrawHealthBars: "顯示血條", NumericCooldownFormat: "冷卻時間格式",
  SmartCastOnKeyRelease: "放開按鍵才快速施法", EnableChatFilter: "聊天過濾", EnableHUDAnimations: "介面動畫",
  ColorBrightness: "亮度", ColorContrast: "對比", ColorGamma: "Gamma", ColorLevel: "色彩濃度", ColorPalette: "色盲模式",
  MasterVolume: "主音量", MusicVolume: "音樂音量", AnnouncerVolume: "播報員音量", VoiceVolume: "語音音量", SfxVolume: "音效音量", AmbienceVolume: "環境音量", PingsVolume: "信號音量",
  MasterMute: "全部靜音", MusicMute: "音樂靜音", AnnouncerMute: "播報員靜音", VoiceMute: "語音靜音", SfxMute: "音效靜音", AmbienceMute: "環境音靜音", PingsMute: "信號靜音",
  evtPlayerAttackMove: "攻擊移動", evtPlayerAttackMoveClick: "攻擊移動（直接點）", evtPlayerMoveClick: "移動", evtPlayerStopPosition: "停止", evtPlayerHoldPosition: "原地不動",
  evtCameraLockToggle: "切換鎖定視角", evtCameraSnap: "視角移到自己", evtOpenShop: "開商店", evtShowScoreBoard: "計分板", evtChampionOnly: "只選英雄",
  evtPlayerPingMIA: "信號：敵人消失", evtPlayerPingOMW: "信號：正在路上", evtPushToTalk: "按鍵說話", evtPushToTalkTeam: "按鍵說話（隊伍）",
  autoJoin: "自動加入組隊語音", autoJoinTeamVoice: "自動加入全隊語音", inputMode: "麥克風模式", muteOnConnect: "進語音時先靜音",
  pushToTalkKey: "按鍵說話", pushToTalkTeamKey: "按鍵說話（隊伍）",
  evtToggleFPSAndLatency: "顯示 FPS 與延遲", evtChatHistory: "聊天紀錄", evtSelectSelf: "選自己",
});
/** 施放方式的前綴，長的在前 */
const CAST_ZH = [["SmartPlusSelfCastWithIndicator", "快速施法到自己（顯示範圍）"], ["SmartCastWithIndicator", "快速施法（顯示範圍）"],
  ["SmartPlusSelfCast", "快速施法到自己"], ["NormalCast", "一般施法"], ["SmartCast", "快速施法"], ["SelfCast", "對自己施放"], ["LevelSpell", "升級"], ["Cast", ""], ["Use", ""]];
const SPELL_KEYS = "QWER";

/** 設定的中文名稱；認不出來是 null */
function settingLabel(/** @type {string} */ name) {
  if (Object.hasOwn(SETTING_ZH, name)) return SETTING_ZH[name];
  const smart = /^evt(.+)smart$/.exec(name);
  if (smart) {
    const key = settingLabel(`evt${smart[1]}`);
    return key && `${key} 用快速施法`;
  }
  const ally = /^evtSelectAlly([1-4])$/.exec(name);
  if (ally) return `選隊友 ${ally[1]}`;
  if (!name.startsWith("evt")) return null;
  const rest = name.slice(3);
  for (const [prefix, how] of CAST_ZH) {
    if (!rest.startsWith(prefix)) continue;
    const what = prefix === "LevelSpell" ? `Spell${rest.slice(prefix.length)}` : rest.slice(prefix.length);
    const spell = /^Spell([1-4])$/.exec(what), summoner = /^AvatarSpell([12])$/.exec(what), slot = /^Item([1-6])$/.exec(what);
    const target = spell ? `${SPELL_KEYS[Number(spell[1]) - 1]} 技能` : summoner ? `召喚師技能 ${summoner[1]}` : slot ? `道具 ${slot[1]}` : what === "VisionItem" ? "飾品" : null;
    return target && (how ? `${target}：${how}` : target);
  }
  return null;
}

/** 設定值換成看得懂的：只有名稱看得出是開關或音量的才換，其他照檔案裡的值 */
function settingValue(/** @type {string} */ name, /** @type {string|null} */ value) {
  if (value === null) return "（沒有這項）";
  if (value === "") return /^pushToTalk/.test(name) ? "沒設按鍵" : "（空白）";
  if (name === "inputMode") return value === "pushToTalk" ? "按鍵說話" : value === "voiceActivity" ? "自動感應" : value;
  if (/^(autoJoin|autoJoinTeamVoice|muteOnConnect)$/.test(name)) return value === "true" ? "開" : value === "false" ? "關" : value;
  if (/^\[<Unbound>\](,\[<Unbound>\])*$/.test(value)) return "沒設按鍵";
  if (/^(Enable|Show|Hide|Draw|Flip)|Mute$|_Enabled$|^evt.+smart$|^(SnapCameraOnRespawn|AutoAcquireTarget|PredictMovement|RelativeTeamColors|MinimapMoveSelf|SmartCastOnKeyRelease)$/.test(name) && /^[01]$/.test(value)) return value === "1" ? "開" : "關";
  if (/^[\d.]+$/.test(value) && Number.isFinite(Number(value))) {
    return /Volume$/.test(name) && Number(value) <= 1 ? `${Math.round(Number(value) * 100)}%` : String(Number(value));
  }
  return value.replaceAll("[<Unbound>]", "沒設");
}

/** 差異分成幾類，照這個順序列 */
function settingGroup(/** @type {SettingDiff} */ d) {
  if (d.file === "input") return "快捷鍵";
  if (d.file === "voice") return "語音";
  if (d.section === "Volume") return "音效";
  if (d.section === "HUD" || d.section === "FloatingText") return "介面";
  return d.section === "General" ? "一般" : "其他";
}
const SETTING_GROUPS = ["一般", "介面", "音效", "快捷鍵", "語音", "其他"];

/** 差異清單的內容；名稱認得的排前面，原名放在下面一行 */
function settingsDiffBody(/** @type {SettingDiff[]} */ items) {
  if (!items.length) return [h("p", {}, "完全一樣，沒有需要套用的項目。")];
  const body = [];
  for (const group of SETTING_GROUPS) {
    const rows = items.filter((d) => settingGroup(d) === group).map((d) => ({ d, label: settingLabel(d.name) }));
    if (!rows.length) continue;
    rows.sort((x, y) => Number(!x.label) - Number(!y.label));
    body.push(h("h3", {}, `${group}（${rows.length}）`), h("table", { class: "settings-diff" },
      h("thead", {}, h("tr", {}, h("th", { scope: "col" }, "設定"), h("th", { scope: "col" }, "現在"), h("th", { scope: "col" }, "存的"))),
      h("tbody", {}, ...rows.map(({ d, label }) => h("tr", {},
        h("th", { scope: "row" }, label ?? d.name, label ? h("span", { class: "muted" }, d.name) : null),
        h("td", {}, settingValue(d.name, d.now)), h("td", {}, settingValue(d.name, d.saved)))))));
  }
  return body;
}

/** 目前登入的帳號跟「我的遊戲設定」差在哪：開的時候請助手重新比一次 */
async function settingsDiffDialog(/** @type {Account} */ a) {
  try {
    const r = /** @type {{account_id:string|null,items:SettingDiff[]}} */ (await api("GET", "/api/game-settings/differences"));
    if (r.account_id !== a.id) return toast("登入的帳號已經換了，沒有比對");
    const g = S.status?.game_settings;
    const intro = r.items.length ? h("p", { class: "muted" }, `「現在」是「${a.nickname}」目前的值；「存的」是${g ? `從${gameSettingsSource(g)}存的` : ""}我的遊戲設定。共 ${r.items.length} 項不一樣。`) : null;
    await formDialog(`遊戲設定的差異：${a.nickname}`, [intro, ...settingsDiffBody(r.items)], null);
  } catch (e) { toast(e.message); }
}

/** 「Riot Client 一直停在啟動中」被擋下的切帳：使用者確認後帶 confirm_restart_starting 重送 */
async function restartStartingClient(/** @type {Job} */ job) {
  try {
    const next = await api("POST", "/api/switch", { account_id: job.account_id, confirm_restart_starting: true });
    // 送成功才收掉橫幅：失敗（例如鎖定）時按鈕留著，不必重按切換、再等一次
    dismissJob(job.id);
    if (S.status) S.status.job = newerJob(S.status.job, next);
    renderBanners();
    renderList();
  } catch (e) { toast(e.message); }
}

/** @type {string|null} 這個分頁按了取消（或停止後續步驟）的工作 */
let cancelledHere = null;

function cancelJob(/** @type {Job} */ job) {
  cancelledHere = job.id;
  renderBanners();
  api("DELETE", "/api/job").catch((e) => { cancelledHere = null; renderBanners(); toast(e.message); });
}

/** 停下來的切帳：客戶端被動過就不在原本的帳號了，說怎麼回去（訊息自己已經說了下一步的不重複） */
function cancelledText(/** @type {Job} */ job) {
  const next = job.touched_client && !job.message.includes("再試") ? "。要回到原本的帳號，按它的「切換」" : "";
  return `「${job.account_name}」沒有切換完成：${job.message}${next}`;
}

/** 自己按的取消結束了：toast 報一次、記成已關閉（重新整理也不會再跑出橫幅） */
function announceCancelled(/** @type {Job} */ job) {
  if (S.dismissedJob === job.id) return;
  rememberDismissed(job.id);
  toast(cancelledText(job));
}

/** @type {string|null} 這個分頁畫過的失敗／取消橫幅（工作 id） */
let failureShown = null;

/**
 * 失敗與取消的橫幅要不要顯示（使用者按關閉的另外擋）。
 * 打開分頁時只顯示 10 分鐘內結束的：更早的多半已經處理過。這個分頁畫過的就一直留著，不照時間收：
 * 人在 Riot Client 弄超過 10 分鐘，回到分頁那一刻重畫，橫幅會正好在要看的時候消失。
 * 後來登入了要切的那個帳號（例如等你登入逾時後才登入，或自己用別的方式切好），事情已經解決，收掉並記成關閉；
 * 結束時就已經是那個帳號的（例如只是開 LoL 失敗，助手記在 target_signed_in），登入著不代表解決了，照樣留著。
 */
function showFailure(/** @type {Job} */ job) {
  if (!job.finished_at) return false;
  if (failureShown !== job.id) {
    if (Date.now() - job.finished_at >= 10 * 60_000) return false;
    failureShown = job.id;
  }
  if (!job.target_signed_in && currentId() === job.account_id) {
    rememberDismissed(job.id);
    return false;
  }
  return true;
}

/** 關掉結果橫幅；記在這個瀏覽器，重新整理或開新分頁也不會再跑出來 */
function dismissJob(/** @type {string} */ id) {
  rememberDismissed(id);
  renderBanners();
}

function rememberDismissed(/** @type {string} */ id) {
  S.dismissedJob = id;
  try { localStorage.setItem("dismissedJob", id); } catch {}
}

/** @type {string|null} 已經用 toast 報過完成的工作 */
let announcedJob = null;

/** 切帳完成用 toast 報一次（SSE 與狀態查詢都會帶來同一個完成的工作）；打開分頁時看到的是早就完成的，不報 */
function announceDone(/** @type {Job} */ job) {
  if (job.id === announcedJob) return;
  announcedJob = job.id;
  if (job.finished_at && Date.now() - job.finished_at < 30_000) toast(`完成：${job.message}`);
}

/** 更新「等你登入」的剩餘時間 */
function tickCountdowns() {
  for (const el of document.querySelectorAll("#banners .countdown")) {
    const left = Math.max(0, Number(/** @type {HTMLElement} */ (el).dataset.deadline) - Date.now());
    const s = Math.ceil(left / 1000);
    // 整段不斷行（樣式表的 .countdown），前面的點用不換行空格黏住訊息的最後一個字
    el.textContent = `${DOT}${s > 0 ? `剩 ${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}` : "時間到"}`;
  }
}

/** 等使用者在 Riot Client 登入時，直接在橫幅複製這個帳號的帳號與密碼 */
function loginHelpers(/** @type {Job} */ job) {
  const a = job.stage === "AwaitingUser" ? S.accounts.get(job.account_id) : undefined;
  if (!a) return [];
  return [
    a.login_name ? copyButton(a, "login_name", "複製帳號", "copy", { class: "copy-btn" }) : null,
    a.has_password ? copyButton(a, "password", "複製密碼", "key", { class: "copy-btn" }) : null,
  ];
}

function renderClientLine() {
  const st = S.status;
  const el = $("#client-line");
  if (!st) return void (el.textContent = "");
  const parts = [];
  const cur = currentId() ? S.accounts.get(currentId() ?? "") : null;
  if (st.client === "signed_in") parts.push(cur ? `目前登入：${cur.nickname}` : "目前登入的帳號還沒連結：按「新增帳號」加入，或在既有紀錄選「更多 → 連結目前登入」。");
  else parts.push({ not_running: "Riot Client 未執行", starting: "Riot Client 啟動中", background: "Riot Client 視窗已關（背景服務還在）", needs_login: "Riot Client 停在登入畫面", unknown: "讀不到 Riot Client 狀態" }[st.client] ?? "");
  // 沒登入任何帳號（例如切到一半取消）：說下一步
  const job = st.job;
  if (["not_running", "background", "needs_login"].includes(st.client) && !(job && !finished(job))) parts.push("按帳號的「切換」登入");
  const lock = st.switch_lock;
  // 鎖住切帳的原因自己就帶 LoL 的狀態（「選角中，現在不能切換帳號」）：有它就不在前面再寫一次「LoL：選角中」
  if (lock) parts.push(`LoL：${lock}`);
  else if (st.league_phase) parts.push(`LoL：${PHASE_ZH[st.league_phase] ?? st.league_phase}`);
  else if (st.league_open) parts.push("LoL 已開啟");
  if (!lock && st.unfinished_game) parts.push("遊戲已關閉但對局還沒結束：切換前會先確認");
  // 助手斷線時這一行不會再更新：講明是最後已知的，不要看起來像即時的
  el.textContent = (S.connected ? "" : "最後已知（助手未連線）：") + parts.join(" · ");
}

// ---- 清單 ----

function inView(/** @type {Account} */ a) {
  return S.view === "archived" ? isShelved(a) : !isShelved(a);
}

/** 收起來的帳號（封存）：不切帳、不置頂、不邀請設定目標，操作欄的按鈕靠右收攏 */
const isShelved = (/** @type {Account} */ a) => a.lifecycle === "Archived";

/** 符合搜尋的字（沒在搜尋就都算符合） */
function matches(/** @type {Account} */ a) {
  if (!S.query) return true;
  const q = S.query.toLowerCase();
  return [a.nickname, a.login_name, a.riot_id, a.notes, a.lock_reason, ...Object.values(a.custom_fields ?? {})].some((v) => v && v.toLowerCase().includes(q));
}

function visible(/** @type {Account} */ a) {
  if (!inView(a)) return false;
  if (S.group != null && a.group_id !== S.group) return false;
  return matches(a);
}

const VIEW_OF = (/** @type {Account} */ a) => (isShelved(a) ? "archived" : "active");

/** 兩個分類各有幾筆（搜尋中就是各有幾筆符合）：搜尋只看得到目前分類，別的分類有沒有命中從數字看得出來 */
function viewCounts() {
  // 群組篩選切分類時會保留，所以筆數也只算那個群組的：按鈕寫幾筆，點進去就看到幾筆
  const n = { active: 0, archived: 0 };
  for (const a of S.accounts.values()) if (matches(a) && (S.group == null || a.group_id === S.group)) n[VIEW_OF(a)]++;
  return n;
}

/** 分類按鈕上的筆數（跟群組一樣帶數字） */
function renderViewCounts() {
  const n = viewCounts();
  for (const b of /** @type {NodeListOf<HTMLElement>} */ (document.querySelectorAll(".views button"))) {
    const view = /** @type {keyof typeof n} */ (b.dataset.view ?? "active");
    let count = b.querySelector(".count");
    if (!count) b.append(count = h("span", { class: "count" }));
    const text = String(n[view]);
    if (count.textContent !== text) count.textContent = text;
  }
}

function setGroupFilter(/** @type {number|null} */ id) {
  S.group = id;
  try { if (id == null) localStorage.removeItem("group"); else localStorage.setItem("group", String(id)); } catch {}
}

/** 群組篩選：只有一個群組時不顯示；數字是目前檢視裡的筆數 */
function renderGroups() {
  const box = $("#groups");
  // 這個分類一筆都沒有（不是搜尋篩掉的）：一排「全部 0、預設 0…」沒有意義，不畫
  const inThisView = [...S.accounts.values()].some(inView);
  // 有記住的群組篩選時照畫：不然篩選清不掉（空狀態只會說「『備用』裡沒有帳號」）
  box.hidden = S.groups.length < 2 || (!inThisView && S.group == null);
  if (box.hidden) { delete box.dataset.sig; return void box.replaceChildren(); }
  const counts = new Map();
  let all = 0;
  // 數字跟著搜尋（原本搜到 0 筆，群組還寫 16／9／4／3）；只算目前分類
  for (const a of S.accounts.values()) {
    if (!inView(a) || !matches(a)) continue;
    all++;
    counts.set(a.group_id, (counts.get(a.group_id) ?? 0) + 1);
  }
  // 每次重畫清單都會經過這裡；內容沒變就不重建按鈕，免得點擊或焦點落在被換掉的元素上
  const sig = JSON.stringify([S.group, all, S.groups.map((g) => [g.id, g.name, counts.get(g.id) ?? 0])]);
  if (box.dataset.sig === sig) return;
  box.dataset.sig = sig;
  const focused = document.activeElement instanceof HTMLElement && box.contains(document.activeElement) ? document.activeElement.dataset.group : null;
  const chip = (/** @type {number|null} */ id, label, n) => h("button", { "aria-pressed": String(S.group === id), dataset: { group: String(id) },
    onclick: () => { setGroupFilter(id); renderList(); } }, label, h("span", { class: "count" }, String(n)));
  box.replaceChildren(chip(null, "全部", all), ...S.groups.map((g) => chip(g.id, g.name, counts.get(g.id) ?? 0)));
  if (focused) /** @type {HTMLElement|null} */ (box.querySelector(`[data-group="${focused}"]`))?.focus();
}

/** 滑鼠鍵或手指按著（pointerdown 到 pointerup）。清單重畫會沿用按著的按鈕，但就地編輯框收起時版面會往上移：
 * 按下另一列的按鈕造成編輯框失焦、這時馬上收起的話，放開時按鈕已經不在游標底下，這次點擊就沒了（CDX9-4）。
 * 所以收起編輯框要等放開、這次點擊處理完（whenReleased） */
let pointerHeld = false;
/** @type {(() => void)[]} 等這次按壓結束（click 派送完）才跑的事 */
let afterPress = [];
addEventListener("pointerdown", () => { pointerHeld = true; }, true);
// blur 只算整個視窗失焦（按著時切走、放開的事件沒送到）；capture 也會收到元素自己的 blur，那些不算
for (const t of ["pointerup", "pointercancel", "blur"]) addEventListener(t, (e) => {
  if (t === "blur" && e.target !== window) return;
  pointerHeld = false;
  const fns = afterPress;
  afterPress = [];
  // click 跟 pointerup 是同一次輸入派送的：晚一拍，等 click 跑完
  if (fns.length) setTimeout(() => { for (const f of fns) f(); }, 0);
}, true);

/** 沒有按著就馬上跑；按著就等放開、這次點擊處理完才跑 */
function whenReleased(/** @type {() => void} */ fn) {
  if (pointerHeld) afterPress.push(fn);
  else fn();
}

// ---- 清單就地更新 ----
// 列只在它的輸入（這筆帳號、影響它的狀態欄位、編輯狀態、版面）變了才重建，而且重建也是把新建的那份「套」到畫面上原本的節點
// （morph）：同一個位置的元素沿用、只改屬性與文字。所以有焦點的文字框、按著的按鈕、捲到一半的選單都還是原本的節點，
// 不用在重畫前記住焦點、游標、捲動位置再放回去，也不會因為節點被換掉而丟掉 focusout 或點擊。

/** @type {WeakMap<Element, string>} 每一列上次畫的輸入（見 rowInputs）：一樣就整列沿用，不重建 */
const rowDrawn = new WeakMap();

/** 一列畫出來的樣子取決於的所有東西。相對時間（「N 分鐘前」）不算：它由 tickAgo 直接改那幾個文字 */
function rowInputs(/** @type {Account} */ a) {
  const menuOpen = S.openMenu === a.id;
  return JSON.stringify([
    a, S.layout, S.connected, currentId() === a.id, editKey(a.id), expandedCustomFields.has(a.id), S.fields,
    primaryAction(a), defaultSite(), S.group == null ? groupName(a.group_id) : null,
    // 聊天限制、停權、衰退倒數的標記看現在幾點：時間到了，資料沒變也要重畫
    chatLimit(a.status), banText(a.status), decayText(a.rank_solo), decayText(a.rank_flex),
    // 「更多」選單打開時，選單裡的項目看得到群組數與客戶端、LoL、遊戲設定的狀態
    menuOpen ? [S.groups.length, S.status] : null,
  ]);
}

/** 元素在兄弟之間的身分：有 data-key（按鈕等控制項）、data-id（列）或 data-field（自訂欄位）就用它 */
function nodeKey(/** @type {Node} */ n) {
  if (!(n instanceof Element)) return null;
  const d = /** @type {HTMLElement} */ (n).dataset;
  return d?.key ?? d?.id ?? d?.field ?? null;
}

/** 兩個節點算不算同一個東西：沒有 key 的看標籤與 class（例如備註區不會被當成剛出現的錯誤訊息拿去改） */
function sameNode(/** @type {Node} */ a, /** @type {Node} */ b) {
  if (a.nodeName !== b.nodeName) return false;
  if (!(a instanceof Element) || !(b instanceof Element)) return true;
  const key = nodeKey(a);
  return key === nodeKey(b) && (key != null || a.getAttribute("class") === b.getAttribute("class"));
}

/** @type {WeakMap<Element, object>} 就地編輯框屬於哪一次編輯（S.editing 裡的那個物件） */
const editorOwner = new WeakMap();

/** 畫好之後由程式暫時加上、自己會拿掉的 class（見 flash）；morph 不洗掉它們 */
const TRANSIENT_CLASSES = new Set(["copied"]);

/** 把畫面上的 live 改成跟剛建好、還沒放進畫面的 next 一樣，盡量沿用 live 的節點 */
function morph(/** @type {Node} */ live, /** @type {Node} */ next) {
  if (!(live instanceof Element) || !(next instanceof Element)) {
    if (live.nodeValue !== next.nodeValue) live.nodeValue = next.nodeValue;
    return;
  }
  for (const name of next.getAttributeNames()) {
    const v = next.getAttribute(name);
    if (live.getAttribute(name) === v) continue;
    // CSP 不允許 style 屬性（setAttribute），改走 CSSOM（同 h）
    if (name === "style") /** @type {HTMLElement} */ (live).style.cssText = /** @type {HTMLElement} */ (next).style.cssText;
    // 「已複製」這類畫好之後才加、自己會計時拿掉的 class：重畫時留著，不然列一更新回饋就提早消失
    else if (name === "class") live.setAttribute("class", [v, ...(live.getAttribute("class") ?? "").split(" ").filter((c) => TRANSIENT_CLASSES.has(c))].join(" "));
    else live.setAttribute(name, v ?? "");
  }
  // 新建的那份沒有 style 時不清掉畫面上的：那是畫好之後才設的位置與高度（positionMenu 給選單的 maxHeight、top、left）。
  // 清掉的話選單一瞬間不受高度限制，捲到一半的位置就歸零了。列裡用 h 設的 style（色帶、進度條）每次都有，照樣會更新
  for (const name of live.getAttributeNames()) if (name !== "style" && !next.hasAttribute(name)) live.removeAttribute(name);
  const want = handlers.get(next) ?? {};
  for (const type of Object.keys(handlers.get(live) ?? {})) if (!(type in want)) on(live, type, undefined);
  for (const [type, fn] of Object.entries(want)) on(live, type, fn);
  morphChildren(live, next);
}

function morphChildren(/** @type {Element} */ live, /** @type {Element} */ next) {
  const pool = [...live.childNodes];
  const keyed = new Map(pool.filter((n) => nodeKey(n) != null).map((n) => [nodeKey(n), n]));
  const used = new Set();
  const nodes = [...next.childNodes].map((n) => {
    const key = nodeKey(n);
    const old = key != null ? keyed.get(key) : pool.find((o) => !used.has(o) && nodeKey(o) == null && sameNode(o, n));
    if (!old || used.has(old) || !sameNode(old, n)) return n;
    // 就地編輯框自己有草稿與儲存狀態：同一次編輯就沿用畫面上那個、不往裡面比；換了一次編輯才換成新的
    if (editorOwner.has(/** @type {Element} */ (n))) {
      if (editorOwner.get(/** @type {Element} */ (old)) !== editorOwner.get(/** @type {Element} */ (n))) return n;
    } else {
      morph(old, n);
    }
    used.add(old);
    return old;
  });
  placeChildren(live, nodes);
}

/** 讓 parent 的子節點剛好是 nodes（依序）：多的拿掉，順序不對的才搬。有焦點的那個不搬（搬動會失焦），其他的排到它前後 */
function placeChildren(/** @type {Element} */ parent, /** @type {Node[]} */ nodes) {
  const wanted = new Set(nodes);
  for (const n of [...parent.childNodes]) if (!wanted.has(n)) n.remove();
  if (!nodes.length) return;
  const active = document.activeElement;
  let at = nodes.findIndex((n) => n.parentNode === parent && !!active && n.contains(active));
  if (at < 0) at = 0;
  const anchor = nodes[at];
  if (anchor.parentNode !== parent) parent.insertBefore(anchor, parent.firstChild);
  for (let i = at - 1, next = anchor; i >= 0; next = nodes[i--]) if (nodes[i].nextSibling !== next) parent.insertBefore(nodes[i], next);
  for (let i = at + 1, prev = anchor; i < nodes.length; prev = nodes[i++]) if (prev.nextSibling !== nodes[i]) parent.insertBefore(nodes[i], prev.nextSibling);
}

/** 畫面上本來就有、這次還留著的列換了先後順序（切帳完成移到最上面、按星號）時，記下搬動前的位置與名次；沒換順序就是 null。
 * 只算留下來的列：搜尋或篩選讓列消失、出現，留下來的列順序沒變，不算換位。
 * 位置含還在跑的滑動（上一次換位還沒滑完又換位）：那就是眼睛現在看到的位置，從這裡接著滑 */
function positionsIfReordered(/** @type {Element} */ list, /** @type {Element[]} */ rows) {
  const keep = new Set(rows);
  const was = [...list.children].filter((r) => keep.has(r));
  const now = rows.filter((r) => r.parentNode === list);
  if (was.length < 2 || was.every((r, i) => r === now[i])) return null;
  if (typeof list.getBoundingClientRect !== "function") return null;
  // 開著的選單是 position: fixed、照觸發鈕的位置擺：列在滑的時候量到的是半路上的位置，而且 transform 會讓選單改以那一列定位
  if (S.openMenu != null) return null;
  if (reduceMotion()) return null;
  return new Map(was.map((r, i) => [r, { rect: r.getBoundingClientRect(), index: i }]));
}

/** 換了位置的列從原本的地方滑到新位置（FLIP），不要瞬間換掉游標底下的那一列。
 * 名次變最多的那列浮在其他列上面（切完移到最上面、按星號的那筆；其他列通常只讓一格）；一樣多就讓往上移的那列浮著。
 * 看名次不看距離：卡片檢視裡讓一格的卡片可能折到下一排，量起來反而最遠。
 * 浮起來的層級寫在動畫自己的影格裡（列是 grid 的格子，z-index 不必 position），動畫結束就沒了；用 class 的話，滑到一半重畫會被 morph 洗掉 */
function slideFrom(/** @type {Element} */ list, /** @type {Map<Element, {rect: DOMRect, index: number}>} */ before) {
  const order = [...list.children].filter((r) => before.has(r));
  // 先停掉還在跑的滑動，量到的才是新位置本身
  for (const row of order) for (const a of row.getAnimations?.() ?? []) a.cancel();
  /** @type {[Element, number, number][]} */
  const moves = [];
  let lifted = null, most = 0;
  order.forEach((row, i) => {
    const was = before.get(row);
    if (!was) return;
    const now = row.getBoundingClientRect();
    const dx = was.rect.left - now.left, dy = was.rect.top - now.top;
    if (!dx && !dy) return;
    moves.push([row, dx, dy]);
    const score = Math.abs(was.index - i) + (was.index > i ? 0.5 : 0);
    if (score > most) { most = score; lifted = row; }
  });
  for (const [row, dx, dy] of moves) {
    const z = row === lifted ? { zIndex: 1 } : {};
    row.animate?.([{ transform: `translate(${dx}px, ${dy}px)`, ...z }, { transform: "none", ...z }], { duration: 240, easing: "cubic-bezier(.2, 0, 0, 1)" });
  }
}

function renderList() {
  renderGroups();
  renderViewCounts();
  const list = $("#list");
  const existing = new Map([...list.children].map((li) => [/** @type {HTMLElement} */ (li).dataset.id, li]));
  /** @type {Element[]} */
  const rows = [];
  /** @type {string[]} */
  const hiddenDrafts = [];
  for (const id of S.order) {
    const a = S.accounts.get(id);
    if (!a) continue;
    const old = existing.get(id);
    if (!visible(a)) {
      // 被搜尋、檢視、群組篩選或背景變更藏起來：列拿掉，但編輯框連同草稿收著，回到畫面時放回去（見 editorFor）
      const editor = old?.querySelector(".editor");
      if (editor && editorOwner.get(editor) === S.editing.get(id)) stashedEditors.set(id, editor);
      if (S.editing.has(id)) hiddenDrafts.push(a.nickname);
      continue;
    }
    const inputs = rowInputs(a);
    if (old && rowDrawn.get(old) === inputs) {
      rows.push(old);
      continue;
    }
    const fresh = S.layout === "cards" ? renderCard(a) : renderRow(a);
    const row = old ?? fresh;
    if (old) morph(old, fresh);
    rowDrawn.set(row, inputs);
    rows.push(row);
  }
  // 帳號刪掉了，編輯也一起結束
  for (const id of [...S.editing.keys()]) if (!S.accounts.has(id)) { S.editing.delete(id); stashedEditors.delete(id); }
  const note = $("#hidden-drafts");
  note.hidden = hiddenDrafts.length === 0;
  note.textContent = hiddenDrafts.length ? `「${hiddenDrafts.join("」、「")}」有還沒儲存的備註、目標或自訂欄位，目前被搜尋或篩選藏起來了；回到看得到它的檢視就能接著編輯。` : "";
  // 順序只在初次載入、換檢視、改搜尋或自己按星號、切帳完成時變（S.order），其他時候列不會在游標底下跳
  const before = positionsIfReordered(list, rows);
  placeChildren(list, rows);
  if (before) slideFrom(list, before);
  const menu = /** @type {HTMLElement|null} */ (list.querySelector(".menu-list"));
  if (menu) positionMenu(menu, /** @type {HTMLElement} */ (menu.previousElementSibling));
  fitCustomFields();
  const empty = rows.length === 0;
  // 尚未授權時上方的提示已經說了要怎麼辦，中間不再重複同一句
  $("#empty").hidden = !empty || !S.authorized;
  if (empty) {
    // 一筆帳號都沒有（第一次開啟）：說下一步是什麼，按鈕就放在這裡
    const firstRun = S.authorized && !S.query && S.view === "active" && S.accounts.size === 0;
    $("#empty-text").textContent = firstRun ? "還沒有帳號。先在 Riot Client 登入一個帳號再按「新增帳號」，或用「匯入」一次貼上多筆。"
      : S.query ? `找不到符合「${S.query}」的帳號${elsewhere()}` : S.group != null ? `「${groupName(S.group)}」裡沒有帳號。` : S.view === "active" ? "這個分類沒有帳號。" : "這裡沒有帳號。";
    $("#clear-search").hidden = !S.query;
    $("#empty-actions").hidden = !firstRun;
  }
}

/** 搜尋在目前的分類（或群組）沒有結果時，別處有幾筆符合：「。封存有 2 筆符合。」 */
function elsewhere() {
  const n = viewCounts();
  const names = { active: "使用中", archived: "封存" };
  const other = /** @type {(keyof typeof n)[]} */ (Object.keys(n)).filter((v) => v !== S.view && n[v]).map((v) => `${names[v]}有 ${n[v]} 筆`);
  // 選了群組又搜不到：這個分類的其他群組有沒有（viewCounts 只算選的那個群組，這裡另外數）
  const others = S.group == null ? 0 : [...S.accounts.values()].filter((a) => inView(a) && matches(a) && a.group_id !== S.group).length;
  const here = others ? [`這個分類的其他群組有 ${others} 筆`] : [];
  const all = [...here, ...other];
  return all.length ? `。${all.join("、")}符合` : "";
}

/** 更新清單裡的相對時間（「N 分鐘前更新」）：只改那幾個文字，不重畫列 */
function tickAgo() {
  for (const el of /** @type {NodeListOf<HTMLElement>} */ (document.querySelectorAll("#list [data-ago]"))) {
    const text = agoLabel(Number(el.dataset.ago));
    if (el.textContent !== text) el.textContent = text;
  }
}

const agoLabel = (/** @type {number} */ t) => `${ago(t)}更新`;

/** @type {WeakMap<object, number>} 每一次編輯（S.editing 裡的物件）的編號：取消後重開同一欄是另一次 */
const editIds = new WeakMap();
let editSeq = 0;

function editKey(/** @type {string} */ id) {
  const e = S.editing.get(id);
  if (!e) return "";
  if (!editIds.has(e)) editIds.set(e, ++editSeq);
  return `${e.kind}:${e.field ?? ""}:${editIds.get(e)}`;
}

/** 目前登入的是哪一筆。剛切完帳號（工作 Done）、狀態還沒重新讀到時，先當成切過去的那筆：
 * 不然該列會先閃一下「切換」才變成「開啟 LoL」 */
function currentId() {
  return S.doneJustNow ?? S.status?.current_account_id ?? null;
}

/** 列上的主按鈕：顯示哪個標籤由這裡依帳號與狀態挑；能不能切（switch_lock）用助手給的，按下去助手會再檢查一次 */
function primaryAction(/** @type {Account} */ a) {
  const st = S.status;
  const job = st?.job;
  if (isShelved(a)) return null;
  if (a.lock_reason != null) return { label: "帳號已鎖定", disabled: true, title: a.lock_reason || "先解除帳號鎖定再登入" };
  const running = !!job && !finished(job);
  // 列上只放短標籤（主按鈕是固定寬的槽位，放不下「啟動 Riot Client」）；階段細節在底部橫幅，也放在提示
  if (running && job.account_id === a.id) return { label: job.stage === "AwaitingUser" ? "等你登入" : "進行中…", disabled: true, title: STAGE_ZH[job.stage] };
  if (S.pending === a.id) return { label: "處理中…", disabled: true };
  const busy = running || S.pending != null;
  const current = currentId() === a.id;
  // 已經登入這筆、LoL 也開著：沒有事要做（助手也會擋）。但它保存的快速登入壞了（失效、解不開）時，
  // 按下去只保存目前客戶端裡的登入（不關客戶端、不再開 LoL），把快速登入修好
  if (current && st?.league_open) {
    const broken = a.session === "Expired" || !!st.damaged_logins?.includes(a.id);
    // 按下去請 LoL 把視窗叫到前景（LoL 自己顯示；Windows 不讓它搶前景時，工作列圖示會閃）。
    // 切帳進行中停用：客戶端可能正被關掉
    if (!broken) return busy ? { label: "LoL 已開啟", disabled: true, status: true } : { label: "LoL 已開啟", title: "叫出 LoL 視窗", run: showLeague, status: true };
    return busy ? { label: "更新快速登入", disabled: true } : { label: "更新快速登入", title: "保存目前在 Riot Client 登入的這個帳號，修好快速登入（不關客戶端、不重開 LoL）" };
  }
  // 別筆在切換時只停用、不改標籤：沒有登入狀態的列不該暫時顯示成「切換」
  const label = current ? "開啟 LoL"
    : !a.session ? "設定快速登入"
    : a.session === "Expired" ? "重新登入"
    : "切換";
  if (busy) return { label, disabled: true };
  // 排隊、選角、對局中：要關客戶端的都先停用，原因放在提示（開啟 LoL 不關客戶端，不擋）
  const lock = current ? null : st?.switch_lock;
  return lock ? { label, disabled: true, title: lock } : { label };
}

async function showLeague() {
  try { await api("POST", "/api/league/show"); } catch (e) { toast(e.message); }
}

async function startSwitch(/** @type {Account} */ a) {
  const st = S.status;
  // 目前登入的帳號沒連結到任何紀錄：切走之後它的登入狀態就沒了
  if (st?.client === "signed_in" && !st.current_account_id) {
    const ok = a.session
      ? await confirmDialog("切換帳號",
        "目前登入的帳號還沒連結到任何紀錄。切換後，要再登入那個帳號就得重新輸入密碼。\n\n想保留它的話，先用那筆紀錄的「更多 → 連結目前登入」。", "仍要切換")
      : await confirmDialog("設定快速登入",
        "目前登入的帳號還沒連結到任何紀錄。繼續的話會關閉 Riot Client 並開啟登入畫面，之後要再登入那個帳號就得重新輸入密碼。\n\n如果目前登入的就是這筆帳號，請改用「更多 → 連結目前登入」。", "繼續");
    if (!ok) return;
  }
  // 目前登入的帳號有紀錄，但它保存的快速登入已失效或解不開：切走之後一樣要重打密碼（規格 v1.4）。
  // 切去別筆時才問；對這筆本身按「重新登入／更新快速登入」是在修它，不用問
  const cur = st?.client === "signed_in" ? currentId() : null;
  const curAcc = cur ? S.accounts.get(cur) : null;
  if (curAcc && cur !== a.id && (curAcc.session === "Expired" || st?.damaged_logins?.includes(cur))) {
    const ok = await confirmDialog("切換帳號",
      `目前登入的「${curAcc.nickname}」保存的快速登入已經失效。切換後，要再登入它就得重新輸入密碼。\n\n想保留的話，先在「${curAcc.nickname}」按「更新快速登入」（LoL 開著時）或「重新登入」修好。`, "仍要切換");
    if (!ok) return;
  }
  // 使用者關了遊戲、對局還沒結束：警告後才切（助手會再確認遊戲本體沒有又開起來）。已經登入這筆只是開 LoL，不用問
  const confirmUnfinished = currentId() !== a.id && !!st?.unfinished_game;
  if (confirmUnfinished) {
    const ok = await formDialog("對局還沒結束", [h("p", {}, "對局還沒結束，切走可能被算掛網或離開對局，確定要切換？")], async () => {}, "仍要切換", [], true);
    if (!ok) return;
  }
  S.pending = a.id;
  renderList();
  try {
    const job = await api("POST", "/api/switch", confirmUnfinished ? { account_id: a.id, confirm_unfinished_game: true } : { account_id: a.id });
    // 別的分頁先起了一個切帳：助手回傳那個工作，這次的不會做
    if (job.account_id !== a.id) toast(`正在切換「${job.account_name}」，完成或取消後再試`);
    // 工作在背景跑：回應抵達前，SSE 可能已推來同一個工作較新的階段，不能拿回應蓋回去
    if (S.status) S.status.job = newerJob(S.status.job, job);
    renderBanners();
  } catch (e) {
    toast(e.message);
  } finally {
    S.pending = null;
    renderList();
  }
}

/** @type {WeakMap<HTMLElement, number>} 正在顯示「已複製」的按鈕與收回的計時器 */
const flashing = new WeakMap();

/** 複製後閃 1.5 秒「已複製」：只切 class，不換內容。標籤與「已複製」疊在同一格（寬度取兩者較寬），圖示換成打勾，
 * 所以按鈕寬度不變，同一列的其他按鈕和整張表的欄位不會跟著動 */
function flash(/** @type {HTMLButtonElement} */ btn) {
  const prev = flashing.get(btn);
  if (prev) clearTimeout(prev);
  btn.classList.toggle("copied", true);
  flashing.set(btn, window.setTimeout(() => { btn.classList.toggle("copied", false); flashing.delete(btn); }, 1500));
}

/** 複製帳號／密碼的按鈕。`iconOnly`：帳號列上的按鈕只有圖示（名稱在 aria-label 與提示），複製後圖示換成打勾；橫幅裡的帶文字，複製後文字換成「已複製」 */
function copyButton(/** @type {Account} */ a, field, /** @type {string} */ label, /** @type {"copy"|"key"} */ ico, props = {}, iconOnly = false) {
  const done = icon("check");
  done.setAttribute("class", "ico ico-done");
  return h("button", { ...props, onclick: (/** @type {MouseEvent} */ ev) => copy(a, field, /** @type {HTMLButtonElement} */ (ev.currentTarget)) },
    icon(ico), done, iconOnly ? null : h("span", { class: "copy-label" }, h("span", {}, label), h("span", { class: "done" }, "已複製")));
}

async function copy(/** @type {Account} */ a, field, /** @type {HTMLButtonElement} */ btn) {
  try {
    await api("POST", `/api/accounts/${a.id}/copy`, { field });
    flash(btn);
  } catch (e) {
    toast(`複製失敗：${e.message}`);
  }
}

async function patch(/** @type {Account} */ a, body) {
  const updated = await api("PATCH", `/api/accounts/${a.id}`, body);
  putAccount(updated);
  return updated;
}

const num = (/** @type {number|null} */ n) => (n == null ? "?" : n.toLocaleString("zh-TW"));

const statusItems = (/** @type {AccountStatus} */ s) => [`Lv ${num(s.level)}`, `英雄 ${num(s.champions)}`, `造型 ${num(s.skins)}`, `藍粉 ${num(s.blue_essence)}`];

function statusSummary(/** @type {AccountStatus} */ s) {
  return statusItems(s).join(" · ");
}

/** 用「 · 」接起來的幾項，折行只發生在整項之間：每一項自己不斷行（「藍粉」不跟它的數字拆開、「前更／新」不從字中間斷），
 * 間隔的點用不換行空格（U+00A0，寫成 fromCharCode 才看得出來）黏在前一項後面，不會掉到下一行開頭。項目可以是文字或節點 */
const DOT = `${String.fromCharCode(0xa0)}· `;
function dotted(/** @type {(string|Node|(string|Node)[])[]} */ items) {
  return items.flatMap((item, i) => [i ? DOT : null, h("span", { class: "nb" }, item)]).filter((n) => n !== null);
}

/** 某一項處罰上次讀到的日期（月/日）。完全沒有各自時間的舊資料才用整份的讀取時間；
 * 有各自時間、只是這一項沒有的，不拿整份的時間補（那次沒讀到它，補了就是把舊的說成剛讀到） */
function penaltyReadDay(/** @type {AccountStatus} */ s, /** @type {"banned"|"chat_restricted"|"ranked_restricted"|"warnings"} */ key) {
  const own = s.read_at ? Object.values(s.read_at).some((v) => v != null) : false;
  const at = own ? s.read_at?.[key] : s.synced_at;
  return at ? monthDay(at) : "";
}

/** 「11/08」 */
function monthDay(/** @type {number} */ ms) {
  const d = new Date(ms);
  return `${d.getMonth() + 1}/${String(d.getDate()).padStart(2, "0")}`;
}

/**
 * 上次讀到的聊天限制現在還算不算，全頁面都問這裡。還沒到的到期時間優先；到期時間過了但還有場數，就是按場數算的；
 * 到期時間過了、也沒有場數：一定解除了，回 null（不用等下次登入重讀）。舊資料沒有細節時兩個都是 null
 * @returns {{until:number|null,games:number|null}|null}
 */
function chatLimit(/** @type {AccountStatus} */ s) {
  if (!s.chat_restricted) return null;
  const until = s.chat_until && s.chat_until > Date.now() ? s.chat_until : null;
  if (until || s.chat_games) return { until, games: s.chat_games ?? null };
  return s.chat_until ? null : { until: null, games: null };
}

/** 一句話：「到 …」「剩 N 場」「有」；解除了是「已到期」，沒有限制是「無」 */
function chatLimitText(/** @type {AccountStatus} */ s) {
  const c = chatLimit(s);
  if (!c) return s.chat_restricted ? "已到期" : "無";
  return c.until ? `到 ${exact(c.until)}` : c.games ? `剩 ${c.games} 場` : "有";
}

const PENALTY_ZH = { TEXT_CHAT_RESTRICTION: "文字聊天限制", REPUTATION_LIMIT: "榮譽等級上限", REPUTATION_DROP: "榮譽等級下降", REPUTATION_CLEAN_STREAK_BREAK: "榮譽連續紀錄中斷" };

/** 警告卡上的處罰，一項一句（帳號狀態視窗用）。沒見過的類型照 LoL 給的代號顯示 */
function penaltyLines(/** @type {AccountStatus} */ s) {
  return (s.penalties ?? []).map((p) => {
    const parts = [PENALTY_ZH[p.kind] ?? p.kind];
    if (p.level != null) parts[0] += p.prev_level != null ? ` ${p.prev_level} → ${p.level}` : ` ${p.level}`;
    if (p.permanent) parts.push("永久");
    else if (p.until) parts.push(p.until > Date.now() ? `到 ${exact(p.until)}` : `${monthDay(p.until)} 已到期`);
    if (p.games) parts.push(`要打 ${p.games} 場符合資格的對局才解除`);
    return parts.join("，");
  });
}

/** 上次讀到的停權與限制（列上的警示標記）。寫成過去式「11/08 讀到排位限制」：是那次登入時讀到的，不推測現在還在不在 */
function penaltyFlags(/** @type {AccountStatus} */ s) {
  const f = [];
  const read = (/** @type {"banned"|"chat_restricted"|"ranked_restricted"} */ key, /** @type {string} */ what) =>
    f.push(`${penaltyReadDay(s, key)} 讀到${what}`.trim());
  // 停權跟聊天限制一樣：知道到何時就直接寫，期限過了就不標
  const ban = banText(s);
  if (ban) f.push(ban);
  else if (ban === null) read("banned", "停權");
  if (s.ranked_restricted) read("ranked_restricted", "排位限制");
  // 有到期時間就直接寫到哪天（過了就不標）；按場數算的寫剩幾場
  const chat = chatLimit(s);
  if (chat?.until) f.push(`聊天限制到 ${monthDay(chat.until)}`);
  else if (chat) read("chat_restricted", chat.games ? `聊天限制（剩 ${chat.games} 場）` : "聊天限制");
  return f;
}

/** 手動同步目前登入的帳號（牌位與帳號狀態），回傳給按鈕閃一下的文字 */
async function syncNow() {
  const o = await api("POST", "/api/sync");
  if (o.solo_ok && o.flex_ok && o.status_ok) return "已更新";
  const why = [!(o.solo_ok && o.flex_ok) ? `牌位：${o.message || "讀取失敗"}` : "", !o.status_ok ? `帳號狀態：${o.status_message || "讀取失敗"}` : ""];
  return `部分沒有更新（${why.filter(Boolean).join("；")}）`;
}

/** 內嵌圖示（助手離線也能顯示，不靠字型或 CDN） */
const ICONS = {
  list: '<path d="M9 6h12M9 12h12M9 18h12M3 6h.01M3 12h.01M3 18h.01"/>',
  grid: '<rect x="3" y="3" width="7" height="7" rx="1"/><rect x="14" y="3" width="7" height="7" rx="1"/><rect x="3" y="14" width="7" height="7" rx="1"/><rect x="14" y="14" width="7" height="7" rx="1"/>',
  eye: '<path d="M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12Z"/><circle cx="12" cy="12" r="3"/>',
  eyeOff: '<path d="m3 3 18 18M10.6 5.1 12 5c6.5 0 10 7 10 7a20 20 0 0 1-3 3.9M6.2 6.2A20 20 0 0 0 2 12s3.5 7 10 7a12 12 0 0 0 5.8-1.8M10 10a3 3 0 0 0 4 4"/>',
  copy: '<rect x="8" y="8" width="12" height="12" rx="2"/><path d="M16 8V6a2 2 0 0 0-2-2H6a2 2 0 0 0-2 2v8a2 2 0 0 0 2 2h2"/>',
  key: '<circle cx="8" cy="15" r="4"/><path d="M10.8 12.2 19 4M16 7l2 2M14 9l2 2"/>',
  link: '<path d="M14 4h6v6M20 4l-9 9M18 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5"/>',
  refresh: '<path d="M20 11a8 8 0 1 0-2.3 5.7M20 4v7h-7"/>',
  more: '<circle cx="5" cy="12" r="1.5"/><circle cx="12" cy="12" r="1.5"/><circle cx="19" cy="12" r="1.5"/>',
  lock: '<rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/>',
  unlock: '<rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 7.5-2"/>',
  plus: '<path d="M12 5v14M5 12h14"/>',
  star: '<path d="m12 3 2.8 5.7 6.2.9-4.5 4.4 1.1 6.2L12 17.3 6.4 20.2l1.1-6.2L3 9.6l6.2-.9Z"/>',
  up: '<path d="M12 19V5M6 11l6-6 6 6"/>',
  down: '<path d="M12 5v14M18 13l-6 6-6-6"/>',
  check: '<path d="M20 6 9 17l-5-5"/>',
};

function icon(/** @type {keyof typeof ICONS} */ name) {
  const s = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  s.setAttribute("viewBox", "0 0 24 24");
  s.setAttribute("aria-hidden", "true");
  s.setAttribute("class", "ico");
  s.innerHTML = ICONS[name];
  return s;
}

/** 進度條：left 是助手算的約略還差多少 LP（goal_left，算不出來是 null），frac 以一個牌位（400 LP）當一整條 */
function goalProgress(/** @type {number|null|undefined} */ left, /** @type {Goal|null} */ goal, /** @type {boolean|null} */ met) {
  if (!goal) return null;
  if (met) return { left: 0, frac: 1 };
  if (left == null) return null;
  return { left, frac: Math.max(0.04, Math.min(1, 1 - left / 400)) };
}

/** 牌位小徽章；文字就在旁邊，所以對報讀器隱藏 */
function crest(/** @type {Rank} */ r, /** @type {"sm"|"lg"|"xl"} */ size) {
  const tier = r.state === "Ranked" && TIERS.includes(r.tier ?? "") ? (r.tier ?? "").toLowerCase() : "unranked";
  return h("img", { class: `crest ${size}${r.state === "NotFetched" ? " unknown" : ""}`, src: `/crests/${tier}.svg`, alt: "", "aria-hidden": "true" });
}

/** 行為警告卡：直接寫出是什麼警告，例如「不當言論警告 ×2」；停權、限制另外用紅色標 */
function warningChip(/** @type {string[]} */ kinds) {
  const counts = new Map();
  for (const k of kinds) counts.set(WARNING_ZH[k] ?? "行為", (counts.get(WARNING_ZH[k] ?? "行為") ?? 0) + 1);
  const label = [...counts].map(([name, n]) => `${name}警告${n > 1 ? ` ×${n}` : ""}`).join("、");
  return h("span", { class: "chip", title: "Riot 發給這個帳號的行為警告卡。停權、排位或聊天限制會另外用紅色標出來。" }, label);
}

function rowChips(/** @type {Account} */ a, /** @type {boolean} */ isCurrent) {
  const chips = [];
  if (a.lock_reason != null) chips.push(h("button", { type: "button", class: "chip warn account-lock-chip", title: "修改鎖定原因；解除鎖定在更多選單", onclick: () => accountLockDialog(a) }, icon("lock"), a.lock_reason || "暫時不開"));
  if (isCurrent) chips.push(h("span", { class: "chip cur" }, "目前登入"));
  if (S.group == null && a.group_id !== DEFAULT_GROUP) chips.push(h("span", { class: "chip group", title: `群組：${groupName(a.group_id)}` }, groupName(a.group_id)));
  if (a.session === "Expired") chips.push(h("span", { class: "chip warn" }, "登入失效"));
  for (const f of penaltyFlags(a.status)) chips.push(h("span", { class: "chip bad", title: "上次登入這個帳號時讀到的；限制可能已經解除，登入後會重新讀" }, f));
  for (const [name, r] of /** @type {[string, Rank][]} */ ([["單雙", a.rank_solo], ["彈性", a.rank_flex]])) {
    const decay = decayText(r);
    if (decay) chips.push(h("span", { class: `chip${decay.days ? decay.days <= 3 ? " warn" : "" : " bad"}`, title: `${readDay(r.decay_read_at ?? 0)} 從 LoL 讀到剩 ${r.decay_days} 天，之後每天減一。在別處打過排位的話，實際會比這裡多；登入後會重新讀` }, `${name}${decay.text}`));
  }
  // 警告卡不一定帶處罰（實測有只是提醒的卡），和停權、限制分開標
  if (a.status.warnings?.length) chips.push(warningChip(a.status.warnings));
  return chips;
}

function pinButton(/** @type {Account} */ a, key, off) {
  return h("button", { class: "pin", "aria-pressed": String(a.pinned), "aria-label": a.pinned ? "取消置頂" : "置頂", title: a.pinned ? "取消置頂" : "置頂", disabled: off, dataset: { key: key("pin") },
    onclick: () => togglePin(a) }, icon("star"));
}

/** 星號＋名稱同一組：名稱長到要折行時，星號留在第一行左邊、名稱在它右邊折（原本星號自己佔一行，名稱從第二行開始） */
function nameTitle(/** @type {Account} */ a, key, off) {
  // 封存的帳號不給置頂（沒有要常用它們）；已經置頂的照樣畫出來，才取消得掉
  const star = isShelved(a) && !a.pinned ? null : pinButton(a, key, off);
  return h("span", { class: "title" }, star, h("span", { class: "nick" }, a.nickname));
}

function statusLine(/** @type {Account} */ a, key) {
  if (!a.status.synced_at && !a.status.last_error) return null;
  return h("div", { class: "sub" },
    h("button", { class: `link status-summary${a.status.synced_at ? "" : " failed"}`, title: "帳號狀態", dataset: { key: key("status") }, onclick: () => statusDialog(a.id) },
      a.status.synced_at ? dotted(statusItems(a.status)) : "帳號狀態讀取失敗，點這裡看原因"));
}

/** 一個佇列的目標：正在編輯就給編輯器，否則顯示目標與進度（點了可改） */
function goalLine(/** @type {Account} */ a, /** @type {"solo"|"flex"} */ mode) {
  const field = `goal_${mode}`;
  const goal = mode === "solo" ? a.goal_solo : a.goal_flex;
  const edit = S.editing.get(a.id);
  const shown = goalShown(a, mode, field, goal);
  if (edit?.kind === "goal" && edit.field === field) return editingCell("div", "goal-edit", shown, editorFor(a.id, edit, () => goalEditor(a, field, goal)));
  return shown;
}

/** 沒在編輯時這個佇列的目標那一行：目標與進度、「設定目標」，或什麼都沒有 */
function goalShown(/** @type {Account} */ a, /** @type {"solo"|"flex"} */ mode, /** @type {string} */ field, /** @type {Goal|null} */ goal) {
  // 封存的帳號沒有目標就不畫（不邀請「設定目標」；設過的照樣顯示）
  if (isShelved(a) && !goal) return null;
  const met = mode === "solo" ? a.goal_solo_met : a.goal_flex_met;
  const p = goalProgress(mode === "solo" ? a.goal_solo_left : a.goal_flex_left, goal, met);
  const startEdit = () => startEditing(a, "goal", field);
  if (!goal) {
    return mode === "solo"
      ? h("button", { class: "link subtle", dataset: { key: `${a.id}:${field}`, quiet: "" }, disabled: !S.connected, onclick: startEdit }, "設定目標")
      : null;
  }
  return h("div", { class: "goal" },
    h("button", { class: "link subtle", dataset: { key: `${a.id}:${field}` }, disabled: !S.connected, title: "修改目標", onclick: startEdit },
      // 彈性的目標寫明「彈性」：兩個目標都有時，一格裡兩行「目標 …」兩條進度條分不出誰是誰
      met ? h("span", { class: "met" }, [icon("check"), `${mode === "flex" ? "彈性" : ""}已達標 ${goalText(goal)}`]) : `${mode === "flex" ? "彈性" : ""}目標 ${goalText(goal)}${p?.left ? ` · 還差約 ${p.left} LP` : ""}`),
    p ? h("div", { class: `pbar${met ? " done" : ""}`, role: "progressbar", "aria-valuemin": "0", "aria-valuemax": "100", "aria-valuenow": String(Math.round(p.frac * 100)), "aria-label": "目標進度" },
      h("i", { style: `width:${Math.round(p.frac * 100)}%` })) : null);
}

/** 彈性一行＋唯一的更新時間；目前登入的帳號旁邊放重新整理 */
function flexLine(/** @type {Account} */ a, /** @type {boolean} */ isCurrent) {
  const t = Math.max(a.rank_solo.synced_at ?? 0, a.rank_flex.synced_at ?? 0) || null;
  // 牌位一組、更新時間連同重新整理圖示一組（見 dotted）：圖示不會自己掉到下一行
  /** @type {(string|Node)[]} */
  const tail = [];
  if (t) tail.push(h("span", { title: exact(t), dataset: { ago: String(t) } }, agoLabel(t)));
  else if (!isCurrent && !isShelved(a)) tail.push("登入後更新");
  // 有沒有時間文字（更新時間或「登入後更新」）：沒有的話後面只會有重新整理圖示
  const timed = tail.length > 0;
  if (isCurrent) {
    if (timed) tail.push(" ");
    tail.push(h("button", { class: "icon-btn tiny", "aria-label": "更新牌位與狀態", title: "更新牌位與狀態，也更新其他帳號的牌位", disabled: !S.connected,
      dataset: { key: `${a.id}:refresh` },
      onclick: async (/** @type {MouseEvent} */ ev) => {
        const btn = /** @type {HTMLButtonElement} */ (ev.currentTarget);
        btn.disabled = true;
        try { toast(await syncNow()); } catch (e) { toast(e.message); } finally { btn.disabled = !S.connected; }
      } }, icon("refresh")));
  }
  // 兩個佇列都沒讀過：上面那行已經寫了「牌位尚未取得」，這裡只留「登入後更新」或重新整理圖示
  if (neverRanked(a)) return tail.length ? h("div", { class: "sub" }, dotted([tail])) : null;
  const flexRecord = recordSpan(a.rank_flex, a.rank_solo);
  const rank = ["彈性 ", crest(a.rank_flex, "sm"), rankText(a.rank_flex), ...(flexRecord ? [" ", flexRecord] : [])];
  // 後面只有重新整理圖示（目前登入、還沒讀過牌位）：跟牌位放同一組，不在中間多一個點
  return h("div", { class: "sub" }, dotted(!tail.length ? [rank] : timed ? [rank, tail] : [[...rank, " ", ...tail]]));
}

/** 牌位讀取失敗時顯示舊資料的提醒（單雙、彈性擇一顯示） */
function rankError(/** @type {Account} */ a) {
  const r = [a.rank_solo, a.rank_flex].find((x) => x.last_error && (!x.synced_at || x.last_error.at > x.synced_at));
  return r?.last_error ? h("div", { class: "err", title: exact(r.last_error.at) }, `牌位更新失敗，顯示舊資料：${r.last_error.message}`) : null;
}

/** 本季勝敗與勝率（「4勝 3負 57%」），沒打過或還沒讀到就不畫。跟牌位一起讀：哪天讀的放在提示裡，
 * 一週以前讀的直接寫在後面（換季後還沒登入的號，上一季的戰績才不會看起來像這一季的；手機頁與狀態對話框一律寫）。
 * `other` 是同一個帳號的另一個佇列：它比這個晚一天以上讀到時（沒登入時只更新得到其中一個，因為順便查其他帳號時兩個佇列不一定一起讀到），沒有勝敗也寫是哪天讀的，
 * 那一列唯一的更新時間才不會被當成兩個都是剛讀的 */
const RECORD_STALE_MS = 7 * 86_400_000;
function recordSpan(/** @type {Rank} */ r, /** @type {Rank} */ other) {
  const t = recordText(r);
  const behind = r.state === "Ranked" && !!r.synced_at && (other.synced_at ?? 0) - r.synced_at > 86_400_000;
  if (!t && !behind) return null;
  const day = r.synced_at ? readDay(r.synced_at) : "";
  const stale = behind || (!!r.synced_at && Date.now() - r.synced_at > RECORD_STALE_MS);
  return h("span", { class: "record", title: day ? `${day} 讀到` : undefined }, stale ? `${t}（${day} 讀到）` : t);
}

/** 兩個佇列都還沒讀過牌位（新加的、還沒登入過的帳號） */
const neverRanked = (/** @type {Account} */ a) => a.rank_solo.state === "NotFetched" && a.rank_flex.state === "NotFetched";

function rankBlock(/** @type {Account} */ a, /** @type {boolean} */ isCurrent) {
  // 沒有資料的不該比資料大聲：還沒讀過牌位時只寫一行小字，不放徽章、不重複「單雙／彈性 尚未取得」
  const solo = neverRanked(a)
    ? h("div", { class: "solo" }, h("span", { class: "value", dataset: { none: "" } }, "牌位尚未取得"))
    : h("div", { class: "solo" }, crest(a.rank_solo, "lg"), h("span", { class: "value", dataset: a.rank_solo.state === "Ranked" ? undefined : { none: "" } }, rankText(a.rank_solo)), h("span", { class: "label" }, "單雙"), recordSpan(a.rank_solo, a.rank_flex));
  // 還沒讀過牌位：「登入後更新」緊接在「牌位尚未取得」下面，平常不畫的「設定目標」排最後，中間才不會空一行
  const lines = neverRanked(a)
    ? [flexLine(a, isCurrent), goalLine(a, "solo"), goalLine(a, "flex")]
    : [goalLine(a, "solo"), flexLine(a, isCurrent), goalLine(a, "flex")];
  return h("div", { class: "rank" }, solo, ...lines, rankError(a));
}

/** 清單檢視：一列一帳號 */
function renderRow(/** @type {Account} */ a) {
  const isCurrent = currentId() === a.id;
  const off = !S.connected;
  const key = (/** @type {string} */ k) => `${a.id}:${k}`;
  const chips = rowChips(a, isCurrent);
  const who = h("div", { class: "who" },
    // 標記自成一組：名稱旁邊放得下就整組跟在後面，放不下整組換到下一行，不會東一個西一個夾在名稱的折行裡
    h("div", { class: "name" }, nameTitle(a, key, off), chips.length ? h("span", { class: "chips" }, ...chips) : null),
    h("div", { class: "sub" }, [a.riot_id, a.region].filter(Boolean).join(" · ") || "（未填 Riot ID）"),
    statusLine(a, key));
  // data-plain：沒有自訂內容也沒有備註。窄版（兩排）把整個第二排收掉，新增入口改在「更多」選單（見 isPlain）
  return h("li", { class: `row${isCurrent ? " current" : ""}`, dataset: { id: a.id, ...(isShelved(a) ? { shelved: "" } : {}), ...(isPlain(a) ? { plain: "" } : {}) } },
    who, rankBlock(a, isCurrent),
    // 跟備註一樣有一行小標題，兩格的內容才從同一條線開始；一個欄位都沒填時標題是安靜的（滑到那一列才出現）
    h("div", { class: "custom-cell" },
      h("div", { class: "cell-label", dataset: S.fields.some((f) => a.custom_fields?.[f.id]) ? undefined : { quiet: "" } }, "自訂欄位"),
      customFieldsCell(a, false)),
    notesSection(a),
    actionsCell(a, key, off));
}

/** 卡片檢視：牌位色帶當主視覺，帳號狀態四格 */
function renderCard(/** @type {Account} */ a) {
  const isCurrent = currentId() === a.id;
  const off = !S.connected;
  const key = (/** @type {string} */ k) => `${a.id}:${k}`;
  const r = a.rank_solo;
  const ranked = r.state === "Ranked";
  const s = a.status;
  const stat = (label, value) => h("button", { class: "kpi", title: "帳號狀態", "aria-label": `${label} ${value}，看帳號狀態`, dataset: { key: key(`kpi-${label}`) }, onclick: () => statusDialog(a.id) }, h("span", { class: "label" }, label), h("span", { class: "kv" }, value));
  return h("li", { class: `card${isCurrent ? " current" : ""}`, dataset: isShelved(a) ? { id: a.id, shelved: "" } : { id: a.id }, style: `--tier:${(ranked && TIER_COLOR[r.tier ?? ""]) || "var(--line)"}` },
    // 沒有牌位時色帶收成一條細線、小字（原本整排新帳號的主視覺都是 20px 的「尚未取得」）
    h("div", { class: "band", dataset: ranked ? undefined : { none: "" } },
      h("span", { class: "tier" }, ranked ? crest(r, "xl") : null, ranked ? `${TIER_ZH[r.tier ?? ""] ?? r.tier}${r.division ? ` ${r.division}` : ""}` : r.state === "NotFetched" ? "牌位尚未取得" : rankText(r)),
      ranked ? h("span", { class: "lp" }, `${r.lp ?? 0} LP`, recordSpan(r, a.rank_flex)) : null),
    h("div", { class: "body" },
      h("div", { class: "name" }, nameTitle(a, key, off)),
      h("div", { class: "sub" }, [a.riot_id, a.region].filter(Boolean).join(" · ") || "（未填 Riot ID）"),
      h("div", { class: "chips" }, ...rowChips(a, isCurrent)),
      goalLine(a, "solo"),
      s.synced_at ? h("div", { class: "kpis" }, stat("等級", num(s.level)), stat("英雄", num(s.champions)), stat("造型", num(s.skins)), stat("藍粉", num(s.blue_essence))) : statusLine(a, key),
      flexLine(a, isCurrent),
      goalLine(a, "flex"),
      rankError(a),
      customFieldsCell(a, true),
      notesSection(a)),
    h("div", { class: "foot" }, actionsCell(a, key, off)));
}

/** 備註那一格。沒有備註、也沒在編輯時整格（標籤＋「＋ 備註」）是邀請：標 data-quiet，平常不畫（屬性不是 class：這一格沒有 key，class 一變就被當成別的節點換掉） */
/**
 * 這一列沒有補充資料：現存的自訂欄位都沒填、沒有備註，也沒在展開或編輯它們。75rem 以下列改兩排時，這種列的第二排
 * 只有平常看不見的邀請（「＋ 欄位」「＋ 備註」），空著一整排（1100 寬 94→147px、768 寬到 224px），所以整排收掉，
 * 「新增備註」「填自訂欄位」改放「更多」選單（Astra 檢視 U40 截圖的建議，2026-11-18）
 */
function isPlain(/** @type {Account} */ a) {
  const kind = S.editing.get(a.id)?.kind;
  return !a.notes && !S.fields.some((f) => a.custom_fields?.[f.id]) && !expandedCustomFields.has(a.id) && kind !== "notes" && kind !== "custom";
}

function notesSection(/** @type {Account} */ a) {
  const quiet = !a.notes && S.editing.get(a.id)?.kind !== "notes";
  return h("div", { class: "notes-section", dataset: quiet ? { quiet: "" } : undefined }, h("div", { class: "cell-label" }, "備註"), notesCell(a));
}

function focusEditor(/** @type {string} */ id) {
  requestAnimationFrame(() => /** @type {HTMLElement|null} */ (document.querySelector(`li[data-id="${id}"] .editor select, li[data-id="${id}"] .editor textarea`))?.focus());
}

/** @type {Map<string, Element>} 編輯中、但目前不在畫面上的列的編輯框（含草稿）。清單沿用節點之後仍然需要：
 * 被搜尋、檢視、群組篩選藏起來的列整列拿掉了，換清單／卡片版面時列整個重建，編輯框要先收著、回到畫面時放回去（editorFor） */
const stashedEditors = new Map();

/** 這次編輯的編輯框：收著的那個（同一次編輯的）就拿回來用，草稿與儲存狀態都還在；不然新建 */
function editorFor(/** @type {string} */ id, /** @type {object} */ edit, /** @type {() => Element} */ build) {
  const kept = stashedEditors.get(id);
  stashedEditors.delete(id);
  if (kept && editorOwner.get(kept) === edit) return kept;
  const box = build();
  editorOwner.set(box, edit);
  return box;
}

/** @type {WeakMap<Element, () => boolean>} 就地編輯框 → 內容是不是跟開始編輯時（或上次重新載入時）不同 */
const editorDirty = new WeakMap();
/** 文字編輯框（備註、自訂欄位）的自動儲存：改編輯別的欄位時先照「點別處會自動儲存」存起來，存成了才換（G9-1）。
 * 回傳 true 代表已存好、這次編輯已經結束；別處改過要明確再按一次的、存不成的回傳 false（照舊問要不要放棄草稿）
 * @type {WeakMap<object, () => Promise<boolean>>} */
const editorAutosave = new WeakMap();

/** 這一列目前的就地編輯框（在畫面上的，或被搜尋藏起來收著的） */
function currentEditor(/** @type {string} */ id) {
  return document.querySelector(`li[data-id="${CSS.escape(id)}"] .editor`) ?? stashedEditors.get(id) ?? null;
}

/** 開始就地編輯備註或目標。一列同時只有一個編輯框：另一個編輯框裡有還沒儲存的草稿時先問，不默默丟掉 */
async function startEditing(/** @type {Account} */ a, /** @type {string} */ kind, /** @type {string|undefined} */ field = undefined) {
  const cur = S.editing.get(a.id);
  // 同一個欄位已經在編輯（例如從「更多」再按一次「設定彈性目標」）：沿用這次編輯，只移焦點。
  // 換成新的一次的話，畫面上留著的還是原本的編輯框，它的儲存回來時會以為自己已經過期，停在「儲存中…」、錯誤也不顯示
  if (cur && cur.kind === kind && cur.field === field) return focusEditor(a.id);
  if (cur) {
    const ed = currentEditor(a.id);
    // 文字框的草稿照「點別處會自動儲存」先存起來（G9-1：原本存了也跳「放棄草稿」，或在自動儲存之前就先問）
    const autosaved = ed && editorDirty.get(ed)?.() && (await editorAutosave.get(ed)?.());
    if (ed && !autosaved && editorDirty.get(ed)?.()) {
      const what = cur.kind === "notes" ? "備註"
        : cur.kind === "custom" ? `「${S.fields.find((f) => String(f.id) === cur.field)?.name ?? "自訂欄位"}」`
        : cur.field === "goal_flex" ? "彈性目標" : "目標";
      const ok = await confirmDialog("放棄草稿", `「${a.nickname}」的${what}還沒儲存。改編輯別的欄位，這段草稿就會丟掉。`, "放棄草稿");
      if (!ok) return focusEditor(a.id);
    }
  }
  S.editing.set(a.id, { kind, field });
  stashedEditors.delete(a.id);
  renderList();
  focusEditor(a.id);
}

function stopEditing(/** @type {string} */ id) {
  S.editing.delete(id);
  stashedEditors.delete(id);
  renderList();
}

function goalEditor(/** @type {Account} */ a, field, /** @type {Goal|null} */ goal) {
  const tier = h("select", { "aria-label": "目標牌位" }, h("option", { value: "" }, "無目標"), ...TIERS.map((t) => h("option", { value: t, selected: goal?.tier === t }, TIER_ZH[t])));
  const div = h("select", { "aria-label": "階級" }, h("option", { value: "" }, "不限階級"), ...DIVISIONS.map((d) => h("option", { value: d, selected: goal?.division === d }, d)));
  const lp = h("input", { type: "number", min: "0", max: "100", "aria-label": "LP（選填）", placeholder: "LP", value: goal?.lp ?? "" });
  const status = h("span", { class: "saved" });
  // 這個牌位用不到的欄位收起來，不是灰著佔位：選「無目標」只剩第一個選單，大師以上沒有階級。
  // LP 要先選階級才填得了（助手的規則）：那時只是停用，它就在階級旁邊，選了階級就能填
  const sync = () => {
    const t = /** @type {HTMLSelectElement} */ (tier).value;
    div.hidden = /** @type {HTMLSelectElement} */ (div).disabled = !t || APEX.includes(t);
    lp.hidden = !t;
    /** @type {HTMLInputElement} */ (lp).disabled = !t || (!APEX.includes(t) && !/** @type {HTMLSelectElement} */ (div).value);
  };
  tier.addEventListener("change", sync);
  div.addEventListener("change", sync);
  sync();
  // 開始編輯時看到的目標：送出時附上（expect），編輯途中別處改了就不默默蓋掉（跟「編輯資料」同一套）
  /** @type {Goal|null} */
  let base = goal;
  // 這次編輯（關掉再開、換到別的欄位就是另一次）：儲存回來時已經不是同一次，就不去動新的那個編輯框
  const session = S.editing.get(a.id);
  const current = () => {
    const t = /** @type {HTMLSelectElement} */ (tier).value;
    const d = /** @type {HTMLSelectElement} */ (div);
    const l = /** @type {HTMLInputElement} */ (lp);
    return t ? { tier: t, division: d.disabled || !d.value ? null : d.value, lp: l.disabled || l.value === "" ? null : Number(l.value) } : null;
  };
  const save = async () => {
    const value = current();
    status.className = "saved";
    status.textContent = "儲存中…";
    try {
      await patch(a, { [field]: value, expect: { [field]: base } });
      if (S.editing.get(a.id) !== session) return;
      // 等回應的期間又改了：存的是送出時的那份，新的改動留在編輯框裡，下次儲存以剛存的為準
      if (JSON.stringify(current()) !== JSON.stringify(value)) {
        base = value;
        status.textContent = "已儲存送出時的選擇；之後改的還沒儲存";
        return;
      }
      stopEditing(a.id);
      toast("目標已儲存");
    } catch (e) {
      if (S.editing.get(a.id) !== session) return;
      status.className = "error";
      if (!e.stale) { status.textContent = `沒有儲存：${e.message}`; return; }
      const fresh = await reloadAccount(a.id);
      if (!fresh) { status.textContent = "沒有儲存：這個帳號已經被刪除了"; return; }
      base = field === "goal_solo" ? fresh.goal_solo : fresh.goal_flex;
      status.textContent = `沒有儲存：別處已改成「${base ? goalText(base) : "無目標"}」。確定要改成這裡選的，就再按一次儲存`;
    }
  };
  const box = h("div", { class: "editor", dataset: { key: `${a.id}:editor` }, onkeydown: (/** @type {KeyboardEvent} */ e) => {
    // 焦點在按鈕上時交給按鈕自己（在「取消」上按 Enter 是取消，不是儲存）
    if (e.key === "Enter" && !(e.target instanceof HTMLButtonElement)) { e.preventDefault(); save(); }
    if (e.key === "Escape") { e.preventDefault(); stopEditing(a.id); }
  } },
    h("div", { class: "line" }, tier, div, lp),
    h("div", { class: "line" }, h("button", { class: "primary", onclick: save }, "儲存"), h("button", { onclick: () => stopEditing(a.id) }, "取消"), status));
  editorDirty.set(box, () => {
    const t = /** @type {HTMLSelectElement} */ (tier).value;
    const d = /** @type {HTMLSelectElement} */ (div).value;
    const l = /** @type {HTMLInputElement} */ (lp).value;
    return t !== (base?.tier ?? "") || (!!t && (d !== (base?.division ?? "") || l !== String(base?.lp ?? "")));
  });
  return box;
}

/**
 * 就地編輯一段文字（備註、自訂欄位）：失焦自動儲存、別處改過要明確再按一次、清單重畫時草稿留著。
 * @param {Account} a
 * @param {{kind:string, field?:string}} edit 這次編輯（S.editing 裡的那一個）
 * @param {{label:string, value:string, cls:string, hint:string, saved:string, enterSaves:boolean,
 *   body:(sent:string, base:string) => object, fresh:(acct:Account) => Promise<string|null>}} o
 *   body：送出的 PATCH 內容；fresh：重新載入後這段文字最新的值（null：欄位已經不在了）
 */
function inlineTextEditor(a, edit, o) {
  const ta = /** @type {HTMLTextAreaElement} */ (h("textarea", { "aria-label": o.label }));
  ta.value = o.value;
  const status = h("span", { class: "saved" });
  // 開始編輯時看到的值：送出時附上（expect）。草稿會保留很久（被搜尋藏起來也留著），
  // 這段期間別的分頁改了，不能被這份草稿默默蓋掉
  let base = o.value;
  // 同一時間只送一次：按「儲存」又失焦、或連按 Ctrl+Enter，第二次會帶著舊的 expect 變成假的衝突
  let saving = false;
  // 別處改過（stale）之後，要使用者明確再按一次儲存才蓋掉；失焦不算同意
  let needsExplicit = false;
  const save = async (explicit = true) => {
    if (saving) return;
    saving = true;
    if (explicit) needsExplicit = false;
    // 送出的是按下儲存當時的文字；等回應的期間繼續打的不能被當成已儲存
    const sent = ta.value;
    status.className = "saved";
    status.textContent = "儲存中…";
    try {
      await patch(a, o.body(sent, base));
      // 回應回來時已經不是同一次編輯（取消後又開了新的）：不去動新的那個編輯框
      if (S.editing.get(a.id) !== edit) return;
      if (ta.value !== sent) {
        base = sent;
        status.textContent = "已儲存按下儲存時的內容；之後打的還沒儲存";
        return;
      }
      S.editing.delete(a.id);
      // 存完收起：使用者正按著別的按鈕時，等放開再重畫，那次點擊才不會被吞掉（CDX9-4）
      whenReleased(renderList);
      toast(o.saved);
    } catch (e) {
      if (S.editing.get(a.id) !== edit) return;
      status.className = "error";
      if (!e.stale) { status.textContent = `沒有儲存（草稿保留）：${e.message}`; return; }
      const fresh = await reloadAccount(a.id);
      if (!fresh) { status.textContent = "沒有儲存：這個帳號已經被刪除了"; return; }
      const now = await o.fresh(fresh);
      if (now == null) { status.textContent = "沒有儲存：這個欄位已經被刪除了"; return; }
      base = now;
      needsExplicit = true;
      status.textContent = `沒有儲存（草稿保留）：別處已改成「${now || "（空白）"}」。確定要用這裡的草稿取代，就再按一次儲存`;
    } finally {
      saving = false;
    }
  };
  ta.addEventListener("keydown", (e) => {
    // 自訂欄位多半是一行：Enter 就存，Shift+Enter 換行；備註照舊 Ctrl+Enter
    if (e.key === "Enter" && (e.ctrlKey || (o.enterSaves && !e.shiftKey && !e.isComposing))) { e.preventDefault(); save(); }
    if (e.key === "Escape") { e.preventDefault(); stopEditing(a.id); }
  });
  // 按鈕用滑鼠按時不搶走焦點：不然按下的瞬間先失焦（觸發自動儲存或關閉），「取消」會變成先存再取消
  const keepFocus = (/** @type {MouseEvent} */ e) => e.preventDefault();
  const box = h("div", { class: `${o.cls} editor`, dataset: { key: `${a.id}:editor` }, onmousedown: keepEditorFocus }, ta,
    h("div", { class: "line" },
      h("button", { class: "primary", onmousedown: keepFocus, onclick: () => save() }, "儲存"),
      h("button", { onmousedown: keepFocus, onclick: () => stopEditing(a.id) }, "取消"),
      h("span", { class: "muted" }, o.hint), status));
  const dirty = () => /** @type {HTMLTextAreaElement} */ (ta).value !== base;
  editorDirty.set(box, dirty);
  editorAutosave.set(box, async () => {
    if (needsExplicit) return false;
    // 已經在送（例如失焦觸發的自動儲存）：等它送完再看結果
    while (saving) await new Promise((r) => setTimeout(r, 20));
    // 剛送完的那次回報別處改過：要使用者明確再按一次，不能自己再送一次蓋掉別處的修改
    if (needsExplicit) return false;
    if (S.editing.get(a.id) !== edit) return true;
    if (!dirty()) return true;
    await save(false);
    return S.editing.get(a.id) !== edit;
  });
  // 焦點離開編輯框（文字框與它的按鈕）：沒改就關掉，改了就儲存，成功才關（失敗時草稿與錯誤留在框裡）。
  // 只算使用者造成的離開（背景更新清單時編輯框是原地沿用的，不會被搬動而失焦，見 morph）：
  // - 晚一拍再看焦點在哪：還在框裡（例如切到別的視窗再回來，焦點沒變）、框不在畫面上（被搜尋或篩選收起來、換版面）、
  //   焦點跑進對話框（例如「放棄草稿」的確認）、已經在送，都不算離開。不用 relatedTarget 判斷：點頁面空白處離開時它也是 null，那種要照常儲存
  // - 按下別的按鈕造成的失焦（例如另一列的置頂）：這時滑鼠還沒放開。收起後版面往上移，按下的按鈕離開游標底下，
  //   這次點擊就沒了（CDX9-4）。所以判斷照舊在這一拍做，收起或儲存延到這次點擊處理完
  const left = () => S.editing.get(a.id) === edit && box.isConnected && !box.contains(document.activeElement) && !saving;
  box.addEventListener("focusout", () => {
    setTimeout(() => {
      if (!left() || /** @type {HTMLDialogElement} */ ($("#dlg")).open) return;
      whenReleased(() => {
        // 等的期間可能又回到框裡、被取消、或已經在送：重新看一次
        if (!left()) return;
        if (!dirty()) stopEditing(a.id);
        else if (!needsExplicit) save(false);
      });
    }, 0);
  });
  return box;
}

/** Enter 或空白鍵等於按一下（role="button" 的 div） */
const activateOnKey = (/** @type {KeyboardEvent} */ e) => {
  if (e.key === "Enter" || e.key === " ") { e.preventDefault(); /** @type {HTMLElement} */ (e.target).click(); }
};

/**
 * 就地編輯時留在原位的隱形複本：編輯框浮在它上面（樣式表的 .editing），它撐住這一格原本的高度，
 * 所以開始、取消、儲存編輯都不會讓這一列變高或變矮、把下面的列推走（原本點備註那一列從 141px 變 222px）。
 * 跟操作欄的空槽位一樣：看不到、讀不到、Tab 不會停、按不到，也沒有 data-key（清單就地更新時不會被當成真的那個控制項）
 */
function ghost(/** @type {Element|null} */ el) {
  if (!el) return null;
  el.classList.toggle("ghost", true);
  el.setAttribute("aria-hidden", "true");
  for (const n of [el, ...[...el.children].filter((c) => c.nodeType === 1)]) {
    for (const name of ["data-key", "role", "aria-label", "title"]) n.removeAttribute(name);
    if (n.hasAttribute("tabindex")) n.setAttribute("tabindex", "-1");
    if (n.tagName.toLowerCase() === "button") { n.setAttribute("tabindex", "-1"); n.setAttribute("disabled", ""); }
  }
  return el;
}

/** 編輯中的一格：隱形的原內容＋浮在上面的編輯框。原位沒有東西可留時（還沒有彈性目標）標 data-bare，只是一個不佔高度的錨點。
 * 用屬性不用 class：沒有 key 的節點靠 class 認身分（sameNode），編輯途中別處把目標從無設成有（或清掉），
 * class 一變整格連同編輯框就被換成新的，草稿與焦點都丟了 */
function editingCell(/** @type {string} */ tag, /** @type {string} */ cls, /** @type {Element|null} */ shown, /** @type {Element} */ editor) {
  return h(tag, { class: `${cls} editing`.trim(), dataset: shown ? undefined : { bare: "" } }, ghost(shown), editor);
}

/** 編輯框是浮起來的面板：按在面板的空白或提示文字上不搶走文字框的焦點（搶走就等於點別處：沒改的關掉、改了的存起來） */
const keepEditorFocus = (/** @type {MouseEvent} */ e) => {
  if (!(e.target instanceof Element && e.target.closest("textarea, select, input, button"))) e.preventDefault();
};

function notesCell(/** @type {Account} */ a) {
  const edit = S.editing.get(a.id);
  const shown = h("div", { class: `notes${a.notes ? "" : " empty"}`, tabindex: "0", role: "button", "aria-label": "編輯備註", dataset: { key: `${a.id}:notes` },
    onclick: () => { if (S.connected) startEditing(a, "notes"); },
    onkeydown: (/** @type {KeyboardEvent} */ e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); /** @type {HTMLElement} */ (e.target).click(); } } },
  a.notes || [icon("plus"), "備註"]);
  if (edit?.kind === "notes") {
    return editingCell("div", "notes-cell", shown, editorFor(a.id, edit, () => inlineTextEditor(a, edit, {
      label: "備註", value: a.notes, cls: "notes-editor", hint: "Ctrl+Enter 儲存，點別處會自動儲存", saved: "備註已儲存", enterSaves: false,
      body: (sent, base) => ({ notes: sent, expect: { notes: base } }),
      fresh: async (fresh) => fresh.notes,
    })));
  }
  return h("div", { class: "notes-cell" }, shown);
}

/** 設定裡選的戰績網站（沒選過或選的網站已經拿掉了，就用第一個：OP.GG） */
function defaultSite() {
  const sites = S.status?.match_history_sites ?? [];
  const chosen = S.status?.match_history_site;
  return sites.find((s) => s.id === chosen)?.id ?? sites[0]?.id ?? "opgg";
}

/** 這一筆的戰績連結：列上的圖示用設定的網站（它不支援這個區服時用清單裡第一個支援的），其他的放在「更多」 */
function matchLinks(/** @type {Account} */ a) {
  const links = (a.match_history ?? []).filter((l) => webUrl(l.url));
  const main = links.find((l) => l.site === defaultSite()) ?? links[0] ?? null;
  return { main, others: links.filter((l) => l !== main) };
}

const linkTitle = (/** @type {MatchLink} */ l) => (l.custom ? "開啟自訂戰績連結" : l.live ? `在 ${l.name} 看目前這一場` : `在 ${l.name} 看戰績`);

/**
 * 主要按鈕＋能用的複製鈕＋戰績網站圖示＋更多。槽位固定：主按鈕固定寬，沒有的按鈕留一個一樣寬的隱形空位，
 * 所以每一列的同一顆按鈕都在同一條垂直線上；操作欄的寬度也不會因為某一列的按鈕變了而改變，整張表的欄位就不會跟著挪
 * （卡片各自獨立，空位在卡片裡藏掉）
 */
function actionsCell(/** @type {Account} */ a, key, off) {
  const cell = h("div", { class: "actions" });
  /** 跟真按鈕同一種元素、同樣內容的隱形複本，只用來佔位：讀不到、按不到、Tab 不會停 */
  // 封存的列只有一兩顆按鈕：空槽位全部排到左邊、真的按鈕靠右收攏（原本「帳號」孤零零在中間，跟最右的「更多」隔兩個空位）。
  // 槽位照留，操作欄的寬度不變，切換分類時整張表的欄位不會跟著挪
  const shelved = isShelved(a);
  /** @type {Element[]} */
  const holes = [];
  /** @type {Element[]} */
  const real = [];
  const put = (/** @type {Element} */ el) => void (el.classList.contains("slot-empty") && shelved ? holes : real).push(el);
  const slot = (/** @type {Element} */ el) => {
    el.classList.toggle("slot-empty", true);
    for (const [k, v] of Object.entries({ "aria-hidden": "true", tabindex: "-1", disabled: "" })) el.setAttribute(k, v);
    el.removeAttribute("data-key");
    return el;
  };
  const p = primaryAction(a);
  // 用 aria-disabled 擋、不用 disabled：切換中按鈕會停用，原生的 disabled 會讓用鍵盤按下去的人失去焦點（掉到整頁最外層）；
  // 停用的原因（提示）用鍵盤也停得到
  const blocked = off || !!p?.disabled;
  put(p
    ? h("button", { class: p.status ? "primary status" : "primary", "aria-disabled": blocked ? "true" : undefined, title: p.title, dataset: { key: key("primary") },
      onclick: () => { if (!blocked) p.run ? p.run() : startSwitch(a); } }, p.label)
    : slot(h("span", { class: "primary" })));
  const login = copyButton(a, "login_name", "複製帳號", "copy", { class: "icon-btn", title: "複製帳號（登入帳號）", "aria-label": "複製帳號", disabled: off, dataset: { key: key("copy-login") } }, true);
  put(a.login_name ? login : slot(login));
  const pw = copyButton(a, "password", "複製密碼", "key", { class: "icon-btn", title: "複製密碼", "aria-label": "複製密碼", disabled: off, dataset: { key: key("copy-pw") } }, true);
  put(a.has_password ? pw : slot(pw));
  const { main } = matchLinks(a);
  put(main
    ? h("a", { class: "icon-btn", href: main.url, target: "_blank", rel: "noopener noreferrer", title: linkTitle(main), "aria-label": linkTitle(main), dataset: { key: key("history") } }, icon("link"))
    : slot(h("span", { class: "icon-btn" }, icon("link"))));
  cell.append(...holes, ...real, moreMenu(a, key, off));
  return cell;
}

function moreMenu(/** @type {Account} */ a, key, off) {
  const open = S.openMenu === a.id;
  const wrap = h("div", { class: "menu" });
  const btn = h("button", { "aria-label": "更多", title: "更多帳號操作", "aria-haspopup": "menu", "aria-expanded": String(open), dataset: { key: key("more") }, disabled: off,
    onclick: (ev) => {
      ev.stopPropagation();
      S.openMenu = open ? null : a.id;
      // 列還在滑（剛換過位）：選單照觸發鈕的位置擺，先讓滑動跑完，量到的才是停好的位置
      for (const anim of $("#list").getAnimations?.({ subtree: true }) ?? []) anim.finish();
      renderList();
      // renderList 是同步重畫，選單這時已經在畫面上
      if (!open) /** @type {HTMLElement|null} */ (document.querySelector(`li[data-id="${CSS.escape(a.id)}"] .menu-list button`))?.focus();
    } }, icon("more"), h("span", { class: "menu-label" }, "更多"));
  wrap.append(btn);
  if (!open) return wrap;
  const item = (label, fn, cls) => h("button", { role: "menuitem", tabindex: "-1", class: cls, dataset: { key: key(`menu:${label}`) }, onclick: (ev) => { ev.stopPropagation(); S.openMenu = null; renderList(); fn(); } }, label);
  const heading = (text) => h("div", { class: "menu-head", role: "presentation" }, text);
  const items = [heading("資料與分類")];
  items.push(item("帳號狀態", () => statusDialog(a.id)));
  items.push(item("編輯資料", () => editDialog(a)));
  if (S.groups.length > 1) items.push(item("移到群組…", () => moveDialog(a)));
  // 其他戰績網站（列上的圖示是設定裡選的那個）；連結直接開新分頁
  const { others } = matchLinks(a);
  if (others.length) {
    items.push(item("更多戰績網站…", () => historyDialog(a)));
  }
  items.push(item(a.goal_flex ? "修改彈性目標" : "設定彈性目標", () => startEditing(a, "goal", "goal_flex")));
  // 沒有補充資料的列在窄版不畫自訂內容與備註那一排，從這裡加（寬版列上也有，滑過去才出現）
  if (isPlain(a)) {
    items.push(item("新增備註", () => startEditing(a, "notes")));
    items.push(S.fields.length
      ? item("填自訂欄位", () => { expandedCustomFields.add(a.id); renderList(); })
      : item("新增自訂欄位…", () => addFieldDialog(a.id)));
  }
  // 助手一定會拒絕的項目先停用，原因放在提示（跟列上的主按鈕一樣）
  const refuse = (/** @type {HTMLElement} */ el, /** @type {string|null|undefined} */ why) => {
    if (why) { el.setAttribute("disabled", ""); el.title = why; }
    return el;
  };
  const job = S.status?.job;
  const running = !!job && !finished(job);
  const switching = running && job.account_id === a.id;
  items.push(h("hr"), heading("登入與安全"));
  const lockBusy = switching ? "這個帳號正在切換，完成或取消後再修改鎖定" : null;
  items.push(refuse(item(a.lock_reason != null ? "修改鎖定原因" : "鎖定帳號…", () => accountLockDialog(a)), lockBusy));
  if (a.lock_reason != null) items.push(refuse(item("解除帳號鎖定…", () => accountLockDialog(a, true)), lockBusy));
  items.push(item(a.has_password ? "更新已存密碼" : "儲存密碼", () => passwordDialog(a)));
  if (!isShelved(a) && S.status?.client === "signed_in") {
    // 排隊、選角、對局中先停用（跟切換一樣）
    const lock = a.lock_reason != null ? "這個帳號已鎖定，先解除帳號鎖定" : running ? "切帳進行中，完成後再連結" : S.status.switch_lock;
    items.push(refuse(item("連結目前登入", () => linkCurrent(a)), lock));
  }
  // 目前登入、LoL 客戶端開著的這筆：存或套用「我的遊戲設定」（客戶端登入時才下載這個帳號的設定，所以要等它開好）
  if (currentId() === a.id && S.status?.league_open) {
    items.push(h("hr"), heading("遊戲設定"));
    const capture = item("存成我的遊戲設定", () => captureGameSettings(a));
    capture.title = "把這個帳號遊戲內「選項」的畫面、音效、介面與快捷鍵存一份，之後可以套到其他帳號（說明在「設定與備份」）";
    items.push(capture);
    if (S.status.game_settings) items.push(item("跟我的遊戲設定比較…", () => settingsDiffDialog(a)));
    const lock = S.status.game_settings_lock;
    // 開了遊戲才發現沒套用時要馬上看得到怎麼辦，所以原因直接寫出來，不只放在提示
    if (lock && (S.status.game_settings || S.status.game_settings_backups?.[a.id])) {
      items.push(h("div", { class: "menu-note", role: "presentation" }, lock));
    }
    const writing = (label, fn) => {
      const el = item(label, fn);
      if (lock) { el.setAttribute("disabled", ""); el.title = lock; }
      items.push(el);
    };
    if (S.status.game_settings) writing("套用我的遊戲設定", () => applyGameSettings(a));
    // 套用前自動備份的這個帳號原本的設定
    if (S.status.game_settings_backups?.[a.id]) writing("還原上次套用前的設定…", () => restoreGameSettings(a));
  }
  // 使用中的只能封存；封存的可以復原為使用中，或永久刪除（只開放給封存的帳號）
  items.push(h("hr"), heading("封存與刪除"));
  if (a.lifecycle === "Active") items.push(refuse(item("封存", () => changeLifecycle(a, "Archived")), switching ? "這個帳號正在切換，完成或取消後再封存" : null));
  if (a.lifecycle === "Archived") {
    items.push(item(`復原為${LIFECYCLE_ZH.Active}`, () => changeLifecycle(a, "Active")));
    items.push(item("永久刪除…", () => deleteAccount(a), "danger"));
  }
  if (items[items.length - 1]?.tagName === "HR") items.pop();
  const list = h("div", { class: "menu-list", role: "menu", "aria-label": `${a.nickname}的帳號操作`, onkeydown: (/** @type {KeyboardEvent} */ e) => {
    menuKeys(e, list, (restoreFocus) => {
      S.openMenu = null;
      renderList();
      if (restoreFocus) /** @type {HTMLElement|null} */ (document.querySelector(`[data-key="${CSS.escape(key("more"))}"]`))?.focus();
    });
  } }, ...items);
  wrap.append(list);
  return wrap;
}

/** 「我的遊戲設定」從哪來的說法 */
function gameSettingsSource(/** @type {GameSettings} */ g) {
  return g.source ? `「${g.source}」` : g.source_account_id ? "已刪除的帳號" : "沒有連結的帳號";
}

async function captureGameSettings(/** @type {Account} */ a) {
  const old = S.status?.game_settings;
  if (old && old.source_account_id !== a.id) {
    const ok = await confirmDialog("存成我的遊戲設定",
      `目前存的是${ago(old.captured_at)}從${gameSettingsSource(old)}存的設定，要改成「${a.nickname}」現在的遊戲設定與快捷鍵嗎？`, "改存這個帳號的");
    if (!ok) return;
  }
  try {
    const r = await api("POST", "/api/game-settings/capture");
    if (S.status) S.status.game_settings = r;
    toast(r.voice === false ? `已存下「${a.nickname}」的遊戲設定與快捷鍵；這次讀不到隊伍語音設定，沒有存到` : `已存下「${a.nickname}」的遊戲設定、快捷鍵與隊伍語音`);
  } catch (e) { toast(e.message); }
}

async function applyGameSettings(/** @type {Account} */ a) {
  const g = S.status?.game_settings;
  if (!g) return;
  // 套回同一個帳號只是還原它自己的，不用問；寫進別的帳號會蓋掉它原本的設定。
  // 還沒設定快速登入（只靠名稱認出來）的帳號，助手不會先備份它原本的設定，之後沒得還原：先講清楚
  const noBackup = !a.session;
  if (g.source_account_id !== a.id || noBackup) {
    const ok = await confirmDialog("套用我的遊戲設定",
      `把${gameSettingsSource(g)}的遊戲設定與快捷鍵（${exact(g.captured_at)} 存的）套到「${a.nickname}」？\n\n會改掉「${a.nickname}」目前的設定（含開局鎖定視角、聊天這類），LoL 會馬上讀進去。` +
      (g.voice ? `隊伍語音的開關與按鍵說話的鍵也會一起換；「進語音時先靜音」不一樣的話，LoL 可能順便改掉麥克風目前的靜音，進語音前看一下。` : "") +
      (noBackup ? `\n\n「${a.nickname}」還沒設定快速登入，不會先備份它原本的設定，套用後沒有可以還原的備份。` : ""), "套用");
    if (!ok) return;
  }
  try {
    const r = await api("POST", "/api/game-settings/apply");
    if (r.backed_up && S.status) S.status.game_settings_backups = { ...S.status.game_settings_backups, [a.id]: Date.now() };
    const who = r.target ?? a.nickname;
    // refused：LoL 沒收下的項目數（它不收那個值），之後套用不再寫；unconfirmed：寫進去了，但等不到 LoL 寫回設定檔、不確定收下沒有
    const refused = r.refused ? `；有 ${r.refused} 項 LoL 不接受，維持「${who}」原本的值` : "";
    const unsure = r.unconfirmed ? `；另有 ${r.unconfirmed} 項寫進去了，但沒能確認 LoL 收下` : "";
    const voice = r.voice_error ? `；隊伍語音沒有套用（${r.voice_error}）` : "";
    const backup = r.backed_up ? "；原本的設定已備份，可在「更多」還原" : "";
    const back = r.reconnect ? "。可以重新連線了" : "";
    toast((r.changed === 0 && !r.unconfirmed ? `「${who}」的設定已經跟我的遊戲設定一樣${refused}${voice}`
      : `已套用 ${r.changed} 項到「${who}」${refused}${unsure}${voice}${backup}`) + back);
  } catch (e) { toast(e.message); }
}

/** 設定檔位置：預設自動找（執行中的 LoL、Riot 的安裝紀錄、C:\Riot Games），可以改成別處；清空回到自動 */
function gameSettingsLocation() {
  const box = h("div", { class: "field" }, h("span", { class: "muted" }, "讀取設定檔位置中…"));
  const render = (/** @type {{path:string|null,custom:boolean,detected:string|null,exists:boolean}} */ loc) => {
    const el = /** @type {HTMLInputElement} */ (h("input", { class: "grow", name: "settings_path", value: loc.custom ? loc.path ?? "" : "",
      placeholder: loc.detected ?? "例如 D:\\Games\\League of Legends", "aria-label": "LoL 設定檔位置", spellcheck: "false",
      onkeydown: (/** @type {KeyboardEvent} */ e) => { if (e.key === "Enter") { e.preventDefault(); save(el.value); } } }));
    const save = async (/** @type {string|null} */ path) => {
      try {
        render(await api("PUT", "/api/game-settings/location", { path }));
        toast(path?.trim() ? "已改用指定的設定檔位置" : "已改回自動找設定檔");
      } catch (e) { toast(e.message); el.focus(); }
    };
    // 句號由下面接句的地方加：這裡自己帶的話會變成「請指定位置。。」
    const now = loc.path
      ? `目前用${loc.custom ? "你指定的" : "自動找到的"}：${loc.path}${loc.exists ? "" : "（這裡還沒有設定檔，LoL 開過一次就會有）"}`
      : "自動找不到 LoL 的設定檔，請指定位置";
    box.replaceChildren(
      h("label", { for: "settings-path" }, "設定檔位置"),
      h("ul", { class: "backups" }, h("li", {}, Object.assign(el, { id: "settings-path" }),
        h("button", { type: "button", onclick: () => save(el.value) }, "儲存"),
        loc.custom ? h("button", { type: "button", onclick: () => save(null) }, "改回自動") : null)),
      h("span", { class: "hint" }, `${now}。設定檔放在別處時，填 LoL 安裝資料夾、Config 資料夾或 PersistedSettings.json 本身都可以；留空就自動找。`));
  };
  api("GET", "/api/game-settings/location").then(render, (e) => box.replaceChildren(h("span", { class: "error" }, e.message)));
  return box;
}

async function restoreGameSettings(/** @type {Account} */ a) {
  const at = S.status?.game_settings_backups?.[a.id];
  if (!at) return;
  const ok = await confirmDialog("還原上次套用前的設定",
    `把「${a.nickname}」的遊戲設定與快捷鍵還原成上次套用前（${exact(at)}）備份的那份？每次套用都會換成套用前的那份，不是最早的設定。`, "還原");
  if (!ok) return;
  try {
    const r = await api("POST", "/api/game-settings/restore");
    // refused：LoL 沒收下的項數；unconfirmed：寫進去了，但等不到 LoL 寫回設定檔、不確定收下沒有
    const refused = r.refused ? `；有 ${r.refused} 項 LoL 不接受` : "";
    const unsure = r.unconfirmed ? `；${r.unconfirmed} 項寫進去了，但沒能確認 LoL 收下` : "";
    const voice = r.voice_error ? `；隊伍語音沒有還原（${r.voice_error}）` : "";
    const back = r.reconnect ? "。可以重新連線了" : "";
    toast((r.changed === 0 && !r.unconfirmed && !r.refused && !voice ? `「${r.target}」已經是上次套用前的設定`
      : `已把「${r.target}」還原成上次套用前的設定${refused}${unsure}${voice}`) + back);
  } catch (e) { toast(e.message); }
}

/** 設定頁列上的「刪除」是一般樣式的按鈕，紅色留給確認那一步：所以這裡跟其他刪除一樣用危險確認框（原本是一般的確認框） */
async function clearGameSettings() {
  const back = $("#dlg-body").scrollTop;
  await backToSettings(formDialog("刪除我的遊戲設定", [h("p", {}, "刪除存著的遊戲設定與快捷鍵？各帳號目前的設定不受影響。")], async () => {
    await api("DELETE", "/api/game-settings");
    if (S.status) S.status.game_settings = null;
    toast("已刪除存著的遊戲設定");
  }, "刪除", [], true), back);
}

function historyDialog(/** @type {Account} */ a) {
  const links = (a.match_history ?? []).filter((l) => webUrl(l.url));
  formDialog(`戰績網站：${a.nickname}`, [h("div", { class: "history-links" }, ...links.map((l) =>
    h("a", { class: "icon-btn", href: l.url, target: "_blank", rel: "noopener noreferrer" }, icon("link"),
      l.custom ? "自訂戰績連結" : l.live ? `${l.name}（目前這一場）` : l.name)))], null);
}

// 捲動頁面或縮放時收起選單，避免固定定位與來源分離；選單自身捲動仍可操作。
function closeMenus() {
  if (S.openMenu) { S.openMenu = null; renderList(); }
}
addEventListener("resize", closeMenus);
addEventListener("scroll", (e) => {
  if (e.target instanceof Element && e.target.closest(".menu-list")) return;
  closeMenus();
}, true);

document.addEventListener("click", closeMenus);

// ---- 對話框 ----

/** 全頁只有一個 #dlg，每開一次加一：晚到的完成或失敗只處理自己那一次開的對話框，不關掉、不寫進之後開的別的對話框 */
let dlgOwner = 0;
/** 目前的對話框有請求在送（送出後關掉畫面不會讓請求停下來，所以這段期間不讓取消） */
let dlgBusy = false;
/** 在目前的對話框裡跑一個請求（「確定」與要送請求的額外按鈕共用）：成功就關掉它、回 true；
 * 失敗把訊息顯示在框內（框已不在就用 toast）、回 false。 */
let dlgRun = async (/** @type {() => Promise<unknown>} */ _fn) => false;
/** 危險確認框開啟後，多久之內的滑鼠／觸控確認不算數：Windows 預設的雙擊間隔是 500ms */
const DANGER_ARM_MS = 500;

/** 開一個表單對話框；onOk 丟出錯誤時顯示在框內、不關閉。
 * danger：確定鈕改成紅色，開啟時焦點放在「取消」，按 Enter 不會直接執行。 */
function formDialog(title, /** @type {(Node|null)[]} */ body, onOk, okLabel = "確定", extra = [], danger = false) {
  const dlg = /** @type {HTMLDialogElement} */ ($("#dlg"));
  const mine = ++dlgOwner;
  dlgBusy = false;
  $("#dlg-title").textContent = title;
  // 選填的欄位（例如只有一個群組時的群組選單）是 null；replaceChildren 會把 null 印成文字
  const content = $("#dlg-body");
  content.replaceChildren(...body.filter((n) => n !== null));
  // 全頁只有一個框、內容是換上去的：上一個框放了多寬（匯入）不帶過來
  dlg.classList.toggle("wide", false);
  const err = $("#dlg-error");
  err.hidden = true;
  const ok = /** @type {HTMLButtonElement} */ ($("#dlg-ok"));
  ok.textContent = okLabel;
  ok.hidden = !onOk;
  ok.className = danger ? "danger" : "primary";
  ok.disabled = false;
  // danger：開框後 DANGER_ARM_MS 內，滑鼠或觸控按到確認鈕不算數（UI9-1）。雙擊開框的按鈕時，第二下會落在剛換上的確認鈕上
  // （框換內容、重新置中後，確認鈕常跟剛按的按鈕重疊）。不能改成「等框內新的一次 pointerdown」：雙擊的第二下本身就是框內新的 pointerdown。
  // 也不用 disabled：停用的按鈕 Tab 跳不到。只看指標點擊（detail > 0）：鍵盤按 Enter／空白鍵、表單裡按 Enter 送出的 click 是 0，照常確認
  // 取消是 type=button：表單裡按 Enter 送出的是「確定」
  const cancel = /** @type {HTMLButtonElement} */ ($("#dlg-cancel"));
  cancel.textContent = onOk ? "取消" : "關閉";
  cancel.disabled = false;
  cancel.onclick = () => { if (!dlgBusy) dlg.close(); };
  const openedAt = performance.now();
  ok.onclick = (e) => {
    if (!danger || e.detail === 0 || e.timeStamp - openedAt >= DANGER_ARM_MS) return;
    e.preventDefault();
    // 被擋的那一下有 mousedown，焦點已經跑到紅色確認鈕上：放回「取消」，接著按 Enter 是取消，不是確認
    cancel.focus();
  };
  for (const b of $("#dlg-form").querySelectorAll(".extra")) b.remove();
  for (const b of extra) ok.before(b);
  dlgHasForm = !!onOk;
  dlgTyped = false;
  dlgEdited.clear();
  dlgOpenedAt = performance.now();
  wireDialogLightDismiss(dlg);
  return new Promise((resolve) => {
    const ours = () => dlgOwner === mine;
    const setBusy = (/** @type {boolean} */ on) => {
      dlgBusy = on;
      ok.disabled = on;
      cancel.disabled = on;
      for (const b of /** @type {NodeListOf<HTMLButtonElement>} */ ($("#dlg-form").querySelectorAll(".extra"))) {
        if (on) { b.dataset.wasDisabled = String(b.disabled); b.disabled = true; }
        else if (b.dataset.wasDisabled) { b.disabled = b.dataset.wasDisabled === "true"; delete b.dataset.wasDisabled; }
      }
    };
    dlgRun = async (fn) => {
      if (!ours() || dlgBusy) return false;
      setBusy(true);
      err.hidden = true;
      try {
        await fn();
        const still = ours() && dlg.open;
        if (still) dlg.close();
        resolve(true);
        return still;
      } catch (x) {
        if (ours() && dlg.open) {
          err.textContent = x.message;
          err.hidden = false;
        } else {
          toast(x.message);
          resolve(false);
        }
        return false;
      } finally {
        if (ours()) setBusy(false);
      }
    };
    const form = /** @type {HTMLFormElement} */ ($("#dlg-form"));
    form.onsubmit = (e) => {
      e.preventDefault();
      if (onOk) dlgRun(onOk);
    };
    // 送出中按 Esc：不關。瀏覽器連按 Esc 仍可能強制關掉，那就說清楚還在進行，完成或失敗時再用 toast 通知
    dlg.oncancel = (e) => {
      if (ours() && dlgBusy) {
        e.preventDefault();
        toast("還在處理，完成後會自動關閉");
      }
    };
    // close 事件是排進佇列、稍後才發的：前一個框關掉後馬上開了這個框（例如連結時連問兩次），
    // 前一個框遲到的 close 會跑到這裡。框還開著就不是這個框被關掉，不能當成取消
    dlg.onclose = () => {
      if (!ours() || dlg.open) return;
      if (dlgBusy) toast("對話框關掉了，但操作仍在進行，完成後會通知");
      else resolve(false);
    };
    // 從一個對話框換到另一個（例如設定裡按「還原…」）時它已經開著
    const swapped = dlg.open;
    if (!swapped) {
      dlg.showModal();
      liftToast();
    }
    // 上一個框捲到哪裡也不帶過來。要等框顯示出來才歸零：關著的時候設了沒有用，
    // 重新顯示時瀏覽器還會把上次的捲動位置放回來（實測：設定捲到底、關掉再開，還在底）
    content.scrollTop = 0;
    if (danger) cancel.focus();
    else {
      const auto = /** @type {HTMLElement|null} */ (content.querySelector("[autofocus]"));
      // 換內容時 showModal 不會再跑、autofocus 不生效：焦點還留在已經拿掉的按鈕上（落回頁面），自己放到新內容指定的欄位
      if (swapped) auto?.focus();
      // 沒有指定欄位的框（設定、編輯資料）：捲動區可捲時，Chrome 開框把焦點放在 #dlg-body 本身，不是第一個控制項
      if (!auto) focusFirstControl(dlg, content, cancel);
    }
  });
}

/** 目前的框有沒有要送出的表單（有「確定」）；設定、說明這類只有「關閉」的框沒有 */
let dlgHasForm = false;
/** 開框之後在框裡打過字或改過選項 */
let dlgTyped = false;
/** 這次點擊是不是從框外（遮罩）按下去的：在框裡按住、拖到外面放開（選字）不算 */
let dlgDownOutside = false;
/** 已經掛上「點外面關閉」的那個框（第一次開框時才掛：全頁只有一個 #dlg） */
let wiredDialog = /** @type {HTMLDialogElement|null} */ (null);
/** 這次開框（或換內容）的時間：雙擊開框的第二下會落在剛出現的遮罩上，不能當成點外面 */
let dlgOpenedAt = 0;
/** 沒有「確定」的框（設定）裡，使用者動過的文字欄位與動之前的值：那些欄位要另外按「儲存」或「新增」，
 * 還沒存就點外面會丟掉。存好後設定頁會重畫、換掉那個欄位，所以只看還在框裡、而且跟原值不同的 */
const dlgEdited = /** @type {Map<HTMLInputElement|HTMLTextAreaElement, string>} */ (new Map());

/** 打字用的欄位（不含勾選框、選單）：設定頁的選單一改就存，不算沒存的內容 */
function isTextEntry(/** @type {EventTarget|null} */ el) {
  const tag = String(/** @type {Element|null} */ (el)?.tagName ?? "").toUpperCase();
  if (tag === "TEXTAREA") return true;
  return tag === "INPUT" && !["checkbox", "radio", "button", "submit", "file", "range", "color"].includes(/** @type {HTMLInputElement} */ (el).type);
}

/** 框裡有沒有還沒送出、會被點外面丟掉的內容 */
function dialogHasUnsaved(/** @type {HTMLDialogElement} */ dlg) {
  if (dlgHasForm && dlgTyped) return true;
  for (const [el, before] of dlgEdited) if (dlg.contains(el) && el.value !== before) return true;
  return false;
}

/** 點在框外面（遮罩上）：showModal 的遮罩點擊會派給 dialog 本身，再用框的矩形分出是不是框的邊距 */
function outsideDialog(/** @type {MouseEvent} */ e) {
  const dlg = /** @type {HTMLElement} */ (e.currentTarget);
  if (e.target !== dlg) return false;
  const r = dlg.getBoundingClientRect();
  return e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom;
}

/** 點框外面關掉，跟按「取消／關閉」一樣（作者 2026-11-16：現代網頁的普遍做法）。
 * 例外：送出中不關（跟 Esc 一樣）；有還沒送出的內容時不關，只提示——誤點一下就丟掉打好的內容（例如新增帳號、設定頁打了一半的群組名）不划算；
 * 開框後 DANGER_ARM_MS 內的點擊不算（雙擊開框的第二下） */
function wireDialogLightDismiss(/** @type {HTMLDialogElement} */ dlg) {
  if (wiredDialog === dlg) return;
  wiredDialog = dlg;
  // 動之前的值在拿到焦點時記：input 事件來的時候值已經改了
  dlg.addEventListener("focusin", (e) => {
    const el = /** @type {HTMLInputElement} */ (e.target);
    if (isTextEntry(el) && !dlgEdited.has(el)) dlgEdited.set(el, el.value);
  });
  dlg.addEventListener("input", () => { dlgTyped = true; });
  dlg.addEventListener("pointerdown", (e) => { dlgDownOutside = outsideDialog(e); });
  dlg.addEventListener("click", (e) => {
    const down = dlgDownOutside;
    dlgDownOutside = false;
    if (!down || !outsideDialog(e)) return;
    if (e.timeStamp - dlgOpenedAt < DANGER_ARM_MS) return;
    if (dlgBusy) { toast("還在處理，完成後會自動關閉"); return; }
    if (dialogHasUnsaved(dlg)) { toast("有還沒送出的內容，要放棄請按「取消」或「關閉」"); return; }
    dlg.close();
  });
}

const FOCUSABLE = "input:not([disabled]), select:not([disabled]), textarea:not([disabled]), button:not([disabled]), a[href], summary";

/** 控制項看得到才算：藏起來的、關著的 <details> 裡的（summary 本身除外）、display:none 的都不能拿焦點 */
function isShown(/** @type {HTMLElement} */ el) {
  if (el.closest("[hidden]")) return false;
  for (let n = el.parentElement; n; n = n.parentElement) {
    if (n.nodeName === "DETAILS" && !(/** @type {HTMLDetailsElement} */ (n)).open && !(el.nodeName === "SUMMARY" && n === el.parentElement)) return false;
  }
  return typeof el.checkVisibility === "function" ? el.checkVisibility() : true;
}

/** 開框後焦點若落在捲動區本身（它看起來是空的）或不在框裡，移到內容裡第一個控制項；內容裡一個控制項都沒有就放「關閉／取消」。
 * 焦點已經在框裡某個控制項（瀏覽器自己選的、或 autofocus）就不動 */
function focusFirstControl(/** @type {HTMLElement} */ dlg, /** @type {HTMLElement} */ content, /** @type {HTMLElement} */ cancel) {
  const active = document.activeElement;
  if (active && active !== content && dlg.contains(active)) return;
  const first = /** @type {HTMLElement[]} */ ([...content.querySelectorAll(FOCUSABLE)])
    .find((el) => !(/** @type {HTMLInputElement} */ (el)).disabled && !el.hasAttribute("disabled") && isShown(el));
  (first ?? cancel).focus();
}

/** 對話框裡的時間寫到分。exact（到秒）別處還在用、不改它：這裡跟它同一種格式，只拿掉秒；
 * 別的函式用 exact 組好的句子（chatLimitText、penaltyLines）也用 noSeconds 處理 */
const noSeconds = (/** @type {string} */ text) => text.replace(/(\d{1,2}:\d{2}):\d{2}/g, "$1");
const toMinute = (/** @type {number} */ ms) => noSeconds(exact(ms));

/** 行為警告的寫法跟列上的標記（warningChip）同一套：同一類的合起來數，「不當言論警告 ×2」。
 * 原本這裡逐張列出（「不當言論、不當言論」），跟列上對不起來 */
function warningsText(/** @type {string[]} */ kinds) {
  const counts = new Map();
  for (const k of kinds) {
    const name = WARNING_ZH[k] ?? "行為";
    counts.set(name, (counts.get(name) ?? 0) + 1);
  }
  return [...counts].map(([name, n]) => `${name}警告${n > 1 ? ` ×${n}` : ""}`).join("、");
}

/** 停權那一列：有期限寫到分 */
function banRow(/** @type {AccountStatus} */ s) {
  if (!s.banned) return "沒有";
  if (s.ban_permanent) return "有，永久";
  if (!s.ban_until) return "有";
  return s.ban_until > Date.now() ? `有，到 ${toMinute(s.ban_until)}` : `${toMinute(s.ban_until)} 到期了`;
}

/** 帳號狀態：上次登入時從 LoL 讀到的資料。目前登入的帳號可以立即重讀。 */
function statusDialog(/** @type {string} */ id) {
  const a = S.accounts.get(id);
  if (!a) return;
  const s = a.status;
  const yes = (/** @type {boolean|null} */ b) => (b == null ? "?" : b ? "有" : "沒有");
  // 停權與限制各自上次讀到的日期：比整份的讀取時間舊（那次沒讀到這一項）才寫。同一天的不寫，不然每一列都接一個一樣的「（11/15 讀到）」
  const readOn = (/** @type {"banned"|"chat_restricted"|"ranked_restricted"|"warnings"} */ k) => {
    const d = penaltyReadDay(s, k);
    const own = s.read_at?.[k];
    const sameDay = !!s.synced_at && d === monthDay(s.synced_at) && (!own || dateOnly(own) === dateOnly(s.synced_at));
    return d && !sameDay ? `（${d} 讀到）` : "";
  };
  const chat = chatLimit(s);
  // 「處罰內容」已經寫了聊天限制到哪天、要打幾場時，這一列只寫有沒有：同一件事、同一個時間不說兩次
  const covered = (s.penalties ?? []).some((p) => p.kind === "TEXT_CHAT_RESTRICTION" && (p.permanent || p.until || p.games));
  const chatRow = !s.chat_restricted ? yes(s.chat_restricted)
    : !chat ? (covered ? "已到期" : `${toMinute(s.chat_until ?? 0)} 到期了`)
    : !covered && (chat.until || chat.games) ? `有，${noSeconds(chatLimitText(s))}`
    : "有";
  /** bad：壞消息（停權、限制還在）用警示色，跟列上的紅色標記一樣；title：這一列的說明，收在提示裡
   * @type {{k:string, v:string, bad?:boolean, title?:string}[]} */
  const rows = [
    { k: "等級", v: num(s.level) },
    { k: "英雄", v: num(s.champions) },
    { k: "造型", v: num(s.skins), title: "含戰利品裡的永久造型；不含預設造型、炫彩、碎片與經典模式造型" },
    { k: "藍粉", v: num(s.blue_essence) },
    { k: "RP", v: num(s.rp) },
    // 本季勝敗跟著牌位讀（不是帳號狀態那次），所以寫上牌位是哪天讀的：換季後還沒重新登入的號看得出是舊的。沒打過或還沒讀到就不列
    ...[["單雙本季", a.rank_solo], ["彈性本季", a.rank_flex]].flatMap(([k, r]) => {
      const rk = /** @type {Rank} */ (r);
      const v = recordText(rk);
      return v ? [{ k: /** @type {string} */ (k), v: rk.synced_at ? `${v}（${readDay(rk.synced_at)} 讀到）` : v }] : [];
    }),
    { k: "榮譽等級", v: num(s.honor_level) },
    { k: "停權", v: s.banned == null ? "?" : `${banRow(s)}${readOn("banned")}`, bad: banText(s) !== "" },
    { k: "排位限制", v: s.ranked_restricted == null ? "?" : `${yes(s.ranked_restricted)}${readOn("ranked_restricted")}`, bad: !!s.ranked_restricted },
    { k: "聊天限制", v: s.chat_restricted == null ? "?" : `${chatRow}${readOn("chat_restricted")}`, bad: !!chat },
    { k: "行為警告", v: s.warnings == null ? "?" : `${s.warnings.length ? warningsText(s.warnings) : "沒有"}${readOn("warnings")}` },
  ];
  const penalties = penaltyLines(s).map(noSeconds);
  if (penalties.length) rows.push({ k: "處罰內容", v: penalties.join("；") });
  const body = [
    h("dl", { class: "status-list" }, ...rows.flatMap((r) => [h("dt", { title: r.title }, r.k), h("dd", { title: r.title, class: r.bad ? "err" : null }, r.v)])),
    h("p", { class: "muted" }, s.synced_at
      ? `${toMinute(s.synced_at)} 讀取（${ago(s.synced_at)}）。資料是這個帳號上次登入時的狀態。`
      : "還沒讀過。切到這個帳號、LoL 開起來後會自動讀取。"),
  ];
  if (s.last_error && (!s.synced_at || s.last_error.at >= s.synced_at)) body.push(h("p", { class: "err" }, s.last_error.message));
  const extra = [];
  if (currentId() === a.id) {
    // 讀完重開一次對話框顯示新資料；這段期間使用者關掉、開了別的對話框，就不重開（不蓋掉別的）
    extra.push(h("button", { type: "button", class: "extra", disabled: !S.connected, onclick: async () => {
      if (await dlgRun(async () => { await syncNow(); await loadAccounts(false); })) statusDialog(id);
    } }, "立即更新"));
  }
  formDialog(`帳號狀態：${a.nickname}`, body, null, "確定", extra);
}

function confirmDialog(title, text, okLabel) {
  return formDialog(title, [h("p", { style: "white-space:pre-wrap" }, text)], async () => {}, okLabel);
}

function field(label, input, hint) {
  if (input.dataset?.labelFor) return h("div", { class: "field" }, h("label", { for: input.dataset.labelFor }, label), input, hint ? h("span", { class: "hint" }, hint) : null);
  return h("div", { class: "field" }, h("label", {}, label, input), hint ? h("span", { class: "hint" }, hint) : null);
}

const input = (name, value = "", props = {}) => h("input", { name, value: value ?? "", ...props });

/** 密碼框＋「顯示／隱藏」切換（一般網站的眼睛按鈕） */
function passwordInput(/** @type {string} */ name, props = {}) {
  // autocomplete=off＋各家密碼管理器的忽略標記：LoL 密碼只存在這裡，不要被瀏覽器提議儲存或產生
  const id = `password-${name}`;
  const el = /** @type {HTMLInputElement} */ (input(name, "", { type: "password", autocomplete: "off", spellcheck: "false", "data-lpignore": "true", "data-1p-ignore": "true", "data-bwignore": "true", ...props, id }));
  const toggle = h("button", { type: "button", class: "pw-toggle icon-btn", "aria-label": "顯示密碼", title: "顯示密碼", onclick: () => {
    const show = el.type === "password";
    el.type = show ? "text" : "password";
    toggle.replaceChildren(icon(show ? "eyeOff" : "eye"));
    toggle.setAttribute("aria-label", show ? "隱藏密碼" : "顯示密碼");
    toggle.title = show ? "隱藏密碼" : "顯示密碼";
  } }, icon("eye"));
  return h("span", { class: "pw-wrap", dataset: { labelFor: id } }, el, toggle);
}

/** 戰績連結會依 Riot ID 與區服自動產生（多個網站）。原本的「OP.GG 連結」欄位改叫「自訂戰績連結」（資料庫欄位照舊）：
 * 填了就取代自動產生的 OP.GG 連結（舊資料照常有效），清空就回到自動產生 */
const CUSTOM_LINK_HINT = "留空就依 Riot ID 與區服自動產生；填了就取代自動產生的 OP.GG 連結";

function opggField(/** @type {Account} */ a) {
  // 舊版存下的不完整連結：提醒要修正或清空。沒改它的話，只改別的欄位照樣能存（editDialog 只送改過的欄位），
  // 所以這時不用 type=url（瀏覽器會擋下沒改過的舊值）
  const broken = a.opgg_url && !webUrl(a.opgg_url) ? h("span", { class: "error" }, "目前存的連結不完整，請修正或清空。") : null;
  const el = checkUrlField(/** @type {HTMLInputElement} */ (input("opgg_url", a.opgg_url ?? "", { type: broken ? "text" : "url", placeholder: "https://…" })), a.opgg_url ?? "");
  return h("div", { class: "field" }, h("label", {}, "自訂戰績連結", el), h("span", { class: "hint" }, broken, CUSTOM_LINK_HINT));
}

/** 區服的建議清單（<datalist>）：常見的直接選，仍然可以打任何值，清單外的舊值照樣存得回去 */
const REGIONS = ["TW2", "KR", "JP1", "NA1", "EUW1", "EUN1", "OC1", "BR1", "LA1", "LA2", "TR1", "RU", "SG2", "PH2", "TH2", "VN2"];

function regionField(/** @type {string|null} */ value) {
  const box = field("區服", input("region", value, { list: "region-options", autocomplete: "off" }));
  box.append(h("datalist", { id: "region-options" }, ...REGIONS.map((r) => h("option", { value: r }))));
  return box;
}

/** 把焦點移到框裡的某個欄位（收在 <details> 裡的先展開）：錯誤指的是哪一欄，就讓人直接改 */
function focusField(/** @type {string} */ name) {
  const el = /** @type {HTMLElement|null} */ (document.querySelector(`#dlg-body [name="${name}"]`));
  const fold = el?.closest("details");
  if (fold) fold.open = true;
  el?.focus();
}

/** 群組下拉選單；只有一個群組時回傳 null（不必選） */
function groupSelect(/** @type {number} */ selected) {
  if (S.groups.length < 2) return null;
  return field("群組", h("select", { name: "group_id" }, ...S.groups.map((g) => h("option", { value: g.id, selected: g.id === selected }, g.name))));
}

const groupVal = () => {
  const el = /** @type {HTMLSelectElement|null} */ (document.querySelector('#dlg-body [name="group_id"]'));
  return el ? Number(el.value) : undefined;
};

function isoDate(/** @type {number|null} */ ms) {
  const d = ms ? new Date(ms) : null;
  return d ? `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}` : "";
}
const val = (/** @type {string} */ name) => /** @type {HTMLInputElement} */ (document.querySelector(`#dlg-body [name="${name}"]`)).value;

/** 新增後要看得到它：切回「進行中」、清掉搜尋、群組篩選不含它就改看全部 */
function revealNew(/** @type {Account} */ a) {
  if (S.view !== "active") /** @type {HTMLElement|null} */ (document.querySelector('.views button[data-view="active"]'))?.click();
  if (S.query) /** @type {HTMLElement} */ ($("#clear-search")).click();
  if (S.group != null && S.group !== a.group_id) setGroupFilter(null);
}

/** 用目前 Riot Client 登入的身分建立紀錄並啟用快速登入；已經有紀錄的話助手回原本那筆，就找到並顯示它。
 * 當成對話框的「確定」跑（丟出的錯誤顯示在框內）。seen：開框時看到的狀態；
 * manual：已經在手動建立的框裡（按「顯示那筆」），錯誤句就不再建議「選手動建立紀錄」。
 * 回傳框關掉之後要做的事：身分在這段期間變了，就用新的狀態重開新增流程；不然把那筆捲到看得到
 * @returns {Promise<() => void>} */
async function addCurrentLogin(/** @type {Status|null} */ seen, manual = false) {
  const status = await api("GET", "/api/status");
  if (!status.current_riot_id && !status.current_login_name) throw new Error(status.client === "signed_in"
    ? `Riot 已登入，但尚未提供可辨識的名稱。請稍後再讀取${manual ? "" : "，或選「手動建立紀錄」"}。` : "請先在 Riot Client 登入，再讀取目前帳號。");
  if (status.current_riot_id !== seen?.current_riot_id || status.current_login_name !== seen?.current_login_name
    || status.current_account_id !== seen?.current_account_id) return () => void addFromRiotDialog(status);
  const lock = status.switch_lock;
  if (lock && !status.current_account_id) throw new Error(lock);
  const a = await api("POST", "/api/accounts/from-riot", {
    riot_id: status.current_riot_id, login_name: status.current_login_name, group_id: S.group ?? DEFAULT_GROUP,
  });
  putAccount(a);
  await reposition(a.id);
  revealNew(a);
  if (a.lifecycle === "Archived") /** @type {HTMLElement|null} */ (document.querySelector('.views button[data-view="archived"]'))?.click();
  renderList();
  refreshStatus();
  toast(`已找到並顯示「${a.nickname}」`);
  return () => document.querySelector(`#list li[data-id="${CSS.escape(a.id)}"]`)?.scrollIntoView({ block: "nearest" });
}

async function addFromRiotDialog(seen = S.status) {
  const display = seen?.current_riot_id || seen?.current_login_name;
  // 目前登入的帳號已經有紀錄：按「新增帳號」要加的是別的號，直接開手動建立的表單，最上面留一行可以跳到那筆。
  // 原本先擋一個只有一句話的框（主按鈕「開啟帳號紀錄」、焦點在取消），要再按「手動建立紀錄」才看得到表單
  if (display && seen?.current_account_id) return addDialog({ name: display, seen });
  const message = display ? `目前登入：${display}。加入後會儲存 Riot 的登入狀態，供下次切換使用。無需在管理器填密碼。`
    : seen?.client === "signed_in" ? "Riot 已登入，正在等候可辨識的帳號名稱。請稍後再讀取。"
    : "請先在 Riot Client 登入並勾選「保持登入」，再回來讀取帳號。";
  /** @type {(() => void)|null} */
  let after = null;
  await formDialog("新增帳號", [h("p", {}, message)], async () => {
    after = await addCurrentLogin(seen);
  }, display ? "加入並啟用快速登入" : "讀取目前登入", [
    h("button", { type: "button", class: "extra", onclick: () => addDialog() }, "手動建立紀錄"),
  ]);
  after?.();
}

/** 手動建立紀錄。current：目前登入的帳號已經有紀錄時（按「新增帳號」直接到這裡），最上面多一行說明與「顯示那筆」 */
function addDialog(/** @type {{name:string, seen:Status|null}|null} */ current = null) {
  // 「顯示那筆」跟原本的「開啟帳號紀錄」做同一件事（問助手目前登入的是哪一筆，找到並顯示），在這個框裡跑：成功就關掉框
  const showCurrent = async () => {
    /** @type {(() => void)|null} */
    let after = null;
    await dlgRun(async () => { after = await addCurrentLogin(current?.seen ?? null, true); });
    after?.();
  };
  formDialog("手動建立帳號紀錄", [
    current ? h("p", { class: "muted" }, `目前登入的 ${current.name} 已有紀錄。`, h("button", { type: "button", class: "link", onclick: showCurrent }, "顯示那筆")) : null,
    h("p", {}, "先建立紀錄。之後要用這筆紀錄切換帳號，再從清單按「設定快速登入」，到 Riot Client 登入一次。"),
    field("登入帳號", input("login_name", "", { autocomplete: "username", autofocus: true, spellcheck: "false" })),
    groupSelect(S.group ?? DEFAULT_GROUP),
    h("details", { class: "optional" },
      h("summary", {}, "另存密碼供複製（選填）"),
      field("Riot 帳號密碼", passwordInput("password"), SAVED_PASSWORD_HINT)),
    h("details", { class: "optional" },
      h("summary", {}, "其他資料（選填；第一次登入後會自動填入 Riot ID、區服與牌位）"),
      field("暱稱", input("nickname", ""), "留空就顯示完整 Riot ID（含 #標籤）；還沒取得 ID 時用登入帳號"),
      field("Riot ID（名稱#標籤）", input("riot_id", "", { placeholder: "例如 Name#TW2" })),
      regionField("TW2"),
      field("自訂戰績連結", checkUrlField(/** @type {HTMLInputElement} */ (input("opgg_url", "", { type: "url", placeholder: "https://…" }))), CUSTOM_LINK_HINT),
      field("備註", h("textarea", { name: "notes" }))),
  ], async () => {
    const body = {
      nickname: val("nickname"), riot_id: val("riot_id"), region: val("region"), login_name: val("login_name"),
      group_id: groupVal(), notes: val("notes"), opgg_url: val("opgg_url"), password: val("password"),
    };
    if (!body.login_name && !body.nickname && !body.riot_id) {
      // 訊息顯示在動作列上方，要填的欄位在表單最上面：把焦點移過去（捲到看得到），直接就能打
      focusField("login_name");
      throw new Error("至少填登入帳號（或在「其他資料」填暱稱、Riot ID）");
    }
    const a = await api("POST", "/api/accounts", body);
    putAccount(a);
    await reposition(a.id);
    revealNew(a);
    renderList();
    toast(a.riot_id ? `已新增「${a.nickname}」` : `已新增「${a.nickname}」：按「設定快速登入」登入一次，Riot ID 與牌位會自動填好`);
  }, "新增");
}

/** 編輯資料。draft：409 重開時要填回去的、使用者剛改而且沒有衝突的欄位（欄位名 → 輸入框的值）；note：重開時顯示的說明 */
function editDialog(/** @type {Account} */ a, /** @type {string|undefined} */ focus = undefined, /** @type {Record<string, string>} */ draft = {}, note = "") {
  const fields = [
    field("暱稱", input("nickname", a.nickname_auto ? "" : a.nickname), "留空就跟著完整 Riot ID 顯示"),
    field("Riot ID", input("riot_id", a.riot_id)),
    regionField(a.region),
    field("登入帳號", input("login_name", a.login_name, { autocomplete: "off" })),
    // 群組比自訂戰績連結常改：排前面
    groupSelect(a.group_id),
    opggField(a),
  ];
  const names = ["nickname", "riot_id", "region", "login_name", "opgg_url"];
  /** 帳號裡這一欄的值，換成輸入框的格式（群組是 id 的字串）：409 重開時比對哪些欄位被別處改過 */
  const shown = (/** @type {Account} */ x, /** @type {string} */ name) =>
    name === "group_id" ? String(x.group_id) : name === "nickname" && x.nickname_auto ? "" : /** @type {Record<string, string|null>} */ (/** @type {unknown} */ (x))[name] ?? "";
  formDialog("編輯資料", fields, async () => {
    // 只送改過的欄位，並附上開啟時看到的舊值（expect）：對話框開著時別的分頁或切帳流程改了同一欄，助手會拒絕（stale），
    // 沒改的欄位不送，就不會被開啟當下的舊值蓋回去
    /** @type {Record<string, unknown>} */
    const body = {};
    /** @type {Record<string, unknown>} */
    const expect = {};
    /** @type {Record<string, string>} 改過的欄位、輸入框裡的值（409 重開時填回去） */
    const typed = {};
    for (const name of names) {
      const was = /** @type {Record<string, string|null>} */ (/** @type {unknown} */ (a))[name];
      if (val(name) !== shown(a, name)) { body[name] = val(name); expect[name] = was; typed[name] = val(name); }
    }
    const g = groupVal();
    if (g !== undefined && g !== a.group_id) { body.group_id = g; expect.group_id = a.group_id; typed.group_id = String(g); }
    if (!Object.keys(body).length) return toast("沒有變更");
    try {
      await patch(a, { ...body, expect });
    } catch (e) {
      if (!e.stale) throw e;
      // 重新載入後用最新的資料重開對話框：別處改過的欄位顯示新值，其他剛改的欄位照樣填回去，不用重打
      await loadAccounts(false).catch(() => {});
      renderList();
      const fresh = S.accounts.get(a.id);
      if (!fresh) return toast("這個帳號已經被刪除了");
      /** @type {Record<string, string>} */
      const keep = {};
      for (const [name, v] of Object.entries(typed)) if (shown(fresh, name) === shown(a, name)) keep[name] = v;
      const kept = Object.keys(keep).length;
      editDialog(fresh, focus, keep, `${e.message}${kept ? "。你剛改的其他欄位已經填回去了，別處改過的那一欄顯示的是新的值。" : ""}`);
      return;
    }
    renderList();
    toast("已儲存");
  }, "儲存");
  for (const [name, v] of Object.entries(draft)) {
    const el = /** @type {HTMLInputElement|null} */ (document.querySelector(`#dlg-body [name="${name}"]`));
    if (!el) continue;
    el.value = v;
    el.dispatchEvent(new Event("input"));
  }
  if (note) {
    $("#dlg-error").textContent = note;
    $("#dlg-error").hidden = false;
  }
  if (focus) requestAnimationFrame(() => /** @type {HTMLInputElement|null} */ (document.querySelector(`#dlg-body [name="${focus}"]`))?.focus());
}

function moveDialog(/** @type {Account} */ a) {
  formDialog(`移到群組：${a.nickname}`, [groupSelect(a.group_id) ?? h("p", {}, "只有一個群組")], async () => {
    await patch(a, { group_id: groupVal() });
    renderList();
    toast(`已移到「${groupName(S.accounts.get(a.id)?.group_id ?? DEFAULT_GROUP)}」`);
  }, "移動");
}

function passwordDialog(/** @type {Account} */ a) {
  const extra = a.has_password
    // 跟永久刪除同一種確認框（紅色確認鈕、焦點在取消）：對話框只有一個，確認框換掉這個框；取消就整個關掉。
    // 這顆入口是一般樣式：紅色只留在確認框的確認鈕
    ? [h("button", { type: "button", class: "extra", onclick: () => deletePasswordDialog(a) }, "刪除密碼")]
    : [];
  const body = [field("Riot 帳號密碼", passwordInput("password", { autofocus: true, required: true }), SAVED_PASSWORD_HINT)];
  // 刪除密碼算銷毀：所有備份與快照裡的這份密碼也一起清掉，按下去之前要看得到
  if (a.has_password) body.push(h("p", { class: "muted" }, "「刪除密碼」會銷毀保存的密碼（無法復原），所有本機備份與快照裡的這份密碼也一起清掉（備份本身保留）。"));
  formDialog(a.has_password ? "更新已存密碼" : "儲存密碼", body, async () => {
    const updated = await api("PUT", `/api/accounts/${a.id}/password`, { password: val("password") });
    putAccount(updated);
    renderList();
    toast("密碼已加密儲存");
  }, "儲存", extra);
}

function deletePasswordDialog(/** @type {Account} */ a) {
  formDialog("刪除密碼", [h("p", {}, `刪除「${a.nickname}」保存的密碼？`),
    h("p", { class: "muted" }, "「刪除密碼」會銷毀保存的密碼（無法復原），所有本機備份與快照裡的這份密碼也一起清掉（備份本身保留）。")], async () => {
    putAccount(await api("PUT", `/api/accounts/${a.id}/password`, { password: null }));
    renderList();
    toast("已刪除密碼");
  }, "刪除密碼", [], true);
}

async function linkCurrent(/** @type {Account} */ a) {
  // 每一種需要確認的情況（搬走別筆的快速登入、Riot ID 不同）各問一次，同意的只算當時說的那個對象：
  // 問的途中客戶端換了帳號，助手會再問。其他 409（切帳進行中、沒有登入、Riot ID 重複）不能確認，只說明原因
  /** @type {Record<string, string>} */
  const confirmed = {};
  for (let round = 0; round < 4; round++) {
    try {
      const updated = await api("POST", "/api/link", { account_id: a.id, confirmed });
      putAccount(updated);
      renderList();
      scheduleAccounts();
      // 「目前登入是哪一筆」跟著換了（搬走時原本那筆不再是目前登入）
      refreshStatus();
      toast(`已把目前登入連結到「${a.nickname}」`);
      return;
    } catch (e) {
      if (!e.confirm) return toast(e.message);
      const what = e.confirm.kind === "displace"
        ? "原本那筆的快速登入會移到這筆，原本那筆跟這個帳號相同的 Riot ID、登入帳號也會一起移過來（原本那筆清空這兩欄）；登入帳號移過來時，它的密碼也跟著移過來（這筆已經有密碼的話，原本那筆的密碼留著）。"
        : "紀錄的 Riot ID 會改成實際登入的帳號。";
      const ok = await confirmDialog("確認連結", `${e.message}。\n\n確定要把目前登入的帳號連結到「${a.nickname}」嗎？${what}`, "確定連結");
      if (!ok) return;
      confirmed[e.confirm.kind] = e.confirm.token;
    }
  }
  toast("客戶端的登入一直在變，沒有連結；等它穩定後再試一次");
}

/** 使用中 → 封存、封存 → 使用中（復原）：兩個方向都可以再改回來，不用確認 */
async function changeLifecycle(/** @type {Account} */ a, /** @type {"Active"|"Archived"} */ to) {
  try {
    const updated = await api("POST", `/api/accounts/${a.id}/lifecycle`, { to });
    putAccount(updated);
    renderList();
    toast(`「${a.nickname}」已改為${LIFECYCLE_ZH[updated.lifecycle]}`);
  } catch (e) { toast(e.message); }
}

async function deleteAccount(/** @type {Account} */ a) {
  await formDialog("永久刪除", [h("p", {}, `永久刪除「${a.nickname}」？紀錄會刪除，所有本機備份與快照裡它的密碼與登入狀態也一起清掉。備份本身保留：之後還原較早的備份，這筆會回來，但沒有密碼與登入狀態。無法復原。`)], async () => {
    await api("DELETE", `/api/accounts/${a.id}`);
    dropAccount(a.id);
    renderList();
    toast("已永久刪除");
  }, "永久刪除", [], true);
}

function importDialog() {
  // 範例是一行逗號分隔的（原本用 Tab 排成假表格，中文字寬對不齊）
  const ta = h("textarea", { name: "text", placeholder: "例如：主號,my-login,我的密碼,Name#TW2,TW2,備註", autofocus: true });
  const preview = h("div");
  const runPreview = async () => {
    try {
      const rows = await api("POST", "/api/import/preview", { text: /** @type {HTMLTextAreaElement} */ (ta).value });
      const counts = { new: 0, duplicate: 0, error: 0, header: 0 };
      for (const r of rows) counts[r.status]++;
      preview.replaceChildren(
        h("p", {}, `將新增 ${counts.new} 筆；略過重複 ${counts.duplicate} 筆；有錯誤 ${counts.error} 筆${counts.header ? "；標題列不匯入" : ""}。密碼不會顯示。`),
        // 只有「結果」折行；暱稱、登入帳號、Riot ID 太長的截斷（.nw），完整的值在提示裡。窄視窗放不下時表格在 .table-scroll 裡橫向捲
        h("div", { class: "table-scroll" }, h("table", { class: "preview" },
          h("tr", {}, ...["行", "暱稱", "登入帳號", "密碼", "Riot ID", "區服", "結果"].map((t) => h("th", {}, t))),
          ...rows.map((r) => h("tr", {},
            h("td", {}, r.line), h("td", { class: "nw", title: r.nickname }, r.nickname), h("td", { class: "nw", title: r.login_name }, r.login_name ?? ""), h("td", {}, r.has_password ? "●●●" : ""),
            h("td", { class: "nw", title: r.riot_id }, r.riot_id ?? ""), h("td", {}, r.region ?? ""),
            h("td", { class: r.status === "error" ? "error" : r.status === "new" ? "" : "muted" }, r.status === "new" ? (r.message ? `新增（${r.message}）` : "新增") : r.message))))));
    } catch (e) { preview.replaceChildren(h("p", { class: "error" }, e.message)); }
  };
  formDialog("匯入帳號", [
    h("p", { class: "muted" }, "每行一筆，欄位順序固定：暱稱、登入帳號、密碼、Riot ID、區服、備註。用逗號或 Tab 分隔（從 Word／Google 文件的表格可以直接貼上），可以有標題列（不會匯入）。"),
    groupSelect(S.group ?? DEFAULT_GROUP),
    ta, preview,
  ], async () => {
    const r = await api("POST", "/api/import", { text: /** @type {HTMLTextAreaElement} */ (ta).value, group_id: groupVal() });
    if (!r.imported) throw new Error("沒有可匯入的新帳號：重複或有錯誤的列會略過，可以先按「預覽」看原因");
    const group = groupVal() ?? DEFAULT_GROUP;
    await loadAccounts(false);
    // 匯入的帳號要看得到（跟新增一筆一樣）：原本會被目前的分類、搜尋或群組篩選藏住，匯入完畫面上什麼都沒變
    revealNew(/** @type {Account} */ ({ group_id: group }));
    renderList();
    toast(`已匯入 ${r.imported} 筆`);
  }, "匯入", [h("button", { type: "button", class: "extra", onclick: runPreview }, "預覽")]);
  // 唯一有表格的對話框：放寬（預覽七欄擠在一般的寬度裡，暱稱兩個字就折行）。一開始就寬，不等按「預覽」：
  // 那時才變寬的話，框和「預覽／匯入」會從游標底下橫移。formDialog 開下一個框時會拿掉
  $("#dlg").classList.toggle("wide", true);
}

function accountLockDialog(/** @type {Account} */ a, release = false) {
  const body = release
    ? [h("p", {}, `解除「${a.nickname}」的帳號鎖定？之後可以再次切換或開啟。`), h("p", { class: "muted" }, `原因：${a.lock_reason || "暫時不開"}`)]
    : [field("鎖定原因標籤", input("lock_reason", a.lock_reason ?? "", { maxlength: "80", placeholder: "例如等改名、先別開" })),
      h("p", { class: "muted" }, "鎖住後不能切換、開啟或連結此帳號；密碼與快速登入保留。已開著的客戶端不會被登出。")];
  formDialog(release ? "解除帳號鎖定" : a.lock_reason != null ? "修改鎖定原因" : "鎖定帳號", body, async () => {
    await patch(a, { lock_reason: release ? null : val("lock_reason"), expect: { lock_reason: a.lock_reason ?? null } });
    renderList();
    toast(release ? "已解除帳號鎖定" : "已鎖定帳號");
  }, release ? "解除鎖定" : "儲存鎖定", [], release);
}

/** @type {Set<string>} 展開了全部自訂欄位的帳號；跟著帳號，背景重繪不收回正在看的內容 */
const expandedCustomFields = new Set();

/** 設定頁開著時重畫欄位清單；沒開是 null */
let refreshFieldList = null;

/** 放不下時至少顯示幾欄（清單）、卡片最多顯示幾欄 */
const MIN_CUSTOM_FIELDS = 2;
const CARD_CUSTOM_FIELDS = 3;

/** 這個帳號的欄位，有填的照欄位順序排前面，空白的排後面 */
function orderedFields(/** @type {Account} */ a) {
  const has = (/** @type {FieldDef} */ f) => !!a.custom_fields?.[f.id];
  return [...S.fields.filter(has), ...S.fields.filter((f) => !has(f))];
}

/** 自訂欄位的值那一格：值整個是網址就在旁邊放「開啟」、是信箱地址就放「複製」（U42）。
 * 按鈕跟值是兄弟、不在值裡面：點值照舊就地編輯，點按鈕不會；正在編輯那一欄時不畫（見 customFieldsCell） */
function fieldActionDd(/** @type {Account} */ a, /** @type {FieldDef} */ f, /** @type {HTMLElement} */ shown, /** @type {string|undefined} */ value) {
  const act = fieldAction(value);
  if (!act) return h("dd", {}, shown);
  // key 帶種類：值從網址改成信箱時，畫面上的 <a> 不會被拿去套成按鈕（morph 只認 key）
  const key = `${a.id}:cf-${act.kind}:${f.id}`;
  if (act.kind === "url") {
    const label = `開啟「${f.name}」的連結`;
    return h("dd", { class: "has-act" }, shown,
      h("a", { class: "icon-btn tiny cf-act", href: act.value, target: "_blank", rel: "noopener noreferrer", title: label, "aria-label": label, dataset: { key } }, icon("link")));
  }
  const label = `複製「${f.name}」`;
  const done = icon("check");
  done.setAttribute("class", "ico ico-done");
  return h("dd", { class: "has-act" }, shown,
    h("button", { type: "button", class: "icon-btn tiny cf-act", title: label, "aria-label": label, dataset: { key },
      onclick: (/** @type {MouseEvent} */ ev) => copyText(act.value, /** @type {HTMLButtonElement} */ (ev.currentTarget)) }, icon("copy"), done));
}

/** 不是機密的文字（自訂欄位的信箱地址）用瀏覽器剪貼簿複製：不經助手，會進 Win＋V 歷程、不會自動清掉（密碼與登入帳號走 copy） */
async function copyText(/** @type {string} */ text, /** @type {HTMLButtonElement} */ btn) {
  try {
    await navigator.clipboard.writeText(text);
    flash(btn);
  } catch {
    toast("複製失敗：瀏覽器不讓這個頁面寫入剪貼簿");
  }
}

/** 帳號列上的共用自訂欄位：點值就地編輯，最後有「＋ 欄位」。放不下的由 fitCustomFields 收進「還有 N 項」 */
function customFieldsCell(/** @type {Account} */ a, /** @type {boolean} */ card) {
  const edit = S.editing.get(a.id);
  const values = a.custom_fields ?? {};
  const items = orderedFields(a).map((f) => {
    const editing = edit?.kind === "custom" && edit.field === String(f.id);
    const shown = h("div", { class: `cf-value${values[f.id] ? "" : " empty"}`, tabindex: "0", role: "button", "aria-label": `編輯「${f.name}」`,
      dataset: { key: `${a.id}:cf:${f.id}` }, onclick: () => { if (S.connected) startEditing(a, "custom", String(f.id)); }, onkeydown: activateOnKey },
    values[f.id] || "—");
    const dd = editing
      ? editingCell("dd", "", shown, editorFor(a.id, edit, () => inlineTextEditor(a, edit, {
        label: f.name, value: values[f.id] ?? "", cls: "cf-editor", hint: "Enter 儲存，Shift+Enter 換行", saved: `已儲存「${f.name}」`, enterSaves: true,
        body: (sent, base) => ({ custom_fields: { [f.id]: sent }, expect: { custom_fields: { [f.id]: base } } }),
        // 欄位可能剛在別的分頁被刪掉（送出時回 Stale）：欄位清單也重新讀
        fresh: async (fresh) => {
          await loadFields().catch(() => {});
          return S.fields.some((x) => x.id === f.id) ? fresh.custom_fields?.[f.id] ?? "" : null;
        },
      })))
      : fieldActionDd(a, f, shown, values[f.id]);
    // 空的欄位標 data-empty：收合時不畫（原本每列都是「用途 —」「縣市 —」），展開或正在編輯才出現（見 fitCustomFields）
    return h("div", { class: "cf", dataset: values[f.id] ? { field: String(f.id) } : { field: String(f.id), empty: "" } }, h("dt", { class: "cell-label" }, f.name), dd);
  });
  const expanded = expandedCustomFields.has(a.id);
  const more = h("button", { type: "button", class: "link cf-more", hidden: true, dataset: { key: `${a.id}:cf-more` },
    onclick: () => { if (expanded) expandedCustomFields.delete(a.id); else expandedCustomFields.add(a.id); renderList(); } });
  const add = h("button", { type: "button", class: "link cf-add", disabled: !S.connected, dataset: { key: `${a.id}:cf-add`, quiet: "" },
    title: "新增一個欄位，每個帳號都有", onclick: () => addFieldDialog(a.id) }, [icon("plus"), "欄位"]);
  return h("div", { class: `custom-fields${expanded ? " expanded" : ""}${card ? " in-card" : ""}` },
    items.length ? h("dl", { class: "custom-values" }, ...items) : null,
    h("div", { class: "cf-foot" }, more, add));
}

/**
 * 依版面空間決定顯示幾欄：前面幾欄底部都在可用高度內就顯示，至少 `min` 欄。
 * @param {number[]} bottoms 每一欄的底部（相對於欄位區塊頂端）
 * @param {number} room 可用高度（已扣掉底下按鈕列）
 */
function visibleFieldCount(bottoms, room, min) {
  let n = 0;
  while (n < bottoms.length && bottoms[n] <= room) n++;
  return Math.max(n, Math.min(min, bottoms.length));
}

/**
 * 收合規則（不碰 DOM）：顯示前 `fit` 欄時，每一欄藏不藏、「還有 N 項／N 欄未填／收合」連結怎麼顯示。
 * 正在編輯的那一欄一定顯示：它本來會被收起來時（剛用「＋ 欄位」新增、排在最後），改收最後一個放得下的欄位，
 * 顯示的欄數不變，這一列不會因為開始編輯而變高、取消又縮回去。
 * @param {number} n 欄數（收合時不含空欄位）
 * @param {number} fit 放得下幾欄
 * @param {{expanded: boolean, editing: number, extra: number, blanks: number}} o editing：有編輯框那一欄的位置（沒有是 -1）；extra：收合時照樣畫出來的空欄位數
 */
function collapsePlan(n, fit, { expanded, editing, extra, blanks }) {
  const forced = !expanded && editing >= fit ? editing : -1;
  const swapped = (forced >= 0 || extra) && fit > 0 ? fit - 1 : -1;
  const hide = Array.from({ length: n }, (_, i) => !expanded && i !== forced && (i >= fit || i === swapped));
  const hidden = hide.filter(Boolean).length;
  return {
    hide,
    // 展開時 n 含空欄位：收合後會少掉的就是放不下的加上空的
    show: expanded ? !(fit >= n && blanks === 0) : hidden + blanks > 0,
    label: expanded ? "收合" : hidden ? `還有 ${hidden + blanks} 項` : `${blanks} 欄未填`,
    // 只有空欄位沒畫出來：這是邀請不是資料，平常不顯示（滑到那一列才出現，見樣式表的 [data-quiet]）
    quiet: !expanded && !hidden && blanks > 0,
  };
}

/**
 * 清單一格顯示幾欄，與底下那一行（連結＋「＋ 欄位」）浮不浮起來。只剩安靜的邀請時那一行浮在欄位下面、不佔高度（樣式表 .row .cf-foot[data-float]），
 * 所以先不扣它算；算出來要顯示「還有 N 項」「收合」這種資料連結時，那一行照常佔位，扣掉它的高度重算（欄數只會變少，連結照樣要顯示）。
 * @param {number[]} bottoms 每一欄的底部（相對於欄位區塊頂端）
 * @param {number} room 可用高度
 * @param {number} foot 底下那一行佔位時的高度
 */
function fitRowFields(bottoms, room, foot, /** @type {Parameters<typeof collapsePlan>[2]} */ o) {
  const loose = visibleFieldCount(bottoms, room, MIN_CUSTOM_FIELDS);
  const p = collapsePlan(bottoms.length, loose, o);
  if (!p.show || p.quiet) return { fit: loose, float: true };
  return { fit: visibleFieldCount(bottoms, room - foot, MIN_CUSTOM_FIELDS), float: false };
}

/**
 * 放不下的自訂欄位收進「還有 N 項」。清單：欄位區塊不把這一列撐高，可用高度是同一排帳號資訊與牌位較高的那格；
 * 卡片最多 3 欄。正在編輯的那一欄一定顯示。先全部讀完版面再一起改，只排版一次。
 */
function fitCustomFields() {
  const wraps = /** @type {HTMLElement[]} */ ([...document.querySelectorAll("#list .custom-fields")]);
  // 收合時空的欄位不畫、不佔位置（展開，或正在編輯那一欄，才出現）：有填的排在前面，所以藏掉它們不影響前面幾欄的位置
  const blank = (/** @type {HTMLElement} */ el) => "empty" in el.dataset && !el.querySelector(".editor");
  for (const w of wraps) {
    const open = w.classList.contains("expanded");
    for (const el of /** @type {NodeListOf<HTMLElement>} */ (w.querySelectorAll(".cf"))) el.hidden = !open && blank(el);
    // 先讓底下那一行回到版面裡，量得到它佔位時的高度（浮不浮由下面重新決定）
    delete /** @type {HTMLElement} */ (w.querySelector(".cf-foot")).dataset.float;
  }
  const plans = wraps.map((w) => {
    const expanded = w.classList.contains("expanded");
    const all = /** @type {HTMLElement[]} */ ([...w.querySelectorAll(".cf")]);
    const blanks = all.filter(blank).length;
    const shown = all.filter((el) => !el.hidden);
    // 收合時正在編輯的空欄位（剛用「＋ 欄位」新增、接著自動開編輯的那一欄）本來不會畫出來：放得下幾欄只照平常會畫的算，
    // 不然「至少 2 欄」會讓它直接多一行，開始編輯那一下列就變高、取消又縮回去
    const extra = expanded ? [] : shown.filter((el) => "empty" in el.dataset);
    const items = shown.filter((el) => !extra.includes(el));
    const o = { expanded, editing: items.findIndex((el) => !!el.querySelector(".editor")), extra: extra.length, blanks };
    if (w.classList.contains("in-card")) return { w, items, o, fit: Math.min(items.length, CARD_CUSTOM_FIELDS), float: false };
    const cell = /** @type {HTMLElement} */ (w.parentElement);
    const top = cell.getBoundingClientRect().top;
    // 只看帳號資訊與牌位：備註打開編輯會變高，算進來的話欄位數會跟著跳；窄版它們在另一排，就只顯示最少的欄數
    const peers = [...(cell.parentElement?.querySelectorAll(":scope > .who, :scope > .rank") ?? [])].filter((s) => Math.abs(s.getBoundingClientRect().top - top) < 4);
    const room = Math.max(0, ...peers.map((s) => s.getBoundingClientRect().bottom - top));
    const foot = /** @type {HTMLElement} */ (w.querySelector(".cf-foot")).getBoundingClientRect().height;
    return { w, items, o, ...fitRowFields(items.map((el) => el.getBoundingClientRect().bottom - top), room, foot, o) };
  });
  for (const { w, items, o, fit, float } of plans) {
    const p = collapsePlan(items.length, fit, o);
    items.forEach((el, i) => { el.hidden = p.hide[i]; });
    const more = /** @type {HTMLElement} */ (w.querySelector(".cf-more"));
    more.hidden = !p.show;
    more.textContent = p.label;
    if (p.quiet) more.dataset.quiet = ""; else delete more.dataset.quiet;
    if (float) /** @type {HTMLElement} */ (w.querySelector(".cf-foot")).dataset.float = "";
  }
}

let fitQueued = 0;
addEventListener("resize", () => {
  cancelAnimationFrame(fitQueued);
  fitQueued = requestAnimationFrame(fitCustomFields);
});

/** 從帳號列的「＋ 欄位」新增：所有帳號都多一欄，新增完接著編輯這個帳號的這一欄 */
async function addFieldDialog(/** @type {string} */ accountId) {
  /** @type {FieldDef|null} */
  let created = null;
  const ok = await formDialog("新增欄位", [
    field("欄位名稱", input("field_name", "", { maxlength: "30", placeholder: "例如縣市、用途" })),
    h("p", { class: "muted" }, "每個帳號都會有這一欄。內容沒有加密，請勿填密碼。改名、排序、刪除在「設定與備份」。"),
  ], async () => {
    created = await api("POST", "/api/fields", { name: val("field_name") });
    await loadFields();
    renderList();
  }, "新增");
  const a = S.accounts.get(accountId);
  if (!ok || !created || !a) return;
  toast(`已新增欄位「${created.name}」，每個帳號都有這一欄`);
  startEditing(a, "custom", String(created.id));
}

/** 備份列的名稱與時間。每日備份的檔名日期通常就是存檔那天：只寫一次時間，不同天才兩個都寫。
 * 快照寫成「重開前快照」（跟下面保留規則的說法一樣），不用「快照（重開前）」：全形括號後面接間隔號，
 * 留空格太寬（括號自己帶半格空白），不留又被瀏覽器的標點擠壓貼在一起（實測） */
function backupLabel(/** @type {{kind:string,label:string,created_at:number}} */ b) {
  const SNAPSHOT_ZH = { "before-import": "匯入前快照", "before-restore": "還原前快照", restart: "重開前快照", "before-upgrade": "升級前快照", kept: "保留的每日備份" };
  const name = b.kind !== "daily" ? SNAPSHOT_ZH[b.label] ?? `快照 ${b.label}`
    : b.label === isoDate(b.created_at) ? "每日備份" : `每日備份 ${b.label}`;
  return [name, ` · ${b.label === "restart" ? "另存於 " : ""}${toMinute(b.created_at)}`];
}

/** 設定頁開的子框（改名、刪除確認……）關掉後回到設定頁。對話框只有一個，子框是換掉設定頁的內容。
 * done 是 formDialog 剛回傳的 promise：要在呼叫 formDialog 之後、await 之前傳進來，這時 dlgOwner 就是子框。
 * 子框送出得慢、使用者強制關掉又開了別的框（例如編輯資料），完成回來時 dlgOwner 已經不是子框了：不能把那個框換成設定頁、蓋掉打到一半的字。
 * back、focusKey 給 settingsDialog：捲回原本的位置、焦點放回原本那顆按鈕 */
function backToSettings(/** @type {Promise<unknown>} */ done, /** @type {number} */ back, /** @type {string} */ focusKey = "") {
  const owner = dlgOwner;
  return done.then(() => { if (dlgOwner === owner) void settingsDialog(back, focusKey); });
}

function idleLockSetting() {
  const current = S.status?.idle_lock_minutes ?? 15;
  const presets = [5, 15, 30, 60];
  const choice = /** @type {HTMLSelectElement} */ (h("select", {
    id: "idle-lock-minutes", class: "grow", "aria-describedby": "idle-lock-hint",
  }, ...presets.map((minutes) => h("option", { value: minutes, selected: current === minutes },
    minutes === 15 ? "15 分鐘（預設、建議）" : `${minutes} 分鐘`)),
  current !== 0 && !presets.includes(current)
    ? h("option", { value: current, selected: true }, `${current} 分鐘（原自訂設定）`) : null,
  h("option", { value: "0", selected: current === 0 }, "閒置時不鎖定")));
  const saveButton = /** @type {HTMLButtonElement} */ (h("button", { type: "button", onclick: () => save() }, "儲存"));
  async function save() {
    if (saveButton.disabled) return;
    choice.disabled = true;
    saveButton.disabled = true;
    try {
      const r = await api("PUT", "/api/settings/idle-lock", { idle_lock_minutes: Number(choice.value) });
      if (S.status) S.status.idle_lock_minutes = r.idle_lock_minutes;
      renderLock();
      toast("已儲存閒置鎖定設定");
    } catch (e) {
      toast(e.message);
    } finally {
      choice.disabled = false;
      saveButton.disabled = false;
    }
  }
  return h("div", { class: "field" },
    h("label", { for: choice.id }, "Windows Hello 解鎖後的閒置鎖定"),
    h("ul", { class: "backups" }, h("li", {}, choice, saveButton)),
    h("span", { class: "hint", id: "idle-lock-hint" }, "閒置時間從上次使用滑鼠或鍵盤開始算。"));
}

/** scrollTo：從設定頁開的子框回來時，捲回原本的位置。focusKey：焦點放回帶這個 data-focus 的按鈕（鍵盤改名回來，焦點還在原本那一列） */
async function settingsDialog(scrollTo = 0, focusKey = "") {
  let theme = "system";
  try { theme = localStorage.getItem("theme") ?? "system"; } catch {}
  const themeSel = h("select", { onchange: (e) => setTheme(e.target.value) },
    ...[["system", "跟隨系統"], ["light", "淺色"], ["dark", "深色"]].map(([v, t]) => h("option", { value: v, selected: theme === v }, t)));
  const list = h("ul", { class: "backups" }, h("li", { class: "muted" }, "讀取中…"));
  const groups = h("ul", { class: "backups" });
  const renderGroupList = () => groups.replaceChildren(
    ...S.groups.map((g) => h("li", {},
      h("span", { class: "grow" }, g.name, g.id === DEFAULT_GROUP ? h("span", { class: "muted" }, " · 新帳號預設放這裡，不能刪除") : null),
      h("button", { type: "button", dataset: { focus: `group-rename:${g.id}` }, onclick: () => renameGroup(g) }, "改名"),
      g.id === DEFAULT_GROUP ? null : h("button", { type: "button", dataset: { focus: `group-delete:${g.id}` }, onclick: () => deleteGroup(g) }, "刪除"))),
    h("li", {},
      h("input", { class: "grow", name: "new_group", placeholder: "新群組名稱", "aria-label": "新群組名稱", maxlength: "30",
        onkeydown: (/** @type {KeyboardEvent} */ e) => { if (e.key === "Enter") { e.preventDefault(); addAndRefresh(); } } }),
      h("button", { type: "button", onclick: () => addAndRefresh() }, "新增群組")));
  const addAndRefresh = async () => {
    if (!(await addGroup())) return;
    renderGroupList();
    /** @type {HTMLInputElement|null} */ (groups.querySelector('[name="new_group"]'))?.focus();
  };
  renderGroupList();
  const fieldList = h("ul", { class: "backups" });
  const renderFieldList = () => fieldList.replaceChildren(
    ...S.fields.map((f, i) => {
      const filled = [...S.accounts.values()].filter((a) => a.custom_fields?.[f.id]).length;
      return h("li", {},
        h("span", { class: "grow" }, f.name, h("span", { class: "muted" }, filled ? ` · ${filled} 個帳號有填` : " · 還沒有帳號填")),
        h("button", { type: "button", disabled: i === 0, "aria-label": `「${f.name}」往前移`, title: "往前移", onclick: () => moveField(f.id, -1).then(renderFieldList) }, icon("up")),
        h("button", { type: "button", disabled: i === S.fields.length - 1, "aria-label": `「${f.name}」往後移`, title: "往後移", onclick: () => moveField(f.id, 1).then(renderFieldList) }, icon("down")),
        h("button", { type: "button", dataset: { focus: `field-rename:${f.id}` }, onclick: () => renameField(f) }, "改名"),
        h("button", { type: "button", dataset: { focus: `field-delete:${f.id}` }, onclick: () => deleteField(f, filled) }, "刪除"));
    }),
    h("li", {},
      h("input", { class: "grow", name: "new_field", placeholder: "新欄位名稱", "aria-label": "新欄位名稱", maxlength: "30",
        onkeydown: (/** @type {KeyboardEvent} */ e) => { if (e.key === "Enter") { e.preventDefault(); addFieldAndRefresh(); } } }),
      h("button", { type: "button", onclick: () => addFieldAndRefresh() }, "新增欄位")));
  const addFieldAndRefresh = async () => {
    const el = /** @type {HTMLInputElement} */ (fieldList.querySelector('[name="new_field"]'));
    try {
      await api("POST", "/api/fields", { name: el.value });
      await loadFields();
      renderList();
      renderFieldList();
      /** @type {HTMLInputElement|null} */ (fieldList.querySelector('[name="new_field"]'))?.focus();
    } catch (e) {
      toast(e.message);
      el.focus();
    }
  };
  refreshFieldList = renderFieldList;
  renderFieldList();
  const phones = h("div", {});
  const phonesShown = phoneSection(phones);
  // 戰績網站存在助手（換瀏覽器也在）；改了其他分頁會跟著換
  const siteSel = /** @type {HTMLSelectElement} */ (h("select", { onchange: async () => {
    const before = defaultSite();
    try {
      const r = await api("PUT", "/api/settings", { match_history_site: siteSel.value });
      if (S.status) S.status.match_history_site = r.match_history_site;
      renderList();
    } catch (e) {
      siteSel.value = before;
      toast(e.message);
    }
  } }, ...(S.status?.match_history_sites ?? []).map((s) => h("option", { value: s.id, selected: s.id === defaultSite() }, s.live ? `${s.name}（只看對局中，沒有戰績）` : s.name))));
  const link = (/** @type {string} */ href, /** @type {string} */ text) => h("a", { href, target: "_blank", rel: "noopener noreferrer" }, text);
  // 標題跟頁首的按鈕同名
  formDialog("設定與備份", [
    field("外觀", themeSel),
    field("戰績網站", siteSel, "列上的戰績按鈕使用這個網站；其他網站在「更多」裡。"),
    h("h3", {}, "群組"),
    h("p", { class: "muted" }, "分類帳號；刪除群組會把帳號移回預設群組。"),
    groups,
    h("h3", {}, "自訂欄位"),
    h("p", { class: "muted" }, "每個帳號都有這些欄位，在帳號上點欄位內容就能填。內容沒有加密，請勿填密碼。"),
    fieldList,
    h("h3", {}, "我的遊戲設定"),
    // 一般玩家不知道這是 PersistedSettings.json（作者 2026-11-16）：先講它是什麼、怎麼用、會被什麼蓋回，檔名放到細節裡
    h("p", { class: "muted" }, "把一個帳號在遊戲裡調好的設定（遊戲內「選項」裡的畫面、音效、介面與快捷鍵，還有隊伍語音的開關與按鍵說話的鍵）存一份，套到其他帳號，不用每個號重調。"),
    h("ol", { class: "muted steps" },
      h("li", {}, "登入調好設定的帳號、開著 LoL，在那筆的「更多 → 存成我的遊戲設定」。"),
      h("li", {}, "切到別的帳號、開著 LoL，在那筆的「更多 → 套用我的遊戲設定」。"),
      h("li", {}, "開了遊戲才發現沒套用：先退出遊戲，套用後再按 LoL 的「重新連線」。")),
    // 「關掉 LoL 再開也還在」是 2026-11-19 實測（決策 G8）；換帳號登入後還在不在沒驗過，照 G5 先請人換號後再套用
    h("p", { class: "muted" }, "套用是把設定寫進 LoL 的設定檔、請 LoL 馬上讀進去（每場打完它自己也會讀一次），關掉 LoL 再開也還在；開局鎖定視角、聊天這類設定也一起套用。換帳號登入時 LoL 會從 Riot 下載那個帳號的設定，所以換號登入後請再套用一次。已設定快速登入的帳號，套用前會先備份它原本的設定（已經一樣就不動），可以在「更多」還原；還沒設定快速登入的不會備份。"),
    h("p", { class: "muted" }, "隊伍語音只存跟著帳號走的：自動加入、麥克風模式、進語音時先靜音、按鍵說話的鍵。麥克風、音量與靈敏度是這台電腦的設定，不會動。改到「進語音時先靜音」時，LoL 可能順便改掉麥克風目前的靜音，進語音前看一下。"),
    h("details", { class: "optional" }, h("summary", {}, "存的是哪個檔"),
      h("p", { class: "muted" }, "LoL 安裝資料夾裡的 Config\\PersistedSettings.json，整個檔原樣存一份（沒有加密）；套用時只改其中 LoL 開放修改的設定。只存一份，再存會蓋掉上一份。隊伍語音不在這個檔裡，是從 LoL 客戶端讀的，一起存著。")),
    h("ul", { class: "backups" }, S.status?.game_settings
      ? h("li", {},
        h("span", { class: "grow" }, `從${gameSettingsSource(S.status.game_settings)}存的`, h("span", { class: "muted" }, ` · ${toMinute(S.status.game_settings.captured_at)}`)),
        h("button", { type: "button", onclick: () => clearGameSettings() }, "刪除"),
        S.status.game_settings.voice === false ? h("span", { class: "hint" }, "這份沒有隊伍語音設定；登入原本那個帳號重新存一次就會有。") : null)
      : h("li", { class: "muted" }, "還沒存過")),
    gameSettingsLocation(),
    h("h3", {}, "手機"),
    h("p", { class: "muted" }, "配對過的手機可以經 Tailscale 開手機頁：看帳號、用 Face ID 看登入帳號與密碼、改備註與自訂欄位。不能切帳、匯入或還原。"),
    phones,
    h("h3", {}, "鎖頭"),
    h("p", { class: "muted" }, "Windows Hello 解鎖對所有分頁有效。電腦鎖定、從睡眠喚醒或助手重新啟動時會鎖回。隨時可以按鎖頭手動鎖定。"),
    idleLockSetting(),
    h("p", { class: "muted" }, "鎖頭只擋敏感操作（複製密碼、切換帳號、銷毀憑證等），不是加密：只有密碼與快速登入的登入狀態是加密存的；登入帳號、Riot ID、備註、自訂欄位、帳號狀態與遊戲設定都沒有加密。"),
    h("h3", {}, "本機備份"),
    h("p", { class: "muted" }, "自動保留近期備份。只能在這台電腦、這個 Windows 帳號還原；不能用來換機或防硬碟故障。"),
    h("details", { class: "optional" }, h("summary", {}, "備份保留與安全規則"),
      h("p", { class: "muted" }, "每天有變更時存一份，保留 14 天（最新 3 份不論多舊都留）；匯入前、還原前快照各留 3 份。重開前快照保留最近 3 天，至少 3 份、最多 10 份；顯示時間是另存時間，內容是重開前最後一次變更。"),
      h("p", { class: "muted" }, "銷毀密碼或登入狀態時，也會清除本機備份內的那份憑證，帳號紀錄仍保留。手動刪除備份無法復原，不影響目前帳號；之後有變更仍會自動備份。")),
    list,
    h("h3", {}, "關於"),
    h("p", { class: "muted" }, "這是個人做的非官方工具，跟 Riot Games 沒有關係。牌位徽章的著作權屬於 Riot Games。"),
    h("p", { class: "muted", lang: "en" }, "lol-account-hub isn't endorsed by Riot Games and doesn't reflect the views or opinions of Riot Games or anyone officially involved in producing or managing Riot Games properties. Riot Games, and all associated properties are trademarks or registered trademarks of Riot Games, Inc."),
    h("p", { class: "about" }, link("https://github.com/weib10", "作者 GitHub"), link("https://github.com/weib10/lol-account-hub", "GitHub 專案 · 支持加星")),
  ], null);
  // 手機與備份是讀回來才畫的，那之前內容還不夠長、捲不到原本的位置：先捲一次，兩段都畫好再捲一次。
  // 中間使用者自己捲過、或已經換成別的框，就不再動
  const mine = dlgOwner;
  let placed = -1;
  const restoreScroll = () => {
    const el = $("#dlg-body");
    if (!scrollTo || dlgOwner !== mine || (placed >= 0 && el.scrollTop !== placed)) return;
    el.scrollTop = scrollTo;
    placed = el.scrollTop;
  };
  restoreScroll();
  // 不再捲動（preventScroll）：位置已經由上面照原本的位置放好。那顆按鈕不在了（刪掉的那一列）就留在第一個控制項
  if (focusKey && dlgOwner === mine) /** @type {HTMLElement|null} */ ($("#dlg-body").querySelector(`[data-focus="${focusKey}"]`))?.focus({ preventScroll: true });
  try {
    const backups = await api("GET", "/api/backups");
    list.replaceChildren(...(backups.length ? backups.map((b) => {
      const [name, when] = backupLabel(b);
      return h("li", {},
        h("span", { class: "grow" }, name, h("span", { class: "muted" }, when)),
        h("button", { type: "button", onclick: () => restoreBackup(b.name) }, "還原…"),
        h("button", { type: "button", onclick: () => deleteBackup(b.name) }, "刪除"));
    }) : [h("li", { class: "muted" }, "還沒有備份")]));
  } catch (e) { list.replaceChildren(h("li", { class: "error" }, e.message)); }
  await phonesShown;
  restoreScroll();
}

/** 設定裡的「手機」：已配對的手機（可移除）與「配對手機」按鈕（要解鎖；產生 6 位數配對碼，5 分鐘有效） */
async function phoneSection(/** @type {HTMLElement} */ box) {
  /** @type {{id:string,name:string,created_at:number,last_used_at:number|null}[]} */
  let devices = [];
  try {
    devices = await api("GET", "/api/phone/devices");
  } catch (e) {
    box.replaceChildren(h("p", { class: "error" }, e.message));
    return;
  }
  const code = h("div", {});
  const pair = async () => {
    try {
      const r = await api("POST", "/api/phone/pair");
      code.replaceChildren(
        h("p", {}, "配對碼：", h("strong", { class: "pair-code" }, r.code), h("span", { class: "muted" }, `（${toMinute(r.expires_at)} 前有效）`)),
        h("p", { class: "muted" }, "在手機上開著 Tailscale，用 Safari 開 ", h("code", {}, r.url), "，按「配對這支手機」，輸入上面的配對碼並用 Face ID 建立通行金鑰。"));
    } catch (e) { code.replaceChildren(h("p", { class: "error" }, e.message)); }
  };
  // 跟刪群組、刪備份同一種確認框（紅色確認鈕、焦點在取消；原本是瀏覽器的 confirm()），移除完或取消都回到設定
  const remove = async (/** @type {{id:string,name:string}} */ d) => {
    const back = $("#dlg-body").scrollTop;
    await backToSettings(formDialog("移除手機", [h("p", {}, `移除「${d.name}」？它的登入會立刻失效，要再用得重新配對。`)], async () => {
      await api("DELETE", `/api/phone/devices/${d.id}`);
      toast(`已移除「${d.name}」`);
    }, "移除手機", [], true), back);
  };
  box.replaceChildren(
    h("ul", { class: "backups" }, ...(devices.length ? devices.map((d) => h("li", {},
      h("span", { class: "grow" }, d.name, h("span", { class: "muted" }, ` · 配對於 ${toMinute(d.created_at)}${d.last_used_at ? ` · 最後使用 ${toMinute(d.last_used_at)}` : ""}`)),
      h("button", { type: "button", onclick: () => remove(d) }, "移除"))) : [h("li", { class: "muted" }, "還沒有配對的手機")])),
    h("button", { type: "button", onclick: pair }, "配對手機…"),
    code);
}

/** 成功回傳 true；失敗時留著打好的名稱 */
async function addGroup() {
  const el = /** @type {HTMLInputElement} */ (document.querySelector('#dlg-body [name="new_group"]'));
  try {
    await api("POST", "/api/groups", { name: el.value });
    await loadGroups();
    renderList();
    return true;
  } catch (e) {
    toast(e.message);
    el.focus();
    return false;
  }
}

/** 設定裡的改名（群組、自訂欄位）：跟「新增欄位」同一種框，一個輸入框、先選起原本的名稱（原本跳瀏覽器的 prompt()，
 * 旁邊的「刪除」卻是自家的確認框）。名稱沒變就不送；存不成的原因顯示在框內。存完或取消都回到設定，焦點放回原本那顆「改名」（focusKey） */
async function renameDialog(/** @type {string} */ title, /** @type {string} */ label, /** @type {string} */ current, /** @type {string} */ focusKey, /** @type {(name: string) => Promise<void>} */ save) {
  const back = $("#dlg-body").scrollTop;
  const el = /** @type {HTMLInputElement} */ (input("new_name", current, { maxlength: "30", required: true, autofocus: true }));
  const done = formDialog(title, [field(label, el)], async () => {
    if (el.value.trim() !== current) await save(el.value);
  }, "儲存");
  el.select();
  await backToSettings(done, back, focusKey);
}

function renameGroup(/** @type {Group} */ g) {
  return renameDialog("群組改名", "群組名稱", g.name, `group-rename:${g.id}`, async (name) => {
    await api("PATCH", `/api/groups/${g.id}`, { name });
    await loadGroups();
    renderList();
  });
}

/** 從設定裡刪群組：跟其他危險操作同一種確認框（紅色確認鈕、焦點在取消）。對話框只有一個，確認框換掉設定框，
 * 刪完或取消都回到設定 */
async function deleteGroup(/** @type {Group} */ g) {
  const back = $("#dlg-body").scrollTop;
  const n = [...S.accounts.values()].filter((a) => a.group_id === g.id).length;
  await backToSettings(formDialog("刪除群組", [h("p", {}, `刪除群組「${g.name}」？${n ? `裡面的 ${n} 筆帳號會移回「${groupName(DEFAULT_GROUP)}」。` : ""}`)], async () => {
    await api("DELETE", `/api/groups/${g.id}`);
    await Promise.all([loadGroups(), loadAccounts(false)]);
    renderList();
    toast(`已刪除群組「${g.name}」`);
  }, "刪除群組", [], true), back, `group-delete:${g.id}`);
}

function renameField(/** @type {FieldDef} */ f) {
  return renameDialog("欄位改名", "欄位名稱", f.name, `field-rename:${f.id}`, async (name) => {
    await api("PATCH", `/api/fields/${f.id}`, { name });
    await loadFields();
    renderList();
  });
}

/** 欄位往前（-1）或往後（1）移一格；用欄位 id 找位置，設定頁開著時別處改了順序也不會移到隔壁那一欄 */
async function moveField(/** @type {number} */ id, /** @type {number} */ step) {
  const ids = S.fields.map((f) => f.id);
  const i = ids.indexOf(id);
  if (i < 0 || i + step < 0 || i + step >= ids.length) return;
  [ids[i], ids[i + step]] = [ids[i + step], ids[i]];
  try {
    S.fields = await api("PUT", "/api/fields/order", { ids });
  } catch (e) {
    toast(e.message);
    await loadFields().catch(() => {});
  }
  renderList();
}

/** 刪欄位會清掉所有帳號在這一欄的內容：跟其他危險操作同一種確認框，刪完或取消都回到設定 */
async function deleteField(/** @type {FieldDef} */ f, /** @type {number} */ filled) {
  const back = $("#dlg-body").scrollTop;
  await backToSettings(formDialog("刪除欄位", [h("p", {}, `刪除欄位「${f.name}」？${filled ? `${filled} 個帳號在這一欄填的內容會一起刪掉；要找回只能還原較早的備份。` : "還沒有帳號填過這一欄。"}`)], async () => {
    await api("DELETE", `/api/fields/${f.id}`);
    await Promise.all([loadFields(), loadAccounts(false)]);
    renderList();
    toast(`已刪除欄位「${f.name}」`);
  }, "刪除欄位", [], true), back, `field-delete:${f.id}`);
}

async function deleteBackup(/** @type {string} */ name) {
  const back = $("#dlg-body").scrollTop;
  await backToSettings(formDialog("刪除備份", [h("p", {}, `永久刪除備份「${name}」？無法復原，目前帳號資料不受影響。之後有變更仍會自動備份。`)], async () => {
    await api("DELETE", `/api/backups/${encodeURIComponent(name)}`);
    toast("已刪除備份");
  }, "刪除備份", [], true), back);
}

const RESTORE_FIELDS = {
  nickname: "顯示名稱", nickname_auto: "自動跟隨 Riot ID", riot_id: "Riot ID", login_name: "登入帳號", region: "區服",
  group_id: "群組", group_name: "群組名稱", field_name: "欄位名稱", lifecycle: "狀態", pinned: "置頂", notes: "備註",
  opgg_url: "自訂戰績連結", goal_solo: "單雙目標", goal_flex: "彈性目標", goal_solo_met: "單雙目標達成", goal_flex_met: "彈性目標達成",
  rank_solo: "單雙牌位", rank_flex: "彈性牌位", status: "帳號狀態", session: "快速登入狀態", session_verified_at: "登入確認時間",
  last_used_at: "最近使用", created_at: "建立時間", updated_at: "資料更新時間",
  password: "保存的密碼", login_state: "保存的快速登入", lock_reason: "帳號鎖定原因",
};

function restoreValue(field, value) {
  if (value == null) return field === "lock_reason" ? "未鎖定" : "—";
  if (typeof value === "boolean") return value ? "是" : "否";
  if (field === "lock_reason") return value || "已鎖定（未填原因）";
  if (field === "lifecycle") return LIFECYCLE_ZH[value] ?? value;
  if (field === "session") return { Linked: "已設定", Expired: "已失效" }[value] ?? value;
  if (["rank_solo", "rank_flex"].includes(field)) return `${rankText(value)} · ${value.synced_at ? exact(value.synced_at) : "尚未更新"}`;
  if (["goal_solo", "goal_flex"].includes(field)) return goalText(value);
  if (field === "status") return `${statusSummary(value)} · RP ${num(value.rp)} · 榮譽 ${num(value.honor_level)} · 停權 ${value.banned == null ? "未知" : value.banned ? banRow(value) : "無"} · 排位限制 ${value.ranked_restricted == null ? "未知" : value.ranked_restricted ? "有" : "無"} · 聊天限制 ${value.chat_restricted == null ? "未知" : chatLimitText(value)} · ${value.warnings?.map(warningZh).join("、") || "無行為警告"}${penaltyLines(value).map((l) => ` · ${l}`).join("")} · ${value.synced_at ? exact(value.synced_at) : "尚未更新"}`;
  if (!field.startsWith("custom:") && field.endsWith("_at")) return exact(value);
  return String(value) || "（空白）";
}

function restoreDifferences(changes, label) {
  return h("section", { class: "restore-differences" }, h("h3", {}, label),
    ...changes.map((change) => h("details", { class: "optional" },
      h("summary", {}, `${{added: "會回來", removed: "會消失", changed: "會變更"}[change.action]} · ${change.name}（${change.fields.length} 項）`),
      h("table", { class: "restore-table" },
        h("thead", {}, h("tr", {}, h("th", { scope: "col" }, "欄位"), h("th", { scope: "col" }, "目前"), h("th", { scope: "col" }, "還原後"))),
        h("tbody", {}, ...change.fields.map((f) => h("tr", {},
          h("th", { scope: "row" }, f.field.startsWith("custom:") ? `自訂：${f.field.slice(7)}` : RESTORE_FIELDS[f.field] ?? f.field),
          h("td", {}, restoreValue(f.field, f.before)), h("td", {}, restoreValue(f.field, f.after)))))))));
}

async function restoreBackup(/** @type {string} */ name) {
  let p;
  try {
    p = await api("GET", `/api/backups/${encodeURIComponent(name)}/preview`);
  } catch (e) {
    // 被拒的原因（別台電腦的備份、升級前的舊備份……）是一段要讀完的說明：放在框裡，不用幾秒就消失的 toast
    return void formDialog("還原備份", [h("p", { class: "error", style: "white-space:pre-wrap" }, e.message)], null);
  }
  try {
    // 沒有差異：只說這一句（不寫三個「0 筆」、不叫人展開不存在的差異）。差異清單不列自訂欄位的順序等少數項目，
    // 只差這些的備份還原才有用：所以仍可還原，但不是紅色的危險確認
    const same = !p.details?.length && !p.group_changes?.length && !p.field_changes?.length;
    const body = [h("p", {}, same
      ? `備份有 ${p.in_backup} 筆、目前有 ${p.current} 筆，內容跟目前的資料沒有差異，通常不需要還原（少數不列出的差異，例如自訂欄位的順序，仍會還原）。`
      : `備份有 ${p.in_backup} 筆、目前有 ${p.current} 筆。還原後：${p.added} 筆會回來、${p.removed} 筆會消失、${p.changed} 筆會變回備份時的內容。會先替目前狀態建立快照。`)];
    if (p.details?.length) body.push(restoreDifferences(p.details, "帳號差異"));
    if (p.group_changes?.length) body.push(restoreDifferences(p.group_changes, "群組差異"));
    if (p.field_changes?.length) body.push(restoreDifferences(p.field_changes, "自訂欄位差異"));
    if (!same) body.push(h("p", { class: "muted" }, "展開各筆查看目前與還原後內容。密碼與登入狀態只顯示有無或版本不同，不顯示內容。"));
    // 備份裡解不開的密文（任一份解得開時，其餘的是損毀）：還原時當作沒有
    if (p.damaged?.length) body.push(h("p", {}, `「${p.damaged.join("」、「")}」保存的密碼或快速登入在這份備份裡壞掉了、解不開：還原後當作沒有，要重新設定。`));
    const done = formDialog("還原備份", body, async () => {
      try {
        await api("POST", `/api/backups/${encodeURIComponent(name)}/restore`, { preview_token: p.token });
      } catch (e) {
        if (!e.stale) throw e;
        toast(e.message);
        void restoreBackup(name);
        return;
      }
      await loadAll(true);
      toast("已還原");
    }, same ? "仍要還原" : "還原", [], !same);
    await done;
  } catch (e) { toast(e.message); }
}

function setTheme(/** @type {string} */ t) {
  if (t === "system") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = t;
  try { localStorage.setItem("theme", t); } catch {}
}

// ---- 啟動 ----

function init() {
  try { const t = localStorage.getItem("theme"); if (t && t !== "system") document.documentElement.dataset.theme = t; } catch {}
  const search = /** @type {HTMLInputElement} */ ($("#search"));
  search.addEventListener("input", () => { S.query = search.value.trim(); renderList(); });
  // 搜尋或換檢視時才重新排序；背景更新不搬動列
  search.addEventListener("change", () => loadAll(true));
  $("#clear-search").addEventListener("click", () => { search.value = ""; S.query = ""; renderList(); search.focus(); });
  for (const b of document.querySelectorAll(".views button")) {
    b.addEventListener("click", () => {
      S.view = /** @type {HTMLElement} */ (b).dataset.view ?? "active";
      for (const x of document.querySelectorAll(".views button")) x.setAttribute("aria-pressed", String(x === b));
      loadAll(true);
    });
  }
  $("#add").addEventListener("click", () => addFromRiotDialog());
  // 匯入原本藏在頁首的「⋯」裡（另外兩項是 GitHub 連結，搬到設定的「關於」）：它跟新增帳號是同一類的事，直接放在旁邊
  $("#import").addEventListener("click", () => importDialog());
  $("#settings").addEventListener("click", () => settingsDialog());
  $("#empty-add").addEventListener("click", () => addFromRiotDialog());
  $("#empty-import").addEventListener("click", () => importDialog());
  // 鎖頭一開始就畫（含圖示）：尚未授權時讀不到狀態，不能等狀態回來才畫
  renderLock();
  try { if (localStorage.getItem("layout") === "cards") S.layout = "cards"; } catch {}
  try { S.dismissedJob = localStorage.getItem("dismissedJob"); } catch {}
  setInterval(tickCountdowns, 1000);
  try { const g = Number(localStorage.getItem("group")); if (g) S.group = g; } catch {}
  renderLayout();
  for (const b of document.querySelectorAll(".layout button")) {
    const isList = /** @type {HTMLElement} */ (b).dataset.layout === "list";
    b.replaceChildren(icon(isList ? "list" : "grid"), h("span", { class: "layout-label" }, isList ? "清單" : "卡片"));
    b.addEventListener("click", () => {
      const next = /** @type {HTMLElement} */ (b).dataset.layout === "cards" ? "cards" : "list";
      if (next === S.layout) return;
      S.layout = next;
      try { localStorage.setItem("layout", S.layout); } catch {}
      renderLayout();
      // 清單與卡片的列結構不同，要整個重建；編輯中的編輯框（含草稿）先收著再放回去，跟搜尋、換檢視一樣不丟草稿
      for (const li of /** @type {NodeListOf<HTMLElement>} */ ($("#list").querySelectorAll("li[data-id]"))) {
        const id = li.dataset.id ?? "";
        const editor = li.querySelector(".editor");
        if (editor && editorOwner.get(editor) === S.editing.get(id)) stashedEditors.set(id, editor);
      }
      $("#list").replaceChildren();
      renderList();
    });
  }
  $("#lock").addEventListener("click", toggleLock);
  document.addEventListener("visibilitychange", () => { if (!document.hidden) refreshStatus(); });
  setInterval(() => {
    if (document.hidden) return;
    tickAgo();
    // 有到期時間的聊天限制與停權、衰退倒數：時間到了標記要自己變（沒變的列 renderList 會沿用，不重畫）
    if ([...S.accounts.values()].some((a) => a.status.chat_until || a.status.ban_until || a.rank_solo.decay_days || a.rank_flex.decay_days)) renderList();
  }, 60_000);
  loadAll(true);
  connectEvents();
}

init();
