mod checking;
mod safety;
#[cfg(test)]
mod safety_tests;
pub mod statcache;
#[cfg(test)]
mod verification_tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use tokio_util::sync::CancellationToken;

use checking::{disk_work, CheckProgress};

use crate::backoff;
use crate::error::{describe, CoreError};
use crate::features::{self, FeatureSelection};
use crate::manifest::{object_key, validate_manifest_path};
use crate::proto::core::v1::{FilePolicy, Hash, HashAlgo, Manifest, ManifestFile};
use crate::transport::Transport;

const DEFAULT_PARALLEL: usize = 8;
const PARTIAL_SUFFIX: &str = "part";
pub(crate) const LEDGER_FILE: &str = "installed.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStage {
    Planning,
    Downloading,
    Done,
}

#[derive(Debug, Clone)]
pub struct SyncProgress {
    pub stage: SyncStage,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub current_path: Option<String>,
}

pub mod integrity;

pub use integrity::{IntegrityWatch, Violation, ViolationKind};

#[derive(Debug, Default, Clone)]
pub struct SyncOutcome {
    pub downloaded: u64,
    pub skipped: u64,
    pub linked: u64,
    pub bytes_downloaded: u64,
    pub pruned: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Placement {
    Hardlink,
    Copy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct OwnedEntry {
    pub object_hash: String,
    pub class: i32,
    pub placement: Placement,
    pub released: bool,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub algo: i32,
}

pub(crate) type Ledger = BTreeMap<String, OwnedEntry>;

fn read_ledger(path: &Path) -> Result<Ledger, CoreError> {
    use std::io::Read;
    if let Some(parent) = path.parent() {
        match std::fs::symlink_metadata(parent) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Ledger::new()),
            _ => safety::check_parents(parent, path, false)?,
        }
    }
    let mut file = match safety::read_private(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Ledger::new()),
        Err(error) => {
            return Err(CoreError::Sync(format!(
                "не прочитать журнал владения {}: {error}",
                path.display()
            )))
        }
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|error| {
        CoreError::Sync(format!(
            "не разобрать журнал владения {}: {error}",
            path.display()
        ))
    })
}

pub(crate) const UNFINISHED_FILE: &str = "unfinished";

pub fn install_unfinished(state_dir: &Path) -> bool {
    match std::fs::symlink_metadata(state_dir) {
        Ok(metadata) if metadata.is_dir() && !safety::is_link(&metadata) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        _ => return true,
    }
    match std::fs::symlink_metadata(state_dir.join(UNFINISHED_FILE)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        _ => true,
    }
}

fn mark_unfinished(state_dir: &Path) -> Result<(), CoreError> {
    let path = state_dir.join(UNFINISHED_FILE);
    safety::check_parents(state_dir, &path, false)?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            safety::read_private(&path).map(|_| ()).map_err(|error| {
                CoreError::Sync(format!(
                    "не проверить маркер установки {}: {error}",
                    path.display()
                ))
            })
        }
        Err(error) => Err(CoreError::Sync(format!(
            "не отметить начало установки: {error}"
        ))),
    }
}

fn mark_finished(state_dir: &Path) -> Result<(), CoreError> {
    let path = state_dir.join(UNFINISHED_FILE);
    safety::check_parents(state_dir, &path, false)?;
    safety::remove_file(&path)?;
    Ok(())
}

pub(crate) fn save_ledger(path: &Path, ledger: &Ledger) -> Result<(), CoreError> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| CoreError::Sync("у журнала владения нет каталога".into()))?;
    safety::create_root(parent)?;
    safety::check_parents(parent, path, false)?;
    safety::regular_metadata(path)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".lam-ledger-")
        .tempfile_in(parent)?;
    serde_json::to_writer(&mut tmp, ledger).map_err(|error| CoreError::Sync(error.to_string()))?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .map_err(|error| CoreError::Sync(format!("не сохранить журнал владения: {error}")))?;
    Ok(())
}

pub(crate) enum Hasher {
    Blake3(Box<blake3::Hasher>),
    Sha256(sha2::Sha256),
    Sha1(sha1::Sha1),
}

impl Hasher {
    pub(crate) fn for_algo(algo: i32) -> Result<Hasher, CoreError> {
        match HashAlgo::try_from(algo) {
            Ok(HashAlgo::Blake3) => Ok(Hasher::Blake3(Box::new(blake3::Hasher::new()))),
            Ok(HashAlgo::Sha256) => Ok(Hasher::Sha256(sha2::Sha256::new())),
            Ok(HashAlgo::Sha1) => Ok(Hasher::Sha1(sha1::Sha1::new())),
            _ => Err(CoreError::Sync(format!(
                "неподдерживаемый алгоритм хеша: {algo}"
            ))),
        }
    }
    pub(crate) fn update(&mut self, data: &[u8]) {
        match self {
            Hasher::Blake3(h) => {
                h.update(data);
            }
            Hasher::Sha256(h) => h.update(data),
            Hasher::Sha1(h) => h.update(data),
        }
    }
    pub(crate) fn finalize_hex(self) -> String {
        match self {
            Hasher::Blake3(h) => h.finalize().to_hex().to_string(),
            Hasher::Sha256(h) => hex::encode(h.finalize()),
            Hasher::Sha1(h) => hex::encode(h.finalize()),
        }
    }
}

pub(crate) fn set_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = std::fs::metadata(path) {
            let mut perms = meta.permissions();
            perms.set_readonly(mode & 0o222 == 0);
            let _ = std::fs::set_permissions(path, perms);
        }
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    same_file::is_same_file(a, b).unwrap_or(false)
}

#[cfg(unix)]
fn has_hardlinks(_path: &Path, metadata: &std::fs::Metadata) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(metadata.nlink() > 1)
}

#[cfg(windows)]
fn has_hardlinks(path: &Path, _metadata: &std::fs::Metadata) -> std::io::Result<bool> {
    let handle = winapi_util::Handle::from_path_any(path)?;
    Ok(winapi_util::file::information(&handle)?.number_of_links() > 1)
}

#[cfg(not(any(unix, windows)))]
fn has_hardlinks(_path: &Path, _metadata: &std::fs::Metadata) -> std::io::Result<bool> {
    Ok(true)
}

fn clone_or_copy(source: &Path, dest: &Path) -> Result<(), CoreError> {
    match reflink_copy::reflink_or_copy(source, dest) {
        Ok(_) => Ok(()),
        Err(e) => Err(CoreError::Sync(format!("copy object: {e}"))),
    }
}

fn ensure_safe_parents(root: &Path, dest: &Path) -> Result<(), CoreError> {
    safety::check_parents(root, dest, true)
}

fn is_read_only(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o222 == 0
    }
    #[cfg(not(unix))]
    {
        meta.permissions().readonly()
    }
}

const OBJECT_ATTEMPTS: u32 = 6;
const CORRUPT_LIMIT: u32 = 2;
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LONGEST: Duration = Duration::from_secs(15);
const PROGRESS_EVERY: Duration = Duration::from_millis(100);
const HASH_READ_BYTES: usize = 64 * 1024;

#[derive(Clone)]
struct Wanted {
    hex: String,
    algo: i32,
    value: Vec<u8>,
    executable: bool,
    size: u64,
    path: String,
}

struct Meter<'a> {
    report: &'a (dyn Fn(SyncProgress) + Send + Sync),
    files_total: u64,
    bytes_total: u64,
    files_done: AtomicU64,
    bytes_done: AtomicU64,
    current: std::sync::Mutex<Option<String>>,
    last: std::sync::Mutex<Option<Instant>>,
}

impl Meter<'_> {
    fn started(&self, path: &str) {
        if let Ok(mut current) = self.current.lock() {
            *current = Some(path.to_string());
        }
    }

    fn gained(&self, bytes: u64) {
        self.bytes_done.fetch_add(bytes, Ordering::Relaxed);
        self.publish(false);
    }

    fn lost(&self, bytes: u64) {
        let _ = self
            .bytes_done
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |done| {
                Some(done.saturating_sub(bytes))
            });
    }

    fn reconcile(&self, counted: &mut u64, actual: u64) {
        if actual > *counted {
            self.gained(actual - *counted);
        } else {
            self.lost(*counted - actual);
        }
        *counted = actual;
    }

    fn finished_file(&self) {
        self.files_done.fetch_add(1, Ordering::Relaxed);
        self.publish(false);
    }

    fn publish(&self, force: bool) {
        {
            let Ok(mut last) = self.last.lock() else {
                return;
            };
            if !force && last.is_some_and(|at| at.elapsed() < PROGRESS_EVERY) {
                return;
            }
            *last = Some(Instant::now());
        }
        let current_path = self.current.lock().ok().and_then(|current| current.clone());
        (self.report)(SyncProgress {
            stage: SyncStage::Downloading,
            files_done: self.files_done.load(Ordering::Relaxed),
            files_total: self.files_total,
            bytes_done: self.bytes_done.load(Ordering::Relaxed),
            bytes_total: self.bytes_total,
            current_path,
        });
    }
}

enum Attempt {
    Again(CoreError),
    Corrupt(CoreError),
    Final(CoreError),
}

fn object_mode(executable: bool) -> u32 {
    if executable {
        0o555
    } else {
        0o444
    }
}

fn partial_path(cas_path: &Path) -> PathBuf {
    cas_path.with_extension(PARTIAL_SUFFIX)
}

fn partial_len(partial: &Path) -> u64 {
    std::fs::symlink_metadata(partial)
        .ok()
        .filter(|meta| meta.is_file() && !safety::is_link(meta))
        .map(|meta| meta.len())
        .unwrap_or(0)
}

fn retryable_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error() || matches!(status.as_u16(), 401 | 408 | 425 | 429)
}

fn network_error(wanted: &Wanted, error: &reqwest::Error) -> CoreError {
    CoreError::Transport(format!("{}: {}", wanted.path, describe(error)))
}

fn disk_error(wanted: &Wanted, error: std::io::Error) -> Attempt {
    Attempt::Final(CoreError::Io(format!("{}: {error}", wanted.path)))
}

fn cancelled(token: &CancellationToken) -> Result<(), CoreError> {
    if token.is_cancelled() {
        Err(CoreError::Cancelled)
    } else {
        Ok(())
    }
}

async fn download_or_abort(
    transport: &Transport,
    base_url: &str,
    cas_dir: &Path,
    object: &Wanted,
    meter: &Meter<'_>,
    abort: &CancellationToken,
) -> Result<u64, CoreError> {
    if abort.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    let result = tokio::select! {
        _ = abort.cancelled() => Err(CoreError::Cancelled),
        result = download(transport, base_url, cas_dir, object, meter, abort) => result,
    };
    if result.is_err() {
        abort.cancel();
    }
    result.map(|()| object.size)
}

async fn download(
    transport: &Transport,
    base_url: &str,
    cas_dir: &Path,
    wanted: &Wanted,
    meter: &Meter<'_>,
    cancel: &CancellationToken,
) -> Result<(), CoreError> {
    let cas_path = cas_dir.join(object_key(wanted.algo, &wanted.value)?);
    let partial = partial_path(&cas_path);
    ensure_safe_parents(cas_dir, &cas_path)?;
    safety::regular_metadata(&cas_path)?;
    meter.started(&wanted.path);
    let mut counted = partial_len(&partial).min(wanted.size);
    let mut attempt = 0;
    let mut corrupt = 0;
    loop {
        attempt += 1;
        let outcome = fetch(
            transport,
            base_url,
            wanted,
            &cas_path,
            &partial,
            &mut counted,
            meter,
            cancel,
        )
        .await;
        let error = match outcome {
            Ok(()) => {
                meter.finished_file();
                return Ok(());
            }
            Err(Attempt::Final(error)) => {
                tracing::error!(path = %wanted.path, hex = %wanted.hex, %error, "файл не скачался, и повтор тут не поможет");
                return Err(error);
            }
            Err(Attempt::Corrupt(error)) => {
                corrupt += 1;
                if corrupt >= CORRUPT_LIMIT {
                    tracing::error!(path = %wanted.path, hex = %wanted.hex, %error, "файл дважды пришёл целиком и оба раза не сошёлся с хешем: на сервере он испорчен");
                    return Err(error);
                }
                error
            }
            Err(Attempt::Again(error)) => error,
        };
        if attempt == OBJECT_ATTEMPTS {
            tracing::error!(path = %wanted.path, hex = %wanted.hex, %error, "файл так и не скачался за {OBJECT_ATTEMPTS} попыток");
            return Err(error);
        }
        let pause = backoff::pause(attempt, RETRY_FIRST, RETRY_LONGEST);
        tracing::warn!(path = %wanted.path, hex = %wanted.hex, attempt, ?pause, %error, "файл не скачался, пробую ещё раз");
        tokio::select! {
            _ = cancel.cancelled() => return Err(CoreError::Cancelled),
            _ = tokio::time::sleep(pause) => {}
        }
    }
}

fn lock_partial(partial: &Path) -> std::io::Result<Option<tokio::fs::File>> {
    let file = safety::open_partial(partial)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(tokio::fs::File::from_std(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

async fn hash_from_start(file: &mut tokio::fs::File, hasher: &mut Hasher) -> std::io::Result<u64> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    file.seek(std::io::SeekFrom::Start(0)).await?;
    let mut buffer = vec![0u8; HASH_READ_BYTES];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            return Ok(total);
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
}

async fn empty_partial(
    file: &mut tokio::fs::File,
    counted: &mut u64,
    meter: &Meter<'_>,
) -> std::io::Result<()> {
    use tokio::io::AsyncSeekExt;

    file.set_len(0).await?;
    file.seek(std::io::SeekFrom::Start(0)).await?;
    meter.reconcile(counted, 0);
    Ok(())
}

fn range_starts_at(response: &reqwest::Response, offset: u64) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with(&format!("bytes {offset}-")))
}

