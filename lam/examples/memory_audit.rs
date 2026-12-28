//! Synthetic, in-process memory audit. Never opens the installed app's data directory.
//! Run: cargo run --release --example memory_audit --offline
//! Measures the real router/SQLite/SSE paths, plus Windows process/DPAPI helpers.
//! This is an accelerated workload, not an idle soak or a browser DOM profiler.
use std::sync::Arc;
use std::sync::atomic::AtomicI64;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use lam::app::{App, Deps};
use lam::fakes::{FakeClock, FakeKeystore, FakeOs, FakeRiot};
use lam::platform::{Keystore, Timing};
use serde_json::json;
use tower::ServiceExt;

#[cfg(windows)]
fn sample(stage: &str) -> (usize, u32) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut memory = PROCESS_MEMORY_COUNTERS_EX::default();
    let mut handles = 0;
    let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    // Both buffers live through the calls; EX shares the documented counters prefix.
    unsafe {
        let process = GetCurrentProcess();
        assert_ne!(K32GetProcessMemoryInfo(process, (&mut memory as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), size), 0);
        assert_ne!(GetProcessHandleCount(process, &mut handles), 0);
    }
    println!(
        "{}",
        json!({"stage": stage, "private_bytes": memory.PrivateUsage, "working_set_bytes": memory.WorkingSetSize, "handles": handles})
    );
    (memory.PrivateUsage, handles)
}

#[cfg(not(windows))]
fn sample(stage: &str) -> (usize, u32) {
    println!("{stage}: native memory sampling requires Windows");
    (0, 0)
}

fn request(path: &str, token: &str) -> Request<Body> {
    Request::builder()
        .uri(path)
        .header("host", "127.0.0.1:41739")
        .header("cookie", format!("lam_token={token}"))
        .body(Body::empty())
        .unwrap()
}

async fn poll(app: &Arc<App>, router: &axum::Router, token: &str, count: usize) {
    for _ in 0..count {
        app.tick();
        lam::rank::game_tick(app);
        for path in ["/api/accounts", "/api/status"] {
            let response = router.clone().oneshot(request(path, token)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let _: serde_json::Value = serde_json::from_slice(&body).unwrap();
        }
        // Closing the response must drop the SSE subscription and its App clone.
        let response = router.clone().oneshot(request("/api/events", token)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        drop(response);
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/memory-audit");
    std::fs::create_dir_all(&root).unwrap();
    let dir = tempfile::tempdir_in(root).unwrap();
    let clock = Arc::new(FakeClock(AtomicI64::new(1_790_000_000_000)));
    let app = App::new(Deps {
        riot: Arc::new(FakeRiot::default()),
        os: Arc::new(FakeOs::default()),
        keystore: Arc::new(FakeKeystore),
        clock: clock.clone(),
        timing: Timing::default(),
        data_dir: dir.path().to_path_buf(),
    })
    .unwrap();
    app.unlock().unwrap();
    for n in 0..2 {
        app.create_account(
            json!({"nickname": format!("synthetic-{n}"), "login_name": format!("synthetic-{n}"), "password": "synthetic-password"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    }
    app.lock();
    let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
    let token = app.redeem_bootstrap_code(&code).unwrap();
    let router = lam::api::router(app.clone(), 41739);
    poll(&app, &router, &token, 100).await;
    let refs = Arc::strong_count(&app);
    let baseline = sample("warmup_100");
    let mut before_last = baseline;
    let mut last = baseline;
    for batch in 1..=3 {
        poll(&app, &router, &token, 1000).await;
        assert_eq!(Arc::strong_count(&app), refs, "SSE/router retains App after close");
        before_last = last;
        last = sample(&format!("poll_batch_{batch}"));
    }
    assert!(last.0.saturating_sub(before_last.0) < 2 * 1024 * 1024, "last 1000 polls retained over 2 MiB");
    assert!(last.1 <= baseline.1 + 4, "polling/SSE handle count grows");

    #[cfg(windows)]
    {
        use lam::win::system::{Dpapi, process_path, processes};
        for _ in 0..100 {
            drop(processes());
            drop(process_path(std::process::id()));
            let sealed = Dpapi.protect(b"synthetic-memory-audit").unwrap();
            assert_eq!(Dpapi.unprotect(&sealed).unwrap(), b"synthetic-memory-audit");
        }
        let baseline = sample("win_helpers_warmup");
        for batch in 1..=3 {
            for _ in 0..1000 {
                drop(processes());
                drop(process_path(std::process::id()));
                let sealed = Dpapi.protect(b"synthetic-memory-audit").unwrap();
                assert_eq!(Dpapi.unprotect(&sealed).unwrap(), b"synthetic-memory-audit");
            }
            let (_, handles) = sample(&format!("win_helpers_batch_{batch}"));
            assert!(handles <= baseline.1 + 4, "Windows helpers leak handles");
        }
    }

    // Each shortcut redemption mints another token. Observe lifetime independently
    // of polling: the browser's 400-day cookie expiry is not server-side expiry.
    let first_token = token;
    sample("before_1000_bootstraps");
    for _ in 0..1000 {
        let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
        drop(app.redeem_bootstrap_code(&code).unwrap());
    }
    sample("after_1000_bootstraps");
    clock.advance(401 * 86_400_000);
    app.tick();
    let db = rusqlite::Connection::open(dir.path().join("accounts.db")).unwrap();
    let tokens: i64 = db.query_row("SELECT COUNT(*) FROM auth_tokens", [], |r| r.get(0)).unwrap();
    println!(
        "{}",
        json!({"stage": "after_401_days", "stored_auth_tokens": tokens, "first_token_still_valid": app.check_token(&first_token)})
    );
    drop(db);
    drop(router);
    assert_eq!(Arc::strong_count(&app), 1, "router/SSE outlives its owner");
    println!("polling_and_handle_checks: PASS");
}
