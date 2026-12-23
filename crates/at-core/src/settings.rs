use std::path::{Path, PathBuf};

use crate::config::{Config, ConfigError};

/// Distinguishes stored-state failures from a rejected edit or failed persistence.
#[derive(Debug, thiserror::Error)]
pub enum SettingsUpdateError {
    #[error("cannot load settings for update: {0}")]
    Load(ConfigError),
    #[error("invalid settings update: {0}")]
    Edit(ConfigError),
    #[error("cannot persist settings update: {0}")]
    Save(ConfigError),
    #[error("settings are busy; retry the update")]
    Busy,
}

impl SettingsUpdateError {
    fn into_config_error(self) -> ConfigError {
        match self {
            Self::Load(error) | Self::Edit(error) | Self::Save(error) => error,
            Self::Busy => ConfigError::Io("settings are busy; retry the update".into()),
        }
    }
}

/// Manages loading and saving settings to a TOML file on disk.
pub struct SettingsManager {
    path: PathBuf,
}

impl SettingsManager {
    /// Create a new `SettingsManager` that reads/writes the given file path.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Create a `SettingsManager` using the canonical config location
    /// ([`Config::default_path`], `~/.auto-tundra/config.toml`), the same
    /// file the daemon reads at startup.
    ///
    /// If that file does not exist yet but the legacy settings file
    /// (`~/.config/auto-tundra/settings.toml`) does, the legacy file is
    /// copied over once so settings saved by older builds are not lost.
    pub fn default_path() -> Self {
        let path = Self::canonical_path();
        if let Some(legacy) = Self::legacy_path() {
            Self::migrate_legacy(&legacy, &path);
        }
        Self { path }
    }

    /// The file [`default_path`](Self::default_path) manages, without the
    /// legacy-migration side effect.
    fn canonical_path() -> PathBuf {
        Config::default_path()
    }

    /// Location used by older builds for settings saved through the API.
    fn legacy_path() -> Option<PathBuf> {
        crate::paths::home_dir()
            .map(|h| h.join(".config").join("auto-tundra").join("settings.toml"))
    }

