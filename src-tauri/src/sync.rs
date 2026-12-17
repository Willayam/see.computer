//! Mirror per-Mac history on an upkeep thread, away from iCloud permission prompts.

use crate::history::{self, Entry, History};
use chrono::NaiveDate;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(20);
const LEGACY: &str = "legacy";
/// The names this Mac has published, one to a line, kept beside the cache.
const PUBLISHED: &str = "published";

#[derive(Clone)]
pub struct Sync(Arc<Shared>);

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Off,
    NoICloud,
    Denied,
    Working,
    Current { macs: usize },
}

#[derive(PartialEq)]
pub(crate) struct RemoteDay {
    pub date: NaiveDate,
    pub entries: Vec<Entry>,
}

type Watcher = Arc<Mutex<dyn Fn() + Send>>;

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

struct State {
    enabled: bool,
    pending: bool,
    clean: bool,
    generation: u64,
    status: Status,
    days: Arc<[RemoteDay]>,
    watchers: Vec<Watcher>,
    notify: bool,
}

impl Sync {
    pub fn start(enabled: bool, history: History) -> Self {
        Self::start_at(
            enabled,
            history,
            crate::paths::icloud_drive(),
            crate::paths::synced(),
            crate::paths::history_fallback(),
            Device::read,
        )
    }

