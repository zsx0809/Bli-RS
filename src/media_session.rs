// ==============================================================================
// 下拉控制栏媒体会话桥接（Android MediaSession + BliMediaService）
//
// 职责：
//   1. 把当前播放的标题、UP 主、时长、封面 JPEG、进度、播放/暂停状态同步给 Java 侧的
//      MediaSession 和前台服务通知，让下拉控制栏出现标准播放器卡片。
//   2. 接收下拉栏/蓝牙耳机/锁屏发来的命令（播放暂停、上一集、下一集、拖动进度、关闭），
//      转交 player 模块执行（支持后台纯音频环境下的操作）。
// ==============================================================================

use std::sync::Mutex;

#[cfg(target_os = "android")]
use std::sync::atomic::{AtomicU64, Ordering};

/// 当前视频的媒体元数据（标题、UP 主、封面 URL、bvid），避免后台线程触碰非 Send 的 Slint UI 属性。
struct MediaMeta {
    bvid: String,
    title: String,
    author: String,
    pic: String,
}

static META: Mutex<Option<MediaMeta>> = Mutex::new(None);
static ART_CACHE: Mutex<(String, Vec<u8>)> = Mutex::new((String::new(), Vec::new()));

/// 通知权限只在每次冷启动首次起播时主动申请一次，避免切集反复弹权限框。
static PERM_REQUESTED: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "android")]
fn find_media_class(env: &mut jni::JNIEnv) -> Option<jni::objects::JClass<'static>> {
    static CLS: std::sync::OnceLock<jni::objects::GlobalRef> = std::sync::OnceLock::new();
    if let Some(g) = CLS.get() {
        return Some(unsafe { jni::objects::JClass::from_raw(g.as_raw()) });
    }
    if let Ok(jcls) = env.find_class("com/bli/rs/BliMediaService") {
        let g = env.new_global_ref(jcls).ok()?;
        let raw = g.as_raw();
        let _ = CLS.set(g);
        return Some(unsafe { jni::objects::JClass::from_raw(raw) });
    }
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }

    // 兜底：走 Activity ClassLoader
    let activity = crate::android_window::activity_object()?;
    let loader = env
        .call_method(&activity, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])
        .and_then(|v| v.l())
        .ok()?;
    if loader.is_null() {
        return None;
    }
    let name = env.new_string("com.bli.rs.BliMediaService").ok()?;
    let jcls = env
        .call_method(
            &loader,
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[jni::objects::JValue::Object(&name.into())],
        )
        .and_then(|v| v.l())
        .ok()?;
    if jcls.is_null() || env.exception_check().unwrap_or(false) {
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        return None;
    }
    let g = env.new_global_ref(jcls).ok()?;
    let raw = g.as_raw();
    let _ = CLS.set(g);
    Some(unsafe { jni::objects::JClass::from_raw(raw) })
}

#[cfg(target_os = "android")]
fn push_to_java(
    title: &str,
    author: &str,
    duration_ms: i64,
    pos_ms: i64,
    playing: bool,
    art: Option<&[u8]>,
) {
    let Some(vm) = crate::android_window::java_vm() else { return };
    let Ok(mut env) = vm.attach_current_thread() else { return };
    let Some(cls) = find_media_class(&mut env) else { return };

    let jtitle = env.new_string(title).unwrap_or_else(|_| env.new_string("Bli-RS").unwrap());
    let jauthor = env.new_string(author).unwrap_or_else(|_| env.new_string("").unwrap());
    let byte_array: jni::objects::JObject = match art {
        Some(bytes) if !bytes.is_empty() => {
            match env.byte_array_from_slice(bytes) {
                Ok(arr) => arr.into(),
                Err(_) => jni::objects::JObject::null(),
            }
        }
        _ => jni::objects::JObject::null(),
    };

    let r = env.call_static_method(
        cls,
        "updatePlayback",
        "(Ljava/lang/String;Ljava/lang/String;JJZ[B)V",
        &[
            jni::objects::JValue::Object(&jtitle.into()),
            jni::objects::JValue::Object(&jauthor.into()),
            jni::objects::JValue::Long(duration_ms),
            jni::objects::JValue::Long(pos_ms),
            jni::objects::JValue::Bool(if playing { 1 } else { 0 }),
            jni::objects::JValue::Object(&byte_array),
        ],
    );
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
    if let Err(e) = r {
        crate::mxprobe::log_public(&format!("[Media] 推送 MediaSession 失败: {e}"));
    }
}

#[cfg(not(target_os = "android"))]
fn push_to_java(
    _title: &str,
    _author: &str,
    _duration_ms: i64,
    _pos_ms: i64,
    _playing: bool,
    _art: Option<&[u8]>,
) {
}

/// 立即按当前已知状态推送一次（封面下载完成、切视频元数据就绪、切集开始等时机调用）。
pub fn publish_now(pos_us: i64, playing: bool) {
    let (title, author, bvid) = {
        let g = META.lock().ok();
        match g.and_then(|m| m.as_ref().map(|m| (m.title.clone(), m.author.clone(), m.bvid.clone()))) {
            Some(t) => t,
            None => return,
        }
    };
    if bvid.is_empty() {
        return;
    }

    #[cfg(target_os = "android")]
    if PERM_REQUESTED.fetch_add(1, Ordering::Relaxed) == 0 {
        crate::android_window::ensure_notification_permission();
    }

    let dur_us = crate::player::duration_us_current();
    let dur_ms = (dur_us.max(0) / 1000).max(0);
    let pos_ms = (pos_us.max(0) / 1000).min(if dur_ms > 0 { dur_ms } else { i64::MAX / 2 });

    let art_bytes = ART_CACHE
        .lock()
        .ok()
        .and_then(|g| if g.0 == bvid { Some(g.1.clone()) } else { None });

    push_to_java(&title, &author, dur_ms, pos_ms, playing, art_bytes.as_deref());
}

