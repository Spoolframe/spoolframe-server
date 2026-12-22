//! Who may see each source (P9-12), as the store keeps it
//! ([`crate::store::sources`]), held in memory for each request to read.
//!
//! The rules:
//!
//! - An admin sees every source.
//! - A source shared with everyone is seen by every account here, guests
//!   (portable accounts) too.
//! - A source narrowed to some people is seen by them only.
//! - A source with no row is everyone's: one added by editing the config
//!   file, until the catalog's replace adds its row.
//! - A paired server's user is governed by its pair's grants, never here.
//!
//! Narrowing hides, never deletes: a person's watch state, playlists and
//! plays of a hidden source's items stay, and come back if it is shared
//! with them again.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use parking_lot::RwLock;
use spoolframe_types::LibraryId;

use crate::catalog::LiveCatalog;
use crate::principal::{Actor, Principal};
use crate::store::sources::SourceSharing;
use crate::store::{Store, StoreError};

/// Whose libraries a sharing change touched, for `LibrariesChanged`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Affected {
    /// Everyone here but the admins: a source was shared with or taken
    /// from everyone.
    Everyone,
    /// These people.
    Some(Vec<Principal>),
}

/// The sharing of every source with a row, in memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rules(HashMap<String, Rule>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    everyone: bool,
    people: HashSet<String>,
}

impl Rules {
    pub fn from_rows(rows: Vec<SourceSharing>) -> Self {
        Self(
            rows.into_iter()
                .map(|row| {
                    (
                        row.source,
                        Rule {
                            everyone: row.everyone,
                            people: row.people.into_iter().collect(),
                        },
                    )
                })
                .collect(),
        )
    }

    /// Every source with a row, by its id.
    fn sources(&self) -> impl Iterator<Item = LibraryId> + '_ {
        self.0.keys().filter_map(|source| source.parse().ok())
    }

    /// Whether `principal` may see `source`, by its rule alone.
    fn sees(&self, source: &LibraryId, principal: &str) -> bool {
        self.0
            .get(&source.to_string())
            .is_none_or(|rule| rule.everyone || rule.people.contains(principal))
    }

    /// Of `sources`, those hidden from `actor`.
    pub fn hidden<'a>(
        &self,
        sources: impl IntoIterator<Item = &'a LibraryId>,
        actor: &Actor,
    ) -> BTreeSet<LibraryId> {
        if actor.admin || matches!(actor.principal, Principal::RemoteUser { .. }) {
            return BTreeSet::new();
        }
        let principal = actor.principal.to_string();
        sources
            .into_iter()
            .filter(|source| !self.sees(source, &principal))
            .cloned()
            .collect()
    }
}

/// Who `before` and `after`, one source's sharing, differ for.
fn affected(before: Option<&Rule>, everyone: bool, people: &BTreeSet<String>) -> Affected {
    let (was_everyone, had) = match before {
        Some(rule) => (rule.everyone, rule.people.clone()),
        None => (true, HashSet::new()),
    };
    if was_everyone != everyone {
        return Affected::Everyone;
    }
    if everyone {
        return Affected::Some(Vec::new());
    }
    let now: HashSet<String> = people.iter().cloned().collect();
    let mut moved: Vec<&String> = had.symmetric_difference(&now).collect();
    moved.sort();
    Affected::Some(moved.into_iter().filter_map(|p| p.parse().ok()).collect())
}

/// The sources' sharing now, and who is told of its changes.
pub struct Sharing {
    store: Store,
    /// The libraries configured are the sources; `None` (tests with a
    /// fake catalog) has none to hide.
    catalog: Option<Arc<LiveCatalog>>,
    rules: RwLock<Rules>,
    /// Held across each write and the reload after it (review of P9-12),
    /// so an older snapshot of the rows never replaces a newer one.
    writing: tokio::sync::Mutex<()>,
    changed: tokio::sync::broadcast::Sender<Affected>,
}

