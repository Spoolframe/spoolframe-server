//! A film's tiles from its file: one ffmpeg run per tile, each seeking to
//! the tile's time and decoding the one keyframe there.
//!
//! One pass over the file with `-skip_frame nokey` decodes as little, but
//! it reads every byte: 46 GB for a 4K remux, from the disk a playback
//! reads too. A seek reads only around the keyframe it lands on: on the
//! dev machine a 4K HEVC remux makes a tile in 0.45 s in software and
//! 0.25 s with VA-API, so a two-hour film's 720 tiles in a few minutes,
//! reading well under 1 GB.
//!
//! Every run is at the lowest CPU and I/O priority (nice 19, the idle I/O
//! class), so a playback, or its conversion, never waits on it.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use spoolframe_media::encoders::{Hardware, hwaccel_args};
use spoolframe_media::sandbox::{GpuUse, Jail, Limits, Tool, low_priority, spawn_off_thread};

use super::sheets::{Packer, TILE_WIDTH};
use crate::encode::args::TONE_MAP;

/// How long one tile may take before it counts as failed: a seek in a
/// file on a network mount, at the idle I/O priority, behind a busy disk.
const TILE_TIMEOUT: Duration = Duration::from_secs(120);

/// How a tile's error begins when ffmpeg could not be started.
const CANNOT_RUN: &str = "cannot run ";
/// How a tile's error begins when its ffmpeg ran past [`TILE_TIMEOUT`].
const TOOK_OVER: &str = "ffmpeg took over ";
/// How a tile's error begins when ffmpeg's output could not be read: its
/// pipe, or the tile in the work directory.
const CANNOT_READ: &str = "cannot read the tile ";

/// The most of a tile's ffmpeg's error output kept: its last lines, which
/// say why it failed.
const STDERR_TAIL: usize = 16 << 10;

/// The last `keep` bytes `from` gives, read to its end: what came before
/// is dropped as it comes.
async fn tail(from: Option<impl tokio::io::AsyncRead + Unpin>, keep: usize) -> Vec<u8> {
    use tokio::io::AsyncReadExt as _;
    let Some(mut from) = from else {
        return Vec::new();
    };
    let mut kept = Vec::new();
    let mut chunk = vec![0u8; 8 << 10];
    while let Ok(n) = from.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        kept.extend_from_slice(&chunk[..n]);
        if kept.len() > keep {
            kept.drain(..kept.len() - keep);
        }
    }
    kept
}

/// How a set's error begins when it was given up (previews turned off, or
/// the server stopping) rather than failed.
pub(super) const GIVEN_UP: &str = "given up: ";

/// Whether a set failed for the moment (ffmpeg could not start, a tile
/// timed out on a slow mount, the work directory could not be read), not
/// for its file: it is tried again at the next play rather than
/// remembered as failed.
pub fn passing(reason: &str) -> bool {
    [CANNOT_RUN, TOOK_OVER, CANNOT_READ]
        .iter()
        .any(|prefix| reason.starts_with(prefix))
}

/// Whether a set was given up rather than failed ([`tiles`]'s `go_on`
/// said no): nothing of its file's, whatever the settings are by the
/// time it is told.
pub fn given_up(reason: &str) -> bool {
    reason.starts_with(GIVEN_UP)
}

/// What ffmpeg says when its one frame never came.
const NOTHING_WRITTEN: &str = "Nothing was written into output file";

/// The file to make tiles of.
#[derive(Debug, Clone)]
pub struct Source {
    pub input: PathBuf,
    /// The video stream's index in the file.
    pub stream: u32,
    pub duration: Duration,
    /// PQ or HLG: tone-mapped, or the tiles are grey and washed out.
    pub hdr: bool,
    /// Decode on this hardware (P2-02 found a decoder for the codec),
    /// and the VA-API render node.
    pub hardware: Option<(Hardware, PathBuf)>,
    /// ffmpeg confined to that GPU's card (PGPU-05): a tile decoded on it
    /// runs with this one.
    pub gpu_ffmpeg: Option<Tool>,
}

