#!/bin/sh
# Builds dist/CoreFerry-x86_64.AppImage: the CoreFerry window (coreferry) and ferry-proto, which
# shows Mac apps in Linux windows, with the libraries they need (GTK 4, libadwaita, glibc…) taken
# from this system; reims-ctl (reims-vgpu's) must be installed, and the VM reachable over ssh.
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
cp target/release/coreferry "$APPDIR/usr/bin/"
# Everything both binaries load, glibc and its loader included: the AppImage runs on distributions
# older than this one, with no GTK 4 or libadwaita installed. Only the graphics stack is the system's.
python3 scripts/bundle-libs.py "$APPDIR/usr/lib" target/release/coreferry target/release/ferry-proto \
    --notices "$APPDIR/usr/share/coreferry"
# GTK's settings schemas, which it aborts without.
mkdir -p "$APPDIR/usr/share/glib-2.0/schemas"
cp /usr/share/glib-2.0/schemas/org.gtk.gtk4.*.xml "$APPDIR/usr/share/glib-2.0/schemas/"
glib-compile-schemas "$APPDIR/usr/share/glib-2.0/schemas"
# The symbolic icons the window uses, for systems without the Adwaita icon theme.
for icon in application-x-executable computer dialog-warning object-select open-menu preferences-system \
        system-software-install power-profile-performance view-app-grid; do
    f=$(find /usr/share/icons/Adwaita/symbolic -name "$icon-symbolic.svg" -print -quit)
    [ -n "$f" ] || { echo "missing icon $icon" >&2; exit 1; }
    cp "$f" "$APPDIR/usr/share/icons/"  # loose, in the search path the window adds
done
# ferry-proto runs from a copy outside the AppImage (its windows outlive the CoreFerry window), so
# it gets a directory of its own to copy: the binary, its libraries, and `run`, which starts it.
FERRY="$APPDIR/usr/libexec/ferry-proto"
mkdir -p "$FERRY"
cp target/release/ferry-proto "$FERRY/"
python3 scripts/bundle-libs.py "$FERRY/lib" target/release/ferry-proto
cat > "$FERRY/run" <<'RUN'
#!/bin/sh
D="$(dirname "$(readlink -f "$0")")"
export FERRY_EXE="$D/run"
exec "$D/lib/ld-linux-x86-64.so.2" --library-path "$D/lib" --argv0 ferry-proto "$D/ferry-proto" "$@"
RUN
chmod +x "$FERRY/run"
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
export XDG_DATA_DIRS="$HERE/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
export COREFERRY_EXE="$HERE/usr/bin/coreferry"
# GTK's software renderer: the bundled GTK with an older system's GPU drivers (Mesa 23 on Ubuntu
# 22.04, for one) can draw an all-black window, and this one is simple enough to draw on the CPU.
# GSK_RENDERER=gl or vulkan picks the GPU again.
export GSK_RENDERER="${GSK_RENDERER:-cairo}"
# The bundled loader and libraries; programs CoreFerry starts (ssh, systemd-run…) use the system's.
exec "$HERE/usr/lib/ld-linux-x86-64.so.2" --library-path "$HERE/usr/lib" --argv0 coreferry \
    "$HERE/usr/bin/coreferry" "$@"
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
