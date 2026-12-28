// 帳號紀錄的型別與規則（牌位順序、目標驗證、生命週期轉換）。
// 這裡只有純資料與純函式；存取、加密與副作用在 store／app。
use serde::{Deserialize, Serialize};

/// 生命週期：使用中或封存。封存的帳號從主清單隱藏，憑證照樣保留，之後能復原；怎麼分類交給使用者自訂的群組。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Lifecycle {
    Active,
    Archived,
}

impl Lifecycle {
    pub fn as_str(self) -> &'static str {
        match self {
            Lifecycle::Active => "Active",
            Lifecycle::Archived => "Archived",
        }
    }

    pub fn parse(s: &str) -> Option<Lifecycle> {
        Some(match s {
            "Active" => Lifecycle::Active,
            "Archived" => Lifecycle::Archived,
            _ => return None,
        })
    }
}

/// 使用者自訂的帳號群組；每個帳號屬於一個群組，預設群組不能刪除。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Group {
    pub id: i64,
    pub name: String,
}

pub const DEFAULT_GROUP: i64 = 1;

/// 全部帳號共用的自訂欄位：名稱只記在這裡，帳號裡的值以欄位 id 對應（改名不用動帳號）。清單的順序就是顯示順序。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FieldDef {
    pub id: i64,
    pub name: String,
}

/// 新增欄位的上限、欄位名稱與內容的長度上限
pub const MAX_FIELDS: usize = 30;
pub const MAX_FIELD_NAME: usize = 30;
pub const MAX_FIELD_VALUE: usize = 1000;

/// 規格的轉換表：使用中 ⇄ 封存，兩個方向都不動憑證。
pub fn transition(from: Lifecycle, to: Lifecycle) -> Result<Lifecycle, String> {
    if from == to {
        return Err(format!("帳號已經是「{}」", label(to)));
    }
    Ok(to)
}

/// 比對登入帳號、Riot ID、群組名稱用的鍵：Unicode 正規化（NFC）後轉小寫。
/// 新增、編輯、匯入、切帳核對身分都用這一個，「Äpfel」「äpfel」「A＋分音符」視為同一個。
pub fn name_key(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    s.trim().nfc().collect::<String>().to_lowercase().nfc().collect()
}

pub fn same_name(a: &str, b: &str) -> bool {
    name_key(a) == name_key(b)
}

pub fn label(l: Lifecycle) -> &'static str {
    match l {
        Lifecycle::Active => "使用中",
        Lifecycle::Archived => "封存",
    }
}

pub const TIERS: [&str; 10] =
    ["IRON", "BRONZE", "SILVER", "GOLD", "PLATINUM", "EMERALD", "DIAMOND", "MASTER", "GRANDMASTER", "CHALLENGER"];
pub const DIVISIONS: [&str; 4] = ["IV", "III", "II", "I"];

fn tier_index(tier: &str) -> Option<usize> {
    TIERS.iter().position(|t| *t == tier)
}

fn is_apex(tier: &str) -> bool {
    matches!(tier, "MASTER" | "GRANDMASTER" | "CHALLENGER")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    pub tier: String,
    #[serde(default)]
    pub division: Option<String>,
    #[serde(default)]
    pub lp: Option<i32>,
}

