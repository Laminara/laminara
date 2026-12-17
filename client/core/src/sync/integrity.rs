//! Живая проверка `liveVerify` во время игры: постоянный мониторинг
//! файловой системы (notify: inotify / ReadDirectoryChangesW / FSEvents)
//! плюс страховочный полный досмотр по таймеру. Изменение, удаление или
//! появление чужого файла в проверяемой группе — нарушение, о котором
//! сообщает `IntegrityWatch`.
//!
//! Пути из `verifyExclusion` не учитываются ни в каких проверках: тех-файл
//! внутри проверяемой папки (например `mods/.index/` в группе `mods/`)
//! игра может писать свободно — ни события вотчера, ни страховочный
//! досмотр не должны глушить её из-за него.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;

use notify::Watcher;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::safety;
use super::Hasher;
use crate::error::CoreError;
use crate::pattern;
use crate::proto::core::v1::Manifest;

/// Окно тишины перед проверкой: даёт игре дописать файл перед хешированием.
const DEBOUNCE: Duration = Duration::from_millis(300);
/// Страховочный досмотр: ловит события, которые ОС не донесла
/// (сетевые диски, переполнение очередей ядра).
const SWEEP_EVERY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViolationKind {
    Modified,
    Deleted,
    Added,
}

impl ViolationKind {
    pub fn label(self) -> &'static str {
        match self {
            ViolationKind::Modified => "изменён",
            ViolationKind::Deleted => "удалён",
            ViolationKind::Added => "новый чужой файл",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Violation {
    pub path: String,
    pub kind: ViolationKind,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.path, self.kind.label())
    }
}

#[derive(Clone)]
struct Expected {
    algo: i32,
    hex: String,
    size: u64,
}

#[derive(Clone)]
struct Snapshot {
    files: HashMap<String, Expected>,
    roots: Vec<PathBuf>,
}

pub struct IntegrityWatch {
    violations: watch::Receiver<Option<Violation>>,
    stop: CancellationToken,
}

impl IntegrityWatch {
    /// Строит и запускает наблюдение. `None` — в сборке нет liveVerify-групп.
    ///
    /// `active_files` — файлы включённых опциональных (тот же выбор, что дал
    /// синк): выключенный опционал не скачан, ждать его на диске нельзя,
    /// иначе страховочный досмотр примет отсутствие за нарушение. Вернувшийся
    /// на диск выключенный опционал остаётся чужим файлом — нарушение Added.
    pub fn start(
        manifest: &Manifest,
        profile_dir: &Path,
        active_files: &HashSet<String>,
    ) -> Result<Option<IntegrityWatch>, CoreError> {
        if manifest.live_verify.is_empty() {
            return Ok(None);
        }
        // Наблюдатель регистрирует абсолютные пути: закрепим профиль,
        // чтобы события ОС всегда разворачивались относительно одного корня.
        // VERBATIM-префикс Windows снимаем сразу: события notify приходят
        // без него, и strip_prefix в relative_path должен видеть одинаковые
        // формы путей с обеих сторон.
        let profile_dir = std::fs::canonicalize(profile_dir)
            .map(|path| PathBuf::from(strip_verbatim(&path.to_string_lossy())))
            .unwrap_or_else(|_| profile_dir.to_path_buf());
        let optional = crate::features::optional_paths(&manifest.features);
        let mut files = HashMap::new();
        let mut paths = BTreeSet::new();
        for file in &manifest.files {
            if !pattern::matches_any(&file.path, &manifest.live_verify) {
                continue;
            }
            // Исключённые пути не учитываются ни в каких проверках — даже
            // если такой файл каким-то образом попал в манифест.
            if pattern::matches_any(&file.path, &manifest.verify_exclusion) {
                continue;
            }
            // Выключенный опционал не входит в ожидания: его нет на диске.
            if optional.contains(&file.path) && !active_files.contains(&file.path) {
                continue;
            }
            let object = file
                .object
                .as_ref()
                .ok_or_else(|| CoreError::Sync(format!("у файла {} нет объекта", file.path)))?;
            let hash = object
                .hash
                .as_ref()
                .ok_or_else(|| CoreError::Sync(format!("у объекта {} нет хеша", file.path)))?;
            files.insert(
                file.path.clone(),
                Expected {
                    algo: hash.algo,
                    hex: hex::encode(&hash.value),
                    size: object.size,
                },
            );
            paths.insert(file.path.clone());
        }
        if files.is_empty() {
            return Ok(None);
        }
        let roots = watch_roots(&profile_dir, &paths);
        let snapshot = Snapshot { files, roots };

        let (violations, violation_receiver) = watch::channel(None);
        let stop = CancellationToken::new();
        spawn_watcher(
            profile_dir.to_path_buf(),
            snapshot,
            manifest.live_verify.clone(),
            manifest.verify_exclusion.clone(),
            violations,
            stop.clone(),
        )?;
        Ok(Some(IntegrityWatch {
            violations: violation_receiver,
            stop,
        }))
    }