    /// Copy `legacy` to `target` when `target` is missing and `legacy`
    /// exists. Returns `true` if a migration happened. Failures are logged
    /// and never fatal: the caller then simply sees no file at `target`.
    fn migrate_legacy(legacy: &Path, target: &Path) -> bool {
        if target.exists() || !legacy.is_file() {
            return false;
        }
        let target = Self::new(target).write_target();
        let _lock = match Self::lock_target(&target) {
            Ok(lock) => lock,
            Err(error) => {
                tracing::warn!(%error, "cannot lock settings migration");
                return false;
            }
        };
        if target.exists() {
            return false;
        }
        let target = target.as_path();
        let result = target
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::copy(legacy, target).map(|_| ()));
        match result {
            Ok(()) => {
                tracing::warn!(
                    from = %legacy.display(),
                    to = %target.display(),
                    "migrated legacy settings file to canonical config path; \
                     the legacy file is no longer read"
                );
                true
            }
            Err(e) => {
                tracing::warn!(
                    from = %legacy.display(),
                    to = %target.display(),
                    error = %e,
                    "failed to migrate legacy settings file"
                );
                false
            }
        }
    }

    /// Load config from the TOML file on disk.
    ///
    /// Errors if the file is missing, unreadable, unparseable or invalid.
    pub fn load(&self) -> Result<Config, ConfigError> {
        let text =
            std::fs::read_to_string(&self.path).map_err(|e| ConfigError::Io(e.to_string()))?;
        Self::parse(&text)
    }

    /// Load config for a read-modify-write update.
    ///
    /// Returns `Config::default()` **only** when the file does not exist.
    /// An unreadable, unparseable or semantically invalid file is an error:
    /// callers must not merge into defaults and save, because that would
    /// overwrite the user's settings with defaults.
    pub fn load_for_update(&self) -> Result<Config, ConfigError> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(ConfigError::Io(format!("{}: {e}", self.path.display()))),
        }
    }

    fn parse(text: &str) -> Result<Config, ConfigError> {
        let cfg: Config = toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Read settings for interactive GET/PATCH. Only a genuinely absent file
    /// starts with defaults; corrupt, invalid or unreadable state is an error.
    pub fn load_for_edit(&self) -> Result<Config, ConfigError> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Config::default())
            }
            Err(error) => return Err(ConfigError::Io(error.to_string())),
        };
        let config: Config =
            toml::from_str(&text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// Save config to the TOML file on disk, creating parent directories if
    /// they don't exist.
    ///
    /// The write is atomic: the TOML is written to a temporary file in the
    /// same directory, fsynced, then renamed over the target, so a crash or
    /// full disk never leaves a truncated settings file. If the settings path
    /// is a symlink, the link's target is replaced and the link is kept.
    pub fn save(&self, config: &Config) -> Result<(), ConfigError> {
        self.replace(config)
            .map_err(SettingsUpdateError::into_config_error)
    }

    /// Replace the configuration while coordinating with transactional editors.
    pub fn replace(&self, config: &Config) -> Result<(), SettingsUpdateError> {
        config.validate().map_err(SettingsUpdateError::Edit)?;
        let target = self.write_target();
        let _lock = Self::lock_target(&target)?;
        Self::save_unlocked(&target, config).map_err(SettingsUpdateError::Save)
    }

    /// Read, edit, validate and persist settings under one cross-process lock.
    /// The edit must only transform the config; it must not call this manager.
    pub fn update<F>(&self, edit: F) -> Result<Config, SettingsUpdateError>
    where
        F: FnOnce(Config) -> Result<Config, ConfigError>,
    {
        let target = self.write_target();
        let _lock = Self::lock_target(&target)?;
        let current = Self::new(&target)
            .load_for_edit()
            .map_err(SettingsUpdateError::Load)?;
        let updated = edit(current).map_err(SettingsUpdateError::Edit)?;
        updated.validate().map_err(SettingsUpdateError::Edit)?;
        Self::save_unlocked(&target, &updated).map_err(SettingsUpdateError::Save)?;
        Ok(updated)
    }

    fn write_target(&self) -> PathBuf {
        match std::fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone())
            }
            _ => self.path.clone(),
        }
    }

    // This sidecar is persistent: deleting it could split waiting writers
    // between different inodes while another process still holds the old lock.
    fn lock_target(target: &Path) -> Result<std::fs::File, SettingsUpdateError> {
        use std::time::{Duration, Instant};
        let io_error = |error: std::io::Error| {
            SettingsUpdateError::Save(ConfigError::Io(format!("settings lock: {error}")))
        };
        let directory = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(directory).map_err(io_error)?;
        let name = target.file_name().ok_or_else(|| {
            SettingsUpdateError::Save(ConfigError::Io("invalid settings path".into()))
        })?;
        let mut lock_name = std::ffi::OsString::from(".");
        lock_name.push(name);
        lock_name.push(".lock");
        let path = directory.join(lock_name);
        let file = match Self::create_temp_file(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata = std::fs::symlink_metadata(&path).map_err(io_error)?;
                if !metadata.file_type().is_file() {
                    return Err(SettingsUpdateError::Save(ConfigError::Io(
                        "settings lock is not a regular file".into(),
                    )));
                }
                let mut options = std::fs::OpenOptions::new();
                options.read(true).write(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
                }
                options.open(&path).map_err(io_error)?
            }
            Err(error) => return Err(io_error(error)),
        };
        let validate_identity = || -> Result<(), SettingsUpdateError> {
            let actual = file.metadata().map_err(io_error)?;
            let named = std::fs::symlink_metadata(&path).map_err(io_error)?;
            if !actual.is_file() || !named.file_type().is_file() {
                return Err(SettingsUpdateError::Save(ConfigError::Io(
                    "settings lock changed type".into(),
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                // SAFETY: getuid has no preconditions or pointers.
                let uid = unsafe { libc::getuid() };
                if actual.dev() != named.dev()
                    || actual.ino() != named.ino()
                    || actual.nlink() != 1
                    || actual.uid() != uid
                    || actual.permissions().mode() & 0o077 != 0
                {
                    return Err(SettingsUpdateError::Save(ConfigError::Io(
                        "settings lock custody differs".into(),
                    )));
                }
            }
            Ok(())
        };
        validate_identity()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(std::fs::TryLockError::WouldBlock) => return Err(SettingsUpdateError::Busy),
                Err(std::fs::TryLockError::Error(error)) => return Err(io_error(error)),
            }
        }
        validate_identity()?;
        Ok(file)
    }

    fn save_unlocked(target: &Path, config: &Config) -> Result<(), ConfigError> {
        use std::io::Write as _;

        config.validate()?;
        let text = config.to_toml()?;
        let io_err = |what: &str, e: std::io::Error| ConfigError::Io(format!("{what}: {e}"));

        let dir = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&dir).map_err(|e| io_err("create settings dir", e))?;

        let file_name = target
            .file_name()
            .ok_or_else(|| ConfigError::Io(format!("invalid settings path: {}", target.display())))?
            .to_string_lossy()
            .into_owned();
        let tmp = dir.join(format!(
            ".{file_name}.tmp-{}",
            uuid::Uuid::new_v4().simple()
        ));

        let write_tmp = || -> std::io::Result<()> {
            let mut f = Self::create_temp_file(&tmp)?;
            f.write_all(text.as_bytes())?;
            // Keep the existing file's permissions (e.g. 0600).
            if let Ok(meta) = std::fs::metadata(&target) {
                f.set_permissions(meta.permissions())?;
            }
            // Persist both contents and the final permissions before publishing.
            f.sync_all()?;
            Ok(())
        };
        if let Err(e) = write_tmp() {
            let _ = std::fs::remove_file(&tmp);
            return Err(io_err("write temp settings file", e));
        }
        if let Err(e) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(io_err("replace settings file", e));
        }
        // Persist the rename itself (best effort).
        #[cfg(unix)]
        if let Ok(d) = std::fs::File::open(&dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }

    /// Keep settings private from the moment the staging file exists. Applying
    /// permissions only after writing exposes its contents under a permissive
    /// umask, even when the destination was already owner-only.
    fn create_temp_file(path: &Path) -> std::io::Result<std::fs::File> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    }

    /// Load config from disk, falling back to `Config::default()` when the
    /// file is missing, unreadable or invalid.
    ///
    /// For **read-only** callers only: never merge into and `save()` the
    /// result (use [`update`](Self::update) for edits), or an invalid
    /// file would be replaced with defaults. A present-but-invalid file is
    /// logged as a warning.
    pub fn load_or_default(&self) -> Config {
        match self.load_for_update() {
            Ok(cfg) => cfg,
            Err(e) => {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %e,
                    "settings file is invalid; using defaults for this read"
                );
                Config::default()
            }
        }
    }

    /// Return the file path this manager reads/writes.
    pub fn path(&self) -> &PathBuf {
        &self.path
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn default_path_is_the_canonical_config_toml() {
        // `default_path()` now resolves to the canonical, shared location
        // (migrating the legacy file into it once if needed), not the old
        // `~/.config/auto-tundra/settings.toml` location directly.
        let mgr = SettingsManager::default_path();
        assert_eq!(mgr.path(), &Config::default_path());
    }

    #[test]
    fn legacy_path_is_home_dot_config_settings_toml() {
        let home = crate::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        assert_eq!(
            SettingsManager::legacy_path(),
            Some(
                home.join(".config")
                    .join("auto-tundra")
                    .join("settings.toml")
            )
        );
    }

    fn tmp_settings_path() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("at-settings-test-{}", uuid::Uuid::new_v4()));
        dir.join("settings.toml")
    }

    #[test]
    fn default_path_is_the_daemon_config_file() {
        // The settings API and the daemon must share one file.
        // (`canonical_path` avoids touching the real home directory in tests.)
        assert_eq!(SettingsManager::canonical_path(), Config::default_path());
        assert!(Config::default_path().ends_with(".auto-tundra/config.toml"));
    }

    #[test]
    fn legacy_settings_are_migrated_once() {
        let legacy = tmp_settings_path();
        let target = tmp_settings_path().with_file_name("config.toml");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "[general]\nproject_name = \"legacy\"\n").unwrap();

        assert!(SettingsManager::migrate_legacy(&legacy, &target));
        let cfg = SettingsManager::new(&target).load().unwrap();
        assert_eq!(cfg.general.project_name, "legacy");

        // An existing canonical file is never overwritten.
        fs::write(&legacy, "[general]\nproject_name = \"newer-legacy\"\n").unwrap();
        assert!(!SettingsManager::migrate_legacy(&legacy, &target));
        let cfg = SettingsManager::new(&target).load().unwrap();
        assert_eq!(cfg.general.project_name, "legacy");

        let _ = fs::remove_dir_all(legacy.parent().unwrap());
        let _ = fs::remove_dir_all(target.parent().unwrap());
    }

    #[test]
    fn migrate_legacy_is_noop_without_legacy_file() {
        let legacy = tmp_settings_path();
        let target = tmp_settings_path();
        assert!(!SettingsManager::migrate_legacy(&legacy, &target));
        assert!(!target.exists());
    }

    #[test]
    fn save_and_load_roundtrip() {
        let path = tmp_settings_path();
        let mgr = SettingsManager::new(&path);

        let mut cfg = Config::default();
        cfg.general.project_name = "roundtrip-test".into();
        cfg.display.theme = "light".into();
        cfg.terminal.font_size = 18;
        cfg.integrations.github_token_env = "MY_GH_TOKEN".into();
        cfg.integrations.github_owner = Some("my-org".into());
        cfg.integrations.github_repo = Some("my-repo".into());

        mgr.save(&cfg).unwrap();
        let loaded = mgr.load().unwrap();

        assert_eq!(loaded.general.project_name, "roundtrip-test");
        assert_eq!(loaded.display.theme, "light");
        assert_eq!(loaded.terminal.font_size, 18);
        assert_eq!(loaded.integrations.github_token_env, "MY_GH_TOKEN");
        assert_eq!(loaded.integrations.github_owner, Some("my-org".into()));
        assert_eq!(loaded.integrations.github_repo, Some("my-repo".into()));

        // cleanup
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn load_or_default_returns_default_on_missing_file() {
        let path = tmp_settings_path();
        let mgr = SettingsManager::new(&path);

        let cfg = mgr.load_or_default();
        assert_eq!(cfg.general.project_name, "auto-tundra");
        assert_eq!(cfg.display.font_size, 14);
    }

    #[test]
    fn load_missing_file_returns_error() {
        let path = tmp_settings_path();
        let mgr = SettingsManager::new(&path);

        let result = mgr.load();
        assert!(result.is_err());
    }

    #[test]
    fn partial_config_fills_defaults() {
        let path = tmp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"
[general]
project_name = "partial"
"#,
        )
        .unwrap();

        let mgr = SettingsManager::new(&path);
        let cfg = mgr.load().unwrap();

        assert_eq!(cfg.general.project_name, "partial");
        // All other fields should be defaults
        assert_eq!(cfg.display.theme, "dark");
        assert_eq!(
            cfg.terminal.font_family,
            "ui-monospace,\"SF Mono\",\"Menlo\",\"Consolas\",monospace"
        );
        assert_eq!(cfg.integrations.github_token_env, "GITHUB_TOKEN");

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn malformed_settings_return_a_parse_error() {
        let path = tmp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "[general\nproject_name = \"invalid\"\n").unwrap();

        let err = SettingsManager::new(&path).load().unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn save_creates_parent_directories() {
        let path = tmp_settings_path();
        assert!(!path.parent().unwrap().exists());

        let mgr = SettingsManager::new(&path);
        mgr.save(&Config::default()).unwrap();

        assert!(path.exists());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn defaults_are_correct() {
        let cfg = Config::default();
        assert_eq!(cfg.display.theme, "dark");
        assert_eq!(cfg.display.font_size, 14);
        assert!(!cfg.display.compact_mode);
        assert_eq!(
            cfg.terminal.font_family,
            "ui-monospace,\"SF Mono\",\"Menlo\",\"Consolas\",monospace"
        );
        assert_eq!(cfg.terminal.font_size, 14);
        assert_eq!(cfg.terminal.cursor_style, "block");
        assert_eq!(cfg.security.auto_lock_timeout_mins, 15);
        assert!(cfg.security.sandbox_mode);
        assert_eq!(cfg.security.active_execution_profile, "balanced");
        assert!(!cfg.security.execution_profiles.is_empty());
        assert_eq!(cfg.kanban.column_mode, "classic_8");
        assert_eq!(cfg.kanban.planning_poker.default_deck, "fibonacci");
        assert_eq!(cfg.integrations.github_token_env, "GITHUB_TOKEN");
        assert_eq!(cfg.integrations.gitlab_token_env, "GITLAB_TOKEN");
        assert_eq!(cfg.integrations.linear_api_key_env, "LINEAR_API_KEY");
        assert!(cfg.integrations.github_owner.is_none());
        assert!(cfg.integrations.github_repo.is_none());
    }

    #[test]
    fn overwrite_existing_settings() {
        let path = tmp_settings_path();
        let mgr = SettingsManager::new(&path);

        let cfg1 = Config::default();
        mgr.save(&cfg1).unwrap();

        let mut cfg2 = Config::default();
        cfg2.display.theme = "light".into();
        mgr.save(&cfg2).unwrap();

        let loaded = mgr.load().unwrap();
        assert_eq!(loaded.display.theme, "light");

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn editable_load_defaults_only_when_file_is_absent() {
        let path = tmp_settings_path();
        let manager = SettingsManager::new(&path);
        assert_eq!(
            manager.load_for_edit().unwrap().general.project_name,
            "auto-tundra"
        );
        assert!(!path.exists(), "GET must not initialize a settings file");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for text in ["not valid = [", "[kanban]\ncolumn_mode = \"\"\n"] {
            fs::write(&path, text).unwrap();
            assert!(manager.load_for_edit().is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap(); // deterministic read error, including privileged test users
        assert!(matches!(manager.load_for_edit(), Err(ConfigError::Io(_))));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn load_for_update_defaults_only_when_missing() {
        let path = tmp_settings_path();
        let mgr = SettingsManager::new(&path);
        let cfg = mgr.load_for_update().unwrap();
        assert_eq!(cfg.general.project_name, "auto-tundra");
    }

    #[test]
    fn invalid_file_is_an_error_and_is_never_overwritten_with_defaults() {
        let path = tmp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Type error: font_size must be an integer.
        let original = "[general]\nproject_name = \"mine\"\n\n[display]\nfont_size = \"14\"\n";
        fs::write(&path, original).unwrap();
        let mgr = SettingsManager::new(&path);

        assert!(matches!(mgr.load_for_update(), Err(ConfigError::Parse(_))));

        // Semantic error: unsupported deck.
        let invalid_deck = "[general]\nproject_name = \"mine\"\n\n[kanban.planning_poker]\ndefault_deck = \"fib\"\n";
        fs::write(&path, invalid_deck).unwrap();
        assert!(matches!(
            mgr.load_for_update(),
            Err(ConfigError::Validation(_))
        ));

        // The file on disk is untouched by the failed loads.
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid_deck);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn save_is_atomic_and_leaves_no_temp_files() {
        let path = tmp_settings_path();
        let mgr = SettingsManager::new(&path);
        let mut cfg = Config::default();
        cfg.general.project_name = "atomic".into();
        mgr.save(&cfg).unwrap();
        cfg.general.project_name = "atomic-2".into();
        mgr.save(&cfg).unwrap();

        assert_eq!(mgr.load().unwrap().general.project_name, "atomic-2");
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let mut names = names;
        names.sort();
        assert_eq!(
            names,
            vec![
                ".settings.toml.lock".to_string(),
                "settings.toml".to_string()
            ]
        );
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn staging_file_is_private_before_any_settings_are_written() {
        use std::os::unix::fs::PermissionsExt;
        let path = tmp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = SettingsManager::create_temp_file(&path).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0);
        assert_eq!(file.metadata().unwrap().len(), 0);
        // Creation is exclusive and cannot follow a preexisting staging name.
        assert!(SettingsManager::create_temp_file(&path).is_err());
        drop(file);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn new_settings_are_private_and_existing_permissions_are_preserved() {
        use std::os::unix::fs::PermissionsExt;
        let path = tmp_settings_path();
        let manager = SettingsManager::new(&path);
        manager.save(&Config::default()).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        manager.save(&Config::default()).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn save_writes_through_symlink_and_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let path = tmp_settings_path();
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir).unwrap();
        let real = dir.join("real.toml");
        let mgr_real = SettingsManager::new(&real);
        mgr_real.save(&Config::default()).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();

        let mgr = SettingsManager::new(&path);
        let mut cfg = Config::default();
        cfg.general.project_name = "via-link".into();
        mgr.save(&cfg).unwrap();

        assert!(fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(mgr_real.load().unwrap().general.project_name, "via-link");
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = fs::remove_dir_all(dir);
    }
    #[test]
    fn transactional_updates_from_independent_managers_preserve_fields() {
        use std::sync::{Arc, Barrier};
        let path = tmp_settings_path();
        SettingsManager::new(&path)
            .save(&Config::default())
            .unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|side| {
                let path = path.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let manager = SettingsManager::new(path);
                    barrier.wait();
                    for step in 0..16 {
                        manager
                            .update(|mut config| {
                                if side == 0 {
                                    config.general.project_name = format!("left-{step}");
                                } else {
                                    config.display.theme = format!("right-{step}");
                                }
                                std::thread::sleep(std::time::Duration::from_millis(1));
                                Ok(config)
                            })
                            .unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let reopened = SettingsManager::new(&path).load().unwrap();
        assert_eq!(reopened.general.project_name, "left-15");
        assert_eq!(reopened.display.theme, "right-15");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn transactional_updates_from_independent_processes_preserve_all_increments() {
        const CHILD_PATH: &str = "AT_SETTINGS_PROCESS_TEST_PATH";
        if let Some(path) = std::env::var_os(CHILD_PATH) {
            let manager = SettingsManager::new(PathBuf::from(path));
            for _ in 0..16 {
                manager
                    .update(|mut config| {
                        let value = config
                            .general
                            .project_name
                            .parse::<usize>()
                            .map_err(|error| ConfigError::Parse(error.to_string()))?;
                        config.general.project_name = (value + 1).to_string();
                        Ok(config)
                    })
                    .unwrap();
            }
            return;
        }
        let path = tmp_settings_path();
        let mut config = Config::default();
        config.general.project_name = "0".into();
        SettingsManager::new(&path).save(&config).unwrap();
        let binary = std::env::current_exe().unwrap();
        let mut children = Vec::new();
        for _ in 0..2 {
            children.push(std::process::Command::new(&binary)
                .args(["--exact", "settings::tests::transactional_updates_from_independent_processes_preserve_all_increments", "--nocapture"])
                .env(CHILD_PATH, &path)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn().unwrap());
        }
        let outputs: Vec<_> = children
            .into_iter()
            .map(|child| child.wait_with_output())
            .collect();
        for output in outputs {
            let output = output.unwrap();
            assert!(
                output.status.success(),
                "child failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let reopened = SettingsManager::new(&path).load().unwrap();
        assert_eq!(reopened.general.project_name, "32");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn transactional_update_errors_preserve_the_stored_bytes() {
        let path = tmp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let invalid = "[general\nnot toml";
        fs::write(&path, invalid).unwrap();
        let manager = SettingsManager::new(&path);
        assert!(matches!(
            manager.update(Ok),
            Err(SettingsUpdateError::Load(_))
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
        manager.save(&Config::default()).unwrap();
        let before = fs::read(&path).unwrap();
        assert!(matches!(
            manager.update(|mut config| {
                config.kanban.planning_poker.default_deck = "fib".into();
                Ok(config)
            }),
            Err(SettingsUpdateError::Edit(ConfigError::Validation(_)))
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(matches!(
            manager.update(|_| Err(ConfigError::Parse("rejected edit".into()))),
            Err(SettingsUpdateError::Edit(ConfigError::Parse(_)))
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn transactional_update_reports_busy_without_writing_and_recovers() {
        let path = tmp_settings_path();
        let manager = SettingsManager::new(&path);
        manager.save(&Config::default()).unwrap();
        let before = fs::read(&path).unwrap();
        let held = SettingsManager::lock_target(&manager.write_target()).unwrap();
        assert!(matches!(manager.update(Ok), Err(SettingsUpdateError::Busy)));
        assert_eq!(fs::read(&path).unwrap(), before);
        drop(held);
        manager
            .update(|mut config| {
                config.general.project_name = "after-busy".into();
                Ok(config)
            })
            .unwrap();
        assert_eq!(manager.load().unwrap().general.project_name, "after-busy");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn transactional_lock_is_private_and_rejects_symlink_and_hardlink_aliases() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let path = tmp_settings_path();
        let manager = SettingsManager::new(&path);
        manager.save(&Config::default()).unwrap();
        let lock = path.parent().unwrap().join(".settings.toml.lock");
        let metadata = fs::symlink_metadata(&lock).unwrap();
        assert!(metadata.file_type().is_file());
        assert_eq!(metadata.permissions().mode() & 0o077, 0);
        assert_eq!(metadata.nlink(), 1);
        let stored = fs::read(&path).unwrap();
        let other = path.parent().unwrap().join("unrelated");
        fs::write(&other, b"unchanged").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(&other, &lock).unwrap();
        assert!(matches!(
            manager.update(Ok),
            Err(SettingsUpdateError::Save(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), stored);
        assert_eq!(fs::read(&other).unwrap(), b"unchanged");
        fs::remove_file(&lock).unwrap();
        fs::hard_link(&other, &lock).unwrap();
        assert!(matches!(
            manager.update(Ok),
            Err(SettingsUpdateError::Save(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), stored);
        assert_eq!(fs::read(&other).unwrap(), b"unchanged");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
