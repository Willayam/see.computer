"""Model adapters. Import inference and HTTP dependencies only when needed."""

import asyncio
import base64
from contextlib import suppress
from dataclasses import dataclass
from functools import lru_cache, partial
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import time
from typing import Callable
from urllib.parse import urlencode
import wave


LANGUAGES = ["sv", "en"]
ASSEMBLYAI_STREAM_TIMEOUT = 20
DEFAULT_BINARY = "/Applications/see.computer.app/Contents/MacOS/see-computer"
WHISPER = {
    "runtime": "faster-whisper", "device": "cpu", "compute_type": "int8", "task": "transcribe",
    "multilingual": True, "condition_on_previous_text": False,
}
GEMINI_PROMPT = (
    "Transcribe the audio verbatim. It may contain Swedish and English. "
    "Keep every utterance in its original language, including language switches. "
    "Return only the transcript, with no labels or commentary."
)


class CallError(Exception):
    """A message safe to save without recording request or response bodies."""

    def __init__(self, message, *, account=False):
        super().__init__(message)
        self.account = account


def app_binary():
    return Path(os.environ.get("SEE_COMPUTER_BINARY", DEFAULT_BINARY)).expanduser().resolve()


def parakeet(wav, params):
    result = subprocess.run(
        [str(app_binary()), "transcribe", str(wav)],
        capture_output=True, text=True, timeout=300,
    )
    if result.returncode == 2 and result.stderr.rstrip().endswith("nothing heard"):
        return ""
    if result.returncode:
        raise CallError(f"App transcribe exited with status {result.returncode}")
    return result.stdout


@lru_cache(maxsize=1)
def whisper_model(model_id):
    from faster_whisper import WhisperModel

    return WhisperModel(model_id, device=WHISPER["device"], compute_type=WHISPER["compute_type"])


def pcm(wav):
    import numpy as np

    # Corpus WAVs already use the format Whisper and Canary expect.
    with wave.open(str(wav), "rb") as audio:
        frames = audio.readframes(audio.getnframes())
    return np.frombuffer(frames, dtype="<i2").astype(np.float32) / 32768


def whisper(wav, params):
    model = whisper_model(params["weights"])
    segments, _ = model.transcribe(
        pcm(wav), task=params["task"], multilingual=params["multilingual"],
        condition_on_previous_text=params["condition_on_previous_text"],
    )
    return " ".join(segment.text.strip() for segment in segments)


@lru_cache(maxsize=1)
def canary_model():
    import onnx_asr

    return onnx_asr.load_model(
        "nemo-canary-1b-v2", quantization="int8", providers=["CPUExecutionProvider"],
    )


def canary(wav, params):
    from faster_whisper.vad import get_speech_timestamps

    audio = pcm(wav)
    spans = get_speech_timestamps(audio, **params["vad"])
    detector = whisper_model(params["language_id_weights"])
    model = canary_model()
    texts = []
    # Canary takes one language token per ASR request. Detect it separately in each span.
    for span in spans or [{"start": 0, "end": len(audio)}]:
        speech = audio[span["start"]:span["end"]]
        _, _, probabilities = detector.detect_language(audio=speech)
        scores = dict(probabilities)
        language = max(params["language_hints"], key=lambda code: scores.get(code, 0))
        texts.append(model.recognize(speech, language=language).strip())
    return " ".join(texts)


def release_local_models():
    whisper_model.cache_clear()
    canary_model.cache_clear()


def client(base, key, *, header="Authorization", prefix="Bearer "):
    import httpx

    return httpx.Client(base_url=base, headers={header: prefix + os.environ[key]}, timeout=90)


def request(api, method, path, **kwargs):
    response = api.request(method, path, **kwargs)
    if response.is_error:
        status = response.status_code
        if status in (401, 402, 403, 429) or (status == 400 and "API_KEY_INVALID" in response.text):
            raise CallError(f"HTTP {status}, authentication or quota", account=True)
        raise CallError(f"HTTP {status}")
    return response


def job_failure(message, status):
    lower = str(message).lower()
    account = any(token in lower for token in (
        "quota", "credit", "balance", "rate limit", "billing", "unauthorized", "api key",
    ))
    detail = ", authentication or quota" if account else ""
    return CallError(f"Provider job {status}{detail}", account=account)


