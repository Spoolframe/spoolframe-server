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
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub(crate) fn owner_of(state_dir: &Path) -> io::Result<(u32, u32)> {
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

/// The user [`AsOwner::enter`] would act as over `state_dir`: `Some`
/// only run as root, over a directory another user owns. Asked without
/// switching users, for what root refuses before it acts as anyone.
pub fn acts_as(state_dir: &Path) -> io::Result<Option<u32>> {
    Ok(other_owner(state_dir)?.map(|(uid, _)| uid))
}

/// The ids of `state_dir`'s owner when root would act as them: run as
/// root, over a directory another user owns.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design: called only from this module's blocking functions"
)]
fn other_owner(state_dir: &Path) -> io::Result<Option<(u32, u32)>> {
    if !crate::files::is_root() {
        return Ok(None);
    }
    let (uid, gid) = owner_of(state_dir)?;
    Ok((uid != 0).then_some((uid, gid)))
}

/// Refuse to run the server as root on a state directory another user
/// owns (or, where it is not made yet, the nearest directory above it
/// that is): a Docker volume of uid 1000 under `--user 0`, say. Root
/// makes nothing in another user's directory, so such a server would
/// fail part way into its start, on whatever file it made first. Checked
/// first, before anything touches the state directory. The message says
/// both ways out.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
pub fn refuse_root_server(state_dir: &Path) -> Result<(), String> {
    if !crate::files::is_root() {
        return Ok(());
    }
    let (uid, gid) = owner_of(state_dir)
        .map_err(|e| format!("cannot tell who owns {}: {e}", state_dir.display()))?;
    match root_server_refusal(0, (uid, gid), state_dir) {
        Some(refused) => Err(refused),
        None => Ok(()),
    }
}

/// Why a server run as `euid` does not start on `state_dir`, which user
/// and group `owner` own: only root, over a directory not root's.
pub(crate) fn root_server_refusal(
    euid: u32,
    (uid, gid): (u32, u32),
    state_dir: &Path,
) -> Option<String> {
    if euid != 0 || uid == 0 {
        return None;
    }
    let dir = state_dir.display();
    Some(format!(
        "the server runs as root, and its state directory {dir} (or the folder it is to be \
         made in) belongs to user {uid}, group {gid}. Root makes nothing in another user's \
         folder, so the server stops here and changes nothing. Do one of these:\n\
         - To keep the server running as root, give the folder to root: \
         `chown -R root:root {dir}`.\n\
         - Or run the server as the folder's owner: in Docker, `--user {uid}:{gid}`, and for a \
         GPU at /dev/dri add the render node's group by number, \
         `--group-add \"$(stat -c %g /dev/dri/renderD128)\"` (the image's /etc/group has \
         no render group); under systemd, `User=` and `Group=`."
    ))
}

/// `state_dir` as root may act on it: its real path, no link in it, and
/// every directory above it root's and written by no one else, so no one
/// but root can swap a part of it for a link between now and what root
/// does there. Who owns it, and so who root acts as, is then decided on
/// the directory it acts on. The part not made yet is made under that.
#[expect(
    clippy::disallowed_methods,
    reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
)]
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
    for (n, dir) in real.ancestors().enumerate() {
        let meta = std::fs::metadata(dir)?;
        let itself = n == 0 && pinned == real;
        if open_to_others(meta.uid(), meta.mode(), itself) {
            return Err(io::Error::other(open_refusal(
                dir,
                &pinned,
                itself,
                meta.uid(),
            )));
        }
    }
    Ok(pinned)
}

/// Why root does not act through `dir`, which user `uid` owns, at or
/// (not `itself`) above the state directory `state_dir`, and the way out:
/// a directory of root's that others may write is made root's alone; one
/// of another user's leaves running as the state directory's owner.
fn open_refusal(dir: &Path, state_dir: &Path, itself: bool, uid: u32) -> String {
    let place = if itself { "is" } else { "is above" };
    let fix = if uid == 0 {
        format!(
            "Make it root's alone, `chmod go-w {}`, or run this as the state directory's \
             owner instead",
            dir.display()
        )
    } else {
        "Run this as the state directory's owner instead".to_owned()
    };
    format!(
        "{} {place} the state directory {} and may be changed by someone but root: root \
         will not act there, where a link could lead it anywhere. {fix}",
        dir.display(),
        state_dir.display()
    )
}

/// Whether a directory of user `uid` and `mode` lets someone but root
/// change what root does through it. Above the state directory: any not
/// root's, or that its group or others may write. The state directory
/// `itself`: root's, that its group or others may write, as root then
/// acts there as root; one another user owns, root acts in as that user.
fn open_to_others(uid: u32, mode: u32, itself: bool) -> bool {
    let written_by_others = mode & 0o022 != 0;
    if itself {
        uid == 0 && written_by_others
    } else {
        uid != 0 || written_by_others
    }
}

