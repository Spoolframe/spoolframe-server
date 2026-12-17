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
///
/// A process left part way between the owner and root, or root where it
/// should be the owner with no caller to tell, aborts: it must not carry
/// on as root believing it is the owner.
#[derive(Debug)]
#[must_use]
pub struct AsOwner(Switch<Os>);

impl AsOwner {
    pub fn enter(state_dir: &Path) -> io::Result<Self> {
        match other_owner(state_dir)? {
            Some((uid, gid)) => Switch::enter(Os, uid, gid).map(Self),
            None => Ok(Self(Switch::idle(Os))),
        }
    }

    /// The user it acts as: `Some` only run as root, over a directory
    /// another user owns.
    pub fn acting_as(&self) -> Option<u32> {
        self.0.acting_as()
    }

    /// `f` run as root, as this process was before it acted as the
    /// owner; then the owner again, even when `f` unwinds. For what root
    /// was asked to read or write outside the state directory (a backup
    /// file). An error, if the owner cannot be acted as again, leaves the
    /// process as it was before [`AsOwner::enter`], and this acting as
    /// no one.
    pub fn as_root<T>(&mut self, f: impl FnOnce() -> T) -> io::Result<T> {
        self.0.as_root(f)
    }
}

/// The ids and groups a process runs with.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Saved {
    uid: [libc::uid_t; 3],
    gid: [libc::gid_t; 3],
    groups: Vec<libc::gid_t>,
}

/// The process's credentials, as [`Switch`] reads and changes them: the
/// system calls ([`Os`]), or a test's stand-in that records them.
trait Credentials {
    /// The real, effective and saved ids, and the supplementary groups.
    fn ids(&self) -> io::Result<Saved>;
    /// The effective user and group ids.
    fn effective(&self) -> (libc::uid_t, libc::gid_t);
    fn set_groups(&self, groups: &[libc::gid_t]) -> io::Result<()>;
    fn set_gids(&self, gid: [libc::gid_t; 3]) -> io::Result<()>;
    fn set_uids(&self, uid: [libc::uid_t; 3]) -> io::Result<()>;
    /// The credentials are neither the owner's nor what they were, and no
    /// caller is told: stop. The process's own never returns.
    fn fail_stop(&self, why: &str);
}

/// This process's credentials, by system call.
#[derive(Debug)]
struct Os;

fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl Credentials for Os {
    fn ids(&self) -> io::Result<Saved> {
        let (mut ru, mut eu, mut su) = (0, 0, 0);
        let (mut rg, mut eg, mut sg) = (0, 0, 0);
        // SAFETY: each pointer is to a local that outlives the call.
        check(unsafe { libc::getresuid(&mut ru, &mut eu, &mut su) })?;
        // SAFETY: as above.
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

    fn effective(&self) -> (libc::uid_t, libc::gid_t) {
        // SAFETY: reads only.
        unsafe { (libc::geteuid(), libc::getegid()) }
    }

    fn set_groups(&self, groups: &[libc::gid_t]) -> io::Result<()> {
        // SAFETY: setgroups(2) reads `groups.len()` ids from a slice that
        // outlives the call; with none it reads no memory.
        check(unsafe { libc::setgroups(groups.len(), groups.as_ptr()) })
    }

    fn set_gids(&self, [r, e, s]: [libc::gid_t; 3]) -> io::Result<()> {
        // SAFETY: a plain system call on ids; any failure is returned.
        check(unsafe { libc::setresgid(r, e, s) })
    }

    fn set_uids(&self, [r, e, s]: [libc::uid_t; 3]) -> io::Result<()> {
        // SAFETY: a plain system call on ids; any failure is returned.
        check(unsafe { libc::setresuid(r, e, s) })
    }

    fn fail_stop(&self, why: &str) {
        // Straight to stderr: the process aborts next, so a log line
        // may never be written.
        say_stopping(io::stderr().lock(), why);
        std::process::abort();
    }
}

/// Say on `out` why the process stops, as best it can: a write that
/// fails is let go, never a panic, so the caller always reaches
/// `abort()`. A panic there could unwind to a `catch_unwind` while the
/// process holds part root's and part another user's credentials.
fn say_stopping(mut out: impl io::Write, why: &str) {
    let _ = writeln!(out, "spoolframe: {why}; stopping");
    let _ = out.flush();
}

/// Acting as another user while `saved` holds what the process was.
#[derive(Debug)]
struct Switch<C: Credentials> {
    creds: C,
    saved: Option<Saved>,
}

impl<C: Credentials> Switch<C> {
    fn idle(creds: C) -> Self {
        Self { creds, saved: None }
    }

    fn enter(creds: C, uid: libc::uid_t, gid: libc::gid_t) -> io::Result<Self> {
        let mut switch = Self::idle(creds);
        switch.act_as(uid, gid)?;
        Ok(switch)
    }

    fn acting_as(&self) -> Option<u32> {
        self.saved.as_ref().map(|_| self.creds.effective().0)
    }

    /// Become user `uid` and group `gid`, keeping what the process was.
    /// Refused part way, what was changed is put back, and the error
    /// returned; if it cannot be put back, the process stops. Refused at
    /// the first change, nothing changed: the error is returned, and
    /// nothing is put back. Where `setgroups` is denied outright (a user
    /// namespace), putting back would be refused too, and stop a process
    /// that is still what it was.
    fn act_as(&mut self, uid: libc::uid_t, gid: libc::gid_t) -> io::Result<()> {
        let saved = self.creds.ids()?;
        // Groups first, then the group, then the user: each needs root.
        self.creds.set_groups(&[])?;
        self.saved = Some(saved);
        let entered = self.become_owner(uid, gid);
        if entered.is_err()
            && let Err(e) = self.leave()
        {
            self.creds.fail_stop(&format!(
                "could not act as user {uid}, nor go back to the user it ran as: {e}"
            ));
        }
        entered
    }

    /// The rest of [`Switch::act_as`], the groups dropped.
    fn become_owner(&self, uid: libc::uid_t, gid: libc::gid_t) -> io::Result<()> {
        self.creds.set_gids([gid, gid, 0])?;
        self.creds.set_uids([uid, uid, 0])?;
        if self.creds.effective() != (uid, gid) {
            return Err(io::Error::other(
                "cannot act as the state directory's owner",
            ));
        }
        Ok(())
    }

    /// Back to the ids and groups kept at [`Switch::act_as`]. The saved
    /// user id is root, so each call is allowed; root first, as only
    /// root may set the groups. `saved` is let go only once every call
    /// succeeded.
    fn leave(&mut self) -> io::Result<()> {
        let Some(saved) = &self.saved else {
            return Ok(());
        };
        self.creds.set_uids([0, 0, 0])?;
        self.creds.set_gids(saved.gid)?;
        self.creds.set_groups(&saved.groups)?;
        self.creds.set_uids(saved.uid)?;
        self.saved = None;
        Ok(())
    }

    fn as_root<T>(&mut self, f: impl FnOnce() -> T) -> io::Result<T> {
        if self.saved.is_none() {
            return Ok(f());
        }
        let (uid, gid) = self.creds.effective();
        if let Err(e) = self.leave() {
            // The first call back to root was refused: nothing changed,
            // and the caller hears why. Any later one leaves root with
            // the owner's groups, or root's with another's ids.
            if self.creds.effective().0 != uid {
                self.creds.fail_stop(&format!(
                    "went part way back from user {uid} to root and no further: {e}"
                ));
            }
            return Err(e);
        }
        let mut again = OwnerAgain {
            switch: self,
            uid,
            gid,
            armed: true,
        };
        let done = f();
        again.armed = false;
        again.switch.act_as(uid, gid)?;
        Ok(done)
    }
}

impl<C: Credentials> Drop for Switch<C> {
    fn drop(&mut self) {
        if let Err(e) = self.leave() {
            self.creds
                .fail_stop(&format!("could not go back to the user it ran as: {e}"));
        }
    }
}

/// The owner again once [`Switch::as_root`]'s closure unwinds: the code
/// that catches the panic, or runs `Drop`s on the way, must not run as
/// root. Disarmed on the way out without a panic, where the caller hears
/// of a refusal.
struct OwnerAgain<'a, C: Credentials> {
    switch: &'a mut Switch<C>,
    uid: libc::uid_t,
    gid: libc::gid_t,
    armed: bool,
}

