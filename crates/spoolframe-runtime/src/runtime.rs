//! Settings changed while the server runs (P3-10): from the web UI, the
//! setup wizard and `config set`, through the admin API.
//!
//! A change is checked by the same parse a config file goes through,
//! written to the runtime layer (or, for a secret, its own file), and then
//! applied: a live setting reaches the running server at once, a restart
//! one waits for the next start and says so. The config file is read
//! again on SIGHUP ([`reload`], PX-33).

pub mod reload;

use parking_lot::Mutex;
use secrecy::{ExposeSecret as _, SecretString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use spoolframe_admin_api::{RestartMode, SettingApply, SettingEntry, SettingLayer, Settings};
use spoolframe_plex::PlexCatalog;
use spoolframe_types::{Library, LibraryId, Namespace};

use crate::admin::CookiePolicy;
use crate::catalog::{Composite, LiveCatalog, PlexSource, Served, ids};
use crate::config::layers::{
    self, Layer, Layers, PLEX_TOKEN_SECRET, SettingError, plex_token_secret,
};
use crate::config::secrets::Secrets;
use crate::config::settings::{self, Apply, PLEX_TOKEN, SETTINGS, Setting};
use crate::config::tree::{self, Table, Value};
use crate::config::{ConfigError, FIRST_PLEX_SERVER, LibraryConfig, PlexConfig, ServerConfig};
use crate::encode::job::Jobs;
use crate::network::ServerName;
use crate::previews::Previews;
use crate::watch::Watch;

/// What the live settings reach in the running server.
#[derive(Debug, Clone, Default)]
pub struct Live {
    /// `name`.
    pub name: Option<ServerName>,
    /// `plex.*`, `libraries` and the Plex tokens: the catalog is rebuilt
    /// and swapped.
    pub catalog: Arc<LiveCatalog>,
    /// `admin.insecure_cookies`.
    pub cookies: CookiePolicy,
    /// `watch.*`.
    pub watch: Option<Arc<Watch>>,
    /// `transcode.max_jobs`, `max_remux`, `max_gpu_jobs`, `scratch_limit_mb`,
    /// `read_ahead_secs` and `gpu_filters`.
    pub jobs: Option<Arc<Jobs>>,
    /// `previews.*`.
    pub previews: Option<Arc<Previews>>,
    /// `experimental.index_ahead`.
    pub index_ahead: Option<Arc<crate::index_ahead::IndexAhead>>,
    /// `subtitles.ocr`.
    pub subtitles: Option<Arc<crate::subtitles::Subtitles>>,
    /// `subtitles.read_ahead`.
    pub subtitles_ahead: Option<Arc<crate::subtitle_ahead::SubtitlesAhead>>,
    /// `media.warm_next_episode`.
    pub warm_up: Option<Arc<crate::warm_up::WarmUp>>,
    /// `artwork.memory_mb`.
    pub artwork: Option<Arc<crate::artwork::ArtworkCache>>,
    /// `auth.oidc` (P3-04).
    pub oidc: Option<Arc<crate::oidc::Oidc>>,
    /// `admin.metrics` and `admin.metrics_from` (P3-14).
    pub metrics: Option<Arc<crate::metrics::Metrics>>,
    /// `logs.buffer_lines` (P3-14).
    pub logs: Option<Arc<crate::logs::LogRing>>,
    /// `telemetry.otlp.*` (P3-14).
    pub telemetry: Option<Arc<crate::telemetry::Telemetry>>,
    /// Not a setting: what a reload detects the encoders again for
    /// (PX-33), as SIGHUP did before.
    pub transcoding: Option<Arc<crate::transcode::Transcoding>>,
    /// `network.uplink.*`, `network.lan_prefixes` and
    /// `network.wan_prefixes` (PX-46).
    pub uplink: Option<Arc<crate::uplink::Uplink>>,
    /// `mcp.enabled` (PX-42).
    pub mcp: crate::oauth::McpSwitch,
    /// `subtitles.sources`, `opensubtitles.*` and `subdl.*` (PX-02).
    pub subtitle_downloads: Option<Arc<crate::subtitle_downloads::SubtitleDownloads>>,
    /// `federation.*` (P8-02), while `experimental.federation` is on.
    pub federation: Option<Arc<crate::federation::Federation>>,
}

/// Why a change was not made.
#[derive(Debug, thiserror::Error)]
pub enum ChangeError {
    #[error(transparent)]
    Setting(#[from] SettingError),
    /// A secret that is no string, or an empty one.
    #[error("{key} is a string, and cannot be empty")]
    Secret { key: String },
    #[error("cannot save the setting: {0}")]
    Write(std::io::Error),
    /// The settings an edit was worked out from changed before it was
    /// saved (another admin's edit, or the same one sent twice): saving
    /// it would undo that one (review 2026-10-11 M25).
    #[error("{key} changed meanwhile; look again and repeat the change")]
    Conflict { key: String },
    /// A step the setup wizard does not have.
    #[error("{0:?} is not a step of the setup wizard")]
    UnknownStep(String),
}

/// What [`RuntimeSettings::apply`] does with the Plex catalog.
enum Plex {
    /// Its settings did not change: kept.
    Same,
    /// Made from the settings already, and checked.
    Made(Option<Composite>),
    /// Made here (a token set): one that cannot be made is logged.
    Remake,
}

/// The server's settings as they change at run time.
#[derive(Debug)]
pub struct RuntimeSettings {
    layers: Mutex<Layers>,
    /// Held while a change is worked out and saved, or the files reread:
    /// one at a time, so `layers` is held only to read or swap it, never
    /// across a file written and synced (review 2026-10-11 M26). A Tokio
    /// lock: held across the write, which runs on the blocking pool, so
    /// what a change decides is what it writes.
    writing: tokio::sync::Mutex<()>,
    secrets: Secrets,
    state_dir: PathBuf,
    /// Every layer merged as the server started: what the restart
    /// settings in effect are.
    started: Table,
    live: Live,
    /// How a restart brings the server back: its supervisor
    /// (`SPOOLFRAME_SUPERVISED`, which the NixOS module sets), or itself.
    mode: RestartMode,
    restart: tokio::sync::Notify,
    /// Held for a whole reload (PX-33), detection included: one at a
    /// time.
    reloading: tokio::sync::Mutex<()>,
    /// Held across each change to which sources are served and who sees
    /// them ([`RuntimeSettings::changing_sources`]).
    sources: tokio::sync::Mutex<()>,
}

/// The libraries as clients see them: each with its Spoolframe name, an id
/// naming its Plex server and section, and which way it syncs.
fn served(plex: &PlexConfig, libraries: &[LibraryConfig]) -> Result<Vec<Served>, ConfigError> {
    libraries
        .iter()
        .map(|l| {
            let section =
                LibraryId::new(Namespace::Plex, l.plex.section.as_str()).map_err(|e| {
                    ConfigError::Invalid {
                        key: "libraries",
                        message: e.to_string(),
                    }
                })?;
            Ok(Served {
                library: Library {
                    id: ids::library(&l.plex.server, section),
                    title: l.name.clone(),
                    kind: l.kind()?,
                    server: None,
                    sources: Vec::new(),
                },
                server: l.plex.server.clone(),
                section: l.plex.section.clone(),
                sync: plex.sync(&l.plex),
            })
        })
        .collect()
}

/// The catalog `config` and the layers' tokens make, if `config` has
/// Plex: every Plex server, each serving only its sections that are
/// libraries (all of the first one's while `libraries` is left out). Its
/// caches go out of date as `changes` says (RFC-007): the live catalog's
/// own ([`crate::catalog::LiveCatalog::plex_changes`]).
pub async fn plex_catalog(
    config: &ServerConfig,
    layers: &Layers,
    secrets: &Secrets,
    changes: &Arc<spoolframe_plex::Changes>,
) -> Result<Option<Composite>, ConfigError> {
    let Some(plex) = &config.plex else {
        return Ok(None);
    };
    let libraries = config
        .libraries
        .as_deref()
        .map(|l| served(plex, l))
        .transpose()?;
    let mut sources = Vec::new();
    for server in plex.all_servers() {
        let token = layers.server_token(&server, secrets).await?;
        let sections = match &libraries {
            None if server.id == FIRST_PLEX_SERVER => None,
            None => Some(Default::default()),
            Some(served) => Some(
                served
                    .iter()
                    .filter(|l| l.server == server.id)
                    .map(|l| l.section.clone())
                    .collect(),
            ),
        };
        let url = server.url()?;
        let catalog = PlexCatalog::new(url, token)
            .map_err(|e| ConfigError::Invalid {
                key: "plex.url",
                message: e.to_string(),
            })?
            .following(changes.clone(), &server.id);
        sources.push(PlexSource {
            name: server.display_name(),
            named: server.name.is_some(),
            catalog: Arc::new(catalog.with_paths(server.path_map()?).serving(sections)),
            id: server.id,
        });
    }
    Ok(Some(
        Composite::new(sources, libraries).with_default_sync(plex.default_sync(FIRST_PLEX_SERVER)),
    ))
}

/// The admin API's name for the layer a setting's value comes from.
/// `layers`' runtime layer written, on the blocking pool.
async fn write_runtime(layers: &Layers) -> std::io::Result<()> {
    let layers = layers.clone();
    crate::files::run_blocking(move || {
        #[expect(
            clippy::disallowed_methods,
            reason = "inside spawn_blocking (run_blocking)"
        )]
        let written = layers.write_runtime();
        written
    })
    .await
}

