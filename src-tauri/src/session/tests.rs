//! Controller state machine tests.

#[test]
fn update_install_reserves_idle_controller_and_abort_releases_it() {
    let (mut controller, _, dir) = test_controller();
    let (tx, rx) = std::sync::mpsc::channel();
    controller.step(Msg::PrepareUpdate {
        quiet_period: Duration::ZERO,
        reply: tx,
    });
    assert!(rx.recv().unwrap());
    controller.step(Msg::MainPressed);
    assert!(matches!(controller.session, Session::Idle));
    controller.step(Msg::UpdateAborted);
    controller.step(Msg::MainPressed);
    assert!(matches!(controller.session, Session::Dictating { .. }));
    let (tx, rx) = std::sync::mpsc::channel();
    controller.step(Msg::PrepareUpdate {
        quiet_period: Duration::ZERO,
        reply: tx,
    });
    assert!(!rx.recv().unwrap());
    controller.step(Msg::Cancel);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn update_quiet_period_starts_when_the_session_returns_to_idle() {
    let (mut controller, _, dir) = test_controller();
    let prepare = |controller: &mut Controller, quiet_period| {
        let (reply, result) = std::sync::mpsc::channel();
        controller.step(Msg::PrepareUpdate {
            quiet_period,
            reply,
        });
        result.recv().unwrap()
    };
    let quiet_period = Duration::from_secs(5 * 60);
    assert!(prepare(&mut controller, quiet_period));
    controller.step(Msg::UpdateAborted);

    controller.step(Msg::MainPressed);
    controller.step(Msg::Cancel);
    assert!(matches!(controller.session, Session::Idle));
    assert!(!prepare(&mut controller, quiet_period));
    assert!(prepare(&mut controller, Duration::ZERO));
    let _ = std::fs::remove_dir_all(dir);
}

use super::*;
use std::os::unix::fs::PermissionsExt;

fn fixture(dir: &std::path::Path, seconds: f32, sample: i16) -> std::path::PathBuf {
    let path = dir.join("mic.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: mic::RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&path, spec).unwrap();
    for index in 0..(seconds * mic::RATE as f32).round() as usize {
        let sign = if index % 2 == 0 { 1 } else { -1 };
        writer.write_sample(sample * sign).unwrap();
    }
    writer.finalize().unwrap();
    path
}

fn temp_dir() -> std::path::PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("see-computer-test-{unique}"));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn recorder_script(dir: &std::path::Path) -> std::path::PathBuf {
    let script = dir.join("recorder.sh");
    std::fs::write(
            &script,
            "#!/bin/sh\nout=\nvideo=\nfor arg in \"$@\"; do\n  out=\"$arg\"\n  if [ \"$arg\" = -v ]; then video=1; fi\ndone\nif [ -z \"$video\" ]; then printf screenshot > \"$out\"; exit 0; fi\ntrap 'printf recording > \"$out\"; exit 0' INT\n: > \"$out\"\ntouch \"$out.ready\"\nwhile :; do sleep 0.02; done\n",
        )
        .unwrap();
    let mut permissions = std::fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).unwrap();
    script
}

fn test_controller_with_audio(
    seconds: f32,
) -> (Controller, Receiver<PillEvent>, std::path::PathBuf) {
    test_controller_with_fixture(seconds, 3_000)
}

fn test_controller_with_fixture(
    seconds: f32,
    sample: i16,
) -> (Controller, Receiver<PillEvent>, std::path::PathBuf) {
    let dir = temp_dir();
    let script = recorder_script(&dir);
    let (pill_tx, pill_rx) = std::sync::mpsc::channel();
    let mut controller = Controller::for_test(Wiring {
        sharing: crate::sharing::Sharing::disabled(),
        timeline: crate::timeline::Timeline::off(),
        mic: mic::Source::Replay(fixture(&dir, seconds, sample)),
        engine: engine::Loader::Canned("hello world".to_owned()),
        cloud: cloud::Cloud::off(),
        recorder: Recorder::with_program(script, dir.clone()),
        paste: paste::Paste::dry(),
        pill: pill_tx,
        trail: Trail::off(),
        history: crate::history::History::off(),
        ledger: crate::ledger::Ledger::off(),
        saved: crate::saved::Saved::at(dir.join("saved")),
        empties: crate::saved::Saved::at(dir.join("empty-takes")),
        status: std::sync::Arc::new(std::sync::Mutex::new(EngineStatus::Ready)),
        gesture: std::sync::Arc::default(),
    });
    controller.readiness = Readiness::Ready;
    (controller, pill_rx, dir)
}

fn test_controller() -> (Controller, Receiver<PillEvent>, std::path::PathBuf) {
    test_controller_with_audio(1.0)
}

