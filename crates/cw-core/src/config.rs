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
pub struct SemanticConfig {
    pub enabled: bool,
    pub ollama_url: String,
    pub model: String,
    pub timeout_ms: u64,
}

impl Default for SemanticConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ollama_url: "http://127.0.0.1:11434".to_string(),
            model: "nomic-embed-text".to_string(),
            timeout_ms: 1500,
        }
    }
}

impl SemanticConfig {
    pub fn validate(&self) -> io::Result<()> {
        if self.model.trim().is_empty() || self.model.chars().any(|c| c.is_control()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "config field `semantic.model` must be a non-empty string without control characters",
            ));
        }
        if self.timeout_ms == 0 || self.timeout_ms > 60_000 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "config field `semantic.timeout_ms` must be in 1..=60000",
            ));
        }
        validate_loopback_ollama_url(&self.ollama_url).map_err(|msg| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid config field `semantic.ollama_url`: {msg}"),
            )
        })?;
        Ok(())
    }
}

/// Validates that `raw_url` is strictly a loopback `http://` Ollama endpoint
/// (`127.0.0.1`, `localhost`, or `[::1]`) with optional port and no path/query/userinfo.
pub fn validate_loopback_ollama_url(raw_url: &str) -> Result<(String, u16), String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("URL must not be empty or contain whitespace/control characters".to_string());
    }
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| "only local `http://` loopback URLs are permitted".to_string())?;
    let host_port = rest.strip_suffix('/').unwrap_or(rest);
    if host_port.contains('/') || host_port.contains('?') || host_port.contains('#') || host_port.contains('@') {
        return Err("URL must not contain userinfo, path, query, or fragment".to_string());
    }

    let (host, port_opt) = if let Some(after_open) = host_port.strip_prefix('[') {
        let (ipv6, tail) = after_open
            .split_once(']')
            .ok_or_else(|| "unterminated IPv6 bracket in URL".to_string())?;
        if ipv6 != "::1" {
            return Err(format!("non-loopback IPv6 host `[{ipv6}]` is forbidden"));
        }
        let port = if tail.is_empty() {
            None
        } else if let Some(p) = tail.strip_prefix(':') {
            Some(p)
        } else {
            return Err("unexpected trailing characters after IPv6 host".to_string());
        };
        ("::1", port)
    } else if let Some((h, p)) = host_port.split_once(':') {
        (h, Some(p))
    } else {
        (host_port, None)
    };

    let canonical_host = match host.to_ascii_lowercase().as_str() {
        "127.0.0.1" | "localhost" => "127.0.0.1".to_string(),
        "::1" => "::1".to_string(),
        other => {
            return Err(format!(
                "non-loopback host `{other}` is forbidden (only 127.0.0.1, localhost, or [::1])"
            ));
        }
    };

    let port = match port_opt {
        None => 11434u16,
        Some(p) => {
            let parsed: u16 = p
                .parse()
                .map_err(|_| format!("invalid port `{p}` in Ollama URL"))?;
            if parsed == 0 {
                return Err("port must be > 0".to_string());
            }
            parsed
        }
    };

    Ok((canonical_host, port))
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
    pub semantic: SemanticConfig,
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
            semantic: SemanticConfig::default(),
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
        if let Some(v) = parse_env_bool("CW_SEMANTIC_ENABLED")? {
            self.semantic.enabled = v;
        }
        if let Some(v) = parse_env_string("CW_OLLAMA_URL")? {
            self.semantic.ollama_url = v;
        }
        if let Some(v) = parse_env_string("CW_OLLAMA_MODEL")? {
            self.semantic.model = v;
        }
        if let Some(v) = parse_env_strict::<u64>("CW_SEMANTIC_TIMEOUT_MS")? {
            self.semantic.timeout_ms = v;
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
        self.semantic.validate()?;
        Ok(())
    }
}

fn parse_env_bool(key: &str) -> io::Result<Option<bool>> {
    match std::env::var(key) {
        Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(Some(true)),
            "0" | "false" | "no" | "off" => Ok(Some(false)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid boolean {key}={raw:?}"),
            )),
        },
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("failed reading {key}: {e}"),
        )),
    }
}

fn parse_env_string(key: &str) -> io::Result<Option<String>> {
    match std::env::var(key) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("environment variable {key} must not be empty"),
                ));
            }
            Ok(Some(trimmed.to_string()))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("failed reading {key}: {e}"),
        )),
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
