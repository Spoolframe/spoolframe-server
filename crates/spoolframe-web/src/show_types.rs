//! A show's type on its page (follow-up to P9-12): how apps list its
//! episodes, set by an admin.

use spoolframe_admin_api::ShowType;

/// The types offered, in the order the switch lists them.
pub const SHOW_TYPES: [ShowType; 3] = [ShowType::Regular, ShowType::Periodic, ShowType::Anime];

/// A type as the switch names it.
pub fn show_type_name(show_type: ShowType) -> &'static str {
    match show_type {
        ShowType::Regular => "Regular",
        ShowType::Periodic => "Periodic",
        ShowType::Anime => "Anime",
        ShowType::Unknown => "Unknown",
    }
}

/// What a type does in the apps, under the switch.
pub fn show_type_meaning(show_type: ShowType) -> &'static str {
    match show_type {
        ShowType::Regular => "Listed by season and episode.",
        ShowType::Periodic => "Listed by air date, a tab per year, newest first.",
        ShowType::Anime => {
            "Listed by season, with a switch to absolute order that each person keeps."
        }
        ShowType::Unknown => "A type this version does not know; apps list it as Regular.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_type_offered_is_named_and_explained() {
        let named: Vec<&str> = SHOW_TYPES.iter().map(|t| show_type_name(*t)).collect();
        assert_eq!(named, ["Regular", "Periodic", "Anime"]);
        assert!(show_type_meaning(ShowType::Periodic).contains("air date"));
        assert!(show_type_meaning(ShowType::Anime).contains("absolute order"));
    }
}
