// 作業系統端的正式實作：DPAPI、剪貼簿、閒置／鎖定／睡眠偵測、Windows Hello，以及程序與視窗的小工具。
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, GlobalFree, HWND, LocalFree};
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW,
    SetClipboardData,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTSFreeMemory, WTSINFOEXW,
    WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, QueryFullProcessImageNameW,
    TerminateProcess,
};
use windows_sys::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, MB_ICONERROR, MessageBoxW, SW_SHOWNORMAL};

use crate::platform::{Keystore, OsPlatform, PresenceResult};

pub fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

// ---- DPAPI ----

/// 額外的 entropy：常數公開在原始碼裡，只用來區隔應用（domain separation），不能擋住同一個 Windows 使用者下的其他程式；實際保護來自 DPAPI 綁定本機 Windows 使用者帳號
const ENTROPY: &[u8] = b"lol-account-manager/v1";

pub struct Dpapi;

fn dpapi(data: &[u8], protect: bool) -> Result<Vec<u8>, String> {
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let entropy = CRYPT_INTEGER_BLOB { cbData: ENTROPY.len() as u32, pbData: ENTROPY.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };
    let ok = unsafe {
        if protect {
            CryptProtectData(&input, null(), &entropy, null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        } else {
            CryptUnprotectData(&input, null_mut(), &entropy, null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        }
    };
    if ok == 0 {
        return Err(format!("DPAPI 失敗：{}", std::io::Error::last_os_error()));
    }
    let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec() };
    unsafe { LocalFree(out.pbData as _) };
    Ok(bytes)
}

impl Keystore for Dpapi {
    fn protect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        dpapi(data, true)
    }

    fn unprotect(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        dpapi(data, false)
    }
}

// ---- 剪貼簿 ----

const CLEAR_AFTER: Duration = Duration::from_secs(30);

fn open_clipboard() -> Result<(), String> {
    // 其他程式可能短暫占用剪貼簿，重試幾次
    for _ in 0..10 {
        if unsafe { OpenClipboard(null_mut()) } != 0 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err("剪貼簿被其他程式占用".into())
}

unsafe fn set_global(format: u32, bytes: &[u8]) -> Result<(), String> {
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1));
        if mem.is_null() {
            return Err("配置記憶體失敗".into());
        }
        let ptr = GlobalLock(mem) as *mut u8;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        GlobalUnlock(mem);
        if SetClipboardData(format, mem as _).is_null() {
            GlobalFree(mem);
            return Err(format!("寫入剪貼簿失敗：{}", std::io::Error::last_os_error()));
        }
        Ok(())
    }
}

fn write_clipboard(text: &str, secret: bool) -> Result<u32, String> {
    open_clipboard()?;
    let result = unsafe {
        EmptyClipboard();
        let utf16: Vec<u8> = wide(text).iter().flat_map(|c| c.to_le_bytes()).collect();
        let mut r = set_global(CF_UNICODETEXT as u32, &utf16);
        if secret && r.is_ok() {
            // 剪貼簿歷程（Win+V）、雲端剪貼簿與監看程式都略過這筆
            let zero = 0u32.to_le_bytes();
            for name in [
                "ExcludeClipboardContentFromMonitorProcessing",
                "CanIncludeInClipboardHistory",
                "CanUploadToCloudClipboard",
            ] {
                let format = RegisterClipboardFormatW(wide(name).as_ptr());
                r = r.and(set_global(format, &zero));
            }
        }
        r
    };
    unsafe { CloseClipboard() };
    // 序號要在關閉之後讀：關閉時序號還會再變一次
    let seq = unsafe { GetClipboardSequenceNumber() };
    result.map(|_| seq)
}

// ---- 睡眠偵測 ----

struct SleepProbe {
    tick_ms: u64,
    unbiased_ms: u64,
}

fn sleep_probe() -> SleepProbe {
    let mut unbiased: u64 = 0;
    unsafe { QueryUnbiasedInterruptTime(&mut unbiased) };
    SleepProbe { tick_ms: unsafe { GetTickCount64() }, unbiased_ms: unbiased / 10_000 }
}

pub struct WinOs {
    last_probe: Mutex<SleepProbe>,
}

impl Default for WinOs {
    fn default() -> Self {
        WinOs { last_probe: Mutex::new(sleep_probe()) }
    }
}

impl OsPlatform for WinOs {
    fn copy_text(&self, text: &str, secret: bool) -> Result<(), String> {
        let seq = write_clipboard(text, secret)?;
        if secret {
            std::thread::spawn(move || {
                std::thread::sleep(CLEAR_AFTER);
                // 使用者之後自己複製了別的東西，序號就會變，這時不清
                if unsafe { GetClipboardSequenceNumber() } == seq && open_clipboard().is_ok() {
                    unsafe {
                        EmptyClipboard();
                        CloseClipboard();
                    }
                }
            });
        }
        Ok(())
    }

    fn verify_presence(&self, message: &str) -> PresenceResult {
        hello::verify(message)
    }

