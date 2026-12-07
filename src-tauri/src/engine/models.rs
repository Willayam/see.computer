//! The Parakeet download: catalog, resumable fetch, and the prepared copy's marker.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{EngineError, Phase, Progress};

pub struct ModelFile<'a> {
    pub name: &'a str,
    pub url: &'a str,
    pub bytes: u64,
}

pub const CATALOG: &[ModelFile<'static>] = &[
    ModelFile {
        name: "encoder-model.int8.onnx",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/encoder-model.int8.onnx",
        bytes: 652_183_999,
    },
    ModelFile {
        name: "decoder_joint-model.int8.onnx",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/decoder_joint-model.int8.onnx",
        bytes: 18_202_004,
    },
    ModelFile {
        name: "vocab.txt",
        url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main/vocab.txt",
        bytes: 93_939,
    },
];

/// Sibling of the download dir holding the derived copy of the model whose
/// weights live in an external file that ONNX Runtime memory-maps, so they
/// stay clean, evictable pages instead of dirty heap. Built once by
/// `parakeet::prepare`; valid once its `ready` marker exists.
pub const PREPARED_DIR: &str = "int8-prepared";
const PREPARED_FILES: [&str; 4] = [
    "encoder-model.int8.onnx",
    "encoder-model.int8.onnx.data",
    "decoder_joint-model.int8.onnx",
    "vocab.txt",
];

fn prepared_sizes(dir: &Path) -> std::io::Result<[u64; 4]> {
    let mut sizes = [0; 4];
    for (size, name) in sizes.iter_mut().zip(PREPARED_FILES) {
        *size = fs::metadata(dir.join(name))?.len();
    }
    Ok(sizes)
}

