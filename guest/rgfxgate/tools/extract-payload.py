"""Takes the signed reims-graphics.bundle out of a prebuilt arm64e RgfxGate kext of Reims vGPU.

RgfxGate embeds the bundle as C arrays (pack-payload.py beside this script): rgfx_payload::f0..,
the files' bytes; rgfx_payload::kFiles, the table that names them ({rel, data, size, is_exec,
is_marker}); and rgfx_payload::kExecCDHashes, every slice's code-directory hash, the guest's first.
The kext is not stripped, so each array is found by its symbol; nothing is executed or verified
against Apple's servers. The hashes are the ones pack-payload.py read from the signed bundle with
codesign on the build Mac; the executable is only listed by its slices here.

    python -I tools/extract-payload.py <RgfxGate Mach-O> <out dir>

Writes <out dir>/reims-graphics.bundle/..., TrustedCode (the slices' hashes, 20 bytes each, as
Stela's guest bundle takes them) and manifest.json (bundle path, hashes, each file's size and
SHA-256). Prints the manifest.
"""
import hashlib
import json
import os
import re
import struct
import sys

PAYLOAD = '__ZN12rgfx_payloadL'  # the symbol table's spelling of rgfx_payload::


def cstr(data, offset):
    return data[offset:data.index(b'\0', offset)].decode('utf-8')


def pointer(value):
    """A pointer as an arm64e kext stores it on disk: the address in the low 48 bits, the upper
    bits for pointer authentication's use at load."""
    return value & ((1 << 48) - 1)


class MachO:
    def __init__(self, data):
        self.data = data
        magic, _, _, _, ncmds, _, _, _ = struct.unpack_from('<IiiIIIII', data, 0)
        assert magic == 0xfeedfacf, 'not a little-endian 64-bit Mach-O'
        self.sections = []
        self.symbols = {}
        offset = 32
        for _ in range(ncmds):
            cmd, size = struct.unpack_from('<II', data, offset)
            if cmd == 0x19:
                nsects, = struct.unpack_from('<I', data, offset + 64)
                for index in range(nsects):
                    at = offset + 72 + index * 80
                    address, length, file_offset = struct.unpack_from('<QQI', data, at + 32)
                    self.sections.append((address, length, file_offset))
            elif cmd == 0x2:
                symoff, nsyms, stroff, _ = struct.unpack_from('<IIII', data, offset + 8)
                for index in range(nsyms):
                    strx, kind, _, _, value = struct.unpack_from('<IBBHQ', data, symoff + index * 16)
                    if kind & 0x0E == 0x0E:
                        self.symbols[cstr(data, stroff + strx)] = value
            offset += size

    def offset(self, address):
        for base, length, file_offset in self.sections:
            if base <= address < base + length:
                return file_offset + address - base
        raise ValueError('no section holds 0x%x' % address)

    def read(self, address, length):
        offset = self.offset(address)
        return self.data[offset:offset + length]


def slices(executable):
    """The CPU types of a Mach-O's slices: a fat file's, or the one thin file's."""
    magic, cputype = struct.unpack_from('>II', executable, 0)
    if magic != 0xcafebabe:
        return [hex(cputype)]
    count, = struct.unpack_from('>I', executable, 4)
    return [hex(struct.unpack_from('>I', executable, 8 + index * 20)[0]) for index in range(count)]


def main():
    source, out = sys.argv[1], sys.argv[2]
    data = open(source, 'rb').read()
    mach = MachO(data)
    names = {re.sub(r'^__ZN12rgfx_payloadL\d+', '', name)[:-1]: value
             for name, value in mach.symbols.items() if name.startswith(PAYLOAD)}
    files_address = names['kFiles']
    # kFileCount and kExecCDHashCount are folded into their uses: the table ends where kDirs begins.
    count = (names['kDirs'] - files_address) // 24
    files = []
    for index in range(count):
        rel_pointer, data_pointer, size, is_exec, is_marker = struct.unpack_from('<QQIBB', mach.read(files_address + index * 24, 24))
        files.append({'rel': cstr(data, mach.offset(pointer(rel_pointer))), 'size': size,
                      'is_exec': bool(is_exec), 'is_marker': bool(is_marker),
                      'data': mach.read(pointer(data_pointer), size)})
    bundle_path = cstr(data, mach.offset(names['kBundlePath']))
    executable = next(item['data'] for item in files if item['is_exec'])
    marker = next(item for item in files if item['is_marker'])
    kinds = slices(executable)
    embedded = [mach.read(names['kExecCDHashes'] + index * 20, 20).hex() for index in range(len(kinds))]
    assert marker['rel'].startswith('Contents/Resources/wire-version-'), marker['rel']
    os.makedirs(out, exist_ok=True)
    root = os.path.join(out, os.path.basename(bundle_path))
    manifest = {'source': os.path.basename(source), 'source_sha256': hashlib.sha256(data).hexdigest(),
                'bundle_path': bundle_path, 'cdhashes': embedded, 'slices': kinds, 'files': []}
    for item in files:
        target = os.path.join(root, *item['rel'].split('/'))
        os.makedirs(os.path.dirname(target), exist_ok=True)
        with open(target, 'wb') as f:
            f.write(item['data'])
        manifest['files'].append({'rel': item['rel'], 'size': item['size'], 'is_exec': item['is_exec'],
                                  'is_marker': item['is_marker'], 'sha256': hashlib.sha256(item['data']).hexdigest()})
    with open(os.path.join(out, 'TrustedCode'), 'wb') as f:
        f.write(b''.join(bytes.fromhex(value) for value in embedded))
    with open(os.path.join(out, 'manifest.json'), 'w', encoding='utf-8', newline='\n') as f:
        json.dump(manifest, f, indent=2)
        f.write('\n')
    print(json.dumps(manifest, indent=2))


if __name__ == '__main__':
    main()
