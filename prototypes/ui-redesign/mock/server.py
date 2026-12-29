#!/usr/bin/env python3
"""Serve the current lam/web UI with synthetic /api JSON. No real accounts."""

from __future__ import annotations

import json
import os
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

ROOT = Path(__file__).resolve().parents[3]
WEB = ROOT / "lam" / "web"
PROTO = Path(__file__).resolve().parents[1]
DATA_PATH = Path(__file__).resolve().parent / "data.json"
PORT = int(os.environ.get("MOCK_PORT", "41739"))
BUILD = "mock-ui-redesign"

STAGES = [
    ("Checking", "正在檢查 Riot Client 與 LoL 狀態"),
    ("Preparing", "正在關閉 Riot Client"),
    ("Restoring", "正在還原登入狀態"),
    ("Launching", "正在啟動 Riot Client"),
    ("Verifying", "正在確認登入的是這個帳號"),
    ("OpenLoL", "正在開啟 LoL"),
    ("Done", "已切換完成"),
]

MIME = {
    ".html": "text/html; charset=utf-8",
    ".js": "text/javascript; charset=utf-8",
    ".css": "text/css; charset=utf-8",
    ".svg": "image/svg+xml",
    ".ico": "image/x-icon",
    ".woff2": "font/woff2",
    ".png": "image/png",
    ".json": "application/json; charset=utf-8",
    ".md": "text/markdown; charset=utf-8",
}

lock = threading.Lock()
started = int(time.time() * 1000)
sse_clients: list = []


def load_raw():
    return json.loads(DATA_PATH.read_text(encoding="utf-8"))


def stamp(value):
    if isinstance(value, dict):
        return {k: stamp(v) for k, v in value.items()}
    if isinstance(value, list):
        return [stamp(v) for v in value]
    if isinstance(value, int) and value < 0:
        return started + value
    return value


RAW = load_raw()
def prepared_accounts():
    accounts = stamp(RAW["accounts"])
    for a in accounts:
        until = a.get("status", {}).get("ban_until")
        if isinstance(until, int) and 0 < until < 10_000_000_000:
            a["status"]["ban_until"] = started + until
    return accounts


STATE = {
    "unlocked": True,
    "current_account_id": "a01",
    "job": None,
    "job_hold": False,
    "game_settings_reminder": {"account_id": "a01", "count": 4},
    "game_settings_backups": {"a01": started - 86400000, "a06": started - 3600000},
    "accounts": prepared_accounts(),
    "groups": RAW["groups"],
    "fields": RAW["fields"],
}


def account_by_id(aid):
    for a in STATE["accounts"]:
        if a["id"] == aid:
            return a
    return None


def match_links(a):
    rid = a.get("riot_id") or ""
    if "#" not in rid:
        return []
    name, tag = rid.split("#", 1)
    region = (a.get("region") or "TW2").lower().replace("tw2", "tw").replace("na1", "na")
    q = f"{name}-{tag}"
    return [
        {"site": "opgg", "name": "OP.GG", "url": f"https://op.gg/lol/summoners/{region}/{q}", "custom": False, "live": False},
        {"site": "ugg", "name": "U.GG", "url": f"https://u.gg/lol/profile/{region}/{q}/overview", "custom": False, "live": False},
    ]


def public_account(a):
    out = dict(a)
    out["match_history"] = match_links(a)
    return out


def sorted_accounts():
    def key(a):
        recent = a.get("last_used_at") or a.get("created_at") or 0
        return (0 if a.get("pinned") else 1, -recent, -(a.get("created_at") or 0))

    return [public_account(a) for a in sorted(STATE["accounts"], key=key)]


def current_account():
    return account_by_id(STATE["current_account_id"])


