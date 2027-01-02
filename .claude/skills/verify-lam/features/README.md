# lam verification map

One file per journey in `../scripts/journeys.py`; the names match. The steps live in the script. These files say what the user gets, every way in, and what the journey leaves out.

## Baseline

Every journey starts on a fresh demo with the page locked, 主號 signed in and LoL in the lobby.

| Account | Group | State |
| --- | --- | --- |
| 主號 | 預設 | signed in, quick login linked, password saved, 用途 and 縣市 filled |
| 副號 | 副號 | quick login linked, password saved, ranked restriction, only 用途 filled |
| 新號 | 預設 | not linked, no password, no login name |

One saved 我的遊戲設定 comes from 主號. Its differences from 副號 are 13 items.

## Features

- [browse](./browse.md): list, search, groups, cards, status, narrow windows
- [accounts](./accounts.md): add, edit in place, pin, archive, delete
- [credentials](./credentials.md): copy login and password, lock
- [switch](./switch.md): switch account, champ-select block, account lock
- [settings](./settings.md): 我的遊戲設定 reminder, differences, apply, undo
- [backup](./backup.md): import, snapshot, restore
- [goals](./goals.md): solo and flex rank goals, progress, reached
- [groups](./groups.md): add, rename, delete, move an account, filter
- [phone](./phone.md): pair, reveal with Face ID, edit, conflict, remove the phone

## Not mapped yet

Custom-field management, theme, match-history site, idle lock, linking the current login, failed or cancelled switches, helper disconnect.
