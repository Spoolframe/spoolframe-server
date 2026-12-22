//! The three layers a server's settings come from (P3-10), merged key by
//! key: the built-in defaults, the provided file, and the runtime layer
//! the server writes itself.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::secrets::Secrets;
use super::settings::{self, PLEX_TOKEN, SETTINGS};
use super::tree::{self, Table, Value};
use super::{ConfigError, FIRST_PLEX_SERVER, PlexConfig, PlexServerConfig, ServerConfig};

/// The built-in defaults: every setting at its default, with comments.
/// `spoolframe-server config defaults` prints it.
pub const DEFAULTS: &str = include_str!("defaults.ucl");

/// The runtime layer's file in the state directory.
pub const RUNTIME_FILE: &str = "runtime.ucl";

/// The secret the Plex token set at run time is kept as.
pub const PLEX_TOKEN_SECRET: &str = "plex-token";

/// The secret a Plex server's token set at run time is kept as: the first
/// server's as it always was, another's under its id (P3-11).
pub fn plex_token_secret(server: &str) -> String {
    if server == FIRST_PLEX_SERVER {
        PLEX_TOKEN_SECRET.to_owned()
    } else {
        format!("{PLEX_TOKEN_SECRET}-{server}")
    }
}

/// Where a setting's value comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    Default,
    File,
    Runtime,
}

/// Where the layers are: not configuration, so they come from the command
/// line or the environment before any layer is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locations {
    /// The key, the database, the caches and the runtime layer.
    pub state_dir: PathBuf,
    /// The provided file, if there is one.
    pub config: Option<PathBuf>,
}

impl Locations {
    /// The flags' values where given, else the environment's (`env` looks
    /// a variable up; an empty one counts as unset): `--state-dir`, then
    /// `SPOOLFRAME_STATE_DIR`, then systemd's `$STATE_DIRECTORY` (its
    /// first entry), then `$XDG_STATE_HOME/spoolframe`, then
    /// `/var/lib/spoolframe` for root or else XDG's own default,
    /// `~/.local/state/spoolframe`. `--config`, then `SPOOLFRAME_CONFIG`.
    pub fn resolve(
        state_dir: Option<PathBuf>,
        config: Option<PathBuf>,
        env: impl Fn(&str) -> Option<OsString>,
        root: bool,
    ) -> Result<Self, ConfigError> {
        let var = |name: &str| env(name).filter(|v| !v.is_empty());
        let state_dir = state_dir
            .or_else(|| var("SPOOLFRAME_STATE_DIR").map(PathBuf::from))
            .or_else(|| {
                var("STATE_DIRECTORY").and_then(|list| {
                    std::env::split_paths(&list)
                        .next()
                        .filter(|p| !p.as_os_str().is_empty())
                })
            })
            .or_else(|| var("XDG_STATE_HOME").map(|d| PathBuf::from(d).join("spoolframe")))
            .or_else(|| root.then(|| PathBuf::from("/var/lib/spoolframe")))
            .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".local/state/spoolframe")))
            .ok_or(ConfigError::NoStateDir)?;
        // Absolute, against the directory the server starts in: every path
        // under it (the caches, a download, a job's links) is then right
        // wherever it is used.
        // A relative `--state-dir .dev-state` linked a job's subtitle to a
        // relative target, which resolves from the link's directory.
        let state_dir =
            std::path::absolute(&state_dir).map_err(|source| ConfigError::StateDirUnresolved {
                path: state_dir.clone(),
                source,
            })?;
        let config = config.or_else(|| var("SPOOLFRAME_CONFIG").map(PathBuf::from));
        Ok(Self { state_dir, config })
    }

    /// As [`Self::resolve`], from this process's environment.
    pub fn from_env(
        state_dir: Option<PathBuf>,
        config: Option<PathBuf>,
    ) -> Result<Self, ConfigError> {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let root = unsafe { libc::geteuid() } == 0;
        Self::resolve(state_dir, config, |name| std::env::var_os(name), root)
    }
}

/// A server's layers, as read.
#[derive(Clone)]
pub struct Layers {
    defaults: Table,
    /// The provided file and what it sets, `schema` and `locked` taken out.
    file: Option<(PathBuf, Table)>,
    /// `locked = true;` in the provided file: what it sets, the runtime
    /// layer cannot change.
    locked: bool,
    runtime_path: PathBuf,
    runtime: Table,
    /// A warning each retired setting ([`RETIRED`]) a layer still had,
    /// with where: taken out (or moved) as the layers were read.
    retired: Vec<String>,
}

/// The provided file, read and parsed, its retired settings taken out:
/// the first half of [`Layers`], made apart from the runtime layer so a
/// reload parses it, and follows its `.include`s, before it takes the
/// settings' writing lock ([`Layers::reread_provided`]).
pub struct Provided {
    file: Option<(PathBuf, Table)>,
    locked: bool,
    retired: Vec<String>,
}

impl Provided {
    /// `file`, the provided file's path and text, parsed; none without it.
    fn parse(file: Option<(&Path, &str)>) -> Result<Self, ConfigError> {
        let mut retired = Vec::new();
        let (file, locked) = match file {
            None => (None, false),
            Some((path, text)) => {
                let (mut table, locked) = layer(text, path, true)?;
                strip_retired(&mut table, "config file", &mut retired);
                upgrade_values(&mut table, "config file", &mut retired);
                (Some((path.to_owned(), table)), locked.unwrap_or(false))
            }
        };
        Ok(Self {
            file,
            locked,
            retired,
        })
    }

    /// The layers of this file and of the runtime layer read again from
    /// `runtime_path`, read and parsed on the blocking pool. A reload
    /// calls it under the settings' writing lock, so the runtime layer is
    /// the one the last change wrote.
    pub async fn with_runtime_reread(self, runtime_path: PathBuf) -> Result<Layers, ConfigError> {
        crate::files::run_blocking(move || {
            let runtime = read_runtime_at(&runtime_path)?;
            self.with_runtime(runtime.as_deref(), runtime_path)
        })
        .await
    }

    /// The layers of this file and of `runtime`, the runtime layer's
    /// text, kept at `runtime_path`.
    fn with_runtime(
        self,
        runtime: Option<&str>,
        runtime_path: PathBuf,
    ) -> Result<Layers, ConfigError> {
        let Self {
            file,
            locked,
            mut retired,
        } = self;
        let defaults = tree::parse(DEFAULTS).expect("the built-in defaults parse");
        let mut runtime = match runtime {
            None => Table::new(),
            Some(text) => {
                let (table, locked) = layer(text, &runtime_path, false)?;
                if locked.is_some() {
                    return Err(ConfigError::File {
                        path: runtime_path,
                        source: Box::new(ConfigError::Invalid {
                            key: "locked",
                            message: "only the provided config file can lock settings".into(),
                        }),
                    });
                }
                table
            }
        };
        strip_retired(&mut runtime, "runtime settings", &mut retired);
        upgrade_values(&mut runtime, "runtime settings", &mut retired);
        Ok(Layers {
            defaults,
            file,
            locked,
            runtime_path,
            runtime,
            retired,
        })
    }
}

/// The values a layer sets are not shown: the provided file may hold a
/// secret inline (an OIDC client secret). Where each layer is, and what
/// the reading said, are.
impl std::fmt::Debug for Provided {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provided")
            .field("file", &self.file.as_ref().map(|(path, _)| path))
            .field("locked", &self.locked)
            .field("retired", &self.retired)
            .finish_non_exhaustive()
    }
}

/// As [`Provided`]'s: no layer's values, which may hold a secret.
impl std::fmt::Debug for Layers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Layers")
            .field("file", &self.file_path())
            .field("locked", &self.locked)
            .field("runtime_path", &self.runtime_path)
            .field("retired", &self.retired)
            .finish_non_exhaustive()
    }
}

/// What became of a setting the server no longer reads under its name.
#[derive(Debug, Clone, Copy)]
pub enum Retired {
    /// Read as this setting now: its value moves there, unless the same
    /// layer sets that too.
    Renamed(&'static str),
    /// No longer read at all, and why.
    Dropped(&'static str),
}

/// Settings retired, taken out of every layer as it is read: never
/// expanded (an `${SF_ENV_…}` whose variable is gone must not stop the
/// server), never shown, and gone from the runtime layer the next time it
/// is written. The server warns of each at start.
// compat(PX-02): the opensubtitles keys were settings in 0.12.0's
// prereleases only; Fulcrum's runtime layer has them. Drop those entries
// once no runtime layer from those prereleases is left.
// compat(PGPU-05): transcode.hardware and vaapi_device were released
// settings (0.x), deprecated for transcode.gpus and dropped in 0.12.0.
// Keep them here while layers written before 0.12.0 may be read.
pub const RETIRED: [(&str, Retired); 4] = [
    (
        "opensubtitles.api_key",
        Retired::Dropped("the built-in key is used"),
    ),
    (
        "opensubtitles.daily_limit_per_user",
        Retired::Renamed("subtitles.daily_limit_per_user"),
    ),
    ("transcode.hardware", Retired::Dropped("use transcode.gpus")),
    (
        "transcode.vaapi_device",
        Retired::Dropped("use transcode.gpus"),
    ),
];

/// compat(0.18): `subtitles.ocr` was a switch before its three modes:
/// `true` is read as `always` and `false` as `never`, and rewritten so in
/// the runtime layer the next time it is written, with a hint each.
fn upgrade_values(table: &mut Table, place: &str, notes: &mut Vec<String>) {
    const KEY: &str = "subtitles.ocr";
    let Some(Value::Bool(on)) = tree::get(table, KEY).cloned() else {
        return;
    };
    let mode = if on { "always" } else { "never" };
    tree::set(table, KEY, Value::String(mode.into()));
    notes.push(format!(
        "{KEY} = {on} is read as \"{mode}\"; write \"always\", \"if_not_supported\" or \"never\" ({place})"
    ));
}

/// Take [`RETIRED`] settings out of `table`, the layer `place` names,
/// moving a renamed one's value to its new key; a warning each in
/// `notes`.
fn strip_retired(table: &mut Table, place: &str, notes: &mut Vec<String>) {
    for (key, retired) in RETIRED {
        let Some(value) = tree::get(table, key).cloned() else {
            continue;
        };
        tree::remove(table, key);
        notes.push(match retired {
            Retired::Dropped(why) => format!("{key} is no longer read; {why} ({place})"),
            Retired::Renamed(new) if tree::get(table, new).is_some() => {
                format!("{key} is no longer read; {new} is set beside it ({place})")
            }
            Retired::Renamed(new) => {
                tree::set(table, new, value);
                format!("{key} is now {new} ({place})")
            }
        });
    }
}

/// Why a setting could not be changed.
#[derive(Debug, thiserror::Error)]
pub enum SettingError {
    #[error("there is no setting {0}")]
    Unknown(String),
    /// A client secret for the runtime layer that is the secret itself,
    /// not `${SF_ENV_…}` (PX-22): runtime.ucl is plain text, shown by
    /// `config show` and copied with the state directory.
    #[error(
        "auth.oidc: {provider:?}'s client_secret must be an environment variable, \
         ${{SF_ENV_<NAME>}}; paste the secret itself as the provider's client secret \
         instead (kept apart from the settings)"
    )]
    PlainSecret { provider: String },
    /// OpenSubtitles' key or password, or SubDL's key, for the runtime
    /// layer that is the secret itself (PX-02), as
    /// [`SettingError::PlainSecret`].
    #[error(
        "{key} must be an environment variable, ${{SF_ENV_<NAME>}}: the runtime settings \
         are plain text, shown by config show and copied with the state directory"
    )]
    PlainKey { key: &'static str },
    /// The provided file sets it, and is locked.
    #[error("{key} is set by the server's config file ({path}), which is locked")]
    Locked { key: String, path: PathBuf },
    /// The value is one the server would refuse to load: the same message
    /// a file with it gives.
    #[error("{0}")]
    Invalid(ConfigError),
}

