package com.bli.rs;

import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.media.AudioAttributes;
import android.media.AudioFocusRequest;
import android.media.AudioManager;
import android.media.MediaMetadata;
import android.media.session.MediaSession;
import android.media.session.PlaybackState;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;

/**
 * 下拉媒体中心桥接：MediaSession + mediaPlayback 前台服务。
 *
 * 说明：
 * - 纯 framework API（android.media.session.MediaSession + Notification.MediaStyle），
 *   不引 androidx/media3 依赖，d8 直接编译。
 * - Android 11+ 下拉媒体中心的按钮与进度条直接读 MediaSession.Callback 和 PlaybackState；
 *   传统折叠通知栏按钮通过 PendingIntent.getService 回到 onStartCommand，两条路汇入同一个 native 命令入口。
 * - 只要有活跃播放会话（播放中或暂停中），就保持前台服务 + MediaSession 存活，
 *   这样后台暂停后也能在下拉栏一键恢复；只有退出播放（clearPlayback）才彻底释放。
 */
public class BliMediaService extends Service {
    private static final String CHANNEL_ID = "bli_playback";
    private static final int NOTIF_ID = 1001;

    public static final int ACTION_TOGGLE = 1;
    public static final int ACTION_NEXT = 2;
    public static final int ACTION_PREV = 3;
    public static final int ACTION_SEEK_TO = 4;
    public static final int ACTION_CLOSE = 5;
    public static final int ACTION_REWIND = 6;
    public static final int ACTION_FAST_FORWARD = 7;

    private static BliMediaService sInstance;

    private static native void nativeMediaCommand(int action, long value);

    private final Handler mMain = new Handler(Looper.getMainLooper());
    private MediaSession mSession;
    private AudioManager mAudioManager;
    private AudioFocusRequest mFocusRequest;
    private PowerManager.WakeLock mWakeLock;
    private volatile boolean mPlaying = false;
    private boolean mForegroundStarted = false;
    private long mLastCommandAt = 0L;

    private String mTitle = "Bli-RS";
    private String mArtist = "bilibili";
    private long mDurationMs = 0L;
    private long mPosMs = 0L;
    private long mLastSeekPos = -1L;
    private long mLastSeekAtMs = 0L;
    private byte[] mArtJpeg = null;
    private Bitmap mArtBitmap = null;

    @Override
    public void onCreate() {
        super.onCreate();
        sInstance = this;
        ensureChannel(this);

        mAudioManager = (AudioManager) getSystemService(Context.AUDIO_SERVICE);
        if (mAudioManager != null) {
            mFocusRequest = new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
                    .setAudioAttributes(new AudioAttributes.Builder()
                            .setUsage(AudioAttributes.USAGE_MEDIA)
                            .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                            .build())
                    .setOnAudioFocusChangeListener(new AudioFocusChangeListener(), mMain)
                    .build();
        }

        PowerManager pm = (PowerManager) getSystemService(Context.POWER_SERVICE);
        if (pm != null) {
            mWakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "bli:playback");
            mWakeLock.setReferenceCounted(false);
        }

        mSession = new MediaSession(this, "BliMediaSession");
        mSession.setFlags(MediaSession.FLAG_HANDLES_MEDIA_BUTTONS | MediaSession.FLAG_HANDLES_TRANSPORT_CONTROLS);
        mSession.setCallback(new MediaSession.Callback() {
            @Override public void onPlay() {
                mPlaying = true;
                publishForegroundNow();
                postCommand(ACTION_PLAY_ONLY, 0L);
            }
            @Override public void onPause() {
                mPlaying = false;
                publishForegroundNow();
                postCommand(ACTION_PAUSE_ONLY, 0L);
            }
            @Override public void onSkipToNext() { postCommand(ACTION_NEXT, 0L); }
            @Override public void onSkipToPrevious() { postCommand(ACTION_PREV, 0L); }
            @Override public void onSeekTo(long pos) {
                long now = android.os.SystemClock.elapsedRealtime();
                if (pos == mLastSeekPos && now - mLastSeekAtMs < 150L) {
                    return;
                }
                mLastSeekPos = pos;
                mLastSeekAtMs = now;
                mPosMs = Math.max(0L, pos);
                publishForegroundNow();
                postCommand(ACTION_SEEK_TO, pos);
            }
            @Override public void onFastForward() { postCommand(ACTION_FAST_FORWARD, 0L); }
            @Override public void onRewind() { postCommand(ACTION_REWIND, 0L); }
            @Override public void onStop() { postCommand(ACTION_CLOSE, 0L); }
        });
        mSession.setActive(true);

