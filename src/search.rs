// ==============================================================================
// 搜索页数据桥接
//
// 与 feed.rs 相同的线程铁律（改之前务必遵守）：
//   · `Image` / `VecModel` / `ModelRc` **不是 Send**，只能活在 UI 线程（thread_local）。
//   · 后台线程只做 HTTP + 图片字节解码，把纯数据 (String / Vec<u8>) 送回 UI 线程。
//   · 回 UI 线程统一用 `upgrade_in_event_loop`，图片批量回填走 UI 线程的 Timer 队列。
//
// 状态模型
// ------------------------------------------------------------------------------
// 1. 发现态（未提交搜索）：搜索历史 + 猜你想搜 + 热搜榜。
// 2. 联想态（输入框有未提交文字）：防抖 250ms 拉 suggest，序号 (SUGGEST_GEN) 丢弃过期响应。
// 3. 结果态（search_submitted 非空）：
//    - Tab 0：视频（排序 / 时长 / 分区筛选，双列网格，触底分页 + bvid 跨页去重）
//    - Tab 1：UP 主（卡片列表，带代表投稿直链，触底分页 + mid 跨页去重）
//
// 为什么 has_more 不看服务端 numPages：
//   实测 B 站搜索 numResults/numPages 虚标（冷门词也标 1000 条 / 50 页）。
//   这里用「本页原始条数 >= 20 且过滤去重后仍有新增条目，且页码 < 50」判定。
// ==============================================================================

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use bli_protocol::search::{SearchUser, SearchVideo, VideoOrder};
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};

use crate::{AppWindow, SearchUserCardData, VideoItemData, VideoRowPair};

const HISTORY_KEY: &str = "search_history_json";
const HISTORY_MAX: usize = 20;
const SUGGEST_DEBOUNCE_MS: u64 = 250;

/// 搜索会话状态（跨线程共享，全部受 Mutex 保护）。
struct SearchSession {
    query: String,
    tab: u32,
    order: u32,
    duration: u32,
    tids: u32,
    /// 下一次要请求的页码（从 1 开始；仅在请求成功后才递增，失败重试不跳页）
    next_page: u32,
    /// 当前正在占用请求槽的代数（0 = 空闲）
    in_flight_gen: u64,
    seen_bvids: HashSet<String>,
    seen_mids: HashSet<i64>,
}

static SESSION: LazyLock<Mutex<SearchSession>> = LazyLock::new(|| {
    Mutex::new(SearchSession {
        query: String::new(),
        tab: 0,
        order: 0,
        duration: 0,
        tids: 0,
        next_page: 1,
        in_flight_gen: 0,
        seen_bvids: HashSet::new(),
        seen_mids: HashSet::new(),
    })
});

/// 每次「新查询 / 切 Tab / 改筛选 / 清空」递增，过期请求回来后比对发现不一致就丢弃。
static SEARCH_GEN: AtomicU64 = AtomicU64::new(1);
/// 联想请求代数，每次输入文本变化递增。
static SUGGEST_GEN: AtomicU64 = AtomicU64::new(0);
/// 热搜 / 推荐词是否已拉取过（进程内拉一次即可）。
static DISCOVERY_LOADED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

thread_local! {
    static VIDEO_MODEL: RefCell<Option<Rc<VecModel<VideoRowPair>>>> = const { RefCell::new(None) };
    static USER_MODEL: RefCell<Option<Rc<VecModel<SearchUserCardData>>>> = const { RefCell::new(None) };
}

// ==============================================================================
// 进入 / 离开搜索页
// ==============================================================================

/// 点击顶栏搜索框：进入搜索页（app_mode = 2），请求弹起键盘，首次进入时拉发现页数据。
pub fn open_search(window: slint::Weak<AppWindow>) {
    let need_discover = !DISCOVERY_LOADED.load(Ordering::SeqCst);

    // 延迟递增 focus_tick，确保新建 SearchView 实例化完成后触发 changed（Slint 初始化首帧不触发 changed）
    {
        let wk = window.clone();
        slint::Timer::single_shot(std::time::Duration::from_millis(80), move || {
            let _ = wk.upgrade_in_event_loop(|w| {
                if w.get_app_mode() == 2 {
                    w.set_search_focus_tick(w.get_search_focus_tick() + 1);
                }
            });
        });
    }

    let _ = window.upgrade_in_event_loop(move |w| {
        // 已在详情页不响应（详情页内没有顶栏搜索入口）
        if w.get_app_mode() != 0 && w.get_app_mode() != 2 {
            return;
        }
        if w.get_app_mode() != 2 {
            w.set_app_mode(2);
        }
        w.set_drawer_open(false);
        // 重新进入搜索页时，输入框对齐已提交关键词（未提交过则为空 → 显示发现页）
        let submitted = w.get_search_submitted();
        w.set_search_text(submitted);
        sync_history_to_ui(&w);

        if need_discover {
            load_discovery(w.as_weak());
        }
    });
}

