//! What the binary runs once its command line is read (RFC-016 step 27):
//! [`serve`] sets up the log, finds the state directory and the config,
//! and runs the server or the command the [`Options`] say; `run` and its
//! helpers start, reload and stop the server. `main` keeps the clap types,
//! the allocator and the steps before any runtime starts.

use std::fmt::Write as _;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::admin::{self, Admin, CookiePolicy, SetupCode, StatusSource};
use crate::app_passkeys::AppPasskeys;
use crate::artwork::ArtworkCache;
use crate::auth::Auth;
use crate::backup::cli::{self as backup_cli, PasswordFrom};
use crate::backup::{Backups, KdfParams};
use crate::catalog::{Composite, LiveCatalog, PlexSource};
use crate::config::layers::{DEFAULTS, Layers, Locations};
use crate::config::secrets::Secrets;
use crate::config::{ServerConfig, WatchSyncConfig};
use crate::connected::Connected;
use crate::downloads::{DownloadSources, Downloads};
use crate::encode::job::Jobs;
use crate::files::run_blocking;
use crate::identity;
use crate::index_ahead::IndexAhead;
use crate::logs::{self, LogRing, RingLayer};
use crate::media_sandbox::{Check, SandboxState};
use crate::metrics::Metrics;
use crate::network::{Server, ServerName, Services};
use crate::oauth::McpSwitch;
use crate::oidc::Oidc;
use crate::optimized::{Pool, PoolSources};
use crate::passkeys::Passkeys;
use crate::playback::Playbacks;
use crate::playback_debug::PlaybackDebug;
use crate::plex_accounts::{PlexAccounts, configured_owner};
use crate::plex_sync::{StartedAfter, WatchSync};
use crate::previews::{self, PreviewSources, Previews};
use crate::runtime::{self, Live, RuntimeSettings, reload};
use crate::sealing::Keyring;
use crate::store::Store;
use crate::subtitle_downloads::SubtitleDownloads;
use crate::subtitle_sync::{FfmpegSpeech, SubtitleTimings};
use crate::subtitles::Subtitles;
use crate::telemetry::{self, OtelLayer, Swap, Telemetry};
use crate::transcode::{self, Transcoding};
use crate::watch::Watch;
use anyhow::{Context, Result, bail};
use spoolframe_admin_api::RestartMode;
use spoolframe_catalog::{Catalog, CatalogError};
use spoolframe_media::Prober;
use spoolframe_media::bitmap::Budget;
use spoolframe_media::decode;
use spoolframe_media::gpus;
use spoolframe_media::harden;
use spoolframe_media::ocr::Ocr;
use spoolframe_media::sandbox::{self, NotShown, Sandbox, Tool};
use spoolframe_plex::{Failures, LibraryPaths, Scope};
use spoolframe_types::MediaId;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::admin_cli;
use crate::options::{self, Access, Options, Relay};

/// How many items per library the startup check samples.
const STARTUP_SAMPLE: u32 = 5;

/// The target of this module's lines: the binary's crate root, where
/// `main` logged them before RFC-016 step 27 moved them here, so a filter
/// (`spoolframe_server=debug,spoolframe_server::=off`) and the Logs page
/// see them as they did.
const TARGET: &str = "spoolframe_server";

/// Dropped, the lines logged so far are written to stderr
/// ([`logs::flush`]), waiting [`logs::STOP_WAIT`] at most.
pub struct FlushLog;

impl Drop for FlushLog {
    fn drop(&mut self) {
        logs::flush(logs::STOP_WAIT);
    }
}

/// What `main` did to harden the process, said once the log is up.
fn log_hardened(hardened: &harden::Filter) {
    const FLAGS: &str = "not dumpable (its /proc is root's), no new privileges, no core dumps";
    match hardened {
        harden::Filter::Loaded => tracing::debug!(target: TARGET,
            "the server's process is hardened: {FLAGS}, and a seccomp filter refuses the \
             calls it never makes"
        ),
        harden::Filter::Kept => tracing::debug!(target: TARGET,
            "the server's process is hardened: {FLAGS}, and its seccomp filter is kept from \
             before the restart"
        ),
        harden::Filter::Unavailable(reason) => tracing::warn!(target: TARGET,
            reason,
            "the server's process is hardened: {FLAGS}, but there is no seccomp filter for \
             this machine"
        ),
    }
}

/// Run this binary again in this process, as it was started: the same
/// PID, arguments, environment and standard streams, so a pipe the log
/// goes to (`| tee`) keeps receiving it. Every other descriptor the server
/// opened is close-on-exec, so the exec frees its ports for the new
/// server. `exe` is the path the binary was started from, so a binary
/// rebuilt there since is the one that runs. The environment gains one
/// variable: the seccomp filter survives the exec, and the new start
/// keeps it rather than load a second copy (PX-31). Returns only to exit,
/// non-zero, when the exec fails.
pub fn restart_in_place(exe: std::io::Result<PathBuf>, args: &[std::ffi::OsString]) -> ! {
    use std::os::unix::process::CommandExt as _;
    reap_children();
    let failed = match exe {
        Ok(exe) => {
            tracing::warn!(target: TARGET,
                exe = %exe.display(),
                pid = std::process::id(),
                "restarting in place"
            );
            let mut command = std::process::Command::new(&exe);
            if let Some((arg0, rest)) = args.split_first() {
                command.arg0(arg0).args(rest);
            }
            harden::keep_across_exec(&mut command);
            // The lines so far written before the exec replaces the
            // process, and with it the stderr thread.
            logs::flush(logs::STOP_WAIT);
            command.exec()
        }
        Err(e) => {
            logs::flush(logs::STOP_WAIT);
            e
        }
    };
    // The log's thread is gone: straight to stderr, as main may.
    eprintln!("cannot run the server again in place: it has stopped: {failed}");
    std::process::exit(1)
}

/// Reap the media tools killed as the runtime stopped, waiting up to two
/// seconds for them to go: after the exec nothing would, and each would
/// stay a zombie.
#[expect(
    clippy::disallowed_methods,
    reason = "runs after the runtime is shut down, before the exec"
)]
fn reap_children() {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let mut status = 0;
        // SAFETY: waitpid(2) with a valid pointer to an int.
        match unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } {
            reaped if reaped > 0 => {}
            0 if std::time::Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            // None left (ECHILD), or one still running after the wait.
            _ => return,
        }
    }
}

/// `decode-subtitle`: the track on standard input decoded within the
/// default budget, its pictures written, its index printed. A failure is
/// one line on stderr, which the server reports, and exit status 1.
#[expect(
    clippy::disallowed_methods,
    reason = "the decode-subtitle child, before any runtime starts"
)]
pub fn decode_subtitle(format: decode::Format, pictures: &Path, from_file_start: bool) -> ! {
    let decoded = decode::decode(
        format,
        from_file_start,
        std::io::stdin().lock(),
        pictures,
        &Budget::DEFAULT,
    );
    let printed = decoded.and_then(|times| {
        use std::io::Write as _;
        let mut out = std::io::stdout().lock();
        out.write_all(decode::index(&times).as_bytes())
            .and_then(|()| out.flush())
            .map_err(|e| format!("cannot write the index: {e}"))
    });
    match printed {
        Ok(()) => std::process::exit(0),
        Err(reason) => {
            eprintln!("{reason}");
            std::process::exit(1)
        }
    }
}

/// `relay run` or `relay id` (P6-04): a relay of the operator's own,
/// from its `config` file, as the key in `state_dir`.
/// Run as root, `owner` acts as the state directory's owner while the key
/// is read or made there, and is left before the relay runs.
async fn relay(
    command: Relay,
    config: Option<PathBuf>,
    state_dir: &Path,
    mut owner: Option<crate::backup::owner::AsOwner>,
) -> Result<()> {
    use crate::backup::owner::OpenedDir;
    use crate::own_relay;
    // Key preparation does file and directory I/O, and syncs: on the
    // blocking pool. The owner's ids are the process's, not a thread's.
    let key = {
        let state_dir = state_dir.to_owned();
        tokio::task::spawn_blocking(move || -> Result<_> {
            // Acting as another user, root opens the directory first, and
            // the owner works in it through that: the owner may not pass
            // through the directories above it. A DynamicUser unit's state
            // directory is under /var/lib/private, root's with mode 0700.
            // It is the owner's, so it is there already, and nothing is
            // made as root.
            #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
            let dir = if let Some(owner) = owner.as_mut()
                && let Some(uid) = owner.acting_as()
            {
                owner
                    .as_root(|| OpenedDir::for_owner(&state_dir, uid))?
                    .with_context(|| format!("cannot open {}", state_dir.display()))?
            } else {
                std::fs::create_dir_all(&state_dir)
                    .with_context(|| format!("cannot make {}", state_dir.display()))?;
                OpenedDir::by_path(&state_dir)
            };
            // A state directory of its own, never a server's, is checked
            // there.
            #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
            let key =
                own_relay::key_in(&dir, crate::sealing::Delivery::from_credentials_directory)?;
            drop(dir);
            drop(owner);
            Ok(key)
        })
        .await??
    };
    if command == Relay::Id {
        println!("{}", key.public());
        return Ok(());
    }
    let path = config.context("relay run needs --config: a spoolframe.relay.v1 file")?;
    let text = tokio::fs::read_to_string(&path)
        .await
        .with_context(|| format!("cannot read {}", path.display()))?;
    let settings = own_relay::RelayConfig::parse(&text)
        .with_context(|| format!("{} is not a relay config", path.display()))?;
    for warning in settings.warnings() {
        tracing::warn!(target: TARGET, "{warning}");
    }
    let server = own_relay::spawn(&settings, key.clone(), state_dir).await?;
    tracing::info!(target: TARGET,
        key = %key.public(),
        http = ?server.http_addr(),
        https = ?server.https_addr(),
        owner = settings.access.owner,
        friends = settings.access.friends,
        everyone = settings.access.everyone,
        server = %settings.server.id.fmt_short(),
        "relay listening"
    );
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let stop = async {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    };
    own_relay::run_until(server, stop).await?;
    Ok(())
}

