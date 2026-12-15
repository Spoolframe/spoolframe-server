//! A [`Watch`] for tests: here and, once the watch is a crate of its own
//! (RFC-016), in the crates above it, as the playbacks' tests use it.
//! Built for `cfg(test)` and for the `test-support` feature, as
//! [`crate::test_support`] is.

use std::path::PathBuf;
use std::sync::Arc;

use spoolframe_media::Prober;
use spoolframe_media::sandbox::Tool;

use super::{Watch, WatchRules};
use crate::clock::Clock;
use crate::principal::Principal;
use crate::store::Store;
use crate::store::test_helpers::state_dir;
use crate::test_support::{FakeCatalog, fake_ffprobe};

/// [`Watch`] over a store of its own with alice and bob, the fake
/// catalog, and the stand-in ffprobe: the movie is probed as 7020 s long,
/// an episode's file as Brooklyn Nine-Nine S07E01 (1309.472 s).
pub struct Harness {
    // Declared first, so the store closes before its directory goes.
    pub watch: Arc<Watch>,
    pub store: Store,
    pub catalog: Arc<FakeCatalog>,
    /// The store's, and so the watch's: moved on instead of sleeping.
    pub clock: Clock,
    pub media: PathBuf,
    pub alice: Principal,
    pub bob: Principal,
    _dir: spoolframe_test_dir::TestDir,
}

pub async fn harness(test: &str) -> Harness {
    let dir = state_dir(&format!("watch-{test}")).await;
    let clock = Clock::default();
    let store = Store::open(dir.as_ref())
        .await
        .unwrap()
        .with_clock(clock.clone());
    let media = dir.join("media").join("movie.mkv");
    let catalog = Arc::new(FakeCatalog::new(media.clone()));
    // Files written and `install` waited on: off the test's runtime.
    let ffprobe = {
        let dir = dir.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || fake_ffprobe(&dir, "mkv-forced-subs.json"))
            .await
            .unwrap()
    };
    let prober = Arc::new(Prober::new(
        Tool::unconfined(ffprobe),
        Prober::DEFAULT_TIMEOUT,
    ));
    let watch = Arc::new(Watch::new(
        store.clone(),
        catalog.clone(),
        prober,
        WatchRules::default(),
    ));
    let mut users = Vec::new();
    for name in ["alice", "bob"] {
        let id = store
            .add_user(name, None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        users.push(Principal::LocalUser(id));
    }
    Harness {
        watch,
        store,
        catalog,
        clock,
        media,
        alice: users[0],
        bob: users[1],
        _dir: dir,
    }
}
