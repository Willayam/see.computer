use super::*;
use std::net::TcpListener;
use std::thread::{self, JoinHandle};

type Server = WebSocket<TcpStream>;

// tungstenite's handshake callback fixes the closure's error type.
#[allow(clippy::result_large_err)]
fn server(run: impl FnOnce(Server) + Send + 'static) -> (Cloud, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cloud = Cloud {
        enabled: Arc::new(AtomicBool::new(true)),
        vocabulary: PathBuf::new(),
        endpoint: format!("ws://{}/v3/ws", listener.local_addr().unwrap()).into(),
        key: Arc::new(OnceLock::from(Some("synthetic".into()))),
    };
    let worker = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let socket = tungstenite::accept_hdr(
            tcp,
            |request: &tungstenite::handshake::server::Request, response| {
                assert!(request.headers().contains_key("authorization"));
                assert_eq!(
                    request.uri().path_and_query().unwrap().as_str(),
                    "/v3/ws?speech_model=assemblyai-stt-3-7-realtime-agent&sample_rate=16000&encoding=pcm_s16le&mode=manual&include_partial_turns=true",
                );
                Ok(response)
            },
        )
        .unwrap();
        run(socket);
    });
    (cloud, worker)
}

fn send(socket: &mut Server, event: serde_json::Value) {
    socket
        .send(Message::Text(event.to_string().into()))
        .unwrap();
}

fn send_turn(socket: &mut Server, order: u64, text: &str, formatted: bool) {
    send(
        socket,
        serde_json::json!({
            "type": "Turn", "turn_order": order, "transcript": text,
            "end_of_turn": true, "turn_is_formatted": formatted,
        }),
    );
}

fn expect(socket: &mut Server, kind: &str) {
    let event: serde_json::Value =
        serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(event["type"], kind);
}

