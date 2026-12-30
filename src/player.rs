// ==============================================================================
// 播放器与二级页面编排 (Player & Detail View Orchestration)
//
// 1. 切换至二级详情页 (app_mode = 1)，封面先垫底杜绝黑屏
// 2. 拉取视频详情 (video_detail) 并回填 UP 主、标题、点赞/投币/收藏数、横竖屏标识
// 3. 拉取相关视频流 (related_videos) 与真实评论列表 (video_comments)
// 4. 根据视频真实分辨率动态自适应 SurfaceView (横屏 16:9 / 竖屏 48%)
// 5. 拉取 DASH playurl -> 下载流 -> MediaCodec 硬解送显 + PTS 时间戳帧同步
// ==============================================================================

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Mutex;
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};

use crate::{AppWindow, CommentItemData, RelatedVideoData};

/// 全局解码器句柄
static CURRENT: Mutex<Option<crate::video_decoder::VideoDecoder>> = Mutex::new(None);
/// 全局音频解码器句柄
static AUDIO_DECODER: Mutex<Option<crate::audio_decoder::AudioDecoder>> = Mutex::new(None);
/// 全局播放时钟（音频主时钟）。暂停/恢复要能拿到它。
static AUDIO_CLOCK: Mutex<Option<std::sync::Arc<crate::audio_out::PlayClock>>> = Mutex::new(None);
/// 当前视频流的 SharedBuffer。回前台重建解码器时复用同一份，
/// 这样后台期间下载的进度不会丢。
static CURRENT_BUFFER: Mutex<Option<std::sync::Arc<crate::stream_source::SharedBuffer>>> =
    Mutex::new(None);
static CURRENT_AUDIO_BUFFER: Mutex<Option<std::sync::Arc<crate::stream_source::SharedBuffer>>> =
    Mutex::new(None);
/// 当前会话所有下载任务的取消标志：切视频/返回首页时立即置位，旧下载线程立刻停止抢带宽和写盘
static DOWNLOAD_CANCELS: Mutex<Vec<std::sync::Arc<AtomicBool>>> = Mutex::new(Vec::new());
/// 后台重建视频解码器的代数（防多次 Resume/Start 叠加起多个解码器）
static BG_RESUME_GEN: AtomicU64 = AtomicU64::new(0);
/// 进度轮询代数：原地重播/切清晰度重启进度轮询时旧线程自动退出，防止双轮询并发触发连播
static POLLER_GEN: AtomicU64 = AtomicU64::new(0);
static LAST_KNOWN_VIDEO_PTS_US: AtomicI64 = AtomicI64::new(0);
/// 用户在待播流 URL 尚未拉取完成前就点了播放键
static USER_WANTS_PLAY: AtomicBool = AtomicBool::new(false);
/// 当前视频分辨率（宽, 高）。全屏 letterbox 计算要用。
static VIDEO_SIZE: Mutex<Option<(i32, i32)>> = Mutex::new(None);
/// 全局播放会话序列号，杜绝多任务并发争抢 Surface 与 Codec 冲突
static PLAY_SESSION: AtomicU64 = AtomicU64::new(0);

/// 当前视频标题 / UP 主 / 封面 URL 快照（供后台媒体卡片同步，无需跨线程读 Slint 属性）
static LAST_META_INFO: Mutex<Option<(String, String, String)>> = Mutex::new(None);

/// 当前视频的 aid / bvid / UP mid。
///
/// 登录状态变化后要重新拉评论区（未登录 3 条，登录后 20 条/页），
/// 那时播放上下文早就散在栈上了，只能靠这几个全局量。
static CURRENT_AID: AtomicU64 = AtomicU64::new(0);
/// 当前视频的 cid。切换清晰度时要重新请求 playurl，那时得知道 cid。
static CURRENT_CID: AtomicU64 = AtomicU64::new(0);
static CURRENT_OWNER: AtomicU64 = AtomicU64::new(0);
static CURRENT_BVID: Mutex<Option<String>> = Mutex::new(None);
/// 当前视频总时长（微秒）。UI 传来的进度是 0.0~1.0，换算成 PTS 要用它。
/// 0 表示未知（此时 seek 直接忽略，避免跳到片头）。
static DURATION_US: AtomicI64 = AtomicI64::new(0);

/// 「自动播放关闭」时暂存的待播流信息。
///
/// 用户点播放键时用它启动，省掉重新请求 playurl（那要 WBI 签名 + 一次
/// 网络往返，体验上会明显卡一下）。
struct PendingStream {
    session: u64,
    bvid: String,
    urls: Vec<String>,
    audio_urls: Vec<String>,
    duration_us: i64,
}

static PENDING_STREAM: Mutex<Option<PendingStream>> = Mutex::new(None);

/// 用户手动指定的清晰度 id（0 = 自动）。
///
/// 放在全局而不是参数里：清晰度是"这一路播放的偏好"，
/// 用户在详情页点一下就要立刻重播生效，那时 play() 早已返回，
/// 拿不到局部变量。
static DESIRED_QN: AtomicU64 = AtomicU64::new(0);

/// 当前这次播放实际拿到的视频高度（用于 UI 回显）
static ACTUAL_HEIGHT: AtomicU64 = AtomicU64::new(0);

/// 当前视频的清晰度候选（id, 文案），供 UI 菜单用
static QUALITY_LIST: Mutex<Vec<(u64, String)>> = Mutex::new(Vec::new());

/// 用户在清晰度菜单里选中的**下标**（0 = 自动）。
///
/// 为什么存下标而不是 qid：不同视频支持的档位不同（这个视频有 1080P，
/// 那个只有 720P），qid 直接套到别的视频上会指向不存在的档位。
/// 下标也存在同一份菜单结构上（labels 的下标），语义一致。
///
/// 持久化到 settings 的键 `quality_index` —— 重启 App 后要还原，
/// 否则用户每次打开都得重选一次。
static QUALITY_LIST_INDEX: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// 相关推荐视频模型句柄（仅在 UI 线程访问，杜绝跨线程 Send 冲突）
    static RELATED_MODEL: RefCell<Option<Rc<VecModel<RelatedVideoData>>>> = const { RefCell::new(None) };
}

/// 全局纯数据相关推荐列表（跨线程安全，自动连播用它避免 thread_local 无法访问）
static CURRENT_RELATED: Mutex<Vec<RawRelated>> = Mutex::new(Vec::new());
/// 已连播历史（防止两视频相互推荐陷入死循环）
static PLAYED_HISTORY: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// 纯数据详情包装，满足跨线程 Send 契约
struct RawDetail {
    bvid: String,
    title: String,
    desc: String,
    author: String,
    views: String,
    danmaku: String,
    likes: String,
    coins: String,
    favorites: String,
    shares: String,
    pubdate: String,
    is_vertical: bool,
    up_fans: String,
    up_videos: String,
}

/// 纯数据相关视频包装
#[derive(Clone)]
struct RawRelated {
    bvid: String,
    title: String,
    author: String,
    views: String,
    danmaku: String,
    duration: String,
    cover_url: String,
}

/// 纯数据评论包装
struct RawComment {
    rpid: u64,
    user_name: String,
    user_face: String,
    content: String,
    likes: String,
    pubtime: String,
    level: u32,
    is_vip: bool,
    is_up: bool,
    location: String,
    reply_count: u32,
    sub_authors: Vec<String>,
    sub_contents: Vec<String>,
}


/// 把播放链路失败原因写进 UI。
///
/// 为什么必须有这一步：早期所有失败分支都只 `log` 然后 `return`，
/// 界面上永远停在"视频加载中…"。用户看到的是一个不动也不报错的播放器，
/// 唯一出路是手动返回，体感就是"点了一下没反应，然后自己跳了下一个视频"。
fn report_fail(window: &slint::Weak<AppWindow>, msg: String) {
    // 只报告当前活跃会话的错误，旧会话的迟到错误直接忽略
    report_fail_for(window, PLAY_SESSION.load(Ordering::SeqCst), msg);
}

fn report_fail_for(window: &slint::Weak<AppWindow>, session: u64, msg: String) {
    crate::mxprobe::log_public(&format!("[播放失败 session={session}] {msg}"));
    let w = window.clone();
    let msg2 = msg.clone();
    let _ = window.upgrade_in_event_loop(move |w| {
        if PLAY_SESSION.load(Ordering::SeqCst) != session {
            return;
        }
        crate::video_surface::set_visible(false);
        let mut d = w.get_current_detail();
        d.is_ready = false;
        d.load_error = msg2.as_str().into();
        w.set_current_detail(d);
        w.set_play_paused(true);
        w.set_awaiting_play(false);
        w.set_playback_started(false);
    });
    let _ = w;
}

// ==============================================================================
// 前后台切换
//
// 用户切换前后的诉求不同，必须区别对待：
//   前台：画面 + 声音都要，且音画同步
//   后台：**只要声音**。视频画面没人看，继续解码白白耗电；而且 Surface
//         在后台多半已被系统销毁，往失效 Surface 送帧没有任何意义。
//
// 因此核心策略是：
//   进后台 → 停视频解码器（保留音频解码器与下载）
//   回前台 → 重建 Surface，再起视频解码器，并以音频时钟为基准续播
//
// 为什么"回前台能自然接上"：
//   音画同步本来就是每帧读 audio_clock.position_us() 再决定等/追。
//   新建的视频解码器从关键帧开始，第一帧 PTS 多数情况下早于音频位置，
//   于是走"落后 >300ms 就丢帧"的路径快速追上，之后逐帧对齐。
//   不需要任何额外的"重新同步"代码。
// ==============================================================================

/// 当前是否处于后台（后台时视频解码器应为 None）
static IN_BACKGROUND: AtomicBool = AtomicBool::new(false);

/// 进后台时是否主动停掉了视频解码器（回前台只在这种情况下才重建，避免重复叠解码器）
static VIDEO_STOPPED_BY_BG: AtomicBool = AtomicBool::new(false);
/// 前台视频重建防重入锁（1.5s 窗口内只允许一个重建任务执行）
static RESUME_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
/// 当前 Activity 窗口是否收到了真正的 MainEvent::Destroy（区别于后台 Stop 或异常退出事件循环）
static WINDOW_DESTROYED_FLAG: AtomicBool = AtomicBool::new(false);
/// Activity 重建时标记「正在保活迁移播放会话到新窗口」，防止 Start 与新窗口绑定互相抢重建
static REBUILDING_WINDOW_SESSION: AtomicBool = AtomicBool::new(false);

/// 保存最新的 AndroidApp（Activity 重建后是新的实例），供 Surface 切到新窗口使用
static ACTIVE_ANDROID_APP: Mutex<Option<slint::android::AndroidApp>> = Mutex::new(None);

pub fn is_in_background() -> bool {
    IN_BACKGROUND.load(Ordering::SeqCst)
}

/// 当前是否有正在播放/存活的后台会话（用于区分「用户在首页返回退出 App」与「Activity 被异常重建」）
pub fn has_live_session() -> bool {
    AUDIO_CLOCK
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .map(|c| !c.is_dead())
        .unwrap_or(false)
        && !current_bvid().is_empty()
}

pub fn take_window_destroy_flag() -> bool {
    WINDOW_DESTROYED_FLAG.swap(false, Ordering::SeqCst)
}

pub fn on_destroy_event() {
    crate::mxprobe::log_public("[Lifecycle] 收到 Destroy：当前窗口实例即将销毁");
    WINDOW_DESTROYED_FLAG.store(true, Ordering::SeqCst);
}

pub fn note_android_app_for_rebuild(app: slint::android::AndroidApp) {
    if let Ok(mut g) = ACTIVE_ANDROID_APP.lock() {
        *g = Some(app);
    }
}

pub fn on_lifecycle(kind: &str) {
    let to_background = kind == "Pause" || kind == "Stop";
    let to_foreground = kind == "Start" || kind == "Resume";

    if to_background {
        if !IN_BACKGROUND.swap(true, Ordering::SeqCst) {
            crate::mxprobe::log_public("[Lifecycle] 进入后台：停视频解码，保留音频");
            // 后台无画面，切回「音频时钟」模式，音频按自身节奏自然播放
            if let Some(ref clk) = AUDIO_CLOCK.lock().ok().and_then(|g| g.clone()) {
                clk.set_video_master(false);
                clk.set_fg_catchup(false);
            }
            let mut stopped_any = false;
            if let Ok(mut cur) = CURRENT.lock() {
                if let Some(mut d) = cur.take() {
                    d.stop();
                    stopped_any = true;
                }
            }
            VIDEO_STOPPED_BY_BG.store(stopped_any, Ordering::SeqCst);
            crate::video_surface::set_visible(false);
        }
    } else if to_foreground {
        let was_bg = IN_BACKGROUND.swap(false, Ordering::SeqCst);
        crate::mxprobe::log_public(&format!("[Lifecycle] {kind} 回到前台 (was_bg={was_bg})"));
        if kind == "Resume" || kind == "Start" {
            // 回前台时加固一次返回回调（防止 Surface 重建/decor 切换后栈顶被系统默认回调覆盖）
            std::thread::spawn(|| {
                let ok = crate::android_window::register_back_bridge();
                if !ok {
                    crate::mxprobe::log_public("[Back] 回前台重注册返回回调未成功");
                }
            });
        }

        let has_clock = AUDIO_CLOCK
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .map(|c| !c.is_dead())
            .unwrap_or(false);
        if !has_clock {
            return;
        }

        // 若当前已有视频解码器在跑（例如只是弹出系统权限框触发了 Pause/Resume 对），
        // 只恢复画面可见即可，绝不能重复创建第二个解码器。
        let already_running = CURRENT.lock().map(|c| c.is_some()).unwrap_or(false);
        if already_running {
            if !crate::settings::get_bool("audio_only", false) {
                crate::video_surface::set_visible(true);
            }
            VIDEO_STOPPED_BY_BG.store(false, Ordering::SeqCst);
            // 只是短暂 Pause/Resume（如权限弹框）：若原先在播且非回后台追赶，恢复前台「音频追视频」
            if !was_bg {
                if let Some(ref clk) = AUDIO_CLOCK.lock().ok().and_then(|g| g.clone()) {
                    if !clk.is_paused() {
                        clk.set_fg_catchup(false);
                        clk.set_video_master(true);
                    }
                }
            }
            return;
        }

        // 只有在后台确实停掉了解码器、或当前没有解码器但处于播放会话中时才重建。
        // 防抖：正在执行重建（1.5s 内已有线程在处理 CURRENT）时忽略重复的 Start/Resume，避免多线程互相 stop 对方的解码器！
        if was_bg || VIDEO_STOPPED_BY_BG.load(Ordering::SeqCst) {
            if RESUME_IN_FLIGHT.swap(true, Ordering::SeqCst) {
                crate::mxprobe::log_public(&format!("[Lifecycle] {kind} 忽略：已有前台视频重建正在进行中"));
                return;
            }
            VIDEO_STOPPED_BY_BG.store(false, Ordering::SeqCst);
            resume_video_after_background();
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(1500));
                RESUME_IN_FLIGHT.store(false, Ordering::SeqCst);
            });
        }
    }
}

fn current_video_pts_safe() -> i64 {
    CURRENT
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|d| d.controls.last_pts_us()))
        .unwrap_or(0)
}

