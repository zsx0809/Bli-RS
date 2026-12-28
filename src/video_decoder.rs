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
        let timeout = Duration::from_millis(8);

        let mut first_pts: Option<i64> = None;
        let mut start_instant: Option<Instant> = None;
        let mut first_frame_sent = false;
        let mut on_first_frame = Some(on_first_frame);
        let mut seek_drop_until_us: Option<i64> = None;
        let mut avsync_tick: u32 = 0;
        let mut last_seek_serial = controls.seek_serial.load(Ordering::SeqCst);
        let mut pending_seek: Option<(i64, Instant, Instant, u32)> = None;
        // 预读暂存区：未从文件读到完整 sample 前绝不触碰 codec 输入槽，避免塞 0 字节假帧扰乱解码器队列
        let mut sample_buf: Vec<u8> = vec![0u8; 2 * 1024 * 1024];
        let mut pending_sample: Option<(usize, i64)> = None;
        let mut last_frame_pts: Option<i64> = None;
        let mut frame_dur_us: i64 = 33_333;
        let mut avsync_stat_cnt: u32 = 0;
        // 暂停期间执行了 seek：标记需要解码并送显一帧目标画面后继续保持暂停
        let mut paused_seek_preview_pending = false;

        // 用于在 EOS 驻留 / 暂停期间响应停止与 seek 的小睡眠
        while !stop.load(Ordering::Relaxed) {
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
                // 若在暂停态预览，不标记为 ended
                const SEEK_TO_PREVIOUS_SYNC: i32 = 0;
                const SEEK_TO_CLOSEST_SYNC: i32 = 2;
                let mut r = raw_extractor::AMediaExtractor_seekTo(ex, target_us, SEEK_TO_PREVIOUS_SYNC);
                if r != 0 {
                    // 退一步试 CLOSEST_SYNC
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
                    first_pts = None;
                    start_instant = None;
                    seek_drop_until_us = if target_us > 0 { Some(target_us) } else { None };
                    controls.last_pts_us.store(target_us, Ordering::Relaxed);
                    last_seek_serial = controls.seek_serial.load(Ordering::SeqCst);
                    if controls.is_paused() {
                        paused_seek_preview_pending = true;
                    }
                    pending_sample = None;
                    last_frame_pts = None;
                    avsync_stat_cnt = 0;
                } else {
                    // 目标字节区间还没下好时 seek 会失败：记录 pending 定期重试；
                    // 同时继续本轮的常规输入读取，让解码器继续消费已下到的区间（不再僵死！）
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
                    // 保持原来的 eos/input_done 状态不变（不重置它们以免卡在假暂停）
                }
            }


            // ---- 2. 已播完（EOS 已送显）：原地驻留，等待 seek / stop ----
            if eos_rendered {
                std::thread::sleep(Duration::from_millis(50));
                first_pts = None;
                start_instant = None;
                continue;
            }

            // ---- 3. 暂停：不送新输入、不消费输出，保持当前画面静止 ----
            // 例外：刚执行过 seek 的暂停预览，放行到送输入/取输出，送显一帧后再回到暂停分支
            if controls.is_paused() && !paused_seek_preview_pending {
                if seeking_flush_needed {
                    codec.flush().ok();
                    seeking_flush_needed = false;
                }
                std::thread::sleep(Duration::from_millis(20));
                first_pts = None;
                start_instant = None;
                continue;
            }

            seeking_flush_needed = false;

            // ---- 4. 送输入 ----
            if !input_done {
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
                        // 关键判定：只有**文件确实已下载完成**且当前已没有样本时间时，
                        // 才是真正的片尾 EOS！下载中断/弱网导致的 -1 绝不伪造 EOS 触发连播。
                        let sample_time = raw_extractor::AMediaExtractor_getSampleTime(ex);
                        if buffer.is_finished() && sample_time < 0 {
                            if let Ok(DequeuedInputBufferResult::Buffer(buf)) =
                                codec.dequeue_input_buffer(Duration::from_millis(20))
                            {
                                const BUFFER_FLAG_END_OF_STREAM: u32 = 4;
                                codec
                                    .queue_input_buffer(buf, 0, 0, 0, BUFFER_FLAG_END_OF_STREAM)
                                    .ok();
                                input_done = true;
                            }
                        } else {
                            // 数据暂未就绪：完全不触碰 MediaCodec 输入槽，稍候再读同一帧
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                }
                if !input_done {
                    if let Some((len, pts_us)) = pending_sample {
                        if sample_buf.len() >= len {
                            match codec.dequeue_input_buffer(Duration::from_millis(2)) {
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
                                    }
                                }
                                Ok(DequeuedInputBufferResult::TryAgainLater) => {}
                                Err(e) => {
                                    if !stop.load(Ordering::Relaxed) {
                                        return Err(format!("dequeue_input 失败: {e:?}"));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // ---- 5. 取输出 ----
            match codec.dequeue_output_buffer(timeout) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(buf)) => {
                    const BUFFER_FLAG_END_OF_STREAM: u32 = 4;
                    let eos = buf.info().flags() & BUFFER_FLAG_END_OF_STREAM != 0;
                    let pts_us = buf.info().presentation_time_us();

                    // seek 落点校正：丢弃目标 PTS 之前的帧
                    if let Some(target) = seek_drop_until_us {
                        if !eos && pts_us >= 0 && pts_us < target {
                            codec.release_output_buffer(buf, false).ok();
                            continue;
                        }
                        seek_drop_until_us = None;
                    }

                    if eos {
                        codec.release_output_buffer(buf, false).ok();
                        input_done = true;
                        if paused_seek_preview_pending {
                            // seek 到文件末尾且暂停：显示最后一帧后保持暂停
                            eos_rendered = true;
                        }
                        controls.mark_ended();
                        crate::mxprobe::log_public(&format!(
                            "[Decoder] 片尾 EOS 已渲染 (pts={}ms)",
                            pts_us / 1000
                        ));
                        paused_seek_preview_pending = false;
                        continue;
                    }

                    // 暂停态 seek 预览：丢弃目标之前的帧（上面已处理），首个到达的帧立即送显并重新挂起
                    if paused_seek_preview_pending {
                        codec.release_output_buffer(buf, true).ok();
                        if pts_us >= 0 {
                            controls.last_pts_us.store(pts_us, Ordering::Relaxed);
                        }
                        paused_seek_preview_pending = false;
                        // 送完预览帧后，立即把已经灌进 codec 的后续缓冲清掉，保持画面停在预览帧
                        //（因为输入只灌了少量帧，codec.flush() 会让解码器复位并需要重 seek 同一位置；
                        // 这里不 flush，而是保持 input_done=false 让暂停分支自然冻结剩余输出）
                        continue;
                    }



                    // 首帧绝对保护：立即送显，破除封面遮挡
                    if !first_frame_sent {
                        first_frame_sent = true;
                        codec.release_output_buffer(buf, true).ok();
                        if pts_us >= 0 {
                            controls.last_pts_us.store(pts_us, Ordering::Relaxed);
                        }
                        if let Some(cb) = on_first_frame.take() {
                            cb();
                        }
                        crate::mxprobe::log_public(&format!(
                            "[Decoder] 首帧送显成功, pts={}ms",
                            pts_us / 1000
                        ));
                        continue;
                    }

                    if pts_us >= 0 {
        // 用 PTS 差估算真实帧间隔（取中位稳定的 10%~90% 样本），兼容 24/25/30/60fps
                        if let Some(prev_pts) = last_frame_pts {
                            let delta = pts_us - prev_pts;
                            if (5_000..=100_000).contains(&delta) {
                                // 平滑逼近最新帧间隔，抗 B 帧乱序输出（乱序时 PTS 为解码顺序递增）
                                frame_dur_us = (frame_dur_us * 7 + delta) / 8;
                            }
                        }
                        last_frame_pts = Some(pts_us);

                        let dur_us = controls.duration_us.load(Ordering::Relaxed);
                        let audio_pos_opt = clock
                            .as_ref()
                            .filter(|c| !c.is_dead() && !c.is_paused())
                            .map(|c| c.position_us())
                            .filter(|&p| p > 0 && (dur_us <= 0 || p <= dur_us + 2_000_000));

                        if let Some(audio_pos) = audio_pos_opt {
                            avsync_tick += 1;
                            let diff_us = pts_us - audio_pos;
                            // 音频主时钟以 1.0x 前进：睡到「音频走到本帧 PTS 前 3ms」再送显，
                            // 3ms 补偿覆盖 releaseOutputBuffer -> 下一次 VSync 的上屏延迟。
                            // 去掉旧逻辑 (0, 10ms] 无 sleep 死区，画面按真实 PTS 节奏逐帧出。
                            let sleep_us = if diff_us > 4_000 {
                                (diff_us - 3_000).min(250_000)
                            } else {
                                0
                            };
                            if sleep_us > 0 {
                                std::thread::sleep(Duration::from_micros(sleep_us as u64));
                            }

                            // 丢帧策略：落后超过 80ms（约 2~3 帧）才触发追赶，且严格「隔 1 帧丢 1 帧」节流，
                            // 永不出现旧逻辑那种连续丢光几十帧造成的定格-猛跳。
                            let diff_after_sleep = pts_us
                                - clock
                                    .as_ref()
                                    .map(|c| c.position_us())
                                    .unwrap_or(audio_pos);
                            let throttle_ok = avsync_stat_cnt % 2 == 0;
                            if diff_after_sleep < -80_000 && throttle_ok {
                                avsync_stat_cnt = avsync_stat_cnt.wrapping_add(1);
                                codec.release_output_buffer(buf, false).ok();
                                continue;
                            }
                            avsync_stat_cnt = 0;

                            if avsync_tick % 60 == 0 {
                                crate::mxprobe::log_public(&format!(
                                    "[AVSync] video_pts={}ms audio_pos={}ms diff={}ms frame_dur={}ms sleep={}us",
                                    pts_us / 1000,
                                    audio_pos / 1000,
                                    diff_after_sleep / 1000,
                                    frame_dur_us / 1000,
                                    sleep_us
                                ));
                            }
                        } else {
                            // 无音频时钟 / 音频暂停中：用内部单调时钟按 PTS 走，保证 1.0x 速度
                            if first_pts.is_none() {
                                first_pts = Some(pts_us);
                                start_instant = Some(Instant::now());
                            } else if let (Some(base_pts), Some(start_t)) = (first_pts, start_instant) {
                                let target_elapsed_us = pts_us - base_pts;
                                let actual_elapsed_us = start_t.elapsed().as_micros() as i64;
                                let diff_us = target_elapsed_us - actual_elapsed_us;
                                if diff_us > 0 {
                                    if diff_us <= 80_000 {
                                        std::thread::sleep(Duration::from_micros(diff_us as u64));
                                    } else {
                                        first_pts = Some(pts_us);
                                        start_instant = Some(Instant::now());
                                    }
                                } else if diff_us < -150_000 {
                                    // 内部时钟落后太多不盲目丢帧（避免无声视频看起来跳帧）
                                    first_pts = Some(pts_us);
                                    start_instant = Some(Instant::now());
                                }
                            }
                        }
                    }

                    codec.release_output_buffer(buf, true).ok();
                    if pts_us >= 0 {
                        controls.last_pts_us.store(pts_us, Ordering::Relaxed);
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {}
                Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => {}
                Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => {}
                Err(e) => {
                    if !stop.load(Ordering::Relaxed) {
                        return Err(format!("dequeue_output 失败: {e:?}"));
                    }
                }
            }
        }

        codec.stop().ok();
        raw_extractor::AMediaExtractor_delete(ex);
        drop(ds_guard);
    }

    Ok(())
}
