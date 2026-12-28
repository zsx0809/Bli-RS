// ==============================================================================
// 边下边播数据源 (AMediaDataSource) —— 稀疏区间 + 优先下载版本
//
// 核心升级（针对真机实测「拖动进度条跳到未下载区域卡死」根治）：
//
// 1. 稀疏区间追踪（downloaded_ranges: Vec<(start, end_exclusive)>）：
//    旧版只记录一个 `available`（从 0 开始连续写到哪里）。一旦用户 seek 到 80%，
//    解码器去读文件后段（例如偏移 120MB），旧版 `readAt` 死等顺序下载慢慢爬到 120MB，
//    一卡就是 80 秒，画面僵死。
//    现在记录所有已落盘的字节区间，`readAt` 只检查**当前请求区间**是否已下好：
//      · 已下好   → 立即用常驻 `File` 句柄 pread 返回（零额外 open/metadata 系统调用）
//      · 未下好   → 把 offset 写入 `priority_offset` 原子量并 notify_all，
//                   下载线程立刻放下顺序下载、优先去拉 `[offset, offset+4MB)` 这一段！
//      · 下完(EOF)→ 全片已 finished 且区间已到末尾时返回 0（真实 EOF），绝不提前 EOS。
//
// 2. readAt 语义严格遵循 AOSP MPEG4Extractor：
//    AOSP 大量 `readAt(...) != requested_size → return ERROR_IO`（会导致流式解析永久失败
//    或把下一个 moof 找不到误判成 EOS）。因此未凑满请求字节且未到真实 EOF 时持续等待，
//    只有全片下完或取消/失败后才返回短读 / 0 / -1。
//
// 3. 生命周期：
//    SourceCtx 由 DataSourceGuard 的 Arc 持有，setDataSourceCustom 返回后立即 delete
//    外层 AMediaDataSource 包装指针（AOSP 内部已拷贝回调函数指针与 userdata）。
//    close 回调为空操作，绝不二次释放或漏释放。
// ==============================================================================

use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub struct SharedBuffer {
    inner: Mutex<BufState>,
    cv: Condvar,
    /// 解码器最急需读取的文件偏移（下载线程据此优先下载）
    pub priority_offset: AtomicU64,
    /// 解码器上次请求的位置（供下载线程判断跳转距离）
    last_requested_offset: AtomicU64,
    /// 解码器 seek 代数：每次 seek 递增，令阻塞在旧位置 `wait_for_span` 的 readAt 立即让出
    pub seek_gen: AtomicU64,
    /// 常驻读文件句柄（pread 原子定位，线程安全；文件未创建前为 None）
    reader_file: Mutex<Option<Arc<std::fs::File>>>,
}

struct BufState {
    known_total: Option<u64>,
    /// 已落盘区间 [start, end)，已合并相邻区间并按 start 升序排列
    ranges: Vec<(u64, u64)>,
    finished: bool,
    failed: bool,
    stopped: bool,
    path: std::path::PathBuf,
}

impl SharedBuffer {
    pub fn new(path: std::path::PathBuf, known_total: Option<u64>) -> Arc<Self> {
        let f = std::fs::File::open(&path).ok().map(Arc::new);
        Arc::new(Self {
            inner: Mutex::new(BufState {
                known_total,
                ranges: Vec::new(),
                finished: false,
                failed: false,
                stopped: false,
                path,
            }),
            cv: Condvar::new(),
            priority_offset: AtomicU64::new(0),
            last_requested_offset: AtomicU64::new(0),
            seek_gen: AtomicU64::new(0),
            reader_file: Mutex::new(f),
        })
    }

    pub fn bump_seek_gen(&self) {
        self.seek_gen.fetch_add(1, Ordering::SeqCst);
        self.cv.notify_all();
    }

    pub fn set_total(&self, total: u64) {
        if total == 0 {
            return;
        }
        if let Ok(mut s) = self.inner.lock() {
            s.known_total = Some(total);
        }
        self.cv.notify_all();
    }

    pub fn cancel(&self) {
        if let Ok(mut s) = self.inner.lock() {
            s.stopped = true;
        }
        self.cv.notify_all();
    }

    pub fn notify_all(&self) {
        self.cv.notify_all();
    }