#[test]
fn canned_dictation_records_audio_in_ledger() {
    let (mut controller, _pill, dir) = test_controller();
    let root = dir.join("ledger");
    controller.ledger = crate::ledger::Ledger::start_at(
        root.clone(),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        500,
        Some(dir.join("vocabulary.md")),
        None,
    );
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    let job = match controller.session {
        Session::Transcribing { job, .. } => job,
        _ => panic!("expected transcription"),
    };
    controller.step(Msg::Engine(engine::Event::Done(
        job,
        Ok(engine::Transcription {
            audio: Some(mic::Audio16k::from_samples(vec![0.1; 160])),
            text: Text::parse("hello world"),
            segments: Vec::new(),
        }),
    )));
    let turn = match controller.session {
        Session::Pasting { turn, .. } => turn,
        _ => panic!("expected paste"),
    };
    controller.step(Msg::Paste(turn, paste::Outcome(Ok(paste::Landing::Pasted))));
    controller.ledger.flush();
    let events = crate::ledger::read(&root);
    assert!(
        matches!(&events[0], crate::ledger::Event::Dictated { text, audio: Some(path), .. } if text == "hello world" && root.join(path).exists())
    );
}

#[test]
fn dictation_table_reaches_paste_and_idle() {
    let (mut controller, pill, _) = test_controller();
    controller.step(Msg::MainPressed);
    assert!(matches!(controller.session, Session::Dictating { .. }));
    controller.step(Msg::MainReleased);
    let job = match controller.session {
        Session::Transcribing { job, .. } => job,
        _ => panic!("expected transcription"),
    };
    controller.step(Msg::Engine(engine::Event::Done(
        job,
        Ok(engine::Transcription {
            audio: None,
            text: Text::parse("hello world"),
            segments: Vec::new(),
        }),
    )));
    assert!(matches!(controller.session, Session::Pasting { .. }));
    let turn = match controller.session {
        Session::Pasting { turn, .. } => turn,
        _ => panic!("expected paste"),
    };
    controller.step(Msg::Paste(turn, paste::Outcome(Ok(paste::Landing::Pasted))));
    assert!(matches!(controller.session, Session::Idle));
    assert!(pill.try_iter().any(|event| event == PillEvent::Hide));
}

#[test]
fn nothing_focused_shows_the_words_instead_of_losing_them() {
    let (mut controller, pill, _) = test_controller();
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    let job = match controller.session {
        Session::Transcribing { job, .. } => job,
        _ => panic!("expected transcription"),
    };
    controller.step(Msg::Engine(engine::Event::Done(
        job,
        Ok(engine::Transcription {
            audio: None,
            text: Text::parse("hello world"),
            segments: Vec::new(),
        }),
    )));
    let turn = match controller.session {
        Session::Pasting { turn, .. } => turn,
        _ => panic!("expected paste"),
    };
    controller.step(Msg::Paste(turn, paste::Outcome(Ok(paste::Landing::Held))));
    assert!(matches!(controller.session, Session::Idle));
    // The words reach the pill rather than vanishing with the clipboard, and a
    // dictation carries no capture note, so the card draws the waveform.
    let held = pill
        .try_iter()
        .find_map(|event| match event {
            PillEvent::Held(held) => Some(held),
            _ => None,
        })
        .expect("held dictation should reach the pill");
    assert_eq!(held.text, "hello world");
    assert_eq!(held.note, None);
    assert_eq!(held.clipboard, "hello world");
    assert_eq!(held.recovery, crate::pill::Recovery::AwaitingCopy);
}

#[test]
fn failed_or_timed_out_paste_keeps_the_words_available_to_copy() {
    for error in [Some(paste::Error::Clipboard("unavailable".into())), None] {
        let (mut controller, pill, _dir) = test_controller();
        let turn = Turn(7);
        controller.session = Session::Pasting {
            since: Instant::now() - PASTE_TIMEOUT,
            turn,
            held: crate::pill::Held {
                id: turn.0,
                text: "another take".into(),
                clipboard: "another take".into(),
                ..Default::default()
            },
        };
        if let Some(error) = error {
            controller.step(Msg::Paste(turn, paste::Outcome(Err(error))));
        } else {
            controller.expire();
        }
        assert!(matches!(controller.session, Session::Idle));
        assert!(pill
            .try_iter()
            .any(|event| matches!(event, PillEvent::Recovered(held)
            if held.id == turn.0 && held.clipboard == "another take" && held.recovery == crate::pill::Recovery::AwaitingCopy)));
    }
}

