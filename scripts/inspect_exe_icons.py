import struct
import sys

RT_ICON = 3
RT_GROUP_ICON = 14


def read_pe_icons(path):
    d = open(path, 'rb').read()
    e_lfanew = struct.unpack_from('<I', d, 0x3C)[0]
    assert d[e_lfanew:e_lfanew + 4] == b'PE\0\0', 'not a PE'
    coff = e_lfanew + 4
    machine, nsec, _, _, _, opt_size, _ = struct.unpack_from('<HHIIIHH', d, coff)
    opt = coff + 20
    magic = struct.unpack_from('<H', d, opt)[0]
    nrva_off = opt + (108 if magic == 0x20b else 92)
    nrva = struct.unpack_from('<I', d, nrva_off)[0]
    dirs = nrva_off + 4
    res_rva, res_size = struct.unpack_from('<II', d, dirs + 2 * 8)
    sections = []
    sec = opt + opt_size
    for i in range(nsec):
        name = d[sec:sec + 8].rstrip(b'\0').decode('latin1')
        vsize, vaddr, rawsize, rawptr = struct.unpack_from('<IIII', d, sec + 8)
        sections.append((name, vaddr, vsize, rawptr, rawsize))
        sec += 40

    def rva_to_off(rva):
        for name, vaddr, vsize, rawptr, rawsize in sections:
            if vaddr <= rva < vaddr + max(vsize, rawsize):
                return rawptr + (rva - vaddr)
        raise ValueError('rva not mapped: %x' % rva)

    base = rva_to_off(res_rva)

    def entries(off):
        chars, ts, mj, mn, nnamed, nid = struct.unpack_from('<IIHHHH', d, off)
        out = []
        p = off + 16
        for i in range(nnamed + nid):
            nameid, offset = struct.unpack_from('<II', d, p)
            out.append((nameid, offset))
            p += 8
        return out

    icons = {}
    groups = {}
    for nameid, offset in entries(base):
        rid = nameid & 0x7FFFFFFF
        if rid not in (RT_ICON, RT_GROUP_ICON) or not (offset & 0x80000000):
            continue
        for nameid2, offset2 in entries(base + (offset & 0x7FFFFFFF)):
            icon_id = nameid2 & 0x7FFFFFFF
            if not (offset2 & 0x80000000):
                continue
            for _, offset3 in entries(base + (offset2 & 0x7FFFFFFF)):
                data_off = base + offset3
                data_rva, size, _, _ = struct.unpack_from('<IIII', d, data_off)
                blob = d[rva_to_off(data_rva):rva_to_off(data_rva) + size]
                if rid == RT_ICON:
                    icons[icon_id] = blob
                else:
                    groups[icon_id] = blob
    return icons, groups


def describe(blob):
    if blob[:8] == b'\x89PNG\r\n\x1a\n':
        w, h = struct.unpack_from('>II', blob, 16)
        return 'PNG %dx%d' % (w, h)
    if len(blob) >= 40:
        _, w, h, planes, bpp = struct.unpack_from('<IiiHH', blob, 0)
        return 'DIB %dx%d bpp=%d' % (w, h // 2, bpp)
    return 'unknown %d bytes' % len(blob)


for path in sys.argv[1:]:
    print('==', path)
    icons, groups = read_pe_icons(path)
    for gid, blob in sorted(groups.items()):
        count = struct.unpack_from('<H', blob, 4)[0]
        print('  GROUP_ICON id=%d entries=%d' % (gid, count))
        p = 6
        for i in range(count):
            w, h, colors, rsv, planes, bpp, size, iid = struct.unpack_from('<BBBBHHIH', blob, p)
            body = icons.get(iid, b'')
            print('    entry w=%d h=%d bpp=%d id=%d -> %s'
                  % (w or 256, h or 256, bpp, iid, describe(body) if body else 'MISSING'))
            p += 14
    print('  total RT_ICON resources: %d' % len(icons))
