package com.bli.rs;

import android.app.Activity;
import android.graphics.Rect;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.view.View;
import android.view.Window;
import android.window.OnBackInvokedCallback;
import android.window.OnBackInvokedDispatcher;
import java.util.ArrayList;
import java.util.List;

/**
 * 返回键 / 系统侧滑返回 与 系统手势排除区 桥接。
 *
 * 为什么必须有它：
 * 1. Android 对普通 App 的 setSystemGestureExclusionRects 有硬限制：
 *    屏幕左右最外侧 systemGestures 条（约 24dp / 61px）内，每侧最多只能排除底部 200dp 高度。
 *    因此从屏幕更靠上的边缘起手侧滑，必然被系统抢走触摸并触发系统返回。
 * 2. 一旦系统返回被触发，若不显式注册高优先级的 OnBackInvokedCallback，
 *    会落到 Activity 默认回调执行 moveTaskToBack（把任务退回桌面，而不是退出详情页）。
 * 3. 本类以 PRIORITY_DEFAULT 注册回调，并在主线程 idle / 延迟 / Resume 时重复重注册，
 *    保证始终位于回调栈顶（同优先级后注册优先），把返回交回 App 内部返回栈处理。
 */
public class BliBackBridge implements OnBackInvokedCallback {
    private static BliBackBridge sInstance;
    private static Activity sActivity;
    private static boolean sRegistered = false;
    private static int sExclusionDp = 36;
    private static boolean sExclusionEnabled = true;
    private static boolean sNativeReady = false;
    private static final Handler sMainHandler = new Handler(Looper.getMainLooper());

    static {
        try {
            System.loadLibrary("bli_rs");
            sNativeReady = true;
        } catch (Throwable t) {
            sNativeReady = false;
        }
    }

    /** 由 Rust 提供：执行 App 内返回，返回 true 表示已消费（首页无弹层时返回 false）。 */
    private static native boolean nativeOnBack(Activity activity);

    public BliBackBridge() {
        super();
    }

    @Override
    public void onBackInvoked() {
        Activity act = sActivity;
        if (act == null) {
            return;
        }
        boolean handled = false;
        if (sNativeReady) {
            try {
                handled = nativeOnBack(act);
            } catch (Throwable ignored) {
                handled = false;
            }
        }
        if (!handled) {
            // 首页且无抽屉/弹层：交回系统默认退出行为（退出任务到后台，保留进程便于冷启动秒开）
            try {
                act.moveTaskToBack(true);
            } catch (Throwable ignored) {
                try { act.finish(); } catch (Throwable ignored2) {}
            }
        }
    }

    public static Activity currentActivity() {
        return sActivity;
    }

    /** Android 13+ 通知权限动态申请（无参版本，供 Rust 直接调用）。 */
    public static void ensureNotificationPermissionSelf() {
        Activity act = sActivity;
        if (act != null) ensureNotificationPermission(act);
    }

    /** Android 13+ 通知权限动态申请（未授予时媒体卡片在部分系统下拉栏中不展示）。 */
    public static void ensureNotificationPermission(Activity activity) {
        if (Build.VERSION.SDK_INT < 33 || activity == null) return;
        final Activity act = activity;
        activity.runOnUiThread(new Runnable() {
            @Override public void run() {
                try {
                    if (act.checkSelfPermission("android.permission.POST_NOTIFICATIONS")
                            != android.content.pm.PackageManager.PERMISSION_GRANTED) {
                        act.requestPermissions(new String[]{"android.permission.POST_NOTIFICATIONS"}, 4201);
                    }
                } catch (Throwable ignored) {}
            }
        });
    }

    public static synchronized void registerBack(final Activity activity) {
        if (Build.VERSION.SDK_INT < 33 || activity == null) return;
        sActivity = activity;
        // 立即注册一次，再 post 两拍确保排在 Slint JavaHelper 与系统 Compat 回调之后
        doRegister(activity);
        sMainHandler.post(new Runnable() {
            @Override public void run() { doRegister(activity); }
        });
        sMainHandler.postDelayed(new Runnable() {
            @Override public void run() { doRegister(activity); }
        }, 120L);
        sMainHandler.postDelayed(new Runnable() {
            @Override public void run() { doRegister(activity); }
        }, 500L);
    }