#[test]
fn shots_accumulate_without_interrupting_dictation() {
    let (mut controller, pill, _) = test_controller();
    controller.step(Msg::MainPressed);
    let since = match &controller.session {
        Session::Dictating { since, .. } => *since,
        _ => panic!("expected dictation"),
    };

    controller.step(Msg::ShotTaken(since + Duration::from_millis(400)));
    controller.step(Msg::ShotTaken(since + Duration::from_millis(700)));

    let Session::Dictating { captures, .. } = &controller.session else {
        panic!("a shot interrupted dictation");
    };
    assert_eq!(captures.len(), 2);
    let events = pill.try_iter().collect::<Vec<_>>();
    assert_eq!(
        events
            .iter()
            .filter(|event| **event == PillEvent::Shot)
            .count(),
        2
    );
    assert!(!events.contains(&PillEvent::Show(Activity::Transcribing)));
    controller.step(Msg::Cancel);
}

#[test]
fn capture_edges_recolor_the_live_dictation_pill() {
    let (mut controller, pill, _) = test_controller();
    controller.step(Msg::MainPressed);
    let _ = pill.try_iter().collect::<Vec<_>>();

    controller.step(Msg::CaptureStarted);
    controller.step(Msg::CaptureEnded);

    assert!(matches!(controller.session, Session::Dictating { .. }));
    assert_eq!(
        pill.try_iter().collect::<Vec<_>>(),
        [
            PillEvent::Show(Activity::Recording),
            PillEvent::Show(Activity::Listening)
        ]
    );
    controller.step(Msg::Cancel);
}

#[test]
fn clip_messages_stay_inert_until_step_three() {
    let (mut controller, _, _) = test_controller();
    controller.step(Msg::MainPressed);
    let now = Instant::now();
    controller.step(Msg::ClipStarted(now));
    controller.step(Msg::ClipEnded(now + Duration::from_secs(1)));
    assert!(matches!(controller.session, Session::Dictating { .. }));
    controller.step(Msg::Cancel);
}

#[test]
fn a_grammar_clip_shorter_than_the_pipeline_minimum_degrades_to_a_shot() {
    let (mut controller, pill, _) = test_controller();
    controller.step(Msg::MainPressed);
    let since = match &controller.session {
        Session::Dictating { since, .. } => *since,
        _ => panic!("expected dictation"),
    };
    controller.step(Msg::ClipStarted(since));
    controller.step(Msg::ClipEnded(since + Duration::from_millis(400)));

    let Session::Dictating {
        captures,
        active_clip,
        ..
    } = &controller.session
    else {
        panic!("the degraded shot stopped narration");
    };
    assert!(active_clip.is_none());
    assert!(matches!(
        captures.as_slice(),
        [Capture::Shot { at_ms, .. }] if *at_ms == capture_offset_ms(since, since)
    ));
    assert!(pill.try_iter().any(|event| event == PillEvent::Shot));
    controller.step(Msg::Cancel);
}

#[test]
fn a_clip_uses_the_finger_release_instant_as_its_end() {
    let (mut controller, _, _) = test_controller();
    controller.step(Msg::MainPressed);
    let since = match &controller.session {
        Session::Dictating { since, .. } => *since,
        _ => panic!("expected dictation"),
    };
    let pressed = since + Duration::from_millis(100);
    let released = pressed + Duration::from_millis(900);
    controller.step(Msg::ClipStarted(pressed));
    controller.step(Msg::ClipEnded(released));

    let Session::Dictating { captures, .. } = &controller.session else {
        panic!("ending the clip stopped narration");
    };
    assert!(matches!(
        captures.as_slice(),
        [Capture::Clip {
            start_ms,
            end_ms,
            ..
        }] if *start_ms == capture_offset_ms(since, pressed)
            && *end_ms == capture_offset_ms(since, released)
            && end_ms - start_ms == 900
    ));
    controller.step(Msg::Cancel);
}

