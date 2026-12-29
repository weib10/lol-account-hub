//! Adversarial repro tests for review findings on 7d4f0a4.
//! These assert the intended safe behaviour after the adversarial fixes.
//! Synthetic data only. Windows is required (same as the other integration tests).
#![cfg(windows)]

use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::BodyExt;
use lam::app::{App, Deps};
use lam::fakes::{FakeClock, FakeKeystore, FakeOs, FakeRiot, fast_timing, identity};
use lam::platform::LeagueState;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::EncodePublicKey;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const PORT: u16 = 41739;
const T0: i64 = 1_790_000_000_000;
const DAY: i64 = 86_400_000;
const PHONE_HOST: &str = "pc.example.ts.net";
const PHONE_OWNER: &str = "owner@example.com";
const PHONE_ORIGIN: &str = "https://pc.example.ts.net:8443";

struct H {
    app: Arc<App>,
    router: Router,
    riot: Arc<FakeRiot>,
    clock: Arc<FakeClock>,
    dir: tempfile::TempDir,
    token: String,
}

fn deps(dir: &std::path::Path, riot: Arc<FakeRiot>, clock: Arc<FakeClock>) -> Deps {
    Deps {
        riot,
        os: Arc::new(FakeOs::default()),
        keystore: Arc::new(FakeKeystore),
        clock,
        timing: fast_timing(),
        data_dir: dir.to_path_buf(),
    }
}

fn h() -> H {
    let dir = tempfile::tempdir().unwrap();
    let riot = Arc::new(FakeRiot::default());
    let clock = Arc::new(FakeClock(AtomicI64::new(T0)));
    let app = App::new(deps(dir.path(), riot.clone(), clock.clone())).unwrap();
    let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
    let token = app.redeem_bootstrap_code(&code).unwrap();
    let router = lam::api::router(app.clone(), PORT);
    H { app, router, riot, clock, dir, token }
}

fn h_phone() -> H {
    let dir = tempfile::tempdir().unwrap();
    let cfg = json!({ "host": PHONE_HOST, "port": 8443, "owner_login": PHONE_OWNER });
    std::fs::write(dir.path().join("remote.json"), cfg.to_string()).unwrap();
    let riot = Arc::new(FakeRiot::default());
    let clock = Arc::new(FakeClock(AtomicI64::new(T0)));
    let app = App::new(deps(dir.path(), riot.clone(), clock.clone())).unwrap();
    let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
    let token = app.redeem_bootstrap_code(&code).unwrap();
    let router = lam::api::router(app.clone(), PORT);
    H { app, router, riot, clock, dir, token }
}

impl H {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", format!("127.0.0.1:{PORT}"))
            .header("origin", format!("http://127.0.0.1:{PORT}"))
            .header("x-lam", "1")
            .header("cookie", format!("lam_token={}", self.token))
            .header("content-type", "application/json")
            .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
            .unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, v) = self.call(method, path, body).await;
        assert_eq!(status, StatusCode::OK, "{method} {path} -> {v}");
        v
    }

    async fn unlock(&self) {
        self.ok("POST", "/api/unlock", None).await;
    }

    async fn create(&self, body: Value) -> String {
        self.ok("POST", "/api/accounts", Some(body)).await["id"].as_str().unwrap().to_string()
    }

    async fn account(&self, id: &str) -> Value {
        let list = self.ok("GET", "/api/accounts", None).await;
        list.as_array().unwrap().iter().find(|a| a["id"] == id).cloned().expect("account in list")
    }

    async fn linked(&self, nickname: &str, puuid: &str, blob: &[u8]) -> String {
        let riot_id = format!("{nickname}#TW2");
        let id = self.create(json!({ "nickname": nickname, "riot_id": riot_id })).await;
        self.riot.register(blob, identity(puuid, &riot_id));
        self.riot.sign_in_with(blob);
        self.ok("POST", "/api/link", Some(json!({ "account_id": id }))).await;
        id
    }

    async fn wait_job(&self) -> Value {
        for _ in 0..600 {
            let job = self.ok("GET", "/api/job", None).await;
            if ["Done", "Blocked", "Failed", "Cancelled"].contains(&job["stage"].as_str().unwrap_or("")) {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("job did not finish");
    }

    async fn switch(&self, id: &str) -> Value {
        self.ok("POST", "/api/switch", Some(json!({ "account_id": id }))).await;
        self.wait_job().await
    }

    async fn remote(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        session: Option<&str>,
    ) -> (StatusCode, Value, Option<String>) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", format!("{PHONE_HOST}:8443"))
            .header("origin", PHONE_ORIGIN)
            .header("x-lam", "1")
            .header("tailscale-headers-info", "https://tailscale.com/s/serve-headers")
            .header("tailscale-user-login", PHONE_OWNER)
            .header("x-lam-serve", self.app.serve_secret())
            .header("x-forwarded-for", "100.64.0.2")
            .header("x-forwarded-proto", "https")
            .header("content-type", "application/json");
        if let Some(s) = session {
            req = req.header("cookie", format!("lam_m={s}"));
        }
        let res = self
            .router
            .clone()
            .oneshot(req.body(body.map_or(Body::empty(), |b| Body::from(b.to_string()))).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let cookie = res
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .and_then(|kv| kv.strip_prefix("lam_m="))
            .map(str::to_string);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null), cookie)
    }
}