    fn start_at(
        enabled: bool,
        history: History,
        drive: Option<PathBuf>,
        cache: PathBuf,
        fallback: PathBuf,
        mut device: impl FnMut() -> io::Result<Device> + Send + 'static,
    ) -> Self {
        let sync = Self(Arc::new(Shared {
            state: Mutex::new(State {
                enabled,
                pending: enabled,
                clean: !enabled,
                generation: 0,
                status: if enabled {
                    Status::Working
                } else {
                    Status::Off
                },
                days: Arc::from([]),
                watchers: Vec::new(),
                notify: false,
            }),
            wake: Condvar::new(),
        }));
        history.attach_sync(sync.clone());
        let worker = sync.clone();
        crate::qos::spawn("see-sync", crate::qos::Class::Upkeep, move || {
            let mut load_cache = true;
            loop {
                let mut state = worker.state();
                while !state.pending && !state.clean {
                    if state.enabled {
                        let (next, timed) = worker
                            .0
                            .wake
                            .wait_timeout(state, INTERVAL)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        state = next;
                        if timed.timed_out() {
                            break;
                        }
                    } else {
                        state = worker
                            .0
                            .wake
                            .wait(state)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                }
                let clean = std::mem::take(&mut state.clean);
                let (enabled, generation) = (state.enabled, state.generation);
                state.pending = false;
                drop(state);

                if clean {
                    if let Err(error) = remove_cache(&cache) {
                        eprintln!("could not clear synced history: {error}");
                    }
                    load_cache = true;
                }
                let mut status = Status::Off;
                let mut days = None;
                if enabled {
                    let root = history.root();
                    let pass = drive.as_deref().map_or_else(
                        || Outcome {
                            status: Status::NoICloud,
                            changed: false,
                        },
                        |drive| {
                            let transfer = || {
                                history.enabled()
                                    && worker.state().generation == generation
                                    && history.root() == root
                            };
                            run_pass(drive, &cache, &root, &fallback, &transfer, &mut device)
                        },
                    );
                    status = pass.status;
                    load_cache |= pass.changed;
                    if load_cache {
                        match read_cache(&cache) {
                            Ok(loaded) => {
                                days = Some(Arc::from(loaded));
                                load_cache = false;
                            }
                            Err(error) => eprintln!("could not read synced history: {error}"),
                        }
                    }
                }

                let mut state = worker.state();
                if state.generation != generation {
                    load_cache = true;
                    continue;
                }
                let changed = days.is_some_and(|days| {
                    if state.days == days {
                        return false;
                    }
                    state.days = days;
                    true
                });
                let notify = std::mem::take(&mut state.notify) || changed || state.status != status;
                state.status = status;
                let watchers = notify.then(|| state.watchers.clone());
                drop(state);
                if changed {
                    crate::library::changed();
                }
                for watcher in watchers.into_iter().flatten() {
                    watcher
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)();
                }
            }
        });
        sync
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn enabled(&self) -> bool {
        self.state().enabled
    }

    pub fn set_enabled(&self, on: bool) {
        let mut state = self.state();
        if state.enabled == on {
            return;
        }
        state.enabled = on;
        state.generation = state.generation.wrapping_add(1);
        state.pending = true;
        state.notify = true;
        let hide = !on && !state.days.is_empty();
        if on {
            state.status = Status::Working;
        } else {
            state.status = Status::Off;
            state.clean = true;
            state.days = Arc::from([]);
        }
        drop(state);
        self.0.wake.notify_one();
        if hide {
            crate::library::changed();
        }
    }

    pub fn poke(&self) {
        let mut state = self.state();
        if state.enabled {
            state.pending = true;
            self.0.wake.notify_one();
        }
    }

    pub fn status(&self) -> Status {
        self.state().status.clone()
    }

    pub fn watch(&self, notify: impl Fn() + Send + 'static) {
        self.state().watchers.push(Arc::new(Mutex::new(notify)));
    }

    pub(crate) fn days(&self) -> Arc<[RemoteDay]> {
        self.state().days.clone()
    }
}

struct Device {
    name: String,
    id: String,
}

impl Device {
    fn read() -> io::Result<Self> {
        use core_foundation::base::TCFType;
        use core_foundation::string::{CFString, CFStringRef};

        #[link(name = "SystemConfiguration", kind = "framework")]
        extern "C" {
            fn SCDynamicStoreCopyComputerName(
                store: *const libc::c_void,
                encoding: *mut u32,
            ) -> CFStringRef;
        }

        let mut uuid = [0; 16];
        let timeout = libc::timespec {
            tv_sec: 1,
            tv_nsec: 0,
        };
        if unsafe { libc::gethostuuid(uuid.as_mut_ptr(), &timeout) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // Hash the whole UUID so the suffix does not depend on the UUID version.
        let hash = uuid.iter().fold(0x811c9dc5u32, |hash, byte| {
            (hash ^ u32::from(*byte)).wrapping_mul(0x01000193)
        });
        let name = unsafe {
            let name = SCDynamicStoreCopyComputerName(std::ptr::null(), std::ptr::null_mut());
            (!name.is_null()).then(|| CFString::wrap_under_create_rule(name).to_string())
        };
        Ok(Self {
            name: name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or("Mac")
                .replace(['/', ':', '\0'], "_"),
            id: format!("{:06x}", hash & 0xffffff),
        })
    }

    fn folder(&self) -> String {
        format!("{} {}", self.name, self.id)
    }
}

fn split_folder(folder: &str) -> Option<(&str, &str)> {
    let (name, id) = folder.rsplit_once(' ')?;
    (!name.is_empty() && id.len() == 6 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some((name, id))
}

struct Outcome {
    status: Status,
    changed: bool,
}

struct Pass<'a> {
    drive: &'a Path,
    transfer: &'a dyn Fn() -> bool,
    denied: bool,
    working: bool,
    changed: bool,
}

impl Pass<'_> {
    fn check<T>(&mut self, path: &Path, result: io::Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.denied |= path.starts_with(self.drive) && denied(&error);
                self.working = true;
                eprintln!("could not sync history at {}: {error}", path.display());
                None
            }
        }
    }

    fn folders(&mut self, root: &Path) -> Option<Vec<PathBuf>> {
        if crate::shadow::evicted(root) {
            self.working = true;
            crate::library::download(&[root.to_owned()]);
            return None;
        }
        self.check(root, directories(root))
    }

    /// Copies the day files of `source` to `target` and, with `delete`, removes
    /// from `target` what `source` no longer has. `published` narrows that to
    /// the names it holds, and learns the names this pass puts there.
    fn mirror(
        &mut self,
        source: &Path,
        target: &Path,
        delete: bool,
        cache: bool,
        mut published: Option<&mut HashSet<OsString>>,
    ) {
        if !(self.transfer)() {
            return;
        }
        if crate::shadow::evicted(source) {
            self.working = true;
            crate::library::download(&[source.to_owned()]);
            return;
        }
        // A partial listing is never evidence that a file was deleted.
        let Some(files) = self.check(source, history::list_day_files(source)) else {
            return;
        };
        if self.check(target, fs::create_dir_all(target)).is_none() {
            return;
        }
        let mut downloads = Vec::new();
        for (_, from) in &files {
            if !(self.transfer)() {
                return;
            }
            if crate::shadow::evicted(from) {
                downloads.push(from.clone());
                continue;
            }
            let name = from.file_name().unwrap();
            let to = target.join(name);
            let result = copy_changed(from, &to, self.transfer);
            if let (Ok(_), Some(published)) = (&result, published.as_deref_mut()) {
                published.insert(name.to_owned());
            }
            let cloud = if cache { from } else { &to };
            if self.check(cloud, result) == Some(true) {
                self.changed |= cache;
            }
        }
        if !downloads.is_empty() && (self.transfer)() {
            self.working = true;
            crate::library::download(&downloads);
        }
        if delete {
            if let Some(previous) = self.check(target, history::list_day_files(target)) {
                let names: HashSet<_> = files
                    .iter()
                    .filter_map(|(_, path)| path.file_name())
                    .collect();
                for (_, path) in previous {
                    if !(self.transfer)() {
                        return;
                    }
                    let name = path.file_name().unwrap();
                    if names.contains(name)
                        || published
                            .as_deref()
                            .is_some_and(|ours| !ours.contains(name))
                    {
                        continue;
                    }
                    if self.check(&path, fs::remove_file(&path)).is_some() {
                        self.changed |= cache;
                        if let Some(published) = published.as_deref_mut() {
                            published.remove(name);
                        }
                    }
                }
            }
        }
    }
}

