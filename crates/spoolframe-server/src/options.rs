//! What the binary is asked to do, apart from how it was asked: `serve`
//! takes [`Options`], which `main` fills from the command line's clap
//! types (RFC-016 step 24). With `serve` and `admin_cli`, this moves to
//! `spoolframe-runtime`; the clap types stay in the binary.
//!
//! The admin API's commands are `admin_cli`'s own types, which move with
//! it: they are what its functions take, and their clap derives are the
//! help text of their subcommands.

use std::path::PathBuf;

use spoolframe_types::MediaId;

use crate::admin_cli::{
    GrantCommand, InviteCommand, PlaylistCommand, PlexAdmin, ShowCommand, SourceCommand,
    SubtitleCommand, UserCommand,
};

/// One run of the binary: where its files are, how much it logs, and
/// what it does.
pub struct Options {
    /// The provided config file, if any; else `SPOOLFRAME_CONFIG`.
    pub config: Option<PathBuf>,
    /// The state directory, if given; else found from the environment.
    pub state_dir: Option<PathBuf>,
    /// Where the sealed master key is kept (RFC-013).
    pub credential: PathBuf,
    /// 0 logs at info, 1 at debug, more at trace.
    pub verbose: u8,
    /// What to do; `None` runs the server.
    pub command: Option<Command>,
}

/// What a run does other than run the server.
pub enum Command {
    /// `relay run` or `relay id` (P6-04).
    Relay(Relay),
    /// `media probe`: an item's descriptor.
    MediaProbe {
        id: MediaId,
    },
    /// The server's EndpointId and server id.
    Id,
    /// The server key's fingerprint.
    Fingerprint,
    /// The running server's status.
    Status,
    /// The DNS discovery record (RFC-003) for `domain`.
    DnsRecord {
        domain: String,
    },
    /// A backup (RFC-012) written to `file`.
    Backup {
        file: PathBuf,
        generate_password: bool,
        password_stdin: bool,
    },
    /// `backup open`: a backup unpacked into `directory`.
    BackupOpen {
        file: PathBuf,
        directory: PathBuf,
        password_stdin: bool,
    },
    /// A backup restored as the state directory.
    Restore {
        file: PathBuf,
        replace: bool,
        password_stdin: bool,
    },
    /// `identity phrase`.
    IdentityPhrase,
    /// `identity restore`.
    IdentityRestore {
        replace: bool,
        stdin: bool,
    },
    /// `identity new`.
    IdentityNew {
        replace: bool,
    },
    /// `secrets seal`.
    SecretsSeal,
    /// The first admin registered.
    Setup {
        code: Option<String>,
        username: Option<String>,
        password_stdin: bool,
    },
    User(UserCommand),
    Invite(InviteCommand),
    Grant(GrantCommand),
    Source(SourceCommand),
    Show(ShowCommand),
    Playlist(PlaylistCommand),
    Subtitle(SubtitleCommand),
    /// `config defaults`.
    ConfigDefaults,
    /// `config show`.
    ConfigShow,
    /// `config set`: `value`, or standard input with `stdin`.
    ConfigSet {
        key: String,
        value: Option<String>,
        stdin: bool,
    },
    /// `config unset`.
    ConfigUnset {
        key: String,
    },
    /// `config reload`.
    ConfigReload,
    /// `plex check-paths`.
    PlexCheckPaths {
        library: Option<String>,
    },
    /// `plex sync-watch`.
    PlexSyncWatch {
        user: Option<String>,
        dry_run: bool,
    },
    /// The other Plex commands, through the admin API.
    Plex(PlexAdmin),
}

/// `relay run` or `relay id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relay {
    /// Run the relay.
    Run,
    /// Print the relay's key, made if there is none yet.
    Id,
}

/// Who a command acts as (RFC-012, RFC-013): the one place that decides
/// what runs as root and what as the state directory's owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// The server itself: it reads its runtime layer as the owner, then
    /// runs as whoever started it (its own user, under systemd).
    Server,
    /// Talks to the running server's admin API: reads the runtime layer
    /// as the owner (for the API's address), and nothing else there.
    AdminApi,
    /// Reads or writes the state directory, as its owner throughout;
    /// `opens_master_key`: run as root, opens the sealed master key
    /// first, as root.
    StateDir { opens_master_key: bool },
    /// `secrets seal`: takes turns at root's store and the owner's state
    /// directory itself, and reads no runtime layer.
    RootOnly,
    /// Touches no state directory (`backup open`, `config defaults`).
    None,
}

impl Command {
    /// Who this command acts as.
    pub fn access(&self) -> Access {
        let state = |opens_master_key| Access::StateDir { opens_master_key };
        match self {
            Self::PlexCheckPaths { .. }
            | Self::MediaProbe { .. }
            | Self::Id
            | Self::Fingerprint
            | Self::IdentityPhrase
            | Self::IdentityRestore { .. }
            | Self::IdentityNew { .. }
            | Self::Backup { .. } => state(true),
            // `config show` says which secrets are set; `relay` makes its
            // key, and a master key of its own, never sealed; `restore`
            // writes a new master key.
            Self::ConfigShow | Self::Relay(_) | Self::Restore { .. } => state(false),
            Self::SecretsSeal => Access::RootOnly,
            Self::BackupOpen { .. } | Self::ConfigDefaults => Access::None,
            Self::PlexSyncWatch { .. }
            | Self::Plex(_)
            | Self::Status
            | Self::DnsRecord { .. }
            | Self::Setup { .. }
            | Self::User(_)
            | Self::Invite(_)
            | Self::Grant(_)
            | Self::Source(_)
            | Self::Show(_)
            | Self::Playlist(_)
            | Self::Subtitle(_)
            | Self::ConfigSet { .. }
            | Self::ConfigUnset { .. }
            | Self::ConfigReload => Access::AdminApi,
        }
    }
}
