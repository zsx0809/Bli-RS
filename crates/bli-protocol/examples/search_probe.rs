//! 搜索接口真实网络探针：
//!   CARGO_TARGET_DIR=... cargo run -p bli-protocol --example search_probe

use bli_protocol::search::VideoOrder;
use bli_protocol::BiliClient;

#[tokio::main]
async fn main() {
    let client = BiliClient::new().expect("create client");

    let kw = client.search_default_keyword().await.expect("default kw");
    println!("[default] {kw}");

    let hot = client.search_hot_keywords(15).await.expect("hot keywords");
    println!("[hot] count={} first3={:?}", hot.len(),
        hot.iter().take(3).map(|h| &h.show_name).collect::<Vec<_>>());

    let rec = client.search_recommend_keywords(10).await.expect("recommend kw");
    println!("[recommend] count={} first3={:?}", rec.len(), &rec[..rec.len().min(3)]);

    let sug = client.search_suggest("rust 入门").await.expect("suggest");
    println!("[suggest] count={} items={sug:?}", sug.len());

    let p1 = client
        .search_videos("Rust 编程", 1, VideoOrder::Default, 0, 0)
        .await
        .expect("video search p1");
    println!("[video p1] raw={} kept={} first={}", p1.raw_count, p1.items.len(),
        p1.items.first().map(|v| format!("{} | {} | {} | {}", v.bvid, v.title, v.view_text, v.duration)).unwrap_or_default());

    let p2 = client
        .search_videos("Rust 编程", 2, VideoOrder::Click, 0, 0)
        .await
        .expect("video search p2");
    println!("[video p2 click] raw={} kept={} overlap_p1={}", p2.raw_count, p2.items.len(),
        p2.items.iter().filter(|b| p1.items.iter().any(|a| a.bvid == b.bvid)).count());

    let dur = client
        .search_videos("Rust", 1, VideoOrder::Default, 3, 0)
        .await
        .expect("duration filter");
    println!("[duration=3 (30-60min)] count={} all_in_range={}", dur.items.len(),
        dur.items.iter().all(|v| (1800..=3600).contains(&v.duration) || v.duration == 0));

    let users = client.search_users("老番茄", 1).await.expect("user search");
    println!("[users] raw={} kept={} first={}", users.raw_count, users.items.len(),
        users.items.first().map(|u| format!("{} mid={} fans={} videos={} rep={} verify={}", u.uname, u.mid, u.fans_text, u.videos, u.rep_bvid, u.verify_desc)).unwrap_or_default());
}
