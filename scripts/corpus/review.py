#!/usr/bin/env python3
"""Review dictation clips in the browser and write reference transcripts to gold.jsonl."""
import argparse
from datetime import datetime, timezone
import gzip
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import ipaddress
import json
import os
from pathlib import Path
import re
import socket
import sys
import threading
import unicodedata
from urllib.parse import unquote, urlsplit

PAGE = Path(__file__).resolve().with_name("review.html")
CLIP_ID = re.compile(r"[A-Za-z0-9_-][A-Za-z0-9._-]*")
STATUSES = ("verified", "unusable")
LANGUAGES = ("sv", "en", "mixed", None)
MAX_BODY = 1 << 20
CSP = ("default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; "
       "media-src 'self' blob:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'")


class Punctuation(dict):
    """A str.translate table that deletes every Unicode P* character."""

    def __missing__(self, code):
        self[code] = None if unicodedata.category(chr(code)).startswith("P") else code
        return self[code]


PUNCTUATION = Punctuation()


def normalize(text):
    return " ".join(unicodedata.normalize("NFC", text).lower().translate(PUNCTUATION).split())


def epoch(text):
    try:
        return datetime.fromisoformat(re.sub(r"[Zz]$", "+00:00", text)).astimezone(timezone.utc).timestamp()
    except (TypeError, ValueError):
        return 0.0


def signature(stat):
    return stat.st_mtime_ns, stat.st_size, stat.st_ino


def read_lines(path):
    """Yield the JSON objects in a .jsonl file. A half-written line is skipped until it is complete."""
    try:
        data = path.read_bytes()
    except OSError:
        return
    for line in data.splitlines():
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if isinstance(row, dict) and isinstance(row.get("id"), str) and CLIP_ID.fullmatch(row["id"]):
            yield row


def read_hypothesis(path):
    """Return the text, or None when the file is missing, half written or holds an error."""
    try:
        row = json.loads(Path(path).read_bytes())
    except (OSError, ValueError):
        return None
    if not isinstance(row, dict) or row.get("error") is not None or not isinstance(row.get("text"), str):
        return None
    return row["text"]


def own_candidates(clip):
    """The candidates that clips.jsonl holds itself, as (source, text)."""
    if isinstance(clip.get("app_text"), str):
        yield "app", clip["app_text"]
    if isinstance(clip.get("corrected"), str) and clip["corrected"].strip():
        yield "corrected", clip["corrected"]


