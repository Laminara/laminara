use std::path::{Path, PathBuf};

use crate::error::CoreError;
use crate::update::layout::InstallLayout;

/// Аргумент, с которым новый exe запускается помощником обновления:
/// `--apply-update <pid старого> <целевой путь>`.
pub const HANDOVER_ARG: &str = "--apply-update";

/// Чем завершить подмену: файл заменён — просто перезапустить лаунчер,
/// либо файл подменяет помощник ОС — перезапуск на его совести.
pub enum UpdateHandover {
    Applied { relaunch: PathBuf },
    HelperSpawned,
}

/// Подменяет работающий лаунчер свежими байтами.
///
/// На Unix — атомарный rename поверх файла: работающий процесс живёт по
/// старому inode, путь на диске не исчезает ни на мгновение (как у Gravit:
/// тот пишет поверх работающего jar, потому что JVM открывает файл с
/// разделяемой записью; наш аналог — rename(2)).
///
/// На Windows образ работающего exe нельзя ни записать, ни удалить —
/// можно только переименовать. Поэтому файл подменяет помощник: свежий
/// exe ждёт смерти старого процесса и делает rename с заменой — путь
/// существует всегда, иконка на рабочем столе не переезжает.
pub fn start_update_swap(
    layout: &InstallLayout,
    staged: &Path,
    relaunch_env: &[(&str, &str)],
) -> Result<UpdateHandover, CoreError> {
    match layout {
        InstallLayout::MacBundle { .. } => {
            apply(layout, staged)?;
            Ok(UpdateHandover::Applied {
                relaunch: crate::update::relaunch_target(layout),
            })
        }
        _ => {
            #[cfg(target_os = "windows")]
            {
                start_handover(layout, staged, relaunch_env)?;
                Ok(UpdateHandover::HelperSpawned)
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = relaunch_env;
                apply(layout, staged)?;
                Ok(UpdateHandover::Applied {
                    relaunch: crate::update::relaunch_target(layout),
                })
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn start_handover(
    layout: &InstallLayout,
    staged: &Path,
    relaunch_env: &[(&str, &str)],
) -> Result<(), CoreError> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let target = layout
        .target()
        .ok_or_else(|| CoreError::Launch("this installation is managed".into()))?;
    let mut command = std::process::Command::new(staged);
    command
        .arg(HANDOVER_ARG)
        .arg(std::process::id().to_string())
        .arg(target);
    for (key, value) in relaunch_env {
        command.env(key, value);
    }
    command
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| CoreError::Launch(format!("spawn the update helper: {e}")))?;
    Ok(())
}

/// Тело помощника: ждёт выхода старого лаунчера, переименовывает себя
/// на его место и запускает лаунчер уже из целевого пути.
pub fn run_as_handover_helper(old_pid: Option<u32>, target: &Path) {
    #[cfg(target_os = "windows")]
    wait_for_process_exit(old_pid);
    let Ok(staged) = std::env::current_exe() else {
        let _ = std::process::Command::new(target).spawn();
        return;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        match std::fs::rename(&staged, target) {
            Ok(()) => break,
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(_) => {
                // Старый процесс так и не отпустил файл: поднимать
                // прежний бинарь, чтобы лаунчер у игрока не исчез.
                let _ = std::process::Command::new(target).spawn();
                return;
            }
        }
    }
    if let Some(parent) = staged.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
    let _ = std::process::Command::new(target).spawn();
}

#[cfg(target_os = "windows")]
fn wait_for_process_exit(old_pid: Option<u32>) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };
    let pause = || std::thread::sleep(std::time::Duration::from_millis(1500));
    let Some(pid) = old_pid else {
        pause();
        return;
    };
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            // Процесс уже умер или недоступен: короткая пауза и вперёд.
            pause();
            return;
        }
        WaitForSingleObject(handle, 15_000);
        CloseHandle(handle);
    }
    // Дать ядру доездить: дескриптор образа закрывается чуть позже смерти.
    std::thread::sleep(std::time::Duration::from_millis(250));
}

