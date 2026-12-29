// 手機存取：手機經 Tailscale Serve 連進來，只認擁有者的 Tailscale 帳號，
// 再用配對時建立的通行金鑰（passkey，ES256）驗本人。這裡是配對碼、challenge、工作階段與通行金鑰的驗證；
// 哪些請求算遠端、能走哪些路徑在 `api` 的 guard。
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::SystemTime;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use p256::pkcs8::DecodePublicKey;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::app::{App, AppError, AppResult, ErrorKind, err, random_hex, sha256_hex};
use crate::store::PhoneDevice;

/// 資料夾裡的手機存取設定；沒有這個檔就完全不接受遠端請求。由 `tools\phone-access.ps1 -Enable` 產生
pub const REMOTE_CONFIG: &str = "remote.json";
/// 舊版寫在資料夾裡的代理密鑰檔。現在密鑰只留在行程記憶體，啟動時刪掉殘檔
pub const SERVE_SECRET_FILE: &str = "serve.secret";
/// 代理轉進來時帶的標頭
pub const SERVE_HEADER: &str = "x-lam-serve";
pub const SESSION_COOKIE: &str = "lam_m";
/// 手機工作階段的壽命
pub const SESSION_TTL_MS: i64 = 12 * 3600 * 1000;
const PAIR_CODE_TTL_MS: i64 = 5 * 60 * 1000;
const CHALLENGE_TTL_MS: i64 = 60 * 1000;
/// 配對碼輸錯這麼多次就作廢，要在電腦上重新產生
const PAIR_ATTEMPTS: u32 = 5;
/// 錯碼、過期、還沒產生都用同一句，免得外面靠錯誤文字判斷現在有沒有一組有效的碼
const PAIR_CODE_REJECTED: &str = "配對碼不對或已過期；請在電腦上重新產生";
/// 同時有效的 challenge 上限（每個都 60 秒就過期；超過就丟掉最舊的）
const MAX_CHALLENGES: usize = 32;
/// 授權器資料的旗標：使用者在場、使用者驗證過（Face ID／指紋／密碼）、帶著新建的通行金鑰
const FLAG_UP: u8 = 0x01;
const FLAG_UV: u8 = 0x04;
const FLAG_AT: u8 = 0x40;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct RemoteConfig {
    /// Tailscale 給這台電腦的名稱，例如 `<電腦>.<tailnet>.ts.net`；也是通行金鑰的 rpId
    pub host: String,
    /// `tailscale serve --https=<port>` 的埠
    pub port: u16,
    /// 唯一能用的 Tailscale 帳號（serve 轉進來的 `Tailscale-User-Login`）
    pub owner_login: String,
}

impl RemoteConfig {
    /// 讀不到或格式不對都當成沒開（記一行日誌，不帶內容）。`Err` 是檔案在、這次卻讀不了（被別的程式鎖住之類）：
    /// 可能下一次就讀得到，不能記成「沒開」
    pub(crate) fn load(dir: &Path) -> Result<Option<RemoteConfig>, ()> {
        let text = match std::fs::read_to_string(dir.join(REMOTE_CONFIG)) {
            Ok(t) => t,
            Err(e) => {
                // 只有遠端請求會讀這個檔（serve 開著才有）：記下來，免得「沒有開啟」查不出原因
                crate::log(&format!("讀不了 {}，不接受手機連線：{e}", dir.join(REMOTE_CONFIG).display()));
                return if e.kind() == std::io::ErrorKind::NotFound { Ok(None) } else { Err(()) };
            }
        };
        match serde_json::from_str::<RemoteConfig>(text.trim_start_matches('\u{feff}')) {
            Ok(c) if !c.host.is_empty() && !c.owner_login.is_empty() && c.port != 0 => Ok(Some(c)),
            _ => {
                crate::log("remote.json 格式不對，不接受手機連線");
                Ok(None)
            }
        }
    }

    /// 手機瀏覽器送來的 Host
    pub fn host_header(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// 手機頁的 origin（寫入的 Origin 標頭、通行金鑰 clientDataJSON 的 origin 都是這個）
    pub fn origin(&self) -> String {
        format!("https://{}", self.host_header())
    }
}

/// 啟動時刪掉舊版留下的 serve.secret。密鑰改由行程自己產生，不再寫進檔案
pub fn remove_legacy_serve_secret(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(SERVE_SECRET_FILE));
}

