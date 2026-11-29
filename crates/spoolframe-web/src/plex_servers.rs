//! What Libraries › Plex servers says (P9-12), apart from the page:
//! each server's libraries as sources or not, its status line, and what
//! removing it does. Host-compiled, so `cargo test` covers it.

use spoolframe_admin_api::{LibrariesOverview, LibraryEntry, LibraryKind, PlexServerEntry};

use crate::libraries::kind_title;

/// One of a Plex server's libraries, as "Libraries on Tower" lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct PlexLibraryRow {
    /// Its section's key; its title for one Spoolframe cannot serve.
    pub section: String,
    pub title: String,
    pub kind: Option<LibraryKind>,
    pub items: Option<u32>,
    /// The source it is, when it is one.
    pub source: Option<LibraryEntry>,
    /// Spoolframe can serve it (movies, shows, music).
    pub supported: bool,
}

/// `server`'s libraries, each a source or not, then those Spoolframe
/// cannot serve. While it is down, only its sources, as last named.
pub fn sources_on(server: &PlexServerEntry, overview: &LibrariesOverview) -> Vec<PlexLibraryRow> {
    let source_of = |section: &str| {
        overview
            .libraries
            .iter()
            .find(|l| l.server == server.id && l.section == section)
            .cloned()
    };
    if !server.status.reachable {
        return overview
            .libraries
            .iter()
            .filter(|l| l.server == server.id)
            .map(|l| PlexLibraryRow {
                section: l.section.clone(),
                title: l.plex_title.clone().unwrap_or_else(|| l.name.clone()),
                kind: Some(l.kind),
                items: l.items,
                source: Some(l.clone()),
                supported: true,
            })
            .collect();
    }
    let mut rows: Vec<PlexLibraryRow> = server
        .status
        .libraries
        .iter()
        .map(|s| PlexLibraryRow {
            section: s.section.clone(),
            title: s.title.clone(),
            kind: Some(s.kind),
            items: Some(s.items),
            source: source_of(&s.section),
            supported: true,
        })
        .collect();
    rows.extend(server.status.unsupported.iter().map(|u| PlexLibraryRow {
        section: u.title.clone(),
        title: u.title.clone(),
        kind: None,
        items: None,
        source: None,
        supported: false,
    }));
    rows
}

/// A reachable server's line: "version 1.41 · http://10.0.0.2:32400".
pub fn server_line(server: &PlexServerEntry) -> String {
    let parts: Vec<String> = [
        server
            .status
            .version
            .as_ref()
            .map(|v| format!("version {v}")),
        server.status.url.clone(),
    ]
    .into_iter()
    .flatten()
    .collect();
    parts.join(" · ")
}