/// The times of the tiles: every `interval` from 0, up to the end.
pub fn times(duration: Duration, interval: Duration) -> Vec<Duration> {
    let interval = interval.as_millis().max(1) as u64;
    let end = duration.as_millis() as u64;
    (0..end.div_ceil(interval).max(1))
        .map(|i| Duration::from_millis(i * interval))
        .collect()
}

/// ffmpeg's arguments for the tile at `at`, written to `out` as a JPEG.
pub fn tile_args(source: &Source, hardware: bool, at: Duration, out: &Path) -> Vec<String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]
        .map(String::from)
        .to_vec();
    if let (true, Some((family, device))) = (hardware, &source.hardware) {
        // Frames come back to memory, where the scale below runs; a
        // decoder that cannot fails, and the tile is made again in
        // software.
        args.extend(hwaccel_args(*family, device, false));
    }
    // Keyframes only, and the one the seek lands on (at or before `at`),
    // not decoded on to `at` exactly: within a GOP is close enough for a
    // picture under a pointer.
    args.extend(["-skip_frame", "nokey", "-noaccurate_seek", "-ss"].map(String::from));
    args.push(format!("{:.3}", at.as_secs_f64()));
    args.push("-i".into());
    args.push(source.input.display().to_string());
    args.extend([
        "-map".into(),
        format!("0:{}", source.stream),
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-frames:v".into(),
        "1".into(),
    ]);
    // Scaled first, so a 4K frame is tone-mapped at 320 px wide; the
    // display aspect ratio, so an anamorphic DVD is not squeezed.
    let mut chain = vec![format!("scale={TILE_WIDTH}:trunc(ow/dar/2)*2")];
    if source.hdr {
        chain.push(TONE_MAP.to_owned());
    }
    chain.push("setsar=1".into());
    args.extend(["-vf".into(), chain.join(","), "-q:v".into(), "2".into()]);
    args.push(out.display().to_string());
    args
}

/// What makes one tile: ffmpeg ([`Ffmpeg`]), or a stand-in in tests.
#[async_trait::async_trait]
pub trait MakeTile: Send + Sync {
    /// The tile at `at`, written to `out` on the way: its JPEG, or `None`
    /// when there is no frame there.
    async fn tile(
        &self,
        source: &Source,
        hardware: bool,
        at: Duration,
        out: &Path,
    ) -> Result<Option<Vec<u8>>, String>;
}

/// Tiles made by this ffmpeg.
#[derive(Debug, Clone)]
pub struct Ffmpeg {
    tool: Tool,
    /// The files a tile's launch is opening now, on the blocking pool. A
    /// launch outlives its tile's deadline when the open stalls on a
    /// mount, and holds its blocking thread until the mount answers: one
    /// such per file, not one per play.
    launching: Arc<Mutex<HashSet<PathBuf>>>,
}

impl Ffmpeg {
    pub fn new(tool: Tool) -> Self {
        Self {
            tool,
            launching: Arc::default(),
        }
    }
}

/// A file's tile launch, from before it opens the file until its launch
/// ends, whether or not anything still waits for it.
struct Launching {
    launching: Arc<Mutex<HashSet<PathBuf>>>,
    input: PathBuf,
}

impl Launching {
    /// `None` while a launch for `input` has not ended yet.
    fn begin(launching: &Arc<Mutex<HashSet<PathBuf>>>, input: &Path) -> Option<Self> {
        launching.lock().insert(input.to_owned()).then(|| Self {
            launching: launching.clone(),
            input: input.to_owned(),
        })
    }
}

impl Drop for Launching {
    fn drop(&mut self) {
        self.launching.lock().remove(&self.input);
    }
}

#[async_trait::async_trait]
impl MakeTile for Ffmpeg {
    async fn tile(
        &self,
        source: &Source,
        hardware: bool,
        at: Duration,
        out: &Path,
    ) -> Result<Option<Vec<u8>>, String> {
        let launching = Launching::begin(&self.launching, &source.input).ok_or_else(|| {
            format!(
                "{TOOK_OVER}{TILE_TIMEOUT:?} before, and that tile's launch has not ended: \
                 the file is not opened again until it does"
            )
        })?;
        tile(&self.tool, source, hardware, at, out, launching).await
    }
}

