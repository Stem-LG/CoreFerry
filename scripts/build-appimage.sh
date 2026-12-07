#!/bin/sh
# Builds dist/CoreFerry-x86_64.AppImage: the CoreFerry window (coreferry) and ferry-proto, which
# shows Mac apps in Linux windows. GTK 4 and libadwaita (1.6 or later) come from the system, as on
# any GNOME desktop; reims-ctl (reims-vgpu's) must be installed, and the VM reachable over ssh.
#
# An AppImage is the AppImage runtime (a small static ELF) followed by a squashfs of the app. The
# runtime comes from APPIMAGE_RUNTIME, a runtime file (such as runtime-x86_64 from
# github.com/AppImage/type2-runtime/releases), or is taken from another type-2 AppImage given in
# RUNTIME_FROM, with that AppImage's update and signature sections blanked.
#
# Needs mksquashfs (squashfs-tools). Run from the repository:
#   RUNTIME_FROM=~/AppImages/some.AppImage sh scripts/build-appimage.sh
set -eu
cd "$(dirname "$0")/.."
ROOT=$PWD
APPDIR="$ROOT/target/AppDir"
OUT="$ROOT/dist/CoreFerry-x86_64.AppImage"

RUNTIME="${APPIMAGE_RUNTIME:-}"
if [ -z "$RUNTIME" ]; then
    if [ -z "${RUNTIME_FROM:-}" ]; then
        echo "set APPIMAGE_RUNTIME to an AppImage runtime, or RUNTIME_FROM to a type-2 AppImage" >&2
        exit 2
    fi
    RUNTIME="$ROOT/target/appimage-runtime"
    python3 scripts/appimage-runtime.py "$RUNTIME_FROM" "$RUNTIME"
fi

cargo build --release -p coreferry -p ferry-proto

rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/applications" "$APPDIR/usr/share/icons/hicolor/scalable/apps"
cp target/release/coreferry target/release/ferry-proto "$APPDIR/usr/bin/"
cp app/data/app.corethic.CoreFerry.desktop "$APPDIR/usr/share/applications/"
cp app/data/app.corethic.CoreFerry.svg "$APPDIR/usr/share/icons/hicolor/scalable/apps/"
# What setup uses: the SIP switch for a new VM's OpenCore image, and the guest agent, prebuilt.
mkdir -p "$APPDIR/usr/share/coreferry/scripts" "$APPDIR/usr/share/coreferry/guest/prebuilt"
cp scripts/disable-sip.sh "$APPDIR/usr/share/coreferry/scripts/"
cp guest/prebuilt/coreferry-guest.tar.gz "$APPDIR/usr/share/coreferry/guest/prebuilt/"
# Credits, and the licences of what the binaries are built with.
cp THIRD_PARTY_NOTICES.md THIRD_PARTY_LICENSES.txt "$APPDIR/usr/share/coreferry/"
# The AppImage's top level: its desktop entry, icon and entry point.
cp app/data/app.corethic.CoreFerry.desktop app/data/app.corethic.CoreFerry.svg "$APPDIR/"
ln -s app.corethic.CoreFerry.svg "$APPDIR/.DirIcon"
cat > "$APPDIR/AppRun" <<'RUN'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
export PATH="$HERE/usr/bin:$PATH"
export XDG_DATA_DIRS="$HERE/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
exec "$HERE/usr/bin/coreferry" "$@"
RUN
chmod +x "$APPDIR/AppRun"

mkdir -p "$ROOT/dist"
SQUASH="$ROOT/target/CoreFerry.squashfs"
rm -f "$SQUASH"
mksquashfs "$APPDIR" "$SQUASH" -root-owned -noappend -comp zstd -quiet
cat "$RUNTIME" "$SQUASH" > "$OUT.part"
chmod 755 "$OUT.part"
mv "$OUT.part" "$OUT"
rm -f "$SQUASH"
echo "built $OUT ($(du -h "$OUT" | cut -f1))"
