//! ffmpeg, ffprobe and tesseract confined (PX-11 finding 34, PX-09 B-12).
//!
//! They parse files anyone who can write to a library folder made, in C.
//! So each run gets only what it needs, applied to the child between fork
//! and exec, with no namespace, so the service's own sandbox needs none:
//!
//! - **Landlock**, when [`Mode`] lets it confine: the system's programs and
//!   libraries (the nix store, `/usr`, …) to read and run; each input file
//!   to read, by the inode the server opened and checked; the directories
//!   the run was given, to read or write; the device nodes of the GPU it
//!   uses ([`GpuUse`]) and no other's. Nothing else: not the state
//!   directory, not systemd's credentials, not `/home`, not `/proc` (but
//!   for one exception, below). No TCP connect or bind (ABI 4), no signal
//!   or abstract Unix socket out of the run (ABI 6).
//! - **seccomp**, unless `off`: no new processes (threads only), no sockets
//!   but Unix stream and seqpacket ones and no `connect` at all, and none
//!   of the calls an escape uses: `ptrace`, `mount`, namespaces, keyrings, `bpf`, `io_uring`, …
//! - **always**, confined or not: a clean environment (a short allowlist,
//!   and `HOME` and `TMPDIR` in the job's directory), resource limits
//!   (memory, CPU time, file size, no core dumps), and a process group of
//!   its own, so a signal reaches the whole run.
//!
//! Everything is made before the fork: the ruleset (its file descriptor
//! holds the rules) and the BPF. After the fork the child only calls
//! setrlimit(2), prctl(2), landlock_restrict_self(2) and, for an NVIDIA
//! run, open(2) and landlock_add_rule(2), and allocates nothing: the
//! server is multithreaded, and another thread may have held the
//! allocator's lock when it forked.
//!
//! **`/proc/self`, for NVIDIA runs only** ([`GpuUse::Nvidia`]; approved
//! by the user on 2026-10-09 on that condition). CUDA's `cuInit` names a
//! worker thread by opening `/proc/self/task/<tid>/comm` to write
//! (`O_WRONLY | O_CREAT | O_TRUNC`) and reads `/proc/self/maps`; refused
//! either, it fails (`CUDA_ERROR_OPERATING_SYSTEM`, or
//! `CUDA_ERROR_OUT_OF_MEMORY` with `maps` alone refused), so NVENC and
//! NVDEC cannot start. Found on an NVIDIA host by taking rules away one
//! at a time; `/proc/driver/nvidia` is not needed. So the child of an
//! NVIDIA run, after the fork, opens its own `/proc/self/task` and
//! `/proc/self/maps` and adds them to its ruleset: read, write and
//! truncate beneath the first, read the second. `self` is the child's
//! pid, which exec keeps; the server never opens its own `/proc/self` for
//! this, and `/proc` as a whole is never granted: a run as the same user
//! could otherwise read the server's `/proc/<pid>/environ`, with its
//! `SF_ENV_` secrets. What the exception gives is the run's own threads'
//! entries: their names, `maps`, `status`, `mem` and `environ` (the run's
//! own, cleared environment), nothing of another process. The two `O_PATH`
//! descriptors are left open across exec: they hold the entries the rules
//! name, which procfs would otherwise make anew (another inode, outside
//! the rules) once nothing holds them. A VA-API run, or a run on no GPU,
//! has no `/proc` at all.
//!
//! **Vulkan, for libplacebo's tone map (PGPU-04)** ([`Jail::vulkan`]): no
//! rule more than the GPU's own. Found on RADV (an RX 7900 XTX and a
//! Raphael iGPU) by running libplacebo's test confined with the VA-API
//! jail and nothing added: the Vulkan loader reads its manifests from
//! `/run/opengl-driver/share/vulkan` (NixOS) or `/usr/share/vulkan`,
//! both read already, and RADV opens the render node and reads `/sys`, as
//! VA-API does. Because only the job's render node may be opened, RADV
//! lists that GPU and no other, which is how libplacebo's own Vulkan
//! device lands on the job's GPU. With several cards (PGPU-05) that node
//! is the job's card's: each card's runs go through its own sandbox
//! ([`Sandbox::with_gpu`]), whose GPU nodes are that card's alone, and
//! its detection's libplacebo test the same. What a Vulkan run gets is its
//! environment: Mesa's and NVIDIA's shader disk caches off (they would be
//! written into the job's directory, for no other job to read), and the
//! device-select layer told the GPU's PCI ids, for a run that is not
//! confined. NVIDIA's Vulkan driver is not granted anything blind: what
//! it is expected to need is in the PGPU-04 ticket, to be checked on an
//! NVIDIA host.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::os::fd::{AsRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use landlock::{
    ABI, Access as _, AccessFs, AccessNet, BitFlags, CompatLevel, Compatible as _, PathBeneath,
    Ruleset, RulesetAttr as _, RulesetCreated, RulesetCreatedAttr as _, RulesetStatus, Scope,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

/// `media.sandbox`: whether the tools must be confined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Landlock and seccomp, or the server does not start.
    Required,
    /// Landlock and seccomp if this kernel has Landlock; otherwise seccomp
    /// alone, said loudly.
    Auto,
    /// Never confined. The environment and the limits still apply.
    Off,
}

impl std::str::FromStr for Mode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "required" => Ok(Self::Required),
            "auto" => Ok(Self::Auto),
            "off" => Ok(Self::Off),
            other => Err(format!(
                "{other:?}: one of \"required\", \"auto\" or \"off\""
            )),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("media.sandbox is \"required\", but the media tools cannot be confined here: {reason}")]
    Unavailable { reason: String },
    #[error(
        "media.sandbox is \"required\", but {} (kept from the media tools) cannot be resolved: \
         {error}",
        dir.display()
    )]
    Hidden { dir: PathBuf, error: std::io::Error },
    /// A directory to show holds a hidden one: showing it would let the
    /// media tools read the database, the key or the secrets.
    #[error(
        "{} may not be read by the media tools: it holds {}, which they are kept from",
        shown.display(),
        hidden.display()
    )]
    ShowsHidden { shown: PathBuf, hidden: PathBuf },
}

