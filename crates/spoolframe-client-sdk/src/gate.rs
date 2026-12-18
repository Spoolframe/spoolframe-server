//! The calls of a regular feature that brings requests
//! ([`spoolframe_protocol::features`]): reached only through proof that
//! the feature is on for the connection.
//!
//! A feature's calls are on [`On<G>`] (in a session) or [`Invited<G>`]
//! (before one), one `impl` block a feature. Neither is made unless the
//! server named the feature: [`crate::Session::feature`] and
//! [`crate::Client::invited`] are [`SdkError::FeatureOff`] otherwise, and
//! nothing is sent. Hide what needs it, as for an older server.
//!
//! A reconnect may turn a feature off (the server was replaced by an
//! older one); a call then is [`SdkError::FeatureOff`] too, and still
//! sends nothing.

use std::fmt;
use std::marker::PhantomData;

use iroh::EndpointId;
use spoolframe_protocol::diagnostics::DiagnosticsReport;
use spoolframe_protocol::downloads::DownloadAddonOptions;
use spoolframe_protocol::invite::Invite;
use spoolframe_protocol::{Feature, NextMode, Reply, Request};
use spoolframe_types::{Item, MediaId};

use crate::{Client, SdkError, Session};

mod sealed {
    pub trait Sealed {}
}

/// A regular feature with calls of its own. Sealed: one for each such
/// feature this SDK has.
pub trait Gate: sealed::Sealed + 'static {
    const FEATURE: Feature;
}

/// A marker type for each feature with calls.
macro_rules! feature {
    ($(#[$doc:meta])* $marker:ident = $feature:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy)]
        pub enum $marker {}

        impl sealed::Sealed for $marker {}

        impl Gate for $marker {
            const FEATURE: Feature = $feature;
        }
    };
}

feature!(
    /// `spoolframe:october-2026`: what plays after an episode
    /// ([`On<October2026>`]), and an account made with an invite and an
    /// app passkey, with no password ([`Invited<October2026>`]).
    October2026 = Feature::October2026
);

feature!(
    /// `spoolframe:download-addons`: subtitles and audio tracks added to
    /// a download without fetching the film again
    /// ([`On<DownloadAddons>`], and [`crate::Downloads::add_tracks`]).
    DownloadAddons = Feature::DownloadAddons
);

feature!(
    /// `spoolframe:diagnostics`: an app's playback log sent to its server
    /// for the admins to read ([`On<Diagnostics>`]).
    Diagnostics = Feature::Diagnostics
);

feature!(
    /// `spoolframe:phone-sign-in`: a sign-in this session makes for a TV
    /// it reached directly ([`On<PhoneSignIn>`]), as
    /// [`crate::SignInOffer`] makes them. Not [`crate::PhoneSignIn`],
    /// the TV's side.
    PhoneSignIn = Feature::PhoneSignIn
);

feature!(
    /// `spoolframe:recently-played-row`: Home's one "Recently played" row
    /// of every kind, music by where each play was started, and how each
    /// kind shows in it ([`On<RecentlyPlayedRow>`]).
    RecentlyPlayedRow = Feature::RecentlyPlayedRow
);

feature!(
    /// `spoolframe:meta-libraries`: the order a person reads a show's
    /// episodes in, kept on the server per show ([`On<MetaLibraries>`]).
    /// The meta libraries themselves come with
    /// [`crate::ClientOptions::meta_libraries`].
    MetaLibraries = Feature::MetaLibraries
);

feature!(
    /// `spoolframe:next-up-remove`: a show taken off the person's Next up,
    /// for its current run or for good, and the shows kept off it
    /// ([`On<NextUpRemove>`]).
    NextUpRemove = Feature::NextUpRemove
);

feature!(
    /// `spoolframe:save-position`: where the person stopped in an item,
    /// saved with no playback ([`On<SavePosition>`]).
    SavePosition = Feature::SavePosition
);

/// Feature `G`'s calls in a session: [`crate::Session::feature`]. Cheap
/// to clone.
pub struct On<G: Gate> {
    pub(crate) session: Session,
    gate: PhantomData<G>,
}

impl<G: Gate> On<G> {
    /// The session it calls in.
    pub fn session(&self) -> &Session {
        &self.session
    }
}

impl<G: Gate> Clone for On<G> {
    fn clone(&self) -> Self {
        Self {
            session: self.session.clone(),
            gate: PhantomData,
        }
    }
}

impl<G: Gate> fmt::Debug for On<G> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("On")
            .field("feature", &G::FEATURE)
            .field("server", &self.session.server)
            .finish()
    }
}