pub fn serve_secret_matches(secret: &str, given: &str) -> bool {
    if given.len() != secret.len() {
        return false;
    }
    given.bytes().zip(secret.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// MIB_TCPROW 的 IPv4 DWORD：四個位元組就是位址本身，用原生 endian 讀出來才對得上
pub fn ipv4_dword(octets: [u8; 4]) -> u32 {
    u32::from_ne_bytes(octets)
}

/// MIB_TCPROW 的埠放在 DWORD 低 16 位，而且是網路序
pub fn tcp_port_from_mib(raw: u32) -> u16 {
    u16::from_be((raw & 0xffff) as u16)
}

/// 對方那一端的 TCP 列：本機位址／埠是客戶端，遠端位址／埠是代理
pub fn tcp_row_is_proxy_peer(
    local_addr: u32,
    local_port: u32,
    remote_addr: u32,
    remote_port: u32,
    peer: ([u8; 4], u16),
    proxy: ([u8; 4], u16),
) -> bool {
    local_addr == ipv4_dword(peer.0)
        && tcp_port_from_mib(local_port) == peer.1
        && remote_addr == ipv4_dword(proxy.0)
        && tcp_port_from_mib(remote_port) == proxy.1
}

/// 程序快照裡的一筆：編號、父程序、執行檔名。手機代理用它判斷對方是不是 Tailscale，不必 OpenProcess
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerProc {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
}

/// 對方是不是 Tailscale 服務本身，或它的子程序 `tailscaled.exe`。
/// `service_pid` 是 None 時服務查詢失敗，只核對檔名。拒絕時回傳可寫進日誌的原因（只有編號與檔名）
pub fn tailscaled_peer_allowed(peer_pid: u32, procs: &[PeerProc], service_pid: Option<u32>) -> Result<(), String> {
    let Some(proc) = procs.iter().find(|p| p.pid == peer_pid) else {
        return Err(match service_pid {
            Some(svc) => format!("pid {peer_pid} 不在程序清單 service pid {svc}"),
            None => format!("pid {peer_pid} 不在程序清單"),
        });
    };
    let detail = match service_pid {
        Some(svc) => format!("pid {peer_pid} name {} parent {} service pid {svc}", proc.name, proc.parent),
        None => format!("pid {peer_pid} name {} parent {}", proc.name, proc.parent),
    };
    if !proc.name.eq_ignore_ascii_case("tailscaled.exe") {
        return Err(detail);
    }
    match service_pid {
        None => Ok(()),
        Some(svc) if peer_pid == svc || proc.parent == svc => Ok(()),
        Some(_) => Err(detail),
    }
}

/// challenge 要用在哪裡：用在別處的簽章不算（登入工作階段的簽章不能拿去看密碼）
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Purpose {
    Pair,
    Session,
    Reveal(String),
}

impl Purpose {
    pub fn parse(kind: &str, account_id: Option<&str>) -> AppResult<Purpose> {
        match (kind, account_id) {
            ("session", None) => Ok(Purpose::Session),
            ("reveal", Some(id)) => Ok(Purpose::Reveal(id.to_string())),
            _ => err(ErrorKind::BadRequest, "不認得的驗證用途"),
        }
    }
}

#[derive(Default)]
struct PairState {
    /// 目前有效的配對碼與產生時間（一次只有一個）
    code: Option<(String, i64)>,
    failures: u32,
    /// 有一支手機正拿這組碼在存（`phone_pair`）：存好才作廢，存不進去就放回來；這中間別的手機不能用同一組碼
    pairing: bool,
}

/// remote.json 的修改時間與大小（檔案不在是 None）：沒變就沿用上次讀到的設定
type ConfigStamp = Option<(Option<SystemTime>, u64)>;

#[derive(Default)]
pub struct PhoneState {
    pair: Mutex<PairState>,
    /// challenge（base64url）→ 用途與發出時間
    challenges: Mutex<HashMap<String, (Purpose, i64)>>,
    /// 上次讀到的 remote.json（每個手機請求都要看，檔案沒變就不重讀、不重記日誌）
    config: Mutex<Option<(ConfigStamp, Option<RemoteConfig>)>>,
}

/// 新建通行金鑰時手機送回來的（都是 base64url；`public_key` 是 SPKI DER，`getPublicKey()` 的結果）
#[derive(Debug, Deserialize)]
pub struct Registration {
    pub credential_id: String,
    pub public_key: String,
    pub authenticator_data: String,
    pub client_data_json: String,
}

/// 用通行金鑰簽的一次驗證
#[derive(Debug, Deserialize)]
pub struct Assertion {
    pub credential_id: String,
    pub authenticator_data: String,
    pub client_data_json: String,
    pub signature: String,
}

/// 給電腦的手機清單（不含金鑰內容）
#[derive(Debug, Serialize)]
pub struct DeviceView {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

fn b64(s: &str) -> AppResult<Vec<u8>> {
    let s = s.trim_end_matches('=');
    URL_SAFE_NO_PAD
        .decode(s)
        .or_else(|_| STANDARD.decode(s))
        .map_err(|_| AppError { kind: ErrorKind::BadRequest, message: "通行金鑰資料格式不對".into() })
}

fn denied<T>(why: &str) -> AppResult<T> {
    crate::log(&format!("手機驗證沒過：{why}"));
    err(ErrorKind::Forbidden, "驗證沒有通過，請再試一次")
}

/// clientDataJSON：type、origin 對得上，回傳裡面的 challenge
fn client_data(raw: &[u8], kind: &str, origin: &str) -> AppResult<String> {
    let Ok(v) = serde_json::from_slice::<Value>(raw) else { return denied("clientDataJSON 不是 JSON") };
    if v.get("type").and_then(Value::as_str) != Some(kind) {
        return denied("clientDataJSON 的 type 不對");
    }
    if v.get("origin").and_then(Value::as_str) != Some(origin) {
        return denied("clientDataJSON 的 origin 不對");
    }
    match v.get("challenge").and_then(Value::as_str) {
        Some(c) => Ok(c.trim_end_matches('=').to_string()),
        None => denied("clientDataJSON 沒有 challenge"),
    }
}

/// authenticatorData：rpIdHash 是這台電腦的名稱、使用者在場而且驗證過。回傳旗標與 signCount
fn authenticator_data(ad: &[u8], rp_id: &str) -> AppResult<(u8, u32)> {
    if ad.len() < 37 {
        return denied("authenticatorData 太短");
    }
    if ad[..32] != Sha256::digest(rp_id.as_bytes())[..] {
        return denied("rpIdHash 不對");
    }
    let flags = ad[32];
    if flags & FLAG_UP == 0 || flags & FLAG_UV == 0 {
        return denied("沒有驗證使用者（UP／UV）");
    }
    Ok((flags, u32::from_be_bytes([ad[33], ad[34], ad[35], ad[36]])))
}

/// 新建的通行金鑰：資料對得上、公鑰是 P-256。回傳 challenge、credential id、公鑰（SPKI DER）與 signCount
pub fn check_registration(r: &Registration, cfg: &RemoteConfig) -> AppResult<(String, Vec<u8>, Vec<u8>, u32)> {
    let challenge = client_data(&b64(&r.client_data_json)?, "webauthn.create", &cfg.origin())?;
    let ad = b64(&r.authenticator_data)?;
    let (flags, count) = authenticator_data(&ad, &cfg.host)?;
    if flags & FLAG_AT == 0 {
        return denied("authenticatorData 沒有新的通行金鑰");
    }
    // attested credential data：AAGUID（16）、credential id 長度（2）、credential id
    let cred = b64(&r.credential_id)?;
    let len = ad.get(53..55).map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])));
    if len != Some(cred.len()) || ad.get(55..55 + cred.len()) != Some(&cred[..]) {
        return denied("credential id 跟 authenticatorData 對不上");
    }
    let key = b64(&r.public_key)?;
    if VerifyingKey::from_public_key_der(&key).is_err() {
        return denied("公鑰不是 P-256");
    }
    Ok((challenge, cred, key, count))
}

