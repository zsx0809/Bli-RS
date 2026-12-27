// ==============================================================================
// 边下边播数据源 (AMediaDataSource)
//
// 与 AOSP MediaExtractor / MPEG4Extractor / SampleTable 的契约（源码逐行核对）：
//
// 1. readAt(offset, buf, size) **必须尽量一次读满 size 字节**。
//    AOSP 的 MPEG4Extractor / SampleTable 里到处是：
//      `if (mDataSource->readAt(off, hdr, 8) < 8) return ERROR_IO;`
//    也就是说：只要当前只下载了 4 字节就急着把 4 字节返回给它，解析器会把这
//    当成**永久性 I/O 错误**中止初始化（mInitCheck = ERROR_IO，不可恢复），
//    外部表现就是 `setDataSourceCustom 失败: -10000`，卡在封面！
//    同样，在 moof 边界查找时 `readAt < 8` 会被误判为"全片结束"从而触发提前连播。
//    因此正确语义是：**数据没下到这里就阻塞等待下载推进**，直到：
//      · 凑满 size 字节        → 返回 size
//      · 全片已下载完成且剩余不足 size → 返回实际剩余字节（真实 EOF 的短读）
//      · offset 已在末尾且全片已完成   → 返回 0（真正的 EOF，只有这时才返回 0！）
//      · 下载彻底失败 / 被取消   → 返回 -1
//
// 2. getSize() 必须返回**已知的总字节数**（来自 HTTP Content-Range）。
//    AOSP `NdkDataSource::getSize` 不管回调返回什么都会写进 `*size` 并返回 OK。
//    如果回调返回 0（未知长度），解析器就认为这是一个 **0 字节的空文件** 直接失败。
//    因此 `set_total` 会在探测出 Content-Length 后立刻写入，这里也会短暂等待它就绪。
//
// 3. getAvailableSize(offset) 只报告**当前已经落盘**的可读字节数，绝不能报全片大小。
//
// 4. 生命周期：
//    AOSP `AMediaExtractor_setDataSourceCustom` 内部会 new 一个 `NdkDataSource`，
//    把回调函数指针与 `userdata` **拷贝**过去，但我们传入的 `AMediaDataSource*` 本身
//    并不会被 extractor 接管（析构时它 delete 的是自己内部 new 的那份）。
//    更麻烦的是 `NuMediaExtractor::initMediaExtractor` 若中途失败，内部 `mDataSource`
//    不赋值 → 它持有的那份 `NdkDataSource` 析构 → `close()` 回调**不保证被调用**。
//    因此：
//      · `SourceCtx` 用 `Arc` 包进闭包共享所有权，由 Rust 侧 RAII 守卫释放，
//        `close` 回调只做幂等标记，绝不手动 `Box::from_raw`（杜绝泄漏与 double-free）。
//      · 外层 `AMediaDataSource*` 在 `setDataSourceCustom` 返回后由调用方立即
//        `AMediaDataSource_delete`（内部已拷贝回调函数指针与 userdata）。
// ==============================================================================

use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub struct SharedBuffer {
    inner: Mutex<BufState>,
    cv: Condvar,
}

struct BufState {
    known_total: Option<u64>,
    /// 从文件头开始连续已落盘的字节数
    available: u64,
    finished: bool,
    failed: bool,
    stopped: bool,
    total: Option<u64>,
    path: std::path::PathBuf,
}

