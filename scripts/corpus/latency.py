"""Measure cloud transcription latency after a simulated dictation ends."""

import argparse
import asyncio
import base64
from dataclasses import dataclass
from datetime import datetime, timezone
from http.client import HTTPConnection, HTTPSConnection
import json
import math
import os
from pathlib import Path
import random
import re
from statistics import median, quantiles
import sys
import time
from urllib.parse import urlencode, urlsplit
import wave

sys.dont_write_bytecode = True

from corpus import add_corpus_option, atomic_file, corpus_path, directory_lock, json_line, now, read_jsonl
from models import CallError, REGISTRY, openai_file_parts
from runner import load_keys, select_clips
from score import bootstrap, clip_counts, format_rate, pooled, row, table
from text import words


OPENAI_KEY = "OPENAI_API_KEY"
ASSEMBLYAI_KEY = "ASSEMBLYAI_API_KEY"
OPENAI_FILE_URL = "https://api.openai.com/v1/audio/transcriptions"
OPENAI_REALTIME_URL = "wss://api.openai.com/v1/realtime?intent=transcription"
PCM_RATE = 16000
OPENAI_RATE = 24000
BLOCK_FRAMES = PCM_RATE // 10
ASSEMBLYAI_MIN_BYTES = 2 * PCM_RATE // 50
RESPONSE_TIMEOUT = 30
# OpenAI has no documented limit on session starts. AssemblyAI's free tier allows five a minute.
OPENAI_GAP = 2
FORCE_TIMEOUT = 3
ERROR_LABEL = re.compile(r"[A-Za-z0-9_.\[\]-]{1,80}")
ASSEMBLYAI_RATE_LIMIT = "Unauthorized Connection: Too many concurrent sessions"
ASSEMBLYAI_ACCOUNT_ERRORS = (
    "Missing Authorization header", "Invalid API key", "Signature has expired",
    "Insufficient funds", "API key is disabled", "No metronome account found",
)


@dataclass(frozen=True)
class Config:
    key: str
    model: str
    languages: tuple = ()
    assemblyai: dict | None = None
    force: bool = False


def forced(mode):
    params = {**REGISTRY["assemblyai-agent"].params, "mode": mode}
    return Config(ASSEMBLYAI_KEY, params["id"], assemblyai=params, force=True)


CONFIGS = {
    "openai-file": Config(OPENAI_KEY, REGISTRY["openai"].params["id"]),
    "openai-live": Config(OPENAI_KEY, "gpt-live-transcribe"),
    "openai-live-hinted": Config(OPENAI_KEY, "gpt-live-transcribe", ("sv", "en")),
    "openai-realtime-whisper": Config(OPENAI_KEY, "gpt-realtime-whisper"),
    "openai-transcribe-realtime": Config(OPENAI_KEY, "gpt-transcribe"),
    **{
        name: Config(ASSEMBLYAI_KEY, REGISTRY[name].params["id"], assemblyai=REGISTRY[name].params)
        for name in ("assemblyai-agent", "assemblyai-agent-fast", "assemblyai-streaming", "assemblyai-streaming-fast")
    },
    # The agent model answers every ForceEndpoint with one final turn, so the client knows the text is complete.
    "assemblyai-agent-force": forced("max_accuracy"),
    "assemblyai-agent-fast-force": forced("min_latency"),
    "assemblyai-agent-manual": forced("manual"),
}


class PolicyClose(CallError):
    def __init__(self, reason=None):
        super().__init__("WebSocket session failed (code 1008)")
        self.rate_limited = reason == ASSEMBLYAI_RATE_LIMIT
        self.retryable = not isinstance(reason, str) or not any(
            detail in reason for detail in ASSEMBLYAI_ACCOUNT_ERRORS
        )

    def backoff(self, retries):
        # AssemblyAI's documented session-start limit resets on a minute boundary.
        return (60 if self.rate_limited else 1) * 2 ** retries if self.retryable else 0


