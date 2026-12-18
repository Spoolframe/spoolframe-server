//! How client/1 encodes its replies, and the replies built in more than one
//! place.

use super::*;

/// `response` as it is written to a connection: whose each rating is
/// (`spoolframe:rating-sources`) left out, wherever in it, unless the
/// connection has the feature.
pub(super) fn encode_reply<T: serde::Serialize>(
    response: &T,
    rating_sources: bool,
) -> Result<Vec<u8>, codec::CodecError> {
    if rating_sources {
        codec::encode_limited(response, codec::MAX_REPLY)
    } else {
        codec::encode_limited_without(
            response,
            &spoolframe_types::RATING_SOURCE_FIELDS,
            codec::MAX_REPLY,
        )
    }
}

/// A page of items, as a client is told it.
pub(super) fn items_reply(page: spoolframe_services::catalog_service::ItemsPage) -> Reply {
    Reply::Items {
        items: page.items,
        total: page.total,
        unavailable: page.unavailable,
        unavailable_sources: page.unavailable_sources,
    }
}

/// What plays next, as a client is told it.
pub(super) fn playing(next: Option<spoolframe_protocol::playlists::PlaylistNext>) -> Reply {
    match next {
        Some(next) => Reply::PlaylistItem(next),
        None => Reply::PlaylistFinished,
    }
}

/// What `Hello` is answered with, but for what each connection's own
/// `Hello` decides (its experimental and regular features).
pub(super) fn server_info(
    endpoint: &Endpoint,
    name: &ServerName,
    services: &Services,
) -> ServerInfo {
    ServerInfo {
        name: name.get(),
        endpoint_id: spoolframe_kernel::identity::endpoint_key(&endpoint.id()),
        server_id: services.app_passkeys.server_id().clone(),
        protocol_version: spoolframe_protocol::PROTOCOL_VERSION,
        server_version: env!("CARGO_PKG_VERSION").to_owned(),
        // The auth methods this server offers.
        auth_methods: vec![AuthMethod::Password, AuthMethod::DeviceApproval],
        web_url: services.public_url.clone(),
        // Per connection, from its Hello (PX-49).
        experimental: Vec::new(),
        // Per connection, from its Hello.
        features: spoolframe_protocol::Features::empty(),
        // An account is made only by `RedeemInvite`: there is no open
        // sign-up, and no setting for one.
        invite_only: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Home's rows nest items two levels down: a film there loses whose
    /// its ratings are for a connection without the feature, and keeps
    /// the ratings; with the feature it keeps both.
    #[test]
    fn rating_sources_are_left_out_of_a_nested_reply_without_the_feature() {
        let mut film = crate::test_support::movie();
        let spoolframe_types::Item::Movie(movie) = &mut film else {
            unreachable!()
        };
        movie.merge.rating_tenths = Some(92);
        movie.merge.rating_source =
            spoolframe_types::RatingSource::from_image("rottentomatoes://image.rating.ripe");
        movie.merge.audience_rating_source =
            spoolframe_types::RatingSource::from_image("rottentomatoes://image.rating.upright");
        let home = Response::Ok(Reply::Home(spoolframe_protocol::HomeScreen {
            continue_watching: vec![film.clone()],
            ..Default::default()
        }));
        let read = |sources| {
            let bytes = encode_reply(&home, sources).unwrap();
            match codec::decode::<Response>(&bytes).unwrap() {
                Response::Ok(Reply::Home(home)) => match &home.continue_watching[..] {
                    [spoolframe_types::Item::Movie(m)] => m.merge.clone(),
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            }
        };
        let (with, without) = (read(true), read(false));
        let spoolframe_types::Item::Movie(sent) = &film else {
            unreachable!()
        };
        assert_eq!(with, sent.merge);
        assert_eq!(
            (
                without.rating_source,
                without.audience_rating_source,
                without.rating_tenths
            ),
            (None, None, Some(92))
        );
    }

    /// A reply that carries no rating source goes to a connection
    /// without the feature as the very bytes of the plain encode: it
    /// takes the fast path, with no tree built.
    #[test]
    fn a_reply_without_sources_is_sent_as_it_encodes() {
        let mut film = crate::test_support::movie();
        let spoolframe_types::Item::Movie(movie) = &mut film else {
            unreachable!()
        };
        movie.merge.rating_tenths = Some(92);
        let home = Response::Ok(Reply::Home(spoolframe_protocol::HomeScreen {
            continue_watching: vec![film],
            ..Default::default()
        }));
        let plain = codec::encode_limited(&home, codec::MAX_REPLY).unwrap();
        assert!(
            !plain
                .windows(b"rating_source".len())
                .any(|w| w == b"rating_source")
        );
        assert_eq!(encode_reply(&home, false).unwrap(), plain);
        assert_eq!(encode_reply(&home, true).unwrap(), plain);
    }
}
