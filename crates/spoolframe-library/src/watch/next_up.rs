//! Shows a person takes off their Next up (feature
//! `spoolframe:next-up-remove`): a run removed until they finish another
//! episode, or a show blocked until they unblock it. Storage, and how a
//! run ends, are `crate::store::next_up`'s; [`Watch::next_up`] leaves
//! the shows out before it walks them, by ids the store keeps, with no
//! catalog call.

use std::time::Duration;

use futures_util::{StreamExt, stream};
use spoolframe_protocol::next_up::BlockedShow;
use spoolframe_types::{Item, MediaId};

use super::{CATALOG_FETCHES, NEXT_UP_SHOWS, Watch, WatchError};
use crate::principal::Principal;
use spoolframe_session::connection_id::ConnectionId;

/// How long the list of blocked shows waits for the catalog, all of them
/// together: a show not looked up by then is listed by its id alone, so
/// a Plex server that is down does not hold the list up.
const LIST_WAIT: Duration = Duration::from_secs(3);

impl Watch {
    /// Take show `show`'s current run off `principal`'s Next up, until
    /// an episode of it, or of another copy of it, turns watched after
    /// this. Told through connection
    /// `from` as a change of the show.
    pub async fn hide_show(
        &self,
        principal: Principal,
        show: &MediaId,
        from: Option<ConnectionId>,
    ) -> Result<(), WatchError> {
        let ids = self.served_show_ids(show).await?;
        self.store.keep_show_ids(&show.to_string(), &ids).await?;
        self.store
            .hide_next_up(principal, &show.to_string(), &ids)
            .await?;
        self.next_up_changed(principal, show, from);
        Ok(())
    }

    /// Undo [`Watch::hide_show`].
    pub async fn unhide_show(
        &self,
        principal: Principal,
        show: &MediaId,
        from: Option<ConnectionId>,
    ) -> Result<(), WatchError> {
        self.store
            .unhide_next_up(principal, &show.to_string())
            .await?;
        self.next_up_changed(principal, show, from);
        Ok(())
    }

    /// Keep show `show` off `principal`'s Next up until
    /// [`Watch::unblock_show`].
    pub async fn block_show(
        &self,
        principal: Principal,
        show: &MediaId,
        from: Option<ConnectionId>,
    ) -> Result<(), WatchError> {
        let ids = self.served_show_ids(show).await?;
        self.store.keep_show_ids(&show.to_string(), &ids).await?;
        self.store
            .block_next_up(principal, &show.to_string(), &ids)
            .await?;
        self.next_up_changed(principal, show, from);
        Ok(())
    }

    /// Undo [`Watch::block_show`].
    pub async fn unblock_show(
        &self,
        principal: Principal,
        show: &MediaId,
        from: Option<ConnectionId>,
    ) -> Result<(), WatchError> {
        self.store
            .unblock_next_up(principal, &show.to_string())
            .await?;
        self.next_up_changed(principal, show, from);
        Ok(())
    }

    /// The shows `principal` blocked, the latest first (a paired server's
    /// only when `federated`), each with the show
    /// as the catalog has it now, or none when it cannot say: a block on
    /// a show gone, in a library not served now, or on a server that is
    /// down is listed all the same, so it can be lifted.
    pub async fn blocked_shows(
        &self,
        principal: Principal,
        federated: bool,
    ) -> Result<Vec<BlockedShow>, WatchError> {
        // A paired server's show only to a connection that named
        // federation (P8-02), as every reply keeps `fed:` ids from others.
        let blocks: Vec<(String, i64)> = self
            .store
            .next_up_blocks(principal)
            .await?
            .into_iter()
            .filter(|(id, _)| federated || !id.starts_with("fed:"))
            .collect();
        let until = tokio::time::Instant::now() + LIST_WAIT;
        // A few at a time, in the order kept.
        let shows: Vec<Option<BlockedShow>> = stream::iter(blocks)
            .map(|(id, at)| async move {
                // A key this build cannot read is no show to list.
                let id = id.parse::<MediaId>().ok()?;
                let found = tokio::time::timeout_at(until, self.catalog.item(&id)).await;
                let show = match found {
                    Ok(Ok(found)) => match found.item {
                        Item::Show(show) => Some(show),
                        _ => None,
                    },
                    Err(_) => {
                        tracing::debug!(show = %id, "a blocked show is listed by its id: no time left");
                        None
                    }
                    Ok(Err(e)) => {
                        tracing::debug!(show = %id, error = %e, "a blocked show is listed by its id");
                        None
                    }
                };
                Some(BlockedShow {
                    id,
                    show,
                    blocked_at: spoolframe_types::serde_time::unix_seconds::from_wire(at),
                })
            })
            .buffered(CATALOG_FETCHES)
            .collect()
            .await;
        Ok(shows.into_iter().flatten().collect())
    }

