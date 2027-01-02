#!/usr/bin/env python
"""Drive the lam management page in a real browser against the fake-Riot demo.

  python verify.py run [journey ...]        fresh demo per journey -> doctor -> drive -> evidence -> teardown
  python verify.py run --script my.py       same lifecycle for your own `def journey(d): ...`
  python verify.py list                     journey names
  python verify.py up | doctor | down       one demo left running for manual driving

Exit code 0 = every journey passed. See ../SKILL.md.
"""
import argparse, concurrent.futures, contextlib, http.client, importlib.util, json, os, pathlib, re, shutil
import socket, subprocess, sys, tempfile, time, traceback, urllib.request

HERE = pathlib.Path(__file__).resolve().parent
SKILL = HERE.parent
REPO = SKILL.parents[2]
LAM = REPO / "lam"
EXE = LAM / "target" / "debug" / "examples" / "demo.exe"
EVIDENCE = SKILL / "evidence"
SCRATCH = pathlib.Path(tempfile.gettempdir()) / "lam-verify"
CURRENT = SCRATCH / "current.json"
# The installed helper owns 41739 and, from startup, 41740 (its phone proxy, port + 1). Never touch either.
RESERVED = {41739, 41740}
WAIT = 8_000
KEEP_RUNS = 10
# What `phone-access.ps1 -Enable` would write. Reserved names: nothing real answers to them.
PHONE = {"host": "pc.example.ts.net", "port": 8443, "owner_login": "owner@example.com"}
PHONE_ORIGIN = f"https://{PHONE['host']}:{PHONE['port']}"


class Failed(Exception):
    pass


# ---- demo lifecycle ----

def build():
    env = {k: v for k, v in os.environ.items() if k != "CARGO_TARGET_DIR"}
    r = subprocess.run(["cargo", "build", "--locked", "--quiet", "--example", "demo"], cwd=LAM, env=env)
    if r.returncode:
        raise SystemExit("demo did not build; nothing was verified")


def free_port():
    while True:
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        if port not in RESERVED:
            return port


def launch(name):
    """Start a demo on an empty data dir and a free port. Ready = it printed its one-time URL and answers /healthz."""
    SCRATCH.mkdir(exist_ok=True)
    data = pathlib.Path(tempfile.mkdtemp(prefix=f"{name}-", dir=SCRATCH))
    port = free_port()
    # LAM_WEB_DIR would serve files from disk; unset it so the embedded assets (what ships) are tested.
    env = {k: v for k, v in os.environ.items() if k != "LAM_WEB_DIR"}
    log = open(data / "demo.log", "wb")
    proc = subprocess.Popen([str(EXE), str(data), str(port)], stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                            env=env, creationflags=subprocess.CREATE_NEW_PROCESS_GROUP | subprocess.CREATE_NO_WINDOW)
    log.close()
    inst = {"pid": proc.pid, "port": port, "data": str(data), "origin": f"http://127.0.0.1:{port}"}
    deadline = time.time() + 20
    while time.time() < deadline:
        text = (data / "demo.log").read_text("utf-8", "replace")
        if proc.poll() is not None:
            break
        m = re.search(r"http://\S+/bootstrap\?code=\S+", text)
        if m:
            with contextlib.suppress(OSError):
                get(inst, "/healthz")
                return {**inst, "url": m.group(0)}
        time.sleep(0.05)
    stop(inst)
    raise Failed(f"demo not ready: {text[-800:]}")


def get(inst, path):
    with urllib.request.urlopen(inst["origin"] + path, timeout=5) as r:
        return r.read().decode("utf-8")


def port_owner(port):
    out = subprocess.run(["netstat", "-ano", "-p", "TCP"], capture_output=True, text=True, errors="replace").stdout
    for line in out.splitlines():
        p = line.split()
        if len(p) == 5 and p[1] == f"127.0.0.1:{port}" and p[2] == "0.0.0.0:0":
            return int(p[4])
    return None


def doctor(inst):
    """Read-only: is this the demo we started, and does it serve the web files now on disk?"""
    if inst["port"] in RESERVED:
        raise Failed("port belongs to the installed helper; refusing to drive it")
    owner = port_owner(inst["port"])
    if owner != inst["pid"]:
        raise Failed(f"port {inst['port']} is owned by pid {owner}, expected our demo {inst['pid']}")
    health = json.loads(get(inst, "/healthz"))
    if health.get("app") != "lol-account-manager":
        raise Failed(f"unexpected /healthz: {health}")
    same_as_disk({"/": "index.html", "/app.js": "app.js", "/shared.js": "shared.js", "/style.css": "style.css", "/tokens.css": "tokens.css"},
                 lambda route: get(inst, route), health["build"])
    return health["build"]


