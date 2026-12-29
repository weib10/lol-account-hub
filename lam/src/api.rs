// 本機 HTTP API 與網頁。安全規則集中在 guard：
// Host 必須是本機位址（擋 DNS rebinding）、/api 要 cookie、寫入要 Origin 完全相符並帶 X-LAM 標頭。
// 經 Tailscale Serve 轉進來的請求（帶轉送標頭）一律當遠端，只能走 /m/ 的手機白名單（見 `remote_guard`）。
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;

use crate::app::{App, AppError, AppResult, ErrorKind};
use crate::phone::{Assertion, Purpose, Registration, SESSION_COOKIE, SESSION_TTL_MS};

pub const COOKIE: &str = "lam_token";
/// 瀏覽器允許的最長 cookie 壽命（400 天）；伺服器端也用同一個期限，過期的分頁要重新用捷徑開啟
pub const COOKIE_MAX_AGE: u32 = 400 * 24 * 3600;

#[derive(Clone)]
struct Ctx {
    app: Arc<App>,
    port: u16,
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = match self.kind {
            ErrorKind::BadRequest => StatusCode::BAD_REQUEST,
            ErrorKind::NotFound => StatusCode::NOT_FOUND,
            ErrorKind::Conflict | ErrorKind::Stale | ErrorKind::Confirm { .. } => StatusCode::CONFLICT,
            ErrorKind::Locked => StatusCode::LOCKED,
            ErrorKind::Forbidden => StatusCode::FORBIDDEN,
            ErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            crate::log(&format!("內部錯誤：{}", self.message));
        }
        if self.kind == ErrorKind::Stale {
            return (status, axum::Json(json!({ "error": self.message, "stale": true }))).into_response();
        }
        if let ErrorKind::Confirm { kind, token } = &self.kind {
            let body = json!({ "error": self.message, "confirm": { "kind": kind, "token": token } });
            return (status, axum::Json(body)).into_response();
        }
        (status, axum::Json(json!({ "error": self.message }))).into_response()
    }
}

/// 跟 axum::Json 一樣，但格式不對時回 400 和一般的 `{"error": …}`，不是 422 純文字（畫面只會顯示「錯誤 422」）。
struct Json<T>(T);

impl<S, T> axum::extract::FromRequest<S> for Json<T>
where
    axum::Json<T>: axum::extract::FromRequest<S, Rejection = axum::extract::rejection::JsonRejection>,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match axum::Json::<T>::from_request(req, state).await {
            Ok(axum::Json(v)) => Ok(Json(v)),
            Err(e) => {
                // 只記是哪一類錯：serde 的錯誤原文會帶出送來的值（使用者輸入的內容不進日誌，規格 v1.4）
                use axum::extract::rejection::JsonRejection as R;
                let kind = match &e {
                    R::JsonDataError(_) => "欄位型別或內容不對",
                    R::JsonSyntaxError(_) => "不是正確的 JSON",
                    R::MissingJsonContentType(_) => "沒有標成 JSON",
                    R::BytesRejection(_) => "讀不到內容",
                    _ => "其他",
                };
                crate::log(&format!("請求格式不對（{kind}）"));
                Err(reject(StatusCode::BAD_REQUEST, "送出的資料格式不對（例如數字太大或不是數字），請檢查後再試"))
            }
        }
    }
}

fn reject(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(json!({ "error": message }))).into_response()
}

/// App 的方法都是同步的（SQLite、Riot 本機 API、Windows Hello），一律丟到 blocking 執行緒。
async fn blocking<T, F>(f: F) -> Response
where
    F: FnOnce() -> AppResult<T> + Send + 'static,
    T: serde::Serialize + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => axum::Json(v).into_response(),
        Ok(Err(e)) => e.into_response(),
        Err(_) => reject(StatusCode::INTERNAL_SERVER_ERROR, "內部錯誤"),
    }
}

fn cookie_named(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|kv| {
        let (k, v) = kv.trim().split_once('=')?;
        (k == name).then(|| v.to_string())
    })
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    cookie_named(headers, COOKIE)
}

/// 經 Tailscale Serve（或任何反向代理）轉進來的請求。serve 一定加 `Tailscale-Headers-Info`、`X-Forwarded-*`，
/// 還會把用戶端偽造的同名標頭換成真的；Host 卻原樣轉進來，所以不能用 Host 判斷（實測過）。
/// 本機程序自己加這些標頭只會拿到更少的權限
fn forwarded(headers: &HeaderMap) -> bool {
    headers.keys().any(|k| {
        let k = k.as_str();
        k.starts_with("tailscale-") || k.starts_with("x-forwarded-") || k == "forwarded"
    })
}