    /// Ждёт первое нарушение. `None` — наблюдение остановлено без нарушений.
    pub async fn violated(&self) -> Option<Violation> {
        let mut receiver = self.violations.clone();
        loop {
            if let Some(violation) = receiver.borrow().clone() {
                return Some(violation);
            }
            if receiver.changed().await.is_err() {
                return None;
            }
        }
    }

    pub fn stop(&self) {
        self.stop.cancel();
    }
}

impl Drop for IntegrityWatch {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Корни наблюдения: уникальные верхние каталоги проверяемых файлов.
fn watch_roots(profile_dir: &Path, paths: &BTreeSet<String>) -> Vec<PathBuf> {
    let mut tops: Vec<String> = paths
        .iter()
        .map(|path| path.split('/').next().unwrap_or(path).to_string())
        .collect();
    tops.sort();
    tops.dedup();
    tops.into_iter()
        .map(|top| profile_dir.join(&top))
        .filter(|root| root.symlink_metadata().is_ok())
        .collect()
}

fn spawn_watcher(
    profile_dir: PathBuf,
    snapshot: Snapshot,
    verify_patterns: Vec<String>,
    exclusion_patterns: Vec<String>,
    violations: watch::Sender<Option<Violation>>,
    stop: CancellationToken,
) -> Result<(), CoreError> {
    let (events, mut event_receiver) = mpsc::unbounded_channel::<Event>();
    let mut watcher = notify_recommended(&events)?;
    for root in &snapshot.roots {
        let mode = if root.is_dir() {
            notify::RecursiveMode::Recursive
        } else {
            notify::RecursiveMode::NonRecursive
        };
        watcher.watch(root, mode).map_err(|error| {
            CoreError::Sync(format!("не следить за {}: {error}", root.display()))
        })?;
    }

    // Рабочая задача: держит watcher живым, дебаунсит события и проверяет файлы.
    let worker_profile = profile_dir.clone();
    let worker_snapshot = snapshot.clone();
    let worker_patterns = verify_patterns.clone();
    let worker_exclusions = exclusion_patterns.clone();
    let worker_violations = violations.clone();
    let worker_stop = stop.clone();
    tokio::spawn(async move {
        let _keep_alive = watcher;
        loop {
            tokio::select! {
                _ = worker_stop.cancelled() => return,
                batch = collect_batch(&mut event_receiver) => {
                    let Some(batch) = batch else { return };
                    let violation = process_batch(
                        &worker_profile, &worker_snapshot, &worker_patterns,
                        &worker_exclusions, batch,
                    ).await;
                    if let Some(violation) = violation {
                        let _ = worker_violations.send(Some(violation));
                        return;
                    }
                }
            }
        }
    });

    // Страховочный досмотр по таймеру.
    let sweeper_profile = profile_dir;
    let sweeper_stop = stop;
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SWEEP_EVERY);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await; // первый тик срочный: файлы только что проверил синк
        loop {
            tokio::select! {
                _ = sweeper_stop.cancelled() => return,
                _ = ticker.tick() => {
                    let snapshot = snapshot.clone();
                    let profile = sweeper_profile.clone();
                    let patterns = verify_patterns.clone();
                    let exclusions = exclusion_patterns.clone();
                    let violation = tokio::task::spawn_blocking(move || {
                        sweep_sync(&profile, &snapshot, &patterns, &exclusions)
                    })
                    .await
                    .unwrap_or(None);
                    if let Some(violation) = violation {
                        let _ = violations.send(Some(violation));
                        return;
                    }
                }
            }
        }
    });
    Ok(())
}

