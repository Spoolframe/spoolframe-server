//! Watch state: marks, positions kept, hidden and blocked rows, what was
//! played, Home, and a paired server's rows and progress (P8-02, P8-03).

use std::time::Duration;

use spoolframe_protocol::HomeScreen;
use spoolframe_protocol::next_up::BlockedShow;
use spoolframe_protocol::playlists::Kinds;
use spoolframe_protocol::recently_played::RecentlyPlayedPreferences;
use spoolframe_types::{Item, MediaId, ServerId};

use super::{CatalogService, CatalogServiceError, ItemsPage, MAX_PAGE, not_a_show, scoped};
use crate::context::Caller;
use crate::playback::Played;
use crate::principal::Who;

/// A paired server's item's position saved by item
/// ([`CatalogService::save_position`]), for its play here.
#[derive(Debug, Clone)]
pub struct SavedPlay {
    /// The play to report it to.
    pub played: Played,
    /// Where: the position written, or, not written, the one asked for.
    pub position: Duration,
    /// Written: the play's word, as a report's is, opening one if none is
    /// open. Not written (a newer state is kept): only a play open already
    /// is kept open, where it is (`Plays::remote_kept`), as the paused
    /// playback that keeps it open saves its place again each minute
    /// (FD-110): the rows' whole seconds can refuse that save, and a
    /// refused one would else leave the play to the idle sweep.
    pub written: bool,
}