/// 一次驗證：簽章是這支手機的公鑰簽的、signCount 沒倒退（iOS 一直是 0：兩邊都是 0 就不比）。回傳 challenge 與新的 signCount
pub fn check_assertion(a: &Assertion, device: &PhoneDevice, cfg: &RemoteConfig) -> AppResult<(String, i64)> {
    let cdj = b64(&a.client_data_json)?;
    let challenge = client_data(&cdj, "webauthn.get", &cfg.origin())?;
    let ad = b64(&a.authenticator_data)?;
    let (_, count) = authenticator_data(&ad, &cfg.host)?;
    let count = i64::from(count);
    if (count != 0 || device.sign_count != 0) && count <= device.sign_count {
        return denied("signCount 倒退（通行金鑰可能被複製）");
    }
    let Ok(key) = VerifyingKey::from_public_key_der(&device.public_key) else { return denied("存的公鑰壞了") };
    let Ok(sig) = Signature::from_der(&b64(&a.signature)?) else { return denied("簽章格式不對") };
    let mut msg = ad;
    msg.extend_from_slice(&Sha256::digest(&cdj));
    if key.verify(&msg, &sig).is_err() {
        return denied("簽章不對");
    }
    Ok((challenge, count))
}

/// 給手機的帳號資料：登入帳號跟密碼一樣要驗 Face ID 才看得到（`phone_reveal`），所以拿掉，只留 `has_login_name`；
/// 保存登入的狀態手機用不到。鎖定只送有沒有鎖（`locked`，原因是空字串也算鎖著）：人不在電腦前用手機看帳密時，
/// 得看得出這個帳號目前先暫停使用；原因是寫給自己看的筆記，手機頁精簡不送
fn phone_view(v: crate::model::AccountView) -> Value {
    let has_login_name = v.login_name.is_some();
    let locked = v.lock_reason.is_some();
    let mut v = serde_json::to_value(v).unwrap_or_default();
    if let Some(m) = v.as_object_mut() {
        for k in ["login_name", "session", "session_verified_at", "lock_reason"] {
            m.remove(k);
        }
        m.insert("has_login_name".into(), Value::Bool(has_login_name));
        m.insert("locked".into(), Value::Bool(locked));
    }
    v
}

