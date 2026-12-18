//! Each linked person's Plex sync direction, seeded once from what the
//! config synced before P9-12 made the direction each person's (review
//! of P9-12, the owner's decision): the upgrade must not start writing to
//! Plex, or reading from it, where the config did not.
//!
//! Before, a library synced its own way: its `sync`, or, left out, both
//! ways on the first Plex server while the config names an owner
//! (`plex.watch_sync.user`) and off otherwise. Now a library only takes
//! part or not (`sync = "off"` leaves it out), and the way is each
//! person's, per Plex server. So each server's direction is what every
//! library on it that takes part now did before, in common: it writes to
//! Plex only if each of them did, and reads from it only if each of them
//! did. A library left out (`off`) is left out still, and does not count.
//! A server none of whose libraries synced is Off.

use std::collections::HashMap;

use spoolframe_admin_api::SyncDirection;

use crate::config::{FIRST_PLEX_SERVER, ServerConfig};
use crate::plex_accounts::PlexAccounts;
use crate::principal::Principal;

/// What each Plex server synced before, by its id, as the config says.
pub fn old_directions(config: &ServerConfig) -> HashMap<String, SyncDirection> {
    let Some(plex) = &config.plex else {
        return HashMap::new();
    };
    let old_default = |server: &str| {
        if plex.owner().is_some() && server == FIRST_PLEX_SERVER {
            SyncDirection::Both
        } else {
            SyncDirection::Off
        }
    };
    let servers: Vec<&str> = std::iter::once(FIRST_PLEX_SERVER)
        .chain(plex.servers.iter().map(|s| s.id.as_str()))
        .collect();
    servers
        .into_iter()
        .map(|server| {
            let counted: Vec<SyncDirection> = match &config.libraries {
                Some(libraries) => libraries
                    .iter()
                    .filter(|l| l.plex.server == server)
                    .filter_map(|l| match l.plex.sync.as_deref() {
                        // Left out now as then.
                        Some("off") => None,
                        Some(name) => Some(
                            SyncDirection::from_config_name(name).unwrap_or(SyncDirection::Off),
                        ),
                        None => Some(old_default(server)),
                    })
                    .collect(),
                // Not chosen: every library of the first server, by default.
                None if server == FIRST_PLEX_SERVER => vec![old_default(server)],
                None => Vec::new(),
            };
            (server.to_owned(), in_common(&counted))
        })
        .collect()
}

/// The way every one of `directions` went: Off for none.
fn in_common(directions: &[SyncDirection]) -> SyncDirection {
    if directions.is_empty() {
        return SyncDirection::Off;
    }
    let pushes = directions.iter().all(|d| d.pushes());
    let pulls = directions.iter().all(|d| d.pulls());
    match (pulls, pushes) {
        (true, true) => SyncDirection::Both,
        (true, false) => SyncDirection::FromPlex,
        (false, true) => SyncDirection::ToPlex,
        (false, false) => SyncDirection::Off,
    }
}

/// Seed every linked person's direction on each Plex server from
/// [`old_directions`], once: a choice made already is kept, and a server
/// seeded before is not seeded again. Whether this seeded.
pub async fn seed(config: &ServerConfig, accounts: &PlexAccounts) -> anyhow::Result<bool> {
    let old = old_directions(config);
    let mut rows = Vec::new();
    // One whose link cannot be read now was linked all the same: seeded,
    // so a repaired link does not sync both ways where the config did
    // not.
    for (user, link) in accounts.links().await? {
        if matches!(link, Ok(None)) {
            continue;
        }
        for (server, direction) in &old {
            rows.push((
                Principal::LocalUser(user.id),
                server.as_str().into(),
                *direction,
            ));
        }
    }
    let seeded = accounts.store().seed_plex_sync_directions(&rows).await?;
    if seeded {
        tracing::info!(
            directions = rows.len(),
            "each linked person's Plex sync direction is seeded from what the config synced"
        );
    }
    Ok(seeded)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> ServerConfig {
        ServerConfig::parse(&format!("schema = \"spoolframe.server.v1\";\n{text}")).unwrap()
    }

    #[test]
    fn each_server_syncs_what_its_libraries_did_in_common() {
        let old = old_directions(&config(
            r#"
            plex {
              url = "http://tower:32400";
              watch_sync { user = "root"; }
              servers [ { id = "cabin"; url = "http://cabin:32400"; } ]
            }
            libraries [
              { name = "Movies"; kind = "movies"; plex { server = "plex"; section = "1"; sync = "from_plex"; } },
              { name = "Docs"; kind = "movies"; plex { server = "plex"; section = "3"; sync = "off"; } },
              { name = "Cabin"; kind = "movies"; plex { server = "cabin"; section = "1"; } },
            ]
            "#,
        ));
        assert_eq!(old["plex"], SyncDirection::FromPlex);
        // Left out by default then: a second server without `sync`.
        assert_eq!(old["cabin"], SyncDirection::Off);
    }

    #[test]
    fn libraries_not_chosen_sync_both_ways_only_with_an_owner() {
        let with = old_directions(&config(
            r#"plex { url = "http://tower:32400"; watch_sync { user = "root"; } }"#,
        ));
        assert_eq!(with["plex"], SyncDirection::Both);
        let without = old_directions(&config(r#"plex { url = "http://tower:32400"; }"#));
        assert_eq!(without["plex"], SyncDirection::Off);
    }

    /// A person whose link cannot be read now was linked all the same:
    /// their direction is seeded with everyone's, so repairing the link
    /// later does not leave them syncing both ways where the config
    /// only took Plex's state.
    #[tokio::test]
    async fn a_person_whose_link_cannot_be_read_is_seeded_too() {
        use crate::principal::Principal;
        let dir = spoolframe_test_dir::TestDir::new("spoolframe-seed-unreadable").await;
        let store = crate::store::Store::open(dir.as_ref())
            .await
            .unwrap()
            .with_clock(crate::clock::Clock::frozen());
        let alice = store
            .add_user("alice", None, "phc", spoolframe_types::Role::Consumer)
            .await
            .unwrap();
        crate::config::secrets::Secrets::new(dir.as_ref())
            .set(&crate::plex_accounts::secret_name(alice), "{ not a link")
            .await
            .unwrap();
        let accounts = crate::plex_accounts::test_helpers::accounts_at(&dir, store.clone(), None);
        let config = config(
            r#"
            plex { url = "http://tower:32400"; }
            libraries [
              { name = "Movies"; kind = "movies"; plex { server = "plex"; section = "1"; sync = "from_plex"; } },
            ]
            "#,
        );
        assert!(seed(&config, &accounts).await.unwrap());
        assert_eq!(
            store
                .plex_sync_direction(Principal::LocalUser(alice), &"plex".into())
                .await
                .unwrap(),
            SyncDirection::FromPlex
        );
    }

    #[test]
    fn mixed_libraries_keep_only_what_each_did() {
        use SyncDirection::*;
        assert_eq!(in_common(&[Both, FromPlex]), FromPlex);
        assert_eq!(in_common(&[ToPlex, FromPlex]), Off);
        assert_eq!(in_common(&[Both, Both]), Both);
        assert_eq!(in_common(&[]), Off);
    }
}
