pub mod guard;
pub mod lifecycle;
pub mod profile;

use std::io::Read;
use std::path::Path;

use crate::account::GameSession;
use crate::error::CoreError;
use crate::features::LaunchExtras;
use profile::LaunchProfile;

pub const LAUNCH_PROFILE_NAME: &str = "laminara.profile.json";

pub struct LaunchInputs<'a> {
    pub profile: &'a LaunchProfile,
    pub profile_dir: &'a Path,
    pub game_dir: &'a Path,
    pub java_bin: &'a Path,
    pub natives_dir: &'a Path,
    pub yggdrasil_root: &'a str,
    pub authlib_jar: &'a Path,
    pub prefetch_b64: &'a str,
    pub session: &'a GameSession,
    pub jvm_tuning: &'a [String],
    pub extras: &'a LaunchExtras,
    pub client_version: &'a str,
}

fn excluded(entry: &str, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|pattern| matches_pattern(entry, pattern))
}

fn matches_pattern(entry: &str, pattern: &str) -> bool {
    match pattern.split_once('*') {
        None => entry == pattern,
        Some((head, tail)) => {
            entry.len() >= head.len() + tail.len()
                && entry.starts_with(head)
                && entry.ends_with(tail)
        }
    }
}

fn separator(os: &str) -> &'static str {
    if os == "windows" {
        ";"
    } else {
        ":"
    }
}

fn version_id(profile: &LaunchProfile) -> String {
    if !profile.version_id.is_empty() {
        return profile.version_id.clone();
    }
    profile
        .client_jar
        .rsplit('/')
        .next()
        .and_then(|f| f.strip_suffix(".jar"))
        .unwrap_or("client")
        .to_string()
}

fn substitute(arg: &str, dirs: &LaunchDirs, sep: &str, version: &str) -> String {
    arg.replace("${library_directory}", &dirs.libraries)
        .replace("${natives_directory}", &dirs.natives)
        .replace("${classpath_separator}", sep)
        .replace("${version_name}", version)
}

struct LaunchDirs {
    libraries: String,
    natives: String,
}

pub(crate) fn game_command(input: &LaunchInputs) -> Result<tokio::process::Command, CoreError> {
    let profile_dir = std::path::absolute(input.profile_dir)?;
    let game_dir = std::path::absolute(input.game_dir)?;
    let java_bin = std::path::absolute(input.java_bin)?;
    let natives_dir = std::path::absolute(input.natives_dir)?;
    let authlib_jar = std::path::absolute(input.authlib_jar)?;
    // Сторож обязателен: файл кладёт синк из манифеста; его отсутствие
    // после синка означает, что сборка устарела.
    let argv = build_argv(&LaunchInputs {
        profile_dir: &profile_dir,
        game_dir: &game_dir,
        java_bin: &java_bin,
        natives_dir: &natives_dir,
        authlib_jar: &authlib_jar,
        ..*input
    });
    let mut command = crate::process::async_command(&argv[0]);
    command.args(&argv[1..]).current_dir(game_dir);
    // Игра не переживает лаунчер: ни закрытие окна, ни панику, ни SIGKILL.
    lifecycle::configure(&mut command);
    Ok(command)
}