/// Make every tile of `source` into `packer`, telling `done` how many are
/// made. Each sheet is packed (on the blocking pool) as soon as its tiles
/// are made, and its tiles dropped: the tiles of a whole film are never
/// held at once (review R4-9). Before each tile `go_on` is awaited: it
/// may hold the work back (previews made ahead wait while an encode runs,
/// P3-13), keeping the tiles made so far, and `false` gives the file up.
/// A tile whose seek finds no frame repeats the one before it, and at the
/// end is left out; a failure with none before is the film's.
pub async fn tiles<F, G>(
    maker: &dyn MakeTile,
    source: &Source,
    interval: Duration,
    work: &Path,
    packer: &mut Packer,
    go_on: G,
    done: &(dyn Fn(usize, usize) + Send + Sync),
) -> Result<(), String>
where
    G: Fn() -> F,
    F: Future<Output = bool>,
{
    // ffprobe's length, from the file (PX-09 B-4): it sizes the tiles.
    if source.duration > spoolframe_media::MAX_DURATION {
        return Err(format!(
            "the file says it is {} hours long; previews are made only of files up to {} hours",
            source.duration.as_secs() / 3600,
            spoolframe_media::MAX_DURATION.as_secs() / 3600
        ));
    }
    let times = times(source.duration, interval);
    let mut hardware = source.hardware.is_some();
    // The last real picture, and how many times with no frame came after
    // it: they repeat it once a picture follows them, and are left out
    // if none does.
    let mut last: Option<Arc<[u8]>> = None;
    let mut repeats = 0usize;
    for (i, at) in times.iter().enumerate() {
        if !go_on().await {
            return Err(format!("{GIVEN_UP}the previews stopped"));
        }
        let out = work.join(format!("{i}.jpg"));
        let mut made = maker.tile(source, hardware, *at, &out).await;
        if made.is_err() && hardware {
            tracing::info!(
                input = %source.input.display(),
                error = made.as_ref().err().map(String::as_str),
                "hardware decoding fails for previews; going on in software"
            );
            hardware = false;
            // A path of its own: the first attempt's late I/O, if it timed
            // out, never meets this one's.
            let again = work.join(format!("{i}-sw.jpg"));
            made = maker.tile(source, false, *at, &again).await;
            let _ = tokio::fs::remove_file(&again).await;
        }
        match (made, &last) {
            (Ok(Some(bytes)), _) => {
                if let Some(before) = &last {
                    for _ in 0..std::mem::take(&mut repeats) {
                        add(packer, before.clone()).await?;
                    }
                }
                let bytes: Arc<[u8]> = bytes.into();
                add(packer, bytes.clone()).await?;
                last = Some(bytes);
            }
            (Ok(None), Some(_)) => repeats += 1,
            (Ok(None), None) => return Err(format!("no frame at {at:?}")),
            (Err(e), _) => return Err(e),
        }
        let _ = tokio::fs::remove_file(&out).await;
        done(i + 1, times.len());
    }
    // No picture at the end (the sound goes on past it) is no tile: a
    // time past the last one shows the last. The repeats still counted
    // are left out.
    Ok(())
}

/// `tile` given to `packer`, and the sheet it fills packed on the
/// blocking pool.
async fn add(packer: &mut Packer, tile: Arc<[u8]>) -> Result<(), String> {
    if !packer.push(tile) {
        return Ok(());
    }
    let mut taken = std::mem::take(packer);
    let (back, packed) = tokio::task::spawn_blocking(move || {
        let packed = taken.pack_sheet();
        (taken, packed)
    })
    .await
    .map_err(|e| format!("packing a sheet: {e}"))?;
    *packer = back;
    packed
}