pub fn apply(layout: &InstallLayout, staged: &Path) -> Result<(), CoreError> {
    let target = layout.target().ok_or_else(|| {
        CoreError::Launch("this installation is managed and cannot self-update".into())
    })?;

    match layout {
        InstallLayout::MacBundle { .. } => {
            if !staged.is_dir() {
                return Err(CoreError::Launch(
                    "staged update is not an .app bundle".into(),
                ));
            }
            replace_directory(staged, target)
        }
        _ => {
            if staged.is_dir() {
                return Err(CoreError::Launch(
                    "staged update is not a launcher executable".into(),
                ));
            }
            replace_file(staged, target)
        }
    }
}

fn replace_file(staged: &Path, target: &Path) -> Result<(), CoreError> {
    make_executable(staged);
    #[cfg(unix)]
    {
        // На Unix замена атомарна и без бэкапа: работающий процесс
        // продолжает жить по своему старому inode, на диске уже новый
        // файл. Никаких «.old» — rename(2) вместо танца с переименованиями.
        if std::fs::rename(staged, target).is_ok() {
            return Ok(());
        }
        // Что-то редкое (перекрёстное устройство) — общий путь ниже.
    }
    let backup = with_suffix(target, ".old");
    let _ = std::fs::remove_file(&backup);

    let had_target = target.exists();
    if had_target {
        std::fs::rename(target, &backup)
            .map_err(|e| CoreError::Launch(format!("move the running launcher aside: {e}")))?;
    }
    if let Err(e) = std::fs::rename(staged, target) {
        if had_target {
            let _ = std::fs::rename(&backup, target);
        }
        return Err(CoreError::Launch(format!("install the new launcher: {e}")));
    }
    let _ = std::fs::remove_file(&backup);
    Ok(())
}

fn replace_directory(staged: &Path, target: &Path) -> Result<(), CoreError> {
    let backup = with_suffix(target, ".old");
    let _ = std::fs::remove_dir_all(&backup);

    let had_target = target.exists();
    if had_target {
        std::fs::rename(target, &backup)
            .map_err(|e| CoreError::Launch(format!("move the bundle aside: {e}")))?;
    }
    if let Err(e) = std::fs::rename(staged, target) {
        if had_target {
            let _ = std::fs::rename(&backup, target);
        }
        return Err(CoreError::Launch(format!("install the new bundle: {e}")));
    }
    let _ = std::fs::remove_dir_all(&backup);
    Ok(())
}

pub fn cleanup_stale(layout: &InstallLayout) {
    let Some(target) = layout.target() else {
        return;
    };
    let backup = with_suffix(target, ".old");
    let _ = std::fs::remove_file(&backup);
    let _ = std::fs::remove_dir_all(&backup);
}

/// Планирует удаление backup силами ОС: маленький отвязанный процесс ждёт
/// смерти старого лаунчера и удаляет файл. Так никаких «.old» не остаётся,
/// даже если новый лаунчер закрыли, не дождавшись чистки у себя.
/// (Гравит об этом не думает: JVM позволяет писать поверх работающего jar,
/// а образ нативного бинаря на Windows переименовать можно, удалить — нет.)
pub fn schedule_backup_removal(layout: &InstallLayout) {
    let Some(target) = layout.target() else {
        return;
    };
    let backup = with_suffix(target, ".old");
    if !backup.exists() {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // ping как таймер: sleep в cmd нет, 3 секенда хватает на выход старого.
        let script = format!("ping -n 3 127.0.0.1 > nul & del /f /q \"{}\"", backup.display());
        let _ = std::process::Command::new("cmd")
            .args(["/c", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 2; rm -f -- \"$0\"")
            .arg(&backup)
            .spawn();
    }
}

/// Убирает backup «.old» с повторами. После обновления старый процесс
/// ещё доживает и держит переименованный файл — первая попытка идёт сразу,
/// а если файл занят, фоновый поток дочищает его, как только освободится.
pub fn cleanup_stale_with_retry(
    layout: &InstallLayout,
    total: std::time::Duration,
    every: std::time::Duration,
) {
    let Some(target) = layout.target() else {
        return;
    };
    let backup = with_suffix(target, ".old");
    if !backup.exists() {
        return;
    }
    let is_dir = backup.is_dir();
    let remove = move || -> std::io::Result<()> {
        if is_dir {
            std::fs::remove_dir_all(&backup)
        } else {
            std::fs::remove_file(&backup)
        }
    };
    if remove().is_ok() {
        return;
    }
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        loop {
            if remove().is_ok() {
                return;
            }
            if started.elapsed() >= total {
                return;
            }
            std::thread::sleep(every);
        }
    });
}

