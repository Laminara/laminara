//! Привязка игры к жизни лаунчера. Майнкрафт не должен переживать
//! своего сторожа: закрытие окна лаунчера, его паника или убийство
//! извне обязаны останавливать и запущенную игру.
//!
//! * нормальный выход — `kill_on_drop`: когда рантайм лаунчера
//!   опускается и `Child` дропается, java прихлопывается;
//! * аварийный выход на Unix — `PR_SET_PDEATHSIG`: ядро само шлёт
//!   ребёнку SIGKILL, когда родитель умирает, даже по SIGKILL;
//! * аварийный выход на Windows — Job Object с `KILL_ON_JOB_CLOSE`:
//!   дескриптор работы закрывается вместе с процессом лаунчера,
//!   и ядро убивает все процессы работы, включая игру.

/// Готовит команду игры к запуску: ребёнок умирает вместе с лаунчером.
pub(crate) fn configure(command: &mut tokio::process::Command) {
    command.kill_on_drop(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // pre_exec небезопасен: замыкание исполняется в ребёнке между
        // fork и exec и обязано ограничиваться async-signal-safe кодом.
        unsafe {
            command.as_std_mut().pre_exec(die_with_parent);
        }
    }
}

/// `PR_SET_PDEATHSIG` в ребёнке: SIGKILL при смерти родителя.
/// Только Linux: на других unix (macOS) prctl с этим параметром нет,
/// там достаточно `kill_on_drop`.
#[cfg(target_os = "linux")]
fn die_with_parent() -> Result<(), std::io::Error> {
    // SAFETY: prctl и _exit async-signal-safe; исполняется до exec.
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Гонка fork→prctl: если родитель умер между ними, нас уже усыновил
        // init (ppid 1) и сигнала не будет — уходим сами.
        if libc::getppid() == 1 {
            libc::_exit(127);
        }
    }
    Ok(())
}

/// Привязывает запущенного ребёнка к жизни лаунчера на Windows.
/// На остальных платформах достаточно `configure` — здесь no-op.
#[cfg(windows)]
pub(crate) fn bind_to_launcher(child: &tokio::process::Child) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let laid = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if laid == 0 {
            let error = std::io::Error::last_os_error();
            CloseHandle(job);
            return Err(error);
        }
        let Some(handle) = child.raw_handle() else {
            return Err(std::io::Error::other(
                "у процесса игры нет дескриптора для привязки к Job Object",
            ));
        };
        if AssignProcessToJobObject(job, handle) == 0 {
            let error = std::io::Error::last_os_error();
            CloseHandle(job);
            return Err(error);
        }
        // Дескриптор работы сознательно переживает этот вызов: он должен
        // закрыться только вместе с процессом лаунчера — тогда ядро
        // исполнит KILL_ON_JOB_CLOSE и остановит игру. Raw-указатель не
        // имеет Drop, поэтому достаточно ничего не вызывать: дескриптор
        // утекает сам, CloseHandle на нём намеренно не звали.
        let _ = job;
        Ok(())
    }
}

#[cfg(not(windows))]
pub(crate) fn bind_to_launcher(_child: &tokio::process::Child) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const DUMMY_GAME: &str = "LAMINARA_TEST_DUMMY_LIFECYCLE_GAME";
    const PDEATH_PARENT: &str = "LAMINARA_TEST_PDEATH_PARENT";
    const PDEATH_CHILD: &str = "LAMINARA_TEST_PDEATH_CHILD";
    const TEST_NAME: &str = "launch::lifecycle::tests::game_dies_when_the_launcher_process_dies";

    /// Жив ли процесс с этим PID. Зомби считается мёртвым:
    /// ядро уже убило его, осталось место в таблице процессов.
    #[cfg(target_os = "linux")]
    fn process_running(pid: u32) -> bool {
        let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
            return false;
        };
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("State:") {
                let state = rest.trim().chars().next().unwrap_or('Z');
                return !matches!(state, 'Z' | 'X');
            }
        }
        false
    }

    #[cfg(target_os = "linux")]
    fn wait_for_death(pid: u32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !process_running(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        !process_running(pid)
    }

    /// Нормальный выход: дроп `Child` (рантайм лаунчера опустился) убивает игру.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropped_child_is_killed() {
        if std::env::var(DUMMY_GAME).is_ok() {
            std::thread::sleep(Duration::from_secs(30));
            return;
        }
        let mut command = crate::process::async_command(std::env::current_exe().unwrap());
        command
            .arg("--exact")
            .arg("launch::lifecycle::tests::dropped_child_is_killed")
            .env(DUMMY_GAME, "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        configure(&mut command);
        let child = command.spawn().expect("dummy game must spawn");
        let pid = child.id().expect("child pid");
        drop(child);
        assert!(
            wait_for_death(pid),
            "drop Child с kill_on_drop обязан остановить игру"
        );
    }

    /// Аварийный выход: смерть самого процесса-лаунчера (даже без всяких
    /// деструкторов) убивает игру через PDEATHSIG — это проверяет ядро,
    /// а не рантайм.
    #[cfg(target_os = "linux")]
    #[test]
    fn game_dies_when_the_launcher_process_dies() {
        if std::env::var(PDEATH_PARENT).is_ok() {
            // Роль «лаунчера»: поднять игру с PDEATHSIG и погибнуть.
            let mut child = crate::process::command(std::env::current_exe().unwrap());
            child
                .arg("--exact")
                .arg(TEST_NAME)
                .arg("--nocapture")
                .env(PDEATH_CHILD, "1")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            use std::os::unix::process::CommandExt;
            // Только PDEATHSIG, без kill_on_drop: проверяем ядро, а не дроп.
            unsafe {
                child.pre_exec(die_with_parent);
            }
            let spawned = child.spawn().expect("grandchild must spawn");
            println!("PID:{}", spawned.id());
            std::mem::forget(spawned);
            std::thread::sleep(Duration::from_millis(200));
            std::process::exit(0);
        }
        if std::env::var(PDEATH_CHILD).is_ok() {
            // Роль «игры»: жить, пока не убьют.
            std::thread::sleep(Duration::from_secs(30));
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(TEST_NAME)
            .arg("--nocapture")
            .env(PDEATH_PARENT, "1")
            .output()
            .expect("launcher double must run");
        assert!(output.status.success(), "launcher double failed");
        let text = String::from_utf8_lossy(&output.stdout);
        let pid_line = text
            .lines()
            .find_map(|line| line.strip_prefix("PID:"))
            .expect("launcher double must print the game pid");
        let pid: u32 = pid_line.trim().parse().expect("pid must be a number");
        let died = wait_for_death(pid);
        if !died {
            // Не оставлять висящую «игру», если проверка провалилась.
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
        }
        assert!(
            died,
            "смерть процесса лаунчера обязана убивать игру (PDEATHSIG)"
        );
    }
}