/// `dir` with every symlink in it followed, as the kernel names what is in
/// it: an input's real path starts with it. One not made yet is its
/// nearest existing ancestor resolved, with the rest as named: where it
/// will be once made, so a state directory made after start under a
/// symlinked parent is still matched. Any error but a missing component
/// (a parent that cannot be searched, a path through a file, a loop) is
/// returned.
#[expect(
    clippy::disallowed_methods,
    reason = "called only by Sandbox::new and showing, which media_sandbox (spoolframe-runtime serve.rs) runs on the blocking pool"
)]
fn resolve_dir(dir: &Path) -> std::io::Result<PathBuf> {
    let dir = std::path::absolute(dir)?;
    let mut missing = Vec::new();
    let mut at = dir.as_path();
    loop {
        match std::fs::canonicalize(at) {
            Ok(real) => {
                return Ok(missing
                    .iter()
                    .rev()
                    .fold(real, |path, name| path.join(name)));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // `..` has no name: what it would lead to is not known.
                match (at.parent(), at.file_name()) {
                    (Some(parent), Some(name)) => {
                        missing.push(name.to_owned());
                        at = parent;
                    }
                    _ => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// The oldest Landlock ABI that confines a run: 3 (Linux 6.2) is the first
/// to refuse truncate(2) outside the rules, without which a run could
/// empty the database through its path.
pub const MIN_LANDLOCK_ABI: i32 = 3;

/// Why runs are not confined by Landlock, as found at start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandlockAbsent {
    /// The kernel has no Landlock (`ENOSYS`): too old, or built without.
    NotInKernel,
    /// Built in, but not enabled at boot (`EOPNOTSUPP`): `lsm=` lacks it.
    NotEnabled,
    /// A call is refused (`EPERM`), by a seccomp filter around the
    /// server: systemd's `SystemCallFilter`, or a container runtime's
    /// seccomp profile.
    Refused(String),
    /// An ABI older than [`MIN_LANDLOCK_ABI`].
    TooOld(i32),
    /// Anything else: the call failed otherwise, or no ruleset could be
    /// made.
    Failed(String),
}

impl std::fmt::Display for LandlockAbsent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInKernel => f.write_str("this kernel has no Landlock"),
            Self::NotEnabled => f.write_str(
                "Landlock is not enabled on this kernel (add it to the lsm= boot parameter)",
            ),
            Self::Refused(error) => write!(
                f,
                "the Landlock calls are refused by a seccomp filter around the server, such as \
                 systemd's SystemCallFilter or a container runtime's seccomp profile (Docker's \
                 or Podman's --security-opt seccomp=…): {error}"
            ),
            Self::TooOld(abi) => write!(
                f,
                "this kernel's Landlock is ABI {abi}; confining needs ABI {MIN_LANDLOCK_ABI} \
                 (Linux 6.2) or later"
            ),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

/// What confines the tools, as [`Sandbox::new`] found it: the setting,
/// and for each layer whether it is on or why not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confinement {
    pub mode: Mode,
    /// Landlock's ABI, or why runs are not confined by it; `None` under
    /// `off`, which does not ask.
    pub landlock: Option<Result<i32, LandlockAbsent>>,
    /// Whether the seccomp filter is on, or why not; `None` under `off`.
    pub seccomp: Option<Result<(), String>>,
}

/// How the tools run: confined by Landlock and seccomp, by seccomp alone,
/// or not at all. Cheap to clone.
#[derive(Debug, Clone)]
pub struct Sandbox(Arc<Inner>);

#[derive(Debug, Clone)]
struct Inner {
    /// What was found at start, for the admin to see.
    confinement: Confinement,
    /// Landlock's ABI on this kernel, when runs are confined by it.
    landlock: Option<i32>,
    /// The seccomp filters, unless `off`.
    seccomp: Option<Arc<Filters>>,
    /// No input is read from in here: the state directory, with the
    /// database, the key and the secrets; systemd's credentials.
    hidden: Vec<PathBuf>,
    /// Inputs may be read from in here, though it is inside a hidden one:
    /// the copies of media the server made itself (PX-37), resolved as
    /// `hidden` is.
    shown: Vec<PathBuf>,
    /// The GPU device nodes this host has, by API; a run gets those of
    /// the GPU it uses.
    gpu: GpuDevices,
}

/// The seccomp filters, as BPF, in the order they are loaded. The
/// server's own deny-list ([`crate::harden`]) is made of them too.
#[derive(Debug)]
pub(crate) struct Filters(Vec<BpfProgram>);

impl Sandbox {
    /// Nothing confined: for tests with stand-in programs, and
    /// `media.sandbox = "off"`.
    pub fn off() -> Self {
        Self(Arc::new(Inner {
            confinement: Confinement {
                mode: Mode::Off,
                landlock: None,
                seccomp: None,
            },
            landlock: None,
            seccomp: None,
            hidden: Vec::new(),
            shown: Vec::new(),
            gpu: GpuDevices::default(),
        }))
    }

    /// This sandbox, with inputs read from `dirs` though they are inside a
    /// hidden directory: the optimized copies (PX-37), media the server
    /// made, which playback reads as it reads a library's. A run still
    /// reads the input's inode alone, and an input whose real path leads
    /// out of `dirs` into a hidden one is refused. One that cannot be
    /// resolved is kept as named: at worst its copies cannot be read. A
    /// directory that is a hidden one, or holds one, is refused: it would
    /// show the hidden one whole.
    pub fn showing(self, dirs: Vec<PathBuf>) -> Result<Self, SandboxError> {
        let mut inner = (*self.0).clone();
        inner.shown = dirs
            .into_iter()
            .map(|dir| resolve_dir(&dir).unwrap_or(dir))
            .collect();
        for shown in &inner.shown {
            if let Some(hidden) = inner.hidden.iter().find(|h| h.starts_with(shown)) {
                return Err(SandboxError::ShowsHidden {
                    shown: shown.clone(),
                    hidden: hidden.clone(),
                });
            }
        }
        Ok(Self(Arc::new(inner)))
    }

    /// Confine as `mode` says, with this kernel's Landlock. Without it (or
    /// with too old a one), `Required` is an error and `Auto` runs with
    /// seccomp alone and logs why. No input of a run may be inside
    /// `hidden`, and a run that uses a GPU gets that GPU's device nodes
    /// of `gpu`.
    pub fn new(mode: Mode, hidden: Vec<PathBuf>, gpu: GpuDevices) -> Result<Self, SandboxError> {
        Self::with_landlock(mode, landlock_abi(), hidden, gpu)
    }

    /// [`Sandbox::new`] with the kernel's answer given: Landlock's ABI, or
    /// why there is none.
    fn with_landlock(
        mode: Mode,
        abi: Result<i32, LandlockAbsent>,
        hidden: Vec<PathBuf>,
        gpu: GpuDevices,
    ) -> Result<Self, SandboxError> {
        // Matched against an input's real path (`open_input`), so each is
        // kept resolved; one that cannot be resolved would silently never
        // match (CR-11 L63).
        let mut resolved = Vec::with_capacity(hidden.len());
        for dir in hidden {
            match resolve_dir(&dir) {
                Ok(real) => resolved.push(real),
                Err(error) if mode == Mode::Required => {
                    return Err(SandboxError::Hidden { dir, error });
                }
                Err(error) => {
                    tracing::warn!(
                        dir = %dir.display(),
                        %error,
                        "cannot resolve a directory the media tools are kept out of; it is \
                         kept as named, so an input reaching it through a symlink is not refused"
                    );
                    resolved.push(dir);
                }
            }
        }
        let hidden = resolved;
        let mut inner = Inner {
            confinement: Confinement {
                mode,
                landlock: None,
                seccomp: None,
            },
            landlock: None,
            seccomp: None,
            hidden,
            shown: Vec::new(),
            gpu,
        };
        if mode == Mode::Off {
            tracing::warn!(
                "media.sandbox is \"off\": ffmpeg, ffprobe and tesseract run with the server's \
                 own access to files and the network"
            );
            return Ok(Self(Arc::new(inner)));
        }
        let seccomp = filters();
        let landlock = abi.and_then(|abi| {
            if abi < MIN_LANDLOCK_ABI {
                return Err(LandlockAbsent::TooOld(abi));
            }
            // The calls a run makes before it starts, but the last: a
            // seccomp filter (systemd's SystemCallFilter) may refuse them.
            ruleset(abi, &inner, None, &Jail::new(Limits::PROBE)).map_err(|e| {
                match os_error(&e) {
                    Some(libc::EPERM) => LandlockAbsent::Refused(e.to_string()),
                    _ => LandlockAbsent::Failed(format!("cannot make a Landlock ruleset: {e}")),
                }
            })?;
            Ok(abi)
        });
        inner.confinement.landlock = Some(landlock.clone());
        inner.confinement.seccomp = Some(seccomp.as_ref().map(|_| ()).map_err(Clone::clone));
        match (landlock, seccomp) {
            (Ok(abi), Ok(filters)) => {
                tracing::info!(
                    landlock_abi = abi,
                    "media tools run confined: Landlock ABI {abi} and a seccomp filter"
                );
                inner.landlock = Some(abi);
                inner.seccomp = Some(Arc::new(filters));
            }
            (Err(absent), _) if mode == Mode::Required => {
                return Err(SandboxError::Unavailable {
                    reason: absent.to_string(),
                });
            }
            (_, Err(reason)) if mode == Mode::Required => {
                return Err(SandboxError::Unavailable { reason });
            }
            (Err(absent), seccomp) => {
                tracing::error!(
                    reason = %absent,
                    "MEDIA TOOLS RUN WITHOUT LANDLOCK: ffmpeg, ffprobe and tesseract parse \
                     untrusted files with the server's own access to its state directory, \
                     limited only by a seccomp filter and resource limits. Use Linux 6.2 or \
                     later with Landlock enabled (lsm=…,landlock), or set media.sandbox = \
                     \"required\" to refuse to start without it"
                );
                match seccomp {
                    Ok(filters) => inner.seccomp = Some(Arc::new(filters)),
                    Err(reason) => tracing::error!(reason, "media tools run without seccomp"),
                }
            }
            (Ok(abi), Err(reason)) => {
                tracing::error!(
                    reason,
                    landlock_abi = abi,
                    "MEDIA TOOLS RUN WITHOUT SECCOMP: there is no seccomp filter for this \
                     machine, so ffmpeg, ffprobe and tesseract may start processes and open \
                     sockets; Landlock ABI {abi} still limits their files"
                );
                inner.landlock = Some(abi);
            }
        }
        Ok(Self(Arc::new(inner)))
    }

    /// Whether runs are confined by Landlock.
    pub fn confines(&self) -> bool {
        self.0.landlock.is_some()
    }

    /// The Landlock ABI runs are confined with.
    pub fn landlock_abi(&self) -> Option<i32> {
        self.0.landlock
    }

    /// What confines the runs, and why a layer is missing, as found when
    /// this sandbox was made.
    pub fn confinement(&self) -> &Confinement {
        &self.0.confinement
    }

    /// The same confinement with `gpu` as the host's GPU nodes: one card's
    /// (PGPU-05), so a run on it may open its nodes and no other card's.
    pub fn with_gpu(&self, gpu: GpuDevices) -> Self {
        Self(Arc::new(Inner {
            gpu,
            ..(*self.0).clone()
        }))
    }
}

/// This kernel's Landlock ABI, or why it has none.
fn landlock_abi() -> Result<i32, LandlockAbsent> {
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;
    // SAFETY: landlock_create_ruleset(2) with no attributes and the version
    // flag only reads its arguments.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if abi >= 0 {
        return i32::try_from(abi)
            .map_err(|_| LandlockAbsent::Failed(format!("Landlock ABI {abi}?")));
    }
    let error = std::io::Error::last_os_error();
    Err(match error.raw_os_error() {
        Some(libc::ENOSYS) => LandlockAbsent::NotInKernel,
        Some(libc::EOPNOTSUPP) => LandlockAbsent::NotEnabled,
        Some(libc::EPERM) => LandlockAbsent::Refused(error.to_string()),
        _ => LandlockAbsent::Failed(format!("landlock_create_ruleset(2): {error}")),
    })
}

/// Which GPU a run decodes or encodes on, if any: its jail gets that
/// GPU's device nodes and no other's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GpuUse {
    /// None: no device node, no driver file.
    #[default]
    None,
    /// VA-API (and QSV, which goes through it): the render node.
    Vaapi,
    /// NVIDIA's NVENC or NVDEC, through CUDA: NVIDIA's nodes.
    Nvidia,
}

/// The GPU device nodes a host may encode or decode on, by API. A run's
/// jail takes those of the GPU it uses ([`GpuDevices::of`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuDevices {
    /// VA-API's render node.
    pub vaapi: Vec<PathBuf>,
    /// NVIDIA's control, UVM, modeset and capability nodes, and one a
    /// card.
    pub nvidia: Vec<PathBuf>,
    /// For one NVIDIA card (PGPU-05): its CUDA index in PCI order, the
    /// one device CUDA shows an NVIDIA run (`CUDA_VISIBLE_DEVICES` with
    /// `CUDA_DEVICE_ORDER=PCI_BUS_ID`), so the run's CUDA device 0 is
    /// the card whose node it was given.
    pub cuda_visible: Option<u32>,
}

impl GpuDevices {
    /// The nodes a run that uses `gpu` may open.
    pub fn of(&self, gpu: GpuUse) -> &[PathBuf] {
        match gpu {
            GpuUse::None => &[],
            GpuUse::Vaapi => &self.vaapi,
            GpuUse::Nvidia => &self.nvidia,
        }
    }

    /// One VA-API (or QSV) card's: its render node.
    pub fn vaapi_card(render: &Path) -> Self {
        Self {
            vaapi: vec![render.to_path_buf()],
            ..Self::default()
        }
    }

    /// One NVIDIA card's: the nodes every NVIDIA run opens and
    /// `/dev/nvidia<minor>`, of `dev`, and CUDA shown that card alone
    /// (`index`, its place in PCI order among NVIDIA cards). Named, not
    /// looked for: a node that is not there gets no rule when a run is
    /// made ([`Tool::command`], on the blocking pool), so this, which the
    /// server calls on an async task, touches no file.
    pub fn nvidia_card(dev: &Path, minor: u32, index: u32) -> Self {
        let mut nvidia = nvidia_shared(dev);
        nvidia.push(dev.join(format!("nvidia{minor}")));
        Self {
            nvidia,
            cuda_visible: Some(index),
            ..Self::default()
        }
    }
}

/// The NVIDIA nodes that are not a card's own: every NVIDIA run opens
/// them, whichever card it uses.
fn nvidia_shared(dev: &Path) -> Vec<PathBuf> {
    [
        "nvidiactl",
        "nvidia-uvm",
        "nvidia-uvm-tools",
        "nvidia-modeset",
        "nvidia-caps",
    ]
    .into_iter()
    .map(|name| dev.join(name))
    .collect()
}

/// The GPU device nodes a host may encode or decode on: VA-API's render
/// node, and NVIDIA's nodes when `nvidia`. Only those that exist.
pub fn gpu_devices(vaapi: Option<&Path>, nvidia: bool) -> GpuDevices {
    gpu_devices_in(Path::new("/dev"), vaapi, nvidia)
}

/// [`gpu_devices`] with NVIDIA's nodes looked for in `dev`.
#[expect(
    clippy::disallowed_methods,
    reason = "the server calls neither it nor gpu_devices; only tests do"
)]
fn gpu_devices_in(dev: &Path, vaapi: Option<&Path>, nvidia: bool) -> GpuDevices {
    let mut devices = GpuDevices {
        vaapi: vaapi.map(Path::to_path_buf).into_iter().collect(),
        ..GpuDevices::default()
    };
    if nvidia {
        devices.nvidia = nvidia_shared(dev);
        if let Ok(dir) = std::fs::read_dir(dev) {
            let mut cards: Vec<PathBuf> = dir
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .strip_prefix("nvidia")
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                })
                .map(|entry| entry.path())
                .collect();
            cards.sort();
            devices.nvidia.extend(cards);
        }
    }
    devices.vaapi.retain(|d| d.exists());
    devices.nvidia.retain(|d| d.exists());
    devices
}

/// What a run may use, and how much.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// `RLIMIT_DATA`: heap, private mappings and thread stacks.
    pub memory: Memory,
    /// `RLIMIT_CPU`: seconds of CPU, every thread's added up.
    pub cpu_secs: u64,
    /// `RLIMIT_FSIZE`: the largest file it may write, bytes.
    pub file_size: u64,
}