fn is_phone_path(path: &str) -> bool {
    path == "/m" || path.starts_with("/m/")
}

/// 手機不必先有工作階段就能打的路徑：配對、拿 challenge、換工作階段
const PHONE_OPEN: [&str; 4] = ["/m/api/pair/options", "/m/api/pair", "/m/api/challenge", "/m/api/session"];

/// 遠端請求：要開了手機存取（remote.json）、Host 是這台電腦的 Tailscale 名稱、是擁有者的 Tailscale 帳號，
/// 只能走 /m/；寫入要 Origin 是手機頁、帶 X-LAM；/m/api 除了 `PHONE_OPEN` 都要手機工作階段
async fn remote_guard(ctx: &Ctx, req: Request, next: Next) -> Response {
    let app = ctx.app.clone();
    let Ok(Some(cfg)) = tokio::task::spawn_blocking(move || app.phone_config()).await else {
        return reject(StatusCode::FORBIDDEN, "這台電腦沒有開啟手機存取");
    };
    let headers = req.headers();
    let text = |name| headers.get(name).and_then(|v: &HeaderValue| v.to_str().ok()).unwrap_or("");
    if text(header::HOST.as_str()) != cfg.host_header() {
        return reject(StatusCode::FORBIDDEN, "Host 不符");
    }
    if !text("tailscale-user-login").eq_ignore_ascii_case(&cfg.owner_login) {
        crate::log("擋下一個不是擁有者 Tailscale 帳號的手機連線");
        return reject(StatusCode::FORBIDDEN, "只有這台電腦的擁有者能用手機存取");
    }
    // Tailscale Serve 不能自訂標頭，本機程序卻能偽造 Tailscale-*。只有助手自己的代理會加上這個密鑰
    let given = text(crate::phone::SERVE_HEADER).to_string();
    let dir = ctx.app.data_dir().to_path_buf();
    let secret_ok = tokio::task::spawn_blocking(move || crate::phone::serve_secret_matches(&dir, &given)).await.unwrap_or(false);
    if !secret_ok {
        crate::log("擋下一個沒有 Serve 代理密鑰的遠端請求");
        return reject(StatusCode::FORBIDDEN, "手機存取只能經由本機的 Tailscale 代理");
    }
    let path = req.uri().path().to_string();
    if !is_phone_path(&path) {
        return reject(StatusCode::FORBIDDEN, "手機只能使用手機頁");
    }
    if !matches!(*req.method(), Method::GET | Method::HEAD)
        && (text(header::ORIGIN.as_str()) != cfg.origin() || text("x-lam") != "1")
    {
        return reject(StatusCode::FORBIDDEN, "請求來源不符");
    }
    if path.starts_with("/m/api/")
        && !PHONE_OPEN.contains(&path.as_str())
        && let Some(res) = phone_session_rejection(ctx, headers).await
    {
        return res;
    }
    next.run(req).await
}

/// 要有還有效的手機工作階段，沒有就回擋下的回應：沒登入回 401（手機頁回到 Face ID 登入）；
/// 資料庫讀不了回 500，不當成沒登入
async fn phone_session_rejection(ctx: &Ctx, headers: &HeaderMap) -> Option<Response> {
    let Some(token) = cookie_named(headers, SESSION_COOKIE) else {
        return Some(reject(StatusCode::UNAUTHORIZED, "請先用 Face ID 登入"));
    };
    let app = ctx.app.clone();
    match tokio::task::spawn_blocking(move || app.phone_check_session(&token)).await {
        Ok(Ok(true)) => None,
        Ok(Ok(false)) => Some(reject(StatusCode::UNAUTHORIZED, "請先用 Face ID 登入")),
        Ok(Err(e)) => Some(e.into_response()),
        Err(_) => Some(reject(StatusCode::INTERNAL_SERVER_ERROR, "內部錯誤")),
    }
}

fn allowed_hosts(port: u16) -> [String; 2] {
    [format!("127.0.0.1:{port}"), format!("localhost:{port}")]
}

