//! Sharing per source and Plex watch sync per person (P9-12): what the
//! Libraries, Sharing and Plex servers pages read and change.

use std::collections::{BTreeSet, HashMap, HashSet};

use spoolframe_admin_api::{
    LibrariesOverview, PlexServerDirection, SharedPair, SharedPerson, SourceSharing,
    SourceSharingChange, SyncDirection, error_code,
};
use spoolframe_types::LibraryId;

use super::{AdminApi, IntoRpc, error, internal};
use crate::principal::Principal;
use crate::sharing::Sharing;
use crate::store::federation::PeerId;

impl AdminApi {
    /// Who each source is shared with, or why there is no telling.
    fn sharing(&self) -> super::RpcResult<&Sharing> {
        self.sharing.as_deref().ok_or_else(|| {
            error(
                error_code::NOT_CONFIGURED,
                "this server does not share sources per person",
            )
        })
    }

    /// The paired servers each source is granted to, by source, while
    /// federation is on: the live pairs' live grants.
    async fn pairs_by_source(&self) -> super::RpcResult<HashMap<String, Vec<SharedPair>>> {
        let mut by_source: HashMap<String, Vec<SharedPair>> = HashMap::new();
        let Some(federation) = self.federation.as_deref() else {
            return Ok(by_source);
        };
        for peer in federation.peers().await.map_err(internal)? {
            if !peer.live() {
                continue;
            }
            let name = peer.alias.clone().unwrap_or(peer.display_name.clone());
            for grant in federation.grants(&peer.id).await.map_err(internal)? {
                if grant.revoked_at.is_some() {
                    continue;
                }
                by_source
                    .entry(grant.library.to_string())
                    .or_default()
                    .push(SharedPair {
                        peer: peer.id.clone().into(),
                        name: name.clone(),
                    });
            }
        }
        Ok(by_source)
    }

    /// `principal` as a person a source is narrowed to: with their
    /// username and display name when they are an account here.
    async fn shared_person(&self, principal: &str) -> super::RpcResult<SharedPerson> {
        let account = match principal.parse::<Principal>() {
            Ok(Principal::LocalUser(id)) => self
                .auth
                .store()
                .user_by_id(id)
                .await
                .map_err(IntoRpc::into_rpc)?,
            _ => None,
        };
        Ok(SharedPerson {
            principal: principal.to_owned(),
            username: account.as_ref().map(|a| a.username.clone()),
            display_name: account.and_then(|a| a.display_name),
        })
    }

    /// Each source's sharing, as the store keeps it: everyone's when it
    /// has no row.
    async fn source_sharing_of(
        &self,
        source: &str,
        rows: &[crate::store::sources::SourceSharing],
        pairs: &HashMap<String, Vec<SharedPair>>,
    ) -> super::RpcResult<SourceSharing> {
        let row = rows.iter().find(|r| r.source == source);
        let mut people = Vec::new();
        for principal in row.map(|r| r.people.iter()).into_iter().flatten() {
            people.push(self.shared_person(principal).await?);
        }
        Ok(SourceSharing {
            everyone: row.is_none_or(|r| r.everyone),
            people,
            pairs: pairs.get(source).cloned().unwrap_or_default(),
            changed_by: row.and_then(|r| r.changed.as_ref().map(|(by, _)| by.clone())),
            changed_at: row.and_then(|r| r.changed.as_ref().map(|(_, at)| *at)),
        })
    }

    /// Fill in each library's sharing in `overview`; left `None` on a
    /// server without the sharing service.
    pub(super) async fn with_sharing(
        &self,
        overview: &mut LibrariesOverview,
    ) -> super::RpcResult<()> {
        let Some(sharing) = self.sharing.as_deref() else {
            return Ok(());
        };
        let rows = sharing.rows().await.map_err(internal)?;
        let pairs = self.pairs_by_source().await?;
        for library in &mut overview.libraries {
            library.sharing = Some(self.source_sharing_of(&library.id, &rows, &pairs).await?);
        }
        Ok(())
    }

    /// `text` as a principal: one already (`local:<uuid>`), or the
    /// username of an account here.
    async fn principal_named(&self, text: &str) -> super::RpcResult<String> {
        if let Ok(principal) = text.parse::<Principal>() {
            return Ok(principal.to_string());
        }
        let user = self
            .auth
            .store()
            .user_by_name(text)
            .await
            .map_err(IntoRpc::into_rpc)?
            .ok_or_else(|| error(error_code::INVALID_INPUT, format!("no user {text}")))?;
        Ok(Principal::LocalUser(user.id).to_string())
    }

