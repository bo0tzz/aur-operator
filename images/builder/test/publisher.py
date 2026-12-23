"""A stand-in for the publisher's upload API, for the builder image's tests.

Serves the directory given by --git over plain HTTP (git's dumb protocol) at
/git/, and records uploads for one build under --out:

    PUT  /api/v1/builds/test/files/{name}  -> out/files/{name}
    PUT  /api/v1/builds/test/log           -> out/log (500 with --fail-log)
    POST /api/v1/builds/test/finish        -> out/finish.json

Every upload must carry "Authorization: Bearer {--token}".
"""

import argparse
import functools
import http.server
import json
import os
import urllib.parse

PREFIX = "/api/v1/builds/test"


class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *args, out, token, fail_log, **kwargs):
        self.out = out
        self.token = token
        self.fail_log = fail_log
        super().__init__(*args, **kwargs)

    def do_GET(self):
        if not self.path.startswith("/git/"):
            return self.send_error(404)
        self.path = self.path[len("/git") :]
        super().do_GET()

    def _upload(self):
        if self.headers.get("Authorization") != f"Bearer {self.token}":
            self.send_error(401)
            return None
        if not self.path.startswith(PREFIX + "/"):
            self.send_error(404)
            return None
        length = int(self.headers.get("Content-Length", 0))
        return self.rfile.read(length)

    def _ok(self):
        self.send_response(204)
        self.end_headers()

    def do_PUT(self):
        body = self._upload()
        if body is None:
            return
        rest = urllib.parse.unquote(self.path[len(PREFIX) + 1 :])
        if rest == "log" and self.fail_log:
            return self.send_error(500)
        if rest == "log":
            dest = os.path.join(self.out, "log")
        elif rest.startswith("files/") and "/" not in rest[len("files/") :]:
            os.makedirs(os.path.join(self.out, "files"), exist_ok=True)
            dest = os.path.join(self.out, "files", rest[len("files/") :])
        else:
            return self.send_error(404)
        with open(dest, "wb") as f:
            f.write(body)
        self._ok()

    def do_POST(self):
        body = self._upload()
        if body is None:
            return
        if self.path != PREFIX + "/finish":
            return self.send_error(404)
        json.loads(body)
        with open(os.path.join(self.out, "finish.json"), "wb") as f:
            f.write(body)
        self._ok()


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--git", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--token", required=True)
    p.add_argument(
        "--fail-log", action="store_true", help="answer the log PUT with 500"
    )
    a = p.parse_args()
    handler = functools.partial(
        Handler, directory=a.git, out=a.out, token=a.token, fail_log=a.fail_log
    )
    http.server.ThreadingHTTPServer(("127.0.0.1", a.port), handler).serve_forever()


if __name__ == "__main__":
    main()