async fn guard(State(ctx): State<Ctx>, req: Request, next: Next) -> Response {
    if forwarded(req.headers()) {
        return remote_guard(&ctx, req, next).await;
    }
    // 手機頁只給經 Tailscale 來的請求（通行金鑰綁 Tailscale 的名稱，本機開了也用不了）
    if is_phone_path(req.uri().path()) {
        return reject(StatusCode::NOT_FOUND, "手機頁只能從手機經 Tailscale 開啟");
    }
    let headers = req.headers();
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !allowed_hosts(ctx.port).iter().any(|h| h == host) {
        return reject(StatusCode::FORBIDDEN, "Host 不符");
    }
    let path = req.uri().path();
    let is_write = !matches!(*req.method(), Method::GET | Method::HEAD);
    if is_write && !path.starts_with("/internal/") {
        let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()).unwrap_or("");
        let origin_ok = allowed_hosts(ctx.port).iter().any(|h| origin == format!("http://{h}"));
        let marker_ok = headers.get("x-lam").and_then(|v| v.to_str().ok()) == Some("1");
        if !origin_ok || !marker_ok {
            return reject(StatusCode::FORBIDDEN, "請求來源不符");
        }
    }
    if path.starts_with("/api/") {
        let ok = match cookie_token(headers) {
            Some(t) => {
                let app = ctx.app.clone();
                tokio::task::spawn_blocking(move || app.check_token(&t)).await.unwrap_or(false)
            }
            None => false,
        };
        if !ok {
            return reject(StatusCode::UNAUTHORIZED, "尚未授權：請用「開啟帳號管理」捷徑開啟一次");
        }
    }
    next.run(req).await
}