impl CatalogService<'_> {
    /// Where who asks plays `title` from: a paired server's copy, or
    /// this server's when `from` is none (P8-05).
    pub async fn set_play_from(
        &self,
        caller: &Caller,
        title: MediaId,
        from: Option<String>,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "set_play_from", async {
            let Some(federation) = self.federation(caller) else {
                return Err(CatalogServiceError::Unsupported("Play from".into()));
            };
            let found = self.services.catalog.item(&title).await?;
            let key = self.services.watch.title_key(&found).await;
            // Text that is no server id names no pair: refused as one not
            // paired is, after the title's own check, as before.
            let from = match from.map(|text| text.parse::<ServerId>().map_err(|_| text)) {
                Some(Err(text)) => {
                    return Err(crate::federation::Federation::play_from_refused(
                        &title, &key, text,
                    )
                    .into());
                }
                Some(Ok(server)) => Some(server),
                None => None,
            };
            federation
                .set_play_from(caller.principal(), &title, &key, from.as_ref())
                .await?;
            Ok(())
        })
        .await
    }

    /// What who asks played last, of `kinds`, a page of it.
    pub async fn recently_played(
        &self,
        caller: &Caller,
        kinds: Option<Kinds>,
        offset: u32,
        limit: u32,
    ) -> Result<ItemsPage, CatalogServiceError> {
        scoped(caller, "recently_played", async {
            let (items, total, unavailable) = self
                .services
                .watch
                .recently_played(
                    caller.principal(),
                    kinds,
                    offset,
                    limit.min(MAX_PAGE),
                    self.federation(caller).is_some(),
                )
                .await?;
            Ok(ItemsPage {
                unavailable,
                ..ItemsPage::of(items, total)
            })
        })
        .await
    }

    /// Experimental (P8-03): a paired server's item plays from there, and
    /// its progress comes here, to the user's home. The play to report it
    /// to, unless a playback through this server keeps it already: a
    /// report besides opens no second one.
    pub async fn update_watch_progress(
        &self,
        caller: &Caller,
        id: MediaId,
        position_ms: u64,
    ) -> Result<Option<Played>, CatalogServiceError> {
        scoped(caller, "update_watch_progress", async {
            if id.namespace() != spoolframe_types::Namespace::Federated {
                return Err(CatalogServiceError::Invalid(format!(
                    "{id} is not a paired server's item"
                )));
            }
            let principal = caller.principal();
            let position = Duration::from_millis(position_ms);
            // A track has no watch state, only its plays (PX-52).
            if crate::watch::tracked(&id) {
                self.services
                    .watch
                    .progress(principal, &id, position, Some(caller.origin))
                    .await?;
            }
            self.remote_play(caller, &id, position).await
        })
        .await
    }

    /// The play a paired server's item's progress at `position` is
    /// reported to, unless a playback through this server keeps it
    /// already (P8-04).
    async fn remote_play(
        &self,
        caller: &Caller,
        id: &MediaId,
        position: Duration,
    ) -> Result<Option<Played>, CatalogServiceError> {
        let principal = caller.principal();
        let found = self.services.catalog.item(id).await?;
        let played = Played {
            principal,
            duration: crate::watch::length(None, &found.item),
            credits: spoolframe_policy::watch::credits_to_end(&found.markers),
            title_key: self.services.watch.title_key(&found).await,
            item: found.item,
            from: position,
            // A paired server's report says nothing of it.
            source: None,
        };
        Ok((!self.services.playbacks.playing(&principal.to_string(), id)).then_some(played))
    }

    /// Feature `spoolframe:save-position`: a playback's last report
    /// and its stop, for one the server ended, with no playback
    /// started to take them. An item they may not see is `NotFound`.
    /// `ago_ms` is how long ago they were there: a state saved since is
    /// kept (FD-107), and 0 is now.
    ///
    /// Written, a paired server's item's save is also the last word of
    /// its play here, as the report it stands in for was (a direct
    /// play's end sends no last report to a server that saves by item):
    /// the play to report it to, and where, as
    /// [`Self::update_watch_progress`] gives it. A film that reaches
    /// watched only at its end is counted so. Not written, it is the play's
    /// too, to go on only if it is open ([`SavedPlay::written`]). Nothing
    /// for this server's own item, which counts no play.
    pub async fn save_position(
        &self,
        caller: &Caller,
        id: MediaId,
        position_ms: u64,
        ago_ms: u64,
    ) -> Result<Option<SavedPlay>, CatalogServiceError> {
        scoped(caller, "save_position", async {
            // A paired server's user keeps their state at home (P8-03),
            // as their playback's reports and stop do. Its sessions'
            // tokens do not allow this request (`Unauthenticated`
            // before here, `remote_sessions::allows`): this is a
            // backstop should one ever.
            if matches!(caller.who, Who::Remote(_)) {
                return Err(CatalogServiceError::Unsupported(
                    "a position saved on a paired server".into(),
                ));
            }
            // When the person was there, fixed as the request comes: what
            // is saved while this waits its turn below is newer than it.
            let as_of = self.services.watch.as_of(Duration::from_millis(ago_ms));
            // In turn with the reports of a playback of it on this
            // session, as each report is.
            let _progress = self
                .services
                .playbacks
                .progress_control(&caller.session, &id)
                .await;
            let asked = Duration::from_millis(position_ms);
            let written = self
                .services
                .watch
                .save_position(caller.principal(), &id, asked, as_of, Some(caller.origin))
                .await?;
            if id.namespace() != spoolframe_types::Namespace::Federated {
                return Ok(None);
            }
            let position = written.unwrap_or(asked);
            // The save is made (or kept older): a play that cannot be
            // placed now does not fail it.
            let played = match self.remote_play(caller, &id, position).await {
                Ok(played) => played,
                Err(error) => {
                    tracing::debug!(%id, %error, "a saved position's play is not kept");
                    None
                }
            };
            Ok(played.map(|played| SavedPlay {
                played,
                position,
                written: written.is_some(),
            }))
        })
        .await
    }

    /// Mark `id` watched, or not.
    pub async fn mark(
        &self,
        caller: &Caller,
        id: MediaId,
        watched: bool,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "mark", async {
            self.services
                .watch
                .mark(caller.principal(), &id, watched, Some(caller.origin))
                .await?;
            Ok(())
        })
        .await
    }

    /// Show paired server `server_id`'s row on Home, or not.
    pub async fn set_server_row(
        &self,
        caller: &Caller,
        server_id: String,
        shown: bool,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "set_server_row", async {
            let Some(federation) = self.federation(caller) else {
                return Err(CatalogServiceError::Unsupported("server rows".into()));
            };
            // Text that is no server id names no pair: refused as one not
            // paired is.
            let Ok(server) = server_id.parse::<ServerId>() else {
                return Err(crate::federation::ServerRowError::NoSuchServer(server_id).into());
            };
            federation
                .set_server_row(&caller.principal(), &server, shown)
                .await?;
            Ok(())
        })
        .await
    }

    /// Hide `id` from Continue Watching, or show it again.
    pub async fn hide_from_continue_watching(
        &self,
        caller: &Caller,
        id: MediaId,
        hidden: bool,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "hide_from_continue_watching", async {
            let watch = &self.services.watch;
            let (principal, origin) = (caller.principal(), Some(caller.origin));
            if hidden {
                watch.hide(principal, &id, origin).await?;
            } else {
                watch.unhide(principal, &id, origin).await?;
            }
            Ok(())
        })
        .await
    }

    /// Hide `show` from Next Up, or show it again.
    pub async fn hide_show_from_next_up(
        &self,
        caller: &Caller,
        show: MediaId,
        hidden: bool,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "hide_show_from_next_up", async {
            not_a_show(&show)?;
            let watch = &self.services.watch;
            let (principal, origin) = (caller.principal(), Some(caller.origin));
            if hidden {
                watch.hide_show(principal, &show, origin).await?;
            } else {
                watch.unhide_show(principal, &show, origin).await?;
            }
            Ok(())
        })
        .await
    }

    /// Block `show` from Next Up, or unblock it.
    pub async fn block_show_from_next_up(
        &self,
        caller: &Caller,
        show: MediaId,
        blocked: bool,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "block_show_from_next_up", async {
            not_a_show(&show)?;
            let watch = &self.services.watch;
            let (principal, origin) = (caller.principal(), Some(caller.origin));
            if blocked {
                watch.block_show(principal, &show, origin).await?;
            } else {
                watch.unblock_show(principal, &show, origin).await?;
            }
            Ok(())
        })
        .await
    }

    /// The shows who asks blocked from Next Up.
    pub async fn shows_blocked_from_next_up(
        &self,
        caller: &Caller,
    ) -> Result<Vec<BlockedShow>, CatalogServiceError> {
        scoped(caller, "shows_blocked_from_next_up", async {
            Ok(self
                .services
                .watch
                .blocked_shows(caller.principal(), self.federation(caller).is_some())
                .await?)
        })
        .await
    }

    /// Home's rows, with each paired server's own.
    pub async fn home(&self, caller: &Caller) -> Result<HomeScreen, CatalogServiceError> {
        scoped(caller, "home", async {
            let principal = caller.principal();
            let federation = self.federation(caller);
            let mut home = self
                .services
                .watch
                .home_as(principal, federation.is_some())
                .await?;
            // Experimental (P8-02): each paired server's own row.
            if let Some(federation) = federation {
                home.servers = federation.home_rows(&principal).await?;
                let rows = home.servers.iter_mut().flat_map(|row| row.items.iter_mut());
                self.fill(principal, rows).await?;
            }
            {
                let mut rows: Vec<&mut Item> = home
                    .continue_watching
                    .iter_mut()
                    .chain(home.next_up.iter_mut())
                    .collect();
                self.services
                    .watch
                    .fill_last_viewed(principal, &mut rows)
                    .await?;
            }
            Ok(home)
        })
        .await
    }

    pub async fn recently_played_preferences(
        &self,
        caller: &Caller,
    ) -> Result<RecentlyPlayedPreferences, CatalogServiceError> {
        scoped(caller, "recently_played_preferences", async {
            Ok(self
                .services
                .auth
                .store()
                .recently_played_preferences(caller.principal())
                .await?)
        })
        .await
    }

    pub async fn set_recently_played_preferences(
        &self,
        caller: &Caller,
        preferences: &RecentlyPlayedPreferences,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "set_recently_played_preferences", async {
            Ok(self
                .services
                .auth
                .store()
                .set_recently_played_preferences(caller.principal(), preferences)
                .await?)
        })
        .await
    }
}
