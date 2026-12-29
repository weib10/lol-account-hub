// @ts-check
// 電腦版（app.js）與手機頁（m.js）共用的純常數與函式。
// 兩邊都用相對路徑 `./shared.js` 載入，對應電腦版的 `/shared.js` 與手機頁的 `/m/shared.js`。

/** @typedef {{state:string,tier:string|null,division:string|null,lp:number|null,wins?:number|null,losses?:number|null,decay_days?:number|null,decay_read_at?:number|null}} Rank */
/** @typedef {{kind:"url"|"email",value:string}} FieldAction */

export const TIER_ZH = {
  IRON: "鐵", BRONZE: "銅", SILVER: "銀", GOLD: "金", PLATINUM: "白金",
  EMERALD: "翡翠", DIAMOND: "鑽石", MASTER: "大師", GRANDMASTER: "宗師", CHALLENGER: "菁英",
};

/** 卡片色帶用的牌位色 */
export const TIER_COLOR = {
  IRON: "#7b7b7b", BRONZE: "#a26a42", SILVER: "#9aa7b4", GOLD: "#d4a63a", PLATINUM: "#3ea8a0",
  EMERALD: "#2fa86a", DIAMOND: "#5b8def", MASTER: "#a55fd6", GRANDMASTER: "#d4534a", CHALLENGER: "#e8c45a",
};

/** 完整的 http(s) 網址（有主機名稱、沒有空白）。跟助手的 `web_url`（app.rs）同一套規則：新增與編輯都用它 */
export function webUrl(/** @type {string} */ s) {
  const m = /^https?:\/\/(.*)$/is.exec(s);
  if (!m || /\s/.test(s)) return false;
  const authority = m[1].split(/[/?#]/)[0];
  if (authority.includes("@")) return false;
  let host = authority;
  const port = /^(.*):(\d*)$/s.exec(host);
  if (port) host = port[1];
  return host.length > 0 && !/[\\\u0000-\u001f\u007f-\u009f]/.test(host);
}

/** 自訂欄位的值去掉前後空白後整個是網址（同 webUrl）或信箱地址，就回傳要給的按鈕（U42）；有換行、或只是其中一段文字的不算。
 * 信箱只認一般寫法（英數與 . _ % + -，結尾是兩個以上英文字母）：寧可沒按鈕自己複製，也不要按鈕複製到「Gmail:」或標點 */
export function fieldAction(/** @type {string|undefined} */ value) {
  const v = (value ?? "").trim();
  if (webUrl(v)) return { kind: /** @type {const} */ ("url"), value: v };
  if (/^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$/.test(v)) return { kind: /** @type {const} */ ("email"), value: v };
  return null;
}

/** 讀取日期「12/10」；不是今年讀的加上年份「2025/12/10」，一年前的資料才不會看起來像這幾天讀的 */
export function readDay(/** @type {number} */ ms, now = Date.now()) {
  const d = new Date(ms);
  const md = `${d.getMonth() + 1}/${String(d.getDate()).padStart(2, "0")}`;
  return d.getFullYear() === new Date(now).getFullYear() ? md : `${d.getFullYear()}/${md}`;
}

/** 這一季的勝敗與勝率（「4勝 3負 57%」）：有牌位、讀到過勝敗、而且打過才有，其餘是空字串 */
export function recordText(/** @type {Rank|null|undefined} */ r) {
  if (!r || r.state !== "Ranked" || r.wins == null || r.losses == null) return "";
  const games = r.wins + r.losses;
  return games ? `${r.wins}勝 ${r.losses}負 ${Math.round((r.wins * 100) / games)}%` : "";
}

/** 停權的標記：「永久停權」「停權到 12/31」。沒停權、或期限已經過了是空字串；只知道有停權、不知道到何時是 null（呼叫端寫哪天讀到的）
 * @returns {string|null} */
export function banText(/** @type {{banned?:boolean|null,ban_until?:number|null,ban_permanent?:boolean}} */ s, now = Date.now()) {
  if (!s.banned) return "";
  if (s.ban_permanent) return "永久停權";
  if (!s.ban_until) return null;
  return s.ban_until > now ? `停權到 ${readDay(s.ban_until, now)}` : "";
}

/** 積分衰退：還有幾天開始扣分。只有登入時讀得到，之後一天減一，所以是估計；0 天時分成讀到的（在扣了）跟推算的（可能在扣）
 * @returns {{days:number,text:string}|null} */
export function decayText(/** @type {Rank|null|undefined} */ r, now = Date.now()) {
  if (!r || r.state !== "Ranked" || r.decay_days == null || !r.decay_read_at) return null;
  const days = Math.max(0, r.decay_days - Math.max(0, Math.floor((now - r.decay_read_at) / 86_400_000)));
  return { days, text: days ? `約 ${days} 天後開始扣分` : r.decay_days ? "可能已開始扣分" : "正在扣分" };
}

/** 牌位文字：還沒讀過牌位（尚未取得）跟讀到沒有牌位（未定級）分開 */
export function rankText(/** @type {Rank|null|undefined} */ r) {
  if (!r || r.state === "NotFetched") return "尚未取得";
  if (r.state === "Unranked" || !r.tier) return "未定級";
  return `${TIER_ZH[r.tier] ?? r.tier}${r.division ? " " + r.division : ""} · ${r.lp ?? 0} LP`;
}
