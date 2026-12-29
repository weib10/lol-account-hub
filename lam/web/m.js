// @ts-check
// 手機頁（經 Tailscale 開）：看帳號、看帳密、改備註與自訂欄位。
// 看帳密每次都用通行金鑰（Face ID）再驗一次；密碼只在畫面上留 30 秒。
import { TIER_ZH, TIER_COLOR, fieldAction, rankText, recordText, readDay, banText, decayText } from "./shared.js";

/** @typedef {{state:string,tier:string|null,division:string|null,lp:number|null,wins?:number|null,losses?:number|null,decay_days?:number|null,decay_read_at?:number|null,synced_at?:number|null}} Rank */
/** @typedef {{level?:number|null,blue_essence?:number|null,champions?:number|null,skins?:number|null,banned?:boolean|null,ban_until?:number|null,ban_permanent?:boolean,chat_restricted?:boolean|null,ranked_restricted?:boolean|null,chat_until?:number|null,chat_games?:number|null,synced_at?:number|null,read_at?:{banned?:number|null,chat_restricted?:number|null,ranked_restricted?:number|null}}} Status */
/** @typedef {{id:string,nickname:string,riot_id:string|null,region:string|null,has_login_name:boolean,has_password:boolean,group_id:number,lifecycle:string,pinned:boolean,locked:boolean,notes:string,custom_fields:Record<string,string>,rank_solo:Rank,rank_flex:Rank,status:Status,last_used_at:number|null,created_at:number}} Account */
/** @typedef {{id:number,name:string}} Named */
/** @typedef {{login_name:string|null,password:string|null,timer:number,until:number,el:HTMLElement|null}} Revealed */

const TABS = [["active", "使用中"], ["archived", "封存"]];
/** 密碼留在畫面上的秒數 */
const REVEAL_SECONDS = 30;

const S = {
  /** @type {Account[]} */ accounts: [],
  /** @type {Named[]} */ fields: [],
  /** @type {Named[]} */ groups: [],
  tab: "active",
  query: "",
  /** 正在編輯的「帳號 id:欄位」 */ editing: "",
  /** 開始編輯時的原值：儲存時拿它比對，別處在這中間改過就不蓋掉 */ base: "",
  /** 編輯中還沒儲存的文字：畫面重畫（搜尋、切分頁、帳密自動隱藏）時放回編輯框，不丟掉 */ draft: "",
  /** 剛開始編輯：下一次畫出編輯框時把游標放進去（之後的重畫不搶搜尋框的游標） */ focusEdit: false,
  /** 儲存時發現別處剛改過：別處存的值（編輯框保留手機打的字，旁邊顯示這個讓人對照） */
  /** @type {string|null} */ conflict: null,
  /** 帳號 id → 顯示中的帳密、到時自動隱藏的計時器、隱藏的時刻、畫面上倒數的那個元素 */
  /** @type {Map<string,Revealed>} */ revealed: new Map(),
};

class HttpError extends Error {
  constructor(/** @type {number} */ status, /** @type {string} */ message) { super(message); this.status = status; }
}

/** 寫入要帶 X-LAM（guard 用來擋跨站表單）；回應不是 2xx 就丟出伺服器給的訊息 */
async function api(/** @type {string} */ method, /** @type {string} */ path, /** @type {any} */ body = undefined) {
  /** @type {Record<string,string>} */
  const headers = {};
  if (method !== "GET") headers["x-lam"] = "1";
  if (body !== undefined) headers["content-type"] = "application/json";
  const res = await fetch(path, { method, headers, body: body === undefined ? undefined : JSON.stringify(body), credentials: "same-origin" });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new HttpError(res.status, data.error ?? `錯誤 ${res.status}`);
  return data;
}

