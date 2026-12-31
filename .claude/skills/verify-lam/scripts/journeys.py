"""User journeys. Each starts on a freshly seeded demo: 主號 (signed in, linked), 副號 (linked, group 副號), 新號 (not linked).
`d` is verify.Driver. The matching prose is in ../features/<journey>.md."""
import hashlib
import pathlib


def browse(d):
    p = d.page
    d.until("three accounts listed", lambda: sorted(d.names()), sorted(["主號", "副號", "新號"]))
    for name in ("主號", "副號", "新號"):
        d.see(f"{name} row can be seen", d.row(name).locator(".nick"))
    main = d.row("主號")
    d.see("主號 is marked as signed in", main.get_by_text("目前登入", exact=True))
    d.until("nobody else is", lambda: p.locator("#list").get_by_text("目前登入", exact=True).count(), 1)
    d.see("主號 shows its solo rank", main.get_by_text("金 II · 47 LP"))
    d.see("client line names the signed-in account", p.locator("#client-line", has_text="目前登入：主號 · LoL：大廳"))
    d.shot("list")

    box = p.get_by_role("searchbox", name="搜尋")
    box.fill("練英雄")
    d.until("search matches a custom field value", d.names, ["副號"])
    d.see("the match can be seen", d.row("副號").locator(".nick"))
    d.shot("search")
    box.fill("fresh#")
    d.until("search matches a Riot ID, ignoring case", d.names, ["新號"])
    box.fill("範例資料")
    d.until("search matches notes", lambda: sorted(d.names()), sorted(["主號", "副號"]))
    box.fill("沒有這個帳號")
    d.see("no-match state offers 清除搜尋", d.button("清除搜尋"))
    d.shot("search-empty")
    d.button("清除搜尋").click()
    d.until("clearing brings everyone back", lambda: len(d.names()), 3)

    groups = p.get_by_role("group", name="群組")
    groups.get_by_role("button", name="副號").click()
    d.until("group filter keeps its members", d.names, ["副號"])
    groups.get_by_role("button", name="全部").click()

    d.row("副號").get_by_role("button", name="Lv 30").click()
    dlg = p.get_by_role("dialog")
    value = dlg.locator("dt", has_text="排位限制").locator("+ dd")
    d.see("status dialog has a ranked restriction line", value)
    d.until("its value is 有", lambda: value.inner_text()[:1], "有")
    d.shot("status")
    d.button("關閉", dlg).click()

    d.button("卡片").click()
    d.until("cards layout has every account", lambda: p.locator("#list .card").count(), 3)
    for name in ("主號", "副號", "新號"):
        d.see(f"{name} card can be seen", d.row(name).locator(".nick"))
    d.ready("card keeps the switch button", d.button("切換", d.row("副號")))
    d.shot("cards")
    d.button("清單").click()
    d.until("清單 brings the list back", lambda: p.locator("#list .card").count(), 0)
    for width in (1000, 700, 420):
        p.set_viewport_size({"width": width, "height": 900})
        d.ready(f"{width}px: 切換 is reachable", d.button("切換", d.row("副號")))
        d.no_sideways_scroll(f"{width}px")
    d.shot("narrow")


