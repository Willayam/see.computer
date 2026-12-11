"""Resumable transcription over the corpus manifest."""

from concurrent.futures import ThreadPoolExecutor
from itertools import islice
import json
import os
import re
import subprocess
import time

from corpus import CLIP_ID, atomic_file, directory_lock, json_line, now, read_jsonl
from models import REGISTRY, CallError, release_local_models


def load_keys(root, explicit_path):
    path = explicit_path.expanduser() if explicit_path else root / "keys.env"
    if not explicit_path and not path.is_file():
        return
    names = {key for model in REGISTRY.values() for key in model.keys}
    for number, line in enumerate(path.read_text().splitlines(), 1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        match = re.fullmatch(r"(?:export\s+)?([A-Za-z_][A-Za-z_0-9]*)\s*=\s*(.*)", line)
        if not match:
            raise ValueError(f"{path.name}, line {number}: expected NAME=value")
        name, value = match.groups()
        if name in names:
            if value[:1] in ('"', "'"):
                if len(value) < 2 or value[-1] != value[0]:
                    raise ValueError(f"{path.name}, line {number}: unclosed quote")
                value = value[1:-1]
            os.environ.setdefault(name, value)


def list_models():
    for key, model in REGISTRY.items():
        state = model.unavailable() or "ready"
        print(f"{key} ({model.kind}, {model.params['id']}): {state}")


def select_clips(args, root):
    requested = {item for value in args.ids or () for item in value.split(",")}
    if any(not CLIP_ID.fullmatch(clip_id) for clip_id in requested):
        raise ValueError("--ids expects ledger clip IDs")
    manifest = root / "clips.jsonl"
    if not manifest.is_file():
        raise ValueError("clips.jsonl is missing. Run ingest first.")
    available = [row["id"] for row in read_jsonl(manifest)]
    unknown = requested.difference(available)
    if unknown:
        raise ValueError("clip IDs absent from clips.jsonl: " + ", ".join(sorted(unknown)))
    clips = [clip_id for clip_id in available if not requested or clip_id in requested]
    return clips[:args.limit]


def transcribe_clip(key, model, wav, target):
    started = time.monotonic()
    text, error, account = "", None, False
    try:
        text = model.transcribe(wav).strip()
    except CallError as failure:
        error, account = str(failure), failure.account
    except subprocess.TimeoutExpired:
        error = "Local transcription timed out"
    except Exception as failure:
        # Provider bodies and exception messages can contain audio, transcript text, or keys.
        error = type(failure).__name__
    hypothesis = {
        "model": key, "text": text, "seconds": round(time.monotonic() - started, 6),
        "params": model.params, "at": now(), "error": error,
    }
    with atomic_file(target) as output:
        output.write(json_line(hypothesis).encode())
    return error is not None, account


def should_run(target, retry_errors):
    if not target.is_file():
        return True
    hypothesis = json.loads(target.read_bytes())
    return retry_errors and hypothesis["error"] is not None


def jobs_for(clips, folder, root, retry_errors):
    for clip_id in clips:
        target = folder / f"{clip_id}.json"
        if should_run(target, retry_errors):
            yield target, root / "audio" / f"{clip_id}.wav"


def run_model(key, model, clips, root, retry_errors):
    reason = model.unavailable()
    if reason:
        print(f"{key}: skipped, {reason}", flush=True)
        return
    folder = root / "hyp" / key
    if folder.is_symlink():
        raise ValueError(f"hypothesis directory is a symbolic link: {key}")
    folder.mkdir(parents=True, exist_ok=True)
    jobs = iter(jobs_for(clips, folder, root, retry_errors))
    consecutive = 0
    written = 0
    errors = 0
    if model.kind == "local":
        try:
            for target, wav in jobs:
                failed, _ = transcribe_clip(key, model, wav, target)
                written += 1
                errors += failed
        finally:
            release_local_models()
    else:
        with ThreadPoolExecutor(max_workers=2) as pool:
            while consecutive < 2 and (batch := list(islice(jobs, 2 - consecutive))):
                futures = [pool.submit(transcribe_clip, key, model, wav, target) for target, wav in batch]
                for future in futures:
                    failed, account = future.result()
                    written += 1
                    errors += failed
                    consecutive = consecutive + 1 if account else 0
                    if consecutive == 2:
                        print(f"{key}: stopped after two authentication or quota errors.", flush=True)
    print(f"{key}: {written} written, {errors} errors, {len(clips) - written} not attempted.", flush=True)


def run(args, root):
    keys = list(dict.fromkeys(args.models.split(","))) if args.models else list(REGISTRY)
    unknown = set(keys).difference(REGISTRY)
    if unknown:
        raise ValueError("unknown models: " + ", ".join(sorted(unknown)))
    if args.limit is not None and args.limit < 1:
        raise ValueError("--limit must be at least one")
    clips = select_clips(args, root)
    if not clips:
        print("No clips selected.")
        return
    directory = root / "hyp"
    directory.mkdir(exist_ok=True)
    with directory_lock(directory):
        for key in keys:
            run_model(key, REGISTRY[key], clips, root, args.retry_errors)
