//! Every directory the app reads or writes, named once.

use std::path::PathBuf;

/// `~/Library/Application Support/see.computer`.
pub fn app_support() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("see.computer")
}

/// `~/Documents/see.computer`, where recordings, history, and the vocabulary
/// live, unless `SEE_COMPUTER_DOCUMENTS_DIR` names another folder for a check
/// that must not touch the real one.
pub fn documents() -> PathBuf {
    if let Some(path) = std::env::var_os("SEE_COMPUTER_DOCUMENTS_DIR") {
        return PathBuf::from(path);
    }
    dirs::document_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("see.computer")
}

pub fn config() -> PathBuf {
    app_support().join("config.json")
}

pub fn instance_lock() -> PathBuf {
    app_support().join("instance.lock")
}

pub fn models() -> PathBuf {
    std::env::var_os("SEE_COMPUTER_MODELS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| app_support().join("models/parakeet-tdt-0.6b-v3-onnx/int8"))
}

pub fn ledger() -> PathBuf {
    app_support().join("ledger")
}

/// One line per dictation recording what Accessibility said about the frontmost
/// app. Written only while `SEE_COMPUTER_FOCUS_LOG` is set.
pub fn focus_log() -> PathBuf {
    app_support().join("focus-log.tsv")
}

/// One line per meeting transcription step.
pub fn meeting_log() -> PathBuf {
    app_support().join("meeting-log.tsv")
}

/// Audio of dictations still waiting for their words.
pub fn saved() -> PathBuf {
    app_support().join("saved")
}

/// Audio of the latest dictations that came back without words, kept so the
/// cause can be heard.
pub fn empty_takes() -> PathBuf {
    app_support().join("empty-takes")
}

/// Where history goes when macOS denies Documents.
pub fn history_fallback() -> PathBuf {
    app_support().join("history")
}

pub fn shadow() -> PathBuf {
    #[cfg(test)]
    return std::env::temp_dir().join(format!("see-shadow-{}", std::process::id()));
    #[cfg(not(test))]
    std::env::var_os("SEE_COMPUTER_SHADOW_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| app_support().join("shadow"))
}

/// The always-on record. Application Support rather than Documents, because
/// iCloud uploads Documents and this must never leave the Mac by itself.
/// Spotlight skips a folder by its `.noindex` ending.
pub fn timeline() -> PathBuf {
    std::env::var_os("SEE_COMPUTER_TIMELINE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| app_support().join("timeline.noindex"))
}

/// Per-dictation audio duration and word count.
pub fn speed_log() -> PathBuf {
    std::env::var_os("SEE_COMPUTER_SPEED_LOG")
        .map(PathBuf::from)
        .unwrap_or_else(|| app_support().join("speed.tsv"))
}

/// iCloud Drive, or the folder `SEE_COMPUTER_ICLOUD_DIR` names in its place.
/// A check that points the history at a copy gets no drive unless it names
/// one, so a copy is never published over this Mac's real folder.
pub fn icloud_drive() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("SEE_COMPUTER_ICLOUD_DIR") {
        return Some(PathBuf::from(path));
    }
    if ["SEE_COMPUTER_HISTORY_DIR", "SEE_COMPUTER_DOCUMENTS_DIR"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        return None;
    }
    dirs::home_dir().map(|home| home.join("Library/Mobile Documents/com~apple~CloudDocs"))
}

pub fn synced() -> PathBuf {
    app_support().join("synced")
}
