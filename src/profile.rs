//! Saved credentials: `login`, `logout`, `whoami` and named profiles.
//!
//! Profiles live in `$XDG_CONFIG_HOME/infino/config.toml`, falling back to
//! `~/.config/infino/config.toml` on every OS, so the path is the same
//! everywhere. The file is written with mode 0600 inside a 0700 directory.
//!
//! An API key resolves, highest first, from `--api-key`, `INFINO_API_KEY`, the
//! profile named by `--profile` / `INFINO_PROFILE`, then the default profile.
//! The URI resolves from `--uri` / `INFINO_URI`, then the same profile.

use std::{
    collections::BTreeMap,
    fs,
    io::{IsTerminal, Read},
    path::PathBuf,
};

use anyhow::{Context, Result, bail};
use infino::{ConnectOptions, InfinoError, connect_with};
use serde::{Deserialize, Serialize};

/// Profile written by `login` when no `--profile` is given.
const DEFAULT_PROFILE: &str = "default";

/// Env var the API key can come from; used only to report where it came from.
const API_KEY_ENV: &str = "INFINO_API_KEY";

/// The on-disk config file.
#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
pub struct Config {
    /// Profile used when `--profile` is not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    /// Profiles by name.
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
}

/// One named profile.
#[derive(Serialize, Deserialize, Default, Debug, PartialEq, Clone)]
pub struct Profile {
    /// API key for the hosted service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Default database URI for this profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
}

/// Where the API key in effect came from.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum KeySource {
    Flag,
    Env,
    Profile,
}

impl KeySource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Env => "env",
            Self::Profile => "profile",
        }
    }
}

/// The credentials a command runs with, after applying the precedence rules.
#[derive(Debug, PartialEq)]
pub struct Resolved {
    pub profile: Option<String>,
    pub api_key: Option<String>,
    pub key_source: Option<KeySource>,
    pub uri: Option<String>,
}

/// Path of the config file.
pub fn config_path() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => std::env::home_dir()
            .context("cannot find the home directory; set XDG_CONFIG_HOME")?
            .join(".config"),
    };
    Ok(base.join("infino").join("config.toml"))
}

