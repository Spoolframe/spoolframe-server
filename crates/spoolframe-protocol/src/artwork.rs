//! Artwork over a resource stream ([`crate::streams::bi::RESOURCE`]).
//!
//! The client opens a bi stream, writes the kind byte and one
//! [`crate::resource::ResourceRequest`] containing [`ArtworkRequest`].
//! The server answers with [`crate::resource::ResourceResponse`] and exactly `length` raw
//! bytes of the image. Each image is its own stream, so a slow one never
//! holds up RPCs or media.

use serde::{Deserialize, Serialize};
use spoolframe_types::ArtworkId;

pub use spoolframe_protocol_types::artwork::{ArtworkFace, ArtworkSize};

use crate::messages::{Error, SessionId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtworkRequest {
    pub session: SessionId,
    pub id: ArtworkId,
    pub size: ArtworkSize,
}

/// What follows on the stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArtworkReply {
    /// e.g. `image/jpeg`.
    pub content_type: String,
    /// How many bytes of image follow this frame.
    pub length: u64,
    /// Stable for this `(id, size)`: artwork ids change when the image
    /// does, so a client may keep its own copy under this key.
    pub etag: String,
    /// Experimental (`smart-crop`): the faces in a backdrop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub faces: Option<Vec<ArtworkFace>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtworkResponse {
    Ok(ArtworkReply),
    Err(Error),
}
