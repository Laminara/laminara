mod accounts;
mod auth;
mod baked;
mod commands;
mod console;
mod format;
mod logging;
pub mod media;
pub mod motion;
mod runtime;
mod setup;
mod ui;

pub use ui::scene;

use std::sync::Arc;

slint::include_modules!();

/// Режим помощника обновления: `--apply-update <pid> <цель>`. Возвращает
/// true, если процесс был помощником и уже всё сделал.
pub fn handle_update_handover() -> bool {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(position) = args
        .iter()
        .position(|arg| arg == laminara_core::update::swap::HANDOVER_ARG)
    else {
        return false;
    };
    let old_pid = args.get(position + 1).and_then(|value| value.parse::<u32>().ok());
    let Some(target) = args.get(position + 2).map(std::path::PathBuf::from) else {
        return false;
    };
    tracing::info!("обновляю файл лаунчера: {} ← свой бинарь", target.display());
    laminara_core::update::swap::run_as_handover_helper(old_pid, &target);
    true
}

pub fn run() {
    let name = setup::storage_name();
    let data_dir = setup::adopt_legacy(dirs::data_dir(), &name);
    setup::adopt_legacy(dirs::config_dir(), &name);
    let log_dir = data_dir.map(|dir| logging::log_dir(&dir));
    let _log_guard = log_dir.as_ref().and_then(|dir| logging::init(dir));
    tracing::info!(
        version = env!("LAMINARA_VERSION"),
        "Laminara launcher starting"
    );

    let state = {
        let _context = runtime::get().enter();
        setup::init_state()
    };
    let state = match state {
        Ok(state) => Arc::new(state),
        Err(error) => {
            tracing::error!("init failed: {error}");
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("Лаунчер не запустился")
                .set_description(format!("Не удалось подготовить лаунчер: {error}"))
                .show();
            std::process::exit(1);
        }
    };
    laminara_core::update::swap::cleanup_stale(&laminara_core::update::detect());
    // Файл «.old» после обновления держит умирающий старый процесс:
    // дочищаем его в фоне, как только файл освободится.
    laminara_core::update::swap::cleanup_stale_with_retry(
        &laminara_core::update::detect(),
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(500),
    );
    tracing::info!("launcher initialised");

    if let Err(error) = ui::run(state) {
        tracing::error!(%error, "окно лаунчера не открылось");
        std::process::exit(1);
    }
}