/// 回前台后重建视频链路（Surface → 解码器），音频不受影响。
fn resume_video_after_background() {
    let buffer = CURRENT_BUFFER.lock().ok().and_then(|g| g.clone());
    let Some(buffer) = buffer else {
        crate::mxprobe::log_public("[Lifecycle] 没有视频缓冲，无法恢复");
        return;
    };

    let session = PLAY_SESSION.load(Ordering::SeqCst);
    let gen = BG_RESUME_GEN.fetch_add(1, Ordering::SeqCst) + 1;

    let clock = AUDIO_CLOCK.lock().ok().and_then(|g| g.clone());
    let clock_paused = clock.as_ref().map(|c| c.is_paused()).unwrap_or(true);
    let clock_pos = clock.as_ref().map(|c| c.position_us()).unwrap_or(-1);
    let dur = DURATION_US.load(Ordering::SeqCst);
    let mut resume_pos_us = if clock_pos > 0 { clock_pos } else { LAST_KNOWN_VIDEO_PTS_US.load(Ordering::SeqCst).max(0) };

    // 若切后台前已播到末尾（播放已结束/停在最后一帧）：回前台不主动 seek 重播，
    // 保持停在末尾状态，避免后台切换触发莫名其妙的循环连播。
    let was_already_at_end = dur > 0 && resume_pos_us >= dur.saturating_sub(800_000);
    if was_already_at_end {
        crate::mxprobe::log_public("[Lifecycle] 切后台前已在末尾，回前台保持末尾暂停状态");
        if let Some(ref c) = clock {
            c.set_paused(true);
        }
        if let Some(w) = crate::login::global_window() {
            let _ = w.upgrade_in_event_loop(|ui| ui.set_play_paused(true));
        }
        return;
    }
    if dur > 0 {
        resume_pos_us = resume_pos_us.min(dur.saturating_sub(500_000)).max(0);
    }
    let audio_only = crate::settings::get_bool("audio_only", false);

    std::thread::spawn(move || {
        // 回前台后系统重建窗口/Surface 需要一点时间；若第一次拿不到有效 Surface，
        // 调用 force_reattach_surface() 重建全新 SurfaceView，再重试最多 12 秒。
        let mut win_opt = None;
        for attempt in 0..30 {
            if PLAY_SESSION.load(Ordering::SeqCst) != session
                || BG_RESUME_GEN.load(Ordering::SeqCst) != gen
                || IN_BACKGROUND.load(Ordering::SeqCst)
            {
                return;
            }
            if let Some(w) = crate::video_surface::acquire_native_window() {
                win_opt = Some(w);
                break;
            }
            if attempt == 2 || attempt == 10 || attempt == 20 {
                crate::mxprobe::log_public(&format!("[Lifecycle] 恢复等待 Surface (attempt={attempt})，触发重建"));
                crate::video_surface::force_reattach_surface();
                crate::video_surface::set_visible(true);
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }

        let Some(win_ref) = win_opt else {
            crate::mxprobe::log_public("[Lifecycle] 恢复失败：Surface 12s 内未就绪");
            return;
        };

        // 若用户在后台点了暂停，回前台保持暂停（clock_paused 已为 true），画面照样显示第一帧
        if !audio_only {
            crate::video_surface::set_visible(true);
        }
        crate::mxprobe::log_public(&format!(
            "[Lifecycle] 重建视频解码器并从 {}ms 续播（原时钟暂停={}）",
            resume_pos_us / 1000, clock_paused
        ));

        // 取「此刻」最新音频位置 seek（不能用在等 Surface 之前抓的旧快照，否则等了几秒后画面一起步就落后音频好几秒）
        let fresh_audio_us = clock
            .as_ref()
            .map(|c| c.audio_position_us())
            .filter(|&p| p > 0)
            .unwrap_or(resume_pos_us);
        // 后台/回前台瞬间采用「视频追音频」追赶模式：画面 seek 到音频当前位置并快速追齐，对齐后切回前台「音频追视频」
        if let Some(ref c) = clock {
            if !clock_paused {
                c.set_video_master(false);
                c.set_fg_catchup(true);
            }
        }

        let dec = crate::video_decoder::VideoDecoder::start(
            buffer,
            clock.clone(),
            win_ref,
            move || {
                crate::mxprobe::log_public("[Lifecycle] 视频已恢复送显");
            },
            |e| {
                crate::mxprobe::log_public(&format!("[Lifecycle] 恢复后解码失败: {e}"));
            },
        );
        if clock_paused {
            dec.controls.set_paused(true);
        } else if let Some(ref c) = clock {
            c.set_paused(false);
        }
        dec.controls.duration_us.store(dur, Ordering::SeqCst);
        if fresh_audio_us > 0 {
            dec.controls.request_seek(fresh_audio_us);
        }
        // 超时兜底修正：回前台「视频追音频」若 3.5s 仍未对齐（说明 seek 目标区网络还没拉到），
        // 不能直接硬切「音频追视频」（否则声音会领先画面数秒且永远回不去）！
        // 正确做法：重发一次视频 seek 到「当前最新音频位置」追赶，总共尝试最多 3 次（约 10s）直到真对齐。
        if let Some(ref c) = clock {
            let clk_to = c.clone();
            let sess_for_to = session;
            let gen_for_to = gen;
            std::thread::spawn(move || {
                let mut last_pts_seen = -1i64;
                let mut last_progress_at = std::time::Instant::now();
                let mut reseek_count = 0;
                for _ in 0..50 {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    // 严格按 BG_RESUME_GEN + PLAY_SESSION 双重校验退出，旧重建任务的监控绝不干预新解码器！
                    if PLAY_SESSION.load(Ordering::SeqCst) != sess_for_to
                        || BG_RESUME_GEN.load(Ordering::SeqCst) != gen_for_to
                        || IN_BACKGROUND.load(Ordering::SeqCst)
                    {
                        return;
                    }
                    if !clk_to.is_fg_catchup() {
                        return; // 已正常对齐交棒
                    }
                    let cur_pts = CURRENT
                        .lock()
                        .ok()
                        .and_then(|c| c.as_ref().map(|d| d.controls.last_pts_us()))
                        .unwrap_or(-1);
                    if cur_pts != last_pts_seen {
                        last_pts_seen = cur_pts;
                        last_progress_at = std::time::Instant::now();
                    }
                    // 只有画面 PTS 连续 3.5 秒纹丝不动（说明 seek 目标区下载断粮卡死了），才重发一次新 seek！
                    // 画面正在推进时绝不打断解码器。
                    if last_progress_at.elapsed() >= std::time::Duration::from_millis(3500) {
                        last_progress_at = std::time::Instant::now();
                        reseek_count += 1;
                        let fresh_a = clk_to.audio_position_us().max(0);
                        if let Ok(cur) = CURRENT.lock() {
                            if let Some(ref d) = *cur {
                                d.controls.request_seek(fresh_a);
                            }
                        }
                        crate::mxprobe::log_public(&format!(
                            "[AVSync] 回前台画面 3.5s 无进展（v={}ms），重发 seek 到最新音频 {}ms (#{reseek_count})",
                            cur_pts / 1000, fresh_a / 1000
                        ));
                    }
                }
                // 15s 仍未对齐：交棒前把音频重锚到当前画面位置（既然网络太慢，让声音贴画面是最稳的）
                clk_to.reanchor_audio_pos(current_video_pts_safe().max(0));
                clk_to.set_fg_catchup(false);
                clk_to.set_video_master(true);
                crate::mxprobe::log_public("[AVSync] 回前台追赶达到 15s 上限，以画面当前位置重锚音频后切回音频追视频");
            });
        }

        if PLAY_SESSION.load(Ordering::SeqCst) != session
            || BG_RESUME_GEN.load(Ordering::SeqCst) != gen
        {
            let mut d = dec;
            d.stop();
            return;
        }
        if let Ok(mut cur) = CURRENT.lock() {
            if cur.is_some() {
                let mut d = dec;
                d.stop();
            } else {
                *cur = Some(dec);
            }
        }
    });
}

/// 停止当前播放并隐藏视频层
pub fn stop_play() {
    PLAY_SESSION.fetch_add(1, Ordering::SeqCst);
    BG_RESUME_GEN.fetch_add(1, Ordering::SeqCst);
    stop_current();
    crate::media_session::clear_media_session();
    // 用 alpha=0 隐藏，不销毁 Surface。
    // 曾经这里走 INVISIBLE，结果返回后再进下一个视频 Surface 再也 attach
    // 不回来（isValid 恒 false），一路刷到「等待渲染表面超时」。
    //
    // 也不要在这里把 View 高度改成 0 来"收起"—— 高度归零同样会让系统
    // 销毁 Surface，是和 INVISIBLE 一模一样的坑。
    // 保持原有尺寸、只调 alpha，是唯一能留住 Surface 的做法。
    crate::video_surface::hide_surface();
}

/// Activity 被系统销毁重建后，新窗口进来时的处理。
///
/// 核心原则：**绝不能把「Activity 重建」等同于「用户退出视频回主页」**！
/// 曾经这里无条件 stop_current() + PLAY_SESSION++ + 新建默认主页窗口，导致只要后台切回时
/// Activity 因任何原因重建（配置变更、任务栈叠了新实例、Slint 事件循环异常退出），
/// 正在播放的视频就会瞬间中断、用户被弹回首页 —— 而后台音频还在响到那一刻才被掐掉。
pub fn reset_for_new_window() {
    // 正在后台存活播放的会话判定：有活着的音频时钟，且未超出时长末尾
    let clock_opt = AUDIO_CLOCK.lock().ok().and_then(|g| g.clone());
    let audio_alive = clock_opt
        .as_ref()
        .map(|c| !c.is_dead())
        .unwrap_or(false);
    let bvid = current_bvid();

    if audio_alive && !bvid.is_empty() {
        crate::mxprobe::log_public(&format!(
            "[Window] Activity 重建 → 进入「保活迁移」：保留音频/下载会话，恢复详情页与新窗口画面 (bvid={bvid})"
        ));
        REBUILDING_WINDOW_SESSION.store(true, Ordering::SeqCst);

        // 1. 只停挂在旧窗口上的视频解码器；音频解码器、AAudio 输出、下载全部继续跑！
        if let Ok(mut cur) = CURRENT.lock() {
            if let Some(mut d) = cur.take() {
                d.stop();
            }
        }
        // 2. 旧 SurfaceView 属于旧 Activity 窗口，丢弃引用以便在新窗口重建
        crate::video_surface::reset_for_new_window();
        BG_RESUME_GEN.fetch_add(1, Ordering::SeqCst);

        // 3. 注意：绝不能递增 PLAY_SESSION，也不能 cancel 下载！
        //    只递增 POLLER_GEN / COMMENT_GEN，让旧窗口弱引用（属于旧 Slint 线程）的回调自然失效，随后在新窗口重开。
        POLLER_GEN.fetch_add(1, Ordering::SeqCst);
        let keep_sort = COMMENT_STATE.lock().map(|g| g.sort).unwrap_or(1);
        COMMENT_GEN.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut g) = COMMENT_STATE.lock() {
            *g = CommentPage {
                sort: keep_sort,
                gen: COMMENT_GEN.load(Ordering::SeqCst),
                ..CommentPage::default()
            };
        }

        // 4. 新窗口默认处于前台（系统即将发 Start/Resume/InitWindow）
        IN_BACKGROUND.store(false, Ordering::SeqCst);
        VIDEO_STOPPED_BY_BG.store(true, Ordering::SeqCst);

        // 5. 界面恢复在 lib.rs 中创建好新 main_window 后调用 attach_detail_to_window(&main_window) 执行
        //    （此时新 Weak 绑定在当前新 Slint 线程，线程亲和性正确）。
        let _ = clock_opt;

        // 延迟一拍把 REBUILDING_WINDOW_SESSION 放下，让随后到达的 Start 负责画面解码器重建
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            REBUILDING_WINDOW_SESSION.store(false, Ordering::SeqCst);
            // 若 1.5s 后仍在前台但没有视频解码器（例如 Start 早于窗口创建），主动触发一次画面恢复
            if !IN_BACKGROUND.load(Ordering::SeqCst)
                && CURRENT.lock().map(|c| c.is_none()).unwrap_or(false)
            {
                crate::mxprobe::log_public("[Window] 保活迁移补触发前台视频重建");
                resume_video_after_background();
            }
        });
        return;
    }

    // ---- 无活跃播放会话：走原来的干净重置 ----
    crate::mxprobe::log_public("[Window] 新窗口进入，无活跃播放会话，复位进程级状态");
    stop_current();
    crate::video_surface::reset_for_new_window();

    PLAY_SESSION.fetch_add(1, Ordering::SeqCst);
    POLLER_GEN.fetch_add(1, Ordering::SeqCst);
    BG_RESUME_GEN.fetch_add(1, Ordering::SeqCst);
    COMMENT_GEN.fetch_add(1, Ordering::SeqCst);

    let keep_sort = COMMENT_STATE.lock().map(|g| g.sort).unwrap_or(1);
    if let Ok(mut g) = COMMENT_STATE.lock() {
        *g = CommentPage {
            sort: keep_sort,
            gen: COMMENT_GEN.load(Ordering::SeqCst),
            ..CommentPage::default()
        };
    }

    IN_BACKGROUND.store(false, Ordering::SeqCst);
    VIDEO_STOPPED_BY_BG.store(false, Ordering::SeqCst);
    USER_WANTS_PLAY.store(false, Ordering::SeqCst);

    CURRENT_AID.store(0, Ordering::SeqCst);
    CURRENT_CID.store(0, Ordering::SeqCst);
    CURRENT_OWNER.store(0, Ordering::SeqCst);
    DURATION_US.store(0, Ordering::SeqCst);
    LAST_KNOWN_VIDEO_PTS_US.store(0, Ordering::SeqCst);
    if let Ok(mut g) = CURRENT_BVID.lock() {
        *g = None;
    }
    if let Ok(mut g) = CURRENT_RELATED.lock() {
        g.clear();
    }
    if let Ok(mut g) = PENDING_STREAM.lock() {
        g.take();
    }
    if let Ok(mut g) = CURRENT_BUFFER.lock() {
        if let Some(b) = g.take() {
            b.cancel();
        }
    }
    if let Ok(mut g) = CURRENT_AUDIO_BUFFER.lock() {
        if let Some(b) = g.take() {
            b.cancel();
        }
    }
    if let Ok(mut g) = DOWNLOAD_CANCELS.lock() {
        for c in g.drain(..) {
            c.store(true, Ordering::SeqCst);
        }
    }
}

/// Activity 重建保活迁移后：在新窗口上回填「详情页」界面数据，绝不落回 `app_mode = 0` 主页。
/// 注意本函数在 `android_main`（新 Slint UI 线程）中被同步调用，使用 `main_window` 直接赋值属性。
pub fn attach_detail_to_window(main_window: &AppWindow) {
    let bvid = current_bvid();
    if bvid.is_empty() {
        return;
    }
    let has_session = AUDIO_CLOCK
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .map(|c| !c.is_dead())
        .unwrap_or(false);
    if !has_session {
        return;
    }
    let session = PLAY_SESSION.load(Ordering::SeqCst);
    let dur = DURATION_US.load(Ordering::SeqCst);
    let pos_us = LAST_KNOWN_VIDEO_PTS_US.load(Ordering::SeqCst).max(0);
    let is_paused = AUDIO_CLOCK
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .map(|c| c.is_paused())
        .unwrap_or(false);
    let has_decoder = CURRENT.lock().map(|c| c.is_some()).unwrap_or(false);

    main_window.set_app_mode(1);
    main_window.set_detail_return_mode(0);
    main_window.set_awaiting_play(false);
    main_window.set_play_paused(is_paused);
    main_window.set_playback_started(true);
    main_window.set_set_audio_only(crate::settings::get_bool("audio_only", false));

    let labels: Vec<String> = std::iter::once("自动".to_string())
        .chain(
            QUALITY_LIST
                .lock()
                .map(|g| g.iter().map(|(_, l)| l.clone()).collect::<Vec<_>>())
                .unwrap_or_default()
                .into_iter(),
        )
        .collect();
    if !labels.is_empty() {
        let model: Vec<slint::SharedString> = labels.iter().map(|s| s.as_str().into()).collect();
        main_window.set_quality_options(ModelRc::new(VecModel::from(model)));
    }
    main_window.set_quality_index(QUALITY_LIST_INDEX.load(Ordering::SeqCst) as i32);

    let mut detail = main_window.get_current_detail();
    detail.bvid = bvid.clone().into();
    detail.is_ready = true;
    main_window.set_current_detail(detail);

    if dur > 0 {
        main_window.set_play_time_total(fmt_time(dur / 1_000_000).into());
        main_window.set_play_time_current(fmt_time(pos_us / 1_000_000).into());
        main_window.set_play_progress((pos_us as f64 / dur as f64).clamp(0.0, 1.0) as f32);
    }

    // 重挂进度轮询到新窗口弱引用（新线程上创建的 Weak，线程亲和性正确）
    if dur > 0 {
        spawn_progress_poller(main_window.as_weak(), session, dur);
    }

    // 后台拉取该 bvid 的标题/简介/UP 主/封面/评论/相关推荐元数据并回填到当前全局窗口（仅展示，不重启播放！）
    let bvid_c = bvid.clone();
    std::thread::spawn(move || {
        let Some(client) = crate::client() else { return };
        if let Ok(d) = crate::block_on(client.video_detail(&bvid_c)) {
            let aid = d.aid;
            let owner_mid = d.owner_mid;
            let is_vert = d.is_vertical;
            let pic_url = d.pic.clone();
            let face_url = d.owner_face.clone();
            let title = d.title.clone();
            let desc = d.desc.clone();
            let author = d.owner_name.clone();
            let views = d.views_str();
            let danmaku = d.danmaku_str();
            let likes = d.likes_str();
            let coins = d.coins_str();
            let favorites = d.favorites_str();
            let shares = d.shares_str();
            let pubdate = d.pubdate_str();
            let bvid_match = bvid_c.clone();

            crate::video_surface::run_on_ui_thread(move || {
                crate::video_surface::setup_on_main_thread();
                let ao = crate::settings::get_bool("audio_only", false);
                if !ao {
                    crate::video_surface::set_visible(true);
                }
                crate::video_surface::set_adaptive_layout(is_vert);
            });

            if let Some(ui_w) = crate::login::global_window() {
                let _ = ui_w.upgrade_in_event_loop(move |ui| {
                    if current_bvid() != bvid_match {
                        return;
                    }
                    let mut cur = ui.get_current_detail();
                    if cur.title.is_empty() || cur.title.starts_with("正在获取") || cur.bvid != bvid_match.as_str() {
                        cur.bvid = bvid_match.as_str().into();
                    }
                    cur.title = title.into();
                    cur.desc = desc.into();
                    cur.author = author.into();
                    cur.views = views.into();
                    cur.danmaku = danmaku.into();
                    cur.likes = likes.into();
                    cur.coins = coins.into();
                    cur.favorites = favorites.into();
                    cur.shares = shares.into();
                    cur.pubdate = pubdate.into();
                    cur.is_vertical = is_vert;
                    cur.is_ready = true;
                    ui.set_current_detail(cur);
                });
            }

            if !pic_url.is_empty() {
                if let Some((w, h, rgba)) = fetch_rgba_rect(&pic_url) {
                    if let Some(ui_w) = crate::login::global_window() {
                        let bm = bvid_c.clone();
                        let _ = ui_w.upgrade_in_event_loop(move |ui| {
                            if current_bvid() != bm {
                                return;
                            }
                            let mut cur = ui.get_current_detail();
                            cur.cover = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h));
                            ui.set_current_detail(cur);
                        });
                    }
                }
            }
            if !face_url.is_empty() {
                if let Some((w, h, rgba)) = fetch_rgba_square(&face_url) {
                    if let Some(ui_w) = crate::login::global_window() {
                        let bm = bvid_c.clone();
                        let _ = ui_w.upgrade_in_event_loop(move |ui| {
                            if current_bvid() != bm {
                                return;
                            }
                            let mut cur = ui.get_current_detail();
                            cur.author_face = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h));
                            ui.set_current_detail(cur);
                        });
                    }
                }
            }
            if aid > 0 {
                let session_now = PLAY_SESSION.load(Ordering::SeqCst);
                if let Some(ui_w) = crate::login::global_window() {
                    spawn_comment_load(ui_w, client.clone(), aid, owner_mid, session_now);
                }
            }
            spawn_related_load_for_current(client.clone(), bvid_c.clone());
        }
    });
    let _ = has_decoder;
}

/// 仅重新拉取相关推荐并写入全局 CURRENT_RELATED（用于新窗口相关推荐展示，不强求旧 thread_local 模型）
fn spawn_related_load_for_current(client: bli_protocol::BiliClient, bvid: String) {
    std::thread::spawn(move || {
        if let Ok(related) = crate::block_on(client.related_videos(&bvid)) {
            let raw_rel: Vec<RawRelated> = related
                .into_iter()
                .map(|r| RawRelated {
                    bvid: r.bvid,
                    title: r.title,
                    author: r.author,
                    views: r.views,
                    danmaku: r.danmaku,
                    duration: r.duration,
                    cover_url: r.cover_url,
                })
                .collect();
            if let Ok(mut g) = CURRENT_RELATED.lock() {
                *g = raw_rel.clone();
            }
            if let Some(ui_w) = crate::login::global_window() {
                let raw_for_ui = raw_rel;
                let _ = ui_w.upgrade_in_event_loop(move |ui| {
                    let ui_list: Vec<RelatedVideoData> = raw_for_ui
                        .into_iter()
                        .map(|r| RelatedVideoData {
                            bvid: r.bvid.as_str().into(),
                            title: r.title.as_str().into(),
                            author: r.author.as_str().into(),
                            views: r.views.as_str().into(),
                            danmaku: r.danmaku.as_str().into(),
                            duration: r.duration.as_str().into(),
                            cover: Image::default(),
                            cover_url: r.cover_url.as_str().into(),
                        })
                        .collect();
                    ui.set_related_videos(ModelRc::new(VecModel::from(ui_list)));
                });
            }
        }
    });
}

