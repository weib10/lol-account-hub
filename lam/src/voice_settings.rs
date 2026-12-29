// 我的遊戲設定裡的隊伍語音：語音開關與按鍵說話的鍵。它們不在 PersistedSettings.json，存在帳號設定 `LCUPreferences/lol-premade-voice`，
// 所以另外存、另外寫（2026-12-28 實測過）。
// 按鍵說話的鍵在快捷鍵裡也有一份（`GameEvents/evtPushToTalk`），LoL 以語音設定為準：寫快捷鍵那份會被改回去，
// 所以先寫語音、等快捷鍵跟上，再寫設定檔，而且設定檔那邊不管這兩個鍵（`OWNED_KEYS`）。
// 麥克風、音量、靈敏度存在本機，本來就不分帳號，不碰。
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::app::{App, AppResult, ErrorKind, Event, err};
use crate::game_settings::{self as gs, Refused};
use crate::platform::{FromLeague, PatchError, SettingsRead, VoiceSettings};

/// 語音項目在項目代號（`Refused`）與差異清單裡的前兩欄
pub(crate) const TAG: &str = "voice";
pub(crate) const SECTION: &str = "lol-premade-voice";
const BACKUP_PREFIX: &str = "game_settings_voice_backup:";

/// 語音設定裡的鍵，與它在快捷鍵 `GameEvents` 裡的那份
const KEYS: [(&str, &str); 2] = [("pushToTalkKey", "evtPushToTalk"), ("pushToTalkTeamKey", "evtPushToTalkTeam")];

pub(crate) fn key(name: &str) -> Refused {
    (TAG.to_string(), SECTION.to_string(), name.to_string())
}

/// 存了語音設定時，設定檔那邊要略過的快捷鍵
pub(crate) fn owned_keys() -> Vec<Refused> {
    KEYS.iter().map(|(_, event)| ("input".to_string(), "GameEvents".to_string(), (*event).to_string())).collect()
}

/// LoL 會在這幾種「沒設按鍵」的寫法之間換，算一樣
fn same(a: &Value, b: &Value) -> bool {
    let unset = |v: &Value| v.is_null() || matches!(v.as_str(), Some("" | "[<Unbound>]"));
    a == b || unset(a) && unset(b)
}

/// 要寫的語音項目：`want` 裡跟 `now` 不一樣的。`now` 沒有的（讀不到）與 LoL 不收的不算
pub(crate) fn changes(now: &VoiceSettings, want: &VoiceSettings, skip: &[Refused]) -> VoiceSettings {
    want.iter()
        .filter(|(name, v)| now.get(*name).is_some_and(|n| !same(n, v)))
        .filter(|(name, _)| !skip.contains(&key(name)))
        .map(|(name, v)| (name.clone(), v.clone()))
        .collect()
}

/// 目前登入帳號的語音設定；讀不到、一項都沒有、或 LoL 登入的是別人回 Err
pub(crate) fn read(app: &App, puuid: &str) -> Result<VoiceSettings, String> {
    match app.riot.voice_settings()? {
        FromLeague { puuid: lcu, .. } if lcu != puuid => Err("LoL 登入的不是這個帳號".into()),
        FromLeague { data, .. } if data.is_empty() => Err("LoL 沒有回傳語音設定".into()),
        FromLeague { data, .. } => Ok(data),
    }
}

/// 要存的備份：目前的語音設定；已經是目標值、舊備份裡還是別的值的項目沿用舊備份（道理同 `game_settings::backup_file`）
fn backup_of(now: &VoiceSettings, want: &VoiceSettings, old: Option<&VoiceSettings>) -> VoiceSettings {
    let mut out = now.clone();
    for (name, w) in want {
        if let (Some(n), Some(o)) = (now.get(name), old.and_then(|o| o.get(name)))
            && same(n, w)
            && !same(n, o)
        {
            out.insert(name.clone(), o.clone());
        }
    }
    out
}

/// 某筆紀錄套用前的語音設定備份
pub(crate) fn backup(app: &App, account_id: &str) -> AppResult<Option<VoiceSettings>> {
    let data = app.store().meta(&format!("{BACKUP_PREFIX}{account_id}"))?;
    Ok(data.and_then(|d| serde_json::from_str(&d).ok()))
}