async fn fetch(
    transport: &Transport,
    base_url: &str,
    wanted: &Wanted,
    cas_path: &Path,
    partial: &Path,
    counted: &mut u64,
    meter: &Meter<'_>,
    cancel: &CancellationToken,
) -> Result<(), Attempt> {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};

    let mode = object_mode(wanted.executable);
    if cached_object_matches(cas_path, wanted, cancel)
        .await
        .map_err(Attempt::Final)?
    {
        set_mode(cas_path, mode);
        meter.reconcile(counted, wanted.size);
        return Ok(());
    }
    let Some(mut file) = lock_partial(partial).map_err(|e| disk_error(wanted, e))? else {
        return Err(Attempt::Again(CoreError::Sync(format!(
            "{}: этот файл сейчас качает другой лаунчер",
            wanted.path
        ))));
    };

    if safety::regular_metadata(cas_path)
        .map_err(|error| disk_error(wanted, error))?
        .is_some()
    {
        if cached_object_matches(cas_path, wanted, cancel)
            .await
            .map_err(Attempt::Final)?
        {
            set_mode(cas_path, mode);
            meter.reconcile(counted, wanted.size);
            return Ok(());
        }
        safety::remove_file(cas_path).map_err(|error| disk_error(wanted, error))?;
    }

    let mut offset = file
        .metadata()
        .await
        .map_err(|e| disk_error(wanted, e))?
        .len();
    meter.reconcile(counted, offset.min(wanted.size));
    if offset >= wanted.size {
        let mut hasher = Hasher::for_algo(wanted.algo).map_err(Attempt::Final)?;
        let length = hash_from_start(&mut file, &mut hasher)
            .await
            .map_err(|e| disk_error(wanted, e))?;
        if length == wanted.size && hasher.finalize_hex() == wanted.hex {
            drop(file);
            return finish_object(partial, cas_path, wanted, cancel)
                .await
                .map_err(Attempt::Again);
        }
        empty_partial(&mut file, counted, meter)
            .await
            .map_err(|e| disk_error(wanted, e))?;
        offset = 0;
    }

    let url = format!(
        "{}/objects/{}",
        base_url.trim_end_matches('/'),
        object_key(wanted.algo, &wanted.value).map_err(Attempt::Final)?
    );
    let mut request = transport.authorize(transport.client().get(&url));
    if offset > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={offset}-"));
    }
    let response = request
        .send()
        .await
        .map_err(|e| Attempt::Again(network_error(wanted, &e)))?;
    let status = response.status();
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        empty_partial(&mut file, counted, meter)
            .await
            .map_err(|e| disk_error(wanted, e))?;
        return Err(Attempt::Again(CoreError::Sync(format!(
            "{}: сервер не отдал хвост файла, качаю заново",
            wanted.path
        ))));
    }
    if !status.is_success() {
        let reason = format!("{}: сервер ответил {status}", wanted.path);
        return Err(if retryable_status(status) {
            Attempt::Again(CoreError::Transport(reason))
        } else {
            Attempt::Final(CoreError::Sync(reason))
        });
    }
    let resumed = offset > 0
        && status == reqwest::StatusCode::PARTIAL_CONTENT
        && range_starts_at(&response, offset);
    let whole = status == reqwest::StatusCode::OK
        && (offset == 0 || response.content_length() == Some(wanted.size));
    if !resumed && !whole {
        return Err(Attempt::Again(CoreError::Sync(format!(
            "{}: сервер ответил не тем куском ({status}), недокачанное сохранено",
            wanted.path
        ))));
    }

    let mut hasher = Hasher::for_algo(wanted.algo).map_err(Attempt::Final)?;
    if resumed {
        hash_from_start(&mut file, &mut hasher)
            .await
            .map_err(|e| disk_error(wanted, e))?;
        file.seek(std::io::SeekFrom::End(0))
            .await
            .map_err(|e| disk_error(wanted, e))?;
    } else if offset > 0 {
        empty_partial(&mut file, counted, meter)
            .await
            .map_err(|e| disk_error(wanted, e))?;
    }

    let mut stream = response.bytes_stream();
    let mut broken = None;
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                broken = Some(network_error(wanted, &error));
                break;
            }
        };
        if *counted + chunk.len() as u64 > wanted.size {
            empty_partial(&mut file, counted, meter)
                .await
                .map_err(|e| disk_error(wanted, e))?;
            return Err(Attempt::Corrupt(CoreError::Sync(format!(
                "{}: сервер прислал больше, чем весит файл",
                wanted.path
            ))));
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| disk_error(wanted, e))?;
        *counted += chunk.len() as u64;
        meter.gained(chunk.len() as u64);
    }
    file.flush().await.map_err(|e| disk_error(wanted, e))?;
    if let Some(error) = broken {
        return Err(Attempt::Again(error));
    }
    if *counted < wanted.size {
        return Err(Attempt::Again(CoreError::Transport(format!(
            "{}: ответ оборвался на {} из {} байт",
            wanted.path, *counted, wanted.size
        ))));
    }
    if hasher.finalize_hex() != wanted.hex {
        empty_partial(&mut file, counted, meter)
            .await
            .map_err(|e| disk_error(wanted, e))?;
        return Err(Attempt::Corrupt(CoreError::Sync(format!(
            "{}: содержимое не совпало с хешем",
            wanted.path
        ))));
    }
    drop(file);
    finish_object(partial, cas_path, wanted, cancel)
        .await
        .map_err(Attempt::Again)
}

async fn cached_object_matches(
    path: &Path,
    wanted: &Wanted,
    cancel: &CancellationToken,
) -> Result<bool, CoreError> {
    let path = path.to_path_buf();
    let wanted = wanted.clone();
    disk_work(cancel, &|_| {}, move |cancel, _progress| {
        file_matches_with(&path, wanted.algo, &wanted.hex, Some(wanted.size), |_| {
            cancelled(&cancel)
        })
    })
    .await
}

async fn finish_object(
    from: &Path,
    path: &Path,
    wanted: &Wanted,
    cancel: &CancellationToken,
) -> Result<(), CoreError> {
    cancelled(cancel)?;
    if let Err(error) = std::fs::rename(from, path) {
        if !cached_object_matches(path, wanted, cancel).await? {
            return Err(CoreError::Sync(format!("persist object: {error}")));
        }
        cancelled(cancel)?;
        let _ = std::fs::remove_file(from);
    }
    set_mode(path, object_mode(wanted.executable));
    Ok(())
}

fn materialize_immutable(
    root: &Path,
    cas_path: &Path,
    dest: &Path,
    executable: bool,
) -> Result<Placement, CoreError> {
    ensure_safe_parents(root, dest)?;
    let parent = dest
        .parent()
        .ok_or_else(|| CoreError::Sync("dest has no parent".into()))?;
    let staging = tempfile::Builder::new()
        .prefix(".lam-place-")
        .tempdir_in(parent)
        .map_err(|e| CoreError::Sync(format!("не подготовить замену {}: {e}", dest.display())))?;
    let tmp = staging.path().join("replacement");

    clone_or_copy(cas_path, &tmp)?;
    set_mode(&tmp, object_mode(executable));
    replace_file(&tmp, dest)?;
    Ok(Placement::Copy)
}

fn materialize_writable(
    root: &Path,
    cas_path: &Path,
    dest: &Path,
    executable: bool,
) -> Result<(), CoreError> {
    ensure_safe_parents(root, dest)?;
    let parent = dest
        .parent()
        .ok_or_else(|| CoreError::Sync("dest has no parent".into()))?;
    let staging = tempfile::Builder::new()
        .prefix(".lam-place-")
        .tempdir_in(parent)
        .map_err(|e| CoreError::Sync(format!("не подготовить замену {}: {e}", dest.display())))?;
    let tmp = staging.path().join("replacement");
    clone_or_copy(cas_path, &tmp).map_err(|e| CoreError::Sync(format!("seed {e}")))?;
    set_mode(&tmp, if executable { 0o755 } else { 0o644 });
    replace_file(&tmp, dest)?;
    Ok(())
}

fn remove_stubborn_file(path: &Path) -> std::io::Result<()> {
    safety::remove_file(path).map(|_| ())
}

fn replace_file(tmp: &Path, dest: &Path) -> Result<(), CoreError> {
    replace_file_with(tmp, dest, |from, to| std::fs::rename(from, to))
}

fn replace_file_with(
    tmp: &Path,
    dest: &Path,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), CoreError> {
    let source = std::fs::symlink_metadata(tmp)
        .map_err(|e| CoreError::Sync(format!("не прочитать замену {}: {e}", tmp.display())))?;
    if !source.is_file() {
        return Err(CoreError::Sync(format!(
            "замена {} должна быть обычным файлом",
            tmp.display()
        )));
    }
    let first_error = match rename(tmp, dest) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    let place_error =
        |e: &std::io::Error| CoreError::Sync(format!("не заменить {}: {e}", dest.display()));
    if !matches!(
        first_error.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::AlreadyExists
    ) || !std::fs::symlink_metadata(dest).is_ok_and(|meta| meta.is_file())
    {
        return Err(place_error(&first_error));
    }
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let backup_dir = tempfile::Builder::new()
        .prefix(".lam-old-")
        .tempdir_in(parent)
        .map_err(|e| {
            CoreError::Sync(format!(
                "не сохранить {} перед заменой: {e}",
                dest.display()
            ))
        })?
        .keep();
    let backup = backup_dir.join("original");
    if let Err(e) = rename(dest, &backup) {
        let _ = std::fs::remove_dir(&backup_dir);
        return Err(CoreError::Sync(format!(
            "не сохранить {} перед заменой: {e}",
            dest.display()
        )));
    }
    if let Err(e) = rename(tmp, dest) {
        let restored = match std::fs::symlink_metadata(dest) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => rename(&backup, dest),
            Ok(_) => Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "место назначения уже занято другим файлом",
            )),
            Err(error) => Err(error),
        };
        return match restored {
            Ok(()) => {
                let _ = std::fs::remove_dir(&backup_dir);
                Err(place_error(&e))
            }
            Err(rollback) => Err(CoreError::Sync(format!(
                "не заменить {}: {e}; восстановление не удалось: {rollback}; исходный файл сохранён в {}",
                dest.display(),
                backup.display()
            ))),
        };
    }
    if let Err(e) = remove_stubborn_file(&backup) {
        tracing::warn!(path = %backup.display(), error = %e, "не удалить старый файл после замены");
    } else {
        let _ = std::fs::remove_dir(&backup_dir);
    }
    Ok(())
}

enum Action {
    Skip,
    Link,
    Seed,
    Leave,
}

struct PlanItem {
    path: String,
    dest: PathBuf,
    policy: FilePolicy,
    algo: i32,
    hex: String,
    value: Vec<u8>,
    size: u64,
    executable: bool,
    action: Action,
    released: bool,
}

pub struct SyncPlan<'a> {
    pub transport: &'a Transport,
    pub base_url: &'a str,
    pub profile_dir: &'a Path,
    pub state_dir: &'a Path,
    pub cas_dir: &'a Path,
    pub manifest: &'a Manifest,
    pub selection: &'a FeatureSelection,
    pub max_parallel: usize,
    pub cancel: CancellationToken,
}

struct PreparedSync {
    plan: Vec<PlanItem>,
    current_paths: HashSet<String>,
    previous: Ledger,
    ledger_path: PathBuf,
    wanted: Vec<Wanted>,
    resumable: u64,
    skipped: u64,
}

fn prepare_sync(
    profile_dir: &Path,
    state_dir: &Path,
    cas_dir: &Path,
    manifest: &Manifest,
    selection: &FeatureSelection,
    cancel: &CancellationToken,
    on_progress: &(dyn Fn(SyncProgress) + Send + Sync),
) -> Result<PreparedSync, CoreError> {
    cancelled(cancel)?;
    crate::manifest::validate(manifest)?;
    safety::create_root(profile_dir)?;
    safety::create_root(state_dir)?;
    safety::create_root(cas_dir)?;
    let ledger_path = state_dir.join(LEDGER_FILE);
    let previous = read_ledger(&ledger_path)?;
    for path in previous.keys() {
        validate_manifest_path(path)?;
    }
    mark_unfinished(state_dir)?;

    let optional = features::optional_paths(&manifest.features);
    let (_, active_files) = features::resolve_active(&manifest.features, selection);
    let included: Vec<&ManifestFile> = manifest
        .files
        .iter()
        .filter(|file| !optional.contains(&file.path) || active_files.contains(&file.path))
        .collect();

    on_progress(SyncProgress {
        stage: SyncStage::Planning,
        files_done: 0,
        files_total: 0,
        bytes_done: 0,
        bytes_total: 0,
        current_path: None,
    });

    let mut checks = CheckProgress::new(&included, cancel, on_progress);
    let mut plan: Vec<PlanItem> = Vec::with_capacity(included.len());
    let mut current_paths: HashSet<String> = HashSet::with_capacity(included.len());
    let mut skipped = 0u64;

    for &file in &included {
        cancelled(cancel)?;
        validate_manifest_path(&file.path)?;
        let object = file
            .object
            .as_ref()
            .ok_or_else(|| CoreError::Sync("file missing object".into()))?;
        let hash = object
            .hash
            .as_ref()
            .ok_or_else(|| CoreError::Sync("object missing hash".into()))?;
        let hex = hex::encode(&hash.value);
        let policy = FilePolicy::try_from(file.policy).map_err(|_| {
            CoreError::Sync(format!("неподдерживаемая политика файла: {}", file.path))
        })?;
        let dest = profile_dir.join(&file.path);
        safety::check_parents(profile_dir, &dest, false)?;
        safety::regular_metadata(&dest)?;
        current_paths.insert(file.path.clone());

        checks.start(&file.path);
        let (action, released) = match policy {
            FilePolicy::UserWritable => plan_user_writable(&dest, previous.get(&file.path)),
            _ => (
                plan_immutable(
                    cas_dir,
                    hash,
                    object.size,
                    &hex,
                    &dest,
                    file.executable,
                    previous.get(&file.path),
                    |bytes| checks.advance(bytes),
                )?,
                false,
            ),
        };
        checks.finish(object.size);
        if matches!(action, Action::Skip | Action::Leave) {
            skipped += 1;
        }
        plan.push(PlanItem {
            path: file.path.clone(),
            dest,
            policy,
            algo: hash.algo,
            hex,
            value: hash.value.clone(),
            size: object.size,
            executable: file.executable,
            action,
            released,
        });
    }

    let mut needed: HashMap<(i32, String), Wanted> = HashMap::new();
    for item in &plan {
        if matches!(item.action, Action::Link | Action::Seed) {
            needed
                .entry((item.algo, item.hex.clone()))
                .and_modify(|object| object.executable |= item.executable)
                .or_insert_with(|| Wanted {
                    hex: item.hex.clone(),
                    algo: item.algo,
                    value: item.value.clone(),
                    executable: item.executable,
                    size: item.size,
                    path: item.path.clone(),
                });
        }
    }

    checks.extend(needed.values());
    let mut wanted: Vec<Wanted> = Vec::with_capacity(needed.len());
    let mut resumable = 0u64;
    for object in needed.into_values() {
        checks.start(&object.path);
        let cas_path = cas_dir.join(object_key(object.algo, &object.value)?);
        safety::check_parents(cas_dir, &cas_path, false)?;
        let matches = file_matches_with(
            &cas_path,
            object.algo,
            &object.hex,
            Some(object.size),
            |bytes| checks.advance(bytes),
        )?;
        checks.finish(object.size);
        if matches {
            set_mode(&cas_path, object_mode(object.executable));
            continue;
        }
        resumable += partial_len(&partial_path(&cas_path)).min(object.size);
        wanted.push(object);
    }
    wanted.sort_by(|left, right| left.path.cmp(&right.path));
    checks.publish(true);
    cancelled(cancel)?;

    Ok(PreparedSync {
        plan,
        current_paths,
        previous,
        ledger_path,
        wanted,
        resumable,
        skipped,
    })
}

