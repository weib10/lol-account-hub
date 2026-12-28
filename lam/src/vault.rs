// 憑證的金鑰。
// 每份密碼一把金鑰；登入狀態一把金鑰對應一個 Riot 帳號（puuid），重新保存時沿用。每把金鑰記著拿過它的紀錄（`Owner`）。
// 金鑰全部放在資料夾裡的金鑰圈 `keyring.dpapi`：整檔用 Keystore（正式版 DPAPI）包起來，不進備份；
// 資料庫與備份只存密文和它用的金鑰編號（隨機、不重用）。銷毀＝從金鑰圈刪掉金鑰，所有備份裡的那份密文同時解不開。
// 每筆密文 = 12 位元組 nonce + AES-256-GCM 密文。
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, Generate, Key, KeyInit};
use serde::{Deserialize, Serialize};

use crate::platform::Keystore;

const NONCE_LEN: usize = 12;
/// 金鑰圈檔（資料夾裡、accounts.db 旁邊）
pub const KEYRING_FILE: &str = "keyring.dpapi";

/// 一份加密的憑證：密文與它用的金鑰編號。`key` 是 None 的是第 10 版以前用已經退場的單一金鑰加密的，解不開（當作已銷毀）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sealed {
    pub key: Option<String>,
    pub data: Vec<u8>,
}

/// 解不開的原因
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unopened {
    /// 金鑰不在了：被銷毀（正常），當作沒有這份憑證
    Destroyed,
    /// 金鑰在、卻解不開：資料損毀
    Damaged,
}

/// 金鑰圈裡的一把金鑰
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    id: String,
    /// 32 位元組金鑰的十六進位
    key: String,
    #[serde(flatten)]
    owner: Owner,
}

/// 這把金鑰是什麼、哪些紀錄拿過它（`records`：在資料庫裡保存過用它加密的憑證的紀錄，只增不減）。
/// 銷毀一筆紀錄的憑證時，刪掉它拿過的金鑰，不看資料庫當下有沒有密文：被還原舊備份弄不見、只剩在舊備份裡的那份也解不開；
/// 也不看金鑰後來被搬到哪一筆：還原舊備份之後同一份密文可能又回到原本那筆名下（旅程 seed 93）
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Owner {
    /// 密碼
    Password { records: Vec<String> },
    /// 一個 Riot 帳號的登入狀態
    Login { puuid: String, records: Vec<String> },
}

impl Owner {
    fn records(&self) -> &[String] {
        match self {
            Owner::Password { records } | Owner::Login { records, .. } => records,
        }
    }

    /// 記下 `record` 拿過這把金鑰；回傳有沒有改
    fn hold(&mut self, record: &str) -> bool {
        let records = match self {
            Owner::Password { records } | Owner::Login { records, .. } => records,
        };
        if records.iter().any(|r| r == record) {
            return false;
        }
        records.push(record.to_string());
        true
    }
}

/// 金鑰圈的內容。`id` 是這個金鑰圈的編號，資料庫的 meta 記著它（見 `App::new`）：換成別次安裝的金鑰圈會被發現
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ring {
    v: u32,
    id: String,
    keys: Vec<Entry>,
}

fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).expect("OS random source unavailable");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| s.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok())).collect()
}

fn cipher_of(hex: &str) -> Option<Aes256Gcm> {
    Aes256Gcm::new_from_slice(&from_hex(hex)?).ok()
}

fn seal_with(cipher: &Aes256Gcm, plain: &[u8]) -> Vec<u8> {
    let nonce = aes_gcm::Nonce::generate();
    let mut out = nonce.to_vec();
    out.extend(cipher.encrypt(&nonce, plain).expect("AES-GCM encryption cannot fail for in-memory input"));
    out
}

fn open_with(cipher: &Aes256Gcm, sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < NONCE_LEN {
        return None;
    }
    let (nonce, body) = sealed.split_at(NONCE_LEN);
    let nonce = aes_gcm::Nonce::try_from(nonce).ok()?;
    cipher.decrypt(&nonce, body).ok()
}

impl Ring {
    fn new() -> Ring {
        Ring { v: 1, id: random_hex(16), keys: Vec::new() }
    }

