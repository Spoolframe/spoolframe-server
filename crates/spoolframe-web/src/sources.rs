//! What Libraries' three meta libraries and their sources say (P9-12),
//! apart from the pages: who each source is shared with, how a source
//! moves within its library, and who each guest sees. Host-compiled, so
//! `cargo test` covers it.

use spoolframe_admin_api::{LibraryEntry, LibraryKind, SharedPerson, SourceSharing, SyncDirection};

/// The three libraries apps see, in the order the page shows them.
pub const KINDS: [LibraryKind; 3] = [LibraryKind::Movies, LibraryKind::Shows, LibraryKind::Music];

/// The sources of `kind`, each with its place in the whole order.
pub fn of_kind(libraries: &[LibraryEntry], kind: LibraryKind) -> Vec<(usize, LibraryEntry)> {
    libraries
        .iter()
        .enumerate()
        .filter(|(_, l)| l.kind == kind)
        .map(|(i, l)| (i, l.clone()))
        .collect()
}

/// A meta library's card line: "1 source", "2 sources", "No sources".
pub fn sources_line(n: usize) -> String {
    match n {
        0 => "No sources".to_owned(),
        1 => "1 source".to_owned(),
        n => format!("{n} sources"),
    }
}

/// Where a Plex source comes from, as its row says it: "Plex · Tower ·
/// Movies", and "· Excluded from Plex sync" when it is.
pub fn source_line(library: &LibraryEntry) -> String {
    let line = crate::libraries::source_line(library);
    if excluded(library) {
        format!("{line} · Excluded from Plex sync")
    } else {
        line
    }
}

/// The source is left out of everyone's Plex watch sync.
pub fn excluded(library: &LibraryEntry) -> bool {
    library.sync == SyncDirection::Off
}

/// What a person is called on the page: their display name, else their
/// username, else their principal (an account no longer here).
pub fn person_name(person: &SharedPerson) -> String {
    person
        .display_name
        .clone()
        .or_else(|| person.username.clone())
        .unwrap_or_else(|| person.principal.clone())
}

fn listed(names: impl IntoIterator<Item = String>) -> String {
    names.into_iter().collect::<Vec<_>>().join(", ")
}

/// Who on this server sees a source: "Everyone", the people it is
/// narrowed to, or "Nobody" when it is narrowed to none.
pub fn people_text(sharing: &SourceSharing) -> String {
    if sharing.everyone {
        return "Everyone".to_owned();
    }
    if sharing.people.is_empty() {
        return "Nobody".to_owned();
    }
    listed(sharing.people.iter().map(person_name))
}

/// Which paired servers see a source; `None` while federation is off,
/// when there are none to name.
pub fn pairs_text(sharing: &SourceSharing, federation: bool) -> Option<String> {
    if !federation {
        return None;
    }
    if sharing.pairs.is_empty() {
        return Some("no paired servers".to_owned());
    }
    Some(listed(sharing.pairs.iter().map(|p| p.name.clone())))
}

/// The "Shared with" cell: "Everyone · Bob's Media, Dave's Den",
/// "Carol, Dave · no paired servers"; "—" from a server that does not
/// say.
pub fn shared_with(sharing: Option<&SourceSharing>, federation: bool) -> String {
    let Some(sharing) = sharing else {
        return "—".to_owned();
    };
    match pairs_text(sharing, federation) {
        Some(pairs) => format!("{} · {pairs}", people_text(sharing)),
        None => people_text(sharing),
    }
}

/// Where the source at `at` (its place in the whole order) goes when
/// moved up or down among the sources of its own library: the place of
/// the one before or after it of the same kind. `None` at either end.
pub fn moved_within(libraries: &[LibraryEntry], at: usize, up: bool) -> Option<u32> {
    let kind = libraries.get(at)?.kind;
    let same = |(_, l): &(usize, &LibraryEntry)| l.kind == kind;
    let to = if up {
        libraries[..at].iter().enumerate().rev().find(same)?.0
    } else {
        libraries.iter().enumerate().skip(at + 1).find(same)?.0
    };
    u32::try_from(to).ok()
}

