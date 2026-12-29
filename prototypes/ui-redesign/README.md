# UI 重新設計提案

這份提案只放原型與截圖，不改 `lam/` 產品程式。資料全是合成帳號（例如 `MistHarbor#DEMO`），沒有真實 Riot ID、主機名稱或私人路徑。

在專案根目錄啟動模擬助手（靜態網頁 + `/api/*` 假資料）：

```bash
python3 prototypes/ui-redesign/mock/server.py
```

- 現行版：http://127.0.0.1:41739/
- 手機頁：http://127.0.0.1:41739/m/
- 可切換原型：http://127.0.0.1:41739/prototypes/ui-redesign/

頁底浮動列可在「現行版 / 密表 / 工作台 / 牌位牆」之間切換，並可切深色與手機框。

## 現行版觀察

截圖用 15 筆使用中、1 筆封存的合成帳號，桌面 1440×900、手機 390×844。

### 資訊層級

清單一列同時塞暱稱、Riot ID、區服、等級／英雄／造型／藍粉、單雙、彈性、勝敗、目標進度、自訂欄位、備註與五顆操作鈕。1440 寬時第一列的單雙欄已經折成「翡翠 I · 14 LP」加上勝敗、彈性、目標、進度條、讀取時間，眼睛很難先看到「這是誰、現在能不能切」。

「目前登入」只是名稱旁的小標，真正的工作階段狀態（誰在線、LoL 在大廳）寫在清單上方一行灰字「目前登入：霧港主號 · LoL：大廳」，跟帳號列搶不到注意力。

### 掃很多帳號

清單列高大約能讓 1440×900 只看到 3 列完整帳號，第 4 列被底部「遊戲設定差 4 項」橫幅切掉。15 個使用中帳號要捲好幾屏。卡片檢視一列三張，同樣大約只看到 3 張完整卡。註解裡寫過 1440×900 一屏約 4 筆，這次合成資料量到的也是這個密度。

群組列、搜尋、清單／卡片切換都在，但比較牌位時沒有欄位對齊：金 II 與翡翠 I 不在同一條垂直線上，要逐列讀。

### 主操作（切換）

每列主按鈕是藍字藍框，寬度固定。目前登入那列顯示「LoL 已開啟」，其他列才是「切換」。真正要換號時，視線得先找到那一列右側、再從一排圖示鈕裡認出文字鈕。切換進行中，該列只改成「進行中…」，步驟寫在視窗底部橫幅「正在檢查 Riot Client 與 LoL 狀態」。步驟沒有進度條或階段列，取消鈕在橫幅右側。長工作期間清單其他列全部停用，但停用原因只在按鈕提示裡。

### 長工作回饋

- 切換：底部一條橫幅 + 列上短標籤。沒有「第幾步／共幾步」。
- 牌位重新整理：只有目前登入那列彈性行尾的小重新整理圖示。其他帳號寫「N 小時前更新」，失敗時紅字「牌位更新失敗，顯示舊資料」。沒有整批更新的進度。
- 遊戲設定提醒：底部橫幅三顆鈕（看差異、存成我的遊戲設定、這次不用），會蓋住最後一列。

### 危險操作

「更多」選單把帳號狀態、編輯、鎖定、儲存密碼、遊戲設定、封存排在同一長串。使用中帳號的選單看不到永久刪除（要先封存），這點合理。但遊戲設定的「比較」對話框只有「關閉」，套用與還原在別的入口；比較完若要套用，得關掉再找「套用我的遊戲設定」。還原確認文案在程式裡有寫會蓋掉設定，但比較對話框本身沒把套用／還原放在同一層，危險與日常操作的距離不夠清楚。

設定與備份對話框很長：外觀、戰績網站、群組、自訂欄位、遊戲設定、手機、鎖頭、備份全在同一個捲動框。

### 密度與空狀態

空邀請（設定目標、＋備註、＋欄位）已改成滑過才出現，這點比早期好。仍看得到的問題是：有資料的列被自訂欄位與備註撐高；沒資料的列右側留下大塊空白。卡片檢視把牌位色帶當主視覺，適合少帳號瀏覽，不適合 15 筆對牌位。

### 手機頁

`/m/` 一張卡就佔掉大半個 390×844 畫面：Riot ID、單雙、彈性、勝敗、讀取日、等級四項、備註、三個自訂欄位、顯示帳密。第二張卡只露出標題。沒有群組篩選，也沒有「目前電腦登入的是誰」。牌位列在窄寬會把勝敗與日期擠在同一段。優點是帳密要再按一次、欄位可就地改；缺點是掃 15 筆太慢。

## 三個方向

### 1. 密表

一列一帳號，欄位固定：帳號、單雙、彈性、等級、狀態、讀取、切換。對齊之後可以上下掃牌位與異常標記。

- 適合：每天在 10–20 個帳號裡找「誰能打、誰在衰退、誰停權」。
- 代價：備註與自訂欄位不能同時攤在列上，要點列或另開詳情。窄螢幕要藏欄。
- 原型：`?variant=table`

### 2. 工作台（建議）

左邊是可掃的帳號列（名稱、牌位、狀態、切換），右邊是目前選取帳號的完整資料：目標、備註、自訂欄位、遊戲設定、危險操作。

