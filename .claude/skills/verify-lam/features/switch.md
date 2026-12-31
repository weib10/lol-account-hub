# Switch account

One click signs Riot Client in as another account. Switching is blocked during champ select and for accounts the user locked.

## Sub-features

- `switch` and the new signed-in marker
- `blocked` in champ select, with the reason on the page
- `account-lock` with a reason chip, and unlocking

## How to get to it (user POV)

- 切換 on a row, in list or cards.
- 更多 → 鎖定帳號… and 解除帳號鎖定….

## Driving it with verify.py

Preconditions: baseline.

- `verify.py run switch`. `d.league("ChampSelect")` changes the fake LoL state; the page follows within about a second.

## Gotchas

- The fake switch finishes almost at once, so the progress banner and its cancel button are not covered.
- 切換 is blocked with `aria-disabled`, not `disabled`, so a click still lands. The journey clicks it and checks that no switch request goes out.
- 新號 shows 設定快速登入 instead of 切換.
