//! A show's absolute episode numbers (follow-up to P9-12), for an
//! anime's "Absolute order": the catalog's own where it numbers every
//! regular episode (Plex's `absoluteIndex`, for a show it orders
//! absolutely), else counted.

use std::collections::{HashMap, HashSet};

use spoolframe_types::{AbsoluteNumber, Item, MediaId, Numbering};

/// The absolute number of each regular episode of `episodes` (season 0,
/// the specials, has none): `plex`'s when it numbers every one of them,
/// else one running number from 1 across the seasons in order. Plex's
/// numbers are kept only whole, so a show never mixes the two, and only
/// when they could be a show's: none zero, none twice.
///
/// Counted numbers are by position: a season missing from the library,
/// or a file holding two episodes, moves every number after it.
pub fn absolute_numbers(
    episodes: &[Item],
    plex: &HashMap<MediaId, u32>,
) -> (Vec<AbsoluteNumber>, Numbering) {
    let mut regular: Vec<(u32, u32, &MediaId)> = episodes
        .iter()
        .filter_map(|item| match item {
            Item::Episode(e) if e.season != 0 => Some((e.season, e.episode, &e.id)),
            _ => None,
        })
        .collect();
    regular.sort_by_key(|&(season, episode, _)| (season, episode));
    let plex_numbers: Option<Vec<u32>> = regular
        .iter()
        .map(|(_, _, id)| plex.get(*id).copied().filter(|n| *n != 0))
        .collect();
    let unique = |numbers: &Vec<u32>| {
        let mut seen = HashSet::new();
        numbers.iter().all(|n| seen.insert(*n))
    };
    let (numbers, numbered_by) = match plex_numbers.filter(|n| !n.is_empty() && unique(n)) {
        Some(numbers) => (numbers, Numbering::Plex),
        None => ((1..).take(regular.len()).collect(), Numbering::Counted),
    };
    let listed = regular
        .iter()
        .zip(numbers)
        .map(|((_, _, id), number)| AbsoluteNumber {
            episode: (*id).clone(),
            number,
        })
        .collect();
    (listed, numbered_by)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn episode(key: &str, season: u32, number: u32) -> Item {
        crate::test_support::episode(key, &format!("s{season}"), season, number)
    }

    fn numbers(listed: &[AbsoluteNumber]) -> Vec<(String, u32)> {
        listed
            .iter()
            .map(|a| (a.episode.key().to_owned(), a.number))
            .collect()
    }

    /// One Plex leaves unnumbered: counted, every one, never a mix.
    #[test]
    fn plex_s_numbers_are_kept_only_whole() {
        let episodes = [episode("1", 1, 1), episode("2", 1, 2), episode("3", 2, 1)];
        let some: HashMap<MediaId, u32> = [(episodes[0].id().clone(), 40)].into();
        let (listed, by) = absolute_numbers(&episodes, &some);
        assert_eq!(by, Numbering::Counted);
        assert_eq!(
            numbers(&listed),
            [("1".into(), 1), ("2".into(), 2), ("3".into(), 3)]
        );
    }

    /// Season by season, whatever order they came in; no specials.
    #[test]
    fn counted_numbers_run_in_season_order() {
        let episodes = [
            episode("3", 2, 1),
            episode("0", 0, 1),
            episode("2", 1, 2),
            episode("1", 1, 1),
        ];
        let (listed, _) = absolute_numbers(&episodes, &HashMap::new());
        assert_eq!(
            numbers(&listed),
            [("1".into(), 1), ("2".into(), 2), ("3".into(), 3)]
        );
    }

    /// Plex's numbers are used only when they could be a show's: none
    /// zero, none twice. Otherwise they are counted.
    #[test]
    fn plex_s_numbers_are_kept_only_unique_and_past_zero() {
        let episodes = [episode("1", 1, 1), episode("2", 1, 2)];
        for plex in [[26, 26], [0, 1]] {
            let numbered: HashMap<MediaId, u32> = episodes
                .iter()
                .zip(plex)
                .map(|(e, n)| (e.id().clone(), n))
                .collect();
            let (listed, by) = absolute_numbers(&episodes, &numbered);
            assert_eq!(by, Numbering::Counted, "{plex:?}");
            assert_eq!(numbers(&listed), [("1".into(), 1), ("2".into(), 2)]);
        }
    }
}
