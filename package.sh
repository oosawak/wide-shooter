#!/bin/sh
# Build the aarch64 binary and assemble the FJ1 userapp package:
#   dist/userapp/wide-shooter/{manifest.json, icon.bmp, app/start}
# Copy dist/userapp/ onto the root of a USB stick and insert it into the FJ1.
set -e
cd "$(dirname "$0")"
export PATH="$HOME/workspace/tools/cargo/bin:$PATH"

cargo build --release --target aarch64-unknown-linux-musl

APP=dist/userapp/wide-shooter
mkdir -p "$APP/app"
cp target/aarch64-unknown-linux-musl/release/fj1-wide-shooter "$APP/app/start"
chmod +x "$APP/app/start"
python3 make_icon.py "$APP/icon.bmp"
cat > "$APP/manifest.json" <<'JSON'
{
  "name": "Wide Shooter",
  "version": "0.2.0",
  "author": "Lyre3 Games",
  "entrypoint": "app/start",
  "icon": "icon.bmp"
}
JSON
echo "package ready: $APP"
find dist -type f | sort
