// 戰績網站：用 Riot ID 與區服產生各網站的戰績頁連結（清單上的圖示與「更多」裡的其他網站）。
// 網站、網址格式、各網站的區服代號照 2026-11-04 的調查（實際開過真的戰績頁）；要加網站或區服就改 `SITES`。
// 紀錄上自己填的連結（`opgg_url`，畫面叫「自訂戰績連結」）取代產生的 OP.GG 連結，舊資料照常有效。
use serde::Serialize;

/// 一個戰績網站
pub struct Site {
    pub id: &'static str,
    pub name: &'static str,
    /// `{region}`、`{name}`、`{tag}` 換成區服代號與編碼過的名稱、標籤
    template: &'static str,
    /// 名稱與標籤先轉小寫（網站的網址只認小寫）
    lowercase: bool,
    /// 只看目前這一場（對局中才有內容），沒有戰績
    live: bool,
    /// 區服（Riot 的 platform id）→ 這個網站的代號。不在表裡的區服這個網站不支援，那個帳號就不顯示它
    regions: &'static [(&'static str, &'static str)],
}

const REGIONS_OPGG: &[(&str, &str)] = &[
    ("NA1", "na"),
    ("EUW1", "euw"),
    ("EUN1", "eune"),
    ("KR", "kr"),
    ("JP1", "jp"),
    ("BR1", "br"),
    ("LA1", "lan"),
    ("LA2", "las"),
    ("OC1", "oce"),
    ("TR1", "tr"),
    ("RU", "ru"),
    ("SG2", "sea"),
    ("TW2", "tw"),
    ("VN2", "vn"),
    ("ME1", "me"),
];

/// Mobalytics、lolprofile、Porofessor 共用
const REGIONS_SHORT: &[(&str, &str)] = &[
    ("NA1", "na"),
    ("EUW1", "euw"),
    ("EUN1", "eune"),
    ("KR", "kr"),
    ("JP1", "jp"),
    ("BR1", "br"),
    ("LA1", "lan"),
    ("LA2", "las"),
    ("OC1", "oce"),
    ("TR1", "tr"),
    ("RU", "ru"),
    ("SG2", "sg"),
    ("TW2", "tw"),
    ("VN2", "vn"),
    ("ME1", "me"),
];

/// U.GG、Blitz：小寫的 platform id
const REGIONS_PLATFORM: &[(&str, &str)] = &[
    ("NA1", "na1"),
    ("EUW1", "euw1"),
    ("EUN1", "eun1"),
    ("KR", "kr"),
    ("JP1", "jp1"),
    ("BR1", "br1"),
    ("LA1", "la1"),
    ("LA2", "la2"),
    ("OC1", "oc1"),
    ("TR1", "tr1"),
    ("RU", "ru"),
    ("SG2", "sg2"),
    ("TW2", "tw2"),
    ("VN2", "vn2"),
    ("ME1", "me1"),
];

/// 預設是第一個（OP.GG，原本的行為）；順序也是「更多」裡的順序
pub const SITES: &[Site] = &[
    Site {
        id: "opgg",
        name: "OP.GG",
        template: "https://op.gg/lol/summoners/{region}/{name}-{tag}",
        lowercase: false,
        live: false,
        regions: REGIONS_OPGG,
    },
    Site {
        id: "deeplol",
        name: "DeepLoL",
        template: "https://www.deeplol.gg/summoner/{region}/{name}-{tag}",
        lowercase: false,
        live: false,
        // 沒有大洋洲、拉美、俄羅斯、中東
        regions: &[
            ("NA1", "na"),
            ("EUW1", "euw"),
            ("EUN1", "eun"),
            ("KR", "kr"),
            ("JP1", "jp"),
            ("BR1", "br"),
            ("TR1", "tr"),
            ("SG2", "sea"),
            ("TW2", "tw"),
            ("VN2", "vn"),
        ],
    },
    Site {
        id: "ugg",
        name: "U.GG",
        template: "https://u.gg/lol/profile/{region}/{name}-{tag}/overview",
        lowercase: true,
        live: false,
        regions: REGIONS_PLATFORM,
    },
    Site {
        id: "mobalytics",
        name: "Mobalytics",
        template: "https://mobalytics.gg/lol/profile/{region}/{name}-{tag}/overview",
        lowercase: true,
        live: false,
        regions: REGIONS_SHORT,
    },
    Site {
        id: "leagueofgraphs",
        name: "League of Graphs",
        template: "https://www.leagueofgraphs.com/summoner/{region}/{name}-{tag}",
        lowercase: false,
        live: false,
        // 未實測（網站擋了自動讀取），格式取自搜尋結果；只放這幾個區服
        regions: &[("NA1", "na"), ("EUW1", "euw"), ("EUN1", "eune"), ("KR", "kr"), ("TW2", "tw"), ("VN2", "vn")],
    },
    Site {
        id: "blitz",
        name: "Blitz",
        template: "https://blitz.gg/lol/profile/{region}/{name}-{tag}",
        lowercase: false,
        live: false,
        regions: REGIONS_PLATFORM,
    },
    Site {
        id: "lolprofile",
        name: "lolprofile",
        template: "https://lolprofile.net/summoner/{region}/{name}-{tag}",
        lowercase: false,
        live: false,
        regions: REGIONS_SHORT,
    },
    Site {
        id: "porofessor",
        name: "Porofessor",
        template: "https://porofessor.gg/live/{region}/{name}-{tag}",
        lowercase: false,
        live: true,
        regions: REGIONS_SHORT,
    },
];