impl Goal {
    /// 擋掉不存在的組合：大師以上沒有階級；有 LP 就要有階級（或是大師以上）。
    pub fn validate(&self) -> Result<(), String> {
        if tier_index(&self.tier).is_none() {
            return Err(format!("沒有「{}」這個牌位", self.tier));
        }
        let apex = is_apex(&self.tier);
        match (&self.division, apex) {
            (Some(_), true) => return Err("大師以上沒有階級".into()),
            (Some(d), false) if !DIVISIONS.contains(&d.as_str()) => return Err(format!("沒有「{d}」這個階級")),
            _ => {}
        }
        if let Some(lp) = self.lp {
            if !apex && self.division.is_none() {
                return Err("要填 LP 請先選階級".into());
            }
            let max = if apex { 5000 } else { 100 };
            if !(0..=max).contains(&lp) {
                return Err(format!("LP 要在 0 到 {max} 之間"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RankState {
    NotFetched,
    Unranked,
    Ranked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankError {
    pub at: i64,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankSnapshot {
    pub state: RankState,
    pub tier: Option<String>,
    pub division: Option<String>,
    pub lp: Option<i32>,
    /// 這一季這個佇列的勝場、敗場（LCU 的 `wins`／`losses`）。只在有牌位時記；舊資料沒有這兩欄時是空的
    #[serde(default)]
    pub wins: Option<u32>,
    #[serde(default)]
    pub losses: Option<u32>,
    /// 讀到的那時還有幾天不打排位就開始扣分（積分衰退；0 是已經在扣）。鑽石以上才有，不會衰退或沒讀到是空的
    #[serde(default)]
    pub decay_days: Option<u32>,
    /// `decay_days` 是什麼時候讀到的：牌位讀到了、天數沒讀到時沿用舊的，所以跟 `synced_at` 分開記
    #[serde(default)]
    pub decay_read_at: Option<i64>,
    /// 只在成功時更新
    pub synced_at: Option<i64>,
    pub last_error: Option<RankError>,
}

impl Default for RankSnapshot {
    fn default() -> Self {
        RankSnapshot {
            state: RankState::NotFetched,
            tier: None,
            division: None,
            lp: None,
            wins: None,
            losses: None,
            decay_days: None,
            decay_read_at: None,
            synced_at: None,
            last_error: None,
        }
    }
}

/// 帳號狀態快照：這個帳號上次登入時從 LoL 讀到的資料。
/// 讀不到的欄位保留舊值，`last_error` 記哪些沒讀到；有任何欄位讀到才更新 `synced_at`。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub level: Option<u32>,
    pub blue_essence: Option<i64>,
    pub rp: Option<i64>,
    pub champions: Option<u32>,
    pub skins: Option<u32>,
    pub honor_level: Option<i32>,
    pub banned: Option<bool>,
    /// 停權到什麼時候（毫秒），跟 `banned` 一起更新；沒停權、永久停權或只知道有停權時是空的
    #[serde(default)]
    pub ban_until: Option<i64>,
    /// Riot 說是永久停權
    #[serde(default)]
    pub ban_permanent: bool,
    pub chat_restricted: Option<bool>,
    pub ranked_restricted: Option<bool>,
    pub warnings: Option<Vec<String>>,
    pub synced_at: Option<i64>,
    pub last_error: Option<RankError>,
    /// 停權與限制各自上次讀到的時間（規格 v1.4）：`synced_at` 是整份快照任一項讀到就更新，沒讀到的那項其實比它舊
    #[serde(default)]
    pub read_at: PenaltyReadAt,
    /// 聊天限制的細節，跟 `chat_restricted` 同一次讀到、一起更新：到期時間（毫秒；按場數算或沒有限制時是空的）
    #[serde(default)]
    pub chat_until: Option<i64>,
    /// 聊天限制還剩幾場（按時間算或沒有限制時是空的）
    #[serde(default)]
    pub chat_games: Option<u32>,
    /// 行為警告卡帶的處罰，跟 `warnings` 同一次讀到、一起更新
    #[serde(default)]
    pub penalties: Vec<Penalty>,
}

impl StatusSnapshot {
    /// 寫進停權。`detail` 是這次從 Riot Client 讀到的期限；只知道有停權（LCU 只回有沒有）時沿用上次的，
    /// 除非上次那個期限已經過了（那是另一次停權，期限不知道）
    pub fn set_ban(&mut self, banned: bool, detail: Option<GameBan>, now: i64) {
        self.banned = Some(banned);
        match detail {
            Some(d) if banned => (self.ban_until, self.ban_permanent) = (d.until, d.until.is_none()),
            _ if !banned => (self.ban_until, self.ban_permanent) = (None, false),
            _ => self.ban_until = self.ban_until.filter(|t| *t > now),
        }
    }
}

/// Riot Client 回報的 LoL 停權，還在生效的才算。`until` 是到期時間（毫秒），空的是永久
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GameBan {
    pub until: Option<i64>,
}

/// 行為警告卡上的一項處罰（LCU `/lol-player-behavior/v3/reform-cards` 的 `data.penalties`）。
/// 只留畫面要說明的欄位；對局編號與聊天紀錄不存
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Penalty {
    /// LCU 的 `penaltyType`，例如 TEXT_CHAT_RESTRICTION、REPUTATION_LIMIT
    pub kind: String,
    /// 這張卡的違規類別（`transgressionCategory`）
    pub category: Option<String>,
    /// 處罰開始的時間（毫秒）
    pub at: Option<i64>,
    /// 到期時間（毫秒）：有期間的處罰才有
    pub until: Option<i64>,
    pub permanent: bool,
    /// 要打幾場符合資格的對局才解除
    pub games: Option<u32>,
    /// 處罰後、處罰前的等級（榮譽等級上限這類處罰才有）
    pub level: Option<i32>,
    pub prev_level: Option<i32>,
}

/// 停權、聊天限制、排位限制、行為警告各自上次讀到的時間（毫秒）。舊資料沒有這欄時是空的
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PenaltyReadAt {
    pub banned: Option<i64>,
    pub chat_restricted: Option<i64>,
    pub ranked_restricted: Option<i64>,
    pub warnings: Option<i64>,
}

/// 積分衰退：鑽石以上太久沒打排位會扣分
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Decay {
    /// 不會衰退（鑽石以下，或 LoL 說不會扣）
    #[default]
    None,
    /// 還有幾天開始扣分，0 是已經在扣
    Days(u32),
    /// 這個牌位會衰退，但這次沒讀到天數（LoL 剛開時牌位先到、天數晚到）
    Unread,
}

/// 從客戶端讀到的一個佇列的牌位。`None` 代表未定級。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RankValue {
    pub tier: String,
    pub division: Option<String>,
    pub lp: i32,
    /// 這一季的勝場、敗場：讀不到（缺欄位、數字不對）是空的，不影響牌位本身
    pub wins: Option<u32>,
    pub losses: Option<u32>,
    pub decay: Decay,
}

/// 目標是否達成：未填 LP 時達到目標階級即算；只有牌位就比牌位。
pub fn goal_met(goal: &Goal, rank: &RankSnapshot) -> Option<bool> {
    if rank.state == RankState::NotFetched {
        return None;
    }
    let Some(tier) = rank.tier.as_deref() else { return Some(false) };
    let (Some(cur_t), Some(goal_t)) = (tier_index(tier), tier_index(&goal.tier)) else { return None };
    if cur_t != goal_t || goal.division.is_none() && !is_apex(&goal.tier) {
        return Some(cur_t >= goal_t);
    }
    if !is_apex(&goal.tier) {
        let div_index = |d: &Option<String>| d.as_deref().and_then(|d| DIVISIONS.iter().position(|x| *x == d));
        let (Some(cur_d), Some(goal_d)) = (div_index(&rank.division), div_index(&goal.division)) else { return None };
        if cur_d != goal_d {
            return Some(cur_d > goal_d);
        }
    }
    Some(goal.lp.is_none_or(|lp| rank.lp.unwrap_or(0) >= lp))
}

/// 離目標還差約多少 LP（畫面的「還差約 N LP」與進度條用）：每階 100、每牌 400，大師以上接在鑽石 I 之後；已達標是 0。
/// 算不出來是 None：沒讀過或沒定級、牌位不認得，或目標是大師以上而目前不在同一個牌位（大師以上看 LP 與排名，不是接著鑽石算的固定距離）
pub fn goal_left(goal: &Goal, rank: &RankSnapshot) -> Option<i32> {
    if goal_met(goal, rank) == Some(true) {
        return Some(0);
    }
    if rank.state != RankState::Ranked || (is_apex(&goal.tier) && rank.tier.as_deref() != Some(goal.tier.as_str())) {
        return None;
    }
    let score = |tier: &str, division: Option<&str>, lp: i32| {
        let t = i32::try_from(tier_index(tier)?).ok()? * 400;
        if is_apex(tier) {
            return Some(t + lp);
        }
        let d = DIVISIONS.iter().position(|x| *x == division.unwrap_or("IV"))?;
        Some(t + i32::try_from(d).ok()? * 100 + lp)
    };
    let cur = score(rank.tier.as_deref()?, rank.division.as_deref(), rank.lp.unwrap_or(0))?;
    let target = score(&goal.tier, goal.division.as_deref(), goal.lp.unwrap_or(0))?;
    Some((target - cur).max(0))
}

pub fn validate_rank_value(v: &RankValue) -> Result<(), String> {
    Goal { tier: v.tier.clone(), division: v.division.clone(), lp: None }.validate()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionStatus {
    Linked,
    Expired,
}

/// 清單用的帳號資料：沒有任何密碼或登入狀態內容。
#[derive(Clone, Debug, Serialize)]
pub struct AccountView {
    pub id: String,
    pub nickname: String,
    pub nickname_auto: bool,
    pub lock_reason: Option<String>,
    /// 欄位 id → 值（JSON 的鍵是 id 的字串）；沒填的欄位不在裡面
    pub custom_fields: std::collections::BTreeMap<i64, String>,
    pub riot_id: Option<String>,
    pub region: Option<String>,
    pub login_name: Option<String>,
    pub has_password: bool,
    pub group_id: i64,
    pub lifecycle: Lifecycle,
    pub pinned: bool,
    pub notes: String,
    /// 自訂戰績連結（取代產生的 OP.GG 連結；欄位沿用舊名）
    pub opgg_url: Option<String>,
    /// 依 Riot ID 與區服產生的戰績連結（含自訂的），見 `match_history::links`
    pub match_history: Vec<crate::match_history::Link>,
    pub goal_solo: Option<Goal>,
    pub goal_flex: Option<Goal>,
    pub goal_solo_met: Option<bool>,
    pub goal_flex_met: Option<bool>,
    /// 離目標還差約多少 LP（見 `goal_left`）；沒有目標或算不出來是 null
    pub goal_solo_left: Option<i32>,
    pub goal_flex_left: Option<i32>,
    pub rank_solo: RankSnapshot,
    pub rank_flex: RankSnapshot,
    pub status: StatusSnapshot,
    pub session: Option<SessionStatus>,
    pub session_verified_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(t: &str, d: Option<&str>, lp: Option<i32>) -> Goal {
        Goal { tier: t.into(), division: d.map(Into::into), lp }
    }

    fn r(t: &str, d: Option<&str>, lp: i32) -> RankSnapshot {
        RankSnapshot {
            state: RankState::Ranked,
            tier: Some(t.into()),
            division: d.map(Into::into),
            lp: Some(lp),
            ..Default::default()
        }
    }

    #[test]
    fn a_rank_saved_before_wins_and_losses_existed_still_reads_back() {
        let old = r#"{"state":"Ranked","tier":"GOLD","division":"II","lp":40,"synced_at":5,"last_error":null}"#;
        let snap: RankSnapshot = serde_json::from_str(old).expect("old rank JSON must still parse");
        assert_eq!(snap, RankSnapshot { synced_at: Some(5), ..r("GOLD", Some("II"), 40) });
        assert_eq!((snap.wins, snap.losses), (None, None));
    }

    #[test]
    fn goal_validation_rejects_impossible_combinations() {
        assert!(g("MASTER", Some("IV"), None).validate().is_err());
        assert!(g("GOLD", None, Some(50)).validate().is_err());
        assert!(g("GOLD", Some("V"), None).validate().is_err());
        assert!(g("GOLD", Some("II"), Some(101)).validate().is_err());
        assert!(g("GOLD", Some("II"), Some(40)).validate().is_ok());
        assert!(g("MASTER", None, Some(300)).validate().is_ok());
        assert!(g("EMERALD", None, None).validate().is_ok());
    }

    #[test]
    fn goal_met_follows_tier_division_lp() {
        assert_eq!(goal_met(&g("GOLD", None, None), &r("GOLD", Some("IV"), 0)), Some(true));
        assert_eq!(goal_met(&g("GOLD", Some("II"), None), &r("GOLD", Some("III"), 99)), Some(false));
        assert_eq!(goal_met(&g("GOLD", Some("II"), None), &r("GOLD", Some("II"), 0)), Some(true));
        assert_eq!(goal_met(&g("GOLD", Some("II"), Some(50)), &r("GOLD", Some("II"), 49)), Some(false));
        assert_eq!(goal_met(&g("GOLD", Some("II"), Some(50)), &r("PLATINUM", Some("IV"), 0)), Some(true));
        assert_eq!(goal_met(&g("MASTER", None, Some(200)), &r("MASTER", None, 250)), Some(true));
        assert_eq!(goal_met(&g("GOLD", None, None), &RankSnapshot::default()), None);
        let unranked = RankSnapshot { state: RankState::Unranked, ..Default::default() };
        assert_eq!(goal_met(&g("IRON", None, None), &unranked), Some(false));
    }

    /// 還差多少 LP：每階 100、每牌 400；目標是大師以上、目前還沒到那個牌位時算不出來
    #[test]
    fn goal_left_counts_lp_across_divisions_and_tiers() {
        assert_eq!(goal_left(&g("GOLD", Some("II"), Some(50)), &r("GOLD", Some("III"), 70)), Some(80));
        assert_eq!(goal_left(&g("PLATINUM", None, None), &r("GOLD", Some("I"), 90)), Some(10));
        assert_eq!(goal_left(&g("MASTER", None, Some(200)), &r("MASTER", None, 50)), Some(150));
        assert_eq!(
            goal_left(&g("MASTER", None, None), &r("DIAMOND", Some("I"), 50)),
            None,
            "apex goal from below: not a fixed LP distance"
        );
        assert_eq!(goal_left(&g("GOLD", None, None), &r("PLATINUM", Some("IV"), 0)), Some(0), "already met");
        assert_eq!(goal_left(&g("GRANDMASTER", None, None), &r("MASTER", None, 300)), None);
        assert_eq!(goal_left(&g("GOLD", None, None), &RankSnapshot::default()), None);
        let unranked = RankSnapshot { state: RankState::Unranked, ..Default::default() };
        assert_eq!(goal_left(&g("IRON", Some("III"), None), &unranked), None);
    }

    #[test]
    fn lifecycle_transitions_match_spec_table() {
        use Lifecycle::*;
        assert_eq!(transition(Active, Archived), Ok(Archived));
        assert_eq!(transition(Archived, Active), Ok(Active));
        assert!(transition(Active, Active).is_err());
        assert!(transition(Archived, Archived).is_err());
        assert_eq!(Lifecycle::parse("Bogus"), None);
    }
}
