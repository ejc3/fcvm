#!/usr/bin/env python3
"""An encyclopedia held in memory: SQLite databases that have no file, one per process.

wiki.py SOURCE_URL SHARDS PORT

Each process loads one shard (prepare.py) over HTTP into an in-memory SQLite database. The
front answers:

  /wiki/TITLE    the article as a page
  /count?word=W  how many articles have the word, by a scan of all the text
  /sha256        the SHA-256 of the texts of each shard, by reading every byte
  /ready         200 once every shard is loaded
"""

import hashlib
import html
import http.server
import json
import multiprocessing
import sqlite3
import struct
import sys
import threading
import urllib.parse
import urllib.request
import zlib


def records(stream):
    while head := stream.read(8):
        title, text = struct.unpack("<II", head)
        yield stream.read(title).decode(), stream.read(text).decode()


def shard(url, pipe):
    db = sqlite3.connect(":memory:")
    db.execute("PRAGMA page_size = 4096")
    db.execute("CREATE TABLE article (id INTEGER PRIMARY KEY, title TEXT, text TEXT)")
    with urllib.request.urlopen(url) as stream:
        db.executemany("INSERT INTO article (title, text) VALUES (?, ?)", records(stream))
    db.execute("CREATE INDEX by_title ON article (title)")
    db.commit()
    pipe.send(db.execute("SELECT count(*) FROM article").fetchone()[0])
    while True:
        what, value = pipe.recv()
        if what == "article":
            row = db.execute("SELECT text FROM article WHERE title = ?", (value,)).fetchone()
            pipe.send(row and row[0])
        elif what == "count":
            # LIKE ignores the case of ASCII letters.
            sql = "SELECT count(*) FROM article WHERE text LIKE ?"
            pipe.send(db.execute(sql, (f"%{value}%",)).fetchone()[0])
        else:
            digest = hashlib.sha256()
            for (text,) in db.execute("SELECT text FROM article ORDER BY id"):
                digest.update(text.encode())
            pipe.send(digest.hexdigest())


class Shard:
    def __init__(self, url):
        self.pipe, other = multiprocessing.Pipe()
        self.lock = threading.Lock()
        multiprocessing.Process(target=shard, args=(url, other), daemon=True).start()

    def ask(self, *question):
        with self.lock:
            self.pipe.send(question)
            return self.pipe.recv()


def ask_all(shards, *question):
    answers = [None] * len(shards)

    def one(at):
        answers[at] = shards[at].ask(*question)

    threads = [threading.Thread(target=one, args=(at,)) for at in range(len(shards))]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    return answers


PAGE = """<!doctype html><meta charset=utf-8><title>{title}</title>
<style>body{{font:17px/1.5 'DejaVu Serif',serif;max-width:46em;margin:2em auto;padding:0 1em}}
h1{{border-bottom:1px solid #aaa}}</style><h1>{title}</h1>{body}
<footer><small>Text: Wikipedia, CC BY-SA 4.0</small></footer>"""


def main():
    source, count, port = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    shards = [Shard(f"{source}/shard-{at}") for at in range(count)]
    articles = sum(s.pipe.recv() for s in shards)

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self):
            url = urllib.parse.urlsplit(self.path)
            kind = "application/json"
            if url.path.startswith("/wiki/"):
                title = urllib.parse.unquote(url.path[6:]).replace("_", " ")
                text = shards[zlib.crc32(title.encode()) % count].ask("article", title)
                if text is None:
                    return self.send_error(404)
                paragraphs = "".join(f"<p>{html.escape(p)}</p>" for p in text.split("\n\n"))
                answer = PAGE.format(title=html.escape(title), body=paragraphs)
                kind = "text/html; charset=utf-8"
            elif url.path == "/count":
                word = urllib.parse.parse_qs(url.query)["word"][0]
                answer = json.dumps({"word": word, "articles": sum(ask_all(shards, "count", word))})
            elif url.path == "/sha256":
                answer = json.dumps({"sha256": ask_all(shards, "sha256", None)})
            elif url.path == "/ready":
                answer = json.dumps({"articles": articles})
            else:
                return self.send_error(404)
            answer = answer.encode()
            self.send_response(200)
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(answer)))
            self.end_headers()
            self.wfile.write(answer)

        def log_message(self, *_):
            pass

    class Server(http.server.ThreadingHTTPServer):
        request_queue_size = 128

    Server(("0.0.0.0", port), Handler).serve_forever()


if __name__ == "__main__":
    main()
