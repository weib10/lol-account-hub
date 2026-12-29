# 安全性政策 / Security Policy

感謝協助提升 **lol-account-hub** 的安全性。

## 通報漏洞 / Reporting a Vulnerability

**請勿透過公開的 GitHub Issue 通報安全性漏洞。**

- 請使用本儲存庫的 **GitHub Private Vulnerability Reporting**（**Security → Advisories → Report a vulnerability**）私下通報。
- 通報時請盡量附上：
  - 受影響的版本（commit 或 Release 版號）
  - 重現步驟或概念驗證（請勿附上真實帳號、密碼或 Riot 登入憑證）
  - 預期的影響範圍
- **Do not open public GitHub issues for security vulnerabilities.** Please report them privately via **GitHub Private Vulnerability Reporting** (**Security → Advisories → Report a vulnerability**). Include the affected version, reproduction steps (without real credentials), and expected impact.

## 安全模型摘要 / Security Model Summary

- **本機憑證加密（Windows DPAPI + AES-256-GCM）**：
  - 每個密碼與每個 Riot 帳號的登入狀態（session blob）各使用獨立的隨機 AES-256-GCM 金鑰加密後存入 SQLite（`accounts.db`）與備份。
  - 所有金鑰集中保存在 `keyring.dpapi`（不包含在備份中），整檔透過 Windows DPAPI（目前使用者範圍，搭配 `ENTROPY`）加密保護。
  - 銷毀帳號或憑證時會從金鑰圈移除對應金鑰，讓該憑證在資料庫與所有舊備份中一併無法解開。
- **敏感操作保護（Windows Hello）**：
  - 檢視／複製密碼、修改或刪除憑證、還原備份、配對／移除手機、永久刪除封存帳號等敏感操作，皆須先透過 Windows Hello 解鎖（閒置或系統鎖定／睡眠後會自動重新鎖定）。
- **本機 HTTP 服務防護**：
  - 主服務只綁定 `127.0.0.1`（預設埠 `41739`），不對外網介面監聽。
  - `/api/*` 要求 cookie 認證（透過本機捷徑開啟的一次性 bootstrap code 簽發）。
  - Host 標頭限 `127.0.0.1:<port>` 與 `localhost:<port>`（防止 DNS rebinding）；非 GET/HEAD 寫入請求要求 `Origin` 完全相符並帶有 `X-LAM: 1` 標頭。
- **剪貼簿保護**：
  - 複製密碼時會標記略過剪貼簿歷程（Win+V）與雲端剪貼簿，並於 30 秒後自動清除（若期間已被覆蓋則不動）。
- **選用：手機存取（Tailscale Serve + WebAuthn）**：
  - 預設關閉；需存在由 `phone-access.ps1 -Enable` 建立的 `remote.json` 才會接受遠端請求。
  - 遠端請求一律限縮於 `/m/` 唯讀與編輯備註／自訂欄位白名單（不能切帳、匯入、備份或還原），並須通過：
    1. 擁有者的 Tailscale 帳號（`Tailscale-User-Login`）與設定的 `Host` 符合 `remote.json`。
    2. 本機手機代理（`助手埠 + 1`）僅接受 `tailscaled` 連線，並自動加上行程記憶體內的隨機密鑰（`x-lam-serve`）；直接打主埠並偽造 `Tailscale-*` 標頭會被拒絕。
    3. 配對時建立的 WebAuthn / 通行金鑰（ES256，綁定 Tailscale 主機名稱作為 `rpId`）；登入與每次檢視帳密皆須重新通過 Face ID／指紋等使用者驗證（`UV`），密碼於手機畫面僅顯示 30 秒。
    4. 寫入請求同樣驗證 `Origin` 與 `X-LAM: 1`。

## 已知安全邊界 / Known Boundaries

- **同一 Windows 使用者權限下的惡意程式**：Windows DPAPI（目前使用者範圍）主要防範離線檔案竊取或其他 Windows 使用者的存取，**無法防範以同一 Windows 使用者身分執行的惡意程式**（該程式理論上也能呼叫 DPAPI、讀取記憶體或擷取輸入）。
- **DPAPI `ENTROPY` 的性質**：`lam/src/win/system.rs` 中的 `ENTROPY`（`lol-account-manager/v1`）屬於公開的 domain separation 常數，用來區隔不同用途／程式的 DPAPI 資料，並非秘密金鑰。
- **本機明文資料**：`PersistedSettings.json`（我的遊戲設定備份與還原檔）、帳號的非密碼中繼資料（暱稱、Riot ID、區服、登入帳號名稱、牌位、帳號狀態、封存／鎖定原因、群組、備註與自訂欄位）均以明文儲存在本機，**請勿在備註或自訂欄位填寫密碼**。
- **未簽章二進位檔**：GitHub Releases 發布的 `lam.exe` 目前未經過商業程式碼簽章（Windows SmartScreen 可能會跳出警告），建議下載後搭配同頁提供的 `SHA256SUMS.txt` 核對雜湊值。
- **非官方 Riot API**：本工具依賴 Riot Client／LoL 本機介面與登入狀態檔，不保證也不試圖規避 Riot Games 的服務條款風險或後續介面變更。