def same_as_disk(files, fetch, build_id=""):
    norm = lambda s: s.replace("\r\n", "\n")
    for route, file in files.items():
        disk = norm((LAM / "web" / file).read_text("utf-8")).replace('"__LAM_BUILD__"', json.dumps(build_id), 1)
        if norm(fetch(route)) != disk:
            raise Failed(f"{route} is not lam/web/{file} on disk: stale demo.exe, rebuild (run without --no-build)")


def as_tailscale(inst, method, path, headers, body=None):
    """Hand the phone's request to the demo the way Tailscale Serve plus the helper's own proxy would."""
    secret = (pathlib.Path(inst["data"]) / "demo-serve-secret.txt").read_text("utf-8")
    con = http.client.HTTPConnection("127.0.0.1", inst["port"], timeout=5)
    try:
        con.request(method, path, body, {**headers, "host": f"{PHONE['host']}:{PHONE['port']}",
            "tailscale-user-login": PHONE["owner_login"], "x-forwarded-proto": "https", "x-lam-serve": secret})
        r = con.getresponse()
        return r.status, dict(r.getheaders()), r.read()
    finally:
        con.close()


def stop(inst):
    """Kill exactly the pid we started (checked to be demo.exe), then drop its data dir."""
    out = subprocess.run(["tasklist", "/FI", f"PID eq {inst['pid']}", "/FO", "CSV", "/NH"], capture_output=True, text=True, errors="replace").stdout
    if '"demo.exe"' in out:
        subprocess.run(["taskkill", "/F", "/PID", str(inst["pid"])], capture_output=True)
    data = pathlib.Path(inst["data"])
    if data.parent == SCRATCH:
        for _ in range(20):
            shutil.rmtree(data, ignore_errors=True)
            if not data.exists():
                return
            time.sleep(0.1)
        raise Failed(f"could not remove {data}")


# ---- driver handed to journeys ----

# Playwright's "visible" ignores opacity and overlap; a person does not.
SEEN = """el => {
  for (let n = el; n instanceof Element; n = n.parentElement) if (+getComputedStyle(n).opacity < 0.2) return 'transparent';
  const r = el.getClientRects()[0];
  if (!r || r.width < 2 || r.height < 2) return 'no size';
  if (el.matches('svg') && !el.getBBox().width && !el.getBBox().height) return 'blank icon';
  const drawn = 'svg, img, input, textarea, select';
  if (!el.matches(drawn) && !el.querySelector(drawn) && !el.innerText.trim()) return 'blank';
  const x = r.left + r.width / 2, y = r.top + r.height / 2;
  if (x < 0 || y < 0 || x > innerWidth || y > innerHeight) return 'outside the window';
  if (getComputedStyle(el).pointerEvents === 'none') return '';
  const hit = document.elementFromPoint(x, y);
  return hit && el.contains(hit) ? '' : 'covered by ' + (hit ? hit.outerHTML.slice(0, 120) : 'nothing');
}"""