/// A memory limit that grows with the machine: ffmpeg starts a thread or
/// more a core, and `RLIMIT_DATA` counts each one's stack and buffers as
/// soon as they are mapped, used or not. Measured on 32 cores (PX-11
/// finding 34): a 4K x264 encode needs 8 to 12 GiB of it, one 4K HEVC
/// tile 3 to 4 GiB, ffprobe on the same file under 1 GiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    pub base: u64,
    pub per_core: u64,
}

impl Memory {
    /// Exactly `bytes`, whatever the machine.
    pub const fn fixed(bytes: u64) -> Self {
        Self {
            base: bytes,
            per_core: 0,
        }
    }

    /// The bytes on this machine.
    pub fn bytes(self) -> u64 {
        static CORES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let cores = *CORES.get_or_init(ffmpeg_cores);
        self.base
            .saturating_add(self.per_core.saturating_mul(cores))
    }
}

/// The cores ffmpeg sizes its threads by: every CPU this process may run
/// on, as `av_cpu_count` counts them with sched_getaffinity(2). Not
/// `available_parallelism`, which also takes a cgroup's CPU quota: in a
/// container started with `--cpus 2` on a 32-core host that says 2, while
/// ffmpeg still starts threads for 32, and their stacks overrun a budget
/// sized for 2 (`ff_frame_thread_encoder_init failed`, EAGAIN). The quota
/// limits the time those threads get, not how many there are.
fn ffmpeg_cores() -> u64 {
    // SAFETY: an all-zero cpu_set_t is an empty set; sched_getaffinity(2)
    // writes at most `size_of::<cpu_set_t>()` bytes into it, and CPU_COUNT
    // only reads it.
    let counted = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        (libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) == 0)
            .then(|| libc::CPU_COUNT(&set))
    };
    match counted {
        Some(n) if n > 0 => n as u64,
        // More CPUs than a cpu_set_t holds (1024), or no answer at all.
        _ => std::thread::available_parallelism().map_or(1, |n| n.get() as u64),
    }
}

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

impl Limits {
    /// ffprobe reading a file's headers, or every packet of one stream.
    pub const PROBE: Self = Self {
        memory: Memory {
            base: GIB,
            per_core: 32 * MIB,
        },
        cpu_secs: 20 * 60,
        file_size: MIB,
    };
    /// An ffmpeg pass over a whole film that decodes no picture: a track
    /// copied out or converted.
    pub const PASS: Self = Self {
        memory: Memory {
            base: 2 * GIB,
            per_core: 32 * MIB,
        },
        cpu_secs: 2 * 60 * 60,
        file_size: 512 * MIB,
    };
    /// One picture decoded and written small: a preview tile.
    pub const TILE: Self = Self {
        memory: Memory {
            base: GIB,
            per_core: 192 * MIB,
        },
        cpu_secs: 10 * 60,
        file_size: 16 * MIB,
    };
    /// A film decoded and encoded, up to 4K, for as long as it plays; the
    /// file size is the caller's, which knows how much may be written.
    pub const fn encode(file_size: u64) -> Self {
        Self {
            memory: Memory {
                base: 2 * GIB,
                per_core: 512 * MIB,
            },
            cpu_secs: 72 * 60 * 60,
            file_size,
        }
    }
    /// The server's own subtitle decoder over one bitmap track (finding
    /// 45), on one thread: the track read whole (up to 512 MiB of
    /// ffprobe's JSON, then its parse), and the pictures of its cues, up to
    /// the decode budget's 1 Gi pixels. The largest file is one picture's
    /// PGM, 4128 × 4128 at most.
    pub const DECODE: Self = Self {
        memory: Memory::fixed(4 * GIB),
        cpu_secs: 10 * 60,
        file_size: 32 * MIB,
    };
    /// One tesseract run over a few dozen cue pictures, on one thread.
    pub const OCR: Self = Self {
        memory: Memory::fixed(2 * GIB),
        cpu_secs: 15 * 60,
        file_size: MIB,
    };
}

/// One run's view of the file system: the inputs it reads, the
/// directories it reads or writes, which GPU it uses, and its
/// [`Limits`].
#[derive(Debug, Clone)]
pub struct Jail {
    inputs: Vec<PathBuf>,
    reads: Vec<PathBuf>,
    writes: Vec<PathBuf>,
    gpu: GpuUse,
    vulkan: Option<Vulkan>,
    limits: Limits,
}

impl Jail {
    pub fn new(limits: Limits) -> Self {
        Self {
            inputs: Vec::new(),
            reads: Vec::new(),
            writes: Vec::new(),
            gpu: GpuUse::None,
            vulkan: None,
            limits,
        }
    }

    /// Media file `path` to read: a VobSub `.idx` with its `.sub`, which
    /// ffmpeg and ffprobe open by the `.idx`'s name.
    pub fn media(self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let sub = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("idx"))
            .then(|| path.with_extension("sub"));
        let jail = self.input(path);
        match sub {
            Some(sub) => jail.input(sub),
            None => jail,
        }
    }

    /// A file the run reads that someone else may have put there: media,
    /// a subtitle beside it. Opened by the server, following symlinks, and
    /// refused unless a regular file outside the hidden directories; the
    /// run may read that inode only, so a file swapped in after the check
    /// is not readable. One that does not exist is left out, and the
    /// program says so as it would anyway.
    pub fn input(mut self, path: impl Into<PathBuf>) -> Self {
        self.inputs.push(path.into());
        self
    }

    /// A directory of the server's own the run reads.
    pub fn reads(mut self, dir: impl Into<PathBuf>) -> Self {
        self.reads.push(dir.into());
        self
    }

    /// A directory of the server's own the run writes: the only writable
    /// path it has.
    pub fn writes(mut self, dir: impl Into<PathBuf>) -> Self {
        self.writes.push(dir.into());
        self
    }

    /// The GPU the run decodes or encodes on: it may open that GPU's
    /// device nodes, and no other's.
    pub fn gpu(mut self, gpu: GpuUse) -> Self {
        self.gpu = gpu;
        self
    }

    /// The run uses the GPU through Vulkan too (libplacebo, PGPU-04), or
    /// not: what changes is its environment (see the module's doc).
    pub fn vulkan(mut self, vulkan: Option<Vulkan>) -> Self {
        self.vulkan = vulkan;
        self
    }
}

/// How a run uses Vulkan (PGPU-04): on which GPU, for a run that is not
/// confined to one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Vulkan {
    /// The GPU's PCI vendor and device ids, for Mesa's device-select
    /// layer (`MESA_VK_DEVICE_SELECT=<vendor>:<device>!`, the `!` hiding
    /// every other GPU). Confined, the jail already opens no other GPU's
    /// render node; this is for `media.sandbox = "off"`, or a kernel
    /// without Landlock. `None`: whichever GPU the run can open, as
    /// ffmpeg's NVIDIA Vulkan device is chosen by name.
    pub pci_ids: Option<(u16, u16)>,
}

impl Vulkan {
    /// Vulkan on the GPU whose render node is `node` (a path under
    /// `/dev/dri`, or a link to one: `/dev/dri/by-path/…`).
    pub fn on(node: &Path) -> Self {
        Self {
            pci_ids: pci_ids(Path::new("/sys/class/drm"), node),
        }
    }
}

/// The PCI vendor and device ids of the GPU whose render node is `node`,
/// from `drm`'s (`/sys/class/drm`) `<node>/device/vendor` and `device`:
/// `0x1002`, `0x744c`.
#[expect(
    clippy::disallowed_methods,
    reason = "called only from Vulkan::on, whose callers run it on the blocking pool"
)]
fn pci_ids(drm: &Path, node: &Path) -> Option<(u16, u16)> {
    let node = std::fs::canonicalize(node).unwrap_or_else(|_| node.to_path_buf());
    let device = drm.join(node.file_name()?).join("device");
    let id = |name: &str| {
        let text = std::fs::read_to_string(device.join(name)).ok()?;
        u16::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()
    };
    Some((id("vendor")?, id("device")?))
}

/// A program and how it runs.
#[derive(Debug, Clone)]
pub struct Tool {
    program: PathBuf,
    sandbox: Sandbox,
}

impl Tool {
    /// `program` (a path, or a name looked up in `PATH`), run in `sandbox`.
    pub fn new(program: impl Into<PathBuf>, sandbox: Sandbox) -> Self {
        Self {
            program: program.into(),
            sandbox,
        }
    }

    /// `program`, never confined: stand-ins in tests.
    pub fn unconfined(program: impl Into<PathBuf>) -> Self {
        Self::new(program, Sandbox::off())
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn sandbox(&self) -> &Sandbox {
        &self.sandbox
    }

    /// [`Tool::command`], made on the blocking pool: making it opens and
    /// resolves the jail's inputs, which on a network mount can block for
    /// as long as the mount does (review 2026-10-11 L60).
    pub async fn command_off_thread(&self, jail: Jail) -> std::io::Result<Command> {
        let tool = self.clone();
        tokio::task::spawn_blocking(move || tool.command(&jail))
            .await
            .map_err(std::io::Error::other)
            .and_then(|made| made)
    }

    /// A command running the program in `jail`, to add the program's
    /// arguments to. An input that may not be read is an error
    /// (`PermissionDenied`).
    ///
    /// It blocks: it resolves the program and opens what the jail names.
    /// On an async task use [`Tool::command_off_thread`], or make and
    /// spawn it inside [`spawn_off_thread`].
    pub fn command(&self, jail: &Jail) -> std::io::Result<Command> {
        let sandbox = &*self.sandbox.0;
        let (program, ruleset) = match sandbox.landlock {
            Some(abi) => {
                // Run by its real path, which the rules name.
                let program = resolve(&self.program)?;
                let ruleset = ruleset(abi, sandbox, Some(&program), jail)?;
                (program, Some(ruleset))
            }
            None => {
                if sandbox.seccomp.is_some() {
                    for input in &jail.inputs {
                        open_input(input, sandbox, jail)?;
                    }
                }
                (self.program.clone(), None)
            }
        };
        let mut command = std::process::Command::new(&program);
        command.env_clear();
        for (key, value) in environment(sandbox, jail) {
            command.env(key, value);
        }
        command.process_group(0);
        let limits = jail.limits;
        let memory = limits.memory.bytes();
        let seccomp = sandbox.seccomp.clone();
        // An NVIDIA run's own /proc entries, which only the child can name
        // (see the module's doc).
        let own_proc = match (&ruleset, sandbox.landlock, jail.gpu) {
            (Some(ruleset), Some(abi), GpuUse::Nvidia) => Some(OwnProc::new(ruleset, abi)?),
            _ => None,
        };
        let mut ruleset = ruleset;
        // SAFETY: between fork and exec only getrlimit(2), setrlimit(2),
        // open(2), landlock_add_rule(2), prctl(2) and
        // landlock_restrict_self(2) run, which are async-signal-safe, and
        // close(2). Nothing allocates: the ruleset, its second descriptor
        // and the filters were made before the fork, the paths are C
        // string literals, the rule is on the stack, the errors are errno
        // values, and `take` moves the ruleset out of the child's copy of
        // the closure without touching the heap.
        unsafe {
            command.pre_exec(move || {
                lower(libc::RLIMIT_DATA, memory)?;
                lower(libc::RLIMIT_CPU, limits.cpu_secs)?;
                lower(libc::RLIMIT_FSIZE, limits.file_size)?;
                lower(libc::RLIMIT_CORE, 0)?;
                if let Some(own) = &own_proc {
                    own.allow()?;
                }
                if let Some(ruleset) = ruleset.take() {
                    restrict(ruleset)?;
                }
                if let Some(filters) = &seccomp {
                    install(filters)?;
                }
                Ok(())
            });
        }
        Ok(Command {
            command: tokio::process::Command::from(command),
        })
    }

    /// Shows that this tool, run as ffprobe, is confined: it can neither
    /// read `secret` (a directory no run is given: the state directory)
    /// nor connect to a listener on loopback. What it showed, for the log;
    /// or why it was not shown.
    pub async fn check_confined(&self, secret: &Path) -> Result<String, NotShown> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.set_nonblocking(true).map(|()| l))
            .map_err(|e| {
                NotShown::CouldNotVerify(format!("cannot listen on loopback to check with: {e}"))
            })?;
        let address = listener.local_addr().map_err(|e| {
            NotShown::CouldNotVerify(format!("cannot listen on loopback to check with: {e}"))
        })?;
        let read = self.check_run(secret.as_os_str().to_owned()).await?;
        if !read.contains("Permission denied") {
            return Err(NotShown::GotThrough(format!(
                "{} could read {}: {read}",
                self.program.display(),
                secret.display()
            )));
        }
        // One second to give up waiting for data, had it connected.
        let url = format!("tcp://{address}?timeout=1000000");
        let connect = self.check_run(url.into()).await?;
        match listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            accepted => {
                return Err(NotShown::GotThrough(format!(
                    "{} connected to {address}: {accepted:?}; it said {connect}",
                    self.program.display()
                )));
            }
        }
        Ok(format!(
            "the media tools are confined: a test {} was refused reading {} and connecting \
             to {address}, as it should be",
            self.program.display(),
            secret.display()
        ))
    }

    /// ffprobe on `target`, which must fail: what it said. One that does
    /// not start or does not end shows nothing either way.
    async fn check_run(&self, target: OsString) -> Result<String, NotShown> {
        let cannot_run = |e: std::io::Error| {
            NotShown::CouldNotVerify(format!("cannot run {}: {e}", self.program.display()))
        };
        let mut command = self
            .command_off_thread(Jail::new(Limits::PROBE))
            .await
            .map_err(cannot_run)?;
        command
            .args(["-v", "error", "-i"])
            .arg(&target)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            crate::capped::output(command, crate::capped::KEPT),
        )
        .await
        .map_err(|_| NotShown::CouldNotVerify(format!("{} did not end", self.program.display())))?
        .map_err(cannot_run)?;
        let said = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if output.status.success() {
            return Err(NotShown::GotThrough(format!(
                "{} read {}: {said}",
                self.program.display(),
                target.to_string_lossy()
            )));
        }
        Ok(said)
    }
}