pub(crate) fn backup_key(account_id: &str) -> String {
    format!("{BACKUP_PREFIX}{account_id}")
}

/// 寫語音設定的結果。寫不成不擋其他遊戲設定，原因放在 `error`
#[derive(Default)]
pub(crate) struct Put {
    pub backed_up: bool,
    /// 讀回來確認改到的項數
    pub changed: usize,
    /// LoL 收了卻沒改成的項目
    pub left: Vec<Refused>,
    /// 送出了，但沒能確認的項數
    pub unconfirmed: usize,
    pub error: Option<String>,
}

/// 把 `want` 裡不一樣的語音項目寫進帳號，讀回來確認。`backup_for` 是要先備份原本設定的紀錄 id。
/// 鎖的順序同 `game_settings::put`：先備份（store 鎖），再拿工作鎖寫
pub(crate) fn put(
    app: &App,
    puuid: &str,
    want: &VoiceSettings,
    skip: &[Refused],
    backup_for: Option<&str>,
    what: &str,
) -> AppResult<Put> {
    if app.job().is_some_and(|j| !j.finished()) {
        return err(ErrorKind::Conflict, format!("切帳進行中，完成後再{what}"));
    }
    gs::loaded_settings(app, puuid, what)?;
    let failed = |e: String| {
        crate::log(&format!("{what}：隊伍語音沒有寫進去：{e}"));
        Ok(Put { error: Some(e), ..Put::default() })
    };
    let now = match read(app, puuid) {
        Ok(now) => now,
        Err(e) => return failed(e),
    };
    let todo = changes(&now, want, skip);
    if todo.is_empty() {
        return Ok(Put::default());
    }
    let previous = match backup_for {
        Some(id) => {
            let old = backup(app, id)?;
            let store = app.store();
            let previous = gs::backup_entry(&store, id, &backup_key(id))?;
            let data = serde_json::to_string(&backup_of(&now, want, old.as_ref())).map_err(|e| e.to_string())?;
            gs::put_back_backup(&store, id, &backup_key(id), (Some(data), Some(app.now())))?;
            Some((id, previous))
        }
        None => None,
    };
    let undo_backup = || {
        if let Some((id, previous)) = &previous
            && let Err(e) = gs::put_back_backup(&app.store(), id, &backup_key(id), previous.clone())
        {
            crate::log(&format!("{what}沒寫成，換不回原本的語音設定備份：{}", e.message));
        }
        app.emit(Event::Status);
    };
    let sent = {
        let slot = app.job.lock().unwrap_or_else(|p| p.into_inner());
        let ready = if slot.as_ref().is_some_and(|(j, _)| !j.finished()) {
            err(ErrorKind::Conflict, format!("切帳進行中，完成後再{what}"))
        } else {
            gs::not_in_game(app, &app.riot.league_state(), what)
        };
        ready.map(|()| app.riot.patch_voice_settings(puuid, &todo))
    };
    let backed_up = previous.is_some();
    match sent {
        Err(e) => {
            undo_backup();
            Err(e)
        }
        Ok(Err(PatchError::NotSent(e))) => {
            undo_backup();
            failed(e)
        }
        Ok(Err(PatchError::Unconfirmed(e))) => {
            crate::log(&format!("{what}：隊伍語音送出後沒能確認：{e}"));
            app.emit(Event::Status);
            Ok(Put { backed_up, unconfirmed: todo.len(), ..Put::default() })
        }
        Ok(Ok(())) => {
            app.emit(Event::Status);
            Ok(match confirm(app, puuid, &todo) {
                Some(c) => {
                    let pending = if c.shortcuts_pending { pending_not_already_left(&todo, &c.left) } else { 0 };
                    Put {
                        backed_up,
                        changed: todo.len().saturating_sub(c.left.len()).saturating_sub(pending),
                        left: c.left,
                        unconfirmed: pending,
                        ..Put::default()
                    }
                }
                None => Put { backed_up, unconfirmed: todo.len(), ..Put::default() },
            })
        }
    }
}

/// 讀回來確認的結果。語音值都到了、快捷鍵那份卻沒跟上時，`shortcuts_pending` 為真，不能當成全部成功
struct Confirm {
    left: Vec<Refused>,
    shortcuts_pending: bool,
}