class Corpus:
    def __init__(self, root, read_only=False):
        self.root = root
        self.read_only = read_only
        self.lock = threading.Lock()
        self.save_lock = threading.Lock()
        self.clips, self.clips_sig = {}, None
        self.gold, self.gold_sig = {}, None
        self.hyps = {}   # model -> {clip id: (signature, hash of the normalized text or None)}

    def changed(self, name, known):
        try:
            found = signature(os.stat(self.root / name))
        except OSError:
            found = None
        return found, found != known

    def refresh(self):
        """Bring the index up to date. Stats every file, reads only the ones that changed."""
        self.refresh_clips()
        self.refresh_gold()
        self.refresh_hypotheses()

    def refresh_clips(self):
        sig, changed = self.changed("clips.jsonl", self.clips_sig)
        if changed:
            clips = {}
            for row in read_lines(self.root / "clips.jsonl"):
                row["hashes"] = {hash(normalize(text)) for _, text in own_candidates(row)}
                row["epoch"] = epoch(row.get("at"))
                clips[row["id"]] = row
            self.clips, self.clips_sig = clips, sig

    def refresh_gold(self):
        sig, changed = self.changed("gold.jsonl", self.gold_sig)
        if changed:
            gold = {}
            for order, row in enumerate(read_lines(self.root / "gold.jsonl")):
                if row.get("status") in STATUSES and isinstance(row.get("text"), str):
                    gold[row["id"]] = dict(row, order=order)
            self.gold, self.gold_sig = gold, sig

    def refresh_hypotheses(self):
        hyps = {}
        for model in self.models():
            old, new = self.hyps.get(model, {}), {}
            try:
                with os.scandir(self.root / "hyp" / model) as entries:
                    for entry in entries:
                        if not entry.name.endswith(".json") or entry.name.startswith("."):
                            continue
                        try:
                            sig = signature(entry.stat())
                        except OSError:
                            continue
                        known = old.get(entry.name[:-5])
                        if known is None or known[0] != sig:
                            text = read_hypothesis(entry.path)
                            known = sig, None if text is None else hash(normalize(text))
                        new[entry.name[:-5]] = known
            except OSError:
                continue
            hyps[model] = new
        self.hyps = hyps

    def models(self):
        try:
            with os.scandir(self.root / "hyp") as entries:
                return sorted(e.name for e in entries if not e.name.startswith(".") and e.is_dir())
        except OSError:
            return []

    def queue(self):
        with self.lock:
            self.refresh()
            differ, agree, reviewed = [], [], []
            models = list(self.hyps.values())
            for clip_id, clip in self.clips.items():
                text = clip.get("app_text") or clip.get("corrected") or ""
                hashes = set(clip["hashes"])
                for model in models:
                    known = model.get(clip_id)
                    if known is not None and known[1] is not None:
                        hashes.add(known[1])
                gold = self.gold.get(clip_id)
                row = [clip_id, len(hashes), clip.get("at"), clip.get("seconds"),
                       ((gold["text"] if gold else "") or text if isinstance(text, str) else "")[:90],
                       gold["status"] if gold else None]
                if gold:
                    reviewed.append((gold["order"], row))
                elif len(hashes) > 1:
                    differ.append((len(hashes), clip["epoch"], clip_id, row))
                else:
                    agree.append((clip["epoch"], clip_id, row))
            return {"readOnly": self.read_only,
                    "differ": [item[-1] for item in sorted(differ, key=lambda i: i[:-1], reverse=True)],
                    "agree": [item[-1] for item in sorted(agree, key=lambda i: i[:-1], reverse=True)],
                    "reviewed": [item[-1] for item in sorted(reviewed, key=lambda i: i[0], reverse=True)]}

    def clip(self, clip_id):
        with self.lock:
            self.refresh_clips()
            self.refresh_gold()
            clip, gold = self.clips.get(clip_id), self.gold.get(clip_id)
        if clip is None:
            return None
        candidates = list(own_candidates(clip))
        for model in self.models():
            text = read_hypothesis(self.root / "hyp" / model / (clip_id + ".json"))
            if text is not None:
                candidates.append((model, text))
        groups = {}
        for source, text in candidates:
            groups.setdefault(normalize(text), []).append((source, text))
        return {"id": clip_id, "at": clip.get("at"), "seconds": clip.get("seconds"), "app": clip.get("app"),
                "version": str(clip.get("sha256") or "")[:12],
                "groups": sorted((self.group(norm, members) for norm, members in groups.items()),
                                 key=lambda g: (-len(g["sources"]), g["sources"])),
                "gold": gold and {key: gold.get(key) for key in ("status", "text", "language", "basis", "at")}}

    @staticmethod
    def group(norm, members):
        """Pick the spelling the group puts in the editor: the owner's own, else the most common one."""
        texts = [text for _, text in members]
        basis, text = max(members, key=lambda m: (m[0] == "corrected", texts.count(m[1])))
        return {"norm": norm, "sources": [source for source, _ in members], "text": text.strip(), "basis": basis}

    def save(self, body):
        """Append one line to gold.jsonl and return it. Raises ValueError on a bad request."""
        clip_id, status = body.get("id"), body.get("status")
        with self.lock:
            self.refresh_clips()
            if not isinstance(clip_id, str) or clip_id not in self.clips:
                raise ValueError("No clip with that id.")
        if status not in STATUSES:
            raise ValueError("The status must be verified or unusable.")
        text, language, basis = body.get("text"), body.get("language"), body.get("basis")
        if not isinstance(text, str) or (basis is not None and not isinstance(basis, str)):
            raise ValueError("The text or the basis has the wrong type.")
        if language not in LANGUAGES:
            raise ValueError("The language must be sv, en, mixed or null.")
        text = unicodedata.normalize("NFC", text).strip()
        if status == "unusable":
            # The clip may be too private to keep, so its words are not kept either.
            text, language, basis = "", None, None
        elif not text:
            raise ValueError("The text is empty.")
        record = {"id": clip_id, "status": status, "text": text, "language": language, "basis": basis,
                  "at": datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")}
        line = (json.dumps(record, ensure_ascii=False) + "\n").encode()
        with self.save_lock:
            fd = os.open(self.root / "gold.jsonl", os.O_RDWR | os.O_APPEND | os.O_CREAT, 0o600)
            try:
                size = os.fstat(fd).st_size
                if size and os.pread(fd, 1, size - 1) != b"\n":
                    line = b"\n" + line   # An earlier write was cut off. Do not join its line.
                if os.write(fd, line) != len(line):
                    raise OSError("gold.jsonl took only part of the line")
                os.fsync(fd)
            finally:
                os.close(fd)
        return record


def byte_range(header, size):
    """Return (start, end) for one Range header, None to send the whole file. Raises ValueError for a 416."""
    match = re.fullmatch(r"bytes=(\d*)-(\d*)", header.strip())
    if not match or not any(match.groups()):
        return None
    first, last = match.groups()
    start = int(first) if first else max(0, size - int(last))
    end = min(int(last), size - 1) if first and last else size - 1
    if first and last and int(last) < start:
        return None
    if start >= size or (not first and int(last) == 0):
        raise ValueError
    return start, end


def host_allowed(header):
    """Stop a hostile web page from reading the corpus through DNS rebinding: refuse public host names."""
    try:
        name = urlsplit("//" + (header or "")).hostname or ""
    except ValueError:
        return False
    try:
        ipaddress.ip_address(name)
        return True
    except ValueError:
        return bool(name) and ("." not in name or name.endswith((".ts.net", ".local")))


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    corpus = None

    def log_message(self, *args):
        pass

    def send_head(self, status, kind, length, headers=()):
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(length))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Referrer-Policy", "no-referrer")
        for name, value in headers:
            self.send_header(name, value)
        self.end_headers()

    def send_body(self, status, kind, data, headers=()):
        headers = list(headers)
        if len(data) > 2000 and "gzip" in self.headers.get("Accept-Encoding", ""):
            data = gzip.compress(data, 1)
            headers.append(("Content-Encoding", "gzip"))
        self.send_head(status, kind, len(data), headers)
        if self.command != "HEAD":
            self.wfile.write(data)

    def send_json(self, value, status=200):
        self.send_body(status, "application/json; charset=utf-8",
                       json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode())

    def fail(self, status, message):
        self.send_json({"error": message}, status)

    def do_GET(self):
        if not host_allowed(self.headers.get("Host")):
            return self.fail(403, "Open the page by address or by a local host name.")
        path = unquote(urlsplit(self.path).path)
        if path == "/":
            return self.send_body(200, "text/html; charset=utf-8", PAGE.read_bytes(),
                                  [("Content-Security-Policy", CSP)])
        if path == "/api/queue":
            return self.send_json(self.corpus.queue())
        prefix, _, name = path.rpartition("/")
        if prefix == "/api/clip" and CLIP_ID.fullmatch(name):
            clip = self.corpus.clip(name)
            return self.send_json(clip) if clip else self.fail(404, "No clip with that id.")
        if prefix == "/audio" and name.endswith(".wav") and CLIP_ID.fullmatch(name):
            return self.send_audio(self.corpus.root / "audio" / name)
        return self.fail(404, "Not found.")

    do_HEAD = do_GET

    def send_audio(self, path):
        try:
            file = open(path, "rb")
        except OSError:
            return self.fail(404, "The audio file is missing.")
        with file:
            size = os.fstat(file.fileno()).st_size
            headers = [("Accept-Ranges", "bytes")]
            try:
                part = byte_range(self.headers.get("Range", ""), size)
            except ValueError:
                return self.send_head(416, "audio/wav", 0, headers + [("Content-Range", "bytes */%d" % size)])
            start, end = part or (0, size - 1)
            if part:
                headers.append(("Content-Range", "bytes %d-%d/%d" % (start, end, size)))
            left = end - start + 1
            self.send_head(206 if part else 200, "audio/wav", left, headers)
            if self.command == "HEAD":
                return
            file.seek(start)
            while left > 0:
                data = file.read(min(left, 1 << 16))
                if not data:
                    self.close_connection = True
                    return
                self.wfile.write(data)
                left -= len(data)

    def do_POST(self):
        try:
            length = int(self.headers.get("Content-Length", ""))
        except ValueError:
            length = -1
        if not 0 <= length <= MAX_BODY:
            self.close_connection = True
            return self.fail(413, "The request body is missing or too large.")
        data = self.rfile.read(length)
        if not host_allowed(self.headers.get("Host")):
            return self.fail(403, "Open the page by address or by a local host name.")
        if self.path != "/api/save":
            return self.fail(404, "Not found.")
        # Another web page cannot send this content type without a CORS preflight, which is never answered.
        if self.headers.get("Content-Type", "").split(";")[0].strip() != "application/json":
            return self.fail(415, "Send JSON.")
        if self.corpus.read_only:
            return self.fail(403, "The server runs with --read-only, so nothing is saved.")
        try:
            body = json.loads(data)
            if not isinstance(body, dict):
                raise ValueError("Send a JSON object.")
            return self.send_json(self.corpus.save(body))
        except ValueError as error:
            return self.fail(400, str(error))
        except OSError as error:
            return self.fail(500, "gold.jsonl could not be written: %s" % error)


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def server_bind(self):
        # HTTPServer.server_bind looks up the host's full name, which can stall without a network.
        self.socket.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.socket.bind(self.server_address)
        self.server_address = self.socket.getsockname()
        self.server_name, self.server_port = self.server_address[:2]

    def handle_error(self, request, client_address):
        # A browser drops audio requests when it seeks. That is not an error.
        if not isinstance(sys.exc_info()[1], (ConnectionError, TimeoutError)):
            super().handle_error(request, client_address)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog="There is no authentication. Anyone who can reach the address can listen to every clip, read every "
               "transcript and save over your reviews. Keep the default host, or pass the address of a private "
               "network such as your tailnet. Never pass a public address or 0.0.0.0 on a shared network.")
    default = os.environ.get("SEE_COMPUTER_CORPUS_DIR") or "~/Development/see.computer-corpus"
    parser.add_argument("--corpus", default=default, metavar="DIR",
                        help="corpus folder, default $SEE_COMPUTER_CORPUS_DIR or ~/Development/see.computer-corpus")
    parser.add_argument("--host", default="127.0.0.1", help="address to listen on, default 127.0.0.1")
    parser.add_argument("--port", type=int, default=8377, help="port to listen on, default 8377")
    parser.add_argument("--read-only", action="store_true", help="refuse saves")
    args = parser.parse_args()
    root = Path(args.corpus).expanduser()
    if not root.is_dir():
        parser.error("no corpus folder at %s" % root)
    Handler.corpus = Corpus(root, args.read_only)
    try:
        family, _, _, _, address = socket.getaddrinfo(args.host, args.port, type=socket.SOCK_STREAM)[0]
        Server.address_family = family
        server = Server(address, Handler)
    except OSError as error:
        parser.error("cannot listen on %s port %d: %s" % (args.host, args.port, error))
    # Read the corpus now, so that the first page load does not wait for it.
    threading.Thread(target=Handler.corpus.queue, daemon=True).start()
    host = "[%s]" % args.host if ":" in args.host else args.host
    print("Reviewing %s at http://%s:%d/%s" % (root, host, server.server_port,
                                               " (read only)" if args.read_only else ""), flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        print()


if __name__ == "__main__":
    main()