/// Why [`Tool::check_confined`] did not show a tool confined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotShown {
    /// The check could not run to its end: the tool did not start (a
    /// confinement the child could not apply stops it before exec), or
    /// did not end. Nothing was shown either way.
    CouldNotVerify(String),
    /// The tool reached what it must not: the state directory, or
    /// loopback.
    GotThrough(String),
}

impl std::fmt::Display for NotShown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CouldNotVerify(reason) | Self::GotThrough(reason) => f.write_str(reason),
        }
    }
}

/// A command from [`Tool::command`]. It holds what the child confines
/// itself with until it is dropped, so it must outlive its spawn. Spawn it
/// once: an NVIDIA run's child adds rules naming its own `/proc` entries
/// to the ruleset it shares with the command, which a second child would
/// inherit.
#[derive(Debug)]
pub struct Command {
    command: tokio::process::Command,
}

impl std::ops::Deref for Command {
    type Target = tokio::process::Command;

    fn deref(&self) -> &Self::Target {
        &self.command
    }
}

impl std::ops::DerefMut for Command {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.command
    }
}

/// The child `spawn` starts, started on the blocking pool. Spawning is
/// synchronous: the fork, the sandbox's work in the child before exec,
/// and the exec, which the parent waits for, plus whatever `spawn` does
/// first ([`Tool::command`] opens and resolves the jail's inputs). On an
/// async worker that holds up every task queued behind it. The child is
/// still the runtime's: the blocking pool's threads run inside it.
///
/// Given up on (this future dropped), a spawn still waiting for a thread
/// of the pool never runs, and one already running does not fork: it
/// forks through [`Launch::spawn`], which refuses once its caller is gone.
/// A caller that times out or is cancelled has let go of its slot, or
/// cleaned its output directory, by the time a busy pool would get to it.
/// One given up on in the instant between that check and the fork is
/// dropped as it is returned, which kills it where it was spawned with
/// `kill_on_drop`.
pub async fn spawn_off_thread<F>(spawn: F) -> std::io::Result<tokio::process::Child>
where
    F: FnOnce(&Launch) -> std::io::Result<tokio::process::Child> + Send + 'static,
{
    let launch = Launch::default();
    let given_up = launch.given_up.clone();
    let task = tokio::task::spawn_blocking(move || spawn(&launch));
    // Dropped once it is done too, when both are no-ops.
    let _give_up = GiveUp {
        given_up,
        task: task.abort_handle(),
    };
    task.await
        .map_err(std::io::Error::other)
        .and_then(|spawned| spawned)
}

/// What a [`spawn_off_thread`] closure forks through: it says whether the
/// caller still waits for the child.
#[derive(Debug, Default)]
pub struct Launch {
    given_up: Arc<std::sync::atomic::AtomicBool>,
}

impl Launch {
    /// `command` spawned, unless its caller has given up on it: then an
    /// `Interrupted` error, and no fork.
    pub fn spawn(
        &self,
        command: &mut tokio::process::Command,
    ) -> std::io::Result<tokio::process::Child> {
        if self.given_up.load(std::sync::atomic::Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "given up on before it was started",
            ));
        }
        command.spawn()
    }
}

/// Dropped with the future awaiting a [`spawn_off_thread`]: its work, if
/// it has not started, is taken off the pool's queue, and if it has, its
/// [`Launch`] refuses to fork.
struct GiveUp {
    given_up: Arc<std::sync::atomic::AtomicBool>,
    task: tokio::task::AbortHandle,
}

impl Drop for GiveUp {
    fn drop(&mut self) {
        self.given_up
            .store(true, std::sync::atomic::Ordering::Release);
        self.task.abort();
    }
}

/// How a tool's run is scheduled: as anything else (`Now`), or at the
/// lowest CPU and I/O priority ([`low_priority`]) for work done ahead of
/// any play, which no one waits on yet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Priority {
    #[default]
    Now,
    Idle,
}

impl Priority {
    /// `command` run at this priority.
    pub fn apply(self, command: &mut tokio::process::Command) {
        if self == Priority::Idle {
            low_priority(command);
        }
    }
}

/// Run `command` at the lowest CPU and I/O priority there is (nice 19,
/// the idle I/O class): work done ahead of any play, which a playback, or
/// its conversion, never waits on.
pub fn low_priority(command: &mut tokio::process::Command) {
    // SAFETY: only setpriority(2) and ioprio_set(2), both async-signal-safe
    // syscalls, run between fork and exec; neither allocates or takes a
    // lock. Set there, before exec, every thread the program starts
    // inherits them. A failure (a kernel without ioprio) leaves the
    // default, and the program still runs.
    unsafe {
        command.pre_exec(|| {
            libc::setpriority(libc::PRIO_PROCESS, 0, 19);
            libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, IOPRIO_IDLE);
            Ok(())
        });
    }
}

/// Put the calling thread at the lowest CPU and I/O priority there is,
/// as [`low_priority`] puts a tool: for a read done in this process
/// ahead of any play, on a thread of its own that ends with it (Linux
/// keeps both per thread). A failure leaves the thread as it was.
pub fn low_priority_this_thread() {
    // SAFETY: setpriority(2) and ioprio_set(2) on the calling thread
    // (who 0) touch no memory of this process.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, IOPRIO_IDLE);
    }
}

/// `ioprio_set(2)`: the calling process.
pub const IOPRIO_WHO_PROCESS: libc::c_int = 1;
/// The idle class (3), in the class bits: I/O only when no one else
/// wants the disk.
const IOPRIO_IDLE: libc::c_int = 3 << 13;

#[cfg(target_env = "gnu")]
type Resource = libc::__rlimit_resource_t;
#[cfg(not(target_env = "gnu"))]
type Resource = libc::c_int;

