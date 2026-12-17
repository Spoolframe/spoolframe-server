//! The `spoolframe-server` binary: its command line, the allocator, and
//! what runs before any async runtime. Everything else is
//! `spoolframe_runtime`'s (RFC-016 step 27): `main` turns the clap types
//! into its [`Options`] and hands them to [`serve`].

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use spoolframe_admin_api::RestartMode;
use spoolframe_media::{decode, harden};
use spoolframe_runtime::admin_cli::{
    self, GrantCommand, InviteCommand, PlaylistCommand, PlexAdmin, ShowCommand, SourceCommand,
    SubtitleCommand, UserCommand,
};
use spoolframe_runtime::logs;
use spoolframe_runtime::options::{self, Options, Relay};
use spoolframe_runtime::serve::{FlushLog, RESTART_EXIT, decode_subtitle, restart_in_place, serve};
use spoolframe_services::metrics::process::ALLOCATED;
use spoolframe_types::MediaId;

#[global_allocator]
static ALLOC: Allocator = Allocator;

/// snmalloc, unless the process has a data limit (`RLIMIT_DATA`), as the
/// subtitle decoder this binary also is runs with (finding 45): snmalloc
/// maps more than 256 GiB of address space at its start, which any such
/// limit refuses ("Failed to initialise snmalloc"), so a limited process
/// uses the C library's allocator. Decided at the first allocation, from
/// the limit then, and never changed: every block is freed by the
/// allocator that made it.
struct Allocator;

/// Which allocator: not yet decided, snmalloc, or the system's.
static WHICH: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
const SNMALLOC: u8 = 1;
const SYSTEM: u8 = 2;

impl Allocator {
    fn which() -> u8 {
        use std::sync::atomic::Ordering;
        match WHICH.load(Ordering::Relaxed) {
            0 => {
                let mut limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                // SAFETY: getrlimit(2) with a valid pointer; it allocates
                // nothing.
                let limited = unsafe { libc::getrlimit(libc::RLIMIT_DATA, &mut limit) } == 0
                    && limit.rlim_cur != libc::RLIM_INFINITY;
                // Threads that race here read the same limit.
                let which = if limited { SYSTEM } else { SNMALLOC };
                WHICH.store(which, Ordering::Relaxed);
                which
            }
            which => which,
        }
    }
}

