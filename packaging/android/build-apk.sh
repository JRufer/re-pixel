#!/usr/bin/env bash
# Builds RePixel for Android (arm64 phones and tablets) into an installable APK, with the Android SDK's own tools and
# no Gradle: the app is Rust behind Android's NativeActivity.
#
#   packaging/android/build-apk.sh            # release build, signed with the debug key
#   packaging/android/build-apk.sh --install  # and install it on the device adb sees
#
# Needs: the Android SDK (ANDROID_HOME, default ~/Android/Sdk) with an NDK, a platform (android-34 or later) and
# build-tools; a JDK for apksigner and keytool; rustup. Writes dist/android/RePixel-<version>-android-arm64.apk.
#
# Environment: ANDROID_HOME, ANDROID_NDK_HOME (default: the newest NDK in the SDK), BUILD_TOOLS (default: newest),
# PLATFORM (default: newest android-NN), PROFILE (release|dev, default release), DIST (default dist/android),
# KEYSTORE / KEYSTORE_PASS / KEY_ALIAS (default: the SDK's debug key, made if missing).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
HERE="$ROOT/packaging/android"
INSTALL=0
[[ "${1:-}" == "--install" ]] && INSTALL=1

TARGET=aarch64-linux-android
ABI=arm64-v8a
MIN_API=28

ANDROID_HOME="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Android/Sdk}}"
[[ -d "$ANDROID_HOME" ]] || { echo "No Android SDK at $ANDROID_HOME; set ANDROID_HOME." >&2; exit 1; }
newest() { ls -1 "$1" 2>/dev/null | sort -V | tail -n 1; }
ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$ANDROID_HOME/ndk/$(newest "$ANDROID_HOME/ndk")}"
BUILD_TOOLS="${BUILD_TOOLS:-$ANDROID_HOME/build-tools/$(newest "$ANDROID_HOME/build-tools")}"
PLATFORM="${PLATFORM:-$ANDROID_HOME/platforms/$(ls -1 "$ANDROID_HOME/platforms" | grep '^android-[0-9]*$' | sort -V | tail -n 1)}"
for need in "$ANDROID_NDK_HOME/toolchains" "$BUILD_TOOLS/aapt2" "$BUILD_TOOLS/d8" "$PLATFORM/android.jar"; do
    [[ -e "$need" ]] || { echo "Missing $need" >&2; exit 1; }
done
export ANDROID_HOME ANDROID_NDK_HOME ANDROID_NDK_ROOT="$ANDROID_NDK_HOME"

case "$(uname -s)" in
    Linux) HOST=linux-x86_64 ;;
    Darwin) HOST=darwin-x86_64 ;;
    *) echo "Unsupported build system $(uname -s)" >&2; exit 1 ;;
esac
LLVM="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$HOST/bin"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n 1)"
IFS=. read -r MAJOR MINOR PATCH <<<"$VERSION"
VERSION_CODE=$((MAJOR * 10000 + MINOR * 100 + PATCH))

PROFILE="${PROFILE:-release}"
DIST="${DIST:-$ROOT/dist/android}"
WORK="$ROOT/target/android"
mkdir -p "$WORK" "$DIST"

# --- 1. The Rust library -------------------------------------------------------------------------------------------
rustup target add "$TARGET" >/dev/null
export CC_aarch64_linux_android="$LLVM/${TARGET}${MIN_API}-clang"
export CXX_aarch64_linux_android="$LLVM/${TARGET}${MIN_API}-clang++"
export AR_aarch64_linux_android="$LLVM/llvm-ar"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CC_aarch64_linux_android"
(cd "$ROOT" && cargo build --locked -p repixel-android --target "$TARGET" --profile "$PROFILE")
OUT_DIR="$PROFILE"; [[ "$PROFILE" == dev ]] && OUT_DIR=debug
LIB="$ROOT/target/$TARGET/$OUT_DIR/librepixel_android.so"

# --- 2. The Java side: only the HTTPS verifier's helper classes, prebuilt by their publishers ----------------------
# rustls-platform-verifier checks model downloads' certificates with Android's verifier through three small classes
# it publishes as an AAR (rustls/rustls-platform-verifier, branch maven-archive), written in Kotlin and so needing
# Kotlin's standard library (Maven Central). The AAR's version must be the rustls-platform-verifier-android version
# in Cargo.lock. Both are checked against the hashes their publishers list.
DEPS="$WORK/deps"; mkdir -p "$DEPS"
fetch() { # url file sha256
    if [[ ! -f "$DEPS/$2" ]] || ! echo "$3  $DEPS/$2" | sha256sum -c --status; then
        curl -fsSL "$1" -o "$DEPS/$2.part"
        echo "$3  $DEPS/$2.part" | sha256sum -c --status || { echo "Checksum mismatch for $2" >&2; exit 1; }
        mv "$DEPS/$2.part" "$DEPS/$2"
    fi
}
RPV_VERSION="$(grep -A1 '^name = "rustls-platform-verifier-android"' "$ROOT/Cargo.lock" | sed -n 's/^version = "\(.*\)"/\1/p')"
[[ "$RPV_VERSION" == 0.2.0 ]] || { echo "Cargo.lock wants rustls-platform-verifier-android $RPV_VERSION; update the AAR's URL and hash here." >&2; exit 1; }
fetch "https://raw.githubusercontent.com/rustls/rustls-platform-verifier/maven-archive/android-release-support/maven/org/rustls/rustls-platform-verifier/0.2.0/rustls-platform-verifier-0.2.0.aar" \
    rustls-platform-verifier-0.2.0.aar aa021794230fbc2f0be355999e2cf67398dd563de066a2e17001ffbd0b69101b
