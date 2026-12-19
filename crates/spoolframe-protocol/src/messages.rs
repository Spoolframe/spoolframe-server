//! The messages of `spoolframe/client/1`.
//!
//! Every enum is internally tagged: `{"type": "ping"}`,
//! `{"type": "item", "id": "plex:movie:1"}`. Peers ignore fields they do
//! not know, and an error or event type they do not know decodes as
//! `Unknown`, so a newer peer can add both without breaking an older one.
//! A request type the server does not know is answered with
//! [`Error::Unsupported`].

use std::fmt;

use serde::{Deserialize, Serialize};
use spoolframe_types::{
    ClientCapabilities, DisplayCapabilities, Item, Library, LibraryId, Markers, MediaId,
    MediaTracks, PersonId, Platform, Role, SubtitleFormat, TrackPreferences,
};

pub use spoolframe_protocol_types::payloads::{
    AddressNetwork, BeginInvitePasskey, DeviceAddress, HomeScreen, MAX_HELLO_TEXT, ManifestKind,
    RedeemInvite, ServerRow, SessionId, cut,
};

use crate::features::{Feature, Features};
use crate::invite_admin::{CreateInvite, InviteCreated, InviteSummary};
use crate::media::PlaybackHandle;
use crate::pairing::{PairingAnswer, PairingOffer, RelayCode};
use crate::passkeys::{
    FinishPasskeyRegistration, FinishPasskeySignIn, PasskeyInfo, PasskeyRegistrationBegun,
    PasskeySignInBegun,
};
use crate::playback::{BitmapSubtitles, ChosenTracks, PlaybackPlan, Quality, SeenPath, Selection};
use crate::playlists::{
    Kinds, PinNote, PlaylistEdit, PlaylistPage, PlaylistRef, PlaylistSummary, Visibility,
};
use crate::plex::PlexLink;
use crate::portable::{
    IdentityRecord, PortableIdentityState, PortableUserId, TieProof, UserDeviceCredential,
    signature_hex,
};
use crate::previews::Previews;
use crate::search::{SearchRequest, SearchResults};
use crate::{CredentialId, DiagnosticsId, DownloadId, InviteId, PlaylistId, UserId};
use crate::{EndpointKey, ServerId};

/// The protocol revision inside the `spoolframe/client/1` ALPN. Raised
/// for coordinated development releases, including breaking wire changes.
/// A server refuses every other revision at `Hello`.
pub const PROTOCOL_VERSION: u32 = 1;

/// The maximum raw body of one subtitle chunk on a resource stream.
pub const SUBTITLE_CHUNK: u64 = 512 << 10;

/// One request, and the session it is made in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestEnvelope {
    /// `None` for the pre-auth requests. Several sessions may be used on
    /// one connection.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub session: Option<SessionId>,
    pub request: Request,
}

