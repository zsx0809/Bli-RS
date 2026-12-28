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
use std::collections::VecDeque;

use ndk_sys as ffi;

struct Ring {
    buf: Vec<u8>,
    read: u64,
    write: u64,
    read_frames: u64,
    write_frames: u64,
    /// (逻辑帧序号, 该帧 PTS us) 锚点：音频帧严格顺序入队，查询任意位置 PTS 直接插值
    anchors: VecDeque<(u64, i64)>,
    frame_bytes: usize,
}

impl Ring {
    fn new(capacity: usize, frame_bytes: usize) -> Self {
        Self {
            buf: vec![0u8; capacity],
            read: 0,
            write: 0,
            read_frames: 0,
            write_frames: 0,
            anchors: VecDeque::new(),
            frame_bytes: frame_bytes.max(1),
        }
    }

    fn len(&self) -> u64 {
        self.write - self.read
    }

    fn cap(&self) -> u64 {
        self.buf.len() as u64
    }

    fn push(&mut self, data: &[u8], pts_us: i64) -> usize {
        let space = (self.cap() - self.len()) as usize;
        let n = (data.len().min(space) / self.frame_bytes) * self.frame_bytes;
        let cap = self.cap() as usize;
        let wpos = (self.write % self.cap()) as usize;
        let first = n.min(cap - wpos);
        self.buf[wpos..wpos + first].copy_from_slice(&data[..first]);
        if n > first {
            self.buf[..n - first].copy_from_slice(&data[first..n]);
        }
        if n > 0 {
            let n_frames = (n / self.frame_bytes) as u64;
            self.anchors.push_back((self.write_frames, pts_us));
            self.write_frames += n_frames;
            self.prune_anchors();
        }
        self.write += n as u64;
        n
    }

    fn prune_anchors(&mut self) {
        while self.anchors.len() > 2 {
            if self.anchors[1].0 <= self.read_frames {
                self.anchors.pop_front();
            } else {
                break;
            }
        }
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
        self.read_frames += (n / self.frame_bytes) as u64;
        self.read += n as u64;
        self.prune_anchors();
        n
    }

    /// 当前环形缓冲队首采样点对应的精确 PTS（us）
    fn head_pts_us(&self, sample_rate: u64) -> Option<i64> {
        if self.len() == 0 || self.anchors.is_empty() {
            return None;
        }
        let sr = sample_rate.max(1) as i64;
        // 找最后一个 frame <= read_frames 的锚点
        let mut prev: Option<(u64, i64)> = None;
        let mut next: Option<(u64, i64)> = None;
        for &(f, p) in &self.anchors {
            if f <= self.read_frames {
                prev = Some((f, p));
            } else {
                next = Some((f, p));
                break;
            }
        }
        match (prev, next) {
            (Some((pf, pp)), Some((nf, np))) => {
                if nf > pf {
                    let ratio = (self.read_frames - pf) as f64 / (nf - pf) as f64;
                    Some(pp + ((np - pp) as f64 * ratio) as i64)
                } else {
                    Some(pp)
                }
            }
            (Some((pf, pp)), None) => Some(pp + ((self.read_frames - pf) as i64 * 1_000_000) / sr),
            (None, Some((_, p))) => Some(p),
            (None, None) => None,
        }
    }

    /// 丢弃 Ring 中指定时长的未播 PCM（仅用于音频向视频对齐快进，不涉及已播内容）
    fn skip_duration_us(&mut self, skip_us: i64, sample_rate: u64) {
        if skip_us <= 0 {
            return;
        }
        let want_bytes = ((skip_us * sample_rate.max(1) as i64) / 1_000_000) as u64
            * self.frame_bytes as u64;
        let avail = self.len();
        let drop_b = ((want_bytes.min(avail) / self.frame_bytes as u64) * self.frame_bytes as u64) as usize;
        let mut out_tmp = vec![0u8; drop_b.min(64 * 1024).max(self.frame_bytes)];
        let mut left = drop_b;
        while left > 0 {
            let chunk = left.min(out_tmp.len());
            let got = self.pop(&mut out_tmp[..chunk]);
            if got == 0 {
                break;
            }
            left -= got;
        }
    }

