// ==============================================================================
// 视频解码器 (MediaCodec + AMediaExtractor 流式数据源)
//
// 关键修复点（对照真机日志与 AOSP 源码）：
//   1. AMediaExtractor_setDataSourceCustom 不接管外层 AMediaDataSource 指针，也不保证
//      失败分支触发 close 回调 —— 统一用 DataSourceGuard RAII 持有 SourceCtx，
//      调用 setDataSourceCustom 后立即释放外层包装结构，绝无泄漏与二次释放。
//   2. Surface(ANativeWindow) 用 RAII 引用计数包装，持有到 codec.stop() 之后，
//      绝不出现 NativeWindow::from_ptr 提前 release 导致后续帧写入失效窗口。
//   3. 只有「文件已下载完成(finished) 且 getSampleTime < 0」才认为真正片尾；
//      网络卡顿 / 下载中断时 readSampleData 返回 -1 绝不伪造 EOS 提前连播。
//   4. 暂停时也能处理 seek（先执行 seek，再暂停），暂停拖进度条立即生效。
//   5. 播到 EOS 后解码线程**驻留等待**而非直接退出：用户拖进度条回看或点播放键重播时
//      能重新 seek 并重启 MediaCodec 继续播，解决「播完后点播放键图标变了画面不动」。
// ==============================================================================

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;

#[allow(dead_code)]
pub mod raw_extractor {
    use std::os::raw::{c_char, c_int};

    #[repr(C)]
    pub struct AMediaExtractor {
        _p: [u8; 0],
    }
    #[repr(C)]
    pub struct AMediaFormat {
        _p: [u8; 0],
    }

    #[link(name = "mediandk")]
    extern "C" {
        pub fn AMediaExtractor_new() -> *mut AMediaExtractor;
        pub fn AMediaExtractor_delete(e: *mut AMediaExtractor) -> c_int;
        pub fn AMediaExtractor_setDataSourceFd(
            e: *mut AMediaExtractor,
            fd: c_int,
            offset: u64,
            length: u64,
        ) -> c_int;
        pub fn AMediaExtractor_setDataSourceCustom(
            e: *mut AMediaExtractor,
            ds: *mut ndk_sys::AMediaDataSource,
        ) -> c_int;
        pub fn AMediaExtractor_getTrackCount(e: *mut AMediaExtractor) -> usize;
        pub fn AMediaExtractor_getTrackFormat(
            e: *mut AMediaExtractor,
            idx: usize,
        ) -> *mut AMediaFormat;
        pub fn AMediaExtractor_selectTrack(e: *mut AMediaExtractor, idx: usize) -> c_int;
        pub fn AMediaExtractor_seekTo(e: *mut AMediaExtractor, time: i64, mode: c_int) -> c_int;
        pub fn AMediaExtractor_readSampleData(
            e: *mut AMediaExtractor,
            buf: *mut u8,
            cap: usize,
        ) -> isize;
        pub fn AMediaExtractor_getSampleTime(e: *mut AMediaExtractor) -> i64;
        pub fn AMediaExtractor_getSampleTrackIndex(e: *mut AMediaExtractor) -> c_int;
        pub fn AMediaExtractor_advance(e: *mut AMediaExtractor) -> c_int;

        pub fn AMediaFormat_delete(f: *mut AMediaFormat) -> c_int;
        pub fn AMediaFormat_toString(f: *mut AMediaFormat) -> *const c_char;
    }
}

pub use raw_extractor::AMediaExtractor;

/// RAII 包装 ANativeWindow（来自 ANativeWindow_fromSurface 或 clone_from_ptr）。
/// 析构时调用 ANativeWindow_release，并在 codec.stop() 之后才 drop。
pub struct NativeWindowRef {
    raw: *mut std::ffi::c_void,
}

unsafe impl Send for NativeWindowRef {}

impl NativeWindowRef {
    /// 接管一个引用计数 +1 的裸指针（ANativeWindow_fromSurface 的返回值）
    ///
    /// # Safety
    /// 调用者必须保证 `raw` 是有效且引用计数已 +1 的 ANativeWindow 指针。
    pub unsafe fn from_acquired(raw: *mut std::ffi::c_void) -> Option<Self> {
        if raw.is_null() {
            None
        } else {
            Some(Self { raw })
        }
    }

    pub fn as_ptr(&self) -> *mut std::ffi::c_void {
        self.raw
    }

    pub fn as_nonnull(&self) -> Option<std::ptr::NonNull<ndk_sys::ANativeWindow>> {
        std::ptr::NonNull::new(self.raw as *mut ndk_sys::ANativeWindow)
    }
}