/// 播放指定 bvid 并切换到二级页面。
///
/// `auto_play == false` 时：只拉详情 + 封面 + 评论 + 相关推荐 + 播放地址，
/// **不启动下载、不碰 Surface、不创建解码器**，界面停在封面 + 播放按钮。
/// 用户点播放后再走 `start_playback()`，体验和 B 站网页版一致。
pub fn play(window: slint::Weak<AppWindow>, bvid: String, auto_play: bool) {
    let my_session = PLAY_SESSION.fetch_add(1, Ordering::SeqCst) + 1;
    // 新会话先把时长清零：seek 在时长未知时会安全忽略，
    // 总比拿上一个视频的时长算出一个荒谬的跳转点强。
    DURATION_US.store(0, Ordering::SeqCst);
    USER_WANTS_PLAY.store(false, Ordering::SeqCst);
    LAST_KNOWN_VIDEO_PTS_US.store(0, Ordering::SeqCst);
    if let Ok(mut g) = CURRENT_BVID.lock() {
        *g = Some(bvid.clone());
    }
    // 立即用新 bvid 重置媒体卡片归属（清掉上一集残留封面与进度），详情接口返回后再推真实标题/UP主
    crate::media_session::reset_for_bvid(&bvid);
    if let Ok(mut h) = PLAYED_HISTORY.lock() {
        if !h.contains(&bvid) {
            if h.len() > 50 {
                h.remove(0);
            }
            h.push(bvid.clone());
        }
    }

    // 清理上一个视频的流缓存 —— 必须在 stop_current() **之后**：
    // 解码器持有文件，不关掉删不掉（Linux 下 unlink 虽然能成功，
    // 但 inode 要等句柄全关才真正释放，空间不会立刻回来）。
    //
    // 这一步是「自动连播不占存储」的关键：切下一个视频的瞬间，
    // 上一个的 MB 级缓存就没了，磁盘占用恒定在当前这一个视频的量级。
    // 同一个 bvid 重进（循环播放 / 重播）时 retain_only 会把它留下，
    // 于是不用重新下载。
    stop_current();
    crate::cache::retain_only(&bvid);

    // 注意：这里**不**解除系统手势排除区。
    // 解除会让左边缘侧滑被系统吃掉并 finish 掉 NativeActivity，
    // 表现就是"左边侧滑直接退出 App"。
    // 详情页的边缘返回由 UI 侧的 EdgeBack 手势处理，不交给系统。

    // 1. UI 立即切入详情页，并初始化为加载状态 (封面垫底)
    let w_clone = window.clone();
    let bvid_initial = bvid.clone();
    let _ = window.upgrade_in_event_loop(move |w| {
        w.set_app_mode(1);
        w.set_awaiting_play(!auto_play);
        w.set_playback_started(false);
        w.set_play_paused(false);
        w.set_play_progress(0.0);
        w.set_play_time_current("00:00".into());
        w.set_play_time_total("00:00".into());
        w.set_comments_loading_more(false);
        w.set_comments_has_more(true);
        w.set_comments_total(0);
        w.set_comments_failed(false);
        w.set_comments_loaded(false);
        w.set_reply_panel_open(false);
        w.set_reply_target("".into());
        let mut detail = w.get_current_detail();
        detail.bvid = bvid_initial.into();
        detail.title = "正在获取视频数据…".into();
        detail.desc = "".into();
        detail.is_ready = false;
        detail.is_vertical = false;
        detail.load_error = "".into();
        detail.cover = Image::default();
        detail.author_face = Image::default();
        detail.author = "".into();
        detail.up_fans = "".into();
        detail.up_videos = "".into();
        w.set_current_detail(detail);
        w.set_related_videos(ModelRc::new(Rc::new(VecModel::default())));
        w.set_video_comments(ModelRc::new(Rc::new(VecModel::default())));
        COMMENT_GEN.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut cs) = CURRENT_RELATED.lock() {
            cs.clear();
        }
    });

    // 2. 准备 SurfaceView 并立即确保其可见且具备有效尺寸（杜绝 Surface 未分配与 isValid=false）
    crate::video_surface::run_on_ui_thread(|| {
        crate::video_surface::setup_on_main_thread();
        crate::video_surface::set_visible(true);
        crate::video_surface::set_adaptive_layout(false);
    });

    // 3. 后台请求与播放编排
    std::thread::spawn(move || {
        crate::mxprobe::log_public(&format!("=== 开启二级详情与播放 session={my_session} {bvid} ==="));


        // 用全局 client —— 它身上带着登录态。
        // 自己 new 一个就是游客身份，playurl 只会给 360P/480P。
        let client = match crate::client() {
            Some(c) => c,
            None => {
                report_fail_for(&w_clone, my_session, "初始化网络失败".into());
                return;
            }
        };

        // 3.1 拉取视频详情
        let detail_res = crate::block_on(client.video_detail(&bvid));
        if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
            return;
        }
        let (aid, cid, _is_vertical, face_url, pic_url, owner_mid) = match detail_res {
            Ok(d) => {
                let aid = d.aid;
                let cid = d.cid;
                let owner_mid = d.owner_mid;
                let is_vert = d.is_vertical;
                let face = d.owner_face.clone();
                let pic = d.pic.clone();

                // 粉丝数 / 投稿数在后台线程异步拉取，绝不阻塞 play_url 起播
                spawn_up_stat(w_clone.clone(), client.clone(), owner_mid, my_session);

                let raw = RawDetail {
                    views: d.views_str(),
                    danmaku: d.danmaku_str(),
                    likes: d.likes_str(),
                    coins: d.coins_str(),
                    favorites: d.favorites_str(),
                    shares: d.shares_str(),
                    pubdate: d.pubdate_str(),
                    bvid: d.bvid,
                    title: d.title,
                    desc: d.desc,
                    author: d.owner_name,
                    is_vertical: is_vert,
                    up_fans: String::new(),
                    up_videos: String::new(),
                };

                let w_detail = w_clone.clone();
                let meta_tuple = (raw.title.clone(), raw.author.clone(), pic.clone());
                if let Ok(mut g) = LAST_META_INFO.lock() {
                    *g = Some(meta_tuple.clone());
                }
                crate::media_session::set_metadata(bvid.clone(), meta_tuple.0.clone(), meta_tuple.1.clone(), meta_tuple.2.clone());
                let _ = w_detail.upgrade_in_event_loop(move |w| {
                    if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
                        return;
                    }
                    let mut cur = w.get_current_detail();
                    cur.bvid = raw.bvid.into();
                    cur.title = raw.title.into();
                    cur.desc = raw.desc.into();
                    cur.author = raw.author.into();
                    cur.views = raw.views.into();
                    cur.danmaku = raw.danmaku.into();
                    cur.likes = raw.likes.into();
                    cur.coins = raw.coins.into();
                    cur.favorites = raw.favorites.into();
                    cur.shares = raw.shares.into();
                    cur.pubdate = raw.pubdate.into();
                    cur.is_vertical = raw.is_vertical;
                    cur.up_fans = raw.up_fans.into();
                    cur.up_videos = raw.up_videos.into();
                    cur.is_liked = false;
                    cur.is_coined = false;
                    cur.is_favorited = false;
                    w.set_current_detail(cur);
                });

                // 按横竖屏自适应调整 SurfaceView 尺寸 (横屏 16:9 / 竖屏 48%)
                crate::video_surface::set_adaptive_layout(is_vert);

                (aid, cid, is_vert, face, pic, owner_mid)
            }
            Err(e) => {
                report_fail_for(&w_clone, my_session, format!("获取视频信息失败: {e}"));
                return;
            }
        };

        // 异步下载封面图并垫底 (彻底杜绝黑屏)
        if !pic_url.is_empty() {
            let w_pic = w_clone.clone();
            let bv_for_cover = bvid.clone();
            std::thread::spawn(move || {
                if let Some((w, h, rgba)) = fetch_rgba_rect(&pic_url) {
                    if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
                        return;
                    }
                    let _ = w_pic.upgrade_in_event_loop(move |w_ui| {
                        if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
                            return;
                        }
                        let mut cur = w_ui.get_current_detail();
                        if cur.bvid.as_str() == bv_for_cover.as_str() {
                            let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h);
                            cur.cover = Image::from_rgba8(buf);
                            w_ui.set_current_detail(cur);
                        }
                    });
                }
            });
        }

        // 异步下载 UP 头像并回填
        if !face_url.is_empty() {
            let w_face = w_clone.clone();
            let bv_for_face = bvid.clone();
            std::thread::spawn(move || {
                if let Some((w, h, rgba)) = fetch_rgba_square(&face_url) {
                    if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
                        return;
                    }
                    let _ = w_face.upgrade_in_event_loop(move |w_ui| {
                        let mut cur = w_ui.get_current_detail();
                        if cur.bvid.as_str() == bv_for_face.as_str() {
                            let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h);
                            cur.author_face = Image::from_rgba8(buf);
                            w_ui.set_current_detail(cur);
                        }
                    });
                }
            });
        }

        // 3.2 异步拉取真实评论列表
        // 记住当前视频身份，登录态变化时要靠它重刷评论
        CURRENT_AID.store(aid, Ordering::SeqCst);
        CURRENT_CID.store(cid, Ordering::SeqCst);
        CURRENT_OWNER.store(owner_mid, Ordering::SeqCst);
        if let Ok(mut g) = CURRENT_BVID.lock() {
            *g = Some(bvid.clone());
        }

        if aid > 0 {
            spawn_comment_load(w_clone.clone(), client.clone(), aid, owner_mid, my_session);
        }

        // 3.3 相关视频推荐放独立后台线程拉取，绝不挡在 play_url 前面拖慢起播
        spawn_related_load(w_clone.clone(), client.clone(), bvid.clone(), my_session);

        if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
            crate::mxprobe::log_public(&format!("[Session] 会话 {my_session} 已失效，退出"));
            return;
        }

        // 3.4 拿播放地址与媒体流（按用户选择的清晰度请求 qn）
        let qn_req = {
            let d = DESIRED_QN.load(Ordering::SeqCst);
            if d > 0 { d } else { 80 }
        };
        let info = match crate::block_on(client.play_url_with_qn(&bvid, cid, qn_req)) {
            Ok(v) => v,
            Err(e) => {
                report_fail_for(&w_clone, my_session, format!("获取播放地址失败: {e}"));
                return;
            }
        };

        if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
            crate::mxprobe::log_public(&format!("[Session] 会话 {my_session} 已失效，退出"));
            return;
        }

        // 挑轨道 + 起播。抽成函数是因为切换清晰度也要走同一条路
        //（但那条路不该重拉详情/评论/相关推荐）。
        start_from_playinfo(
            w_clone.clone(),
            my_session,
            bvid.clone(),
            client.clone(),
            info,
            auto_play,
        );
    });
}

fn spawn_up_stat(w_clone: slint::Weak<AppWindow>, client: bli_protocol::BiliClient, mid: u64, my_session: u64) {
    std::thread::spawn(move || {
        let (follower, video_cnt) = crate::block_on(client.up_stat(mid));
        if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
            return;
        }
        let fans_str = follower.map(|n| format!("{}粉", fmt_count(n))).unwrap_or_default();
        let vid_str = video_cnt.map(|n| format!("{}视频", fmt_count(n))).unwrap_or_default();
        let _ = w_clone.upgrade_in_event_loop(move |w| {
            if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
                return;
            }
            let mut cur = w.get_current_detail();
            if !fans_str.is_empty() { cur.up_fans = fans_str.into(); }
            if !vid_str.is_empty() { cur.up_videos = vid_str.into(); }
            w.set_current_detail(cur);
        });
    });
}

fn spawn_related_load(w_clone: slint::Weak<AppWindow>, client: bli_protocol::BiliClient, bvid: String, my_session: u64) {
    std::thread::spawn(move || {
        let mut rel_res = crate::block_on(client.related_videos(&bvid));
        for retry in 1..=3 {
            if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
                return;
            }
            if rel_res.is_ok() {
                break;
            }
            crate::mxprobe::log_public(&format!("[Player] 相关推荐拉取失败，第 {retry} 次重试..."));
            std::thread::sleep(std::time::Duration::from_millis(800 * retry as u64));
            rel_res = crate::block_on(client.related_videos(&bvid));
        }
        if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
            return;
        }
        match rel_res {
            Ok(related_list) => {
                crate::mxprobe::log_public(&format!(
                    "[Player] 成功获取相关推荐，共 {} 条",
                    related_list.len()
                ));
                let raw_rel: Vec<RawRelated> = related_list
                    .into_iter()
                    .map(|r| RawRelated {
                        bvid: r.bvid,
                        title: r.title,
                        author: r.author,
                        views: r.views,
                        danmaku: r.danmaku,
                        duration: r.duration,
                        cover_url: r.cover_url,
                    })
                    .collect();

                if let Ok(mut g) = CURRENT_RELATED.lock() {
                    *g = raw_rel.clone();
                }

                let cover_items: Vec<(String, String)> = raw_rel
                    .iter()
                    .filter(|r| !r.cover_url.is_empty())
                    .map(|r| (r.bvid.clone(), r.cover_url.clone()))
                    .collect();

                let w_rel = w_clone.clone();
                let _ = w_rel.upgrade_in_event_loop(move |w| {
                    if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
                        return;
                    }
                    let ui_list: Vec<RelatedVideoData> = raw_rel
                        .into_iter()
                        .map(|r| RelatedVideoData {
                            bvid: r.bvid.as_str().into(),
                            title: r.title.as_str().into(),
                            author: r.author.as_str().into(),
                            views: r.views.as_str().into(),
                            danmaku: r.danmaku.as_str().into(),
                            duration: r.duration.as_str().into(),
                            cover: Image::default(),
                            cover_url: r.cover_url.as_str().into(),
                        })
                        .collect();

                    let model = Rc::new(VecModel::from(ui_list));
                    w.set_related_videos(ModelRc::new(model.clone()));
                    RELATED_MODEL.with(|m| *m.borrow_mut() = Some(model));
                });

                if !cover_items.is_empty() {
                    let (tx, rx) = std::sync::mpsc::channel::<crate::cover::DecodedCover>();
                    crate::cover::spawn_cover_loader(cover_items, tx);

                    let w_cov_ui = w_clone.clone();
                    std::thread::spawn(move || {
                        for d in rx {
                            if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
                                return;
                            }
                            let w_ui = w_cov_ui.clone();
                            let bvid = d.bvid.clone();

                            let _ = w_ui.upgrade_in_event_loop(move |_| {
                                RELATED_MODEL.with(|cell| {
                                    let Some(ref m) = *cell.borrow() else {
                                        return;
                                    };
                                    for i in 0..m.row_count() {
                                        let Some(mut row) = m.row_data(i) else {
                                            continue;
                                        };
                                        if row.bvid.as_str() != bvid {
                                            continue;
                                        }
                                        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                                            &d.rgba, d.width, d.height,
                                        );
                                        row.cover = Image::from_rgba8(buf);
                                        m.set_row_data(i, row);
                                        break;
                                    }
                                });
                            });
                        }
                    });
                }
            }
            Err(e) => {
                crate::mxprobe::log_public(&format!("[Player] 获取相关推荐失败: {e}"));
            }
        }
    });
}

/// 从磁盘恢复用户的清晰度选择。启动时调一次。
///
/// 两个值分开存：
///   quality_qn    —— 档位 id（127/80/64/…），0 表示自动
///   quality_index —— 菜单下标，用来还原 UI 上的选中态
///
/// 为什么都要：qid 用来真正挑轨道；下标用来让菜单显示"当前选中哪一项"。
/// 只有 qid 的话，UI 不知道 80 对应菜单里第几行（每个视频档位不同）。
pub fn restore_quality_pref() {
    let qn = crate::settings::get_u64("quality_qn");
    let idx = crate::settings::get_u64("quality_index");
    DESIRED_QN.store(qn, Ordering::SeqCst);
    QUALITY_LIST_INDEX.store(idx, Ordering::SeqCst);
    if qn > 0 || idx > 0 {
        crate::mxprobe::log_public(&format!(
            "[Quality] 恢复偏好: qn={qn} index={idx}"
        ));
    }
}

/// 拿到 playurl 结果后：挑轨道 → 更新清晰度菜单 → 起播（或暂存待播）。
fn start_from_playinfo(
    window: slint::Weak<AppWindow>,
    my_session: u64,
    bvid: String,
    client: bli_protocol::BiliClient,
    info: bli_protocol::playurl::DashPlayInfo,
    auto_play: bool,
) {
    let w_clone = window.clone();

    let desired = DESIRED_QN.load(Ordering::SeqCst);

    let options = info.quality_options();
    if let Ok(mut g) = QUALITY_LIST.lock() {
        *g = options.clone();
    }
    {
        let w_q = w_clone.clone();
        let labels: Vec<String> = std::iter::once("自动".to_string())
            .chain(options.iter().map(|(_, l)| l.clone()))
            .collect();
        let sel = {
            // 防御：用户之前选的菜单下标超过本视频可用档位时，回落到 0（自动）
            let max_idx = options.len() as i32;
            let i = QUALITY_LIST_INDEX.load(Ordering::SeqCst) as i32;
            if i > max_idx { 0 } else { i }
        };
        let _ = w_q.upgrade_in_event_loop(move |w| {
            let model: Vec<slint::SharedString> =
                labels.iter().map(|s| s.as_str().into()).collect();
            w.set_quality_options(slint::ModelRc::new(slint::VecModel::from(model)));
            w.set_quality_index(sel);
        });
    }

    let picked = if desired > 0 {
        info.pick_video_by_id(desired)
            .or_else(|| info.pick_video(Some(1080)))
    } else {
        // 「自动」：优先 1080P（若登录态给了 1080P），否则次高档
        info.pick_video(Some(1080))
    };

    let Some(vtrack) = picked else {
        report_fail_for(&w_clone, my_session, "该视频没有可用的视频流（可能是充电专属或地区限制）".into());
        return;
    };

    ACTUAL_HEIGHT.store(vtrack.height.unwrap_or(0) as u64, Ordering::SeqCst);
    crate::mxprobe::log_public(&format!(
        "[Player] 清晰度: 请求 {desired} -> 实际 {}P (id={})",
        vtrack.height.unwrap_or(0),
        vtrack.id
    ));
    let video_urls = vtrack.candidate_urls();
    if video_urls.is_empty() {
        report_fail_for(&w_clone, my_session, "视频流地址为空".into());
        return;
    }

    let picked_audio = info.pick_audio();
    let audio_urls = picked_audio
        .map(|t| t.candidate_urls())
        .unwrap_or_default();

    if let Some(a) = picked_audio {
        crate::mxprobe::log_public(&format!(
            "[Player] 选中音轨: {} {} {}bps",
            a.id, a.codecs, a.bandwidth
        ));
    } else {
        crate::mxprobe::log_public("[Player] 没有可用音轨，将静音播放");
    }

    crate::mxprobe::log_public(&format!(
        "[Player] 选中分辨率: {}x{} 编码: {}",
        vtrack.width.unwrap_or(0),
        vtrack.height.unwrap_or(0),
        vtrack.codecs
    ));

    let vw = vtrack.width.unwrap_or(0) as i32;
    let vh = vtrack.height.unwrap_or(0) as i32;
    if let Ok(mut g) = VIDEO_SIZE.lock() {
        *g = Some((vw, vh));
    }
    crate::video_surface::set_video_size(vw as u32, vh as u32);

    let dur_us = info.duration.saturating_mul(1_000_000) as i64;
    DURATION_US.store(dur_us, Ordering::SeqCst);
    crate::mxprobe::log_public(&format!("[Player] 总时长: {}s", info.duration));

    // 同步标题/UP主/封面到下拉控制栏 MediaSession（若详情已先返回，直接用真实标题立即推；否则等详情返回时推）
    let ready_meta = LAST_META_INFO.lock().ok().and_then(|g| g.clone());
    if let Some((ref title, ref author, ref pic)) = ready_meta {
        if !title.starts_with("视频 BV") {
            crate::media_session::set_metadata(bvid.clone(), title.clone(), author.clone(), pic.clone());
        }
    }
    crate::media_session::publish_now(0, true);

    let auto_now = auto_play || USER_WANTS_PLAY.load(Ordering::SeqCst);
    if !auto_now {
        crate::mxprobe::log_public("[Player] 自动播放已关闭，等待用户手动起播");
        if let Ok(mut pending) = PENDING_STREAM.lock() {
            *pending = Some(PendingStream {
                session: my_session,
                bvid: bvid.clone(),
                urls: video_urls,
                audio_urls,
                duration_us: dur_us,
            });
        }
        let w_wait = w_clone.clone();
        let _ = w_wait.upgrade_in_event_loop(move |w| {
            w.set_awaiting_play(true);
            w.set_play_paused(false);
        });
        return;
    }

    start_playback(window, my_session, bvid, video_urls, audio_urls, client, dur_us);
}