pub async fn sync(
    plan: SyncPlan<'_>,
    on_progress: impl Fn(SyncProgress) + Send + Sync,
) -> Result<SyncOutcome, CoreError> {
    let SyncPlan {
        transport,
        base_url,
        profile_dir,
        state_dir,
        cas_dir,
        manifest,
        selection,
        max_parallel,
        cancel,
    } = plan;
    let parallel = if max_parallel == 0 {
        DEFAULT_PARALLEL
    } else {
        max_parallel
    };
    let profile = profile_dir.to_path_buf();
    let state = state_dir.to_path_buf();
    let cache = cas_dir.to_path_buf();
    let checked_manifest = manifest.clone();
    let selected = selection.clone();
    let PreparedSync {
        plan,
        current_paths,
        previous,
        ledger_path,
        wanted,
        resumable,
        skipped,
    } = disk_work(&cancel, &on_progress, move |cancel, progress| {
        prepare_sync(
            &profile,
            &state,
            &cache,
            &checked_manifest,
            &selected,
            &cancel,
            &|event| {
                progress.send_replace(Some(event));
            },
        )
    })
    .await?;
    cancelled(&cancel)?;

    let meter = Meter {
        report: &on_progress,
        files_total: wanted.len() as u64,
        bytes_total: wanted.iter().map(|object| object.size).sum(),
        files_done: AtomicU64::new(0),
        bytes_done: AtomicU64::new(resumable),
        current: std::sync::Mutex::new(None),
        last: std::sync::Mutex::new(None),
    };
    meter.publish(true);

    let abort = cancel.child_token();
    let results: Vec<Result<u64, CoreError>> = stream::iter(0..wanted.len())
        .map(|index| {
            download_or_abort(transport, base_url, cas_dir, &wanted[index], &meter, &abort)
        })
        .buffer_unordered(parallel)
        .collect()
        .await;
    meter.publish(true);

    let mut downloaded = 0u64;
    let mut bytes_downloaded = 0u64;
    let mut failure: Option<CoreError> = None;
    for result in results {
        match result {
            Ok(size) => {
                downloaded += 1;
                bytes_downloaded += size;
            }
            Err(error) => {
                let replaces = match &failure {
                    None => true,
                    Some(existing) => {
                        matches!(existing, CoreError::Cancelled)
                            && !matches!(error, CoreError::Cancelled)
                    }
                };
                if replaces {
                    failure = Some(error);
                }
            }
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }

    let mut ledger: Ledger = Ledger::new();
    let mut linked = 0u64;
    for item in &plan {
        cancelled(&cancel)?;
        let cas_path = cas_dir.join(object_key(item.algo, &item.value)?);
        let (placement, released) = match item.action {
            Action::Skip => (Placement::Copy, false),
            Action::Leave => {
                let was_managed = previous.get(&item.path).is_some_and(|entry| {
                    entry.placement == Placement::Hardlink
                        || entry.class != FilePolicy::UserWritable as i32
                });
                let existing = match item.dest.symlink_metadata() {
                    Ok(metadata) => Some(metadata),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => {
                        return Err(CoreError::Sync(format!(
                            "не проверить файл {}: {error}",
                            item.dest.display()
                        )))
                    }
                };
                if let Some(metadata) = existing.as_ref() {
                    if metadata.is_file()
                        && (was_managed
                            || has_hardlinks(&item.dest, metadata).map_err(|error| {
                                CoreError::Sync(format!(
                                    "не проверить ссылки {}: {error}",
                                    item.dest.display()
                                ))
                            })?)
                    {
                        materialize_writable(profile_dir, &item.dest, &item.dest, item.executable)?;
                    }
                }
                (Placement::Copy, item.released || existing.is_some())
            }
            Action::Link => {
                let placement =
                    materialize_immutable(profile_dir, &cas_path, &item.dest, item.executable)?;
                linked += 1;
                (placement, false)
            }
            Action::Seed => {
                materialize_writable(profile_dir, &cas_path, &item.dest, item.executable)?;
                linked += 1;
                (Placement::Copy, true)
            }
        };
        ledger.insert(
            item.path.clone(),
            OwnedEntry {
                object_hash: item.hex.clone(),
                class: item.policy as i32,
                placement,
                released,
                size: item.size,
                algo: item.algo,
            },
        );
    }

    // Папки групп с сервера: пустые тоже должны существовать у клиента.
    materialize_directory_hints(profile_dir, &manifest.directory_hints, &current_paths)?;

    let pruned = prune(
        profile_dir,
        &previous,
        &current_paths,
        &manifest.verify_exclusion,
        &manifest.live_verify,
        &manifest.directory_hints,
    )?;

    save_ledger(&ledger_path, &ledger)?;
    mark_finished(state_dir)?;
    on_progress(SyncProgress {
        stage: SyncStage::Done,
        files_done: meter.files_total,
        files_total: meter.files_total,
        bytes_done: meter.bytes_total,
        bytes_total: meter.bytes_total,
        current_path: None,
    });

    Ok(SyncOutcome {
        downloaded,
        skipped,
        linked,
        bytes_downloaded,
        pruned,
    })
}

pub fn verify_installed(profile_dir: &Path, state_dir: &Path) -> Vec<String> {
    verify(profile_dir, state_dir, false)
}

pub fn verify_contents(profile_dir: &Path, state_dir: &Path) -> Vec<String> {
    verify(profile_dir, state_dir, true)
}

fn verify(profile_dir: &Path, state_dir: &Path, hash_contents: bool) -> Vec<String> {
    let ledger = match read_ledger(&state_dir.join(LEDGER_FILE)) {
        Ok(ledger) => ledger,
        Err(_) => return vec![format!(".laminara/{LEDGER_FILE}")],
    };
    let mut broken = Vec::new();
    for (path, entry) in &ledger {
        if entry.class == FilePolicy::UserWritable as i32 || entry.released {
            continue;
        }
        let target = profile_dir.join(path);
        if validate_manifest_path(path).is_err()
            || safety::check_parents(profile_dir, &target, false).is_err()
        {
            broken.push(path.clone());
            continue;
        }
        let intact = match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => false,
            Ok(meta) if !meta.is_file() => false,
            Ok(meta) => {
                meta.is_file()
                    && !safety::is_link(&meta)
                    && is_read_only(&meta)
                    && (entry.size == 0 || meta.len() == entry.size)
                    && (!(hash_contents || carries_code(path)) || content_matches(&target, entry))
            }
            Err(_) => false,
        };
        if !intact {
            broken.push(path.clone());
        }
    }
    broken
}

fn carries_code(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".jar")
        || lower.ends_with(".dll")
        || lower.ends_with(".so")
        || lower.ends_with(".dylib")
}

fn file_matches(path: &Path, algo: i32, hex: &str, size: Option<u64>) -> Result<bool, CoreError> {
    file_matches_with(path, algo, hex, size, |_| Ok(()))
}

fn file_matches_with(
    path: &Path,
    algo: i32,
    hex: &str,
    size: Option<u64>,
    mut on_bytes: impl FnMut(u64) -> Result<(), CoreError>,
) -> Result<bool, CoreError> {
    on_bytes(0)?;
    use std::io::Read;
    let Some(metadata) = safety::regular_metadata(path)? else {
        return Ok(false);
    };
    if size.is_some_and(|expected| metadata.len() != expected) {
        return Ok(false);
    }
    let mut file = safety::read_file(path)?;
    let mut hasher = Hasher::for_algo(algo)?;
    let mut buffer = [0u8; HASH_READ_BYTES];
    let mut length = 0u64;
    loop {
        on_bytes(length)?;
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        length += read as u64;
        on_bytes(length)?;
        if size.is_some_and(|expected| length > expected) {
            return Ok(false);
        }
    }
    Ok(size.is_none_or(|expected| length == expected) && hasher.finalize_hex() == hex)
}

fn content_matches(path: &Path, entry: &OwnedEntry) -> bool {
    let algo = if entry.algo == HashAlgo::Unspecified as i32 {
        HashAlgo::Blake3 as i32
    } else {
        entry.algo
    };
    file_matches(
        path,
        algo,
        &entry.object_hash,
        (entry.size != 0).then_some(entry.size),
    )
    .unwrap_or(false)
}

pub fn discard_installed(
    profile_dir: &Path,
    state_dir: &Path,
    cas_dir: &Path,
    paths: &[String],
) -> Result<u64, CoreError> {
    let ledger = match read_ledger(&state_dir.join(LEDGER_FILE)) {
        Ok(ledger) => ledger,
        Err(_) if paths == [format!(".laminara/{LEDGER_FILE}")] => {
            recover_ledger(profile_dir, state_dir)?;
            return Ok(0);
        }
        Err(error) => return Err(error),
    };
    let mut checked = Vec::with_capacity(paths.len());
    for path in paths {
        validate_manifest_path(path)?;
        let entry = ledger
            .get(path)
            .ok_or_else(|| CoreError::Sync(format!("файл не принадлежит лаунчеру: {path}")))?;
        if entry.class == FilePolicy::UserWritable as i32
            || entry.released
            || FilePolicy::try_from(entry.class).is_err()
        {
            return Err(CoreError::Sync(format!(
                "нельзя удалить пользовательский файл: {path}"
            )));
        }
        let target = profile_dir.join(path);
        safety::check_parents(profile_dir, &target, false)?;
        safety::regular_metadata(&target)?;
        let value = hex::decode(&entry.object_hash)
            .map_err(|_| CoreError::Sync(format!("неверный хеш в журнале владения: {path}")))?;
        let algo = if entry.algo == HashAlgo::Unspecified as i32 {
            HashAlgo::Blake3 as i32
        } else {
            entry.algo
        };
        let cached = cas_dir.join(object_key(algo, &value)?);
        safety::check_parents(cas_dir, &cached, false)?;
        safety::regular_metadata(&cached)?;
        checked.push((target, cached));
    }
    let mut discarded = 0;
    for (target, cached) in checked {
        if safety::remove_file(&target)? {
            discarded += 1;
        }
        safety::remove_file(&cached)?;
    }
    Ok(discarded)
}

fn recover_ledger(profile_dir: &Path, state_dir: &Path) -> Result<(), CoreError> {
    use std::io::{Read, Write};
    let path = state_dir.join(LEDGER_FILE);
    safety::check_parents(profile_dir, &path, false)?;
    let mut file = safety::read_private(&path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    drop(file);
    if serde_json::from_slice::<Ledger>(&bytes).is_ok() {
        return Err(CoreError::Sync(
            "журнал владения изменился во время восстановления — повторите проверку".into(),
        ));
    }
    let mut backup = tempfile::Builder::new()
        .prefix(".lam-ledger-corrupt-")
        .tempfile_in(state_dir)?;
    backup.write_all(&bytes)?;
    backup.as_file().sync_all()?;
    let (_, backup_path) = backup
        .keep()
        .map_err(|error| CoreError::from(error.error))?;
    mark_unfinished(state_dir)?;
    save_ledger(&path, &Ledger::new())?;
    tracing::warn!(backup = %backup_path.display(), "повреждённый журнал сохранён, сборка будет синхронизирована заново");
    Ok(())
}

fn visit_cas_files(
    cas_dir: &Path,
    mut visit: impl FnMut(&Path) -> Result<(), CoreError>,
) -> Result<(), CoreError> {
    safety::check_parents(cas_dir, &cas_dir.join("entry"), false)?;
    let mut stack = vec![cas_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            if safety::is_link(&metadata)
                || entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .starts_with(".lam-")
            {
                continue;
            }
            if metadata.is_dir() {
                stack.push(path);
                continue;
            }
            if !metadata.is_file()
                || path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case(PARTIAL_SUFFIX))
            {
                continue;
            }
            safety::check_parents(cas_dir, &path, false)?;
            visit(&path)?;
        }
    }
    Ok(())
}

pub fn gc_cas(cas_dir: &Path, install_dir: &Path) -> Result<u64, CoreError> {
    safety::check_parents(install_dir, &install_dir.join("profile"), false)?;
    let mut referenced = HashSet::new();
    let entries = match std::fs::read_dir(install_dir) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(entries) = entries {
        for entry in entries {
            let entry = entry?;
            let profile = entry.path();
            let metadata = std::fs::symlink_metadata(&profile)?;
            if !metadata.is_dir() || safety::is_link(&metadata) {
                continue;
            }
            let ledger_path = profile.join(".laminara").join(LEDGER_FILE);
            safety::check_parents(&profile, &ledger_path, false)?;
            for owned in read_ledger(&ledger_path)?.values() {
                referenced.insert(owned.object_hash.to_lowercase());
            }
        }
    }
    let mut removed = 0;
    visit_cas_files(cas_dir, |path| {
        let name = path.file_name().unwrap().to_string_lossy();
        if !referenced.contains(name.as_ref()) && safety::remove_file(path)? {
            removed += 1;
        }
        Ok(())
    })?;
    Ok(removed)
}

pub fn scrub_cas(cas_dir: &Path) -> Result<(u64, u64), CoreError> {
    use std::io::Read;
    let mut checked = 0;
    let mut repaired = 0;
    visit_cas_files(cas_dir, |path| {
        let name = path.file_name().unwrap().to_string_lossy();
        let mut file = safety::read_file(path)?;
        let mut buffer = [0u8; HASH_READ_BYTES];
        let mut hasher = Hasher::for_algo(algo_from_cas_path(path, cas_dir))?;
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        drop(file);
        checked += 1;
        if hasher.finalize_hex() != name && safety::remove_file(path)? {
            repaired += 1;
        }
        Ok(())
    })?;
    Ok((checked, repaired))
}

fn algo_from_cas_path(path: &Path, cas_dir: &Path) -> i32 {
    let relative = path.strip_prefix(cas_dir).unwrap_or(path);
    match relative
        .components()
        .next()
        .and_then(|c| c.as_os_str().to_str())
    {
        Some("sha256") => HashAlgo::Sha256 as i32,
        Some("sha1") => HashAlgo::Sha1 as i32,
        _ => HashAlgo::Blake3 as i32,
    }
}

fn plan_user_writable(dest: &Path, previous: Option<&OwnedEntry>) -> (Action, bool) {
    if dest.symlink_metadata().is_ok() {
        return (Action::Leave, true);
    }
    if previous.map(|e| e.released).unwrap_or(false) {
        return (Action::Leave, true);
    }
    (Action::Seed, false)
}

