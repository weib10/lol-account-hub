// 把 git commit 編進 exe（/healthz 的 build 欄位、啟動 log），看得出跑的是哪一版。
// 這個 crate 底下有沒 commit 的改動就加 -dirty：部署腳本拒絕部署 dirty 的版本。
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    let sha = git(&["rev-parse", "--short=7", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let dirty = git(&["status", "--porcelain", "--", "."]).is_some_and(|s| !s.is_empty());
    // dirty 的版本再帶建置時間（unix 秒），兩次試跑的建置才分得出新舊
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let tag = if dirty { format!("-dirty.{stamp}") } else { String::new() };
    println!("cargo:rustc-env=GIT_SHA={sha}{tag}");
    println!("cargo:rerun-if-changed=../.git/HEAD");
    println!("cargo:rerun-if-changed=../.git/index");
    println!("cargo:rerun-if-changed=src");
    // web/ 用 include_str! 編進 exe，只改網頁也要重算 -dirty
    println!("cargo:rerun-if-changed=web");

    // exe 圖示：圖示只是門面，找不到 rc.exe 時照樣建置，只出警告
    println!("cargo:rerun-if-changed=icon");
    if let Err(e) = embed_resource::compile("icon/lam.rc", embed_resource::NONE).manifest_optional() {
        println!("cargo:warning=exe 圖示沒有編進去：{e}");
    }
}