/// 播放开始时登记/更新当前视频的标题、UP 主、封面 URL，并异步拉封面图。
pub fn set_metadata(bvid: String, title: String, author: String, pic: String) {
    let title_clean = if title.trim().is_empty() || title.contains("正在获取") {
        format!("BV{bvid}")
    } else {
        title
    };
    let author_clean = if author.is_empty() {
        "bilibili".to_string()
    } else {
        author
    };
    if let Ok(mut g) = META.lock() {
        *g = Some(MediaMeta {
            bvid: bvid.clone(),
            title: title_clean,
            author: author_clean,
            pic: pic.clone(),
        });
    }

    if pic.is_empty() {
        publish_now(crate::player::position_us_current(), crate::player::is_currently_paused().map(|p| !p).unwrap_or(true));
        return;
    }

    let bvid_for_art = bvid.clone();
    std::thread::spawn(move || {
        // 复用播放器自带的图片下载（自带 referer 头与缩略图缩放，避免 B 站 403）
        let url = crate::cover::thumbnail_url(&pic);
        let jpeg_bytes = fetch_jpeg_from_thumb(&url);
        if let Some(bytes) = jpeg_bytes {
            if let Ok(mut c) = ART_CACHE.lock() {
                *c = (bvid_for_art.clone(), bytes);
            }
            // 确认仍是当前视频再推，避免慢图覆盖新视频封面
            let still_current = META
                .lock()
                .ok()
                .and_then(|m| m.as_ref().map(|m| m.bvid == bvid_for_art))
                .unwrap_or(false);
            if still_current {
                let pos = crate::player::position_us_current();
                let playing = !crate::player::is_currently_paused().unwrap_or(false);
                publish_now(pos, playing);
            }
        }
    });
}

/// 拉取缩略图原始字节并用 `image` 解码重编码为标准 JPEG（系统 MediaMetadata 不保证能直接解 B 站的 webp）。
fn fetch_jpeg_from_thumb(thumb_url: &str) -> Option<Vec<u8>> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .ok()?;
    let resp = crate::block_on(async {
        client
            .get(thumb_url)
            .header("referer", "https://www.bilibili.com")
            .header("user-agent", crate::cover::UA)
            .send()
            .await
    })
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = crate::block_on(async { resp.bytes().await }).ok()?;
    let img = image::load_from_memory(&bytes).ok()?;
    let mut rgb_img = image::RgbImage::new(img.width(), img.height());
    let rgba = img.to_rgba8();
    for (x, y, p) in rgba.enumerate_pixels() {
        rgb_img.put_pixel(x, y, image::Rgb([p[0], p[1], p[2]]));
    }
    let mut out = std::io::Cursor::new(Vec::new());
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80);
    // write_image 是 ImageEncoder trait 的方法，为避免额外 trait 导入，直接用 DynamicImage 写 buffer
    let _ = encoder;
    let mut cursor = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(rgb_img)
        .write_to(&mut cursor, image::ImageFormat::Jpeg)
        .ok()?;
    Some(cursor.into_inner())
}

/// 播放/暂停/进度同步（节流由调用方控制，这里仅读取必要状态）。
pub fn sync_progress(pos_us: i64, playing: bool) {
    let has_meta = META.lock().map(|m| m.is_some()).unwrap_or(false);
    if has_meta {
        publish_now(pos_us, playing);
    }
}

/// 停止播放并撤下下拉栏播放器卡片（前台服务随之退出）。
pub fn clear_media_session() {
    if let Ok(mut g) = META.lock() {
        *g = None;
    }
    #[cfg(target_os = "android")]
    {
        if let Some(vm) = crate::android_window::java_vm() {
            if let Ok(mut env) = vm.attach_current_thread() {
                if let Some(cls) = find_media_class(&mut env) {
                    let _ = env.call_static_method(cls, "clearPlayback", "()V", &[]);
                    if env.exception_check().unwrap_or(false) {
                        let _ = env.exception_clear();
                    }
                }
            }
        }
    }
}

/// 切集瞬间先把卡片切到新 bvid（进度清零），避免从旧视频残留位置起跳；真实标题/封面由详情接口返回后补齐。
pub fn reset_for_bvid(bvid: &str) {
    if let Ok(mut g) = META.lock() {
        *g = Some(MediaMeta {
            bvid: bvid.to_string(),
            title: format!("BV{bvid}"),
            author: "bilibili".to_string(),
            pic: String::new(),
        });
    }
    publish_now(0, true);
}

/// 无上一集可退时回到片头。
pub fn seek_to_start_hint() {
    crate::player::seek_to_ms(0);
}

/// Java nativeMediaCommand 入口。action 定义与 BliMediaService.java 保持一致。
pub fn handle_media_command(action: i32, value: i64) {
    crate::mxprobe::log_public(&format!("[Media] 收到媒体控制命令 action={action} value={value}"));
    match action {
        1 => crate::player::media_toggle_play(),
        2 => crate::player::media_skip_next(),
        3 => crate::player::media_skip_prev(),
        4 => crate::player::seek_to_ms(value.max(0)),
        5 => crate::player::media_close(),
        6 => crate::player::seek_by(-10.0),
        7 => crate::player::seek_by(10.0),
        8 => crate::player::media_pause_only(),
        9 => crate::player::media_play_only(),
        _ => {}
    }
}
