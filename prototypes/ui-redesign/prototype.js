(() => {
  const D = window.LAM_DEMO;
  const STAGES = ["檢查狀態", "關閉 Riot Client", "還原登入狀態", "啟動 Riot Client", "確認身分", "開啟 LoL"];
  const TIER_COLOR = {
    IRON: "var(--tier-IRON)", BRONZE: "var(--tier-BRONZE)", SILVER: "var(--tier-SILVER)", GOLD: "var(--tier-GOLD)",
    PLATINUM: "var(--tier-PLATINUM)", EMERALD: "var(--tier-EMERALD)", DIAMOND: "var(--tier-DIAMOND)", MASTER: "var(--tier-MASTER)",
  };

  const S = {
    variant: location.hash.replace("#", "") || "split",
    theme: localStorage.getItem("proto-theme") || "light",
    phone: false,
    view: "active",
    group: null,
    query: "",
    selected: D.currentId,
    currentId: D.currentId,
    job: null,
    dialog: null,
    phoneDetail: null,
    toast: "",
  };

  const $ = (sel, el = document) => el.querySelector(sel);
  const groupName = (id) => D.groups.find((g) => g.id === id)?.name ?? "";
  const acc = (id) => D.accounts.find((a) => a.id === id);
  const visible = () => D.accounts.filter((a) => {
    if (S.view === "archived" ? a.lifecycle !== "Archived" : a.lifecycle === "Archived") return false;
    if (S.group && a.group_id !== S.group) return false;
    const q = S.query.trim().toLowerCase();
    if (!q) return true;
    return [a.nickname, a.riot_id, a.login_name, a.notes, ...Object.values(a.custom)].some((v) => (v || "").toLowerCase().includes(q));
  });

  function applyTheme() {
    document.documentElement.dataset.theme = S.theme;
    localStorage.setItem("proto-theme", S.theme);
    $("#theme-toggle").textContent = S.theme === "dark" ? "淺色" : "深色";
  }

  function crest(rank) {
    const tier = rank?.tier ? rank.tier.toLowerCase() : "unranked";
    return `<img class="crest-img" src="/crests/${tier}.svg" alt="" width="22" height="16">`;
  }

  function flags(a) {
    const bits = [];
    if (a.id === S.currentId) bits.push(`<span class="chip cur">目前登入</span>`);
    if (a.group_id !== 1) bits.push(`<span class="chip">${groupName(a.group_id)}</span>`);
    for (const f of a.flags.filter((x) => x !== "目前登入")) bits.push(`<span class="chip ${/停權|限制|失敗|鎖定/.test(f) ? "bad" : "warn"}">${f}</span>`);
    if (a.decay) bits.push(`<span class="chip warn">${a.decay}</span>`);
    return bits.join("");
  }

  function primaryLabel(a) {
    if (a.lock_reason) return "已鎖定";
    if (S.job && S.job.id === a.id) return "進行中…";
    if (a.id === S.currentId) return "使用中";
    if (!a.session) return "設定快速登入";
    if (a.session === "Expired") return "重新登入";
    return "切換";
  }

  function canSwitch(a) {
    return !a.lock_reason && a.lifecycle !== "Archived" && a.id !== S.currentId && !S.job;
  }

  function startSwitch(id) {
    const a = acc(id);
    if (!a || !canSwitch(a)) return;
    S.job = { id, name: a.nickname, step: 0 };
    render();
    const tick = () => {
      if (!S.job) return;
      S.job.step += 1;
      if (S.job.step >= STAGES.length) {
        S.currentId = id;
        S.selected = id;
        S.job = null;
        S.toast = `已切換到「${a.nickname}」`;
        render();
        setTimeout(() => { S.toast = ""; render(); }, 2200);
        return;
      }
      render();
      setTimeout(tick, 650);
    };
    setTimeout(tick, 650);
  }

  function header() {
    const cur = acc(S.currentId);
    return `
      <header class="top">
        <h1 class="brand">LoL 帳號管理</h1>
        <span class="muted">${S.variant === "table" ? "密表" : S.variant === "cards" ? "牌位牆" : S.variant === "split" ? "工作台" : "現行版"} · 合成資料</span>
        <span class="spacer"></span>
        <button class="btn primary" type="button">新增帳號</button>
        <button class="btn" type="button">匯入</button>
        <button class="btn" type="button">設定與備份</button>
        <button class="btn" type="button">已解鎖</button>
      </header>
      <div class="nowbar">
        <span>現在登入</span>
        <strong>${cur.nickname}</strong>
        <span class="muted">${cur.riot_id} · ${cur.region}</span>
        ${crest(cur.solo)} <span>${cur.solo.text}</span>
        <span class="spacer"></span>
        <button class="btn" type="button" data-open="settings">遊戲設定差 6 項</button>
        <button class="btn" type="button">更新牌位</button>
      </div>`;
  }

  function filters() {
    const active = D.accounts.filter((a) => a.lifecycle !== "Archived").length;
    const archived = D.accounts.filter((a) => a.lifecycle === "Archived").length;
    return `
      <div class="toolbar">
        <div class="seg">
          <button type="button" data-view="active" aria-pressed="${S.view === "active"}">使用中 ${active}</button>
          <button type="button" data-view="archived" aria-pressed="${S.view === "archived"}">封存 ${archived}</button>
        </div>
        <input type="search" id="q" placeholder="搜尋暱稱、Riot ID、備註、欄位" value="${S.query.replaceAll('"', "&quot;")}">
      </div>
      <div class="groups">
        <button type="button" data-group="" aria-pressed="${S.group == null}">全部</button>
        ${D.groups.map((g) => `<button type="button" data-group="${g.id}" aria-pressed="${S.group === g.id}">${g.name}</button>`).join("")}
      </div>`;
  }

  function jobDock() {
    if (!S.job) return S.toast ? `<div class="banner info"><span class="grow">${S.toast}</span></div>` : "";
    return `<div class="jobdock">
      <strong>正在切換到「${S.job.name}」</strong>
      <div class="muted">${STAGES[S.job.step]}</div>
      <div class="steps">${STAGES.map((s, i) => `<span class="${i < S.job.step ? "done" : i === S.job.step ? "on" : ""}">${s}</span>`).join("")}</div>
      <div style="margin-top:8px"><button class="btn" type="button" data-cancel>取消</button></div>
    </div>`;
  }

  function tableView() {
    const rows = visible().map((a) => `
      <tr class="${a.id === S.currentId ? "current" : ""}" data-select="${a.id}">
        <td><span class="name">${a.pinned ? "★ " : ""}${a.nickname}</span><span class="sub">${a.riot_id} · ${a.region}</span></td>
        <td>${crest(a.solo)} ${a.solo.text}<span class="sub">${a.solo.w != null ? `${a.solo.w}勝 ${a.solo.l}負` : a.read}</span></td>
        <td>${a.flex.text}</td>
        <td>${a.level ?? "—"}</td>
        <td>${flags(a) || "—"}</td>
        <td class="muted">${a.read}</td>
        <td class="act"><button class="btn ${canSwitch(a) ? "primary" : ""}" type="button" data-switch="${a.id}" ${canSwitch(a) ? "" : "disabled"}>${primaryLabel(a)}</button></td>
      </tr>`).join("");
    return `${header()}${filters()}
      <div class="table-wrap"><table class="scan">
        <thead><tr><th>帳號</th><th>單雙</th><th>彈性</th><th>等級</th><th>狀態</th><th>讀取</th><th></th></tr></thead>
        <tbody>${rows || `<tr><td colspan="7" class="muted">沒有符合的帳號</td></tr>`}</tbody>
      </table></div>${jobDock()}`;
  }

  function detail(a) {
    if (!a) return `<div class="split-detail muted">選一個帳號</div>`;
    return `<div class="split-detail">
      <div class="detail-head">
        <div>
          <h2>${a.pinned ? "★ " : ""}${a.nickname}</h2>
          <div class="muted">${a.riot_id} · ${a.region} · ${a.login_name}</div>
          <div style="margin-top:6px">${flags(a)}</div>
        </div>
        <span class="spacer"></span>
        <button class="btn primary" type="button" data-switch="${a.id}" ${canSwitch(a) ? "" : "disabled"}>${primaryLabel(a)}</button>
        <button class="btn" type="button">複製帳號</button>
        ${a.has_password ? `<button class="btn" type="button">複製密碼</button>` : ""}
      </div>
      <div class="kpis">
        <div class="kpi"><div class="l">單雙</div><div class="v">${crest(a.solo)} ${a.solo.text}</div></div>
        <div class="kpi"><div class="l">彈性</div><div class="v">${a.flex.text}</div></div>
        <div class="kpi"><div class="l">等級 / 藍粉</div><div class="v">${a.level ?? "—"} / ${a.be ?? "—"}</div></div>
        <div class="kpi"><div class="l">讀取</div><div class="v">${a.read}</div></div>
      </div>
      <div class="block"><h3>目標與備註</h3><p>${a.goal || "尚未設定目標"}</p><p>${a.notes || "沒有備註"}</p></div>
      <div class="block"><h3>自訂欄位</h3>${Object.keys(a.custom).length ? Object.entries(a.custom).map(([k, v]) => `<div><span class="muted">${k}</span> ${v}</div>`).join("") : "<p class='muted'>還沒填</p>"}</div>
      <div class="block"><h3>我的遊戲設定</h3>
        <p class="muted">比較、套用、還原都從這裡做，不必先翻「更多」。</p>
        <button class="btn" type="button" data-open="settings">看差異</button>
        <button class="btn primary" type="button" data-open="apply">套用到這個帳號</button>
        <button class="btn" type="button" data-open="restore">還原上次套用前</button>
      </div>
      <div class="block danger-zone"><h3>危險操作</h3>
        <p class="muted">封存會從主清單拿掉；永久刪除只開放給已封存的帳號，並要再確認一次。</p>
        ${a.lifecycle === "Archived"
          ? `<button class="btn" type="button">復原為使用中</button> <button class="btn danger" type="button" data-open="delete">永久刪除…</button>`
          : `<button class="btn" type="button" data-open="archive">封存…</button>`}
      </div>
    </div>`;
  }

  function splitView() {
    const list = visible().map((a) => `
      <div class="split-item" data-select="${a.id}" aria-current="${S.selected === a.id}">
        <div>
          <strong>${a.pinned ? "★ " : ""}${a.nickname}</strong> ${flags(a)}
          <div class="meta">${crest(a.solo)} ${a.solo.text} · ${a.region} · ${a.read}</div>
        </div>
        <button class="btn ${canSwitch(a) ? "primary" : ""}" type="button" data-switch="${a.id}" ${canSwitch(a) ? "" : "disabled"}>${primaryLabel(a)}</button>
      </div>`).join("");
    return `${header()}${filters()}<div class="split"><div class="split-list">${list || `<p class="note muted">沒有符合的帳號</p>`}</div>${detail(acc(S.selected) || visible()[0])}</div>${jobDock()}`;
  }

  function cardsView() {
    const tiles = visible().map((a) => `
      <article class="tile ${a.id === S.currentId ? "current" : ""}" style="--tier:${a.solo.tier ? TIER_COLOR[a.solo.tier] : "var(--line)"}" data-select="${a.id}">
        <div class="band"></div>
        <div class="body">
          <h3>${a.pinned ? "★ " : ""}${a.nickname}</h3>
          <div class="muted">${a.riot_id} · ${a.region}</div>
          <div class="rankline">${crest(a.solo)} ${a.solo.text}</div>
          <div class="muted">彈性 ${a.flex.text} · ${a.read}</div>
          <div>${flags(a)}</div>
          <div class="muted">${a.notes || a.custom["用途"] || ""}</div>
        </div>
        <div class="foot">
          <button class="btn ${canSwitch(a) ? "primary" : ""}" type="button" data-switch="${a.id}" ${canSwitch(a) ? "" : "disabled"}>${primaryLabel(a)}</button>
          <button class="btn" type="button" data-open="settings">設定</button>
        </div>
      </article>`).join("");
    return `${header()}${filters()}<div class="wall">${tiles || `<p class="muted">沒有符合的帳號</p>`}</div>${jobDock()}`;
  }

  function phoneView() {
    if (S.phoneDetail) {
      const a = acc(S.phoneDetail);
      return `<div class="phone-detail">
        <button class="btn back" type="button" data-phone-back>返回清單</button>
        <h2>${a.nickname}</h2>
        <p class="muted">${a.riot_id} · ${a.region}</p>
        <p>${crest(a.solo)} 單雙 ${a.solo.text}</p>
        <p>彈性 ${a.flex.text}</p>
        <p>Lv ${a.level ?? "?"} · 英雄 ${a.champs ?? "?"} · 造型 ${a.skins ?? "?"} · 藍粉 ${a.be ?? "?"}</p>
        <p>${a.notes || "沒有備註"}</p>
        ${Object.entries(a.custom).map(([k, v]) => `<p><span class="muted">${k}</span> ${v}</p>`).join("")}
        <p>${flags(a)}</p>
        <button class="btn primary" type="button">顯示帳密</button>
      </div>`;
    }
    const cards = visible().map((a) => `
      <button class="phone-card" type="button" data-phone-open="${a.id}" style="--tier:${a.solo.tier ? TIER_COLOR[a.solo.tier] : "var(--line)"}">
        <div class="phone-row">
          <div>
            <h3>${a.pinned ? "★ " : ""}${a.nickname}</h3>
            <div class="muted">${a.riot_id} · ${a.region}</div>
          </div>
          <div class="phone-rank">${crest(a.solo)} ${a.solo.text}</div>
        </div>
        <div class="muted">彈性 ${a.flex.text} · ${a.read}</div>
        <div>${flags(a)}</div>
      </button>`).join("");
    return `<div class="phone-page">
      <header class="top"><h1 class="brand">帳號</h1><span class="spacer"></span><span class="muted">${visible().length} 筆</span></header>
      <div class="seg"><button type="button" data-view="active" aria-pressed="${S.view === "active"}">使用中</button><button type="button" data-view="archived" aria-pressed="${S.view === "archived"}">封存</button></div>
      <input type="search" id="q" placeholder="搜尋帳號" value="${S.query.replaceAll('"', "&quot;")}">
      ${cards || `<p class="muted">沒有符合的帳號</p>`}
    </div>`;
  }

  function currentView() {
    const src = (S.phone || matchMedia("(max-width: 430px)").matches) ? "/m/" : "/";
    if (location.protocol === "file:") {
      return `<p class="note">現行版要從原型伺服器開啟，才能載入真正的管理頁。請執行 <code>python3 prototypes/ui-redesign/mock/server.py</code> 後打開 <code>http://127.0.0.1:41739/prototypes/ui-redesign/</code>。</p>`;
    }
    return `<iframe class="current-frame" title="現行版" src="${src}"></iframe>`;
  }

  function dialogHtml() {
    if (!S.dialog) return "";
    const wrap = (inner) => `<div class="dlg-backdrop" data-close></div>${inner}`;
    if (S.dialog === "settings" || S.dialog === "apply") {
      const rows = D.settingsDiffs.map((d) => `<tr><td>${d.group}</td><td>${d.name}<div class="muted">${d.key}</div></td><td>${d.now}</td><td>${d.saved}</td></tr>`).join("");
      return wrap(`<dialog class="proto" open>
        <h2>遊戲設定差異</h2>
        <p class="muted">「現在」是目前登入帳號的值；「存的」是霧港主號存下來的我的遊戲設定，含隊伍語音。</p>
        <table class="diff"><thead><tr><th>分類</th><th>設定</th><th>現在</th><th>存的</th></tr></thead><tbody>${rows}</tbody></table>
        <div class="dlg-actions">
          <button class="btn" type="button" data-close>關閉</button>
          <button class="btn" type="button" data-open="restore">還原上次套用前</button>
          <button class="btn primary" type="button" data-apply>套用這 6 項</button>
        </div>
      </dialog>`);
    }
    if (S.dialog === "restore") {
      return wrap(`<dialog class="proto" open>
        <h2>還原上次套用前的設定</h2>
        <p>要把「${acc(S.currentId).nickname}」的遊戲設定、快捷鍵與隊伍語音，還原成上次套用前備份的那份嗎？這會蓋掉現在的設定。</p>
        <div class="dlg-actions"><button class="btn" type="button" data-close>取消</button><button class="btn danger" type="button" data-restore>確認還原</button></div>
      </dialog>`);
    }
    if (S.dialog === "archive") {
      const a = acc(S.selected);
      return wrap(`<dialog class="proto" open>
        <h2>封存「${a.nickname}」</h2>
        <p>封存後會從使用中清單隱藏，密碼與快速登入仍保留，之後可以復原。</p>
        <div class="dlg-actions"><button class="btn" type="button" data-close>取消</button><button class="btn" type="button" data-archive>封存</button></div>
      </dialog>`);
    }
    if (S.dialog === "delete") {
      const a = acc(S.selected);
      return wrap(`<dialog class="proto" open>
        <h2>永久刪除「${a.nickname}」</h2>
        <p>紀錄會刪除，備份裡它的密碼與登入狀態也會一起解不開。無法復原。</p>
        <div class="dlg-actions"><button class="btn" type="button" data-close>取消</button><button class="btn danger" type="button" data-delete>永久刪除</button></div>
      </dialog>`);
    }
    return "";
  }

  function render() {
    applyTheme();
    document.body.classList.toggle("phone-frame", S.phone);
    const phoneLayout = S.phone || matchMedia("(max-width: 430px)").matches;
    let html = "";
    if (S.variant === "current") html = currentView();
    else if (phoneLayout) html = phoneView();
    else if (S.variant === "table") html = tableView();
    else if (S.variant === "cards") html = cardsView();
    else html = splitView();
    $("#app").innerHTML = html + dialogHtml();
    for (const b of document.querySelectorAll("#switcher [data-variant]")) {
      b.setAttribute("aria-pressed", String(b.dataset.variant === S.variant));
    }
    $("#phone-toggle").setAttribute("aria-pressed", String(S.phone));
    bind();
  }

  function bind() {
    $("#q")?.addEventListener("input", (e) => { S.query = e.target.value; render(); $("#q")?.focus(); const q = $("#q"); if (q) q.setSelectionRange(S.query.length, S.query.length); });
    document.querySelectorAll("[data-view]").forEach((b) => b.addEventListener("click", () => { S.view = b.dataset.view; render(); }));
    document.querySelectorAll("[data-group]").forEach((b) => b.addEventListener("click", () => { S.group = b.dataset.group ? Number(b.dataset.group) : null; render(); }));
    document.querySelectorAll("[data-select]").forEach((b) => b.addEventListener("click", (e) => {
      if (e.target.closest("[data-switch], [data-open]")) return;
      S.selected = b.dataset.select;
      render();
    }));
    document.querySelectorAll("[data-switch]").forEach((b) => b.addEventListener("click", (e) => { e.stopPropagation(); startSwitch(b.dataset.switch); }));
    document.querySelectorAll("[data-open]").forEach((b) => b.addEventListener("click", () => { S.dialog = b.dataset.open; render(); }));
    document.querySelectorAll("[data-close]").forEach((b) => b.addEventListener("click", () => { S.dialog = null; render(); }));
    $("[data-cancel]")?.addEventListener("click", () => { S.job = null; render(); });
    $("[data-apply]")?.addEventListener("click", () => { S.dialog = null; S.toast = "已套用 6 項到目前帳號"; render(); });
    $("[data-restore]")?.addEventListener("click", () => { S.dialog = null; S.toast = "已還原上次套用前的設定"; render(); });
    $("[data-archive]")?.addEventListener("click", () => { acc(S.selected).lifecycle = "Archived"; S.dialog = null; render(); });
    $("[data-delete]")?.addEventListener("click", () => {
      const i = D.accounts.findIndex((a) => a.id === S.selected);
      if (i >= 0) D.accounts.splice(i, 1);
      S.selected = D.accounts[0]?.id;
      S.dialog = null;
      render();
    });
    document.querySelectorAll("[data-phone-open]").forEach((b) => b.addEventListener("click", () => { S.phoneDetail = b.dataset.phoneOpen; render(); }));
    $("[data-phone-back]")?.addEventListener("click", () => { S.phoneDetail = null; render(); });
  }

  document.querySelectorAll("#switcher [data-variant]").forEach((b) => b.addEventListener("click", () => {
    S.variant = b.dataset.variant;
    location.hash = S.variant;
    S.phoneDetail = null;
    render();
  }));
  $("#theme-toggle").addEventListener("click", () => { S.theme = S.theme === "dark" ? "light" : "dark"; render(); });
  $("#phone-toggle").addEventListener("click", () => { S.phone = !S.phone; S.phoneDetail = null; render(); });

  function readRoute() {
    const params = new URLSearchParams(location.search);
    const hash = location.hash.replace("#", "");
    if (["current", "table", "split", "cards"].includes(params.get("variant"))) S.variant = params.get("variant");
    else if (["current", "table", "split", "cards"].includes(hash)) S.variant = hash;
    if (params.get("theme") === "dark" || params.get("theme") === "light") S.theme = params.get("theme");
    S.phone = params.get("phone") === "1";
    S.dialog = params.get("dialog") === "settings" ? "settings" : S.dialog;
    if (params.get("switch") === "1") S.job = { id: "a02", name: "夜航練習", step: 2 };
  }
  window.addEventListener("hashchange", () => { readRoute(); render(); });
  readRoute();
  render();
})();