/// Feature `G`'s calls before a session, for an invite's server:
/// [`crate::Client::invited`]. Cheap to clone.
pub struct Invited<G: Gate> {
    pub(crate) client: Client,
    pub(crate) link: String,
    /// The link, read once.
    pub(crate) invite: Invite,
    /// The server's key it names.
    pub(crate) id: EndpointId,
    gate: PhantomData<G>,
}

impl<G: Gate> Invited<G> {
    pub(crate) fn new(client: Client, link: String, invite: Invite, id: EndpointId) -> Self {
        Self {
            client,
            link,
            invite,
            id,
            gate: PhantomData,
        }
    }

    /// The invite link it was made for.
    pub fn link(&self) -> &str {
        &self.link
    }
}

impl<G: Gate> Clone for Invited<G> {
    fn clone(&self) -> Self {
        Self::new(
            self.client.clone(),
            self.link.clone(),
            self.invite.clone(),
            self.id,
        )
    }
}

impl<G: Gate> fmt::Debug for Invited<G> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Invited")
            .field("feature", &G::FEATURE)
            .field("server", &self.id)
            .finish()
    }
}

impl Session {
    /// Feature `G`'s calls, if it is on for the connection this session
    /// is on ([`Session::has_feature`]); otherwise
    /// [`SdkError::FeatureOff`], and nothing is sent.
    pub fn feature<G: Gate>(&self) -> Result<On<G>, SdkError> {
        if !self.has_feature(G::FEATURE) {
            return Err(SdkError::FeatureOff {
                feature: G::FEATURE,
            });
        }
        Ok(On {
            session: self.clone(),
            gate: PhantomData,
        })
    }
}

impl On<MetaLibraries> {
    /// The order the user reads show `show` in: Seasons until they
    /// choose. An item that is not a show is [`SdkError::InvalidInput`].
    pub async fn episode_order(
        &self,
        show: &MediaId,
    ) -> Result<spoolframe_types::EpisodeOrder, SdkError> {
        match self
            .session
            .call(Request::EpisodeOrder { show: show.clone() })
            .await?
        {
            Reply::EpisodeOrder { order } => Ok(order),
            other => Err(crate::session::unexpected(other)),
        }
    }

    /// Every episode of show `show`, specials too, with the absolute
    /// number of each regular one: Plex's where it numbers them all,
    /// else counted across the seasons ([`spoolframe_types::Numbering`]).
    pub async fn show_episodes(
        &self,
        show: &MediaId,
    ) -> Result<spoolframe_types::ShowEpisodes, SdkError> {
        match self
            .session
            .call(Request::ShowEpisodes { show: show.clone() })
            .await?
        {
            Reply::ShowEpisodes(listed) => Ok(listed),
            other => Err(crate::session::unexpected(other)),
        }
    }

    /// The user reads show `show` in `order` from now on, on every
    /// device.
    pub async fn set_episode_order(
        &self,
        show: &MediaId,
        order: spoolframe_types::EpisodeOrder,
    ) -> Result<(), SdkError> {
        let request = Request::SetEpisodeOrder {
            show: show.clone(),
            order,
        };
        match self.session.call(request).await? {
            Reply::Done => Ok(()),
            other => Err(crate::session::unexpected(other)),
        }
    }
}

impl On<October2026> {
    /// The episode to play after episode `item`: with
    /// [`NextMode::InOrder`] the one right after it, with
    /// [`NextMode::FirstUnwatched`] the first after it the user has not
    /// watched. Specials are in the order, first, only with `specials`.
    /// `None` at the show's end, and for an episode the user may not see.
    /// An item that is not an episode is [`SdkError::InvalidInput`].
    pub async fn next_episode(
        &self,
        item: &MediaId,
        mode: NextMode,
        specials: bool,
    ) -> Result<Option<Item>, SdkError> {
        self.next(Request::NextEpisode {
            item: item.clone(),
            mode,
            specials,
        })
        .await
    }

    /// Where show `show`'s Continue goes: the first episode in progress,
    /// else the first the user has not watched, specials left out. `None`
    /// when every one is watched. An item that is not a show is
    /// [`SdkError::InvalidInput`].
    pub async fn show_next(&self, show: &MediaId) -> Result<Option<Item>, SdkError> {
        self.next(Request::ShowNext { show: show.clone() }).await
    }

    async fn next(&self, request: Request) -> Result<Option<Item>, SdkError> {
        match self.session.call(request).await? {
            Reply::NextEpisode { item } => Ok(item),
            other => Err(crate::session::unexpected(other)),
        }
    }
}