fn denied(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EPERM | libc::EACCES))
}

fn directories(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn sync_folder(path: &Path) -> Option<(&str, &str)> {
    split_folder(path.file_name()?.to_str()?)
}

fn same_directory(first: &Path, second: &Path) -> bool {
    fs::metadata(first)
        .and_then(|first| fs::metadata(second).map(|second| (first, second)))
        .is_ok_and(|(first, second)| first.dev() == second.dev() && first.ino() == second.ino())
}

fn stamp(meta: &Metadata) -> io::Result<(u64, std::time::SystemTime)> {
    Ok((meta.len(), meta.modified()?))
}

/// Whether `copy` is still the file that was written from a source with this
/// stamp. A file that went through iCloud may come back with its time cut to
/// milliseconds or seconds, and that must not read as a change on every pass.
fn current(copy: &Metadata, (len, modified): (u64, std::time::SystemTime)) -> io::Result<bool> {
    let nanos = |time: std::time::SystemTime| {
        time.duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos())
    };
    let (ours, theirs) = (nanos(copy.modified()?), nanos(modified));
    let cut = [1, 1_000, 1_000_000, 1_000_000_000]
        .iter()
        .any(|unit| ours == theirs / unit * unit);
    Ok(copy.is_file() && copy.len() == len && cut)
}

fn read_published(list: &Path) -> HashSet<OsString> {
    fs::read_to_string(list)
        .map(|names| names.lines().map(OsString::from).collect())
        .unwrap_or_default()
}

