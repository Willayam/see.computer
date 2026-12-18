#!/usr/bin/env python3
"""Archive and evaluate see.computer dictation."""

import argparse
from contextlib import contextmanager, suppress
from datetime import datetime, timezone
import fcntl
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import wave


DEFAULT_LEDGER = Path.home() / "Library/Application Support/see.computer/ledger"
DEFAULT_CORPUS = Path.home() / "Development/see.computer-corpus"
DEFAULT_LABEL = "computer.see.corpus-ingest"
CLIP_ID = re.compile(r"[0-9]{8}-[0-9]{6}-[0-9]{3}")


def now():
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds")


def json_line(value):
    return json.dumps(value, ensure_ascii=False) + "\n"


@contextmanager
def atomic_file(path):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as output:
        temporary = Path(output.name)
        try:
            yield output
            output.flush()
            os.fsync(output.fileno())
            output.close()
            temporary.replace(path)
        finally:
            temporary.unlink(missing_ok=True)


def write_if_changed(path, data):
    if path.exists() and path.read_bytes() == data:
        return
    with atomic_file(path) as output:
        output.write(data)


def read_jsonl(path, *, allow_partial_tail=False):
    with suppress(FileNotFoundError):
        with path.open("rb") as source:
            for number, line in enumerate(source, 1):
                if not line.strip():
                    continue
                try:
                    yield json.loads(line)
                except (ValueError, UnicodeError):
                    if allow_partial_tail and not line.endswith(b"\n"):
                        # An append-only log can still be writing its last record.
                        return
                    raise ValueError(f"{path.name}, line {number}: invalid JSON") from None


def corpus_path(option):
    root = Path(option or os.environ.get("SEE_COMPUTER_CORPUS_DIR") or DEFAULT_CORPUS)
    root = root.expanduser().resolve()
    for parent in (root, *root.parents):
        if (parent / ".git").exists() or (
            (parent / "HEAD").is_file() and (parent / "objects").is_dir()
            and (parent / "refs").is_dir()
        ):
            raise ValueError("the corpus must live outside Git repositories")
    if any((root / name).is_symlink() for name in (
        "audio", "hyp", "runs", ".bin", "clips.jsonl", ".corrections.jsonl", "ingest.log",
    )):
        raise ValueError("corpus output paths must not be symbolic links")
    return root


def ledger_path(option, root):
    ledger = option.expanduser().resolve()
    if ledger == root or ledger in root.parents or root in ledger.parents:
        raise ValueError("the corpus and ledger must be separate directories")
    return ledger


def digest(path):
    checksum = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            checksum.update(block)
    return checksum.hexdigest()


def duration(path):
    with wave.open(str(path), "rb") as wav:
        if (wav.getframerate(), wav.getnchannels(), wav.getsampwidth()) != (16000, 1, 2):
            raise ValueError("expected 16 kHz mono 16-bit WAV")
        frames = wav.getnframes()
        if frames == 0 or len(wav.readframes(frames)) != 2 * frames:
            raise ValueError("incomplete WAV")
        return frames / wav.getframerate()


def archive_audio(source, target):
    with atomic_file(target) as copy:
        with source.open("rb") as audio:
            shutil.copyfileobj(audio, copy)
        copy.flush()
        temporary = Path(copy.name)
        seconds = duration(temporary)
        checksum = digest(temporary)
        if checksum != digest(source):
            raise ValueError("WAV changed during copy")
    return seconds, checksum