/// "Movies › Movies and Shows › TV Shows".
fn named(sources: &[&LibraryEntry]) -> String {
    let names: Vec<String> = sources
        .iter()
        .map(|l| format!("{} › {}", kind_title(l.kind), l.name))
        .collect();
    match names.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// What removing `server` does, as its confirm says it (WebPlexStates 1
/// and 2): its sources leave, its token is forgotten, watch state stays.
pub fn remove_text(server: &PlexServerEntry, overview: &LibrariesOverview) -> String {
    let sources: Vec<&LibraryEntry> = overview
        .libraries
        .iter()
        .filter(|l| l.server == server.id)
        .collect();
    let name = &server.name;
    let leave = match sources.len() {
        0 => "It has no sources.".to_owned(),
        1 => format!("Its source, {}, leaves Spoolframe.", named(&sources)),
        n => format!("Its {n} sources, {}, leave Spoolframe.", named(&sources)),
    };
    if overview.servers.len() == 1 {
        return format!(
            "{name} is your only Plex server. {leave} Until a Plex server is added again, this server has nothing to serve. Watch state is kept, so adding {name} back finds it. Nothing changes in Plex."
        );
    }
    if server.id == "plex" {
        return format!(
            "{name} is the first Plex server added: it can be removed once it is the only one. Remove the others first."
        );
    }
    format!(
        "{leave} Spoolframe forgets {name}'s token. Watch state is kept, so adding {name} back finds it. Nothing changes in Plex."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use spoolframe_admin_api::{LibraryStatus, PlexStatus, SyncDirection, UnsupportedSection};

    fn status(reachable: bool) -> PlexStatus {
        PlexStatus {
            reachable,
            error: (!reachable).then(|| "connection refused".into()),
            server_name: Some("Tower".into()),
            version: Some("1.41".into()),
            url: Some("http://tower:32400".into()),
            libraries: vec![
                LibraryStatus {
                    section: "1".into(),
                    title: "Movies".into(),
                    kind: LibraryKind::Movies,
                    items: 776,
                    library: Some("plex:1".into()),
                },
                LibraryStatus {
                    section: "5".into(),
                    title: "Anime".into(),
                    kind: LibraryKind::Shows,
                    items: 12,
                    library: None,
                },
            ],
            unsupported: vec![UnsupportedSection {
                title: "Photos".into(),
                plex_type: Some("photo".into()),
            }],
        }
    }

    fn server(id: &str, name: &str, reachable: bool) -> PlexServerEntry {
        PlexServerEntry {
            id: id.into(),
            name: name.into(),
            status: status(reachable),
            token_set: true,
            token_locked: false,
            locked: false,
            path_mapping: vec![],
        }
    }

    fn source(
        id: &str,
        server: &str,
        section: &str,
        name: &str,
        kind: LibraryKind,
    ) -> LibraryEntry {
        LibraryEntry {
            id: id.into(),
            name: name.into(),
            kind,
            server: server.into(),
            server_name: server.to_uppercase(),
            section: section.into(),
            plex_title: Some(name.into()),
            items: Some(1),
            paths: None,
            error: None,
            sync: SyncDirection::Both,
            sharing: None,
        }
    }

    fn overview(servers: Vec<PlexServerEntry>, libraries: Vec<LibraryEntry>) -> LibrariesOverview {
        LibrariesOverview {
            libraries,
            servers,
            chosen: true,
            locked: false,
        }
    }

    #[test]
    fn a_server_s_libraries_say_which_are_sources_and_which_cannot_be() {
        let tower = server("plex", "Tower", true);
        let all = overview(
            vec![tower.clone()],
            vec![source("plex:1", "plex", "1", "Films", LibraryKind::Movies)],
        );
        let rows = sources_on(&tower, &all);
        let summary: Vec<(&str, Option<&str>, bool)> = rows
            .iter()
            .map(|r| {
                (
                    r.title.as_str(),
                    r.source.as_ref().map(|s| s.name.as_str()),
                    r.supported,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("Movies", Some("Films"), true),
                ("Anime", None, true),
                ("Photos", None, false)
            ]
        );
        // Down: its sources only, as last named.
        let down = server("plex", "Tower", false);
        let rows = sources_on(&down, &overview(vec![down.clone()], all.libraries.clone()));
        assert_eq!(rows.len(), 1);
        assert_eq!(server_line(&tower), "version 1.41 · http://tower:32400");
    }

    #[test]
    fn removing_says_what_leaves_and_that_watch_state_stays() {
        let tower = server("plex", "Tower", true);
        let cabin = server("cabin", "Cabin", true);
        let libraries = vec![
            source("plex:1", "plex", "1", "Movies", LibraryKind::Movies),
            source(
                "plex:cabin:1",
                "cabin",
                "1",
                "Cabin films",
                LibraryKind::Movies,
            ),
            source("plex:cabin:2", "cabin", "2", "Cabin TV", LibraryKind::Shows),
        ];
        let both = overview(vec![tower.clone(), cabin.clone()], libraries.clone());
        assert_eq!(
            remove_text(&cabin, &both),
            "Its 2 sources, Movies › Cabin films and Shows › Cabin TV, leave Spoolframe. Spoolframe forgets Cabin's token. Watch state is kept, so adding Cabin back finds it. Nothing changes in Plex."
        );
        assert!(remove_text(&tower, &both).contains("once it is the only one"));
        let alone = overview(vec![tower.clone()], libraries[..1].to_vec());
        assert_eq!(
            remove_text(&tower, &alone),
            "Tower is your only Plex server. Its source, Movies › Movies, leaves Spoolframe. Until a Plex server is added again, this server has nothing to serve. Watch state is kept, so adding Tower back finds it. Nothing changes in Plex."
        );
    }
}
