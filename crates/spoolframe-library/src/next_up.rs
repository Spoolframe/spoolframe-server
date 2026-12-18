//! What will likely be played next, told to the work done ahead of a
//! play. Two moments say it: an episode's playback starting (its show's
//! next episode, in Next up order) and an item's details being opened
//! (that item). The client protocol finds the item and fires
//! [`NextUpHook::fire`] once; each job subscribed ([`NextUpJob`]) decides
//! for itself what to do with it: subtitles read ahead
//! (`spoolframe_vod::subtitle_ahead::SubtitlesAhead`), the next episode's disk
//! woken (`spoolframe_vod::warm_up::WarmUp`). A later job (music, downloads)
//! subscribes the same way.
//!
//! The jobs' work runs in one task, together, in the request's catalog
//! scope (P9-12): nothing a person may not see is read ahead for them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use spoolframe_catalog::Catalog;
use spoolframe_media::encoders::Encoders;
use spoolframe_protocol::Quality;
use spoolframe_types::{ClientCapabilities, MediaId, TrackPreferences};
use tokio::sync::OnceCell;

use crate::principal::Principal;

/// Why an item is next up: a next episode's work goes before any
/// details page's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AheadFor {
    /// The episode after one whose playback started.
    NextEpisode,
    /// An item whose details were opened.
    Details,
}

/// Whom, and on what device, a playback would be planned for.
#[derive(Debug, Clone)]
pub struct Viewer {
    pub principal: Principal,
    /// Their track preferences when this server keeps none of theirs (a
    /// paired server's user, P8-04); else read from the store.
    pub preferences: Option<TrackPreferences>,
    /// The device's `Hello.language`.
    pub device_language: Option<String>,
    pub caps: Option<ClientCapabilities>,
    pub share: Option<u64>,
    pub wan: bool,
    pub quality: Quality,
    pub encoders: Encoders,
}

/// What will likely be played next: an item, with what a track override
/// for it applies to ([`crate::tracks::scope_of`]), and why.
#[derive(Debug, Clone)]
pub struct Target {
    pub id: MediaId,
    pub scope: MediaId,
    pub for_: AheadFor,
}

/// One moment's next up: `target`, by `viewer`, and its file, asked of
/// the catalog once for every job that wants it ([`NextUp::path`]).
pub struct NextUp {
    pub viewer: Viewer,
    pub target: Target,
    catalog: Arc<dyn Catalog>,
    path: OnceCell<Option<PathBuf>>,
}

impl std::fmt::Debug for NextUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NextUp")
            .field("viewer", &self.viewer)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl NextUp {
    /// `target`, by `viewer`, its file in `catalog`.
    pub fn new(viewer: Viewer, target: Target, catalog: Arc<dyn Catalog>) -> Self {
        Self {
            viewer,
            target,
            catalog,
            path: OnceCell::new(),
        }
    }

    /// The target's file: asked of the catalog by the first job that
    /// wants it, and only then, the rest sharing the answer. `None` when
    /// the catalog has none (logged).
    pub async fn path(&self) -> Option<&Path> {
        self.path
            .get_or_init(|| async {
                let id = &self.target.id;
                self.catalog
                    .media_path(id)
                    .await
                    .inspect_err(|e| tracing::debug!(%id, error = %e, "no file to work ahead for"))
                    .ok()
            })
            .await
            .as_deref()
    }
}

/// A job done ahead of a play, told each next up.
pub trait NextUpJob: Send + Sync {
    /// Whether it does anything now (its switch): with none on, the next
    /// episode is not even looked up.
    fn on(&self) -> bool;

    /// Its work for `next`: run in the background with the other jobs',
    /// never waited on by the request that fired it.
    fn work<'a>(&'a self, next: &'a NextUp) -> BoxFuture<'a, ()>;
}

/// The jobs told of each next up.
#[derive(Clone, Default)]
pub struct NextUpHook {
    jobs: Vec<Arc<dyn NextUpJob>>,
}

impl std::fmt::Debug for NextUpHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NextUpHook")
            .field("jobs", &self.jobs.len())
            .finish()
    }
}

impl NextUpHook {
    pub fn new(jobs: Vec<Arc<dyn NextUpJob>>) -> Self {
        Self { jobs }
    }

    /// Whether any job is on.
    pub fn on(&self) -> bool {
        self.jobs.iter().any(|job| job.on())
    }

    /// Each job's work for `next`, run together; done when all are.
    pub async fn fire(&self, next: NextUp) {
        let work: Vec<_> = self
            .jobs
            .iter()
            .filter(|job| job.on())
            .map(|job| job.work(&next))
            .collect();
        futures_util::future::join_all(work).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A job that counts its work, on while `on` says.
    struct Counting {
        on: AtomicBool,
        ran: Arc<AtomicUsize>,
    }

    impl NextUpJob for Counting {
        fn on(&self) -> bool {
            self.on.load(Ordering::SeqCst)
        }

        fn work<'a>(&'a self, _: &'a NextUp) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.ran.fetch_add(1, Ordering::SeqCst);
            })
        }
    }

    fn next() -> NextUp {
        NextUp::new(
            Viewer {
                principal: Principal::LocalUser(crate::store::users::LocalUserId::from_uuid(
                    uuid::Uuid::from_u128(1),
                )),
                preferences: None,
                device_language: None,
                caps: None,
                share: None,
                wan: false,
                quality: Quality::default(),
                encoders: Encoders::software_baseline(),
            },
            Target {
                id: "plex:episode:13".parse().unwrap(),
                scope: "plex:show:10".parse().unwrap(),
                for_: AheadFor::NextEpisode,
            },
            Arc::new(crate::catalog::LiveCatalog::default()),
        )
    }

    /// Every job on does its work for a next up; one off does none, and
    /// with all off the hook says so.
    #[tokio::test]
    async fn each_job_on_works_and_one_off_does_not() {
        let (on, off) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let hook = NextUpHook::new(vec![
            Arc::new(Counting {
                on: AtomicBool::new(true),
                ran: on.clone(),
            }),
            Arc::new(Counting {
                on: AtomicBool::new(false),
                ran: off.clone(),
            }),
        ]);
        assert!(hook.on());
        hook.fire(next()).await;
        assert_eq!(
            (on.load(Ordering::SeqCst), off.load(Ordering::SeqCst)),
            (1, 0)
        );
        let none = NextUpHook::new(vec![Arc::new(Counting {
            on: AtomicBool::new(false),
            ran: off,
        })]);
        assert!(!none.on());
    }
}
