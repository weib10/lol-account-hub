# Rank goals

Set a solo and a flex goal per account and see how far away it is.

## Sub-features

- `edit` in place, with only the boxes the tier can use, and the helper's refusal shown in the editor
- `progress` text and bar
- `reached`
- `clear` with 無目標

## How to get to it (user POV)

- Solo: 設定目標 on the row (appears on hover), or click the goal to change it.
- Flex: 更多 → 設定彈性目標. 修改彈性目標 and clicking the flex goal are not driven.

## Driving it with verify.py

Preconditions: baseline; 主號 is 金 II 47 LP in solo and unranked in flex.

- `verify.py run goals`. Goals are checked again after a reload, in the list and on the card.

## Gotchas

- 153 LP and 62% follow from the seed rank in `lam/examples/demo.rs`.
- An unranked queue shows the goal without LP left or a bar.
- Not driven: a goal changed in another tab during editing, and the "discard draft" question.
