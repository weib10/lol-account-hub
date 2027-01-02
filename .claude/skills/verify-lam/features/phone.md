# Phone page

Look up accounts from a phone, reveal a password with Face ID, and edit notes and custom fields.

## Sub-features

- `pair` with the code from the PC; short and wrong codes
- `list`: rank, group, restriction, search, archive tab, usable at 430, 390 and 320 px
- `reveal`: failed Face ID, login and password, copy, hides after 30 s
- `edit`, shown on the PC without a reload, and `conflict` with an edit made on the PC
- `sign-in` again with Face ID, `remove` from the PC

## How to get to it (user POV)

- PC: 設定與備份 → 手機 → 配對手機….
- Phone: the address shown there. `d.phone()` opens it.

## Driving it with verify.py

Preconditions: baseline; `d.phone()` writes `remote.json` into the demo's data dir.

- `verify.py run phone`. What it cannot prove is in [`SKILL.md`](../SKILL.md), last section.

## Gotchas

- The demo writes its proxy secret to `demo-serve-secret.txt` so the script can play the proxy. `lam.exe` keeps it in memory.
- One `401` in the console is normal: not signed in yet.
- Known bug (found 2027-01-02): the PC toast 已移除 is hidden the same way as in [groups](./groups.md). The journey checks the device list instead.
- Not driven: 隱藏, copying the login name, 取消 while editing, wrong code five times.