fn stop(router: Router, app: Arc<App>) {
    drop(router);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while Arc::strong_count(&app) > 1 {
        assert!(std::time::Instant::now() < deadline, "background work of the old app did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn restart(h: H) -> H {
    let H { router, app, riot, clock, dir, token: _, .. } = h;
    stop(router, app);
    let app = App::new(deps(dir.path(), riot.clone(), clock.clone())).unwrap();
    let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
    let token = app.redeem_bootstrap_code(&code).unwrap();
    let router = lam::api::router(app.clone(), PORT);
    H { app, router, riot, clock, dir, token }
}

fn persisted_with(game: Value, input: Value) -> Vec<u8> {
    let sections = |v: &Value| -> Vec<Value> {
        v.as_object()
            .unwrap()
            .iter()
            .map(|(s, kv)| {
                let settings: Vec<Value> =
                    kv.as_object().unwrap().iter().map(|(k, v)| json!({ "name": k, "value": v })).collect();
                json!({ "name": s, "settings": settings })
            })
            .collect()
    };
    let body = json!({ "description": "synthetic", "files": [
        { "name": "Game.cfg", "sections": sections(&game) },
        { "name": "Input.ini", "sections": sections(&input) },
    ] });
    [b"\xEF\xBB\xBF".as_slice(), body.to_string().as_bytes()].concat()
}

fn main_file() -> Vec<u8> {
    persisted_with(
        json!({ "General": { "CursorScale": "0.7500", "EnableTargetedAttackMove": "1" }, "Chat": { "Transparency": "0.2" } }),
        json!({ "GameEvents": { "evtCastSpell1": "[a]" } }),
    )
}

fn smurf_file() -> Vec<u8> {
    persisted_with(
        json!({ "General": { "CursorScale": "0.5000", "EnableTargetedAttackMove": "0" }, "Chat": { "Transparency": "0.9" } }),
        json!({ "GameEvents": { "evtCastSpell1": "[q]" } }),
    )
}

fn smurf_lcu() -> lam::platform::LeagueSettings {
    lam::platform::LeagueSettings {
        game: json!({ "General": { "CursorScale": 0.5, "EnableTargetedAttackMove": false, "Untouched": 3 } }),
        input: json!({ "GameEvents": { "evtCastSpell1": "[q]", "evtChat": "[Return]" } }),
    }
}

fn fake_league(h: &H) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("Config")).unwrap();
    let file = dir.path().join("Config").join("PersistedSettings.json");
    h.riot.s().persisted_settings_default = Some(file.clone());
    (dir, file)
}

/// HIGH: assistant stopped, user signs out and back into the same puuid without "stay signed in".
/// Restart still trusts LOGIN_VERIFIED, switch-away overwrites the working saved login.
#[tokio::test]
async fn assistant_down_manual_relogin_must_not_overwrite_a_working_saved_login() {
    let h = h();
    h.unlock().await;
    let a = h.linked("Alpha", "puuid-a", b"blob-a").await;
    let b = h.linked("Beta", "puuid-b", b"blob-b").await;
    assert_eq!(h.switch(&a).await["stage"], "Done");
    // Assistant is gone: it never sees NeedsLogin. User signs in as A again without persist.
    let h = restart(h);
    {
        let mut s = h.riot.s();
        s.running = true;
        s.signed_in = Some(identity("puuid-a", "Alpha#TW2"));
        s.session_file = Some(b"blob-nopersist".to_vec());
        // blob-nopersist is intentionally not registered: it cannot auto-login.
    }
    h.unlock().await;
    h.ok("GET", "/api/status", None).await;
    assert_eq!(h.switch(&b).await["stage"], "Done");
    let job = h.switch(&a).await;
    assert_eq!(job["stage"], "Done", "A's working saved login was replaced: {job}");
    assert_eq!(h.account(&a).await["session"], "Linked");
}