/// Sets `resource` to at most `value`, soft and hard, so the program
/// cannot raise it again. A limit already lower stays.
fn lower(resource: Resource, value: u64) -> std::io::Result<()> {
    let mut now = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit(2) and setrlimit(2) with a valid pointer.
    unsafe {
        if libc::getrlimit(resource, &mut now) == -1 {
            return Err(std::io::Error::last_os_error());
        }
        let value = libc::rlim_t::try_from(value)
            .unwrap_or(libc::RLIM_INFINITY)
            .min(now.rlim_max);
        let new = libc::rlimit {
            rlim_cur: value.min(now.rlim_cur),
            rlim_max: value,
        };
        if libc::setrlimit(resource, &new) == -1 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// What an NVIDIA run's child adds to its ruleset for itself, after the
/// fork (see the module's doc): its own `/proc/self/task` to read, write
/// and truncate beneath, its own `/proc/self/maps` to read.
#[derive(Debug)]
struct OwnProc {
    /// The run's ruleset again: the same rules, through a second file
    /// descriptor, since `restrict_self` takes the first.
    ruleset: OwnedFd,
    /// The rights beneath `/proc/self/task`, as Landlock's bits.
    task: u64,
    /// The rights on `/proc/self/maps`.
    maps: u64,
}

/// `LANDLOCK_RULE_PATH_BENEATH`.
const LANDLOCK_RULE_PATH_BENEATH: libc::c_int = 1;

/// `struct landlock_path_beneath_attr`, packed as the kernel's is.
#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

impl OwnProc {
    /// Before the fork: a second descriptor of `ruleset`, and the rights,
    /// of those ABI `abi` has.
    fn new(ruleset: &RulesetCreated, abi: i32) -> std::io::Result<Self> {
        let fd: Option<OwnedFd> = ruleset.try_clone()?.into();
        let ruleset = fd.ok_or_else(|| std::io::Error::other("the Landlock ruleset has no fd"))?;
        let all = AccessFs::from_all(ABI::from(abi));
        // Truncate is ABI 3, which confining needs anyway.
        let task = (AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::Truncate) & all;
        let maps = BitFlags::from(AccessFs::ReadFile) & all;
        Ok(Self {
            ruleset,
            task: task.bits(),
            maps: maps.bits(),
        })
    }

    /// After the fork, in the child: its own entries added to the
    /// ruleset, before it confines itself.
    fn allow(&self) -> std::io::Result<()> {
        let ruleset = self.ruleset.as_raw_fd();
        add_own(
            ruleset,
            c"/proc/self/task",
            libc::O_PATH | libc::O_DIRECTORY,
            self.task,
        )?;
        add_own(ruleset, c"/proc/self/maps", libc::O_PATH, self.maps)
    }
}

/// After the fork: `access` beneath `path` (one of the child's own /proc
/// entries) added to `ruleset`. The `O_PATH` descriptor is left open, and
/// without `O_CLOEXEC`, so that the entry the rule names lives as long as
/// the run (see the module's doc).
fn add_own(
    ruleset: RawFd,
    path: &std::ffi::CStr,
    flags: libc::c_int,
    access: u64,
) -> std::io::Result<()> {
    // SAFETY: open(2) of a NUL-terminated literal.
    let fd = unsafe { libc::open(path.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let attr = PathBeneathAttr {
        allowed_access: access,
        parent_fd: fd,
    };
    // SAFETY: landlock_add_rule(2) reads `attr`, which outlives the call.
    let added = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset,
            LANDLOCK_RULE_PATH_BENEATH,
            &raw const attr,
            0 as libc::c_uint,
        )
    };
    if added != 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: the descriptor opened above, closed once.
        unsafe { libc::close(fd) };
        return Err(error);
    }
    Ok(())
}

/// The child confines itself to `ruleset`. After the fork: see
/// [`Tool::command`].
fn restrict(ruleset: RulesetCreated) -> std::io::Result<()> {
    match ruleset.restrict_self() {
        Ok(status) if status.ruleset == RulesetStatus::FullyEnforced => Ok(()),
        // Every right was asked for as a hard requirement, so this does
        // not happen; if it did, the run would not start half confined.
        Ok(_) => Err(std::io::Error::from_raw_os_error(libc::ENOTSUP)),
        Err(e) => Err(std::io::Error::from_raw_os_error(
            os_error(&e).unwrap_or(libc::EPERM),
        )),
    }
}

/// The errno beneath `error`, through the errors it wraps (the landlock
/// crate's wrap the call's, and `io::Error::other` wraps theirs).
fn os_error(error: &(dyn std::error::Error + 'static)) -> Option<i32> {
    let mut next = Some(error);
    while let Some(error) = next {
        next = match error.downcast_ref::<std::io::Error>() {
            Some(io) => {
                if let Some(code) = io.raw_os_error() {
                    return Some(code);
                }
                match io.get_ref() {
                    Some(inner) => Some(inner as &(dyn std::error::Error + 'static)),
                    None => error.source(),
                }
            }
            None => error.source(),
        };
    }
    None
}

/// The child loads the seccomp filters. Through prctl(2), not seccomp(2),
/// which systemd's @system-service does not allow. After the fork: see
/// [`Tool::command`].
pub(crate) fn install(filters: &Filters) -> std::io::Result<()> {
    // SAFETY: prctl(2) with integer arguments, and with a pointer to a
    // filter that lives as long as `filters` (the closure's).
    unsafe {
        if libc::prctl(
            libc::PR_SET_NO_NEW_PRIVS,
            1 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        ) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        for program in &filters.0 {
            let fprog = libc::sock_fprog {
                // At most BPF_MAXINSNS, which `filters` checked.
                len: program.len() as libc::c_ushort,
                filter: program.as_ptr().cast::<libc::sock_filter>().cast_mut(),
            };
            if libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER as libc::c_ulong,
                &raw const fprog,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// What a run's environment keeps from the server's: where programs and
/// their data are, and the GPU drivers' settings. Nothing else: the
/// server's environment may name its credentials, or hold a token.
const KEPT: &[&str] = &[
    "PATH",
    "LD_LIBRARY_PATH",
    "LOCALE_ARCHIVE",
    "TESSDATA_PREFIX",
    "FONTCONFIG_FILE",
    "FONTCONFIG_PATH",
    "LIBVA_DRIVER_NAME",
    "LIBVA_DRIVERS_PATH",
    "LIBVA_MESSAGING_LEVEL",
    "VDPAU_DRIVER",
    "CUDA_VISIBLE_DEVICES",
    "NVIDIA_VISIBLE_DEVICES",
    "__EGL_VENDOR_LIBRARY_DIRS",
    // Which Vulkan drivers the loader takes (PGPU-04): an operator may name
    // one, as RADV alone beside NVIDIA's.
    "VK_DRIVER_FILES",
    "VK_ICD_FILENAMES",
    // Where libvpl's dispatcher finds Intel's QSV runtime (PGPU-07): the
    // image names it here (nix/docker.nix).
    "ONEVPL_SEARCH_PATH",
];

fn environment(sandbox: &Inner, jail: &Jail) -> Vec<(OsString, OsString)> {
    environment_from(sandbox, jail, |key| std::env::var_os(key))
}

/// [`environment`], with `server` for the server's own environment.
fn environment_from(
    sandbox: &Inner,
    jail: &Jail,
    server: impl Fn(&str) -> Option<OsString>,
) -> Vec<(OsString, OsString)> {
    // An NVIDIA run on one card (PGPU-05) sees that card alone: the
    // server's own CUDA_VISIBLE_DEVICES, if it has one, is not kept then.
    let cuda = match (jail.gpu, sandbox.gpu.cuda_visible) {
        (GpuUse::Nvidia, Some(index)) => Some(index),
        _ => None,
    };
    let mut env: Vec<(OsString, OsString)> = KEPT
        .iter()
        .filter(|key| cuda.is_none() || **key != "CUDA_VISIBLE_DEVICES")
        .filter_map(|key| Some((OsString::from(key), server(key)?)))
        .collect();
    if let Some(index) = cuda {
        env.push(("CUDA_DEVICE_ORDER".into(), "PCI_BUS_ID".into()));
        env.push(("CUDA_VISIBLE_DEVICES".into(), index.to_string().into()));
    }
    // Caches and temporary files (fontconfig's, say) go where the run
    // may write, or nowhere.
    let home = jail
        .writes
        .first()
        .map_or_else(|| OsString::from("/"), |dir| dir.clone().into_os_string());
    for key in ["HOME", "TMPDIR", "XDG_CACHE_HOME"] {
        env.push((key.into(), home.clone()));
    }
    // Under `cargo llvm-cov` the server's own binary, run here confined (the
    // subtitle decoder), is instrumented too and writes a profile as it
    // exits. Where the parent's LLVM_PROFILE_FILE points, and the working
    // directory it falls back to, the jail refuses; the runtime's complaint
    // is then the last line on stderr, which is what a failed run reports.
    // Into the run's own directory instead. Only when the server itself has
    // the variable: a release build never does, and no other tool reads it.
    if server("LLVM_PROFILE_FILE").is_some()
        && let Some(dir) = jail.writes.first()
    {
        env.push((
            "LLVM_PROFILE_FILE".into(),
            dir.join("llvm-%p.profraw").into_os_string(),
        ));
    }
    if let Some(vulkan) = &jail.vulkan {
        // Shaders compiled again each run: a cache in the job's directory
        // would count against its scratch space and help no other job.
        env.push(("MESA_SHADER_CACHE_DISABLE".into(), "true".into()));
        env.push(("__GL_SHADER_DISK_CACHE".into(), "0".into()));
        if let Some((vendor, device)) = vulkan.pci_ids {
            env.push((
                "MESA_VK_DEVICE_SELECT".into(),
                format!("{vendor:04x}:{device:04x}!").into(),
            ));
        }
    }
    env
}

/// `program` as a real path: looked up in `PATH` if it is a bare name,
/// then with symlinks resolved, so the rule that lets it run names the
/// file itself.
#[expect(
    clippy::disallowed_methods,
    reason = "reached only through Tool::command and Sandbox::new, which block by design and run on the blocking pool or in tests"
)]
fn resolve(program: &Path) -> std::io::Result<PathBuf> {
    let found = if program.components().count() == 1 && !program.is_absolute() {
        std::env::var_os("PATH")
            .iter()
            .flat_map(std::env::split_paths)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("{} is not on PATH", program.display()),
                )
            })?
    } else {
        program.to_owned()
    };
    std::fs::canonicalize(found)
}

/// The system's programs and libraries, to read and run in every run.
/// Those missing on this host are left out.
const SYSTEM: &[&str] = &[
    "/nix/store",
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    // ffmpeg's subtitles filter (burned-in text) finds fonts through
    // fontconfig.
    "/etc/fonts",
];

/// The device nodes every run may use: the ones written to, then those
/// only read.
const DEVICES_WRITTEN: &[&str] = &["/dev/null", "/dev/full"];
const DEVICES_READ: &[&str] = &["/dev/zero", "/dev/random", "/dev/urandom"];

/// What the GPU drivers read, with a [`Jail::gpu`]: `/sys` for the
/// device's PCI ids, and NixOS's driver directory.
const GPU_READS: &[&str] = &["/sys", "/run/opengl-driver"];

/// The Landlock ruleset for `program` in `jail`, ready for the child to
/// confine itself with. Every right this kernel knows is handled, so
/// anything not allowed here is refused.
fn ruleset(
    abi: i32,
    sandbox: &Inner,
    program: Option<&Path>,
    jail: &Jail,
) -> std::io::Result<RulesetCreated> {
    let abi = ABI::from(abi);
    let all = AccessFs::from_all(abi);
    let net = AccessNet::from_all(abi);
    let scope = Scope::from_all(abi);
    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(all)
        .map_err(std::io::Error::other)?;
    // No TCP connect or bind at all (ABI 4): no port is allowed.
    if !net.is_empty() {
        ruleset = ruleset.handle_access(net).map_err(std::io::Error::other)?;
    }
    // No signal or abstract Unix socket out of the run (ABI 6).
    if !scope.is_empty() {
        ruleset = ruleset.scope(scope).map_err(std::io::Error::other)?;
    }
    let mut rules = Rules {
        abi,
        all,
        ruleset: ruleset.create().map_err(std::io::Error::other)?,
    };
    let run = AccessFs::from_read(abi);
    let read = AccessFs::ReadFile | AccessFs::ReadDir;
    for dir in SYSTEM {
        rules.allow(Path::new(dir), run, false)?;
    }
    if let Some(program) = program
        && !SYSTEM.iter().any(|dir| program.starts_with(dir))
    {
        rules.allow(program, run, true)?;
    }
    for device in DEVICES_WRITTEN {
        let access = AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::Truncate;
        rules.allow(Path::new(device), access, false)?;
    }
    for device in DEVICES_READ {
        rules.allow(Path::new(device), AccessFs::ReadFile.into(), false)?;
    }
    if jail.gpu != GpuUse::None {
        for device in sandbox.gpu.of(jail.gpu) {
            let access = AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::IoctlDev;
            rules.allow(device, access, false)?;
            // libdrm finds the render node by listing /dev/dri.
            if let Some(parent) = device.parent()
                && parent != Path::new("/dev")
            {
                rules.allow(parent, AccessFs::ReadDir.into(), false)?;
            }
        }
        for dir in GPU_READS {
            rules.allow(Path::new(dir), run, false)?;
        }
    }
    for dir in &jail.reads {
        rules.allow(dir, read, true)?;
    }
    for dir in &jail.writes {
        // Everything but running what it wrote.
        rules.allow(dir, all & !AccessFs::Execute, true)?;
    }
    for input in &jail.inputs {
        if let Some(file) = open_input(input, sandbox, jail)? {
            rules.allow_file(file, AccessFs::ReadFile.into())?;
        }
    }
    Ok(rules.ruleset)
}

/// A ruleset being filled.
struct Rules {
    abi: ABI,
    all: BitFlags<AccessFs>,
    ruleset: RulesetCreated,
}

impl Rules {
    /// `access` beneath `path`; a `path` that does not exist is an error
    /// only when it `must`.
    #[expect(
        clippy::disallowed_methods,
        reason = "reached only through Tool::command and Sandbox::new, which block by design and run on the blocking pool or in tests"
    )]
    fn allow(
        &mut self,
        path: &Path,
        access: BitFlags<AccessFs>,
        must: bool,
    ) -> std::io::Result<()> {
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if !must && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(std::io::Error::new(
                    e.kind(),
                    format!("{}: {e}", path.display()),
                ));
            }
        };
        self.allow_file(file, access)
    }

    /// `access` beneath what `file` is open on: that inode, whatever path
    /// leads to it later. A file that is not a directory gets only the
    /// rights a file can have.
    #[expect(
        clippy::disallowed_methods,
        reason = "reached only through Tool::command and Sandbox::new, which block by design and run on the blocking pool or in tests"
    )]
    fn allow_file(&mut self, file: File, access: BitFlags<AccessFs>) -> std::io::Result<()> {
        let mut access = access & self.all;
        if !file.metadata()?.is_dir() {
            access &= AccessFs::from_file(self.abi);
        }
        if access.is_empty() {
            return Ok(());
        }
        (&mut self.ruleset)
            .add_rule(PathBeneath::new(file, access))
            .map_err(std::io::Error::other)?;
        Ok(())
    }
}