def status_payload():
    cur = current_account()
    return {
        "unlocked": STATE["unlocked"],
        "idle_lock_minutes": 15,
        "client": "signed_in",
        "current_account_id": STATE["current_account_id"],
        "current_riot_id": cur["riot_id"] if cur else None,
        "current_login_name": None,
        "league_phase": "Lobby",
        "league_open": True,
        "game_running": False,
        "switch_lock": None,
        "unfinished_game": False,
        "game_settings_lock": None,
        "match_history_site": None,
        "match_history_sites": [
            {"id": "opgg", "name": "OP.GG", "live": False},
            {"id": "ugg", "name": "U.GG", "live": False},
        ],
        "job": STATE["job"],
        "backup_error": None,
        "damaged_secrets": [],
        "damaged_logins": [],
        "game_settings": {
            "captured_at": started - 172800000,
            "source": "霧港主號",
            "source_account_id": "a01",
            "voice": True,
        },
        "game_settings_backups": STATE["game_settings_backups"],
        "game_settings_reminder": STATE["game_settings_reminder"],
    }


def phone_view(a):
    v = public_account(a)
    has_login = v.get("login_name") is not None
    locked = v.get("lock_reason") is not None
    for k in ("login_name", "session", "session_verified_at", "lock_reason"):
        v.pop(k, None)
    v["has_login_name"] = has_login
    v["locked"] = locked
    return v


DIFFS = [
    {"file": "game", "section": "General", "name": "CameraMode", "now": "0", "saved": "1"},
    {"file": "game", "section": "HUD", "name": "FlipMiniMap", "now": "0", "saved": "1"},
    {"file": "game", "section": "HUD", "name": "MinimapScale", "now": "1.0000", "saved": "1.4000"},
    {"file": "voice", "section": "voice", "name": "autoJoinTeamVoice", "now": "false", "saved": "true"},
    {"file": "voice", "section": "voice", "name": "inputMode", "now": "voiceActivity", "saved": "pushToTalk"},
    {"file": "input", "section": "GameEvents", "name": "evtPlayerAttackMoveClick", "now": "[a]", "saved": "[Button 2]"},
]


def emit(event):
    payload = f"data: {json.dumps(event, ensure_ascii=False)}\n\n".encode("utf-8")
    dead = []
    for q in list(sse_clients):
        try:
            q.append(payload)
        except Exception:
            dead.append(q)
    for q in dead:
        if q in sse_clients:
            sse_clients.remove(q)