/// 這次寫入裡有幾個按鍵說話的鍵（快捷鍵沒跟上時，這幾項算沒能確認）
fn ptt_count(todo: &VoiceSettings) -> usize {
    KEYS.iter().filter(|(name, _)| todo.contains_key(*name)).count()
}

/// 快捷鍵沒跟上、而且語音值已經改到的按鍵說話項數。語音值沒改到的已經算在 `left` 裡
fn pending_not_already_left(todo: &VoiceSettings, left: &[Refused]) -> usize {
    KEYS.iter().filter(|(name, _)| todo.contains_key(*name) && !left.contains(&key(name))).count()
}

/// 讀回來，直到全部改到、快捷鍵那份也跟上，或等不到為止。一直讀不到是 None
fn confirm(app: &App, puuid: &str, todo: &VoiceSettings) -> Option<Confirm> {
    let deadline = Instant::now() + app.timing.settings_flush;
    let mut last = None;
    loop {
        if let Ok(now) = read(app, puuid) {
            let missing: Vec<Refused> =
                todo.iter().filter(|(n, v)| !now.get(*n).is_some_and(|x| same(x, v))).map(|(n, _)| key(n)).collect();
            let follow = shortcuts_follow(app, puuid, todo);
            if missing.is_empty() && follow {
                return Some(Confirm { left: missing, shortcuts_pending: false });
            }
            // 別的語音項沒改到時，按鍵說話的語音值仍可能已經到了、快捷鍵卻沒跟上
            let ptt_ok = KEYS
                .iter()
                .filter(|(name, _)| todo.contains_key(*name))
                .all(|(name, _)| todo.get(*name).is_some_and(|v| now.get(*name).is_some_and(|x| same(x, v))));
            last = Some(Confirm { shortcuts_pending: ptt_ok && !follow && ptt_count(todo) > 0, left: missing });
        }
        if Instant::now() >= deadline {
            return last;
        }
        std::thread::sleep(Duration::from_millis(50).min(app.timing.settings_flush));
    }
}

/// 快捷鍵裡那份按鍵說話的鍵跟上了沒（之後寫設定檔會請 LoL 重讀，要等它換好）
fn shortcuts_follow(app: &App, puuid: &str, todo: &VoiceSettings) -> bool {
    let changed = KEYS.iter().filter_map(|(name, event)| Some((event, todo.get(*name)?))).collect::<Vec<_>>();
    if changed.is_empty() {
        return true;
    }
    match app.riot.game_settings() {
        Ok(SettingsRead::Loaded(FromLeague { puuid: lcu, data })) if lcu == puuid => changed
            .iter()
            .all(|(event, v)| same(data.input.pointer(&format!("/GameEvents/{event}")).unwrap_or(&Value::Null), v)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn voice(v: Value) -> VoiceSettings {
        v.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    #[test]
    fn only_readable_differing_voice_items_are_written_and_every_way_of_saying_no_key_is_the_same() {
        let now = voice(
            json!({ "autoJoin": false, "inputMode": "voiceActivity", "pushToTalkKey": null, "muteOnConnect": true }),
        );
        let want = voice(json!({ "autoJoin": true, "inputMode": "pushToTalk", "pushToTalkKey": "[<Unbound>]",
                                 "pushToTalkTeamKey": "[c]", "muteOnConnect": true }));
        // 讀不到的（pushToTalkTeamKey）不猜；LoL 不收的不再寫
        assert_eq!(changes(&now, &want, &[key("autoJoin")]), voice(json!({ "inputMode": "pushToTalk" })));
    }

    #[test]
    fn a_voice_backup_keeps_the_original_value_of_items_an_earlier_apply_already_changed() {
        let now = voice(json!({ "autoJoin": true, "pushToTalkKey": "[v]" }));
        let want = voice(json!({ "autoJoin": true, "pushToTalkKey": "[c]" }));
        let old = voice(json!({ "autoJoin": false, "pushToTalkKey": "[x]" }));
        assert_eq!(backup_of(&now, &want, Some(&old)), voice(json!({ "autoJoin": false, "pushToTalkKey": "[v]" })));
        assert_eq!(backup_of(&now, &want, None), now);
    }
}