/// MEDIUM: PersistedSettings.json rename failure falls back to a non-atomic overwrite.
/// Holding the file without FILE_SHARE_DELETE makes rename fail on Windows; a safe writer
/// would leave the original bytes and report failure.
#[tokio::test]
async fn apply_must_not_overwrite_persisted_settings_in_place_when_rename_fails() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;

    let h = h();
    h.unlock().await;
    let (_lol, file) = fake_league(&h);
    h.linked("SyntheticMain", "synthetic-main", b"synthetic-main-session").await;
    h.riot.s().league = LeagueState::Phase("Lobby".into());
    std::fs::write(&file, main_file()).unwrap();
    h.ok("POST", "/api/game-settings/capture", None).await;

    h.linked("SyntheticAlt", "synthetic-alt", b"synthetic-alt-session").await;
    h.riot.s().league_settings.insert("synthetic-alt".into(), smurf_lcu());
    std::fs::write(&file, smurf_file()).unwrap();
    let hold =
        std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(&file).unwrap();
    let (status, body) = h.call("POST", "/api/game-settings/apply", None).await;
    drop(hold);
    let after = String::from_utf8_lossy(&std::fs::read(&file).unwrap()).into_owned();
    assert_ne!(status, StatusCode::OK, "rename failed, so apply must not succeed by writing in place: {body}");
    assert!(
        !after.contains("0.7500"),
        "settings file must not receive the captured main-account values when it cannot be replaced atomically"
    );
}

/// MEDIUM: desktop tab tokens never expire server-side (created_at is stored, never checked).
#[tokio::test]
async fn a_desktop_tab_token_must_expire_instead_of_working_forever() {
    let h = h();
    assert_eq!(h.call("GET", "/api/accounts", None).await.0, StatusCode::OK);
    h.clock.advance(401 * DAY);
    let (status, body) = h.call("GET", "/api/accounts", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "token older than the cookie lifetime still worked: {body}");
}

/// MEDIUM: any local process can mint Tailscale Serve headers and open the phone surface.
#[tokio::test]
async fn forged_tailscale_headers_from_a_local_client_must_not_open_the_phone_page() {
    let h = h_phone();
    // Without forged headers the phone page is hidden from local clients.
    let local = Request::builder()
        .method("GET")
        .uri("/m/")
        .header("host", format!("127.0.0.1:{PORT}"))
        .body(Body::empty())
        .unwrap();
    let res = h.router.clone().oneshot(local).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // 偽造 Tailscale 標頭、但不帶代理密鑰：這就是本機程序能做到的全部
    let forged = Request::builder()
        .method("GET")
        .uri("/m/")
        .header("host", format!("{PHONE_HOST}:8443"))
        .header("tailscale-headers-info", "https://tailscale.com/s/serve-headers")
        .header("tailscale-user-login", PHONE_OWNER)
        .header("x-forwarded-for", "100.64.0.2")
        .header("x-forwarded-proto", "https")
        .body(Body::empty())
        .unwrap();
    let res = h.router.clone().oneshot(forged).await.unwrap();
    let status = res.status();
    assert_ne!(status, StatusCode::OK, "forged Serve headers opened /m/: {status}");
    // 帶著代理密鑰的請求仍走得通，真正的 Serve 流程不被這道檢查擋掉
    let (status, body, _) = h.remote("GET", "/m/", None, None).await;
    assert_eq!(status, StatusCode::OK, "authenticated phone proxy request failed: {status} {body}");
}