fn setting_layer(layer: Layer) -> SettingLayer {
    match layer {
        Layer::Default => SettingLayer::Default,
        Layer::File => SettingLayer::File,
        Layer::Runtime => SettingLayer::Runtime,
    }
}

/// Whether `layers` turn insecure cookies on behind an `https` public URL
/// (PX-11 finding 32). A change that makes it so is refused, whichever of
/// the two it sets; a config file that already says so only gets the
/// warning at start.
fn insecure_over_https(layers: &Layers) -> bool {
    layers.config().is_ok_and(|config| {
        config.admin.insecure_cookies()
            && config
                .admin
                .public_url
                .as_deref()
                .and_then(|u| url::Url::parse(u).ok())
                .is_some_and(|u| u.scheme() == "https")
    })
}

/// Refused with [`ChangeError::Conflict`] if any of `keys` is not now, in
/// `now`, what it was in `base`: an edit worked out from `base` would
/// write over another one made since.
fn unchanged_since(
    base: &Layers,
    now: &Layers,
    keys: &[(&str, Option<Value>)],
) -> Result<(), ChangeError> {
    let (was, now) = (base.merged(), now.merged());
    match keys
        .iter()
        .find(|(key, _)| tree::get(&now, key) != tree::get(&was, key))
    {
        Some((key, _)) => Err(ChangeError::Conflict {
            key: (*key).to_owned(),
        }),
        None => Ok(()),
    }
}

impl RuntimeSettings {
    pub fn new(layers: Layers, state_dir: &Path, live: Live, mode: RestartMode) -> Self {
        Self {
            started: layers.merged(),
            layers: Mutex::new(layers),
            writing: tokio::sync::Mutex::new(()),
            secrets: Secrets::new(state_dir),
            state_dir: state_dir.to_owned(),
            live,
            mode,
            restart: tokio::sync::Notify::new(),
            reloading: tokio::sync::Mutex::new(()),
            sources: tokio::sync::Mutex::new(()),
        }
    }

    /// Hold while a source is added or removed, its sharing changed, or a
    /// pair's grant of one: from the sharing read before it to the undo
    /// after a failure, so these changes are made one at a time. A second
    /// add of a source finds it served and is refused before it writes
    /// anything.
    pub(crate) async fn changing_sources(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.sources.lock().await
    }

    /// The secrets it keeps are `secrets`: the running server's, opened
    /// with the master key found at its start.
    #[must_use]
    pub fn with_secrets(mut self, secrets: Secrets) -> Self {
        self.secrets = secrets;
        self
    }

    /// The layers now.
    pub fn layers(&self) -> Layers {
        self.layers.lock().clone()
    }

    pub fn secrets(&self) -> &Secrets {
        &self.secrets
    }

    /// Where the server keeps its state.
    pub(crate) fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Every setting, as `admin.settings` answers.
    pub async fn settings(&self) -> Settings {
        let layers = self.layers();
        let merged = layers.merged();
        let token_set = self.token_set(&layers).await;
        Settings {
            entries: SETTINGS
                .iter()
                .map(|s| self.entry(&layers, &merged, s, token_set))
                .collect(),
            config_file: layers.file_path().map(|p| p.display().to_string()),
            can_restart: true,
            restart_mode: self.mode,
        }
    }

    /// Whether the runtime Plex token is set, and not locked out: read on
    /// the blocking pool.
    async fn token_set(&self, layers: &Layers) -> bool {
        layers.plex_token_changeable().is_ok() && self.secrets.is_set(PLEX_TOKEN_SECRET).await
    }

    fn entry(
        &self,
        layers: &Layers,
        merged: &Table,
        setting: &Setting,
        token_set: bool,
    ) -> SettingEntry {
        let apply = match setting.apply {
            Apply::Live => SettingApply::Live,
            Apply::Restart => SettingApply::Restart,
        };
        if setting.secret {
            let locked = layers.plex_token_changeable().is_err();
            let set = !locked && token_set;
            return SettingEntry {
                key: setting.key.to_owned(),
                value: None,
                secret: true,
                set,
                layer: set.then_some(SettingLayer::Runtime),
                locked,
                overrides: None,
                apply,
                restart_pending: false,
                running: None,
                default: None,
            };
        }
        let value = tree::get(merged, setting.key);
        let origin = layers.origin(setting.key);
        if setting.write_only {
            // Write-only (the OTLP headers): whether it is set, never what.
            return SettingEntry {
                key: setting.key.to_owned(),
                value: None,
                secret: true,
                set: value.is_some(),
                layer: origin.layer.map(setting_layer),
                locked: origin.locked,
                overrides: None,
                apply,
                restart_pending: false,
                running: None,
                default: None,
            };
        }
        let running = tree::get(&self.started, setting.key);
        let restart_pending = setting.apply == Apply::Restart && value != running;
        SettingEntry {
            key: setting.key.to_owned(),
            value: value.map(|v| layers::shown(setting.key, v).to_json()),
            secret: false,
            set: value.is_some(),
            layer: origin.layer.map(setting_layer),
            locked: origin.locked,
            overrides: origin
                .overrides
                .as_ref()
                .map(|v| layers::shown(setting.key, v).to_json()),
            apply,
            restart_pending,
            running: if restart_pending {
                running.map(|v| layers::shown(setting.key, v).to_json())
            } else {
                raised(
                    setting.key,
                    value.map(|v| layers::shown(setting.key, v).to_json()),
                )
            },
            default: layers
                .default_of(setting.key)
                .map(|v| layers::shown(setting.key, v).to_json()),
        }
    }

    /// The setting `key` now.
    pub async fn entry_for(&self, key: &str) -> Option<SettingEntry> {
        let layers = self.layers();
        let merged = layers.merged();
        let token_set = self.token_set(&layers).await;
        settings::setting(key).map(|s| self.entry(&layers, &merged, s, token_set))
    }

    /// Set `key` to `value`, as admin `by`.
    pub async fn set(
        &self,
        key: &str,
        value: &serde_json::Value,
        by: &str,
    ) -> Result<SettingEntry, ChangeError> {
        if key == PLEX_TOKEN {
            let token = value
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .ok_or_else(|| ChangeError::Secret { key: key.into() })?;
            return self.set_secret(key, Some(token), by).await;
        }
        let value = Value::from_json(value).map_err(|message| {
            SettingError::Invalid(ConfigError::Invalid {
                key: "value",
                message,
            })
        })?;
        // The OTLP headers may carry a collector's key: never logged. The
        // endpoint is logged without its credentials, and anything else as
        // `config show` prints it.
        let shown = if settings::setting(key).is_some_and(|s| s.write_only) {
            "(not shown)".to_owned()
        } else {
            layers::printed(key, &value).to_ucl()
        };
        self.change(key, by, |layers| Ok(layers.with_set(key, value)?))
            .await?;
        tracing::info!(by, key, value = shown, "setting changed");
        Ok(self.entry_for(key).await.expect("a known setting"))
    }

    /// Take `key` out of the runtime settings (or forget a secret), as
    /// admin `by`.
    pub async fn unset(&self, key: &str, by: &str) -> Result<SettingEntry, ChangeError> {
        if key == PLEX_TOKEN {
            return self.set_secret(key, None, by).await;
        }
        self.change(key, by, |layers| Ok(layers.with_unset(key)?))
            .await?;
        tracing::info!(
            by,
            key,
            "setting unset: the config file's value or the default applies"
        );
        Ok(self.entry_for(key).await.expect("a known setting"))
    }

    /// Make `change` to the layers, write the runtime layer, and apply it:
    /// decided and written under the writing lock, the write on the
    /// blocking pool.
    async fn change(
        &self,
        key: &str,
        by: &str,
        change: impl FnOnce(&Layers) -> Result<Layers, ChangeError>,
    ) -> Result<(), ChangeError> {
        let _writing = self.writing.lock().await;
        let layers = self.layers();
        let changed = change(&layers)?;
        self.save_held(&layers, changed, key, by).await
    }

    /// Save `changed`, made from `layers`, and apply it: the writing lock
    /// held by the caller.
    async fn save_held(
        &self,
        layers: &Layers,
        changed: Layers,
        key: &str,
        by: &str,
    ) -> Result<(), ChangeError> {
        if insecure_over_https(&changed) && !insecure_over_https(layers) {
            return Err(SettingError::Invalid(ConfigError::Invalid {
                key: "admin.insecure_cookies",
                message: "insecure cookies cannot be on while admin.public_url is https: \
                          behind a TLS proxy they would only send the session cookie \
                          without Secure"
                    .into(),
            })
            .into());
        }
        let (before, after) = (layers.merged(), changed.merged());
        let plex_changed = ["plex", "libraries"]
            .iter()
            .any(|key| tree::get(&before, key) != tree::get(&after, key));
        // The catalog the change makes, made before anything is saved: a
        // token file that cannot be read refuses the change, as it
        // refuses the server's start (review 2026-10-11 M24), rather than
        // saving it while the catalog keeps the old token.
        let plex = if plex_changed {
            let config = changed.config().map_err(SettingError::Invalid)?;
            Plex::Made(
                plex_catalog(
                    &config,
                    &changed,
                    &self.secrets,
                    self.live.catalog.plex_changes(),
                )
                .await
                .map_err(SettingError::Invalid)?,
            )
        } else {
            Plex::Same
        };
        // The subtitle sites' clients too: settings whose client cannot
        // be made (no CA roots) are refused, not saved and left unused.
        let subtitle_sites = match (&self.live.subtitle_downloads, changed.config()) {
            (Some(downloads), Ok(config)) => match config.subtitle_downloads() {
                Ok(settings) => Some(downloads.prepare(settings).await.map_err(|message| {
                    SettingError::Invalid(ConfigError::Invalid {
                        key: "subtitles.sources",
                        message,
                    })
                })?),
                Err(_) => None,
            },
            _ => None,
        };
        write_runtime(&changed).await.map_err(ChangeError::Write)?;
        *self.layers.lock() = changed.clone();
        self.apply(&changed, plex, subtitle_sites, key, by).await;
        Ok(())
    }

