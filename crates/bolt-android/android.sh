#!/usr/bin/env bash
# Builds the Android app.
#
# usage: android.sh <out.apk> <target>...
#
# Targets are Rust's, for example aarch64-linux-android. Needs ANDROID_HOME
# with a platform, build tools and an NDK, Python, and a JDK for signing. Signs with
# the key in $BOLT_KEYSTORE (password in $BOLT_KEYSTORE_PASSWORD), or else with
# a test key that it creates. BOLT_DEBUGGABLE=1 makes an app that profilers can
# look into.
set -euo pipefail

out=$(realpath -m "$1")
shift
here=$(cd "$(dirname "$0")" && pwd)
min_api=26
newest() { printf '%s\n' "$1"/* | sort -V | tail -1; }
tools=$(newest "$ANDROID_HOME/build-tools")
platform=$(newest "$ANDROID_HOME/platforms")
bin=$(newest "$ANDROID_HOME/ndk")/toolchains/llvm/prebuilt/linux-x86_64/bin
target_dir=${CARGO_TARGET_DIR:-$here/../../target}

work=$(mktemp -d)
trap 'rm -r "$work"' EXIT

for target in "$@"; do
    case $target in
        aarch64-linux-android) abi=arm64-v8a clang=$target ;;
        armv7-linux-androideabi) abi=armeabi-v7a clang=armv7a-linux-androideabi ;;
        i686-linux-android) abi=x86 clang=$target ;;
        x86_64-linux-android) abi=x86_64 clang=$target ;;
        *) echo "unknown target $target" >&2; exit 1 ;;
    esac
    name=${target//-/_}
    export "CARGO_TARGET_${name^^}_LINKER=$bin/$clang$min_api-clang"
    export "CC_$name=$bin/$clang$min_api-clang" "AR_$name=$bin/llvm-ar"
    # Newer devices load memory in pages of 16 KiB.
    flags="-C link-arg=-Wl,-z,max-page-size=16384"
    # Rust leaves out NEON, which the decoders need to keep up. Televisions with
    # Android 8 or later have at least this processor.
    if [ "$abi" = armeabi-v7a ]; then flags+=" -C target-cpu=cortex-a7"; fi
    export "CARGO_TARGET_${name^^}_RUSTFLAGS=$flags"
    cargo build --release --locked -p bolt-android --target "$target"
    mkdir -p "$work/lib/$abi"
    cp "$target_dir/$target/release/libbolt_android.so" "$work/lib/$abi/"
done

# The licences go into the package, as there is nothing else to put them beside.
mkdir "$work/assets"
cp "$here/../../LICENSE" "$work/assets/"
(cd "$here" && python3 ../../.github/licences.py "$@") > "$work/assets/THIRD-PARTY-LICENCES.txt"

version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$here/../../Cargo.toml")
"$tools/aapt2" compile --dir "$here/res" -o "$work/res.zip"
"$tools/aapt2" link -o "$work/app.apk" "$work/res.zip" --manifest "$here/AndroidManifest.xml" \
    -A "$work/assets" -I "$platform/android.jar" --min-sdk-version $min_api --target-sdk-version 36 \
    --version-code "${BOLT_VERSION_CODE:-1}" --version-name "$version" ${BOLT_DEBUGGABLE:+--debug-mode}
# Not compressed, so that Android can load the libraries from the package.
"$JAVA_HOME/bin/jar" --update --no-manifest --no-compress --file "$work/app.apk" -C "$work" lib
"$tools/zipalign" -P 16 4 "$work/app.apk" "$work/aligned.apk"

if [ -z "${BOLT_KEYSTORE:-}" ]; then
    BOLT_KEYSTORE=$HOME/.android/debug.keystore BOLT_KEYSTORE_PASSWORD=android
    if [ ! -e "$BOLT_KEYSTORE" ]; then
        mkdir -p "$(dirname "$BOLT_KEYSTORE")"
        "$JAVA_HOME/bin/keytool" -genkeypair -keystore "$BOLT_KEYSTORE" -storepass android \
            -alias test -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=Bolt TV test"
    fi
fi
export BOLT_KEYSTORE_PASSWORD
"$tools/apksigner" sign --ks "$BOLT_KEYSTORE" --ks-pass env:BOLT_KEYSTORE_PASSWORD \
    --out "$out" "$work/aligned.apk"
echo "$out"