impl Drop for NativeWindowRef {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                ndk_sys::ANativeWindow_release(self.raw as *mut ndk_sys::ANativeWindow);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

pub struct Controls {
    paused: AtomicBool,
    seek_target_us: Mutex<Option<i64>>,
    seek_serial: AtomicU64,
    last_pts_us: AtomicI64,
    ended: AtomicBool,
    pub duration_us: AtomicI64,
}

impl Default for Controls {
    fn default() -> Self {
        Self {
            paused: AtomicBool::new(false),
            seek_target_us: Mutex::new(None),
            seek_serial: AtomicU64::new(0),
            last_pts_us: AtomicI64::new(-1),
            ended: AtomicBool::new(false),
            duration_us: AtomicI64::new(0),
        }
    }
}

impl Controls {
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }
    pub fn last_pts_us(&self) -> i64 {
        self.last_pts_us.load(Ordering::Relaxed)
    }
    pub fn request_seek(&self, pts_us: i64) {
        if let Ok(mut t) = self.seek_target_us.lock() {
            *t = Some(pts_us.max(0));
        }
        self.ended.store(false, Ordering::SeqCst);
        self.seek_serial.fetch_add(1, Ordering::SeqCst);
        self.last_pts_us.store(pts_us.max(0), Ordering::Relaxed);
    }
    pub fn has_ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }
    fn has_pending_seek(&self) -> bool {
        self.seek_target_us.lock().map(|t| t.is_some()).unwrap_or(false)
    }
    pub fn seek_serial(&self) -> u64 {
        self.seek_serial.load(Ordering::Relaxed)
    }
    fn mark_ended(&self) {
        self.ended.store(true, Ordering::SeqCst);
    }
    fn take_seek(&self) -> Option<i64> {
        self.seek_target_us.lock().ok().and_then(|mut t| t.take())
    }
}

pub struct VideoDecoder {
    stop: Arc<AtomicBool>,
    read_stop: Arc<AtomicBool>,
    buffer: std::sync::Arc<crate::stream_source::SharedBuffer>,
    pub controls: Arc<Controls>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl VideoDecoder {
    pub fn start(
        buffer: std::sync::Arc<crate::stream_source::SharedBuffer>,
        clock: Option<std::sync::Arc<crate::audio_out::PlayClock>>,
        surface: NativeWindowRef,
        on_first_frame: impl FnOnce() + Send + 'static,
        on_error: impl Fn(String) + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let read_stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = stop.clone();
        let read_stop_for_thread = read_stop.clone();
        let controls = Arc::new(Controls::default());
        let controls_for_thread = controls.clone();
        let buffer_for_thread = buffer.clone();

        let handle = std::thread::spawn(move || {
            if let Err(e) = decode_loop(
                surface,
                buffer_for_thread,
                clock,
                on_first_frame,
                &stop_for_thread,
                read_stop_for_thread,
                &controls_for_thread,
            ) {
                on_error(e);
            }
        });

        Self {
            stop,
            read_stop,
            buffer,
            controls,
            handle: Some(handle),
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.read_stop.store(true, Ordering::Relaxed);
        self.buffer.notify_all();
        if let Some(h) = self.handle.take() {
            std::thread::spawn(move || {
                let _ = h.join();
            });
        }
    }
}

/// 获取当前有效的 ANativeWindow（引用计数 +1，由 RAII 管理）。
fn acquire_surface_now() -> Option<NativeWindowRef> {
    crate::video_surface::acquire_native_window()
}

/// 配置并启动一个新的 MediaCodec 实例（在 stop/flush 后重配也可复用）。
unsafe fn build_and_configure_codec(
    mime: &str,
    format: &MediaFormat,
    surface: &NativeWindowRef,
) -> Result<MediaCodec, String> {
    let mut last_err = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(120));
        }
        let Some(fresh_codec) = MediaCodec::from_decoder_type(mime) else {
            last_err = format!("找不到 {mime} 解码器");
            continue;
        };
        // 先持有 RAII 引用，保证 configure 期间 NativeWindow 始终存活，绝不从临时值借裸指针
        let held_fresh: Option<NativeWindowRef> = if attempt > 0 { acquire_surface_now() } else { None };
        let target = held_fresh
            .as_ref()
            .and_then(|w| w.as_nonnull())
            .or_else(|| surface.as_nonnull());
        if let Some(nn) = target {
            // 注意：这里必须让 NativeWindow 在 configure 成功期间存活，且释放多出来的引用。
            // clone_from_ptr 会为 NativeWindow 自己 acquire 一份，drop 时 release 掉，
            // 完全不会动到我们 RAII 持有的主 surface 引用。
            let win = ndk::native_window::NativeWindow::clone_from_ptr(nn);
            match fresh_codec.configure(format, Some(&win), MediaCodecDirection::Decoder) {
                Ok(_) => {
                    crate::mxprobe::log_public(&format!(
                        "[Decoder] configure 成功 (attempt={attempt})"
                    ));
                    return Ok(fresh_codec);
                }
                Err(e) => {
                    crate::mxprobe::log_public(&format!(
                        "[Decoder] configure 尝试 {attempt} 失败: {e:?}"
                    ));
                    last_err = format!("{e:?}");
                }
            }
        } else {
            last_err = "Surface 句柄为空".into();
        }
    }
    Err(format!("configure 失败: {last_err}"))
}