    async fn set_secret(
        &self,
        key: &str,
        value: Option<&str>,
        by: &str,
    ) -> Result<SettingEntry, ChangeError> {
        self.set_server_token(FIRST_PLEX_SERVER, None, value, by)
            .await?;
        Ok(self.entry_for(key).await.expect("a known setting"))
    }

    /// Keep `value` as Plex server `server`'s token, or forget it, and
    /// make the catalog use it. With `at`, only while `server` is the
    /// server at that URL: refused with [`ChangeError::Conflict`] once
    /// another has its id, checked under the writing lock with the write.
    pub(crate) async fn set_server_token(
        &self,
        server: &str,
        at: Option<&str>,
        value: Option<&str>,
        by: &str,
    ) -> Result<(), ChangeError> {
        let _writing = self.writing.lock().await;
        let layers = self.layers();
        if let Some(at) = at {
            let there = layers
                .config()
                .map_err(SettingError::Invalid)?
                .plex
                .is_some_and(|plex| {
                    plex.all_servers()
                        .iter()
                        .any(|s| s.id == server && crate::plex_accounts::same_url(&s.url, at))
                });
            if !there {
                return Err(ChangeError::Conflict {
                    key: "plex.servers".into(),
                });
            }
        }
        layers.server_token_changeable(server)?;
        let secret = plex_token_secret(server);
        match value {
            Some(token) => self
                .secrets
                .set(&secret, token)
                .await
                .map_err(ChangeError::Write)?,
            None => {
                self.secrets
                    .remove(&secret)
                    .await
                    .map_err(ChangeError::Write)?;
            }
        }
        // Never the value: only that it changed, and who changed it.
        tracing::info!(by, server, set = value.is_some(), "secret setting changed");
        self.apply(&layers, Plex::Remake, None, &secret, by).await;
        Ok(())
    }

    /// Set (or, with `None`, unset) several keys in one change, checked
    /// together: what one admin action changes at once (P3-11). Worked
    /// out from `base` (read, then Plex asked, then the new list made):
    /// refused with [`ChangeError::Conflict`] if a key it sets is no
    /// longer what `base` had, rather than writing over another edit
    /// (M25).
    pub(crate) async fn change_keys_from(
        &self,
        base: &Layers,
        what: &str,
        by: &str,
        keys: Vec<(&str, Option<Value>)>,
    ) -> Result<(), ChangeError> {
        self.change(what, by, |layers| {
            unchanged_since(base, layers, &keys)?;
            Ok(layers.with_changes(keys)?)
        })
        .await?;
        tracing::info!(by, what, "settings changed");
        Ok(())
    }

    /// Add Plex server `server` by saving `keys`, worked out from `base`,
    /// with `token`, if given, kept as its token, by `by`.
    ///
    /// Refused with [`ChangeError::Conflict`] if a key it sets is no
    /// longer what `base` had, or a server has the id `server` now. The
    /// token is written under the writing lock, only once the change is
    /// known to go ahead, and put back as it was if saving fails.
    pub(crate) async fn add_plex_server(
        &self,
        base: &Layers,
        server: &str,
        token: Option<&str>,
        by: &str,
        keys: Vec<(&str, Option<Value>)>,
    ) -> Result<(), ChangeError> {
        let _writing = self.writing.lock().await;
        let layers = self.layers();
        unchanged_since(base, &layers, &keys)?;
        let taken = layers
            .config()
            .map_err(SettingError::Invalid)?
            .plex
            .is_some_and(|plex| plex.all_servers().iter().any(|s| s.id == server));
        if taken {
            return Err(ChangeError::Conflict {
                key: "plex.servers".into(),
            });
        }
        let changed = layers.with_changes(keys)?;
        let secret = plex_token_secret(server);
        let Some(token) = token else {
            // A server after the first has the token it is given or none:
            // one kept under its id from before it was added is no one's
            // (a crash between that token's write and its list's, say).
            // The first keeps the one set before it (the wizard's).
            if server != FIRST_PLEX_SERVER {
                self.secrets
                    .remove(&secret)
                    .await
                    .map_err(ChangeError::Write)?;
            }
            self.save_held(&layers, changed, "plex.servers", by).await?;
            tracing::info!(by, server, "settings changed");
            return Ok(());
        };
        layers.server_token_changeable(server)?;
        // Only the first server's token from before is its own to keep.
        let before = match server {
            FIRST_PLEX_SERVER => self
                .secrets
                .get(&secret)
                .await
                .map_err(ChangeError::Write)?
                .map(SecretString::from),
            _ => None,
        };
        self.secrets
            .set(&secret, token)
            .await
            .map_err(ChangeError::Write)?;
        let saved = self.save_held(&layers, changed, "plex.servers", by).await;
        if saved.is_err() {
            // What was there before, if anything: a token left under an
            // id no server has is not kept either (review 2026-10-11 L39).
            let put_back = match &before {
                Some(old) => self.secrets.set(&secret, old.expose_secret()).await,
                None => self.secrets.remove(&secret).await.map(|_| ()),
            };
            if let Err(e) = put_back {
                tracing::warn!(server, error = %e, "cannot put back a refused server's token");
            }
        }
        saved?;
        // Never the token itself.
        tracing::info!(by, server, "settings changed, with a server's token");
        Ok(())
    }

    /// Remove Plex server `server` by saving `keys`, worked out from
    /// `base`, by `by`, and forget its token: refused with
    /// [`ChangeError::Conflict`] if a key it sets is no longer what `base`
    /// had. The token goes under the writing lock, once the list without
    /// the server is saved, so no add can take the id in between.
    pub(crate) async fn remove_plex_server(
        &self,
        base: &Layers,
        server: &str,
        what: &str,
        by: &str,
        keys: Vec<(&str, Option<Value>)>,
    ) -> Result<(), ChangeError> {
        let _writing = self.writing.lock().await;
        let layers = self.layers();
        unchanged_since(base, &layers, &keys)?;
        let changed = layers.with_changes(keys)?;
        self.save_held(&layers, changed, what, by).await?;
        if let Err(e) = self.secrets.remove(&plex_token_secret(server)).await {
            // Not used: a server added under its id later is given its
            // own token, or has this one removed first.
            tracing::warn!(server, error = %e, "cannot forget the removed server's token");
        }
        tracing::info!(by, what, server, "settings changed");
        Ok(())
    }

    /// The catalog the server serves from.
    pub fn catalog(&self) -> &Arc<LiveCatalog> {
        &self.live.catalog
    }

    /// Bring the live settings to what `layers` say. Every one is set
    /// again (it is cheap), but the Plex catalog only when its settings
    /// or token changed: a new one starts without the old one's
    /// connections. `subtitle_sites`: the subtitle sites' settings
    /// prepared before they were saved, if they were.
    async fn apply(
        &self,
        layers: &Layers,
        plex: Plex,
        subtitle_sites: Option<crate::subtitle_downloads::Prepared>,
        key: &str,
        by: &str,
    ) {
        // Checked when the change was made; a failure here is a file
        // changed under the server, and only logged.
        let config = match layers.config() {
            Ok(config) => config,
            Err(e) => {
                tracing::error!(error = %e, key, by, "the changed settings do not load");
                return;
            }
        };
        let live = &self.live;
        if let Some(name) = &live.name {
            name.set(config.server_name());
        }
        live.cookies.set_insecure(config.admin.insecure_cookies());
        live.mcp.set(config.mcp.enabled());
        // `layers.config()` checked the list just now, so this fails only
        // if that check and this read ever part ways; then the list in
        // force stays, and it is said.
        match config.mcp.allowed_redirects() {
            Ok(allowed) => live.mcp.set_allowed(allowed),
            Err(e) => tracing::error!(
                error = %e,
                key,
                by,
                "mcp.allowed_redirects does not load; the apps allowed to sign in are left as they were"
            ),
        }
        if let (Some(metrics), Ok(from)) = (&live.metrics, config.admin.metrics_from()) {
            metrics.access().set(config.admin.metrics(), from);
        }
        if let (Some(logs), Ok(lines)) = (&live.logs, config.logs.buffer_lines()) {
            logs.set_capacity(lines);
        }
        if let (Some(telemetry), Ok(otlp)) = (&live.telemetry, config.telemetry.otlp.settings()) {
            telemetry.apply(otlp);
        }
        if let (Some(watch), Ok(rules)) = (&live.watch, config.watch.rules()) {
            let mut now = watch.rules();
            now.started_after = rules.started_after;
            now.watched_fraction = rules.watched_fraction;
            watch.set_rules(now);
        }
        if let (Some(jobs), Ok(limits)) = (&live.jobs, config.transcode.limits(&self.state_dir)) {
            jobs.set_limits(limits);
        }
        if let (Some(downloads), Ok(settings)) =
            (&live.subtitle_downloads, config.subtitle_downloads())
        {
            config.opensubtitles.warn_of_half_an_account();
            match subtitle_sites {
                Some(prepared) => downloads.install(prepared),
                None => downloads.configure(settings).await,
            }
        }
        if let (Some(uplink), Ok(settings)) = (&live.uplink, config.network.uplink()) {
            uplink.set_settings(settings);
        }
        if let (Some(previews), Ok(settings)) = (&live.previews, config.previews.settings()) {
            previews.set_settings(settings);
        }
        if let Some(ahead) = &live.index_ahead {
            ahead.set_on(config.experimental.index_ahead());
        }
        if let Some(ahead) = &live.subtitles_ahead {
            ahead.set_on(config.subtitles.read_ahead());
        }
        if let Some(warm_up) = &live.warm_up {
            warm_up.set_on(config.media.warm_next_episode());
        }
        if let (Some(subtitles), Ok(bytes)) = (&live.subtitles, config.subtitles.cache_bytes()) {
            subtitles.set_cache_bytes(bytes);
        }
        if let (Ok(mode), Some(subtitles)) = (config.subtitles.ocr_mode(), &live.subtitles) {
            subtitles.set_mode(mode);
        }
        if let Some(federation) = &live.federation {
            federation.set_replica(
                config.federation.sync_every(),
                crate::store::federation_cache::FileLimits {
                    per_origin: config.federation.cache_max_bytes(),
                    total: config.federation.cache_total_bytes(),
                },
            );
            federation.set_limits(config.federation.limits());
        }
        if let Some(artwork) = &live.artwork {
            artwork.set_memory_limit(config.artwork.tiers().memory);
        }
        live.catalog
            .replies()
            .set_limit(config.catalog.memory_bytes());
        live.catalog
            .set_items_limit(config.catalog.items_memory_bytes());
        if let Some(oidc) = &live.oidc
            && oidc.set_providers(&config.auth.oidc)
        {
            oidc.log_own_callbacks();
        }
        let made = match plex {
            Plex::Same => return,
            Plex::Made(made) => made,
            Plex::Remake => match plex_catalog(
                &config,
                layers,
                &self.secrets,
                self.live.catalog.plex_changes(),
            )
            .await
            {
                Ok(made) => made,
                Err(e) => {
                    tracing::error!(error = %e, "cannot make the Plex catalog");
                    return;
                }
            },
        };
        let set_up = made.is_some();
        live.catalog.replace(made.map(Arc::new));
        tracing::info!(set_up, "the catalog follows the new settings");
    }