impl std::fmt::Debug for Sharing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sharing")
            .field("rules", &self.rules)
            .finish_non_exhaustive()
    }
}

impl Sharing {
    /// The sharing kept in `store`, of the sources `catalog` serves.
    pub async fn load(
        store: Store,
        catalog: Option<Arc<LiveCatalog>>,
    ) -> Result<Arc<Self>, StoreError> {
        let rules = Rules::from_rows(store.source_sharing().await?);
        Ok(Arc::new(Self {
            store,
            catalog,
            rules: RwLock::new(rules),
            writing: tokio::sync::Mutex::new(()),
            changed: tokio::sync::broadcast::Sender::new(16),
        }))
    }

    /// The sources configured now, each by its id.
    pub fn sources(&self) -> Vec<LibraryId> {
        self.catalog
            .as_ref()
            .and_then(|c| c.composite())
            .and_then(|c| {
                c.configured()
                    .map(|served| served.iter().map(|s| s.library.id.clone()).collect())
            })
            .unwrap_or_default()
    }

    /// The name of the Plex server each source configured now is on: what
    /// a meta library's sources are shown with. While libraries are not
    /// chosen, every library is the first server's.
    pub async fn server_names(&self) -> HashMap<LibraryId, String> {
        let Some(composite) = self.catalog.as_ref().and_then(|c| c.composite()) else {
            return HashMap::new();
        };
        let Some(served) = composite.configured() else {
            return HashMap::new();
        };
        let servers: HashMap<String, String> = composite.server_names().await.into_iter().collect();
        served
            .iter()
            .filter_map(|s| Some((s.library.id.clone(), servers.get(&s.server)?.clone())))
            .collect()
    }

    /// The name of the first Plex server, for a library of a server whose
    /// libraries are not chosen; named as [`Self::server_names`] are.
    pub async fn first_server_name(&self) -> Option<String> {
        let composite = self.catalog.as_ref()?.composite()?;
        Some(composite.server_name(composite.first()).await)
    }

    /// The sources hidden from `actor` now: of those configured, and of
    /// every source with a row, so a row holds whichever sources are
    /// configured. Hiding one that is not served hides nothing.
    pub fn hidden_from(&self, actor: &Actor) -> BTreeSet<LibraryId> {
        let mut sources: BTreeSet<LibraryId> = self.sources().into_iter().collect();
        let rules = self.rules.read();
        sources.extend(rules.sources());
        rules.hidden(&sources, actor)
    }

    /// Who is told when a source's sharing changes.
    pub fn changes(&self) -> tokio::sync::broadcast::Receiver<Affected> {
        self.changed.subscribe()
    }

    /// Every source's sharing that has a row.
    pub async fn rows(&self) -> Result<Vec<SourceSharing>, StoreError> {
        self.store.source_sharing().await
    }

    /// Give each source configured now a row, shared with everyone, if it
    /// has none: what follows each replace of the catalog.
    pub async fn add_new_sources(&self) -> Result<(), StoreError> {
        let sources: Vec<String> = self.sources().iter().map(ToString::to_string).collect();
        let _writing = self.writing.lock().await;
        let added = self.store.add_sources(&sources).await?;
        if !added.is_empty() {
            tracing::info!(sources = ?added, "new sources are shared with everyone");
            self.reload_held().await?;
        }
        Ok(())
    }

    /// Set `source`'s sharing, by `by`, and tell whoever it touched.
    pub async fn set(
        &self,
        source: &LibraryId,
        everyone: bool,
        people: &BTreeSet<String>,
        by: &str,
    ) -> Result<Affected, StoreError> {
        let id = source.to_string();
        let _writing = self.writing.lock().await;
        let before = self.rules.read().0.get(&id).cloned();
        self.store
            .set_source_sharing(&id, everyone, people, by)
            .await?;
        self.reload_held().await?;
        let affected = affected(before.as_ref(), everyone, people);
        if affected != Affected::Some(Vec::new()) {
            // No one listening is no one to tell.
            let _ = self.changed.send(affected.clone());
        }
        Ok(affected)
    }