fetch "https://repo1.maven.org/maven2/org/jetbrains/kotlin/kotlin-stdlib/2.0.21/kotlin-stdlib-2.0.21.jar" \
    kotlin-stdlib-2.0.21.jar f31cc53f105a7e48c093683bbd5437561d1233920513774b470805641bedbc09
rm -rf "$WORK/aar" "$WORK/dex" && mkdir -p "$WORK/aar" "$WORK/dex"
(cd "$WORK/aar" && unzip -q -o "$DEPS/rustls-platform-verifier-0.2.0.aar" classes.jar)
"$BUILD_TOOLS/d8" --release --min-api "$MIN_API" --lib "$PLATFORM/android.jar" --output "$WORK/dex" \
    "$WORK/aar/classes.jar" "$DEPS/kotlin-stdlib-2.0.21.jar"

# --- 3. Manifest and icon --------------------------------------------------------------------------------------------
rm -rf "$WORK/res" "$WORK/compiled" "$WORK/apk" && mkdir -p "$WORK/res/mipmap-xxxhdpi" "$WORK/compiled" "$WORK/apk/lib/$ABI"
cp "$ROOT/assets/app-icon/hicolor/256x256/apps/io.github.juansebsol.repixel.png" "$WORK/res/mipmap-xxxhdpi/ic_launcher.png"
sed -e "s/@VERSION_NAME@/$VERSION/" -e "s/@VERSION_CODE@/$VERSION_CODE/" "$HERE/AndroidManifest.xml" >"$WORK/AndroidManifest.xml"
"$BUILD_TOOLS/aapt2" compile --dir "$WORK/res" -o "$WORK/compiled/res.zip"
"$BUILD_TOOLS/aapt2" link -o "$WORK/unsigned.apk" -I "$PLATFORM/android.jar" --manifest "$WORK/AndroidManifest.xml" "$WORK/compiled/res.zip"

# --- 4. Library and code into the package ---------------------------------------------------------------------------
cp "$LIB" "$WORK/apk/lib/$ABI/"
if "$LLVM/llvm-readelf" -d "$LIB" | grep -q 'libc++_shared.so'; then
    cp "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$HOST/sysroot/usr/lib/$TARGET/libc++_shared.so" "$WORK/apk/lib/$ABI/"
fi
cp "$WORK/dex/classes.dex" "$WORK/apk/"
(cd "$WORK/apk" && "$BUILD_TOOLS/aapt" add "$WORK/unsigned.apk" classes.dex lib/$ABI/*.so >/dev/null)

# --- 5. Align and sign ---------------------------------------------------------------------------------------------
KEYSTORE="${KEYSTORE:-$HOME/.android/debug.keystore}"
KEYSTORE_PASS="${KEYSTORE_PASS:-android}"
KEY_ALIAS="${KEY_ALIAS:-androiddebugkey}"
if [[ ! -f "$KEYSTORE" ]]; then
    mkdir -p "$(dirname "$KEYSTORE")"
    keytool -genkeypair -keystore "$KEYSTORE" -storepass "$KEYSTORE_PASS" -keypass "$KEYSTORE_PASS" -alias "$KEY_ALIAS" \
        -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=Android Debug,O=Android,C=US" >/dev/null
fi
APK="$DIST/RePixel-$VERSION-android-arm64.apk"
"$BUILD_TOOLS/zipalign" -p -f 4 "$WORK/unsigned.apk" "$WORK/aligned.apk"
"$BUILD_TOOLS/apksigner" sign --ks "$KEYSTORE" --ks-pass "pass:$KEYSTORE_PASS" --ks-key-alias "$KEY_ALIAS" --out "$APK" "$WORK/aligned.apk"
"$BUILD_TOOLS/apksigner" verify "$APK"
echo "Built $APK"

if [[ "$INSTALL" == 1 ]]; then
    adb install -r "$APK"
    adb shell am start -n io.github.juansebsol.repixel/android.app.NativeActivity
fi