/// Where one setting's value comes from, for `config show` and the admin
/// UI.
#[derive(Debug, Clone, PartialEq)]
pub struct Origin {
    /// `None` when no layer sets it.
    pub layer: Option<Layer>,
    pub locked: bool,
    /// What the provided file says, when the runtime layer overrides it.
    pub overrides: Option<Value>,
}

/// `upper` over `lower`, key by key: objects are merged, anything else is
/// replaced whole. So is an object that is one setting (`network.wan`, the
/// OTLP headers): its keys are its value, not settings of their own.
fn merge(lower: &mut Table, upper: &Table) {
    merge_at(lower, upper, "");
}

fn merge_at(lower: &mut Table, upper: &Table, prefix: &str) {
    for (key, value) in upper {
        let path = tree::join(prefix, key);
        match (lower.get_mut(key), value) {
            (Some(Value::Object(below)), Value::Object(above))
                if settings::setting(&path).is_none() =>
            {
                merge_at(below, above, &path)
            }
            _ => {
                lower.insert(key.clone(), value.clone());
            }
        }
    }
}

/// `network.wan.host_ipv6`, gone: iroh tells devices the host's IPv6
/// addresses itself, so it added nothing, and turning it off did not stop
/// IPv6 either.
const HOST_IPV6: &str = "network.wan.host_ipv6";

fn host_ipv6_is_gone() -> ConfigError {
    ConfigError::Invalid {
        key: HOST_IPV6,
        message: "is gone: iroh advertises the host's IPv6 addresses itself; network.ipv6 = \
                  false turns IPv6 off"
            .into(),
    }
}

/// `optimized.enabled`, 0.13's switch, renamed `optimized.binge_ahead` in
/// 0.14.0 with no alias (the user's decision, 2026-10-20): it turned
/// playback from copies on too, which is now always on, so reading it as
/// the new key would change what an admin set.
const OPTIMIZED_ENABLED: &str = "optimized.enabled";

/// `secrets` (RFC-013's `secrets.sealing`): read from the provided file
/// only. The runtime layer is the server user's file, and the seal unit
/// runs as root: that user must not choose how root keeps the key.
const FILE_ONLY: &str = "secrets";

/// A layer's document as a table: `schema` checked and taken out, and the
/// keys only the provided file may have refused anywhere else. A gone key
/// in the provided file (`written_by_hand`) is refused; in the runtime
/// layer, which the server wrote itself, it is dropped with a warning, so
/// a server whose web UI saved it still starts.
fn layer(
    text: &str,
    path: &Path,
    written_by_hand: bool,
) -> Result<(Table, Option<bool>), ConfigError> {
    let in_file = |source: ConfigError| ConfigError::File {
        path: path.to_owned(),
        source: Box::new(source),
    };
    // The provided file may include others; the runtime layer, which
    // the server writes, follows no macro.
    let parsed = if written_by_hand {
        tree::parse(text)
    } else {
        tree::parse_without_macros(text)
    };
    let mut table = parsed.map_err(|e| in_file(ConfigError::Ucl(e)))?;
    if let Some(Value::String(dir)) = table.get("state_dir") {
        return Err(ConfigError::StateDirKey {
            path: path.to_owned(),
            value: dir.clone(),
        });
    }
    if tree::get(&table, "admin.allow_remote").is_some() {
        return Err(in_file(ConfigError::Invalid {
            key: "admin.allow_remote",
            message: "is gone: the admin listener takes any address now (P3-10); remove it".into(),
        }));
    }
    if tree::get(&table, OPTIMIZED_ENABLED).is_some() {
        return Err(in_file(ConfigError::Invalid {
            key: OPTIMIZED_ENABLED,
            message: "is now optimized.binge_ahead, and only turns binge-ahead on: playback \
                      always plays from the copies there are. Rename it, or remove it"
                .into(),
        }));
    }
    if tree::get(&table, HOST_IPV6).is_some() {
        if written_by_hand {
            return Err(in_file(host_ipv6_is_gone()));
        }
        tree::remove(&mut table, HOST_IPV6);
        tracing::warn!(
            path = %path.display(),
            "{}; dropped from the runtime layer",
            host_ipv6_is_gone()
        );
    }
    if !written_by_hand && table.remove(FILE_ONLY).is_some() {
        tracing::warn!(
            path = %path.display(),
            "{FILE_ONLY} is read from the provided config file only; dropped from the runtime layer"
        );
    }
    match table.remove("schema") {
        None => {}
        Some(Value::String(s)) if s == ServerConfig::SCHEMA => {}
        Some(other) => {
            return Err(in_file(ConfigError::SchemaMismatch {
                expected: ServerConfig::SCHEMA,
                found: match other {
                    Value::String(s) => s,
                    other => other.to_ucl(),
                },
            }));
        }
    }
    let locked = match table.remove("locked") {
        None => None,
        Some(Value::Bool(locked)) => Some(locked),
        Some(other) => {
            return Err(in_file(ConfigError::Invalid {
                key: "locked",
                message: format!("{} is not true or false", other.to_ucl()),
            }));
        }
    };
    Ok((table, locked))
}

#[expect(
    clippy::disallowed_methods,
    reason = "called only on blocking threads: inside spawn_blocking (reread_provided), or by read_provided and provided_sealing, which block by design"
)]
fn read_file(path: &Path) -> Result<String, ConfigError> {
    std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_owned(),
        source,
    })
}

/// The runtime layer at `path`, `None` if there is none yet. Read as
/// every private file is ([`crate::files::read_private`]), so a FIFO put
/// in its place does not hang a command for ever.
#[expect(
    clippy::disallowed_methods,
    reason = "called only on blocking threads: inside spawn_blocking (with_runtime_reread), or by read_runtime, which blocks by design"
)]
fn read_runtime_at(path: &Path) -> Result<Option<String>, ConfigError> {
    let read = crate::files::read_private(path, None).and_then(|bytes| {
        bytes
            .map(|bytes| {
                String::from_utf8(bytes.to_vec())
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            })
            .transpose()
    });
    read.map_err(|source| ConfigError::Read {
        path: path.to_owned(),
        source,
    })
}

impl Layers {
    /// The provided file at `locations`, if there is one, and its text:
    /// read by whoever runs the command, root included (it is root's
    /// file, or the operator's).
    pub fn read_provided(locations: &Locations) -> Result<Option<(PathBuf, String)>, ConfigError> {
        locations
            .config
            .as_deref()
            .map(|path| read_file(path).map(|text| (path.to_owned(), text)))
            .transpose()
    }

