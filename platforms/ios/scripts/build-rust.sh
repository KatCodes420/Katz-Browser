#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
IOS_DIR="$ROOT_DIR/platforms/ios"
BUILD_DIR="$IOS_DIR/Build"

mkdir -p "$BUILD_DIR" "$IOS_DIR/Config"

build_target() {
    local target="$1"
    local log="$BUILD_DIR/${target}.log"
    local library="$ROOT_DIR/target/$target/release/libkatz_gui_ios.a"

    echo "Building Rust iOS target: $target" >&2

    if ! (
        cd "$ROOT_DIR"
        cargo rustc --locked --release \
            -p katz-gui-ios \
            --target "$target" \
            -- --print=native-static-libs
    ) >"$log" 2>&1; then
        cat "$log" >&2
        return 1
    fi

    cat "$log" >&2

    test -s "$library" || {
        echo "Missing Rust static library: $library" >&2
        return 1
    }

    local flags
    # Strip ANSI color codes and tolerate leading whitespace in rustc output.
    flags="$(perl -pe 's/\e\[[0-9;]*[[:alpha:]]//g' "$log" |
        sed -nE 's/^[[:space:]]*note: native-static-libs:[[:space:]]*//p' |
        tail -n 1)"

    if [[ -z "$flags" ]]; then
        echo "Could not obtain native linker flags for $target." >&2
        return 1
    fi

    printf '%s' "$flags"
}

DEVICE_FLAGS="$(build_target aarch64-apple-ios)"
SIMULATOR_FLAGS="$(build_target aarch64-apple-ios-sim)"

cat > "$IOS_DIR/Config/RustLinking.xcconfig" <<EOF_CONFIG
OTHER_LDFLAGS[sdk=iphoneos*] = \$(inherited) $DEVICE_FLAGS
OTHER_LDFLAGS[sdk=iphonesimulator*] = \$(inherited) $SIMULATOR_FLAGS
EOF_CONFIG

XCFRAMEWORK="$BUILD_DIR/KatzGui.xcframework"

rm -rf "$XCFRAMEWORK"

xcodebuild -create-xcframework \
    -library "$ROOT_DIR/target/aarch64-apple-ios/release/libkatz_gui_ios.a" \
    -headers "$IOS_DIR/Include" \
    -library "$ROOT_DIR/target/aarch64-apple-ios-sim/release/libkatz_gui_ios.a" \
    -headers "$IOS_DIR/Include" \
    -output "$XCFRAMEWORK"

test -f "$XCFRAMEWORK/Info.plist"

echo "Rust iOS XCFramework created: $XCFRAMEWORK"