class Driver:
    EXPECTED = ("status of 423",)  # the normal "locked, ask Windows Hello" answer; the page unlocks and retries

    def __init__(self, page, inst, out, first=None):
        self.page, self.inst, self.out = page, inst, out
        # A phone opened by the journey reports into the same list as the desktop page.
        self.lines, self.problems, self.screens = (first.lines, first.problems, first.screens) if first else ([], [], [])
        self.screens.append(self)
        page.on("pageerror", lambda e: self.problems.append(f"page error: {e}"))
        page.on("console", self._console)

    @contextlib.contextmanager
    def refused(self, status):
        """The helper must turn the action down with this status, and the console error that causes is not a problem."""
        text = f"status of {status}"
        self.EXPECTED = (*type(self).EXPECTED, text)
        try:
            with self.page.expect_console_message(lambda m: text in m.text):
                yield
        finally:
            self.EXPECTED = type(self).EXPECTED

    def _console(self, m):
        if m.type == "error" and not any(x in m.text for x in self.EXPECTED):
            self.problems.append(f"console: {m.text}")

    def ok(self, what, passed, detail=""):
        self.lines.append(f"- [{'x' if passed else ' '}] {what}{f' — {detail}' if detail and not passed else ''}")
        if not passed:
            raise Failed(f"{what}: {detail}")

    def see(self, what, loc):
        """A person can see it: rendered, not blank, on screen, not transparent, not covered."""
        why, end = "not found", time.time() + WAIT / 1000
        while time.time() < end:
            try:
                loc.first.scroll_into_view_if_needed(timeout=1000)
                why = loc.first.evaluate(SEEN, timeout=1000)
                if not why:
                    break
            except Exception as e:
                why = str(e).splitlines()[0]
            self.page.wait_for_timeout(50)
        self.ok(what, not why, why)

    def ready(self, what, loc):
        """Seen and usable. The page blocks buttons with aria-disabled, which `see` alone would accept."""
        self.see(what, loc)
        self.until(f"{what} (enabled)", lambda: loc.first.is_enabled() and loc.first.get_attribute("aria-disabled") != "true", True)

    def not_in_page(self, what, secret):
        """Neither in the markup nor typed into a field."""
        values = self.page.locator("input, textarea").evaluate_all("els => els.map(e => e.value)")
        self.ok(what, secret not in self.page.content() and not any(secret in v for v in values), "found it")

    def gone(self, what, loc):
        with contextlib.suppress(Exception):
            loc.first.wait_for(state="hidden", timeout=WAIT)
        self.ok(what, not loc.first.is_visible(), "still visible")

    def until(self, what, fn, want):
        got, end = None, time.time() + WAIT / 1000
        while time.time() < end:
            got = fn()
            if got == want:
                break
            self.page.wait_for_timeout(50)
        self.ok(what, got == want, f"want {want!r}, got {got!r}")

    def shot(self, name):
        file = f"{sum('![' in x for x in self.lines) + 1:02d}-{name}.png"
        self.page.screenshot(path=str(self.out / file), animations="disabled")
        self.lines.append(f"  - ![{name}]({file})")

    # page vocabulary
    def button(self, name, scope=None):
        return (scope or self.page).get_by_role("button", name=name, exact=True)

    def row(self, nickname):
        return self.page.locator("#list > li").filter(has=self.page.locator(".nick", has_text=re.compile(f"^{re.escape(nickname)}$")))

    def names(self):
        """Nicknames a person can see: hidden or fully transparent rows do not count."""
        return self.page.locator("#list > li .nick").evaluate_all(
            "els => els.filter(e => e.checkVisibility({opacityProperty: true, visibilityProperty: true})).map(e => e.innerText)")

    def menu(self, nickname, item):
        self.button("更多", self.row(nickname)).click()
        self.page.get_by_role("menuitem", name=item, exact=True).click()

    def toast(self, text):
        what, toast = f"toast says {text!r}", self.page.locator("#toast", has_text=text)
        if not self.page.locator("dialog:modal").count():
            return self.see(what, toast)
        # An open dialog makes the toast inert, and hit testing skips inert elements. Compare pixels with and without it.
        with contextlib.suppress(Exception):
            toast.wait_for(timeout=WAIT)
        self.ok(what, toast.is_visible(), "not shown")
        area = toast.bounding_box()
        look = lambda: self.page.screenshot(clip=area, animations="disabled")
        shown = look()
        toast.evaluate("t => { t.style.visibility = 'hidden' }")
        without = look()
        toast.evaluate("t => { t.style.visibility = '' }")
        self.ok(what, shown != without and shown == look(), "covered by the dialog")

    def dialog(self, title):
        dlg = self.page.get_by_role("dialog", name=title, exact=True)
        self.see(f"dialog {title!r} opens", dlg.get_by_role("heading", name=title, exact=True))
        return dlg

    def confirm(self, dlg, label):
        """Red confirm buttons ignore pointer clicks for the first 500 ms (double-click guard in app.js)."""
        self.page.wait_for_timeout(600)
        self.button(label, dlg).click()
        self.gone(f"{label!r} closes the dialog", dlg)

    def reload(self):
        self.page.reload()
        self.page.locator("#list > li").first.wait_for()

    def league(self, state):
        """closed | Lobby | ChampSelect | game — demo.rs polls this file once a second."""
        (pathlib.Path(self.inst["data"]) / "demo-league.txt").write_text(state, "utf-8")

    def no_sideways_scroll(self, what):
        over = self.page.evaluate("document.documentElement.scrollWidth - document.documentElement.clientWidth")
        self.ok(f"{what}: page does not scroll sideways", over <= 0, f"{over}px too wide")

    def phone(self):
        """Turn phone access on and open the phone page in a phone-sized browser with an empty passkey store."""
        (pathlib.Path(self.inst["data"]) / "remote.json").write_text(json.dumps(PHONE), "utf-8")
        return Phone(self)