def poll(api, path, *, done):
    deadline = time.monotonic() + 300
    while time.monotonic() < deadline:
        body = request(api, "GET", path).json()
        job = body.get("job", body)
        status = job["status"]
        if status == done:
            return job
        if status in ("error", "failed", "rejected", "deleted", "canceled", "cancelled"):
            raise job_failure(job.get("error") or job.get("error_message"), status)
        time.sleep(1)
    raise CallError("Provider job timed out")


def elevenlabs(wav, params):
    endpoint = "https://api.elevenlabs.io"
    with client(endpoint, "ELEVENLABS_API_KEY", header="xi-api-key", prefix="") as api, wav.open("rb") as audio:
        fields = {
            "model_id": params["id"], "language_code": params["language_code"],
            "secondary_language_codes": params["secondary_language_codes"],
            "tag_audio_events": str(params["tag_audio_events"]).lower(),
        }
        return request(
            api, "POST", "/v1/speech-to-text", data=fields,
            files={"file": ("clip.wav", audio, "audio/wav")},
        ).json()["text"]


def assemblyai(wav, params):
    with client("https://api.eu.assemblyai.com", "ASSEMBLYAI_API_KEY", prefix="") as api:
        url = request(
            api, "POST", "/v2/upload", content=wav.read_bytes(),
            headers={"Content-Type": "application/octet-stream"},
        ).json()["upload_url"]
        path = "/v2/transcript"
        job = request(api, "POST", path, json={
            "audio_url": url, "speech_models": [params["id"]],
            "language_codes": params["language_codes"],
        }).json()
        path = f"{path}/{job['id']}"
        result = poll(api, path, done="completed")
        with suppress(Exception):
            request(api, "DELETE", path)
        if result.get("speech_model_used") != params["id"]:
            raise CallError("Provider reported a different model")
        return result["text"]


def assemblyai_streaming(wav, params):
    from websockets.exceptions import ConnectionClosed, InvalidStatus, WebSocketException

    rate = params["sample_rate"]
    try:
        with wave.open(str(wav), "rb") as audio:
            if (audio.getframerate(), audio.getnchannels(), audio.getsampwidth()) != (rate, 1, 2):
                raise CallError("Expected 16 kHz mono PCM16 audio")
            duration = audio.getnframes() / (rate * params["playback_rate"])
            return asyncio.run(asyncio.wait_for(
                _stream_assemblyai(audio, params), duration + ASSEMBLYAI_STREAM_TIMEOUT,
            ))
    except (TimeoutError, asyncio.TimeoutError):
        raise CallError("AssemblyAI streaming session timed out") from None
    except InvalidStatus as error:
        status = error.response.status_code
        raise CallError(f"AssemblyAI streaming HTTP {status}", account=status in (401, 402, 403, 429)) from None
    except ConnectionClosed as error:
        code = error.rcvd.code if error.rcvd else None
        raise CallError(f"AssemblyAI streaming closed before Termination (code {code})", account=code == 1008) from None
    except (WebSocketException, OSError, EOFError, wave.Error, ValueError) as error:
        raise CallError(f"AssemblyAI streaming failed ({type(error).__name__})") from None