/// 管理頁只用自己的檔案（app.js、shared.js、style.css、tokens.css、字體、徽章、圖示、/api 與 SSE），不載入外部資源、不內嵌 script／style。
const CSP: &str = "default-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// 所有回應（含 guard 擋下的）都帶的防禦標頭：不能被別的網站嵌進 iframe、不猜內容型別、不帶 referrer；
/// /api 與授權相關的回應不讓瀏覽器快取（帳號清單、狀態不留在磁碟快取裡）。
async fn security_headers(req: Request, next: Next) -> Response {
    let no_store = ["/api/", "/bootstrap", "/internal/", "/m/api/"].iter().any(|p| req.uri().path().starts_with(p));
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if no_store {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    res
}

pub fn router(app: Arc<App>, port: u16) -> Router {
    let ctx = Ctx { app, port };
    Router::new()
        .route(
            "/",
            get(|| async { asset("index.html", "text/html; charset=utf-8", include_str!("../web/index.html")) }),
        )
        .route(
            "/app.js",
            get(|| async { asset("app.js", "text/javascript; charset=utf-8", include_str!("../web/app.js")) }),
        )
        .route(
            "/shared.js",
            get(|| async { asset("shared.js", "text/javascript; charset=utf-8", include_str!("../web/shared.js")) }),
        )
        .route(
            "/style.css",
            get(|| async { asset("style.css", "text/css; charset=utf-8", include_str!("../web/style.css")) }),
        )
        .route(
            "/tokens.css",
            get(|| async { asset("tokens.css", "text/css; charset=utf-8", include_str!("../web/tokens.css")) }),
        )
        .route("/favicon.ico", get(favicon))
        .route("/fonts/InterVariable.woff2", get(inter_font))
        .route("/crests/{file}", get(crest))
        .route("/healthz", get(healthz))
        .route("/bootstrap", get(bootstrap))
        .route("/internal/bootstrap-code", post(bootstrap_code))
        .route("/api/status", get(status))
        .route("/api/accounts", get(list).post(create))
        .route("/api/accounts/{id}", axum::routing::patch(update).delete(delete))
        .route("/api/accounts/{id}/password", put(set_password))
        .route("/api/accounts/{id}/lifecycle", post(lifecycle))
        .route("/api/accounts/{id}/copy", post(copy))
        .route("/api/groups", get(groups).post(create_group))
        .route("/api/groups/{id}", axum::routing::patch(rename_group).delete(delete_group))
        .route("/api/fields", get(fields).post(create_field))
        .route("/api/fields/order", put(reorder_fields))
        .route("/api/fields/{id}", axum::routing::patch(rename_field).delete(delete_field))
        .route("/api/switch", post(switch))
        .route("/api/settings", put(settings))
        .route("/api/settings/idle-lock", put(set_idle_lock))
        .route("/api/job", get(job).delete(cancel_job))
        .route("/api/link", post(link))
        .route("/api/accounts/from-riot", post(add_from_riot))
        .route("/api/sync", post(sync))
        .route("/api/league/show", post(show_league))
        .route("/api/unlock", post(unlock))
        .route("/api/lock", post(lock))
        .route("/api/import/preview", post(import_preview))
        .route("/api/import", post(import))
        .route("/api/backups", get(backups))
        .route("/api/backups/{name}", axum::routing::delete(delete_backup))
        .route("/api/backups/{name}/preview", get(restore_preview))
        .route("/api/backups/{name}/restore", post(restore))
        .route("/api/game-settings", axum::routing::delete(clear_game_settings))
        .route("/api/game-settings/location", get(game_settings_location).put(set_game_settings_location))
        .route("/api/game-settings/capture", post(capture_game_settings))
        .route("/api/game-settings/apply", post(apply_game_settings))
        .route("/api/game-settings/restore", post(restore_game_settings))
        .route("/api/game-settings/differences", get(game_settings_differences))
        .route("/api/game-settings/reminder", axum::routing::delete(dismiss_game_settings_reminder))
        .route("/api/events", get(events))
        .route("/api/phone/pair", post(phone_pair_code))
        .route("/api/phone/devices", get(phone_devices))
        .route("/api/phone/devices/{id}", axum::routing::delete(phone_remove_device))
        .route("/m", get(|| async { (StatusCode::SEE_OTHER, [(header::LOCATION, "/m/")]).into_response() }))
        .route("/m/", get(|| async { asset("m.html", "text/html; charset=utf-8", include_str!("../web/m.html")) }))
        .route(
            "/m/m.js",
            get(|| async { asset("m.js", "text/javascript; charset=utf-8", include_str!("../web/m.js")) }),
        )
        .route(
            "/m/shared.js",
            get(|| async { asset("shared.js", "text/javascript; charset=utf-8", include_str!("../web/shared.js")) }),
        )
        .route("/m/m.css", get(|| async { asset("m.css", "text/css; charset=utf-8", include_str!("../web/m.css")) }))
        .route(
            "/m/tokens.css",
            get(|| async { asset("tokens.css", "text/css; charset=utf-8", include_str!("../web/tokens.css")) }),
        )
        // 牌位徽章：手機只拿得到 /m/ 底下的檔案，跟電腦版的 /crests/ 同一份
        .route("/m/crests/{file}", get(crest))
        .route("/m/api/pair/options", post(m_pair_options))
        .route("/m/api/pair", post(m_pair))
        .route("/m/api/challenge", post(m_challenge))
        .route("/m/api/session", post(m_session))
        .route("/m/api/accounts", get(m_accounts))
        .route("/m/api/accounts/{id}", axum::routing::patch(m_update))
        .route("/m/api/accounts/{id}/reveal", post(m_reveal))
        .layer(middleware::from_fn_with_state(ctx.clone(), guard))
        .layer(middleware::from_fn(security_headers))
        .with_state(ctx)
}

/// 網頁檔編進 exe；開發時設 `LAM_WEB_DIR` 就改從那個資料夾即時讀取，不必重編。
/// app.js 裡的 `__LAM_BUILD__` 換成這一版的 build：助手換版後，還開著的舊分頁靠它發現自己是舊版
fn asset(name: &str, content_type: &'static str, embedded: &'static str) -> Response {
    let mut body = std::env::var_os("LAM_WEB_DIR")
        .and_then(|dir| std::fs::read_to_string(std::path::Path::new(&dir).join(name)).ok())
        .unwrap_or_else(|| embedded.to_string());
    if name == "app.js" {
        body = body.replacen("\"__LAM_BUILD__\"", &format!("{:?}", crate::BUILD), 1);
    }
    ([(header::CONTENT_TYPE, content_type), (header::CACHE_CONTROL, "no-cache")], body).into_response()
}

/// 牌位小徽章（CommunityDragon 的 ranked-mini-crests，編進 exe，不用連網）。只認這張表裡的名字。
const CRESTS: [(&str, &str); 11] = [
    ("iron", include_str!("../web/crests/iron.svg")),
    ("bronze", include_str!("../web/crests/bronze.svg")),
    ("silver", include_str!("../web/crests/silver.svg")),
    ("gold", include_str!("../web/crests/gold.svg")),
    ("platinum", include_str!("../web/crests/platinum.svg")),
    ("emerald", include_str!("../web/crests/emerald.svg")),
    ("diamond", include_str!("../web/crests/diamond.svg")),
    ("master", include_str!("../web/crests/master.svg")),
    ("grandmaster", include_str!("../web/crests/grandmaster.svg")),
    ("challenger", include_str!("../web/crests/challenger.svg")),
    ("unranked", include_str!("../web/crests/unranked.svg")),
];

async fn crest(Path(file): Path<String>) -> Response {
    let tier = file.strip_suffix(".svg").unwrap_or("");
    match CRESTS.iter().find(|(name, _)| *name == tier) {
        Some((name, svg)) => asset(&format!("crests/{name}.svg"), "image/svg+xml", svg),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// 分頁圖示跟 exe 圖示同一份。
async fn favicon() -> Response {
    let ico: &'static [u8] = include_bytes!("../icon/lam.ico");
    ([(header::CONTENT_TYPE, "image/x-icon"), (header::CACHE_CONTROL, "max-age=86400")], ico).into_response()
}

/// 英數字體 Inter 4.1（rsms/inter 官方 release 的 web/InterVariable.woff2，OFL 授權，授權全文在 web/fonts/Inter-LICENSE.txt）。
/// 編進 exe、不連外；中文交給系統的思源黑體。
async fn inter_font() -> Response {
    let woff2: &'static [u8] = include_bytes!("../web/fonts/InterVariable.woff2");
    ([(header::CONTENT_TYPE, "font/woff2"), (header::CACHE_CONTROL, "max-age=86400")], woff2).into_response()
}

async fn healthz() -> Response {
    axum::Json(json!({ "app": "lol-account-manager", "build": crate::BUILD })).into_response()
}

#[derive(Deserialize)]
struct CodeQuery {
    code: String,
}

async fn bootstrap(State(ctx): State<Ctx>, Query(q): Query<CodeQuery>) -> Response {
    let app = ctx.app.clone();
    match tokio::task::spawn_blocking(move || app.redeem_bootstrap_code(&q.code)).await {
        Ok(Ok(token)) => {
            let cookie = format!("{COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={COOKIE_MAX_AGE}");
            (StatusCode::SEE_OTHER, [(header::SET_COOKIE, cookie), (header::LOCATION, "/".to_string())]).into_response()
        }
        // 開啟連結用過或過期：這是使用者在瀏覽器裡直接看到的頁面（重新整理、從歷史紀錄點回來），給一頁說明，不是一行 JSON
        Ok(Err(e)) if e.kind == ErrorKind::Forbidden => {
            (StatusCode::FORBIDDEN, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], EXPIRED_LINK_PAGE)
                .into_response()
        }
        Ok(Err(e)) => e.into_response(),
        Err(_) => reject(StatusCode::INTERNAL_SERVER_ERROR, "內部錯誤"),
    }
}

/// 開啟連結失效時的頁面。固定的文字（不把網址裡的 code 放進來），只載入 /tokens.css、/style.css 與圖示：
/// CSP 是 `default-src 'self'`，不能有行內的 style 或 script；版面只用 style.css 現有的 class。
/// 標題是 `.empty-state` 裡的 h2：style.css 還沒有它的規則（字級、字重 500、正文色），沒有時是瀏覽器預設的粗體
const EXPIRED_LINK_PAGE: &str = r#"<!doctype html>
<html lang="zh-Hant">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>開啟連結已失效 · LoL 帳號管理</title>
<link rel="icon" href="/favicon.ico">
<link rel="stylesheet" href="/tokens.css">
<link rel="stylesheet" href="/style.css">
</head>
<body>
<header class="bar">
  <h1 class="brand"><img src="/favicon.ico" width="32" height="32" alt="">LoL 帳號管理</h1>
</header>
<main>
  <div class="empty-state">
    <h2>這個開啟連結已失效</h2>
    <p>每個開啟連結只能用一次，而且只在一分鐘內有效。</p>
    <p>關掉這個分頁，用桌面或開始功能表的「開啟帳號管理」捷徑重新開啟。</p>
    <p><a href="/">回到帳號管理</a></p>
  </div>
</main>
</body>
</html>
"#;

async fn bootstrap_code(State(ctx): State<Ctx>, headers: HeaderMap) -> Response {
    let secret = headers.get("x-lam-launcher").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let app = ctx.app.clone();
    blocking(move || app.issue_bootstrap_code(&secret).map(|code| json!({ "code": code }))).await
}

async fn status(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || Ok(app.status())).await
}

async fn list(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.accounts()).await
}

