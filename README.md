# lol-account-hub

> **重要提醒／使用前提**
> - 本工具**僅用於管理自己的帳號**。
> - 本工具依賴非官方的 Riot Client／LoL 本機介面（LCU）與登入狀態檔，使用這類工具可能涉及 Riot Games 服務條款（ToS）風險；本工具不降低、也不嘗試規避這方面的風險，請自行判斷並承擔後果。
> - **僅支援 Windows**、**必須已啟用 Windows Hello**（敏感操作解鎖用）、**介面僅有繁體中文**。

> **English Summary:** **lol-account-hub** is an unofficial, local-first desktop helper (Rust backend + web UI) for managing multiple personal League of Legends accounts on one PC: one-row-per-account overview, copy credentials, one-click switching via Riot Client session blobs, automatic rank sync, groups/custom fields, backups, and optional Tailscale + passkey phone access. **Windows only**, **Windows Hello required**, **Traditional Chinese UI only**, and **intended strictly for managing your own accounts**. Unofficial Riot Client / LCU API usage carries Terms of Service risk that this tool does not mitigate or bypass. See [`SECURITY.md`](SECURITY.md) for the security model and vulnerability reporting.

![LoL 帳號管理主畫面（使用合成範例資料）](docs/screenshots/main-ui.png)

> 程式內部沿用舊名 `lol-account-manager`：帳號資料保存在 `%LOCALAPPDATA%\lol-account-manager`，執行檔是 `lam.exe`。

在瀏覽器分頁裡管理多個 LoL 帳號：一列一帳號、複製帳密、一鍵切帳、自動同步牌位（登入一個帳號也能更新同區服其他帳號），用自訂群組分類；不用的帳號可以封存（從清單隱藏、憑證保留），之後再復原。
後端是無視窗的 Rust 本機助手（`lam.exe`），前端是原生網頁。

## 安裝與使用

### 一般使用者（推薦：從 GitHub Releases 下載）