/// Run what `opts` say. `Some` when the server stopped to restart, and
/// how it is to start again.
pub async fn serve(mut opts: Options, hardened: harden::Filter) -> Result<Option<RestartMode>> {
    let level = match opts.verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    // SPOOLFRAME_LOG overrides the level with a full filter
    // expression, e.g. `SPOOLFRAME_LOG=spoolframe_server=trace`; its
    // `spoolframe_server` directives reach the crates the server's
    // modules move to as well (RFC-016).
    let filter = std::env::var("SPOOLFRAME_LOG")
        .map(|filter| EnvFilter::new(logs::split_targets(&filter)))
        .unwrap_or_else(|_| EnvFilter::new(logs::default_filter(level)));
    // Logs go to stderr: stdout is the output of `id`, `media probe` and
    // `plex check-paths`, and must stay parseable.
    // And into memory for the web UI's Logs page (P3-14): the same lines,
    // under the same filter.
    let ring = Arc::new(LogRing::default());
    // And, once telemetry.otlp names a collector, to it (P3-14): a slot
    // filled and emptied as the setting changes.
    let (otlp, slot) = tracing_subscriber::reload::Layer::new(None::<OtelLayer>);
    let swap: Swap = Box::new(move |layer| {
        if let Err(e) = slot.reload(layer) {
            tracing::warn!(target: TARGET, error = %e, "cannot change the OTLP export's layer");
        }
    });
    // Spans go to the export's tracer, swapped as the setting changes,
    // through a layer that stays: one in the slot cannot be downcast to.
    let tracer = telemetry::Tracer::default();
    tracing_subscriber::registry()
        .with(otlp)
        .with(telemetry::spans_layer(&tracer))
        .with(filter)
        .with(logs::text_layer(
            // From a thread of its own: a task that logs never waits on
            // stderr (review R3-7). main flushes it before it ends.
            logs::stderr(),
            logs::colours(
                std::io::stderr().is_terminal(),
                std::env::var_os("NO_COLOR").as_deref(),
            ),
        ))
        .with(RingLayer(ring.clone()))
        .init();
    log_hardened(&hardened);

    if let Some(options::Command::ConfigDefaults) = opts.command {
        print!("{DEFAULTS}");
        return Ok(None);
    }
    let access = opts
        .command
        .as_ref()
        .map_or(Access::Server, options::Command::access);
    // A relay reads no server config: its own file, and its key.
    let locations = if matches!(opts.command, Some(options::Command::Relay(_))) {
        Locations::from_env(opts.state_dir, None)?
    } else {
        Locations::from_env(opts.state_dir, opts.config.clone())?
    };
    // A server run as root over a folder another user owns stops before
    // it touches it, saying how to fix it: root makes nothing there, and
    // would otherwise fail on the first file it made.
    if opts.command.is_none() {
        let state_dir = locations.state_dir.clone();
        run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let refused = crate::backup::owner::refuse_root_server(&state_dir);
            refused
        })
        .await
        .map_err(anyhow::Error::msg)?;
    }
    // `secrets seal` under `off`, with no sealed key to take out of use,
    // has nothing to do in the state directory: the server keeps its key
    // plain and wraps what is in the clear itself. So it is not refused
    // for a state directory under a folder that is not root's alone (a
    // home directory), as it would be below, failing the seal unit and
    // with it the server's start.
    if let Some(options::Command::SecretsSeal) = &opts.command {
        let nothing = {
            let (locations, credential) = (locations.clone(), opts.credential.clone());
            run_blocking(move || -> Result<_> {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let mode = Layers::provided_sealing(&locations)?;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let nothing = crate::sealing::seal::nothing_to_do(mode, &credential);
                let nothing =
                    nothing.with_context(|| format!("cannot look for {}", credential.display()))?;
                Ok(nothing)
            })
            .await?
        };
        if nothing {
            println!(
                "secrets.sealing = off, and there is no sealed master key at {}: nothing to do.",
                opts.credential.display()
            );
            return Ok(None);
        }
    }
    // Root acts on the state directory only by a path no one but root
    // can change (RFC-012): its real one, every directory above it
    // root's alone. Who owns it, and so who root acts as, is decided
    // there. The server run as root too: it acts there as root, so the
    // directory itself is root's alone as well.
    let state_dir = &match access {
        Access::StateDir { .. } | Access::RootOnly | Access::Server if crate::files::is_root() => {
            let state_dir = locations.state_dir.clone();
            run_blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let pinned = crate::backup::owner::pinned(&state_dir);
                pinned.with_context(|| format!("cannot act on {}", state_dir.display()))
            })
            .await?
        }
        _ => locations.state_dir.clone(),
    };
    // Root's steps first, as root: for a command that opens the secrets,
    // the sealed master key (RFC-013), from root's own store through
    // systemd-creds' pipes. Not run as root, it cannot open it, and says
    // so where that matters (identity restore). The server is given it
    // by systemd.
    let credential = opts.credential.clone();
    let sealed = {
        let credential = credential.clone();
        run_blocking(move || match access {
            Access::StateDir {
                opens_master_key: true,
            } if crate::files::is_root() => {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let given =
                    crate::sealing::give_from(&credential, &crate::sealing::sealer::SystemdCreds);
                given
            }
            Access::StateDir {
                opens_master_key: true,
            } => {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let found = crate::sealing::look_for(&credential);
                found
            }
            _ => crate::sealing::Delivery::Absent,
        })
        .await
    };
    // Then, once, the state directory's owner (RFC-012), for every
    // command that touches it: nothing there is followed as root. A
    // root step after this is an explicit `as_root`.
    // `relay run` as root over another user's directory is refused
    // first, from the pinned directory's owner, before root tries to act
    // as anyone: the relay would serve as root.
    if let Some(options::Command::Relay(Relay::Run)) = &opts.command {
        let acting_as = {
            let state_dir = state_dir.clone();
            run_blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let acting_as = crate::backup::owner::acts_as(&state_dir);
                acting_as.with_context(|| format!("cannot tell who owns {}", state_dir.display()))
            })
            .await?
        };
        crate::own_relay::refuse_root_run(state_dir, acting_as).map_err(anyhow::Error::msg)?;
    }
    // The owner's ids are the process's, not a thread's: entered on the
    // blocking pool, they hold for the whole command.
    let mut owner = match access {
        Access::StateDir { .. } => {
            let state_dir = state_dir.clone();
            Some(
                run_blocking(move || {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (run_blocking)"
                    )]
                    let owner = backup_cli::as_owner(&state_dir);
                    owner
                })
                .await?,
            )
        }
        _ => None,
    };
    // What recovers a server, or seals its key before each start, reads
    // no layer it does not need: a runtime layer that does not load is
    // what a restore replaces, and the seal unit has none of the
    // server's environment.
    match opts.command {
        Some(options::Command::BackupOpen {
            file,
            directory,
            password_stdin,
        }) => {
            return run_blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let opened = backup_cli::open(&file, &directory, from(password_stdin));
                opened
            })
            .await
            .map(|()| None);
        }
        Some(options::Command::Restore {
            file,
            replace,
            password_stdin,
        }) => {
            let mut owner = owner.take().expect("entered for a restore");
            let state_dir = state_dir.clone();
            // The owner moves with the work, and is left when it ends.
            run_blocking(move || -> Result<()> {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let password = backup_cli::password(from(password_stdin))?;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let backup = as_root(&mut owner, || backup_cli::open_backup(&file))??;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let restored = backup_cli::restore(
                    backup,
                    &file,
                    password.as_bytes(),
                    &state_dir,
                    replace,
                    &credential,
                );
                restored?;
                drop(owner);
                Ok(())
            })
            .await?;
            return Ok(None);
        }
        Some(options::Command::SecretsSeal) => {
            let mode = {
                let locations = locations.clone();
                run_blocking(move || {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (run_blocking)"
                    )]
                    let mode = Layers::provided_sealing(&locations);
                    mode
                })
                .await?
            };
            let outcome = crate::sealing::seal::seal(
                state_dir,
                &credential,
                mode,
                Arc::new(crate::sealing::sealer::SystemdCreds),
            )
            .await
            .with_context(|| format!("cannot seal the secrets of {}", state_dir.display()))?;
            println!("secrets.sealing = {}: {outcome}.", mode.as_str());
            return Ok(None);
        }
        Some(options::Command::Relay(command)) => {
            relay(command, opts.config, state_dir, owner).await?;
            return Ok(None);
        }
        command => opts.command = command,
    }
    // The provided file, as whoever runs this (root's, or the
    // operator's).
    let provided = {
        let locations = locations.clone();
        run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let provided = Layers::read_provided(&locations);
            provided
        })
        .await?
    };
    // One server to a state directory, and no restore under it (RFC-012):
    // taken before the runtime layer is read, so a server never starts on
    // settings a restore then replaced, and held until the process ends.
    // A first start makes the directory, as the key did.
    let state_lock = match opts.command {
        None => {
            let state_dir = state_dir.clone();
            Some(
                run_blocking(move || -> Result<_> {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (run_blocking)"
                    )]
                    let made = crate::files::make_private_dir(&state_dir);
                    made.with_context(|| format!("cannot make {}", state_dir.display()))?;
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (run_blocking)"
                    )]
                    let lock = crate::backup::restore::lock_state(&state_dir);
                    Ok(lock?)
                })
                .await?,
            )
        }
        Some(_) => None,
    };
    // The runtime layer is the owner's file: read as the owner; the
    // server and the admin API's clients only read it, then go back.
    let runtime = {
        let state_dir = state_dir.clone();
        run_blocking(move || -> Result<_> {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let runtime = match access {
                Access::RootOnly => None,
                Access::StateDir { .. } => Layers::read_runtime(&state_dir)?,
                Access::Server | Access::AdminApi | Access::None => {
                    let _owner = backup_cli::as_owner(&state_dir)?;
                    Layers::read_runtime(&state_dir)?
                }
            };
            Ok(runtime)
        })
        .await?
    };
    let layers = Layers::from_parts(provided, runtime, state_dir)?;
    let config = layers.config()?;
    tracing::info!(target: TARGET,
        state_dir = %state_dir.display(),
        config = ?locations.config,
        "config loaded"
    );
    // The locked file's shadows and the retired keys, as a
    // reload logs them again.
    reload::shadowed_warnings(&layers);
    let keys = Keyring::Find(sealed.clone());
    let done = match opts.command {
        None => {
            let lock = state_lock.expect("taken for the server");
            let started = Started {
                state_lock: lock,
                logs: ring,
                swap,
                tracer,
                hardened,
            };
            // Start-up and shutdown are the server's own work (P9-12).
            // No request inherits this: the client endpoint, the admin
            // listener and every loop are tasks `run` spawns, and a
            // task-local stays with the task that set it; each of those
            // names its own scope. `run` itself only starts them, waits
            // for the signal to stop, and stops them.
            return crate::catalog::scope::whole(
                "start-up and shutdown are the server's own",
                run(&config, &layers, state_dir, started),
            )
            .await;
        }
        Some(options::Command::ConfigDefaults) => {
            unreachable!("printed before the layers are read")
        }
        Some(
            options::Command::Relay(_)
            | options::Command::Restore { .. }
            | options::Command::SecretsSeal
            | options::Command::BackupOpen { .. },
        ) => unreachable!("run before the config is read"),
        Some(options::Command::ConfigShow) => {
            let shown = {
                let (layers, secrets) = (layers.clone(), Secrets::new(state_dir));
                run_blocking(move || {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (run_blocking)"
                    )]
                    let shown = layers.show(&secrets);
                    shown
                })
                .await
            };
            print!("{shown}");
            Ok(())
        }
        Some(options::Command::ConfigSet { key, value, stdin }) => {
            let value = match (value, stdin) {
                (Some(value), false) => value,
                (None, true) => {
                    // Standard input may be a person typing: read on the
                    // blocking pool, not an async worker.
                    let line = tokio::task::spawn_blocking(|| -> std::io::Result<String> {
                        let mut line = String::new();
                        #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
                        std::io::stdin().read_line(&mut line)?;
                        Ok(line)
                    })
                    .await
                    .context("reading standard input panicked")??;
                    line.trim_end_matches(['\r', '\n']).to_owned()
                }
                _ => bail!("give the value, or --stdin"),
            };
            admin_cli::config_change(config.admin.listen()?, &key, Some(&value)).await
        }
        Some(options::Command::ConfigUnset { key }) => {
            admin_cli::config_change(config.admin.listen()?, &key, None).await
        }
        Some(options::Command::ConfigReload) => {
            admin_cli::config_reload(config.admin.listen()?).await
        }
        Some(options::Command::Setup {
            code,
            username,
            password_stdin,
        }) => admin_cli::setup(config.admin.listen()?, code, username, password_stdin).await,
        Some(options::Command::User(command)) => {
            admin_cli::user(config.admin.listen()?, command).await
        }
        Some(options::Command::Invite(command)) => {
            admin_cli::invite(config.admin.listen()?, command).await
        }
        Some(options::Command::Grant(command)) => {
            admin_cli::grant(config.admin.listen()?, command).await
        }
        Some(options::Command::Source(command)) => {
            admin_cli::source(config.admin.listen()?, command).await
        }
        Some(options::Command::Show(command)) => {
            admin_cli::show(config.admin.listen()?, command).await
        }
        Some(options::Command::Playlist(command)) => {
            admin_cli::playlist(config.admin.listen()?, command).await
        }
        Some(options::Command::Subtitle(command)) => {
            admin_cli::subtitle(config.admin.listen()?, command).await
        }
        Some(options::Command::Status) => admin_cli::status(config.admin.listen()?).await,
        Some(options::Command::DnsRecord { domain }) => {
            admin_cli::dns_record(config.admin.listen()?, domain).await
        }
        // Run as root, the commands below touch the state directory as its
        // owner (RFC-012): what root asked for elsewhere, the backup file,
        // is opened before and linked into place after, as root.
        Some(options::Command::Backup {
            file,
            generate_password,
            password_stdin,
        }) => {
            let from = if generate_password {
                PasswordFrom::Generate
            } else {
                from(password_stdin)
            };
            let mut owner = owner.take().expect("entered for a backup");
            // The owner moves with each piece of blocking work, and back.
            let (owner, password, generated, partial, out) = {
                let file = file.clone();
                run_blocking(move || -> Result<_> {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (run_blocking)"
                    )]
                    let (password, generated) = backup_cli::new_password(from)?;
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (run_blocking)"
                    )]
                    let (partial, out) = as_root(&mut owner, || backup_cli::partial(&file))??;
                    Ok((owner, password, generated, partial, out))
                })
                .await?
            };
            let shown = generated.then(|| password.clone());
            let made = match backup_cli::create(state_dir, &keys, out, &file, password).await {
                Ok(made) => made,
                Err(e) => {
                    crate::backup::archive::drop_off_the_workers(partial).await;
                    return Err(e);
                }
            };
            // Still the owner after, for the record in the database.
            let (_owner, made) = {
                let file = file.clone();
                run_blocking(move || -> Result<_> {
                    let mut owner = owner;
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (run_blocking)"
                    )]
                    as_root(&mut owner, || {
                        backup_cli::finish(partial, &file, &made, shown)
                    })??;
                    Ok((owner, made))
                })
                .await?
            };
            // Only a backup in place, its password said, counts the key
            // as saved: `auto` seals the key on that alone.
            backup_cli::record(state_dir, &made, &file).await;
            Ok(())
        }
        Some(options::Command::IdentityPhrase) => {
            let (state_dir, keys) = (state_dir.clone(), keys.clone());
            run_blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let shown = backup_cli::identity_phrase(&state_dir, &keys);
                shown
            })
            .await
        }
        Some(options::Command::IdentityRestore { replace, stdin }) => {
            backup_cli::identity_restore(state_dir, stdin, replace, &sealed).await
        }
        Some(options::Command::IdentityNew { replace }) => {
            let (state_dir, sealed) = (state_dir.clone(), sealed.clone());
            run_blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let made = backup_cli::identity_new(&state_dir, replace, &sealed);
                made
            })
            .await
        }
        // Run as root, these read (and `id` may make) the keys as the state
        // directory's owner, as the server would: a key root made there
        // would stop the next start.
        Some(options::Command::Id) => {
            let (key, server_id) = {
                let (state_dir, keys) = (state_dir.clone(), keys.clone());
                run_blocking(move || -> Result<_> {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (run_blocking)"
                    )]
                    let key = identity::load_or_create(&state_dir, &keys)?;
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (run_blocking)"
                    )]
                    let server_id = identity::load_or_create_server_id(&state_dir)?;
                    Ok((key, server_id))
                })
                .await?
            };
            println!("endpoint id: {}", key.public());
            println!("server id:   {server_id}");
            Ok(())
        }
        Some(options::Command::Fingerprint) => {
            let key = {
                let (state_dir, keys) = (state_dir.clone(), keys.clone());
                run_blocking(move || {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (run_blocking)"
                    )]
                    let key = identity::load_or_create(&state_dir, &keys);
                    key
                })
                .await?
            };
            println!("{}", identity::fingerprint(&key));
            Ok(())
        }
        Some(options::Command::PlexCheckPaths { library }) => {
            let plex = plex(&config, &layers, state_dir, &keys).await?;
            crate::catalog::scope::whole(
                "the CLI checks the paths of every library",
                check_paths(&plex, library.as_deref()),
            )
            .await
        }
        Some(options::Command::PlexSyncWatch { user, dry_run }) => {
            admin_cli::plex_sync(config.admin.listen()?, user, dry_run).await
        }
        Some(options::Command::Plex(admin)) => {
            admin_cli::plex_admin(config.admin.listen()?, admin).await
        }
        Some(options::Command::MediaProbe { id }) => {
            let plex = plex(&config, &layers, state_dir, &keys).await?;
            let ffprobe = Tool::new(
                config.media.ffprobe(),
                media_sandbox(&config, state_dir).await?,
            );
            crate::catalog::scope::whole(
                "the CLI probes any item of the catalog",
                probe(&plex, &id, ffprobe),
            )
            .await
        }
    };
    done.map(|()| None)
}