fn plan_immutable(
    cas_dir: &Path,
    hash: &Hash,
    size: u64,
    hex: &str,
    dest: &Path,
    executable: bool,
    previous: Option<&OwnedEntry>,
    on_bytes: impl FnMut(u64) -> Result<(), CoreError>,
) -> Result<Action, CoreError> {
    let cas_path = cas_dir.join(object_key(hash.algo, &hash.value)?);
    let Some(dest_meta) = safety::regular_metadata(dest)? else {
        return Ok(Action::Link);
    };
    if !is_read_only(&dest_meta) || dest_meta.len() != size {
        return Ok(Action::Link);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if dest_meta.permissions().mode() & 0o111 != object_mode(executable) & 0o111 {
            return Ok(Action::Link);
        }
    }
    #[cfg(not(unix))]
    let _ = executable;
    if same_file(dest, &cas_path) || has_hardlinks(dest, &dest_meta)? {
        return Ok(Action::Link);
    }
    if previous.is_some_and(|entry| {
        entry.placement == Placement::Copy && entry.object_hash == hex && !entry.released
    }) && file_matches_with(dest, hash.algo, hex, Some(size), on_bytes)?
    {
        Ok(Action::Skip)
    } else {
        Ok(Action::Link)
    }
}

fn prune(
    profile_dir: &Path,
    previous: &Ledger,
    current: &HashSet<String>,
    exclusions: &[String],
    verify: &[String],
    directory_hints: &[String],
) -> Result<u64, CoreError> {
    let aliases: HashMap<_, _> = current
        .iter()
        .map(|path| (path.to_uppercase(), path))
        .collect();
    let mut targets = Vec::new();
    for (path, entry) in previous {
        validate_manifest_path(path)?;
        if current.contains(path)
            || entry.class == FilePolicy::UserWritable as i32
            || entry.released
        {
            continue;
        }
        // Исключённые пути не учитываются ни в каких проверках: не удаляем.
        if crate::pattern::matches_any(path, exclusions) {
            continue;
        }
        let target = profile_dir.join(path);
        safety::check_parents(profile_dir, &target, false)?;
        safety::regular_metadata(&target)?;
        if let Some(current_path) = aliases.get(&path.to_uppercase()) {
            let installed = profile_dir.join(current_path);
            safety::check_parents(profile_dir, &installed, false)?;
            safety::regular_metadata(&installed)?;
            if safety::same_entry(&target, &installed)? {
                continue;
            }
        }
        targets.push(target);
    }
    let mut pruned = 0;
    for target in targets {
        if safety::remove_file(&target)? {
            pruned += 1;
        }
    }
    // Зеркальная чистка зон liveVerify: папка, указанная в группе,
    // обязана прийти клиенту в том виде, в каком лежит на сервере.
    pruned += prune_unmanaged(
        profile_dir,
        current,
        &aliases,
        exclusions,
        verify,
        directory_hints,
    )?;
    Ok(pruned)
}

/// Убирает из зон liveVerify чужие файлы и пустые папки, которых нет
/// на сервере. Леджер знает только файлы, ставшие самим лаунчером, поэтому
/// подкинутый игроком в защищаемую папку файл иначе переживал бы каждую
/// синхронизацию — и игра падала бы от живой проверки снова и снова.
fn prune_unmanaged(
    profile_dir: &Path,
    current: &HashSet<String>,
    aliases: &HashMap<String, &String>,
    exclusions: &[String],
    verify: &[String],
    directory_hints: &[String],
) -> Result<u64, CoreError> {
    if verify.is_empty() {
        return Ok(0);
    }
    let hints: HashSet<&str> = directory_hints.iter().map(String::as_str).collect();
    let mut pruned = 0;
    for root in verify_prune_roots(profile_dir, current, verify, directory_hints) {
        pruned += prune_unmanaged_dir(
            profile_dir, &root, current, aliases, exclusions, verify, &hints,
        )?;
    }
    Ok(pruned)
}

/// Корни обхода зон проверки: верхние каталоги файлов манифеста,
/// сами подсказки и литеральные префиксы шаблонов вида `mods/`.
/// Шаблон с ведущим `**` может накрыть что угодно — тогда обходим
/// весь профиль, иначе чужой файл в такой зоне уходил бы только
/// в живую проверку и снова приводил к циклу крашей.
fn verify_prune_roots(
    profile_dir: &Path,
    current: &HashSet<String>,
    verify: &[String],
    directory_hints: &[String],
) -> Vec<PathBuf> {
    let mut tops: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut whole_profile = false;
    for pattern in verify {
        if let Some(prefix) = literal_folder_prefix(pattern) {
            tops.insert(prefix);
        } else if pattern.trim() == "**" || pattern.trim().starts_with("**/") {
            whole_profile = true;
        }
    }
    for path in current {
        if crate::pattern::matches_any(path, verify) {
            if let Some(top) = path.split('/').next() {
                tops.insert(top.to_string());
            }
        }
    }
    for hint in directory_hints {
        if let Some(top) = hint.split('/').next() {
            tops.insert(top.to_string());
        }
    }
    let mut roots: Vec<PathBuf> = tops
        .into_iter()
        .map(|top| profile_dir.join(top))
        .filter(|root| {
            std::fs::symlink_metadata(root)
                .is_ok_and(|metadata| metadata.is_dir() && !safety::is_link(&metadata))
        })
        .collect();
    if whole_profile {
        roots.push(profile_dir.to_path_buf());
    }
    roots
}

/// Литеральный префикс шаблона-папки: `mods/` → `mods`,
/// `config/anticheat/**` → `config/anticheat`. Маски (`**/x/**`,
/// `screenshots/*.png`) и точечные файлы дают `None` — это не конкретная
/// папка, зеркальная чистка на них не распространяется.
fn literal_folder_prefix(pattern: &str) -> Option<String> {
    let pattern = pattern.trim();
    let body = if let Some(rest) = pattern.strip_suffix("/**") {
        rest.to_string()
    } else if let Some(rest) = pattern.strip_suffix('/') {
        rest.to_string()
    } else {
        return None;
    };
    if body.is_empty() || body.contains('*') || body.split('/').any(str::is_empty) {
        return None;
    }
    Some(body)
}

fn relative_of(profile_dir: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(profile_dir).ok()?;
    let text = relative.to_str()?.replace('\\', "/");
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn prune_unmanaged_dir(
    profile_dir: &Path,
    dir: &Path,
    current: &HashSet<String>,
    aliases: &HashMap<String, &String>,
    exclusions: &[String],
    verify: &[String],
    hints: &HashSet<&str>,
) -> Result<u64, CoreError> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(0);
    };
    let mut pruned = 0;
    let mut survivors = false;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(relative) = relative_of(profile_dir, &path) else {
            survivors = true;
            continue;
        };
        // Клиентское состояние лаунчера не трогаем никогда.
        if relative == ".laminara" || relative.starts_with(".laminara/") {
            survivors = true;
            continue;
        }
        // DirEntry::metadata не следует по ссылкам — это lstat.
        let Ok(metadata) = entry.metadata() else {
            survivors = true;
            continue;
        };
        if safety::is_link(&metadata) {
            // Ссылки не удаляем и внутрь не ходим.
            survivors = true;
            continue;
        }
        if metadata.is_dir() {
            if crate::pattern::matches_any(&relative, exclusions) {
                survivors = true;
                continue;
            }
            pruned += prune_unmanaged_dir(
                profile_dir, &path, current, aliases, exclusions, verify, hints,
            )?;
            if std::fs::symlink_metadata(&path).is_ok() {
                survivors = true;
            }
            continue;
        }
        if !metadata.is_file() {
            survivors = true;
            continue;
        }
        // Файл из манифеста (в том числе в другом регистре — тот же файл
        // на регистронезависимых файловых системах) остаётся на месте.
        let known = current.contains(&relative)
            || aliases
                .get(&relative.to_uppercase())
                .is_some_and(|canonical| {
                    safety::same_entry(&path, &profile_dir.join(canonical)).unwrap_or(false)
                });
        if known {
            survivors = true;
            continue;
        }
        // Исключённые пути не учитываются ни в каких проверках.
        if crate::pattern::matches_any(&relative, exclusions) {
            survivors = true;
            continue;
        }
        if crate::pattern::matches_any(&relative, verify) {
            // Чужой файл в проверяемой папке: снести до запуска игры.
            safety::check_parents(profile_dir, &path, false)?;
            safety::regular_metadata(&path)?;
            if safety::remove_file(&path)? {
                pruned += 1;
            }
            continue;
        }
        survivors = true;
    }
    if !survivors {
        if let Some(relative) = relative_of(profile_dir, dir) {
            let removable = crate::pattern::matches_any(&relative, verify)
                && !crate::pattern::matches_any(&relative, exclusions)
                && !hints.contains(relative.as_str())
                && relative != ".laminara";
            if removable && safety::remove_dir(dir)? {
                pruned += 1;
            }
        }
    }
    Ok(pruned)
}

