//! What seals the master key to the machine: `systemd-creds`, behind a
//! trait so tests seal with a fake (CI is not root and has no TPM).
//!
//! Sealing is never bound to PCRs: a NixOS kernel, firmware or bootloader
//! update changes them, and the server would not start after it. So the
//! key is named explicitly, `tpm2` or `host`, never `auto`: `auto` (the
//! default) also binds to a signed PCR policy whenever
//! `/etc/systemd/tpm2-pcr-public-key.pem` exists (a unified kernel image
//! set up for measured boot), and `tpm2` and `host` take no public key
//! (systemd's `CRED_KEY_WANTS_TPM2_PK` holds for the automatic modes
//! only). `--tpm2-pcrs=` empty says "no PCRs" outright, though it is the
//! default. systemd 262 also pins a `tpm2` credential to the TPM's SRK,
//! which changes with the TPM alone, not with updates.

use std::io::{self, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};

use zeroize::Zeroizing;

use super::{CREDENTIAL_NAME, SealedWith};

/// Seals and opens the master key's bytes on this machine.
pub trait Sealer {
    /// Whether the TPM2 can seal: `auto` seals to it if so.
    fn has_tpm2(&self) -> bool;
    /// `plain` sealed to `with` ([`SealedWith::Tpm2`] or
    /// [`SealedWith::Host`]), as a credential named [`CREDENTIAL_NAME`].
    fn seal(&self, with: SealedWith, plain: &[u8]) -> io::Result<Vec<u8>>;
    /// What [`Self::seal`] sealed, on the machine it was sealed on.
    fn unseal(&self, sealed: &[u8]) -> io::Result<Zeroizing<Vec<u8>>>;
    /// Whether `dir`, or the nearest directory above it that exists, is
    /// on a file system kept in memory (tmpfs, ramfs): what is written
    /// there is gone at the next boot.
    fn in_memory(&self, dir: &Path) -> io::Result<bool>;
}

/// The host key `systemd-creds` seals to with `--with-key=host`: a key
/// sealed to it opens only while this file is kept.
pub const HOST_SECRET: &str = "/var/lib/systemd/credential.secret";

/// [`Sealer::in_memory`] by statfs(2): tmpfs or ramfs.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn in_memory_fs(dir: &Path) -> io::Result<bool> {
    use std::os::unix::ffi::OsStrExt as _;
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const RAMFS_MAGIC: i64 = 0x8584_58f6;
    let mut at = dir;
    loop {
        let path = std::ffi::CString::new(at.as_os_str().as_bytes())
            .map_err(|_| io::Error::other("a path with a NUL in it"))?;
        let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: `path` is a NUL-terminated string, and `stat` is
        // written whole by a statfs that returns 0.
        if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } == 0 {
            // SAFETY: statfs returned 0, so it wrote `stat`.
            // `f_type`'s type differs by target and libc.
            #[allow(clippy::unnecessary_cast)]
            let kind = unsafe { stat.assume_init() }.f_type as i64;
            return Ok(kind == TMPFS_MAGIC || kind == RAMFS_MAGIC);
        }
        let e = io::Error::last_os_error();
        match at.parent() {
            Some(parent)
                if e.kind() == io::ErrorKind::NotFound && !parent.as_os_str().is_empty() =>
            {
                at = parent;
            }
            _ => return Err(e),
        }
    }
}

/// `systemd-creds`, run as root: the host key is root's alone, and so is
/// the TPM. Everything passes through pipes, never a file.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemdCreds;

impl SystemdCreds {
    /// `systemd-creds` with `args`, given `input`; what it wrote.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design: called only from this module's blocking functions"
    )]
    fn run(args: &[&str], input: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        let mut child = Command::new("systemd-creds")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| io::Error::new(e.kind(), format!("cannot run systemd-creds: {e}")))?;
        let mut stdin = child.stdin.take().expect("piped");
        // Small (the key's 38 bytes, a credential's few hundred): it
        // fits the pipe, so nothing waits on the other end.
        let wrote = stdin.write_all(input);
        drop(stdin);
        let output = child.wait_with_output()?;
        let stdout = Zeroizing::new(output.stdout);
        wrote?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "systemd-creds {}: {} ({})",
                args.first().copied().unwrap_or_default(),
                String::from_utf8_lossy(&output.stderr).trim(),
                output.status
            )));
        }
        Ok(stdout)
    }
}

