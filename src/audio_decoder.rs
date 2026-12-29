// ==============================================================================
// 音频解码器 (MediaCodec → PCM → AAudio)
//
// 修复要点：
//   1. 使用 DataSourceGuard RAII 管理数据源上下文；setDataSourceCustom 后立即释放外层
//      AMediaDataSource 包装，SourceCtx 生命周期与解码线程一致，绝无泄漏/二次释放。
//   2. 暂停期间（clock.is_paused()）停止向环形缓冲写入并消费 seek，保证暂停时音画一致。
//   3. AudioOutput 生命周期由 AudioDecoder / player 共享持有并在停止时显式 close_now()，
//      不再把 AAudio 流永久泄漏在后台。
// ==============================================================================

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;

use crate::audio_out::AudioOutput;

pub struct AudioDecoder {
    stop: Arc<AtomicBool>,
    read_stop: Arc<AtomicBool>,
    seek_target_us: Arc<AtomicI64>,
    ended: Arc<AtomicBool>,
    pub output: Arc<AudioOutput>,
    buffer: Arc<crate::stream_source::SharedBuffer>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl AudioDecoder {
    pub fn start(
        buffer: Arc<crate::stream_source::SharedBuffer>,
        output: Arc<AudioOutput>,
        on_error: impl Fn(String) + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let read_stop = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(false));
        let stop_for_thread = stop.clone();
        let read_stop_for_thread = read_stop.clone();
        let ended_for_thread = ended.clone();
        let seek = Arc::new(AtomicI64::new(-1));
        let seek_for_thread = seek.clone();
        let out_for_thread = output.clone();
        let buffer_for_thread = buffer.clone();

        let handle = std::thread::spawn(move || {
            if let Err(e) = decode_loop(
                buffer_for_thread,
                out_for_thread,
                &stop_for_thread,
                read_stop_for_thread,
                &seek_for_thread,
                &ended_for_thread,
            ) {
                on_error(e);
            }
        });

        Self {
            stop,
            read_stop,
            seek_target_us: seek,
            ended,
            output,
            buffer,
            handle: Some(handle),
        }
    }

    /// 音频流是否已读到真正的末尾（EOS 且暂停/驻留中）。seek 后自动复位。
    pub fn has_ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    pub fn request_seek(&self, pts_us: i64) {
        self.ended.store(false, Ordering::Relaxed);
        self.seek_target_us.store(pts_us.max(0), Ordering::SeqCst);
        self.output.clear();
        self.output.clock.reseek_to(pts_us.max(0));
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.read_stop.store(true, Ordering::Relaxed);
        self.buffer.notify_all();
        self.output.clock.kill();
        self.output.close_now();
        if let Some(h) = self.handle.take() {
            std::thread::spawn(move || {
                let _ = h.join();
            });
        }
    }
}

/// 探测音频轨的真实格式：(采样率, 声道数)。
pub fn probe_format(
    buffer: Arc<crate::stream_source::SharedBuffer>,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> (i32, i32) {
    const DEFAULT: (i32, i32) = (48_000, 2);
    unsafe {
        let ex = crate::video_decoder::raw_extractor::AMediaExtractor_new();
        if ex.is_null() {
            return DEFAULT;
        }
        let Some(mut ds_guard) = crate::stream_source::create_data_source(buffer, cancel_flag) else {
            crate::video_decoder::raw_extractor::AMediaExtractor_delete(ex);
            return DEFAULT;
        };
        let r = crate::video_decoder::raw_extractor::AMediaExtractor_setDataSourceCustom(
            ex,
            ds_guard.as_ptr(),
        );
        ds_guard.release_outer();
        if r != 0 {
            crate::video_decoder::raw_extractor::AMediaExtractor_delete(ex);
            drop(ds_guard);
            return DEFAULT;
        }

        let tracks = crate::video_decoder::raw_extractor::AMediaExtractor_getTrackCount(ex);
        let mut out = DEFAULT;
        for i in 0..tracks {
            let fmt = crate::video_decoder::raw_extractor::AMediaExtractor_getTrackFormat(ex, i);
            if fmt.is_null() {
                continue;
            }
            let s = crate::video_decoder::raw_extractor::AMediaFormat_toString(fmt);
            let desc = if s.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(s).to_string_lossy().to_string()
            };
            if desc.contains("audio/") {
                if let Some(nn) = std::ptr::NonNull::new(fmt as *mut ndk_sys::AMediaFormat) {
                    let f = MediaFormat::from_ptr(nn);
                    out = (
                        f.i32("sample-rate").unwrap_or(DEFAULT.0),
                        f.i32("channel-count").unwrap_or(DEFAULT.1),
                    );
                }
                break;
            }
            crate::video_decoder::raw_extractor::AMediaFormat_delete(fmt);
        }

        crate::video_decoder::raw_extractor::AMediaExtractor_delete(ex);
        drop(ds_guard);
        if out.0 <= 0 || out.1 <= 0 {
            DEFAULT
        } else {
            out
        }
    }
}

