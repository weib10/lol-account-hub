# Copy credentials

Copy the login name or saved password from a row. The password needs Windows Hello, which unlocks the page until it locks again.

## Sub-features

- `copy-login`, `copy-password` with a check mark for 1.5 s
- `unlock` on first sensitive action, `lock` from the header

## How to get to it (user POV)

- The copy and key icons on the row; the lock button in the header.

## Driving it with verify.py

Preconditions: baseline, page locked.

- `verify.py run credentials`. Proof: check marks, 已解鎖, then 已鎖定, also after a reload.

## Gotchas

- The demo's clipboard is fake and unreadable from outside, so this proves the right field was requested and the helper accepted, not what was copied. `lam/tests/api.rs` covers the content.
- The demo's Windows Hello always says yes.
- One `423` in the console is normal: locked, ask, retry. The driver ignores it.