fn new_challenge() -> String {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf).expect("OS random source unavailable");
    URL_SAFE_NO_PAD.encode(buf)
}

/// 6 位數字。拒絕取樣，不偏向小的數字
fn pair_code() -> String {
    loop {
        let mut buf = [0u8; 4];
        getrandom::fill(&mut buf).expect("OS random source unavailable");
        let n = u32::from_le_bytes(buf);
        if n < u32::MAX - u32::MAX % 1_000_000 {
            return format!("{:06}", n % 1_000_000);
        }
    }
}

impl App {
    /// 目前的手機存取設定（沒開是 None）。檔案的修改時間與大小沒變就用上次讀到的
    pub fn phone_config(&self) -> Option<RemoteConfig> {
        let path = self.data_dir().join(REMOTE_CONFIG);
        let stamp: ConfigStamp = std::fs::metadata(&path).ok().map(|m| (m.modified().ok(), m.len()));
        let mut cache = self.phone.config.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((seen, cfg)) = &*cache
            && *seen == stamp
        {
            return cfg.clone();
        }
        match RemoteConfig::load(self.data_dir()) {
            Ok(cfg) => {
                *cache = Some((stamp, cfg.clone()));
                cfg
            }
            // 這次讀不了（檔案還在）：不記住，下一個請求再讀
            Err(()) => {
                *cache = None;
                None
            }
        }
    }

    fn remote_config(&self) -> AppResult<RemoteConfig> {
        self.phone_config().map_or_else(
            || err(ErrorKind::Conflict, "還沒開啟手機存取：在電腦上執行 tools\\phone-access.ps1 -Enable"),
            Ok,
        )
    }

    // ---- 電腦這邊 ----

    /// 產生配對碼（電腦要先解鎖）。新的碼取代舊的
    pub fn phone_pair_code(&self) -> AppResult<Value> {
        self.require_unlocked()?;
        let cfg = self.remote_config()?;
        let code = pair_code();
        let now = self.now();
        *self.phone.pair.lock().unwrap_or_else(|p| p.into_inner()) =
            PairState { code: Some((code.clone(), now)), ..PairState::default() };
        Ok(json!({ "code": code, "url": format!("{}/m/", cfg.origin()), "expires_at": now + PAIR_CODE_TTL_MS }))
    }

    pub fn phone_devices(&self) -> AppResult<Vec<DeviceView>> {
        Ok(self
            .store()
            .phone_devices()?
            .into_iter()
            .map(|d| DeviceView { id: d.id, name: d.name, created_at: d.created_at, last_used_at: d.last_used_at })
            .collect())
    }

    pub fn phone_remove_device(&self, id: &str) -> AppResult<()> {
        if !self.store().remove_phone_device(id)? {
            return err(ErrorKind::NotFound, "找不到這支手機");
        }
        crate::log("移除了一支配對的手機");
        Ok(())
    }

