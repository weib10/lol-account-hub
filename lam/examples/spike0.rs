// 切帳機制的實驗（單帳號版）：用目前登入的帳號驗證「清掉登入狀態 → 停在登入畫面；還原 → 自動登回同一個身分」。
// 不輸入任何密碼；登入狀態檔先以 DPAPI 備份，任何一步失敗都會把原檔寫回去再啟動客戶端。
//   cargo run --example spike0 -- <備份資料夾>
// 只印階段、耗時與身分是否相符，不印任何帳號資料。
#[cfg(windows)]
fn main() {
    use std::time::{Duration, Instant};

    use lam::platform::{BLOCKING_PHASES, ClientState, Keystore, LeagueState, RiotPlatform};
    use lam::win::riot::WinRiot;
    use lam::win::system::Dpapi;

    let dir = std::path::PathBuf::from(std::env::args().nth(1).expect("用法：spike0 <備份資料夾>"));
    let riot = WinRiot::default();

    let ClientState::SignedIn(before) = riot.client_state() else {
        println!("中止：Riot Client 目前沒有已登入的帳號");
        std::process::exit(1);
    };
    if let LeagueState::Phase(p) = riot.league_state()
        && BLOCKING_PHASES.contains(&p.as_str())
    {
        println!("中止：LoL 正在 {p}");
        std::process::exit(1);
    }
    let blob = riot.read_session().unwrap().expect("登入狀態檔不存在");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("session-backup.dpapi"), Dpapi.protect(&blob).unwrap()).unwrap();
    println!("1. 已備份登入狀態檔（{} bytes，DPAPI 加密）", blob.len());

    let wait = |want: &dyn Fn(&ClientState) -> bool, secs: u64| -> Option<(ClientState, Duration)> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(secs) {
            let s = riot.client_state();
            if want(&s) {
                return Some((s, start.elapsed()));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        None
    };
    let restore_and_exit = |why: &str| -> ! {
        println!("失敗：{why}；寫回原本的登入狀態檔並重新啟動");
        let _ = riot.shutdown(Duration::from_secs(10));
        riot.write_session(Some(&blob)).unwrap();
        let _ = riot.launch_league();
        std::process::exit(1);
    };

    // 負對照：清掉之後必須停在登入畫面，否則「還原成功」沒有意義
    riot.shutdown(Duration::from_secs(10)).unwrap_or_else(|e| restore_and_exit(&e));
    riot.write_session(None).unwrap_or_else(|e| restore_and_exit(&e));
    riot.launch_league().unwrap_or_else(|e| restore_and_exit(&e));
    match wait(&|s| matches!(s, ClientState::NeedsLogin | ClientState::SignedIn(_)), 90) {
        Some((ClientState::NeedsLogin, t)) => {
            println!("2. 清掉登入狀態後：停在登入畫面（{:.1} 秒）✅", t.as_secs_f32())
        }
        Some((_, _)) => restore_and_exit("清掉登入狀態後竟然還是登入的（負對照不成立）"),
        None => restore_and_exit("90 秒內客戶端沒有到登入畫面"),
    }

    // 還原：寫回原檔，必須自動登回同一個 puuid
    riot.shutdown(Duration::from_secs(10)).unwrap_or_else(|e| restore_and_exit(&e));
    riot.write_session(Some(&blob)).unwrap_or_else(|e| restore_and_exit(&e));
    riot.launch_league().unwrap_or_else(|e| restore_and_exit(&e));
    match wait(&|s| matches!(s, ClientState::NeedsLogin | ClientState::SignedIn(_)), 90) {
        Some((ClientState::SignedIn(after), t)) => {
            let same = after.puuid == before.puuid;
            println!(
                "3. 還原後：自動登入（{:.1} 秒），puuid 與原本{} {}",
                t.as_secs_f32(),
                if same { "相符" } else { "不符" },
                if same { "✅" } else { "❌" }
            );
            let rotated = riot.read_session().ok().flatten().is_some_and(|b| b != blob);
            println!("4. 登入後登入狀態檔{}（規格要求切完重新保存）", if rotated { "有更新" } else { "沒變" });
            std::process::exit(if same { 0 } else { 1 });
        }
        Some((_, _)) => restore_and_exit("還原後停在登入畫面"),
        None => restore_and_exit("90 秒內沒有登入"),
    }
}

#[cfg(not(windows))]
fn main() {}