fn decode_loop(
    initial_surface: NativeWindowRef,
    buffer: std::sync::Arc<crate::stream_source::SharedBuffer>,
    clock: Option<std::sync::Arc<crate::audio_out::PlayClock>>,
    on_first_frame: impl FnOnce(),
    stop: &AtomicBool,
    read_stop: Arc<AtomicBool>,
    controls: &Controls,
) -> Result<(), String> {
    unsafe {
        let ex = raw_extractor::AMediaExtractor_new();
        if ex.is_null() {
            return Err("AMediaExtractor_new 失败".into());
        }

        let mut ds_guard = match crate::stream_source::create_data_source(
            buffer.clone(),
            Some(read_stop),
        ) {
            Some(g) => g,
            None => {
                raw_extractor::AMediaExtractor_delete(ex);
                return Err("创建 AMediaDataSource 失败".into());
            }
        };

        let r = raw_extractor::AMediaExtractor_setDataSourceCustom(ex, ds_guard.as_ptr());
        // 无论成功失败，外层 AMediaDataSource 包装结构都可以立即释放（回调与 userdata 已拷贝），
        // SourceCtx 由 ds_guard 继续持有到解码循环结束，绝不会泄漏。
        ds_guard.release_outer();

        if r != 0 {
            raw_extractor::AMediaExtractor_delete(ex);
            drop(ds_guard);
            return Err(format!("setDataSourceCustom 失败: {r}"));
        }

        let tracks = raw_extractor::AMediaExtractor_getTrackCount(ex);
        if tracks == 0 {
            raw_extractor::AMediaExtractor_delete(ex);
            drop(ds_guard);
            return Err("文件里没有轨道".into());
        }

        let mut video_idx = None;
        let mut format = MediaFormat::new();

        for i in 0..tracks {
            let fmt = raw_extractor::AMediaExtractor_getTrackFormat(ex, i);
            if fmt.is_null() {
                continue;
            }
            let s = raw_extractor::AMediaFormat_toString(fmt);
            let desc = if s.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(s).to_string_lossy().to_string()
            };

            if desc.contains("video/") {
                video_idx = Some(i);
                if let Some(nn) = std::ptr::NonNull::new(fmt as *mut ndk_sys::AMediaFormat) {
                    format = MediaFormat::from_ptr(nn);
                }
                break;
            }
            raw_extractor::AMediaFormat_delete(fmt);
        }

        let Some(vidx) = video_idx else {
            raw_extractor::AMediaExtractor_delete(ex);
            drop(ds_guard);
            return Err("没有找到视频轨".into());
        };

        raw_extractor::AMediaExtractor_selectTrack(ex, vidx);

        let mime = format
            .str("mime")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "video/avc".into());

        let mut surface_ref = initial_surface;
        let mut codec = match build_and_configure_codec(&mime, &format, &surface_ref) {
            Ok(c) => c,
            Err(e) => {
                raw_extractor::AMediaExtractor_delete(ex);
                drop(ds_guard);
                return Err(e);
            }
        };

        if let Err(e) = codec.start() {
            raw_extractor::AMediaExtractor_delete(ex);
            drop(ds_guard);
            return Err(format!("start 失败: {e:?}"));
        }

        // 解码循环状态
        let mut input_done = false;
        let mut eos_rendered = false;
        let mut seeking_flush_needed = false;

        let mut first_frame_sent = false;
        let mut on_first_frame = Some(on_first_frame);
        let mut seek_drop_until_us: Option<i64> = None;
        let mut avsync_tick: u32 = 0;
        let mut last_seek_serial = controls.seek_serial.load(Ordering::SeqCst);
        let mut pending_seek: Option<(i64, Instant, Instant, u32)> = None;
        // 预读暂存区：未从文件读到完整 sample 前绝不触碰 codec 输入槽，避免塞 0 字节假帧扰乱解码器队列
        let mut sample_buf: Vec<u8> = vec![0u8; 2 * 1024 * 1024];
        let mut pending_sample: Option<(usize, i64)> = None;
        let mut avsync_stat_cnt: u32 = 0;
        let mut stat_sec_at = Instant::now();
        let mut stat_in: u32 = 0;
        let mut stat_out: u32 = 0;
        let mut stat_render: u32 = 0;
        let mut stat_drop: u32 = 0;
        let mut stat_pending = 0usize;
        // 暂停期间执行了 seek：标记需要解码并送显一帧目标画面后继续保持暂停
        let mut paused_seek_preview_pending = false;
        // 视频主时钟节拍器锚点：(当前基准视频 PTS us, 该帧应显示的单调时钟 ns)
        let mut v_base_pts_us: Option<i64> = None;
        let mut v_base_mono_ns: Option<i64> = None;
        // 回前台「视频追音频」连续对齐计数：连续落在容差内则切回前台「音频追视频」
        let mut fg_aligned_rounds: u32 = 0;

        // 用于在 EOS 驻留 / 暂停期间响应停止与 seek 的小睡眠
        while !stop.load(Ordering::Relaxed) {
            // ---- 0. 每 10 秒统计心跳：输入/输出/送显/丢帧吞吐与音画时钟位置 ----
            if stat_sec_at.elapsed() >= Duration::from_secs(10) {
                let audio_now = clock
                    .as_ref()
                    .filter(|c| !c.is_dead() && !c.is_paused())
                    .map(|c| c.true_audio_pos_us())
                    .unwrap_or(-1);
                let last_pts = controls.last_pts_us.load(Ordering::Relaxed);
                crate::mxprobe::log_public(&format!(
                    "[AVStat] 近10s 喂入={} 送显={} 丢弃={} audio_pos={}ms v_pts={}ms",
                    stat_in, stat_render, stat_drop, audio_now / 1000, last_pts / 1000
                ));
                stat_sec_at = Instant::now();
                stat_in = 0;
                stat_out = 0;
                stat_render = 0;
                stat_drop = 0;
                stat_pending = 0;
            }

            // ---- 1. seek 优先于暂停处理（含未完成目标区的自动重试）----
            let mut target_seek = controls.take_seek();
            if target_seek.is_none() {
                if let Some((target, first_at, last_try, cnt)) = pending_seek {
                    if first_at.elapsed() > Duration::from_secs(18) || cnt >= 35 {
                        crate::mxprobe::log_public(&format!(
                            "[Seek] video seekTo({target}us) 等待数据定位 18s 未果，放弃"
                        ));
                        pending_seek = None;
                    } else if last_try.elapsed() >= Duration::from_millis(700) {
                        target_seek = Some(target);
                        pending_seek = Some((target, first_at, Instant::now(), cnt + 1));
                    }
                }
            }

            if let Some(target_us) = target_seek {
                // 通知数据源当前有 seek 发生，立即唤醒阻塞在旧偏移 readAt 的读取。
                // 注意：priority_offset 的单位是「文件字节偏移」，不能填微秒时间戳（曾把 target_us 写进去，
                // 导致 73s 的 seek 把下载器指到 73MB 字节处白下，而真实字节偏移在 300MB 处无人拉）。
                // 真实字节偏移由随后的 extractor seekTo → ds_read_at(off) 精确上报并触发安全让位。
                buffer.bump_seek_gen();
                // 若在暂停态预览，不标记为 ended
                const SEEK_TO_PREVIOUS_SYNC: i32 = 0;
                const SEEK_TO_CLOSEST_SYNC: i32 = 2;
                let mut r = raw_extractor::AMediaExtractor_seekTo(ex, target_us, SEEK_TO_PREVIOUS_SYNC);
                if r != 0 {
                    r = raw_extractor::AMediaExtractor_seekTo(ex, target_us, SEEK_TO_CLOSEST_SYNC);
                }
                crate::mxprobe::log_public(&format!(
                    "[Seek] video seekTo({target_us}us) -> {r}"
                ));
                if r == 0 {
                    pending_seek = None;
                    if eos_rendered || input_done {
                        codec.stop().ok();
                        match build_and_configure_codec(&mime, &format, &surface_ref) {
                            Ok(new_c) => {
                                codec = new_c;
                                if let Err(e) = codec.start() {
                                    raw_extractor::AMediaExtractor_delete(ex);
                                    drop(ds_guard);
                                    return Err(format!("seek 后重启解码器失败: {e:?}"));
                                }
                            }
                            Err(e) => {
                                if let Some(fresh_s) = acquire_surface_now() {
                                    surface_ref = fresh_s;
                                    codec = build_and_configure_codec(&mime, &format, &surface_ref)
                                        .map_err(|e2| format!("seek 后重配失败: {e2}"))?;
                                    codec.start().map_err(|e2| format!("重启 start 失败: {e2:?}"))?;
                                } else {
                                    raw_extractor::AMediaExtractor_delete(ex);
                                    drop(ds_guard);
                                    return Err(format!("seek 后重配失败: {e}"));
                                }
                            }
                        }
                    } else {
                        codec.flush().ok();
                    }
                    input_done = false;
                    eos_rendered = false;
                    seek_drop_until_us = if target_us > 0 { Some(target_us) } else { None };
                    v_base_pts_us = None;
                    v_base_mono_ns = None;
                    fg_aligned_rounds = 0;
                    controls.last_pts_us.store(target_us, Ordering::Relaxed);
                    if let Some(ref c) = clock {
                        c.set_video_target(target_us.max(0));
                    }
                    last_seek_serial = controls.seek_serial.load(Ordering::SeqCst);
                    if controls.is_paused() {
                        paused_seek_preview_pending = true;
                    }
                    pending_sample = None;
                } else {
                    let next = match pending_seek {
                        Some((_, first_at, _, cnt)) => Some((
                            target_us,
                            first_at,
                            Instant::now(),
                            cnt + 1,
                        )),
                        None => Some((target_us, Instant::now(), Instant::now(), 1)),
                    };
                    pending_seek = next;
                    last_seek_serial = controls.seek_serial.load(Ordering::SeqCst);
                }
            }

            // ---- 2. 已播完（EOS 已送显）：原地驻留，等待 seek / stop ----
            if eos_rendered {
                std::thread::sleep(Duration::from_millis(50));
                v_base_pts_us = None;
                v_base_mono_ns = None;
                continue;
            }

            // ---- 3. 暂停：不送新输入、不消费输出，保持当前画面静止 ----
            if controls.is_paused() && !paused_seek_preview_pending {
                if seeking_flush_needed {
                    codec.flush().ok();
                    seeking_flush_needed = false;
                }
                std::thread::sleep(Duration::from_millis(20));
                v_base_pts_us = None;
                v_base_mono_ns = None;
                continue;
            }

            seeking_flush_needed = false;

            // ---- 4. 送输入（满载输入槽流水线）：循环把空闲输入槽全部塞满，绝不在送显间 sleep ----
            let mut fed_this_round = 0u32;
            while !input_done && fed_this_round < 32 {
                if pending_sample.is_none() {
                    let n = raw_extractor::AMediaExtractor_readSampleData(
                        ex,
                        sample_buf.as_mut_ptr(),
                        sample_buf.len(),
                    );
                    if n >= 0 {
                        let pts = raw_extractor::AMediaExtractor_getSampleTime(ex);
                        pending_sample = Some((n as usize, if pts >= 0 { pts } else { 0 }));
                        raw_extractor::AMediaExtractor_advance(ex);
                    } else {
                        let sample_time = raw_extractor::AMediaExtractor_getSampleTime(ex);
                        if buffer.is_finished() && sample_time < 0 {
                            if let Ok(DequeuedInputBufferResult::Buffer(buf)) =
                                codec.dequeue_input_buffer(Duration::from_millis(0))
                            {
                                const BUFFER_FLAG_END_OF_STREAM: u32 = 4;
                                codec
                                    .queue_input_buffer(buf, 0, 0, 0, BUFFER_FLAG_END_OF_STREAM)
                                    .ok();
                                input_done = true;
                            }
                            break;
                        } else {
                            // 数据未下好：跳出本内层循环去消费已解码输出，随后在主循环尾部小睡重试
                            break;
                        }
                    }
                }

                let mut queued_one = false;
                if let Some((len, pts_us)) = pending_sample {
                    if sample_buf.len() >= len {
                        match codec.dequeue_input_buffer(Duration::from_millis(0)) {
                            Ok(DequeuedInputBufferResult::Buffer(mut buf)) => {
                                let dst = buf.buffer_mut();
                                let n = len.min(dst.len());
                                std::slice::from_raw_parts_mut(dst.as_mut_ptr() as *mut u8, n)
                                    .copy_from_slice(&sample_buf[..n]);
                                if codec
                                    .queue_input_buffer(buf, 0, n, pts_us.max(0) as u64, 0)
                                    .is_ok()
                                {
                                    pending_sample = None;
                                    fed_this_round += 1;
                                    stat_in += 1;
                                    queued_one = true;
                                } else {
                                    break;
                                }
                            }
                            Ok(DequeuedInputBufferResult::TryAgainLater) => break, // 输入槽满，去取输出
                            Err(e) => {
                                if !stop.load(Ordering::Relaxed) {
                                    return Err(format!("dequeue_input 失败: {e:?}"));
                                }
                                break;
                            }
                        }
                    }
                }
                if !queued_one {
                    break;
                }
            }
            stat_pending = pending_sample.is_some() as usize;

            // ---- 5. 取输出并送显 ----
            // 两种主从模式：
            //   A. 前台「音频追视频」（clock.is_video_master() && !clock.is_fg_catchup()）：
            //      视频自带帧率节拍器平滑推进（绝不因落后音频而丢帧！），视频 PTS 实时写入 clock.set_video_target，
            //      音频回调据此对 PCM 精确门控追画面。
            //   B. 音频时钟模式（后台纯听音频；或刚回前台 fg_catchup=true 时）：
            //      视频以音频时钟为准 seek 到音频位置并丢帧快速追齐；连续对齐后切回模式 A（「音频追视频」）。
            for _ in 0..32 {
                match codec.dequeue_output_buffer(Duration::from_micros(if fed_this_round == 0 { 2000 } else { 0 })) {
                    Ok(DequeuedOutputBufferInfoResult::Buffer(buf)) => {
                        stat_out += 1;
                        const BUFFER_FLAG_END_OF_STREAM: u32 = 4;
                        let eos = buf.info().flags() & BUFFER_FLAG_END_OF_STREAM != 0;
                        let pts_us = buf.info().presentation_time_us();

                        if let Some(target) = seek_drop_until_us {
                            if !eos && pts_us >= 0 && pts_us < target {
                                codec.release_output_buffer(buf, false).ok();
                                stat_drop += 1;
                                continue;
                            }
                            seek_drop_until_us = None;
                            // seek 落点已就绪：节拍器从落点重新起锚，避免按旧锚点快进
                            v_base_pts_us = Some(pts_us.max(target));
                            v_base_mono_ns = Some(monotonic_nanos());
                        }

                        if eos {
                            codec.release_output_buffer(buf, false).ok();
                            input_done = true;
                            if paused_seek_preview_pending {
                                eos_rendered = true;
                            }
                            controls.mark_ended();
                            crate::mxprobe::log_public(&format!(
                                "[Decoder] 片尾 EOS 已渲染 (pts={}ms)",
                                pts_us / 1000
                            ));
                            paused_seek_preview_pending = false;
                            break;
                        }

                        // 暂停态 seek 预览：立即送显一帧
                        if paused_seek_preview_pending {
                            codec.release_output_buffer(buf, true).ok();
                            if pts_us >= 0 {
                                controls.last_pts_us.store(pts_us, Ordering::Relaxed);
                                if let Some(ref c) = clock {
                                    c.set_video_target(pts_us);
                                }
                            }
                            paused_seek_preview_pending = false;
                            break;
                        }

                        // 首帧绝对保护：立即送显破除封面
                        if !first_frame_sent {
                            first_frame_sent = true;
                            codec.release_output_buffer(buf, true).ok();
                            if pts_us >= 0 {
                                controls.last_pts_us.store(pts_us, Ordering::Relaxed);
                                if let Some(ref c) = clock {
                                    c.set_video_target(pts_us);
                                }
                            }
                            v_base_pts_us = Some(pts_us.max(0));
                            v_base_mono_ns = Some(monotonic_nanos());
                            if let Some(cb) = on_first_frame.take() {
                                cb();
                            }
                            crate::mxprobe::log_public(&format!(
                                "[Decoder] 首帧送显成功, pts={}ms",
                                pts_us / 1000
                            ));
                            continue;
                        }

                        // 重新判断当前帧是否处于前台「音频追视频」模式
                        let vm_mode = clock
                            .as_ref()
                            .map(|c| !c.is_dead() && c.is_video_master() && !c.is_fg_catchup())
                            .unwrap_or(false);

                        if !vm_mode {
                            // ===== 模式 B：音频时钟驱动（含回前台追赶音频） =====
                            if let Some(ref c) = clock {
                                if !c.is_dead() && !c.is_paused() {
                                    let target_ns_audio = monotonic_nanos() + (pts_us - c.audio_position_us()).max(0) * 1000;
                                    let mut now_ns = monotonic_nanos();
                                    // 单次最多睡到 80ms，避免超界 PTS 卡死交互
                                    let mut wait_ns = (target_ns_audio - now_ns - 4_000_000).min(80_000_000);
                                    while wait_ns > 0 {
                                        let chunk_ns = wait_ns.min(15_000_000);
                                        std::thread::sleep(Duration::from_nanos(chunk_ns as u64));
                                        if stop.load(Ordering::Relaxed) || controls.is_paused() || controls.has_pending_seek() {
                                            break;
                                        }
                                        now_ns = monotonic_nanos();
                                        let rem = target_ns_audio - now_ns - 4_000_000;
                                        if rem <= 0 { break; }
                                        wait_ns = rem.min(80_000_000);
                                    }

                                    let cur_audio = c.audio_position_us();
                                    let diff_us = pts_us - cur_audio;
                                    // 回前台视频追音频：落后音频 >120ms 时丢帧追赶（最多连续 8 帧强制送 1 帧）
                                    if diff_us < -120_000 && avsync_stat_cnt < 8 {
                                        codec.release_output_buffer(buf, false).ok();
                                        stat_drop += 1;
                                        avsync_stat_cnt += 1;
                                        continue;
                                    }
                                    avsync_stat_cnt = 0;
                                    codec.release_output_buffer(buf, true).ok();
                                    stat_render += 1;
                                    if pts_us >= 0 {
                                        controls.last_pts_us.store(pts_us, Ordering::Relaxed);
                                        c.set_video_target(pts_us);
                                    }

                                    // 若正处于回前台追赶阶段：连续 3 次采样偏差在 ±100ms 内 → 对齐完成，交棒给「音频追视频」
                                    if c.is_fg_catchup() && !controls.is_paused() {
                                        if diff_us.abs() <= 100_000 {
                                            fg_aligned_rounds += 1;
                                        } else {
                                            fg_aligned_rounds = 0;
                                        }
                                        if fg_aligned_rounds >= 3 {
                                            fg_aligned_rounds = 0;
                                            // 交棒前把音频时钟也锚到画面位置，消除细微偏移
                                            c.set_video_target(pts_us.max(0));
                                            c.set_fg_catchup(false);
                                            c.set_video_master(true);
                                            v_base_pts_us = Some(pts_us.max(0));
                                            v_base_mono_ns = Some(monotonic_nanos());
                                            crate::mxprobe::log_public(&format!(
                                                "[AVSync] 回前台视频追音频已对齐 (pts={}ms audio={}ms diff={}ms) → 切回前台音频追视频",
                                                pts_us / 1000, cur_audio / 1000, diff_us / 1000
                                            ));
                                        }
                                    }
                                    avsync_tick += 1;
                                    if avsync_tick % 300 == 0 {
                                        crate::mxprobe::log_public(&format!(
                                            "[AVSync] (音频主时钟/追赶) video_pts={}ms audio_pos={}ms diff={}ms",
                                            pts_us / 1000, cur_audio / 1000, diff_us / 1000
                                        ));
                                    }
                                } else {
                                    // 暂停时由外层暂停分支接管，这里兜底直接释放不显示
                                    codec.release_output_buffer(buf, false).ok();
                                }
                            } else {
                                // 无音频时钟：用内部节拍器
                                if v_base_pts_us.is_none() || v_base_mono_ns.is_none() {
                                    v_base_pts_us = Some(pts_us.max(0));
                                    v_base_mono_ns = Some(monotonic_nanos());
                                }
                                let cur_bp = v_base_pts_us.unwrap_or(pts_us);
                                let cur_bm = v_base_mono_ns.unwrap_or_else(monotonic_nanos);
                                let due_ns = cur_bm + (pts_us - cur_bp).max(0) * 1000;
                                let mut wait_ns = due_ns - monotonic_nanos() - 3_000_000;
                                while wait_ns > 0 {
                                    let chunk_ns = wait_ns.min(15_000_000);
                                    std::thread::sleep(Duration::from_nanos(chunk_ns as u64));
                                    if stop.load(Ordering::Relaxed) || controls.is_paused() || controls.has_pending_seek() {
                                        break;
                                    }
                                    wait_ns = due_ns - monotonic_nanos() - 3_000_000;
                                }
                                codec.release_output_buffer(buf, true).ok();
                                stat_render += 1;
                                controls.last_pts_us.store(pts_us, Ordering::Relaxed);
                            }
                            break;
                        }

                        // ===== 模式 A：前台「音频追视频」—— 视频为主时钟，绝不因落后音频丢帧 =====
                        let now_mono = monotonic_nanos();
                        let (base_pts, base_mono) = match (v_base_pts_us, v_base_mono_ns) {
                            (Some(bp), Some(bm)) => (bp, bm),
                            _ => {
                                v_base_pts_us = Some(pts_us.max(0));
                                v_base_mono_ns = Some(now_mono);
                                (pts_us.max(0), now_mono)
                            }
                        };
                        // 按帧间隔在目标时间送显；只有「本帧比节拍晚到 >80ms」（下载断粮/解码卡顿）
                        // 或 PTS 倒退时才重置节拍器锚点从当前帧重新平滑走。
                        // 绝不能按 PTS 跨度定时重置锚点：此刻帧往往刚到、距应显时刻还有约一帧，
                        // 用「现在」重锚会让视频每次都快进约 30ms（实测每 2s 一次 → 快 1.7%），
                        // 画面跑得比音频快，安全阀就会不断丢 PCM 去追（实机日志每 9s 丢 140ms）。
                        let late_ns = now_mono - (base_mono + (pts_us - base_pts).max(0) * 1000);
                        let (cur_bp, cur_bm) = if pts_us < base_pts || late_ns > 80_000_000 {
                            v_base_pts_us = Some(pts_us.max(0));
                            v_base_mono_ns = Some(now_mono);
                            (pts_us.max(0), now_mono)
                        } else {
                            (base_pts, base_mono)
                        };
                        let due_ns = cur_bm + (pts_us - cur_bp).max(0) * 1000;
                        let mut wait_ns = due_ns - monotonic_nanos() - 3_000_000;
                        while wait_ns > 0 {
                            let chunk_ns = wait_ns.min(15_000_000);
                            std::thread::sleep(Duration::from_nanos(chunk_ns as u64));
                            if stop.load(Ordering::Relaxed) || controls.is_paused() || controls.has_pending_seek() {
                                break;
                            }
                            wait_ns = due_ns - monotonic_nanos() - 3_000_000;
                        }

                        if stop.load(Ordering::Relaxed) || controls.is_paused() || controls.has_pending_seek() {
                            // 收到暂停/seek：交回主循环重新决策（此帧未送显直接丢弃释放不影响因 seek 重来）
                            codec.release_output_buffer(buf, false).ok();
                            break;
                        }

                        codec.release_output_buffer(buf, true).ok();
                        stat_render += 1;
                        avsync_stat_cnt = 0;
                        if pts_us >= 0 {
                            controls.last_pts_us.store(pts_us, Ordering::Relaxed);
                            if let Some(ref c) = clock {
                                c.set_video_target(pts_us);
                            }
                        }
                        avsync_tick += 1;
                        if avsync_tick % 300 == 0 {
                            let ap = clock.as_ref().map(|c| c.true_audio_pos_us()).unwrap_or(pts_us);
                            crate::mxprobe::log_public(&format!(
                                "[AVSync] (前台音频追视频) video_pts={}ms audio_pos={}ms diff={}ms",
                                pts_us / 1000, ap / 1000, (pts_us - ap) / 1000
                            ));
                        }
                        // 送出这帧后本轮先回到循环顶部继续喂输入，保持流水线满载
                        break;
                    }
                    Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {}
                    Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => {}
                    Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => break,
                    Err(e) => {
                        if !stop.load(Ordering::Relaxed) {
                            return Err(format!("dequeue_output 失败: {e:?}"));
                        }
                        break;
                    }
                }
            }

            // 本轮既没喂进输入也没解出输出（说明在等下载数据或解码中），小睡 4ms 让出 CPU 并响应 seek
            if fed_this_round == 0 && stat_pending > 0 {
                std::thread::sleep(Duration::from_millis(4));
            }
        }

        codec.stop().ok();
        raw_extractor::AMediaExtractor_delete(ex);
        drop(ds_guard);
    }

    Ok(())
}

#[inline]
fn monotonic_nanos() -> i64 {
    #[repr(C)]
    struct Timespec { tv_sec: i64, tv_nsec: i64 }
    extern "C" { fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32; }
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(1, &mut ts) };
    ts.tv_sec.saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec)
}
