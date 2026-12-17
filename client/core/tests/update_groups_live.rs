//! Живые тесты групп verifyExclusion/liveVerify против настоящего сервера.
//!
//! Запускаются обвязкой из scripts/live: сервер публикует релизы, а этот тест
//! играет роль лаунчера — логинится, проверяет подпись, синхронизируется,
//! делает то, что делает игрок, и следит за целостностью во время «игры».
//!
//! Фаза задаётся переменной LAMINARA_LIVE_PHASE:
//!   sync1  — синхронизация с релизом без групп + действия игрока локально
//!   sync2  — синхронизация с релизом с группами + все проверки поведения
//!   watch1 — синхронизация без групп: наблюдатель не запускается
//!   watch2 — синхронизация с группами: доброкачественные записи не триггерят,
//!            порча/чужой файл ловятся вживую, «игра» (реальный процесс) глушится

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ed25519_dalek::VerifyingKey;
use laminara_core::features::FeatureSelection;
use laminara_core::{manifest, rpc::LauncherClient, sync, transport};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    endpoint: String,
    username: String,
    password: String,
    public_key: String,
    profile: String,
    root: PathBuf,
}

fn fixture() -> Fixture {
    let path = std::env::var("LAMINARA_LIVE_FIXTURE").expect("LAMINARA_LIVE_FIXTURE");
    let raw = std::fs::read(path).unwrap();
    let fixture: Fixture = serde_json::from_slice(&raw).unwrap();
    assert!(fixture.root.is_absolute());
    fixture
}

async fn client_and_manifest(
    fixture: &Fixture,
) -> (manifest::VerifiedManifest, transport::Transport) {
    let transport = transport::Transport::new(transport::default_http_client());
    let client = LauncherClient::new(&transport, &fixture.endpoint);
    let login = client
        .login(
            fixture.username.clone(),
            fixture.password.clone(),
            String::new(),
            None,
        )
        .await
        .unwrap();
    transport.set_access_token(Some(login.tokens.unwrap().access));
    assert!(
        client
            .list_profiles()
            .await
            .unwrap()
            .iter()
            .any(|p| p.name == fixture.profile),
        "сборка должна быть видна игроку"
    );
    let response = client.get_manifest(fixture.profile.clone()).await.unwrap();
    let key: [u8; 32] = hex::decode(&fixture.public_key)
        .unwrap()
        .try_into()
        .unwrap();
    let verified = manifest::verify_and_decode(
        &[VerifyingKey::from_bytes(&key).unwrap()],
        &response.manifest,
        &response.signature,
    )
    .unwrap();
    (verified, transport)
}

async fn run_sync(
    fixture: &Fixture,
    transport: &transport::Transport,
    manifest: &laminara_core::proto::core::v1::Manifest,
) -> sync::SyncOutcome {
    let profile = fixture.root.join("profile");
    let state = fixture.root.join("state");
    let cas = fixture.root.join("cas");
    sync::sync(
        sync::SyncPlan {
            transport,
            base_url: &fixture.endpoint,
            profile_dir: &profile,
            state_dir: &state,
            cas_dir: &cas,
            manifest,
            selection: &FeatureSelection::default(),
            max_parallel: 8,
            cancel: CancellationToken::new(),
        },
        |_| {},
    )
    .await
    .unwrap()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// Живой процесс-«игра» на любой платформе: висит, пока тест не убьёт.
fn dummy_game() -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut command = tokio::process::Command::new("powershell");
        command.arg("-NoProfile").arg("-Command").arg("Start-Sleep -Seconds 600");
        command
    }
    #[cfg(not(windows))]
    {
        let mut command = tokio::process::Command::new("sleep");
        command.arg("120");
        command
    }
}

