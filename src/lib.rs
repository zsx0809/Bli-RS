pub use slint::ComponentHandle;

#[cfg(target_os = "android")]
use std::time::Duration;

pub fn bli_stream_ua() -> &'static str {
    bli_protocol::api::STREAM_UA
}


pub mod android_window;
pub mod cache;
pub mod cover;
pub mod mxprobe;
pub mod player;
pub mod video_decoder;
pub mod video_surface;
pub mod settings;
pub mod stream_source;
pub mod audio_out;
pub mod audio_decoder;
pub mod feed;
pub mod login;
pub mod search;
pub mod media_session;

slint::include_modules!();

// ==============================================================================
// 全局 Tokio 运行时
//
// ★ 这里曾经有一个很难查的 bug：
//
//   每个后台线程各自 `Builder::new_current_thread()` 建一个临时 runtime，
//   但 `reqwest::Client`（BiliClient）是**全局共享**的。
//   hyper 的连接 driver 任务跑在「发起请求的那个 runtime」上；线程结束、
//   runtime 被 drop，连接池里那条空闲连接就成了一具僵尸 ——
//   下一个线程从池里取到它，立刻报
//   `error sending request for url (...)`，重试（新建连接）又好了。
//
//   实测现象：每次起播的同一毫秒，评论第一页和相关推荐**同时**失败，
//   评论没有重试，于是评论区永远停在「评论加载中…」。
//
//   修法：全 App 只有一个长驻 runtime，所有网络请求都在它上面跑，
//   连接池里的连接永远有 driver 活着。
// ==============================================================================
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("bli-net")
            .enable_all()
            .build()
            .expect("创建全局 Tokio 运行时失败")
    })
}

/// 在全局运行时上阻塞执行一个 future。
///
/// 调用方必须是普通 std 线程（不能是 tokio 运行时线程）——
/// 本项目所有调用点都是 std::thread::spawn 出来的线程。
pub fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    runtime().block_on(fut)
}

// ==============================================================================
// 全局 BiliClient
//
// ★ 这里曾经有一个贯穿全 App 的 bug：每个模块各建一个 BiliClient。
//
//   `BiliClient::new()` 会自己生成一个 buvid、自己持有一份 auth。
//   登录时 login::restore() 只把 Auth 装进了 **它自己那个** client，
//   其余三个（feed / player / 手动起播）拿到的是全新实例 —— 全是游客。
//
//   最刺眼的后果：明明登录了，playurl 只给 360P/480P。
//   原因是请求根本没带 SESSDATA，服务端按游客下发清晰度。
//   而且这个 bug 完全无感 —— 不报错、不降级提示，就是档位莫名其妙少。
//
//   现在全 App 共用一个实例，登录态、buvid、WBI 密钥缓存全部一处生效。
//   新代码里**不要再 new**，一律 client()。
// ==============================================================================
static GLOBAL_CLIENT: std::sync::OnceLock<bli_protocol::BiliClient> =
    std::sync::OnceLock::new();

/// 取全局 client。第一次调用时创建。
///
/// 返回 Option 而不是 panic：创建失败（极罕见，基本只有 TLS 初始化失败）
/// 时调用方可以走各自的降级路径，而不是让整个 App 崩掉。
pub fn client() -> Option<bli_protocol::BiliClient> {
    if let Some(c) = GLOBAL_CLIENT.get() {
        return Some(c.clone());
    }

    // ★ buvid 是**账号维度**的，不是设备维度。
    //
    // B 站的推荐画像键是 (mid, buvid)。同一个账号换设备登录，
    // 服务端靠 mid 认出你、画像照旧 —— 前提是每个账号自己那份
    // buvid 不被清掉。PiliPlus 为每个 Account 各存一个 cookieJar，
    // buvid3 就在里面（用 `??=` 写入，已有值不覆盖）。
    //
    // 所以这里存的是**游客的** buvid；登录之后由 login.rs 换成
    // 该账号自己的那份（见 Auth::buvid）。两者互不干扰：
    //   游客态 → 用这里存的 buvid
    //   登录态 → 用账号绑定的 buvid
    const KEY_BUVID: &str = "buvid3";
    let saved = settings::get_string(KEY_BUVID);
    let (buvid, is_new) = if saved.is_empty() {
        let fresh = bli_protocol::BiliClient::random_buvid3();
        settings::set_string(KEY_BUVID, &fresh);
        crate::mxprobe::log_public(&format!("[Buvid] 游客 buvid 首次生成: {fresh}"));
        (fresh, true)
    } else {
        (saved, false)
    };

    match bli_protocol::BiliClient::with_buvid(Some(buvid.clone())) {
        Ok(c) => {
            let _ = GLOBAL_CLIENT.set(c.clone());

            // 游客 buvid 首次生成后激活一次。
            //
            // 注意时序：client() 是在 login::restore() **之前**调用的，
            // 此刻还没有登录态，所以这次激活的一定是游客 buvid，
            // 不会误激活成账号 buvid（账号的激活在 login.rs 里另做）。
            if is_new {
                let c2 = c.clone();
                std::thread::spawn(move || {
                    match crate::block_on(c2.activate_buvid()) {
                        Ok(()) => {
                            crate::mxprobe::log_public("[Buvid] 游客 buvid 激活已发出");
                            settings::set_bool("buvid_activated", true);
                        }
                        Err(e) => {
                            crate::mxprobe::log_public(&format!("[Buvid] 游客激活失败: {e}"));
                        }
                    }
                });
            }

            Some(c)
        }
        Err(e) => {
            eprintln!("[Client] 创建全局 client 失败: {e}");
            None
        }
    }
}