/// Its `Debug` hides the device sign-in codes and request ids, as a
/// password's: they sign a device in.
#[derive(derive_more::Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Request {
    // Pre-auth: the only requests served without a session.
    /// The first request on every connection.
    Hello(Hello),
    AuthMethods,
    LoginPassword(LoginPassword),
    Ping,
    /// Explicit foreground profile selection. Background requests never select a profile.
    ActivateProfile,
    /// Last accepted progress sequence for a restored playback handle.
    PlaybackProgressSequence {
        handle: PlaybackHandle,
    },
    /// Ask to be signed in by someone approving this device on another
    /// one they are signed in on. Show the code (and its
    /// [`crate::device_sign_in::link`] as a QR code), then
    /// `AwaitDeviceSignIn`. `DeviceSignInStarted`.
    ///
    /// `remember` asks for this device to be trusted; the
    /// approver sees the request and decides. Never true unless the user
    /// ticked "Remember this device".
    BeginDeviceSignIn {
        remember: bool,
    },
    /// Wait, up to about 25 s, for `request` to be approved: `LoggedIn`
    /// with a session for this device, `DeviceSignInPending` (ask again),
    /// or `DeviceSignInDenied` / `DeviceSignInExpired`. Only the device
    /// that began the request may ask, and one wait at a time: a newer
    /// one ends the one before it with `DeviceSignInPending`.
    AwaitDeviceSignIn {
        #[debug("<hidden>")]
        request: String,
    },
    /// Begin signing in with an app passkey ([`crate::passkeys`]):
    /// `PasskeySignInBegun`, a nonce, listing no passkeys (any the
    /// platform finds): anyone can ask. With `username`, only that user's
    /// passkeys finish it. The nonce is this device's, for 5 minutes;
    /// beginning again replaces it. The challenge to sign is
    /// [`crate::app_passkey_challenge`] of this server's id and the nonce.
    BeginPasskeySignIn {
        username: Option<String>,
    },
    /// Finish it with what the passkey signed: `LoggedIn`, a session for
    /// this device, as `LoginPassword` gives (its PIN is asked as usual),
    /// and with `remember` this device trusted, as `LoginPassword` does.
    /// Anything that does not sign in is `InvalidCredentials`, counted as
    /// a failed sign-in (then `RateLimited`).
    FinishPasskeySignIn {
        signed: FinishPasskeySignIn,
        remember: bool,
    },
    /// The users this device is trusted for: `TrustedProfiles`,
    /// for "Who's watching" once their sessions have ended. Only this
    /// device's own; nothing about other devices. Trust that lapsed is
    /// left out.
    TrustedProfiles,
    /// Start a session on this device for `user_id` (as `TrustedProfiles`
    /// gives it), without a password: `LoggedIn`, a normal session bound
    /// to this device, `remembered: true`. A device that asks for the
    /// user's PIN gets it locked, as after any sign-in. `Unauthenticated`,
    /// the same for every reason, when this device is not trusted for
    /// them, the trust lapsed or was removed, or the user is disabled.
    /// The server never resumes a profile by itself: auto-login is the
    /// client resuming the profile marked `auto_login` at start.
    ResumeProfile {
        user_id: UserId,
    },
    /// Make an account with an invite's code and sign in to it:
    /// `LoggedIn`, a session bound to this device as `LoginPassword`
    /// gives, `remembered: false`. The account has the invite's role.
    ///
    /// A code that is not one, or whose invite was revoked, is
    /// `InviteInvalid`, counted as a wrong guess (then `RateLimited`); one
    /// past its expiry `InviteExpired`; one with no uses left
    /// `InviteExhausted`. A username someone has is `UsernameTaken`, and a
    /// username, display name or password that is not acceptable
    /// `InvalidInput`; the invite is not used up by either. A device that
    /// is not signed in draws on the sign-in budget all such devices share,
    /// as `LoginPassword` does.
    RedeemInvite(RedeemInvite),
    /// Begin making an account with an invite's code and an app passkey,
    /// no password (feature `spoolframe:october-2026`): `PasskeyRegistrationBegun`, a nonce, as
    /// for `BeginPasskeyRegistration`, for the account `username` is to
    /// be. The code and username are checked as `RedeemInvite` checks
    /// them, with its errors; nothing is made or used up yet. The
    /// registration is this device's, for 5 minutes, and beginning again
    /// replaces it. On the strangers' budget, as redeeming is.
    BeginInvitePasskey(BeginInvitePasskey),
    /// Finish it with the passkey the platform made (feature
    /// `spoolframe:october-2026`): the
    /// account is made with the invite's role, its one way to sign in the
    /// passkey, one use of the invite taken, and the device signed in:
    /// `LoggedIn`, trusted when `remember`. Only the device that began it,
    /// with the same code, finishes it, once; otherwise
    /// `InvalidCredentials`, as a passkey that does not verify is. The
    /// invite is checked again, as `RedeemInvite` checks it, and a
    /// username taken meanwhile is `UsernameTaken`; neither uses the
    /// invite up.
    RedeemInviteWithPasskey(RedeemInviteWithPasskey),
    /// What an invite's code is, before joining with it: `InviteLookup`,
    /// for the "Got an invite?" screen. Nothing is used up. The code is
    /// taken as `RedeemInvite` takes it, and counted as it counts one: a
    /// code no invite has (or that cannot be one) is `no_match`, a wrong
    /// guess (then `RateLimited`); a revoked, expired or used-up one is
    /// not counted. On the strangers' budget, as redeeming is.
    LookupInvite(LookupInvite),
    /// Begin signing in as a portable user with a device credential:
    /// `PortableSignInBegun`, a nonce for the device key to sign
    /// over ([`crate::portable::device_proof_message`] of this server's
    /// endpoint id and it). The nonce is this device's, for
    /// `expires_in_secs` (5 minutes), and is used once, whatever the
    /// finish makes of it; beginning again replaces it. Draws on the
    /// sign-in budget all devices not signed in share.
    BeginPortableSignIn,
    /// Finish it: `LoggedIn`, `remembered: false`, a session
    /// bound to this device. Local-first: where the identity is tied to an
    /// account here the session is that account's, as any sign-in
    /// to it (its PIN is asked as usual); else, where it has a grant here,
    /// the portable user's own; else nothing. Every refusal (no grant, a
    /// credential or proof that does not hold, a revoked key, an expired
    /// or missing nonce, a disabled account) is `InvalidCredentials`,
    /// counted as a failed sign-in (then `RateLimited`).
    FinishPortableSignIn(PortableSignIn),
    /// Redeem a `portable-account` invite as the portable user
    /// `sign_in` proves, over the nonce `BeginPortableSignIn` gave: the
    /// server grants them access (no account is made), uses one of the
    /// invite's uses, and signs them in as `FinishPortableSignIn` does:
    /// `LoggedIn`. Someone granted here already keeps their grant, and
    /// the invite its use: `LoggedIn` then says `already_granted`, as it
    /// does for an identity tied to an account here.
    ///
    /// The code is checked as `RedeemInvite` checks it (`InviteInvalid`,
    /// counted as a wrong guess; `InviteExpired`; `InviteExhausted`); a
    /// `create-user` invite's code is `WrongInviteKind`, and its use is
    /// kept. The credential is checked as `FinishPortableSignIn` checks
    /// it: `InvalidCredentials`, counted.
    RedeemPortableInvite(RedeemPortableInvite),
    /// What this server keeps of portable identity `user`: its
    /// genesis and newest state, `IdentityRecord`, for a device recovering
    /// the identity with one of its roots. Only an identity known here
    /// (tied or granted) has one; any other is `NotFound`. Public data,
    /// served to anyone, on the strangers' budget.
    IdentityRecord {
        user: PortableUserId,
    },
    /// The record, as `IdentityRecord` answers it, of the identity whose
    /// genesis handle is `handle`: what a security key gives back
    /// as its credential's user handle, for a fresh install that holds a
    /// key and nothing else. A key added to a phrase identity carries the
    /// identity's id as its handle, so a handle that is the id of a phrase
    /// identity known here answers that identity's record. Only an
    /// identity known here has one; any other is `NotFound`. Handles are
    /// 32 random bytes, so a miss says nothing. Public data, served to
    /// anyone, on the strangers' budget.
    IdentityRecordByHandle {
        #[serde(with = "crate::portable::handle_hex")]
        handle: [u8; crate::portable::HANDLE_LEN],
    },
    /// Hold a device's pairing request under its relay code, for a
    /// root terminal with no camera to fetch: `Done`. For
    /// [`crate::pairing::RELAY_TTL_SECS`]; offering again from the same
    /// device replaces it. A code another device holds is
    /// `InvalidInput`. On the strangers' budget.
    OfferPairing(PairingOffer),
    /// The pairing request held under `code`: `PairingOffered`, or
    /// `NotFound`. On the strangers' budget, so codes are not guessed.
    FetchPairing {
        code: RelayCode,
    },
    /// The root terminal's answer to the request under `code`:
    /// `Done`. One answer only, for the key the request named; another,
    /// or no request, is `NotFound`; a credential for another key
    /// `InvalidInput`. The server carries it and checks nothing else: the
    /// device does. On the strangers' budget.
    AnswerPairing {
        code: RelayCode,
        answer: PairingAnswer,
    },
    /// The answer to this device's request under `code`, if one came:
    /// `PairingAnswered`, taken (the request ends with it) or
    /// `None` while there is none yet. Only the device that offered it;
    /// any other, or no request, is `NotFound`. Not on the strangers'
    /// budget: the device asks every few seconds.
    CollectPairing {
        code: RelayCode,
    },

    // Need a session.
    Libraries,
    /// A page of a library's top-level items: `Items`. Without `sort` and
    /// `filter`, every item by title, as before them. With either: ordered
    /// by `sort`, then by sort title and id, and only the items `filter`
    /// keeps, `total` counting those. A key or filter part the library
    /// does not have (`ItemFilterValues` lists what it has), or a value
    /// this build does not know, is `InvalidInput`.
    Items {
        library: LibraryId,
        offset: u32,
        limit: u32,
        /// Optional for good: left out, the plain order.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sort: Option<spoolframe_types::ItemSort>,
        /// Optional for good: left out, every item.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filter: Option<spoolframe_types::ItemFilter>,
    },
    /// What library `library`'s items can be sorted and filtered by:
    /// `ItemFilterValues`, the genres, years, content ratings, resolutions
    /// and ranges its items have, and the sort keys and filter parts it
    /// applies.
    ItemFilterValues {
        library: LibraryId,
        /// A meta library's scope, whose sources' values these are
        /// (`spoolframe:meta-libraries` and `federation`): `None` is Home.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<spoolframe_types::MetaScope>,
    },
    Item {
        id: MediaId,
    },
    /// The episode to play after episode `item` (feature
    /// `spoolframe:october-2026`): `NextEpisode`, filled as `Item`'s
    /// children are, and `None` at the show's end. `in_order` is the
    /// one right after it; `first_unwatched` the first after it the user
    /// has not watched. Specials (season 0) are in the order only when
    /// `specials`, first, as a show lists its seasons; without them, a
    /// special has no episode after it. An episode the user may not see
    /// is `None`. An item that is not an episode is `InvalidInput`.
    NextEpisode {
        item: MediaId,
        mode: NextMode,
        specials: bool,
    },
    /// What a show's Continue goes to (feature
    /// `spoolframe:october-2026`): `NextEpisode`, the first episode in
    /// progress, else the first the user has not watched, specials left
    /// out, else `None`. An item that is not a show is `InvalidInput`.
    ShowNext {
        show: MediaId,
    },
    /// The order the user reads show `show`'s episodes in
    /// (`spoolframe:meta-libraries`): `EpisodeOrder`, Seasons until they
    /// choose. An item that is not a show is `InvalidInput`.
    EpisodeOrder {
        show: MediaId,
    },
    /// Every episode of show `show`, specials too, with the absolute
    /// number of each regular one (`spoolframe:meta-libraries`):
    /// `ShowEpisodes`, what a show's page lists by air date (Periodic) or
    /// in absolute order (Anime). An item that is not a show is
    /// `InvalidInput`.
    ShowEpisodes {
        show: MediaId,
    },
    /// The user reads show `show` in `order` from now on, on every
    /// device (`spoolframe:meta-libraries`): `Done`. An order this build
    /// does not know, or an item that is not a show, is `InvalidInput`.
    SetEpisodeOrder {
        show: MediaId,
        order: spoolframe_types::EpisodeOrder,
    },
    /// Scoped, grouped search. `Search`; for a client that names
    /// the experimental `federation` feature, `SearchHits`: this
    /// server's results and the paired servers' cache's, a title found on
    /// several servers once.
    Search(SearchRequest),
    /// The items a person a search found is in, one page at a
    /// time. `Items`.
    PersonItems {
        person: PersonId,
        offset: u32,
        limit: u32,
    },
    Tracks {
        id: MediaId,
    },
    /// Who this request's session belongs to.
    WhoAmI,
    /// End this request's session (and only it). On a trusted device it
    /// forgets the device for this user too: the next time is a
    /// full sign-in.
    Logout,
    /// The session user's live sessions on every device.
    ListSessions,
    /// How the server would play `id` for this client with these tracks.
    /// Without a selection the server chooses them from the user's
    /// preferences and says which in the reply.
    PlaybackPlan {
        id: MediaId,
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        selection: Option<Selection>,
        /// How a picked bitmap subtitle is shown.
        bitmap: BitmapSubtitles,
        /// What the screen shows now (PGPU-06): its HDR formats and bit
        /// depth, over Hello's, for this plan. `None` or left out, Hello's.
        #[serde(default)]
        display: Option<DisplayCapabilities>,
    },
    /// Plan `id` and, if it plays directly, open a playback session to
    /// read it through. Without a selection, as for `PlaybackPlan`.
    StartPlayback {
        id: MediaId,
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        selection: Option<Selection>,
        /// Where to start, for a converted playback: the encode
        /// begins there. Direct play reads from wherever the client likes.
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        start_ms: Option<u64>,
        /// How a picked bitmap subtitle is shown.
        bitmap: BitmapSubtitles,
        /// The quality the viewer chose for it: for the link, at
        /// most a bitrate, or the original.
        quality: Quality,
        /// What the screen shows now (PGPU-06): its HDR formats and bit
        /// depth, over Hello's, for this plan and the playback it starts;
        /// a re-plan without one keeps it. `None` or left out, Hello's.
        #[serde(default)]
        display: Option<DisplayCapabilities>,
        /// What the device that will show it plays, in place of
        /// Hello's, for this playback and its re-plans: a server that plays
        /// on to one of its own devices (a paired server's proxy) has the
        /// plan made for that device over its one connection. `display`
        /// applies over it. Left out, Hello's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capabilities: Option<spoolframe_types::ClientCapabilities>,
        /// The share of an uplink the playback goes on over, bits per
        /// second: a server that plays it on to its own device
        /// (a paired server's proxy) sends its own, at the start and at
        /// each re-plan, and the plan keeps under it as under this
        /// server's own share. Left out, this server's share alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        onward_share: Option<u64>,
        /// Where a track's play was started ([`crate::recently_played`]),
        /// kept with its play for Home's "Recently played" row. Needs no
        /// feature; left out, the play has no source and shows its album.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<crate::recently_played::PlaySource>,
    },
    /// End a playback now, and any encode for it.
    StopPlayback {
        handle: PlaybackHandle,
    },
    /// Recover a handle's configuration revision after reconnecting or
    /// reopening an SDK. This does not change the encoder's epoch.
    PlaybackRevision {
        handle: PlaybackHandle,
    },
    /// Restart a converted playback's encode at `position_ms`:
    /// reads then name the new epoch and start at offset 0.
    SeekPlayback {
        handle: PlaybackHandle,
        position_ms: u64,
    },
    /// Set or change the session user's PIN: 4 to 8 digits. `Done`.
    ///
    /// A user with no PIN sets their first with no `proof`, from a session
    /// that signed in within the last 10 minutes; an older one gets
    /// `RecentSignInRequired`. A user who has one changes it only with a
    /// [`PinProof`]: the current PIN, or the account password when the PIN
    /// is forgotten. Without one it is `InvalidInput`. A locked session
    /// gets `ProfileLocked`.
    SetPin {
        pin: String,
        proof: Option<PinProof>,
    },
    /// Remove the session user's PIN, and its requirement on every device,
    /// with a [`PinProof`], checked as for `SetPin`. `Done`; also for a
    /// user with no PIN (any PIN passes then).
    ClearPin {
        proof: PinProof,
    },
    /// Unlock this session on this connection with the user's PIN.
    /// Wrong PINs are rate-limited; after 10 in a row the session on this
    /// device is revoked (`Unauthenticated`): sign in with the password.
    /// `Done`.
    UnlockProfile {
        pin: String,
    },
    /// The devices the session user has signed in from. `Devices`.
    ListDevices,
    /// Begin making an app passkey for the session user:
    /// `PasskeyRegistrationBegun`, a nonce, as for `BeginPasskeySignIn`.
    /// Needs a session signed in within the last 10
    /// minutes, or `RecentSignInRequired`: confirm it is the user
    /// (`ConfirmPassword`, `BeginConfirmPasskey`) first.
    BeginPasskeyRegistration,
    /// Keep the passkey made for it, in the session that began it: `Done`.
    /// One that does not verify is `InvalidCredentials`; a name that is
    /// not 1 to 64 characters `InvalidInput` (the challenge is not used
    /// up then).
    FinishPasskeyRegistration(FinishPasskeyRegistration),
    /// The session user's passkeys, the web UI's and the apps', oldest
    /// first: `Passkeys`.
    ListPasskeys,
    /// Rename one of them (`id` from `Passkeys`): `Done`. A name that is
    /// not 1 to 64 characters (trimmed) is `InvalidInput`; an `id` that is
    /// not one of the session user's passkeys `NotFound`.
    RenamePasskey {
        id: CredentialId,
        name: String,
    },
    /// Remove one of them: `Done`. Needs a session signed in within the
    /// last 10 minutes, or `RecentSignInRequired`; the user's last way to
    /// sign in is `LastSignInMethod`; an `id` that is not one of their
    /// passkeys `NotFound`.
    RemovePasskey {
        id: CredentialId,
    },
    /// Confirm it is the session user, with their account password, so
    /// that a session signed in long ago may make a change that needs a
    /// recent sign-in (`ApproveDeviceSignIn`, `BeginPasskeyRegistration`,
    /// `RemovePasskey`, `SetPinRequired` with `required: false`):
    /// `Confirmed`, and this session counts as signed in now, for 10
    /// minutes. Only this session; the user's others are as they were.
    ///
    /// Checked as `LoginPassword` checks it: a wrong one is a failed
    /// sign-in for the user's username from this device
    /// (`InvalidCredentials`, then `RateLimited`, one limit with
    /// `LoginPassword` and the web UI's confirmation). A user with no
    /// password gets `NoPassword`, with nothing counted: confirm with an
    /// app passkey. A locked session gets `ProfileLocked`. The PIN is
    /// never a confirmation: it guards switching profiles on a shared
    /// device, and is weaker than a sign-in.
    ConfirmPassword(ConfirmPassword),
    /// Change the session user's password: `Done`. `current_password` is
    /// checked as `LoginPassword` checks it (a wrong one is
    /// `InvalidCredentials`, counted towards the same limit). A
    /// `new_password` the server does not take, or the same as the current
    /// one, is `InvalidInput`. Every other session of the user's ends, on
    /// the web and on devices. The way out of a session a one-time
    /// password opened (`PasswordChangeRequired`): this session may then
    /// do anything again. A user with no password gets `NoPassword`: set
    /// one in the web UI. Not for a portable user (`NotForPortableUsers`).
    ChangePassword(ChangePassword),
    /// Begin confirming it is the session user with one of their app
    /// passkeys: `PasskeySignInBegun`, a nonce as for
    /// `BeginPasskeySignIn`, listing their app passkeys only. The nonce is
    /// this session's on this device, for 5
    /// minutes; beginning again replaces it. A user with no app passkey
    /// gets `NotFound`; one whose passkey sign-ins are limited
    /// `RateLimited`. A locked session gets `ProfileLocked`.
    BeginConfirmPasskey,
    /// Finish it with what the passkey signed: `Confirmed`, as for
    /// `ConfirmPassword`. A passkey that is not the session user's, a
    /// challenge that is not this session's, or anything else that does
    /// not verify is `InvalidCredentials`, counted as a failed passkey
    /// sign-in (then `RateLimited`).
    FinishConfirmPasskey(FinishPasskeySignIn),
    /// The session user's Plex account link: `PlexLink`. Read
    /// only; a client links or unlinks by opening `<web_url>/profile`.
    GetPlexLink,
    /// Ask for the session user's PIN on `device` (an endpoint id from
    /// `Devices`; this device if left out), or stop asking. A locked
    /// session cannot ask this (nor anything but `WhoAmI` and
    /// `UnlockProfile`). Stopping the requirement needs recent authentication.
    /// `Done`.
    SetPinRequired {
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        device: Option<String>,
        required: bool,
    },
    /// Which device shows sign-in code `code`, to ask the user
    /// before approving it. `DeviceSignInRequest`; `NotFound` for a code
    /// that is not pending (guesses are rate-limited).
    LookupDeviceSignIn {
        #[debug("<hidden>")]
        code: String,
    },
    /// Sign the device showing `code` in as the session user. `Done`.
    /// Requires recent authentication; an old session cannot mint a fresh one.
    ///
    /// `remember`: the approver's answer to the device's request to be
    /// trusted (`DeviceSignInRequest::remember`). The device is
    /// trusted only if it asked and this is true; this cannot trust a
    /// device that did not ask.
    ApproveDeviceSignIn {
        #[debug("<hidden>")]
        code: String,
        remember: bool,
    },
    /// Trust `device` (an endpoint id from `Devices`; this device if left
    /// out) for the session user, or stop. `Done`.
    ///
    /// - Turning trust on, or auto-login on, works for this device only
    ///   (`InvalidInput` for another: trust another device from the web
    ///   UI), and needs a recent sign-in (`RecentSignInRequired`).
    /// - Auto-login needs trust (`InvalidInput` without). It turns
    ///   auto-login off for the device's other users, and the PIN
    ///   requirement off for this user there.
    /// - Turning trust off works for any of the user's devices, and ends
    ///   the user's sessions there, this one too if it is this device.
    ///   For another device it needs a recent sign-in; for this one it
    ///   needs only the session.
    /// - A device that is not the user's is `NotFound`.
    SetDeviceTrust {
        device: Option<String>,
        trusted: bool,
        auto_login: bool,
    },
    /// Delete one of the session user's other devices: `device`
    /// is an endpoint id from `Devices`. `Done`. The user's sessions
    /// there are deleted, and with them its trust and PIN requirement; it
    /// leaves `Devices`, and if it signs in again it is listed as new.
    /// Other users' sessions on that device are kept.
    ///
    /// - Always needs a recent sign-in (`RecentSignInRequired`).
    /// - This device is `InvalidInput`: sign out with `Logout`.
    /// - A device that is not the user's is `NotFound`.
    ForgetDevice {
        device: String,
    },
    /// Refuse it: the device stops waiting. `Done`.
    DenyDeviceSignIn {
        #[debug("<hidden>")]
        code: String,
    },
    /// Pick another subtitle (or none) for a playing playback: it
    /// is planned again with the same audio. A plan that plays directly
    /// only changes what `ReadSubtitle` gives; a converted one restarts its
    /// encode at `position_ms` as a new epoch, from offset 0 (a burned-in
    /// subtitle is in the picture). `PlaybackChanged`; `CannotPlay` leaves
    /// the playback as it was.
    ChangeSubtitle {
        handle: PlaybackHandle,
        subtitle: Option<u32>,
        bitmap: BitmapSubtitles,
        position_ms: u64,
        /// What the screen shows now (PGPU-06), over Hello's, for this
        /// plan and the playback from then on. `None` or left out, what the
        /// playback started with.
        #[serde(default)]
        display: Option<DisplayCapabilities>,
        /// The share of an uplink the playback goes on over, bits per
        /// second: a server that plays it on to its own device
        /// (a paired server's proxy) sends its own, at the start and at
        /// each re-plan, and the plan keeps under it as under this
        /// server's own share. Left out, this server's share alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        onward_share: Option<u64>,
    },
    /// Pick another audio track for a playing playback (feature
    /// `spoolframe:change-audio`): `audio` is its place in the item's
    /// audio tracks. It is planned again with the same subtitle and
    /// restarts at `position_ms` as a new epoch, from offset 0, as
    /// `ChangeSubtitle`'s does; a direct play's new plan is read from
    /// the start of the file as before. The track is also kept as the
    /// person's pick for the series or movie (`SetTrackOverride`'s audio
    /// part; the subtitle part stays). `PlaybackChanged`; `CannotPlay`
    /// leaves the playback as it was, and a track the item does not
    /// have is `InvalidInput`.
    ChangeAudio {
        handle: PlaybackHandle,
        audio: u32,
        bitmap: BitmapSubtitles,
        position_ms: u64,
        /// As `ChangeSubtitle`'s.
        #[serde(default)]
        display: Option<DisplayCapabilities>,
        /// As `ChangeSubtitle`'s.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        onward_share: Option<u64>,
    },
    /// Plan a playing playback again for `quality`: the viewer
    /// chose another, or, with `Auto`, the device found its link too slow
    /// for a direct play that stalls. The same tracks, and `bitmap` as
    /// `ChangeSubtitle` takes it. A plan that changes restarts at
    /// `position_ms` as a new epoch, from offset 0, as `ChangeSubtitle`
    /// does; one that does not is answered as it is, nothing restarted.
    /// `PlaybackChanged`.
    ChangeQuality {
        handle: PlaybackHandle,
        quality: Quality,
        bitmap: BitmapSubtitles,
        position_ms: u64,
        /// What the screen shows now (PGPU-06), over Hello's, for this
        /// plan and the playback from then on. `None` or left out, what the
        /// playback started with.
        #[serde(default)]
        display: Option<DisplayCapabilities>,
        /// The share of an uplink the playback goes on over, bits per
        /// second: a server that plays it on to its own device
        /// (a paired server's proxy) sends its own, at the start and at
        /// each re-plan, and the plan keeps under it as under this
        /// server's own share. Left out, this server's share alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        onward_share: Option<u64>,
    },
    /// A converted playback's HLS playlist.
    GetManifest {
        handle: PlaybackHandle,
        kind: ManifestKind,
        /// For a media playlist, the variant's: a ladder's rung,
        /// as `v{n}/media.m3u8` in the multivariant playlist. 0 for one
        /// encode, and for the other kinds.
        variant: u32,
    },
    /// The selected external subtitle of a playback, one chunk of it.
    /// One the server reads as text answers
    /// `SubtitleNotReady` until it is done: ask again.
    ///
    /// The reply is `SubtitleChunk`: at most [`SUBTITLE_CHUNK`] bytes of
    /// the file from `offset`, `total`, the file's length, and `version`,
    /// which names the file as it was when the chunk was read. Ask from
    /// the end of each chunk, with the first chunk's `version`, until
    /// `total` bytes are read; an `offset` at or past the end answers no
    /// bytes. When the file is no longer the one `version` names, the
    /// answer is `SubtitleChanged`: the chunks read so far are of a file
    /// that is gone, so start again from 0. The first read has no file
    /// to hold the server to, and sends no `version`.
    ReadSubtitle {
        handle: PlaybackHandle,
        offset: u64,
        version: Option<u64>,
    },
    /// Segment `n` (from 1) of an HLS playback's subtitle rendition:
    /// `Subtitle { format: WebVtt, .. }`, the cues over that segment's time,
    /// timed with `X-TIMESTAMP-MAP` to the video. `SubtitleNotReady` while
    /// the subtitle is made.
    ReadSubtitleSegment {
        handle: PlaybackHandle,
        n: u32,
    },
    /// The frame previews of a movie or episode, for scrubbing:
    /// `Previews`, `PreviewsNotReady` while the server makes them (asking
    /// puts the item first in line; ask again in a few seconds, and show
    /// the time alone meanwhile), or `NoPreviews`.
    GetPreviews {
        id: MediaId,
    },
    /// Where playback of a movie or episode has got to. Send it now and
    /// then while playing and on pause or stop; the server decides what is
    /// written, and when.
    UpdatePlaybackProgress {
        handle: PlaybackHandle,
        sequence: u64,
        position_ms: u64,
    },
    /// Experimental (`federation`): where the user got to in `id`,
    /// a paired server's (`fed:`) movie or episode, which plays from that
    /// server rather than from a playback of this one's: `Done`. Sent to
    /// the user's own server, as `UpdatePlaybackProgress` would be, now and
    /// then while playing and on pause or stop; the server decides what is
    /// written, and when. The paired server keeps nothing of it. An id
    /// that is not a paired server's is `InvalidInput`; one no longer
    /// available is `NotFound`. Unsupported unless this connection's
    /// `Hello` named the feature.
    UpdateWatchProgress {
        id: MediaId,
        position_ms: u64,
    },
    /// Feature `spoolframe:save-position`: where the session user stopped
    /// in `id`, a movie or an episode, saved with no playback: `Done`. It
    /// is a playback's last report and its stop together, for a playback
    /// the server ended before the app gave it up (the server restarted,
    /// the playback idled out). Continue watching, Next up and watched are
    /// as after that stop; no play is counted. An id of another kind is
    /// `NotFound` (it has no watch state), as is one the user may not see.
    /// A paired server's session (on behalf of its user) may not ask it:
    /// `Unauthenticated`, as for any request its token does not allow.
    SavePosition {
        id: MediaId,
        position_ms: u64,
        /// How long ago the user was there, counted by the device (a
        /// duration, so its clock need not be right). The end of a
        /// playback can be sent late; with an age, the position is saved
        /// as of then (the server's time as the request arrives, less
        /// the age), and only when the item's watch state has not
        /// changed since (it played again, on any device; it was
        /// marked): else nothing is written, and the answer is `Done`
        /// all the same. A card removed from Continue watching since
        /// stays removed. An age over 30 days counts as 30 days. Absent:
        /// now, whatever state there is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ago_ms: Option<u64>,
    },
    MarkWatched {
        id: MediaId,
    },
    MarkUnwatched {
        id: MediaId,
    },
    /// Remove the card `id`, a movie or an episode, from the session
    /// user's Continue watching or Next up, leaving its progress
    /// and watched state. Only that card: never the episode's whole show.
    /// `id` is the card's own, not its show's. Playing or marking it again
    /// brings it back. `Done`.
    HideFromContinueWatching {
        id: MediaId,
    },
    /// Undo a hide (an "Undo" toast). `Done`.
    UnhideFromContinueWatching {
        id: MediaId,
    },
    /// "Remove from Next up" (feature `spoolframe:next-up-remove`,
    /// [`crate::next_up`]): show `show`'s current run leaves the session
    /// user's Next up, whichever of its episodes is there. It comes back
    /// once they finish an episode of it after this. Progress and
    /// watched state stay. An id that is not a show's is `InvalidInput`.
    /// `Done`.
    HideShowFromNextUp {
        show: MediaId,
    },
    /// Undo `HideShowFromNextUp` (an "Undo" toast): `Done`.
    UnhideShowFromNextUp {
        show: MediaId,
    },
    /// "Never in Next up" (feature `spoolframe:next-up-remove`): show
    /// `show` stays off the session user's Next up whatever they watch,
    /// until `UnblockShowFromNextUp`. An id that is not a show's is
    /// `InvalidInput`. `Done`.
    BlockShowFromNextUp {
        show: MediaId,
    },
    /// Undo `BlockShowFromNextUp`, from an "Undo" toast or the list of
    /// blocked shows: `Done`.
    UnblockShowFromNextUp {
        show: MediaId,
    },
    /// The shows the session user keeps off Next up (feature
    /// `spoolframe:next-up-remove`): `ShowsBlockedFromNextUp`, the most
    /// recently blocked first.
    ShowsBlockedFromNextUp,
    /// The session user's home screen.
    Home,
    /// How the session user wants tracks chosen.
    GetTrackPreferences,
    /// Replace them, for every device of the user.
    SetTrackPreferences {
        preferences: TrackPreferences,
    },
    /// Use the tracks of `selection` in `id` for the rest of its series
    /// (an episode) or for it (anything else), by language and role. No
    /// subtitle in `selection` means subtitles off.
    SetTrackOverride {
        id: MediaId,
        selection: Selection,
    },
    /// Back to the preferences for `id`'s series or for it.
    ClearTrackOverride {
        id: MediaId,
    },
    /// Begin tying the session user's account to a portable identity:
    /// `TieChallenge`, a nonce for the identity to sign over
    /// ([`crate::portable::tie_message`]). The nonce is this session's,
    /// for its user, for `expires_in_secs` (5 minutes), and is used once,
    /// whatever `TieFinish` makes of it. Needs a session signed in within
    /// the last 10 minutes, or `RecentSignInRequired`. An account may be
    /// tied already: it ties any number of identities.
    TieBegin,
    /// Tie the session user's account to `user`, with `proof` that `user`
    /// signed the tie message over the nonce `TieBegin` gave: by the root,
    /// or by a device key with a credential for `user` that holds and is
    /// not revoked by any identity state this server has seen. `Done`.
    ///
    /// Needs a recent sign-in, as `TieBegin`. A nonce that is not this
    /// session's, is used or is over is `TieChallengeExpired`: begin
    /// again. A proof that does not hold is `InvalidCredentials`. An
    /// identity tied to another account here is `PortableIdTaken`; one
    /// tied to this account already is `Done`, changing nothing (its
    /// first tie date stands). The account's other ties stay.
    /// Nothing about the account moves: the tie is a link beside it.
    TieFinish {
        user: PortableUserId,
        proof: TieProof,
    },
    /// Sever the session user's tie to `user`: `Done`.
    /// Only that link goes; the account's other ties, its sessions (those
    /// opened with `user`'s credential too), passkeys and watch state stay
    /// as they are. Needs a recent sign-in. No tie to `user` on this
    /// account is `NotFound`.
    Untie {
        user: PortableUserId,
    },

    /// Make an invite ([`crate::invite_admin`]), as the web UI's
    /// `inviteCreate` does, with its limits: `InviteCreated`, the code
    /// shown this once. An admin's only (`AdminRequired`), and only after
    /// they confirmed it is them recently (`RecentSignInRequired`: confirm
    /// with `ConfirmPassword` or a passkey, then ask again). A
    /// `federation` invite is `InvalidInput` unless this connection's
    /// `Hello` named the experimental `federation` feature and the server
    /// has it on, as are fields out of their limits.
    CreateInvite(CreateInvite),
    /// The invites that can still be redeemed, newest first, made here or
    /// in the web UI: `Invites`. An admin's only; no confirmation needed.
    ListInvites,
    /// Revoke invite `id`: its code stops working, and what it made stays.
    /// `Done`. An admin's only, after a recent confirmation, as
    /// `CreateInvite`. One that is not live (revoked, expired, used up, or
    /// none) is `NotFound`.
    RevokeInvite {
        id: InviteId,
    },

    /// Experimental (`http-playback`; see [`crate::experimental`]):
    /// an HTTP URL for one of this session's playbacks, for a player with
    /// no Iroh (AirPlay first): `HttpPlaybackUrl`, or
    /// `HttpPlaybackRefused` with why not. Refused as `Off` unless this
    /// connection's `Hello` named the feature and the server's answer
    /// named it back. The URL is
    /// `http://<address>:<port>/<token>/master.m3u8` for HLS, `.../file`
    /// for direct play, its token unguessable and bound to this playback:
    /// it works until the playback ends or is stopped, or nothing asks for
    /// it for a while. Asked again, it may be the same URL. A newer
    /// server may change or drop this.
    HttpPlaybackUrl {
        handle: PlaybackHandle,
    },

    /// Experimental (`federation`; see [`crate::federation`]): pair
    /// this server with the one whose `federation` invite `link` is, as an
    /// admin pasting it in the web UI would: `ServerPaired`. Unsupported
    /// unless this connection's `Hello` named the feature and the
    /// server's answer named it back. An admin's only (`AdminRequired`),
    /// after a recent confirmation (`RecentSignInRequired`), as
    /// `CreateInvite`. A link that is not one, has no code, or is this
    /// server's own is `InvalidInput`; the other server's refusal of the
    /// code is the invite's own error (`InviteInvalid`, `InviteExpired`,
    /// `InviteExhausted`, `WrongInviteKind`, `RateLimited`), any other is
    /// `PairingRefused`; the other server unreachable is `Unavailable`.
    /// Look the code up on the other server first (`LookupInvite`): it
    /// tells the kind, the inviter and the key's fingerprint.
    PairServer(crate::federation::PairServer),

    /// Experimental (`federation`; see [`crate::federation`]):
    /// share libraries of this server with a paired one, as the app offers
    /// once `PairServer` paired them: `LibrariesShared`. Every user of the
    /// paired server may browse and watch them; a library shared already
    /// stays shared. Unsupported unless this connection's `Hello` named the
    /// feature and the server's answer named it back. An admin's only
    /// (`AdminRequired`), after a recent confirmation
    /// (`RecentSignInRequired`), as `PairServer`. A server not paired is
    /// `NotFound`; a library this server does not serve is `InvalidInput`,
    /// and then none is shared.
    ShareLibraries(crate::federation::ShareLibraries),

    /// Experimental (`federation`): show or hide paired server
    /// `server_id`'s own row on the user's Home (`HomeScreen::servers`):
    /// `Done`. Kept per user and server; a server's items stay in Continue
    /// watching either way. Unsupported unless this connection's `Hello`
    /// named the feature.
    SetServerRow {
        server_id: String,
        shown: bool,
    },

    /// Experimental (`federation`; see [`crate::federation`]):
    /// redeem a play token a paired server got from this one for one of
    /// its users: `PlayTokenRedeemed`, a session for that one item's
    /// playback. Pre-auth, on the strangers' budget as a sign-in is. The
    /// token works once, from the endpoint it was minted for, while its
    /// pair and the library's share are live; every failure is
    /// `Unauthenticated`, and the device asks its home server for a new
    /// token. The session reaches `StartPlayback` of that item and its own
    /// playback's controls and reads; anything else is `Unauthenticated`.
    /// A download token is redeemed the same way: its session
    /// reaches that item's download alone (`DownloadOptions`,
    /// `PrepareDownload`, `DownloadStatus`, `CancelDownload`, the
    /// `Download` read and `DownloadChanged`), or, for a device's token,
    /// its one download's read and status. It lives while the download is
    /// made and read, and ends at its `CancelDownload`.
    /// Unsupported unless this connection's `Hello` named the feature.
    RedeemPlayToken(crate::federation::RedeemPlayToken),

    /// Experimental (`federation`): where the paired server that
    /// `id`, a `fed:` item, is from may be dialled (`RemoteHints`), and
    /// whether this server holds a connection to it now. With none, it
    /// dials that server first and waits for it at most about 5 s; one
    /// not reached lately is offline at once. The device dials
    /// it with a short budget and asks `RemoteGrant` once it reached it; it
    /// plays `id` from this server otherwise. An id that is not a paired
    /// server's is `InvalidInput`; one not available here is `NotFound`.
    /// Unsupported unless this connection's `Hello` named the feature.
    RemoteHints {
        id: MediaId,
    },

    /// Experimental (`federation`): vouch for the session's user to
    /// the paired server `id` is from, for a play token bound to this
    /// device (`RemoteGranted`), which it redeems there
    /// (`RedeemPlayToken`). Each play asks its own. With that server
    /// offline to this one, and not reached by a dial for the play,
    /// `OriginOffline`: play `id` from this server. A
    /// portable guest is `NotForPortableUsers`; an item not shared, or not
    /// a paired server's, `NotFound`; that server unable to answer now,
    /// `Unavailable`. A proxied play asks for no grant: it is a
    /// `StartPlayback` of `id` here. Unsupported unless this connection's
    /// `Hello` named the feature.
    ///
    /// With `download`, the id of a download of `id` this server keeps:
    /// a download token instead, bound to this device and to that
    /// one download, which reads it on the paired server
    /// (`RemoteGranted::download` names it there). A download that is not
    /// the user's, or not of `id`, is `NotFound`.
    RemoteGrant {
        id: MediaId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        download: Option<crate::DownloadId>,
    },

    /// Experimental (`federation`): play the title `title` (any
    /// copy's id) from paired server `from`, or from this server with
    /// `None`: `Done`. Remembered for the user by the title's external
    /// ids, so every copy of it, here or on a paired server, plays from
    /// there (`SearchHit::play_from`, `Copies::play_from`) while that
    /// server has one. A title with no external ids has one copy:
    /// `InvalidInput`. A server not paired, or an item not found, is
    /// `NotFound`. Unsupported unless this connection's `Hello` named the
    /// feature.
    SetPlayFrom {
        title: MediaId,
        #[serde(default)]
        from: Option<String>,
    },

    /// Leave this server: `Done`, and every session of the user
    /// here is ended, this one too. Needs a recent sign-in
    /// (`RecentSignInRequired`): a local user confirms with
    /// `ConfirmPassword` or a passkey; a portable user signs in
    /// with its credential again, which opens a new session that counts as
    /// recent. What leaving does depends on who:
    ///
    /// - A portable user's grant is taken away, and its data here (watch
    ///   state, hidden rows, track preferences) is deleted. Coming back
    ///   takes a new invite.
    /// - A local account is set aside, not deleted: disabled and marked
    ///   as left, its sessions ended and its devices no longer trusted;
    ///   its data stays, and an admin can restore it.
    ///
    /// The last enabled admin (or the last with a password) cannot leave:
    /// `LastAdmin`. Nothing was changed then.
    LeaveServer,

    /// Playlists (feature `spoolframe:playlists`): every playlist
    /// the session user sees, theirs, shared with them and server-wide,
    /// each with whether it is pinned and where; and the notes of pinned
    /// ones that left their Pinned. `Playlists`.
    ListPlaylists,
    /// One playlist and a page of its entries, from `offset`, at most
    /// `limit` (200): `Playlist`. Items the user may not see are neither
    /// listed nor counted; an item whose file cannot be read now is
    /// listed as unavailable. One they do not see is `NotFound`.
    GetPlaylist {
        id: PlaylistId,
        offset: u32,
        limit: u32,
    },
    /// Make a playlist the session user owns: `PlaylistInfo`. A name is 1
    /// to 100 characters; `kinds` ticks at least one. `ServerWide` is an
    /// admin's only (`AdminRequired`); a share naming someone who is not a
    /// user here is `InvalidInput`.
    CreatePlaylist {
        name: String,
        kinds: Kinds,
        visibility: Visibility,
    },
    /// Rename a playlist, widen its kinds (never narrow them:
    /// `InvalidInput`), or change who sees it: `PlaylistInfo`. `None`
    /// leaves each as it is. Its owner's, or any admin's for a
    /// server-wide one; anyone else who sees it gets `PlaylistReadOnly`.
    /// Whoever no longer sees it is sent `PlaylistGone`, and loses its pin
    /// with a note.
    UpdatePlaylist {
        id: PlaylistId,
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        name: Option<String>,
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        kinds: Option<Kinds>,
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        visibility: Option<Visibility>,
    },
    /// Change a playlist's entries, as seen at `revision`: `PlaylistEdited`
    /// with its new revision. 1 to 100 edits, applied in order, all or
    /// none. Made on an older revision, the edits are redone on the newer
    /// one unless one removes or moves an entry changed since:
    /// `PlaylistConflict` ("Someone changed this playlist; reload"). An
    /// item of a kind the playlist does not take is `KindNotAllowed`. A
    /// read-only share gets `PlaylistReadOnly`.
    EditPlaylist {
        id: PlaylistId,
        revision: u64,
        edits: Vec<PlaylistEdit>,
    },
    /// Delete a playlist: `Done`. Its owner's, or any admin's for a
    /// server-wide one. Whoever had it pinned gets a note.
    DeletePlaylist {
        id: PlaylistId,
    },
    /// Pin a playlist the session user sees to their Pinned at `position`
    /// (0 first; past the end, last), or move it there: `Done`. Every
    /// device of theirs is sent `PinsChanged`.
    PinPlaylist {
        id: PlaylistId,
        position: u32,
    },
    /// Take a playlist out of their Pinned: `Done`, also when it was not
    /// there.
    UnpinPlaylist {
        id: PlaylistId,
    },
    /// Start or go on playing a playlist: `PlaylistItem`, the entry to
    /// play, or `PlaylistFinished` when nothing is left to play. With
    /// `from`, that entry (or the next playable one after it); without,
    /// the user's place: the entry they were in, if they had not finished
    /// it, else the one after it; with no place, the top. The settings are
    /// kept for the user and playlist, for `NextInPlaylist` and the next
    /// time. Unavailable entries, and with `skip_watched` watched ones,
    /// are passed. The client plays the item itself (`StartPlayback`),
    /// skipping its credits, and records progress as any playback does.
    PlayPlaylist {
        id: PlaylistId,
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        from: Option<crate::playlists::EntryId>,
        shuffle: bool,
        repeat: crate::playlists::Repeat,
        skip_watched: bool,
    },
    /// What plays after entry `after` ended or was skipped:
    /// `PlaylistItem`, or `PlaylistFinished` at the end with repeat off,
    /// which clears the place so the next `PlayPlaylist` starts at the
    /// top. The server keeps the place.
    NextInPlaylist {
        id: PlaylistId,
        after: crate::playlists::EntryId,
    },
    /// What plays next, without playing it (`spoolframe:playlist-upcoming`):
    /// `PlaylistUpcoming`, at most `limit` (100) entries after the session
    /// user's place, each the one `NextInPlaylist` would give after the
    /// one before. The round's order while shuffling, else the playlist's;
    /// from the start again with repeat all; with repeat one, the place's
    /// entry alone. With no place, from the top. Unavailable entries, and
    /// with `skip_watched` watched ones, are passed. Whoever sees the
    /// playlist. Only from a client that listed the feature; from any
    /// other, `Unsupported`.
    UpcomingInPlaylist {
        id: PlaylistId,
        limit: u32,
    },
    /// Keep how the session user plays a playlist, playing nothing
    /// (`spoolframe:playlist-upcoming`): `Done`. The place and the shuffled
    /// round stay. Shuffle turned on shuffles anew, from the place, so the
    /// whole playlist is ahead; turned off, the playlist's order, from the
    /// place. Whoever sees the playlist. Only from a client that listed
    /// the feature; from any other, `Unsupported`.
    SetPlaylistSettings {
        id: PlaylistId,
        shuffle: bool,
        repeat: crate::playlists::Repeat,
        skip_watched: bool,
    },
    /// Import the session user's Plex playlists, once: each video
    /// or music playlist of their linked Plex account, on every Plex
    /// server here, becomes a personal playlist of theirs, its items
    /// mapped to this server's: `PlexImport`, what was made and what did
    /// not map. Nothing is synced afterwards. With `dry_run`, nothing is
    /// made. Without a linked Plex account, `NotFound`; a portable user
    /// has none (`NotForPortableUsers`). Imported twice, made twice.
    ImportPlexPlaylists {
        dry_run: bool,
    },
    /// Forget the notes `ListPlaylists` gave: a client showed them.
    /// `Done`. Notes are per user, not per device.
    DismissPinNotes,
    /// Like tracks or albums: their tracks go to the top of the
    /// session user's Liked, in the order given, an album's in disc and
    /// track order; a track liked already stays where it is. An album
    /// likes the tracks it has now: one added to it later is not liked.
    /// `PlaylistInfo`, Liked as it is now. 1 to 100 items; anything but
    /// a track or an album is `KindNotAllowed`, an item not here
    /// `NotFound`. Liked again, nothing changes. Only from a client that
    /// listed `spoolframe:liked`; from any other, `Unsupported`.
    Like {
        items: Vec<MediaId>,
    },
    /// Take tracks, or every track of albums, out of the session user's
    /// Liked: `PlaylistInfo`, Liked as it is now. As `Like`
    /// takes them; one not liked is no change.
    Unlike {
        items: Vec<MediaId>,
    },
    /// Whom playlist `id` can be shared with: `ShareCandidates`, a page
    /// from `offset`, at most `limit` (200), by display name. Every
    /// enabled account here and every portable user granted access, but
    /// the session user; with a `query`, only those whose display name or
    /// username holds it, in any case (empty: everyone). Only whoever
    /// manages the playlist asks: anyone else who sees it gets
    /// `PlaylistReadOnly`, one who does not `NotFound`. Only from a client
    /// that listed `spoolframe:playlist-sharing`; from any other,
    /// `Unsupported`.
    ListShareCandidates {
        id: PlaylistId,
        query: String,
        offset: u32,
        limit: u32,
    },
    /// What the session user played lately: `Items`, each item
    /// once, by its latest counted play, newest first; a page from
    /// `offset`, at most `limit` (500), and how many in all. `kinds` keeps
    /// films, episodes or tracks only; `None`, every kind. An item gone
    /// from the library is left out of the page. Each item's
    /// `PlaybackState` has its `play_count` and `last_played_at`. Only
    /// from a client that listed `spoolframe:play-history`; from any
    /// other, `Unsupported`.
    RecentlyPlayed {
        kinds: Option<crate::playlists::Kinds>,
        offset: u32,
        limit: u32,
    },
    /// Take away a playlist's uploaded cover: `PlaylistInfo`, its
    /// `artwork` the mosaic again. Whoever may edit its entries may, as
    /// they may upload one (`SetPlaylistArt`, a resource request); anyone
    /// else who sees it, and anyone at all for Liked and All, gets
    /// `NotAllowed`. One without a cover is no change. Only from a client
    /// that listed `spoolframe:playlist-art`; from any other,
    /// `Unsupported`.
    RemovePlaylistArt {
        id: PlaylistId,
    },
    /// Sync item `id`'s subtitle `track` (its place in `Tracks`'
    /// `subtitles`) to the file, in the background: an external
    /// text subtitle (SRT, WebVTT, ASS) only. `SubtitleTiming`, its state
    /// `Syncing` (a track already syncing is left to it); the outcome comes
    /// as `SubtitleTimingChanged`, or in `Tracks` asked again. The track
    /// is served as it was until the sync is done, then synced; a sync
    /// that scores too low is not used (`Uncertain`). Anyone who can play
    /// the item may. Another track is `InvalidInput`, a track the item
    /// does not have `NotFound`. Only from a client that listed
    /// `spoolframe:subtitle-sync`; from any other, `Unsupported`.
    SyncSubtitle {
        id: MediaId,
        track: u32,
    },
    /// Serve item `id`'s subtitle `track` with its original timing again,
    /// for everyone: the sync is set aside, the offset kept.
    /// `SubtitleTiming`. As `SyncSubtitle` for who may and which tracks.
    UseOriginalSubtitleTiming {
        id: MediaId,
        track: u32,
    },
    /// Move item `id`'s subtitle `track` by `offset_ms` (positive: later)
    /// on top of its timing, for everyone; 0 resets it. At most
    /// ten minutes either way (`InvalidInput`). The track records who set
    /// it and when. `SubtitleTiming`. As `SyncSubtitle` for who may and
    /// which tracks.
    SetSubtitleOffset {
        id: MediaId,
        track: u32,
        offset_ms: i64,
    },
    /// Search the subtitle sites the admin turned on (OpenSubtitles,
    /// SubDL, or both) for item `id`'s subtitles in `language` (an ISO
    /// 639-1 code such as `en`, or `pt-BR`), or, with none, in the
    /// languages the server offers first. Both sites are asked at
    /// once and their results are one list, `SubtitleResults`, best
    /// first: those found by the file's hash (made for this release), then
    /// the rest by rating and downloads, machine-translated and AI-made
    /// after people's, ones removed before as bad last; its `sources` say
    /// how each site's part went. Kept a day per site, item and language.
    /// Anyone who can play the item may. `NoSubtitleSource` when the
    /// server has none set up. When every site failed, the first one's
    /// error: `Unavailable` when it cannot be reached, `RateLimited` when
    /// it asks to wait, `QuotaExhausted` when it is out. Only from a client
    /// that listed `spoolframe:subtitle-search`; from any other,
    /// `Unsupported`.
    SearchSubtitles {
        id: MediaId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
    },
    /// Download result `result` (`SubtitleResult::id`) of a search for
    /// item `id`, from the site that found it: the
    /// item gains an external subtitle track for everyone, usable at once
    /// (`SubtitleDownloaded`). One not found by the file's hash is synced
    /// in the background (`spoolframe:subtitle-sync`). The same result
    /// downloaded again gives the same track, at no cost. `NotFound` for a
    /// `result` no search of the item listed lately (search again);
    /// `NotAllowed` for a user the admin took downloads from;
    /// `QuotaExhausted` when the server's account or the user's own daily
    /// limit is used up; `InvalidInput` for a file that is not a subtitle
    /// the server reads. Otherwise as `SearchSubtitles`.
    DownloadSubtitle {
        id: MediaId,
        result: String,
    },
    /// Remove item `id`'s downloaded subtitle `download`
    /// (`SubtitleDownload::id`), for everyone: its files go, and
    /// the result is listed last in the item's searches, marked rejected.
    /// The one who downloaded it, or an admin, may: `NotAllowed` for
    /// anyone else. `Done`; a download already removed is `Done` too.
    RemoveSubtitleDownload {
        id: MediaId,
        download: crate::SubtitleDownloadId,
    },

    /// What the device may download of film or episode `id`
    /// (`spoolframe:downloads`): `DownloadOptions`, its tracks, the choice
    /// to show first, the profiles, what original quality would be, and
    /// the subtitles a download would leave out. Anyone who can play the
    /// item may ask. Only from an iPhone, iPad, Mac or Linux client
    /// (`Hello.platform`); from any other, and from a client that did not
    /// list the feature, `Unsupported`. With `spoolframe:music-downloads`
    /// too, `id` may be a track: its one audio track, no
    /// profiles, and what `original` would be.
    ///
    /// `device` is read only from a paired server playing its user's part
    /// (a download token's session): the device the download is
    /// for, in place of the connection's `Hello`.
    DownloadOptions {
        id: MediaId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<crate::downloads::DownloadDevice>,
    },
    /// Prepare a download of film or episode `id` from `source` with
    /// `tracks`: `Download`, its id and state. The same user's
    /// same request is the same id, ready at once when its file is; one
    /// that failed is tried again. The file is made in the background;
    /// `DownloadChanged` tells its state as it moves. A track the item
    /// does not have, or a source or choice this build does not know, is
    /// `InvalidInput`; a profile not there `NotFound`. As
    /// `DownloadOptions` for who may and from where. A track (with
    /// `spoolframe:music-downloads`) takes `original` or `aac256`, and
    /// `tracks` is not read; a film or an episode is refused `aac256`.
    /// `device` as for `DownloadOptions`.
    PrepareDownload {
        id: MediaId,
        source: crate::downloads::DownloadSource,
        tracks: crate::downloads::DownloadTracks,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<crate::downloads::DownloadDevice>,
    },
    /// The session user's downloads `ids`: `Downloads`, those
    /// they have in order, and in `gone` each id they have not (never
    /// theirs, cancelled, or no longer kept), so one such id never fails
    /// the rest; at most [`crate::downloads::MAX_ASKED`] ids.
    DownloadStatus {
        ids: Vec<DownloadId>,
    },
    /// Cancel download `id`, as the device also does once it has
    /// the file whole and its SHA-256 checked: `Done`. Its file goes once
    /// no download names it and no one reads it; one being made stops. An
    /// id that is not the session user's, or was cancelled, is `NotFound`.
    CancelDownload {
        id: DownloadId,
    },
    /// Where the device got to in films and episodes while it had no
    /// server (`spoolframe:downloads`): `OfflineWatchSynced`, an
    /// outcome per entry, in order. `device_now` is the device's clock
    /// now, in Unix seconds: each entry's `at` is moved by the difference
    /// to the server's clock, and kept no later than now. An entry is
    /// written only when it is newer than what the server has (newest
    /// wins, whichever device it came from); watched is judged by the
    /// server's rules from the position and the item's credits, or taken
    /// from `watched: true`. At most [`crate::downloads::MAX_ASKED`]
    /// entries; one with neither a position nor `watched` is
    /// `InvalidInput`. As `DownloadOptions` for from where.
    SyncOfflineWatch {
        device_now: i64,
        entries: Vec<crate::downloads::OfflineWatch>,
    },
    /// What the music downloads a device follows hold now
    /// (`spoolframe:music-downloads` with `spoolframe:downloads`):
    /// `MusicDownloadChanges`, one change per artist, per playlist, then
    /// Liked, in that order, and a cursor to ask with next time. With
    /// `since`, the cursor of the last answer, each thing that holds the
    /// same tracks is `unchanged`; else, and with no cursor, its tracks
    /// now, in full, for the device to compare with what it keeps. A
    /// cursor this server cannot read is no cursor. Asked each time the
    /// device reaches the server. At most
    /// [`crate::downloads::MAX_FOLLOWED`] artists and playlists together;
    /// an id that is not an artist, or All, is `InvalidInput`; Liked
    /// needs `spoolframe:liked` too (`Unsupported` without). Only the
    /// tracks the user may see. As `DownloadOptions` for from where.
    MusicDownloadChanges {
        artists: Vec<MediaId>,
        playlists: Vec<String>,
        liked: bool,
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        since: Option<String>,
    },
    /// What the device played and liked while it had no server
    /// (`spoolframe:music-downloads`): `OfflinePlaysSynced`, an outcome per
    /// play and per like, in order. `device_now` is the device's clock
    /// now, in Unix seconds: each `at` is moved by the difference to the
    /// server's clock, and kept no later than now. Each play of a track is
    /// recorded once, counted as the server's rules say from
    /// `played_ms`: it is in play counts and last played. A like or an
    /// unlike is made only when newer than the track's last change on the
    /// server (newest wins, whichever device made it); likes need
    /// `spoolframe:liked` too (`Unsupported` without). At most
    /// [`crate::downloads::MAX_ASKED`] plays and likes together. As
    /// `DownloadOptions` for from where.
    SyncOfflinePlays {
        device_now: i64,
        plays: Vec<crate::downloads::OfflinePlay>,
        liked: Vec<crate::downloads::OfflineLike>,
    },

    /// What may be added to a download of film or episode `id` without
    /// fetching the film again (feature `spoolframe:download-addons`):
    /// `DownloadAddonOptions`, each audio track with its file's size, and
    /// each subtitle, with why one cannot be added. As `DownloadOptions`
    /// for who may and from where; a paired server's item is
    /// `Unsupported`.
    DownloadAddonOptions {
        id: MediaId,
    },
    /// One chunk of subtitle `subtitle` (its place in `Tracks`) of film or
    /// episode `id` as WebVTT, outside any playback (feature
    /// `spoolframe:download-addons`): `SubtitleChunk`, read as
    /// `ReadSubtitle`'s are, from `offset` with the first chunk's
    /// `version`. Text is converted; a subtitle file beside the film or
    /// downloaded from a subtitle site is as it is served, synced or
    /// offset; pictures are read as text, and the answer is
    /// `SubtitleNotReady` until that is done: ask again. On an Apple
    /// device the cues are on the timeline of the MP4 the server
    /// downloads, which keeps the film's timestamps: a film whose first
    /// frame is at 10 s has its cues 10 s later than the film's own
    /// subtitle file says. As `DownloadAddonOptions` for who may.
    ReadTrackSubtitle {
        id: MediaId,
        subtitle: u32,
        offset: u64,
        version: Option<u64>,
    },
    /// Prepare audio track `audio` (its place in `Tracks`) of film or
    /// episode `id` as a file of its own (feature
    /// `spoolframe:download-addons`): `Download`, a download like any
    /// other, which `DownloadStatus`, the `download` read,
    /// `CancelDownload` and `DownloadChanged` all name. An M4A on an
    /// Apple device, a Matroska audio file (`.mka`) on Linux; the track
    /// as it is when the device plays its codec, else converted as a
    /// download's would be. It carries the track's language, and the
    /// film's timestamps, as the film's download does. As
    /// `DownloadAddonOptions` for who may.
    PrepareAudioAddon {
        id: MediaId,
        audio: u32,
    },

    /// Keep `report` for the server's admins to read (feature
    /// `spoolframe:diagnostics`): `DiagnosticsSent`, with its id. Any
    /// signed-in user may, a paired server's token may not. A part over
    /// its limit (`crate::diagnostics`) is `InvalidInput`, saying which:
    /// nothing is cut. One a minute from a session; another sooner is
    /// `RateLimited`. Not sent again by itself: a second is a second
    /// report.
    SendDiagnostics {
        report: crate::diagnostics::DiagnosticsReport,
    },

    /// Make a device sign-in for the TV whose key is `device` (64 hex
    /// digits), as the session user, for the TV to redeem with
    /// `AwaitDeviceSignIn` (feature `spoolframe:phone-sign-in`):
    /// `DeviceSignInOffered`. The phone reached the TV directly
    /// ([`crate::phone_sign_in`]) and hands it the request; no session is
    /// made until the TV asks, and only the endpoint `device` may.
    ///
    /// - `device_name` and `platform` are the TV's, as it told the phone:
    ///   what its session is listed as.
    /// - `remember` trusts the TV for the user once it signs in: the
    ///   approver's choice, as `ApproveDeviceSignIn`'s.
    ///
    /// As `ApproveDeviceSignIn`: a local account's session, a portable
    /// identity's tied one included (`NotForPortableUsers` otherwise),
    /// signed in within 10 minutes (`RecentSignInRequired`). `device`
    /// that is not a key is `InvalidInput`, as is this device's own. Too
    /// many sign-ins pending for the TV, or on the server, is
    /// `RateLimited`. An offer the TV does not redeem in time
    /// (`expires_in_ms`) ends with nothing made.
    OfferDeviceSignIn {
        device: String,
        device_name: String,
        platform: Platform,
        remember: bool,
    },

    /// Home's one "Recently played" row of every kind (feature
    /// `spoolframe:recently-played-row`): `RecentlyPlayedRow`, at most
    /// `limit` cards ([`crate::recently_played::MAX_ROW`]), newest first,
    /// each once, at its latest counted play, as the user's
    /// `RecentlyPlayedPreferences` say. A kind they hid is left out; with
    /// every kind hidden the answer is empty, and the app shows no row. A
    /// playlist the user no longer sees shows the play's album instead.
    RecentlyPlayedRow {
        limit: u32,
    },
    /// How each kind shows in the user's row (feature
    /// `spoolframe:recently-played-row`): `RecentlyPlayedPreferences`; the
    /// defaults if they set none.
    RecentlyPlayedPreferences,
    /// Keep `preferences` as the user's (feature
    /// `spoolframe:recently-played-row`): `Done`.
    SetRecentlyPlayedPreferences {
        preferences: crate::recently_played::RecentlyPlayedPreferences,
    },

    /// Drop what the server kept from Plex of `target` (feature
    /// `spoolframe:catalog-changes`, [`crate::catalog_changes`]): `Done`.
    /// The next read of it asks Plex; nothing is read ahead, and image
    /// files are kept. Connections with the feature are sent
    /// `ContentChanged` for it.
    ///
    /// - An item or a library the person does not see is `NotFound`.
    /// - A target that is not a Plex item or library (a meta library, a
    ///   paired server's, an unknown one) is `InvalidInput`.
    /// - `Everything` from someone who is not an admin is
    ///   `AdminRequired`.
    /// - A second flush by the same account within
    ///   [`crate::catalog_changes::FLUSH_EVERY`] is `RateLimited`, with
    ///   the time to wait.
    /// - A paired server's session is `Unauthenticated`, as every
    ///   request outside its token's reach.
    FlushCatalog {
        target: crate::catalog_changes::FlushTarget,
    },

    /// A request type this build does not know; answered with
    /// [`Error::Unsupported`].
    #[serde(other)]
    Unknown,
}