/// 一個帳號的一個戰績連結
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Link {
    pub site: &'static str,
    pub name: &'static str,
    pub url: String,
    /// 紀錄上自己填的連結（取代產生的 OP.GG 連結）
    pub custom: bool,
    /// 只看目前這一場（見 `Site::live`）
    pub live: bool,
}

/// 設定與畫面用的網站清單
#[derive(Clone, Debug, Serialize)]
pub struct SiteInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub live: bool,
}

pub fn sites() -> Vec<SiteInfo> {
    SITES.iter().map(|s| SiteInfo { id: s.id, name: s.name, live: s.live }).collect()
}

pub fn known(id: &str) -> bool {
    SITES.iter().any(|s| s.id == id)
}

/// 跟瀏覽器的 encodeURIComponent 一樣：UTF-8 逐位元組，只留英數與 `-_.!~*'()`，空白是 `%20`（不是 `+`）
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 2025 年 1 月 PH2、TH2 併進 SG2（東南亞）：舊紀錄上的區服照新的算
fn platform(region: &str) -> String {
    match region.trim().to_ascii_uppercase().as_str() {
        "PH2" | "TH2" => "SG2".into(),
        r => r.into(),
    }
}

/// 這個帳號的戰績連結，照 `SITES` 的順序。沒有 Riot ID（名稱#標籤）或區服時沒有產生的連結；
/// 網站不支援它的區服就略過那個網站。`custom`（紀錄上自己填的、完整的網址）取代 OP.GG 那個，沒有 Riot ID 也照樣有
pub fn links(riot_id: Option<&str>, region: Option<&str>, custom: Option<&str>) -> Vec<Link> {
    let id = riot_id
        .and_then(|r| r.split_once('#'))
        .map(|(n, t)| (n.trim(), t.trim()))
        .filter(|(n, t)| !n.is_empty() && !t.is_empty());
    let region = region.map(platform);
    let mut out = Vec::new();
    for site in SITES {
        if site.id == "opgg"
            && let Some(url) = custom
        {
            out.push(Link { site: site.id, name: site.name, url: url.to_string(), custom: true, live: false });
            continue;
        }
        let (Some((name, tag)), Some(region)) = (id, region.as_deref()) else { continue };
        let Some((_, slug)) = site.regions.iter().find(|(r, _)| *r == region) else { continue };
        let (name, tag) =
            if site.lowercase { (name.to_lowercase(), tag.to_lowercase()) } else { (name.into(), tag.into()) };
        let url =
            site.template.replace("{region}", slug).replace("{name}", &encode(&name)).replace("{tag}", &encode(&tag));
        out.push(Link { site: site.id, name: site.name, url, custom: false, live: site.live });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(site: &str, riot_id: &str, region: &str) -> Option<String> {
        links(Some(riot_id), Some(region), None).into_iter().find(|l| l.site == site).map(|l| l.url)
    }

    #[test]
    fn every_site_builds_its_tw2_link() {
        let want = [
            ("opgg", "https://op.gg/lol/summoners/tw/Alpha-TW2"),
            ("deeplol", "https://www.deeplol.gg/summoner/tw/Alpha-TW2"),
            ("ugg", "https://u.gg/lol/profile/tw2/alpha-tw2/overview"),
            ("mobalytics", "https://mobalytics.gg/lol/profile/tw/alpha-tw2/overview"),
            ("leagueofgraphs", "https://www.leagueofgraphs.com/summoner/tw/Alpha-TW2"),
            ("blitz", "https://blitz.gg/lol/profile/tw2/Alpha-TW2"),
            ("lolprofile", "https://lolprofile.net/summoner/tw/Alpha-TW2"),
            ("porofessor", "https://porofessor.gg/live/tw/Alpha-TW2"),
        ];
        assert_eq!(want.len(), SITES.len(), "every site has a TW2 case");
        for (site, u) in want {
            assert_eq!(url(site, "Alpha#TW2", "TW2").as_deref(), Some(u), "{site}");
        }
    }

    #[test]
    fn names_with_cjk_and_spaces_are_percent_encoded_like_encode_uri_component() {
        // 「小明」的 UTF-8 是 E5 B0 8F E6 98 8E；空白是 %20 不是 +
        assert_eq!(
            url("opgg", "小明 王#TW2", "TW2").as_deref(),
            Some("https://op.gg/lol/summoners/tw/%E5%B0%8F%E6%98%8E%20%E7%8E%8B-TW2")
        );
        // 轉小寫的網站：中文不變，英文變小寫，空白仍是 %20
        assert_eq!(
            url("ugg", "Big Bo#ABC", "TW2").as_deref(),
            Some("https://u.gg/lol/profile/tw2/big%20bo-abc/overview")
        );
        // 會被當成網址語法的字元要編碼
        assert_eq!(encode("a/b?c&d#e+f%"), "a%2Fb%3Fc%26d%23e%2Bf%25");
        assert_eq!(encode("-_.!~*'()"), "-_.!~*'()");
    }

    #[test]
    fn ph2_and_th2_fold_into_sea_and_region_case_does_not_matter() {
        for region in ["SG2", "PH2", "TH2", "ph2", " th2 "] {
            assert_eq!(url("opgg", "A#B", region).as_deref(), Some("https://op.gg/lol/summoners/sea/A-B"), "{region}");
            assert_eq!(
                url("mobalytics", "A#B", region).as_deref(),
                Some("https://mobalytics.gg/lol/profile/sg/a-b/overview"),
                "{region}"
            );
        }
    }

    #[test]
    fn unsupported_regions_hide_only_that_site() {
        let sites: Vec<_> = links(Some("A#B"), Some("OC1"), None).into_iter().map(|l| l.site).collect();
        assert!(
            sites.contains(&"opgg") && !sites.contains(&"deeplol") && !sites.contains(&"leagueofgraphs"),
            "{sites:?}"
        );
        assert!(links(Some("A#B"), Some("XX9"), None).is_empty(), "an unknown region shows no site");
    }

    #[test]
    fn no_riot_id_or_region_means_no_generated_links_but_a_custom_link_stays() {
        for (riot_id, region) in [
            (None, Some("TW2")),
            (Some("NoTag"), Some("TW2")),
            (Some("#TW2"), Some("TW2")),
            (Some("A#"), Some("TW2")),
            (Some("A#B"), None),
        ] {
            assert!(links(riot_id, region, None).is_empty(), "{riot_id:?} {region:?}");
            let custom = links(riot_id, region, Some("https://example.com/me"));
            assert_eq!(
                custom,
                vec![Link {
                    site: "opgg",
                    name: "OP.GG",
                    url: "https://example.com/me".into(),
                    custom: true,
                    live: false
                }]
            );
        }
    }

    #[test]
    fn a_custom_link_replaces_only_the_generated_op_gg_link() {
        let all = links(Some("A#B"), Some("TW2"), Some("https://op.gg/lol/summoners/tw/Old-Name"));
        assert_eq!(all.len(), SITES.len());
        assert_eq!(
            (all[0].site, all[0].custom, all[0].url.as_str()),
            ("opgg", true, "https://op.gg/lol/summoners/tw/Old-Name")
        );
        assert!(all[1..].iter().all(|l| !l.custom));
    }

    #[test]
    fn site_ids_are_unique_and_fit_the_setting_format() {
        for (i, s) in SITES.iter().enumerate() {
            assert!(SITES[..i].iter().all(|o| o.id != s.id), "{}", s.id);
            assert!(
                s.id.len() <= 32 && s.id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            );
        }
    }
}
