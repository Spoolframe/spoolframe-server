//! Sign in with Plex per user (P3-12): each user links their own Plex
//! account in My profile, with plex.tv's PIN flow, and their watch state
//! then syncs with that account.
//!
//! The account's token is kept as the user's secret
//! (`secrets/plex-account-<user id>`, with who plex.tv said it is), never
//! in a reply, a log line or a config layer. It reaches the whole Plex
//! account, so it is used only to read and write that user's watch state
//! and to list the account's servers. Unlinking deletes it.
//!
//! PX-04's single owner setting, `plex.watch_sync.user`, is the owner's
//! link made by the config: that user syncs with each Plex server's own
//! token, or none on a LAN PMS that lets clients in without one, exactly
//! as PX-04 did. A link made in My profile takes its place while it
//! exists.

use parking_lot::Mutex;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use spoolframe_admin_api::{PlexAccountServer, PlexLink};
use spoolframe_plex::account::{AccountError, Pin, PinState, PlexConnection, PlexResource, PlexTv};
use url::Url;

use crate::secrets::Secrets;
use crate::store::Store;
use crate::store::users::{LocalUserId, UserError, UserRecord};

/// A link made in My profile: the account's token and who it is.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountLink {
    pub token: String,
    pub username: Option<String>,
    pub email: Option<String>,
    /// Unix seconds.
    pub linked_at: i64,
}

impl std::fmt::Debug for AccountLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountLink")
            .field("token", &"<redacted>")
            .field("username", &self.username)
            .field("email", &self.email)
            .field("linked_at", &self.linked_at)
            .finish()
    }
}

/// How a user's state reaches Plex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    /// Their own Plex account, linked in My profile.
    Account(AccountLink),
    /// The config's owner (`plex.watch_sync.user`): each Plex server's own
    /// token.
    Owner,
}

impl Link {
    /// As the API shows it: never the token.
    pub fn shown(&self) -> PlexLink {
        match self {
            Link::Account(a) => PlexLink {
                username: a.username.clone(),
                email: a.email.clone(),
                by_config: false,
                linked_at: Some(a.linked_at),
            },
            Link::Owner => PlexLink {
                username: None,
                email: None,
                by_config: true,
                linked_at: None,
            },
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("not a PIN you began")]
    NotYourPin,
    /// [`MAX_LINK_BEGINS`] begun within the window.
    #[error("too many Plex sign-ins begun; wait a few minutes")]
    TooMany { retry_after: std::time::Duration },
    /// Unlinking what the config file links.
    #[error(
        "the server's config file links this account (plex.watch_sync.user); only that file \
         can unlink it"
    )]
    ByConfig,
    #[error(transparent)]
    PlexTv(#[from] AccountError),
    #[error("cannot keep the Plex link: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Users(#[from] UserError),
    #[error(transparent)]
    Store(#[from] crate::store::StoreError),
}

/// Where linking ends up after a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Linking {
    Waiting,
    Linked(Link),
    Expired,
}

/// Where plex.tv and its sign-in page are: the real ones, or stand-ins.
#[derive(Debug, Clone)]
pub struct PlexSite {
    pub api: Url,
    pub app: Url,
}

/// Every user's Plex link.
#[derive(Debug)]
pub struct PlexAccounts {
    secrets: Secrets,
    store: Store,
    site: PlexSite,
    /// `plex.watch_sync.user`, as the server started (a restart setting).
    owner: Option<LocalUserId>,
    /// The PINs begun, whose each is, and when.
    pins: Mutex<HashMap<u64, (LocalUserId, std::time::Instant)>>,
    /// When each user began their last links, for [`MAX_LINK_BEGINS`].
    begun: Mutex<HashMap<LocalUserId, std::collections::VecDeque<std::time::Instant>>>,
    /// The user whose link was made or removed, for the sync to start or
    /// stop their runs.
    changed: tokio::sync::broadcast::Sender<LocalUserId>,
}

/// The Plex links a user may begin in `LINK_BEGIN_WINDOW` (PX-09
/// finding 15): each asks plex.tv for a PIN, which the server keeps. A
/// person links once; a few is a page reloaded, or a PIN let expire.
pub const MAX_LINK_BEGINS: usize = 5;

/// How long a begun link counts against [`MAX_LINK_BEGINS`]: plex.tv's
/// PINs last 15 minutes.
const LINK_BEGIN_WINDOW: std::time::Duration = std::time::Duration::from_secs(15 * 60);