fn copy_changed(from: &Path, to: &Path, transfer: &dyn Fn() -> bool) -> io::Result<bool> {
    let stamp_before = stamp(&fs::symlink_metadata(from)?)?;
    match fs::symlink_metadata(to) {
        Ok(meta) if current(&meta, stamp_before)? => return Ok(false),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let mut source = fs::File::open(from)?;
    let mut temp = tempfile::NamedTempFile::new_in(to.parent().unwrap())?;
    let copied = io::copy(&mut source, &mut temp)?;
    if copied != stamp_before.0 || stamp(&fs::metadata(from)?)? != stamp_before {
        // An append or fix raced the copy. The next pass will use the new file.
        return Ok(false);
    }
    temp.as_file().set_modified(stamp_before.1)?;
    if !transfer() {
        return Ok(false);
    }
    temp.persist(to).map_err(|error| error.error)?;
    Ok(true)
}

fn remove_cache(cache: &Path) -> io::Result<()> {
    match fs::remove_dir_all(cache) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Paths and device identity are explicit so a pass can run without real iCloud.
fn run_pass(
    drive: &Path,
    cache: &Path,
    root: &Path,
    fallback: &Path,
    transfer: &dyn Fn() -> bool,
    device: &mut impl FnMut() -> io::Result<Device>,
) -> Outcome {
    let mut pass = Pass {
        drive,
        transfer,
        denied: false,
        working: false,
        changed: false,
    };
    match fs::metadata(drive) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Outcome {
                status: Status::NoICloud,
                changed: false,
            };
        }
        result => {
            if pass.check(drive, result).is_none() {
                let status = if pass.denied {
                    Status::Denied
                } else {
                    Status::Working
                };
                return Outcome {
                    status,
                    changed: false,
                };
            }
        }
    }
    let Some(device) = pass.check(drive, device()) else {
        return Outcome {
            status: Status::Working,
            changed: false,
        };
    };
    let published = drive.join("see.computer");
    let folders = match fs::symlink_metadata(&published) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(Vec::new()),
        _ => pass.folders(&published),
    };
    let mut macs = HashSet::new();
    if let Some(folders) = folders {
        let own = published.join(device.folder());
        if transfer() {
            if !folders.contains(&own) {
                if let Some(before) = folders.iter().find(|folder| {
                    sync_folder(folder).is_some_and(|(_, id)| id.eq_ignore_ascii_case(&device.id))
                }) {
                    pass.check(before, fs::rename(before, &own));
                }
            }
            // A Mac that was wiped has an empty history and a full folder in
            // iCloud. Only what this history put there may be taken away.
            let list = cache.join(PUBLISHED);
            let before = read_published(&list);
            let mut published = before.clone();
            pass.mirror(
                root,
                &own,
                root != fallback && !same_directory(root, fallback),
                false,
                Some(&mut published),
            );
            if published != before {
                let saved = fs::create_dir_all(cache).and_then(|()| {
                    let mut names: Vec<_> =
                        published.iter().filter_map(|name| name.to_str()).collect();
                    names.sort_unstable();
                    fs::write(&list, names.join("\n"))
                });
                pass.check(&list, saved);
            }
        }
        let mut names = HashSet::new();
        for folder in folders {
            let Some((_, id)) = sync_folder(&folder) else {
                continue;
            };
            if !id.eq_ignore_ascii_case(&device.id) {
                macs.insert(id.to_ascii_lowercase());
                let name = folder.file_name().unwrap();
                names.insert(name.to_owned());
                pass.mirror(&folder, &cache.join(name), true, true, None);
            }
        }
        if transfer() {
            match directories(cache) {
                Ok(cached) => {
                    for dir in cached {
                        if transfer()
                            && sync_folder(&dir).is_some()
                            && !names.contains(dir.file_name().unwrap())
                            && pass.check(&dir, remove_cache(&dir)).is_some()
                        {
                            pass.changed = true;
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    pass.check(cache, Err::<(), _>(error));
                }
            }
        }
    }

    if transfer() {
        let legacy = drive.join("Documents/see.computer");
        let legacy_cache = cache.join(LEGACY);
        let absent = match fs::metadata(&legacy) {
            Ok(_) if same_directory(&legacy, root) => true,
            Ok(_) => {
                pass.mirror(&legacy, &legacy_cache, true, true, None);
                false
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) => {
                pass.check(&legacy, Err::<(), _>(error));
                false
            }
        };
        if absent
            && transfer()
            && legacy_cache.is_dir()
            && pass
                .check(&legacy_cache, remove_cache(&legacy_cache))
                .is_some()
        {
            pass.changed = true;
        }
    }
    let status = if pass.denied {
        Status::Denied
    } else if pass.working {
        Status::Working
    } else {
        Status::Current { macs: macs.len() }
    };
    Outcome {
        status,
        changed: pass.changed,
    }
}

fn read_cache(cache: &Path) -> io::Result<Vec<RemoteDay>> {
    let dirs = match directories(cache) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    let mut days = Vec::new();
    // Named Macs win over the older location for the same dictation.
    for (dir, mac) in dirs
        .iter()
        .filter_map(|dir| Some((dir, Some(sync_folder(dir)?.0))))
        .chain(
            dirs.iter()
                .filter(|dir| dir.ends_with(LEGACY))
                .map(|dir| (dir, None)),
        )
    {
        for (date, path) in history::list_day_files(dir)? {
            let text = match fs::read_to_string(&path) {
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                    eprintln!(
                        "could not read synced history at {}: {error}",
                        path.display()
                    );
                    continue;
                }
                result => result?,
            };
            let mut entries = history::day_entries(date, &text);
            for entry in &mut entries {
                entry.mac = mac.map(str::to_owned);
            }
            if !entries.is_empty() {
                days.push(RemoteDay { date, entries });
            }
        }
    }
    Ok(days)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;

    const DAY: &str = "2026-10-13.md";
    const COPY: &str = "2026-10-13 2.md";

    struct Mac {
        drive: PathBuf,
        root: PathBuf,
        cache: PathBuf,
        fallback: PathBuf,
        id: &'static str,
    }

    impl Mac {
        fn new(base: &Path, id: &'static str) -> Self {
            let drive = base.join("iCloud");
            let root = base.join(id).join("history");
            fs::create_dir_all(&drive).unwrap();
            fs::create_dir_all(&root).unwrap();
            Self {
                drive,
                root,
                cache: base.join(id).join("synced"),
                fallback: base.join(id).join("fallback"),
                id,
            }
        }

        fn history(&self) -> History {
            let home = self.root.parent().unwrap();
            History::start_at(
                true,
                None,
                self.root.clone(),
                self.fallback.clone(),
                Some(self.root.clone()),
                home.join("speed.tsv"),
                home.join("ledger"),
                Some(Vec::new()),
            )
        }

        fn pass(&self, root: &Path, name: &str) -> Outcome {
            run_pass(
                &self.drive,
                &self.cache,
                root,
                &self.fallback,
                &|| true,
                &mut || {
                    Ok(Device {
                        name: name.to_owned(),
                        id: self.id.to_owned(),
                    })
                },
            )
        }

        fn published(&self, name: &str) -> PathBuf {
            self.drive.join(format!("see.computer/{name} {}", self.id))
        }

        fn recents(&self) -> Vec<(String, Option<String>)> {
            history::read_recent(&self.root, &read_cache(&self.cache).unwrap(), 10)
                .into_iter()
                .map(|entry| (entry.text, entry.mac))
                .collect()
        }
    }

    fn day(path: &Path, time: &str, text: &str) {
        fs::write(path, format!("## {time} +00:00\n\n{text}\n\n")).unwrap();
    }

    #[test]
    fn two_dictations_in_one_second_both_show_and_their_copy_adds_none() {
        let temp = tempfile::tempdir().unwrap();
        let a = Mac::new(temp.path(), "aaaaaa");
        let legacy = a.drive.join("Documents/see.computer");
        let burst = "## 09:00:00 +00:00\n\nfirst\n\n## 09:00:00 +00:00\n\nsecond\n\n";
        fs::create_dir_all(&legacy).unwrap();
        fs::write(a.root.join(DAY), burst).unwrap();
        fs::write(legacy.join(DAY), burst).unwrap();
        a.pass(&a.root, "MacBook Pro");

        let mut texts: Vec<_> = a.recents().into_iter().map(|(text, _)| text).collect();
        texts.sort();
        assert_eq!(texts, ["first", "second"]);
    }

    #[test]
    fn a_mac_that_lost_its_history_keeps_what_it_published_before() {
        let temp = tempfile::tempdir().unwrap();
        let a = Mac::new(temp.path(), "aaaaaa");
        let name = "MacBook Pro";
        let later = "2026-10-14.md";
        day(&a.root.join(DAY), "09:00:00", "words from A");
        a.pass(&a.root, name);

        fs::remove_dir_all(&a.cache).unwrap();
        fs::remove_file(a.root.join(DAY)).unwrap();
        day(&a.root.join(later), "09:00:00", "after the wipe");
        a.pass(&a.root, name);
        assert!(a.published(name).join(DAY).is_file());
        assert!(a.published(name).join(later).is_file());

        fs::remove_file(a.root.join(later)).unwrap();
        a.pass(&a.root, name);
        assert!(a.published(name).join(DAY).is_file());
        assert!(!a.published(name).join(later).exists());
    }

    #[test]
    fn two_macs_with_the_same_name_exchange_days_fixes_and_deletions() {
        let temp = tempfile::tempdir().unwrap();
        let a = Mac::new(temp.path(), "aaaaaa");
        let b = Mac::new(temp.path(), "bbbbbb");
        let name = "MacBook Pro";
        day(&a.root.join(DAY), "09:00:00", "words from A");
        day(&a.root.join(COPY), "11:00:00", "conflict copy from A");
        day(&b.root.join(DAY), "10:00:00", "words from B");

        assert_eq!(a.pass(&a.root, name).status, Status::Current { macs: 0 });
        assert_eq!(b.pass(&b.root, name).status, Status::Current { macs: 1 });
        assert!(a.pass(&a.root, name).changed);
        assert!(!a.pass(&a.root, name).changed);
        assert!(a.published(name).join(COPY).is_file());
        assert!(b.published(name).join(DAY).is_file());
        assert_eq!(
            a.recents(),
            [
                ("conflict copy from A".to_owned(), None),
                ("words from B".to_owned(), Some(name.to_owned())),
                ("words from A".to_owned(), None),
            ]
        );
        assert_eq!(
            b.recents()[0],
            ("conflict copy from A".to_owned(), Some(name.to_owned()))
        );
        let cached = b.cache.join("MacBook Pro aaaaaa").join(DAY);
        assert_eq!(
            stamp(&fs::metadata(&cached).unwrap()).unwrap(),
            stamp(&fs::metadata(a.root.join(DAY)).unwrap()).unwrap(),
        );
        let inode = fs::metadata(&cached).unwrap().ino();
        assert!(!b.pass(&b.root, name).changed);
        assert_eq!(fs::metadata(&cached).unwrap().ino(), inode);

        let history = a.history();
        let entry = history
            .recent(10)
            .into_iter()
            .find(|entry| entry.text == "words from A")
            .unwrap();
        history
            .replace(history::Fix {
                file: "2026-10-13".to_owned(),
                start_ms: entry.start_ms,
                original: entry.text,
                edited: "fixed from A".to_owned(),
            })
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        a.pass(&a.root, name);
        assert!(b.pass(&b.root, name).changed);
        assert_eq!(b.recents()[2].0, "fixed from A");

        fs::remove_file(a.root.join(DAY)).unwrap();
        a.pass(&a.root, name);
        assert!(b.pass(&b.root, name).changed);
        assert!(!cached.exists());
        assert_eq!(b.recents().len(), 2);

        a.pass(&a.root, "Renamed Mac");
        assert!(!a.published(name).exists());
        assert!(a.published("Renamed Mac").join(COPY).is_file());
        assert!(b.pass(&b.root, name).changed);
        assert_eq!(b.recents()[0].1.as_deref(), Some("Renamed Mac"));
        assert!(!b.cache.join("MacBook Pro aaaaaa").exists());
    }

    #[test]
    fn failed_and_fallback_listings_keep_the_published_files() {
        let temp = tempfile::tempdir().unwrap();
        let mac = Mac::new(temp.path(), "aaaaaa");
        day(&mac.root.join(DAY), "09:00:00", "original");
        mac.pass(&mac.root, "Mac");
        let published = mac.published("Mac").join(DAY);

        mac.pass(&temp.path().join("missing"), "Mac");
        assert!(published.is_file());

        fs::create_dir(&mac.fallback).unwrap();
        day(&mac.fallback.join(COPY), "10:00:00", "fallback");
        mac.pass(&mac.fallback, "Mac");
        assert!(published.is_file());
        assert!(mac.published("Mac").join(COPY).is_file());

        fs::remove_file(mac.root.join(DAY)).unwrap();
        mac.pass(&mac.root, "Mac");
        assert!(!published.exists());
    }

    #[test]
    fn legacy_files_come_last_and_directory_aliases_are_skipped() {
        let temp = tempfile::tempdir().unwrap();
        let a = Mac::new(temp.path(), "aaaaaa");
        let b = Mac::new(temp.path(), "bbbbbb");
        let legacy = a.drive.join("Documents/see.computer");
        fs::create_dir_all(&legacy).unwrap();
        day(&legacy.join(DAY), "09:00:00", "older version");
        day(&legacy.join(COPY), "10:00:00", "older location only");
        day(&b.root.join(DAY), "09:00:00", "remote version");
        day(&a.root.join(DAY), "09:00:00", "own version");
        b.pass(&b.root, "Peer");
        a.pass(&a.root, "Mac");
        assert_eq!(
            a.recents(),
            [
                ("older location only".to_owned(), None),
                ("own version".to_owned(), None)
            ]
        );

        fs::remove_file(a.root.join(DAY)).unwrap();
        assert_eq!(
            a.recents()[1],
            ("remote version".to_owned(), Some("Peer".to_owned()))
        );

        let alias = temp.path().join("history-alias");
        std::os::unix::fs::symlink(&legacy, &alias).unwrap();
        a.pass(&alias, "Mac");
        assert!(!a.cache.join(LEGACY).exists());
    }

    #[test]
    fn worker_publishes_after_append_and_fix_and_clears_the_cache_on_off() {
        let temp = tempfile::tempdir().unwrap();
        let local = Mac::new(temp.path(), "aaaaaa");
        let remote = Mac::new(temp.path(), "bbbbbb");
        day(&remote.root.join(DAY), "09:00:00", "peer dictation");
        remote.pass(&remote.root, "Peer");
        let history = local.history();
        let id = local.id;
        let sync = Sync::start_at(
            false,
            history.clone(),
            Some(local.drive.clone()),
            local.cache.clone(),
            local.fallback.clone(),
            move || {
                Ok(Device {
                    name: "Mac".to_owned(),
                    id: id.to_owned(),
                })
            },
        );
        let (notify, updates) = mpsc::channel();
        sync.watch(move || {
            let _ = notify.send(());
        });

        sync.set_enabled(true);
        updates.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(sync.status(), Status::Current { macs: 1 });
        assert_eq!(history.recent(1)[0].text, "peer dictation");

        history.record("new dictation", None);
        history.refresh_words().unwrap();
        let entry = history.recent(1).pop().unwrap();
        let file = chrono::DateTime::from_timestamp_millis(entry.start_ms)
            .unwrap()
            .with_timezone(&chrono::Local)
            .date_naive()
            .to_string();
        let published = local.published("Mac").join(format!("{file}.md"));
        wait_for_text(&published, "new dictation");
        history
            .replace(history::Fix {
                file,
                start_ms: entry.start_ms,
                original: entry.text,
                edited: "fixed dictation".to_owned(),
            })
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        wait_for_text(&published, "fixed dictation");

        history.set_enabled(false);
        let shown = history.recent(5);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].text, "fixed dictation");
        sync.set_enabled(false);
        updates.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(sync.status(), Status::Off);
        assert!(!local.cache.exists());
        assert!(published.is_file());
        assert!(remote.published("Peer").join(DAY).is_file());
    }

    fn wait_for_text(path: &Path, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fs::read_to_string(path).is_ok_and(|content| content.contains(text)) {
            assert!(Instant::now() < deadline, "worker did not publish {text}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