pub fn create_app() -> Result<AppWindow, slint::PlatformError> {
    AppWindow::new()
}

/// 修正 Slint/fontique 在 Android 上的中文字体回退：
///
/// fontique 的 Android 后端解析 /system/etc/fonts.xml 时忽略 `index="2"`，把 `zh-Hans` 的
/// `postScriptName="NotoSansCJKJP-Regular"` 解析到了 ttc index 0 的日文字体（JP），
/// 导致简体中文字形变成日文写法（骨/直/关/汉等字异常），且粗体因字体不匹配失效。
/// 这里把 SansSerif / SystemUi 排在第一位换成 `Noto Sans CJK SC`（思源黑体简中，ttc index=2，
/// 自带 wght 400~900 可变字重），并把所有汉字/中文 locale 的 fallback 显式指向 SC。
#[cfg(target_os = "android")]
pub fn configure_cjk_font() {
    use slint::fontique_011::fontique;
    let mut col = slint::fontique_011::shared_collection();
    let sc_id = col.family_id("Noto Sans CJK SC");
    let Some(sc) = sc_id else {
        crate::mxprobe::log_public("[Font] 未找到 Noto Sans CJK SC 家族，保留默认字体");
        return;
    };

    let old_sans: Vec<_> = col.generic_families(fontique::GenericFamily::SansSerif).collect();
    // 把 SC 放到 SansSerif / SystemUi 最前面：中文直接用 SC，拉丁字形 SC 自带且风格统一、支持 400~900 真实字重
    let mut sans_list = vec![sc];
    for id in old_sans {
        if id != sc && !sans_list.contains(&id) {
            sans_list.push(id);
        }
    }
    col.set_generic_families(fontique::GenericFamily::SansSerif, sans_list.clone().into_iter());
    col.set_generic_families(fontique::GenericFamily::SystemUi, sans_list.into_iter());

    // 覆盖汉字 script fallback（Hani / Hans）与常见中文 locale fallback，防止落回 JP
    let hans_script = fontique::Script::from_bytes(*b"Hans");
    for script in [fontique::Script::from_bytes(*b"Hani"), hans_script] {
        col.set_fallbacks(fontique::FallbackKey::new(script, None), std::iter::once(sc));
    }
    for loc in ["zh", "zh-Hans", "zh-CN", "zh-Hans-CN", "zh-SG"] {
        if let Ok(lang) = fontique::Language::parse(loc) {
            col.set_fallbacks(fontique::FallbackKey::new(hans_script, Some(&lang)), std::iter::once(sc));
        }
    }
    crate::mxprobe::log_public("[Font] 已切换简体中文字体为 Noto Sans CJK SC（含 400~900 可变字重）");
}

/// Java 侧 `com.bli.rs.BliBackBridge.nativeOnBack(Activity)` 回调：执行 App 内返回。
/// 返回 true 表示 App 已消费；false 交给 Java 执行默认退出（moveTaskToBack）。
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_com_bli_rs_BliBackBridge_nativeOnBack(
    _env: jni::JNIEnv,
    _class: jni::objects::JClass,
    _activity: jni::objects::JObject,
) -> jni::sys::jboolean {
    let Some(weak) = login::global_window() else {
        return jni::sys::JNI_FALSE;
    };
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let weak2 = weak.clone();
    let sent = slint::invoke_from_event_loop(move || {
        let res = if let Some(w) = weak2.upgrade() {
            w.invoke_handle_system_back()
        } else {
            false
        };
        let _ = tx.send(res);
    })
    .is_ok();
    if !sent {
        return jni::sys::JNI_FALSE;
    }
    match rx.recv_timeout(std::time::Duration::from_millis(800)) {
        Ok(true) => jni::sys::JNI_TRUE,
        _ => jni::sys::JNI_FALSE,
    }
}

