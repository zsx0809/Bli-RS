// ==============================================================================
// Android 窗口级配置：系统手势排除区 (System Gesture Exclusion Rects)
//
// 问题：
//   Android 10+ 手势导航把屏幕左右各约 20dp 划给"系统返回"，应用层收不到
//   这块的触摸事件。实测从 x=6px 起手右滑，App 直接被切到后台 ——
//   抽屉的左边缘手势因此完全不可用。
//
// 解决：
//   Window.setSystemGestureExclusionRects(List<Rect>) 可以让应用声明
//   "这块区域不要被系统抢占"。单边配额 200dp，我们只需一条 32dp 窄条。
//
//   本项目 hasCode=false、没有 Java 类，所以直接走 JNI 反射调用框架 API：
//     activity.getWindow().getDecorView().setSystemGestureExclusionRects(list)
//   Rect / ArrayList 都在 android.jar 里，运行时必然存在。
//
//   用 jni crate 而非手写 vtable：手写 JNI 函数表有上百个字段，
//   顺序错一个就是静默崩溃，不值这个风险。
//
// 时序：
//   界面打开时登记排除区；抽屉展开期间解除排除 —— 抽屉已经在前台，
//   此时用户从边缘右滑的意图是"关闭抽屉"，应该交还给系统返回。
// ==============================================================================

#[cfg(target_os = "android")]
mod imp {
    use jni::objects::{JObject, JValue};
    use jni::JavaVM;
    use std::ffi::c_void;
    use std::sync::Mutex;

    struct Ctx {
        vm: JavaVM,
        activity: *mut c_void,
    }

    unsafe impl Send for Ctx {}
    unsafe impl Sync for Ctx {}

    /// ★ 必须是 Mutex 可覆盖，不能是 OnceLock！
    ///
    /// Activity 被系统销毁重建时（切后台被回收、配置变更、从最近任务恢复），
    /// 系统会在**同一进程**里用新的 Activity 实例重新调一次 android_main。
    /// 这时旧的 activity jobject 已经指向一个死掉的窗口：
    ///   - 拿它 new SurfaceView → addView 到旧 decorView → Surface 永远不创建
    ///     → 播放卡在「等待渲染表面超时」
    ///   - 拿它 getWindow().setFormat(TRANSLUCENT) → 失败返回 false
    ///     → Slint 窗口表面不透明，视频层被整个盖住（黑屏）
    ///
    /// OnceLock::set 第二次是静默失败，于是这些症状全都出现。
    static CTX: Mutex<Option<Ctx>> = Mutex::new(None);

    /// AndroidApp 内部是 Arc<RwLock<..>>，可以安全 clone 并长期持有。
    /// 同样必须可覆盖：重建后的 AndroidApp 才是新 Activity 的。
    static APP: Mutex<Option<slint::android::AndroidApp>> = Mutex::new(None);

    /// 由 android_main 在启动时登记 JVM 与 Activity（均来自 AndroidApp）
    ///
    /// 返回 true 表示这是**同一进程里的第二次及以后**的 android_main
    /// （Activity 被系统销毁重建）。调用方需要据此复位进程级状态。
    pub fn init(vm_ptr: *mut c_void, activity_ptr: *mut c_void) -> bool {
        // SAFETY: 指针由 android_activity 提供，在 AndroidApp 存活期间有效。
        let vm = unsafe { JavaVM::from_raw(vm_ptr.cast()) };
        let Ok(vm) = vm else { return false };
        let mut recreated = false;
        if let Ok(mut g) = CTX.lock() {
            recreated = g.is_some();
            *g = Some(Ctx { vm, activity: activity_ptr });
        }
        recreated
    }

    /// 登记 AndroidApp，供后续调度到 Java 主线程
    pub fn set_android_app(app: slint::android::AndroidApp) {
        if let Ok(mut g) = APP.lock() {
            *g = Some(app);
        }
    }

    /// 取 AndroidApp 的副本（内部 Arc，clone 很便宜）
    pub fn android_app() -> Option<slint::android::AndroidApp> {
        APP.lock().ok().and_then(|g| g.clone())
    }

