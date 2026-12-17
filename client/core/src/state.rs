use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use ed25519_dalek::VerifyingKey;
use tokio_util::sync::CancellationToken;

use crate::account::{self, GameSession};
use crate::config::{ClientConfig, EndpointConfig};
use crate::endpoint::{EndpointPool, EndpointStatus};
use crate::error::CoreError;
use crate::launch::profile::LaunchProfile;
use crate::launch::guard;
use crate::launch::{extract_natives, game_command, LaunchInputs};
use crate::manifest::{verify_and_decode, VerifiedManifest};
use crate::paths::LaminaraPaths;
use crate::proto::api::v1::{ProfileSummary, Tokens};
use crate::proto::core::v1::{LauncherRelease, ObjectRef};
use crate::sync::{self, SyncOutcome, SyncProgress};
use crate::transport::Transport;
use crate::update;

pub struct Account {
    pub uuid: String,
    pub name: String,
    pub endpoint_id: String,
}

pub struct LoginResult {
    pub account: Account,
    pub tokens: Tokens,
    pub session: GameSession,
    pub machine: Option<crate::proto::api::v1::MachineVerdict>,
}

fn report_context() -> (std::collections::HashMap<String, String>, i64) {
    let mut details = std::collections::HashMap::new();
    details.insert("launcher".to_string(), env!("LAMINARA_VERSION").to_string());
    details.insert(
        "platform".to_string(),
        crate::platform::current().as_str_name().to_string(),
    );
    details.insert("os".to_string(), crate::machine::os_version());
    let happened_at_unix_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as i64)
        .unwrap_or_default();
    (details, happened_at_unix_nanos)
}

const MAX_PICTURE_BYTES: u64 = 4 << 20;
const MANIFEST_ATTEMPTS: u32 = 3;
const MANIFEST_RETRY_FIRST: std::time::Duration = std::time::Duration::from_secs(1);
const MANIFEST_RETRY_LONGEST: std::time::Duration = std::time::Duration::from_secs(4);

pub struct Core {
    paths: LaminaraPaths,
    config: ArcSwap<ClientConfig>,
    transport: Transport,
    pool: EndpointPool,
    verifying_keys: Vec<VerifyingKey>,
    client_token: String,
    machine_salt: Option<[u8; 32]>,
    machine_facts: tokio::sync::OnceCell<Arc<crate::machine::MachineFacts>>,
    manifests: std::sync::Mutex<std::collections::HashMap<String, Arc<VerifiedManifest>>>,
}

impl Core {
    pub async fn account_policy(&self) -> Result<crate::proto::api::v1::AccountPolicy, CoreError> {
        match self.pool.account_policy().await {
            Err(CoreError::App { code, .. }) if code == "unimplemented" => Ok(Default::default()),
            result => result,
        }
    }

    pub fn credentials(&self) -> (Option<String>, Option<String>) {
        (
            self.transport.access_token(),
            self.transport.machine_ticket(),
        )
    }

    pub fn restore_credentials(&self, credentials: (Option<String>, Option<String>)) {
        self.transport.set_access_token(credentials.0);
        self.transport.set_machine_ticket(credentials.1);
        self.manifests.lock().unwrap().clear();
    }

    pub fn new(paths: LaminaraPaths, config: ClientConfig) -> Result<Core, CoreError> {
        let verifying_keys = config.verifying_keys()?;
        let transport = Transport::default();
        let pool = EndpointPool::new(transport.clone(), config.endpoints.clone());
        let client_token = account::ensure_client_token(&paths.config_dir.join("client-token"))?;
        let machine_salt = crate::machine::parse_salt(&config.hwid_salt_hex);
        Ok(Core {
            paths,
            config: ArcSwap::from_pointee(config),
            transport,
            pool,
            verifying_keys,
            client_token,
            machine_salt,
            machine_facts: tokio::sync::OnceCell::new(),
            manifests: std::sync::Mutex::new(std::collections::HashMap::new()),
        })
    }

    pub fn config(&self) -> Arc<ClientConfig> {
        self.config.load_full()
    }

    pub fn current_base_url(&self) -> Option<String> {
        self.pool.current_base_url()
    }

    pub async fn probe_endpoints(&self) -> Vec<EndpointStatus> {
        self.pool.probe().await
    }

    async fn machine_facts(&self) -> Option<Arc<crate::machine::MachineFacts>> {
        let salt = self.machine_salt?;
        Some(
            self.machine_facts
                .get_or_init(|| async move {
                    Arc::new(crate::machine::MachineFacts::collect(&salt).await)
                })
                .await
                .clone(),
        )
    }