/// Запись «вопреки» биту только-чтения: так пишет и лаунчер (safety.rs),
/// и любой реальный инструмент порчи — бит 0444 защищает только от случайностей.
fn force_write(path: &Path, contents: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            let mut perms = meta.permissions();
            perms.set_mode(perms.mode() | 0o200);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }
    #[cfg(windows)]
    {
        if let Ok(meta) = std::fs::metadata(path) {
            let mut perms = meta.permissions();
            perms.set_readonly(false);
            std::fs::set_permissions(path, perms).unwrap();
        }
    }
    std::fs::write(path, contents).unwrap();
}

// ---------------------------------------------------------------- фаза sync1

async fn phase_sync1() {
    let fixture = fixture();
    let (verified, transport) = client_and_manifest(&fixture).await;
    let manifest = &verified.manifest;

    // релиз ещё без групп: списки пусты
    assert!(
        manifest.verify_exclusion.is_empty() && manifest.live_verify.is_empty(),
        "в релизе без групп списки должны быть пусты"
    );
    // а legacy-мод ещё раздаётся
    assert!(
        manifest
            .files
            .iter()
            .any(|f| f.path == "mods/legacy/old.jar"),
        "до настройки исключений legacy-мод входит в манифест"
    );

    // первая синхронизация: всё скачивается
    let outcome = run_sync(&fixture, &transport, manifest).await;
    println!("sync1: {outcome:?}");
    assert_eq!(outcome.downloaded, 11, "все 11 файлов должны скачаться");

    let profile = fixture.root.join("profile");
    assert_eq!(read(&profile.join("mods/jei.jar")), "мод первый");
    assert_eq!(read(&profile.join("mods/legacy/old.jar")), "устаревший мод");

    // ---- игрок живёт в папке: тех-папки, мусор, порча ----
    // (управляемые файлы в релизе без групп доступны только на чтение —
    // настроек игрок ещё менять не может, это проверим после v2)
    let tech = profile.join("mods/.index");
    std::fs::create_dir_all(&tech).unwrap();
    std::fs::write(tech.join("cache.db"), "индекс модов").unwrap();
    std::fs::create_dir_all(profile.join("logs")).unwrap();
    std::fs::write(profile.join("logs/latest.log"), "журнал игрока").unwrap();
    std::fs::create_dir_all(profile.join("saves")).unwrap();
    std::fs::write(profile.join("saves/world.dat"), "мир игрока").unwrap();
    std::fs::write(profile.join("junk.txt"), "мусор").unwrap();
    std::fs::create_dir_all(profile.join("screenshots")).unwrap();
    std::fs::write(profile.join("screenshots/скрин.png"), "скрин игрока").unwrap();
    // порча проверяемого файла и удаление мода
    force_write(&profile.join("libraries/com/example/lib.jar"), "испорчена");
    std::fs::remove_file(profile.join("mods/jei.jar")).unwrap();

    // ---- игрок подкидывает чужой файл в mods/ и заводит чужую папку ----
    // (сценарий живого бага: без зеркальной чистки файл переживал все
    // перезапуски, игра падала от живой проверки и уходила в цикл крашей)
    std::fs::write(profile.join("mods/Текстовый документ.txt"), "чит").unwrap();
    std::fs::create_dir_all(profile.join("mods/cheats")).unwrap();
}

// ---------------------------------------------------------------- фаза sync2