    /// 给其他模块用的 activity 对象（JNI 全局引用的临时视图）
    pub fn activity_object() -> Option<JObject<'static>> {
        let g = CTX.lock().ok()?;
        let ctx = g.as_ref()?;
        // SAFETY: activity 是当前 Activity 的 JNI 全局引用，由 AndroidApp 持有
        Some(unsafe { JObject::from_raw(ctx.activity.cast()) })
    }

    /// 给其他模块用的 JavaVM 句柄
    pub fn java_vm() -> Option<JavaVM> {
        let g = CTX.lock().ok()?;
        let vm = &g.as_ref()?.vm;
        // JavaVM 内部是 Arc，clone 一份即可
        let raw = vm.get_java_vm_pointer();
        unsafe { JavaVM::from_raw(raw.cast()).ok() }
    }

    fn with_env<T>(f: impl FnOnce(&mut jni::JNIEnv, &JObject) -> T) -> Option<T> {
        // 注意：不能持锁调用 f —— f 内部可能再调 activity_object() 等函数，会死锁。
        let (vm, activity_ptr) = {
            let g = CTX.lock().ok()?;
            let ctx = g.as_ref()?;
            (ctx.vm.get_java_vm_pointer(), ctx.activity)
        };
        let vm = unsafe { JavaVM::from_raw(vm.cast()).ok()? };
        let mut env = vm.attach_current_thread().ok()?;
        // SAFETY: activity 是 JNI 全局引用，由 AndroidApp 持有
        let activity = unsafe { JObject::from_raw(activity_ptr.cast()) };
        Some(f(&mut env, &activity))
    }

    // =========================================================================
    // 主题取色：uiMode(明/暗) + Monet(壁纸派生)
    //
    // 明暗判定：
    //   resources.configuration.uiMode & Configuration.UI_MODE_NIGHT_MASK
    //   == UI_MODE_NIGHT_YES  → 暗色
    //   这是系统级的权威来源，跟随用户在设置里的选择。
    //
    // Monet（Material You，API 31+）：
    //   系统从壁纸派生出五组色调盘，暴露成 framework-res 的 PUBLIC 色资源：
    //     system_accent{1,2,3}_{0..1000}   主/次/三色阶（500 = 基准色相，数字越大越暗）
    //     system_neutral{1,2}_{...}        中性灰阶
    //   这些资源带 night 变体，所以直接读就是当前明暗模式下的正确值，
    //   不需要自己算 HCT 色彩空间。
    //
    // 读取方式（hasCode=false 下唯一可行）：
    //   Resources.getIdentifier(name, "color", "android") → id
    //   Resources.getColor(id, null) → ARGB
    // =========================================================================

    /// 当前是否暗色模式
    ///
    /// 读 resources.configuration.uiMode 的 UI_MODE_NIGHT_MASK(0x30) 位：
    ///   UI_MODE_NIGHT_NO(0x10) → 亮色；UI_MODE_NIGHT_YES(0x20) → 暗色
    pub fn is_dark() -> bool {
        with_env(|env, activity| {
            let res = env
                .call_method(activity, "getResources", "()Landroid/content/res/Resources;", &[])
                .ok()
                .and_then(|v| v.l().ok());
            let Some(res) = res else { return true };

            let cfg = env
                .call_method(&res, "getConfiguration", "()Landroid/content/res/Configuration;", &[])
                .ok()
                .and_then(|v| v.l().ok());
            let Some(cfg) = cfg else { return true };

            let mode = env.get_field(&cfg, "uiMode", "I").ok().and_then(|v| v.i().ok());
            match mode {
                Some(m) => (m & 0x30) == 0x20,
                None => true,
            }
        })
        .unwrap_or(true)
    }

    /// 从系统资源读一个 ARGB 颜色
    fn sys_color(env: &mut jni::JNIEnv, activity: &JObject, name: &str) -> Option<u32> {
        let res = env
            .call_method(activity, "getResources", "()Landroid/content/res/Resources;", &[])
            .ok()?
            .l()
            .ok()?;

        let jname = env.new_string(name).ok()?;
        let jtype = env.new_string("color").ok()?;
        let jpkg = env.new_string("android").ok()?;
        let id = env
            .call_method(
                &res,
                "getIdentifier",
                "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I",
                &[JValue::Object(&jname), JValue::Object(&jtype), JValue::Object(&jpkg)],
            )
            .ok()?
            .i()
            .ok()?;
        if id == 0 {
            return None;
        }

        env.call_method(
            &res,
            "getColor",
            "(ILandroid/content/res/Resources$Theme;)I",
            &[JValue::Int(id), JValue::Object(&JObject::null())],
        )
        .ok()?
        .i()
        .ok()
        .map(|v| v as u32)
    }

    /// 抓取 Monet 调色盘（名称, ARGB）。取不到返回空 vec。
    pub fn fetch_monet() -> Vec<(&'static str, u32)> {
        const NAMES: &[&str] = &[
            "accent1_100", "accent1_200", "accent1_500", "accent1_700", "accent1_800", "accent1_900",
            "accent2_100", "accent2_200", "accent2_500", "accent2_700",
            "neutral1_10", "neutral1_50", "neutral1_100", "neutral1_900", "neutral1_1000",
            "neutral2_100", "neutral2_200", "neutral2_300", "neutral2_700", "neutral2_800",
        ];
        with_env(|env, activity| {
            let mut out = Vec::new();
            for n in NAMES {
                let full = format!("system_{n}");
                if let Some(c) = sys_color(env, activity, &full) {
                    out.push((*n, c));
                }
            }
            out
        })
        .unwrap_or_default()
    }

    /// 获取系统状态栏物理像素高度
    /// 当前软键盘（IME）占用的高度，单位物理像素。0 表示键盘没弹出。
    ///
    /// 为什么要自己取：Slint 的 android 后端会调 show_soft_input，
    /// 但**不把 IME 高度暴露给 .slint 层**，所以布局完全不知道键盘
    /// 占了屏幕下半部分 —— 输入框正好被压在键盘底下，用户看不见
    /// 自己打的字。实测就是这个现象。
    ///
    /// 实现选择（踩过的坑）：
    ///   最初用 WindowInsets.Type.ime()，实测在 NativeActivity 上
    ///   恒返回 0 —— 因为 android:windowSoftInputMode 没声明 adjustResize，
    ///   窗口根本不接收 IME insets。
    ///
    ///   现在两条路都试，取较大值：
    ///     A. getWindowVisibleDisplayFrame：可见区域底边与屏幕高度的差。
    ///        这条路只要窗口被 IME 挤压就有效，不依赖 insets 分发。
    ///     B. WindowInsets.getInsets(Type.ime())：API 30+ 且窗口正确
    ///        接收 insets 时最准。
    /// 保留：目前没用它（改用 Manifest 的 adjustResize）。
    /// 记录一下为什么这条路走不通 —— NativeActivity 上
    /// getWindowVisibleDisplayFrame 与 WindowInsets 都拿不到 IME 高度，
    /// 因为窗口本身不是 adjustResize，系统根本不分发 insets 给它。
    #[allow(dead_code)]
    pub fn ime_height_px() -> i32 {
        with_env(|env, activity| {
            let screen_h = (|| -> Option<i32> {
                let res = env
                    .call_method(activity, "getResources", "()Landroid/content/res/Resources;", &[])
                    .ok()?
                    .l()
                    .ok()?;
                let dm = env
                    .call_method(&res, "getDisplayMetrics", "()Landroid/util/DisplayMetrics;", &[])
                    .ok()?
                    .l()
                    .ok()?;
                env.get_field(&dm, "heightPixels", "I").ok()?.i().ok()
            })()
            .unwrap_or(0);
            if screen_h <= 0 {
                return 0;
            }

            let decor = (|| -> Option<JObject> {
                let window = env
                    .call_method(activity, "getWindow", "()Landroid/view/Window;", &[])
                    .ok()?
                    .l()
                    .ok()?;
                env.call_method(&window, "getDecorView", "()Landroid/view/View;", &[])
                    .ok()?
                    .l()
                    .ok()
            })();
            let Some(decor) = decor else { return 0 };

            // ---- 路径 A：可见显示区域 ----
            let by_visible = (|| -> Option<i32> {
                let rect = env.new_object("android/graphics/Rect", "()V", &[]).ok()?;
                env.call_method(
                    &decor,
                    "getWindowVisibleDisplayFrame",
                    "(Landroid/graphics/Rect;)V",
                    &[JValue::Object(&rect)],
                )
                .ok()?;
                let bottom = env.get_field(&rect, "bottom", "I").ok()?.i().ok()?;
                Some((screen_h - bottom).max(0))
            })()
            .unwrap_or(0);

            // ---- 路径 B：WindowInsets.Type.ime() ----
            let by_insets = (|| -> Option<i32> {
                let insets = env
                    .call_method(&decor, "getRootWindowInsets", "()Landroid/view/WindowInsets;", &[])
                    .ok()?
                    .l()
                    .ok()?;
                if insets.is_null() {
                    return None;
                }
                let cls = env.find_class("android/view/WindowInsets$Type").ok()?;
                let mask = env
                    .call_static_method(&cls, "ime", "()I", &[])
                    .ok()?
                    .i()
                    .ok()?;
                if mask == 0 {
                    return None;
                }
                let part = env
                    .call_method(&insets, "getInsets", "(I)Landroid/graphics/Insets;", &[JValue::Int(mask)])
                    .ok()?
                    .l()
                    .ok()?;
                if part.is_null() {
                    return None;
                }
                env.get_field(&part, "bottom", "I").ok()?.i().ok()
            })()
            .unwrap_or(0);

            let out = by_visible.max(by_insets).max(0);
            // 只在非零时打日志，避免每 250ms 刷屏
            if out > 0 {
                crate::mxprobe::log_public(&format!(
                    "[IME] visible={by_visible} insets={by_insets} screen_h={screen_h} -> {out}"
                ));
            }
            out
        })
        .unwrap_or(0)
    }

    /// 状态栏高度（物理像素）。顶部播放区要让出这一条。
    ///
    /// 读 android.R.dimen.status_bar_height 这个系统资源，
    /// 拿不到就退回 24dp 的估算值。
    pub fn status_bar_height_px() -> i32 {
        with_env(|env, activity| {
            let density = (|| -> Option<f32> {
                let res = env
                    .call_method(activity, "getResources", "()Landroid/content/res/Resources;", &[])
                    .ok()?
                    .l()
                    .ok()?;
                let dm = env
                    .call_method(&res, "getDisplayMetrics", "()Landroid/util/DisplayMetrics;", &[])
                    .ok()?
                    .l()
                    .ok()?;
                env.get_field(&dm, "density", "F").ok()?.f().ok()
            })()
            .unwrap_or(2.0);

            let id = (|| -> Option<i32> {
                let res = env
                    .call_method(activity, "getResources", "()Landroid/content/res/Resources;", &[])
                    .ok()?
                    .l()
                    .ok()?;
                let name = env.new_string("status_bar_height").ok()?;
                let dimen = env.new_string("dimen").ok()?;
                let android = env.new_string("android").ok()?;
                env.call_method(
                    &res,
                    "getIdentifier",
                    "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I",
                    &[
                        JValue::Object(&name),
                        JValue::Object(&dimen),
                        JValue::Object(&android),
                    ],
                )
                .ok()?
                .i()
                .ok()
            })()
            .unwrap_or(0);

            if id <= 0 {
                return (24.0 * density) as i32;
            }

            let px = (|| -> Option<i32> {
                let res = env
                    .call_method(activity, "getResources", "()Landroid/content/res/Resources;", &[])
                    .ok()?
                    .l()
                    .ok()?;
                env.call_method(&res, "getDimensionPixelSize", "(I)I", &[JValue::Int(id)])
                    .ok()?
                    .i()
                    .ok()
            })()
            .unwrap_or(0);

            if px > 0 { px } else { (24.0 * density) as i32 }
        })
        .unwrap_or(48)
    }

    pub fn display_density() -> f32 {
        with_env(|env, activity| {
            let res = env
                .call_method(activity, "getResources", "()Landroid/content/res/Resources;", &[])
                .ok()?
                .l()
                .ok()?;
            let dm = env
                .call_method(&res, "getDisplayMetrics", "()Landroid/util/DisplayMetrics;", &[])
                .ok()?
                .l()
                .ok()?;
            env.get_field(&dm, "density", "F").ok()?.f().ok()
        })
        .flatten()
        .unwrap_or(2.0)
    }

    /// 让 Activity 的窗口表面带 alpha 通道（TRANSLUCENT）。
    ///
    /// 为什么必须在运行时做，而不是只靠 XML 主题：
    ///   `android:windowIsTranslucent` 是**创建窗口时**读取的属性。
    ///   我们用的是 `android.app.NativeActivity`（hasCode=false，没有
    ///   setContentView 的时机），主题属性在 android-activity 把
    ///   Surface 交给我们之前就已经定型，改 XML 只在全新 task 启动时才生效，
    ///   热重启 / 从最近任务恢复时经常拿到不透明的那套配置。
    ///
    ///   直接调 Window.setFormat(PixelFormat.TRANSLUCENT) 是可靠的那一条：
    ///   它在窗口已存在时仍会让 SurfaceFlinger 把该层标记为半透明，
    ///   EGL 侧随之选到带 ALPHA_SIZE 的 config。
    ///
    /// 注意顺序：必须在 EGL surface 创建**之前**调用。
    ///   Slint 的 android 后端在收到 InitWindow 事件时才 set_window_handle，
    ///   而 android_main 一进来就在它之前，所以放在 init() 里正合适。
    pub fn set_translucent_window() -> bool {
        with_env(|env, activity| {
            let Ok(window) = env
                .call_method(activity, "getWindow", "()Landroid/view/Window;", &[])
                .and_then(|v| v.l())
            else {
                return false;
            };

            // PixelFormat.TRANSLUCENT = -3
            //   （TRANSPARENT=-1 是全透明不合成，TRANSLUCENT=-3 才是
            //     "有 alpha、要正常参与合成"，我们要的是后者。）
            const PIXEL_FORMAT_TRANSLUCENT: i32 = -3;
            let r = env.call_method(
                &window,
                "setFormat",
                "(I)V",
                &[JValue::Int(PIXEL_FORMAT_TRANSLUCENT)],
            );

            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_describe();
                let _ = env.exception_clear();
                return false;
            }
            r.is_ok()
        })
        .unwrap_or(false)
    }

    /// 加载 APK 内 classes.dex 中的 BliBackBridge，并用静态 GlobalRef 常驻缓存
    fn find_bridge_class(env: &mut jni::JNIEnv) -> Option<jni::objects::JClass<'static>> {
        static BRIDGE_CLS: std::sync::OnceLock<jni::objects::GlobalRef> = std::sync::OnceLock::new();
        if let Some(g) = BRIDGE_CLS.get() {
            // SAFETY: GlobalRef 常驻不释放，指向同一个 Class 对象
            return Some(unsafe { jni::objects::JClass::from_raw(g.as_raw()) });
        }

        // 优先直接 find_class（hasCode=true 时 PathClassLoader 已挂载 base.apk 的 classes.dex）
        if let Ok(jcls) = env.find_class("com/bli/rs/BliBackBridge") {
            let g = env.new_global_ref(jcls).ok()?;
            let raw = g.as_raw();
            let _ = BRIDGE_CLS.set(g);
            return Some(unsafe { jni::objects::JClass::from_raw(raw) });
        }
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }

        // 兜底：显式用 Activity 的 classLoader.loadClass
        let activity = activity_object()?;
        let loader = env
            .call_method(&activity, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])
            .and_then(|v| v.l())
            .ok()?;
        if loader.is_null() {
            return None;
        }
        let name = env.new_string("com.bli.rs.BliBackBridge").ok()?;
        let jcls = env
            .call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&name.into())],
            )
            .and_then(|v| v.l())
            .ok()?;
        if jcls.is_null() || env.exception_check().unwrap_or(false) {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_describe();
                let _ = env.exception_clear();
            }
            return None;
        }
        let g = env.new_global_ref(jcls).ok()?;
        let raw = g.as_raw();
        let _ = BRIDGE_CLS.set(g);
        Some(unsafe { jni::objects::JClass::from_raw(raw) })
    }

    /// 注册 App 自己的 OnBackInvokedCallback（PRIORITY_DEFAULT，主线程多次重排确保在栈顶）
    pub fn register_back_bridge() -> bool {
        with_env(|env, activity| {
            let Some(cls) = find_bridge_class(env) else {
                crate::mxprobe::log_public("[Back] 找不到 BliBackBridge 类（classes.dex 未打进 APK？）");
                return false;
            };
            let r = env.call_static_method(
                cls,
                "registerBack",
                "(Landroid/app/Activity;)V",
                &[JValue::Object(activity)],
            );
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_describe();
                let _ = env.exception_clear();
            }
            r.is_ok()
        })
        .unwrap_or(false)
    }

    /// 设置排除区：左右两侧各 width_dp 宽、全高的竖带（交给 Java 主线程执行）
    pub fn set_exclusion(width_dp: i32, enable: bool) -> bool {
        let act = activity_object();
        let Some(activity) = act else { return false };
        with_env(|env, _| {
            let Some(cls) = find_bridge_class(env) else { return false };
            let r = env.call_static_method(
                cls,
                "setExclusion",
                "(Landroid/app/Activity;IZ)V",
                &[
                    JValue::Object(&activity),
                    JValue::Int(width_dp),
                    JValue::Bool(if enable { 1 } else { 0 }),
                ],
            );
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_describe();
                let _ = env.exception_clear();
            }
            r.is_ok()
        })
        .unwrap_or(false)
    }

    /// 获取应用私有文件目录 (Context.getFilesDir().getAbsolutePath())
    ///
    /// 和 cache_dir 的区别：系统在空间不足时会清理 cacheDir，
    /// 用户设置这类需要长期保留的数据必须放 filesDir。
    pub fn files_dir() -> Option<String> {
        with_env(|env, activity| {
            let file = env
                .call_method(activity, "getFilesDir", "()Ljava/io/File;", &[])
                .and_then(|v| v.l())
                .ok()?;
            let path = env
                .call_method(&file, "getAbsolutePath", "()Ljava/lang/String;", &[])
                .and_then(|v| v.l())
                .ok()?;
            let js: &jni::objects::JString = (&path).into();
            env.get_string(js).ok().map(String::from)
        })
        .flatten()
    }

    /// 申请通知权限（Android 13+），确保下拉媒体卡片可见
    pub fn ensure_notification_permission() {
        let _ = with_env(|env, _| {
            let Some(cls) = find_bridge_class(env) else { return; };
            let _ = env.call_static_method(cls, "ensureNotificationPermissionSelf", "()V", &[]);
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
        });
    }

    /// 获取 Android 应用的内部缓存目录 (Context.getCacheDir().getAbsolutePath())
    pub fn cache_dir() -> Option<String> {
        with_env(|env, activity| {
            let file = env
                .call_method(activity, "getCacheDir", "()Ljava/io/File;", &[])
                .and_then(|v| v.l())
                .ok()?;
            let path = env
                .call_method(&file, "getAbsolutePath", "()Ljava/lang/String;", &[])
                .and_then(|v| v.l())
                .ok()?;
            let js: &jni::objects::JString = (&path).into();
            env.get_string(js).ok().map(String::from)
        })
        .flatten()
    }
}