    fn idle_seconds(&self) -> u64 {
        let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        if unsafe { GetLastInputInfo(&mut info) } == 0 {
            return 0;
        }
        let now = unsafe { GetTickCount64() } as u32;
        (now.wrapping_sub(info.dwTime) / 1000) as u64
    }

    fn session_locked(&self) -> Option<String> {
        // 鎖定畫面剛出來、還沒到輸入 PIN 那一步時，輸入桌面仍是 Default（2026-12-22 實測），所以先問工作階段本身
        if session_flagged_locked() {
            return Some("Windows 工作階段已鎖定".into());
        }
        // 輸入 PIN 的畫面、UAC 的安全桌面時輸入桌面是 Winlogon；連桌面都打不開也視為鎖定（寧可多鎖一次）
        unsafe {
            let desk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
            if desk.is_null() {
                return Some(format!("打不開輸入桌面，錯誤 {}", GetLastError()));
            }
            let mut name = [0u16; 64];
            let mut needed = 0u32;
            let ok =
                GetUserObjectInformationW(desk, UOI_NAME, name.as_mut_ptr() as _, (name.len() * 2) as u32, &mut needed);
            let error = GetLastError();
            CloseDesktop(desk);
            if ok == 0 {
                return Some(format!("讀不到輸入桌面名稱，錯誤 {error}"));
            }
            let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
            let name = String::from_utf16_lossy(&name[..len]);
            (!name.eq_ignore_ascii_case("Default")).then(|| format!("輸入桌面是 {name}"))
        }
    }

    fn resumed_from_sleep(&self) -> bool {
        // GetTickCount64 包含睡眠時間，unbiased interrupt time 不含；兩者差距拉開就是睡過
        let now = sleep_probe();
        let mut last = self.last_probe.lock().unwrap_or_else(|p| p.into_inner());
        let slept = (now.tick_ms - last.tick_ms).saturating_sub(now.unbiased_ms - last.unbiased_ms);
        *last = now;
        if slept > 30_000 {
            crate::log(&format!("偵測到睡眠 {} 秒", slept / 1000));
        }
        slept > 30_000
    }
}

/// Windows 記的「這個工作階段鎖定了」；問不到時當作沒鎖，交給輸入桌面判斷
fn session_flagged_locked() -> bool {
    let mut buf: windows_sys::core::PWSTR = null_mut();
    let mut bytes = 0u32;
    unsafe {
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buf,
            &mut bytes,
        ) == 0
            || buf.is_null()
        {
            return false;
        }
        let locked = bytes as usize >= size_of::<WTSINFOEXW>() && {
            let info = buf.cast::<WTSINFOEXW>().read_unaligned();
            info.Level == 1 && info.Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK as i32
        };
        WTSFreeMemory(buf.cast());
        locked
    }
}

// ---- Windows Hello ----

mod hello {
    use windows::Security::Credentials::UI::{
        UserConsentVerificationResult, UserConsentVerifier, UserConsentVerifierAvailability,
    };
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::WinRT::IUserConsentVerifierInterop;
    use windows::core::HSTRING;
    use windows_future::IAsyncOperation;

    use crate::platform::PresenceResult;

    pub fn available() -> Result<bool, String> {
        let op = UserConsentVerifier::CheckAvailabilityAsync().map_err(|e| e.to_string())?;
        Ok(op.join().map_err(|e| e.to_string())? == UserConsentVerifierAvailability::Available)
    }

    pub fn verify(message: &str) -> PresenceResult {
        match available() {
            Ok(true) => {}
            _ => return PresenceResult::Unavailable,
        }
        // 助手沒有視窗：以使用者正在操作的視窗（通常就是剛按下按鈕的瀏覽器）當擁有者
        let hwnd = HWND(unsafe { super::GetForegroundWindow() });
        let result = (|| -> windows::core::Result<UserConsentVerificationResult> {
            let interop = windows::core::factory::<UserConsentVerifier, IUserConsentVerifierInterop>()?;
            let op: IAsyncOperation<UserConsentVerificationResult> =
                unsafe { interop.RequestVerificationForWindowAsync(hwnd, &HSTRING::from(message))? };
            op.join()
        })();
        match result {
            Ok(UserConsentVerificationResult::Verified) => PresenceResult::Verified,
            Ok(
                UserConsentVerificationResult::DeviceNotPresent | UserConsentVerificationResult::NotConfiguredForUser,
            ) => PresenceResult::Unavailable,
            Ok(_) => PresenceResult::Cancelled,
            Err(e) => {
                crate::log(&format!("Windows Hello 呼叫失敗：{e}"));
                PresenceResult::Unavailable
            }
        }
    }
}

pub fn hello_available() -> Result<bool, String> {
    hello::available()
}

// ---- 程序 ----

pub struct ProcessInfo {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
}