fn terminated(socket: &mut Server) {
    expect(socket, "Terminate");
    let _ = socket.send(Message::Text(r#"{"type":"Termination"}"#.into()));
    assert!(matches!(socket.read(), Ok(Message::Close(_))));
}

fn begin(cloud: &Cloud) -> (Stream, Receiver<(u64, Report)>) {
    let (tx, rx) = mpsc::channel();
    (cloud.begin(1, tx), rx)
}

fn report(rx: Receiver<(u64, Report)>) -> Report {
    let (utterance, report) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(utterance, 1);
    assert!(rx.try_recv().is_err());
    report
}

fn wait_for(stream: &Stream, condition: impl Fn(&Status) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition(&lock(&stream.status)) {
        assert!(Instant::now() < deadline);
        thread::sleep(POLL);
    }
}

fn ready(stream: &Stream) {
    wait_for(stream, |status| status.ready_ms.is_some());
}

#[test]
fn ready_stream_sends_pcm_tail_and_force_in_order() {
    let (mut cloud, worker) = server(|mut socket| {
        send(&mut socket, serde_json::json!({"type": "Begin"}));
        for sample in [1024_i16, -2048] {
            let frame = socket.read().unwrap().into_data();
            assert_eq!(frame.as_ref(), sample.to_le_bytes().repeat(MIN_FRAME));
        }
        let tail = socket.read().unwrap().into_data();
        assert_eq!(&tail[..2], &256_i16.to_le_bytes());
        assert!(tail[2..].iter().all(|&byte| byte == 0));
        assert_eq!(tail.len(), MIN_FRAME * 2);
        expect(&mut socket, "ForceEndpoint");
        send_turn(&mut socket, 0, "zulvex", false);
        send_turn(&mut socket, 0, "Zulvek", true);
        terminated(&mut socket);
    });
    let dir = tempfile::tempdir().unwrap();
    cloud.vocabulary = dir.path().join("vocabulary.md");
    std::fs::write(&cloud.vocabulary, "- zulvek -> Zylvok\n").unwrap();
    let (stream, rx) = begin(&cloud);
    stream.feed(&Audio16k::from_samples(vec![1024.0 / 32768.0; MIN_FRAME]));
    ready(&stream);
    stream.feed(&Audio16k::from_samples(vec![-2048.0 / 32768.0; MIN_FRAME]));
    wait_for(&stream, |status| status.pending == 0);
    stream.finish(&Audio16k::from_samples(vec![256.0 / 32768.0]));
    let report = report(rx);
    assert!(matches!(&report.outcome, Outcome::Text(text) if text.as_str() == "Zylvok"));
    assert!(report.open_ms <= report.ready_ms);
    assert!(report.reply_ms.is_some());
    assert_eq!(report.outcome.label(), "text");
    assert!(report.timings().contains("reply_ms="));
    worker.join().unwrap();
}

#[test]
fn cloud_tidies_speech_before_applying_vocabulary() {
    let (mut cloud, worker) = server(|mut socket| {
        send(&mut socket, serde_json::json!({"type": "Begin"}));
        expect(&mut socket, "ForceEndpoint");
        send_turn(
            &mut socket,
            0,
            "Um, give zul uh vek ahh twenty percent.",
            true,
        );
        terminated(&mut socket);
    });
    let dir = tempfile::tempdir().unwrap();
    cloud.vocabulary = dir.path().join("vocabulary.md");
    std::fs::write(&cloud.vocabulary, "- zul vek -> Zylvok\n").unwrap();
    let (stream, rx) = begin(&cloud);
    ready(&stream);
    stream.finish(&Audio16k::silence(0.0));
    assert!(
        matches!(report(rx).outcome, Outcome::Text(text) if text.as_str() == "Give Zylvok 20%.")
    );
    worker.join().unwrap();
}

#[test]
fn hesitation_alone_does_not_win_the_race() {
    let (cloud, worker) = server(|mut socket| {
        send(&mut socket, serde_json::json!({"type": "Begin"}));
        expect(&mut socket, "ForceEndpoint");
        send_turn(&mut socket, 0, "Um, uh. Ah.", true);
        terminated(&mut socket);
    });
    let (stream, rx) = begin(&cloud);
    ready(&stream);
    stream.finish(&Audio16k::silence(0.0));
    assert!(matches!(report(rx).outcome, Outcome::Missed(Miss::Empty)));
    worker.join().unwrap();
}

#[test]
fn final_turns_join_by_order_through_the_first_forced_final() {
    let (sent, turns) = mpsc::channel();
    let (cloud, worker) = server(move |mut socket| {
        send(&mut socket, serde_json::json!({"type": "Begin"}));
        send_turn(&mut socket, 1, "vornel", true);
        send_turn(&mut socket, 0, "zevran", true);
        socket.send(Message::Ping(vec![1].into())).unwrap();
        assert!(matches!(socket.read().unwrap(), Message::Pong(_)));
        sent.send(()).unwrap();
        expect(&mut socket, "ForceEndpoint");
        send_turn(&mut socket, 2, "", true);
        terminated(&mut socket);
    });
    let (stream, rx) = begin(&cloud);
    turns.recv_timeout(Duration::from_secs(5)).unwrap();
    stream.finish(&Audio16k::silence(0.0));
    assert!(matches!(report(rx).outcome, Outcome::Text(text) if text.as_str() == "zevran vornel"));
    worker.join().unwrap();
}

fn server_frames(events: &[serde_json::Value]) -> Vec<u8> {
    use tungstenite::protocol::frame::{
        coding::{Data, OpCode},
        Frame,
    };
    let mut bytes = Vec::new();
    for event in events {
        Frame::message(event.to_string(), OpCode::Data(Data::Text), true)
            .format(&mut bytes)
            .unwrap();
    }
    bytes
}

#[test]
fn a_turn_waiting_at_key_up_is_not_mistaken_for_the_last_turn() {
    use tungstenite::protocol::Role;
    let (cloud, worker) = server(|mut socket| {
        expect(&mut socket, "ForceEndpoint");
        send_turn(&mut socket, 1, "the project.", true);
        assert!(matches!(socket.read(), Ok(Message::Close(_))));
    });
    let now = Instant::now();
    let status = Mutex::new(Status::default());
    let socket = cloud.connect("synthetic", now + STARTUP, &status).unwrap();
    // Queue the final in the client's buffer, not merely the server's
    // send buffer. Release and the earlier final are now both ready.
    let frames = server_frames(&[
        serde_json::json!({"type":"Begin"}),
        serde_json::json!({"type":"Turn", "turn_order":0, "end_of_turn":true,
            "turn_is_formatted":true, "transcript":"Open"}),
    ]);
    let mut socket =
        WebSocket::from_partially_read(socket.into_inner(), frames, Role::Client, None);
    let (tx, rx) = mpsc::channel();
    tx.send(Command::Finish(Audio16k::silence(0.0), now))
        .unwrap();
    assert_eq!(
        converse(&mut socket, now, &rx, &status).unwrap(),
        "Open the project."
    );
    socket.close(None).unwrap();
    worker.join().unwrap();
}

#[test]
fn reads_finals_that_arrive_together_after_release() {
    use std::io::Write;
    let (cloud, worker) = server(|mut socket| {
        send(&mut socket, serde_json::json!({"type":"Begin"}));
        expect(&mut socket, "ForceEndpoint");
        let frames = server_frames(&[
            serde_json::json!({"type":"Turn", "turn_order":0, "end_of_turn":true,
                "turn_is_formatted":true, "transcript":"Um, open the"}),
            serde_json::json!({"type":"Turn", "turn_order":1, "end_of_turn":true,
                "turn_is_formatted":true, "transcript":"the project."}),
        ]);
        socket.get_mut().write_all(&frames).unwrap();
        terminated(&mut socket);
    });
    let (stream, rx) = begin(&cloud);
    ready(&stream);
    stream.finish(&Audio16k::silence(0.0));
    assert!(
        matches!(report(rx).outcome, Outcome::Text(text) if text.as_str() == "Open the project.")
    );
    worker.join().unwrap();
}

#[test]
fn waits_for_the_announced_last_turn_when_a_previous_final_is_late() {
    let (cloud, worker) = server(|mut socket| {
        send(&mut socket, serde_json::json!({"type":"Begin"}));
        send(
            &mut socket,
            serde_json::json!({
                "type": "Turn", "turn_order": 1, "end_of_turn": false,
                "turn_is_formatted": true, "transcript": "part"
            }),
        );
        expect(&mut socket, "ForceEndpoint");
        send_turn(&mut socket, 0, "Um, open", true);
        send_turn(&mut socket, 1, "the file.", true);
        terminated(&mut socket);
    });
    let (stream, rx) = begin(&cloud);
    ready(&stream);
    stream.finish(&Audio16k::silence(0.0));
    assert!(matches!(report(rx).outcome, Outcome::Text(text) if text.as_str() == "Open the file."));
    worker.join().unwrap();
}

#[test]
fn a_late_formatting_update_does_not_swallow_the_next_turn() {
    let (sent, ended) = mpsc::channel();
    let (cloud, worker) = server(move |mut socket| {
        send(&mut socket, serde_json::json!({"type":"Begin"}));
        send_turn(&mut socket, 0, "first", false);
        // The pong confirms the client has read the turn before key-up.
        socket.send(Message::Ping(vec![1].into())).unwrap();
        assert!(matches!(socket.read().unwrap(), Message::Pong(_)));
        sent.send(()).unwrap();
        expect(&mut socket, "ForceEndpoint");
        send_turn(&mut socket, 0, "First.", true);
        send_turn(&mut socket, 1, "Um, and the rest.", true);
        terminated(&mut socket);
    });
    let (stream, rx) = begin(&cloud);
    ended.recv_timeout(Duration::from_secs(5)).unwrap();
    stream.finish(&Audio16k::silence(0.0));
    assert!(matches!(report(rx).outcome,
        Outcome::Text(text) if text.as_str() == "First. And the rest."));
    worker.join().unwrap();
}

#[test]
fn finish_before_begin_terminates_without_sending_audio() {
    let (cloud, worker) = server(|mut socket| terminated(&mut socket));
    let (stream, rx) = begin(&cloud);
    wait_for(&stream, |status| status.open_ms.is_some());
    stream.feed(&Audio16k::silence(0.2));
    stream.finish(&Audio16k::silence(0.2));
    assert!(matches!(
        report(rx).outcome,
        Outcome::Missed(Miss::NotReady)
    ));
    worker.join().unwrap();
}

#[test]
fn empty_final_and_missing_final_terminate() {
    for empty in [true, false] {
        let (cloud, worker) = server(move |mut socket| {
            send(&mut socket, serde_json::json!({"type": "Begin"}));
            expect(&mut socket, "ForceEndpoint");
            if empty {
                send_turn(&mut socket, 0, "", true);
            }
            terminated(&mut socket);
        });
        let (stream, rx) = begin(&cloud);
        ready(&stream);
        stream.finish(&Audio16k::silence(0.0));
        assert!(matches!(
            (empty, report(rx).outcome),
            (true, Outcome::Missed(Miss::Empty)) | (false, Outcome::Missed(Miss::Timeout))
        ));
        worker.join().unwrap();
    }
}

#[test]
fn socket_closed_mid_take_is_reported_at_finish() {
    let (cloud, worker) = server(|mut socket| {
        send(&mut socket, serde_json::json!({"type": "Begin"}));
        socket.close(None).unwrap();
    });
    let (stream, rx) = begin(&cloud);
    wait_for(&stream, |status| status.outcome.is_some());
    stream.finish(&Audio16k::silence(0.0));
    assert!(matches!(report(rx).outcome, Outcome::Missed(Miss::Closed)));
    worker.join().unwrap();
}

#[test]
fn drop_terminates_without_reporting() {
    let (cloud, worker) = server(|mut socket| {
        send(&mut socket, serde_json::json!({"type": "Begin"}));
        terminated(&mut socket);
    });
    let (stream, rx) = begin(&cloud);
    ready(&stream);
    drop(stream);
    worker.join().unwrap();
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

#[test]
fn off_and_cached_missing_key_return_without_a_worker() {
    let cloud = Cloud::off();
    for enabled in [false, true] {
        cloud.enabled.store(enabled, Ordering::Relaxed);
        if enabled {
            cloud.key.set(None).unwrap();
        }
        let (stream, rx) = begin(&cloud);
        assert!(stream.tx.is_none());
        stream.finish(&Audio16k::silence(0.0));
        assert!(matches!(
            (enabled, report(rx).outcome),
            (false, Outcome::Missed(Miss::Off)) | (true, Outcome::Missed(Miss::NoKey))
        ));
    }
}
