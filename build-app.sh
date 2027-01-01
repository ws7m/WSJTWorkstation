#!/bin/bash
# Builds WSJTWorkstation.app, which holds everything it needs to run.
set -euo pipefail
cd "$(dirname "$0")"

NAME=WSJTWorkstation
TARGET=${CARGO_TARGET_DIR:-target}
APP=$TARGET/$NAME.app
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

[ -d decoder/build ] || cmake -S decoder -B decoder/build
cmake --build decoder/build -j 8 --target ws-decoder
cargo build --release -p workstation

# Build it aside, so a failure cannot leave half an app.
WORK=$(mktemp -d "$TARGET/app.XXXXXX")
trap 'rm -rf "$WORK"' EXIT
NEW=$WORK/$NAME.app
mkdir -p "$NEW/Contents/MacOS" "$NEW/Contents/Frameworks" "$NEW/Contents/Resources"
cp "$TARGET/release/$NAME" decoder/build/ws-decoder "$NEW/Contents/MacOS/"
cp LICENSE "$NEW/Contents/Resources/"

# Copy the Homebrew libraries the decoder uses, and those that they use, so
# that updating Homebrew cannot break the app.
add_libraries() {
    local file=$1 from=$2 lib path
    otool -L "$file" | tail -n +2 | awk '{print $1}' | while read -r lib; do
        case $lib in
            /usr/lib/* | /System/*) continue ;;
            @rpath/* | @loader_path/*) path=$from/${lib##*/} ;;
            *) path=$lib ;;
        esac
        lib_name=${lib##*/}
        if [ "$lib_name" != "${file##*/}" ]; then
            install_name_tool -change "$lib" "@executable_path/../Frameworks/$lib_name" "$file" 2>/dev/null
        fi
        if [ ! -e "$NEW/Contents/Frameworks/$lib_name" ]; then
            cp -L "$path" "$NEW/Contents/Frameworks/$lib_name"
            chmod u+w "$NEW/Contents/Frameworks/$lib_name"
            install_name_tool -id "@executable_path/../Frameworks/$lib_name" "$NEW/Contents/Frameworks/$lib_name" 2>/dev/null
            add_libraries "$NEW/Contents/Frameworks/$lib_name" "$(dirname "$path")"
        fi
    done
}
add_libraries "$NEW/Contents/MacOS/ws-decoder" ""
if otool -L "$NEW"/Contents/MacOS/* "$NEW"/Contents/Frameworks/* | grep -E '^[[:space:]]+(/opt|/usr/local|@rpath)'; then
    echo "The app would still need the libraries above" >&2
    exit 1
fi

ICONS=$WORK/icon.iconset
mkdir "$ICONS"
for size in 16 32 128 256 512; do
    sips -z $size $size crates/app/icon.png --out "$ICONS/icon_${size}x$size.png" >/dev/null
    sips -z $((size * 2)) $((size * 2)) crates/app/icon.png --out "$ICONS/icon_${size}x$size@2x.png" >/dev/null
done
iconutil -c icns "$ICONS" -o "$NEW/Contents/Resources/icon.icns"

cat >"$NEW/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>$NAME</string>
    <key>CFBundleDisplayName</key><string>$NAME</string>
    <key>CFBundleIdentifier</key><string>local.wsjtworkstation</string>
    <key>CFBundleExecutable</key><string>$NAME</string>
    <key>CFBundleIconFile</key><string>icon</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$VERSION</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSLocalNetworkUsageDescription</key>
    <string>To use the radio, and to send contacts to your logging program.</string>
    <key>NSMicrophoneUsageDescription</key>
    <string>To receive the audio of an Icom radio, which arrives as a sound device.</string>
</dict>
</plist>
PLIST

# Apple silicon runs only signed programs; "-" signs without an Apple account.
codesign --force --sign - "$NEW"/Contents/Frameworks/*.dylib "$NEW/Contents/MacOS/ws-decoder"
codesign --force --sign - "$NEW"
codesign --verify --deep --strict "$NEW"

rm -rf "$APP"
mv "$NEW" "$APP"
echo "Built $APP ($VERSION)"