def accounts(d):
    p = d.page
    d.button("新增帳號").click()
    dlg = d.dialog("手動建立帳號紀錄")
    d.button("新增", dlg).click()
    d.see("empty form explains what is missing", dlg.get_by_role("alert").filter(has_text="至少填登入帳號"))
    dlg.get_by_label("登入帳號").fill("verify-login")
    dlg.locator("summary", has_text="其他資料").click()
    dlg.get_by_label("暱稱").fill("驗證號")
    d.shot("add-form")
    d.button("新增", dlg).click()
    d.toast("已新增「驗證號」")
    d.see("new account is in the list", d.row("驗證號").locator(".nick"))
    d.shot("added")

    row = d.row("主號")
    d.button("編輯備註", row).click()
    row.get_by_role("textbox", name="備註").fill("驗證備註一")
    p.keyboard.press("Control+Enter")
    d.toast("備註已儲存")
    d.button("編輯「縣市」", row).click()
    row.get_by_role("textbox", name="縣市").fill("高雄市")
    p.keyboard.press("Enter")
    d.toast("已儲存「縣市」")
    d.button("置頂", d.row("副號")).click()
    d.until("pinned account moves to the top", lambda: d.names()[0], "副號")

    d.reload()
    d.until("after reload: pin kept", lambda: d.names()[0], "副號")
    d.see("after reload: notes kept", d.row("主號").get_by_text("驗證備註一"))
    d.see("after reload: custom field kept", d.row("主號").get_by_text("高雄市"))
    d.shot("persisted")

    d.menu("驗證號", "封存")
    d.toast("「驗證號」已改為")
    d.until("archived account leaves the list", lambda: "驗證號" in d.names(), False)
    views = p.get_by_role("group", name="帳號分類")
    views.get_by_role("button", name="封存").click()
    d.until("it is in the archive view", d.names, ["驗證號"])
    d.shot("archived")
    d.menu("驗證號", "永久刪除…")
    dlg = d.dialog("永久刪除")
    d.shot("delete-confirm")
    d.confirm(dlg, "永久刪除")
    d.toast("已永久刪除")
    views.get_by_role("button", name="使用中").click()
    d.reload()
    d.until("after reload: the other accounts are untouched", lambda: sorted(d.names()), sorted(["主號", "副號", "新號"]))
    views.get_by_role("button", name="封存").click()
    d.see("after reload: the archive is empty too", p.locator("#empty-text"))
    d.until("deleted for good", d.names, [])


def credentials(d):
    lock = d.page.locator("#lock")
    row = d.row("主號")
    d.see("starts locked", lock.filter(has_text="已鎖定"))
    for name, field in (("複製帳號", "login_name"), ("複製密碼", "password")):
        b = d.button(name, row)
        with d.page.expect_response(lambda r: r.url.endswith("/copy") and r.status == 200) as copied:
            b.click()
        d.ok(f"{name} asks for {field}", copied.value.request.post_data_json == {"field": field}, str(copied.value.request.post_data))
        d.see(f"{name} turns into a check mark", b.locator(".ico-done"))
        d.shot(name)
        d.gone(f"{name} check mark goes away", b.locator(".ico-done"))
    d.see("copying the password unlocked the page", lock.filter(has_text="已解鎖"))
    d.not_in_page("the password itself is nowhere in the page", "demo-pw")
    lock.click()
    d.see("lock button says locked", lock.filter(has_text="已鎖定"))
    d.reload()
    d.see("after reload: the helper is locked again", lock.filter(has_text="已鎖定"))
    d.shot("locked-again")


def switch(d):
    p = d.page
    d.button("切換", d.row("副號")).click()
    d.toast("完成：已登入「副號」")
    d.see("副號 is now the signed-in row", d.row("副號").get_by_text("目前登入", exact=True))
    d.gone("主號 is no longer marked", d.row("主號").get_by_text("目前登入", exact=True))
    d.see("client line follows", p.locator("#client-line", has_text="目前登入：副號"))
    d.ready("主號 can be switched back to", d.button("切換", d.row("主號")))
    d.shot("switched")

    d.league("ChampSelect")
    d.until("champ select disables 切換", lambda: d.button("切換", d.row("主號")).get_attribute("aria-disabled"), "true")
    d.see("the reason is on the page", p.locator("#client-line", has_text="現在不能切換帳號"))
    posts = []
    p.on("request", lambda r: posts.append(r.url) if r.method == "POST" and r.url.endswith("/api/switch") else None)
    d.button("切換", d.row("主號")).click(force=True)
    p.wait_for_timeout(500)
    d.ok("clicking it anyway does not start a switch", not posts, str(posts))
    d.shot("champ-select")
    d.league("Lobby")
    d.until("lobby enables it again", lambda: d.button("切換", d.row("主號")).get_attribute("aria-disabled"), None)

    d.menu("主號", "鎖定帳號…")
    dlg = d.dialog("鎖定帳號")
    dlg.get_by_label("鎖定原因標籤").fill("驗證先別開")
    d.button("儲存鎖定", dlg).click()
    d.toast("已鎖定帳號")
    d.reload()
    d.see("reason chip is on the row", d.row("主號").get_by_text("驗證先別開"))
    blocked = d.button("帳號已鎖定", d.row("主號"))
    d.see("main button says it is locked", blocked)
    d.until("and it is blocked", lambda: blocked.get_attribute("aria-disabled"), "true")
    d.shot("account-locked")
    d.menu("主號", "解除帳號鎖定…")
    d.confirm(d.dialog("解除帳號鎖定"), "解除鎖定")
    d.ready("unlocked account can be switched to at once", d.button("切換", d.row("主號")))
    d.reload()
    d.ready("after reload: unlocked account can be switched to again", d.button("切換", d.row("主號")))