    pub fn set_priority_offset(&self, off: u64) {
        self.priority_offset.store(off, Ordering::SeqCst);
        self.cv.notify_all();
    }

    pub fn priority(&self) -> u64 {
        self.priority_offset.load(Ordering::SeqCst)
    }

    /// 下载线程上报「写入了 [start, end) 这段字节」（支持任意区间乱序写入）
    pub fn mark_range_written(&self, start: u64, end: u64) {
        if end <= start {
            return;
        }
        if let Ok(mut s) = self.inner.lock() {
            s.ranges.push((start, end));
            merge_ranges(&mut s.ranges);
        }
        self.cv.notify_all();
    }

    /// 查询某个偏移处已经下载好的连续可读字节上界（若未下载返回 0）
    pub fn readable_end_at(&self, offset: u64) -> Option<u64> {
        let s = match self.inner.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        for &(st, en) in &s.ranges {
            if st <= offset && offset < en {
                return Some(en);
            }
            if st > offset {
                break;
            }
        }
        None
    }

    /// 查找严格位于 `after` 之后的下一个已下载区间的起点（用于避免下载区间撞上后面的已下载段）
    pub fn next_covered_start(&self, after: u64) -> Option<u64> {
        let s = match self.inner.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let mut best: Option<u64> = None;
        for &(st, en) in &s.ranges {
            if en <= after {
                continue;
            }
            let start = st.max(after);
            best = Some(best.map_or(start, |b| b.min(start)));
            break;
        }
        best
    }

    /// 已下好的连续前缀长度（从 0 起连续的字节数）
    pub fn contiguous_prefix(&self) -> u64 {
        let s = match self.inner.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if let Some(&(st, en)) = s.ranges.first() {
            if st == 0 {
                return en;
            }
        }
        0
    }

    pub fn is_finished(&self) -> bool {
        match self.inner.lock() {
            Ok(g) => g.finished,
            Err(e) => e.into_inner().finished,
        }
    }

    pub fn is_failed(&self) -> bool {
        match self.inner.lock() {
            Ok(g) => g.failed,
            Err(e) => e.into_inner().failed,
        }
    }

    pub fn advance_to(&self, absolute_pos: u64) {
        self.mark_range_written(0, absolute_pos);
    }

    pub fn advance(&self, n: u64) {
        let p = self.contiguous_prefix();
        self.mark_range_written(0, p.saturating_add(n));
    }

    pub fn finish(&self, total: u64) {
        if let Ok(mut s) = self.inner.lock() {
            let target = s.known_total.unwrap_or(total).max(total);
            let real = std::fs::metadata(&s.path).map(|m| m.len()).unwrap_or(target);
            let end = target.min(real.max(total)).max(total);
            s.known_total = Some(end);
            s.ranges = vec![(0, end)];
            s.finished = true;
        }
        // 文件已完成：确保读句柄指向最终完整文件
        self.invalidate_reader_cache();
        self.cv.notify_all();
    }

    pub fn fail(&self) {
        if let Ok(mut s) = self.inner.lock() {
            s.failed = true;
        }
        self.cv.notify_all();
    }

    fn invalidate_reader_cache(&self) {
        if let Ok(mut g) = self.reader_file.lock() {
            *g = None;
        }
    }

    fn get_reader(&self, path: &std::path::Path) -> Option<Arc<std::fs::File>> {
        if let Ok(mut g) = self.reader_file.lock() {
            if let Some(f) = g.as_ref() {
                return Some(f.clone());
            }
            if let Ok(f) = std::fs::File::open(path) {
                let af = Arc::new(f);
                *g = Some(af.clone());
                return Some(af);
            }
        }
        None
    }

    fn has_span(s: &BufState, offset: u64, size: usize) -> bool {
        if size == 0 {
            return true;
        }
        let want_end = offset.saturating_add(size as u64);
        for &(st, en) in &s.ranges {
            if st <= offset && en >= want_end {
                return true;
            }
            if st > offset {
                break;
            }
        }
        false
    }