/// Read the config file; a missing file is an empty config.
pub fn load() -> Result<Config> {
    let path = config_path()?;
    match fs::read_to_string(&path) {
        Ok(text) => {
            toml::from_str(&text).with_context(|| format!("could not parse {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e).with_context(|| format!("could not read {}", path.display())),
    }
}

/// Write the config file (0600) through a temp file and rename, so a crash
/// never leaves a half-written file and an older, laxer mode is replaced.
pub fn save(config: &Config) -> Result<PathBuf> {
    let path = config_path()?;
    let dir = path.parent().expect("config path has a parent");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .with_context(|| format!("could not create {}", dir.display()))?;

    let tmp = path.with_extension("toml.tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let text = toml::to_string(config).context("could not serialize the config")?;
    let mut file = options
        .open(&tmp)
        .with_context(|| format!("could not write {}", tmp.display()))?;
    std::io::Write::write_all(&mut file, text.as_bytes())
        .and_then(|()| file.sync_all())
        .with_context(|| format!("could not write {}", tmp.display()))?;
    drop(file);
    fs::rename(&tmp, &path).with_context(|| format!("could not write {}", path.display()))?;
    Ok(path)
}

/// Apply the precedence rules. `cli_key` / `cli_uri` are clap's values, which
/// already merge the flag over its env var.
pub fn resolve(
    config: &Config,
    profile_flag: Option<&str>,
    cli_key: Option<String>,
    cli_uri: Option<String>,
) -> Result<Resolved> {
    let name = profile_flag
        .map(str::to_owned)
        .or_else(|| config.default_profile.clone());
    let profile = match &name {
        Some(n) => Some(config.profiles.get(n).cloned().with_context(|| {
            format!("unknown profile `{n}`; run `infino login --profile {n}` to create it")
        })?),
        None => None,
    };
    let key_source = match &cli_key {
        Some(key) if std::env::var(API_KEY_ENV).ok().as_deref() == Some(key) => {
            Some(KeySource::Env)
        }
        Some(_) => Some(KeySource::Flag),
        None => profile
            .as_ref()
            .and_then(|p| p.api_key.as_ref())
            .map(|_| KeySource::Profile),
    };
    let profile = profile.unwrap_or_default();
    Ok(Resolved {
        profile: name,
        api_key: cli_key.or(profile.api_key),
        key_source,
        uri: cli_uri.or(profile.uri),
    })
}

/// Resolve credentials for an ordinary command. Skips the config file when no
/// profile is named and the flags or env vars already supply what the run
/// needs: a key and a URI, or a local (non-hosted) URI, which needs no key.
/// Existing invocations then behave exactly as before, even with a broken
/// config.
pub fn resolve_for_command(
    profile_flag: Option<&str>,
    cli_key: Option<String>,
    cli_uri: Option<String>,
) -> Result<Resolved> {
    let local_uri = cli_uri
        .as_deref()
        .is_some_and(|u| !u.starts_with("https://") && !u.starts_with("http://"));
    let config = if profile_flag.is_none() && cli_uri.is_some() && (cli_key.is_some() || local_uri)
    {
        Config::default()
    } else {
        load()?
    };
    resolve(&config, profile_flag, cli_key, cli_uri)
}

/// Mask a key for display: the `inf_` prefix (if present) and the last four
/// characters, never the whole key.
pub fn mask(key: &str) -> String {
    let prefix = if key.starts_with("inf_") { "inf_" } else { "" };
    let chars: Vec<char> = key.chars().collect();
    if chars.len() < 12 {
        return format!("{prefix}…");
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}…{tail}")
}

/// Read the key to save: a hidden prompt on a terminal, else stdin. Never the
/// `--api-key` flag or `INFINO_API_KEY`, so an exported key can't silently
/// replace the one being saved.
fn read_key() -> Result<String> {
    let key = match () {
        () if std::io::stdin().is_terminal() => {
            rpassword::prompt_password("API key: ").context("could not read the API key")?
        }
        () => {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("could not read the API key from stdin")?;
            buf
        }
    };
    let key = key.trim().to_owned();
    if key.is_empty() {
        bail!("no API key given");
    }
    Ok(key)
}

/// `infino login`.
pub fn login(profile_flag: Option<&str>, uri: Option<&str>) -> Result<()> {
    let name = profile_flag.unwrap_or(DEFAULT_PROFILE);
    let key = read_key()?;

    let note = match uri {
        Some(u) if u.starts_with("https://") || u.starts_with("http://") => {
            let opts = ConnectOptions::new().with_api_key(&key);
            match connect_with(u, opts).and_then(|c| c.list_tables()) {
                Ok(_) => format!("key accepted by {u}"),
                // The key passed auth; the database just isn't created yet.
                Err(InfinoError::NotFound(_)) => {
                    format!("key accepted by {u} (database not created yet)")
                }
                Err(e) => bail!("the service rejected the key at {u}: {e}"),
            }
        }
        Some(_) => "not validated: the URI is not a hosted https:// URI".to_owned(),
        None => "not validated: pass --uri to check it against the service".to_owned(),
    };

    let mut config = load()?;
    let entry = config.profiles.entry(name.to_owned()).or_default();
    entry.api_key = Some(key.clone());
    if let Some(u) = uri {
        entry.uri = Some(u.to_owned());
    }
    if config.default_profile.is_none() {
        config.default_profile = Some(name.to_owned());
    }
    let path = save(&config)?;
    println!(
        "saved profile `{name}` ({}) to {}; {note}",
        mask(&key),
        path.display()
    );
    Ok(())
}

/// `infino logout`: remove the profile and its key.
pub fn logout(profile_flag: Option<&str>) -> Result<()> {
    let mut config = load()?;
    let name = profile_flag
        .map(str::to_owned)
        .or_else(|| config.default_profile.clone())
        .unwrap_or_else(|| DEFAULT_PROFILE.to_owned());
    if config.profiles.remove(&name).is_none() {
        bail!("unknown profile `{name}`; nothing to log out of");
    }
    if config.default_profile.as_deref() == Some(name.as_str()) {
        config.default_profile = None;
    }
    save(&config)?;
    println!("removed profile `{name}`");
    Ok(())
}

/// `infino whoami`.
pub fn whoami(resolved: &Resolved, json: bool) -> Result<()> {
    let key = resolved.api_key.as_deref().map(mask);
    let source = resolved.key_source.map(KeySource::as_str);
    let config = config_path()?.display().to_string();
    if json {
        let value = serde_json::json!({
            "profile": resolved.profile,
            "key_source": source,
            "api_key": key,
            "uri": resolved.uri,
            "config": config,
        });
        println!("{value}");
    } else {
        let none = "(none)";
        println!(
            "profile:    {}",
            resolved.profile.as_deref().unwrap_or(none)
        );
        println!(
            "api key:    {}",
            key.as_deref().unwrap_or("(not logged in)")
        );
        println!("key source: {}", source.unwrap_or(none));
        println!("uri:        {}", resolved.uri.as_deref().unwrap_or(none));
        println!("config:     {config}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "work".to_owned(),
            Profile {
                api_key: Some("inf_FAKEworkkey0000".to_owned()),
                uri: Some("https://example.invalid/work".to_owned()),
            },
        );
        profiles.insert(
            "home".to_owned(),
            Profile {
                api_key: Some("inf_FAKEhomekey1111".to_owned()),
                uri: None,
            },
        );
        Config {
            default_profile: Some("home".to_owned()),
            profiles,
        }
    }

    #[test]
    fn cli_key_beats_profile() {
        let r = resolve(&config(), Some("work"), Some("inf_FAKEflag".into()), None).unwrap();
        assert_eq!(r.api_key.as_deref(), Some("inf_FAKEflag"));
        assert_eq!(r.key_source, Some(KeySource::Flag));
        // The URI still comes from the profile when not given.
        assert_eq!(r.uri.as_deref(), Some("https://example.invalid/work"));
    }

    #[test]
    fn selected_profile_beats_default() {
        let r = resolve(&config(), Some("work"), None, None).unwrap();
        assert_eq!(r.profile.as_deref(), Some("work"));
        assert_eq!(r.api_key.as_deref(), Some("inf_FAKEworkkey0000"));
        assert_eq!(r.key_source, Some(KeySource::Profile));
    }

    #[test]
    fn default_profile_is_the_fallback() {
        let r = resolve(&config(), None, None, Some("file://./x".into())).unwrap();
        assert_eq!(r.profile.as_deref(), Some("home"));
        assert_eq!(r.api_key.as_deref(), Some("inf_FAKEhomekey1111"));
        assert_eq!(r.uri.as_deref(), Some("file://./x"));
    }

    #[test]
    fn no_config_leaves_values_alone() {
        let r = resolve(&Config::default(), None, None, None).unwrap();
        assert_eq!(r.api_key, None);
        assert_eq!(r.key_source, None);
    }

    #[test]
    fn unknown_profile_is_a_clear_error() {
        let err = resolve(&config(), Some("nope"), None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown profile `nope`"), "{err}");
        assert!(err.contains("infino login --profile nope"), "{err}");
    }

    #[test]
    fn mask_keeps_prefix_and_last_four_only() {
        assert_eq!(mask("inf_FAKEabcdefgh1234"), "inf_…1234");
        assert_eq!(mask("FAKEotherkey5678"), "…5678");
        // Too short to show any of it.
        assert_eq!(mask("inf_abc"), "inf_…");
    }

    #[test]
    fn config_round_trips_through_toml() {
        let c = config();
        let text = toml::to_string(&c).unwrap();
        assert!(text.contains("default_profile = \"home\""), "{text}");
        assert!(text.contains("[profiles.work]"), "{text}");
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), c);
    }
}
