#!/usr/bin/python3
"""The GPU host image's boot prefetch list (/etc/fcvm-fleet/boot-prefetch.list), which
boot-init.c has the static prefetch (fleet/ami/tile/prefetch.c) read at every boot, 64 pieces at
a time from the kernel's first run of init. Lines are `path<TAB>offset<TAB>length`.

    boot-list.py order PIECES
        PIECES is resident.py's list of what the boot after prep read from the root volume.
        Rewrites it in the order the boot needs the pieces (ORDER below), keeping resident.py's
        order within a group.
    boot-list.py assemble PIECES LAUNCH OUT
        Writes OUT: the boot's pieces, then every file LAUNCH names (warm-root.sh: what a GPU
        VM launch read), whole. Refuses a boot list without the store's tools: the boot it was
        recorded from did not restore the store, and a woken host's boot does. The first image
        of a lineage, built from an image with no store, sets BOOT_LIST_WITHOUT_STORE=1.

The order is that of a boot of the host image (g4dn.metal, 2026-12-13, a trace of the pages the
boot added to the page cache, mm_filemap_add_to_page_cache): systemd and the libraries it loads
(0.0 to 0.1 s after the kernel ran init), its unit files, the kernel modules (0.2 s), cloud-init's
Python and udev (1.7 to 1.9 s), then the rest, where the store's tools come last (mkfs.btrfs at
6.7 s, zstd, tar and boto3 at 7.5 s). The whole list is 886 distinct 512 KiB blocks of the volume,
about 2.4 s of a cold volume's reads at 64 in flight.
"""
import os
import sys

ORDER = (
    ("/etc/ld.so.cache", "/usr/lib/systemd/systemd", "/usr/lib/x86_64-linux-gnu/systemd/",
     "/usr/lib/x86_64-linux-gnu/lib"),
    ("/etc/systemd/", "/usr/lib/systemd/", "/etc/", "/usr/lib/environment.d/"),
    ("/usr/lib/udev/", "/usr/lib/modules/", "/usr/lib/x86_64-linux-gnu/"),
    ("/usr/bin/python3", "/usr/lib/python3.", "/usr/lib/python3/dist-packages/cloudinit/"),
)
# What store.sh runs to restore the store: s3-cat.py (boto3, botocore), zstd, tar, mkfs.btrfs.
STORE_TOOLS = ("s3-cat.py", "zstd", "tar", "mkfs.btrfs")


def group(path):
    for i, prefixes in enumerate(ORDER):
        if path.startswith(prefixes):
            return i
    return len(ORDER)


def read_pieces(path):
    out = []
    with open(path) as f:
        for line in f:
            fields = line.rstrip("\n").split("\t")
            if len(fields) == 3 and fields[1].isdigit() and fields[2].isdigit() and int(fields[2]) > 0:
                out.append((fields[0], int(fields[1]), int(fields[2])))
    return out


def write_pieces(path, pieces):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        for name, off, length in pieces:
            f.write(f"{name}\t{off}\t{length}\n")
    os.replace(tmp, path)


def order(pieces):
    return sorted(pieces, key=lambda piece: group(piece[0]))  # stable: walk order within a group


def missing_store_tools(pieces):
    names = {os.path.basename(p) for p, _, _ in pieces}
    missing = [t for t in STORE_TOOLS if t not in names]
    if not any("/botocore/" in p for p, _, _ in pieces):
        missing.append("botocore")
    return missing


def assemble(pieces, launch_files):
    out = list(pieces)
    for name in launch_files:
        try:
            size = os.stat(name).st_size
        except OSError:
            continue
        if size > 0:
            out.append((name, 0, size))
    return out


def main(argv):
    if len(argv) == 3 and argv[1] == "order":
        pieces = read_pieces(argv[2])
        if not pieces:
            sys.exit(f"boot-list.py: {argv[2]} lists nothing: the boot read nothing from the root volume?")
        write_pieces(argv[2], order(pieces))
        print(f"boot-list.py: {len(pieces)} pieces, {sum(p[2] for p in pieces) >> 20} MiB, in boot order")
        return
    if len(argv) == 5 and argv[1] == "assemble":
        pieces = read_pieces(argv[2])
        missing = missing_store_tools(pieces)
        if missing and os.environ.get("BOOT_LIST_WITHOUT_STORE") != "1":
            sys.exit(f"boot-list.py: {argv[2]} has none of {', '.join(missing)}: the boot it was recorded from did not "
                     "restore the store (BOOT_LIST_WITHOUT_STORE=1 for an image built from one with no store)")
        with open(argv[3]) as f:
            launch = [line.rstrip("\n") for line in f if line.strip()]
        if not launch:
            sys.exit(f"boot-list.py: {argv[3]} names no file (warm-root.sh)")
        out = assemble(pieces, launch)
        write_pieces(argv[4], out)
        print(f"boot-list.py: {argv[4]}: {len(out)} pieces, {sum(p[2] for p in out) >> 20} MiB")
        return
    sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv)