    private static synchronized void doRegister(Activity activity) {
        if (Build.VERSION.SDK_INT < 33 || activity == null) return;
        try {
            OnBackInvokedDispatcher disp = activity.getOnBackInvokedDispatcher();
            if (sInstance != null && sRegistered) {
                try { disp.unregisterOnBackInvokedCallback(sInstance); } catch (Throwable ignored) {}
            }
            if (sInstance == null) {
                sInstance = new BliBackBridge();
            }
            disp.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, sInstance);
            sRegistered = true;
        } catch (Throwable ignored) {}
    }

    public static synchronized void unregisterBack(Activity activity) {
        if (Build.VERSION.SDK_INT < 33) return;
        Activity target = activity != null ? activity : sActivity;
        try {
            if (sInstance != null && target != null && sRegistered) {
                target.getOnBackInvokedDispatcher().unregisterOnBackInvokedCallback(sInstance);
            }
        } catch (Throwable ignored) {}
        if (target == sActivity) {
            sRegistered = false;
        }
    }

    public static void setExclusion(final Activity activity, int dp, boolean enable) {
        sExclusionDp = dp;
        sExclusionEnabled = enable;
        if (activity == null) return;
        activity.runOnUiThread(new Runnable() {
            @Override public void run() {
                applyExclusionNow(activity);
                attachLayoutListener(activity);
                // 布局完成后再补一次，避免早期 decor.getHeight() 不准
                Window w = activity.getWindow();
                if (w != null) {
                    View decor = w.getDecorView();
                    decor.post(new Runnable() {
                        @Override public void run() { applyExclusionNow(activity); }
                    });
                }
            }
        });
    }

    private static View.OnLayoutChangeListener sLayoutListener;
    private static View sListeningDecor;

    private static void attachLayoutListener(Activity activity) {
        try {
            Window w = activity.getWindow();
            if (w == null) return;
            View decor = w.getDecorView();
            if (sListeningDecor == decor) return;
            if (sListeningDecor != null && sLayoutListener != null) {
                sListeningDecor.removeOnLayoutChangeListener(sLayoutListener);
            }
            if (sLayoutListener == null) {
                sLayoutListener = new View.OnLayoutChangeListener() {
                    @Override
                    public void onLayoutChange(View v, int left, int top, int right, int bottom,
                                               int oldLeft, int oldTop, int oldRight, int oldBottom) {
                        Activity act = sActivity;
                        if (act != null && (right - left != oldRight - oldLeft || bottom - top != oldBottom - oldTop)) {
                            applyExclusionNow(act);
                        }
                    }
                };
            }
            decor.addOnLayoutChangeListener(sLayoutListener);
            sListeningDecor = decor;
        } catch (Throwable ignored) {}
    }

    private static void applyExclusionNow(Activity activity) {
        if (Build.VERSION.SDK_INT < 29 || activity == null) return;
        try {
            Window w = activity.getWindow();
            if (w == null) return;
            View decor = w.getDecorView();
            List<Rect> rects = new ArrayList<>();
            if (sExclusionEnabled) {
                float density = activity.getResources().getDisplayMetrics().density;
                int width = activity.getResources().getDisplayMetrics().widthPixels;
                int height = decor.getHeight();
                if (height <= 0) height = activity.getResources().getDisplayMetrics().heightPixels;
                int wPx = (int) (sExclusionDp * density + 0.5f);
                rects.add(new Rect(0, 0, wPx, height));
                rects.add(new Rect(Math.max(0, width - wPx), 0, width, height));
            }
            decor.setSystemGestureExclusionRects(rects);
        } catch (Throwable ignored) {}
    }
}
