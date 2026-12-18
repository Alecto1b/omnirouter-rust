use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use crate::types::Secret;

const DEFAULT_PORT: u16 = 20128;
const DEFAULT_KIRO_429_MAX_ATTEMPTS: u32 = 200;
const DEFAULT_QUOTA_GUARD_INTERVAL_SECS: u64 = 120;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("HOME is not set and DATA_DIR was not provided")]
    NoDataDir,
    #[error("failed to read {path}: {source}")]
    EnvFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid value for {key}")]
    Invalid { key: &'static str },
}

#[derive(Debug, Clone, Copy)]
pub struct Kiro429Policy {
    pub max_attempts: u32,
    pub min_delay: Duration,
    pub max_delay: Duration,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bind: SocketAddr,
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub storage_encryption_key: Option<Secret>,
    pub require_api_key: bool,
    /// Non-zero or malformed Node rate caps require the Node rate-policy backend.
    pub default_rate_limited: bool,
    /// Opt in to the documented Groq API using already configured API-key rows.
    pub enable_groq: bool,
    pub needs_node_content_policy: bool,
    pub catalog_prefix: String,
    pub kiro_429: Kiro429Policy,
    pub codex_client_version: Option<String>,
    /// Zero disables the Kiro quota guard.
    pub quota_guard_interval: Duration,
    /// Off only for a side-by-side test against a copied DB, so rotating refresh
    /// tokens are never consumed by a second process.
    pub token_refresh: bool,
}

struct Source(HashMap<String, String>);

impl Source {
    fn get(&self, key: &str) -> Option<&str> {
        self.0
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    fn parse<T: FromStr>(&self, key: &'static str, default: T) -> Result<T, ConfigError> {
        self.get(key).map_or(Ok(default), |raw| {
            raw.trim().parse().map_err(|_| ConfigError::Invalid { key })
        })
    }
}

impl Config {
    pub fn load() -> Result<Self, ConfigError> {
        let data_dir = resolve_data_dir()?;
        let file_vars = read_env_file(&data_dir.join(".env"))?;
        let source = Source(file_vars.into_iter().chain(std::env::vars()).collect());
        Self::from_source(data_dir, &source)
    }

    fn from_source(data_dir: PathBuf, source: &Source) -> Result<Self, ConfigError> {
        let host: IpAddr = source.parse("RUST_PROXY_HOST", IpAddr::V4(Ipv4Addr::LOCALHOST))?;
        let port: u16 = source.parse("RUST_PROXY_PORT", DEFAULT_PORT)?;
        let db_path = source
            .get("OMNIROUTE_DB_PATH")
            .map_or_else(|| data_dir.join("storage.sqlite"), PathBuf::from);
        Ok(Self {
            bind: SocketAddr::new(host, port),
            db_path,
            storage_encryption_key: source.get("STORAGE_ENCRYPTION_KEY").map(Secret::new),
            require_api_key: source
                .get("REQUIRE_API_KEY")
                .is_some_and(|v| !matches!(v.trim(), "false" | "0" | "no" | "off")),
            needs_node_content_policy: source
                .get("INJECTION_GUARD_MODE")
                .is_some_and(|v| v != "off")
                || source
                    .get("INPUT_SANITIZER_MODE")
                    .is_some_and(|v| !matches!(v, "warn" | "log"))
                || ["PII_REDACTION_ENABLED", "PII_RESPONSE_SANITIZATION"]
                    .iter()
                    .any(|k| {
                        source
                            .get(k)
                            .is_some_and(|v| !matches!(v, "false" | "0" | "off" | "no"))
                    }),
            catalog_prefix: source
                .get("MODELS_CATALOG_PREFIX_MODE")
                .unwrap_or("dual")
                .to_owned(),
            enable_groq: source.parse("RUST_PROXY_ENABLE_GROQ", false)?,
            default_rate_limited: source
                .get("DEFAULT_RATE_LIMIT_PER_DAY")
                .map(str::trim)
                .is_some_and(|s| !s.is_empty() && !s.bytes().all(|b| b == b'0')),
            kiro_429: Kiro429Policy {
                max_attempts: source
                    .parse("KIRO_429_MAX_ATTEMPTS", DEFAULT_KIRO_429_MAX_ATTEMPTS)?,
                min_delay: Duration::from_millis(source.parse("KIRO_429_MIN_DELAY_MS", 0)?),
                max_delay: Duration::from_millis(source.parse("KIRO_429_MAX_DELAY_MS", 0)?),
            },
            codex_client_version: source.get("CODEX_CLIENT_VERSION").map(str::to_owned),
            quota_guard_interval: Duration::from_secs(source.parse(
                "KIRO_QUOTA_GUARD_INTERVAL_SECS",
                DEFAULT_QUOTA_GUARD_INTERVAL_SECS,
            )?),
            token_refresh: source
                .get("OMNIROUTE_TOKEN_REFRESH")
                .is_none_or(|v| !matches!(v.trim(), "false" | "0" | "no" | "off")),
            data_dir,
        })
    }
}

fn resolve_data_dir() -> Result<PathBuf, ConfigError> {
    std::env::var_os("DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".omniroute")))
        .ok_or(ConfigError::NoDataDir)
}

fn read_env_file(path: &Path) -> Result<Vec<(String, String)>, ConfigError> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(ConfigError::EnvFile {
                path: path.to_owned(),
                source,
            });
        }
    };
    Ok(parse_env_lines(&contents))
}