/// 真正启动播放：边下边播（有界分块下载 + 多备用源轮换 + 随会话取消）。
fn start_playback(
    window: slint::Weak<AppWindow>,
    my_session: u64,
    bvid: String,
    video_urls: Vec<String>,
    audio_urls: Vec<String>,
    client: bli_protocol::BiliClient,
    duration_us: i64,
) {
    let w_clone = window.clone();
    USER_WANTS_PLAY.store(false, Ordering::SeqCst);
    // 音频缓存路径同样按会话隔离，旧会话解码器读旧 inode，互不踩踏
    if let Ok(mut p) = PENDING_STREAM.lock() {
        *p = None;
    }

    // 切到本视频时先彻底清掉旧视频残留的半截音频/旧会话资源
    //（音频缓存只在 probe_content_length 长度精确匹配时才复用）
    let path = session_stream_path(&bvid, 'v', my_session);

    // 视频流：首段阈值 256KB（moov 仅几百字节 + 前几帧已足够解封装与首帧送显，不必死等 1.5MB！）
    let (buffer, rx_ready, vcancel) = spawn_stream_download(
        "视频",
        client.clone(),
        &bvid,
        video_urls,
        path.clone(),
        256 * 1024,
        my_session,
    );

    crate::mxprobe::log_public("[Player] 启动边下边播（AMediaDataSource 流式解码）…");

    let audio_parts = if !audio_urls.is_empty() {
        let apath = session_stream_path(&bvid, 'a', my_session);
        let (abuf, arx, acancel) = spawn_stream_download(
            "音频",
            client.clone(),
            &bvid,
            audio_urls,
            apath,
            32 * 1024,
            my_session,
        );
        Some((abuf, arx, acancel))
    } else {
        None
    };

    // 等首段就绪（8 秒超时，不再让网络慢时干等 12s 才动）
    let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    loop {
        let rem = ready_deadline.saturating_duration_since(std::time::Instant::now());
        if rem.is_zero() {
            crate::mxprobe::log_public("[Player] 首段等待超时，交由解码器流式等待");
            break;
        }
        match rx_ready.recv_timeout(rem.min(std::time::Duration::from_millis(300))) {
            Ok(()) => {
                crate::mxprobe::log_public("[Player] 首段就绪，立即起播（后台继续下载）");
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if buffer.contiguous_prefix() >= 16 * 1024 || buffer.is_finished() {
                    crate::mxprobe::log_public("[Player] 已缓冲 >=16KB，提前起播");
                    break;
                }
                if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
                    vcancel.store(true, Ordering::Relaxed);
                    return;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // 下载线程结束（可能已完成也可能失败）；若文件已有数据照样尝试起播
                break;
            }
        }
    }

    if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
        crate::mxprobe::log_public(&format!("[Session] 会话 {my_session} 已失效，退出"));
        vcancel.store(true, Ordering::Relaxed);
        return;
    }

    // 若下载彻底失败且文件头都没下到：立刻给出明确原因，不再进 Surface/解码器折腾出 -10000
    if buffer.is_failed() && buffer.contiguous_prefix() < 1024 {
        vcancel.store(true, Ordering::Relaxed);
        report_fail_for(
            &w_clone,
            my_session,
            "视频流下载失败：CDN 多次拒绝连接（可能账号无权限或当前网络被限制），请点重试或切换清晰度".into(),
        );
        return;
    }

    // 3.6 后台切集（如下拉控制栏点「下一个」）：Activity 处于后台时 Surface 已销毁，
    // 若死等 Surface 超时就会直接失败并把音频也停掉。
    // 因此后台起播不等待 Surface，直接进入纯音频模式（视频流照常下载进 CURRENT_BUFFER，
    // 回前台时由 resume_video_after_background 复用缓冲与音频时钟起画面）。
    let pure_bg_start = IN_BACKGROUND.load(Ordering::SeqCst);
    let win_opt = if pure_bg_start {
        crate::mxprobe::log_public("[Player] 后台起播：跳过等待 Surface，直接启动音频链路");
        None
    } else {
        match wait_surface() {
            Some(w) => {
                crate::mxprobe::log_public("[Player] Surface 就绪");
                Some(w)
            }
            None => {
                // 极端情况：wait_surface 期间 App 刚切到后台，降级为纯音频起播而非报错失败
                if IN_BACKGROUND.load(Ordering::SeqCst) {
                    crate::mxprobe::log_public("[Player] 等 Surface 期间切入后台，降级为纯音频起播");
                    None
                } else {
                    vcancel.store(true, Ordering::Relaxed);
                    report_fail_for(&w_clone, my_session, "等待渲染表面超时".into());
                    return;
                }
            }
        }
    };

    if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
        crate::mxprobe::log_public(&format!("[Session] 会话 {my_session} 已失效，放弃起播"));
        vcancel.store(true, Ordering::Relaxed);
        return;
    }

    let audio_only = crate::settings::get_bool("audio_only", false);
    if !audio_only {
        crate::video_surface::set_visible(true);
    }

    // ---- 音频：先于视频启动 ----
    let shared_clock = if let Some((abuf, arx, acancel)) = audio_parts {
        if arx.recv_timeout(std::time::Duration::from_secs(4)).is_ok() {
            crate::mxprobe::log_public("[Audio] 首段就绪");
        } else if abuf.is_failed() {
            crate::mxprobe::log_public("[Audio] 音频下载彻底失败，本次将静音播放");
        } else {
            crate::mxprobe::log_public("[Audio] 音频首段暂未就绪（弱网），不取消下载：照常启动解码器阻塞等数据并优先拉取音频");
        }

        // 只有当下载线程彻底报错放弃（is_failed）且一个字节都没下到才放弃音轨；
        // 弱网首段慢绝不 acancel！一旦取消音频下载线程，整场视频就会永久静音再也追不上。
        let audio_ready_ok = !(abuf.is_failed() && abuf.contiguous_prefix() == 0);
        if !audio_ready_ok {
            crate::mxprobe::log_public("[Audio] 音频确实不可用（下载已彻底失败），跳过音频解码器");
            None
        } else {
            let (sr, ch) = crate::audio_decoder::probe_format(abuf.clone(), Some(acancel.clone()));
            crate::mxprobe::log_public(&format!("[Audio] 按真实格式打开输出: {sr}Hz {ch}ch"));

            match crate::audio_out::AudioOutput::open(sr as u32, ch as u32) {
                Ok(ao) => {
                    let ao = std::sync::Arc::new(ao);
                    let clock = ao.clock.clone();

                    if !audio_only {
                        clock.set_paused(true);
                    }

                    let a_err = move |e: String| {
                        crate::mxprobe::log_public(&format!("[Audio] 解码失败: {e}"));
                    };

                    if let Ok(mut gb) = CURRENT_AUDIO_BUFFER.lock() {
                        *gb = Some(abuf.clone());
                    }
                    let adec = crate::audio_decoder::AudioDecoder::start(abuf, ao.clone(), a_err);
                    if let Ok(mut cur) = AUDIO_DECODER.lock() {
                        if let Some(mut old) = cur.take() {
                            old.stop();
                        }
                        *cur = Some(adec);
                    }
                    if let Ok(mut g) = AUDIO_CLOCK.lock() {
                        if let Some(old_clk) = g.as_ref() {
                            old_clk.kill();
                        }
                        *g = Some(clock.clone());
                    }
                    Some(clock)
                }
                Err(e) => {
                    crate::mxprobe::log_public(&format!("[Audio] 打开输出失败: {e}（将静音播放）"));
                    acancel.store(true, Ordering::Relaxed);
                    None
                }
            }
        }
    } else {
        crate::mxprobe::log_public("[Audio] 无音轨，静音播放");
        None
    };

    if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
        vcancel.store(true, Ordering::Relaxed);
        stop_current();
        return;
    }

    let w_ready = w_clone.clone();
    let w_err = w_clone.clone();

    if let Ok(mut g) = CURRENT_BUFFER.lock() {
        if let Some(old) = g.replace(buffer.clone()) {
            old.cancel();
        }
    }

    // 纯后台起播：不创建视频解码器，直接按音频时钟播放声音并开启进度轮询
    if win_opt.is_none() {
        if let Some(ref clk) = shared_clock {
            clk.set_video_master(false);
            clk.set_fg_catchup(false);
            clk.set_paused(false);
        }
        crate::mxprobe::log_public("[Player] 后台纯音频模式：已放开音频时钟，启动进度轮询");
        if let Some(w) = crate::login::global_window() {
            let _ = w.upgrade_in_event_loop(|ui| {
                ui.set_play_paused(false);
                ui.set_awaiting_play(false);
                ui.set_playback_started(true);
            });
        }
        spawn_progress_poller(w_clone.clone(), my_session, duration_us);
        return;
    }
    let win_ref = win_opt.unwrap();

    // 前台正常起播：采用「视频为主、音频追视频」模式（画面按自身节拍平滑播放，音频门控贴画面，绝不因下载慢丢画面帧）
    if let Some(ref clk) = shared_clock {
        clk.set_video_target(LAST_KNOWN_VIDEO_PTS_US.load(Ordering::Relaxed).max(0));
        clk.set_fg_catchup(false);
        clk.set_video_master(!crate::settings::get_bool("audio_only", false));
    }

    crate::mxprobe::log_public(&format!("[Player] 启动解码器: session={my_session}, path={}", path.display()));
    let clock_for_first_frame = shared_clock.clone();
    let dec = crate::video_decoder::VideoDecoder::start(
        buffer,
        shared_clock.clone(),
        win_ref,
        move || {
            crate::mxprobe::log_public("[Player] 首帧成功送显，通知 UI 淡出封面，音频同步开跑");
            if let Some(ref clk) = clock_for_first_frame {
                clk.set_paused(false);
            }
            let _ = w_ready.upgrade_in_event_loop(|w| {
                let mut d = w.get_current_detail();
                d.is_ready = true;
                d.load_error = "".into();
                w.set_current_detail(d);
                w.set_playback_started(true);
                w.set_play_paused(false);
            });
        },
        move |e| {
            crate::mxprobe::log_public(&format!("[Player] 解码失败通知: {e}"));
            report_fail_for(&w_err, my_session, format!("视频解码失败: {e}"));
        },
    );

    // 音频超时兜底：仅非前台音频追视频模式下才在 1.5s 后硬放开音频；前台音频追视频模式下由门控自动随首帧走
    if let Some(ref clk) = shared_clock {
        let clk_timeout = clk.clone();
        let audio_to_sess = my_session;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            if PLAY_SESSION.load(Ordering::SeqCst) == audio_to_sess && !clk_timeout.is_video_master() {
                clk_timeout.set_paused(false);
            }
        });
    }

    dec.controls.duration_us.store(duration_us, Ordering::Relaxed);
    if let Ok(mut cur) = CURRENT.lock() {
        if let Some(mut old) = cur.take() {
            old.stop();
        }
        *cur = Some(dec);
    }

    spawn_progress_poller(w_clone.clone(), my_session, duration_us);
}

/// 评论分页状态。
struct CommentPage {
    pn: u32,
    next_offset: String,
    has_more: bool,
    total: u64,
    sort: u32,
    in_flight: bool,
    gen: u64,
}

impl Default for CommentPage {
    fn default() -> Self {
        Self {
            pn: 0,
            next_offset: String::new(),
            has_more: true,
            total: 0,
            sort: 1,
            in_flight: false,
            gen: 0,
        }
    }
}

static COMMENT_STATE: Mutex<CommentPage> = Mutex::new(CommentPage {
    pn: 0,
    next_offset: String::new(),
    has_more: true,
    total: 0,
    sort: 1,
    in_flight: false,
    gen: 0,
});
static COMMENT_GEN: AtomicU64 = AtomicU64::new(1);

/// 拉评论第一页并上屏。登录 / 退出 / 发评论 / 切换排序后调它重刷。
pub fn spawn_comment_load(
    window: slint::Weak<AppWindow>,
    client: bli_protocol::BiliClient,
    aid: u64,
    owner_mid: u64,
    session: u64,
) {
    let (sort, gen) = {
        let mut g = COMMENT_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let keep_sort = g.sort;
        let gen = COMMENT_GEN.fetch_add(1, Ordering::SeqCst) + 1;
        *g = CommentPage {
            sort: keep_sort,
            in_flight: true,
            gen,
            ..CommentPage::default()
        };
        (g.sort, g.gen)
    };

    // 重拉第一页时把 UI 的 loading 标志与错误态清干净
    let w_ui = window.clone();
    let _ = w_ui.upgrade_in_event_loop(|w| {
        w.set_comments_loading_more(true);
        w.set_comments_has_more(true);
        w.set_comments_failed(false);
        w.set_comments_loaded(false);
    });

    spawn_comment_page(window, client, aid, owner_mid, session, gen, sort, 1, String::new(), true);
}

/// 加载下一页（下拉到底部时调）。
pub fn load_more_comments(client: bli_protocol::BiliClient) {
    let aid = CURRENT_AID.load(Ordering::SeqCst);
    if aid == 0 {
        return;
    }
    let owner = CURRENT_OWNER.load(Ordering::SeqCst);
    let session = PLAY_SESSION.load(Ordering::SeqCst);
    let Some(window) = crate::login::global_window() else {
        return;
    };

    let (pn, next_offset, sort, gen) = {
        let mut g = COMMENT_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if g.in_flight || !g.has_more || g.pn == 0 {
            return;
        }
        g.in_flight = true;
        (g.pn + 1, g.next_offset.clone(), g.sort, g.gen)
    };

    let w_ui = window.clone();
    let _ = w_ui.upgrade_in_event_loop(|w| {
        w.set_comments_loading_more(true);
    });

    spawn_comment_page(window, client, aid, owner, session, gen, sort, pn, next_offset, false);
}

/// 真正干活的分页加载（所有游标与代数在发起时同步捕获，绝不进子线程后再读共享状态）。
fn spawn_comment_page(
    window: slint::Weak<AppWindow>,
    client: bli_protocol::BiliClient,
    aid: u64,
    owner_mid: u64,
    session: u64,
    gen: u64,
    sort: u32,
    pn: u32,
    next_offset: String,
    fresh: bool,
) {
    std::thread::spawn(move || {

        let auth = crate::login::current();
        let is_login = auth.as_ref().map(|a| a.is_logged_in()).unwrap_or(false);
        // 失败自动重试：网络抖动 / 连接被复用时偶发 error sending request，
        // 不重试的话评论区会永远停在「评论加载中…」（用户实测反馈）。
        let mut res = crate::block_on(bli_protocol::auth::comments_page(
            &client,
            auth.as_ref(),
            aid,
            sort,
            pn,
            &next_offset,
        ));
        for retry in 1..=3u64 {
            if res.is_ok() {
                break;
            }
            if PLAY_SESSION.load(Ordering::SeqCst) != session
                || COMMENT_GEN.load(Ordering::SeqCst) != gen
            {
                return;
            }
            crate::mxprobe::log_public(&format!(
                "[Comment] 第 {pn} 页拉取失败，第 {retry} 次重试..."
            ));
            std::thread::sleep(std::time::Duration::from_millis(500 * retry));
            res = crate::block_on(bli_protocol::auth::comments_page(
                &client,
                auth.as_ref(),
                aid,
                sort,
                pn,
                &next_offset,
            ));
        }

        let json = match res {
            Ok(j) => j,
            Err(e) => {
                crate::mxprobe::log_public(&format!("[Comment] 第 {pn} 页拉取失败: {e}"));
                mark_comment_load_failed(&window, session, gen, false);
                return;
            }
        };

        let code = json.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
        if code != 0 {
            let msg = json.get("message").and_then(|m| m.as_str()).unwrap_or("未知错误");
            crate::mxprobe::log_public(&format!("[Comment] 第 {pn} 页返回 code={code}: {msg}"));
            mark_comment_load_failed(&window, session, gen, false);
            return;
        }

        let items = bli_protocol::auth::parse_replies(&json, owner_mid);
        let (has_more, next_off) = bli_protocol::auth::parse_page_state(&json, pn);
        let total = json["data"]["page"]["count"].as_u64().unwrap_or(0);

        // 在锁内原子校验代数与会话，并更新游标、释放 in_flight
        let (accept, cur_has_more, cur_total) = {
            let mut g = COMMENT_STATE.lock().unwrap_or_else(|e| e.into_inner());
            if g.gen != gen || PLAY_SESSION.load(Ordering::SeqCst) != session {
                (false, g.has_more, g.total)
            } else {
                g.pn = pn;
                g.next_offset = next_off;
                g.has_more = has_more;
                g.in_flight = false;
                if total > 0 {
                    g.total = total;
                }
                (true, g.has_more, g.total)
            }
        };

        if !accept {
            // 代数/会话已变（用户切了视频或重新拉第一页）：若当前仍是这一代
            // 且 in_flight 还是自己置的，必须释放，否则翻页会被永久挡住。
            let mut g = COMMENT_STATE.lock().unwrap_or_else(|e| e.into_inner());
            if g.gen == gen && g.in_flight {
                g.in_flight = false;
            }
            return;
        }

        crate::mxprobe::log_public(&format!(
            "[Comment] 已登录={is_login} 第 {pn} 页 {} 条，累计更多={has_more} 总 {total}",
            items.len()
        ));

        // 携带 rpid 字符串与头像 URL，回填头像时按 rpid 精确匹配，不再按行号盲写！
        let raw: Vec<RawComment> = items
            .into_iter()
            .map(|c| RawComment {
                rpid: c.rpid,
                sub_authors: c.sub_replies.iter().map(|s| s.user_name.clone()).collect(),
                sub_contents: c.sub_replies.iter().map(|s| s.content.clone()).collect(),
                user_name: c.user_name,
                user_face: c.user_face,
                content: c.content,
                likes: c.likes,
                pubtime: c.pubtime,
                level: c.level,
                is_vip: c.is_vip,
                is_up: c.is_up,
                location: c.location,
                reply_count: c.reply_count,
            })
            .collect();

        let faces: Vec<(String, String)> = raw
            .iter()
            .filter(|c| !c.user_face.is_empty())
            .map(|c| (c.rpid.to_string(), c.user_face.clone()))
            .collect();

        let _ = window.upgrade_in_event_loop(move |w| {
            if PLAY_SESSION.load(Ordering::SeqCst) != session || COMMENT_GEN.load(Ordering::SeqCst) != gen {
                return;
            }
            if fresh {
                let rows: Vec<CommentItemData> = raw.into_iter().map(raw_to_ui).collect();
                let model = VecModel::from(rows);
                w.set_video_comments(ModelRc::new(Rc::new(model)));
            } else {
                let model = w.get_video_comments();
                let mut merged: Vec<CommentItemData> =
                    Vec::with_capacity(model.row_count() + raw.len());
                for i in 0..model.row_count() {
                    if let Some(row) = model.row_data(i) {
                        merged.push(row);
                    }
                }
                merged.extend(raw.into_iter().map(raw_to_ui));
                let new_model = VecModel::from(merged);
                w.set_video_comments(ModelRc::new(Rc::new(new_model)));
            }

            w.set_comments_loading_more(false);
            w.set_comments_has_more(cur_has_more);
            w.set_comments_failed(false);
            w.set_comments_loaded(true);
            if cur_total > 0 {
                w.set_comments_total(cur_total as i32);
            }
        });

        if !faces.is_empty() {
            spawn_comment_faces_by_rpid(window.clone(), faces, session, gen);
        }
    });
}