    // ---- 手機這邊 ----

    /// 配對碼對得上才發配對用的 challenge。輸錯太多次就作廢
    fn check_pair_code(&self, code: &str) -> AppResult<()> {
        let now = self.now();
        let mut pair = self.phone.pair.lock().unwrap_or_else(|p| p.into_inner());
        match &pair.code {
            Some((c, at)) if now - at < PAIR_CODE_TTL_MS && c == code.trim() => Ok(()),
            Some((_, at)) if now - at < PAIR_CODE_TTL_MS => {
                pair.failures += 1;
                if pair.failures >= PAIR_ATTEMPTS {
                    *pair = PairState::default();
                    crate::log("手機配對碼輸錯太多次，已作廢");
                    return err(ErrorKind::Forbidden, "配對碼輸錯太多次，已作廢；請在電腦上重新產生");
                }
                err(ErrorKind::Forbidden, PAIR_CODE_REJECTED)
            }
            _ => err(ErrorKind::Forbidden, PAIR_CODE_REJECTED),
        }
    }

    fn issue_challenge(&self, purpose: Purpose) -> String {
        let now = self.now();
        let challenge = new_challenge();
        let mut map = self.phone.challenges.lock().unwrap_or_else(|p| p.into_inner());
        map.retain(|_, (_, at)| now - *at < CHALLENGE_TTL_MS);
        if map.len() >= MAX_CHALLENGES
            && let Some(oldest) = map.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(challenge.clone(), (purpose, now));
        challenge
    }

    /// 用掉一個 challenge：要是這次發的、沒過期、用途相同。不管對不對都作廢（不能重放）
    fn take_challenge(&self, challenge: &str, purpose: &Purpose) -> AppResult<()> {
        let now = self.now();
        let taken = self.phone.challenges.lock().unwrap_or_else(|p| p.into_inner()).remove(challenge);
        match taken {
            Some((p, at)) if &p == purpose && now - at < CHALLENGE_TTL_MS => Ok(()),
            Some(_) => denied("challenge 用途不對或過期"),
            None => denied("challenge 不是發出去的或已用過"),
        }
    }

    pub fn phone_pair_options(&self, code: &str) -> AppResult<Value> {
        let cfg = self.remote_config()?;
        self.check_pair_code(code)?;
        let mut user = [0u8; 16];
        getrandom::fill(&mut user).expect("OS random source unavailable");
        Ok(json!({
            "challenge": self.issue_challenge(Purpose::Pair),
            "rp_id": cfg.host,
            "user_id": URL_SAFE_NO_PAD.encode(user),
        }))
    }

    /// 完成配對：存下通行金鑰、配對碼作廢，回傳新的工作階段 token
    pub fn phone_pair(&self, code: &str, name: &str, r: &Registration) -> AppResult<String> {
        let cfg = self.remote_config()?;
        self.check_pair_code(code)?;
        let (challenge, credential_id, public_key, count) = check_registration(r, &cfg)?;
        let name = name.trim();
        let name = if name.is_empty() || name.chars().count() > 40 { "手機" } else { name };
        let now = self.now();
        let device = PhoneDevice {
            id: ulid::Ulid::generate().to_string(),
            name: name.to_string(),
            credential_id,
            public_key,
            sign_count: i64::from(count),
            created_at: now,
            last_used_at: Some(now),
        };
        // 配對碼的鎖不跨資料庫：先在鎖裡核對配對碼、用掉 challenge、標成「配對中」（同一組碼同時送兩次只有一次能存），
        // 放開鎖再存手機，存完回鎖裡收尾。電腦在這中間重新產生的碼不會被這次清掉；
        // 存不進去（已經配對過、資料庫忙）時配對碼放回來，手機可以重試
        let reserved = {
            let mut pair = self.phone.pair.lock().unwrap_or_else(|p| p.into_inner());
            match &pair.code {
                Some((c, at)) if c == code.trim() && now - at < PAIR_CODE_TTL_MS => {}
                _ => return err(ErrorKind::Forbidden, "配對碼已經用過或過期；請在電腦上重新產生"),
            }
            if pair.pairing {
                return err(ErrorKind::Conflict, "這組配對碼正在配對另一支手機，請稍候再試");
            }
            self.take_challenge(&challenge, &Purpose::Pair)?;
            pair.pairing = true;
            pair.code.clone()
        };
        let saved = (|| {
            let store = self.store();
            if store.phone_device_by_credential(&device.credential_id)?.is_some() {
                return err(ErrorKind::Conflict, "這支手機已經配對過了");
            }
            Ok(store.add_phone_device(&device)?)
        })();
        {
            let mut pair = self.phone.pair.lock().unwrap_or_else(|p| p.into_inner());
            if pair.code == reserved {
                if saved.is_ok() {
                    *pair = PairState::default();
                } else {
                    pair.pairing = false;
                }
            }
        }
        saved?;
        crate::log("配對了一支手機");
        self.phone_issue_session(&device.id)
    }