impl SharedBuffer {
    pub fn new(path: std::path::PathBuf, known_total: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(BufState {
                known_total,
                available: 0,
                finished: false,
                failed: false,
                stopped: false,
                total: known_total,
                path,
            }),
            cv: Condvar::new(),
        })
    }

    pub fn set_total(&self, total: u64) {
        if total == 0 {
            return;
        }
        if let Ok(mut s) = self.inner.lock() {
            s.known_total = Some(total);
            s.total = Some(total);
            if s.available > total {
                s.available = total;
            }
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

    pub fn available_now(&self) -> u64 {
        match self.inner.lock() {
            Ok(g) => g.available,
            Err(e) => e.into_inner().available,
        }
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

    /// 单调推进已落盘位置（只增不减，且不超过已知总长度）。
    pub fn advance_to(&self, absolute_pos: u64) {
        if let Ok(mut s) = self.inner.lock() {
            let mut next = s.available.max(absolute_pos);
            if let Some(t) = s.known_total {
                next = next.min(t);
            }
            s.available = next;
        }
        self.cv.notify_all();
    }

    /// 兼容旧接口：增量推进
    pub fn advance(&self, n: u64) {
        let cur = self.available_now();
        self.advance_to(cur.saturating_add(n));
    }

    pub fn finish(&self, total: u64) {
        if let Ok(mut s) = self.inner.lock() {
            let real_len = std::fs::metadata(&s.path).map(|m| m.len()).unwrap_or(total);
            let final_total = if s.known_total.is_some() {
                total
            } else {
                real_len.max(total)
            };
            s.known_total = Some(final_total);
            s.total = Some(final_total);
            s.available = final_total;
            s.finished = true;
        }
        self.cv.notify_all();
    }

    pub fn fail(&self) {
        if let Ok(mut s) = self.inner.lock() {
            s.failed = true;
        }
        self.cv.notify_all();
    }

    /// 同步文件真实大小（只增不减，不超过已知总长）
    fn sync_file_len(s: &mut BufState) {
        if let Ok(meta) = std::fs::metadata(&s.path) {
            let real = meta.len();
            if real > s.available {
                s.available = real;
            }
        }
        if let Some(t) = s.known_total {
            if s.available > t {
                s.available = t;
            }
        }
    }

    /// 阻塞直到 `[offset, offset+size)` 数据全部就绪，或到达真实 EOF / 失败 / 停止。
    /// 返回：(当前可读边界, 是否已结束, 是否异常失败)
    fn wait_for_span(&self, offset: u64, size: usize, stop_flag: Option<&AtomicBool>) -> (u64, bool, bool) {
        let mut s = match self.inner.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let want_end = offset.saturating_add(size as u64);
        let mut last_avail = s.available;
        let mut last_progress_at = Instant::now();

        loop {
            Self::sync_file_len(&mut s);

            if s.available != last_avail {
                last_avail = s.available;
                last_progress_at = Instant::now();
            }

            if s.stopped || stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false) {
                return (s.available, true, true);
            }
            if s.failed {
                return (s.available, s.finished, true);
            }

            let enough = s.available >= want_end
                || (s.known_total.is_some() && s.available >= s.known_total.unwrap())
                || s.finished;
            if enough {
                return (s.available, s.finished, false);
            }

            // 兜底停滞超时：30 秒一个字节都没涨才放弃（网络切换/断流恢复正常远小于 30 秒）
            if last_progress_at.elapsed() > Duration::from_secs(30) {
                crate::mxprobe::log_public(&format!(
                    "[StreamSource] 读取 offset={offset} 停滞超过 30s（可用 {} 字节），判定数据源停滞",
                    s.available
                ));
                return (s.available, s.finished, true);
            }

            let (guard, _) = match self
                .cv
                .wait_timeout(s, Duration::from_millis(200))
            {
                Ok(v) => v,
                Err(e) => e.into_inner(),
            };
            s = guard;
        }
    }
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

    let (avail, finished, failed) =
        ctx.buf.wait_for_span(off, size, ctx.stop_flag.as_deref());
    if off >= avail {
        if failed && !finished {
            return -1;
        }
        // 真 EOF / 会话停止 / 下完后的越界读取 → 0 表示流结束
        return 0;
    }

    let path = {
        match ctx.buf.inner.lock() {
            Ok(s) => s.path.clone(),
            Err(e) => e.into_inner().path.clone(),
        }
    };
    let Ok(file) = std::fs::File::open(&path) else {
        return -1;
    };

    let to_read = (avail - off).min(size as u64) as usize;
    // 防御：超过已知总长度的部分绝不返回
    let slice = std::slice::from_raw_parts_mut(buffer as *mut u8, to_read);
    let mut got = 0usize;
    while got < to_read {
        match file.read_at(&mut slice[got..], off + got as u64) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    if got > 0 {
        got as isize
    } else if finished {
        0
    } else {
        -1
    }
}

unsafe extern "C" fn ds_get_size(userdata: *mut std::ffi::c_void) -> isize {
    if userdata.is_null() {
        return -1;
    }
    let ctx = &*(userdata as *const SourceCtx);
    // 最多等 5 秒让 probe_content_length 把总长度写进来（正常起播前已写好，直接命中）
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        {
            let s = match ctx.buf.inner.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            if let Some(t) = s.known_total.or(s.total) {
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
    let mut s = match ctx.buf.inner.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    SharedBuffer::sync_file_len(&mut s);
    if s.available > off {
        (s.available - off) as isize
    } else {
        0
    }
}

// close 回调故意为空实现：
// SourceCtx 由解码器里的 SharedDataSourceGuard 的 Arc 持有并在 drop 时自动回收，
// 这样无论 AOSP 内部 NdkDataSource 是否调用 close、调用几次都不会泄漏或二次释放。
unsafe extern "C" fn ds_close(_userdata: *mut std::ffi::c_void) {}

/// RAII 句柄：持有 `AMediaDataSource*`（可提前 delete 外部指针）与 `SourceCtx` 的强引用。
pub struct DataSourceGuard {
    ds: *mut ndk_sys::AMediaDataSource,
    _keep_alive: Arc<SourceCtx>,
}

// 只在单个解码线程内使用；指针仅在创建它的线程上 delete，不做跨线程共享。
unsafe impl Send for DataSourceGuard {}

impl DataSourceGuard {
    pub fn as_ptr(&self) -> *mut ndk_sys::AMediaDataSource {
        self.ds
    }
}

impl Drop for DataSourceGuard {
    fn drop(&mut self) {
        // 注意：调用方通常在 setDataSourceCustom 成功后就已经把外层 ds delete 掉了
        // 并把 self.ds 置为 null_mut()。这里只负责兜底未移交的情况。
        if !self.ds.is_null() {
            unsafe { ndk_sys::AMediaDataSource_delete(self.ds) };
            self.ds = std::ptr::null_mut();
        }
    }
}

/// 创建数据源并返回 RAII 守卫。
/// 调用方在 `AMediaExtractor_setDataSourceCustom` 返回后**立即调用 `release_outer()`**
/// 删除外层 `AMediaDataSource` 结构体（内部 NdkDataSource 已拷贝回调指针，不受影响），
/// 而 `SourceCtx` 继续由守卫持有直到解码结束。
pub fn create_data_source(buf: Arc<SharedBuffer>, stop_flag: Option<Arc<AtomicBool>>) -> Option<DataSourceGuard> {
    unsafe {
        let ds = ndk_sys::AMediaDataSource_new();
        if ds.is_null() {
            return None;
        }
        let ctx = Arc::new(SourceCtx { buf, stop_flag });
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

impl DataSourceGuard {
    /// 外层 AMediaDataSource 已被 extractor 拷贝内部字段，立即释放外层包装结构，
    /// 后续由 guard 继续保有 SourceCtx 直到本函数所在解码器析构。
    pub fn release_outer(&mut self) {
        if !self.ds.is_null() {
            unsafe { ndk_sys::AMediaDataSource_delete(self.ds) };
            self.ds = std::ptr::null_mut();
        }
    }
}