def run_job(job_id, account):
    for stage, message in STAGES:
        time.sleep(0.7 if not STATE["job_hold"] else 30)
        with lock:
            job = STATE["job"]
            if not job or job["id"] != job_id:
                return
            if job["stage"] == "Cancelled":
                return
            job["stage"] = stage
            job["message"] = message
            job["touched_client"] = stage not in ("Checking",)
            if stage == "Done":
                job["finished_at"] = int(time.time() * 1000)
                job["target_signed_in"] = True
                STATE["current_account_id"] = account["id"]
                account["last_used_at"] = int(time.time() * 1000)
                STATE["game_settings_reminder"] = (
                    None if account["id"] == "a01" else {"account_id": account["id"], "count": 6}
                )
            snapshot = dict(job)
        emit({"type": "job", "job": snapshot})
        if stage == "Done":
            emit({"type": "status"})
            emit({"type": "accounts"})
            return


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def send_json(self, obj, status=200):
        body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def send_bytes(self, data, content_type, cache="no-cache"):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Cache-Control", cache)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def send_file(self, path: Path):
        if not path.is_file():
            self.send_error(404)
            return
        data = path.read_bytes()
        if path.name == "app.js":
            text = data.decode("utf-8").replace('"__LAM_BUILD__"', json.dumps(BUILD), 1)
            data = text.encode("utf-8")
        self.send_bytes(data, MIME.get(path.suffix, "application/octet-stream"))

    def read_json(self):
        n = int(self.headers.get("Content-Length") or 0)
        if not n:
            return {}
        return json.loads(self.rfile.read(n).decode("utf-8") or "{}")

    def do_GET(self):
        parsed = urlparse(self.path)
        path = parsed.path
        qs = parse_qs(parsed.query)

        if path == "/healthz":
            return self.send_json({"app": "lol-account-manager", "build": BUILD})
        if path == "/api/status":
            return self.send_json(status_payload())
        if path == "/api/accounts":
            return self.send_json(sorted_accounts())
        if path == "/api/groups":
            return self.send_json(STATE["groups"])
        if path == "/api/fields":
            return self.send_json(STATE["fields"])
        if path == "/api/job":
            return self.send_json(STATE["job"])
        if path == "/api/backups":
            return self.send_json(
                [
                    {"name": "daily-demo.db", "kind": "daily", "label": "2026-12-28", "created_at": started - 86400000},
                    {"name": "snap-demo-import.db", "kind": "snapshot", "label": "before-import", "created_at": started - 172800000},
                ]
            )
        if path == "/api/game-settings/location":
            return self.send_json(
                {
                    "path": "C:\\Riot Games\\League of Legends\\Config\\PersistedSettings.json",
                    "custom": False,
                    "detected": "C:\\Riot Games\\League of Legends\\Config\\PersistedSettings.json",
                    "exists": True,
                }
            )
        if path == "/api/game-settings/differences":
            return self.send_json({"account_id": STATE["current_account_id"], "items": DIFFS})
        if path == "/api/phone/devices":
            return self.send_json(
                [{"id": "phone-demo", "name": "示範手機", "created_at": started - 86400000, "last_used_at": started - 3600000}]
            )
        if path == "/api/events":
            return self.sse()
        if path.startswith("/api/backups/") and path.endswith("/preview"):
            return self.send_json(
                {
                    "name": "daily-demo.db",
                    "in_backup": 16,
                    "current": 16,
                    "added": 0,
                    "removed": 0,
                    "changed": 2,
                    "damaged": [],
                    "details": [
                        {
                            "name": "夜航練習",
                            "action": "changed",
                            "fields": [{"field": "notes", "current": "只打一般與彈性。", "backup": "舊備註"}],
                        }
                    ],
                    "group_changes": [],
                    "field_changes": [],
                    "token": "preview-demo",
                }
            )
        if path == "/m/api/accounts":
            return self.send_json(
                {
                    "accounts": [phone_view(a) for a in sorted_accounts()],
                    "fields": STATE["fields"],
                    "groups": STATE["groups"],
                }
            )
        if path == "/__demo/hold":
            STATE["job_hold"] = qs.get("on", ["1"])[0] != "0"
            return self.send_json({"hold": STATE["job_hold"]})
        if path == "/__demo/reset":
            with lock:
                STATE["job"] = None
                STATE["job_hold"] = False
                STATE["current_account_id"] = "a01"
                STATE["game_settings_reminder"] = {"account_id": "a01", "count": 4}
                STATE["accounts"] = prepared_accounts()
            return self.send_json({"ok": True})

        file_path = self.map_static(path)
        if file_path:
            return self.send_file(file_path)
        self.send_error(404)

    def do_POST(self):
        path = urlparse(self.path).path
        body = self.read_json()
        if path == "/api/unlock":
            STATE["unlocked"] = True
            emit({"type": "lock", "unlocked": True})
            return self.send_json({"unlocked": True})
        if path == "/api/lock":
            STATE["unlocked"] = False
            emit({"type": "lock", "unlocked": False})
            return self.send_json({"unlocked": False})
        if path == "/api/switch":
            acc = account_by_id(body.get("account_id"))
            if not acc:
                return self.send_json({"error": "沒有這個帳號"}, 404)
            job = {
                "id": uuid.uuid4().hex[:12],
                "account_id": acc["id"],
                "account_name": acc["nickname"],
                "kind": "Switch" if acc.get("session") else "Enroll",
                "stage": "Checking",
                "message": "正在檢查 Riot Client 與 LoL 狀態",
                "touched_client": False,
                "started_at": int(time.time() * 1000),
                "finished_at": None,
                "login_deadline": None,
                "target_signed_in": False,
                "confirm": None,
            }
            with lock:
                STATE["job"] = job
            emit({"type": "job", "job": job})
            threading.Thread(target=run_job, args=(job["id"], acc), daemon=True).start()
            return self.send_json(job)
        if path == "/api/sync":
            emit({"type": "accounts"})
            return self.send_json({"solo_ok": True, "flex_ok": True, "status_ok": True, "message": None, "status_message": None})
        if path == "/api/league/show":
            return self.send_json({"ok": True})
        if path == "/api/game-settings/apply":
            STATE["game_settings_reminder"] = None
            emit({"type": "status"})
            return self.send_json({"changed": 6, "backed_up": True, "target": current_account()["nickname"], "refused": 0, "unconfirmed": 0, "voice_error": None, "reconnect": False})
        if path == "/api/game-settings/restore":
            return self.send_json({"changed": 6, "target": current_account()["nickname"], "refused": 0, "unconfirmed": 0, "voice_error": None, "reconnect": False})
        if path == "/api/game-settings/capture":
            return self.send_json({"captured_at": int(time.time() * 1000), "source": current_account()["nickname"], "source_account_id": STATE["current_account_id"], "voice": True})
        if path.endswith("/copy"):
            return self.send_json({"ok": True})
        if path.endswith("/lifecycle"):
            aid = path.split("/")[3]
            acc = account_by_id(aid)
            if acc:
                acc["lifecycle"] = body.get("to") or acc["lifecycle"]
                emit({"type": "accounts"})
                return self.send_json(public_account(acc))
            return self.send_json({"error": "沒有這個帳號"}, 404)
        if path == "/api/import/preview":
            return self.send_json([])
        if path == "/api/import":
            return self.send_json({"imported": 0})
        if path == "/api/phone/pair":
            return self.send_json({"code": "000000", "expires_at": started + 300000})
        if path.startswith("/m/api/"):
            return self.send_json({"ok": True})
        if path.startswith("/api/"):
            return self.send_json({"ok": True})
        self.send_error(404)

    def do_PUT(self):
        self.read_json()
        return self.send_json({"ok": True, "match_history_site": None, "idle_lock_minutes": 15})

    def do_PATCH(self):
        path = urlparse(self.path).path
        body = self.read_json()
        if path.startswith("/api/accounts/"):
            aid = path.split("/")[3]
            acc = account_by_id(aid)
            if not acc:
                return self.send_json({"error": "沒有這個帳號"}, 404)
            for k, v in body.items():
                if k != "expect":
                    acc[k] = v
            acc["updated_at"] = int(time.time() * 1000)
            emit({"type": "accounts"})
            return self.send_json(public_account(acc))
        if path.startswith("/m/api/accounts/"):
            return self.send_json({"ok": True})
        return self.send_json({"ok": True})

    def do_DELETE(self):
        path = urlparse(self.path).path
        if path == "/api/job":
            with lock:
                job = STATE["job"]
                if job and not job.get("finished_at"):
                    job["stage"] = "Cancelled"
                    job["message"] = "已取消切換"
                    job["finished_at"] = int(time.time() * 1000)
                    emit({"type": "job", "job": dict(job)})
            return self.send_json(STATE["job"])
        if path == "/api/game-settings/reminder":
            STATE["game_settings_reminder"] = None
            emit({"type": "status"})
            return self.send_json({})
        if path == "/api/game-settings":
            return self.send_json({})
        return self.send_json({"ok": True})

    def sse(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Connection", "keep-alive")
        self.end_headers()
        q: list = []
        sse_clients.append(q)
        try:
            self.wfile.write(b": connected\n\n")
            self.wfile.flush()
            while True:
                if q:
                    chunk = q.pop(0)
                    self.wfile.write(chunk)
                    self.wfile.flush()
                else:
                    time.sleep(0.2)
                    self.wfile.write(b": ping\n\n")
                    self.wfile.flush()
        except Exception:
            pass
        finally:
            if q in sse_clients:
                sse_clients.remove(q)

    def map_static(self, path: str) -> Path | None:
        if path in ("/", "/index.html"):
            return WEB / "index.html"
        if path in ("/m", "/m/"):
            return WEB / "m.html"
        if path.startswith("/m/"):
            name = path[len("/m/") :]
            if name == "tokens.css":
                return WEB / "tokens.css"
            if name == "shared.js":
                return WEB / "shared.js"
            if name.startswith("crests/"):
                return WEB / "crests" / Path(name).name
            return WEB / name
        if path.startswith("/prototypes/"):
            rel = path[len("/prototypes/") :]
            candidate = PROTO.parent / rel
            if candidate.is_dir():
                return candidate / "index.html"
            return candidate
        rel = path.lstrip("/")
        candidate = WEB / rel
        if candidate.is_file():
            return candidate
        return None


def main():
    server = ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
    print(f"mock ui on http://127.0.0.1:{PORT}/", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