/// Which episode `NextEpisode` finds after the one given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
pub enum NextMode {
    /// The one right after it.
    InOrder,
    /// The first after it the user has not watched.
    FirstUnwatched,
}

/// Which request, without its fields. Exhaustive on purpose, unlike
/// [`Request`]: a match over it fails to build when a request is added,
/// which is its point. The server's own crates class requests by it.
///
/// Outside semver: behind `unstable-request-kind`, it gains a variant in
/// any release that adds a request, a patch release included. Never sent:
/// it has no serde form.
#[cfg(any(test, feature = "unstable-request-kind"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RequestKind {
    Hello,
    AuthMethods,
    LoginPassword,
    Ping,
    ActivateProfile,
    PlaybackProgressSequence,
    BeginDeviceSignIn,
    AwaitDeviceSignIn,
    BeginPasskeySignIn,
    FinishPasskeySignIn,
    TrustedProfiles,
    ResumeProfile,
    RedeemInvite,
    BeginInvitePasskey,
    RedeemInviteWithPasskey,
    LookupInvite,
    BeginPortableSignIn,
    FinishPortableSignIn,
    RedeemPortableInvite,
    IdentityRecord,
    IdentityRecordByHandle,
    OfferPairing,
    FetchPairing,
    AnswerPairing,
    CollectPairing,
    Libraries,
    Items,
    ItemFilterValues,
    Item,
    NextEpisode,
    ShowNext,
    EpisodeOrder,
    ShowEpisodes,
    SetEpisodeOrder,
    Search,
    PersonItems,
    Tracks,
    WhoAmI,
    Logout,
    ListSessions,
    PlaybackPlan,
    StartPlayback,
    StopPlayback,
    PlaybackRevision,
    SeekPlayback,
    SetPin,
    ClearPin,
    UnlockProfile,
    ListDevices,
    BeginPasskeyRegistration,
    FinishPasskeyRegistration,
    ListPasskeys,
    RenamePasskey,
    RemovePasskey,
    ConfirmPassword,
    ChangePassword,
    BeginConfirmPasskey,
    FinishConfirmPasskey,
    GetPlexLink,
    SetPinRequired,
    LookupDeviceSignIn,
    ApproveDeviceSignIn,
    SetDeviceTrust,
    ForgetDevice,
    DenyDeviceSignIn,
    ChangeSubtitle,
    ChangeAudio,
    ChangeQuality,
    GetManifest,
    ReadSubtitle,
    ReadSubtitleSegment,
    GetPreviews,
    UpdatePlaybackProgress,
    UpdateWatchProgress,
    SavePosition,
    MarkWatched,
    MarkUnwatched,
    HideFromContinueWatching,
    UnhideFromContinueWatching,
    HideShowFromNextUp,
    UnhideShowFromNextUp,
    BlockShowFromNextUp,
    UnblockShowFromNextUp,
    ShowsBlockedFromNextUp,
    Home,
    GetTrackPreferences,
    SetTrackPreferences,
    SetTrackOverride,
    ClearTrackOverride,
    TieBegin,
    TieFinish,
    Untie,
    CreateInvite,
    ListInvites,
    RevokeInvite,
    HttpPlaybackUrl,
    PairServer,
    ShareLibraries,
    SetServerRow,
    RedeemPlayToken,
    RemoteHints,
    RemoteGrant,
    SetPlayFrom,
    LeaveServer,
    ListPlaylists,
    GetPlaylist,
    CreatePlaylist,
    UpdatePlaylist,
    EditPlaylist,
    DeletePlaylist,
    PinPlaylist,
    UnpinPlaylist,
    PlayPlaylist,
    NextInPlaylist,
    UpcomingInPlaylist,
    SetPlaylistSettings,
    ImportPlexPlaylists,
    DismissPinNotes,
    Like,
    Unlike,
    ListShareCandidates,
    RecentlyPlayed,
    RemovePlaylistArt,
    SyncSubtitle,
    UseOriginalSubtitleTiming,
    SetSubtitleOffset,
    SearchSubtitles,
    DownloadSubtitle,
    RemoveSubtitleDownload,
    DownloadOptions,
    PrepareDownload,
    DownloadStatus,
    CancelDownload,
    SyncOfflineWatch,
    MusicDownloadChanges,
    SyncOfflinePlays,
    DownloadAddonOptions,
    ReadTrackSubtitle,
    PrepareAudioAddon,
    SendDiagnostics,
    OfferDeviceSignIn,
    RecentlyPlayedRow,
    RecentlyPlayedPreferences,
    SetRecentlyPlayedPreferences,
    FlushCatalog,
    Unknown,
}

