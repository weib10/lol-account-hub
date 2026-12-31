# Manage accounts

Add an account by hand, edit it in place, pin it, archive it, and delete it for good.

## Sub-features

- `add` form with its empty-form error
- `edit` notes and custom fields in place
- `pin` moves the row to the top
- `archive` and `delete`

## How to get to it (user POV)

- 新增帳號 in the header. With an already recorded account signed in, it opens 手動建立帳號紀錄 directly.
- Click the notes or a field value on the row. 更多 → 編輯資料 is another way (not driven).
- 更多 → 封存, then in the 封存 view 更多 → 永久刪除… or 復原 (復原 not driven).

## Driving it with verify.py

Preconditions: baseline.

- `verify.py run accounts`. Pin, notes and field value are checked again after a reload; deletion is checked in both the list and the archive.

## Gotchas

- Red confirm buttons ignore clicks for 500 ms after the dialog opens. Use `d.confirm`.
- Notes save with Ctrl+Enter, custom fields with Enter.
- Only archived accounts can be deleted.