    fn add(&mut self, owner: Owner) -> &Entry {
        let key = Key::<Aes256Gcm>::generate();
        self.keys.push(Entry { id: random_hex(16), key: key.iter().map(|b| format!("{b:02x}")).collect(), owner });
        self.keys.last().expect("just pushed")
    }

    fn seal(entry: &Entry, plain: &[u8]) -> Sealed {
        let cipher = cipher_of(&entry.key).expect("keys in the ring are valid");
        Sealed { key: Some(entry.id.clone()), data: seal_with(&cipher, plain) }
    }

    /// 新的密碼一律配新的金鑰（`record` 拿著）：舊的那把留著，升級前、改密碼前的備份照樣解得開
    pub fn seal_password(&mut self, record: &str, plain: &[u8]) -> Sealed {
        let entry = self.add(Owner::Password { records: vec![record.into()] }).clone();
        Ring::seal(&entry, plain)
    }

    /// 登入狀態用這個帳號（puuid）的金鑰；還沒有才配一把。記下 `record` 拿過它（見 `forget_login`）
    pub fn seal_login(&mut self, puuid: &str, record: &str, plain: &[u8]) -> Sealed {
        let found = self.keys.iter_mut().find(|e| matches!(&e.owner, Owner::Login { puuid: p, .. } if p == puuid));
        let entry = match found {
            Some(e) => {
                e.owner.hold(record);
                e.clone()
            }
            None => self.add(Owner::Login { puuid: puuid.into(), records: vec![record.into()] }).clone(),
        };
        Ring::seal(&entry, plain)
    }

    /// 銷毀 `record` 的密碼：刪掉它現在用的金鑰（`current`），以及它拿過、但資料庫裡沒有別筆正在用（`used_elsewhere`）的金鑰。
    /// 後者涵蓋資料庫已經看不到、只剩在舊備份裡的密碼（例如被還原舊備份弄不見的）。回傳刪了幾把
    pub fn forget_password(&mut self, record: &str, current: Option<&str>, used_elsewhere: &HashSet<String>) -> usize {
        let before = self.keys.len();
        self.keys.retain(|e| {
            let held = matches!(&e.owner, Owner::Password { records } if records.iter().any(|r| r == record))
                && !used_elsewhere.contains(&e.id);
            !(held || Some(e.id.as_str()) == current)
        });
        before - self.keys.len()
    }

    /// 銷毀 `record` 的登入狀態：刪掉它現在保存的那個帳號（`puuid`）的金鑰，以及它保存過、
    /// 但現在沒有別筆保存著那個帳號（`held_elsewhere`）的金鑰。回傳刪了幾把
    pub fn forget_login(&mut self, record: &str, puuid: Option<&str>, held_elsewhere: &HashSet<String>) -> usize {
        let before = self.keys.len();
        self.keys.retain(|e| match &e.owner {
            Owner::Login { puuid: p, records } => {
                !(Some(p.as_str()) == puuid || (records.iter().any(|r| r == record) && !held_elsewhere.contains(p)))
            }
            Owner::Password { .. } => true,
        });
        before - self.keys.len()
    }

    /// 密碼隨登入帳號從 `from` 搬到 `to`（連結目前登入）：`from` 拿過的密碼金鑰都記成 `to` 也拿過，
    /// 之後銷毀 `to` 的密碼時，舊備份裡 `from` 名下的同一個登入帳號的密碼一起解不開（`from` 照樣算拿過）
    pub fn move_passwords(&mut self, from: &str, to: &str) {
        for e in &mut self.keys {
            if matches!(&e.owner, Owner::Password { records } if records.iter().any(|r| r == from)) {
                e.owner.hold(to);
            }
        }
    }

    /// 資料庫（或要換上的還原副本）裡每一筆拿著的金鑰：（金鑰編號、紀錄）。還原舊備份、照拒絕啟動訊息換回舊的資料庫之後，
    /// 同一份密文可能回到別筆名下；記下來，之後銷毀那筆時一起刪（見 `forget_password`）。金鑰不在的略過
    pub fn hold(&mut self, held: &[(String, String)]) {
        for (key, record) in held {
            if let Some(e) = self.keys.iter_mut().find(|e| e.id == *key) {
                e.owner.hold(record);
            }
        }
    }