/// Java 侧 `com.bli.rs.BliMediaService.nativeMediaCommand(int, long)` 回调：处理下拉控制栏/蓝牙媒体键命令。
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_com_bli_rs_BliMediaService_nativeMediaCommand(
    _env: jni::JNIEnv,
    _class: jni::objects::JClass,
    action: jni::sys::jint,
    value: jni::sys::jlong,
) {
    crate::media_session::handle_media_command(action as i32, value as i64);
}

/// 应用完整色板：明暗双套 + Monet 覆盖
///
/// Slint 的 global（Theme）无法从 Rust 侧按名字访问 ——
/// include_modules!() 只 re-export 具名 struct/enum，不含 global。
/// 所以走「Slint 侧读窗口属性」的路子：这里把每个色槽写成 AppWindow 的
/// in-out <color> 属性，UI 侧在 apply_palette() 里一次性搬运到 Theme。
pub fn apply_palette(window: &AppWindow) {
    let dark = android_window::is_dark();
    let palette = android_window::fetch_monet();

    // ARGB -> slint::Color
    let argb = |argb: u32| {
        let a = ((argb >> 24) & 0xff) as u8;
        let r = ((argb >> 16) & 0xff) as u8;
        let g = ((argb >> 8) & 0xff) as u8;
        let b = (argb & 0xff) as u8;
        slint::Color::from_argb_u8(if a == 0 { 255 } else { a }, r, g, b)
    };
    // #RRGGBB 字面量 -> Color
    let hex = |v: u32| {
        slint::Color::from_rgb_u8(
            ((v >> 16) & 0xff) as u8,
            ((v >> 8) & 0xff) as u8,
            (v & 0xff) as u8,
        )
    };
    let monet = |name: &str| {
        palette
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, c)| argb(*c))
    };

    // ------------------------------------------------------------------------
    // 亮色板
    // ------------------------------------------------------------------------
    let light = Palette {
        background: hex(0xFFFFFF),
        surface: hex(0xFFFFFF),
        surface_container: hex(0xEFF3FE),      // 极淡的蓝，顶栏与抽屉共用
        surface_container_high: hex(0xE2E9FD), // 抽屉内浮起卡片
        surface_variant: hex(0xEAF0FD),        // 封面占位
        search_bg: hex(0xFFFFFF),              // 搜索栏内部纯白
        on_surface: hex(0x16181D),
        on_surface_variant: hex(0x5F6672),
        outline: hex(0xC7D2E8),                // 卡片描边 / tab 胶囊轮廓
        outline_variant: hex(0xE5EBF7),
        primary: hex(0x426EFE),                // DeepSeek 亮色主色
        on_primary: hex(0xFFFFFF),
        primary_container: hex(0xDCE4FF),
        on_primary_container: hex(0x001A57),
        secondary: hex(0x4A5578),
        secondary_container: hex(0xDBE1F9),
        scrim: hex(0x000000),                  // 由 UI 侧加透明度，见下
        dark: false,
    };

    // ------------------------------------------------------------------------
    // 暗色板
    // ------------------------------------------------------------------------
    let darkp = Palette {
        background: hex(0x000000),             // 纯黑
        surface: hex(0x0E1014),
        surface_container: hex(0x161A22),      // 顶栏与抽屉共用
        surface_container_high: hex(0x1F242E),
        surface_variant: hex(0x232833),
        search_bg: hex(0x1E232D),              // 比顶栏亮一档的凹槽
        on_surface: hex(0xEDF0F5),
        on_surface_variant: hex(0xA8B0BF),
        outline: hex(0x3B4352),
        outline_variant: hex(0x262C36),
        primary: hex(0x507BF2),                // DeepSeek 暗色主色
        on_primary: hex(0xFFFFFF),
        primary_container: hex(0x1E3773),
        on_primary_container: hex(0xDCE4FF),
        secondary: hex(0xB9C3DC),
        secondary_container: hex(0x323C55),
        scrim: hex(0x000000),
        dark: true,
    };

    let mut p = if dark { darkp } else { light };

    // ------------------------------------------------------------------------
    // Monet 覆盖：只覆盖"品牌色槽"，不覆盖 background/surface 的明暗极性。
    // 原因：Monet 的 neutral 色阶虽也跟随壁纸，但直接把 surface 换成
    // neutral1_900 会让"亮色模式 = 白底"这一条被破坏（neutral1_900 是深色）。
    // 保持明暗底色由设计决定，品牌色跟壁纸走 —— 这是 B 站这类内容型
    // 应用的常规做法（内容可读性优先于纯粹的主题一致性）。
    // ------------------------------------------------------------------------
    if !palette.is_empty() {
        if let Some(c) = monet(if dark { "accent1_200" } else { "accent1_700" }) {
            p.primary = c;
        }
        if let Some(c) = monet(if dark { "accent1_100" } else { "accent1_100" }) {
            p.on_primary = if dark { p.on_primary } else { c };
        }
        if let Some(c) = monet("accent1_900") {
            p.primary_container = if dark { c } else { p.primary_container };
        }
        if let Some(c) = monet("accent2_200") {
            p.secondary = if dark { c } else { p.secondary };
        }
    }

    // ------------------------------------------------------------------------
    // 写入窗口属性
    // ------------------------------------------------------------------------
    window.set_pal_background(p.background);
    window.set_pal_surface(p.surface);
    window.set_pal_surface_container(p.surface_container);
    window.set_pal_surface_container_high(p.surface_container_high);
    window.set_pal_surface_variant(p.surface_variant);
    window.set_pal_search_bg(p.search_bg);
    window.set_pal_on_surface(p.on_surface);
    window.set_pal_on_surface_variant(p.on_surface_variant);
    window.set_pal_outline(p.outline);
    window.set_pal_outline_variant(p.outline_variant);
    window.set_pal_primary(p.primary);
    window.set_pal_on_primary(p.on_primary);
    window.set_pal_primary_container(p.primary_container);
    window.set_pal_on_primary_container(p.on_primary_container);
    window.set_pal_secondary(p.secondary);
    window.set_pal_secondary_container(p.secondary_container);
    window.set_pal_scrim(p.scrim);
    window.set_pal_dark(p.dark);

    window.invoke_apply_palette();
}