    /// 返回 (是否区间就绪, 是否真EOF, 是否取消或硬失败)
    fn wait_for_span(&self, offset: u64, size: usize, stop_flag: Option<&AtomicBool>, start_gen: u64) -> (bool, bool, bool) {
        let mut s = match self.inner.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let mut last_progress_bytes = total_downloaded_bytes(&s);
        let mut last_progress_at = Instant::now();
        let mut last_log_at = Instant::now() - Duration::from_secs(5);

        loop {
            if self.seek_gen.load(Ordering::SeqCst) != start_gen {
                // 发生新的 seek：立即放弃旧偏移的阻塞等待，让上层去 seek 新目标
                return (false, false, true);
            }
            if s.stopped || stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
                return (false, false, true);
            }
            if s.failed {
                return (false, false, true);
            }

            // 区间已完全就绪 → 立即返回
            if Self::has_span(&s, offset, size) {
                return (true, false, false);
            }

            // 全片已下载完成，请求区间超出末尾 → 真实 EOF
            if s.finished {
                return (false, true, false);
            }

            let done_bytes = total_downloaded_bytes(&s);
            if done_bytes > last_progress_bytes {
                last_progress_bytes = done_bytes;
                last_progress_at = Instant::now();
            }
            // 注意：绝不因为超时而提前返回！
            // AOSP fragmentedRead 把 readAt < size 一律视为 EOF / IO 错误，一旦返回错值，
            // 提取器内部游标状态被破坏就永远卡死或提前连播。只要下载线程还在推进或网络还没彻底失败，
            // 就在这里等它把这一段字节送来。每 5 秒打一条日志便于诊断下载器状态。
            if last_progress_at.elapsed() >= Duration::from_secs(5)
                && last_log_at.elapsed() >= Duration::from_secs(5)
            {
                last_log_at = Instant::now();
                crate::mxprobe::log_public(&format!(
                    "[StreamSource] readAt 等待数据 off={offset} size={size}（已等 {}s，priority={}, prefix={}）",
                    last_progress_at.elapsed().as_secs(),
                    self.priority(),
                    self.contiguous_prefix()
                ));
            }

            let (guard, _) = match self.cv.wait_timeout(s, Duration::from_millis(200)) {
                Ok(v) => v,
                Err(e) => e.into_inner(),
            };
            s = guard;
        }
    }
}

fn total_downloaded_bytes(s: &BufState) -> u64 {
    s.ranges.iter().map(|(st, en)| en.saturating_sub(*st)).sum()
}

fn merge_ranges(ranges: &mut Vec<(u64, u64)>) {
    if ranges.is_empty() {
        return;
    }
    ranges.sort_unstable_by_key(|r| r.0);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for &(st, en) in ranges.iter() {
        if let Some(last) = merged.last_mut() {
            if st <= last.1 {
                last.1 = last.1.max(en);
                continue;
            }
        }
        merged.push((st, en));
    }
    *ranges = merged;
}

struct SourceCtx {
    buf: Arc<SharedBuffer>,
    stop_flag: Option<Arc<AtomicBool>>,
}

