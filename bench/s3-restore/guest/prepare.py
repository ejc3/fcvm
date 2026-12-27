#!/usr/bin/env python3
"""Take the first BYTES of article text of the English Wikipedia into shard files for wiki.py.

prepare.py PARQUET_DIR OUT BYTES SHARDS

The input is the 20231101.en part of the Hugging Face dataset wikimedia/wikipedia (CC BY-SA 4.0).
A shard is a sequence of records: the lengths of a title and a text as 32-bit little-endian
numbers, then both in UTF-8. facts.json has what a restored VM has to answer: how many articles
and bytes, the SHA-256 of each shard's texts in order, and how many articles have some words.
"""

import glob
import hashlib
import json
import struct
import sys
import zlib

import pyarrow.parquet as parquet

WORDS = ["firecracker", "snapshot", "wikipedia"]


def main():
    source, out, limit, shards = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
    files = [open(f"{out}/shard-{i}", "wb") for i in range(shards)]
    sums = [hashlib.sha256() for _ in files]
    facts = {"articles": 0, "bytes": 0, "words": dict.fromkeys(WORDS, 0)}
    for name in sorted(glob.glob(f"{source}/*.parquet")):
        for batch in parquet.ParquetFile(name).iter_batches(4096, columns=["title", "text"]):
            for title, text in zip(batch["title"].to_pylist(), batch["text"].to_pylist()):
                title, text = title.encode(), text.encode()
                if facts["bytes"] + len(text) > limit:
                    facts["sha256"] = [s.hexdigest() for s in sums]
                    json.dump(facts, open(f"{out}/facts.json", "w"), indent=1)
                    print(json.dumps(facts))
                    return
                shard = zlib.crc32(title) % shards
                files[shard].write(struct.pack("<II", len(title), len(text)) + title + text)
                sums[shard].update(text)
                facts["articles"] += 1
                facts["bytes"] += len(text)
                low = text.lower()
                for word in WORDS:
                    facts["words"][word] += word.encode() in low
    sys.exit(f"only {facts['bytes']} bytes of text in {source}")


main()
