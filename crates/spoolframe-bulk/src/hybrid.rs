//! Caches with a memory tier in front of a disk tier, on foyer: the
//! artwork's and the previews'.
//!
//! Every entry is written to disk when it is put in, not when the memory
//! tier evicts it, so what was made survives a crash as well as a restart.
//! foyer checksums each entry and skips one it cannot read back whole, so
//! after a power loss an entry is whole or missing. The memory tier evicts
//! the least recently used entry; the disk tier evicts whole blocks, the
//! oldest written first.

use std::path::Path;
use std::sync::Arc;

use crate::meter::Counter;
use crate::meter::caches::Evictions;

use foyer::{
    BlockEngineConfig, Code, DeviceBuilder, FsDeviceBuilder, HybridCache, HybridCacheBuilder,
    HybridCachePolicy, LruConfig, RecoverMode, StorageKey, StorageValue,
};

/// The most a disk block holds, and so the largest entry kept on disk.
const MOST_BLOCK: u64 = 64 << 20;
/// The least: a test's tiny cache still has a few blocks.
const LEAST_BLOCK: u64 = 64 << 10;
/// Blocks a disk tier is cut into, at most: the unit it evicts.
const BLOCKS: u64 = 64;
/// The smallest disk tier: one asked to be smaller (a test's) is this.
const LEAST_DISK: u64 = 16 * LEAST_BLOCK;

/// The file that says how the disk tier was laid out.
const LAYOUT: &str = "layout";

/// A cache's two sizes, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tiers {
    pub memory: u64,
    pub disk: u64,
}

impl Tiers {
    /// The disk tier's size: at least [`LEAST_DISK`].
    fn disk(&self) -> u64 {
        self.disk.max(LEAST_DISK)
    }

    /// The disk tier's block: a 64th of it, from 64 KiB to `largest`.
    fn block(&self, largest: u64) -> u64 {
        (self.disk() / BLOCKS).clamp(LEAST_BLOCK, largest.max(LEAST_BLOCK))
    }

    /// The block [`open`] lays the disk tier out in for entries of up to
    /// `largest`: the largest entry it keeps on disk.
    pub(crate) fn disk_block(&self, largest: u64) -> u64 {
        self.block(largest.min(MOST_BLOCK))
    }

    /// The memory tier's shards, each a share of it locked on its own: up
    /// to 8, as many as still hold the `largest` entry each (one larger
    /// than its share is not kept in memory).
    fn shards(&self, largest: u64) -> usize {
        (self.memory / largest.max(1)).clamp(1, 8) as usize
    }
}

/// How a cache is opened.
pub struct Options<K, V> {
    /// For foyer's own logs.
    pub name: &'static str,
    pub tiers: Tiers,
    /// About the largest entry the disk tier keeps (up to 64 MiB): its
    /// blocks are this big, or a 64th of the disk tier when that is
    /// smaller. Its two write buffers are a block each, in memory outside
    /// the memory tier.
    pub largest: u64,
    /// An entry's size in memory, in bytes.
    pub weigh: fn(&K, &V) -> usize,
    /// Counts the entries the memory tier evicts.
    pub evictions: Arc<Counter>,
}

/// The folder in a cache's `dir` that foyer keeps its files in: the
/// server makes it, and owns it whole.
pub(crate) const STORE: &str = "store";

/// The start of every layout file before 0.21.3, when foyer's files were
/// at the top of a cache's folder: `foyer 0.22, disk …, block …`.
const LAYOUT_AT_TOP: &str = "foyer ";

