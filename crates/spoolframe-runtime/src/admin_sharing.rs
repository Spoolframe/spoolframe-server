//! Sharing per source and Plex watch sync per person (P9-12): what the
//! Libraries, Sharing and Plex servers pages read and change.

use std::collections::{BTreeSet, HashMap};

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
        self.check_pairs(change.pairs.as_deref())?;
        if let Some(pairs) = &change.pairs {
            self.set_pairs(source, &id, pairs, by).await?;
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

    /// Pairs named while federation is off: none can be granted, so it is
    /// refused before anything changes.
    pub(super) fn check_pairs(&self, pairs: Option<&[String]>) -> super::RpcResult<()> {
        if pairs.is_some_and(|p| !p.is_empty()) {
            self.federation()?;
        }
        Ok(())
    }

    /// Grant `source` to exactly `pairs` of the live pairs, by `by`; none
    /// while federation is off.
    pub(super) async fn set_pairs(
        &self,
        source: &str,
        id: &LibraryId,
        pairs: &[String],
        by: &str,
    ) -> super::RpcResult<()> {
        if self.federation.is_some() || !pairs.is_empty() {
            let federation = self.federation()?;
            let wanted: BTreeSet<&str> = pairs.iter().map(String::as_str).collect();
            let granted = self
                .pairs_by_source()
                .await?
                .remove(source)
                .unwrap_or_default();
            for pair in &granted {
                if !wanted.contains(pair.peer.as_str()) {
                    federation
                        .unshare(&PeerId::from(pair.peer.clone()), id, by)
                        .await
                        .map_err(internal)?;
                }
            }
            for peer in wanted {
                if !granted.iter().any(|p| p.peer == peer) {
                    federation
                        .share(&PeerId::from(peer.to_owned()), std::slice::from_ref(id), by)
                        .await
                        .map_err(super::federation::share_error)?;
                }
            }
        }
        Ok(())
    }

    /// Add section `section` of Plex server `server` as a source shared
    /// as `change` says, by `by`. Its sharing is written before the
    /// catalog serves it (review: a narrowed add never shows to everyone,
    /// even for a moment), and put back if the add fails; its pairs are
    /// granted once it is served.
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
        let add = || settings.library_add(server, section, name, by);
        let Some(sharing) = self.sharing.as_deref() else {
            return Ok(add().await?);
        };
        let source = crate::libraries::source_id(server, section);
        let id: LibraryId = source
            .parse()
            .map_err(|_| error(error_code::INVALID_INPUT, format!("no source {source}")))?;
        // Served already: the add refuses it, and its sharing is not ours
        // to touch.
        if sharing.sources().contains(&id) {
            return Err(error(
                error_code::INVALID_INPUT,
                format!("{source} is a library already"),
            ));
        }
        let people = self.principals_of(&change.people).await?;
        self.check_pairs(change.pairs.as_deref())?;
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
        if let Some(pairs) = &change.pairs
            && !pairs.is_empty()
        {
            // A pair's sync finds the source once it is served.
            self.wait_for_source(&source).await;
            self.set_pairs(&source, &id, pairs, by).await?;
        }
        Ok(source)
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
