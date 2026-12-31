# 我的遊戲設定

After switching, the page reminds the user that this account's in-game settings differ from the saved set, and can apply or undo it.

## Sub-features

- `reminder` bar with the count
- `differences` table
- `apply` and `undo`

## How to get to it (user POV)

- The bar at the bottom: 看差異, 套用, 這次不用 (last one not driven).
- 更多 on the signed-in row, 遊戲設定 section (undo is driven from here).

## Driving it with verify.py

Preconditions: baseline; the journey switches to 副號 first.

- `verify.py run settings`. Side effect checked: the demo's `PersistedSettings.json` changes on disk when applied.

## Gotchas

- The bar only shows for the signed-in account and hides while a switch runs.
- `13` comes from the seed in `lam/examples/demo.rs`. Update it here and in the journey if the seed changes.
- After undo, only the message is checked, not the file.