// SAFETY: each call goes to one of two allocators, the same one for the
// whole process (see `Allocator`), so a block is always freed or grown by
// the allocator that made it. Each block's bytes are counted in
// `ALLOCATED`, which allocates nothing.
unsafe impl std::alloc::GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let ptr = unsafe {
            match Self::which() {
                SNMALLOC => snmalloc_rs::SnMalloc.alloc(layout),
                _ => std::alloc::System.alloc(layout),
            }
        };
        if !ptr.is_null() {
            ALLOCATED.add(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let ptr = unsafe {
            match Self::which() {
                SNMALLOC => snmalloc_rs::SnMalloc.alloc_zeroed(layout),
                _ => std::alloc::System.alloc_zeroed(layout),
            }
        };
        if !ptr.is_null() {
            ALLOCATED.add(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        // SAFETY: the caller's contract, passed on.
        unsafe {
            match Self::which() {
                SNMALLOC => snmalloc_rs::SnMalloc.dealloc(ptr, layout),
                _ => std::alloc::System.dealloc(ptr, layout),
            }
        }
        ALLOCATED.sub(layout.size());
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new: usize) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let grown = unsafe {
            match Self::which() {
                SNMALLOC => snmalloc_rs::SnMalloc.realloc(ptr, layout, new),
                _ => std::alloc::System.realloc(ptr, layout, new),
            }
        };
        // A failed realloc leaves the old block as it was.
        if !grown.is_null() {
            ALLOCATED.sub(layout.size());
            ALLOCATED.add(new);
        }
        grown
    }
}

/// Spoolframe media server.
#[derive(Parser)]
#[command(name = "spoolframe-server")]
#[command(version)]
struct Cli {
    /// The provided config file (UCL, schema `spoolframe.server.v1`), if
    /// any; else `SPOOLFRAME_CONFIG`. Optional: the built-in defaults
    /// (`config defaults`) are a server to set up in the web UI.
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    /// Where the server keeps its key, database, caches and runtime
    /// settings; else `SPOOLFRAME_STATE_DIR`, systemd's `STATE_DIRECTORY`,
    /// `$XDG_STATE_HOME/spoolframe`, or `/var/lib/spoolframe` as root.
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,

    /// Where the sealed master key is kept (RFC-013), outside the state
    /// directory: what `secrets seal` writes, and what the commands run as
    /// root open. The same for each, as systemd's
    /// `LoadCredentialEncrypted=` is for the server.
    #[arg(long, global = true, default_value_os_t = spoolframe_kernel::sealing::default_credential())]
    credential: PathBuf,

    /// Increase log verbosity (-v = debug, -vv = trace).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    /// What to do; without one, run the server.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum RelayCommand {
    /// Run the relay.
    Run,
    /// Print the relay's key: what the main server's
    /// `network.own_relays` names. Creates it if there is none yet.
    Id,
}

#[derive(Subcommand)]
enum Command {
    /// Plex integration tools.
    Plex {
        #[command(subcommand)]
        command: PlexCommand,
    },
    /// A relay of your own (P6-04), for devices that cannot reach the
    /// server directly, in place of n0's public ones. `--config` names
    /// its file (`spoolframe.relay.v1`); its key is kept in the state
    /// directory, apart from the server's.
    Relay {
        #[command(subcommand)]
        command: RelayCommand,
    },
    /// Media file tools.
    Media {
        #[command(subcommand)]
        command: MediaCommand,
    },
    /// Print the server's EndpointId, the identity clients pin, and its
    /// server id, which names its app passkeys' relying party. Creates
    /// either if this is the first start.
    Id,
    /// Print the server key's fingerprint, to compare with what a client
    /// shows before it pins this server. Works with the server stopped;
    /// creates the key if this is the first start, as `id` does.
    Fingerprint,
    /// The running server's name, key, version and encoders, as an admin
    /// sees them.
    Status,
    /// The DNS discovery record (RFC-003) for apps to find the running
    /// server by DOMAIN (sf.example.com): the TXT record's name and value
    /// to publish, and its zone file line. Nothing is kept.
    DnsRecord {
        /// The domain apps will type, such as sf.example.com.
        domain: String,
    },
    /// Back up the server (RFC-012) to FILE: its database, identity,
    /// secrets, run-time settings and uploaded playlist covers, sealed
    /// under a password. The server may be running. Restore it with
    /// `restore`.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Backup {
        #[command(subcommand)]
        command: Option<BackupCommand>,
        /// Where to write the backup; it must not exist yet.
        #[arg(required = true)]
        file: Option<PathBuf>,
        /// Have the server make a long random password, and print it
        /// once, instead of asking for one.
        #[arg(long, conflicts_with = "password_stdin")]
        generate_password: bool,
        /// Read the password from standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Restore a backup (RFC-012) as the state directory, with the server
    /// stopped. The password, the seal and every file are checked before
    /// anything is written. A state directory with anything in it is
    /// refused, unless --replace, which moves it aside. The config file is
    /// not in a backup.
    Restore {
        file: PathBuf,
        /// Move what is in the state directory aside, and restore.
        #[arg(long)]
        replace: bool,
        /// Read the password from standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// The server's identity key as a recovery phrase (RFC-012).
    Identity {
        #[command(subcommand)]
        command: IdentityCommand,
    },
    /// The master key that wraps the server's secrets (RFC-013).
    Secrets {
        #[command(subcommand)]
        command: SecretsCommand,
    },
    /// Register the first admin on a server that has no users yet. The
    /// server must be running.
    Setup {
        /// The setup code from the server's log; prompted for if left out.
        #[arg(long)]
        code: Option<String>,
        /// Prompted for if left out.
        #[arg(long)]
        username: Option<String>,
        /// Read the password from standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Manage users through the running server's admin API, logged in as an
    /// admin.
    User {
        #[command(subcommand)]
        command: UserCommand,
    },
    /// Make, list and revoke invites (P6-01) through the running server's
    /// admin API, logged in as an admin; and print the server's link.
    Invite {
        #[command(subcommand)]
        command: InviteCommand,
    },
    /// List and revoke the grants of portable users (P7-06) through the
    /// running server's admin API, logged in as an admin.
    Grant {
        #[command(subcommand)]
        command: GrantCommand,
    },
    /// The sources of Movies, Shows and Music, and who each is shared with
    /// (P9-12), through the running server's admin API, logged in as an
    /// admin.
    Source {
        #[command(subcommand)]
        command: SourceCommand,
    },
    /// A show's type, how apps list its episodes (follow-up to P9-12),
    /// through the running server's admin API, logged in as an admin.
    Show {
        #[command(subcommand)]
        command: ShowCommand,
    },
    /// List playlists, and set or remove one's cover (PX-53), through the
    /// running server's admin API, logged in as the user whose they are.
    Playlist {
        #[command(subcommand)]
        command: PlaylistCommand,
    },
    /// See an item's subtitle files and sync or offset one (PX-03), for
    /// every user, through the running server's admin API, logged in as
    /// an admin.
    Subtitle {
        #[command(subcommand)]
        command: SubtitleCommand,
    },
    /// The server's settings, and the layers they come from.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Decode one bitmap subtitle track from standard input (finding 45):
    /// the server runs its own binary with this, confined, rather than
    /// decode a track in its own process. Prints a line per cue, its start
    /// and end in milliseconds.
    #[command(name = "decode-subtitle", hide = true)]
    DecodeSubtitle {
        /// `pgs` (a `.sup`), `dvb` or `vobsub` (ffprobe's JSON of the
        /// track).
        #[arg(long)]
        format: decode::Format,
        /// Where each cue's picture is written, as `{i}.pgm`.
        #[arg(long)]
        pictures: PathBuf,
        /// Cue times count from the start of the file (an embedded track).
        #[arg(long)]
        from_file_start: bool,
    },
}

#[derive(Subcommand)]
enum IdentityCommand {
    /// Print the identity key's 24-word recovery phrase, its server id and
    /// fingerprint. Anyone who reads it can pose as the server.
    Phrase,
    /// Write the identity key back from its recovery phrase, with the
    /// server stopped: the phrase and the server id are asked for. Apps
    /// that pinned the server connect again; nothing else comes back.
    Restore {
        /// Write over a different key or server id, kept aside.
        #[arg(long)]
        replace: bool,
        /// Read the phrase and then the server id from standard input, a
        /// line each, instead of prompting.
        #[arg(long)]
        stdin: bool,
    },
    /// Give the server a new identity key, with the server stopped,
    /// keeping its data and its server id: for a key lost with no backup
    /// or phrase. Apps that pinned it are asked to approve the change,
    /// and paired servers must pair again. The old key is kept aside.
    New {
        /// Required: this replaces the server's identity.
        #[arg(long)]
        replace: bool,
    },
}

#[derive(Subcommand)]
enum SecretsCommand {
    /// Seal the master key to this machine with systemd-creds (the TPM2
    /// if there is one, else the host key), or keep it a plain file, as
    /// `secrets.sealing` says; and wrap secrets still in the clear. Run
    /// as root, with the server stopped, before it starts: the NixOS
    /// module's spoolframe-seal unit does. The server is given the sealed
    /// key by `LoadCredentialEncrypted=spoolframe-master-key`.
    Seal,
}

#[derive(Subcommand)]
enum BackupCommand {
    /// Unpack a backup into DIRECTORY, which must not exist yet, its
    /// files checked, for taking one out by hand: no other tool opens
    /// a backup. Nothing is restored.
    Open {
        file: PathBuf,
        directory: PathBuf,
        /// Read the password from standard input instead of prompting.
        #[arg(long)]
        password_stdin: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Print the built-in defaults: every setting at its default, with what
    /// it does.
    Defaults,
    /// Print every setting with the layer it comes from: the defaults, the
    /// provided file, or the runtime settings. Secrets only as set or not.
    /// Read from the files, so it works with the server stopped.
    Show,
    /// Change a runtime setting through the running server, logged in as
    /// an admin. It is checked as a config file is; a live setting applies
    /// at once, a restart one at the next start.
    Set {
        /// Dotted, as `config show` names it: `transcode.max_jobs`.
        key: String,
        /// JSON (`3`, `true`, `[{"from": "/a", "to": "/b"}]`) or a plain
        /// string. Left out with `--stdin`.
        value: Option<String>,
        /// Read the value from standard input: for `plex.token`, which
        /// should not be on a command line.
        #[arg(long)]
        stdin: bool,
    },
    /// Take a setting out of the runtime settings: the config file's value
    /// or the default applies again.
    Unset { key: String },
    /// Have the running server read its config file and runtime settings
    /// again, as SIGHUP does, logged in as an admin: the live settings
    /// apply, the restart ones wait; a file that does not load changes
    /// nothing.
    Reload,
}

#[derive(Subcommand)]
enum MediaCommand {
    /// Resolve an item to its local file, run ffprobe on it, and print the
    /// descriptor as JSON: what the server will plan playback from.
    Probe {
        /// The item, e.g. `plex:movie:12345`.
        id: MediaId,
    },
}

#[derive(Subcommand)]
enum PlexCommand {
    /// Map every media file in Plex and report, per library, which ones
    /// this host can read. Exits non-zero if any cannot be read.
    CheckPaths {
        /// Check only the library with this title.
        #[arg(long)]
        library: Option<String>,
    },
    /// Sync watch state with each linked user's Plex account now (PX-04,
    /// P3-12), through the running server, logged in as an admin.
    SyncWatch {
        /// Only this user; every linked user if left out.
        #[arg(long)]
        user: Option<String>,
        /// Only print what would change.
        #[arg(long)]
        dry_run: bool,
    },
    /// The Plex servers added, whether each answers and has a token,
    /// through the running server.
    Servers,
    /// Sign in with Plex and keep the token Plex gives the account for a
    /// server as that server's (P9-12): prints an address to open, and
    /// waits until the sign-in is allowed there.
    SignIn {
        /// The server's id, as `plex servers` lists it.
        server: String,
    },
    /// A person's watch sync direction on each Plex server; with a server
    /// and a direction (`off`, `to-plex`, `from-plex` or `both`), sets it
    /// there.
    SyncDirection {
        username: String,
        #[arg(requires = "direction")]
        server: Option<String>,
        #[arg(value_parser = admin_cli::sync_direction)]
        direction: Option<spoolframe_admin_api::SyncDirection>,
    },
    /// Remove a Plex server and its sources. Watch state is kept, and
    /// nothing changes in Plex.
    Remove { server: String },
}

impl From<Cli> for Options {
    fn from(cli: Cli) -> Self {
        Self {
            config: cli.config,
            state_dir: cli.state_dir,
            credential: cli.credential,
            verbose: cli.verbose,
            command: cli.command.map(options::Command::from),
        }
    }
}

impl From<Command> for options::Command {
    fn from(command: Command) -> Self {
        match command {
            Command::Plex { command } => match command {
                PlexCommand::CheckPaths { library } => Self::PlexCheckPaths { library },
                PlexCommand::SyncWatch { user, dry_run } => Self::PlexSyncWatch { user, dry_run },
                PlexCommand::Servers => Self::Plex(PlexAdmin::Servers),
                PlexCommand::SignIn { server } => Self::Plex(PlexAdmin::SignIn { server }),
                PlexCommand::SyncDirection {
                    username,
                    server,
                    direction,
                } => Self::Plex(PlexAdmin::SyncDirection {
                    username,
                    server,
                    direction,
                }),
                PlexCommand::Remove { server } => Self::Plex(PlexAdmin::Remove { server }),
            },
            Command::Relay { command } => Self::Relay(match command {
                RelayCommand::Run => Relay::Run,
                RelayCommand::Id => Relay::Id,
            }),
            Command::Media {
                command: MediaCommand::Probe { id },
            } => Self::MediaProbe { id },
            Command::Id => Self::Id,
            Command::Fingerprint => Self::Fingerprint,
            Command::Status => Self::Status,
            Command::DnsRecord { domain } => Self::DnsRecord { domain },
            Command::Backup {
                command:
                    Some(BackupCommand::Open {
                        file,
                        directory,
                        password_stdin,
                    }),
                ..
            } => Self::BackupOpen {
                file,
                directory,
                password_stdin,
            },
            Command::Backup {
                command: None,
                file,
                generate_password,
                password_stdin,
            } => Self::Backup {
                file: file.expect("clap requires it without a subcommand"),
                generate_password,
                password_stdin,
            },
            Command::Restore {
                file,
                replace,
                password_stdin,
            } => Self::Restore {
                file,
                replace,
                password_stdin,
            },
            Command::Identity { command } => match command {
                IdentityCommand::Phrase => Self::IdentityPhrase,
                IdentityCommand::Restore { replace, stdin } => {
                    Self::IdentityRestore { replace, stdin }
                }
                IdentityCommand::New { replace } => Self::IdentityNew { replace },
            },
            Command::Secrets {
                command: SecretsCommand::Seal,
            } => Self::SecretsSeal,
            Command::Setup {
                code,
                username,
                password_stdin,
            } => Self::Setup {
                code,
                username,
                password_stdin,
            },
            Command::User { command } => Self::User(command),
            Command::Invite { command } => Self::Invite(command),
            Command::Grant { command } => Self::Grant(command),
            Command::Source { command } => Self::Source(command),
            Command::Show { command } => Self::Show(command),
            Command::Playlist { command } => Self::Playlist(command),
            Command::Subtitle { command } => Self::Subtitle(command),
            Command::Config { command } => match command {
                ConfigCommand::Defaults => Self::ConfigDefaults,
                ConfigCommand::Show => Self::ConfigShow,
                ConfigCommand::Set { key, value, stdin } => Self::ConfigSet { key, value, stdin },
                ConfigCommand::Unset { key } => Self::ConfigUnset { key },
                ConfigCommand::Reload => Self::ConfigReload,
            },
            // `main` runs the decoder and exits before it makes Options:
            // the runtime has no such command.
            Command::DecodeSubtitle { .. } => {
                unreachable!("decoded by main before the Options are made")
            }
        }
    }
}

fn main() -> Result<()> {
    // First, before any thread, for every subcommand (PX-31): not
    // dumpable, no new privileges, no core, the seccomp deny-list. The
    // admin commands hold a session's token or read a password; the
    // subtitle decoder, a confined child, loses nothing it uses.
    let hardened = harden::harden().context("cannot harden the server's process")?;
    // What the server writes is its own (PX-11 finding 35): the database
    // holds password and session hashes, the caches what users watch. Its
    // subprocesses (ffmpeg, tesseract, its own subtitle decoder) write into
    // its caches, and inherit this. The module's UMask=0077 says the same;
    // this holds without it.
    // SAFETY: umask(2) only sets the process's file mode mask.
    unsafe {
        libc::umask(0o077);
    }
    // What a restart in place runs again (`restart_in_place`), taken
    // before anything else: the program as it was started.
    let exe = std::env::current_exe();
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    // `--version` names the client protocol's version and experimental
    // features after
    // the crate's (`-V`, the crate's alone); its first line stays
    // `spoolframe-server X.Y.Z`, which the image's smoke test reads.
    let long_version: &'static str =
        Box::leak(spoolframe_alpn_client1::protocol_info::long_version().into_boxed_str());
    let cli = Cli::from_arg_matches(&Cli::command().long_version(long_version).get_matches())
        .unwrap_or_else(|e| e.exit());
    // Before any runtime, thread or log: the decoder is a child the server
    // started, confined, which only reads its input and writes pictures.
    if let Some(Command::DecodeSubtitle {
        format,
        pictures,
        from_file_start,
    }) = &cli.command
    {
        decode_subtitle(*format, pictures, *from_file_start);
    }
    spoolframe_kernel::tls::install_provider()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("cannot start the async runtime")?;
    // The lines logged written before main returns, by any way out, an
    // unwinding panic's too: an error is then printed after them. An exit
    // or an exec runs no drop, and flushes itself.
    let _flush = FlushLog;
    let restart = runtime.block_on(serve(Options::from(cli), hardened));
    // The tasks still running end here, and the media tools they ran are
    // killed with them; one stuck in a blocking call is not waited for.
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    match restart {
        Ok(None) | Err(_) => restart.map(|_| ()),
        // Not a success: systemd's Restart=on-failure starts it again.
        Ok(Some(RestartMode::Supervisor)) => {
            logs::flush(logs::STOP_WAIT);
            std::process::exit(RESTART_EXIT)
        }
        Ok(Some(RestartMode::InPlace)) => restart_in_place(exe, &args),
    }
}

#[cfg(test)]
mod tests {
    use spoolframe_runtime::options::Access;

    use super::*;

    /// The command line `args` give, after the program's name.
    fn cli(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("spoolframe-server").chain(args.iter().copied()))
            .unwrap()
    }

    /// Where the sealed master key is kept is one setting for every
    /// command: the ones run as root that open it read the place `secrets
    /// seal` wrote it to.
    #[test]
    fn every_command_takes_the_sealed_key_s_place() {
        let at = |args: &[&str]| cli(args).credential;
        let custom = PathBuf::from("/srv/creds/spoolframe-master-key");
        for args in [
            &[
                "secrets",
                "seal",
                "--credential",
                "/srv/creds/spoolframe-master-key",
            ][..],
            &["--credential", "/srv/creds/spoolframe-master-key", "id"],
            &[
                "identity",
                "phrase",
                "--credential",
                "/srv/creds/spoolframe-master-key",
            ],
            &[
                "backup",
                "out.zip",
                "--credential",
                "/srv/creds/spoolframe-master-key",
            ],
        ] {
            assert_eq!(at(args), custom, "{args:?}");
        }
        assert_eq!(
            at(&["id"]),
            spoolframe_kernel::sealing::default_credential()
        );
    }

    /// The options `serve` is given for a command line.
    fn options(args: &[&str]) -> Options {
        Options::from(cli(args))
    }

    /// No arguments run the server, at info, with every place left to
    /// the environment but the sealed key's.
    #[test]
    fn no_arguments_run_the_server_with_the_defaults() {
        let options = options(&[]);
        assert!(options.command.is_none());
        assert_eq!(
            (options.config, options.state_dir, options.verbose),
            (None, None, 0)
        );
        assert_eq!(
            options.credential,
            spoolframe_kernel::sealing::default_credential()
        );
    }

    /// The global flags reach the options wherever they are given.
    #[test]
    fn global_flags_are_kept_after_a_subcommand() {
        let options = options(&["-vv", "id", "--state-dir", "/s", "--config", "/c.ucl"]);
        assert!(matches!(options.command, Some(options::Command::Id)));
        assert_eq!(
            (options.config, options.state_dir, options.verbose),
            (Some("/c.ucl".into()), Some("/s".into()), 2)
        );
    }

    /// A backup keeps its file and how its password is had; `backup open`
    /// is a command of its own.
    #[test]
    fn a_backup_and_backup_open_are_told_apart() {
        let Some(options::Command::Backup {
            file,
            generate_password,
            password_stdin,
        }) = options(&["backup", "/b.sfb", "--generate-password"]).command
        else {
            panic!("not a backup");
        };
        assert_eq!(
            (file, generate_password, password_stdin),
            ("/b.sfb".into(), true, false)
        );
        let Some(options::Command::BackupOpen {
            file,
            directory,
            password_stdin,
        }) = options(&["backup", "open", "/b.sfb", "/out", "--password-stdin"]).command
        else {
            panic!("not backup open");
        };
        assert_eq!(
            (file, directory, password_stdin),
            ("/b.sfb".into(), "/out".into(), true)
        );
    }

    /// The Plex commands that go through the admin API become its own;
    /// `check-paths` and `sync-watch` stay apart.
    #[test]
    fn plex_commands_split_by_where_they_run() {
        let Some(options::Command::Plex(PlexAdmin::SyncDirection {
            username,
            server,
            direction,
        })) = options(&["plex", "sync-direction", "alice", "srv", "both"]).command
        else {
            panic!("not sync-direction");
        };
        assert_eq!(
            (username.as_str(), server.as_deref(), direction),
            (
                "alice",
                Some("srv"),
                Some(spoolframe_admin_api::SyncDirection::Both)
            )
        );
        assert!(matches!(
            options(&["plex", "check-paths", "--library", "Movies"]).command,
            Some(options::Command::PlexCheckPaths { library: Some(l) }) if l == "Movies"
        ));
        assert!(matches!(
            options(&["plex", "sync-watch", "--dry-run"]).command,
            Some(options::Command::PlexSyncWatch {
                user: None,
                dry_run: true
            })
        ));
    }

    /// `config set` keeps the value and `--stdin` as given: which one
    /// applies is decided once the config is read, as before.
    #[test]
    fn config_set_keeps_its_value_and_stdin() {
        assert!(matches!(
            options(&["config", "set", "transcode.max_jobs", "3"]).command,
            Some(options::Command::ConfigSet { key, value: Some(v), stdin: false })
                if key == "transcode.max_jobs" && v == "3"
        ));
    }

    /// `relay id` keeps which relay command it is.
    #[test]
    fn relay_id_is_kept() {
        assert!(matches!(
            options(&["relay", "id"]).command,
            Some(options::Command::Relay(Relay::Id))
        ));
    }

    /// Who each command acts as is decided from the options, as it was
    /// from the command line.
    #[test]
    fn commands_act_as_before() {
        let access = |args: &[&str]| options(args).command.unwrap().access();
        assert_eq!(
            access(&["backup", "/b.sfb"]),
            Access::StateDir {
                opens_master_key: true
            }
        );
        assert_eq!(access(&["backup", "open", "/b.sfb", "/out"]), Access::None);
        assert_eq!(
            access(&["config", "show"]),
            Access::StateDir {
                opens_master_key: false
            }
        );
        assert_eq!(access(&["config", "reload"]), Access::AdminApi);
        assert_eq!(
            access(&["plex", "check-paths"]),
            Access::StateDir {
                opens_master_key: true
            }
        );
        assert_eq!(access(&["plex", "servers"]), Access::AdminApi);
        assert_eq!(access(&["secrets", "seal"]), Access::RootOnly);
    }
}
