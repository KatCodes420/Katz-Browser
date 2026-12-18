# Katz Browser for iOS

Native iOS application powered by the Katz Browser Rust engine and Winit.

## Requirements

- macOS with Xcode
- Rust stable
- Rust targets:
  - aarch64-apple-ios
  - aarch64-apple-ios-sim
- XcodeGen

## Build preparation

From the repository root:

    rustup target add aarch64-apple-ios aarch64-apple-ios-sim
    brew install xcodegen

    swift scripts/macos/create_app_icon.swift "$TMPDIR/katz-icon"

    cp "$TMPDIR/katz-icon/icon_512x512@2x.png" \
      platforms/ios/Resources/Assets.xcassets/AppIcon.appiconset/AppIcon.png

    platforms/ios/scripts/build-rust.sh

    cd platforms/ios
    xcodegen generate

## Distribution

Unsigned archives are provided for build validation.

An installable IPA and TestFlight distribution require:
- Apple Developer Program membership
- Apple distribution signing certificate
- Provisioning profile
- App Store Connect credentials