/// MEDIUM: opgg_url / custom-field URLs with userinfo are stored and later used as hrefs.
#[tokio::test]
async fn opgg_url_with_userinfo_must_be_rejected() {
    let h = h();
    for bad in
        ["https://op.gg:@evil.example/x", "https://user:pass@evil.example/", "https://legit.example:443@evil.example/"]
    {
        let (status, body) =
            h.call("POST", "/api/accounts", Some(json!({ "nickname": "SyntheticUrl", "opgg_url": bad }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} was accepted: {body}");
    }
}

fn auth_data(flags: u8, cred: Option<&[u8]>) -> Vec<u8> {
    let mut ad = Sha256::digest(PHONE_HOST.as_bytes()).to_vec();
    ad.push(flags);
    ad.extend_from_slice(&0u32.to_be_bytes());
    if let Some(cred) = cred {
        ad.extend_from_slice(&[0u8; 16]);
        ad.extend_from_slice(&(cred.len() as u16).to_be_bytes());
        ad.extend_from_slice(cred);
    }
    ad
}

fn client_data(kind: &str, challenge: &str) -> Vec<u8> {
    json!({ "type": kind, "challenge": challenge, "origin": PHONE_ORIGIN }).to_string().into_bytes()
}

struct Phone {
    key: SigningKey,
    credential_id: Vec<u8>,
}

fn registration(p: &Phone, challenge: &str) -> Value {
    json!({
        "credential_id": URL_SAFE_NO_PAD.encode(&p.credential_id),
        "public_key": URL_SAFE_NO_PAD.encode(p.key.verifying_key().to_public_key_der().unwrap().as_bytes()),
        "authenticator_data": URL_SAFE_NO_PAD.encode(auth_data(0x45, Some(&p.credential_id))),
        "client_data_json": URL_SAFE_NO_PAD.encode(client_data("webauthn.create", challenge)),
    })
}

fn sign(p: &Phone, challenge: &str) -> Value {
    let ad = auth_data(0x05, None);
    let cdj = client_data("webauthn.get", challenge);
    let mut msg = ad.clone();
    msg.extend_from_slice(&Sha256::digest(&cdj));
    let sig: Signature = p.key.sign(&msg);
    json!({ "assertion": {
        "credential_id": URL_SAFE_NO_PAD.encode(&p.credential_id),
        "authenticator_data": URL_SAFE_NO_PAD.encode(ad),
        "client_data_json": URL_SAFE_NO_PAD.encode(cdj),
        "signature": URL_SAFE_NO_PAD.encode(sig.to_der().as_bytes()),
    } })
}

async fn pair(h: &H, seed: u8) -> (Phone, String) {
    h.unlock().await;
    let code = h.ok("POST", "/api/phone/pair", None).await["code"].as_str().unwrap().to_string();
    let p = Phone { key: SigningKey::from_slice(&[seed; 32]).unwrap(), credential_id: vec![seed, 1, 2, 3] };
    let (status, opts, _) = h.remote("POST", "/m/api/pair/options", Some(json!({ "code": code })), None).await;
    assert_eq!(status, StatusCode::OK, "{opts}");
    let challenge = opts["challenge"].as_str().unwrap();
    let (status, body, cookie) = h
        .remote(
            "POST",
            "/m/api/pair",
            Some(json!({ "code": code, "name": "測試手機", "credential": registration(&p, challenge) })),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (p, cookie.expect("pairing sets the phone session cookie"))
}

/// LOW: pairing errors distinguish "wrong code" from "no code", so a caller can detect a live window.
#[tokio::test]
async fn pairing_errors_must_not_reveal_whether_a_code_is_live() {
    let h = h_phone();
    let (idle_status, idle, _) = h.remote("POST", "/m/api/pair/options", Some(json!({ "code": "000000" })), None).await;
    h.unlock().await;
    h.ok("POST", "/api/phone/pair", None).await;
    let (live_status, live, _) = h.remote("POST", "/m/api/pair/options", Some(json!({ "code": "000000" })), None).await;
    assert_eq!(idle_status, live_status);
    assert_eq!(idle["error"], live["error"], "idle={idle} live={live}");
}

/// LOW: a new phone session does not invalidate the previous cookie for that device.
#[tokio::test]
async fn a_new_phone_session_must_invalidate_the_previous_cookie() {
    let h = h_phone();
    let (p, first) = pair(&h, 3).await;
    let (status, chal, _) = h.remote("POST", "/m/api/challenge", Some(json!({ "purpose": "session" })), None).await;
    assert_eq!(status, StatusCode::OK, "{chal}");
    let (status, body, second) =
        h.remote("POST", "/m/api/session", Some(sign(&p, chal["challenge"].as_str().unwrap())), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = second.expect("second session cookie");
    assert_ne!(first, second);
    let (status, body, _) = h.remote("GET", "/m/api/accounts", None, Some(&first)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "old phone session still worked: {body}");
}

#[test]
fn puuid_path_segments_reject_separators_and_keep_synthetic_ids() {
    assert!(lam::rank::safe_puuid("puuid-a"));
    assert!(lam::rank::safe_puuid("synthetic-main"));
    for bad in ["../secret", "puuid/a", "puuid?x=1", "", "puuid a", "puuid%2f"] {
        assert!(!lam::rank::safe_puuid(bad), "{bad}");
    }
    assert_eq!(lam::rank::encode_puuid("puuid-a"), "puuid-a");
    assert_eq!(lam::rank::encode_puuid("synthetic-main"), "synthetic-main");
}

#[tokio::test]
async fn startup_removes_a_leftover_serve_secret_file() {
    let dir = tempfile::tempdir().unwrap();
    let leftover = dir.path().join("serve.secret");
    std::fs::write(&leftover, "synthetic-legacy-secret-value-0001").unwrap();
    let riot = Arc::new(FakeRiot::default());
    let clock = Arc::new(FakeClock(AtomicI64::new(T0)));
    let app = App::new(deps(dir.path(), riot, clock)).unwrap();
    assert!(!leftover.exists());
    assert!(!app.serve_secret().is_empty());
    assert!(!dir.path().join("serve.secret").exists());
}

#[test]
fn startup_cleanup_removes_session_write_leftovers() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("RiotGamesPrivateSettings.yaml");
    let leftover = session.with_extension("yaml.lam-tmp");
    std::fs::write(&session, b"keep").unwrap();
    std::fs::write(&leftover, b"partial-session").unwrap();
    lam::win::riot::clean_login_tmp(&session);
    assert!(session.is_file());
    assert!(!leftover.exists());
}
