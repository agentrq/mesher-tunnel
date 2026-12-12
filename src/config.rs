// SPDX-License-Identifier: Apache-2.0

//! Where the tunnel keeps its files: `config.toml`, the connectors it
//! serves, and `credentials.json`, the machine token enrolment gave.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::names::check_local;
use crate::wire::LocalKind;

/// The variable that names the tunnel's directory in place of the
/// platform's.
pub const HOME_ENV: &str = "MESHER_TUNNEL_HOME";

/// The tunnel's files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// The directory that holds them.
    pub dir: PathBuf,
}

impl Paths {
    /// The files in `dir`.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The directory [`HOME_ENV`] names, else the platform's configuration
    /// directory: `$XDG_CONFIG_HOME` or `~/.config` on Linux,
    /// `~/Library/Application Support` on macOS, `%APPDATA%` on Windows.
    ///
    /// # Errors
    ///
    /// Neither is known.
    pub fn from_env() -> Result<Self, String> {
        Self::found(std::env::var_os(HOME_ENV), dirs::config_dir())
    }

    /// The directory `home` names, else `mesher-tunnel` in `config`.
    fn found(home: Option<std::ffi::OsString>, config: Option<PathBuf>) -> Result<Self, String> {
        let dir = home.filter(|home| !home.is_empty()).map(PathBuf::from);
        let dir = dir.or_else(|| Some(config?.join("mesher-tunnel")));
        let unknown = || format!("no configuration directory is known: set {HOME_ENV}");
        dir.map(Self::new).ok_or_else(unknown)
    }

    /// `config.toml`.
    #[must_use]
    pub fn config(&self) -> PathBuf {
        self.dir.join("config.toml")
    }

    /// `credentials.json`.
    #[must_use]
    pub fn credentials(&self) -> PathBuf {
        self.dir.join("credentials.json")
    }

    /// The file `mesher-tunnel reload` touches; `serve` watches it.
    #[must_use]
    pub fn reload_stamp(&self) -> PathBuf {
        self.dir.join("reload")
    }
}

/// A connector the machine serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectorConfig {
    /// Its name: `^[a-z][a-z0-9-]{0,30}$`.
    pub name: String,
    /// What runs it.
    pub kind: LocalKind,
    /// The MCP server's command, or the program; empty for an MCP server
    /// reached at a URL.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    /// The URL of an MCP server spoken to over HTTP, in place of a command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Its arguments; a `cli` call's own come after these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// A title for screens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// What it is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Variables set for it, on top of the tunnel's own.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The directory it runs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

impl ConnectorConfig {
    /// Checks its name, and its command or URL.
    ///
    /// # Errors
    ///
    /// What is wrong with it.
    pub fn check(&self) -> Result<(), String> {
        check_local(&self.name)?;
        let name = &self.name;
        let Some(url) = &self.url else {
            if self.command.trim().is_empty() {
                return Err(format!("connector {name}: no command"));
            }
            return Ok(());
        };
        if self.kind != LocalKind::Mcp {
            return Err(format!("connector {name}: only an MCP server has a URL"));
        }
        let runs = !self.command.is_empty() || !self.args.is_empty();
        if runs || !self.env.is_empty() || self.cwd.is_some() {
            return Err(format!(
                "connector {name}: a URL is reached, not run: no command, env or cwd"
            ));
        }
        mcp_url(url).map_err(|error| format!("connector {name}: {error}"))?;
        Ok(())
    }

    /// The URL of its MCP server, if it is reached over HTTP.
    ///
    /// # Errors
    ///
    /// The URL is not an http or https one.
    pub fn mcp_url(&self) -> Result<Option<url::Url>, String> {
        self.url.as_deref().map(mcp_url).transpose()
    }
}

/// `url` as the URL of an MCP server: http or https.
///
/// # Errors
///
/// It is not one.
pub fn mcp_url(url: &str) -> Result<url::Url, String> {
    let parsed = url::Url::parse(url).map_err(|error| format!("{url} is not a URL: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("{url} is not an http or https URL"));
    }
    Ok(parsed)
}

/// `config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// The connectors, in the order they were added.
    #[serde(default, rename = "connector", skip_serializing_if = "Vec::is_empty")]
    pub connectors: Vec<ConnectorConfig>,
}