/// How long [`On::read_track_subtitle`] waits between two asks while the
/// server reads pictures as text.
const NOT_READY_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long [`On::read_track_subtitle`] waits in all for pictures read as
/// text: a film's take minutes, one at a time on the server.
const NOT_READY_LIMIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

impl On<DownloadAddons> {
    /// [`crate::Downloads::add_tracks`] of this session's client: for an
    /// app that holds the feature's calls alone (a UniFFI binding). The
    /// audio is queued for the download manager; the subtitles are fetched
    /// in the call.
    pub async fn add_tracks(
        &self,
        key: &str,
        audio: Vec<u32>,
        subtitles: Vec<u32>,
    ) -> Result<crate::LocalDownload, SdkError> {
        self.session
            .client
            .downloads()
            .add_tracks(key, self, audio, subtitles)
            .await
    }

    /// What may be added to a download of film or episode `id`: each
    /// audio track with its file's size, and each subtitle, with why one
    /// cannot be added. A paired server's item is
    /// [`SdkError::Unsupported`].
    pub async fn download_addon_options(
        &self,
        id: &MediaId,
    ) -> Result<DownloadAddonOptions, SdkError> {
        match self
            .session
            .call(Request::DownloadAddonOptions { id: id.clone() })
            .await?
        {
            Reply::DownloadAddonOptions(options) => Ok(options),
            other => Err(crate::session::unexpected(other)),
        }
    }