    pub async fn login(
        &self,
        username: &str,
        password: &str,
        two_factor_code: &str,
    ) -> Result<LoginResult, CoreError> {
        let facts = self.machine_facts().await;
        let response = self
            .pool
            .login(
                username.to_string(),
                password.to_string(),
                two_factor_code.to_string(),
                facts,
                env!("LAMINARA_VERSION").to_string(),
            )
            .await?;
        let tokens = response.tokens.ok_or_else(|| CoreError::App {
            code: "login".into(),
            message: "response missing tokens".into(),
        })?;
        let base = self.pool.current_base_url().ok_or(CoreError::NoEndpoint)?;
        self.transport.set_machine_ticket(
            response
                .machine
                .as_ref()
                .map(|verdict| verdict.machine_ticket.clone()),
        );
        let session = account::authenticate(
            &self.transport,
            &base,
            username,
            password,
            two_factor_code,
            &self.client_token,
        )
        .await?;
        self.transport.set_access_token(Some(tokens.access.clone()));
        let account = Account {
            uuid: session.uuid.clone(),
            name: session.name.clone(),
            endpoint_id: self.pool.id_for(&base).unwrap_or_default(),
        };
        Ok(LoginResult {
            account,
            tokens,
            session,
            machine: response.machine,
        })
    }

    pub async fn report_machine(&self) -> Result<(), CoreError> {
        let Some(facts) = self.machine_facts().await else {
            return Ok(());
        };
        let verdict = self
            .pool
            .report_machine(facts, env!("LAMINARA_VERSION").to_string())
            .await?;
        self.transport
            .set_machine_ticket(verdict.map(|verdict| verdict.machine_ticket));
        Ok(())
    }

    pub async fn player_skin(&self, uuid: &str) -> Result<Option<String>, CoreError> {
        let base = self.pool.current_base_url().ok_or(CoreError::NoEndpoint)?;
        account::head::skin_url(&self.transport, &base, uuid).await
    }

    pub async fn player_face(&self, skin_url: &str) -> Result<String, CoreError> {
        account::head::face_from_skin(&self.transport, skin_url).await
    }

    pub async fn report_crash(
        &self,
        build: String,
        build_version: String,
        loader: String,
        exit_code: i32,
        log: String,
    ) -> Result<String, CoreError> {
        let (details, happened_at_unix_nanos) = report_context();
        let response = self
            .pool
            .report_crash(crate::proto::api::v1::CrashReport {
                build,
                build_version,
                loader,
                exit_code,
                log,
                details,
                happened_at_unix_nanos,
            })
            .await?;
        if !response.accepted {
            return Err(CoreError::App {
                code: "crash".into(),
                message: response.message,
            });
        }
        Ok(response.message)
    }

    pub async fn report_launcher_log(&self, log: String) -> Result<String, CoreError> {
        let (details, happened_at_unix_nanos) = report_context();
        let response = self
            .pool
            .report_launcher_log(crate::proto::api::v1::LauncherLogReport {
                log,
                details,
                happened_at_unix_nanos,
            })
            .await?;
        if !response.accepted {
            return Err(CoreError::App {
                code: "launcher-log".into(),
                message: response.message,
            });
        }
        Ok(response.message)
    }

    pub async fn refresh(&self, refresh: &str) -> Result<Tokens, CoreError> {
        let tokens = self.pool.refresh(refresh.to_string()).await?;
        self.transport.set_access_token(Some(tokens.access.clone()));
        Ok(tokens)
    }

    pub fn sign_out(&self) {
        self.restore_credentials((None, None));
    }

    pub fn saved_accounts(&self) -> Vec<crate::config::SelectedAccount> {
        self.config().accounts()
    }