pub(crate) use crate::store::user_ids::secret_name;

impl PlexAccounts {
    pub fn new(secrets: Secrets, store: Store, site: PlexSite, owner: Option<LocalUserId>) -> Self {
        Self {
            secrets,
            store,
            site,
            owner,
            pins: Mutex::default(),
            begun: Mutex::default(),
            changed: tokio::sync::broadcast::Sender::new(16),
        }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The owner the config links, if any.
    pub fn owner(&self) -> Option<LocalUserId> {
        self.owner
    }

    /// Fires with each user whose link was made or removed.
    pub fn changes(&self) -> tokio::sync::broadcast::Receiver<LocalUserId> {
        self.changed.subscribe()
    }

    /// `user`'s link made in My profile, if any. One that cannot be read
    /// is an error (`InvalidData`), not none: for the config's owner,
    /// none would sync with the Plex servers' own tokens, another
    /// account's history. Its file is read and opened on the blocking
    /// pool.
    pub async fn account(&self, user: LocalUserId) -> std::io::Result<Option<AccountLink>> {
        let secrets = self.secrets.clone();
        blocking(move || read_account(&secrets, user)).await
    }

    /// How `user`'s state reaches Plex, if it does: their own account, or
    /// the config's owner link. Read on the blocking pool.
    pub async fn link(&self, user: LocalUserId) -> std::io::Result<Option<Link>> {
        let (secrets, owner) = (self.secrets.clone(), self.owner);
        blocking(move || read_link(&secrets, owner, user)).await
    }

    /// Every user, with their link as it reads: one that cannot be read
    /// is that user's error alone. The links are read on the blocking
    /// pool.
    pub async fn links(
        &self,
    ) -> Result<Vec<(UserRecord, std::io::Result<Option<Link>>)>, LinkError> {
        let users = self.store.list_users().await?;
        let (secrets, owner) = (self.secrets.clone(), self.owner);
        Ok(blocking(move || {
            Ok(users
                .into_iter()
                .map(|u| {
                    let link = read_link(&secrets, owner, u.id);
                    (u, link)
                })
                .collect())
        })
        .await?)
    }

    /// Every user, with their link. One whose link cannot be read, for
    /// whatever reason, is listed as not linked until linked again: one
    /// user's does not stop everyone else's.
    pub async fn users(&self) -> Result<Vec<(UserRecord, Option<Link>)>, LinkError> {
        Ok(self
            .links()
            .await?
            .into_iter()
            .map(|(u, link)| {
                let link = link.unwrap_or_else(|e| {
                    tracing::warn!(user = %u.id, error = %e, "a Plex link is not synced");
                    None
                });
                (u, link)
            })
            .collect())
    }

    async fn plex_tv(&self) -> Result<PlexTv, LinkError> {
        let client_id = self.secrets.plex_client_id().await?;
        Ok(PlexTv::new(
            self.site.api.clone(),
            self.site.app.clone(),
            client_id,
        )?)
    }

    /// Begin linking `user`'s Plex account: a PIN for them to approve,
    /// and Plex's sign-in page for it, which goes on to `forward` when done.
    /// At most [`MAX_LINK_BEGINS`] a user in `LINK_BEGIN_WINDOW`, so
    /// neither plex.tv nor the PINs kept here are asked for without end
    /// (PX-09 finding 15); the user keeps only that many PINs.
    pub async fn begin(&self, user: LocalUserId, forward: Option<&str>) -> Result<Pin, LinkError> {
        let plex_tv = self.plex_tv().await?;
        {
            // The store's clock, so a test can move past the window.
            let now = self.store.clock().now();
            let mut begun = self.begun.lock();
            begun.retain(|_, times| {
                times.retain(|at| now.duration_since(*at) < LINK_BEGIN_WINDOW);
                !times.is_empty()
            });
            let times = begun.entry(user).or_default();
            if times.len() >= MAX_LINK_BEGINS {
                let oldest = times.front().copied().unwrap_or(now);
                return Err(LinkError::TooMany {
                    retry_after: LINK_BEGIN_WINDOW.saturating_sub(now.duration_since(oldest)),
                });
            }
            times.push_back(now);
        }
        let pin = plex_tv.begin(forward).await?;
        let mut pins = self.pins.lock();
        let mine: Vec<(u64, std::time::Instant)> = pins
            .iter()
            .filter(|(_, (owner, _))| *owner == user)
            .map(|(id, (_, at))| (*id, *at))
            .collect();
        if mine.len() >= MAX_LINK_BEGINS
            && let Some((oldest, _)) = mine.iter().min_by_key(|(_, at)| *at)
        {
            pins.remove(oldest);
        }
        pins.insert(pin.id, (user, self.store.clock().now()));
        Ok(pin)
    }

    /// Whether `user`'s PIN `id` is approved; once it is, the link is kept.
    pub async fn check(&self, user: LocalUserId, id: u64) -> Result<Linking, LinkError> {
        let mine = self
            .pins
            .lock()
            .get(&id)
            .is_some_and(|(owner, _)| *owner == user);
        if !mine {
            return Err(LinkError::NotYourPin);
        }
        let plex_tv = self.plex_tv().await?;
        let token = match plex_tv.check(id).await? {
            PinState::Waiting => return Ok(Linking::Waiting),
            PinState::Expired => {
                self.forget_pin(id);
                return Ok(Linking::Expired);
            }
            PinState::Linked(token) => token,
        };
        self.forget_pin(id);
        // Only for showing who; the link is made either way.
        let account = plex_tv.user(&token).await.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "cannot ask plex.tv whose token it is");
            Default::default()
        });
        let link = AccountLink {
            token,
            username: account.username,
            email: account.email,
            linked_at: self.store.now(),
        };
        self.save(user, &link).await?;
        tracing::info!(
            user = %user,
            account = link.username.as_deref().or(link.email.as_deref()),
            "Plex account linked"
        );
        Ok(Linking::Linked(Link::Account(link)))
    }

    fn forget_pin(&self, id: u64) {
        self.pins.lock().remove(&id);
    }

    /// Keep `link` as `user`'s. What the sync kept of the account before
    /// goes first: from then on a run under it keeps nothing.
    pub async fn save(&self, user: LocalUserId, link: &AccountLink) -> Result<(), LinkError> {
        let text = serde_json::to_string(link).map_err(std::io::Error::other)?;
        // Until the link is in place, what it listed before counts as
        // unknown: should keeping it fail, the link before is synced as
        // after an upgrade, never as one made here.
        let generation = self.store.plex_sync_relinking(user).await?;
        let secrets = self.secrets.clone();
        blocking(move || {
            #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
            let set = secrets.set_blocking(&secret_name(user), &text);
            set
        })
        .await?;
        // Made here: the sync knows all the account lists from its first
        // run, and sends it the history Plex lacks.
        let linked = self.store.plex_sync_linked(user, generation).await;
        let _ = self.changed.send(user);
        linked?;
        Ok(())
    }

    /// Unlink `user`'s Plex account: the token is deleted. Whether there
    /// was one; the config's owner link cannot be.
    pub async fn unlink(&self, user: LocalUserId, by: &str) -> Result<bool, LinkError> {
        // First, as for a link made: a run under the account keeps
        // nothing from now on. The config's owner link that may take its
        // place says nothing of what it listed meanwhile; its first run
        // takes it as unknown.
        self.store.plex_sync_relinking(user).await?;
        let removed = self.secrets.remove(&secret_name(user)).await?;
        if !removed && self.owner == Some(user) {
            return Err(LinkError::ByConfig);
        }
        if removed {
            tracing::info!(
                user = %user,
                by,
                "Plex account unlinked; its token is deleted"
            );
            let _ = self.changed.send(user);
        }
        Ok(removed)
    }

    /// The Plex servers `token`'s account reaches.
    pub async fn servers(&self, token: &str) -> Result<Vec<PlexResource>, LinkError> {
        Ok(self.plex_tv().await?.servers(token).await?)
    }
}