async fn create(State(ctx): State<Ctx>, Json(body): Json<Map<String, Value>>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.create_account(&body)).await
}

async fn update(State(ctx): State<Ctx>, Path(id): Path<String>, Json(body): Json<Map<String, Value>>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.update_account(&id, &body)).await
}

async fn delete(State(ctx): State<Ctx>, Path(id): Path<String>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.delete_account(&id).map(|_| json!({ "ok": true }))).await
}

#[derive(Deserialize)]
struct PasswordBody {
    password: Option<String>,
}

async fn set_password(State(ctx): State<Ctx>, Path(id): Path<String>, Json(body): Json<PasswordBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.set_password(&id, body.password.as_deref())).await
}

#[derive(Deserialize)]
struct LifecycleBody {
    to: String,
}

async fn lifecycle(State(ctx): State<Ctx>, Path(id): Path<String>, Json(body): Json<LifecycleBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.change_lifecycle(&id, &body.to)).await
}

async fn groups(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.groups()).await
}

/// 只帶名稱的請求（群組、自訂欄位的新增與改名）
#[derive(Deserialize)]
struct NameBody {
    name: Option<String>,
}

async fn create_group(State(ctx): State<Ctx>, Json(body): Json<NameBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.create_group(body.name.as_deref())).await
}