    pub fn remember_account(
        &self,
        account: crate::config::SelectedAccount,
    ) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        next.saved_accounts = next.accounts();
        next.saved_accounts
            .retain(|saved| saved.uuid != account.uuid);
        next.saved_accounts.push(account.clone());
        next.selected_account = Some(account);
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        self.manifests.lock().unwrap().clear();
        Ok(())
    }

    pub fn forget_account(&self, uuid: &str) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        next.saved_accounts = next.accounts();
        next.saved_accounts.retain(|saved| saved.uuid != uuid);
        if next
            .selected_account
            .as_ref()
            .is_some_and(|account| account.uuid == uuid)
        {
            next.selected_account = None;
        }
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }

    pub fn base_url_for(&self, endpoint_id: &str) -> Option<String> {
        self.config
            .load()
            .endpoints
            .iter()
            .find(|e| e.id == endpoint_id)
            .map(|e| e.base_url.clone())
    }

    pub async fn refresh_session(
        &self,
        base_url: &str,
        access_token: &str,
        client_token: &str,
    ) -> Result<GameSession, CoreError> {
        account::refresh(&self.transport, base_url, access_token, client_token).await
    }

    pub async fn news(&self) -> Result<Vec<crate::proto::api::v1::NewsItem>, CoreError> {
        self.pool.news().await
    }

    pub async fn list_profiles(&self) -> Result<Vec<ProfileSummary>, CoreError> {
        self.pool.list_profiles().await
    }

    pub async fn picture(&self, object: &ObjectRef) -> Result<Vec<u8>, CoreError> {
        let hash = object
            .hash
            .as_ref()
            .ok_or_else(|| CoreError::Sync("у картинки сборки нет хеша".into()))?;
        if object.size > MAX_PICTURE_BYTES {
            return Err(CoreError::Sync(format!(
                "картинка сборки весит {} байт, больше допустимого",
                object.size
            )));
        }
        let key = crate::manifest::object_key(hash.algo, &hash.value)?;
        let base = self.current_base_url().ok_or(CoreError::NoEndpoint)?;
        let url = format!("{}/objects/{}", base.trim_end_matches('/'), key);
        let body = self
            .transport
            .authorize(self.transport.client().get(&url))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| CoreError::Transport(crate::error::describe(&e)))?
            .bytes()
            .await
            .map_err(|e| CoreError::Transport(crate::error::describe(&e)))?;
        if body.len() as u64 != object.size
            || blake3::hash(&body).as_bytes() != hash.value.as_slice()
        {
            return Err(CoreError::Sync("картинка сборки пришла испорченной".into()));
        }
        Ok(body.to_vec())
    }

    pub async fn verified_manifest(
        &self,
        profile: &str,
    ) -> Result<Arc<VerifiedManifest>, CoreError> {
        let mut attempt = 0;
        let response = loop {
            attempt += 1;
            match self.pool.get_manifest(profile.to_string()).await {
                Ok(response) => break response,
                Err(error @ CoreError::Transport(_)) if attempt < MANIFEST_ATTEMPTS => {
                    tracing::warn!(%profile, attempt, %error, "манифест не дошёл, прошу ещё раз");
                    tokio::time::sleep(crate::backoff::pause(
                        attempt,
                        MANIFEST_RETRY_FIRST,
                        MANIFEST_RETRY_LONGEST,
                    ))
                    .await;
                }
                Err(error) => return Err(error),
            }
        };
        let verified = Arc::new(verify_and_decode(
            &self.verifying_keys,
            &response.manifest,
            &response.signature,
        )?);
        if let Ok(mut cache) = self.manifests.lock() {
            cache.insert(profile.to_string(), verified.clone());
        }
        Ok(verified)
    }

    fn cached_manifest(&self, profile: &str) -> Option<Arc<VerifiedManifest>> {
        self.manifests.lock().ok()?.get(profile).cloned()
    }

    pub fn profile_dir(&self, profile: &str) -> PathBuf {
        self.config.load().install_dir.join(profile)
    }

    fn state_dir(&self, profile: &str) -> PathBuf {
        self.profile_dir(profile).join(".laminara")
    }

    fn cas_dir(&self) -> PathBuf {
        let install_dir = self.config.load().install_dir.clone();
        let shared = self.paths.data_dir.join("objects");
        if same_volume(&install_dir, &self.paths.data_dir) {
            shared
        } else {
            install_dir.join(".laminara-cas")
        }
    }

    fn release_fingerprint_path(&self) -> PathBuf {
        self.paths.data_dir.join("launcher-release.fingerprint")
    }

    fn read_release_fingerprint(&self) -> Option<String> {
        std::fs::read_to_string(self.release_fingerprint_path())
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    }

    fn write_release_fingerprint(&self, fingerprint: &str) {
        let _ = std::fs::write(self.release_fingerprint_path(), fingerprint);
    }

    /// Хеш канонических байт подписанного релиза: меняется при каждой
    /// публикации, даже под тем же номером версии — лаунчер сверяется
    /// с ним, а не с номером.
    fn release_fingerprint(response_release: &[u8]) -> String {
        blake3::hash(response_release).to_hex().to_string()
    }

    pub async fn check_update(
        &self,
        current_version: &str,
    ) -> Result<Option<update::AvailableUpdate>, CoreError> {
        let response = self.pool.check_update(current_version.to_string()).await?;
        if response.release.is_empty() {
            return Ok(None);
        }
        let release: LauncherRelease = crate::manifest::verify_signed(
            &self.verifying_keys,
            &response.release,
            &response.signature,
        )?;
        let fingerprint = Self::release_fingerprint(&response.release);
        if !update::is_newer(&release.version, current_version) {
            if release.version != current_version {
                // Опубликованная версия старее нашей — откат не предлагаем.
                return Ok(None);
            }
            match self.read_release_fingerprint().as_deref() {
                None => {
                    // Первое знакомство с этой версией: запоминаем её хеш
                    // как текущее состояние и ничего не предлагаем.
                    self.write_release_fingerprint(&fingerprint);
                    return Ok(None);
                }
                Some(seen) if seen == fingerprint => return Ok(None),
                _ => {}
            }
            // Та же версия, но хеш другой: оператор перепёк байты —
            // предлагаем переустановку.
        }

        let layout = update::detect();
        let Some(artifact) = update::artifact_for(&release, crate::platform::current(), &layout)
        else {
            return Ok(None);
        };
        let object = artifact
            .object
            .as_ref()
            .ok_or_else(|| CoreError::Launch("release artifact has no object".into()))?;
        let hash = object
            .hash
            .as_ref()
            .ok_or_else(|| CoreError::Launch("release artifact has no hash".into()))?;

        let installer_only =
            artifact.kind == crate::proto::core::v1::LauncherArtifactKind::Installer as i32;
        let blocked_reason = match &layout {
            update::InstallLayout::Managed { reason } => Some(reason.clone()),
            _ if installer_only => Some("установка через инсталлятор".into()),
            _ => None,
        };

        Ok(Some(update::AvailableUpdate {
            version: release.version.clone(),
            notes: release.notes.clone(),
            mandatory: !release.minimum_version.is_empty()
                && update::compare(current_version, &release.minimum_version) < 0,
            file_name: artifact.file_name.clone(),
            size: object.size,
            object_key: crate::manifest::object_key(hash.algo, &hash.value)?,
            algo: hash.algo,
            hash_hex: hex::encode(&hash.value),
            can_install: blocked_reason.is_none(),
            blocked_reason,
        }))
    }

    pub async fn apply_update(
        &self,
        current_version: &str,
        relaunch_env: &[(&str, &str)],
        on_bytes: impl Fn(u64, u64) + Send + Sync,
    ) -> Result<Option<PathBuf>, CoreError> {
        let base = self.pool.current_base_url().ok_or(CoreError::NoEndpoint)?;
        let response = self.pool.check_update(current_version.to_string()).await?;
        if response.release.is_empty() {
            return Err(CoreError::Launch("no launcher release published".into()));
        }
        let release: LauncherRelease = crate::manifest::verify_signed(
            &self.verifying_keys,
            &response.release,
            &response.signature,
        )?;
        let fingerprint = Self::release_fingerprint(&response.release);
        let fresh = update::is_newer(&release.version, current_version)
            || (release.version == current_version
                && self.read_release_fingerprint().as_deref() != Some(&fingerprint));
        if !fresh {
            return Err(CoreError::Launch("already up to date".into()));
        }

        let layout = update::detect();
        let target = layout
            .target()
            .ok_or_else(|| {
                CoreError::Launch("this installation is managed and cannot self-update".into())
            })?
            .to_path_buf();
        let artifact = update::artifact_for(&release, crate::platform::current(), &layout)
            .ok_or_else(|| CoreError::Launch("no launcher build for this platform".into()))?;
        if artifact.kind == crate::proto::core::v1::LauncherArtifactKind::Installer as i32 {
            return Err(CoreError::Launch(
                "this release ships an installer; run it manually".into(),
            ));
        }

        let staging = update::staging_dir(&target);
        let staged =
            update::download_artifact(&self.transport, &base, artifact, &staging, on_bytes).await?;
        let staged = update::stage_payload(artifact, &staged, &staging)?;
        let handover = update::swap::start_update_swap(&layout, &staged, relaunch_env)?;
        // Если backup «.old» всё же появился (macOS-пакет, запасной путь
        // замены) — помощник ОС уберёт его сразу после выхода старого
        // процесса. На Unix его просто не возникает.
        update::swap::schedule_backup_removal(&layout);
        // Запоминаем хеш релиза, который теперь стоит на диске: повторная
        // публикация той же версии отличится от него и предложит обновление.
        self.write_release_fingerprint(&fingerprint);
        let _ = std::fs::remove_dir_all(&staging);
        Ok(match handover {
            update::swap::UpdateHandover::HelperSpawned => None,
            update::swap::UpdateHandover::Applied { relaunch } => Some(relaunch),
        })
    }

    pub async fn collect_garbage(&self) -> Result<u64, CoreError> {
        let cas_dir = self.cas_dir();
        let install_dir = self.config.load().install_dir.clone();
        offload(move || sync::gc_cas(&cas_dir, &install_dir)).await
    }

    pub async fn verify_installed(&self, profile: &str) -> Result<Vec<String>, CoreError> {
        let profile_dir = self.profile_dir(profile);
        let state_dir = self.state_dir(profile);
        offload(move || Ok(sync::verify_installed(&profile_dir, &state_dir))).await
    }

    /// Живой контроль liveVerify-групп этой сборки. `None` — следить не за чем.
    pub async fn integrity_watch(
        &self,
        profile: &str,
    ) -> Result<Option<crate::sync::IntegrityWatch>, CoreError> {
        let mut manifest = match self.cached_manifest(profile) {
            Some(manifest) => (*manifest).clone(),
            None => (*self.verified_manifest(profile).await?).clone(),
        };
        // Сторож классов вшит в лаунчер и разложен в libraries/laminara/guard/:
        // регистрируем его в полученном манифесте, чтобы живой контроль
        // следил за бинарем как за файлом библиотек (хеш — от вшитых байтов).
        manifest
            .manifest
            .files
            .push(crate::launch::guard::manifest_entry());
        // Вотчер получает тот же выбор опциональных, что и синк: включённый
        // опционал охраняется правилами своей liveVerify-группы, выключенный —
        // не существует для вотчера (его нет на диске).
        let (_, active_files) = crate::features::resolve_active(
            &manifest.manifest.features,
            &self.build_settings(profile).feature_selection,
        );
        crate::sync::IntegrityWatch::start(
            &manifest.manifest,
            &self.profile_dir(profile),
            &active_files,
        )
    }

    pub async fn discard_broken(&self, profile: &str, deep: bool) -> Result<u64, CoreError> {
        let profile_dir = self.profile_dir(profile);
        let state_dir = self.state_dir(profile);
        let cas_dir = self.cas_dir();
        offload(move || {
            let broken = if deep {
                sync::verify_contents(&profile_dir, &state_dir)
            } else {
                sync::verify_installed(&profile_dir, &state_dir)
            };
            sync::discard_installed(&profile_dir, &state_dir, &cas_dir, &broken)
        })
        .await
    }

    pub async fn sync_profile(
        &self,
        profile: &str,
        manifest: &VerifiedManifest,
        cancel: CancellationToken,
        on_progress: impl Fn(SyncProgress) + Send + Sync,
    ) -> Result<SyncOutcome, CoreError> {
        let base = self.pool.current_base_url().ok_or(CoreError::NoEndpoint)?;
        let profile_dir = self.profile_dir(profile);
        let state_dir = self.state_dir(profile);
        let cas_dir = self.cas_dir();
        let parallel = manifest
            .manifest
            .fetch_tuning
            .as_ref()
            .map(|t| t.max_parallel as usize)
            .unwrap_or(0);
        let selection = self.build_settings(profile).feature_selection;
        sync::sync(
            sync::SyncPlan {
                transport: &self.transport,
                base_url: &base,
                profile_dir: &profile_dir,
                state_dir: &state_dir,
                cas_dir: &cas_dir,
                manifest: &manifest.manifest,
                selection: &selection,
                max_parallel: parallel,
                cancel,
            },
            on_progress,
        )
        .await
    }

    pub async fn launch(
        &self,
        profile: &str,
        session: &GameSession,
        authlib_jar: &Path,
        client_version: &str,
    ) -> Result<tokio::process::Child, CoreError> {
        let profile_dir = self.profile_dir(profile);
        let state_dir = profile_dir.join(".laminara");
        if sync::install_unfinished(&state_dir) {
            return Err(CoreError::Launch(
                "установка сборки не завершена; синхронизируйте её перед запуском".into(),
            ));
        }

        let launch_profile =
            LaunchProfile::load(&profile_dir.join(crate::launch::LAUNCH_PROFILE_NAME))?;

        let natives_dir = state_dir.join("natives").join(&launch_profile.platform_key);
        extract_natives(&launch_profile, &profile_dir, &natives_dir)?;

        let base = self.pool.current_base_url().ok_or(CoreError::NoEndpoint)?;
        let prefetch = account::prefetch(&self.transport, &base).await?;
        let yggdrasil_root = format!("{}/yggdrasil/", base.trim_end_matches('/'));

        let java_bin = java_binary(&profile_dir, &launch_profile);
        let game_dir = self.game_dir(profile);
        let jvm = self.effective_jvm(profile);

        let manifest = match self.cached_manifest(profile) {
            Some(manifest) => manifest,
            None => self.verified_manifest(profile).await?,
        };
        let mut extras = crate::features::resolve_extras(
            &manifest.manifest.features,
            &self.build_settings(profile).feature_selection,
        );
        extras.adopt_build(&manifest.manifest);

        let authlib_jar = authlib_from(&profile_dir, authlib_jar)?;

        // Сторож классов: список доверенных файлов — весь манифест
        // (mods/, libraries/, версии — всё, что подписано сервером).
        // Внедрение агента отключается конфигом: guard.agent = false.
        let guard_settings = self.config().guard.clone();
        let guard = if guard_settings.agent {
            let trusted_files: Vec<String> = manifest
                .manifest
                .files
                .iter()
                .map(|f| f.path.clone())
                .collect();
            guard::deploy(&profile_dir, &trusted_files)
        } else {
            None
        };

        let mut command = game_command(&LaunchInputs {
            profile: &launch_profile,
            profile_dir: &profile_dir,
            game_dir: &game_dir,
            java_bin: &java_bin,
            natives_dir: &natives_dir,
            yggdrasil_root: &yggdrasil_root,
            authlib_jar: &authlib_jar,
            guard_agent: guard.as_ref(),
            guard: guard_settings,
            prefetch_b64: &prefetch,
            session,
            jvm_tuning: &jvm,
            extras: &extras,
            client_version,
        })?;

        command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|e| CoreError::Launch(format!("spawn java: {e}")))?;
        // Windows: работа с KILL_ON_JOB_CLOSE убьёт java, когда лаунчер
        // умрёт любым способом. На Unix это делает PDEATHSIG из configure.
        crate::launch::lifecycle::bind_to_launcher(&mut child)
            .map_err(|e| CoreError::Launch(format!("не привязать игру к лаунчеру: {e}")))?;
        Ok(child)
    }

    pub fn game_dir(&self, profile: &str) -> PathBuf {
        self.config
            .load()
            .game_dir
            .clone()
            .unwrap_or_else(|| self.profile_dir(profile))
    }

    pub fn game_console(&self) -> bool {
        self.config.load().game_console
    }

    pub fn set_game_console(&self, enabled: bool) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        next.game_console = enabled;
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }

    pub fn set_endpoints(&self, endpoints: Vec<EndpointConfig>) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        next.endpoints = endpoints;
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }

    pub fn default_memory_mb(&self) -> u32 {
        self.config.load().default_memory_mb
    }

    pub fn install_dir(&self) -> PathBuf {
        self.config.load().install_dir.clone()
    }

    pub fn set_install_dir(&self, path: PathBuf) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        next.install_dir = path;
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }

    pub fn endpoints(&self) -> Vec<EndpointConfig> {
        self.config.load().endpoints.clone()
    }

    pub fn stale_update(&self) -> Option<String> {
        self.config.load().stale_update.clone()
    }

    pub fn remember_stale_update(&self, version: &str) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        next.stale_update = Some(version.to_string());
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }

    pub fn build_settings(&self, profile: &str) -> crate::config::BuildSettings {
        self.config
            .load()
            .build_settings
            .get(profile)
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_build_memory(
        &self,
        profile: &str,
        max_memory_mb: Option<u32>,
    ) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        let entry = next.build_settings.entry(profile.to_string()).or_default();
        entry.max_memory_mb = max_memory_mb.map(|m| m.clamp(512, 65536));
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }

    pub fn set_feature_selection(
        &self,
        profile: &str,
        selection: crate::features::FeatureSelection,
    ) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        let entry = next.build_settings.entry(profile.to_string()).or_default();
        entry.feature_selection = selection;
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }

    fn effective_jvm(&self, profile: &str) -> Vec<String> {
        let config = self.config.load();
        let memory = self
            .build_settings(profile)
            .max_memory_mb
            .unwrap_or(config.default_memory_mb);
        let mut jvm = vec![format!("-Xmx{memory}m")];
        jvm.extend(
            config
                .jvm_tuning
                .iter()
                .filter(|a| !a.starts_with("-Xmx") && !a.starts_with("-Xms"))
                .cloned(),
        );
        jvm
    }

    pub fn save_selection(
        &self,
        account: Option<crate::config::SelectedAccount>,
        profile: Option<String>,
    ) -> Result<(), CoreError> {
        let mut next = ClientConfig::clone(&self.config.load());
        if account.is_some() {
            next.selected_account = account;
        }
        if profile.is_some() {
            next.selected_profile = profile;
        }
        next.save(&self.paths.config_file())?;
        self.config.store(Arc::new(next));
        Ok(())
    }
}

