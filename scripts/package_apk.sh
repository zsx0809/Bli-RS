#!/usr/bin/env bash
set -e

# ==============================================================================
# Bli-RS 原生极速打包脚本 (纯血 NativeActivity 构建器)
# 无需 Gradle，无需 Android Studio，无需 DEX，0 行 Java，全链路纯 ARM 原生！
# ==============================================================================

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$PROJECT_ROOT"

echo "==> [1/5] 准备打包环境..."
export PATH=/data/data/com.termux/files/usr/bin:$PATH

# 工具路径：Termux 上走 /data/data/...（PATH 里就有），
# CI 上这些工具由 $ANDROID_HOME/build-tools 提供，直接走 PATH 即可。
AAPT2="${AAPT2:-aapt2}"
ZIPALIGN="${ZIPALIGN:-zipalign}"
APKSIGNER="${APKSIGNER:-apksigner}"
ANDROID_JAR="${ANDROID_JAR:-/data/data/com.termux/files/home/Android/Sdk/platforms/android-35/android.jar}"
KEYSTORE="${KEYSTORE:-$HOME/.android/debug.keystore}"

BUILD_DIR="$PROJECT_ROOT/android/build"
DIST_DIR="$PROJECT_ROOT/dist"
rm -rf "$BUILD_DIR"
mkdir -p "$BUILD_DIR/compiled" "$BUILD_DIR/apk_root/lib/arm64-v8a" "$DIST_DIR"

echo "==> [2/5] 编译 Android 资源与清单..."
$AAPT2 compile --dir "$PROJECT_ROOT/android/res" -o "$BUILD_DIR/compiled/resources.zip"
$AAPT2 link -I "$ANDROID_JAR" \
    --manifest "$PROJECT_ROOT/android/AndroidManifest.xml" \
    -o "$BUILD_DIR/base.apk" \
    "$BUILD_DIR/compiled/resources.zip"

echo "==> [3/5] 注入纯血 Rust 与 C++ 运行时 aarch64 动态库 (0 压缩直通)..."
# 优先取 chroot 交叉编译产物 (target/aarch64-linux-android/)，
# 回退到 Termux 原生构建产物 (target/release/)。
SO_PATH="$PROJECT_ROOT/target/aarch64-linux-android/release/libbli_rs.so"
if [ ! -f "$SO_PATH" ]; then
    SO_PATH="$PROJECT_ROOT/target/release/libbli_rs.so"
fi
if [ ! -f "$SO_PATH" ]; then
    SO_PATH="$PROJECT_ROOT/target/debug/libbli_rs.so"
fi
LIBCXX_SO="${LIBCXX_SO:-/data/data/com.termux/files/usr/lib/libc++_shared.so}"

if [ ! -f "$SO_PATH" ]; then
    echo "[-] 错误: 未找到编译产物 libbli_rs.so，请先运行 cargo build --lib"
    exit 1
fi

# 确保 DT_NEEDED 里有 libc++_shared.so（Slint 的 Skia/字体链路需要）
#
# 只在 Termux 原生编译时需要这个补丁：那边的 clang 不会自动带上它。
# CI 用官方 NDK 的 clang 链接，DT_NEEDED 已经正确，不需要也不能 patch。
if [ "${SKIP_PATCHELF:-0}" != "1" ] && command -v patchelf >/dev/null 2>&1; then
    if ! patchelf --print-needed "$SO_PATH" | grep -q '^libc++_shared\.so$'; then
        echo "    patchelf: 补入 libc++_shared.so 依赖"
        patchelf --add-needed libc++_shared.so "$SO_PATH"
    fi
fi
echo "    使用产物: ${SO_PATH#$PROJECT_ROOT/}"

