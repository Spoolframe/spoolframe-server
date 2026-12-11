//! ffmpeg as a process (P2-03): launched in its jail, signalled, its
//! files removed, its progress lines read, and the GPU blamed or not
//! for how it ended.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::{BufReader, Lines};
use tokio::process::ChildStderr;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::watch;

use spoolframe_media::sandbox::{Command, Jail, Limits, Tool, spawn_off_thread};

/// Films whose GPU decode failed, for as long as the server runs: few,
/// and a restart (a new driver, say) tries again.
#[derive(Debug, Default)]
pub(super) struct DecodeFailures(parking_lot::Mutex<HashSet<PathBuf>>);

impl DecodeFailures {
    /// Remember `file`: true the first time.
    pub(super) fn remember(&self, file: &Path) -> bool {
        self.0.lock().insert(file.to_owned())
    }

    pub(super) fn contains(&self, file: &Path) -> bool {
        self.0.lock().contains(file)
    }
}

/// How long a GPU whose encoder crashed gets no new conversions. A
/// driver that hangs its video engine (amdgpu's "ring vcn_unified_0
/// timeout") hangs it again for the next encode, and each hang costs a
/// playback several seconds; a few minutes is long enough for the
/// engine to reset, and short enough that a card that recovered is not
/// left idle for long.
pub(super) const QUARANTINE: Duration = Duration::from_secs(5 * 60);

/// The cards whose encoder crashed, by `gpus::Card::key`, each until
/// when. An entry past its time counts as gone; adding one drops them.
#[derive(Debug, Default)]
pub(crate) struct Quarantine(parking_lot::Mutex<HashMap<String, Instant>>);

impl Quarantine {
    /// Put `card` in quarantine from `now`, for [`QUARANTINE`].
    pub(crate) fn add(&self, card: &str, now: Instant) {
        let mut cards = self.0.lock();
        cards.retain(|_, until| *until > now);
        cards.insert(card.to_owned(), now + QUARANTINE);
    }

    /// Whether `card` is in quarantine at `now`.
    pub(crate) fn holds(&self, card: &str, now: Instant) -> bool {
        self.0.lock().get(card).is_some_and(|until| *until > now)
    }

    /// The cards in quarantine at `now`, and how long each has left.
    pub(crate) fn left(&self, now: Instant) -> Vec<(String, Duration)> {
        let mut left: Vec<_> = self
            .0
            .lock()
            .iter()
            .filter(|(_, until)| **until > now)
            .map(|(card, until)| (card.clone(), *until - now))
            .collect();
        left.sort();
        left
    }
}

/// ffmpeg with `args`, in `jail`, its output piped to the supervisor:
/// made and spawned on the blocking pool ([`spawn_off_thread`]), since
/// the jail's inputs are opened, the sandbox set up and the program
/// exec'd all synchronously.
pub(crate) async fn launch(
    ffmpeg: &Tool,
    jail: &Jail,
    args: &[String],
) -> std::io::Result<tokio::process::Child> {
    let (ffmpeg, jail, args) = (ffmpeg.clone(), jail.clone(), args.to_vec());
    spawn_off_thread(move |launch| {
        let mut command = ffmpeg_command(&ffmpeg, &jail, &args)?;
        launch.spawn(&mut command)
    })
    .await
}

/// [`launch`] for sync code, spawned on the thread it is called on: a
/// job's first run starts from [`super::Jobs::start`], which a conversion
/// calls without an await (a seek, a switch of rung), and which runs it
/// with the rest of its file work under [`in_place`].
pub(super) fn launch_here(
    ffmpeg: &Tool,
    jail: &Jail,
    args: &[String],
) -> std::io::Result<tokio::process::Child> {
    ffmpeg_command(ffmpeg, jail, args)?.spawn()
}