async fn offload<T, F>(work: F) -> Result<T, CoreError>
where
    F: FnOnce() -> Result<T, CoreError> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(e) => Err(CoreError::Io(e.to_string())),
    }
}

pub const AUTHLIB_INJECTOR_NAME: &str = "authlib-injector.jar";

fn authlib_from(profile_dir: &Path, fallback: &Path) -> Result<PathBuf, CoreError> {
    let shipped = profile_dir.join(AUTHLIB_INJECTOR_NAME);
    if shipped.is_file() {
        return Ok(shipped);
    }
    if fallback.is_file() {
        return Ok(fallback.to_path_buf());
    }
    Err(CoreError::Launch(format!(
        "в сборке нет {AUTHLIB_INJECTOR_NAME} — без него игра не сможет войти на сервер; положите его в сборку и опубликуйте её заново"
    )))
}

fn joined_within(root: &Path, relative: &str) -> Option<PathBuf> {
    let mut path = root.to_path_buf();
    for segment in relative.split('/') {
        match segment {
            "" | "." => continue,
            ".." => return None,
            _ if segment.contains('\\') => return None,
            _ => path.push(segment),
        }
    }
    if path == root {
        return None;
    }
    Some(path)
}

fn java_binary(profile_dir: &Path, profile: &LaunchProfile) -> PathBuf {
    if !profile.java_bin.is_empty() {
        if let Some(path) = joined_within(profile_dir, &profile.java_bin) {
            return path;
        }
    }
    let bin = profile_dir
        .join("runtime")
        .join(&profile.platform_key)
        .join("bin");
    if profile.platform_key.starts_with("windows") {
        bin.join("javaw.exe")
    } else {
        bin.join("java")
    }
}