#[cfg(any(test, feature = "unstable-request-kind"))]
impl Request {
    /// Which request it is ([`RequestKind`]).
    pub const fn kind(&self) -> RequestKind {
        match self {
            Request::Hello(_) => RequestKind::Hello,
            Request::AuthMethods => RequestKind::AuthMethods,
            Request::LoginPassword(_) => RequestKind::LoginPassword,
            Request::Ping => RequestKind::Ping,
            Request::ActivateProfile => RequestKind::ActivateProfile,
            Request::PlaybackProgressSequence { .. } => RequestKind::PlaybackProgressSequence,
            Request::BeginDeviceSignIn { .. } => RequestKind::BeginDeviceSignIn,
            Request::AwaitDeviceSignIn { .. } => RequestKind::AwaitDeviceSignIn,
            Request::BeginPasskeySignIn { .. } => RequestKind::BeginPasskeySignIn,
            Request::FinishPasskeySignIn { .. } => RequestKind::FinishPasskeySignIn,
            Request::TrustedProfiles => RequestKind::TrustedProfiles,
            Request::ResumeProfile { .. } => RequestKind::ResumeProfile,
            Request::RedeemInvite(_) => RequestKind::RedeemInvite,
            Request::BeginInvitePasskey(_) => RequestKind::BeginInvitePasskey,
            Request::RedeemInviteWithPasskey(_) => RequestKind::RedeemInviteWithPasskey,
            Request::LookupInvite(_) => RequestKind::LookupInvite,
            Request::BeginPortableSignIn => RequestKind::BeginPortableSignIn,
            Request::FinishPortableSignIn(_) => RequestKind::FinishPortableSignIn,
            Request::RedeemPortableInvite(_) => RequestKind::RedeemPortableInvite,
            Request::IdentityRecord { .. } => RequestKind::IdentityRecord,
            Request::IdentityRecordByHandle { .. } => RequestKind::IdentityRecordByHandle,
            Request::OfferPairing(_) => RequestKind::OfferPairing,
            Request::FetchPairing { .. } => RequestKind::FetchPairing,
            Request::AnswerPairing { .. } => RequestKind::AnswerPairing,
            Request::CollectPairing { .. } => RequestKind::CollectPairing,
            Request::Libraries => RequestKind::Libraries,
            Request::Items { .. } => RequestKind::Items,
            Request::ItemFilterValues { .. } => RequestKind::ItemFilterValues,
            Request::Item { .. } => RequestKind::Item,
            Request::NextEpisode { .. } => RequestKind::NextEpisode,
            Request::ShowNext { .. } => RequestKind::ShowNext,
            Request::EpisodeOrder { .. } => RequestKind::EpisodeOrder,
            Request::ShowEpisodes { .. } => RequestKind::ShowEpisodes,
            Request::SetEpisodeOrder { .. } => RequestKind::SetEpisodeOrder,
            Request::Search(_) => RequestKind::Search,
            Request::PersonItems { .. } => RequestKind::PersonItems,
            Request::Tracks { .. } => RequestKind::Tracks,
            Request::WhoAmI => RequestKind::WhoAmI,
            Request::Logout => RequestKind::Logout,
            Request::ListSessions => RequestKind::ListSessions,
            Request::PlaybackPlan { .. } => RequestKind::PlaybackPlan,
            Request::StartPlayback { .. } => RequestKind::StartPlayback,
            Request::StopPlayback { .. } => RequestKind::StopPlayback,
            Request::PlaybackRevision { .. } => RequestKind::PlaybackRevision,
            Request::SeekPlayback { .. } => RequestKind::SeekPlayback,
            Request::SetPin { .. } => RequestKind::SetPin,
            Request::ClearPin { .. } => RequestKind::ClearPin,
            Request::UnlockProfile { .. } => RequestKind::UnlockProfile,
            Request::ListDevices => RequestKind::ListDevices,
            Request::BeginPasskeyRegistration => RequestKind::BeginPasskeyRegistration,
            Request::FinishPasskeyRegistration(_) => RequestKind::FinishPasskeyRegistration,
            Request::ListPasskeys => RequestKind::ListPasskeys,
            Request::RenamePasskey { .. } => RequestKind::RenamePasskey,
            Request::RemovePasskey { .. } => RequestKind::RemovePasskey,
            Request::ConfirmPassword(_) => RequestKind::ConfirmPassword,
            Request::ChangePassword(_) => RequestKind::ChangePassword,
            Request::BeginConfirmPasskey => RequestKind::BeginConfirmPasskey,
            Request::FinishConfirmPasskey(_) => RequestKind::FinishConfirmPasskey,
            Request::GetPlexLink => RequestKind::GetPlexLink,
            Request::SetPinRequired { .. } => RequestKind::SetPinRequired,
            Request::LookupDeviceSignIn { .. } => RequestKind::LookupDeviceSignIn,
            Request::ApproveDeviceSignIn { .. } => RequestKind::ApproveDeviceSignIn,
            Request::SetDeviceTrust { .. } => RequestKind::SetDeviceTrust,
            Request::ForgetDevice { .. } => RequestKind::ForgetDevice,
            Request::DenyDeviceSignIn { .. } => RequestKind::DenyDeviceSignIn,
            Request::ChangeSubtitle { .. } => RequestKind::ChangeSubtitle,
            Request::ChangeAudio { .. } => RequestKind::ChangeAudio,
            Request::ChangeQuality { .. } => RequestKind::ChangeQuality,
            Request::GetManifest { .. } => RequestKind::GetManifest,
            Request::ReadSubtitle { .. } => RequestKind::ReadSubtitle,
            Request::ReadSubtitleSegment { .. } => RequestKind::ReadSubtitleSegment,
            Request::GetPreviews { .. } => RequestKind::GetPreviews,
            Request::UpdatePlaybackProgress { .. } => RequestKind::UpdatePlaybackProgress,
            Request::UpdateWatchProgress { .. } => RequestKind::UpdateWatchProgress,
            Request::SavePosition { .. } => RequestKind::SavePosition,
            Request::MarkWatched { .. } => RequestKind::MarkWatched,
            Request::MarkUnwatched { .. } => RequestKind::MarkUnwatched,
            Request::HideFromContinueWatching { .. } => RequestKind::HideFromContinueWatching,
            Request::UnhideFromContinueWatching { .. } => RequestKind::UnhideFromContinueWatching,
            Request::HideShowFromNextUp { .. } => RequestKind::HideShowFromNextUp,
            Request::UnhideShowFromNextUp { .. } => RequestKind::UnhideShowFromNextUp,
            Request::BlockShowFromNextUp { .. } => RequestKind::BlockShowFromNextUp,
            Request::UnblockShowFromNextUp { .. } => RequestKind::UnblockShowFromNextUp,
            Request::ShowsBlockedFromNextUp => RequestKind::ShowsBlockedFromNextUp,
            Request::Home => RequestKind::Home,
            Request::GetTrackPreferences => RequestKind::GetTrackPreferences,
            Request::SetTrackPreferences { .. } => RequestKind::SetTrackPreferences,
            Request::SetTrackOverride { .. } => RequestKind::SetTrackOverride,
            Request::ClearTrackOverride { .. } => RequestKind::ClearTrackOverride,
            Request::TieBegin => RequestKind::TieBegin,
            Request::TieFinish { .. } => RequestKind::TieFinish,
            Request::Untie { .. } => RequestKind::Untie,
            Request::CreateInvite(_) => RequestKind::CreateInvite,
            Request::ListInvites => RequestKind::ListInvites,
            Request::RevokeInvite { .. } => RequestKind::RevokeInvite,
            Request::HttpPlaybackUrl { .. } => RequestKind::HttpPlaybackUrl,
            Request::PairServer(_) => RequestKind::PairServer,
            Request::ShareLibraries(_) => RequestKind::ShareLibraries,
            Request::SetServerRow { .. } => RequestKind::SetServerRow,
            Request::RedeemPlayToken(_) => RequestKind::RedeemPlayToken,
            Request::RemoteHints { .. } => RequestKind::RemoteHints,
            Request::RemoteGrant { .. } => RequestKind::RemoteGrant,
            Request::SetPlayFrom { .. } => RequestKind::SetPlayFrom,
            Request::LeaveServer => RequestKind::LeaveServer,
            Request::ListPlaylists => RequestKind::ListPlaylists,
            Request::GetPlaylist { .. } => RequestKind::GetPlaylist,
            Request::CreatePlaylist { .. } => RequestKind::CreatePlaylist,
            Request::UpdatePlaylist { .. } => RequestKind::UpdatePlaylist,
            Request::EditPlaylist { .. } => RequestKind::EditPlaylist,
            Request::DeletePlaylist { .. } => RequestKind::DeletePlaylist,
            Request::PinPlaylist { .. } => RequestKind::PinPlaylist,
            Request::UnpinPlaylist { .. } => RequestKind::UnpinPlaylist,
            Request::PlayPlaylist { .. } => RequestKind::PlayPlaylist,
            Request::NextInPlaylist { .. } => RequestKind::NextInPlaylist,
            Request::UpcomingInPlaylist { .. } => RequestKind::UpcomingInPlaylist,
            Request::SetPlaylistSettings { .. } => RequestKind::SetPlaylistSettings,
            Request::ImportPlexPlaylists { .. } => RequestKind::ImportPlexPlaylists,
            Request::DismissPinNotes => RequestKind::DismissPinNotes,
            Request::Like { .. } => RequestKind::Like,
            Request::Unlike { .. } => RequestKind::Unlike,
            Request::ListShareCandidates { .. } => RequestKind::ListShareCandidates,
            Request::RecentlyPlayed { .. } => RequestKind::RecentlyPlayed,
            Request::RemovePlaylistArt { .. } => RequestKind::RemovePlaylistArt,
            Request::SyncSubtitle { .. } => RequestKind::SyncSubtitle,
            Request::UseOriginalSubtitleTiming { .. } => RequestKind::UseOriginalSubtitleTiming,
            Request::SetSubtitleOffset { .. } => RequestKind::SetSubtitleOffset,
            Request::SearchSubtitles { .. } => RequestKind::SearchSubtitles,
            Request::DownloadSubtitle { .. } => RequestKind::DownloadSubtitle,
            Request::RemoveSubtitleDownload { .. } => RequestKind::RemoveSubtitleDownload,
            Request::DownloadOptions { .. } => RequestKind::DownloadOptions,
            Request::PrepareDownload { .. } => RequestKind::PrepareDownload,
            Request::DownloadStatus { .. } => RequestKind::DownloadStatus,
            Request::CancelDownload { .. } => RequestKind::CancelDownload,
            Request::SyncOfflineWatch { .. } => RequestKind::SyncOfflineWatch,
            Request::MusicDownloadChanges { .. } => RequestKind::MusicDownloadChanges,
            Request::SyncOfflinePlays { .. } => RequestKind::SyncOfflinePlays,
            Request::DownloadAddonOptions { .. } => RequestKind::DownloadAddonOptions,
            Request::ReadTrackSubtitle { .. } => RequestKind::ReadTrackSubtitle,
            Request::PrepareAudioAddon { .. } => RequestKind::PrepareAudioAddon,
            Request::SendDiagnostics { .. } => RequestKind::SendDiagnostics,
            Request::OfferDeviceSignIn { .. } => RequestKind::OfferDeviceSignIn,
            Request::RecentlyPlayedRow { .. } => RequestKind::RecentlyPlayedRow,
            Request::RecentlyPlayedPreferences => RequestKind::RecentlyPlayedPreferences,
            Request::SetRecentlyPlayedPreferences { .. } => {
                RequestKind::SetRecentlyPlayedPreferences
            }
            Request::FlushCatalog { .. } => RequestKind::FlushCatalog,
            Request::Unknown => RequestKind::Unknown,
        }
    }
}