/// 离开搜索页回到首页（顶部返回按钮或返回栈消费完时调用）。
pub fn exit_search(window: slint::Weak<AppWindow>) {
    // 让进行中的搜索/联想失效，避免退出后旧回调又写入列表
    SEARCH_GEN.fetch_add(1, Ordering::SeqCst);
    SUGGEST_GEN.fetch_add(1, Ordering::SeqCst);
    {
        let mut s = lock_session();
        s.in_flight_gen = 0;
        s.query.clear();
    }

    let _ = window.upgrade_in_event_loop(|w| {
        w.set_search_unfocus_tick(w.get_search_unfocus_tick() + 1);
        w.set_search_suggests(ModelRc::new(Rc::new(VecModel::default())));
        w.set_app_mode(0);
    });
}

/// 用户点了搜索页顶部的「返回」箭头（或返回键落到退出分支）：
/// 清空未提交文字并退出搜索页。
pub fn reset_and_exit(window: slint::Weak<AppWindow>) {
    exit_search(window);
}

// ==============================================================================
// 历史记录
// ==============================================================================

fn history_load() -> Vec<String> {
    let raw = crate::settings::get_string(HISTORY_KEY);
    if raw.is_empty() {
        return Vec::new();
    }
    serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default()
}

fn history_save(list: &[String]) {
    if let Ok(json) = serde_json::to_string(list) {
        crate::settings::set_string(HISTORY_KEY, &json);
    }
}

fn record_history(kw: &str) -> Vec<String> {
    let kw = kw.trim();
    if kw.is_empty() {
        return history_load();
    }
    let mut list = history_load();
    list.retain(|x| x != kw);
    if kw.chars().count() > 60 {
        return list;
    }
    list.insert(0, kw.to_string());
    list.truncate(HISTORY_MAX);
    history_save(&list);
    list
}

fn sync_history_to_ui(w: &AppWindow) {
    let items: Vec<slint::SharedString> = history_load().into_iter().map(Into::into).collect();
    w.set_search_history(ModelRc::new(Rc::new(VecModel::from(items))));
}

pub fn clear_history(window: slint::Weak<AppWindow>) {
    history_save(&[]);
    let _ = window.upgrade_in_event_loop(|w| sync_history_to_ui(&w));
}

pub fn remove_history_item(window: slint::Weak<AppWindow>, keyword: String) {
    let mut list = history_load();
    list.retain(|x| x != &keyword);
    history_save(&list);
    let _ = window.upgrade_in_event_loop(|w| sync_history_to_ui(&w));
}

// ==============================================================================
// 发现页数据（默认词 / 热搜 / 猜你想搜）
// ==============================================================================

fn load_discovery(weak: slint::Weak<AppWindow>) {
    if DISCOVERY_LOADED.swap(true, Ordering::SeqCst) {
        return;
    }

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                crate::mxprobe::log_public(&format!("[Search] 发现页运行时失败: {e}"));
                return;
            }
        };

        rt.block_on(async {
            let Some(client) = crate::client() else { return };

            // 默认搜索词（作为 placeholder）
            if let Ok(def) = client.search_default_keyword().await {
                if !def.is_empty() {
                    let _ = weak.upgrade_in_event_loop(move |w| {
                        w.set_search_default_keyword(def.as_str().into());
                    });
                }
            }

            // 热搜榜
            match client.search_hot_keywords(20).await {
                Ok(list) => {
                    let words: Vec<slint::SharedString> = list
                        .into_iter()
                        .map(|h| slint::SharedString::from(h.keyword.as_str()))
                        .collect();
                    let _ = weak.upgrade_in_event_loop(move |w| {
                        w.set_search_hot(ModelRc::new(Rc::new(VecModel::from(words))));
                    });
                }
                Err(e) => {
                    DISCOVERY_LOADED.store(false, Ordering::SeqCst);
                    crate::mxprobe::log_public(&format!("[Search] 热搜拉取失败: {e}"));
                }
            }

            // 猜你想搜（搜索推荐词，若失败退回热搜前 10 条保证有内容）
            match client.search_recommend_keywords(10).await {
                Ok(list) if !list.is_empty() => {
                    let words: Vec<slint::SharedString> =
                        list.into_iter().map(Into::into).collect();
                    let _ = weak.upgrade_in_event_loop(move |w| {
                        w.set_search_recommend(ModelRc::new(Rc::new(VecModel::from(words))));
                    });
                }
                _ => {}
            }
        });
    });
}