unsafe extern "C" fn ds_read_at(
    userdata: *mut std::ffi::c_void,
    offset: i64,
    buffer: *mut std::ffi::c_void,
    size: usize,
) -> isize {
    if userdata.is_null() || buffer.is_null() {
        return -1;
    }
    if size == 0 {
        return 0;
    }
    if offset < 0 {
        return -1;
    }
    let ctx = &*(userdata as *const SourceCtx);
    let off = offset as u64;

    // 立刻把急需读取的位置告诉下载器：如果尚未下载，下载器会优先拉这一段
    ctx.buf.last_requested_offset.store(off, Ordering::Relaxed);
    if ctx.buf.readable_end_at(off).map(|en| en < off + size as u64).unwrap_or(true) {
        ctx.buf.set_priority_offset(off);
    }

    let start_gen = ctx.buf.seek_gen.load(Ordering::SeqCst);
    let (ready, true_eof, cancelled) =
        ctx.buf.wait_for_span(off, size, ctx.stop_flag.as_deref(), start_gen);
    // 若因新的 seek 而中断旧偏移读取，返回 -1（IO 重试语义）而非 0，避免被 extractor 当作 EOF
    if ctx.buf.seek_gen.load(Ordering::SeqCst) != start_gen {
        return -1;
    }

    let path = match ctx.buf.inner.lock() {
        Ok(s) => s.path.clone(),
        Err(e) => e.into_inner().path.clone(),
    };

    if ready {
        let Some(file) = ctx.buf.get_reader(&path) else {
            return -1;
        };
        let slice = std::slice::from_raw_parts_mut(buffer as *mut u8, size);
        let mut got = 0usize;
        while got < size {
            match file.read_at(&mut slice[got..], off + got as u64) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        return if got > 0 { got as isize } else { -1 };
    }

    if true_eof {
        // 全片确实已下载完成（finished=true）：区间内若还有剩余字节就返回剩余字节，否则返回 0（真 EOF）
        if let Some(en) = ctx.buf.readable_end_at(off) {
            if off < en {
                let to_read = ((en - off) as usize).min(size);
                if let Some(file) = ctx.buf.get_reader(&path) {
                    let slice = std::slice::from_raw_parts_mut(buffer as *mut u8, to_read);
                    if let Ok(n) = file.read_at(slice, off) {
                        if n > 0 {
                            return n as isize;
                        }
                    }
                }
            }
        } else if off == 0 && size > 0 {
            // 极小空文件兜底
            return 0;
        }
        // 检查 off 是否刚好等于 known_total（文件最末尾 EOF 探测）
        let is_at_total = {
            let s = ctx.buf.inner.lock().unwrap_or_else(|e| e.into_inner());
            s.known_total.map(|t| off >= t).unwrap_or(false) && s.finished
        };
        let _ = is_at_total;
        return 0;
    }

    // 非真 EOF（取消/失败/超时）：返回 -1 表示本次读出错。视频/音频解码循环已改为遇到 -1 时
    // 只要 !is_finished() 就不发送 EOS，而是 sleep 后重试同一 sample，不会把解析器永久毒化成 EOF！
    if cancelled {
        return 0;
    }
    -1
}

unsafe extern "C" fn ds_get_size(userdata: *mut std::ffi::c_void) -> isize {
    if userdata.is_null() {
        return -1;
    }
    let ctx = &*(userdata as *const SourceCtx);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        {
            let s = match ctx.buf.inner.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if let Some(t) = s.known_total {
                if t > 0 {
                    return t as isize;
                }
            }
            if s.stopped || s.failed {
                return -1;
            }
        }
        if Instant::now() >= deadline {
            return -1;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

unsafe extern "C" fn ds_get_available_size(
    userdata: *mut std::ffi::c_void,
    offset: i64,
) -> isize {
    if userdata.is_null() {
        return 0;
    }
    let ctx = &*(userdata as *const SourceCtx);
    let off = offset.max(0) as u64;
    match ctx.buf.readable_end_at(off) {
        Some(en) => (en - off) as isize,
        None => 0,
    }
}

unsafe extern "C" fn ds_close(_userdata: *mut std::ffi::c_void) {}

pub struct DataSourceGuard {
    ds: *mut ndk_sys::AMediaDataSource,
    _keep_alive: Arc<SourceCtx>,
}

unsafe impl Send for DataSourceGuard {}

impl DataSourceGuard {
    pub fn as_ptr(&self) -> *mut ndk_sys::AMediaDataSource {
        self.ds
    }

    pub fn release_outer(&mut self) {
        if !self.ds.is_null() {
            unsafe { ndk_sys::AMediaDataSource_delete(self.ds) };
            self.ds = std::ptr::null_mut();
        }
    }
}

impl Drop for DataSourceGuard {
    fn drop(&mut self) {
        self.release_outer();
    }
}

pub fn create_data_source(
    buf: Arc<SharedBuffer>,
    stop_flag: Option<Arc<AtomicBool>>,
) -> Option<DataSourceGuard> {
    unsafe {
        let ds = ndk_sys::AMediaDataSource_new();
        if ds.is_null() {
            return None;
        }
        let ctx = Arc::new(SourceCtx {
            buf,
            stop_flag,
        });
        let userdata = Arc::as_ptr(&ctx) as *mut std::ffi::c_void;

        ndk_sys::AMediaDataSource_setUserdata(ds, userdata);
        ndk_sys::AMediaDataSource_setReadAt(ds, Some(ds_read_at));
        ndk_sys::AMediaDataSource_setGetSize(ds, Some(ds_get_size));
        ndk_sys::AMediaDataSource_setGetAvailableSize(ds, Some(ds_get_available_size));
        ndk_sys::AMediaDataSource_setClose(ds, Some(ds_close));

        Some(DataSourceGuard {
            ds,
            _keep_alive: ctx,
        })
    }
}
