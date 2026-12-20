"""Read-only during measurement. Seed only from Maven Central during preparation."""

import hashlib
import http.server
import shutil
import threading
import urllib.error
import urllib.request
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import unquote, urlsplit

URL = "http://127.0.0.1:18479"
CENTRAL = "https://repo.maven.apache.org/maven2/"


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def manifest(root):
    return {
        str(p.relative_to(root)): digest(p)
        for p in sorted(root.rglob("*"))
        if p.is_file()
    }


@contextmanager
def mirror(root, seed=False):
    root.mkdir(parents=True, exist_ok=True)
    hits = []
    locks = [threading.Lock() for _ in range(64)]

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_HEAD(self):
            self.serve(False)

        def do_GET(self):
            self.serve(True)

        def serve(self, body):
            key = unquote(urlsplit(self.path).path).lstrip("/")
            path = root / key
            if (
                not key
                or ".." in Path(key).parts
                or not path.resolve().is_relative_to(root.resolve())
            ):
                return self.send_error(404)
            with locks[hash(key) % len(locks)]:
                if seed and not path.exists():
                    try:
                        with urllib.request.urlopen(
                            CENTRAL + key, timeout=45
                        ) as response:
                            data = response.read()
                    except urllib.error.HTTPError as exc:
                        return self.send_error(exc.code)
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_bytes(data)
                if not path.is_file():
                    return self.send_error(404)
            self.send_response(200)
            self.send_header("Content-Length", str(path.stat().st_size))
            self.send_header(
                "Last-Modified", self.date_time_string(path.stat().st_mtime)
            )
            self.end_headers()
            if body:
                hits.append(key)
                with path.open("rb") as source:
                    shutil.copyfileobj(source, self.wfile)

    class Server(http.server.ThreadingHTTPServer):
        request_queue_size = 128

    with Server(("127.0.0.1", 18479), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield hits
        finally:
            server.shutdown()
            thread.join()