/// `f`, which reads or writes the secrets' files, on the blocking pool.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(std::io::Error::other)?
}

/// `user`'s link made in My profile in `secrets`, if any. One that
/// cannot be read, is kept as nothing or holds no token is an error
/// (`InvalidData`), not none.
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (blocking, from account), or by read_link, which runs there too"
)]
fn read_account(secrets: &Secrets, user: LocalUserId) -> std::io::Result<Option<AccountLink>> {
    let Some(text) = secrets.get_kept_blocking(&secret_name(user))? else {
        return Ok(None);
    };
    // Never the text, nor serde's message quoting it: it holds the token.
    let unreadable = |why: &str| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("the Plex link is unreadable ({why}); link the account again"),
        )
    };
    if text.is_empty() {
        return Err(unreadable("empty"));
    }
    let link: AccountLink =
        serde_json::from_str(&text).map_err(|e| unreadable(&format!("{:?}", e.classify())))?;
    if link.token.trim().is_empty() {
        return Err(unreadable("no token"));
    }
    Ok(Some(link))
}

/// How `user`'s state reaches Plex, if it does: their own account in
/// `secrets`, or the config's `owner` link. The owner link stands only
/// where there is no link file at all.
/// Read on the blocking pool (`link`, `links`).
fn read_link(
    secrets: &Secrets,
    owner: Option<LocalUserId>,
    user: LocalUserId,
) -> std::io::Result<Option<Link>> {
    if let Some(account) = read_account(secrets, user)? {
        return Ok(Some(Link::Account(account)));
    }
    Ok((owner == Some(user)).then_some(Link::Owner))
}