struct Palette {
    background: slint::Color,
    surface: slint::Color,
    surface_container: slint::Color,
    surface_container_high: slint::Color,
    surface_variant: slint::Color,
    search_bg: slint::Color,
    on_surface: slint::Color,
    on_surface_variant: slint::Color,
    outline: slint::Color,
    outline_variant: slint::Color,
    primary: slint::Color,
    on_primary: slint::Color,
    primary_container: slint::Color,
    on_primary_container: slint::Color,
    secondary: slint::Color,
    secondary_container: slint::Color,
    scrim: slint::Color,
    dark: bool,
}

#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: slint::android::AndroidApp) {
    // 自定义 panic hook：把任何 panic 的完整信息（文件、行号、内容）落盘到 bli.log。
    // 之前 android-activity 的 catch_unwind 只在后台线程打 logcat，且 Activity 被 finish 后很难抓到，
    // 导致「切回前台退回主页并中断播放」的根因一度无从考证。现在所有 panic 100% 留痕。
    static HOOK_INSTALLED: std::sync::Once = std::sync::Once::new();
    HOOK_INSTALLED.call_once(|| {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let msg = info.to_string();
            let loc = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_default();
            crate::mxprobe::log_public(&format!("[PANIC] {msg} @ {loc}"));
            default_hook(info);
        }));
    });

    // 用带事件监听的初始化，才能拿到前后台切换。
    // 注意：Slint 的 Platform 只能在首次创建窗口前初始化；如果本进程是「Activity 重建（二次 android_main）」，
    // 旧的 Slint 窗口与上下文属于旧线程，本函数后面会在新窗口绑定前先处理旧上下文释放。
    // 保存本 Activity 的 AndroidApp：Activity 重建（二次 android_main）时若还有旧播放会话在跑，
    // 需要借它把视频生命周期事件从旧 Activity 切到新 Activity（否则新窗口的 Pause/Resume 永远收不到）。
    player::note_android_app_for_rebuild(app.clone());

    slint::android::init_with_event_listener(app.clone(), |event| {
        use slint::android::android_activity::PollEvent;
        if let PollEvent::Main(ev) = event {
            use slint::android::android_activity::MainEvent;
            let kind: &'static str = match ev {
                MainEvent::Start => "Start",
                MainEvent::Resume { .. } => "Resume",
                MainEvent::Pause => "Pause",
                MainEvent::Stop => "Stop",
                MainEvent::Destroy => "Destroy",
                MainEvent::InitWindow { .. } => "InitWindow",
                MainEvent::TerminateWindow { .. } => "TerminateWindow",
                _ => return,
            };

            crate::mxprobe::log_public(&format!("[Lifecycle] {kind}"));
            if kind == "Destroy" {
                crate::player::on_destroy_event();
            } else {
                crate::player::on_lifecycle(kind);
            }
        }
    })
    .unwrap();

    // 登记 JVM / Activity，用于系统手势排除区
    //
    // 返回 true 表示这是同一进程里的第二次 android_main ——
    // 系统把 Activity 销毁重建了（切后台被回收 / 配置变更 / 从最近任务恢复）。
    // 此时进程级的 static 还带着旧窗口时代的状态，必须复位，
    // 否则会出现「评论区一直加载中」「等待渲染表面超时」这类症状。
    let recreated = android_window::init(app.vm_as_ptr(), app.activity_as_ptr());
    if recreated {
        crate::mxprobe::log_public("[Window] 检测到 Activity 重建（同进程二次进入 android_main）");
        player::reset_for_new_window();
        search::reset_for_new_window();
    }

    // 必须在 EGL surface 创建之前把窗口设为 TRANSLUCENT。
    //
    // 这决定了整个播放架构能不能成立：视频是原生 SurfaceView（z=-2，
    // 在窗口表面下方），只有当窗口表面带 alpha 时视频才看得见；
    // 同时 Slint 那一层保持透明，播放区的浮层控制条 / 亮度音量指示 /
    // 手势反馈才画得出来。
    //
    // android_main 是 Slint 后端开始处理 InitWindow 之前的唯一时机，
    // 所以这句必须放在 create_app() 之前。
    let translucent = android_window::set_translucent_window();
    crate::mxprobe::log_public(&format!("[Window] 设置 TRANSLUCENT -> {translucent}"));
    // 同时登记 AndroidApp 本身：创建 SurfaceView 必须在 Java 主线程，
    // 需要借它的 run_on_java_main_thread。
    android_window::set_android_app(app.clone());

    // 在创建窗口前配好简中字体（shared_collection 共享底层存储，立即生效）
    configure_cjk_font();

    let main_window = create_app().unwrap();

    // Monet 动态取色：从系统 tonal palette 拉取壁纸派生色并灌进 Theme
    apply_palette(&main_window);

    // 注入真实系统状态栏高度与安全留白，避免视频加载侵占顶部状态栏
    let sb_px = android_window::status_bar_height_px();
    let density = android_window::display_density();
    let sb_dp = if density > 0.0 { (sb_px as f32 / density).max(24.0) } else { 24.0 };
    main_window.set_status_bar_height(sb_dp);

    // 左右双边缘排除出系统手势区（单侧 36dp）：注意系统硬性限制排除区只覆盖最外侧 24dp 内的底部 200dp，
    // 其余区域仍会触发系统返回——因此同时必须靠 BliBackBridge 的 OnBackInvokedCallback 接住返回，杜绝退回桌面。
    android_window::set_exclusion(36, true);
    let back_ok = android_window::register_back_bridge();
    crate::mxprobe::log_public(&format!("[Back] 初始注册返回回调桥接: {back_ok}"));

    // 抽屉状态变化时不需要动排除区 —— 抽屉的关闭有显式按钮与遮罩点击。
    // 这里保留回调只是为了让 UI 侧的 drawer_changed 有落点（便于以后加动画/埋点）。
    {
        let weak = main_window.as_weak();
        main_window.on_drawer_changed(move || {
            let _ = weak.upgrade();
        });
    }

    // 视频层不在这里创建。
    // SurfaceView 一旦 VISIBLE 就会盖住 Slint 的 UI（它是后加的 View），
    // 而 INVISIBLE/GONE 又拿不到有效的 Surface。
    // 所以推迟到真正要播放时，通过 run_on_ui_thread 在主线程创建。

    // 点击卡片 → 播放
    {
        let weak = main_window.as_weak();
        let win_for_auto = main_window.as_weak();
        main_window.on_play_video(move |bvid| {
            let bvid = bvid.to_string();
            if let Some(w) = weak.upgrade() {
                // 记录来源页面：从详情内的相关推荐连播时 app_mode 已经是 1，不覆盖来源
                let mode = w.get_app_mode();
                if mode != 1 {
                    w.set_detail_return_mode(if mode == 2 { 2 } else { 0 });
                }
                // 自动播放是用户设置，每次进详情页都读一次当前值
                let auto = win_for_auto.upgrade().map(|u| u.get_auto_play()).unwrap_or(true);
                player::play(w.as_weak(), bvid, auto);
            }
        });
    }

    // 自动播放设置持久化
    {
        let weak = main_window.as_weak();
        main_window.on_auto_play_changed(move |v| {
            settings::set_bool("auto_play", v);
            log::info!("[设置] 自动播放 -> {v}");
            let _ = &weak;
        });
    }

    // 播放设置二级菜单：五个开关的持久化
    //
    // key 用短名（auto_next / loop_single / …），settings.conf 是
    // key=value 纯文本，短名让文件保持可读、手动改也方便。
    {
        let weak = main_window.as_weak();
        main_window.on_setting_changed(move |key, val| {
            let k = key.to_string();
            settings::set_bool(&k, val);
            crate::mxprobe::log_public(&format!("[设置] {k} -> {val}"));

            // 「听视频」要立刻生效：它控制的是视频层可见性，
            // 不是下次起播才起作用的东西。
            if k == "audio_only" {
                if let Some(w) = weak.upgrade() {
                    let _ = w;
                    crate::player::set_audio_only(val);
                }
            }
        });
    }

    // 清晰度选择
    {
        let weak = main_window.as_weak();
        main_window.on_quality_selected(move |idx| {
            if let Some(w) = weak.upgrade() {
                player::set_quality(w.as_weak(), idx);
            }
        });
    }

    // 长按卡片（为点赞三连/快捷操作预留）
    {
        main_window.on_video_long_pressed(move |bvid| {
            let bvid = bvid.to_string();
            log::info!("[手势状态机] 长按卡片触发: {}", bvid);
        });
    }

    // 退出二级详情页
    {
        main_window.on_exit_detail_view(move || {
            player::stop_play();
            // 不再动排除区：它必须全程生效，否则详情页的边缘返回会被系统抢走
        });
    }

    // 播放交互：进度 / 亮度 / 音量 / 播放暂停
    //
    // 参数都是 0.0~1.0 的归一化值，由 UI 侧手势算好后回调进来。
    // 具体落地（MediaCodec seek、WindowManager 亮度、AudioManager 音量）
    // 在 player 模块里实现，这里只负责接线。
    // 全屏：UI 层已经改了几何，但视频是**独立的原生图层**，
    // 必须同步改 SurfaceView 的真实尺寸，否则会"UI 全屏了、视频还在顶部"。
    {
        main_window.on_player_fullscreen_changed(move |fs| {
            player::set_fullscreen(fs);
        });
    }
    {
        main_window.on_player_seek_by(move |secs| {
            player::seek_by(secs);
        });
    }
    {
        main_window.on_player_seek(move |frac| {
            crate::mxprobe::log_public(&format!("[UI] seek -> {frac:.3}"));
            player::seek_to(frac);
        });
    }
    {
        main_window.on_player_brightness(move |v| {
            player::set_brightness(v);
        });
    }
    {
        main_window.on_player_volume(move |v| {
            player::set_volume(v);
        });
    }
    {
        let weak = main_window.as_weak();
        main_window.on_player_toggle_play(move || {
            if let Some(w) = weak.upgrade() {
                player::toggle_play(w.as_weak());
            }
        });
    }

    // 播放失败后点击重试：重新拉起当前 bvid
    {
        let weak = main_window.as_weak();
        main_window.on_retry_play(move || {
            if let Some(w) = weak.upgrade() {
                let bvid = w.get_current_detail().bvid.to_string();
                if !bvid.is_empty() {
                    let auto = w.get_auto_play() || !w.get_awaiting_play();
                    player::play(w.as_weak(), bvid, auto);
                }
            }
        });
    }

    // 点赞
    {
        let weak = main_window.as_weak();
        main_window.on_toggle_like(move || {
            player::toggle_like(weak.clone());
        });
    }

    // 投币
    {
        let weak = main_window.as_weak();
        main_window.on_toggle_coin(move || {
            player::toggle_coin(weak.clone());
        });
    }

    // 收藏
    {
        let weak = main_window.as_weak();
        main_window.on_toggle_fav(move || {
            player::toggle_fav(weak.clone());
        });
    }

    // 诊断日志刷新
    {
        let weak = main_window.as_weak();
        main_window.on_refresh_log(move || {
            let logs = crate::mxprobe::get_recent_logs();
            if let Some(w) = weak.upgrade() {
                w.set_log_text(logs.into());
            }
        });
    }

    // 诊断日志清空
    {
        let weak = main_window.as_weak();
        main_window.on_clear_log(move || {
            crate::mxprobe::clear_logs();
            if let Some(w) = weak.upgrade() {
                w.set_log_text("".into());
            }
        });
    }

    // 读回持久化的播放设置
    main_window.set_auto_play(settings::get_bool("auto_play", true));
    // 这四个是互斥的"播完之后去哪"。读盘时也要保证互斥 ——
    // 旧版本可能把多个都写成 true（那时 UI 没有互斥逻辑），
    // 直接全部照搬会让结束行为进入未定义的分支。
    //
    // 决议顺序按"优先级"来：单个循环 > 播完暂停 > 列表循环 > 自动连播。
    // 全都没开时保持全 false（播完就停在末尾）。
    {
        let ls = settings::get_bool("loop_single", false);
        let pa = settings::get_bool("pause_at_end", false);
        let ll = settings::get_bool("loop_list", false);
        let an = settings::get_bool("auto_next", true);

        let (ls, pa, ll, an) = if ls {
            (true, false, false, false)
        } else if pa {
            (false, true, false, false)
        } else if ll {
            (false, false, true, false)
        } else {
            (false, false, false, an)
        };

        main_window.set_set_loop_single(ls);
        main_window.set_set_pause_at_end(pa);
        main_window.set_set_loop_list(ll);
        main_window.set_set_auto_next(an);
    }
    main_window.set_set_audio_only(settings::get_bool("audio_only", false));
    // 清晰度偏好：重启后要还原上次选的档位
    player::restore_quality_pref();

    // ------------------------------------------------------------------------
    // 登录
    //
    // 一个 BiliClient 贯穿全 App：登录态挂在它身上（见 client.rs:auth），
    // 换登录态时 set_auth 会同时清掉 WBI 密钥缓存 —— 游客的 key
    // 拿去签登录态请求会被判 -352。
    // ------------------------------------------------------------------------
    let login_client = client();

    // 登记全局窗口弱引用：后台线程（登录轮询、评论回填）要用它写 UI
    login::set_window(main_window.as_weak());
    // Activity 重建保活场景：若全局还有正在播放的会话，立即把新窗口切回详情页并恢复数据/进度轮询
    player::attach_detail_to_window(&main_window);

    if let Some(client) = login_client.clone() {
        // 从磁盘恢复登录态，并异步校验是否还活着
        login::restore(client.clone());

        // 点「登录」：申请二维码 + 开始轮询
        {
            let weak = main_window.as_weak();
            let c = client.clone();
            main_window.on_request_login(move || {
                if let Some(w) = weak.upgrade() {
                    w.set_show_login(true);
                    // 先取消上一轮再开新的。
                    // 不取消的话，用户点「刷新」会被 start() 里的
                    // "已经在轮询中" 拦掉，二维码永远不刷新 ——
                    // 实测就踩过：第一次网络抖动卡住后，刷新彻底失效。
                    login::cancel();
                    login::start(&w, c.clone());
                }
            });
        }

        // 关掉登录面板：停掉轮询，别在后台空转
        main_window.on_cancel_login(move || {
            login::cancel();
        });

        // 退出登录
        {
            let weak = main_window.as_weak();
            let c = client.clone();
            main_window.on_do_logout(move || {
                if let Some(w) = weak.upgrade() {
                    login::logout(&w, c.clone());
                }
            });
        }

        // 发评论
        {
            let weak = main_window.as_weak();
            let c = client.clone();
            main_window.on_comment_submit(move || {
                let Some(w) = weak.upgrade() else { return };
                let text = w.get_comment_text().to_string();
                if text.trim().is_empty() {
                    return;
                }
                let aid = player::current_aid();
                let bvid = player::current_bvid();
                let target = w.get_reply_target().to_string();
                let (root, parent) = if target.is_empty() {
                    (0, 0)
                } else {
                    // 直接用评论行携带的 64 位 rpid（不再按昵称反查，昵称会重名且 rpid 超 i32）
                    let parsed = w.get_reply_target_rpid().trim().parse::<u64>().unwrap_or(0);
                    if parsed == 0 {
                        w.set_comment_status("回复目标已失效（评论列表已刷新），请重新点「回复」".into());
                        return;
                    }
                    (parsed, parsed)
                };
                login::post_comment(&w, c.clone(), aid, bvid, text, root, parent);
            });
        }

        // 取消「回复 @某人」模式
        {
            let weak = main_window.as_weak();
            main_window.on_comment_reply_cancel(move || {
                if let Some(w) = weak.upgrade() {
                    w.set_reply_target("".into());
                    w.set_reply_target_rpid("".into());
                    w.set_comment_status("".into());
                }
            });
        }

        // 加载更多评论（滑到底部触发）
        {
            let c = client.clone();
            main_window.on_load_more_comments(move || {
                player::load_more_comments(c.clone());
            });
        }

        // 切换评论排序
        {
            let c = client.clone();
            main_window.on_change_comment_sort(move |mode| {
                player::set_comment_sort(c.clone(), mode);
            });
        }

        // 评论加载失败后点击重试
        {
            let c = client.clone();
            main_window.on_retry_comments(move || {
                crate::mxprobe::log_public("[Comment] 用户点击重试");
                player::reload_comments(c.clone(), player::current_bvid());
            });
        }
    }



    // 首屏推荐流：真实数据。
    // fresh_idx=0 表示首次进入（语义见 bli_protocol::recommend）。
    feed::load_feed(main_window.as_weak(), 0);

    // 下拉刷新：拉一批新推荐插到列表顶部，**不清空现有列表**
    {
        let weak = main_window.as_weak();
        main_window.on_refresh_feed(move || {
            if let Some(w) = weak.upgrade() {
                feed::refresh_feed(w.as_weak());
            }
        });
    }

    // 滚动到底部：加载下一页
    {
        let weak = main_window.as_weak();
        main_window.on_load_more(move || {
            if let Some(w) = weak.upgrade() {
                feed::load_more(w.as_weak());
            }
        });
    }

    // 封面加载由 feed 模块在拿到数据后按批驱动，这里无需额外初始化

    // ------------------------------------------------------------------------
    // 搜索（顶栏搜索框 → 搜索页 app_mode = 2）
    // ------------------------------------------------------------------------
    {
        let weak = main_window.as_weak();
        main_window.on_open_search(move || {
            search::open_search(weak.clone());
        });
    }
    {
        let weak = main_window.as_weak();
        main_window.on_exit_search_view(move || {
            search::exit_search(weak.clone());
        });
    }
    {
        let weak = main_window.as_weak();
        main_window.on_search_text_edited(move |t| {
            search::on_text_changed(weak.clone(), t.to_string());
        });
    }
    {
        let weak = main_window.as_weak();
        main_window.on_search_submit(move |kw, tab| {
            search::submit(weak.clone(), kw.to_string(), tab);
        });
    }
    {
        let weak = main_window.as_weak();
        main_window.on_search_tab_changed(move |tab| {
            search::change_tab(weak.clone(), tab);
        });
    }
    {
        let weak = main_window.as_weak();
        main_window.on_search_filter_changed(move |o, d, t| {
            search::change_filter(weak.clone(), o, d, t);
        });
    }
    {
        let weak = main_window.as_weak();
        main_window.on_search_load_more(move || {
            search::load_more(weak.clone());
        });
    }
    {
        let weak = main_window.as_weak();
        main_window.on_search_clear_history(move || {
            search::clear_history(weak.clone());
        });
    }
    {
        let weak = main_window.as_weak();
        main_window.on_search_remove_history(move |kw| {
            search::remove_history_item(weak.clone(), kw.to_string());
        });
    }
    // 提前启动搜索页封面/头像回填 Timer（绑定 UI 线程事件循环）
    search::ensure_image_pump();

    // 事件循环保护：
    // 只有用户在首页主动按系统返回键（CloseRequested）时，Activity 才会收到 Destroy 正常结束。
    // 若因 Surface 瞬态失效等导致 run() 返回 Err、或收到非主动退出的退出信号，绝不让 android_main 直接返回
    // —— 因为 android-activity 在 android_main 返回时会无条件调 ANativeActivity_finish() 杀掉当前 Activity！
    if let Err(e) = main_window.show() {
        crate::mxprobe::log_public(&format!("[Window] 初始 show() 失败: {e}"));
    }
    let mut quick_retries: u32 = 0;
    loop {
        let t0 = std::time::Instant::now();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(slint::run_event_loop));
        let ran_for = t0.elapsed();
        match res {
            Ok(Ok(())) => {
                let destroy_flag = player::take_window_destroy_flag();
                let has_live_session = player::has_live_session();
                if destroy_flag || !has_live_session {
                    crate::mxprobe::log_public(&format!(
                        "[Window] 事件循环结束（destroy={destroy_flag}, live_session={has_live_session}），正常返回"
                    ));
                    break;
                }
                if ran_for < Duration::from_millis(100) {
                    // 秒退多半来自队列里残留的旧 Event::Quit：不 sleep，下一轮 poll 即会把残留 Quit 消费干净
                    quick_retries += 1;
                    if quick_retries <= 8 {
                        continue;
                    }
                }
                crate::mxprobe::log_public(
                    "[Window] 事件循环意外退出（未收到 Destroy 且仍有播放会话），不 finish Activity，尝试恢复",
                );
            }
            Ok(Err(e)) => {
                crate::mxprobe::log_public(&format!("[Window] run_event_loop() 返回 Err({e})，不退出 android_main，稍后重拉"));
            }
            Err(_) => {
                crate::mxprobe::log_public("[Window] run_event_loop() 发生 panic（已记录详情），稍后重拉事件循环");
            }
        }
        quick_retries = 0;
        std::thread::sleep(Duration::from_millis(1200));
        for _ in 0..30 {
            if !player::is_in_background() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        let _ = android_window::set_translucent_window();
        let _ = main_window.show();
    }
}
