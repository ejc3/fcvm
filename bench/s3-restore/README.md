# VMs of a snapshot in S3

How long from `fcvm snapshot run --from` until a VM of a snapshot that is not on the host does its
work, and until all of it is there. The commands are described in `DESIGN.md`, "Snapshots in an
object store".

The VM has 6.0 GB of text in memory, the first 1,987,450 articles of the English Wikipedia dump of
November 2023, and Chromium beside it. That makes it easy to see whether the memory is right: an article, a rendered
page, and the SHA-256 of all of the text.

| File | |
|---|---|
| `guest/prepare.py` | makes the shards from the dump, and `facts.json` with their SHA-256 |
| `guest/` | the image: `wiki.py` serves the articles, a word count and the SHA-256 from memory |
| `store.py` | uploads what `fcvm snapshot pack` wrote with presigned URLs, so that the benchmark host needs no credentials |
| `measure.py` | one VM at a time: first article, first render, all of the text verified |
| `many.py` | fetches once with `fcvm snapshot hold --from`, then starts many VMs on that memory |