/// A state directory a command works in: by its path, or, when root
/// acts as another user there, through the directory root opened.
///
/// Root opens it, by the [`pinned`] path, before it acts as the owner.
/// The owner then needs search permission on the directory itself only,
/// not on the directories above it. A systemd unit with `DynamicUser=`
/// keeps its `StateDirectory=` under `/var/lib/private`, which is root's
/// with mode 0700. The unit's own user cannot pass through it, and
/// systemd lets only the unit's own processes reach the directory.
/// What the owner then makes there is still the owner's, made as the
/// owner, and nothing above the directory is followed: the pinned path
/// has no link in it, and only root may change a directory above it.
#[derive(Debug)]
pub struct OpenedDir {
    path: std::path::PathBuf,
    through: std::path::PathBuf,
    _dir: Option<std::fs::File>,
}

impl OpenedDir {
    /// `dir` by its own path, nothing opened: for whoever can reach it
    /// so, as a user in a directory of their own, or root in root's.
    pub fn by_path(dir: &Path) -> Self {
        Self {
            path: dir.to_owned(),
            through: dir.to_owned(),
            _dir: None,
        }
    }

    /// `dir`, opened now (as root), for user `owner` to work in through
    /// `/proc/self/fd`. Refused unless `dir` is a directory, not a link,
    /// and `owner`'s: what root opens is what it acts in as that user.
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking by design (clippy.toml lists it): its callers run it off the async workers"
    )]
    pub fn for_owner(dir: &Path, owner: u32) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::os::unix::io::AsRawFd as _;
        // O_PATH: pinned and fstat'ed, never read, so it needs no read
        // permission on the directory. A container's root may have
        // CAP_SETUID without CAP_DAC_OVERRIDE, and the owner's directory
        // is mode 0700. (std needs an access mode; with O_PATH the
        // kernel ignores it.)
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir)?;
        let meta = opened.metadata()?;
        if meta.uid() != owner {
            return Err(io::Error::other(format!(
                "{} belongs to user {}, not to user {owner}, whom root acts as there",
                dir.display(),
                meta.uid()
            )));
        }
        // The kernel opens this link to the open directory itself, and
        // asks no permission of the directories above it. Without /proc
        // it is not there, or is something else.
        let through = Path::new("/proc/self/fd").join(opened.as_raw_fd().to_string());
        match std::fs::metadata(&through) {
            Ok(there) if (there.dev(), there.ino()) == (meta.dev(), meta.ino()) => {}
            _ => {
                return Err(io::Error::other(format!(
                    "cannot reach {} through /proc/self/fd (is /proc mounted?)",
                    dir.display()
                )));
            }
        }
        Ok(Self {
            path: dir.to_owned(),
            through,
            _dir: Some(opened),
        })
    }

    /// The path the directory was opened by, for messages.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The path to join file names to while it is open: its own path,
    /// or for [`OpenedDir::for_owner`] the open directory's.
    pub fn through(&self) -> &Path {
        &self.through
    }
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
        match other_owner(state_dir)? {
            Some((uid, gid)) => Self::enter_ids(uid, gid),
            None => Ok(Self(None)),
        }
    }

    /// The user it acts as: `Some` only run as root, over a directory
    /// another user owns.
    pub fn acting_as(&self) -> Option<u32> {
        // SAFETY: reads only.
        self.0.as_ref().map(|_| unsafe { libc::geteuid() })
    }

    /// `f` run as root, as this process was before it acted as the
    /// owner; then the owner again. For what root was asked to read or
    /// write outside the state directory (a backup file).
    pub fn as_root<T>(&mut self, f: impl FnOnce() -> T) -> io::Result<T> {
        if self.0.is_none() {
            return Ok(f());
        }
        // SAFETY: reads only.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        self.leave();
        let done = f();
        *self = Self::enter_ids(uid, gid)?;
        Ok(done)
    }

    fn enter_ids(uid: libc::uid_t, gid: libc::gid_t) -> io::Result<Self> {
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
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {

    /// A server run as root over a folder of uid 1000 stops, and says
    /// both ways out: give the folder to root, or run as its owner.
    #[test]
    fn root_over_another_user_s_folder_is_refused_naming_both_fixes() {
        let dir = std::path::Path::new("/var/lib/spoolframe");
        let refused = super::root_server_refusal(0, (1000, 100), dir).expect("refused");
        assert!(
            refused.contains("chown -R root:root /var/lib/spoolframe"),
            "{refused}"
        );
        assert!(refused.contains("--user 1000:100"), "{refused}");
        assert!(
            refused.contains(r#"--group-add "$(stat -c %g /dev/dri/renderD128)""#),
            "{refused}"
        );
        assert!(!refused.contains("often `render`"), "{refused}");
        assert!(!refused.contains("run as root"), "{refused}");
    }

    /// Root over its own folder, and anyone but root, start.
    #[test]
    fn root_over_its_own_folder_and_a_user_over_any_start() {
        let dir = std::path::Path::new("/var/lib/spoolframe");
        assert_eq!(super::root_server_refusal(0, (0, 0), dir), None);
        assert_eq!(super::root_server_refusal(1000, (0, 0), dir), None);
        assert_eq!(super::root_server_refusal(1000, (1000, 100), dir), None);
    }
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

    /// A state directory root acts in as root may be written by root
    /// alone, as the directories above it; one another user owns is that
    /// user's to make writable, as root acts there as them.
    #[test]
    fn root_acts_as_root_only_in_a_state_directory_root_alone_may_change() {
        assert!(open_to_others(0, 0o40775, true), "group-writable, root's");
        assert!(open_to_others(0, 0o40757, true), "world-writable, root's");
        assert!(!open_to_others(0, 0o40755, true));
        assert!(!open_to_others(1000, 0o40775, true), "acts as its owner");
        assert!(open_to_others(1000, 0o40755, false), "above, not root's");
        assert!(open_to_others(0, 0o40775, false), "above, group-writable");
        assert!(!open_to_others(0, 0o40755, false));
    }

    /// A directory of root's that others may write is made root's alone
    /// by the message's command; one of another user's is left to them.
    #[test]
    fn a_refusal_says_how_to_make_a_directory_root_s_alone() {
        let (dir, state) = (Path::new("/srv/sf"), Path::new("/srv/sf"));
        assert!(open_refusal(dir, state, true, 0).contains("`chmod go-w /srv/sf`"));
        assert!(!open_refusal(Path::new("/home/a"), state, false, 1000).contains("chmod"));
    }

    /// Opened for its owner, a directory is reached through
    /// `/proc/self/fd`, and a file made there is in it.
    #[tokio::test]
    async fn a_directory_opened_for_its_owner_is_reached_through_proc() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-owner-opened").await;
        let dir = tmp.as_ref();
        let me = std::fs::metadata(dir).unwrap().uid();
        let opened = OpenedDir::for_owner(dir, me).unwrap();
        assert!(opened.through().starts_with("/proc/self/fd"));
        assert_eq!(opened.path(), dir);
        std::fs::write(opened.through().join("made"), b"x").unwrap();
        assert!(dir.join("made").exists());
        let plain = OpenedDir::by_path(dir);
        assert_eq!(plain.through(), dir);
    }

    /// Root pins the directory without reading it: one its owner may
    /// only search (here mode 0100, as a mode-0700 directory is to a
    /// root without CAP_DAC_OVERRIDE or CAP_DAC_READ_SEARCH, in a
    /// container) is still opened, and reached through `/proc`.
    #[tokio::test]
    async fn a_directory_that_cannot_be_read_is_still_opened_for_its_owner() {
        use std::os::unix::fs::PermissionsExt as _;
        if crate::files::is_root() {
            // Root reads any directory: nothing is modelled.
            return;
        }
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-owner-unreadable").await;
        let dir = tmp.as_ref().join("state");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("kept"), b"x").unwrap();
        let me = std::fs::metadata(&dir).unwrap().uid();
        let mode = |mode| {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o100);
        let opened = OpenedDir::for_owner(&dir, me);
        let read = opened.as_ref().map(|opened| {
            (
                opened.through().starts_with("/proc/self/fd"),
                std::fs::read(opened.through().join("kept")),
            )
        });
        mode(0o700);
        let (through_proc, kept) = read.unwrap();
        assert!(through_proc);
        assert_eq!(kept.unwrap(), b"x");
    }

    /// Root opens only a directory of the user it acts as: one of
    /// another user's, or a link, is refused.
    #[tokio::test]
    async fn a_directory_not_the_owner_s_or_a_link_is_not_opened_for_them() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-owner-not-theirs").await;
        let dir = tmp.as_ref().join("state");
        std::fs::create_dir(&dir).unwrap();
        let me = std::fs::metadata(&dir).unwrap().uid();
        let refused = OpenedDir::for_owner(&dir, me + 1).unwrap_err();
        assert!(
            refused.to_string().contains("whom root acts as"),
            "{refused}"
        );
        let link = tmp.as_ref().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        let refused = OpenedDir::for_owner(&link, me).unwrap_err();
        // O_NOFOLLOW with O_DIRECTORY: Linux says ENOTDIR, others ELOOP.
        assert!(
            matches!(refused.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)),
            "{refused}"
        );
    }

    /// Run as anyone but root, `relay run` is never refused as root's:
    /// no one is acted as, whoever owns the directory.
    #[test]
    fn only_root_acts_as_a_directory_s_owner() {
        if crate::files::is_root() {
            return;
        }
        assert_eq!(acts_as(Path::new("/")).unwrap(), None);
    }

    /// Run as anyone but root, nothing changes.
    #[tokio::test]
    async fn acting_as_the_owner_is_nothing_but_for_root() {
        if crate::files::is_root() {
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