    /// `secrets.sealing` as the provided file at `locations` says it, and
    /// nothing else of it read: what `secrets seal` runs on, in a unit of
    /// its own that has none of the server's environment, so a setting
    /// that names `${SF_ENV_…}` the server alone is given stops nothing.
    /// No file, or no such key, is the default.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn provided_sealing(locations: &Locations) -> Result<crate::sealing::Sealing, ConfigError> {
        let Some((path, text)) = Self::read_provided(locations)? else {
            return super::SecretsConfig::default().sealing();
        };
        let in_file = |source: ConfigError| ConfigError::File {
            path: path.clone(),
            source: Box::new(source),
        };
        let table = tree::parse(&text).map_err(|e| in_file(ConfigError::Ucl(e)))?;
        let sealing = match tree::get(&table, "secrets.sealing") {
            None => None,
            Some(value) => {
                let mut alone = Table::new();
                tree::set(&mut alone, "secrets.sealing", value.clone());
                let expanded = tree::expand_env(&alone, &|name| std::env::var(name).ok())
                    .map_err(|(key, var)| in_file(ConfigError::EnvUnset { key, var }))?;
                match tree::get(&expanded, "secrets.sealing") {
                    Some(Value::String(text)) => Some(text.clone()),
                    _ => {
                        return Err(in_file(ConfigError::Invalid {
                            key: "secrets.sealing",
                            message: "must be a string".into(),
                        }));
                    }
                }
            }
        };
        super::SecretsConfig { sealing }.sealing().map_err(in_file)
    }

    /// The runtime layer in `state_dir`, `None` if there is none yet: the
    /// server user's file, which a caller run as root reads as that user.
    pub fn read_runtime(state_dir: &Path) -> Result<Option<String>, ConfigError> {
        read_runtime_at(&state_dir.join(RUNTIME_FILE))
    }

    /// Read the layers at `locations`, as whoever runs this: never
    /// changes ids. A missing runtime layer is an empty one: the server
    /// has not changed anything yet.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn load(locations: &Locations) -> Result<Self, ConfigError> {
        Self::from_parts(
            Self::read_provided(locations)?,
            Self::read_runtime(&locations.state_dir)?,
            &locations.state_dir,
        )
    }

    /// The layers from what was read: the provided file
    /// ([`Self::read_provided`]) and the runtime layer of `state_dir`
    /// ([`Self::read_runtime`]), which a caller reads as it must.
    pub fn from_parts(
        file: Option<(PathBuf, String)>,
        runtime: Option<String>,
        state_dir: &Path,
    ) -> Result<Self, ConfigError> {
        Self::from_texts(
            file.as_ref().map(|(p, t)| (p.as_path(), t.as_str())),
            runtime.as_deref(),
            state_dir.join(RUNTIME_FILE),
        )
    }

    /// The provided file read again where it was (PX-33), and parsed, on
    /// the blocking pool: what a reload reads before it takes the
    /// settings' writing lock, as its `.include`s may be on a slow mount.
    /// [`Provided::with_runtime_reread`] makes the layers of it.
    pub async fn reread_provided(&self) -> Result<Provided, ConfigError> {
        let file = self.file_path().map(Path::to_owned);
        crate::files::run_blocking(move || {
            let text = file
                .map(|path| read_file(&path).map(|text| (path, text)))
                .transpose()?;
            Provided::parse(text.as_ref().map(|(p, t)| (p.as_path(), t.as_str())))
        })
        .await
    }

    /// The layers from their texts: the provided file and where it is,
    /// and the runtime layer, which is kept at `runtime_path`.
    pub fn from_texts(
        file: Option<(&Path, &str)>,
        runtime: Option<&str>,
        runtime_path: PathBuf,
    ) -> Result<Self, ConfigError> {
        Provided::parse(file)?.with_runtime(runtime, runtime_path)
    }

    /// The provided file, if there is one.
    pub fn file_path(&self) -> Option<&Path> {
        self.file.as_ref().map(|(p, _)| p.as_path())
    }

    pub fn runtime_path(&self) -> &Path {
        &self.runtime_path
    }

    fn file(&self) -> Option<&Table> {
        self.file.as_ref().map(|(_, t)| t)
    }

    /// Whether the provided file sets `key` and locks it.
    pub fn is_locked(&self, key: &str) -> bool {
        self.locked && self.file().is_some_and(|f| tree::get(f, key).is_some())
    }

    /// The runtime layer as it would be used: without what a locked file
    /// sets, which wins.
    fn runtime_in_effect(&self) -> Table {
        let mut runtime = self.runtime.clone();
        for (key, _) in tree::leaves(&self.runtime) {
            if self.is_locked(&key) {
                tree::remove(&mut runtime, &key);
            }
        }
        runtime
    }

    /// Runtime-layer keys that a locked file overrides; the server warns
    /// about them at start.
    pub fn shadowed(&self) -> Vec<String> {
        tree::leaves(&self.runtime)
            .into_iter()
            .map(|(k, _)| k)
            .filter(|k| self.is_locked(k))
            .collect()
    }

    /// `key`'s built-in default, if it has one.
    pub fn default_of(&self, key: &str) -> Option<&Value> {
        tree::get(&self.defaults, key)
    }

    /// Every layer merged: runtime over the file over the defaults.
    pub fn merged(&self) -> Table {
        let mut merged = self.defaults.clone();
        if let Some(file) = self.file() {
            merge(&mut merged, file);
        }
        merge(&mut merged, &self.runtime_in_effect());
        merged
    }

    /// Where `key`'s value comes from.
    pub fn origin(&self, key: &str) -> Origin {
        let in_file = self.file().and_then(|f| tree::get(f, key));
        if self.is_locked(key) {
            return Origin {
                layer: Some(Layer::File),
                locked: true,
                overrides: None,
            };
        }
        if tree::get(&self.runtime, key).is_some() {
            return Origin {
                layer: Some(Layer::Runtime),
                locked: false,
                overrides: in_file.cloned(),
            };
        }
        let layer = if in_file.is_some() {
            Some(Layer::File)
        } else if tree::get(&self.defaults, key).is_some() {
            Some(Layer::Default)
        } else {
            None
        };
        Origin {
            layer,
            locked: false,
            overrides: None,
        }
    }

    /// The merged settings, typed and checked. A mistake is put on the
    /// provided file if the file with the defaults has it, else on the
    /// runtime layer.
    pub fn config(&self) -> Result<ServerConfig, ConfigError> {
        // A runtime layer from before 0.21.2 may name a variable where
        // none is taken now: the server does not start on it, and says
        // which key, rather than send the variable out.
        if let Some(key) = refused_env_reference(&self.runtime_in_effect()) {
            return Err(ConfigError::File {
                path: self.runtime_path.clone(),
                source: Box::new(ConfigError::EnvReference { key }),
            });
        }
        if let Some((path, file)) = &self.file {
            let mut alone = self.defaults.clone();
            merge(&mut alone, file);
            ServerConfig::from_table(&alone).map_err(|source| ConfigError::File {
                path: path.clone(),
                source: Box::new(source),
            })?;
        }
        ServerConfig::from_table(&self.merged()).map_err(|source| ConfigError::File {
            path: self.runtime_path.clone(),
            source: Box::new(source),
        })
    }

    /// The layers with `key` set to `value` in the runtime layer, checked
    /// as a file is at start.
    pub fn with_set(&self, key: &str, value: Value) -> Result<Self, SettingError> {
        self.changeable(key)?;
        refuse_raised(key, &value)?;
        let mut changed = self.clone();
        tree::set(&mut changed.runtime, key, value);
        changed.check()?;
        Ok(changed)
    }

    /// The layers without `key` in the runtime layer: the file's value or
    /// the default applies again.
    pub fn with_unset(&self, key: &str) -> Result<Self, SettingError> {
        self.changeable(key)?;
        let mut changed = self.clone();
        tree::remove(&mut changed.runtime, key);
        changed.check()?;
        Ok(changed)
    }

    /// The layers with each of `keys` set (or, with `None`, unset) in the
    /// runtime layer, checked once all are: one admin action that changes
    /// several keys may pass through a state that would not load, such as
    /// the first Plex server's address gone before its name (P3-18).
    pub fn with_changes(&self, keys: Vec<(&str, Option<Value>)>) -> Result<Self, SettingError> {
        let mut changed = self.clone();
        for (key, value) in keys {
            self.changeable(key)?;
            if let Some(value) = &value {
                refuse_raised(key, value)?;
            }
            match value {
                Some(value) => tree::set(&mut changed.runtime, key, value),
                None => {
                    tree::remove(&mut changed.runtime, key);
                }
            }
        }
        changed.check()?;
        Ok(changed)
    }

    /// Whether the provided file sets `key`, locked or not.
    pub fn file_sets(&self, key: &str) -> bool {
        self.file().is_some_and(|f| tree::get(f, key).is_some())
    }

    /// Whether the runtime layer may hold `key`: a setting that is no
    /// secret and that a locked file does not set.
    fn changeable(&self, key: &str) -> Result<(), SettingError> {
        match settings::setting(key) {
            Some(s) if !s.secret => {}
            _ => return Err(SettingError::Unknown(key.to_owned())),
        }
        if self.is_locked(key) {
            return Err(SettingError::Locked {
                key: key.to_owned(),
                path: self.file_path().map(Path::to_owned).unwrap_or_default(),
            });
        }
        Ok(())
    }

    /// The merged settings checked, with a mistake as the file would have
    /// it without naming the file.
    fn check(&self) -> Result<ServerConfig, SettingError> {
        if let Some(provider) = plain_client_secret(&self.runtime) {
            return Err(SettingError::PlainSecret { provider });
        }
        for key in [settings::OPENSUBTITLES_PASSWORD, settings::SUBDL_API_KEY] {
            if let Some(Value::String(s)) = tree::get(&self.runtime, key)
                && !tree::is_env_reference(s)
            {
                return Err(SettingError::PlainKey { key });
            }
        }
        // As at start: what a locked file shadows is not in effect, and
        // the admin cannot unset a locked key to clear it.
        if let Some(key) = refused_env_reference(&self.runtime_in_effect()) {
            return Err(SettingError::Invalid(ConfigError::EnvReference { key }));
        }
        let config = ServerConfig::from_table(&self.merged()).map_err(SettingError::Invalid)?;
        // The runtime layer sits in the state directory: a pool that is
        // that directory, or holds it, would stop the next start.
        if let Some(state_dir) = self.runtime_path.parent() {
            config
                .optimized
                .place(state_dir)
                .map_err(SettingError::Invalid)?;
        }
        Ok(config)
    }

    /// The layers with the wizard's progress in the runtime layer: not a
    /// setting, so neither the settings list nor a lock applies.
    pub fn with_setup(&self, done: &[String], finished: bool) -> Self {
        let mut changed = self.clone();
        let done = Value::Array(done.iter().cloned().map(Value::String).collect());
        tree::set(&mut changed.runtime, "setup.done", done);
        tree::set(
            &mut changed.runtime,
            "setup.finished",
            Value::Bool(finished),
        );
        changed
    }

    /// The wizard's progress: the steps confirmed, and whether it is over.
    /// A server set up before the wizard existed (Plex in its file, nothing
    /// written by a wizard) counts as set up.
    pub fn setup(&self) -> (Vec<String>, bool) {
        let done = match tree::get(&self.runtime, "setup.done") {
            Some(Value::Array(steps)) => steps
                .iter()
                .filter_map(|s| match s {
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let finished = match tree::get(&self.runtime, "setup") {
            Some(_) => tree::get(&self.runtime, "setup.finished") == Some(&Value::Bool(true)),
            None => self
                .file()
                .is_some_and(|f| tree::get(f, "plex.url").is_some()),
        };
        (done, finished)
    }

    /// Whether the Plex token may be set at run time: not when a locked
    /// file names a token file.
    pub fn plex_token_changeable(&self) -> Result<(), SettingError> {
        self.server_token_changeable(FIRST_PLEX_SERVER)
    }

    /// Whether the token of Plex server `server` may be set at run time:
    /// not when a locked file says where it is (the first server's
    /// `token_file`, or the other servers' list).
    pub fn server_token_changeable(&self, server: &str) -> Result<(), SettingError> {
        let (key, locked_by) = if server == FIRST_PLEX_SERVER {
            (PLEX_TOKEN.to_owned(), "plex.token_file")
        } else {
            (format!("the token of Plex server {server}"), "plex.servers")
        };
        if self.is_locked(locked_by) {
            return Err(SettingError::Locked {
                key,
                path: self.file_path().map(Path::to_owned).unwrap_or_default(),
            });
        }
        Ok(())
    }

    /// The Plex token: the one set at run time (a secret) unless a locked
    /// file names a token file, else `plex.token_file`'s.
    pub async fn plex_token(
        &self,
        plex: &PlexConfig,
        secrets: &Secrets,
    ) -> Result<Option<String>, ConfigError> {
        let first = plex
            .all_servers()
            .into_iter()
            .next()
            .expect("the first server is always there");
        self.server_token(&first, secrets).await
    }

    /// A Plex server's token, as [`Self::plex_token`] is the first one's.
    /// The secret, then the token file, are read on the blocking pool.
    pub async fn server_token(
        &self,
        server: &PlexServerConfig,
        secrets: &Secrets,
    ) -> Result<Option<String>, ConfigError> {
        let changeable = self.server_token_changeable(&server.id).is_ok();
        let (server, secrets) = (server.clone(), secrets.clone());
        crate::files::run_blocking(move || {
            Self::server_token_blocking(changeable, &server, &secrets)
        })
        .await
    }

    /// [`Layers::server_token`] on this thread, `changeable` whether the
    /// runtime secret may stand in for the file's.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (server_token)"
    )]
    fn server_token_blocking(
        changeable: bool,
        server: &PlexServerConfig,
        secrets: &Secrets,
    ) -> Result<Option<String>, ConfigError> {
        if changeable {
            let name = plex_token_secret(&server.id);
            let secret = secrets
                .get_blocking(&name)
                .map_err(|source| ConfigError::Token {
                    path: secrets.path(&name),
                    source,
                })?;
            if secret.is_some() {
                return Ok(secret);
            }
        }
        server.token()
    }

    /// Write the runtime layer: a new file (0600) that replaces the old
    /// one whole, so a crash leaves one or the other.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn write_runtime(&self) -> std::io::Result<()> {
        let dir = self.runtime_path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let partial = dir.join(format!(".{RUNTIME_FILE}.new"));
        let mut text = String::from(
            "# Written by spoolframe-server when settings are changed in the web UI\n\
             # or with `spoolframe-server config set`. Do not edit: the server\n\
             # rewrites it whole. `spoolframe-server config show` shows every\n\
             # setting and where it comes from.\n",
        );
        let _ = writeln!(text, "schema = {:?};", ServerConfig::SCHEMA);
        text.push_str(&tree::to_document(&self.runtime));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&partial)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&partial, &self.runtime_path)
    }

    /// A line each retired setting ([`RETIRED`]) a layer had, with
    /// where; the server warns of each at start.
    pub fn retired(&self) -> &[String] {
        &self.retired
    }

    /// `config show`: every setting, its value and where it comes from.
    /// Secrets only as set or not set.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn show(&self, secrets: &Secrets) -> String {
        let merged = self.merged();
        let mut out = String::from("# Built-in defaults");
        if let Some(path) = self.file_path() {
            let lock = if self.locked { " (locked)" } else { "" };
            let _ = write!(out, ", {}{lock}", path.display());
        }
        let _ = writeln!(out, ", {}", self.runtime_path.display());
        for setting in SETTINGS {
            let origin = self.origin(setting.key);
            let (value, origin) = if setting.secret {
                let set = secrets.is_set_blocking(PLEX_TOKEN_SECRET);
                let value = if set { "(set)" } else { "(not set)" };
                let origin = match (set, self.plex_token_changeable()) {
                    (true, Ok(())) => format!(
                        "runtime secret, {}",
                        secrets.path(PLEX_TOKEN_SECRET).display()
                    ),
                    (true, Err(_)) => {
                        "runtime secret, unused: the locked config file names plex.token_file"
                            .into()
                    }
                    (false, _) => "not set".into(),
                };
                (value.to_owned(), origin)
            } else if setting.write_only {
                let value = match tree::get(&merged, setting.key) {
                    Some(_) => "(set)",
                    None => "(not set)",
                };
                // What it overrides is as secret as it is.
                let origin = Origin {
                    overrides: origin.overrides.map(|_| Value::String("(set)".to_owned())),
                    ..origin
                };
                (value.to_owned(), describe(&origin))
            } else {
                let value = tree::get(&merged, setting.key).map_or_else(
                    || "(not set)".to_owned(),
                    |v| printed(setting.key, v).to_ucl(),
                );
                let origin = Origin {
                    overrides: origin.overrides.map(|v| printed(setting.key, &v)),
                    ..origin
                };
                (value, describe(&origin))
            };
            let _ = writeln!(out, "{} = {value};  # {origin}", setting.key);
        }
        out
    }
}