fn with_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    std::path::PathBuf::from(name)
}

fn make_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn retries_the_backup_deletion_while_the_old_process_holds_it() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("laminara");
        let backup = tmp.path().join("laminara.old");
        std::fs::write(&backup, b"old").unwrap();

        let layout = InstallLayout::Portable {
            target: target.clone(),
        };
        cleanup_stale_with_retry(&layout, Duration::from_millis(200), Duration::from_millis(20));
        assert!(
            !backup.exists(),
            "бэкап обязан исчезнуть, как только освободится"
        );
    }

    #[test]
    fn nothing_to_clean_when_no_backup_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::Portable {
            target: tmp.path().join("laminara"),
        };
        cleanup_stale_with_retry(&layout, Duration::from_secs(1), Duration::from_millis(10));
    }

    #[test]
    fn replaces_a_portable_binary_and_clears_the_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("laminara");
        std::fs::write(&target, b"old").unwrap();
        let staged = tmp.path().join(".laminara-update/laminara");
        std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
        std::fs::write(&staged, b"new").unwrap();

        apply(
            &InstallLayout::Portable {
                target: target.clone(),
            },
            &staged,
        )
        .unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(
            !tmp.path().join("laminara.old").exists(),
            "backup must be cleaned up"
        );
        assert!(!staged.exists(), "staged file must have been consumed");
    }

    #[test]
    fn a_managed_install_refuses_to_swap() {
        let tmp = tempfile::tempdir().unwrap();
        let staged = tmp.path().join("new");
        std::fs::write(&staged, b"new").unwrap();
        let err = apply(
            &InstallLayout::Managed {
                reason: "package manager".into(),
            },
            &staged,
        )
        .unwrap_err();
        assert!(format!("{err}").contains("managed"), "{err}");
    }

    #[test]
    fn refuses_to_put_an_archive_where_a_bundle_belongs() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("Laminara.app");
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::write(bundle.join("Contents/MacOS/laminara"), b"real").unwrap();
        let tarball = tmp.path().join("Laminara.app.tar.gz");
        std::fs::write(&tarball, b"gzip-bytes").unwrap();

        let err = apply(
            &InstallLayout::MacBundle {
                target: bundle.clone(),
            },
            &tarball,
        )
        .unwrap_err();
        assert!(format!("{err}").contains("bundle"), "{err}");
        assert!(
            bundle.join("Contents/MacOS/laminara").exists(),
            "the installed bundle must survive"
        );
    }

    #[test]
    fn refuses_to_put_a_directory_where_an_executable_belongs() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("laminara");
        std::fs::write(&target, b"old").unwrap();
        let staged_dir = tmp.path().join("staged-dir");
        std::fs::create_dir_all(&staged_dir).unwrap();

        let err = apply(
            &InstallLayout::Portable {
                target: target.clone(),
            },
            &staged_dir,
        )
        .unwrap_err();
        assert!(format!("{err}").contains("executable"), "{err}");
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
    }

    #[test]
    fn a_failed_swap_restores_the_original() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("laminara");
        std::fs::write(&target, b"old").unwrap();
        let missing = tmp.path().join("does-not-exist");

        let err = apply(
            &InstallLayout::Portable {
                target: target.clone(),
            },
            &missing,
        )
        .unwrap_err();
        assert!(
            format!("{err}").contains("install the new launcher"),
            "{err}"
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"old",
            "the original launcher must survive a failed update"
        );
    }
}