    /// If show `show` is off `principal`'s Next up under an earlier key,
    /// bring the row over, as [`Watch::relink`] does an item's state: an
    /// episode saved under a show's new key is what puts the show in Next
    /// up again, so the row moves then. `ids` are the show's; with none
    /// (the catalog cannot place it now) it is left for the next save.
    pub(super) async fn relink_next_up(
        &self,
        principal: Principal,
        show: &MediaId,
        ids: &[String],
    ) -> Result<(), WatchError> {
        let key = show.to_string();
        if let Some(old) = self
            .store
            .next_up_hidden_under_another_key(principal, &key, ids)
            .await?
            && self.left(&old, &key, ids).await
        {
            self.store
                .move_next_up_hidden(principal, &old, &key)
                .await?;
        }
        Ok(())
    }

    /// A state for `id` written from elsewhere (Plex's sync, PX-04) for
    /// `principal`: their Next up may differ now (a finish ends a removed
    /// run), so their kept walk goes and their devices are told. Told as
    /// shown, not written: what came from Plex is not synced back to it.
    pub fn pulled(&self, principal: Principal, id: &MediaId) {
        self.walks.forget(principal);
        self.next_up_changed(principal, id, None);
    }

    /// Show `show`'s external ids, as the person's own catalog serves it:
    /// a show in a library hidden from them (P9-12) is not found, as any
    /// request of theirs finds it. The ids are that lookup's, not a cache's
    /// that may hold another show's under a reused key.
    async fn served_show_ids(&self, show: &MediaId) -> Result<Vec<String>, WatchError> {
        Ok(self.catalog.item(show).await?.external_ids)
    }

    /// The shows Next up walks for `principal`: those active since
    /// `since`, the most recent first, but the ones kept out, up to
    /// [`NEXT_UP_SHOWS`]. Read a page at a time until that many are found,
    /// however many the rows keep out. Matched by the ids the store keeps
    /// of each show, so the catalog is asked nothing.
    pub(super) async fn next_up_shows(
        &self,
        principal: Principal,
        since: i64,
        federated: bool,
    ) -> Result<Vec<MediaId>, WatchError> {
        let hidden = self.store.next_up_hidden(principal).await?;
        let mut shows = Vec::new();
        let mut offset = 0;
        loop {
            let page = self
                .store
                .active_shows(principal, since, NEXT_UP_SHOWS, offset, federated)
                .await?;
            let read = page.len();
            let kept_out = if hidden.is_empty() {
                Default::default()
            } else {
                let mut ids = self.store.show_ids_of(&page).await?;
                let candidates: Vec<(String, Vec<String>)> = page
                    .iter()
                    .map(|key| (key.clone(), ids.remove(key).unwrap_or_default()))
                    .collect();
                crate::store::next_up::kept_out(&hidden, &candidates)
            };
            shows.extend(
                page.into_iter()
                    .filter(|show| !kept_out.contains(show))
                    .filter_map(|show| show.parse::<MediaId>().ok()),
            );
            if shows.len() >= NEXT_UP_SHOWS as usize || read < NEXT_UP_SHOWS as usize {
                break;
            }
            offset += NEXT_UP_SHOWS;
        }
        shows.truncate(NEXT_UP_SHOWS as usize);
        Ok(shows)
    }

    /// What `principal`'s Next up holds may differ now: their kept walk
    /// goes, and their other devices are told of `show`.
    pub(super) fn next_up_changed(
        &self,
        principal: Principal,
        show: &MediaId,
        from: Option<ConnectionId>,
    ) {
        self.next_up.lock().forget(principal);
        self.shown(principal, show, from);
    }
}