/// What the sharing sheet says it will do: "Shared with: Carol, Dave ·
/// Bob's Media. Movies shows Kids only to them." or, for everyone,
/// "Everyone on this server sees Kids in Movies."
pub fn sheet_summary(
    source: &str,
    kind: LibraryKind,
    everyone: bool,
    people: &[String],
    pairs: &[String],
) -> String {
    let library = crate::libraries::kind_title(kind);
    let paired = if pairs.is_empty() {
        String::new()
    } else {
        format!(" · {}", listed(pairs.iter().cloned()))
    };
    if everyone {
        return format!("Everyone on this server sees {source} in {library}{paired}.");
    }
    if people.is_empty() {
        return format!("Nobody here sees {source}{paired}.");
    }
    format!(
        "Shared with: {}{paired}. {library} shows {source} only to them; what another source also has still shows to whoever that source is shared with.",
        listed(people.iter().cloned())
    )
}

/// Whether `person` is `who`: their principal (`portable:<id>`) or, for
/// an account here, their username.
fn is(person: &SharedPerson, who: &str) -> bool {
    person.principal == who || person.username.as_deref() == Some(who)
}

/// The sources narrowed to `who` (a principal or a username), named
/// "Movies › Kids", and how many are everyone's: what the Sharing page
/// lists for each person.
pub fn picked_for(libraries: &[LibraryEntry], who: &str) -> (Vec<String>, usize) {
    let mut picked = Vec::new();
    let mut everyone = 0;
    for library in libraries {
        let Some(sharing) = &library.sharing else {
            continue;
        };
        if sharing.everyone {
            everyone += 1;
        } else if sharing.people.iter().any(|p| is(p, who)) {
            picked.push(format!(
                "{} › {}",
                crate::libraries::kind_title(library.kind),
                library.name
            ));
        }
    }
    (picked, everyone)
}

/// "Plus the 3 sources shared with everyone", or nothing for none.
pub fn everyone_line(n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some("Plus the source shared with everyone".to_owned()),
        n => Some(format!("Plus the {n} sources shared with everyone")),
    }
}

/// How a person is kept in a sharing sheet's ticks: an account here by
/// its username, anyone else (a guest) by their principal.
pub fn tick_of(person: &SharedPerson) -> String {
    person
        .username
        .clone()
        .unwrap_or_else(|| person.principal.clone())
}

/// The people `library` is narrowed to, as ticks, with `who` added or
/// taken out: what saving "What Carol can watch" sends for that source.
pub fn people_with(library: &LibraryEntry, who: &str, on: bool) -> Vec<String> {
    let mut people: Vec<String> = library
        .sharing
        .iter()
        .flat_map(|s| s.people.iter())
        .filter(|p| !is(p, who))
        .map(tick_of)
        .collect();
    if on {
        people.push(who.to_owned());
    }
    people
}