/// `f` run as root, a step root was asked for outside the state
/// directory, while the command otherwise acts as its owner.
fn as_root<T>(owner: &mut crate::backup::owner::AsOwner, f: impl FnOnce() -> T) -> Result<T> {
    owner
        .as_root(f)
        .context("cannot act as the state directory's owner again")
}

/// Where a password is read from: standard input, or a prompt.
fn from(stdin: bool) -> PasswordFrom {
    if stdin {
        PasswordFrom::Stdin
    } else {
        PasswordFrom::Prompt
    }
}

/// Every Plex server and library, for the commands that read them
/// directly.
async fn plex(
    config: &ServerConfig,
    layers: &Layers,
    state_dir: &Path,
    keys: &Keyring,
) -> Result<Composite> {
    // Nothing tells these commands of changes: they read once.
    let changes = spoolframe_plex::Changes::new();
    let secrets = Secrets::with_keys(state_dir, keys.clone());
    match runtime::plex_catalog(config, layers, &secrets, &changes).await? {
        Some(plex) => Ok(plex),
        None => bail!("this server is not set up: no Plex server is configured (plex.url)"),
    }
}

/// How ffmpeg, ffprobe and tesseract run (PX-11 finding 34): confined as
/// `media.sandbox` says, kept out of the state directory and systemd's
/// credentials, with no GPU's device nodes: a run on a GPU is given its
/// one card's (PGPU-05, `Transcoding`). The optimized copies, which are
/// in the state directory unless `optimized.dir` says otherwise, are read
/// as media (PX-37): the pool always runs. Made on the blocking pool: it
/// resolves paths and probes the kernel's Landlock and seccomp.
async fn media_sandbox(config: &ServerConfig, state_dir: &Path) -> Result<Sandbox> {
    let mut hidden = vec![state_dir.to_path_buf()];
    hidden.extend(std::env::var_os("CREDENTIALS_DIRECTORY").map(PathBuf::from));
    let mode = config.media.sandbox()?;
    let shown = vec![config.optimized.place(state_dir)?.dir];
    run_blocking(move || -> Result<Sandbox> {
        let sandbox = Sandbox::new(mode, hidden, sandbox::GpuDevices::default())?;
        Ok(sandbox.showing(shown)?)
    })
    .await
}