pub fn processes() -> Vec<ProcessInfo> {
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap as isize == -1 {
            return out;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut entry);
        while ok != 0 {
            let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
            out.push(ProcessInfo {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                name: String::from_utf16_lossy(&entry.szExeFile[..len]),
            });
            ok = Process32NextW(snap, &mut entry);
        }
        CloseHandle(snap);
    }
    out
}

/// Tailscale 服務目前的程序編號。一般使用者開得了服務控制管理員的查詢，不必 OpenProcess。
/// 查不到、或服務沒在跑（程序編號是 0）時回 None
pub fn tailscale_service_pid() -> Option<u32> {
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT,
        SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_STATUS_PROCESS,
    };
    unsafe {
        let scm = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return None;
        }
        let name = wide("Tailscale");
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS);
        if svc.is_null() {
            CloseServiceHandle(scm);
            return None;
        }
        let mut status = SERVICE_STATUS_PROCESS::default();
        let mut needed = 0u32;
        let ok = QueryServiceStatusEx(
            svc,
            SC_STATUS_PROCESS_INFO,
            (&mut status as *mut SERVICE_STATUS_PROCESS).cast(),
            size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        );
        CloseServiceHandle(svc);
        CloseServiceHandle(scm);
        (ok != 0 && status.dwProcessId != 0).then_some(status.dwProcessId)
    }
}

/// 程序已經跑了多久；開不了程序或讀不到時間時回 None
pub fn process_age(pid: u32) -> Option<Duration> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    let ticks = |t: &FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user, mut now) = (zero, zero, zero, zero, zero);
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let ok = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user);
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        GetSystemTimeAsFileTime(&mut now);
    }
    // FILETIME 以 100 奈秒為單位
    ticks(&now).checked_sub(ticks(&created)).map(|t| Duration::from_nanos(t.saturating_mul(100)))
}

pub fn process_path(pid: u32) -> Option<std::path::PathBuf> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        (ok != 0).then(|| std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }
}

pub fn terminate(pid: u32) -> bool {
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if h.is_null() {
            return false;
        }
        let ok = TerminateProcess(h, 1);
        CloseHandle(h);
        ok != 0
    }
}

// ---- 視窗與瀏覽器 ----

pub fn open_url(url: &str) -> Result<(), String> {
    let r = unsafe {
        ShellExecuteW(
            null_mut::<core::ffi::c_void>() as HWND,
            wide("open").as_ptr(),
            wide(url).as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if r as isize > 32 { Ok(()) } else { Err(format!("開不了瀏覽器（{}）", r as isize)) }
}

pub fn error_box(message: &str) {
    unsafe {
        MessageBoxW(null_mut(), wide(message).as_ptr(), wide("LoL 帳號管理").as_ptr(), MB_ICONERROR);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_age_reads_this_process_and_grows() {
        let first = process_age(std::process::id()).expect("own process age");
        assert!(first < Duration::from_secs(3600), "{first:?}");
        std::thread::sleep(Duration::from_millis(50));
        assert!(process_age(std::process::id()).unwrap() > first);
        assert_eq!(process_age(u32::MAX), None);
    }

    #[test]
    fn dpapi_round_trips_and_rejects_tampering() {
        let sealed = Dpapi.protect(b"data key").unwrap();
        assert_ne!(sealed, b"data key");
        assert_eq!(Dpapi.unprotect(&sealed).unwrap(), b"data key");
        let mut bad = sealed.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xff;
        assert!(Dpapi.unprotect(&bad).is_err());
    }

    fn has(format: u32) -> bool {
        unsafe { windows_sys::Win32::System::DataExchange::IsClipboardFormatAvailable(format) != 0 }
    }

    fn registered(name: &str) -> u32 {
        unsafe { RegisterClipboardFormatW(wide(name).as_ptr()) }
    }

    /// 會改動真的剪貼簿，預設不跑：cargo test -- --ignored clipboard
    #[test]
    #[ignore]
    fn clipboard_secret_is_marked_and_cleared_unless_replaced() {
        let os = WinOs::default();
        os.copy_text("lam-clipboard-test-secret", true).unwrap();
        assert!(has(CF_UNICODETEXT as u32));
        for name in [
            "ExcludeClipboardContentFromMonitorProcessing",
            "CanIncludeInClipboardHistory",
            "CanUploadToCloudClipboard",
        ] {
            assert!(has(registered(name)), "{name} missing");
        }
        std::thread::sleep(CLEAR_AFTER + Duration::from_secs(2));
        assert!(!has(CF_UNICODETEXT as u32), "secret not cleared after 30s");

        // 使用者在 30 秒內自己複製了別的東西：不清
        os.copy_text("lam-clipboard-test-secret", true).unwrap();
        os.copy_text("lam-clipboard-test-plain", false).unwrap();
        assert!(!has(registered("CanIncludeInClipboardHistory")), "plain copy must not be excluded");
        std::thread::sleep(CLEAR_AFTER + Duration::from_secs(2));
        assert!(has(CF_UNICODETEXT as u32), "user's later copy was wrongly cleared");
    }
}