async def _stream_assemblyai(audio, params):
    from websockets.asyncio.client import connect

    rate = params["sample_rate"]
    query = urlencode({
        "speech_model": params["id"], "sample_rate": rate, "encoding": params["encoding"],
        "mode": params["mode"], "include_partial_turns": "false",
    })
    headers = {"Authorization": os.environ["ASSEMBLYAI_API_KEY"]}
    async with connect(f'{params["endpoint"]}?{query}', additional_headers=headers,
                       open_timeout=10, close_timeout=3) as ws:
        async def receive():
            message = json.loads(await ws.recv())
            if not isinstance(message, dict):
                raise CallError("Invalid AssemblyAI streaming message")
            if message.get("type") == "Error":
                code = message.get("error_code")
                code = code if isinstance(code, int) else None
                raise CallError(f"AssemblyAI streaming session failed (code {code})", account=code == 1008)
            return message

        begin = await receive()
        if begin.get("type") != "Begin":
            raise CallError("Expected AssemblyAI streaming Begin")
        configuration = begin.get("configuration", {})
        if not isinstance(configuration, dict):
            raise CallError("Invalid AssemblyAI streaming configuration")
        model = configuration.get("model")
        if model is not None and model != params["id"]:
            raise CallError("Provider reported a different model")

        remaining = audio.getnframes()
        min_frames = rate // 20
        while remaining:
            frames = min(remaining, rate // 10)
            if remaining - frames < min_frames:
                frames = remaining
            chunk = audio.readframes(frames)
            if len(chunk) != 2 * frames:
                raise CallError("Incomplete WAV audio")
            # Merge a short tail into the previous chunk. Pad clips under 50 ms.
            chunk = chunk.ljust(2 * min_frames, b"\0")
            await asyncio.sleep(len(chunk) / (2 * rate * params["playback_rate"]))
            await ws.send(chunk)
            remaining -= frames

        # Terminate flushes the last formatted turn before acknowledging the session end.
        await ws.send(json.dumps({"type": "Terminate"}))
        turns = []
        while True:
            message = await receive()
            if message.get("type") == "Termination":
                return " ".join(turns)
            if message.get("type") == "Turn" and message.get("end_of_turn") and message.get("turn_is_formatted"):
                transcript = message.get("transcript")
                if not isinstance(transcript, str):
                    raise CallError("Invalid AssemblyAI streaming transcript")
                if transcript.strip():
                    turns.append(transcript.strip())


def soniox(wav, params):
    with client("https://api.soniox.com", "SONIOX_API_KEY") as api:
        with wav.open("rb") as audio:
            file_id = request(
                api, "POST", "/v1/files", files={"file": ("clip.wav", audio, "audio/wav")},
            ).json()["id"]
        path = "/v1/transcriptions"
        job = request(api, "POST", path, json={
            "file_id": file_id, "model": params["id"], "language_hints": params["language_hints"],
        }).json()
        path = f"{path}/{job['id']}"
        poll(api, path, done="completed")
        result = request(api, "GET", f"{path}/transcript").json()
        with suppress(Exception):
            request(api, "DELETE", path)
        with suppress(Exception):
            request(api, "DELETE", f"/v1/files/{file_id}")
        return result["text"]


def openai_file_parts(audio, params):
    return [
        ("file", ("clip.wav", audio, "audio/wav")), ("model", (None, params["id"])),
        *(("languages[]", (None, language)) for language in params["languages"]),
    ]


def openai(wav, params):
    with client("https://api.openai.com", "OPENAI_API_KEY") as api, wav.open("rb") as audio:
        return request(
            api, "POST", "/v1/audio/transcriptions", files=openai_file_parts(audio, params),
        ).json()["text"]


def deepgram(wav, params):
    query = [
        ("model", params["id"]), ("language", params["language"]),
        *(("language_hint", language) for language in params["language_hint"]),
    ]
    with client("https://api.deepgram.com", "DEEPGRAM_API_KEY", prefix="Token ") as api:
        result = request(
            api, "POST", "/v1/listen", params=query, content=wav.read_bytes(),
            headers={"Content-Type": "audio/wav"},
        ).json()
    return result["results"]["channels"][0]["alternatives"][0]["transcript"]


def gemini(wav, params):
    key = "GEMINI_API_KEY" if os.environ.get("GEMINI_API_KEY") else "GOOGLE_API_KEY"
    with client("https://generativelanguage.googleapis.com", key, header="x-goog-api-key", prefix="") as api:
        result = request(api, "POST", f"/v1beta/models/{params['id']}:generateContent", json={
            "contents": [{"parts": [
                {"text": params["prompt"]},
                {"inlineData": {"mimeType": "audio/wav", "data": base64.b64encode(wav.read_bytes()).decode()}},
            ]}],
        }).json()
    candidates = result.get("candidates", [])
    if not candidates or candidates[0].get("finishReason") != "STOP":
        raise CallError("Gemini did not return a finished transcript")
    parts = candidates[0].get("content", {}).get("parts", [])
    if not any("text" in part and not part.get("thought") for part in parts):
        raise CallError("Gemini did not return transcript text")
    return "".join(part.get("text", "") for part in parts if not part.get("thought"))


def speechmatics(wav, params):
    config = {"type": "transcription", "transcription_config": {
        "model": params["id"], "language": params["language"], "language_hints": params["language_hints"],
    }}
    endpoint = "https://eu1.asr.api.speechmatics.com"
    with client(endpoint, "SPEECHMATICS_API_KEY") as api, wav.open("rb") as audio:
        job = request(
            api, "POST", "/v2/jobs", data={"config": json.dumps(config)},
            files={"data_file": ("clip.wav", audio, "audio/wav")},
        ).json()
        path = f"/v2/jobs/{job['id']}"
        poll(api, path, done="done")
        text = request(api, "GET", f"{path}/transcript", params={"format": "txt"}).text
        with suppress(Exception):
            request(api, "DELETE", path)
        return text


@dataclass(frozen=True)
class Model:
    kind: str
    keys: tuple
    adapter: Callable
    params: dict
    imports: tuple = ()

    @property
    def transcribe(self):
        return partial(self.adapter, params=self.params)

    def unavailable(self):
        if self.keys and not any(os.environ.get(key) for key in self.keys):
            return "missing " + " or ".join(self.keys)
        missing = [name for name in self.imports if importlib.util.find_spec(name) is None]
        if missing:
            return "missing Python dependency " + ", ".join(missing)
        if self.adapter is parakeet and not (app_binary().is_file() and os.access(app_binary(), os.X_OK)):
            return f"app binary missing or not executable at {app_binary()}"
        return None


def assemblyai_stream(model, mode):
    return Model("cloud", ("ASSEMBLYAI_API_KEY",), assemblyai_streaming, {
        "id": model, "endpoint": "wss://streaming.eu.assemblyai.com/v3/ws",
        "sample_rate": 16000, "encoding": "pcm_s16le", "mode": mode, "playback_rate": 1.2,
    }, ("websockets",))


REGISTRY = {
    "parakeet": Model("local", (), parakeet, {
        "id": "nvidia/parakeet-tdt-0.6b-v3", "runtime": "app-cli", "language": "auto",
    }),
    "kb-whisper-large": Model("local", (), whisper, {
        "id": "KBLab/kb-whisper-large", "weights": "KBLab/kb-whisper-large", **WHISPER,
    }, ("faster_whisper",)),
    "kb-whisper-small": Model("local", (), whisper, {
        "id": "KBLab/kb-whisper-small", "weights": "KBLab/kb-whisper-small", **WHISPER,
    }, ("faster_whisper",)),
    "whisper-large-v3": Model("local", (), whisper, {
        "id": "openai/whisper-large-v3", "weights": "Systran/faster-whisper-large-v3", **WHISPER,
    }, ("faster_whisper",)),
    "canary": Model("local", (), canary, {
        "id": "nvidia/canary-1b-v2", "weights": "istupakov/canary-1b-v2-onnx",
        "runtime": "onnx-asr", "quantization": "int8", "task": "transcribe",
        "language_id_weights": "Systran/faster-whisper-tiny", "language_hints": LANGUAGES,
        "vad": {"min_silence_duration_ms": 500, "speech_pad_ms": 200, "max_speech_duration_s": 25},
    }, ("onnx_asr", "onnxruntime", "huggingface_hub", "faster_whisper")),
    "elevenlabs": Model("cloud", ("ELEVENLABS_API_KEY",), elevenlabs, {
        "id": "scribe_v3", "language_code": "sv", "secondary_language_codes": ["en"],
        "tag_audio_events": False,
    }, ("httpx",)),
    "assemblyai": Model("cloud", ("ASSEMBLYAI_API_KEY",), assemblyai, {
        "id": "assemblyai-stt-3-7", "language_codes": LANGUAGES, "region": "eu",
    }, ("httpx",)),
    "assemblyai-streaming": assemblyai_stream("assemblyai-stt-3-7-realtime", "max_accuracy"),
    "assemblyai-streaming-fast": assemblyai_stream("assemblyai-stt-3-7-realtime", "min_latency"),
    "assemblyai-agent": assemblyai_stream("assemblyai-stt-3-7-realtime-agent", "max_accuracy"),
    "assemblyai-agent-fast": assemblyai_stream("assemblyai-stt-3-7-realtime-agent", "min_latency"),
    "soniox": Model("cloud", ("SONIOX_API_KEY",), soniox, {
        "id": "stt-async-v6", "language_hints": LANGUAGES,
    }, ("httpx",)),
    "openai": Model("cloud", ("OPENAI_API_KEY",), openai, {
        "id": "gpt-transcribe", "languages": LANGUAGES,
    }, ("httpx",)),
    "deepgram": Model("cloud", ("DEEPGRAM_API_KEY",), deepgram, {
        "id": "nova-3", "language": "multi", "language_hint": LANGUAGES,
    }, ("httpx",)),
    "gemini": Model("cloud", ("GEMINI_API_KEY", "GOOGLE_API_KEY"), gemini, {
        "id": "gemini-4-carbon", "prompt": GEMINI_PROMPT,
    }, ("httpx",)),
    "speechmatics": Model("cloud", ("SPEECHMATICS_API_KEY",), speechmatics, {
        "id": "melia-1", "language": "multi", "language_hints": LANGUAGES, "region": "eu1",
    }, ("httpx",)),
}
