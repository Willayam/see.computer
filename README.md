# see.computer

Ultra-fast, local-first dictation and instant video links for the Mac. Free and open source (MIT). Website at [see.computer](https://see.computer).

The same dictation engine also runs as a keyboard on iPhone. See [ios/README.md](ios/README.md).

## Install

[Download the Mac installer](https://see.computer/download/mac), open the DMG, drag see.computer into Applications, and open it. It needs macOS 14 or later on Apple Silicon.

The app lives in the menu bar. On first launch, setup asks for Microphone and Accessibility while the 670 MB speech model downloads. Setup and the pill at the bottom of the screen show the download progress. macOS asks for Screen Recording the first time you take a screenshot or clip.

When the speech model is ready, click into any text field, hold the Globe key, say something, and let go.

If you would rather build it yourself, see [Build and run](#build-and-run).

Three gestures. That is the whole interface.

| Gesture | What happens |
|---|---|
| Hold **Globe** (Fn), speak, release | The spoken text is pasted at your cursor, in any app. Plain dictation stays local by default. |
| Double-tap **Globe** | Locks dictation open with nothing held. Tap Globe once to stop and paste. Esc cancels. |
| Hold **Globe**, double-tap **Shift**, release both | Locks screen recording and narration. Tap Globe once to stop and paste. Esc cancels. |
| Hold **Globe+Shift**, release to stop | Records the screen and microphone while held. On release, the recording is packaged into an agent-readable take folder. The paste contains the narration in quotes, a blank line, then a tail naming the captures and the path to `take.md`. Releasing before about 0.6 seconds discards the recording. |

The Globe key is the default. Hold it to dictate, or double-tap it to lock dictation open, shown with a blue ring. While holding it, tap Shift for a screenshot, hold Shift for a video clip, or double-tap Shift to lock video and narration. A single screenshot waits up to 300 ms for a possible second tap. After video locks, release both keys and use the computer normally. Tap the trigger once to stop, or press Esc to cancel. The pill shows a red ring while video is locked.

macOS can claim the same Globe taps. A Globe press that comes within 700 ms of a bare Globe tap is hidden from macOS, so a double tap never also starts macOS Dictation through its "Press 🌐 twice" shortcut. Hiding needs the Accessibility permission. If "Press 🌐 key to" is set to anything but "Do nothing", every single tap still runs it, so the menu and Settings show a warning that opens the Keyboard settings. The app never changes system shortcuts itself. Choose Left Option or Right Option under **Dictation key** in Settings to use a different trigger; every trigger has the same gestures. Right Option is AltGr on a Swedish keyboard.

If the keyboard listener is interrupted, the app finishes the current take and rebuilds the listener with fresh gesture state. Controller cancellations, rejected starts, and missed key releases also reset the gesture decoder.

Dictation runs NVIDIA Parakeet TDT 0.6b v3 (INT8, ONNX) on the CPU. On an M3 Max a six-second English sentence comes back in about 200 ms, the median of eight runs of `see-computer transcribe` on `fixtures/en.wav`. The model is 670 MB and downloads on first launch into `~/Library/Application Support/see.computer/models/`.

Both Parakeet and cloud dictation remove hesitation sounds such as `um`, `uh`, `ah`, `hm` and `öh` before pasting. The next word takes over a missing capital. A dictation made up entirely of these sounds pastes nothing. Quoted examples, acronyms, `like`, `actually` and the Swedish word `er` stay.

Once the full dictation arrives, the app cleans up common restarts and explicit corrections in English and Swedish. For example, “Can you, can you move it to Friday, no, Monday?” becomes “Can you move it to Monday?” It keeps emphatic repeats like “very, very” and leaves uncertain edits alone. This runs on the device without another request or a change to the cloud wait budget. Meeting and timeline captions keep their own rules.

The dictionary can join split names like `Open AI` when it contains `OpenAI`. On Mac, distinctive spellings in the focused window can help too. When history is on, a name you taught the dictionary can match a previous mishearing if the same name is visible. A learned Markdown filename can also match when you dictate the extension. Dictation never waits for the window capture.

Numbers are written the way you would read them, not the way they were said. Parakeet makes that choice on its own and gets it right about half the time, so `twenty percent` came back as words as often as `20%`. A grammar over the number words of English and Swedish runs after the filler pass. `two hundred and seventy nine` becomes `279`, `twenty-five thousand` becomes `25,000`, `Fable five point one` becomes `Fable 5.1`, `tjugo procent` becomes `20 %`, and `two million` stays `2 million`. The rule is the usual one. Ten and above are digits, and zero to nine stay words unless they carry a percent sign or a decimal point, so `one thing` and the Swedish article `en` are left alone. Digits already in the text pass through, and the stray space the model puts in `235 ,000` is closed.

Recordings land in `~/Documents/see.computer/`, next to the dictation history. Each `<stamp>/` take contains `take.md`, `transcript.json`, screenshots under `shots/`, and numbered clips under `clips/`. A clip keeps its movie at `clips/001/clip.mov` and its JPEG frames under `clips/001/frames/`. The paste puts the narration in quotes, leaves a blank line, then names the screenshots and clips before the `take.md` path. A human or a web chatbox gets the words even where a local path is dead. An agent that can read files can open the exact frames where each thing was said without decoding the video. If packaging fails or times out, the pill says so and the movie stays in `~/Documents/see.computer/`, where the tray panel still lists it and copies its `file://` link. The menu lists recordings among the recent dictations by their narration, with a video glyph, and picking one copies that same text. `see-computer clip <mov>` moves an existing recording into a new take folder and prints its `take.md` path.

## Optional cloud transcription

Pipe an AssemblyAI key into `see-computer cloud-key`, then turn on **Cloud transcription** in **Settings**. The app streams microphone audio to AssemblyAI's EU endpoint while you dictate. Parakeet supplies the preview and pastes its own result when the cloud misses or the 300 ms wait budget ends. Dictations that finish with screenshots or clips use Parakeet for their narration. The cloud stream may already have sent audio by the time you add a capture.

Use `see-computer cloud-key --clear` to remove the key from Keychain. Restart the app after changing or clearing a key it has already looked up.

## Optional sharing beta

In version 0.1.1, turn on **Links for screen recordings** in Settings. It applies to new takes. Video chunks and locally compressed screenshots upload while you record. Transcription still runs on your Mac. Plain dictation does not create a share.

Anyone with the link can view the captures and transcript. The beta allows 10 shares per installation per month, keeps links for 30 days, and limits each share to 256 MiB and 1,500 files. Cancelled takes count toward the allowance. There is no paid plan yet.

Turning sharing off pauses uploads. Connection failures retry automatically, including after an app restart. When a take finishes, the uploader checks its file count and upload sizes, including the compressed screenshots. A take within the limits can paste its link while the upload continues. If a limit is exceeded, Settings names it and the paste keeps the local path. An older upload with missing size records keeps the local path until the service confirms it fits. **Remove last link** queues deletion of the latest share. Local originals stay in Documents.

The service runs on private R2 storage in Cocco Ventures. See [the hosting instructions](services/shares/README.md) for limits and deployment, and [signed updates](docs/updates.md) for the release setup. Public distribution still needs Apple Developer ID signing and notarization.

## Dictation history

Transcripts are written to disk as plain text by default, with one markdown file per day in `~/Documents/see.computer/`. If macOS denies Documents access, they go to `~/Library/Application Support/see.computer/history/` instead.

New timestamp headings include the UTC offset, so both occurrences of a repeated clock hour stay distinct. The Library reads older headings using their order in the file. Earlier app versions may skip offset-stamped entries after a downgrade. Their text remains readable in Markdown.

Turn history off with **Keep dictations** in **Settings**. Choose **Show in Finder** there to inspect or delete the plain files. There is no auto-pruning.

For learning and accuracy checks, each dictation's audio, captured screen text, and what became of the dictation are also kept in `~/Library/Application Support/see.computer/ledger/`, outside iCloud. The ledger keeps audio and screen text for the newest 500 uncorrected dictations. Corrected dictations form the eval corpus. **Keep dictations** turns this off too.

### Sync between Macs

Turn on **Sync between your Macs** in **Settings** on each Mac. Every Mac then lists the dictations from all of them in the menu and the Library. Sync is off by default, and macOS may ask for access to iCloud Drive the first time.

Each Mac copies its own day files to `see.computer/<Mac name> <id>/` in iCloud Drive and reads the folders the other Macs wrote. No two Macs write the same file. A fix or a deletion on one Mac reaches the others. A Mac removes only the files it published itself, so one that lost its history keeps its folder in iCloud Drive. Text from another Mac is read-only here, so fix it on the Mac where you dictated it. The app also reads `Documents/see.computer` in iCloud Drive, where Macs with iCloud Desktop & Documents keep their history.

Only dictation text syncs. Word statistics count the files on this Mac, and recordings, meetings and the dictionary stay where they are. Turning sync off removes the copies from this Mac and leaves the files in iCloud Drive.

## Meeting notes

Choose **Record a meeting** in the Mac menu to record your microphone and system audio. When the menu names a call app, see.computer records that app's audio. If it cannot hear the app, it keeps recording your microphone. Choose **Retry Zoom audio** to try Zoom again, or **Record all system audio** to include other apps.

**Stop recording** closes both inputs. The Library finishes the notes using speech it already transcribed during the call. If an expected audio file is missing, the Library names it. Restore the file and choose **Try again**.

Run `see-computer notes --full <meeting-folder>` to transcribe the audio again. The app carries corrections over when the same words appear at the same time. If it cannot carry a correction, it keeps the earlier transcript in `meeting.previous.md` beside `meeting.md`.

## Timeline

Turn on **Always record this Mac** in **Settings**, and see.computer records every connected screen, the microphone and the sound the Mac plays until you turn it off. It is off by default. The Globe gestures work the same either way.

Use it to get back what no shortcut caught. While the timeline holds anything, the three-dot button in the menu lists the last five things the microphone heard, so words you dictated into another app are one click from the clipboard. **Copy the last 5 minutes** there packages them as a take. With **Links for screen recordings** on in Settings, the same entry copies a link.

An agent on the same Mac can read all of it.

```sh
alias see-computer=/Applications/see.computer.app/Contents/MacOS/see-computer
see-computer timeline --last 10m                  # what was said, played and shown
see-computer timeline --from 14:00 --to 14:20
see-computer timeline --find "invoice"            # newest first
see-computer timeline frame 14:05:30              # each screen at that moment, as JPEG
see-computer timeline take --last 5m              # a take folder to hand on
```

While the timeline is on, each `take.md` also ends with the command that shows the minutes around that take. A shared take leaves the command out.

The files are in `~/Library/Application Support/see.computer/timeline.noindex/`, one folder for every five minutes, and the `README.md` there describes them. `events.jsonl` has the speech and the screen text with their times. Sound is AAC with the silence left out. Screens are HEVC movies at up to two frames a second that skip frames where nothing changed. The timeline keeps at most 20 GB and leaves 10 GB of the disk free. It deletes the oldest movies first, then the oldest sound. Text goes only when text alone is over the 20 GB. Takes you cut from the timeline stay in its `takes` folder until you delete them.

It needs the Screen Recording permission, and macOS shows its recording indicator while it runs.

- Nothing in the timeline is uploaded unless you share those five minutes. The folder is outside iCloud, Time Machine and Spotlight, and other accounts on the Mac cannot open it.
- The windows of 1Password, Apple Passwords, Keychain Access, Bitwarden, Dashlane, LastPass and KeePassXC are left out of the picture. Private browser windows are not, so use **Pause the timeline for 1 hour** behind the three dots, or **Pause for 1 hour** in Settings.
- A locked Mac records sound only.
- It records the people around you and the people on your calls. Ask them where the law or good manners require it.
- A pause lasts through a restart.
- **Delete Everything** in Settings deletes every recording, and the takes you cut from them. A link you shared stays up until it expires or you remove it.

## Custom vocabulary

Parakeet has never heard `Tauri` or `pnpm`, so it writes down the nearest thing it knows. Put the words it keeps missing in `~/Documents/see.computer/vocabulary.md`, one per line, and they are pushed into the decoder while it is still choosing — not substituted afterwards, which could not tell `Tauri` from the `tao ry` that a different sentence really did say.

```
# see.computer vocabulary
- Tauri
- Convex
- pnpm
```

Blank lines and `#` comments are skipped, a leading `- ` is allowed so the file reads as a list, and a tab-separated number after a term pushes that one harder. The file is re-read whenever it changes, so an edit takes effect on the next dictation with no restart. Case matters: the model capitalises, so write terms the way you want them written. Two spellings that differ only in case count as one term, and the one in `learned.md` wins.

Terms are matched against the model's own tokens, so a word it has no way to spell — one in a script the model does not cover — is reported on stderr and skipped rather than silently ignored.

A term only gets its bonus when the model was already considering it: within `SEE_COMPUTER_BOOST_MARGIN` logits of its own best guess. That gate is what keeps a long list safe. A term the audio rules out is never in the running, so adding the sixtieth word does not make the app start hearing the first one everywhere. Without it, a sixty-term list turned `pnpm build` into `PNPM Buildship`.

`SEE_COMPUTER_VOCABULARY` points at a different file, `SEE_COMPUTER_BOOST_SCALE` changes how hard an eligible term is pushed, and `SEE_COMPUTER_BOOST_DEPTH` adds a bonus that grows the further into a term the decoder is — off by default, because it entrenches wrong turns as readily as right ones.

A bonus can win a close call, not overturn a confident one. For a word the model is sure it heard differently, write a rule: `- potato mode -> poteto mode` boosts the right side and also replaces the left side, as whole words, in every transcript.

The app also learns. A first fix adds the word to `learned.md` beside `vocabulary.md`, if it sounds like what the model heard. A fix that sounds nothing like it is a change of mind, so that word waits for a second dictation. A likely typo, or a capital on an everyday word, also waits for a second fix, and two-letter fragments, dates like `26e` and bare letters never count. Two fixes of the same heard form can add a replacement if they sound alike; a manual Library fix counts twice. A single everyday word or bare letter never becomes an automatic replacement. **Dictionary** in the Library opens a flat list of words and replacements. Search either field, edit Word and Replaces, delete a row, or reveal the file. A sparkle marks learned rows. The page preserves tab weights and comments in the files. Deleting a word blocks all its replacements; deleting a replacement blocks only that pair. Adding it back through the page clears its block. [docs/dictionary.md](docs/dictionary.md) has the rules and measurements. Assessed results there describe the versions tested on their stated dates.

## Build and run

Requires macOS 14 or later on Apple Silicon, Xcode command line tools, Rust 1.85 or later, and `cargo install tauri-cli --version "^2"`.

```sh
cd src-tauri
cargo tauri build --debug --bundles app
open target/debug/bundle/macos/see.computer.app
```

Set `APPLE_SIGNING_IDENTITY` to a signing identity before building so macOS keeps the permissions below across rebuilds. An unsigned build is re-prompted after every rebuild.

`cargo tauri dev` runs the app unbundled. Permission prompts then attach to the terminal rather than to see.computer, so prefer the bundle when testing paste and recording.

## Permissions

Setup asks for Microphone and Accessibility. macOS asks for Screen Recording the first time you take a screenshot or clip. Settings shows a shortcut when a permission is missing.

The app dictates into the system's default microphone. When that is a Bluetooth one, it uses a wired or built-in microphone if the Mac has one, because AirPods that are in their case or busy with a phone send only silence. It picks again at the start of every dictation. If the microphone it picked gives a whole dictation of silence, as a MacBook's own does with the lid closed, the app leaves that one out until it restarts and goes back to the default.

Another dictation app listening on the same key doubles every input. Quit the other app or give it a different trigger.

- **Accessibility**: needed to detect the hold-to-talk key and press Command+V in the app you are dictating into. Without it the text is still on your clipboard and the pill says so. After a paste it also reads that one text field for up to 90 seconds, to learn from words you fix there. In Electron apps this turns on the app's accessibility tree, as a screen reader would.
- **Microphone**: dictation, the audio track of recordings, and the timeline.
- **Screen Recording**: screenshots, clips and the timeline, including its system audio.

## Verify it without a microphone

Environment variables provide deterministic seams for local checks.

- `SEE_COMPUTER_AUDIO_FILE=<wav>` replaces the microphone. Every dictation returns that file's audio.
- `SEE_COMPUTER_STATE_LOG=<path>` overrides the default local trace at `~/Library/Application Support/see.computer/events.tsv`. It records trigger/Shift edges, listener recovery, and controller transitions as `<unix ms>\t<from>\t<message>\t<to>`. It contains no typed characters, audio, or transcripts. The log starts over at 1 MiB.
- `SEE_COMPUTER_TIMELINE_DIR=<directory>` moves the timeline, for the app and for `see-computer timeline`.
- `SEE_COMPUTER_HISTORY_DIR=<directory>` writes dictation history directly to that directory without fallback or healing.
- `SEE_COMPUTER_CLOUD_KEY` supplies the AssemblyAI key in place of Keychain.
- `SEE_COMPUTER_CLOUD_URL` overrides the AssemblyAI WebSocket endpoint. A local fake server can use `ws://`.

For a Mac dictation, compare the `TriggerUp`, transition to `Pasting`, and `PasteOk` timestamps to time key release through posting Cmd+V. The `EngineTiming` row breaks out time in the queue and in the decoder. The `Cloud` row reports the streaming result and timings. The `DictationPaste` row names the engine and records the time from release to paste start. With history enabled, `SEE_COMPUTER_READBACK_LOG=1` adds an `observed` row to the local `readback-log.tsv` when Accessibility finds matching words in the target field. Its last column counts milliseconds since Cmd+V. The first read runs after 250 ms. Test with an empty field or a new phrase to get an upper bound on insertion time.

For a shared take, read the `timing` object in its private queue file under `~/Library/Application Support/see.computer/sharing/`. Times are Unix milliseconds. `started_ms` marks capture queueing. `first_playable_ms` marks service acceptance of a live manifest that lists an uploaded clip and its media. `published_ms` marks acceptance of the finished take. Subtract `last_error_ms` from the current time to find the age of the most recent upload failure. Older jobs can have unknown times.

`scripts/launch-for-verification.sh [wav] [trail]` launches the built bundle with both set. `scripts/press-mod.swift` posts the modifier gestures as real keyboard events so a script can drive the app, and `scripts/click-tray.swift` opens the menu panel the same way. `see-computer transcribe <wav>` (the binary inside the bundle) transcribes a file and prints the text without starting the GUI.

`scripts/bench-footprint.sh` measures memory and latency. `scripts/bench-under-load.sh [runs] [hogs] [wav]` reports median inference time for a spoken WAV while `scripts/busy.swift` keeps the machine busy. It fails if any trial returns no words or timing. `scripts/bench-cold-recording.sh` evicts the memory-mapped model weights and measures the first recording afterwards.

`see-computer transcribe --timed <wav> [block-phase-ms]` replays a spoken WAV at recording speed through the app’s worker. It prints the final words on standard output and one JSON timing record on standard error. The record includes model readiness, first preview, interrupted previews, queue wait, final inference and time from release to the CLI result. Vary the block phase from 0 through 199 to check whether release collided with a live preview. Set `SEE_COMPUTER_MODELS_DIR` and `SEE_COMPUTER_VOCABULARY` to use a disposable model cache and dictionary.

`see-computer cloud-replay <wav> [--print]` sends a 16 kHz mono PCM16 WAV through the cloud client at recording speed. It reports the outcome, connection and reply timings, and word count. Add `--print` to print the text.

```sh
cd src-tauri && cargo test
./target/debug/see-computer transcribe ../fixtures/en.wav
```

## How it is built

Tauri v2 with a Rust backend. The web content in `ui/` draws the pill at the bottom of the screen, setup, the Library and Settings; there is no bundler and no Node toolchain.

The menu behind the tray icon is a non-activating `NSPanel` filled with `NSGlassEffectView`, built in `native/menu.m` from a row list `tray.rs` rebuilds on every open. The newest words sit at the top, and a click anywhere on them copies them. Older items follow, then Record a meeting and Library. The last line holds the word counts, which open Statistics, and a three-dot button for Settings and Quit. While the timeline holds anything, its quick actions sit above those two. Problems and updates appear above the words only while they need attention. The panel never becomes key, so the app being dictated into keeps its focus. An `NSMenu` would have run a modal tracking loop on the main thread and could not have carried the material.

One controller thread owns the app's state, an enum with one variant per thing the app can be doing (`Idle`, `Dictating`, `Transcribing`, `Packaging`, `Pasting`). Everything else sends it a message: the global-shortcut handler, the engine worker that owns the Parakeet model, the native recorder teardown thread, and the paste thread that owns the clipboard. Nothing slow runs on the hotkey thread, and dictating while recording cannot be expressed. Every thread names its scheduling class in `qos.rs` rather than taking the default, which the macOS scheduler ranks below anything the user is looking at: the event tap, the controller and the paste run user-interactive, the engine runs user-initiated, and upkeep runs utility. The pill window is created non-focusable and ordered in once with `orderFrontRegardless`, so it can never take the keystroke that pastes.

ScreenCaptureKit captures video into a hardware H.264 encoder at up to 2560 × 1440, 15 fps and 2 Mbps. Microphone audio uses mono AAC at 64 kbps. Completed one-second fragments are written atomically to disk. The uploader reads those files on a utility thread. Screenshots use `/usr/sbin/screencapture` and are compressed to JPEG locally for upload.

## License

MIT. See `LICENSE`. The speech model and the vendored crate carry their own licenses, listed in `THIRD_PARTY.md`.
