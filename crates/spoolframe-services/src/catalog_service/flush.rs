//! `FlushCatalog` (RFC-007): what the server kept from Plex dropped.

use spoolframe_catalog::CatalogError;
use spoolframe_protocol::FlushTarget;

use super::{CatalogService, CatalogServiceError, scoped};
use crate::catalog::flush::{Flush, Outcome, Target};
use crate::context::Caller;

impl CatalogService<'_> {
    /// Drop what the server kept from Plex of `target`, once the person
    /// may: an item or a library they see, everything if an admin, once
    /// in ten seconds. Counted by target and outcome; a flush of
    /// everything goes in the audit list. Neither counts nor logs name
    /// what was flushed.
    pub async fn flush(
        &self,
        caller: &Caller,
        target: &FlushTarget,
    ) -> Result<(), CatalogServiceError> {
        scoped(caller, "flush", async {
            let Some(live) = &self.services.live else {
                return Err(CatalogServiceError::NotSetUp);
            };
            let flushes = live.flushes();
            let flush = match Flush::try_from(target) {
                Ok(flush) => flush,
                Err(e) => {
                    flushes.count(Target::Other, Outcome::Invalid);
                    return Err(CatalogServiceError::Invalid(e.to_string()));
                }
            };
            let kind = flush.target();
            let refused = |outcome: Outcome, error: CatalogServiceError| {
                flushes.count(kind, outcome);
                Err(error)
            };
            let actor = caller.who.actor();
            if flush == Flush::Everything && !actor.admin {
                return refused(Outcome::AdminRequired, CatalogServiceError::AdminRequired);
            }
            // Admitted before the lookup below, which may ask Plex: a flush
            // too soon reads nothing.
            let account = actor.principal.to_string();
            let turn = match flushes.admit(&account) {
                Ok(turn) => turn,
                Err(wait) => {
                    return refused(Outcome::RateLimited, CatalogServiceError::RateLimited(wait));
                }
            };
            // Whether they see it, in the scope of this request. An item is
            // looked up: Plex is asked only if it was not kept, and what that
            // read keeps goes out of date with the flush below.
            let look_up = |id| async move {
                self.services
                    .catalog
                    .item(id)
                    .await
                    .map(drop)
                    .map_err(CatalogServiceError::FlushLookup)
            };
            // Whether Plex was asked past what was kept: such a flush keeps
            // its turn, found or not, so no loop of them reads Plex unpaced.
            let mut asked_plex = false;
            let seen = match &flush {
                Flush::Everything => Ok(()),
                Flush::Library(id) => self.library_named(None, id).await.map(drop),
                Flush::Item(id) => match look_up(id).await {
                    // Not found may be a miss kept a minute, of an item back
                    // in Plex since with no event: the stale state a flush is
                    // for. Plex is asked again past it. No tag changes until
                    // the item is found and seen: a flush of what they cannot
                    // see changes nothing anyone else is served.
                    Err(e) if told_not_found(&e) => {
                        asked_plex = true;
                        crate::catalog::replies::fresh_only(look_up(id)).await
                    }
                    seen => seen,
                },
            };
            if let Err(e) = seen {
                // Unavailable may be Plex failing to answer the first lookup,
                // with nothing kept: the turn is kept as well, so flushes at
                // once do not ask a failing Plex again (review of PR #87).
                let upstream = asked_plex || told_unavailable(&e);
                if !upstream {
                    flushes.release(&account, turn);
                }
                let outcome = if told_not_found(&e) {
                    Outcome::NotFound
                } else {
                    Outcome::Failed
                };
                return refused(outcome, e);
            }
            live.flush(&flush);
            if flush == Flush::Everything {
                self.services.artwork.forget_authorized();
                let event = crate::store::audit::NewAuditEvent {
                    actor: &account,
                    client: "app",
                    action: "catalog.flush",
                    target: Some(kind.as_str()),
                    outcome: "ok",
                };
                if let Err(e) = self.services.auth.store().record_audit(event).await {
                    tracing::error!(error = %e, "cannot record a flush in the audit list");
                }
            }
            flushes.count(kind, Outcome::Done);
            tracing::info!(
                target = kind.as_str(),
                "what was kept from Plex was flushed"
            );
            Ok(())
        })
        .await
    }
}

/// Whether a flush's lookup failing with `e` tells the client the item or
/// library is not found. Kept in step with the handler's wire mappers
/// (client/1's `flush_lookup_error` and `catalog_error`): the outcome
/// counted is the answer given; the handler's tests hold it to them.
#[doc(hidden)]
pub fn told_not_found(e: &CatalogServiceError) -> bool {
    match e {
        CatalogServiceError::NotFound(_) => true,
        CatalogServiceError::FlushLookup(e) => lookup_not_found(e),
        CatalogServiceError::Catalog(e) => matches!(
            e,
            CatalogError::NotFound(_)
                | CatalogError::ForeignId(_)
                | CatalogError::NotServed(_)
                | CatalogError::NotPlayable(_)
        ),
        _ => false,
    }
}

/// Whether a flush's lookup failing with `e` tells the client the
/// library is unavailable: Plex, or the file, did not answer.
#[doc(hidden)]
pub fn told_unavailable(e: &CatalogServiceError) -> bool {
    match e {
        CatalogServiceError::FlushLookup(e) => {
            !lookup_not_found(e) && !matches!(e, CatalogError::NotSetUp)
        }
        CatalogServiceError::Catalog(e) => matches!(
            e,
            CatalogError::MediaFileUnavailable(_)
                | CatalogError::Unreachable { .. }
                | CatalogError::Backend { .. }
        ),
        _ => false,
    }
}

/// An item to flush that is not there, or not served: not found alike.
fn lookup_not_found(e: &CatalogError) -> bool {
    matches!(
        e,
        CatalogError::NotFound(_) | CatalogError::ForeignId(_) | CatalogError::NotServed(_)
    )
}