/// The first key of runtime layer `runtime` that names an `SF_ENV_`
/// variable where only a credential may.
fn refused_env_reference(runtime: &Table) -> Option<String> {
    tree::env_references(runtime)
        .into_iter()
        .find(|key| !takes_env_reference(key))
}

/// Whether runtime setting `key` (dotted, down to an OIDC provider's
/// member or an OTLP header) may name an `SF_ENV_` variable: the
/// credentials, as the defaults and the web UI's fields have them, and
/// nothing whose value is sent or shown anywhere.
fn takes_env_reference(key: &str) -> bool {
    key == "auth.oidc.client_secret"
        || key == "opensubtitles.username"
        || key == settings::OPENSUBTITLES_PASSWORD
        || key == settings::SUBDL_API_KEY
        || key.starts_with("telemetry.otlp.headers.")
}

/// Where a value comes from, in words.
fn describe(origin: &Origin) -> String {
    match (origin.layer, &origin.overrides) {
        (None, _) => "not set".into(),
        (Some(Layer::Default), _) => "default".into(),
        (Some(Layer::File), _) if origin.locked => "config file, locked".into(),
        (Some(Layer::File), _) => "config file".into(),
        (Some(Layer::Runtime), None) => "runtime".into(),
        (Some(Layer::Runtime), Some(file)) => {
            format!("runtime, over the config file's {}", file.to_ucl())
        }
    }
}

/// What a provider's literal client secret is shown as, in `config show`
/// and the settings API: a provided file may hold one, and it is never
/// shown. The runtime layer refuses it back, as any literal.
pub const HIDDEN_SECRET: &str = "(hidden)";

/// `value` as shown for setting `key`: `auth.oidc` with each client
/// secret that is not a `${SF_ENV_…}` reference hidden, at any depth:
/// a file may hold the providers as a list or as an object keyed by name.
pub fn shown(key: &str, value: &Value) -> Value {
    if key != "auth.oidc" {
        return value.clone();
    }
    let mut value = value.clone();
    hide_client_secrets(&mut value);
    value
}

/// `value` as printed for setting `key`, to a log or `config show`:
/// [`shown`], and the OTLP endpoint without the credentials it may carry
/// (`https://user:token@host`). The settings API hands an admin the
/// endpoint whole, as they need it to edit it; nothing printed does.
pub fn printed(key: &str, value: &Value) -> Value {
    match value {
        Value::String(endpoint) if key == "telemetry.otlp.endpoint" => {
            Value::String(crate::telemetry::redacted_endpoint(endpoint).into_owned())
        }
        _ => shown(key, value),
    }
}

fn hide_client_secrets(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(hide_client_secrets),
        Value::Object(members) => {
            for (name, member) in members.iter_mut() {
                if name == "client_secret" {
                    if !matches!(member, Value::String(s) if tree::is_env_reference(s)) {
                        *member = Value::String(HIDDEN_SECRET.to_owned());
                    }
                } else {
                    hide_client_secrets(member);
                }
            }
        }
        _ => {}
    }
}

/// The name of a provider in `table`'s `auth.oidc` whose `client_secret`
/// is not a `${SF_ENV_…}` reference, if any.
pub fn plain_client_secret(table: &Table) -> Option<String> {
    let Some(Value::Array(providers)) = tree::get(table, "auth.oidc") else {
        return None;
    };
    providers.iter().find_map(|p| match p {
        Value::Object(p) => match p.get("client_secret") {
            Some(Value::String(s)) if tree::is_env_reference(s) => None,
            Some(_) => Some(match p.get("name") {
                Some(Value::String(name)) => name.clone(),
                _ => String::new(),
            }),
            None => None,
        },
        _ => None,
    })
}