async fn phase_sync2() {
    let fixture = fixture();
    let (verified, transport) = client_and_manifest(&fixture).await;
    let manifest = &verified.manifest;

    // группы доехали по сети в подписанном манифесте
    let excl: Vec<&str> = manifest
        .verify_exclusion
        .iter()
        .map(String::as_str)
        .collect();
    let ver: Vec<&str> = manifest.live_verify.iter().map(String::as_str).collect();
    assert!(excl.contains(&"mods/.index/"), "исключения: {excl:?}");
    assert!(excl.contains(&"logs/"), "исключения: {excl:?}");
    assert!(excl.contains(&"screenshots/"), "исключения: {excl:?}");
    assert!(excl.contains(&"mods/legacy/"), "исключения: {excl:?}");
    assert!(ver.contains(&"mods/"), "проверка: {ver:?}");
    assert!(ver.contains(&"libraries/"), "проверка: {ver:?}");
    assert!(ver.contains(&"versions/"), "проверка: {ver:?}");

    let profile = fixture.root.join("profile");
    let state = fixture.root.join("state");

    // повторная синхронизация: лечение и чистка
    let outcome = run_sync(&fixture, &transport, manifest).await;
    println!("sync2: {outcome:?}");
    assert_eq!(
        outcome.downloaded + outcome.linked,
        2,
        "перекачаны/восстановлены только испорченная библиотека и удалённый мод"
    );
    assert_eq!(
        outcome.pruned, 2,
        "чужой файл и чужая пустая папка из verify-зоны удалены, исключённый legacy-мод не тронут"
    );

    // зеркальная чистка: цикл крашей разорван — нарушителя нет до запуска игры
    assert!(
        !profile.join("mods/Текстовый документ.txt").exists(),
        "чужой файл удаляется при синхронизации"
    );
    assert!(
        !profile.join("mods/cheats").exists(),
        "чужая пустая папка удалена"
    );

    // подсказки сервера: пустые папки группы воссоздаются у клиента
    let hints: Vec<&str> = manifest
        .directory_hints
        .iter()
        .map(String::as_str)
        .collect();
    assert!(
        hints.contains(&"mods/server-empty") && hints.contains(&"mods/nested/пустая"),
        "подсказки пустых папок доехали в манифест: {hints:?}"
    );
    assert!(
        profile.join("mods/server-empty").exists(),
        "пустая папка сервера воссоздана у клиента"
    );
    assert!(
        profile.join("mods/nested/пустая").exists(),
        "вложенная пустая папка сервера тоже воссоздана"
    );

    // лечение
    assert_eq!(
        read(&profile.join("libraries/com/example/lib.jar")),
        "библиотека примера"
    );
    assert_eq!(read(&profile.join("mods/jei.jar")), "мод первый");

    // тех-папки игрока не тронуты
    assert_eq!(read(&profile.join("mods/.index/cache.db")), "индекс модов");
    assert_eq!(read(&profile.join("logs/latest.log")), "журнал игрока");
    assert_eq!(read(&profile.join("screenshots/скрин.png")), "скрин игрока");

    // исключённый путь из прежнего леджера пережил чистку
    assert_eq!(read(&profile.join("mods/legacy/old.jar")), "устаревший мод");

    // пользовательские файлы целы (настройки игрок ещё не менял)
    assert_eq!(read(&profile.join("options.txt")), "настройки клиента");
    assert_eq!(read(&profile.join("saves/world.dat")), "мир игрока");
    assert_eq!(read(&profile.join("junk.txt")), "мусор");

    // после лечения всё сходится с манифестом
    assert!(sync::verify_contents(&profile, &state).is_empty());

    // группа userWritable сняла бит только-чтения: теперь игрок пишет настройки
    std::fs::write(profile.join("options.txt"), "настройки игрока").unwrap();
    // и ещё один круг синхронизации: настройки игрока не затираются
    let again = run_sync(&fixture, &transport, manifest).await;
    println!("sync2b: {again:?}");
    assert_eq!(
        again.downloaded + again.linked,
        0,
        "повторный круг ничего не перекачивает"
    );
    assert_eq!(read(&profile.join("options.txt")), "настройки игрока");
    assert!(sync::verify_contents(&profile, &state).is_empty());
}

// --------------------------------------------------------------- фаза watch1

async fn phase_watch1() {
    let fixture = fixture();
    let (verified, transport) = client_and_manifest(&fixture).await;
    assert!(
        verified.manifest.live_verify.is_empty(),
        "релиз без групп проверки"
    );
    let outcome = run_sync(&fixture, &transport, &verified.manifest).await;
    println!("watch1 sync: {outcome:?}");
    let profile = fixture.root.join("profile");
    let watch = sync::IntegrityWatch::start(&verified.manifest, &profile, &HashSet::new()).unwrap();
    assert!(
        watch.is_none(),
        "без liveVerify наблюдение не запускается"
    );
}