/// 网络或业务码失败时复位加载状态（通过 upgrade_in_event_loop 切到 UI 线程，绝不跨线程 Weak::upgrade）。
fn mark_comment_load_failed(window: &slint::Weak<AppWindow>, session: u64, gen: u64, _fresh: bool) {
    // 只有在当前代数仍然有效时才释放 in_flight（若是旧代数请求失败，新请求正在跑，不能抢它的 in_flight）
    {
        let mut g = COMMENT_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if g.gen == gen {
            g.in_flight = false;
        }
    }
    let w = window.clone();
    let _ = w.upgrade_in_event_loop(move |ui| {
        if PLAY_SESSION.load(Ordering::SeqCst) == session && COMMENT_GEN.load(Ordering::SeqCst) == gen {
            ui.set_comments_loading_more(false);
            // 列表为空时 UI 会显示「评论加载失败 + 点击重试」，
            // 绝不再永远停在「评论加载中…」
            if ui.get_video_comments().row_count() == 0 {
                ui.set_comments_failed(true);
            }
        }
    });
}

/// 切换评论排序并重新拉第一页。sort: 0 = 按时间（最新在前），1 = 按热度。
pub fn set_comment_sort(client: bli_protocol::BiliClient, sort: i32) {
    let sort = if sort == 0 { 0u32 } else { 1u32 };
    {
        let mut g = COMMENT_STATE.lock().unwrap_or_else(|e| e.into_inner());
        g.sort = sort;
    }
    crate::mxprobe::log_public(&format!(
        "[Comment] 切换排序 -> {}",
        if sort == 0 { "最新" } else { "最热" }
    ));

    let aid = CURRENT_AID.load(Ordering::SeqCst);
    if aid == 0 {
        return;
    }
    let owner = CURRENT_OWNER.load(Ordering::SeqCst);
    let session = PLAY_SESSION.load(Ordering::SeqCst);
    let Some(window) = crate::login::global_window() else {
        return;
    };
    spawn_comment_load(window, client, aid, owner, session);
}

/// 登录态变化后重新拉当前视频的评论。
pub fn reload_comments(client: bli_protocol::BiliClient, _bvid: String) {
    let aid = CURRENT_AID.load(Ordering::SeqCst);
    let owner = CURRENT_OWNER.load(Ordering::SeqCst);
    let session = PLAY_SESSION.load(Ordering::SeqCst);
    if aid == 0 {
        return;
    }
    let Some(window) = crate::login::global_window() else {
        return;
    };
    spawn_comment_load(window, client, aid, owner, session);
}

/// 当前正在播放/浏览的 bvid（登录后重刷评论用）。
pub fn current_bvid() -> String {
    CURRENT_BVID
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default()
}

/// 当前视频 aid。
pub fn current_aid() -> u64 {
    CURRENT_AID.load(Ordering::SeqCst)
}

/// RawComment → UI 模型行。
///
/// 必须是**顶层函数**，不能写成闭包。
/// 原因：闭包内定义的闭包会被判成"捕获了外层闭包的环境"，
/// 而外层是 upgrade_in_event_loop 的参数、要求 Send；
/// Slint 的 Image/ModelRc 内部有 *mut () 的 PhantomData，不是 Send，
/// 于是整个外层闭包被判成不可 Send，编译期直接报错。
fn raw_to_ui(c: RawComment) -> CommentItemData {
    let sub_authors: Vec<slint::SharedString> =
        c.sub_authors.iter().map(|s| s.as_str().into()).collect();
    let sub_replies: Vec<slint::SharedString> =
        c.sub_contents.iter().map(|s| s.as_str().into()).collect();
    CommentItemData {
        rpid: c.rpid.to_string().into(),
        user_name: c.user_name.into(),
        user_face: Image::default(),
        content: c.content.into(),
        likes: c.likes.into(),
        pubtime: c.pubtime.into(),
        level: c.level as i32,
        is_vip: c.is_vip,
        is_up: c.is_up,
        location: c.location.into(),
        reply_count: c.reply_count as i32,
        sub_replies: ModelRc::new(VecModel::from(sub_replies)),
        sub_authors: ModelRc::new(VecModel::from(sub_authors)),
    }
}

/// 评论头像批量下载并按 rpid 精确回填（绝不按行号错位覆盖其它页头像）。
fn spawn_comment_faces_by_rpid(
    window: slint::Weak<AppWindow>,
    faces: Vec<(String, String)>,
    session: u64,
    gen: u64,
) {
    std::thread::spawn(move || {
        for (rpid_str, url) in faces {
            if PLAY_SESSION.load(Ordering::SeqCst) != session
                || COMMENT_GEN.load(Ordering::SeqCst) != gen
            {
                return;
            }
            let Some((w, h, rgba)) = fetch_rgba_square(&url) else {
                continue;
            };
            if PLAY_SESSION.load(Ordering::SeqCst) != session
                || COMMENT_GEN.load(Ordering::SeqCst) != gen
            {
                return;
            }

            let _ = window.upgrade_in_event_loop(move |ui| {
                if PLAY_SESSION.load(Ordering::SeqCst) != session
                    || COMMENT_GEN.load(Ordering::SeqCst) != gen
                {
                    return;
                }
                let model = ui.get_video_comments();
                for i in 0..model.row_count() {
                    let Some(mut row) = model.row_data(i) else {
                        continue;
                    };
                    if row.rpid.as_str() == rpid_str.as_str() {
                        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, w, h);
                        row.user_face = Image::from_rgba8(buf);
                        model.set_row_data(i, row);
                        break;
                    }
                }
            });
        }
    });
}

fn cleanup_stale_session_files(bvid: &str, kind: char, keep: &std::path::Path) {
    let prefix = format!("{kind}_{bvid}_");
    if let Ok(entries) = std::fs::read_dir(crate::cache::video_dir()) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with(&prefix) && name.ends_with(".m4s") && e.path() != keep {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// 会话级流文件路径：v_<bvid>_<session>.m4s。
/// 每个会话独立 inode，旧解码器异步 join 期间即使还在读旧文件也绝不会读到新会话正在写入的数据。
fn session_stream_path(bvid: &str, kind: char, session: u64) -> std::path::PathBuf {
    crate::cache::video_dir().join(format!("{kind}_{bvid}_{session}.m4s"))
}

/// 查找同 bvid 同类型已有的完整缓存并硬链接到本次会话路径（省流量且不动旧 inode）。
/// 若存在旧会话残留的不同内容文件则顺手清掉。
fn link_cached_if_any(bvid: &str, kind: char, _session: u64, total: Option<u64>, dest: &std::path::Path) {
    let prefix = format!("{kind}_{bvid}_");
    if let Ok(entries) = std::fs::read_dir(crate::cache::video_dir()) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with(&prefix) || !name.ends_with(".m4s") {
                continue;
            }
            if e.path() == dest {
                continue;
            }
            if let Some(total) = total {
                let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                if len == total && total > 0 {
                    // 硬链接同一 inode（旧解码器若在播也只是只读，而本文件已下完只读，绝对安全）
                    if std::fs::hard_link(e.path(), dest).is_ok() {
                        crate::mxprobe::log_public(&format!(
                            "[Cache] 复用已有完整流缓存（硬链接零拷贝）: {name}"
                        ));
                        break;
                    }
                }
            }
        }
    }
}

/// 启动一个流式下载任务（2MB 有界分块顺序写盘 + 多 URL/镜像自动轮换 + 随时取消）。
///
/// 返回 `(可读缓冲, 首段就绪接收端, 取消标志)`。
/// - 命中完整本地缓存（文件大小 == Content-Length）直接复用，绝不删除重下；
/// - 分块请求只接受 HTTP 206（严格拒绝 Akamai 越界时返回的 200 全量内容污染文件）；
/// - 任何分块失败后自动切换主/备用/镜像 URL 并从未写完的字节偏移继续，绝不清零已下载进度；
/// - 会话切换或退出详情页时 `cancel` 置位，下载线程立即中断并退出。
fn spawn_stream_download(
    label: &'static str,
    client: bli_protocol::BiliClient,
    bvid: &str,
    urls: Vec<String>,
    path: std::path::PathBuf,
    first_chunk_threshold: u64,
    session: u64,
) -> (
    std::sync::Arc<crate::stream_source::SharedBuffer>,
    std::sync::mpsc::Receiver<()>,
    std::sync::Arc<AtomicBool>,
) {
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    if let Ok(mut g) = DOWNLOAD_CANCELS.lock() {
        g.push(cancel.clone());
        // 防止 Vec 无限增长：清理已置位的旧标志
        g.retain(|c| !c.load(Ordering::Relaxed) || std::sync::Arc::strong_count(c) > 1);
    }

    // 先把已知本地文件大小查出来（探测长度期间就能先知道）
    let initial_cached_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let buffer = crate::stream_source::SharedBuffer::new(path.clone(), None);
    let (tx_ready, rx_ready) = std::sync::mpsc::sync_channel::<()>(1);

    let buffer_dl = buffer.clone();
    let cancel_dl = cancel.clone();
    let path_dl = path.clone();
    let urls_dl = urls;
    let bvid_for_link = bvid.to_string();
    let kind_char: char = if label == "视频" { 'v' } else { 'a' };

    std::thread::spawn(move || {
        use std::sync::atomic::Ordering as AtomOrd;

        // ---- 1. 探测总长度（多 URL 重试）----
        let mut total_len = crate::block_on(client.probe_content_length_multi(&urls_dl, Some(&cancel_dl)));
        if total_len.is_none() && !cancel_dl.load(AtomOrd::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(300));
            total_len = crate::block_on(client.probe_content_length_multi(&urls_dl, Some(&cancel_dl)));
        }
        match total_len {
            Some(n) => crate::mxprobe::log_public(&format!(
                "[{label}] 总长度 {:.1} MB",
                n as f64 / 1_048_576.0
            )),
            None => crate::mxprobe::log_public(&format!("[{label}] 未能探测总长度（可能网络受限）")),
        }

        // ---- 2. 立即把探测到的总长度写给 SharedBuffer（否则 getSize 回调会傻等 5 秒！） ----
        if let Some(total) = total_len {
            buffer_dl.set_total(total);
        }

        // ---- 2b. 完整缓存命中直接复用 ----
        link_cached_if_any(&bvid_for_link, kind_char, session, total_len, &path_dl);
        let initial_cached_len = std::fs::metadata(&path_dl).map(|m| m.len()).unwrap_or(initial_cached_len);
        if let Some(total) = total_len {
            if initial_cached_len == total && total > 0 {
                crate::mxprobe::log_public(&format!(
                    "[{label}] 命中完整缓存 {:.1} MB，跳过下载",
                    total as f64 / 1_048_576.0
                ));
                buffer_dl.set_total(total);
                buffer_dl.finish(total);
                let _ = tx_ready.send(());
                return;
            }
        }

        // 长度不匹配（或已硬链接复用了别的文件但这里不复用）→ 确保从零干净起写
        let cur_len = std::fs::metadata(&path_dl).map(|m| m.len()).unwrap_or(0);
        if cur_len != 0 && total_len.map(|t| cur_len != t).unwrap_or(true) {
            let _ = std::fs::remove_file(&path_dl);
        }
        // 顺手清理同 bvid 其它会话留下的完整/半截文件（此时硬链接已建立，inode 引用计数 >1 不丢数据）
        cleanup_stale_session_files(&bvid_for_link, kind_char, &path_dl);

        const CHUNK_SIZE: u64 = 512 * 1024; // 512 KB 分块：弱网/seek 优先块响应快 4 倍，顺序预读配合让位不留空洞
        let mut next_seq_pos: u64 = 0; // 顺序预读游标：只按真实写入字节推进，绝不跳过重下
        let tx_opt = std::sync::Arc::new(std::sync::Mutex::new(Some(tx_ready)));
        let mut consecutive_failures: u32 = 0;
        let total_ready_sent = std::sync::Arc::new(AtomicBool::new(false));

        // 辅助闭包：文件头连续前缀达到阈值即刻发首段就绪信号（在下载流式回调里也会调用，秒级响应）
        let signal_ready_if_reached = |buf: &crate::stream_source::SharedBuffer| {
            let prefix = buf.contiguous_prefix();
            if prefix >= first_chunk_threshold
                || prefix >= 32 * 1024
                || total_len.map(|t| prefix >= t).unwrap_or(false)
            {
                if !total_ready_sent.swap(true, AtomOrd::Relaxed) {
                    if let Ok(mut g) = tx_opt.lock() {
                        if let Some(tx) = g.take() {
                            let _ = tx.send(());
                        }
                    }
                }
            }
        };

        loop {
            if cancel_dl.load(AtomOrd::Relaxed)
                || PLAY_SESSION.load(AtomOrd::Relaxed) != session
            {
                crate::mxprobe::log_public(&format!("[{label}] 会话已切换/取消，停止下载"));
                buffer_dl.cancel();
                return;
            }

            let total_opt = total_len;

            // 检查是否所有区间已覆盖到末尾（全片下完）
            if let Some(total) = total_opt {
                if buffer_dl.readable_end_at(total.saturating_sub(1)).is_some() {
                    buffer_dl.finish(total);
                    if let Ok(mut g) = tx_opt.lock() {
                        if let Some(tx) = g.take() {
                            let _ = tx.send(());
                        }
                    }
                    crate::mxprobe::log_public(&format!(
                        "[{label}] 全片下载完成 {:.1} MB",
                        total as f64 / 1_048_576.0
                    ));
                    return;
                }
            }

            // ==========================================================
            // 下载位置决策：
            //   1. 优先缺口：解码器 readAt 正在等待的 priority_offset 若未覆盖，严格从 prio 字节起拉
            //      （旧实现向下对齐 1MB 再拉 8MB，每次都在重下已缓存的头部，新缺口迟迟不到）；
            //   2. 顺序预读：游标若落后当前播放点超过 32MB（发生跳变/seek），对齐到播放点附近，
            //      然后顺延已覆盖区间找到第一个空洞起点，精准补洞不留空洞。
            // ==========================================================
            let prio = buffer_dl.priority();
            let need_prio_now = prio > 0
                && buffer_dl
                    .readable_end_at(prio)
                    .map(|en| en < prio.saturating_add(32 * 1024))
                    .unwrap_or(true);

            // 辅助：从 from 往后顺延所有已覆盖区间，返回第一个空洞起点
            let next_hole_from = |mut cur: u64| -> u64 {
                while let Some(en) = buffer_dl.readable_end_at(cur) {
                    cur = en;
                    if total_opt.map(|t| cur >= t).unwrap_or(false) {
                        break;
                    }
                }
                cur
            };

            let range_start: u64 = if need_prio_now {
                let mut st = prio;
                if let Some(en) = buffer_dl.readable_end_at(st) {
                    st = en;
                }
                st
            } else {
                if prio > next_seq_pos.saturating_add(32 * 1024 * 1024) {
                    next_seq_pos = prio;
                }
                let mut hole = next_hole_from(next_seq_pos);
                if total_opt.map(|t| hole >= t).unwrap_or(false) {
                    // 已到文件末尾仍未全覆盖（尾部小洞）：回头从 0 找未覆盖洞
                    hole = next_hole_from(0);
                }
                hole
            };

            let mut range_end = total_opt
                .map(|t| (range_start + CHUNK_SIZE).min(t))
                .unwrap_or(range_start + CHUNK_SIZE);
            // 若目标区间内前方已有已下载段，截断到该已下载段起点之前，避免重复下载已缓存字节
            if let Some(next_covered) = buffer_dl.next_covered_start(range_start + 1) {
                if next_covered < range_end {
                    range_end = next_covered;
                }
            }

            if range_end <= range_start {
                // 没有可下的区间（都已覆盖），稍等再查
                std::thread::sleep(std::time::Duration::from_millis(80));
                continue;
            }

            let buffer_prog = buffer_dl.clone();
            let tx_cb = tx_opt.clone();
            let sent_cb = total_ready_sent.clone();
            let yielded_flag = std::sync::Arc::new(AtomicBool::new(false));
            let yielded_cb = yielded_flag.clone();
            let block_started_at = std::time::Instant::now();
            let res = crate::block_on(client.download_stream_chunk(
                &urls_dl,
                &path_dl,
                range_start,
                range_end,
                &cancel_dl,
                &|st: u64, cur_end: u64| {
                    buffer_prog.mark_range_written(st, cur_end);
                    // 首段连续前缀一达标立即放行起播，绝不傻等整个分块下完
                    let prefix = buffer_prog.contiguous_prefix();
                    if !sent_cb.load(AtomOrd::Relaxed)
                        && (prefix >= first_chunk_threshold
                            || prefix >= 32 * 1024
                            || total_len.map(|t| prefix >= t).unwrap_or(false))
                    {
                        if !sent_cb.swap(true, AtomOrd::Relaxed) {
                            if let Ok(mut g) = tx_cb.lock() {
                                if let Some(tx) = g.take() {
                                    let _ = tx.send(());
                                }
                            }
                        }
                    }
                    if cancel_dl.load(AtomOrd::Relaxed)
                        || PLAY_SESSION.load(AtomOrd::Relaxed) != session
                    {
                        return false;
                    }
                    // 安全让位（不留空洞、不重下）：
                    // 本块已写入部分作为完整区间 [range_start, cur_end) 落账，外层会把游标推进到 cur_end。
                    // 只有解码器急需的新位置 cur_prio 落在本块 [range_start, range_end) 之外（如刚 seek 跳到别处），
                    // 且本块已至少连续跑了 150ms 或写了 128KB（防止 0 字节疯狂重连），才提前收尾本块去响应新位置。
                    // 若 cur_prio 就在本块内，本块下下去马上就能喂饱解码器，绝不让位切碎块。
                    let cur_prio = buffer_prog.priority();
                    let elapsed_ms = block_started_at.elapsed().as_millis();
                    let enough_progress = (cur_end - range_start) >= 32 * 1024 || elapsed_ms >= 60;
                    if enough_progress
                        && cur_prio > 0
                        && (cur_prio < range_start || cur_prio >= range_end)
                        && buffer_prog
                            .readable_end_at(cur_prio)
                            .map(|en| en < cur_prio.saturating_add(32 * 1024))
                            .unwrap_or(true)
                    {
                        yielded_cb.store(true, AtomOrd::Relaxed);
                        return false;
                    }
                    true
                },
            ));
            let was_yielded = yielded_flag.load(AtomOrd::Relaxed);
            // 游标始终对齐真实落盘末端（不管完整下完还是安全让位，都不会跳字节、不会重复下）
            let written_end = if res.as_ref().map(|w| *w > 0).unwrap_or(false) {
                range_start + res.as_ref().copied().unwrap_or(0)
            } else {
                range_end.min(range_start)
            };
            next_seq_pos = written_end;

            match res {
                Ok(w) => {
                    consecutive_failures = 0;
                    if w > 0 {
                        buffer_dl.mark_range_written(range_start, range_start + w);
                    }
                    signal_ready_if_reached(&buffer_dl);

                    if total_len.is_none() && !was_yielded && w < (range_end - range_start) {
                        let final_size = std::fs::metadata(&path_dl).map(|m| m.len()).unwrap_or(range_start + w);
                        buffer_dl.finish(final_size);
                        if let Ok(mut g) = tx_opt.lock() {
                            if let Some(tx) = g.take() {
                                let _ = tx.send(());
                            }
                        }
                        crate::mxprobe::log_public(&format!(
                            "[{label}] 未知长度流下载结束 {:.1} MB",
                            final_size as f64 / 1_048_576.0
                        ));
                        return;
                    }

                    if w == 0 {
                        consecutive_failures += 1;
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                }
                Err(e) => {
                    if cancel_dl.load(AtomOrd::Relaxed)
                        || PLAY_SESSION.load(AtomOrd::Relaxed) != session
                    {
                        buffer_dl.cancel();
                        return;
                    }
                    consecutive_failures += 1;
                    crate::mxprobe::log_public(&format!(
                        "[{label}] 分块 [{range_start}..{range_end}) 下载受阻({e})，第 {consecutive_failures} 次换源重试"
                    ));

                    if consecutive_failures >= 30 {
                        crate::mxprobe::log_public(&format!("[{label}] 连续失败 30 次，放弃下载"));
                        buffer_dl.fail();
                        if let Ok(mut g) = tx_opt.lock() {
                            drop(g.take());
                        }
                        return;
                    }
                    let backoff_ms = (200 * consecutive_failures.min(10) as u64).min(1500);
                    std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                }
            }
        }
    });

    (buffer, rx_ready, cancel)
}