def metadata(root, ledger, ids):
    dictated, landed, corrected = {}, {}, {}
    correction_file = root / ".corrections.jsonl"
    sources = [
        correction_file,
        *sorted((root / "ledger-snapshots").glob("events-*.jsonl")),
        ledger / "events.jsonl",
    ]
    for path in sources:
        for event in read_jsonl(path, allow_partial_tail=path != correction_file):
            clip_id = event.get("id")
            if clip_id not in ids:
                continue
            kind = event["event"]
            if kind == "dictated":
                dictated[clip_id] = event
            elif kind == "landed":
                landed[clip_id] = event
            elif kind == "corrected":
                previous = corrected.get(clip_id)
                if previous is None or (
                    datetime.fromisoformat(event["at"].replace("Z", "+00:00"))
                    >= datetime.fromisoformat(previous["at"].replace("Z", "+00:00"))
                ):
                    corrected[clip_id] = event
    if corrected:
        data = "".join(json_line(corrected[clip_id]) for clip_id in sorted(corrected))
        write_if_changed(correction_file, data.encode())
    return dictated, landed, corrected


@contextmanager
def directory_lock(path):
    directory = os.open(path, os.O_RDONLY)
    try:
        fcntl.flock(directory, fcntl.LOCK_EX)
        yield
    finally:
        os.close(directory)


def ingest(root, ledger):
    if not ledger.is_dir():
        raise ValueError(f"ledger directory is missing: {ledger}")
    root.mkdir(parents=True, exist_ok=True)
    # Keep manual runs and LaunchAgent runs from replacing each other's manifest.
    with directory_lock(root):
        return ingest_locked(root, ledger)


def ingest_locked(root, ledger):
    manifest = root / "clips.jsonl"
    rows = {row["id"]: row for row in read_jsonl(manifest)}
    before = len(rows)
    audio = root / "audio"
    audio.mkdir(exist_ok=True)
    new_audio = {}
    deferred = []
    for source in sorted((ledger / "audio").glob("*.wav")):
        if not CLIP_ID.fullmatch(source.stem):
            continue
        target = audio / source.name
        if not target.exists():
            try:
                new_audio[source.stem] = archive_audio(source, target)
            except (FileNotFoundError, wave.Error, EOFError, ValueError):
                # Pruning or an in-progress WAV write can race this scan.
                deferred.append(source.stem)
    files = {path.stem: path for path in audio.glob("*.wav") if CLIP_ID.fullmatch(path.stem)}
    dictated, landed, corrected = metadata(root, ledger, rows.keys() | files.keys())
    for clip_id in files.keys() - rows.keys():
        fallback_at = datetime.strptime(clip_id, "%Y%m%d-%H%M%S-%f").astimezone().isoformat(
            timespec="milliseconds"
        )
        seconds, checksum = new_audio.get(clip_id) or (duration(files[clip_id]), digest(files[clip_id]))
        rows[clip_id] = {
            "id": clip_id, "at": fallback_at, "seconds": seconds, "sha256": checksum,
            "origin": "mac-ledger", "app_text": "", "corrected": None, "app": None, "bundle": None,
        }
    for clip_id, row in rows.items():
        if clip_id in dictated:
            event = dictated[clip_id]
            row.update(at=event["at"], app_text=event["text"])
        if clip_id in landed:
            event = landed[clip_id]
            row.update(app=event["app"], bundle=event["bundle"])
        if clip_id in corrected:
            row["corrected"] = corrected[clip_id]["text"]
    data = "".join(json_line(rows[clip_id]) for clip_id in sorted(rows))
    write_if_changed(manifest, data.encode())
    hours = sum(row["seconds"] for row in rows.values()) / 3600
    summary = f"Clips added: {len(rows) - before}. Total clips: {len(rows)}. Total hours: {hours:.3f}."
    if deferred:
        summary += f" Deferred WAVs: {len(deferred)}."
    return summary


def launchctl(*args, check=True):
    return subprocess.run(
        ("launchctl", *args), check=check, text=True, capture_output=True,
    )


