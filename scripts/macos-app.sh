#!/bin/sh
# Builds Hafif.app in target/ so the app opens with a double click on macOS
# (and can be dragged into /Applications).
set -e
cd "$(dirname "$0")/.."

cargo build --release

APP=target/Hafif.app
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/hafif "$APP/Contents/MacOS/hafif"

# App icon (the "Sütun" mark on the night sky), when the macOS tools are there.
if command -v sips >/dev/null && command -v iconutil >/dev/null; then
    TMP=$(mktemp -d)
    SET=$TMP/hafif.iconset
    mkdir -p "$SET"
    cp scripts/icon-1024.png "$TMP/square.png"
    for size in 16 32 128 256 512; do
        sips -z $size $size "$TMP/square.png" --out "$SET/icon_${size}x${size}.png" >/dev/null
        sips -z $((size * 2)) $((size * 2)) "$TMP/square.png" --out "$SET/icon_${size}x${size}@2x.png" >/dev/null
    done
    iconutil -c icns "$SET" -o "$APP/Contents/Resources/hafif.icns"
fi

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Hafif</string>
    <key>CFBundleDisplayName</key><string>Hafif</string>
    <key>CFBundleIdentifier</key><string>app.hafif.desktop</string>
    <key>CFBundleExecutable</key><string>hafif</string>
    <key>CFBundleIconFile</key><string>hafif</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>0.1.0</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <!-- Without these macOS never asks, and calls get a silent microphone
         and no camera. -->
    <key>NSMicrophoneUsageDescription</key><string>Sesli ve görüntülü aramalarda ve sesli mesajlarda sesin karşıya gitmesi için.</string>
    <key>NSCameraUsageDescription</key><string>Görüntülü aramalarda kameranın karşıya gitmesi için.</string>
</dict>
</plist>
PLIST

# Not signed with a developer certificate: an ad-hoc signature lets it run
# on this Mac.
codesign --force --deep --sign - "$APP" 2>/dev/null || true
echo "Hazır: $APP"