// --------------------------------------------------------------- фаза watch2

async fn phase_watch2() {
    let fixture = fixture();
    let (verified, transport) = client_and_manifest(&fixture).await;
    let manifest = verified.manifest;
    let outcome = run_sync(&fixture, &transport, &manifest).await;
    println!("watch2 sync: {outcome:?}");

    let profile = fixture.root.join("profile");
    // тех-папка существует ещё ДО старта игры — как у живого игрока,
    // накопившего индекс за прошлые сессии. Вотчер обязан её видеть
    // и при этом молчать: исключённые пути не проверяются.
    std::fs::create_dir_all(profile.join("mods/.index")).unwrap();
    std::fs::write(
        profile.join("mods/.index/cache.db"),
        "индекс прошлой сессии",
    )
    .unwrap();
    let watch = sync::IntegrityWatch::start(&manifest, &profile, &HashSet::new())
        .unwrap()
        .expect("с liveVerify наблюдение запускается");

    // «игра»: реальный живой процесс
    let mut game = dummy_game()
        .spawn()
        .expect("игра должна запуститься");

    // доброкачественные записи: userWritable, исключённые пути — тишина.
    // Окно больше интервала страховочного досмотра (30 с): исключённые
    // пути обязаны молчать и в событиях, и в досмотре по таймеру.
    std::fs::write(profile.join("options.txt"), "игра меняет настройки").unwrap();
    std::fs::write(profile.join("mods/.index/runtime.db"), "игра пишет индекс").unwrap();
    std::fs::create_dir_all(profile.join("logs")).unwrap();
    std::fs::write(profile.join("logs/latest.log"), "игра пишет журнал").unwrap();
    let quiet = tokio::time::timeout(Duration::from_secs(33), watch.violated()).await;
    assert!(
        quiet.is_err(),
        "доброкачественные записи (включая исключённые тех-папки) не должны триггерить защиту"
    );

    // порча проверяемого файла: нарушение и глушение игры
    force_write(&profile.join("mods/jei.jar"), "читерский мод");
    let violation = tokio::time::timeout(Duration::from_secs(6), watch.violated())
        .await
        .expect("порча должна быть поймана вживую")
        .expect("наблюдатель жив");
    println!("нарушение: {violation}");
    assert_eq!(violation.path, "mods/jei.jar");
    assert_eq!(violation.kind, sync::ViolationKind::Modified);

    game.kill().await.expect("игра должна быть остановлена");
    let status = game.wait().await.unwrap();
    assert!(!status.success(), "процесс игры должен быть остановлен");

    // вторая «игра»: чужой файл в проверяемой папке
    let watch2 = sync::IntegrityWatch::start(&manifest, &profile, &HashSet::new())
        .unwrap()
        .expect("повторное наблюдение");
    let mut game2 = dummy_game()
        .spawn()
        .expect("вторая игра должна запуститься");
    std::fs::write(profile.join("libraries/injected.dll"), "инъекция").unwrap();
    let violation = tokio::time::timeout(Duration::from_secs(6), watch2.violated())
        .await
        .expect("чужой файл должен быть пойман вживую")
        .expect("наблюдатель жив");
    println!("нарушение 2: {violation}");
    assert_eq!(violation.kind, sync::ViolationKind::Added);
    game2
        .kill()
        .await
        .expect("вторая игра должна быть остановлена");
    let status2 = game2.wait().await.unwrap();
    assert!(
        !status2.success(),
        "второй процесс игры должен быть остановлен"
    );
}

#[tokio::test]
#[ignore = "живой прогон обвязкой scripts/live через LAMINARA_LIVE_FIXTURE"]
async fn live_client_phases() {
    match std::env::var("LAMINARA_LIVE_PHASE").unwrap().as_str() {
        "sync1" => phase_sync1().await,
        "sync2" => phase_sync2().await,
        "watch1" => phase_watch1().await,
        "watch2" => phase_watch2().await,
        other => panic!("неизвестная фаза: {other}"),
    }
}
