//! The backup commands run as root (RFC-012): an admin with sudo restores
//! the service's own state directory. Everything under it is the server
//! user's to change, links included, and root follows a link anywhere.
//! So the commands act as that user while they touch it: what they do is
//! then only what the server's user could do anyway.

use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

/// Who owns `state_dir`, or the nearest directory above it that exists:
/// the user a command acts as there.
fn owner_of(state_dir: &Path) -> io::Result<(u32, u32)> {
    let mut at = state_dir;
    loop {
        match std::fs::metadata(at) {
            Ok(meta) => return Ok((meta.uid(), meta.gid())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => match at.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => at = parent,
                _ => return Err(e),
            },
            Err(e) => return Err(e),
        }
    }
}

/// `state_dir` as root may act on it: its real path, no link in it, and
/// every directory above it root's and written by no one else, so no one
/// but root can swap a part of it for a link between now and what root
/// does there. Who owns it, and so who root acts as, is then decided on
/// the directory it acts on. The part not made yet is made under that.
pub fn pinned(state_dir: &Path) -> io::Result<std::path::PathBuf> {
    let mut there = state_dir;
    let mut rest = Vec::new();
    let real = loop {
        match std::fs::canonicalize(there) {
            Ok(real) => break real,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let (Some(parent), Some(name)) = (there.parent(), there.file_name()) else {
                    return Err(e);
                };
                rest.push(name.to_owned());
                there = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
            }
            Err(e) => return Err(e),
        }
    };
    let mut pinned = real.clone();
    for name in rest.into_iter().rev() {
        if name == ".." || name == "." {
            return Err(io::Error::other(format!(
                "{} names a directory through `..`: give its real path",
                state_dir.display()
            )));
        }
        pinned.push(name);
    }
    for dir in real.ancestors().skip(usize::from(pinned == real)) {
        let meta = std::fs::metadata(dir)?;
        if meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(io::Error::other(format!(
                "{} is above the state directory {} and may be changed by someone but root: \
                 root will not act there, where a link could lead it anywhere. Run this as the \
                 state directory's owner instead",
                dir.display(),
                pinned.display()
            )));
        }
    }
    Ok(pinned)
}

/// Acting as a state directory's owner, run as root, until dropped. Run
/// as anyone else, or over a directory root owns, it changes nothing.
///
/// The effective and real ids become the owner's, with no supplementary
/// groups (root's would open files of group root); the saved user id
/// stays root, so dropping it comes back, for what root asked to have
/// written where the owner cannot (a backup file in root's home). glibc
/// and musl apply each call to every thread of the process.
#[derive(Debug)]
#[must_use]
pub struct AsOwner(Option<Saved>);

#[derive(Debug)]
struct Saved {
    uid: [libc::uid_t; 3],
    gid: [libc::gid_t; 3],
    groups: Vec<libc::gid_t>,
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl AsOwner {
    pub fn enter(state_dir: &Path) -> io::Result<Self> {
        // SAFETY: geteuid(2) only reads the process's effective user id.
        if unsafe { libc::geteuid() } != 0 {
            return Ok(Self(None));
        }
        let (uid, gid) = owner_of(state_dir)?;
        if uid == 0 {
            return Ok(Self(None));
        }
        let saved = saved()?;
        // Groups first, then the group, then the user: each needs root.
        // SAFETY: setgroups(2) with no groups reads no memory.
        check(unsafe { libc::setgroups(0, std::ptr::null()) })?;
        let mut owner = Self(Some(saved));
        // SAFETY: plain system calls on ids; any failure is returned, and
        // `owner` puts back what was changed when dropped.
        check(unsafe { libc::setresgid(gid, gid, 0) })?;
        check(unsafe { libc::setresuid(uid, uid, 0) })?;
        // SAFETY: as above, reads only.
        if unsafe { libc::geteuid() } != uid || unsafe { libc::getegid() } != gid {
            owner.leave();
            return Err(io::Error::other(
                "cannot act as the state directory's owner",
            ));
        }
        Ok(owner)
    }

    fn leave(&mut self) {
        let Some(saved) = self.0.take() else {
            return;
        };
        // SAFETY: back to the ids read at `enter`; the saved user id is
        // root, so each is allowed. `groups` outlives the call.
        unsafe {
            let [ru, eu, su] = saved.uid;
            let [rg, eg, sg] = saved.gid;
            libc::setresuid(0, 0, 0);
            libc::setresgid(rg, eg, sg);
            libc::setgroups(saved.groups.len(), saved.groups.as_ptr());
            libc::setresuid(ru, eu, su);
        }
    }
}

impl Drop for AsOwner {
    fn drop(&mut self) {
        self.leave();
    }
}

/// The ids and groups the process runs with now.
fn saved() -> io::Result<Saved> {
    let (mut ru, mut eu, mut su) = (0, 0, 0);
    let (mut rg, mut eg, mut sg) = (0, 0, 0);
    // SAFETY: each pointer is to a local that outlives the call.
    check(unsafe { libc::getresuid(&mut ru, &mut eu, &mut su) })?;
    check(unsafe { libc::getresgid(&mut rg, &mut eg, &mut sg) })?;
    // SAFETY: a count of 0 only asks how many there are.
    let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    let mut groups = vec![0; usize::try_from(n).map_err(|_| io::Error::last_os_error())?];
    // SAFETY: `groups` has room for `n` ids.
    let n = unsafe { libc::getgroups(n, groups.as_mut_ptr()) };
    groups.truncate(usize::try_from(n).map_err(|_| io::Error::last_os_error())?);
    Ok(Saved {
        uid: [ru, eu, su],
        gid: [rg, eg, sg],
        groups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_owner_is_the_nearest_directory_s_that_exists() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-owner").await;
        let dir = tmp.as_ref();
        let meta = std::fs::metadata(dir).unwrap();
        let theirs = (meta.uid(), meta.gid());
        assert_eq!(owner_of(dir).unwrap(), theirs);
        assert_eq!(owner_of(&dir.join("not/yet/made")).unwrap(), theirs);
    }

    /// Root acts on a state directory only through directories no one but
    /// root may change: one under a user's directory is refused, and the
    /// one it acts on is the real path, links resolved once.
    #[tokio::test]
    async fn root_acts_only_below_directories_only_root_may_change() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-owner-pinned").await;
        let theirs = std::fs::metadata(tmp.as_ref()).unwrap();
        if theirs.uid() != 0 {
            let err = pinned(&tmp.as_ref().join("state")).unwrap_err();
            assert!(
                err.to_string().contains("as the state directory's owner"),
                "{err}"
            );
        }
        assert_eq!(pinned(Path::new("/..")).unwrap(), Path::new("/"));
        assert_eq!(
            pinned(Path::new("/no-such-dir-here/state")).unwrap(),
            Path::new("/no-such-dir-here/state")
        );
    }

    /// Run as anyone but root, nothing changes.
    #[tokio::test]
    async fn acting_as_the_owner_is_nothing_but_for_root() {
        // SAFETY: reads only.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-owner-plain").await;
        // SAFETY: reads only.
        let before = unsafe { libc::geteuid() };
        let owner = AsOwner::enter(tmp.as_ref()).unwrap();
        assert!(owner.0.is_none());
        // SAFETY: reads only.
        assert_eq!(unsafe { libc::geteuid() }, before);
    }
}