/** 建立元素：屬性以 on 開頭的當事件，其餘當屬性；子元素可以是字串、元素、null */
function h(/** @type {string} */ tag, /** @type {Record<string,any>} */ attrs = {}, /** @type {any[]} */ ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (v === true) el.setAttribute(k, "");
    else if (v !== false && v != null) el.setAttribute(k, String(v));
  }
  for (const c of children.flat()) if (c != null && c !== false) el.append(c);
  return el;
}

let toastTimer = 0;
function toast(/** @type {string} */ msg) {
  const el = /** @type {HTMLElement} */ (document.getElementById("toast"));
  el.textContent = msg;
  el.classList.add("show");
  clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => el.classList.remove("show"), 3000);
}

const main = () => /** @type {HTMLElement} */ (document.getElementById("main"));

// ---- 通行金鑰 ----

function toB64url(/** @type {ArrayBuffer} */ buf) {
  let s = "";
  for (const b of new Uint8Array(buf)) s += String.fromCharCode(b);
  return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function fromB64url(/** @type {string} */ s) {
  const bin = atob(s.replace(/-/g, "+").replace(/_/g, "/"));
  return Uint8Array.from(bin, (c) => c.charCodeAt(0));
}

/** 用通行金鑰簽一次（Face ID）。`purpose`：session／reveal */
async function assertion(/** @type {string} */ purpose, /** @type {string|null} */ accountId = null) {
  const c = await api("POST", "/m/api/challenge", accountId ? { purpose, account_id: accountId } : { purpose });
  const cred = /** @type {PublicKeyCredential|null} */ (await navigator.credentials.get({
    publicKey: { challenge: fromB64url(c.challenge), rpId: c.rp_id, userVerification: "required", timeout: 60000 },
  }));
  if (!cred) throw new Error("沒有完成驗證");
  const r = /** @type {AuthenticatorAssertionResponse} */ (cred.response);
  return {
    credential_id: toB64url(cred.rawId),
    authenticator_data: toB64url(r.authenticatorData),
    client_data_json: toB64url(r.clientDataJSON),
    signature: toB64url(r.signature),
  };
}

/** 使用者取消 Face ID 時瀏覽器丟 NotAllowedError：不算錯誤，安靜地回到原畫面 */
function failed(/** @type {any} */ e) {
  if (e?.name === "NotAllowedError" || e?.name === "AbortError") return toast("已取消");
  if (e instanceof HttpError && e.status === 401) return showLogin();
  toast(e?.message ?? String(e));
}

// ---- 登入與配對 ----

function showLogin(/** @type {string} */ note = "") {
  S.revealed.forEach((r) => clearTimeout(r.timer));
  S.revealed.clear();
  stopIdleTicker();
  showRefresh(false);
  main().replaceChildren(
    h("div", { class: "panel" },
      h("p", {}, "用這支手機的 Face ID（或指紋）登入。"),
      note ? h("p", { class: "error" }, note) : null,
      h("button", { class: "primary", onclick: login }, "用 Face ID 登入")),
    h("div", { class: "panel" },
      h("p", { class: "muted" }, "第一次用：在電腦的「設定 → 手機」按「配對手機」，把畫面上的 6 位數配對碼填在這裡。"),
      h("div", { class: "form-field" },
        h("label", { for: "pair-code" }, "配對碼"),
        // 重新打字就收掉上一次的錯誤
        h("input", { id: "pair-code", inputmode: "numeric", autocomplete: "one-time-code", maxlength: "6", placeholder: "6 位數字", "aria-describedby": "pair-error", oninput: () => pairError("") }),
        h("p", { id: "pair-error", class: "error", role: "alert" })),
      h("div", { class: "form-field" },
        h("label", { for: "pair-name" }, "手機名稱"),
        h("input", { id: "pair-name", maxlength: "40", placeholder: "例如 iPhone" })),
      h("button", { onclick: pair }, "配對這支手機")));
}

/** 配對碼格式不對：寫在配對碼欄位下面（鍵盤開著也看得到），不用畫面最底的 toast。空字串是收掉 */
function pairError(/** @type {string} */ msg) {
  const el = document.getElementById("pair-error");
  if (el) el.textContent = msg;
  const code = document.getElementById("pair-code");
  if (msg) code?.setAttribute("aria-invalid", "true");
  else code?.removeAttribute("aria-invalid");
}

async function login() {
  try {
    await api("POST", "/m/api/session", { assertion: await assertion("session") });
    await load();
  } catch (e) { failed(e); }
}

async function pair() {
  const code = /** @type {HTMLInputElement} */ (document.getElementById("pair-code")).value.trim();
  const name = /** @type {HTMLInputElement} */ (document.getElementById("pair-name")).value.trim() || "手機";
  if (!/^\d{6}$/.test(code)) return pairError("配對碼是 6 位數字");
  try {
    const o = await api("POST", "/m/api/pair/options", { code });
    const cred = /** @type {PublicKeyCredential|null} */ (await navigator.credentials.create({
      publicKey: {
        challenge: fromB64url(o.challenge),
        rp: { id: o.rp_id, name: "帳號管理" },
        user: { id: fromB64url(o.user_id), name, displayName: name },
        pubKeyCredParams: [{ type: "public-key", alg: -7 }],
        authenticatorSelection: { residentKey: "required", userVerification: "required" },
        attestation: "none",
        timeout: 120000,
      },
    }));
    if (!cred) throw new Error("沒有建立通行金鑰");
    const r = /** @type {AuthenticatorAttestationResponse} */ (cred.response);
    const key = r.getPublicKey();
    if (!key) throw new Error("這個瀏覽器拿不到通行金鑰的公鑰，請改用 Safari 或 Chrome");
    await api("POST", "/m/api/pair", { code, name, credential: {
      credential_id: toB64url(cred.rawId),
      public_key: toB64url(key),
      authenticator_data: toB64url(r.getAuthenticatorData()),
      client_data_json: toB64url(r.clientDataJSON),
    } });
    toast("配對完成");
    await load();
  } catch (e) { failed(e); }
}

// ---- 清單 ----

/** 重新抓清單並重畫。回傳有沒有抓到（沒抓到時畫面已經換成登入頁或錯誤訊息，呼叫的人不要再重畫清單） */
async function load() {
  try {
    const d = await api("GET", "/m/api/accounts");
    S.accounts = d.accounts;
    S.fields = d.fields;
    S.groups = d.groups;
    render();
    return true;
  } catch (e) {
    if (e instanceof HttpError && e.status === 401) showLogin();
    else {
      // 連不上之類：留著頁首的「重新整理」讓人再試一次
      showRefresh(true);
      main().replaceChildren(h("p", { class: "error" }, e.message));
    }
    return false;
  }
}

/** 頁首的「重新整理」：登入頁上沒有清單可以整理，收起來 */
function showRefresh(/** @type {boolean} */ on) {
  const b = document.getElementById("refresh");
  if (b) b.hidden = !on;
}

async function refresh() {
  if (await load()) toast("已重新整理");
}

function inTab(/** @type {Account} */ a) {
  return S.tab === "archived" ? a.lifecycle === "Archived" : a.lifecycle !== "Archived";
}

function matches(/** @type {Account} */ a) {
  const q = S.query.trim().toLowerCase();
  if (!q) return true;
  const fields = Object.values(a.custom_fields ?? {});
  return [a.nickname, a.riot_id, a.notes, ...fields].some((v) => (v ?? "").toLowerCase().includes(q));
}

/** 「11/08」 */
function monthDay(/** @type {number} */ ms) {
  const d = new Date(ms);
  return `${d.getMonth() + 1}/${String(d.getDate()).padStart(2, "0")}`;
}

/** 上次讀到的停權與限制，照電腦版 penaltyFlags 的規則與寫法（過去式「11/08 讀到停權」：是那次登入時讀到的，不推測現在還在不在；
 * 聊天限制有到期時間就寫到哪天、過了就不標，按場數算的寫剩幾場）。手機上併成一個標記，沒有就是空字串 */
function penaltyText(/** @type {Status|undefined} */ s) {
  if (!s) return "";
  // 某一項上次讀到的日期：完全沒有各自時間的舊資料才用整份的讀取時間
  const own = s.read_at ? Object.values(s.read_at).some((v) => v != null) : false;
  const read = (/** @type {"banned"|"chat_restricted"|"ranked_restricted"} */ key, /** @type {string} */ what) => {
    const at = own ? s.read_at?.[key] : s.synced_at;
    return `${at ? monthDay(at) : ""} 讀到${what}`.trim();
  };
  const flags = [];
  const ban = banText(s);
  if (ban !== "") flags.push(ban ?? read("banned", "停權"));
  if (s.ranked_restricted) flags.push(read("ranked_restricted", "排位限制"));
  if (s.chat_restricted) {
    const until = s.chat_until && s.chat_until > Date.now() ? s.chat_until : null;
    if (until) flags.push(`聊天限制到 ${monthDay(until)}`);
    else if (s.chat_games) flags.push(read("chat_restricted", `聊天限制（剩 ${s.chat_games} 場）`));
    else if (!s.chat_until) flags.push(read("chat_restricted", "聊天限制"));
  }
  return flags.join("、");
}

/** 數字加千分位；沒讀到的寫「?」（跟電腦版同一種寫法） */
const num = (/** @type {number|null|undefined} */ n) => (n == null ? "?" : n.toLocaleString("zh-TW"));

/** 牌位小徽章（跟電腦版同一套圖，從 /m/crests/ 拿）；文字就在旁邊，所以對報讀器隱藏 */
function crest(/** @type {Rank|undefined} */ r) {
  const tier = r?.state === "Ranked" && r.tier && Object.hasOwn(TIER_ZH, r.tier) ? r.tier.toLowerCase() : "unranked";
  return h("img", { class: `crest${!r || r.state === "NotFetched" ? " unknown" : ""}`, src: `crests/${tier}.svg`, alt: "", "aria-hidden": "true" });
}

/** 單雙、彈性各一行：徽章、牌位，有打過就接本季勝敗與勝率，後面寫是哪天讀的（從別的帳號查到的沒有敗場，也照樣寫；跟牌位一起讀，不是下面那行狀態的日期；
 * 換季後還沒重新登入的號，看得出那是舊的）。兩個都還沒讀過只寫一行小字（電腦版也是） */
function rankLines(/** @type {Account} */ a) {
  if (a.rank_solo?.state === "NotFetched" && a.rank_flex?.state === "NotFetched") return h("div", { class: "muted" }, "牌位尚未取得");
  const line = (/** @type {string} */ label, /** @type {Rank} */ r) => {
    const day = r?.state === "Ranked" && r.synced_at ? `${readDay(r.synced_at)} 讀取` : "";
    const record = [recordText(r), day].filter(Boolean).join(" · ");
    return h("div", { class: "rank-part" }, crest(r), `${label} ${rankText(r)}`, record ? h("span", { class: "record" }, record) : null);
  };
  return h("div", { class: "ranks" }, line("單雙", a.rank_solo), line("彈性", a.rank_flex));
}

/** 等級、英雄、造型、藍粉：這個帳號上次登入時讀到的（電腦版卡片上的那四格），還沒讀過就不畫 */
function statusLine(/** @type {Account} */ a) {
  const s = a.status;
  if (!s?.synced_at) return null;
  return h("div", { class: "stats" },
    ...[["Lv", s.level], ["英雄", s.champions], ["造型", s.skins], ["藍粉", s.blue_essence]].map(([k, v]) =>
      h("span", { class: "stat" }, h("span", { class: "label" }, String(k)), num(/** @type {number|null|undefined} */ (v)))),
    h("span", { class: "stat muted" }, `${readDay(s.synced_at)} 讀取`));
}

function render() {
  // 跟電腦版同一個順序（助手的 sort_default）：置頂的在前，其餘按最近活動（用過的看最近使用，沒用過的看建立時間）
  const recent = (/** @type {Account} */ a) => a.last_used_at ?? a.created_at ?? 0;
  const list = S.accounts.filter((a) => inTab(a) && matches(a))
    .sort((a, b) => Number(!!b.pinned) - Number(!!a.pinned) || recent(b) - recent(a) || (b.created_at ?? 0) - (a.created_at ?? 0));
  showRefresh(true);
  const search = /** @type {HTMLInputElement} */ (h("input", { type: "search", placeholder: "搜尋帳號、備註、自訂欄位", value: S.query }));
  search.addEventListener("input", () => {
    S.query = search.value;
    const pos = search.selectionStart;
    render();
    const again = /** @type {HTMLInputElement|null} */ (main().querySelector('input[type="search"]'));
    again?.focus();
    if (pos != null) again?.setSelectionRange(pos, pos);
  });
  main().replaceChildren(
    h("div", { class: "tabs" }, ...TABS.map(([id, label]) =>
      h("button", { "aria-pressed": String(S.tab === id), onclick: () => { S.tab = id; render(); } }, label))),
    search,
    ...(list.length ? list.map(card) : [h("p", { class: "muted" }, "沒有符合的帳號")]));
}

function card(/** @type {Account} */ a) {
  const group = S.groups.find((g) => g.id === a.group_id);
  const shown = S.revealed.get(a.id);
  const penalty = penaltyText(a.status);
  const sub = [
    [a.riot_id, a.region].filter(Boolean).join(" · ") || null,
    group && group.id !== 1 ? h("span", { class: "badge" }, group.name) : null,
    // 鎖定只知道有沒有鎖（原因助手不送）：人不在電腦前用手機查看時，看得出這個帳號目前已鎖定／暫停使用
    a.locked ? h("span", { class: "badge warn" }, "已鎖定") : null,
    penalty ? h("span", { class: "badge bad" }, penalty) : null,
    ...[["單雙", decayText(a.rank_solo)], ["彈性", decayText(a.rank_flex)]].map(([name, d]) => {
      const decay = /** @type {ReturnType<typeof decayText>} */ (d);
      return decay && h("span", { class: `badge${decay.days ? decay.days <= 3 ? " warn" : "" : " bad"}` }, `${name}${decay.text}`);
    }),
  ].filter(Boolean);
  // 備註與自訂欄位：有值的各佔一列；空的收成一行「＋ 備註　＋ 用途」。封存的也留著：封存之後常要補一句備註
  /** @type {[string,string,string][]} */
  const defs = [["notes", "備註", a.notes ?? ""], ...S.fields.map((f) => /** @type {[string,string,string]} */ ([String(f.id), f.name, a.custom_fields?.[String(f.id)] ?? ""]))];
  const filled = defs.filter(([key, , value]) => value || S.editing === `${a.id}:${key}`);
  const empty = defs.filter((d) => !filled.includes(d));
  const el = h("div", { class: "card" },
    // 置頂只顯示：手機上不能改
    h("div", { class: "title" }, a.pinned ? h("span", { class: "pin", role: "img", "aria-label": "置頂" }, "★") : null, a.nickname),
    sub.length ? h("div", { class: "row muted" }, ...sub) : null,
    rankLines(a),
    statusLine(a),
    shown ? secret(a, shown) : null,
    filled.length ? h("div", { class: "fields" }, ...filled.map(([key, label, value]) => editable(a, key, label, value))) : null,
    empty.length ? h("div", { class: "row adds" }, ...empty.map(([key, label]) =>
      h("button", { class: "link", onclick: () => startEdit(`${a.id}:${key}`, "") }, `＋ ${label}`))) : null,
    !shown && (a.has_login_name || a.has_password) ? h("div", { class: "row" }, h("button", { class: "primary", onclick: () => reveal(a) }, "顯示帳密")) : null);
  // 左邊的色條是單雙的牌位色（跟電腦版卡片的色帶同一個）。CSP 擋 style 屬性，用 CSSOM 設
  const tier = a.rank_solo?.state === "Ranked" ? TIER_COLOR[a.rank_solo.tier ?? ""] : null;
  if (tier) el.style.setProperty("--tier", tier);
  return el;
}

/** 帳密還會留在畫面上幾秒 */
function countdownText(/** @type {number} */ until) {
  return `${Math.max(0, Math.ceil((until - Date.now()) / 1000))} 秒後自動隱藏`;
}

let ticker = 0;

/** 每秒只改倒數那個元素的字，不整頁重畫。時間到了還沒被計時器收掉的（頁面被放到背景時計時器會停）在這裡收 */
function tickCountdowns() {
  for (const [id, r] of [...S.revealed]) {
    if (r.until <= Date.now()) hide(id);
    else if (r.el) r.el.textContent = countdownText(r.until);
  }
  stopIdleTicker();
}

function stopIdleTicker() {
  if (S.revealed.size || !ticker) return;
  clearInterval(ticker);
  ticker = 0;
}

function secret(/** @type {Account} */ a, /** @type {Revealed} */ s) {
  // 複製鈕固定在右側：帳號、密碼兩列同一種排法，長密碼在左邊自己折行
  const line = (/** @type {string} */ label, /** @type {string|null} */ value) => h("div", { class: "secret-line" },
    h("div", { class: "secret-text" },
      h("span", { class: "label" }, label),
      value ? h("code", {}, value) : h("span", { class: "muted" }, "沒有存")),
    value ? h("button", { onclick: () => copy(value) }, "複製") : null);
  s.el = h("span", { class: "muted" }, countdownText(s.until));
  return h("div", { class: "secret" },
    line("登入帳號", s.login_name),
    line("密碼", s.password),
    h("div", { class: "secret-line" }, s.el, h("button", { onclick: () => hide(a.id) }, "隱藏")));
}

async function copy(/** @type {string} */ text) {
  try {
    await navigator.clipboard.writeText(text);
    toast("已複製");
  } catch { toast("複製不了，請長按文字複製"); }
}

function hide(/** @type {string} */ id) {
  const r = S.revealed.get(id);
  if (r) clearTimeout(r.timer);
  S.revealed.delete(id);
  stopIdleTicker();
  render();
}

async function reveal(/** @type {Account} */ a) {
  try {
    const r = await api("POST", `/m/api/accounts/${a.id}/reveal`, { assertion: await assertion("reveal", a.id) });
    const old = S.revealed.get(a.id);
    if (old) clearTimeout(old.timer);
    const timer = window.setTimeout(() => hide(a.id), REVEAL_SECONDS * 1000);
    S.revealed.set(a.id, { login_name: r.login_name, password: r.password, timer, until: Date.now() + REVEAL_SECONDS * 1000, el: null });
    if (!ticker) ticker = window.setInterval(tickCountdowns, 1000);
    render();
  } catch (e) { failed(e); }
}

/** 開始編輯「帳號 id:欄位」：記下原值（儲存時拿來比對），下一次畫出編輯框時把游標放進去 */
function startEdit(/** @type {string} */ id, /** @type {string} */ value) {
  S.editing = id;
  S.base = value;
  S.draft = value;
  S.focusEdit = true;
  S.conflict = null;
  render();
}

/** 值旁邊的「開啟」「複製」：整列點了是編輯，按鈕自己吃掉點擊，不往上傳 */
function fieldActionButton(/** @type {{kind:string,value:string}} */ act, /** @type {string} */ label) {
  const stop = (/** @type {Event} */ e) => e.stopPropagation();
  if (act.kind === "url") {
    return h("a", { class: "field-act", href: act.value, target: "_blank", rel: "noopener noreferrer", "aria-label": `開啟「${label}」的連結`, onclick: stop }, "開啟");
  }
  return h("button", { class: "link field-act", "aria-label": `複製「${label}」`, onclick: (/** @type {Event} */ e) => { stop(e); copy(act.value); } }, "複製");
}

/** 備註（key = "notes"）或自訂欄位（key = 欄位 id）：點一下編輯，儲存時帶原值，別處改過就不蓋掉。
 * 手機上要按「儲存」才存（電腦版點別處會自動存）：手機上捲動、切 App 都會失焦，自動存容易存到打到一半的字 */
function editable(/** @type {Account} */ a, /** @type {string} */ key, /** @type {string} */ label, /** @type {string} */ value) {
  const id = `${a.id}:${key}`;
  if (S.editing !== id) {
    const act = key === "notes" ? null : fieldAction(value);
    return h("div", { class: "field", onclick: () => startEdit(id, value) },
      h("span", { class: "label" }, label),
      act ? h("span", { class: "value has-act" }, h("span", {}, value), fieldActionButton(act, label)) : h("span", { class: "value" }, value));
  }
  const box = /** @type {HTMLTextAreaElement} */ (h(key === "notes" ? "textarea" : "input", {}));
  box.value = S.draft;
  box.addEventListener("input", () => { S.draft = box.value; });
  if (S.focusEdit) {
    S.focusEdit = false;
    queueMicrotask(() => box.focus());
  }
  const save = async () => {
    const body = key === "notes"
      ? { notes: box.value, expect: { notes: S.base } }
      : { custom_fields: { [key]: box.value }, expect: { custom_fields: { [key]: S.base } } };
    try {
      await api("PATCH", `/m/api/accounts/${a.id}`, body);
      S.editing = "";
      S.conflict = null;
      await load();
    } catch (e) {
      if (!(e instanceof HttpError && e.status === 409)) return failed(e);
      // 別處剛改過：重新載入，手機打的字留在編輯框，旁邊列出別處存的值；再按儲存就以它為原值。
      // 欄位旁那句就是說明，不再另外跳 toast 講同一件事
      if (!(await load())) return;
      const fresh = S.accounts.find((x) => x.id === a.id);
      const fieldGone = key !== "notes" && !S.fields.some((f) => String(f.id) === key);
      if (!fresh || fieldGone) {
        // 整筆或這個自訂欄位在別處被刪了：編輯框沒有地方放，收掉並說明原因（這時畫面上沒有欄位旁那句）
        S.editing = "";
        S.conflict = null;
        render();
        toast(e.message);
        return;
      }
      const saved = key === "notes" ? fresh.notes ?? "" : fresh.custom_fields?.[key] ?? "";
      // 存的值跟送出去比對的一樣：不是這一欄在別處被改掉（目前改備註與自訂欄位只會遇到那一種 409），照實顯示助手的訊息
      if (saved === S.base) return toast(e.message);
      S.base = saved;
      S.conflict = saved;
      render();
    }
  };
  return h("div", { class: "field editing" },
    h("span", { class: "label" }, label),
    S.conflict != null ? h("p", { class: "error" }, `別處剛改過，目前存的是：${S.conflict || "（空白）"}`) : null,
    box,
    h("div", { class: "row" },
      h("button", { class: "primary", onclick: save }, "儲存"),
      h("button", { onclick: () => { S.editing = ""; S.conflict = null; render(); } }, "取消")));
}

// 舊版 iOS Safari 要頁面上有觸控事件的監聽，按鈕的 :active 樣式（按下去暗一階）才會生效
document.addEventListener?.("touchstart", () => {}, { passive: true });
document.getElementById("refresh")?.addEventListener("click", refresh);
// 頁面被放到背景會凍結計時器，喚醒時每秒的 tick 要等下一秒才跑：回到前景先補收過期的帳密，明文不多留一下
document.addEventListener?.("visibilitychange", () => { if (document.visibilityState !== "hidden") tickCountdowns(); });
window.addEventListener?.("pageshow", () => tickCountdowns());

load();