    /// Share `source` as `change` says, by `by`: its people, then its
    /// pairs, when it names them. The sharing it has now.
    pub(super) async fn set_source_sharing(
        &self,
        source: &str,
        change: SourceSharingChange,
        by: &str,
    ) -> super::RpcResult<SourceSharing> {
        let sharing = self.sharing()?;
        let id: LibraryId = source
            .parse()
            .map_err(|_| error(error_code::INVALID_INPUT, format!("no source {source}")))?;
        if !sharing.sources().contains(&id) {
            return Err(error(
                error_code::INVALID_INPUT,
                format!("{source} is not one of this server's sources"),
            ));
        }
        let people = self.principals_of(&change.people).await?;
        self.check_pairs(change.pairs.as_deref()).await?;
        if let Some(pairs) = &change.pairs {
            self.set_pairs(&id, pairs, by).await?;
        }
        sharing
            .set(&id, change.everyone, &people, by)
            .await
            .map_err(internal)?;
        let rows = sharing.rows().await.map_err(internal)?;
        let pairs = self.pairs_by_source().await?;
        self.source_sharing_of(source, &rows, &pairs).await
    }

    /// Each of `people` as a principal: refused, before anything changes,
    /// for anyone not here.
    pub(super) async fn principals_of(
        &self,
        people: &[String],
    ) -> super::RpcResult<BTreeSet<String>> {
        let mut principals = BTreeSet::new();
        for person in people {
            principals.insert(self.principal_named(person).await?);
        }
        Ok(principals)
    }

