# Dictation corpus

The corpus archives see.computer dictation WAVs and the app's transcript for each clip. The model runner saves candidate transcripts beside them. Once a clip has a verified reference, the score command can compare the candidates against it.

Keep the corpus outside Git. Set `SEE_COMPUTER_CORPUS_DIR` to choose its location, or pass `--corpus DIR` to a command. The default is `~/Development/see.computer-corpus`. The app's ledger is read-only to these tools.

## Archive the ledger

Copy this folder's source files to the Mac that has the recordings. Run these commands from the copied folder. Ingest and the schedule use the Python 3.9 or newer standard library.

```sh
python3 corpus.py ingest
python3 corpus.py schedule install
python3 corpus.py schedule status
```

Ingest reads `~/Library/Application Support/see.computer/ledger` by default. Pass `--ledger DIR` to `ingest` or `schedule install` for another ledger. Existing WAVs in the corpus are indexed on the first run. Ingest reads snapshots under `ledger-snapshots/events-*.jsonl` as well as the live log. It uses the WAV's ID for the timestamp and leaves the app transcript empty if the dictated event is gone. It preserves rows as the live ledger prunes audio and compacts events. It reports a deferred WAV if it disappears or is incomplete during a copy.

The LaunchAgent runs at login and every hour. It has its own copy of the ingest script under `.bin/` and appends to `ingest.log`. The default label is `computer.see.corpus-ingest`. Pass `--label NAME` after the schedule action to use a different label. Use the same corpus directory with status and uninstall.

```sh
python3 corpus.py schedule uninstall
```

## Run the models

Install the model dependencies with `uv` in the copied folder.

```sh
uv venv --python 3.12 .venv && uv pip install --python .venv/bin/python -r requirements.txt
```

Set cloud keys in your shell or in `keys.env` under the corpus directory. The file accepts `NAME=value` assignments with optional quotes and a leading `export`. Shell values take precedence. Both `models` and `run` accept `--env-file PATH`. A cloud run sends the selected WAVs to the providers and can incur charges.

```sh
.venv/bin/python corpus.py models
.venv/bin/python corpus.py run --models deepgram,parakeet --limit 10
.venv/bin/python corpus.py run --models whisper-large-v3 --ids 20261203-221619-083
.venv/bin/python corpus.py run --models deepgram --retry-errors
.venv/bin/python corpus.py run
```

`models` checks the app binary, Python packages, and cloud keys. With no model filter, `run` tries every ready model. `--ids` accepts space-separated or comma-separated clip IDs. `--limit` selects the first N matching IDs before checking for saved results. Run the same command after an interruption to fill in missing files. Existing successful hypotheses are reused. `--retry-errors` also attempts files that contain an error. Cloud jobs run two at a time per model and stop a model after two consecutive authentication or quota errors.

The Whisper and Canary weights use the Hugging Face cache. The runner loads one local candidate at a time. Parakeet uses the installed app at `/Applications/see.computer.app/Contents/MacOS/see-computer`. Set `SEE_COMPUTER_BINARY` to override the path. The app's `transcribe` command loads its model for each clip. Canary takes a language token per speech span. The runner finds pauses with Silero VAD and uses Whisper Tiny to choose Swedish or English for each span. A language switch inside a span can still be missed.