impl Request {
    /// Served without a session.
    pub fn is_pre_auth(&self) -> bool {
        // Every request named, so a new one is placed on purpose.
        match self {
            Request::Hello(_)
            | Request::AuthMethods
            | Request::LoginPassword(_)
            | Request::Ping
            | Request::BeginDeviceSignIn { .. }
            | Request::AwaitDeviceSignIn { .. }
            | Request::BeginPasskeySignIn { .. }
            | Request::FinishPasskeySignIn { .. }
            | Request::TrustedProfiles
            | Request::ResumeProfile { .. }
            | Request::RedeemInvite(_)
            | Request::BeginInvitePasskey(_)
            | Request::RedeemInviteWithPasskey(_)
            | Request::LookupInvite(_)
            | Request::BeginPortableSignIn
            | Request::FinishPortableSignIn(_)
            | Request::RedeemPortableInvite(_)
            | Request::IdentityRecord { .. }
            | Request::IdentityRecordByHandle { .. }
            | Request::OfferPairing(_)
            | Request::FetchPairing { .. }
            | Request::AnswerPairing { .. }
            | Request::CollectPairing { .. }
            | Request::RedeemPlayToken(_) => true,
            Request::ActivateProfile
            | Request::PlaybackProgressSequence { .. }
            | Request::Libraries
            | Request::Items { .. }
            | Request::ItemFilterValues { .. }
            | Request::Item { .. }
            | Request::NextEpisode { .. }
            | Request::ShowNext { .. }
            | Request::EpisodeOrder { .. }
            | Request::ShowEpisodes { .. }
            | Request::SetEpisodeOrder { .. }
            | Request::Search(_)
            | Request::PersonItems { .. }
            | Request::Tracks { .. }
            | Request::WhoAmI
            | Request::Logout
            | Request::ListSessions
            | Request::PlaybackPlan { .. }
            | Request::StartPlayback { .. }
            | Request::StopPlayback { .. }
            | Request::PlaybackRevision { .. }
            | Request::SeekPlayback { .. }
            | Request::SetPin { .. }
            | Request::ClearPin { .. }
            | Request::UnlockProfile { .. }
            | Request::ListDevices
            | Request::BeginPasskeyRegistration
            | Request::FinishPasskeyRegistration(_)
            | Request::ListPasskeys
            | Request::RenamePasskey { .. }
            | Request::RemovePasskey { .. }
            | Request::ConfirmPassword(_)
            | Request::ChangePassword(_)
            | Request::BeginConfirmPasskey
            | Request::FinishConfirmPasskey(_)
            | Request::GetPlexLink
            | Request::SetPinRequired { .. }
            | Request::LookupDeviceSignIn { .. }
            | Request::ApproveDeviceSignIn { .. }
            | Request::SetDeviceTrust { .. }
            | Request::ForgetDevice { .. }
            | Request::DenyDeviceSignIn { .. }
            | Request::ChangeSubtitle { .. }
            | Request::ChangeAudio { .. }
            | Request::ChangeQuality { .. }
            | Request::GetManifest { .. }
            | Request::ReadSubtitle { .. }
            | Request::ReadSubtitleSegment { .. }
            | Request::GetPreviews { .. }
            | Request::UpdatePlaybackProgress { .. }
            | Request::UpdateWatchProgress { .. }
            | Request::SavePosition { .. }
            | Request::MarkWatched { .. }
            | Request::MarkUnwatched { .. }
            | Request::HideFromContinueWatching { .. }
            | Request::UnhideFromContinueWatching { .. }
            | Request::HideShowFromNextUp { .. }
            | Request::UnhideShowFromNextUp { .. }
            | Request::BlockShowFromNextUp { .. }
            | Request::UnblockShowFromNextUp { .. }
            | Request::ShowsBlockedFromNextUp
            | Request::Home
            | Request::GetTrackPreferences
            | Request::SetTrackPreferences { .. }
            | Request::SetTrackOverride { .. }
            | Request::ClearTrackOverride { .. }
            | Request::TieBegin
            | Request::TieFinish { .. }
            | Request::Untie { .. }
            | Request::CreateInvite(_)
            | Request::ListInvites
            | Request::RevokeInvite { .. }
            | Request::HttpPlaybackUrl { .. }
            | Request::PairServer(_)
            | Request::ShareLibraries(_)
            | Request::SetServerRow { .. }
            | Request::RemoteHints { .. }
            | Request::RemoteGrant { .. }
            | Request::SetPlayFrom { .. }
            | Request::LeaveServer
            | Request::ListPlaylists
            | Request::GetPlaylist { .. }
            | Request::CreatePlaylist { .. }
            | Request::UpdatePlaylist { .. }
            | Request::EditPlaylist { .. }
            | Request::DeletePlaylist { .. }
            | Request::PinPlaylist { .. }
            | Request::UnpinPlaylist { .. }
            | Request::PlayPlaylist { .. }
            | Request::NextInPlaylist { .. }
            | Request::UpcomingInPlaylist { .. }
            | Request::SetPlaylistSettings { .. }
            | Request::ImportPlexPlaylists { .. }
            | Request::DismissPinNotes
            | Request::Like { .. }
            | Request::Unlike { .. }
            | Request::ListShareCandidates { .. }
            | Request::RecentlyPlayed { .. }
            | Request::RemovePlaylistArt { .. }
            | Request::SyncSubtitle { .. }
            | Request::UseOriginalSubtitleTiming { .. }
            | Request::SetSubtitleOffset { .. }
            | Request::SearchSubtitles { .. }
            | Request::DownloadSubtitle { .. }
            | Request::RemoveSubtitleDownload { .. }
            | Request::DownloadOptions { .. }
            | Request::PrepareDownload { .. }
            | Request::DownloadStatus { .. }
            | Request::CancelDownload { .. }
            | Request::SyncOfflineWatch { .. }
            | Request::MusicDownloadChanges { .. }
            | Request::SyncOfflinePlays { .. }
            | Request::DownloadAddonOptions { .. }
            | Request::ReadTrackSubtitle { .. }
            | Request::PrepareAudioAddon { .. }
            | Request::SendDiagnostics { .. }
            | Request::OfferDeviceSignIn { .. }
            | Request::RecentlyPlayedRow { .. }
            | Request::RecentlyPlayedPreferences
            | Request::SetRecentlyPlayedPreferences { .. }
            | Request::FlushCatalog { .. }
            | Request::Unknown => false,
        }
    }

    /// The feature it belongs to, if any: the server answers it only on a
    /// connection where that feature is on, and is `Unsupported`
    /// otherwise. Every request is named here, so a new one is given its
    /// feature, or none, on purpose.
    pub fn feature(&self) -> Option<Feature> {
        match self {
            Request::BeginInvitePasskey(_) => Some(Feature::October2026),
            Request::RedeemInviteWithPasskey(_) => Some(Feature::October2026),
            Request::NextEpisode { .. } | Request::ShowNext { .. } => Some(Feature::October2026),
            Request::EpisodeOrder { .. }
            | Request::SetEpisodeOrder { .. }
            | Request::ShowEpisodes { .. } => Some(Feature::MetaLibraries),
            Request::DownloadAddonOptions { .. }
            | Request::ReadTrackSubtitle { .. }
            | Request::PrepareAudioAddon { .. } => Some(Feature::DownloadAddons),
            Request::SendDiagnostics { .. } => Some(Feature::Diagnostics),
            Request::ChangeAudio { .. } => Some(Feature::ChangeAudio),
            Request::OfferDeviceSignIn { .. } => Some(Feature::PhoneSignIn),
            Request::RecentlyPlayedRow { .. }
            | Request::RecentlyPlayedPreferences
            | Request::SetRecentlyPlayedPreferences { .. } => Some(Feature::RecentlyPlayedRow),
            Request::FlushCatalog { .. } => Some(Feature::CatalogChanges),
            Request::HideShowFromNextUp { .. }
            | Request::UnhideShowFromNextUp { .. }
            | Request::BlockShowFromNextUp { .. }
            | Request::UnblockShowFromNextUp { .. }
            | Request::ShowsBlockedFromNextUp => Some(Feature::NextUpRemove),
            Request::SavePosition { .. } => Some(Feature::SavePosition),
            Request::Hello { .. }
            | Request::AuthMethods
            | Request::LoginPassword { .. }
            | Request::Ping
            | Request::ActivateProfile
            | Request::PlaybackProgressSequence { .. }
            | Request::BeginDeviceSignIn { .. }
            | Request::AwaitDeviceSignIn { .. }
            | Request::BeginPasskeySignIn { .. }
            | Request::FinishPasskeySignIn { .. }
            | Request::TrustedProfiles
            | Request::ResumeProfile { .. }
            | Request::RedeemInvite { .. }
            | Request::LookupInvite { .. }
            | Request::BeginPortableSignIn
            | Request::FinishPortableSignIn { .. }
            | Request::RedeemPortableInvite { .. }
            | Request::IdentityRecord { .. }
            | Request::IdentityRecordByHandle { .. }
            | Request::OfferPairing { .. }
            | Request::FetchPairing { .. }
            | Request::AnswerPairing { .. }
            | Request::CollectPairing { .. }
            | Request::Libraries
            | Request::Items { .. }
            | Request::ItemFilterValues { .. }
            | Request::Item { .. }
            | Request::Search { .. }
            | Request::PersonItems { .. }
            | Request::Tracks { .. }
            | Request::WhoAmI
            | Request::Logout
            | Request::ListSessions
            | Request::PlaybackPlan { .. }
            | Request::StartPlayback { .. }
            | Request::StopPlayback { .. }
            | Request::PlaybackRevision { .. }
            | Request::SeekPlayback { .. }
            | Request::SetPin { .. }
            | Request::ClearPin { .. }
            | Request::UnlockProfile { .. }
            | Request::ListDevices
            | Request::BeginPasskeyRegistration
            | Request::FinishPasskeyRegistration { .. }
            | Request::ListPasskeys
            | Request::RenamePasskey { .. }
            | Request::RemovePasskey { .. }
            | Request::ConfirmPassword { .. }
            | Request::ChangePassword { .. }
            | Request::BeginConfirmPasskey
            | Request::FinishConfirmPasskey { .. }
            | Request::GetPlexLink
            | Request::SetPinRequired { .. }
            | Request::LookupDeviceSignIn { .. }
            | Request::ApproveDeviceSignIn { .. }
            | Request::SetDeviceTrust { .. }
            | Request::ForgetDevice { .. }
            | Request::DenyDeviceSignIn { .. }
            | Request::ChangeSubtitle { .. }
            | Request::ChangeQuality { .. }
            | Request::GetManifest { .. }
            | Request::ReadSubtitle { .. }
            | Request::ReadSubtitleSegment { .. }
            | Request::GetPreviews { .. }
            | Request::UpdatePlaybackProgress { .. }
            | Request::UpdateWatchProgress { .. }
            | Request::MarkWatched { .. }
            | Request::MarkUnwatched { .. }
            | Request::HideFromContinueWatching { .. }
            | Request::UnhideFromContinueWatching { .. }
            | Request::Home
            | Request::GetTrackPreferences
            | Request::SetTrackPreferences { .. }
            | Request::SetTrackOverride { .. }
            | Request::ClearTrackOverride { .. }
            | Request::TieBegin
            | Request::TieFinish { .. }
            | Request::Untie { .. }
            | Request::CreateInvite { .. }
            | Request::ListInvites
            | Request::RevokeInvite { .. }
            | Request::HttpPlaybackUrl { .. }
            | Request::PairServer { .. }
            | Request::ShareLibraries { .. }
            | Request::SetServerRow { .. }
            | Request::RedeemPlayToken { .. }
            | Request::RemoteHints { .. }
            | Request::RemoteGrant { .. }
            | Request::SetPlayFrom { .. }
            | Request::LeaveServer
            | Request::ListPlaylists
            | Request::GetPlaylist { .. }
            | Request::CreatePlaylist { .. }
            | Request::UpdatePlaylist { .. }
            | Request::EditPlaylist { .. }
            | Request::DeletePlaylist { .. }
            | Request::PinPlaylist { .. }
            | Request::UnpinPlaylist { .. }
            | Request::PlayPlaylist { .. }
            | Request::NextInPlaylist { .. }
            | Request::UpcomingInPlaylist { .. }
            | Request::SetPlaylistSettings { .. }
            | Request::ImportPlexPlaylists { .. }
            | Request::DismissPinNotes
            | Request::Like { .. }
            | Request::Unlike { .. }
            | Request::ListShareCandidates { .. }
            | Request::RecentlyPlayed { .. }
            | Request::RemovePlaylistArt { .. }
            | Request::SyncSubtitle { .. }
            | Request::UseOriginalSubtitleTiming { .. }
            | Request::SetSubtitleOffset { .. }
            | Request::SearchSubtitles { .. }
            | Request::DownloadSubtitle { .. }
            | Request::RemoveSubtitleDownload { .. }
            | Request::DownloadOptions { .. }
            | Request::PrepareDownload { .. }
            | Request::DownloadStatus { .. }
            | Request::CancelDownload { .. }
            | Request::SyncOfflineWatch { .. }
            | Request::MusicDownloadChanges { .. }
            | Request::SyncOfflinePlays { .. }
            | Request::Unknown => None,
        }
    }
}