/// Shows the media tools confined here, in this service's own sandbox
/// (PX-11 finding 34): a confined ffprobe must be refused the state
/// directory and loopback. Run under `auto` and `required` alike;
/// `required` does not start without that shown, `auto` says so at the
/// error level, and the admin's level does not count Landlock until it
/// is. Not run without Landlock: there is no confinement of files to show.
async fn check_media_sandbox(
    config: &ServerConfig,
    ffprobe: &Tool,
    state_dir: &Path,
) -> Result<Check> {
    if !ffprobe.sandbox().confines() {
        return Ok(Check::NotRun);
    }
    let shown = ffprobe.check_confined(state_dir).await;
    let check = Check::of_self_test(&shown);
    let logged = match &shown {
        // One line at INFO, so the log shows them shown confined, next to
        // the line saying what confines them.
        Ok(shown) => {
            tracing::info!(target: TARGET, "{shown}");
            return Ok(check);
        }
        Err(NotShown::GotThrough(_)) => {
            "MEDIA TOOLS MAY NOT BE CONFINED: a confined ffprobe was not refused the state \
             directory and loopback, as it should be. Set media.sandbox = \"required\" to \
             refuse to start then"
        }
        Err(NotShown::CouldNotVerify(_)) => {
            "MEDIA TOOLS NOT SHOWN CONFINED: a confined ffprobe did not start or did not end, \
             so the self-test could not verify its confinement; the media tools may fail to \
             start. Set media.sandbox = \"required\" to refuse to start then"
        }
    };
    if let Err(reason) = &shown {
        not_shown(
            config,
            &reason.to_string(),
            "the media tools cannot be shown to be confined",
            logged,
        )?;
    }
    Ok(check)
}

/// Shows the subtitle decoder (this binary, run again) works here, and,
/// confined, that it may not write the state directory (finding 45), as
/// [`check_media_sandbox`] shows the tools. `required` does not start
/// without that shown; otherwise it is logged at the error level.
async fn check_decoder(
    config: &ServerConfig,
    decoder: &Tool,
    scratch: &Path,
    state_dir: &Path,
) -> Result<Check> {
    let shown = decode::check(decoder, scratch, state_dir).await;
    match &shown {
        Ok(shown) => tracing::debug!(target: TARGET, "{shown}"),
        Err(reason) => not_shown(
            config,
            reason,
            "the subtitle decoder cannot be shown to run confined",
            "SUBTITLE DECODER MAY NOT WORK OR NOT BE CONFINED: picture subtitles may fail to \
             read as text",
        )?,
    }
    Ok(Check::of(&shown))
}

/// A confinement check that did not pass (PX-11 findings 34, 45): `what`
/// cannot be shown. That stops the start under `media.sandbox =
/// "required"`, and is otherwise `logged` as an error.
fn not_shown(config: &ServerConfig, reason: &str, what: &str, logged: &str) -> Result<()> {
    if config.media.sandbox()? == sandbox::Mode::Required {
        bail!("media.sandbox is \"required\", but {what}: {reason}");
    }
    tracing::error!(target: TARGET, reason, "{logged}");
    Ok(())
}

async fn probe(catalog: &dyn Catalog, id: &MediaId, ffprobe: Tool) -> Result<()> {
    let path = catalog.media_path(id).await?;
    let prober = Prober::new(ffprobe, Prober::DEFAULT_TIMEOUT);
    let descriptor = prober.describe(&path).await?;
    println!("{}", serde_json::to_string_pretty(&*descriptor)?);
    Ok(())
}

/// What `serve` makes for [`run`] before the runtime layer is read.
struct Started {
    state_lock: crate::backup::restore::StateLock,
    logs: Arc<LogRing>,
    swap: Swap,
    tracer: telemetry::Tracer,
    /// What `main` did to the server's own process, for the admin to see.
    hardened: harden::Filter,
}

