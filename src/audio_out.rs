// ==============================================================================
// 音频输出 + 主时钟 (AAudio)
//
// 为什么音频必须是主时钟：
//   视频帧晚一点/早一点人眼几乎看不出来，但音频只要出现几毫秒的间隔不连续，
//   耳朵立刻能听出"咔哒"。所以行业惯例是：以音频播放位置为时间基准，视频去追音频。
//
// 生命周期治理（重点）：
//   旧实现为了绕过 ndk::AudioStream 的 !Send，每次 open 后 `std::mem::forget(stream)`
//   永久泄漏 AAudioStream，从不 close！连播 N 个视频后后台挂着 N 条未关闭的音频流，
//   抢占音频硬件导致后续 open 失败（无声）或严重 underrun。
//   这里直接用官方 NDK C API（AAudioStreamBuilder_* / AAudioStream_close）管理，
//   `AudioOutput::close_now()` 与 `Drop` 都会：
//     1. 调 AAudioStream_close（AAudio 保证 close 返回后绝不再回调 data_callback）
//     2. 回调彻底退出后再释放堆上的 CbCtx（绝无 use-after-free）
//     3. 关闭计时器与回调，释放音频硬件资源供下一条视频立即使用
// ==============================================================================

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ndk_sys as ffi;

struct Ring {
    buf: Vec<u8>,
    read: u64,
    write: u64,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        Self {
            buf: vec![0u8; capacity],
            read: 0,
            write: 0,
        }
    }

    fn len(&self) -> u64 {
        self.write - self.read
    }

    fn cap(&self) -> u64 {
        self.buf.len() as u64
    }

    fn push(&mut self, data: &[u8]) -> usize {
        let space = (self.cap() - self.len()) as usize;
        let n = data.len().min(space);
        let cap = self.cap() as usize;
        let wpos = (self.write % self.cap()) as usize;
        let first = n.min(cap - wpos);
        self.buf[wpos..wpos + first].copy_from_slice(&data[..first]);
        if n > first {
            self.buf[..n - first].copy_from_slice(&data[first..n]);
        }
        self.write += n as u64;
        n
    }

    fn pop(&mut self, out: &mut [u8]) -> usize {
        let avail = self.len() as usize;
        let n = out.len().min(avail);
        let cap = self.cap() as usize;
        let rpos = (self.read % self.cap()) as usize;
        let first = n.min(cap - rpos);
        out[..first].copy_from_slice(&self.buf[rpos..rpos + first]);
        if n > first {
            out[first..n].copy_from_slice(&self.buf[..n - first]);
        }
        self.read += n as u64;
        n
    }

    fn clear(&mut self) {
        self.read = self.write;
    }
}

pub struct PlayClock {
    written_bytes: AtomicU64,
    played_bytes: AtomicU64,
    stream_ptr: AtomicU64, // 非 0 时可直接在 position_us() 按需拉取最新硬件时间戳
    last_ts_query_ns: AtomicI64,
    anchor_mono_ns: AtomicI64,
    hw_frames: AtomicI64,
    hw_time_ns: AtomicI64,
    hw_base: AtomicI64,
    silence_frames: AtomicI64,
    silence_base: AtomicI64,
    frame_bytes: AtomicU64,
    sample_rate: AtomicU64,
    paused: AtomicBool,
    dead: AtomicBool,
    last_pts_us: AtomicI64,
    base_pts_us: AtomicI64,
}

fn monotonic_nanos() -> i64 {
    #[repr(C)]
    struct Timespec {
        tv_sec: i64,
        tv_nsec: i64,
    }
    extern "C" {
        fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
    }
    const CLOCK_MONOTONIC: i32 = 1;
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec.saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec)
}