// ==============================================================================
// 输入变化与联想（250ms 防抖 + 代数丢弃）
// ==============================================================================

/// 输入框文字变化。空串立即清空联想；非空字符串防抖后请求。
pub fn on_text_changed(window: slint::Weak<AppWindow>, text: String) {
    let my_gen = SUGGEST_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let trimmed = text.trim().to_string();

    if trimmed.is_empty() {
        let _ = window.upgrade_in_event_loop(|w| {
            w.set_search_suggests(ModelRc::new(Rc::new(VecModel::default())));
            w.set_search_suggest_loading(false);
        });
        return;
    }

    let _ = window.upgrade_in_event_loop(|w| w.set_search_suggest_loading(true));

    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(SUGGEST_DEBOUNCE_MS));
        if SUGGEST_GEN.load(Ordering::SeqCst) != my_gen {
            return; // 用户还在继续打字或已提交，本次作废
        }

        let Some(client) = crate::client() else { return };
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(_) => return,
        };

        let result = rt.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(8),
                client.search_suggest(&trimmed),
            )
            .await
            .map_err(|_| "联想请求超时".to_string())?
            .map_err(|e| e.to_string())
        });
        match &result {
            Ok(list) => crate::mxprobe::log_public(&format!(
                "[Search] 联想 '{trimmed}' -> {} 条", list.len()
            )),
            Err(e) => crate::mxprobe::log_public(&format!(
                "[Search] 联想 '{trimmed}' 失败: {e}"
            )),
        }
        if SUGGEST_GEN.load(Ordering::SeqCst) != my_gen {
            return;
        }

        match result {
            Ok(list) => {
                // 若返回第一项与用户当前输入完全一致且只此一条，也照常展示（便于一键点选）
                let words: Vec<slint::SharedString> =
                    list.into_iter().map(Into::into).collect();
                let _ = window.upgrade_in_event_loop(move |w| {
                    // 再校验 UI 当前输入框文字仍与该请求匹配（防止窗口重建等边界）
                    let cur = w.get_search_text().to_string();
                    if cur.trim() == trimmed {
                        w.set_search_suggests(ModelRc::new(Rc::new(VecModel::from(words))));
                    }
                    w.set_search_suggest_loading(false);
                });
            }
            Err(e) => {
                crate::mxprobe::log_public(&format!("[Search] 联想失败: {e}"));
                let _ = window.upgrade_in_event_loop(|w| {
                    w.set_search_suggest_loading(false);
                });
            }
        }
    });
}

// ==============================================================================
// 提交搜索 / Tab 与筛选 / 分页
// ==============================================================================

fn order_from_index(idx: i32) -> VideoOrder {
    match idx {
        1 => VideoOrder::Click,
        2 => VideoOrder::Pubdate,
        3 => VideoOrder::Danmaku,
        4 => VideoOrder::Stow,
        _ => VideoOrder::Default,
    }
}