#[test]
fn a_silent_shot_session_still_writes_and_pastes_its_folder() {
    let (mut controller, _, _) = test_controller_with_audio(0.4);
    controller.step(Msg::MainPressed);
    let since = match &controller.session {
        Session::Dictating { since, .. } => *since,
        _ => panic!("expected dictation"),
    };
    controller.step(Msg::ShotTaken(since + Duration::from_millis(50)));
    let session_dir = match &controller.session {
        Session::Dictating {
            capture_dir: Some(dir),
            ..
        } => dir.clone(),
        _ => panic!("expected a captured shot"),
    };
    controller.step(Msg::MainReleased);
    let job = match controller.session {
        Session::TranscribingTake { job, .. } => job,
        _ => panic!("a captured session must survive the short-audio guard"),
    };
    controller.step(Msg::Engine(engine::Event::Done(
        job,
        Ok(engine::Transcription::empty()),
    )));

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "shot package never finished");
        let Ok(message) = controller.rx.recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        if let Msg::Packaged(turn, result) = message {
            let packaged = result.unwrap();
            assert_eq!(
                packaged.paste,
                format!(
                    "No narration.\n\n1 screenshot: {}",
                    session_dir.join("take.md").display()
                )
            );
            controller.step(Msg::Packaged(turn, Ok(packaged)));
            break;
        }
        controller.step(message);
    }

    assert!(matches!(controller.session, Session::Pasting { .. }));
    assert!(session_dir.join("shots/001.png").is_file());
    assert!(session_dir.join("transcript.json").is_file());
    assert!(session_dir.join("take.md").is_file());
    let transcript: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(session_dir.join("transcript.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(transcript["captures"][0]["atMs"], 350);
    assert!(!std::fs::read_dir(session_dir)
        .unwrap()
        .flatten()
        .any(|entry| entry.path().extension().is_some_and(|ext| ext == "mov")));
}

#[test]
fn zero_capture_release_uses_the_unchanged_dictation_path() {
    let (mut controller, _, dir) = test_controller();
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    let job = match controller.session {
        Session::Transcribing { job, .. } => job,
        _ => panic!("zero captures must use plain transcription"),
    };
    controller.step(Msg::Engine(engine::Event::Done(
        job,
        Ok(engine::Transcription {
            audio: None,
            text: Text::parse("hello world"),
            segments: Vec::new(),
        }),
    )));
    assert_eq!(
        controller.paste.last_text().as_deref(),
        Some("hello world ")
    );
    assert!(matches!(controller.session, Session::Pasting { .. }));
    assert!(!std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .any(|entry| entry.path().is_dir()));
}

#[test]
fn shot_to_sentence_offset_includes_mic_preroll() {
    let dir = temp_dir();
    let session_dir = dir.join("session");
    let shot_path = session_dir.join("shots/001.png");
    std::fs::create_dir_all(shot_path.parent().unwrap()).unwrap();
    std::fs::write(&shot_path, b"screenshot").unwrap();
    let since = Instant::now();
    let at_ms = capture_offset_ms(since, since + Duration::from_millis(500));
    let preroll_ms = u64::try_from(mic::PREROLL.as_millis()).unwrap();
    assert_eq!(at_ms, 500 + preroll_ms);
    assert_eq!(
        capture_offset_ms(since, since - Duration::from_millis(100)),
        preroll_ms - 100
    );

    let transcription = engine::Transcription {
        audio: None,
        text: Text::parse("First sentence. Second sentence."),
        segments: vec![
            engine::Segment {
                start_ms: 0,
                end_ms: 700,
                text: "First sentence.".to_owned(),
            },
            engine::Segment {
                start_ms: 700,
                end_ms: 1_200,
                text: "Second sentence.".to_owned(),
            },
        ],
    };
    let packaged = clip::package_session(
        &session_dir,
        1_200,
        &transcription,
        &[clip::SessionCapture::Shot(clip::Shot {
            at_ms,
            path: shot_path,
        })],
    )
    .unwrap();
    let markdown = std::fs::read_to_string(packaged.markdown).unwrap();
    let first = markdown.find("First sentence.").unwrap();
    let second = markdown.find("Second sentence.").unwrap();
    let shot = markdown.find("shots/001.png").unwrap();
    assert!(
        first < second && second < shot,
        "the shot belongs to the second sentence"
    );
    let json = std::fs::read_to_string(session_dir.join("transcript.json")).unwrap();
    assert!(json.contains("\"atMs\": 800"));
}

#[test]
fn ignored_and_notice_cells_are_table_driven() {
    type TableCase = (&'static str, fn(&mut Controller), fn() -> Msg, &'static str);
    let cases: &[TableCase] = &[
        ("idle release", |_| {}, || Msg::MainReleased, "Idle"),
        ("idle cancel", |_| {}, || Msg::Cancel, "Idle"),
        (
            "dictating repeat",
            |controller| controller.step(Msg::MainPressed),
            || Msg::MainPressed,
            "Dictating",
        ),
    ];
    for (name, prepare, message, expected) in cases {
        let (mut controller, _, _) = test_controller();
        prepare(&mut controller);
        controller.step(message());
        assert_eq!(session_label(&controller.session), *expected, "{name}");
    }
}

#[test]
fn stale_job_is_ignored_and_cancel_drains_dictation() {
    let (mut controller, _, _) = test_controller();
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    let stale = controller
        .engine
        .submit(crate::mic::Audio16k::silence(0.3))
        .unwrap();
    controller.step(Msg::Engine(engine::Event::Done(
        stale,
        Ok(engine::Transcription::empty()),
    )));
    assert!(matches!(controller.session, Session::Transcribing { .. }));

    let (mut controller, _, _) = test_controller();
    controller.step(Msg::MainPressed);
    controller.step(Msg::Cancel);
    assert!(matches!(controller.session, Session::Idle));
}

#[test]
fn only_the_live_take_previews_reach_the_pill() {
    let (mut controller, pill, _) = test_controller();
    controller.step(Msg::MainPressed);
    let live = controller.utterance;
    controller.step(Msg::Engine(engine::Event::Preview(
        live - 1,
        "cancelled take".to_owned(),
    )));
    controller.step(Msg::Engine(engine::Event::Preview(
        live,
        "hello".to_owned(),
    )));
    controller.step(Msg::MainReleased);
    controller.step(Msg::Engine(engine::Event::Preview(live, "late".to_owned())));
    let previews: Vec<_> = pill
        .try_iter()
        .filter_map(|event| match event {
            PillEvent::Preview(text) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(previews, ["hello"]);
}

#[test]
fn tap_guard_finishes_nothing_heard() {
    let (mut controller, pill, _) = test_controller_with_fixture(0.4, 0);
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    assert!(matches!(controller.session, Session::Idle));
    assert!(pill
        .try_iter()
        .any(|event| event == PillEvent::Finish(Notice::NothingHeard)));
}

#[test]
fn silent_capture_finishes_mic_silent_and_drops_the_mic() {
    let (mut controller, pill, _) = test_controller_with_fixture(1.0, 0);
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    assert!(matches!(controller.session, Session::Idle));
    assert!(pill
        .try_iter()
        .any(|event| event == PillEvent::Finish(Notice::MicSilent)));
    assert!(
        controller.mic.is_none(),
        "a stream that carried nothing is dropped so the next press reopens it"
    );
}

#[test]
fn stale_stream_with_empty_audio_reports_mic_unavailable() {
    let notice =
        incomplete_dictation_notice(0, &mic::Audio16k::from_samples(Vec::new()), false, false);
    assert_eq!(
        notice,
        Some(Notice::MicUnavailable("audio stream stopped".to_owned()))
    );
}

fn held_texts(pill: &Receiver<PillEvent>) -> Vec<String> {
    pill.try_iter()
        .filter_map(|event| match event {
            PillEvent::Held(held) | PillEvent::Recovered(held) => Some(held.text),
            _ => None,
        })
        .collect()
}

#[test]
fn a_timeout_saves_the_take_and_shows_its_words_when_they_arrive() {
    let (mut controller, pill, dir) = test_controller();
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    let job = match controller.session {
        Session::Transcribing { job, .. } => job,
        _ => panic!("expected transcription"),
    };
    controller.expire();
    assert!(matches!(controller.session, Session::Idle));
    assert!(pill
        .try_iter()
        .any(|event| event == PillEvent::Finish(Notice::Saved)));
    let saved = controller.saved.list();
    assert_eq!(saved.len(), 1, "the audio waits on disk");
    assert!(
        mic::Audio16k::from_wav(&saved[0]).unwrap().seconds() > 0.5,
        "the whole utterance is saved, not an empty tail"
    );

    // The next take goes ahead while the engine catches up.
    controller.step(Msg::MainPressed);
    assert!(matches!(controller.session, Session::Dictating { .. }));
    controller.step(Msg::Engine(engine::Event::Done(
        job,
        Ok(engine::Transcription {
            audio: None,
            text: Text::parse("late words"),
            segments: Vec::new(),
        }),
    )));
    assert_eq!(held_texts(&pill), ["late words"]);
    assert!(matches!(controller.session, Session::Dictating { .. }));
    assert_eq!(
        controller.saved.list(),
        saved,
        "the other take cannot acknowledge these words"
    );
    assert!(controller.late.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_failed_late_job_keeps_its_audio_and_a_retry_delivers_it() {
    let (mut controller, pill, dir) = test_controller();
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    let job = match controller.session {
        Session::Transcribing { job, .. } => job,
        _ => panic!("expected transcription"),
    };
    controller.expire();
    controller.step(Msg::Engine(engine::Event::Done(
        job,
        Err(EngineError::Inference("overloaded".to_owned())),
    )));
    assert_eq!(controller.saved.list().len(), 1, "kept for a retry");

    controller.step(Msg::RetrySaved);
    let retry = match controller.late.as_slice() {
        [LateJob {
            job, path: Some(_), ..
        }] => *job,
        other => panic!("expected one retry, got {}", other.len()),
    };
    // A second pick while it runs does not queue the same audio twice.
    controller.step(Msg::RetrySaved);
    assert_eq!(controller.late.len(), 1);

    controller.step(Msg::Engine(engine::Event::Done(
        retry,
        Ok(engine::Transcription {
            audio: None,
            text: Text::parse("hello world"),
            segments: Vec::new(),
        }),
    )));
    assert_eq!(held_texts(&pill), ["hello world"]);
    assert_eq!(
        controller.saved.list().len(),
        1,
        "queued for Copy, still recoverable after restart"
    );
    controller.step(Msg::RetrySaved);
    assert!(
        controller.late.is_empty(),
        "the pill already owns this result"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn timeout_reports_an_unwritable_retry_folder_and_keeps_the_live_job() {
    let (mut controller, pill, dir) = test_controller();
    std::fs::write(dir.join("saved"), b"not a directory").unwrap();
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    controller.expire();
    assert!(pill
        .try_iter()
        .any(|event| event == PillEvent::Finish(Notice::SaveFailed)));
    assert!(matches!(
        controller.late.as_slice(),
        [LateJob { path: None, .. }]
    ));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_take_that_times_out_is_packaged_instead_of_deleted() {
    let (mut controller, _, dir) = test_controller();
    controller.step(Msg::MainPressed);
    controller.step(Msg::ShotTaken(Instant::now()));
    controller.step(Msg::MainReleased);
    assert!(matches!(
        controller.session,
        Session::TranscribingTake { .. }
    ));
    controller.expire();
    assert!(matches!(controller.session, Session::PackagingTake { .. }));
    assert_eq!(controller.saved.list().len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn queued_completion_wins_its_deadline_and_new_traffic_cannot_starve_expiry() {
    let (mut controller, pill, _dir) = test_controller();
    while let Ok(msg) = controller.rx.try_recv() {
        controller.step(msg)
    }
    let turn = Turn(10);
    let expired = Instant::now() - PASTE_TIMEOUT;
    let waiting = || Session::Pasting {
        turn,
        since: expired,
        held: Default::default(),
    };
    controller.session = waiting();
    controller.tx.send(Msg::TriggerReady).unwrap();
    controller
        .tx
        .send(Msg::Paste(turn, paste::Outcome(Ok(paste::Landing::Pasted))))
        .unwrap();
    for _ in 0..3 {
        let msg = controller.receive_message().unwrap();
        controller.step(msg);
    }
    assert!(matches!(controller.session, Session::Idle));
    assert!(!pill
        .try_iter()
        .any(|event| event == PillEvent::Finish(Notice::TimedOut("Paste"))));
    controller.session = waiting();
    controller.tx.send(Msg::TriggerReady).unwrap();
    let first = controller.receive_message().unwrap();
    controller.step(first);
    controller.tx.send(Msg::TriggerReady).unwrap();
    let next = controller.receive_message().unwrap();
    controller.step(next);
    assert!(matches!(controller.session, Session::Idle));
    assert!(pill
        .try_iter()
        .any(|event| event == PillEvent::Finish(Notice::TimedOut("Paste"))));
}

#[test]
fn trail_uses_stable_labels() {
    let path = temp_dir().join("trail.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap();
    let mut trail = Trail(Some(file));
    trail.record("Idle", "MainPressed", "Dictating");
    let line = std::fs::read_to_string(path).unwrap();
    assert!(line.ends_with("\tIdle\tMainPressed\tDictating\n"));
}

#[test]
fn video_lock_keeps_active_clip_and_shows_recording_locked() {
    let (mut controller, pill, dir) = test_controller();
    controller.step(Msg::MainPressed);
    controller.step(Msg::ClipStarted(Instant::now()));
    controller.step(Msg::VideoLocked);
    assert!(matches!(
        controller.session,
        Session::Dictating {
            active_clip: Some(_),
            ..
        }
    ));
    assert!(pill
        .try_iter()
        .any(|event| matches!(event, PillEvent::Show(Activity::RecordingLocked))));
    controller.step(Msg::Cancel);
    assert!(matches!(controller.session, Session::Idle));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn rejected_start_and_missed_release_request_decoder_reset() {
    let (mut controller, _, dir) = test_controller();
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    controller.step(Msg::MainPressed);
    assert!(
        controller.gesture.take_unlock(),
        "busy controller rejects the decoder's new take"
    );
    controller.step(Msg::Cancel);
    controller.step(Msg::MainPressed);
    controller.expire();
    assert!(
        controller.gesture.take_unlock(),
        "watchdog release also resets the held gesture"
    );
    let _ = std::fs::remove_dir_all(dir);
}
#[test]
fn stray_single_letters_are_not_dictations() {
    assert!(super::stray_letter("A."));
    assert!(super::stray_letter("h"));
    assert!(!super::stray_letter("Yes."));
    assert!(!super::stray_letter("OK"));
    assert!(!super::stray_letter("I think"));
}

#[test]
fn stray_letter_skips_paste_and_ledger() {
    let (mut controller, pill, dir) = test_controller();
    let root = dir.join("ledger");
    controller.ledger = crate::ledger::Ledger::start_at(
        root.clone(),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        500,
        Some(dir.join("vocabulary.md")),
        None,
    );
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    let job = match controller.session {
        Session::Transcribing { job, .. } => job,
        _ => panic!("expected transcription"),
    };
    controller.step(Msg::Engine(engine::Event::Done(
        job,
        Ok(engine::Transcription {
            audio: Some(mic::Audio16k::silence(0.1)),
            text: Text::parse("A."),
            segments: Vec::new(),
        }),
    )));
    assert!(matches!(controller.session, Session::Idle));
    assert!(pill
        .try_iter()
        .any(|event| event == PillEvent::Finish(Notice::NothingHeard)));
    controller.ledger.flush();
    assert!(crate::ledger::read(&root).is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_dictation_that_comes_back_empty_keeps_its_audio() {
    let (mut controller, pill, dir) = test_controller();
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    let job = match controller.session {
        Session::Transcribing { job, .. } => job,
        _ => panic!("expected transcription"),
    };
    controller.step(Msg::Engine(engine::Event::Done(
        job,
        Ok(engine::Transcription::empty()),
    )));
    assert!(pill
        .try_iter()
        .any(|event| event == PillEvent::Finish(Notice::NothingHeard)));
    let kept = controller.empties.list();
    assert_eq!(kept.len(), 1);
    assert!(mic::Audio16k::from_wav(&kept[0]).unwrap().seconds() > 0.5);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_model_arriving_is_announced_only_to_someone_who_waited_for_it() {
    let loading = || {
        Readiness::Loading(engine::Progress {
            phase: engine::Phase::Warming,
            done: 0,
            total: Some(1),
        })
    };
    let (mut controller, pill, _dir) = test_controller();

    controller.readiness = loading();
    controller.step(Msg::Engine(engine::Event::Ready(Ok(()))));
    assert_eq!(pill.try_iter().last(), Some(PillEvent::Hide));

    controller.readiness = loading();
    controller.step(Msg::MainPressed);
    controller.step(Msg::Engine(engine::Event::Ready(Ok(()))));
    assert_eq!(
        pill.try_iter().last(),
        Some(PillEvent::Finish(Notice::Ready))
    );
}

fn race_dictation(controller: &mut Controller) -> (JobId, Instant) {
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    let Session::Transcribing {
        job, since, race, ..
    } = &mut controller.session
    else {
        panic!("expected transcription");
    };
    *race = Race::Both;
    (*job, *since)
}

fn cloud_reply(utterance: u64, outcome: cloud::Outcome) -> Msg {
    Msg::Cloud(
        utterance,
        cloud::Report {
            outcome,
            open_ms: Some(5),
            ready_ms: Some(10),
            reply_ms: Some(20),
        },
    )
}

fn local_words(job: JobId) -> Msg {
    Msg::Engine(engine::Event::Done(
        job,
        Ok(engine::Transcription {
            audio: None,
            text: Text::parse("Drelvok."),
            segments: Vec::new(),
        }),
    ))
}

#[test]
fn cloud_text_pastes_first_and_late_local_job_is_ignored() {
    let (mut controller, _, dir) = test_controller();
    let root = dir.join("ledger");
    let trail_path = dir.join("trail.tsv");
    controller.trail = Trail(Some(std::fs::File::create(&trail_path).unwrap()));
    controller.ledger = crate::ledger::Ledger::start_at(
        root.clone(),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        500,
        Some(dir.join("vocabulary.md")),
        None,
    );
    let (job, _) = race_dictation(&mut controller);
    controller.step(cloud_reply(
        controller.utterance,
        cloud::Outcome::Text(Text::parse("Zulvek.").unwrap()),
    ));
    controller.step(local_words(job));
    let Session::Pasting { turn, held, .. } = &controller.session else {
        panic!("expected paste");
    };
    assert_eq!(held.text, "Zulvek.");
    controller.step(Msg::Paste(
        *turn,
        paste::Outcome(Ok(paste::Landing::Pasted)),
    ));
    let (next_job, _) = race_dictation(&mut controller);
    assert_ne!(job, next_job);
    controller.step(local_words(job));
    assert!(matches!(
        controller.session,
        Session::Transcribing {
            race: Race::Both,
            ..
        }
    ));
    assert!(controller.late.is_empty());
    controller.step(Msg::Cancel);
    controller.ledger.flush();
    let events = crate::ledger::read(&root);
    assert!(
        matches!(&events[..], [crate::ledger::Event::Dictated { text, audio: Some(path), .. }, ..]
        if text == "Zulvek." && mic::Audio16k::from_wav(&root.join(path)).unwrap().seconds() > 0.5)
    );
    let trail = std::fs::read_to_string(trail_path).unwrap();
    assert!(trail.contains(
        "Transcribing\tCloud\tTranscribing\toutcome=text open_ms=5 ready_ms=10 reply_ms=20\n"
    ));
    assert!(trail.contains("Transcribing\tCloud\tPasting\n"));
    assert!(trail.contains("engine=cloud wait_ms="));
    assert!(!trail.contains("Zulvek"));
    assert!(!trail.contains("Drelvok"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cloud_miss_and_stray_letter_let_local_paste_without_waiting() {
    for outcome in [
        cloud::Outcome::Missed(cloud::Miss::NotReady),
        cloud::Outcome::Text(Text::parse("z").unwrap()),
    ] {
        let (mut controller, _, dir) = test_controller();
        let (job, since) = race_dictation(&mut controller);
        controller.step(cloud_reply(controller.utterance, outcome));
        assert!(matches!(
            controller.session,
            Session::Transcribing {
                race: Race::LocalOnly,
                ..
            }
        ));
        assert_eq!(controller.deadline(), Some(since + TRANSCRIBE_TIMEOUT));
        controller.step(local_words(job));
        assert!(
            matches!(&controller.session, Session::Pasting { held, .. } if held.text == "Drelvok.")
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn local_words_wait_for_cloud_text_miss_or_budget() {
    for outcome in [
        Some(cloud::Outcome::Text(Text::parse("Zulvek.").unwrap())),
        Some(cloud::Outcome::Missed(cloud::Miss::Empty)),
        None,
    ] {
        let (mut controller, _, dir) = test_controller();
        let (job, since) = race_dictation(&mut controller);
        controller.step(local_words(job));
        assert!(matches!(
            controller.session,
            Session::Transcribing {
                race: Race::Holding(_),
                ..
            }
        ));
        assert_eq!(controller.deadline(), Some(since + CLOUD_BUDGET));
        let words = if matches!(outcome, Some(cloud::Outcome::Text(_))) {
            "Zulvek."
        } else {
            "Drelvok."
        };
        if let Some(outcome) = outcome {
            controller.step(cloud_reply(controller.utterance, outcome));
        } else {
            controller.step(Msg::Deadline(since + CLOUD_BUDGET));
        }
        assert!(matches!(&controller.session, Session::Pasting { held, .. } if held.text == words));
        assert!(controller.late.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn local_words_at_budget_paste_without_waiting() {
    let (mut controller, _, dir) = test_controller();
    let (job, _) = race_dictation(&mut controller);
    if let Session::Transcribing { since, .. } = &mut controller.session {
        *since = Instant::now() - CLOUD_BUDGET;
    }
    controller.step(local_words(job));
    assert!(
        matches!(&controller.session, Session::Pasting { held, .. } if held.text == "Drelvok.")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn transcribe_timeout_still_saves_the_audio_with_or_without_cloud() {
    for cloud_missed in [false, true] {
        let (mut controller, pill, dir) = test_controller();
        let (_, since) = race_dictation(&mut controller);
        if cloud_missed {
            controller.step(cloud_reply(
                controller.utterance,
                cloud::Outcome::Missed(cloud::Miss::Timeout),
            ));
        }
        let deadline = since + TRANSCRIBE_TIMEOUT;
        assert_eq!(controller.deadline(), Some(deadline));
        controller.step(Msg::Deadline(deadline));
        assert!(matches!(controller.session, Session::Idle));
        assert!(pill
            .try_iter()
            .any(|event| event == PillEvent::Finish(Notice::Saved)));
        assert_eq!(controller.saved.list().len(), 1);
        assert_eq!(controller.late.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn stale_cloud_text_and_cancel_while_holding_do_not_paste() {
    let (mut controller, pill, dir) = test_controller();
    let (job, since) = race_dictation(&mut controller);
    controller.step(cloud_reply(
        controller.utterance.wrapping_sub(1),
        cloud::Outcome::Text(Text::parse("Zulvek.").unwrap()),
    ));
    assert!(matches!(
        controller.session,
        Session::Transcribing {
            race: Race::Both,
            ..
        }
    ));
    controller.step(local_words(job));
    assert!(matches!(
        controller.session,
        Session::Transcribing {
            race: Race::Holding(_),
            ..
        }
    ));
    controller.step(Msg::Cancel);
    controller.step(cloud_reply(
        controller.utterance,
        cloud::Outcome::Text(Text::parse("Zulvek.").unwrap()),
    ));
    controller.step(Msg::Deadline(since + CLOUD_BUDGET));
    assert!(matches!(controller.session, Session::Idle));
    assert!(pill
        .try_iter()
        .any(|event| event == PillEvent::Finish(Notice::Cancelled)));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cloud_off_does_not_hold_local_words_even_before_its_report() {
    let (mut controller, _, dir) = test_controller();
    controller.step(Msg::MainPressed);
    controller.step(Msg::MainReleased);
    let Session::Transcribing {
        job,
        race: Race::LocalOnly,
        ..
    } = controller.session
    else {
        panic!("expected local transcription");
    };
    controller.step(local_words(job));
    assert!(
        matches!(&controller.session, Session::Pasting { held, .. } if held.text == "Drelvok.")
    );
    let _ = std::fs::remove_dir_all(dir);
}