    fn find(&self, id: &str) -> Option<&Entry> {
        self.keys.iter().find(|e| e.id == id)
    }

    /// 拿過這把金鑰的紀錄（測試用）
    pub fn holders_of(&self, id: &str) -> Vec<String> {
        self.find(id).map(|e| e.owner.records().to_vec()).unwrap_or_default()
    }
}

/// 金鑰：金鑰圈（`keyring.dpapi`）
pub struct Keys {
    dir: PathBuf,
    keystore: Arc<dyn Keystore>,
    /// 金鑰圈；None 是檔案還不在（全新的資料夾）
    ring: Mutex<Option<Ring>>,
}

impl Keys {
    /// 讀 `dir` 裡的金鑰圈，什麼都不寫。金鑰圈在卻讀不了是錯誤（呼叫端拒絕啟動）
    pub fn load(dir: &Path, keystore: Arc<dyn Keystore>) -> Result<Keys, String> {
        let path = dir.join(KEYRING_FILE);
        let ring = match std::fs::read(&path) {
            Ok(wrapped) => {
                let plain = keystore.unprotect(&wrapped).map_err(|e| {
                    format!(
                        "金鑰圈 {KEYRING_FILE} 打不開（{e}）：可能是別的 Windows 使用者或別台電腦的，也可能檔案壞了"
                    )
                })?;
                let ring: Ring = serde_json::from_slice(&plain)
                    .ok()
                    .filter(|r: &Ring| r.v == 1 && r.keys.iter().all(|e| cipher_of(&e.key).is_some()))
                    .ok_or_else(|| format!("金鑰圈 {KEYRING_FILE} 的內容讀不懂（檔案壞了）"))?;
                Some(ring)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("讀不到金鑰圈 {KEYRING_FILE}：{e}")),
        };
        Ok(Keys { dir: dir.to_path_buf(), keystore, ring: Mutex::new(ring) })
    }

    fn ring(&self) -> std::sync::MutexGuard<'_, Option<Ring>> {
        self.ring.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 金鑰圈的編號；檔案還不在是 None
    pub fn ring_id(&self) -> Option<String> {
        self.ring().as_ref().map(|r| r.id.clone())
    }

    /// 金鑰圈檔不在就建一個空的（落盤）。回傳它的編號
    pub fn ensure_ring(&self) -> Result<String, String> {
        self.update(|_| ())?;
        Ok(self.ring_id().expect("ensured"))
    }

    /// 改金鑰圈：在複本上改，有改（或檔案還不在）就先整份寫進暫存檔、落盤、改名換上，成功才換掉記憶體裡的那份。
    /// 寫不進去時金鑰圈維持原樣（呼叫端不寫資料庫）
    pub fn update<T>(&self, f: impl FnOnce(&mut Ring) -> T) -> Result<T, String> {
        let mut guard = self.ring();
        let existed = guard.is_some();
        let mut ring = guard.clone().unwrap_or_else(Ring::new);
        let before = serde_json::to_vec(&ring).expect("ring serializes");
        let out = f(&mut ring);
        let after = serde_json::to_vec(&ring).expect("ring serializes");
        if existed && before == after {
            return Ok(out);
        }
        self.write(&after)?;
        *guard = Some(ring);
        Ok(out)
    }