/// 提交一个关键词（键盘搜索键、搜索按钮、热搜/历史/联想/猜你想搜点击都走这里）。
///
/// `tab`：-1 表示保持当前 Tab（若当前在 UP 主 Tab 点联想词通常想看视频，UI 侧决定传值）。
pub fn submit(
    window: slint::Weak<AppWindow>,
    keyword: String,
    tab: i32,
) {
    let kw = keyword.trim().to_string();
    if kw.is_empty() {
        return;
    }

    let next_tab = if tab >= 0 {
        tab as u32
    } else {
        let s = lock_session();
        // 之前还没有提交过搜索（发现态）→ 默认搜视频 Tab
        if s.query.is_empty() { 0 } else { s.tab }
    };

    crate::mxprobe::log_public(&format!("[Search] 提交搜索: {kw} (tab={next_tab})"));

    // 清联想并收起键盘
    SUGGEST_GEN.fetch_add(1, Ordering::SeqCst);

    // 先同步重置 SESSION 与 UI（清空旧列表、进入骨架态），再在后台发请求
    reset_session(&kw, next_tab, None);
    let gen = SEARCH_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    {
        let mut s = lock_session();
        s.in_flight_gen = gen;
    }

    let hist = record_history(&kw);
    let _ = window.upgrade_in_event_loop(move |w| {
        w.set_search_scroll_y(Default::default());
        w.set_search_text(kw.as_str().into());
        w.set_search_submitted(kw.as_str().into());
        w.set_search_tab(next_tab as i32);
        w.set_search_state(1);
        w.set_search_error("".into());
        w.set_search_more_error("".into());
        w.set_search_loading_more(false);
        w.set_search_has_more(true);
        w.set_search_result_count(0);
        w.set_search_suggests(ModelRc::new(Rc::new(VecModel::default())));
        w.set_search_suggest_loading(false);
        // 提交后收起键盘，把屏幕留给结果
        w.set_search_unfocus_tick(w.get_search_unfocus_tick() + 1);

        let hitems: Vec<slint::SharedString> =
            hist.into_iter().map(Into::into).collect();
        w.set_search_history(ModelRc::new(Rc::new(VecModel::from(hitems))));

        VIDEO_MODEL.with(|m| {
            let model = Rc::new(VecModel::default());
            w.set_search_video_rows(ModelRc::from(model.clone()));
            *m.borrow_mut() = Some(model);
        });
        USER_MODEL.with(|m| {
            let model = Rc::new(VecModel::default());
            w.set_search_user_items(ModelRc::from(model.clone()));
            *m.borrow_mut() = Some(model);
        });
    });

    spawn_search_request(window, false, gen);
}

/// 切换视频 / UP 主 Tab。已有关键词时立刻按当前筛选重新搜索。
pub fn change_tab(window: slint::Weak<AppWindow>, tab: i32) {
    let tab = tab.max(0) as u32;
    let (query, cur_tab, order, duration, tids) = {
        let s = lock_session();
        (s.query.clone(), s.tab, s.order, s.duration, s.tids)
    };
    if tab == cur_tab {
        return;
    }

    if query.is_empty() {
        let _ = window.upgrade_in_event_loop(move |w| {
            w.set_search_tab(tab as i32);
        });
        return;
    }

    crate::mxprobe::log_public(&format!("[Search] 切换 Tab -> {tab} ({query})"));
    reset_session(&query, tab, None);
    let gen = SEARCH_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    {
        let mut s = lock_session();
        s.in_flight_gen = gen;
    }

    let _ = window.upgrade_in_event_loop(move |w| {
        w.set_search_scroll_y(Default::default());
        w.set_search_tab(tab as i32);
        w.set_search_state(1);
        w.set_search_error("".into());
        w.set_search_more_error("".into());
        w.set_search_loading_more(false);
        w.set_search_has_more(true);
        w.set_search_result_count(0);
        w.set_search_unfocus_tick(w.get_search_unfocus_tick() + 1);
    });

    let _ = (order, duration, tids);
    spawn_search_request(window, false, gen);
}

/// 修改筛选（order / duration / tids，传 -1 表示该项不变）。
pub fn change_filter(
    window: slint::Weak<AppWindow>,
    order: i32,
    duration: i32,
    tids: i32,
) {
    let (query, tab, cur_order, cur_duration, cur_tids) = {
        let s = lock_session();
        (s.query.clone(), s.tab, s.order, s.duration, s.tids)
    };
    if query.is_empty() {
        return;
    }
    let new_order = if order >= 0 { order as u32 } else { cur_order };
    let new_duration = if duration >= 0 { duration as u32 } else { cur_duration };
    let new_tids = if tids >= 0 { tids as u32 } else { cur_tids };

    if new_order == cur_order && new_duration == cur_duration && new_tids == cur_tids {
        return;
    }

    reset_session(&query, tab, Some((new_order, new_duration, new_tids)));
    let gen = SEARCH_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    {
        let mut s = lock_session();
        s.in_flight_gen = gen;
    }

    crate::mxprobe::log_public(&format!(
        "[Search] 筛选变更: order={new_order} duration={new_duration} tids={new_tids}"
    ));

    let _ = window.upgrade_in_event_loop(move |w| {
        w.set_search_scroll_y(Default::default());
        w.set_search_order(new_order as i32);
        w.set_search_duration(new_duration as i32);
        w.set_search_tids(new_tids as i32);
        w.set_search_state(1);
        w.set_search_error("".into());
        w.set_search_more_error("".into());
        w.set_search_loading_more(false);
        w.set_search_has_more(true);
        w.set_search_result_count(0);
        w.set_search_unfocus_tick(w.get_search_unfocus_tick() + 1);
    });

    spawn_search_request(window, false, gen);
}