/// The client introduces itself. Every field is required. Each
/// string is cut to [`MAX_HELLO_TEXT`] characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u32,
    /// e.g. `spoolframe-linux`.
    pub client_name: String,
    pub client_version: String,
    /// What kind of client this is: the server keeps it for the device, for
    /// its device and session lists. Not taken from `client_name`, which
    /// one app may share across platforms.
    pub platform: Platform,
    /// What the device calls itself (a hostname, "Living room TV"); shown
    /// in session lists. `None` when it has no name to give.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub device_name: Option<String>,
    /// What this device can play. `None`: every playback plan is
    /// `Unsupported`.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub capabilities: Option<ClientCapabilities>,
    /// The experimental features this client wants, by name
    /// ([`crate::experimental`]); the server's answer names those it
    /// turned on. Left out when empty, so a client that wants none sends
    /// what an older one did; an older server ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub experimental: Vec<String>,
    /// The regular features this client handles ([`crate::features`]);
    /// the server's answer names those of them it has. Left out when
    /// empty, as an older client does; an older server ignores it.
    #[serde(
        default,
        with = "crate::features::names",
        skip_serializing_if = "Features::is_empty"
    )]
    pub features: Features,
    /// The device's language, as BCP 47 (`en-US`): what a saved `device`
    /// in track preferences stands for. It chooses nothing by itself.
    /// Left out when the app says nothing, as an older client does; an
    /// older server ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

impl Hello {
    /// This `Hello` with each string cut to [`MAX_HELLO_TEXT`] characters:
    /// what a server keeps of it.
    pub fn within_bounds(mut self) -> Self {
        cut(&mut self.client_name);
        cut(&mut self.client_version);
        if let Some(name) = &mut self.device_name {
            cut(name);
        }
        if let Some(language) = &mut self.language {
            cut(language);
        }
        self.experimental.truncate(crate::experimental::MAX_ASKED);
        for name in &mut self.experimental {
            cut(name);
        }
        self
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginPassword {
    pub username: String,
    pub password: String,
    /// Trust this device for the user: it may resume them later
    /// without a password (`ResumeProfile`). Never true unless the user
    /// ticked "Remember this device".
    pub remember: bool,
}

impl fmt::Debug for LoginPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginPassword")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("remember", &self.remember)
            .finish()
    }
}

/// The invite's code again, and the passkey made for the account
/// (`RedeemInviteWithPasskey`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedeemInviteWithPasskey {
    pub code: String,
    pub finish: FinishPasskeyRegistration,
    /// Trust this device for the new user, as `LoginPassword`'s.
    pub remember: bool,
}

impl fmt::Debug for RedeemInviteWithPasskey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedeemInviteWithPasskey")
            .field("code", &"<redacted>")
            .field("finish", &self.finish)
            .field("remember", &self.remember)
            .finish()
    }
}

/// An invite's code to look up (`LookupInvite`): as `RedeemInvite` takes
/// it, in any case, with dashes or spaces.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LookupInvite {
    pub code: String,
}

impl fmt::Debug for LookupInvite {
    // The code is a capability until it is used up: keep it out of logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LookupInvite { code: <redacted> }")
    }
}

/// What an invite's code is (`InviteLookup`). Looking never uses it up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum InviteLookupOutcome {
    /// It can be redeemed now: `kind` says how (`RedeemInvite` or
    /// `RedeemPortableInvite`), and a `create-user` one makes an account
    /// with `role`.
    Valid {
        kind: crate::invite_admin::InviteKind,
        /// `consumer` for a `portable-account` one.
        role: Role,
        /// Unix seconds.
        expires_at: i64,
        /// The display name of the admin who made it; `None` when they
        /// have none, or when the server's CLI made it.
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        inviter: Option<String>,
        /// A `federation` one's: the fingerprint of the key this
        /// server pairs with, for the admin about to redeem it on another
        /// server to compare. Left out for every other kind, and by an
        /// older server.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fingerprint: Option<String>,
    },
    /// It expired at `at`, Unix seconds.
    Expired { at: i64 },
    /// Every use it had is used.
    Used,
    /// An admin revoked it.
    Revoked,
    /// No invite has this code: counted as a wrong guess.
    NoMatch,
    /// An outcome this build does not know, from a newer server.
    #[serde(other)]
    Unknown,
}

/// The most identity states a portable sign-in carries.
pub const MAX_SIGN_IN_STATES: usize = 2;

/// A portable user's device proving itself (`FinishPortableSignIn`):
/// the credential their root gave the device's key, and that
/// key's signature over this server's nonce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableSignIn {
    pub credential: UserDeviceCredential,
    /// The device key's signature over
    /// [`crate::portable::device_proof_message`] of the server's endpoint
    /// id and the nonce `BeginPortableSignIn` gave.
    #[serde(with = "signature_hex")]
    pub proof: ed25519_dalek::Signature,
    /// The identity's states the device has, newest last, at most
    /// [`MAX_SIGN_IN_STATES`]: the server takes them in before it checks
    /// the credential, so a device carries revocations to servers
    /// it signs in to.
    pub states: Vec<PortableIdentityState>,
    /// What they would be called here, for a grant made with this
    /// sign-in (a portable-account invite); a grant there already keeps
    /// its name.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub display_name: Option<String>,
}

/// A `portable-account` invite's code and the portable user redeeming it
/// (`RedeemPortableInvite`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedeemPortableInvite {
    pub code: String,
    pub sign_in: PortableSignIn,
}

impl fmt::Debug for RedeemPortableInvite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedeemPortableInvite")
            .field("code", &"<redacted>")
            .field("sign_in", &self.sign_in)
            .finish()
    }
}

/// The account password, to confirm it is the session user
/// (`ConfirmPassword`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmPassword {
    pub password: String,
}

impl fmt::Debug for ConfirmPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfirmPassword")
            .field("password", &"<redacted>")
            .finish()
    }
}

/// The session user's password and the one to replace it with
/// (`ChangePassword`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangePassword {
    pub current_password: String,
    pub new_password: String,
}

impl fmt::Debug for ChangePassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ChangePassword { <redacted> }")
    }
}

/// What proves a PIN change or removal is the user's: the PIN
/// they have, or, when it is forgotten, their account password.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PinProof {
    /// The current PIN, checked as `UnlockProfile` checks it: a wrong one
    /// counts towards the same limit (`InvalidCredentials`, then
    /// `RateLimited`) and the same count of wrong PINs in a row; the 10th
    /// revokes the session on this device (`Unauthenticated`). Checking it
    /// unlocks nothing. A user with no PIN passes any.
    Pin { pin: String },
    /// The account password, checked as `LoginPassword` checks it: a wrong
    /// one is a failed sign-in for this username from this device
    /// (`InvalidCredentials`, then `RateLimited`, one limit with
    /// `LoginPassword`). It never revokes the session and never touches
    /// the PIN's limit. A user with no password (passkeys or SSO only) gets
    /// `NoPassword`: the PIN proof, or the web UI, is theirs.
    Password { password: String },
}

impl fmt::Debug for PinProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            PinProof::Pin { .. } => "Pin",
            PinProof::Password { .. } => "Password",
        };
        write!(f, "PinProof::{kind}(<redacted>)")
    }
}

/// The session user's track preferences (`GetTrackPreferences`), and
/// whether this server reads picture subtitles as text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct TrackPreferencesInfo {
    pub preferences: TrackPreferences,
    /// The server reads picture subtitles as text: `subtitles.ocr` is on
    /// and tesseract has at least one language. When false,
    /// `preferences.subtitles.bitmap` has no effect, and apps show that
    /// choice disabled.
    pub ocr_offered: bool,
    /// How picture subtitles are shown for this user now: their choice,
    /// or with none the server's `subtitles.ocr`; `pictures` while the
    /// server reads none as text. `None` from a server before 0.20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitmap_in_effect: Option<spoolframe_types::BitmapPreference>,
}

impl TrackPreferencesInfo {
    /// Whether picture subtitles are read as text for this user on every
    /// device: as the server says it is now, or, from a server before
    /// 0.20, as the user chose.
    pub fn reads_as_text(&self) -> bool {
        use spoolframe_types::BitmapPreference;
        match self.bitmap_in_effect {
            Some(in_effect) => in_effect == BitmapPreference::AsText,
            None => self.bitmap_choice() == Some(BitmapPreference::AsText),
        }
    }

    /// The user's choice for picture subtitles, as an app offers it.
    /// compat(0.19): a server before 0.20 answers the old `text`, its
    /// default and what every save wrote, and reads that as text: it is
    /// `AsText` here. A 0.20 server never sends `text`.
    pub fn bitmap_choice(&self) -> Option<spoolframe_types::BitmapPreference> {
        use spoolframe_types::BitmapPreference;
        match self.preferences.subtitles.bitmap {
            Some(BitmapPreference::LegacyText) => Some(BitmapPreference::AsText),
            choice => choice,
        }
    }
}

/// How a user can log in to this server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AuthMethod {
    Password,
    /// Approval on another signed-in device: `BeginDeviceSignIn`.
    DeviceApproval,
    /// A method this build does not know.
    #[serde(other)]
    Unknown,
}

/// The answer to one request: a reply or an error. Exhaustive, unlike
/// the other message enums: an envelope of two that will never grow, so
/// a `match` on it needs no wildcard arm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "built once per request and encoded at once; boxing would only add noise"
)]
pub enum Response {
    Ok(Reply),
    Err(Error),
}

impl From<Result<Reply, Error>> for Response {
    fn from(result: Result<Reply, Error>) -> Self {
        match result {
            Ok(reply) => Response::Ok(reply),
            Err(error) => Response::Err(error),
        }
    }
}

impl From<Response> for Result<Reply, Error> {
    fn from(response: Response) -> Self {
        match response {
            Response::Ok(reply) => Ok(reply),
            Response::Err(error) => Err(error),
        }
    }
}

/// Its `Debug` hides the device sign-in codes and request ids, as a
/// password's: they sign a device in.
#[derive(derive_more::Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Reply {
    PlaybackProgressSequence {
        sequence: u64,
    },
    ServerInfo(ServerInfo),
    AuthMethods {
        methods: Vec<AuthMethod>,
    },
    LoggedIn {
        session: SessionId,
        /// This device is trusted for the session's user after it:
        /// the sign-in asked to be remembered and it was (by the
        /// approver too, for a device sign-in), or the device already was.
        remembered: bool,
        /// The password was a one-time one an admin reset to: show "Choose
        /// a new password" and send `ChangePassword` (its current password
        /// is the one-time one). Until then the session gets
        /// `PasswordChangeRequired` for anything else but `Logout` and
        /// `WhoAmI`, and the device is not trusted.
        password_change_required: bool,
        /// `RedeemPortableInvite` only: the identity had access here
        /// already (granted before, or tied to an account), so the
        /// invite kept its use. Left out when false; absent, from an
        /// older server, it reads as false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        already_granted: bool,
    },
    /// The users this device is trusted for (`TrustedProfiles`), by
    /// username.
    TrustedProfiles {
        profiles: Vec<TrustedProfile>,
    },
    Pong,
    /// A device sign-in is pending. Show `code` (see
    /// [`crate::device_sign_in::display`]); keep `request` to await it.
    DeviceSignInStarted {
        #[debug("<hidden>")]
        request: String,
        #[debug("<hidden>")]
        code: String,
        expires_in_ms: u64,
        /// Where a browser approves it
        /// ([`crate::device_sign_in::web_link`]), for a QR code a phone's
        /// camera opens; `None` if the server's web UI has no public URL.
        /// Its `Debug` hides it too: it holds the code.
        #[debug("{:?}", web_url.as_ref().map(|_| "<hidden>"))]
        web_url: Option<String>,
    },
    /// Not approved yet: `AwaitDeviceSignIn` again.
    DeviceSignInPending,
    /// A sign-in made for a TV (`OfferDeviceSignIn`): hand `request` to
    /// the TV, which redeems it with `AwaitDeviceSignIn` within
    /// `expires_in_ms`.
    DeviceSignInOffered {
        #[debug("<hidden>")]
        request: String,
        expires_in_ms: u64,
    },
    /// Home's "Recently played" row (`RecentlyPlayedRow`).
    RecentlyPlayedRow {
        cards: Vec<crate::recently_played::RecentCard>,
    },
    /// How each kind shows in the row (`RecentlyPlayedPreferences`).
    RecentlyPlayedPreferences {
        preferences: crate::recently_played::RecentlyPlayedPreferences,
    },
    /// The shows the user keeps off Next up (`ShowsBlockedFromNextUp`),
    /// the most recently blocked first.
    ShowsBlockedFromNextUp {
        shows: Vec<crate::next_up::BlockedShow>,
    },
    /// What an invite's code is (`LookupInvite`).
    InviteLookup {
        outcome: InviteLookupOutcome,
    },
    /// The device a sign-in code belongs to.
    DeviceSignInRequest(DeviceSignInRequest),
    Libraries {
        libraries: Vec<Library>,
    },
    /// What a library can be sorted and filtered by (`ItemFilterValues`).
    ItemFilterValues {
        values: spoolframe_types::ItemFilterValues,
    },
    Items {
        items: Vec<Item>,
        total: u32,
        /// Experimental (`federation`): the items listed that are
        /// no longer available, their paired server unpaired or their
        /// library no longer shared (`RecentlyPlayed`): shown as such, and
        /// not played. Only to a client that named the feature; left out
        /// when empty, as experimental fields are.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unavailable: Vec<MediaId>,
        /// `spoolframe:meta-libraries`: a meta library's sources left
        /// out of this page because their server cannot be reached, so
        /// its items are missing ("Kids (Cabin) is offline"). Left out
        /// when empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unavailable_sources: Vec<spoolframe_types::LibrarySource>,
    },
    Item {
        item: Item,
        children: Vec<Item>,
        /// The item's intro and credits, in order of start; empty
        /// for an item that has none.
        markers: Markers,
        /// The playlists the user sees that hold it: a movie,
        /// episode or track itself; any of a season's or a show's
        /// episodes; any of an album's or an artist's tracks. Empty when
        /// none does.
        playlists: Vec<PlaylistRef>,
        /// Its heart: a track's `all` or `none`; an album's
        /// `all`, `some` or `none` by the tracks it has now. `None` for
        /// any other item.
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        liked: Option<crate::playlists::Liked>,
        /// An album's tracks among `children` that are liked,
        /// for their hearts. Empty for any other item.
        liked_children: Vec<MediaId>,
        /// Experimental (`federation`): where the item is from, its
        /// title's copies on other servers and the one that plays, as a
        /// `SearchHit` has them. Only to a client that named the feature.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        copies: Option<crate::search::Copies>,
        /// `spoolframe:meta-libraries`: a show's type, how its episodes
        /// are listed (Regular until an admin sets another). Only on a
        /// show, and only to a client that named the feature.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        show_type: Option<spoolframe_types::ShowType>,
    },
    Search(SearchResults),
    /// Experimental (`federation`): `Search`'s answer to a client
    /// that named the feature, each item a `SearchHit`. Counts are
    /// approximate: a title on several servers is counted once only among
    /// what is shown.
    SearchHits(SearchResults<crate::search::SearchHit>),
    Tracks(MediaTracks),
    /// What `NextEpisode` and `ShowNext` found: `None` when there is
    /// nothing to play.
    NextEpisode {
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        item: Option<Item>,
    },
    /// What `ShowEpisodes` found.
    ShowEpisodes(spoolframe_types::ShowEpisodes),
    /// What `EpisodeOrder` found.
    EpisodeOrder {
        order: spoolframe_types::EpisodeOrder,
    },
    WhoAmI(WhoAmIReply),
    LoggedOut,
    Sessions {
        sessions: Vec<SessionInfo>,
    },
    PlaybackPlan {
        plan: PlaybackPlan,
        /// The tracks the server chose, when the request had no selection.
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        chosen: Option<ChosenTracks>,
    },
    PlaybackStarted {
        handle: PlaybackHandle,
        /// How the server plays it: direct, or converted.
        plan: PlaybackPlan,
        /// The size of the file the handle reads.
        size: u64,
        /// The tracks the server chose, when the request had no selection.
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        chosen: Option<ChosenTracks>,
        /// The encode reads name; 0 for direct play.
        epoch: u32,
        /// The item's intro and credits, as in `Item`, so a player needs
        /// no second request for them. Their times are the item's own,
        /// wherever the playback starts.
        markers: Markers,
        /// The item's running time, when the server knows it, so a player
        /// needs no second request for it either. Absent from an older
        /// server's reply. `duration_ms` on the wire.
        #[serde(
            default,
            rename = "duration_ms",
            with = "spoolframe_types::serde_time::millis::option"
        )]
        duration: Option<std::time::Duration>,
        /// Whether this server counts the device off its LAN (PX-46): its
        /// verdict on the path it goes by, from `network.lan_prefixes` and
        /// `network.wan_prefixes` too, which the device cannot see. Absent
        /// from an older server's reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wan: Option<bool>,
        /// The path that verdict was made of, for an overlay: whether the
        /// server sees the LAN, a direct path or a relay, and where.
        /// Absent from an older server's reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seen_path: Option<SeenPath>,
    },
    /// A seek restarted the encode: reads name this epoch from offset 0.
    PlaybackSeeked {
        epoch: u32,
    },
    PlaybackRevision {
        revision: u64,
    },
    /// The session user's devices, most recently seen first.
    Devices {
        devices: Vec<DeviceInfo>,
    },
    /// The session user's Plex link; `None`: not linked (or the server
    /// links no Plex accounts).
    PlexLink {
        link: Option<PlexLink>,
    },
    /// The playback's new plan after `ChangeSubtitle`, `ChangeAudio` or `ChangeQuality`:
    /// read `epoch` (0 for direct play), whose size is `size` (0 while a
    /// conversion writes it).
    PlaybackChanged {
        plan: PlaybackPlan,
        size: u64,
        epoch: u32,
        /// As `PlaybackStarted`'s, as this re-plan was made.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wan: Option<bool>,
        /// As `PlaybackStarted`'s, as this re-plan was made.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seen_path: Option<SeenPath>,
    },
    /// An HLS playlist, as text.
    Manifest {
        text: String,
    },
    /// A segment of a subtitle rendition, whole (`ReadSubtitleSegment`).
    Subtitle {
        format: SubtitleFormat,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    /// The chunk of a subtitle file that `ReadSubtitle` or
    /// `ReadTrackSubtitle` asked for.
    SubtitleChunk {
        format: SubtitleFormat,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
        /// The whole file's length.
        total: u64,
        /// The file these bytes are of. It is another value once the file
        /// is written again or replaced, and means nothing else to a
        /// client: send it back with the next `ReadSubtitle`.
        version: u64,
    },
    /// The request was carried out; there is nothing to return.
    Done,
    /// The session user confirmed it is them (`ConfirmPassword`,
    /// `FinishConfirmPasskey`): this session counts as signed in now.
    Confirmed,
    Home(HomeScreen),
    TrackPreferences(TrackPreferencesInfo),
    /// An item's frame previews (`GetPreviews`).
    Previews(Previews),
    /// What the platform makes an app passkey with, but the challenge:
    /// the nonce it is made from (`BeginPasskeyRegistration`).
    PasskeyRegistrationBegun(PasskeyRegistrationBegun),
    /// What the platform signs in with an app passkey with, but the
    /// challenge: the nonce it is made from (`BeginPasskeySignIn`,
    /// `BeginConfirmPasskey`).
    PasskeySignInBegun(PasskeySignInBegun),
    /// The session user's passkeys (`ListPasskeys`).
    Passkeys {
        passkeys: Vec<PasskeyInfo>,
    },
    /// What a portable identity signs to tie the session user's account
    /// to it (`TieBegin`).
    TieChallenge {
        /// Used once, for `expires_in_secs`, by this session.
        #[serde(with = "serde_bytes")]
        nonce: [u8; 32],
        /// This server's endpoint id, as the tie message names it. A
        /// client signs with the id it dialled, never this one: the field
        /// says which server meant to ask.
        #[serde(with = "crate::endpoint_key::bytes")]
        server: EndpointKey,
        expires_in_secs: u64,
    },
    /// What a portable user's device signs to sign in
    /// (`BeginPortableSignIn`).
    PortableSignInBegun {
        /// Used once, for `expires_in_secs`, by this device.
        #[serde(with = "serde_bytes")]
        nonce: [u8; 32],
        expires_in_secs: u64,
    },
    /// A new invite, with its code (`CreateInvite`).
    InviteCreated(InviteCreated),
    /// What the server keeps of a portable identity (`IdentityRecord`).
    IdentityRecord(IdentityRecord),
    /// The pairing request held under a code (`FetchPairing`).
    PairingOffered(PairingOffer),
    /// The answer to a device's pairing request, or `None` while none
    /// came yet (`CollectPairing`).
    PairingAnswered {
        answer: Option<PairingAnswer>,
    },
    /// The invites that can still be redeemed (`ListInvites`).
    Invites {
        invites: Vec<InviteSummary>,
    },
    /// Experimental (`http-playback`): where a player with no Iroh
    /// fetches the playback (`HttpPlaybackUrl`).
    HttpPlaybackUrl {
        url: String,
    },
    /// Experimental (`http-playback`): why `HttpPlaybackUrl` gave
    /// no URL.
    HttpPlaybackRefused {
        reason: crate::experimental::HttpPlaybackRefusal,
    },
    /// Experimental (`federation`): the server paired
    /// (`PairServer`).
    ServerPaired {
        server: crate::federation::PeerServer,
    },
    /// Experimental (`federation`): the libraries shared with the
    /// paired server (`ShareLibraries`), as asked.
    LibrariesShared {
        libraries: Vec<spoolframe_types::LibraryId>,
    },
    /// Experimental (`federation`): the session a play token
    /// opened (`RedeemPlayToken`).
    PlayTokenRedeemed(crate::federation::PlayTokenRedeemed),
    /// Experimental (`federation`): where a paired server is
    /// (`RemoteHints`).
    RemoteHints(crate::federation::RemoteHints),
    /// Experimental (`federation`): a paired server's play token
    /// for this device (`RemoteGrant`).
    RemoteGranted(crate::federation::RemoteGranted),
    /// The playlists the user sees (`ListPlaylists`), oldest first,
    /// and the notes of pinned ones that left their Pinned.
    Playlists {
        playlists: Vec<PlaylistSummary>,
        pin_notes: Vec<PinNote>,
    },
    /// One playlist and a page of its entries (`GetPlaylist`).
    Playlist(PlaylistPage),
    /// A playlist as it is now (`CreatePlaylist`, `UpdatePlaylist`).
    PlaylistInfo(PlaylistSummary),
    /// A subtitle track's timing after `SyncSubtitle`,
    /// `UseOriginalSubtitleTiming` or `SetSubtitleOffset`.
    SubtitleTiming(spoolframe_types::SubtitleTiming),
    /// What `SearchSubtitles` found.
    SubtitleResults(spoolframe_types::SubtitleSearch),
    /// The track `DownloadSubtitle` added.
    SubtitleDownloaded(spoolframe_types::SubtitleDownloaded),
    /// The playlist's revision after `EditPlaylist`, and the entries its
    /// adds made, in the edits' order (a show's add makes one an
    /// episode). `None` only from a server older than the field, which
    /// leaves it out.
    PlaylistEdited {
        revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        added: Option<Vec<crate::playlists::EntryId>>,
    },
    /// The entry to play now (`PlayPlaylist`, `NextInPlaylist`).
    PlaylistItem(crate::playlists::PlaylistNext),
    /// Nothing is left to play: the end, with repeat off, or no entry can
    /// be played. The user's place is cleared.
    PlaylistFinished,
    /// What plays next in a playlist (`UpcomingInPlaylist`), in turn.
    PlaylistUpcoming {
        entries: Vec<crate::playlists::PlaylistEntry>,
    },
    /// What importing Plex playlists made, or would (`ImportPlexPlaylists`).
    PlexImport(crate::playlists::PlexImport),
    /// Whom a playlist can be shared with (`ListShareCandidates`).
    ShareCandidates(crate::playlists::ShareCandidatePage),
    /// What the device may download of an item (`DownloadOptions`).
    DownloadOptions(crate::downloads::DownloadOptionsInfo),
    /// A download prepared (`PrepareDownload`, `PrepareAudioAddon`).
    Download(crate::downloads::DownloadInfo),
    /// What may be added to a download (`DownloadAddonOptions`).
    DownloadAddonOptions(crate::downloads::DownloadAddonOptions),
    /// A report kept (`SendDiagnostics`): its id, which the admin's pages
    /// show beside it.
    DiagnosticsSent {
        id: DiagnosticsId,
    },
    /// Downloads, in the order asked (`DownloadStatus`): each the user
    /// has, and the ids asked for that they have not. A device treats a
    /// gone download as cancelled: preparing it again brings it back.
    Downloads {
        downloads: Vec<crate::downloads::DownloadInfo>,
        /// Left out when empty.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        gone: Vec<DownloadId>,
    },
    /// What became of each offline entry, in order (`SyncOfflineWatch`).
    OfflineWatchSynced {
        outcomes: Vec<crate::downloads::OfflineWatchOutcome>,
    },
    /// What each followed thing holds (`MusicDownloadChanges`), and the
    /// cursor to ask with next.
    MusicDownloadChanges {
        changes: Vec<crate::downloads::FollowedChange>,
        cursor: String,
    },
    /// What became of each offline play and like, in order
    /// (`SyncOfflinePlays`).
    OfflinePlaysSynced {
        plays: Vec<crate::downloads::OfflineWatchOutcome>,
        liked: Vec<crate::downloads::OfflineWatchOutcome>,
    },
}