/// The cache in `dir`, made if missing. Foyer keeps its files in
/// `dir/store` ([`STORE`]), which the server owns whole. A cache laid out
/// otherwise (by an older server, or with other sizes) starts empty: its
/// `store` is removed and made again, as foyer cannot read blocks of
/// another size.
///
/// Elsewhere in `dir` the server manages only what it writes: the layout
/// file, the previews' set record and tiles, and an older server's files
/// ([`remove_own`]). Anything else there is kept, and never a reason not
/// to start; foyer's files from before 0.21.3, at the top of `dir`, too.
pub async fn open<K, V>(dir: &Path, options: Options<K, V>) -> std::io::Result<HybridCache<K, V>>
where
    K: StorageKey + Clone,
    V: StorageValue,
{
    let block = options.tiers.disk_block(options.largest);
    let disk = options.tiers.disk();
    let layout = format!("store 1, foyer 0.22, disk {disk}, block {block}\n");
    let prepared = {
        let (dir, layout) = (dir.to_owned(), layout.clone());
        tokio::task::spawn_blocking(move || prepare(&dir, &layout))
            .await
            .map_err(std::io::Error::other)??
    };
    match prepared {
        Prepared::Kept => {}
        Prepared::New => {
            tracing::info!(dir = %dir.display(), "the {} cache starts empty: a new layout", options.name);
        }
        Prepared::Resized => {
            tracing::info!(dir = %dir.display(), "the {} cache starts empty: its size changed", options.name);
        }
        Prepared::Moved => {
            tracing::info!(
                "{}: files from the cache before 0.21.3 are no longer used; remove them with \
                 the server stopped to free space",
                dir.display()
            );
        }
    }
    let device = FsDeviceBuilder::new(dir.join(STORE))
        .with_capacity(disk as usize)
        .build()
        .map_err(std::io::Error::other)?;
    let cache = HybridCacheBuilder::new()
        .with_name(options.name)
        .with_event_listener(Arc::new(Evictions::new(options.evictions)))
        .with_policy(HybridCachePolicy::WriteOnInsertion)
        .memory(options.tiers.memory as usize)
        .with_shards(options.tiers.shards(options.largest))
        .with_eviction_config(LruConfig {
            high_priority_pool_ratio: 0.0,
        })
        .with_weighter(options.weigh)
        .storage()
        .with_engine_config(
            BlockEngineConfig::new(device)
                .with_block_size(block as usize)
                // An entry is written whole from a buffer, so one holds a
                // block's entry. A larger queue drops what comes after.
                .with_buffer_pool_size(block as usize)
                .with_submit_queue_size_threshold(2 * block as usize)
                // Entries are put again (a set made again), so a restart
                // must not bring back one that was replaced or removed.
                .with_tombstone_log(true),
        )
        // A `store` of another layout was made again empty, so what is
        // read back is always this layout's.
        .with_recover_mode(RecoverMode::Quiet)
        .build()
        .await
        .map_err(std::io::Error::other)?;
    // Written once foyer has its files: a crash before this starts the
    // cache empty again next time, which is harmless.
    crate::files::write_synced(&dir.join(LAYOUT), layout.as_bytes()).await?;
    Ok(cache)
}

/// What [`prepare`] found in a cache's directory.
enum Prepared {
    /// Laid out as asked: kept.
    Kept,
    /// No layout file: new, or from before foyer.
    New,
    /// Laid out with other sizes.
    Resized,
    /// Laid out before 0.21.3, foyer's files at the top: left there.
    Moved,
}

/// `dir` made ready for foyer, laid out as `layout`, on the blocking
/// pool: made if missing (0700), and, for a cache that starts empty, its
/// `store` made again and the server's own files beside it removed.
fn prepare(dir: &Path, layout: &str) -> std::io::Result<Prepared> {
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (open)"
    )]
    let laid_out = match std::fs::read_to_string(dir.join(LAYOUT)) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        // The server's own file, unread: an error, not a guess at what
        // the cache holds.
        Err(e) => return Err(e),
    };
    let prepared = match laid_out {
        Some(text) if text == layout => Prepared::Kept,
        Some(text) if text.starts_with(LAYOUT_AT_TOP) => Prepared::Moved,
        Some(_) => Prepared::Resized,
        None => Prepared::New,
    };
    // Private if the server makes it. One there already keeps its mode:
    // it may be the operator's, a link to a folder of their own.
    #[expect(
        clippy::disallowed_methods,
        reason = "called only inside spawn_blocking (open)"
    )]
    crate::files::make_private_dir(dir)?;
    // The cache's place itself may be a link, put there on purpose: it
    // is followed. Nothing in it is.
    let handle = rustix::fs::open(
        dir,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?;
    let store = store_kind(&handle)?;
    let prepared = match prepared {
        Prepared::Kept if store == Some(rustix::fs::FileType::Directory) => return Ok(prepared),
        // Its `store` gone, or not a folder: nothing of it is kept.
        Prepared::Kept => Prepared::New,
        other => other,
    };
    remove_own(&handle)?;
    if let Some(store) = store {
        remove_store(&handle, store)?;
    }
    rustix::fs::mkdirat(&handle, STORE, rustix::fs::Mode::from_raw_mode(0o700))?;
    Ok(prepared)
}