/// Run the server until SIGINT or SIGTERM, or until an admin asks for a
/// restart: then `Some`, and how it is to start again.
async fn run(
    config: &ServerConfig,
    layers: &Layers,
    state_dir: &Path,
    started: Started,
) -> Result<Option<RestartMode>> {
    let Started {
        state_lock,
        logs,
        swap,
        tracer,
        hardened,
    } = started;
    // One server to a state directory (RFC-012): taken by `serve` before
    // the runtime layer was read, and held until the process ends.
    let _state_lock = state_lock;
    logs.set_capacity(config.logs.buffer_lines()?);
    // Before anything is logged: whatever waits for "listening" (a service
    // manager, the CLI tests) may send SIGTERM the moment it sees it, and a
    // signal with no handler yet kills the process instead of stopping it.
    let shutdown = shutdown_signal()?;
    // SIGHUP too (PX-33): unhandled, it would end the process.
    let hangup = reload::listen();
    // The secrets next (RFC-013): none others can read, the master key
    // that opens them, and any still in the clear wrapped under it. Wrapped
    // secrets and no key stop the server: no new identity is made.
    // The master key is found once, here: every secret is opened with it.
    // A state directory a server ran in, its key gone, makes nothing: not
    // a new identity, nor a master key for one.
    let master = {
        let state_dir = state_dir.to_owned();
        run_blocking(move || -> Result<_> {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            identity::refuse_lost(&state_dir)?;
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let delivery = crate::sealing::Delivery::from_credentials_directory()?;
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let master = crate::sealing::prepare(&state_dir, &delivery)?;
            Ok(Arc::new(master))
        })
        .await?
    };
    let sealing = config.secrets.sealing()?;
    // Said as before the key came back from `prepare`: `Plain`, or
    // `Sealed(<what>)`, which the NixOS test reads.
    let master_key = match master.sealed_with() {
        Some(with) => format!("Sealed({with:?})"),
        None => "Plain".to_owned(),
    };
    tracing::info!(target: TARGET,
        master_key = %master_key,
        sealing = sealing.as_str(),
        "the server's secrets are wrapped"
    );
    let keys = Keyring::Known(master.clone());
    let secrets = Secrets::with_keys(state_dir, keys.clone());
    // The key next: if it cannot be loaded nothing else should start.
    let (key, server_id) = {
        let (state_dir, keys) = (state_dir.to_owned(), keys.clone());
        run_blocking(move || -> Result<_> {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let key = identity::load_or_create(&state_dir, &keys)?;
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let server_id = identity::load_or_create_server_id(&state_dir)?;
            Ok((key, server_id))
        })
        .await?
    };
    let endpoint_id = key.public().to_string();
    // What a person compares with a client's screen before pinning (P1-21).
    tracing::info!(target: TARGET,
        server = config.server_name(),
        fingerprint = identity::fingerprint(&key),
        %server_id,
        "server identity"
    );
    // What changed in Plex (RFC-007): the live catalog keeps following it
    // through each catalog that replaces this one.
    let plex_changes = spoolframe_plex::Changes::new();
    let plex = runtime::plex_catalog(config, layers, &secrets, &plex_changes)
        .await?
        .map(Arc::new);
    // One clock for the catalog and the store.
    let clock = crate::clock::Clock::default();
    let live = Arc::new(LiveCatalog::with_clock(plex.clone(), clock.clone()));
    live.follow_plex_events();
    live.replies().set_limit(config.catalog.memory_bytes());
    live.set_items_limit(config.catalog.items_memory_bytes());
    let catalog: Arc<dyn Catalog> = live.clone();
    let catalog_changes = live.changes();
    match &plex {
        // In the background: a PMS that accepts and stalls must not hold
        // the admin API and the endpoint back; it only logs (review
        // 2026-10-11 L41).
        Some(plex) => {
            let plex = plex.clone();
            tokio::spawn(async move { check_catalog(&plex).await });
        }
        None => tracing::warn!(target: TARGET,
            "not set up: no Plex server is configured, so clients are told the server is not \
             set up yet; set it up in the web UI"
        ),
    }
    // The caches under the state directory, whatever an older server
    // left: each cache closes its own as well.
    {
        let cache = state_dir.join("cache");
        run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let made = crate::files::private_dir(&cache);
            made
        })
        .await
        .with_context(|| format!("cannot prepare the caches in {}", state_dir.display()))?;
    }
    let sandbox = media_sandbox(config, state_dir).await?;
    let ffmpeg = Tool::new(config.media.ffmpeg(), sandbox.clone());
    let ffprobe = Tool::new(config.media.ffprobe(), sandbox.clone());
    let self_test = check_media_sandbox(config, &ffprobe, state_dir).await?;
    let sandbox_state =
        SandboxState::new(sandbox.confinement().clone(), hardened).with_self_test(self_test);
    // Bitmap subtitles are decoded by this binary run again, confined as
    // the tools are (finding 45). /proc/self/exe now: the program running,
    // whatever PATH or a later upgrade says; read on the blocking pool.
    let decoder = Tool::new(
        run_blocking(std::env::current_exe)
            .await
            .context("cannot find the server's own binary")?,
        sandbox.clone(),
    );
    // Keyframe lists that took a whole file's read, kept across restarts
    // whether or not they are read ahead.
    let keyframes_dir = state_dir.join("cache").join("keyframes");
    let keyframes = {
        let dir = keyframes_dir.clone();
        run_blocking(move || spoolframe_media::KeyframeStore::open(&dir)).await
    }
    .with_context(|| {
        format!(
            "cannot prepare the keyframe cache {}",
            keyframes_dir.display()
        )
    })?;
    // The host's GPUs, read from sysfs on the blocking pool.
    let host_cards = run_blocking(|| gpus::host_cards(&gpus::HostRoots::default())).await;
    let prober = Arc::new(
        Prober::new(ffprobe.clone(), Prober::DEFAULT_TIMEOUT).with_keyframe_store(keyframes),
    );
    reload::config_warnings(config);
    let transcoding = Arc::new(
        Transcoding::new(
            ffmpeg.clone(),
            config.transcode.gpus()?,
            state_dir.join("cache").join("encoder-test"),
        )
        .with_settings(config.transcode.settings(&config.experimental)?)
        .on_host(host_cards, Path::new("/dev")),
    );
    transcode::spawn_detection(transcoding.clone());
    let limits = config.transcode.limits(state_dir)?;
    let sync_settings = config.subtitles.sync_settings(state_dir)?;
    let jobs = Arc::new(
        {
            let (limits, ffmpeg) = (limits.clone(), ffmpeg.clone());
            run_blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let jobs = Jobs::new(limits, ffmpeg);
                jobs
            })
            .await
        }
        .with_context(|| {
            format!(
                "cannot prepare the scratch directory {}",
                limits.scratch_dir.display()
            )
        })?
        .with_own_subtitles(sync_settings.dir.clone()),
    );
    let ocr_settings = config.subtitles.ocr_settings(state_dir)?;
    // Found whatever the mode, which may be changed live.
    let ocr = Ocr::detect(&Tool::new(config.media.tesseract(), sandbox.clone())).await;
    let subtitles = {
        let (ffmpeg, decoder, ocr_settings) =
            (ffmpeg.clone(), decoder.clone(), ocr_settings.clone());
        run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let subtitles = Subtitles::new(ocr, ffmpeg, ffprobe, decoder, &ocr_settings);
            subtitles
        })
        .await
    }
    .with_context(|| {
        format!(
            "cannot prepare the subtitle cache {}",
            ocr_settings.cache_dir.display()
        )
    })?
    // Synced subtitles (PX-03) are converted from there.
    .with_own_dir(sync_settings.dir.clone());
    let decoder_scratch = ocr_settings.cache_dir.join("decoder-check");
    let check_now = ocr_settings.mode != crate::subtitles::OcrMode::Never;
    let decoder_check = if check_now {
        check_decoder(config, &decoder, &decoder_scratch, state_dir).await?
    } else {
        Check::NotRun
    };
    let sandbox_state = Arc::new(sandbox_state.with_decoder_check(decoder_check));
    let subtitles = Arc::new(if check_now {
        subtitles
    } else {
        // Run when the mode is first switched away from `never`.
        subtitles.with_decoder_check(
            decoder_scratch,
            state_dir.to_owned(),
            config.media.sandbox()? == sandbox::Mode::Required,
        )
    });
    let previews_dir = state_dir.join("cache").join("previews");
    if let Some(given) = config.previews.cache_mb_raised() {
        tracing::warn!(target: TARGET,
            given,
            least = crate::config::PreviewsConfig::MIN_CACHE_MB,
            "previews.cache_mb is under its least, which is taken instead: a film's \
             previews would not fit a block of the disk cache"
        );
    }
    let previews = Previews::start(
        &previews_dir,
        config.previews.settings()?,
        PreviewSources {
            catalog: catalog.clone(),
            prober: prober.clone(),
            transcoding: transcoding.clone(),
            ffmpeg: ffmpeg.clone(),
            encoding: jobs.encoding(),
        },
    )
    .await
    .with_context(|| format!("cannot open the previews cache {}", previews_dir.display()))?;
    previews.watch_catalog(live.changes());
    // Closed as the server stops, its last writes on disk.
    let previews_cache = previews.clone();
    let name = ServerName::new(config.server_name());
    // One value for what the status page says and what the endpoint is
    // built with.
    let endpoint_options = config.network.endpoint_options()?;
    let http_playback = config.http_playback.settings()?;
    let status = Arc::new(
        StatusSource::new(name.clone(), server_id.clone(), transcoding.clone())
            .with_jobs(jobs.clone())
            .with_mdns(endpoint_options.mdns)
            .with_lookup_document(config.network.lookup_document())
            .with_experimental(crate::protocol_info::experimental_on(
                http_playback.listen.is_some(),
                config.experimental.federation(),
                config.experimental.smart_crop(),
            ))
            .with_subtitles(subtitles.clone())
            .with_media_sandbox(sandbox_state.clone()),
    );
    // Playlists' uploaded covers (PX-53), decoded by the same confined
    // ffmpeg, served through the artwork cache.
    {
        let images = state_dir.join("images");
        run_blocking(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "inside spawn_blocking (run_blocking)"
            )]
            let made = crate::files::private_dir(&images);
            made
        })
        .await
        .with_context(|| format!("cannot prepare the images in {}", state_dir.display()))?;
    }
    let covers = Arc::new(crate::covers::Covers::new(state_dir, ffmpeg.clone()));
    let store = Store::open(state_dir).await?.with_clock(clock);
    // Closed last, as the server stops.
    let database = store.clone();
    // P9-12: who may see each source, and rows for new ones as the
    // catalog changes.
    let sharing = crate::sharing::Sharing::load(store.clone(), Some(live.clone())).await?;
    tokio::spawn(sharing.clone().follow_catalog());
    let artwork_dir = state_dir.join("cache").join("artwork");
    let mut artwork = ArtworkCache::open(&artwork_dir, config.artwork.tiers(), catalog.clone())
        .await
        .with_context(|| format!("cannot open the artwork cache {}", artwork_dir.display()))?
        .with_changes(live.changes())
        .with_covers(covers.clone());
    // Backdrops' faces (PX-64): experimental, off unless the setting turns
    // them on.
    if config.experimental.smart_crop() {
        artwork = artwork
            .with_faces(store.clone())
            .context("cannot load the face model")?;
    }
    let artwork = Arc::new(artwork);
    if artwork.faces().is_some() {
        tokio::spawn(crate::faces::sweep(
            Arc::downgrade(&artwork),
            crate::faces::Pace::default(),
            Some(live.changes()),
        ));
    }
    // Closed as the server stops, its last writes on disk.
    let artwork_cache = artwork.clone();

    // Subtitle sync and offset (PX-03). A sync a stopped server left
    // running is failed; it is served as it was.
    match store.end_interrupted_subtitle_syncs().await {
        Ok(0) => {}
        Ok(ended) => {
            tracing::info!(target: TARGET, ended, "subtitle syncs the server stopped during failed")
        }
        Err(e) => {
            tracing::warn!(target: TARGET, error = %e, "cannot end the subtitle syncs left running")
        }
    }
    let subtitle_timings = Arc::new(
        {
            let (store, ffmpeg, sync_settings) =
                (store.clone(), ffmpeg.clone(), sync_settings.clone());
            run_blocking(move || {
                let speech = Arc::new(FfmpegSpeech(ffmpeg.clone()));
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let timings = SubtitleTimings::new(store, ffmpeg, speech, &sync_settings);
                timings
            })
            .await
        }
        .with_context(|| {
            format!(
                "cannot prepare the synced subtitles in {}",
                sync_settings.dir.display()
            )
        })?,
    );
    // Subtitles from OpenSubtitles and SubDL on demand (PX-02): each file
    // gets back what was downloaded for it.
    config.opensubtitles.warn_of_half_an_account();
    let subtitle_downloads = Arc::new(
        {
            let (store, catalog, prober, timings, dir, settings) = (
                store.clone(),
                catalog.clone(),
                prober.clone(),
                subtitle_timings.clone(),
                sync_settings.dir.join("downloaded"),
                config.subtitle_downloads()?,
            );
            run_blocking(move || {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "inside spawn_blocking (run_blocking)"
                )]
                let downloads =
                    SubtitleDownloads::new(store, catalog, prober, timings, dir, settings);
                downloads
            })
            .await
        }
        .with_context(|| {
            format!(
                "cannot prepare the downloaded subtitles in {}",
                sync_settings.dir.display()
            )
        })?,
    );
    match subtitle_downloads.restore().await {
        Ok(0) => {}
        Ok(kept) => tracing::info!(target: TARGET, kept, "downloaded subtitles restored"),
        Err(e) => {
            tracing::warn!(target: TARGET, error = %e, "cannot restore the downloaded subtitles")
        }
    }
    // Optimized versions (PX-37): what a stopped server was making is made
    // again, from the start. The pool always runs: downloads (PX-38) and
    // the admin's on-demand requests make their copies in it, and playback
    // plays from every copy made (the user's decision, 2026-10-20).
    // `optimized.binge_ahead` only says whether the next episode is made
    // ahead.
    // Neither the pool nor the download area may sit where the other, or
    // the server's other files, or the media, would be swept.
    let (place, area) = config.areas(state_dir)?;
    let pool = Arc::new(
        Pool::start(
            PoolSources {
                store: store.clone(),
                jobs: jobs.clone(),
                transcoding: transcoding.clone(),
                prober: prober.clone(),
                catalog: catalog.clone(),
                catalog_changes: Some(live.changes()),
            },
            &place,
        )
        .await
        .with_context(|| {
            format!(
                "cannot prepare the optimized versions in {}",
                place.dir.display()
            )
        })?,
    );
    // Downloads (PX-38): what a stopped server was writing is removed, and
    // its downloads fail; a ready file stays, under its id.
    let downloads = Arc::new(
        Downloads::start(
            DownloadSources {
                store: store.clone(),
                pool: pool.clone(),
                jobs: jobs.clone(),
                subtitles: subtitles.clone(),
                timings: subtitle_timings.clone(),
            },
            &area,
        )
        .await
        .with_context(|| format!("cannot prepare the downloads in {}", area.dir.display()))?,
    );
    store.spawn_session_purge();
    // Previews made ahead (P3-13) start with what is being watched.
    previews::ahead::spawn(
        &previews,
        catalog.clone(),
        Some(live.clone()),
        store.clone(),
    );
    // One walk of the libraries feeds the keyframes read ahead and the
    // background OCR.
    let walk =
        crate::ahead::AheadWalk::start(catalog.clone(), Some(live.clone()), Some(live.changes()));
    let index_ahead = IndexAhead::start(
        &walk,
        prober.clone(),
        jobs.encoding(),
        config.experimental.index_ahead(),
    );
    let ocr_ahead = crate::ocr_ahead::OcrAhead::start(
        &walk,
        prober.clone(),
        subtitles.clone(),
        jobs.encoding(),
        // Runs while subtitles.ocr is not `never` in effect.
        true,
    );
    // The work told what will likely be played next.
    let subtitles_ahead = Arc::new(crate::subtitle_ahead::SubtitlesAhead::new(
        crate::subtitle_ahead::Sources {
            catalog: catalog.clone(),
            prober: prober.clone(),
            store: store.clone(),
            subtitles: subtitles.clone(),
        },
        config.subtitles.read_ahead(),
    ));
    let warm_up = Arc::new(crate::warm_up::WarmUp::new(
        config.media.warm_next_episode(),
    ));
    let next_up = crate::next_up::NextUpHook::new(vec![subtitles_ahead.clone(), warm_up.clone()]);
    let auth = Auth::new(store).with_trust_idle(config.auth.trust_idle()?);
    let watch = Arc::new(
        Watch::new(
            auth.store().clone(),
            catalog.clone(),
            prober.clone(),
            config.watch.rules()?,
        )
        .following_plex(live.plex_changes().clone()),
    );
    // PX-52: the plays a server that stopped left open end as they stood.
    let closed = watch.close_open_plays().await?;
    if closed > 0 {
        tracing::info!(target: TARGET, plays = closed, "plays left open closed");
    }
    let wizard = wizard()?;
    let accounts = Arc::new(PlexAccounts::new(
        secrets.clone(),
        auth.store().clone(),
        wizard.plex_site(),
        configured_owner(config, auth.store()).await?,
    ));
    // Before the first sync after the upgrade to per-person directions:
    // each linked person syncs as the config did (review of P9-12).
    crate::plex_sync_seed::seed(config, &accounts).await?;
    // Always: a server set up in the wizard, or a user who links, syncs
    // without a restart.
    let plex_sync = Arc::new(WatchSync::new(
        live.clone(),
        accounts.clone(),
        StartedAfter::Rules(watch.clone()),
        config
            .plex
            .as_ref()
            .map_or(WatchSyncConfig::DEFAULT_INTERVAL, |p| p.sync_interval()),
    ));
    plex_sync.start(watch.changes());
    let admin_listen = config.admin.listen()?;
    let admin_origins = config.admin.origins()?;
    let admin_proxies = config.admin.trusted_proxies()?;
    let public_url = admin_origins.public_url().map(str::to_owned);
    let cookies = CookiePolicy::new(config.admin.insecure_cookies());
    if cookies.insecure() {
        tracing::warn!(target: TARGET,
            "admin.insecure_cookies is on: the session cookie is sent without Secure, so it \
             crosses the network in clear"
        );
    } else if !admin_listen.ip().is_loopback() && public_url.is_none() {
        tracing::warn!(target: TARGET,
            listen = %admin_listen,
            "admin.public_url is not set: browsers keep the session cookie only over HTTPS or at \
             localhost, so signing in to the web UI at this address will appear to do nothing"
        );
    }
    // Without admin.not_proxied the config would not have loaded (PX-11
    // finding 38).
    if config.admin.proxy_unnamed()? {
        tracing::info!(target: TARGET,
            listen = %admin_listen,
            "admin.not_proxied: nothing proxies to this loopback listener, so its callers are \
             taken as local and share one failure limit"
        );
    }
    // Finding 58: on every interface, a proxy on this host is as likely
    // as browsers coming straight in, so this is said, not refused.
    if config.network.own_relays_untold()? {
        tracing::warn!(target: TARGET,
            "network.own_relays names relays of your own, but network.relays is empty: the \
             server answers them, yet tells no device about a relay, so only devices that \
             know a relay's URL another way use it. Add each relay's URL to network.relays"
        );
    }
    if config.admin.proxy_maybe_unnamed()? {
        tracing::warn!(target: TARGET,
            listen = %admin_listen,
            "admin.trusted_proxies is empty, but admin.public_url is set: if a proxy on this \
             host is in front, every caller through it looks like loopback, so failed logins \
             are not limited per caller, and /metrics, when on, answers whoever the proxy lets \
             in. Set admin.trusted_proxies to the proxy's address (\"127.0.0.1\" for one on \
             this host), better with admin.listen on loopback; or, if nothing proxies to this \
             listener, set admin.not_proxied = true"
        );
    }
    // Without a public URL, a browser's page is the listener's own port
    // (PX-09 finding 28).
    let passkeys = Arc::new(Passkeys::at(
        &admin_origins,
        &server_id,
        Some(admin_listen.port()).filter(|port| *port != 0),
    ));
    match (passkeys.rp_id(), passkeys.unavailable()) {
        (Some(rp_id), _) => {
            tracing::info!(target: TARGET, rp_id, "passkeys are bound to this host")
        }
        (None, why) => tracing::warn!(target: TARGET, why, "no passkeys in the web UI"),
    }
    tracing::info!(target: TARGET,
        rp_id = server_id.rp_id(),
        "the apps' passkeys are bound to this server's relying party"
    );
    passkeys.log_orphans(auth.store()).await?;
    // Single sign-on (P3-04): its providers are a live setting.
    let oidc = Arc::new(Oidc::new(public_url.as_deref(), Some(secrets.clone())));
    oidc.set_providers(&config.auth.oidc);
    oidc.log_own_callbacks();
    if !config.auth.oidc.is_empty() {
        tracing::info!(target: TARGET, providers = oidc.names().join(", "), "single sign-on");
    }
    // Said by whatever starts the server again when it exits for a restart
    // (the NixOS module's unit does); without it, the server runs itself
    // again in place. Not systemd's INVOCATION_ID: every process started
    // from a service inherits it, a shell and what it runs included.
    let restart_mode = if std::env::var_os("SPOOLFRAME_SUPERVISED").is_some_and(|v| !v.is_empty()) {
        RestartMode::Supervisor
    } else {
        RestartMode::InPlace
    };
    // GET /metrics (P3-14): its settings are live.
    let metrics = Arc::new(Metrics::default());
    let telemetry = Arc::new(Telemetry::new(
        swap,
        tracer,
        metrics.clone(),
        name.clone(),
        endpoint_id.clone(),
    ));
    telemetry.apply(config.telemetry.otlp.settings()?);
    metrics
        .access()
        .set(config.admin.metrics(), config.admin.metrics_from()?);
    metrics.observe_catalog(live.clone());
    metrics.observe_media_sandbox(sandbox_state.clone());
    metrics.spawn_sampler();
    // MCP and its OAuth sign-in (PX-42): a live setting.
    let mcp = McpSwitch::new(config.mcp.enabled());
    mcp.set_allowed(config.mcp.allowed_redirects()?);
    if mcp.on() {
        tracing::info!(target: TARGET, "mcp.enabled: MCP clients may sign users in at /authorize and call /mcp");
    }
    // The WAN uplink budget (PX-46): a live setting, read by the client
    // protocol's plans and the admin API's measurement.
    let uplink = Arc::new(crate::uplink::Uplink::new(config.network.uplink()?));
    // Federation (P8-01): experimental, off unless the setting turns it
    // on; shared by the endpoint, which serves the ALPN, the admin API,
    // which pairs, and the catalog, which serves what the pairs share
    // from its cache (P8-02).
    let federation = config.experimental.federation().then(|| {
        Arc::new(
            crate::federation::Federation::new(
                auth.clone(),
                catalog.clone(),
                server_id.clone(),
                name.clone(),
                crate::federation::ReplicaSettings {
                    dir: state_dir.join("cache").join("federation"),
                    sync_every: config.federation.sync_every(),
                    cache_max_bytes: config.federation.cache_max_bytes(),
                    cache_total_bytes: config.federation.cache_total_bytes(),
                    limits: config.federation.limits(),
                    play_dial_wait: crate::federation::PLAY_DIAL_WAIT,
                },
            )
            .following_plex(live.plex_changes().clone()),
        )
    });
    if let Some(federation) = &federation {
        live.set_peers(federation.peer_catalog());
        federation.attach_downloads(downloads.clone());
        federation.attach_subtitle_downloads(subtitle_downloads.clone());
    }
    let settings = Arc::new(
        RuntimeSettings::new(
            layers.clone(),
            state_dir,
            Live {
                uplink: Some(uplink.clone()),
                name: Some(name.clone()),
                catalog: live.clone(),
                cookies: cookies.clone(),
                watch: Some(watch.clone()),
                jobs: Some(jobs.clone()),
                previews: Some(previews.clone()),
                index_ahead: Some(index_ahead.clone()),
                subtitles: Some(subtitles.clone()),
                subtitles_ahead: Some(subtitles_ahead.clone()),
                warm_up: Some(warm_up.clone()),
                artwork: Some(artwork_cache.clone()),
                oidc: Some(oidc.clone()),
                metrics: Some(metrics.clone()),
                logs: Some(logs.clone()),
                telemetry: Some(telemetry.clone()),
                transcoding: Some(transcoding.clone()),
                mcp: mcp.clone(),
                subtitle_downloads: Some(subtitle_downloads.clone()),
                federation: federation.clone(),
            },
            restart_mode,
        )
        .with_secrets(secrets.clone()),
    );
    if let Some(hangup) = hangup {
        reload::on_hangup(hangup, settings.clone());
    }
    // Shared by the client protocol, which opens and plays them, and the
    // admin API's playback debug (P3-15), which looks at them.
    let playbacks: Arc<Playbacks> = Arc::default();
    let connected: Arc<Connected> = Arc::default();
    // Shared by the client protocol and MCP's tools (PX-42), which act
    // on them alike.
    let playlists = Arc::new(
        crate::playlists::Playlists::new(auth.store().clone(), catalog.clone(), watch.clone())
            .with_catalog_changes(live.changes())
            .with_covers(covers),
    );
    playlists.keep_all_listed();
    // Covers whose playlists went while the server was down, or with a
    // user who left, and uploads a crash left.
    match playlists.sweep_covers().await {
        Ok(0) => {}
        Ok(swept) => {
            tracing::info!(target: TARGET, swept, "playlist covers no playlist has deleted")
        }
        Err(e) => tracing::warn!(target: TARGET, error = %e, "cannot sweep the playlist covers"),
    }
    // Only a server with no users offers setup, and only to someone who
    // can read this log.
    let setup_code = (auth.store().user_count().await? == 0)
        .then(SetupCode::generate)
        .transpose()?;
    let (admin_addr, admin) = admin::serve(
        admin_listen,
        Admin {
            auth: auth.clone(),
            setup_code: setup_code.clone(),
            status: status.clone(),
            plex_sync: Some(plex_sync.clone()),
            accounts: Some(accounts.clone()),
            plex: live.clone(),
            passkeys,
            cookies,
            settings: Some(settings.clone()),
            wizard,
            oidc,
            watch: Some(watch.clone()),
            artwork: Some(artwork.clone()),
            metrics: Some(metrics.clone()),
            logs: Some(logs),
            telemetry: Some(telemetry.clone()),
            playback: Some(Arc::new(PlaybackDebug {
                playbacks: playbacks.clone(),
                connected: connected.clone(),
                catalog: catalog.clone(),
                prober: prober.clone(),
                transcoding: transcoding.clone(),
                subtitles: subtitles.clone(),
                subtitle_timings: subtitle_timings.clone(),
                subtitle_downloads: subtitle_downloads.clone(),
                previews: previews.clone(),
                jobs: Some(jobs.clone()),
            })),
            mcp,
            library: Some(crate::mcp::Library {
                catalog: catalog.clone(),
                watch: watch.clone(),
                playlists: playlists.clone(),
                sharing: sharing.clone(),
            }),
            optimized: Some(pool.clone()),
            federation: federation.clone(),
            downloads: Some(downloads.clone()),
            sharing: Some(sharing.clone()),
            backups: Some(Arc::new({
                let (dir, master) = (state_dir.to_owned(), master.clone());
                run_blocking(move || -> Result<_> {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "inside spawn_blocking (run_blocking)"
                    )]
                    let backups = Backups::new(&dir, KdfParams::RECOMMENDED)
                        .with_context(|| {
                            format!("cannot prepare the backups in {}", dir.display())
                        })?
                        .with_sealing(master, sealing);
                    Ok(backups)
                })
                .await?
            })),
        },
        admin_origins,
        admin_proxies,
    )
    .await
    .with_context(|| format!("cannot start the admin API on {admin_listen}"))?;
    let urls = admin::web_urls(admin_addr);
    status.set_web_urls(urls.clone());
    tracing::info!(target: TARGET, addr = %admin_addr, web = urls.join(" "), "admin API listening");
    if let Some(code) = setup_code {
        admin::log_setup_code(&urls, &code);
    } else if !auth.store().an_admin_has_a_password().await? {
        // Set up before the rule (PX-22's follow-up): said, not refused.
        tracing::warn!(target: TARGET,
            "no enabled admin has a password: if their passkeys are lost, only a shell gets \
             in; give one a password in My profile, or with `spoolframe-server user passwd <name>`"
        );
    }
    let server = Server::start(
        key,
        &endpoint_options,
        &name,
        Services {
            public_url,
            plex_accounts: Some(accounts),
            plex_sync: Some(plex_sync),
            auth,
            catalog,
            catalog_changes: Some(catalog_changes),
            live: Some(live.clone()),
            prober,
            artwork,
            playbacks: playbacks.clone(),
            connected: connected.clone(),
            app_passkeys: Arc::new(AppPasskeys::new(server_id)),
            playlists,
            watch,
            transcoding,
            jobs: jobs.clone(),
            subtitles,
            subtitle_timings: subtitle_timings.clone(),
            subtitle_downloads,
            optimized: Some(pool.clone()),
            binge_ahead: config.optimized.binge_ahead(),
            downloads,
            previews,
            index_ahead,
            ocr_ahead,
            next_up,
            warm_up,
            subtitles_ahead,
            metrics,
            wan: crate::wan::Finders::system(),
            uplink: uplink.clone(),
            http_playback,
            federation,
            sharing: sharing.clone(),
        },
    )
    .await?;
    status.set_endpoint_id(crate::identity::endpoint_key(&server.id()));
    let addrs: Vec<_> = server.addr().ip_addrs().map(ToString::to_string).collect();
    status.set_addresses(addrs.clone());
    let told = server.told();
    status.set_told(told.clone());
    let told: Vec<_> = tokio::task::spawn_blocking(move || told.addrs())
        .await
        .unwrap_or_else(|e| {
            tracing::error!(target: TARGET, error = %e, "listing the told addresses failed");
            Vec::new()
        })
        .iter()
        .map(ToString::to_string)
        .collect();
    // The PID: a restart in place keeps it. The wire revision, so which
    // apps it takes is in the log, not only in a refused Hello.
    tracing::info!(target: TARGET,
        endpoint_id = %server.id(),
        ?addrs,
        ?told,
        pid = std::process::id(),
        protocol = spoolframe_protocol::PROTOCOL_VERSION,
        version = env!("CARGO_PKG_VERSION"),
        "listening"
    );

    let restart = tokio::select! {
        _ = shutdown => None,
        _ = settings.restart_requested() => Some(settings.restart_mode()),
    };
    if restart.is_some() {
        // admin.restart's answer is on its way to the browser that asked:
        // time for it to get there before the connection closes.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    tracing::info!(target: TARGET, restart = ?restart, "shutting down");
    // Each step is bounded: a hung endpoint or collector must not hold
    // the process until the supervisor kills it (review 2026-10-11 L34).
    within(SHUTDOWN_STEP, "the endpoint", server.shutdown()).await;
    let _ = admin.stop();
    within(SHUTDOWN_STEP, "the admin API", admin.stopped()).await;
    // Every ffmpeg killed, so each conversion's span ends while the
    // export can still send it.
    jobs.stop_all();
    // The copy being made, too: the next start makes it again.
    pool.stop();
    within(SHUTDOWN_STEP, "the artwork cache", artwork_cache.close()).await;
    within(SHUTDOWN_STEP, "the previews cache", previews_cache.close()).await;
    // What is queued for the collector goes before the process does.
    telemetry.shutdown().await;
    within(
        std::time::Duration::from_secs(5),
        "the database",
        database.close(),
    )
    .await;
    Ok(restart)
}