pub fn build_argv(input: &LaunchInputs) -> Vec<String> {
    let profile = input.profile;
    let sep = separator(&profile.os);
    let version = version_id(profile);
    let join = |rel: &str| input.profile_dir.join(rel).to_string_lossy().into_owned();
    let natives_dir = input.natives_dir.to_string_lossy().into_owned();
    let dirs = LaunchDirs {
        libraries: join("libraries"),
        natives: natives_dir.clone(),
    };

    let mut argv: Vec<String> = vec![input.java_bin.to_string_lossy().into_owned()];

    if profile.os == "osx" || profile.os == "macos" {
        argv.push("-XstartOnFirstThread".into());
    }
    argv.push(format!("-Djava.library.path={natives_dir}"));
    argv.push(format!(
        "-Dorg.lwjgl.system.SharedLibraryExtractPath={natives_dir}"
    ));
    argv.push("-Dminecraft.launcher.brand=laminara".into());
    argv.push(format!(
        "-Dminecraft.launcher.version={}",
        input.client_version
    ));
    argv.extend(input.jvm_tuning.iter().cloned());
    // Чужой агент к живой игре не подцепится: Attach API закрыт.
    // Свои агенты (authlib-injector) это не задевает — они грузятся со стартом.
    argv.push("-XX:+DisableAttachMechanism".into());

    argv.push(format!(
        "-javaagent:{}={}",
        input.authlib_jar.to_string_lossy(),
        input.yggdrasil_root
    ));
    argv.push("-Dauthlibinjector.side=client".into());
    argv.push(format!(
        "-Dauthlibinjector.yggdrasil.prefetched={}",
        input.prefetch_b64
    ));

    let classpath_files: Vec<String> = input
        .extras
        .classpath_first
        .iter()
        .chain(profile.classpath.iter())
        .chain(input.extras.classpath.iter())
        .filter(|entry| !excluded(entry, &input.extras.classpath_exclude))
        .map(|entry| join(entry))
        .collect();
    let classpath = classpath_files.join(sep);
    argv.push("-cp".into());
    argv.push(classpath);

    // 4-й уровень защиты: сторож классов вшит в лаунчер, лаунчер раскладывает
    // его в libraries/laminara/guard/ профиля и регистрирует в полученном
    // манифесте (см. guard::manifest_entry). Живой контроль целостности
    // следит за бинарем как за любым файлом библиотек.
    if let Some(agent) = guard::deploy(input.profile_dir, &classpath_files) {
        argv.push(format!(
            "-agentpath:{}=port={},mode=enforce",
            agent.path.to_string_lossy(),
            agent.port
        ));
    }

    for arg in profile.jvm_args.iter().chain(input.extras.jvm_args.iter()) {
        argv.push(substitute(arg, &dirs, sep, &version));
    }

    argv.push(
        input
            .extras
            .main_class
            .clone()
            .unwrap_or_else(|| profile.main_class.clone()),
    );

    let session = input.session;
    argv.extend([
        "--username".into(),
        session.name.clone(),
        "--version".into(),
        version.clone(),
        "--gameDir".into(),
        input.game_dir.to_string_lossy().into_owned(),
        "--assetsDir".into(),
        join("assets"),
        "--assetIndex".into(),
        profile.asset_index.clone(),
        "--uuid".into(),
        session.uuid.clone(),
        "--accessToken".into(),
        session.access_token.clone(),
        "--userProperties".into(),
        "{}".into(),
        "--clientId".into(),
        String::new(),
        "--xuid".into(),
        String::new(),
        "--userType".into(),
        "msa".into(),
        "--versionType".into(),
        "release".into(),
    ]);

    for arg in profile
        .game_args
        .iter()
        .chain(input.extras.game_args.iter())
    {
        argv.push(substitute(arg, &dirs, sep, &version));
    }

    argv
}