pub(super) fn prepared_ready(dir: &Path) -> std::io::Result<bool> {
    let read = || -> std::io::Result<_> {
        Ok((fs::read_to_string(dir.join("ready"))?, prepared_sizes(dir)?))
    };
    let (marker, sizes) = match read() {
        Ok(result) => result,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if sizes.contains(&0) || sizes[2] != CATALOG[1].bytes || sizes[3] != CATALOG[2].bytes {
        return Ok(false);
    }
    let legacy_marker = marker.is_empty();
    Ok(legacy_marker
        || marker
            .split_whitespace()
            .map(str::parse::<u64>)
            .eq(sizes.map(Ok)))
}

pub(super) fn mark_prepared(dir: &Path) -> std::io::Result<()> {
    for name in PREPARED_FILES {
        fs::File::open(dir.join(name))?.sync_all()?
    }
    let mut marker = fs::File::create(dir.join("ready"))?;
    let [graph, weights, decoder, vocab] = prepared_sizes(dir)?;
    writeln!(marker, "{graph} {weights} {decoder} {vocab}")?;
    marker.sync_all()?;
    fs::File::open(dir)?.sync_all()
}

pub(super) fn cache_lock(dir: &Path, exclusive: bool) -> std::io::Result<fs::File> {
    let parent = dir
        .parent()
        .ok_or_else(|| std::io::Error::other("model folder has no parent"))?;
    fs::create_dir_all(parent)?;
    let file = fs::File::open(parent)?;
    let mode = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), mode) } == 0 {
            return Ok(file);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[derive(Clone)]
pub struct Models {
    root: PathBuf,
}

impl Models {
    pub fn default_root() -> Models {
        Models {
            root: crate::paths::models(),
        }
    }

    /// The prepared model, if it is already on disk. Never downloads.
    pub fn ready(&self) -> Option<ModelFiles> {
        self.prepared().ok().flatten()
    }

    fn prepared(&self) -> std::io::Result<Option<ModelFiles>> {
        let prepared = self.root.with_file_name(PREPARED_DIR);
        Ok(prepared_ready(&prepared)?.then_some(ModelFiles {
            dir: prepared,
            prepared: true,
        }))
    }

    pub fn ensure(&self, on: &mut dyn FnMut(Progress)) -> Result<ModelFiles, EngineError> {
        self.ensure_catalog(CATALOG, 16 * 1024 * 1024, &[1, 2, 4, 8, 15, 30], on)
    }

    fn ensure_catalog(
        &self,
        catalog: &[ModelFile<'_>],
        chunk_bytes: u64,
        retry_seconds: &[u64],
        on: &mut dyn FnMut(Progress),
    ) -> Result<ModelFiles, EngineError> {
        if let Some(files) = self.prepared().map_err(download_error)? {
            return Ok(files);
        }
        let _writer = cache_lock(&self.root, true).map_err(download_error)?;
        if let Some(files) = self.prepared().map_err(download_error)? {
            return Ok(files);
        }
        fs::create_dir_all(&self.root).map_err(download_error)?;
        let total = catalog.iter().map(|file| file.bytes).sum();
        let mut done = 0_u64;
        let mut last_phase = Phase::Downloading;
        let mut last_percent = None;
        let mut last_report = Instant::now();
        let mut report = |phase: Phase, done: u64, force: bool| {
            let progress = Progress {
                phase,
                done,
                total: Some(total),
            };
            let percent = progress.percent();
            if force
                || phase != last_phase
                || percent != last_percent
                || last_report.elapsed() >= Duration::from_millis(250)
            {
                last_phase = phase;
                last_percent = percent;
                last_report = Instant::now();
                on(progress);
            }
        };

        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .timeout_recv_body(Some(Duration::from_secs(90)))
            .build()
            .into();

        for model in catalog {
            let target = self.root.join(model.name);
            if file_size(&target).map_err(download_error)? != Some(model.bytes) {
                let part = target.with_file_name(format!("{}.part", model.name));
                if file_size(&part).map_err(download_error)? > Some(model.bytes) {
                    fs::remove_file(&part).map_err(download_error)?;
                }

                let mut retry = 0;
                loop {
                    let offset = file_size(&part).map_err(download_error)?.unwrap_or(0);
                    if offset == model.bytes {
                        fs::File::open(&part)
                            .and_then(|file| file.sync_all())
                            .map_err(download_error)?;
                        fs::rename(&part, &target).map_err(download_error)?;
                        break;
                    }

                    let result =
                        fetch_chunk(&agent, model, &part, offset, chunk_bytes, &mut |size| {
                            report(Phase::Downloading, done + size, false);
                        });
                    match result {
                        Ok(()) => retry = 0,
                        Err(FetchError::Fatal(cause)) => {
                            eprintln!("{}: {cause}", model.name);
                            return Err(EngineError::Download(cause));
                        }
                        Err(FetchError::Transient(cause)) => {
                            eprintln!("{} at byte {offset}: {cause}", model.name);
                            let written = file_size(&part).map_err(download_error)?.unwrap_or(0);
                            let advanced = written > offset;
                            if advanced {
                                retry = 0;
                            } else {
                                report(Phase::Offline, done + written, true);
                            }
                            std::thread::sleep(Duration::from_secs(retry_seconds[retry]));
                            if !advanced {
                                retry = (retry + 1).min(retry_seconds.len() - 1);
                            }
                        }
                    }
                }
            }
            done += model.bytes;
            report(Phase::Downloading, done, true);
        }
        Ok(ModelFiles {
            dir: self.root.clone(),
            prepared: false,
        })
    }
}

enum FetchError {
    Transient(String),
    Fatal(String),
}

fn fetch_chunk(
    agent: &ureq::Agent,
    model: &ModelFile<'_>,
    part: &Path,
    offset: u64,
    chunk_bytes: u64,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<(), FetchError> {
    let end = (offset + chunk_bytes).min(model.bytes) - 1;
    let mut response = agent
        .get(model.url)
        .header("Range", &format!("bytes={offset}-{end}"))
        .header("Accept-Encoding", "identity")
        .call()
        .map_err(|error| match error {
            ureq::Error::StatusCode(code @ 400..=499) if code != 408 && code != 429 => {
                FetchError::Fatal(format!("The server refused the download (HTTP {code})."))
            }
            _ => FetchError::Transient(error.to_string()),
        })?;

    let (start, expected) = match response.status().as_u16() {
        200 => (0, model.bytes),
        206 => {
            let range = format!("bytes {offset}-{end}");
            let total = model.bytes.to_string();
            let valid = response
                .headers()
                .get("Content-Range")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split_once('/'))
                .is_some_and(|(span, size)| span == range && (size == total || size == "*"));
            if !valid {
                return Err(FetchError::Transient(format!(
                    "unexpected Content-Range for {range}: {:?}",
                    response.headers().get("Content-Range")
                )));
            }
            (offset, end + 1)
        }
        code => return Err(FetchError::Transient(format!("unexpected HTTP {code}"))),
    };

    let mut output = OpenOptions::new()
        .create(true)
        .write(true)
        .append(start > 0)
        .truncate(start == 0)
        .open(part)
        .map_err(|error| FetchError::Fatal(disk_cause(error)))?;
    let mut reader = response.body_mut().as_reader();
    let mut buffer = [0_u8; 64 * 1024];
    let mut written = start;
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(|error| FetchError::Transient(error.to_string()))?;
        if count == 0 {
            break;
        }
        if written + count as u64 > expected {
            output
                .set_len(start)
                .map_err(|error| FetchError::Fatal(disk_cause(error)))?;
            return Err(FetchError::Fatal(
                "The server sent more model data than expected.".to_owned(),
            ));
        }
        output
            .write_all(&buffer[..count])
            .map_err(|error| FetchError::Fatal(disk_cause(error)))?;
        written += count as u64;
        on_bytes(written);
    }
    if written < expected {
        return Err(FetchError::Transient(format!(
            "body ended at byte {written}, expected {expected}"
        )));
    }
    Ok(())
}

fn file_size(path: &Path) -> io::Result<Option<u64>> {
    match path.metadata() {
        Ok(meta) => Ok(Some(meta.len())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn disk_cause(error: io::Error) -> String {
    eprintln!("model download disk error: {error}");
    match error.kind() {
        io::ErrorKind::StorageFull => "The disk is full.".to_owned(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            "The model folder is not writable.".to_owned()
        }
        kind => format!("Could not access the model files ({kind})."),
    }
}

fn download_error(error: io::Error) -> EngineError {
    EngineError::Download(disk_cause(error))
}

pub struct ModelFiles {
    pub dir: PathBuf,
    pub prepared: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    #[test]
    fn download_resumes_after_a_short_body_and_a_service_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/model", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (range, response) in [
                (
                    "bytes=0-7",
                    "206 Partial Content\r\nContent-Range: bytes 0-7/8\r\nContent-Length: 8\r\n\r\nabc",
                ),
                (
                    "bytes=3-7",
                    "503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                ),
                (
                    "bytes=3-7",
                    "206 Partial Content\r\nContent-Range: bytes 3-7/8\r\nContent-Length: 5\r\n\r\ndefgh",
                ),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut reader = BufReader::new(&socket);
                let mut found = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("range") {
                            assert_eq!(value.trim(), range);
                            found = true;
                        }
                    }
                }
                assert!(found, "missing Range header");
                write!(socket, "HTTP/1.1 {response}").unwrap();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let models = Models {
            root: dir.path().join("model"),
        };
        let (finished, result) = std::sync::mpsc::channel();
        let downloader = std::thread::spawn(move || {
            let catalog = [ModelFile {
                name: "fixture",
                url: &url,
                bytes: 8,
            }];
            let mut progress = Vec::new();
            let files = models.ensure_catalog(&catalog, 8, &[0], &mut |p| progress.push(p));
            finished.send((files, progress)).unwrap();
        });
        let (files, progress) = result.recv_timeout(Duration::from_secs(1)).unwrap();
        downloader.join().unwrap();
        server.join().unwrap();

        assert_eq!(
            fs::read(files.unwrap().dir.join("fixture")).unwrap(),
            b"abcdefgh"
        );
        let offline = progress
            .iter()
            .position(|p| p.phase == Phase::Offline && p.done == 3)
            .expect("waiting at the saved offset");
        assert!(progress[offline + 1..]
            .iter()
            .any(|p| p.phase == Phase::Downloading && p.done == 8));
    }
}