def schedule(args, root):
    label = args.label
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9.-]*", label):
        raise ValueError("invalid LaunchAgent label")
    domain = f"gui/{os.getuid()}"
    service = f"{domain}/{label}"
    plist = Path.home() / "Library/LaunchAgents" / f"{label}.plist"
    log = root / "ingest.log"
    loaded = launchctl("print", service, check=False).returncode == 0
    if args.action == "status":
        last = None
        with suppress(FileNotFoundError):
            for line in log.read_text().splitlines():
                if line.startswith(f"{label} "):
                    last = line.split()[1]
        print(f"{label} is {'loaded' if loaded else 'unloaded'}. Last run: {last or 'none recorded'}.")
        return
    if args.action == "uninstall":
        if loaded:
            launchctl("bootout", service)
        plist.unlink(missing_ok=True)
        print(f"Uninstalled {label}.")
        return

    ledger = ledger_path(args.ledger, root)
    if not ledger.is_dir():
        raise ValueError(f"ledger directory is missing: {ledger}")
    installed = root / ".bin" / "corpus.py"
    write_if_changed(installed, Path(__file__).read_bytes())
    config = {
        "Label": label,
        "ProgramArguments": [
            sys.executable, str(installed), "ingest", "--ledger", str(ledger),
            "--corpus", str(root), "--scheduled-label", label,
        ],
        "RunAtLoad": True, "StartInterval": 3600, "Umask": 0o077,
        "StandardOutPath": str(log), "StandardErrorPath": str(log),
    }
    if loaded:
        launchctl("bootout", service)
    write_if_changed(plist, plistlib.dumps(config))
    launchctl("bootstrap", domain, str(plist))
    print(f"Installed {label}.")


def add_corpus_option(parser):
    parser.add_argument("--corpus", type=Path, help="override the corpus directory")


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    ingest_parser = commands.add_parser("ingest", help="copy ledger audio and update the clip index")
    add_corpus_option(ingest_parser)
    ingest_parser.add_argument("--ledger", type=Path, default=DEFAULT_LEDGER)
    ingest_parser.add_argument("--scheduled-label", help=argparse.SUPPRESS)
    schedule_parser = commands.add_parser("schedule", help="manage the hourly macOS LaunchAgent")
    actions = schedule_parser.add_subparsers(dest="action", required=True)
    for action in ("install", "uninstall", "status"):
        options = actions.add_parser(action)
        add_corpus_option(options)
        options.add_argument("--label", default=DEFAULT_LABEL)
        if action == "install":
            options.add_argument("--ledger", type=Path, default=DEFAULT_LEDGER)
    run_parser = commands.add_parser("run", help="transcribe archived clips")
    add_corpus_option(run_parser)
    run_parser.add_argument("--models", help="comma-separated model keys")
    run_parser.add_argument("--ids", nargs="+", help="clip IDs separated by spaces or commas")
    run_parser.add_argument("--limit", type=int, help="maximum selected clips per model")
    run_parser.add_argument("--retry-errors", action="store_true")
    run_parser.add_argument("--env-file", type=Path)
    models_parser = commands.add_parser("models", help="list model readiness")
    add_corpus_option(models_parser)
    models_parser.add_argument("--env-file", type=Path)
    score_parser = commands.add_parser("score", help="report model agreement and verified accuracy")
    add_corpus_option(score_parser)
    args = parser.parse_args()
    try:
        root = corpus_path(args.corpus)
        if args.command == "ingest":
            prefix = f"{args.scheduled_label} {now()} " if args.scheduled_label else ""
            try:
                print(prefix + ingest(root, ledger_path(args.ledger, root)))
            except (OSError, ValueError, wave.Error, EOFError):
                if prefix:
                    print(prefix + "ingest failed", file=sys.stderr)
                raise
        elif args.command == "schedule":
            schedule(args, root)
        elif args.command in ("run", "models"):
            from runner import list_models, load_keys, run

            load_keys(root, args.env_file)
            if args.command == "models":
                list_models()
            else:
                run(args, root)
        elif args.command == "score":
            from score import score

            score(root)
    except KeyboardInterrupt:
        parser.exit(130, "Interrupted. Completed hypotheses were saved.\n")
    except subprocess.CalledProcessError as error:
        parser.exit(1, f"launchctl: {error.stderr.strip()}\n")
    except (OSError, ValueError, wave.Error, EOFError) as error:
        parser.exit(1, f"corpus: {error}\n")


if __name__ == "__main__":
    main()