class Phone(Driver):
    """The phone page over HTTPS at its Tailscale name. Tailscale is `as_tailscale`; Face ID is Chrome's virtual authenticator."""
    EXPECTED = ("status of 401",)  # not signed in: the page shows the Face ID screen

    def __init__(self, desktop):
        inst = desktop.inst
        same_as_disk({"/m/": "m.html", "/m/m.js": "m.js", "/m/shared.js": "shared.js", "/m/m.css": "m.css", "/m/tokens.css": "tokens.css"},
                     lambda route: as_tailscale(inst, "GET", route, {})[2].decode("utf-8"))
        ctx = desktop.page.context.browser.new_context(viewport={"width": 390, "height": 844}, locale="zh-TW",
                                                       device_scale_factor=2, is_mobile=True, has_touch=True)
        ctx.grant_permissions(["clipboard-read", "clipboard-write"], origin=PHONE_ORIGIN)
        ctx.route(f"{PHONE_ORIGIN}/**", self._forward)
        page = ctx.new_page()
        page.set_default_timeout(WAIT)
        page.clock.install()  # so a journey can skip the 30 s a password stays up
        super().__init__(page, inst, desktop.out, desktop)
        self.cdp = ctx.new_cdp_session(page)
        self.cdp.send("WebAuthn.enable")
        self.authenticator = self.cdp.send("WebAuthn.addVirtualAuthenticator", {"options": {
            "protocol": "ctap2", "transport": "internal", "hasResidentKey": True, "hasUserVerification": True,
            "isUserVerified": True, "automaticPresenceSimulation": True}})["authenticatorId"]
        page.goto(f"{PHONE_ORIGIN}/m/")

    def _forward(self, route):
        req = route.request
        status, headers, body = as_tailscale(self.inst, req.method, req.url.removeprefix(PHONE_ORIGIN), req.all_headers(), req.post_data_buffer)
        route.fulfill(status=status, headers=headers, body=body)

    def face_id(self, works):
        """False: the next Face ID prompts fail, as when the user cancels."""
        self.cdp.send("WebAuthn.setUserVerified", {"authenticatorId": self.authenticator, "isUserVerified": works})

    def card(self, nickname):
        return self.page.locator("main > .card").filter(has=self.page.locator(".title", has_text=re.compile(f"{re.escape(nickname)}$")))

    def names(self):
        return self.page.locator("main > .card > .title").all_inner_texts()

    def reload(self):
        self.page.reload()
        self.page.locator("main > :not(p)").first.wait_for()


def drive(name, journey, out):
    from playwright.sync_api import sync_playwright
    out.mkdir(parents=True)
    t0, inst, d, error, build_id = time.time(), None, None, None, "?"
    try:
        inst = launch(name)
        build_id = doctor(inst)
        with sync_playwright() as pw:
            browser = open_browser(pw)
            ctx = browser.new_context(viewport={"width": 1280, "height": 900}, locale="zh-TW", device_scale_factor=2)
            page = ctx.new_page()
            page.set_default_timeout(WAIT)
            d = Driver(page, inst, out)
            try:
                page.goto(inst["url"])
                page.locator("#list > li").first.wait_for()
                journey(d)
                if not any(x.startswith("- [") for x in d.lines):
                    raise Failed("the journey checked nothing")
                if any(x.startswith("- [ ]") for x in d.lines):
                    raise Failed("the journey swallowed a failed check")
                broken = [src for s in d.screens for src in s.page.evaluate(
                    "[...document.images].filter(i => i.complete && !i.naturalWidth).map(i => i.src)")]
                d.ok("no broken images", not broken, str(broken))
                d.ok("no page or console errors", not d.problems, "; ".join(d.problems))
            except (Exception, SystemExit):
                for s in d.screens:
                    label = "FAILED-phone" if isinstance(s, Phone) else "FAILED"
                    with contextlib.suppress(Exception):
                        s.shot(label)
                        (out / f"{label}.aria.txt").write_text(s.page.locator("body").aria_snapshot(), "utf-8")
                raise
            finally:
                browser.close()
    except (Exception, SystemExit) as e:  # a script calling sys.exit(0) must not look like a pass
        # Playwright's own message (what it waited for, what was in the way) says more than the stack.
        error = str(e) if isinstance(e, Failed) or type(e).__module__.startswith("playwright") else traceback.format_exc()
        error = "\n".join(error.splitlines()[:14])
    finally:
        if inst:
            stop(inst)
    secs = time.time() - t0
    lines = d.lines if d else []
    (out / "report.md").write_text(
        f"# {name}: {'FAIL' if error else 'PASS'} ({secs:.1f}s, build {build_id})\n\n" + "\n".join(lines)
        + (f"\n\n```\n{error}\n```\n" + "\n".join(d.problems if d else []) if error else "") + "\n", "utf-8")
    return name, error, secs, len([x for x in lines if x.startswith("- [x]")])