/// Создаёт пустые папки liveVerify-групп по подсказкам сервера:
/// файлы манифеста задают только непустые каталоги, а зеркальность
/// требует и пустых — ровно как на сервере.
fn materialize_directory_hints(
    profile_dir: &Path,
    directory_hints: &[String],
    current: &HashSet<String>,
) -> Result<(), CoreError> {
    for hint in directory_hints {
        validate_manifest_path(hint)?;
        if current.contains(hint) {
            return Err(CoreError::Sync(format!(
                "подсказка папки {hint} совпадает с файлом манифеста"
            )));
        }
        let target = profile_dir.join(hint);
        safety::check_parents(profile_dir, &target, true)?;
        std::fs::create_dir_all(&target).map_err(|error| {
            CoreError::Sync(format!(
                "не создать папку группы {}: {error}",
                target.display()
            ))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn immutable_profiles_do_not_share_writable_inodes() {
        let temp = tempfile::tempdir().unwrap();
        let object = temp.path().join("object");
        let a = temp.path().join("A/mod.jar");
        let b = temp.path().join("B/mod.jar");
        std::fs::write(&object, b"original").unwrap();
        set_mode(&object, 0o444);

        let placement_a = materialize_immutable(temp.path(), &object, &a, true).unwrap();
        let placement_b = materialize_immutable(temp.path(), &object, &b, false).unwrap();
        #[cfg(unix)]
        let a_permissions = std::fs::metadata(&a).unwrap().permissions();
        #[cfg(unix)]
        let b_permissions = std::fs::metadata(&b).unwrap().permissions();
        set_mode(&a, 0o644);
        std::fs::write(&a, b"modified").unwrap();

        assert_eq!(std::fs::read(&object).unwrap(), b"original");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(a_permissions.mode() & 0o777, 0o555);
            assert_eq!(b_permissions.mode() & 0o777, 0o444);
        }
        assert_eq!(placement_a, Placement::Copy);
        assert_eq!(placement_b, Placement::Copy);
        assert!(!same_file(&a, &object));
        assert!(!same_file(&b, &object));
        assert!(!same_file(&a, &b));
        assert_eq!(std::fs::read(&b).unwrap(), b"original");
        assert!(is_read_only(&std::fs::metadata(&object).unwrap()));
        assert!(is_read_only(&std::fs::metadata(&b).unwrap()));
    }

    #[tokio::test]
    async fn sync_detaches_legacy_hardlinks_and_then_reuses_private_copies() {
        for (has_ledger, replaced_cache) in [(false, false), (true, false), (true, true)] {
            let temp = tempfile::tempdir().unwrap();
            let content = b"original";
            let hash = blake3::hash(content);
            let hex = hash.to_hex().to_string();
            let object = temp
                .path()
                .join("objects")
                .join(object_key(HashAlgo::Blake3 as i32, hash.as_bytes()).unwrap());
            let dest = temp.path().join("build/mods/a.jar");
            let other = temp.path().join("other.jar");
            let state = temp.path().join("build/.laminara");
            std::fs::create_dir_all(object.parent().unwrap()).unwrap();
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::create_dir_all(&state).unwrap();
            std::fs::write(&object, content).unwrap();
            std::fs::hard_link(&object, &dest).unwrap();
            std::fs::hard_link(&object, &other).unwrap();
            set_mode(&object, 0o444);
            if has_ledger {
                let ledger = Ledger::from([(
                    "mods/a.jar".into(),
                    OwnedEntry {
                        object_hash: hex,
                        class: FilePolicy::Unspecified as i32,
                        placement: Placement::Hardlink,
                        released: false,
                        size: content.len() as u64,
                        algo: HashAlgo::Blake3 as i32,
                    },
                )]);
                save_ledger(&state.join(LEDGER_FILE), &ledger).unwrap();
            }
            if replaced_cache {
                std::fs::rename(&object, temp.path().join("old-object")).unwrap();
                std::fs::write(&object, content).unwrap();
                set_mode(&object, 0o444);
            }
            let manifest = one_file_manifest("mods/a.jar", content);
            let (first, _) = sync_one("http://127.0.0.1:1", temp.path(), &manifest).await;
            let first = first.unwrap();
            assert_eq!(first.downloaded, 0);
            assert_eq!(first.linked, 1);
            assert!(!same_file(&object, &dest));
            assert!(!same_file(&other, &dest));
            assert_eq!(
                read_ledger(&state.join(LEDGER_FILE)).unwrap()["mods/a.jar"].placement,
                Placement::Copy
            );

            let (second, _) = sync_one("http://127.0.0.1:1", temp.path(), &manifest).await;
            let second = second.unwrap();
            assert_eq!(second.linked, 0);
            assert_eq!(second.downloaded, 0);
            assert_eq!(second.skipped, 1);
            set_mode(&dest, 0o644);
            std::fs::write(&dest, b"modified").unwrap();
            assert_eq!(std::fs::read(&object).unwrap(), content);
            assert_eq!(std::fs::read(&other).unwrap(), content);
        }
    }

    #[tokio::test]
    async fn immutable_profiles_share_downloads_but_not_files() {
        let content = b"shared download".to_vec();
        let server = object_server(content.clone(), vec![Reply::Serve]).await;
        let manifest = one_file_manifest("mods/a.jar", &content);
        super::live::check_cross_build_isolation(
            &Transport::default(),
            &server.base_url,
            &manifest,
        )
        .await;
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn executable_permissions_are_updated_without_another_download() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let content = b"java executable".to_vec();
        let server = object_server(content.clone(), vec![Reply::Serve]).await;
        let mut manifest = one_file_manifest("runtime/java", &content);
        for executable in [false, true, false] {
            manifest.files[0].executable = executable;
            let (outcome, _) = sync_one(&server.base_url, temp.path(), &manifest).await;
            outcome.unwrap();
            let dest = temp.path().join("build/runtime/java");
            assert_eq!(
                std::fs::metadata(dest).unwrap().permissions().mode() & 0o777,
                if executable { 0o555 } else { 0o444 }
            );
        }
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn releasing_a_legacy_hardlink_preserves_player_bytes_and_detaches_it() {
        let temp = tempfile::tempdir().unwrap();
        let expected = b"defaults";
        let hash = blake3::hash(expected);
        let object = temp
            .path()
            .join("objects")
            .join(object_key(HashAlgo::Blake3 as i32, hash.as_bytes()).unwrap());
        let dest = temp.path().join("build/options.txt");
        let state = temp.path().join("build/.laminara");
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(&object, b"player settings").unwrap();
        std::fs::hard_link(&object, &dest).unwrap();
        set_mode(&object, 0o444);
        let ledger = Ledger::from([(
            "options.txt".into(),
            OwnedEntry {
                object_hash: hash.to_hex().to_string(),
                class: FilePolicy::Unspecified as i32,
                placement: Placement::Hardlink,
                released: false,
                size: expected.len() as u64,
                algo: HashAlgo::Blake3 as i32,
            },
        )]);
        save_ledger(&state.join(LEDGER_FILE), &ledger).unwrap();
        let mut manifest = one_file_manifest("options.txt", expected);
        manifest.files[0].policy = FilePolicy::UserWritable as i32;

        let (outcome, _) = sync_one("http://127.0.0.1:1", temp.path(), &manifest).await;
        assert_eq!(outcome.unwrap().downloaded, 0);
        assert_eq!(std::fs::read(&dest).unwrap(), b"player settings");
        assert!(!same_file(&dest, &object));
        assert!(!is_read_only(&std::fs::metadata(&dest).unwrap()));
        let released = &read_ledger(&state.join(LEDGER_FILE)).unwrap()["options.txt"];
        assert_eq!(released.placement, Placement::Copy);
        assert!(released.released);
        std::fs::write(&dest, b"new settings").unwrap();
        assert_eq!(std::fs::read(&object).unwrap(), b"player settings");
    }

    #[tokio::test]
    async fn a_shared_file_marked_as_a_copy_is_detached_even_after_the_cache_changed() {
        for writable in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let content = b"old settings";
            let dest = temp.path().join("build/settings.cfg");
            let other = temp.path().join("other.cfg");
            let state = temp.path().join("build/.laminara");
            std::fs::create_dir_all(&state).unwrap();
            std::fs::write(&dest, content).unwrap();
            std::fs::hard_link(&dest, &other).unwrap();
            let hash = blake3::hash(content);
            let policy = if writable {
                FilePolicy::UserWritable
            } else {
                FilePolicy::Unspecified
            };
            let ledger = Ledger::from([(
                "settings.cfg".into(),
                OwnedEntry {
                    object_hash: hash.to_hex().to_string(),
                    class: policy as i32,
                    placement: Placement::Copy,
                    released: writable,
                    size: content.len() as u64,
                    algo: HashAlgo::Blake3 as i32,
                },
            )]);
            save_ledger(&state.join(LEDGER_FILE), &ledger).unwrap();
            let mut manifest = one_file_manifest("settings.cfg", content);
            manifest.files[0].policy = policy as i32;
            let object = temp
                .path()
                .join("objects")
                .join(object_key(HashAlgo::Blake3 as i32, hash.as_bytes()).unwrap());
            std::fs::create_dir_all(object.parent().unwrap()).unwrap();
            std::fs::write(&object, content).unwrap();
            if !writable {
                set_mode(&dest, 0o444);
            }

            let (outcome, _) = sync_one("http://127.0.0.1:1", temp.path(), &manifest).await;
            assert_eq!(outcome.unwrap().downloaded, 0);
            assert!(!same_file(&dest, &other));
            set_mode(&dest, 0o644);
            std::fs::write(&dest, b"new settings").unwrap();
            assert_eq!(std::fs::read(&other).unwrap(), content);
            assert_eq!(std::fs::read(&object).unwrap(), content);
        }
    }

    #[tokio::test]
    async fn migration_does_not_recreate_a_removed_user_writable_file() {
        let temp = tempfile::tempdir().unwrap();
        let content = b"defaults";
        let hash = blake3::hash(content);
        let state = temp.path().join("build/.laminara");
        std::fs::create_dir_all(&state).unwrap();
        let ledger = Ledger::from([(
            "options.txt".into(),
            OwnedEntry {
                object_hash: hash.to_hex().to_string(),
                class: FilePolicy::UserWritable as i32,
                placement: Placement::Copy,
                released: true,
                size: content.len() as u64,
                algo: HashAlgo::Blake3 as i32,
            },
        )]);
        save_ledger(&state.join(LEDGER_FILE), &ledger).unwrap();
        let mut manifest = one_file_manifest("options.txt", content);
        manifest.files[0].policy = FilePolicy::UserWritable as i32;

        let (outcome, _) = sync_one("http://127.0.0.1:1", temp.path(), &manifest).await;
        let outcome = outcome.unwrap();
        assert_eq!(outcome.downloaded, 0);
        assert_eq!(outcome.linked, 0);
        assert!(!temp.path().join("build/options.txt").exists());
        assert!(read_ledger(&state.join(LEDGER_FILE)).unwrap()["options.txt"].released);
    }

    #[test]
    fn user_writable_is_private_per_build() {
        let tmp = tempfile::tempdir().unwrap();
        let cas_obj = tmp.path().join("cas-options");
        std::fs::write(&cas_obj, b"default-keybinds").unwrap();

        let a = tmp.path().join("A/options.txt");
        let b = tmp.path().join("B/options.txt");

        materialize_writable(tmp.path(), &cas_obj, &a, false).unwrap();
        materialize_writable(tmp.path(), &cas_obj, &b, false).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_ne!(
                std::fs::metadata(&a).unwrap().ino(),
                std::fs::metadata(&b).unwrap().ino(),
                "each build must get its OWN private options.txt inode, not a shared one"
            );
        }
        assert_eq!(std::fs::read(&a).unwrap(), b"default-keybinds");

        std::fs::write(&a, b"layout-A").unwrap();
        std::fs::write(&b, b"layout-B").unwrap();

        assert!(matches!(plan_user_writable(&a, None).0, Action::Leave));
        assert!(matches!(plan_user_writable(&b, None).0, Action::Leave));

        assert_eq!(
            std::fs::read(&a).unwrap(),
            b"layout-A",
            "build A keeps its own keybinds"
        );
        assert_eq!(
            std::fs::read(&b).unwrap(),
            b"layout-B",
            "build B keeps its own keybinds"
        );
        assert_eq!(
            std::fs::read(&cas_obj).unwrap(),
            b"default-keybinds",
            "shared CAS object untouched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_write_through_a_symlinked_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("profile");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("mods")).unwrap();

        let err = ensure_safe_parents(&root, &root.join("mods/evil.jar")).unwrap_err();
        assert!(format!("{err}").contains("symlink"), "{err}");
        assert!(!outside.join("evil.jar").exists());
    }

    #[test]
    fn creates_missing_parents_inside_the_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        ensure_safe_parents(&root, &root.join("a/b/c/file.jar")).unwrap();
        assert!(root.join("a/b/c").is_dir());
    }

    #[tokio::test]
    async fn an_object_that_lands_in_the_cas_is_read_only() {
        let tmp = tempfile::tempdir().unwrap();
        let cas_path = tmp.path().join("object");
        let partial = partial_path(&cas_path);
        std::fs::write(&partial, b"object").unwrap();

        let value = blake3::hash(b"object").as_bytes().to_vec();
        let wanted = Wanted {
            hex: hex::encode(&value),
            algo: HashAlgo::Blake3 as i32,
            value,
            executable: false,
            size: 6,
            path: "object".into(),
        };
        finish_object(&partial, &cas_path, &wanted, &CancellationToken::new())
            .await
            .unwrap();

        let meta = std::fs::metadata(&cas_path).unwrap();
        assert!(
            is_read_only(&meta),
            "объект в CAS должен быть только для чтения, иначе проверка целостности назовёт битым весь клиент"
        );
    }

    #[test]
    fn materialization_does_not_remove_existing_staging_names() {
        for writable in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let dest = temp.path().join("settings.cfg");
            let object = temp.path().join("object");
            let kind = if writable { "seed" } else { "link" };
            let occupied = temp.path().join(format!(
                ".lam-{kind}-settings.cfg-{}",
                dest.as_os_str().len()
            ));
            std::fs::write(&object, b"new settings").unwrap();
            std::fs::write(&dest, b"old settings").unwrap();
            std::fs::write(&occupied, b"unrelated settings").unwrap();

            if writable {
                materialize_writable(temp.path(), &object, &dest, false).unwrap();
            } else {
                materialize_immutable(temp.path(), &object, &dest, false).unwrap();
            }

            assert_eq!(std::fs::read(&dest).unwrap(), b"new settings");
            assert_eq!(std::fs::read(&occupied).unwrap(), b"unrelated settings");
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 3);
        }
    }

    #[test]
    fn failed_materialization_keeps_existing_files_and_cleans_staging() {
        for writable in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let dest = temp.path().join("settings.cfg");
            let object = temp.path().join("missing");
            std::fs::write(&dest, b"old settings").unwrap();

            let result = if writable {
                materialize_writable(temp.path(), &object, &dest, false)
            } else {
                materialize_immutable(temp.path(), &object, &dest, false).map(|_| ())
            };

            assert!(result.is_err());
            assert_eq!(std::fs::read(&dest).unwrap(), b"old settings");
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn failed_rollback_does_not_overwrite_a_file_that_appeared_at_the_destination() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("options.txt");
        let replacement = temp.path().join("replacement");
        std::fs::write(&dest, b"old settings").unwrap();
        std::fs::write(&replacement, b"new settings").unwrap();
        let mut calls = 0;

        let error = replace_file_with(&replacement, &dest, |from, to| {
            calls += 1;
            match calls {
                1 => Err(std::io::ErrorKind::PermissionDenied.into()),
                3 => {
                    std::fs::write(&dest, b"other settings").unwrap();
                    Err(std::io::ErrorKind::PermissionDenied.into())
                }
                _ => std::fs::rename(from, to),
            }
        })
        .unwrap_err();

        let backup = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_dir())
            .unwrap()
            .join("original");
        assert_eq!(calls, 3);
        assert_eq!(std::fs::read(&dest).unwrap(), b"other settings");
        assert_eq!(std::fs::read(&backup).unwrap(), b"old settings");
        assert_eq!(std::fs::read(&replacement).unwrap(), b"new settings");
        assert!(
            error.to_string().contains(&backup.display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn failed_replace_preserves_existing_file() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("options.txt");
        std::fs::write(&dest, b"player settings").unwrap();
        set_mode(&dest, 0o444);

        assert!(replace_file(&temp.path().join("missing"), &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"player settings");
        assert!(is_read_only(&std::fs::metadata(&dest).unwrap()));
    }

    #[test]
    fn refuses_a_directory_as_a_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("options.txt");
        let replacement = temp.path().join("replacement");
        std::fs::write(&dest, b"player settings").unwrap();
        std::fs::create_dir(&replacement).unwrap();

        assert!(replace_file(&replacement, &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"player settings");
        assert!(replacement.is_dir());
    }

    #[test]
    fn replacement_fallback_preserves_the_original_until_placement_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("options.txt");
        let replacement = temp.path().join("replacement");
        std::fs::write(&dest, b"old settings").unwrap();
        std::fs::write(&replacement, b"new settings").unwrap();
        let mut calls = 0;

        replace_file_with(&replacement, &dest, |from, to| {
            calls += 1;
            if calls == 1 {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            if calls == 3 {
                let backups: Vec<_> = std::fs::read_dir(temp.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| path.is_dir())
                    .collect();
                assert_eq!(backups.len(), 1);
                assert_eq!(
                    std::fs::read(backups[0].join("original")).unwrap(),
                    b"old settings"
                );
            }
            std::fs::rename(from, to)
        })
        .unwrap();

        assert_eq!(calls, 3);
        assert_eq!(std::fs::read(&dest).unwrap(), b"new settings");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_preservation_keeps_both_files_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("options.txt");
        let replacement = temp.path().join("replacement");
        std::fs::write(&dest, b"old settings").unwrap();
        std::fs::write(&replacement, b"new settings").unwrap();

        let result = replace_file_with(&replacement, &dest, |_, _| {
            Err(std::io::ErrorKind::PermissionDenied.into())
        });

        assert!(result.is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"old settings");
        assert_eq!(std::fs::read(&replacement).unwrap(), b"new settings");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 2);
    }

    #[test]
    fn failed_placement_restores_the_original() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("options.txt");
        let replacement = temp.path().join("replacement");
        std::fs::write(&dest, b"old settings").unwrap();
        std::fs::write(&replacement, b"new settings").unwrap();
        let mut calls = 0;

        let result = replace_file_with(&replacement, &dest, |from, to| {
            calls += 1;
            match calls {
                1 | 3 => Err(std::io::ErrorKind::PermissionDenied.into()),
                _ => std::fs::rename(from, to),
            }
        });

        assert!(result.is_err());
        assert_eq!(calls, 4);
        assert_eq!(std::fs::read(&dest).unwrap(), b"old settings");
        assert_eq!(std::fs::read(&replacement).unwrap(), b"new settings");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 2);
    }

    #[test]
    fn failed_rollback_keeps_a_named_backup_and_does_not_overwrite_previous_backups() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("options.txt");
        let replacement = temp.path().join("replacement");
        let previous = temp.path().join(".lam-old-previous");
        std::fs::create_dir(&previous).unwrap();
        std::fs::write(previous.join("original"), b"previous settings").unwrap();
        std::fs::write(&dest, b"old settings").unwrap();
        std::fs::write(&replacement, b"new settings").unwrap();
        let mut calls = 0;

        let error = replace_file_with(&replacement, &dest, |from, to| {
            calls += 1;
            if calls == 2 {
                std::fs::rename(from, to)
            } else {
                Err(std::io::ErrorKind::PermissionDenied.into())
            }
        })
        .unwrap_err();

        assert_eq!(calls, 4);
        let backup = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_dir() && *path != previous)
            .unwrap()
            .join("original");
        assert!(
            error.to_string().contains(&backup.display().to_string()),
            "{error}"
        );
        assert_eq!(std::fs::read(&backup).unwrap(), b"old settings");
        assert_eq!(
            std::fs::read(previous.join("original")).unwrap(),
            b"previous settings"
        );
        assert_eq!(std::fs::read(&replacement).unwrap(), b"new settings");
    }

    #[test]
    fn replaces_a_read_only_file() {
        let tmp = tempfile::tempdir().unwrap();
        let cas_obj = tmp.path().join("obj");
        std::fs::write(&cas_obj, b"v2").unwrap();
        let dest = tmp.path().join("dest.jar");
        std::fs::write(&dest, b"v1").unwrap();
        set_mode(&dest, 0o444);

        materialize_immutable(tmp.path(), &cas_obj, &dest, false).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"v2");
    }

    #[test]
    fn a_file_edited_in_place_is_caught() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let state = profile.join(".laminara");
        std::fs::create_dir_all(&state).unwrap();

        let jar = profile.join("mods/signed.jar");
        std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
        let original = b"jar with a signature inside".to_vec();
        std::fs::write(&jar, &original).unwrap();
        set_mode(&jar, 0o444);

        let mut hasher = Hasher::for_algo(HashAlgo::Blake3 as i32).unwrap();
        hasher.update(&original);
        let mut ledger: Ledger = BTreeMap::new();
        ledger.insert(
            "mods/signed.jar".into(),
            OwnedEntry {
                object_hash: hasher.finalize_hex(),
                class: FilePolicy::Unspecified as i32,
                placement: Placement::Hardlink,
                released: false,
                size: original.len() as u64,
                algo: HashAlgo::Blake3 as i32,
            },
        );
        save_ledger(&state.join(LEDGER_FILE), &ledger).unwrap();

        assert!(verify_installed(&profile, &state).is_empty());
        assert!(verify_contents(&profile, &state).is_empty());

        set_mode(&jar, 0o644);
        std::fs::write(&jar, b"jar with the signature stripped").unwrap();
        set_mode(&jar, 0o444);

        assert_eq!(
            verify_installed(&profile, &state),
            vec!["mods/signed.jar".to_string()],
            "антивирус переписал файл — размер разошёлся, проверка обязана это увидеть"
        );

        set_mode(&jar, 0o644);
        let mut same_length = original.clone();
        *same_length.last_mut().unwrap() = b'!';
        std::fs::write(&jar, &same_length).unwrap();
        set_mode(&jar, 0o444);

        assert_eq!(
            verify_installed(&profile, &state),
            vec!["mods/signed.jar".to_string()],
            "подмена той же длины ловится и быстрой проверкой: у jar всегда сверяется содержимое"
        );
        assert_eq!(
            verify_contents(&profile, &state),
            vec!["mods/signed.jar".to_string()],
            "полная проверка обязана поймать подмену той же длины"
        );
    }

    #[test]
    fn an_asset_of_the_same_size_is_not_rehashed_on_every_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let state = profile.join(".laminara");
        std::fs::create_dir_all(&state).unwrap();

        let asset = profile.join("assets/objects/ab/abcdef");
        std::fs::create_dir_all(asset.parent().unwrap()).unwrap();
        std::fs::write(&asset, b"sound").unwrap();
        set_mode(&asset, 0o444);

        let mut ledger: Ledger = BTreeMap::new();
        ledger.insert(
            "assets/objects/ab/abcdef".into(),
            OwnedEntry {
                object_hash: "не тот хеш".into(),
                class: FilePolicy::Unspecified as i32,
                placement: Placement::Hardlink,
                released: false,
                size: 5,
                algo: HashAlgo::Blake3 as i32,
            },
        );
        save_ledger(&state.join(LEDGER_FILE), &ledger).unwrap();

        assert!(
            verify_installed(&profile, &state).is_empty(),
            "ассеты перед каждым запуском не пересчитываются — иначе старт упрётся в диск"
        );
        assert_eq!(verify_contents(&profile, &state).len(), 1);
    }

    #[test]
    fn discarding_a_broken_file_drops_its_legacy_object_too() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let state = profile.join(".laminara");
        let cas = tmp.path().join("objects");
        std::fs::create_dir_all(&state).unwrap();

        let value = blake3::hash(b"payload").as_bytes().to_vec();
        let hex = hex::encode(&value);
        let object = cas.join(object_key(HashAlgo::Blake3 as i32, &value).unwrap());
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(&object, b"payload").unwrap();
        set_mode(&object, 0o444);

        let jar = profile.join("mods/broken.jar");
        std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
        std::fs::write(&jar, b"payload").unwrap();
        set_mode(&jar, 0o444);

        let mut ledger: Ledger = BTreeMap::new();
        ledger.insert(
            "mods/broken.jar".into(),
            OwnedEntry {
                object_hash: hex,
                class: FilePolicy::Unspecified as i32,
                placement: Placement::Hardlink,
                released: false,
                size: 7,
                algo: 0,
            },
        );
        save_ledger(&state.join(LEDGER_FILE), &ledger).unwrap();

        let discarded =
            discard_installed(&profile, &state, &cas, &["mods/broken.jar".to_string()]).unwrap();

        assert_eq!(discarded, 1);
        assert!(!jar.exists(), "испорченный файл удалён");
        assert!(
            !object.exists(),
            "объект тоже удалён, иначе синхронизация снова разложит ту же порчу"
        );
    }

    #[test]
    fn verify_installed_reports_missing_and_writable_immutables() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let state = profile.join(".laminara");
        std::fs::create_dir_all(&state).unwrap();

        let present = profile.join("mods/ok.jar");
        std::fs::create_dir_all(present.parent().unwrap()).unwrap();
        std::fs::write(&present, b"x").unwrap();
        set_mode(&present, 0o444);

        let tampered = profile.join("mods/tampered.jar");
        std::fs::write(&tampered, b"x").unwrap();

        let user = profile.join("options.txt");
        std::fs::write(&user, b"x").unwrap();

        let mut of_x = Hasher::for_algo(HashAlgo::Blake3 as i32).unwrap();
        of_x.update(b"x");
        let hash_of_x = of_x.finalize_hex();

        let mut ledger: Ledger = BTreeMap::new();
        for (path, class) in [
            ("mods/ok.jar", FilePolicy::Unspecified as i32),
            ("mods/tampered.jar", FilePolicy::Unspecified as i32),
            ("mods/gone.jar", FilePolicy::Unspecified as i32),
            ("options.txt", FilePolicy::UserWritable as i32),
        ] {
            ledger.insert(
                path.to_string(),
                OwnedEntry {
                    object_hash: hash_of_x.clone(),
                    class,
                    placement: Placement::Hardlink,
                    released: false,
                    size: 0,
                    algo: HashAlgo::Blake3 as i32,
                },
            );
        }
        save_ledger(&state.join(LEDGER_FILE), &ledger).unwrap();

        let mut broken = verify_installed(&profile, &state);
        broken.sort();
        assert_eq!(
            broken,
            vec!["mods/gone.jar".to_string(), "mods/tampered.jar".to_string()]
        );
    }

    #[test]
    fn gc_cas_keeps_referenced_objects_only() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = tmp.path().join("objects/blake3/ab/cd");
        let install = tmp.path().join("games");
        std::fs::create_dir_all(&cas).unwrap();

        let kept = cas.join("aabb");
        let orphan = cas.join("ccdd");
        std::fs::write(&kept, b"k").unwrap();
        std::fs::write(&orphan, b"o").unwrap();

        let state = install.join("Survival/.laminara");
        std::fs::create_dir_all(&state).unwrap();
        let mut ledger: Ledger = BTreeMap::new();
        ledger.insert(
            "mods/a.jar".into(),
            OwnedEntry {
                object_hash: "aabb".into(),
                class: 0,
                placement: Placement::Hardlink,
                released: false,
                size: 0,
                algo: 0,
            },
        );
        save_ledger(&state.join(LEDGER_FILE), &ledger).unwrap();

        let removed = gc_cas(&tmp.path().join("objects"), &install).unwrap();
        assert_eq!(removed, 1);
        assert!(kept.exists(), "referenced object must survive");
        assert!(!orphan.exists(), "unreferenced object must be collected");
    }

    #[test]
    fn scrub_drops_corrupted_objects() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = tmp.path().join("blake3/ab/cd");
        std::fs::create_dir_all(&cas).unwrap();

        let good_bytes = b"healthy object";
        let good_name = blake3::hash(good_bytes).to_hex().to_string();
        let good = cas.join(&good_name);
        std::fs::write(&good, good_bytes).unwrap();

        let rotten = cas.join("deadbeefdeadbeef");
        std::fs::write(&rotten, b"corrupted").unwrap();

        let (checked, repaired) = scrub_cas(tmp.path()).unwrap();
        assert_eq!(checked, 2);
        assert_eq!(repaired, 1);
        assert!(good.exists(), "intact object must survive the scrub");
        assert!(!rotten.exists(), "corrupted object must be dropped");
    }

    #[tokio::test]
    async fn syncs_into_a_directory_that_does_not_exist_yet() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("fresh-install");
        let state = profile.join(".laminara");
        let cas = temp.path().join("objects");
        let outcome = sync(
            SyncPlan {
                transport: &Transport::default(),
                base_url: "http://127.0.0.1:1",
                profile_dir: &profile,
                state_dir: &state,
                cas_dir: &cas,
                manifest: &Manifest::default(),
                selection: &FeatureSelection::default(),
                max_parallel: 2,
                cancel: CancellationToken::new(),
            },
            |_| {},
        )
        .await
        .expect("an empty manifest must still lay out the profile");
        assert_eq!(outcome.downloaded, 0);
        assert!(profile.is_dir(), "the profile directory must be created");
        assert!(state.is_dir(), "the state directory must be created");
    }

    struct ObjectServer {
        base_url: String,
        requests: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[derive(Clone)]
    enum Reply {
        Serve,
        Cut(usize),
        Whole,
        Wrong(Vec<u8>),
        NotFound,
    }

    async fn object_server(content: Vec<u8>, script: Vec<Reply>) -> ObjectServer {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            let mut served = 0usize;
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if socket.read_exact(&mut byte).await.is_err() {
                        break;
                    }
                    head.push(byte[0]);
                }
                let text = String::from_utf8_lossy(&head).to_ascii_lowercase();
                seen.lock().unwrap().push(text.clone());
                let reply = script[served.min(script.len() - 1)].clone();
                served += 1;
                let requested = text.lines().find_map(|line| {
                    line.strip_prefix("range: bytes=")
                        .and_then(|range| range.trim_end_matches('-').parse::<usize>().ok())
                });
                let (status, extra, body, cut) = match reply {
                    Reply::NotFound => ("404 Not Found", String::new(), Vec::new(), None),
                    Reply::Wrong(body) => ("200 OK", String::new(), body, None),
                    Reply::Whole => ("200 OK", String::new(), content.clone(), None),
                    Reply::Serve | Reply::Cut(_) => {
                        let cut = match reply {
                            Reply::Cut(at) => Some(at),
                            _ => None,
                        };
                        match requested {
                            Some(from) => (
                                "206 Partial Content",
                                format!(
                                    "Content-Range: bytes {from}-{}/{}\r\n",
                                    content.len() - 1,
                                    content.len()
                                ),
                                content[from..].to_vec(),
                                cut,
                            ),
                            None => ("200 OK", String::new(), content.clone(), cut),
                        }
                    }
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body[..cut.unwrap_or(body.len())]).await;
                let _ = socket.shutdown().await;
            }
        });
        ObjectServer { base_url, requests }
    }

    fn one_file_manifest(path: &str, content: &[u8]) -> Manifest {
        Manifest {
            files: vec![ManifestFile {
                path: path.into(),
                object: Some(crate::proto::core::v1::ObjectRef {
                    hash: Some(crate::proto::core::v1::Hash {
                        algo: HashAlgo::Blake3 as i32,
                        value: blake3::hash(content).as_bytes().to_vec(),
                    }),
                    size: content.len() as u64,
                }),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn partial_of(root: &Path, content: &[u8]) -> PathBuf {
        let key = object_key(HashAlgo::Blake3 as i32, blake3::hash(content).as_bytes()).unwrap();
        partial_path(&root.join("objects").join(key))
    }

    fn leave_partial(root: &Path, content: &[u8], len: usize) {
        let partial = partial_of(root, content);
        std::fs::create_dir_all(partial.parent().unwrap()).unwrap();
        std::fs::write(&partial, &content[..len]).unwrap();
    }

    async fn sync_one(
        base_url: &str,
        root: &Path,
        manifest: &Manifest,
    ) -> (Result<SyncOutcome, CoreError>, Vec<SyncProgress>) {
        let events = std::sync::Mutex::new(Vec::new());
        let outcome = sync(
            SyncPlan {
                transport: &Transport::default(),
                base_url,
                profile_dir: &root.join("build"),
                state_dir: &root.join("build").join(".laminara"),
                cas_dir: &root.join("objects"),
                manifest,
                selection: &FeatureSelection::default(),
                max_parallel: 1,
                cancel: CancellationToken::new(),
            },
            |progress| events.lock().unwrap().push(progress),
        )
        .await;
        (outcome, events.into_inner().unwrap())
    }

    fn patterned(len: u32) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    fn downloading(events: &[SyncProgress]) -> Vec<&SyncProgress> {
        events
            .iter()
            .filter(|event| event.stage == SyncStage::Downloading)
            .collect()
    }

    #[tokio::test]
    async fn a_download_cut_halfway_resumes_from_where_it_stopped() {
        let content = patterned(200_000);
        let server = object_server(content.clone(), vec![Reply::Cut(90_000), Reply::Serve]).await;
        let temp = tempfile::tempdir().unwrap();
        let (outcome, events) = sync_one(
            &server.base_url,
            temp.path(),
            &one_file_manifest("mods/big.jar", &content),
        )
        .await;

        outcome.expect("the cut download must finish on the next attempt");
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2, "one cut request and one resumed request");
        assert!(
            requests[1].contains("range: bytes=90000-"),
            "the second request must ask only for the missing tail: {}",
            requests[1]
        );
        assert_eq!(
            std::fs::read(temp.path().join("build/mods/big.jar")).unwrap(),
            content
        );
        let progress = downloading(&events);
        assert!(progress
            .iter()
            .all(|event| event.bytes_done <= event.bytes_total));
        assert_eq!(progress.last().unwrap().bytes_done, content.len() as u64);
        assert_eq!(
            progress.last().unwrap().current_path.as_deref(),
            Some("mods/big.jar")
        );
    }

    #[tokio::test]
    async fn a_server_without_ranges_gets_a_clean_restart() {
        let content = patterned(120_000);
        let server = object_server(content.clone(), vec![Reply::Cut(50_000), Reply::Whole]).await;
        let temp = tempfile::tempdir().unwrap();
        let (outcome, events) = sync_one(
            &server.base_url,
            temp.path(),
            &one_file_manifest("mods/a.jar", &content),
        )
        .await;

        outcome.expect("a full answer to a range request must restart the file, not corrupt it");
        assert_eq!(
            std::fs::read(temp.path().join("build/mods/a.jar")).unwrap(),
            content
        );
        assert!(downloading(&events)
            .iter()
            .all(|event| event.bytes_done <= event.bytes_total));
        assert!(
            !partial_of(temp.path(), &content).exists(),
            "a finished object leaves no partial behind"
        );
    }

    #[tokio::test]
    async fn a_missing_object_fails_at_once_without_retries() {
        let content = patterned(1_000);
        let server = object_server(content.clone(), vec![Reply::NotFound]).await;
        let temp = tempfile::tempdir().unwrap();
        let (outcome, _) = sync_one(
            &server.base_url,
            temp.path(),
            &one_file_manifest("mods/gone.jar", &content),
        )
        .await;

        let error = outcome.expect_err("a 404 cannot be fixed by asking again");
        assert!(
            error.to_string().contains("404"),
            "the reason must name the answer: {error}"
        );
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_complete_partial_is_installed_without_asking_the_server() {
        let content = patterned(30_000);
        let temp = tempfile::tempdir().unwrap();
        leave_partial(temp.path(), &content, content.len());
        let server = object_server(content.clone(), vec![Reply::Serve]).await;
        let (outcome, events) = sync_one(
            &server.base_url,
            temp.path(),
            &one_file_manifest("mods/done.jar", &content),
        )
        .await;

        outcome.expect("a partial that already holds the whole file must simply be kept");
        assert!(server.requests.lock().unwrap().is_empty());
        assert_eq!(
            std::fs::read(temp.path().join("build/mods/done.jar")).unwrap(),
            content
        );
        assert_eq!(
            downloading(&events).last().unwrap().bytes_done,
            content.len() as u64
        );
    }

    #[tokio::test]
    async fn a_stranger_answering_the_range_request_does_not_erase_the_partial() {
        let content = patterned(150_000);
        let temp = tempfile::tempdir().unwrap();
        leave_partial(temp.path(), &content, 60_000);
        let portal = b"<html>please sign in to the wifi</html>".to_vec();
        let server = object_server(content.clone(), vec![Reply::Wrong(portal), Reply::Serve]).await;
        let (outcome, events) = sync_one(
            &server.base_url,
            temp.path(),
            &one_file_manifest("mods/c.jar", &content),
        )
        .await;

        outcome.expect("after the portal lets go the download must continue");
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1].contains("range: bytes=60000-"),
            "the kept partial must be resumed, not refetched: {}",
            requests[1]
        );
        assert_eq!(
            std::fs::read(temp.path().join("build/mods/c.jar")).unwrap(),
            content
        );
        assert!(downloading(&events)
            .iter()
            .all(|event| event.bytes_done <= event.bytes_total));
    }

    #[tokio::test]
    async fn an_object_broken_on_the_server_is_given_up_after_two_whole_downloads() {
        let content = patterned(40_000);
        let mut rotten = content.clone();
        rotten[123] ^= 0xff;
        let server = object_server(content.clone(), vec![Reply::Wrong(rotten)]).await;
        let temp = tempfile::tempdir().unwrap();
        let (outcome, events) = sync_one(
            &server.base_url,
            temp.path(),
            &one_file_manifest("mods/rot.jar", &content),
        )
        .await;

        let error = outcome.expect_err("an object that never matches its hash cannot be installed");
        assert!(error.to_string().contains("хеш"), "{error}");
        assert_eq!(server.requests.lock().unwrap().len(), 2);
        assert!(downloading(&events)
            .iter()
            .all(|event| event.bytes_done <= event.bytes_total));
    }

    #[test]
    fn rejects_unsafe_paths() {
        assert!(validate_manifest_path("mods/a.jar").is_ok());
        assert!(validate_manifest_path("../escape").is_err());
        assert!(validate_manifest_path("/abs").is_err());
        assert!(validate_manifest_path("a\\b").is_err());
        assert!(validate_manifest_path(".laminara/state").is_err());
        assert!(validate_manifest_path("a/../b").is_err());
    }

    #[test]
    fn prune_removes_deselected_enforced_keeps_user_writable() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();

        let enforced = "config/anticheat/rules.toml";
        let enforced_target = profile.join(enforced);
        std::fs::create_dir_all(enforced_target.parent().unwrap()).unwrap();
        std::fs::write(&enforced_target, b"x").unwrap();

        let writable = "options.txt";
        let writable_target = profile.join(writable);
        std::fs::write(&writable_target, b"y").unwrap();

        let mut previous: Ledger = BTreeMap::new();
        previous.insert(
            enforced.to_string(),
            OwnedEntry {
                object_hash: String::new(),
                class: FilePolicy::Enforced as i32,
                placement: Placement::Copy,
                released: false,
                size: 0,
                algo: 0,
            },
        );
        previous.insert(
            writable.to_string(),
            OwnedEntry {
                object_hash: String::new(),
                class: FilePolicy::UserWritable as i32,
                placement: Placement::Copy,
                released: false,
                size: 0,
                algo: 0,
            },
        );

        let pruned = prune(profile, &previous, &HashSet::new(), &[], &[], &[]).unwrap();
        assert_eq!(pruned, 1);
        assert!(
            !enforced_target.exists(),
            "deselected enforced optional file must be pruned"
        );
        assert!(
            writable_target.exists(),
            "user_writable file must be preserved"
        );
    }

    fn ledger_entry(class: FilePolicy) -> OwnedEntry {
        OwnedEntry {
            object_hash: String::new(),
            class: class as i32,
            placement: Placement::Copy,
            released: false,
            size: 0,
            algo: 0,
        }
    }

    #[test]
    fn prune_spares_verify_exclusion_paths() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();

        // Оба файла были в предыдущем манифесте (enforced), но новый манифест
        // перевёл mods/.index/ и tech/ в verifyExclusion: файлы остаются как есть.
        let excluded_one = "mods/.index/cache.bin";
        let excluded_two = "tech/notes.txt";
        for path in [excluded_one, excluded_two] {
            let target = profile.join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, b"data").unwrap();
        }

        let mut previous: Ledger = BTreeMap::new();
        previous.insert(excluded_one.to_string(), ledger_entry(FilePolicy::Enforced));
        previous.insert(excluded_two.to_string(), ledger_entry(FilePolicy::Enforced));

        let pruned = prune(
            profile,
            &previous,
            &HashSet::new(),
            &["mods/.index/".to_string(), "tech/".to_string()],
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(pruned, 0, "excluded paths must never be pruned");
        assert!(profile.join(excluded_one).exists());
        assert!(profile.join(excluded_two).exists());
    }

    #[test]
    fn prune_still_removes_paths_outside_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();

        let stale = "mods/stale.jar";
        let target = profile.join(stale);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"old").unwrap();

        let mut previous: Ledger = BTreeMap::new();
        previous.insert(stale.to_string(), ledger_entry(FilePolicy::Enforced));

        let pruned = prune(
            profile,
            &previous,
            &HashSet::new(),
            &["mods/.index/".to_string()],
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(pruned, 1, "path outside exclusions must be pruned");
        assert!(!target.exists());
    }

    #[test]
    fn exclusion_covers_whole_directory_tree() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();

        let nested = "mods/.index/cache/deep/file.bin";
        let target = profile.join(nested);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"deep").unwrap();

        let mut previous: Ledger = BTreeMap::new();
        previous.insert(nested.to_string(), ledger_entry(FilePolicy::Enforced));

        let pruned = prune(
            profile,
            &previous,
            &HashSet::new(),
            &["mods/.index/".to_string()],
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(pruned, 0, "nested files inside exclusion must survive");
        assert!(target.exists());
    }

    #[test]
    fn prune_removes_foreign_files_from_verify_zones() {
        // Регрессия: чужой файл, подкинутый в mods/ мимо лаунчера, не был
        // в прошлом леджере — старый prune его не трогал, игра запускалась
        // и падала от живой проверки снова и снова.
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        for path in [
            "mods/a.jar",
            "mods/Текстовый документ.txt",
            "tech/notes.txt",
            "config/options.txt",
        ] {
            let target = profile.join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, b"data").unwrap();
        }
        let mut current = HashSet::new();
        current.insert("mods/a.jar".to_string());
        current.insert("config/options.txt".to_string());

        let pruned = prune(
            profile,
            &BTreeMap::new(),
            &current,
            &["tech/".to_string()],
            &["mods/".to_string()],
            &[],
        )
        .unwrap();

        assert_eq!(pruned, 1, "foreign file inside the verify folder must go");
        assert!(profile.join("mods/a.jar").exists(), "manifest file stays");
        assert!(
            profile.join("config/options.txt").exists(),
            "files outside verify zones are none of our business"
        );
        assert!(
            profile.join("tech/notes.txt").exists(),
            "exclusion zones belong to the player"
        );
        assert!(
            !profile.join("mods/Текстовый документ.txt").exists(),
            "foreign file must be removed before the game starts"
        );
    }

    #[test]
    fn prune_mirrors_verify_folder_structure() {
        // Папка группы — зеркало сервера: чужие пустые каталоги уходят,
        // подсказанные сервером — остаются, исключённые не трогаются.
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        for dir in ["mods/cheats", "mods/серверная/пустая", "tech/local"] {
            std::fs::create_dir_all(profile.join(dir)).unwrap();
        }
        std::fs::write(profile.join("mods/a.jar"), b"alpha").unwrap();
        std::fs::write(profile.join("tech/notes.txt"), b"local").unwrap();
        let mut current = HashSet::new();
        current.insert("mods/a.jar".to_string());

        let pruned = prune(
            profile,
            &BTreeMap::new(),
            &current,
            &["tech/".to_string()],
            &["mods/".to_string()],
            &["mods/серверная/пустая".to_string()],
        )
        .unwrap();

        assert_eq!(pruned, 1, "only the foreign empty dir counts as pruned");
        assert!(!profile.join("mods/cheats").exists(), "foreign empty dir goes");
        assert!(
            profile.join("mods/серверная/пустая").exists(),
            "server-hinted empty dir stays"
        );
        assert!(
            profile.join("tech/local").exists(),
            "exclusion zone dirs stay"
        );
        assert!(profile.join("mods").exists(), "non-empty group folder stays");
    }

    #[test]
    fn prune_removes_verify_root_emptied_by_the_server() {
        // Сервер убрал папку группы целиком: файл уходит по леджеру,
        // осиротевший пустой каталог — зеркальной чисткой.
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        std::fs::create_dir_all(profile.join("servermods")).unwrap();
        std::fs::write(profile.join("servermods/old.jar"), b"old").unwrap();
        let mut previous: Ledger = BTreeMap::new();
        previous.insert(
            "servermods/old.jar".to_string(),
            ledger_entry(FilePolicy::Enforced),
        );

        let pruned = prune(
            profile,
            &previous,
            &HashSet::new(),
            &[],
            &["servermods/".to_string()],
            &[],
        )
        .unwrap();

        assert_eq!(pruned, 2, "stale file and orphaned dir both go");
        assert!(!profile.join("servermods").exists());
    }

    #[test]
    fn prune_spares_foreign_files_outside_folder_patterns() {
        // Глоб вроде screenshots/*.png — не папка: заметки рядом живут.
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        for path in ["screenshots/a.png", "screenshots/notes.txt"] {
            let target = profile.join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, b"data").unwrap();
        }
        let mut current = HashSet::new();
        current.insert("screenshots/a.png".to_string());

        let pruned = prune(
            profile,
            &BTreeMap::new(),
            &current,
            &[],
            &["screenshots/*.png".to_string()],
            &[],
        )
        .unwrap();

        assert_eq!(pruned, 0, "file globs do not mirror folders");
        assert!(profile.join("screenshots/notes.txt").exists());
        assert!(profile.join("screenshots/a.png").exists());
    }

    #[test]
    fn literal_folder_prefixes_recognize_only_real_folders() {
        assert_eq!(literal_folder_prefix("mods/"), Some("mods".to_string()));
        assert_eq!(
            literal_folder_prefix("mods/**"),
            Some("mods".to_string())
        );
        assert_eq!(
            literal_folder_prefix("config/anticheat/**"),
            Some("config/anticheat".to_string())
        );
        assert_eq!(literal_folder_prefix("mods"), None, "bare path is not a folder");
        assert_eq!(literal_folder_prefix("**/mymods/**"), None);
        assert_eq!(literal_folder_prefix("screenshots/*.png"), None);
        assert_eq!(literal_folder_prefix("/"), None);
    }
    #[tokio::test]
    async fn sync_mirrors_verify_folders_and_creates_server_hints() {
        let content = patterned(4096);
        let server = object_server(content.clone(), vec![Reply::Serve]).await;
        let temp = tempfile::tempdir().unwrap();
        let mut manifest = one_file_manifest("servermods/a.jar", &content);
        manifest.live_verify = vec!["servermods/".to_string()];
        manifest.verify_exclusion = vec!["tech/".to_string()];
        manifest.directory_hints = vec!["servermods/пустая".to_string()];

        let (outcome, _) = sync_one(&server.base_url, temp.path(), &manifest).await;
        outcome.expect("first sync must succeed");
        assert!(temp.path().join("build/servermods/a.jar").exists());
        assert!(
            temp.path().join("build/servermods/пустая").exists(),
            "пустая папка с сервера должна появиться у клиента"
        );

        // Игрок подкинул чужой файл в защищаемую папку и завёл чужую подпапку.
        std::fs::write(temp.path().join("build/servermods/чит.jar"), b"evil").unwrap();
        std::fs::create_dir_all(temp.path().join("build/servermods/cheats")).unwrap();
        std::fs::create_dir_all(temp.path().join("build/tech")).unwrap();
        std::fs::write(temp.path().join("build/tech/local.txt"), b"mine").unwrap();

        let (second, _) = sync_one(&server.base_url, temp.path(), &manifest).await;
        let second = second.expect("second sync must succeed");
        assert_eq!(
            second.pruned, 2,
            "чужой файл и чужая пустая папка должны уйти до запуска игры"
        );
        assert!(!temp.path().join("build/servermods/чит.jar").exists());
        assert!(!temp.path().join("build/servermods/cheats").exists());
        assert!(
            temp.path().join("build/servermods/пустая").exists(),
            "подсказанная сервером папка остаётся"
        );
        assert!(
            temp.path().join("build/tech/local.txt").exists(),
            "техническая папка игрока не трогается"
        );
        assert!(temp.path().join("build/servermods/a.jar").exists());
    }

    #[tokio::test]
    async fn corrupted_cache_is_verified_and_replaced_using_the_existing_partial() {
        for algo in [HashAlgo::Blake3, HashAlgo::Sha256, HashAlgo::Sha1] {
            for same_size in [true, false] {
                let content = patterned(180_000);
                let server = object_server(content.clone(), vec![Reply::Serve]).await;
                let temp = tempfile::tempdir().unwrap();
                let mut manifest = one_file_manifest("mods/a.jar", &content);
                let hash = manifest.files[0]
                    .object
                    .as_mut()
                    .unwrap()
                    .hash
                    .as_mut()
                    .unwrap();
                let mut hasher = Hasher::for_algo(algo as i32).unwrap();
                hasher.update(&content);
                hash.algo = algo as i32;
                hash.value = hex::decode(hasher.finalize_hex()).unwrap();
                let cached = temp
                    .path()
                    .join("objects")
                    .join(object_key(hash.algo, &hash.value).unwrap());
                std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
                std::fs::write(&cached, vec![0; if same_size { content.len() } else { 5 }])
                    .unwrap();
                set_mode(&cached, 0o444);
                let partial = partial_path(&cached);
                std::fs::write(&partial, &content[..70_000]).unwrap();
                let (outcome, _) = sync_one(&server.base_url, temp.path(), &manifest).await;
                assert_eq!(outcome.unwrap().downloaded, 1);
                assert_eq!(std::fs::read(&cached).unwrap(), content);
                assert_eq!(
                    std::fs::read(temp.path().join("build/mods/a.jar")).unwrap(),
                    content
                );
                let requests = server.requests.lock().unwrap();
                assert_eq!(requests.len(), 1);
                assert!(requests[0].contains("range: bytes=70000-"));
                assert!(!partial.exists());
            }
        }
    }

    #[tokio::test]
    async fn a_corrupted_private_copy_is_repaired_even_with_an_unchanged_ledger() {
        for corrupt_cache in [false, true] {
            let content = b"original".to_vec();
            let manifest = one_file_manifest("mods/a.jar", &content);
            let temp = tempfile::tempdir().unwrap();
            let cached = partial_of(temp.path(), &content).with_extension("");
            std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
            std::fs::write(&cached, &content).unwrap();
            sync_one("http://127.0.0.1:1", temp.path(), &manifest)
                .await
                .0
                .unwrap();
            let installed = temp.path().join("build/mods/a.jar");
            set_mode(&installed, 0o644);
            std::fs::write(&installed, b"modified").unwrap();
            set_mode(&installed, 0o444);
            if corrupt_cache {
                set_mode(&cached, 0o644);
                std::fs::write(&cached, b"modified").unwrap();
                set_mode(&cached, 0o444);
            }
            let server = object_server(content.clone(), vec![Reply::Serve]).await;
            let (outcome, _) = sync_one(&server.base_url, temp.path(), &manifest).await;
            let outcome = outcome.unwrap();
            assert_eq!(outcome.linked, 1);
            assert_eq!(outcome.downloaded, u64::from(corrupt_cache));
            assert_eq!(
                server.requests.lock().unwrap().len(),
                usize::from(corrupt_cache)
            );
            assert_eq!(std::fs::read(&installed).unwrap(), content);
            assert_eq!(std::fs::read(&cached).unwrap(), content);
        }
    }

    #[tokio::test]
    async fn the_cache_must_match_the_declared_size_as_well_as_the_hash() {
        let content = b"object".to_vec();
        let temp = tempfile::tempdir().unwrap();
        let cached = partial_of(temp.path(), &content).with_extension("");
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, &content).unwrap();
        let mut manifest = one_file_manifest("mods/a.jar", &content);
        manifest.files[0].object.as_mut().unwrap().size += 1;
        let server = object_server(content, vec![Reply::NotFound]).await;
        let (outcome, _) = sync_one(&server.base_url, temp.path(), &manifest).await;
        assert!(outcome.is_err());
        assert_eq!(server.requests.lock().unwrap().len(), 1);
        assert!(!temp.path().join("build/mods/a.jar").exists());
    }

    #[tokio::test]
    async fn malformed_metadata_is_rejected_before_any_installation_writes() {
        let base = one_file_manifest("mods/a.jar", b"object");
        let mut invalid = Vec::new();
        for (algo, len) in [
            (0, 32),
            (99, 32),
            (-1, 32),
            (1, 0),
            (1, 1),
            (1, 31),
            (1, 33),
            (2, 20),
            (3, 32),
        ] {
            let mut manifest = base.clone();
            let hash = manifest.files[0]
                .object
                .as_mut()
                .unwrap()
                .hash
                .as_mut()
                .unwrap();
            hash.algo = algo;
            hash.value = vec![0; len];
            invalid.push(manifest);
        }
        for policy in [-1, 99] {
            let mut manifest = base.clone();
            manifest.files[0].policy = policy;
            invalid.push(manifest);
        }
        let mut manifest = base.clone();
        manifest.files[0].object = None;
        invalid.push(manifest);
        let mut manifest = base.clone();
        manifest.files[0].object.as_mut().unwrap().hash = None;
        invalid.push(manifest);
        let mut manifest = base.clone();
        manifest.files.push(manifest.files[0].clone());
        manifest.files[1].path = "mods/b.jar".into();
        manifest.files[1].object.as_mut().unwrap().size += 1;
        invalid.push(manifest);
        let mut manifest = base.clone();
        manifest.files[0].object.as_mut().unwrap().size = u64::MAX;
        manifest
            .files
            .push(one_file_manifest("mods/b.jar", b"other").files.remove(0));
        invalid.push(manifest);
        for mut manifest in invalid {
            let mut malformed = manifest.files.remove(0);
            malformed.path = "mods/optional.jar".into();
            manifest.files.push(base.files[0].clone());
            manifest.files.push(malformed);
            manifest.features = Some(crate::proto::core::v1::FeatureModel {
                groups: vec![crate::proto::core::v1::FeatureGroup {
                    options: vec![crate::proto::core::v1::FeatureOption {
                        id: "optional".into(),
                        files: vec!["mods/optional.jar".into()],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            });
            let temp = tempfile::tempdir().unwrap();
            let (result, progress) = sync_one("http://127.0.0.1:1", temp.path(), &manifest).await;
            assert!(result.is_err());
            assert!(progress.is_empty());
            assert!(!temp.path().join("build").exists());
            assert!(!temp.path().join("objects").exists());
        }
    }
    #[tokio::test]
    async fn a_failed_rename_only_reuses_a_verified_cache_object() {
        let temp = tempfile::tempdir().unwrap();
        let cached = temp.path().join("object");
        let missing = temp.path().join("missing.part");
        let value = blake3::hash(b"object").as_bytes().to_vec();
        let wanted = Wanted {
            hex: hex::encode(&value),
            algo: HashAlgo::Blake3 as i32,
            value,
            executable: false,
            size: 6,
            path: "mods/a.jar".into(),
        };
        std::fs::write(&cached, b"broken").unwrap();
        assert!(
            finish_object(&missing, &cached, &wanted, &CancellationToken::new())
                .await
                .is_err()
        );
        std::fs::write(&cached, b"object").unwrap();
        finish_object(&missing, &cached, &wanted, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&cached).unwrap(), b"object");
    }

    #[tokio::test]
    async fn a_valid_empty_cache_object_needs_no_network_request() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = one_file_manifest("empty.txt", b"");
        let cached = partial_of(temp.path(), b"").with_extension("");
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, b"").unwrap();
        let (outcome, _) = sync_one("http://127.0.0.1:1", temp.path(), &manifest).await;
        assert_eq!(outcome.unwrap().downloaded, 0);
        assert_eq!(
            std::fs::read(temp.path().join("build/empty.txt")).unwrap(),
            b""
        );
    }
    #[tokio::test]
    async fn resuming_repair_reuses_objects_downloaded_before_the_failure() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("build");
        let state = profile.join(".laminara");
        let cas = temp.path().join("objects");
        let a = b"original a";
        let b = b"original b";
        let mut manifest = one_file_manifest("mods/a.jar", a);
        manifest
            .files
            .extend(one_file_manifest("mods/b.jar", b).files);
        for bytes in [a, b] {
            let path = partial_of(temp.path(), bytes).with_extension("");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        sync_one("http://127.0.0.1:1", temp.path(), &manifest)
            .await
            .0
            .unwrap();
        for name in ["mods/a.jar", "mods/b.jar"] {
            let file = profile.join(name);
            set_mode(&file, 0o644);
            std::fs::write(file, b"broken").unwrap();
        }
        let broken = verify_contents(&profile, &state);
        assert_eq!(
            discard_installed(&profile, &state, &cas, &broken).unwrap(),
            2
        );

        let interrupted = object_server(a.to_vec(), vec![Reply::Serve, Reply::NotFound]).await;
        let (first, _) = sync_one(&interrupted.base_url, temp.path(), &manifest).await;
        assert!(first.is_err());
        assert!(install_unfinished(&state));
        assert!(!profile.join("mods/a.jar").exists());
        let first_cache = partial_of(temp.path(), a).with_extension("");
        assert_eq!(std::fs::read(first_cache).unwrap(), a);

        let resumed = object_server(b.to_vec(), vec![Reply::Serve]).await;
        let (second, _) = sync_one(&resumed.base_url, temp.path(), &manifest).await;
        assert_eq!(second.unwrap().downloaded, 1);
        assert_eq!(resumed.requests.lock().unwrap().len(), 1);
        assert_eq!(std::fs::read(profile.join("mods/a.jar")).unwrap(), a);
        assert_eq!(std::fs::read(profile.join("mods/b.jar")).unwrap(), b);
        assert!(!install_unfinished(&state));
    }

    #[tokio::test]
    async fn failed_cache_repair_preserves_the_installed_release_and_partial() {
        let temp = tempfile::tempdir().unwrap();
        let old = b"old release";
        let new = b"new release".to_vec();
        let old_manifest = one_file_manifest("mods/a.jar", old);
        let old_cached = partial_of(temp.path(), old).with_extension("");
        std::fs::create_dir_all(old_cached.parent().unwrap()).unwrap();
        std::fs::write(&old_cached, old).unwrap();
        sync_one("http://127.0.0.1:1", temp.path(), &old_manifest)
            .await
            .0
            .unwrap();
        let state = temp.path().join("build/.laminara");
        let ledger = std::fs::read(state.join(LEDGER_FILE)).unwrap();
        let partial = partial_of(temp.path(), &new);
        let new_cached = partial.with_extension("");
        std::fs::create_dir_all(new_cached.parent().unwrap()).unwrap();
        std::fs::write(&new_cached, b"bad release").unwrap();
        set_mode(&new_cached, 0o444);
        std::fs::write(&partial, &new[..3]).unwrap();
        let server = object_server(new.clone(), vec![Reply::NotFound]).await;
        let (outcome, _) = sync_one(
            &server.base_url,
            temp.path(),
            &one_file_manifest("mods/a.jar", &new),
        )
        .await;
        assert!(outcome.is_err());
        assert_eq!(
            std::fs::read(temp.path().join("build/mods/a.jar")).unwrap(),
            old
        );
        assert_eq!(std::fs::read(&old_cached).unwrap(), old);
        assert_eq!(std::fs::read(state.join(LEDGER_FILE)).unwrap(), ledger);
        assert_eq!(std::fs::read(&partial).unwrap(), &new[..3]);
        assert!(install_unfinished(&state));
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use crate::config::EndpointConfig;
    use crate::endpoint::EndpointPool;
    use crate::manifest::verify_and_decode;
    use crate::transport::Transport;
    use ed25519_dalek::SigningKey;

    #[tokio::test]
    async fn cas_dedup_across_builds() {
        if std::env::var("LAMINARA_CLIENT_E2E").is_err() {
            return;
        }
        let base =
            std::env::var("LAMINARA_BASE").unwrap_or_else(|_| "http://127.0.0.1:8099".into());
        let key_path = std::env::var("LAMINARA_KEY").expect("LAMINARA_KEY");
        let seed: [u8; 32] = hex::decode(std::fs::read_to_string(&key_path).unwrap().trim())
            .unwrap()
            .as_slice()
            .try_into()
            .unwrap();
        let verifying_key = SigningKey::from_bytes(&seed).verifying_key();

        let transport = Transport::default();
        let pool = EndpointPool::new(
            transport.clone(),
            vec![EndpointConfig {
                id: "eu".into(),
                base_url: base.clone(),
            }],
        );
        pool.login(
            "neo".into(),
            "matrix".into(),
            String::new(),
            None,
            "0.1.0-test".into(),
        )
        .await
        .expect("login");
        let name = pool
            .list_profiles()
            .await
            .expect("list")
            .first()
            .expect("profile")
            .name
            .clone();
        let response = pool.get_manifest(name).await.expect("manifest");
        let verified = verify_and_decode(&[verifying_key], &response.manifest, &response.signature)
            .expect("verify");

        check_cross_build_isolation(&transport, &base, &verified.manifest).await;
    }

    pub(super) async fn check_cross_build_isolation(
        transport: &Transport,
        base: &str,
        manifest: &Manifest,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let cas = temp.path().join("objects");
        let cancel = CancellationToken::new();

        let a_dir = temp.path().join("A");
        let a_state = a_dir.join(".laminara");
        let first = sync(
            SyncPlan {
                transport,
                base_url: base,
                profile_dir: &a_dir,
                state_dir: &a_state,
                cas_dir: &cas,
                manifest,
                selection: &FeatureSelection::default(),
                max_parallel: 8,
                cancel: cancel.clone(),
            },
            |_| {},
        )
        .await
        .expect("A");
        eprintln!(
            "A: downloaded={} linked={} skipped={}",
            first.downloaded, first.linked, first.skipped
        );
        assert!(first.downloaded > 0 && first.linked > 0);

        let b_dir = temp.path().join("B");
        let b_state = b_dir.join(".laminara");
        let second = sync(
            SyncPlan {
                transport,
                base_url: base,
                profile_dir: &b_dir,
                state_dir: &b_state,
                cas_dir: &cas,
                manifest,
                selection: &FeatureSelection::default(),
                max_parallel: 8,
                cancel: cancel.clone(),
            },
            |_| {},
        )
        .await
        .expect("B");
        eprintln!(
            "B: downloaded={} linked={} skipped={}",
            second.downloaded, second.linked, second.skipped
        );
        assert_eq!(
            second.downloaded, 0,
            "build B must reuse the shared CAS with zero downloads"
        );
        assert!(second.linked > 0);

        let third = sync(
            SyncPlan {
                transport,
                base_url: base,
                profile_dir: &a_dir,
                state_dir: &a_state,
                cas_dir: &cas,
                manifest,
                selection: &FeatureSelection::default(),
                max_parallel: 8,
                cancel,
            },
            |_| {},
        )
        .await
        .expect("A2");
        eprintln!(
            "A2: downloaded={} skipped={}",
            third.downloaded, third.skipped
        );
        assert_eq!(third.downloaded, 0);
        let optional = features::optional_paths(&manifest.features);
        let (_, active) =
            features::resolve_active(&manifest.features, &FeatureSelection::default());
        assert_eq!(
            third.skipped as usize,
            manifest
                .files
                .iter()
                .filter(|file| !optional.contains(&file.path) || active.contains(&file.path))
                .count()
        );

        let sample = manifest
            .files
            .iter()
            .find(|file| {
                file.policy != FilePolicy::UserWritable as i32
                    && (!optional.contains(&file.path) || active.contains(&file.path))
            })
            .expect("an immutable file");
        let a = a_dir.join(&sample.path);
        let b = b_dir.join(&sample.path);
        let hash = sample.object.as_ref().unwrap().hash.as_ref().unwrap();
        let cached = cas.join(object_key(hash.algo, &hash.value).unwrap());
        assert!(!same_file(&a, &b), "builds must have independent files");
        assert!(!same_file(&a, &cached), "build A must be isolated from CAS");
        assert!(!same_file(&b, &cached), "build B must be isolated from CAS");
        assert!(is_read_only(&std::fs::metadata(&a).unwrap()));
        assert!(is_read_only(&std::fs::metadata(&b).unwrap()));
        let original = std::fs::read(&b).unwrap();
        set_mode(&a, 0o644);
        std::fs::write(&a, b"changed build A").unwrap();
        assert_eq!(std::fs::read(&b).unwrap(), original);
        assert_eq!(std::fs::read(&cached).unwrap(), original);
    }
}