/// A change of a setting that the server, given it at start, raises to
/// its least with a warning (`previews.cache_mb`): refused as a change,
/// so that the admin sees the least at once, and a server set this way
/// before still starts.
fn refuse_raised(key: &str, value: &Value) -> Result<(), SettingError> {
    match (key, value) {
        ("previews.cache_mb", Value::Int(mb)) => {
            super::PreviewsConfig::check_cache_mb(*mb).map_err(SettingError::Invalid)
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn the_flag_wins_over_each_variable_in_turn() {
        let all = [
            ("SPOOLFRAME_STATE_DIR", "/from/spoolframe"),
            ("STATE_DIRECTORY", "/from/systemd:/second"),
            ("XDG_STATE_HOME", "/from/xdg"),
            ("HOME", "/home/me"),
            ("SPOOLFRAME_CONFIG", "/etc/env.ucl"),
        ];
        let dir = |flag: Option<&str>, vars: &[(&str, &str)], root: bool| {
            Locations::resolve(flag.map(PathBuf::from), None, env(vars), root)
                .unwrap()
                .state_dir
        };
        assert_eq!(dir(Some("/flag"), &all, false), PathBuf::from("/flag"));
        assert_eq!(dir(None, &all, false), PathBuf::from("/from/spoolframe"));
        assert_eq!(dir(None, &all[1..], false), PathBuf::from("/from/systemd"));
        assert_eq!(
            dir(None, &all[2..], true),
            PathBuf::from("/from/xdg/spoolframe")
        );
        assert_eq!(
            dir(None, &all[3..], true),
            PathBuf::from("/var/lib/spoolframe")
        );
        assert_eq!(
            dir(None, &all[3..], false),
            PathBuf::from("/home/me/.local/state/spoolframe")
        );
        // Empty is unset.
        assert_eq!(
            dir(
                None,
                &[("SPOOLFRAME_STATE_DIR", ""), ("STATE_DIRECTORY", "/s")],
                false
            ),
            PathBuf::from("/s")
        );
        assert!(matches!(
            Locations::resolve(None, None, env(&[]), false),
            Err(ConfigError::NoStateDir)
        ));
        // A relative one is the start directory's.
        assert_eq!(
            dir(Some(".dev-state"), &all, false),
            std::env::current_dir().unwrap().join(".dev-state")
        );

        let config = |flag: Option<&str>| {
            Locations::resolve(None, flag.map(PathBuf::from), env(&all), false)
                .unwrap()
                .config
        };
        assert_eq!(config(Some("/flag.ucl")), Some(PathBuf::from("/flag.ucl")));
        assert_eq!(config(None), Some(PathBuf::from("/etc/env.ucl")));
        let none = Locations::resolve(None, None, env(&all[..1]), false).unwrap();
        assert_eq!(none.config, None);
    }

    fn layers(file: Option<&str>, runtime: Option<&str>) -> Result<Layers, ConfigError> {
        Layers::from_texts(
            file.map(|t| (Path::new("/etc/spoolframe.ucl"), t)),
            runtime,
            PathBuf::from("/var/lib/spoolframe/runtime.ucl"),
        )
    }

    /// PGPU-05: `transcode.hardware` and `vaapi_device`, dropped in
    /// 0.12.0, no longer stop a layer from loading: each is a warning,
    /// not a setting, and gone once the runtime layer is written.
    #[test]
    fn the_old_gpu_settings_are_dropped_with_a_warning() {
        let dir =
            std::env::temp_dir().join(format!("spoolframe-pgpu05-old-gpu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime_path = dir.join(RUNTIME_FILE);
        let loaded = Layers::from_texts(
            Some((
                Path::new("/etc/spoolframe.ucl"),
                r#"transcode { hardware = ["nvenc", "vaapi"]; vaapi_device = "/dev/dri/renderD129"; }"#,
            )),
            Some(
                r#"schema = "spoolframe.server.v1";
                   transcode { hardware = "none"; vaapi_device = "/dev/dri/renderD128"; max_jobs = 3; }"#,
            ),
            runtime_path.clone(),
        )
        .unwrap();
        let config = loaded.config().unwrap();
        assert_eq!(config.transcode.max_jobs, Some(3));
        assert_eq!(
            config.transcode.gpus().unwrap(),
            ServerConfig::parse(&format!("schema = {:?};", ServerConfig::SCHEMA))
                .unwrap()
                .transcode
                .gpus()
                .unwrap()
        );
        assert_eq!(
            loaded.retired(),
            [
                "transcode.hardware is no longer read; use transcode.gpus (config file)",
                "transcode.vaapi_device is no longer read; use transcode.gpus (config file)",
                "transcode.hardware is no longer read; use transcode.gpus (runtime settings)",
                "transcode.vaapi_device is no longer read; use transcode.gpus (runtime settings)",
            ]
        );
        assert!(matches!(
            loaded.with_set("transcode.hardware", Value::String("none".into())),
            Err(SettingError::Unknown(_))
        ));
        loaded.write_runtime().unwrap();
        let written = std::fs::read_to_string(&runtime_path).unwrap();
        assert!(!written.contains("hardware"), "{written}");
        assert!(!written.contains("vaapi_device"), "{written}");
        assert!(written.contains("max_jobs = 3"), "{written}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_defaults_alone_are_a_server_that_is_not_set_up() {
        let config = layers(None, None).unwrap().config().unwrap();
        assert!(config.plex.is_none());
        assert_eq!(config.server_name(), "Spoolframe");
    }

    #[test]
    fn the_defaults_document_says_what_the_code_does_without_it() {
        let documented = ServerConfig::parse(DEFAULTS).unwrap();
        let bare = ServerConfig::parse(&format!("schema = {:?};", ServerConfig::SCHEMA)).unwrap();
        let dir = Path::new("/s");
        assert_eq!(documented.server_name(), bare.server_name());
        assert_eq!(
            documented.network.endpoint_options().unwrap(),
            bare.network.endpoint_options().unwrap()
        );
        assert_eq!(
            documented.network.plex_discovery_port(),
            bare.network.plex_discovery_port()
        );
        assert_eq!(
            documented.admin.listen().unwrap(),
            bare.admin.listen().unwrap()
        );
        assert_eq!(documented.artwork.cache_bytes(), bare.artwork.cache_bytes());
        assert_eq!(
            documented.watch.rules().unwrap(),
            bare.watch.rules().unwrap()
        );
        assert_eq!(documented.media.ffmpeg(), bare.media.ffmpeg());
        assert_eq!(documented.media.ffprobe(), bare.media.ffprobe());
        assert_eq!(documented.media.tesseract(), bare.media.tesseract());
        assert_eq!(
            documented.media.sandbox().unwrap(),
            bare.media.sandbox().unwrap()
        );
        assert_eq!(
            documented.transcode.gpus().unwrap(),
            bare.transcode.gpus().unwrap()
        );
        assert_eq!(
            documented.transcode.limits(dir).unwrap(),
            bare.transcode.limits(dir).unwrap()
        );
        assert_eq!(
            documented.subtitles.ocr_settings(dir).unwrap(),
            bare.subtitles.ocr_settings(dir).unwrap()
        );
        assert_eq!(
            documented.previews.settings().unwrap(),
            bare.previews.settings().unwrap()
        );
        assert_eq!(
            documented.optimized.place(dir).unwrap(),
            bare.optimized.place(dir).unwrap()
        );
        assert_eq!(
            documented.optimized.binge_ahead(),
            bare.optimized.binge_ahead()
        );
        assert_eq!(
            documented.downloads.place(dir, dir).unwrap(),
            bare.downloads.place(dir, dir).unwrap()
        );
        assert_eq!(documented.admin.metrics(), bare.admin.metrics());
        assert_eq!(
            documented.logs.buffer_lines().unwrap(),
            bare.logs.buffer_lines().unwrap()
        );
        assert_eq!(
            documented.secrets.sealing().unwrap(),
            bare.secrets.sealing().unwrap()
        );
        assert_eq!(
            documented.telemetry.otlp.settings().unwrap(),
            bare.telemetry.otlp.settings().unwrap()
        );
        assert_eq!(
            documented.admin.metrics_from().unwrap(),
            bare.admin.metrics_from().unwrap()
        );
        assert_eq!(
            documented.auth.trust_idle().unwrap(),
            bare.auth.trust_idle().unwrap()
        );
        assert_eq!(
            documented.mcp.allowed_redirects().unwrap(),
            bare.mcp.allowed_redirects().unwrap()
        );
    }

    #[test]
    fn objects_merge_key_by_key_and_later_layers_win() {
        let layers = layers(
            Some(
                r#"
                name = "Nimble";
                plex { url = "http://nas:32400"; path_mapping [ { from = "/a"; to = "/b"; } ] }
                transcode { max_jobs = 4; }
                "#,
            ),
            Some(r#"name = "Den"; plex { path_mapping [ { from = "/a"; to = "/c"; } ] }"#),
        )
        .unwrap();
        let config = layers.config().unwrap();
        assert_eq!(config.server_name(), "Den");
        let plex = config.plex.unwrap();
        assert_eq!(plex.url, "http://nas:32400");
        assert_eq!(plex.path_mapping[0].to, PathBuf::from("/c"));
        // The file's, beside the defaults' other transcode keys.
        assert_eq!(config.transcode.max_jobs, Some(4));
        assert_eq!(config.transcode.read_ahead_secs, Some(60));

        assert_eq!(
            layers.origin("name"),
            Origin {
                layer: Some(Layer::Runtime),
                locked: false,
                overrides: Some(Value::String("Nimble".into())),
            }
        );
        assert_eq!(layers.origin("plex.url").layer, Some(Layer::File));
        assert_eq!(
            layers.origin("transcode.read_ahead_secs").layer,
            Some(Layer::Default)
        );
        assert_eq!(layers.origin("network.port").layer, None);
    }

    #[test]
    fn a_setting_that_is_a_table_is_replaced_whole() {
        // network.wan is one setting: the runtime's table is the whole of
        // it, not added to the file's, so a static address the web UI took
        // out stays out.
        let layers = layers(
            Some(
                r#"network { port = 7420; wan { static = ["203.0.114.7:7420"];
                   mapped_port { port = 7420; } } }"#,
            ),
            Some(r#"network { wan { static = ["198.51.101.7:7420"]; } }"#),
        )
        .unwrap();
        let config = layers.config().unwrap();
        let wan = config.network.wan.unwrap();
        assert_eq!(wan.statics, Some(vec!["198.51.101.7:7420".to_owned()]));
        assert!(wan.mapped_port.is_none());
        // The table's neighbours still merge key by key.
        assert_eq!(config.network.port, Some(7420));
        assert_eq!(
            tree::leaves(&layers.runtime)
                .into_iter()
                .map(|(k, _)| k)
                .collect::<Vec<_>>(),
            ["network.wan"]
        );
    }

    #[test]
    fn a_locked_file_wins_over_the_runtime_layer_and_refuses_changes_to_what_it_sets() {
        let layers = layers(
            Some(r#"locked = true; name = "Nimble"; plex { url = "http://nas:32400"; }"#),
            Some(r#"name = "Den"; transcode { max_jobs = 3; }"#),
        )
        .unwrap();
        let config = layers.config().unwrap();
        assert_eq!(config.server_name(), "Nimble");
        assert_eq!(config.transcode.max_jobs, Some(3));
        assert_eq!(layers.shadowed(), ["name"]);
        assert!(layers.origin("name").locked);
        assert!(!layers.origin("transcode.max_jobs").locked);

        let refused = layers
            .with_set("name", Value::String("Attic".into()))
            .unwrap_err();
        assert!(matches!(refused, SettingError::Locked { .. }), "{refused}");
        assert_eq!(
            refused.to_string(),
            "name is set by the server's config file (/etc/spoolframe.ucl), which is locked"
        );
        assert!(matches!(
            layers.with_unset("name"),
            Err(SettingError::Locked { .. })
        ));
        // What it leaves out stays editable.
        let changed = layers
            .with_set("plex.path_mapping", Value::Array(vec![]))
            .unwrap();
        assert!(changed.config().is_ok());
    }

    fn provider(secret: &str) -> Value {
        Value::from_json(&serde_json::json!([{
            "name": "Pocket ID", "issuer": "https://id.example.org",
            "client_id": "spoolframe", "client_secret": secret,
        }]))
        .unwrap()
    }

    #[test]
    fn the_runtime_layer_takes_a_client_secret_only_as_an_sf_env_reference() {
        let layers = layers(None, None).unwrap();
        let refused = layers
            .with_set("auth.oidc", provider("hunter2"))
            .unwrap_err();
        assert!(
            matches!(&refused, SettingError::PlainSecret { provider } if provider == "Pocket ID"),
            "{refused}"
        );
        // A reference is checked like any other value: this variable is
        // not set, so the change is refused naming it.
        let unset = layers
            .with_set("auth.oidc", provider("${SF_ENV_PX22_NEVER_SET}"))
            .unwrap_err();
        assert_eq!(
            unset.to_string(),
            "auth.oidc.client_secret names ${SF_ENV_PX22_NEVER_SET}, but the server has no \
             environment variable SF_ENV_PX22_NEVER_SET"
        );
    }

    /// A runtime setting names an environment variable only where a
    /// credential goes: elsewhere its value is sent out (the name in
    /// `Hello` and on mDNS), and with it the variable.
    #[test]
    fn the_runtime_layer_names_an_environment_variable_only_for_a_credential() {
        let layers = layers(None, None).unwrap();
        let refused = |key: &str, value: Value| match layers.with_set(key, value) {
            Err(SettingError::Invalid(ConfigError::EnvReference { key })) => Some(key),
            _ => None,
        };
        let s = |text: &str| Value::String(text.into());
        assert_eq!(
            refused("name", s("Media ${SF_ENV_SECRET}")).as_deref(),
            Some("name")
        );
        assert_eq!(
            refused("plex.url", s("http://${SF_ENV_HOST}:32400")).as_deref(),
            Some("plex.url")
        );
        let mut named = provider("${SF_ENV_OIDC_SECRET}");
        if let Value::Array(providers) = &mut named
            && let Some(Value::Object(p)) = providers.first_mut()
        {
            p.insert("client_id".into(), s("${SF_ENV_SECRET}"));
        }
        assert_eq!(
            refused("auth.oidc", named).as_deref(),
            Some("auth.oidc.client_id")
        );
        // Where a credential goes, a reference is taken (and then checked
        // as any value: these variables are not set).
        for (key, value) in [
            ("auth.oidc", provider("${SF_ENV_OIDC_SECRET}")),
            ("opensubtitles.username", s("${SF_ENV_OS_USER}")),
            (settings::OPENSUBTITLES_PASSWORD, s("${SF_ENV_OS_PASSWORD}")),
            (settings::SUBDL_API_KEY, s("${SF_ENV_SUBDL_KEY}")),
            (
                "telemetry.otlp.headers",
                Value::from_json(&serde_json::json!({"authorization": "${SF_ENV_OTLP}"})).unwrap(),
            ),
        ] {
            assert_eq!(refused(key, value), None, "{key}");
        }
    }

    /// A runtime layer as the web UI wrote it before 0.21.2, the
    /// subtitle sites' secrets named as their fields say, still loads.
    #[test]
    fn a_runtime_layer_naming_the_subtitle_sites_secrets_still_loads() {
        let layers = layers(
            None,
            Some(
                r#"opensubtitles { username = "me"; password = "${SF_ENV_OPENSUBTITLES_PASSWORD}"; }
                   subdl { api_key = "${SF_ENV_SUBDL_KEY}"; }"#,
            ),
        )
        .unwrap();
        // The variables are not set here: the load gets as far as reading
        // them, past the check of where they are named.
        let unset = layers.config().unwrap_err().to_string();
        assert!(unset.contains("SF_ENV_OPENSUBTITLES_PASSWORD"), "{unset}");
        assert!(refused_env_reference(&layers.runtime).is_none());
    }

    /// One that names a variable elsewhere stops the start, naming the
    /// key and the file.
    #[test]
    fn a_runtime_layer_naming_a_variable_elsewhere_is_refused_at_start() {
        let layers = layers(None, Some(r#"name = "${SF_ENV_SECRET}";"#)).unwrap();
        let refused = layers.config().unwrap_err();
        let text = refused.to_string();
        assert!(
            text.contains("runtime.ucl") && text.contains("name cannot name"),
            "{text}"
        );
    }

    /// One a locked file shadows is not in effect: the server starts on
    /// it, and other settings can still be changed, as the admin cannot
    /// unset a locked key to clear it.
    #[test]
    fn a_shadowed_legacy_reference_does_not_block_other_changes() {
        let layers = layers(
            Some(r#"locked = true; name = "Nimble";"#),
            Some(r#"name = "${SF_ENV_SECRET}";"#),
        )
        .unwrap();
        assert!(layers.config().is_ok());
        let changed = layers.with_set("transcode.max_jobs", Value::Int(3));
        assert!(changed.is_ok(), "{:?}", changed.err());
    }

    /// The runtime layer is the server's own writing: a `.include` in it
    /// (a value that broke out of its quotes, or a hand edit) is not
    /// followed, so it cannot pull in a file the settings then show. The
    /// provided file, the operator's, still includes.
    #[tokio::test]
    async fn only_the_provided_file_includes_another() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-layers-include").await;
        let other = dir.as_ref().join("other.ucl");
        std::fs::write(&other, r#"name = "included";"#).unwrap();
        let include = format!(".include \"{}\"\n", other.display());
        let name = |layers: &Layers| tree::get(&layers.merged(), "name").cloned();
        let file = layers(Some(&include), None).unwrap();
        assert_eq!(name(&file), Some(Value::String("included".into())));
        // With macros off, the `.include` line is dropped: the layer
        // loads, empty, and the name stays the default.
        let runtime = layers(None, Some(&include)).unwrap();
        assert!(runtime.runtime.is_empty(), "{:?}", runtime.runtime);
        assert_eq!(name(&runtime), Some(Value::String("Spoolframe".into())));
    }

    /// PX-02: OpenSubtitles' password and SubDL's key, as an OIDC
    /// secret.
    #[test]
    fn the_runtime_layer_takes_a_subtitle_site_secret_only_as_an_sf_env_reference() {
        let layers = layers(None, None).unwrap();
        for key in [settings::OPENSUBTITLES_PASSWORD, settings::SUBDL_API_KEY] {
            let refused = layers
                .with_set(key, Value::String("hunter2".into()))
                .unwrap_err();
            assert!(
                matches!(refused, SettingError::PlainKey { key: refused } if refused == key),
                "{refused}"
            );
        }
        // A reference passes, and is checked as any value: this variable
        // is not set, so the change is refused naming it.
        let unset = layers
            .with_set(
                settings::SUBDL_API_KEY,
                Value::String("${SF_ENV_PX02_NEVER_SET}".into()),
            )
            .unwrap_err();
        assert!(
            unset.to_string().contains("SF_ENV_PX02_NEVER_SET"),
            "{unset}"
        );
        // Expanded, it is the key.
        let mut table = layers.merged();
        tree::set(
            &mut table,
            settings::SUBDL_API_KEY,
            Value::String("${SF_ENV_PX02_KEY}".into()),
        );
        let config = ServerConfig::from_table_with_env(&table, &|name| {
            (name == "SF_ENV_PX02_KEY").then(|| "abc".to_owned())
        })
        .unwrap();
        let Some(crate::subtitle_downloads::SiteSettings {
            kind: crate::subtitle_downloads::SiteKind::SubDl(account),
            ..
        }) = config.subdl.settings().unwrap()
        else {
            panic!("SubDL is on")
        };
        assert_eq!(account.api_key, "abc");
    }

    /// PX-02: a runtime layer (or file) from before the key was built in
    /// still loads, though its `opensubtitles.api_key` names a variable
    /// the server no longer has: the key is taken out unread, said once,
    /// not shown, not a setting, and gone once the layer is written.
    #[test]
    fn an_old_opensubtitles_key_is_ignored_and_dropped() {
        let dir =
            std::env::temp_dir().join(format!("spoolframe-px02-old-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime_path = dir.join(RUNTIME_FILE);
        let old = r#"schema = "spoolframe.server.v1";
            opensubtitles { api_key = "${SF_ENV_PX02_GONE}"; languages = ["de"]; }"#;
        let loaded = Layers::from_texts(
            Some((
                Path::new("/etc/spoolframe.ucl"),
                r#"opensubtitles { api_key = "literal"; }"#,
            )),
            Some(old),
            runtime_path.clone(),
        )
        .unwrap();
        let config = loaded.config().unwrap();
        assert_eq!(
            config.opensubtitles.languages.as_deref(),
            Some(&["de".to_owned()][..])
        );
        assert_eq!(
            loaded.retired(),
            [
                "opensubtitles.api_key is no longer read; the built-in key is used (config file)",
                "opensubtitles.api_key is no longer read; the built-in key is used (runtime settings)",
            ]
        );
        let shown = loaded.show(&Secrets::new(&dir));
        assert!(
            !shown.contains("opensubtitles.api_key") && !shown.contains("literal"),
            "{shown}"
        );
        assert!(matches!(
            loaded.with_set("opensubtitles.api_key", Value::String("${SF_ENV_X}".into())),
            Err(SettingError::Unknown(_))
        ));
        // Any change writes the layer back without it.
        let changed = loaded
            .with_set("subtitles.daily_limit_per_user", Value::Int(2))
            .unwrap();
        changed.write_runtime().unwrap();
        let written = std::fs::read_to_string(&runtime_path).unwrap();
        assert!(!written.contains("api_key"), "{written}");
        assert!(!written.contains("PX02_GONE"), "{written}");
        assert!(written.contains("\"de\""), "{written}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `subtitles.ocr` as the old switch is read as a mode, `true` as
    /// `always` and `false` as `never`, with a hint each, and written
    /// back as the mode.
    #[test]
    fn the_old_ocr_switch_is_read_as_a_mode() {
        use crate::subtitles::OcrMode;
        let dir =
            std::env::temp_dir().join(format!("spoolframe-ocr-switch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime_path = dir.join(RUNTIME_FILE);
        let read = |file: &str, runtime: Option<&str>| {
            Layers::from_texts(
                Some((Path::new("/etc/spoolframe.ucl"), file)),
                runtime,
                runtime_path.clone(),
            )
            .unwrap()
        };
        let mode = |layers: &Layers| layers.config().unwrap().subtitles.ocr_mode().unwrap();
        assert_eq!(mode(&read("", None)), OcrMode::IfNotSupported);
        let on = read("subtitles { ocr = true; }", None);
        assert_eq!(mode(&on), OcrMode::Always);
        assert_eq!(
            on.retired(),
            [
                "subtitles.ocr = true is read as \"always\"; write \"always\", \"if_not_supported\" \
              or \"never\" (config file)"
            ]
        );
        let off = read(
            "",
            Some(r#"schema = "spoolframe.server.v1"; subtitles { ocr = false; }"#),
        );
        assert_eq!(mode(&off), OcrMode::Never);
        off.write_runtime().unwrap();
        let written = std::fs::read_to_string(&runtime_path).unwrap();
        assert!(written.contains("ocr = \"never\""), "{written}");
        let named = read(r#"subtitles { ocr = "if_not_supported"; }"#, None);
        assert_eq!(mode(&named), OcrMode::IfNotSupported);
        assert!(named.retired().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// PX-02: `opensubtitles.daily_limit_per_user`, in 0.12.0's
    /// prereleases, is read as `subtitles.daily_limit_per_user` and
    /// written back under that name; beside the new one it is dropped.
    #[test]
    fn the_old_daily_limit_is_read_as_the_new_one() {
        let dir =
            std::env::temp_dir().join(format!("spoolframe-px02-old-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime_path = dir.join(RUNTIME_FILE);
        let loaded = Layers::from_texts(
            Some((
                Path::new("/etc/spoolframe.ucl"),
                r#"opensubtitles { daily_limit_per_user = 9; }
                   subtitles { daily_limit_per_user = 5; }"#,
            )),
            Some(
                r#"schema = "spoolframe.server.v1";
                   opensubtitles { daily_limit_per_user = 3; }"#,
            ),
            runtime_path.clone(),
        )
        .unwrap();
        assert_eq!(
            loaded
                .config()
                .unwrap()
                .subtitle_downloads()
                .unwrap()
                .daily_limit_per_user,
            3
        );
        assert_eq!(
            loaded.retired(),
            [
                "opensubtitles.daily_limit_per_user is no longer read; \
                 subtitles.daily_limit_per_user is set beside it (config file)",
                "opensubtitles.daily_limit_per_user is now subtitles.daily_limit_per_user \
                 (runtime settings)",
            ]
        );
        loaded.write_runtime().unwrap();
        let written = std::fs::read_to_string(&runtime_path).unwrap();
        assert!(!written.contains("opensubtitles"), "{written}");
        assert!(written.contains("daily_limit_per_user = 3"), "{written}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Debug` of the layers, in a trace or a panic, never prints what
    /// they set: a file's literal client secret stays out of it.
    #[test]
    fn the_layers_debug_output_has_no_value() {
        let file = r#"auth { oidc [ { name = "Pocket ID"; issuer = "https://id.example.org";
                   client_id = "spoolframe"; client_secret = "hunter2"; } ] }"#;
        let layers = layers(Some(file), None).unwrap();
        let shown = format!("{layers:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        let provided = Provided::parse(Some((Path::new("/etc/spoolframe.ucl"), file))).unwrap();
        let shown = format!("{provided:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("/etc/spoolframe.ucl"), "{shown}");
    }

    #[test]
    fn a_files_literal_client_secret_is_never_shown() {
        let layers = layers(
            Some(
                r#"auth { oidc [ { name = "Pocket ID"; issuer = "https://id.example.org";
                   client_id = "spoolframe"; client_secret = "hunter2"; } ] }"#,
            ),
            None,
        )
        .unwrap();
        let text = layers.show(&Secrets::new(Path::new("/nonexistent")));
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains(r#"client_secret = "(hidden)""#), "{text}");
        // Written back as shown, it is refused: "(hidden)" is no reference.
        let back = shown(
            "auth.oidc",
            tree::get(&layers.merged(), "auth.oidc").unwrap(),
        );
        assert!(matches!(
            layers.with_set("auth.oidc", back),
            Err(SettingError::PlainSecret { .. })
        ));
    }

    /// What a runtime value overrides is shown as the value itself is: a
    /// file's secret never, through the setting the runtime layer took
    /// over.
    #[test]
    fn a_files_secret_a_runtime_value_overrides_is_never_shown() {
        let layers = layers(
            Some(
                r#"auth { oidc [ { name = "Pocket ID"; issuer = "https://id.example.org";
                   client_id = "spoolframe"; client_secret = "hunter2"; } ] }
                   subdl { api_key = "correct-horse"; }
                   telemetry { otlp { headers { authorization = "Bearer battery"; } } }"#,
            ),
            Some(
                r#"auth { oidc [ { name = "Pocket ID"; issuer = "https://id.example.org";
                   client_id = "spoolframe"; client_secret = "${SF_ENV_OIDC}"; } ] }
                   subdl { api_key = "${SF_ENV_SUBDL}"; }
                   telemetry { otlp { headers { authorization = "${SF_ENV_OTLP}"; } } }"#,
            ),
        )
        .unwrap();
        let text = layers.show(&Secrets::new(Path::new("/nonexistent")));
        for secret in ["hunter2", "correct-horse", "battery"] {
            assert!(!text.contains(secret), "{secret}: {text}");
        }
    }

    /// The OTLP endpoint's credentials, in the file or the runtime value
    /// over it, are never in `config show`; the rest of it is.
    #[test]
    fn an_otlp_endpoint_s_credentials_are_never_shown() {
        let layers = layers(
            Some(
                r#"telemetry { otlp { endpoint = "https://grafana:hunter2@otlp.example/otlp"; } }"#,
            ),
            Some(r#"telemetry { otlp { endpoint = "http://alloy:battery@alloy:4318"; } }"#),
        )
        .unwrap();
        let text = layers.show(&Secrets::new(Path::new("/nonexistent")));
        for secret in ["hunter2", "battery"] {
            assert!(!text.contains(secret), "{secret}: {text}");
        }
        assert!(
            text.contains(r#"telemetry.otlp.endpoint = "http://***@alloy:4318";"#),
            "{text}"
        );
        assert!(text.contains("https://***@otlp.example/otlp"), "{text}");
    }

    /// A file may list its providers as an object keyed by name: their
    /// secrets are hidden as in a list, the runtime value over it too.
    #[test]
    fn a_files_secret_in_providers_keyed_by_name_is_never_shown() {
        let layers = layers(
            Some(
                r#"auth { oidc { pocket { name = "Pocket ID"; issuer = "https://id.example.org";
                   client_id = "spoolframe"; client_secret = "hunter2"; } } }"#,
            ),
            Some(
                r#"auth { oidc [ { name = "Pocket ID"; issuer = "https://id.example.org";
                   client_id = "spoolframe"; client_secret = "${SF_ENV_OIDC}"; } ] }"#,
            ),
        )
        .unwrap();
        let text = layers.show(&Secrets::new(Path::new("/nonexistent")));
        assert!(!text.contains("hunter2"), "{text}");
    }

    #[test]
    fn a_reference_is_kept_as_written_and_expanded_only_in_the_typed_config() {
        let layers = layers(
            None,
            Some(r#"plex { url = "http://${SF_ENV_PLEX_HOST}:32400"; }"#),
        )
        .unwrap();
        let env = |name: &str| (name == "SF_ENV_PLEX_HOST").then(|| "nas".to_owned());
        let config = ServerConfig::from_table_with_env(&layers.merged(), &env).unwrap();
        assert_eq!(config.plex.unwrap().url, "http://nas:32400");
        assert_eq!(
            tree::get(&layers.merged(), "plex.url"),
            Some(&Value::String("http://${SF_ENV_PLEX_HOST}:32400".into()))
        );
    }

    #[test]
    fn without_lock_a_runtime_change_wins_and_unset_brings_the_file_back() {
        let file = layers(Some(r#"name = "Nimble";"#), None).unwrap();
        let changed = file.with_set("name", Value::String("Den".into())).unwrap();
        assert_eq!(changed.config().unwrap().server_name(), "Den");
        let back = changed.with_unset("name").unwrap();
        assert_eq!(back.config().unwrap().server_name(), "Nimble");
        assert_eq!(back.origin("name").layer, Some(Layer::File));
    }

    #[test]
    fn a_value_the_file_would_refuse_is_refused_with_the_file_s_message() {
        let layers = layers(None, None).unwrap();
        let refused = layers
            .with_set("watch.watched_percent", Value::Int(0))
            .unwrap_err();
        let file = ServerConfig::parse(&format!(
            "schema = {:?}; watch {{ watched_percent = 0; }}",
            ServerConfig::SCHEMA
        ))
        .unwrap_err();
        assert_eq!(refused.to_string(), file.to_string());

        let wrong_type = layers
            .with_set("transcode.max_jobs", Value::String("two".into()))
            .unwrap_err();
        let file = ServerConfig::parse(&format!(
            "schema = {:?}; transcode {{ max_jobs = \"two\"; }}",
            ServerConfig::SCHEMA
        ))
        .unwrap_err();
        assert_eq!(wrong_type.to_string(), file.to_string());

        assert!(matches!(
            layers.with_set("plex.urll", Value::String("x".into())),
            Err(SettingError::Unknown(_))
        ));
        // A secret is never a layer's.
        assert!(matches!(
            layers.with_set(PLEX_TOKEN, Value::String("abc".into())),
            Err(SettingError::Unknown(_))
        ));
    }

    /// RFC-013: the runtime layer is the server user's file; how root
    /// keeps the master key is the provided file's alone.
    #[test]
    fn sealing_is_read_from_the_provided_file_only() {
        use crate::sealing::Sealing;
        let runtime = Some(r#"secrets { sealing = "off"; }"#);
        let sealing = |layers: Layers| layers.config().unwrap().secrets.sealing().unwrap();
        assert_eq!(sealing(layers(None, runtime).unwrap()), Sealing::Auto);
        assert_eq!(
            sealing(layers(Some(r#"secrets { sealing = "host"; }"#), runtime).unwrap()),
            Sealing::Host
        );
    }

    /// `secrets seal` reads no runtime layer at all.
    #[tokio::test]
    async fn the_file_only_layers_never_read_the_runtime_layer() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-layers-file-only").await;
        let dir = tmp.as_ref();
        let file = dir.join("spoolframe.ucl");
        std::fs::write(&file, r#"secrets { sealing = "host"; }"#).unwrap();
        std::fs::write(dir.join(RUNTIME_FILE), "not ucl {").unwrap();
        let locations = Locations {
            state_dir: dir.to_owned(),
            config: Some(file),
        };
        assert!(Layers::load(&locations).is_err());
        let layers = Layers::from_parts(
            Layers::read_provided(&locations).unwrap(),
            None,
            &locations.state_dir,
        )
        .unwrap();
        assert_eq!(
            layers.config().unwrap().secrets.sealing().unwrap(),
            crate::sealing::Sealing::Host
        );
    }

    /// `secrets seal` reads `secrets.sealing` alone: a setting elsewhere
    /// that names a variable only the server is given, or that is wrong,
    /// does not stop it.
    #[tokio::test]
    async fn the_seal_reads_secrets_sealing_alone() {
        use crate::sealing::Sealing;
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-layers-sealing-alone").await;
        let dir = tmp.as_ref();
        let file = dir.join("spoolframe.ucl");
        let locations = Locations {
            state_dir: dir.to_owned(),
            config: Some(file.clone()),
        };
        std::fs::write(
            &file,
            r#"schema = "spoolframe.server.v1";
            plex { url = "${SF_ENV_NOT_GIVEN_TO_THE_SEAL}"; }
            secrets { sealing = "host"; }"#,
        )
        .unwrap();
        assert_eq!(Layers::provided_sealing(&locations).unwrap(), Sealing::Host);
        std::fs::write(&file, r#"schema = "spoolframe.server.v1";"#).unwrap();
        assert_eq!(Layers::provided_sealing(&locations).unwrap(), Sealing::Auto);
        std::fs::write(&file, r#"secrets { sealing = "sometimes"; }"#).unwrap();
        assert!(Layers::provided_sealing(&locations).is_err());
        let none = Locations {
            state_dir: dir.to_owned(),
            config: None,
        };
        assert_eq!(Layers::provided_sealing(&none).unwrap(), Sealing::Auto);
    }

    /// A FIFO in the runtime layer's place is refused at once: reading it
    /// would wait for a writer for ever.
    #[tokio::test]
    async fn a_runtime_layer_that_is_not_a_regular_file_is_refused_without_waiting() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-layers-fifo").await;
        let dir = tmp.as_ref().to_owned();
        let fifo =
            std::ffi::CString::new(dir.join(RUNTIME_FILE).into_os_string().into_encoded_bytes())
                .unwrap();
        // SAFETY: mkfifo(3) reads the NUL-ended path, which outlives it.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let locations = Locations {
                state_dir: dir,
                config: None,
            };
            let _ = tx.send(Layers::load(&locations).map(|_| ()));
        });
        let loaded = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("Layers::load waited on the FIFO");
        let err = loaded.unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    #[test]
    fn a_file_that_still_names_its_state_dir_is_refused_saying_what_to_do() {
        let err = layers(
            Some(r#"schema = "spoolframe.server.v1"; state_dir = "/srv/spoolframe";"#),
            None,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "/etc/spoolframe.ucl: state_dir is no longer read from the config file: remove it, \
             and pass --state-dir /srv/spoolframe (or set SPOOLFRAME_STATE_DIR=/srv/spoolframe) \
             instead"
        );
    }

    #[test]
    fn allow_remote_is_refused_saying_it_is_gone() {
        let err = layers(
            Some(r#"admin { listen = "0.0.0.0:7431"; allow_remote = true; }"#),
            None,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "/etc/spoolframe.ucl: invalid config: admin.allow_remote: is gone: the admin \
             listener takes any address now (P3-10); remove it"
        );
    }

    #[test]
    fn optimized_enabled_is_refused_naming_binge_ahead() {
        let err = layers(Some("optimized { enabled = true; }"), None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "/etc/spoolframe.ucl: invalid config: optimized.enabled: is now \
             optimized.binge_ahead, and only turns binge-ahead on: playback always plays from \
             the copies there are. Rename it, or remove it"
        );
    }

    /// 0.13.1's wizard saved it in the runtime layer: refused there too,
    /// as the rename has no alias.
    #[test]
    fn optimized_enabled_the_wizard_saved_is_refused_too() {
        let err = layers(None, Some("optimized { enabled = false; }")).unwrap_err();
        assert!(err.to_string().contains("optimized.binge_ahead"), "{err}");
    }

    #[test]
    fn host_ipv6_in_the_file_is_refused_saying_it_is_gone() {
        let err = layers(Some("network { wan { host_ipv6 = true; } }"), None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "/etc/spoolframe.ucl: invalid config: network.wan.host_ipv6: is gone: iroh \
             advertises the host's IPv6 addresses itself; network.ipv6 = false turns IPv6 off"
        );
    }

    #[test]
    fn host_ipv6_the_web_ui_saved_is_dropped_from_the_runtime_layer() {
        let layers = layers(
            None,
            Some(r#"network { wan { static = ["203.0.114.7:7420"]; host_ipv6 = false; } }"#),
        )
        .unwrap();
        assert_eq!(tree::get(&layers.runtime, "network.wan.host_ipv6"), None);
        let wan = layers.config().unwrap().network.wan.unwrap();
        assert_eq!(wan.statics, Some(vec!["203.0.114.7:7420".to_owned()]));
    }

    #[test]
    fn the_wizard_s_progress_is_kept_and_an_older_server_counts_as_set_up() {
        let fresh = layers(None, None).unwrap();
        assert_eq!(fresh.setup(), (vec![], false));
        let halfway = fresh.with_setup(&["admin".into(), "server".into()], false);
        assert!(halfway.config().is_ok());
        assert_eq!(
            halfway.setup(),
            (vec!["admin".into(), "server".into()], false)
        );
        let older = layers(Some(r#"plex { url = "http://nas:32400"; }"#), None).unwrap();
        assert!(older.setup().1);
        // Once a wizard has written its progress, that is what counts.
        assert!(!older.with_setup(&[], false).setup().1);
    }

    #[test]
    fn a_mistake_names_the_layer_it_is_in() {
        let err = layers(Some("transcode { max_jobs = 0; }"), None)
            .unwrap()
            .config()
            .unwrap_err();
        assert!(
            err.to_string().starts_with("/etc/spoolframe.ucl: "),
            "{err}"
        );
        let err = layers(Some("name = \"x\";"), Some("transcode { max_jobs = 0; }"))
            .unwrap()
            .config()
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("/var/lib/spoolframe/runtime.ucl: "),
            "{err}"
        );
        let err = layers(Some("namee = \"x\";"), None)
            .unwrap()
            .config()
            .unwrap_err();
        assert!(
            err.to_string().starts_with("/etc/spoolframe.ucl: "),
            "{err}"
        );
        assert!(matches!(
            layers(None, Some("locked = true;")),
            Err(ConfigError::File { .. })
        ));
        assert!(layers(Some("schema = \"spoolframe.server.v2\";"), None).is_err());
    }

    #[tokio::test]
    async fn the_runtime_layer_is_written_whole_for_the_server_s_user_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-runtime-layer").await;
        let locations = Locations {
            state_dir: dir.as_ref().join("state"),
            config: None,
        };
        let layers = Layers::load(&locations).unwrap();
        let changed = layers
            .with_set("name", Value::String("Den".into()))
            .unwrap()
            .with_set("transcode.max_jobs", Value::Int(3))
            .unwrap();
        changed.write_runtime().unwrap();
        let path = locations.state_dir.join(RUNTIME_FILE);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let again = Layers::load(&locations).unwrap();
        assert_eq!(again.config().unwrap().server_name(), "Den");
        assert_eq!(
            again.origin("transcode.max_jobs").layer,
            Some(Layer::Runtime)
        );
        // Rewritten whole: what was unset is gone from the file.
        again.with_unset("name").unwrap().write_runtime().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("Den"), "{text}");
        assert!(text.contains("max_jobs = 3;"), "{text}");
    }

    #[tokio::test]
    async fn show_names_each_value_s_layer_and_never_a_secret() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-show").await;
        let secrets = Secrets::new(dir.as_ref());
        secrets
            .set(PLEX_TOKEN_SECRET, "s3cr3t-t0ken")
            .await
            .unwrap();
        let layers = layers(
            Some(r#"name = "Nimble"; plex { url = "http://nas:32400"; }"#),
            Some(r#"name = "Den";"#),
        )
        .unwrap();
        let shown = layers.show(&secrets);
        let line = |key: &str| {
            shown
                .lines()
                .find(|l| l.starts_with(&format!("{key} = ")))
                .unwrap_or_else(|| panic!("no {key} in {shown}"))
                .to_owned()
        };
        assert_eq!(
            line("name"),
            r#"name = "Den";  # runtime, over the config file's "Nimble""#
        );
        assert_eq!(
            line("plex.url"),
            r#"plex.url = "http://nas:32400";  # config file"#
        );
        assert_eq!(
            line("transcode.max_jobs"),
            "transcode.max_jobs = 2;  # default"
        );
        assert_eq!(line("network.port"), "network.port = (not set);  # not set");
        assert!(line("plex.token").starts_with("plex.token = (set);  # runtime secret"));
        assert!(!shown.contains("s3cr3t"), "{shown}");
    }

    #[tokio::test]
    async fn the_token_set_at_run_time_wins_unless_a_locked_file_names_a_token_file() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-token-layers").await;
        let file_token = dir.as_ref().join("file-token");
        std::fs::write(&file_token, "from-file\n").unwrap();
        let secrets = Secrets::new(dir.as_ref());
        let text = |locked: bool| {
            format!(
                r#"locked = {locked}; plex {{ url = "http://nas:32400"; token_file = "{}"; }}"#,
                file_token.display()
            )
        };
        let token = async |locked: bool| {
            let layers = layers(Some(&text(locked)), None).unwrap();
            let plex = layers.config().unwrap().plex.unwrap();
            layers.plex_token(&plex, &secrets).await.unwrap()
        };
        assert_eq!(token(false).await.as_deref(), Some("from-file"));
        secrets.set(PLEX_TOKEN_SECRET, "from-ui").await.unwrap();
        assert_eq!(token(false).await.as_deref(), Some("from-ui"));
        assert_eq!(token(true).await.as_deref(), Some("from-file"));
    }

    /// What the server's start refuses, a change is refused too: saved, it
    /// would stop the next start (each of these was taken, then the
    /// server would not come back up).
    #[test]
    fn a_change_the_next_start_would_refuse_is_refused() {
        let base = layers(Some(r#"plex { url = "http://nas:32400"; }"#), None).unwrap();
        let strings = |items: &[&str]| {
            Value::Array(items.iter().map(|s| Value::String((*s).into())).collect())
        };
        for (key, value) in [
            ("network.uplink.owner_share_percent", Value::Int(150)),
            ("network.lan_prefixes", strings(&["not a range"])),
            ("network.wan_prefixes", strings(&["10.0.0.0/99"])),
            ("media.sandbox", Value::String("sometimes".into())),
            ("subtitles.sync_at_once", Value::Int(0)),
            ("network.own_relays", strings(&["not a key"])),
        ] {
            let refused = base.with_set(key, value.clone());
            assert!(
                matches!(refused, Err(SettingError::Invalid(_))),
                "{key} = {value:?} was taken"
            );
        }
    }

    /// The schema's bounds are what this check takes: each edge is
    /// taken, and one past it refused (`settingsSchema` sends them, and
    /// the web UI checks a number against them before saving).
    #[test]
    fn each_schema_bound_is_what_a_change_may_set() {
        let base = layers(Some(r#"plex { url = "http://nas:32400"; }"#), None).unwrap();
        let takes = |key: &str, v: i64| base.with_set(key, Value::Int(v)).is_ok();
        for (key, min, max) in super::super::schema::BOUNDS {
            assert!(takes(key, *min), "{key} refuses its least, {min}");
            assert!(
                !takes(key, min - 1),
                "{key} takes {}, under its least",
                min - 1
            );
            if let Some(max) = max {
                assert!(takes(key, *max), "{key} refuses its most, {max}");
                assert!(
                    !takes(key, max + 1),
                    "{key} takes {}, over its most",
                    max + 1
                );
            }
        }
    }
}