impl<C: Credentials> Drop for OwnerAgain<'_, C> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Err(e) = self.switch.act_as(self.uid, self.gid) {
            self.switch.creds.fail_stop(&format!(
                "could not act as user {} again after a panic as root: {e}",
                self.uid
            ));
        }
    }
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
        assert!(owner.0.saved.is_none());
        // SAFETY: reads only.
        assert_eq!(unsafe { libc::geteuid() }, before);
    }

    /// A stand-in for the process's credentials, with the kernel's rules
    /// for who may set which ids, that refuses the calls a test names
    /// and records a fail-stop instead of aborting.
    #[derive(Debug, Clone)]
    struct Fake(std::rc::Rc<FakeState>);

    #[derive(Debug)]
    struct FakeState {
        now: std::cell::RefCell<Saved>,
        /// Refuse the `n`th (from 0) call of this name.
        refuse: std::cell::RefCell<Vec<(&'static str, usize)>>,
        calls: std::cell::RefCell<Vec<&'static str>>,
        stopped: std::cell::RefCell<Vec<String>>,
    }

    const OWNER: (u32, u32) = (1000, 100);

    fn root() -> Saved {
        Saved {
            uid: [0, 0, 0],
            gid: [0, 0, 0],
            groups: vec![0, 10],
        }
    }

    impl Fake {
        fn root() -> Self {
            Self(std::rc::Rc::new(FakeState {
                now: std::cell::RefCell::new(root()),
                refuse: std::cell::RefCell::default(),
                calls: std::cell::RefCell::default(),
                stopped: std::cell::RefCell::default(),
            }))
        }

        fn refusing(self, name: &'static str, nth: usize) -> Self {
            self.0.refuse.borrow_mut().push((name, nth));
            self
        }

        fn now(&self) -> Saved {
            self.0.now.borrow().clone()
        }

        fn stopped(&self) -> bool {
            !self.0.stopped.borrow().is_empty()
        }

        /// Whether this call may go ahead: not refused by the test, and
        /// `allowed` by the kernel's rules.
        fn call(&self, name: &'static str, allowed: bool) -> io::Result<()> {
            let mut calls = self.0.calls.borrow_mut();
            let nth = calls.iter().filter(|&&c| c == name).count();
            calls.push(name);
            if !allowed || self.0.refuse.borrow().contains(&(name, nth)) {
                return Err(io::Error::from_raw_os_error(libc::EPERM));
            }
            Ok(())
        }
    }

    impl Credentials for Fake {
        fn ids(&self) -> io::Result<Saved> {
            Ok(self.now())
        }

        fn effective(&self) -> (libc::uid_t, libc::gid_t) {
            let now = self.0.now.borrow();
            (now.uid[1], now.gid[1])
        }

        fn set_groups(&self, groups: &[libc::gid_t]) -> io::Result<()> {
            self.call("setgroups", self.effective().0 == 0)?;
            self.0.now.borrow_mut().groups = groups.to_vec();
            Ok(())
        }

        fn set_gids(&self, gid: [libc::gid_t; 3]) -> io::Result<()> {
            let held = self.now().gid;
            let allowed = self.effective().0 == 0 || gid.iter().all(|g| held.contains(g));
            self.call("setresgid", allowed)?;
            self.0.now.borrow_mut().gid = gid;
            Ok(())
        }

        fn set_uids(&self, uid: [libc::uid_t; 3]) -> io::Result<()> {
            let held = self.now().uid;
            let allowed = held[1] == 0 || uid.iter().all(|u| held.contains(u));
            self.call("setresuid", allowed)?;
            self.0.now.borrow_mut().uid = uid;
            Ok(())
        }

        fn fail_stop(&self, why: &str) {
            self.0.stopped.borrow_mut().push(why.to_owned());
        }
    }

    fn owner_ids() -> Saved {
        Saved {
            uid: [OWNER.0, OWNER.0, 0],
            gid: [OWNER.1, OWNER.1, 0],
            groups: vec![],
        }
    }

    /// Entered, the process is the owner with no groups; dropped, it is
    /// root again with root's groups.
    #[test]
    fn acting_as_the_owner_ends_as_root_again_with_root_s_groups() {
        let fake = Fake::root();
        let switch = Switch::enter(fake.clone(), OWNER.0, OWNER.1).unwrap();
        assert_eq!(fake.now(), owner_ids());
        assert_eq!(switch.acting_as(), Some(OWNER.0));
        drop(switch);
        assert_eq!(fake.now(), root());
        assert!(!fake.stopped());
    }

    /// Refused its first change, as where `setgroups` is denied outright,
    /// nothing changed: the caller hears why, and the process, still
    /// root, does not stop over the groups it cannot put back.
    #[test]
    fn a_refused_first_change_is_an_error_and_no_stop() {
        let fake = Fake::root()
            .refusing("setgroups", 0)
            .refusing("setgroups", 1);
        Switch::enter(fake.clone(), OWNER.0, OWNER.1).unwrap_err();
        assert_eq!(fake.now(), root());
        assert!(!fake.stopped());
    }

    /// Refused as it becomes the owner, the process is root again, with
    /// root's groups, and the caller hears why.
    #[test]
    fn a_refused_entry_puts_root_back_and_says_so() {
        let fake = Fake::root().refusing("setresuid", 0);
        Switch::enter(fake.clone(), OWNER.0, OWNER.1).unwrap_err();
        assert_eq!(fake.now(), root());
        assert!(!fake.stopped());
    }

    /// `as_root` runs its closure as root, and the owner again after.
    #[test]
    fn as_root_runs_as_root_then_as_the_owner_again() {
        let fake = Fake::root();
        let mut switch = Switch::enter(fake.clone(), OWNER.0, OWNER.1).unwrap();
        let inside = switch.as_root(|| fake.now()).unwrap();
        assert_eq!(inside, root());
        assert_eq!(fake.now(), owner_ids());
        assert_eq!(switch.acting_as(), Some(OWNER.0));
    }

    /// A closure that panics as root leaves the process the owner again:
    /// code that catches the panic does not run as root.
    #[test]
    fn a_panic_as_root_is_caught_as_the_owner() {
        let fake = Fake::root();
        let mut switch = Switch::enter(fake.clone(), OWNER.0, OWNER.1).unwrap();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            switch.as_root(|| panic!("as root")).ok();
        }));
        assert!(caught.is_err());
        assert_eq!(fake.now(), owner_ids());
        assert_eq!(switch.acting_as(), Some(OWNER.0));
        assert!(!fake.stopped());
    }

    /// If the owner cannot be acted as again while a panic unwinds, no
    /// one is told it is root: the process stops.
    #[test]
    fn a_panic_as_root_with_no_way_back_to_the_owner_stops() {
        // setgroups 0 enters, 1 goes back to root, 2 is the owner again.
        let fake = Fake::root().refusing("setgroups", 2);
        let mut switch = Switch::enter(fake.clone(), OWNER.0, OWNER.1).unwrap();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            switch.as_root(|| panic!("as root")).ok();
        }));
        assert!(caught.is_err());
        assert!(fake.stopped());
    }

    /// If the owner cannot be acted as again after the closure returns,
    /// the caller hears so, and the process is what it was before it
    /// acted as anyone.
    #[test]
    fn no_way_back_to_the_owner_after_as_root_is_an_error() {
        let fake = Fake::root().refusing("setresuid", 3);
        let mut switch = Switch::enter(fake.clone(), OWNER.0, OWNER.1).unwrap();
        switch.as_root(|| ()).unwrap_err();
        assert_eq!(fake.now(), root());
        assert_eq!(switch.acting_as(), None);
        assert!(!fake.stopped());
    }

    /// Refused the first step back to root, nothing changed: the caller
    /// hears so, still as the owner, and nothing runs as root.
    #[test]
    fn as_root_refused_at_once_stays_the_owner() {
        // setresuid 0 enters; 1 is the first back to root.
        let fake = Fake::root().refusing("setresuid", 1);
        let mut switch = Switch::enter(fake.clone(), OWNER.0, OWNER.1).unwrap();
        let mut ran = false;
        switch.as_root(|| ran = true).unwrap_err();
        assert!(!ran);
        assert_eq!(fake.now(), owner_ids());
        assert!(!fake.stopped());
    }

    /// Refused part way back to root, the process is root with the
    /// owner's groups: it stops rather than carry on so.
    #[test]
    fn as_root_stuck_part_way_back_stops() {
        let fake = Fake::root().refusing("setgroups", 1);
        let mut switch = Switch::enter(fake.clone(), OWNER.0, OWNER.1).unwrap();
        let mut ran = false;
        switch.as_root(|| ran = true).unwrap_err();
        assert!(!ran);
        assert!(fake.stopped());
    }

    /// Why it stops is said as best it can: a stderr that cannot be
    /// written to is no panic on the way to `abort()`.
    #[test]
    fn a_stop_said_to_a_closed_stderr_does_not_panic() {
        struct Closed;
        impl io::Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(libc::EBADF))
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::from_raw_os_error(libc::EBADF))
            }
        }
        say_stopping(Closed, "stuck between users");
    }

    /// Dropped with no way back to root's ids and groups, the process
    /// stops rather than run on with the wrong ones.
    #[test]
    fn dropped_with_no_way_back_stops() {
        let fake = Fake::root().refusing("setgroups", 1);
        let switch = Switch::enter(fake.clone(), OWNER.0, OWNER.1).unwrap();
        drop(switch);
        assert!(fake.stopped());
    }
}
