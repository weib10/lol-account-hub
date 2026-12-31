# Browse accounts

See every account with its rank and restrictions, and narrow the list down.

## Sub-features

- `list` rows with rank, chips and the signed-in marker
- `search` matches custom field values, Riot ID and notes (login name, nickname and lock reason not driven); empty state with 清除搜尋
- `group` filter buttons
- `status` account status dialog
- `cards` card layout
- `narrow` usable at 1000, 700 and 420 px

## How to get to it (user POV)

- Open the page. Search box, group buttons and 清單／卡片 are above the list.
- Status: the `Lv …` line on a row (driven), or 更多 → 帳號狀態 (not driven).

## Driving it with verify.py

Preconditions: baseline.

- `verify.py run browse`. Proof: `list`, `search`, `search-empty`, `status`, `cards`, `narrow` screenshots.

## Gotchas

- 新號 has no `Lv …` line, because it was never read from LoL.
- Row links go to real match-history sites. The browser cannot resolve them on purpose; do not click them.
