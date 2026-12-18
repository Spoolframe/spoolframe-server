//! The types UniFFI passes as another type (feature `uniffi`): the IDs and
//! the calendar date as the strings they are on the wire, so a foreign
//! language holds the same text the protocol sends and parses nothing.

use crate::{
    ArtworkId, CalendarDate, ExternalId, LibraryId, Marker, Markers, MediaId, PersonId, ServerId,
};

uniffi::custom_type!(MediaId, String, {
    lower: |id| id.to_string(),
    try_lift: |text| Ok(text.parse()?),
});

uniffi::custom_type!(LibraryId, String, {
    lower: |id| id.to_string(),
    try_lift: |text| Ok(text.parse()?),
});

uniffi::custom_type!(ArtworkId, String, {
    lower: |id| id.to_string(),
    try_lift: |text| Ok(text.parse()?),
});

// Its 16 base32 characters; text that is not one fails the lift.
uniffi::custom_type!(ServerId, String, {
    lower: |id| String::from(id),
    try_lift: |text| Ok(ServerId::try_from(text)?),
});

// Any text: no scheme is refused.
uniffi::custom_type!(ExternalId, String, {
    lower: |id| id.into_string(),
    try_lift: |text| Ok(ExternalId::from(text)),
});

uniffi::custom_type!(PersonId, String, {
    lower: |id| id.to_string(),
    try_lift: |text| Ok(text.parse()?),
});

// A plain list of markers to Swift and Kotlin.
uniffi::custom_type!(Markers, Vec<Marker>, {
    lower: |markers| markers.into_vec(),
    try_lift: |markers| Ok(Markers::from(markers)),
});

// `YYYY-MM-DD`.
uniffi::custom_type!(CalendarDate, String, {
    lower: |date| date.to_string(),
    try_lift: |text| Ok(text.parse()?),
});