impl Config {
    /// Reads `path`; a missing file is an empty configuration.
    ///
    /// # Errors
    ///
    /// The file can't be read, isn't TOML, or names a connector wrongly or
    /// twice.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let config: Self =
            toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
        let mut seen = std::collections::BTreeSet::new();
        for connector in &config.connectors {
            connector
                .check()
                .map_err(|error| format!("{}: {error}", path.display()))?;
            if !seen.insert(connector.name.as_str()) {
                let name = &connector.name;
                return Err(format!(
                    "{}: two connectors are called {name}",
                    path.display()
                ));
            }
        }
        Ok(config)
    }

    /// Writes it to `path`, making its directory.
    ///
    /// # Errors
    ///
    /// The file can't be written.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = toml::to_string_pretty(self).map_err(crate::message)?;
        write_file(path, text.as_bytes(), false)
    }

    /// Adds `connector`.
    ///
    /// # Errors
    ///
    /// It is not valid, or one has its name.
    pub fn add(&mut self, connector: ConnectorConfig) -> Result<(), String> {
        connector.check()?;
        if self.get(&connector.name).is_some() {
            return Err(format!(
                "a connector called {} exists: remove it first",
                connector.name
            ));
        }
        self.connectors.push(connector);
        Ok(())
    }

    /// Removes the connector `name`.
    ///
    /// # Errors
    ///
    /// There is none.
    pub fn remove(&mut self, name: &str) -> Result<ConnectorConfig, String> {
        let at = self
            .connectors
            .iter()
            .position(|connector| connector.name == name)
            .ok_or_else(|| format!("no connector called {name}"))?;
        Ok(self.connectors.remove(at))
    }

    /// The connector `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&ConnectorConfig> {
        self.connectors
            .iter()
            .find(|connector| connector.name == name)
    }
}

/// What enrolment gave: the machine and its token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credentials {
    /// The mesher server, like `https://app.mesher.sh`.
    pub server: String,
    /// The machine token.
    pub token: String,
    /// The machine's id on the server.
    pub machine_id: String,
    /// The machine's name on the server.
    pub machine_name: String,
}

impl Credentials {
    /// Reads `path`, if there is one.
    ///
    /// # Errors
    ///
    /// The file can't be read or isn't valid.
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| format!("{}: {error}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    /// Writes them to `path`, readable by this user only.
    ///
    /// # Errors
    ///
    /// The file can't be written.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let mut text = serde_json::to_vec_pretty(self).map_err(crate::message)?;
        text.push(b'\n');
        write_file(path, &text, true)
    }

    /// Deletes `path`, and says whether there was one.
    ///
    /// # Errors
    ///
    /// It can't be deleted.
    pub fn remove(path: &Path) -> Result<bool, String> {
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }
}

