# Groups

Sort accounts into groups and filter the list by them.

## Sub-features

- `manage`: add, duplicate name refused, rename, delete
- `move` an account to a group
- `filter` with counts, remembered after a reload

## How to get to it (user POV)

- 設定與備份 → 群組.
- 更多 → 移到群組…. The group box in 編輯資料 is not driven.
- The group buttons above the list.

## Driving it with verify.py

Preconditions: baseline.

- `verify.py run groups`. Deleting a group that has a member must put the member back in 預設, also after a reload.

## Gotchas

- Known bug (found 2027-01-02): the toast 已刪除群組 is hidden, because settings reopens on top of it. The journey checks the result, not that toast. Once fixed, add `d.toast` after the delete.
- 刪除群組 is a red confirm button with the 500 ms guard.
