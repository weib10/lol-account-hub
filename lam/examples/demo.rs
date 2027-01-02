// 不碰真的 Riot 客戶端也能操作管理頁：fakes ＋ 範例帳號。
//   cargo run --example demo -- <資料夾> [埠，預設 41750]
// 啟動後印出一次性的開啟網址（60 秒內有效）；之後同一個瀏覽器直接開 http://127.0.0.1:<埠>/ 即可。
use std::sync::Arc;

use lam::app::{App, Deps};
use lam::fakes::{self, FakeKeystore, FakeOs, FakeRiot, identity};
use lam::model::RankValue;
use lam::platform::{LeagueState, RankedStats, SystemClock, Timing};
use serde_json::json;

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = std::path::PathBuf::from(args.next().expect("用法：demo <資料夾> [埠]"));
    let port: u16 = args.next().and_then(|p| p.parse().ok()).unwrap_or(41750);
    let fresh = !dir.join("accounts.db").exists();
    let dir_for_league = dir.clone();

    let riot = Arc::new(FakeRiot::default());
    let app = App::new(Deps {
        riot: riot.clone(),
        os: Arc::new(FakeOs::default()),
        keystore: Arc::new(FakeKeystore),
        clock: Arc::new(SystemClock),
        timing: Timing::default(),
        data_dir: dir,
    })
    .expect("demo app");

    // 兩個已設定快速登入的帳號＋一個還沒設定的；副號放在「副號」群組
    let accounts = [("主號", "Main#TW2", "blob-1", "p-1"), ("副號", "Alt#TW2", "blob-2", "p-2")];
    for (_, riot_id, blob, puuid) in accounts {
        riot.register(blob.as_bytes(), identity(puuid, riot_id));
    }
    if fresh {
        app.unlock().expect("fake unlock");
        let alt = app.create_group(Some("副號")).unwrap().id;
        // 共用自訂欄位：主號兩欄都填、副號只填一欄、新號都沒填
        let usage = app.create_field(Some("用途")).unwrap().id.to_string();
        let city = app.create_field(Some("縣市")).unwrap().id.to_string();
        for (nickname, riot_id, blob, _) in accounts {
            let group = if blob == "blob-2" { alt } else { lam::model::DEFAULT_GROUP };
            let fields = if blob == "blob-2" {
                json!({ &usage: "練英雄" })
            } else {
                json!({ &usage: "主力上分", &city: "台北市" })
            };
            let a = app
                .create_account(json!({ "nickname": nickname, "riot_id": riot_id, "region": "TW2", "login_name": format!("{nickname}-login"), "password": "demo-pw", "notes": "範例資料", "group_id": group, "custom_fields": fields }).as_object().unwrap())
                .unwrap();
            riot.sign_in_with(blob.as_bytes());
            app.link_current(&a.id, &Default::default()).unwrap();
            // 副號帶一個排位限制，看得到標記長怎樣
            let mut status = fakes::status();
            status.ranked_restricted = Ok(blob == "blob-2");
            if blob == "blob-2" {
                (status.level, status.champions, status.skins) = (Ok(30), Ok(9), Ok(0));
                status.wallet = Ok(lam::platform::Wallet { blue_essence: 450, rp: 0 });
            }
            riot.s().status = Ok(status);
            lam::status::sync_current(&app, true).unwrap();
        }
        app.create_account(json!({ "nickname": "新號", "riot_id": "Fresh#TW2", "region": "TW2" }).as_object().unwrap())
            .unwrap();
        app.lock();
    }
    riot.sign_in_with(b"blob-1");
    {
        let mut s = riot.s();
        s.league = LeagueState::Phase("Lobby".into());
        s.status = Ok(fakes::status());
        s.ranked = Ok(RankedStats {
            solo: Ok(Some(RankValue {
                tier: "GOLD".into(),
                division: Some("II".into()),
                lp: 47,
                wins: Some(23),
                losses: Some(19),
                ..Default::default()
            })),
            flex: Ok(None),
        });
    }

    // 遊戲設定：主號存了一份，之後又改了兩項；副號是自己的設定。登入哪個都會跳「跟存的不一樣」的提醒
    {
        let file = dir_for_league.join("PersistedSettings.json");
        std::fs::write(&file, include_bytes!("../tests/fixtures/PersistedSettings.json")).expect("demo settings");
        riot.s().persisted_settings_default = Some(file);
        lam::game_settings::capture(&app).map_err(|e| e.message).expect("demo capture");
        let settings = |game, input| lam::platform::LeagueSettings { game, input };
        let mut s = riot.s();
        s.league_settings.insert(
            "p-1".into(),
            settings(json!({ "Volume": { "MusicVolume": 0.35 }, "HUD": { "MinimapScale": 0.9 } }), json!({})),
        );
        s.league_settings.insert(
            "p-2".into(),
            settings(
                json!({
                    "General": { "CursorScale": 0.5, "EnableScreenShake": true, "WASDMovementRotation": 0 },
                    "Volume": { "MasterVolume": 0.25, "MusicMute": false },
                    "HUD": { "MinimapScale": 0.33, "FlipMiniMap": false, "ShowTimestamps": false },
                }),
                json!({
                    "GameEvents": { "evtCastSpell1": "[q]", "evtSmartCastSpell2": "[<Unbound>],[<Unbound>]", "evtUseItem1": "[1]", "evtPlayerAttackMove": "[a]" },
                    "Quickbinds": { "evtCastSpell2smart": true },
                }),
            ),
        );
    }

    // 背景監看（同正式版，間隔縮短）。資料夾裡的 demo-league.txt 可以即時改 LoL 的狀態，看畫面的停用與提示：
    //   closed（LoL 沒開）、Lobby、ChampSelect…（gameflow phase）、game（遊戲本體在跑）
    {
        let (app, riot, file) = (app.clone(), riot.clone(), dir_for_league.join("demo-league.txt"));
        std::thread::spawn(move || {
            loop {
                if let Ok(text) = std::fs::read_to_string(&file) {
                    let mut s = riot.s();
                    let t = text.trim();
                    s.game_running = t == "game";
                    s.league = match t {
                        "closed" => LeagueState::NotRunning,
                        "game" => LeagueState::Phase("InProgress".into()),
                        p => LeagueState::Phase(p.into()),
                    };
                }
                lam::rank::game_tick(&app);
                app.watch_client();
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        });
    }

    // 手機頁（/m/）只收帶著代理密鑰的請求。demo 沒有 Tailscale，把密鑰寫出來讓驗證腳本扮演那一段；正式版只留在記憶體
    std::fs::write(dir_for_league.join("demo-serve-secret.txt"), app.serve_secret()).expect("demo serve secret");

    let code = app.issue_bootstrap_code(app.launcher_secret()).unwrap();
    println!("http://127.0.0.1:{port}/bootstrap?code={code}");
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
        axum::serve(listener, lam::api::router(app, port)).await.unwrap();
    });
}
