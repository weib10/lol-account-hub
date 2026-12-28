//! 還原前後的使用者資料差異。憑證只回報有無或版本不同，內容不進預覽回應。
use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::app::{AppResult, RestoreDifference, RestoreFieldDifference, RestorePreview, view};
use crate::model::{FieldDef, Group};
use crate::store::AccountRow;

/// 一邊（目前或備份）的群組與共用自訂欄位：帳號裡存的是 id，預覽要顯示名稱
pub(crate) struct Side<'a> {
    pub rows: &'a [AccountRow],
    pub groups: &'a [Group],
    pub fields: &'a [FieldDef],
}

fn visible(a: &AccountRow, groups: &[Group], defs: &[FieldDef]) -> AppResult<BTreeMap<String, Value>> {
    let value = serde_json::to_value(view(a)).map_err(|e| e.to_string())?;
    let mut fields: BTreeMap<String, Value> = value.as_object().unwrap().clone().into_iter().collect();
    for key in ["id", "match_history", "has_password"] {
        fields.remove(key);
    }
    fields.insert(
        "group_id".into(),
        groups.iter().find(|g| g.id == a.group_id).map(|g| Value::String(g.name.clone())).unwrap_or(Value::Null),
    );
    fields.remove("custom_fields");
    for (id, value) in &a.custom_fields {
        // 驗證過的資料每個值都指到存在的欄位；萬一沒有，用 id 標示而不是略過
        let name = defs.iter().find(|f| f.id == *id).map_or_else(|| format!("#{id}"), |f| f.name.clone());
        fields.insert(format!("custom:{name}"), Value::String(value.clone()));
    }
    Ok(fields)
}

fn fields(
    before: Option<&AccountRow>,
    after: Option<&AccountRow>,
    current: &Side,
    backup: &Side,
) -> AppResult<Vec<RestoreFieldDifference>> {
    let before_fields = before.map(|a| visible(a, current.groups, current.fields)).transpose()?.unwrap_or_default();
    let after_fields = after.map(|a| visible(a, backup.groups, backup.fields)).transpose()?.unwrap_or_default();
    let keys: BTreeSet<_> = before_fields.keys().chain(after_fields.keys()).collect();
    let mut out: Vec<_> = keys
        .into_iter()
        .filter_map(|key| {
            let before = before_fields.get(key).unwrap_or(&Value::Null);
            let after = after_fields.get(key).unwrap_or(&Value::Null);
            (before != after).then(|| RestoreFieldDifference {
                field: key.clone(),
                before: before.clone(),
                after: after.clone(),
            })
        })
        .collect();
    let secret = |present: bool| Value::String(if present { "有保存" } else { "未保存" }.into());
    let password_before = before.and_then(|a| a.password_enc.as_ref());
    let password_after = after.and_then(|a| a.password_enc.as_ref());
    if password_before != password_after {
        let both = password_before.is_some() && password_after.is_some();
        out.push(RestoreFieldDifference {
            field: "password".into(),
            before: if both {
                Value::String("目前版本（內容不顯示）".into())
            } else {
                secret(password_before.is_some())
            },
            after: if both {
                Value::String("備份版本（內容不同，不顯示）".into())
            } else {
                secret(password_after.is_some())
            },
        });
    }
    let login_before = before.and_then(|a| a.session.as_ref()).map(|s| (&s.blob_enc, &s.puuid));
    let login_after = after.and_then(|a| a.session.as_ref()).map(|s| (&s.blob_enc, &s.puuid));
    if login_before != login_after {
        let both = login_before.is_some() && login_after.is_some();
        out.push(RestoreFieldDifference {
            field: "login_state".into(),
            before: if both {
                Value::String("目前版本（內容不顯示）".into())
            } else {
                secret(login_before.is_some())
            },
            after: if both {
                Value::String("備份版本（內容不同，不顯示）".into())
            } else {
                secret(login_after.is_some())
            },
        });
    }
    Ok(out)
}