/// The most one step of a shutdown may take.
const SHUTDOWN_STEP: std::time::Duration = std::time::Duration::from_secs(10);

/// Wait for `step` at most `limit`, warning when it did not end in time;
/// whether it did.
async fn within(limit: std::time::Duration, what: &str, step: impl Future) -> bool {
    if tokio::time::timeout(limit, step).await.is_ok() {
        return true;
    }
    tracing::warn!(target: TARGET,
        step = what,
        secs = limit.as_secs(),
        "a shutdown step did not end in time; going on without it"
    );
    false
}

/// What the setup wizard reaches beyond the server: plex.tv, and Plex's
/// discovery on the LAN, unless `SPOOLFRAME_PLEX_TV_URL`,
/// `SPOOLFRAME_PLEX_APP_URL` and `SPOOLFRAME_GDM_TARGETS` (addresses,
/// comma-separated) name stand-ins: for trying the wizard without the real
/// plex.tv, or a real PMS on the LAN.
fn wizard() -> Result<admin::Wizard> {
    let mut wizard = admin::Wizard::default();
    if let Ok(list) = std::env::var("SPOOLFRAME_GDM_TARGETS") {
        wizard.gdm = list
            .split(',')
            .map(|a| a.trim().parse())
            .collect::<Result<_, _>>()
            .context("SPOOLFRAME_GDM_TARGETS")?;
    }
    if let Ok(url) = std::env::var("SPOOLFRAME_PLEX_TV_URL") {
        wizard.plex_tv = url.parse().context("SPOOLFRAME_PLEX_TV_URL")?;
    }
    if let Ok(url) = std::env::var("SPOOLFRAME_PLEX_APP_URL") {
        wizard.plex_app = url.parse().context("SPOOLFRAME_PLEX_APP_URL")?;
    }
    Ok(wizard)
}