async fn rename_group(State(ctx): State<Ctx>, Path(id): Path<i64>, Json(body): Json<NameBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.rename_group(id, body.name.as_deref())).await
}

async fn delete_group(State(ctx): State<Ctx>, Path(id): Path<i64>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.delete_group(id).map(|_| json!({ "ok": true }))).await
}

async fn fields(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.fields()).await
}

async fn create_field(State(ctx): State<Ctx>, Json(body): Json<NameBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.create_field(body.name.as_deref())).await
}

async fn rename_field(State(ctx): State<Ctx>, Path(id): Path<i64>, Json(body): Json<NameBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.rename_field(id, body.name.as_deref())).await
}

#[derive(Deserialize)]
struct OrderBody {
    ids: Vec<i64>,
}

async fn reorder_fields(State(ctx): State<Ctx>, Json(body): Json<OrderBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.reorder_fields(&body.ids)).await
}

async fn delete_field(State(ctx): State<Ctx>, Path(id): Path<i64>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.delete_field(id).map(|_| json!({ "ok": true }))).await
}

#[derive(Deserialize)]
struct CopyBody {
    field: String,
}

async fn copy(State(ctx): State<Ctx>, Path(id): Path<String>, Json(body): Json<CopyBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.copy(&id, &body.field).map(|_| json!({ "ok": true }))).await
}

/// `confirm_unfinished_game`：使用者看過「對局還沒結束」的警告、確定要切（只在遊戲本體已經關掉時有效，見 `UNFINISHED_GAME_PHASES`）
#[derive(Deserialize)]
struct SwitchBody {
    account_id: String,
    #[serde(default)]
    confirm_unfinished_game: bool,
    /// 使用者看過「Riot Client 一直停在啟動中」的提示、確定要關掉重開
    #[serde(default)]
    confirm_restart_starting: bool,
}

#[derive(Deserialize)]
struct SettingsBody {
    match_history_site: Option<String>,
}

async fn settings(State(ctx): State<Ctx>, Json(body): Json<SettingsBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || {
        app.set_match_history_site(body.match_history_site.as_deref()).map(|s| json!({ "match_history_site": s }))
    })
    .await
}

#[derive(Deserialize)]
struct IdleLockBody {
    idle_lock_minutes: u64,
}

async fn set_idle_lock(State(ctx): State<Ctx>, Json(body): Json<IdleLockBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || {
        app.set_idle_lock_minutes(body.idle_lock_minutes).map(|minutes| json!({ "idle_lock_minutes": minutes }))
    })
    .await
}

/// `confirmed`：使用者同意過的確認（`kind` → 409 回應裡的 `token`，見 `App::link_current`）。
/// 舊版前端送的 `confirm: true` 不算同意任何一種
#[derive(Deserialize)]
struct LinkBody {
    account_id: String,
    #[serde(default)]
    confirmed: std::collections::HashMap<String, String>,
}