impl Reply {
    /// The variant's name (`ServerInfo`), for an error about a reply that
    /// was not the one asked for: never its fields, which may hold a
    /// session token or a sign-in code, and nothing allocated.
    pub fn name(&self) -> &'static str {
        match self {
            Self::PlaybackProgressSequence { .. } => "PlaybackProgressSequence",
            Self::ServerInfo { .. } => "ServerInfo",
            Self::AuthMethods { .. } => "AuthMethods",
            Self::LoggedIn { .. } => "LoggedIn",
            Self::TrustedProfiles { .. } => "TrustedProfiles",
            Self::Pong { .. } => "Pong",
            Self::DeviceSignInStarted { .. } => "DeviceSignInStarted",
            Self::DeviceSignInPending { .. } => "DeviceSignInPending",
            Self::DeviceSignInOffered { .. } => "DeviceSignInOffered",
            Self::RecentlyPlayedRow { .. } => "RecentlyPlayedRow",
            Self::RecentlyPlayedPreferences { .. } => "RecentlyPlayedPreferences",
            Self::InviteLookup { .. } => "InviteLookup",
            Self::DeviceSignInRequest { .. } => "DeviceSignInRequest",
            Self::Libraries { .. } => "Libraries",
            Self::ItemFilterValues { .. } => "ItemFilterValues",
            Self::Items { .. } => "Items",
            Self::Item { .. } => "Item",
            Self::Search { .. } => "Search",
            Self::SearchHits { .. } => "SearchHits",
            Self::Tracks { .. } => "Tracks",
            Self::NextEpisode { .. } => "NextEpisode",
            Self::ShowEpisodes { .. } => "ShowEpisodes",
            Self::EpisodeOrder { .. } => "EpisodeOrder",
            Self::WhoAmI { .. } => "WhoAmI",
            Self::LoggedOut { .. } => "LoggedOut",
            Self::Sessions { .. } => "Sessions",
            Self::PlaybackPlan { .. } => "PlaybackPlan",
            Self::PlaybackStarted { .. } => "PlaybackStarted",
            Self::PlaybackSeeked { .. } => "PlaybackSeeked",
            Self::PlaybackRevision { .. } => "PlaybackRevision",
            Self::Devices { .. } => "Devices",
            Self::PlexLink { .. } => "PlexLink",
            Self::PlaybackChanged { .. } => "PlaybackChanged",
            Self::Manifest { .. } => "Manifest",
            Self::Subtitle { .. } => "Subtitle",
            Self::SubtitleChunk { .. } => "SubtitleChunk",
            Self::Done { .. } => "Done",
            Self::Confirmed { .. } => "Confirmed",
            Self::Home { .. } => "Home",
            Self::TrackPreferences { .. } => "TrackPreferences",
            Self::Previews { .. } => "Previews",
            Self::PasskeyRegistrationBegun { .. } => "PasskeyRegistrationBegun",
            Self::PasskeySignInBegun { .. } => "PasskeySignInBegun",
            Self::Passkeys { .. } => "Passkeys",
            Self::TieChallenge { .. } => "TieChallenge",
            Self::PortableSignInBegun { .. } => "PortableSignInBegun",
            Self::InviteCreated { .. } => "InviteCreated",
            Self::IdentityRecord { .. } => "IdentityRecord",
            Self::PairingOffered { .. } => "PairingOffered",
            Self::PairingAnswered { .. } => "PairingAnswered",
            Self::Invites { .. } => "Invites",
            Self::HttpPlaybackUrl { .. } => "HttpPlaybackUrl",
            Self::HttpPlaybackRefused { .. } => "HttpPlaybackRefused",
            Self::ServerPaired { .. } => "ServerPaired",
            Self::LibrariesShared { .. } => "LibrariesShared",
            Self::PlayTokenRedeemed { .. } => "PlayTokenRedeemed",
            Self::RemoteHints { .. } => "RemoteHints",
            Self::RemoteGranted { .. } => "RemoteGranted",
            Self::Playlists { .. } => "Playlists",
            Self::Playlist { .. } => "Playlist",
            Self::PlaylistInfo { .. } => "PlaylistInfo",
            Self::SubtitleTiming { .. } => "SubtitleTiming",
            Self::SubtitleResults { .. } => "SubtitleResults",
            Self::SubtitleDownloaded { .. } => "SubtitleDownloaded",
            Self::PlaylistEdited { .. } => "PlaylistEdited",
            Self::PlaylistItem { .. } => "PlaylistItem",
            Self::PlaylistFinished { .. } => "PlaylistFinished",
            Self::PlaylistUpcoming { .. } => "PlaylistUpcoming",
            Self::PlexImport { .. } => "PlexImport",
            Self::ShareCandidates { .. } => "ShareCandidates",
            Self::DownloadOptions { .. } => "DownloadOptions",
            Self::Download { .. } => "Download",
            Self::DownloadAddonOptions { .. } => "DownloadAddonOptions",
            Self::DiagnosticsSent { .. } => "DiagnosticsSent",
            Self::Downloads { .. } => "Downloads",
            Self::OfflineWatchSynced { .. } => "OfflineWatchSynced",
            Self::MusicDownloadChanges { .. } => "MusicDownloadChanges",
            Self::OfflinePlaysSynced { .. } => "OfflinePlaysSynced",
            Self::ShowsBlockedFromNextUp { .. } => "ShowsBlockedFromNextUp",
        }
    }
}

/// A session's user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSummary {
    /// Opaque; stable for the user on this server (today `local:<uuid>`).
    /// A server that served `local:<number>` ids changes them once: a
    /// client that kept an id reads it again from `WhoAmI`.
    pub user_id: UserId,
    pub username: String,
    /// What to show; the username when the user has no display name.
    pub display_name: String,
    /// What the user may do.
    pub role: Role,
    /// The session needs the user's PIN on this connection before anything
    /// but `WhoAmI` and `UnlockProfile`.
    pub locked: bool,
    /// The user's PIN, if they have one: for "Set · 4 digits", and
    /// for how many boxes a PIN pad shows. Never the PIN itself.
    pub pin: Option<PinState>,
    /// The portable identities the account is tied to,
    /// the oldest tie first: shown on the account, never as other
    /// accounts. Empty for an account with none, and for a portable
    /// user's own session, whose identity is its `user_id`.
    pub portable: Vec<PortableTie>,
}

impl UserSummary {
    /// The portable identity a guest's session is (`portable:<hex>`);
    /// `None` for an account of this server's own.
    pub fn portable_id(&self) -> Option<crate::portable::PortableUserId> {
        self.user_id
            .as_str()
            .strip_prefix("portable:")?
            .parse()
            .ok()
    }

    /// The session is a portable identity's, a guest's, rather than an
    /// account of this server's own.
    pub fn is_guest(&self) -> bool {
        self.portable_id().is_some()
    }
}

/// One of an account's ties to a portable identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableTie {
    pub id: PortableUserId,
    /// Unix seconds.
    pub tied_at: i64,
    /// Unix seconds of the identity's last sign-in into the account with
    /// its credential; `None` until one.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub last_used_at: Option<i64>,
}

/// What `WhoAmI` answers: the session's user, and whether they may leave
/// the server. On the wire the user's fields and `can_leave` sit in one
/// map, so a client that does not know `can_leave` reads it as a
/// [`UserSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhoAmIReply {
    #[serde(flatten)]
    pub user: UserSummary,
    /// `LeaveServer` would be done, not refused with `LastAdmin`:
    /// false for the last enabled admin, or the last enabled admin with a
    /// password, so an app can grey out "Leave this server" before it is
    /// asked. As of this answer: an admin made or demoted later changes
    /// it.
    pub can_leave: bool,
}

/// A user's PIN as clients may know it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct PinState {
    /// How many digits it has (4 to 8); `None` for a PIN set before the
    /// server kept its length, until it is set again.
    pub digits: Option<u8>,
}

/// A user a device is trusted for, as that device sees them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct TrustedProfile {
    /// What `ResumeProfile` takes: `UserSummary::user_id`.
    pub user_id: UserId,
    /// To match the profile with one the device keeps by username.
    pub username: String,
    /// What to show; the username when the user has no display name.
    pub display_name: String,
    /// The user's PIN is asked for on this device: a resumed session
    /// starts locked.
    pub pin_required: bool,
    /// How many digits that PIN has (4 to 8), for the boxes a PIN pad
    /// shows. `None` when it is not asked for here, for a PIN set before
    /// the server kept its length (until it is set again), and from a
    /// server older than the field.
    #[serde(default)]
    pub pin_digits: Option<u8>,
    /// Open this profile at start, past "Who's watching". At most one per
    /// device.
    pub auto_login: bool,
}

/// One of a user's devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct DeviceInfo {
    /// The device's key: what `SetPinRequired { device }` takes, as text.
    pub endpoint_id: crate::EndpointKey,
    /// What the device calls itself.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub name: Option<String>,
    /// What kind of client it runs, as its `Hello` said; `None` for a
    /// device not seen since before the server kept it.
    pub platform: Option<Platform>,
    /// Unix seconds on the wire.
    #[serde(with = "spoolframe_types::serde_time::unix_seconds")]
    pub last_seen_at: std::time::SystemTime,
    /// The user's PIN is asked for on it.
    pub pin_required: bool,
    /// It may resume the user without a password.
    pub trusted: bool,
    /// It opens the user's profile at start.
    pub auto_login: bool,
    /// The device this request came from.
    pub this_device: bool,
}

/// A device waiting to be signed in, as the approver sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct DeviceSignInRequest {
    /// What the device calls itself (from its `Hello`).
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub device_name: Option<String>,
    /// Its app, e.g. `spoolframe-tvos`.
    pub client_name: String,
    /// What kind of client it runs, as its `Hello` said: shown beside its
    /// name ([`Platform::label`], "Apple TV app"), so the approver knows
    /// which device asks.
    pub platform: Platform,
    /// Unix seconds on the wire.
    #[serde(with = "spoolframe_types::serde_time::unix_seconds")]
    pub requested_at: std::time::SystemTime,
    /// The device asked to be remembered: the approval says "This
    /// device will be remembered", ticked, and the approver may untick it.
    pub remember: bool,
    /// Where the device's `BeginDeviceSignIn` came from, as the server saw
    /// it: the one thing on this screen an attacker who
    /// sent the approver a code cannot choose. `None` if the server could
    /// not tell. The approval shows it, "The TV asked from 192.168.86.20.",
    /// and for [`AddressNetwork::Internet`] warns instead: the device is
    /// not on the approver's network, so approve only one you can see.
    #[serde(deserialize_with = "spoolframe_types::required::option")]
    pub requested_from: Option<DeviceAddress>,
}

#[cfg_attr(feature = "uniffi", uniffi::export)]
impl DeviceSignInRequest {
    /// It asked from the server's machine or network
    /// ([`DeviceAddress::is_local`]); false where the server couldn't
    /// tell, which the approval warns about as for one far away.
    pub fn is_local(&self) -> bool {
        self.requested_from
            .as_ref()
            .is_some_and(DeviceAddress::is_local)
    }
}

/// One live session, without its token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// The device's name; `None` for an admin API session or an unnamed
    /// device.
    pub device_name: Option<String>,
    /// What kind of client the device runs; `None` for an admin API
    /// session (the web UI or the CLI) or a device not seen since before
    /// the server kept it.
    pub platform: Option<Platform>,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds.
    pub last_used_at: i64,
    /// The session this request was made in.
    pub current: bool,
}

