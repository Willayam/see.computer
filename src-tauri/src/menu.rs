//! The rows of the menu-bar panel, and the seam to `native/menu.m`.
//!
//! Rust owns every bit of menu state and rebuilds the whole row list on each
//! open. The panel only draws what it is handed and reports which row was
//! clicked, so there is no second copy of the menu to keep in sync.

use std::ffi::{c_char, c_int, CString};
use std::sync::OnceLock;

#[derive(Debug, PartialEq)]
pub enum Row {
    /// A line that says something and does nothing.
    Hint(String),
    /// An empty `id` is passed to AppKit as null, making the row inert. The
    /// SF Symbol is for rows that report a state; plain actions go without.
    Item {
        id: &'static str,
        label: String,
        symbol: Option<&'static str>,
    },
    /// The newest dictation, several lines of it, with `note` underneath.
    Latest {
        id: &'static str,
        text: String,
        note: String,
    },
    /// One line of an older item, with `note` at the right edge.
    Recent {
        id: &'static str,
        label: String,
        note: String,
        symbol: &'static str,
    },
    /// The last line. `stats` opens `id` and may be empty. `more` is the
    /// actions too rare for a row, each an id and a title, behind one button.
    /// A title without an id is a heading, and `-` without one is a hairline.
    Footer {
        id: &'static str,
        stats: String,
        more: Vec<(&'static str, String)>,
    },
    /// A hairline between logical groups.
    Separator,
}

#[repr(C)]
struct NativeRow {
    id: *const c_char,
    label: *const c_char,
    note: *const c_char,
    symbol: *const c_char,
    kind: c_int,
}

pub fn is_open() -> bool {
    unsafe { see_menu_is_open() != 0 }
}

extern "C" {
    fn see_menu_is_open() -> c_int;
    fn see_menu_toggle(rows: *const NativeRow, count: c_int);
    fn see_menu_hide();
    fn see_menu_update(rows: *const NativeRow, count: c_int);
    fn see_menu_set_callback(pick: extern "C" fn(*const c_char));
}

type Handler = Box<dyn Fn(&str) + Send + Sync>;
static HANDLER: OnceLock<Handler> = OnceLock::new();

extern "C" fn picked(id: *const c_char) {
    let Some(handler) = HANDLER.get() else {
        return;
    };
    let Ok(id) = (unsafe { std::ffi::CStr::from_ptr(id) }).to_str() else {
        return;
    };
    unsafe { see_menu_hide() };
    handler(id);
}

/// Runs on the main thread for every click on a row that carries an id, after
/// the panel has closed.
pub fn on_pick(handler: impl Fn(&str) + Send + Sync + 'static) {
    let _ = HANDLER.set(Box::new(handler));
    unsafe { see_menu_set_callback(picked) };
}

/// Opens the panel under the menu bar, or closes it if the click that got here
/// was the one that dismissed it. Main thread only.
pub fn toggle(rows: &[Row]) {
    native(rows, |ptr, count| unsafe { see_menu_toggle(ptr, count) });
}

/// Redraws the panel with `rows` if it is open; a closed panel draws fresh
/// rows the next time it opens. Main thread only.
pub fn refresh(rows: &[Row]) {
    native(rows, |ptr, count| unsafe { see_menu_update(ptr, count) });
}

fn native<T>(rows: &[Row], call: impl FnOnce(*const NativeRow, c_int) -> T) -> T {
    let mut text = Vec::with_capacity(rows.len() * 3);
    let native_rows: Vec<NativeRow> = rows
        .iter()
        .map(|row| {
            let more_lines;
            let (kind, id, label, note, symbol) = match row {
                Row::Item { id, label, symbol } => (0, *id, label.as_str(), "", *symbol),
                Row::Latest { id, text, note } => (1, *id, text.as_str(), note.as_str(), None),
                Row::Hint(label) => (2, "", label.as_str(), "", None),
                Row::Separator => (3, "", "", "", None),
                Row::Recent {
                    id,
                    label,
                    note,
                    symbol,
                } => (4, *id, label.as_str(), note.as_str(), Some(*symbol)),
                Row::Footer { id, stats, more } => {
                    more_lines = more
                        .iter()
                        .map(|(id, title)| format!("{id}\t{title}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let id = if stats.is_empty() { "" } else { *id };
                    (5, id, stats.as_str(), more_lines.as_str(), None)
                }
            };
            let mut keep = |value: &str| {
                let owned = CString::new(value).unwrap_or_default();
                let pointer = owned.as_ptr();
                text.push(owned);
                pointer
            };
            NativeRow {
                id: if id.is_empty() {
                    std::ptr::null()
                } else {
                    keep(id)
                },
                label: keep(label),
                note: keep(note),
                symbol: symbol.map_or(std::ptr::null(), &mut keep),
                kind,
            }
        })
        .collect();
    let result = call(native_rows.as_ptr(), native_rows.len() as c_int);
    drop(text);
    result
}