/// What `store` in `dir` is, a link's own type (never followed); `None`
/// when it is not there.
fn store_kind(dir: &rustix::fd::OwnedFd) -> std::io::Result<Option<rustix::fs::FileType>> {
    match rustix::fs::statat(dir, STORE, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(rustix::fs::FileType::from_raw_mode(stat.st_mode))),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// `store` in `dir` removed whole, of type `kind`: the server's, all of
/// it. A link, or anything not a directory, is removed itself, never
/// what it points at.
fn remove_store(dir: &rustix::fd::OwnedFd, kind: rustix::fs::FileType) -> std::io::Result<()> {
    use rustix::fs::{AtFlags, FileType};
    if kind != FileType::Directory {
        return Ok(rustix::fs::unlinkat(dir, STORE, AtFlags::empty())?);
    }
    remove_tree(&open_dir(dir, STORE)?)?;
    Ok(rustix::fs::unlinkat(dir, STORE, AtFlags::REMOVEDIR)?)
}

/// Everything in the directory open as `dir` removed, walked by open
/// handles: each directory opened without following a link, each entry
/// removed relative to its own, so one swapped for a link is never
/// followed out.
fn remove_tree(dir: &rustix::fd::OwnedFd) -> std::io::Result<()> {
    use rustix::fs::{AtFlags, FileType};
    for (name, file_type) in entries(dir)? {
        if file_type == FileType::Directory {
            remove_tree(&open_dir(dir, name.as_c_str())?)?;
            rustix::fs::unlinkat(dir, name.as_c_str(), AtFlags::REMOVEDIR)?;
        } else {
            unlink(dir, &name)?;
        }
    }
    Ok(())
}

/// An older server's set of previews' meta file, beside its sheets
/// (`<n>.jpg`): 0.16's `previews/cache.rs`.
const OLDER_SET_META: &str = "previews.json";

/// The extensions an older server's artwork files had (0.16's
/// `artwork.rs`): an image's, by its content type, or one being written.
const OLDER_IMAGE_EXTENSIONS: [&str; 6] = ["jpg", "png", "webp", "gif", "img", "tmp"];

/// Whether `name` is a cache key: 32 lowercase hex digits.
fn key(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `name` is `<digits>.jpg`: a sheet of an older server's set,
/// or a tile being made.
fn numbered_jpeg(name: &str) -> bool {
    name.strip_suffix(".jpg")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `name` is a file an older server's set held.
fn older_set_file(name: &str) -> bool {
    name == OLDER_SET_META || numbered_jpeg(name)
}

/// Whether `name`, a file at the top of a cache's directory, is the
/// server's to remove when the cache starts empty: the previews' set
/// record, or an older server's image. Not `layout`, which is written
/// again, and never foyer's.
fn own_file(name: &str) -> bool {
    let filled = crate::previews::cache::FILLED;
    if name == filled || name.strip_suffix(".partial") == Some(filled) {
        return true;
    }
    name.split_once('.')
        .is_some_and(|(stem, extension)| key(stem) && OLDER_IMAGE_EXTENSIONS.contains(&extension))
}

/// Whether `name`, a directory at the top of a cache's directory, is an
/// older server's set of previews (`<key>/`, or `<key>.partial/` while it
/// was written).
fn older_set(name: &str) -> bool {
    key(name.strip_suffix(".partial").unwrap_or(name))
}

/// The server's own entries at the top of the directory open as `dir`
/// removed ([`own_file`], [`older_set`]): of a set, only the files it
/// held, and the set's directory once nothing else is in it. Everything
/// else is kept, foyer's files from before 0.21.3 among them.
fn remove_own(dir: &rustix::fd::OwnedFd) -> std::io::Result<()> {
    use rustix::fs::FileType;
    for (name, file_type) in entries(dir)? {
        let Ok(text) = name.to_str() else {
            continue;
        };
        if file_type == FileType::RegularFile && own_file(text) {
            unlink(dir, &name)?;
        } else if file_type == FileType::Directory && older_set(text) {
            remove_files_in(dir, &name, older_set_file)?;
        }
    }
    Ok(())
}

/// The tiles in the previews' `work` removed: `<key>/<n>.jpg`, then each
/// `<key>` and `work` itself once nothing else is in them. Anything else
/// in `work` is kept. A `work` that is a link is an error, and nothing
/// is removed through it.
pub(crate) fn clear_work(work: &Path) -> std::io::Result<()> {
    use rustix::fs::FileType;
    let handle = open_dir(rustix::fs::CWD, work)?;
    for (name, file_type) in entries(&handle)? {
        if file_type == FileType::Directory && name.to_str().is_ok_and(key) {
            remove_files_in(&handle, &name, numbered_jpeg)?;
        }
    }
    drop(handle);
    remove_dir_if_empty(work)
}

/// The tiles in one `work/<key>` removed, and it once nothing else is in
/// it, as [`clear_work`] does at start.
pub(crate) fn clear_tiles(tiles: &Path) -> std::io::Result<()> {
    let handle = open_dir(rustix::fs::CWD, tiles)?;
    remove_files(&handle, numbered_jpeg)?;
    drop(handle);
    remove_dir_if_empty(tiles)
}

/// In directory `name` of `parent`, opened without following a link, the
/// plain files `own` names removed, then `name` once it is empty.
fn remove_files_in(
    parent: &rustix::fd::OwnedFd,
    name: &std::ffi::CStr,
    own: fn(&str) -> bool,
) -> std::io::Result<()> {
    let dir = open_dir(parent, name)?;
    remove_files(&dir, own)?;
    drop(dir);
    match rustix::fs::unlinkat(parent, name, rustix::fs::AtFlags::REMOVEDIR) {
        // It holds what is not the server's: it stays.
        Err(rustix::io::Errno::NOTEMPTY | rustix::io::Errno::EXIST) => Ok(()),
        other => Ok(other?),
    }
}

/// The plain files of `dir` that `own` names removed; a link, a
/// directory or anything else is kept, whatever its name.
fn remove_files(dir: &rustix::fd::OwnedFd, own: fn(&str) -> bool) -> std::io::Result<()> {
    for (name, file_type) in entries(dir)? {
        if file_type == rustix::fs::FileType::RegularFile && name.to_str().is_ok_and(own) {
            unlink(dir, &name)?;
        }
    }
    Ok(())
}

/// Directory `path` removed if empty: one that holds what is not the
/// server's stays. `rmdir` never follows a link.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (clear_work and clear_tiles, from previews/mod.rs)"
)]
fn remove_dir_if_empty(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir(path) {
        Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(()),
        other => other,
    }
}

/// `name` in `dir` removed; already gone is fine.
fn unlink(dir: &rustix::fd::OwnedFd, name: &std::ffi::CStr) -> std::io::Result<()> {
    match rustix::fs::unlinkat(dir, name, rustix::fs::AtFlags::empty()) {
        Err(rustix::io::Errno::NOENT) => Ok(()),
        other => Ok(other?),
    }
}

/// Directory `path`, relative to `at`, opened without following a link.
fn open_dir<P: rustix::path::Arg>(
    at: impl rustix::fd::AsFd,
    path: P,
) -> std::io::Result<rustix::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags};
    Ok(rustix::fs::openat(
        at,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

/// `dir`'s entries, `.` and `..` aside, each with its type, a link's own
/// (never followed); read whole first, as removing while reading may
/// skip entries.
fn entries(
    dir: &rustix::fd::OwnedFd,
) -> std::io::Result<Vec<(std::ffi::CString, rustix::fs::FileType)>> {
    use rustix::fs::{AtFlags, FileType};
    let mut entries = Vec::new();
    for entry in rustix::fs::Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_owned();
        if matches!(name.as_bytes(), b"." | b"..") {
            continue;
        }
        let file_type = match entry.file_type() {
            FileType::Unknown => FileType::from_raw_mode(
                rustix::fs::statat(dir, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW)?.st_mode,
            ),
            known => known,
        };
        entries.push((name, file_type));
    }
    Ok(entries)
}

/// `bytes` written with their length before them, for [`Code`].
pub fn put_bytes(writer: &mut impl std::io::Write, bytes: &[u8]) -> foyer::Result<()> {
    (bytes.len() as u64).encode(writer)?;
    writer.write_all(bytes).map_err(foyer::Error::io_error)
}

/// What [`put_bytes`] wrote.
pub fn get_bytes(reader: &mut impl std::io::Read) -> foyer::Result<Vec<u8>> {
    use std::io::Read as _;
    let len = u64::decode(reader)?;
    let mut bytes = Vec::new();
    // `take`, not a buffer of `len`: a length read from a damaged entry
    // does not allocate past what is there.
    std::io::Read::take(reader, len)
        .read_to_end(&mut bytes)
        .map_err(foyer::Error::io_error)?;
    if bytes.len() as u64 != len {
        return Err(foyer::Error::io_error(
            std::io::ErrorKind::UnexpectedEof.into(),
        ));
    }
    Ok(bytes)
}

/// The space a cache in `dir` takes on disk: the files at its top (its
/// layout) and foyer's in [`STORE`]. Nothing else in `dir` is the
/// cache's: the previews' tiles being made in `work/`, or a folder an
/// operator made, are not counted. Blocking: for the caches' stats,
/// which are read on the blocking pool.
pub(crate) fn disk_bytes(dir: &Path) -> u64 {
    crate::meter::caches::disk_bytes(dir) + crate::meter::caches::disk_bytes_below(&dir.join(STORE))
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::*;

    /// A cache's disk size is its top files and its `store`, not a
    /// `work` folder beside them (review 2026-12 Codex P3).
    #[test]
    fn a_cache_s_disk_bytes_leave_out_folders_not_its_own() {
        let tmp = spoolframe_test_dir::TestDir::new_blocking("spoolframe-hybrid-disk-bytes");
        let dir = tmp.as_ref();
        let write = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let file = std::fs::File::create(path).unwrap();
            std::io::Write::write_all(&mut &file, &[1u8; 64 << 10]).unwrap();
            file.sync_all().unwrap();
        };
        write(&dir.join(LAYOUT));
        write(&dir.join(STORE).join("0"));
        let cache = disk_bytes(dir);
        assert!(
            cache > crate::meter::caches::disk_bytes(dir),
            "the store counts"
        );
        write(&dir.join("work").join("key").join("tile"));
        assert_eq!(disk_bytes(dir), cache, "work/ is not the cache's");
    }

    #[test]
    fn bytes_read_back_as_written_and_a_short_entry_is_refused() {
        let mut out = Vec::new();
        put_bytes(&mut out, b"poster").unwrap();
        put_bytes(&mut out, b"").unwrap();
        let mut reader = out.as_slice();
        assert_eq!(get_bytes(&mut reader).unwrap(), b"poster");
        assert_eq!(get_bytes(&mut reader).unwrap(), b"");
        let cut = &out[..out.len() - 9];
        let mut reader = cut;
        assert!(get_bytes(&mut reader).is_err());
    }

    #[test]
    fn blocks_are_a_64th_of_the_disk_within_bounds() {
        let tiers = |disk| Tiers { memory: 0, disk };
        assert_eq!(tiers(1024 << 20).block(64 << 20), 16 << 20);
        assert_eq!(tiers(4096 << 20).block(64 << 20), 64 << 20);
        assert_eq!(tiers(4096 << 20).block(16 << 20), 16 << 20);
        assert_eq!(tiers(1 << 20).block(64 << 20), 64 << 10);
        assert_eq!(tiers(0).disk(), 1 << 20);
        let memory = |memory| Tiers { memory, disk: 0 };
        assert_eq!(memory(128 << 20).shards(16 << 20), 8);
        assert_eq!(memory(64 << 20).shards(16 << 20), 4);
        assert_eq!(memory(64 << 20).shards(64 << 20), 1);
        assert_eq!(memory(0).shards(64 << 20), 1);
    }

    fn options(tiers: Tiers) -> Options<u64, Vec<u8>> {
        Options {
            name: "test",
            tiers,
            largest: 64 << 20,
            weigh: |_, v| v.len(),
            evictions: Arc::default(),
        }
    }

    fn small() -> Tiers {
        Tiers {
            memory: 1 << 20,
            disk: 4 << 20,
        }
    }

    /// What preview start-up does after opening its cache: `work`'s tiles
    /// removed.
    fn work_cleared(dir: &Path) {
        match clear_work(&dir.join("work")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            other => other.unwrap(),
        }
    }

    /// `dir`'s cache opened, `entries` put in, and closed: on disk.
    async fn filled(dir: &Path, tiers: Tiers, entries: &[u64]) {
        let cache = open(dir, options(tiers)).await.unwrap();
        for &n in entries {
            cache.insert(n, vec![n as u8; 1000]);
        }
        cache.close().await.unwrap();
    }

    /// What `dir`'s cache, opened with `tiers`, gives back for `n`.
    async fn read_back(dir: &Path, tiers: Tiers, n: u64) -> Option<Vec<u8>> {
        let cache = open(dir, options(tiers)).await.unwrap();
        let value = cache.get(&n).await.unwrap().map(|e| e.value().clone());
        cache.close().await.unwrap();
        value
    }

    /// The names in `dir`, sorted.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A restart reads back what was put; foyer keeps it in `store`, and
    /// nothing but the layout file is beside it.
    #[tokio::test]
    async fn a_restart_keeps_what_was_put() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-hybrid-restart").await;
        let dir = tmp.as_ref().join("cache");
        filled(&dir, small(), &[1]).await;
        assert_eq!(read_back(&dir, small(), 1).await, Some(vec![1; 1000]));
        assert_eq!(names(&dir), [LAYOUT, STORE]);
        assert!(!names(&dir.join(STORE)).is_empty());
    }

    /// A size change replaces `store`, so the cache starts empty, and
    /// keeps a file the server did not write. The old entries stay gone
    /// at the start after too, which reads the disk tier back.
    #[tokio::test]
    async fn a_size_change_replaces_the_store_and_keeps_other_files() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-hybrid-resize").await;
        let dir = tmp.as_ref().join("cache");
        filled(&dir, small(), &[1, 2]).await;
        let theirs = dir.join("notes.txt");
        std::fs::write(&theirs, b"mine").unwrap();
        // Anything in `store` is the server's: it goes with it.
        let inside = dir.join(STORE).join("left");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::write(inside.join("file"), b"store's").unwrap();
        let resized = Tiers {
            disk: 8 << 20,
            ..small()
        };
        assert_eq!(read_back(&dir, resized, 1).await, None);
        assert_eq!(read_back(&dir, resized, 2).await, None);
        assert!(!inside.exists());
        assert_eq!(std::fs::read(&theirs).unwrap(), b"mine");
    }

    /// A link put where `store` was is removed as a link: what it points
    /// at is neither read as the cache nor removed.
    #[tokio::test]
    async fn a_link_named_store_is_not_followed() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-hybrid-store-link").await;
        let dir = tmp.as_ref().join("cache");
        filled(&dir, small(), &[1]).await;
        let theirs = tmp.as_ref().join("theirs");
        std::fs::rename(dir.join(STORE), &theirs).unwrap();
        std::fs::write(theirs.join("notes.txt"), b"mine").unwrap();
        std::os::unix::fs::symlink(&theirs, dir.join(STORE)).unwrap();
        let before = names(&theirs);
        assert_eq!(read_back(&dir, small(), 1).await, None);
        assert!(!dir.join(STORE).is_symlink());
        assert!(dir.join(STORE).is_dir());
        assert_eq!(names(&theirs), before);
    }

    /// A cache laid out before 0.21.3, foyer's files at the top: the
    /// server's own files go, foyer's old files and anything else stay
    /// untouched, and the new `store` works.
    #[tokio::test]
    async fn a_cache_from_before_0_21_3_moves_to_its_store() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-hybrid-moved").await;
        let dir = tmp.as_ref().join("cache");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(LAYOUT), "foyer 0.22, disk 4194304, block 65536\n").unwrap();
        // Stand-ins for what foyer kept there, and someone's file.
        let kept = [
            dir.join("foyer-storage-direct-fs-00000000"),
            dir.join("notes.txt"),
        ];
        for file in &kept {
            std::fs::write(file, b"untouched").unwrap();
        }
        let own = [
            dir.join(crate::previews::cache::FILLED),
            dir.join("fedcba9876543210fedcba9876543210.jpg"),
        ];
        for file in &own {
            std::fs::write(file, b"old").unwrap();
        }
        filled(&dir, small(), &[1]).await;
        for file in &kept {
            assert_eq!(std::fs::read(file).unwrap(), b"untouched");
        }
        for file in &own {
            assert!(!file.exists(), "{} was kept", file.display());
        }
        let layout = std::fs::read_to_string(dir.join(LAYOUT)).unwrap();
        assert!(layout.starts_with("store "), "{layout}");
        assert_eq!(read_back(&dir, small(), 1).await, Some(vec![1; 1000]));
    }

    /// More than the disk holds pushes the oldest out of both tiers.
    #[tokio::test]
    async fn the_disk_tier_stays_within_its_size() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-hybrid-full").await;
        let dir = tmp.as_ref().join("cache");
        // 64 KiB blocks; 32 KiB entries, so 2 MiB holds about 64 of them.
        let tiers = Tiers {
            memory: 64 << 10,
            disk: 2 << 20,
        };
        let cache = open(&dir, options(tiers)).await.unwrap();
        for n in 0..200 {
            cache.insert(n, vec![n as u8; 32 << 10]);
            // As artwork comes in: not all in one go, which the write
            // queue would drop.
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        cache.close().await.unwrap();
        assert!(cache.get(&0).await.unwrap().is_none(), "0 should be gone");
        // Not the very last: a busy machine fills the write queue, and
        // foyer drops what comes then. A cache may; it is made again.
        let mut kept = 0;
        for n in 150..200 {
            kept += usize::from(cache.get(&n).await.unwrap().is_some());
        }
        assert!(kept > 0, "nothing recent was kept");
    }

    /// Files the server did not write, in a new cache's folder or in one
    /// laid out already, neither stop it opening nor are removed.
    #[tokio::test]
    async fn other_files_are_kept_and_the_cache_opens() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-hybrid-others").await;
        let dir = tmp.as_ref().join("cache");
        let theirs = [
            dir.join("1.jpg"),
            dir.join("poster.jpg"),
            dir.join("photos").join("a.jpg"),
            // Key-named, but not a kind an older server wrote.
            dir.join("0123456789abcdef0123456789abcdef.iso"),
            // In `work`, but not a tile.
            dir.join("work").join("project").join("main.rs"),
        ];
        for file in &theirs {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"mine").unwrap();
        }
        for _ in 0..2 {
            filled(&dir, small(), &[1]).await;
            work_cleared(&dir);
            for file in &theirs {
                assert!(file.exists(), "{} was removed", file.display());
            }
        }
        assert_eq!(read_back(&dir, small(), 1).await, Some(vec![1; 1000]));
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// A cache folder the server makes is only its user's.
    #[tokio::test]
    async fn a_folder_the_server_makes_is_private() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-hybrid-made").await;
        let dir = tmp.as_ref().join("cache");
        filled(&dir, small(), &[]).await;
        assert_eq!(mode(&dir), 0o700);
    }

    /// A cache folder there already keeps its mode: it may be the
    /// operator's, or a link to a folder of their own.
    #[tokio::test]
    async fn a_folder_there_already_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-hybrid-mode").await;
        let dir = tmp.as_ref().join("cache");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        filled(&dir, small(), &[]).await;
        assert_eq!(mode(&dir), 0o755);
    }

    /// A layout file that cannot be read is the server's own, unread: an
    /// error, not a guess at what the cache holds.
    #[tokio::test]
    async fn a_layout_that_cannot_be_read_is_an_error() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-hybrid-unreadable").await;
        let dir = tmp.as_ref().join("cache");
        // A directory where the layout file is: reading it fails.
        std::fs::create_dir_all(dir.join(LAYOUT)).unwrap();
        assert!(open(&dir, options(small())).await.is_err());
    }

    /// Review of 0.21.3: a link named as an older server's set is not
    /// one; neither it nor what it leads to is removed.
    #[tokio::test]
    async fn a_key_named_link_is_left_as_it_is() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-hybrid-link").await;
        let dir = tmp.as_ref().join("cache");
        let theirs = tmp.as_ref().join("photos");
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::write(theirs.join("0.jpg"), b"mine").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("0123456789abcdef0123456789abcdef");
        std::os::unix::fs::symlink(&theirs, &link).unwrap();
        let _cache = open(&dir, options(small())).await.unwrap();
        assert!(link.is_symlink());
        assert!(theirs.join("0.jpg").exists());
    }

    /// Review of 0.21.3: what a volume, a NAS or a desktop leaves in a
    /// cache's folder, or in its `work` or an older server's set, is kept
    /// when the server removes its own files around it.
    #[tokio::test]
    async fn litter_is_kept_around_the_server_s_own_files() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-hybrid-litter").await;
        let dir = tmp.as_ref().join("cache");
        let tiles = dir.join("work").join("0123456789abcdef0123456789abcdef");
        let set = dir.join("fedcba9876543210fedcba9876543210");
        let mut litter = vec![dir.join("lost+found").join("#1234"), dir.join(".DS_Store")];
        for at in [&tiles, &set] {
            litter.push(at.join(".DS_Store"));
            litter.push(at.join("@eaDir").join("thumb"));
            std::fs::create_dir_all(at).unwrap();
            std::fs::write(at.join("3.jpg"), b"old").unwrap();
        }
        for file in &litter {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"theirs").unwrap();
        }
        let image = dir.join("fedcba9876543210fedcba9876543210.webp");
        std::fs::write(&image, b"old").unwrap();
        filled(&dir, small(), &[]).await;
        work_cleared(&dir);
        for file in &litter {
            assert!(file.exists(), "{} was removed", file.display());
        }
        assert!(!image.exists());
        assert!(!tiles.join("3.jpg").exists());
        assert!(!set.join("3.jpg").exists());
    }

    /// Review of 0.21.3: clearing `work` never follows a link put where
    /// it was.
    #[test]
    fn clearing_work_refuses_a_link_and_keeps_what_it_points_at() {
        let tmp = tempfile_dir("spoolframe-hybrid-clear-link");
        let theirs = tmp.join("theirs");
        let tiles = theirs.join("0123456789abcdef0123456789abcdef");
        std::fs::create_dir_all(&tiles).unwrap();
        std::fs::write(tiles.join("0.jpg"), b"mine").unwrap();
        let work = tmp.join("work");
        std::os::unix::fs::symlink(&theirs, &work).unwrap();
        assert!(clear_work(&work).is_err());
        assert!(clear_tiles(&work.join("0123456789abcdef0123456789abcdef")).is_ok());
        let link_tiles = tmp.join("tiles");
        std::os::unix::fs::symlink(&tiles, &link_tiles).unwrap();
        assert!(clear_tiles(&link_tiles).is_err());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// A fresh directory under the system's temporary one, made without
    /// the async test directory helper: the clearing is blocking.
    fn tempfile_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("{name}-{}", crate::files::random_hex(8).unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn an_older_layout_is_removed() {
        let tmp = spoolframe_test_dir::TestDir::new("spoolframe-hybrid-older").await;
        let dir = tmp.as_ref().join("cache");
        // As 0.16's were: a directory per set of previews, and a file per
        // image, each named by its 32-hex-digit key.
        let set = dir.join("0123456789abcdef0123456789abcdef");
        let image = dir.join("fedcba9876543210fedcba9876543210.jpg");
        let partial = dir.join("00112233445566778899aabbccddeeff.partial");
        std::fs::create_dir_all(&set).unwrap();
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(set.join("0.jpg"), b"old").unwrap();
        std::fs::write(set.join("previews.json"), b"{}").unwrap();
        std::fs::write(partial.join("3.jpg"), b"old").unwrap();
        std::fs::write(&image, b"old").unwrap();
        let _cache = open(&dir, options(small())).await.unwrap();
        assert!(!set.exists());
        assert!(!partial.exists());
        assert!(!image.exists());
        assert!(dir.join(LAYOUT).exists());
    }
}
