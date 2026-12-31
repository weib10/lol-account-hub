# Import and restore

Paste several accounts at once, and go back to the state before that.

## Sub-features

- `import` with a preview that skips duplicates and hides passwords
- `backups` list
- `restore` with a preview of what disappears

## How to get to it (user POV)

- 匯入 in the header.
- 設定與備份 → 本機備份 → 還原….

## Driving it with verify.py

Preconditions: baseline.

- `verify.py run backup`. Restores 匯入前快照 and checks the list again after a reload.

## Gotchas

- 每日備份 is rewritten after every change, so restoring today's shows "no difference". Use a snapshot.
- 還原 is a red confirm button with the 500 ms guard.