    fn clear(&mut self) {
        self.read = self.write;
        self.read_frames = self.write_frames;
        self.anchors.clear();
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
    /// 音频模式：自 reseek_to 起真实播放的 PCM 帧累计数（不含静音/等待部分）
    played_frames_since_seek: AtomicI64,
    last_cb_frames: AtomicI64,
    last_cb_mono_ns: AtomicI64,
    last_cb_interval_ns: AtomicI64,
    /// AAudio 内部缓冲折算的硬件排队延迟（us），从 open 时的实际 BufferSizeInFrames 得出
    internal_delay_us: AtomicI64,
    /// 前台「音频追视频」开关：true = 视频主时钟、音频跟随；false = 音频时钟（后台/回前台追齐）
    video_master: AtomicBool,
    /// 视频侧当前播放帧 PTS（us），由视频解码器送显时更新
    video_target_us: AtomicI64,
    /// 回前台后「视频追音频」追赶阶段标记
    fg_catchup: AtomicBool,
    /// 硬件帧计数基准（reanchor 时刻查询到的 AAudio 累计播放帧 pos；0 表示尚未锚定）
    hw_anchor_frames: AtomicI64,
    /// 最近一次 getTimestamp 测得的「自锚点以来真实从喇叭播出的帧数」
    hw_played_since_anchor: AtomicI64,
    /// hw_played_since_anchor 对应的单调时钟时刻 ns（用于平滑外推当前时刻喇叭位置）
    hw_query_mono_ns: AtomicI64,
    /// 自锚点以来累计从 Ring pop 进 AAudio 的总帧数（含门控后弹出的帧）
    popped_total_frames: AtomicI64,
    paused_audio_us: AtomicI64,
    /// 门控线程计算的当前真实发声位置（speaking_pts，用于日志观测与精度核对）
    real_speaking_us: AtomicI64,
    gate_paused_at_speaking: AtomicI64,
    pop_snapshot: AtomicI64,
    hw_played_snapshot: AtomicI64,
    last_hw_played_frames: AtomicI64,
    last_smooth_mono_ns: AtomicI64,
    last_smooth_pos_us: AtomicI64,
    last_tail_pts_us: AtomicI64,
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
            played_frames_since_seek: AtomicI64::new(0),
            last_cb_frames: AtomicI64::new(0),
            last_cb_mono_ns: AtomicI64::new(0),
            last_cb_interval_ns: AtomicI64::new(20_000_000),
            internal_delay_us: AtomicI64::new(120_000),
            video_master: AtomicBool::new(false),
            video_target_us: AtomicI64::new(0),
            fg_catchup: AtomicBool::new(false),
            hw_anchor_frames: AtomicI64::new(0),
            hw_played_since_anchor: AtomicI64::new(0),
            hw_query_mono_ns: AtomicI64::new(0),
            popped_total_frames: AtomicI64::new(0),
            paused_audio_us: AtomicI64::new(0),
            real_speaking_us: AtomicI64::new(0),
            gate_paused_at_speaking: AtomicI64::new(0),
            pop_snapshot: AtomicI64::new(0),
            hw_played_snapshot: AtomicI64::new(0),
            last_hw_played_frames: AtomicI64::new(0),
            last_smooth_mono_ns: AtomicI64::new(0),
            last_smooth_pos_us: AtomicI64::new(0),
            last_tail_pts_us: AtomicI64::new(0),
        })
    }

    pub fn position_us(&self) -> i64 {
        if self.dead.load(Ordering::Relaxed) {
            return -1;
        }
        let base = self.base_pts_us.load(Ordering::Relaxed);
        if self.paused.load(Ordering::Relaxed) {
            // 暂停时：前台音频追视频返回画面当前位置，否则返回冻结的音频位置
            if self.video_master.load(Ordering::Relaxed) {
                return self.video_target_us.load(Ordering::Relaxed).max(base);
            }
            return self.last_pts_us.load(Ordering::Relaxed).max(base);
        }

        // 前台音频追视频模式：对外主位置即画面当前位置
        if self.video_master.load(Ordering::Relaxed) {
            let vp = self.video_target_us.load(Ordering::Relaxed);
            if vp >= 0 {
                return vp;
            }
        }

        // 音频时钟模式：以「真实播出的 PCM 帧数」扣除 AAudio 内部排队缓冲后为基准，欠载/等待静音绝不偷跑；
        // 两次回调之间用本次已播比例做微插值，既严格单调又平滑无阶梯。
        self.audio_position_us()
    }

    /// 回调专用：记录本次回调实际播出的真实声音帧数与回调周期
    fn note_cb_played(&self, real_frames: i64, total_cb_frames: i64, now_ns: i64) {
        let prev_ts = self.last_cb_mono_ns.swap(now_ns, Ordering::Relaxed);
        if prev_ts > 0 && now_ns > prev_ts {
            let dt = now_ns - prev_ts;
            if dt > 0 && dt < 500_000_000 {
                self.last_cb_interval_ns.store(dt, Ordering::Relaxed);
            }
        } else if total_cb_frames > 0 {
            let sr = self.sample_rate.load(Ordering::Relaxed).max(1) as i64;
            self.last_cb_interval_ns.store(total_cb_frames * 1_000_000_000 / sr, Ordering::Relaxed);
        }
        self.played_frames_since_seek.fetch_add(real_frames.max(0), Ordering::Relaxed);
        self.last_cb_frames.store(total_cb_frames.max(0), Ordering::Relaxed);
    }

    pub fn set_video_master(&self, v: bool) {
        self.video_master.store(v, Ordering::Relaxed);
    }

    pub fn is_video_master(&self) -> bool {
        self.video_master.load(Ordering::Relaxed)
    }

    pub fn set_video_target(&self, pts_us: i64) {
        self.video_target_us.store(pts_us.max(0), Ordering::Relaxed);
    }

    pub fn video_target_us(&self) -> i64 {
        self.video_target_us.load(Ordering::Relaxed)
    }

    /// 未经 video_master 覆盖的真实音频位置（供日志对比观测音画差）
    pub fn true_audio_pos_us(&self) -> i64 {
        self.audio_position_us()
    }

    pub fn set_fg_catchup(&self, v: bool) {
        self.fg_catchup.store(v, Ordering::Relaxed);
    }

    pub fn is_fg_catchup(&self) -> bool {
        self.fg_catchup.load(Ordering::Relaxed)
    }

    /// 音频重锚定到指定播放位置（调用前须保证 Ring 与 AAudio 硬件队列均已清到该位置，即排空后无残留）。
    pub fn reanchor_audio_pos(&self, pts_us: i64) {
        self.base_pts_us.store(pts_us.max(0), Ordering::Relaxed);
        self.last_pts_us.store(pts_us.max(0), Ordering::Relaxed);
        self.real_speaking_us.store(pts_us.max(0), Ordering::Relaxed);
        self.last_smooth_pos_us.store(pts_us.max(0), Ordering::Relaxed);
        self.last_smooth_mono_ns.store(monotonic_nanos(), Ordering::Relaxed);
        self.gate_paused_at_speaking.store(0, Ordering::Relaxed);
        self.last_tail_pts_us.store(pts_us.max(0), Ordering::Relaxed);
        self.last_cb_frames.store(0, Ordering::Relaxed);
        self.last_cb_mono_ns.store(monotonic_nanos(), Ordering::Relaxed);
        // 队列已清空：建立「重锚时刻快照」——当前已 pop 总数、当前硬件已播总数、已 flush 丢弃总数
        self.pop_snapshot.store(self.popped_total_frames.load(Ordering::Relaxed), Ordering::Relaxed);
        self.hw_played_snapshot.store(self.last_hw_played_frames.load(Ordering::Relaxed), Ordering::Relaxed);
        self.hw_anchor_frames.store(0, Ordering::Relaxed);
        self.hw_played_since_anchor.store(0, Ordering::Relaxed);
        self.hw_query_mono_ns.store(monotonic_nanos(), Ordering::Relaxed);
    }

    /// 用 AAudio getTimestamp 实时测量内部真实排队延迟（已 pop 帧 - 硬件已播帧），并限速平滑更新。
    fn refresh_internal_delay(&self, sr: i64) {
        let sp = self.stream_ptr.load(Ordering::Relaxed) as usize as *mut ffi::AAudioStream;
        if sp.is_null() || sr <= 0 {
            return;
        }
        let now_ns = monotonic_nanos();
        let last_q = self.last_ts_query_ns.load(Ordering::Relaxed);
        if now_ns - last_q < 40_000_000 {
            return;
        }
        self.last_ts_query_ns.store(now_ns, Ordering::Relaxed);
        unsafe {
            let mut frame_pos: i64 = -1;
            let mut ts_ns: i64 = 0;
            if ffi::AAudioStream_getTimestamp(sp, 1, &mut frame_pos, &mut ts_ns)
                == ffi::AAUDIO_OK as i32
                && frame_pos >= 0
            {
                // 硬件帧计数转为单调时钟下的当前已播帧（限制外推在 ±60ms 内）
                let extra_ns = (now_ns - ts_ns).max(0).min(60_000_000);
                let hw_now_frames = frame_pos + (extra_ns * sr / 1_000_000_000);

                self.last_hw_played_frames.store(hw_now_frames, Ordering::Relaxed);

                // 自重锚快照以来：新 pop 进队列的帧 - 新播完的帧 = 当前硬件队列里压着的帧数（严格守恒！）
                // 门控 requestPause 时：pop 停、硬件帧也停，差值保持不变，internal_delay 不会跌 0！
                let pop_since_snap = (self.popped_total_frames.load(Ordering::Relaxed)
                    - self.pop_snapshot.load(Ordering::Relaxed)).max(0);
                let hw_since_snap = (hw_now_frames - self.hw_played_snapshot.load(Ordering::Relaxed)).max(0);
                let queued_frames = (pop_since_snap - hw_since_snap).max(0);
                self.hw_played_since_anchor.store(hw_since_snap, Ordering::Relaxed);
                self.hw_query_mono_ns.store(now_ns, Ordering::Relaxed);
                let measured_us = queued_frames * 1_000_000 / sr;
                // 对排队深度做平滑滤波（EMA 70% 旧 + 30% 新，范围限制 0..600ms），滤掉 40ms 查询粒度的瞬时毛刺
                let old_us = self.internal_delay_us.load(Ordering::Relaxed);
                let blended = (old_us * 7 + measured_us.min(600_000) * 3) / 10;
                self.internal_delay_us.store(blended.max(0), Ordering::Relaxed);
            }
        }
    }

    /// 纯音频播放位置（喇叭口实际发声位置，不受 video_master 覆盖影响）：
    /// 以硬件 getTimestamp 最近一次真实播完的帧数为锚，按墙钟 1.0x 外推当前时刻，但绝不越过已 pop 进 AAudio 的总帧数
    /// （超出 pop 量意味着欠载/门控停等，此时时钟自然停住，绝不偷跑）。严格单调且速率限制在物理极限内。
    pub fn audio_position_us(&self) -> i64 {
        let base = self.base_pts_us.load(Ordering::Relaxed);
        if self.paused.load(Ordering::Relaxed) {
            return self.paused_audio_us.load(Ordering::Relaxed).max(base);
        }
        let sr = self.sample_rate.load(Ordering::Relaxed).max(1) as i64;
        self.refresh_internal_delay(sr);

        // 统一以「守恒公式算出的喇叭发声位置」为准：speaking_pts = Ring队首PTS - Ring内时长 - AAudio硬件队列内时长。
        // 门控线程每 5ms 更新一次 real_speaking_us，这里做 30ms 平滑线性推进以消除离散读数的阶梯感，同时严格不超过已 pop 数据。
        let spk = self.real_speaking_us.load(Ordering::Relaxed);
        let base_v = self.base_pts_us.load(Ordering::Relaxed);
        if self.gate_paused_at_speaking.load(Ordering::Relaxed) > 0 {
            // 门控冻结标记由门控线程维护
        }
        let _ = (base_v, spk);
        self.compute_audio_pos_smooth(sr)
    }

    /// 对 real_speaking_us 做严格单调、速率受限（最多 1.1x 墙钟速度，门控暂停时停住）的平滑推进
    fn compute_audio_pos_smooth(&self, sr: i64) -> i64 {
        let now_ns = monotonic_nanos();
        let last_t = self.last_smooth_mono_ns.load(Ordering::Relaxed);
        let last_p = self.last_smooth_pos_us.load(Ordering::Relaxed);
        let target = self.real_speaking_us.load(Ordering::Relaxed);
        if last_t == 0 {
            self.last_smooth_mono_ns.store(now_ns, Ordering::Relaxed);
            self.last_smooth_pos_us.store(target, Ordering::Relaxed);
            return target;
        }
        let dt_us = ((now_ns - last_t) / 1000).max(0).min(50_000);
        // 计算应推进值：向 target 收敛，但单步推进最多 dt_us * 1.05（绝不飞跳）
        let mut cand = last_p + dt_us * 105 / 100;
        if cand > target + 30_000 {
            // 已超前目标超过 30ms（比如 target 没更新），回落到 target + 30ms 之内
            cand = (target + 30_000).min(cand);
        }
        // 若候选值小于 target（落后目标较多，如门控刚恢复），允许一步补差，但不超过 dt_us*2
        if target > cand {
            cand = target.min(last_p + dt_us * 2);
        }
        let out = cand.max(last_p).max(0);
        self.last_smooth_mono_ns.store(now_ns, Ordering::Relaxed);
        self.last_smooth_pos_us.store(out, Ordering::Relaxed);
        let _ = sr;
        out
    }

    pub fn set_format(&self, sample_rate: u32, channel_count: u32, bytes_per_sample: u64) {
        self.sample_rate.store(sample_rate as u64, Ordering::Relaxed);
        self.frame_bytes.store((channel_count as u64) * bytes_per_sample, Ordering::Relaxed);
    }

    pub fn set_base_pts(&self, pts_us: i64) {
        self.reanchor_audio_pos(pts_us);
        self.real_speaking_us.store(pts_us.max(0), Ordering::Relaxed);
    }

    pub fn note_written(&self, bytes: u64, pts_us: i64) {
        self.written_bytes.fetch_add(bytes, Ordering::Relaxed);
        let _ = (bytes, pts_us);
    }

    pub fn reseek_to(&self, base_pts_us: i64) {
        self.hw_base.store(0, Ordering::Relaxed);
        self.hw_time_ns.store(0, Ordering::Relaxed);
        self.silence_base.store(0, Ordering::Relaxed);
        self.reanchor_audio_pos(base_pts_us);
    }

    pub fn sample_rate(&self) -> u64 {
        self.sample_rate.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, p: bool) {
        let was = self.paused.load(Ordering::Relaxed);
        if p {
            // 进入暂停：先读取当前真实「音频位置」并冻结（避免把画面超前量混进音频基准）
            let cur = self.audio_position_us();
            self.paused.store(true, Ordering::Relaxed);
            self.paused_audio_us.store(cur.max(0), Ordering::Relaxed);
            self.last_pts_us.store(cur.max(0), Ordering::Relaxed);
            self.last_cb_frames.store(0, Ordering::Relaxed);
        } else {
            self.paused.store(false, Ordering::Relaxed);
            // 用户恢复播放：立即恢复硬件流运行（若画面尚未到位，门控线程会在几毫秒内按 speaking_pts 决定是否再次暂停等待）
            let sp = self.stream_ptr.load(Ordering::Relaxed) as usize as *mut ffi::AAudioStream;
            if !sp.is_null() {
                unsafe { ffi::AAudioStream_requestStart(sp) };
            }
            if was {
                // 恢复播放：以暂停时冻结的真实音频位置为新 base，重新锚定硬件帧计数与 pop 计数
                let cur = self.paused_audio_us.load(Ordering::Relaxed).max(0);
                self.base_pts_us.store(cur, Ordering::Relaxed);
                self.played_frames_since_seek.store(0, Ordering::Relaxed);
                self.last_cb_frames.store(0, Ordering::Relaxed);
                self.last_cb_mono_ns.store(monotonic_nanos(), Ordering::Relaxed);
                self.hw_base.store(0, Ordering::Relaxed);
                // 重置硬件锚点，下一次 getTimestamp 以当前硬件帧为 0 起点累计
                self.hw_anchor_frames.store(0, Ordering::Relaxed);
                self.hw_played_since_anchor.store(0, Ordering::Relaxed);
                self.hw_query_mono_ns.store(monotonic_nanos(), Ordering::Relaxed);
            }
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
    sample_rate: u32,
    closed: AtomicBool,
    last_out_silent: AtomicBool,
}

/// 音频门控与对齐核心（每 5ms 由独立门控线程调用一次）：
///
/// 1. **门控（音频追视频，不丢一帧 PCM）**：
///    当视频画面还没走到「即将送入 AAudio 的 PCM 位置」时，直接调用官方 `AAudioStream_requestPause`
///    冻结 AAudio 硬件流——数据流暂停、回调暂停、已排队的 PCM 原样保留在硬件缓冲里，硬件时间戳也随之冻结！
///    等画面推进到位，再调 `AAudioStream_requestStart` 无缝继续播放，没有任何丢采样或填静音爆音。
///
/// 2. **安全阀（仅真实落后画面时快进追赶）**：
///    计算当前「喇叭口正在发声」的精确 PTS：`speaking_pts = ring_head_pts - ring_buffered_us - hw_queued_us`。
///    若 `speaking_pts` 落后画面 `v_target` 超过 320ms（例如画面恢复后音频还在念之前落后的词），
///    丢弃 Ring 里超出的旧 PCM 并用 `requestFlush` 清掉 AAudio 里积压的旧 PCM，立即播与画面对齐的新声音。
fn apply_safety_valve(
    ring: &Mutex<Ring>,
    clock: &PlayClock,
    stream_ptr: &Mutex<usize>,
    gate_paused: &AtomicBool,
    sample_rate: u32,
    channels: usize,
) -> bool {
    let stream_raw = stream_ptr.lock().map(|g| *g).unwrap_or(0);
    let sp = stream_raw as *mut ffi::AAudioStream;
    if stream_raw == 0 {
        return false;
    }

    // 用户主动暂停：门控不干预（用户暂停由 AudioOutput::pause/resume 管理硬件流）
    if clock.is_paused() {
        return false;
    }

    // 非前台「音频追视频」模式（后台或回前台追赶阶段）：确保硬件流处于 Start 状态
    if !clock.is_video_master() || clock.is_fg_catchup() {
        if gate_paused.load(Ordering::Relaxed) {
            unsafe { ffi::AAudioStream_requestStart(sp) };
            gate_paused.store(false, Ordering::Relaxed);
        }
        return false;
    }

    let v_target = clock.video_target_us();
    if v_target < 0 {
        return false;
    }
    let sr = sample_rate.max(1) as i64;
    let frame_bytes = (channels.max(1) * 2) as i64;

    // ---- 计算当前精确发声位置：Ring 队首 PTS 减去 Ring 内排队时长和 AAudio 内部排队时长 ----
    let (head_pts_opt, ring_buf_us) = {
        let r = match ring.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let buf_frames = (r.len() as i64) / frame_bytes;
        (r.head_pts_us(sr as u64), buf_frames * 1_000_000 / sr)
    };

    // 测量 AAudio 内部排队深度（用硬件时间戳准确测量并平滑）
    clock.refresh_internal_delay(sr);
    let internal_us = clock.internal_delay_us.load(Ordering::Relaxed).max(0);

    if let Some(head_pts) = head_pts_opt {
        clock.last_tail_pts_us.store(head_pts, Ordering::Relaxed);
    }
    {
        // 时间轴守恒推导：AAudio 队列最后一帧的位置就是当前队列里最新的 PCM 末尾（Ring 非空时即 Ring 队首 PTS；
        // Ring 被抽空时则为上一次记录的队尾位置），从该位置往回倒推硬件剩余排队时长 internal_us 即得此刻喇叭发声点。
        let tail_end_pts = head_pts_opt.unwrap_or_else(|| clock.last_tail_pts_us.load(Ordering::Relaxed));
        let speaking_pts = tail_end_pts - internal_us;
        clock.real_speaking_us.store(speaking_pts, Ordering::Relaxed);

        let lag_us = v_target - speaking_pts;
        if lag_us > 320_000 {
            // 音频真的落后画面超过 320ms：快进 Ring 与 AAudio 积压，让声音追上画面
            let skip_ring_us = (lag_us - 30_000 - internal_us).max(0);
            let before = {
                let r = ring.lock().unwrap_or_else(|e| e.into_inner());
                r.len()
            };
            {
                let mut r = ring.lock().unwrap_or_else(|e| e.into_inner());
                r.skip_duration_us(skip_ring_us, sr as u64);
            }
            let after = {
                let r = ring.lock().unwrap_or_else(|e| e.into_inner());
                r.len()
            };
            let skipped_us = ((before - after) as i64 / frame_bytes) * 1_000_000 / sr;
            // 先确保流处于运行/可 flush 状态，再清掉硬件队列里的旧 PCM
            unsafe {
                ffi::AAudioStream_requestFlush(sp);
            }
            clock.reanchor_audio_pos((v_target - 30_000).max(0));
            if gate_paused.load(Ordering::Relaxed) {
                unsafe { ffi::AAudioStream_requestStart(sp) };
                gate_paused.store(false, Ordering::Relaxed);
            }
            crate::mxprobe::log_public(&format!(
                "[AVGate] 音频追赶画面：滞后 {}ms，跳过旧 PCM {}ms + flush 硬件队列 (spk={}ms v={}ms)",
                lag_us / 1000, skipped_us / 1000, speaking_pts / 1000, v_target / 1000
            ));
            return true;
        }

        // ---- 门控滞回判定（只对「喇叭口正在发声的位置 speaking_pts」判定，绝不对队列尾部长度判定）----
        // 画面正常播放时 v_target 与 speaking_pts 同速前进，ahead_us 稳定在几十毫秒内，永不触发 Pause（零爆音）。
        // 只有画面因下载慢/缓冲停住导致声音超前画面 >90ms 时，才暂停硬件流等画面；
        // 等画面重新走到 (暂停时刻的发声位置 - 20ms) 时恢复 Start，把停顿那 20ms 余量留给防毛刺滞回。
        let ahead_us = speaking_pts - v_target;
        if !gate_paused.load(Ordering::Relaxed) {
            if ahead_us > 90_000 {
                clock.gate_paused_at_speaking.store(speaking_pts, Ordering::Relaxed);
                unsafe { ffi::AAudioStream_requestPause(sp) };
                gate_paused.store(true, Ordering::Relaxed);
            }
        } else {
            // 门控暂停期间：real_speaking_us 保持不变（因为硬件已停播），持续刷新它避免平滑器自己往前走
            clock.real_speaking_us.store(speaking_pts, Ordering::Relaxed);
            clock.last_smooth_pos_us.store(speaking_pts, Ordering::Relaxed);
            clock.last_smooth_mono_ns.store(monotonic_nanos(), Ordering::Relaxed);
            let resume_target = clock.gate_paused_at_speaking.load(Ordering::Relaxed) - 20_000;
            if v_target >= resume_target || v_target - speaking_pts > 40_000 {
                unsafe { ffi::AAudioStream_requestStart(sp) };
                gate_paused.store(false, Ordering::Relaxed);
                clock.gate_paused_at_speaking.store(0, Ordering::Relaxed);
            }
        }
    }
    false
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
    if audio_data.is_null() || num_frames <= 0 {
        return ffi::AAUDIO_CALLBACK_RESULT_CONTINUE as i32;
    }

    let bytes = (num_frames as usize) * ctx.channels * 2;
    let out = std::slice::from_raw_parts_mut(audio_data as *mut u8, bytes);

    // 用户暂停或门控暂停时回调本就不会被调用；万一硬件正在 PAUSING 过渡态触发回调，输出 0 保证安全
    if ctx.clock.is_paused() {
        out.fill(0);
        return ffi::AAUDIO_CALLBACK_RESULT_CONTINUE as i32;
    }

    let got = match ctx.ring.lock() {
        Ok(mut r) => r.pop(out),
        Err(e) => e.into_inner().pop(out),
    };

    if got < bytes {
        // 仅在非门控模式下（后台音频时钟）欠载补零，并加 2ms 淡出防爆音；
        // 前台音频追视频模式下欠载立刻由门控线程 requestPause 接管，最多一帧过渡。
        out[got..].fill(0);
        ctx.underruns.fetch_add(1, Ordering::Relaxed);
        let fb = ctx.channels * 2;
        if got > 0 {
            let sr = ctx.sample_rate.max(1) as usize;
            let fade_frames = (sr / 500).min(got / fb).min(256);
            for f in 0..fade_frames {
                let pos = (got / fb) - 1 - f;
                let gain = f as f32 / fade_frames as f32;
                for c in 0..ctx.channels {
                    let idx = pos * fb + c * 2;
                    let v = i16::from_le_bytes([out[idx], out[idx + 1]]);
                    let scaled = (v as f32 * gain) as i16;
                    let b = scaled.to_le_bytes();
                    out[idx] = b[0];
                    out[idx + 1] = b[1];
                }
            }
        }
    }

    // 每次 pop 都是顺序进入 AAudio 队列的真实 PCM：累加到 popped_total_frames
    ctx.clock.popped_total_frames.fetch_add((got / (ctx.channels * 2)) as i64, Ordering::Relaxed);
    ctx.clock.played_frames_since_seek.store(
        ctx.clock.popped_total_frames.load(Ordering::Relaxed),
        Ordering::Relaxed,
    );

    ffi::AAUDIO_CALLBACK_RESULT_CONTINUE as i32
}

pub struct AudioOutput {
    ring: Arc<Mutex<Ring>>,
    pub clock: Arc<PlayClock>,
    underruns: Arc<AtomicU64>,
    sample_rate: u32,
    channels: u32,
    stream_ptr: Arc<Mutex<usize>>,
    cb_ptr: Arc<Mutex<usize>>,
    gate_paused: Arc<AtomicBool>,
    gate_stop: Arc<AtomicBool>,
}

unsafe impl Send for AudioOutput {}
unsafe impl Sync for AudioOutput {}

impl AudioOutput {
    pub fn open(sample_rate: u32, channel_count: u32) -> Result<Self, String> {
        let bytes_per_frame = channel_count as usize * 2;
        // 4 秒 PCM 环形缓冲：让音频余粮足以扛住边下边播的网络/解码抖动
        let capacity = (sample_rate as usize) * bytes_per_frame * 4;

        let ring = Arc::new(Mutex::new(Ring::new(capacity, bytes_per_frame)));
        let clock = PlayClock::new();
        clock.set_format(sample_rate, channel_count, 2);
        let underruns = Arc::new(AtomicU64::new(0));

        let cb_ctx = Box::new(CbCtx {
            ring: ring.clone(),
            clock: clock.clone(),
            underruns: underruns.clone(),
            channels: channel_count as usize,
            sample_rate,
            closed: AtomicBool::new(false),
            last_out_silent: AtomicBool::new(true),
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
            let real_buf = ffi::AAudioStream_getBufferSizeInFrames(stream).max(0);
            crate::mxprobe::log_public(&format!(
                "[Audio] AAudio burst={burst} 内部缓冲目标={target_buf} 实际={real_buf}帧 (初始延迟补偿={}ms，运行后按 getTimestamp 实测校准)",
                clock.internal_delay_us.load(Ordering::Relaxed) / 1000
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

            let stream_ptr = Arc::new(Mutex::new(stream as usize));
            let cb_ptr = Arc::new(Mutex::new(cb_raw as usize));
            let gate_paused = Arc::new(AtomicBool::new(false));
            let gate_stop = Arc::new(AtomicBool::new(false));

            // 独立门控线程：5ms 一次检查画面进度与音频队列位置，负责 requestPause / requestStart 与追赶安全阀。
            // 起播保护：初始立即 requestPause 硬件流，等 play() 的首帧回调（clk.set_paused(false)）或后台模式再放开，
            // 防止视频解码还没出首帧时声音自己提前唱了 1~3 秒。
            unsafe { ffi::AAudioStream_requestPause(stream) };
            clock.set_paused(true);
            {
                let ring_c = ring.clone();
                let clock_c = clock.clone();
                let sp_c = stream_ptr.clone();
                let gp_c = gate_paused.clone();
                let gs_c = gate_stop.clone();
                std::thread::spawn(move || {
                    while !gs_c.load(Ordering::Relaxed) && !clock_c.is_dead() {
                        apply_safety_valve(
                            &ring_c,
                            &clock_c,
                            &sp_c,
                            &gp_c,
                            sample_rate,
                            channel_count as usize,
                        );
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                });
            }

            Ok(Self {
                ring,
                clock,
                underruns,
                sample_rate,
                channels: channel_count,
                stream_ptr,
                cb_ptr,
                gate_paused,
                gate_stop,
            })
        }
    }

    /// 主动关闭音频输出流（幂等，可在任意线程调用）。
    /// AAudioStream_close 保证返回后回调不再执行，因此随后释放 cb_ctx 绝对安全。
    pub fn close_now(&self) {
        self.gate_stop.store(true, Ordering::Relaxed);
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
            Ok(mut r) => r.push(pcm, pts_us),
            Err(e) => e.into_inner().push(pcm, pts_us),
        };
        self.clock.note_written(n as u64, pts_us);
        n
    }


    /// 兼容外部调用入口（主门控已由独立 5ms 线程驱动，此处为空操作避免重复 requestPause/Start）
    pub fn tick_safety_valve(&self) {}

    pub fn audio_clock_position_us(&self) -> i64 {
        self.clock.audio_position_us()
    }

    /// 门控解除恢复时的轻量基准重置：Ring 与硬件队列均未丢弃，只更新时钟统计锚点
    fn reanchor_audio_pos_without_clear(&self, _approx_us: i64) {
        // 门控恢复：队列里的 PCM 原封不动继续播。更新硬件帧基准为「恢复前已播帧数」，
        // 保证 audio_position_us() 从暂停位置无缝继续累加硬件增量，绝不重置或跳变。
        self.clock.refresh_internal_delay(self.clock.sample_rate.load(Ordering::Relaxed).max(1) as i64);
        let current_audio_pos = self.clock.audio_position_us();
        self.clock.base_pts_us.store(current_audio_pos.max(0), Ordering::Relaxed);
        self.clock.real_speaking_us.store(current_audio_pos.max(0), Ordering::Relaxed);
        self.clock.last_smooth_pos_us.store(current_audio_pos.max(0), Ordering::Relaxed);
        self.clock.last_smooth_mono_ns.store(monotonic_nanos(), Ordering::Relaxed);
        self.clock.hw_played_snapshot.store(self.clock.last_hw_played_frames.load(Ordering::Relaxed), Ordering::Relaxed);
        self.clock.pop_snapshot.store(self.clock.popped_total_frames.load(Ordering::Relaxed), Ordering::Relaxed);
        self.clock.hw_query_mono_ns.store(monotonic_nanos(), Ordering::Relaxed);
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
        // requestFlush 清掉硬件队列里还没播的旧 PCM，防止 seek 后先听到一段上一位置的声音
        if let Ok(g) = self.stream_ptr.lock() {
            if *g != 0 {
                unsafe {
                    let _ = ffi::AAudioStream_requestFlush(*g as *mut ffi::AAudioStream);
                }
            }
        }
        if self.gate_paused.load(Ordering::Relaxed) {
            if let Ok(g) = self.stream_ptr.lock() {
                if *g != 0 {
                    unsafe { ffi::AAudioStream_requestStart(*g as *mut ffi::AAudioStream) };
                }
            }
            self.gate_paused.store(false, Ordering::Relaxed);
        }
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
        // 恢复时清理门控暂停标记并启动硬件流
        self.gate_paused.store(false, Ordering::Relaxed);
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