    /// 要用通行金鑰簽的 challenge（工作階段、看密碼）
    pub fn phone_challenge(&self, purpose: Purpose) -> AppResult<Value> {
        let cfg = self.remote_config()?;
        if let Purpose::Reveal(id) = &purpose {
            let store = self.store();
            self.load(&store, id)?;
        }
        Ok(json!({ "challenge": self.issue_challenge(purpose), "rp_id": cfg.host }))
    }

    /// 驗一次通行金鑰，回傳是哪支手機。challenge 先用掉再驗簽章：簽章不對也作廢，不能拿同一個 challenge 再試
    fn phone_verify(&self, a: &Assertion, purpose: &Purpose) -> AppResult<String> {
        let cfg = self.remote_config()?;
        let challenge = client_data(&b64(&a.client_data_json)?, "webauthn.get", &cfg.origin())?;
        self.take_challenge(&challenge, purpose)?;
        let device = self.store().phone_device_by_credential(&b64(&a.credential_id)?)?;
        let Some(device) = device else { return denied("沒有配對過這個通行金鑰") };
        let (_, count) = check_assertion(a, &device, &cfg)?;
        self.store().touch_phone_device(&device.id, count, self.now())?;
        Ok(device.id)
    }

    fn phone_issue_session(&self, device_id: &str) -> AppResult<String> {
        let token = random_hex(32);
        let now = self.now();
        self.store().add_phone_session(&sha256_hex(&token), device_id, now, now + SESSION_TTL_MS)?;
        Ok(token)
    }

    pub fn phone_session(&self, a: &Assertion) -> AppResult<String> {
        let device = self.phone_verify(a, &Purpose::Session)?;
        self.phone_issue_session(&device)
    }

    /// 工作階段還有效嗎。資料庫讀不了回錯誤（不當成沒登入，免得手機無故被踢回 Face ID）
    pub fn phone_check_session(&self, token: &str) -> AppResult<bool> {
        Ok(self.store().phone_session_device(&sha256_hex(token), self.now())?.is_some())
    }

    /// 清單：帳號、自訂欄位與群組的名稱。帳號不帶登入帳號、保存登入的狀態與鎖定原因（只帶有沒有鎖，見 `phone_view`）
    pub fn phone_accounts(&self) -> AppResult<Value> {
        let accounts: Vec<Value> = self.accounts()?.into_iter().map(phone_view).collect();
        Ok(json!({ "accounts": accounts, "fields": self.fields()?, "groups": self.groups()? }))
    }

    pub fn phone_reveal(&self, id: &str, a: &Assertion) -> AppResult<Value> {
        self.phone_verify(a, &Purpose::Reveal(id.to_string()))?;
        let (login_name, password) = self.reveal_login(id)?;
        crate::log(&format!("手機顯示了 #{id} 的登入資料"));
        Ok(json!({ "login_name": login_name, "password": password }))
    }