# 若存在 Java 源码且具备 javac + d8 + android.jar，先编译最新 classes.dex 覆盖预编译产物；
# 编译失败或环境缺失时回退使用仓库内已提交的 android/dex/classes.dex。
if ls "$PROJECT_ROOT/android/java/com/bli/rs/"*.java >/dev/null 2>&1; then
    D8_BIN="$(command -v d8 || true)"
    if [ -z "$D8_BIN" ] && [ -n "${ANDROID_HOME:-}" ]; then
        BT=$(ls -1 "$ANDROID_HOME/build-tools" 2>/dev/null | sort -V | tail -1 || true)
        if [ -n "$BT" ] && [ -x "$ANDROID_HOME/build-tools/$BT/d8" ]; then
            D8_BIN="$ANDROID_HOME/build-tools/$BT/d8"
        fi
    fi
    if [ -z "$D8_BIN" ]; then
        for cand in "$HOME/Android/Sdk/build-tools"/*/d8; do
            if [ -x "$cand" ]; then D8_BIN="$cand"; fi
        done
    fi
    JAVAC_BIN="$(command -v javac || true)"
    AJAR="${ANDROID_JAR}"
    if [ ! -f "$AJAR" ] && [ -n "${ANDROID_HOME:-}" ] && [ -f "$ANDROID_HOME/platforms/android-35/android.jar" ]; then
        AJAR="$ANDROID_HOME/platforms/android-35/android.jar"
    fi
    if [ ! -f "$AJAR" ]; then
        AJAR="$HOME/Android/Sdk/platforms/android-35/android.jar"
    fi
    if [ -n "$JAVAC_BIN" ] && [ -n "$D8_BIN" ] && [ -f "$AJAR" ]; then
        echo "    检测到 javac + d8，现场编译最新 Java 桥接层..."
        mkdir -p "$BUILD_DIR/javac_out" "$BUILD_DIR/d8_out"
        if "$JAVAC_BIN" -source 11 -target 11 -classpath "$AJAR" \
            -d "$BUILD_DIR/javac_out" "$PROJECT_ROOT/android/java/com/bli/rs/"*.java; then
            D8_OUT_ABS="$(cd "$BUILD_DIR/d8_out" && pwd)"
            if (cd "$BUILD_DIR/javac_out" && "$D8_BIN" --lib "$AJAR" --min-api 26 --output "$D8_OUT_ABS" $(find . -name '*.class')); then
                if [ -f "$D8_OUT_ABS/classes.dex" ]; then
                    mkdir -p "$PROJECT_ROOT/android/dex"
                    cp "$D8_OUT_ABS/classes.dex" "$PROJECT_ROOT/android/dex/classes.dex"
                    echo "    已更新 android/dex/classes.dex"
                fi
            fi
        fi
    fi
fi

python3 -c "
import zipfile
apk_path = '$BUILD_DIR/base.apk'
so_path = '$SO_PATH'
libcxx_path = '$LIBCXX_SO'
with zipfile.ZipFile(apk_path, 'a', compression=zipfile.ZIP_STORED) as z:
    z.write(so_path, 'lib/arm64-v8a/libbli_rs.so')
    z.write(libcxx_path, 'lib/arm64-v8a/libc++_shared.so')
dex_path = '$PROJECT_ROOT/android/dex/classes.dex'
if __import__('os').path.exists(dex_path):
    with zipfile.ZipFile(apk_path, 'a', compression=zipfile.ZIP_STORED) as z:
        z.write(dex_path, 'classes.dex')
    print('    已注入预编译 classes.dex（BliBackBridge 返回手势接管 + BliMediaService 媒体会话）')
"

echo "==> [4/5] 执行 4 字节与 4KB 页面内存对齐 (zipalign)..."
$ZIPALIGN -p -f 4 "$BUILD_DIR/base.apk" "$BUILD_DIR/aligned.apk"

echo "==> [5/5] 执行 APK 签名 (apksigner V2+V3)..."
OUT_APK="$DIST_DIR/Bli-RS-arm64-v8a.apk"
$APKSIGNER sign \
    --ks "$KEYSTORE" \
    --ks-pass pass:android \
    --key-pass pass:android \
    --out "$OUT_APK" \
    "$BUILD_DIR/aligned.apk"

echo "==> [验证] 校验签名完整性..."
$APKSIGNER verify -v "$OUT_APK"

echo ""
echo "=================================================================="
echo "🎉 恭喜！纯血 Rust APK 已打包完成！"
echo "产物路径: $OUT_APK"
echo "安装命令: pm install -r $OUT_APK"
echo "=================================================================="
