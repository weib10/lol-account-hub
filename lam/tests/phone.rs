// 手機存取：經 Tailscale Serve 轉進來的請求只能走 /m/ 白名單、只認擁有者，
// 看帳密每次都要一份新的通行金鑰簽章。外部世界換成 fakes，通行金鑰用固定的測試金鑰簽。
use std::sync::Arc;
use std::sync::atomic::AtomicI64;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::BodyExt;
use lam::app::{App, Deps};
use lam::fakes::{FakeClock, FakeKeystore, FakeOs, FakeRiot, fast_timing};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::EncodePublicKey;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const PORT: u16 = 41739;
const T0: i64 = 1_790_000_000_000;
const HOST: &str = "pc.example.ts.net";
const OWNER: &str = "owner@example.com";
const ORIGIN: &str = "https://pc.example.ts.net:8443";

struct H {
    app: Arc<App>,
    clock: Arc<FakeClock>,
    router: Router,
    _dir: tempfile::TempDir,
    pc_token: String,
}

/// `remote`：寫不寫 remote.json（開了手機存取沒有）
fn h_with(remote: bool) -> H {
    let dir = tempfile::tempdir().unwrap();
    if remote {
        let cfg = json!({ "host": HOST, "port": 8443, "owner_login": OWNER });
        std::fs::write(dir.path().join("remote.json"), cfg.to_string()).unwrap();
    }
    let clock = Arc::new(FakeClock(AtomicI64::new(T0)));
    let app = App::new(Deps {
        riot: Arc::new(FakeRiot::default()),
        os: Arc::new(FakeOs::default()),
        keystore: Arc::new(FakeKeystore),
        clock: clock.clone(),
        timing: fast_timing(),
        data_dir: dir.path().to_path_buf(),
    })
    .unwrap();
    let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
    let pc_token = app.redeem_bootstrap_code(&code).unwrap();
    let router = lam::api::router(app.clone(), PORT);
    H { app, clock, router, _dir: dir, pc_token }
}

fn h() -> H {
    h_with(true)
}

struct Reply {
    status: StatusCode,
    body: Value,
    cookie: Option<String>,
}

/// 一支手機：通行金鑰（固定的測試金鑰）與它拿到的工作階段
struct Phone {
    key: SigningKey,
    credential_id: Vec<u8>,
    session: Option<String>,
}

impl H {
    async fn send(&self, req: Request<Body>) -> Reply {
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let cookie = res
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .and_then(|kv| kv.strip_prefix("lam_m="))
            .map(str::to_string);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        Reply { status, body: serde_json::from_slice(&bytes).unwrap_or(Value::Null), cookie }
    }

    /// 電腦管理頁的請求
    async fn pc(&self, method: &str, path: &str, body: Option<Value>) -> Reply {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", format!("127.0.0.1:{PORT}"))
            .header("origin", format!("http://127.0.0.1:{PORT}"))
            .header("x-lam", "1")
            .header("cookie", format!("lam_token={}", self.pc_token))
            .header("content-type", "application/json")
            .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
            .unwrap();
        self.send(req).await
    }

