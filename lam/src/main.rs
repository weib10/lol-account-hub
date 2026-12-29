// lam.exe：沒有視窗的本機助手。
//   lam serve   常駐（Windows 登入時啟動）
//   lam open    「開啟帳號管理」捷徑：助手沒在跑就啟動它，再用一次性碼開瀏覽器分頁
//   lam probe   唯讀檢查 Riot／LoL／Windows Hello 能不能被讀到（不印任何帳號資料）
#![cfg_attr(not(test), windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    imp::main()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("lam 只支援 Windows");
}

#[cfg(windows)]
mod imp {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::time::Duration;

    use lam::app::{App, Deps};
    use lam::platform::{ClientState, LeagueState, OsPlatform, RiotPlatform, SystemClock, Timing};
    use lam::win::riot::WinRiot;
    use lam::win::system::{Dpapi, WinOs, error_box, hello_available, open_url};
    use serde_json::Value;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    pub fn main() {
        // 從終端機執行時把輸出接回去（windows 子系統預設沒有主控台）
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            )
        };
        let cmd = std::env::args().nth(1).unwrap_or_else(|| "serve".into());
        let code = match cmd.as_str() {
            "serve" => serve(),
            "open" => open(),
            "probe" => probe(),
            "--version" | "version" => {
                println!("lam {} ({})", env!("CARGO_PKG_VERSION"), lam::BUILD);
                0
            }
            other => {
                eprintln!("未知指令 {other}；可用：serve、open、probe、--version");
                2
            }
        };
        std::process::exit(code);
    }

    fn serve() -> i32 {
        let dir = lam::data_dir();
        let _ = std::fs::create_dir_all(&dir);
        lam::set_log_path(dir.join("lam.log"));
        // 沒有主控台，panic 訊息要寫進日誌才看得到
        std::panic::set_hook(Box::new(|info| lam::log(&format!("內部錯誤：{info}"))));
        // 埠號設定看不懂就不啟動（原因已寫進日誌），不默默改用預設埠
        let Ok(port) = lam::port() else { return 1 };
        // 先綁埠：同時只會有一個助手，埠被占用就不啟動
        let listener = match std::net::TcpListener::bind(("127.0.0.1", port)) {
            Ok(l) => l,
            Err(e) => {
                lam::log(&format!("埠 {port} 無法使用，不啟動：{e}"));
                return 1;
            }
        };
        let app = match App::new(Deps {
            riot: Arc::new(WinRiot::default()),
            os: Arc::new(WinOs::default()),
            keystore: Arc::new(Dpapi),
            clock: Arc::new(SystemClock),
            timing: Timing::default(),
            data_dir: dir,
        }) {
            Ok(a) => a,
            Err(e) => {
                lam::log(&format!("啟動失敗：{e}"));
                return 1;
            }
        };
        lam::log(&format!("啟動 build {} 埠 {port}", lam::BUILD));
        let watcher = app.clone();
        std::thread::spawn(move || {
            loop {
                // 這個迴圈負責自動鎖定與到期銷毀，一次出錯不能讓它停下來
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    watcher.tick();
                    lam::rank::game_tick(&watcher);
                    // 客戶端登入或登出時通知分頁更新「目前帳號」
                    watcher.watch_client();
                }));
                std::thread::sleep(Duration::from_secs(5));
            }
        });
        let rt =
            tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio runtime");
        rt.block_on(async move {
            listener.set_nonblocking(true).expect("nonblocking listener");
            let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
            // 代理埠先開著：之後才執行 phone-access.ps1 也不必重開助手。沒開手機存取時，轉送請求仍會被擋
            if let Err(e) = start_phone_proxy(app.clone(), port).await {
                lam::log(&format!("手機代理沒有啟動：{e}"));
            }
            if let Err(e) = axum::serve(listener, lam::api::router(app, port)).await {
                lam::log(&format!("HTTP 服務結束：{e}"));
            }
        });
        1
    }

    /// Tailscale Serve 不能替後端加上自訂標頭。助手另開一個只接受 tailscaled 連線的本機埠，由它補上行程內的代理密鑰，
    /// 主埠看到轉送標頭卻沒有這個密鑰就拒絕。Serve 改指向這個代理埠
    async fn start_phone_proxy(app: std::sync::Arc<lam::app::App>, helper_port: u16) -> Result<(), String> {
        let secret = app.serve_secret().to_string();
        let proxy_port = helper_port.checked_add(1).ok_or("助手埠號太大，開不了手機代理")?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", proxy_port))
            .await
            .map_err(|e| format!("手機代理埠 {proxy_port} 無法使用：{e}"))?;
        if let Some(cfg) = app.phone_config() {
            retarget_serve(cfg.port, proxy_port);
        }
        let router = lam::api::router(app, helper_port).layer(axum::middleware::from_fn(
            move |mut req: axum::extract::Request, next: axum::middleware::Next| {
                let secret = secret.clone();
                async move {
                    if let Ok(value) = axum::http::HeaderValue::from_str(&secret) {
                        req.headers_mut().insert(lam::phone::SERVE_HEADER, value);
                    }
                    next.run(req).await
                }
            },
        ));
        tokio::spawn(async move {
            if let Err(e) = axum::serve(GuardedListener { inner: listener, port: proxy_port }, router).await {
                lam::log(&format!("手機代理結束：{e}"));
            }
        });
        lam::log(&format!("手機代理在埠 {proxy_port}"));
        Ok(())
    }

    fn retarget_serve(https_port: u16, proxy_port: u16) {
        let Some(exe) = tailscale_exe() else {
            lam::log("找不到 tailscale，手機存取要再執行一次 tools\\phone-access.ps1 -Enable");
            return;
        };
        let status = std::process::Command::new(exe)
            .args(["serve", "--bg", &format!("--https={https_port}"), &format!("http://127.0.0.1:{proxy_port}")])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match status {
            Ok(s) if s.success() => lam::log("已把 Tailscale Serve 指向手機代理"),
            Ok(s) => lam::log(&format!(
                "Tailscale Serve 沒有改指向手機代理（結束碼 {:?}），請再執行 tools\\phone-access.ps1 -Enable",
                s.code()
            )),
            Err(e) => lam::log(&format!("無法更新 Tailscale Serve：{e}")),
        }
    }

    fn tailscale_exe() -> Option<std::path::PathBuf> {
        if let Ok(path) = std::env::var("LAM_TAILSCALE") {
            let path = std::path::PathBuf::from(path);
            if path.is_file() {
                return Some(path);
            }
        }
        let default = std::path::PathBuf::from(std::env::var_os("ProgramFiles").unwrap_or_default())
            .join("Tailscale")
            .join("tailscale.exe");
        default.is_file().then_some(default)
    }

    struct GuardedListener {
        inner: tokio::net::TcpListener,
        port: u16,
    }

    impl axum::serve::Listener for GuardedListener {
        type Io = tokio::net::TcpStream;
        type Addr = std::net::SocketAddr;

        async fn accept(&mut self) -> (Self::Io, Self::Addr) {
            loop {
                match self.inner.accept().await {
                    Ok((stream, addr)) => match peer_reject_reason(addr, self.port) {
                        None => return (stream, addr),
                        Some(reason) => lam::log(&format!("擋下一個不是 Tailscale 服務的手機代理連線：{reason}")),
                    },
                    Err(e) => {
                        lam::log(&format!("手機代理接受連線失敗：{e}"));
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                }
            }
        }

        fn local_addr(&self) -> std::io::Result<Self::Addr> {
            self.inner.local_addr()
        }
    }

    /// 代理只聽 127.0.0.1，Serve 也轉到這個 IPv4 位址，所以對方一定是 IPv4。
    /// 用程序快照與服務編號判斷，不 OpenProcess：tailscaled 以 LocalSystem 執行，一般使用者開不了它
    fn peer_reject_reason(peer: std::net::SocketAddr, proxy_port: u16) -> Option<String> {
        if !peer.is_ipv4() {
            return Some("不是 IPv4 連線".into());
        }
        let Some(pid) = peer_pid(peer, proxy_port) else {
            return Some("找不到 TCP 連線".into());
        };
        let procs: Vec<lam::phone::PeerProc> = lam::win::system::processes()
            .into_iter()
            .map(|p| lam::phone::PeerProc { pid: p.pid, parent: p.parent, name: p.name })
            .collect();
        let service_pid = lam::win::system::tailscale_service_pid();
        if service_pid.is_none() {
            static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                lam::log("查不到 Tailscale 服務的程序編號，手機代理改為只核對 tailscaled.exe");
            }
        }
        lam::phone::tailscaled_peer_allowed(pid, &procs, service_pid).err()
    }

    fn peer_pid(peer: std::net::SocketAddr, proxy_port: u16) -> Option<u32> {
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
        };
        use windows_sys::Win32::Networking::WinSock::AF_INET;
        let std::net::IpAddr::V4(ip) = peer.ip() else { return None };
        let mut size = 0u32;
        unsafe {
            GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET as u32, TCP_TABLE_OWNER_PID_ALL, 0);
        }
        let mut buf = vec![0u8; size as usize];
        let rc = unsafe {
            GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET as u32, TCP_TABLE_OWNER_PID_ALL, 0)
        };
        if rc != 0 || buf.len() < 4 {
            return None;
        }
        let count = u32::from_le_bytes(buf[0..4].try_into().ok()?) as usize;
        let row_size = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
        let peer_ip = ip.octets();
        let proxy_ip = [127, 0, 0, 1];
        for i in 0..count {
            let off = 4 + i * row_size;
            if off + row_size > buf.len() {
                break;
            }
            let row = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off).cast::<MIB_TCPROW_OWNER_PID>()) };
            // 對方那一端：本機位址／埠是客戶端，遠端位址／埠是代理
            if lam::phone::tcp_row_is_proxy_peer(
                row.dwLocalAddr,
                row.dwLocalPort,
                row.dwRemoteAddr,
                row.dwRemotePort,
                (peer_ip, peer.port()),
                (proxy_ip, proxy_port),
            ) {
                return Some(row.dwOwningPid);
            }
        }
        None
    }

    fn agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(3)))
            .proxy(None)
            .build()
            .into()
    }

    /// Some(true) = 是我們的助手；Some(false) = 埠被別的程式占用；None = 沒有回應
    fn ours(agent: &ureq::Agent, port: u16) -> Option<bool> {
        let mut res = agent.get(&format!("http://127.0.0.1:{port}/healthz")).call().ok()?;
        let body: Value = res.body_mut().read_json().unwrap_or(Value::Null);
        Some(body.get("app").and_then(Value::as_str) == Some("lol-account-manager"))
    }

    fn open() -> i32 {
        match try_open() {
            Ok(()) => 0,
            Err(e) => {
                error_box(&e);
                1
            }
        }
    }

    fn try_open() -> Result<(), String> {
        lam::set_log_path(lam::data_dir().join("lam.log"));
        let port = lam::port().map_err(|e| format!("埠號設定不對：{e}"))?;
        let agent = agent();
        match ours(&agent, port) {
            Some(true) => {}
            Some(false) => return Err(format!("埠 {port} 被其他程式占用，帳號管理助手無法啟動。")),
            None => {
                let exe = std::env::current_exe().map_err(|e| e.to_string())?;
                Command::new(exe)
                    .arg("serve")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
                    .spawn()
                    .map_err(|e| format!("啟動助手失敗：{e}"))?;
                let up = (0..50).any(|_| {
                    std::thread::sleep(Duration::from_millis(200));
                    ours(&agent, port) == Some(true)
                });
                if !up {
                    return Err(format!("助手沒有在 10 秒內啟動，請看 {}", lam::data_dir().join("lam.log").display()));
                }
            }
        }
        let secret = std::fs::read_to_string(lam::data_dir().join("launcher.secret")).map_err(|e| e.to_string())?;
        let mut res = agent
            .post(&format!("http://127.0.0.1:{port}/internal/bootstrap-code"))
            .header("x-lam-launcher", secret.trim())
            .send_empty()
            .map_err(|e| e.to_string())?;
        let body: Value = res.body_mut().read_json().map_err(|e| e.to_string())?;
        let code = body.get("code").and_then(Value::as_str).ok_or("助手沒有給開啟碼")?;
        open_url(&format!("http://127.0.0.1:{port}/bootstrap?code={code}"))
    }

    fn probe() -> i32 {
        let riot = WinRiot::default();
        let client = match riot.client_state() {
            ClientState::NotRunning => "未執行".to_string(),
            ClientState::Starting => "啟動中".to_string(),
            ClientState::Background => "只剩背景服務（沒有視窗、讀不到登入者）".to_string(),
            ClientState::NeedsLogin => "停在登入畫面".to_string(),
            ClientState::SignedIn(id) => format!(
                "已登入（puuid {} 字、Riot ID {}、區服 {}、登入帳號 {}）",
                id.puuid.len(),
                if id.riot_id.is_some() { "有" } else { "無" },
                if id.region.is_some() { "有" } else { "無" },
                if id.login_name.is_some() { "有" } else { "無" },
            ),
            ClientState::Unknown(e) => format!("讀不到：{e}"),
        };
        println!("Riot Client：{client}");
        let league = match riot.league_state() {
            LeagueState::NotRunning => "未執行".to_string(),
            LeagueState::Phase(p) => format!("phase {p}"),
            LeagueState::Unknown(e) => format!("讀不到：{e}"),
        };
        println!("LoL：{league}");
        println!("其他 Riot 遊戲：{}", riot.other_riot_game().unwrap_or_else(|| "無".into()));
        match riot.ranked_stats() {
            Ok(s) => println!("排位：單雙 {}、彈性 {}", describe(&s.data.solo), describe(&s.data.flex)),
            Err(e) => println!("排位：讀不到（{e}）"),
        }
        match riot.read_session() {
            Ok(Some(b)) => println!("登入狀態檔：存在（{} bytes）", b.len()),
            Ok(None) => println!("登入狀態檔：不存在"),
            Err(e) => println!("登入狀態檔：讀不到（{e}）"),
        }
        println!("Windows Hello：{:?}", hello_available());
        let os = WinOs::default();
        println!("系統閒置：{} 秒，鎖定：{}", os.idle_seconds(), os.session_locked().unwrap_or_else(|| "否".into()));
        0
    }

    fn describe(r: &Result<Option<lam::model::RankValue>, String>) -> String {
        match r {
            Ok(Some(_)) => "有牌位".into(),
            Ok(None) => "未定級".into(),
            Err(e) => format!("錯誤（{e}）"),
        }
    }
}