def open_browser(pw):
    for channel in ("chrome", "msedge"):
        with contextlib.suppress(Exception):
            # Match-history links point at real sites: resolve nothing but loopback. (Not ctx.route: that kills the favicon.)
            return pw.chromium.launch(channel=channel, args=["--host-resolver-rules=MAP * ~NOTFOUND , EXCLUDE 127.0.0.1"])
    raise Failed("neither Chrome nor Edge could be started")


# ---- commands ----

def load(path):
    spec = importlib.util.spec_from_file_location(path.stem, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def prune(current):
    """Keep the newest KEEP_RUNS evidence folders; only names this script makes are considered."""
    runs = sorted(p for p in EVIDENCE.iterdir() if p.is_dir() and re.fullmatch(r"\d{8}-\d{6}(-\d+)?", p.name))
    for old in runs[:-KEEP_RUNS]:
        if old == current:  # the clock moved back
            continue
        shutil.rmtree(old, ignore_errors=True)


def cmd_run(a):
    known = load(HERE / "journeys.py").JOURNEYS
    if a.script and a.journeys:
        raise SystemExit("give journey names or --script, not both")
    if a.script:
        p = pathlib.Path(a.script).resolve()
        try:
            todo = {p.stem: load(p).journey}
        except SystemExit:
            raise Failed(f"{p.name} exited while loading; nothing was verified")
    else:
        bad = set(a.journeys) - set(known)
        if bad:
            raise SystemExit(f"unknown journey {sorted(bad)}; have {list(known)}")
        todo = {n: known[n] for n in (a.journeys or known)}
    t0 = time.time()
    if not a.no_build:
        build()
    built = time.time() - t0
    run = EVIDENCE / f"{time.strftime('%Y%m%d-%H%M%S')}-{os.getpid()}"
    run.mkdir(parents=True)
    prune(run)
    failed = 0
    with concurrent.futures.ThreadPoolExecutor(3) as pool:
        for f in concurrent.futures.as_completed([pool.submit(drive, n, j, run / n) for n, j in todo.items()]):
            name, error, secs, checks = f.result()
            failed += bool(error)
            print(f"{'FAIL' if error else 'PASS'} {name:<14} {checks:>3} checks {secs:5.1f}s" + (f"\n     {error.strip()}" if error else ""), flush=True)
    print(f"\n{len(todo) - failed}/{len(todo)} journeys passed, build {built:.1f}s, total {time.time() - t0:.1f}s\nevidence: {run}")
    return 1 if failed else 0


def current():
    if not CURRENT.exists():
        raise SystemExit("no demo from `up`")
    return json.loads(CURRENT.read_text("utf-8"))


def cmd_up(a):
    if CURRENT.exists():
        raise SystemExit("a demo from `up` already exists; run `down` first")
    build()
    inst = launch("manual")
    CURRENT.write_text(json.dumps(inst), "utf-8")
    print(f"pid {inst['pid']}  build {doctor(inst)}\ndata {inst['data']}\nopen within 60 s, works once: {inst['url']}")


def cmd_doctor(a):
    inst = current()
    print(f"OK pid {inst['pid']} port {inst['port']} build {doctor(inst)}")


def cmd_down(a):
    stop(current())
    CURRENT.unlink()
    print("stopped, data dir removed")


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(required=True)
    r = sub.add_parser("run")
    r.add_argument("journeys", nargs="*")
    r.add_argument("--script")
    r.add_argument("--no-build", action="store_true")
    r.set_defaults(fn=cmd_run)
    sub.add_parser("list").set_defaults(fn=lambda a: print("\n".join(load(HERE / "journeys.py").JOURNEYS)))
    for n, fn in {"up": cmd_up, "doctor": cmd_doctor, "down": cmd_down}.items():
        sub.add_parser(n).set_defaults(fn=fn)
    a = ap.parse_args()
    try:
        sys.exit(a.fn(a))
    except Failed as e:
        sys.exit(f"FAILED: {e}")


if __name__ == "__main__":
    main()
