#!/bin/sh
# Turns System Integrity Protection off in a reims-ctl macOS VM, so the CoreFerry guest agent can be
# given its permissions (Screen Recording, Accessibility) by writing TCC's database as root, with no
# clicks in System Settings.
#
# reims-ctl boots macOS through OpenCore, whose config sets the csr-active-config NVRAM variable at
# every boot. This rewrites that value in the VM's OpenCore image. The VM must be stopped.
# `reims-ctl update-opencore` (or a change of graphics) makes the image again and turns SIP back on;
# run this again after one.
#
# Usage: scripts/disable-sip.sh [VM] [CSR]   (defaults: mac, 0x0fef = SIP off; 0 turns it back on)
set -eu
VM=${1:-mac}
CSR=${2:-0x0fef}
DIR="$HOME/.local/share/reims-ctl/vms/$VM"
IMG="$DIR/opencore.qcow2"
QEMU_IMG=${QEMU_IMG:-$(command -v qemu-img || { [ -x "$HOME/.local/share/reims-ctl/qemu/current/bin/qemu-img" ] && echo "$HOME/.local/share/reims-ctl/qemu/current/bin/qemu-img"; } || echo "$HOME/.cache/reims-ctl/qemu-build-linux-x86_64/qemu-img")}

[ -f "$IMG" ] || { echo "no OpenCore image at $IMG" >&2; exit 1; }
if "$HOME/.cargo/bin/reims-ctl" show "$VM" | grep -q 'state *running'; then
    echo "$VM is running; stop it first (reims-ctl stop $VM)" >&2
    exit 1
fi

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
"$QEMU_IMG" convert -O raw "$IMG" "$WORK/oc.raw"

# The EFI system partition's byte offset, for mtools.
START=$(LC_ALL=C fdisk -l "$WORK/oc.raw" | awk '/^.*oc\.raw1/ {print $2}')
export MTOOLS_SKIP_CHECK=1
PART="$WORK/oc.raw@@$((START * 512))"
mcopy -n -i "$PART" ::/EFI/OC/config.plist "$WORK/config.plist"

python3 -I - "$WORK/config.plist" "$CSR" <<'EOF'
import plistlib, struct, sys
path, csr = sys.argv[1], int(sys.argv[2], 0)
with open(path, "rb") as f:
    p = plistlib.load(f)
apple = "7C436110-AB2A-4BBB-A880-FE41995C9F82"
nv = p.setdefault("NVRAM", {})
nv.setdefault("Add", {}).setdefault(apple, {})["csr-active-config"] = struct.pack("<I", csr)
# The variable is replaced, not kept, at every boot.
dele = nv.setdefault("Delete", {}).setdefault(apple, [])
if "csr-active-config" not in dele:
    dele.append("csr-active-config")
with open(path, "wb") as f:
    plistlib.dump(p, f)
print(f"csr-active-config = {csr:#06x}")
EOF

mcopy -o -i "$PART" "$WORK/config.plist" ::/EFI/OC/config.plist
cp "$IMG" "$IMG.before-sip"
"$QEMU_IMG" convert -O qcow2 "$WORK/oc.raw" "$WORK/oc.qcow2"
mv "$WORK/oc.qcow2" "$IMG"
echo "updated $IMG (previous image kept as $IMG.before-sip)"