fn same_volume(a: &Path, b: &Path) -> bool {
    let anchor = |path: &Path| {
        let mut current = path.to_path_buf();
        loop {
            if current.exists() {
                return Some(current);
            }
            if !current.pop() {
                return None;
            }
        }
    };
    let (Some(a), Some(b)) = (anchor(a), anchor(b)) else {
        return true;
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(am), Ok(bm)) = (std::fs::metadata(&a), std::fs::metadata(&b)) {
            return am.dev() == bm.dev();
        }
        true
    }
    #[cfg(not(unix))]
    {
        a.components().next() == b.components().next()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::proto::core::v1::FilePolicy;

    fn test_core(tmp: &Path) -> Core {
        let key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        Core::new(
            LaminaraPaths {
                config_dir: tmp.join("config"),
                data_dir: tmp.join("data"),
            },
            ClientConfig {
                schema_version: 1,
                endpoints: Vec::new(),
                server_public_key_hex: hex::encode(key.verifying_key().as_bytes()),
                trusted_public_keys_hex: Vec::new(),
                hwid_salt_hex: String::new(),
                install_dir: tmp.join("install"),
                game_dir: None,
                selected_account: None,
                saved_accounts: Vec::new(),
                selected_profile: None,
                jvm_tuning: Vec::new(),
                default_memory_mb: 4096,
                build_settings: std::collections::HashMap::new(),
                stale_update: None,
                game_console: false,
                guard: crate::config::GuardSettings::default(),
            },
        )
        .unwrap()
    }

    fn ledger_entry(hash: &str) -> sync::OwnedEntry {
        sync::OwnedEntry {
            object_hash: hash.to_string(),
            class: FilePolicy::Unspecified as i32,
            placement: sync::Placement::Hardlink,
            released: false,
            size: 0,
            algo: 0,
        }
    }

    #[tokio::test]
    async fn unfinished_install_blocks_launch_before_loading_the_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());
        let state_dir = core.state_dir("test");
        std::fs::create_dir_all(&state_dir).unwrap();
        let marker = state_dir.join(sync::UNFINISHED_FILE);
        let session = GameSession {
            uuid: "00000000000000000000000000000001".into(),
            name: "Player".into(),
            access_token: "access".into(),
            client_token: "client".into(),
        };
        let authlib = tmp.path().join("authlib.jar");

        let error = core
            .launch("test", &session, &authlib, "test")
            .await
            .unwrap_err();
        assert!(
            matches!(error, CoreError::Launch(message) if message.starts_with("read profile:"))
        );

        for directory in [false, true] {
            if directory {
                std::fs::create_dir(&marker).unwrap();
            } else {
                std::fs::write(&marker, b"").unwrap();
            }
            let error = core
                .launch("test", &session, &authlib, "test")
                .await
                .unwrap_err();
            assert!(
                matches!(error, CoreError::Launch(message) if message.contains("установка сборки не завершена"))
            );
            assert!(marker.exists());
            assert!(!state_dir.join("natives").exists());
            if directory {
                std::fs::remove_dir(&marker).unwrap();
            } else {
                std::fs::remove_file(&marker).unwrap();
            }
        }

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(state_dir.join("missing"), &marker).unwrap();
            let error = core
                .launch("test", &session, &authlib, "test")
                .await
                .unwrap_err();
            assert!(
                matches!(error, CoreError::Launch(message) if message.contains("установка сборки не завершена"))
            );
            assert!(std::fs::symlink_metadata(&marker).unwrap().is_symlink());
            assert!(!state_dir.join("natives").exists());
            std::fs::remove_file(&marker).unwrap();
        }

        let error = core
            .launch("test", &session, &authlib, "test")
            .await
            .unwrap_err();
        assert!(
            matches!(error, CoreError::Launch(message) if message.starts_with("read profile:"))
        );

        std::fs::remove_dir(&state_dir).unwrap();
        assert!(!sync::install_unfinished(&state_dir));

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.path(), &state_dir).unwrap();
            assert!(sync::install_unfinished(&state_dir));
            std::fs::remove_file(&state_dir).unwrap();
        }

        std::fs::write(&state_dir, b"not a directory").unwrap();
        let error = core
            .launch("test", &session, &authlib, "test")
            .await
            .unwrap_err();
        assert!(
            matches!(error, CoreError::Launch(message) if message.contains("установка сборки не завершена"))
        );
    }

    #[test]
    fn saved_accounts_survive_restart_and_forgetting_preserves_other_accounts() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());
        core.set_endpoints(vec![EndpointConfig {
            id: "main".into(),
            base_url: "http://127.0.0.1:8099".into(),
        }])
        .unwrap();
        let account = |uuid: &str| crate::config::SelectedAccount {
            endpoint_id: "main".into(),
            uuid: uuid.into(),
            name: uuid.into(),
        };
        core.remember_account(account("alice")).unwrap();
        core.remember_account(account("bob")).unwrap();
        core.remember_account(account("alice")).unwrap();
        let saved = ClientConfig::load(&core.paths.config_file()).unwrap();
        assert_eq!(saved.accounts().len(), 2);
        assert_eq!(saved.selected_account.unwrap().uuid, "alice");
        core.forget_account("bob").unwrap();
        assert_eq!(
            core.config().selected_account.as_ref().unwrap().uuid,
            "alice"
        );
        core.remember_account(account("bob")).unwrap();
        core.forget_account("bob").unwrap();
        let saved = ClientConfig::load(&core.paths.config_file()).unwrap();
        assert!(saved.selected_account.is_none());
        assert_eq!(saved.accounts(), vec![account("alice")]);
    }

    #[test]
    fn failed_account_save_does_not_replace_active_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());
        std::fs::create_dir_all(core.paths.config_file()).unwrap();
        let result = core.remember_account(crate::config::SelectedAccount {
            endpoint_id: "main".into(),
            uuid: "alice".into(),
            name: "Alice".into(),
        });
        assert!(result.is_err());
        assert!(core.config().selected_account.is_none());
        assert!(core.saved_accounts().is_empty());
    }

    #[test]
    fn credential_changes_can_restore_previous_transport_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());
        let previous = (Some("alice-access".into()), Some("alice-machine".into()));
        core.restore_credentials(previous.clone());
        let snapshot = core.credentials();
        core.restore_credentials((Some("bob-access".into()), Some("bob-machine".into())));
        core.restore_credentials(snapshot);
        assert_eq!(core.credentials(), previous);
        core.sign_out();
        assert_eq!(core.credentials(), (None, None));
    }

    fn write_ledger(profile: &Path, hashes: &[&str]) {
        let mut ledger: sync::Ledger = BTreeMap::new();
        for (index, hash) in hashes.iter().enumerate() {
            ledger.insert(format!("mods/file{index}.bin"), ledger_entry(hash));
        }
        sync::save_ledger(&profile.join(".laminara").join(sync::LEDGER_FILE), &ledger).unwrap();
    }

    #[test]
    fn java_path_stays_inside_the_profile() {
        let root = Path::new("/games/Adventure");
        assert_eq!(
            joined_within(root, "runtime/windows-x64/bin/javaw.exe"),
            Some(root.join("runtime/windows-x64/bin/javaw.exe"))
        );
        assert_eq!(joined_within(root, "../../../../usr/bin/java"), None);
        assert_eq!(joined_within(root, "runtime/../../evil/java"), None);
        assert_eq!(joined_within(root, r"..\windows\system32\java"), None);
        assert_eq!(joined_within(root, ""), None);
    }

    #[test]
    fn the_injector_that_came_with_the_build_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let fallback = tmp.path().join(AUTHLIB_INJECTOR_NAME);
        std::fs::write(&fallback, b"local").unwrap();

        assert_eq!(authlib_from(&profile, &fallback).unwrap(), fallback);

        let shipped = profile.join(AUTHLIB_INJECTOR_NAME);
        std::fs::write(&shipped, b"signed").unwrap();
        assert_eq!(authlib_from(&profile, &fallback).unwrap(), shipped);

        std::fs::remove_file(&shipped).unwrap();
        std::fs::remove_file(&fallback).unwrap();
        assert!(authlib_from(&profile, &fallback).is_err());
    }

    #[tokio::test]
    async fn offload_returns_the_worker_result() {
        let value = offload(|| Ok::<u8, CoreError>(7)).await;
        assert!(matches!(value, Ok(7)));
    }

    #[tokio::test]
    async fn offload_survives_a_panicking_worker() {
        let value: Result<u8, CoreError> = offload(|| panic!("worker failed")).await;
        assert!(matches!(value, Err(CoreError::Io(_))));
    }

    #[tokio::test]
    async fn verify_installed_accepts_read_only_and_reports_broken_immutables() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());
        let profile = core.profile_dir("Adventure");
        std::fs::create_dir_all(profile.join(".laminara")).unwrap();
        write_ledger(&profile, &["intact", "tampered", "missing"]);

        for (name, contents) in [
            ("file0.bin", &b"intact"[..]),
            ("file1.bin", &b"tampered"[..]),
        ] {
            let path = profile.join("mods").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
        }
        sync::set_mode(&profile.join("mods/file0.bin"), 0o444);

        let mut broken = core.verify_installed("Adventure").await.unwrap();
        broken.sort();
        assert_eq!(
            broken,
            vec!["mods/file1.bin".to_string(), "mods/file2.bin".to_string(),]
        );
    }

    #[tokio::test]
    async fn collect_garbage_keeps_objects_named_by_a_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(tmp.path());

        let profile = core.profile_dir("Adventure");
        std::fs::create_dir_all(profile.join(".laminara")).unwrap();
        write_ledger(&profile, &["kept"]);

        let objects = tmp.path().join("data/objects/blake3/ab/cd");
        std::fs::create_dir_all(&objects).unwrap();
        std::fs::write(objects.join("kept"), b"kept").unwrap();
        std::fs::write(objects.join("dropped"), b"dropped").unwrap();

        let removed = core.collect_garbage().await.unwrap();

        assert_eq!(removed, 1);
        assert!(objects.join("kept").exists());
        assert!(!objects.join("dropped").exists());
    }
}
