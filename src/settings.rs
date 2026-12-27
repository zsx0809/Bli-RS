// ==============================================================================
// 极简设置持久化
//
// 需求只有"自动播放开关"这一个布尔值，不值得引入 serde + 独立 json 文件，
// 更不值得上 SharedPreferences（那要走 JNI，还得让 hasCode=false 的
// NativeActivity 去 find_class 一个 Java 类）。
//
// 方案：应用私有目录下一个 key=value 文本文件。
//   优点：零依赖、纯 native、进程重启即生效、出问题能直接 cat 出来看。
//   缺点：不支持嵌套结构 —— 目前也不需要。
// ==============================================================================

use std::collections::HashMap;
use std::sync::Mutex;

static CACHE: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn file_path() -> std::path::PathBuf {
    // filesDir 比 cacheDir 合适：后者会被系统在空间不足时清掉，
    // 而用户设置被清掉是很糟的体验。
    let base = crate::android_window::files_dir()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/data/data/com.bli.rs/files"));
    let _ = std::fs::create_dir_all(&base);
    base.join("settings.conf")
}

fn load() -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(file_path()) {
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                // 值**绝不 trim**：cookie 里的 SESSDATA 是 base64，尾部 '=' 被 trim 掉会导致凭据损坏！
                map.insert(k.trim().to_string(), v.to_string());
            }
        }
    }
    map
}

fn with_cache<T>(f: impl FnOnce(&mut HashMap<String, String>) -> T) -> T {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(load());
    }
    f(guard.as_mut().unwrap())
}

fn persist(map: &HashMap<String, String>) {
    use std::io::Write;
    let mut out = String::new();
    for (k, v) in map {
        if k.contains('\n') || k.contains('=') || v.contains('\n') {
            continue;
        }
        out.push_str(&format!("{k}={v}\n"));
    }
    // 原子写：先写同目录临时文件并 flush，再 rename 覆盖，杜绝中途杀进程把 settings.conf 写成半截
    let target = file_path();
    let tmp = target.with_extension("conf.tmp");
    let write_ok = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(out.as_bytes())?;
        f.sync_all().ok();
        std::fs::rename(&tmp, &target)?;
        Ok(())
    })()
    .is_ok();
    if !write_ok {
        let _ = std::fs::remove_file(&tmp);
        crate::mxprobe::log_public("[Settings] 原子写 settings.conf 失败");
    }
}

pub fn get_bool(key: &str, default: bool) -> bool {
    with_cache(|m| match m.get(key) {
        Some(v) => v == "true" || v == "1",
        None => default,
    })
}

pub fn set_bool(key: &str, value: bool) {
    with_cache(|m| {
        m.insert(key.to_string(), value.to_string());
        persist(m);
    });
}

pub fn get_string(key: &str) -> String {
    with_cache(|m| m.get(key).cloned().unwrap_or_default())
}

pub fn set_string(key: &str, value: &str) {
    with_cache(|m| {
        m.insert(key.to_string(), value.to_string());
        persist(m);
    });
}

pub fn remove(key: &str) {
    with_cache(|m| {
        m.remove(key);
        persist(m);
    });
}

pub fn get_u64(key: &str) -> u64 {
    get_string(key).parse().unwrap_or(0)
}

pub fn set_u64(key: &str, value: u64) {
    set_string(key, &value.to_string());
}