/// 播完了：按用户设置在「暂停 / 单个循环 / 自动连播」之间选择。
///
/// 优先级（后者的前提是前者不成立）：
///   1. 单个循环  → 重播同一个视频
///   2. 播完暂停  → 停在最后一帧，什么都不做
///   3. 自动连播  → 播相关推荐的第一条
///   4. 都没有    → 同样停在末尾
///
/// 为什么「单个循环」优先于「自动连播」：
///   用户开了循环就是想反复看这一个，这时还跳下一个明显违背意图。
///   UI 侧已经让 loop_single / loop_list 互斥，这里只处理优先级。
fn freeze_decoders_at_end() {
    if let Ok(cur) = CURRENT.lock() {
        if let Some(d) = cur.as_ref() {
            d.controls.set_paused(true);
        }
    }
    if let Some(clk) = AUDIO_CLOCK.lock().ok().and_then(|g| g.clone()) {
        clk.set_paused(true);
    }
}

fn fetch_fallback_next_bvid(session: u64, cur_bvid: Option<&str>) -> Option<String> {
    for attempt in 0..2 {
        if PLAY_SESSION.load(Ordering::SeqCst) != session {
            return None;
        }
        if let Some(client) = crate::client() {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(1);
            if let Ok(page) = crate::block_on(client.recommend_feed_app(now_ms, true)) {
                let history = PLAYED_HISTORY.lock().ok().map(|g| g.clone()).unwrap_or_default();
                for v in page.items {
                    if v.bvid != cur_bvid.unwrap_or("") && !history.contains(&v.bvid) {
                        return Some(v.bvid);
                    }
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(600));
    }
    None
}

fn on_playback_ended(window: slint::Weak<AppWindow>, end_session: u64) {
    // 进入任何处理前确认会话未变（防止旧视频结束事件切走新视频）
    if PLAY_SESSION.load(Ordering::SeqCst) != end_session {
        return;
    }

    let loop_single = crate::settings::get_bool("loop_single", false);
    let loop_list = crate::settings::get_bool("loop_list", false);
    let pause_at_end = crate::settings::get_bool("pause_at_end", false);
    let auto_next = crate::settings::get_bool("auto_next", true);

    crate::mxprobe::log_public(&format!(
        "[End] 播放结束 loop_single={loop_single} loop_list={loop_list} pause={pause_at_end} auto_next={auto_next}"
    ));

    let cur_bvid = CURRENT_BVID.lock().ok().and_then(|g| g.clone());
    if loop_single {
        match cur_bvid {
            Some(bvid) => {
                if PLAY_SESSION.load(Ordering::SeqCst) != end_session {
                    return;
                }
                crate::mxprobe::log_public("[End] 单个循环：重播当前视频");
                play(window, bvid, true);
            }
            None => {
                freeze_decoders_at_end();
                let _ = window.upgrade_in_event_loop(|w| w.set_play_paused(true));
            }
        }
    } else if pause_at_end {
        crate::mxprobe::log_public("[End] 播完暂停");
        freeze_decoders_at_end();
        let _ = window.upgrade_in_event_loop(|w| {
            w.set_play_paused(true);
        });
    } else if auto_next || loop_list {
        let kind = if loop_list { "列表循环" } else { "自动连播" };

        let candidate_bvid = {
            let mut list = CURRENT_RELATED.lock().ok().map(|g| g.clone()).unwrap_or_default();
            if list.is_empty() {
                for _ in 0..5 {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    if PLAY_SESSION.load(Ordering::SeqCst) != end_session {
                        return;
                    }
                    list = CURRENT_RELATED.lock().ok().map(|g| g.clone()).unwrap_or_default();
                    if !list.is_empty() {
                        break;
                    }
                }
            }
            let history = PLAYED_HISTORY.lock().ok().map(|g| g.clone()).unwrap_or_default();

            let unplayed = list.iter().find(|r| {
                Some(&r.bvid) != cur_bvid.as_ref() && !r.bvid.is_empty() && !history.contains(&r.bvid)
            });

            if let Some(r) = unplayed {
                Some(r.bvid.clone())
            } else {
                list.iter()
                    .find(|r| Some(&r.bvid) != cur_bvid.as_ref() && !r.bvid.is_empty())
                    .map(|r| r.bvid.clone())
            }
        };

        match candidate_bvid {
            Some(next_bvid) => {
                if PLAY_SESSION.load(Ordering::SeqCst) != end_session {
                    return;
                }
                crate::mxprobe::log_public(&format!("[End] {kind} -> {next_bvid}"));
                // 相关推荐页面上也要同步当前高亮，play() 会切详情与播放
                play(window, next_bvid, true);
            }
            None => {
                // 相关推荐为空（例如请求时网络抖动）：兜底拉一次首页推荐流，取第一个没播过的视频继续连播
                crate::mxprobe::log_public(&format!("[End] {kind}：相关推荐为空，尝试首页推荐流兜底"));
                let fallback = fetch_fallback_next_bvid(end_session, cur_bvid.as_deref());
                match fallback {
                    Some(nb) if PLAY_SESSION.load(Ordering::SeqCst) == end_session => {
                        crate::mxprobe::log_public(&format!("[End] 推荐流兜底连播 -> {nb}"));
                        play(window, nb, true);
                    }
                    _ => {
                        freeze_decoders_at_end();
                        let _ = window.upgrade_in_event_loop(|w| w.set_play_paused(true));
                    }
                }
            }
        }
    } else {
        crate::mxprobe::log_public("[End] 未选中任何续播方式，停在末尾");
        freeze_decoders_at_end();
        let _ = window.upgrade_in_event_loop(|w| w.set_play_paused(true));
    }
}

/// 播放进度搬运线程：解码器 PTS → Slint 的 progress / 时间文案。
/// 同时负责：
///   - 监听 ended 标志或进度接近片尾（且在缓冲已播空时）触发一次结束动作；
///   - 若回前台重建了解码器（CURRENT 句柄被替换），继续跟随新句柄而不退出（旧版遇 None 直接 return，导致回前台后再播完也不连播！）。
fn spawn_progress_poller(window: slint::Weak<AppWindow>, session: u64, duration_us: i64) {
    if duration_us <= 0 {
        return;
    }
    let total_secs = duration_us / 1_000_000;

    {
        let w0 = window.clone();
        let total_text = fmt_time(total_secs);
        let _ = w0.upgrade_in_event_loop(move |ui| {
            ui.set_play_time_total(total_text.into());
        });
    }

    let poller_gen = POLLER_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        let mut handled_end = false;
        let mut media_sync_tick = 8u32; // 让首轮先同步一次初始位置
        let mut poller_notified_ready = false;
        let mut prev_raw_pts: i64 = -1;
        let mut last_seek_gen = 0u64;
        let mut seek_hold_until: Option<std::time::Instant> = None;
        loop {
            if PLAY_SESSION.load(Ordering::SeqCst) != session
                || POLLER_GEN.load(Ordering::SeqCst) != poller_gen
            {
                return;
            }

            // 后台无视频解码器时（纯音频后台播放）：以音频解码器 EOS + 音频时钟驱动进度与连播判定
            let has_video = CURRENT.lock().map(|c| c.is_some()).unwrap_or(false);
            let (pts, ended, seek_gen, _v_paused) = if !has_video {
                let audio_pos = AUDIO_CLOCK
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .filter(|c| !c.is_dead())
                    .map(|c| c.position_us())
                    .unwrap_or(0)
                    .max(0);
                let audio_ended = AUDIO_DECODER
                    .lock()
                    .ok()
                    .and_then(|c| c.as_ref().map(|d| d.has_ended()))
                    .unwrap_or(false);
                let near_end = duration_us > 0
                    && audio_pos >= duration_us.saturating_sub(1_200_000)
                    && audio_ended;
                (audio_pos, audio_ended || near_end, 0u64, false)
            } else {
                match CURRENT.lock() {
                    Ok(cur) => cur.as_ref().map(|d| {
                        (
                            d.controls.last_pts_us(),
                            d.controls.has_ended(),
                            d.controls.seek_serial(),
                            d.controls.is_paused(),
                        )
                    }),
                    Err(_) => None,
                }.unwrap_or((0, false, 0, false))
            };

            // 每 2s 给下拉控制栏同步一次播放进度与播放态（进度条拖动与「播放/暂停」图标都靠它）
            media_sync_tick += 1;
            if media_sync_tick >= 10 {
                media_sync_tick = 0;
                let cur_p = AUDIO_CLOCK
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .filter(|c| !c.is_dead())
                    .map(|c| c.position_us())
                    .unwrap_or(pts)
                    .max(0);
                let is_playing = !AUDIO_CLOCK
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .map(|c| c.is_paused() || c.is_dead())
                    .unwrap_or(true);
                crate::media_session::sync_progress(cur_p, is_playing);
            }

            // seek 后给解码器 600ms 落点稳定时间，期间不拿过渡帧覆盖用户刚拖到的位置
            if seek_gen != last_seek_gen {
                last_seek_gen = seek_gen;
                seek_hold_until = Some(std::time::Instant::now() + std::time::Duration::from_millis(600));
                handled_end = false;
            }

            let is_paused = AUDIO_CLOCK
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .map(|c| !c.is_dead() && c.is_paused())
                .unwrap_or(false);

            let audio_clock_pos = AUDIO_CLOCK
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .filter(|c| !c.is_dead())
                .map(|c| c.position_us())
                .unwrap_or(-1);

            // 优先用音频主时钟位置汇报进度（音频连续、无跳帧抖动，拖动进度条也更平滑）
            let effective_pts = if !is_paused && audio_clock_pos > 0 {
                // 音画同步时两者接近；若偏差很小以音频位置为准，否则以视频 pts 为准
                if (audio_clock_pos - pts).abs() < 2_000_000 {
                    audio_clock_pos
                } else {
                    pts.max(0)
                }
            } else {
                pts.max(0)
            };

            // 结束判定：
            // 1. ended 由解码器在收到真正 BUFFER_FLAG_END_OF_STREAM（只有文件已下完才会发）时置位；
            // 2. 兼容兜底：pts 已到总时长的最后 600ms 内 **且** 视频已 paused 或 ended。
            // 只认解码器真正送显完 BUFFER_FLAG_END_OF_STREAM 的 ended 标志！
            //（解码器内部已确保只有全片下载完成才发 EOS，因此 ended=true 就是百分之百真片尾）
            let valid_end = !handled_end && ended;

            if valid_end {
                handled_end = true;
                crate::mxprobe::log_public(&format!(
                    "[End] 触发播放结束处理 (ended={ended}, pts={}ms, dur={}ms)",
                    effective_pts / 1000,
                    duration_us / 1000
                ));
                let w_end = window.clone();
                std::thread::spawn(move || {
                    on_playback_ended(w_end, session);
                });
            }

            let holding_seek = seek_hold_until
                .map(|t| std::time::Instant::now() < t)
                .unwrap_or(false);

            if !holding_seek {
                let show_pts = if effective_pts >= 0 { effective_pts } else { pts };
                LAST_KNOWN_VIDEO_PTS_US.store(show_pts.max(0), Ordering::Relaxed);

                if !poller_notified_ready
                    && !is_paused
                    && pts >= 0
                    && prev_raw_pts >= 0
                    && pts > prev_raw_pts
                    && seek_gen == 0
                {
                    poller_notified_ready = true;
                    let w_ready = window.clone();
                    let _ = w_ready.upgrade_in_event_loop(|ui| {
                        if !ui.get_current_detail().is_ready {
                            let mut d = ui.get_current_detail();
                            d.is_ready = true;
                            ui.set_current_detail(d);
                        }
                        ui.set_playback_started(true);
                    });
                }
                prev_raw_pts = pts;

                let show_pts = show_pts.min(duration_us);
                let frac = (show_pts as f64 / duration_us as f64).clamp(0.0, 1.0) as f32;
                let cur_secs = show_pts.max(0) / 1_000_000;
                let _ = window.upgrade_in_event_loop(move |ui| {
                    ui.set_play_progress(frac);
                    ui.set_play_time_current(fmt_time(cur_secs).into());
                });
            }

            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    });
}

/// 大数字转中文习惯写法（12.3万 / 1.2亿）
fn fmt_count(n: u64) -> String {
    if n >= 100_000_000 {
        format!("{:.1}亿", n as f64 / 100_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}万", n as f64 / 10_000.0)
    } else {
        n.to_string()
    }
}

/// 秒 → mm:ss（超过 1 小时用 h:mm:ss）
fn fmt_time(secs: i64) -> String {
    let s = secs.max(0);
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

/// 点赞状态切换 (即时乐观更新)
pub fn toggle_like(window: slint::Weak<AppWindow>) {
    let _ = window.upgrade_in_event_loop(|w| {
        let mut d = w.get_current_detail();
        d.is_liked = !d.is_liked;
        w.set_current_detail(d);
    });
}

/// 投币状态切换 (即时乐观更新)
pub fn toggle_coin(window: slint::Weak<AppWindow>) {
    let _ = window.upgrade_in_event_loop(|w| {
        let mut d = w.get_current_detail();
        d.is_coined = true;
        w.set_current_detail(d);
    });
}

/// 收藏状态切换 (即时乐观更新)
pub fn toggle_fav(window: slint::Weak<AppWindow>) {
    let _ = window.upgrade_in_event_loop(|w| {
        let mut d = w.get_current_detail();
        d.is_favorited = !d.is_favorited;
        w.set_current_detail(d);
    });
}

/// 异步下载并解码为原始 RGBA 纯数据 (Send 友好)
/// 同步版图片下载（给自己的后台线程用，不需要外部传 runtime）。
///
/// 登录头像用：那个线程只下一张图，为它传一个 runtime 进来太啰嗦。
pub fn fetch_rgba_blocking(url: &str) -> Option<(u32, u32, Vec<u8>)> {
    fetch_rgba_square(url)
}

fn fetch_rgba_rect(url: &str) -> Option<(u32, u32, Vec<u8>)> {
    crate::block_on(download_raw_image(url, false))
}

fn fetch_rgba_square(url: &str) -> Option<(u32, u32, Vec<u8>)> {
    crate::block_on(download_raw_image(url, true))
}

async fn download_raw_image(url: &str, square: bool) -> Option<(u32, u32, Vec<u8>)> {
    let target = if square {
        crate::cover::avatar_thumbnail_url(url)
    } else {
        crate::cover::thumbnail_url(url)
    };
    if target.is_empty() {
        return None;
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .ok()?;

    let resp = client
        .get(&target)
        .header("referer", "https://www.bilibili.com")
        .header("user-agent", crate::cover::UA)
        .send()
        .await
        .ok()?;

    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    let decoded = image::load_from_memory(&bytes).ok()?;
    let rgba = decoded.to_rgba8();
    let (w, h) = rgba.dimensions();
    Some((w, h, rgba.into_raw()))
}

fn wait_surface() -> Option<crate::video_decoder::NativeWindowRef> {
    for i in 0..50 {
        if let Some(s) = crate::video_surface::acquire_native_window() {
            return Some(s);
        }

        if i == 5 {
            crate::mxprobe::log_public("[Surface] 未就绪，强制重新 attach");
            crate::video_surface::force_reattach_surface();
        } else if i == 15 || i == 25 || i == 35 {
            crate::video_surface::set_visible(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    None
}

fn stop_current() {
    BG_RESUME_GEN.fetch_add(1, Ordering::SeqCst);
    // 1. 立即取消所有正在跑的后台下载任务（防止退出详情页后旧下载继续吃流量/写缓存）
    if let Ok(mut g) = DOWNLOAD_CANCELS.lock() {
        for c in g.drain(..) {
            c.store(true, Ordering::SeqCst);
        }
    }

    // 2. 停视频解码（内部会置 read_stop 并唤醒 readAt，异步 join 不阻塞调用线程）
    if let Ok(mut cur) = CURRENT.lock() {
        if let Some(mut d) = cur.take() {
            d.stop();
        }
    }

    // 3. 先杀音频时钟，让视频侧退回内部时钟；再停音频解码与 AAudio 输出流
    if let Ok(mut g) = AUDIO_CLOCK.lock() {
        if let Some(clk) = g.as_ref() {
            clk.kill();
        }
        *g = None;
    }
    if let Ok(mut cur) = AUDIO_DECODER.lock() {
        if let Some(mut d) = cur.take() {
            d.stop();
        }
    }

    // 4. 取消并清理视频缓冲引用
    if let Ok(mut g) = CURRENT_BUFFER.lock() {
        if let Some(buf) = g.take() {
            buf.cancel();
        }
    }
    if let Ok(mut g) = CURRENT_AUDIO_BUFFER.lock() {
        if let Some(buf) = g.take() {
            buf.cancel();
        }
    }

    PENDING_STREAM.lock().ok().map(|mut p| p.take());
}

// ==============================================================================
// 播放交互：进度 / 亮度 / 音量 / 播放暂停
// ==============================================================================

/// 把归一化亮度写到**系统**亮度设置。
///
/// 为什么不用 WindowManager.LayoutParams.screenBrightness：
///   试过了，在 NativeActivity（hasCode=false、没有 setContentView 时机）
///   上不生效 —— 拖动时 HUD 数字在变，屏幕亮度纹丝不动。
///   原因是 window 的 attributes 被 android-activity 在创建 Surface 时
///   重置过，我们后写入的 screenBrightness 没有真正 apply 到显示层。
///
///   改用 Settings.System.SCREEN_BRIGHTNESS：
///     · 需要 WRITE_SETTINGS 权限（已在 Manifest 申请）
///     · 权限是「特殊权限」，用户需在系统设置里手动授予；
///       未授予时 write 会抛 SecurityException —— 捕获后降级为不生效，
///       但不崩、不打断播放
///
///   这是 B 站、抖音等的实际做法：调的是系统亮度，退出 App 后保持。
pub fn set_brightness(v: f32) {
    #[cfg(target_os = "android")]
    {
        let v = v.clamp(0.0, 1.0);
        let Some(vm) = crate::android_window::java_vm() else { return };
        let Ok(mut env) = vm.attach_current_thread() else { return };
        let Some(activity) = crate::android_window::activity_object() else { return };

        // 系统亮度范围是 0..255（部分 ROM 用 0..2047，但 getInt 读出的
        // 最大值只有 255，这里按 1..255 映射；0 会让屏幕全黑，不好用）
        let target = (v * 254.0).round().max(1.0) as i32;

        // 1. ContentResolver
        let Ok(resolver) = env
            .call_method(&activity, "getContentResolver", "()Landroid/content/ContentResolver;", &[])
            .and_then(|r| r.l())
        else {
            return;
        };

        // 2. "screen_brightness" 这个 Settings.System 常量名是稳定的字符串，
        //    不需要去 find_class 拿字段（hasCode=false 下反射很啰嗦）
        let Ok(key) = env.new_string("screen_brightness") else { return };

        // 3. Settings.System.putInt(resolver, key, value)
        //    Settings.System 是 android.provider.Settings$System
        let Ok(cls) = env.find_class("android/provider/Settings$System") else { return };
        let r = env.call_static_method(
            cls,
            "putInt",
            "(Landroid/content/ContentResolver;Ljava/lang/String;I)Z",
            &[
                jni::objects::JValue::Object(&resolver),
                jni::objects::JValue::Object(&key),
                jni::objects::JValue::Int(target),
            ],
        );

        // 未授予 WRITE_SETTINGS 时会抛 SecurityException。
        // 这不是致命错误：亮度调不了，但播放继续。
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
            crate::mxprobe::log_public(
                "[亮度] 写入被拒（需要用户在系统设置里授予「修改系统设置」权限）",
            );
            // 首次被拒时拉一次系统授权页，用户点一下"允许"就能永久生效。
            //
            // 为什么只能这样：WRITE_SETTINGS 是 AppOps 特殊权限，
            // 不能用 requestPermissions 弹运行时对话框，
            // 唯一合法路径是 ACTION_MANAGE_WRITE_SETTINGS。
            // 只在第一次被拒时跳，避免用户每拖一下亮度就弹一次设置页。
            static PROMPTED: AtomicBool = AtomicBool::new(false);
            if !PROMPTED.swap(true, Ordering::SeqCst) {
                open_write_settings_page();
            }
            return;
        }
        if r.is_ok() {
            crate::mxprobe::log_public(&format!("[亮度] -> {target}/255"));
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = v;
    }
}

/// 拉起系统的「修改系统设置」授权页。
///
/// ACTION_MANAGE_WRITE_SETTINGS = "android.settings.action.MANAGE_WRITE_SETTINGS"
/// 需要附带 package: 的 data URI，否则会打开列表页而不是本应用的详情。
fn open_write_settings_page() {
    #[cfg(target_os = "android")]
    {
        let Some(vm) = crate::android_window::java_vm() else { return };
        let Ok(mut env) = vm.attach_current_thread() else { return };
        let Some(activity) = crate::android_window::activity_object() else { return };

        let Ok(intent_cls) = env.find_class("android/content/Intent") else { return };
        let Ok(action) = env.new_string("android.settings.action.MANAGE_WRITE_SETTINGS") else {
            return;
        };
        let Ok(intent) = env.new_object(
            &intent_cls,
            "(Ljava/lang/String;)V",
            &[jni::objects::JValue::Object(&action)],
        ) else {
            return;
        };

        // setData(Uri.parse("package:" + packageName))
        let Ok(pkg) = env
            .call_method(&activity, "getPackageName", "()Ljava/lang/String;", &[])
            .and_then(|v| v.l())
        else {
            return;
        };
        let pkg_str: String = {
            let js: &jni::objects::JString = (&pkg).into();
            match env.get_string(js) {
                Ok(s) => s.into(),
                Err(_) => return,
            }
        };
        let Ok(uri_cls) = env.find_class("android/net/Uri") else { return };
        let Ok(uri_str) = env.new_string(format!("package:{pkg_str}")) else { return };
        let Ok(uri) = env
            .call_method(
                &uri_cls,
                "parse",
                "(Ljava/lang/String;)Landroid/net/Uri;",
                &[jni::objects::JValue::Object(&uri_str)],
            )
            .and_then(|v| v.l())
        else {
            return;
        };
        let _ = env.call_method(
            &intent,
            "setData",
            "(Landroid/net/Uri;)Landroid/content/Intent;",
            &[jni::objects::JValue::Object(&uri)],
        );

        let _ = env.call_method(
            &activity,
            "startActivity",
            "(Landroid/content/Intent;)V",
            &[jni::objects::JValue::Object(&intent)],
        );
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        crate::mxprobe::log_public("[亮度] 已拉起系统授权页");
    }
}

/// 把归一化音量写到媒体流。
///
/// 为什么调 STREAM_MUSIC 而不是 AudioManager 的全局音量索引：
///   直接用 setStreamVolume 需要 MODIFY_AUDIO_SETTINGS 之外还会干扰
///   "勿扰模式"下的静音策略。这里把 0~1 映射到该流的 min~max 索引，
///   交给系统自己处理掩码与静音，行为与用户按音量键一致。
pub fn set_volume(v: f32) {
    #[cfg(target_os = "android")]
    {
        let v = v.clamp(0.0, 1.0);
        let Some(vm) = crate::android_window::java_vm() else { return };
        let Ok(mut env) = vm.attach_current_thread() else { return };
        let Some(activity) = crate::android_window::activity_object() else { return };

        // STREAM_MUSIC = 3
        const STREAM_MUSIC: i32 = 3;
        // flags = 0：**不**显示系统音量条。
        //
        // 原先传 FLAG_SHOW_UI(1)，结果是我们自己的百分比 HUD 和系统音量条
        // 同时弹出，视觉上打架。我们的 HUD 已经给出精确百分比，
        // 系统那个横条在这里纯属干扰，所以关掉。
        const FLAGS_NO_UI: i32 = 0;

        let Ok(audio_svc) = env.new_string("audio") else { return };
        let Ok(am) = env
            .call_method(
                &activity,
                "getSystemService",
                "(Ljava/lang/String;)Ljava/lang/Object;",
                &[jni::objects::JValue::Object(&audio_svc)],
            )
            .and_then(|r| r.l())
        else {
            return;
        };

        let Ok(max) = env
            .call_method(&am, "getStreamMaxVolume", "(I)I", &[jni::objects::JValue::Int(STREAM_MUSIC)])
            .and_then(|r| r.i())
        else {
            return;
        };
        // getStreamMinVolume 是 API 28+。低版本没有这个方法，
        // 调用会抛 NoSuchMethodError —— 捕获后按 0 处理即可
        // （API 26/27 的音乐流最小值本来就是 0）。
        let min = env
            .call_method(&am, "getStreamMinVolume", "(I)I", &[jni::objects::JValue::Int(STREAM_MUSIC)])
            .and_then(|r| r.i())
            .unwrap_or(0);
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }

        let target = min + ((max - min) as f32 * v).round() as i32;
        let _ = env.call_method(
            &am,
            "setStreamVolume",
            "(III)V",
            &[
                jni::objects::JValue::Int(STREAM_MUSIC),
                jni::objects::JValue::Int(target),
                jni::objects::JValue::Int(FLAGS_NO_UI),
            ],
        );
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = v;
    }
}

/// 跳转到进度（0.0~1.0）。
///
/// 归一化进度 × 总时长 = 目标 PTS，**同时**交给视频与音频两个解码线程
/// 执行（AMediaExtractor_seekTo + 丢帧校正）。
///
/// 为什么两边都要跳：
///   早先只跳视频。结果是画面到了新位置，声音还在原地播 ——
///   偏出去的正好是"跳了多少"。这是用户看到的那种
///   「有的视频音画极度不同步」里最夸张的一类：
///   只要他拖过进度条或按过快进快退，就必然错位。
pub fn seek_to(frac: f32) {
    let dur = DURATION_US.load(Ordering::SeqCst);
    if dur <= 0 {
        crate::mxprobe::log_public("[Seek] 总时长未知，忽略本次跳转");
        return;
    }
    let clamped = frac.clamp(0.0, 1.0);
    let mut target_us = (dur as f64 * clamped as f64) as i64;
    // 拖到 100% 时留 0.5 秒余量，避免跳进 EOS 边缘导致立即又触发连播
    if target_us >= dur {
        target_us = (dur - 500_000).max(0);
    }
    crate::mxprobe::log_public(&format!(
        "[Seek] 请求 {:.1}% -> {}us",
        clamped * 100.0,
        target_us
    ));
    seek_all(target_us);

    // 立即回写 UI 进度条，避免 250ms 轮询滞后导致回跳
    let frac_out = (target_us as f64 / dur as f64).clamp(0.0, 1.0) as f32;
    let cur_secs = target_us / 1_000_000;
    LAST_KNOWN_VIDEO_PTS_US.store(target_us, Ordering::Relaxed);
    if let Some(w) = crate::login::global_window() {
        let _ = w.upgrade_in_event_loop(move |ui| {
            ui.set_play_progress(frac_out);
            ui.set_play_time_current(fmt_time(cur_secs).into());
        });
    }
}

/// 把同一个目标 PTS 交给音视频两条解码线程。
fn seek_all(target_us: i64) {
    let mut did = false;


    if let Ok(cur) = CURRENT.lock() {
        if let Some(dec) = cur.as_ref() {
            dec.controls.request_seek(target_us);
            did = true;
        }
    }
    if let Ok(cur) = AUDIO_DECODER.lock() {
        if let Some(dec) = cur.as_ref() {
            dec.request_seek(target_us);
            did = true;
        }
    }

    if !did {
        crate::mxprobe::log_public("[Seek] 当前没有解码器实例");
    }
}

/// 切换全屏。
///
/// 只改 SurfaceView 的真实几何，UI 侧已经自己改好了
/// （is_fullscreen 驱动 player_height / Tab 栏 / 内容区的显隐）。
/// 两边必须一起变，否则就是"UI 全屏但视频还在顶上"。
pub fn set_fullscreen(on: bool) {
    // 视频分辨率在全屏时用来算 letterbox，否则会拉伸变形
    let (vw, vh) = VIDEO_SIZE
        .lock()
        .ok()
        .and_then(|g| *g)
        .unwrap_or((0, 0));

    crate::mxprobe::log_public(&format!("[Fullscreen] -> {on} (video {vw}x{vh})"));
    crate::video_surface::set_fullscreen_surface(on, vw, vh);

    // 退出全屏后必须等屏幕真正转回竖屏，再落一遍几何。
    //
    // 为什么不能只靠 set_fullscreen_surface：
    //   那次调用发生在点击瞬间，屏幕还是横的，getDisplayMetrics 给的
    //   是横屏尺寸。虽然几何算法已经归一化成短边基准（不会再算错），
    //   但 View 系统那一刻仍按横屏布局，Surface buffer 有可能被那次
    //   布局拉回横屏尺寸。
    //
    // 打两次：方向切换实测 200~300ms，400ms 覆盖大多数情况；
    // 900ms 那次兜住旋转动画拖长/系统排队的情况。两次都是幂等的。
    if !on {
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(400));
            crate::video_surface::reapply_portrait_layout();
            std::thread::sleep(std::time::Duration::from_millis(500));
            crate::video_surface::reapply_portrait_layout();
        });
    }
}

/// 相对跳转（秒）。
///
/// 实现方式：读当前 PTS，加上偏移后走与 seek_to 相同的路径。
///
/// 为什么不直接让解码器做相对 seek：
///   解码线程不知道自己"现在播到哪"以外的东西，而边界处理
///   （不能小于 0、不能超过总时长）属于业务逻辑，放在这里更清楚。
pub fn seek_by(secs: f32) {
    let dur = DURATION_US.load(Ordering::SeqCst);
    if dur <= 0 {
        crate::mxprobe::log_public("[Seek] 总时长未知，忽略本次快进/快退");
        return;
    }

    let audio_pos = AUDIO_CLOCK
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .filter(|c| !c.is_dead() && !c.is_paused())
        .map(|c| c.position_us())
        .unwrap_or(-1);
    let video_pts = CURRENT
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|d| d.controls.last_pts_us()))
        .unwrap_or(0)
        .max(0);
    let cur_pts = if audio_pos >= 0 { audio_pos } else { video_pts };

    let target = (cur_pts as f64 + (secs as f64 * 1_000_000.0))
        .clamp(0.0, dur as f64) as i64;

    crate::mxprobe::log_public(&format!(
        "[Seek] {}s -> {}us（当前 {}us）",
        secs, target, cur_pts
    ));

    seek_all(target);
}