/// Whether `library` is narrowed to `who` now.
pub fn narrowed_to(library: &LibraryEntry, who: &str) -> bool {
    library
        .sharing
        .as_ref()
        .is_some_and(|s| !s.everyone && s.people.iter().any(|p| is(p, who)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spoolframe_admin_api::SharedPair;

    fn source(id: &str, kind: LibraryKind, sharing: Option<SourceSharing>) -> LibraryEntry {
        LibraryEntry {
            id: id.into(),
            name: id.to_uppercase(),
            kind,
            server: "plex".into(),
            server_name: "Tower".into(),
            section: "1".into(),
            plex_title: Some("Movies".into()),
            items: Some(3),
            paths: None,
            error: None,
            sync: SyncDirection::Both,
            sharing,
        }
    }

    fn person(name: &str) -> SharedPerson {
        SharedPerson {
            principal: format!("local:{name}"),
            username: Some(name.to_lowercase()),
            display_name: Some(name.into()),
        }
    }

    fn pair(name: &str) -> SharedPair {
        SharedPair {
            peer: name.to_lowercase(),
            name: name.into(),
        }
    }

    #[test]
    fn shared_with_names_people_then_paired_servers() {
        let everyone = SourceSharing {
            everyone: true,
            pairs: vec![pair("Bob's Media"), pair("Dave's Den")],
            ..SourceSharing::default()
        };
        assert_eq!(
            shared_with(Some(&everyone), true),
            "Everyone · Bob's Media, Dave's Den"
        );
        let narrowed = SourceSharing {
            everyone: false,
            people: vec![person("Carol"), person("Dave")],
            ..SourceSharing::default()
        };
        assert_eq!(
            shared_with(Some(&narrowed), true),
            "Carol, Dave · no paired servers"
        );
        assert_eq!(shared_with(Some(&narrowed), false), "Carol, Dave");
        assert_eq!(
            shared_with(Some(&SourceSharing::default()), false),
            "Nobody"
        );
        assert_eq!(shared_with(None, true), "—");
    }

    #[test]
    fn a_person_is_named_by_display_name_then_username_then_id() {
        let mut gone = person("Carol");
        assert_eq!(person_name(&gone), "Carol");
        gone.display_name = None;
        assert_eq!(person_name(&gone), "carol");
        gone.username = None;
        assert_eq!(person_name(&gone), "local:Carol");
    }

    #[test]
    fn a_source_moves_among_its_own_library_s_sources() {
        let all = [
            source("plex:1", LibraryKind::Movies, None),
            source("plex:2", LibraryKind::Shows, None),
            source("plex:3", LibraryKind::Movies, None),
            source("plex:4", LibraryKind::Movies, None),
        ];
        assert_eq!(moved_within(&all, 2, true), Some(0));
        assert_eq!(moved_within(&all, 0, false), Some(2));
        assert_eq!(moved_within(&all, 0, true), None);
        assert_eq!(moved_within(&all, 1, false), None);
        assert_eq!(moved_within(&all, 3, false), None);
        assert_eq!(
            of_kind(&all, LibraryKind::Movies)
                .iter()
                .map(|(i, _)| *i)
                .collect::<Vec<_>>(),
            [0, 2, 3]
        );
    }

    #[test]
    fn an_excluded_source_says_so() {
        let mut music = source("plex:3", LibraryKind::Music, None);
        assert_eq!(source_line(&music), "Plex · Tower · Movies");
        music.sync = SyncDirection::Off;
        assert_eq!(
            source_line(&music),
            "Plex · Tower · Movies · Excluded from Plex sync"
        );
    }

    #[test]
    fn the_sheet_says_who_will_see_the_source() {
        assert_eq!(
            sheet_summary("Kids", LibraryKind::Movies, true, &[], &[]),
            "Everyone on this server sees Kids in Movies."
        );
        assert_eq!(
            sheet_summary(
                "Kids",
                LibraryKind::Movies,
                false,
                &["Carol".into(), "Dave".into()],
                &["Bob's Media".into()]
            ),
            "Shared with: Carol, Dave · Bob's Media. Movies shows Kids only to them; what another source also has still shows to whoever that source is shared with."
        );
        assert_eq!(
            sheet_summary("Kids", LibraryKind::Movies, false, &[], &[]),
            "Nobody here sees Kids."
        );
    }

    #[test]
    fn each_person_sees_the_sources_picked_for_them_and_everyone_s() {
        let mut guest = person("Sam");
        guest.principal = "portable:ab".into();
        guest.username = None;
        let kids = SourceSharing {
            everyone: false,
            people: vec![person("Carol"), guest.clone()],
            ..SourceSharing::default()
        };
        let all = [
            source(
                "plex:1",
                LibraryKind::Movies,
                Some(SourceSharing {
                    everyone: true,
                    ..SourceSharing::default()
                }),
            ),
            source("plex:2", LibraryKind::Movies, Some(kids)),
            source("plex:3", LibraryKind::Music, None),
        ];
        assert_eq!(
            picked_for(&all, "carol"),
            (vec!["Movies › PLEX:2".to_owned()], 1)
        );
        assert_eq!(
            picked_for(&all, "portable:ab"),
            (vec!["Movies › PLEX:2".to_owned()], 1)
        );
        assert_eq!(picked_for(&all, "dave"), (vec![], 1));
        assert_eq!(
            everyone_line(3).as_deref(),
            Some("Plus the 3 sources shared with everyone")
        );
        assert_eq!(everyone_line(0), None);
        assert!(narrowed_to(&all[1], "portable:ab"));
        assert!(!narrowed_to(&all[0], "carol"), "everyone's, not narrowed");
    }

    #[test]
    fn ticking_a_person_keeps_the_others_a_source_is_narrowed_to() {
        let mut guest = person("Sam");
        guest.principal = "portable:ab".into();
        guest.username = None;
        let kids = source(
            "plex:2",
            LibraryKind::Movies,
            Some(SourceSharing {
                everyone: false,
                people: vec![person("Carol"), guest],
                ..SourceSharing::default()
            }),
        );
        assert_eq!(
            people_with(&kids, "dave", true),
            ["carol", "portable:ab", "dave"]
        );
        assert_eq!(people_with(&kids, "portable:ab", false), ["carol"]);
        assert_eq!(people_with(&kids, "carol", true), ["portable:ab", "carol"]);
    }
}