fn parse_env_lines(contents: &str) -> Vec<(String, String)> {
    contents
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return None;
            }
            let entry = trimmed
                .strip_prefix("export ")
                .unwrap_or(trimmed)
                .trim_start();
            let (raw_key, raw_val) = entry.split_once('=')?;
            let key = raw_key.trim();
            if key.is_empty() {
                return None;
            }
            let value = unquote_env_value(strip_env_comment(raw_val.trim()));
            Some((key.to_owned(), value.to_owned()))
        })
        .collect()
}

/// Treat an outside-quote '#' as a comment at a value boundary, without
/// changing existing unquoted literals like "alpha#beta".
fn strip_env_comment(raw: &str) -> &str {
    let mut chars = raw.char_indices().peekable();
    let mut quote = chars
        .next_if(|(_, c)| matches!(c, '\'' | '"'))
        .map(|(_, c)| c);
    let mut boundary = true;
    while let Some((index, character)) = chars.next() {
        if let Some(delimiter) = quote {
            if character == '\\' {
                // Locate the closing quote without interpreting or removing escapes.
                chars.next();
            } else if character == delimiter {
                quote = None;
                boundary = true;
            }
        } else if character == '#' && boundary {
            return raw[..index].trim_end();
        } else {
            boundary = character.is_whitespace();
        }
    }
    raw
}

fn unquote_env_value(raw: &str) -> &str {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        &raw[1..raw.len() - 1]
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, Source, parse_env_lines};
    use std::{collections::HashMap, path::PathBuf, time::Duration};

    #[test]
    fn parses_unquoted_values_with_spaces_and_comments() {
        let input = r#"
# comment line
NODE_OPTIONS=--require /fixture/not-loaded.cjs
export STORAGE_ENCRYPTION_KEY="test-key-with=equals"
SINGLE='quoted value'
EMPTY=
"#;
        let parsed = parse_env_lines(input);
        assert_eq!(
            parsed,
            vec![
                (
                    "NODE_OPTIONS".to_owned(),
                    "--require /fixture/not-loaded.cjs".to_owned()
                ),
                (
                    "STORAGE_ENCRYPTION_KEY".to_owned(),
                    "test-key-with=equals".to_owned()
                ),
                ("SINGLE".to_owned(), "quoted value".to_owned()),
                ("EMPTY".to_owned(), String::new()),
            ]
        );
    }

    #[test]
    fn inline_comment_does_not_break_typed_file_values() {
        let fixture = r#"
RUST_PROXY_PORT=20133 # fixture port
REQUIRE_API_KEY=true # require a caller key
KIRO_QUOTA_GUARD_INTERVAL_SECS=120 # seconds
"#;
        let from_file = Source(parse_env_lines(fixture).into_iter().collect());
        let cfg = Config::from_source(PathBuf::new(), &from_file).unwrap();
        assert_eq!(cfg.bind.port(), 20133);
        assert_eq!(cfg.quota_guard_interval, Duration::from_secs(120));
        assert!(cfg.require_api_key);
    }

    #[test]
    fn inline_comment_preserves_quotes_spaces_and_adjacent_hashes() {
        let fixture = r##"
EMPTY= # only a comment
NODE_OPTIONS=--require /fixture/not-loaded.cjs # never executed by Rust
SINGLE='alpha # beta' # comment outside quotes
DOUBLE="alpha # beta"# comment adjacent to closing quote
ESCAPED="alpha \"beta # gamma\" delta" # escaped quote is not a delimiter
ADJACENT=alpha#beta # keep the legacy literal hash
UNICODE=☕ # ordinary Unicode value
"##;
        let parsed: HashMap<_, _> = parse_env_lines(fixture).into_iter().collect();
        assert_eq!(parsed["EMPTY"], "");
        assert_eq!(parsed["NODE_OPTIONS"], "--require /fixture/not-loaded.cjs");
        assert_eq!(parsed["SINGLE"], "alpha # beta");
        assert_eq!(parsed["DOUBLE"], "alpha # beta");
        assert_eq!(parsed["ESCAPED"], r#"alpha \"beta # gamma\" delta"#);
        assert_eq!(parsed["ADJACENT"], "alpha#beta");
        assert_eq!(parsed["UNICODE"], "☕");
    }
}
