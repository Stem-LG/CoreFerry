#!/usr/bin/env python3
"""Copies the AppImage runtime (the ELF before the squashfs) out of an existing type-2 AppImage,
with its update information and signature sections blanked, so the copy claims no other app's
update channel or signature.

usage: appimage-runtime.py SOURCE.AppImage OUT
"""
import struct
import sys

src, out = sys.argv[1], sys.argv[2]
data = open(src, 'rb').read(8 * 1024 * 1024)
if data[:4] != b'\x7fELF' or data[8:11] != b'AI\x02':
    sys.exit(f'{src} is not a type-2 AppImage')
shoff, = struct.unpack_from('<Q', data, 0x28)
shentsize, shnum, shstrndx = struct.unpack_from('<HHH', data, 0x3a)
end = shoff + shentsize * shnum
if data[end:end + 4] != b'hsqs':
    sys.exit(f'{src}: no squashfs after its runtime')
runtime = bytearray(data[:end])

def section(i):
    # Elf64_Shdr: name, type, flags, addr, offset, size, ...
    name, _, _, _, offset, size = struct.unpack_from('<IIQQQQ', runtime, shoff + i * shentsize)
    return name, offset, size

_, strtab, _ = section(shstrndx)
for i in range(shnum):
    name, offset, size = section(i)
    label = bytes(runtime[strtab + name:runtime.index(b'\0', strtab + name)]).decode()
    if label in ('.upd_info', '.sha256_sig', '.sig_key'):
        runtime[offset:offset + size] = bytes(size)
open(out, 'wb').write(runtime)
print(f'runtime: {len(runtime)} bytes from {src}')
