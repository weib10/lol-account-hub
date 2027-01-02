---
name: verify-lam
description: Drive the lol-account-hub (lam.exe) management page and its phone page (/m/) in a real Chrome/Edge against the fake-Riot demo and capture screenshots. Use after changing lam/web or anything the page shows, before calling a UI change done, or when asked for screenshots of the page. The repo's own web tests run on a fake DOM and cannot see layout, overlap or clicks that miss.
---

# Verify the lam management page

Surface: the desktop web page and the phone page (`/m/`) served by the Rust helper. Everything runs on `cargo run --example demo`'s binary: fake Riot client, fake Windows Hello, fake clipboard, synthetic accounts, a temp data dir.

**Never drive the installed helper.** It owns ports 41739 and 41740 from startup, whether or not phone access is on. The script picks a free port and refuses both. Do not touch `%LOCALAPPDATA%\lol-account-manager`, `bin\lam.exe`, or a real Riot Client.

Needs: cargo, Python with `playwright` (`pip install playwright`), and installed Chrome or Edge. `playwright install` is not needed; the browser runs headless with a throwaway profile.

## Run

From the repo root:

```bash
python .claude/skills/verify-lam/scripts/verify.py run                  # every journey, about 20 s once built
python .claude/skills/verify-lam/scripts/verify.py run switch backup    # only these
python .claude/skills/verify-lam/scripts/verify.py run --script my.py   # your own `def journey(d): ...`
```

Each journey gets its own demo and goes launch → doctor → drive → evidence → teardown. Exit 0 means all passed. After an edit, start one `run` at a time: a second one cannot relink `demo.exe` while the first is using it. The build is incremental and embeds `lam/web`, so edited web files are picked up.

**Then open the screenshots and look at them.** The checks prove that the things they name are on screen, uncovered and working. They do not judge colour, contrast, alignment or wording, and say nothing about parts of the page no check names.

If your change is not covered by a journey in [`features/`](features/README.md), write one with `--script`, and move it into `scripts/journeys.py` if the feature is there to stay. The helpers (`see`, `ready`, `until`, `toast`, `menu`, `dialog`, `confirm`, `shot`, `league`, `refused` for an error the helper must return, `phone` for the phone page) are in `scripts/verify.py`, class `Driver`.

## Launch by hand

```bash
python .claude/skills/verify-lam/scripts/verify.py up       # prints a one-time URL, valid 60 s
python .claude/skills/verify-lam/scripts/verify.py doctor
python .claude/skills/verify-lam/scripts/verify.py down
```

Ready means the demo printed its `/bootstrap?code=` URL and `/healthz` answers; seeding is finished by then. One `up` at a time. `run` never uses it. Run `down` before `run` if any code or web file changed since: an open demo locks `demo.exe`, and the rebuild fails with `LNK1104`.

## Doctor

Read-only. Passes when the port is owned by the pid we started, `/healthz` says `lol-account-manager`, and the served page, JS and CSS equal `lam/web` on disk. It does not notice stale Rust code, so after a Rust change let `run` build (no `--no-build`). `run` does this before every drive. "stale demo.exe" means rebuild.

## Drive

Playwright, by role and accessible name; account rows by nickname (`d.row("副號")`). `d.see` is stricter than Playwright's "visible": it also fails when the element is blank, transparent, off screen or covered.

`d.phone()` turns phone access on and returns a second driver for `/m/` at 390×844 with touch. Its Face ID is Chrome's virtual authenticator, `m.face_id(False)` makes it fail, and the script adds the headers Tailscale Serve and the helper's proxy would. Accounts there are `m.card("主號")`.

## Evidence

`.claude/skills/verify-lam/evidence/<time>/<journey>/`: `report.md` (every check, in order), numbered screenshots, and on failure `NN-FAILED.png` plus `FAILED.aria.txt` (and `FAILED-phone` for the phone page). Gitignored; teardown never removes it. Each `run` keeps the newest 10 folders and deletes older ones, so copy out anything you want to keep.

A proof needs the action and the state after it. For anything saved, reload the page and check again. Report a journey that did not run as not run.

## Cleanup

`run` and `down` kill only the pid they started, after checking it is `demo.exe`, and delete its data dir under `%TEMP%\lam-verify`. If a run was killed midway, a leftover `demo.exe` blocks the next build (`LNK1104`). Find it, check that its path is this repo's `lam\target\debug\examples`, and stop it by pid. Then delete its leftover folder in `%TEMP%\lam-verify`.

## What this cannot prove

- Real Riot Client, LoL, Windows Hello, DPAPI and the real clipboard: all faked in the demo.
- The phone page on a phone. The `phone` journey runs the page, the passkey calls and the helper's checks for real, but in desktop Chrome. Not covered, so check on an iPhone when a change touches them:
  - Safari: its layout, the on-screen keyboard, the notch and home-bar margins, and its clipboard and passkey rules.
  - Real Face ID and its prompt, including a user cancelling. The journey makes verification fail, which reaches the page as the same error.
  - Hiding a password after the phone was locked or the app was in the background. The journey only moves the page's clock forward.
- The way from the phone to the helper: Tailscale Serve, its certificate, the proxy in `lam/src/main.rs` and its check that the caller is `tailscaled`, and `tools/phone-access.ps1`. The journey plays all of it. Who gets refused is tested in `lam/tests/phone.rs`.
- Installing and deploying: see `tools/tests/`.
