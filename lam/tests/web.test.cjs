// Run the real browser script with controlled HTTP responses; no third-party dependencies.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

// 僅替換瀏覽器 DOM 邊界；表格、列仍由正式 h / renderList 建立。這是夠用就好的小 DOM：
// 節點樹（插入、搬動、移除）、屬性、簡單的選擇器，以及「有焦點的節點離開文件就失焦」（瀏覽器的行為，清單沿用節點要防的就是它）。
const camel = (s) => s.replace(/-([a-z])/g, (_, c) => c.toUpperCase());
const kebab = (s) => s.replace(/[A-Z]/g, (c) => `-${c.toLowerCase()}`);

class DomNode {
  constructor() { this.parentNode = null; }
  get siblings() { return this.parentNode ? this.parentNode.children : []; }
  get nextSibling() { const s = this.siblings; return s[s.indexOf(this) + 1] ?? null; }
  get previousSibling() { const s = this.siblings; return s[s.indexOf(this) - 1] ?? null; }
  get parentElement() { return this.parentNode; }
  get isConnected() { let n = this; while (n.parentNode) n = n.parentNode; return n.root === true; }
  contains(n) { return n === this; }
  remove() { this.parentNode?.removeChild(this); }
}

class DomText extends DomNode {
  constructor(data) { super(); this.nodeType = 3; this.nodeName = "#text"; this.data = String(data); }
  get nodeValue() { return this.data; }
  set nodeValue(v) { this.data = String(v); }
  get textContent() { return this.data; }
  toString() { return this.data; }
}

class DomElement extends DomNode {
  constructor(tagName, doc) {
    super();
    this.tagName = tagName; this.nodeName = tagName.toUpperCase(); this.nodeType = 1; this.doc = doc;
    this.children = []; this.attributes = {}; this.listeners = {}; this.dataset = {}; this.style = { cssText: "" };
    const classes = () => (this.className ?? "").split(" ").filter(Boolean);
    this.classList = {
      contains: (name) => classes().includes(name),
      toggle: (name, on = !classes().includes(name)) => { this.className = (on ? [...classes().filter((c) => c !== name), name] : classes().filter((c) => c !== name)).join(" "); },
    };
  }
  get childNodes() { return this.children; }
  get firstChild() { return this.children[0] ?? null; }
  get previousElementSibling() { const s = this.siblings.filter((c) => c instanceof DomElement); return s[s.indexOf(this) - 1] ?? null; }
  get hidden() { return "hidden" in this.attributes; }
  set hidden(v) { if (v) this.attributes.hidden = ""; else delete this.attributes.hidden; }
  getAttributeNames() {
    return [...Object.keys(this.attributes), ...(this.className ? ["class"] : []), ...(this.getAttribute("style") ? ["style"] : []),
      ...Object.keys(this.dataset).map((k) => `data-${kebab(k)}`)];
  }
  getAttribute(name) {
    if (name === "class") return this.className || null;
    // CSSOM 設的（style.maxHeight 之類）也算有 style 屬性
    if (name === "style") return this.style.cssText || (Object.keys(this.style).length > 1 ? "set-by-cssom" : null);
    if (name.startsWith("data-")) return this.dataset[camel(name.slice(5))] ?? null;
    return this.attributes[name] ?? null;
  }
  hasAttribute(name) { return this.getAttribute(name) !== null; }
  setAttribute(name, value) {
    value = String(value);
    if (name === "class") this.className = value;
    else if (name === "style") this.style.cssText = value;
    else if (name.startsWith("data-")) this.dataset[camel(name.slice(5))] = value;
    else this.attributes[name] = value;
    if (name === "type") this.type = value;
    if (name === "open") this.open = true;
  }
  removeAttribute(name) {
    if (name === "class") this.className = "";
    // 瀏覽器：拿掉 style 屬性，用 CSSOM 設的位置、高度也一起沒了；有高度限制才捲得動的選單，捲動位置就歸零
    else if (name === "style") { this.style = { cssText: "" }; this.scrollTop = 0; }
    else if (name.startsWith("data-")) delete this.dataset[camel(name.slice(5))];
    else delete this.attributes[name];
  }
  // 跟瀏覽器一樣，同一個事件掛幾個就叫幾個（原本後掛的會蓋掉前面的，測試會默默只測到最後一個）
  addEventListener(name, fn) {
    const prev = this.listeners[name];
    this.listeners[name] = prev ? (e) => { prev(e); return fn(e); } : fn;
  }
  adopt(child) { const node = child instanceof DomNode ? child : new DomText(child); node.remove(); node.parentNode = this; return node; }
  append(...children) { for (const c of children) this.children.push(this.adopt(c)); }
  replaceChildren(...children) { for (const c of [...this.children]) this.removeChild(c); this.append(...children); }
  insertBefore(node, ref) {
    if (node === ref) return node;
    this.adopt(node);
    const at = ref ? this.children.indexOf(ref) : -1;
    this.children.splice(at < 0 ? this.children.length : at, 0, node);
    return node;
  }
  removeChild(node) {
    // 瀏覽器：有焦點的節點離開文件，焦點就回到 body
    if (this.doc && node.contains(this.doc.activeElement)) this.doc.activeElement = null;
    this.children.splice(this.children.indexOf(node), 1);
    node.parentNode = null;
    return node;
  }
  contains(n) { return n === this || this.children.some((c) => c.contains(n)); }
  focus() { if (this.doc) this.doc.activeElement = this; }
  getBoundingClientRect() { return { top: 0, bottom: 0, left: 0, right: 0, width: 0, height: 0 }; }
  getClientRects() { return []; }
  scrollIntoView() {}
  get textContent() { return this.children.map((child) => child.textContent ?? String(child)).join(""); }
  set textContent(value) { this.replaceChildren(String(value)); }
  /** 結構比對用的序列化（不是真的 HTML 跳脫） */
  get innerHTML() {
    return this.children.map((c) => {
      if (!(c instanceof DomElement)) return String(c);
      const attrs = Object.entries(c.attributes).map(([k, v]) => ` ${k}="${v}"`).join("");
      const data = Object.entries(c.dataset).map(([k, v]) => ` data-${k}="${v}"`).join("");
      return `<${c.tagName} class="${c.className ?? ""}"${attrs}${data}>${c.innerHTML}</${c.tagName}>`;
    }).join("");
  }
  /** 子孫裡 class 含 name 的元素 */
  findAll(name) {
    return this.children.flatMap((c) => c instanceof DomElement ? [...((c.className ?? "").split(" ").includes(name) ? [c] : []), ...c.findAll(name)] : []);
  }
  descendants() { return this.children.flatMap((c) => c instanceof DomElement ? [c, ...c.descendants()] : []); }
  /** 只認這裡用得到的選擇器：標籤、.class、[屬性]、[屬性="值"]、:scope，子孫與 > ；:not(…) 之類的條件略過 */
  matchesCompound(part, scope) {
    const p = part.replace(/:not\([^)]*\)/g, "");
    if (p === ":scope") return this === scope;
    const tag = /^[a-z]+/i.exec(p)?.[0];
    if (tag && tag.toLowerCase() !== this.tagName.toLowerCase()) return false;
    for (const [, c] of p.matchAll(/\.([\w-]+)/g)) if (!this.classList.contains(c)) return false;
    for (const [, name, , value] of p.matchAll(/\[([\w-]+)(="([^"]*)")?\]/g)) {
      const v = this.getAttribute(name);
      if (v === null || (value !== undefined && v !== value)) return false;
    }
    return true;
  }
  matchesChain(parts, scope) {
    if (!this.matchesCompound(parts.at(-1), scope)) return false;
    if (parts.length === 1) return true;
    const rest = parts.slice(0, -1);
    if (rest.at(-1) === ">") return !!this.parentNode?.matchesChain?.(rest.slice(0, -1), scope);
    for (let n = this.parentNode; n instanceof DomElement; n = n.parentNode) if (n.matchesChain(rest, scope)) return true;
    return false;
  }
  matches(sel) { return sel.split(",").some((s) => this.matchesChain(s.trim().replace(/>/g, " > ").split(/\s+/), null)); }
  querySelectorAll(sel) {
    const chains = sel.split(",").map((s) => s.trim().replace(/>/g, " > ").split(/\s+/));
    return this.descendants().filter((el) => chains.some((c) => el.matchesChain(c, this)));
  }
  querySelector(sel) { return this.querySelectorAll(sel)[0] ?? null; }
}