    /// The Plex token the server has now: the one set at run time, else
    /// the config's token file's.
    pub async fn plex_token(&self) -> Option<String> {
        let layers = self.layers();
        let config = layers.config().ok()?;
        let token = match &config.plex {
            Some(plex) => layers.plex_token(plex, &self.secrets).await,
            None => self.secrets.get(PLEX_TOKEN_SECRET).await.map_err(|source| {
                crate::config::ConfigError::Token {
                    path: self.secrets.path(PLEX_TOKEN_SECRET),
                    source,
                }
            }),
        };
        match token {
            Ok(token) => token,
            Err(e) => {
                // Read as no token, but not quietly.
                tracing::warn!(error = %e, "cannot read the Plex token");
                None
            }
        }
    }

    /// The UDP port Plex's discovery searches from now
    /// (`network.plex_discovery_port`): read at each search, so a change
    /// applies to the next one.
    pub fn plex_discovery_port(&self) -> u16 {
        self.layers()
            .config()
            .map_or(spoolframe_plex::gdm::PORT, |c| {
                c.network.plex_discovery_port()
            })
    }

    /// This installation's id at plex.tv, which a PIN is bound to: made
    /// once, and kept beside the secrets.
    pub async fn plex_client_id(&self) -> std::io::Result<String> {
        self.secrets.plex_client_id().await
    }

    /// The wizard's progress: the confirmed steps, and whether it is over.
    pub fn setup(&self) -> (Vec<String>, bool) {
        self.layers().setup()
    }

    /// Step `step` confirmed, and with `finish` the wizard over, as admin
    /// `by`. Written to the runtime layer, so a wizard left half-way
    /// resumes after a restart.
    pub async fn setup_progress(
        &self,
        step: Option<&str>,
        finish: bool,
        by: &str,
    ) -> Result<(Vec<String>, bool), ChangeError> {
        // Written as it is, outside the settings' checks: only a step the
        // wizard has, so nothing else (a reference) reaches the file.
        if let Some(step) = step
            && !spoolframe_admin_api::SETUP_STEPS.contains(&step)
        {
            return Err(ChangeError::UnknownStep(step.to_owned()));
        }
        // One change at a time, as [`RuntimeSettings::change`]: a setting
        // saved meanwhile is not written over with the layers from before
        // it, and `layers` is not held while the file is synced (M26).
        let _writing = self.writing.lock().await;
        let layers = self.layers();
        let (mut done, finished) = layers.setup();
        if let Some(step) = step
            && !done.iter().any(|d| d == step)
        {
            done.push(step.to_owned());
        }
        let changed = layers.with_setup(&done, finished || finish);
        write_runtime(&changed).await.map_err(ChangeError::Write)?;
        let now = changed.setup();
        *self.layers.lock() = changed;
        tracing::info!(by, step, finish, "setup wizard step confirmed");
        Ok(now)
    }

    /// `change`, a change to the settings, run to its end in a task of its
    /// own: a caller that goes away (an admin RPC whose client left) does
    /// not cut it off between the runtime layer written and the live
    /// settings brought to it. Every change from outside goes through it.
    pub async fn off_task<T, F, Fut>(self: &Arc<Self>, change: F) -> T
    where
        F: FnOnce(Arc<Self>) -> Fut,
        Fut: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        to_the_end(change(self.clone())).await
    }

    /// Ask for a restart: the server stops, then its supervisor starts it
    /// again, or it runs itself again in place (`RestartMode`).
    pub fn restart(&self, by: &str) {
        tracing::warn!(by, mode = ?self.mode, "restart asked for");
        self.restart.notify_one();
    }

    /// How a restart brings the server back.
    pub fn restart_mode(&self) -> RestartMode {
        self.mode
    }

    /// Done once a restart is asked for.
    pub async fn restart_requested(&self) {
        self.restart.notified().await;
    }
}

/// `work` run to its end in a task of its own, and awaited: a caller
/// that goes away (an admin RPC whose client left) does not cut it off
/// halfway. It runs in the caller's span, under the caller's subscriber,
/// as [`crate::files::run_blocking`] does: what it logs is the caller's,
/// and its catalog reads are served as the caller's are.
/// A panic in it is resumed here.
pub async fn to_the_end<T: Send + 'static>(
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    use tracing::Instrument as _;
    use tracing::instrument::WithSubscriber as _;
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    // In the caller's catalog scope too (P9-12).
    let work = crate::catalog::scope::pass_on(work);
    crate::files::joined(tokio::spawn(
        work.in_current_span().with_subscriber(dispatch),
    ))
    .await
}