    fn write(&self, plain: &[u8]) -> Result<(), String> {
        use std::io::Write;
        let path = self.dir.join(KEYRING_FILE);
        let tmp = self.dir.join(format!("{KEYRING_FILE}.tmp"));
        let wrapped = self.keystore.protect(plain)?;
        let written = (|| {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&wrapped)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, &path)
        })();
        written.map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            crate::log(&format!("金鑰圈寫不進 {}：{e}", path.display()));
            format!("金鑰圈 {KEYRING_FILE} 寫不進去（詳情記在 lam.log）")
        })
    }

    /// 當機留下的金鑰圈暫存檔（寫到一半）：裡面沒有比正式檔多的東西，刪掉
    pub fn clean_leftovers(&self) {
        let _ = std::fs::remove_file(self.dir.join(format!("{KEYRING_FILE}.tmp")));
    }

    pub fn seal_password(&self, record: &str, plain: &[u8]) -> Result<Sealed, String> {
        self.update(|r| r.seal_password(record, plain))
    }

    pub fn seal_login(&self, puuid: &str, record: &str, plain: &[u8]) -> Result<Sealed, String> {
        self.update(|r| r.seal_login(puuid, record, plain))
    }

    /// 解開一份憑證。金鑰不在是 `Destroyed`（被銷毀了，當作沒有），金鑰在卻解不開是 `Damaged`（資料損毀）
    pub fn open(&self, s: &Sealed) -> Result<Vec<u8>, Unopened> {
        let id = s.key.as_ref().ok_or(Unopened::Destroyed)?;
        let ring = self.ring();
        let entry = ring.as_ref().and_then(|r| r.find(id)).ok_or(Unopened::Destroyed)?;
        open_with(&cipher_of(&entry.key).expect("keys in the ring are valid"), &s.data).ok_or(Unopened::Damaged)
    }

    pub fn open_string(&self, s: &Sealed) -> Result<String, String> {
        let plain = self.open(s).map_err(|e| match e {
            Unopened::Destroyed => "這份憑證已經銷毀".to_string(),
            Unopened::Damaged => "解密失敗（資料損毀）".to_string(),
        })?;
        String::from_utf8(plain).map_err(|_| "解密結果不是文字".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::FakeKeystore;

    fn keys(dir: &Path) -> Keys {
        Keys::load(dir, Arc::new(FakeKeystore)).unwrap()
    }

    /// 金鑰圈用真的 DPAPI 包（其他測試都用假的 Keystore）：寫進去、重新讀出來、解得開；銷毀後重讀也解不開。
    /// 金鑰多的時候整檔大得多，也一起驗
    #[cfg(windows)]
    #[test]
    fn the_keyring_round_trips_through_real_dpapi() {
        let dir = tempfile::tempdir().unwrap();
        let real = || Keys::load(dir.path(), Arc::new(crate::win::system::Dpapi)).unwrap();
        let k = real();
        let password = k.seal_password("a", "密碼-1".as_bytes()).unwrap();
        let login = k.seal_login("puuid-1", "a", &vec![7u8; 64 * 1024]).unwrap();
        for i in 0..200 {
            k.seal_password(&format!("r{i}"), b"x").unwrap();
        }
        let again = real();
        assert_eq!(again.ring_id(), k.ring_id());
        assert_eq!(again.open(&password).unwrap(), "密碼-1".as_bytes());
        assert_eq!(again.open(&login).unwrap(), vec![7u8; 64 * 1024]);
        again.update(|r| r.forget_password("a", password.key.as_deref(), &HashSet::new())).unwrap();
        let after = real();
        assert_eq!(after.open(&password), Err(Unopened::Destroyed));
        assert_eq!(after.open(&login).unwrap(), vec![7u8; 64 * 1024]);
        assert!(!dir.path().join(format!("{KEYRING_FILE}.tmp")).exists());
    }

    #[test]
    fn a_destroyed_key_makes_every_copy_unreadable_and_a_new_one_gets_a_new_id() {
        let dir = tempfile::tempdir().unwrap();
        let k = keys(dir.path());
        let old = k.seal_password("a", b"pw-1").unwrap();
        let copy = old.clone();
        assert_eq!(k.open(&copy).unwrap(), b"pw-1");
        k.update(|r| r.forget_password("a", old.key.as_deref(), &HashSet::new())).unwrap();
        assert_eq!(k.open(&copy), Err(Unopened::Destroyed));
        let new = k.seal_password("a", b"pw-1").unwrap();
        assert_ne!(new.key, old.key);
        // 重開後一樣
        let k = keys(dir.path());
        assert_eq!(k.open(&copy), Err(Unopened::Destroyed));
        assert_eq!(k.open(&new).unwrap(), b"pw-1");
    }

    #[test]
    fn a_login_key_is_reused_per_account_until_it_is_destroyed() {
        let dir = tempfile::tempdir().unwrap();
        let k = keys(dir.path());
        let first = k.seal_login("p1", "a", b"blob-1").unwrap();
        let rotated = k.seal_login("p1", "b", b"blob-2").unwrap();
        assert_eq!(first.key, rotated.key, "token rotation keeps the key, so older backups still open");
        assert_eq!(k.open(&first).unwrap(), b"blob-1");
        // b 正保存著這個帳號：銷毀 a 的登入（a 現在沒有登入）不碰它
        let held: HashSet<String> = ["p1".to_string()].into();
        k.update(|r| r.forget_login("a", None, &held)).unwrap();
        assert!(k.open(&first).is_ok());
        // 沒有別筆保存著它：a 拿過，銷毀 a 就刪
        k.update(|r| r.forget_login("a", None, &HashSet::new())).unwrap();
        assert_eq!(k.open(&first), Err(Unopened::Destroyed));
        assert_ne!(k.seal_login("p1", "b", b"blob-3").unwrap().key, first.key);
    }

    #[test]
    fn keys_still_used_by_another_record_are_not_forgotten_through_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let k = keys(dir.path());
        let pw = k.seal_password("a", b"pw").unwrap();
        let login = k.seal_login("p1", "a", b"blob").unwrap();
        let used: HashSet<String> = [pw.key.clone().unwrap()].into();
        let held: HashSet<String> = ["p1".to_string()].into();
        k.update(|r| {
            r.forget_password("a", None, &used);
            r.forget_login("a", None, &held);
        })
        .unwrap();
        assert!(k.open(&pw).is_ok() && k.open(&login).is_ok());
    }

    /// 密碼從 q 搬到 t 之後又回到 q（還原舊備份），q 改了新密碼再刪：q 拿過的舊金鑰也刪（旅程 seed 93）
    #[test]
    fn every_key_a_record_ever_held_goes_when_its_password_is_destroyed() {
        let dir = tempfile::tempdir().unwrap();
        let k = keys(dir.path());
        let old = k.seal_password("q", b"pw-1").unwrap();
        let id = old.key.clone().unwrap();
        k.update(|r| r.move_passwords("q", "t")).unwrap();
        k.update(|r| r.hold(&[(id.clone(), "q".to_string())])).unwrap();
        assert_eq!(k.update(|r| r.holders_of(&id)).unwrap(), ["q", "t"]);
        let new = k.seal_password("q", b"pw-2").unwrap();
        k.update(|r| r.forget_password("q", new.key.as_deref(), &HashSet::new())).unwrap();
        assert_eq!(k.open(&old), Err(Unopened::Destroyed));
        assert_eq!(k.open(&new), Err(Unopened::Destroyed));
    }

    #[test]
    fn a_damaged_ciphertext_is_told_apart_from_a_destroyed_key() {
        let dir = tempfile::tempdir().unwrap();
        let k = keys(dir.path());
        let mut s = k.seal_password("a", b"pw").unwrap();
        let n = s.data.len() - 1;
        s.data[n] ^= 1;
        assert_eq!(k.open(&s), Err(Unopened::Damaged));
        assert_eq!(k.open(&Sealed { key: Some("00".repeat(16)), data: s.data.clone() }), Err(Unopened::Destroyed));
        // 沒有舊金鑰：升級前格式的密文算已銷毀
        assert_eq!(k.open(&Sealed { key: None, data: s.data }), Err(Unopened::Destroyed));
    }

    #[test]
    fn an_unreadable_keyring_is_an_error_and_a_failed_write_keeps_the_old_ring() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(KEYRING_FILE), b"not protected").unwrap();
        assert!(Keys::load(dir.path(), Arc::new(FakeKeystore)).is_err());
        std::fs::remove_file(dir.path().join(KEYRING_FILE)).unwrap();
        let k = keys(dir.path());
        let s = k.seal_password("a", b"pw").unwrap();
        // 金鑰圈的位置變成資料夾：換不上
        std::fs::remove_file(dir.path().join(KEYRING_FILE)).unwrap();
        std::fs::create_dir(dir.path().join(KEYRING_FILE)).unwrap();
        assert!(k.update(|r| r.forget_password("a", s.key.as_deref(), &HashSet::new())).is_err());
        assert!(k.open(&s).is_ok(), "the in-memory ring is unchanged after a failed write");
    }
}