1. 前往 [GitHub Releases](https://github.com/weib10/lol-account-hub/releases) 下載最新版的 `lol-account-hub-<version>-windows-x64.zip`（可一併下載同頁的 `SHA256SUMS.txt`）。
2. 解壓縮後，在該資料夾開 PowerShell 執行：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1
```

這會將檔案安裝到 `%LOCALAPPDATA%\lol-account-hub\`、註冊 Windows 登入自動啟動排程（`LAM-AtLogon`），並在開始功能表與桌面建立「開啟帳號管理」捷徑；日後有新版時，下載新版並重新執行 `install.ps1` 即可原地升級。

- **驗證雜湊值**：可在 PowerShell 執行 `Get-FileHash .\lol-account-hub-<version>-windows-x64.zip -Algorithm SHA256`，與同頁的 `SHA256SUMS.txt` 比對。
- **Windows SmartScreen 警告**：目前發布的 `lam.exe` 未經商業程式碼簽章，下載或首次執行時 Windows SmartScreen 可能會跳出「Windows 已保護您的電腦」警告；請確認是從官方 GitHub Releases 下載並核對 `SHA256SUMS.txt` 後再選擇「其他資訊 → 仍要執行」。
- **移除**：執行 `powershell -NoProfile -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\lol-account-hub\install.ps1" -Uninstall`（或從解壓資料夾執行 `.\install.ps1 -Uninstall`；帳號資料保留在 `%LOCALAPPDATA%\lol-account-manager`）。

### 從原始碼建置（開發者）

先裝好 Git、Node.js（含 npm），以及用 [rustup](https://rustup.rs/) 裝的 Rust（連同它要求的 Visual Studio C++ 建置工具）。第一次執行要連網，會下載指定版本的 Rust 與相依套件。

用 `git clone` 下載，不要用 GitHub 的「Download ZIP」：版本編號取自 git 紀錄，ZIP 裡沒有，會認不出裝的是哪一版。

```powershell
git clone https://github.com/weib10/lol-account-hub.git
cd lol-account-hub
powershell -NoProfile -ExecutionPolicy Bypass -File tools\deploy-lam.ps1    # 檢查、建置，放到 bin\lam.exe
powershell -NoProfile -ExecutionPolicy Bypass -File tools\install-lam.ps1   # 登入時自動啟動＋「開啟帳號管理」捷徑
```

移除：`powershell -NoProfile -ExecutionPolicy Bypass -File tools\install-lam.ps1 -Uninstall`（帳號資料保留在 `%LOCALAPPDATA%\lol-account-manager`）。

### 共通說明

用「開啟帳號管理」捷徑開一次管理頁（它會發一張 400 天的 cookie），之後把 `http://127.0.0.1:41739/` 加入書籤即可。

- 資料：`%LOCALAPPDATA%\lol-account-manager\`（`accounts.db`、DPAPI 包裝的 `keyring.dpapi`、`backups\`、`lam.log`）
- 埠：預設 `41739`；要換就在資料夾放 `port.txt`
- 診斷：`lam.exe probe`（唯讀檢查讀不讀得到 Riot Client、LoL、Windows Hello，不印帳號資料）

## 選用：手機存取（`phone-access.ps1`）

可以選擇透過 Tailscale Serve 從手機瀏覽器查看帳號、編輯備註／自訂欄位，並透過通行金鑰（Face ID／指紋）檢視帳密（**不能切帳、匯入、備份或還原**）。

**事前準備**

1. 電腦與手機皆已安裝並登入 **Tailscale**（同一個 tailnet）。
2. 在 Tailscale 管理頁的 DNS 設定中開啟 **MagicDNS**。
3. 在 Tailscale 管理頁的 DNS 設定中開啟 **HTTPS Certificates**。

**開關指令**

- 從 GitHub Releases 安裝的使用者：在 `%LOCALAPPDATA%\lol-account-hub\` 執行 `phone-access.ps1`。
- 從原始碼建置的使用者：在專案資料夾執行 `tools\phone-access.ps1`。

```powershell
# 開啟手機存取（讀取本機 Tailscale 名稱與擁有者帳號、寫入 remote.json，並設定 tailscale serve --https=8443）
powershell -NoProfile -ExecutionPolicy Bypass -File .\phone-access.ps1 -Enable

# 查看目前狀態
powershell -NoProfile -ExecutionPolicy Bypass -File .\phone-access.ps1 -Status

# 關閉手機存取（停止 tailscale serve 並刪除 remote.json；已配對的手機保留，下次開啟照樣能用）
powershell -NoProfile -ExecutionPolicy Bypass -File .\phone-access.ps1 -Disable
```

**配對流程**

1. 手機開著 Tailscale，用瀏覽器（例如 iPhone 的 Safari）開啟 `https://<tailscale-host>:8443/m/`（`<tailscale-host>` 會由 `-Enable` 輸出）。
2. 在電腦管理頁打開「設定與備份 → 手機」，按「配對手機…」（需 Windows Hello 解鎖），取得 6 位數配對碼（5 分鐘內有效）。
3. 在手機頁按「配對這支手機」，輸入配對碼並使用 Face ID／指紋建立通行金鑰。
4. 之後每次登入與檢視帳密都需要 Face ID／通行金鑰驗證；密碼於手機畫面僅保留 30 秒。要移除已配對手機，請到電腦管理頁「設定與備份 → 手機」。

## 功能說明

### 新增帳號與快速登入

**想一鍵切帳，只需要連結 Riot 的登入狀態。** 管理器的密碼欄可以留空。

1. 在 Riot Client 勾選「保持登入」，登入要加入的帳號。
2. 回管理頁按「新增帳號」，確認畫面上的 Riot ID 或登入帳號。如果畫面還沒顯示帳號，按「讀取目前登入」。
3. 按「加入並啟用快速登入」。若目前登入的帳號已有紀錄，按「新增帳號」會直接開手動建立的表單，最上面的「顯示那筆」可以跳到那筆紀錄。

連結時，管理器會把 Riot Client 的登入狀態加密保存在這台電腦。下次按「切換」，就能沿用這次登入。當 Riot 要求重新驗證時，再到 Riot Client 登入一次。

**想先記下帳號資料**，選「新增帳號 → 手動建立紀錄」。之後要啟用切帳，再從清單按「設定快速登入」。

**想保留一份密碼供複製**，可以在手動建立時展開「另存密碼供複製（選填）」，或在一般帳號的「更多 → 儲存密碼」輸入。這欄只會把你輸入的文字加密存在本機，Riot 不會收到或驗證這個值。只有你另存過密碼的帳號才會顯示「複製密碼」。

### 帳號管理與備份

- 暱稱留空會跟著完整 Riot ID（含 `#標籤`）顯示；尚未取得 ID 時使用登入帳號。既有暱稱保留，清空後可改成自動顯示。
- 自訂欄位是全部帳號共用的：在任一帳號的欄位區按「＋ 欄位」新增，每個帳號都會有這一欄；點欄位內容就能直接填（Enter 儲存）。內容整個是網址會顯示「開啟」鈕、整個是信箱地址會顯示「複製」鈕。沒填的欄位平常不佔位置，滑到那一列會出現「N 欄未填」，點它展開就能填；放不下的欄位收在「還有 N 項」。改名、排序、刪除在「設定與備份」。欄位內容可以搜尋，以明文保存，請勿填密碼。
- 「設定與備份」可逐份刪除備份（需解鎖並確認）；目前帳號不受影響，之後有變更仍會自動備份。
- 還原前可展開每個帳號、群組查看「目前／還原後」的逐欄差異；密碼與快速登入只顯示有無及版本不同。預覽後資料有變動會要求重新預覽。
- 登入一個帳號、開 LoL 或按「更新」時，讀到自己的牌位後，會順便更新同區服、設定過快速登入的其他帳號，不必一個一個切過去。賽後只更新目前這個帳號。查不到的就留著舊的牌位。
- 我的遊戲設定：登入設定好的帳號、開著 LoL 客戶端時，在那筆的「更多 → 存成我的遊戲設定」把 `Config\PersistedSettings.json`（遊戲設定與快捷鍵）整檔存一份；切到別的帳號、客戶端開好後按「套用我的遊戲設定」，會把不一樣的項目寫進執行中 LoL 的 `PersistedSettings.json`，再呼叫 `reload-post-game` 請客戶端重讀並確認寫回檔案——由 LCU 管理的設定會同步到該帳號的雲端（跨登入保留），而 LCU 未開放的項目（如 `CameraMode`）會留在檔案裡供遊戲開局讀取。遊戲開著時不能套用；開了才發現沒套用，就先退出遊戲，套用後再按 LoL 的「重新連線」（等待重新連線時可以套用與還原）。每次登入、LoL 載入完設定後會自動比一次，跟存的不一樣就在頁面底部提醒，可以看差異、套用，或「這次不用」（下次登入才再提醒）；登入的是存設定的那個帳號時，提醒的是重新存一次。「更多 → 跟我的遊戲設定比較…」隨時可以看差異；隊伍語音的開關與按鍵說話的鍵也一起存、套用、還原（它們在帳號設定 `LCUPreferences/lol-premade-voice`，不在這個檔；麥克風、音量與靈敏度不動）。只存一份，在「設定與備份」可刪除。設定檔位置預設自動找（執行中的 LoL → Riot 的安裝紀錄 → `C:\Riot Games\League of Legends`），放在別處時在「設定與備份 → 我的遊戲設定」指定（安裝資料夾、`Config` 資料夾或檔案本身都可以），留空回到自動。已設定快速登入的帳號在套用前會自動備份原本的設定檔與隊伍語音，之後可在它那列的「更多 → 還原上次套用前的設定…」還原。若同一帳號套用過不只一次，還原回到的是第一次套用「我的遊戲設定」之前的設定，不是只回到上一次套用前。
- 「更多 → 封存」把帳號從主清單收進「封存」檢視，密碼與快速登入照樣保留；在那裡可以「復原為使用中」，或「永久刪除」（需解鎖並確認；所有備份裡它的密碼與快速登入會一起解不開，Riot Client 自己的登入不受影響）。
- 「更多 → 鎖定帳號」可加上原因標籤，暫停此帳號的切換、開啟與登入連結，保留憑證；解除鎖定需再次確認。這不會登出已開著的客戶端。

## 開發

```bash
cd lam && cargo test                                   # API 層整合測試（fakes）＋單元測試
cargo run --example demo -- <資料夾> 41750             # 用假的 Riot 客戶端跑管理頁，印出一次性開啟網址
LAM_WEB_DIR=$PWD/web cargo run --example demo -- ...   # 網頁檔即時從磁碟讀，改完重新整理即可
```

在專案根目錄跑前端與部署回歸（前端使用 Node 內建 test runner，不需 npm 套件）：

```powershell
node --test lam/tests/web.test.cjs lam/tests/web.adversarial.test.cjs
powershell -NoProfile -ExecutionPolicy Bypass -File tools/tests/deploy-lam.tests.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File tools/tests/release-install.tests.ps1
```

`.claude/skills/verify-lam/` 是給 coding agent 用的選用 skill：在真的瀏覽器裡走一遍 demo 並截圖（需要 Python、`playwright` 套件與 Chrome 或 Edge；用法見其中的 `SKILL.md`）。

部署腳本預設也會跑這些測試；`-SkipTests` 一併略過。測試只用合成資料與隔離資料夾，不操作正式助手或 Riot Client。

模組分工：`app`（所有使用者操作）→ `store`／`vault`／`backup`（資料）、`switch`（切帳狀態機）、`rank`（牌位同步）、`game_settings`（我的遊戲設定）、`voice_settings`（其中的隊伍語音）、`phone`（手機存取）、
`api`（HTTP 與安全檢查）；外部世界都在 `platform` 的 trait 後面，正式實作在 `win/`，測試實作在 `fakes`。

## 適用範圍

- 只支援 Windows：密碼與登入狀態用 DPAPI 加密保存在這台電腦，敏感操作用 Windows Hello 解鎖。
- 介面只有繁體中文；戰績連結預設台服（TW2），其他站可以在「設定與備份」選。
- 切帳靠還原 Riot Client 自己的登入狀態檔，第一次一定要你本人在 Riot Client 登入（含驗證碼）；Riot 改了登入機制，快速登入就可能失效，那時退回手動登入。

## 安全性

安全模型、已知邊界與漏洞通報方式（請勿開公開 Issue），請見 [`SECURITY.md`](SECURITY.md)。

## 授權與聲明

程式碼以 MIT 授權，見 [`LICENSE`](LICENSE)。

這是個人做的非官方工具，跟 Riot Games 沒有關係。
lol-account-hub isn't endorsed by Riot Games and doesn't reflect the views or opinions of Riot Games or anyone officially involved in producing or managing Riot Games properties. Riot Games, and all associated properties are trademarks or registered trademarks of Riot Games, Inc.

`lam/web/crests/` 的牌位徽章圖示取自 [CommunityDragon](https://www.communitydragon.org/)，著作權屬 Riot Games，不在 MIT 授權範圍內。

Riot 的服務條款限制帳號的使用方式；這個工具不降低、也不嘗試規避這方面的風險，請自行判斷。