/// Where the name of the user linked as the Plex servers' owner is set:
/// the config's `plex.watch_sync.user`.
pub trait OwnerSetting {
    /// The name, if one is set.
    fn plex_owner(&self) -> Option<&str>;
}

/// The user `plex.watch_sync.user` names, if it does and they exist.
pub async fn configured_owner(
    config: &impl OwnerSetting,
    store: &Store,
) -> Result<Option<LocalUserId>, UserError> {
    let Some(name) = config.plex_owner() else {
        return Ok(None);
    };
    match store.password_login(name).await? {
        Some(user) => Ok(Some(user.id)),
        None => {
            tracing::warn!(
                user = name,
                "plex.watch_sync.user does not exist; nobody is linked to Plex by the config"
            );
            Ok(None)
        }
    }
}

/// The address `resource` is best reached at, and whether it is on the
/// LAN: never the relay.
fn address(resource: &PlexResource) -> Option<(&str, bool)> {
    resource
        .connections
        .iter()
        .find(|c| !c.relay)
        .map(|c| (c.uri.as_str(), c.local))
}

/// The URL as the catalog keeps it, for telling whether two are the same
/// server: the add path's "added already" and the account list's badge
/// agree by sharing it.
pub(crate) fn same_url(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// `url` is `connection`: its address, or the address and port plex.tv
/// says its plex.direct name stands for (where discovery finds it).
fn reaches(connection: &PlexConnection, url: &str) -> bool {
    if same_url(&connection.uri, url) {
        return true;
    }
    let (Some(address), Some(port)) = (&connection.address, connection.port) else {
        return false;
    };
    Url::parse(url.trim()).is_ok_and(|u| {
        u.host_str()
            .is_some_and(|h| h.trim_start_matches('[').trim_end_matches(']') == address)
            && u.port_or_known_default() == Some(port)
    })
}

/// The account's servers as the add-a-library flow lists them, each marked
/// with the id it is added under among `configured` (id, URL), if it is.
pub fn account_servers(
    resources: &[PlexResource],
    configured: &[(String, String)],
) -> Vec<PlexAccountServer> {
    resources
        .iter()
        .map(|r| {
            let added = configured
                .iter()
                .find(|(_, url)| r.connections.iter().any(|c| same_url(&c.uri, url)))
                .map(|(id, _)| id.clone());
            let (url, local) = match address(r) {
                Some((url, local)) => (Some(url.to_owned()), local),
                None => (None, false),
            };
            PlexAccountServer {
                name: r.name.clone(),
                machine_id: r.machine_id.clone(),
                url,
                local,
                owned: r.owned,
                added,
            }
        })
        .collect()
}

/// The token the account uses on the server at `url`, if it reaches it.
pub fn token_for_url(resources: &[PlexResource], url: &str) -> Option<String> {
    resources
        .iter()
        .find(|r| r.connections.iter().any(|c| reaches(c, url)))
        .and_then(|r| r.access_token.clone())
}

/// Accounts for tests, here and in the modules above (RFC-016: built for
/// the `test-support` feature too, so a crate above can use them).
#[cfg(any(test, feature = "test-support"))]
pub mod test_helpers {
    use super::{LocalUserId, PlexAccounts, PlexSite, Secrets, Store};

    /// The accounts of the server whose state is in `dir`, with a
    /// plex.tv nothing listens at.
    pub fn accounts_at(
        dir: &spoolframe_test_dir::TestDir,
        store: Store,
        owner: Option<LocalUserId>,
    ) -> PlexAccounts {
        PlexAccounts::new(
            Secrets::new(dir.as_ref()),
            store,
            PlexSite {
                api: "http://127.0.0.1:9".parse().unwrap(),
                app: "http://127.0.0.1:9".parse().unwrap(),
            },
            owner,
        )
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]
mod tests {
    use super::test_helpers::accounts_at;
    use super::*;

    /// The begin window is timed by the store's clock: a user at the
    /// limit is let begin again once it has passed (review 2026-10-11
    /// L42).
    #[tokio::test]
    async fn a_user_at_the_begin_limit_may_begin_again_after_the_window() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-link-window").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let clock = store.clock().clone();
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let accounts = PlexAccounts::new(
            crate::secrets::Secrets::new(dir.as_ref()),
            store,
            PlexSite {
                // Nothing listens: a begin let through fails reaching it.
                api: "http://127.0.0.1:9".parse().unwrap(),
                app: "http://127.0.0.1:9".parse().unwrap(),
            },
            None,
        );
        accounts.begun.lock().insert(
            alice,
            std::iter::repeat_n(clock.now(), MAX_LINK_BEGINS).collect(),
        );
        assert!(matches!(
            accounts.begin(alice, None).await,
            Err(LinkError::TooMany { .. })
        ));
        clock.advance(LINK_BEGIN_WINDOW);
        assert!(!matches!(
            accounts.begin(alice, None).await,
            Err(LinkError::TooMany { .. })
        ));
    }

    fn resource(name: &str, connections: &[(&str, bool, bool)]) -> PlexResource {
        PlexResource {
            name: name.into(),
            machine_id: format!("{}-machine", name.to_lowercase()),
            owned: name == "Tower",
            access_token: Some(format!("tok-{}", name.to_lowercase())),
            connections: connections
                .iter()
                .map(|&(uri, local, relay)| PlexConnection {
                    uri: uri.into(),
                    address: None,
                    port: None,
                    local,
                    relay,
                })
                .collect(),
        }
    }

    #[test]
    fn an_account_s_servers_are_listed_by_their_best_address_and_marked_when_added() {
        let resources = [
            resource("Tower", &[("http://10.0.0.2:32400", true, false)]),
            resource(
                "Cabin",
                &[
                    ("https://1-2-3-4.cabin.plex.direct:32400", false, false),
                    ("https://relay.plex.direct:8443", false, true),
                ],
            ),
            resource("Far", &[("https://relay.plex.direct:8443", false, true)]),
        ];
        let listed = account_servers(
            &resources,
            &[("plex".into(), "http://10.0.0.2:32400/".into())],
        );
        assert_eq!(listed[0].added.as_deref(), Some("plex"));
        assert!(listed[0].local && listed[0].owned);
        assert_eq!(
            listed[1].url.as_deref(),
            Some("https://1-2-3-4.cabin.plex.direct:32400")
        );
        assert!(!listed[1].local);
        assert_eq!(listed[1].added, None);
        assert_eq!(listed[2].url, None);
        assert_eq!(
            token_for_url(&resources, "https://1-2-3-4.cabin.plex.direct:32400/").as_deref(),
            Some("tok-cabin")
        );
        assert_eq!(token_for_url(&resources, "http://nas:32400"), None);
    }

    #[test]
    fn a_server_found_on_the_lan_gets_the_token_of_the_plex_direct_name_for_its_address() {
        let mut tower = resource(
            "Tower",
            &[("https://10-0-0-2.abc.plex.direct:32400", true, false)],
        );
        tower.connections[0].address = Some("10.0.0.2".into());
        tower.connections[0].port = Some(32400);
        let resources = [tower];
        assert_eq!(
            token_for_url(&resources, "http://10.0.0.2:32400").as_deref(),
            Some("tok-tower")
        );
        assert_eq!(token_for_url(&resources, "http://10.0.0.2:32401"), None);
        assert_eq!(token_for_url(&resources, "http://10.0.0.3:32400"), None);
    }

    /// An owner whose own link cannot be read is not synced with the
    /// Plex servers' own tokens instead: that is another account's
    /// history. The link is an error until it is made again.
    #[tokio::test]
    async fn an_unreadable_link_is_an_error_not_the_owner_s_link() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-link-unreadable").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let accounts = accounts_at(&dir, store, Some(alice));
        accounts
            .secrets
            .set(&secret_name(alice), "{ not a link")
            .await
            .unwrap();
        let link = accounts.link(alice).await;
        assert!(
            matches!(&link, Err(e) if e.kind() == std::io::ErrorKind::InvalidData),
            "{link:?}"
        );
        // Everyone else is still listed; alice as not linked.
        let users = accounts.users().await.unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].1, None);
    }

    /// A link kept as nothing, or with no token, is unreadable too: never
    /// the owner's link, which would sync another account's history.
    #[tokio::test]
    async fn an_empty_link_is_an_error_not_the_owner_s_link() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-link-empty").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let accounts = accounts_at(&dir, store, Some(alice));
        for kept in ["", "  \n", r#"{"token":" ","linkedAt":1}"#] {
            accounts
                .secrets
                .set(&secret_name(alice), kept)
                .await
                .unwrap();
            let link = accounts.link(alice).await;
            assert!(
                matches!(&link, Err(e) if e.kind() == std::io::ErrorKind::InvalidData),
                "{kept:?}: {link:?}"
            );
        }
    }

    /// A link that cannot be read for any reason (here: a directory where
    /// its file should be) is that user's alone: everyone else is still
    /// listed.
    #[tokio::test]
    async fn any_unreadable_link_is_one_user_s_not_the_list_s() {
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-link-dir").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        let accounts = accounts_at(&dir, store, None);
        std::fs::create_dir_all(accounts.secrets.path(&secret_name(alice))).unwrap();
        assert!(accounts.link(alice).await.is_err());
        let users = accounts.users().await.unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].1, None);
    }

    /// A link's file is read and opened on the blocking pool, off the
    /// async threads: while the pool's one thread is held, neither read
    /// ends, however far its task has run. A read on the async thread
    /// would end the first time its task ran.
    ///
    /// Not timed: a task that yields once and then looks lost to a pool
    /// thread that, under load, read the file before the task first
    /// waited on it.
    #[test]
    fn a_link_is_read_off_the_async_threads() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = spoolframe_test_dir::TestDir::new("spoolframe-link-off-thread").await;
            let store = crate::store::Store::open(dir.as_ref())
                .await
                .unwrap()
                .with_clock(crate::clock::Clock::frozen());
            let alice = store
                .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
                .await
                .unwrap();
            let accounts = std::sync::Arc::new(accounts_at(&dir, store, None));
            let kept = r#"{"token":"tok-alice","linkedAt":1}"#;
            accounts
                .secrets
                .set(&secret_name(alice), kept)
                .await
                .unwrap();

            let (release, held) = std::sync::mpsc::channel::<()>();
            let (taken, pool_taken) = tokio::sync::oneshot::channel();
            let holder = tokio::task::spawn_blocking(move || {
                taken.send(()).unwrap();
                held.recv().unwrap();
            });
            pool_taken.await.unwrap();
            let link = ran_until_it_waits({
                let accounts = accounts.clone();
                async move { accounts.link(alice).await }
            })
            .await;
            let account = ran_until_it_waits({
                let accounts = accounts.clone();
                async move { accounts.account(alice).await }
            })
            .await;
            assert!(!link.is_finished(), "the link was read on the async thread");
            assert!(
                !account.is_finished(),
                "the account was read on the async thread"
            );

            release.send(()).unwrap();
            holder.await.unwrap();
            assert!(matches!(link.await.unwrap(), Ok(Some(Link::Account(_)))));
            assert!(account.await.unwrap().unwrap().is_some());
        });
    }

    /// `task` spawned, back once it has run until it first waits or
    /// ends: on a current-thread runtime, this task runs again only once
    /// the spawned one gives the thread up.
    async fn ran_until_it_waits<T: Send + 'static>(
        task: impl Future<Output = T> + Send + 'static,
    ) -> tokio::task::JoinHandle<T> {
        let (started, running) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            let _ = started.send(());
            task.await
        });
        running.await.unwrap();
        handle
    }

    #[test]
    fn a_link_never_shows_its_token() {
        let link = AccountLink {
            token: "s3cr3t".into(),
            username: Some("alice".into()),
            email: None,
            linked_at: 1,
        };
        assert!(!format!("{link:?}").contains("s3cr3t"));
        let shown = serde_json::to_string(&Link::Account(link).shown()).unwrap();
        assert!(!shown.contains("s3cr3t"), "{shown}");
    }
}