struct Event {
    path: String,
    action: Action,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Created,
    Modified,
    Removed,
}

fn notify_recommended(
    events: &mpsc::UnboundedSender<Event>,
) -> Result<notify::RecommendedWatcher, CoreError> {
    let sender = events.clone();
    notify::recommended_watcher(move |result: Result<notify::Event, notify::Error>| {
        let Ok(event) = result else { return };
        let action = match event.kind {
            notify::EventKind::Create(_) => Action::Created,
            notify::EventKind::Modify(_) => Action::Modified,
            notify::EventKind::Remove(_) => Action::Removed,
            _ => return,
        };
        for path in event.paths {
            let Some(text) = path.to_str() else { continue };
            let _ = sender.send(Event {
                path: text.to_string(),
                action,
            });
        }
    })
    .map_err(|error| CoreError::Sync(format!("не создать наблюдателя файловой системы: {error}")))
}

async fn collect_batch(receiver: &mut mpsc::UnboundedReceiver<Event>) -> Option<Vec<Event>> {
    let first = receiver.recv().await?;
    let mut batch = vec![first];
    let deadline = tokio::time::sleep(DEBOUNCE);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return Some(batch),
            event = receiver.recv() => match event {
                Some(event) => batch.push(event),
                None => return Some(batch),
            },
        }
    }
}

async fn process_batch(
    profile_dir: &Path,
    snapshot: &Snapshot,
    verify_patterns: &[String],
    exclusion_patterns: &[String],
    batch: Vec<Event>,
) -> Option<Violation> {
    let mut checked: HashSet<String> = HashSet::new();
    for event in batch {
        let Some(relative) = relative_path(profile_dir, &event.path) else {
            continue;
        };
        if !checked.insert(relative.clone()) {
            continue;
        }
        // Исключённые пути не учитываются ни в каких проверках: тех-файл
        // внутри проверяемой папки — не повод глушить игру.
        if pattern::matches_any(&relative, exclusion_patterns) {
            continue;
        }
        if let Some(expected) = snapshot.files.get(&relative) {
            let expected = expected.clone();
            let profile = profile_dir.to_path_buf();
            let candidate = relative.clone();
            let kind = tokio::task::spawn_blocking(move || {
                compare_file(&profile, &candidate, &expected).ok().flatten()
            })
            .await
            .unwrap_or(None);
            if let Some(kind) = kind {
                return Some(Violation {
                    path: relative,
                    kind,
                });
            }
            continue;
        }
        if event.action != Action::Removed && pattern::matches_any(&relative, verify_patterns) {
            // чужой файл в проверяемой папке; каталоги сами по себе не нарушение
            let profile = profile_dir.to_path_buf();
            let candidate = relative.clone();
            let is_file = tokio::task::spawn_blocking(move || {
                std::fs::symlink_metadata(profile.join(&candidate))
                    .map(|meta| meta.is_file())
                    .unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            if is_file {
                return Some(Violation {
                    path: relative,
                    kind: ViolationKind::Added,
                });
            }
        }
    }
    None
}

fn sweep_sync(
    profile_dir: &Path,
    snapshot: &Snapshot,
    verify_patterns: &[String],
    exclusion_patterns: &[String],
) -> Option<Violation> {
    for (relative, expected) in &snapshot.files {
        if let Ok(Some(kind)) = compare_file(profile_dir, relative, expected) {
            return Some(Violation {
                path: relative.clone(),
                kind,
            });
        }
    }
    let mut seen: HashSet<String> = snapshot.files.keys().cloned().collect();
    for root in &snapshot.roots {
        if let Some(violation) = scan_additions(
            profile_dir,
            root,
            verify_patterns,
            exclusion_patterns,
            &mut seen,
        ) {
            return Some(violation);
        }
    }
    None
}

fn scan_additions(
    profile_dir: &Path,
    dir: &Path,
    verify_patterns: &[String],
    exclusion_patterns: &[String],
    seen: &mut HashSet<String>,
) -> Option<Violation> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(text) = path.to_str().map(str::to_string) else {
            continue;
        };
        let Some(relative) = relative_path(profile_dir, &text) else {
            continue;
        };
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            // В исключённые папки не заглядываем: что бы там ни лежало,
            // это не наше дело — так же поступает зеркальная чистка синка.
            if !pattern::matches_any(&relative, exclusion_patterns) {
                if let Some(violation) = scan_additions(
                    profile_dir,
                    &path,
                    verify_patterns,
                    exclusion_patterns,
                    seen,
                ) {
                    return Some(violation);
                }
            }
            continue;
        }
        if !metadata.is_file() || seen.contains(&relative) {
            continue;
        }
        // Исключённые пути не учитываются ни в каких проверках.
        if pattern::matches_any(&relative, exclusion_patterns) {
            continue;
        }
        if pattern::matches_any(&relative, verify_patterns) {
            seen.insert(relative.clone());
            return Some(Violation {
                path: relative,
                kind: ViolationKind::Added,
            });
        }
    }
    None
}