/// Writes `bytes` to `path` through a file beside it, so a reader never
/// sees half of it; `private` makes it readable by this user only.
fn write_file(path: &Path, bytes: &[u8], private: bool) -> Result<(), String> {
    let failed = |error: io::Error| format!("{}: {error}", path.display());
    // A bare file name's directory is "", which is there already.
    fs::create_dir_all(path.parent().unwrap_or(Path::new(""))).map_err(failed)?;
    let partial = path.with_extension("partial");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    // Elsewhere the user's own directory keeps it private.
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options.open(&partial).map_err(failed)?;
    file.write_all(bytes).map_err(failed)?;
    file.sync_all().map_err(failed)?;
    drop(file);
    fs::rename(&partial, path).map_err(failed)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn connector(name: &str, kind: LocalKind, command: &str) -> ConnectorConfig {
        ConnectorConfig {
            name: name.into(),
            kind,
            command: command.into(),
            url: None,
            args: Vec::new(),
            title: None,
            description: None,
            env: BTreeMap::new(),
            cwd: None,
        }
    }

    #[test]
    fn the_files_sit_in_one_directory() {
        let paths = Paths::new("/x");
        assert_eq!(paths.config(), Path::new("/x/config.toml"));
        assert_eq!(paths.credentials(), Path::new("/x/credentials.json"));
        assert_eq!(paths.reload_stamp(), Path::new("/x/reload"));
        // The variable wins over the platform's directory; an empty one
        // counts as unset.
        let found = |home: Option<&str>, config: Option<&str>| {
            Paths::found(home.map(Into::into), config.map(Into::into)).map(|paths| paths.dir)
        };
        assert_eq!(found(Some("/h"), Some("/c")), Ok(PathBuf::from("/h")));
        assert_eq!(
            found(Some(""), Some("/c")),
            Ok(PathBuf::from("/c/mesher-tunnel"))
        );
        assert!(found(None, None).unwrap_err().contains(HOME_ENV));
        assert!(Paths::from_env().is_ok());
    }

    #[test]
    fn connectors_are_added_saved_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/config.toml");
        assert_eq!(Config::load(&path).unwrap(), Config::default());
        let mut config = Config::default();
        let mut files = connector("files", LocalKind::Mcp, "npx");
        files.args = vec!["-y".into(), "server-filesystem".into()];
        files.env.insert("LOG".into(), "debug".into());
        files.cwd = Some("/tmp".into());
        files.title = Some("Files".into());
        config.add(files.clone()).unwrap();
        config
            .add(connector("ffmpeg", LocalKind::Cli, "ffmpeg"))
            .unwrap();
        let taken = config.add(connector("files", LocalKind::Cli, "x"));
        assert!(taken.unwrap_err().contains("exists"));
        let bad = config.add(connector("Files", LocalKind::Cli, "x"));
        assert!(bad.unwrap_err().contains("lowercase"));
        let empty = config.add(connector("empty", LocalKind::Cli, " "));
        assert!(empty.unwrap_err().contains("no command"));
        let mut local = connector("local", LocalKind::Mcp, "");
        local.url = Some("http://127.0.0.1:8080/mcp".into());
        config.add(local.clone()).unwrap();
        let reached = local.mcp_url().unwrap().unwrap();
        assert_eq!(reached.as_str(), "http://127.0.0.1:8080/mcp");
        assert_eq!(files.mcp_url(), Ok(None));
        let refused = |change: fn(&mut ConnectorConfig), says: &str| {
            let mut wrong = local.clone();
            wrong.name = "wrong".into();
            change(&mut wrong);
            let error = wrong.check().unwrap_err();
            assert!(error.contains(says), "{error}");
        };
        refused(|c| c.kind = LocalKind::Cli, "only an MCP server");
        refused(|c| c.command = "npx".into(), "not run");
        refused(|c| c.args = vec!["-y".into()], "not run");
        refused(|c| _ = c.env.insert("A".into(), "1".into()), "not run");
        refused(|c| c.cwd = Some("/tmp".into()), "not run");
        refused(
            |c| c.url = Some("ftp://x/mcp".into()),
            "not an http or https URL",
        );
        refused(|c| c.url = Some("nope".into()), "not a URL");
        config.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("[[connector]]"), "{text}");
        assert!(
            text.contains("url = \"http://127.0.0.1:8080/mcp\""),
            "{text}"
        );
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded, config);
        assert_eq!(loaded.get("files"), Some(&files));
        let mut loaded = loaded;
        assert_eq!(loaded.remove("files").unwrap().name, "files");
        assert!(loaded.remove("files").unwrap_err().contains("no connector"));
        // A file where its directory should be stops the save.
        let blocked = dir.path().join("blocked");
        fs::write(&blocked, "").unwrap();
        let saved = loaded.save(&blocked.join("config.toml"));
        assert!(saved.unwrap_err().contains("blocked"));
    }

    #[test]
    fn a_broken_config_says_what_is_wrong() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "not toml [").unwrap();
        assert!(Config::load(&path).is_err());
        let twice = "[[connector]]\nname = \"a\"\nkind = \"cli\"\ncommand = \"x\"\n";
        fs::write(&path, format!("{twice}{twice}")).unwrap();
        assert!(Config::load(&path).unwrap_err().contains("two connectors"));
        fs::write(&path, twice.replace("\"a\"", "\"A\"")).unwrap();
        assert!(Config::load(&path).unwrap_err().contains("lowercase"));
        // A directory where the file should be.
        assert!(Config::load(dir.path()).is_err());
    }

    #[test]
    fn credentials_are_private_and_can_be_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        assert_eq!(Credentials::load(&path), Ok(None));
        let credentials = Credentials {
            server: "https://app.mesher.sh".into(),
            token: "mt_x".into(),
            machine_id: "0nS1kq3Fz9a".into(),
            machine_name: "laptop".into(),
        };
        credentials.save(&path).unwrap();
        assert_eq!(Credentials::load(&path), Ok(Some(credentials)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(Credentials::remove(&path), Ok(true));
        assert_eq!(Credentials::remove(&path), Ok(false));
        fs::write(&path, "{").unwrap();
        assert!(Credentials::load(&path).is_err());
        assert!(Credentials::load(dir.path()).is_err());
        assert!(Credentials::remove(dir.path()).is_err());
        // A file where the directory should be.
        let blocked = path.join("credentials.json");
        assert!(Config::default().save(&blocked).is_err());
    }
}
