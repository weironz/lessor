"""Claim and complete one-time PXE jobs using the persistent GRUB job files."""

import hmac
import json
import os
import re
import tempfile
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


def transition(path, action):
    with path.open(encoding="ascii") as current:
        state = current.readline().strip()
    if (state, action) == ("# completed", "complete"):
        return 204
    states = {("# pending", "claim"): "running", ("# running", "complete"): "completed"}
    target = states.get((state, action))
    if target is None:
        return 409
    # The same atomic replacement both commits state and removes the install menu.
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=".job-")
    try:
        with os.fdopen(fd, "w", encoding="ascii") as out:
            out.write(f"# {target}\nexit\n")
            os.chmod(tmp, 0o644)
            out.flush()
            os.fsync(out.fileno())
        os.replace(tmp, path)
        if os.name == "posix":
            directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
    finally:
        Path(tmp).unlink(missing_ok=True)
    return 204


class JobHandler(BaseHTTPRequestHandler):
    timeout = 5

    def do_POST(self):
        match = re.fullmatch(r"/pxe-state/([0-9a-f]{12})/(claim|complete)", self.path)
        if match is None or match[1] not in self.server.tokens:
            self.respond(404)
            return
        token = "Bearer " + self.server.tokens[match[1]]
        supplied = self.headers.get("Authorization", "").encode()
        if not hmac.compare_digest(token.encode(), supplied):
            self.respond(403)
            return
        try:
            status = transition(self.server.jobs / f"{match[1]}.cfg", match[2])
        except OSError as error:
            self.log_error("cannot update install job: %s", error)
            status = 503
        self.respond(status)

    def respond(self, status):
        self.send_response(status)
        self.send_header("Content-Length", "0")
        self.end_headers()


class JobServer(HTTPServer):
    request_queue_size = 128


def serve(address, tokens, jobs):
    # Serial requests prevent two claims for the same pending job.
    with JobServer(address, JobHandler) as server:
        server.tokens = json.loads(tokens.read_text(encoding="ascii"))
        server.jobs = jobs
        server.serve_forever()


if __name__ == "__main__":
    serve(("0.0.0.0", 8080), Path("/private/tokens.json"), Path("/jobs"))