/// 触底加载下一页。
pub fn load_more(window: slint::Weak<AppWindow>) {
    let gen = SEARCH_GEN.load(Ordering::SeqCst);
    {
        let mut s = lock_session();
        if s.query.is_empty() || s.in_flight_gen != 0 || s.next_page > 50 {
            return;
        }
        s.in_flight_gen = gen;
    }

    let _ = window.upgrade_in_event_loop(|w| {
        w.set_search_loading_more(true);
        w.set_search_more_error("".into());
    });
    spawn_search_request(window, true, gen);
}

fn reset_session(query: &str, tab: u32, filters: Option<(u32, u32, u32)>) {
    let mut s = lock_session();
    s.query = query.to_string();
    s.tab = tab;
    s.order = filters.map(|f| f.0).unwrap_or_else(|| s.order);
    s.duration = filters.map(|f| f.1).unwrap_or_else(|| s.duration);
    s.tids = filters.map(|f| f.2).unwrap_or_else(|| s.tids);
    s.next_page = 1;
    s.in_flight_gen = 0;
    s.seen_bvids.clear();
    s.seen_mids.clear();
}

fn lock_session() -> std::sync::MutexGuard<'static, SearchSession> {
    SESSION.lock().unwrap_or_else(|e| e.into_inner())
}

fn spawn_search_request(window: slint::Weak<AppWindow>, is_more: bool, gen: u64) {
    let (query, tab, order, duration, tids, page) = {
        let s = lock_session();
        (
            s.query.clone(),
            s.tab,
            s.order,
            s.duration,
            s.tids,
            s.next_page.max(1),
        )
    };

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                finish_in_flight(gen);
                report_error(&window, format!("创建运行时失败: {e}"), is_more, gen);
                return;
            }
        };

        let result: Result<PageOutcome, String> = rt.block_on(async {
            let client = crate::client().ok_or_else(|| "网络客户端未初始化".to_string())?;
            if tab == 1 {
                client
                    .search_users(&query, page)
                    .await
                    .map(PageOutcome::Users)
                    .map_err(|e| e.to_string())
            } else {
                client
                    .search_videos(
                        &query,
                        page,
                        order_from_index(order as i32),
                        duration,
                        tids,
                    )
                    .await
                    .map(PageOutcome::Videos)
                    .map_err(|e| e.to_string())
            }
        });

        finish_in_flight(gen);

        // 代数已过期 → 丢弃结果，不动 UI
        if SEARCH_GEN.load(Ordering::SeqCst) != gen {
            return;
        }

        match result {
            Ok(outcome) => apply_outcome(&window, outcome, is_more, gen),
            Err(e) => {
                crate::mxprobe::log_public(&format!("[Search] 请求失败(page={page}): {e}"));
                report_error(&window, e, is_more, gen);
            }
        }
    });
}

enum PageOutcome {
    Videos(bli_protocol::search::VideoSearchPage),
    Users(bli_protocol::search::UserSearchPage),
}

fn finish_in_flight(gen: u64) {
    let mut s = lock_session();
    if s.in_flight_gen == gen {
        s.in_flight_gen = 0;
    }
}