/// `path`, opened to be read in a run; `None` if it does not exist.
#[expect(
    clippy::disallowed_methods,
    reason = "reached only through Tool::command and Sandbox::new, which block by design and run on the blocking pool or in tests"
)]
fn open_input(path: &Path, sandbox: &Inner, jail: &Jail) -> std::io::Result<Option<File>> {
    let refused = |why: String| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{}: {why}", path.display()),
        )
    };
    // Non-blocking: a FIFO in a library folder must not hang the open.
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !file.metadata()?.is_file() {
        return Err(refused("not a regular file".into()));
    }
    // Where the open ended up, symlinks followed: what the run would read.
    let real = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .map_err(|e| refused(format!("cannot tell where it leads: {e}")))?;
    let own = jail
        .reads
        .iter()
        .chain(&jail.writes)
        .filter_map(|dir| std::fs::canonicalize(dir).ok())
        .any(|dir| real.starts_with(dir));
    let shown = sandbox.shown.iter().any(|dir| real.starts_with(dir));
    if !own && !shown && sandbox.hidden.iter().any(|dir| real.starts_with(dir)) {
        return Err(refused(format!(
            "leads to {}, which a media tool may not read",
            real.display()
        )));
    }
    Ok(Some(file))
}

/// The most instructions a seccomp filter may have (BPF_MAXINSNS).
const BPF_MAXINSNS: usize = 4096;

/// The seccomp filters: the calls refused with `EPERM`, then `clone3`
/// refused with `ENOSYS` ([`refusing`]).
fn filters() -> Result<Filters, String> {
    refusing(
        refused_calls().map_err(|e| e.to_string())?,
        libc::EPERM as u32,
    )
}

/// Seccomp filters refusing `calls` with `errno`, then `clone3` with
/// `ENOSYS`, so that the C library starts threads with `clone`, whose
/// flags the first filter can see. The tools' list and the server's own
/// deny-list ([`crate::harden`]) are built alike; the lists stay apart.
pub(crate) fn refusing(
    calls: BTreeMap<i64, Vec<SeccompRule>>,
    errno: u32,
) -> Result<Filters, String> {
    let arch = TargetArch::try_from(std::env::consts::ARCH).map_err(|e| e.to_string())?;
    let refused = SeccompFilter::new(
        calls,
        SeccompAction::Allow,
        SeccompAction::Errno(errno),
        arch,
    )
    .map_err(|e| e.to_string())?;
    let clone3 = SeccompFilter::new(
        BTreeMap::from([(libc::SYS_clone3, Vec::new())]),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::ENOSYS as u32),
        arch,
    )
    .map_err(|e| e.to_string())?;
    compile([refused, clone3])
}

/// `filters` as BPF, each checked to fit in one program.
fn compile(filters: impl IntoIterator<Item = SeccompFilter>) -> Result<Filters, String> {
    let programs = filters
        .into_iter()
        .map(|filter| {
            let program: BpfProgram = filter
                .try_into()
                .map_err(|e: seccompiler::BackendError| e.to_string())?;
            if program.is_empty() || program.len() > BPF_MAXINSNS {
                return Err(format!(
                    "a seccomp filter of {} instructions",
                    program.len()
                ));
            }
            Ok(program)
        })
        .collect::<Result<_, String>>()?;
    Ok(Filters(programs))
}

/// The calls the first filter refuses: each always, or when its rule
/// holds.
fn refused_calls() -> Result<BTreeMap<i64, Vec<SeccompRule>>, seccompiler::BackendError> {
    let mut calls: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    for call in [
        // Another process's memory, or the kernel's.
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_pidfd_getfd,
        libc::SYS_kcmp,
        libc::SYS_perf_event_open,
        libc::SYS_bpf,
        libc::SYS_userfaultfd,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        // Mounts and namespaces: a user namespace would give the run
        // rights over a view of its own.
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_open_tree,
        libc::SYS_move_mount,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_mount_setattr,
        libc::SYS_open_by_handle_at,
        libc::SYS_name_to_handle_at,
        // Keyrings, modules, the clock, the machine.
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_kexec_load,
        libc::SYS_kexec_file_load,
        libc::SYS_reboot,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_acct,
        libc::SYS_quotactl,
        libc::SYS_syslog,
        libc::SYS_settimeofday,
        libc::SYS_clock_settime,
        libc::SYS_clock_adjtime,
        libc::SYS_adjtimex,
        libc::SYS_sethostname,
        libc::SYS_setdomainname,
        libc::SYS_vhangup,
        libc::SYS_fanotify_init,
        // Connecting to anything: with no mount namespace the host's Unix
        // sockets (D-Bus, the journal) are in plain sight, and Landlock
        // leaves a pathname socket open before ABI 9. These programs make
        // no connection; a socketpair needs none.
        libc::SYS_connect,
    ] {
        calls.insert(call, Vec::new());
    }
    // New processes: these programs only start threads.
    #[cfg(target_arch = "x86_64")]
    for call in [
        libc::SYS_fork,
        libc::SYS_vfork,
        libc::SYS_iopl,
        libc::SYS_ioperm,
        libc::SYS_uselib,
    ] {
        calls.insert(call, Vec::new());
    }
    calls.insert(
        libc::SYS_clone,
        vec![SeccompRule::new(vec![SeccompCondition::new(
            0,
            SeccompCmpArgLen::Qword,
            SeccompCmpOp::MaskedEq(libc::CLONE_THREAD as u64),
            0,
        )?])?],
    );
    // No network but Unix sockets, and of those only the connected kinds,
    // stream and seqpacket, made by socket(2) or socketpair(2). ffmpeg,
    // ffprobe and tesseract make none (strace of a probe, an encode, a
    // tile, an OCR run, and VA-API and Vulkan runs on AMD). CUDA, for
    // NVENC and NVDEC, makes seqpacket sockets: one bound to an abstract
    // name of its own, to pass UVM descriptors, and one that tries the
    // MPS control socket, whose connect is refused here as on a host
    // without MPS.
    let not_connected_kind = not_connected_kind()?;
    let mut socket = not_connected_kind.clone();
    socket.push(SeccompRule::new(vec![SeccompCondition::new(
        0,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::Ne,
        libc::AF_UNIX as u64,
    )?])?);
    calls.insert(libc::SYS_socket, socket);
    calls.insert(libc::SYS_socketpair, not_connected_kind);
    // sendto(2) with an address: send(2) gives it none.
    calls.insert(
        libc::SYS_sendto,
        vec![SeccompRule::new(vec![SeccompCondition::new(
            4,
            SeccompCmpArgLen::Qword,
            SeccompCmpOp::Ne,
            0,
        )?])?],
    );
    // Typing into the terminal the server was started from.
    calls.insert(
        libc::SYS_ioctl,
        [libc::TIOCSTI, libc::TIOCLINUX]
            .into_iter()
            .map(|request| {
                #[allow(
                    clippy::unnecessary_cast,
                    reason = "an ioctl request is a u64 here, an i32 in other C libraries"
                )]
                let request = request as u64;
                SeccompRule::new(vec![SeccompCondition::new(
                    1,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Eq,
                    request,
                )?])
            })
            .collect::<Result<_, _>>()?,
    );
    Ok(calls)
}

