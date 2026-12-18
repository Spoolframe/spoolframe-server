//! The data `spoolframe/client/1` messages carry: plans, playlists, search
//! results, downloads, identities. No envelope (requests, replies, events,
//! `Hello`, errors): those stay in `spoolframe-protocol`, which re-exports
//! everything here at its old path.

pub mod artwork;
pub mod catalog_changes;
pub mod device_sign_in;
pub mod diagnostics;
pub mod dns_record;
pub mod downloads;
pub mod endpoint_key;
pub mod federation;
pub mod fingerprint;
mod home_view;
mod ids;
pub mod invite;
pub mod invite_admin;
pub mod media;
pub mod next_up;
pub mod passkeys;
pub mod payloads;
mod plan_summary;
pub mod playback;
pub mod playlists;
pub mod portable;
pub mod previews;
pub mod recently_played;
pub mod relay_access;
pub mod search;
mod search_view;
pub mod server_id;
#[cfg(feature = "sqlx")]
mod sqlx_types;
pub mod trace;
#[cfg(feature = "uniffi")]
mod uniffi_types;
pub mod well_known;

#[cfg(feature = "uniffi")]
uniffi::setup_scaffolding!();

pub use artwork::{ArtworkFace, ArtworkSize};
pub use catalog_changes::FlushTarget;
pub use endpoint_key::{ENDPOINT_KEY_LEN, EndpointKey, InvalidEndpointKey};
pub use home_view::{Featured, FeaturedLimits, FeaturedRow};
pub use ids::{
    CredentialId, DiagnosticsId, DownloadId, InstanceId, InviteId, OperationId, PlaylistId,
    SubtitleDownloadId, UserId,
};
pub use media::PlaybackHandle;
pub use passkeys::{
    FinishPasskeyRegistration, FinishPasskeySignIn, LEGACY_APP_RP_ID, MAX_NAME_CHARS, NONCE_LEN,
    PasskeyCreation, PasskeyInfo, PasskeyRegistrationBegun, PasskeyRequest, PasskeySignInBegun,
    app_passkey_challenge, fit_name, is_app_rp_id,
};
pub use payloads::{
    AddressNetwork, BeginInvitePasskey, DeviceAddress, HomeScreen, MAX_HELLO_TEXT, ManifestKind,
    RedeemInvite, ServerRow, SessionId, cut,
};
pub use plan_summary::{
    AudioSummary, PlanKind, PlanSummary, SubtitleHow, SubtitleSummary, VideoSummary,
};
pub use playback::{
    AudioAction, BitmapSubtitles, ChosenTracks, ConvertedAudio, ConvertedSubtitle, ConvertedVideo,
    PlannedAudio, PlannedSubtitle, PlaybackPlan, Quality, Rung, SeenPath, SeenPathKind, Selection,
    SubtitleAction, SubtitleDelivery, TrackReason,
};
pub use portable::{
    CredentialError, DevicePublicKey, InvalidDevicePublicKey, InvalidPortableUserId,
    PORTABLE_USER_ID_LEN, PortableIdentityState, PortableUserId, RevokedKey, StateError, TieProof,
    TieProofError, UserDeviceCredential, tie_message,
};
pub use previews::{PreviewTile, Previews};
pub use search::{
    Copies, SearchCounts, SearchGroup, SearchHit, SearchRequest, SearchResult, SearchResults,
    TitleCopy, TopResult,
};
pub use search_view::{HiddenUnder, PlayFromChoice};
pub use server_id::{APP_RP_DOMAIN, InvalidServerId, SERVER_ID_LEN, ServerId};

/// For tests: the wire's CBOR, as `spoolframe_protocol::codec` writes it.
#[cfg(test)]
mod test_codec {
    pub fn encode<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        ciborium::into_writer(value, &mut bytes).map_err(|e| e.to_string())?;
        Ok(bytes)
    }

    pub fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
        ciborium::from_reader(bytes).map_err(|e| e.to_string())
    }
}