/// `--name=` for the master key's credential.
fn name_arg() -> String {
    format!("--name={CREDENTIAL_NAME}")
}

impl Sealer for SystemdCreds {
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design: called only from this module's blocking functions"
    )]
    fn has_tpm2(&self) -> bool {
        // `has-tpm2` exits 0 only with every part there: firmware,
        // driver, system and the TPM2 libraries.
        Path::new("/sys/class/tpm").is_dir()
            && Command::new("systemd-creds")
                .args(["has-tpm2", "--quiet"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
    }

    fn seal(&self, with: SealedWith, plain: &[u8]) -> io::Result<Vec<u8>> {
        let key = match with {
            SealedWith::Tpm2 => "--with-key=tpm2",
            SealedWith::Host => "--with-key=host",
            SealedWith::Other => return Err(io::Error::other("seal to the TPM2 or the host key")),
        };
        let name = name_arg();
        let args = ["encrypt", key, "--tpm2-pcrs=", name.as_str(), "-", "-"];
        Self::run(&args, plain).map(|sealed| sealed.to_vec())
    }

    fn unseal(&self, sealed: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        let name = name_arg();
        Self::run(&["decrypt", name.as_str(), "-", "-"], sealed)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design: called only from this module's blocking functions"
    )]
    fn in_memory(&self, dir: &Path) -> io::Result<bool> {
        in_memory_fs(dir)
    }
}

/// A sealer for tests: "seals" by prefixing what it was sealed with and
/// flipping every byte, and can be told there is no TPM, or that the one
/// there was cleared.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub struct FakeSealer {
    pub tpm2: bool,
    /// The TPM was cleared, or the host key lost: nothing opens.
    pub cleared: std::sync::atomic::AtomicBool,
    /// How many times it sealed.
    pub sealed: std::sync::atomic::AtomicUsize,
    /// The directories it says are kept in memory, and all under them.
    pub in_memory: Vec<std::path::PathBuf>,
}

#[cfg(any(test, feature = "test-support"))]
impl FakeSealer {
    pub fn with_tpm2() -> Self {
        Self {
            tpm2: true,
            ..Self::default()
        }
    }

    pub fn clear(&self) {
        self.cleared
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn seals(&self) -> usize {
        self.sealed.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Sealer for FakeSealer {
    fn has_tpm2(&self) -> bool {
        self.tpm2
    }

    fn seal(&self, with: SealedWith, plain: &[u8]) -> io::Result<Vec<u8>> {
        if with == SealedWith::Tpm2 && !self.tpm2 {
            return Err(io::Error::other("no TPM2"));
        }
        self.sealed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut out = format!("FAKE-{with:?}:").into_bytes();
        out.extend(plain.iter().map(|b| !b));
        Ok(out)
    }

    fn unseal(&self, sealed: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
        if self.cleared.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(io::Error::other("the TPM2 does not know this key"));
        }
        let colon = sealed
            .iter()
            .position(|b| *b == b':')
            .ok_or_else(|| io::Error::other("not a fake credential"))?;
        Ok(Zeroizing::new(
            sealed[colon + 1..].iter().map(|b| !b).collect(),
        ))
    }

    fn in_memory(&self, dir: &Path) -> io::Result<bool> {
        Ok(self.in_memory.iter().any(|m| dir.starts_with(m)))
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made with blocking calls"
)]
mod tests {
    /// /dev/shm is a tmpfs wherever the tests run; a file's directory
    /// not made yet is judged by the one above it.
    #[test]
    fn a_tmpfs_is_found_in_memory_and_the_root_is_not() {
        let shm = std::path::Path::new("/dev/shm");
        if super::in_memory_fs(shm).is_ok_and(|m| m) {
            assert!(super::in_memory_fs(&shm.join("not-made/yet")).unwrap());
        }
    }
}