/// What the server runs with for setting `key` when that is not `value`
/// itself: a value under a least it raises (`previews.cache_mb`), shown
/// beside it on the settings page.
fn raised(key: &str, value: Option<serde_json::Value>) -> Option<serde_json::Value> {
    let least = match key {
        "previews.cache_mb" => crate::config::PreviewsConfig::MIN_CACHE_MB,
        _ => return None,
    };
    let given = value?.as_u64()?;
    (given < least).then(|| least.into())
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
pub(crate) mod tests {

    /// A previews cache under the least is shown with the least in
    /// effect; one at or over it, and any other setting, with nothing.
    #[test]
    fn a_raised_previews_cache_is_shown_in_effect() {
        let mb = |n: u64| Some(serde_json::Value::from(n));
        assert_eq!(super::raised("previews.cache_mb", mb(100)), mb(512));
        assert_eq!(super::raised("previews.cache_mb", mb(4096)), None);
        assert_eq!(super::raised("previews.memory_mb", mb(1)), None);
    }

    use super::*;
    use crate::test_support::alone;

    /// Settings over a directory of their own, with `file` as the config
    /// file if given.
    pub(crate) async fn settings(
        file: Option<&str>,
    ) -> (RuntimeSettings, spoolframe_test_dir::TestDir) {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-runtime").await;
        let file_path = dir.as_ref().join("server.ucl");
        let layers = Layers::from_texts(
            file.map(|t| (file_path.as_path(), t)),
            None,
            dir.as_ref().join("runtime.ucl"),
        )
        .unwrap();
        let live = Live {
            name: Some(ServerName::new("Spoolframe")),
            ..Live::default()
        };
        (
            RuntimeSettings::new(layers, dir.as_ref(), live, RestartMode::InPlace),
            dir,
        )
    }

    /// The settings' writing lock, held: a change or reload waits on it.
    pub(crate) async fn writing_held(
        settings: &RuntimeSettings,
    ) -> tokio::sync::MutexGuard<'_, ()> {
        settings.writing.lock().await
    }

    /// A change run off the caller's task logs in the caller's span, to the caller's
    /// subscriber, from whichever worker runs it: a settings change's
    /// audit line stays with the admin request that made it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_change_off_task_logs_in_the_caller_s_span() {
        use tracing::Instrument as _;
        use tracing::instrument::WithSubscriber as _;
        let captured = crate::test_support::Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .finish();
        let (settings, _dir) = settings(None).await;
        let settings = Arc::new(settings);
        // The span made under the test's subscriber, as a request's is.
        async {
            async {
                settings
                    .off_task(|_| async {
                        tokio::task::yield_now().await;
                        tracing::info!("the change is written");
                    })
                    .await;
            }
            .instrument(tracing::info_span!("admin_request", by = "root"))
            .await;
        }
        .with_subscriber(subscriber)
        .await;
        let log = String::from_utf8(captured.0.lock().clone()).unwrap();
        let line = log
            .lines()
            .find(|l| l.contains("the change is written"))
            .unwrap_or_else(|| panic!("not logged to the caller's subscriber:\n{log}"));
        assert!(line.contains("admin_request{by=\"root\"}"), "{line}");
    }

    /// The catalog's replies' memory is a live setting: a lower limit
    /// reaches the catalog the server serves from at once.
    #[tokio::test]
    async fn the_catalog_replies_memory_limit_is_live() {
        let (settings, _dir) = settings(None).await;
        assert_eq!(settings.catalog().replies().limit(), 64 << 20);
        settings
            .set("catalog.memory_mb", &serde_json::json!(8), "root")
            .await
            .unwrap();
        assert_eq!(settings.catalog().replies().limit(), 8 << 20);
    }

    /// The wizard's progress is a change as any other: made one at a
    /// time with them, so neither writes the runtime layer over the
    /// other's.
    #[tokio::test]
    async fn setup_progress_waits_for_a_change_being_written() {
        let (settings, _dir) = settings(None).await;
        let settings = Arc::new(settings);
        let writing = settings.writing.lock().await;
        let step = tokio::spawn({
            let settings = settings.clone();
            async move { settings.setup_progress(Some("plex"), false, "root").await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!step.is_finished(), "it did not wait for the change");
        drop(writing);
        assert_eq!(step.await.unwrap().unwrap().0, ["plex"]);
    }

    /// A change from an admin RPC waits for the writing lock, and then
    /// writes and syncs the file, off the runtime's workers: a timer on
    /// the one worker still fires while the change waits.
    #[tokio::test(flavor = "current_thread")]
    async fn a_change_waiting_to_be_written_does_not_stop_the_runtime() {
        use std::time::Duration;
        let (settings, _dir) = settings(None).await;
        let settings = Arc::new(settings);
        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let holder = {
            let settings = settings.clone();
            tokio::spawn(async move {
                let _writing = settings.writing.lock().await;
                held_tx.send(()).unwrap();
                tokio::time::sleep(Duration::from_millis(600)).await;
            })
        };
        held_rx.await.unwrap();
        let step = tokio::spawn({
            let settings = settings.clone();
            async move {
                settings
                    .off_task(
                        |s| async move { s.setup_progress(Some("plex"), false, "root").await },
                    )
                    .await
            }
        });
        let started = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_millis(400),
            "the timer waited {waited:?} for the change"
        );
        assert_eq!(step.await.unwrap().unwrap().0, ["plex"]);
        holder.await.unwrap();
    }

    /// The wizard's progress takes only the wizard's steps: anything else,
    /// a reference above all, would be written where the next start
    /// refuses it.
    #[tokio::test]
    async fn setup_progress_takes_only_a_wizard_step() {
        let (settings, _dir) = settings(None).await;
        for step in ["${SF_ENV_SECRET}", "nonsense", ""] {
            assert!(
                settings
                    .setup_progress(Some(step), false, "root")
                    .await
                    .is_err(),
                "{step:?}"
            );
        }
        assert_eq!(settings.setup().0, Vec::<String>::new());
        assert_eq!(
            settings
                .setup_progress(Some("playback"), false, "root")
                .await
                .unwrap()
                .0,
            ["playback"]
        );
    }

    #[tokio::test]
    async fn a_live_setting_reaches_the_running_server_at_once() {
        let (settings, _dir) = settings(None).await;
        let entry = settings
            .set("name", &serde_json::json!("Den"), "root")
            .await
            .unwrap();
        assert_eq!(entry.value, Some(serde_json::json!("Den")));
        assert_eq!(entry.layer, Some(SettingLayer::Runtime));
        assert_eq!(settings.live.name.as_ref().unwrap().get(), "Den");
        settings
            .set("admin.insecure_cookies", &serde_json::json!(true), "root")
            .await
            .unwrap();
        assert!(settings.live.cookies.insecure());
        settings
            .unset("admin.insecure_cookies", "root")
            .await
            .unwrap();
        assert!(!settings.live.cookies.insecure());
    }

    /// MCP (PX-42) is off until turned on, and turns off again at once:
    /// the listener reads the switch at every request.
    #[tokio::test]
    async fn mcp_is_off_by_default_and_switched_live() {
        let (settings, _dir) = settings(None).await;
        assert!(!settings.live.mcp.on());
        let entry = settings
            .set("mcp.enabled", &serde_json::json!(true), "root")
            .await
            .unwrap();
        assert!(!entry.restart_pending);
        assert!(settings.live.mcp.on());
        settings.unset("mcp.enabled", "root").await.unwrap();
        assert!(!settings.live.mcp.on());
    }

    /// The apps allowed to sign in change for the next registration or
    /// sign-in; a pattern that is not one is refused, and the list kept.
    #[tokio::test]
    async fn mcp_s_allowed_redirects_change_live_and_are_checked() {
        let (settings, _dir) = settings(None).await;
        let claude = "http://localhost:4000/callback";
        assert!(settings.live.mcp.redirect_allowed(claude));
        let entry = settings
            .set(
                "mcp.allowed_redirects",
                &serde_json::json!([{ "name": "Agent", "pattern": "https://agent.example/cb" }]),
                "root",
            )
            .await
            .unwrap();
        assert!(!entry.restart_pending);
        assert!(!settings.live.mcp.redirect_allowed(claude));
        assert!(
            settings
                .live
                .mcp
                .redirect_allowed("https://agent.example/cb")
        );
        let refused = settings
            .set(
                "mcp.allowed_redirects",
                &serde_json::json!([{ "name": "Agent", "pattern": "http://agent.example/cb" }]),
                "root",
            )
            .await;
        assert!(refused.is_err());
        assert!(
            settings
                .live
                .mcp
                .redirect_allowed("https://agent.example/cb")
        );
        settings
            .unset("mcp.allowed_redirects", "root")
            .await
            .unwrap();
        assert!(settings.live.mcp.redirect_allowed(claude));
    }

    #[tokio::test]
    async fn watch_rules_change_for_the_next_report_and_keep_what_the_config_does_not_set() {
        use crate::watch::WatchRules;
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-runtime-watch").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let rules = WatchRules {
            throttle: std::time::Duration::from_millis(1),
            ..WatchRules::default()
        };
        let watch = Arc::new(Watch::new(
            store,
            Arc::new(LiveCatalog::default()),
            Arc::new(spoolframe_media::Prober::new(
                spoolframe_media::sandbox::Tool::unconfined("ffprobe"),
                spoolframe_media::Prober::DEFAULT_TIMEOUT,
            )),
            rules,
        ));
        let layers = Layers::from_texts(None, None, dir.as_ref().join("runtime.ucl")).unwrap();
        let live = Live {
            watch: Some(watch.clone()),
            ..Live::default()
        };
        let settings = RuntimeSettings::new(layers, dir.as_ref(), live, RestartMode::InPlace);
        settings
            .set("watch.watched_percent", &serde_json::json!(80), "root")
            .await
            .unwrap();
        assert_eq!(watch.rules().watched_fraction, 0.8);
        assert_eq!(watch.rules().throttle, std::time::Duration::from_millis(1));
    }

    #[tokio::test]
    async fn previews_settings_reach_the_running_server_at_once() {
        use crate::previews::{PreviewSources, When};
        let (mut settings, dir) = settings(None).await;
        let previews = Previews::start(
            &dir.as_ref().join("previews"),
            crate::config::PreviewsConfig::default().settings().unwrap(),
            PreviewSources {
                catalog: Arc::new(LiveCatalog::default()),
                prober: Arc::new(spoolframe_media::Prober::new(
                    spoolframe_media::sandbox::Tool::unconfined("ffprobe"),
                    spoolframe_media::Prober::DEFAULT_TIMEOUT,
                )),
                transcoding: Arc::new(crate::transcode::Transcoding::new(
                    spoolframe_media::sandbox::Tool::unconfined("ffmpeg"),
                    Vec::new(),
                    dir.as_ref().join("encoder-test"),
                )),
                ffmpeg: spoolframe_media::sandbox::Tool::unconfined("ffmpeg"),
                encoding: Default::default(),
            },
        )
        .await
        .unwrap();
        settings.live.previews = Some(previews.clone());
        settings
            .set("previews.when", &serde_json::json!("never"), "root")
            .await
            .unwrap();
        settings
            .set("previews.interval_secs", &serde_json::json!(4), "root")
            .await
            .unwrap();
        settings
            .set("previews.workers", &serde_json::json!(3), "root")
            .await
            .unwrap();
        let now = previews.settings();
        assert_eq!(now.when, When::Never);
        assert_eq!(now.interval, std::time::Duration::from_secs(4));
        assert_eq!(now.workers, 3);
    }

    /// Keyframes read ahead are turned on and off at once.
    #[tokio::test]
    async fn index_ahead_is_turned_on_and_off_at_once() {
        use crate::index_ahead::IndexAhead;
        let (mut settings, _dir) = settings(None).await;
        let walk = crate::ahead::AheadWalk::start(Arc::new(LiveCatalog::default()), None, None);
        let ahead = IndexAhead::start(
            &walk,
            Arc::new(spoolframe_media::Prober::new(
                spoolframe_media::sandbox::Tool::unconfined("ffprobe"),
                spoolframe_media::Prober::DEFAULT_TIMEOUT,
            )),
            Default::default(),
            false,
        );
        settings.live.index_ahead = Some(ahead.clone());
        let entry = settings
            .set("experimental.index_ahead", &serde_json::json!(true), "root")
            .await
            .unwrap();
        assert!(!entry.restart_pending);
        assert!(ahead.on());
        settings
            .set(
                "experimental.index_ahead",
                &serde_json::json!(false),
                "root",
            )
            .await
            .unwrap();
        assert!(!ahead.on());
    }

    /// `subtitles.read_ahead` and `media.warm_next_episode` reach their
    /// next up jobs at once, with no restart.
    #[tokio::test]
    async fn the_next_up_switches_reach_their_jobs_at_once() {
        use crate::next_up::NextUpJob;
        use crate::subtitles::{OcrMode, OcrSettings, Subtitles};
        use spoolframe_media::sandbox::Tool;
        let (mut settings, dir) = settings(None).await;
        let subtitles = Arc::new(
            Subtitles::new(
                spoolframe_media::ocr::Ocr::disabled(),
                Tool::unconfined("ffmpeg"),
                Tool::unconfined("ffprobe"),
                Tool::unconfined("/nonexistent/spoolframe-server"),
                &OcrSettings {
                    mode: OcrMode::IfNotSupported,
                    threads: 1,
                    cache_bytes: 2048 << 20,
                    cache_dir: dir.as_ref().join("subtitles"),
                },
            )
            .unwrap(),
        );
        let catalog: Arc<LiveCatalog> = Arc::new(LiveCatalog::default());
        let ahead = Arc::new(crate::subtitle_ahead::SubtitlesAhead::new(
            crate::subtitle_ahead::Sources {
                catalog: catalog.clone(),
                prober: Arc::new(spoolframe_media::Prober::new(
                    Tool::unconfined("ffprobe"),
                    spoolframe_media::Prober::DEFAULT_TIMEOUT,
                )),
                store: crate::store::Store::open(dir.as_ref())
                    .await
                    .unwrap()
                    .with_clock(crate::clock::Clock::frozen()),
                subtitles,
            },
            true,
        ));
        let warm_up = Arc::new(crate::warm_up::WarmUp::new(true));
        settings.live.subtitles_ahead = Some(ahead.clone());
        settings.live.warm_up = Some(warm_up.clone());
        for (key, on) in [
            ("subtitles.read_ahead", false),
            ("media.warm_next_episode", false),
        ] {
            let entry = settings
                .set(key, &serde_json::json!(on), "root")
                .await
                .unwrap();
            assert!(!entry.restart_pending, "{key}");
        }
        assert_eq!((ahead.on(), warm_up.on()), (false, false));
        settings
            .set("media.warm_next_episode", &serde_json::json!(true), "root")
            .await
            .unwrap();
        assert_eq!((ahead.on(), warm_up.on()), (false, true));
    }

    /// A late decoder check refused under a required sandbox holds: a
    /// later change to any setting, which applies `subtitles.ocr` again,
    /// does not read picture subtitles with that decoder, nor run the
    /// background.
    #[tokio::test]
    async fn a_refused_decoder_check_survives_another_change() {
        use crate::subtitles::{OcrMode, OcrSettings, Subtitles};
        use spoolframe_media::sandbox::Tool;
        let (mut settings, dir) = settings(None).await;
        let decoder = dir.as_ref().join("decoder");
        crate::test_support::write_script(&decoder, "#!/bin/sh\nexit 1\n");
        let subtitles = Arc::new(
            Subtitles::new(
                spoolframe_media::ocr::Ocr::new(Tool::unconfined("tesseract"), ["eng".into()]),
                Tool::unconfined("ffmpeg"),
                Tool::unconfined("ffprobe"),
                Tool::unconfined(decoder),
                &OcrSettings {
                    mode: OcrMode::Never,
                    threads: 1,
                    cache_bytes: 2048 << 20,
                    cache_dir: dir.as_ref().join("subtitles"),
                },
            )
            .unwrap()
            .with_decoder_check(
                dir.as_ref().join("check"),
                dir.as_ref().join("state"),
                true,
            ),
        );
        let background = crate::ocr_ahead::OcrAhead::start(
            &crate::ahead::AheadWalk::start(Arc::new(LiveCatalog::default()), None, None),
            Arc::new(spoolframe_media::Prober::new(
                Tool::unconfined("ffprobe"),
                spoolframe_media::Prober::DEFAULT_TIMEOUT,
            )),
            subtitles.clone(),
            Default::default(),
            true,
        );
        settings.live.subtitles = Some(subtitles.clone());
        settings
            .set("subtitles.ocr", &serde_json::json!("always"), "root")
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while subtitles.decoder_checked().is_none() {
            assert!(std::time::Instant::now() < deadline, "never checked");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        settings
            .set("subtitles.read_ahead", &serde_json::json!(false), "root")
            .await
            .unwrap();
        assert_eq!(subtitles.mode(), OcrMode::Never);
        assert!(!background.on());
    }

    /// `subtitles.ocr` reaches the running server at once, with no
    /// restart; a name it does not know is refused.
    #[tokio::test]
    async fn the_ocr_mode_reaches_the_running_server_at_once() {
        use crate::subtitles::{OcrMode, OcrSettings, Subtitles};
        use spoolframe_media::sandbox::Tool;
        let (mut settings, dir) = settings(None).await;
        // A language to read with: without one the background is off
        // whatever the mode.
        let ocr = spoolframe_media::ocr::Ocr::new(
            Tool::unconfined("/nonexistent/tesseract"),
            ["eng".into()],
        );
        let subtitles = Arc::new(
            Subtitles::new(
                ocr,
                Tool::unconfined("ffmpeg"),
                Tool::unconfined("ffprobe"),
                Tool::unconfined("/nonexistent/spoolframe-server"),
                &OcrSettings {
                    mode: OcrMode::IfNotSupported,
                    threads: 1,
                    cache_bytes: 2048 << 20,
                    cache_dir: dir.as_ref().join("subtitles"),
                },
            )
            .unwrap(),
        );
        settings.live.subtitles = Some(subtitles.clone());
        let background = crate::ocr_ahead::OcrAhead::start(
            &crate::ahead::AheadWalk::start(Arc::new(LiveCatalog::default()), None, None),
            Arc::new(spoolframe_media::Prober::new(
                Tool::unconfined("ffprobe"),
                spoolframe_media::Prober::DEFAULT_TIMEOUT,
            )),
            subtitles.clone(),
            Default::default(),
            true,
        );
        let entry = settings
            .set("subtitles.ocr", &serde_json::json!("never"), "root")
            .await
            .unwrap();
        assert!(!entry.restart_pending);
        assert_eq!(subtitles.mode(), OcrMode::Never);
        // Nothing is read in the background in `never`.
        assert!(!background.on());
        settings
            .set("subtitles.ocr", &serde_json::json!("always"), "root")
            .await
            .unwrap();
        assert_eq!(subtitles.mode(), OcrMode::Always);
        assert!(background.on());
        // `subtitles.cache_mb` too.
        settings
            .set("subtitles.cache_mb", &serde_json::json!(100), "root")
            .await
            .unwrap();
        assert_eq!(subtitles.cache_bytes(), 100 << 20);
        assert!(
            settings
                .set("subtitles.ocr", &serde_json::json!("sometimes"), "root")
                .await
                .is_err()
        );
        assert_eq!(subtitles.mode(), OcrMode::Always);
    }

    /// A token file the server cannot read refuses the change that names
    /// it, as it would refuse the start, and nothing is saved: the setting
    /// keeps saying what the catalog uses. Review 2026-10-11 M24.
    #[tokio::test]
    async fn an_unreadable_plex_token_file_is_refused_not_saved() {
        let (settings, dir) = settings(Some(r#"plex { url = "http://127.0.0.1:32400"; }"#)).await;
        let missing = dir.as_ref().join("no-such-token");
        let refused = settings
            .set(
                "plex.token_file",
                &serde_json::json!(missing.display().to_string()),
                "root",
            )
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("token_file"), "{refused}");
        assert!(!dir.as_ref().join("runtime.ucl").exists());
        let merged = settings.layers().merged();
        assert_eq!(tree::get(&merged, "plex.token_file"), None);
    }

    /// The settings over a first Plex server at :32400 with Cabin, a
    /// second, added at :32401 with token `t-one`; and their secrets.
    async fn with_cabin(file: &str) -> (RuntimeSettings, spoolframe_test_dir::TestDir, Secrets) {
        let (settings, dir) = settings(Some(file)).await;
        let cabin = settings
            .plex_server_add_from(
                &settings.layers(),
                "http://127.0.0.1:32401",
                Some("t-one"),
                "Cabin",
                "a",
            )
            .await
            .unwrap();
        assert_eq!(cabin, "cabin");
        let secrets = Secrets::new(dir.as_ref());
        (settings, dir, secrets)
    }

    const PLEX: &str = r#"plex { url = "http://127.0.0.1:32400"; }"#;

    fn conflict<T: std::fmt::Debug>(result: &Result<T, crate::libraries::LibraryError>) -> bool {
        matches!(
            result,
            Err(crate::libraries::LibraryError::Change(
                ChangeError::Conflict { .. }
            ))
        )
    }

    async fn token(secrets: &Secrets, server: &str) -> Option<String> {
        secrets.get(&plex_token_secret(server)).await.unwrap()
    }

    /// A Plex server added from a list that has changed since is refused,
    /// and writes no token.
    #[tokio::test]
    async fn a_plex_server_added_from_a_stale_list_is_refused() {
        let (settings, _dir) = settings(Some(PLEX)).await;
        let base = settings.layers();
        settings
            .plex_server_add_from(&base, "http://127.0.0.1:32401", Some("t-one"), "Cabin", "a")
            .await
            .unwrap();
        let second = settings
            .plex_server_add_from(&base, "http://127.0.0.1:32402", Some("t-two"), "Cabin", "b")
            .await;
        assert!(conflict(&second), "{second:?}");
        let secrets = Secrets::new(_dir.as_ref());
        assert_eq!(token(&secrets, "cabin").await.as_deref(), Some("t-one"));
        let servers = settings.layers().config().unwrap().plex.unwrap().servers;
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].url, "http://127.0.0.1:32401");
    }

    /// A server is added only under an id no server has, whatever the
    /// keys it saves; refused, it writes no token.
    #[tokio::test]
    async fn a_plex_server_is_never_added_under_an_id_in_use() {
        let (settings, _dir, secrets) = with_cabin(PLEX).await;
        let base = settings.layers();
        let list = tree::get(&base.merged(), "plex.servers").cloned();
        let refused = settings
            .add_plex_server(
                &base,
                "cabin",
                Some("t-two"),
                "b",
                vec![("plex.servers", list)],
            )
            .await;
        assert!(
            matches!(refused, Err(ChangeError::Conflict { .. })),
            "{refused:?}"
        );
        assert_eq!(token(&secrets, "cabin").await.as_deref(), Some("t-one"));
    }

    /// An add whose settings are refused as they are saved takes its
    /// token back with it.
    #[tokio::test]
    async fn a_refused_plex_server_add_keeps_no_token() {
        let (settings, _dir, secrets) = with_cabin(
            r#"plex { url = "http://127.0.0.1:32400"; } admin { public_url = "https://tv.example.org"; }"#,
        )
        .await;
        let base = settings.layers();
        let list = tree::get(&base.merged(), "plex.servers").cloned();
        let refused = settings
            .add_plex_server(
                &base,
                "den",
                Some("t-den"),
                "b",
                vec![
                    ("plex.servers", list),
                    ("admin.insecure_cookies", Some(tree::Value::Bool(true))),
                ],
            )
            .await;
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(token(&secrets, "den").await, None);
    }

    /// A server added with no token has none, though a token was kept
    /// under its id from before.
    #[tokio::test]
    async fn a_plex_server_added_without_a_token_has_none() {
        let (settings, dir) = settings(Some(PLEX)).await;
        let secrets = Secrets::new(dir.as_ref());
        secrets
            .set(&plex_token_secret("cabin"), "left")
            .await
            .unwrap();
        settings
            .plex_server_add_from(
                &settings.layers(),
                "http://127.0.0.1:32401",
                None,
                "Cabin",
                "a",
            )
            .await
            .unwrap();
        assert_eq!(token(&secrets, "cabin").await, None);
    }

    /// A token is kept for the server it was got for: once another server
    /// has the id, it is refused and the token there stays.
    #[tokio::test]
    async fn a_token_is_kept_only_for_the_server_at_its_url() {
        let (settings, _dir, secrets) = with_cabin(PLEX).await;
        let elsewhere = settings
            .plex_server_set_token_at("cabin", "http://127.0.0.1:32409", "t-two", "b")
            .await;
        assert!(conflict(&elsewhere), "{elsewhere:?}");
        assert_eq!(token(&secrets, "cabin").await.as_deref(), Some("t-one"));
        settings
            .plex_server_set_token_at("cabin", "http://127.0.0.1:32401/", "t-two", "b")
            .await
            .unwrap();
        assert_eq!(token(&secrets, "cabin").await.as_deref(), Some("t-two"));
    }

    /// A removed server's token goes with it.
    #[tokio::test]
    async fn a_removed_plex_server_s_token_goes_with_it() {
        let (settings, _dir, secrets) = with_cabin(PLEX).await;
        settings.plex_server_remove("cabin", "a").await.unwrap();
        assert_eq!(token(&secrets, "cabin").await, None);
    }

    /// A path mapping edit worked out from a list that has changed since
    /// is refused, and the server added meanwhile is kept.
    #[tokio::test]
    async fn path_mappings_from_a_stale_server_list_are_refused() {
        let (settings, _dir) = settings(Some(r#"plex { url = "http://127.0.0.1:32400"; }"#)).await;
        settings
            .plex_server_add_from(
                &settings.layers(),
                "http://127.0.0.1:32401",
                None,
                "Cabin",
                "a",
            )
            .await
            .unwrap();
        let cabin = settings.layers();
        settings
            .plex_server_add_from(&cabin, "http://127.0.0.1:32402", None, "Den", "a")
            .await
            .unwrap();
        let stale = settings
            .plex_server_set_paths_from(&cabin, "cabin", Vec::new(), "b")
            .await;
        assert!(
            matches!(
                stale,
                Err(crate::libraries::LibraryError::Change(
                    ChangeError::Conflict { .. }
                ))
            ),
            "{stale:?}"
        );
        let servers = settings.layers().config().unwrap().plex.unwrap().servers;
        assert_eq!(servers.len(), 2, "{servers:?}");
    }

    /// An edit worked out from settings that changed before it was saved
    /// is refused, not written over the other: two admins renaming
    /// libraries at once lost one rename. Review 2026-10-11 M25.
    #[tokio::test]
    async fn an_edit_from_stale_settings_is_refused() {
        let (settings, _dir) = settings(None).await;
        let base = settings.layers();
        settings
            .change_keys_from(
                &base,
                "name",
                "a",
                vec![("name", Some(tree::Value::String("First".into())))],
            )
            .await
            .unwrap();
        let stale = settings
            .change_keys_from(
                &base,
                "name",
                "b",
                vec![("name", Some(tree::Value::String("Second".into())))],
            )
            .await;
        assert!(
            matches!(stale, Err(ChangeError::Conflict { .. })),
            "{stale:?}"
        );
        assert_eq!(
            tree::get(&settings.layers().merged(), "name"),
            Some(&tree::Value::String("First".into()))
        );
        // From the settings as they are now, it is saved.
        let base = settings.layers();
        settings
            .change_keys_from(
                &base,
                "name",
                "b",
                vec![("name", Some(tree::Value::String("Second".into())))],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn sign_in_providers_follow_their_setting_at_once() {
        let (mut settings, _dir) = settings(Some(
            r#"admin { public_url = "https://media.example.org"; }"#,
        ))
        .await;
        let oidc = Arc::new(crate::oidc::Oidc::new(
            Some("https://media.example.org"),
            None,
        ));
        settings.live.oidc = Some(oidc.clone());
        let provider = serde_json::json!([{
            "name": "Pocket ID",
            "issuer": "https://id.example.org",
            "client_id": "spoolframe",
        }]);
        let entry = settings.set("auth.oidc", &provider, "root").await.unwrap();
        assert_eq!(entry.apply, SettingApply::Live);
        assert_eq!(oidc.names(), ["Pocket ID"]);
        settings.unset("auth.oidc", "root").await.unwrap();
        assert!(oidc.names().is_empty());
        // One the server would refuse is refused here, saying why.
        let refused = settings
            .set(
                "auth.oidc",
                &serde_json::json!([{ "name": "A", "issuer": "http://id.example.org", "client_id": "x" }]),
                "root",
            )
            .await.unwrap_err();
        assert!(
            refused.to_string().contains("not an https URL"),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn the_metrics_endpoint_follows_its_settings_at_once() {
        let (mut settings, _dir) = settings(None).await;
        let metrics = Arc::new(crate::metrics::Metrics::default());
        settings.live.metrics = Some(metrics.clone());
        let entry = settings
            .set("admin.metrics", &serde_json::json!(true), "root")
            .await
            .unwrap();
        assert_eq!(entry.apply, SettingApply::Live);
        assert!(metrics.access().enabled());
        settings
            .set(
                "admin.metrics_from",
                &serde_json::json!("10.0.0.0/8"),
                "root",
            )
            .await
            .unwrap();
        assert!(metrics.access().allows("10.9.8.7".parse().unwrap()));
        assert!(!metrics.access().allows("127.0.0.1".parse().unwrap()));
        settings.unset("admin.metrics", "root").await.unwrap();
        assert!(!metrics.access().enabled());
    }

    /// The OTLP endpoint's credentials are never logged nor in `config
    /// show`; the settings API hands them to the admin, who edits them.
    #[tokio::test]
    async fn an_otlp_endpoint_s_credentials_are_never_logged_or_shown() {
        if !alone(
            module_path!(),
            "an_otlp_endpoint_s_credentials_are_never_logged_or_shown",
        ) {
            return;
        }
        let (settings, _dir) = settings(None).await;
        let (logged, _guard) = {
            let ring = Arc::new(crate::logs::LogRing::default());
            use tracing_subscriber::layer::SubscriberExt as _;
            let subscriber =
                tracing_subscriber::registry().with(crate::logs::RingLayer(ring.clone()));
            (ring, tracing::subscriber::set_default(subscriber))
        };
        let endpoint = "https://grafana:s3cr3t@otlp.example/otlp";
        let entry = settings
            .set(
                "telemetry.otlp.endpoint",
                &serde_json::json!(endpoint),
                "root",
            )
            .await
            .unwrap();
        assert_eq!(entry.value, Some(serde_json::json!(endpoint)));
        let page = logged.page(&Default::default());
        assert!(
            page.lines
                .iter()
                .any(|l| l.text.contains("https://***@otlp.example/otlp")),
            "{page:?}"
        );
        assert!(
            page.lines.iter().all(|l| !l.text.contains("s3cr3t")),
            "{page:?}"
        );
        let shown = settings.layers().show(settings.secrets());
        assert!(!shown.contains("s3cr3t"), "{shown}");
    }

    #[tokio::test]
    async fn otlp_headers_are_never_logged_shown_or_returned() {
        if !alone(
            module_path!(),
            "otlp_headers_are_never_logged_shown_or_returned",
        ) {
            return;
        }
        let (settings, _dir) = settings(None).await;
        let (logged, _guard) = {
            let ring = Arc::new(crate::logs::LogRing::default());
            use tracing_subscriber::layer::SubscriberExt as _;
            let subscriber =
                tracing_subscriber::registry().with(crate::logs::RingLayer(ring.clone()));
            (ring, tracing::subscriber::set_default(subscriber))
        };
        settings
            .set(
                "telemetry.otlp.headers",
                &serde_json::json!({ "authorization": "Bearer s3cr3t" }),
                "root",
            )
            .await
            .unwrap();
        let page = logged.page(&Default::default());
        assert!(
            page.lines
                .iter()
                .any(|l| l.text.contains("telemetry.otlp.headers")),
            "{page:?}"
        );
        assert!(
            page.lines.iter().all(|l| !l.text.contains("s3cr3t")),
            "{page:?}"
        );
        // Nor returned, nor shown: only that it is set.
        let entry = settings.entry_for("telemetry.otlp.headers").await.unwrap();
        assert!(entry.set && entry.secret && entry.value.is_none());
        let all = serde_json::to_string(&settings.settings().await).unwrap();
        assert!(!all.contains("s3cr3t"), "{all}");
        let shown = settings.layers().show(settings.secrets());
        assert!(shown.contains("telemetry.otlp.headers = (set);"), "{shown}");
        assert!(!shown.contains("s3cr3t"), "{shown}");
    }

    /// A list of apps allowed to sign in that does not load when settings
    /// are applied (the file holds one no change checked) is logged at
    /// error level, and the list in force is kept. Loading the settings
    /// checks the list, so it is that check that says so; the list's own
    /// read in `apply` logs too, should the two ever part ways.
    #[tokio::test]
    async fn an_allowed_redirects_list_that_does_not_load_is_logged_and_kept() {
        if !alone(
            module_path!(),
            "an_allowed_redirects_list_that_does_not_load_is_logged_and_kept",
        ) {
            return;
        }
        let file = r#"mcp { allowed_redirects = [{ name = "Agent"; pattern = "http://agent.example/cb"; }]; }"#;
        let (settings, _dir) = settings(Some(file)).await;
        let (logged, _guard) = {
            let ring = Arc::new(crate::logs::LogRing::default());
            use tracing_subscriber::layer::SubscriberExt as _;
            let subscriber =
                tracing_subscriber::registry().with(crate::logs::RingLayer(ring.clone()));
            (ring, tracing::subscriber::set_default(subscriber))
        };
        // A change that applies every setting without checking them all:
        // the Plex token, a secret.
        settings
            .set_server_token(FIRST_PLEX_SERVER, None, Some("token"), "root")
            .await
            .unwrap();
        let page = logged.page(&Default::default());
        assert!(
            page.lines
                .iter()
                .any(|l| l.level == spoolframe_admin_api::LogLevel::Error
                    && l.text.contains("mcp.allowed_redirects")),
            "{page:?}"
        );
        assert!(
            settings
                .live
                .mcp
                .redirect_allowed("http://localhost:4000/callback"),
            "the list in force was not kept"
        );
    }

    #[tokio::test]
    async fn the_log_buffer_follows_its_size_at_once() {
        let (mut settings, _dir) = settings(None).await;
        let logs = Arc::new(crate::logs::LogRing::default());
        settings.live.logs = Some(logs.clone());
        settings
            .set("logs.buffer_lines", &serde_json::json!(50), "root")
            .await
            .unwrap();
        assert_eq!(logs.capacity(), 50);
        settings.unset("logs.buffer_lines", "root").await.unwrap();
        assert_eq!(logs.capacity(), 5000);
    }

    #[tokio::test]
    async fn a_restart_setting_is_saved_and_flagged() {
        let (settings, dir) = settings(None).await;
        let entry = settings
            .set("network.port", &serde_json::json!(7440), "root")
            .await
            .unwrap();
        assert_eq!(entry.apply, SettingApply::Restart);
        assert!(entry.restart_pending);
        // Before the restart: no port was set at start (a free one is
        // picked); after it, 7440.
        assert_eq!(entry.running, None);
        assert_eq!(entry.value, Some(serde_json::json!(7440)));
        let saved = std::fs::read_to_string(dir.as_ref().join("runtime.ucl")).unwrap();
        assert!(saved.contains("port = 7440;"), "{saved}");
        let entry = settings
            .set("network.mdns", &serde_json::json!(false), "root")
            .await
            .unwrap();
        assert_eq!(entry.running, Some(serde_json::json!(true)));
        assert_eq!(entry.value, Some(serde_json::json!(false)));
        // Back to what the server started with: nothing waits.
        let entry = settings.unset("network.port", "root").await.unwrap();
        assert!(!entry.restart_pending);
        assert_eq!(entry.running, None);
    }

    /// P8-01: federation waits for a restart, as the endpoint's ALPNs are
    /// fixed when it binds.
    #[tokio::test]
    async fn federation_waits_for_a_restart() {
        let (settings, _dir) = settings(None).await;
        let entry = settings
            .set("experimental.federation", &serde_json::json!(true), "root")
            .await
            .unwrap();
        assert_eq!(entry.apply, SettingApply::Restart);
        assert!(entry.restart_pending);
        assert_eq!(entry.running, Some(serde_json::json!(false)));
    }

    /// HTTP playback (PX-49) is set from the web UI as from the CLI: a
    /// listen address waits for a restart, and one that is not an IP
    /// address and a port is refused, nothing saved.
    #[tokio::test]
    async fn http_playback_is_set_for_the_next_start_and_checked() {
        let (settings, dir) = settings(None).await;
        let entry = settings
            .set(
                "http_playback.listen",
                &serde_json::json!("[::]:7422"),
                "root",
            )
            .await
            .unwrap();
        assert!(entry.restart_pending);
        assert_eq!(entry.running, None);
        assert_eq!(entry.value, Some(serde_json::json!("[::]:7422")));
        let refused = settings
            .set(
                "http_playback.listen",
                &serde_json::json!("media:7422"),
                "root",
            )
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("http_playback.listen"),
            "{refused}"
        );
        let saved = std::fs::read_to_string(dir.as_ref().join("runtime.ucl")).unwrap();
        assert!(saved.contains("[::]:7422"), "{saved}");
        assert!(!saved.contains("media:7422"), "{saved}");
    }

    /// Without a supervisor a restart is still asked for: the server
    /// starts itself again in place.
    #[tokio::test]
    async fn an_unsupervised_restart_is_asked_for() {
        let (settings, _dir) = settings(None).await;
        settings.restart("root");
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            settings.restart_requested(),
        )
        .await
        .expect("the restart is asked for");
    }

    #[tokio::test]
    async fn plex_comes_and_goes_with_its_settings() {
        let (settings, _dir) = settings(None).await;
        assert!(settings.live.catalog.plex().is_none());
        settings
            .set("plex.url", &serde_json::json!("http://127.0.0.1:9"), "root")
            .await
            .unwrap();
        let plex = settings.live.catalog.plex().expect("set up");
        assert_eq!(plex.base_url(), "http://127.0.0.1:9");
        settings.unset("plex.url", "root").await.unwrap();
        assert!(settings.live.catalog.plex().is_none());
    }

    #[tokio::test]
    async fn the_token_is_kept_as_a_secret_and_never_shown() {
        let (settings, dir) = settings(Some(r#"plex { url = "http://127.0.0.1:9"; }"#)).await;
        let entry = settings
            .set(PLEX_TOKEN, &serde_json::json!("s3cr3t-t0ken"), "root")
            .await
            .unwrap();
        assert!(entry.secret && entry.set);
        assert_eq!(entry.value, None);
        assert_eq!(
            settings
                .secrets()
                .get(PLEX_TOKEN_SECRET)
                .await
                .unwrap()
                .as_deref(),
            Some("s3cr3t-t0ken")
        );
        // Not in the runtime layer, nor in what the API answers.
        assert!(!dir.as_ref().join("runtime.ucl").exists());
        let all = serde_json::to_string(&settings.settings().await).unwrap();
        assert!(!all.contains("s3cr3t"), "{all}");
        assert!(matches!(
            settings
                .set(PLEX_TOKEN, &serde_json::json!(""), "root")
                .await,
            Err(ChangeError::Secret { .. })
        ));
        let entry = settings.unset(PLEX_TOKEN, "root").await.unwrap();
        assert!(!entry.set);
    }

    #[tokio::test]
    async fn a_locked_key_shows_its_lock_and_is_not_changed() {
        let (settings, _dir) = settings(Some(r#"locked = true; name = "Nimble";"#)).await;
        let entry = settings.entry_for("name").await.unwrap();
        assert!(entry.locked);
        assert_eq!(entry.layer, Some(SettingLayer::File));
        let refused = settings
            .set("name", &serde_json::json!("Den"), "root")
            .await
            .unwrap_err();
        assert!(
            matches!(refused, ChangeError::Setting(SettingError::Locked { .. })),
            "{refused}"
        );
        assert_eq!(settings.live.name.as_ref().unwrap().get(), "Spoolframe");
    }

    #[tokio::test]
    async fn an_unlocked_file_value_is_overridden_and_named() {
        let (settings, _dir) = settings(Some(r#"name = "Nimble";"#)).await;
        let entry = settings
            .set("name", &serde_json::json!("Den"), "root")
            .await
            .unwrap();
        assert_eq!(entry.overrides, Some(serde_json::json!("Nimble")));
        assert!(!entry.locked);
    }
}
