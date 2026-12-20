#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

VERSION=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)
VERSION="${VERSION:-0.2.11}"
ARCH=$(uname -m)
if [ "$ARCH" = "aarch64" ] || [ "$ARCH" = "arm64" ]; then
    ARCH_LABEL="arm64"
else
    ARCH_LABEL="$ARCH"
fi

cargo build --release -p quasar -p quasar-awdl-helper

APP="target/release/Quasar.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP/Contents/Library/LaunchDaemons"
cp target/release/quasar "$APP/Contents/MacOS/quasar"
cp target/release/quasar-awdl-helper "$APP/Contents/MacOS/quasar-awdl-helper"
cp crates/app/assets/quasar.icns "$APP/Contents/Resources/quasar.icns"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Quasar</string>
    <key>CFBundleDisplayName</key><string>Quasar</string>
    <key>CFBundleIdentifier</key><string>dev.nocte.quasar</string>
    <key>CFBundleVersion</key><string>${VERSION}</string>
    <key>CFBundleShortVersionString</key><string>${VERSION}</string>
    <key>CFBundleExecutable</key><string>quasar</string>
    <key>CFBundleIconFile</key><string>quasar.icns</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
    <key>CADisableMinimumFrameDurationOnPhone</key><true/>
    <key>NSApplicationUpdateCycleEnabled</key><false/>
    <key>NSMicrophoneUsageDescription</key><string>Quasar uses the microphone only when you enable it in Settings during a stream.</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.games</string>
</dict>
</plist>
PLIST

cat > "$APP/Contents/Library/LaunchDaemons/dev.nocte.quasar.awdlhelper.plist" <<'DAEMON'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>dev.nocte.quasar.awdlhelper</string>
    <key>BundleProgram</key>
    <string>Contents/MacOS/quasar-awdl-helper</string>
    <key>MachServices</key>
    <dict>
        <key>dev.nocte.quasar.awdlhelper</key>
        <true/>
    </dict>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>dev.nocte.quasar</string>
    </array>
</dict>
</plist>
DAEMON

codesign --force --sign - "$APP/Contents/MacOS/quasar-awdl-helper"
codesign --force --sign - "$APP"
echo "Built $APP (v${VERSION})"

if [ "${RELEASE_ARCHIVE:-0}" = "1" ]; then
    ARCHIVE="target/release/Quasar-${VERSION}-macos-${ARCH_LABEL}.zip"
    rm -f "$ARCHIVE" "${ARCHIVE}.sha256"
    /usr/bin/ditto -c -k --sequesterRsrc --keepParent "$APP" "$ARCHIVE"
    (cd target/release && /usr/bin/shasum -a 256 "$(basename "$ARCHIVE")" > "$(basename "$ARCHIVE").sha256")
    echo "Created release archive: $ARCHIVE"
    echo "Created SHA-256 checksum: ${ARCHIVE}.sha256"
fi

if [ "${NO_OPEN:-0}" != "1" ]; then
    open "$APP" || true
fi