    /// `pairs`, refused before anything changes: any named while
    /// federation is off, as none can be granted, and any that is not a
    /// live pair now.
    pub(super) async fn check_pairs(&self, pairs: Option<&[String]>) -> super::RpcResult<()> {
        let Some(pairs) = pairs.filter(|p| !p.is_empty()) else {
            return Ok(());
        };
        let federation = self.federation()?;
        let live: HashSet<String> = federation
            .peers()
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|p| p.live())
            .map(|p| p.id.into())
            .collect();
        if let Some(unknown) = pairs.iter().find(|p| !live.contains(p.as_str())) {
            return Err(error(
                error_code::NO_SUCH_PEER,
                format!("no paired server {unknown}"),
            ));
        }
        Ok(())
    }

    /// Grant source `id` to exactly `pairs` of the live pairs, by `by`;
    /// none while federation is off. Every pair is checked live, and the
    /// source served when it is granted to any, before any grant changes;
    /// the grants change in one store transaction.
    pub(super) async fn set_pairs(
        &self,
        id: &LibraryId,
        pairs: &[String],
        by: &str,
    ) -> super::RpcResult<()> {
        self.check_pairs(Some(pairs)).await?;
        if let Some(federation) = self.federation.as_deref() {
            let wanted: BTreeSet<PeerId> = pairs.iter().cloned().map(PeerId::from).collect();
            let wanted: Vec<PeerId> = wanted.into_iter().collect();
            federation
                .set_shared_with(id, &wanted, by)
                .await
                .map_err(super::federation::share_error)?;
        }
        Ok(())
    }

    /// Add section `section` of Plex server `server` as a source shared
    /// as `change` says, by `by`. A source not served yet is shared with
    /// no pair: any grant of its id in the store is revoked before it is
    /// served. Its sharing is written before the catalog serves it
    /// (review: a narrowed add never shows to everyone, even for a
    /// moment), and put back if the add fails; its pairs are granted once
    /// it is served.
    pub(super) async fn add_shared(
        &self,
        settings: &std::sync::Arc<super::RuntimeSettings>,
        server: &str,
        section: &str,
        name: Option<&str>,
        change: SourceSharingChange,
        by: &str,
    ) -> super::RpcResult<String> {
        // Its caller runs it all to its end in a task of its own
        // (`library_add`), the add with it.
        let _sources = settings.changing_sources().await;
        let source = crate::libraries::source_id(server, section);
        let id: LibraryId = source
            .parse()
            .map_err(|_| error(error_code::INVALID_INPUT, format!("no source {source}")))?;
        let sharing = self.sharing.as_deref();
        // Served already: the add refuses it, and its sharing is not ours
        // to touch.
        if sharing.is_some_and(|s| s.sources().contains(&id)) {
            return Err(error(
                error_code::INVALID_INPUT,
                format!("{source} is a library already"),
            ));
        }
        let people = self.principals_of(&change.people).await?;
        self.check_pairs(change.pairs.as_deref()).await?;
        // While no libraries are chosen, the first server's sections are
        // served already, and the add refuses them.
        let chosen = settings
            .layers()
            .config()
            .map_err(internal)?
            .libraries
            .is_some();
        if chosen || server != crate::config::FIRST_PLEX_SERVER {
            self.drop_grants(|library| *library == id, by).await?;
        }
        let add = || settings.library_add(server, section, name, by);
        let Some(sharing) = sharing else {
            add().await?;
            if let Some(pairs) = change.pairs.as_deref().filter(|p| !p.is_empty()) {
                self.wait_for_source(&source).await;
                self.set_pairs(&id, pairs, by).await?;
            }
            return Ok(source);
        };
        let before = sharing
            .rows()
            .await
            .map_err(internal)?
            .into_iter()
            .find(|r| r.source == source);
        sharing
            .set(&id, change.everyone, &people, by)
            .await
            .map_err(internal)?;
        if let Err(e) = add().await {
            if let Err(undo) = sharing.restore(&id, before.as_ref()).await {
                tracing::warn!(error = %undo, source, "cannot put back the sharing of a source not added");
            }
            return Err(e.into());
        }
        if let Some(pairs) = change.pairs.as_deref().filter(|p| !p.is_empty()) {
            // A pair's sync finds the source once it is served.
            self.wait_for_source(&source).await;
            self.set_pairs(&id, pairs, by).await?;
        }
        Ok(source)
    }

    /// Revoke every pair's grant of each library `removed` picks, by `by`:
    /// what removing a source, or a Plex server with its sources, does to
    /// its pairs, and what adding a source starts from. While federation
    /// is off, the grants are revoked in the store.
    pub(super) async fn drop_grants(
        &self,
        removed: impl Fn(&LibraryId) -> bool,
        by: &str,
    ) -> super::RpcResult<()> {
        let store = self.auth.store();
        for peer in store.federation_peers().await.map_err(internal)? {
            for grant in store.live_grants(&peer.id).await.map_err(internal)? {
                if !removed(&grant.library) {
                    continue;
                }
                match self.federation.as_deref() {
                    Some(federation) => {
                        federation
                            .unshare(&peer.id, &grant.library, by)
                            .await
                            .map_err(internal)?;
                    }
                    None => {
                        store
                            .revoke_library_grant(&peer.id, &grant.library)
                            .await
                            .map_err(internal)?;
                        tracing::info!(
                            peer = %peer.id,
                            library = %grant.library,
                            by,
                            "a library is no longer shared with a paired server"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// Held while what is served or shared changes
    /// ([`super::RuntimeSettings::changing_sources`]), on a server that
    /// changes its settings at run time.
    pub(super) async fn changing_sources(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        match &self.settings {
            Some(settings) => Some(settings.changing_sources().await),
            None => None,
        }
    }

    /// Every live pair's id, while federation is on: what a new source is
    /// shared with when the admin does not say (owner's rule: every pair).
    pub(super) async fn live_pairs(&self) -> super::RpcResult<Option<Vec<String>>> {
        let Some(federation) = self.federation.as_deref() else {
            return Ok(None);
        };
        Ok(Some(
            federation
                .peers()
                .await
                .map_err(internal)?
                .into_iter()
                .filter(|p| p.live())
                .map(|p| p.id.into())
                .collect(),
        ))
    }

    /// Wait, a few seconds at most, for the catalog to serve `source`: a
    /// library just added is served once the settings' replace lands.
    pub(super) async fn wait_for_source(&self, source: &str) {
        let Some(sharing) = self.sharing.as_deref() else {
            return;
        };
        let Ok(id) = source.parse::<LibraryId>() else {
            return;
        };
        for _ in 0..100 {
            if sharing.sources().contains(&id) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// The Plex servers configured now, by id.
    fn plex_server_ids(&self) -> Vec<String> {
        self.plex
            .composite()
            .map(|c| c.servers().iter().map(|s| s.id.clone()).collect())
            .unwrap_or_default()
    }

    /// The Plex servers configured now: each one's id, and its name as
    /// everywhere else ([`crate::catalog::Composite::server_name`]).
    pub(super) async fn plex_server_names(&self) -> Vec<(String, String)> {
        match self.plex.composite() {
            Some(composite) => composite.server_names().await,
            None => Vec::new(),
        }
    }

    /// `principal`'s direction on each of `servers` (id, name).
    pub(super) async fn directions_of(
        &self,
        principal: Principal,
        servers: &[(String, String)],
    ) -> super::RpcResult<Vec<PlexServerDirection>> {
        let chosen = self
            .auth
            .store()
            .plex_sync_directions(principal)
            .await
            .map_err(internal)?;
        Ok(servers
            .iter()
            .map(|(server, server_name)| PlexServerDirection {
                direction: chosen
                    .get(&server.as_str().into())
                    .copied()
                    .unwrap_or(SyncDirection::Both),
                server: server.clone(),
                server_name: server_name.clone(),
            })
            .collect())
    }

    /// Sync `principal`'s watch state `direction` on `server`.
    pub(super) async fn set_direction(
        &self,
        principal: Principal,
        server: &str,
        direction: SyncDirection,
    ) -> super::RpcResult<()> {
        if !self.plex_server_ids().iter().any(|id| id == server) {
            return Err(error(
                error_code::INVALID_INPUT,
                format!("there is no Plex server {server}"),
            ));
        }
        self.auth
            .store()
            .set_plex_sync_direction(principal, &server.into(), direction)
            .await
            .map_err(internal)
    }
}