    /// Put `source`'s sharing back as `row` was (`None`: no row, so
    /// everyone's once served), after an add it was written for failed.
    pub async fn restore(
        &self,
        source: &LibraryId,
        row: Option<&SourceSharing>,
    ) -> Result<(), StoreError> {
        let _writing = self.writing.lock().await;
        self.store
            .restore_source_sharing(&source.to_string(), row)
            .await?;
        self.reload_held().await
    }

    /// Read the rows again: after a person was deleted, or their access
    /// removed, which takes their grants out of the store.
    pub async fn reload(&self) -> Result<(), StoreError> {
        let _writing = self.writing.lock().await;
        self.reload_held().await
    }

    /// [`Sharing::reload`], `writing` held by the caller.
    async fn reload_held(&self) -> Result<(), StoreError> {
        let rules = Rules::from_rows(self.store.source_sharing().await?);
        *self.rules.write() = rules;
        Ok(())
    }

    /// Add rows for new sources now and after each replace of the catalog,
    /// and read the rows again whenever sessions may have ended: a user
    /// deleted, or a guest's access removed or left, takes their grants
    /// out of the store (review of P9-12). Until the store is gone.
    pub async fn follow_catalog(self: Arc<Self>) {
        let mut ended = self.store.sessions_ended();
        let mut changes = self.catalog.as_ref().map(|c| c.changes());
        if let Err(e) = self.add_new_sources().await {
            tracing::warn!(error = %e, "cannot add rows for new sources");
        }
        loop {
            let replaced = async {
                match &mut changes {
                    Some(changes) => changes.changed().await.is_ok(),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                live = replaced => {
                    if !live {
                        return;
                    }
                    if let Err(e) = self.add_new_sources().await {
                        tracing::warn!(error = %e, "cannot add rows for new sources");
                    }
                }
                live = ended.changed() => {
                    if live.is_err() {
                        return;
                    }
                    if let Err(e) = self.reload().await {
                        tracing::warn!(error = %e, "cannot read the sources' sharing again");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::users::LocalUserId;

    fn id(text: &str) -> LibraryId {
        text.parse().unwrap()
    }

    fn local(n: u8) -> Principal {
        Principal::LocalUser(
            uuid::Uuid::from_bytes([n; 16])
                .hyphenated()
                .to_string()
                .parse::<LocalUserId>()
                .unwrap(),
        )
    }

    fn actor(principal: Principal, admin: bool) -> Actor {
        Actor {
            principal,
            admin,
            federated: false,
        }
    }

    fn rules(rows: &[(&str, bool, &[Principal])]) -> Rules {
        Rules::from_rows(
            rows.iter()
                .map(|(source, everyone, people)| SourceSharing {
                    source: (*source).to_owned(),
                    everyone: *everyone,
                    people: people.iter().map(ToString::to_string).collect(),
                    changed: None,
                })
                .collect(),
        )
    }

    #[test]
    fn a_narrowed_source_is_hidden_from_all_but_its_people_and_the_admins() {
        let (carol, dave) = (local(1), local(2));
        let rules = rules(&[("plex:1", true, &[]), ("plex:2", false, &[carol])]);
        let sources = [id("plex:1"), id("plex:2"), id("plex:3")];
        assert!(rules.hidden(&sources, &actor(carol, false)).is_empty());
        assert_eq!(
            rules.hidden(&sources, &actor(dave, false)),
            BTreeSet::from([id("plex:2")])
        );
        assert!(rules.hidden(&sources, &actor(dave, true)).is_empty());
    }

    /// Everyone is guests too; a narrowed source is hidden from a guest
    /// not named, as from anyone.
    #[test]
    fn everyone_includes_guests() {
        let guest = Principal::PortableUser("f".repeat(64).parse().unwrap());
        let rules = rules(&[("plex:1", true, &[]), ("plex:2", false, &[local(1)])]);
        let sources = [id("plex:1"), id("plex:2")];
        assert_eq!(
            rules.hidden(&sources, &actor(guest, false)),
            BTreeSet::from([id("plex:2")])
        );
    }

    /// A paired server's user is governed by its pair's grants alone.
    #[test]
    fn a_paired_server_s_user_is_not_governed_here() {
        let remote: Principal = "remote:mzxw6ytbojtg633c:0192f1c4-5b6e-7a3d-9c41-2e8f7b6a5d4c"
            .parse()
            .unwrap();
        let rules = rules(&[("plex:2", false, &[])]);
        assert!(
            rules
                .hidden(&[id("plex:2")], &actor(remote, false))
                .is_empty()
        );
    }

    #[test]
    fn a_source_with_no_row_is_everyone_s() {
        assert!(
            Rules::default()
                .hidden(&[id("plex:cabin:3")], &actor(local(1), false))
                .is_empty()
        );
    }

    #[test]
    fn a_change_touches_everyone_or_the_people_it_moves() {
        let (carol, dave) = (local(1), local(2));
        let people = |ps: &[Principal]| ps.iter().map(ToString::to_string).collect();
        let narrowed = Rule {
            everyone: false,
            people: [carol.to_string()].into(),
        };
        assert_eq!(affected(None, false, &people(&[carol])), Affected::Everyone);
        assert_eq!(
            affected(Some(&narrowed), true, &people(&[])),
            Affected::Everyone
        );
        assert_eq!(
            affected(Some(&narrowed), false, &people(&[dave])),
            Affected::Some(vec![carol, dave])
        );
    }

    /// A narrowed source is hidden while no libraries are configured as
    /// while some are.
    #[tokio::test]
    async fn a_narrowed_source_is_hidden_with_no_libraries_configured() {
        let store = crate::store::test_helpers::test_store("sharing-unconfigured").await;
        let sharing = Sharing::load(store.clone(), None).await.unwrap();
        let (carol, dave) = (local(1), local(2));
        let kids = id("plex:2");
        sharing
            .set(&kids, false, &[carol.to_string()].into(), "root")
            .await
            .unwrap();
        assert!(sharing.sources().is_empty());
        assert_eq!(
            sharing.hidden_from(&actor(dave, false)),
            BTreeSet::from([kids])
        );
        assert!(sharing.hidden_from(&actor(carol, false)).is_empty());
        assert!(sharing.hidden_from(&actor(dave, true)).is_empty());
    }

    /// Review of P9-12: a guest whose access is removed loses the
    /// sources picked for them, in the store and in memory, so an invite
    /// that lets them back in gives them only what is everyone's.
    #[tokio::test]
    async fn a_guest_let_back_in_does_not_regain_old_grants() {
        let store = crate::store::test_helpers::test_store("sharing-guest-back").await;
        let portable: spoolframe_protocol::portable::PortableUserId =
            "a".repeat(64).parse().unwrap();
        let guest = Principal::PortableUser(portable);
        store.grant_portable(portable, None, None).await.unwrap();
        let sharing = Sharing::load(store.clone(), None).await.unwrap();
        tokio::spawn(sharing.clone().follow_catalog());
        let kids = id("plex:2");
        sharing
            .set(&kids, false, &[guest.to_string()].into(), "root")
            .await
            .unwrap();
        let sees = |sharing: &Sharing| sharing.rules.read().sees(&kids, &guest.to_string());
        assert!(sees(&sharing));
        store.revoke_grant(portable).await.unwrap();
        store.grant_portable(portable, None, None).await.unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while sees(&sharing) && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!sees(&sharing), "let back in, the guest still sees Kids");
        let rows = store.source_sharing().await.unwrap();
        assert!(rows.iter().all(|r| r.people.is_empty()), "{rows:?}");
    }
}