function loadWebScript(file, context) {
  const shared = fs.readFileSync(path.join(__dirname, "../web/shared.js"), "utf8").replace(/^export\s+/gm, "");
  vm.runInContext(shared, context);
  return fs.readFileSync(path.join(__dirname, "../web", file), "utf8")
    .replace(/^import\s+[\s\S]*?from\s+["']\.\/shared\.js["'];\r?\n?/m, "");
}

function page() {
  const requests = [];
  const timers = [];
  const store = new Map();
  const doc = { activeElement: null };
  // 頁面層級的東西：根元素的 CSS 變數、捲動位置、ResizeObserver、prefers-reduced-motion、window 上的事件
  const rootProps = {};
  doc.documentElement = { scrollHeight: 0, style: { setProperty: (k, v) => { rootProps[k] = v; } } };
  const resizeCallbacks = [];
  const globalListeners = {};
  const media = { reduceMotion: false };
  /** 瀏覽器剪貼簿寫進去的字（自訂欄位的「複製」，U42） */
  const clipboard = [];
  const body = new DomElement("body", doc);
  body.root = true;
  const el = (tag) => { const e = new DomElement(tag, doc); body.append(e); return e; };
  const ids = {
    "#banners": el("div"), "#notices": el("div"), "#add": el("button"), "#import": el("button"), "#settings": el("button"), "#empty-actions": el("div"), "#toast": el("div"), "#list": el("ul"), "#groups": el("div"),
    "#hidden-drafts": el("p"), "#empty": el("div"), "#empty-text": el("p"), "#clear-search": el("button"), "#client-line": el("p"), "#lock": el("button"),
    "#dlg": { open: false },
  };
  Object.assign(doc, {
    addEventListener() {}, createElement: (tag) => new DomElement(tag, doc), createElementNS: (_, tag) => new DomElement(tag, doc),
    querySelector: (sel) => ids[sel] ?? body.querySelector(sel),
    querySelectorAll: (sel) => body.querySelectorAll(sel),
  });
  const context = vm.createContext({
    addEventListener(type, fn) { (globalListeners[type] ??= []).push(fn); },
    matchMedia: (query) => ({ matches: media.reduceMotion && query.includes("reduce") }),
    ResizeObserver: class { constructor(fn) { resizeCallbacks.push(fn); } observe() {} },
    document: doc,
    Node: DomNode,
    Element: DomElement,
    HTMLElement: DomElement,
    HTMLButtonElement: class {},
    CSS: { escape: (value) => value },
    navigator: { clipboard: { writeText: async (text) => { clipboard.push(text); } } },
    // 記下每個計時的長度；照常計時，但不讓測試程序為了等它而不結束
    window: { setTimeout: (fn, ms) => { timers.push(ms); const t = setTimeout(fn, ms); t.unref(); return t; }, clearTimeout },
    localStorage: { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => store.set(k, String(v)), removeItem: (k) => store.delete(k) },
    setTimeout,
    clearTimeout,
    requestAnimationFrame: (fn) => setTimeout(fn, 0),
    cancelAnimationFrame: clearTimeout,
    fetch(url, options) {
      return new Promise((resolve) => requests.push({
        url, method: options.method, body: options.body,
        answer: (body, status = 200) => resolve({ status, ok: status < 400, json: async () => body }),
      }));
    },
  });
  const source = loadWebScript("app.js", context);
  // Initialization requires a full DOM. The account load/save/delete entry points
  // below still execute the production HTTP and state-merge code unchanged.
  vm.runInContext(source.replace(/\ninit\(\);\s*$/, "\n"), context);
  const api = vm.runInContext("({api, loadAccounts, reposition, togglePin, patch, putAccount, dropAccount, restoreDifferences, positionMenu, menuKeys, passwordInput, notesCell, customFieldsCell, visibleFieldCount, collapsePlan, fitRowFields, expandedCustomFields, renderBanners, renderList, renderCard, renderClientLine, viewCounts, elsewhere, tickAgo, toast, moreMenu, actionsCell, gameSettingsLocation, startEditing, stopEditing, penaltyFlags, penaltyLines, restoreValue, fieldAction, rankText, readDay, rowInputs, rowDrawn, TRANSIENT_CLASSES, stashedEditors, editorOwner, startSwitch, toggleLock, refreshStatus, moveField, S})", context);
  return {
    ...api,
    requests,
    clipboard,
    dom: doc,
    ids,
    timers,
    store,
    setNow(ms) { vm.runInContext(`Date.now = () => ${ms}`, context); },
    viewport(width, height) { context.window.innerWidth = width; context.window.innerHeight = height; },
    rootProps,
    reduceMotion(on) { media.reduceMotion = on; },
    /** 底部橫幅量到新的高度（瀏覽器的 ResizeObserver 回呼） */
    dockResized(height) { ids["#banners"].offsetHeight = height; for (const fn of resizeCallbacks) fn(); },
    /** 捲到 scrollY（文件總高 scrollHeight），觸發 window 的 scroll 事件 */
    scrollTo(scrollY, scrollHeight = doc.documentElement.scrollHeight) {
      context.window.scrollY = scrollY; doc.documentElement.scrollHeight = scrollHeight;
      for (const fn of globalListeners.scroll ?? []) fn({ target: doc });
    },
    focus(element) { doc.activeElement = element; },
    answer(method, url, body, occurrence = 0, status = 200) {
      const request = requests.filter((r) => r.method === method && r.url === url)[occurrence];
      assert.ok(request, `No pending ${method} ${url}`);
      requests.splice(requests.indexOf(request), 1)[0].answer(body, status);
    },
    /** 還沒回應的這種請求有幾個 */
    pending: (method, url) => requests.filter((r) => r.method === method && r.url === url).length,
    accounts: () => JSON.parse(vm.runInContext("JSON.stringify([...S.accounts.values()])", context)),
    async load(accounts) {
      const loading = api.loadAccounts(false);
      this.answer("GET", "/api/accounts", accounts);
      await loading;
    },
    /** 清單裡這一筆的列 */
    row(id) { return ids["#list"].children.find((li) => li.dataset.id === id); },
  };
}

test("Space activates the notes button and prevents page scrolling", () => {
  const button = page().notesCell({ id: "synthetic", notes: "合成備註" }).children[0];
  let prevented = false;
  let clicked = false;
  button.listeners.keydown({ key: " ", preventDefault() { prevented = true; }, target: { click() { clicked = true; } } });
  assert.ok(prevented && clicked);
});

// ---- 共用自訂欄位 ----

const FIELDS = [{ id: 1, name: "用途" }, { id: 2, name: "縣市" }, { id: 3, name: "進度" }];
/** 欄位區塊裡每一欄的 [名稱, 顯示的值] */
const shown = (cell) => cell.children[0].children.map((cf) => [cf.children[0].textContent, cf.children[1].textContent]);

test("every account shows every shared field: filled ones first in field order, empty ones as — after", () => {
  const p = page();
  p.S.fields = FIELDS;
  const longValue = "合成長內容".repeat(100);
  const cell = p.customFieldsCell({ id: "synthetic", custom_fields: { 3: longValue, 1: "練習" } }, false);
  assert.deepEqual(shown(cell), [["用途", "練習"], ["進度", longValue], ["縣市", "—"]]);
  assert.equal(cell.children[1].children.at(-1).textContent, "欄位", "adding a field is right on the strip");
  assert.deepEqual(shown(p.customFieldsCell({ id: "other", custom_fields: {} }, false)).map(([n]) => n), ["用途", "縣市", "進度"]);
});

test("the space-based fit shows what fits, at least two", () => {
  const p = page();
  assert.equal(p.visibleFieldCount([20, 40, 60, 80], 65, 2), 3);
  assert.equal(p.visibleFieldCount([20, 40, 60, 80], 10, 2), 2, "never fewer than two");
  assert.equal(p.visibleFieldCount([20], 0, 2), 1, "only one field");
  assert.equal(p.visibleFieldCount([20, 40], 100, 2), 2);
});

// U40：只剩安靜邀請時底下那一行浮著、不佔高度；會出現「還有 N 項」「收合」時它照常佔位，可用高度要先扣掉它再算。
// 原本用上一輪連結的狀態判斷，重畫後第一次（連結預設藏著）不扣，算完連結出現、把這一列撐高一行
test("the foot line floats only when it carries nothing but quiet invitations, and is subtracted before fitting otherwise", () => {
  const p = page();
  const o = { expanded: false, editing: -1, extra: 0, blanks: 0 };
  // 四欄、可用 65、底下那行 20：不扣放得下 3 欄 → 會有「還有 1 項」→ 照常佔位、扣掉重算 → 2 欄
  assert.deepEqual({ ...p.fitRowFields([20, 40, 60, 80], 65, 20, o) }, { fit: 2, float: false });
  // 全放得下、沒有空欄位：底下只剩「＋ 欄位」→ 浮著，不扣
  assert.deepEqual({ ...p.fitRowFields([20, 40], 45, 20, o) }, { fit: 2, float: true });
  // 全放得下、只有空欄位沒畫：「N 欄未填」是安靜的邀請 → 浮著
  assert.deepEqual({ ...p.fitRowFields([20, 40], 45, 20, { ...o, blanks: 1 }) }, { fit: 2, float: true });
  // 展開而且有東西可收：「收合」是要按的連結 → 照常佔位
  assert.equal(p.fitRowFields([20, 40, 60], 100, 20, { ...o, expanded: true, blanks: 1 }).float, false);
  // 收合規則本身
  assert.deepEqual(JSON.parse(JSON.stringify(p.collapsePlan(3, 2, o))), { hide: [false, false, true], show: true, label: "還有 1 項", quiet: false });
  assert.deepEqual(JSON.parse(JSON.stringify(p.collapsePlan(2, 2, { ...o, blanks: 2 }))), { hide: [false, false], show: true, label: "2 欄未填", quiet: true });
  // 正在編輯放不下的那一欄：它留著，改收最後一個放得下的
  assert.deepEqual([...p.collapsePlan(3, 2, { ...o, editing: 2 }).hide], [false, true, false]);
});

// ---- U42：自訂欄位的值整個是網址就「開啟」、是信箱地址就「複製」 ----

/** 電腦與手機共用的判斷案例：[值, 種類或 null] */
const FIELD_ACTION_CASES = [
  ["synthetic@example.com", "email"],
  ["  synthetic@example.com \n", "email"],
  ["https://example.com/inbox?x=1", "url"],
  ["http://example.com", "url"],
  ["  https://example.com  ", "url"],
  ["收信：synthetic@example.com", null],
  ["synthetic@example.com\n備用 other@example.com", null],
  ["https://example.com 備用", null],
  ["javascript:alert(1)", null],
  ["https:///nohost", null],
  ["synthetic@example", null],
  ["name+lam@example.com", "email"],
  ["first.last_1@mail.example.com", "email"],
  ["Gmail:synthetic@example.com", null],
  ["<synthetic@example.com>", null],
  ["synthetic@example.com,", null],
  ["synthetic@example.c", null],
  ["一般文字", null],
  ["", null],
];

test("U42: only a value that is entirely a web address or an email address gets a button", () => {
  const p = page();
  for (const [value, kind] of FIELD_ACTION_CASES) {
    const act = p.fieldAction(value);
    assert.equal(act?.kind ?? null, kind, JSON.stringify(value));
    if (act) assert.equal(act.value, value.trim(), "the trimmed value is what gets opened or copied");
  }
});

test("U42: an email value gets a copy button beside it that copies without starting an edit", async () => {
  const p = page();
  p.S.fields = FIELDS;
  const account = { id: "synthetic", updated_at: 1, custom_fields: { 1: " synthetic@example.com ", 2: "台北市" } };
  await p.load([account]);
  const cell = p.customFieldsCell(account, false);
  const dd = cell.children[0].children.find((cf) => cf.dataset.field === "1").children[1];
  const [value, btn] = dd.children;
  assert.ok(value.className.includes("cf-value"), "the value stays the edit target");
  assert.equal(btn.tagName, "button");
  assert.equal(btn.attributes["aria-label"], "複製「用途」");
  btn.listeners.click({ currentTarget: btn });
  await new Promise((r) => setImmediate(r));
  assert.deepEqual(p.clipboard, ["synthetic@example.com"]);
  assert.ok(btn.classList.contains("copied"), "flashes 已複製 like the account copy buttons");
  assert.equal(p.S.editing.get(account.id), undefined, "copying is not editing");
  assert.ok(!p.requests.some((r) => r.url.includes("/copy")), "not sent through the helper");
  const plain = cell.children[0].children.find((cf) => cf.dataset.field === "2").children[1];
  assert.equal(plain.findAll("cf-act").length, 0, "plain text has no button");
});

test("U42: a web address value gets an open link in a new tab; editing that field hides it", async () => {
  const p = page();
  p.S.fields = FIELDS;
  const account = { id: "synthetic", updated_at: 1, custom_fields: { 1: "https://example.com/inbox" } };
  await p.load([account]);
  const link = p.customFieldsCell(account, false).findAll("cf-act")[0];
  assert.equal(link.tagName, "a");
  assert.equal(link.attributes.href, "https://example.com/inbox");
  assert.equal(link.attributes.target, "_blank");
  assert.equal(link.attributes.rel, "noopener noreferrer");
  p.S.editing.set(account.id, { kind: "custom", field: "1" });
  assert.equal(p.customFieldsCell(account, false).findAll("cf-act").length, 0, "no button while that field is being edited");
});

test("editing one field sends only that field, with the value seen when editing started", async () => {
  const p = page();
  p.S.fields = FIELDS;
  const account = { id: "synthetic", updated_at: 1, custom_fields: { 2: "台北市", 1: "練習" } };
  await p.load([account]);
  p.S.editing.set(account.id, { kind: "custom", field: "2" });
  const cell = p.customFieldsCell(account, false);
  const editor = cell.children[0].children.find((cf) => cf.dataset.field === "2").children[1].querySelector(".editor");
  const ta = editor.children[0];
  assert.equal(ta.value, "台北市");
  ta.value = "台中市";
  ta.listeners.keydown({ key: "Enter", shiftKey: false, ctrlKey: false, isComposing: false, preventDefault() {} });
  const sent = p.requests.find((r) => r.method === "PATCH");
  assert.equal(sent.url, "/api/accounts/synthetic");
  assert.deepEqual(JSON.parse(sent.body), { custom_fields: { 2: "台中市" }, expect: { custom_fields: { 2: "台北市" } } });
});

test("switching from an edited note to another field saves the note instead of asking to discard it (G9-1)", async () => {
  const p = page();
  const account = { id: "synthetic", nickname: "合成", updated_at: 1, notes: "舊備註", custom_fields: {} };
  await p.load([account]);
  const edit = { kind: "notes" };
  p.S.editing.set(account.id, edit);
  const box = p.notesCell(account).querySelector(".editor");
  const ta = box.children[0];
  ta.value = "新備註";
  p.ids[`li[data-id="${account.id}"] .editor`] = box;
  const switching = p.startEditing(account, "goal", "goal_solo").catch((e) => e);
  await new Promise((r) => setImmediate(r));
  const sent = p.requests.find((r) => r.method === "PATCH");
  assert.ok(sent, "the note is saved, no discard prompt");
  assert.deepEqual(JSON.parse(sent.body), { notes: "新備註", expect: { notes: "舊備註" } });
  p.answer("PATCH", "/api/accounts/synthetic", { ...account, notes: "新備註", updated_at: 2 });
  await switching;
  assert.deepEqual(JSON.parse(JSON.stringify(p.S.editing.get(account.id))), { kind: "goal", field: "goal_solo" }, "now editing the goal");
});

test("penalty chips say when each restriction was last read, in the past tense", () => {
  const p = page();
  const day = (m, d) => new Date(2026, m - 1, d, 12).getTime();
  const status = { banned: false, ranked_restricted: true, chat_restricted: true, synced_at: day(11, 9),
    read_at: { banned: day(11, 9), ranked_restricted: day(11, 8), chat_restricted: day(11, 9), warnings: day(11, 9) } };
  const flags = p.penaltyFlags(status);
  assert.deepEqual([...flags], ["11/08 讀到排位限制", "11/09 讀到聊天限制"]);
  // 舊資料沒有各自的時間：用整份的讀取時間
  assert.deepEqual([...p.penaltyFlags({ banned: true, synced_at: day(10, 30) })], ["10/30 讀到停權"]);
});

test("a ban says until when, forever, or only when it was read; one that ended drops off", async () => {
  const p = page();
  const now = Date.now(), end = now + 3 * 86_400_000;
  const base = { banned: true, synced_at: now, read_at: { banned: now } };
  const d = new Date(end), md = `${d.getMonth() + 1}/${String(d.getDate()).padStart(2, "0")}`;
  const day = d.getFullYear() === new Date(now).getFullYear() ? md : `${d.getFullYear()}/${md}`;
  assert.deepEqual([...p.penaltyFlags({ ...base, ban_until: end })], [`停權到 ${day}`]);
  assert.deepEqual([...p.penaltyFlags({ ...base, ban_permanent: true })], ["永久停權"]);
  assert.deepEqual([...p.penaltyFlags({ ...base, ban_until: now - 1000 })], [], "over");
  assert.match(p.penaltyFlags(base)[0], /讀到停權$/);
  assert.match(p.restoreValue("status", { ...base, ban_until: end }), /停權 有，到 /);
  const at = new Date(2026, 10, 15, 12, 0, 0).getTime();
  const { rows } = await statusRows(at, { banned: true, ban_until: at + 86_400_000 });
  assert.deepEqual([rows["停權"].v, rows["停權"].bad], ["有，到 2026/11/16 12:00", true]);
});

test("ban and decay badges change on an open page when their time comes, with no new data", async () => {
  const now = Date.now(), day = 86_400_000;
  const p = await listed([
    acct("A", { status: { synced_at: now, last_error: null, banned: true, ban_until: now + 60_000, read_at: { banned: now } } }),
    acct("B", { rank_solo: { ...rank(), state: "Ranked", tier: "DIAMOND", division: "I", lp: 1, decay_days: 9, decay_read_at: now } }),
  ]);
  assert.match(p.row("A").textContent, /停權到/);
  assert.match(p.row("B").textContent, /約 9 天後/);
  p.setNow(now + day + 1000);
  p.renderList();
  assert.doesNotMatch(p.row("A").textContent, /停權到/);
  assert.match(p.row("B").textContent, /約 8 天後/);
});

test("the decay countdown drops a day at a time and says when it is only a guess", async () => {
  const { decayText } = await import("../web/shared.js");
  const now = Date.now(), day = 86_400_000;
  const r = (decay_days, ago = 0) => ({ state: "Ranked", tier: "DIAMOND", division: "I", lp: 1, decay_days, decay_read_at: now - ago });
  assert.deepEqual(decayText(r(9, 2.5 * day), now), { days: 7, text: "約 7 天後開始扣分" });
  assert.equal(decayText(r(0), now).text, "正在扣分");
  assert.equal(decayText(r(2, 5 * day), now).text, "可能已開始扣分");
  assert.equal(decayText({ ...r(9), decay_days: null }, now), null);
  assert.equal(decayText({ state: "Unranked", tier: null, division: null, lp: null }, now), null);
});

test("a chat restriction with an end time says until when, and drops off once that time has passed", () => {
  const p = page();
  const md = (ms) => { const d = new Date(ms); return `${d.getMonth() + 1}/${String(d.getDate()).padStart(2, "0")}`; };
  const soon = Date.now() + 3 * 86_400_000, past = Date.now() - 86_400_000;
  const base = { chat_restricted: true, synced_at: past, read_at: { chat_restricted: past } };
  assert.deepEqual([...p.penaltyFlags({ ...base, chat_until: soon })], [`聊天限制到 ${md(soon)}`]);
  assert.deepEqual([...p.penaltyFlags({ ...base, chat_until: past })], [], "the time is over: certainly lifted");
  assert.deepEqual([...p.penaltyFlags({ ...base, chat_games: 5 })], [`${md(past)} 讀到聊天限制（剩 5 場）`]);
  assert.deepEqual([...p.penaltyFlags({ ...base, chat_until: past, chat_games: 5 })], [`${md(past)} 讀到聊天限制（剩 5 場）`], "the time is over but games remain: say the games, not a past date");
  assert.deepEqual([...p.penaltyFlags({ ...base, chat_until: soon, chat_games: 5 })], [`聊天限制到 ${md(soon)}`]);
  // 還原預覽的摘要跟標記問同一個地方：過期的不說「有」
  const summary = (s) => p.restoreValue("status", { ...s, level: 1 });
  assert.match(summary({ ...base, chat_until: past }), /聊天限制 已到期/);
  assert.match(summary({ ...base, chat_games: 5 }), /聊天限制 剩 5 場/);
  assert.match(summary({ chat_restricted: false }), /聊天限制 無/);
  assert.match(summary({ ...base, penalties: [{ kind: "REPUTATION_LIMIT", category: null, at: past, until: null, permanent: false, games: 10, level: 2, prev_level: 4 }] }), /榮譽等級上限 4 → 2/);
});

test("the penalties on a warning card are spelled out one per line", () => {
  const p = page();
  const soon = Date.now() + 3 * 86_400_000, past = Date.now() - 86_400_000;
  const blank = { category: "INAPPROPRIATE_TEXT", at: past, until: null, permanent: false, games: null, level: null, prev_level: null };
  const lines = [...p.penaltyLines({ penalties: [
    { ...blank, kind: "TEXT_CHAT_RESTRICTION", until: soon },
    { ...blank, kind: "REPUTATION_LIMIT", games: 10, level: 2, prev_level: 4 },
    { ...blank, kind: "TEXT_CHAT_RESTRICTION", until: past },
    { ...blank, kind: "SOMETHING_NEW", permanent: true },
  ] })];
  assert.match(lines[0], /^文字聊天限制，到 /);
  assert.equal(lines[1], "榮譽等級上限 4 → 2，要打 10 場符合資格的對局才解除");
  assert.match(lines[2], /^文字聊天限制，\d+\/\d+ 已到期$/);
  assert.equal(lines[3], "SOMETHING_NEW，永久");
  assert.deepEqual([...p.penaltyLines({})], [], "old data without the field");
});

test("Shift+Enter in a field editor is a new line, not a save", async () => {
  const p = page();
  p.S.fields = FIELDS;
  const account = { id: "synthetic", updated_at: 1, custom_fields: {} };
  await p.load([account]);
  p.S.editing.set(account.id, { kind: "custom", field: "1" });
  const ta = p.customFieldsCell(account, false).children[0].children[0].children[1].querySelector(".editor").children[0];
  ta.listeners.keydown({ key: "Enter", shiftKey: true, preventDefault() { assert.fail("must not prevent the new line"); } });
  assert.equal(p.requests.filter((r) => r.method === "PATCH").length, 0);
});

for (const deletion of ["local", "remote"]) {
  test(`${deletion} deletion clears custom expansion before the account is restored`, async () => {
    const p = page();
    p.S.fields = FIELDS;
    const account = { id: "synthetic", updated_at: 1, custom_fields: { 3: "合成長內容".repeat(30) } };
    await p.load([account]);
    p.expandedCustomFields.add(account.id);
    assert.ok(p.customFieldsCell(account, false).className.includes("expanded"), "kept across redraws");
    if (deletion === "local") p.dropAccount(account.id);
    else await p.load([]);
    await p.load([{ ...account, updated_at: 2 }]);
    assert.ok(!p.customFieldsCell(account, false).className.includes("expanded"));
  });
}

test("account menus flip upward and stay inside a narrow viewport", () => {
  const p = page();
  p.viewport(375, 600);
  const menu = { style: {}, getBoundingClientRect: () => ({ width: 256, height: 400 }) };
  p.positionMenu(menu, { getBoundingClientRect: () => ({ top: 550, bottom: 590, right: 370 }) });
  assert.equal(menu.style.top, "142px");
  assert.equal(menu.style.left, "111px");
  assert.equal(menu.style.maxHeight, "534px");
});

test("menus use the available lower space and clamp the left edge", () => {
  const p = page();
  p.viewport(375, 600);
  const menu = { style: {}, getBoundingClientRect: () => ({ width: 256, height: 200 }) };
  p.positionMenu(menu, { getBoundingClientRect: () => ({ top: 20, bottom: 60, right: 40 }) });
  assert.equal(menu.style.top, "68px");
  assert.equal(menu.style.left, "8px");
  assert.equal(menu.style.maxHeight, "524px");
});

test("menu keyboard navigation wraps, supports endpoints, and restores focus on Escape", () => {
  const p = page();
  let focused = -1;
  const items = [0, 1, 2].map((i) => ({ focus() { focused = i; p.focus(this); } }));
  const menu = { querySelectorAll: () => items };
  const close = [];
  const press = (key) => p.menuKeys({ key, preventDefault() {}, stopPropagation() {} }, menu, (restore) => close.push(restore));
  p.focus(items[0]);
  press("ArrowUp"); assert.equal(focused, 2);
  press("ArrowDown"); assert.equal(focused, 0);
  press("End"); assert.equal(focused, 2);
  press("Home"); assert.equal(focused, 0);
  press("Escape"); assert.deepEqual(close, [true]);
});

test("password eye toggles visibility and its accessible action without moving focus", () => {
  const [input, eye] = page().passwordInput("synthetic-password").children;
  assert.equal(input.type, "password");
  assert.equal(eye.attributes["aria-label"], "顯示密碼");
  assert.equal(eye.attributes.type, "button");
  eye.listeners.click();
  assert.equal(input.type, "text");
  assert.equal(eye.attributes["aria-label"], "隱藏密碼");
  eye.listeners.click();
  assert.equal(input.type, "password");
  assert.equal(eye.attributes["aria-label"], "顯示密碼");
});

test("Tab leaves a menu, closes it, and moves to the control after its trigger", () => {
  const p = page();
  const focused = [];
  const controls = ["trigger", "next"].map((key) => ({
    tabIndex: 0, dataset: { key }, getClientRects: () => [1], closest: () => null, focus() { focused.push(key); },
  }));
  p.dom.querySelectorAll = () => controls;
  let prevented = false;
  const closed = [];
  p.menuKeys({ key: "Tab", preventDefault() { prevented = true; } },
    { previousElementSibling: controls[0] }, (restore) => { closed.push(restore); });
  assert.ok(prevented);
  assert.deepEqual(closed, [false], "closed without sending focus back to the trigger");
  assert.deepEqual(focused, ["next"]);
});

test("restore difference cells preserve text in self-named fields ending in _at", () => {
  const p = page();
  const table = p.restoreDifferences([{
    name: "Synthetic", action: "changed", fields: [
      { field: "custom:updated_at", before: "合成舊內容", after: "合成新內容" },
      { field: "custom:meeting_at", before: "10:30", after: "未安排" },
    ],
  }], "帳號差異");
  const cells = [];
  const visit = (node) => {
    if (!(node instanceof DomElement)) return;
    if (node.tagName === "td") cells.push(node.textContent);
    node.children.forEach(visit);
  };
  visit(table);
  assert.deepEqual(cells, ["合成舊內容", "合成新內容", "10:30", "未安排"]);
});

test("saving one account keeps another account's update from an overlapping list read", async () => {
  const p = page();
  const a = { id: "A", notes: "old A", updated_at: 1 };
  const b = { id: "B", notes: "old B", updated_at: 1 };
  await p.load([a, b]);

  const saving = p.patch(a, { notes: "saved A" });
  const loading = p.loadAccounts(false);
  const saved = { ...a, notes: "saved A", updated_at: 2 };
  p.answer("PATCH", "/api/accounts/A", saved);
  await saving;
  p.answer("GET", "/api/accounts", [saved, { ...b, notes: "updated B", updated_at: 3 }]);
  await loading;

  assert.equal(p.accounts().find((account) => account.id === "B").notes, "updated B");
});

test("an overlapping list cannot roll back the account just saved", async () => {
  const p = page();
  const a = { id: "A", notes: "old", updated_at: 1 };
  await p.load([a]);
  const saving = p.patch(a, { notes: "saved" });
  const loading = p.loadAccounts(false);
  p.answer("PATCH", "/api/accounts/A", { ...a, notes: "saved", updated_at: 2 });
  await saving;
  p.answer("GET", "/api/accounts", [a]);
  await loading;
  assert.equal(p.accounts()[0].notes, "saved");
});

test("a server value newer than the save response still arrives through the list", async () => {
  const p = page();
  const a = { id: "A", notes: "old", updated_at: 1 };
  await p.load([a]);
  const saving = p.patch(a, { notes: "saved" });
  const loading = p.loadAccounts(false);
  p.answer("PATCH", "/api/accounts/A", { ...a, notes: "saved", updated_at: 2 });
  await saving;
  p.answer("GET", "/api/accounts", [{ ...a, notes: "newer server edit", updated_at: 3 }]);
  await loading;
  assert.equal(p.accounts()[0].notes, "newer server edit");
});

test("a deleted account ignores a save response that arrives after deletion", async () => {
  const p = page();
  const a = { id: "A", notes: "old", updated_at: 1 };
  await p.load([a]);
  const saving = p.patch(a, { notes: "saved before deletion" });
  p.dropAccount("A");
  p.answer("PATCH", "/api/accounts/A", { ...a, notes: "saved before deletion", updated_at: 2 });
  await saving;
  assert.deepEqual(p.accounts(), []);
});

test("an old list response cannot bring back a locally deleted account", async () => {
  const p = page();
  const a = { id: "A", notes: "old", updated_at: 1 };
  await p.load([a]);
  const loading = p.loadAccounts(false);
  p.dropAccount("A");
  p.answer("GET", "/api/accounts", [a]);
  await loading;
  assert.deepEqual(p.accounts(), []);
});

test("a deletion learned from another tab also blocks an earlier save response", async () => {
  const p = page();
  const a = { id: "A", notes: "old", updated_at: 1 };
  await p.load([a]);
  const saving = p.patch(a, { notes: "saved before remote deletion" });
  await p.load([]);
  p.answer("PATCH", "/api/accounts/A", { ...a, notes: "saved before remote deletion", updated_at: 2 });
  await saving;
  assert.deepEqual(p.accounts(), []);
});

test("a remote deletion still applies when the preceding save response arrives first", async () => {
  const p = page();
  const a = { id: "A", notes: "old", updated_at: 1 };
  await p.load([a]);
  const saving = p.patch(a, { notes: "saved before remote deletion" });
  const loading = p.loadAccounts(false);
  p.answer("PATCH", "/api/accounts/A", { ...a, notes: "saved before remote deletion", updated_at: 2 });
  await saving;
  p.answer("GET", "/api/accounts", []);
  await loading;
  assert.deepEqual(p.accounts(), []);
});

test("an account created during a list read remains visible when the older list arrives", async () => {
  const p = page();
  const a = { id: "A", notes: "existing", updated_at: 1 };
  const b = { id: "B", notes: "just created", updated_at: 2 };
  await p.load([a]);
  const loading = p.loadAccounts(false);
  p.putAccount(b);
  p.answer("GET", "/api/accounts", [a]);
  await loading;
  assert.deepEqual(p.accounts().map((account) => account.id), ["A", "B"]);
});

test("a deleted account brought back by a fresh backup restore can be edited again", async () => {
  const p = page();
  const a = { id: "A", notes: "before deletion", updated_at: 1 };
  await p.load([a]);
  p.dropAccount("A");
  await p.load([a]);
  const saving = p.patch(a, { notes: "edited after restore" });
  p.answer("PATCH", "/api/accounts/A", { ...a, notes: "edited after restore", updated_at: 2 });
  await saving;
  assert.equal(p.accounts()[0].notes, "edited after restore");
});

test("a save started before deletion cannot overwrite a subsequently restored backup", async () => {
  const p = page();
  const a = { id: "A", notes: "backup value", updated_at: 1 };
  await p.load([a]);
  const saving = p.patch(a, { notes: "obsolete save" });
  p.dropAccount("A");
  await p.load([a]);
  p.answer("PATCH", "/api/accounts/A", { ...a, notes: "obsolete save", updated_at: 2 });
  await saving;
  assert.equal(p.accounts()[0].notes, "backup value");
});

for (const [label, method, url, body] of [
  ["password change", "PUT", "/api/accounts/A/password", { password: "synthetic-new-password" }],
  ["password removal", "PUT", "/api/accounts/A/password", { password: null }],
  ["link", "POST", "/api/link", { account_id: "A" }],
  ["lifecycle change", "POST", "/api/accounts/A/lifecycle", { to: "Archived" }],
]) {
  test(`an old ${label} response cannot overwrite a restored account`, async () => {
    const p = page();
    const a = { id: "A", notes: "before restore", updated_at: 2 };
    await p.load([a]);
    const request = p.api(method, url, body);
    p.dropAccount("A");
    await p.load([{ ...a, notes: "restored backup", updated_at: 1 }]);
    p.answer(method, url, { ...a, updated_at: 3 });
    p.putAccount(await request);
    assert.equal(p.accounts()[0].notes, "restored backup");
  });
}

test("a late older list cannot undo a newer completed list", async () => {
  const p = page();
  const a = { id: "A", notes: "old", updated_at: 1 };
  await p.load([a]);
  const oldRead = p.loadAccounts(false);
  const newRead = p.loadAccounts(false);
  // Hold the first response while the later request finishes.
  p.answer("GET", "/api/accounts", [{ ...a, notes: "new", updated_at: 2 }], 1);
  await newRead;
  p.answer("GET", "/api/accounts", [a]);
  await oldRead;
  assert.equal(p.accounts()[0].notes, "new");
});

// ---- 狀態訊息----

/** 已授權、已連線、狀態裡帶著這個切帳工作的頁面 */
function withJob(job) {
  const p = page();
  Object.assign(p.S, { authorized: true, connected: true, status: { job } });
  return p;
}
const synthJob = (extra) => ({ id: "job-1", account_id: "acc-1", account_name: "合成帳號", kind: "Switch", touched_client: true, started_at: 0, finished_at: null, login_deadline: null, target_signed_in: false, ...extra });

test("toasts stay long enough to read Chinese: 150ms a character, 4 to 20 seconds", () => {
  const p = page();
  p.toast("已儲存");
  p.toast("已新增「合成帳號」：按「設定快速登入」登入一次，Riot ID 與牌位會自動填好");
  p.toast("長".repeat(500));
  assert.deepEqual(p.timers.slice(-3), [4000, 40 * 150, 20_000]);
});

test("an unchanged banner is not rebuilt, so the copy button keeps its 已複製 feedback", () => {
  const p = withJob(synthJob({ stage: "Restoring", message: "還原登入狀態" }));
  p.renderBanners();
  const banner = p.ids["#banners"].children[0];
  p.renderBanners();
  assert.equal(p.ids["#banners"].children[0], banner, "same node after an identical status update");
  p.S.status.job = synthJob({ stage: "Launching", message: "啟動 Riot Client" });
  p.renderBanners();
  assert.notEqual(p.ids["#banners"].children[0], banner, "a new stage redraws");
});

test("a switch blocked by a client stuck starting offers to close and restart it", () => {
  const p = withJob(synthJob({ stage: "Blocked", message: "Riot Client 一直停在啟動中", finished_at: Date.now(), confirm: "restart_starting" }));
  p.renderBanners();
  const banner = p.ids["#banners"].children[0];
  const button = banner.children.find((c) => c.textContent === "仍要關閉重開");
  assert.ok(button, "has the confirm button");
  button.listeners.click();
  const sent = p.requests.find((r) => r.method === "POST" && r.url === "/api/switch");
  assert.deepEqual(JSON.parse(sent.body), { account_id: "acc-1", confirm_restart_starting: true });
});

test("waiting for login shows the time left and ticking it does not redraw the banner", () => {
  const p = withJob(synthJob({ stage: "AwaitingUser", message: "請在 Riot Client 登入這個帳號", login_deadline: Date.now() + 271_500 }));
  p.renderBanners();
  const banner = p.ids["#banners"].children[0];
  // 訊息自己常以括號結尾（「…（勾選保持登入）」）：倒數不再用括號接在後面
  assert.ok(banner.children[0].textContent.endsWith("：請在 Riot Client 登入這個帳號\u00a0· 剩 4:32"), banner.textContent);
  assert.ok(banner.children[0].textContent.startsWith("「合成帳號」等你登入："), "waiting for the user keeps its own heading");
  p.S.status.job = { ...p.S.status.job };
  p.renderBanners();
  assert.equal(p.ids["#banners"].children[0], banner);
});

// 進行中的步驟：階段名與訊息說的是同一件事（「關閉客戶端：關閉 Riot 客戶端」），橫幅只留訊息
test("a running step's banner names the account and says the step once", () => {
  const p = withJob(synthJob({ stage: "Preparing", message: "關閉 Riot Client" }));
  p.renderBanners();
  assert.equal(p.ids["#banners"].children[0].children[0].textContent, "「合成帳號」關閉 Riot Client");
  p.S.status.job = synthJob({ stage: "Checking", message: "Riot Client 啟動中，等它一下" });
  p.renderBanners();
  assert.equal(p.ids["#banners"].children[0].children[0].textContent, "「合成帳號」Riot Client 啟動中，等它一下");
});

// 「LoL 已開啟」是可以按的（叫出 LoL 視窗），靜止時卻沒有框、像不能按的標籤：給它一圈細框，不能按時才拿掉
test("the quiet LoL 已開啟 button still looks like a button, and loses its frame only when it cannot be pressed", () => {
  const css = fs.readFileSync(path.join(__dirname, "../web/style.css"), "utf8");
  assert.match(css, /\.actions \.primary\.status \{ border-color: var\(--line\); \}/);
  assert.match(css, /\.actions \.primary\.status\[aria-disabled="true"\] \{ border-color: transparent; \}/);
});

// 自己剛按取消，還留一條要手動關的「已取消：…」（上一輪檢視列的）：這個分頁按的取消用 toast 報結果；
// 別的原因的取消（重新鎖定、別的分頁按的）這個分頁的人不知道，照舊留橫幅
test("a cancel pressed in this tab ends in a toast; a cancel from elsewhere still leaves a banner to read", () => {
  const p = withJob(synthJob({ stage: "Preparing", message: "關閉 Riot Client" }));
  p.renderBanners();
  const stop = p.ids["#banners"].children[0].children.find((c) => c.textContent === "停止後續步驟");
  stop.listeners.click();
  assert.ok(p.requests.find((r) => r.method === "DELETE" && r.url === "/api/job"));
  p.S.status.job = synthJob({ stage: "Cancelled", message: "已停止後續步驟；客戶端已關閉", finished_at: Date.now() });
  p.renderBanners();
  assert.equal(p.ids["#banners"].children.length, 0, "no receipt to close by hand");
  assert.equal(p.ids["#toast"].textContent, "「合成帳號」沒有切換完成：已停止後續步驟；客戶端已關閉。要回到原本的帳號，按它的「切換」", "the outcome and the way back are said once");
  assert.equal(p.store.get("dismissedJob"), "job-1", "and it does not come back as a banner after a reload");
  p.ids["#toast"].textContent = "";
  p.renderBanners();
  assert.equal(p.ids["#toast"].textContent, "", "said once");
  const other = withJob(synthJob({ id: "job-2", stage: "Cancelled", message: "已重新鎖定，已停止後續步驟", finished_at: Date.now() }));
  other.renderBanners();
  assert.equal(other.ids["#banners"].children.length, 1, "not cancelled from this tab: stays until closed");
  // 訊息自己就以「已取消」開頭（沒動過客戶端的取消）：不要變成「已取消：已取消，…」
  const untouched = withJob(synthJob({ id: "job-3", stage: "Checking", message: "檢查 Riot Client 狀態", touched_client: false }));
  untouched.renderBanners();
  untouched.ids["#banners"].children[0].children.find((c) => c.textContent === "取消").listeners.click();
  untouched.S.status.job = synthJob({ id: "job-3", stage: "Cancelled", message: "已取消，客戶端沒有被動到", touched_client: false, finished_at: Date.now() });
  untouched.renderBanners();
  assert.equal(untouched.ids["#toast"].textContent, "「合成帳號」沒有切換完成：已取消，客戶端沒有被動到", "the client was not touched: nothing to go back to");
});

test("a finished switch is a one-time toast, not a banner that later disappears", () => {
  const p = withJob(synthJob({ stage: "Done", message: "已登入「合成帳號」", finished_at: Date.now() }));
  p.renderBanners();
  p.renderBanners();
  assert.equal(p.ids["#banners"].children.length, 0);
  assert.equal(p.ids["#toast"].textContent, "完成：已登入「合成帳號」");
  assert.equal(p.timers.length, 1, "announced once although rendered twice");
});

test("a switch that finished long before the page opened is not announced", () => {
  const p = withJob(synthJob({ stage: "Done", message: "已登入「合成帳號」", finished_at: Date.now() - 60_000 }));
  p.renderBanners();
  assert.equal(p.timers.length, 0);
});

test("closing a failure banner is remembered by the browser", () => {
  const p = withJob(synthJob({ stage: "Failed", message: "等你登入逾時", finished_at: Date.now() }));
  p.renderBanners();
  const banner = p.ids["#banners"].children[0];
  const close = banner.children.find((c) => c.textContent === "關閉");
  close.listeners.click();
  assert.equal(p.ids["#banners"].children.length, 0);
  assert.equal(p.store.get("dismissedJob"), "job-1");
});

// 帳號只有使用中與封存兩種：使用中只能封存；封存的可以復原為使用中或永久刪除（永久刪除只開放給封存的帳號）。
// 兩個方向都只送 { to }；永久刪除是紅色確認鈕、焦點在取消，確認後才送 DELETE
test("an active account can only be archived; an archived one can be restored or permanently deleted, and lifecycle changes send only the target", async () => {
  const p = dialogPage();
  p.S.status = { client: "not_running", job: null, league_phase: null, league_open: false, game_running: false, damaged_logins: [], match_history_sites: [] };
  await p.load([acct("A"), acct("R", { lifecycle: "Archived" })]);
  const menu = (id) => { p.S.openMenu = id; return p.moreMenu(p.S.accounts.get(id), (k) => k, false).findAll("menu-list")[0].children; };
  const labels = (id) => menu(id).filter((c) => c.attributes?.role === "menuitem").map((c) => c.textContent);
  /** 「封存與刪除」小標底下的項目；紅色的標「|danger」 */
  const section = (id) => { const c = menu(id); return c.slice(c.findIndex((e) => e.className === "menu-head" && e.textContent === "封存與刪除") + 1).map((e) => `${e.textContent}${e.classList.contains("danger") ? "|danger" : ""}`); };
  const press = (id, label) => menu(id).find((c) => c.attributes?.role === "menuitem" && c.textContent === label).listeners.click({ stopPropagation() {} });
  assert.deepEqual(section("A"), ["封存"]);
  assert.deepEqual(section("R"), ["復原為使用中", "永久刪除…|danger"]);
  assert.ok(!labels("A").includes("永久刪除…"), "permanent deletion is only for archived accounts");
  for (const id of ["A", "R"]) assert.ok(labels(id).includes("更新已存密碼") && labels(id).includes("設定彈性目標"), `${id}: the saved password and the flex goal stay reachable in both states`);

  press("A", "封存");
  assert.deepEqual(p.requests.filter((r) => r.method === "POST").map((r) => [r.url, JSON.parse(r.body)]), [["/api/accounts/A/lifecycle", { to: "Archived" }]], "archiving needs no confirmation and sends only the target");
  p.answer("POST", "/api/accounts/A/lifecycle", acct("A", { lifecycle: "Archived", updated_at: 2 }));
  await tick();
  assert.equal(p.S.accounts.get("A").lifecycle, "Archived");
  assert.match(p.ids["#toast"].textContent, /「合成A」已改為封存/);

  press("R", "復原為使用中");
  assert.deepEqual(p.requests.filter((r) => r.method === "POST").map((r) => [r.url, JSON.parse(r.body)]), [["/api/accounts/R/lifecycle", { to: "Active" }]]);
  p.answer("POST", "/api/accounts/R/lifecycle", acct("R", { lifecycle: "Active", updated_at: 2 }));
  await tick();
  assert.equal(p.S.accounts.get("R").lifecycle, "Active");
  assert.match(p.ids["#toast"].textContent, /「合成R」已改為使用中/);

  press("A", "永久刪除…");
  assert.deepEqual([p.title.textContent, p.ok.className, p.ok.textContent], ["永久刪除", "danger", "永久刪除"]);
  assert.equal(p.dom.activeElement, p.cancel, "the focus starts on 取消");
  assert.match(p.body.textContent, /永久刪除「合成A」？/);
  assert.equal(p.requests.filter((r) => r.method === "DELETE").length, 0, "nothing is deleted before confirming");
  await p.submit();
  p.answer("DELETE", "/api/accounts/A", { ok: true });
  await tick();
  assert.ok(!p.S.accounts.has("A"));
  assert.equal(p.dlg.open, false);
  assert.match(p.ids["#toast"].textContent, /已永久刪除/);
});

test("a failure banner already shown in this tab stays past 10 minutes until closed", () => {
  const p = withJob(synthJob({ stage: "Failed", message: "等你登入逾時", finished_at: Date.now() }));
  p.renderBanners();
  // 同一個工作，狀態更新時已經過了 10 分鐘（使用者在 Riot Client 弄很久才回來）
  p.S.status = { job: synthJob({ stage: "Failed", message: "等你登入逾時", finished_at: Date.now() - 11 * 60_000 }) };
  p.renderBanners();
  assert.equal(p.ids["#banners"].children.length, 1);
});

test("a failure that ended long before the page opened is not shown", () => {
  const p = withJob(synthJob({ stage: "Failed", message: "等你登入逾時", finished_at: Date.now() - 11 * 60_000 }));
  p.renderBanners();
  assert.equal(p.ids["#banners"].children.length, 0);
});

test("a failure banner clears itself once the account it was switching to is signed in", () => {
  const p = withJob(synthJob({ stage: "Failed", message: "等你登入逾時", finished_at: Date.now() }));
  p.renderBanners();
  assert.equal(p.ids["#banners"].children.length, 1);
  p.S.status = { job: p.S.status.job, current_account_id: "acc-1" };
  p.renderBanners();
  assert.equal(p.ids["#banners"].children.length, 0, "late login resolved it");
  p.S.status = { job: p.S.status.job, current_account_id: null };
  p.renderBanners();
  assert.equal(p.ids["#banners"].children.length, 0, "stays gone after switching away again");
});

test("a failure banner stays when the account was already signed in as it failed", () => {
  // 例如切過去登入了、只是開 LoL 失敗：登入著不代表解決了。
  // 實際順序是工作結束的事件先到（畫面上的目前帳號還是切之前的），狀態更新隨後才到
  const p = withJob(synthJob({ stage: "Failed", message: "開啟 LoL 失敗", finished_at: Date.now(), target_signed_in: true }));
  p.S.status.current_account_id = "acc-0";
  p.renderBanners();
  p.S.status = { job: p.S.status.job, current_account_id: "acc-1" };
  p.renderBanners();
  assert.equal(p.ids["#banners"].children.length, 1);
});

test("the signed-in row with LoL open offers to bring LoL to the front instead of switching", () => {
  const p = page();
  const a = { id: "g1", nickname: "合成主號", lifecycle: "Active", session: "Valid", custom_fields: {}, match_history: [] };
  p.S.status = { client: "signed_in", current_account_id: "g1", league_open: true, league_phase: "Lobby", game_running: false, damaged_logins: [] };
  const button = p.actionsCell(a, (k) => k, false).children[0];
  assert.equal(button.textContent, "LoL 已開啟");
  assert.equal(button.attributes["aria-disabled"], undefined);
  button.listeners.click();
  assert.ok(p.requests.some((r) => r.method === "POST" && r.url === "/api/league/show"));
  assert.ok(!p.requests.some((r) => r.url === "/api/switch"), "does not switch");
  // 切帳進行中：客戶端可能正被關掉，停用
  p.S.status.job = synthJob({ account_id: "g2", stage: "Preparing", finished_at: null });
  const busy = p.actionsCell(a, (k) => k, false).children[0];
  assert.equal(busy.textContent, "LoL 已開啟");
  assert.equal(busy.attributes["aria-disabled"], "true");
});

test("the settings file location shows the detected path and sends a custom one", async () => {
  const p = page();
  const box = p.gameSettingsLocation();
  const detected = "C:\\Riot Games\\League of Legends\\Config\\PersistedSettings.json";
  p.answer("GET", "/api/game-settings/location", { path: detected, custom: false, detected, exists: true });
  await new Promise((r) => setImmediate(r));
  const input = () => box.children[1].children[0].children[0];
  assert.equal(input().attributes.value, "", "automatic: the box is empty");
  assert.equal(input().attributes.placeholder, detected);
  assert.match(box.textContent, /自動找到的/);
  assert.ok(!box.textContent.includes("改回自動"), "nothing to reset yet");

  input().value = "D:\\Games\\LoL";
  box.children[1].children[0].children[1].listeners.click();
  const sent = p.requests.find((r) => r.method === "PUT");
  assert.equal(sent.url, "/api/game-settings/location");
  assert.deepEqual(JSON.parse(sent.body), { path: "D:\\Games\\LoL" });
  const custom = "D:\\Games\\LoL\\Config\\PersistedSettings.json";
  p.answer("PUT", "/api/game-settings/location", { path: custom, custom: true, detected, exists: true });
  await new Promise((r) => setImmediate(r));
  assert.equal(input().attributes.value, custom);
  assert.match(box.textContent, /你指定的/);
  assert.ok(box.textContent.includes("改回自動"));
});

// ---- 對話框 ----

/** 開得了對話框的頁面。共用的 page() 沒有 <dialog>、也沒把對話框的函式放出來：這裡補一個假的 <dialog>
 * （每個 #dlg-* 都要登記，小 DOM 的選擇器不認 #id），函式用 fn("名稱, 名稱") 從同一個 vm 環境裡取 */
function dialogPage() {
  const p = page();
  const realm = p.toast.constructor("return globalThis")();
  realm.performance = { now: () => 0 };
  // 小 DOM 沒有、表單用得到的幾樣：value（沒打過字就是 value 屬性）、select()（改名時先選起原本的名稱，記下有沒有被叫到）、
  // closest()、setCustomValidity()
  const create = p.dom.createElement;
  p.dom.createElement = (tag) => {
    const el = create(tag);
    let typed;
    Object.defineProperty(el, "value", { get: () => typed ?? el.attributes.value ?? "", set: (v) => { typed = String(v); } });
    return Object.assign(el, {
      select() { this.selected = true; },
      setCustomValidity() {},
      closest(sel) { for (let n = this; n instanceof DomElement; n = n.parentNode) if (n.matches(sel)) return n; return null; },
    });
  };
  const make = (tag, props = {}) => Object.assign(p.dom.createElement(tag), props);
  // close 事件跟瀏覽器一樣是排進佇列、稍後才發的（formDialog 靠這個分辨「送出成功後自己關的」與「送出中被關掉」）
  // 關閉時焦點在框裡的話，瀏覽器把它還給開框前的元素（這裡沒有）：不然舊框的「取消」會一直留著焦點，
  // 下一個框就被當成「焦點已經在框裡」
  const dlg = make("dialog", { open: false, showModal() { this.open = true; }, close() {
    this.open = false;
    if (this.contains(p.dom.activeElement)) p.dom.activeElement = null;
    setImmediate(() => this.onclose?.());
  } });
  const [form, title, body, error, actions, cancel] = ["form", "h2", "div", "p", "div", "button"].map((tag) => make(tag));
  const ok = make("button", { before: (node) => actions.insertBefore(node, ok) });
  actions.append(cancel, ok);
  form.append(title, body, error, actions);
  dlg.append(form);
  p.ids["#list"].parentNode.append(dlg);
  Object.assign(p.ids, { "#dlg": dlg, "#dlg-form": form, "#dlg-title": title, "#dlg-body": body, "#dlg-error": error, "#dlg-ok": ok, "#dlg-cancel": cancel });
  return {
    ...p, dlg, title, body, error, ok, cancel, actions,
    fn: (names) => realm.eval(`({${names}})`),
    /** 按「確定」（表單送出），等它跑完 */
    async submit() { form.onsubmit({ preventDefault() {} }); await tick(); },
    /** 框裡 name 是這個的欄位 */
    named: (name) => body.querySelector(`[name="${name}"]`),
    /** 文字是這個的按鈕或連結（框內任何地方） */
    button: (text) => dlg.descendants().find((e) => ["button", "a"].includes(e.tagName) && e.textContent === text),
  };
}

// 長對話框（設定、手動建立、匯入預覽）只捲中間，標題與動作列一直在；小標與表頭的字重照 U27 只用 500
test("dialogs scroll only their body, and headings inside them are not browser-default bold", () => {
  const css = fs.readFileSync(path.join(__dirname, "../web/style.css"), "utf8");
  const html = fs.readFileSync(path.join(__dirname, "../web/index.html"), "utf8");
  assert.match(css, /dialog \{[^}]*max-height: calc\(100dvh - 2rem\); overflow: hidden;/, "the dialog itself does not scroll");
  assert.match(css, /dialog\[open\] \{ display: flex; flex-direction: column; \}/, "only while open: a closed dialog stays display: none");
  assert.match(css, /#dlg-form \{ display: flex; flex-direction: column;[^}]*min-height: 0; \}/);
  assert.match(css, /#dlg-form > \* \{ flex: none; \}/, "title, error and actions keep their height");
  assert.match(css, /#dlg-body \{\s*flex: 0 1 auto; min-height: 0; overflow-y: auto;/, "the body is the part that shrinks and scrolls");
  assert.match(css, /#dlg-body > :first-child \{ margin-top: 0; \}\s*#dlg-body > :last-child \{ margin-bottom: 0; \}/, "short dialogs keep the height they had when margins collapsed");
  assert.match(css, /#dlg-body:focus-visible \{ outline-offset: -2px; \}/, "if focus does land on the scrolling body, its ring is drawn inside the edge, not hidden");
  assert.ok(!/#dlg-body:focus-visible[^}]*outline: none/.test(css), "a hidden focus ring leaves a keyboard user with no idea where they are");
  assert.match(css, /dialog h3 \{[^}]*font-weight: 500; \}/);
  assert.match(css, /table\.preview th, \.restore-table th \{ font-weight: 500; \}/);
  const order = ['id="dlg-title"', 'id="dlg-body"', 'id="dlg-error"', 'class="dlg-actions"'].map((s) => html.indexOf(s));
  assert.ok(order.every((at, i) => at > 0 && (i === 0 || at > order[i - 1])), "errors and actions come after the scrolling body, so they stay in view");
});

test("a dialog that replaces another starts at the top, at normal width, with focus on its own field", () => {
  const p = dialogPage();
  const { formDialog, h } = p.fn("formDialog, h");
  formDialog("第一個", [h("p", {}, "很長的內容")], null);
  p.body.scrollTop = 300;
  p.dlg.className = "wide";
  const field = h("input", { name: "n", autofocus: true });
  formDialog("第二個", [field], async () => {});
  assert.equal(p.body.scrollTop, 0);
  assert.ok(!p.dlg.classList.contains("wide"));
  assert.equal(p.dom.activeElement, field, "showModal does not run again, so autofocus is applied by hand");
});

// 刪完群組、移除手機會回到設定：提示還在時又開了一個框，後開的框在 top layer 裡蓋在提示上面（實測看不到提示）
test("a dialog opened while a toast is up does not cover it", () => {
  const p = dialogPage();
  const { formDialog, h } = p.fn("formDialog, h");
  const layer = [];
  const leave = (x) => { if (layer.includes(x)) layer.splice(layer.indexOf(x), 1); };
  Object.assign(p.ids["#toast"], {
    matches: (sel) => sel === ":popover-open" && layer.includes("toast"),
    showPopover() { layer.push("toast"); },
    hidePopover() { leave("toast"); },
  });
  p.dlg.showModal = function () { this.open = true; layer.push("dialog"); };
  p.toast("已刪除群組");
  formDialog("設定", [h("p", {}, "內容")], null);
  assert.deepEqual(layer, ["dialog", "toast"]);
  p.dlg.open = false;
  layer.length = 0;
  formDialog("設定", [h("p", {}, "內容")], null);
  assert.deepEqual(layer, ["dialog"], "a toast that is gone is not brought back");
});

test("a danger confirmation focuses 取消 and ignores a pointer click on the confirm button for half a second", async () => {
  const p = dialogPage();
  const { formDialog, h } = p.fn("formDialog, h");
  let ran = 0;
  formDialog("永久刪除", [h("p", {}, "合成")], async () => { ran++; }, "永久刪除", [], true);
  assert.equal(p.ok.className, "danger");
  assert.equal(p.dom.activeElement, p.cancel);
  let blocked = false;
  p.ok.onclick({ detail: 1, timeStamp: 499, preventDefault() { blocked = true; } });
  assert.ok(blocked, "a double-click's second press does not confirm");
  blocked = false;
  p.ok.onclick({ detail: 1, timeStamp: 500, preventDefault() { blocked = true; } });
  p.ok.onclick({ detail: 0, timeStamp: 10, preventDefault() { blocked = true; } });
  assert.ok(!blocked, "later clicks and keyboard activation go through");
  await p.submit();
  assert.equal(ran, 1);
  assert.equal(p.dlg.open, false);
});

/** 開著設定頁的頁面：兩個群組、三個自訂欄位；backups 是 /api/backups 的回應 */
async function settingsPage(backups = [], devices = [], status = {}) {
  const p = dialogPage();
  p.S.status = { client: "not_running", job: null, league_phase: null, league_open: false, game_running: false, damaged_logins: [], match_history_sites: [], game_settings: null, ...status };
  p.S.groups = [{ id: 1, name: "預設" }, { id: 2, name: "副號" }];
  p.S.fields = FIELDS;
  const opened = p.fn("settingsDialog").settingsDialog();
  p.answerSettings = () => {
    p.answer("GET", "/api/phone/devices", devices);
    p.answer("GET", "/api/game-settings/location", { path: null, custom: false, detected: null, exists: false });
    p.answer("GET", "/api/backups", backups);
  };
  p.answerSettings();
  await opened;
  return p;
}
/** 日期與時間之間，新版 ICU 用的是窄空格（U+2009）：比對前換成一般空格 */
const plainSpaces = (text) => text.replace(/ /g, " ");
/** 設定頁某一段清單（ul.backups）每一列的文字 */
const settingsRows = (p, has) => p.body.findAll("backups").map((ul) => ul.children.map((li) => plainSpaces(li.textContent))).find((rows) => rows.some((r) => r.includes(has)));

test("the idle lock setting offers presets, retains old custom values, and can turn off idle locking", async () => {
  const p = await settingsPage([], [], { unlocked: true, idle_lock_minutes: 10 });
  const lock = p.ids["#lock"] = p.dom.createElement("button");
  const select = p.body.querySelector('select[id="idle-lock-minutes"]');
  assert.deepEqual(select.children.map((option) => option.attributes.value), ["5", "15", "30", "60", "10", "0"]);
  assert.match(select.children[1].textContent, /15 分鐘（預設、建議）/);
  assert.equal(select.children[4].attributes.selected, "");
  assert.equal(select.children[5].textContent, "閒置時不鎖定");

  select.value = "0";
  const save = select.parentNode.querySelector("button");
  const saved = save.listeners.click();
  const request = p.requests.find((r) => r.method === "PUT");
  assert.equal(request.url, "/api/settings/idle-lock");
  assert.deepEqual(JSON.parse(request.body), { idle_lock_minutes: 0 });
  p.answer("PUT", request.url, { idle_lock_minutes: 0 });
  await saved;
  assert.match(lock.title, /閒置時不鎖定/);
});

test("the settings dialog is titled like its button, writes each backup's time once and ends with the project links", async () => {
  const at = new Date(2026, 10, 15, 23, 14, 34).getTime();
  const p = await settingsPage([
    { name: "daily-2026-11-15.db", kind: "daily", label: "2026-11-15", created_at: at },
    { name: "daily-2026-11-14.db", kind: "daily", label: "2026-11-14", created_at: at },
    { name: `snap-${at}-restart.db`, kind: "snapshot", label: "restart", created_at: at },
  ]);
  assert.equal(p.title.textContent, "設定與備份");
  assert.deepEqual(settingsRows(p, "每日備份").map((r) => r.replace("還原…刪除", "")), [
    "每日備份 · 2026/11/15 23:14",
    "每日備份 2026-11-14 · 2026/11/15 23:14",
    "重開前快照 · 另存於 2026/11/15 23:14",
  ], "one time per row, to the minute; the file's date only when it is another day; no full-width bracket next to the separator");
  assert.ok(p.body.textContent.includes("請指定位置。設定檔放在別處時"), "one full stop, not two");
  for (const [text, href] of [["作者 GitHub", "https://github.com/weib10"], ["GitHub 專案 · 支持加星", "https://github.com/weib10/lol-account-hub"]]) {
    const a = p.button(text);
    assert.deepEqual([a.attributes.href, a.attributes.target, a.attributes.rel], [href, "_blank", "noopener noreferrer"]);
  }
  assert.ok(p.body.textContent.includes("非官方工具") && p.body.textContent.includes("isn't endorsed by Riot Games"), "Riot's required notice is where players can see it");
  assert.equal(p.body.children.at(-1).textContent, "作者 GitHubGitHub 專案 · 支持加星", "the links are the last thing on the page");
});

test("renaming a group asks in the app's own dialog, sends the new name and comes back to settings where it was", async () => {
  const p = await settingsPage();
  p.body.scrollTop = 240;
  p.body.findAll("backups")[0].children[1].children.find((b) => b.textContent === "改名").listeners.click();
  assert.equal(p.title.textContent, "群組改名");
  const name = p.named("new_name");
  assert.equal(name.attributes.value, "副號");
  assert.ok(name.selected && p.dom.activeElement === name, "the old name is selected, ready to type over");
  name.value = "小號";
  await p.submit();
  const sent = p.requests.find((r) => r.method === "PATCH");
  assert.deepEqual([sent.url, JSON.parse(sent.body)], ["/api/groups/2", { name: "小號" }]);
  p.answer("PATCH", "/api/groups/2", { id: 2, name: "小號" });
  await tick();
  p.answer("GET", "/api/groups", [{ id: 1, name: "預設" }, { id: 2, name: "小號" }]);
  await tick();
  assert.equal(p.title.textContent, "設定與備份");
  assert.equal(p.body.scrollTop, 240, "not thrown back to the top of the page");
  assert.ok(settingsRows(p, "小號"));
});

test("a rename that changes nothing sends nothing; a field is renamed the same way", async () => {
  const p = await settingsPage();
  const rename = p.body.findAll("backups")[1].children[0].children.find((b) => b.textContent === "改名");
  rename.listeners.click();
  assert.equal(p.title.textContent, "欄位改名");
  p.named("new_name").value = " 用途 ";
  await p.submit();
  assert.ok(!p.requests.some((r) => r.method === "PATCH"));
  assert.equal(p.title.textContent, "設定與備份");
  p.answerSettings();
  await tick();
  p.body.findAll("backups")[1].children[0].children.find((b) => b.textContent === "改名").listeners.click();
  p.named("new_name").value = "定位";
  await p.submit();
  assert.deepEqual(JSON.parse(p.requests.find((r) => r.method === "PATCH" && r.url === "/api/fields/1").body), { name: "定位" });
});

test("removing a phone asks with the danger confirmation, not the browser's confirm()", async () => {
  const at = new Date(2026, 10, 11, 9, 58, 30).getTime();
  const p = await settingsPage([], [{ id: "ph1", name: "合成手機", created_at: at, last_used_at: at }]);
  assert.deepEqual(settingsRows(p, "合成手機"), ["合成手機 · 配對於 2026/11/11 09:58 · 最後使用 2026/11/11 09:58移除"]);
  p.button("移除").listeners.click();
  assert.equal(p.title.textContent, "移除手機");
  assert.equal(p.ok.className, "danger");
  assert.equal(p.dom.activeElement, p.cancel);
  await p.submit();
  assert.ok(p.requests.some((r) => r.method === "DELETE" && r.url === "/api/phone/devices/ph1"));
  p.answer("DELETE", "/api/phone/devices/ph1", { ok: true });
  await tick();
  assert.equal(p.title.textContent, "設定與備份");
});

// 設定頁原本每列一顆紅框的「刪除」「移除」（一頁六顆以上）：列上是一般按鈕，紅色只留給確認框的確認鈕
test("delete buttons in settings rows and 刪除密碼 are plain; every one of them confirms with the red button", async () => {
  const at = new Date(2026, 10, 15, 23, 14, 34).getTime();
  const p = await settingsPage([{ name: "daily-2026-11-15.db", kind: "daily", label: "2026-11-15", created_at: at }], [{ id: "ph1", name: "合成手機", created_at: at, last_used_at: null }],
    { game_settings: { captured_at: at, source: "合成主號", source_account_id: "A" } });
  const destructive = () => p.body.descendants().filter((e) => e.tagName === "button" && ["刪除", "移除"].includes(e.textContent));
  // 群組（預設群組不能刪）、三個欄位、遊戲設定、手機、備份
  assert.equal(destructive().length, 7);
  assert.ok(destructive().every((b) => !b.classList.contains("danger")));
  for (let i = 0; i < 7; i++) {
    destructive()[i].listeners.click();
    assert.notEqual(p.title.textContent, "設定與備份");
    assert.equal(p.ok.className, "danger", `${p.title.textContent}: the confirm button is the red one`);
    assert.equal(p.dom.activeElement, p.cancel);
    p.cancel.onclick();
    await tick();
    p.answerSettings();
    await tick();
    assert.equal(p.title.textContent, "設定與備份");
  }
  p.fn("passwordDialog").passwordDialog({ id: "A", nickname: "合成主號", has_password: true });
  assert.equal(p.button("刪除密碼").className, "extra");
  p.button("刪除密碼").listeners.click();
  assert.equal(p.title.textContent, "刪除密碼");
  assert.equal(p.ok.className, "danger");
});

/** 開著某個帳號的「帳號狀態」；回傳每一列 {名稱: {v 值, bad 是不是警示色, title 提示}} 與底下的說明 */
async function statusRows(now, status) {
  const p = dialogPage();
  p.setNow(now);
  await p.load([acct("S", { status: { synced_at: now - 5 * 60_000, last_error: null, level: 120, champions: 40, skins: 7, blue_essence: 8800, rp: 0, honor_level: 3,
    banned: false, chat_restricted: false, ranked_restricted: false, warnings: [], ...status } })]);
  p.fn("statusDialog").statusDialog("S");
  const cells = p.body.children[0].children;
  const rows = {};
  for (let i = 0; i < cells.length; i += 2) rows[cells[i].textContent] = { v: plainSpaces(cells[i + 1].textContent), bad: cells[i + 1].className === "err", title: cells[i].attributes.title };
  return { rows, note: plainSpaces(p.body.children[1].textContent) };
}

test("the status dialog lists this season's record per queue only when there is one", async () => {
  const p = dialogPage();
  await p.load([acct("S", { status: { synced_at: 1, last_error: null }, rank_solo: rank({ state: "Ranked", tier: "GOLD", division: "IV", lp: 75, wins: 4, losses: 3 }),
    rank_flex: rank({ state: "Ranked", tier: "SILVER", division: "I", lp: 0, wins: 0, losses: 0 }) })]);
  p.fn("statusDialog").statusDialog("S");
  const cells = p.body.children[0].children.map((c) => c.textContent);
  assert.equal(cells[cells.indexOf("單雙本季") + 1], "4勝 3負 57%", "no read time on the rank: no date");
  assert.ok(!cells.includes("彈性本季"), "no games this season: no row");
});

test("the status dialog says when this season's record was read, with the year once it is from an earlier year", async () => {
  const p = dialogPage();
  p.setNow(new Date(2027, 0, 5, 12).getTime());
  await p.load([acct("S", { status: { synced_at: 1, last_error: null },
    rank_solo: rank({ state: "Ranked", tier: "GOLD", division: "IV", lp: 75, wins: 4, losses: 3, synced_at: new Date(2027, 0, 3, 12).getTime() }),
    rank_flex: rank({ state: "Ranked", tier: "SILVER", division: "I", lp: 0, wins: 2, losses: 2, synced_at: new Date(2026, 11, 28, 12).getTime() }) })]);
  p.fn("statusDialog").statusDialog("S");
  const cells = p.body.children[0].children.map((c) => c.textContent);
  assert.equal(cells[cells.indexOf("單雙本季") + 1], "4勝 3負 57%（1/03 讀到）");
  assert.equal(cells[cells.indexOf("彈性本季") + 1], "2勝 2負 50%（2026/12/28 讀到）");
});

test("the status dialog keeps rows short: the skin note is a tooltip, warnings read like the row's chip, and a restriction is not told twice", async () => {
  const now = new Date(2026, 10, 15, 12, 0, 0).getTime();
  const read = now - 5 * 60_000;
  const { rows, note } = await statusRows(now, {
    read_at: { banned: read, chat_restricted: read, ranked_restricted: read, warnings: read },
    ranked_restricted: true, chat_restricted: true, chat_until: now + 3 * 86_400_000, warnings: ["INAPPROPRIATE_TEXT", "INAPPROPRIATE_TEXT"],
    penalties: [{ kind: "TEXT_CHAT_RESTRICTION", category: null, at: read, until: now + 3 * 86_400_000, permanent: false, games: null, level: null, prev_level: null }],
  });
  assert.equal(rows["造型"].v, "7");
  assert.match(rows["造型"].title, /不含預設造型/);
  assert.deepEqual([rows["停權"].v, rows["停權"].bad], ["沒有", false], "read the same day as everything else: no date repeated on each row");
  assert.deepEqual([rows["排位限制"].v, rows["排位限制"].bad], ["有", true], "bad news is in the warning colour");
  assert.deepEqual([rows["聊天限制"].v, rows["聊天限制"].bad], ["有", true], "until when is said once, under 處罰內容");
  assert.equal(rows["行為警告"].v, "不當言論警告 ×2");
  assert.equal(rows["處罰內容"].v, "文字聊天限制，到 2026/11/18 12:00");
  assert.match(note, /^2026\/11\/15 11:55 讀取（5 分鐘前）/, "times stop at the minute");
});

test("the status dialog says when a restriction was read only if that was an earlier day, and keeps the detail when no penalty line carries it", async () => {
  const now = new Date(2026, 10, 15, 12, 0, 0).getTime();
  const old = now - 9 * 86_400_000;
  const { rows } = await statusRows(now, { read_at: { banned: old, chat_restricted: old, ranked_restricted: old, warnings: old }, banned: true, chat_restricted: true, chat_games: 5 });
  assert.deepEqual([rows["停權"].v, rows["停權"].bad], ["有（11/06 讀到）", true]);
  assert.deepEqual([rows["排位限制"].v, rows["排位限制"].bad], ["沒有（11/06 讀到）", false]);
  assert.equal(rows["聊天限制"].v, "有，剩 5 場（11/06 讀到）");
  assert.equal(rows["行為警告"].v, "沒有（11/06 讀到）");
  assert.equal(rows["處罰內容"], undefined);
});

test("a backup with nothing listed to restore says so once but can still be restored, plainly; a real difference keeps the danger confirmation", async () => {
  const p = dialogPage();
  const { restoreBackup } = p.fn("restoreBackup");
  const preview = (extra) => ({ in_backup: 8, current: 8, added: 0, removed: 0, changed: 0, damaged: [], token: "t", details: [], group_changes: [], field_changes: [], ...extra });
  restoreBackup("daily-2026-11-15.db");
  p.answer("GET", "/api/backups/daily-2026-11-15.db/preview", preview());
  await tick();
  assert.equal(p.body.textContent, "備份有 8 筆、目前有 8 筆，內容跟目前的資料沒有差異，通常不需要還原（少數不列出的差異，例如自訂欄位的順序，仍會還原）。", "no three zeroes, nothing to expand; says what the list leaves out");
  assert.deepEqual([p.ok.className, p.ok.textContent, p.ok.disabled, p.cancel.textContent], ["primary", "仍要還原", false, "取消"], "not the red danger button, and not disabled: a backup that differs only in what is not listed still restores");
  assert.equal(p.dom.activeElement, p.cancel, "no control in the body: focus on 取消, so Enter does not restore");
  await p.submit();
  assert.ok(p.requests.some((r) => r.method === "POST" && r.url === "/api/backups/daily-2026-11-15.db/restore"));
  assert.deepEqual(JSON.parse(p.requests.find((r) => r.method === "POST").body), { preview_token: "t" });

  restoreBackup("daily-2026-11-14.db");
  p.answer("GET", "/api/backups/daily-2026-11-14.db/preview", preview({ changed: 1, details: [{ action: "changed", name: "合成A", fields: [{ field: "notes", before: "現在", after: "備份時" }] }] }));
  await tick();
  assert.match(p.body.textContent, /0 筆會回來、0 筆會消失、1 筆會變回備份時的內容/);
  assert.match(p.body.textContent, /展開各筆查看/);
  assert.deepEqual([p.ok.className, p.ok.disabled, p.cancel.textContent], ["danger", false, "取消"]);
});

test("creating a record with nothing filled puts the cursor in 登入帳號; 區服 suggests the common servers but takes any text", async () => {
  const p = dialogPage();
  p.fn("addDialog").addDialog();
  const region = p.named("region");
  assert.deepEqual([region.tagName, region.attributes.list, region.attributes.value], ["input", "region-options", "TW2"]);
  const options = region.parentNode.parentNode.querySelector("datalist").children.map((o) => o.attributes.value);
  assert.ok(["TW2", "KR", "JP1", "NA1", "EUW1", "VN2"].every((r) => options.includes(r)));
  await p.submit();
  assert.equal(p.error.hidden, false);
  assert.match(p.error.textContent, /至少填登入帳號/);
  assert.equal(p.dom.activeElement, p.named("login_name"));
  assert.ok(!p.requests.some((r) => r.method === "POST"));
});

test("editing an account lists 群組 before the custom match link and keeps a region that is not in the suggestions", () => {
  const p = dialogPage();
  p.S.groups = [{ id: 1, name: "預設" }, { id: 2, name: "副號" }];
  p.fn("editDialog").editDialog(acct("A", { region: "XX9" }));
  const labels = p.body.children.map((f) => f.children[0].children[0].textContent);
  assert.deepEqual(labels, ["暱稱", "Riot ID", "區服", "登入帳號", "群組", "自訂戰績連結"]);
  assert.equal(p.named("region").attributes.value, "XX9");
});

test("the import dialog is the wide one, and its example is a single comma-separated line", () => {
  const p = dialogPage();
  p.fn("importDialog").importDialog();
  assert.ok(p.dlg.classList.contains("wide"));
  const example = p.named("text").attributes.placeholder;
  assert.ok(!/[\t\n]/.test(example), "no Tab-aligned fake table");
  assert.equal(example.split(",").length, 6, "one value per column");
  const css = fs.readFileSync(path.join(__dirname, "../web/style.css"), "utf8");
  assert.match(css, /dialog\.wide \{ width: min\(52rem, calc\(100vw - 2rem\)\); \}/);
  assert.match(css, /table\.preview th, table\.preview td \{ white-space: nowrap; \}/, "names and login names stay on one line");
  assert.match(css, /table\.preview td:last-child \{ white-space: normal;/, "only the result sentence wraps");
  assert.match(css, /#dlg-body \.table-scroll \{ overflow-x: auto; \}/, "a table too wide for a phone scrolls by itself instead of widening the dialog");
});

test("the import preview keeps long names on one line with the full value in a tooltip", async () => {
  const p = dialogPage();
  p.fn("importDialog").importDialog();
  p.named("text").value = "合成很長的暱稱,a-long-login-name,pw,Long#TW2,TW2,";
  p.button("預覽").listeners.click();
  p.answer("POST", "/api/import/preview", [{ line: 1, nickname: "合成很長的暱稱", login_name: "a-long-login-name", has_password: true, riot_id: "Long#TW2", region: "TW2", status: "new", message: null }]);
  await tick();
  const table = p.body.findAll("table-scroll")[0].children[0];
  const cells = table.children[1].children;
  assert.deepEqual(cells.map((c) => c.textContent), ["1", "合成很長的暱稱", "a-long-login-name", "●●●", "Long#TW2", "TW2", "新增"]);
  assert.deepEqual(cells.map((c) => c.className === "nw" ? c.attributes.title : null), [null, "合成很長的暱稱", "a-long-login-name", null, "Long#TW2", null, null]);
});

// 「新增帳號」：目前登入的帳號已經有紀錄時不再先擋一個只有一句話的框，直接是手動建立的表單，最上面一行可以跳到那筆
test("新增帳號 opens the form right away when the signed-in account already has a record, with a link to that record", async () => {
  const p = dialogPage();
  const signedIn = { client: "signed_in", current_riot_id: "B#TW2", current_login_name: "B-login", current_account_id: "B", job: null, league_phase: null, league_open: false, game_running: false, damaged_logins: [], match_history_sites: [] };
  p.S.status = signedIn;
  await p.load([acct("A"), acct("B")]);
  p.fn("addFromRiotDialog").addFromRiotDialog();
  assert.equal(p.title.textContent, "手動建立帳號紀錄");
  assert.equal(p.body.children[0].textContent, "目前登入的 B#TW2 已有紀錄。顯示那筆");
  assert.ok(p.named("login_name"), "the form is there without another click");
  assert.equal(p.ok.textContent, "新增");

  p.button("顯示那筆").listeners.click();
  await tick();
  p.answer("GET", "/api/status", signedIn);
  await tick();
  const sent = p.requests.find((r) => r.url === "/api/accounts/from-riot");
  assert.deepEqual(JSON.parse(sent.body), { riot_id: "B#TW2", login_name: "B-login", group_id: 1 }, "asks the assistant, as 開啟帳號紀錄 did");
  p.answer("POST", "/api/accounts/from-riot", acct("B"));
  await tick();
  p.answer("GET", "/api/accounts", [acct("B"), acct("A")]);
  await tick();
  assert.equal(p.dlg.open, false);
  assert.match(p.ids["#toast"].textContent, /已找到並顯示「合成B」/);
});

test("新增帳號 keeps its first step when the signed-in account has no record yet, or nobody is signed in", () => {
  const p = dialogPage();
  const { addFromRiotDialog } = p.fn("addFromRiotDialog");
  p.S.status = { client: "signed_in", current_riot_id: "New#TW2", current_login_name: "new-login", current_account_id: null };
  addFromRiotDialog();
  assert.deepEqual([p.title.textContent, p.ok.textContent], ["新增帳號", "加入並啟用快速登入"]);
  assert.match(p.body.textContent, /目前登入：New#TW2。加入後會儲存 Riot 的登入狀態/);
  assert.deepEqual(p.body.descendants().map((e) => e.tagName), ["p"], "just the sentence: nothing to tick or fill in before adding");
  assert.ok(p.button("手動建立紀錄"));
  p.S.status = { client: "not_running", current_riot_id: null, current_login_name: null, current_account_id: null };
  addFromRiotDialog();
  assert.deepEqual([p.title.textContent, p.ok.textContent], ["新增帳號", "讀取目前登入"]);
  assert.ok(p.button("手動建立紀錄"));
});

test("加入並啟用快速登入 sends who is signed in and the group, and shows the new record", async () => {
  const p = dialogPage();
  const signedIn = { client: "signed_in", current_riot_id: "New#TW2", current_login_name: "new-login", current_account_id: null, job: null, league_phase: null, league_open: false, game_running: false, damaged_logins: [], match_history_sites: [] };
  p.S.status = signedIn;
  p.S.groups = [{ id: 1, name: "預設" }, { id: 2, name: "副號" }];
  p.S.group = 2;
  await p.load([acct("A")]);
  p.fn("addFromRiotDialog").addFromRiotDialog();
  await p.submit();
  p.answer("GET", "/api/status", signedIn);
  await tick();
  const sent = p.requests.find((r) => r.url === "/api/accounts/from-riot");
  assert.deepEqual(JSON.parse(sent.body), { riot_id: "New#TW2", login_name: "new-login", group_id: 2 }, "the group being looked at; nothing else to choose");
  p.answer("POST", "/api/accounts/from-riot", acct("N", { group_id: 2 }));
  await tick();
  p.answer("GET", "/api/accounts", [acct("N", { group_id: 2 }), acct("A")]);
  await tick();
  assert.equal(p.dlg.open, false);
  assert.ok(p.S.accounts.has("N"));
  assert.match(p.ids["#toast"].textContent, /已找到並顯示「合成N」/);
});

test("手動建立帳號紀錄 always offers the optional password and sends it with the other fields", async () => {
  const p = dialogPage();
  p.S.groups = [{ id: 1, name: "預設" }, { id: 2, name: "副號" }];
  p.fn("addDialog").addDialog();
  assert.deepEqual(p.body.descendants().filter((e) => e.attributes.type === "checkbox"), [], "no option that changes which fields apply");
  const pw = p.named("password");
  const box = p.body.descendants().find((e) => e.tagName === "details" && e.contains(pw));
  assert.ok(box && !box.hidden && !pw.hasAttribute("disabled"), "the password field can be filled in");
  assert.equal(box.children[0].textContent, "另存密碼供複製（選填）");
  p.named("login_name").value = "synthetic-new";
  p.named("group_id").value = "2";
  pw.value = "synthetic-pass";
  await p.submit();
  const sent = p.requests.find((r) => r.method === "POST" && r.url === "/api/accounts");
  assert.deepEqual(JSON.parse(sent.body), { nickname: "", riot_id: "", region: "TW2", login_name: "synthetic-new", group_id: 2, notes: "", opgg_url: "", password: "synthetic-pass" });
  p.answer("POST", "/api/accounts", acct("N", { riot_id: null }));
  await tick();
  p.answer("GET", "/api/accounts", [acct("N", { riot_id: null })]);
  await tick();
  assert.equal(p.dlg.open, false);
  assert.match(p.ids["#toast"].textContent, /已新增「合成N」/);
});

/** Chrome 開長對話框時，焦點先放在可捲動的 #dlg-body 本身（假 DOM 的 showModal 不放焦點，這裡照實模擬） */
function chromeFocusesTheScroller(p) {
  p.dlg.showModal = function () { this.open = true; p.dom.activeElement = p.body; };
}

test("a dialog without a field of its own puts the focus on its first visible control, not on the scrolling body", async () => {
  // 設定頁：沒有 autofocus、不是危險框
  const p = dialogPage();
  chromeFocusesTheScroller(p);
  p.S.status = { client: "not_running", job: null, league_phase: null, league_open: false, game_running: false, damaged_logins: [], match_history_sites: [], game_settings: null };
  p.S.groups = [{ id: 1, name: "預設" }, { id: 2, name: "副號" }];
  p.S.fields = FIELDS;
  const opened = p.fn("settingsDialog").settingsDialog();
  p.answer("GET", "/api/phone/devices", []);
  p.answer("GET", "/api/game-settings/location", { path: null, custom: false, detected: null, exists: false });
  p.answer("GET", "/api/backups", []);
  await opened;
  assert.equal(p.dom.activeElement, p.body.querySelector("select"), "the first control of the settings page (外觀), so typing and arrow keys act on something visible");

  // 編輯資料（窄視窗 375 寬時直接打字要進第一個欄位）
  p.dlg.close();
  p.fn("editDialog").editDialog(acct("A"));
  assert.equal(p.dom.activeElement, p.named("nickname"));

  // 開框時瀏覽器已經把焦點放在框裡的控制項：不動
  p.dlg.close();
  p.dlg.showModal = function () { this.open = true; p.dom.activeElement = p.cancel; };
  p.fn("editDialog").editDialog(acct("A"));
  assert.equal(p.dom.activeElement, p.cancel);
});

test("the first control skips what cannot take focus; a body with none puts the focus on the close or cancel button", () => {
  const p = dialogPage();
  chromeFocusesTheScroller(p);
  const { formDialog, h } = p.fn("formDialog, h");
  formDialog("跳過", [
    h("div", { hidden: true }, h("input", { name: "hidden-wrapper" })),
    h("button", { type: "button", disabled: true }, "停用"),
    h("a", {}, "沒有 href 的連結"),
    h("details", {}, h("summary", {}, "收合的"), h("input", { name: "inside-closed-details" })),
    h("input", { name: "later" }),
  ], async () => {});
  assert.equal(p.dom.activeElement.textContent, "收合的", "a closed details offers its summary, not what is inside it");

  formDialog("只有一句話", [h("p", {}, "沒有控制項")], async () => {});
  assert.equal(p.dom.activeElement, p.cancel, "the submit button is after 取消, so Enter does nothing risky");
  formDialog("只讀", [h("p", {}, "沒有控制項")], null);
  assert.deepEqual([p.dom.activeElement, p.cancel.textContent], [p.cancel, "關閉"]);
});

test("a danger confirmation keeps the focus on 取消 and a field with autofocus keeps it too, even when Chrome starts on the scroller", () => {
  const p = dialogPage();
  chromeFocusesTheScroller(p);
  const { formDialog, h } = p.fn("formDialog, h");
  formDialog("永久刪除", [h("input", { name: "first" })], async () => {}, "刪除", [], true);
  assert.equal(p.dom.activeElement, p.cancel, "not the first control inside it");

  // 新增帳號「已有紀錄」的版本：第一個控制項是「顯示那筆」，要打字的是 autofocus 的登入帳號
  p.dlg.close();
  p.S.groups = [{ id: 1, name: "預設" }];
  const { addDialog } = p.fn("addDialog");
  // 瀏覽器在 showModal 裡做 autofocus（有就放到那個欄位，沒有才是 Chrome 把焦點放在捲動區）：假 DOM 照做
  p.dlg.showModal = function () { this.open = true; p.dom.activeElement = p.body.querySelector("[autofocus]") ?? p.body; };
  addDialog({ name: "B#TW2", seen: null });
  assert.equal(p.dom.activeElement, p.named("login_name"), "autofocus decides; the first control (顯示那筆) does not take it");
  // 換內容（框已經開著）時 showModal 不會再跑，由程式把焦點放到 autofocus 的欄位
  addDialog({ name: "B#TW2", seen: null });
  assert.equal(p.dom.activeElement, p.named("login_name"));
});

test("a sub-dialog that finishes late does not replace a different dialog the user opened in the meantime", async () => {
  for (const [name, open, sent, follow] of [
    ["rename", (p) => p.body.findAll("backups")[0].children[1].children.find((b) => b.textContent === "改名").listeners.click(), ["PATCH", "/api/groups/2", { id: 2, name: "小號" }], []],
    ["delete", (p) => p.body.findAll("backups")[0].children[1].children.find((b) => b.textContent === "刪除").listeners.click(), ["DELETE", "/api/groups/2", { ok: true }],
      [["GET", "/api/groups", [{ id: 1, name: "預設" }]], ["GET", "/api/accounts", []]]],
  ]) {
    const p = await settingsPage();
    open(p);
    if (name === "rename") p.named("new_name").value = "小號";
    await p.submit();
    // 送出很慢：使用者強制關掉框，開了編輯資料、打了一些字
    p.dlg.close();
    p.fn("editDialog").editDialog(acct("A"));
    p.named("nickname").value = "打到一半的暱稱";
    p.answer(...sent);
    await tick();
    for (const [method, url, body] of name === "rename" ? [["GET", "/api/groups", [{ id: 1, name: "預設" }, { id: 2, name: "小號" }]]] : follow) { p.answer(method, url, body); await tick(); }
    await tick();
    assert.equal(p.title.textContent, "編輯資料", `${name}: the dialog the user is using stays`);
    assert.equal(p.named("nickname").value, "打到一半的暱稱", `${name}: what they typed is still there`);
    assert.ok(!p.requests.some((r) => r.url === "/api/backups"), `${name}: settings was not reopened`);
  }
});

test("coming back to settings from a rename or a cancelled delete puts the focus on the button that was pressed", async () => {
  const p = await settingsPage();
  const row = (list, i) => p.body.findAll("backups")[list].children[i];
  const button = (list, i, text) => row(list, i).children.find((b) => b.textContent === text);
  p.body.scrollTop = 200;
  button(1, 1, "改名").listeners.click();
  assert.equal(p.title.textContent, "欄位改名");
  p.cancel.onclick();
  await tick();
  p.answerSettings();
  await tick();
  assert.equal(p.title.textContent, "設定與備份");
  assert.equal(p.dom.activeElement, button(1, 1, "改名"), "the same row's 改名, not the top of the page");
  assert.equal(p.body.scrollTop, 200);

  button(0, 1, "刪除").listeners.click();
  p.cancel.onclick();
  await tick();
  p.answerSettings();
  await tick();
  assert.equal(p.dom.activeElement, button(0, 1, "刪除"), "a cancelled delete too");

  // 刪掉之後那一列已經不在：焦點留在第一個控制項，不出錯
  button(1, 0, "刪除").listeners.click();
  await p.submit();
  p.answer("DELETE", "/api/fields/1", { ok: true });
  await tick();
  p.answer("GET", "/api/fields", FIELDS.slice(1));
  await tick();
  p.answer("GET", "/api/accounts", []);
  await tick();
  p.answerSettings();
  await tick();
  assert.equal(p.title.textContent, "設定與備份");
  assert.equal(p.dom.activeElement, p.body.querySelector("select"));
});

test("the pairing code's expiry is written to the minute like the other times on the settings page", async () => {
  const p = await settingsPage();
  p.button("配對手機…").listeners.click();
  p.answer("POST", "/api/phone/pair", { code: "123456", expires_at: new Date(2026, 10, 15, 23, 14, 34).getTime(), url: "http://100.64.0.1:8788/" });
  await tick();
  assert.match(plainSpaces(p.body.textContent), /配對碼：123456（2026\/11\/15 23:14 前有效）/);
});

test("reopening a dialog starts at the top even when the browser puts the old scroll position back as it shows it", () => {
  const p = dialogPage();
  // 瀏覽器：重新顯示時把上次的捲動位置放回來（實測：設定捲到底、關掉再開，還在底）。重設要排在 showModal 之後才有用
  let remembered = 0;
  p.dlg.showModal = function () { this.open = true; p.body.scrollTop = remembered; };
  const { formDialog, h } = p.fn("formDialog, h");
  formDialog("很長", [h("p", {}, "內容")], null);
  p.body.scrollTop = 480;
  remembered = 480;
  p.dlg.close();
  formDialog("再開", [h("p", {}, "內容")], null);
  assert.equal(p.body.scrollTop, 0);
  // 假 DOM 沒有版面：真正的 scrollHeight、關著時設了值重開會被還原，這一條只鎖住「showModal 之後才歸零」的先後
});

test("顯示那筆: when who is signed in changed it starts over from the new status; when the status cannot be read the error stays in the form", async () => {
  const p = dialogPage();
  const base = { job: null, league_phase: null, league_open: false, game_running: false, damaged_logins: [], match_history_sites: [] };
  const signedIn = { ...base, client: "signed_in", current_riot_id: "B#TW2", current_login_name: "B-login", current_account_id: "B" };
  p.S.status = signedIn;
  await p.load([acct("A"), acct("B")]);
  const { addFromRiotDialog } = p.fn("addFromRiotDialog");

  // 身分變了（框開著時換了別的帳號登入）：框關掉，用新的狀態重開新增流程，不去建立紀錄
  addFromRiotDialog();
  p.button("顯示那筆").listeners.click();
  await tick();
  p.answer("GET", "/api/status", { ...base, client: "signed_in", current_riot_id: "C#TW2", current_login_name: "c-login", current_account_id: null });
  await tick();
  await tick();
  assert.equal(p.title.textContent, "新增帳號");
  assert.match(p.body.textContent, /目前登入：C#TW2。加入後會儲存/);
  assert.ok(!p.requests.some((r) => r.url === "/api/accounts/from-riot"), "nothing was created for the other account");

  // 讀不到名稱：錯誤寫在這個框裡，框還開著、打的字還在、按鈕沒卡在處理中；已經在手動建立的框裡，就不再建議「選手動建立紀錄」
  p.S.status = signedIn;
  addFromRiotDialog();
  p.named("login_name").value = "打到一半";
  p.button("顯示那筆").listeners.click();
  await tick();
  p.answer("GET", "/api/status", { ...base, client: "signed_in", current_riot_id: null, current_login_name: null, current_account_id: null });
  await tick();
  assert.equal(p.title.textContent, "手動建立帳號紀錄");
  assert.equal(p.dlg.open, true);
  assert.equal(p.error.hidden, false);
  assert.equal(p.error.textContent, "Riot 已登入，但尚未提供可辨識的名稱。請稍後再讀取。");
  assert.deepEqual([p.ok.disabled, p.cancel.disabled, p.named("login_name").value], [false, false, "打到一半"]);

  // 第一步（新增帳號）的同一個錯誤，還有「手動建立紀錄」可選
  p.S.status = { ...base, client: "signed_in", current_riot_id: "New#TW2", current_login_name: "new-login", current_account_id: null };
  addFromRiotDialog();
  assert.equal(p.title.textContent, "新增帳號");
  await p.submit();
  p.answer("GET", "/api/status", { ...base, client: "signed_in", current_riot_id: null, current_login_name: null, current_account_id: null });
  await tick();
  assert.equal(p.error.textContent, "Riot 已登入，但尚未提供可辨識的名稱。請稍後再讀取，或選「手動建立紀錄」。");
});

test("the goal editor shows only the fields the chosen tier uses", async () => {
  const p = await listed([acct("A")]);
  await p.startEditing(p.S.accounts.get("A"), "goal", "goal_solo");
  const editor = p.row("A").querySelector(".editor");
  const [tier, division] = editor.querySelectorAll("select");
  const lp = editor.querySelector("input");
  const choose = (t, d = "") => { tier.value = t; division.value = d; tier.listeners.change(); };
  const shown = () => [!division.hidden, !lp.hidden, !lp.disabled];
  choose("");
  assert.deepEqual(shown(), [false, false, false], "無目標: only the first menu is left");
  choose("GOLD");
  assert.deepEqual(shown(), [true, true, false], "LP waits, greyed, for a division");
  choose("GOLD", "II");
  assert.deepEqual(shown(), [true, true, true]);
  choose("MASTER");
  assert.deepEqual(shown(), [false, true, true], "no divisions above Diamond");
});

// ---- 清單就地更新：背景更新不重建沒變的列，變了的列沿用原本的節點 ----

const rank = (extra = {}) => ({ state: "NotFetched", tier: null, division: null, lp: null, synced_at: null, last_error: null, ...extra });
/** 畫得出整列的合成帳號 */
const acct = (id, extra = {}) => ({
  id, nickname: `合成${id}`, nickname_auto: false, lock_reason: null, custom_fields: {}, riot_id: `${id}#TW2`, region: "TW2",
  login_name: `${id}-login`, has_password: true, group_id: 1, lifecycle: "Active", pinned: false, notes: "",
  opgg_url: null, match_history: [], goal_solo: null, goal_flex: null, goal_solo_met: null, goal_flex_met: null,
  rank_solo: rank(), rank_flex: rank(), status: { synced_at: null, last_error: null }, session: "Linked", session_verified_at: null,
  last_used_at: null, created_at: 1, updated_at: 1, ...extra,
});
/** 已連線、客戶端沒開的頁面，清單載入這些帳號並畫好 */
async function listed(accounts) {
  const p = page();
  p.S.status = { client: "not_running", job: null, league_phase: null, league_open: false, game_running: false, damaged_logins: [], match_history_sites: [] };
  await p.load(accounts);
  p.renderList();
  return p;
}
/** 背景更新：另一個分頁或同步改了資料，清單重新讀取後重畫 */
async function background(p, accounts) {
  await p.load(accounts);
  p.renderList();
}

test("a background update while editing a note keeps the same editor, draft and focus", async () => {
  const p = await listed([acct("A", { notes: "舊備註" }), acct("B")]);
  p.S.editing.set("A", { kind: "notes" });
  p.renderList();
  const ta = p.row("A").querySelector("textarea");
  ta.value = "打到一半的草稿";
  ta.focus();
  // 別的分頁改了這筆的區服、連備註都改了；牌位也剛同步
  await background(p, [acct("A", { notes: "別處的備註", region: "JP1", rank_solo: rank({ state: "Ranked", tier: "GOLD", division: "II", lp: 40, synced_at: 5 }), updated_at: 2 }), acct("B")]);
  assert.equal(p.row("A").querySelector("textarea"), ta, "same textarea node");
  assert.equal(ta.value, "打到一半的草稿", "the draft is not overwritten by the other tab's note");
  assert.equal(p.dom.activeElement, ta, "still focused: the editor never left the page");
  assert.match(p.row("A").textContent, /JP1/, "the rest of the row did update");
  assert.match(p.row("A").textContent, /40 LP/);
});

test("only the row whose data changed is redrawn, and it keeps its buttons so a press in progress still lands", async () => {
  const p = await listed([acct("A"), acct("B")]);
  const rowA = p.row("A");
  const rowB = p.row("B");
  const nodesA = rowA.descendants();
  const star = rowB.querySelector(".pin");
  p.focus(star);
  await background(p, [acct("A"), acct("B", { notes: "別處加的備註", updated_at: 2 })]);
  assert.equal(p.row("A"), rowA);
  assert.ok(rowA.descendants().every((n, i) => n === nodesA[i]) && rowA.descendants().length === nodesA.length, "untouched row: every node is the same");
  assert.equal(p.row("B"), rowB);
  assert.equal(rowB.querySelector(".pin"), star, "the star under the pointer is the same button");
  assert.equal(p.dom.activeElement, star);
  assert.match(rowB.textContent, /別處加的備註/);
  // 沿用的按鈕拿到的是新資料的處理
  star.listeners.click();
  const sent = p.requests.find((r) => r.method === "PATCH");
  assert.equal(sent.url, "/api/accounts/B");
  assert.deepEqual(JSON.parse(sent.body), { pinned: true });
});

test("a row being edited that a search hides comes back with the same editor and draft when the search is cleared", async () => {
  const p = await listed([acct("A"), acct("B")]);
  p.S.editing.set("A", { kind: "notes" });
  p.renderList();
  const box = p.row("A").querySelector(".editor");
  box.querySelector("textarea").value = "草稿";
  p.S.query = "合成B";
  p.renderList();
  assert.equal(p.row("A"), undefined, "hidden by the search");
  assert.ok(!p.ids["#hidden-drafts"].hidden);
  assert.match(p.ids["#hidden-drafts"].textContent, /合成A/);
  p.S.query = "";
  p.renderList();
  assert.equal(p.row("A").querySelector(".editor"), box);
  assert.equal(box.querySelector("textarea").value, "草稿");
  assert.ok(p.ids["#hidden-drafts"].hidden);
});

test("an open account menu survives a background update: same menu, same scroll position", async () => {
  const p = await listed([acct("A"), acct("B")]);
  p.viewport(1024, 400);
  p.S.openMenu = "A";
  p.renderList();
  const menu = p.row("A").querySelector(".menu-list");
  menu.scrollTop = 40;
  const maxHeight = menu.style.maxHeight;
  assert.match(maxHeight, /^\d+px$/);
  const item = menu.querySelector("button");
  p.focus(item);
  await background(p, [acct("A", { notes: "別處加的備註", updated_at: 2 }), acct("B", { region: "JP1", updated_at: 2 })]);
  assert.equal(p.row("A").querySelector(".menu-list"), menu);
  assert.equal(menu.scrollTop, 40);
  assert.equal(menu.style.maxHeight, maxHeight, "the height limit set when the menu opened is still there (without it the scroll position resets)");
  assert.equal(p.dom.activeElement, item);
});

// 搜尋時群組的數字不動（搜到 0 筆還寫 16／9／4／3）、看不出別的分類有沒有命中；狀態行把 LoL 的狀態說兩次；
// 助手斷線時狀態行看起來還像即時的；兩個目標同一格分不出誰是誰；封存的列跟使用中長得一樣
test("counts follow the search, the status line says each thing once, and shelved rows are not dressed like active ones", async () => {
  const p = await listed([
    acct("A", { nickname: "金牌", group_id: 1 }), acct("B", { nickname: "銀牌", group_id: 2 }),
    acct("T", { nickname: "金色舊號", lifecycle: "Archived" }), acct("R", { nickname: "封存的", lifecycle: "Archived" }),
  ]);
  p.S.groups = [{ id: 1, name: "預設" }, { id: 2, name: "副號" }];
  p.renderList();
  const groupCounts = () => p.ids["#groups"].children.map((b) => b.textContent);
  assert.deepEqual(groupCounts(), ["全部2", "預設1", "副號1"]);
  assert.deepEqual(JSON.parse(JSON.stringify(p.viewCounts())), { active: 2, archived: 2 });
  p.S.query = "金";
  p.renderList();
  assert.deepEqual(groupCounts(), ["全部1", "預設1", "副號0"], "group counts are of what the search matches");
  assert.deepEqual(JSON.parse(JSON.stringify(p.viewCounts())), { active: 1, archived: 1 }, "and so are the category counts");
  p.S.query = "舊號";
  p.renderList();
  assert.equal(p.ids["#empty-text"].textContent, "找不到符合「舊號」的帳號。封存有 1 筆符合", "says where else it matched");
  p.S.query = "";
  // 這個分類一筆都沒有：不畫一排 0
  p.S.view = "archived";
  await p.load([acct("A")]);
  p.renderList();
  assert.equal(p.ids["#groups"].hidden, true);
  p.S.view = "active";
  // 狀態行
  p.S.status = { client: "signed_in", current_account_id: "A", league_phase: "ChampSelect", league_open: true, switch_lock: "選角中，現在不能切換帳號", damaged_logins: [] };
  p.renderClientLine();
  assert.equal(p.ids["#client-line"].textContent, "目前登入：合成A · LoL：選角中，現在不能切換帳號", "the LoL state is said once");
  p.S.connected = false;
  p.renderClientLine();
  assert.ok(p.ids["#client-line"].textContent.startsWith("最後已知（助手未連線）："), "a stale line says it is stale");
  p.S.connected = true;
  // 彈性目標寫明彈性
  await p.load([acct("A", { goal_solo: { tier: "GOLD", division: "I", lp: null }, goal_solo_met: false, goal_flex: { tier: "SILVER", division: "I", lp: null }, goal_flex_met: true, updated_at: 5 }),
    acct("R", { lifecycle: "Archived" }), acct("P", { lifecycle: "Archived", pinned: true })]);
  p.renderList();
  const goals = p.row("A").findAll("goal").map((g) => g.textContent);
  assert.deepEqual(goals, ["目標 金 I", "彈性已達標 銀 I"]);
  // 封存的列：不給置頂（已置頂的照畫，才取消得掉）
  p.S.view = "archived";
  p.renderList();
  assert.equal(p.row("R").querySelector(".pin"), null);
  assert.ok(p.row("P").querySelector(".pin"), "an already starred one can still be unstarred");
  assert.equal(p.row("R").dataset.shelved, "", "marked so the stylesheet can draw it a step fainter");
  // 群組篩選切分類時會保留：分類上的筆數也只算那個群組的，按鈕寫幾筆點進去就看到幾筆
  p.S.view = "active";
  await p.load([acct("A", { group_id: 1 }), acct("B", { group_id: 2 }), acct("T", { lifecycle: "Archived", group_id: 1 })]);
  p.S.group = 2;
  p.renderList();
  assert.deepEqual(JSON.parse(JSON.stringify(p.viewCounts())), { active: 1, archived: 0 });
  p.S.query = "合成A";
  p.renderList();
  assert.equal(p.ids["#empty-text"].textContent, "找不到符合「合成A」的帳號。這個分類的其他群組有 1 筆符合");
  p.S.query = "";
  p.S.group = null;
  // 分類只有兩個，筆數也只算這兩個
  const html = fs.readFileSync(path.join(__dirname, "../web/index.html"), "utf8");
  assert.deepEqual([...html.matchAll(/data-view="(\w+)"[^>]*>([^<]+)</g)].map((m) => `${m[1]}:${m[2]}`), ["active:使用中", "archived:封存"]);
});

// 第一次開啟只有一行灰字，說的按鈕（「新增」「匯入」）還不在畫面上；尚未授權時同一句話上下各出現一次
test("with no accounts at all the empty state carries its own buttons; when unauthorized it does not repeat the notice", async () => {
  const p = await listed([]);
  assert.equal(p.ids["#empty"].hidden, false);
  assert.equal(p.ids["#empty-actions"].hidden, false, "the next step is a button right here");
  assert.match(p.ids["#empty-text"].textContent, /新增帳號/, "names the button as it is labelled");
  p.S.query = "zzz";
  p.renderList();
  assert.equal(p.ids["#empty-actions"].hidden, true, "a search with no hits is not a first run");
  assert.match(p.ids["#empty-text"].textContent, /找不到符合「zzz」/);
  p.S.query = "";
  p.S.authorized = false;
  p.renderList();
  p.renderBanners();
  assert.equal(p.ids["#empty"].hidden, true, "the notice above already says what to do");
  assert.equal(p.ids["#notices"].children.length, 1);
  for (const id of ["#add", "#import", "#settings"]) assert.equal(p.ids[id].disabled, true, `${id} would only fail`);
});

// 沒有資料的東西不該比資料大聲（挑剔使用者檢視兩輪都列）：每列的「設定目標」「＋ 備註」「用途 —」「＋ 欄位」平常不畫。
// 用 data-quiet 標出來，樣式表在滑到那一列或焦點在裡面時才顯示（位置照留，出現時不動版面）；空的自訂欄位收合時不佔位置
test("empty invitations are marked quiet, and empty custom fields are not drawn until expanded or edited", async () => {
  const p = await listed([acct("A", { custom_fields: { 1: "練習" } }), acct("B", { notes: "有備註", goal_solo: { tier: "GOLD", division: "I", lp: null }, goal_solo_met: false, custom_fields: { 1: "a", 2: "b" } }), acct("C", { custom_fields: { 9: "已刪除欄位留下的值" } })]);
  p.S.fields = [{ id: 1, name: "用途" }, { id: 2, name: "縣市" }];
  p.renderList();
  const a = p.row("A"), b = p.row("B");
  const quiet = (el) => el.dataset.quiet === "";
  const title = (row) => row.findAll("custom-cell")[0].children[0];
  assert.equal(title(a).textContent, "自訂欄位");
  assert.ok(!quiet(title(a)), "a filled field is data, so its heading shows");
  assert.ok(quiet(title(p.row("C"))), "a value left behind by a deleted field is not drawn, so the heading stays quiet");
  // 沒有補充資料的列標 data-plain（窄版收掉整個第二排），新增入口改在「更多」選單；有資料的列沒有這兩項
  const menu = (id) => { p.S.openMenu = id; const acc = p.S.accounts.get(id); return p.moreMenu(acc, (k) => k, false).findAll("menu-list")[0].children.filter((c) => c.attributes?.role === "menuitem").map((c) => c.textContent); };
  assert.equal(p.row("C").dataset.plain, "", "no notes and no value for a field that still exists");
  assert.equal(a.dataset.plain, undefined);
  assert.ok(menu("C").includes("新增備註") && menu("C").includes("填自訂欄位"));
  assert.ok(!menu("A").includes("新增備註"), "a row that shows its notes cell has the invitation right there");
  p.S.openMenu = null;
  assert.ok(quiet(a.findAll("notes-section")[0]), "no note: the whole cell (label and ＋ 備註) is an invitation");
  assert.ok(!quiet(b.findAll("notes-section")[0]), "a note is data");
  assert.ok(quiet(a.querySelector("[data-key=\"A:goal_solo\"]")), "設定目標 is an invitation");
  assert.ok(!quiet(b.querySelector("[data-key=\"B:goal_solo\"]")), "a goal is data");
  assert.ok(quiet(a.findAll("cf-add")[0]) && quiet(b.findAll("cf-add")[0]), "＋ 欄位 is always an invitation");
  const cfs = (row) => row.findAll("cf").map((cf) => [cf.children[0].textContent, cf.hidden]);
  assert.deepEqual(cfs(a), [["用途", false], ["縣市", true]], "the empty field takes no room while collapsed");
  assert.deepEqual(cfs(b), [["用途", false], ["縣市", false]]);
  const moreA = a.findAll("cf-more")[0];
  assert.equal(moreA.hidden, false);
  assert.equal(moreA.textContent, "1 欄未填");
  assert.ok(quiet(moreA), "only empty fields are left out: that is an invitation, not data");
  assert.equal(b.findAll("cf-more")[0].hidden, true, "nothing left out");
  // 展開：空的欄位出現（可以點來填），按鈕變成「收合」
  moreA.listeners.click();
  assert.deepEqual(cfs(p.row("A")), [["用途", false], ["縣市", false]]);
  assert.equal(p.row("A").findAll("cf-more")[0].textContent, "收合");
  assert.ok(!quiet(p.row("A").findAll("cf-more")[0]));
  p.row("A").findAll("cf-more")[0].listeners.click();
  // 收合著直接編輯空的那一欄（新增欄位之後自動開編輯）：那一欄出現，並頂替最後一個放得下的欄位——
  // 顯示的欄數不變，開始編輯那一下這一列不會變高、取消又縮回去
  p.S.editing.set("A", { kind: "custom", field: "2" });
  p.renderList();
  assert.deepEqual(cfs(p.row("A")), [["用途", true], ["縣市", false]]);
  assert.equal(p.row("A").findAll("cf-more")[0].textContent, "還有 1 項", "the field it stands in for is counted as left out");
  // 開始編輯空的備註：那一格不再是安靜的（編輯框要看得到）
  p.S.editing.set("A", { kind: "notes" });
  p.renderList();
  assert.ok(!quiet(p.row("A").findAll("notes-section")[0]));
  const css = fs.readFileSync(path.join(__dirname, "../web/style.css"), "utf8");
  assert.match(css, /@media \(hover: hover\) \{[^}]*:not\(:hover\):not\(:focus-within\) \[data-quiet\][^}]*opacity: 0/, "hidden only where there is a pointer to hover with; touch screens always show them; the space stays reserved and they stay focusable");
  assert.doesNotMatch(css, /\[data-quiet\] \{ visibility: hidden/, "visibility would take them out of the Tab order: keyboard users could not reach them");
});

// 挑剔使用者檢視（2026-11-15）：點備註那一列從 141px 變 222px（自訂欄位 262px），下面所有列一起下移。
// 編輯框改成浮在原位上：原內容留著當隱形的佔位、撐住原本的高度，編輯框是它旁邊絕對定位的兄弟節點
test("an open inline editor floats over an invisible copy of what it replaced, so the row keeps its height", async () => {
  const p = await listed([acct("A", { notes: "兩行\n備註", custom_fields: { 1: "練習" }, goal_solo: { tier: "GOLD", division: "I", lp: null }, goal_solo_met: false, goal_solo_left: 120 })]);
  p.S.fields = [{ id: 1, name: "用途" }];
  const open = (kind, field) => {
    p.S.editing.set("A", { kind, field });
    p.renderList();
    const editor = p.row("A").querySelector(".editor");
    assert.ok(editor, `${kind}: editor is in the row`);
    return editor.parentNode;
  };
  const inert = (ghost, what) => {
    assert.ok(ghost.classList.contains("ghost"), `${what}: the copy is marked as a ghost`);
    assert.equal(ghost.getAttribute("aria-hidden"), "true", `${what}: hidden from screen readers`);
    for (const n of [ghost, ...ghost.children.filter((c) => c.nodeType === 1)]) {
      assert.equal(n.dataset.key, undefined, `${what}: never mistaken for the real control when rows are morphed`);
      assert.notEqual(n.getAttribute("tabindex"), "0", `${what}: Tab does not stop on it`);
      if (n.tagName === "button") assert.ok(n.hasAttribute("disabled"), `${what}: cannot be clicked`);
    }
  };
  let cell = open("notes");
  assert.ok(cell.classList.contains("editing") && cell.classList.contains("notes-cell"));
  assert.equal(cell.children.length, 2);
  assert.equal(cell.children[0].textContent, "兩行\n備註", "the note stays in place to hold the cell's height");
  inert(cell.children[0], "notes");
  cell = open("custom", "1");
  assert.equal(cell.tagName, "dd");
  assert.ok(cell.classList.contains("editing"));
  assert.equal(cell.children[0].textContent, "練習");
  inert(cell.children[0], "custom field");
  cell = open("goal", "goal_solo");
  assert.ok(cell.classList.contains("editing"));
  assert.match(cell.children[0].textContent, /目標 金 I/, "the goal and its progress bar stay in place");
  inert(cell.children[0], "goal");
  // 還沒有彈性目標：原位沒有東西可留，編輯框掛在一個不佔高度的錨點上
  cell = open("goal", "goal_flex");
  assert.ok(cell.classList.contains("editing") && cell.dataset.bare === "", "marked by an attribute, not a class: the class is the cell's identity when rows are morphed");
  assert.equal(cell.children.length, 1);
  // 結束編輯：佔位消失，原本的控制項回來、可以再點
  p.stopEditing("A");
  assert.equal(p.row("A").findAll("ghost").length, 0);
  assert.equal(p.row("A").querySelector(".notes").getAttribute("tabindex"), "0");
  const css = fs.readFileSync(path.join(__dirname, "../web/style.css"), "utf8");
  assert.match(css, /\.editing > \.ghost \{ visibility: hidden; \}/, "the copy takes up its space without showing");
  assert.match(css, /\.editing > \.editor \{\s*position: absolute;/, "the editor is out of flow: it cannot push the rows below");
  assert.match(css, /\.editing\[data-bare\] \{ height: 0; \}/, "an anchor with nothing to hold takes no height");
  assert.match(css, /main \{ padding: var\(--space-6\) var\(--gutter\) var\(--page-end\);/, "room below the last row for its floating editor");
});

// 編輯彈性目標途中，別處把它從無設成有（或清掉）：外層那一格要認得出是同一格，編輯框、選好的值與焦點都留著（U5）
test("a background update that sets or clears the flex goal keeps the open goal editor", async () => {
  const p = await listed([acct("A"), acct("B", { goal_flex: { tier: "GOLD", division: "I", lp: null }, goal_flex_met: false })]);
  p.S.editing.set("A", { kind: "goal", field: "goal_flex" });
  p.S.editing.set("B", { kind: "goal", field: "goal_flex" });
  p.renderList();
  const edA = p.row("A").querySelector(".editor"), edB = p.row("B").querySelector(".editor");
  assert.equal(edA.parentNode.dataset.bare, "");
  assert.equal(edB.parentNode.dataset.bare, undefined);
  await background(p, [acct("A", { goal_flex: { tier: "SILVER", division: "I", lp: null }, goal_flex_met: false, updated_at: 2 }), acct("B", { goal_flex: null, updated_at: 2 })]);
  assert.equal(p.row("A").querySelector(".editor"), edA, "none → set elsewhere: same editor");
  assert.equal(p.row("B").querySelector(".editor"), edB, "set → cleared elsewhere: same editor");
  assert.equal(edA.parentNode.dataset.bare, undefined, "A now has a goal line to hold its place");
  assert.equal(edB.parentNode.dataset.bare, "", "B has nothing left to hold");
});

// 單雙還沒有目標：原位是「設定目標」那顆按鈕本身，留作佔位時不能按、Tab 不會停
test("with no solo goal yet, the 設定目標 button itself is the inert placeholder under the editor", async () => {
  const p = await listed([acct("A")]);
  p.S.editing.set("A", { kind: "goal", field: "goal_solo" });
  p.renderList();
  const cell = p.row("A").querySelector(".editor").parentNode;
  const held = cell.children[0];
  assert.equal(held.tagName, "button");
  assert.equal(held.textContent, "設定目標");
  assert.ok(held.classList.contains("ghost") && held.hasAttribute("disabled") && held.getAttribute("tabindex") === "-1" && held.dataset.key === undefined);
});

// 挑剔使用者檢視（2026-11-15）量到四種沒設計過的折行：「藍粉」跟數字拆成兩行、重新整理圖示自己掉到下一行、
// 名稱太長時星號自己佔一行、標記跟名稱混在一起折成三行。折行只能發生在整組之間
test("row text wraps only between whole items: a number stays with its label, the refresh icon with the time, the star with the name", async () => {
  const now = Date.now();
  const p = page();
  p.setNow(now);
  p.S.status = { client: "signed_in", current_account_id: "A", job: null, league_phase: null, league_open: false, game_running: false, damaged_logins: [], match_history_sites: [] };
  await p.load([acct("A", {
    lock_reason: "先別開", status: { synced_at: now, last_error: null, level: 188, champions: 171, skins: 204, blue_essence: 1234567 },
    rank_flex: rank({ state: "Ranked", tier: "EMERALD", division: "II", lp: 55, synced_at: now - 7 * 60_000 }),
  })]);
  p.renderList();
  const row = p.row("A");
  const groups = row.findAll("nb").map((e) => e.textContent);
  for (const item of ["Lv 188", "英雄 171", "造型 204", "藍粉 1,234,567", "彈性 翡翠 II · 55 LP"]) assert.ok(groups.includes(item), `${item} in ${JSON.stringify(groups)}`);
  const time = row.querySelector("[data-ago]").parentNode;
  assert.ok(time.classList.contains("nb"), "the time and the refresh button are one unbreakable group");
  assert.ok(time.children.some((c) => c.tagName === "button" && c.attributes["aria-label"] === "更新牌位與狀態"));
  const title = row.querySelector(".pin").parentNode;
  assert.ok(title.classList.contains("title") && title.textContent.includes("合成A"), "the star sits in the same box as the name");
  const chips = row.findAll("chips")[0];
  assert.deepEqual(chips.children.map((c) => c.textContent), ["先別開", "目前登入"], "markers are one group after the name");
  // 間隔的點前面是不換行空格：點黏在前一項後面，不會掉到下一行開頭
  assert.ok(row.querySelector(".status-summary").textContent.startsWith("Lv 188 · 英雄 171"), row.querySelector(".status-summary").textContent);
  // 目前登入、只讀過單雙：彈性那行後面只有重新整理圖示，跟牌位同一組，中間不多一個點
  await p.load([acct("A", { rank_solo: rank({ state: "Unranked" }), updated_at: 2 })]);
  p.renderList();
  const flex = p.row("A").findAll("sub").find((e) => e.textContent.startsWith("彈性"));
  assert.equal(flex.textContent.trim(), "彈性 尚未取得", "no dangling separator before the lone refresh button");
  assert.ok(flex.querySelector("button"), "the refresh button is still there");
  // 兩個佇列都沒讀過：只寫一行「牌位尚未取得」，不再重複「單雙／彈性 尚未取得」；重新整理圖示還在、前面沒有多的點
  await p.load([acct("A", { updated_at: 3 })]);
  p.renderList();
  const never = p.row("A").findAll("rank")[0];
  assert.equal(never.findAll("value")[0].textContent, "牌位尚未取得");
  assert.equal(never.findAll("value")[0].dataset.none, "", "no data is drawn quieter than data");
  assert.ok(!never.textContent.includes("彈性") && !never.textContent.includes("·"), never.textContent);
  assert.ok(never.querySelector("[data-key=\"A:refresh\"]") ?? never.findAll("icon-btn")[0], "the refresh button is still there");
  // 卡片：星號與名稱同一組
  const card = p.renderCard(p.S.accounts.get("A"));
  assert.ok(card.querySelector(".pin").parentNode.classList.contains("title"));
  const css = fs.readFileSync(path.join(__dirname, "../web/style.css"), "utf8");
  assert.match(css, /\.nb \{ white-space: nowrap; \}/);
  assert.match(css, /\.chip\.account-lock-chip \{[^}]*min-height: 0/, "the lock marker is a button: without this it is 40px tall and breaks the row of markers");
});

// 2026-12-14 作者：「網頁上也沒顯示勝敗場」——勝敗原本只在帳號狀態對話框和手機頁，電腦版的列表、卡片看不到
test("desktop list and card show this season's record next to each rank; no record, nothing drawn", async () => {
  const now = Date.now();
  const p = page();
  p.setNow(now);
  p.S.status = { client: "not_running", job: null, damaged_logins: [], match_history_sites: [] };
  await p.load([
    acct("A", {
      rank_solo: rank({ state: "Ranked", tier: "EMERALD", division: "III", lp: 22, wins: 133, losses: 122, synced_at: now }),
      rank_flex: rank({ state: "Ranked", tier: "PLATINUM", division: "III", lp: 65, wins: 17, losses: 10, synced_at: now }),
    }),
    // 部署前讀的牌位沒有勝敗欄位；打過 0 場也不畫
    acct("B", {
      rank_solo: rank({ state: "Ranked", tier: "GOLD", division: "II", lp: 35, synced_at: now }),
      rank_flex: rank({ state: "Ranked", tier: "SILVER", division: "I", lp: 0, wins: 0, losses: 0, synced_at: now }),
    }),
  ]);
  p.renderList();
  const solo = p.row("A").findAll("solo")[0];
  assert.equal(solo.findAll("record")[0]?.textContent, "133勝 122負 52%", solo.textContent);
  const flex = p.row("A").findAll("nb").find((e) => e.textContent.startsWith("彈性"));
  assert.equal(flex.textContent, "彈性 白金 III · 65 LP 17勝 10負 63%", "the flex record stays in the flex group");
  assert.equal(p.row("B").findAll("record").length, 0, p.row("B").textContent);
  const card = p.renderCard(p.S.accounts.get("A"));
  assert.equal(card.findAll("lp")[0].findAll("record")[0]?.textContent, "133勝 122負 52%", "the card puts the solo record under the LP");
  assert.ok(card.findAll("record").some((e) => e.textContent === "17勝 10負 63%"), "the card's flex line has its record too");
  assert.equal(p.renderCard(p.S.accounts.get("B")).findAll("record").length, 0);
  // 哪天讀的放在提示裡；一週以前讀的直接寫出來（換季後沒登入的號，上一季的戰績不像這一季的）
  assert.equal(solo.findAll("record")[0].attributes.title, `${p.readDay(now)} 讀到`);
  const old = now - 30 * 86_400_000;
  await p.load([acct("A", { rank_solo: rank({ state: "Ranked", tier: "GOLD", division: "I", lp: 5, wins: 3, losses: 1, synced_at: old }), updated_at: 9 })]);
  p.renderList();
  assert.equal(p.row("A").findAll("solo")[0].findAll("record")[0].textContent, `3勝 1負 75%（${p.readDay(old)} 讀到）`);
});

test("a queue read a day or more before the other says when, so the row's one time doesn't vouch for both", async () => {
  const now = Date.now();
  const p = page();
  p.setNow(now);
  p.S.status = { client: "not_running", job: null, damaged_logins: [], match_history_sites: [] };
  const flexRead = now - 3 * 86_400_000;
  await p.load([
    // 從別的帳號查到的單雙：敗場不明。彈性那次沒查到，留著三天前登入時讀的
    acct("A", {
      rank_solo: rank({ state: "Ranked", tier: "GOLD", division: "IV", lp: 30, wins: 16, losses: null, synced_at: now }),
      rank_flex: rank({ state: "Ranked", tier: "SILVER", division: "I", lp: 12, wins: 5, losses: 5, synced_at: flexRead }),
    }),
    acct("B", {
      rank_solo: rank({ state: "Ranked", tier: "GOLD", division: "IV", lp: 30, wins: 16, losses: null, synced_at: flexRead }),
      rank_flex: rank({ state: "Ranked", tier: "SILVER", division: "I", lp: 12, wins: 5, losses: null, synced_at: now }),
    }),
  ]);
  p.renderList();
  const flex = (id) => p.row(id).findAll("nb").find((e) => e.textContent.startsWith("彈性")).textContent;
  assert.equal(p.row("A").findAll("solo")[0].findAll("record").length, 0, "losses unknown: no win rate");
  assert.equal(flex("A"), `彈性 銀 I · 12 LP 5勝 5負 50%（${p.readDay(flexRead)} 讀到）`);
  assert.equal(p.row("B").findAll("solo")[0].findAll("record")[0]?.textContent, `（${p.readDay(flexRead)} 讀到）`, "without a record the date still shows");
  assert.equal(flex("B"), "彈性 銀 I · 12 LP");
  const lp = p.renderCard(p.S.accounts.get("B")).findAll("lp")[0];
  assert.equal(lp.findAll("record")[0]?.textContent, `（${p.readDay(flexRead)} 讀到）`, "the card's solo rank too");
});

test("relative times tick in place without redrawing the row", async () => {
  const now = Date.now();
  const p = page();
  p.setNow(now);
  p.S.status = { client: "not_running", job: null, damaged_logins: [], match_history_sites: [] };
  await p.load([acct("A", { rank_solo: rank({ state: "Unranked", synced_at: now - 30_000 }) })]);
  p.renderList();
  const row = p.row("A");
  const span = row.querySelector("[data-ago]");
  assert.equal(span.textContent, "剛剛更新");
  p.setNow(now + 10 * 60_000);
  p.tickAgo();
  assert.equal(span.textContent, "10 分鐘前更新");
  assert.equal(p.row("A"), row);
  assert.equal(row.querySelector("[data-ago]"), span);
});

test("starting to edit another goal replaces the goal editor; cancelling and reopening the same field starts a fresh one", async () => {
  const p = await listed([acct("A", { goal_solo: { tier: "GOLD" }, goal_flex: { tier: "SILVER" } })]);
  await p.startEditing(p.S.accounts.get("A"), "goal", "goal_solo");
  const solo = p.row("A").querySelector(".editor");
  assert.equal(solo.querySelector("select").children.find((o) => o.attributes.selected !== undefined)?.attributes.value, "GOLD");
  // 小 DOM 的下拉選單沒有 value：照瀏覽器會顯示的值填上（沒改過，不算草稿）
  const [tier, division] = solo.querySelectorAll("select");
  Object.assign(tier, { value: "GOLD" });
  Object.assign(division, { value: "" });
  Object.assign(solo.querySelector("input"), { value: "" });
  await p.startEditing(p.S.accounts.get("A"), "goal", "goal_flex");
  const flex = p.row("A").querySelector(".editor");
  assert.notEqual(flex, solo);
  assert.equal(flex.querySelector("select").children.find((o) => o.attributes.selected !== undefined)?.attributes.value, "SILVER");
  p.stopEditing("A");
  assert.equal(p.row("A").querySelector(".editor"), null);
  await p.startEditing(p.S.accounts.get("A"), "goal", "goal_flex");
  assert.notEqual(p.row("A").querySelector(".editor"), flex, "a new edit gets a new editor, not the closed one");
});
test("game settings items appear only on the signed-in row with LoL open, and apply follows the assistant's lock", () => {
  const p = page();
  const a = { id: "g1", nickname: "合成主號", lifecycle: "Active", custom_fields: {}, match_history: [] };
  const other = { ...a, id: "g2", nickname: "合成小號" };
  const items = (acc) => { p.S.openMenu = acc.id; return p.moreMenu(acc, (k) => k, false).findAll("menu-list")[0].children.filter((c) => c.attributes?.role === "menuitem"); };
  const labels = (acc) => items(acc).map((c) => c.textContent);
  p.S.status = { client: "signed_in", current_account_id: "g1", league_open: false, league_phase: null, game_running: false, game_settings: null, game_settings_lock: null };
  assert.ok(!labels(a).includes("存成我的遊戲設定"), "LoL closed: the file may still be another account's");
  p.S.status.league_open = true;
  p.S.status.league_phase = "Lobby";
  assert.ok(labels(a).includes("存成我的遊戲設定"));
  assert.ok(!labels(a).includes("套用我的遊戲設定"), "nothing saved yet");
  assert.ok(!labels(other).includes("存成我的遊戲設定"), "only the signed-in row");
  p.S.status.game_settings = { captured_at: 1, source: "合成主號", source_account_id: "g1" };
  const apply = () => items(a).find((c) => c.textContent === "套用我的遊戲設定");
  assert.equal(apply().attributes.disabled, undefined);
  // 遊戲開著：助手在狀態裡說現在不能套用（規則在 game_settings.rs 的 write_lock），畫面照著停用、原因直接寫在選單裡
  const notes = () => { p.S.openMenu = a.id; return p.moreMenu(a, (k) => k, false).findAll("menu-note").map((c) => c.textContent); };
  assert.deepEqual([...notes()], []);
  p.S.status.league_phase = "InProgress";
  p.S.status.game_settings_lock = "遊戲開著，先退出遊戲，套用後再重新連線";
  assert.equal(apply().attributes.disabled, "");
  assert.equal(apply().title, "遊戲開著，先退出遊戲，套用後再重新連線");
  assert.deepEqual([...notes()], ["遊戲開著，先退出遊戲，套用後再重新連線"]);

  // 套用前備份的原本設定：只有有備份的那筆才有「還原」，對局中一樣停用
  const restore = () => items(a).find((c) => c.textContent === "還原上次套用前的設定…");
  assert.equal(restore(), undefined, "no backup yet");
  p.S.status.game_settings_backups = { g1: 1 };
  assert.equal(restore().attributes.disabled, "");
  p.S.status.game_settings_lock = null;
  assert.equal(restore().attributes.disabled, undefined);
});

test("switching is disabled with the assistant's reason, and only asks for confirmation when the assistant says the game was closed mid-match", async () => {
  const p = page();
  const a = { id: "s1", nickname: "合成小號", lifecycle: "Active", session: "Linked", custom_fields: {}, match_history: [] };
  p.S.status = { client: "signed_in", current_account_id: "s0", league_open: true, league_phase: "ChampSelect", game_running: false, damaged_logins: [], switch_lock: "選角中，現在不能切換帳號", unfinished_game: false };
  let button = p.actionsCell(a, (k) => k, false).children[0];
  assert.equal(button.textContent, "切換");
  assert.equal(button.attributes["aria-disabled"], "true");
  assert.equal(button.attributes.title, "選角中，現在不能切換帳號");
  // 遊戲本體關了、對局還沒結束：可以按，按下去先問
  Object.assign(p.S.status, { league_phase: "InProgress", switch_lock: null, unfinished_game: true });
  button = p.actionsCell(a, (k) => k, false).children[0];
  assert.equal(button.attributes["aria-disabled"], undefined);
});

test("an added or switched-to account goes where the assistant sorts it; the other rows keep their places", async () => {
  const p = await listed([acct("P", { pinned: true }), acct("A"), acct("B")]);
  const rows = ["P", "A", "B"].map((id) => p.row(id));
  // 切到 B 完成：助手記下最近使用，清單裡 B 排到置頂的 P 之後
  const switched = p.reposition("B");
  p.answer("GET", "/api/accounts", [acct("P", { pinned: true }), acct("B", { last_used_at: 9, updated_at: 2 }), acct("A")]);
  await switched;
  p.renderList();
  assert.deepEqual([...p.S.order], ["P", "B", "A"]);
  assert.deepEqual(p.ids["#list"].children.map((li) => li.dataset.id), ["P", "B", "A"]);
  assert.ok(["P", "A", "B"].every((id, i) => p.row(id) === rows[i]), "rows are moved, not rebuilt");
  // 新增的 N：只動它自己
  p.putAccount(acct("N", { created_at: 10, updated_at: 3 }));
  const added = p.reposition("N");
  p.answer("GET", "/api/accounts", [acct("P", { pinned: true }), acct("N", { created_at: 10, updated_at: 3 }), acct("B", { last_used_at: 9, updated_at: 2 }), acct("A")]);
  await added;
  assert.deepEqual([...p.S.order], ["P", "N", "B", "A"]);
});

test("starring moves the account into the starred block right away, unstarring moves it back below, in the server's order", async () => {
  const p = page();
  // 最近活動：Q 10、P 5、A 9、B 7、C 3（數字越大越新）
  const acc = (id, pinned, last, extra = {}) => ({ id, pinned, last_used_at: last, created_at: 1, updated_at: 1, ...extra });
  await p.load([acc("Q", true, 10), acc("P", true, 5), acc("A", false, 9), acc("B", false, 7), acc("C", false, 3)]);
  assert.deepEqual([...p.S.order], ["Q", "P", "A", "B", "C"]);
  // 助手回清單時已經照它的規則排好（排序規則只在 app.rs 的 sort_default，這裡直接給排好的順序）
  const star = async (id, pinned, serverOrder) => {
    const done = p.togglePin(p.S.accounts.get(id));
    const saved = { ...p.S.accounts.get(id), pinned, updated_at: 2 };
    p.answer("PATCH", `/api/accounts/${id}`, saved);
    await new Promise((r) => setImmediate(r));
    p.answer("GET", "/api/accounts", serverOrder.map((x) => (x === id ? saved : p.S.accounts.get(x))));
    await done;
  };
  await star("B", true, ["Q", "B", "P", "A", "C"]);
  assert.deepEqual([...p.S.order], ["Q", "B", "P", "A", "C"], "B (7) goes between the starred Q (10) and P (5)");
  await star("Q", false, ["B", "P", "Q", "A", "C"]);
  assert.deepEqual([...p.S.order], ["B", "P", "Q", "A", "C"], "Q (10) leaves the starred block and leads the rest");
  await star("C", true, ["B", "P", "C", "Q", "A"]);
  assert.deepEqual([...p.S.order], ["B", "P", "C", "Q", "A"], "C (3) is the oldest starred one");
  // 背景更新（例如別的分頁按了星號）不搬動列
  await p.load(["A", "B", "P", "C", "Q"].map((x) => p.S.accounts.get(x)));
  assert.deepEqual([...p.S.order], ["B", "P", "C", "Q", "A"]);
});

test("the starred row moves without losing focus on its star", async () => {
  const p = await listed([acct("A"), acct("B")]);
  const rowB = p.row("B");
  const star = rowB.querySelector(".pin");
  star.focus();
  const done = p.togglePin(p.S.accounts.get("B"));
  const saved = acct("B", { pinned: true, updated_at: 2 });
  p.answer("PATCH", "/api/accounts/B", saved);
  await new Promise((r) => setImmediate(r));
  p.answer("GET", "/api/accounts", [saved, acct("A")]);
  await done;
  assert.deepEqual(p.ids["#list"].children.map((li) => li.dataset.id), ["B", "A"]);
  assert.equal(p.row("B"), rowB);
  assert.equal(rowB.querySelector(".pin"), star);
  assert.equal(p.dom.activeElement, star, "the focused row stays put; the others move around it");
});

// 換位要看得到在動：瞬間換掉的話，游標底下的那一列突然變成別的帳號（切帳完成移到最上面、按星號）。
// 假 DOM 沒有版面：place(名次) 決定每一列的位置，animate 記下起點與層級
function withLayout(place, fn) {
  const proto = DomElement.prototype;
  const slides = [];
  // 結束時還原成原本的（全是 0 的）量測，不是刪掉：刪掉的話排在後面、不用版面的測試一畫清單就壞
  const plain = proto.getBoundingClientRect;
  proto.getBoundingClientRect = function () {
    const i = this.parentNode ? this.parentNode.children.indexOf(this) : 0;
    return place(i);
  };
  proto.animate = function (frames) { slides.push([this.dataset.id, frames[0].transform, frames[0].zIndex]); };
  return Promise.resolve().then(() => fn(slides)).finally(() => { proto.getBoundingClientRect = plain; delete proto.animate; });
}
const stacked = (i) => ({ left: 0, top: i * 100 });

/** 按 id 的星號，助手回 serverOrder 這個順序 */
async function starAndReorder(p, id, serverOrder) {
  const done = p.togglePin(p.S.accounts.get(id));
  const saved = { ...p.S.accounts.get(id), pinned: true, updated_at: 9 };
  p.answer("PATCH", `/api/accounts/${id}`, saved);
  await new Promise((r) => setImmediate(r));
  p.answer("GET", "/api/accounts", serverOrder.map((x) => (x === id ? saved : p.S.accounts.get(x))));
  await done;
}

test("rows that change order slide from where they were, and the one that moved up floats above the rest", () => withLayout(stacked, async (slides) => {
  const p = await listed([acct("A"), acct("B"), acct("C")]);
  await background(p, [acct("A"), acct("B"), acct("C", { notes: "x", updated_at: 2 })]);
  assert.deepEqual(slides, [], "same order, nothing slides");
  await starAndReorder(p, "C", ["C", "A", "B"]);
  assert.deepEqual(p.ids["#list"].children.map((li) => li.dataset.id), ["C", "A", "B"]);
  assert.deepEqual(slides, [["C", "translate(0px, 200px)", 1], ["A", "translate(0px, -100px)", undefined], ["B", "translate(0px, -100px)", undefined]],
    "C slides up from the third place above the others; A and B slide down one place");
}));

test("the floating row is the one whose place changed most, not the one that travelled farthest on screen", () => {
  // 卡片檢視兩欄：讓一格的卡片可能折到下一排，量起來比移到最前面的那張還遠
  const twoColumns = (i) => ({ left: (i % 2) * 400, top: Math.floor(i / 2) * 500 });
  return withLayout(twoColumns, async (slides) => {
    const p = await listed([acct("A"), acct("B"), acct("C")]);
    await starAndReorder(p, "C", ["C", "A", "B"]);
    assert.deepEqual(slides.filter((s) => s[2] === 1).map((s) => s[0]), ["C"], "B wraps to the next line (900px) but only moved one place");
  });
});

test("nothing slides when rows only disappear, when a menu is open, or when the system asks for less motion", () => withLayout(stacked, async (slides) => {
  const p = await listed([acct("A"), acct("B"), acct("C")]);
  await background(p, [acct("A"), acct("C")]);
  assert.deepEqual(slides, [], "B went away; A and C kept their order");
  p.S.openMenu = "A";
  await starAndReorder(p, "C", ["C", "A"]);
  assert.deepEqual(slides, [], "an open menu is placed by its button, so rows stay still under it");
  p.S.openMenu = null;
  p.reduceMotion(true);
  await starAndReorder(p, "A", ["A", "C"]);
  assert.deepEqual(p.ids["#list"].children.map((li) => li.dataset.id), ["A", "C"]);
  assert.deepEqual(slides, [], "prefers-reduced-motion: the rows just swap");
}));

test("a reorder during a slide stops the running slide before measuring, then slides on from where the row is", () => withLayout(stacked, async (slides) => {
  const p = await listed([acct("A"), acct("B"), acct("C")]);
  const cancelled = [];
  for (const li of p.ids["#list"].children) li.getAnimations = () => [{ cancel: () => cancelled.push(li.dataset.id) }];
  await starAndReorder(p, "C", ["C", "A", "B"]);
  assert.deepEqual(cancelled.sort(), ["A", "B", "C"]);
  assert.equal(slides.length, 3);
}));

test("opening a row's 更多 lets a running slide finish first, so the menu is placed against the row where it stops", () => withLayout(stacked, async () => {
  const p = await listed([acct("A")]);
  let finished = 0;
  p.ids["#list"].getAnimations = (opts) => (opts?.subtree ? [{ finish: () => finished++ }] : []);
  const more = p.row("A").querySelectorAll("button").find((b) => b.attributes["aria-label"] === "更多");
  more.listeners.click({ stopPropagation() {} });
  assert.equal(finished, 1);
  assert.equal(p.S.openMenu, "A");
}));

test("a menu that would grow under the docked banner opens upward instead", () => {
  const p = page();
  p.viewport(1440, 1000);
  const menu = { style: {}, getBoundingClientRect: () => ({ width: 256, height: 200 }) };
  const trigger = { getBoundingClientRect: () => ({ top: 700, bottom: 740, right: 1400 }) };
  p.positionMenu(menu, trigger);
  assert.equal(menu.style.top, "748px", "no banner: room below");
  p.ids["#banners"].offsetHeight = 200;
  p.positionMenu(menu, trigger);
  assert.equal(menu.style.top, "492px", "a 200px banner at the bottom: the menu flips above its button");
});

test("switch banners go to the bottom dock; standing warnings stay above the list", () => {
  const p = page();
  p.S.authorized = true;
  p.S.connected = false;
  p.S.status = { client: "starting", damaged_logins: [], job: synthJob({ account_id: "j1", stage: "Launching", message: "啟動 Riot Client" }) };
  p.renderBanners();
  assert.equal(p.ids["#banners"].children.length, 1);
  assert.ok(p.ids["#banners"].children[0].textContent.includes("啟動 Riot Client"));
  assert.equal(p.ids["#notices"].children.length, 1);
  assert.ok(p.ids["#notices"].children[0].textContent.includes("助手未連線"));
});

test("the space kept under the list follows the dock, but is not taken away while the page is scrolled to the bottom", () => {
  const p = page();
  p.S.authorized = true;
  p.S.connected = true;
  p.S.status = { client: "starting", damaged_logins: [], job: synthJob({ account_id: "j1", stage: "Launching", message: "啟動 Riot Client" }) };
  p.renderBanners();
  p.viewport(1440, 900);
  p.dom.documentElement.scrollHeight = 2000;
  p.dockResized(80);
  assert.equal(p.rootProps["--dock-h"], "80px");
  assert.equal(p.rootProps["--dock-reserve"], "80px");
  // 捲到最底（2000 − 900）時橫幅消失：馬上收掉留白的話，瀏覽器會把捲動往上夾、整頁往下掉
  p.scrollTo(1100);
  p.dockResized(0);
  assert.equal(p.rootProps["--dock-h"], "0px", "the toast and menus drop back right away");
  assert.equal(p.rootProps["--dock-reserve"], "80px", "the blank space below the last row stays for now");
  p.scrollTo(1050);
  assert.equal(p.rootProps["--dock-reserve"], "80px", "still within the last 80px: shrinking would pull the page");
  p.scrollTo(900);
  assert.equal(p.rootProps["--dock-reserve"], "0px", "scrolled up far enough that shrinking moves nothing in view");
});

test("on a page that only scrolls because of the dock's space, the space goes away with the banner", () => {
  const p = page();
  p.S.authorized = true;
  p.S.connected = true;
  p.S.status = { client: "starting", damaged_logins: [], job: synthJob({ account_id: "j1", stage: "Launching", message: "啟動 Riot Client" }) };
  p.renderBanners();
  p.viewport(1440, 800);
  p.dom.documentElement.scrollHeight = 816;
  p.dockResized(74);
  p.scrollTo(0);
  p.dockResized(0);
  assert.equal(p.rootProps["--dock-reserve"], "0px", "at the top nothing can be pulled, so the space is not kept forever");
});

// CSS 在假 DOM 裡不生效：至少確認這幾條「不在眼前跳」的規則還在（拿掉任何一條都會回到審查時量到的跳動）
test("the stylesheet keeps the rules that stop the page from jumping", () => {
  const css = fs.readFileSync(path.join(__dirname, "../web/style.css"), "utf8");
  const html = fs.readFileSync(path.join(__dirname, "../web/index.html"), "utf8");
  assert.match(css, /#banners \{[^}]*position: fixed/, "switch banners float at the bottom instead of pushing the list");
  assert.match(css, /body \{ padding-bottom: var\(--dock-reserve/, "the last row can scroll out from under the dock");
  assert.match(css, /#list > li \{ overflow-anchor: none; \}/, "rows are not scroll anchors: a reorder does not scroll the page away");
  assert.match(css, /html { overflow-y: scroll;/, "a scrollbar appearing does not shift the table sideways");
  assert.match(css, /scroll-padding-bottom: calc\(var\(--dock-h/, "keyboard focus does not stop under the dock");
  assert.match(css, /\.slot-empty \{ visibility: hidden;/, "empty slots keep their width");
  assert.doesNotMatch(css, /#banners:empty \{ display: none/, "the live region stays rendered so screen readers announce new banners");
  assert.match(css, /#banners::before \{\s*content: ""; position: absolute;/, "the backing under the dock is out of flow: it must not change the dock's measured height");
  assert.match(css, /\.countdown \{ white-space: nowrap; \}/, "the time left does not break in the middle");
  assert.ok(html.indexOf("id=\"notices\"") < html.indexOf("<main>") && html.indexOf("id=\"banners\"") > html.indexOf("</main>"),
    "Tab reaches standing warnings before the list and the docked banner after it, as they appear on screen");
});

// 對話框跟後面的頁面要分得開：深色另外給更濃的遮罩、陰影與亮一階的框線；淺色維持原本的數值
test("dialogs separate from the page in dark themes without changing the light theme", () => {
  const css = fs.readFileSync(path.join(__dirname, "../web/style.css"), "utf8");
  assert.match(css, /:root \{[^}]*--backdrop: rgb\(0 0 0 \/ \.35\);\s*--dialog-shadow: none;\s*--dialog-line: var\(--line\);/, "light: as before");
  const dark = css.match(/--backdrop: rgb\(0 0 0 \/ \.62\); --dialog-shadow: 0 16px 48px rgb\(0 0 0 \/ \.55\); --dialog-line: var\(--field-line\);/g) ?? [];
  assert.equal(dark.length, 2, "both dark blocks (system preference and the manual choice) carry the dark values");
  assert.match(css, /dialog \{[^}]*border: 1px solid var\(--dialog-line\)[^}]*box-shadow: var\(--dialog-shadow\)/);
  assert.match(css, /dialog::backdrop \{ background: var\(--backdrop, rgb\(0 0 0 \/ \.35\)\); \}/);
});


// 操作欄的固定槽位：每列同樣五格（主按鈕、複製帳號、複製密碼、戰績、更多），沒有的留隱形複本。
// 少一格或多一格，同一顆按鈕就不在同一條垂直線上，操作欄寬度也會跟著某一列變，整張表的欄位一起挪
test("every row has the same five action slots, whatever buttons it can show", () => {
  const p = page();
  p.S.status = { client: "signed_in", current_account_id: "s1", league_open: true, league_phase: "Lobby", game_running: false, damaged_logins: [] };
  const base = { custom_fields: {}, match_history: [] };
  const rows = [
    { ...base, id: "s1", nickname: "目前登入", lifecycle: "Active", session: "Valid", login_name: "synthetic-a", has_password: true },
    { ...base, id: "s2", nickname: "沒設定快速登入", lifecycle: "Active", session: null },
    { ...base, id: "s3", nickname: "封存", lifecycle: "Archived", session: "Valid", login_name: "synthetic-c" },
  ];
  for (const a of rows) {
    const slots = p.actionsCell(a, (k) => `${a.id}:${k}`, false).children;
    assert.equal(slots.length, 5, a.nickname);
    assert.ok(slots[0].classList.contains("primary"), `${a.nickname}: primary slot`);
    for (const i of [1, 2, 3]) assert.ok(slots[i].classList.contains("icon-btn"), `${a.nickname}: slot ${i}`);
    assert.ok(slots[4].classList.contains("menu"), `${a.nickname}: more menu`);
    for (const s of slots.filter((s) => s.classList.contains("slot-empty"))) {
      assert.equal(s.getAttribute("aria-hidden"), "true", "placeholders are hidden from screen readers");
      assert.equal(s.getAttribute("tabindex"), "-1", "and from Tab");
      assert.equal(s.dataset.key, undefined, "and never mistaken for the real button when rows are morphed");
      if (s.tagName === "button") assert.ok(s.hasAttribute("disabled"), "and cannot be clicked");
    }
  }
  const empty = (a) => p.actionsCell(a, (k) => k, false).children.map((s) => s.classList.contains("slot-empty"));
  assert.deepEqual(empty(rows[0]), [false, false, false, true, false]);
  assert.deepEqual(empty(rows[1]), [false, true, true, true, false]);
  assert.deepEqual(empty(rows[2]), [true, true, true, false, false], "shelved rows: the empty slots go to the left so the real buttons sit together at the right");
});

test("copying flashes 已複製 by class only, so the button keeps its content and width", async () => {
  const p = page();
  p.S.status = { client: "signed_in", current_account_id: null, unlocked: true, damaged_logins: [] };
  const a = { id: "c1", nickname: "合成帳號", lifecycle: "Active", session: "Valid", login_name: "synthetic", has_password: true, custom_fields: {}, match_history: [] };
  const btn = p.actionsCell(a, (k) => k, false).children[2];
  const before = btn.textContent;
  // 帳號列上的複製鈕只有圖示：名稱在 aria-label，複製後換成打勾圖示（兩個圖示都一直在，靠 class 切換）
  assert.equal(btn.getAttribute("aria-label"), "複製密碼");
  assert.ok(!before.includes("複製密碼"), "no text label on the row's icon button");
  btn.listeners.click({ currentTarget: btn });
  p.answer("POST", "/api/accounts/c1/copy", {});
  await new Promise((r) => setImmediate(r));
  assert.ok(btn.classList.contains("copied"));
  assert.equal(btn.textContent, before, "nothing is swapped in or out");
  assert.ok(p.timers.includes(1500), "已複製 goes away again after 1.5 seconds");
});

test("已複製 survives the row being redrawn by a background update", () => withLayout(stacked, async () => {
  const p = await listed([acct("A", { session: "Valid" })]);
  p.S.status.unlocked = true;
  const copyPw = () => p.row("A").querySelector(".actions").children[2];
  const btn = copyPw();
  btn.listeners.click({ currentTarget: btn });
  p.answer("POST", "/api/accounts/A/copy", {});
  await new Promise((r) => setImmediate(r));
  assert.ok(btn.classList.contains("copied"));
  await background(p, [acct("A", { session: "Valid", notes: "改過", updated_at: 2 })]);
  assert.equal(copyPw(), btn, "same button, morphed in place");
  assert.ok(btn.classList.contains("copied"), "the feedback stays until its own timer takes it away");
}));

test("a row that is switching shows a short label; the stage name is in the tooltip", () => {
  const p = page();
  const a = { id: "j1", nickname: "合成帳號", lifecycle: "Active", session: "Valid", custom_fields: {}, match_history: [] };
  p.S.status = { client: "starting", damaged_logins: [], job: synthJob({ account_id: "j1", stage: "Launching", message: "啟動 Riot Client" }) };
  let button = p.actionsCell(a, (k) => k, false).children[0];
  assert.equal(button.textContent, "進行中…");
  assert.equal(button.attributes.title, "啟動 Riot Client");
  p.S.status.job = synthJob({ account_id: "j1", stage: "AwaitingUser", message: "請在 Riot Client 登入" });
  button = p.actionsCell(a, (k) => k, false).children[0];
  assert.equal(button.textContent, "等你登入");
});

// ---- 手機頁（m.js）：同一個小 DOM，換成手機頁的 #main 與 #toast ----

function phonePage() {
  const requests = [];
  const doc = { activeElement: null };
  const body = new DomElement("body", doc);
  body.root = true;
  const ids = { main: new DomElement("div", doc), toast: new DomElement("div", doc), refresh: new DomElement("button", doc) };
  // 手機頁的 toast 用 classList.add／remove
  const toastClasses = ids.toast.classList;
  Object.assign(toastClasses, { add: (c) => toastClasses.toggle(c, true), remove: (c) => toastClasses.toggle(c, false) });
  body.append(ids.refresh, ids.main, ids.toast);
  Object.assign(doc, {
    // 手機頁用 CSSOM 的 style.setProperty 設牌位色（CSP 擋 style 屬性）：小 DOM 的 style 是普通物件，補上這一個方法
    createElement: (tag) => {
      const el = new DomElement(tag, doc);
      Object.defineProperty(el.style, "setProperty", { value: (name, value) => { el.style[name] = value; } });
      return el;
    },
    // 頁面自己畫出來的元素（配對碼欄位之類）照 id 屬性找
    getElementById: (id) => ids[id] ?? ids.main.descendants().find((e) => e.attributes.id === id) ?? null,
  });
  // 計時器照常計時（unref：不讓測試程序為了等它而不結束），另外記下長度、回呼，以及有沒有被清掉：
  // 帳密的「30 秒後收掉」與每秒倒數，測試要看它有沒有排、有沒有清，不可能真的等 30 秒
  const timers = [];
  const track = (kind, start, fn, ms) => {
    const handle = start(fn, ms);
    handle.unref();
    timers.push({ kind, ms, fn, handle, cleared: false });
    return handle;
  };
  const stopTimer = (stop) => (handle) => {
    const t = timers.find((x) => x.handle === handle);
    if (t) t.cleared = true;
    stop(handle);
  };
  // 頁面掛在 document 與 window 上的事件（visibilitychange、pageshow）：測試用 fire 觸發
  const listeners = { document: {}, window: {} };
  doc.addEventListener = (type, fn) => { (listeners.document[type] ??= []).push(fn); };
  // 手機頁的通行金鑰流程：假的 navigator.credentials，簽出固定的合成資料
  const bytes = (...b) => new Uint8Array(b).buffer;
  const clipboard = [];
  const context = vm.createContext({
    document: doc,
    window: {
      setTimeout: (fn, ms) => track("timeout", setTimeout, fn, ms),
      clearTimeout: stopTimer(clearTimeout),
      setInterval: (fn, ms) => track("interval", setInterval, fn, ms),
      addEventListener: (type, fn) => { (listeners.window[type] ??= []).push(fn); },
    },
    navigator: { clipboard: { writeText: async (text) => { clipboard.push(text); } }, credentials: { get: async () => ({ rawId: bytes(1, 2, 3), response: { authenticatorData: bytes(4, 5), clientDataJSON: bytes(6, 7), signature: bytes(8, 9) } }) } },
    atob,
    btoa,
    setTimeout,
    clearTimeout: stopTimer(clearTimeout),
    clearInterval: stopTimer(clearInterval),
    queueMicrotask,
    fetch(url, options) {
      return new Promise((resolve) => requests.push({
        url, method: options.method, body: options.body && JSON.parse(options.body),
        answer: (data, status = 200) => resolve({ status, ok: status < 300, json: async () => data }),
      }));
    },
  });
  const source = loadWebScript("m.js", context).replace(/\nload\(\);\s*$/, "\n");
  vm.runInContext(source, context);
  const api = vm.runInContext("({ S, load, render, showLogin, pair, tickCountdowns, reveal, fieldAction, rankText })", context);
  const all = () => ids.main.descendants();
  return {
    ...api,
    clipboard,
    all,
    doc,
    timers,
    fire: (target, type) => (listeners[target][type] ?? []).forEach((fn) => fn()),
    setNow(ms) { vm.runInContext(`Date.now = () => ${ms}`, context); },
    main: ids.main,
    toast: ids.toast,
    refresh: ids.refresh,
    requests,
    byId: (id) => doc.getElementById(id),
    cards: () => all().filter((e) => e.className === "card"),
    /** 某張卡片裡 class 含 name 的元素 */
    inCard: (i, name) => all().filter((e) => e.className === "card")[i].findAll(name),
    answer(method, url, data, status = 200) {
      const request = requests.find((r) => r.method === method && r.url === url);
      assert.ok(request, `No pending ${method} ${url}`);
      requests.splice(requests.indexOf(request), 1);
      request.answer(data, status);
      return request;
    },
    async loaded(accounts, fields = []) {
      const loading = api.load();
      this.answer("GET", "/m/api/accounts", { accounts, fields, groups: [] });
      await loading;
    },
    notesField: () => all().find((e) => e.className === "field" && e.children[0]?.textContent === "備註"),
    button: (text) => all().find((e) => e.tagName === "button" && e.textContent === text),
    textarea: () => all().find((e) => e.tagName === "textarea"),
  };
}

const phoneAcct = (notes) => ({ id: "m1", nickname: "合成帳號", riot_id: null, region: null, has_login_name: false, has_password: false,
  group_id: 1, lifecycle: "Active", notes, custom_fields: {}, rank_solo: { state: "Unranked" }, rank_flex: { state: "Unranked" }, last_used_at: null });
const tick = () => new Promise((r) => setImmediate(r));

test("phone: a note being typed survives re-renders, and only starting the edit takes focus", async () => {
  const p = phonePage();
  await p.loaded([phoneAcct("舊備註")]);
  p.notesField().listeners.click();
  await tick();
  assert.equal(p.doc.activeElement, p.textarea(), "starting the edit puts the cursor in the box");
  p.textarea().value = "打到一半";
  p.textarea().listeners.input();
  const search = p.main.querySelector('input[type="search"]');
  p.doc.activeElement = search;
  p.render(); // 搜尋、切分頁、帳密自動隱藏都會重畫
  await tick();
  assert.equal(p.textarea().value, "打到一半");
  assert.notEqual(p.doc.activeElement, p.textarea(), "a later re-render does not steal the cursor");
});

test("phone: a save that hits a change made elsewhere keeps the typed note and saves against the new value next", async () => {
  const p = phonePage();
  await p.loaded([phoneAcct("舊備註")]);
  p.notesField().listeners.click();
  p.textarea().value = "手機寫的";
  p.textarea().listeners.input();
  p.button("儲存").listeners.click();
  await tick();
  const first = p.answer("PATCH", "/m/api/accounts/m1", { error: "這筆資料的備註在別處被改過", stale: true }, 409);
  assert.deepEqual(first.body, { notes: "手機寫的", expect: { notes: "舊備註" } });
  await tick();
  p.answer("GET", "/m/api/accounts", { accounts: [phoneAcct("電腦改的")], fields: [], groups: [] });
  await tick();
  await tick();
  assert.equal(p.textarea().value, "手機寫的", "the typed note is still there");
  assert.ok(p.main.textContent.includes("目前存的是：電腦改的"), "and what was saved elsewhere is shown next to it");
  assert.ok(!p.toast.classList.contains("show"), "the line next to the field is the only message; no toast repeats it");
  p.button("儲存").listeners.click();
  await tick();
  assert.deepEqual(p.answer("PATCH", "/m/api/accounts/m1", phoneAcct("手機寫的")).body, { notes: "手機寫的", expect: { notes: "電腦改的" } });
});

test("phone: a malformed pairing code is reported under its field, not in the toast, and nothing is sent", async () => {
  const p = phonePage();
  p.showLogin();
  assert.equal(p.main.querySelectorAll("label").map((l) => `${l.textContent}>${l.attributes.for}`).join(), "配對碼>pair-code,手機名稱>pair-name", "both fields have a visible label");
  p.byId("pair-code").value = "12a";
  p.byId("pair-name").value = "";
  await p.pair();
  assert.equal(p.byId("pair-error").textContent, "配對碼是 6 位數字");
  assert.equal(p.byId("pair-code").previousSibling.tagName, "label");
  assert.equal(p.byId("pair-code").nextSibling, p.byId("pair-error"), "the message sits right under the code field");
  assert.ok(!p.toast.classList.contains("show"), "no toast at the bottom of the screen");
  assert.equal(p.requests.length, 0);
  p.byId("pair-code").listeners.input();
  assert.equal(p.byId("pair-error").textContent, "", "typing again clears the message");
});

test("phone: pinned accounts come first with a star; rank, lock and penalties read like the desktop", async () => {
  const p = phonePage();
  const read = new Date(2026, 10, 8, 12).getTime();
  await p.loaded([
    { ...phoneAcct(""), id: "a", nickname: "最近用過", last_used_at: 300, created_at: 1 },
    { ...phoneAcct(""), id: "b", nickname: "沒用過的新號", last_used_at: null, created_at: 200, rank_solo: { state: "NotFetched" } },
    { ...phoneAcct(""), id: "c", nickname: "置頂的舊號", pinned: true, locked: true, last_used_at: 5, created_at: 1,
      rank_solo: { state: "Ranked", tier: "GOLD", division: "II", lp: 0 }, rank_flex: { state: "Ranked", tier: "MASTER", division: null, lp: null },
      status: { banned: true, ranked_restricted: false, chat_restricted: true, chat_games: 5, chat_until: null, synced_at: read, read_at: { banned: null, chat_restricted: null, ranked_restricted: null } } },
    // 聊天限制的到期時間過了、也沒有場數：一定解除了，不標
    { ...phoneAcct(""), id: "d", nickname: "限制過期的號", last_used_at: 1, created_at: 1, status: { chat_restricted: true, chat_until: 1000, chat_games: null, synced_at: read } },
  ]);
  assert.deepEqual(p.cards().map((c) => c.findAll("title")[0].textContent), ["★置頂的舊號", "最近用過", "沒用過的新號", "限制過期的號"]);
  assert.equal(p.inCard(0, "pin")[0].tagName, "span", "the star only shows; pinning stays on the PC");
  assert.deepEqual(p.inCard(0, "rank-part").map((e) => e.textContent), ["單雙 金 II · 0 LP", "彈性 大師 · 0 LP"]);
  assert.deepEqual(p.inCard(2, "rank-part").map((e) => e.textContent), ["單雙 尚未取得", "彈性 未定級"], "not fetched yet and unranked are told apart");
  assert.equal(p.cards()[0].style["--tier"], "#d4a63a", "the solo tier colours the card, set through CSSOM (the CSP blocks style attributes)");
  assert.equal(p.cards()[1].style["--tier"], undefined);
  assert.deepEqual(p.inCard(0, "badge").map((b) => `${b.className}|${b.textContent}`), ["badge warn|已鎖定", "badge bad|11/08 讀到停權、11/08 讀到聊天限制（剩 5 場）"]);
  assert.equal(p.inCard(3, "badge").length, 0);
});

test("phone: empty note and custom fields fold into one row of add links, on every tab", async () => {
  const p = phonePage();
  const fields = [{ id: 1, name: "用途" }, { id: 2, name: "縣市" }];
  await p.loaded([
    { ...phoneAcct(""), id: "a", custom_fields: { 2: "台北市" } },
    { ...phoneAcct("封存前寫的"), id: "z", lifecycle: "Archived" },
  ], fields);
  const adds = () => p.inCard(0, "adds")[0]?.children.map((b) => b.textContent);
  assert.deepEqual(p.inCard(0, "field").map((f) => f.textContent), ["縣市台北市"], "only fields with a value take a row");
  assert.deepEqual(adds(), ["＋ 備註", "＋ 用途"]);
  assert.equal(p.button("重新整理"), undefined, "refresh moved to the page header");
  assert.equal(p.refresh.hidden, false);
  // 封存的也留著那一行：封存之後常要補一句備註
  for (const [tab, rows, links] of [["archived", ["備註封存前寫的"], ["＋ 用途", "＋ 縣市"]]]) {
    p.S.tab = tab;
    p.render();
    assert.equal(p.inCard(0, "adds").length, 1, `${tab}: one row of add links`);
    assert.deepEqual(adds(), links, `${tab}: add links for the empty fields`);
    assert.deepEqual(p.inCard(0, "field").map((f) => f.textContent), rows);
  }
  p.S.tab = "active";
  p.render();
  p.inCard(0, "adds")[0].children[1].listeners.click();
  assert.equal(p.inCard(0, "editing")[0].children[0].textContent, "用途", "each link opens its own editor");
  assert.deepEqual(adds(), ["＋ 備註"]);
  p.inCard(0, "editing")[0].querySelector("input").value = "練角";
  p.button("儲存").listeners.click();
  await tick();
  assert.deepEqual(p.answer("PATCH", "/m/api/accounts/a", {}).body, { custom_fields: { 1: "練角" }, expect: { custom_fields: { 1: "" } } });
  p.showLogin();
  assert.equal(p.refresh.hidden, true, "nothing to refresh on the login page");
});

test("phone: the reveal countdown ticks in place without redrawing, and both copy buttons sit in the same slot", async () => {
  const p = phonePage();
  await p.loaded([phoneAcct("舊備註")]);
  p.S.revealed.set("m1", { login_name: "synthetic-login", password: `synthetic-${"x".repeat(60)}`, timer: 0, until: Date.now() + 29_500, el: null });
  p.render();
  const lines = p.inCard(0, "secret-line");
  assert.deepEqual(lines.map((l) => [l.children.length, l.children.at(-1).textContent]), [[2, "複製"], [2, "複製"], [2, "隱藏"]]);
  const left = lines[2].children[0];
  assert.equal(left.textContent, "30 秒後自動隱藏");
  p.notesField().listeners.click();
  const box = p.textarea();
  box.value = "打到一半"; // 沒有 input 事件：整頁重畫的話這段字就沒了
  p.S.revealed.get("m1").until = Date.now() + 11_200;
  p.tickCountdowns();
  assert.equal(p.inCard(0, "secret-line")[2].children[0].textContent, "12 秒後自動隱藏");
  assert.equal(p.textarea(), box, "the page was not redrawn");
  assert.equal(box.value, "打到一半");
  p.S.revealed.get("m1").until = Date.now() - 1;
  p.tickCountdowns();
  assert.equal(p.S.revealed.size, 0, "time is up: hidden even if the timer did not fire (the page was in the background)");
  assert.equal(p.inCard(0, "secret").length, 0);
});

test("phone: saving a custom field that was deleted elsewhere closes the editor and says why", async () => {
  const p = phonePage();
  await p.loaded([{ ...phoneAcct(""), custom_fields: { 2: "台北市" } }], [{ id: 2, name: "縣市" }]);
  p.inCard(0, "field")[0].listeners.click();
  p.button("儲存").listeners.click();
  await tick();
  p.answer("PATCH", "/m/api/accounts/m1", { error: "這個自訂欄位已經被刪除了，已重新載入", stale: true }, 409);
  await tick();
  p.answer("GET", "/m/api/accounts", { accounts: [phoneAcct("")], fields: [], groups: [] });
  await tick();
  await tick();
  assert.equal(p.S.editing, "");
  assert.equal(p.inCard(0, "editing").length, 0);
  assert.ok(p.toast.classList.contains("show"));
  assert.equal(p.toast.textContent, "這個自訂欄位已經被刪除了，已重新載入", "there is no field left to put the message next to");
});

test("phone: a 409 that is not this field changing elsewhere shows the server's message instead of claiming an edit", async () => {
  const p = phonePage();
  await p.loaded([phoneAcct("舊備註")]);
  p.notesField().listeners.click();
  p.textarea().value = "手機寫的";
  p.textarea().listeners.input();
  p.button("儲存").listeners.click();
  await tick();
  p.answer("PATCH", "/m/api/accounts/m1", { error: "合成的其他衝突" }, 409);
  await tick();
  p.answer("GET", "/m/api/accounts", { accounts: [phoneAcct("舊備註")], fields: [], groups: [] });
  await tick();
  await tick();
  assert.ok(!p.main.textContent.includes("別處剛改過"), "the saved value is what we compared against: nothing changed elsewhere");
  assert.equal(p.toast.textContent, "合成的其他衝突");
  assert.equal(p.textarea().value, "手機寫的", "the typed note is kept");
});

// 手機頁不改帳號的狀態：卡片上只有補備註、自訂欄位與「顯示帳密」，使用中與封存都一樣
test("phone: a card offers only editing and 顯示帳密, in both tabs", async () => {
  const p = phonePage();
  await p.loaded([
    { ...phoneAcct(""), has_login_name: true, has_password: true },
    { ...phoneAcct(""), id: "z", nickname: "封存的號", lifecycle: "Archived", has_login_name: true, has_password: true },
  ]);
  const buttons = () => p.cards().map((c) => c.descendants().filter((e) => e.tagName === "button").map((b) => b.textContent));
  assert.deepEqual(buttons(), [["＋ 備註", "顯示帳密"]]);
  assert.equal(p.cards()[0].children[0].textContent, "合成帳號", "the name is the first line of the card, with nothing beside it");
  p.button("封存").listeners.click();
  assert.deepEqual(buttons(), [["＋ 備註", "顯示帳密"]], "an archived account's login can still be looked up");
  assert.equal(p.requests.length, 0);
});

// ---- 手機頁：獨立審查後補的 ----

/** 走一次真正的 reveal()：challenge → （假的）通行金鑰 → reveal，帳密是合成的 */
async function phoneReveal(p, a) {
  const done = p.reveal(a);
  assert.deepEqual(p.answer("POST", "/m/api/challenge", { challenge: "AAAA", rp_id: "localhost" }).body, { purpose: "reveal", account_id: a.id }, "the challenge is for revealing this account");
  await tick();
  assert.deepEqual(p.requests.map((r) => [r.method, r.url]), [["POST", `/m/api/accounts/${a.id}/reveal`]]);
  p.answer("POST", `/m/api/accounts/${a.id}/reveal`, { login_name: "synthetic-login", password: "synthetic-pass" });
  await done;
}
const hideTimer = (p) => p.timers.filter((t) => t.kind === "timeout" && t.ms === 30_000);
const secretAcct = () => ({ ...phoneAcct(""), has_login_name: true, has_password: true });

test("phone: a real reveal() starts the countdown and the 30-second timer; 隱藏 clears the timer; the timer firing hides too", async () => {
  const p = phonePage();
  await p.loaded([secretAcct()]);
  await phoneReveal(p, p.S.accounts[0]);
  assert.deepEqual(p.requests, [], "challenge and reveal are all that was sent");
  assert.equal(p.inCard(0, "secret").length, 1);
  assert.ok(p.main.textContent.includes("synthetic-pass") && p.main.textContent.includes("30 秒後自動隱藏"));
  const shown = p.S.revealed.get("m1");
  assert.equal(hideTimer(p).length, 1, "one 30-second timer");
  assert.equal(hideTimer(p)[0].cleared, false);
  assert.equal(shown.timer, hideTimer(p)[0].handle);
  const tickers = p.timers.filter((t) => t.kind === "interval" && t.ms === 1000);
  assert.equal(tickers.length, 1, "the per-second countdown started");
  assert.equal(tickers[0].cleared, false);
  // 手動「隱藏」：計時器與每秒倒數都清掉
  p.button("隱藏").listeners.click();
  assert.equal(p.S.revealed.size, 0);
  assert.equal(hideTimer(p)[0].cleared, true, "hiding by hand clears the 30-second timer");
  assert.equal(tickers[0].cleared, true, "and the countdown stops with nothing left to count");
  assert.ok(!p.main.textContent.includes("synthetic-pass"));
  // 再顯示一次：計時器到點（fn 照著它排的內容跑）就收掉
  await phoneReveal(p, p.S.accounts[0]);
  const second = hideTimer(p)[1];
  assert.equal(p.S.revealed.size, 1);
  second.fn();
  assert.equal(p.S.revealed.size, 0, "the timer firing hides the secret");
  assert.ok(!p.main.textContent.includes("synthetic-pass"));
});

test("phone: showLogin() clears a secret that is on screen, its timer and the countdown", async () => {
  const p = phonePage();
  await p.loaded([secretAcct()]);
  await phoneReveal(p, p.S.accounts[0]);
  assert.equal(p.S.revealed.size, 1);
  p.showLogin();
  assert.equal(p.S.revealed.size, 0);
  assert.equal(hideTimer(p)[0].cleared, true);
  assert.equal(p.timers.find((t) => t.kind === "interval").cleared, true);
  assert.ok(!p.main.textContent.includes("synthetic-pass") && !p.main.textContent.includes("synthetic-login"));
});

test("phone: coming back to the foreground hides an expired secret at once, without waiting for the next tick", async () => {
  const p = phonePage();
  await p.loaded([secretAcct()]);
  for (const type of ["visibilitychange", "pageshow"]) {
    const target = type === "pageshow" ? "window" : "document";
    await phoneReveal(p, p.S.accounts[0]);
    p.S.revealed.get("m1").until = Date.now() + 20_000;
    p.fire(target, type);
    assert.equal(p.S.revealed.size, 1, `${type}: not expired yet, stays`);
    p.S.revealed.get("m1").until = Date.now() - 1; // 頁面凍結期間過了 30 秒
    p.fire(target, type);
    assert.equal(p.S.revealed.size, 0, `${type}: expired, hidden immediately`);
    assert.ok(!p.main.textContent.includes("synthetic-pass"));
  }
});

test("phone: two tabs, 使用中 and 封存, each showing its own accounts; switching keeps the search", async () => {
  const p = phonePage();
  await p.loaded([
    { ...phoneAcct(""), id: "a", nickname: "使用中的號" },
    { ...phoneAcct(""), id: "z", nickname: "封存的號", lifecycle: "Archived" },
    { ...phoneAcct(""), id: "y", nickname: "封存的舊號", lifecycle: "Archived" },
  ]);
  const tabs = () => p.main.findAll("tabs")[0].children.map((b) => `${b.textContent}|${b.attributes["aria-pressed"]}`);
  const names = () => p.cards().map((c) => c.findAll("title")[0].textContent);
  assert.deepEqual(tabs(), ["使用中|true", "封存|false"]);
  assert.deepEqual(names(), ["使用中的號"]);
  p.button("封存").listeners.click();
  assert.deepEqual(tabs(), ["使用中|false", "封存|true"]);
  assert.deepEqual(names().sort(), ["封存的舊號", "封存的號"]);
  const search = p.main.querySelector('input[type="search"]');
  search.value = "舊號";
  search.listeners.input();
  assert.deepEqual(names(), ["封存的舊號"]);
  p.button("使用中").listeners.click();
  assert.deepEqual(p.main.querySelector('input[type="search"]').attributes.value, "舊號", "the search stays when switching tabs");
  assert.equal(p.cards().length, 0);
  assert.match(p.main.textContent, /沒有符合的帳號/);
  assert.match(fs.readFileSync(path.join(__dirname, "../web/m.css"), "utf8"), /\.tabs \{[^}]*grid-template-columns: repeat\(2, 1fr\);/, "two equal columns, no empty third one");
});

test("phone: each card shows rank crests, this season's record and the account status the desktop shows", async () => {
  const p = phonePage();
  const read = new Date(2026, 11, 10, 12).getTime();
  p.setNow(new Date(2026, 11, 14, 12).getTime());
  await p.loaded([
    { ...phoneAcct(""), id: "a", nickname: "有資料的號", last_used_at: 3,
      rank_solo: { state: "Ranked", tier: "GOLD", division: "IV", lp: 75, wins: 4, losses: 3, synced_at: new Date(2026, 11, 13, 12).getTime() },
      rank_flex: { state: "Ranked", tier: "MASTER", division: null, lp: 120, wins: 0, losses: 0 },
      status: { level: 188, champions: 171, skins: 204, blue_essence: 1234567, synced_at: read } },
    // 舊資料沒有勝敗、狀態沒讀過：不畫勝敗也不畫那一行
    { ...phoneAcct(""), id: "b", nickname: "舊資料", last_used_at: 2, rank_solo: { state: "Ranked", tier: "SILVER", division: "I", lp: 3 } },
    { ...phoneAcct(""), id: "c", nickname: "新號", last_used_at: 1, rank_solo: { state: "NotFetched" }, rank_flex: { state: "NotFetched" } },
  ]);
  assert.deepEqual(p.inCard(0, "rank-part").map((e) => e.textContent), ["單雙 金 IV · 75 LP4勝 3負 57% · 12/13 讀取", "彈性 大師 · 120 LP"], "0 games played: no record; the record says when the rank was read, not the status line's day");
  const crests = (i) => p.cards()[i].findAll("crest").map((e) => `${e.attributes.src}|${e.className}`);
  assert.deepEqual(crests(0), ["crests/gold.svg|crest", "crests/master.svg|crest"], "relative to /m/: the phone can only reach /m/");
  assert.deepEqual(crests(1), ["crests/silver.svg|crest", "crests/unranked.svg|crest"]);
  assert.equal(p.inCard(0, "crest")[0].attributes["aria-hidden"], "true");
  assert.deepEqual(p.inCard(0, "stat").map((e) => e.textContent), ["Lv188", "英雄171", "造型204", "藍粉1,234,567", "12/10 讀取"]);
  assert.equal(p.inCard(1, "record").length + p.inCard(1, "stats").length, 0);
  assert.equal(p.inCard(2, "crest").length, 0, "nothing read yet: one quiet line, no crests");
  assert.ok(p.cards()[2].textContent.includes("牌位尚未取得"));
});

test("phone: a rank without losses (read from another account) still says when it was read", async () => {
  const p = phonePage();
  p.setNow(new Date(2026, 11, 14, 12).getTime());
  await p.loaded([{ ...phoneAcct(""),
    rank_solo: { state: "Ranked", tier: "GOLD", division: "IV", lp: 75, wins: 16, losses: null, synced_at: new Date(2026, 11, 14, 9).getTime() },
    rank_flex: { state: "Ranked", tier: "SILVER", division: "I", lp: 12, wins: 5, losses: null, synced_at: new Date(2026, 10, 10, 12).getTime() } }]);
  assert.deepEqual(p.inCard(0, "rank-part").map((e) => e.textContent), ["單雙 金 IV · 75 LP12/14 讀取", "彈性 銀 I · 12 LP11/10 讀取"]);
});

test("phone: a record or status read in an earlier year carries the year, so last season's numbers don't pass for this week's", async () => {
  const p = phonePage();
  p.setNow(new Date(2027, 0, 5, 12).getTime());
  const old = new Date(2026, 11, 28, 12).getTime();
  await p.loaded([{ ...phoneAcct(""), rank_solo: { state: "Ranked", tier: "GOLD", division: "IV", lp: 75, wins: 4, losses: 3, synced_at: old },
    status: { level: 30, champions: 20, skins: 1, blue_essence: 0, synced_at: old } }]);
  assert.equal(p.inCard(0, "record")[0].textContent, "4勝 3負 57% · 2026/12/28 讀取");
  assert.equal(p.inCard(0, "stat").at(-1).textContent, "2026/12/28 讀取");
});

test("phone: the rank line breaks only between the two ranks; the add links are spaced by gap, not a pseudo-element in the button name", async () => {
  const p = phonePage();
  await p.loaded([{ ...phoneAcct(""), rank_solo: { state: "Ranked", tier: "GOLD", division: "II", lp: 55 } }]);
  assert.deepEqual(p.inCard(0, "rank-part").map((e) => e.textContent), ["單雙 金 II · 55 LP", "彈性 未定級"]);
  assert.equal(p.rankText(null), "尚未取得");
  assert.equal(p.rankText({ state: "Ranked", tier: null, division: null, lp: null }), "未定級");
  assert.equal(page().rankText(null), "尚未取得");
  assert.equal(page().rankText({ state: "Ranked", tier: null, division: null, lp: null }), "未定級");
  const css = fs.readFileSync(path.join(__dirname, "../web/m.css"), "utf8");
  const tokens = fs.readFileSync(path.join(__dirname, "../web/tokens.css"), "utf8");
  const mHtml = fs.readFileSync(path.join(__dirname, "../web/m.html"), "utf8");
  const indexHtml = fs.readFileSync(path.join(__dirname, "../web/index.html"), "utf8");
  assert.match(css, /\.rank-part\s*\{\s*white-space:\s*nowrap;/);
  assert.ok(!/\.adds[^{]*::(after|before)/.test(css), "no separator dot generated inside the buttons");
  assert.match(tokens, /prefers-color-scheme: dark[\s\S]*--muted: #9ea7b3;/, "dark secondary text lives in shared tokens");
  assert.ok(mHtml.includes('href="/m/tokens.css"') && mHtml.indexOf("/m/tokens.css") < mHtml.indexOf("/m/m.css"), "m.html links tokens.css before m.css");
  assert.ok(indexHtml.includes('href="/tokens.css"') && indexHtml.indexOf("/tokens.css") < indexHtml.indexOf("/style.css"), "index.html links tokens.css before style.css");
});

// 點框外面關掉（作者 2026-11-16）：跟按「取消／關閉」一樣；打了字的表單、送出中不關
function outsideClick(p, inside = false) {
  p.dlg.getBoundingClientRect = () => ({ left: 100, right: 500, top: 100, bottom: 400 });
  const at = inside ? { clientX: 300, clientY: 395 } : { clientX: 20, clientY: 20 };
  const e = { target: p.dlg, currentTarget: p.dlg, ...at };
  p.dlg.listeners.pointerdown(e);
  p.dlg.listeners.click(e);
}

test("clicking outside a dialog closes it like Cancel", async () => {
  const p = dialogPage();
  const { formDialog, h } = p.fn("formDialog, h");
  const settings = formDialog("設定", [h("p", {}, "說明")], null);
  outsideClick(p, true);
  assert.ok(p.dlg.open, "a click on the dialog's own padding is not outside");
  outsideClick(p);
  assert.ok(!p.dlg.open);
  assert.equal(await settings, false, "resolves as cancelled");
  const confirm = formDialog("確定？", [h("p", {}, "x")], async () => {}, "確定", [], true);
  outsideClick(p);
  assert.equal(await confirm, false, "a danger confirm dismissed from outside is a cancel, never a yes");
});

test("clicking outside keeps a form that has typed input, and a dialog that is still sending", async () => {
  const p = dialogPage();
  const { formDialog, h } = p.fn("formDialog, h");
  formDialog("新增帳號", [h("input", { name: "n" })], async () => {});
  p.dlg.listeners.input({});
  outsideClick(p);
  assert.ok(p.dlg.open, "typed text is not thrown away by a stray click");
  assert.match(p.ids["#toast"].textContent, /取消/);
  let finish;
  formDialog("送出中", [h("p", {}, "x")], () => new Promise((r) => { finish = r; }));
  p.submit();
  outsideClick(p);
  assert.ok(p.dlg.open, "not closed while the request is in flight");
  finish();
  await tick();
});

test("the second click of the double-click that opened a dialog does not close it", () => {
  const p = dialogPage();
  const { formDialog, h } = p.fn("formDialog, h");
  formDialog("設定", [h("p", {}, "說明")], null);
  p.dlg.getBoundingClientRect = () => ({ left: 100, right: 500, top: 100, bottom: 400 });
  const e = { target: p.dlg, currentTarget: p.dlg, clientX: 20, clientY: 20, timeStamp: 100 }; // 這頁的 performance.now() 固定是 0
  p.dlg.listeners.pointerdown(e);
  p.dlg.listeners.click(e);
  assert.ok(p.dlg.open, "a click right after opening is the double-click, not a dismiss");
  const later = { ...e, timeStamp: 600 };
  p.dlg.listeners.pointerdown(later);
  p.dlg.listeners.click(later);
  assert.ok(!p.dlg.open);
});

test("a dialog without OK (settings) keeps text typed into a field that still needs its own save", () => {
  const p = dialogPage();
  const { formDialog, h } = p.fn("formDialog, h");
  const name = h("input", { name: "new_group" });
  const theme = h("select", { name: "theme" });
  formDialog("設定", [theme, name], null);
  // 選單一改就存：不算沒存的內容
  p.dlg.listeners.focusin({ target: theme });
  p.dlg.listeners.input({ target: theme });
  outsideClick(p);
  assert.ok(!p.dlg.open, "changing an auto-saved select does not block dismiss");
  formDialog("設定", [name], null);
  p.dlg.listeners.focusin({ target: name });
  name.value = "積分";
  p.dlg.listeners.input({ target: name });
  outsideClick(p);
  assert.ok(p.dlg.open, "a half-typed group name is not thrown away");
  name.value = "";
  outsideClick(p);
  assert.ok(!p.dlg.open, "typed and erased again: nothing to lose");
});

test("press inside and release outside (selecting text) does not close the dialog", () => {
  const p = dialogPage();
  const { formDialog, h } = p.fn("formDialog, h");
  formDialog("設定", [h("p", {}, "說明")], null);
  p.dlg.getBoundingClientRect = () => ({ left: 100, right: 500, top: 100, bottom: 400 });
  p.dlg.listeners.pointerdown({ target: p.body, currentTarget: p.dlg, clientX: 300, clientY: 300 });
  p.dlg.listeners.click({ target: p.dlg, currentTarget: p.dlg, clientX: 20, clientY: 20 });
  assert.ok(p.dlg.open);
});

test("phone U42: same detection as the desktop page", () => {
  const p = phonePage();
  for (const [value, kind] of FIELD_ACTION_CASES) assert.equal(p.fieldAction(value)?.kind ?? null, kind, JSON.stringify(value));
});

test("phone U42: email gets 複製 and a web address gets 開啟; tapping them does not start editing", async () => {
  const p = phonePage();
  const fields = [{ id: 1, name: "連結信箱" }, { id: 2, name: "網址" }, { id: 3, name: "縣市" }];
  await p.loaded([{ ...phoneAcct(""), custom_fields: { 1: "synthetic@example.com", 2: "https://example.com/x", 3: "台北市" } }], fields);
  const copyBtn = p.button("複製");
  assert.ok(copyBtn, "copy button for the email");
  assert.equal(copyBtn.attributes["aria-label"], "複製「連結信箱」");
  let stopped = false;
  copyBtn.listeners.click({ stopPropagation() { stopped = true; } });
  await tick();
  assert.ok(stopped, "the tap does not reach the row, which would start editing");
  assert.deepEqual(p.clipboard, ["synthetic@example.com"]);
  assert.equal(p.S.editing, "");
  const link = p.all().find((e) => e.tagName === "a" && e.textContent === "開啟");
  assert.equal(link.attributes.href, "https://example.com/x");
  assert.equal(link.attributes.target, "_blank");
  assert.equal(p.all().filter((e) => (e.className ?? "").includes("field-act")).length, 2, "plain text gets nothing");
});

test("phone U42: notes never get a button even if they are just an address", async () => {
  const p = phonePage();
  await p.loaded([phoneAcct("synthetic@example.com")]);
  assert.equal(p.button("複製"), undefined);
});

// ---- rowInputs 與全新重畫的 DOM 對照驗證 (#22) ----

/** 把 style.cssText 與 CSSOM 屬性合併並依屬性名稱排序，供確定性比對 */
function serializeStyle(style) {
  if (!style) return [];
  const entries = new Map();
  if (style.cssText) {
    for (const decl of String(style.cssText).split(";")) {
      const trimmed = decl.trim();
      if (!trimmed) continue;
      const colon = trimmed.indexOf(":");
      if (colon <= 0) continue;
      const prop = trimmed.slice(0, colon).trim();
      const val = trimmed.slice(colon + 1).trim();
      entries.set(prop.startsWith("--") ? prop : prop.toLowerCase(), val);
    }
  }
  for (const [k, v] of Object.entries(style)) {
    if (k === "cssText" || typeof v === "function" || v === undefined || v === null || v === "") continue;
    entries.set(k.startsWith("--") ? k : kebab(k), String(v));
  }
  return [...entries.entries()].sort(([a], [b]) => a.localeCompare(b));
}

/** 確定性序列化 DOM 樹：含標籤、排序後屬性（含 style）、排除暫時 class 的排序後 classList、排序後 dataset、文字節點與子樹 */
function serializeDom(node, transientClasses = new Set(["copied"])) {
  if (node instanceof DomText || node.nodeType === 3) {
    return { text: String(node.nodeValue ?? "") };
  }
  const attrs = Object.entries(node.attributes ?? {})
    .filter(([, v]) => v !== undefined)
    .sort(([a], [b]) => a.localeCompare(b));
  const classes = (node.className ?? "")
    .split(/\s+/)
    .filter((c) => c && !transientClasses.has(c))
    .sort();
  const dataset = Object.entries(node.dataset ?? {})
    .filter(([, v]) => v !== undefined)
    .sort(([a], [b]) => a.localeCompare(b));
  const style = serializeStyle(node.style);
  return {
    tag: node.tagName.toLowerCase(),
    ...(attrs.length ? { attrs } : {}),
    ...(classes.length ? { classes } : {}),
    ...(dataset.length ? { dataset } : {}),
    ...(style.length ? { style } : {}),
    ...(Object.hasOwn(node, "value") ? { value: node.value } : {}),
    ...(Object.hasOwn(node, "innerHTML") && node.childNodes.length === 0 ? { innerHTML: node.innerHTML } : {}),
    children: node.childNodes.map((c) => serializeDom(c, transientClasses)),
  };
}

const snapshotDom = (node, transientClasses) => JSON.stringify(serializeDom(node, transientClasses), null, 2);

/** 比對就地更新後的 #list 與清空後全新 renderList() 畫出的 DOM 是否完全一致 */
function assertMatchesFresh(p, label = "", { preserveEditors = false } = {}) {
  const list = p.ids["#list"];
  const incremental = snapshotDom(list, p.TRANSIENT_CLASSES);
  if (preserveEditors) {
    for (const li of list.querySelectorAll("li[data-id]")) {
      const id = li.dataset.id ?? "";
      const editor = li.querySelector(".editor");
      if (editor && p.editorOwner.get(editor) === p.S.editing.get(id)) p.stashedEditors.set(id, editor);
    }
  }
  list.replaceChildren();
  p.renderList();
  const fresh = snapshotDom(list, p.TRANSIENT_CLASSES);
  assert.equal(incremental, fresh, label ? `${label}: incremental renderList() must match fresh renderList()` : undefined);
}

/** 建立可做對照驗證的頁面（含預設視窗尺寸、群組與戰績網站） */
async function diffPage(accounts, { layout = "list", status = {}, groups = [{ id: 1, name: "預設" }, { id: 2, name: "副號" }], fields = [] } = {}) {
  const p = page();
  p.viewport(1280, 800);
  p.S.layout = layout;
  p.ids["#list"].classList.toggle("cards", layout === "cards");
  p.S.groups = groups;
  p.S.fields = fields;
  p.S.status = {
    client: "not_running", job: null, league_phase: null, league_open: false, game_running: false,
    damaged_logins: [], switch_lock: null, unfinished_game: false,
    match_history_sites: [{ id: "opgg", name: "OP.GG", live: false }, { id: "ugg", name: "U.GG", live: false }],
    match_history_site: "opgg", game_settings: null, game_settings_lock: null, game_settings_backups: {},
    ...status,
  };
  await p.load(accounts);
  p.renderList();
  return p;
}

test("deterministic DOM serializer sorts attrs/dataset/classes/style, strips transient classes, and includes CSSOM styles", () => {
  const p = page();
  const a = p.dom.createElement("div");
  a.setAttribute("title", "提示");
  a.setAttribute("aria-label", "標籤");
  a.setAttribute("class", "beta copied alpha");
  a.dataset.z = "1";
  a.dataset.a = "2";
  a.style.cssText = "color: red; --tier: #d4a63a;";
  a.style.maxHeight = "120px";
  a.append("文字");

  const b = p.dom.createElement("div");
  b.setAttribute("aria-label", "標籤");
  b.setAttribute("title", "提示");
  b.setAttribute("class", "alpha beta");
  b.dataset.a = "2";
  b.dataset.z = "1";
  b.style.cssText = "--tier:#d4a63a; color:red; max-height:120px";
  b.append("文字");

  assert.equal(snapshotDom(a, p.TRANSIENT_CLASSES), snapshotDom(b, p.TRANSIENT_CLASSES));
  // 確認有捕捉到 style（不像 DomElement.innerHTML 忽略 style）
  b.style.maxHeight = "240px";
  assert.notEqual(snapshotDom(a, p.TRANSIENT_CLASSES), snapshotDom(b, p.TRANSIENT_CLASSES));
});

for (const layout of ["list", "cards"]) {
  test(`[${layout}] differential: account fields, group rename, S.group filter, and lifecycle views`, async () => {
    const now = 1_700_000_000_000;
    const baseA = acct("A", { group_id: 1, riot_id: "Alpha#TW2", region: "TW2" });
    const baseB = acct("B", { group_id: 2, riot_id: "Beta#JP1", region: "JP1", notes: "初始備註" });
    const baseC = acct("C", { group_id: 2, lifecycle: "Archived" });
    const baseD = acct("D", { group_id: 1, lifecycle: "Archived", pinned: true, goal_solo: { tier: "GOLD", division: "IV", lp: null }, goal_solo_met: false });
    const p = await diffPage([baseA, baseB, baseC, baseD], { layout });
    p.setNow(now);
    p.renderList();
    assertMatchesFresh(p, "initial");

    // 帳號欄位更新（暱稱、Riot ID、區服、備註、置頂、鎖定、快速登入、牌位、目標、帳號狀態）
    await background(p, [
      acct("A", {
        group_id: 1, nickname: "改名A", riot_id: "NewA#KR", region: "KR", notes: "新增的備註",
        pinned: true, lock_reason: "等改名", session: "Expired",
        rank_solo: rank({ state: "Ranked", tier: "GOLD", division: "II", lp: 55, synced_at: now }),
        rank_flex: rank({ state: "Ranked", tier: "SILVER", division: "I", lp: 20, synced_at: now }),
        goal_solo: { tier: "PLATINUM", division: "IV", lp: null }, goal_solo_met: false, goal_solo_left: 245,
        goal_flex: { tier: "SILVER", division: "I", lp: null }, goal_flex_met: true,
        status: { synced_at: now, last_error: null, level: 99, champions: 50, skins: 12, blue_essence: 4500, banned: true, warnings: ["INAPPROPRIATE_TEXT"] },
        updated_at: 2,
      }),
      // 背景更新時被封存：離開使用中檢視
      acct("B", { group_id: 2, riot_id: null, region: null, notes: "", lifecycle: "Archived", updated_at: 2 }),
      baseC,
      baseD,
    ]);
    assertMatchesFresh(p, "account fields updated");

    // 群組改名（S.group == null 時列的群組標籤應跟著更新）
    p.S.groups = [{ id: 1, name: "預設" }, { id: 2, name: "小號" }];
    p.renderList();
    assertMatchesFresh(p, "group renamed while unfiltered");

    // 切換 S.group 篩選（選中群組 2 時隱藏群組標籤；再改名並切回全部）
    p.S.group = 2;
    p.renderList();
    assertMatchesFresh(p, "group filter set to 2");

    p.S.groups = [{ id: 1, name: "預設" }, { id: 2, name: "戰隊號" }];
    p.renderList();
    assertMatchesFresh(p, "group renamed while filtered");

    p.S.group = null;
    p.renderList();
    assertMatchesFresh(p, "group filter cleared after rename");

    // 切換封存 / 使用中檢視
    p.S.view = "archived";
    p.renderList();
    assertMatchesFresh(p, "archived view");
    const shownIds = () => p.ids["#list"].children.map((li) => li.dataset.id).sort();
    assert.deepEqual(shownIds(), ["B", "C", "D"], "the one archived during the update is listed with the others");

    // 封存檢視裡有一筆被復原：離開封存檢視
    await background(p, [p.accounts().find((a) => a.id === "A"), acct("B", { group_id: 2, riot_id: null, region: null, notes: "", lifecycle: "Active", updated_at: 3 }), baseC, baseD]);
    assertMatchesFresh(p, "restored while viewing archived");
    assert.deepEqual(shownIds(), ["C", "D"]);

    p.S.view = "active";
    p.renderList();
    assertMatchesFresh(p, "back to active view");
    assert.deepEqual(shownIds(), ["A", "B"]);
  });

  test(`[${layout}] differential: custom fields add/edit/reorder/delete, values, and expandedCustomFields`, async () => {
    const p = await diffPage([
      acct("A", { custom_fields: { 1: "練習" } }),
      acct("B", { custom_fields: {} }),
    ], { layout, fields: [{ id: 1, name: "用途" }, { id: 2, name: "縣市" }] });
    assertMatchesFresh(p, "initial custom fields");

    // 新增共用自訂欄位
    p.S.fields = [{ id: 1, name: "用途" }, { id: 2, name: "縣市" }, { id: 3, name: "聯絡" }];
    p.renderList();
    assertMatchesFresh(p, "field added");

    // 更新帳號自訂欄位值（純文字 -> email -> url）與展開狀態
    await background(p, [
      acct("A", { custom_fields: { 1: "https://example.com/profile", 2: "台北市", 3: "synthetic@example.com" }, updated_at: 2 }),
      acct("B", { custom_fields: { 3: "synthetic@example.com" }, updated_at: 2 }),
    ]);
    assertMatchesFresh(p, "custom field values updated (url + email)");

    p.expandedCustomFields.add("A");
    p.expandedCustomFields.add("B");
    p.renderList();
    assertMatchesFresh(p, "expandedCustomFields added");

    // 修改欄位名稱並調整順序
    p.S.fields = [{ id: 3, name: "信箱" }, { id: 1, name: "戰績網" }, { id: 2, name: "地區" }];
    p.renderList();
    assertMatchesFresh(p, "fields renamed and reordered");

    // 收合並刪除欄位定義
    p.expandedCustomFields.delete("A");
    p.S.fields = [{ id: 3, name: "信箱" }];
    p.renderList();
    assertMatchesFresh(p, "collapsed and fields deleted");
  });

  test(`[${layout}] differential: currentId, S.connected, defaultSite, and primaryAction states`, async () => {
    const links = [
      { site: "opgg", name: "OP.GG", url: "https://op.gg/example", custom: false, live: false },
      { site: "ugg", name: "U.GG", url: "https://u.gg/example", custom: false, live: false },
    ];
    const p = await diffPage([
      acct("A", { session: "Linked", match_history: links }),
      acct("B", { session: "Expired", match_history: links }),
      acct("C", { session: null, lock_reason: "暫停" }),
    ], { layout });
    assertMatchesFresh(p, "initial");

    // currentId 切換 + LoL 開啟
    p.S.status = { ...p.S.status, client: "signed_in", current_account_id: "A", league_open: true, league_phase: "Lobby" };
    p.renderList();
    assertMatchesFresh(p, "A signed in with LoL open");

    // damaged_logins 命中目前帳號（「LoL 已開啟」->「更新快速登入」）
    p.S.status = { ...p.S.status, damaged_logins: ["A"] };
    p.renderList();
    assertMatchesFresh(p, "A in damaged_logins");

    // doneJustNow 覆寫 currentId
    p.S.status = { ...p.S.status, damaged_logins: [], league_open: false };
    p.S.doneJustNow = "B";
    p.renderList();
    assertMatchesFresh(p, "doneJustNow = B");
    p.S.doneJustNow = null;

    // job 進行中 -> 等你登入 -> 完成
    p.S.status = { ...p.S.status, job: synthJob({ account_id: "B", stage: "Preparing", message: "關閉 Riot Client" }) };
    p.renderList();
    assertMatchesFresh(p, "job preparing on B");

    p.S.status = { ...p.S.status, job: synthJob({ account_id: "B", stage: "AwaitingUser", message: "請登入" }) };
    p.renderList();
    assertMatchesFresh(p, "job awaiting user on B");

    p.S.status = { ...p.S.status, job: synthJob({ account_id: "B", stage: "Done", message: "完成", finished_at: 100 }), current_account_id: "B" };
    p.renderList();
    assertMatchesFresh(p, "job done on B");

    // switch_lock 與戰績網站切換 (defaultSite)
    p.S.status = { ...p.S.status, job: null, switch_lock: "選角中，現在不能切換帳號", match_history_site: "ugg" };
    p.renderList();
    assertMatchesFresh(p, "switch_lock + ugg site");

    // S.connected 斷線 / 恢復連線
    p.S.connected = false;
    p.renderList();
    assertMatchesFresh(p, "disconnected");

    p.S.connected = true;
    p.S.status = { ...p.S.status, switch_lock: null, match_history_site: null };
    p.renderList();
    assertMatchesFresh(p, "reconnected + default site");
  });

  test(`[${layout}] differential: open more menu with groups 1<->2, defaultSite, and S.status/game_settings changes`, async () => {
    const links = [
      { site: "opgg", name: "OP.GG", url: "https://op.gg/a", custom: false, live: false },
      { site: "ugg", name: "U.GG", url: "https://u.gg/a", custom: false, live: false },
    ];
    const p = await diffPage([
      acct("A", { session: "Linked", match_history: links }),
      acct("B", { session: "Linked" }),
    ], { layout, groups: [{ id: 1, name: "預設" }] });

    // 開啟「更多」選單（1 個群組）
    p.S.openMenu = "A";
    p.renderList();
    assertMatchesFresh(p, "menu open with 1 group");

    // 群組數跨過 1 -> 2（「移到群組…」出現）
    p.S.groups = [{ id: 1, name: "預設" }, { id: 2, name: "副號" }];
    p.renderList();
    assertMatchesFresh(p, "menu open with 2 groups");

    // 群組數跨過 2 -> 1（「移到群組…」消失）
    p.S.groups = [{ id: 1, name: "預設" }];
    p.renderList();
    assertMatchesFresh(p, "menu open back to 1 group");

    // S.status 變更：已登入 + switch_lock + league_open + 遊戲設定 + 備份 + game_settings_lock
    p.S.status = { ...p.S.status, client: "signed_in", current_account_id: "A", switch_lock: "排隊中", league_open: true };
    p.renderList();
    assertMatchesFresh(p, "menu open: signed_in + switch_lock + league_open");

    p.S.status = {
      ...p.S.status,
      switch_lock: null,
      game_settings: { captured_at: 1000, source: "合成A", source_account_id: "A" },
      game_settings_backups: { A: 2000 },
      game_settings_lock: "遊戲開著，先退出遊戲，套用後再重新連線",
    };
    p.renderList();
    assertMatchesFresh(p, "menu open: game_settings + backup + game_settings_lock");

    p.S.status = { ...p.S.status, game_settings_lock: null, match_history_site: "ugg" };
    p.renderList();
    assertMatchesFresh(p, "menu open: game_settings unlocked + site ugg");

    // 換到另一列的選單再關閉
    p.S.openMenu = "B";
    p.renderList();
    assertMatchesFresh(p, "menu switched to B");

    p.S.openMenu = null;
    p.renderList();
    assertMatchesFresh(p, "menu closed");
  });

  test(`[${layout}] differential: chat restriction expiry crossing Date.now()`, async () => {
    const now = 1_700_000_000_000;
    const p = await diffPage([], { layout });
    p.setNow(now);
    await p.load([
      acct("A", {
        rank_solo: rank({ state: "Unranked", synced_at: now - 10_000 }),
        status: { synced_at: now - 10_000, chat_restricted: true, chat_until: now + 60_000, chat_games: null, read_at: { chat_restricted: now - 10_000 } },
      }),
      acct("B", {
        rank_solo: rank({ state: "Unranked", synced_at: now - 10_000 }),
        status: { synced_at: now - 10_000, chat_restricted: true, chat_until: now + 60_000, chat_games: 5, read_at: { chat_restricted: now - 10_000 } },
      }),
      acct("C", { rank_solo: rank({ state: "Unranked", synced_at: now - 10_000 }) }),
    ]);
    p.renderList();
    assert.equal(p.row("A").findAll("bad").length, 1);
    assertMatchesFresh(p, "before chat restriction expiry");

    // 時間跨過 chat_until（同步更新相對時間，同 app.js 定時器）
    p.setNow(now + 120_000);
    p.tickAgo();
    p.renderList();
    assert.equal(p.row("A").findAll("bad").length, 0, "expired time-only restriction drops off");
    assert.match(p.row("B").findAll("bad")[0].textContent, /剩 5 場/);
    assertMatchesFresh(p, "after chat restriction expiry");
  });

  test(`[${layout}] differential: S.editing toggle, background update while editing, and transient copied class`, async () => {
    const p = await diffPage([
      acct("A", { notes: "舊備註", custom_fields: { 1: "練習" }, goal_solo: { tier: "GOLD", division: "I", lp: null }, goal_solo_met: false }),
      acct("B", { session: "Valid" }),
    ], { layout, fields: [{ id: 1, name: "用途" }] });
    assertMatchesFresh(p, "initial");

    // S.editing 切換（不保留舊編輯框：全新重畫也會建出同一套編輯器結構）
    p.S.editing.set("A", { kind: "notes" });
    p.renderList();
    assertMatchesFresh(p, "editing notes");

    p.S.editing.set("A", { kind: "goal", field: "goal_solo" });
    p.renderList();
    assertMatchesFresh(p, "editing goal_solo");

    p.S.editing.set("A", { kind: "goal", field: "goal_flex" });
    p.renderList();
    assertMatchesFresh(p, "editing goal_flex");

    p.S.editing.set("A", { kind: "custom", field: "1" });
    p.renderList();
    assertMatchesFresh(p, "editing custom field 1");

    // 編輯中遇到背景更新（含搜尋藏起再顯示）與正在編輯的欄位被遠端修改：比對時照切換版面邏輯暫存編輯框
    p.S.editing.set("A", { kind: "notes" });
    p.renderList();
    p.row("A").querySelector("textarea").value = "使用者草稿";
    await background(p, [
      acct("A", { notes: "別處的備註", region: "KR", custom_fields: { 1: "上分" }, updated_at: 2 }),
      acct("B", { session: "Valid" }),
    ]);
    assertMatchesFresh(p, "background update while editing notes", { preserveEditors: true });

    p.S.query = "合成B";
    p.renderList();
    assertMatchesFresh(p, "hidden by search while editing", { preserveEditors: true });

    p.S.query = "";
    p.renderList();
    assertMatchesFresh(p, "restored from search while editing", { preserveEditors: true });

    p.S.editing.delete("A");
    p.renderList();
    assertMatchesFresh(p, "editing stopped");

    // 暫時 class（copied）在就地更新後仍保留，且序列化器將其排除後與全新重畫一致
    p.S.status.unlocked = true;
    const copyPw = p.row("B").querySelector(".actions").children[2];
    copyPw.listeners.click({ currentTarget: copyPw });
    p.answer("POST", "/api/accounts/B/copy", {});
    await tick();
    assert.ok(copyPw.classList.contains("copied"));
    await background(p, [
      acct("A", { notes: "別處的備註", region: "KR", custom_fields: { 1: "上分" }, updated_at: 2 }),
      acct("B", { session: "Valid", notes: "觸發重畫", updated_at: 3 }),
    ]);
    assert.ok(p.row("B").querySelector(".actions").children[2].classList.contains("copied"));
    assertMatchesFresh(p, "transient copied class excluded from differential check");
  });
}

test("[list] differential: fitCustomFields collapses filled fields when height is constrained", async () => {
  const proto = DomElement.prototype;
  const orig = proto.getBoundingClientRect;
  proto.getBoundingClientRect = function () {
    if (this.classList?.contains("who") || this.classList?.contains("rank")) return { top: 0, bottom: 60, left: 0, right: 200, width: 200, height: 60 };
    if (this.classList?.contains("custom-fields") || this.classList?.contains("custom-cell")) return { top: 0, bottom: 100, left: 0, right: 200, width: 200, height: 100 };
    if (this.classList?.contains("cf-foot")) return { top: 80, bottom: 100, left: 0, right: 200, width: 200, height: 20 };
    if (this.classList?.contains("cf")) {
      const idx = this.parentNode ? this.parentNode.children.indexOf(this) : 0;
      return { top: idx * 25, bottom: (idx + 1) * 25, left: 0, right: 200, width: 200, height: 25 };
    }
    return { top: 0, bottom: 0, left: 0, right: 0, width: 0, height: 0 };
  };
  try {
    const p = await diffPage([
      acct("A", { custom_fields: { 1: "a", 2: "b", 3: "c", 4: "d" } }),
    ], { fields: [{ id: 1, name: "欄一" }, { id: 2, name: "欄二" }, { id: 3, name: "欄三" }, { id: 4, name: "欄四" }] });
    assert.equal(p.row("A").findAll("cf-more")[0].textContent, "還有 2 項");
    assertMatchesFresh(p, "collapsed custom fields");

    p.expandedCustomFields.add("A");
    p.renderList();
    assert.equal(p.row("A").findAll("cf-more")[0].textContent, "收合");
    assertMatchesFresh(p, "expanded custom fields under height constraint");
  } finally {
    proto.getBoundingClientRect = orig;
  }
});

test("differential: switching between list and cards layouts with an open editor matches fresh render", async () => {
  const p = await diffPage([acct("A", { notes: "備註", rank_solo: rank({ state: "Ranked", tier: "DIAMOND", division: "III", lp: 30 }) })]);
  p.S.editing.set("A", { kind: "notes" });
  p.renderList();
  const ta = p.row("A").querySelector("textarea");
  ta.value = "切換版面中的草稿";
  assertMatchesFresh(p, "initial list with editor", { preserveEditors: true });

  // app.js 切換版面時會暫存編輯框並清空 #list 後重畫
  const switchLayout = (next) => {
    p.S.layout = next;
    p.ids["#list"].classList.toggle("cards", next === "cards");
    for (const li of p.ids["#list"].querySelectorAll("li[data-id]")) {
      const id = li.dataset.id ?? "";
      const editor = li.querySelector(".editor");
      if (editor && p.editorOwner.get(editor) === p.S.editing.get(id)) p.stashedEditors.set(id, editor);
    }
    p.ids["#list"].replaceChildren();
    p.renderList();
  };

  switchLayout("cards");
  assert.equal(p.row("A").querySelector("textarea").value, "切換版面中的草稿");
  assertMatchesFresh(p, "list -> cards with editor", { preserveEditors: true });

  switchLayout("list");
  assert.equal(p.row("A").querySelector("textarea").value, "切換版面中的草稿");
  assertMatchesFresh(p, "cards -> list with editor", { preserveEditors: true });
});

test("negative self-check: stale rowDrawn cache hit is caught by differential DOM assertion", async () => {
  const p = await diffPage([acct("A", { notes: "舊備註" })]);
  assertMatchesFresh(p, "baseline");

  // 模擬資料已經改變，但 rowDrawn 快取誤回傳和「新輸入」一樣的鍵（假命中，跳過重建）
  const updated = acct("A", { notes: "新備註", updated_at: 2 });
  p.S.accounts.set("A", updated);
  p.rowDrawn.set(p.row("A"), p.rowInputs(updated));
  p.renderList();

  assert.throws(
    () => assertMatchesFresh(p, "stale rowDrawn"),
    { name: "AssertionError" },
    "differential assertion must catch stale DOM when rowDrawn skips redraw",
  );
});

// ---- 切帳與解鎖的網頁細節 ----

// R1、R9：按下到助手回應之間按鈕要先鎖住；用 aria-disabled 擋，鍵盤按下去的焦點留在原按鈕，切完也還在
test("a pressed 切換 locks every switch button until the assistant answers, and keeps the keyboard focus to the end", async () => {
  const p = await listed([acct("A"), acct("B")]);
  const primary = (id) => p.row(id).querySelector(".primary");
  const button = primary("A");
  p.focus(button);
  button.listeners.click();
  await tick();
  assert.equal(p.pending("POST", "/api/switch"), 1);
  assert.deepEqual([button.textContent, button.getAttribute("aria-disabled"), button.hasAttribute("disabled")], ["處理中…", "true", false]);
  assert.equal(primary("B").getAttribute("aria-disabled"), "true", "the other rows wait too");
  assert.equal(p.dom.activeElement, button, "the focus stays on the pressed button");
  button.listeners.click();
  primary("B").listeners.click();
  await tick();
  assert.equal(p.pending("POST", "/api/switch"), 1, "pressing again sends nothing");
  p.answer("POST", "/api/switch", synthJob({ account_id: "A", account_name: "合成A", stage: "Checking", message: "檢查 Riot Client 狀態" }));
  await tick();
  assert.deepEqual([primary("A"), button.textContent, p.dom.activeElement], [button, "進行中…", button]);
  p.S.status = { ...p.S.status, client: "signed_in", current_account_id: "A", job: synthJob({ account_id: "A", stage: "Done", finished_at: Date.now() }) };
  p.renderList();
  assert.deepEqual([primary("A"), button.textContent, button.hasAttribute("aria-disabled"), p.dom.activeElement], [button, "開啟 LoL", false, button]);
});

// R3：別的分頁先起了切帳，助手回傳那一個：說出來，不要靜默忽略
test("pressing an account while another tab's switch is running says which account is switching", async () => {
  const p = await listed([acct("A"), acct("B")]);
  p.startSwitch(p.S.accounts.get("B"));
  p.answer("POST", "/api/switch", synthJob({ account_id: "A", account_name: "合成A", stage: "AwaitingUser", message: "請在 Riot Client 登入這個帳號" }));
  await tick();
  assert.equal(p.ids["#toast"].textContent, "正在切換「合成A」，完成或取消後再試");
});

// R2：好幾個請求同時要解鎖，只跳一個 Windows Hello；等待時鎖頭說在等，通過後提示收掉
test("requests that all need unlocking share one Windows Hello, and its hint goes away once it is done", async () => {
  const p = page();
  p.S.status = { unlocked: false, job: null };
  const done = Promise.all([p.api("POST", "/api/x"), p.api("POST", "/api/y")]);
  p.answer("POST", "/api/x", { error: "需要先解鎖" }, 0, 423);
  p.answer("POST", "/api/y", { error: "需要先解鎖" }, 0, 423);
  await tick();
  assert.equal(p.pending("POST", "/api/unlock"), 1, "one Hello, not two");
  assert.equal(p.ids["#lock"].textContent, "等待 Windows Hello…");
  assert.equal(p.ids["#toast"].textContent, "請在 Windows Hello 視窗確認身分");
  p.toggleLock();
  await tick();
  assert.equal(p.pending("POST", "/api/unlock"), 1, "pressing the lock meanwhile waits for the same one");
  p.answer("POST", "/api/unlock", null);
  await tick();
  assert.deepEqual([p.pending("POST", "/api/x"), p.pending("POST", "/api/y")], [1, 1], "both are sent again");
  assert.equal(p.ids["#lock"].textContent, "已解鎖");
  assert.equal(p.ids["#toast"].hidden, true, "the Hello hint is gone");
  p.answer("POST", "/api/x", {});
  p.answer("POST", "/api/y", {});
  await done;
});

// R4：鎖回會讓進行中的切帳停下來：先問；沒有切帳時照舊直接鎖
test("locking during a switch asks first, because it stops the switch", async () => {
  const p = dialogPage();
  p.S.status = { unlocked: true, job: synthJob({ stage: "AwaitingUser", message: "請在 Riot Client 登入這個帳號" }) };
  const kept = p.toggleLock();
  await tick();
  assert.equal(p.title.textContent, "鎖回");
  assert.equal(p.body.textContent, "正在切換「合成帳號」，鎖回會停止這次切換。");
  assert.equal(p.ok.textContent, "仍要鎖回");
  p.cancel.onclick();
  await kept;
  assert.equal(p.pending("POST", "/api/lock"), 0, "kept unlocked");
  p.S.status.job = synthJob({ stage: "Done", finished_at: Date.now() });
  p.toggleLock();
  await tick();
  assert.equal(p.pending("POST", "/api/lock"), 1, "no switch running: locks at once");
});

// R5：取消要等手上那一步做完才停：按下去馬上改成「停止中…」；送不出去就變回來
test("停止後續步驟 turns into 停止中… at once, and back if the cancel could not be sent", async () => {
  const p = withJob(synthJob({ stage: "Preparing", message: "關閉 Riot Client" }));
  p.renderBanners();
  const stop = () => p.ids["#banners"].children[0].children.at(-1);
  stop().listeners.click();
  assert.deepEqual([stop().textContent, stop().hasAttribute("disabled")], ["停止中…", true]);
  p.answer("DELETE", "/api/job", { error: "目前沒有進行中的切帳" }, 0, 409);
  await tick();
  assert.deepEqual([stop().textContent, stop().hasAttribute("disabled")], ["停止後續步驟", false]);
  assert.equal(p.ids["#toast"].textContent, "目前沒有進行中的切帳");
});

// R6：取消後沒有人登入時，客戶端那一行說下一步（切帳進行中不說，橫幅在講）
test("with nobody signed in the client line says how to sign in, except while a switch is on its way", () => {
  const p = page();
  p.S.status = { client: "needs_login", job: null };
  p.renderClientLine();
  assert.equal(p.ids["#client-line"].textContent, "Riot Client 停在登入畫面 · 按帳號的「切換」登入");
  p.S.status.job = synthJob({ stage: "AwaitingUser", message: "請在 Riot Client 登入這個帳號" });
  p.renderClientLine();
  assert.equal(p.ids["#client-line"].textContent, "Riot Client 停在登入畫面");
});

// R6：別的原因停下來的切帳（例如重新鎖定），橫幅點名是哪個帳號、說怎麼回去，不再「已取消：已…」
test("a stopped switch's banner names the account and says how to get back", () => {
  const p = withJob(synthJob({ stage: "Cancelled", message: "已重新鎖定，已停止後續步驟；沒有保存這次登入", finished_at: Date.now() }));
  p.renderBanners();
  assert.equal(p.ids["#banners"].children[0].children[0].textContent, "「合成帳號」沒有切換完成：已重新鎖定，已停止後續步驟；沒有保存這次登入。要回到原本的帳號，按它的「切換」");
  const retry = withJob(synthJob({ stage: "Cancelled", message: "已重新鎖定，請解鎖後再試", finished_at: Date.now() }));
  retry.renderBanners();
  assert.equal(retry.ids["#banners"].children[0].children[0].textContent, "「合成帳號」沒有切換完成：已重新鎖定，請解鎖後再試", "already says what to do");
});

// R7：切換中的那筆，選單裡助手一定會拒絕的項目先停用並說原因；連結目前登入要等任何切帳結束
test("while an account is switching, its menu disables what the assistant would refuse and says why", async () => {
  const p = await listed([acct("A"), acct("B")]);
  p.S.status = { ...p.S.status, client: "signed_in", current_account_id: "B", job: synthJob({ account_id: "A", stage: "AwaitingUser", message: "請在 Riot Client 登入這個帳號" }) };
  const menu = (id) => {
    p.S.openMenu = id;
    const items = p.moreMenu(p.S.accounts.get(id), (k) => k, false).descendants().filter((e) => e.tagName === "button" && e.getAttribute("role") === "menuitem");
    return (label) => { const b = items.find((e) => e.textContent === label); return b.hasAttribute("disabled") ? b.title : "enabled"; };
  };
  const a = menu("A");
  assert.equal(a("鎖定帳號…"), "這個帳號正在切換，完成或取消後再修改鎖定");
  assert.equal(a("封存"), "這個帳號正在切換，完成或取消後再封存");
  assert.equal(a("連結目前登入"), "切帳進行中，完成後再連結");
  assert.equal(a("編輯資料"), "enabled");
  const b = menu("B");
  assert.equal(b("封存"), "enabled", "only the switching account");
  assert.equal(b("連結目前登入"), "切帳進行中，完成後再連結", "the assistant refuses it during any switch");
});

// R8：斷線時進行中的切帳標成最後已知、不倒數、不能取消；助手重新啟動回來後沒有那個工作了，說它中斷了，留著等人關
test("a switch seen before the assistant went away is marked last known, and said to be interrupted when the assistant comes back without it", async () => {
  const p = withJob(synthJob({ stage: "AwaitingUser", message: "請在 Riot Client 登入這個帳號", login_deadline: Date.now() + 60_000 }));
  p.S.connected = false;
  p.renderBanners();
  const banner = () => p.ids["#banners"].children[0];
  assert.ok(banner().children[0].textContent.startsWith("最後已知（助手未連線）：「合成帳號」等你登入"), banner().textContent);
  assert.equal(banner().querySelector(".countdown"), null, "no countdown that may have stopped");
  assert.equal(banner().children.at(-1).hasAttribute("disabled"), true, "cancel cannot be sent");
  p.S.connected = true;
  for (let i = 0; i < 2; i++) {
    const reading = p.refreshStatus();
    p.answer("GET", "/api/status", { client: "needs_login", unlocked: false, job: null });
    await reading;
    assert.equal(banner()?.children[0].textContent, "失敗：助手重新啟動，「合成帳號」的切換中斷了。要再試，按它的按鈕重新開始", `status read ${i + 1}`);
  }
});

// 助手啟動後的第一次切換：切換前問的狀態（那時還沒有工作）可能比切換的回應晚到，那不是助手重新啟動
test("a status asked for before the switch started but answered after it does not call the running switch interrupted", async () => {
  const p = await listed([acct("A"), acct("B")]);
  const primary = (id) => p.row(id).querySelector(".primary");
  const reading = p.refreshStatus();
  const switching = p.startSwitch(p.S.accounts.get("A"));
  p.answer("POST", "/api/switch", synthJob({ account_id: "A", account_name: "合成A", stage: "AwaitingUser", message: "請在 Riot Client 登入這個帳號" }));
  await switching;
  p.answer("GET", "/api/status", { ...p.S.status, job: null });
  await reading;
  const banner = p.ids["#banners"].children[0];
  assert.equal(banner.children[0].textContent, "「合成A」等你登入：請在 Riot Client 登入這個帳號");
  assert.equal(banner.children.at(-1).textContent, "停止後續步驟", "it can still be stopped");
  assert.equal(primary("A").textContent, "等你登入");
  assert.equal(primary("B").getAttribute("aria-disabled"), "true", "no second switch while it runs");
});

// N1、N2：Hello 還在等的時候提示一直留著；電腦停在鎖定畫面時助手拒絕，切換鈕放開並說原因
test("the Windows Hello hint stays for as long as Hello is waiting, and a refused unlock frees the button and says why", async () => {
  const p = await listed([acct("A")]);
  p.S.status = { ...p.S.status, unlocked: false, job: null };
  const before = p.timers.length;
  const switching = p.startSwitch(p.S.accounts.get("A"));
  p.answer("POST", "/api/switch", { error: "需要先解鎖" }, 0, 423);
  await tick();
  assert.equal(p.ids["#toast"].textContent, "請在 Windows Hello 視窗確認身分");
  assert.equal(p.timers.length, before, "nothing is scheduled to hide it");
  p.answer("POST", "/api/unlock", { error: "電腦停在鎖定畫面，先解鎖電腦再試" }, 0, 403);
  await switching;
  assert.equal(p.ids["#toast"].textContent, "電腦停在鎖定畫面，先解鎖電腦再試");
  assert.equal(p.timers.length, before + 1, "an ordinary message still goes away by itself");
  assert.equal(p.ids["#lock"].textContent, "已鎖定");
  assert.equal(p.S.pending, null, "the switch button is free again");
  assert.equal(p.pending("POST", "/api/switch"), 0, "the switch is not sent again");
});

/** 登入 A、LoL 開著，助手說它跟存的設定不一樣；source 是存設定的那個帳號 */
async function reminded(source, status = {}) {
  const p = dialogPage();
  p.S.authorized = p.S.connected = true;
  await p.load([acct("A"), acct("B")]);
  p.S.status = { client: "signed_in", current_account_id: "A", job: null, league_phase: "Lobby", league_open: true, game_running: false, damaged_logins: [], match_history_sites: [],
    game_settings: { captured_at: 1, source, source_account_id: source }, game_settings_lock: null, game_settings_backups: {}, game_settings_reminder: { account_id: "A", count: 3 }, ...status };
  p.renderBanners();
  p.buttons = () => p.ids["#banners"].descendants().filter((e) => e.tagName === "button");
  return p;
}

test("signing in to an account whose game settings differ shows a banner that can apply them, and 這次不用 puts it away", async () => {
  const p = await reminded("B");
  assert.match(p.ids["#banners"].textContent, /「合成A」的遊戲設定跟你存的不一樣（3 項）/);
  assert.equal(p.ids["#notices"].children.length, 0, "docked at the bottom, so the list is not pushed down");
  assert.deepEqual([...p.buttons().map((b) => b.textContent)], ["看差異", "套用", "這次不用"]);
  // 開了遊戲：套用停用、直接寫原因
  p.S.status.game_settings_lock = "遊戲開著，先退出遊戲，套用後再重新連線";
  p.renderBanners();
  assert.match(p.ids["#banners"].textContent, /遊戲開著，先退出遊戲/);
  assert.equal(p.buttons()[1].attributes.disabled, "");
  p.S.status.game_settings_lock = null;
  p.renderBanners();
  // 套到別的帳號照舊先問
  p.buttons()[1].listeners.click();
  assert.equal(p.title.textContent, "套用我的遊戲設定");
  assert.ok(!p.requests.some((r) => r.url === "/api/game-settings/apply"));
  p.cancel.onclick();
  await tick();
  p.buttons()[2].listeners.click();
  p.answer("DELETE", "/api/game-settings/reminder", {});
  await tick();
  assert.equal(p.ids["#banners"].children.length, 0);
});

test("team voice settings have their own group, readable values, and a failure of theirs is said next to what was applied", async () => {
  const p = await reminded("B");
  p.S.status.game_settings.voice = true;
  const [see, apply] = p.buttons();
  see.listeners.click();
  const item = (name, now, saved) => ({ file: "voice", section: "lol-premade-voice", name, now, saved });
  p.answer("GET", "/api/game-settings/differences", { account_id: "A", items: [
    item("autoJoin", "false", "true"), item("inputMode", "voiceActivity", "pushToTalk"), item("pushToTalkTeamKey", null, "[z]")] });
  await tick();
  const text = p.ids["#dlg-body"].textContent;
  for (const part of ["語音（3）", "自動加入組隊語音", "自動感應", "按鍵說話（隊伍）", "[z]"]) assert.ok(text.includes(part), `${part}: ${text}`);
  p.cancel.onclick();
  await tick();
  apply.listeners.click();
  assert.match(p.ids["#dlg-body"].textContent, /隊伍語音.*麥克風目前的靜音/);
  await p.submit();
  p.answer("POST", "/api/game-settings/apply", { target: "合成A", changed: 2, refused: 0, unconfirmed: 0, backed_up: false, reconnect: false, voice_error: "LoL 回應 500" });
  await tick();
  assert.equal(p.ids["#toast"].textContent, "已套用 2 項到「合成A」；隊伍語音沒有套用（LoL 回應 500）");
});

test("the account the settings were saved from is asked to save again instead; other accounts and running switches show no reminder", async () => {
  const p = await reminded("A", { game_settings_lock: "遊戲開著，先退出遊戲，套用後再重新連線" });
  assert.deepEqual([...p.buttons().map((b) => b.textContent)], ["看差異", "存成我的遊戲設定", "這次不用"]);
  assert.equal(p.buttons()[1].attributes.disabled, undefined, "saving only reads, a running game does not block it");
  p.S.status.current_account_id = "B";
  p.renderBanners();
  assert.equal(p.ids["#banners"].children.length, 0, "someone else is signed in now");
  p.S.status.current_account_id = "A";
  p.S.status.job = { id: "j", account_id: "B", account_name: "B", stage: "ClosingClient", message: "關閉中", started_at: 1 };
  p.renderBanners();
  assert.ok(!p.ids["#banners"].textContent.includes("遊戲設定"));
});

test("看差異 lists each setting with the current and the saved value in plain words, keeping League's own name", async () => {
  const p = await reminded("B");
  p.buttons()[0].listeners.click();
  p.answer("GET", "/api/game-settings/differences", { account_id: "A", items: [
    { file: "game", section: "General", name: "MysteryThing", now: null, saved: "2" },
    { file: "game", section: "General", name: "CursorScale", now: "0.5000", saved: "0.7500" },
    { file: "game", section: "Volume", name: "MasterVolume", now: "0.2500", saved: "0.8000" },
    { file: "game", section: "HUD", name: "ShowTimestamps", now: "0", saved: "1" },
    { file: "input", section: "GameEvents", name: "evtSmartCastSpell2", now: "[<Unbound>],[<Unbound>]", saved: "[w]" },
    { file: "input", section: "Quickbinds", name: "evtUseItem1smart", now: "0", saved: "1" },
  ] });
  await tick();
  assert.equal(p.title.textContent, "遊戲設定的差異：合成A");
  const rows = p.body.descendants().filter((e) => e.tagName === "tr").map((r) => [...r.children.map((c) => c.textContent)]).filter((r) => r[0] !== "設定");
  assert.deepEqual([...rows], [
    ["游標大小CursorScale", "0.5", "0.75"],
    ["MysteryThing", "（沒有這項）", "2"],
    ["聊天顯示時間ShowTimestamps", "關", "開"],
    ["主音量MasterVolume", "25%", "80%"],
    ["W 技能：快速施法evtSmartCastSpell2", "沒設按鍵", "[w]"],
    ["道具 1 用快速施法evtUseItem1smart", "關", "開"],
  ]);
});

test("settings field move uses the field id after the shared field list changes", async () => {
  const p = page();
  p.S.fields = [{ id: 1, name: "甲" }, { id: 2, name: "乙" }, { id: 3, name: "丙" }];
  const pending = p.moveField(3, -1);
  p.answer("PUT", "/api/fields/order", [{ id: 1, name: "甲" }, { id: 3, name: "丙" }, { id: 2, name: "乙" }]);
  await pending;
  // 清單在這中間少了乙：再把丙往前移，送出的順序仍以丙目前的位置為準，不會拿舊的索引去換
  p.S.fields = [{ id: 1, name: "甲" }, { id: 3, name: "丙" }];
  const again = p.moveField(3, -1);
  const order = p.requests.find((r) => r.method === "PUT" && r.url === "/api/fields/order");
  assert.ok(order, "moveField should send the current order");
  assert.deepEqual(JSON.parse(order.body).ids, [3, 1]);
  p.answer("PUT", "/api/fields/order", [{ id: 3, name: "丙" }, { id: 1, name: "甲" }]);
  await again;
});