/// Who the server is. `endpoint_id` is what the client pins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    /// As `spoolframe-server id` prints it.
    pub endpoint_id: EndpointKey,
    /// The server's id: made once, kept when its key is replaced. A
    /// client pins it beside `endpoint_id`, the first time it sees it.
    pub server_id: ServerId,
    pub protocol_version: u32,
    pub server_version: String,
    pub auth_methods: Vec<AuthMethod>,
    /// Where a browser reaches the server's web UI (`admin.public_url`),
    /// if it has one: for "open in the browser" links, such as linking a
    /// Plex account. Absent without a public URL, since the
    /// listener's own address may be loopback or one no browser trusts.
    pub web_url: Option<String>,
    /// The experimental features turned on for this connection:
    /// those its `Hello` named that this server knows and has on. Left
    /// out when none, as an older server does.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub experimental: Vec<String>,
    /// The regular features on for this connection
    /// ([`crate::features`]): those its `Hello` named that this server
    /// has. Left out when none, as an older server does.
    #[serde(
        default,
        with = "crate::features::names",
        skip_serializing_if = "Features::is_empty"
    )]
    pub features: Features,
    /// An account is made only from an invite (`RedeemInvite`); there is
    /// no open sign-up. For a "servers on my network" list, before
    /// signing in.
    pub invite_only: bool,
}

/// Why a request failed. Typed, so clients act on the kind, not on text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Error {
    #[error("progress belongs to an older playback or sequence")]
    StaleProgress,
    #[error("the operation belongs to an earlier server instance")]
    ServerRestarted,
    #[error("the operation expired; its outcome is no longer recoverable")]
    OperationExpired,
    #[error("the operation ID was already used with different arguments")]
    OperationConflict,
    #[error("the playback configuration changed (revision {revision})")]
    RevisionConflict { revision: u64 },
    /// The connection's first request was not `Hello`.
    #[error("send Hello first")]
    HandshakeRequired,
    /// The request needs a session, and none valid for this endpoint was
    /// given.
    #[error("not authenticated")]
    Unauthenticated,
    /// The server does not know this request type.
    #[error("unsupported request {request:?}")]
    Unsupported { request: String },
    #[error("malformed request: {message}")]
    Malformed { message: String },
    #[error("{what} not found")]
    NotFound { what: String },
    /// Wrong username or password; deliberately the same for both.
    #[error("invalid credentials")]
    InvalidCredentials,
    /// Too many requests: failed sign-ins for this username or from this
    /// endpoint, or more operations than a pool has room for now.
    #[error("too many requests; retry in {retry_after_ms} ms")]
    RateLimited { retry_after_ms: u64 },
    /// The client cannot play this selection; one reason per stream, as
    /// in [`PlaybackPlan::Unsupported`].
    #[error("cannot play: {}", reasons.join("; "))]
    CannotPlay { reasons: Vec<String> },
    /// The playback handle is unknown or has been idle too long. Call
    /// `StartPlayback` again and go on from where playback was.
    #[error("the playback has expired; start it again")]
    PlaybackExpired,
    /// An admin stopped the playback on the server. It is over:
    /// tell the viewer it ended, and do not start it again on your own
    /// as after `PlaybackExpired`. Its progress is kept.
    #[error("the playback was stopped on the server")]
    PlaybackStopped,
    /// The server is converting as many files as it may at once.
    #[error("the server is busy converting; try again later")]
    Busy,
    /// The server plays at most `max` playbacks off its LAN at once
    /// (`network.uplink.max_streams`), and that many are playing.
    /// Try again when one ends; a device on the server's LAN is not
    /// counted.
    #[error("the server plays at most {max} playbacks outside its home at once")]
    WanStreamsFull { max: u32 },
    /// The encode for this playback failed; `reason` is ffmpeg's.
    #[error("the conversion failed: {reason}")]
    PlaybackFailed { reason: String },
    /// The read names an encode that a seek replaced; read `epoch` from
    /// offset 0.
    #[error("the playback restarted at a seek (epoch {epoch})")]
    PlaybackRestarted { epoch: u32 },
    /// The subtitle is still being read as text; `done_percent` of
    /// its cues are read. Ask again in a few seconds.
    #[error("the subtitle is still being read ({done_percent}% done)")]
    SubtitleNotReady { done_percent: u8 },
    /// The item's frame previews are being made; `done_percent` of
    /// them are. Ask again in a few seconds; show the time alone till then.
    #[error("the previews are being made ({done_percent}% done)")]
    PreviewsNotReady { done_percent: u8 },
    /// The item has no frame previews and will not have: music, a file
    /// they could not be made of, or a server that makes none. Do not ask
    /// again for this item.
    #[error("this item has no previews")]
    NoPreviews,
    /// The subtitle is not the file that `ReadSubtitle`'s `version` names:
    /// it was written again or replaced since that chunk. Read it
    /// again from offset 0.
    #[error("the subtitle changed while it was read")]
    SubtitleChanged,
    /// The session's profile is locked on this connection: `UnlockProfile`
    /// with the user's PIN first.
    #[error("this profile is locked; enter its PIN")]
    ProfileLocked,
    /// A value the request carries is not acceptable (a PIN that is not 4
    /// to 8 digits, say); the message says why.
    #[error("{message}")]
    InvalidInput { message: String },
    /// The request carried the user's account password, and they have none:
    /// they sign in with a passkey or SSO only (a `PinProof::Password`).
    /// Not a wrong password, and nothing was counted. Use another proof, or
    /// send them to the server's web UI (`ServerInfo::web_url`, when the
    /// server has one).
    #[error("this account has no password; use the PIN or the web UI")]
    NoPassword,
    /// The session was signed in too long ago for this (an app passkey,
    /// approving a device): confirm it is the user
    /// (`ConfirmPassword`, or `BeginConfirmPasskey`), or sign in again,
    /// then ask again. Nothing was changed.
    #[error("sign in again first")]
    RecentSignInRequired,
    /// Removing this would leave the user no way to sign in: it is their
    /// only passkey, and they have no password or linked sign-in provider
    /// (`RemovePasskey`). Nothing was changed.
    #[error("that is the last way to sign in to this account")]
    LastSignInMethod,
    /// The device sign-in was refused on the approving device.
    #[error("the sign-in was denied")]
    DeviceSignInDenied,
    /// The device sign-in is over: it timed out, or is not this device's.
    /// Begin a new one.
    #[error("the sign-in code has expired")]
    DeviceSignInExpired,
    /// The reply would be over the frame limit
    /// ([`crate::codec::MAX_FRAME`]); `bytes` is its length. A page of
    /// items is to ask for in smaller pages.
    #[error("the reply is too large to send ({bytes} bytes)")]
    ReplyTooLarge { bytes: u64 },
    /// Something the server depends on (Plex, a media mount) is down.
    #[error("unavailable: {message}")]
    Unavailable { message: String },
    /// The server has no library yet: it is waiting to be set up in its
    /// web UI. Every catalog and playback request gets this until
    /// it is; show "This server is not set up yet", not an error. Signing
    /// in and the rest work.
    #[error("this server is not set up yet")]
    NotSetUp,
    /// The invite's code is right, and it is of another kind than the
    /// request redeems: a `portable-account` invite's code to
    /// `RedeemInvite`, or a `create-user` one's to
    /// `RedeemPortableInvite`. Nothing was made and the invite keeps its
    /// use: redeem it the other way.
    #[error("that invite is of another kind")]
    WrongInviteKind,
    /// `RedeemInvite` with a code that is no invite's, or whose invite
    /// was revoked. Counted as a wrong guess. Offer "Save server
    /// only", which pins the server as a link without a code does.
    #[error("that invite code is not valid")]
    InviteInvalid,
    /// The invite's code is right, and it has expired: ask for another.
    #[error("the invite has expired")]
    InviteExpired,
    /// The invite's code is right, and every account it could make has
    /// been made: ask for another.
    #[error("the invite has been used up")]
    InviteExhausted,
    /// Someone on this server has that username: pick another. Nothing
    /// was made and the invite was not used up.
    #[error("that username is taken")]
    UsernameTaken,
    /// `TieFinish` with a nonce that is not outstanding for this session:
    /// it was used, it is over, or `TieBegin` never gave it here.
    /// Begin again.
    #[error("the tie challenge is used or has expired; begin again")]
    TieChallengeExpired,
    /// Another account on this server is tied to that portable identity:
    /// one identity ties to one account per server. Sever that
    /// tie first. Nothing was changed.
    #[error("that portable identity is tied to another account here")]
    PortableIdTaken,
    /// The session is a portable user's, and this is for an
    /// account here only: its password, PIN, passkeys, devices, sessions,
    /// ties, approving sign-ins. Hide what asks for it while signed in as
    /// one. Nothing was changed.
    #[error("not for a guest from another identity")]
    NotForPortableUsers,
    /// The request is an admin's (making and revoking invites),
    /// and the session user is not one. Nothing was changed.
    #[error("only an admin can do that")]
    AdminRequired,
    /// The session was opened with a one-time password an admin reset to:
    /// it may only `ChangePassword` (or `Logout`, `WhoAmI`) until the user
    /// chooses a new password. Nothing was done.
    #[error("choose a new password first")]
    PasswordChangeRequired,
    /// `LeaveServer` from the last enabled admin, or the last enabled
    /// admin with a password: make someone else an admin, or give
    /// one a password, first. Nothing was changed.
    #[error("you are the only admin; make someone else an admin first")]
    LastAdmin,
    /// The user sees the playlist and may not make this change: an
    /// edit on a read-only share, or a rename, sharing change or delete by
    /// anyone but its owner (or an admin, for a server-wide one). Nothing
    /// was changed.
    #[error("you cannot change this playlist")]
    PlaylistReadOnly,
    /// The playlist does not take items of this kind: its kinds
    /// were ticked when it was made. Nothing was changed. A season or
    /// show is episodes, an album or artist tracks.
    #[error("this playlist does not take a {kind:?}")]
    KindNotAllowed { kind: crate::playlists::ItemKind },
    /// Someone changed the playlist since the revision the edit was made
    /// on, and touched an entry the edit touches: "Someone changed
    /// this playlist; reload". `revision` is its revision now. Nothing was
    /// changed.
    #[error("someone changed this playlist; reload (revision {revision})")]
    PlaylistConflict { revision: u64 },
    /// The user may not do this to what they see: a cover set or
    /// taken away by someone who may not edit the playlist, or on Liked
    /// or All, whose tiles are fixed. Nothing was changed.
    #[error("you are not allowed to do that")]
    NotAllowed,
    /// The picture is over `max_bytes` long, or over `max_pixels` by its
    /// header. Refused before it was decoded; nothing was
    /// changed.
    #[error("the picture is too large: at most {max_bytes} bytes and {max_pixels} pixels")]
    ImageTooLarge { max_bytes: u64, max_pixels: u64 },
    /// Not a JPEG, PNG, WebP or HEIC picture the server can decode, or
    /// one that hit the decoder's limits. Nothing was changed.
    #[error("the picture cannot be read: a JPEG, PNG, WebP or HEIC is taken")]
    ImageUnreadable,
    /// The downloads of `whose` are used up for today: the
    /// server's account at subtitle site `site` (`opensubtitles`,
    /// `subdl`, as `SubtitleResult::source`), or the user's own daily
    /// limit on this server (no `site`). `resets_at` (Unix seconds) is when more may be
    /// downloaded, when known. Nothing was downloaded; searching still
    /// works.
    #[error("no subtitle downloads left today ({whose:?})")]
    QuotaExhausted {
        whose: spoolframe_types::QuotaOf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        site: Option<String>,
    },
    /// The server has no subtitle site set up: hide "Find
    /// subtitles". Nothing was asked of any site.
    #[error("this server has no subtitle source set up")]
    NoSubtitleSource,
    /// The download's file is not whole yet: read it once its
    /// state is `ready`. A download that failed is prepared again.
    #[error("the download is not ready")]
    DownloadNotReady,
    /// Experimental (`federation`): the other server did not pair
    /// (`PairServer`), for `reason`. Nothing was kept.
    #[error("the other server did not pair: {reason}")]
    PairingRefused {
        reason: crate::federation::PairingRefused,
    },
    /// Experimental (`federation`): the paired server the item is
    /// from is offline to this one (`RemoteGrant`): play it from this
    /// server, or later.
    #[error("the paired server the item is from is offline")]
    OriginOffline,
    #[error("internal server error")]
    Internal,
    /// An error type this build does not know.
    #[serde(other)]
    #[error("unknown error")]
    Unknown,
}

/// Something the server tells the client without being asked, on the
/// events stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Event {
    /// The server is stopping; the connection will close.
    ShuttingDown,
    /// Where this server can be reached, pushed to a connection
    /// as soon as it is signed in, and again whenever the list changes.
    /// Each one is the whole list: it replaces what was told before.
    /// Never sent to a connection that is not signed in.
    ServerAddresses {
        /// The addresses `network.announce` tells, with their port, as
        /// text: `192.168.1.10:4433` or `[2001:db8::1]:4433`.
        #[serde(with = "socket_addrs_as_text")]
        addrs: Vec<std::net::SocketAddr>,
        /// The URLs of the iroh relays the server may use
        /// (`network.relays`), its home relay now first; empty while
        /// relays are off.
        relays: Vec<String>,
        /// The pkarr relay the server publishes where it is to
        /// (`network.pkarr`), for the device to look it up by its
        /// key when nothing else reaches it; `None` while it publishes
        /// nothing.
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        lookup: Option<String>,
    },
    /// Playback `handle`'s share of the server's WAN uplink changed:
    /// another WAN playback started or ended, or the budget
    /// changed. A playback in `Quality::Auto` re-plans with
    /// `ChangeQuality` at its position (the SDK's managed playback does
    /// it by itself); `max_bitrate` is the new cap, `None` none. Sent only
    /// for a move of 15% or more, a few seconds after the last start or
    /// end. One of another quality may ignore it.
    PlaybackShare {
        handle: PlaybackHandle,
        #[serde(deserialize_with = "spoolframe_types::required::option")]
        max_bitrate: Option<u64>,
    },
    /// A playlist the user sees was made or changed: its entries,
    /// name, kinds or sharing. Read it again if it is shown. Only to a
    /// client that listed `spoolframe:playlists`.
    PlaylistChanged { id: PlaylistId, revision: u64 },
    /// A playlist the user saw is gone to them: deleted, or no longer
    /// shared with them. Close it if it is shown.
    PlaylistGone { id: PlaylistId },
    /// The user's Pinned, or its notes, changed on another device or by
    /// another user's change: `ListPlaylists` again.
    PinsChanged,
    /// The user liked or unliked a track, on any device: a device
    /// that downloaded Liked asks what it holds now
    /// (`MusicDownloadChanges`). Only to the user's own connections that
    /// listed `spoolframe:music-downloads`.
    LikedChanged,
    /// Item `id`'s subtitle `track` is timed anew: synced, its
    /// sync done or set aside, or its offset changed, by anyone. What it
    /// is served with changed: a player showing it reads it again (a
    /// `ReadSubtitle` in progress answers `SubtitleChanged`), with no
    /// restart. Only to a client that listed `spoolframe:subtitle-sync`,
    /// on a connection that asked for the item's `Tracks` or plays it.
    SubtitleTimingChanged {
        id: MediaId,
        track: u32,
        timing: spoolframe_types::SubtitleTiming,
    },
    /// Download `id`'s state moved: `waiting`, then `converting`
    /// (told once per percent or every 2 s), `writing`, and `ready` or
    /// `failed`. Only to the connections of the user whose it is, that
    /// listed `spoolframe:downloads`.
    DownloadChanged {
        id: DownloadId,
        state: crate::downloads::DownloadState,
    },
    /// Experimental (`federation`): the libraries changed: a paired
    /// server came online or went offline, or shared or stopped sharing a
    /// library. `Libraries` again. Only to a client that named the
    /// feature.
    LibrariesChanged,
    /// Experimental (`federation`): playback `handle`, of a paired
    /// server's item, ended other than by its client's stop: stopped by an
    /// admin, idle past the limit, its session or its grant ended, or, on
    /// the user's own server playing it on, ended where it plays from.
    /// `error` is what the client's next use of it is told
    /// (`PlaybackStopped`: do not start it again). Only for a play
    /// token's session's playbacks, and those played through the user's
    /// own server.
    PlaybackEnded {
        handle: PlaybackHandle,
        error: Error,
    },
    /// The profile of local user `user` (a user id, as `WhoAmI` names
    /// it) is gone from this device: the user was disabled or deleted, or
    /// an admin forgot this device for them. Their sessions here end with
    /// it; the next request in one is `Unauthenticated`. Leave the profile,
    /// and offer to sign in again only if the user is not deleted. Only to
    /// that user's connections, and sent only to a connection where the
    /// `spoolframe:october-2026` feature is on (both sides named it).
    ProfileRemoved { user: UserId },
    /// Local user `user`'s PIN changed: set, changed or removed, by them on
    /// another device or by an admin. `required` is whether they have a PIN
    /// now. A device that has their profile unlocked locks it again where
    /// the PIN is asked for; one that kept the old PIN to check offline
    /// forgets it. Only to that user's connections, not the one that made
    /// the change, and sent only to a connection where the
    /// `spoolframe:october-2026` feature is on (both sides named it).
    PinChanged { user: UserId, required: bool },
    /// The user's watch state of `items` changed on another connection:
    /// marked watched or unwatched (a season's or a show's id marks its
    /// episodes), hidden from or put back in Continue watching, synced
    /// from offline, or played into progress, to watched, or stopped (not
    /// each progress report). Read again what shows them (Home, an item's page). Only
    /// to that user's other connections, and sent only to a connection
    /// where the `spoolframe:october-2026` feature is on (both sides
    /// named it).
    WatchChanged { items: Vec<MediaId> },
    /// What the server read from Plex changed (feature
    /// `spoolframe:catalog-changes`, [`crate::catalog_changes`]): a
    /// Plex notification, or a `FlushCatalog`. Drop what is kept of
    /// these, and read again what a screen shows of them:
    ///
    /// - `libraries`: their pages and filter values, and the meta
    ///   libraries and Home that take them in;
    /// - `items`: each one's details and what is under it (a show's
    ///   seasons and episodes);
    /// - `every_item`: every item's details, when too many changed to
    ///   name ([`crate::catalog_changes::MOST_ITEMS`]) or a whole Plex
    ///   server did.
    ///
    /// Each names only what the connection's people may see; changes
    /// are gathered for [`crate::catalog_changes::GATHERED_FOR`] and sent
    /// as one. Sent only where the feature is on (both sides named it).
    ContentChanged {
        libraries: Vec<LibraryId>,
        items: Vec<MediaId>,
        /// Left out when false.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        every_item: bool,
    },
    /// An event type this build does not know; ignore it.
    #[serde(other)]
    Unknown,
}

/// Socket addresses on the wire as text (`192.168.1.10:4433`,
/// `[2001:db8::1]:4433`). CBOR is not a human-readable format to serde, so
/// a bare `SocketAddr` would go as serde's enum of byte tuples, which a
/// peer outside Rust would have to copy; text is also what JSON shows.
pub(crate) mod socket_addrs_as_text {
    use std::net::SocketAddr;

    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(addrs: &[SocketAddr], s: S) -> Result<S::Ok, S::Error> {
        let text: Vec<String> = addrs.iter().map(ToString::to_string).collect();
        text.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<SocketAddr>, D::Error> {
        Vec::<String>::deserialize(d)?
            .iter()
            .map(|text| {
                text.parse()
                    .map_err(|_| D::Error::custom(format!("not a socket address: {text:?}")))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