    async fn pc_ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let r = self.pc(method, path, body).await;
        assert_eq!(r.status, StatusCode::OK, "{method} {path} -> {}", r.body);
        r.body
    }

    fn serve_secret(&self) -> String {
        self.app.serve_secret().unwrap_or_default()
    }

    /// 經 Tailscale Serve 與本機代理轉進來的請求（serve 會加的標頭，以及代理補上的密鑰）
    async fn remote(&self, method: &str, path: &str, body: Option<Value>, login: &str, session: Option<&str>) -> Reply {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", format!("{HOST}:8443"))
            .header("origin", ORIGIN)
            .header("x-lam", "1")
            .header("tailscale-headers-info", "https://tailscale.com/s/serve-headers")
            .header("tailscale-user-login", login)
            .header("x-lam-serve", self.serve_secret())
            .header("x-forwarded-for", "100.64.0.2")
            .header("x-forwarded-proto", "https")
            .header("content-type", "application/json");
        if let Some(s) = session {
            req = req.header("cookie", format!("lam_m={s}"));
        }
        self.send(req.body(body.map_or(Body::empty(), |b| Body::from(b.to_string()))).unwrap()).await
    }

    async fn phone(&self, p: &Phone, method: &str, path: &str, body: Option<Value>) -> Reply {
        self.remote(method, path, body, OWNER, p.session.as_deref()).await
    }

    /// 電腦解鎖、產生配對碼，手機用它建立通行金鑰、拿到工作階段
    async fn paired_phone(&self, seed: u8) -> Phone {
        self.pc_ok("POST", "/api/unlock", None).await;
        let code = self.pc_ok("POST", "/api/phone/pair", None).await["code"].as_str().unwrap().to_string();
        let mut p = Phone {
            key: SigningKey::from_slice(&[seed; 32]).unwrap(),
            credential_id: vec![seed, 1, 2, 3],
            session: None,
        };
        let o = self.phone(&p, "POST", "/m/api/pair/options", Some(json!({ "code": code }))).await;
        assert_eq!(o.status, StatusCode::OK, "{}", o.body);
        let r = self.phone(&p, "POST", "/m/api/pair", Some(json!({ "code": code, "name": "測試手機", "credential": registration(&p, o.body["challenge"].as_str().unwrap()) }))).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        p.session = Some(r.cookie.expect("pairing sets the phone session cookie"));
        p
    }

    async fn challenge(&self, p: &Phone, purpose: &str, account: Option<&str>) -> String {
        let body = match account {
            Some(id) => json!({ "purpose": purpose, "account_id": id }),
            None => json!({ "purpose": purpose }),
        };
        let r = self.phone(p, "POST", "/m/api/challenge", Some(body)).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        r.body["challenge"].as_str().unwrap().to_string()
    }

    fn advance(&self, ms: i64) {
        self.clock.0.fetch_add(ms, std::sync::atomic::Ordering::SeqCst);
    }

    async fn create(&self, body: Value) -> String {
        self.pc_ok("POST", "/api/unlock", None).await;
        self.pc_ok("POST", "/api/accounts", Some(body)).await["id"].as_str().unwrap().to_string()
    }
}

fn auth_data(flags: u8, cred: Option<&[u8]>) -> Vec<u8> {
    let mut ad = Sha256::digest(HOST.as_bytes()).to_vec();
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
    json!({ "type": kind, "challenge": challenge, "origin": ORIGIN }).to_string().into_bytes()
}

fn registration(p: &Phone, challenge: &str) -> Value {
    json!({
        "credential_id": URL_SAFE_NO_PAD.encode(&p.credential_id),
        "public_key": URL_SAFE_NO_PAD.encode(p.key.verifying_key().to_public_key_der().unwrap().as_bytes()),
        "authenticator_data": URL_SAFE_NO_PAD.encode(auth_data(0x45, Some(&p.credential_id))),
        "client_data_json": URL_SAFE_NO_PAD.encode(client_data("webauthn.create", challenge)),
    })
}

/// 手機用通行金鑰簽 `challenge`（Face ID 驗過：UP＋UV）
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