- 適合：這個產品的真實工作——先找帳號、再切換、再套設定或改備註。切換仍是左列一鍵；細節不再跟其他 14 列搶高度。
- 代價：桌面要夠寬；實作時要處理選取狀態與鍵盤。手機改成清單→詳情兩層，跟現有 `/m/` 的「全部攤在卡上」不同。
- 原型：`?variant=split`

### 3. 牌位牆

用牌位色帶做卡片牆，一屏看到比較多張，主按鈕仍是切換。

- 適合：帳號少、想用牌位顏色快速分堆。
- 代價：15 筆時仍是卡片高度，對齊比密表差；備註一長卡片就不齊。比較接近現行「卡片」檢視，改善有限。
- 原型：`?variant=cards`

三個方向都只用原生 HTML／CSS／JS，沒有新框架。切換流程會走出檢查→關客戶端→還原→啟動→確認→開 LoL；遊戲設定對話框把差異、套用、還原放在同一層，還原要再確認。

## 建議

建議做**工作台**，密表當可切換的第二檢視。

原因：使用者一次管 10–20 帳，第一件事是掃誰能切、誰有懲罰或衰退；第二件事才是改備註、套遊戲設定。現行清單把兩件事疊在同一列，所以一屏只剩三筆。工作台把掃描留在左列（一屏可看約 8–9 筆），把細節與危險操作放到右欄，主按鈕仍在列上。密表掃得更快，但備註與設定會再藏一層；若之後加上「點列展開」，密表可以當工作台的窄模式。牌位牆比較好看，但解決不了 15 筆的掃描問題。

手機建議改成緊湊列（名稱 + 單雙牌位 + 異常標記），點進去才看帳密與欄位。原型裡的手機畫面就是這個密度。

## 截圖

### 現行版

| 畫面 | 淺色 | 深色 |
| --- | --- | --- |
| 桌面清單 1440×900 | `screenshots/current-desktop-list-light.png` | `screenshots/current-desktop-list-dark.png` |
| 桌面卡片 1440×900 | `screenshots/current-desktop-cards-light.png` | `screenshots/current-desktop-cards-dark.png` |
| 手機 `/m/` 390×844 | `screenshots/current-phone-light.png` | `screenshots/current-phone-dark.png` |
| 切換進行中 | `screenshots/current-desktop-switch-light.png` | |
| 遊戲設定差異 | `screenshots/current-desktop-settings-diff-light.png` | |
| 更多選單 | `screenshots/current-desktop-more-menu-light.png` | |

### 原型

三個桌面方向在 390 寬都改成同一套緊湊手機清單／詳情，因為密表與工作台在那個寬度放不下。切換進度、設定差異、還原確認都可在原型裡點。

| 畫面 | 路徑 |
| --- | --- |
| 原型裡的現行版桌面淺／深 | `screenshots/proto-current-desktop-light.png` `screenshots/proto-current-desktop-dark.png` |
| 原型裡的現行版手機淺／深 | `screenshots/proto-current-phone-light.png` `screenshots/proto-current-phone-dark.png` |
| 密表桌面淺／深 | `screenshots/table-desktop-light.png` `screenshots/table-desktop-dark.png` |
| 密表手機淺／深 | `screenshots/table-phone-light.png` `screenshots/table-phone-dark.png` |
| 密表切換淺／深 | `screenshots/table-desktop-switch-light.png` `screenshots/table-desktop-switch-dark.png` |
| 密表設定淺／深 | `screenshots/table-desktop-settings-light.png` `screenshots/table-desktop-settings-dark.png` |
| 密表手機切換／設定 | `screenshots/table-phone-switch-light.png` `screenshots/table-phone-settings-light.png` |
| 工作台桌面淺／深 | `screenshots/split-desktop-light.png` `screenshots/split-desktop-dark.png` |
| 工作台手機淺／深 | `screenshots/split-phone-light.png` `screenshots/split-phone-dark.png` |
| 工作台切換淺／深 | `screenshots/split-desktop-switch-light.png` `screenshots/split-desktop-switch-dark.png` |
| 工作台設定淺／深 | `screenshots/split-desktop-settings-light.png` `screenshots/split-desktop-settings-dark.png` |
| 工作台手機切換／設定／詳情 | `screenshots/split-phone-switch-light.png` `screenshots/split-phone-settings-light.png` `screenshots/split-phone-detail-light.png` |
| 工作台還原確認 | `screenshots/split-desktop-restore-light.png` |
| 牌位牆桌面淺／深 | `screenshots/cards-desktop-light.png` `screenshots/cards-desktop-dark.png` |
| 牌位牆手機淺／深 | `screenshots/cards-phone-light.png` `screenshots/cards-phone-dark.png` |
| 牌位牆切換淺／深 | `screenshots/cards-desktop-switch-light.png` `screenshots/cards-desktop-switch-dark.png` |
| 牌位牆設定淺／深 | `screenshots/cards-desktop-settings-light.png` `screenshots/cards-desktop-settings-dark.png` |
| 牌位牆手機切換／設定 | `screenshots/cards-phone-switch-light.png` `screenshots/cards-phone-settings-light.png` |