/// 用户点了清晰度菜单里的某一项。
///
/// `index == 0` 是"自动"，其余对应 QUALITY_LIST 里的第 index-1 项。
///
/// 切换清晰度必须**重新起播**：DASH 的每条轨道是独立的 m4s，
/// 换了档位就是换了一个 URL，没法在现有解码器里热切。
/// 这里走和 play() 一样的路径，但保留当前进度，
/// 用 seek 跳回去 —— 否则用户切个清晰度就得从头看。
pub fn set_quality(window: slint::Weak<AppWindow>, index: i32) {
    let list = QUALITY_LIST.lock().map(|g| g.clone()).unwrap_or_default();

    let qid = if index <= 0 {
        0
    } else {
        list.get((index - 1) as usize).map(|(id, _)| *id).unwrap_or(0)
    };

    DESIRED_QN.store(qid, Ordering::SeqCst);
    QUALITY_LIST_INDEX.store(index.max(0) as u64, Ordering::SeqCst);

    crate::settings::set_u64("quality_qn", qid);
    crate::settings::set_u64("quality_index", index.max(0) as u64);

    crate::mxprobe::log_public(&format!(
        "[Quality] 用户选择 index={index} -> qn={qid}（已持久化）"
    ));

    let bvid = match CURRENT_BVID.lock() {
        Ok(g) => g.clone(),
        Err(_) => None,
    };
    let Some(bvid) = bvid else {
        crate::mxprobe::log_public("[Quality] 当前没有播放中的视频");
        return;
    };
    let cid = CURRENT_CID.load(Ordering::SeqCst);
    if cid == 0 {
        crate::mxprobe::log_public("[Quality] 缺少 cid，无法重新请求播放地址");
        return;
    }

    // 记录当前播放位置与暂停状态，切换后准确跳回原处
    let resume_us = CURRENT
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|d| d.controls.last_pts_us()))
        .unwrap_or(0)
        .max(0);
    let was_paused = AUDIO_CLOCK
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .map(|c| !c.is_dead() && c.is_paused())
        .unwrap_or(false);

    // 切清晰度后是否自动起播：原先正在播（非 awaiting_play）或用户已点过播放键则自动起播；
    // 若用户关了自动播放且当前还停在封面待播态（awaiting_play），切完清晰度继续保持封面待播。
    let cur_auto_playing = window
        .upgrade()
        .map(|w| !w.get_awaiting_play() && (w.get_playback_started() || !w.get_play_paused()))
        .unwrap_or(true);
    let wants_play = USER_WANTS_PLAY.swap(false, Ordering::SeqCst);
    let after_quality_autoplay = cur_auto_playing || wants_play;

    let my_session = PLAY_SESSION.fetch_add(1, Ordering::SeqCst) + 1;

    std::thread::spawn(move || {
        stop_current();

        let client = match crate::client() {
            Some(c) => c,
            None => {
                report_fail_for(&window, my_session, "初始化网络失败".into());
                return;
            }
        };


        let qn_param = if qid > 0 { qid } else { 80 };
        let info = match crate::block_on(client.play_url_with_qn(&bvid, cid, qn_param)) {
            Ok(v) => v,
            Err(e) => {
                report_fail_for(&window, my_session, format!("获取播放地址失败: {e}"));
                return;
            }
        };

        if PLAY_SESSION.load(Ordering::SeqCst) != my_session {
            crate::mxprobe::log_public("[Quality] 会话已切换，放弃这次切换");
            return;
        }

        // 只切流，不改封面/标题/评论；is_ready 清掉让封面短暂垫底，首帧出来即恢复
        let w_reset = window.clone();
        let _ = w_reset.upgrade_in_event_loop(move |w| {
            let mut d = w.get_current_detail();
            d.is_ready = false;
            w.set_current_detail(d);
            w.set_playback_started(false);
            w.set_play_paused(was_paused);
        });

        start_from_playinfo(window.clone(), my_session, bvid, client, info, after_quality_autoplay);

        // 起播后恢复进度（如果原先是手动暂停，切完清晰度也保持暂停）
        if !after_quality_autoplay {
            // 停在封面待播态：start_from_playinfo 已经填好 PENDING_STREAM，无需 seek
        } else if resume_us > 500_000 {
            restore_after_quality_change(window.clone(), my_session, resume_us, was_paused);
        } else if was_paused {
            if let Some(clk) = AUDIO_CLOCK.lock().ok().and_then(|g| g.clone()) {
                clk.set_paused(true);
            }
            if let Ok(cur) = CURRENT.lock() {
                if let Some(d) = cur.as_ref() {
                    d.controls.set_paused(true);
                }
            }
        }
    });
}