/// One tile: its JPEG, or `None` when ffmpeg found no frame there. All of
/// it is within [`TILE_TIMEOUT`]: the old tile removed, the launch, the
/// run and the read back. `launching` ends with the launch.
async fn tile(
    ffmpeg: &Tool,
    source: &Source,
    hardware: bool,
    at: Duration,
    out: &Path,
    launching: Launching,
) -> Result<Option<Vec<u8>>, String> {
    tokio::time::timeout(
        TILE_TIMEOUT,
        tile_within(ffmpeg, source, hardware, at, out, launching),
    )
    .await
    .map_err(|_| format!("{TOOK_OVER}{TILE_TIMEOUT:?} for the tile at {at:?}"))?
}

async fn tile_within(
    ffmpeg: &Tool,
    source: &Source,
    hardware: bool,
    at: Duration,
    out: &Path,
    launching: Launching,
) -> Result<Option<Vec<u8>>, String> {
    let _ = tokio::fs::remove_file(out).await;
    // The GPU it decodes on, when it does: VA-API's render node or
    // NVIDIA's nodes, not both.
    let gpu = match (&source.hardware, hardware) {
        (Some((family, _)), true) => family.gpu(),
        _ => GpuUse::None,
    };
    let ffmpeg = match (&source.gpu_ffmpeg, gpu) {
        (Some(on_card), GpuUse::Vaapi | GpuUse::Nvidia) => on_card,
        _ => ffmpeg,
    };
    let mut jail = Jail::new(Limits::TILE).input(&source.input).gpu(gpu);
    if let Some(dir) = out.parent() {
        jail = jail.writes(dir);
    }
    let args = tile_args(source, hardware, at, out);
    let tool = ffmpeg.clone();
    // The input is opened, the sandbox set up and the program exec'd on
    // the blocking pool, under the tile's deadline: an open that stalls
    // on a mount does not hold a worker's slot past it. A launch given up
    // on before its fork makes none (`spawn_off_thread`); a child is
    // killed with its handle. The launch ends `launching` when it ends.
    let mut child = spawn_off_thread(move |launch| {
        let _launching = launching;
        let mut command = tool.command(&jail)?;
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        low_priority(&mut command);
        launch.spawn(&mut command)
    })
    .await
    .map_err(|e| format!("{CANNOT_RUN}{}: {e}", ffmpeg.program().display()))?;
    // Only the end of what it says is read: all of it is kept nowhere.
    let stderr = child.stderr.take();
    let (status, stderr) = tokio::join!(child.wait(), tail(stderr, STDERR_TAIL));
    let status = status.map_err(|e| format!("{CANNOT_READ}at {at:?} from ffmpeg: {e}"))?;
    let stderr = String::from_utf8_lossy(&stderr);
    // A seek past the last frame (the sound runs on a little after the
    // picture, so the file is longer than its video) is not a failure:
    // there is just no picture there. ffmpeg 9 says nothing was written
    // and exits 234, as it does when a hardware decoder gave it no frame:
    // so only in software. On hardware it is a failure, and the tile is
    // made again in software, which tells the two apart.
    let on_hardware = hardware && source.hardware.is_some();
    if stderr.contains(NOTHING_WRITTEN) && (status.success() || !on_hardware) {
        return Ok(None);
    }
    if !status.success() {
        let last = stderr.lines().last().unwrap_or("no message").trim();
        return Err(format!("ffmpeg failed at {at:?} ({status}): {last}"));
    }
    match tokio::fs::read(out).await {
        Ok(bytes) if !bytes.is_empty() => Ok(Some(bytes)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{CANNOT_READ}at {at:?} back: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Of a long error output, only its end is kept.
    #[tokio::test]
    async fn only_the_end_of_ffmpeg_s_errors_is_kept() {
        let said: Vec<u8> = (0..100_000u32).map(|n| (n % 251) as u8).collect();
        let kept = tail(Some(&said[..]), 1000).await;
        assert_eq!(kept, said[said.len() - 1000..]);
    }
    use spoolframe_media::sandbox::IOPRIO_WHO_PROCESS;

    fn source(hdr: bool, hardware: Option<Hardware>) -> Source {
        Source {
            input: "/films/a.mkv".into(),
            stream: 0,
            duration: Duration::from_secs(60),
            hdr,
            hardware: hardware.map(|h| (h, PathBuf::from("/dev/dri/renderD129"))),
            gpu_ffmpeg: None,
        }
    }

    fn after<'a>(args: &'a [String], flag: &str) -> &'a str {
        let i = args.iter().position(|a| a == flag).unwrap();
        &args[i + 1]
    }

    #[test]
    fn a_tile_every_interval_up_to_the_end() {
        let s = Duration::from_secs;
        assert_eq!(times(s(30), s(10)), [s(0), s(10), s(20)]);
        assert_eq!(times(s(31), s(10)).len(), 4);
        assert_eq!(times(Duration::from_millis(5_100_000), s(10)).len(), 510);
        // Even a film shorter than the interval has its first picture.
        assert_eq!(times(s(3), s(10)), [s(0)]);
    }

    /// A maker that counts the tiles asked of it.
    #[derive(Default)]
    struct Counting(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl MakeTile for Counting {
        async fn tile(
            &self,
            _: &Source,
            _: bool,
            _: Duration,
            _: &Path,
        ) -> Result<Option<Vec<u8>>, String> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(Some(vec![0xff]))
        }
    }

    /// PX-09 B-4: the length is ffprobe's, from the file; a file that says
    /// it is 49 hours long gets no previews, and no tile is asked for.
    #[tokio::test]
    async fn a_file_said_to_be_longer_than_48_hours_gets_no_previews() {
        let maker = Counting::default();
        let source = Source {
            duration: Duration::from_secs(49 * 3600),
            ..source(false, None)
        };
        let made = tiles(
            &maker,
            &source,
            Duration::from_secs(10),
            Path::new("/nonexistent"),
            &mut Packer::default(),
            || async { true },
            &|_, _| {},
        )
        .await;
        assert!(made.is_err());
        assert_eq!(maker.0.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// A set whose `go_on` says no is given up, not failed: for its file
    /// or for the moment.
    #[tokio::test]
    async fn a_set_stopped_before_its_end_is_given_up_not_failed() {
        let maker = Counting::default();
        let made = tiles(
            &maker,
            &source(false, None),
            Duration::from_secs(10),
            Path::new("/nonexistent"),
            &mut Packer::default(),
            || async { false },
            &|_, _| {},
        )
        .await;
        let reason = made.unwrap_err();
        assert!(given_up(&reason), "{reason}");
        assert_eq!(maker.0.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// While a file's tile launch has not ended (stuck opening it on a
    /// mount), its next tile opens nothing and fails for the moment; once
    /// it ends, the file is opened again.
    #[tokio::test]
    async fn a_file_whose_launch_is_stuck_is_not_opened_again_until_it_ends() {
        let ffmpeg = Ffmpeg::new(Tool::unconfined("/nonexistent/ffmpeg"));
        let source = source(false, None);
        let stuck = Launching::begin(&ffmpeg.launching, &source.input).unwrap();
        let out = Path::new("/nonexistent/0.jpg");
        let refused = ffmpeg
            .tile(&source, false, Duration::ZERO, out)
            .await
            .unwrap_err();
        assert!(
            passing(&refused) && refused.contains("not opened again"),
            "{refused}"
        );
        drop(stuck);
        let tried = ffmpeg
            .tile(&source, false, Duration::ZERO, out)
            .await
            .unwrap_err();
        assert!(tried.starts_with(CANNOT_RUN), "{tried}");
        assert!(ffmpeg.launching.lock().is_empty());
    }

    /// A maker of real tiles, light and dark by turns, with no frame at
    /// the times in `none` (tile numbers, at ten seconds each).
    struct Striped {
        none: Vec<std::ops::Range<u64>>,
    }

    #[async_trait::async_trait]
    impl MakeTile for Striped {
        async fn tile(
            &self,
            _: &Source,
            _: bool,
            at: Duration,
            _: &Path,
        ) -> Result<Option<Vec<u8>>, String> {
            let i = at.as_secs() / 10;
            if self.none.iter().any(|r| r.contains(&i)) {
                return Ok(None);
            }
            Ok(Some(crate::previews::sheets::tests::tile(
                32,
                18,
                (i % 2) as u8 * 200,
            )))
        }
    }

    /// `count` tiles made by `maker` into a packer, and the packer.
    async fn made(maker: &Striped, count: u64) -> Packer {
        let source = Source {
            duration: Duration::from_secs(count * 10),
            ..source(false, None)
        };
        let mut packer = Packer::default();
        tiles(
            maker,
            &source,
            Duration::from_secs(10),
            Path::new("/nonexistent"),
            &mut packer,
            || async { true },
            &|_, _| {},
        )
        .await
        .unwrap();
        packer
    }

    /// R4-9: a film's tiles are packed a sheet at a time as they are made,
    /// not held all together until the last: never more than a sheet's.
    #[tokio::test]
    async fn a_film_s_tiles_are_held_a_sheet_at_a_time() {
        use super::super::sheets::PER_SHEET;
        let packer = made(&Striped { none: Vec::new() }, 350).await;
        assert_eq!(packer.held_most(), PER_SHEET as usize);
        let packed = packer.finish().unwrap();
        assert_eq!((packed.count, packed.sheets.len()), (350, 4));
    }

    /// Times with no frame repeat the tile before them, even across a
    /// sheet's end; at the end of the film they are left out.
    #[tokio::test]
    async fn times_with_no_frame_repeat_the_one_before_and_at_the_end_are_none() {
        use super::super::sheets::tests::grey_at;
        let maker = Striped {
            none: vec![95..105, 240..250],
        };
        let packed = made(&maker, 250).await.finish().unwrap();
        assert_eq!(packed.count, 240);
        assert_eq!(packed.sheets.len(), 3);
        // Tile 94 is dark; 95 to 104 repeat it, on both sheets.
        assert!(grey_at(&packed.sheets[0], 99, 32, 18) < 20);
        assert!(grey_at(&packed.sheets[1], 4, 32, 18) < 20);
        // Tile 105 is light again.
        assert!(grey_at(&packed.sheets[1], 5, 32, 18) > 180);
    }

    /// ffmpeg 9.0.2 on a seek past the last picture, or on a decoder that
    /// gave it no frame: nothing written, and exit status 234.
    const WROTE_NOTHING: &str = "#!/bin/sh\n\
        echo 'Could not open encoder before EOF' >&2\n\
        echo 'Nothing was written into output file, because at least one of its streams received no packets.' >&2\n\
        exit 234\n";

    /// ffmpeg run as `script`, on an input that is there, for one tile,
    /// decoded on `hardware` or in software.
    async fn tile_by(
        test: &str,
        script: &str,
        hardware: Option<Hardware>,
    ) -> Result<Option<Vec<u8>>, String> {
        let tmp = spoolframe_test_dir::TestDir::new(&format!("spoolframe-tile-{test}")).await;
        let ffmpeg = tmp.as_ref().join("ffmpeg");
        crate::test_support::write_script(&ffmpeg, script);
        let input = tmp.as_ref().join("a.mkv");
        tokio::fs::write(&input, b"film").await.unwrap();
        let source = Source {
            input,
            ..source(false, hardware)
        };
        let out = tmp.as_ref().join("0.jpg");
        Ffmpeg::new(Tool::unconfined(ffmpeg))
            .tile(&source, hardware.is_some(), Duration::ZERO, &out)
            .await
    }

    /// A hardware decoder that gave ffmpeg no frame failed: the tile is
    /// made again in software, rather than taken as a time with no
    /// picture, which would repeat the tile before it or end the set.
    #[tokio::test]
    async fn a_hardware_decode_that_wrote_nothing_is_a_failure() {
        let made = tile_by("hardware", WROTE_NOTHING, Some(Hardware::Vaapi)).await;
        assert!(made.is_err(), "{made:?}");
    }

    /// In software, the same is a seek past the last picture (the sound
    /// runs on after it): no frame there.
    #[tokio::test]
    async fn a_software_decode_that_wrote_nothing_found_no_frame() {
        let made = tile_by("software", WROTE_NOTHING, None).await;
        assert_eq!(made, Ok(None));
    }

    /// A tile that cannot be read back from the work directory is the
    /// moment's (the cache's disk), not the file's.
    #[tokio::test]
    async fn a_tile_that_cannot_be_read_back_is_a_passing_failure() {
        // The output path made a directory: reading it fails.
        let script = "#!/bin/sh\nfor a; do last=$a; done\nmkdir \"$last\"\n";
        let made = tile_by("unreadable", script, None).await;
        let reason = made.unwrap_err();
        assert!(passing(&reason), "{reason}");
    }

    /// Any other failure is one, hardware or not.
    #[tokio::test]
    async fn ffmpeg_that_failed_otherwise_is_a_failure() {
        let script = "#!/bin/sh\necho 'Invalid data found when processing input' >&2\nexit 1\n";
        let made = tile_by("failed", script, None).await;
        assert!(made.is_err(), "{made:?}");
    }

    #[test]
    fn a_tile_seeks_and_decodes_one_keyframe() {
        let args = tile_args(
            &source(false, None),
            false,
            Duration::from_millis(5_020_000),
            Path::new("/w/1.jpg"),
        );
        assert_eq!(after(&args, "-skip_frame"), "nokey");
        assert!(args.contains(&"-noaccurate_seek".into()));
        assert_eq!(after(&args, "-ss"), "5020.000");
        // Input options come before the input.
        let input = args.iter().position(|a| a == "-i").unwrap();
        assert!(args.iter().position(|a| a == "-ss").unwrap() < input);
        assert_eq!(after(&args, "-frames:v"), "1");
        assert_eq!(after(&args, "-vf"), "scale=320:trunc(ow/dar/2)*2,setsar=1");
        assert_eq!(args.last().unwrap(), "/w/1.jpg");
        assert!(!args.contains(&"-hwaccel".into()));
    }

    #[test]
    fn hdr_is_tone_mapped_after_scaling_down() {
        let args = tile_args(&source(true, None), false, Duration::ZERO, Path::new("/o"));
        let chain = after(&args, "-vf");
        assert!(chain.starts_with("scale=320:"), "{chain}");
        assert!(chain.contains("tonemap=tonemap=hable"), "{chain}");
    }

    #[test]
    fn a_hardware_decoder_is_used_where_one_was_found() {
        let source = source(false, Some(Hardware::Vaapi));
        let args = tile_args(&source, true, Duration::ZERO, Path::new("/o"));
        assert_eq!(after(&args, "-hwaccel"), "vaapi");
        assert_eq!(after(&args, "-hwaccel_device"), "/dev/dri/renderD129");
        assert!(
            args.iter().position(|a| a == "-hwaccel").unwrap()
                < args.iter().position(|a| a == "-i").unwrap()
        );
        // Turned off after it failed once.
        let args = tile_args(&source, false, Duration::ZERO, Path::new("/o"));
        assert!(!args.contains(&"-hwaccel".into()));
    }

    #[tokio::test]
    async fn ffmpeg_runs_at_the_lowest_cpu_and_io_priority() {
        let mut command = tokio::process::Command::new("sleep");
        command.arg("5").kill_on_drop(true);
        low_priority(&mut command);
        let child = command.spawn().unwrap();
        let pid = child.id().unwrap();
        // SAFETY: reads of a live child's priorities.
        let (nice, io) = unsafe {
            *libc::__errno_location() = 0;
            let nice = libc::getpriority(libc::PRIO_PROCESS, pid);
            let io = libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, pid);
            (nice, io)
        };
        assert_eq!(nice, 19);
        assert_eq!(io as libc::c_int >> 13, 3, "the idle I/O class");
        drop(child);
    }
}
