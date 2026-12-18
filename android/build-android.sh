#!/bin/bash
# Build the Slint/Rust client as an Android APK via the GameActivity Gradle host.
#
# Pipeline: cargo-ndk builds libchatter_ui.so (arm64, debug) -> copied into
# app/src/main/jniLibs -> Gradle assembles + signs the APK.
#
# DEBUG build on purpose: fast iteration, symbols, no LTO. The sealed-sender
# trust root is NO LONGER tied to debug_assertions — it is selected by the
# explicit `dev-trust-root` cargo feature below, which this script enables by
# default because it targets the local dev Vault. See config.rs.
#
# Usage: ./build-android.sh [install]
#   install -> also adb-install to the connected device and set the 50051 tunnel.
#   MULTI_INSTANCE=1 -> build base, .b and .c debug packages in one Gradle run.
set -euo pipefail
cd "$(dirname "$0")"
PROJECT_ROOT="$(cd .. && pwd)"
# Cargo honours CARGO_TARGET_DIR (a worktree sharing one build cache); so must we.
TARGET_DIR="${CARGO_TARGET_DIR:-$PROJECT_ROOT/target}"
# Relative Cargo target paths are relative to the workspace, not android/.
[[ "$TARGET_DIR" = /* ]] || TARGET_DIR="$PROJECT_ROOT/$TARGET_DIR"
export CARGO_TARGET_DIR="$TARGET_DIR"

PREFIX_FLUSH_FEATURE=""
if [ "${CHATTER_ANDROID_PREFIX_FLUSH_EXPERIMENT:-0}" = "1" ]; then
    [ "${RELEASE:-0}" != "1" ] || { echo "FATAL: prefix flush experiment is debug-only" >&2; exit 1; }
    PREFIX_FLUSH_FEATURE=",experimental-prefix-flush"
fi

SWAPPY_FEATURE=""
if [ "${CHATTER_ANDROID_SWAPPY_EXPERIMENT:-0}" = "1" ]; then
    [ "${RELEASE:-0}" != "1" ] || { echo "FATAL: Swappy experiment is debug-only" >&2; exit 1; }
    SWAPPY_FEATURE=",experimental-swappy"
fi

NATIVE_PACING_FEATURE=""
if [ "${CHATTER_ANDROID_NATIVE_PACING_EXPERIMENT:-0}" = "1" ]; then
    [ "${RELEASE:-0}" != "1" ] || { echo "FATAL: native pacing experiment is debug-only" >&2; exit 1; }
    [ -z "$SWAPPY_FEATURE" ] || { echo "FATAL: native pacing and Swappy experiments are mutually exclusive" >&2; exit 1; }
    NATIVE_PACING_FEATURE=",experimental-native-pacing"
fi

# TRACE=1 compiles the Android ATrace probe harness (media::performance_trace)
# back in for a profiling pass. Off by default: the probes are no-op stubs and a
# normal build ships nothing.
TRACE_FEATURE=""
if [ "${TRACE:-0}" = "1" ]; then
    TRACE_FEATURE=",perf-trace"
    echo ">> perf-trace enabled (Android ATrace probes compiled in)"
fi

# Explicit Android metadata; debug retains the historical defaults.
# Validate before bootstrap/download/build work. Android caps codes at 2100000000.
# RELEASE=1 also checks every production input here, before any download or
# build: no dev keys/auto-register, a public non-local endpoint, provisioned
# pins and CA (packaging/check-release-inputs.sh), and an external release
# signer. Nothing is defaulted; see packaging/README.md for the exact inputs.
if [ "${RELEASE:-0}" = "1" ]; then
    [ "${MULTI_INSTANCE:-0}" = "0" ] || { echo "FATAL: MULTI_INSTANCE=1 is debug-only" >&2; exit 1; }
    [ "${1:-}" != "install" ] || { echo "FATAL: RELEASE=1 never installs or tunnels to the dev stack; adb install the APK yourself" >&2; exit 1; }
    [ "${DEV_TRUST_ROOT:-1}" = "0" ] && [ "${DEV_AUTO_REGISTER:-1}" = "0" ] \
        || { echo "FATAL: RELEASE=1 needs DEV_TRUST_ROOT=0 and DEV_AUTO_REGISTER=0" >&2; exit 1; }
    # RUST_ONLY=1 builds just the release cdylib on another host (the signer
    # never leaves the signing machine); that machine packages it with PREBUILT_SO.
    signing_inputs="CHATTER_KEYSTORE CHATTER_KEYSTORE_PASSWORD CHATTER_KEY_ALIAS CHATTER_KEY_PASSWORD"
    [ "${RUST_ONLY:-0}" = "1" ] && signing_inputs=""
    for v in CHATTER_ANDROID_VERSION_CODE CHATTER_ANDROID_VERSION_NAME $signing_inputs; do
        [ -n "${!v:-}" ] || { echo "FATAL: RELEASE=1 needs $v" >&2; exit 1; }
    done
    if [ -n "$signing_inputs" ]; then
        [ -f "$CHATTER_KEYSTORE" ] || { echo "FATAL: CHATTER_KEYSTORE is not a file" >&2; exit 1; }
        # A keystore under the repository is one `git add` from being published.
        case "$(realpath "$CHATTER_KEYSTORE")/" in
            "$(realpath "$PROJECT_ROOT/..")"/*) echo "FATAL: CHATTER_KEYSTORE must live outside the repository" >&2; exit 1 ;;
        esac
    fi
    # Same precedence as chatter-core app/server_endpoint.rs on Android.
    RELEASE_SERVER_URL="${CHATTER_ANDROID_SERVER:-${CHATTER_SERVER_URL:-}}"
    [ -n "$RELEASE_SERVER_URL" ] || { echo "FATAL: RELEASE=1 needs CHATTER_SERVER_URL (or CHATTER_ANDROID_SERVER)" >&2; exit 1; }
    "$PROJECT_ROOT/packaging/check-release-inputs.sh" "$RELEASE_SERVER_URL"
fi
export CHATTER_ANDROID_VERSION_CODE="${CHATTER_ANDROID_VERSION_CODE-1}"
export CHATTER_ANDROID_VERSION_NAME="${CHATTER_ANDROID_VERSION_NAME-0.1.0}"
python3 - <<'VERSION_CHECK'
import os, re, sys
code = os.environ["CHATTER_ANDROID_VERSION_CODE"]
name = os.environ["CHATTER_ANDROID_VERSION_NAME"]
if not re.fullmatch(r"[1-9][0-9]{0,9}", code) or int(code) > 2100000000:
    sys.exit("FATAL: CHATTER_ANDROID_VERSION_CODE must be 1..2100000000 (decimal, no leading zeros)")
if not re.fullmatch(r"[0-9][A-Za-z0-9._+-]{0,63}", name):
    sys.exit("FATAL: CHATTER_ANDROID_VERSION_NAME must be 1..64 ASCII version characters, starting with a digit")
VERSION_CHECK

# ── Toolchain / cross-compile env ───────────────────────────────────────────
export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
export ANDROID_SDK_ROOT="$ANDROID_HOME"
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$ANDROID_HOME/ndk/28.2.13676358}"
export ANDROID_PLATFORM=android-34
export ANDROID_API_LEVEL=34
# i-slint-backend-android-activity build.rs probes for android.jar via android-build.
export ANDROID_JAR="$ANDROID_HOME/platforms/android-34/android.jar"

# GStreamer helper libs (pcre2/gmodule/ffi/orc/iconv/z) still link on mobile.
export GSTREAMER_ROOT_ANDROID="${GSTREAMER_ROOT_ANDROID:-$HOME/gst-android}"
export PKG_CONFIG_ALLOW_CROSS=1
export PKG_CONFIG_LIBDIR="$GSTREAMER_ROOT_ANDROID/arm64/lib/pkgconfig"
export PKG_CONFIG_PATH="$GSTREAMER_ROOT_ANDROID/arm64/lib/pkgconfig"

# SQLCipher crypto provider = webrtc's bundled BoringSSL.
#
# SQLCipher (rusqlite `bundled-sqlcipher`) needs an OpenSSL-API libcrypto. We
# point it at the BoringSSL baked into LiveKit's libwebrtc.a instead of a
# separate OpenSSL — so the whole cdylib has exactly ONE libcrypto (BoringSSL).
# A separate OpenSSL would collide with webrtc's BoringSSL on the same symbol
# names (different ABI) and corrupt the heap in webrtc's network thread on calls.
# SQLCipher 4.6.1 (rusqlite 0.37) is BoringSSL-compatible. Newer SQLCipher
# requires OpenSSL 3 EVP_MAC APIs, absent in the pinned libwebrtc BoringSSL.
# Keep the compatible rusqlite pin until the native SDK supports those APIs.
setup_boringssl_for_sqlcipher() {
    local webrtc_a webrtc_inc stage
    # Bootstrap before any Cargo step: SQLCipher needs these headers/archive
    # while compiling, so asking for a prior successful build was circular.
    export LK_CUSTOM_WEBRTC
    LK_CUSTOM_WEBRTC="$(python3 "$PROJECT_ROOT/android/bootstrap-webrtc.py" "$PROJECT_ROOT" "$TARGET_DIR")"
    webrtc_a="$LK_CUSTOM_WEBRTC/lib/libwebrtc.a"
    webrtc_inc="$LK_CUSTOM_WEBRTC/include/third_party/boringssl/src/include"
    stage="$TARGET_DIR/boringssl-sqlcipher"
    mkdir -p "$stage/lib"
    # -lcrypto resolves to webrtc's BoringSSL. Duplicate of the main libwebrtc.a
    # link is collapsed by -Wl,--allow-multiple-definition (set in build.rs).
    cp -f "$webrtc_a" "$stage/lib/libcrypto.a"
    export OPENSSL_DIR="$stage"
    export OPENSSL_LIB_DIR="$stage/lib"
    export OPENSSL_INCLUDE_DIR="$webrtc_inc"
    export OPENSSL_STATIC=1
    echo ">> SQLCipher → BoringSSL: -lcrypto=$stage/lib/libcrypto.a  headers=$webrtc_inc"
}
[ -n "${PREBUILT_SO:-}" ] || setup_boringssl_for_sqlcipher

# NDK r28 ships only llvm-* tools; openssl-sys (vendored) wants the gnu-named ones.
# The NDK names its host directory x86_64 on Apple silicon too.
NDK_BIN="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$(uname -s | tr '[:upper:]' '[:lower:]')-x86_64/bin"
export RANLIB_aarch64_linux_android="$NDK_BIN/llvm-ranlib"
export NM_aarch64_linux_android="$NDK_BIN/llvm-nm"
export STRIP_aarch64_linux_android="$NDK_BIN/llvm-strip"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_RANLIB="$NDK_BIN/llvm-ranlib"

# 16 KB page alignment for Android 15+ devices (NDK r28 default, set explicitly).
export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384"

# ── 1. Build the cdylib ─────────────────────────────────────────────────────
echo ">> cargo-ndk: building libchatter_ui.so (arm64-v8a)…"
# Mesh is off by default on RELEASE=1 (opt in via MESH=1) and on by default for
# local debug builds (MESH=0 to omit the Bluetooth transport).
if [ "${RELEASE:-0}" = "1" ]; then
    MESH_DEFAULT=0
else
    MESH_DEFAULT=1
fi
MESH_VALUE="${MESH:-$MESH_DEFAULT}"
[[ "$MESH_VALUE" =~ ^[01]$ ]] || { echo "FATAL: MESH must be 0 or 1"; exit 1; }
MESH_FEATURE=""
if [ "$MESH_VALUE" = "1" ]; then
    MESH_FEATURE=",mesh"
    echo ">> mesh enabled (BLE radio + Kotlin bridge)"
else
    echo ">> mesh disabled (pass MESH=1 to enable)"
fi

# Pinned keys. This script targets the local docker-compose stack, whose Vault
# signs with the committed dev keypairs, so it opts into the dev keys
# EXPLICITLY. All four development keys are forgeable by anyone
# with a copy of this repository.
#
# The `dev-trust-root` feature selects the dev value for all four key pins:
#   - the sealed-sender trust root (forged sender certificates = impersonation)
#   - the KT tree-head key         (forged signed tree heads = KT defeated)
#   - the KT VRF key               (public seed defeats query privacy)
#   - the release-update key       (forged update manifests = code execution)
#
# For a real build, export DEV_TRUST_ROOT=0 and all four public-key hex values. Resolve them with
# `scripts/anchors.sh exec` after provisioning in the server repo.
# The TLS CA is the fifth anchor and is required in both modes.
TRUST_ROOT_FEATURE=""
if [ "${DEV_TRUST_ROOT:-1}" = "1" ]; then
    TRUST_ROOT_FEATURE=",dev-trust-root"
    echo ">> !! DEV pinned keys (trust root + KT tree head + VRF + release update) — forgeable, local dev only"
else
    missing=""
    [ -z "${CHATTER_TRUST_ROOT_PUBLIC_KEY_HEX:-}" ] && missing="$missing CHATTER_TRUST_ROOT_PUBLIC_KEY_HEX"
    [ -z "${CHATTER_KT_TREE_HEAD_PUBLIC_KEY_HEX:-}" ] && missing="$missing CHATTER_KT_TREE_HEAD_PUBLIC_KEY_HEX"
    [ -z "${CHATTER_KT_VRF_PUBLIC_KEY_HEX:-}" ] && missing="$missing CHATTER_KT_VRF_PUBLIC_KEY_HEX"
    [ -z "${CHATTER_RELEASE_UPDATE_PUBLIC_KEY_HEX:-}" ] && missing="$missing CHATTER_RELEASE_UPDATE_PUBLIC_KEY_HEX"
    [ -z "${CHATTER_RELEASE_TRANSPARENCY_PUBLIC_KEY_HEX:-}" ] && missing="$missing CHATTER_RELEASE_TRANSPARENCY_PUBLIC_KEY_HEX"
    [ -z "${CHATTER_GROUP_SEND_PUBLIC_PARAMS_HEX:-}" ] && missing="$missing CHATTER_GROUP_SEND_PUBLIC_PARAMS_HEX"
    if [ -n "$missing" ]; then
        echo "FATAL: DEV_TRUST_ROOT=0 but unset:$missing"
        echo
        echo "These public keys are compile-time pins. Without them the cargo build fails"
        echo "(config.rs refuses to fall back to a dev key), so this stops here"
        echo "with a better message than a const-eval panic."
        echo
        echo "Provision keys:  ./scripts/provision-trust-root.sh   (server repo)"
        exit 1
    fi
    echo ">> production pinned keys from the environment"
fi

# The TLS root CA is the fifth pin, separate from DEV_TRUST_ROOT above (which
# covers the four Ed25519 public keys) -- the server has no plaintext mode,
# so every build needs one now, dev-trust-root included. Local dev: point it
# at create-certs.sh's cert. Real build: your server's actual CA.
if [ -z "${CHATTER_TLS_ROOT_CA_PEM:-}" ]; then
    echo "FATAL: CHATTER_TLS_ROOT_CA_PEM is unset."
    echo
    echo "The client trusts ONLY this pinned CA for TLS (never system roots), and"
    echo "the server has no plaintext fallback, so this is a compile-time pin now"
    echo "regardless of DEV_TRUST_ROOT."
    echo
    echo "Local dev:  CHATTER_TLS_ROOT_CA_PEM=\"\$(cat ../../certs/ca.crt)\" $0"
    echo "  (run ./create-certs.sh in the server repo first if that file doesn't exist)"
    exit 1
fi

# QUIC/HTTP3 transport -- probed and preferred over TCP/HTTP2, falls back
# automatically when unreachable. Unconditional now, same as TLS: it's the
# transport, not an opt-in layered on top of one.
QUIC_FEATURE=",quic"

# Tor v3 onion transport for anon mode (Shield). Off by default on RELEASE=1
# (opt in via ONION=1 with CHATTER_ONION_ADDR set). On local debug builds,
# enabled automatically whenever CHATTER_ONION_ADDR is set (ONION=0 to omit).
if [ "${RELEASE:-0}" = "1" ]; then
    ONION_DEFAULT=0
elif [ -n "${CHATTER_ONION_ADDR:-}" ]; then
    ONION_DEFAULT=1
else
    ONION_DEFAULT=0
fi
ONION_VALUE="${ONION:-$ONION_DEFAULT}"
[[ "$ONION_VALUE" =~ ^[01]$ ]] || { echo "FATAL: ONION must be 0 or 1"; exit 1; }
ONION_FEATURE=""
if [ "$ONION_VALUE" = "1" ]; then
    ONION_FEATURE=",onion"
    if [ -n "${CHATTER_ONION_ADDR:-}" ]; then
        echo ">> onion transport pinned: $CHATTER_ONION_ADDR"
    else
        echo ">> onion enabled without CHATTER_ONION_ADDR: Shield will not hide the network location"
    fi
else
    echo ">> onion disabled (pass ONION=1 to enable)"
fi

# Auto-register a throwaway dev account on first launch, with fixed credentials
# that are in this repository in plain sight (chatter-ui `dev_auto_register`).
#
# This is a compile-time cargo feature, NOT a runtime OS check. It used to be
# `cfg!(target_os = "android")` in lib.rs, which is true for every Android build
# — so a RELEASE APK auto-registered with those credentials too. Debug builds
# opt in by default; RELEASE=1 refuses this feature and its public credentials.
#
# Set DEV_AUTO_REGISTER=0 to build the debug APK with the normal register screen.
DEV_AUTO_REGISTER_FEATURE=""
if [ "${DEV_AUTO_REGISTER:-1}" = "1" ]; then
    DEV_AUTO_REGISTER_FEATURE=",dev-auto-register"
    echo ">> !! dev auto-register enabled — first launch self-registers with public credentials"
fi

# RELEASE=1: optimized Rust (profile.release), a signed assembleRelease, and a
# refusal to ship any dev key or the dev auto-register credentials. Signing
# needs CHATTER_KEYSTORE, CHATTER_KEYSTORE_PASSWORD, CHATTER_KEY_ALIAS and
# CHATTER_KEY_PASSWORD (read by app/build.gradle.kts).
RUST_PROFILE=debug; CARGO_PROFILE_FLAG=""; GRADLE_TASK=assembleDebug; APK="app/build/outputs/apk/debug/app-debug.apk"
GRADLE_ARGS=()
# OPT=1: debug-signed APK with optimized Rust ([profile.release-dev]), so a
# device build installs over the dev app while measuring near-release memory
# (the profile.dev .so is ~225 MB of mapped code; release-dev is a fraction).
if [ "${OPT:-0}" = "1" ] && [ "${RELEASE:-0}" != "1" ]; then
    RUST_PROFILE=release-dev; CARGO_PROFILE_FLAG="--profile release-dev"
fi
if [ "${MULTI_INSTANCE:-0}" = "1" ]; then
    GRADLE_ARGS+=(-PmultiInstance=true)
    APK="app/build/outputs/apk/base/debug/app-base-debug.apk"
fi
if [ "${RELEASE:-0}" = "1" ]; then
    # Inputs were refused above; this only selects the release profile.
    RUST_PROFILE=release; CARGO_PROFILE_FLAG="--release"; GRADLE_TASK=assembleRelease
    APK="app/build/outputs/apk/release/app-release.apk"
    # Google Play accepts only an App Bundle for a new app; same signer.
    GRADLE_ARGS+=(:app:bundleRelease)
    AAB="app/build/outputs/bundle/release/app-release.aab"
    rm -f "$AAB"
    echo ">> RELEASE build: production keys, signed"
fi

BUILT_SO="$TARGET_DIR/aarch64-linux-android/$RUST_PROFILE/libchatter_ui.so"
if [ -n "${PREBUILT_SO:-}" ]; then
    BUILT_SO="$PREBUILT_SO"
    echo ">> using prebuilt cdylib $BUILT_SO"
else
( cd "$PROJECT_ROOT" && cargo ndk -t arm64-v8a build --locked -p chatter-ui $CARGO_PROFILE_FLAG \
    --no-default-features --features "mobile${MESH_FEATURE}${TRUST_ROOT_FEATURE}${QUIC_FEATURE}${ONION_FEATURE}${DEV_AUTO_REGISTER_FEATURE}${SWAPPY_FEATURE}${PREFIX_FLUSH_FEATURE}${NATIVE_PACING_FEATURE}${TRACE_FEATURE}" --lib )
fi
if [ "${RUST_ONLY:-0}" = "1" ]; then
    echo "Built: $BUILT_SO"
    exit 0
fi

# ── 2. Stage the .so into the Gradle module ─────────────────────────────────
JNI_DIR="app/src/main/jniLibs/arm64-v8a"
mkdir -p "$JNI_DIR"
python3 "$PROJECT_ROOT/android/prepare-swappy.py" --output-dir "$JNI_DIR" --ndk "$ANDROID_NDK_HOME"
cp "$BUILT_SO" "$JNI_DIR/libchatter_ui.so"
# Strip only the staged copy; target/ retains symbols for native diagnostics.
# --strip-debug leaves the enormous .symtab/.strtab in place. --strip-unneeded
# removes them while preserving dynamic exports (including WebRTC JNI).
"$NDK_BIN/llvm-strip" --strip-unneeded "$JNI_DIR/libchatter_ui.so"
echo ">> staged $(du -h "$JNI_DIR/libchatter_ui.so" | cut -f1) cdylib"

# Note: LiveKit's webrtc Java classes (livekit.org.webrtc / jni_zero) are pulled
# straight from the webrtc-sys download under target/ by app/build.gradle.kts
# (fileTree) — produced by the cargo-ndk step above, so no copy step is needed.

# ── 3. Assemble the APK ─────────────────────────────────────────────────────
echo ">> gradle: $GRADLE_TASK…"
# Android's incremental APK writer can retain large gaps from the previous
# native library. Start the ZIP afresh without rebuilding unchanged classes.
rm -f "$APK"
if [ "${MULTI_INSTANCE:-0}" = "1" ]; then
    for variant in b c; do
        rm -f "app/build/outputs/apk/$variant/debug/app-$variant-debug.apk"
    done
fi
# AGP 9 needs JDK 21+; Gradle 9.8.1 supports the installed stable JDK 27.
JAVA_HOME="${JAVA_HOME:-/usr/lib/jvm/java-27-openjdk}" ./gradlew :app:$GRADLE_TASK "${GRADLE_ARGS[@]}" --no-daemon
[ -f "$APK" ] || { echo "FATAL: $APK missing (unsigned release?)"; exit 1; }
./check-game-text-input.sh "$APK"
if [ "${RELEASE:-0}" = "1" ]; then
    # Prove the shipped APK carries the release signer, never the debug key.
    APKSIGNER="$(ls -d "$ANDROID_HOME"/build-tools/*/apksigner 2>/dev/null | sort -V | tail -1)"
    [ -x "$APKSIGNER" ] || { echo "FATAL: apksigner not found under $ANDROID_HOME/build-tools"; exit 1; }
    SIGNER="$("$APKSIGNER" verify --print-certs "$APK")" || { echo "FATAL: $APK signature does not verify"; exit 1; }
    if grep -q 'certificate DN: .*CN=Android Debug' <<<"$SIGNER"; then
        rm -f "$APK"; echo "FATAL: release APK is signed with the Android debug key; removed"; exit 1
    fi
    echo "$SIGNER" | grep -E 'certificate (DN|SHA-256 digest):'
    (cd "$(dirname "$APK")" && sha256sum "$(basename "$APK")" > "$(basename "$APK").sha256")
    # The bundle is jar-signed (apksigner cannot read it); it must carry the
    # same certificate as the APK, which the digest comparison proves.
    [ -f "$AAB" ] || { echo "FATAL: $AAB missing"; exit 1; }
    APK_DIGEST="$(grep -m1 'certificate SHA-256 digest:' <<<"$SIGNER" | awk '{print $NF}')"
    AAB_DIGEST="$("${JAVA_HOME:-/usr/lib/jvm/java-27-openjdk}/bin/keytool" -printcert -jarfile "$AAB" \
        | awk '/SHA256:/ {print tolower($2); exit}' | tr -d ':')"
    [ -n "$APK_DIGEST" ] && [ "$AAB_DIGEST" = "$APK_DIGEST" ] \
        || { rm -f "$AAB"; echo "FATAL: $AAB is unsigned or not signed by the APK's release certificate; removed"; exit 1; }
    (cd "$(dirname "$AAB")" && sha256sum "$(basename "$AAB")" > "$(basename "$AAB").sha256")
    echo "Bundle: $AAB (upload this one to Google Play)"
fi
echo "------------------------------------------------------------"
echo "Build complete: $APK"
if [ "${MULTI_INSTANCE:-0}" = "1" ]; then
    for variant in b c; do
        variant_apk="app/build/outputs/apk/$variant/debug/app-$variant-debug.apk"
        [ -f "$variant_apk" ] || { echo "FATAL: $variant_apk missing"; exit 1; }
        ./check-game-text-input.sh "$variant_apk"
        echo "Build complete: $variant_apk (com.chatter.client.$variant)"
    done
fi
echo "------------------------------------------------------------"

# ── 4. Optional: install + tunnel ───────────────────────────────────────────
if [ "${1:-}" = "install" ]; then
    ADB="$ANDROID_HOME/platform-tools/adb"
    echo ">> installing + setting reverse tunnels (50051 gRPC, 9444 HTTPS storage)…"
    # 50051 = ConnectRPC server. Presigned storage URLs use the pinned
    # HTTPS edge at 127.0.0.1:9444; tunnel it so uploads work on mobile data.
    # 9000 remains available for legacy local development tools.
    "$ADB" reverse tcp:50051 tcp:50051 || true
    "$ADB" reverse tcp:9000 tcp:9000 || true
    "$ADB" reverse tcp:9444 tcp:9444 || true
    # 7880 = LiveKit signaling (WS), 7881 = LiveKit ICE/TCP media fallback.
    # (UDP media won't tunnel over adb; for real calls use the host LAN IP.)
    "$ADB" reverse tcp:7880 tcp:7880 || true
    "$ADB" reverse tcp:7881 tcp:7881 || true
    "$ADB" install -r -d "$APK"
    "$ADB" shell monkey -p com.chatter.client -c android.intent.category.LAUNCHER 1 >/dev/null 2>&1 || true
    echo ">> launched com.chatter.client"
fi