impl PlayClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            written_bytes: AtomicU64::new(0),
            played_bytes: AtomicU64::new(0),
            stream_ptr: AtomicU64::new(0),
            last_ts_query_ns: AtomicI64::new(0),
            anchor_mono_ns: AtomicI64::new(0),
            hw_frames: AtomicI64::new(-1),
            hw_time_ns: AtomicI64::new(0),
            hw_base: AtomicI64::new(0),
            silence_frames: AtomicI64::new(0),
            silence_base: AtomicI64::new(0),
            frame_bytes: AtomicU64::new(4),
            sample_rate: AtomicU64::new(48000),
            paused: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            last_pts_us: AtomicI64::new(-1),
            base_pts_us: AtomicI64::new(0),
        })
    }

    pub fn position_us(&self) -> i64 {
        if self.dead.load(Ordering::Relaxed) {
            return -1;
        }
        let base = self.base_pts_us.load(Ordering::Relaxed);
        let now_ns = monotonic_nanos();

        if self.paused.load(Ordering::Relaxed) {
            return base;
        }

        let anchor = self.anchor_mono_ns.load(Ordering::Relaxed);
        let mono_est_us = if anchor > 0 && now_ns >= anchor {
            base + ((now_ns - anchor) / 1000) as i64
        } else {
            base
        };

        // 纯单调时钟锚点为主时钟（严格 1.0x 平滑连续，绝不受回调块大小/欠载补零造成锯齿），
        // 硬件 getTimestamp 仅作慢漂校准（差值超过 150ms 才软纠偏，且每次最多拉回一半避免突跳）。
        let sp = self.stream_ptr.load(Ordering::Relaxed) as usize as *mut ffi::AAudioStream;
        if !sp.is_null() {
            let last_q = self.last_ts_query_ns.load(Ordering::Relaxed);
            if now_ns - last_q >= 40_000_000 {
                self.last_ts_query_ns.store(now_ns, Ordering::Relaxed);
                let hw_base = self.hw_base.load(Ordering::Relaxed);
                unsafe {
                    let mut frame_pos: i64 = -1;
                    let mut ts_ns: i64 = 0;
                    if ffi::AAudioStream_getTimestamp(sp, 1, &mut frame_pos, &mut ts_ns)
                        == ffi::AAUDIO_OK as i32
                        && frame_pos >= 0
                    {
                        if hw_base == 0 && self.hw_base.load(Ordering::Relaxed) == 0 {
                            // 首次拿到有效硬件位置时锚定
                            self.hw_base.store(frame_pos.max(1), Ordering::Relaxed);
                        } else {
                            let sr = self.sample_rate.load(Ordering::Relaxed).max(1);
                            let extra_ns = ((now_ns - ts_ns).max(0)).min(80_000_000);
                            let extra_frames = (extra_ns * sr / 1_000_000_000) as i64;
                            let hw_real_frames = (frame_pos + extra_frames - hw_base).max(0);
                            let hw_us = base + (hw_real_frames * 1_000_000 / sr);
                            let drift_us = mono_est_us - hw_us;
                            // 漂移超过 200ms 才做硬对齐（如欠载几秒后），小漂移完全信任平滑单调时钟
                            if drift_us.abs() > 200_000 {
                                self.anchor_mono_ns.store(now_ns - (drift_us / 2) * 1000, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
        }
        mono_est_us
    }

    pub fn set_format(&self, sample_rate: u32, channel_count: u32, bytes_per_sample: u64) {
        self.sample_rate.store(sample_rate as u64, Ordering::Relaxed);
        self.frame_bytes.store((channel_count as u64) * bytes_per_sample, Ordering::Relaxed);
    }

    pub fn set_base_pts(&self, pts_us: i64) {
        self.base_pts_us.store(pts_us, Ordering::Relaxed);
        self.anchor_mono_ns.store(monotonic_nanos(), Ordering::Relaxed);
    }

    pub fn note_written(&self, bytes: u64, pts_us: i64) {
        self.written_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.last_pts_us.store(pts_us, Ordering::Relaxed);
    }

    fn note_played(&self, bytes: u64) {
        self.played_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn reseek_to(&self, base_pts_us: i64) {
        self.hw_base.store(0, Ordering::Relaxed);
        self.hw_time_ns.store(0, Ordering::Relaxed);
        self.silence_base.store(0, Ordering::Relaxed);
        self.played_bytes.store(0, Ordering::Relaxed);
        self.written_bytes.store(0, Ordering::Relaxed);
        self.last_pts_us.store(base_pts_us, Ordering::Relaxed);
        self.base_pts_us.store(base_pts_us, Ordering::Relaxed);
        self.anchor_mono_ns.store(monotonic_nanos(), Ordering::Relaxed);
    }

    pub fn sample_rate(&self) -> u64 {
        self.sample_rate.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, p: bool) {
        let was = self.paused.swap(p, Ordering::Relaxed);
        if p {
            // 进入暂停：冻结 base_pts_us 为当前时刻，清锚点
            if !was {
                let cur = self.position_us();
                self.base_pts_us.store(cur.max(0), Ordering::Relaxed);
                self.anchor_mono_ns.store(0, Ordering::Relaxed);
            }
        } else {
            // 恢复播放：重新以当前墙钟起锚，硬件基准清零重锚
            self.hw_base.store(0, Ordering::Relaxed);
            self.last_ts_query_ns.store(0, Ordering::Relaxed);
            self.anchor_mono_ns.store(monotonic_nanos(), Ordering::Relaxed);
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn kill(&self) {
        self.dead.store(true, Ordering::Relaxed);
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Relaxed)
    }

    pub fn played_bytes_debug(&self) -> u64 {
        self.played_bytes.load(Ordering::Relaxed)
    }
}

struct CbCtx {
    ring: Arc<Mutex<Ring>>,
    clock: Arc<PlayClock>,
    underruns: Arc<AtomicU64>,
    channels: usize,
    closed: AtomicBool,
}

unsafe extern "C" fn audio_data_cb(
    stream: *mut ffi::AAudioStream,
    userdata: *mut std::ffi::c_void,
    audio_data: *mut std::ffi::c_void,
    num_frames: i32,
) -> i32 {
    if userdata.is_null() {
        return ffi::AAUDIO_CALLBACK_RESULT_STOP as i32;
    }
    let ctx = &*(userdata as *const CbCtx);
    if ctx.closed.load(Ordering::Relaxed) {
        return ffi::AAUDIO_CALLBACK_RESULT_STOP as i32;
    }

    if !stream.is_null() {
        let mut frame_pos: i64 = -1;
        let mut ts_ns: i64 = 0;
        // CLOCK_MONOTONIC = 1
        if ffi::AAudioStream_getTimestamp(stream, 1, &mut frame_pos, &mut ts_ns) == ffi::AAUDIO_OK as i32
            && frame_pos >= 0
        {
            ctx.clock.refresh_hw_frames(frame_pos, ts_ns);
        }
    }

    if audio_data.is_null() || num_frames <= 0 {
        return ffi::AAUDIO_CALLBACK_RESULT_CONTINUE as i32;
    }

    let bytes = (num_frames as usize) * ctx.channels * 2;
    let out = std::slice::from_raw_parts_mut(audio_data as *mut u8, bytes);

    if ctx.clock.is_paused() {
        out.fill(0);
        ctx.clock.note_silence(bytes as u64);
        return ffi::AAUDIO_CALLBACK_RESULT_CONTINUE as i32;
    }

    // 临界区仅为几微秒的 memcpy，直接拿互斥锁避免 try_lock 失败整段丢弃一个 burst（咔哒爆音）
    let got = match ctx.ring.lock() {
        Ok(mut r) => r.pop(out),
        Err(e) => e.into_inner().pop(out),
    };

    if got < bytes {
        out[got..].fill(0);
        ctx.underruns.fetch_add(1, Ordering::Relaxed);
        ctx.clock.note_silence((bytes - got) as u64);
    }
    ctx.clock.note_played(got as u64);

    ffi::AAUDIO_CALLBACK_RESULT_CONTINUE as i32
}

pub struct AudioOutput {
    ring: Arc<Mutex<Ring>>,
    pub clock: Arc<PlayClock>,
    underruns: Arc<AtomicU64>,
    stream_ptr: Mutex<usize>,
    cb_ptr: Mutex<usize>,
}

unsafe impl Send for AudioOutput {}
unsafe impl Sync for AudioOutput {}

impl AudioOutput {
    pub fn open(sample_rate: u32, channel_count: u32) -> Result<Self, String> {
        let bytes_per_frame = channel_count as usize * 2;
        // 4 秒 PCM 环形缓冲：让音频余粮足以扛住边下边播的网络/解码抖动
        let capacity = (sample_rate as usize) * bytes_per_frame * 4;

        let ring = Arc::new(Mutex::new(Ring::new(capacity)));
        let clock = PlayClock::new();
        clock.set_format(sample_rate, channel_count, 2);
        let underruns = Arc::new(AtomicU64::new(0));

        let cb_ctx = Box::new(CbCtx {
            ring: ring.clone(),
            clock: clock.clone(),
            underruns: underruns.clone(),
            channels: channel_count as usize,
            closed: AtomicBool::new(false),
        });
        let cb_raw = Box::into_raw(cb_ctx);

        unsafe {
            let mut builder: *mut ffi::AAudioStreamBuilder = std::ptr::null_mut();
            let status = ffi::AAudio_createStreamBuilder(&mut builder);
            if status != ffi::AAUDIO_OK as i32 || builder.is_null() {
                drop(Box::from_raw(cb_raw));
                return Err(format!("创建 AAudio builder 失败: {status}"));
            }

            ffi::AAudioStreamBuilder_setDirection(builder, ffi::AAUDIO_DIRECTION_OUTPUT as i32);
            ffi::AAudioStreamBuilder_setFormat(builder, ffi::AAUDIO_FORMAT_PCM_I16 as i32);
            ffi::AAudioStreamBuilder_setChannelCount(builder, channel_count as i32);
            ffi::AAudioStreamBuilder_setSampleRate(builder, sample_rate as i32);
            // 视频播放必须使用默认媒体模式而非 LOW_LATENCY：
            // 低延迟模式回调周期只有 2ms（burst=96），稍有锁竞争/调度抖动就触发 DSP stall
            // （日志实锤 IsochronousClockModel VERY LATE 64ms -> Force window jump），既爆音又让主时钟跳变。
            ffi::AAudioStreamBuilder_setPerformanceMode(
                builder,
                ffi::AAUDIO_PERFORMANCE_MODE_NONE as i32,
            );
            ffi::AAudioStreamBuilder_setSharingMode(builder, ffi::AAUDIO_SHARING_MODE_SHARED as i32);
            ffi::AAudioStreamBuilder_setUsage(builder, ffi::AAUDIO_USAGE_MEDIA as i32);
            // AAudio 内部缓冲容量上限 1 秒，实际水位设为约 0.25~0.35 秒（抗混音器抖动），
            // 更大的余粮（4 秒）放在我们自己的 Ring 中，由解码线程平滑补给。
            ffi::AAudioStreamBuilder_setBufferCapacityInFrames(
                builder,
                sample_rate as i32,
            );
            // 强制每次数据回调固定 20ms（sr/50 帧）：
            // 不指定时共享媒体模式系统可能一次索要 24000 帧（0.5 秒！），导致声卡爆发式消费/停顿。
            ffi::AAudioStreamBuilder_setFramesPerDataCallback(builder, (sample_rate as i32) / 50);
            ffi::AAudioStreamBuilder_setDataCallback(
                builder,
                Some(audio_data_cb),
                cb_raw as *mut std::ffi::c_void,
            );

            let mut stream: *mut ffi::AAudioStream = std::ptr::null_mut();
            let open_status = ffi::AAudioStreamBuilder_openStream(builder, &mut stream);
            ffi::AAudioStreamBuilder_delete(builder);

            if open_status != ffi::AAUDIO_OK as i32 || stream.is_null() {
                drop(Box::from_raw(cb_raw));
                return Err(format!("打开音频流失败: {open_status}"));
            }

            // 内部缓冲水位目标 12 个 burst 或至少 250ms（媒体模式更稳健，不触发 2ms 级调度抢死）
            let burst = ffi::AAudioStream_getFramesPerBurst(stream).max(1);
            let _ = burst;
            // 内部缓冲水位设为 ~200ms（不依赖 burst，因为共享模式下 getFramesPerBurst 可能返回异常大值 24000）
            let target_buf = sample_rate as i32 / 5;
            ffi::AAudioStream_setBufferSizeInFrames(stream, target_buf);
            let real_buf = ffi::AAudioStream_getBufferSizeInFrames(stream);
            crate::mxprobe::log_public(&format!(
                "[Audio] AAudio burst={burst} 内部缓冲目标={target_buf} 实际={real_buf}帧"
            ));

            let start_status = ffi::AAudioStream_requestStart(stream);
            if start_status != ffi::AAUDIO_OK as i32 {
                ffi::AAudioStream_close(stream);
                drop(Box::from_raw(cb_raw));
                return Err(format!("启动音频流失败: {start_status}"));
            }
            clock.stream_ptr.store(stream as usize as u64, Ordering::Relaxed);
            clock.last_ts_query_ns.store(0, Ordering::Relaxed);

            crate::mxprobe::log_public(&format!(
                "[Audio] AAudio 已开启 {sample_rate}Hz {channel_count}ch"
            ));

            Ok(Self {
                ring,
                clock,
                underruns,
                stream_ptr: Mutex::new(stream as usize),
                cb_ptr: Mutex::new(cb_raw as usize),
            })
        }
    }

    /// 主动关闭音频输出流（幂等，可在任意线程调用）。
    /// AAudioStream_close 保证返回后回调不再执行，因此随后释放 cb_ctx 绝对安全。
    pub fn close_now(&self) {
        self.clock.kill();
        self.clock.stream_ptr.store(0, Ordering::Relaxed);
        let ptr = match self.stream_ptr.lock() {
            Ok(mut g) => {
                let p = *g;
                *g = 0;
                p
            }
            Err(e) => {
                let mut g = e.into_inner();
                let p = *g;
                *g = 0;
                p
            }
        };

        if ptr != 0 {
            unsafe {
                let s = ptr as *mut ffi::AAudioStream;
                // 先标记 closed，让正在执行的回调尽快返回 STOP
                let cb_addr = self.cb_ptr.lock().map(|g| *g).unwrap_or(0);
                if cb_addr != 0 {
                    let ctx = &*(cb_addr as *const CbCtx);
                    ctx.closed.store(true, Ordering::Relaxed);
                }
                ffi::AAudioStream_requestStop(s);
                ffi::AAudioStream_close(s);
            }
        }

        let cb = match self.cb_ptr.lock() {
            Ok(mut g) => {
                let p = *g;
                *g = 0;
                p
            }
            Err(e) => {
                let mut g = e.into_inner();
                let p = *g;
                *g = 0;
                p
            }
        };
        if cb != 0 {
            unsafe { drop(Box::from_raw(cb as *mut CbCtx)) };
        }
    }

    pub fn write(&self, pcm: &[u8], pts_us: i64) -> usize {
        let n = match self.ring.lock() {
            Ok(mut r) => r.push(pcm),
            Err(e) => e.into_inner().push(pcm),
        };
        self.clock.note_written(n as u64, pts_us);
        n
    }

    pub fn buffered(&self) -> u64 {
        match self.ring.lock() {
            Ok(r) => r.len(),
            Err(e) => e.into_inner().len(),
        }
    }

    pub fn capacity_bytes(&self) -> u64 {
        match self.ring.lock() {
            Ok(r) => r.cap(),
            Err(e) => e.into_inner().cap(),
        }
    }

    pub fn clear(&self) {
        match self.ring.lock() {
            Ok(mut r) => r.clear(),
            Err(e) => e.into_inner().clear(),
        }
    }

    pub fn seek_to(&self, pts_us: i64) {
        self.clear();
        self.clock.reseek_to(pts_us);
    }

    pub fn played_bytes(&self) -> u64 {
        self.clock.played_bytes_debug()
    }

    pub fn underrun_count(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn pause(&self) {
        self.clock.set_paused(true);
        if let Ok(g) = self.stream_ptr.lock() {
            if *g != 0 {
                unsafe {
                    ffi::AAudioStream_requestPause(*g as *mut ffi::AAudioStream);
                }
            }
        }
    }

    pub fn resume(&self) {
        self.clock.set_paused(false);
        if let Ok(g) = self.stream_ptr.lock() {
            if *g != 0 {
                unsafe {
                    ffi::AAudioStream_requestStart(*g as *mut ffi::AAudioStream);
                }
            }
        }
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        self.close_now();
    }
}