    /// Subtitle `subtitle` (its place in the item's tracks) of film or
    /// episode `id`, whole, as WebVTT text: on an Apple device, timed to
    /// the download's MP4. Waits, asking again every few seconds, while
    /// the server reads pictures as text; past half an hour it is
    /// [`SdkError::SubtitleNotReady`].
    pub async fn read_track_subtitle(
        &self,
        id: &MediaId,
        subtitle: u32,
    ) -> Result<String, SdkError> {
        let deadline = tokio::time::Instant::now() + NOT_READY_LIMIT;
        loop {
            match self.session.track_subtitle(id, subtitle).await {
                Ok(read) => {
                    return String::from_utf8(read.bytes).map_err(|_| {
                        SdkError::Protocol("a WebVTT subtitle that is not UTF-8".into())
                    });
                }
                Err(SdkError::SubtitleNotReady { .. })
                    if tokio::time::Instant::now() + NOT_READY_WAIT < deadline =>
                {
                    tokio::time::sleep(NOT_READY_WAIT).await;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl On<Diagnostics> {
    /// Send `report` to the server for its admins to read, and the id it
    /// is kept under. A part over its limit
    /// ([`spoolframe_protocol::diagnostics`]: the log at most 960 KiB) is
    /// [`SdkError::InvalidInput`], and nothing is sent: trim the log to
    /// its newest lines. The server takes one a minute from a session;
    /// another sooner is [`SdkError::RateLimited`]. Never sent again by
    /// itself.
    pub async fn send_diagnostics(&self, report: &DiagnosticsReport) -> Result<String, SdkError> {
        if let Some(why) = report.refusal() {
            return Err(SdkError::InvalidInput(why));
        }
        match self
            .session
            .call(Request::SendDiagnostics {
                report: report.clone(),
            })
            .await?
        {
            Reply::DiagnosticsSent { id } => Ok(String::from(id)),
            other => Err(crate::session::unexpected(other)),
        }
    }
}

impl On<PhoneSignIn> {
    /// Make a device sign-in for the TV whose key is `device`, as this
    /// session's user, approved now: the request id the TV redeems with
    /// [`crate::Client::await_device_sign_in`]'s request, within 5
    /// minutes, from that key alone. Nothing is made on the server until
    /// it does. `device_name` and `platform` are the TV's, what its
    /// session is listed as; `remember` trusts it for the user.
    ///
    /// As [`Session::approve_device_sign_in`]: only soon after signing
    /// in ([`SdkError::RecentSignInRequired`]: confirm it is them, then
    /// ask again), and never for this device ([`SdkError::InvalidInput`]).
    /// A portable guest's session is [`SdkError::NotForPortableUsers`];
    /// a portable identity's tied to an account here offers as the
    /// account. Too many pending for the TV is [`SdkError::RateLimited`].
    pub async fn offer_device_sign_in(
        &self,
        device: EndpointId,
        device_name: &str,
        platform: spoolframe_types::Platform,
        remember: bool,
    ) -> Result<String, SdkError> {
        match self
            .session
            .call(Request::OfferDeviceSignIn {
                device: device.to_string(),
                device_name: device_name.to_owned(),
                platform,
                remember,
            })
            .await?
        {
            Reply::DeviceSignInOffered { request, .. } => Ok(request),
            other => Err(crate::session::unexpected(other)),
        }
    }
}

impl On<NextUpRemove> {
    /// "Remove from Next up": show `show`'s current run leaves the user's
    /// Next up on every device, whichever of its episodes is there. It is
    /// back once they finish an episode of it after this. Progress,
    /// watched state and Continue watching stay as they are. An id that
    /// is not a show's is [`SdkError::InvalidInput`]; a show the server
    /// does not have is [`SdkError::NotFound`].
    pub async fn hide_show(&self, show: &MediaId) -> Result<(), SdkError> {
        self.done(Request::HideShowFromNextUp { show: show.clone() })
            .await
    }

    /// Undo [`On::hide_show`] (an "Undo" toast).
    pub async fn unhide_show(&self, show: &MediaId) -> Result<(), SdkError> {
        self.done(Request::UnhideShowFromNextUp { show: show.clone() })
            .await
    }

    /// "Never in Next up": show `show` stays off the user's Next up
    /// whatever they watch, until [`On::unblock_show`].
    pub async fn block_show(&self, show: &MediaId) -> Result<(), SdkError> {
        self.done(Request::BlockShowFromNextUp { show: show.clone() })
            .await
    }

    /// Undo [`On::block_show`], from an "Undo" toast or the list of
    /// [`On::blocked_shows`].
    pub async fn unblock_show(&self, show: &MediaId) -> Result<(), SdkError> {
        self.done(Request::UnblockShowFromNextUp { show: show.clone() })
            .await
    }

    /// The shows the user keeps off Next up, the most recently blocked
    /// first, each with the show when the server can say.
    pub async fn blocked_shows(
        &self,
    ) -> Result<Vec<spoolframe_protocol::next_up::BlockedShow>, SdkError> {
        match self.session.call(Request::ShowsBlockedFromNextUp).await? {
            Reply::ShowsBlockedFromNextUp { shows } => Ok(shows),
            other => Err(crate::session::unexpected(other)),
        }
    }

    /// The Home the SDK kept is dropped as the request goes
    /// ([`crate::catalog_cache`]): the next read asks the server.
    async fn done(&self, request: Request) -> Result<(), SdkError> {
        match self.session.call(request).await? {
            Reply::Done => Ok(()),
            other => Err(crate::session::unexpected(other)),
        }
    }
}

impl On<SavePosition> {
    /// Save where the user stopped in `item`, a movie or an episode, with
    /// no playback: what a playback's last report and its stop save
    /// together (Continue watching, Next up, watched), and no play is
    /// counted. [`crate::ManagedPlayback::finish`] sends it for a playback
    /// the server ended, rather than start the item again to save the
    /// position on it. An item of another kind, or one the user may no
    /// longer see, is [`SdkError::NotFound`].
    pub async fn save_position(
        &self,
        item: &MediaId,
        position: std::time::Duration,
    ) -> Result<(), SdkError> {
        self.save_position_as_of(item, position, std::time::Duration::ZERO)
            .await
    }

    /// [`Self::save_position`] of where the user was `ago`, counted on
    /// this device: for a save that may come late (a playback's end, sent
    /// after the link was away). The server saves it as of then, and only
    /// when the item's watch state has not changed since (it played
    /// again, on any device; it was marked); else it writes nothing, and
    /// this is `Ok` all the same. The age is as given: time this call
    /// waits for a connection is not added ([`Self::save_place`] adds it).
    pub async fn save_position_as_of(
        &self,
        item: &MediaId,
        position: std::time::Duration,
        ago: std::time::Duration,
    ) -> Result<(), SdkError> {
        let request = Request::SavePosition {
            id: item.clone(),
            position_ms: ms(position),
            ago_ms: Some(ms(ago)).filter(|ago| *ago > 0),
        };
        self.saved(self.session.call(request).await?)
    }

    /// [`Self::save_position_as_of`] of `place`, a position with when the
    /// player got there ([`crate::Place`]): its age is read as the request
    /// goes out, once the server's connection is there, so a wait for the
    /// link counts toward it.
    pub async fn save_place(&self, item: &MediaId, place: crate::Place) -> Result<(), SdkError> {
        let request = Request::SavePosition {
            id: item.clone(),
            position_ms: ms(place.position()),
            ago_ms: None,
        };
        self.saved(self.session.call_aged(request, Some(place)).await?)
    }

    fn saved(&self, reply: Reply) -> Result<(), SdkError> {
        match reply {
            Reply::Done => Ok(()),
            other => Err(crate::session::unexpected(other)),
        }
    }
}

/// `d` in milliseconds, as the wire says it.
fn ms(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}