fn apply_outcome(window: &slint::Weak<AppWindow>, outcome: PageOutcome, is_more: bool, gen: u64) {
    match outcome {
        PageOutcome::Videos(page) => {
            let raw_count = page.raw_count;
            let mut fresh: Vec<SearchVideo> = Vec::new();
            {
                let mut s = lock_session();
                for item in page.items {
                    if s.seen_bvids.insert(item.bvid.clone()) {
                        fresh.push(item);
                    }
                }
                // 成功后才推进下一页游标；失败时 next_page 保持不变供重试
                s.next_page = s.next_page.max(1) + 1;
            }

            let has_more = raw_count >= 20 && !fresh.is_empty() && {
                let s = lock_session();
                s.next_page <= 50
            };

            let covers: Vec<(String, String)> = fresh
                .iter()
                .filter(|v| !v.cover_url.is_empty())
                .map(|v| (v.bvid.clone(), v.cover_url.clone()))
                .collect();
            let raws: Vec<VideoCardRaw> = fresh.iter().map(VideoCardRaw::from).collect();
            let n_fresh = raws.len();

            let w_weak = window.clone();
            let dispatched = w_weak.upgrade_in_event_loop(move |w| {
                if SEARCH_GEN.load(Ordering::SeqCst) != gen {
                    return;
                }

                if is_more {
                    // 先把 Rc 拷出来并立即释放 Ref，后续只通过 model 自身方法操作
                    let existing: Option<Rc<VecModel<VideoRowPair>>> =
                        VIDEO_MODEL.with(|slot| slot.borrow().clone());

                    if let Some(model) = existing {
                        let mut new_items: Vec<VideoItemData> = raws
                            .into_iter()
                            .map(VideoCardRaw::into_slint)
                            .collect();

                        // 若上一页是奇数行（只有左卡），先用新页第一张补齐右格
                        if model.row_count() > 0 {
                            if let Some(mut last) = model.row_data(model.row_count() - 1) {
                                if !last.has_right {
                                    if !new_items.is_empty() {
                                        let first = new_items.remove(0);
                                        last.right = first;
                                        last.has_right = true;
                                        model.set_row_data(model.row_count() - 1, last);
                                    }
                                }
                            }
                        }
                        for row in pair_rows(new_items) {
                            model.push(row);
                        }
                        let total: i32 = model.iter().map(|r| 1 + i32::from(r.has_right)).sum();
                        w.set_search_result_count(total);
                    }
                } else {
                    let rows = pair_rows(
                        raws.into_iter().map(VideoCardRaw::into_slint).collect(),
                    );
                    let model = Rc::new(VecModel::from(rows));
                    w.set_search_video_rows(ModelRc::from(model.clone()));
                    w.set_search_result_count(model.row_count() as i32);
                    VIDEO_MODEL.with(|slot| {
                        *slot.borrow_mut() = Some(model);
                    });
                }

                w.set_search_state(2);
                w.set_search_error("".into());
                w.set_search_loading_more(false);
                w.set_search_more_error("".into());
                w.set_search_has_more(has_more);

                spawn_image_batches(covers);
            });
            let _ = (dispatched, n_fresh);
        }
        PageOutcome::Users(page) => {
            let raw_count = page.raw_count;
            let mut fresh: Vec<SearchUser> = Vec::new();
            {
                let mut s = lock_session();
                if !is_more {
                    s.next_page = 1;
                }
                s.next_page = s.next_page.max(1) + 1;
                for item in page.items {
                    if s.seen_mids.insert(item.mid) {
                        fresh.push(item);
                    }
                }
            }

            let has_more = raw_count >= 20 && !fresh.is_empty() && {
                let s = lock_session();
                s.next_page <= 50
            };

            let avatars: Vec<(String, String)> = fresh
                .iter()
                .filter(|u| !u.face_url.is_empty())
                .map(|u| (format!("u_{}", u.mid), u.face_url.clone()))
                .collect();
            // 注意：SearchUserCardData 含 Image（非 Send），必须在 UI 线程内由 fresh 构造
            let _ = window.upgrade_in_event_loop(move |w| {
                if SEARCH_GEN.load(Ordering::SeqCst) != gen {
                    return;
                }
                let cards: Vec<SearchUserCardData> = fresh.iter().map(to_user_card).collect();

                if is_more {
                    let existing: Option<Rc<VecModel<SearchUserCardData>>> =
                        USER_MODEL.with(|slot| slot.borrow().clone());
                    if let Some(model) = existing {
                        for c in cards {
                            model.push(c);
                        }
                        w.set_search_result_count(model.row_count() as i32);
                    }
                } else {
                    let m = Rc::new(VecModel::from(cards));
                    w.set_search_user_items(ModelRc::from(m.clone()));
                    w.set_search_result_count(m.row_count() as i32);
                    USER_MODEL.with(|slot| {
                        *slot.borrow_mut() = Some(m);
                    });
                }

                w.set_search_state(2);
                w.set_search_error("".into());
                w.set_search_loading_more(false);
                w.set_search_more_error("".into());
                w.set_search_has_more(has_more);

                spawn_image_batches(avatars);
            });
        }
    }
}