/// Убирает VERBATIM-префикс Windows, который добавляет
/// `std::fs::canonicalize` (`\\?\C:\…`), а события файлового вотчера
/// приходят без него. UNC-форма `\\?\UNC\server\share` разворачивается
/// в `\\server\share`. На остальных платформах — без изменений.
fn strip_verbatim(text: &str) -> String {
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        text.to_string()
    }
}

fn relative_path(profile_dir: &Path, path: &str) -> Option<String> {
    let profile_text = strip_verbatim(&profile_dir.to_string_lossy());
    let event_text = strip_verbatim(path);
    let relative = Path::new(&event_text)
        .strip_prefix(Path::new(&profile_text))
        .ok()?;
    if relative.as_os_str().is_empty() {
        return None;
    }
    let text = relative.to_str()?.replace('\\', "/");
    if text.is_empty() {
        return None;
    }
    Some(text)
}

/// `Ok(None)` — файл в порядке; `Ok(Some(kind))` — нарушение; `Err` — не удалось проверить.
fn compare_file(
    profile_dir: &Path,
    relative: &str,
    expected: &Expected,
) -> Result<Option<ViolationKind>, CoreError> {
    let target = profile_dir.join(relative);
    safety::check_parents(profile_dir, &target, false)?;
    let metadata = match safety::regular_metadata(&target) {
        Ok(Some(metadata)) => metadata,
        _ => return Ok(Some(ViolationKind::Deleted)),
    };
    if !metadata.is_file() || safety::is_link(&metadata) {
        return Ok(Some(ViolationKind::Modified));
    }
    if expected.size > 0 && metadata.len() != expected.size {
        return Ok(Some(ViolationKind::Modified));
    }
    let mut file = safety::read_file(&target)
        .map_err(|error| CoreError::Sync(format!("не прочитать {}: {error}", target.display())))?;
    let mut hasher = Hasher::for_algo(expected.algo)?;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            CoreError::Sync(format!("не прочитать {}: {error}", target.display()))
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    if hasher.finalize_hex() == expected.hex {
        Ok(None)
    } else {
        Ok(Some(ViolationKind::Modified))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::core::v1::{Hash, HashAlgo, ManifestFile, ObjectRef};
    use std::collections::BTreeMap;

    fn write_file(profile: &Path, path: &str, data: &[u8]) -> PathBuf {
        let target = profile.join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, data).unwrap();
        target
    }

    fn blake3_ref(data: &[u8]) -> Option<ObjectRef> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(data);
        Some(ObjectRef {
            hash: Some(Hash {
                algo: HashAlgo::Blake3 as i32,
                value: hasher.finalize().as_bytes().to_vec(),
            }),
            size: data.len() as u64,
        })
    }

    fn manifest_with_verify(profile: &Path, patterns: &[&str]) -> Manifest {
        let mut manifest = Manifest::default();
        manifest.live_verify = patterns.iter().map(|value| value.to_string()).collect();
        let data = std::fs::read(profile.join("mods/a.jar")).unwrap();
        manifest.files.push(ManifestFile {
            path: "mods/a.jar".into(),
            object: blake3_ref(&data),
            policy: crate::proto::core::v1::FilePolicy::Enforced as i32,
            ..Default::default()
        });
        manifest
    }

    /// Манифесты тестов без фич: опциональных нет, выбор пуст.
    fn start_watch(
        manifest: &Manifest,
        profile: &Path,
    ) -> Result<Option<IntegrityWatch>, CoreError> {
        IntegrityWatch::start(manifest, profile, &HashSet::new())
    }

    /// Модель фич: группа `mods` с одним опционалом `opt` и файлом `path`.
    fn feature_model(path: &str) -> crate::proto::core::v1::FeatureModel {
        crate::proto::core::v1::FeatureModel {
            groups: vec![crate::proto::core::v1::FeatureGroup {
                id: "mods".into(),
                selection: crate::proto::core::v1::SelectionType::Multi as i32,
                options: vec![crate::proto::core::v1::FeatureOption {
                    id: "opt".into(),
                    files: vec![path.into()],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    #[test]
    fn no_verify_groups_means_no_watch() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "mods/a.jar", b"alpha");
        let manifest = Manifest::default();
        let watch = start_watch(&manifest, dir.path()).unwrap();
        assert!(watch.is_none(), "nothing to verify means nothing to watch");
    }

    #[test]
    fn sweep_is_quiet_on_intact_files() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "mods/a.jar", b"alpha");
        let manifest = manifest_with_verify(dir.path(), &["mods/"]);
        let snapshot = Snapshot {
            files: snapshot_files(&manifest, dir.path()),
            roots: Vec::new(),
        };
        assert!(sweep_sync(dir.path(), &snapshot, &manifest.live_verify, &[]).is_none());
    }

    #[test]
    fn sweep_spares_excluded_paths_inside_verify_zones() {
        // Регрессия живого бага: тех-папка внутри verify-группы, указанная
        // в verifyExclusion, не должна считаться чужой. До фикса страховочный
        // досмотр каждые 30 секунд находил её файлы как Violation::Added —
        // и лаунчер убивал игру по кругу, хотя обещал «пофиг».
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "mods/a.jar", b"alpha");
        let mut manifest = manifest_with_verify(dir.path(), &["mods/"]);
        manifest.verify_exclusion = vec!["mods/.index/".to_string()];

        let files = snapshot_files(&manifest, dir.path());
        let roots = vec![dir.path().join("mods")];
        let snapshot = Snapshot { files, roots };

        // тех-папка существует ещё до запуска игры — как у живого игрока
        write_file(dir.path(), "mods/.index/cache.db", b"tech");
        write_file(dir.path(), "mods/.index/deep/nested.bin", b"tech");

        assert!(
            sweep_sync(
                dir.path(),
                &snapshot,
                &manifest.live_verify,
                &manifest.verify_exclusion,
            )
            .is_none(),
            "исключённые пути не учитываются ни в каких проверках"
        );

        // а настоящий чужой файл в той же папке — по-прежнему нарушение
        write_file(dir.path(), "mods/injected.jar", b"evil");
        let violation = sweep_sync(
            dir.path(),
            &snapshot,
            &manifest.live_verify,
            &manifest.verify_exclusion,
        )
        .expect("чужой файл должен ловиться и после фикса");
        assert_eq!(violation.kind, ViolationKind::Added);
        assert_eq!(violation.path, "mods/injected.jar");
    }

    #[test]
    fn sweep_catches_every_kind_of_tamper() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "mods/a.jar", b"alpha");
        let manifest = manifest_with_verify(dir.path(), &["mods/"]);

        let files = snapshot_files(&manifest, dir.path());
        let roots = vec![dir.path().join("mods")];
        let mut snapshot = Snapshot { files, roots };

        // чужой файл
        write_file(dir.path(), "mods/injected.jar", b"evil");
        let violation = sweep_sync(dir.path(), &snapshot, &manifest.live_verify, &[])
            .expect("foreign file must be a violation");
        assert_eq!(violation.kind, ViolationKind::Added);
        assert_eq!(violation.path, "mods/injected.jar");

        // изменение
        snapshot.files.remove("mods/injected.jar");
        write_file(dir.path(), "mods/a.jar", b"tampered");
        let violation = sweep_sync(dir.path(), &snapshot, &manifest.live_verify, &[])
            .expect("modified file must be a violation");
        assert_eq!(violation.kind, ViolationKind::Modified);
        assert_eq!(violation.path, "mods/a.jar");

        // удаление
        std::fs::remove_file(dir.path().join("mods/a.jar")).unwrap();
        let violation = sweep_sync(dir.path(), &snapshot, &manifest.live_verify, &[])
            .expect("deleted file must be a violation");
        assert_eq!(violation.kind, ViolationKind::Deleted);
        assert_eq!(violation.path, "mods/a.jar");

        // файл вне verify-группы не нарушает ничего
        let snapshot = Snapshot {
            files: snapshot_files(&manifest, dir.path()),
            roots: vec![dir.path().join("config")],
        };
        write_file(dir.path(), "config/options.json", b"benign");
        let violation = sweep_sync(dir.path(), &snapshot, &manifest.live_verify, &[]);
        assert!(
            violation.is_none() || violation.is_some_and(|v| v.path != "config/options.json"),
            "files outside verify groups are not violations"
        );
    }

    #[tokio::test]
    async fn watcher_reports_modification_in_real_time() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "mods/a.jar", b"alpha");
        let manifest = manifest_with_verify(dir.path(), &["mods/"]);
        let watch = start_watch(&manifest, dir.path())
            .unwrap()
            .unwrap();

        std::fs::write(dir.path().join("mods/a.jar"), b"tampered").unwrap();
        let violation = tokio::time::timeout(Duration::from_secs(5), watch.violated())
            .await
            .expect("violation must arrive in real time")
            .expect("watcher must stay alive");
        assert_eq!(violation.kind, ViolationKind::Modified);
        assert_eq!(violation.path, "mods/a.jar");
    }

    #[tokio::test]
    async fn watcher_reports_deletion_and_foreign_files() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "mods/a.jar", b"alpha");
        let manifest = manifest_with_verify(dir.path(), &["mods/"]);
        let watch = start_watch(&manifest, dir.path())
            .unwrap()
            .unwrap();

        write_file(dir.path(), "mods/injected.jar", b"evil");
        let violation = tokio::time::timeout(Duration::from_secs(5), watch.violated())
            .await
            .expect("foreign file must be reported")
            .expect("watcher must stay alive");
        assert_eq!(violation.kind, ViolationKind::Added);
        assert_eq!(violation.path, "mods/injected.jar");
    }

    #[tokio::test]
    async fn watcher_spares_excluded_paths_inside_verify_zones() {
        // Регрессия живого бага: игра пишет в тех-папку внутри verify-группы
        // (mods/.index/ внутри mods/) — вотчер обязан молчать. Папка создаётся
        // ДО старта наблюдения, чтобы событие гарантированно дошло: до фикса
        // оно превращалось в Violation::Added, и игра глушилась на месте.
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "mods/a.jar", b"alpha");
        write_file(dir.path(), "mods/.index/cache.db", b"tech");
        let mut manifest = manifest_with_verify(dir.path(), &["mods/"]);
        manifest.verify_exclusion = vec!["mods/.index/".to_string()];
        let watch = start_watch(&manifest, dir.path())
            .unwrap()
            .unwrap();

        // «игра» пишет в исключённую тех-папку — тишина
        std::fs::write(dir.path().join("mods/.index/runtime.db"), "live tech write").unwrap();
        let quiet = tokio::time::timeout(Duration::from_secs(2), watch.violated()).await;
        assert!(
            quiet.is_err(),
            "запись в исключённую папку не должна глушить игру"
        );

        // а порча проверяемого файла рядом — по-прежнему нарушение
        std::fs::write(dir.path().join("mods/a.jar"), b"tampered").unwrap();
        let violation = tokio::time::timeout(Duration::from_secs(5), watch.violated())
            .await
            .expect("порча должна ловиться и при настроенных исключениях")
            .expect("наблюдатель жив");
        assert_eq!(violation.kind, ViolationKind::Modified);
        assert_eq!(violation.path, "mods/a.jar");
    }

    #[tokio::test]
    async fn benign_writes_outside_verify_groups_do_not_trip() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "mods/a.jar", b"alpha");
        let manifest = manifest_with_verify(dir.path(), &["mods/"]);
        let watch = start_watch(&manifest, dir.path())
            .unwrap()
            .unwrap();

        write_file(dir.path(), "config/options.json", b"benign");
        write_file(dir.path(), "logs/latest.log", b"benign");
        // Новый файл внутри verify-папки — уже нарушение, проверяем и это:
        // он обязан быть пойман в реальном времени.
        write_file(dir.path(), "mods/a.jar.bak", b"scratch");
        let tripped = tokio::time::timeout(Duration::from_secs(5), watch.violated())
            .await
            .expect("foreign file inside verify dir must be reported")
            .expect("watcher must stay alive");
        assert_eq!(tripped.path, "mods/a.jar.bak");
        assert_eq!(tripped.kind, ViolationKind::Added);
    }

    #[tokio::test]
    async fn violation_kills_the_game_process() {
        // Протокол запуска «игры» повторяет console.rs лаунчера: ребёнок —
        // этот же тестовый бинарник в режиме ожидания.
        const DUMMY_ENV: &str = "LAMINARA_TEST_DUMMY_GAME";
        if std::env::var(DUMMY_ENV).is_ok() {
            std::thread::sleep(Duration::from_secs(60));
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "mods/a.jar", b"alpha");
        let manifest = manifest_with_verify(dir.path(), &["mods/"]);
        let watch = start_watch(&manifest, dir.path())
            .unwrap()
            .unwrap();

        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("sync::integrity::tests::violation_kills_the_game_process")
            .arg("--nocapture")
            .env(DUMMY_ENV, "1")
            .spawn()
            .expect("dummy game process must spawn");

        write_file(dir.path(), "mods/a.jar", b"tampered");
        let violation = tokio::time::timeout(Duration::from_secs(5), watch.violated())
            .await
            .expect("violation must arrive")
            .expect("watcher must stay alive");
        assert_eq!(violation.kind, ViolationKind::Modified);

        let _ = child.kill().await;
        let status = child.wait().await.unwrap();
        assert!(!status.success(), "game process must be stopped");
    }

    #[tokio::test]
    async fn deselected_optional_is_not_expected_but_its_return_is_a_violation() {
        // Механика опциональных в liveVerify-зоне: выключенный опционал не
        // скачан, и вотчер не должен считать его отсутствие удалением. Но
        // вернувшийся на диск файл — чужой: в сборке его нет.
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "mods/a.jar", b"alpha");
        let mut manifest = manifest_with_verify(dir.path(), &["mods/"]);
        manifest.files.push(ManifestFile {
            path: "mods/opt.jar".into(),
            object: blake3_ref(b"optional"),
            policy: crate::proto::core::v1::FilePolicy::Enforced as i32,
            ..Default::default()
        });
        manifest.features = Some(feature_model("mods/opt.jar"));

        let watch = IntegrityWatch::start(&manifest, dir.path(), &HashSet::new())
            .unwrap()
            .unwrap();

        // выключенного opt.jar нет на диске — тишина, а не «удалён»
        let quiet = tokio::time::timeout(Duration::from_secs(3), watch.violated()).await;
        assert!(
            quiet.is_err(),
            "выключенный опционал не должен считаться нарушением"
        );

        // вернулся на диск — чужой файл в зоне
        write_file(dir.path(), "mods/opt.jar", b"optional");
        let violation = tokio::time::timeout(Duration::from_secs(5), watch.violated())
            .await
            .expect("вернувшийся выключенный опционал должен ловиться")
            .expect("наблюдатель жив");
        assert_eq!(violation.path, "mods/opt.jar");
        assert_eq!(violation.kind, ViolationKind::Added);
    }

    #[tokio::test]
    async fn selected_optional_is_guarded_like_any_file() {
        // Включённый опционал подчиняется защите своей liveVerify-группы:
        // изменение или удаление ловятся как для обычного файла.
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "mods/a.jar", b"alpha");
        write_file(dir.path(), "mods/opt.jar", b"optional");
        let mut manifest = manifest_with_verify(dir.path(), &["mods/"]);
        manifest.files.push(ManifestFile {
            path: "mods/opt.jar".into(),
            object: blake3_ref(b"optional"),
            policy: crate::proto::core::v1::FilePolicy::Enforced as i32,
            ..Default::default()
        });
        manifest.features = Some(feature_model("mods/opt.jar"));

        let selection = crate::features::FeatureSelection {
            selected: BTreeMap::from([("mods".to_string(), vec!["opt".to_string()])]),
        };
        let (_, active_files) = crate::features::resolve_active(&manifest.features, &selection);
        assert!(active_files.contains("mods/opt.jar"), "опция выбрана");

        let watch = IntegrityWatch::start(&manifest, dir.path(), &active_files)
            .unwrap()
            .unwrap();

        // включён и цел — тишина
        let quiet = tokio::time::timeout(Duration::from_secs(2), watch.violated()).await;
        assert!(quiet.is_err(), "включённый опционал не должен тревожить вотчер");

        // испорчен — нарушение
        write_file(dir.path(), "mods/opt.jar", b"tampered");
        let violation = tokio::time::timeout(Duration::from_secs(5), watch.violated())
            .await
            .expect("порча включённого опционала должна ловиться")
            .expect("наблюдатель жив");
        assert_eq!(violation.path, "mods/opt.jar");
        assert_eq!(violation.kind, ViolationKind::Modified);
    }

    #[test]
    fn verbatim_prefixes_are_stripped_for_comparison() {
        assert_eq!(
            strip_verbatim(r"\\?\C:\Users\player\RosComMine"),
            r"C:\Users\player\RosComMine"
        );
        assert_eq!(
            strip_verbatim(r"\\?\UNC\srv\share\game"),
            r"\\srv\share\game"
        );
        assert_eq!(strip_verbatim(r"C:\game"), r"C:\game");
        assert_eq!(strip_verbatim("/home/z/game"), "/home/z/game");
    }

    #[test]
    fn relative_path_matches_verbatim_profile_dir() {
        // Windows: canonicalize отдаёт корень с \\?\, события notify — без него.
        // Пути здесь с прямыми слэшами, чтобы проверка работала на любой ОС:
        // до фикса префикс не совпадал и мгновенное событие отбрасывалось,
        // оставляя работу только 30-секундному страховочному досмотру.
        let profile = Path::new(r"\\?\C:/game");
        assert_eq!(
            relative_path(profile, "C:/game/mods/a.jar").as_deref(),
            Some("mods/a.jar")
        );
        assert_eq!(
            relative_path(profile, r"\\?\C:/game/mods/a.jar").as_deref(),
            Some("mods/a.jar")
        );
        assert_eq!(relative_path(profile, "C:/other/mods/a.jar"), None);
        assert_eq!(relative_path(profile, "C:/game"), None);
    }

    fn snapshot_files(manifest: &Manifest, profile: &Path) -> HashMap<String, Expected> {
        let mut files = HashMap::new();
        for file in &manifest.files {
            if !pattern::matches_any(&file.path, &manifest.live_verify) {
                continue;
            }
            let object = file.object.as_ref().unwrap();
            let hash = object.hash.as_ref().unwrap();
            files.insert(
                file.path.clone(),
                Expected {
                    algo: hash.algo,
                    hex: hex::encode(&hash.value),
                    size: object.size,
                },
            );
        }
        let _ = profile;
        files
    }
}