@dataclass
class Timing:
    audio_s: float | None = None
    started: float | None = None
    opened: float | None = None
    ready: float | None = None
    forced: float | None = None
    complete: bool | None = None
    first_text: float | None = None
    final: float | None = None
    closed: float | None = None
    backlog_ms: float | None = None

    @property
    def stop(self):
        return self.started + self.audio_s

    def see_text(self, text, received):
        if not isinstance(text, str):
            raise CallError("Invalid transcript event")
        text = text.strip()
        if text and self.first_text is None:
            self.first_text = received
        return text


def load_audio(path):
    if path.is_symlink():
        raise CallError("Audio path is a symbolic link")
    with wave.open(str(path), "rb") as wav:
        if (wav.getframerate(), wav.getnchannels(), wav.getsampwidth()) != (PCM_RATE, 1, 2):
            raise CallError("Expected 16 kHz mono PCM16 audio")
        frames = wav.getnframes()
        data = wav.readframes(frames)
    if not frames or len(data) != 2 * frames:
        raise CallError("Empty or incomplete WAV audio")
    return data


def resample_for_openai(pcm):
    import numpy as np

    # Zero-pad the clip's spectrum to 24 kHz. Linear interpolation would leave images above 8 kHz.
    source = np.frombuffer(pcm, dtype="<i2").astype(np.float64)
    count = (3 * len(source) + 1) // 2
    target = np.fft.irfft(np.fft.rfft(source), n=count) * (count / len(source))
    return np.clip(np.rint(target), -32768, 32767).astype("<i2").tobytes()


def openai_file(wav, timing):
    import httpx

    url = urlsplit(OPENAI_FILE_URL)
    with wav.open("rb") as audio:
        request = httpx.Request(
            "POST", OPENAI_FILE_URL, files=openai_file_parts(audio, REGISTRY["openai"].params),
            headers={"Authorization": "Bearer " + os.environ[OPENAI_KEY]},
        )
        connection_type = HTTPSConnection if url.scheme == "https" else HTTPConnection
        connection = connection_type(url.hostname, url.port, timeout=RESPONSE_TIMEOUT)
        try:
            # Connect before key release without sending an HTTP request to warm the socket.
            timing.started = time.monotonic()
            connection.connect()
            timing.ready = time.monotonic()
            timing.backlog_ms = 0.0
            time.sleep(max(0, timing.stop - time.monotonic()))
            connection.request("POST", url.path, body=request.stream, headers=dict(request.headers))
            with connection.getresponse() as response:
                body = response.read()
                received = time.monotonic()
                if not 200 <= response.status < 300:
                    raise CallError(f"HTTP {response.status}")
            transcript = timing.see_text(json.loads(body)["text"], received)
            timing.final = received
            return transcript
        finally:
            connection.close()


async def receive(ws):
    raw = await ws.recv()
    received = time.monotonic()
    event = json.loads(raw)
    if not isinstance(event, dict):
        raise CallError("Invalid WebSocket event")
    if event.get("type") in ("error", "Error"):
        detail = event.get("error")
        code = event.get("error_code", detail.get("code") if isinstance(detail, dict) else None)
        if code in (1008, "1008"):
            raise PolicyClose(detail if event.get("type") == "Error" else None)
        if type(code) is int:
            raise CallError(f"Provider returned an error event (code {code})")
        # Identifier fields only. The message field can quote the request.
        labels = [
            detail[field] for field in ("type", "code", "param")
            if isinstance(detail, dict) and isinstance(detail.get(field), str) and ERROR_LABEL.fullmatch(detail[field])
        ]
        if labels:
            raise CallError(f"Provider returned an error event ({', '.join(labels)})")
        raise CallError("Provider returned an error event")
    return event, received


async def wait_for_event(ws, kind):
    while True:
        event, received = await receive(ws)
        if event.get("type") == kind:
            return event, received