def settings(d):
    p = d.page
    file = pathlib.Path(d.inst["data"]) / "PersistedSettings.json"
    digest = lambda: hashlib.sha256(file.read_bytes()).hexdigest()
    d.button("切換", d.row("副號")).click()
    dock = p.locator("#banners")
    d.see("after switching, the reminder counts the differences", dock.get_by_text("的遊戲設定跟你存的不一樣（13 項）"))
    d.shot("reminder")
    d.button("看差異", dock).click()
    dlg = d.dialog("遊戲設定的差異：副號")
    rows = dlg.locator("tbody tr")
    d.until("the tables have all 13", rows.count, 13)
    for i in range(13):
        for part, cell in (("name", "th"), ("current value", "td:nth-of-type(1)"), ("saved value", "td:nth-of-type(2)")):
            d.see(f"difference {i + 1}: {part} can be read", rows.nth(i).locator(cell))
    volume = rows.filter(has_text="MasterVolume").locator("td")
    d.until("now and saved are in the right columns", volume.all_inner_texts, ["25%", "80%"])
    rows.first.scroll_into_view_if_needed()
    d.shot("differences")
    d.button("關閉", dlg).click()

    before = digest()
    d.button("套用", dock).click()
    d.button("套用", d.dialog("套用我的遊戲設定")).click()
    d.toast("到「副號」")
    d.gone("reminder goes away", dock.get_by_text("的遊戲設定跟你存的不一樣"))
    d.ok("the settings file changed on disk", digest() != before)
    d.menu("副號", "跟我的遊戲設定比較…")
    dlg = d.dialog("遊戲設定的差異：副號")
    d.see("comparing again finds no difference", dlg.get_by_text("完全一樣"))
    d.button("關閉", dlg).click()
    d.shot("applied")
    d.menu("副號", "還原上次套用前的設定…")
    d.button("還原", d.dialog("還原上次套用前的設定")).click()
    d.toast("還原成上次套用前的設定")
    d.until("the settings file is back to what it was", digest, before)
    d.shot("undone")


def backup(d):
    p = d.page
    d.button("匯入").click()
    dlg = d.dialog("匯入帳號")
    dlg.locator("textarea").fill("匯入號,import-login,fake-pw,Import#TW2,TW2,匯入備註\n主號,x,y,Main#TW2,TW2,")
    d.button("預覽", dlg).click()
    d.see("preview counts new and duplicate lines", dlg.get_by_text("將新增 1 筆；略過重複 1 筆"))
    shown = dlg.locator("table.preview")
    values = shown.locator("input").evaluate_all("els => els.map(e => e.value)")
    d.ok("preview does not show the password", "fake-pw" not in dlg.inner_text() + shown.inner_html() + " ".join(values))
    d.shot("import-preview")
    d.button("匯入", dlg).click()
    d.toast("已匯入 1 筆")
    d.see("imported account is in the list", d.row("匯入號").locator(".nick"))

    d.button("設定與備份").click()
    dlg = d.dialog("設定與備份")
    d.see("a daily backup is listed", dlg.get_by_text("每日備份").first)
    d.see("importing left a snapshot", dlg.get_by_text("匯入前快照").first)
    d.shot("backups")
    dlg.get_by_role("listitem").filter(has_text="匯入前快照").get_by_role("button", name="還原…").click()
    dlg = d.dialog("還原備份")
    d.see("preview names the account that will go", dlg.locator("summary", has_text="會消失 · 匯入號"))
    d.shot("restore-preview")
    d.confirm(dlg, "還原")
    d.toast("已還原")
    d.reload()
    d.until("after reload: back to the three from before the import", lambda: sorted(d.names()), sorted(["主號", "副號", "新號"]))
    d.shot("restored")


JOURNEYS = {f.__name__: f for f in (browse, accounts, credentials, switch, settings, backup)}