/// The exit status of a stop for a restart (EX_TEMPFAIL): a failure to a
/// supervisor, which starts the server again.
pub const RESTART_EXIT: i32 = 75;

/// SIGINT or SIGTERM, handled from now on. `ctrl_c()` would only start
/// handling SIGINT once polled. A second one while the server shuts down
/// ends the process at once: tokio keeps handling the signals, so without
/// this it would be ignored (review 2026-10-11 L34).
fn shutdown_signal() -> Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
        tokio::spawn(async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
            before_a_forced_exit().await;
            std::process::exit(SECOND_SIGNAL_EXIT);
        });
    })
}

/// What is said before a second signal's exit, and the lines so far
/// written.
async fn before_a_forced_exit() {
    tracing::warn!(target: TARGET, "a second signal: stopping now, without finishing the shutdown");
    // The lines so far written first, on this worker: the blocking pool
    // may be full of calls stuck on a mount, which is often why a second
    // signal comes. The flush is bounded: it waits a second at most.
    logs::flush(logs::FORCED_WAIT);
}

/// The exit status after a second SIGINT or SIGTERM: 128 + SIGINT, as a
/// shell reports an interrupted program.
const SECOND_SIGNAL_EXIT: i32 = 130;

/// Check each Plex server and a sample of media paths, and warn about
/// what is wrong. Plex being down must not stop the server (§32): catalog
/// calls report their own errors until it is back, and a server that is
/// down makes only its libraries unavailable (P3-11).
async fn check_catalog(plex: &Composite) {
    match plex.libraries().await {
        Ok(libraries) => {
            tracing::info!(target: TARGET, count = libraries.len(), "Plex catalog ready")
        }
        Err(e) => {
            tracing::warn!(target: TARGET, error = %e, "Plex catalog unavailable");
            return;
        }
    }
    for server in plex.servers() {
        check_server(server).await;
    }
}