async def send_audio(ws, pcm, timing, assemblyai, force):
    sent_at_stop = 0
    frames = round(timing.audio_s * PCM_RATE)
    for start in range(0, frames, BLOCK_FRAMES):
        end = min(start + BLOCK_FRAMES, frames)
        deadline = timing.started + end / PCM_RATE
        delay = deadline - time.monotonic()
        if delay > 0:
            await asyncio.sleep(delay)
        if end == frames:
            # The last block is due at release, so it only counts if the sender already trails.
            timing.backlog_ms = (
                (frames - sent_at_stop) * 1000 / PCM_RATE
                if timing.ready > timing.stop or sent_at_stop < start else 0.0
            )
        if assemblyai:
            # Pad only a tail shorter than AssemblyAI's 20 ms minimum.
            await ws.send(pcm[2 * start:2 * end].ljust(ASSEMBLYAI_MIN_BYTES, b"\0"))
        else:
            chunk = pcm[2 * ((3 * start + 1) // 2):2 * ((3 * end + 1) // 2)]
            await ws.send(json.dumps({
                "type": "input_audio_buffer.append", "audio": base64.b64encode(chunk).decode("ascii"),
            }))
        if time.monotonic() <= timing.stop:
            sent_at_stop = end
    if force:
        await ws.send(json.dumps({"type": "ForceEndpoint"}))
        timing.forced = time.monotonic()
    else:
        # Terminate flushes the formatted turn itself.
        await ws.send(json.dumps({"type": "Terminate" if assemblyai else "input_audio_buffer.commit"}))


def joined(turns):
    return " ".join(text for _, text in sorted(turns.items()) if text)


async def read_assemblyai(ws, timing, force):
    turns = {}
    last_final = pasted = None
    terminated = False
    while True:
        try:
            event, received = await asyncio.wait_for(receive(ws), FORCE_TIMEOUT if force else None)
        except TimeoutError:
            if not terminated and timing.forced is not None and time.monotonic() - timing.forced >= FORCE_TIMEOUT:
                terminated = True
                await ws.send(json.dumps({"type": "Terminate"}))
            continue
        if event.get("type") == "Termination":
            timing.closed = received
            if force:
                if pasted is None:
                    raise CallError("No reply to ForceEndpoint")
                timing.complete = pasted == joined(turns)
                return pasted
            if last_final is None:
                raise CallError("No formatted final turn")
            # The client cannot know the text is complete before this message when the last turn ended early.
            timing.final = last_final
            return joined(turns)
        if event.get("type") == "Turn":
            transcript = timing.see_text(event["transcript"], received)
            if event.get("end_of_turn") and event.get("turn_is_formatted"):
                order = event["turn_order"]
                if type(order) is not int:
                    raise CallError("Invalid turn order")
                turns[order] = transcript
                last_final = received
                if timing.forced is not None and not terminated:
                    # The app would paste here. Text that arrives later counts against the trial.
                    timing.final, pasted, terminated = received, joined(turns), True
                    await ws.send(json.dumps({"type": "Terminate"}))


async def read_openai(ws, timing):
    committed = None
    first_by_item = {}
    finished = {}
    prefix = "conversation.item.input_audio_transcription."
    while True:
        event, received = await receive(ws)
        kind = event.get("type")
        item = event.get("item_id")
        if kind == "input_audio_buffer.committed":
            if committed is not None or not isinstance(item, str) or not item:
                raise CallError("Unexpected audio commit acknowledgment")
            committed = item
            timing.first_text = first_by_item.get(committed)
        elif kind in (prefix + "delta", prefix + "completed", prefix + "failed"):
            if committed is not None and item != committed:
                continue
            if kind == prefix + "failed":
                finished[item] = (None, received)
            else:
                field = "delta" if kind == prefix + "delta" else "transcript"
                text = timing.see_text(event[field], received)
                if text:
                    first_by_item.setdefault(item, received)
                if kind == prefix + "completed":
                    finished[item] = (text, received)
        # Text can arrive before the acknowledgment identifies the committed item.
        if committed is not None and committed in finished:
            text, received = finished[committed]
            if text is None:
                raise CallError("Committed transcription failed")
            timing.final = received
            return text


async def stream_audio(pcm, config, timing):
    from websockets.asyncio.client import connect

    params = config.assemblyai
    if params is not None:
        query = urlencode({
            "speech_model": config.model, "sample_rate": params["sample_rate"],
            "encoding": params["encoding"], "mode": params["mode"], "include_partial_turns": "true",
        })
        url = f'{params["endpoint"]}?{query}'
        authorization = os.environ[ASSEMBLYAI_KEY]
    else:
        url = OPENAI_REALTIME_URL
        authorization = "Bearer " + os.environ[OPENAI_KEY]

    timing.started = time.monotonic()
    async with connect(url, additional_headers={"Authorization": authorization},
                       open_timeout=10, close_timeout=3) as ws:
        timing.opened = time.monotonic()
        if params is not None:
            event, timing.ready = await wait_for_event(ws, "Begin")
            effective = event.get("configuration", {})
            if effective.get("model", config.model) != config.model:
                raise CallError("Provider reported a different model")
            if effective.get("mode", params["mode"]) != params["mode"]:
                raise CallError("Provider reported a different mode")
        else:
            await wait_for_event(ws, "session.created")
            transcription = {"model": config.model}
            if config.languages:
                transcription["languages"] = config.languages
            await ws.send(json.dumps({
                "type": "session.update",
                "session": {"type": "transcription", "audio": {"input": {
                    "format": {"type": "audio/pcm", "rate": OPENAI_RATE},
                    "transcription": transcription, "turn_detection": None,
                }}},
            }))
            _, timing.ready = await wait_for_event(ws, "session.updated")

        reader = read_assemblyai(ws, timing, config.force) if params is not None else read_openai(ws, timing)
        sending = asyncio.create_task(send_audio(ws, pcm, timing, params is not None, config.force))
        receiving = asyncio.create_task(reader)
        try:
            _, transcript = await asyncio.gather(sending, receiving)
            return transcript
        finally:
            for task in (sending, receiving):
                if not task.done():
                    task.cancel()
            await asyncio.gather(sending, receiving, return_exceptions=True)


def elapsed_ms(end, start):
    return round((end - start) * 1000, 3) if end is not None else None


async def attempt(name, config, wav, timing):
    pcm = await asyncio.to_thread(load_audio, wav)
    timing.audio_s = len(pcm) / (2 * PCM_RATE)
    if name == "openai-file":
        return await asyncio.to_thread(openai_file, wav, timing)
    if config.assemblyai is None:
        pcm = await asyncio.to_thread(resample_for_openai, pcm)
    return await asyncio.wait_for(stream_audio(pcm, config, timing), timing.audio_s + RESPONSE_TIMEOUT)


async def measure(name, config, clip_id, wav, gap, next_start):
    from websockets.exceptions import ConnectionClosed, InvalidStatus

    for retries in range(4):
        await asyncio.sleep(max(0, next_start - time.monotonic()))
        timing = Timing()
        transcript, error = "", None
        retry_delay = 0
        try:
            transcript = await attempt(name, config, wav, timing)
        except PolicyClose as failure:
            error = str(failure)
            retry_delay = failure.backoff(retries)
        except ConnectionClosed as failure:
            code = failure.rcvd.code if failure.rcvd else None
            error = f"WebSocket closed (code {code})"
            if code == 1008:
                reason = failure.rcvd.reason if config.assemblyai is not None else None
                retry_delay = PolicyClose(reason).backoff(retries)
        except InvalidStatus as failure:
            error = f"WebSocket HTTP {failure.response.status_code}"
        except CallError as failure:
            error = str(failure)
        except Exception as failure:
            # Provider payloads and exception messages can contain text or credentials.
            error = type(failure).__name__
        if timing.started is not None:
            next_start = timing.started + gap
        if not retry_delay or retries == 3:
            break
        next_start = max(next_start, time.monotonic() + retry_delay)
    return {
        "id": clip_id, "config": name, "at": now(), "retries": retries,
        "audio_s": timing.audio_s, "open_ms": elapsed_ms(timing.opened, timing.started),
        "ready_ms": elapsed_ms(timing.ready, timing.started), "complete": timing.complete,
        "first_text_ms": elapsed_ms(timing.first_text, timing.started),
        "backlog_ms": timing.backlog_ms,
        "after_stop_ms": elapsed_ms(timing.final, timing.stop) if timing.final is not None else None,
        "closed_ms": elapsed_ms(timing.closed, timing.stop) if timing.closed is not None else None,
        "text": transcript, "error": error,
    }, next_start


def verified_gold(root):
    latest = {item["id"]: item for item in read_jsonl(root / "gold.jsonl", allow_partial_tail=True)}
    return {clip_id: item for clip_id, item in latest.items() if item["status"] == "verified"}


def selected_clips(args, root):
    available = select_clips(argparse.Namespace(ids=args.ids, limit=None), root)
    if args.ids:
        return available[:args.limit]
    gold = verified_gold(root)
    verified = [clip_id for clip_id in available if clip_id in gold]
    other = [clip_id for clip_id in available if clip_id not in gold]
    extra = random.Random(args.seed).sample(other, min(args.extra, len(other)))
    return (verified + extra)[:args.limit]


def read_trials(path):
    if path.is_symlink():
        raise ValueError(f"{path.name} must not be a symbolic link")
    return {trial["id"]: trial for trial in read_jsonl(path, allow_partial_tail=True)}


def successful(trial):
    return trial["error"] is None and trial["after_stop_ms"] is not None


def save_trials(path, trials):
    with atomic_file(path) as output:
        for item in trials.values():
            output.write(json_line(item).encode())


async def run_provider(names, clips, root, folder, gap):
    next_start = 0.0
    for name in names:
        path = folder / f"{name}.jsonl"
        trials = await asyncio.to_thread(read_trials, path)
        written = errors = 0
        for clip_id in clips:
            if clip_id in trials and successful(trials[clip_id]):
                continue
            wav = root / "audio" / f"{clip_id}.wav"
            trial, next_start = await measure(name, CONFIGS[name], clip_id, wav, gap, next_start)
            trials[clip_id] = trial
            await asyncio.to_thread(save_trials, path, trials)
            written += 1
            errors += trial["error"] is not None
        print(f"{name}: {written} written, {errors} errors, {len(clips) - written} reused.", flush=True)


async def run_providers(names, clips, root, folder, gap):
    jobs = []
    for key in (OPENAI_KEY, ASSEMBLYAI_KEY):
        group = [name for name in names if CONFIGS[name].key == key]
        if group and os.environ.get(key):
            jobs.append(run_provider(group, clips, root, folder, gap if key == ASSEMBLYAI_KEY else min(gap, OPENAI_GAP)))
        elif group:
            print(f"Skipped {', '.join(group)} because {key} is missing.", flush=True)
    await asyncio.gather(*jobs)


def ms(value):
    return f"{value:.1f}" if value is not None else "n/a"


def median_field(trials, field):
    values = [trial[field] for trial in trials if trial.get(field) is not None]
    return median(values) if values else None


def summary(root, folder):
    trials = {name: list(read_trials(folder / f"{name}.jsonl").values()) for name in CONFIGS}
    trials = {name: rows for name, rows in trials.items() if rows}
    lines = ["# Dictation latency", "", "## Timing in milliseconds", "", *table((
        "Configuration", "Trials", "Errors", "Retries", "Median", "P75", "P90", "P95",
        "Max", "≤150", "≤300", "≤500", "≤1000", "Session end median", "Complete", "Socket open median", "Ready median", "First text median", "Backlogged",
    ))]
    lengths = ["", "## Median after stop by clip length in milliseconds", "", *table((
        "Configuration", "<5 s", "5 to 15 s", ">15 s",
    ))]
    accuracy = ["", "## Pooled word error rate with 95% bootstrap intervals", "", *table((
        "Configuration", "Language", "Verified clips scored", "Reference words", "WER",
    ))]
    gold = verified_gold(root)
    for name, rows in trials.items():
        good = [trial for trial in rows if successful(trial)]
        waits = [trial["after_stop_ms"] for trial in good]
        checked = [trial for trial in good if trial.get("complete") is not None]
        cuts = quantiles(waits, n=20, method="inclusive") if len(waits) > 1 else waits * 19
        percentiles = (cuts[14], cuts[17], cuts[18]) if cuts else (None, None, None)
        lines.append(row(
            name, len(rows), len(rows) - len(good), sum(trial["retries"] for trial in rows),
            ms(median_field(good, "after_stop_ms")), *(ms(cut) for cut in percentiles),
            ms(max(waits, default=None)),
            *(f"{sum(wait <= threshold for wait in waits) / len(waits):.1%}" if waits else "n/a"
              for threshold in (150, 300, 500, 1000)),
            ms(median_field(good, "closed_ms")),
            f'{sum(trial["complete"] for trial in checked)}/{len(checked)}' if checked else "n/a",
            ms(median_field(rows, "open_ms")), ms(median_field(rows, "ready_ms")), ms(median_field(rows, "first_text_ms")),
            sum((trial["backlog_ms"] or 0) > 0 for trial in rows),
        ))
        short = [trial for trial in good if trial["audio_s"] < 5]
        medium = [trial for trial in good if 5 <= trial["audio_s"] <= 15]
        long = [trial for trial in good if trial["audio_s"] > 15]
        lengths.append(row(name, *(ms(median_field(group, "after_stop_ms")) for group in (short, medium, long))))

        scored = [
            (gold[trial["id"]]["language"], clip_counts(words(gold[trial["id"]]["text"]), words(trial["text"])))
            for trial in good if trial["id"] in gold
        ]
        for language in ("all", "sv", "en"):
            counts = [counts for label, counts in scored if language == "all" or label == language]
            total = pooled(counts)
            wer, _ = bootstrap(counts)
            accuracy.append(row(name, language, len(counts), total.words, format_rate(total.word_errors, total.words, wer)))

    with atomic_file(folder / "summary.md") as output:
        output.write(("\n".join(lines + lengths + accuracy) + "\n").encode())


def existing_run(path, root=None):
    path = path.expanduser().absolute()
    if path.parent.name != "latency" or path.name in ("", ".", ".."):
        raise ValueError("expected a run directory under the corpus latency directory")
    corpus = corpus_path(path.parent.parent)
    if root is not None and root != corpus:
        raise ValueError("the run directory is outside the chosen corpus")
    folder = corpus / "latency" / path.name
    if folder.parent.is_symlink() or folder.is_symlink() or not folder.is_dir():
        raise ValueError("the latency run directory is missing or a symbolic link")
    return corpus, folder


def run(args):
    if args.list:
        for name, config in CONFIGS.items():
            print(f"{name} ({config.model}, {config.key})")
        return
    names = list(dict.fromkeys(args.configs.split(","))) if args.configs else list(CONFIGS)
    if set(names).difference(CONFIGS):
        raise ValueError("unknown configuration in --configs; use --list")
    if args.extra < 0 or (args.limit is not None and args.limit < 1):
        raise ValueError("--extra must be nonnegative and --limit must be positive")
    if not math.isfinite(args.gap) or args.gap < 0:
        raise ValueError("--gap must be a finite nonnegative number")

    root = corpus_path(args.corpus) if args.corpus is not None or not args.resume else None
    if args.resume:
        root, folder = existing_run(args.resume, root)
    load_keys(root, args.env_file)
    clips = selected_clips(args, root)
    if not clips:
        print("No clips selected.")
        return
    if not args.resume:
        parent = root / "latency"
        if parent.is_symlink():
            raise ValueError("latency must not be a symbolic link")
        stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ")
        folder = parent / stamp
        folder.mkdir(parents=True)
    print(f"Latency run in {folder}", flush=True)
    with directory_lock(folder):
        asyncio.run(run_providers(names, clips, root, folder, args.gap))
        summary(root, folder)


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    options = commands.add_parser("run", help="measure latency on selected clips")
    add_corpus_option(options)
    options.add_argument("--env-file", type=Path)
    options.add_argument("--configs", help="comma-separated configuration names")
    options.add_argument("--list", action="store_true", help="list configurations")
    options.add_argument("--ids", nargs="+", help="clip IDs separated by spaces or commas")
    options.add_argument("--limit", type=int)
    options.add_argument("--extra", type=int, default=0, help="sample this many clips without verified references")
    options.add_argument("--seed", type=int, default=1)
    options.add_argument("--gap", type=float, default=15, help="minimum seconds between AssemblyAI session starts")
    options.add_argument("--resume", type=Path, help="reuse successful trials from this run directory")
    report = commands.add_parser("report", help="rebuild summary.md from a latency run")
    report.add_argument("directory", type=Path)
    args = parser.parse_args()
    try:
        if args.command == "run":
            run(args)
        else:
            root, folder = existing_run(args.directory)
            with directory_lock(folder):
                summary(root, folder)
    except (OSError, ValueError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