        // Android 8+ startForegroundService 后 5 秒内必须 startForeground，先立即挂上前台占位通知
        publishForegroundNow();
    }

    private class AudioFocusChangeListener implements AudioManager.OnAudioFocusChangeListener {
        @Override
        public void onAudioFocusChange(int focusChange) {
            if (focusChange == AudioManager.AUDIOFOCUS_LOSS) {
                postCommand(ACTION_PAUSE_ONLY, 0L);
            } else if (focusChange == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT) {
                postCommand(ACTION_PAUSE_ONLY, 0L);
            }
        }
    }

    public static final int ACTION_PAUSE_ONLY = 8;
    public static final int ACTION_PLAY_ONLY = 9;

    /** 依据期望的播放态派发幂等命令（forcePause=true 表示明确要暂停，否则按当前状态翻转）。 */
    private void dispatchToggle(boolean forcePause) {
        boolean wantPlay = forcePause ? false : !mPlaying;
        mPlaying = wantPlay;
        publishForegroundNow();
        postCommand(wantPlay ? ACTION_PLAY_ONLY : ACTION_PAUSE_ONLY, 0L);
    }

    private void postCommand(final int action, final long value) {
        Thread t = new Thread(new Runnable() {
            @Override
            public void run() {
                try {
                    nativeMediaCommand(action, value);
                } catch (Throwable ignored) {
                }
            }
        }, "bli-media-cmd");
        t.setDaemon(true);
        t.start();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        // 兜底：确保任何 startForegroundService 后都立刻进入前台状态
        if (!mForegroundStarted) {
            publishForegroundNow();
        }
        if (intent != null && intent.getAction() != null) {
            String a = intent.getAction();
            if ("com.bli.rs.media.TOGGLE".equals(a)) {
                mMain.post(new Runnable() {
                    @Override public void run() { dispatchToggle(false); }
                });
            }
            else if ("com.bli.rs.media.NEXT".equals(a)) postCommand(ACTION_NEXT, 0L);
            else if ("com.bli.rs.media.PREV".equals(a)) postCommand(ACTION_PREV, 0L);
            else if ("com.bli.rs.media.STOP".equals(a)) postCommand(ACTION_CLOSE, 0L);
        }
        return START_STICKY;
    }

    @Override
    public void onDestroy() {
        mMain.removeCallbacksAndMessages(null);
        releasePower();
        try {
            if (mSession != null) {
                mSession.setActive(false);
                mSession.release();
            }
        } catch (Throwable ignored) {}
        try {
            stopForeground(true);
        } catch (Throwable ignored) {}
        mForegroundStarted = false;
        if (sInstance == this) sInstance = null;
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    private void ensureChannel(Context ctx) {
        if (Build.VERSION.SDK_INT < 26) return;
        try {
            NotificationManager nm = (NotificationManager) ctx.getSystemService(Context.NOTIFICATION_SERVICE);
            if (nm == null) return;
            NotificationChannel ch = nm.getNotificationChannel(CHANNEL_ID);
            if (ch == null) {
                ch = new NotificationChannel(CHANNEL_ID, "后台播放", NotificationManager.IMPORTANCE_LOW);
                ch.setDescription("后台播放控制栏");
                ch.setShowBadge(false);
                ch.setLockscreenVisibility(Notification.VISIBILITY_PUBLIC);
                nm.createNotificationChannel(ch);
            }
        } catch (Throwable ignored) {
        }
    }

    private PendingIntent servicePendingIntent(String action, int reqCode) {
        Intent it = new Intent(this, BliMediaService.class);
        it.setAction(action);
        int flags = PendingIntent.FLAG_UPDATE_CURRENT;
        if (Build.VERSION.SDK_INT >= 23) flags |= PendingIntent.FLAG_IMMUTABLE;
        return PendingIntent.getService(this, reqCode, it, flags);
    }

    private PendingIntent contentPendingIntent() {
        Activity act = BliBackBridge.currentActivity();
        Intent it = new Intent();
        if (act != null) {
            it.setClassName(this, act.getClass().getName());
        } else {
            it.setClassName(this, "android.app.NativeActivity");
        }
        it.setAction(Intent.ACTION_MAIN);
        it.addCategory(Intent.CATEGORY_LAUNCHER);
        it.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        int flags = PendingIntent.FLAG_UPDATE_CURRENT;
        if (Build.VERSION.SDK_INT >= 23) flags |= PendingIntent.FLAG_IMMUTABLE;
        return PendingIntent.getActivity(this, 0, it, flags);
    }

    private Notification buildNotification() {
        ensureChannel(this);
        Notification.Builder b = Build.VERSION.SDK_INT >= 26
                ? new Notification.Builder(this, CHANNEL_ID)
                : new Notification.Builder(this);
        int iconRes = getApplicationInfo().icon != 0
                ? getApplicationInfo().icon
                : android.R.drawable.ic_media_play;
        b.setSmallIcon(iconRes)
                .setContentTitle(mTitle == null || mTitle.isEmpty() ? "Bli-RS" : mTitle)
                .setContentText(mArtist == null || mArtist.isEmpty() ? "bilibili" : mArtist)
                .setVisibility(Notification.VISIBILITY_PUBLIC)
                .setOngoing(mPlaying)
                .setOnlyAlertOnce(true)
                .setShowWhen(false)
                .setContentIntent(contentPendingIntent());

        if (mArtBitmap != null && !mArtBitmap.isRecycled()) {
            b.setLargeIcon(mArtBitmap);
        }

        b.addAction(new Notification.Action.Builder(
                android.R.drawable.ic_media_previous, "上一个",
                servicePendingIntent("com.bli.rs.media.PREV", 1)).build());
        b.addAction(new Notification.Action.Builder(
                mPlaying ? android.R.drawable.ic_media_pause : android.R.drawable.ic_media_play,
                mPlaying ? "暂停" : "播放",
                servicePendingIntent("com.bli.rs.media.TOGGLE", 2)).build());
        b.addAction(new Notification.Action.Builder(
                android.R.drawable.ic_media_next, "下一个",
                servicePendingIntent("com.bli.rs.media.NEXT", 3)).build());

        Notification.MediaStyle style = new Notification.MediaStyle();
        if (mSession != null) {
            style.setMediaSession(mSession.getSessionToken());
        }
        style.setShowActionsInCompactView(0, 1, 2);
        b.setStyle(style);
        return b.build();
    }

    private void publishForegroundNow() {
        publishNow(true);
    }

    private void updateMetadataNow() {
        if (mSession == null) return;
        try {
            MediaMetadata.Builder md = new MediaMetadata.Builder()
                    .putString(MediaMetadata.METADATA_KEY_TITLE, mTitle)
                    .putString(MediaMetadata.METADATA_KEY_ARTIST, mArtist)
                    .putString(MediaMetadata.METADATA_KEY_ALBUM, "Bli-RS")
                    .putString(MediaMetadata.METADATA_KEY_DISPLAY_TITLE, mTitle)
                    .putString(MediaMetadata.METADATA_KEY_DISPLAY_SUBTITLE, mArtist)
                    .putLong(MediaMetadata.METADATA_KEY_DURATION, Math.max(0L, mDurationMs));
            if (mArtBitmap != null && !mArtBitmap.isRecycled()) {
                md.putBitmap(MediaMetadata.METADATA_KEY_ART, mArtBitmap);
                md.putBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART, mArtBitmap);
                md.putBitmap(MediaMetadata.METADATA_KEY_DISPLAY_ICON, mArtBitmap);
            }
            mSession.setMetadata(md.build());
        } catch (Throwable ignored) {
        }
    }

    private void publishNow(boolean forceForeground) {
        if (mSession == null) return;
        try {
            mSession.setActive(true);
            long actions = PlaybackState.ACTION_PLAY
                    | PlaybackState.ACTION_PAUSE
                    | PlaybackState.ACTION_PLAY_PAUSE
                    | PlaybackState.ACTION_SKIP_TO_NEXT
                    | PlaybackState.ACTION_SKIP_TO_PREVIOUS
                    | PlaybackState.ACTION_SEEK_TO
                    | PlaybackState.ACTION_FAST_FORWARD
                    | PlaybackState.ACTION_REWIND
                    | PlaybackState.ACTION_STOP;
            int state = mPlaying ? PlaybackState.STATE_PLAYING : PlaybackState.STATE_PAUSED;
            float speed = mPlaying ? 1.0f : 0.0f;
            mSession.setPlaybackState(new PlaybackState.Builder()
                    .setActions(actions)
                    .setState(state, Math.max(0L, mPosMs), speed, android.os.SystemClock.elapsedRealtime())
                    .build());

            Notification notif = buildNotification();
            if (!mForegroundStarted) {
                if (Build.VERSION.SDK_INT >= 34) {
                    startForeground(NOTIF_ID, notif, android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK);
                } else if (Build.VERSION.SDK_INT >= 29) {
                    startForeground(NOTIF_ID, notif, 2); // FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK = 2
                } else {
                    startForeground(NOTIF_ID, notif);
                }
                mForegroundStarted = true;
            } else {
                // 已在前台：用双参数重载刷新通知，避免每次进度同步重复触发前台类型权限校验
                startForeground(NOTIF_ID, notif);
            }
            syncPowerAndFocus();
        } catch (Throwable t) {
            android.util.Log.w("BliMedia", "publishNow error: " + t);
        }
    }

    private void syncPowerAndFocus() {
        try {
            if (mWakeLock != null) {
                if (mPlaying) {
                    if (!mWakeLock.isHeld()) mWakeLock.acquire();
                } else {
                    if (mWakeLock.isHeld()) mWakeLock.release();
                }
            }
            if (mAudioManager != null && mFocusRequest != null) {
                if (mPlaying) {
                    mAudioManager.requestAudioFocus(mFocusRequest);
                } else {
                    mAudioManager.abandonAudioFocusRequest(mFocusRequest);
                }
            }
        } catch (Throwable ignored) {
        }
    }

    private void releasePower() {
        try {
            if (mWakeLock != null && mWakeLock.isHeld()) mWakeLock.release();
            if (mAudioManager != null && mFocusRequest != null) {
                mAudioManager.abandonAudioFocusRequest(mFocusRequest);
            }
        } catch (Throwable ignored) {
        }
    }

    /**
     * Rust 侧唯一入口：更新媒体会话元数据/进度/播放态，并确保服务已在前台运行。
     */
    public static void updatePlayback(
            final String title,
            final String artist,
            final long durationMs,
            final long posMs,
            final boolean playing,
            final byte[] artJpeg) {
        Context ctx = null;
        Activity act = BliBackBridge.currentActivity();
        if (act != null) ctx = act.getApplicationContext();
        if (ctx == null) ctx = sInstance != null ? sInstance.getApplicationContext() : null;
        if (ctx == null) return;
        final Context appCtx = ctx;

        Runnable startTask = new Runnable() {
            @Override
            public void run() {
                try {
                    BliMediaService inst = sInstance;
                    if (inst == null) {
                        Intent it = new Intent(appCtx, BliMediaService.class);
                        if (Build.VERSION.SDK_INT >= 26) {
                            appCtx.startForegroundService(it);
                        } else {
                            appCtx.startService(it);
                        }
                        // onCreate 会异步在 main 线程执行；post 到 main 队列尾部保证 Service 已建好再写状态
                        final Handler h = new Handler(Looper.getMainLooper());
                        h.postDelayed(new Runnable() {
                            @Override public void run() {
                                applyToInstance(title, artist, durationMs, posMs, playing, artJpeg);
                            }
                        }, 60L);
                        h.postDelayed(new Runnable() {
                            @Override public void run() {
                                applyToInstance(title, artist, durationMs, posMs, playing, null);
                            }
                        }, 300L);
                        return;
                    }
                    applyToInstance(title, artist, durationMs, posMs, playing, artJpeg);
                } catch (Throwable t) {
                    android.util.Log.w("BliMedia", "updatePlayback start failed: " + t);
                }
            }
        };

        if (Looper.myLooper() == Looper.getMainLooper()) {
            startTask.run();
        } else {
            new Handler(Looper.getMainLooper()).post(startTask);
        }
    }

    private static void applyToInstance(
            String title, String artist, long durationMs, long posMs, boolean playing, byte[] artJpeg) {
        BliMediaService inst = sInstance;
        if (inst == null) return;
        if (title != null && !title.isEmpty()) inst.mTitle = title;
        if (artist != null) inst.mArtist = artist;
        inst.mDurationMs = durationMs;
        inst.mPosMs = posMs;
        inst.mPlaying = playing;

        boolean artChanged = false;
        if (artJpeg != null && artJpeg.length > 0) {
            try {
                Bitmap bmp = BitmapFactory.decodeByteArray(artJpeg, 0, artJpeg.length);
                if (bmp != null) {
                    inst.mArtJpeg = artJpeg;
                    inst.mArtBitmap = bmp;
                    artChanged = true;
                }
            } catch (Throwable ignored) {
            }
        }
        final boolean hasNewArt = artChanged;
        inst.mMain.post(new Runnable() {
            @Override
            public void run() {
                BliMediaService cur = sInstance;
                if (cur == null) return;
                if (hasNewArt) cur.updateMetadataNow();
                cur.publishNow(true);
            }
        });
    }

    public static void clearPlayback() {
        Runnable r = new Runnable() {
            @Override
            public void run() {
                BliMediaService inst = sInstance;
                try {
                    android.content.Context ctx = BliBackBridge.currentActivity();
                    if (inst != null) ctx = inst.getApplicationContext();
                    NotificationManager nm = ctx != null ? (NotificationManager) ctx.getSystemService(Context.NOTIFICATION_SERVICE) : null;
                    if (inst != null) {
                        inst.releasePower();
                        inst.mMain.removeCallbacksAndMessages(null);
                        if (inst.mSession != null) inst.mSession.setActive(false);
                        inst.stopForeground(true);
                    }
                    if (nm != null) nm.cancel(NOTIF_ID);
                    if (inst != null) {
                        inst.mForegroundStarted = false;
                        inst.stopSelf();
                    }
                } catch (Throwable ignored) {
                }
            }
        };
        if (Looper.myLooper() == Looper.getMainLooper()) r.run();
        else new Handler(Looper.getMainLooper()).post(r);
    }

    public static void ensureNotificationPermission() {
        final Activity act = BliBackBridge.currentActivity();
        if (act == null) return;
        BliBackBridge.ensureNotificationPermission(act);
    }
}
