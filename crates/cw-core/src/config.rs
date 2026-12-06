use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Returns the ChronoWeave local data directory.
///
/// Precedence: `CW_DATA_DIR` environment variable -> `%LOCALAPPDATA%\ChronoWeave`
/// (or platform equivalent via `dirs::data_local_dir()`). Fails loudly if neither resolves.
pub fn data_dir() -> io::Result<PathBuf> {
    if let Ok(custom) = std::env::var("CW_DATA_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }

    dirs::data_local_dir()
        .map(|base| base.join("ChronoWeave"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "could not resolve local data directory; set CW_DATA_DIR",
            )
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CwConfig {
    pub max_file_bytes: usize,
    pub cas_workspace_quota_mb: u64,
    pub cas_global_quota_mb: u64,
    pub busy_timeout_ms: u64,
    pub default_capsule_tokens: usize,
    pub retention_days: u32,
}

impl Default for CwConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: 2 * 1024 * 1024,
            cas_workspace_quota_mb: 500,
            cas_global_quota_mb: 2048,
            busy_timeout_ms: 5000,
            default_capsule_tokens: 1200,
            retention_days: 30,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliOverrides {
    pub max_file_bytes: Option<usize>,
    pub cas_workspace_quota_mb: Option<u64>,
    pub cas_global_quota_mb: Option<u64>,
    pub busy_timeout_ms: Option<u64>,
    pub default_capsule_tokens: Option<usize>,
    pub retention_days: Option<u32>,
}

impl CwConfig {
    /// Loads configuration with precedence:
    /// defaults < `config.toml` < `CW_*` env vars < `cli_overrides`.
    pub fn load_with_overrides(
        config_path: Option<&Path>,
        cli_overrides: &CliOverrides,
    ) -> io::Result<Self> {
        let mut cfg = Self::default();

        if let Some(path) = config_path {
            if path.exists() {
                let raw = fs::read_to_string(path)?;
                cfg = toml::from_str(&raw).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid config {}: {e}", path.display()),
                    )
                })?;
            }
        }

        cfg.apply_env_overrides()?;
        cfg.apply_cli_overrides(cli_overrides);
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads configuration with precedence: defaults < `config.toml` < `CW_*` env vars.
    pub fn load_from(config_path: Option<&Path>) -> io::Result<Self> {
        Self::load_with_overrides(config_path, &CliOverrides::default())
    }

    /// Loads from `%LOCALAPPDATA%\ChronoWeave\config.toml`.
    pub fn load_default(cli_overrides: &CliOverrides) -> io::Result<Self> {
        let path = data_dir()?.join("config.toml");
        Self::load_with_overrides(Some(&path), cli_overrides)
    }

    fn apply_env_overrides(&mut self) -> io::Result<()> {
        if let Some(v) = parse_env_strict::<usize>("CW_MAX_FILE_BYTES")? {
            self.max_file_bytes = v;
        }
        if let Some(v) = parse_env_strict::<u64>("CW_CAS_WORKSPACE_QUOTA_MB")? {
            self.cas_workspace_quota_mb = v;
        }
        if let Some(v) = parse_env_strict::<u64>("CW_CAS_GLOBAL_QUOTA_MB")? {
            self.cas_global_quota_mb = v;
        }
        if let Some(v) = parse_env_strict::<u64>("CW_BUSY_TIMEOUT_MS")? {
            self.busy_timeout_ms = v;
        }
        if let Some(v) = parse_env_strict::<usize>("CW_DEFAULT_CAPSULE_TOKENS")? {
            self.default_capsule_tokens = v;
        }
        if let Some(v) = parse_env_strict::<u32>("CW_RETENTION_DAYS")? {
            self.retention_days = v;
        }
        Ok(())
    }

    fn apply_cli_overrides(&mut self, cli: &CliOverrides) {
        if let Some(v) = cli.max_file_bytes {
            self.max_file_bytes = v;
        }
        if let Some(v) = cli.cas_workspace_quota_mb {
            self.cas_workspace_quota_mb = v;
        }
        if let Some(v) = cli.cas_global_quota_mb {
            self.cas_global_quota_mb = v;
        }
        if let Some(v) = cli.busy_timeout_ms {
            self.busy_timeout_ms = v;
        }
        if let Some(v) = cli.default_capsule_tokens {
            self.default_capsule_tokens = v;
        }
        if let Some(v) = cli.retention_days {
            self.retention_days = v;
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        let checks = [
            ("max_file_bytes", self.max_file_bytes as u64),
            ("cas_workspace_quota_mb", self.cas_workspace_quota_mb),
            ("cas_global_quota_mb", self.cas_global_quota_mb),
            ("busy_timeout_ms", self.busy_timeout_ms),
            ("default_capsule_tokens", self.default_capsule_tokens as u64),
            ("retention_days", self.retention_days as u64),
        ];
        for (name, val) in checks {
            if val == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("config field `{name}` must be > 0"),
                ));
            }
        }
        Ok(())
    }
}

fn parse_env_strict<T: FromStr>(key: &str) -> io::Result<Option<T>>
where
    <T as FromStr>::Err: std::fmt::Display,
{
    match std::env::var(key) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("environment variable {key} must not be empty"),
                ));
            }
            trimmed.parse::<T>().map(Some).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid {key}={raw:?}: {e}"),
                )
            })
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("failed reading {key}: {e}"),
        )),
    }
}