/// Rules matching a socket(2) or socketpair(2) whose type (argument 1,
/// less `SOCK_NONBLOCK` and `SOCK_CLOEXEC`) is anything but
/// `SOCK_STREAM` or `SOCK_SEQPACKET`. seccomp has no masked not-equal, so
/// each other type gets a rule of its own.
fn not_connected_kind() -> Result<Vec<SeccompRule>, seccompiler::BackendError> {
    /// The type's bits in the argument (the kernel's `SOCK_TYPE_MASK`).
    const SOCK_TYPE_MASK: u64 = 0xf;
    (0..=SOCK_TYPE_MASK)
        .filter(|kind| ![libc::SOCK_STREAM, libc::SOCK_SEQPACKET].contains(&(*kind as i32)))
        .map(|kind| {
            SeccompRule::new(vec![SeccompCondition::new(
                1,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::MaskedEq(SOCK_TYPE_MASK),
                kind,
            )?])
        })
        .collect()
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A spawn that takes seconds (a jail's input on a mount that hangs)
    /// holds up nothing else on the runtime, even a runtime of one
    /// thread: a short timer fires while it is still being made. Told by
    /// order, not by the clock, so a loaded machine does not fail it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_slow_spawn_does_not_hold_up_the_runtime() {
        let made = Arc::new(AtomicBool::new(false));
        let spawned = tokio::spawn(spawn_off_thread({
            let made = made.clone();
            move |launch| {
                std::thread::sleep(Duration::from_secs(5));
                made.store(true, Ordering::SeqCst);
                launch.spawn(tokio::process::Command::new("true").kill_on_drop(true))
            }
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !made.load(Ordering::SeqCst),
            "the timer waited for the spawn"
        );
        let mut child = spawned.await.unwrap().unwrap();
        assert!(child.wait().await.unwrap().success());
    }

    /// A child spawned on the blocking pool is the runtime's: its pipes
    /// are read and its exit is seen from the async side.
    #[tokio::test(flavor = "current_thread")]
    async fn a_child_spawned_off_thread_is_read_and_waited_on() {
        let child = spawn_off_thread(|launch| {
            launch.spawn(
                tokio::process::Command::new("sh")
                    .args(["-c", "sleep 0.2; echo said; exit 3"])
                    .stdout(std::process::Stdio::piped())
                    .kill_on_drop(true),
            )
        })
        .await
        .unwrap();
        let output = child.wait_with_output().await.unwrap();
        assert_eq!(output.stdout, b"said\n");
        assert_eq!(output.status.code(), Some(3));
    }

    /// A spawn's error comes back as it was.
    #[tokio::test(flavor = "current_thread")]
    async fn a_spawn_that_fails_says_why() {
        let error = spawn_off_thread(|launch| {
            launch.spawn(&mut tokio::process::Command::new(
                "/nonexistent/spoolframe-test-program",
            ))
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    /// A runtime whose blocking pool has one thread, so the pool's work
    /// runs in the order it was queued.
    fn one_blocking_thread() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    /// `future` polled once, then dropped: its caller gave up on it.
    async fn given_up_after_one_poll<F: std::future::Future>(future: F) {
        let mut future = Box::pin(future);
        std::future::poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }

    /// A spawn given up on while it waits for a thread of a busy blocking
    /// pool never runs: not later, once its caller has let go of what it
    /// was for.
    #[test]
    fn a_spawn_given_up_on_before_it_starts_never_runs() {
        let ran = Arc::new(AtomicBool::new(false));
        one_blocking_thread().block_on(async {
            let (free, freed) = std::sync::mpsc::channel::<()>();
            let held = tokio::task::spawn_blocking(move || freed.recv());
            let ran = ran.clone();
            given_up_after_one_poll(spawn_off_thread(move |launch| {
                ran.store(true, Ordering::SeqCst);
                launch.spawn(tokio::process::Command::new("true").kill_on_drop(true))
            }))
            .await;
            free.send(()).unwrap();
            held.await.unwrap().unwrap();
            // Queued after it on the one thread: the spawn would have run.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
        });
        assert!(!ran.load(Ordering::SeqCst), "the spawn ran");
    }

    /// A spawn given up on while it runs (its command still being made)
    /// does not fork once it gets there.
    #[test]
    fn a_spawn_given_up_on_while_it_runs_does_not_fork() {
        let (started, has_started) = std::sync::mpsc::channel();
        let (go_on, may_go_on) = std::sync::mpsc::channel::<()>();
        let (forked, has_forked) = std::sync::mpsc::channel();
        let spawn = spawn_off_thread(move |launch| {
            started.send(()).unwrap();
            may_go_on.recv().unwrap();
            let spawned = launch.spawn(tokio::process::Command::new("true").kill_on_drop(true));
            forked
                .send(spawned.as_ref().map(|_| ()).map_err(|e| e.kind()))
                .unwrap();
            spawned
        });
        one_blocking_thread().block_on(async {
            let mut spawn = Box::pin(spawn);
            std::future::poll_fn(|cx| {
                assert!(spawn.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            // Started, so past the queue: given up on now, it is the
            // closure that must not fork.
            has_started.recv().unwrap();
            drop(spawn);
            go_on.send(()).unwrap();
            assert_eq!(
                has_forked.recv().unwrap(),
                Err(std::io::ErrorKind::Interrupted)
            );
        });
    }

    /// Every CPU in the affinity mask, as the kernel lists it in
    /// /proc/self/status; a CPU quota leaves the list alone. Under a quota
    /// (`systemd-run -p CPUQuota=200%`, a container's `--cpus`)
    /// available_parallelism says fewer; the budget must not.
    #[test]
    fn the_memory_budget_counts_every_cpu_ffmpeg_starts_threads_for() {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let list = status
            .lines()
            .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
            .unwrap()
            .trim();
        let allowed: u64 = list
            .split(',')
            .map(|range| match range.split_once('-') {
                Some((a, b)) => b.parse::<u64>().unwrap() - a.parse::<u64>().unwrap() + 1,
                None => 1,
            })
            .sum();
        let per_core = Memory {
            base: 0,
            per_core: 1,
        };
        assert_eq!(per_core.bytes(), allowed, "allowed: {list}");
    }

    #[test]
    fn the_filters_compile_for_this_machine() {
        let filters = filters().unwrap();
        assert_eq!(filters.0.len(), 2);
        assert!(filters.0.iter().all(|f| !f.is_empty()));
    }

    #[test]
    fn a_mode_is_one_of_three_words() {
        assert_eq!("required".parse(), Ok(Mode::Required));
        assert_eq!("auto".parse(), Ok(Mode::Auto));
        assert_eq!("off".parse(), Ok(Mode::Off));
        assert!("on".parse::<Mode>().is_err());
    }

    fn with(mode: Mode, abi: Result<i32, LandlockAbsent>) -> Result<Sandbox, SandboxError> {
        Sandbox::with_landlock(mode, abi, Vec::new(), GpuDevices::default())
    }

    #[test]
    fn required_refuses_a_kernel_without_landlock() {
        let err = with(Mode::Required, Err(LandlockAbsent::NotInKernel)).unwrap_err();
        assert!(err.to_string().contains("no Landlock"), "{err}");
    }

    #[test]
    fn required_refuses_a_landlock_that_cannot_refuse_truncation() {
        let err = with(Mode::Required, Ok(2)).unwrap_err();
        assert!(err.to_string().contains("ABI 2"), "{err}");
    }

    #[test]
    fn auto_without_landlock_runs_with_seccomp_alone() {
        let sandbox = with(Mode::Auto, Err(LandlockAbsent::NotInKernel)).unwrap();
        assert!(!sandbox.confines());
        assert!(sandbox.0.seccomp.is_some());
    }

    #[test]
    fn off_confines_nothing() {
        let sandbox = with(Mode::Off, landlock_abi()).unwrap();
        assert!(!sandbox.confines());
        assert!(sandbox.0.seccomp.is_none());
    }

    #[test]
    fn auto_without_landlock_records_why() {
        let sandbox = with(Mode::Auto, Err(LandlockAbsent::NotEnabled)).unwrap();
        assert_eq!(
            *sandbox.confinement(),
            Confinement {
                mode: Mode::Auto,
                landlock: Some(Err(LandlockAbsent::NotEnabled)),
                seccomp: Some(Ok(())),
            }
        );
    }

    #[test]
    fn a_landlock_too_old_is_recorded_with_its_abi() {
        let sandbox = with(Mode::Auto, Ok(2)).unwrap();
        assert_eq!(
            sandbox.confinement().landlock,
            Some(Err(LandlockAbsent::TooOld(2)))
        );
    }

    #[test]
    fn off_records_nothing_asked() {
        let sandbox = with(Mode::Off, Err(LandlockAbsent::NotInKernel)).unwrap();
        assert_eq!(
            *sandbox.confinement(),
            Confinement {
                mode: Mode::Off,
                landlock: None,
                seccomp: None,
            }
        );
    }

    /// Needs a kernel with Landlock ABI 3 or later, as
    /// [`this_kernel_confines`] does.
    #[test]
    fn confined_records_the_abi_and_the_filter() {
        let abi = landlock_abi().unwrap();
        let sandbox = with(Mode::Required, Ok(abi)).unwrap();
        assert_eq!(
            *sandbox.confinement(),
            Confinement {
                mode: Mode::Required,
                landlock: Some(Ok(abi)),
                seccomp: Some(Ok(())),
            }
        );
    }

    #[test]
    fn a_missing_landlock_says_what_it_said_before() {
        assert_eq!(
            LandlockAbsent::NotEnabled.to_string(),
            "Landlock is not enabled on this kernel (add it to the lsm= boot parameter)"
        );
        let refused = LandlockAbsent::Refused("Operation not permitted".into()).to_string();
        assert!(refused.contains("SystemCallFilter"), "{refused}");
        assert!(refused.contains("--security-opt seccomp="), "{refused}");
    }

    /// A ruleset refused as it is made is told by its errno, wrapped as
    /// `ruleset` wraps the landlock crate's errors.
    #[test]
    fn the_errno_is_found_beneath_the_errors_that_wrap_it() {
        let wrapped = std::io::Error::other(std::io::Error::from_raw_os_error(libc::EPERM));
        assert_eq!(os_error(&wrapped), Some(libc::EPERM));
        assert_eq!(os_error(&std::io::Error::other("no errno")), None);
    }

    /// A sandbox kept out of `hidden`, unconfined (the hidden check is the
    /// same whatever the mode).
    fn hiding(mode: Mode, hidden: PathBuf) -> Result<Sandbox, SandboxError> {
        Sandbox::with_landlock(
            mode,
            Err(LandlockAbsent::NotInKernel),
            vec![hidden],
            GpuDevices::default(),
        )
    }

    /// Whether a run may read `path`: refused as hidden, or not.
    fn hidden_from(sandbox: &Sandbox, path: &Path) -> bool {
        match open_input(path, &sandbox.0, &Jail::new(Limits::PROBE)) {
            Ok(file) => {
                assert!(file.is_some(), "{} exists", path.display());
                false
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => true,
            Err(e) => panic!("{}: {e}", path.display()),
        }
    }

    /// CR-11 L63: the state directory named through a symlink is kept by
    /// where it leads, which is what a run's input resolves to.
    #[tokio::test]
    async fn a_hidden_dir_named_through_a_symlink_hides_what_it_leads_to() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-hidden-link").await;
        std::fs::create_dir_all(tmp.join("real/state")).unwrap();
        std::os::unix::fs::symlink(tmp.join("real"), tmp.join("link")).unwrap();
        std::fs::write(tmp.join("real/state/db"), b"secret").unwrap();
        std::fs::write(tmp.join("real/movie.mkv"), b"film").unwrap();
        let sandbox = hiding(Mode::Off, tmp.join("link/state")).unwrap();
        assert!(hidden_from(&sandbox, &tmp.join("real/state/db")));
        assert!(hidden_from(&sandbox, &tmp.join("link/state/db")));
        assert!(!hidden_from(&sandbox, &tmp.join("real/movie.mkv")));
    }

    /// PX-37: a copy the server made, in a directory shown inside the
    /// hidden state directory, is read as an input; the rest stays hidden.
    #[tokio::test]
    async fn a_shown_dir_inside_a_hidden_one_is_read() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-shown").await;
        std::fs::create_dir_all(tmp.join("state/optimized")).unwrap();
        std::fs::write(tmp.join("state/optimized/c1.mkv"), b"copy").unwrap();
        let sandbox = hiding(Mode::Off, tmp.join("state"))
            .unwrap()
            .showing(vec![tmp.join("state/optimized")])
            .unwrap();
        assert!(!hidden_from(&sandbox, &tmp.join("state/optimized/c1.mkv")));
    }

    /// A link in the shown directory to a hidden file is refused: what
    /// counts is where it leads.
    #[tokio::test]
    async fn a_link_out_of_a_shown_dir_into_a_hidden_one_is_refused() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-shown-link").await;
        std::fs::create_dir_all(tmp.join("state/optimized")).unwrap();
        std::fs::write(tmp.join("state/db"), b"secret").unwrap();
        std::os::unix::fs::symlink(tmp.join("state/db"), tmp.join("state/optimized/c1.mkv"))
            .unwrap();
        let sandbox = hiding(Mode::Off, tmp.join("state"))
            .unwrap()
            .showing(vec![tmp.join("state/optimized")])
            .unwrap();
        assert!(hidden_from(&sandbox, &tmp.join("state/optimized/c1.mkv")));
    }

    /// Showing the hidden directory itself, or one above it, is refused:
    /// it would show the database and the secrets.
    #[tokio::test]
    async fn showing_the_state_dir_itself_is_refused() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-show-state").await;
        std::fs::create_dir_all(tmp.join("state")).unwrap();
        let sandbox = hiding(Mode::Off, tmp.join("state")).unwrap();
        assert!(matches!(
            sandbox.showing(vec![tmp.join("state")]),
            Err(SandboxError::ShowsHidden { .. })
        ));
    }

    #[tokio::test]
    async fn showing_a_dir_above_the_state_dir_is_refused() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-show-above").await;
        std::fs::create_dir_all(tmp.join("state")).unwrap();
        let sandbox = hiding(Mode::Off, tmp.join("state")).unwrap();
        assert!(matches!(
            sandbox.showing(vec![tmp.to_path_buf()]),
            Err(SandboxError::ShowsHidden { .. })
        ));
    }

    /// One not made yet is kept by where it will be: its nearest existing
    /// ancestor resolved, the rest as named. Before, it could not be
    /// resolved, was kept as named, and never matched a run's input.
    #[tokio::test]
    async fn a_hidden_dir_not_made_yet_is_kept_by_where_it_will_be() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-hidden-later").await;
        std::fs::create_dir_all(tmp.join("real")).unwrap();
        std::os::unix::fs::symlink(tmp.join("real"), tmp.join("link")).unwrap();
        // Not one that cannot be resolved: `required` gets past it, to
        // the missing Landlock.
        let err = hiding(Mode::Required, tmp.join("link/state/sub")).unwrap_err();
        assert!(err.to_string().contains("no Landlock"), "{err}");
        let sandbox = hiding(Mode::Off, tmp.join("link/state/sub")).unwrap();
        std::fs::create_dir_all(tmp.join("real/state/sub")).unwrap();
        std::fs::write(tmp.join("real/state/sub/db"), b"secret").unwrap();
        assert!(hidden_from(&sandbox, &tmp.join("real/state/sub/db")));
    }

    /// One that cannot be resolved (here a path through a regular file)
    /// stops a `required` sandbox, naming it: the check would otherwise
    /// silently never match.
    #[tokio::test]
    async fn required_refuses_a_hidden_dir_that_cannot_be_resolved() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-hidden-bad").await;
        std::fs::write(tmp.join("file"), b"").unwrap();
        let bad = tmp.join("file/state");
        let err = hiding(Mode::Required, bad.clone()).unwrap_err();
        assert!(err.to_string().contains(&*bad.to_string_lossy()), "{err}");
    }

    /// Under `auto` or `off` it is kept as named, with a warning.
    #[tokio::test]
    async fn auto_keeps_a_hidden_dir_that_cannot_be_resolved_as_named() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-hidden-auto").await;
        std::fs::write(tmp.join("file"), b"").unwrap();
        let bad = tmp.join("file/state");
        for mode in [Mode::Auto, Mode::Off] {
            let sandbox = hiding(mode, bad.clone()).unwrap();
            assert_eq!(sandbox.0.hidden, std::slice::from_ref(&bad));
        }
    }

    /// A host with a render node and an NVIDIA card: a VA-API run gets the
    /// render node alone, an NVIDIA run NVIDIA's nodes alone, a run on no
    /// GPU none.
    #[tokio::test]
    async fn a_run_gets_the_device_nodes_of_the_gpu_it_uses_only() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-gpu-devices").await;
        let dev = tmp.to_path_buf();
        std::fs::create_dir_all(dev.join("dri")).unwrap();
        std::fs::create_dir_all(dev.join("nvidia-caps")).unwrap();
        for node in [
            "dri/renderD128",
            "nvidiactl",
            "nvidia-uvm",
            "nvidia0",
            "nvidia1",
            "nvidia-uvm-tools-not",
        ] {
            std::fs::write(dev.join(node), "").unwrap();
        }
        let render = dev.join("dri/renderD128");
        let devices = gpu_devices_in(&dev, Some(&render), true);

        assert_eq!(devices.of(GpuUse::Vaapi), [render]);
        assert_eq!(
            devices.of(GpuUse::Nvidia),
            [
                dev.join("nvidiactl"),
                dev.join("nvidia-uvm"),
                dev.join("nvidia-caps"),
                dev.join("nvidia0"),
                dev.join("nvidia1"),
            ]
        );
        assert!(devices.of(GpuUse::None).is_empty());
    }

    /// Without NVIDIA's encoders asked for, no NVIDIA node is looked for.
    #[tokio::test]
    async fn nvidia_s_nodes_are_left_out_unless_asked_for() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-gpu-no-nvidia").await;
        let dev = tmp.to_path_buf();
        std::fs::write(dev.join("nvidiactl"), "").unwrap();
        std::fs::write(dev.join("nvidia0"), "").unwrap();
        let devices = gpu_devices_in(&dev, None, false);
        assert!(devices.of(GpuUse::Nvidia).is_empty());
        assert!(devices.of(GpuUse::Vaapi).is_empty());
    }

    fn env_of(jail: &Jail) -> Vec<(String, String)> {
        environment(&Sandbox::off().0, jail)
            .into_iter()
            .map(|(k, v)| (k.into_string().unwrap(), v.into_string().unwrap()))
            .collect()
    }

    /// PGPU-04: a Vulkan run's environment turns the shader disk caches
    /// off and names its GPU to Mesa's device-select layer; any other
    /// run's has none of it.
    #[test]
    fn a_vulkan_run_names_its_gpu_and_caches_no_shader() {
        let plain = env_of(&Jail::new(Limits::PROBE).gpu(GpuUse::Vaapi));
        assert!(
            plain
                .iter()
                .all(|(k, _)| !k.starts_with("MESA_") && !k.starts_with("__GL")),
            "{plain:?}"
        );
        let vulkan = env_of(
            &Jail::new(Limits::PROBE)
                .gpu(GpuUse::Vaapi)
                .vulkan(Some(Vulkan {
                    pci_ids: Some((0x1002, 0x744c)),
                })),
        );
        for wanted in [
            ("MESA_SHADER_CACHE_DISABLE", "true"),
            ("__GL_SHADER_DISK_CACHE", "0"),
            ("MESA_VK_DEVICE_SELECT", "1002:744c!"),
        ] {
            assert!(
                vulkan.contains(&(wanted.0.to_owned(), wanted.1.to_owned())),
                "{wanted:?} in {vulkan:?}"
            );
        }
        let any_gpu = env_of(
            &Jail::new(Limits::PROBE)
                .gpu(GpuUse::Nvidia)
                .vulkan(Some(Vulkan::default())),
        );
        assert!(any_gpu.iter().all(|(k, _)| k != "MESA_VK_DEVICE_SELECT"));
        assert!(any_gpu.iter().any(|(k, _)| k == "__GL_SHADER_DISK_CACHE"));
    }

    /// The render node's PCI ids come from sysfs, through a by-path link
    /// too.
    #[tokio::test]
    async fn a_render_node_s_pci_ids_are_read_from_sysfs() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-pci-ids").await;
        let root = tmp.to_path_buf();
        let device = root.join("drm/renderD129/device");
        std::fs::create_dir_all(&device).unwrap();
        std::fs::write(device.join("vendor"), "0x1002\n").unwrap();
        std::fs::write(device.join("device"), "0x164e\n").unwrap();
        std::fs::create_dir_all(root.join("dev/dri/by-path")).unwrap();
        let node = root.join("dev/dri/renderD129");
        std::fs::write(&node, "").unwrap();
        let link = root.join("dev/dri/by-path/pci-0000:6d:00.0-render");
        std::os::unix::fs::symlink(&node, &link).unwrap();
        let drm = root.join("drm");
        assert_eq!(pci_ids(&drm, &node), Some((0x1002, 0x164e)));
        assert_eq!(pci_ids(&drm, &link), Some((0x1002, 0x164e)));
        assert_eq!(pci_ids(&drm, &root.join("dev/dri/renderD130")), None);
    }

    /// PGPU-05: one card's nodes. A VA-API card's run gets its render
    /// node alone; an NVIDIA card's the shared nodes and its own
    /// `/dev/nvidiaN`, not the other card's.
    #[tokio::test]
    async fn a_card_s_runs_get_that_card_s_nodes_only() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-gpu-card").await;
        let dev = tmp.to_path_buf();
        std::fs::create_dir_all(dev.join("dri")).unwrap();
        for node in [
            "dri/renderD128",
            "dri/renderD129",
            "nvidiactl",
            "nvidia-uvm",
            "nvidia-modeset",
            "nvidia0",
            "nvidia1",
        ] {
            std::fs::write(dev.join(node), "").unwrap();
        }
        let second = dev.join("dri/renderD129");
        let vaapi = GpuDevices::vaapi_card(&second);
        assert_eq!(vaapi.of(GpuUse::Vaapi), [second]);
        assert!(vaapi.of(GpuUse::Nvidia).is_empty());
        assert_eq!(vaapi.cuda_visible, None);

        let nvidia = GpuDevices::nvidia_card(&dev, 1, 1);
        assert_eq!(
            nvidia.of(GpuUse::Nvidia),
            [
                dev.join("nvidiactl"),
                dev.join("nvidia-uvm"),
                dev.join("nvidia-uvm-tools"),
                dev.join("nvidia-modeset"),
                dev.join("nvidia-caps"),
                dev.join("nvidia1"),
            ]
        );
        assert!(nvidia.of(GpuUse::Vaapi).is_empty());
        assert_eq!(nvidia.cuda_visible, Some(1));
    }

    /// An NVIDIA card's nodes are named, not looked for: one that is not
    /// there (no `nvidia-uvm-tools`, no `nvidia-caps` here) gets no rule,
    /// and the run is still made.
    #[tokio::test]
    async fn a_card_s_node_that_is_not_there_does_not_stop_its_runs() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-sandbox-gpu-missing").await;
        let dev = tmp.to_path_buf();
        for node in ["nvidiactl", "nvidia-uvm", "nvidia0"] {
            std::fs::write(dev.join(node), "").unwrap();
        }
        let gpu = GpuDevices::nvidia_card(&dev, 0, 0);
        let sandbox =
            Sandbox::with_landlock(Mode::Required, landlock_abi(), Vec::new(), gpu).unwrap();
        let made = Tool::new("sh", sandbox)
            .command_off_thread(Jail::new(Limits::PROBE).gpu(GpuUse::Nvidia))
            .await;
        assert!(made.is_ok(), "{:?}", made.err());
    }

    /// PGPU-07: a run is told where Intel's QSV runtime is, as the image
    /// tells the server, and still nothing the server's environment holds
    /// for itself.
    #[test]
    fn a_run_is_told_where_the_qsv_runtime_is() {
        let server = |key: &str| match key {
            "ONEVPL_SEARCH_PATH" => Some(OsString::from("/nix/store/x-vpl-gpu-rt/lib")),
            "SF_ENV_PLEX_TOKEN" => Some(OsString::from("secret")),
            _ => None,
        };
        let env: Vec<(OsString, OsString)> = environment_from(
            &Sandbox::off().0,
            &Jail::new(Limits::PROBE).gpu(GpuUse::Vaapi),
            server,
        );
        assert!(
            env.contains(&(
                "ONEVPL_SEARCH_PATH".into(),
                "/nix/store/x-vpl-gpu-rt/lib".into()
            )),
            "{env:?}"
        );
        assert!(
            !env.iter().any(|(key, _)| key == "SF_ENV_PLEX_TOKEN"),
            "{env:?}"
        );
    }

    /// An NVIDIA card's run is shown that card alone by CUDA; a VA-API or
    /// CPU run of the same sandbox is told nothing of CUDA.
    #[test]
    fn an_nvidia_card_s_run_sees_its_card_alone() {
        let card = Sandbox::off().with_gpu(GpuDevices {
            cuda_visible: Some(1),
            ..GpuDevices::default()
        });
        let env = |gpu: GpuUse| {
            environment(&card.0, &Jail::new(Limits::PROBE).gpu(gpu))
                .into_iter()
                .filter(|(key, _)| key.to_string_lossy().starts_with("CUDA_"))
                .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            env(GpuUse::Nvidia),
            ["CUDA_DEVICE_ORDER=PCI_BUS_ID", "CUDA_VISIBLE_DEVICES=1"]
        );
        for other in [GpuUse::Vaapi, GpuUse::None] {
            assert!(
                !env(other)
                    .iter()
                    .any(|e| e.starts_with("CUDA_DEVICE_ORDER")),
                "{other:?}"
            );
        }
    }

    #[test]
    fn this_kernel_confines() {
        let sandbox = with(Mode::Required, landlock_abi()).unwrap();
        assert!(sandbox.landlock_abi().unwrap() >= MIN_LANDLOCK_ABI);
        assert!(sandbox.0.seccomp.is_some());
    }
}