/// `work`, which blocks, run from sync code on the runtime. On a
/// multi-threaded runtime's worker it runs under
/// [`tokio::task::block_in_place`], which first hands the worker's other
/// tasks to another thread, so they do not wait on it; anywhere else (a
/// single-threaded runtime, a test's, or a thread of the blocking pool)
/// it runs where it is, as before.
pub(super) fn in_place<T>(work: impl FnOnce() -> T) -> T {
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

/// ffmpeg with `args`, in `jail`, made here, to spawn.
fn ffmpeg_command(ffmpeg: &Tool, jail: &Jail, args: &[String]) -> std::io::Result<Command> {
    let mut command = ffmpeg.command(jail)?;
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    Ok(command)
}

/// The jail a job's ffmpeg runs in: it writes in `writes`, reads the
/// server's own `reads` and the `inputs` someone else may have put
/// there, and no file of the job's is larger than all it may write,
/// `scratch_limit` bytes.
pub(crate) fn jail(
    scratch_limit: u64,
    writes: &Path,
    reads: &[PathBuf],
    inputs: &[PathBuf],
) -> Jail {
    let mut jail = Jail::new(Limits::encode(scratch_limit));
    for dir in reads {
        jail = jail.reads(dir.clone());
    }
    jail = jail.writes(writes);
    for input in inputs {
        jail = jail.input(input.clone());
    }
    jail
}

/// A run's files removed; one already gone is fine.
#[expect(
    clippy::disallowed_methods,
    reason = "called inside spawn_blocking, or with no runtime left"
)]
pub(super) fn remove_run_dir(dir: &Path) {
    if let Err(e) = std::fs::remove_dir_all(dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(dir = %dir.display(), error = %e, "cannot remove an encode's files");
    }
}

/// `sig` to the run's process group, which `pid` (ffmpeg) leads.
pub(crate) fn signal(pid: u32, sig: libc::c_int) {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return;
    };
    if pid > 0 {
        // SAFETY: kill(2) on our own child's process group; an error (it
        // has exited) is harmless.
        unsafe {
            libc::kill(-pid, sig);
        }
    }
}

/// How many of ffmpeg's last stderr lines a failure keeps.
pub(crate) const STDERR_LINES: usize = 5;

/// `line` kept as ffmpeg's last, with at most [`STDERR_LINES`] before it.
pub(crate) fn keep(last: &mut VecDeque<String>, line: String) {
    if last.len() == STDERR_LINES {
        last.pop_front();
    }
    last.push_back(line);
}

/// The rest of what an ended ffmpeg said on `err`, briefly: kept as
/// [`keep`] does, for at most a second.
pub(crate) async fn drain_stderr(
    err: &mut Lines<BufReader<ChildStderr>>,
    last: &mut VecDeque<String>,
) {
    let rest = async {
        while let Ok(Some(line)) = err.next_line().await {
            keep(last, line);
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(1), rest).await;
}

/// Until `stop` says to stop (or its sender is gone). The guard
/// `wait_for` gives back is not `Send`: it is dropped here, not held
/// across the caller's awaits.
pub(crate) async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

/// `link` made to lead to `target` (made absolute).
#[expect(
    clippy::disallowed_methods,
    reason = "BLOCKING-ON-ASYNC: relink (encode/job/process.rs) calls it"
)]
pub(crate) fn link(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(std::path::absolute(target)?, link)
}

/// `link` made to lead to `target`, whatever it led to before.
pub(crate) fn relink(target: &Path, at: &Path) -> std::io::Result<()> {
    remove_file(at);
    link(target, at)
}

/// `path` removed; one already gone is fine.
#[expect(
    clippy::disallowed_methods,
    reason = "BLOCKING-ON-ASYNC: relink (encode/job/process.rs) calls it"
)]
pub(crate) fn remove_file(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), error = %e, "cannot remove a file");
    }
}

/// The encoded media time in a line of ffmpeg's `-progress`, µs: its
/// `out_time_us` (`out_time_ms` is µs too). `None` for any other line.
pub(crate) fn out_time_us(line: &str) -> Option<u64> {
    line.strip_prefix("out_time_us=")?.trim().parse().ok()
}

/// Whether a run that exited with `status` may have failed for decoding
/// on the GPU: it exited non-zero. One ended by a signal (the kernel's OOM
/// killer, an operator, or the server stopping it) says nothing about the
/// GPU, nor does one that could not be waited for.
pub(crate) fn exit_blames_gpu(status: &std::io::Result<std::process::ExitStatus>) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status
        .as_ref()
        .is_ok_and(|status| !status.success() && status.signal().is_none())
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::in_place;

    /// Blocking work started from sync code on a runtime's only worker
    /// holds up no other task there: a short timer fires while the work
    /// still runs. Told by order, not by the clock, so a loaded machine
    /// does not fail it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn work_in_place_does_not_hold_up_the_worker() {
        let finished = Arc::new(AtomicBool::new(false));
        let work = tokio::spawn({
            let finished = finished.clone();
            async move {
                in_place(|| std::thread::sleep(Duration::from_secs(5)));
                finished.store(true, Ordering::SeqCst);
            }
        });
        let timer = tokio::spawn(tokio::time::sleep(Duration::from_millis(50)));
        timer.await.unwrap();
        assert!(
            !finished.load(Ordering::SeqCst),
            "the timer waited for the work"
        );
        work.await.unwrap();
    }
}