/// 切清晰度后在新解码器起来后立即发 seek（写入 Controls 队列即可，解码循环第一轮就会消费，
/// 无需像旧代码那样死等 3 秒，也不用 sleep 导致 seek 打到不存在的旧实例上）。
fn restore_after_quality_change(window: slint::Weak<AppWindow>, session: u64, resume_us: i64, keep_paused: bool) {
    std::thread::spawn(move || {
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if PLAY_SESSION.load(Ordering::SeqCst) != session {
                return;
            }
            let has_v = CURRENT.lock().map(|c| c.is_some()).unwrap_or(false);
            let has_a = AUDIO_DECODER.lock().map(|c| c.is_some()).unwrap_or(false);
            if has_v {
                if let Ok(cur) = CURRENT.lock() {
                    if let Some(d) = cur.as_ref() {
                        d.controls.request_seek(resume_us);
                        d.controls.set_paused(keep_paused);
                    }
                }
                if let Ok(cur) = AUDIO_DECODER.lock() {
                    if let Some(d) = cur.as_ref() {
                        d.request_seek(resume_us);
                    }
                }
                if let Some(clk) = AUDIO_CLOCK.lock().ok().and_then(|g| g.clone()) {
                    clk.set_paused(keep_paused);
                }
                let _ = window.upgrade_in_event_loop(move |w| {
                    w.set_play_paused(keep_paused);
                });
                crate::mxprobe::log_public(&format!(
                    "[Quality] 已恢复到 {}ms（keep_paused={keep_paused}）",
                    resume_us / 1000
                ));
                // 音频解码器可能比视频晚几百毫秒建立，若尚未就绪则再补一次音频 seek
                if !has_a {
                    for _ in 0..20 {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        if PLAY_SESSION.load(Ordering::SeqCst) != session {
                            return;
                        }
                        if let Ok(cur) = AUDIO_DECODER.lock() {
                            if let Some(d) = cur.as_ref() {
                                d.request_seek(resume_us);
                                if let Some(clk) = AUDIO_CLOCK.lock().ok().and_then(|g| g.clone()) {
                                    clk.set_paused(keep_paused);
                                }
                                break;
                            }
                        }
                    }
                }
                return;
            }
        }
    });
}

/// 播放 / 暂停切换。
///
/// 三种情形：
///   1. 还没有解码器（自动播放关闭，界面停在封面）→ 真正起播（若 playurl 尚未返回则标记用户想起播）
///   2. 已播到结尾（has_ended）→ 从头重播
///   3. 正常播放 / 暂停中 → 同步翻转音视频暂停状态与 UI 图标
pub fn toggle_play(window: slint::Weak<AppWindow>) {
    crate::mxprobe::log_public("[Play] 收到播放/暂停指令");

    let has_decoder = CURRENT.lock().map(|c| c.is_some()).unwrap_or(false);

    if !has_decoder {
        // 后台纯音频播放中（或后台已暂停）：CURRENT 为空但音频时钟仍活着，
        // 此时绝不能走 start_pending 去重新起播，直接切音频暂停状态即可。
        let clk_alive = AUDIO_CLOCK
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .map(|c| !c.is_dead())
            .unwrap_or(false);
        if clk_alive {
            media_toggle_play();
            return;
        }
        let cur_bvid = current_bvid();
        // 如果已播完导致 CURRENT 仍保留旧解码器？上面 has_decoder 已覆盖。
        // 如果是播完暂停且解码器已移除，重播当前 bvid
        if cur_bvid.is_empty() {
            start_pending(window);
        } else {
            start_pending(window);
        }
        return;
    }

    // 检查是否已播完（EOS）
    let already_ended = CURRENT
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|d| d.controls.has_ended()))
        .unwrap_or(false);

    if already_ended {
        let bvid = current_bvid();
        if !bvid.is_empty() {
            crate::mxprobe::log_public("[Play] 已播完，用户点击播放键触发重播");
            USER_WANTS_PLAY.store(true, Ordering::SeqCst);
            // 直接复用当前会话重起流，不走新的 play() 会话号（避免网络慢时用户再点触发并发会话堆叠）
            replay_current_in_place(window, bvid);
            return;
        }
    }

    let clk_opt = AUDIO_CLOCK.lock().ok().and_then(|g| g.clone());
    let cur_v_paused = CURRENT
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|d| d.controls.is_paused()))
        .unwrap_or(false);
    // 正常播放中时 cur_v_paused=false，点击目标应为暂停 true；
    // 暂停中时 cur_v_paused=true，点击目标应为恢复 false。
    let target_paused = !cur_v_paused;
    if let Ok(cur) = CURRENT.lock() {
        if let Some(dec) = cur.as_ref() {
            dec.controls.set_paused(target_paused);
        }
    }
    if let Some(ref c) = clk_opt {
        if !target_paused && !IN_BACKGROUND.load(Ordering::SeqCst) {
            // 前台手动恢复播放：直接进入「音频追视频」，无需丢帧追赶
            c.set_fg_catchup(false);
            c.set_video_master(true);
        }
        c.set_paused(target_paused);
    }
    let new_paused = Some(target_paused);

    match new_paused {
        Some(p) => {
            crate::mxprobe::log_public(if p { "[Play] 已暂停" } else { "[Play] 继续播放" });
            if let Some(clk) = AUDIO_CLOCK.lock().ok().and_then(|g| g.clone()) {
                clk.set_paused(p);
            }
            let w = window.clone();
            let _ = w.upgrade_in_event_loop(move |ui| {
                ui.set_play_paused(p);
            });
        }
        None => crate::mxprobe::log_public("[Play] 解码器已消失，忽略"),
    }
}

pub fn duration_us_current() -> i64 {
    DURATION_US.load(Ordering::SeqCst)
}

pub fn position_us_current() -> i64 {
    AUDIO_CLOCK
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .map(|c| c.position_us())
        .filter(|p| *p >= 0)
        .unwrap_or_else(|| LAST_KNOWN_VIDEO_PTS_US.load(Ordering::SeqCst).max(0))
}

/// 当前暂停状态；None 表示没有存活播放会话。
pub fn is_currently_paused() -> Option<bool> {
    AUDIO_CLOCK
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .filter(|c| !c.is_dead())
        .map(|c| c.is_paused())
}

/// 媒体卡片「播放/暂停」：无论前台有无视频解码器，统一围绕音频时钟翻转暂停状态。
pub fn media_toggle_play() {
    let clk_opt = AUDIO_CLOCK.lock().ok().and_then(|g| g.clone()).filter(|c| !c.is_dead());
    let Some(clk) = clk_opt else {
        crate::mxprobe::log_public("[Media] 当前无存活播放会话，忽略播放/暂停");
        return;
    };

    // 音频已读到 EOS 时，点播放表示从头重播当前视频
    let audio_ended = AUDIO_DECODER
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|d| d.has_ended()))
        .unwrap_or(false);
    if audio_ended && clk.is_paused() {
        if let Some(w) = crate::login::global_window() {
            let bvid = current_bvid();
            if !bvid.is_empty() {
                crate::mxprobe::log_public("[Media] 媒体键重播当前视频");
                replay_current_in_place(w, bvid);
            }
        }
        return;
    }

    let target_paused = !clk.is_paused();
    apply_pause_state(target_paused);
    crate::media_session::publish_now(clk.position_us(), !target_paused);
}

/// 来电/被其他音频焦点抢占时仅暂停（不恢复）。
pub fn media_pause_only() {
    if is_currently_paused() == Some(false) {
        apply_pause_state(true);
        crate::media_session::publish_now(position_us_current(), false);
    }
}

/// 媒体会话 `onPlay` / 恢复指令：仅在当前暂停时恢复播放。
pub fn media_play_only() {
    match is_currently_paused() {
        Some(true) => {
            let dur = DURATION_US.load(Ordering::SeqCst);
            let pos = position_us_current();
            if dur > 0 && pos >= dur.saturating_sub(800_000) {
                if let Some(w) = crate::login::global_window() {
                    let bvid = current_bvid();
                    if !bvid.is_empty() {
                        replay_current_in_place(w, bvid);
                        return;
                    }
                }
            }
            apply_pause_state(false);
            crate::media_session::publish_now(pos, true);
        }
        Some(false) => {}
        None => {
            // 没有存活时钟时兜底尝试重新起播
            if let Some(w) = crate::login::global_window() {
                let bvid = current_bvid();
                if !bvid.is_empty() {
                    replay_current_in_place(w, bvid);
                }
            }
        }
    }
}

fn apply_pause_state(target_paused: bool) {
    if let Ok(cur) = CURRENT.lock() {
        if let Some(dec) = cur.as_ref() {
            dec.controls.set_paused(target_paused);
        }
    }
    if let Some(ref c) = AUDIO_CLOCK.lock().ok().and_then(|g| g.clone()) {
        if !target_paused {
            if IN_BACKGROUND.load(Ordering::SeqCst) || CURRENT.lock().map(|c| c.is_none()).unwrap_or(false) {
                c.set_video_master(false);
                c.set_fg_catchup(false);
            } else {
                c.set_fg_catchup(false);
                c.set_video_master(true);
            }
        }
        c.set_paused(target_paused);
    }
    crate::mxprobe::log_public(if target_paused { "[Play] 已暂停" } else { "[Play] 继续播放" });
    if let Some(w) = crate::login::global_window() {
        let _ = w.upgrade_in_event_loop(move |ui| {
            ui.set_play_paused(target_paused);
        });
    }
}

/// 媒体卡片「下一集」：优先取相关推荐中未播过的下一个，避免两视频相互推荐死循环。
pub fn media_skip_next() {
    let Some(w) = crate::login::global_window() else { return };
    let cur = current_bvid();
    if let Some(nb) = pick_adjacent_bvid(&cur, false) {
        crate::mxprobe::log_public(&format!("[Media] 下一集 -> {nb}"));
        play(w, nb, true);
        return;
    }
    // 相关推荐尚未加载好时，后台线程拉推荐流兜底（严禁在 Service 主线程做同步网络请求）
    crate::mxprobe::log_public("[Media] 下一集：相关推荐为空，后台拉推荐兜底");
    let session = PLAY_SESSION.load(Ordering::SeqCst);
    std::thread::spawn(move || {
        if let Some(nb) = fetch_fallback_next_bvid(session, Some(&cur)) {
            if let Some(w2) = crate::login::global_window() {
                crate::mxprobe::log_public(&format!("[Media] 下一集兜底候选 -> {nb}"));
                play(w2, nb, true);
            }
        }
    });
}

/// 媒体卡片「上一集」：优先取本次播放历史中的上一条；没有历史则取相关推荐末尾一条。
pub fn media_skip_prev() {
    let Some(w) = crate::login::global_window() else { return };
    let cur = current_bvid();
    let target = pick_adjacent_bvid(&cur, true).or_else(|| {
        CURRENT_RELATED
            .lock()
            .ok()
            .and_then(|list| list.iter().rev().find(|r| !r.bvid.is_empty() && r.bvid != cur).map(|r| r.bvid.clone()))
    });
    if let Some(pb) = target {
        crate::mxprobe::log_public(&format!("[Media] 上一集 -> {pb}"));
        play(w, pb, true);
        crate::media_session::publish_now(0, true);
    } else {
        // 无上一集可退：回到本集片头
        crate::media_session::seek_to_start_hint();
        seek_to_ms(0);
    }
}

fn pick_adjacent_bvid(cur: &str, prev: bool) -> Option<String> {
    if prev {
        let history = PLAYED_HISTORY.lock().ok().map(|h| h.clone()).unwrap_or_default();
        if let Some(idx) = history.iter().rposition(|b| b == cur) {
            if idx > 0 {
                return Some(history[idx - 1].clone());
            }
        }
        return None;
    }
    let list = CURRENT_RELATED.lock().ok().map(|l| l.clone()).unwrap_or_default();
    let history = PLAYED_HISTORY.lock().ok().map(|h| h.clone()).unwrap_or_default();
    list.iter()
        .find(|r| !r.bvid.is_empty() && r.bvid != cur && !history.contains(&r.bvid))
        .or_else(|| list.iter().find(|r| !r.bvid.is_empty() && r.bvid != cur))
        .map(|r| r.bvid.clone())
}

/// 媒体卡片按毫秒拖动进度（下拉控制栏的进度条回调给的就是毫秒绝对位置）。
pub fn seek_to_ms(ms: i64) {
    let dur = DURATION_US.load(Ordering::SeqCst);
    if dur <= 0 || ms < 0 {
        return;
    }
    seek_to((ms as f64 * 1000.0 / dur as f64).clamp(0.0, 1.0) as f32);
    crate::media_session::publish_now(ms * 1000, !is_currently_paused().unwrap_or(true));
}

/// 媒体卡片关闭（叉掉卡片）：停掉播放并撤下通知，若 App 在后台保持后台状态。
pub fn media_close() {
    crate::mxprobe::log_public("[Media] 用户关闭媒体播放卡片");
    stop_play();
}

/// 听视频：关掉画面只放声音。
pub fn set_audio_only(on: bool) {
    crate::mxprobe::log_public(&format!("[AudioOnly] -> {on}"));
    if on {
        crate::video_surface::set_visible(false);
    } else {
        let playing = CURRENT.lock().map(|c| c.is_some()).unwrap_or(false);
        if playing {
            crate::video_surface::set_visible(true);
        }
    }
}

/// 在当前会话内原地重播当前视频（从头开始），不递增 PLAY_SESSION、不重拉详情/评论/相关推荐。
fn replay_current_in_place(window: slint::Weak<AppWindow>, bvid: String) {
    let cid = CURRENT_CID.load(Ordering::SeqCst);
    let session = PLAY_SESSION.load(Ordering::SeqCst);
    if cid == 0 {
        // cid 还没就绪：退回普通 play 路径
        play(window, bvid, true);
        return;
    }
    let w_ui = window.clone();
    let _ = w_ui.upgrade_in_event_loop(move |w| {
        w.set_play_paused(false);
        w.set_awaiting_play(false);
        w.set_playback_started(false);
        let mut d = w.get_current_detail();
        d.is_ready = false;
        d.load_error = "".into();
        w.set_current_detail(d);
    });
    std::thread::spawn(move || {
        stop_current();
        let Some(client) = crate::client() else {
            report_fail_for(&window, session, "初始化网络失败".into());
            return;
        };
        let qn = {
            let d = DESIRED_QN.load(Ordering::SeqCst);
            if d > 0 { d } else { 80 }
        };
        match crate::block_on(client.play_url_with_qn(&bvid, cid, qn)) {
            Ok(info) => {
                if PLAY_SESSION.load(Ordering::SeqCst) != session {
                    return;
                }
                start_from_playinfo(window, session, bvid, client, info, true);
            }
            Err(e) => {
                report_fail_for(&window, session, format!("重播获取地址失败: {e}"));
            }
        }
    });
}

/// 用暂存的播放地址启动播放（自动播放关闭后的手动起播）。
fn start_pending(window: slint::Weak<AppWindow>) {
    let pending = PENDING_STREAM.lock().ok().and_then(|mut p| p.take());

    let Some(p) = pending else {
        // playurl 还在请求中：记住用户已经点了播放，playurl 一回来就立即起播
        crate::mxprobe::log_public("[Play] 播放地址尚未就绪，标记用户想起播（待自动触发）");
        USER_WANTS_PLAY.store(true, Ordering::SeqCst);
        let w_ui = window.clone();
        let _ = w_ui.upgrade_in_event_loop(move |w| {
            let mut d = w.get_current_detail();
            if d.load_error.is_empty() {
                d.title = d.title.clone();
            }
            w.set_current_detail(d);
        });
        return;
    };

    // 会话已经切换（用户返回或点了别的视频），这份待播流作废
    if PLAY_SESSION.load(Ordering::SeqCst) != p.session {
        crate::mxprobe::log_public("[Play] 待播流属于旧会话，丢弃");
        return;
    }

    crate::mxprobe::log_public(&format!("[Play] 用户手动起播 {}", p.bvid));

    let w_ui = window.clone();
    let _ = w_ui.upgrade_in_event_loop(move |w| {
        w.set_awaiting_play(false);
        w.set_playback_started(false);
        w.set_play_paused(false);
        let mut d = w.get_current_detail();
        d.is_ready = false;
        d.load_error = "".into();
        w.set_current_detail(d);
    });

    // 整条起播链路必须放到后台线程，避免阻塞 UI
    std::thread::spawn(move || {
        let client = match crate::client() {
            Some(c) => c,
            None => {
                report_fail_for(&window, p.session, "初始化网络失败".into());
                return;
            }
        };

        start_playback(
            window,
            p.session,
            p.bvid,
            p.urls,
            p.audio_urls,
            client,
            p.duration_us,
        );
    });
}