| Key | Model ID and docs | Runtime | Cloud key | Mac mini fixture check |
| --- | --- | --- | --- | --- |
| `parakeet` | [`nvidia/parakeet-tdt-0.6b-v3`](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3) | App CLI | | Both clips |
| `kb-whisper-large` | [`KBLab/kb-whisper-large`](https://huggingface.co/KBLab/kb-whisper-large) | faster-whisper, CTranslate2 INT8 CPU | | Both clips |
| `kb-whisper-small` | [`KBLab/kb-whisper-small`](https://huggingface.co/KBLab/kb-whisper-small) | faster-whisper, CTranslate2 INT8 CPU | | Both clips |
| `whisper-large-v3` | [`openai/whisper-large-v3`](https://huggingface.co/openai/whisper-large-v3), [CTranslate2 weights](https://huggingface.co/Systran/faster-whisper-large-v3) | faster-whisper, CTranslate2 INT8 CPU | | Both clips |
| `canary` | [`nvidia/canary-1b-v2`](https://huggingface.co/nvidia/canary-1b-v2), [ONNX weights](https://huggingface.co/istupakov/canary-1b-v2-onnx) | onnx-asr INT8 CPU and Whisper Tiny language detection | | Both clips |
| `elevenlabs` | [`scribe_v3`](https://elevenlabs.io/docs/api-reference/speech-to-text/convert) | Batch API | `ELEVENLABS_API_KEY` | No live call |
| `assemblyai` | [`assemblyai-stt-3-7`](https://www.assemblyai.com/docs/pre-recorded-audio/api-reference/transcripts/submit) | Prerecorded API, EU | `ASSEMBLYAI_API_KEY` | No live call |
| `assemblyai-streaming` | [`assemblyai-stt-3-7-realtime`](https://www.assemblyai.com/docs/streaming/select-the-speech-model), [EU endpoint](https://www.assemblyai.com/docs/streaming/endpoints-and-data-zones), [message sequence](https://www.assemblyai.com/docs/streaming/message-sequence), [accuracy settings](https://www.assemblyai.com/docs/streaming/getting-started/optimizing-accuracy-and-latency), [rate limits](https://www.assemblyai.com/docs/streaming/rate-limits) | Streaming API, EU. Max accuracy, automatic language switching, 1.2× playback. | `ASSEMBLYAI_API_KEY` | No live call |
| `assemblyai-streaming-fast` | `assemblyai-stt-3-7-realtime` | The same, with `min_latency` | `ASSEMBLYAI_API_KEY` | No live call |
| `assemblyai-agent` | `assemblyai-stt-3-7-realtime-agent` | The same, with the model AssemblyAI recommends for voice agents | `ASSEMBLYAI_API_KEY` | No live call |
| `assemblyai-agent-fast` | `assemblyai-stt-3-7-realtime-agent` | The agent model with `min_latency` | `ASSEMBLYAI_API_KEY` | No live call |
| `soniox` | [`stt-async-v6`](https://docs.soniox.com/stt/models), [async API](https://docs.soniox.com/stt/async/async-transcription) | Async API | `SONIOX_API_KEY` | No live call |
| `openai` | [`gpt-transcribe`](https://developers.openai.com/api/docs/guides/speech-to-text) | Audio Transcriptions API | `OPENAI_API_KEY` | No live call |
| `deepgram` | [`nova-3`](https://developers.deepgram.com/docs/multilingual-code-switching) | Prerecorded API, multilingual | `DEEPGRAM_API_KEY` | Both clips |
| `gemini` | [`gemini-4-carbon`](https://aistudio.google.com/docs/models/gemini-4-carbon), [audio requests](https://aistudio.google.com/docs/audio) | Gemini API, audio and a verbatim prompt | `GEMINI_API_KEY` or `GOOGLE_API_KEY` | No live call |
| `speechmatics` | [`melia-1`](https://docs.speechmatics.com/speech-to-text/models#melia-1), [Batch API](https://docs.speechmatics.com/api-ref/batch/create-a-new-job) | Batch API, EU1 | `SPEECHMATICS_API_KEY` | No live call |

Adapters in the table with no live call were checked against stubbed HTTP responses or a local WebSocket server. The Swedish and English fixtures are separate short clips. On the English clip, KBLab Large produced Swedish despite the transcription setting. KBLab Small made two word errors. The other four tested adapters matched the words in both fixtures after normalization.

To add a model, define its adapter and add an entry in `models.py`. Keep optional imports inside the adapter or its loader. Use a new key to keep results for a new model configuration alongside older hypotheses.

## Measure dictation latency

```sh
.venv/bin/python latency.py run --list
.venv/bin/python latency.py run --configs openai-file,openai-live,assemblyai-agent-fast --limit 3
.venv/bin/python latency.py report /path/to/corpus/latency/RUN
```

The command plays clips at real-time speed and measures the time between key release and final text. It sends audio to the selected providers. A run can incur charges, and the tool does not estimate the cost.

A run uses all verified clips by default. Use `--extra N` to sample other clips with `--seed`, or pass `--ids` to choose clips directly. Both providers use the same clip selection. Configurations with a missing key are skipped. The default `--gap` is 15 seconds between AssemblyAI session starts. OpenAI trials start 2 seconds apart.

Each run saves private transcripts and timings under `latency/<utc-timestamp>/`. The summary contains timing and accuracy statistics. For AssemblyAI, the wait is measured to the last formatted turn. The session end column shows when the provider confirmed that no more text would come. The `-force` and `-manual` configurations send `ForceEndpoint` at release and take the first final turn after it as the text to paste. The complete column counts the trials where no text arrived after that turn. To continue a run, repeat its selection options and add `--resume DIR`. The command reuses successful trials. Run `report DIR` to rebuild the summary with the latest verified references.

## Files in the corpus

| Path | Record |
| --- | --- |
| `audio/<id>.wav` | Byte-identical copy of a ledger WAV. |
| `clips.jsonl` | One JSON row per clip, sorted by ID. |
| `hyp/<model>/<id>.json` | One JSON object per clip and registry key. Keys use lowercase letters, digits, dots, and hyphens. |
| `gold.jsonl` | The review tool appends reference rows here. The last row for each ID wins. |
| `runs/<utc-timestamp>/summary.md` | Private scoring report. |

A clip row has string fields `id`, `at` in RFC 3339, `sha256`, `origin` set to `mac-ledger`, and `app_text`. The numeric `seconds` is the WAV duration. The fields `corrected`, `app`, and `bundle` each hold a string or null. Ingest stores the latest correction events in `.corrections.jsonl` so older snapshots cannot replace them.

A hypothesis has the string fields `model`, `text`, and `at` in RFC 3339. The object `params` holds the model ID and settings. The numeric or null `seconds` is the call's elapsed wall time. The string or null `error` records a failure, in which case `text` is empty.

Here is an invented reference row for a clip that switches languages.

```json
{"id":"20261203-221619-083","status":"verified","text":"Hallen är kall. Could you close the door?","language":"mixed","basis":null,"at":"2026-12-03T22:17:00+01:00"}
```

The other reference status is `unusable`. The language is `sv`, `en`, `mixed`, or null. The `basis` is a string or null. App corrections stay in the clip row. The review tool records references in `gold.jsonl`.

## Review the transcripts

```sh
python3 review.py
```

The review tool opens at `http://127.0.0.1:8377`. It lists the clips where the candidates disagree in a fixed shuffled order, so the clips reviewed first are a fair sample of all of them, and keeps the clips where all agree in a separate list for spot checks. For each clip it plays the audio and shows where the candidates differ. Pick a candidate, fix the words, and save. Each save appends one row to `gold.jsonl`. The reference is what you said, in the language you said it, spelled the way you want it written, without hesitation sounds.

The filter guesses each clip's language from the start of the app's transcript, so it can miss clips. Reviewing with a filter gives that language more weight in the pooled score. The per-language tables in the score report still use a fair sample within each language.

The server has no authentication. It binds to this machine by default. Pass `--host ADDRESS` to bind to a tailnet address and review from a phone, `--port N` for another port, and `--read-only` to refuse saves. Grouping uses the same normalization as the score.

## Read the reports

```sh
python3 corpus.py score
```

Score prints the report and saves the same text under `runs/`. The `app` row uses the app's original transcript. When there are no verified references, coverage and exact agreement after normalization are available. Agreement uses clips with successful transcripts from all models being compared. Each cell reports its denominator.

Word error rate divides the total word edits by the total reference words. Character error rate uses character edits and counts characters without spaces. The normalization uses Unicode NFC and lowercase. It removes apostrophes, treats other punctuation as word boundaries, collapses whitespace, and drops `um`, `uh`, `eh`, `öh`, `hm`, and `mm`. The report breaks rates down by the review language label and shows 95% intervals from 2,000 clip resamples. Small groups give limited evidence about performance on other dictation.

Models write the same number as digits or as words, which counts as an error for one of them. The second table excludes a clip when its reference or any successful hypothesis contains a digit. Failed and missing hypotheses have no accuracy score. Check the clip counts before comparing rates across models.

Call times include model loading, API polling, and network transfers where applicable. These differences prevent latency comparisons across runtimes and providers.
