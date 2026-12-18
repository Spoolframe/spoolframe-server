//! The ids only the stores and the server keep: a type per identity, so an
//! optimized copy's id cannot be passed where its request's is wanted.
//!
//! None is validated, as the protocol's ids are not
//! (`spoolframe_protocol_types::ids`): each is made in its own format, older
//! rows keep older formats, and a lookup of one that does not exist answers
//! "not found" today. A stricter decode would refuse rows the server wrote.
//! Each is stored as the text it replaces, so no row and no migration
//! changes.

use spoolframe_protocol_types::opaque_id;

opaque_id!(
    /// An OAuth client the MCP endpoint registered.
    OauthClientId
);

opaque_id!(
    /// A grant an OAuth client was given: what its tokens are of.
    OauthGrantId
);

opaque_id!(
    /// A library shared with a paired server, or once shared.
    PeerGrantId
);

opaque_id!(
    /// An optimized copy of an item.
    OptimizedCopyId
);

opaque_id!(
    /// A track an optimized copy is made with.
    OptimizedTrackId
);

opaque_id!(
    /// A request for optimized copies of a scope.
    OptimizedRequestId
);

opaque_id!(
    /// A playback's trace: what ties a play to its start's logs.
    PlaybackId
);

opaque_id!(
    /// A subtitle site's id of a file: `5338574`, `3172974-3188291`.
    SubtitleFileId
);

opaque_id!(
    /// A Plex server, by its machine identifier.
    PlexServerId
);

spoolframe_types::text_column!(
    OauthClientId,
    OauthGrantId,
    PeerGrantId,
    OptimizedCopyId,
    OptimizedTrackId,
    OptimizedRequestId,
    PlaybackId,
    SubtitleFileId,
    PlexServerId,
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_helpers::test_store;

    #[tokio::test]
    async fn an_id_is_kept_as_its_text() {
        let store = test_store("store-id-text").await;
        let (text, back): (String, OptimizedCopyId) = sqlx::query_as("SELECT CAST(?1 AS TEXT), ?1")
            .bind(OptimizedCopyId::from("c-1"))
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!((text.as_str(), back), ("c-1", OptimizedCopyId::from("c-1")));
    }
}