async fn switch(State(ctx): State<Ctx>, Json(body): Json<SwitchBody>) -> Response {
    let app = ctx.app.clone();
    let confirmed = crate::switch::SwitchConfirmed {
        unfinished_game: body.confirm_unfinished_game,
        restart_starting: body.confirm_restart_starting,
    };
    blocking(move || app.start_switch(&body.account_id, confirmed)).await
}

async fn job(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || Ok(app.job())).await
}

async fn cancel_job(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.cancel_job()).await
}

async fn link(State(ctx): State<Ctx>, Json(body): Json<LinkBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.link_current(&body.account_id, &body.confirmed)).await
}

#[derive(Deserialize)]
struct FromRiotBody {
    riot_id: Option<String>,
    login_name: Option<String>,
    group_id: i64,
}

async fn add_from_riot(State(ctx): State<Ctx>, Json(body): Json<FromRiotBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.add_current_login(body.riot_id.as_deref(), body.login_name.as_deref(), body.group_id)).await
}

/// 「LoL 已開啟」按下去：請 LoL 把視窗叫到前景。只是顯示，不用解鎖
async fn show_league(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || {
        app.riot.show_league().map_err(|m| AppError { kind: ErrorKind::Conflict, message: m })?;
        Ok(json!({ "ok": true }))
    })
    .await
}

async fn sync(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || {
        let rank = crate::rank::sync_current(&app, true)?;
        if rank.solo_ok && rank.flex_ok {
            crate::rank::request_sync_others(&app);
        }
        // 牌位已經寫進去了：帳號狀態那步失敗（例如讀到一半切了帳號）只算帳號狀態沒更新，不說成整個沒有更新
        let (status_ok, status_message) = match crate::status::sync_current(&app, true) {
            Ok(status) => (status.ok, status.message),
            Err(e) => (false, e.message),
        };
        let mut v = json!(rank);
        v["status_ok"] = json!(status_ok);
        v["status_message"] = json!(status_message);
        Ok(v)
    })
    .await
}

async fn game_settings_location(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || crate::game_settings::location(&app)).await
}

/// `path`：設定檔、Config 資料夾或 LoL 安裝資料夾；null 或空白回到自動找
#[derive(Deserialize)]
struct LocationBody {
    path: Option<String>,
}

async fn set_game_settings_location(State(ctx): State<Ctx>, Json(body): Json<LocationBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || crate::game_settings::set_location(&app, body.path.as_deref())).await
}

async fn capture_game_settings(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || crate::game_settings::capture(&app)).await
}

async fn apply_game_settings(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || crate::game_settings::apply(&app)).await
}

async fn restore_game_settings(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || crate::game_settings::restore(&app)).await
}

async fn game_settings_differences(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || crate::game_settings::differences(&app)).await
}

/// 「這次不用」：收掉提醒，下次登入才再比
async fn dismiss_game_settings_reminder(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || {
        crate::game_settings::dismiss_reminder(&app);
        Ok(json!({}))
    })
    .await
}

async fn clear_game_settings(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || crate::game_settings::clear(&app).map(|()| json!({}))).await
}

async fn unlock(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.unlock().map(|_| json!({ "unlocked": true }))).await
}

async fn lock(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || {
        app.lock();
        Ok(json!({ "unlocked": false }))
    })
    .await
}

#[derive(Deserialize)]
struct ImportBody {
    text: String,
    #[serde(default)]
    group_id: Option<Value>,
}

async fn import_preview(State(ctx): State<Ctx>, Json(body): Json<ImportBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.import_preview(&body.text)).await
}

async fn import(State(ctx): State<Ctx>, Json(body): Json<ImportBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.import(&body.text, body.group_id.as_ref()).map(|n| json!({ "imported": n }))).await
}

async fn backups(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.backups()).await
}

async fn delete_backup(State(ctx): State<Ctx>, Path(name): Path<String>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.delete_backup(&name).map(|_| json!({ "ok": true }))).await
}

async fn restore_preview(State(ctx): State<Ctx>, Path(name): Path<String>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.restore_preview(&name)).await
}

#[derive(Default, Deserialize)]
struct RestoreBody {
    preview_token: Option<String>,
}