#[cfg(target_os = "android")]
pub use imp::{activity_object, android_app, cache_dir, display_density, ensure_notification_permission, fetch_monet, files_dir, ime_height_px, init, is_dark, java_vm, register_back_bridge, set_android_app, set_exclusion, set_translucent_window, status_bar_height_px};

#[cfg(not(target_os = "android"))]
pub fn ensure_notification_permission() {}

/// 非 Android 平台（桌面调试）为空实现
#[cfg(not(target_os = "android"))]
pub fn init(_vm: *mut std::ffi::c_void, _activity: *mut std::ffi::c_void) -> bool {
    false
}

#[cfg(not(target_os = "android"))]
pub fn cache_dir() -> Option<String> {
    None
}

#[cfg(not(target_os = "android"))]
pub fn files_dir() -> Option<String> {
    None
}

#[cfg(not(target_os = "android"))]
pub fn set_exclusion(_width_dp: i32, _enable: bool) -> bool {
    false
}

#[cfg(not(target_os = "android"))]
pub fn register_back_bridge() -> bool {
    false
}

#[cfg(not(target_os = "android"))]
pub fn set_translucent_window() -> bool {
    false
}

#[cfg(not(target_os = "android"))]
pub fn status_bar_height_px() -> i32 {
    0
}

#[cfg(not(target_os = "android"))]
#[allow(dead_code)]
pub fn ime_height_px() -> i32 {
    0
}

#[cfg(not(target_os = "android"))]
pub fn display_density() -> f32 {
    1.0
}

#[cfg(not(target_os = "android"))]
pub fn fetch_monet() -> Vec<(&'static str, u32)> {
    Vec::new()
}

#[cfg(not(target_os = "android"))]
pub fn is_dark() -> bool {
    true
}
