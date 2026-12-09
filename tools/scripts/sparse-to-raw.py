#!/usr/bin/env python3
# Copyright 2026 The zCore Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license.
"""Convert an Android sparse image (the product-bundle `.sparse.blk`
format) to a raw disk image.

Fuchsia product bundles ship `fxfs.sparse.blk` in Android's sparse
format (magic 0xed26ff3a). QEMU needs a raw file, so the D2 harness
converts it first.

Format (28-byte header, then chunks):

    magic, major, minor, file_hdr_sz, chunk_hdr_sz, blk_sz,
    total_blks, total_chunks, checksum        (little-endian <IHHHHIIII>)

    CHUNK_TYPE_RAW       0xCAC1: chunk_sz blocks of literal data
    CHUNK_TYPE_FILL      0xCAC2: chunk_sz blocks of one 4-byte pattern
    CHUNK_TYPE_DONT_CARE 0xCAC3: chunk_sz blocks to leave zero
    CHUNK_TYPE_CRC32     0xCAC4: checksum chunk (no output)

A FILL chunk expands to chunk_sz * blk_sz bytes (the pattern repeated),
NOT chunk_sz bytes — getting that wrong corrupts the image from the
first FILL chunk onward (and the resulting fxfs journal replay fails).

Usage: sparse-to-raw.py <input.sparse> <output.raw>
"""

import struct
import sys

MAGIC = 0xED26FF3A
CHUNK_RAW = 0xCAC1
CHUNK_FILL = 0xCAC2
CHUNK_DONT_CARE = 0xCAC3
CHUNK_CRC32 = 0xCAC4


def convert(src: str, dst: str) -> None:
    with open(src, "rb") as f:
        hdr = f.read(28)
        if len(hdr) != 28:
            sys.exit(f"{src}: truncated sparse header")
        (magic, major, _minor, file_hdr_sz, chunk_hdr_sz,
         blk_sz, total_blks, total_chunks, _checksum) = struct.unpack("<IHHHHIIII", hdr)
        if magic != MAGIC:
            sys.exit(f"{src}: not an Android sparse image (magic {magic:#x})")
        if major != 1:
            sys.exit(f"{src}: unsupported sparse major version {major}")
        # Any header extension beyond the 28 bytes we parsed.
        f.seek(file_hdr_sz)

        expected = total_blks * blk_sz
        written = 0
        with open(dst, "wb") as out:
            for i in range(total_chunks):
                ch = f.read(12)
                if len(ch) != 12:
                    sys.exit(f"{src}: truncated chunk header at chunk {i}")
                ctype, _reserved, chunk_sz, total_sz = struct.unpack("<HHII", ch)
                data_sz = total_sz - chunk_hdr_sz
                nbytes = chunk_sz * blk_sz
                if ctype == CHUNK_RAW:
                    if data_sz != nbytes:
                        sys.exit(
                            f"{src}: raw chunk {i} payload {data_sz} != "
                            f"chunk_sz*blk_sz {nbytes}"
                        )
                    data = f.read(data_sz)
                    if len(data) != data_sz:
                        sys.exit(f"{src}: truncated raw chunk {i}")
                    out.write(data)
                elif ctype == CHUNK_FILL:
                    if data_sz < 4:
                        sys.exit(f"{src}: fill chunk {i} has no pattern")
                    pattern = f.read(4)
                    f.seek(data_sz - 4, 1)
                    if nbytes % 4:
                        sys.exit(f"{src}: fill chunk {i} size {nbytes} not 4-byte aligned")
                    out.write(pattern * (nbytes // 4))
                elif ctype == CHUNK_DONT_CARE:
                    f.seek(data_sz, 1)
                    out.write(b"\0" * nbytes)
                elif ctype == CHUNK_CRC32:
                    f.seek(data_sz, 1)
                    continue
                else:
                    sys.exit(f"{src}: unknown chunk type {ctype:#x} at chunk {i}")
                written += nbytes

    if written != expected:
        sys.exit(f"{src}: wrote {written} bytes, header says {expected}")


def main() -> int:
    if len(sys.argv) != 3:
        sys.exit(f"usage: {sys.argv[0]} <input.sparse> <output.raw>")
    convert(sys.argv[1], sys.argv[2])
    return 0


if __name__ == "__main__":
    sys.exit(main())