async fn restore(State(ctx): State<Ctx>, Path(name): Path<String>, body: axum::body::Bytes) -> Response {
    let body: RestoreBody = if body.is_empty() {
        RestoreBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(body) => body,
            Err(_) => {
                return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": "還原請求格式不對" }))).into_response();
            }
        }
    };
    // 一定要先預覽：token 證明還原的就是剛才看過差異的那份內容（預覽之後資料或備份有變就拒絕）
    let Some(token) = body.preview_token else {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": "還原前要先預覽差異" }))).into_response();
    };
    let app = ctx.app.clone();
    blocking(move || app.restore_checked(&name, Some(&token)).map(|_| json!({ "ok": true }))).await
}

async fn events(State(ctx): State<Ctx>) -> Response {
    let stream = BroadcastStream::new(ctx.app.subscribe()).filter_map(|e| {
        let data = match e {
            Ok(e) => serde_json::to_string(&e).ok()?,
            // 這個分頁收得太慢、漏掉了幾則通知：叫它整份重新載入，不然畫面會停在舊資料
            Err(_) => r#"{"type":"resync"}"#.to_string(),
        };
        Some(Ok::<_, std::convert::Infallible>(SseEvent::default().data(data)))
    });
    Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
}

// ---- 手機（電腦這邊的配對與清單） ----

async fn phone_pair_code(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.phone_pair_code()).await
}

async fn phone_devices(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.phone_devices()).await
}

async fn phone_remove_device(State(ctx): State<Ctx>, Path(id): Path<String>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.phone_remove_device(&id).map(|_| json!({ "ok": true }))).await
}

// ---- 手機（經 Tailscale 的 /m/api，guard 已經擋過身分與工作階段） ----

/// 手機工作階段的 cookie：只在 https 上送、只給 /m/
fn session_cookie(token: &str) -> String {
    format!("{SESSION_COOKIE}={token}; HttpOnly; Secure; SameSite=Strict; Path=/m/; Max-Age={}", SESSION_TTL_MS / 1000)
}

async fn with_session(f: impl FnOnce() -> AppResult<String> + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(token)) => {
            ([(header::SET_COOKIE, session_cookie(&token))], axum::Json(json!({ "ok": true }))).into_response()
        }
        Ok(Err(e)) => e.into_response(),
        Err(_) => reject(StatusCode::INTERNAL_SERVER_ERROR, "內部錯誤"),
    }
}

#[derive(Deserialize)]
struct PairOptionsBody {
    code: String,
}

async fn m_pair_options(State(ctx): State<Ctx>, Json(body): Json<PairOptionsBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.phone_pair_options(&body.code)).await
}

#[derive(Deserialize)]
struct PairBody {
    code: String,
    #[serde(default)]
    name: String,
    credential: Registration,
}

async fn m_pair(State(ctx): State<Ctx>, Json(body): Json<PairBody>) -> Response {
    let app = ctx.app.clone();
    with_session(move || app.phone_pair(&body.code, &body.name, &body.credential)).await
}

#[derive(Deserialize)]
struct ChallengeBody {
    purpose: String,
    account_id: Option<String>,
}

/// 登入用的 challenge 不必有工作階段；看帳密的要（不然沒登入也能試帳號 id 存不存在、塞滿 challenge）
async fn m_challenge(State(ctx): State<Ctx>, headers: HeaderMap, Json(body): Json<ChallengeBody>) -> Response {
    if body.purpose != "session"
        && let Some(res) = phone_session_rejection(&ctx, &headers).await
    {
        return res;
    }
    let app = ctx.app.clone();
    blocking(move || app.phone_challenge(Purpose::parse(&body.purpose, body.account_id.as_deref())?)).await
}

#[derive(Deserialize)]
struct AssertionBody {
    assertion: Assertion,
}

async fn m_session(State(ctx): State<Ctx>, Json(body): Json<AssertionBody>) -> Response {
    let app = ctx.app.clone();
    with_session(move || app.phone_session(&body.assertion)).await
}

async fn m_accounts(State(ctx): State<Ctx>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.phone_accounts()).await
}

async fn m_update(State(ctx): State<Ctx>, Path(id): Path<String>, Json(body): Json<Map<String, Value>>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.phone_update(&id, &body)).await
}

async fn m_reveal(State(ctx): State<Ctx>, Path(id): Path<String>, Json(body): Json<AssertionBody>) -> Response {
    let app = ctx.app.clone();
    blocking(move || app.phone_reveal(&id, &body.assertion)).await
}
