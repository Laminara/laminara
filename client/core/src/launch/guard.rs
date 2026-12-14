//! Сторож классов (JVMTI-агент, см. client/guard-agent/README.md) —
//! 4-й уровень защиты.
//!
//! Бинарь агента вшит в лаунчер (guard-bin/, per-platform) и распаковывается
//! лаунчером в `libraries/laminara/guard/` профиля — рядом с библиотеками.
//! Лаунчер регистрирует агента **в полученном манифесте** (запись с хешем
//! вшитых байтов), поэтому живой контроль целостности следит за бинарем
//! как за любым файлом библиотек: изменение или удаление останавливает
//! игру. Сервер о стороже не знает — он едет внутри лаунчера.
//!
//! Лаунчер открывает ephemeral-порт на 127.0.0.1, передаёт агенту список
//! файлов classpath (манифест) и собирает репорты об инцидентах. Решение
//! по инцидентам — за сервером: здесь только приём и журнал.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::proto::core::v1::{FilePolicy, Hash, HashAlgo, ManifestFile, ObjectRef};

#[cfg(windows)]
const GUARD_BINARY: &[u8] = include_bytes!("guard-bin/laminara-guard.dll");
#[cfg(target_os = "macos")]
const GUARD_BINARY: &[u8] = include_bytes!("guard-bin/liblaminara_guard.dylib");
#[cfg(not(any(windows, target_os = "macos")))]
const GUARD_BINARY: &[u8] = include_bytes!("guard-bin/laminara-guard.so");

/// Путь агента внутри профиля — в структуре библиотек, рядом с jar'ами.
const GUARD_DIR: &str = "libraries/laminara/guard";
const GUARD_NAME: &str = if cfg!(windows) {
    "laminara-guard.dll"
} else if cfg!(target_os = "macos") {
    "liblaminara_guard.dylib"
} else {
    "laminara-guard.so"
};

/// Разложенный сторож: путь для `-agentpath` и порт слушателя репортов.
pub(crate) struct GuardAgent {
    pub path: PathBuf,
    pub port: u16,
}

/// Запись агента в манифесте, полученном с сервера. Хеш — от вшитых
/// байтов: живой контроль целостности следит за бинарем как за любым
/// файлом библиотек, хотя сервер его не выкладывал.
pub(crate) fn manifest_entry() -> ManifestFile {
    ManifestFile {
        path: format!("{GUARD_DIR}/{GUARD_NAME}"),
        object: Some(ObjectRef {
            hash: Some(Hash {
                algo: HashAlgo::Blake3 as i32,
                value: blake3::hash(GUARD_BINARY).as_bytes().to_vec(),
            }),
            size: GUARD_BINARY.len() as u64,
        }),
        policy: FilePolicy::UserWritable as i32, /* файл лаунчера, не сборки */
        ..Default::default()
    }
}

/// Распаковать вшитого сторожа в профиль и вернуть путь.
fn extract(profile_dir: &Path) -> Option<PathBuf> {
    let path = profile_dir.join(GUARD_DIR).join(GUARD_NAME);
    let same = std::fs::read(&path)
        .map(|existing| existing == GUARD_BINARY)
        .unwrap_or(false);
    if same {
        return Some(path); /* уже разложен и актуален */
    }
    std::fs::create_dir_all(path.parent()?).ok()?;
    std::fs::write(&path, GUARD_BINARY).ok()?;
    Some(path)
}

/// Разложить сторожа, открыть слушатель репортов и вернуть данные для
/// `-agentpath`. Игра стартует независимо от агента: сторож — надстройка.
pub(crate) fn deploy(profile_dir: &Path, classpath_files: &[String]) -> Option<GuardAgent> {
    let path = extract(profile_dir)?;
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(error) => {
            tracing::warn!(error = %error, "сторож: не открылся локальный порт");
            return None;
        }
    };
    let port = listener.local_addr().ok()?.port();

    let files = classpath_files.to_vec();
    std::thread::spawn(move || serve(listener, files));
    Some(GuardAgent { path, port })
}

fn serve(listener: TcpListener, files: Vec<String>) {
    // Агент ретраит подключение до 15 секунд: держим слушатель открытым.
    listener
        .set_nonblocking(true)
        .expect("switch listener to nonblocking");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return; /* агент не подключился — игра работает без репортов */
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(_) => return,
        }
    };
    listener
        .set_nonblocking(false)
        .expect("restore listener to blocking");
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    tracing::info!("сторож подключился — инциденты будут в журнале");

    let mut writer = stream.try_clone().expect("dup socket");
    let _ = writeln!(writer, "MODE observe");

    for file in &files {
        let _ = writeln!(writer, "F {file}");
    }
    let _ = writeln!(writer, "GO");

    let reader = BufReader::new(stream);
    for line in reader.lines() {
        match line {
            Ok(line) => {
                if line.starts_with("EV suspect") {
                    tracing::warn!(event = %line, "сторож: класс из неизвестного источника");
                } else if !line.is_empty() && !line.starts_with("HELLO") {
                    tracing::debug!(event = %line, "сторож");
                }
            }
            Err(_) => break, /* игра закрылась */
        }
    }
}