    /// 手機只能改備註與自訂欄位（`expect` 照電腦版用來擋蓋掉別處的修改）。
    /// `expect` 也只能比對這兩項：比對登入帳號之類的欄位等於不驗 Face ID 就能猜中它
    pub fn phone_update(&self, id: &str, patch: &Map<String, Value>) -> AppResult<Value> {
        let editable = |k: &String| matches!(k.as_str(), "notes" | "custom_fields");
        if let Some(k) = patch.keys().find(|k| !editable(k) && k.as_str() != "expect") {
            return err(ErrorKind::BadRequest, format!("手機不能修改 {k}"));
        }
        if let Some(expect) = patch.get("expect") {
            let Some(expect) = expect.as_object() else { return err(ErrorKind::BadRequest, "expect 要是物件") };
            if let Some(k) = expect.keys().find(|k| !editable(k)) {
                return err(ErrorKind::BadRequest, format!("手機不能比對 {k}"));
            }
        }
        self.update_account(id, patch).map(phone_view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::SigningKey;
    use p256::ecdsa::signature::Signer;
    use p256::pkcs8::EncodePublicKey;

    fn cfg() -> RemoteConfig {
        RemoteConfig { host: "pc.example.ts.net".into(), port: 8443, owner_login: "owner@example.com".into() }
    }

    fn key() -> SigningKey {
        SigningKey::from_slice(&[7u8; 32]).unwrap()
    }

    fn auth_data(rp: &str, flags: u8, count: u32, cred: Option<&[u8]>) -> Vec<u8> {
        let mut ad = Sha256::digest(rp.as_bytes()).to_vec();
        ad.push(flags);
        ad.extend_from_slice(&count.to_be_bytes());
        if let Some(cred) = cred {
            ad.extend_from_slice(&[0u8; 16]);
            ad.extend_from_slice(&(cred.len() as u16).to_be_bytes());
            ad.extend_from_slice(cred);
        }
        ad
    }

    fn cdj(kind: &str, challenge: &str, origin: &str) -> String {
        URL_SAFE_NO_PAD.encode(json!({ "type": kind, "challenge": challenge, "origin": origin }).to_string())
    }

    fn device() -> PhoneDevice {
        PhoneDevice {
            id: "d".into(),
            name: "n".into(),
            credential_id: vec![1, 2, 3],
            public_key: key().verifying_key().to_public_key_der().unwrap().as_bytes().to_vec(),
            sign_count: 0,
            created_at: 0,
            last_used_at: None,
        }
    }

    fn assertion(flags: u8, count: u32, origin: &str, signer: &SigningKey) -> Assertion {
        let ad = auth_data("pc.example.ts.net", flags, count, None);
        let client = cdj("webauthn.get", "abc", origin);
        let mut msg = ad.clone();
        msg.extend_from_slice(&Sha256::digest(URL_SAFE_NO_PAD.decode(&client).unwrap()));
        let sig: Signature = signer.sign(&msg);
        Assertion {
            credential_id: URL_SAFE_NO_PAD.encode([1, 2, 3]),
            authenticator_data: URL_SAFE_NO_PAD.encode(ad),
            client_data_json: client,
            signature: URL_SAFE_NO_PAD.encode(sig.to_der().as_bytes()),
        }
    }

    #[test]
    fn a_good_assertion_passes_and_returns_its_challenge() {
        let a = assertion(FLAG_UP | FLAG_UV, 0, "https://pc.example.ts.net:8443", &key());
        assert_eq!(check_assertion(&a, &device(), &cfg()).unwrap(), ("abc".to_string(), 0));
    }

    #[test]
    fn assertions_without_user_verification_wrong_origin_or_wrong_key_fail() {
        let origin = "https://pc.example.ts.net:8443";
        assert!(check_assertion(&assertion(FLAG_UP, 0, origin, &key()), &device(), &cfg()).is_err());
        assert!(
            check_assertion(&assertion(FLAG_UP | FLAG_UV, 0, "https://evil.example", &key()), &device(), &cfg())
                .is_err()
        );
        let other = SigningKey::from_slice(&[9u8; 32]).unwrap();
        assert!(check_assertion(&assertion(FLAG_UP | FLAG_UV, 0, origin, &other), &device(), &cfg()).is_err());
    }

    #[test]
    fn a_sign_count_that_goes_backwards_fails() {
        let origin = "https://pc.example.ts.net:8443";
        let mut d = device();
        d.sign_count = 5;
        assert!(check_assertion(&assertion(FLAG_UP | FLAG_UV, 5, origin, &key()), &d, &cfg()).is_err());
        assert!(check_assertion(&assertion(FLAG_UP | FLAG_UV, 0, origin, &key()), &d, &cfg()).is_err());
        assert_eq!(check_assertion(&assertion(FLAG_UP | FLAG_UV, 6, origin, &key()), &d, &cfg()).unwrap().1, 6);
    }

    #[test]
    fn registration_checks_rp_flags_and_credential_id() {
        let spki = key().verifying_key().to_public_key_der().unwrap().as_bytes().to_vec();
        let reg = |rp: &str, flags: u8, cred_in_ad: &[u8]| Registration {
            credential_id: URL_SAFE_NO_PAD.encode([1, 2, 3]),
            public_key: URL_SAFE_NO_PAD.encode(&spki),
            authenticator_data: URL_SAFE_NO_PAD.encode(auth_data(rp, flags, 0, Some(cred_in_ad))),
            client_data_json: cdj("webauthn.create", "xyz", "https://pc.example.ts.net:8443"),
        };
        let all = FLAG_UP | FLAG_UV | FLAG_AT;
        let (challenge, cred, key, _) = check_registration(&reg("pc.example.ts.net", all, &[1, 2, 3]), &cfg()).unwrap();
        assert_eq!((challenge.as_str(), cred, key), ("xyz", vec![1, 2, 3], spki.clone()));
        assert!(check_registration(&reg("other.ts.net", all, &[1, 2, 3]), &cfg()).is_err());
        assert!(check_registration(&reg("pc.example.ts.net", FLAG_UP | FLAG_AT, &[1, 2, 3]), &cfg()).is_err());
        assert!(check_registration(&reg("pc.example.ts.net", all, &[9, 9, 9]), &cfg()).is_err());
    }

    #[test]
    fn pair_codes_are_six_digits() {
        for _ in 0..50 {
            let c = pair_code();
            assert!(c.len() == 6 && c.bytes().all(|b| b.is_ascii_digit()), "{c}");
        }
    }

    #[test]
    fn mib_tcp_row_matches_native_endian_ipv4_bytes() {
        let peer = [127, 0, 0, 1];
        let proxy = [127, 0, 0, 1];
        let local_port = u32::from(40000u16.to_be());
        let remote_port = u32::from(41740u16.to_be());
        assert!(tcp_row_is_proxy_peer(
            ipv4_dword(peer),
            local_port,
            ipv4_dword(proxy),
            remote_port,
            (peer, 40000),
            (proxy, 41740),
        ));
        // 用錯 endian 讀出來的位址對不上，代理就會把真正的 Tailscale 連線全部擋掉
        if cfg!(target_endian = "little") {
            assert_ne!(ipv4_dword(peer), u32::from_be_bytes(peer));
            assert!(!tcp_row_is_proxy_peer(
                u32::from_be_bytes(peer),
                local_port,
                ipv4_dword(proxy),
                remote_port,
                (peer, 40000),
                (proxy, 41740),
            ));
        }
    }

    fn procs() -> Vec<PeerProc> {
        vec![
            PeerProc { pid: 100, parent: 4, name: "tailscaled.exe".into() },
            PeerProc { pid: 200, parent: 100, name: "tailscaled.exe".into() },
            PeerProc { pid: 300, parent: 4, name: "tailscaled.exe".into() },
            PeerProc { pid: 400, parent: 100, name: "other.exe".into() },
        ]
    }

    #[test]
    fn tailscale_service_pid_is_accepted() {
        assert!(tailscaled_peer_allowed(100, &procs(), Some(100)).is_ok());
    }

    #[test]
    fn child_of_tailscale_service_is_accepted() {
        assert!(tailscaled_peer_allowed(200, &procs(), Some(100)).is_ok());
    }

    #[test]
    fn other_tailscaled_that_is_not_the_service_child_is_rejected() {
        let err = tailscaled_peer_allowed(300, &procs(), Some(100)).unwrap_err();
        assert!(err.contains("pid 300"), "{err}");
        assert!(err.contains("tailscaled.exe"), "{err}");
        assert!(err.contains("parent 4"), "{err}");
        assert!(err.contains("service pid 100"), "{err}");
    }

    #[test]
    fn non_tailscaled_peer_is_rejected() {
        let err = tailscaled_peer_allowed(400, &procs(), Some(100)).unwrap_err();
        assert!(err.contains("pid 400"), "{err}");
        assert!(err.contains("other.exe"), "{err}");
    }

    #[test]
    fn missing_peer_pid_is_rejected() {
        let err = tailscaled_peer_allowed(999, &procs(), Some(100)).unwrap_err();
        assert!(err.contains("pid 999"), "{err}");
    }

    #[test]
    fn without_a_service_pid_any_tailscaled_name_is_accepted() {
        assert!(tailscaled_peer_allowed(300, &procs(), None).is_ok());
        assert!(tailscaled_peer_allowed(400, &procs(), None).is_err());
    }
}