/// Token 綁定這次預覽的兩邊資料、群組與自訂欄位；還原在同一把 store 鎖內重算，避免預覽後有變更卻照舊還原。
pub(crate) fn build_restore_preview(
    name: &str,
    current_side: &Side,
    backup_side: &Side,
    damaged: Vec<String>,
) -> AppResult<RestorePreview> {
    let (current, backup) = (current_side.rows, backup_side.rows);
    let (current_groups, backup_groups) = (current_side.groups, backup_side.groups);
    let mut digest = Sha256::new();
    for side in [current_side, backup_side] {
        let rows = side.rows;
        for bytes in [
            serde_json::to_vec(side.groups).map_err(|e| e.to_string())?,
            serde_json::to_vec(side.fields).map_err(|e| e.to_string())?,
        ] {
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(bytes);
        }
        digest.update((rows.len() as u64).to_le_bytes());
        for a in rows {
            for bytes in [
                serde_json::to_vec(&view(a)).map_err(|e| e.to_string())?,
                a.password_enc.as_ref().map(|p| p.data.clone()).unwrap_or_default(),
                a.session.as_ref().map(|s| s.blob_enc.data.clone()).unwrap_or_default(),
                serde_json::to_vec(&a.session.as_ref().map(|s| (&s.puuid, s.captured_at)))
                    .map_err(|e| e.to_string())?,
            ] {
                digest.update((bytes.len() as u64).to_le_bytes());
                digest.update(bytes);
            }
        }
    }
    let mut details = Vec::new();
    for a in backup {
        let before = current.iter().find(|c| c.id == a.id);
        let fields = fields(before, Some(a), current_side, backup_side)?;
        if before.is_none() || !fields.is_empty() {
            details.push(RestoreDifference {
                name: a.nickname.clone(),
                action: if before.is_none() { "added" } else { "changed" },
                fields,
            });
        }
    }
    for a in current.iter().filter(|a| !backup.iter().any(|b| b.id == a.id)) {
        details.push(RestoreDifference {
            name: a.nickname.clone(),
            action: "removed",
            fields: fields(Some(a), None, current_side, backup_side)?,
        });
    }
    let mut group_changes = Vec::new();
    for g in backup_groups {
        let before = current_groups.iter().find(|c| c.id == g.id);
        if before.map(|c| c.name.as_str()) != Some(g.name.as_str()) {
            group_changes.push(RestoreDifference {
                name: g.name.clone(),
                action: if before.is_none() { "added" } else { "changed" },
                fields: vec![RestoreFieldDifference {
                    field: "group_name".into(),
                    before: before.map(|g| Value::String(g.name.clone())).unwrap_or(Value::Null),
                    after: Value::String(g.name.clone()),
                }],
            });
        }
    }
    for g in current_groups.iter().filter(|g| !backup_groups.iter().any(|b| b.id == g.id)) {
        group_changes.push(RestoreDifference {
            name: g.name.clone(),
            action: "removed",
            fields: vec![RestoreFieldDifference {
                field: "group_name".into(),
                before: Value::String(g.name.clone()),
                after: Value::Null,
            }],
        });
    }
    Ok(RestorePreview {
        name: name.into(),
        in_backup: backup.len(),
        current: current.len(),
        added: details.iter().filter(|d| d.action == "added").count(),
        removed: details.iter().filter(|d| d.action == "removed").count(),
        changed: details.iter().filter(|d| d.action == "changed").count(),
        damaged,
        details,
        group_changes,
        field_changes: field_changes(current_side.fields, backup_side.fields),
        token: digest.finalize().iter().map(|b| format!("{b:02x}")).collect(),
    })
}

/// 還原後會回來、會消失的共用自訂欄位。用名稱比（同 `model::name_key`）：還原 v7 的備份時欄位會重新編號，
/// 用 id 比的話同一個欄位會變成一消失一回來；改名就是舊名消失、新名回來。順序的差異不列。
fn field_changes(current: &[FieldDef], backup: &[FieldDef]) -> Vec<RestoreDifference> {
    let has = |list: &[FieldDef], f: &FieldDef| list.iter().any(|x| crate::model::same_name(&x.name, &f.name));
    let change = |f: &FieldDef, action, before: Value, after: Value| RestoreDifference {
        name: f.name.clone(),
        action,
        fields: vec![RestoreFieldDifference { field: "field_name".into(), before, after }],
    };
    let added =
        backup.iter().filter(|f| !has(current, f)).map(|f| change(f, "added", Value::Null, f.name.clone().into()));
    let removed =
        current.iter().filter(|f| !has(backup, f)).map(|f| change(f, "removed", f.name.clone().into(), Value::Null));
    added.chain(removed).collect()
}