async fn check_server(server: &PlexSource) {
    if let Err(e) = server.catalog.identity().await {
        tracing::warn!(target: TARGET, server = server.name, error = %e, "Plex server unavailable");
        return;
    }
    // A few files per library, so a bad path mapping shows in the log at
    // startup rather than when somebody presses play.
    match server
        .catalog
        .check_paths(None, Scope::Sample(STARTUP_SAMPLE))
        .await
    {
        Ok(reports) => {
            for r in reports.iter().filter(|r| !r.is_ok()) {
                tracing::warn!(target: TARGET,
                    server = server.name,
                    library = %r.library,
                    no_mapping = r.no_mapping.count,
                    unreadable = r.unreadable.count,
                    example = r.no_mapping.examples.iter().chain(&r.unreadable.examples).next().map(String::as_str).unwrap_or_default(),
                    "media files in this library cannot be read; run `spoolframe-server plex check-paths`"
                );
            }
        }
        Err(e) => {
            tracing::warn!(target: TARGET, server = server.name, error = %e, "cannot check Plex media paths")
        }
    }
}

/// `plex check-paths`: every served library of every Plex server, or the
/// one titled `library` in Plex.
async fn check_paths(plex: &Composite, library: Option<&str>) -> Result<()> {
    let mut reports = Vec::new();
    for server in plex.servers() {
        match server.catalog.check_paths(library, Scope::All).await {
            Ok(found) => reports.extend(found.into_iter().map(|mut r| {
                if plex.servers().len() > 1 {
                    r.library = format!("{} · {}", server.name, r.library);
                }
                r
            })),
            // Asked for one library: it is on one of the servers.
            Err(CatalogError::NotFound(_)) if library.is_some() => {}
            Err(e) => return Err(e).with_context(|| format!("Plex server {}", server.name)),
        }
    }
    if let Some(wanted) = library
        && reports.is_empty()
    {
        bail!("no Plex library {wanted:?} is served");
    }
    print!("{}", report(&reports));
    let failing = reports.iter().filter(|r| !r.is_ok()).count();
    if failing > 0 {
        bail!(
            "{failing} of {} libraries have media files this host cannot read",
            reports.len()
        );
    }
    Ok(())
}

/// The `check-paths` report: a line of counts per library, then examples
/// of each failure.
fn report(reports: &[LibraryPaths]) -> String {
    let mut out = String::new();
    for r in reports {
        let _ = writeln!(
            out,
            "{}: {} ok, {} with no matching mapping, {} missing or unreadable",
            r.library, r.ok, r.no_mapping.count, r.unreadable.count
        );
        examples(&mut out, "no matching mapping", &r.no_mapping);
        examples(&mut out, "missing or unreadable", &r.unreadable);
    }
    out
}

fn examples(out: &mut String, what: &str, failures: &Failures) {
    if failures.examples.is_empty() {
        return;
    }
    let _ = writeln!(out, "  {what}, e.g.:");
    for e in &failures.examples {
        let _ = writeln!(out, "    {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second signal ends the process with every blocking thread busy,
    /// as with a stalled mount: what it does before the exit takes none.
    #[test]
    fn a_second_signal_s_exit_needs_no_blocking_thread() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (busy, stop) = std::sync::mpsc::channel::<()>();
        let held = runtime.spawn_blocking(move || {
            let _ = stop.recv();
        });
        let done = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), before_a_forced_exit()).await
        });
        drop(busy);
        runtime.block_on(held).unwrap();
        assert!(done.is_ok(), "waited on the blocking pool");
    }

    /// A line `main` logged at the binary's root before step 27 keeps that
    /// target: a filter that admits the root and turns its modules off
    /// still admits it, and the moved module's own target is not used.
    #[test]
    fn a_line_main_logged_is_still_the_binary_root_s() {
        // Alone: tracing decides once per call site, for every thread,
        // whether its lines are wanted (see `alone`).
        if !crate::test_support::alone(
            module_path!(),
            "a_line_main_logged_is_still_the_binary_root_s",
        ) {
            return;
        }
        let ring = Arc::new(LogRing::new(10));
        let filter = logs::split_targets("spoolframe_server=debug,spoolframe_server::=off");
        let subscriber = tracing_subscriber::registry()
            .with(EnvFilter::try_new(&filter).unwrap())
            .with(RingLayer(ring.clone()));
        tracing::subscriber::with_default(subscriber, || {
            log_hardened(&harden::Filter::Loaded);
        });
        let targets: Vec<String> = ring
            .page(&spoolframe_admin_api::LogQuery::default())
            .lines
            .into_iter()
            .map(|line| line.target)
            .collect();
        assert_eq!(targets, ["spoolframe_server"]);
    }

    /// A shutdown step that never ends is given up on after its limit,
    /// not waited for (review 2026-10-11 L34).
    #[tokio::test(start_paused = true)]
    async fn a_hung_shutdown_step_is_given_up_on() {
        let limit = std::time::Duration::from_secs(10);
        assert!(!within(limit, "a hung step", std::future::pending::<()>()).await);
        assert!(within(limit, "a quick step", async {}).await);
    }

    #[test]
    fn the_report_counts_each_library_and_shows_examples() {
        let reports = vec![
            LibraryPaths {
                library: "Movies".into(),
                ok: 770,
                ..LibraryPaths::default()
            },
            LibraryPaths {
                library: "Music".into(),
                ok: 1,
                no_mapping: Failures::default(),
                unreadable: Failures {
                    count: 2,
                    examples: vec!["/data/a.flac -> /nas/a.flac: No such file".into()],
                },
                ..LibraryPaths::default()
            },
        ];
        assert_eq!(
            report(&reports),
            "Movies: 770 ok, 0 with no matching mapping, 0 missing or unreadable\n\
             Music: 1 ok, 0 with no matching mapping, 2 missing or unreadable\n\
             \x20 missing or unreadable, e.g.:\n\
             \x20   /data/a.flac -> /nas/a.flac: No such file\n"
        );
    }
}