pub fn extract_natives(
    profile: &LaunchProfile,
    profile_dir: &Path,
    natives_dir: &Path,
) -> Result<(), CoreError> {
    if natives_dir.exists() {
        std::fs::remove_dir_all(natives_dir)
            .map_err(|e| CoreError::Launch(format!("clear natives: {e}")))?;
    }
    std::fs::create_dir_all(natives_dir)
        .map_err(|e| CoreError::Launch(format!("create natives: {e}")))?;

    for entry in &profile.natives {
        let jar_path = profile_dir.join(entry);
        let file = std::fs::File::open(&jar_path)
            .map_err(|e| CoreError::Launch(format!("open native {}: {e}", jar_path.display())))?;
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|e| CoreError::Launch(format!("read native jar: {e}")))?;
        for index in 0..archive.len() {
            let mut member = archive
                .by_index(index)
                .map_err(|e| CoreError::Launch(e.to_string()))?;
            if member.is_dir() {
                continue;
            }
            let name = member.name().to_string();
            if name.starts_with("META-INF/") {
                continue;
            }
            let file_name = match Path::new(&name).file_name() {
                Some(n) => n.to_owned(),
                None => continue,
            };
            let dest = natives_dir.join(file_name);
            let mut buffer = Vec::with_capacity(member.size() as usize);
            member
                .read_to_end(&mut buffer)
                .map_err(|e| CoreError::Launch(e.to_string()))?;
            std::fs::write(&dest, &buffer).map_err(|e| CoreError::Launch(e.to_string()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn session() -> GameSession {
        GameSession {
            uuid: "0af1c2d3e4f5".into(),
            name: "Neo".into(),
            access_token: "AT".into(),
            client_token: "CT".into(),
        }
    }

    fn base_profile() -> LaunchProfile {
        LaunchProfile {
            main_class: "net.minecraft.client.main.Main".into(),
            java_component: "java-runtime-delta".into(),
            java_major: 21,
            os: "windows".into(),
            arch: "x86_64".into(),
            platform_key: "windows-x64".into(),
            java_bin: String::new(),
            version_id: "1.21.1".into(),
            asset_index: "17".into(),
            client_jar: "versions/1.21.1/1.21.1.jar".into(),
            classpath: vec![
                "libraries/a/a.jar".into(),
                "versions/1.21.1/1.21.1.jar".into(),
            ],
            natives: vec![],
            jvm_args: vec![],
            game_args: vec![],
            runtime: "runtime/windows-x64".into(),
        }
    }

    struct Paths {
        java: PathBuf,
        natives: PathBuf,
        jar: PathBuf,
        dir: PathBuf,
        game: PathBuf,
    }

    fn paths() -> Paths {
        Paths {
            java: PathBuf::from("/p/runtime/windows-x64/bin/java"),
            natives: PathBuf::from("/p/natives/windows-x64"),
            jar: PathBuf::from("/res/authlib-injector.jar"),
            dir: PathBuf::from("/p"),
            game: PathBuf::from("/p"),
        }
    }

    fn no_extras() -> LaunchExtras {
        LaunchExtras::default()
    }

    #[test]
    fn relative_launch_paths_survive_changed_working_dir() {
        const CHILD_ARGV: &str = "LAMINARA_TEST_RELATIVE_LAUNCH_ARGV";
        if let Ok(encoded) = std::env::var(CHILD_ARGV) {
            let argv: Vec<String> = serde_json::from_str(&encoded).unwrap();
            let value = |name: &str| &argv[argv.iter().position(|arg| arg == name).unwrap() + 1];
            for entry in value("-cp").split(if cfg!(windows) { ';' } else { ':' }) {
                assert_eq!(std::fs::read(entry).unwrap(), b"library");
            }
            assert_eq!(
                std::fs::canonicalize(value("--gameDir")).unwrap(),
                std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap()
            );
            assert!(Path::new(value("--assetsDir")).is_dir());
            let natives = argv
                .iter()
                .find_map(|arg| arg.strip_prefix("-Djava.library.path="))
                .unwrap();
            assert!(Path::new(natives).is_dir());
            let injector = argv
                .iter()
                .find_map(|arg| arg.strip_prefix("-javaagent:"))
                .unwrap()
                .split('=')
                .next()
                .unwrap();
            assert_eq!(std::fs::read(injector).unwrap(), b"injector");
            return;
        }
        let temporary = tempfile::Builder::new()
            .prefix("launch paths ")
            .tempdir_in(".")
            .unwrap();
        let relative = temporary
            .path()
            .strip_prefix(std::env::current_dir().unwrap())
            .unwrap_or(temporary.path());
        let paths = Paths {
            dir: relative.join("profile"),
            game: relative.join("game files"),
            java: relative.join(if cfg!(windows) { "java.exe" } else { "java" }),
            natives: relative.join("native files"),
            jar: relative.join("injector.jar"),
        };
        for dir in [
            &paths.dir,
            &paths.game,
            &paths.natives,
            &paths.dir.join("assets"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(paths.dir.join("library.jar"), b"library").unwrap();
        std::fs::write(&paths.jar, b"injector").unwrap();
        std::fs::copy(std::env::current_exe().unwrap(), &paths.java).unwrap();
        let mut profile = base_profile();
        profile.os = if cfg!(windows) { "windows" } else { "linux" }.into();
        profile.classpath = vec!["library.jar".into()];
        let session = session();
        let extras = no_extras();
        let command = game_command(&inputs(&profile, &session, &paths, &[], &extras)).unwrap();
        let args: Vec<String> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .collect();
        let output = crate::process::command(command.as_std().get_program())
            .args([
                "--exact",
                "launch::tests::relative_launch_paths_survive_changed_working_dir",
                "--nocapture",
            ])
            .current_dir(command.as_std().get_current_dir().unwrap())
            .env(CHILD_ARGV, serde_json::to_string(&args).unwrap())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn inputs<'a>(
        profile: &'a LaunchProfile,
        session: &'a GameSession,
        paths: &'a Paths,
        tuning: &'a [String],
        extras: &'a LaunchExtras,
    ) -> LaunchInputs<'a> {
        LaunchInputs {
            profile,
            profile_dir: &paths.dir,
            game_dir: &paths.game,
            java_bin: &paths.java,
            natives_dir: &paths.natives,
            yggdrasil_root: "https://eu-1.example.net/yggdrasil/",
            authlib_jar: &paths.jar,
            prefetch_b64: "PREFETCH",
            session,
            jvm_tuning: tuning,
            extras,
            client_version: "0.1.0",
        }
    }

    #[test]
    fn vanilla_argv_supplies_base() {
        let profile = base_profile();
        let session = session();
        let paths = paths();
        let tuning = vec!["-Xmx4G".to_string()];
        let argv = build_argv(&inputs(&profile, &session, &paths, &tuning, &no_extras()));
        let line = argv.join(" ");

        assert_eq!(argv[0], "/p/runtime/windows-x64/bin/java");
        assert!(line.contains("-Xmx4G"));
        assert!(line
            .contains("-javaagent:/res/authlib-injector.jar=https://eu-1.example.net/yggdrasil/"));
        assert!(line.contains("-Dauthlibinjector.yggdrasil.prefetched=PREFETCH"));
        assert!(line.contains("net.minecraft.client.main.Main"));
        assert!(line.contains("--username Neo"));
        assert!(line.contains("--accessToken AT"));
        assert!(line.contains("--uuid 0af1c2d3e4f5"));
        assert!(line.contains("--userType msa"));
        assert!(
            line.contains("--userProperties {}"),
            "без --userProperties клиенты до 1.8 не стартуют: joptsimple требует эту опцию"
        );
        let cp = argv.iter().position(|a| a == "-cp").unwrap();
        assert!(argv[cp + 1].contains(";"), "windows classpath separator");
        assert!(
            argv[cp + 1].contains("versions/1.21.1/1.21.1.jar")
                || argv[cp + 1].contains("versions\\1.21.1")
        );
    }

    #[test]
    fn neoforge_appends_loader_extras_with_substitution() {
        let mut profile = base_profile();
        profile.main_class = "cpw.mods.bootstraplauncher.BootstrapLauncher".into();
        profile.jvm_args = vec![
            "-DlibraryDirectory=${library_directory}".into(),
            "-p".into(),
            "${library_directory}/cpw/mods/bootstraplauncher/2.0.2/bootstraplauncher-2.0.2.jar${classpath_separator}${library_directory}/cpw/mods/securejarhandler/3.0.8/securejarhandler-3.0.8.jar".into(),
            "--add-modules".into(),
            "ALL-MODULE-PATH".into(),
            "-DignoreList=client-extra,${version_name}.jar".into(),
        ];
        profile.game_args = vec![
            "--fml.neoForgeVersion".into(),
            "21.1.235".into(),
            "--fml.mcVersion".into(),
            "1.21.1".into(),
            "--launchTarget".into(),
            "forgeclient".into(),
        ];
        let session = session();
        let paths = paths();
        let argv = build_argv(&inputs(&profile, &session, &paths, &[], &no_extras()));
        let line = argv.join(" ");

        let libraries = paths.dir.join("libraries").to_string_lossy().into_owned();
        assert!(line.contains("cpw.mods.bootstraplauncher.BootstrapLauncher"));
        assert!(line.contains(&format!("-DlibraryDirectory={libraries}")));
        assert!(line.contains("-DignoreList=client-extra,1.21.1.jar"));
        assert!(line.contains(&format!(
            "bootstraplauncher-2.0.2.jar;{libraries}/cpw/mods/securejarhandler"
        )));
        assert!(line.contains("--add-modules ALL-MODULE-PATH"));
        assert!(line.contains("--launchTarget forgeclient"));
        assert!(line.contains("--fml.mcVersion 1.21.1"));
        assert!(!line.contains("${"), "no unsubstituted placeholders remain");
    }

    #[test]
    fn recipe_args_resolve_the_natives_directory() {
        let mut profile = base_profile();
        profile.main_class = "com.gtnewhorizons.retrofuturabootstrap.MainStartOnFirstThread".into();
        profile.jvm_args = vec![
            "-Djna.tmpdir=${natives_directory}".into(),
            "-Dio.netty.native.workdir=${natives_directory}".into(),
            "-Djava.system.class.loader=com.gtnewhorizons.retrofuturabootstrap.RfbSystemClassLoader"
                .into(),
        ];
        profile.game_args = vec![
            "--tweakClass".into(),
            "cpw.mods.fml.common.launcher.FMLTweaker".into(),
        ];
        let session = session();
        let paths = paths();
        let argv = build_argv(&inputs(&profile, &session, &paths, &[], &no_extras()));
        let line = argv.join(" ");

        let natives = paths.natives.to_string_lossy().into_owned();
        assert!(line.contains(&format!("-Djna.tmpdir={natives}")));
        assert!(line.contains(&format!("-Dio.netty.native.workdir={natives}")));
        assert!(line.contains("RfbSystemClassLoader"));
        assert!(line.contains("--tweakClass cpw.mods.fml.common.launcher.FMLTweaker"));
        assert!(!line.contains("${"), "no unsubstituted placeholders remain");
    }

    #[test]
    fn build_args_lead_the_command_and_replace_the_main_class() {
        let mut profile = base_profile();
        profile.classpath = vec![
            "libraries/org/lwjgl/lwjgl/lwjgl-2.9.1.jar".into(),
            "versions/client.jar".into(),
        ];
        profile.main_class = "net.minecraft.launchwrapper.Launch".into();
        let session = session();
        let paths = paths();
        let extras = LaunchExtras {
            classpath_first: vec!["libraries/patches/forgePatches.jar".into()],
            classpath_exclude: vec!["libraries/org/lwjgl/lwjgl/*".into()],
            main_class: Some("com.example.Boot".into()),
            jvm_args: vec![
                "--add-opens".into(),
                "java.base/java.lang=ALL-UNNAMED".into(),
            ],
            ..Default::default()
        };
        let argv = build_argv(&inputs(&profile, &session, &paths, &[], &extras));

        let classpath = argv[argv.iter().position(|a| a == "-cp").expect("-cp") + 1].clone();
        let first = classpath.split(separator(&profile.os)).next().unwrap();
        assert!(
            first.ends_with("forgePatches.jar"),
            "ранний classpath не первый: {classpath}"
        );
        assert!(
            !classpath.contains("lwjgl-2.9.1.jar"),
            "исключение не сработало: {classpath}"
        );
        assert!(argv.contains(&"com.example.Boot".to_string()));
        assert!(!argv.contains(&"net.minecraft.launchwrapper.Launch".to_string()));
        let opens = argv
            .iter()
            .position(|a| a == "--add-opens")
            .expect("--add-opens");
        assert_eq!(argv[opens + 1], "java.base/java.lang=ALL-UNNAMED");
    }

    #[test]
    fn optional_mods_extend_the_launch_command() {
        let mut profile = base_profile();
        profile.jvm_args = vec!["-Dprofile.flag=1".into()];
        profile.game_args = vec!["--profileArg".into()];
        let session = session();
        let paths = paths();
        let extras = LaunchExtras {
            jvm_args: vec!["-Diris.enable=true".into()],
            game_args: vec!["--zoom".into()],
            classpath: vec!["mods/iris.jar".into()],
            ..Default::default()
        };
        let argv = build_argv(&inputs(&profile, &session, &paths, &[], &extras));
        let at = |needle: &str| {
            argv.iter()
                .position(|a| a == needle)
                .unwrap_or_else(|| panic!("{needle} is missing from {argv:?}"))
        };
        let main_class = at(&profile.main_class);
        let cp = at("-cp");

        assert!(at("-Dprofile.flag=1") < at("-Diris.enable=true"));
        assert!(at("-Diris.enable=true") < main_class);
        assert!(at("--profileArg") < at("--zoom"));
        assert!(main_class < at("--profileArg"));

        let classpath: Vec<&str> = argv[cp + 1].split(';').collect();
        assert_eq!(classpath.len(), 3);
        assert!(classpath[2].ends_with("mods/iris.jar"));
    }
}

#[cfg(test)]
mod boot {
    use super::*;
    use crate::features::LaunchExtras;
    use std::io::{Read, Seek, SeekFrom};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    const REACHED_GRAPHICS: &[&str] = &[
        "glfwInit",
        "Unable to initialize GLFW",
        "Failed to initialize GLFW",
        "No available video device",
        "libXcursor",
        "Failed to initialize graphics",
        "org.lwjgl",
        "org.lwjglx",
        "Failed to create window",
        "Setting user:",
        "Backend library: LWJGL",
    ];

    const HEAD_BYTES: u64 = 256 * 1024;

    fn as_the_player_gets_it(
        prepared: &Path,
        platform_dir: &Path,
        manifest_path: &Path,
    ) -> PathBuf {
        use prost::Message;
        let bytes = std::fs::read(manifest_path).expect("файл манифеста");
        let manifest = crate::proto::core::v1::Manifest::decode(bytes.as_slice())
            .expect("манифест не разобрать");
        let target = prepared.with_extension("as-published");
        let _ = std::fs::remove_dir_all(&target);
        for file in &manifest.files {
            let from = [platform_dir.join(&file.path), prepared.join(&file.path)]
                .into_iter()
                .find(|candidate| candidate.is_file())
                .unwrap_or_else(|| panic!("{} есть в манифесте, но не в сборке", file.path));
            let to = target.join(&file.path);
            std::fs::create_dir_all(to.parent().expect("папка")).expect("создание папки");
            std::fs::copy(&from, &to).expect("копирование файла сборки");
        }
        eprintln!(
            "BOOT: собрал сборку из манифеста — {} файлов в {}",
            manifest.files.len(),
            target.display()
        );
        target
    }

    fn head_of(path: &Path) -> String {
        let Ok(mut file) = std::fs::File::open(path) else {
            return String::new();
        };
        let mut buffer = Vec::new();
        let _ = file.seek(SeekFrom::Start(0));
        let _ = file.take(HEAD_BYTES).read_to_end(&mut buffer);
        String::from_utf8_lossy(&buffer).into_owned()
    }

    #[test]
    fn a_prepared_build_starts_the_game_up_to_graphics() {
        let Ok(root) = std::env::var("LAMINARA_BOOT_PROFILE") else {
            eprintln!("BOOT: задайте LAMINARA_BOOT_PROFILE=<папка собранной сборки>, чтобы прогнать запуск");
            return;
        };
        let prepared = PathBuf::from(root);
        let key = std::env::var("LAMINARA_BOOT_PLATFORM").unwrap_or_else(|_| "linux".into());
        let mut prepared_platform = prepared.join("platforms").join(&key);
        if !prepared_platform.is_dir() {
            prepared_platform = prepared.clone();
        }
        let root = match std::env::var("LAMINARA_BOOT_MANIFEST") {
            Ok(manifest) => {
                as_the_player_gets_it(&prepared, &prepared_platform, Path::new(&manifest))
            }
            Err(_) => prepared,
        };
        let mut platform_dir = root.join("platforms").join(&key);
        if !platform_dir.is_dir() {
            platform_dir = root.clone();
        }

        let raw = std::fs::read_to_string(platform_dir.join(LAUNCH_PROFILE_NAME))
            .expect("laminara.profile.json");
        let profile: LaunchProfile = serde_json::from_str(&raw).expect("разбор профиля запуска");

        let natives = root.join(".natives-boot");
        extract_natives(&profile, &root, &natives).expect("распаковка нативов");

        let session = GameSession {
            uuid: "00000000000000000000000000000001".into(),
            name: "Boot".into(),
            access_token: "boot".into(),
            client_token: "boot".into(),
        };
        let java = platform_dir.join(&profile.java_bin);
        let extras = LaunchExtras::default();
        let argv = build_argv(&LaunchInputs {
            profile: &profile,
            profile_dir: &root,
            game_dir: &root,
            java_bin: &java,
            natives_dir: &natives,
            yggdrasil_root: "http://127.0.0.1:1/yggdrasil/",
            authlib_jar: &root.join("authlib-injector.jar"),
            prefetch_b64: "",
            session: &session,
            jvm_tuning: &["-Xmx2G".to_string()],
            extras: &extras,
            client_version: "boot",
        });

        let launchable: Vec<String> = argv
            .into_iter()
            .filter(|arg| !arg.starts_with("-javaagent:") && !arg.starts_with("-Dauthlibinjector."))
            .collect();

        let log = root.join(".boot.log");
        let file = std::fs::File::create(&log).expect("файл лога");
        let (program, rest) = match std::env::var("LAMINARA_BOOT_DISPLAY") {
            Ok(wrapper) if !wrapper.trim().is_empty() => (wrapper, launchable.as_slice()),
            _ => (launchable[0].clone(), &launchable[1..]),
        };
        let mut child = Command::new(&program)
            .args(rest)
            .current_dir(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::from(file.try_clone().expect("клон лога")))
            .stderr(Stdio::from(file))
            .spawn()
            .expect("запуск java");

        let seconds: u64 = std::env::var("LAMINARA_BOOT_SECONDS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(120);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
        let head = loop {
            let head = head_of(&log);
            let decided = REACHED_GRAPHICS.iter().any(|marker| head.contains(marker));
            let finished = child.try_wait().expect("ожидание java").is_some();
            if decided || finished || std::time::Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                break head;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        };
        match REACHED_GRAPHICS
            .iter()
            .find(|marker| head.contains(**marker))
        {
            Some(marker) => eprintln!(
                "BOOT: дошло до графики по признаку «{marker}», лог в {}",
                log.display()
            ),
            None => panic!(
                "сборка не дошла до графики — значит не запустится и у игрока. Лог в {}. Начало:
{}",
                log.display(),
                head.chars().take(4000).collect::<String>()
            ),
        }
    }
}
