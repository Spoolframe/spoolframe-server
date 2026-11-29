//! Whose catalog a call is served from (P9-12): the sources hidden from
//! the person a request is for, carried with the request's task.
//!
//! A client's request reaches the catalog through many services (watch
//! state, playlists, artwork, playback, downloads), each holding the one
//! live catalog. Rather than hand each of them a narrowed view, the
//! request runs [`within`] the person's hidden sources, and the live
//! catalog serves every call made in it from the view without them
//! ([`super::LiveCatalog`]). Outside any request (the admin, background
//! work, a paired server's sync) nothing is hidden.
//!
//! A task spawned from a request does not carry it: tokio's task-locals
//! stay with the task that set them. Work spawned on a person's behalf
//! that reads the catalog wraps its future in [`carry`] at the spawn site.
//! Work that outlives a request, or is shared between people, is served
//! the whole catalog ([`whole`]) and must filter what it hands back
//! itself, as All's tracks do.
//!
//! [`carry`] fails closed: called where no request is in progress, the
//! work it wraps has lost whose it is. A debug or test build panics; a
//! release build logs it and serves that work nothing.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;

use spoolframe_types::LibraryId;

/// Whose catalog the work in a task is served.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Scope {
    /// A person's request: the sources hidden from them, if any.
    Person(Option<Arc<BTreeSet<LibraryId>>>),
    /// Work shared between people, which filters what it hands each.
    Whole,
    /// Work on someone's behalf that lost whose it is: served nothing.
    Nothing,
}

tokio::task_local! {
    static SCOPE: Scope;
}

/// Whether [`carry`] outside a request panics, rather than serving the
/// work nothing: in debug and test builds, where a test finds the spawn
/// site that lost it.
const STRICT: bool = cfg!(any(debug_assertions, feature = "test-support"));

/// Run `f` with `hidden` hidden from every catalog call it makes; none
/// hidden runs it on the whole catalog.
pub async fn within<F: Future>(hidden: BTreeSet<LibraryId>, f: F) -> F::Output {
    let hidden = (!hidden.is_empty()).then(|| Arc::new(hidden));
    SCOPE.scope(Scope::Person(hidden), f).await
}

/// Run `f` on the whole catalog, whoever's request it is in: for work
/// shared between people, which filters what it hands each one itself.
pub async fn whole<F: Future>(f: F) -> F::Output {
    SCOPE.scope(Scope::Whole, f).await
}

/// `f`, to be run on a task of its own, served as the request this is
/// called in is: for work spawned on a person's behalf that reads the
/// catalog. Wrap the future at the spawn site, while the request's scope
/// is still at hand: `tokio::spawn(scope::carry(work))`.
///
/// Called where no request is in progress, the work has lost whose it
/// is: a debug or test build panics, and a release build logs a warning
/// and serves it nothing (every call is `NotSetUp`).
pub fn carry<F: Future>(f: F) -> impl Future<Output = F::Output> {
    carry_as(STRICT, f)
}

/// [`carry`], panicking outside a request only if `strict`.
pub(super) fn carry_as<F: Future>(strict: bool, f: F) -> impl Future<Output = F::Output> {
    let scope = SCOPE.try_with(Clone::clone).unwrap_or_else(|_| {
        assert!(
            !strict,
            "catalog::scope::carry outside a request: the work spawned here \
             would read the catalog as nobody's (P9-12)"
        );
        tracing::warn!(
            "work spawned on a person's behalf lost whose it is; it is served no catalog"
        );
        Scope::Nothing
    });
    SCOPE.scope(scope, f)
}

/// The sources hidden from the request this runs in; `None` outside one,
/// or when nothing is hidden. Work that lost its request ([`carry`])
/// hides everything: see [`serves_nothing`].
pub fn hidden_now() -> Option<Arc<BTreeSet<LibraryId>>> {
    match SCOPE.try_with(Clone::clone) {
        Ok(Scope::Person(hidden)) => hidden,
        _ => None,
    }
}

/// Whether this runs in work that lost whose it is ([`carry`] outside a
/// request): the catalog serves it nothing.
pub fn serves_nothing() -> bool {
    SCOPE
        .try_with(|scope| *scope == Scope::Nothing)
        .unwrap_or(false)
}

/// The hidden sources as text, for a cache shared between people to key
/// its entries by: empty for the whole catalog, and never empty for work
/// served nothing, so it never takes the whole catalog's entries.
pub fn key_now() -> String {
    if serves_nothing() {
        return "!nothing".into();
    }
    hidden_now().map_or_else(String::new, |hidden| {
        hidden
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ids: &[&str]) -> BTreeSet<LibraryId> {
        ids.iter().map(|id| id.parse().unwrap()).collect()
    }

    #[tokio::test]
    async fn a_request_carries_its_hidden_sources_and_nothing_else_does() {
        assert_eq!(hidden_now(), None);
        let inside = within(set(&["plex:2"]), async {
            let seen = hidden_now();
            let whole = whole(async { hidden_now() }).await;
            (seen, whole, key_now())
        })
        .await;
        assert_eq!(inside.0.as_deref(), Some(&set(&["plex:2"])));
        assert_eq!(inside.1, None);
        assert_eq!(inside.2, "plex:2");
        assert_eq!(within(set(&[]), async { hidden_now() }).await, None);
        assert_eq!(key_now(), "");
    }

    #[tokio::test]
    async fn a_spawned_task_carries_the_request_s_scope_only_when_wrapped() {
        let (bare, carried) = within(set(&["plex:2"]), async {
            let bare = tokio::spawn(async { hidden_now() });
            let carried = tokio::spawn(carry(async { hidden_now() }));
            (bare.await.unwrap(), carried.await.unwrap())
        })
        .await;
        assert_eq!(bare, None, "tokio does not carry task-locals");
        assert_eq!(carried.as_deref(), Some(&set(&["plex:2"])));
    }

    #[tokio::test]
    async fn a_request_that_hides_nothing_is_still_a_request_to_carry() {
        let carried = within(set(&[]), async {
            tokio::spawn(carry(async { (hidden_now(), serves_nothing()) }))
                .await
                .unwrap()
        })
        .await;
        assert_eq!(carried, (None, false));
    }

    #[tokio::test]
    #[should_panic(expected = "carry outside a request")]
    async fn carrying_outside_a_request_panics_in_a_test_build() {
        drop(carry(async {}));
    }

    #[tokio::test]
    async fn carrying_outside_a_request_in_a_release_build_serves_nothing() {
        let (nothing, key) = carry_as(false, async { (serves_nothing(), key_now()) }).await;
        assert!(nothing);
        assert_ne!(key, "", "never the whole catalog's cache entries");
    }
}