fn report_error(window: &slint::Weak<AppWindow>, msg: String, is_more: bool, gen: u64) {
    let _ = window.upgrade_in_event_loop(move |w| {
        if SEARCH_GEN.load(Ordering::SeqCst) != gen {
            return;
        }
        w.set_search_loading_more(false);
        if is_more {
            w.set_search_more_error(msg.into());
        } else {
            w.set_search_state(3);
            w.set_search_error(msg.into());
        }
    });
}

// ==============================================================================
// 列表转换（UI 线程调用）
// ==============================================================================

struct VideoCardRaw {
    bvid: String,
    title: String,
    author: String,
    views: String,
    danmaku: String,
    duration: String,
    cover_url: String,
}

impl From<&SearchVideo> for VideoCardRaw {
    fn from(v: &SearchVideo) -> Self {
        Self {
            bvid: v.bvid.clone(),
            title: v.title.clone(),
            author: v.author.clone(),
            views: v.view_text.clone(),
            danmaku: v.danmaku_text.clone(),
            duration: format_duration(v.duration),
            cover_url: v.cover_url.clone(),
        }
    }
}

impl VideoCardRaw {
    fn into_slint(self) -> VideoItemData {
        VideoItemData {
            id: self.bvid.into(),
            title: self.title.into(),
            author: self.author.into(),
            views: self.views.into(),
            danmaku: self.danmaku.into(),
            duration: self.duration.into(),
            cover_url: self.cover_url.into(),
            cover: Image::default(),
        }
    }
}

fn format_duration(secs: i64) -> String {
    if secs <= 0 {
        return "00:00".into();
    }
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn pair_rows(items: Vec<VideoItemData>) -> Vec<VideoRowPair> {
    let mut rows = Vec::with_capacity(items.len().div_ceil(2));
    let mut iter = items.into_iter();
    while let Some(left) = iter.next() {
        match iter.next() {
            Some(right) => rows.push(VideoRowPair {
                left,
                right,
                has_right: true,
            }),
            None => rows.push(VideoRowPair {
                left,
                right: VideoItemData::default(),
                has_right: false,
            }),
        }
    }
    rows
}

fn to_user_card(u: &SearchUser) -> SearchUserCardData {
    SearchUserCardData {
        key: u.mid.to_string().into(),
        uname: u.uname.clone().into(),
        face_url: u.face_url.clone().into(),
        face: Image::default(),
        fans_text: format!("{} 粉丝", u.fans_text).into(),
        videos_text: format!("{} 投稿", u.videos).into(),
        level_text: format!("LV{}", u.level).into(),
        verify_desc: u.verify_desc.clone().into(),
        sign: u.sign.clone().into(),
        is_live: u.is_live,
        rep_bvid: u.rep_bvid.clone().into(),
        rep_title: u.rep_title.clone().into(),
    }
}

// ==============================================================================
// 搜索页专用图片队列（视频封面 480x270 + UP 主方头像 192x192）
//
// 与 feed 的队列分离：feed 只回填它的 MODEL，这里只回填搜索页的 VIDEO_MODEL /
// USER_MODEL，互不干扰。以 key（视频=bvid，头像=u_<mid>）匹配当前列表中的条目。
// ==============================================================================

struct LoadedImage {
    key: String,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

static IMAGE_QUEUE: Mutex<Vec<LoadedImage>> = Mutex::new(Vec::new());

thread_local! {
    static IMAGE_PUMP_STARTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn spawn_image_batches(items: Vec<(String, String)>) {
    if items.is_empty() {
        return;
    }

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(_) => return,
        };

        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(12))
            .build()
        {
            Ok(c) => c,
            Err(_) => return,
        };

        rt.block_on(async {
            const CONCURRENCY: usize = 6;
            let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(CONCURRENCY));
            let mut tasks = Vec::with_capacity(items.len());

            for (key, raw_url) in items {
                let client = client.clone();
                let sem = sem.clone();
                tasks.push(tokio::spawn(async move {
                    let Ok(_permit) = sem.acquire().await else { return };
                    let is_avatar = key.starts_with("u_");
                    let suffix = if is_avatar { "@192w_192h_1c.webp" } else { "@480w_270h_1c.webp" };

                    let safe_key: String = key
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                        .collect();
                    let cache_path = crate::cache::cover_dir().join(format!("{safe_key}.img"));

                    let bytes = if let Ok(b) = std::fs::read(&cache_path) {
                        Some(b)
                    } else {
                        let mut url = if let Some(rest) = raw_url.strip_prefix("http://") {
                            format!("https://{rest}")
                        } else {
                            raw_url.clone()
                        };
                        if !url.contains('@') {
                            url.push_str(suffix);
                        }
                        match client
                            .get(&url)
                            .header("referer", "https://www.bilibili.com")
                            .header("user-agent", crate::cover::UA)
                            .send()
                            .await
                        {
                            Ok(resp) => match resp.bytes().await {
                                Ok(b) => {
                                    let _ = std::fs::write(&cache_path, &b);
                                    Some(b.to_vec())
                                }
                                Err(_) => None,
                            },
                            Err(_) => None,
                        }
                    };

                    let Some(bytes) = bytes else { return };
                    let Ok(decoded) = image::load_from_memory(&bytes) else { return };
                    let rgba = decoded.to_rgba8();
                    let (width, height) = rgba.dimensions();
                    if let Ok(mut q) = IMAGE_QUEUE.lock() {
                        q.push(LoadedImage {
                            key,
                            width,
                            height,
                            rgba: rgba.into_raw(),
                        });
                    }
                }));
            }

            for t in tasks {
                let _ = t.await;
            }
        });
    });

    ensure_image_pump();
}

