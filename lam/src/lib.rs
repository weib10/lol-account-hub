// lol-account-manager 的本機助手。模組分工：
// app（所有使用者操作）→ store／vault／backup（資料）、switch（切帳）、rank（牌位）、api（HTTP）、
// platform（外部世界的介面）→ win（正式實作）／fakes（測試實作）。
pub mod api;
pub mod app;
pub mod backup;
pub mod fakes;
pub mod game_settings;
pub mod match_history;
pub mod model;
pub mod phone;
pub mod platform;
pub mod rank;
mod restore_diff;
pub mod status;
pub mod store;
pub mod switch;
pub mod vault;
pub mod voice_settings;
#[cfg(windows)]
pub mod win;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// 建置時的 git commit（見 build.rs）
pub const BUILD: &str = env!("GIT_SHA");

pub const DEFAULT_PORT: u16 = 41739;

static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

/// 日誌超過這個大小就改名成 `lam.log.1`（蓋掉更舊的那份）重新開始
const LOG_MAX_BYTES: u64 = 1024 * 1024;
static LOG_LOCK: Mutex<()> = Mutex::new(());

/// 日誌只記事件與錯誤訊息，絕不寫密碼、登入狀態、token、puuid、登入帳號、Riot ID 或暱稱（暱稱預設就是 Riot ID），
/// 也不寫使用者送來的內容（除錯時日誌會被讀進對話）。要指名帳號就寫紀錄編號 `#<id>`（規格 v1.4）：
/// 給畫面的句子帶名稱時，寫日誌的地方另外用紀錄編號組一句（例如切帳結束，見 `switch::named_stop`），不拿畫面那句去取代名稱。
pub fn set_log_path(path: PathBuf) {
    let _ = LOG_PATH.set(path);
}

pub fn log(message: &str) {
    let Some(path) = LOG_PATH.get() else { return };
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let _guard = LOG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    append_log(path, &format!("{ts} {message}"));
}

fn append_log(path: &Path, line: &str) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() >= LOG_MAX_BYTES) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = std::fs::rename(path, old);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

/// 資料夾：`LAM_DATA_DIR` 優先，否則 `%LOCALAPPDATA%\lol-account-manager`。
pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("LAM_DATA_DIR") {
        return PathBuf::from(d);
    }
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("lol-account-manager")
}

/// 埠號：`LAM_PORT` 優先，其次資料夾裡的 port.txt，最後是預設值。
/// 有設定卻看不懂（不是 1–65535 的整數）就回錯誤並寫進日誌，不默默改用預設埠：
/// 使用者換埠多半是因為預設埠被占用，退回預設只會撞上同一個問題、又看不出原因。
/// `tools\deploy-lam.ps1` 的 `Get-Port` 照同一套規則讀，兩邊要一起改。
pub fn port() -> Result<u16, String> {
    let parsed = if let Ok(v) = std::env::var("LAM_PORT") {
        parse_port(&v).map_err(|e| format!("環境變數 LAM_PORT {e}"))
    } else {
        let file = data_dir().join("port.txt");
        match std::fs::read(&file) {
            Ok(bytes) => parse_port_file(&bytes).map_err(|e| format!("{} {e}", file.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DEFAULT_PORT),
            Err(e) => Err(format!("讀不了 {}：{e}", file.display())),
        }
    };
    if let Err(e) = &parsed {
        log(e);
    }
    parsed
}

/// port.txt 的內容：UTF-8（可以有 BOM）或帶 BOM 的 UTF-16（Windows PowerShell 5.1 的 `>` 與 `Out-File` 預設寫這種）。
pub fn parse_port_file(bytes: &[u8]) -> Result<u16, String> {
    let utf16 = |be: bool| {
        let units: Vec<u16> = bytes[2..]
            .chunks(2)
            .map(|c| {
                let pair = [c[0], *c.get(1).unwrap_or(&0)];
                if be { u16::from_be_bytes(pair) } else { u16::from_le_bytes(pair) }
            })
            .collect();
        String::from_utf16(&units).map_err(|_| "不是有效的文字".to_string())
    };
    let text = match bytes {
        [0xFF, 0xFE, ..] => utf16(false)?,
        [0xFE, 0xFF, ..] => utf16(true)?,
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8(rest.to_vec()).map_err(|_| "不是有效的文字".to_string())?,
        _ => String::from_utf8(bytes.to_vec()).map_err(|_| "不是有效的文字（請存成 UTF-8）".to_string())?,
    };
    parse_port(&text)
}

fn parse_port(text: &str) -> Result<u16, String> {
    let t = text.trim();
    match t.parse::<u16>() {
        Ok(p) if p > 0 && t.chars().all(|c| c.is_ascii_digit()) => Ok(p),
        _ => Err(format!("的內容「{}」不是埠號，要是 1–65535 的整數", t.chars().take(20).collect::<String>())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_files_written_by_powershell_are_read() {
        let utf16 = |be: bool, s: &str| {
            let mut v = if be { vec![0xFE, 0xFF] } else { vec![0xFF, 0xFE] };
            for u in s.encode_utf16() {
                v.extend(if be { u.to_be_bytes() } else { u.to_le_bytes() });
            }
            v
        };
        assert_eq!(parse_port_file(b"41740\r\n"), Ok(41740));
        assert_eq!(parse_port_file(b"\xEF\xBB\xBF41740\r\n"), Ok(41740));
        assert_eq!(parse_port_file(&utf16(false, "41740\r\n")), Ok(41740));
        assert_eq!(parse_port_file(&utf16(true, "41740")), Ok(41740));
    }

    #[test]
    fn a_port_file_that_is_not_a_port_is_an_error_not_the_default() {
        for bad in [&b""[..], b"abc", b"0", b"70000", b"+41740", b"41 740", b"\xFF\xFE4\x00\x00\xD8"] {
            assert!(parse_port_file(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_log_is_rotated_once_it_grows_past_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lam.log");
        std::fs::write(&path, vec![b'x'; LOG_MAX_BYTES as usize]).unwrap();
        append_log(&path, "新的一行");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "新的一行\n");
        assert_eq!(std::fs::metadata(dir.path().join("lam.log.1")).unwrap().len(), LOG_MAX_BYTES);
    }
}