fn decode_loop(
    buffer: Arc<crate::stream_source::SharedBuffer>,
    output: Arc<AudioOutput>,
    stop: &AtomicBool,
    read_stop: Arc<AtomicBool>,
    seek_target: &AtomicI64,
    ended_flag: &AtomicBool,
) -> Result<(), String> {

    unsafe {
        let ex = crate::video_decoder::raw_extractor::AMediaExtractor_new();
        if ex.is_null() {
            return Err("音频 AMediaExtractor_new 失败".into());
        }

        let mut ds_guard =
            match crate::stream_source::create_data_source(buffer.clone(), Some(read_stop.clone()))
            {
                Some(g) => g,
                None => {
                    crate::video_decoder::raw_extractor::AMediaExtractor_delete(ex);
                    return Err("音频创建 AMediaDataSource 失败".into());
                }
            };
        let r = crate::video_decoder::raw_extractor::AMediaExtractor_setDataSourceCustom(
            ex,
            ds_guard.as_ptr(),
        );
        ds_guard.release_outer();
        if r != 0 {
            crate::video_decoder::raw_extractor::AMediaExtractor_delete(ex);
            drop(ds_guard);
            return Err(format!("音频 setDataSourceCustom 失败: {r}"));
        }

        let tracks = crate::video_decoder::raw_extractor::AMediaExtractor_getTrackCount(ex);
        let mut audio_idx = None;
        let mut format = MediaFormat::new();

        for i in 0..tracks {
            let fmt = crate::video_decoder::raw_extractor::AMediaExtractor_getTrackFormat(ex, i);
            if fmt.is_null() {
                continue;
            }
            let s = crate::video_decoder::raw_extractor::AMediaFormat_toString(fmt);
            let desc = if s.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(s).to_string_lossy().to_string()
            };
            if desc.contains("audio/") {
                audio_idx = Some(i);
                if let Some(nn) = std::ptr::NonNull::new(fmt as *mut ndk_sys::AMediaFormat) {
                    format = MediaFormat::from_ptr(nn);
                }
                break;
            }
            crate::video_decoder::raw_extractor::AMediaFormat_delete(fmt);
        }

        let Some(aidx) = audio_idx else {
            crate::video_decoder::raw_extractor::AMediaExtractor_delete(ex);
            drop(ds_guard);
            return Err("没有找到音频轨".into());
        };
        crate::video_decoder::raw_extractor::AMediaExtractor_selectTrack(ex, aidx);

        let src_sample_rate = format.i32("sample-rate").unwrap_or(48000);
        let src_channels = format.i32("channel-count").unwrap_or(2);
        let mime = format
            .str("mime")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "audio/mp4a-latm".into());

        crate::mxprobe::log_public(&format!(
            "[Audio] 轨道格式 mime={mime} sample-rate={src_sample_rate} channels={src_channels}"
        ));

        if src_sample_rate > 0 && src_channels > 0 {
            output
                .clock
                .set_format(src_sample_rate as u32, src_channels as u32, 2);
        }

        let Some(codec) = MediaCodec::from_decoder_type(&mime) else {
            crate::video_decoder::raw_extractor::AMediaExtractor_delete(ex);
            drop(ds_guard);
            return Err(format!("找不到 {mime} 音频解码器"));
        };

        codec
            .configure(&format, None, MediaCodecDirection::Decoder)
            .map_err(|e| format!("音频 configure 失败: {e:?}"))?;
        codec.start().map_err(|e| format!("音频 start 失败: {e:?}"))?;

        crate::mxprobe::log_public(&format!("[Audio] 解码器就绪 mime={mime}"));

        let mut input_done = false;
        let mut output_done = false;
        let mut audio_ended = false;
        let timeout = Duration::from_millis(8);
        let mut first_pts: Option<i64> = None;
        let mut seek_drop_until_us: Option<i64> = None;
        let mut last_target_us: i64 = 0;
        let mut refill_watermark: u64 = 0; // 补水滞回水位：低于高水位即继续补水，到高水位后暂停送输入
        let mut pending_sample: Option<(i64, usize)> = None;
        let mut sample_buf: Vec<u8> = vec![0u8; 1024 * 1024];
        // seek 未完成时的重试状态：(目标 us, 首次发起时刻, 上次尝试时刻, 已试次数)
        let mut pending_seek: Option<(i64, std::time::Instant, std::time::Instant, u32)> = None;

        while !output_done && !stop.load(Ordering::Relaxed) {
            if stop.load(Ordering::Relaxed) || read_stop.load(Ordering::Relaxed) {
                read_stop.store(true, Ordering::Relaxed);
                buffer.notify_all();
                break;
            }

            // ---- seek 处理：外部新 seek 优先；旧 seek 若因数据未到失败，每 700ms 自动重试一次 ----
            let mut want_seek = seek_target.swap(-1, Ordering::SeqCst);
            if want_seek >= 0 {
                // 新外部 seek 覆盖旧 pending
                pending_seek = None;
            } else if let Some((target, first_at, last_try, cnt)) = pending_seek {
                if first_at.elapsed() > Duration::from_secs(15) || cnt >= 30 {
                    crate::mxprobe::log_public(&format!(
                        "[Audio][Seek] 目标 {target}us 重试 15s 仍未定位成功，放弃"
                    ));
                    pending_seek = None;
                } else if last_try.elapsed() >= Duration::from_millis(700) {
                    want_seek = target;
                    pending_seek = Some((
                        target,
                        first_at,
                        std::time::Instant::now(),
                        cnt + 1,
                    ));
                }
            }

            if want_seek >= 0 {
                const SEEK_TO_CLOSEST_SYNC: i32 = 2;
                let r = crate::video_decoder::raw_extractor::AMediaExtractor_seekTo(
                    ex,
                    want_seek,
                    SEEK_TO_CLOSEST_SYNC,
                );
                crate::mxprobe::log_public(&format!(
                    "[Audio][Seek] extractor.seekTo({want_seek}us) -> {r}"
                ));
                if r == 0 {
                    codec.flush().ok();
                    input_done = false;
                    audio_ended = false;
                    ended_flag.store(false, Ordering::Relaxed);
                    first_pts = None;
                    last_target_us = want_seek;
                    seek_drop_until_us = if want_seek > 0 { Some(want_seek) } else { None };
                    output.seek_to(want_seek);
                    pending_seek = None;
                    pending_sample = None;
                } else {
                    // 目标区域还没下到时返回非 0：记录待重试，同时让解码器不要被卡在未完成状态
                    pending_seek = match pending_seek {
                        Some((_, first_at, _, cnt)) => Some((
                            want_seek,
                            first_at,
                            std::time::Instant::now(),
                            cnt + 1,
                        )),
                        None => Some((
                            want_seek,
                            std::time::Instant::now(),
                            std::time::Instant::now(),
                            1,
                        )),
                    };
                }
            }

            // 运行音频追视频安全阀（落后画面超阈值时丢弃 Ring 中旧 PCM 追赶）
            output.tick_safety_valve();

            // 暂停时不推进解码，避免缓冲继续播放
            if output.clock.is_paused() && seek_drop_until_us.is_none() {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }

            // 若正在处于 seek 后需要丢弃旧 PCM 的阶段，不阻塞填充环形缓冲（输出侧已清空）
            // 滞回水位：低于 0.4s 开始大量灌入，灌到 2.5s（容量 4s）再暂停，给网络抖动留足余粮
            let cap_b = output.capacity_bytes();
            let high_water = cap_b * 5 / 8;      // 2.5s
            if refill_watermark == 0 {
                if output.buffered() < high_water {
                    refill_watermark = 1;
                }
            } else if output.buffered() >= high_water {
                refill_watermark = 0;
            }
            let allow_fill = refill_watermark != 0 || seek_drop_until_us.is_some();

            // ---- 送输入 ----
            if !input_done && allow_fill {
                if pending_sample.is_none() {
                    let n = crate::video_decoder::raw_extractor::AMediaExtractor_readSampleData(
                        ex,
                        sample_buf.as_mut_ptr(),
                        sample_buf.len(),
                    );
                    if n >= 0 {
                        pending_sample = Some((crate::video_decoder::raw_extractor::AMediaExtractor_getSampleTime(ex), n as usize));
                        crate::video_decoder::raw_extractor::AMediaExtractor_advance(ex);
                    } else {
                        let sample_time =
                            crate::video_decoder::raw_extractor::AMediaExtractor_getSampleTime(ex);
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
                            // 数据暂未就绪：完全不触碰 codec 输入槽（绝不塞 pts=0 的 0 字节假 AAC 帧）
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                }
                if !input_done {
                    if let Some((pts, len)) = pending_sample {
                        if sample_buf.len() >= len {
                            match codec.dequeue_input_buffer(Duration::from_millis(2)) {
                                Ok(DequeuedInputBufferResult::Buffer(mut buf)) => {
                                    let dst = buf.buffer_mut();
                                    let n = len.min(dst.len());
                                    std::slice::from_raw_parts_mut(dst.as_mut_ptr() as *mut u8, n)
                                        .copy_from_slice(&sample_buf[..n]);
                                    let pts_us = if pts >= 0 { pts as u64 } else { 0 };
                                    if codec.queue_input_buffer(buf, 0, n, pts_us, 0).is_ok() {
                                        pending_sample = None;
                                    }
                                }
                                Ok(DequeuedInputBufferResult::TryAgainLater) => {}
                                Err(e) => return Err(format!("音频 dequeue_input 失败: {e:?}")),
                            }
                        }
                    }
                }
            }

            // ---- 取输出 PCM ----
            match codec.dequeue_output_buffer(timeout) {
                Ok(DequeuedOutputBufferInfoResult::Buffer(buf)) => {
                    const BUFFER_FLAG_END_OF_STREAM: u32 = 4;
                    let eos = buf.info().flags() & BUFFER_FLAG_END_OF_STREAM != 0;
                    let pts_us = buf.info().presentation_time_us();

                    if let Some(target) = seek_drop_until_us {
                        if !eos && pts_us >= 0 && pts_us < target {
                            codec.release_output_buffer(buf, false).ok();
                            continue;
                        }
                        seek_drop_until_us = None;
                        output.seek_to(pts_us.max(last_target_us));
                        crate::mxprobe::log_public(&format!(
                            "[Audio][Seek] 落点到达 pts={pts_us}us（目标 {target}us）"
                        ));
                    }

                    if pts_us >= 0 && first_pts.is_none() {
                        first_pts = Some(pts_us);
                        output.clock.set_base_pts(pts_us);
                    }

                    // 严格使用 BufferInfo 给出的有效区间 [offset, offset+size)！
                    // ndk 的 buf.buffer() 返回整块分配容量，尾部未初始化/残留字节直接播放会产生爆音杂音。
                    let full = buf.buffer();
                    let info = buf.info();
                    let off_b = (info.offset().max(0) as usize).min(full.len());
                    let sz_b = (info.size().max(0) as usize).min(full.len().saturating_sub(off_b));
                    let pcm = &full[off_b..off_b + sz_b];
                    let mut off = 0usize;
                    while off < pcm.len() && !stop.load(Ordering::Relaxed) {
                        if seek_target.load(Ordering::SeqCst) >= 0 {
                            // 用户又发起了新 seek：立即中断本次写入，回到主循环处理最新目标
                            break;
                        }
                        output.tick_safety_valve();
                        if output.clock.is_paused() {
                            // 暂停期间等待恢复时重试（PCM 留在本地，不写不丢）
                            std::thread::sleep(Duration::from_millis(20));
                            continue;
                        }
                        // 计算当前子片起始采样点的精确 PTS（避免整块 PCM 共用同一个起始 pts 导致锚点阶梯误差）
                        let sub_pts_us = if pts_us >= 0 {
                            let bytes_per_frame = (src_channels.max(1) as usize) * 2;
                            let done_frames = (off / bytes_per_frame) as i64;
                            pts_us + done_frames * 1_000_000 / (src_sample_rate.max(1) as i64)
                        } else {
                            0
                        };
                        let n = output.write(&pcm[off..], sub_pts_us);
                        off += n;
                        if n == 0 {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }

                    codec.release_output_buffer(buf, false).ok();

                    if eos {
                        audio_ended = true;
                        ended_flag.store(true, Ordering::Relaxed);
                        crate::mxprobe::log_public(&format!(
                            "[Audio] 音频流读到 EOS（不退出解码线程，驻留等待可能的循环/seek） underrun={}",
                            output.underrun_count()
                        ));
                        // 驻留等待外部 seek 或 stop，不 break（否则循环播放/手动重播无法恢复）
                        loop {
                            if stop.load(Ordering::Relaxed) {
                                output_done = true;
                                break;
                            }
                            let s = seek_target.swap(-1, Ordering::SeqCst);
                            if s >= 0 {
                                // 交回给主循环统一处理 seek
                                seek_target.store(s, Ordering::SeqCst);
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputFormatChanged) => {
                    let new_fmt = codec.output_format();
                    let new_sr = new_fmt.i32("sample-rate").unwrap_or(0);
                    let new_ch = new_fmt.i32("channel-count").unwrap_or(0);
                    crate::mxprobe::log_public(&format!(
                        "[Audio] 输出格式变化: sample-rate={new_sr} channels={new_ch}"
                    ));
                    if new_sr > 0 && new_ch > 0 {
                        output.clock.set_format(new_sr as u32, new_ch as u32, 2);
                    }
                }
                Ok(DequeuedOutputBufferInfoResult::OutputBuffersChanged) => {}
                Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => {}
                Err(e) => return Err(format!("音频 dequeue_output 失败: {e:?}")),
            }
        }

        read_stop.store(true, Ordering::Relaxed);
        buffer.notify_all();
        codec.stop().ok();
        crate::video_decoder::raw_extractor::AMediaExtractor_delete(ex);
        drop(ds_guard);
        crate::mxprobe::log_public(&format!(
            "[Audio] 解码结束, underrun={}",
            output.underrun_count()
        ));
    }

    Ok(())
}