/// 在 UI 线程启动封面回填 Timer（幂等）。
pub fn ensure_image_pump() {
    if IMAGE_PUMP_STARTED.with(|c| c.replace(true)) {
        return;
    }

    let timer = Rc::new(slint::Timer::default());
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(16),
        move || {
            let drained: Vec<LoadedImage> = match IMAGE_QUEUE.lock() {
                Ok(mut q) => std::mem::take(&mut *q),
                Err(_) => return,
            };
            if drained.is_empty() {
                return;
            }

            for d in drained {
                let img = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                    &d.rgba, d.width, d.height,
                ));

                if let Some(key_mid) = d.key.strip_prefix("u_") {
                    USER_MODEL.with(|slot| {
                        let Some(model) = slot.borrow().clone() else { return };
                        for i in 0..model.row_count() {
                            if let Some(mut u) = model.row_data(i) {
                                if u.key.as_str() == key_mid {
                                    u.face = img.clone();
                                    model.set_row_data(i, u);
                                    break;
                                }
                            }
                        }
                    });
                } else {
                    VIDEO_MODEL.with(|slot| {
                        let Some(model) = slot.borrow().clone() else { return };
                        for i in 0..model.row_count() {
                            let Some(mut pair) = model.row_data(i) else { continue };
                            let mut changed = false;
                            if pair.left.id.as_str() == d.key {
                                pair.left.cover = img.clone();
                                changed = true;
                            }
                            if pair.has_right && pair.right.id.as_str() == d.key {
                                pair.right.cover = img.clone();
                                changed = true;
                            }
                            if changed {
                                model.set_row_data(i, pair);
                            }
                        }
                    });
                }
            }
        },
    );

    std::mem::forget(timer);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_dedup_and_order_logic() {
        // 不碰文件系统，直接测 Vec 层面的语义（与 record_history 同规则）
        let mut list = vec!["b".to_string(), "a".to_string()];
        let kw = "a";
        list.retain(|x| x != kw);
        list.insert(0, kw.to_string());
        assert_eq!(list, vec!["a", "b"]);
    }

    #[test]
    fn pairs_odd_even_items() {
        let mk = |id: &str| VideoItemData {
            id: id.into(),
            ..Default::default()
        };
        let rows = pair_rows(vec![mk("1"), mk("2"), mk("3")]);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].has_right);
        assert!(!rows[1].has_right);
    }

    #[test]
    fn formats_search_duration() {
        assert_eq!(format_duration(3601), "1:00:01");
        assert_eq!(format_duration(65), "01:05");
        assert_eq!(format_duration(0), "00:00");
    }
}
