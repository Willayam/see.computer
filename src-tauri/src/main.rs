//! Process entry point and actor wiring.

mod align;
mod boost;
mod cli;
mod clip;
mod cloud;
mod config;
mod context;
mod dictionary;
mod engine;
mod eval;
mod filler;
mod history;
mod hotkeys;
mod learn;
mod ledger;
mod library;
mod meeting;
mod menu;
mod mic;
mod numbers;
mod paste;
mod paths;
mod pill;
mod qos;
mod readback;
mod recents;
mod recorder;
mod repair;
mod rivals;
mod saved;
mod session;
mod settings;
mod setup;
mod shadow;
mod sharing;
mod snapshot;
mod sound;
mod sounds_like;
mod spelling;
mod sync;
mod tally;
mod target;
mod text;
mod timeline;
mod tray;
mod trigger;
mod updater;
mod vocabulary;

fn acquire_single_instance() -> std::fs::File {
    use std::os::fd::AsRawFd;

    if let Err(error) = std::fs::create_dir_all(paths::app_support()) {
        eprintln!("could not create app data directory: {error}");
        std::process::exit(1);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(paths::instance_lock())
        .unwrap_or_else(|error| {
            eprintln!("could not open instance lock: {error}");
            std::process::exit(1);
        });
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return file;
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        eprintln!("see.computer is already running");
        std::process::exit(0);
    }
    eprintln!("could not lock instance file: {error}");
    std::process::exit(1);
}

fn main() {
    if let Some(cmd) = cli::parse(std::env::args().skip(1)) {
        std::process::exit(cli::run(cmd));
    }

    let _instance = acquire_single_instance();
    snapshot::warm_ocr();
    let mic = match std::env::var_os("SEE_COMPUTER_AUDIO_FILE") {
        Some(path) => mic::Source::Replay(path.into()),
        None => mic::Source::Default,
    };
    let (tx, rx) = std::sync::mpsc::channel::<session::Msg>();
    let (pill_tx, pill_rx) = std::sync::mpsc::channel::<pill::PillEvent>();
    let tray_pill_tx = pill_tx.clone();
    let config = config::Config::load();
    let trigger = std::sync::Arc::new(std::sync::Mutex::new(config.trigger));
    let gesture = std::sync::Arc::new(trigger::Gesture::default());
    let history = history::History::start(config.history, Some(pill_tx.clone()));
    let ledger = ledger::Ledger::start(history.enabled_flag(), Some(pill_tx.clone()));
    let readback = readback::Readback::start(ledger.clone());
    let sharing = sharing::Sharing::start(config.sharing);
    let meeting_autostart =
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(config.meeting_autostart));
    let cloud_enabled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(config.cloud));
    let (meetings, meetings_thread) =
        meeting::controller::spawn(pill_tx.clone(), meeting_autostart.clone());
    let (timeline, timeline_thread) = timeline::Timeline::start(config.timeline, tx.clone());
    let updater = updater::Updater::new(tx.clone(), pill_tx.clone());
    let settings = settings::Settings {
        trigger: trigger.clone(),
        pill: pill_tx.clone(),
        history: history.clone(),
        sync: sync::Sync::start(config.sync, history.clone()),
        sharing: sharing.clone(),
        updater: updater.clone(),
        meeting_autostart: meeting_autostart.clone(),
        cloud: cloud_enabled.clone(),
        timeline: timeline.clone(),
    };
    let status = std::sync::Arc::new(std::sync::Mutex::new(session::EngineStatus::Loading {
        phase: engine::Phase::Downloading,
        pct: None,
    }));
    let rivals = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    rivals::spawn(rivals.clone());
    let saved = saved::Saved::at(paths::saved());
    let controller = session::spawn(
        session::Wiring {
            mic,
            engine: engine::Loader::Models(engine::Models::default_root()),
            cloud: cloud::Cloud::new(cloud_enabled.clone(), boost::Lexicon::default_path()),
            recorder: recorder::Recorder::screencapture(paths::documents()),
            paste: paste::Paste::system(ledger.clone(), readback),
            pill: pill_tx,
            trail: session::Trail::from_env(),
            history: history.clone(),
            ledger: ledger.clone(),
            saved: saved.clone(),
            empties: saved::Saved::at(paths::empty_takes()),
            sharing: sharing.clone(),
            timeline: timeline.clone(),
            status: status.clone(),
            gesture: gesture.clone(),
        },
        (tx.clone(), rx),
    );

    let setup_tx = tx.clone();
    let setup_watcher_tx = tx.clone();
    let setup_trigger = trigger.clone();
    let setup_gesture = gesture;
    let setup_history = history;
    let setup_ledger = ledger;
    let setup_status = status;
    let dictionary = dictionary::Dictionary::new(setup_ledger.clone());
    let setup_meetings = meetings.clone();
    let app = tauri::Builder::default()
        .manage(dictionary)
        .plugin(hotkeys::plugin(tx.clone()))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        // One handler for every window: a second invoke_handler call would
        // replace the first.
        .invoke_handler(tauri::generate_handler![
            library::library_words,
            library::library_items,
            library::library_download,
            library::library_copy,
            library::library_reveal,
            library::library_retry,
            library::library_fix,
            dictionary::dictionary_load,
            dictionary::dictionary_stamp,
            dictionary::dictionary_edit,
            dictionary::dictionary_reveal,
            settings::settings_load,
            settings::settings_switch,
            settings::settings_trigger,
            settings::settings_act,
            settings::settings_open,
        ])
        .setup(move |app| {
            library::attach(app.handle());
            tauri::Manager::manage(app, setup_history.clone());
            tauri::Manager::manage(app, setup_ledger.clone());
            tauri::Manager::manage(app, setup_meetings.clone());
            tauri::Manager::manage(app, settings.clone());
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            updater.attach(app.handle());
            let cancel_app = app.handle().clone();
            pill::attach(app.handle(), pill_rx, move |armed| {
                let app = cancel_app.clone();
                let _ =
                    cancel_app.run_on_main_thread(move || hotkeys::set_cancel_armed(&app, armed));
            });
            tray::install(
                app.handle(),
                tray::Wiring {
                    inbox: setup_tx.clone(),
                    pill: tray_pill_tx,
                    settings: settings.clone(),
                    saved,
                    status: setup_status.clone(),
                    meetings: setup_meetings,
                },
            )?;
            setup::install(app.handle(), setup_trigger.clone(), setup_status, setup_tx);
            if let Some(route) = std::env::var_os("SEE_COMPUTER_OPEN_LIBRARY") {
                let route = route.to_string_lossy().into_owned();
                library::show(app.handle(), (!route.is_empty()).then_some(route));
            }
            if std::env::var_os("SEE_COMPUTER_OPEN_SETTINGS").is_some() {
                settings::show(app.handle());
            }
            trigger::spawn_watcher(setup_trigger, setup_watcher_tx, setup_gesture);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("see.computer failed to start");
    let mut controller = Some(controller);
    let mut meetings_thread = Some(meetings_thread);
    let mut timeline_thread = Some(timeline_thread);
    app.run(move |_, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            meetings.quit();
            if let Some(handle) = meetings_thread.take() {
                let _ = handle.join();
            }
            timeline.quit();
            if let Some(handle) = timeline_thread.take() {
                let _ = handle.join();
            }
            let _ = tx.send(session::Msg::Quit);
            if let Some(handle) = controller.take() {
                let _ = handle.join();
            }
        }
    });
}
