#!/usr/bin/env bash
# Builds, packages and (with --install) installs the Quest client APK.
# No Gradle: cargo-ndk → javac + d8 (one small Java class) → aapt2 link →
# add .so files and classes.dex → zipalign → apksigner.
#
#   crates/quest/build-apk.sh [--debug] [--strip] [--install] [--run]
#   crates/quest/build-apk.sh --strip --release-key FILE [--reinstall] …
#   --strip: no debug info in the library (release artifacts: ~10x smaller)
#   --release-key FILE: sign with this keystore (alias headset-workspaces;
#       apksigner asks for its password) instead of the debug key
#   --reinstall: uninstall first (needed when the installed app is signed
#       with another key); the headset's settings are backed up and restored
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
QUEST="$ROOT/crates/quest"
SDK="${ANDROID_HOME:-$HOME/Android/Sdk}"
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$(ls -d "$SDK"/ndk/* | sort -V | head -1)}"
BT="$(ls -d "$SDK"/build-tools/* | sort -V | tail -1)"
PLATFORM_JAR="$(ls "$SDK"/platforms/android-*/android.jar | sort -V | tail -1)"
PACKAGE=dev.headsetworkspaces.quest

# Khronos OpenXR loader for Android (Maven Central), verified by SHA-1.
LOADER_VER=1.1.65
LOADER_SHA1=b81c1049f63302428fbf473d1b310de51c32b969

PROFILE=release; INSTALL=0; RUN=0; STRIP=0; REINSTALL=0; RELEASE_KEY=
while (( $# )); do
  a="$1"; shift
  case "$a" in
    --release-key) RELEASE_KEY="${1:?--release-key FILE}"; shift ;;
    --reinstall) INSTALL=1; REINSTALL=1 ;;
    --debug) PROFILE=debug ;;
    --install) INSTALL=1 ;;
    --strip) STRIP=1 ;;
    --run) INSTALL=1; RUN=1 ;;
    *) echo "unknown option $a" >&2; exit 2 ;;
  esac
done

OUT="$ROOT/target/apk"
mkdir -p "$OUT"

loader="$OUT/openxr_loader-$LOADER_VER/libopenxr_loader.so"
if [[ ! -f "$loader" ]]; then
  echo "fetching OpenXR loader $LOADER_VER"
  aar="$OUT/openxr_loader_for_android-$LOADER_VER.aar"
  curl -sfL -o "$aar" \
    "https://repo1.maven.org/maven2/org/khronos/openxr/openxr_loader_for_android/$LOADER_VER/openxr_loader_for_android-$LOADER_VER.aar"
  echo "$LOADER_SHA1  $aar" | sha1sum -c --quiet
  mkdir -p "$(dirname "$loader")"
  unzip -p "$aar" jni/arm64-v8a/libopenxr_loader.so > "$loader"
fi

cargo_flags=(-p headset-workspaces-quest)
[[ $PROFILE == release ]] && cargo_flags+=(--release)
(cd "$ROOT" && cargo ndk -t arm64-v8a -P 32 build "${cargo_flags[@]}")

stage="$OUT/stage"
rm -rf "$stage" && mkdir -p "$stage/lib/arm64-v8a"
cp "$ROOT/target/aarch64-linux-android/$PROFILE/libheadset_workspaces_quest.so" "$stage/lib/arm64-v8a/"
cp "$loader" "$stage/lib/arm64-v8a/"
if (( STRIP )); then
  "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-strip --strip-debug \
    "$stage/lib/arm64-v8a/libheadset_workspaces_quest.so"
fi

# Java: the text field for the system keyboard (TextInput.java).
classes="$OUT/classes"
rm -rf "$classes" && mkdir -p "$classes"
javac --release 11 -classpath "$PLATFORM_JAR" -d "$classes" \
  $(find "$QUEST/android/java" -name '*.java') 2>&1 | grep -v '^warning: \[options\]' || true
"$BT/d8" --min-api 32 --lib "$PLATFORM_JAR" --output "$stage" $(find "$classes" -name '*.class')

"$BT/aapt2" link -o "$OUT/unaligned.apk" --manifest "$QUEST/android/AndroidManifest.xml" -I "$PLATFORM_JAR"
(cd "$stage" && zip -q -r -0 "$OUT/unaligned.apk" lib)   # stored: loaded in place
(cd "$stage" && zip -q "$OUT/unaligned.apk" classes.dex)
"$BT/zipalign" -f -p 16 "$OUT/unaligned.apk" "$OUT/aligned.apk"

keystore="$HOME/.android/debug.keystore"
if [[ ! -f "$keystore" ]]; then
  mkdir -p "$(dirname "$keystore")"
  keytool -genkeypair -keystore "$keystore" -storepass android -keypass android \
    -alias androiddebugkey -keyalg RSA -keysize 2048 -validity 10000 \
    -dname "CN=Android Debug,O=Android,C=US" >/dev/null
fi
apk="$OUT/headset-workspaces-quest.apk"
if [[ -n "$RELEASE_KEY" ]]; then
  # Prompts for the keystore password on the terminal.
  "$BT/apksigner" sign --ks "$RELEASE_KEY" --ks-key-alias headset-workspaces \
    --out "$apk" "$OUT/aligned.apk"
  echo "signed with $RELEASE_KEY: $("$BT/apksigner" verify --print-certs "$apk" | grep -m1 'SHA-256')"
else
  "$BT/apksigner" sign --ks "$keystore" --ks-pass pass:android --out "$apk" "$OUT/aligned.apk"
fi
echo "built $apk ($(du -h "$apk" | cut -f1))"

if (( INSTALL )); then
  # The app's files (config with the token, panel choices) die with the app
  # if it is ever uninstalled: keep a copy on this machine, put it back if
  # it is gone after installing.
  files="/sdcard/Android/data/$PACKAGE/files"
  backup="${XDG_CONFIG_HOME:-$HOME/.config}/headset-workspaces/quest"
  mkdir -p "$backup" && chmod 700 "$backup"   # config holds the token
  for f in config panel pins paired; do
    adb pull "$files/$f" "$backup/$f" >/dev/null 2>&1 || true
  done
  # Not incremental: the whole APK is on the headset before "Success"
  # (incremental installs keep streaming afterwards; suspected in a case
  # where the app was removed with its files).
  if (( REINSTALL )); then
    # Settings were just backed up above; the uninstall deletes them.
    adb uninstall "$PACKAGE" || true
  fi
  adb install -r --no-incremental "$apk"
  for f in config panel pins paired; do
    if [[ -f "$backup/$f" ]] && ! adb shell test -f "$files/$f"; then
      adb shell mkdir -p "$files"
      adb push "$backup/$f" "$files/$f" >/dev/null && echo "restored $f from $backup"
    fi
  done
fi
if (( RUN )); then
  adb shell am force-stop "$PACKAGE"
  adb shell am start -n "$PACKAGE/android.app.NativeActivity"
fi
