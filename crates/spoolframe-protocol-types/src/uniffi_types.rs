//! The ids UniFFI passes as the strings they are on the wire (feature
//! `uniffi`), as spoolframe-types passes `MediaId`. Only for what the SDK
//! hands out: a string Kotlin or Swift passes in that does not parse is a
//! UniFFI internal error here, not an `SdkError`, so an FFI function takes
//! a `String` and parses it itself.

use crate::{CredentialId, DiagnosticsId, DownloadId, EndpointKey, InviteId, PlaylistId, UserId};

uniffi::custom_type!(EndpointKey, String, {
    lower: |key| key.to_string(),
    try_lift: |text| Ok(text.parse()?),
});

macro_rules! opaque {
    ($($name:ident),* $(,)?) => {$(
        uniffi::custom_type!($name, String, {
            lower: |id| String::from(id),
            try_lift: |text| Ok($name::from(text)),
        });
    )*};
}

opaque!(
    UserId,
    PlaylistId,
    DownloadId,
    InviteId,
    DiagnosticsId,
    CredentialId,
);

#[cfg(test)]
mod tests {
    use uniffi::{Lift, Lower};

    use crate::{EndpointKey, ServerId, UniFfiTag};

    fn lifted<T: Lift<UniFfiTag>>(text: &str) -> uniffi::Result<T>
    where
        String: Lower<UniFfiTag, FfiType = T::FfiType>,
    {
        T::try_lift(<String as Lower<UniFfiTag>>::lower(text.to_owned()))
    }

    const HEX: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";

    #[test]
    fn a_key_crosses_as_its_text() {
        let key: EndpointKey = lifted(HEX).unwrap();
        assert_eq!(key.to_string(), HEX);
    }

    /// The gotcha the module's doc names: this is not an `SdkError`.
    #[test]
    fn text_that_is_not_an_id_fails_the_lift() {
        assert!(lifted::<EndpointKey>("zz").is_err());
        assert!(lifted::<ServerId>("MZXW6YTBOJTG633C").is_err());
    }
}