#[tokio::test]
async fn forwarded_requests_can_never_reach_the_pc_api_even_with_a_local_host_header() {
    let h = h();
    // serve 會把 Host 原樣轉進來：偽造成本機位址、還帶著電腦的分頁授權，照樣擋
    let req = Request::builder()
        .method("GET")
        .uri("/api/accounts")
        .header("host", format!("127.0.0.1:{PORT}"))
        .header("cookie", format!("lam_token={}", h.pc_token))
        .header("x-forwarded-for", "100.64.0.2")
        .body(Body::empty())
        .unwrap();
    assert_eq!(h.send(req).await.status, StatusCode::FORBIDDEN);
    for path in ["/api/accounts", "/", "/app.js", "/shared.js", "/tokens.css", "/bootstrap?code=x", "/healthz"] {
        assert_eq!(h.remote("GET", path, None, OWNER, None).await.status, StatusCode::FORBIDDEN, "{path}");
    }
    let r = h.remote("POST", "/internal/bootstrap-code", None, OWNER, None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn only_the_owner_on_the_configured_host_gets_the_phone_page_and_only_when_enabled() {
    let h = h();
    assert_eq!(h.remote("GET", "/m/", None, OWNER, None).await.status, StatusCode::OK);
    assert_eq!(h.remote("GET", "/m/", None, "someone-else@example.com", None).await.status, StatusCode::FORBIDDEN);
    let req = Request::builder()
        .uri("/m/")
        .header("host", "other.example.ts.net:8443")
        .header("tailscale-user-login", OWNER)
        .body(Body::empty())
        .unwrap();
    assert_eq!(h.send(req).await.status, StatusCode::FORBIDDEN);
    // 沒有身分標頭（例如標籤裝置）也不行
    let req = Request::builder()
        .uri("/m/")
        .header("host", format!("{HOST}:8443"))
        .header("x-forwarded-for", "100.64.0.9")
        .body(Body::empty())
        .unwrap();
    assert_eq!(h.send(req).await.status, StatusCode::FORBIDDEN);
    // 本機直接開手機頁：沒有用
    assert_eq!(h.pc("GET", "/m/", None).await.status, StatusCode::NOT_FOUND);
    // 沒開手機存取（沒有 remote.json）：全部擋
    let off = h_with(false);
    assert_eq!(off.remote("GET", "/m/", None, OWNER, None).await.status, StatusCode::FORBIDDEN);
    assert_eq!(off.pc("POST", "/api/unlock", None).await.status, StatusCode::OK);
    assert_eq!(off.pc("POST", "/api/phone/pair", None).await.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn phone_api_needs_a_session_and_writes_need_the_phone_origin() {
    let h = h();
    assert_eq!(h.remote("GET", "/m/api/accounts", None, OWNER, None).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(h.remote("GET", "/m/api/accounts", None, OWNER, Some("forged")).await.status, StatusCode::UNAUTHORIZED);
    // 登入用的 challenge 不必有工作階段；看帳密的要
    let open = h.remote("POST", "/m/api/challenge", Some(json!({ "purpose": "session" })), OWNER, None).await;
    assert_eq!(open.status, StatusCode::OK);
    let body = Some(json!({ "purpose": "reveal", "account_id": "x" }));
    assert_eq!(h.remote("POST", "/m/api/challenge", body, OWNER, None).await.status, StatusCode::UNAUTHORIZED);
    let p = h.paired_phone(7).await;
    assert_eq!(h.phone(&p, "GET", "/m/api/accounts", None).await.status, StatusCode::OK);
    let req = Request::builder()
        .method("POST")
        .uri("/m/api/challenge")
        .header("host", format!("{HOST}:8443"))
        .header("origin", "https://evil.example")
        .header("x-lam", "1")
        .header("tailscale-user-login", OWNER)
        .header("x-lam-serve", h.serve_secret())
        .header("cookie", format!("lam_m={}", p.session.as_deref().unwrap()))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "purpose": "session" }).to_string()))
        .unwrap();
    assert_eq!(h.send(req).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn pairing_needs_the_pc_unlocked_and_a_fresh_code_that_dies_after_five_wrong_tries() {
    let h = h();
    assert_eq!(h.pc("POST", "/api/phone/pair", None).await.status, StatusCode::LOCKED);
    h.pc_ok("POST", "/api/unlock", None).await;
    let code = h.pc_ok("POST", "/api/phone/pair", None).await["code"].as_str().unwrap().to_string();
    let wrong = if code == "000000" { "111111" } else { "000000" };
    let p = Phone { key: SigningKey::from_slice(&[3; 32]).unwrap(), credential_id: vec![3], session: None };
    for _ in 0..4 {
        assert_eq!(
            h.phone(&p, "POST", "/m/api/pair/options", Some(json!({ "code": wrong }))).await.status,
            StatusCode::FORBIDDEN
        );
    }
    let last = h.phone(&p, "POST", "/m/api/pair/options", Some(json!({ "code": wrong }))).await;
    assert!(last.body["error"].as_str().unwrap().contains("作廢"), "{}", last.body);
    // 正確的碼也已經作廢
    assert_eq!(
        h.phone(&p, "POST", "/m/api/pair/options", Some(json!({ "code": code }))).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn revealing_returns_the_password_only_for_a_fresh_signature_made_for_that_account() {
    let h = h();
    let a = h
        .create(
            json!({ "nickname": "SyntheticPhoneA", "login_name": "synthetic-login-a", "password": "synthetic-pw-a" }),
        )
        .await;
    let b = h.create(json!({ "nickname": "SyntheticPhoneB", "password": "synthetic-pw-b" })).await;
    let p = h.paired_phone(5).await;
    // 列表不帶密碼，也不帶登入帳號（跟密碼一樣要 Face ID 才看得到）
    let list = h.phone(&p, "GET", "/m/api/accounts", None).await.body;
    assert!(!list.to_string().contains("synthetic-pw-a"));
    assert!(!list.to_string().contains("synthetic-login-a"), "{list}");
    let row = list["accounts"].as_array().unwrap().iter().find(|x| x["id"] == a.as_str()).unwrap();
    assert_eq!((row["has_login_name"].clone(), row["has_password"].clone()), (json!(true), json!(true)));
    // 電腦鎖著也看得到：驗本人的是手機的通行金鑰
    h.pc_ok("POST", "/api/lock", None).await;
    let c = h.challenge(&p, "reveal", Some(&a)).await;
    let signed = sign(&p, &c);
    let r = h.phone(&p, "POST", &format!("/m/api/accounts/{a}/reveal"), Some(signed.clone())).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body, json!({ "login_name": "synthetic-login-a", "password": "synthetic-pw-a" }));
    assert!(!h.app.is_unlocked(), "the phone signature does not unlock the PC");
    // 同一份簽章不能再用一次
    assert_eq!(
        h.phone(&p, "POST", &format!("/m/api/accounts/{a}/reveal"), Some(signed)).await.status,
        StatusCode::FORBIDDEN
    );
    // 為 A 簽的不能拿來看 B
    let c = h.challenge(&p, "reveal", Some(&a)).await;
    assert_eq!(
        h.phone(&p, "POST", &format!("/m/api/accounts/{b}/reveal"), Some(sign(&p, &c))).await.status,
        StatusCode::FORBIDDEN
    );
    // 沒配對過的通行金鑰簽的不算，而且那個 challenge 就此作廢（不能換個簽章再試）
    let stranger =
        Phone { key: SigningKey::from_slice(&[9; 32]).unwrap(), credential_id: vec![9], session: p.session.clone() };
    let c = h.challenge(&p, "reveal", Some(&a)).await;
    assert_eq!(
        h.phone(&p, "POST", &format!("/m/api/accounts/{a}/reveal"), Some(sign(&stranger, &c))).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.phone(&p, "POST", &format!("/m/api/accounts/{a}/reveal"), Some(sign(&p, &c))).await.status,
        StatusCode::FORBIDDEN
    );
    // challenge 一分鐘就過期
    let c = h.challenge(&p, "reveal", Some(&a)).await;
    h.advance(61_000);
    assert_eq!(
        h.phone(&p, "POST", &format!("/m/api/accounts/{a}/reveal"), Some(sign(&p, &c))).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn the_phone_can_edit_notes_and_custom_fields_but_nothing_else() {
    let h = h();
    let a = h.create(json!({ "nickname": "SyntheticEdit" })).await;
    let field =
        h.pc_ok("POST", "/api/fields", Some(json!({ "name": "欄位甲" }))).await["id"].as_i64().unwrap().to_string();
    let p = h.paired_phone(4).await;
    let path = format!("/m/api/accounts/{a}");
    let r = h
        .phone(
            &p,
            "PATCH",
            &path,
            Some(json!({ "notes": "手機寫的", "custom_fields": { &field: "值" }, "expect": { "notes": "" } })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["notes"], "手機寫的");
    assert_eq!(r.body["custom_fields"][&field], "值");
    for patch in [json!({ "nickname": "x" }), json!({ "lock_reason": "x" }), json!({ "group_id": 1 })] {
        assert_eq!(h.phone(&p, "PATCH", &path, Some(patch.clone())).await.status, StatusCode::BAD_REQUEST, "{patch}");
    }
    // 別處改過就不蓋掉
    let stale = h.phone(&p, "PATCH", &path, Some(json!({ "notes": "舊草稿", "expect": { "notes": "" } }))).await;
    assert_eq!(stale.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn the_phone_is_told_that_an_account_is_locked_but_not_why() {
    let h = h();
    let locked = h.create(json!({ "nickname": "SyntheticLocked" })).await;
    let bare = h.create(json!({ "nickname": "SyntheticLockedNoReason" })).await;
    let open = h.create(json!({ "nickname": "SyntheticOpen" })).await;
    h.pc_ok("PATCH", &format!("/api/accounts/{locked}"), Some(json!({ "lock_reason": "synthetic-lock-reason" }))).await;
    // 電腦上鎖定可以不填原因：空字串也是鎖著
    h.pc_ok("PATCH", &format!("/api/accounts/{bare}"), Some(json!({ "lock_reason": "" }))).await;
    let p = h.paired_phone(9).await;
    let list = h.phone(&p, "GET", "/m/api/accounts", None).await.body;
    let row = |id: &str| list["accounts"].as_array().unwrap().iter().find(|x| x["id"] == id).unwrap();
    assert_eq!(row(&locked)["locked"], json!(true));
    assert_eq!(row(&bare)["locked"], json!(true));
    assert_eq!(row(&open)["locked"], json!(false));
    assert!(!list.to_string().contains("lock_reason"), "{list}");
    assert!(!list.to_string().contains("synthetic-lock-reason"), "{list}");
    // 手機改備註拿回來的那一筆也一樣：有 locked、沒有原因
    let path = format!("/m/api/accounts/{locked}");
    let saved = h.phone(&p, "PATCH", &path, Some(json!({ "notes": "手機寫的" }))).await;
    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    assert_eq!(saved.body["locked"], json!(true));
    assert!(!saved.body.to_string().contains("lock_reason"), "{}", saved.body);
}

/// 手機只能看清單、看帳密、改備註與自訂欄位：沒有改狀態的路由，也不發其他用途的 challenge
#[tokio::test]
async fn the_phone_cannot_change_an_accounts_state() {
    let h = h();
    let a = h.create(json!({ "nickname": "SyntheticKept", "password": "synthetic-pw-kept" })).await;
    let p = h.paired_phone(6).await;
    let body = Some(json!({ "purpose": "transfer", "account_id": a }));
    assert_eq!(h.phone(&p, "POST", "/m/api/challenge", body).await.status, StatusCode::BAD_REQUEST);
    let c = h.challenge(&p, "reveal", Some(&a)).await;
    let r = h.phone(&p, "POST", &format!("/m/api/accounts/{a}/transfer"), Some(sign(&p, &c))).await;
    assert_ne!(r.status, StatusCode::OK, "{}", r.body);
    let pc = h.pc_ok("GET", "/api/accounts", None).await;
    let row = pc.as_array().unwrap().iter().find(|x| x["id"] == a.as_str()).unwrap().clone();
    assert_eq!((row["lifecycle"].clone(), row["has_password"].clone()), (json!("Active"), json!(true)));
}

#[tokio::test]
async fn removing_a_phone_on_the_pc_ends_its_session_and_its_passkey_stops_working() {
    let h = h();
    let p = h.paired_phone(8).await;
    let devices = h.pc_ok("GET", "/api/phone/devices", None).await;
    assert_eq!(devices.as_array().unwrap().len(), 1);
    assert_eq!(devices[0]["name"], "測試手機");
    assert!(devices[0].get("public_key").is_none());
    let id = devices[0]["id"].as_str().unwrap();
    h.pc_ok("DELETE", &format!("/api/phone/devices/{id}"), None).await;
    assert_eq!(h.phone(&p, "GET", "/m/api/accounts", None).await.status, StatusCode::UNAUTHORIZED);
    let c = h.challenge(&p, "session", None).await;
    assert_eq!(h.phone(&p, "POST", "/m/api/session", Some(sign(&p, &c))).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_passkey_login_gives_a_session_that_expires_after_twelve_hours() {
    let h = h();
    let mut p = h.paired_phone(2).await;
    p.session = None;
    let c = h.challenge(&p, "session", None).await;
    let r = h.phone(&p, "POST", "/m/api/session", Some(sign(&p, &c))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    p.session = r.cookie;
    assert_eq!(h.phone(&p, "GET", "/m/api/accounts", None).await.status, StatusCode::OK);
    h.advance(12 * 3600 * 1000);
    assert_eq!(h.phone(&p, "GET", "/m/api/accounts", None).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_pairing_code_pairs_only_one_phone() {
    let h = h();
    h.pc_ok("POST", "/api/unlock", None).await;
    let code = h.pc_ok("POST", "/api/phone/pair", None).await["code"].as_str().unwrap().to_string();
    let p1 = Phone { key: SigningKey::from_slice(&[11; 32]).unwrap(), credential_id: vec![11], session: None };
    let p2 = Phone { key: SigningKey::from_slice(&[12; 32]).unwrap(), credential_id: vec![12], session: None };
    // 兩支手機都先拿到配對用的 challenge，第一支配對完，第二支就不行
    let options = Some(json!({ "code": code }));
    let c1 = h.phone(&p1, "POST", "/m/api/pair/options", options.clone()).await.body["challenge"]
        .as_str()
        .unwrap()
        .to_string();
    let c2 = h.phone(&p2, "POST", "/m/api/pair/options", options).await.body["challenge"].as_str().unwrap().to_string();
    let r1 =
        h.phone(&p1, "POST", "/m/api/pair", Some(json!({ "code": code, "credential": registration(&p1, &c1) }))).await;
    assert_eq!(r1.status, StatusCode::OK, "{}", r1.body);
    let r2 =
        h.phone(&p2, "POST", "/m/api/pair", Some(json!({ "code": code, "credential": registration(&p2, &c2) }))).await;
    assert_eq!(r2.status, StatusCode::FORBIDDEN, "{}", r2.body);
    assert_eq!(h.pc_ok("GET", "/api/phone/devices", None).await.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn the_phone_cannot_use_expect_to_guess_fields_it_is_not_shown() {
    let h = h();
    let a = h.create(json!({ "nickname": "SyntheticGuess", "login_name": "synthetic-login" })).await;
    let p = h.paired_phone(13).await;
    let path = format!("/m/api/accounts/{a}");
    for expect in [json!({ "login_name": "synthetic-login" }), json!({ "lock_reason": null }), json!("notes")] {
        let r = h.phone(&p, "PATCH", &path, Some(json!({ "notes": "", "expect": expect.clone() }))).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{expect} -> {}", r.body);
    }
}

#[tokio::test]
async fn a_failed_pairing_keeps_the_code_for_a_retry() {
    let h = h();
    let p = h.paired_phone(14).await;
    let code = h.pc_ok("POST", "/api/phone/pair", None).await["code"].as_str().unwrap().to_string();
    // 同一支手機再配對一次：已經配對過，配對碼不作廢
    let c = h.phone(&p, "POST", "/m/api/pair/options", Some(json!({ "code": code }))).await.body["challenge"]
        .as_str()
        .unwrap()
        .to_string();
    let again =
        h.phone(&p, "POST", "/m/api/pair", Some(json!({ "code": code, "credential": registration(&p, &c) }))).await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.body);
    let other = Phone { key: SigningKey::from_slice(&[15; 32]).unwrap(), credential_id: vec![15], session: None };
    let c = h.phone(&other, "POST", "/m/api/pair/options", Some(json!({ "code": code }))).await.body["challenge"]
        .as_str()
        .unwrap()
        .to_string();
    let r = h
        .phone(&other, "POST", "/m/api/pair", Some(json!({ "code": code, "credential": registration(&other, &c) })))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(h.pc_ok("GET", "/api/phone/devices", None).await.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn turning_phone_access_off_takes_effect_on_the_next_request() {
    let h = h();
    let p = h.paired_phone(16).await;
    assert_eq!(h.phone(&p, "GET", "/m/api/accounts", None).await.status, StatusCode::OK);
    std::fs::remove_file(h._dir.path().join("remote.json")).unwrap();
    assert_eq!(h.phone(&p, "GET", "/m/api/accounts", None).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_remote_json_that_is_briefly_unreadable_does_not_turn_phone_access_off() {
    use std::os::windows::fs::OpenOptionsExt;
    let h = h();
    let p = h.paired_phone(17).await;
    // 檔案剛被重寫（大小變了），下一個請求要重讀時，別的程式正獨佔開著它（防毒掃描、寫入中）：這次讀不了
    let path = h._dir.path().join("remote.json");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        format!(
            "{text}
"
        ),
    )
    .unwrap();
    {
        let _locked = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        assert_eq!(h.phone(&p, "GET", "/m/api/accounts", None).await.status, StatusCode::FORBIDDEN);
    }
    // 檔案沒改過，放開之後下一個請求就讀得到
    assert_eq!(h.phone(&p, "GET", "/m/api/accounts", None).await.status, StatusCode::OK);
}

#[tokio::test]
async fn shared_js_and_tokens_css_follow_local_vs_remote_route_isolation() {
    let h = h();
    for (local_path, remote_path, content_type) in [
        ("/shared.js", "/m/shared.js", "text/javascript; charset=utf-8"),
        ("/tokens.css", "/m/tokens.css", "text/css; charset=utf-8"),
        // 牌位徽章：手機卡片上的單雙、彈性徽章
        ("/crests/gold.svg", "/m/crests/gold.svg", "image/svg+xml"),
    ] {
        // 遠端只能走 /m/*
        assert_eq!(h.remote("GET", local_path, None, OWNER, None).await.status, StatusCode::FORBIDDEN, "{local_path}");
        // 本機不開 /m/*
        assert_eq!(h.pc("GET", remote_path, None).await.status, StatusCode::NOT_FOUND, "{remote_path}");

        let local_req =
            Request::builder().uri(local_path).header("host", format!("127.0.0.1:{PORT}")).body(Body::empty()).unwrap();
        let local_res = h.router.clone().oneshot(local_req).await.unwrap();
        assert_eq!(local_res.status(), StatusCode::OK, "{local_path}");
        assert_eq!(local_res.headers()["content-type"], content_type, "{local_path}");
        let local_bytes = local_res.into_body().collect().await.unwrap().to_bytes();

        let remote_req = Request::builder()
            .uri(remote_path)
            .header("host", format!("{HOST}:8443"))
            .header("tailscale-user-login", OWNER)
            .header("x-lam-serve", h.serve_secret())
            .body(Body::empty())
            .unwrap();
        let remote_res = h.router.clone().oneshot(remote_req).await.unwrap();
        assert_eq!(remote_res.status(), StatusCode::OK, "{remote_path}");
        assert_eq!(remote_res.headers()["content-type"], content_type, "{remote_path}");
        let remote_bytes = remote_res.into_body().collect().await.unwrap().to_bytes();

        assert_eq!(remote_bytes, local_bytes, "{remote_path} must match {local_path}");
    }
    // 手機的徽章路由跟電腦版一樣只認表上的牌位
    assert_eq!(h.remote("GET", "/m/crests/wood.svg", None, OWNER, None).await.status, StatusCode::NOT_FOUND);
}
