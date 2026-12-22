# Changelog

## 0.22.0 (2026-12-19)

- Changed, server, web UI and admin API: downloading a backup no longer
  counts the server's key as saved, because the server cannot see if the
  browser kept the file. After the download, the backup page asks the
  admin to check the file and click **I have the file**, which calls the
  new `admin.backupSaved`: it counts the key that backup holds, and only
  while it is still the server's key. Only then does the backup banner
  go away and `secrets.sealing = auto` seal. A backup made with the CLI
  counts as saved, as before. The web UI also keeps a saved file's
  download link alive long enough for Safari.
- Fixed, server and web UI: changing or removing a sign-in provider
  whose client secret was pasted no longer deletes that secret before
  the change is saved, so a refused change keeps the provider working.
  The new `admin.ssoForgetUnusedClientSecret` deletes the secret left
  after the change, only if no provider reads it by then. "Confirm it's
  you" names the right action when an admin is demoted or a user
  disabled.
- Changed, `spoolframe-hls-bridge`: `Source::Snapshot` must now be
  `Clone`, and `Source` has a new `segment_changed` method that has a
  default; a `Source` whose snapshot is not `Clone` no longer builds.
  New: `ServeLimits::loopback()` and `OnAcceptError::RetryTransient`.
- Fixed, SDK: HLS segments in flight are no longer cut and fetched again
  when only the link's verdict changes (an Auto re-plan to the same
  plan), and a re-plan during a read is answered as gone instead of with
  the new plan's segment.
- Fixed, SDK (Apple, Android): the app's playback bridge keeps serving
  when the app is briefly out of file descriptors, instead of stopping
  or being replaced by a listener that cannot start.
- Fixed, SDK: after the server moved a playback on without the reply
  reaching the app (a lost seek reply, or a paired server's playback
  moving), reads no longer fail in a loop with no data: the read learns
  the new revision and is asked again once.
- Fixed, server: a progress report no longer holds up the playback's
  media reads while its position is saved (a slow Plex stalled
  playback).
- Fixed, server: an HLS seek at the moment the player switches quality
  rung no longer leaves the other rung's segments and init playing.
- Fixed, server: hardening of session creation.
- Fixed, server: the OTLP export no longer sends a batch several times
  to a collector that answers with a web page, follows no redirects (so
  API-key headers go only to the endpoint set), and shows credentials in
  the endpoint as `***` in logs, errors, `config show` and the
  monitoring page. New in `spoolframe-telemetry`: `redacted_endpoint`
  and `Config::endpoint_redacted`.
- Fixed, server: the artwork and previews caches' disk size counts the
  files they hold (it showed about 8 KiB), one crafted video can no
  longer make a preview set take gigabytes of memory, and a download
  prepared while another download of the same file is cancelled is
  made, not left waiting.
- Added, server: iroh's own counters for the server's endpoint
  (connections, direct and relayed paths, relay connections, bytes by
  transport) go to the OTLP collector with the
  server's metrics, as `iroh_<group>_<metric>`, when
  `telemetry.otlp.metrics` is on. `/metrics` does not show them. The
  client SDK does not count them.
- Changed, server and SDK: dependencies updated to their latest
  compatible versions, among them iroh 1.7.0, tokio 1.54.2, rustls
  0.23.49, aws-lc-rs 1.20.0, rmcp 3.16.0, tonic 0.14.11, tracing 0.1.45
  and zip 9.10.0. Passkey checks now use rsa 0.10, which is not affected
  by the Marvin timing advisory. The SDK still builds with rustc 1.98.
- Fixed, server: the HTTP playback port (`http-playback`, off by
  default) limits its connections and keeps serving.
- Fixed, server: a sign-in by password or passkey that overlaps an
  admin resetting the password, disabling the account or removing the
  passkey no longer opens a session. A one-time password that expires
  while its sign-in waits is refused too.
- Fixed, server: a race in approving a device's sign-in is closed.
- Fixed, protocol, server and SDK: hardening of how portable identity
  states signed by a security key are told apart.
- Fixed, server: a PIN that the server cannot check (a damaged stored
  record) is an internal error, no longer a wrong PIN, so it never
  revokes a device's sessions. A password that cannot be checked is
  refused as an unknown name's.
- Fixed, server and SDK: when the OS gives no random bytes, the
  operation that needed them (a token, a code, a key, an id) is refused
  with an error instead of panicking. SDK: `SdkError::NoRandomness`, and
  `SpoolError.NoRandomness` in Kotlin and Swift (a new last case).
- Fixed, server: no `Debug` output prints OAuth tokens, an inline OIDC
  client secret (`SecretString` now, and the config's layers, which
  hold the file's text, print no value), session tokens, sign-in codes or
  request ids.
- Fixed, server: hardening of the server's logging. jsonrpsee's own
  lines below INFO are no longer logged, whatever `-v` or
  `SPOOLFRAME_LOG` asks for; OTLP header values are not printed.
- Fixed, server: hardening of backups and restore: the cleanup of the
  backups' directory at start, and a restore that fails part way.
- Changed, protocol: the `Debug` output of `Request` and `Reply` hides a
  device sign-in's code and request id (`AwaitDeviceSignIn`,
  `LookupDeviceSignIn`, `ApproveDeviceSignIn`, `DenyDeviceSignIn`,
  `DeviceSignInStarted` with its `web_url`, `DeviceSignInOffered`) as
  `<hidden>`. Their serde form is unchanged.
- Fixed, server: hardening of the media tools' sandbox.
- Fixed, server: hardening of the Matroska keyframe index reader.
- Fixed, server: hardening of the keyframe index read.
- Fixed, server: a step the server runs as root over a state directory
  another user owns (backup, restore, sealing) always returns to the
  owner, and stops the process rather than continue with mixed
  credentials.
- Fixed, server: the right PIN is no longer sometimes refused as "profile
  locked" when an app opens a profile and unlocks it at the same moment,
  as it does on launch.
- Fixed, server: a new connection can no longer be told events meant
  for an earlier one. Each connection has a `ConnectionId` that is never
  reused, and its state goes with it.
- Fixed, server: subtitle timing changes are sent only for items the
  person was allowed to read.
- Fixed, server: hardening of library sharing and Plex server settings.
  Setting or unsetting `libraries` asks for a recent sign-in.
- Fixed, server (experimental `federation`):
  - a store error while a paired server connects is no longer answered
    as "not paired", so that server keeps its copy of the shared
    libraries;
  - `Unpaired` answers `Unavailable` when the pair could not be revoked;
    a late unpair notice no longer revokes a pairing made again since,
    and the other connections of an unpaired server are closed;
  - two servers redeeming each other's invites at the same moment no
    longer wait out a timeout;
  - a pairing whose reply was lost completes when the same invite is
    redeemed again, from the web UI too, when both servers run 0.22;
  - one oversized catalog entry no longer stops a library syncing: it
    is shortened, or left out with a warning;
  - operation ids are random, and the artwork cache's cleanup touches
    only its own directories;
  - a paired server whose sync failed plays again at the next play,
    not at the next sync, up to 30 minutes later. A play or download
    of its item, from a playlist too, has the server dialled and waits
    for it up to 5 seconds; a dial that takes longer goes on, and the
    play after it uses the connection. Plays at the same moment share
    one dial. A playlist's play or next waits 5 seconds in all for the
    dials of its entries: past that, an entry on a paired server not
    connected is skipped at once, so entries on several offline servers
    no longer make the request time out. A server not reached answers `OriginOffline`, and, for 30
    seconds after, answers it at once. `OriginOffline` is the answer
    also when the paired server is up but cannot serve its items now,
    instead of `Unavailable` with the server's own text. A failed sync is made again at
    its usual time, also when a play reconnected the server
    meanwhile.
- Fixed, SDK: a film or episode stopped while paused resumes where it
  stopped.
  - Played directly from a paired server (experimental `federation`),
    on a home server with `spoolframe:save-position`: the pause, and a
    seek while paused, are saved on the home server as they happen,
    with how long ago the player got there. Before, until the stop's
    own save reached it, the home server showed an older place, often
    from several seconds (up to about 20) before the pause: it writes
    progress at most every 10 seconds. An app that read it straight
    after the stop resumed early. A paused playback no longer reports
    its place home every minute, which could overwrite where the person
    got to on another device meanwhile. A pause that could not be saved
    is tried again, with its age, and is never sent as a plain report.
    A home server that refuses the save no longer ends the playback.
    A pause of any length is one play in the home server's history: the
    paused playback saves its place there with its age once a minute
    (and the home server tells the person's other devices each time),
    which keeps the play open past the server's 30-minute idle limit;
    before, a pause over 30 minutes split one viewing into two plays.
    Server: such a save keeps the item's open play going also when a
    newer place of it is kept. After the home server restarts, which
    closes the plays open then, a save of such an item opens no second
    play: not a paused playback's minute save, nor the stop's. The next
    progress report opens one, as any play's. A direct play's end with
    no report before it still opens its play. Local and proxied
    plays were not split: their paused keep-alive keeps the playback,
    and its play, open.
  - Every playback, the home server's own items too: a seek while
    paused is reported at once. A paused player that says where it is a
    few frames off, each tick or at `finish`, has been there since it
    paused, so a playback the server ended under the pause is not saved
    over a newer place from another device. A player back at a place it
    was saved at before, after playing on, has it saved again at the
    end.
- Changed, SDK: a device takes 16 MiB on one stream before reading it
  (was 2 MiB) and 64 MiB on one connection (was unbounded), so a whole
  download read arrives without waiting on flow control (`STREAM_WINDOW`,
  new `CONNECTION_WINDOW`). Tested to hold up to 20% packet loss.
- Changed, SDK: a download is Done as soon as its last byte arrives.
  The SDK hashes each piece as it writes it, so it no longer reads the
  whole file back before Done (18 s for a 1.5 GB film), and Done no
  longer waits for the server to hear the download finished. After
  Done, the SDK reads the file back from storage once, in the
  background, one file at a time. It pauses while anything is
  downloading, while a playback the SDK runs is open, and while the app
  is in the background. A Done file plays meanwhile. A file found
  damaged is deleted and downloaded again: the app gets a `Changed` that
  shows it preparing, then the new `DownloadEvent::Damaged { key }`
  (`DownloadNotice.Damaged` in Kotlin and Swift, a new last case). It
  needs nothing of the user. Damaged a second time in a row, the
  download fails instead, saying the device's storage damaged it.
- Added, SDK: `Downloads::set_app_state(AppState)` with `AppState`
  `Foreground` or `Background` (`setAppState` in Kotlin and Swift).
  Call it from the app's lifecycle notifications: on iOS, iPadOS and
  tvOS the app-level `didEnterBackgroundNotification` and
  `willEnterForegroundNotification` (an iPad's scenes go to the
  background one by one); on Android, `ProcessLifecycleOwner`. Until it
  is called, the SDK takes the app to be in the foreground.
- Fixed, SDK: a server's other address that iroh found just before the
  app closed its connection is kept, and dialled next time. It could be
  lost, so a later dial tried only an address that no longer answered.
- Fixed, SDK: a server's reply can no longer crash the app with an
  identity of too many roots or a segment that claims an impossible
  size. A segment over 256 MiB gives its track up.
- **BREAKING, protocol-types and SDK (Rust source only):**
  `IdentityGenesis::roots` is `Roots` (1 to 8 roots) and a passkey's
  `credential_id` is `CredentialId` (1 to 128 bytes), both checked when
  decoded; `PortableRoot::generate`, and spoolframe-hls-bridge's
  `token`, `Bridge::register` and `register_shared`, return `Result`.
  `CodecError` is `#[non_exhaustive]` and keeps ciborium's error as its
  source. The wire is unchanged. Kotlin and Swift see only the new
  `SpoolError` case.
- Added, protocol: `RequestKind` and `Request::kind()`, behind the
  `unstable-request-kind` feature, which is outside semver.
- **BREAKING, protocol-types, protocol and SDK (Rust source only):**
  ids are types of their own, not `String`, `&str` or `[u8; 32]`.
  `EndpointKey` is a server's or device's key; `ServerId`, `UserId`,
  `PlaylistId`, `DownloadId`, `SubtitleDownloadId`, `InviteId`,
  `CredentialId`, `DiagnosticsId`, `ExternalId` and `FederationToken`
  name what they say. `SessionId` and `PlaybackHandle` keep their text
  private (`expose()`, `as_str()`). The SDK re-exports `EndpointKey`,
  `DownloadId`, `InviteId`, `PlaylistId`, `SessionId`,
  `SubtitleDownloadId` and `UserId`. `parse_server_key` reads a server's
  key as before; `Session::server()` returns an `EndpointKey`.
  `share_libraries`, `set_server_row` and `set_play_from` take a
  `ServerRef`, and `forget_device` and `set_pin_required` a `DeviceRef`:
  an id, or text an app passed, sent as it is. `ServerId` lives in
  `spoolframe-types`, re-exported at its old path; `MediaId::federated`
  takes one, and `remote()`, `origin()` and FFI `mediaOrigin` return one.
  `ExternalId::all` takes text only. `SdkError::ServerIdChanged.saved`
  stays the text saved.
- Kotlin and Swift see each id as a type alias of `String`
  (`EndpointKey`, `ServerId`, `ExternalId`, ...), the same type. The wire
  and the stores' columns and files are unchanged: each id is the text or
  bytes it was. A key's text reads as iroh read it (lowercase hex, or
  base32 in either case); a link's, a DNS record's and a phone's paired
  server's read as hex in either case, as before.
- **BREAKING, FFI:** `setDownloadProfile` throws `UnknownServer` for text
  that is not a server key. `signInPaired` fails whole, `UnknownServer`,
  on a server that is not a key, where that server alone failed;
  `rememberLast` refuses one, where it kept the text. A record an app
  builds itself (`ServerEntry`, `LocalDownload`) must carry a real key:
  placeholder text fails before the call runs (in Swift, a crash at the
  call), as a `MediaId` that is not one does. Records the SDK returns are
  unaffected.
- Changed, server and SDK, for text an older release took: replies, close
  reasons and the order of checks are as they were. `SetDeviceTrust`,
  `ForgetDevice`, `SetPinRequired` and the admin API's device calls
  check the device last, where the store looked it up, and only a key's
  lowercase hex names one; `SetPlayFrom` refuses a title with no ids
  before its server; a paired server's hello is refused, and counted as
  its connection's hello, after it decodes; the SDK checks a server's
  hello revision, key and server id, as text, in that order. A device's
  PIN or removal event names its key as the store has it.
- Changed, SDK: a saved server whose key is not a key is left out of the
  list; any other unreadable row fails the load, as before. A saved pinned
  server id that is not one is kept, and the server under that key is
  still refused (`ServerIdChanged`). A key pinned in base32 loads, and is
  saved as hex. Values an app kept under a key's other spelling stay
  under it (`profile_hash_as_spelled`). A server named twice to a paired
  sign-in is signed in to once.
- Changed, server: the stores and the catalog take `MediaId`,
  `LibraryId`, `ServerId`, `ExternalId` and ids of their own (OAuth
  clients and grants, optimized copies, tracks and requests, plays'
  traces, Plex servers, subtitle files) in place of text; a play keeps its
  `PlaySource`, an optimized request its scope, the subtitle log a user's
  principal or a pair, a downloaded subtitle its origin. No row or column
  changes. A row an older build wrote with text this one does not read is
  left out of what it is read for, never failing the rest: a paired
  server's cached library (a refresh drops it and says it was withdrawn),
  a playlist entry, a download, an item to make previews or find a
  season for; a kept token with such a column is refused as invalid. An
  optimized request's scope of the wrong kind is refused before it is
  written. A library id longer than an item's text is left out of a
  pair's listing, not cut. A `fed:` id whose origin is not a server id
  names no paired server.

- Added, protocol (client-visible types): feature
  `spoolframe:save-position` (`Feature::SavePosition`, also a new case
  of the FFI's `Feature` enum in Kotlin and Swift) and the request
  `Request::SavePosition { id, position_ms }`, answered `Done`: where
  the person stopped in a movie or an episode, saved with no playback,
  as a playback's last report and its stop would save it. An item they
  may not see is `NotFound`. The request has an optional `ago_ms`, how
  long ago the person was there, counted by the device: the position is
  then saved as of that time, and only when the item's watch state has
  not changed since. Absent, it is saved now.
- Added, server: a `SavePosition` sent late (the end of a playback
  whose app dropped it on a stalled link) is not written over newer
  watch state of the item: a later playback's progress on any device, a
  mark, Plex's own change, an offline sync. The answer is `Done`
  either way.
  - The time it is saved as of is fixed when the request arrives, in
    milliseconds, and compared with the row's own time, in whole
    seconds: it holds across a server restart. An age over 30 days
    counts as 30 days.
  - A progress report the server still holds unwritten, which came
    after that time, is newer too: it is written instead, as of when it
    came.
  - A paired server's item's save, once written, is also the last word
    of its play in the history, as its last progress report was.
  - A watch state write (a mark, a save, an offline entry) whose title's
    rows keep changing under it is answered `Unavailable`, to be asked
    again, not as made.
  - A card removed from Continue watching after that time stays
    removed. The same now holds for an offline sync's entry older than
    the removal.
  - Limits: a save delayed on the wire looks younger by the delay. A
    device whose clock was set forward while it slept sends an older age
    than the true one, which only leaves the server's state alone.
- Added, SDK: `On<SavePosition>::save_position(item, position)`,
  `On<SavePosition>::save_position_as_of(item, position, ago)` and
  `On<SavePosition>::save_place(item, place)` for a save that may come
  late, and `PlaybackBackend::save_position(item, place)`, whose default
  is `FeatureOff`. `Place` is where the player was and since when
  (`Place::now(position)`, `position()`, `ago()`); its age counts the
  time the device slept, and `save_place` reads it as the request goes
  out, after any wait for the connection. A playback's own saves by
  item (its end on a server that ended it, a pause's) carry that age.
- Fixed, SDK: ending a playback the server had ended (it restarted, or
  the playback idled out) no longer starts it again only to save the
  position. `finish`, `close`, `flush_and_close`, `PlayerSession`'s
  `end` and the start of its next item, and a pause's report save the
  position with `SavePosition`. On a server without it, `finish` still
  resumes the playback to save it, while a close drops the position and
  starts nothing. A `finish` whose position could not be saved (a
  timeout, the link down), on a playback not over for good, leaves it
  open with the position still to save: `finish` again saves it, and
  `close` gives it up. Before, the playback was closed and the position
  lost. The FFI's `SpoolPlayback.finish` keeps it for the retry too,
  also when the app stops waiting for the first `finish`; `stop`, or
  dropping the playback, gives it up. Meanwhile no flush (the
  background reporter's, or `flush`) sends the position or starts the
  playback again.
- Fixed, SDK: a paused playback the server ended is no longer started
  again by its keep-alive, which started a conversion while the screen
  was paused: its position is saved once, the keep-alive stops, and the
  player's play (`set_state`) or a read resumes it. A report alone
  (`report_position` with no `set_state`) no longer resumes a playback
  the server ended: call `set_state` too. A position refused for good
  (`NotFound`) ends the playback, and `finish` closes it.
- Fixed, SDK: `ManagedPlayback::close` closes the playback when the
  server cannot be reached: `is_closed()` (new) is true, and a new connection
  does not ask after it or resume it. A stop it could not send is sent
  later on the same handle, with the position the link could not carry
  as that playback's report (never by item, so it never lands over
  newer progress), within 30 minutes, after the app drops the playback
  too, and no longer than the client lives. `close` still returns the
  error. Nothing starts the playback once `close` or `finish` is
  called, but `finish`'s own resume on an older server. A track's
  playback saves no position and is not ended by one. New `PlaybackBackend::reacquire`
  (default `None`) lets a backend's task reach it later without holding
  it.
- Fixed, SDK (experimental `federation`): starting an item from a paired
  server this device cannot reach no longer waits out the 5 s direct dial
  (`DIRECT_DIAL`) on every start. After one dial that does not answer,
  later starts in the app's run play through the user's own server at
  once (`RemoteMode::Proxied`), and `Session::remote_download` answers
  `SdkError::Unreachable` at once (read through the user's own server),
  while the SDK dials the paired server again in the background; once it
  answers, the next start plays from it directly. The first start after
  `Client::resume`, or after the paired server's address changes, dials
  and waits again. A reachable paired server is still played from
  directly.
- Fixed, SDK (experimental `federation`): a paired server's film or
  episode played directly from that server keeps its exact stop
  position, where the player was, on a home server with
  `spoolframe:save-position`, also when that server ended the playback
  under a pause. A stop near the end now marks the item watched, as it
  does for the home server's own items. A home server without it is
  sent that position as a report at the end, when the last report was
  older. The save says how long ago the player got there, so one that
  comes late (the app dropped the playback and its stop stalled) is not
  written over a newer play of the item, on this device or another. A
  player that stays where it is (a pause) has been there since it
  arrived. On a home server with `spoolframe:save-position`, the last
  position of a `close`, a `finish` or a dropped playback goes home as
  that save only, never as a last progress report, and nothing of the
  save fails the end or leaves a `finish` open: the stop's answer is
  the end's. A stop sent again later goes to the server its own handle
  played on. Limits: a home server without the feature is still sent
  plain reports, at a pause and at the end; a report still on its way
  when the player pauses or stops can reach the home server after the
  pause's or the end's save and be kept instead, at most 10 seconds of
  play earlier.
- Added, SDK: `PlaybackBackend::end(handle, last)`, the app's own end of
  a playback (a close, a finish, a drop), with the player's last
  `Place`, answering `Ended { stopped, saved }`. Its default is `stop`,
  saving nothing. `PlaybackBackend::end_saves(handle)` says whether
  that end saves the last place itself, so no last report is sent
  first; `false` by default.

- **BREAKING, FFI (Kotlin imports; Swift builds add a fifth module):** the payloads the protocol's
  messages carry (plans, playlists, search results, downloads, passkeys,
  portable identities, and the rest) are a crate of their own,
  `spoolframe-protocol-types`, which `spoolframe-protocol` depends on and
  re-exports at every old path: Rust code changes nothing. UniFFI makes
  one set of bindings per crate, so 75 types move from Kotlin's
  `uniffi.spoolframe_protocol` package to `uniffi.spoolframe_protocol_types`
  under the same names, among them `PlaybackPlan`, `Selection`,
  `PlaySettings`, `SearchResult`, `HomeScreen`, `ArtworkSize`, the
  `Playlist*` and `Download*` types and `PasskeyInfo`; change their
  imports. Swift sees no change in its source, but the bindings are five
  files and five `*FFI.h` headers now: add `spoolframe_protocol_types` to
  the crates whose header, module map and `.swift` an app's build copies.
  An app that patches each spoolframe crate to the Coldsteel registry
  adds `spoolframe-protocol-types` to its `[patch.crates-io]`. The wire is
  unchanged.
- **BREAKING, protocol (Rust source only):** `ResourceRequest` is
  `#[non_exhaustive]`, and so is its `Media` variant, which gains
  `trace`. Rust code in another crate that matches `ResourceRequest`
  needs a `_ =>` arm, a pattern on `Media` needs `..`, and a `Media` is
  made with `ResourceRequest::media(request, revision, trace)`. Once
  done, a later version can add a kind of resource request, or a field
  of `Media`, without breaking your build. The wire is unchanged for
  either side; Kotlin and Swift do not see the type.
- Added, protocol: a `media` resource request may carry `trace`, the
  app's span as a W3C `traceparent`, as `RpcRequest.trace` does. The
  server's `segment read` span of the read is then a child of the app's
  span: a range of a direct play's file, a progressive conversion's
  output and an HLS segment alike. The field is left out when absent,
  and a server that does not know it ignores it, so either side may be
  older. A value that is not a traceparent is ignored and never
  refused.
- Added, SDK: media reads carry the trace `ClientOptions::trace` gives,
  asked as each read is sent.
- Added, FFI: `SpoolPlayback.read` asks the `TraceContextSource` on the
  player's thread as each read starts, and the playback reader's
  fetches carry the latest read's span. Wrap a Media3 `DataSource`'s
  `read` in its span, and the server's spans of the fetches are
  children of your `data.read` spans. `openResource` reads carry the
  calling thread's span, as any call does.
- Added, protocol (client-visible types): `Reply::PlaybackStarted` and
  `Reply::PlaybackChanged` have `seen_path: Option<SeenPath>` beside
  `wan`: the path the server saw the device's connection go by, which
  its `wan` verdict was made of. `SeenPath { kind, addr, relay }`, with
  `kind` a `SeenPathKind` (`Lan`, `Direct`, `Relay`, `Unknown`; a kind
  a later server adds reads as `Unknown`), `addr` the device's address
  as the server sees it on a LAN or direct path, and `relay` the
  relay's URL. Optional both ways, with no feature: an older server
  sends none, and an older client ignores it. `SeenPath` is
  `#[non_exhaustive]`, made with `SeenPath::new(kind, addr, relay)`.
- Added, protocol: `close::REPLACED` (6). The server closes a signed-in
  device's older connections with it when the device's newer one says
  `Hello`, but only an older connection whose `Hello` named
  `spoolframe:save-position`, which every 0.22 SDK names. A 0.21 SDK
  takes the close for a lost connection and dials again, so two 0.21
  clients on one device key (an app and its extension) would close each
  other in a loop: their older connections are kept, as a 0.21 server
  kept them.
- Added, SDK (client-visible types): `SdkError::ConnectionReplaced`, and
  `SpoolError.ConnectionReplaced` over UniFFI (Kotlin and Swift): the
  link stopped, with no redial, as the server replaced its connection by
  a newer one of this device's key made elsewhere. An older connection
  closed `REPLACED` while a newer one is current changes nothing.
- Added, SDK: `Playback::seen_path` and `PlaybackChange::seen_path`,
  kept on the managed playback's snapshot as of the start or the last
  re-plan (a re-plan to the same plan updates it too, as `wan`), and
  `SpoolPlayback.server_path()` over UniFFI: a `ServerPath { kind:
  SeenPathKind, addr: String?, relay: String? }` record, `None` from an
  older server. For a playback overlay beside `wan()`.

- Added, protocol (client-visible types): feature
  `spoolframe:next-up-remove` (`Feature::NextUpRemove`, also a new case
  of the FFI's `Feature` enum in Kotlin and Swift), the requests
  `Request::HideShowFromNextUp { show }`, `UnhideShowFromNextUp { show
  }`, `BlockShowFromNextUp { show }`, `UnblockShowFromNextUp { show }`
  and `ShowsBlockedFromNextUp`, the reply
  `Reply::ShowsBlockedFromNextUp { shows }`, and `BlockedShow { id,
  show, blocked_at }` in the new module `next_up`. The list is
  retry-safe; each change goes with an operation id, and a retry is
  answered as the first was, so a retry cannot undo a later choice made
  on another device.
- Added, server: a person can take a show off their Next up. "Remove
  from Next up" removes the show's current run: it is back with the
  next episode once they finish another episode of it. "Never in Next
  up" keeps it off until they unblock it. Each has its undo, the blocks
  are listed, and both are per person. Both apply to the show's other
  copies with the same external ids (a paired server's, a second
  library's). A run ends, for good, only with an episode finished after
  the remove, by when it was finished. The per-card remove
  (`HideFromContinueWatching`) works as before. Migration 0073 adds
  their tables, and `show_external_ids`, each show's ids as its episodes
  are saved, which Home matches the show's copies by without asking
  Plex.
- Upgrade, server: 0.21.3 and older do not start on a database with
  migration 0073. To go back after the upgrade, restore a backup made
  before it.
- Added, web UI: My profile has a "Next up" card listing the shows kept
  out of Next up, each with "Unhide" (`me.nextUpBlocks`,
  `me.unblockNextUp`).
- Added, SDK: `On<NextUpRemove>` with `hide_show`, `unhide_show`,
  `block_show`, `unblock_show` and `blocked_shows`, and
  `SpoolSession.next_up_remove()` (`NextUpRemoveApi`) over UniFFI. Each
  change drops the kept Home.
- Added, SDK: `ConnectionState::ServerRestarting { attempt }`, also a
  new case of `ConnectionState` in Kotlin and Swift. The server says
  `ShuttingDown` when it stops or restarts; the SDK dialled it again
  already, but said only `Reconnecting`. Now the state watch, and
  `ServerEvent::Connection` in `watch_server`, say `ServerRestarting`
  while it dials, so an app can show "Server is restarting…" in place
  of a connection error. It is `Connected` when the server is back. A
  server that stays away for about 8.5 minutes after its notice (when
  the waits between dials reach five minutes) is `Reconnecting` from
  then on, as any unreachable server, however often calls hurry the
  dials; a dial that fails for good is `Disconnected`, as before. A
  notice that arrives with the connection's close is still read as one.
  No protocol change.
- Added, SDK (FFI): `SpoolPlayback.set_state(state)` with the new
  enum `PlayerState` (`Playing { pos }`, `Paused { pos }`) in Kotlin and
  Swift, as the Rust SDK's `ManagedPlayback::set_state`. Called on play,
  pause and seek, and from the player's ticks in place of
  `report_position`, it reports a pause at once (no `flush` needed) and
  reports a paused playback every 60 s, so the server does not end it.
  `report_position` works as before.
- Changed, SDK (Kotlin and Swift sources): two changes can stop an
  app's build. An exhaustive Kotlin `when` or Swift `switch` over
  `ConnectionState` needs a `ServerRestarting` (`.serverRestarting`)
  branch. The generated `SpoolPlaybackInterface` (Kotlin) and
  `SpoolPlaybackProtocol` (Swift) have the new `setState`, so a
  hand-written class that implements them (a mock, a fake) needs one.
- Changed, SDK: a `ManagedPlayback` follows its server's connection.
  When a new connection replaces a lost one (after `Reconnecting` or
  `ServerRestarting`), a playback the player says is playing
  (`set_state(Playing)`) reports where the viewer is, at once. If the
  server still holds the playback (a short drop, a Wi-Fi roam), nothing
  changes: the handle stays, and an AirPlay or HTTP stream bound to it
  plays on. If the server ended it (it restarted), it starts again where
  the viewer was, under a new handle, as any use of it that finds it
  ended does: the same restart budget, and only if it plays the same
  way. A playback is never started again while the server holds it. A
  paused playback, or one whose player never called `set_state`, is
  left alone: its next use resumes it if the server ended it, as
  before. A paired server's item (`open_any_playback`) does not follow:
  its progress goes to the user's own server, so a report says nothing
  of the paired server's playback; it starts again at its next use, as
  before. A link the client replaces (`set_server_addresses`,
  `set_relays`, `set_server_relay_urls`) is followed in its place.
  `PlaybackBackend` has a new method with a default, `connection()`.
- Changed, SDK: an admin's stop is final for a `ManagedPlayback`. A
  read, report or seek refused with `PlaybackStopped` ends it
  (`stopped()` is `ByAdmin`): nothing starts it again, neither a later
  use, nor `restart`, nor a new connection. Before, `restart` could
  start it again.
- Changed, SDK: a server whose first dial failed on the network (the
  app has no connection to it yet, so no reconnects either) is not
  dialled again by every call. After such a dial, a call fails at once
  with that dial's error until a wait is over: 250 ms, doubling to at
  most 30 s, each ±20%. `Client::resume` and `Client::add_address`
  end the wait, and so does anywhere new to dial the server: a LAN
  record, an invite's addresses or relays, a paired server's. A dial
  asked for while one is under way is not held back by its failure. A
  dial that connects ends the waits. A dial that fails otherwise
  (storage, the protocol, refused for good) holds no call back, as
  before.
- Changed, SDK (Rust): `ConnectionState` is `#[non_exhaustive]`. Rust
  code that matches it needs a `_ =>` arm, once; a later version can
  then add a state without breaking your build. Kotlin and Swift get
  the new case only.

- Added, admin API (additive): `ServerStatus.mediaSandbox`, how the
  media tools are confined as the server found it at start: the
  `media.sandbox` setting, the level (full, seccomp only, Landlock only,
  off), Landlock (its ABI, or why it is absent), seccomp, the self-test,
  the subtitle decoder's check and the server's own seccomp filter. An
  older server leaves it out; each enum reads a newer server's states as
  `Unknown`. A check is passed, failed, could not verify (its tool did
  not start or did not end), not run, or, for the decoder without
  Landlock, ran unconfined.
- Added, server: the media sandbox on the admin's Server page ("Media
  sandbox"), in `spoolframe-server status`, and on `/metrics` as
  `spoolframe_media_sandbox{level="full|seccomp_only|landlock_only|off",setting="required|auto|off"}`
  and `spoolframe_media_sandbox_landlock_abi`. Landlock counts in the
  level, and its ABI, only once the self-test at start passed, under
  `auto` as under `required`. `/metrics` asks for no session: whoever
  `admin.metrics_from` allows reads them, and an OTLP collector gets
  them with `telemetry.otlp.metrics`.
- Added, web UI and `status`: a warning when the media tools run
  without Landlock or without seccomp under `media.sandbox = "auto"`,
  when it is `"off"`, or when the self-test or the subtitle decoder's
  check failed or could not verify: what is missing, the likely cause
  (no Landlock in the kernel, `lsm=` without it, refused by a seccomp
  filter: systemd's `SystemCallFilter` or a container runtime's profile)
  and the fix (a newer kernel, `lsm=`, allowing the Landlock calls, or
  `"required"`). `MediaSandbox::warnings` in the admin API crate makes
  them. A check not run says why.
- Changed, server: the media tools' self-test logs its pass at INFO, one
  line, where it was at DEBUG.
- Added: `contrib/systemd/spoolframe.service`, a hardened unit for
  hosts without the NixOS module, with the module's hardening (no GPU;
  the GPU lines are there, commented out), each option explained, and
  how to install it, and `contrib/systemd/spoolframe-seal.service`,
  which seals the master key before each start as the module's
  `spoolframe-seal` does. The README points to them and says what
  `secrets.sealing` needs without the seal unit. The flake check
  `reference-unit` fails when a file's `[Service]` lines of a compared
  key are not exactly the module's, or it sets a key the module does
  not, and runs `systemd-analyze verify` on both files.

- Changed, SDK: dropping a `PlaybackController` drops its futures on
  the app's `LocalSpawn` at once, on the thread that drops it: the one
  that follows the playback's changes, and a restart under way, whose
  answer the player no longer gets. Before, they waited on until the
  playback's watch channel woke them, and `PlayerSession::end` can drop
  the playback on a Tokio thread. A GTK app's GLib task woken from
  there after its `MainContext` is gone aborts the app ("Value dropped
  on a different thread"). A GTK or other single-thread-executor app
  drops its controller on its own thread before it ends the playback,
  and no longer has to end those futures itself. The docs of
  `PlaybackController` and `PlayerSession::end` say so.

- Fixed, server: a device on the LAN could be planned as off it, and
  stay so for the whole play. Just after an app reconnects, its old
  connection still open, the new one can have several paths and none
  in use yet; the server counted that as off the LAN and planned the
  play under the WAN limits (an encode where a LAN play copies the
  file). Now the server closes the device's older connection as the new
  one says Hello, so the new one gets its path. And when a connection
  moves onto the LAN and stays there 2 seconds, each of its plays
  planned off the LAN is told it has no share, so the app plans it again
  where the viewer is, now as a LAN play: also with no uplink budget or
  per-stream cap set, where before nothing was told; with a quality the
  viewer chose too, kept. That tell is no longer lost under load (a busy
  uplink, a slow app). Since 0.17.0.

- Changed, HLS bridge (Apple apps): direct play (the original file)
  reaches AVPlayer as it comes off the link. The bridge read up to
  4 MiB from the server, waited for all of it, then sent it on; at
  25 Mbps the player waited about 1.3 s for its first byte of each
  range. Each piece now goes on as it arrives, through the new
  `Source::read_stream` (`FileRead`), which `SdkSource` reads with
  `ManagedPlayback::read_stream`. A request the player drops (a seek, a
  closed connection) gives its server read up at once. A source that
  does not implement `read_stream` reads each range whole, as before.
  Once a range is half sent, the bridge asks for the next one, so it is
  already arriving when the first ends; at most one range is asked for
  ahead. If the link fails part-way, the bridge reads on from the last
  byte sent, while the playback's file is the same, at most three times
  in a row, and not after a failure reading again would not mend (the
  new `Error::Unavailable`: the media file changed on the server).
  Otherwise, and when the file changes between ranges, the body ends
  short and AVPlayer asks again. Which changes are of the file is the
  new `Source::file_changed`'s to say: by default every change is;
  `SdkSource`'s is a re-plan, or a plan not its own, so a body goes on
  through a resume of the same plan or a new verdict on the link. A
  change while a body's first answer is on its way fails it before any
  byte goes out. A read on after a failure stops where the range read
  ahead starts, and takes it.

- Changed, server: a direct play's URL for AirPlay or a cast target (the
  HTTP playback port) sends each piece of the file as it is read, and
  of a paired server's film as it arrives from that server. Before, the
  server read up to 4 MiB, waited for all of it, then sent it. A player
  that drops a request stops the read at once. What of a read went out
  goes on the playback's activity chart: all of it, or the part sent
  before the link failed or the player let go. A paired server's
  playback that moved to another revision between two relayed reads
  (it started again behind this server) ends the body, rather than
  join its bytes to the ones before. The bytes relayed from a paired
  server are counted (`proxied_bytes`) as they are sent on, so a read
  given up part-way, or read ahead and never reached, no longer counts
  what it did not send.

- Fixed, server: run as root over a state directory another user owns,
  the server's advice for a GPU at `/dev/dri` is now the render node's
  group by number, `--group-add "$(stat -c %g /dev/dri/renderD128)"`,
  not `--group-add` "(often `render`)". The image's `/etc/group` has no
  render group, so Docker cannot find it by name, and `--group-add
  render` fails with "unable to find group render". The number works
  whatever the host calls the group. The README and the sealed secrets
  page say the same.
- Fixed, relay: `sudo spoolframe-server relay id --state-dir
  /var/lib/spoolframe-relay` works again on the NixOS relay's state
  directory. Outside the unit, root's default state directory is the
  server's (`/var/lib/spoolframe`), so `--state-dir` is needed; a unit
  given another `services.spoolframe-relay.stateDir` takes that path.
  The unit uses `DynamicUser=`, so the directory is under
  `/var/lib/private`, which is root's with mode 0700. Since 0.21, root
  acts as the directory's owner there, and that user
  cannot pass through `/var/lib/private`, so the command stopped with
  "cannot make /var/lib/private/spoolframe-relay: Permission denied".
  Root now opens the directory first, and the owner makes and reads the
  key through it. What is made there is still made as the owner, and a
  server's state directory is still refused.
- Changed, relay: `relay run` as root over a state directory another
  user owns is refused before it reads or makes anything. The relay
  would serve as root and, with ACME, make its certificate cache as
  root in that user's directory, which the user could then not renew.
  Run it as the directory's owner, or through its systemd unit.
- Changed, server and relay: the server, or a command, run as root over
  a state directory root owns refuses it when its group or others may
  write it, as it already refused such a directory above it; the server
  run as root now refuses one under a directory another user owns or
  may write, as the commands did. Root acts there as root, so a member
  of that group could have put files for it to read. Make the directory
  root's alone (`chmod go-w <dir>`, as the message says), or give it to
  the user the server runs as.
- Fixed, relay: when `relay run` stops (SIGTERM from systemd, or
  SIGINT), it closes the endpoint it asks the main server through
  rather than dropping it. A clean close no longer logs "ERROR
  iroh::socket: Endpoint dropped without calling Endpoint::close". It
  waits 5 seconds at most: a close that takes longer is warned of and
  the endpoint dropped, and iroh may still log that error then.
- Fixed, SDK (downloads): what is kept on the device is not lost in
  rare cases. A sync's answer clears only the offline watch it sent: a
  position and then a mark of unwatched in the same second, the second
  made while the first was on its way, is sent at the next sync, where
  before it was dropped; and each change of a download's watch is kept
  a second after the one before at least, so the server, which keeps
  only what is newer than it has, takes that second change too.
  Removing two copies of one item (two qualities), each watched offline
  and not sent, keeps the later watch
  for the next sync, whichever copy goes last. A queue of unsent watch,
  music or play changes that cannot be read for now stops the change
  that would write over it, with an error, where before it was read as
  empty and replaced; one that cannot be decoded is kept beside it as
  `<name>.unreadable-<seconds>-<pid>-<n>`, a name of its own, and
  started over. Two profiles starting the same download at once both
  hold it, in one process or two on the same downloads (an app and its
  extension); before, the second's write dropped the first's hold and
  watch. The server download the second prepared is let go of. A start
  where a manifest is that cannot be read, or is a newer build's, fails
  rather than write over it. Moving 0.14.0's downloads leaves, at each
  step, a state the next start moves on from: a crash loses no
  profile's holds, and no download is left hidden under a key that is
  not its directory's. A manifest whose kind or server is not its own
  directory's is not read (logged): its writes would go to another
  download's directory. One whose key alone differs takes its
  directory's name as its key. A client opened on downloads another
  client has open (an app's background process, an extension) no
  longer deletes the tracks that client is keeping as they play: each
  client keeps them in a directory of its own under `listening/`,
  touched at each track it starts, and a client's start removes only
  those untouched for a day, never its own process's. No file lock is
  held for it.
- Added, SDK: `Client::shown_download_events()` (`ShownDownloadEvents`),
  the download events checked again as each is given: one made for a
  profile before the app chose another (or cleared it), or while the
  profile shown now is locked here, is dropped. The FFI's
  `watch_downloads()` (`DownloadWatch`) gives these now: an event of
  Alice's still waiting when the app switched to Bob is no longer given
  to Bob's screen, with its file path. The profile, its generation and
  its lock state are read together, so a switch during the check does
  not judge Alice's event by Bob's lock. Once the client is gone and the
  events are read, `recv` ends with `Closed` (the FFI's `next()` with
  `None`). `download_events()` is as before.
- Fixed, SDK: `WatchSynced` is sent only while no profile is shown, or
  the synced user's is and is not locked here. Before, it told the shown
  profile which items another profile watched offline.
- Fixed, SDK: two clients opened at once in one process on one storage
  with no device key make one key. Before, each made its own, the last
  stored won at the next start, and what the other signed in with no
  longer matched the device. An open the app gives up on while its new
  key is being written does not have that write replace the key of an
  open made after it: the key is read, made and stored in a task of its
  own, which holds the lock to its end. Two processes opening at once
  still race: the app's `Storage` has no create-if-absent.
- Fixed, SDK (playback): an HLS segment kept by the FFI from before a
  replan is not served after it: the read says `Replanned` at once, as
  a read from the server does. A playlist whose segment lengths add up
  past what a `Duration` holds no longer panics the client. A
  `MediaReader::read` of a huge range no longer reserves the whole range
  before any byte comes (on a 32-bit TV, past 2 GiB, a capacity
  overflow panic): it makes room as the bytes arrive, and a range no
  memory can hold fails the read (`InvalidInput`), not the process.
- Changed, SDK: UniFFI goes from 0.32.2 to 0.33.0. Apps regenerate
  their Kotlin and Swift bindings with the SDK's `uniffi-bindgen`: the
  library and bindings must be of the same UniFFI version, and bindings
  from 0.32 fail their version check at load (UniFFI's contract version
  goes from 30 to 33). The Kotlin package
  (`uniffi.spoolframe_client_ffi` and the others) and the Swift modules
  keep their names, and the types and functions apps call are
  unchanged. Swift's public `FfiConverterType…_lower` helpers are now
  `@Sendable`. A Kotlin call into the SDK no longer
  makes a JNA `Structure` for its status unless the call fails. The
  Kotlin still runs on Android 8 (API 26): it keeps an object alive
  while its handle goes to Rust with a volatile write, not with
  `Reference.reachabilityFence` (API 28), and it frees objects through
  JNA's cleaner on every API level. UniFFI's fix for a panic while an
  async call's future is dropped, which aborts the app, is not in
  0.33.0, only in its unreleased changes; the SDK takes 0.33.1 when it
  ships. The SDK still builds with rustc 1.98. A Rust crate of your own
  that exports the SDK's types through its own UniFFI scaffolding (a
  function taking a `DeviceSpec`, a record holding an `Item`, a
  `spoolframe_protocol::Feature`) moves to UniFFI 0.33 in the same step
  and regenerates it: the types implement 0.33's `Lift` and `Lower`, not
  0.32's, and a 0.32 export of them does not compile.
- Changed, protocol: `Request::DownloadSubtitle` is no longer
  retry-safe (`policy::retry_safe`): it goes with an operation id, and
  a retry is answered as the first was, so a retry after a lost answer
  no longer counts a paired server's download twice. The SDK sends the
  id itself. A server still takes the request without one, from an
  older SDK. The SDK sends it again after a lost answer only to a 0.22
  server or later (`policy::server_replays`): an older one would
  download it again. Across a server restart it now fails with
  `ServerRestarted`, as every request with an operation id does, rather
  than being sent again; it may have been done before the restart.
- Changed, server: `opensubtitles.api_url`, `subdl.api_url` and
  `subdl.download_url` take `http://` only on localhost: the account's
  password and the API key go to them. Another `http://` URL is refused
  as the config is read.
- Fixed, server: subtitle downloads.
  - A download whose request was cancelled while it was kept let go of
    the site's one-download-at-a-time hold: someone else asking for the
    same result then could spend a second download on it. The keeping
    holds it now, and the second asker gets the first's track.
  - A download not found by the file's hash, its request cancelled while
    it was kept, was never synced to the film, not even when asked for
    again. Its keeping syncs it now.
  - A sign-in to OpenSubtitles that failed or timed out, a download
    given up while it waited for its turn, or one whose token the site
    refused before a new sign-in failed was counted as a download asked
    of the site, and five kept a paired server's users from downloading
    for a day. A download is counted only from when it is asked.
  - A result found by the file's hash stayed a hash match for a day
    after the film's file was replaced, so its download was not synced.
    It is a match only for the file that was searched, checked again
    as results are offered and as the download is kept.
  - A download being synced to its film held the site's downloads and
    its downloader's limit: a slow media mount held up every download
    from the site. They are let go once the download is kept.
  - A search waiting its turn still went to the site after the site
    said to wait (HTTP 429), and a 429 on a subtitle file did not hold
    the site's other calls back. Both wait now, and a shorter wait said
    later does not end a longer one.
  - Hashing a film for a search whose file had become a FIFO waited for
    a writer forever. Only a regular file is hashed now.
  - A changed OpenSubtitles or SubDL setting made its HTTPS client on an
    async thread, which reads the system's CA certificates, and a system
    with none stopped the server. The client is made on the blocking
    pool. With no CA certificates a change is refused, not saved; a
    server that starts with none logs an error and starts with subtitle
    downloads off.
  - Subtitle archives are checked more strictly.
- Fixed, server: previews.
  - Turned off (`previews.when = never`), previews made before were
    still offered and served, and a set being made went on. Off is off
    for them now, and the set being made stops.
  - A Plex index with a frame that does not decode failed the film's
    previews until its file changed or the server restarted. They are
    made from the file then.
  - A tile's two minutes started only once ffmpeg ran: opening the film
    on a stalled mount held a preview worker for good. The two minutes
    now cover the start and the tile's own file too, and only the end of
    ffmpeg's error output is kept in memory. A file whose open is still
    stuck is not opened again until that open ends.
  - Previews turned off and on again while a set was being made could
    remember the film as failed until a restart. A set given up is not
    a failure.
  - Making a film's previews held every picture of it in memory until
    the last was made: near a GB for a 12-hour recording at one second.
    Each sheet of 100 is packed as soon as its pictures are made, so
    at most a sheet's pictures are held. The sheets are as before.
- Changed, server: `previews.cache_mb` is at least 512 (MiB). The disk
  keeps a film's previews whole in a 64th of the cache. Under 512, many
  films' did not fit and were kept in memory only, yet counted as on
  disk, so making previews ahead stopped long before the disk was full.
  The web settings and `config set` refuse a smaller value. A server
  whose config file or settings already hold one still starts, takes
  512 instead and logs a warning once; the settings page shows 512 in
  effect beside it (`SettingEntry::running`). A set too large for the
  disk's block is no longer counted as on disk.
- Changed, server: the log is written to stderr by a thread of its
  own, so a slow reader of stderr (a pipe, the journal under load) no
  longer holds up the server's work. It is still stderr, so the
  journal gets it as before. Under a burst past the lines that may
  wait, the server waits up to a second for room; a stderr that takes
  nothing for that long has its lines dropped and counted, rather than
  holding the server up. A stop, a restart or a restart in place waits
  up to 5 s for the lines logged before it to be written; a second
  signal, up to a second.
- Fixed, server: search over paired servers.
  - This server's Plex down failed the whole search; the paired
    servers' items are found now. When they find nothing either, the
    search fails as Plex did.
  - The results were cut to the limit before the top match was picked,
    so a paired server's exact title could be lost behind this server's
    near ones.
  - Copies merged in the order they came: a copy with both a TMDB and an
    IMDb id now joins the two titles each id found, as one result.
  - "Play from" saved from one copy's page, and progress kept under one
    copy's id, are found through every copy merged with it, not the
    shown one's ids alone.
  - An episode's page offered a paired server's copy of another
    edition's same-numbered episode; its copies are of its air year now,
    as a search merges them.
  - Progress kept offline was saved over a newer state from a copy on
    another server, and an episode finished after it was unwatched here
    did not count as a finish for Next up if another copy was once
    watched: a title's newest state is read across its copies.
  - Progress from a copy on another server shows on every item found
    with a title, not only on titles found on several servers in this
    search (a search of one library finds none).
- Fixed, protocol: `search_rank::year_of` gives an episode's air year
  (`Episode::year`), as it gives a film's: two episodes of one show's
  id, season and number that aired in different years are not merged,
  and a search for a year offers no episode of that year as one of
  another.
- Changed, server: subtitle sync finds speech with earshot 2.0.0, a new
  voice model, in place of 1.2. It reads the same 16 ms frames of 16 kHz
  audio and calls a frame speech at the same score. On ten minutes of
  test speech it is about seven times faster (0.024 s, from 0.178 s, in
  a release build), and a subtitle shifted by 3.2 s or by 1.75 s was
  put back to within 0.1 s, as with 1.2.
- Changed, server: the server's code is now in crates of their own, and
  each part logs under its new crate's name, where it logged under
  `spoolframe_server::<module>`: for example,
  `spoolframe_server::playback` is now `spoolframe_vod::playback`. A
  `SPOOLFRAME_LOG` filter that names an old target still reaches its
  lines: `spoolframe_server=debug` reaches all of them, and
  `spoolframe_server::playback=debug` reaches `spoolframe_vod::playback`.
  A journal grep, a Loki query, an alert or a search of the web UI's
  Logs page sees only the new target: change them. Each old
  `spoolframe_server::<module>` is now under:
  - `spoolframe_kernel`: `admission`, `announce`, `clock`, `connected`,
    `files`, `identity`, `ifaddrs`, `keyed_locks`, `link_stats`,
    `principal`, `recent`, `redact`, `refusals`, `sealing`, `store`,
    `subtitle_site`, `tls`, `wan`;
  - `spoolframe_session`: `app_passkeys`, `auth`, `connection_users`,
    `device_sign_in`, `invites`, `oauth`, `oidc`, `pairing_relay`,
    `passkeys`, `plex_accounts`, `portable`, `remote_sessions`, `ties`;
  - `spoolframe_library`: `catalog`, `content_changes`, `covers`,
    `next_up`, `opensubtitles`, `playlists`, `plex_sync`, `search`,
    `sharing`, `shows`, `subdl`, `subtitle_downloads`, `subtitle_sync`,
    `tracks`, `watch`;
  - `spoolframe_vod`: `ahead`, `encode`, `index_ahead`, `ocr_ahead`,
    `optimized`, `planner`, `playback`, `subtitle_ahead`, `subtitles`,
    `transcode`, `warm_up`;
  - `spoolframe_bulk`: `artwork`, `downloads`, `faces`, `hybrid`,
    `previews`;
  - `spoolframe_peering`: `federation`, `relay_access`;
  - `spoolframe_services`: `gpu_status`, `metrics`, `operations`,
    `playback_debug`, `telemetry`, `uplink`;
  - `spoolframe_alpn_client1`: `client`, `events`, `protocol_info`;
  - `spoolframe_http_playback`: `http_playback`;
  - `spoolframe_runtime`: `admin`, `admin_http`, `backup`, `config`,
    `libraries`, `logs`, `mcp`, `network`, `own_relay`,
    `plex_sync_seed`, `relay_nat`, `runtime`, `web`.

  The client protocol's pictures, downloads, catalog requests, sign-ins
  and account requests, and playback starts and controls, which logged
  under `spoolframe_server::client`, log under
  `spoolframe_services::assets`, `::download`, `::catalog_service`,
  `::session` and `::vod`. A filter such as
  `spoolframe_server::client=debug` no longer reaches these lines;
  `spoolframe_server=debug` still does. Some lines keep their old
  target: `spoolframe_server::client` (a read's and a refusal's),
  `::link`, `::uplink`, `::content_changes`, `::audit`, `::playback`
  (an encode's), `::previews::ahead`, `::config::secrets` and
  `::backup::restore`.

## 0.21.3 (2026-12-13)

- Security, server: fixes in preview sheets and subtitle downloads.
  Update.
- Fixed, server: the artwork and preview caches remove only files
  Spoolframe wrote; a resize or upgrade no longer empties their folder.
  The caches now keep their data in a `store` folder of their own; a
  resize replaces it.
- Upgrade, server: after the upgrade, the previous cache's files at the
  top of each cache folder (`cache/artwork`, `cache/previews`) are no
  longer used: remove them with the server stopped to free space.
- Fixed, server: a preview tile that a hardware decoder gives no frame
  is made again in software; a film's previews were cut short or
  repeated a tile before.
- Fixed, server: a film whose ffprobe timed out, or whose mount or the
  cache's disk was away, gets its previews at the next play. Before,
  it had none until the server restarted.
- Fixed, server: after a restore from a backup, which does not hold the
  downloaded subtitle files, a missing subtitle file is downloaded
  again on request. A downloaded subtitle whose file is missing at a
  start (its volume not mounted yet) is kept, and is not offered as a
  track until its file is back.
- Fixed, server: at start, the server removes from the subtitle
  downloads folder only files it wrote there; other files in it stay.
- Fixed, server: a downloaded subtitle of an item gone from the catalog
  can be removed.
- Changed, SDK: `set_pin_required(None, true)` locks the profile offline
  from the moment it is sent, saved before the server is asked. A
  refusal from the server undoes it; a reply lost with its connection
  leaves it locked until the next `devices()` read. A save that fails
  is the call's `Storage` error; ask again to save it.
- Changed, SDK: `Downloads::start` and `start_music` return
  `ProfileLocked` for a profile locked on this device.
- Changed, SDK: `Downloads::delete` and `cancel` finish even if their
  call is dropped, and act for the profile that was active when they
  were called.
- Changed, SDK: when the profile that fetches a shared download deletes
  or cancels it, another profile that holds it takes it on: the
  download's `user_id` and `username` change to that profile's, and
  `username` is empty when that profile has no session on the device.
  A paused or failed download stays paused or failed; a finished film's
  audio add-ons are fetched as the new profile.
- Fixed, SDK: two profiles letting go of a shared download at once no
  longer leave its file on the device held by no one.
- Fixed, SDK: a device list or trusted-profiles reply sent before a PIN
  was required here no longer unlocks that profile offline.
- Fixed, SDK: a download whose failure cannot be written (a full or
  read-only disk) waits before it is tried again, and no longer holds
  up the other downloads.
- Fixed, SDK: download manifests are read and written off the async
  threads; a slow downloads volume no longer holds up other tasks.
- Fixed, SDK: a library page read that is given up (a view left
  mid-scroll, a cancelled call) no longer stops later pages loading.
- Fixed, SDK: in a converted stream, a seek made while the player is
  slow to stop no longer starts the encode at the older position.
- Fixed, SDK: a re-plan while the player loads its first reader gives
  the player a new reader.
- Fixed, SDK: a converted stream's buffer stays within its cap while a
  read waits far ahead. A read given up far ahead keeps what was read
  before it, and a full buffer keeps the next bytes to read, so the
  player no longer restarts the encode there.

## 0.21.2 (2026-12-11)

- Security, server: fixes in OIDC sign-in, the MCP endpoint and subtitle
  downloads. Update.
- Changed, server: `/mcp` answers only a `Host` that is
  `admin.public_url`'s host, the listener's address or `localhost`,
  behind a reverse proxy too: the proxy must pass on the public URL's
  host.
- Changed, server: `/mcp` refuses a browser-based MCP client whose
  origin is neither the web UI's nor `https://claude.ai`. Native clients
  (no `Origin`) are not affected.
- Changed, server: confirming a recent sign-in through a sign-in
  provider needs the provider to send `auth_time` in its ID token. With
  Google, confirm with a password or a passkey instead.
- Changed, server: a password change also ends your MCP connections;
  connect the apps again. At upgrade, the MCP connections of disabled
  users, and those made before their user's last password change, end.
- Changed, server: enabling a disabled user no longer brings back their
  MCP connections; they connect their apps again.
- Changed, server: the optimized-version pool (`optimized.dir`) and the
  downloads area (`downloads.dir`) each keep an empty
  `.spoolframe-owned` file in their directory. The server refuses to
  start when either directory is not empty and has no such file, unless
  it recognises the folder as its own: an optimized version's or a
  download's file is in it, or its `making` folder holds only files the
  server writes there. An existing pool and downloads area, the default
  `<optimized.dir>/downloads` included, are recognised and marked at
  the first start. If the server refuses a directory, set the setting
  to a new or empty directory, or, if the directory is this server's
  own, create the empty file `.spoolframe-owned` in it.
- Changed, server: `setupStepDone` answers `INVALID_INPUT` for a step id
  the wizard does not have. The step ids are `SETUP_STEPS`, new in the
  admin API crate.
- Changed, server: with more than one sign-in provider, a provider whose
  discovery document does not advertise
  `authorization_response_iss_parameter_supported` sends the browser
  back to `<public_url>/auth/oidc/callback/<key>`, its key the provider's
  name in lower case with each run of other characters one `-`.
  Register that address as a redirect URI at such a provider; the server
  logs it at start, and Settings > Sign-in providers shows it. A single
  provider, and providers that advertise it, keep
  `<public_url>/auth/oidc/callback`.
- Security, server: a runtime setting names an environment variable
  (`${SF_ENV_…}`) only where a credential goes: an OIDC provider's
  `client_secret`, OpenSubtitles' username and password, SubDL's API
  key and the OTLP headers. Elsewhere the settings API refuses it:
  references are taken only at credential settings. A runtime layer
  that already has one elsewhere stops the start with an error naming
  the key and `runtime.ucl`: remove that line, or set the value in the
  config file. The forms the web UI wrote for the subtitle sites'
  secrets load as before.
- Security, server: a new password, a password removed or reset, a
  disable, signing out everywhere else, or leaving ends the user's
  OAuth grants (MCP apps) as it ends their sessions. A disable used to
  hide them only while it lasted, and an app's code could still be
  traded during it.
- Security, server: `config show` no longer prints the config file's
  value of a secret where a runtime value overrides it (`subdl.api_key`,
  `opensubtitles.password`, the OTLP headers, a provider's
  `client_secret`).
- Security, server: the optimized-version pool removes at start only
  the files it named (an id of 32 hex digits, then `.mkv`): a folder
  that holds anything else keeps it. `optimized.*` and `downloads.*`
  now need a recent sign-in to change, as the folders the server
  removes files from.
- Security, server: MCP tools read the library as the user's apps do:
  a source narrowed away from a user is hidden from their MCP apps too
  (search, items, recent, watch history).
- Security, server: MCP's read tools change nothing. Listing playlists
  no longer makes the built-in ones, reading a playlist no longer
  rewrites or drops its moved or gone entries, and reading an item no
  longer moves its watch records; the apps still do this upkeep. An
  MCP-only user sees Liked and All once an app has listed playlists.
- Security, server: the runtime layer is read with UCL macros
  (`.include` and the rest) off; the config file still takes them.
- Fixed, server: an OIDC client secret pasted in the web UI is used at
  sign-in. Since 0.21.0 it is kept encrypted, and sign-in read it as
  text and found none. Secret files are now read off the async
  threads.
- Fixed, server: OpenSubtitles can be given an account from Settings.
  The username and password are saved one at a time, and the first
  was refused without the other; half an account now counts as none,
  with a warning in the log at start and when settings change, until
  both are set.
- Fixed, server: a setup wizard step confirmed while a setting was
  saved no longer loses one of the two changes.
- Fixed, server: Plex media files are looked for on the blocking pool,
  at playback, in the item views and in the path check, and a
  download's file is opened there for each read. ffmpeg, ffprobe and
  the OCR and subtitle-sync tools are started there too, with their
  sandbox prepared (a transcode's first run, still started where its
  caller is synchronous, hands the thread's other tasks on while it
  starts). A slow or stalled mount, or a slow start, held a server
  thread and every task queued on it before.
- Fixed, server: the Plex watch sync takes an item marked unwatched in
  Plex as unwatched here (in Both and From Plex), instead of sending it
  back as watched. A listing from Plex that is not whole clears nothing.
- Fixed, server: a play finished here is sent to Plex as watched and
  never taken back as in progress; a Plex sync pull no longer
  overwrites a watch state saved while the run waited on Plex.
- Fixed, server: after a Plex library rebuild gives an item's key to
  another item, the Plex sync writes neither side for that key, and a
  playlist entry follows its own item rather than the key. A key that
  now holds an item of another kind no longer fails its playlist's
  page.
- Fixed, server: a personal Plex link that cannot be read stops that
  user's Plex sync with "link the account again", and no one else's;
  it no longer falls back to the owner's link.
- Migration 0072 keeps, per user and Plex server, what Plex listed at
  the Plex sync's last run, each user's link generation, and the keys
  found to hold another item. An existing user's first sync after the
  upgrade clears nothing and sends no older state that only Spoolframe
  has where the library also takes Plex's state.
- Fixed, server: playlist artwork follows the libraries shared with
  each viewer. A playlist entry whose item moved to a library one
  viewer cannot see stays in the playlist for everyone.
- Fixed, server: a playlist cover's file is no longer deleted while
  another playlist is being given the same picture; cover uploads are
  taken in a few at a time.
- Fixed, server: library sharing is applied to every item a viewer is
  served.
- Fixed, relay: the relay keeps one connection to the main server, and
  a brief database error on the main server no longer signs devices
  off the relay. `relay run` ends with an error when its relay server
  stops, so its unit restarts it.
- Fixed, server and relay: a key file (`relay.key`, `endpoint.key`,
  `server.id`) is written whole before it takes its name, so a write
  cut short no longer stops the next start.
- Fixed, SDK: a profile takes on a download another profile made on the
  device only once the server lets it download the item; deleting a
  download no longer loses another profile's hold or an offline watch
  written meanwhile.
- Fixed, SDK: profiles with a PIN stay locked offline when the lock
  record can't be read; a PIN changed meanwhile opens nothing.
- Fixed, SDK: each session reads only its own cached catalog.
- Changed, SDK: after a resume or a new sign-in, the catalog cache
  starts empty, so the first screens load from the server.
- Fixed, SDK and FFI: a cancelled or dropped device sign-in wait keeps
  no session or profile on the device, and signing out always takes
  the profile off the device. `FileStorage` can be given to
  `SpoolClient.open` on Android.
- Fixed, SDK: log lines and errors no longer include credentials.
- Fixed, server: a stop saves where playback stopped. Before, a play
  under about 10 s, or the last stretch of a longer one, could resume
  up to 10 s early. Every app gets this with the server.
- Fixed, SDK: an automatic quality change no longer moves the saved
  position back to where the player was when it began.
- Changed, server: a conversion starts playing sooner, most of all a
  tone-mapped 4K HDR film on an AMD card.
- Changed, SDK: a seek in direct play starts playing sooner.
- Added, SDK and FFI: `SpoolClient.open` and `openFiles` take an
  optional `trace`, a `TraceContextSource` the app implements. It is
  asked on the thread that calls into the core, as the call starts, so
  each request carries the span current where the app made the call (a
  `ThreadLocal`, a task-local) as a W3C `traceparent`, and the server's
  span is its child. The core's background work sends no trace. A value
  that is not a valid traceparent, or a source that throws, sends no
  trace. Existing calls compile unchanged. The SDK now asks its
  `TraceSource` before it takes a playback's revision lock. A
  playback's start, seek, track or quality change, restart and close
  carry the trace too. The SDK's new `CallScope` holds what an embedder
  knew as an app's call started, for the tasks the SDK runs for that
  call.
- Added, FFI: `setLogSink(sink, filter)` hands the core's log lines at
  `filter` or above to a `LogSink` the app implements, so an Android
  app can show them. Only the Spoolframe crates' lines are handed over,
  on a thread of the core's own, with no secret in them: relay and
  lookup URLs lose their user, password and query, and an unexpected
  reply is named, not printed. A sink that throws loses that line only.
  Once per process.

## 0.21.1 (2026-12-09)

- Security, server: p521 goes from 0.14.0 to 0.14.1 (RUSTSEC-2026-0662,
  a private key could leak when signing through its digest or prehash
  APIs), and ecdsa from 0.17.0 to 0.17.1. Both come only through passkey
  sign-in (webauthn-rs), which checks signatures with public keys and
  holds no P-521 private key, so the server was not exposed; the update
  keeps the audit clean. serde, serde_core and serde_derive go from the
  yanked 1.0.229 to 1.0.230. No code changes, and the API is 0.21.0's.
- Changed, server and SDK: dependencies updated to their latest
  compatible versions, among them webauthn-rs 0.6.3, iroh 1.6.0,
  rustls 0.23.48, netdev 0.48.1 (the same as iroh's netwatch, so one
  copy), hyper 1.13.1 and zip 9.9.0. The SDK still builds with rustc
  1.98.

## 0.21.0 (2026-12-09)

- **BREAKING, relay: `relay run` and `relay id` refuse a server's state
  directory** (one with `spoolframe.db`). A relay keeps a directory of
  its own: its master key, lock and sealing are that directory's. A
  setup that gave the relay the server's directory must give it a
  folder of its own (`--state-dir`; the NixOS module already uses
  `/var/lib/spoolframe-relay`); the relay makes a new key there, so put
  its `relay id` in the server's `network.own_relays`. The relay also
  holds the directory's lock while it finds or makes its keys.
- **Changed, server and SDK: connections use post-quantum key
  exchange.** The server and apps on this SDK agree on the hybrid
  X25519MLKEM768 (X25519 with ML-KEM-768) instead of X25519 alone, so a
  session recorded now cannot be opened later by breaking X25519 with a
  quantum computer. Identities stay Ed25519. An app or server from before
  0.21 still connects, on X25519. Each handshake is about 1.2 KB bigger.
- Fixed, NixOS: the `spoolframe` admin command takes the environment
  files the `spoolframe` unit has (`EnvironmentFile=`, however the host
  set them). A config or runtime setting that named a secret as
  `${SF_ENV_…}` made every command that reads the config fail with "the
  server has no environment variable". The values are read as systemd
  reads them, never run as shell.
- Changed, NixOS: the `spoolframe-seal` unit is tried again on failure,
  3 s apart, up to 5 starts in 2 minutes, before the server's start
  fails with it: a TPM that comes up a moment late at boot no longer
  stops the server. `secrets seal` under `off`, with no sealed key to
  take out of use, does nothing and succeeds, so a state directory under
  a folder that is not root's alone no longer fails the unit.
- Changed, server: `secrets seal` never seals the master key into a
  directory kept in memory (tmpfs, ramfs): `/etc/credstore.encrypted`,
  or, sealing to the host key, `/var/lib/systemd`. On an impermanent
  root that does not keep them, the sealed key would be gone at the next
  boot, with every secret. Under `auto` the key stays plain, with a
  warning; under `host` the seal unit fails and says which directory to
  keep.
- **BREAKING, server: run as root, the server does not start on a state
  directory another user owns.** A 0.20 setup that ran the server as
  root (Docker `--user 0`) over a volume of uid 1000 now stops at once,
  before it changes anything, and says what to do. Either keep running
  as root and give the folder to root (`chown -R root:root <dir>`), or
  run the server as the folder's owner (Docker `--user <uid>:<gid>`,
  with `--group-add` for the GPU's render group at `/dev/dri`).
- **Changed, server: the server makes a new identity only in a new
  state directory.** If `endpoint.key` is gone but the state directory
  has a server id or a database with users, the server does not start:
  it makes no key and no master key, and says how to go on: restore a
  backup (`spoolframe-server restore`), restore the key from the
  recovery phrase (`spoolframe-server identity restore`), or keep the
  data under a new identity (`identity new --replace`). `id` and
  `fingerprint` refuse the same way. Before, the server made a new key,
  and every app that paired refused the server.
- Added, server: `spoolframe-server identity new --replace`, run with the
  server stopped, gives the server a new identity key and keeps its
  data and its server id. The old key is kept beside it, never removed;
  secrets that cannot be opened without the old master key are kept in
  `unsealable-<time>/`, and a new master key is made. The new key is
  not saved yet, so the backup banner comes back. Apps ask to approve
  the new identity, and paired servers must pair again. Without
  `--replace` it changes nothing.
- Fixed, server: `identity restore --replace` puts the new key and
  server id in place in one step. Before, a crash between removing the
  old key and writing the new one left no key.
- Fixed, server: a restore cut off part way, whose putting back was cut
  off too, is put back whole at the next start. Before, the old key and
  database could be lost.

- **Back up your server's key now.** Until it is saved, admins see a
  banner in the web UI. A backup, or the recovery phrase confirmed as
  saved, clears it. Sealing the server's secrets on disk (RFC-013)
  starts only once the key is saved.
- **Changed, server: the server's secrets are encrypted on disk
  (RFC-013). Back up first.** One master key encrypts the identity key
  (`endpoint.key`), the own relay's key (`relay.key`) and every token in
  `secrets/`; the first start of 0.21 encrypts what is there.
  **A server older than 0.21 does not start on the encrypted keys**: it
  stops, and makes no new identity. To go back, restore a backup made
  before the upgrade.
- Added, server: `secrets.sealing` (`auto`, the default; `host`; `off`)
  and, on NixOS, `services.spoolframe.secretSealing`. With `auto` the
  master key is sealed with `systemd-creds` to the TPM2 (or, without one,
  to the host key) **at the first start after the server's key is
  saved** (a backup downloaded, or the recovery phrase confirmed); until
  then it is a plain file, and the backup banner says sealing waits for
  it. `host` seals to the host key only; `off` keeps a plain file, mode
  0600: the same protection as before. Never bound to PCRs: kernel and
  firmware updates do not stop the server. Without systemd (Docker) the
  key stays a plain file. A change takes effect at the next start. The
  Server page shows which is in use. `secrets.sealing` is read from the
  config file only; the runtime settings cannot set it. On an
  impermanent root, keep `/etc/credstore.encrypted` and
  `/var/lib/systemd/credential.secret` across boots. The own relay's
  master key is never sealed: its `relay.key` is no better protected
  than before.
- Added, server: `spoolframe-server secrets seal`, run as root with the
  server stopped, seals or unseals the master key as `secrets.sealing`
  says. The NixOS module runs it before each start in a new
  `spoolframe-seal` unit (with the state directory's mount, and a
  two-minute start limit), keeps the sealed key in
  `/etc/credstore.encrypted`, and gives it to the server with
  `LoadCredentialEncrypted=`. Run as root, the backup and identity
  commands open the sealed key before they act as the state directory's
  owner; as the server's user they cannot. Run as root, `id`,
  `fingerprint`, `plex check-paths`, `media probe`, `config show` and
  `relay run`/`relay id` (while they read or make the relay's key) act
  as that owner too, and every command reads the runtime settings as the
  owner, never a file that is not a regular one. Run as root, the server
  and every command refuse to make a key, the master key or a private
  directory in a directory root does not own, and say so: root never
  leaves a file there that would stop the next start. The server and every command read
  the keys, the master key, the tokens and the runtime settings only
  from a regular file in their place: a link or a FIFO there is an
  error, never followed or waited on. Sealing never removes the
  only key that opens the secrets: a master key that does not open the
  identity key is refused before anything changes, a sealed key that is
  not the one in use (after a restore) is kept beside it as
  `spoolframe-master-key.<time>.old`, and each new copy is on disk before
  an old one goes. Under `auto`, a key once sealed stays sealed, and when
  the database cannot be read, or `/etc/credstore.encrypted` cannot be
  written, the key stays as it was and the server starts.
- Changed, server: the server does not start if a key file, the master
  key, a token file or the `secrets/` directory can be read by group or
  others; the error names the `chmod` to run. Before, only `endpoint.key`
  was checked, and token files were only warned about.
- Changed, server: a backup holds the secrets decrypted (under its
  password), never the master key. A restore makes a new master key for
  the machine it runs on, sealed at the next start, so a backup restores
  on new hardware. If the sealed key cannot be opened (a cleared or
  replaced TPM, a lost host key), the server and every command say so,
  with why it did not open: only a backup restores everything, the
  recovery phrase the identity alone. A file a newer server wrote says
  so, never "another server's": `identity restore` leaves such a key as
  it is, even with `--replace`.
  `identity restore --replace` then keeps the secrets it cannot open
  aside, in `unsealable-<time>/`, only when there is no sealed key: run
  as root with a sealed key that does not open, it changes nothing and
  says to move that key out of `/etc/credstore.encrypted` first (keep
  it); run as another user with one there, it says to run as root.
  `restore --replace` says which key opens the copy it keeps aside.
- Added, admin API: `ServerStatus.secretSealing`,
  `BackupNudge.sealingWaits`.
- Added, server: backups (RFC-012). Server › Backup in the web UI, or
  `spoolframe-server backup <file>`, makes one file that rebuilds the
  server: the database, the identity key and server id, the own relay's
  key (`relay.key`), the secrets, the run-time settings and uploaded
  playlist covers. Not the config file,
  relay certificates, images, subtitles or caches. The file is encrypted
  under a password the admin chooses (12 characters or more) or the
  server generates; only `spoolframe-server` opens it. Making one and
  downloading it each need an admin who signed in in the last 10
  minutes, and go in the audit list.
- Added, server: `spoolframe-server restore <file>` restores a backup
  with the server stopped. It checks the password and the whole file
  before it writes anything, refuses a state directory with files in it
  unless `--replace` (which moves them aside), and refuses a backup from
  a newer server. A move that fails part way is put back. Run as root,
  the backup commands work as the state directory's owner. `spoolframe-server backup open <file> <dir>` unpacks
  one without restoring it.
- Added, server: the recovery phrase. The server's identity key as 24
  words, on a sheet to print in the web UI (Server › Recovery phrase) or
  from `spoolframe-server identity phrase`.
  `spoolframe-server identity restore` writes the key back from the
  words and the server id: apps that paired connect again. The phrase
  has no password: anyone who reads it can pose as the server. It uses
  the same word list as a person's identity phrase but is not one: an
  app refuses a server's phrase, and the server refuses a person's.
- Added, admin API: `backupCreate`, `backupNudge`, `backupNudgeLater`,
  `recoveryPhrase`, `recoveryPhraseSaved`, and `GET
  /backup/download/<token>` on the admin listener.
- Changed, server: a running server holds a lock on its state directory
  (`.lock`), taken before it reads or makes anything there. A second
  server on the same state directory does not start, and neither does
  one while a restore runs.
- Migration 0070 records when the identity key was saved. An older
  server does not start on the migrated database; to go back, restore a
  backup made before the upgrade.

- Added, protocol (client-visible types): feature
  `spoolframe:catalog-changes` (`Feature::CatalogChanges`, also a new
  case of the FFI's `Feature` enum in Kotlin and Swift), the event
  `Event::ContentChanged { libraries, items, every_item }`, the request
  `Request::FlushCatalog { target }` and its target
  `FlushTarget { Item, Library, Everything, Unknown }`
  (`#[non_exhaustive]`), in the new module `catalog_changes` with
  `GATHERED_FOR`, `MOST_ITEMS` and `FLUSH_EVERY`. `FlushCatalog` answers
  `Done`; there is no new reply.
- Added, server: an app with `spoolframe:catalog-changes` is told what
  changed in Plex. After a Plex event or a flush, the server waits one
  second and then sends one `ContentChanged`. It names the libraries
  that changed, if the person may see them, and the items that changed,
  if the server sent the app their details and the person may still see
  their library. If a whole Plex server changed, or
  more than 200 items, it says `every_item` instead of the items. Paired
  servers get nothing, and an app without the feature gets nothing new.
  Who may see what is checked when each event is sent, not at the
  person's last request: an admin made a consumer, a profile locked by
  its PIN on the device, and a library that is no longer served get
  nothing. A change of a whole Plex server goes only to apps whose
  person sees one of its libraries. An app that does not read its
  events for a while (more than 32 events wait) is not left without
  word: the `ContentChanged` events that could not wait are sent as one
  with `every_item` and their libraries, when it reads again.
- Added, server: `FlushCatalog` drops what the server kept from Plex of
  one item, one library or everything, so the next read asks Plex. A
  person may flush an item or a library that they see. Only an admin may
  flush everything; that also forgets which images may be served, but
  keeps the image files, and goes in the audit list. One account may
  flush once in 10 seconds. A second flush gets `RateLimited` with the
  time to wait. A flush of an item that was not found a short time ago
  asks Plex again before it says `NotFound`. That flush uses the
  account's turn even when it says `NotFound`, and drops nothing that
  other people are served: only an item that is found and that the
  person sees is dropped. The server remembers at most 50,000 changes;
  past that, it treats each Plex server they name as changed. There is
  no SDK call or app control for it.
- Added, server: metrics `spoolframe_plex_flushes_total` (by `target` and
  `outcome`), `spoolframe_plex_changes_told_total` and
  `spoolframe_plex_changes_told_capped_total`. They show no item, title
  or library.
- Changed, SDK: with the catalog cache on, `ContentChanged` marks only
  the entries it names as stale, and the meta libraries for a named
  library. Home is marked only when the event names a library, sets
  `every_item`, or names no item; an event that names only items does
  not mark Home. It forgets nothing. An entry that a screen is watching
  is read again at once: its session has `catalog_changes()` open and
  read the entry in the last 5 minutes. Only the 20 entries read most
  recently are read again at once, at most 4 at a time, so a reconnect
  or `every_item` does not send thousands of reads. `CatalogChanged`
  comes only when the new answer is different. Other entries are read
  again the next time they are read. When the link to a server with the feature comes
  back after a drop, the SDK marks all entries of that server as stale,
  because it did not get the events sent while it was away. This also
  happens when the link was replaced, for example after
  `set_server_addresses`. A re-read that the server answers with
  `NotFound` removes the entry and sends `CatalogChanged`, so the screen
  reads it again and gets the error. A first read that was on the way
  when a change came is read again at once if a screen is watching.
  An `every_item` event that names no library (a server whose
  libraries are not chosen) marks every library page. A resume of a
  profile, or signing in again as the same user with the same role,
  keeps that user's entries: they are read again with the newest
  session's token. A new user here, or a change of role, removes them.
  A re-read that fails for another reason is tried once more 5 seconds
  later, if a screen still shows the entry. The SDK
  names the feature by default; with an older server it works as before. Kotlin and Swift get no new call:
  `watch_catalog()` already gives `CatalogChanged`.
- Changed, SDK (Rust): the protocol enums that can get new variants are
  now `#[non_exhaustive]`. These are `Request`, `Event` and `Reply`, and
  the 54 other public enums of `spoolframe-protocol` that
  have an `Unknown` variant for values they do not know (for example
  `Error`, `PlaybackPlan`, `AudioAction`, `SubtitleAction`,
  `DownloadState`, `Repeat`, `Visibility` and the federation and sign-in
  enums). Rust code in another crate that matches one of them needs a
  `_ =>` arm, once. After that, a later protocol version can add a
  variant in a patch release without breaking your build. `Response`
  stays exhaustive: it is only `Ok` or `Err`, and will not get more
  variants, so a match on it needs no wildcard arm. The wire format is
  the same. Kotlin and Swift are not
  changed.
- Changed, server: `spoolframe_client_request_duration_seconds` has a
  new bucket at 0.15 s, between 0.1 s and 0.25 s. Browse, details,
  episodes and home must answer 95 % of requests in less than 150 ms,
  and this bucket measures that.
- Changed, server: the server now follows each Plex server's event
  stream. When Plex says that an item, a show's episodes or a library
  changed, the server reads only those things again on the next read.
  Before, an edit, an add or a delete could take up to 10 minutes to
  show. Everything else stays cached. The time limits are the same as
  before, so an event that does not arrive costs nothing. Plex does not
  say which show or artist an episode, season or album is under, so the
  server finds it in the items it read lately and reads that show's or
  artist's episodes, seasons or albums again. When it has not read the
  item lately (a new episode, or a track), it asks Plex for the item's
  parents, then reads what is under them again. It asks for the items
  that come within 2 seconds in one request, at most 100 in a request,
  so a scan that adds 1,000 episodes in a minute costs 2 requests. If
  Plex does not say the parents, it reads the library's lists again
  instead. During a library scan, recently
  added, people and the library's list are read again once, when the
  scan ends, and only if the scan changed an item. Plex scans each
  library every 20 to 45 minutes, and a scan that finds nothing changes
  nothing. A scan that sends nothing for 10 minutes counts as ended.
  When more than 200 items of one Plex server change in a minute, the
  server reads everything from that Plex server again, as a reconnect
  does: once at the 201st item, and once more when the minute ends if
  more items changed. During a scan, it does this once, when the scan
  ends. It does not ask Plex for the parents of these items.
  When the stream connects again, everything from that Plex server is
  read again. A paired server's next sync also reads a changed show
  again at once, not after 6 hours, and keeps the shows and artists
  that did not change for those 6 hours, through the library scans.
- Added, server: metrics for the Plex event streams.
  `spoolframe_plex_events_total` counts events by `server` and `type`,
  `spoolframe_plex_events_unparsed_total` counts events that did not
  parse, `spoolframe_plex_event_stream_up` says if a stream is connected,
  `spoolframe_plex_event_stream_reconnects_total` counts reconnects, and
  `spoolframe_plex_event_stream_too_long_total` counts streams dropped
  because a line or an event was longer than 1 MiB.
  `spoolframe_plex_cache_out_of_date_total` counts cached reads that were
  not used because an event changed them, by `tag` (`item`, `children`,
  `section`, `recent`, `people` or `server`). They
  show no item, title or token.
- Changed, server: a paired server's sync reads much less from Plex. A
  show or an artist whose entry in the library's list is the same as at
  the last sync (the same details, episode or track count, and time of
  the last change in Plex) is sent as it was read then, and its seasons,
  episodes, albums and tracks are not read again. Each one is read again
  at least every 6 hours, so an edit to one episode gets to the paired
  servers in that time. This is so only while the Plex server's event
  stream is connected; while it is not, a show or an artist is used
  again for 1 minute at most, as before. What is kept is built only
  from fresh reads, never from a cached reply that is up to 10 minutes
  old. A restart reads everything once.
- Changed, server: `federation.walk_reuse_secs` is now at most 6 hours
  (21600), not a day. A higher value is used as 6 hours. A walk kept
  longer could outlive the record of the Plex changes that make it out
  of date.
- Changed, server: `spoolframe_plex_requests_total` has a new `call`
  label that says what each Plex request was for (`item`, `details`,
  `external_ids`, `items_by_id`, `children`, `episodes`, `listing`,
  `search`, `find`, `sections`, `playlists`, `image`, `artwork_check`,
  `watch`, `preview_index`, `identity`, `parents` or `other`). A query that adds
  the series by `server` gives the same totals as before.
- Changed, server: `spoolframe_cache_requests_total` for the
  `plex_replies` cache has a new result, `joined`: a read that did not
  find a reply and waited for a Plex read that another read had already
  started. These reads were counted as `miss` before. Now `miss` counts
  only the reads that went to Plex.

## 0.20.2 (2026-12-07)

- Changed, SDK: the published crates (spoolframe-client-sdk,
  -client-ffi, -types, -protocol, -policy, -hls-bridge, -telemetry,
  -test-dir) need rustc 1.98, not 1.99, so an app can build them with
  the GNOME 51 Flatpak runtime's Rust. The API is 0.20.1's. The server
  still needs 1.99 and is built with the latest stable; CI checks the
  SDK crates with 1.98 on every change.

## 0.20.1 (2026-12-07)

- Security, server and SDK: serde_json goes from 1.0.154 to 1.0.157,
  which fixes RUSTSEC-2026-0650 (a `Value` parsed from untrusted input
  can overflow the stack) and RUSTSEC-2026-0649 (a `RawValue` read from
  a map skips its JSON check). The server parses JSON from Plex, from
  apps and from the admin API. The crates now require serde_json
  1.0.157 or later, so an app that updates to them gets the fix too.
- Changed: pin-project-lite goes from 0.2.18, which was yanked, to
  0.2.19.

## 0.20.0 (2026-12-07)

- Fixed, server: a subtitle file beside a film that is rewritten where
  it is (a fixed `.srt`, a new rip's `.sup` under the same name) is seen
  at the next play, without a restart; before, only one added or
  removed was. A film is described again when its subtitle files (their
  names, sizes and times) change, not when any other file in its folder
  does. The background OCR reads a PGS or VobSub file put beside a film
  it had already settled on its next walk.
- Fixed, server: a conversion held back for its reader could leave the
  scratch space over `transcode.scratch_limit_mb` with segments behind the
  reader still on disk: what it wrote while it checked the space was
  taken as checked, and a held conversion writes no more. It is checked
  on the next look now.
- Added, SDK: a server is added by a domain (RFC-003). The operator
  publishes `_spoolframe.<domain> TXT "v=1;endpoint=<key>[;pkarr=<url>]"`
  and the app calls `Client::look_up_domain(domain)` (FFI
  `SpoolClient::look_up_domain`), then `connect` and `pin` as after
  `look_up_server`. It answers `DomainLookup { domain, endpoint_id,
  fingerprint, pkarr }`; the server is looked up at the pkarr server
  it names, as at an invite's `lookup`. Transport relays come only from
  the server's signed record, never from DNS. The name is asked fully
  qualified, so a search domain never answers for it. Other TXT records
  at the name (a wildcard's SPF) are passed over. The record is read as
  written: spaces around fields, and the zone file's quotes a DNS
  provider kept, are read through; a `pkarr` URL that does not parse as
  a lookup URL (ASCII, with a host) is `Malformed`. New error
  `DomainLookupFailed { domain, reason }` with `DnsFailure`
  (`NoRecord`, `Several`, `Malformed`, `NoAnswer`). A later record
  naming another key is `IdentityChanged`, as for an address lookup.
- Fixed, SDK: a domain or web address a saved server was pinned after
  that comes to name the key of another saved server is
  `IdentityChanged` too; it was taken without a word.
- Added, server: the Server page's "Generate DNS discovery record"
  asks for the domain apps will type and gives the `_spoolframe` TXT
  record's name and value to copy into a DNS provider's form, a TTL
  hint and the zone file line; `spoolframe-server dns-record <domain>`
  prints the same, from the admin API's new `dnsRecord(domain)`. The
  record names `network.pkarr`, and `spoolframe status` prints it; the
  admin API's `serverStatus` has `pkarr` and `dnsRecord`. A `network.pkarr`
  URL with a `;` is refused, as the record splits its fields by it.
- Added, protocol: `dns_record`, the record's grammar, which the server
  writes and the SDK reads.
- Fixed, SDK: `spoolframe-hls-bridge` 0.19.0 did not compile on stable
  rustc 1.99.1 ("queries overflow the depth limit!" laying out
  `SdkSource::read`), so the FFI failed to build for Android (and the
  host) there; rustc 1.100 built it. The crate raises its recursion
  limit. Every crate now declares `rust-version = "1.99"`, the rustc the
  nix package is built with.
- Added, protocol: `ChangeAudio { handle, audio, bitmap, position_ms,
  display }`, under the new feature `spoolframe:change-audio`: another
  audio track for a playing playback, planned again with the same
  subtitle and restarted where the viewer is, as `ChangeSubtitle` does.
  The track is kept as the person's pick for the series or movie (the
  audio part of their track override; the subtitle part stays), so a
  resume or the next episode starts with it, and the next episode's
  subtitle is read ahead again for it. A server without the
  feature answers `unsupported`. On a play through a paired server, the
  server it plays from answers it. SDK: `ManagedPlayback::change_audio`
  and `Session::change_audio`, `FeatureOff` without the feature, or when
  the paired server played from is older; FFI:
  `SpoolPlayback.change_audio(audio, position)`.
- Changed, server: a subtitle picked during a play (`ChangeSubtitle`)
  is remembered as the person's pick for the series or movie, as
  `SetTrackOverride` saves it, so a resume or the next episode starts
  with it; turning subtitles off remembers "off". The audio part of the
  pick stays as it was. A change to the track already playing (the SDK
  re-sends one when the subtitle's timing changes) saves no pick. A
  paired server's user has nothing saved.
- Added, server: subtitles are read ahead of a play. Turning an
  embedded track into text reads the whole film, since its packets are
  spread through it, and a picture track (PGS, VobSub, DVB) is then read
  with OCR: 68 s for a Blu-ray remux's PGS track on a disk pool, which
  an app gave up waiting for. When an episode starts, the server reads
  the subtitle the show's next episode (in Next up order) would use;
  when an item's details are opened, it reads that item's. The tracks
  are the ones a playback on that device would read as text, from the
  person's subtitle preferences and their pick for the series or movie,
  plus forced tracks in the chosen audio's language. One track is read
  ahead at a time, at the lowest CPU and I/O priority, into the cache a
  playback reads from; a cached track is not read again. At most 8 wait
  their turn, next episodes first, then the newest: a details page
  opened long ago does not go before the episode about to play, and
  read aheads never count against the subtitles a playback may have
  made at once. An item is looked at again when the person's
  preferences or their pick for it change. A read ahead does not take the OCR turn, so a
  playback's OCR never waits behind it.
  A playback that asks for a track being read ahead, or waiting to be,
  never waits on that idle read: the read ahead is stopped and the track
  read at once at the normal priority. A read ahead that fails is not
  tried ahead again for an hour, but a playback that asks for the track
  always tries. Each read ahead logs "read a subtitle ahead" with `secs`, and
  `spoolframe_subtitles_read_ahead_total{outcome}` counts them,
  `spoolframe_subtitles_read_ahead_lookups_total` the items looked up
  for them (at most two at once, at the lowest priority), and the
  OCR metrics (`spoolframe_ocr_queued`, `spoolframe_ocr_total`) count
  only playbacks' tracks.
- Added, server: `subtitles.ocr` is `"always"`, `"if_not_supported"`
  (the default) or `"never"`, a live setting (NixOS:
  `services.spoolframe.subtitles.ocr`, which the module now writes in
  place of the old `ocr = true`). With `if_not_supported`, a
  device whose decoders draw the track's format (PGS, VobSub, DVB) gets
  the original track in the stream, with nothing read; every other
  device gets it read as text. `never` reads nothing, whatever anyone
  chose. The old `true` and `false` still read, as `always` and `never`,
  with a hint to write the new value. Whether picture subtitles are
  offered as text (`ocr_offered`) follows the mode as it changes, and a
  server started in `never` checks the subtitle decoder's confinement
  when the mode first leaves it (with `media.sandbox = "required"`, a
  decoder that fails puts the mode back to `never`).
- Added, server: each person's picture subtitle choice
  (`TrackPreferences.subtitles.bitmap`) is `as_text`, `pictures` or
  the new `if_not_supported`, or is left to the server (`server`, the
  default, `None` in the SDK). A person's choice wins over
  `subtitles.ocr`, except in `never`. The web profile offers all four.
- Deprecated, server: the picture subtitle choice `text`. Every save
  wrote it, chosen or not, so a kept `text` reads as `server`; `as_text`
  is the explicit choice now. An older app shows `as_text`,
  `if_not_supported` and `server` as "read as text". When it saves, its
  `text` keeps the choice the server has, except `pictures`, which
  becomes `server`, so its switch from pictures to text still works.
- Added, protocol: `TrackPreferencesInfo.bitmap_in_effect`, how
  picture subtitles are shown for the person now: their choice, or with
  none the server's mode, and `pictures` while nothing is offered as
  text. The FFI's `PictureSubtitles.as_text` follows it, so a person
  with no choice on a server in `always` is shown as reading text. A
  server before 0.20 leaves it out and answers the old `text`, which
  reads as text, and `PictureSubtitles.choice` gives it as `as_text`.
- Added, server: every picture subtitle track of every library is read
  as text in the background, unless `subtitles.ocr` is `never` or
  tesseract has no language: newest
  items first, then the rest, one track at a time at the lowest CPU and
  I/O priority. It waits while anything converts, a playback is being
  prepared, a playback's OCR runs or a read ahead waits; a track it is
  reading is stopped then and read later, and a playback asking for it
  takes it over. A restart passes over what is in the cache already. It
  stops at nine tenths of the subtitle cache rather than push out what
  playbacks read. A file with a track that failed is looked at again on
  a later walk, after the hour a failed track waits; a track cached as
  SubRip without its WebVTT is read again. It does not even probe a
  file while it has to wait. Activity shows what
  it is doing (`off` while `subtitles.ocr` is `never`), and
  `spoolframe_ocr_background_queued`,
  `spoolframe_ocr_background_total{outcome}` and
  `spoolframe_ocr_background_state{state}` count it.
- Added, server: `subtitles.cache_mb`, a live setting, sets how much
  the subtitle cache keeps, 2048 MiB by default (it was a fixed
  512 MiB); past it the least recently used go.
- Added, server: one OCR read keeps the text as SubRip and WebVTT both,
  so a track read for one device is there at once for any other.
- Added, server: as an episode starts, the first 64 MiB of the next
  episode's file is read at the lowest I/O priority, so disks asleep
  since the last episode spin up while this one plays. Once per file in
  10 minutes; `media.warm_next_episode`, a live setting, on by default.
  `spoolframe_warm_up_files_total{outcome}` and
  `spoolframe_warm_up_read_bytes_total` count it.
- Added, server: `subtitles.read_ahead`, a live setting, on by default,
  turns the subtitle read ahead off.
- Added, web: an "Ahead of time" settings page lists every setting for
  work done before a play: subtitle read ahead, the OCR mode, the next
  episode's disk, binge-ahead, previews and keyframes. Each is still on
  its own page too.
- Changed, server: converting a text subtitle (ASS or `mov_text` to
  SubRip or WebVTT, say) logs "converted a subtitle to text" at INFO
  with `secs`, as OCR logs "read a subtitle as text", so both show how
  long a subtitle took.

## 0.19.0 (2026-12-03)

- Changed, server: Home and the "Recently played" row ask Plex less and
  ask at the same time.
  - Home reads Continue watching, Next up and Recently added at the same
    time.
  - Continue watching, the watch history and the row's season lookups
    read a Plex server's films and episodes in one request per 100
    items, and items read in the last 5 minutes not at all. These items
    have no cast, as Next up and Recently added never had.
  - The row makes its playlist cards, and each cover's item lookups, a
    few at a time.
  - The catalog's kept replies: callers that miss the same reply at the
    same time share one Plex read. "Not found" and "not served" are
    kept for 60 s, other failures are not kept. A reply older than 60 s
    and less than 10 minutes old is answered at once and read again in
    the background, once. So a new episode shows on Home one read later
    than before. A changed catalog still forgets every reply, and also
    the reads in progress and the kept failures.
  - New spans (target `spoolframe_perf`): `home.continue`,
    `home.next_up` (`shows`, `kept`), `home.recently_added`,
    `row.backfill` (`items`), `row.find`, `row.playlists` (`cards`),
    `row.mosaic` (`lookups`, `kept`), `catalog.items_kept` (`wanted`,
    `batched`) and `catalog.item` (`cache`: `hit`, `stale`, `missing`,
    `miss` or `joined`).
- Changed, server: the items read from each Plex server are kept in
  memory for 5 minutes. A page or a Home row shown again asks Plex only
  for the items it does not have. The items of a sorted page are kept as
  it is listed, so reading the same items by id later asks Plex nothing.
  Requests for the same items at the same time are one Plex read. The
  items hold no user's watch state, and each item is served only to a
  person who may see its library. An edit in Plex shows within 5
  minutes. A changed catalog (a library or Plex server added, removed or
  changed) forgets them. The new live setting
  `catalog { items_memory_mb = 32; }` is the limit for each Plex server.
  The `plex.by_id` span records `cached` (the ids found in memory) and
  `flight`.
- Added: `spoolframe-telemetry`, the server's OTLP export as a crate of
  its own, MIT OR Apache-2.0, so that the Linux client exports through
  the same code. It adds what a client needs: `Exporter::apply` now
  checks a config and builds the new export before it stops the old one,
  so a bad endpoint or header leaves the running export as it was;
  `test` sends one span and says why an endpoint fails (refused, TLS,
  credentials, no answer, not a collector); and a sampling ratio. The
  server exports as before: the same resource, spans, logs, metrics and
  sampler.
- Added, server: `spoolframe_walk_cache_lookups_total{cache, outcome}`
  counts lookups in the two walk caches. `cache` is `meta` (a meta
  library's merged walk) or `watch` (a walk filtered or sorted by watch
  state). `outcome` is `hit`, `miss` or `expired`. A miss or an expired
  lookup walks every source again, so this shows how often a library
  page or a filter change pays for a full walk.
- Added, server: `spoolframe_catalog_stage_duration_seconds{stage,
  outcome}` times the stages of `Items` and `ItemFilterValues`: `scope`,
  `library`, `page`, `browse`, `fill` and `filter_values`. Each stage is
  also a span (target `spoolframe_perf`, INFO) under its request's
  `client request` span. Encoding and writing the reply is a
  `reply.write` span with its size, and the request span records
  `reply.bytes`. To turn the spans off on their own, use
  `SPOOLFRAME_LOG=info,spoolframe_perf=off`.
  The meta library's path also gets spans:
  - `meta.walk`, with its cache outcome and its entries;
  - `meta.source_walk` and `meta.source` for each source, with its kind
    and outcome;
  - `meta.merge`, `meta.page` and `catalog.items_by_id`;
  - `watch.browse`, which says which path the page took, and
    `watch.walk`, `watch.catalog_walk` and `watch.rows`;
  - every Plex listing and count (`plex.listing`), `plex.directory`,
    `plex.walk` (its pages), `plex.by_id`, `plex.values` and
    `plex.section_sorting`;
  - the federated cache's reads (`sql.cached_sorted`, `sql.cached_values`
    with a `sql.facet` for each part), and the wait for a connection
    (`sql.begin`).
  The spans carry counts and outcomes, never an id, a title or a
  filter's values.
- Added, protocol: `RpcRequest.trace`, an optional W3C `traceparent`.
  When it is valid, the server's `client request` span is a child of
  the app's span, so one trace runs from the app to the server. The
  field is left out when absent, and a server that does not know it
  ignores it, so either side may be older. A value that is not a
  traceparent is ignored and never refused. The server exports its
  span whatever the app's sampled flag says.
  `spoolframe_protocol::trace::TraceParent` parses and formats the
  value.
- Added, SDK: `ClientOptions::trace` takes a `TraceSource`, an
  app-supplied function that returns the app's current trace as a
  `TraceParent`. The SDK sends it with each request, so the server's
  span becomes the app's span's child. With no source, the SDK sends
  none. The SDK has no OpenTelemetry in it.
- Added, SDK: timing spans at TRACE on target `spoolframe_perf`:
  - `sdk.items` and `sdk.filter_values`;
  - `sdk.catalog_read`, which says whether the catalog cache answered
    `fresh`, `stale`, `miss` or `disabled`;
  - `sdk.revalidate`, a root of its own linked to the read, so it never
    holds the app's span open;
  - `sdk.rpc`, with its attempts and how it ended, `dropped` when the
    app gave up on it;
  - `sdk.on_connection` (whether it was `retried`) and `sdk.probe`;
  - `sdk.connection`, which says whether the connection was already
    open, reconnected or dialed, and holds the waits for a resume's
    check, the supervisor, the dial lock and the dial;
  - `sdk.exchange`, with the request's type and bytes, the reply's
    bytes and the phase it reached, holding `sdk.stream_open` (a wait
    when the server allows no more streams), `sdk.request_write`,
    `sdk.reply_read` and `sdk.decode`.
  An `sdk.options` event at open says whether the catalog cache is on.
- Added, protocol: `codec::write_encoded_frame`, and
  `codec::read_reply_bytes` is public, so a caller can encode once and
  time the read apart from the decode.
- Fixed, server: the `plex request` span named the whole Plex path, so a
  by-id batch put up to 100 rating keys in a trace. Its `path` is now
  the route, each id replaced by `{id}` and the query left out
  (`/library/metadata/{id}`), and a new `ids` field says how many ids
  the path had.
- Changed, server: a page of Plex items is read from Plex up to 4
  requests of 100 items at once, not one request after another. A
  filtered Home page of 269 items spent 894 ms of its 995 ms in three
  such requests in a row; it now waits about as long as the slowest
  one. The catalog inspector's rows are read the same way. The order of
  the items, and what is left out, is as before.
- Changed, server: a Plex library's filter values are asked of Plex at
  once, not one request after another: its genres, content ratings,
  years and resolutions, and the counts of each resolution and range,
  at most 4 requests to one Plex server at a time from every caller. A
  section's values are then kept for a minute, and callers that ask
  while they are asked for wait for the same answer. A failure is never
  kept. A meta library still joins its sources' values for each person.
  A film added to Plex shows in a filter's values within that minute.
  `plex.values` says whether the values were kept (`cache`) and whether
  this caller asked Plex (`flight`: `leader`, `joined` or `bypass`).
- Changed, server: requests that need the same walk at the same time
  (a meta library's pages asked at once, or a person's pages sorted or
  filtered by watch state) now wait for one walk, where each walked
  every source. People who see different sources never share a walk.
  `spoolframe_walk_cache_lookups_total` has a new `outcome`, `joined`:
  a lookup that waited for another request's walk. `meta.walk` and
  `watch.walk` have a `flight` field (`leader`, `joined` or `bypass`).
- Fixed, server: a walk by watch state that was under way when the
  person marked an item could be kept, so their next pages showed the
  state from before the mark for up to a minute. It is no longer kept,
  and no later request waits for it.
- Changed, SDK: with the catalog cache on, `item_filter_values` and
  `item_filter_values_in` are kept for 30 seconds, per library and per
  scope as given (`None` and `Some(Home)` are kept apart). A change to
  the libraries, a heart, a playlist change or a pull to refresh forgets
  them; a watch change does not, as they count no watch state. With the
  cache off, each call asks the server, as before.
  **Breaking:** `CatalogKey` has a new variant, `FilterValues { library,
  scope }`, so an exhaustive `match` on it (in Rust, Swift or Kotlin)
  needs a new arm.
- Fixed, SDK: a catalog read begun before a server's event cleared that
  server (a library change, a heart, a playlist change), or before
  everything was forgotten, was kept when its user had nothing kept yet.
  It is now not kept, so a revoked library is not shown from the cache.
- Fixed, SDK: a kept read whose re-read was under way when an event
  cleared its server or session without dropping it (a watch change,
  a Home clear) never re-read again, and was shown stale until it was
  dropped. Its next stale read now re-reads it.
- Changed, SDK: with the catalog cache on, reads of one thing not yet
  kept (a page, filter values, Home) that come at the same time are one
  request to the server, not one each. A read joins a request in flight
  only when nothing it covers was cleared since that request began.
  When every read waiting on a request gives up, the request is dropped.
  At most 256 such requests are coordinated; past that, a read asks on
  its own. `sdk.catalog_read` gets a `flight` field on a miss: `leader`,
  `joined` or `bypass`.
- Changed, SDK: a catalog read whose server, user or cache was cleared
  while its request was in flight is no longer answered with that
  request's result: it reads again, once. If another clear comes during
  that second read, its answer is returned but not kept, so a stream of
  clears cannot hold a read.
- Added, SDK: `CatalogKey::items(library, offset, limit, sort, filter)`
  builds the key under which `items_sorted` keeps a page, with the same
  rules: an empty filter is no filter, and a filter's lists are sets.
  An app builds it for the query a screen shows and compares it with
  `CatalogChanged::key` to tell whether a change is that screen's. It is
  `None` for a sort and filter that cannot be keyed; such a page is
  never kept.
- Fixed, SDK: a library page filtered by the same values in another
  order, or with a value repeated, is the same kept page. A page whose
  sort and filter cannot be written as a key is asked and not kept; it
  was kept as the plain listing.
- Changed, server: when a client stops waiting for `Libraries`, `Items`,
  `ItemFilterValues`, `Home` or `Search` (it closes the request's
  stream), the server stops the work and does not answer. The Plex and
  database reads stop with it. The request's span and
  `spoolframe_client_requests_total` say `outcome="abandoned"`. Any
  other request, a change in particular, still runs to its end.
- Added, server: a resource read other than a playback's media (an
  image, a subtitle, a download) is a `resource` span (target
  `spoolframe_perf`, INFO) with its `kind` and `outcome`. Under it,
  `resource.write` has the bytes written and `stalled_ms`, the longest
  wait for one part of an image. An image's read has `artwork.fetch`
  (the catalog's original, with its bytes) and `artwork.resize` (with
  the original's and the result's bytes, and `queued_ms`, the wait for
  a resize slot, inside the span) when the cache did not have
  it. A resource request carries no trace context, so the span is a
  root of its own. The `resource` and `client request` spans record
  `limits` (`stranger` or `known`, the connection's stream limits when
  the stream was taken) and `peer.streams` (the streams being answered
  then, this one included). Raising a connection's limits logs one
  DEBUG line on `spoolframe_perf`.
- Added, server: `plex.by_id` records `recent`, how many of the items
  it was asked for it read in the last minute on that Plex server, so
  `sum(recent) / sum(wanted)` says whether keeping read items would
  pay. It remembers at most 50,000 items, as hashes only.
- Added, SDK: `sdk.stream_open` records `streams_blocked`, how many
  STREAMS_BLOCKED frames the whole connection sent while the stream
  was opened. Above 0, the connection was at the server's stream limit
  during the open; it does not prove that this open waited, as another
  open on the connection may have sent them. `sdk.exchange` records `in_flight`, the other exchanges under
  way on the connection when it began.
- Changed, server: a meta library page that takes in one source is
  asked of that source as a page when the source can sort and filter it
  itself: no watch-state filter or `last_played` sort (unless the source
  applies them), and a sort and filter parts the source has. For Plex
  that is one listing of the page, with its items. Before, the whole
  section was listed (1.1 s for 812 items) and then the page's items
  were asked for by id (another 280 to 590 ms). The items, their order
  and the total are the same. A page with two sources or more, or that
  needs watch state, is still cut from the merged walk. Which way a page
  goes depends only on the query and its sources, so every page of one
  query goes the same way. `meta.page` records `path`: `fast` or `walk`.
- Changed, server: a meta library's merged walk past its minute, up to
  10 minutes old, is answered at once, and each of its sources is walked
  again once in the background; the next page has the new walk. Pages
  asked meanwhile share that one walk. A walk again that fails keeps the
  old one. A walk that left out a source is never answered past its 5
  seconds, and a walk older than 10 minutes is made again before the
  page answers, as before. So a library in use stops waiting for a cold
  walk every minute; a film added to Plex can take up to 10 minutes to
  show in a meta library page that is cut from a walk (one with several
  sources, or by watch state). `spoolframe_walk_cache_lookups_total` has
  a new `outcome`, `stale`, and `meta.walk` records `cache=stale`; the
  background walk is a `meta.walk_again` span with its `flight` and
  `outcome`. Walks by watch state are not answered stale.
- Changed, server: a Plex library's filter values are kept for 5
  minutes, not one. A film added to Plex shows in a filter's values
  within those 5 minutes.

## 0.18.2 (2026-11-30)

- Fixed, server: on NVENC and QSV, a conversion run that starts past the
  last frame was reported as a GPU failure. The film was then decoded in
  software from then on, and other encoders were tried. Such a run now
  ends the stream, as it already did on VA-API, whatever the encoder
  prints. When a run on the GPU from a seek fails before it writes
  anything, and no allocation failed, the server now decodes one frame
  of the stream the run encodes, at that point, in software, with no
  encoder. If there is no frame, the stream ends there. If there is a frame, the run fails as before and moves to
  the next encoder, as it does for a size the encoder refuses or NVENC's
  session limit. A run from the start that decodes nothing is still the
  GPU's failure (GitHub #1).
- Changed, server: a seek, a quality change or a subtitle change that
  starts a new conversion run logs "playback restart timed" at INFO,
  with the same fields as "playback start timed" (`plan_ms`,
  `keyframes_ms`, `keyframes`, `first_segment_ms`), and also `why`
  (`seek`, `quality`, `subtitle`), `start_ms` and `epoch`. A seek keeps
  its plan, so its `plan_ms` is `none`. When a restart is slow, the line
  shows which phase took the time (GitHub #5).
  An HLS player that seeks or changes rung by reading a segment the
  running run does not have gets the same line, with `why` `segment` or
  `rung`, in place of "hls run restarted" or "hls rung switch". Those two
  lines remain for a switch served from what was already written.
- Added, server: meta libraries (`spoolframe:meta-libraries`). A client
  that names the feature gets three libraries, Movies, Shows and Music
  (`meta:movies`, `meta:shows`, `meta:music`), each made of the Plex
  libraries of its kind the person may see (`Library.sources`, each with
  its server). Items, filter values and search over a meta library merge
  its sources: in title order, or in the sort asked, totals summed. A
  source that does not answer is left out. A client without the feature
  gets each source as a library, as before, and a `meta:` id from it is
  not found. Paired servers' libraries stay their own rows.
- Added, server: each source (a Plex library) is shared with everyone,
  or narrowed to chosen people. Everyone is the default, guests
  included, and every library is everyone's after the upgrade. Admins
  see every source; a paired server's user is governed by its pair's
  grants, as before.
- Changed, server: narrowing a source hides it and never deletes. The
  people who lost it no longer see it in Libraries, its items, search,
  Home or Next up, cannot play, download or fetch its artwork, and are
  told `LibrariesChanged`; their open playbacks of it end. Their watch
  state, plays, playlist entries and downloads stay: a download made
  is marked no longer available, and goes a day after its last read.
  Sharing it again brings it all back.
- Changed, server: Plex watch sync goes each person's way, per Plex
  server: Off, To Plex, From Plex or Both. A library's own `sync` now
  only says whether it takes part: `off` leaves it out, and
  `from_plex`, `to_plex` and `both` all mean it takes part.
- Changed, server: the upgrade keeps syncing as the config did. At the
  first start, each person already linked gets, on each Plex server,
  the direction its libraries synced before: `from_plex` becomes From
  Plex, `to_plex` To Plex, `both` Both. A library that synced by
  default before (the first server's while `plex.watch_sync.user` is
  set) counts as Both, and one that did not (any other) as Off. A
  server whose libraries synced different ways keeps only what every
  one of them did, so nothing starts writing to Plex. This runs once.
  Someone who links later syncs Both ways until they choose, on every
  library not set to `sync = "off"`.
- Added, web and admin API: Libraries shows Movies, Shows and Music with
  their sources, and who each is shared with: everyone or some people,
  and which paired servers. A new source is shared with everyone and
  with every paired server unless the add says otherwise. Users and
  devices › Sharing lists each guest's sources. Federation grants are
  per source. Changing a source's sharing, removing a source and
  removing a Plex server need a recent sign-in.
- Added, web and admin API: Libraries › Plex servers is the one place
  path mapping is edited. Each server's token row can sign in with Plex
  (`plexServerTokenFromAccount`), which keeps the token Plex gives the
  account for that server, after a recent sign-in.
- Added, CLI: `source list|add|share|rename|move|exclude|remove`, and
  `plex servers|sign-in|sync-direction|remove`, the same operations as
  the web's Libraries and Plex servers pages.
- Added, server: a meta library is filtered by its sources
  (`ItemFilter.sources`), OR'd as genres are; its filter values list
  the sources to choose from. A source unknown or hidden from the person
  keeps nothing.
- Added, server: a meta library's page names the sources it left out
  because their server is down (`Items.unavailable_sources`), for "Kids
  (Cabin) is offline. Some items are missing." A walk with a source
  left out is kept only about 5 seconds, so a down server neither slows
  every page nor goes unnamed on the next.
- Added, server: Home, Federated and All on a meta library
  (`ItemFilter.scope`, with `federation` named too): this server's
  sources, the paired servers' libraries of its kind, or both. Paired
  servers' libraries stay their own rows in `Libraries`.
- Added, server: a show's type, Regular, Periodic or Anime, set by an
  admin per show (`showTypeSet`, CLI `show type`, the web's show page)
  and given on the show's `Item`. Each person's episode order for a
  show, Seasons or Absolute, is kept on the server (`EpisodeOrder`,
  `SetEpisodeOrder`). `ShowEpisodes` lists every episode with its
  absolute number, and the person's order, so a show's page needs one
  request. The numbers are Plex's own where it numbers them all, else
  counted across the regular seasons, specials left out.
- Added, SDK and FFI: `On<MetaLibraries>` (FFI:
  `SpoolSession.meta_libraries()`) with `episode_order`,
  `set_episode_order` and `show_episodes`; `ItemDetail.show_type`;
  `ItemsPage.unavailable_sources`; `FilterValues.sources`; and
  `item_filter_values_in(library, scope)`.
- Added, SDK and FFI: apps opt in to meta libraries with
  `ClientOptions::meta_libraries()` (FFI: `DeviceSpec.meta_libraries`,
  off by default). The SDK names every other feature it knows by
  default, as before (`default_features()`), so an app on the new SDK
  lists each library as it did until it opts in.

## 0.18.1 (2026-11-27)

- Added, SDK and FFI: `SignInOffer::takes_another_round()` (and
  `SpoolSignInOffer.takes_another_round()`): whether the TV still waits
  for a round from this phone, for "Try again". Apps no longer copy the
  SDK's rule (a server not signed in, and not turned down on the TV),
  which also missed a TV that had hung up. `finish()` during a round
  in flight now holds once that round ends, and an `approve` of only
  servers already signed in finishes rather than leaving the TV
  waiting two minutes.
- Fixed, server: an album's tracks came in the order its Plex or its
  paired server listed them, which could interleave the discs. `Item`
  now gives an album's children by disc, then track number, so every
  client plays disc 1 before disc 2. A track with no disc counts as disc
  1, one with no number goes last on its disc. The admin catalog's item
  page and child rows show the same order.

## 0.18.0 (2026-11-27)

- Changed, server and SDK: iroh 1.5 (noq 1.5). Its QUIC state machine,
  noq-proto 1.5.0, has the stream-assembler fix (noq#866) on crates.io,
  so the workspace no longer takes noq-proto from git. Apps using the SDK
  drop the `[patch.crates-io] noq-proto` line its README asked for.
- Fixed, server and SDK: SQLite 3.54 (libsqlite3-sys 0.40, through sqlx
  0.9.1 and rusqlite 0.43), which fixes RUSTSEC-2026-0459. The SDK now
  needs rusqlite 0.42 or later; the advisory is no longer ignored.
- Changed, SDK: bip39 3. Recovery phrases work the same as before.
- Fixed, SDK and FFI: signing a TV in with a phone said "Couldn't reach
  the TV" for a server whose session on the phone had ended (an admin
  reset the password, say). New `SignInFailure::SessionEnded` ("Sign in
  to it again"): `approve` gives `NotOffered(SessionEnded)` for it, and
  the other servers still sign the TV in. An app calling `offer` and
  `send` itself gets the same from `offer`'s error with
  `SignInFailure::of_offer(&error)`.
  On the wire, `FailureKind` has `session_ended`; an older peer reads
  it as unknown.
- BREAKING (SDK, FFI): `SignInOffer::servers()` lists a server whose
  session on the phone has ended, instead of leaving it out.
  `SignInChoice` is `{ server, profile }`, `profile` a `ChoiceProfile`:
  `Session(Session)`, or `SessionEnded(SavedProfile)` for "Sign in to
  <server> again"; `session()`, `session_ended()`, `username()` and
  `display_name()` read either. Such a choice is not tried. In the FFI,
  `SpoolSignInChoice.session()` is optional, with `session_ended()`,
  `username()` and `user_name()` beside it.
- Added, FFI: `SpoolClient.saved_profiles` tells, offline, whose session
  ended and how they sign in again. `SavedProfileName` has
  `session_ended`, `method` (`SignInMethod`), and for a portable
  profile `portable` and `portable_fingerprint` (as `PortableProfile`
  has them), for `sign_in_portable` with no password asked.

## 0.17.5 (2026-11-19)

- Fixed, server: a Matroska file whose `DURATION` tag passes 24 hours
  could not be read at all. The probe parsed the tag as a time of day.
  Dates in probes are read with jiff now, not chrono, which is
  unmaintained (RUSTSEC-2026-0543).
- Changed, web: the user panel at the foot of the sidebar (and the phone
  bar's avatar) opens My profile. Settings' sub-nav no longer lists My
  profile; it stays in the sidebar next to My playlists.
- Added, admin API and web: settings say how they differ from their
  defaults. `SettingEntry` has `default`, the built-in default from the
  server (none for a setting the server does without, and for a
  secret). Beside a changed value the web shows "Changed", "default 20
  GiB", and "Reset to default", which asks first and then calls
  `settingUnset`. A value the config file sets has no Reset: the file
  wins. Settings' head counts what changed and what waits for a
  restart, in all and by area ("Transcoding · 3 changed · 1 restart").
  Help text no longer types defaults. New `admin.settingsIndex`: each
  setting's `label`, `help`, `area` (`SettingArea`), the `anchor` of
  its field (`setting-network-port`) and whether it is `advanced`, for
  search; admins only.
- Added, admin API: `admin.settingsSchema`, the settings pages as data
  (`SettingsSchema`): each area's page (`slug`, `area`, `name`, `line`,
  `place`), its sections in order (`kind`: plain, advanced or
  sensitive), and each field: `key`, `label`, `help`, `anchor` (`None`
  on a setting's second place), `apply`, `widget` (`FieldWidget`),
  `unit`, `bounds` (`min`, `max`, in the units the setting keeps), the
  `options` of a choice, a list's `addLabel`, an env reference's
  `envExample`, a custom field's `custom`, a Sensitive setting's `risk`
  (what saving it does) and `recentSignIn`. Bounds are what `settingSet`
  takes. Admins only.
- Changed, web: settings are regrouped by area. A sub-nav replaces the
  tabs: an Overview with a card for each area and what changed or waits
  for a restart, then General, Network, Sign-in & apps, Plex,
  Transcoding, Media & storage, Subtitles, Monitoring and Experimental.
  Every setting has a field, the 19 with none before too, with its key,
  what it is set to against its default, and Reset. Settings few servers
  need are in a collapsed Advanced section per area; the global "Show
  advanced settings" switch is gone. The public address, trusted
  proxies, advertising a public address, insecure cookies, MCP, the
  media sandbox and federation are in a Sensitive block. Edits collect
  in one bar, "N unsaved · Discard · Save", which names what waits for a
  restart and asks before leaving the page, from any link or search
  hit (one to a field of the same area keeps the draft and goes at
  once); nothing saves on a click
  any more (the Server page's LAN discovery links to General). Federation's
  switch and limits are a Settings tab of the Federation page; path
  mapping is on the Libraries page; the sidebar's Plex item is gone. The
  old `/admin/settings/<tab>` addresses lead to their area.
- Changed, web: every settings page, the sub-nav and the Overview are
  drawn from the server's `settingsSchema`, so a server's settings are
  where that server says. A number is checked against the bounds the
  server takes before Save ("Sync every is at least 10 s."). A recent
  search hit for a setting, kept by the browser, is dropped once; the
  other recent hits stay.
- Changed, admin API: `experimental.federation` needs a recent sign-in
  to set or unset, as the Sensitive block's other settings do:
  `RECENT_SIGN_IN_REQUIRED` from an older session.
- Fixed, web: Ctrl K and a search hit's scroll to its field did nothing
  in a browser: they ran JavaScript through `eval`, which the server's
  Content-Security-Policy refuses. They are plain listeners now.
- Added, web: search and commands. Ctrl K (⌘K on a Mac), or the box at
  the top of every admin page, opens one search over settings (each with
  its value; Enter opens its tab, turns on advanced settings if needed,
  and marks the field), every library, people and their devices, paired
  servers, admin pages and actions. Chips and Tab filter by group;
  recent picks stay in the browser. New admin API, admins only:
  `adminActions` lists the actions the API has (add a source, invite,
  check media paths, restart, find subtitles), each with whether it asks
  first (`confirm`), needs a recent sign-in (`recentSignIn`) or an item
  (`needsItem`); restart's line counts the changes waiting for it.
  `catalogSearch(text, limit)` searches titles in every library at once,
  the same title first, with the library each hit is in (`CatalogHit`);
  a library whose Plex does not answer is left out.
- Added, SDK: `ServerEntry::last_used_at` (FFI `ServerEntry.last_used_at`),
  when a person last opened a profile on the server from this device,
  to the millisecond. `Client::activate_profile` sets it, and so does
  `open_profile`, which calls it. Nothing else moves it: no sign-in (a
  pairing's, a phone's or the person's own), no reconnect and no
  refresh. So an app can start on the server the person uses, where
  `last_connected_at`, which every connect moves, picked whichever
  server a pairing signed in to last. A server saved before reads as
  never used.
- Fixed, server: a settings change the next start would refuse is
  refused when it is made. The admins' share of the upload over 100%,
  a home or outside range that is not one, an unknown media sandbox
  mode, 0 subtitle syncs at once, or a relay key that is not one were
  saved, then the server would not start again.
- Fixed, SDK: a TV that said no to a held phone sign-in (or guest
  pairing) and then closed the code's screen at once could cut the
  phone off, which then read "the pairing was cut off: connection
  lost" instead of each server declined. Cancelling or dropping the
  code now stops it taking connections, but sees an answered hold
  through: the phone hears the no, and a confirm is carried out. A
  hold nobody answered still ends with the code.
- Fixed, SDK: with guests off, a guest's phone that scanned a TV's
  phone sign-in code failed the handshake ("peer doesn't support any
  known protocol"). The TV now takes `spoolframe/pair/1` while a
  `PhoneSignIn` lives, and refuses the guest `not_allowed`
  (`PairingError::NotAllowed`, FFI `PairingFailure.NotAllowed`) without
  making a key or spending the code, which still signs the TV in from a
  phone. `start_pairing` still refuses to start with guests off.
- Added, SDK: `HeldSignIn::ended()` and `HeldPairing::ended()` resolve
  once the hold is over without the app's answer, with why: a
  `HoldEnd` of `PhoneLeft`, `TimedOut` (no answer in 2 minutes) or
  `CodeEnded` (the code cancelled or dropped). A confirm page can close
  itself on it. They never resolve once the app confirmed or rejected.
  FFI: `SpoolHeldSignIn.ended()` and `SpoolHeldPairing.ended()`, async,
  giving a `HoldEnd` enum.
- Changed, SDK: `Client::await_device_sign_in` asks a round again on
  each new connection, as the same operation, for up to `ROUND_RETRY`
  (a minute), not just once. An approval whose answer was lost to a cut
  connection is replayed by the server and still brings its one
  session. A TV redeeming a phone's offer does the same, within its
  minute per server.
- Changed, protocol and SDK: a guest pairing turned down on the device
  reaches the phone as refusal `rejected` (`PairingError::Rejected`, FFI
  `PairingFailure.Rejected`), not `not_allowed`, which still means guests
  are off. A phone before it ends the pairing as aborted. A refusal a
  phone does not know reads as `failed`.
- Changed, protocol and SDK: each server that did not sign a TV in says
  why, typed. `SignInFailure` is one of `RateLimited` (too many at once
  or waiting there), `RecentSignInRequired`, `NotAllowed` (a guest, or a
  role), `FeatureOff`, `Unreachable`, `Refused(message)`, `Declined` (on
  the TV) and `Expired`. `SignInFailure::of(&SdkError)` reads it from an
  error. `SignInOfferOutcome` is now `SignedIn`, `NotOffered(SignInFailure)`
  or `Failed(SignInFailure)`, and a TV's decline is
  `Failed(SignInFailure::Declined)`. On the wire, a `failed` offer
  outcome carries `kind`; an older TV's reads as `Refused` with its
  words. FFI: a `SignInFailure` enum. `SignInOfferOutcome.NotOffered`
  and `Failed` each carry `reason` and `message`, and `Declined` is
  gone. `ServerFailure` gains `reason`, for a TV's failures and
  `sign_in_paired`'s alike.
- Added, protocol and SDK: a phone retries the servers that did not
  sign the TV in, with no new scan. After the first `done`, the TV
  keeps the connection and takes further `offers` rounds, each answered
  by its own `done`, until the phone hangs up, declines or is silent for
  2 minutes. The person at the TV confirms only the first round. On the
  phone, `SignInOffer::approve` or `offer`/`send` work again on the same
  offer while one result was not signed in. `SignInOffer::finish()`
  (FFI `SpoolSignInOffer.finish()`) tells the TV there is no more.
  On the TV, `HeldSignIn::confirm` gives the first round (called again,
  the sign-in as it stands); later rounds come through
  `PhoneSignIn::server_sign_ins()`, whose `total()` counts each profile
  once and whose `next()` ends once the phone is done. A retried
  profile's result replaces its earlier one, and `next()` gives it again
  as an update. The phone never offers again a profile the TV already
  signed in to: `approve` and `offer` skip it, and it reads `SignedIn`. A profile is its server
  and its account, by the offer's new optional `username` (the login),
  so two accounts sharing a display name are two; from a phone that
  sends none, the TV goes by the display name. The rounds outlive the
  `PhoneSignIn`: the app may drop it, or show a new code, once the
  person at the TV confirmed.
- Added, protocol and SDK: the TV is told the phone's name. A phone's
  `hello` on `spoolframe/signin/1` carries `name`, and on
  `spoolframe/pair/1` `phone_name`: the phone's device name, optional,
  and left out by an older phone. `HeldSignIn::phone_name()` gives it
  for "Andrey's iPhone wants to sign this TV in". For a guest,
  `Connected::phone_name`, `Paired::phone_name` and
  `HeldPairing::phone_name()` give it. FFI: `SpoolHeldSignIn.phone_name()`,
  `SpoolHeldPairing.phone_name()`, and `phone_name` on the `Connected`
  and `Paired` records.
- Added, protocol, server and SDK: `Platform::AndroidTv` (wire
  `android_tv`), for the Android app on Android TV and Google TV. Device
  and session lists call it "Android TV app", and the web's approve page
  calls it "the TV". Like tvOS, it starts playback at Original quality
  when the user picked none (`PlaybackQuality::default_for`,
  `Session::default_quality`), and has no downloads. An older server or
  app reads `android_tv` as `unknown` ("App"), as for any newer
  platform. `Platform::is_tv()` says tvOS or Android TV. FFI: the
  `Platform` enum gains `AndroidTv`.
- Added, protocol, server and SDK: redeeming a guest invite as an
  identity that already has access says so. `logged_in` carries
  `already_granted: true` when the identity was granted before or is
  tied to an account here, and in both cases the invite keeps its use.
  The key is left out when false, and an older server's reply reads as
  false. `Client::redeem_invite_portable` now gives a
  `PortableInviteRedeemed { session, already_granted }`, not a bare
  `Session`. FFI: `SpoolClient.redeem_invite_portable` gives a
  `PortableInviteRedeemed` record.
- Added, SDK: a phone pairing a guest's device chooses which servers to
  hand it. `PairingOffer::servers()` lists the candidates (each server
  the phone verified and signs in to as the identity, at most 16), and
  `authorize_with(label, chosen)` hands only the endpoint ids in
  `chosen`, refusing one not listed before anything is sent.
  `authorize(label)` still hands them all. FFI:
  `SpoolPairingOffer.servers()` and `authorize_with(label, chosen)`.
- Added, SDK: `Client::look_up_server` says why it got no answer, so an
  app tells "Can't find <address>" from "No answer".
  `SdkError::ServerLookupFailed { address, reason }` (FFI
  `SpoolError.ServerLookupFailed`) replaces `Unreachable` and `TimedOut`
  for a lookup, with `reason` a `LookupFailure`: `NameNotFound` (the
  resolver says the name does not exist), `NoAnswer` (no DNS answer now,
  refused, unreachable, or a 5xx),
  `TimedOut`, or `Tls` (a certificate or handshake failure). Each is
  read from the failure's causes, not its text: the lookup resolves
  names itself to tell a missing name apart. An answer that is not a
  Spoolframe server's is still `NotASpoolframeServer`. `NoAnswer` and
  `TimedOut` are `ErrorKind::Transport`, as `Unreachable` and
  `TimedOut` were; `NameNotFound` and `Tls` are `Refused`.
- Added, protocol and server: feature `spoolframe:phone-sign-in`, so a
  signed-in phone signs a TV in to its servers, including ones the TV
  never discovered. `offer_device_sign_in { device, device_name,
  platform, remember }` makes a device sign-in for the TV's key,
  answered `device_sign_in_offered { request, expires_in_ms }`; the TV
  redeems it with the `await_device_sign_in` it already sends, and only
  that TV can. No session is made until it does; one not redeemed in 5
  minutes ends with nothing made, and one whose offering session was
  signed out meanwhile is refused. The checks are
  `approve_device_sign_in`'s: a local account's session (a portable
  identity's tied one included), a recent sign-in, not the phone itself;
  one user has at most 16 offers pending, and one TV at most 8. Offers
  are counted apart from a TV's own codes, so unredeemed ones never keep
  it from beginning its own sign-in.
  The phone and the TV talk directly on a new ALPN,
  `spoolframe/signin/1`, with the pairing QR link. See PROTOCOL.md's
  Signing in with a phone.
- Added, SDK: "Sign in with phone". On the TV,
  `Client::start_phone_sign_in(name, relay)` gives a `PhoneSignIn` to
  show and `wait()` on: `PhoneSignInOutcome::SignedIn(PairedSignIn {
  sessions, failed })`, or `::Paired(Paired)` when a guest's phone
  paired its own identity with the same code (Allow guests on). Signing
  in to an account works with guests off. The code names the TV's relay
  only when `relay` is true. On the phone,
  `Client::scan_phone_sign_in(link)` gives a `SignInOffer`: the TV's
  name, `servers()` to tick (`SignInChoice`), and `approve(&chosen,
  remember)`, or `offer` and `send` to run "Confirm it's you" for a
  server first, or `decline()`. Each server's result is a
  `SignInOfferResult`. Also `On<PhoneSignIn>::offer_device_sign_in`.
  The TV saves each server pinned, not verified, as a pairing's.
- Fixed, SDK: forgetting a guest also signs it out of every server it
  was signed in to on this device. It is now `Client::forget_guest(id)`
  (`Portable::forget_guest` is gone; FFI `SpoolPortable.forget_guest` is
  unchanged). Its sessions are
  ended on the servers (each given a few seconds) and dropped here
  whether or not a server answers, with their profiles and the profile
  opened last if it was one of them. Before, the guest stayed on "Who's
  watching", survived a restart and still opened a server's Home. The
  servers stay saved.
- Changed, SDK: the TV confirms before it keeps anything a phone hands
  it. `Pairing::wait()` gives a `HeldPairing` (identity, name,
  fingerprint, the servers handed) instead of `Paired`; its `confirm()`
  installs the credential, saves the servers and gives `Paired`, and
  `reject()` installs nothing and tells the phone `NotAllowed`.
  `PhoneSignIn::wait()` gives `HeldPhoneSignIn`: `SignIn(HeldSignIn)`,
  whose `offers()` say who signs the TV in and where, and whose
  `confirm()` gives `PairedSignIn`, or `Guest(HeldPairing)`. A held
  value dropped undecided, or left 2 minutes, is a rejection, and the
  code ends with `PairingError::Rejected`. A phone that hangs up while
  its offers or pairing are held is not: the code ends with
  `PairingError::Aborted("the phone left")`. The phone's `authorize` now
  waits 2 minutes and 10 seconds for the TV's answer, and
  `SignInOffer::send` 3 minutes and 10 seconds; a sign-in turned down on
  the TV is `SignInOfferOutcome::Declined` for each server (protocol:
  offer outcome `declined`). FFI: `SpoolHeldPairing`, `SpoolHeldSignIn`
  and `HeldPhoneSignIn`, and `PairingFailure.Rejected`;
  `SpoolHeldSignIn.confirm()` gives a `PairedSignIn`, the record
  `sign_in_paired` gives.
- Added, SDK: each server's sign-in as it finishes, for "Signed in to 2
  of 3". `Client::sign_in_paired_progress(identity, servers)` signs in to
  all at once and gives a `ServerSignIns`: `total()` and `next()`, a
  `ServerSignIn { server, result }` each, `None` at the end.
  `sign_in_paired` is unchanged. A TV a phone signs in has the same,
  `PhoneSignIn::server_sign_ins()`, whose total is known once the phone's
  offers come. FFI: `SpoolClient.sign_in_paired_progress` and
  `SpoolPhoneSignIn.server_sign_ins()` give a `ServerSignInWatch` with
  async `total()` and `next()`, a `ServerSignIn` enum (`SignedIn {
  server, session }` or `Failed { failure }`).
- Added, SDK: `SavedProfile::admin` and `WatchingProfile::admin` (FFI
  `SavedProfileName.admin`, `WatchingProfile.admin`) say the profile's
  user is the server's admin, for an "Admin" label on "Who's watching"
  and "Turn on with <admin>'s PIN" with no admin signed in. Kept with the
  saved session at sign-in and again each time the device asks the
  server who the user is (`Client::profiles`, `Session::whoami`), so it
  holds offline. A profile saved before this reads as not an admin until
  then.
- Added, protocol and SDK: a guest's phone sends the identity's name in
  the pairing hello (`PhoneFrame::Hello.name`, optional, at most 32
  characters), so the TV shows "Check this matches Steve's phone" at
  `Pairing::connected()`, before the guest answers. `Connected.name` and
  `Paired.name` (FFI too) are `None` from a phone before this, and for a
  pairing through a server's relay code. A TV before this ignores the
  field.
- Added, FFI: `SpoolClient.start_phone_sign_in(name, relay)`
  (`SpoolPhoneSignIn`) and `SpoolClient.scan_phone_sign_in(link)`
  (`SpoolSignInOffer`, `SpoolSignInChoice`, `SignInOfferResult`).
- Added, protocol and server: Home's "Recently played" is one row of
  every kind, and each user picks how each kind shows in it. Feature
  `spoolframe:recently-played-row` brings `recently_played_row { limit
  }`, answered with cards newest first, each once (`RecentCard`:
  `movie`, `show`, `season`, `episode`, `album`, `playlist` or
  `track`), and `recently_played_preferences` and
  `set_recently_played_preferences`, with three fields: `music` is
  `sources` (the default), `tracks`, `albums` or `hidden`; `shows` is
  `show`, `season`, `episode` (the default) or `hidden`; `movies` is
  `movie` (the default) or `hidden`. A hidden kind leaves the row, and
  with all three hidden the answer is empty and the app shows no row.
  The setting changes only what the row shows: every play is still
  recorded and counted. See PROTOCOL.md's The recently played row.
- Added, protocol and server: by source, a music play from a playlist
  shows the playlist, one from an album the album, and a track queued by
  hand the track. `start_playback` and each offline play take an
  optional `source` (`PlaySource`: `album { id }`, `playlist { id }` or
  `queued`), kept with the play; it needs no feature. A play from a
  playlist the user no longer sees shows its album, and so does a play
  with no source, every play from before this. The web profile page's
  Playback card has the setting.
- Added, SDK: `PlaybackOptions::source`, `PlaylistCursor::source()`,
  `PlayQueue::current_source()` and `set_context_playlist`, and
  `Downloads::record_play_from`, so each way a track starts says where.
  `On<RecentlyPlayedRow>` has `recently_played_row(limit)`,
  `recently_played_preferences()` and
  `set_recently_played_preferences(preferences)`; setting them clears
  Home from the catalog cache. `recently_played` and
  `recently_played_albums` are unchanged. FFI: an optional `source` on
  `play`, `open_playback` and `record_offline_play`, and
  `SpoolSession.recently_played_row()` (`RecentlyPlayedRowApi`).
- Added, protocol and server: feature `spoolframe:rating-sources`, so
  an app can say whose a rating is and show its logo. `merge` gains
  `rating_source` and `audience_rating_source` (`RatingSource {
  provider, state, image }`): `provider` is `rotten_tomatoes`, `imdb`,
  `tmdb` or `unknown`; `state` is Rotten Tomatoes' `fresh`,
  `certified_fresh`, `rotten`, `upright` or `spilled`; `image` is
  Plex's own name for it (`ratingImage`, `audienceRatingImage`), which
  the server read and dropped before. Sent only to a client that named
  the feature, wherever items are listed; a paired server's items carry
  what that server sent. See PROTOCOL.md's Rating sources.
- Added, SDK and FFI: `RatingSource`, `RatingProvider`, `RatingState`
  and `RatingScale`, re-exported. `RatingSource::display(tenths)` gives
  "92%" for Rotten Tomatoes and "7.9" for IMDb or TMDB; Swift and
  Kotlin call it as `ratingDisplay(tenths:)`, with `ratingScale()`.

## 0.17.4 (2026-11-15)

- Security, SDK: an app now resolves rusqlite 0.43 and libsqlite3-sys
  0.40, which fixes RUSTSEC-2026-0459 (CVE-2026-119375, SQLite before
  3.54.0). The SDK asks for rusqlite `>=0.39, <0.44` instead of 0.39, so
  an app's build, with no sqlx in it, takes the newest. cargo deny and
  osv-scanner in an app's CI pass again. No API changed: the SDK uses
  only what both ends share, and CI tests it against the newest
  (`scripts/sdk-newest-sqlite.sh`). The server's own build still carries
  libsqlite3-sys 0.37, as sqlx 0.9 caps it below 0.38; it moves once sqlx
  lifts that cap.

## 0.17.3 (2026-11-15)

- Added, protocol: feature `spoolframe:diagnostics`, so an app sends its
  playback log to its server from Settings › About › "Send diagnostics".
  `send_diagnostics` carries the device model, OS and app name and
  version, the log and an optional note, and answers the report's id.
  The log is at most 960 KiB, as a request is one frame of 1 MiB; a
  report over a limit is refused whole, never cut. One a minute from a
  session; each device's newest 20 are kept, for 30 days. See
  PROTOCOL.md's Sending diagnostics.
- Added, SDK: `On<Diagnostics>::send_diagnostics(&DiagnosticsReport)`
  (FFI `SpoolSession::diagnostics()`, `DiagnosticsApi::send(report)`,
  and `diagnostics_log_limit()`).
- Added, web UI and admin API: Server › Diagnostics lists the reports,
  and a report's page shows its log, with Download as .txt and Delete.
  `admin.diagnosticsList`, `admin.diagnostics` and
  `admin.diagnosticsDelete`; `NO_SUCH_REPORT` (-32040).
- Changed, server: Podman's and CNI's bridges (`podman*`, `cni*`) are
  virtual interfaces too, with Docker's and libvirt's: their addresses
  are no longer told to devices or published in
  `/.well-known/spoolframe` unless `network.announce.interfaces` names
  them. A device no longer waits out 10.88.0.1 before the next address.
- Security, server: rmcp, the MCP server library, goes from 3.5.0 to
  3.10.0, which fixes RUSTSEC-2026-0457, RUSTSEC-2026-0461 and
  RUSTSEC-2026-0462.
- Changed, server: the admin API (jsonrpsee 0.26) drops a connection's
  pending calls when it closes, and closes a connection that sends no
  request in its first 30 seconds. The admin CLI now asks for the
  password before it connects, so a slow prompt no longer costs the
  connection.
- Added, SDK: every playlist a profile sees is kept for offline with its
  tracks and cover, by the SDK itself while signed in, so
  `Downloads::offline_music` lists them all, not only those downloaded.
  `OfflinePlaylist` gains `summary`, `downloaded`, `total` (`None` until
  its entries are read here once, so never read is not empty), `on_device`,
  `entries` (`OfflinePlaylistEntry { item, on_device: TrackOnDevice,
  liked, track }`, `TrackOnDevice` `Downloaded`, `Kept` or `Absent`) and
  `cover`. Hearts are kept as they are learned, so `OfflineTrack::liked`
  is known for any track read online. `Client::search_offline_playlists`
  (FFI `SpoolClient::search_offline_playlists`) finds them by name.
  Every entry is kept, however long the playlist; `entries` holds the
  first 1,000 and `Downloads::offline_playlist_entries` (FFI
  `SpoolClient::offline_playlist_entries`) pages them all. Kept, with the
  offline search index, in an SQLite database per server and profile
  (`offline.sqlite3`); forgetting a server or profile deletes it.
- Added, SDK: `Client::search_offline(server, user_id, request)` (FFI
  `SpoolClient::search_offline(server, user_id, query, limit, scope,
  kind)`), search with no server over what the profile holds on this
  device: downloaded films and episodes, their shows, and the music kept
  here. The same `SearchResults` as `Session::search`, ranked by the
  server's rules, now shared in `spoolframe_protocol::search_rank`. Words
  match the start of words in the title (or show, album, artist), with
  case, accents and punctuation folded. People and playlists are not
  searched offline.
- Added, server: `GET /.well-known/spoolframe` on the web UI's
  `admin.public_url`, what an invite link says of the server with no
  code: its key, name, relays, lookup and public addresses, so a device
  adds it by its address alone. 404 without `public_url` or with
  `network.publish_lookup = false` (on by default).
  `network.publish_lookup_private` (off by default) lists the home and
  VPN networks' addresses too, never loopback. Both are on the web UI's
  remote access page and in the NixOS module (`publishLookup`,
  `publishLookupPrivate`). See PROTOCOL.md's Adding a server by its
  address.
- Added, SDK: `Client::set_relays(bool)` and `Client::relays()` (FFI
  `SpoolClient::set_relays`, `relays`): the device's "Use relays" switch,
  changed while running. Every saved server with no choice of its own
  follows it at once, as `set_server_relays` does for one: its open
  connection closes and the next request dials again, and
  `Reachability::relays_effective` says so. A server with a choice keeps
  it. It was read only at open, so "Try through a relay" and Settings ›
  Connection needed a restart. The SDK does not save it: the app keeps it
  and passes it as `ClientOptions::relays` (FFI `DeviceSpec.relays`).
- Added, protocol and server: every item but a season carries what an
  app that merges several servers' libraries sorts and matches by, in
  `merge` (`MergeFacts`; `Item::merge()`): `added_at` (Unix seconds, as
  the `added` sort), `rating_tenths` and `audience_rating_tenths` (0 to
  100, as the `rating` and `audience_rating` sorts), `size` (bytes, the
  first file, as the `size` sort) and `external_ids` (`plex://…`,
  `imdb://…`, `tmdb://…`, `tvdb://…`, `mbid://…`). Each is left out when
  the catalog has none, and `merge` when it has none of them. Library pages, sorted pages and Home's recently
  added now ask Plex for its agents' ids (`includeGuids`). A paired
  server's film, show or artist carries the added date, ratings and
  size it sent; its other items only the ids. No feature to name: older
  clients ignore the fields. See PROTOCOL.md's Merging libraries.
  `ItemsPage::total` was always the count the filter keeps; its doc now
  says so.
- Changed, server and SDK: in a search's `all` scope, a show that is the
  top match no longer hides its own episodes: they are listed in the
  episodes group. Only a show listed in the shows group hides them
  (`hidden`). A group with no items is no longer returned; a "See all"
  still returns its own. Searching "black" offline found Black Sails as
  the top match and an episodes group with no items, its one downloaded
  episode hidden under a show listed nowhere.
- Added, SDK: `Client::look_up_server(address)` (FFI `look_up_server`),
  answering `ServerLookup { endpoint_id, name, fingerprint, addrs,
  relays, lookup }` over HTTPS only; then `connect` and `pin` as usual,
  and pinning keeps the document's hints and relays choice as saving an
  invite's server does. New errors `NotHttps`, `NotASpoolframeServer`
  and `MalformedServerDocument`. The FFI's `IdentityChanged` carries
  `saved_fingerprint` and `now_fingerprint` (the SDK's
  `SdkError::fingerprints()`), and a lookup at an address a saved server
  was found at that names another key says it too.
  `Client::set_server_addresses(endpoint_id, addrs)` (FFI with strings)
  keeps the user's own addresses for a saved server, dialled beside what
  it tells; `ServerEntry::user_addrs` lists them.
- Fixed, SDK: on Apple, tracks are kept from listening again. Music
  plays there as an HLS remux through the SDK's HLS bridge, whose
  segment reads never reached the track's keeper, so nothing was kept
  ("Kept from listening · Zero kB"). The bridge's segments now go to the
  keeper of their own playback: the init segment and every media segment,
  in order, from one encode, are kept as the track's file, a fragmented
  MP4 that plays from disk. A play that skips a segment, or stops
  part-way, keeps nothing, as before.
- Fixed, server: a file whose TrueHD track ffprobe 8.1 reports with no
  sample format (common in Blu-ray remuxes) is read again. The whole file
  was "could not be read": no download, no play.
- Fixed, SDK: Retry on a download (or audio add-on) whose server copy
  expired or failed now prepares it again, rather than failing at once.
  So does Resume on a download paused while its server copy expired:
  it no longer goes straight to Failed. A failure the server reports
  with no Resume or Retry behind it still ends the download, as before.
- Added, protocol: feature `spoolframe:download-addons`, so an iOS app
  adds subtitles and audio tracks to a download without fetching the film
  again. `download_addon_options` lists what may be added and why a track
  may not; `read_track_subtitle` reads any subtitle as WebVTT outside a
  playback; `prepare_audio_addon` prepares one audio track as a file of
  its own, a download like any other. AVFoundation merges an audio-only
  M4A into the film, but shows no cues of a merged `mov_text` track, so
  the app draws WebVTT itself. See PROTOCOL.md's Download add-ons.
- Added, server: download add-ons for its own films and episodes, on the
  platforms that have downloads; a paired server's item is `unsupported`.
  A subtitle is converted, read as it is served (synced or offset), or
  read from pictures, as for a playback. An audio track is copied into an
  M4A (Apple) or a Matroska audio file (Linux) when the device plays its
  codec, else converted by the same copy a film's download uses. The M4A
  keeps the film's timestamps, as the film's MP4 does (`-copyts`): a film
  that starts at 10 s has an MP4 whose tracks begin at 10 s after an empty
  edit. So on an Apple device the WebVTT cues are moved by the film's
  start, ffprobe's `start_time`, to land on that timeline.
- Added, SDK: `On<DownloadAddons>` (`session.feature::<DownloadAddons>()`)
  with `download_addon_options`, `read_track_subtitle` (the whole WebVTT,
  waiting while pictures are read) and `add_tracks`;
  `Downloads::add_tracks(key, &on, audio, subtitles)` fetches each
  subtitle as WebVTT in the call, and queues each audio track for the
  download manager, which moves it as it moves a film: prepared on the
  server, read from the bytes kept (each read saved, so a cut or a
  restart goes on from there, which hotel and phone networks need for a
  200 to 600 MB track), checked by its SHA-256, then let go of on the
  server. Calling it again for a failed or paused track retries it from
  what arrived. Pausing, resuming and deleting the download do the same to
  its add-ons, and the files live in its own `addons/`, so deleting it
  deletes them. `LocalDownload::addons` lists them (`DownloadAddon` with
  `received` and `size`, `AddonKind`, `AddonFormat`, and `AddonState`:
  `Preparing`, `Transferring`, `Paused`, `Ready`, `Failed` with a cause),
  and `DownloadEvent::Changed` tells each move. A manifest from before
  reads with none; its version is unchanged.
  `LocalDownload::tracks_with_addons` lists the file's tracks and the
  add-ons here as one list (`DownloadTrack`): of each kind, the file's in
  its order, then the add-ons in the order added; each `place` is the
  index into the item's `tracks`.
- Added, FFI: `SpoolSession.download_addons()` gives a `DownloadAddonsApi`
  (`options`, `read_track_subtitle`, `add_tracks`), `None` when the
  feature is off; `download_tracks_with_addons(download)`.
- Server: a play started just after a reconnect no longer stays counted
  off the LAN (#4). While the device's old connection lingers, iroh
  selects none of the new one's paths, so the play was admitted as WAN,
  held to the per-stream cap and a share of the budget, and its `wan` said
  so. Once the path turns out to be the LAN, the playback lets go of its
  WAN place; when a budget or cap held it, it is told it has no share
  (`PlaybackShare` with no `max_bitrate`), and the device's re-plan is a
  LAN one with `wan: false`. No wire change.
- Server: `network.congestion_control` defaults to `"bbr"`, not `"cubic"`
  (#3). The `lost_pct` the link log showed while a buffer filled was real
  loss, not the reading: on a LAN path of a few ms, cubic grew a window of
  1 to 2 MB and sent it in bursts at line rate, which the Wi-Fi access
  point dropped. To a Google TV on Wi-Fi, the same film lost 16% of its
  packets (median of 10 s intervals) under cubic and 0.5% under BBR; the
  TV's kernel and the server's NIC dropped none. A server that set
  `"cubic"`, in its file or by saving the web UI's Remote access page,
  keeps it. Applies after a restart.
- Server: a capped encode's HLS `BANDWIDTH` is 1.5 times its cap, not
  twice (#2). The peak is a bound AVPlayer holds every segment to, made of
  the cap plus the encoder's buffer over the 2 s first segment; the
  buffer (`-bufsize`) is now one second of the cap, not two. Measured at a
  cap of 7.36 Mbit/s on a 1080p film, the worst 2 s held 1.19 times the
  cap on hevc_vaapi and 1.43 on libx264 with the old buffer, and 1.17 and
  1.18 with the new one, so the old declaration was half again over what
  any encode reached. libx264 averages a little under the cap with the
  smaller buffer (0.86 against 0.96 of it); VA-API stays at it.
- Server: an HEVC encode on AMD graphics no longer crawls on a film with
  closed captions. hevc_vaapi wrote the source's CEA-608 captions (A/53)
  into every frame, and Mesa's radeonsi spends about 15 ms of CPU a frame
  parsing them: a 4K WEB-DL with captions encoded at 1.6 fps, and a
  change to 8 Mbps on Android TV took 80 to 95 s to its first picture
  against 3 s for a direct play. hevc_vaapi now writes only the HDR SEI
  (`-sei hdr`); 3 s of the same film encode in 0.5 s instead of 44 s.
  Nothing is lost: HLS variants already say `CLOSED-CAPTIONS=NONE`.
- Server: an MP4 download has exactly one default audio track, so iPhone
  and iPad offer all its subtitles. A Matroska source often marks every
  audio track default; copied as they were, ffmpeg's MP4 muxer put each
  track in an alternate group of its own, and AVFoundation then offered
  only the first subtitle (and the first audio). The default is the first
  picked track the file marks default, else the first picked. Downloads
  made before stay as they are.
- Server: a download's preferred subtitles include the device's language
  when the viewer set no subtitle languages. They followed the audio
  languages alone, so an anime in Japanese on an English iPad ticked no
  subtitle, and the iOS app's season downloads, which start each episode
  with the preferred tracks, carried none.

## 0.17.2 (2026-11-01)

- SDK: a play can say what sound it may carry, in place of the device's
  capabilities, for a Passthrough setting. `PlaybackOptions::audio` takes a
  new `PlaybackAudio`: `codecs`, which replaces the device's list, and
  `max_channels`, which replaces its limit, or keeps it when `None`. A file
  whose audio is not listed is converted, a codec added is copied. It holds
  through re-plans and restarts, on every way of opening, and combines with
  `delivery`. An empty list means no codec, so a file with sound is
  `CannotPlay`. No wire or server change: it goes in
  `StartPlayback.capabilities`.
- FFI: `open_playback` and `play` take that as `audio`, a new `AudioOutput`
  record, left out by default: existing calls are unchanged.
- Server: the `playback planned again for its quality` log line has a
  `delivery` field, as `playback started` has, so a re-plan's delivery can
  be read from the log.
- Server: a large playlist opens fast. All of 15,929 tracks took 3 to 12 s
  after a minute away and now takes under 0.1 s: reads never wait for the
  music libraries to be listed once a list exists, that list is made at
  start and on a catalog change, and a page asks Plex once, not once per
  entry. A stored playlist of 15,000 tracks went from over a minute to
  under 0.3 s. A read past a list's minute gets that list while the next
  is made, so a new album shows on the read after. Over 200 entries,
  `playable` counts a track's file only once its page is read, as All's
  does. No wire change.
- Server: the packaged ffmpeg takes four of Jellyfin's patches. `hevc_vaapi`
  on AMD writes a true header into live Matroska. libplacebo's SDR tone map
  no longer carries HDR10 metadata. A burned-in picture cue shows on its
  first frame, and a 4K film with TrueHD uses about 60% of the memory; the
  graph's own limit of one canvas each 40 ms is gone, so a stock ffmpeg has
  none. `tonemap_vaapi` takes HDR10 with no mastering data, which has not
  been run: no Intel GPU to hand.
- Server: a seek into a burned-in picture subtitle shows the cue on the
  first frame. A cue that began before the keyframe at the seek used to be
  lost until the next one. The film is now read from the cue's start, up to
  15 s back, and frames up to the target are dropped. The look for the cue
  waits 2 s at most, and if it fails the seek goes on without it.
- Server: a device that opens its sign-in code again gets a new code in
  place of the old one. Each visit used to leave a code waiting for 5
  minutes, and the fourth was refused as too many tries, though nothing
  had been tried. A device waiting on a replaced code is told it expired.
- Server: `zstd` is 0.13.4 and `zstd-safe` 7.4.0, the backports `foyer`
  0.22.6 accepts. `zstd-sys` stays at 2.1.2.
- Server: the packaged ffmpeg has Intel's Quick Sync on x86: `h264_qsv`,
  `hevc_qsv` and `av1_qsv`, through libvpl. The full and slim images carry
  Intel's runtime for it (Tiger Lake and later), 14 MiB more; the NVIDIA
  image grows 1.3 MiB. Detection tries Quick Sync on Intel cards only,
  after VA-API, so a machine with no Intel GPU finds the same encoders as
  before. On NixOS, add `pkgs.vpl-gpu-rt` to
  `hardware.graphics.extraPackages`. Quick Sync has not been run on Intel
  hardware: no Intel GPU to hand.

## 0.17.1 (2026-11-01)

- Server: `PlaybackStarted` and `PlaybackChanged` carry `wan`, whether the
  server counts the device off its LAN, so an app can show it. The device
  can't work that out: a WireGuard peer listed in `network.wan_prefixes`
  has a private address, and the overlay said LAN. Through a paired
  server, the verdict is that server's, of the device's link to it, not
  the origin's. An older server sends no `wan`, an older app ignores it.
- SDK: `Playback.wan` and `PlaybackChange.wan`,
  `Option<bool>`, kept current on `ManagedPlayback` across re-plans,
  a re-plan to the same plan too. `None` is an older server.
  `ConnectionPath` is unchanged, and its docs now say that `Lan` is a
  private address as this device sees it, not the server's verdict.
- FFI: `SpoolPlayback.wan()` is that verdict, for a diagnostics overlay.
- SDK and FFI: a play can say how it is converted, whichever way
  `Device::capabilities` lists first. `PlaybackOptions::delivery` takes a
  new `ConversionDelivery` (`Hls` or `Progressive`), and the FFI's
  `open_playback` and `play` take it as `delivery`, left out by default,
  for a Settings toggle that applies from the next play. It holds through
  the playback's re-plans and restarts. A file the device plays is still
  played as it is. No wire change.

## 0.17.0 (2026-10-31)

The client crates' Rust API breaks (BREAKING below); the wire does not,
so 0.16 apps keep working with this server, and apps on these crates
with a 0.16 server.

- Server: passkeys moved to webauthn-rs 0.6.2, which verifies with RustCrypto,
  so the server no longer links OpenSSL and a build needs none. Stored
  passkeys keep working as they are. New passkeys may also be ES384.
- Server: after a seek on a progressive encode with copied audio, the
  sound starts with the picture, as on HLS. It came up to a source GOP
  early, and an Android TV held a frozen first frame for 3 s under it.
- Server: a conversion seeked or resumed at an item's end starts up to
  5 s before it (a tenth of a short item), so the viewer gets the last
  seconds and then the end, where a GPU encode failed with no frame to
  encode. A run past the last frame all the same (no known length) runs
  once more decoding in software, then ends as the stream's end. It no
  longer marks the file as CPU-decoded or tries other encoders.
- SDK: `PlayerSession::for_session(session)` opens each item with
  `Session::open_any_playback`, so a paired server's item plays by its
  route, `ManagedPlayback::route` and `proxied` say which, and its
  progress goes to the user's own server by the `fed:` id.
  `PlayerSession::new(backend)` stays, and has no routes.
  `Session::open_playback_next` now opens as `open_any_playback` does.
  `ManagedPlayback::open_next` on a session's playback does the same: on
  a paired server's item it took the route from the item playing, whose
  reads then failed, and reported the next item by the first's id.
  `PlaybackBackend::next_session` has a default, so a backend of an app's
  own changes nothing.
- SDK: a progressive reader that a seek replaced says so at DEBUG, not
  WARN, where every seek logged a failed read. Real failures stay WARN.
- FFI: `SpoolPlayback.seek(target)` seeks a progressive conversion, which
  had no way to through the FFI: the server encodes again from `target`,
  and the answer is the new plan to rebuild from, read from offset 0. For
  a direct play or HLS it is `None`, nothing sent, and the player seeks,
  so a seek, a skip or an undo is one call on any plan. Seeks within
  250 ms gather into one, the others `Cancelled`. A read in flight is
  `Replanned`. `SpoolError.PlaybackRestarted` no longer reaches a read
  whose encode the server replaced just before the player moved: that is
  `Replanned` too. SDK and FFI: a read before what a progressive reader
  keeps is `ReadBehind { offset, kept_from }`, not `Protocol`.
- FFI: `SpoolMarkers`, so Android and Apple get skip markers and undo, as
  the Rust controllers have them. `SpoolPlayback.follow_markers` makes one
  for a playback, `SpoolMarkers.new` for a file on the device. The app
  feeds it the player's positions (`on_position`) and gets `MarkerAction`s:
  a `MarkerOffer` to show, an intro skipped by itself, Up next. `skip`
  gives a pressed button's target; `undoable`, `undo_skip` and
  `undo_window` undo an intro skipped by itself, `undo_skip` with the place
  to seek back to. The app seeks its own player. SDK: `SeekGate` and
  `ManagedPlayback::gated` are public, for a tracker outside the SDK.
- SDK: `Session::follow_playing` (`PlaylistCursor::playing`) follows a
  playlist from an entry already playing, a restored queue or an entry
  from `play_playlist`, and sends nothing. `follow_playlist` plays its first
  entry, which moved the server's place and dealt a new shuffle round.
- Experimental `smart-crop` (`experimental.smart_crop`, off by default,
  applies after a restart): the server finds the faces in each backdrop
  with YuNet, on the CPU, once per image, and an app that names the
  feature is told where they are in the artwork reply. New images are
  scanned as they are first shown and the rest two a second, never in a
  request, and a paired server's when first shown here. The SDK's
  `backdrop_crop` places a wide hero's crop from them, the same in every
  app, and `Session::backdrop` fetches an image with its faces. Apps
  come later. The server's binary grows by about 17 MB, on or off: the
  model and tract, and the licences page gains a Models group.
- Server: a connection with one path open and none selected is judged by
  that path, for the WAN limit and the log, where it counted as off the
  LAN. iroh selects a path per device, so an app that reconnected from a
  new port while its old connection lingered played on the LAN as WAN
  (`path=none wan=true`), held to the WAN share. With several open and
  none selected it stays off the LAN.
- Server: an HEVC encode keeps to the highest level the device lists in
  `video_codecs`: its bitrate to the level's Main tier maximum, and its
  size to the level's picture size. Saw at Original on the Android TV
  was given 83 Mbit/s, which hevc_vaapi labels level 6.1, over what the
  TV's decoder declares. Nothing changes for a client that lists no HEVC
  string. Ladders keep to it too. H.264 and AV1 are not held to theirs.
- Server: a tone map is held to what its output is worth, at any quality,
  not the HDR file's rate: 28 Mbit/s at 2160p in HEVC or AV1 and 9 at
  1080p, 42 and 13.5 in H.264. The file's rate stays the cap under that.
- Protocol and SDK: `device`, a new value in `audio.languages` and
  `subtitles.languages` (`DEVICE_LANGUAGE`): the device's own language, for
  one setting per user that suits each of their devices. `Hello.language`
  (BCP 47, optional), `ClientOptions.language` and `DeviceSpec.language`
  say it. It is kept and answered as `device`, and playback and a
  download's first choice of tracks resolve it. With no language from the
  client it is skipped, and `subtitles.languages` of `["device"]` then
  shows none, where `[]` is the audio's language. An app that says none and
  a viewer who saved nothing get what they got: the file's default. A play
  a paired server proxies has no language to go by.
- Server: a preferred language with only an avoided role in a file (an
  English commentary on an Italian film) is passed over, as the
  preferences' `avoid` says, where it picked the commentary.
- Server: MP3 is no longer copied into HLS, even for a client that lists
  it: AVPlayer refuses it in fragmented MP4 at once (CoreMedia -16170),
  and the server's HLS is always fragmented MP4. It is encoded, AAC first,
  for every client. An MP3 file played by range stays as it is.
- Server: a copied video resumed or sought onto a very short segment with
  its audio encoded as E-AC-3 played nothing: `init.mp4` was cut before the
  audio's first packet. A run now starts on a segment of at least 500 ms,
  up to 10 s back.
- Server: a progress report's outcome (`UpdatePlaybackProgress`,
  `UpdateWatchProgress`) is kept 30 s, not its operation's 15 minutes, and
  a refused one not at all. Each held an operation against its user's
  share of 512, so a player reporting often, or a few on one account,
  had their reports and new playbacks refused. Old clients gain too.
- SDK: `ManagedPlayback::report_position` (FFI too) takes every tick and
  sends the first at once, then the newest every 10 s, a move back or a
  seek at once. It sent one every 250 ms. Nothing reported is lost.
- SDK: `PlaybackController` gathers a converted stream's seeks on any
  executor, as its docs said. Polled off a Tokio runtime (a GTK main
  loop's `spawn_future_local`), a seek panicked with "no reactor running".
  An app that enters a runtime around each poll need not any more.
- SDK: `PlaybackController::position(at)` gives what a scrubber shows, as
  `LocalController::position` does: a seek's target while it is in flight,
  a converted restart's until the new encode plays.
  `ManagedPlayback::position(at)` (FFI too) is the same for an app with no
  controller, through the seek gate.
- SDK: `PlaybackController` and `LocalController` have `undoable()`, so a
  view that comes after an intro was skipped can tell whether to show Undo.
- SDK: `PlayerSession::start` and `end` count from the call, not the
  first poll, and their futures own what they need. On a multi-worker
  runtime a start and the next could swap: the newer was closed as
  overtaken, or the older ended it, and nothing played. A request now ends
  only what was asked before it. Call them where the viewer asks: called
  inside a spawned task, they are in the order the tasks run.
- Protocol and SDK: `RateLimited` says "too many requests", not "too many
  failed logins" or "too many failed sign-ins": it is any request the
  server refuses for now.
- Protocol: `PROTOCOL_VERSION` stays 1. Every change below is a new
  optional field, a new event or a request behind a feature, so neither
  side needs the other updated. A new reply field is `serde(default)`,
  an `Option` where its absence means something else, and nothing is
  decided from a version number.
- Protocol: regular features are back, and they are how a server knows
  a client handles something: a request, or an event. The client names
  those it handles in `Hello.features`, and the server answers in
  `ServerInfo.features` with those of them it has (both absent when
  empty). A feature is on for a connection only when both named it; the
  server sends its events and answers its requests only there, and a
  feature's request on another connection is `Unsupported`. On the wire
  a feature is its `spoolframe:` name; in code it is `Feature`, and a
  set of them `Features`. There is one, `spoolframe:october-2026`
  (`Feature::October2026`), which holds everything below that needs one:
  `ProfileRemoved`, `PinChanged`, `WatchChanged`, `NextEpisode`,
  `ShowNext`, `BeginInvitePasskey` and `RedeemInviteWithPasskey`. The
  scheme is dated: later additions get a new dated name, and a name stays
  once added. The experimental features stay as they were, in
  `Hello.experimental`.
- Protocol: profile events (`spoolframe:october-2026`): a user's
  devices are told `ProfileRemoved { user }` when the user is disabled,
  deleted or leaves, or (that device alone) when the device is forgotten
  for them, and `PinChanged { user, required }` when the user sets,
  changes or removes their PIN on another device, or an admin clears
  it, or (that device alone) the user or an admin turns the PIN on or
  off for a device.
- Protocol: watch events (`spoolframe:october-2026`): a user's other
  devices are told `WatchChanged { items }` for a mark, a card hidden
  from or put back on Home, an offline sync, and a playback coming into
  progress, watched or stopped (not each progress report), never the
  connection that made it.
- Protocol: what plays after an episode, and where a show's Continue
  goes, are asked of the server (`spoolframe:october-2026`):
  `NextEpisode { item, mode, specials }`, `mode` `in_order` or
  `first_unwatched`, and `ShowNext { show }`, the first episode in
  progress else the first unwatched. Both answer `NextEpisode { item }`,
  `None` at the end.
- Protocol: an invite can make an account whose one way to sign in is
  an app passkey, with no password (`spoolframe:october-2026`):
  `BeginInvitePasskey { code, username, display_name }` begins the
  passkey's registration for the account to be, after the invite and
  username are checked as `RedeemInvite` checks them, and
  `RedeemInviteWithPasskey { code, finish, remember }` makes the
  account, keeps the passkey and signs the device in, in one
  transaction. Only the device that began it finishes it, within 5
  minutes.
- Protocol: `PlaylistEdited.added` names the entries an edit's adds
  made, in the edits' order. `TrustedProfile.pin_digits` says how many
  digits the PIN has, when it is asked for on the device and its length
  was kept, for a PIN pad's boxes. `PlaybackStarted.duration_ms` is the
  item's running time, when the server knows it; through a paired
  server, that server's own. Each is absent from a 0.16 server.
- Protocol: `DisplayCapabilities` carries `height` and `frame_rate`,
  the screen's mode, which `with_display` puts in a plan's video limits
  where given, never above Hello's; absent, 0, or from an older client,
  Hello's stand (a 0 in Hello is no limit either). Hello's `max_video`
  height and frame rate are the decoders' limits alone. A 0.16 server,
  and a paired 0.16 server a playback goes through, drops a new
  client's display height and frame rate and plans by Hello's limits.
- PROTOCOL.md says what was already so: a progress report keeps a
  playback alive while the player plays from a full buffer and reads
  nothing, as while paused; and `MarkWatched`/`MarkUnwatched` take a
  season or a show, marking every episode (specials included for a
  show), unwatched starting progress over.

- BREAKING (types, protocol, SDK): spans are a `Duration` and points in
  time a `SystemTime`, with no unit in the name; the wire and what the
  SDK keeps on disk do not change. Renamed: `Marker.start_ms`/`end_ms`
  → `start`/`end`, `Previews.interval_ms` → `interval`
  (`Previews::tile(position)` takes a `Duration`),
  `LocalWatch.position_ms` → `position`, `DialReport.took_ms` → `took`,
  `LivePath.rtt_ms` → `rtt`. Retyped, same name: `PlaybackState`'s
  `last_viewed_at`/`last_played_at`, `SubtitleTiming.offset_at`,
  `PlexLink.linked_at`, `DeviceInfo.last_seen_at`,
  `DeviceSignInRequest.requested_at`, `PasskeyInfo`'s `created_at`/
  `last_used_at`, `LocalWatch.at`, `LocalDownload`/`MusicDownload`
  `created_at`, `OfflineTrack.last_played_at`, `Reachability`'s
  `advertised_at`/`last_connected_at`, `SavedAddr.last_seen`,
  `LookupResult.at`, `DialReport.at`, `GuestPairing.paired_at`,
  `PortableIdentity`'s `name_set_at`/`created_at` and
  `IssuedCredential`'s `issued_at`/`expires_at`/`revoked_at`.
  `SubtitleTiming.offset_ms` stays a signed millisecond count. A
  download's watch is kept to the whole second and millisecond, as on
  disk. Types: `serde_time` (`unix_seconds`, `unix_millis`, `millis`,
  each with `option` and `option_required`) for `#[serde(with)]`; a
  time the platform cannot hold (before the epoch on wasm32) is a
  decode error, never a panic.
- BREAKING (SDK): `PlaybackBackend::subtitle`, `change_quality` and
  `limit` take a `Replan { bitmap, position, display }` in place of
  `bitmap` and `position`; the display is the playback's own
  (`PlaybackOptions::display`), kept for every re-plan. `link_meter`
  and `shares` have no default. New, also with no default:
  `set_track_override`, `read_subtitle`, `subtitle_timings` and `route`.
  A backend that missed one now fails to compile, not mid-playback; one
  with nothing to give returns `None` or an error itself.
- BREAKING (SDK): `Session::edit_playlist` returns `PlaylistEdited {
  revision, added }`, not the revision alone.
- BREAKING (SDK): `SdkError::IdentityChanged` names the saved server's
  pinned server id (`server_id`, `None` until one is pinned), so an app
  can say which server the alert is about. New cases: `FeatureOff {
  feature }` (`ErrorKind::ServerTooOld`), `NotOnServer { request }` and
  `Replanned`. `DownloadEvent` gains `MusicChanged` and `WatchSynced`.
- BREAKING (HLS bridge): `SdkSource::new(playback, plan)` takes the plan
  it serves, the one its player was given, instead of reading the
  playback's again; `SdkSource::plan` is gone.
- BREAKING (types, protocol): `Hello` and `ServerInfo` gain `features`,
  and `DisplayCapabilities` `height` and `frame_rate`. An item's, a
  started playback's and a playlist's next entry's markers, and a
  download's, are a `Markers`: a list that leaves out kinds this build
  does not know, as it is read or built (`MarkerKind::Unknown` stays,
  for a marker read on its own). `SortKey::ALL` is a slice.
- BREAKING (SDK): `PlaybackController::undo_skip` and
  `LocalController::undo_skip` return `Option<Duration>`, where the undo
  goes back to, not `bool`, so a scrubber on a converted stream can move
  before the new encode plays. `.is_some()` is the old answer. A failed
  playback has none, where it said true and sought nowhere.

- New: an admin can delete a user (`admin.userDelete`, Delete on the
  user's page): their sessions, ways to sign in, devices' trust and
  PIN, watch state, plays, likes, downloads, playlists and Plex link go,
  in one transaction; server-wide playlists of theirs too. Whoever saw
  a playlist of theirs is told it is gone, and whoever pinned one gets a
  note. What others keep of what they did stays: the audit log, and who
  made an invite, downloaded a subtitle or timed one. An admin cannot
  delete themself, nor the last enabled admin or the last with a
  password. Disable a user to keep them.
- New: the admin Server page, `spoolframe-server --version` and MCP's
  server info list the regular protocol features the server has, beside
  the experimental ones. Admin API: `ServerStatus.features`.
- New: crate `spoolframe-client-ffi` (MIT OR Apache-2.0, published with
  the other client crates, for Android to depend on): the client SDK and
  the HLS bridge for Swift and Kotlin through UniFFI 0.32.2, moved here
  from the iOS repository and typed throughout. Every call throws
  `SpoolError`, `SdkError` case for case with its fields as values, and
  `kind()`; catalog, playback plans, downloads, invites, reachability
  and the connection path cross as records and enums, not JSON; event
  streams are objects with an async `next()`, `None` once the client is
  gone. A `uniffi-bindgen` bin (feature `bindgen`) generates the
  bindings; see its README for the XCFramework and the AAR. Swift and
  Kotlin names in parentheses where they differ:
  - Kotlin names where the Rust one clashes with JNA's or Kotlin's,
    from each crate's `uniffi.toml`: `Library` is `MediaLibrary`,
    `PairingRefused` is `PairingRefusal`, `SpoolClient.close()` is
    `shutDown()`, and the `message` field of `SpoolException`'s
    `Unavailable`, `Storage`, `TimedOut`, `InvalidInput`, `Downloads`,
    `Server`, `Protocol` and `Bridge`, and of `StorageFailure.Failed`
    and `KeyFailure.Failed`, is `reason`. An exception's `message` is
    UniFFI's `field=value` text; the readable text is `toString()` and
    `message()`. Swift only: protocol's `Quality` is `PlanQuality`, the
    SDK's `Plan` is `PlaybackPlanKind`. `tests/bindings.rs` compiles the
    Kotlin with kotlinc and typechecks the Swift with swiftc in CI.
  - Spans are a `Duration` and points in time a `SystemTime` (Kotlin
    `java.time.Duration`/`Instant`, Swift `TimeInterval`/`Date`).
  - Features: the protocol's `Feature` crosses, and
    `SpoolSession.has_feature(feature)` says whether one is on. A
    feature's calls are an object got only with it on:
    `SpoolSession.october_2026()` (`October2026Api`: `next_episode`,
    `show_next`; `None` when off) and
    `SpoolClient.invited_october_2026(link)` (`October2026InvitedApi`:
    `link`, `begin_invite_passkey`, `redeem_invite_passkey`), which throws `SpoolError.FeatureOff
    { feature }` when the invite's server does not have it. `NextMode`
    crosses.
  - A playback is a `SpoolPlayback` object: `play` and `open_playback`
    return one. It follows the SDK's re-plans itself (a read of the old
    plan answers `Replanned` once, and `info()` is the new one), moves to
    a new plan without a gap, and holds its reader. Its reads block, the
    HLS ones too: `read`, `set_flushing`, `size`, `content_type`,
    `open_resource(path)`, `read_resource(path, offset, length)` (a run
    of ranges in one segment is one fetch). Its controls:
    `report_position` (sent in the background), `seek_started(target)`
    and `seek_done()` (from the player's own seek-complete signal), and
    `flush`, `change_quality`, `change_subtitle(index, position)`,
    `limit`, `follow_replan`, `read_subtitle` (waits up to 30 s while
    the server reads it as text), `finish(position)`, `stop`, `notes`,
    `subtitle_menu`, `stopped`, `expired`, `http_playback_url`,
    `watch_share` (a `PlaybackShareWatch` that ends once the playback is
    dropped) and, with the bridge, `url()`. `PlaybackStart` carries
    `markers` and `duration`, and the reader reads ahead by the
    duration. A paired server's item plays through the SDK's
    `open_any_playback` and keeps `proxied` and its subtitle menu across
    re-plans.
  - The loopback HLS bridge is the `hls-bridge` feature, on by default.
    Built with `--no-default-features` (Android's Media3, which plays
    directly) it leaves out the loopback HTTP server, `play`,
    `SpoolPlayback.url()` and `SpoolError.Bridge`; the rest of playback
    stays. The server's playlists name their resources relatively, for
    Media3's `HlsMediaSource` to resolve under the app's scheme.
  - The `android` feature: the JNI call
    `uniffi.spoolframe_client_ffi.AndroidContext.init(context)` that
    hands the app's Context to ndk-context, in this crate's `.so`, so an
    Android app ships it with no Rust crate of its own. The app declares
    the Kotlin `object AndroidContext` (README, AAR). It takes once per
    process; a failure is logged, never unwound into the JVM.
  - `FileStorage(root, cipher)`, opened with `SpoolClient.openFiles`
    (on Android `open` aborts: two callbacks would nest), a
    `CoreStorage` of files: one per key
    under `root/data` and `root/secrets`, its name the key with every
    byte but letters, digits, `-` and `_` as `%XX`, written whole,
    synced and renamed into place, a crash's leftovers cleared. Secrets
    are sealed by the app's `SecretCipher` (`seal(name, plaintext)`,
    `unseal(name, sealed)`), bound to their key; one that does not
    unseal is an error, never "not there".
  - Profiles and sign-in: `SpoolClient.whos_watching(server,
    open_last)` (the profiles with how each opens, and the
    `LaunchTarget`; `WhosWatching.offline` when the server can't be
    reached, listing the saved sign-ins instead of failing),
    `open_profile(endpoint_id, username)` (its session, a trusted resume
    or a portable sign-in), `forget_profile`, `remember_last`/
    `last_profile`/`forget_last`, `sign_in_paired`,
    `redeem_invite_code` and `profile_values` (a `ProfileValues`
    object); `WatchingProfile.pin_digits` and `pin_required`;
    `SpoolSession.unlock_as_offline`, `unlocked_offline`,
    `reauth_options`, `portable_identity` and `watch_own_profile()` (an
    `OwnProfileWatch` of that user's own `ProfileChange`s);
    `SpoolPortable.overview`; `SpoolError.pin_failure()` and
    `invite_refusal()`; `PendingSignIn.details()`, a `SignInCode { code,
    link, web_url, expires_in }`; `protocol_version()`. Free functions
    for the rules and links (`pin_refusal`, `pin_digits_range`,
    `password_min_chars`, `password_problem`, `address_class`,
    `parse_app_link`, `is_invite_link`, `invite_share_link`,
    `invite_next`, `profile_hash`) and WebAuthn's JSON
    (`passkey_request_json`, `passkey_creation_json`,
    `passkey_assertion_from_json`, `passkey_registration_from_json`).
  - Servers: `SpoolClient.watch_server(endpoint_id)`, whose
    `ServerEventWatch.next()` is a `ServerEvent` (`Connection(state)`,
    `SignedOut` or `UpdateRequired(who)`; a watch begun on a stopped
    link tells the stop first), beside `state` and `signed_out`.
    `watch_servers()`' `ServerWatch.next()` returns `servers()`.
    `SpoolClient.server(endpoint_id)`, `servers_on_network()` (by name)
    and `SpoolSession.server_entry()`. `SpoolSession` is equal and
    hashes as the same user on the same server. Every watch ends once
    the app drops the client.
  - The display: `SpoolClient.set_display(display)` (Kotlin
    `setDisplay(display)`, Swift `setDisplay(display:)`), the screen as
    it is now. Call it after `open` and whenever the mode, HDR or bit
    depth changes; every `plan`, `open_playback` and re-plan that passes
    no `display` sends it, so a mode switch counts from the next plan. A
    `display` passed to a call still wins, for that playback's re-plans
    too. `probe_capabilities(player, display, decoders)`, with
    `CodecPlayer` the app implements and `PlayerDecoders` (the hardware
    decoders in `decoders.hardware_video`); `ScreenCapabilities` has
    `max_height` and `max_frame_rate`, the screen's mode, which goes
    with each plan, not in the video limits. `hdr` is optional: `None`
    is every format and an empty list is none (SDR).
    `video_codec_for_mime(mime)` and `audio_codec_for_mime(mime)` name
    the codec of an Android `MediaCodec` type. `screen_for_hdr(show,
    dolby_vision)`.
  - Settings: `quality_choices()`, `quality_choice_index`,
    `quality_setting` and `quality_from_setting` (the kept form, old
    forms too), `default_quality_for(limit, platform, at_home)`,
    `SpoolSession.at_home(local_addrs)` and `default_quality(limit,
    local_addrs)` with the addresses the app reads, and
    `at_home_here()` and `default_quality_here(limit)`, which read this
    device's addresses (Apple and Linux; not on Android);
    `subtitle_offset_stepped(timing, steps)`; `max_name_chars()` and
    `fit_name(name)`; `SpoolSession.set_subtitle_search(sdh, forced)`
    and `set_picture_subtitles`.
  - What the apps say about media and connections: `language(code)`,
    `audio_track_label`, `subtitle_track_label` and `track_menu(tracks,
    selection)` (`Language`, `TrackLabel`, `MenuRow`, `TrackMenu`);
    `picture_class`, `audio_format` (`AudioFormat`); `remaining`, `ago`,
    `played`, `path_chip`, `filter_year_range`; `show_years`,
    `years_aired_text` and `caption_parts(item, today)`;
    `SpoolError.who_updates()`; `FilterValues.decades`; `reach_facts`
    and `reach_report(reachability, now, build, device)`;
    `server_display_host(entry)`; `plan_encoded_height(plan)`;
    `media_origin(id)`, a federated item's server.
  - Accessors: `Item`'s `itemId()`, `itemTitle()`, `itemArtwork()`, `poster()`,
    `background()`, `thumb()`, `itemDuration()` and `itemPlayback()`
    (`item` in the name so an app's Swift can add `var id`);
    `PlaybackPlan`'s `kind()` (`PlanKind`), `ladder()`,
    `source_codec()`, `converted_video()`, `audio_action()`,
    `subtitle_action()`, `burns_in_subtitle()` and `encoded_height()`;
    `SubtitleTrack.is_forced()` (the flag or the role);
    `User.is_admin()/has_pin()/pin_digits()`,
    `InviteInfo.is_portable()/is_federation()`,
    `DeviceAddress.is_local()`, `DeviceSignInRequest.is_local()`,
    `QuotaOf.is_user()`; `message()` on `SecurityKeyError`,
    `PhraseFailure` and `PairingFailure`, and
    `pairing_refused_message(refused)`.
  - Wire names both ways for the simple enums: `wire_name()` on
    SortKey, WatchedState, Resolution, DynamicRange, FilterPart,
    SearchScope, SearchKind, the codecs, Container, SubtitleFormat,
    Delivery, HdrFormat, SubtitleMode, SdhPreference, ForcedPreference,
    AudioRole and BitmapPreference; `<type>_from_wire_name(name)` and
    `all_<types>()` (every value but `Unknown`) as free functions.
    `ItemSort`/`ItemFilter` have `settings_string()` and
    `item_sort_from_settings`/`item_filter_from_settings`.
    `item_filter_values` leaves out what this build can't name.
  - Search: one results type, `SearchResults { top: SearchTop?, groups:
    [SearchResultGroup], counts, year, without_year }` of `SearchResult
    { item, copies: Copies? }`, from both `search` and `search_hits`,
    with `only_from(origin)` and `see_all_count(kind)`. A person who is
    the top match is listed first in People too.
  - The catalog cache: `DeviceSpec.catalog_cache` (how many reads;
    `nil` is off), `catalog_cache_capacity()`,
    `SpoolSession.watch_catalog()` (`CatalogWatch.next()` is the
    `CatalogKey` that changed) and `forget_catalog()`.
  - Downloads: `SpoolClient.running_downloads()` and
    `watch_running_downloads()` (a `RunningDownloadsWatch` with
    `current()` and `next()`): how many transfers are under way for
    every profile (each music track is one), not only the shown one,
    which `downloads()` and `watch_downloads` are. Ask before
    quitting, and to keep an iOS background task or Android
    foreground service going.
    `DownloadRun.wait()` returns `RunEnd` (`Done` or `Held`), and
    `DownloadRun.progress()`; `rescan_downloads`.
  - `edit_playlist` returns `PlaylistEdited { revision, added }`.
  - Defaults in Swift's initialisers and Kotlin's constructors: false
    for `Kinds` and `PlaySettings`' flags; nil or empty for `Selection`,
    `ItemFilter`, `ItemSort.descending`, `InviteSpec`'s options,
    `ScreenCapabilities`, `DeviceCapabilities`' limits and
    `DeviceSpec`'s `downloads_dir` and `catalog_cache`.
- New (types, protocol, SDK): a `uniffi` feature, off by default,
  derives UniFFI's traits on the public types an app sees. The server
  never builds it.
- New (types): wire names, `wire_name()`, `T::ALL` and
  `T::from_wire_name` on the simple enums.
  `Item::title()`, `is_watched()`, `resume_position()`, `resume_from()`,
  `progress()` and `artwork_of(kind)`; `PlaybackState::resume_from()`
  and `progress(duration)` (position, time left, fraction, watched).
  `resume_from` is `None` (the start) once watched or never begun, so it
  goes straight into `PlaybackOptions::start`. `SubtitleTrack::is_forced`.
- New (types): `ItemQuery { sort, filter }`, a library's sort and filter
  as an app keeps them: `sort_by(key)` (again flips it), `toggle(value)`,
  `has(value)`, `set_years(from, to)` (a To before the From moves up to
  it), `reset(part)`, `is_default()` and `to_request()`, which leaves
  out the default order and an empty filter. `ItemFilterValues::
  sanitize(sort, filter)` keeps of a saved choice what the library still
  offers, `sort_keys()` lists its Sort menu, `decades()`, and `known()`
  leaves out what this build can't name.
- New (types): `VideoTrack::resolution()` classes a track as the server
  classes an item (by width and height, so a 1920×800 film is 1080p),
  and `dynamic_range()` reads its `HdrFormat` as a filter's range.
  `Show::years_label(today)` gives "2019", "2019–" (aired in the last
  twelve months) or "2019–2023", and `Show::year_range(today)` the same
  as `YearsAired` parts; `Item::caption_parts(today)`, a card's caption.
  `Container::mime()`, the one MIME type of each container, which the
  server's HTTP playback, the HLS bridge and the FFI's reader all use.
  `CalendarDate::from_unix_days` and `of_unix`. A library id names its
  paired server too (`LibraryId::origin()`, as `MediaId::origin()`), and
  `UserSummary::portable_id()` and `is_guest()` read a guest's identity
  from its user id, so an app no longer splits ids on ":".
- New (types): `ClientCapabilities::from_decoders(decoders, display)`
  builds capabilities with the defaults every client set by hand (PCM
  always, range reads then progressive when nothing else is said, the
  screen's HDR and bit depth as the limit, no height, frame rate or
  bitrate limit). `ClientCapabilities::probe(probe_codec, display,
  player)` is the iOS probe for every platform: each of
  `candidate_codec_strings()` asked of a `CodecProbe` (any
  `Fn(&str) -> bool`: VideoToolbox, MediaCodecList, GStreamer), the
  hardware decoders the player names (`hardware_video`), 10-bit where
  HEVC decodes in hardware, and the player's own fixed lists.
  `DisplayCapabilities::for_hdr(show, dolby_vision)`: HDR on is HDR10
  and HLG; Dolby Vision only when asked. `VideoCodec::for_mime` and
  `AudioCodec::for_mime`, Android's `MediaCodec` types.
  `SubtitleTiming::offset_stepped(steps)` and `step_offset(offset_ms,
  steps)`: the ± control's 0.1 s steps, held within `MAX_OFFSET_MS`.
- New (protocol): `PlaybackPlan::summary()` gives a plan flat, for an
  info panel (`PlanSummary`): its kind, the video and audio that play
  (codec, copied or encoded, an encode's channels and bitrate), how the
  subtitle shows, the reasons, an encode's height, the ladder's heights
  and whether HDR is mapped to SDR. `PlanKind` is Direct, Remux,
  Convert or Unsupported: Remux when every stream is copied, or only a
  text subtitle is converted or a picture subtitle read by OCR; Convert
  when the video or audio is encoded, a subtitle is burned in, or a
  ladder rung is encoded. `PlaybackPlan::encoded_height()`, the lines a
  conversion encodes to, for "Auto (720p)". `fit_name(name)` trims and
  cuts a passkey's, identity's or pairing's name to `MAX_NAME_CHARS`
  (64). `PlaylistSummary::facts()`, whose it is and what it holds.
- New (protocol): search and copies, worked out once:
  `SearchResult { item, copies }` (from an `Item` or a `SearchHit`,
  with `origin()`); on `SearchResults<SearchResult>`, `only_from(
  origin)` keeps one server's hits with counts of what is left (people
  only for the user's own server, episodes hidden under a show only
  while a show is left), `see_all_count(kind)` is the number for "See
  all", and `hidden_under(kind)` the episodes left under their show and
  the shows' titles. `SearchKind::scope()`. `Copies::choices(item)`
  lists the servers a title plays from (its own first, each other once,
  the one that plays ticked, offline ones marked).
- New (protocol): Home, worked out once: `HomeScreen::hero()` (the
  first continued, else the newest added), `up_next_merged()` (Continue
  watching then Up next, each show once) and `featured(now, limits)`,
  what a TV's Top Shelf or Watch Next shows: what was continued in the
  last 48 hours, then Up next of shows not already continued, then
  Recently added, films and shows only, each show once.
- New (SDK): features. `ClientOptions::features` names every one the SDK
  knows by default; `Session::has_feature(feature)` says whether one is
  on. A feature's calls are reached through it being on:
  `Session::feature::<G>()` (`On<G>`) and, before a session,
  `Client::invited::<G>(link)` (`Invited<G>`), each
  `SdkError::FeatureOff` when it is off, with nothing sent. A feature's
  request the server refuses is `SdkError::NotOnServer { request }`.
  `On<October2026>` has `next_episode(&item, NextMode, specials)` and
  `show_next(&show)`; `Client::invited::<October2026>(link)` has
  `begin_invite_passkey(username, display_name)` and
  `redeem_invite_passkey(made, remember)`, which save the server as
  `redeem_invite` does.
- New (SDK): `Client::profile_events()`, a broadcast of `ProfileEvent {
  server, change }`, with `ProfileChange::{Removed, PinChanged,
  SessionEnded { user, reason }, PasswordChangeRequired}`; the last two
  come from a call's answer, so older servers give them too. On
  `PinChanged` the SDK locks the profile shown again, where its PIN is
  asked for, and forgets the old PIN kept for offline.
  `Session::own_profile_events()` (`OwnProfileEvents`) is one user's.
  `Client::watch_events()`, each a `WatchEvent { server, items }`.
  `Client::server_events(endpoint_id)` (`ServerEvents`): a connection
  banner's `ServerEvent`s (`Connection`, `SignedOut`, `UpdateRequired`):
  a state only when it changes, a sign-out before the state it left,
  and on a watch begun on a stopped link, what stopped it first.
- New (SDK): "Who's watching". `Client::whos_watching(server)` merges
  the sessions here, the profiles the server trusts this device for and
  the saved sign-ins by username, each with how it opens
  (`ProfileOpens`: its session, trusted, portable, or sign in again);
  `offline` when the sessions kept here did not reach the server (or,
  with none to ask, the trusted list did not), listing the saved
  sign-ins. `Client::open_profile(server, username)` opens one row.
  `launch_target` says where an app goes at start (`LaunchTarget`: sign
  in, pick, or open one: the server's auto-login profile, else the last
  one browsed unless it is locked). `remember_last`, `last_profile` and
  `forget_last` keep the last profile in the app's plain data. A PIN
  that unlocked a profile's downloads offline is held in memory, once:
  `Session::unlock_as_offline` opens the profile online with it, and
  `launch_target` opens such a locked profile. `sign_in_paired` signs a
  portable identity in on every server a pairing brought, one failing
  never stopping the rest. `Client::profile_store(server, username)`
  keeps what an app saves per profile (its queue, track choices, recent
  searches) in the app's plain data, never its secrets: `get`/`set` and
  `get_json`/`set_json` by name, named by `profile_hash`, the Linux
  app's own `sha256("<server>/<username>")`, so its files move over as
  they are.
- New (SDK): servers. `Client::server(endpoint_id)`,
  `servers_on_network()` (by name) and `Session::server_entry()`;
  `Session::server_id()`. `Client::downgrade()`, a `WeakClient` that
  does not keep the client alive.
- New (SDK): confirming and passkeys. `Session::reauth_options()` says
  how "Confirm it's you" confirms (`Reauth::Passkey { request }` with an
  app passkey, else `Reauth::Password`). The `webauthn` module writes a
  `PasskeyRequest` and `PasskeyCreation` as WebAuthn's JSON options
  (`request_options`, `creation_options`, user verification required)
  and reads a platform's JSON answer back (`assertion`,
  `registration`): what Android's Credential Manager and a browser take
  and give.
- New (SDK): portable identities. `Portable::overview(id)` reads an
  identity's settings page in one call (its roots, the devices it gave
  credentials to with this device's marked, where its root is, when this
  device's credential is due, and `IdentityAbilities`: sign root actions
  here, sync the root, join a guest invite). `Portable::guest_list()`
  names the guests signed in here, leaving out this device's own key
  identities.
- New (SDK): invites. `InviteLookup.link` is the invite as a link, also
  for a code typed in: made of the server that answered with its
  addresses, relays and pkarr lookup. `Client::redeem_invite_code` joins
  with a typed code in one call. `invite_next(info, lookup,
  identities_here)` says what an invite's check leads to (`InviteNext`:
  make an account, join as an identity, needs an identity, save the
  server, pair a server, or refused), and `InviteRefusal::of_outcome`/
  `of_error` read a refusal either way.
- New (SDK): sign-in rules written once: `Pin::new` (4 to 8 digits, with
  `PinRefusal`), `PIN_MIN_DIGITS`/`PIN_MAX_DIGITS`, `PinFailure::of`
  (what a PIN pad says: wrong, wait, sign in again, not known here),
  `PASSWORD_MIN` and `password_problem` (the server's own minimum, now
  in `spoolframe-types`), and `address_class` for where a device asking
  to be signed in is (`LocalPublicV6` for a public IPv6 address on the
  network; warn for the internet). `parse_app_link` reads every link an
  app is opened with (`AppLink`: invite, approve, pair, item),
  `is_invite_link` and `invite_share_link`, by the protocol's parsers:
  `www.spoolframe.app` and other hosts are not invites.
- New (SDK): `SdkError::kind()` says what an app does about an error
  (`ErrorKind`: `Transport`, `SessionEnded`, `NeedsPin`,
  `NeedsNewPassword`, `NeedsRecentSignIn`, `RateLimited { retry_after
  }`, `ServerTooOld`, `Refused`), and `SdkError::is_transport()` is
  public. `SdkError::who_updates()`. The plan types (`ConvertedVideo`,
  `ConvertedAudio`, `AudioAction`, `ConvertedSubtitle`,
  `SubtitleAction`, `PlannedAudio`, `PlannedSubtitle`,
  `SubtitleDelivery`, `Rung`, `Quality`) are re-exported.
- New (SDK): `PlaybackQuality::choices()` (Auto, 20 to 1 Mbit/s,
  Original), `choice_index()` (a bitrate not offered is Auto's), and its
  settings form: `Display`/`FromStr` and serde as `auto`, `original` or
  bits per second, reading `"Auto"`, `"Original"`, a bare number and
  `{"Bitrate": n}` as apps kept them before.
  `PlaybackQuality::default_for(limit, platform, at_home)`: the device's
  limit, else Original on tvOS, else Original at home and Auto away.
  `at_home(&ConnectionPath, &[IpAddr])`, the home-network check without
  a session, counts a direct IPv6 path into the /64 of one of this
  device's global addresses as home, as the LAN is; the app passes its
  addresses in. `ConnectionPath::at_home`, `Session::at_home(local_addrs)`
  and `default_quality(limit, local_addrs)` for the session's server,
  and `Session::at_home_here()` and `default_quality_here(limit)`, which
  read this device's addresses themselves (Apple and Linux), only for a
  direct IPv6 path.
- New (SDK): `Client::set_display` keeps the screen for every plan,
  start and re-plan that names no display (`PlaybackOptions::display`,
  `playback_plan_on`); `Client::display` reads it back. A playback
  opened with its own `PlaybackOptions::display` keeps it for every
  re-plan.
- New (SDK): `Session::set_subtitle_search(sdh, forced)` and
  `set_picture_subtitles(bitmap)` set those preferences and keep the
  others as read. They read them all and write them all back, as
  `set_track_preferences` does, so a change made elsewhere in between is
  lost and a value this build does not know is written back as its
  fallback; the wire is unchanged.
- New (SDK): a managed playback reports progress by itself. The app
  tells it what the player does with `ManagedPlayback::set_state(
  PlayerState::Playing { pos } | Paused { pos })` from its own ticks;
  the SDK reports every 10 s while playing, at once on a move back and
  on a pause, and keeps an idle playback alive (a paused one reports
  every 60 s, a progressive conversion that reads nothing reads a byte).
  `flush_and_close()` reports the last position, then stops, after
  every report before it. Nothing the app passes needs to be `Send`.
  A seek is in flight until a position given after it lands within
  `SEEK_LANDED` (2 s) of the target, or the app calls
  `ManagedPlayback::seek_done`; meanwhile the markers and the progress
  (`set_state`, `report_position`) go by the target. A seek that never
  lands there (cut short at the file's end, snapped further off,
  refused) counts no more once the player plays on 2 s from where it
  went, or after `SEEK_GIVE_UP` (5 s). `seek_started` tells one the
  player made by itself.
- New (SDK): `ManagedPlayback::restart(RestartCause::Expired |
  TransportLost)` starts a playback the app found dead again where the
  viewer was. It shares one budget with the SDK's own resumes (3 in 5
  minutes, whole again after 2 minutes of play), so an app keeps none of
  its own. `PlaybackStopped::of(&error)` and `ManagedPlayback::stopped()`
  say why a playback is over for good (admin, signed out, gone, cannot
  play, changed, too many restarts, closed).
- New (SDK): `ManagedPlayback::subtitle_file()` fetches the playback's
  subtitle file (an external one, or one read as text), asking again
  every 5 s while the server is still reading it, and refuses an empty
  file or one that is not UTF-8 text; `subtitle_file_within(wait)` gives
  up after `SUBTITLE_WAIT` (30 s) or the wait given, with the server's
  `done_percent`.
- New (SDK): `ManagedPlayback::stalled(stalled_for, length)`: an app
  whose own player stalls on a direct play says so, and past 3 s, on a
  link whose share is under the file's bitrate, the playback is planned
  again for the link once, as the SDK's direct reader already does.
- New (SDK): `ManagedPlayback::change_tracks(selection, remember)` plays
  other tracks from where the viewer is: a subtitle change on the
  playback when the audio stays, else a new playback with the tracks in
  place of this one (no restart budget spent; a refusal leaves the old
  one playing). `remember` keeps the pick for the series or movie.
- New (SDK): `ManagedPlayback::events()`: `HandleChanged` when the
  playback runs under a new handle (a URL handed to AirPlay or
  Chromecast is then dead), and `SubtitleRetimed` when the subtitle that
  shows, as a file, was timed anew on any device: read it again. A
  retimed subtitle in a converted output or burned in is planned again
  by the SDK itself. `ManagedPlayback::generation()` goes up exactly
  when the player must move to a new reader (`moves_player(before,
  after)`: another plan, another encode, or a new handle);
  `is_planned`, `is_converted` and `is_handle`.
  `MediaReader::for_generation` and `ProgressiveReader::for_generation`
  make a reader for the playback as its player was given it, or refuse
  with `Replanned` if it moved on since;
  `ManagedPlayback::snapshot_with_generation` reads the playback and its
  generation together, and `snapshot_at(generation)` is the playback in
  that generation or `Replanned`.
  `ManagedPlayback::watch_share`, a `ShareWatch` (`current`, `next`)
  that holds the playback weakly and ends once it is dropped;
  `ManagedPlayback::downgrade` gives a `WeakPlayback` (`upgrade`,
  `share`), as `Client::downgrade` gives a `WeakClient`.
  `Playback::duration`.
- New (SDK): `Session::open_playback_next(id, after, selection,
  options)` (and `ManagedPlayback::open_after`) opens the item after the
  one playing: once that one's player has read it (10 s at most), so the
  server does not end it first, and through `Busy`, tried 4 times
  500 ms, 1 s and 1.5 s apart. `ManagedPlayback::open_next(item,
  selection, options)` opens the next item through the playback's own
  backend, for an app that holds the playback but not the session.
- New (SDK): `PlayerSession` runs one player's playbacks in order:
  `start` (which first reports and stops what played), `restart` and
  `end` each wait for the one before, and a start overtaken by a later
  start or end is ended as its answer comes (`PlaybackClosed`), so a
  late reply never plays over what the viewer picked since.
- New (SDK): `PlaybackController` drives an app's player (its
  `PlaybackDriver`: `load`, `play`, `pause`, `seek`, `stop_and_wait`,
  `failed`; not `Send`) through a playback: `seek_coalesced` gathers a
  converted stream's seeks within 250 ms into one restart and keeps a
  paused player paused, a re-plan or a playback started again gets a new
  reader where the viewer was, and a direct play resumed before its
  length is known prerolls paused and seeks at `length_known(length)`.
  Given a `MarkerTracker` (`with_markers`), the app feeds it positions
  with `on_position(at)` and gets the `MarkerAction`s back; an intro
  skipped by itself is sought by the controller once the playback has
  settled, and `undo_skip()` goes back. The controller's own seeks go
  through the seek gate, a resume's too: its position holds until the
  player gets there. The app gives a `LocalSpawn` for its own
  thread. `LocalController` gives a file on this device the same markers
  and seek gate with no server.
- New (SDK): markers. `Markers::skip_at` says which button shows (Skip
  Intro, Skip Credits, or Next for credits that run to the end when
  something follows), `up_next_due` when Up next shows (over 2 min, from
  the credits, else the last 30 s), and `credits_start` where the
  credits begin. `MarkerTracker::on_position` turns positions into
  actions: the button when it changes, Up next, and an intro skipped by
  itself once, which `undo()` takes back within 5 s.
  `MarkerOptions { up_next_card }` (`MarkerTracker::with_options`): an
  app with no Up next card keeps Next through credits that run to the
  end.
- New (SDK): `tracks::map_selection(tracks, plan, selection)` says which
  of the player's streams carry the picked tracks: the audio stream, and
  whether the subtitle is burned in, in the output, a file to fetch, or
  an embedded stream (counted without the external ones).
  `offered_but_not_in_stream` lists the subtitles a pick of which needs
  the server; `subtitle_change` keeps the audio that plays.
- New (SDK, experimental `federation`): `Session::open_any_playback(id,
  selection, options)` plays any item as a `ManagedPlayback`; a paired
  server's (`fed:`) one starts from that server or through this one, and
  the playback carries its route (`route()`, `proxied()`): reads, seeks,
  changes and the stop go to the session that plays it, progress goes
  home by the `fed:` id (`update_watch_progress`), across restarts and
  re-plans. `Session::paired_servers()` lists the paired servers the
  user sees (`SharingServer`: the server, the libraries it shares,
  whether its Home row shows), online first; `server_of(id)` says
  whether an item is the user's own, a paired server's, or no longer
  available (unpaired, unshared, or in Home's `unavailable`);
  `library_groups()` groups the libraries by server, the user's own
  first, then online, then offline. `LibraryDiff::unshared(before,
  after)` names the libraries a server still paired stopped sharing.
  `PairedServers` does the same from data an app already has.
- New (SDK): `search_results(results)` makes either search's results
  `SearchResults<SearchResult>`, and lists a person who is the top match
  first in People too, where the wire leaves them out as it does a top
  item (a People group is added for them when no other person was
  found).
- New (SDK): `Session::library_pager(library, sort, filter)` reads a
  library a page at a time (`next_page`, which returns how many items it
  added, `has_more`, `reset` for a new order or filter), one page in
  flight at a time, and drops a page of an order since reset;
  `Session::show(id)` gives a show with the season its page opens on
  (the first numbered, Specials after) and how many numbered seasons it
  has; `Session::tracks_of(id)` the tracks a track, album or artist
  stands for, as `AlbumTracks`, an artist's albums read four at once and
  kept in order, for Play next and Add to queue.
- New (SDK): `Session::show_tree(id)` reads a show and each season's
  episodes (`ShowTree`); `up_next()` is the first episode part-way
  through, else the first not watched, and `first_tab(opened)` the
  season a page opens on. `Session::mark_watched_in(tree, scope,
  watched)` marks the show, a season or an episode with one request and
  updates the tree. `Session::recently_played_albums(limit)`, Home's
  "Recently played music": the albums of the latest tracks played, each
  once, newest first.
- New (SDK): `queue::PlayQueue<T>`, what plays next as the apps have
  it: a context (an album or list, with shuffle and repeat) and the
  items added by hand (`play_next`, `add`), which shuffle and repeat
  never touch. `next(auto)` plays an item again at its end with repeat
  one; `previous(position)` starts the item again past 3 s, else goes
  back through what played. Also `set_context`, `extend_context`,
  `replace_ahead`, `remove`, `move_to`, `remove_ahead`, `move_ahead`,
  `carry` and `rows()` for Up next. It saves as JSON, and the Linux
  app's saved queues load.
- New (SDK): `Session::follow_playlist(id, PlayFrom::{Random, Entry,
  Place}, settings) -> PlaylistCursor` follows a playlist the server
  plays: the entry playing and what comes up in the server's order,
  topped up below 20 ahead. `advance()` tells the server the place (not
  twice, not with repeat one), `pick(entry)` starts there,
  `set_settings` saves shuffle or repeat from the place and reads what
  comes up anew, and `up_next(limit)` gives `UpNext { entries, note }`
  (plays again, ends, or, from a server without `UpcomingInPlaylist`,
  the playlist read 50 at a time). Calls run one at a time in order; of
  saves waiting, only the latest is sent. A fresh shuffle picks again
  past an unavailable entry, three times.
- New (SDK): playlist edits as the apps make them.
  `Session::edit_playlist_merging` retries once on a conflict, on the
  revision the refusal names (`Edited { revision, added }`);
  `add_to_playlist(id, items)` returns the entries it made, for Undo
  with `remove_playlist_entries`; `random_playlist_entry(id)` an entry
  that can play; `playlist_entries(id)` every entry as a stream, a page
  of 200 at a time.
- New (SDK): `playlists::view`, playlists as the screens show them, as
  data an app words itself: `PlaylistList::sections()` (built in, yours,
  shared with you, everyone's), `pinned()` and `new_pin_position()`;
  `pin_drop` and `with_pin_at` for a drag within Pinned, `move_edit` for
  a drag of an entry; `add_targets(list, kind)` with an `Offer` saying
  why one is greyed (read only, admins edit, use the heart, has
  everything); `continue_entry(page)` past watched and unavailable
  entries and `entry_note`; `page_counts`; `album_heart`,
  `heart_likes`; `new_playlist` checks; `editor_controls`;
  `share_change` for the sharing editor; `PinNotesShown` so a pin note
  shows once.
- New (SDK): hearts. `LikeCache` keeps what is known of each track's
  heart (`liked(id)`, `heart(tracks)` full, half or empty,
  `learn(hearts)`), shows a tap at once with `toggle(tracks) -> Pending`
  and puts it back with `Pending::rollback`, and says each change on a
  watch. `Session::toggle_like(cache, sends, tracks)` does all of it
  against the server, `set_liked(items, liked)` likes or un-likes, and
  `heart_of(cache, id)` asks for a heart not known yet. Offline,
  `OfflineTrack.liked` is the like made here and not sent yet, else
  whether Liked downloaded holds it, so the heart is right after a
  relaunch.
- New (SDK): `describe`, what the apps say of media as parts each
  platform words: `language(code)` (`Language`, with `String` fields,
  every language `spoolframe_types::language` knows by ISO 639-1, with
  English names for the common ones), track labels (a title only where
  it says more than the language and role; `forced`) and the audio and
  subtitles menus (`track_menu`, a repeated label numbered from 2 for a
  system menu), a file's picture class, music's lossless format
  (`AudioFormat`, `bit_depth` and `sample_rate` apart), time left and
  how long ago, plays (with when last), the path chip and a filter's
  years (`year_range`). `Reachability` prints its facts (`Display`) and
  `report(now, build, device)` the whole Copy report, as the apps write
  it. `ServerEntry::display_host()` picks the home-network address to
  show.
- New (SDK): a catalog cache, opt-in with
  `ClientOptions::catalog_cache(CacheConfig)` (3000 reads by default).
  Home, the libraries, a library's pages, an item's details and the
  playlists are answered at once from memory and read again behind what
  is shown once old (Home after 10 s, playlists after 30 s, pages after
  2 min, items and shows after 5, libraries and music after 10);
  `Session::catalog_changes()` says which of the session's reads came
  back different (`CatalogChanged { key }`). Each change clears what it
  touches (watch state: all but the libraries and the playlists list; a
  playlist or a heart: Home, items and playlists; Pinned: the list and
  Home; a Home row: Home; pairing, sharing, leaving: everything), as do
  the server's playlist, heart and library events; a paired server's
  item clears only that item and Home. `Client::watch_changed(server,
  items)` forgets those items, their shows and Home.
  `Session::forget_catalog()` and `Client::forget_catalog()` forget it
  all.
- New (SDK): downloads while the app is away:
  `Downloads::run_until_cancelled(cancel)` takes a `RunCancel` that
  stops it from any thread and ends with `RunEnd` (`Done`, `Held`,
  `Cancelled`). `Downloads::worth_background()` says a background run is
  worth asking for; `RunTally::progress` gives a run's progress as a
  task scheduler shows it (`RunProgress`, never going back). For a
  background refresh, `Downloads::needs_refresh()`, `refresh_all()`
  (every profile with a watch, play or like to send, or music followed,
  brought up to date; one not reached never stops the others:
  `RefreshReport`) and `refresh_hint()`. `Downloads::running` and
  `watch_running` (a `watch::Receiver<usize>`): the transfers under way
  for every profile (each music track is one), on each start, finish,
  failure, pause, cancel or delete.
- New (SDK): downloads of a season or a show: `Downloads::plan_children`
  and `start_children(session, id, source, only_unwatched)` start each
  episode as its own download, by season and episode, leaving out those
  here already and, if asked, those watched (`SkippedChild`); one
  failing to start never stops the rest (`BatchStart { started,
  skipped, failed }`).
- New (SDK): downloads as an offline library, from disk alone:
  `Downloads::library()` (shows with their episodes, films, and those in
  progress), `continue_watching()` (one per show), `show_resume(show)`
  (the episode begun, else the next not watched), `of_item(server, id)`
  (the finished copy wins), and `profiles_here()` (each profile's
  downloads and bytes, and the bytes only they hold; a file shared by
  two profiles counted once in the total). `of_item` and `show_resume`
  read only that item's downloads, through an index that reads the
  directory again when a download was added or removed there, by this
  process or another (an iOS background session or share extension,
  Android's WorkManager). `Downloads::rescan` reads it all again, the
  downloads under way too: call it on returning to the foreground and
  when background download work completes.
- New (SDK): music downloads: `MusicDownload.phase` (`MusicPhase`:
  `Waiting`, `Moving`, `Paused`, `Done`, `Partial { failed }`) and
  `failed`, over its tracks; `Downloads::retry_music`, `pause_music` and
  `resume_music`; and `DownloadEvent::MusicChanged` each time a track it
  holds moves on.
- New (SDK): downloads, what an app shows: `LocalDownload::watched_here`,
  `resume_point` (`None` at position 0), `resume_from(asked)` (the place
  here wins while the server has not heard it), `can_retry`, `actions`,
  `progress`, `file_tracks`, `file_selection`, `pick_tracks` and
  `stream_picks(asked)` (the file's streams to play for a choice of the
  item's tracks; every subtitle in a download is a stream of its file);
  `DownloadList` keeps a list in step with the events;
  `DownloadFailure::suggested()` says what to offer for a failure
  (`FailureRemedy`). `LocalDownload`, `LocalArtwork`, `MusicDownload`,
  `OfflineTrack` and `OfflineMark` are serde.
- New (SDK): `storage::files`, one durable file write (`write`: a
  temporary file beside the path, synced, renamed in and the directory
  synced; `remove`, `remove_temporaries`, `file_name`), which the
  downloads and the FFI's `FileStorage` use.
- New (HLS bridge): the HTTP server is the `http` feature, on by
  default; without it, `Bridge::resource(token, name)` reads what the
  bridge would answer `/<token>/<name>` with, whole, with no hyper or
  socket. `Kind::of(&Playback)`, `Kind::entry()` and `mime(Container)`:
  how a playback's plan is served. `token()`, `Bridge::register_shared`,
  `Bridge::stream`, `Stream::menu` and `Stream::set_menu`.

- Changed: a config reload (SIGHUP, `config reload`) no longer waits
  for the encoders to be detected again: they are, in the background,
  one detection at a time. On a busy host a detection takes half a
  minute, and the next reload, and the admin who asked, waited all of
  it; two detections at once also wrote their samples to the same files.
- Changed (SDK): `Session::search_hits` serves every server: without
  the experimental `federation` it is the server's own search, as hits
  of its own items, instead of `Unsupported`. Any other error is the
  search's, never hidden by a second search.
- Changed (SDK): a download position recorded here no longer wipes what
  the user marked (`set_watched(true)` then `record_position` lost the
  mark): each change is merged with the watch there. A position inside
  the credits (the download's markers), or in the last 30 s, marks the
  download watched. `record_position`, `set_watched`, `record_play` and
  `record_like` wake the manager, which sends them at once when a
  session of the user is here, and `DownloadEvent::WatchSynced { server,
  user, items }` says when the server heard them.
  `Downloads::run_until_done` no longer waits for nothing on a mobile
  network that downloads may not use.
- Changed (SDK): `Session::leave_server` signs a portable user in again
  by itself when the server wants a recent sign-in, and leaves from that
  session. `Session::unlock` refuses text that is no PIN before sending
  it, so no guess is spent. `address_class` and the home network read
  one rule for a public IPv6 address.
- Changed (protocol): `Repeat` reads the Linux app's names too, so its
  saved queues load.
- Changed (HLS bridge): it types Matroska, MPEG-TS, AVI and Ogg files as
  the server always has (`video/x-matroska`, `video/mp2t`,
  `video/x-msvideo`, `audio/ogg`) rather than leaving the player to sniff
  them. The workspace takes the crate without default features.
- Changed: the public crates publish to the Coldsteel registry
  (`https://cargo.coldsteel.casa`) again, besides crates.io: `publish =
  ["crates-io", "coldsteel"]`, crates.io first on each master push and
  Coldsteel right after it. An app in development patches each
  spoolframe crate to its Coldsteel copy (the SDK's README says how) and
  has a version without waiting for the kellnr crates.io proxy's cache.
  The dependencies stay crates.io ones, so the crates.io packages are
  unchanged. `scripts/publish-changed.sh` takes `--registry` (the index
  from cargo's config).
- Dependencies: sha2 0.11 and argon2 0.6 (the SDK's graph no longer has
  digest 0.10). Passwords and offline PINs hashed before still verify.
  zstd-sys 2.1.2 for its wasm allocator fix; the zstd advisories that
  come through foyer's disk-tier compression, which the server never
  turns on, are accepted in deny.toml and .cargo/audit.toml with the
  reason.

- Fixed: a copy of an optimized version (PX-37) whose video was
  encoded, not copied, failed every playback at once: the encode's
  sandbox opened the film, the sidecar and the copy's stored audio, but
  not its stored video, so ffmpeg's read of it was refused ("Permission
  denied").
- Fixed (SDK): a `MediaReader` or `ProgressiveReader` read that raced a
  re-plan handed out the new plan's bytes at the old plan's offsets. It
  now refuses a read once its playback moved (`SdkError::Replanned`),
  checked before the read, after the bytes come back and while waiting
  through a stall. A playback the SDK started again under a new handle
  now moves the player too, which gets a new reader where the viewer
  was.
- Fixed (SDK): dropping the last `Client` without `close()` left each
  server's link running: the server stayed connected for no one, and the
  `state()` and `signed_out()` watches never ended. Dropping it now
  closes every link, as `close()` does.
- Fixed (experimental `federation`): a paired server's item played
  through this server recorded and reported this server's listing of
  its running time, where the paired server knows its file's; it now
  takes that server's, falling back to the listing only when it gives
  none.
- Fixed: HEVC encoded on an AMD GPU played green, with stray blocks and
  the clock running, on any client that plays it as HLS. ffmpeg's
  `hevc_vaapi` named parameter sets in its codec record that were not
  the ones Mesa's encoder coded to, and an `hvc1` track keeps only the
  record. The packaged ffmpeg now builds the record from the stream, and
  a server whose ffmpeg writes a false one refuses that encoder for HEVC
  at start, with a warning, and falls back. Tracks stored before this
  (optimized versions, binge-ahead) keep the false record and must be
  remade.
- Fixed: an encoded video's `CODECS` in an HLS playlist is what the
  encoder writes, profile, tier, flags and level, not a guess from its
  height: Verity at 2592x1080 said `hvc1.1.6.L120.B0` over an `hvcC` of
  level 5. A client that refuses a level it cannot decode now sees the
  true one. One frame through the encoder reads it, the first time a
  size, rate and depth is asked for; a card at its limit, or a probe that
  fails, leaves the guess for that playlist.
- Server: burning a picture subtitle (PGS, VobSub) into a film whose audio
  is TrueHD no longer scales a canvas for each audio packet. A 4K film failed
  with `Cannot allocate memory` at the sandbox's limit, and the same graph
  took 1.4 GiB and ran at twice real time instead of half.
- Server: a run that ran out of memory no longer marks the file as
  CPU-decoded, and from a seek it fails instead of ending as the stream's end.

## 0.16.3 (2026-10-28)

- A paired server's new name reaches the servers it is paired with.
  Before, each kept the name it had at pairing. Its name is taken
  whenever the two connect, and a rename while connected is passed on
  with the next sync (a `Libraries` reply now carries the sender's name;
  a 0.16.2 peer ignores it and sends none). An alias set here still
  wins.
- A GPU encode that fails before its first segment (ffmpeg exits
  non-zero, stalls, or is aborted by its driver, as amdgpu does when the
  video engine hangs) runs again on the next encoder of its codec:
  another card's, then software's where software encodes the codec. Each
  is tried once; the playback stays on the encoder it moved to, seeks
  too. Before, an abort failed the playback outright.
- A card whose encoder crashes (ffmpeg aborted or faulted) is
  quarantined for 5 minutes once another encoder then encodes the same
  playback, which shows the file was not to blame; at once when its
  codec has no other encoder. Meanwhile no playback is planned with or
  sent to it, a failed encode does not move onto it, and a playback
  already converting on it moves its next run (a seek) elsewhere.
  Encodes running on it go on. Settings › GPUs shows a quarantined
  card and how long it has left. A plain error exit or a stall does not
  quarantine. With one GPU, playbacks go to software H.264 meanwhile,
  and HDR that needs that card's 10-bit encoder is refused.
- `transcode.video_codecs` defaults to `["hevc", "h264"]`: AV1 is off
  unless listed. Settings › Playback still shows it first, unticked; GPUs'
  support for it is spotty (a Radeon 890M's video engine hung converting
  4K Dolby Vision to AV1).
- `Platform::Android` (`"android"`, "Android app") and `Platform::Xbox`
  (`"xbox"`, "Xbox app"); `Platform::Web` may now be a browser client's
  `Hello`, not only the web UI's admin sessions. None of the three has
  downloads yet. An older server reads them as `unknown`.

- An encode is held to its file's own bitrate, whatever the delivery and
  quality. Before, only an HLS ladder's top rung was: a progressive or
  single encode on a fast LAN was given the link's share, up to 999
  Mbit/s for a 17 Mbit/s episode, which hevc_nvenc refuses
  ("InitializeEncoder failed: invalid param"), so the playback failed;
  and Original left the encoder to its own rate, 33 Mbit/s of the same
  episode. No encode is given more than 200 Mbit/s; hevc_nvenc refuses
  400 and more.
- SDK: a progressive playback that runs dry waits for 10 s of its
  bitrate before going on, at most 160 MB (10 s of 128 Mbit/s), 25 MB
  when the bitrate is unknown. It waited for 4 s held to 4 MiB, about one
  second of a 33 Mbit/s 4K encode, and buffered 0 to 100 % on repeat.
  `MAX_BUFFERED` is 256 MiB (was 128), `RESUME_BYTES` 25 MB (was 4 MiB),
  and `MAX_RESUME_BYTES` is new.
- `network.uplink.per_stream { mbps; applies_to_local; }` (Settings ›
  Remote access › Cap per stream, Applies to this server's users): each
  playback off the LAN is held to `mbps`, whatever quality it asked for,
  Original too. With `applies_to_local = false` only portable guests and
  paired servers' users are; this server's accounts take their share of
  the upload budget alone. A paired server's item played through this
  server passes the cap on as part of its share, which that server holds
  Auto to. Applies to playbacks started after it changes.
- Settings › Remote access: relays are no longer under Advanced, and the
  note beside the public address says it is optional while relays are on.
- Settings › Plex shows a spinner while the libraries load.
- Playback › Link: the path's kind (LAN, Direct, Relay) is the figure,
  its address under it, so an IPv6 address no longer runs out of the
  tile. Each note says it is this playback's, and the path's changes sit
  with the path.
- `spoolframe_process_allocated_bytes`: the bytes the server's
  allocations hold, as asked for, counted by its allocator. Resident or
  not, so it can be above the heap. A heap
  (`spoolframe_process_memory_bytes{kind="heap"}`) that stays high after
  a burst of artwork resizes while this falls back is memory the
  allocator keeps for reuse, not a leak.
- Federation (experimental): an admin can give a paired server a name
  on this server, on its page under Name here or with the admin API's
  new `federation_peerRename`. Users' apps show it as the server's name
  in the sidebar, on its Home row and on its items; the Federation page
  shows it too, with what the server calls itself beside it. Clearing
  it shows that name again. Show on Home, or
  `federation_peerHomeRow`, turns the server's own Home row off for
  every user; its libraries stay in the sidebar, in search and in
  Recently added. Neither needs a recent sign-in. A pair now shows
  `remoteName`, `alias` and `homeRow`. Migration 0061 adds `alias` and
  `home_row` to `federation_peers`.

## 0.16.2 (2026-10-28)

- The repository carries its licenses' texts: `LICENSE` (AGPL-3.0, the
  server), `LICENSE-MIT` and `LICENSE-APACHE` (the protocol, types, SDK
  and their helpers), and the GPL-3.0 in `spoolframe-policy`. Each
  published crate now includes its license texts.
- The SDK's documentation (spoolframe-client-sdk, -protocol, -types and
  -hls-bridge) is written for app developers: no plan or ticket ids, no
  notes on earlier designs. No API, type or wire change.
- The images carry `org.opencontainers.image.source`, naming the GitHub
  repository, and GitHub's images workflow builds and pushes them on
  native amd64 and arm64 runners, skipping an architecture already
  published.
- The README shows the app icon.

## 0.16.1 (2026-10-27)

- A portable account sees nothing federated, even in an app that names
  `federation`: no paired server's libraries, Home rows, servers, search
  hits or images, and `NotFound` for any `fed:` id. Before, it could
  browse a paired server's libraries but not play from them, as a paired
  server vouches only for this server's own accounts.
- Invites › New invite makes a server invite too ("A server
  (federation)", while `experimental.federation` is on), with a note,
  uses and an expiry, and no role. Federation › Invite a server opens the
  same form. An unnamed server invite is listed as "Server invite".
- A paired server's card lists what it is shared as one list, with a
  quiet Revoke… in one column, and its fingerprint muted. Federation's
  two header buttons are one size.
- Federation's description in the web UI and in `defaults.ucl`: reviewed,
  but not tested enough yet; its protocol may still change in ways that
  break pairings; pair only with servers you trust.
- The images build for arm64 too: the default and `-slim` images leave
  out Intel's VA-API drivers there (x86 only), and look for NVIDIA's
  libraries in `/usr/lib/aarch64-linux-gnu` as well.
  `scripts/push-images.sh` pushes each architecture under its own tag and
  makes `<ver>` and `<ver>-slim` manifest lists over them; `-nvidia` and
  `-cpu` stay amd64.
- The web UI bundles again in the devenv shell: its wasm keeps the
  section wasm-bindgen reads (`strip = "debuginfo"`), which LLVM 23's
  strip removed with the symbols.
- Federation in the metrics (experimental, P8-01), on `/metrics` and in
  the OTLP export: `spoolframe_federation_peers` and
  `spoolframe_federation_peers_online` (live pairs, and those connected
  now), `spoolframe_federation_syncs_total{outcome}`,
  `spoolframe_federation_sync_duration_seconds{outcome}` and
  `spoolframe_federation_last_sync_timestamp_seconds` (syncs of a pair's
  shared libraries, `ok` or `failed`),
  `spoolframe_federation_requests_total{request,outcome}` (the pairs'
  requests answered: `libraries`, `sync`, `artwork`, `assertion`,
  `subtitles`, `shares_changed`; `ok`, `refused` or `unavailable`),
  `spoolframe_federation_plays_total{items}` and
  `spoolframe_federation_downloads_total{items}` (`ours`: this server's
  items by a pair's users; `theirs`: a pair's items by this server's
  users), `spoolframe_federation_proxied_playbacks` and
  `spoolframe_federation_proxied_bytes_total` (what this server plays on
  to its own devices), and `spoolframe_federation_cache_bytes` (the
  pairs' artwork kept here). No label names a pair, a user or an item.
  The families are there with zeros while federation is off.
- Federation in the traces: `federation sync`, `federation dial`,
  `federation answer` (one per pair's request, with `request`),
  `federation proxy`, `federation download`, `federation token assert`,
  `federation token mint`, `federation token redeem`, `federation hello`,
  `federation pair`, `federation pair redeem`, `federation unpaired`,
  `federation unpair`, `federation key confirm`, `federation key reject`
  and `federation shares changed`, each with the pair's server id (or its
  row's id) and an `outcome`. None names a user.
- Server › Activity has a Federation card while `experimental.federation`
  is on: the pairs and those online, the proxied throughput over the last
  hour, syncs and failures, the last sync, the pairs' requests served and
  refused per minute, the streams played on, plays each way, and the
  cache's size. The admin API's `Activity` has `federation` (`null` while
  it is off), and `ActivityPoint` has `federationProxiedBytesPerSec`,
  `federationRequestsPerSec` and `federationRefusedPerSec`.
- The SDK crates (spoolframe-types, -protocol, -policy, -client-sdk,
  -test-dir, -hls-bridge) are published on crates.io from 0.16.1, and no
  longer on the Coldsteel registry: apps take them from crates.io.
  `scripts/publish-changed.sh` compares with crates.io's index, waits out
  its rate limit for new crates and its index lag, and publishes with
  the `CARGO_REGISTRY_TOKEN` secret; every publishable crate must say
  `publish = ["crates-io"]`. `.cargo/config.toml`, which only named the
  Coldsteel registry for publishing, is gone.
- The noq-proto fix for "too many gaps in stream buffer" (PX-62) comes
  from noq itself: it merged as n0-computer/noq#866 but is not released,
  so the workspace takes noq-proto from git at that merge
  (`[patch.crates-io]`, rev `3ff2822f`) in place of `vendor/noq-proto`,
  which is gone. That is noq-proto 1.5.0 from noq's `main`: besides #866
  it brings #867 (an unordered stream keeps its unread data when
  compacted), `send_fairness` deprecated with unfair scheduling removed
  (#835), and `SendStream::set_affinity` (#836). Apps that take the SDK
  from crates.io add the same one-line patch to get the fix (the SDK's
  README); without it they build against 1.4.0, and the SDK's 2 MiB
  stream window keeps them under its limit.

## 0.16.0 (2026-10-26)

- BREAKING: the client protocol is reset to revision 1
  (`PROTOCOL_VERSION` 15 -> 1), a clean break. A server refuses every
  other revision at `Hello`: an app built with SDK 0.15 or older gets
  `Unsupported` ("client protocol 15; this server speaks 1: this server
  needs a newer app"), which every SDK reads as `UpdateRequired`, and an
  SDK 0.16 app dialling an older server gets the same from it. Apps need
  SDK 0.16, and the server and the apps are updated together. A paired
  server's client-protocol calls (pairing, playing and downloading a
  paired server's item) need both servers on 0.16 too.
- BREAKING: the regular features are base protocol. `spoolframe:playlists`,
  `liked`, `last-viewed`, `playlist-sharing`, `play-history`,
  `playlist-art`, `subtitle-sync`, `subtitle-search`, `playlist-upcoming`,
  `downloads`, `music-downloads` and `invite-lookup` (pre-auth) are no
  longer named: every client gets every request, reply field and event
  of them without listing anything, and the server refuses none for a
  feature not listed (downloads still need a platform that downloads).
  `Hello`, `ServerInfo`, `LoggedIn` and `WhoAmI` lose `features`, and
  `spoolframe_protocol::features` is gone. The experimental features
  stay as they were: `http-playback` and `federation`, named in
  `Hello.experimental` and on by the server's settings.
- BREAKING (SDK): `Features`, `ClientOptions::features`,
  `Session::features()` and `Session::server_features()` are gone, and
  the SDK refuses no call itself for a feature: playlists, Liked and
  All, sharing by name, covers, up next, subtitle sync and search, play
  history, downloads, music offline and invite lookup are sent to any
  server. `SdkError::Unsupported` is now only for an experimental
  feature not on.
- BREAKING: the fields that stayed lenient for peers before the reset
  are required (sent always, a message without one refused):
  `LoggedIn.password_change_required`, `WhoAmI`'s `can_leave`,
  `ServerInfo.invite_only`, `InviteCreated.share_link`, `Rung.video`,
  `ConvertedVideo::Copy.dolby_vision`, `DownloadOptionsInfo.estimates`,
  pairing's credential `servers`, `TrackPreferences` subtitles'
  `forced`, `SubtitleResult`'s `id`, `source` and `forced` (a
  `file_id` is no longer read), `SubtitleSearch.sources`;
  `PlaylistSummary`'s `builtin`, `owner_name`, `artwork`, `custom_art`;
  `PlaylistRef`'s `builtin`, `owner_name`, `artwork`; `PlaylistShare`'s
  `display_name` and `kind` (a request sends them as `null`); the
  `liked` of a playlist entry and of `PlaylistNext`. `Reply::Item`'s
  `playlists` and `liked_children` are lists, empty when none (they
  were optional), and its `liked` is sent as `null` for no heart.
  `PlaybackState`'s `last_viewed_at`, `play_count`, `last_played_at`
  and a subtitle track's `timing` and `download` are sent always, as
  `null` or 0, and still read when left out, as the SDK keeps them
  with a download. The Server page, `--version` and MCP's server info
  show the client protocol and the experimental features on; the admin
  API's `ServerStatus` loses `features` and `preAuthFeatures`.
- New: a library's items sorted and filtered. `Items` takes an optional
  `sort` (`{key, descending}`: `title`, `released`, `added`,
  `last_played`, `rating`, `audience_rating`, `duration`, `size`) and
  `filter` (`watched`, `genres`, `year_from`, `year_to`, `resolutions`,
  `dynamic_ranges`, `content_ratings`; parts combine with AND, values
  within one with OR), and the new `ItemFilterValues` request says what
  a library's items have to filter by and which keys and parts it
  applies. Both fields are left out when not used, and a request without
  them is answered in the order it always was. Part of the base
  protocol, with no feature flag.
- New: this server's own libraries are sorted and filtered by Plex
  itself, with its own parameters, so a listing is as live as Plex is.
  What a library offers is what its PMS lists for the section: no PMS
  sorts by file size, and one from before the `dovi` filter offers no
  Dolby Vision filter. Items without a value for the sort (no rating, no
  release date) come last both ways, though Plex lists them first when
  ascending. The `watched` filter and the `last_played` sort go by the
  session user's own watch state: the server reads the library's order
  from Plex (each item's key only, a thousand a request) and keeps it a
  minute per user, library, sort and filter, at most a million ids in
  all, or until that user's watch state changes.
- New: a paired server's library is sorted and filtered in its cache,
  by every key and filter part for movies, while that server is offline
  too. federation/1's `RemoteItem` carries what it is sorted and
  filtered by (`sort_title`, `released`, `added_at`, `rating_tenths`,
  `audience_rating_tenths`, `size`, `resolution`, `dynamic_range`),
  each left out when unknown, so an item without them hashes as before;
  the server that shares reads a film's own record once for every genre
  and its range, and keeps it with its external ids. Migration 0060
  adds the cache's columns, a genre table and an index per sort key,
  and fills what the cached bodies already have; the rest comes with
  each paired server's next sync after it is upgraded, which sends every
  item once more.
- New: the SDK's `Session::items_sorted(library, offset, limit, sort,
  filter)` and `Session::item_filter_values(library)`. `Session::items`
  is `items_sorted` with neither. An empty filter is left out of the
  request.
- New: the web UI's library page has a sort select and a Filters panel
  (watched by you, genre, year, resolution, dynamic range, content
  rating), built from what the library offers. They go in the address,
  `sort=added-desc` and the filter's parts in `filter`
  (`filter=watched:unwatched;genre:Drama;year:1990-1999`), so a link
  opens the same rows; a link from before opens as it did, and a
  search, a kind or a quick filter (Missing files, Unmatched, No
  artwork) is listed apart from them. The admin API's `catalogRows`
  takes `sort` and `itemFilter`, answered by the same query clients
  get, as rows, and `catalogFilterValues` says what a library offers.
- Experimental (`federation`): Server › Libraries lists what paired
  servers share with this one under "Shared with this server", by
  server, each marked online or offline. A library opens from this
  server's cache with the same paging, sort and filters as its own
  (`/paired/<library>`), and an item as far as the cache has it: what
  clients get, its children and external ids. Read-only, and browsable
  while the paired server is offline. Admin API: `catalogPairedLibraries`,
  `catalogPairedItems`, `catalogPairedItem`, and `catalogFilterValues`
  for a `fed:` library; `NOT_CONFIGURED` with federation off.
- Changed: `federation.refresh` (Refresh on a paired server's page) no
  longer needs a recent sign-in, as `peerDetail` and `grantList` do not.
  It only syncs again with a server paired already: it reaches no
  stranger and spends no stranger's budget, as `lookUp` and `redeem`
  do. There is no cooldown; a sync already runs one at a time per pair.
- Fixed: on the setup page, saving the first password more than ten
  minutes after the passkey was made said "Confirm it is you first."
  and offered no way to do it. It now opens "Confirm it's you", and the
  password is saved once the admin confirms. Every other web action
  that needs a recent sign-in already did this.
- Changed: in the web UI, Federation is a section of the sidebar (and
  the phone's menu) of its own, after Users and devices, rather than a
  page under it. It is still shown only while `experimental.federation`
  is on, and a paired server's page marks it as the current section.
  The URLs (`/federation`, `/federation/<id>`) are as they were.
- Changed: a library shared with a paired server, or no longer shared,
  reaches that server within seconds, not at its next hourly sync. On
  `grantAdd`, `grantRevoke` or an app's `share_libraries`, the server
  sends a new `shares_changed` notice (federation/1) on the connection
  it holds to the pair; the pair syncs it soon, at most once per 30 s,
  and coalesces notices within that time into one sync. A pair that is
  offline is not told and syncs on connecting. An older server refuses
  the notice, which changes nothing, and syncs at its interval as
  before.

## 0.15.1 (2026-10-25)

- Security: the SDK verifies security-key signatures with p256 0.14
  (ecdsa 0.17, elliptic-curve 0.14, crypto-bigint 0.7.9), so
  crypto-bigint 0.5 and its timing advisory RUSTSEC-2026-0387 leave the
  SDK crates' dependency graph. Behaviour is the same. The server still
  carries crypto-bigint 0.5 through openidconnect 4.0.1, which verifies
  ID tokens with public keys only.
- Fixed: a Plex item's art that an agent gave is served, to this
  server's devices and to a paired server. A PMS answers its thumb with
  a 302 to Plex's image proxy (images.plex.tv), which was an error
  (`unexpected HTTP 302 Found`). An image's redirect is now followed, at
  most three of them within the one request's 15 s and the image's
  32 MiB: one within the PMS as any PMS request, one off it only over
  HTTPS to a public host (a public address, or a name that is not a
  local one and resolves only to public addresses, checked as it is
  dialled), and never with the token: not as `X-Plex-Token`, and a URL
  that names it is refused. Other PMS requests still follow none.
- Fixed: a paired server's poster that it cannot answer for
  (`unavailable`) is no longer asked for at each of the replica's 15 s
  ticks without end. A poster that fails, whatever the answer, waits
  30 s before it is asked for again, doubled at each failure in a row
  to at most an hour; after the pair's next sync it is asked for again,
  and a fetch of it that goes through starts its wait afresh.
- Fixed: an app sometimes never listed a server on its network, however
  long it waited. The SDK's mDNS lookup listens as soon as it is made,
  but the SDK subscribed to it only once the client's endpoint was
  bound. A server heard in between was never reported, and each later
  answer, the same record again, was skipped as a repeat. A loaded host
  can take a second to bind, so a server already announcing was not
  listed. The SDK now subscribes at once. Also, a pinned server that was
  dialled while it was down was not listed as on the network when it
  came up during that dial: the lookup gave the record only to the dial.
  What the lookup finds for a dial is now listed too.

## 0.15.0 (2026-10-25)

- New: `ClientCapabilities.video_codecs`, the RFC 6381 codec strings a
  device plays (`hvc1.2.4.L153.B0`, `dvh1.08.06`). With a list, a video
  is copied only where a listed string covers the source's own (codec,
  profile, tier, level; Dolby Vision's profile and level), and is
  converted otherwise. Dolby Vision whose own string is not listed is
  copied as its base layer where that is listed. A first-generation
  Apple TV 4K was sent copies it could not show (plex:movie:1936).
  `null` keeps today's plans. `DisplayCapabilities.video_codecs` may
  list them again for the screen's mode.
- New: a `direct` or `converted` plan carries `source_codec`, the
  source's codec string it judged, and the server's playback log lines
  print it. The probe reads it from the stream's codec record; nothing
  is stored, and no rescan is needed.
- Fixed: an HLS playlist names a copied video by the source's own codec
  string where the probe read it. It named every HEVC copy main tier
  (`hvc1.2.4.L…`) and every H.264 copy High, whatever the stream was.
- Fixed: a subtitle download whose keeping ran out of its 30 s wait with
  its row unreadable afterwards no longer has its file removed: the row
  may have landed. The download is still told failed, and the file stays
  for the next start to give its media file or remove (P8-06).
- Fixed: a device already holding connections in one paired server's
  sessions no longer spends another pair's share past its cap by
  redeeming that pair's token. Its connections are charged to the second
  pair only while its share has room for them, and are closed `BUSY`
  once answered otherwise, as a stranger's are (P8-06).
- Fixed: a paired server's answer about a download that came late no
  longer overwrites a newer state of it. SB's record of each download
  carries a revision that every write bumps, and an answer is kept only
  for the revision it was asked under (P8-06).
- Fixed, experimental federation: a stranger that knew a paired
  server's server id could fill the four new keys held for that pair
  and keep the pair's own rotated key out for a week (P8-06).
  Before the other server moves to its new key, its admin reads out the
  new fingerprint. The admin here enters it on the paired server's page
  (Expected new key) or with the admin API's new `federation_keyExpect
  { id, fingerprint }` (`null` clears it). A key with that fingerprint
  is held even when the four places are full, and is still confirmed
  with `federation_keyConfirm`. Every other key past the four is still
  refused. The expected fingerprint is kept for a week, and is cleared
  when a key is confirmed, when that key is rejected, or when the pair
  is unpaired. A pair now shows `heldKeysFull` and `expectedKey`, and
  its page says when the places are full and what to do. Migration
  0059 adds `expected_fingerprint`, `expected_at` and `expected_by` to
  `federation_peers`.
- Fixed: a `network.wan` or relay address in 3fff::/20 (IPv6
  documentation, RFC 9637) or 64:ff9b:1::/48 (local-use NAT64, RFC 8215)
  is now refused as not public, as 2001:db8::/32 and 64:ff9b::/96 were
  (P8-06).
- Fixed: playback over a lossy link no longer drops. The QUIC release
  iroh builds on (noq-proto 1.4.0, crates.io's latest) kept each
  full-size packet past a lost one, or ahead of a reader that had fallen
  behind, as a buffer of its own and closed the connection once a stream
  held more than 2,048 of them ("too many gaps in stream buffer"). The
  workspace carries noq-proto 1.4.0 with quinn's fix for this
  (quinn-rs/quinn#2814, as n0-computer/noq#828 ports it) in
  `vendor/noq-proto`, and takes it in place of the release
  (`[patch.crates-io]`, PX-62). A `[patch]` reaches only the workspace it
  is in: the Linux app and the tvOS bridge take the SDK from the registry
  and build against the unfixed release until their own workspaces carry
  the patch, either as `[patch.crates-io] noq-proto = { version =
  "=1.4.0+spoolframe.1", registry = "coldsteel" }` once the vendored
  crate is published to kellnr under that version, or as a copy of
  `vendor/noq-proto` with a `path` patch. To be dropped once noq#828
  ships.
- SDK: a stream's receive window is 2 MiB, down from 8 MiB, until the
  apps carry the patch above: without it, QUIC closes a connection when,
  past a lost packet, it holds more than about 2,048 packets of one
  stream, and 8 MiB let a 16 MiB read hold far more: played through a
  paired server, such reads lost their connection about one time in two
  ("too many gaps in stream buffer"). A stream now carries about
  56 Mbit/s at 300 ms round trip, where it carried four times that. With
  the patch, 8 MiB holds (the SDK's `stream_window` test), and the window
  goes back to it once the apps have the patch (PX-62).
- Experimental, and off by default: server-to-server pairing (P8-01),
  the first part of federation. Not reviewed yet: pair only with servers
  you run. `experimental { federation = true; }` (Settings ›
  Experimental, applies after a restart) opens `spoolframe/federation/1`;
  off, it closes at once as before, and a `federation` invite is
  refused. An admin of one server makes a `federation` invite (no role,
  one use by default; its link says `kind=federation`); an admin of the
  other redeems it, in the web UI's new Users and devices › Federation
  page or the admin API's `federation_redeem`, and both servers keep the
  pair (migration 0047, `federation_peers`). The server whose invite it
  was pins the other's key and server id together: the same key under
  another server id is refused every time; a known server id from a new
  key is held, with at most three others and never in place of one,
  until an admin confirms or rejects that very key
  (`federation_keyConfirm`, `federation_keyReject`, each naming the key;
  `KEY_NOT_HELD`, a new error, when the held keys changed). A rejected
  key is refused for a day; a server never pairs with its own server id.
  Either side unpairs
  (`federation_peerRevoke`) and tells the other, best effort. A stranger
  on the ALPN reaches only `hello` and redeeming, shares the strangers'
  cap and budget with devices that are not signed in, and every refused
  ask counts as a wrong guess at an invite code. A paired server is a
  `friend` on this server's own relays. New crate `spoolframe-federation`
  (AGPL-3.0-or-later, not published). PROTOCOL.md's "Federation" has the
  wire.
- Client protocol, used only with an app that names the experimental
  `federation` feature: `PairServer { link }` pairs the server by another
  server's invite (an admin's, recently signed in, as `CreateInvite`),
  answered `ServerPaired`, or `PairingRefused` (a new error) when the
  other server refuses for a reason other than the invite's own; and
  `CreateInvite` makes a `federation` invite. `LookupInvite` of a
  `federation` invite says the inviting server's key fingerprint
  (`fingerprint`, left out for other kinds). No `PROTOCOL_VERSION`
  change. SDK: `Experimental.federation` (a new field: a struct literal
  needs it), `Session::pair_server`, `SdkError::PairingRefused`, and
  `InviteLinkKind::Federation`.
- Experimental, and off by default, as pairing is: paired servers share
  libraries (P8-02, P8-03). An admin shares a library of this server's
  with a pair (Federation page: Share and Revoke per pair; admin API
  `federation_grantList`, `federation_grantAdd`,
  `federation_grantRevoke`), and every user of the paired server may
  browse it; nothing is shared per user, and neither server lists the
  other's users. The paired server syncs what is shared on connecting,
  every `federation.sync_interval_secs` (an hour) and on Refresh
  (`federation_refresh`), and browses it from its cache, offline too
  (migrations 0048 to 0051). A sync is written whole or not at all, and
  within limits; the sharing server walks a library at most once a
  minute, paces each pair's images and assertions, and answers 16 streams
  of a connection at once. Images are kept within
  `federation.cache_max_mb` per server and the new `cache_total_mb` (8
  GiB) in all. `federation_peerList` gains `lastSync`, `playsHere`,
  `playsThere`, `refusedHere` and `refusedThere`: one number per server,
  never per user; the Federation page shows them with whether the pair is
  online, and asks before it stops sharing a library.
  To play a paired server's item, a server vouches for its user (local
  accounts only, never a portable guest) and the other mints a play
  token for that item and device, for five minutes (`assert_user`,
  migration 0052), at most 10 working per user and 500 per server, for
  what plays only. PROTOCOL.md's "Federation" has the wire.
- Client protocol, used only with an app that names the experimental
  `federation` feature, and no `PROTOCOL_VERSION` change: `Libraries`
  lists the paired servers' libraries after the server's own, each with
  its `server` (name, server id, online); their items have `fed:` ids,
  which an app that does not name the feature never sees. Search,
  browsing and `Item` take them; `HomeScreen.servers` is each paired
  server's own row, which `SetServerRow` hides or shows per user;
  `HomeScreen.unavailable` and `RecentlyPlayed`'s `unavailable` list the
  items no longer available; `LibrariesChanged` is a new event; and
  `UpdateWatchProgress` keeps the user's progress on a paired server's
  item here, and never on Plex; a title's copies share one progress,
  and a paired server's copy never takes the state of the server's own.
  An app that does not name the feature gets `NotFound` for any request
  naming a `fed:` id, and MCP's watch history leaves them out. Playlists
  keep a paired server's items, shown as unavailable when it stops
  sharing them. SDK:
  `Session::share_libraries`, `set_server_row`, `update_watch_progress`,
  `Client::libraries_events` (`LibrariesChanged`), `Library.server`,
  and `ItemsPage.unavailable`.
- Experimental, as pairing is: a paired server's item plays (P8-04).
  The device asks its own server (SB) where the other (SA) is, dials SA
  itself for about 5 s, and, reached, asks SB for a play token for
  itself and redeems it on SA: the item plays from SA to the device, and
  SB carries none of it. Through SA's own relay, the token lets the
  device through (`sf-play.1.` relay tokens). Not reached, the device
  plays the item from SB, which plays it from SA in its own name and on
  to the device (proxy mode); an HTTP player always plays this way. SB
  writes nothing of it to disk. A play does not change mode while it
  plays: when SA or the route to it goes, the play ends, and the next
  start picks the way again. SB plays every proxied play from SA over
  one connection, each in a session of its own, and closes it once no
  play has used it for a minute, or when the pair is unpaired. SA
  chooses a play's audio and subtitles by the user's preferences on
  their own server, which go with the token. When SA ends a playback
  (an admin's stop, an idle sweep, a grant revoked), SB ends its own at
  once and the device is told. A device in a direct play that
  reconnects is not held to SA's strangers' cap, and its relay token
  after the play is not counted as a guess. The federation limits have
  a ceiling as well as a floor. SA checks a token as it is redeemed: once
  only, from the endpoint it was minted for, while its pair and grant
  are live, for what plays; a bad one counts as a stranger's guess. Its
  session reaches that one item's playback and nothing else, and SA's
  restart, a revoked grant or an unpairing ends it. SA counts each play
  as its token is redeemed, direct or proxied, and SB counts the plays
  it carried: `federation_peerList` gains `directHere`, `proxiedHere`
  and `proxiedThere`, and the Federation page shows them (migration
  0053). Two of SB's users playing through it at once never end each
  other's plays. The federation limits (sync pages and items, cached
  items, walk reuse, streams per connection, the image and assertion
  bursts, play tokens per user and per server) are settings now, under
  `federation`, shown in Settings › Experimental with advanced settings
  on; the defaults are as before.
- The Federation pages follow the design (P8-01–P8-04). Pairing looks
  the invite up first: the dialog shows the other server's name and
  fingerprint, for its admin to read theirs, and pairs only then; it
  then offers this server's libraries to share, or Skip. An invite used
  or expired says one thing: ask for a new one. Each paired server has
  its own page, opened from its name: a switch per library shared with
  it (turning one off asks first), what it shares here with its items,
  artwork, revision and freshness, the week's plays each way, its state
  (offline since when, a library it stopped sharing, plays passed on
  through it, an identity refused) and Unpair. Admin API:
  `federation_lookUp` and `federation_peerDetail` (migration 0054: a
  pair's last seen and refused identity, a cached library's revision,
  plays by the day, and libraries withdrawn). A paired key that says
  hello under another server id is still refused every time, and now
  kept so its page says so.
- Client protocol, for an app that names the experimental `federation`
  feature, and no `PROTOCOL_VERSION` change: `RemoteHints { id }` and
  `RemoteGrant { id }` on the user's server, `RedeemPlayToken { token }`
  on the paired server (whose session may also `Logout`), the new error
  `OriginOffline`, an optional `capabilities` on `StartPlayback` that
  plans the playback and its re-plans for those capabilities in place of
  `Hello`'s (left out, as before), an optional `onward_share` on
  `StartPlayback`, `ChangeQuality` and `ChangeSubtitle`: the share of
  its own uplink a server playing on to its device has, which the plan
  keeps under as under the server's own, and the event `PlaybackEnded {
  handle, error }`. Federation protocol: `AssertUser` gains an optional
  `preferences`. SDK: `Session::remote_hints`, `remote_grant`,
  `start_remote_playback` (direct, else proxy mode),
  `start_proxied_playback`, `RemotePlayback`, `RemoteMode` and
  `SdkError::OriginOffline`. PROTOCOL.md's "Playing a paired server's
  item" has the wire.
- Experimental, and off by default, as pairing is: one search result
  per title across servers (P8-05). For an app that names the
  `federation` feature, a film or show on this server and on a paired
  one (the same TMDB, IMDb, TVDB, MusicBrainz or Plex id; an episode by
  its show's, season and number) is one hit, this server's copy, with
  the others as "also on"; without one here, the copy the user plays
  from, else the one last played, else the first online. Titles without
  those ids are never merged. Each hit, and an item, says its copies in
  Play from order and the copy that plays, and the user's Play from
  choice is kept per title (migration 0055,
  `federation_play_from`). Counts after merging are approximate. Plex's
  search is asked for its hits' ids (`includeGuids=1`). An app that
  does not name the feature is answered as before, with this server's
  own results alone.
- Client protocol, for an app that names the experimental `federation`
  feature, and no `PROTOCOL_VERSION` change: `Search` is answered
  `SearchHits`, its items `SearchHit { item, origin, also_on, play_from }`;
  `Item` gains an optional `copies { origin, also_on, play_from }`; and
  `SetPlayFrom { title, from }`, answered `Done`. SDK:
  `Session::search_hits`, `set_play_from` and `ItemDetail.copies`;
  `Session::search` gives the hits' items. PROTOCOL.md's "One result per
  title" has the wire.
- Experimental, as pairing is: a paired server's items download
  (P8-07). Sharing a library includes downloading from it, with no
  switch of its own. The device prepares a `fed:` item's download on its
  own server (SB), which has the other (SA) make the file as for SA's
  own users, for the device SB names, and keeps the record under its own
  id (migration 0056, `federation_downloads`): status, cancel and the
  Downloads screen work as for SB's own items, offline watch and plays
  go to SB, and a followed playlist downloads SA's tracks. The bytes
  come straight from SA when the device reaches it, else through SB,
  which writes none of it. Off SA's LAN a read takes one of SA's 4
  places for download reads, apart from its plays' WAN streams and
  shares. A revoked grant or an unpairing cancels SA's download; SB's
  record stays `Ready`, marked `no_longer_available`, when the file was
  made, so the device keeps it, and is `Failed` with the new cause
  `no_longer_available` when it was not. SA holds a pair's download
  tokens to `federation { download_tokens_per_user = 200;
  download_tokens_per_server = 2000; }`, apart from play tokens, in
  Settings › Experimental with advanced settings on; SB ends its session
  for a download once it is made, so a playlist of hundreds of tracks
  downloads whole, and a download session lives three days at the
  most.
- Experimental, as pairing is: subtitle search on a paired server's
  items (P8-07). SB passes its user's search, download and removal to
  SA, with the user's SDH and forced choices; SA searches with its own
  sites and keeps the file, for everyone. Every user of SB's together
  gets one daily limit on SA, `subtitles { daily_limit_per_peer = 40; }`
  (0 for no limit), counted under the pair and never under its users;
  SB holds each of its users to its own limit per user first. Either
  limit is held from its check to its count, so downloads at once never
  pass it. SA's Settings › Subtitles shows each paired
  server as one row, "Bob's server: 12 of 40 today", and never names
  its users; admin API `subtitle_usage` gains `dailyLimitPerPeer` and
  `pairs`. SA paces a pair's subtitle asks, `federation { subtitle_burst
  = 20; }` then one every 10 s. The new limits are in Settings ›
  Experimental with advanced settings on.
- Client protocol, for an app that names the experimental `federation`
  feature, and no `PROTOCOL_VERSION` change: `DownloadOptions` and
  `PrepareDownload` gain an optional `device { platform, capabilities }`
  (read only from a paired server's download token's session);
  `RemoteGrant` gains an optional `download` and `RemoteGranted` says SA's
  `download`; `DownloadFailure` gains `no_longer_available`, and
  `DownloadInfo` an optional `no_longer_available`; and
  `SearchSubtitles`, `DownloadSubtitle` and `RemoveSubtitleDownload`
  take a `fed:` id. Federation protocol: `AssertUser` takes `scope`
  `download` with an optional `download`, and the new
  `search_subtitles`, `download_subtitle` and `remove_subtitle_download`
  are answered `subtitle_results`, `subtitle_downloaded` or `failed`.
  SDK: `Session::remote_download` and `RemoteDownload`; the download
  manager reads a `fed:` download from SA when it can. PROTOCOL.md's
  "Downloading a paired server's item" and "Subtitles for a paired
  server's item" have the wire.
- Experimental, as pairing is: federation's security review (P8-06).
  What each server now holds a paired server to:
  - Connections on `spoolframe/federation/1`: at most 4 at once from one
    pair's key and 64 from every pair's, apart from the strangers' cap;
    one past either is closed `BUSY`, where a pair's connections had no
    cap. A connection answers 16 streams at once; one pair is answered
    at most four connections' streams of requests at once (64 with the
    default `max_streams`), every pair 256, and the strangers 16 of
    their own; one more is reset `BUSY`. A request's work ends with its
    connection, so closing and connecting again leaves no sync, walk or
    lookup behind. The work and the reply's sending are given the
    asker's wait less 5 s: past it the answer is `unavailable`, and a
    peer that takes none of its reply has the stream reset `STALLED`. A
    sync's pages are made as they are sent, and every snapshot of one
    walk is the one copy of it.
  - Sessions on `client/1`: an endpoint SA knows only by a paired
    server's sessions holds at most 4 client connections at once, one
    pair's endpoints 128 together and every such endpoint 256; one more
    is closed `BUSY`, where one session let a paired server open as many
    as it liked. Redeeming a token keeps every connection of the device
    counted under these caps; a token redeemed on a connection they have
    no room for is answered, then that connection takes no new stream
    and is closed `BUSY` once its streams end (at most 2 s), and the
    device connects again when there is room. Their requests at once
    are held to 4 per connection the caps allow, 512 for one pair's
    sessions and 1,024 for every pair's, resource streams included; each
    runs to its end, whole, within its kind's wait plus 30 s, though the
    connection closes. A device in sessions of two pairs counts in both
    pairs' shares. Local users' devices are as they were.
  - Play sessions: a pair holds at most `federation {
    play_sessions_per_server = 200; }` at once (Settings › Experimental
    with advanced settings on), and the server 10,000 in all; past them
    a token is refused `Unavailable` and is not used up. A play session
    with no playback open ends an hour after it opened.
  - Tokens and sessions follow the pair, its grants and its key: a
    token used up just before its grant is revoked, its pair unpaired or
    its pair's new key confirmed opens no session, and each use of a
    session checks its pair and grant again. A token, and a session, are
    held to the library their item is in now: once the item moves to
    another library, even one also shared, its old tokens open nothing,
    and its sessions end when the catalog is replaced, or as one starts
    a playback or a download, begins a download read, or changes the
    item's subtitle timing (`SyncSubtitle`, `UseOriginalSubtitleTiming`,
    `SetSubtitleOffset`, which change what everyone is served), whether
    or not the app's `Hello` names the feature.
  - Confirming a pair's new key ends what the old key held: its tokens,
    the sessions it opened in proxy mode, the connection this server
    plays the pair's items through, this server's replication connection
    to it (the replica dials the new key at once), its connections that
    were registering as the confirm committed, and its friend tier on
    the relays. A device's own tokens and sessions stay. Every
    connection to a pair is bound to the key it was dialled at: a dial
    answered as the key moves keeps nothing, a sync read from the old
    key writes nothing, and a request is answered only while the key it
    came on is the pair's. A pair's key that answers under another
    server id is refused before anything is sent or kept.
  - Relays: the main server tells its relays at once when a pair is
    unpaired or moves to a new key (a new `AccessRevoked` frame on the
    relay-access connection); the relay forgets that key's answer,
    rechecks what it carries, and cuts the key at its next recheck even
    while the main server cannot be asked, for an hour at most or until
    a fresh answer comes. A pair's relay on a host that is not public
    (an address `network.wan` would refuse, `localhost`, or a local
    name such as `.lan` or `.home.arpa`) is dropped, as it is kept and as
    it is dialled or handed to a device.
  - Held keys: a key the admin rejected is refused for a day but no
    longer takes one of a pair's four places for new keys, so rejecting
    a stranger's four keys makes room for the pair's own at once.
  - Syncs: a sync is held to its items' metadata as SB caches it,
    `federation { sync_max_metadata_mb = 1024; max_cached_metadata_mb =
    2048; }` for one library's sync and one paired server's cache; SB
    stops reading at the page that passes it and keeps its cache as it
    was, and writes a whole sync 100 items at a time. SB gives a request
    its own wait from opening the stream (15 s for most, 60 s for an
    image, 600 s for a sync's first page), a dial and its `hello` 30 s,
    and one pair's sync 30 minutes, where it waited for ever on a server
    that never let a request through. SB syncs up to four pairs at once,
    each apart from the others and from its upkeep; a failed dial or
    sync waits 30 s, twice as long each time to 30 minutes, counted from
    the failure. SA paces a pair's syncs answered with a whole library,
    and those naming a cursor older than the last it gave, a burst of
    16 and then one every ten minutes; past it such a sync is
    `unavailable` before anything is walked. Items whose ids are not
    their origin's own (`fed:movie:x`) are dropped from a sync.
  - Browsing a paired server's hierarchy reads at most 60,000 items and
    48 MiB of their metadata at once (a 50,000-track music library
    browses whole); past that, `Item` answers `ReplyTooLarge`, counted
    before any body is read.
  - Reads and images: a proxied play's read is held to what SB's own
    reads answer, and SA's answer longer than asked, than 16 MiB or than
    the file fails the read. An image's reply is refused once it says it
    is longer than 16 MiB and 64 KiB. SB keeps each image as a file of
    its own, written and counted at most four at a time on work a
    cancelled fetch does not stop, and sweeps every ten minutes the
    files no record names.
  - What a pair learns and can forge: an assertion no longer says its
    user's display name (`AssertUser.display_name` is sent empty). A
    paired server's name keeps no control character, and a server id
    refused is logged escaped, so neither forges a line in the log. A
    paired server's user's play or hide of its item no longer takes a
    local title's external id.
  - What old apps and MCP see: an app that does not name the
    `federation` feature is told `NotFound` for a paired server's image,
    as for its items; MCP's tools refuse a `fed:` item id as not in the
    library.
  - Downloads: SB keeps a paired server's download by that server and
    its id together (migration 0057), so the same id from two servers is
    two downloads. A download token being redeemed holds its place under
    the download token limits. SA keeps at most 2,000 of one pair's
    users' downloads, and SB at most 1,000 of one user's from one paired
    server; past them those used longest ago go, in the same write that
    adds the new one, and a download asked for again takes no room.
  - Subtitles: a paired server's users leave half of the subtitle site
    account's day, and never fewer than five downloads, for this
    server's own users, and their searches that reach a site are held to
    ten a day for each download of `daily_limit_per_peer` (in memory: a
    restart forgets them). A download counts against its downloader's
    daily limit, a pair's or a user's, local users' too, as the site
    grants it (for SubDL, as its file comes), so one cancelled or failed
    after that, or kept too late, still counts for 24 hours; that count
    is in memory until the download is kept, and a restart forgets it.
    The admin usage view counts what the limits count, those granted and
    not kept yet too. A paired server counts its user's download on work
    of its own, so a request cancelled once the pair is asked is still
    counted; and a pair's download of a result kept already counts under
    the pair, as the paired server counts it under its user, which
    cannot tell it from a new one. A download counted and kept is never
    failed for its track: the item's tracks are read in the transaction
    that keeps it (or removes one), not after, and two at once on one
    file give it its tracks in turn, so a download kept at the same
    moment from the other site is never left out. The file and its
    record are kept on work of their own within 30 s, so no file is left
    that the limit does not count. A download whose request was
    cancelled before OpenSubtitles answered, or that the site failed on
    or answered unreadably, is uncertain: it counts as spent for 24 hours
    or until the site next reports the account's counts, and comes off
    what the site said is left before the reserve is checked. Five of
    one pair's uncertain downloads keep only that pair back
    (`QuotaExhausted { whose: user }`); other pairs and local users go
    on.
  - `federation_refresh` needs a recent sign-in, as every other change of
    a pair's does.
- `network.wan` takes no address that is not on the Internet: a
  documentation (192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24,
  2001:db8::/32), protocol-assignment (192.0.0.0/24), benchmarking
  (198.18.0.0/15) or NAT64 (64:ff9b::/96) address is now refused, as a
  private one was: a `static` entry or a typed `public_ip` in them fails
  the config's load, naming the range, and one looked up or given by the
  router is not used. The server publishes none of them, relay NAT
  discovery and a paired server's relays drop them, and a device on one
  counts as on the LAN for the uplink budget. A config that used one of
  these as a stand-in public address must name a real one.
- `spoolframe-server invite create --role` is optional: a consumer's if
  left out, as the server's default was; a `federation` invite takes
  none.

- A download's status says its expected size. `DownloadStatus` answered
  without `expected_size`, so a client that only polled it never learned
  the size to show before the file was ready; only `PrepareDownload` said
  it. The server keeps the size it estimated (a nullable column, so
  downloads from before have none) and says it in both. No protocol
  change: the field was already in `DownloadInfo`, optional. SDK: the
  manager takes the size from a status too, and keeps the one it knows
  when a reply has none.
- A forced subtitle downloaded from a subtitle site is a forced track. It
  played as the whole dialogue before, as the download did not keep
  that it is forced. Downloads from before stay full tracks.

## 0.14.4 (2026-10-21)

- Invite lookup before joining. `LookupInvite` is a new pre-auth request,
  behind the feature `spoolframe:invite-lookup`, the first feature listed
  before sign-in. It answers `valid` (the kind, the role, when it
  expires and the inviter's display name), `expired`, `used`, `revoked`
  or `no_match`. A lookup counts against the same five guesses as a
  redemption, and `no_match` uses one. Joining still answers `Invalid` for
  both revoked and no-match codes. SDK: `Client::look_up_invite(link)`,
  `Client::look_up_invite_code(endpoint_id, addrs, typed)` and
  `parse_code`. An app enables it with `Features::invite_lookup`.
- `Hello`'s answer says whether the server is invite-only
  (`ServerInfo.invite_only`; true when a server before 0.14.4 sends
  none). SDK: `Client::lan_servers()` lists the servers on the local
  network, and `Client::lan_server_info(endpoint_id)` asks one for its
  name, fingerprint, versions and `invite_only` before joining.
- A failed download says why. `DownloadState::Failed` gains `cause`:
  `no_space` (with the bytes still to free), `server_stopped_converting`,
  `source_missing`, `network` or `other`. The server keeps the cause
  (migration 0043), so it is still sent after a restart. A failure from
  an older peer reads as `other`. SDK: `DownloadPhase::Failed` gains
  `cause`, so a match on `Failed { reason }` needs a `..`.
- A prepared download says how large it will be: `DownloadInfo` gains
  `expected_size`, and the SDK's `LocalDownload` keeps it next to `size`.
  Films and episodes use the same estimate as `DownloadOptions`. A track
  uses its file's size, or the AAC rate over its length when it is
  converted.
- SDK: an offline album lists every song (`OfflineAlbum.tracklist`, each
  `AlbumTrack` saying whether it is on the device) and how many there are
  (`total_tracks`). An `OfflineTrack` says which of this user's downloads
  hold it (`held_by`): the track, its album, its artist, a playlist or
  Liked.
- A subtitle search result says whether it is forced
  (`SubtitleResult.forced`, from OpenSubtitles; SubDL does not say). A
  result from an older server reads as not forced.
- Subtitle search results follow the asking user's preferences. Right
  after a hash match come the forced preference, then the SDH preference,
  then rating and downloads. `SdhPreference` gains `only`, and the new
  `SubtitlePreferences.forced` takes the same four values. The two "only"
  choices remove the other results. With the default preferences, SDH
  results now come after plain ones. An older build reads `only` as
  `accept`.
- Settings › Subtitles shows the last 24 hours: each site's downloads
  by this server and, when the site said, its account's count and when
  it resets, and each user's downloads against their daily limit (admin
  API `subtitleUsage`; migration 0044).
- Open source licenses has a "Run by the server" group: FFmpeg 9.0.1
  (GPL-3.0-or-later, as nixpkgs builds it), libplacebo 7.360.1
  (LGPL-2.1-or-later) and Tesseract 5.5.3 (Apache-2.0), each run as a
  separate program.
- iroh 1.4.1 and noq 1.4.0, with their bug fixes.
- rustdoc builds every library crate with no warnings.

## 0.14.3 (2026-10-21)

- Security: dependencies with known advisories are updated. rustls
  0.23.46 (RUSTSEC-2026-0346 to -0349: TLS secrets in `Debug` output,
  data sent after an ECH rejection, a 1 GiB allocation before
  authentication, a downgrade to classical key exchange), rustls-webpki
  0.103.16 (RUSTSEC-2026-0382: distrusted intermediates accepted),
  webpki-roots and webpki-root-certs 1.0.10 (RUSTSEC-2026-0381, -0383:
  distrusted emSign roots), and zip 9 (RUSTSEC-2026-0367 to -0369, all in
  `extract`, which the server never calls: it reads a subtitle archive's
  entries itself). An archive entry whose name is not UTF-8 is now a bad
  archive.
- OpenTelemetry 0.33 (tracing-opentelemetry 0.34) and reqwest 0.13.
  Exported traces, metrics and logs are unchanged, and log records still
  carry their span's trace and span ids. reqwest 0.13 checks
  certificates with the system's roots: the Docker image's
  (`SSL_CERT_FILE`) or the host's. Sign-in providers (OpenID Connect)
  are reached through the same reqwest, so reqwest 0.12 is out of the
  build.

## 0.14.2 (2026-10-21)

- The `Mobile` profile is now HEVC 1080p at 4 Mbit/s. At the same rate,
  HEVC looks better than H.264, and the phones it is for decode it in
  hardware. A new profile, `Mobile (H.264)`, is listed after it. It is
  `Mobile` as it was, for devices that play H.264 only. On a server
  where `Mobile` is still as shipped, its copies move to
  `Mobile (H.264)` and are not made again, and on-demand requests for
  `Mobile` ask for their items again, in HEVC. A `Mobile` the admin
  edited is not changed. The server encodes HEVC only with a GPU or an
  ffmpeg that has libx265: without one, a `Mobile` copy fails, as `TV`
  and `Compact 4K` copies already do.
- Download options list only the profiles whose video codec the device
  plays, from its `Hello` capabilities, or from its class when it sent
  none. Preparing a download in another profile is refused with
  `InvalidInput` ("this device does not play hevc"). Before, an HEVC
  file could be downloaded to a device that cannot play it.
- `DownloadOptionsInfo` gains `estimates`, one per option, `Original`
  first and then each profile in `profiles`' order:
  - `size_bytes`: about how large the file is, with every track. It is
    the item's own size when its video is kept, else the converted
    video's rate (at most the file's own) plus the rest of the file's
    rate, over its length. `None` when the length is not known.
  - `readiness`: `ready` when nothing is converted or the server
    already keeps the conversion, else `converts_first`.
  Films and episodes only: a track's options have none. A server
  before 0.14.2 sends none, and the field decodes as empty. The
  protocol version is still 15.

## 0.14.1 (2026-10-21)

- SDK: a downloaded file belongs to the device, not to a user. Two
  profiles that download the same film, episode or track share one
  file. Each profile holds it, with its own watch state, and it goes
  when the last one lets go. Tracks kept from listening are one per
  track and device, and every profile may play them. 0.14.0's per-user
  downloads are moved when the client opens, and copies of the same
  file are merged.
- SDK: a profile whose PIN is asked for on this device stays locked
  offline (PX-60). `Downloads::set_profile` says whose downloads the
  views and events show. A locked profile shows none, and its
  downloads are `SdkError::ProfileLocked`, until one of these unlocks
  it:
  - `Downloads::unlock_offline(pin)`, checked against the PIN that last
    unlocked it online on this device;
  - `Downloads::unlock_offline_by_owner()`, after the app checks the
    device owner (Face ID, Touch ID, the passcode).
  After 3 wrong PINs each next one waits. After 10, the profile stays
  locked until it is unlocked online. The setting is per profile and
  per device: a profile left open on its owner's phone stays open
  offline. New error `SdkError::NoOfflinePin`.
- SDK: a track played direct is read ahead whole from its first read,
  so it is in the cache before it has played to its end. The player's
  reads then come from what is on the device. A track skipped after it
  arrived whole is kept.
- SDK: `Downloads::space().used` counts the downloads' files. Before,
  it was always 0.
- SDK: a download the server is still converting no longer holds up
  the ones behind it. An album started during an episode's conversion
  downloads meanwhile, and its tracks download in the album's order.
- Server: in an Apple download, a subtitle from OpenSubtitles (or any
  subtitle file named with a two-letter language) now carries its
  language. Before, MP4 dropped two-letter codes. The subtitle that
  playback picks for the viewer is the file's only default track.
  Before, the file kept its own default flags.

## 0.14.0 (2026-10-20)

- The All playlist opens quickly on a large music library; before, a
  page of it could take longer than a client waits, and timed out. Its
  tracks are listed once a minute, not at each page and play, so a
  newly scanned album shows in All within a minute.
- Downloads groundwork (PX-38): the copy pool now always runs, for
  downloads, and Server › Optimized always lists it. The
  pool can make a download's copy in original quality for a device
  class (Apple or Linux): the video copied as it is where the class
  plays it, and only the audio the class cannot play converted. A
  `max_size_mb` of 0 is now always refused.
  The server writes download files (not yet asked for by any client):
  the film as it is when the device plays it and every track is
  chosen, else a remux of only the chosen tracks, from the film and any
  converted tracks, with chapters; MP4 with `mov_text` subtitles for
  Apple, Matroska for Linux. Picture subtitles in an Apple file are
  read as text when the viewer prefers text, else left out; never
  burned in. Each file has a SHA-256; the same request from two users
  is one file. Files are kept in `downloads.dir` (the optimized dir's
  `downloads` by default) within `downloads.max_size_mb` (64 GiB), a
  new one waiting when it is full, and go when every download of them
  is cancelled or a day after their last read; only files named as the
  area names them are ever removed. `downloads.dir` and `optimized.dir`
  are refused when one is the other, the pool sits in the area, or
  either is, holds or sits in the server's caches, subtitle sync's
  files, the transcode scratch, the subtitles' text or a Plex path
  mapping's media: their sweeps would remove files not theirs. A file
  sent as it is whose media file changed fails, at its next read or at
  start, rather than send other bytes. Which user prepared which file,
  the tracks it carries and the media file's stamp are kept in the
  database (migration 0040), so a restart writes no ready file again;
  nothing lists it for an admin. With
  binge-ahead off, binge-ahead copies left unmade are dropped at
  start.
  Clients ask for downloads with the `spoolframe:downloads` feature: the
  `DownloadOptions`, `PrepareDownload`, `DownloadStatus` and
  `CancelDownload` requests, the `DownloadChanged` event, the `download`
  resource read (resumable from any byte, over relays too) and the
  `DownloadNotReady` error. Only iPhone, iPad, Mac and Linux clients
  download; a tvOS or web client, or one without the feature, is
  refused. `DownloadStatus` answers each id alone: those the user has
  in `downloads`, the others in `gone`. A connection is told of a
  user's downloads only while a session of theirs on it is live.
  `SyncOfflineWatch` (`OfflineWatchSynced`, an `applied`, `older` or
  `not_tracked` per entry; an item no longer served is `not_tracked`,
  never a failed batch) takes in what a device watched offline:
  newest wins, the device's clock set right by the server's, watched
  judged by the server's rules and the item's credits.
- Music offline (PX-51), with the `spoolframe:music-downloads` feature
  on top of `spoolframe:downloads`: `PrepareDownload` and
  `DownloadOptions` take a track. In `original` quality the file is sent
  as it is when the device plays it (a FLAC byte for byte on Apple and
  Linux), remuxed when only its container is the problem, else
  converted in the copy pool: lossless as ALAC (Apple) or FLAC (Linux),
  lossy as AAC 320. The new `aac256` source is AAC at 256 kbit/s (a
  lossy file at about that rate or less is sent as it is). Converted
  files keep their tags and cover, and a second device of the same
  class encodes nothing. `MusicDownloadChanges` says what a followed
  artist, playlist or Liked holds now, against a cursor (whole sets:
  nothing logs what left them); the cursor keeps what was not asked
  about, so an ask about one followed thing keeps the others'. `SyncOfflinePlays` records plays made
  offline once each, counted by the server's rules, and Liked changes,
  newest winning. Migration 0041 keeps when each track was last liked
  or unliked. The new `LikedChanged` event (no fields) goes to the
  user's own connections that listed the feature (while a session of
  theirs on the connection is live) on every like and unlike, so a device that downloaded Liked asks again; a peer without
  it ignores it as an unknown event.
- The client SDK tells every regular feature a server listed:
  `Session::server_features()`, the names from `LoggedIn` or `WhoAmI`,
  including ones this SDK does not know and ones the app did not list,
  for an app's per-server feature list. What the session may use is
  still `Session::features()`.
- The client SDK downloads (PX-38): `ClientOptions::downloads_dir` (none
  by default; `ClientOptions` is no longer `Copy`), `Features::downloads`
  (`spoolframe:downloads`), `Session::download_options`,
  `Client::downloads()` (`Downloads`: `start`, `pause`, `resume`,
  `cancel`, `delete`, `retry`, `list`, `get`, `run_until_done`, `space`,
  `set_free_space`, `record_position`, `set_watched`, `sync_watch`) and
  `Client::download_events()` (`DownloadEvent::Changed` /
  `Removed`). A download (`LocalDownload`: the item, an episode's show
  and season, markers, artwork files, tracks, `phase` — `Preparing`,
  `Transferring`, `Paused`, `Done`, `Failed` — and once done its
  `file_path` and `file_url`) is kept in
  `<dir>/<server>/<user>/<key>/` with its `manifest.json`, so `list`
  needs no server. A manager task the client owns follows the server's
  `DownloadChanged` events and `DownloadStatus`, reads the file in
  8 MiB pieces, goes on from the last saved byte after a cut or a crash,
  checks the SHA-256, and tells the server it finished. Where the user
  got to offline is sent with `SyncOfflineWatch` when a session of
  theirs is made or found, and with `sync_watch`. New errors:
  `SdkError::DownloadNotReady` and `SdkError::Downloads`. The server
  counts the bytes download reads send (`Downloads::sent`).
- The client SDK's music offline (PX-51): `Features::music_downloads`
  (`spoolframe:music-downloads`, which needs `downloads`).
  `Downloads::start_music(session, MusicTarget)` downloads a `Track`,
  an `Album`, an `Artist` (it follows new albums), a `Playlist` or
  `Liked` (they stay in sync); `remove_music`, `music_downloads`
  (`MusicDownload`: its tracks, how many are here, bytes) and
  `music_tracks`. Each track is one file per quality, held by every
  download covering it and deleted when none does. What followed
  downloads hold is asked with `MusicDownloadChanges` each time a
  session is made or found, and compared here. While connected, music
  downloads follow edits too: a downloaded playlist's
  `PlaylistChanged` or `PlaylistGone`, or `LikedChanged`, asks about it
  2 s later (a burst of edits is one ask), and every followed download
  is asked about every 15 minutes, for an artist's new albums. Every
  ask, of one or of all, sends the cursor kept and keeps the one given,
  so an unchanged set costs nothing after an ask about another. Tracks
  played whole are kept from listening, as they were streamed (direct
  reads or a progressive conversion; nothing of a track skipped), in a
  cache under `DownloadSettings::cache_max_bytes` (2 GiB by default; the least
  recently played go first; downloads never count) that `clear_cache`
  empties; a kept track downloaded in the same quality moves to the
  downloads with nothing fetched. `Downloads::settings` and
  `set_settings` (`DownloadSettings`: `music_quality` —
  `MusicQuality::Original` or `Aac256` — `allow_cellular`, off by
  default, and the cache's cap), `set_network(NetworkKind::Unmetered |
  Cellular)`: on cellular, unless allowed, every download waits and
  goes on on Wi-Fi. `offline_music(server, user)` (`OfflineMusic`:
  artists, albums and playlists made from what is on the device, each
  `OfflineTrack` marked `OfflineMark::Download` or `Kept`) needs no
  server. `record_play` and `record_like` keep what was played and liked
  offline, sent with `SyncOfflinePlays` (also by `sync_music`). `list`
  now lists films and episodes only.
- Optimized versions keep tracks, not whole files (PX-37). Each
  converted stream is a file of its own: one video file per video plan,
  one file per converted audio track. Tracks kept as they are, the
  subtitles, chapters and fonts are always read from the film. One
  converted track serves every copy that needs it: a DTS track made
  E-AC-3 for an Apple download is the same file `Mobile` plays, and a
  4K film whose video is kept stores its audio alone. A copy is muxed
  as it is read, which encodes nothing; it always plays remuxed, never
  by range. Editing a profile outdates only its video file. The budget
  and eviction (outdated first, then what only binge-ahead copies use,
  then the least recently used) count track files; a track goes with
  the copies made with it. Server › Optimized shows what each copy
  stores and what it shares. **Upgrading drops the copies 0.13 made**:
  they are a cache, and their files in `optimized.dir` are removed at
  the first start; they are made again when asked for.
- Optimize on demand (PX-37). An admin asks for a film, an episode, a
  season, a show or a library to be optimized in a profile: Optimize…
  on its page, or `optimizedRequestPut` in the admin API. Its tracks
  are made in the pool behind live playback, downloads and binge-ahead,
  and yield to live playback as every track does. A season, show or
  library request is a kept rule: the episodes and films it gains later
  are made too (looked for every hour and whenever the catalog
  changes). A request is pinned or not: a pinned copy is never evicted
  while its request stands, and a pin is refused, saying why, when the
  pinned requests are expected to pass `optimized.max_size_mb`.
  Deleting a request unpins its copies; they stay, evicted as any
  other. Editing a profile's video makes its requests' copies again.
  Server › Optimized lists the requests with how far each is, a pin
  switch and Delete, and marks pinned copies. The admin API has
  `optimizedRequestPut`, `optimizedRequests`, `optimizedRequestPin` and
  `optimizedRequestDelete`; `optimizedOverview` lists `requests`, a copy
  says whether it is `pinned`, and `optimizedProfilePut` says how many
  items it `requeued`. The requests are kept in migration 0039.
- **`optimized.enabled` is now `optimized.binge_ahead`**, with no
  alias: a config or a runtime layer that still sets `enabled` is
  refused at start, naming the new key. It only turns binge-ahead on
  (off by default). Playback now always plays from the copies there
  are, whatever it says, and the pool always runs. The setup wizard's
  step says what it does: make the next episode ahead while someone
  watches.
- A device that connects again right after being signed out (a revoked
  session, a password reset) keeps its new connection: signing a device
  out now closes only its signed-in connections, not one it opened since
  to sign in again.
- `spoolframe-probe`'s stranger-cap check tries a connection again when
  the server's BUSY close was lost and a stateless reset came instead,
  rather than failing a server that refused the connection as it should.
- The client SDK's `Client::close` waits for the addresses its
  connections reached to be saved, so one reached just before an app
  closes is not lost.

## 0.13.1 (2026-10-20)

- Optimized versions (PX-37) are now off by default.
  `optimized { enabled = true; }` turns them on, and so does the setup
  wizard's Playback step or Settings › Playback (after a restart). With
  them off the server keeps no copies, makes none ahead, and the Server
  › Optimized page says how to turn them on. A pool that is on cannot
  have the state directory, or a directory that holds it, as its `dir`.

## 0.13.0 (2026-10-20)

- Optimized versions (PX-37): converted copies the server keeps and
  plays from. It keeps profiles (`Mobile`, `TV` and `Compact 4K` to
  start with) and the copies made in them. A new
  `optimized { dir; max_size_mb; }` section says where the copies are kept (`state_dir/optimized`) and
  the most they may take (100 GiB). A copy holds the video converted,
  every audio track (AAC, AC-3 and E-AC-3 as they are, the others in
  E-AC-3) and every subtitle and font in the file. The server makes
  copies one at a time with what the encode budget has spare, and a
  live playback that finds the budget full takes the copy's place: the
  copy starts over later. A copy a stopped server was making starts
  over at the next start. Over `max_size_mb`, outdated copies go first,
  then `ahead` ones, then the least recently used; a copy being read
  stays. Downloads (PX-38) will ask for copies in a profile.

  Playback uses the copies: a plan that would encode the video plays a
  ready copy instead, directly or remuxed, when the copy fits. It
  fits when its range is the plan's (SDR where the plan tone maps), it
  is no shorter than the height next under the encode's (1080p: 720p),
  and planned as the film it needs no video encode: the device decodes
  it and takes its size, and its bitrate is under the quality and the
  link. A seek in it answers at once. A copy of the file as it was
  before it changed is not played. Where no copy fits but one holds the
  picked audio already converted (a DTS track made E-AC-3), that track
  is read from the copy beside a live encode of the film's video. An
  `Auto` playback over HLS is still a ladder, which may take its audio
  from a copy. Server › Playback shows the copy a playback plays from
  and its tracks (`made.copy` in the admin API). Nothing changes on the
  wire: the plan's track numbers are the film's.

  Binge-ahead: while someone watches an episode whose playback encodes
  its video (a remux or an audio-only conversion does not count), the
  server makes a copy of the show's next episode with that playback's
  plan (codec, height, bitrate, tone map), tagged `ahead`, so the next
  episode looks the same and plays from the copy with no live encode.
  It starts once the episode's encode has caught up (its read-ahead
  full, or the episode encoded to its end), with what the encode budget
  has spare; a live playback takes its place. `ahead` copies wait
  behind every copy asked for in a profile. Each viewer has one: a
  newer one replaces one not yet started. One not yet made for a show
  its viewer has not played for a day is dropped (stopped, if being
  made); one made stays until evicted. No copy is made after a show's
  last episode, a special, or a film. An episode played from its
  `ahead` copy asks at once for the next one, made like that copy, so
  a whole binge plays from copies, one episode ahead; a playback from
  a profile's copy asks for none.

  A new Server › Optimized page shows the pool's space against its
  budget, the copy being made with its progress and time left, and
  every copy (its item, its profile or `ahead`, outdated or not, its
  state, size and last use), each with Delete; a copy being read goes
  when its reader is done. It adds, edits and removes profiles (codec,
  height, bitrate in Mbit/s). An edit that changes a profile's video
  says how many of its copies it outdated and offers "Delete them now".
  The admin API has `optimizedOverview`, `optimizedProfilePut`,
  `optimizedProfileDelete`, `optimizedOutdatedDelete` and
  `optimizedCopyDelete` for it, for admins only.

- Liked and All (PX-53) have new built-in covers: a heart and a ring,
  pictures now, not drawn shapes. Their ids are `image:tile/liked/2`
  and `image:tile/all/2`, so apps load the new ones, not their cached
  copies.

- Playlist shuffle is stable: the server shuffles a playlist once each
  time shuffle is turned on, and keeps that order while shuffle stays
  on. Repeat All plays the same shuffled order again, not a new one,
  and so does playing the playlist again after its end. Turning
  shuffle on part way through starts the shuffled order at the entry
  playing, so the whole rest of the playlist is ahead (before, the
  order was random and resuming in the middle of it ended the playlist
  early). Picking an entry while shuffling still shuffles again, with
  that entry first. An entry added while shuffling goes to a random
  place among the entries not played yet, not always last. Turning
  shuffle off goes back to the playlist's order from the entry
  playing.

- Up next in a playlist, and play settings saved alone, behind a new
  regular feature, `spoolframe:playlist-upcoming` (the protocol
  version is unchanged): `UpcomingInPlaylist { id, limit }` answers
  `PlaylistUpcoming { entries }`, at most 100 entries, each the one
  `NextInPlaylist` would give next, in the shuffled order while
  shuffling and round again with Repeat All; and
  `SetPlaylistSettings { id, shuffle, repeat, skip_watched }` answers
  `Done`, saving how the user plays the playlist without playing it,
  so a shuffle or repeat button keeps the place (shuffle turned on
  shuffles from the entry playing). SDK: `Features::playlist_upcoming`,
  `Session::upcoming_in_playlist` and `Session::set_playlist_settings`.
  An app that builds `Features` with every field named needs the new
  one.

## 0.12.1 (2026-10-17)

- A relative state directory (`--state-dir .dev-state`) is made
  absolute at start, and a conversion's job links to absolute targets:
  a downloaded subtitle (PX-02), copied into the job and linked by a
  relative path, was read from the link's own directory, and every play
  with it failed at its first segment ("Error opening input files").

- SDK: a used-up subtitle quota and a server without a subtitle site
  are errors of their own, `SdkError::QuotaExhausted { whose, site,
  resets_at }` (`whose` the protocol's `QuotaOf`; `site` the site's id,
  `None` for the user's own daily limit; `resets_at` Unix seconds, when
  known) and `SdkError::NoSubtitleSource`. In 0.12.0 both reached an
  app as `SdkError::Server(message)`, its fields lost, and an app told
  them apart by the message's words: match the variants instead. An
  app that matches `SdkError` exhaustively needs the two arms. Every
  other error the protocol has for an app already had its variant;
  only the connection's own (`Malformed`, `HandshakeRequired`,
  `ReplyTooLarge`, `Unsupported`) and `Internal` are still `Server`.

## 0.12.0 (2026-10-16)

- SDK HLS bridge: a playback planned again since its URL was served
  (`Bridge::replanned`) answers 410 Gone for every HLS resource at the
  old URL, so a player still on the old plan's playlist never gets the
  new plan's playlists or segments; the app plays the new plan from
  the new URL it serves it under, as before.

- HLS: a read of a rung the playback's plan does not have is
  `NotFound`, as its media playlist already was, not `PlaybackFailed`
  ("no rung 1 in this playback"). A ladder planned again as one encode
  (`ChangeQuality` to 1 Mbit/s) met a player still on the ladder's
  playlist asking for rung 1's init: the read was answered as if the
  conversion had failed.

- A VA-API scale that shrinks a side more than 4× is made in steps,
  the picture halved until the last is within 4×. AMD's VPE (Mesa
  radeonsi 26.1.8, Radeon 890M) crashed ffmpeg on a single one: a
  2160p film's 960×528 rung (4.09×) never played.

- Breaking (config): `transcode.hardware` and `transcode.vaapi_device`,
  deprecated since PGPU-05, are no longer read. A config file or
  runtime layer that still has them loads, with a warning for each,
  and the runtime layer drops them the next time it is written. Set
  `transcode.gpus` instead: `hardware = ["nvenc", "vaapi"]` with
  `vaapi_device = "/dev/dri/renderD128"` is `transcode.gpus = [{ api =
  "nvenc"; pick = "all"; }, { api = "vaapi"; device =
  "/dev/dri/renderD128"; }]`. A `vaapi_device` alone is a `{ api =
  "vaapi"; device = …; }` entry. `hardware = "none"` is `gpus = []`.
  `"auto"`, or nothing set, is `gpus` left unset. The settings API's
  `SettingEntry` has no `deprecated` field now, and the web UI's
  Playback step no longer shows the old choice or its Convert button.
  The NixOS options `transcode.hardware` and `transcode.vaapiDevice`
  stay deprecated: the module writes them as the `gpus` they mean.

- HLS: every variant says `CLOSED-CAPTIONS=NONE`, and the SDK's HLS
  bridge adds it to a master with a subtitle menu (an older server's).
  AVPlayer lists CEA-608 captions in a copied video as one more
  subtitle option, which puts an app's menu (one entry per track) out of
  step with the player's options, so the subtitle picked may not show.

- The web UI's pages say they are dark already (`color-scheme` and
  `darkreader-lock` in the page itself), so a browser's night mode
  leaves them as drawn: Firefox for iOS's Night Mode (Dark Reader)
  repainted them.

- A show's playlists are among its seasons, with their covers. An
  item's list of the playlists holding it now carries each one's
  picture, `PlaylistRef::artwork` (an uploaded cover, else its mosaic,
  as `PlaylistSummary::artwork`), for a client that listed
  `spoolframe:playlist-art`, so a client can show a show's playlists as
  it shows seasons. The web UI does: on a show's page they are rows
  after its seasons, each with its cover, its name and whose it is,
  opening the playlist, in place of the Playlists card (a film's, an
  album's and an artist's page keep the card).
- Subtitles from OpenSubtitles on demand (PX-02, the server and the web
  UI). On a film's or an episode's page, "Find subtitles…" searches
  opensubtitles.com by the file's hash and the item's IMDb or TMDB id
  (or its title), best first: found by the hash, then by rating and
  downloads, machine-translated and AI-made last, each marked. A
  download is made UTF-8 (CP-1251 and the like detected), checked, kept
  in `state_dir/subtitles/downloaded`, and is at once an external
  subtitle of the item for every user, after the file's own; one not
  found by the hash is synced (PX-03). Its downloader or an admin
  removes it, and its result is then listed last, marked. The server
  asks only when someone does, with Spoolframe's own API key, built in,
  and the admin's account if one is set: `opensubtitles { username;
  password; languages; }`, set in Settings › Subtitles; the password is
  a `${SF_ENV_…}` reference. OpenSubtitles works with nothing set up. Searches are kept a day per item and
  language; calls are spaced out and a "wait" from the site is obeyed;
  a used-up quota is said as the account's or the user's own. An admin
  may turn downloads off per user. Behind a new regular feature,
  `spoolframe:subtitle-search` (the protocol version is unchanged): the
  `SearchSubtitles`, `DownloadSubtitle` and `RemoveSubtitleDownload`
  requests, `SubtitleTrack::download`, and the `QuotaExhausted` and
  `NoSubtitleSource` errors. SDK: `Features::subtitle_search`,
  `Session::search_subtitles`, `Session::download_subtitle`,
  `Session::remove_subtitle_download`. Admin API: `admin.subtitleSearch`,
  `admin.subtitleDownload`, `admin.subtitleRemove`,
  `admin.userSubtitleDownloads`, `admin.userSetSubtitleDownloads`, and
  `download` on `admin.subtitleTimings`' rows; CLI: `spoolframe-server
  subtitle search|download|remove` and `spoolframe-server user
  subtitle-downloads <name> [on|off]`. A subtitle of the server's own
  carried into a converted file is copied into the conversion's
  directory, and a synced or offset one is carried as it is served.
  Migration 0036 adds `subtitle_downloads`, `subtitle_download_log`,
  `subtitle_rejections` and `subtitle_download_denied`. New
  dependencies: `chardetng` (Apache-2.0 or MIT) and `encoding_rs`
  (already in the tree), both pure Rust. A new fuzz target,
  `subtitle_download`, checks a downloaded file as the server does.

- SubDL as a second subtitle site (PX-02), beside OpenSubtitles. The
  admin picks the sites in Settings › Subtitles: OpenSubtitles, SubDL or
  both (`subtitles.sources = ["opensubtitles", "subdl"]`, both if left
  out; SubDL is off without its key). `subdl { api_key; languages; }`,
  the key a `${SF_ENV_…}` reference. With both on,
  one search asks both at once and lists their results as one, each
  marked with its site (`SubtitleResult::source`); a site that fails or
  is out of quota leaves the other's results, and
  `SubtitleSearch::sources` says how each site's part went (`found`,
  `quota_exhausted`, `rate_limited`, `failed`). A result is named by its
  site and the site's id, `SubtitleResult::id` (`opensubtitles:5338574`,
  `subdl:3172974-3188291`), which `DownloadSubtitle { id, result }`
  takes; `SubtitleDownload::source` is the site's id. `QuotaExhausted`
  says which site's account ran out (`site`). SubDL's file comes as a
  zip archive: it is opened in memory with a pure-Rust reader, its size,
  entries and names checked, and its one SRT, WebVTT or ASS taken (a
  season pack's, the episode's, by its name; a pack with none named
  for it is refused rather than its largest file taken), then checked
  as any download, and synced. SubDL's hearing-impaired flag is not
  used: it is set on nearly every file. A site that fails is said in
  the server's own words, its own text only logged. A download from
  one site no longer waits for one from the other. A download stays,
  for everyone, when its site is turned off (out of `subtitles.sources`,
  or its key taken out). The daily limit per user is every site's,
  `subtitles.daily_limit_per_user`; `opensubtitles.daily_limit_per_user`,
  where a prerelease kept it, is read as it, with a warning, and written
  back under the new name. SDK: `Session::download_subtitle`
  takes the result's id. Admin API: `admin.subtitleDownload` takes
  `result`; `QUOTA_EXHAUSTED`'s data has `site`. CLI: `spoolframe-server
  subtitle download <id> <result>`, and the search lists a site that
  failed. Migration 0037 keeps a site's file id as text. New dependency:
  `zip` (MIT), read only, deflate by the tree's `flate2`. A new fuzz
  target, `subtitle_archive`, opens an archive as the server does.

- OpenSubtitles' API key is built in (PX-02): an app's key names the
  app, so it is Spoolframe's, not each server's. `opensubtitles.api_key`
  is no longer a setting; OpenSubtitles is on whenever
  `subtitles.sources` lists it, and the account (`username`, `password`)
  stays the admin's to set. A config file or runtime layer that still
  has `opensubtitles.api_key` loads as before: the key is taken out
  unread (an `${SF_ENV_…}` variable no longer set does not stop the
  server), the server warns once that it is no longer read, and it is
  gone from the runtime layer when settings are next written. The key is
  kept in the source XORed with a pad made at run time: obfuscated, not
  secret, so it is not found by `grep` or secret scanners; it is never
  logged, shown in settings, or sent anywhere but OpenSubtitles.

- Subtitle sync and offset (PX-03). A subtitle file beside a film (SRT,
  WebVTT, ASS) that was made for another release can be synced to the
  file, for every user who plays it: its cues are aligned with alass's
  algorithm to a text subtitle inside the file, in any language, else to
  the speech in its default audio, which fixes a shift, a frame-rate
  stretch (23.976 against 25) and cut scenes at once. Syncs run in the
  background, one at a time (`subtitles.sync_at_once`), with ffmpeg's
  decode of the audio and the alignment at idle priority; the speech
  found is kept per file and audio track, so a second subtitle of the
  same film syncs at once. A sync that scores too low is not used: the
  track keeps its timing and says it is uncertain. The file itself is
  never written: the synced copy and the one served (synced or original,
  with the offset) are kept in `state_dir/subtitles`, and "Use original
  timing" serves the original again. A manual offset is set on the track
  for everyone, on top of its timing, with who set it and when. A
  playback reading the track is told and reads it again, without a
  restart. Behind a new regular feature, `spoolframe:subtitle-sync` (the
  protocol version is unchanged): `SubtitleTrack::timing` on `Tracks`,
  the `SyncSubtitle`, `UseOriginalSubtitleTiming` and `SetSubtitleOffset`
  requests answered `SubtitleTiming`, and the `SubtitleTimingChanged`
  event. SDK: `Features::subtitle_sync`, `Session::sync_subtitle`,
  `Session::use_original_subtitle_timing`, `Session::set_subtitle_offset`
  and `Client::subtitle_timing_events`. Admin API:
  `admin.subtitleTimings`, `admin.subtitleSync`,
  `admin.subtitleUseOriginal` and `admin.subtitleSetOffset`; CLI:
  `spoolframe-server subtitle list|sync|original|offset`. The web UI
  shows an item's subtitle files on its Debug tab, with Sync, Use
  original timing and the offset. Migration 0035 adds
  `subtitle_timings`. New dependencies: `alass-core` (GPL-3.0, allowed
  for it alone) and `earshot` (MIT or Apache-2.0), both pure Rust. A new
  fuzz target, `subtitle_text`, reads and rewrites a subtitle's times as
  the server does.

- An item's playlists (`Item`'s `playlists`, each a `PlaylistRef`) now
  say whose each is, `owner_name`, for a client that listed
  `spoolframe:playlist-sharing`, as a playlist's summary does. Without
  it an item's page could only say "Shared with you" of someone else's
  playlist. A client that did not list the feature is sent no name.
- Playlist covers (PX-53). Every playlist now has a picture: a cover an
  editor uploaded, the same for everyone who sees it; else a 2×2 mosaic
  of the first four different album covers or posters in it, in its
  order, made on demand and never stored as the cover; one cover alone
  when it has fewer; a placeholder when it has none. Liked and All have
  fixed tiles and take no cover. Whoever may edit a playlist may set or
  remove its cover; a read-only user, and anyone for Liked or All, is
  refused `NotAllowed`. An upload is a JPEG, PNG, WebP or HEIC of at most
  20 MB and 40 megapixels, refused before decoding past either
  (`ImageTooLarge`); it is decoded by ffmpeg, confined, on one thread,
  under a memory, CPU and time limit, so a decompression bomb fails as
  `ImageUnreadable` and the server goes on; and only its centre square,
  at most 2048 px, is kept, as a JPEG the server encodes, with no EXIF,
  GPS or other metadata. Covers are kept in `state_dir/images/playlists/`
  by hash and served as artwork (`image:` ids) at every size; a file
  goes when no playlist has it, and ones left over are swept at start.
  Behind a new regular feature, `spoolframe:playlist-art` (the protocol
  version is unchanged): `PlaylistSummary::artwork` and `custom_art`,
  the `SetPlaylistArt` resource request (the picture's bytes follow it
  on its stream), `RemovePlaylistArt`, and the errors `NotAllowed`,
  `ImageTooLarge` and `ImageUnreadable`. SDK: `Features::playlist_art`,
  `Session::set_playlist_art` and `Session::remove_playlist_art`. Admin
  API: `PlaylistInfo::artwork` and `customArt`, `me.playlistRemoveArt`,
  and `POST /playlists/art?id=…` to upload and `GET /playlists/art` to
  fetch; CLI: `spoolframe-server playlist list|set-art|remove-art`. The
  web UI shows covers wherever playlists are listed and has Change cover
  and Remove cover, with a square preview, on a playlist's page. The Plex
  import brings a playlist's own Plex picture, through the PMS's photo
  transcoder; Plex's composite mosaics are left for ours. Migration 0034
  adds `playlists.art`. A new fuzz target, `picture_header`, reads an
  upload's header as the server does.

## 0.11.0 (2026-10-16)

- MCP: an agent deletes, shares and renames playlists. `delete_playlist`
  deletes one (marked destructive, so the client asks first): the
  user's own, or with the admin scope a server-wide one; Liked and All
  are refused. `share_playlist` sets who sees one the user manages:
  `"personal"`, `{"shared": [{"user", "can_edit"}]}` with ids from the
  new `list_share_candidates`, or `"server_wide"`. Making a playlist
  server-wide, or any change to one that is (entries, name, sharing,
  deleting), needs the admin scope, its owner's agent's too, as
  `create_playlist` does, and is kept in the audit list.
  `rename_playlist` renames one. All four are
  under `playlists:write`; `list_playlists` and the others now give a
  playlist's `visibility` in the form `share_playlist` takes. Before,
  an agent that made a playlist could not remove it or show it to
  anyone.
- Settings › MCP lists the apps allowed to sign in
  (`mcp.allowed_redirects`), each a name and a pattern of the redirect
  URIs it returns to: Claude Code, Claude (claude.ai and desktop) and
  Codex by default. Registration refuses an app none of whose redirect
  URIs is listed (`invalid_redirect_uri`), and `/authorize` checks
  again, so removing an app stops its new sign-ins; tokens already given
  keep working until the app is disconnected. Before, any app with an
  https or loopback redirect URI could register.
- Play history (PX-52): the server keeps every play, tracks included,
  one row each with when it started and ended, how long was actually
  played (a seek adds nothing, and one report adds at most 30 s, so a
  report after a long silence is not taken as play), whether it counts,
  the device and the path (iroh or HTTP). A track counts at half its
  length or 4 minutes, whichever comes first, by a play that started
  before that point; a film or an episode when it is watched (its
  credits, else 95%) by a play that started before that point, with at
  least half of what the play covered actually played. So seeking to
  the end is not a play, and neither is a track or a film stopped past
  that point and resumed in a new playback a second one. Play history
  never fails or holds up a playback request: plays are written in the
  background, one that cannot be written is logged, and its progress
  report and stop still answer. A track's
  progress report is no longer refused as "no watch state"; tracks get
  no resume point in Continue watching. Behind a new regular feature,
  `spoolframe:play-history` (the protocol version is unchanged): a
  client that lists it gets `play_count` and `last_played_at` in the
  playback state of an item's details and its children, and may ask
  `RecentlyPlayed { kinds, offset, limit }`, the user's items by their
  latest play, newest first. A portable user's plays go when they leave
  the server. SDK: `Features::play_history`,
  `Session::recently_played`, and `PlaybackState::play_count` and
  `last_played_at`. Migration 0033 adds the `plays` and `play_ids`
  tables.
- Fix (SDK): an address where a saved server was once reached, now
  answered by a server of another key, no longer stops every dial. Iroh
  settles the handshake on the first answer, so the other server's key
  failed the dial ("invalid peer certificate: UnknownIssuer") even when
  the server answered at the address it tells. Which addresses are kept
  is now decided when they are saved: once a server has told its
  addresses, a reached address it leaves out is dropped, but for the one
  the last connection used (a port forward the server was not told of).
  They go when the server's list comes, when a connection succeeds over
  another path, and when the servers file is read, so a file that holds
  such addresses now recovers at once. The address the last connection
  used is let go when a dial with it fails at the handshake. A server
  that never told its addresses keeps every reached one for 30 days, as
  before. A dial goes to everything kept at once, as before 0.11.
- MCP's `create_playlist` makes a server-wide playlist with
  `server_wide: true`: only for an admin whose connection was granted
  the admin scope, and kept in the audit list as the admin tools' calls
  are. `playlists:write` alone still makes the user's own. An MCP
  connection has an admin's rights over server-wide playlists only with
  the admin scope: with `playlists:write` alone, an admin's agent reads
  another admin's server-wide playlist as any user does and cannot
  change it. `add_to_playlist`, `remove_from_playlist` and
  `move_in_playlist` on a server-wide playlist with those rights are
  kept in the audit list too.
- The Server page's "This server" card is two, side by side: This
  server (name, version, protocol and features, fingerprint, passkey
  domain, key, encode budget) and Network (LAN discovery, addresses,
  what devices are told, public addresses). The one card was as tall as
  both, with half the page empty beside it.
- Breaking (SDK): an app lists the regular features it handles. The
  SDK's `Hello` listed every regular feature the SDK knew, so an app
  that moved to a newer SDK was sent features its code did not handle:
  on SDK 0.11 an app with no Liked UI would get Liked and All among its
  playlists, could not tell them from ordinary ones, and would offer to
  rename and delete them. Now `ClientOptions` has
  `features: Features`, none by default, and the `Hello` lists only
  what is set there. `Session::features()` is what both the app and the
  server list: one the app did not set is false even when the server has
  it, and its calls (`playlists`, `like`, `share_candidates`, ...) are
  `SdkError::Unsupported` without being sent. An app keeps what it had
  by setting the features it handles when it opens its `Client`:

  ```rust
  let options = ClientOptions {
      features: Features {
          playlists: true,        // spoolframe:playlists
          liked: true,            // spoolframe:liked (needs playlists)
          last_viewed: true,      // spoolframe:last-viewed
          playlist_sharing: true, // spoolframe:playlist-sharing (needs playlists)
      },
      ..ClientOptions::default()
  };
  let client = Client::open_with_options(storage, device, options).await?;
  ```

  `Client::open` and `Client::open_with` list none. `SdkError::Unsupported`
  now reads "<feature> is not on for this session". The wire is
  unchanged.

- Playlists are shared by name. Behind a new regular feature,
  `spoolframe:playlist-sharing` (the protocol version is unchanged):
  `ListShareCandidates { id, query, offset, limit }` answers a page of
  whom a playlist's manager can share it with (every enabled account and
  granted portable user but themselves, by display name, filtered by a
  case-insensitive `query` on the name or username), each with its
  `user_id`, `display_name`, `username` and `kind` (local or portable);
  anyone else gets `PlaylistReadOnly`. A playlist's shares carry the
  person's `display_name` and `kind`, and its summary its `owner_name`.
  A client without the feature gets no names and `Unsupported` for the
  request. SDK: `Features::playlist_sharing`,
  `Session::share_candidates`, `PlaylistShare::new`. The admin API's
  `me.playlistShareCandidates` reads the same list.

- Fixed: Claude Code refused MCP's tool list ("Invalid result for
  tools/list", `ttlMs` and `cacheScope`). A client on MCP 2026-07-28
  now gets both on the list, which that version requires: the list may
  be kept 5 minutes, by that user's client only.
- MCP has its own Settings tab, Settings › MCP, out of Remote access:
  the `mcp.enabled` switch (unchanged, still live) and, while it is on,
  this server's MCP address and the commands that add it to Claude Code
  (`claude mcp add --transport http spoolframe <URL>`, then `/mcp` to
  sign in) and to Codex (`codex mcp add spoolframe --url <URL>`, then
  `codex mcp login spoolframe`), each with a Copy button, and which
  scopes the agent asks for. The plain-HTTP and public-address notices
  come with it.

- The web UI's pages are up to 1600px wide, where they stopped at 1200px
  and left a wide empty strip on a large window. The GPU card's and the
  Logs page's longer notes keep to a readable width.

- When each item was last viewed, for the Apple TV's Top Shelf, which
  shows Continue watching from the last 48 hours only and cannot tell it
  from the device's own playing. Behind a new regular feature,
  `spoolframe:last-viewed` (the protocol version is unchanged): a client
  that lists it gets `last_viewed_at` (Unix seconds) in the playback
  state of Home's `continue_watching` and `next_up` items and of an
  item's details and its children. It is the user's last progress report
  on the item from any device, or its last mark as watched or unwatched,
  or Plex's time for a view synced from Plex; another user's viewing does
  not move it. A client without the feature is never sent it. SDK:
  `Features::last_viewed`, and `PlaybackState::last_viewed_at`. MCP:
  `continue_watching` and `watch_history` give each item's
  `state.lastViewedAt`. The Server page, `--version` and MCP's server
  info list the new feature.

- The client protocol's version and features are shown: on the Server
  page's This server card (Client protocol, Features, Pre-auth features,
  Experimental), by `spoolframe-server --version` after its first line,
  and in MCP's server info, its description. Each list is shown, an empty
  one as "none". New wire capability now comes as a regular feature
  rather than a new protocol version, so the version alone no longer
  says what a server speaks. Admin API: `ServerStatus`'s
  `protocolVersion`, `features`, `preAuthFeatures` and
  `experimentalFeatures`. The This server card takes the page's whole
  width, with Plex and Media paths side by side under it.

- Hearts, Liked and All in the web UI (PX-43). My playlists lists Liked
  and All first among your own, each with a line saying what it is and
  no Edit, Share or Delete; Liked's tracks can be moved and removed, All
  is read-only. Every track in a playlist has a heart; an item's page in
  Libraries has one for a track or an album (full, half or empty, the
  album's liking or unliking every track), its Children tab marks the
  liked tracks, and its Playlists card shows Liked with a heart. "Add to
  playlist" never offers Liked or All. The web UI still plays nothing.

- Liked and All, built-in music playlists (PX-43). Every user has two,
  made the first time they are needed and listed first among their
  playlists while a music library is served: Liked, the tracks they
  liked, newest first (they may reorder it); and All, every track they
  may see, worked out from the library at each read, so a newly scanned
  album is in it at once. Both play as any playlist does (in order,
  shuffled, repeated, resumed, skipping played); neither is renamed,
  shared or deleted, and All is not edited. A heart likes a track, or
  every track of an album not liked yet; unliking an album takes all of
  its tracks out. An album's heart is full when every track it has now is
  liked, half when some are, empty when none: a track added to it later
  is not liked by itself. Liked shows on album and artist screens as any
  playlist holding a track does; All does not, as it holds every track.
  The Plex import likes the tracks the user rated in Plex, the last rated
  first, instead of making a playlist of them. Client protocol, behind
  the new regular feature `spoolframe:liked` (the protocol version is
  unchanged: an app without the feature sees neither playlist nor a
  heart, and its `Like` is refused): `Like { items }` and
  `Unlike { items }` (tracks or albums; anything else is
  `KindNotAllowed`), answered with Liked's `PlaylistInfo`; `Item`'s
  `liked` (`all`, `some` or `none`) and `liked_children`; `builtin`
  (`liked` or `all`) on playlist summaries and on an item's playlists;
  `liked` on a playlist's entries and on the entry playing. SDK:
  `Features::liked`, `Session::like`, `Session::unlike`,
  `ItemDetail::liked`, `ItemDetail::liked_children`, and the `Builtin`
  and `Liked` types. Admin API: `me.like`, `me.unlike`, `builtin` on a
  playlist, `liked` on an entry, and the hearts in `admin.catalogItem`'s
  client reply. MCP: the `like` and `unlike` tools (`playlists:write`);
  `list_playlists` lists the built-ins, `get_item` says what is liked.

## 0.10.0 (2026-10-16)

- Playlists in the web UI (PX-40). A consumer gets a Playlists tab beside
  My profile; an admin, My playlists in the sidebar. It lists the user's
  own playlists, those shared with them and the server-wide ones; makes
  one (a name and the kinds it holds); and imports the user's Plex
  playlists, a dry run first that shows what would be made and what
  didn't map. A playlist's page counts its entries ("18 episodes · 17
  playable"), marks the unavailable ones, and lets anyone who may edit it
  move and remove entries; its owner (or any admin, for a server-wide
  one) renames it, widens its kinds, shares it with users here, each to
  view or to edit, and deletes it. Server-wide playlists are made and
  managed under Libraries › Playlists. An item's page in Libraries has
  Add to playlist, which offers only the playlists that take its kind,
  and a Playlists card with the playlists that hold it; its client reply
  now carries `playlists`. The web UI plays nothing: playing is the
  apps'. Admin API (every call acts as the session's user, through the
  same playlists service as the apps and MCP): `me.playlists`,
  `me.playlist`, `me.playlistCreate`, `me.playlistUpdate`,
  `me.playlistEdit`, `me.playlistDelete`, `me.playlistShareCandidates`,
  `me.playlistPlexImport`, and the error codes `NO_SUCH_PLAYLIST`,
  `PLAYLIST_READ_ONLY`, `KIND_NOT_ALLOWED` and `PLAYLIST_CONFLICT`.

- An MCP server in the server (PX-42), so an AI agent such as Claude can
  act for a user: `/mcp` on the admin listener, MCP's Streamable HTTP
  transport, stateless. Off by default: `mcp.enabled`, a live setting,
  turned on in Settings › Remote access; off, `/mcp` and every OAuth
  endpoint are not found. A client connects by the URL alone: the server
  is its own OAuth 2.1 authorization server, with the metadata documents
  (RFC 8414, RFC 9728), dynamic client registration (RFC 7591, public
  clients, 20 an hour per address) and the authorization code with PKCE
  (S256 only). The user signs in on the web UI as always (password,
  passkey or provider, with their login policy) and consents at
  `/connect`, which names the app as it named itself, in quotes, and the
  host its answer goes to, in bold, with PX-23's warning over plain HTTP;
  they grant all or some of `library:read`, `playlists:read` (see them,
  change nothing), `playlists:write` (which covers reading them) and, to
  an admin only, `admin`. A scope the server does not have (`playback`) is
  dropped. A broken request (unknown client, unregistered redirect URI,
  no PKCE) is answered on the server's own page and redirects nowhere.
  Access tokens last an hour; refresh tokens rotate and last 30 days from
  their last use, and a reused one ends the grant; all are stored hashed.
  Consent replaces the client's earlier grant for that user.
  Tools, listed only when the token's scopes cover them and refused
  otherwise: `search`, `get_item`, `list_recent`, `continue_watching`,
  `watch_history`; `list_playlists`, `get_playlist` (`playlists:read`);
  `create_playlist`,
  `add_to_playlist`, `remove_from_playlist`, `move_in_playlist`,
  `pin_playlist`, `unpin_playlist`, `set_watched`; and for admins
  `list_users`, `disable_user`, `list_sessions`, `end_session`,
  `list_playbacks`, `stop_playback`, `read_logs`. `disable_user`,
  `end_session`, `stop_playback` and `remove_from_playlist` carry MCP's
  destructive annotation. Every call is logged under
  `spoolframe_server::audit` (Server › Logs); admin tool calls, and apps
  connected and disconnected, are kept in a new audit list, Server ›
  Audit. My profile › Connected apps lists each app with its scopes,
  last call and calls today (UTC), and disconnects it at once, for good;
  an admin sees and disconnects anyone's from the user's page. A disabled
  user's or a disconnected app's tokens stop at their next call.
  Admin API: `me.connectedApps`, `me.revokeConnectedApp`,
  `admin.connectedApps`, `admin.revokeConnectedApp`, `admin.auditList`;
  types `ConnectedApp`, `AuditEvent`, `AuditPage`; error `NO_SUCH_APP`.
  `mcp.*` is a sensitive setting. Not yet: `scan_library`, the debug
  package (PX-34), `like`/`unlike` (PX-43) and the `playback` scope
  (PX-05).

- Playlists (PX-40), the server and the wire: ordered lists of movies,
  episodes and tracks a user makes, shares and pins, behind the first
  regular feature, `spoolframe:playlists`. New requests
  `ListPlaylists`, `GetPlaylist`, `CreatePlaylist`, `UpdatePlaylist`,
  `EditPlaylist`, `DeletePlaylist`, `PinPlaylist`, `UnpinPlaylist` and
  `DismissPinNotes`; replies `Playlists`, `Playlist`, `PlaylistInfo` and
  `PlaylistEdited`; errors `PlaylistReadOnly`, `KindNotAllowed` and
  `PlaylistConflict`; events `PlaylistChanged`, `PlaylistGone` and
  `PinsChanged`. `Item` carries the playlists holding it, for a client
  that lists the feature. A playlist is personal, shared with chosen
  users (read-only or editable) or server-wide (made by an admin, seen
  by everyone); two editors' edits on one revision are both kept unless
  they touch the same entry. An item whose file cannot be read is
  listed as unavailable, one that left the library drops out, and one
  Plex gave a new key is followed to it. Pins are per user and kept by
  the server; a pinned playlist unshared or deleted leaves Pinned with a
  note. The types are in `spoolframe_protocol::playlists`. A portable
  user who leaves takes their playlists with them.
  Playing: `PlayPlaylist { id, from, shuffle, repeat, skip_watched }`
  and `NextInPlaylist { id, after }` answer `PlaylistItem` (the entry,
  its item with the user's watch state, and its markers, for skipping
  credits) or `PlaylistFinished`. The server keeps each user's place
  and settings per playlist (`GetPlaylist`'s `place` and `settings`):
  Continue resumes the entry in progress or the one after the last
  finished, unavailable and (optionally) watched entries are passed,
  and shuffle with repeat plays every entry once per round.
  In the SDK: `Session::features()` (`Features { playlists }`); the
  calls `playlists`, `playlist`, `create_playlist`, `update_playlist`
  (`PlaylistUpdate`), `edit_playlist`, `delete_playlist`,
  `pin_playlist`, `unpin_playlist`, `dismiss_pin_notes`,
  `play_playlist`, `next_in_playlist`, each `SdkError::Unsupported`
  without sending anything when the server lacks the feature;
  `ItemDetail::playlists`; `Client::playlist_events()` with
  `PlaylistEvent { server, change: PlaylistChange }`; and the errors
  `SdkError::PlaylistReadOnly`, `KindNotAllowed` and `PlaylistConflict`.
  The SDK's `Hello` now lists its features.
  Importing from Plex: `ImportPlexPlaylists { dry_run }` (SDK
  `import_plex_playlists`) turns each video and music playlist of the
  user's linked Plex account into a personal playlist here, once, and
  answers `PlexImport { made, unmapped, notes }`; nothing is synced
  afterwards.
- Features (PX-16's first slice): `Hello.features`, the client's
  regular features; `ServerInfo.features`, the server's pre-auth ones
  (none yet); `LoggedIn.features` and `WhoAmI`'s `features`, all of
  them. Each side uses only what both list; all are left out when
  empty. `spoolframe_protocol::features` names them.

- Invites are sent as https links on spoolframe.app (PX-45), which
  Messages, Mail and chat apps make tappable and the apps open as a
  universal link: `https://spoolframe.app/i#<the spoolframe:// link's
  query>`. The invite is the fragment, which a browser never sends, so
  the site never sees a code, an address or a server's key. The web
  UI's invite and server-link dialogs show, copy and share it, and
  `invite create` and `invite link` print it; QR codes stay
  `spoolframe://`, as do pairing and device sign-in links. In the
  protocol and SDK: `Invite::share_link()` makes it, beside `link()`;
  `invite::parse_link` reads both forms, the https one only on
  `spoolframe.app` itself at `/i` or `/i/` with the invite after `#`
  (not a query, another host, a lookalike, a user or a port), and every
  `spoolframe://` link made before still reads. `InviteCreated` (the
  `create_invite` reply) has `share_link`, absent from an older server;
  the SDK's `MintedInvite` has `share_link` too, made from `link` when
  the server sends none, and its `copy_string` is now `share_link`
  rather than `link`. The admin API's `inviteCreate` answers with
  `shareLink` beside `link`, and `inviteLink` with
  `{ link, shareLink }` rather than a string.

- Fixed: AirPlay failed from a phone that reached the server over IPv6
  with `http_playback.listen` on `0.0.0.0`. Its URL named the IPv6
  address the phone came in on, where the port does not listen, so the
  Apple TV could not connect. A URL now names an address the port
  accepts on: the one it is bound to, if one; the client's own if the
  port takes its family (`[::]` takes both unless the socket is
  IPv6-only); else another of the same interface's of the port's
  family, else a private one of another LAN interface. With none, the
  app is refused with the new `no_address` reason instead of a URL
  nothing answers at. `[::]:7422` is the example and the Settings ›
  Experimental default now, and the Nimble dev profile listens there.

- HLS of a film whose AC-3 or E-AC-3 track starts after the first
  segment's cut (a dub muxed seconds in: Saw, 2004, its Italian track at
  6.2 s) plays. Its `init.mp4` had a `moov` of size 0, which no player
  opens: the MP4 muxer makes that track's sample entry from its first
  packet, and the HLS muxer writes `init.mp4` at its first cut. The
  server reads where the track's first packet is when the playback
  starts, and where it is past that cut, encodes the track (as its own
  codec where it encodes that, else as AAC), filled with silence from
  where each run starts. A track that starts on time is copied as
  before.

- Keyframes read ahead (`experimental.index_ahead`, off by default, a
  switch in Settings › Experimental, applied at once). A film in a
  transport stream (`.ts`, `.m2ts`) has no index of its keyframes, so
  its first HLS playback with the video copied read the whole file
  first: 155 s for a 58 GB remux, past the 135 s an app waits. With the
  switch on, the server reads each film and episode whose file has no
  index it can use before anyone plays it: the newest first, then every
  library, again when the catalog changes; one file at a time, at the
  lowest CPU and I/O priority, started only while nothing converts. A
  play of a file being read waits for that read. Files with an index
  are not read.

- Keyframe lists that took a whole file's read are kept in
  `state_dir/cache/keyframes`, one per media path, with the file's size
  and modification time: a restart no longer reads the file again, and
  a changed file is read again. A play's own read is kept too, switch or
  not; before, they were kept in memory only. Playback debug and the
  "playback start timed" line say `stored` for a list read from there.
  New metrics: `spoolframe_index_ahead_queued`,
  `spoolframe_index_ahead_files_total{outcome="scanned"|"failed"}`,
  `spoolframe_index_ahead_read_bytes_total` and
  `spoolframe_index_ahead_seconds_total`.

- Server › Settings › Experimental: every experimental switch in one
  tab, shown whether or not the advanced settings are. HTTP playback for
  AirPlay (PX-49), until now the config file's and the CLI's only, is a
  switch, a port (7422 by default) and an optional "Address for apps
  outside your home": on sets `http_playback.listen` to `[::]:<port>`
  (`0.0.0.0:<port>` if it listened on IPv4 alone), off unsets it, and a listen
  address of another kind is shown as it is and kept until the switch or
  the port changes. Both apply after a restart, with the usual now and
  after-restart lines and Restart now. The tab says the port is plain
  HTTP, with a token per playback in each URL, to open to the home
  network only, and that apps use it only with their own experimental
  HTTP playback on. libplacebo's shared Vulkan device on AMD
  (`experimental.libplacebo_shared_on_amd`) moved here from the foot of
  Settings › Playback; the setup wizard never showed it.

- `http_playback.listen` and `http_playback.address` are sensitive
  settings, as `network.*` is: an admin signed in over an hour ago
  confirms it is them before changing either. The listener opens a port
  of plain HTTP, and the address is the host in every URL apps are
  given, each with a playback's token.

- Server › Activity says what the memory is: the Process card lists the
  heap, mapped files and shared memory (RssAnon, RssFile and RssShmem),
  and within the heap each cache's memory tier, the rest as "Other
  heap". `spoolframe_process_memory_bytes{kind="heap"|"files"|"shared"}`
  has the split; `spoolframe_process_resident_memory_bytes` is as it
  was.

- The caches in `/metrics` and the OTLP export alike, `cache` being
  `artwork`, `previews` or `plex_replies`: `spoolframe_cache_memory_bytes`
  (the memory tier), `spoolframe_cache_disk_bytes` (the blocks the disk
  tier takes on disk; artwork and previews only),
  `spoolframe_cache_requests_total{result="hit"|"miss"}` and
  `spoolframe_cache_evictions_total` (what the memory tier evicted; foyer
  says nothing of its disk tier's). `spoolframe_plex_replies_invalidated_total{reason}`
  counts the Plex replies dropped as the catalog was replaced
  (`replaced`, once per replace) or found past their minute (`expired`).
  A read of a cache sets `cache.hit` on the span it runs in, if any: a
  `client request` reading the catalog or looking up a preview set. No
  span is made for a read; artwork and preview sheets read over QUIC
  run in none.

- The artwork and previews caches are foyer caches, each a memory tier
  in front of its disk tier: `artwork.memory_mb` (128) and
  `previews.memory_mb` (64), both live settings, beside `cache_mb`,
  which stays the disk tier's size. What was made outlives a crash: an
  entry is on disk once written, checksummed, and one cut short by a
  power loss is a miss, never served in part. A preview set is one
  entry, so it is whole or missing.

- The first start after this empties `cache/artwork` and
  `cache/previews` (one INFO line each): the old layout is not read.
  Artwork is fetched and previews made again as they are asked for.
  Changing `artwork.cache_mb` or `previews.cache_mb` empties that cache
  too, and now applies at restart; `previews.cache_mb` applied at once
  before. The disk tiers evict the oldest written first; the memory
  tiers the least recently used.

- The catalog's replies (libraries, library pages, items, a show's
  episodes, recently added) are kept in memory for a minute, so Home
  and browsing ask Plex less: `catalog { memory_mb = 64; }`, a live
  setting. No user's watch state is in them; it is added from the
  server's own as each reply is sent, so a position or a sync shows at
  once. A library or Plex server added, removed or changed forgets them
  all.

- The caches' memory tiers take 256 MiB in all by default. foyer's
  write buffers (two per disk tier, a block each: 8 MiB for the
  artwork, 16 MiB for the previews) are heap outside them, so they show
  in "Other heap".

## 0.9.1 (2026-10-15)

- Home asks Plex for each Next up show's episodes in one request (the
  show's `allLeaves`), not three for the show and two per season: on
  fulcrum a Home with Next up to work out made 104 Plex requests, now
  about one per show. The rows, their items and their order are the
  same.

- The catalog in the metrics: `spoolframe_library_items{library,kind}`
  (each library's items by kind, as its Plex server counts them every
  5 minutes; `library` is its id, never its name) and
  `spoolframe_plex_sync_duration_seconds{outcome}` (each watch state sync
  run with a linked Plex account, `ok` or `failed`). Spoolframe has no
  library scan of its own: its catalog is read from Plex as it is asked.

- `spoolframe_requests_refused_total{kind,channel}` counts every refused
  request the `spoolframe::refused` log lines are about, those the log
  leaves out too: `kind` as the lines say it (`sign_in_failed`,
  `unauthenticated`, `no_session`, `forbidden`, `rate_limited`,
  `recent_sign_in_required`, `profile_locked`, `hello_refused`),
  `channel` too (`quic`, `admin_api`, `web`). Never the user or the
  source.

- The network in the metrics: `spoolframe_home_relay_connected` (1 with
  a home relay, 0 without one while `network.relays` names some, no
  sample with none: what was only the log line "no home relay"),
  `spoolframe_connection_bytes_total{path,direction}` (UDP bytes client
  connections carried, by `lan`, `direct`, `relay` or `unknown`, `sent`
  or `received`), `spoolframe_connection_rtt_seconds{path}` (each
  connection's round-trip time every 10 s) and
  `spoolframe_hole_punch_attempts_total` /
  `spoolframe_hole_punch_successes_total` (connections that started on a
  relay, and those that went direct from it).

- Playback quality in the metrics:
  `spoolframe_playback_first_segment_seconds{plan}` (from StartPlayback
  to the first read of the playback's media answered with bytes, the
  HLS init segment not counted: a player's time to its first frame, its
  own fetches included), `spoolframe_segment_read_wait_seconds` (how
  long each read of a conversion's output waited for the encode; 0, in
  the `le="0"` bucket, for a read the encode was already past),
  `spoolframe_conversion_speed{kind}` (each ffmpeg run's speed at its
  end, as its span's `conversion.speed`; runs under a second left out)
  and `spoolframe_conversion_restarts_total{reason}` (runs started to
  replace another: `seek`, `switch`, `restart`, `change`).

- `spoolframe_client_requests_total{request,outcome}` counts the client
  requests answered, and `spoolframe_client_request_duration_seconds{request}`
  times them, from the frame read to the answer made: `request` is the
  request's type (`unknown` for a type this build does not know, which
  the client chose), `outcome` `ok` or the error's type on the wire, as
  on the `client request` span. Both are in `/metrics` and the OTLP
  export.

- The `plex sync run` span no longer has a `user` attribute
  (`local:<id>`): no exported span names a user. The run's log lines
  still do.

- A `client request` span says more than its `request` type: `outcome`
  (`ok`, or the error's type on the wire, e.g. `not_found`),
  `connection.path` (`lan`, `direct`, `relay` or `unknown`, as the
  connection goes when the request comes), and once the device has said
  Hello, `client.platform`, `client.name` and `protocol.version`. Never
  its session, its user, a token or its arguments.

- A `conversion` span for each ffmpeg run of a playback's conversion,
  from its spawn to its exit or its kill: a root, with `playback.id` and
  a link to the `playback` span, as a run can last a whole film. What it
  is: `conversion.reason` (`start`, `change` for a new subtitle or
  quality, `seek`, `switch` to another rung, `restart` at a segment far
  from the run), `conversion.rung`, `conversion.epoch`,
  `conversion.start_ms`, `conversion.delivery`, `conversion.plan`
  (`transcode` or `remux`), `conversion.load`, `conversion.encoder`
  (ffmpeg's name, or `copy`), `conversion.hardware` (`gpu` or `cpu`),
  `conversion.gpu` (the card), `conversion.decode` (`hw`, `sw` or
  `none`), `conversion.filters` (`tonemap:gpu`, `burn_in:cpu`, …, or
  `none`) and `conversion.tone_mapper`. Events: `first segment ready`
  (`after_ms`), `software decode` (the GPU failed and it runs again on the
  CPU), `stalled`, `replaced` (`conversion.reason`, `position_ms`: a seek
  says where to) and `exited` (`exit_code` or `signal`). At its end:
  `outcome` (`ok`, `failed`, `stalled`, `scratch_full`, `not_relaunched`,
  `killed`, or `busy`, `spawn_failed`, `prepare_failed` for a run that
  never started), `conversion.killed_by` (`seek`, `switch`, `restart`,
  `ended`, `server_stopping`), `conversion.exit_code`,
  `conversion.encoded_ms`, `conversion.running_ms`, `conversion.paused_ms`
  (held back for its reader) and `conversion.speed` (media time over the
  time it ran: 2.0 is twice real time). The server kills every ffmpeg as
  it stops, before the export's last flush, so a running conversion's
  span is sent. Numbers on the new spans are integers, for TraceQL's
  comparisons (`span.read.wait_ms > 2000`).

- A `segment read` span for each read of a playback's media (a resource
  stream: an HLS segment, or a range of the file or of the progressive
  output), from the request to the last byte sent: `playback.id` and a
  link to the `playback` span, `segment.index` and `segment.rung` for an
  HLS segment, `read.offset` and `read.length` as asked, `read.bytes`
  sent, `read.waited_for_encode` and `read.wait_ms` when it is a
  conversion's, `conversion.epoch`, and `outcome` (`ok`, the error's
  type, or `send_failed` when the stream broke). About one per 6 s
  segment per playback; nothing is added per byte.

- A playback in Tempo: `start_playback` opens a `playback` span, a root
  that ends as the start does (`playback.id`, `playback.plan`,
  `playback.delivery`, `playback.start_ms`, `outcome`). `playback.id` is
  the id Server › Playback shows. Every later span about the playback
  carries `playback.id` and a span link to it: the start's own `client
  request`, and every request naming its handle (progress, quality,
  subtitle, seek, stop, revision, manifest, HTTP URL). In Tempo,
  `{ span.playback.id = "…" }` finds them all. The spans' layer is now in
  the subscriber for good, its tracer swapped as `telemetry.otlp`
  changes: in the reload slot, tracing-opentelemetry's span extension
  (a span's context, a link, an event) found no layer and did nothing.

- Traces in Tempo: a request that changes something (`start_playback`,
  `update_playback_progress`, `stop_playback`, …) runs in a task of its
  own, which started outside its `client request` span; what it did, a
  Plex request say, went to Tempo as a trace of its own (most `plex
  request` traces were these). It runs in the request's span now. Only
  the server's own spans are exported: iroh's socket span stays open as
  long as the endpoint, so its `poll_send` spans, every few seconds, made
  traces whose root Tempo never got. A span carries no log lines as
  events any more (they name users, devices and addresses); each log
  record sent over OTLP carries the trace and span it was logged in
  instead (opentelemetry-appender-tracing's
  `experimental_use_tracing_span_context`), for Grafana's logs of a span.
  A `client request` trace with no duration in Tempo's search had its
  root: Tempo's search gives whole milliseconds, and leaves out a 0, for
  a request answered in under one.

- `spoolframe_sessions` loses its `user` label: it is
  `spoolframe_sessions{kind="app"|"web"}`, every user's sessions
  together. A series per user (`local:<uuid>`) grew with the users, and
  no dashboard used it. The admin activity page still lists sessions by
  user.

- A new gauge, `spoolframe_nat_mapping_varies`: 1 when the NAT maps the
  server to a different public port for each destination, which makes
  hole punching harder (so more devices may go through a relay), 0 when
  it does not or is not known yet. It is read from iroh's net report
  (iroh's `unstable-net-report` feature), and the server logs one INFO
  line each time it changes. iroh's own warning of it (`IPv4 address
  detected by QAD varies by destination`, about every 20 s, nearly every
  WARN of a day behind such a NAT) is filtered out of the default log
  filter (`iroh::net_report::report=error`); iroh's other warnings stay.
  A `SPOOLFRAME_LOG` filter replaces the default, this part included.

- The server's log lines have no colour codes when stderr is not a
  terminal: under systemd the journal kept them as text
  (`\x1b[33m WARN`). At a terminal they are coloured as before, unless
  `NO_COLOR` is set.

- The OTLP export sends `spoolframe_plex_request_duration_seconds` as
  an OpenTelemetry histogram, with the bounds `/metrics` has (5 ms to
  10 s), so a collector that writes to Prometheus or Mimir gets its
  `_bucket`, `_sum` and `_count` series and a p95 can be had. Before, it
  went out as two counters, `spoolframe_plex_request_duration_seconds_sum`
  and `_count` (`_sum_total` and `_count_total` in Mimir), which only gave
  a mean; those are gone. Each request's time is recorded as it ends,
  only while the export sends metrics. `/metrics` is unchanged. A
  histogram is declared once (`metrics::histogram::ALL`), and the export
  makes its instrument from that.

- Server › Open source licenses, linked from the This server card: every
  crate the server binary and the web app are built from, with its
  license and the license's text, and what the web app brings to the
  browser besides crates (the Catppuccin palette, the Lucide icons, the
  Outfit, Figtree, JetBrains Mono and Bricolage Grotesque fonts and
  Tailwind CSS). Search, license chips, and a picker for a crate offered
  under several licenses. The list is a committed file the page fetches
  when it opens; `scripts/gen-licenses.py` writes it from Cargo.lock and
  the web app's assets, and CI fails when it is out of date.

## 0.9.0 (2026-10-14)

- An item's cast, a movie's release date and a show's last airing, for
  the film, show and episode pages. `Movie`, `Show` and `Episode` gain
  `cast: Vec<CastMember>`: actors in the catalog's billing order, then
  directors. A `CastMember` is `{ id: PersonId, name, role: PersonRole,
  character: Option<String>, photo: Option<ArtworkId> }`; `id` lists the
  person's items with `PersonItems` (SDK `Session::person_items`), as a
  found person's does, and `photo` is fetched as any artwork
  (`Session::artwork`). The cast comes only with an item's own read
  (`Item`, SDK `Session::item`); it is empty in listings, search and the
  home rows, where Plex names people without their ids, so listing a
  library costs what it did. `Movie` gains `release_date:
  Option<CalendarDate>` (Plex's `originallyAvailableAt`, in listings
  too), and a movie's `year` falls back to it as an episode's does.
  `Show` gains `last_aired: Option<CalendarDate>`: the air date of its
  last episode in Plex's order, one more PMS request on the show's own
  read, made beside the seasons request. Plex does not say whether a
  show has ended, so a running show has one too. People's photos from
  Plex's own agent (metadata-static.plex.tv) are fetched through the
  PMS's photo transcoder; a photo on another host is left out. Wire:
  added without a `PROTOCOL_VERSION` bump, as `Episode.year` and
  `air_date` were: the new item fields are `compat(v1)`, read as `[]`
  or `null` when an older server leaves them out, and older clients
  ignore them. `CastMember`'s fields are all required. No native
  catalog fills them yet (P9-05).

## 0.8.0 (2026-10-14)

- PX-49: a new published crate, `spoolframe-hls-bridge` (MIT OR
  Apache-2.0), on the Coldsteel registry with the SDK crates. It is the
  Apple app's loopback bridge (`spoolframe-ffi/src/bridge.rs`) moved here
  with its functions as they were: a playback served over HTTP under an
  unguessable token, as a ranged file (`/file`) or as HLS (`master.m3u8`,
  `media.m3u8`, `init.mp4`, `seg<n>.m4s`, `subs<n>.vtt`, the `v<n>/` ladder
  rungs), segments streamed as they arrive, the restart and deadline
  rules, the subtitle menu in the master playlist, and playlists confined
  to the playback's own resources (FFI-001, FFI-002). The playbacks are a
  `Bridge` value instead of globals (`register`, `unregister`, `playback`,
  `replanned`, `notes`, `expired`, `stopped`, `set_menu`), served on a
  listener the caller binds (`Bridge::serve`, `serve_connection`, or
  `answer` for a caller's own HTTP server). What a playback reads is the
  `Source` trait; feature `sdk` adds `SdkSource` over the client SDK's
  `ManagedPlayback`, and without it the crate does not build the SDK. The
  server does not use it yet. No wire change.

- PX-49: `spoolframe-hls-bridge`'s API, before the Apple app depends on
  it (breaking for a caller of the first cut). `Error` is the crate's own
  set: `Restarted { epoch }`, `Resumed { at }`, `NotReady { done_percent }`,
  `Stopped`, `Expired`, `NotFound` and `Other(String)`, `#[non_exhaustive]`;
  `SdkSource` maps `SdkError` onto it (`PlaybackClosed` and
  `PlaybackExpired` are `Expired`, `SubtitleChanged` is `NotReady`,
  `NotFound` is `NotFound`), and a `NotFound` read answers `404` where it
  was `502`. The crate reads no environment: `Bridge::with_options(
  BridgeOptions { log, master_rewrite })` takes what the app read from
  `SPOOLFRAME_BRIDGE_LOG` and `SPOOLFRAME_MASTER_REWRITE`, both off by
  default (`Bridge::new`), and logs through `tracing`. `Kind::Direct`'s
  `mime` is a `Cow<'static, str>`; `Kind::direct(size, mime)` and
  `Kind::hls()` make them. `Stream`'s fields are private: `Stream::new`
  as before, and `playback()`, `kind()`, `subtitle()`, `notes()`,
  `stopped()`, `expired()`, `retire()` and `retired()`.
  `Bridge::last_request(token)` is when a token was last asked for
  anything, or registered, so a server can expire idle tokens. `Bridge::register_as(token, stream)` serves a stream under a
  token the caller made (the server makes its own as it makes session
  tokens), and `Bridge::on_request(hook)` calls a hook with each served
  request's token, so a server times idle tokens by its own clock.

- PX-49: the protocol's first experimental feature, and how experimental
  features work (`spoolframe_protocol::experimental`). `Hello` gains
  `experimental`, the feature names the client wants, and `ServerInfo`
  gains `experimental`, those the server turned on for the connection:
  the ones it knows and has on. Both are left out of the wire when empty,
  so a client that wants none sends what an older one did, and an older
  server ignores the field and names none. A name either side does not
  know is ignored, never an error; a server keeps at most 16 names of a
  Hello, each cut to 128 characters. Experimental messages are outside
  the protocol's stability: they may change or go away without
  `PROTOCOL_VERSION` moving (still 15). The first, `http-playback`:
  `Request::HttpPlaybackUrl { handle }` answers `Reply::HttpPlaybackUrl
  { url }` or `Reply::HttpPlaybackRefused { reason }`, the reason one of
  `off`, `relay_only`, `no_such_playback`, `unsupported`, or `Unknown`
  from a newer server. It needs a session, and is safe to ask again
  (`policy::retry_safe`). The server answers it `off` until it serves
  HTTP playback.

- PX-49: the server's HTTP playback port, the `http-playback`
  experimental feature: a playback's HLS, or its file, over plain HTTP,
  for a player with no Iroh (an Apple TV a phone AirPlays to). Off by
  default; `http_playback.listen` (an IP address and a port, such as
  "0.0.0.0:7422") turns it on, and then a Hello that names
  `http-playback` gets it named back. A signed-in client asks
  `HttpPlaybackUrl` for one of its own playbacks and gets
  `http://<address>:<port>/<token>/master.m3u8` (HLS) or `/file` (direct
  play, with byte ranges): the address is the server's own on the
  client's path when that path is on the LAN, else
  `http_playback.address` (a host), else the answer is `relay_only`. The
  token, made as session tokens are, is bound to that playback: it ends
  when the playback ends or is stopped (P3-15), and after 30 minutes with
  no request; asked again, the same live token. A wrong or ended token is
  404, and nothing else is served. Another user's playback, or none, is
  `no_such_playback`; a progressive conversion is `unsupported`. The port
  serves through `spoolframe-hls-bridge`, reading the transcode and
  segment store directly as the client's own reads do: the same encode,
  counted once, kept alive by the HTTP reads. Server › Playback's
  overview says "over HTTP" for a playback a player fetched from the port
  (`PlaybackRow.over_http`). Both settings apply after a restart, and
  are not in the web UI's settings yet. No wire change beyond the
  experimental messages.

- PX-49: NixOS module: `services.spoolframe.httpPlayback.listen` and
  `.address` write `http_playback`; `.openFirewall` opens the listen
  address's TCP port on every interface and `.interfaces` on those named.
  A listen address that is not an IP address and a port, or a port opened
  while `listen` is null, is refused at evaluation.

- PX-49: SDK: experimental features, and the `http-playback` calls.
  `ClientOptions::experimental: Experimental { http_playback: bool }`
  (none by default; `ClientOptions` stays `Copy`) is asked for in every
  connection's Hello, and `Session::experimental()` says what the server
  turned on, from the latest Hello. `Session::http_playback_url(&handle)`
  and `ManagedPlayback::http_playback_url()` answer `Ok(HttpPlayback::Url
  (url))` or `Ok(HttpPlayback::Refused(HttpPlaybackRefusal))`: a refusal
  is a value, not an error, and without the feature turned on it is
  `Off` with nothing sent. `PlaybackBackend` gains `http_playback_url`,
  whose default answers `Off`. A URL is bound to the playback's handle: a
  `ManagedPlayback` the SDK resumed behind the app needs a new one.
  `Experimental`, `HttpPlayback` and `HttpPlaybackRefusal` are exported.
  An app that builds `ClientOptions` field by field adds `experimental`.

- PX-49: a playback served over HTTP outlives its device's connection. A
  phone that AirPlays and locks is gone past the 30 s grace, and its
  playbacks used to end then, the Apple TV's with them. Now a playback
  with a live HTTP token is kept, and ends as any playback does: stopped
  by its client or an admin, its session ended, or 30 minutes with no
  use. The others end after the grace as before, so a killed app's
  encode slot is still freed. An HTTP token now lives as long as an idle
  playback (`http_playback::IDLE` = `playback::IDLE`, 30 minutes, up from
  10), so a TV paused for a while finds its URL working. A phone that
  comes back finds the same handle, and the URL it gave keeps working.

## 0.7.1 (2026-10-13)

- The server and SDK live in their own repository,
  `Spoolframe/spoolframe-server`, moved out of the foundry monorepo with
  their history. They build from public inputs alone: Nix inputs from
  GitHub instead of Coldsteel/molds and Coldsteel/ports (dx and
  wasm-bindgen-cli are packaged in `nix/dioxus-cli`), and `uclicious` from
  crates.io instead of the Coldsteel registry. CI and publishing are this
  repository's own: on every push to master, spoolframe-types, -protocol,
  -policy, -client-sdk and -test-dir publish to the Coldsteel registry
  when their version is not there yet. The other crates are
  `publish = false`.

- SDK: a request sent while `Client::resume()` checks a server's
  connection waits for that check (at most `Timeouts::ping` and half a
  second), then goes on the connection that answered or on a new one.
  Before, an app that sent a request as it came back to the foreground
  sent it on the connection iOS had dropped while the app was away, and
  it waited out `Timeouts::request` (up to about 45 s with the retry).
  No API or wire change.

## 0.7.0 (2026-10-12)

- SDK: `Portable::rename(id, name)` renames a portable identity on this
  device. It needs no root and signs nothing; the name never goes to a
  server. The name is trimmed; empty or over `MAX_IDENTITY_NAME` (64)
  characters is `SdkError::InvalidInput`. `PortableIdentity` gains
  `name_set_at` (unix seconds of the last rename, 0 for the name it was
  made, recovered or adopted with). For a synced identity the record
  carries the name with its `name_set_at`, and the newest rename wins on
  every device on merge; before, a remote name was never listed and
  overwrote a local rename in the record. Stored lists and records
  without `name_set_at` load as 0. No wire change.

- P7-09: a local account ties to any number of portable identities; an
  identity still ties to one account per server. Wire revision 15
  (`PROTOCOL_VERSION` 14 -> 15, breaking): `UserSummary.portable` is a
  list of `{ id, tied_at, last_used_at }`, `Untie { user }` names the
  identity, `TieBegin`/`TieFinish` no longer refuse a tied account (tying
  an identity tied here again is `Done` and changes nothing), and
  `Error::AlreadyTied` is gone. Migration 0028 rebuilds `portable_ties`
  keyed on the identity, keeping every tie, with `last_used_at`, set by a
  credential sign-in through the tie. Admin API: `UserInfo.portable` is a
  list of `{ id, fingerprint, tiedAt, lastUsedAt }`; `me.portableUntie(id)`
  and `admin.userUntie(username, id)`. SDK: `Session::tie_info()` returns
  `Vec<PortableTie>`, `Session::untie(identity)`, no
  `SdkError::AlreadyTied`. The web UI lists the ties on My profile and a
  user's page, each with Sever (canvas v109 WebTies).

- SDK: a phrase identity's root can sync between the user's own devices
  (P7-10), opt-in, through the app's storage: every key that starts with
  `synced/` (`keys::SYNCED_PREFIX`, `keys::is_synced`) is one the app may
  sync, and nothing else is. `synced/portable-root/<id>` holds the root
  (`keys::portable_root_synced`), `synced/portable/<id>` the identity's
  record: its revoked keys, issued devices and states
  (`keys::portable_synced`), merged with this device's by union before
  and after every root action, never taken as the last writer left it.
  `Portable::enable_root_sync`, `adopt_synced`, `merge_synced`,
  `keep_root_on_device`, `disable_root_sync`, `root_location`
  (`RootLocation`) and `has_root`. Turning sync on needs a security key
  root that is still one (`SdkError::RootSync(RootSyncRefused::
  NoSecurityKey)`), and is refused for a key identity (`KeyRooted`) and a
  removed phrase root (`NotARoot`). `forget` never removes the synced
  root. A key revoked by any holder, however long ago, is refused by
  every holder.

- Server: a root removal is never forgotten. Root-changing states past
  the newest 32 were dropped whatever they said, so a removal on a rival
  branch that the newer states never carried went with its state, and
  the removed security key was a root again. An older state now goes
  only when the kept ones carry its root changes. Of two states at one
  revision, the newest handed on is the one with the lower digest, not
  the first seen, so every server hands on the same one. A state refused
  because a removed root adds a key through it now counts for its
  revocations. No migration and no wire change.

- SDK: rival identity states merge instead of one dropping the other.
  Two holders of an identity's roots (a phone with the phrase and a
  security key, or two devices a phrase root is synced to) can each sign
  a state from one revision; the SDK kept only the higher revision and
  signed the next from it, so a root removed on the other branch came
  back as a root (a removed security key acting again). A device now
  keeps up to two heads (`MAX_HEADS`): the newest, and a rival that says
  something the newest does not. `Portable::roots`, the check of a
  credential's signer and of a revoked key read every head;
  `Portable::identity_states(id)` lists them, and a sign-in carries both.
  The next state is signed over the merge of all heads (every live
  revocation, every root added, every root removed, each at its earliest)
  at one past the highest revision. A device with the phrase root merges
  as soon as a rival arrives; `Portable::reconcile(id, signer)` merges
  with a security key. `accept_state` returns whether the state was kept
  as a head. A state refused because a removed root adds a key through it
  keeps its revocations. `portable-state/<id>` holds one state as before,
  or an array of two. Protocol: `PortableIdentityState::digest`,
  `root_changes_covered_by` and `newest_first`.

- SDK: a credential's serial is the issue time in milliseconds, or one
  past the last serial this device gave if that is larger (it was a
  count from 1). Two devices that hold one root (a synced phrase root)
  then almost never give the same serial and need no count in common,
  and a later renewal still has a larger one. Nothing on a server reads
  the serial beyond the signature, so old servers take it unchanged;
  PROTOCOL.md says "a larger serial" where it said "the next".
- P7-08, Apple: a security key root also signs in WebAuthn form, as
  Apple's system security-key API returns it, so iPhone, iPad and Mac use
  the same key and the same identity as the Linux client. A root's
  `signature` may be `{"authenticator_data", "client_data_json",
  "signature"}` (hex; additive at revision 14): its challenge is
  SHA-256 of the message the CTAP2 form signs, its type `webauthn.get`,
  not cross-origin, under `portable.spoolframe.app` with UP and UV. The
  origin is not checked; the RP id hash is the binding. Servers take it
  wherever they take a root's signature. In the SDK, `SecurityKey` gains
  `register_root`, returning a `RootRegistration` (raw CTAP2's root, or a
  WebAuthn `attestationObject` and `clientDataJSON` whose challenge is
  the identity's handle), with `register` and `register_root` each
  defaulting to the other; `assert`'s `client_data_hash` is the WebAuthn
  challenge, and it may answer `RootSignature::WebAuthn`.
  `SecurityKeyError` gains `Failed(Option<String>)` and `Cancelled`, for a
  platform that shows its own PIN screens. `SoftSecurityKey::webauthn()`,
  `as_webauthn()` and `as_ctap()` answer in either form. A `webauthn`
  fuzz target reads registrations and assertions.

- HLS of a copied video is cut into segments of at least
  `transcode.copy_segment_secs` (2 s if left out, 1 to 10; review
  2026-10-11 M2), each at the first keyframe that far past the last,
  instead of at every keyframe: an all-intra film was a segment per
  frame, 172,627 over two hours, now 3,597. A conversion keeps the
  length it started with. Its runs are cut by ffmpeg's segment muxer at
  that list, the same from a resume or a quality switch, and a resumed
  run starts exactly at its segment's keyframe. Where ffmpeg cannot write
  the header before the first packet (a codec record without its
  parameter sets, an `avc3`/`hev1` track, or AC-3 or E-AC-3 sound), the
  video is cut at every keyframe as before. The segments, their names and
  numbers are as before; they no longer start with a `styp` box.

- SDK review fixes (2026-10-12, C4-C8, P5-P8, B2-B5). Forgetting a
  server clears its sessions before its pin. `Session::password_change_required()`
  turns false, on every clone, once `change_password` succeeds. Closing
  a server's link lets a storage write that is under way finish.
  Relay pairing refuses with `PairingError::NotAllowed` once guests were
  turned off after the offer. `add_root` checks the root count before
  the key registers, and refuses a credential no root can carry
  instead of panicking. A removed phrase root issues no credentials, and
  a tie proof then uses the device credential. Recovery phrase words no
  longer stay in freed memory. A managed playback's share task ends with
  it. A late, older segment open no longer hides a newer one. A re-plan
  for the link restarts an ended playback instead of failing, and the
  direct reader asks again after a failed ask. A resume from a thread
  outside Tokio starts on the playback's own runtime.

- SDK: `Portable::guest_pairings()` lists each guest with the server it
  was paired for and when (`GuestPairing { id, server, paired_at }`,
  `GuestServer { endpoint_id, name }`), for a "Shared computer" row's
  "server name · date". A pairing through a server keeps that server; a
  QR pairing keeps the first server the phone handed. Guests paired
  before this have `None` for both. `Portable::guests()` is unchanged.

- SDK: `Session::leave_server` removes only the leaving user's profile
  on this device, and forgets the server (pin and all) only when no
  other profile is kept for it. Before, on a shared device such as a TV
  with Alice and Bob, Alice leaving also took Bob's saved session and
  the pin. An app that shows "It's no longer saved here" checks
  `Client::servers()` after the leave.
- `WhoAmI` answers `can_leave` (PX-47): `false` for the last admin, whom
  `LeaveServer` would refuse with `LastAdmin`, so an app greys out
  "Leave this server" before it is asked. Additive at revision 14: left
  out by an older server, it reads as `true`. The SDK has it as
  `Session::can_leave()`, as of sign-in (or `Client::profiles`), and
  `Session::can_leave_now()`, asked again.

- PX-47: a user leaves a server from the app (`LeaveServer`, after a
  recent sign-in). A portable user's grant is revoked and its data here
  deleted; a local account is disabled and marked left, with its data
  kept, for an admin to restore. The last admin cannot leave
  (`LastAdmin`).

- On VA-API with GPU filters, an HDR film made SDR has its burned-in
  pictures laid over it after the tone map, not before: SDR subtitles
  are no longer mapped with the video, dimmed or shifted, and the GPU's
  overlay gets 8-bit frames as it expects.

- `transcode.scratch_dir` (or, unset, the state directory it defaults
  under) with one of `' : \ , ; [ ]` in its path is refused at load, the
  key named: ffmpeg's subtitle filter reads the film through a link in
  there and cannot take those characters, so every burned-in text
  subtitle failed, blamed on a subtitle file. The refusal of a path a
  burn-in cannot take now names which path it was.

- The web UI's sign-in endpoints answer a refusal with its own HTTP
  status instead of 500: a sign-in too old for a change is 403, a
  missing user, session, code or invite 404, the last admin 409, and
  Plex or a sign-in provider that does not answer 503. The JSON body is
  as before.

- Picture subtitles read better and fail less (review 2026-10-11 Lows).
  PGS goes through the same text and outline split as DVB and VobSub, so
  a black outline is no longer read as text; one PGS composition placed
  off the screen is skipped instead of failing OCR for the whole film; and
  DVB and VobSub data that cannot be read is counted as broken instead of
  read with made-up defaults.

- Previews that failed because a tile timed out (a slow network mount)
  or ffmpeg would not start are tried again at the next play, instead of
  staying failed until a restart; two items of the same file make their
  previews once.

- Review 2026-10-11, runtime and network Lows:
  `plex.watch_sync.interval_secs` under 10 is refused with its key, not
  quietly raised to 10 (L33). A second SIGINT or SIGTERM during shutdown
  stops the server at once (exit 130), and each shutdown step is bounded
  (L34); telemetry's flush on the way out takes at most 5 s (L44). A
  reload that changes `network.max_stranger_connections`,
  `first_frame_timeout_secs` or `stalled_read_secs` now says they apply
  after a restart (L37). A token file other users can read is warned of
  (L40). The start-up check of each Plex server runs in the background,
  so a stalled PMS no longer holds the web UI back (L41). Connections
  may now idle 30 s, server and apps alike, so a phone app suspended a
  little while keeps its connection (L43). A relay serving its own
  certificate files must be restarted when they are renewed; the docs
  now say so (L48).

- A DVB subtitle track is read for its own page only. A PID that carries
  a page per language (common in European broadcasts) was read as one
  track, the languages' cues interleaved and cutting each other short.

- Previews of played films are made two at a time: one slow film, such
  as one on a NAS that answers each tile in minutes, no longer holds up
  the previews of every film played after it.

- The subtitle text cache is bounded at 512 MiB: past it the least
  recently used texts are removed, and a text served from the cache
  counts as used. It had no bound, and a re-ripped film's old text stayed.

- A device holds at most 16 direct playbacks: a new one past that ends
  its least recently used one that is not being read. A client starting
  playbacks in a loop no longer piles up handles for 30 minutes each.

- A conversion that keeps HDR is refused as busy when no 10-bit encoder
  of its codec has room, instead of spilling to a software encode (or an
  8-bit card) that wrote 8-bit video under an HDR transfer. Either case is
  logged, and so is every spill to a software encode, with the encoder it
  runs on and the GPUs that were full.

- A file with a stream of a codec ffprobe does not know is described
  with that stream's codec as "unknown", instead of the whole file being
  unreadable: ffprobe leaves `codec_name` out for such a stream, and the
  probe failed to parse.

- `network.wan.mapped_port.public_ip = "lookup"` looks the address up
  again every hour, and after a failed lookup. It was looked up once at
  start: a server started before its network was up advertised no
  address, and one whose ISP changed its address kept the old one, until
  a restart.

- Measuring the upload works on slow uploads. Each upload was a fixed
  10 MiB with 25 s to finish, so under about 3.4 Mbit/s, the homes the
  budget matters most to, the measurement failed with no suggestion. A
  1 MiB upload now sizes the measured ones to about 8 s each.

- Plex watch sync follows `watch.started_after_secs` as it changes. It
  took the threshold once, at start, so after a change in the web UI
  the sync still judged what is in progress by the old one until a
  restart.

- A relay config (`spoolframe.relay.v1`) with no `server.addrs` is
  refused at start, with the key named. The relay dials the main server
  only there, so it loaded, asked nobody, and turned every device away,
  the owner's included. The NixOS module's `server.addrs` needs one too.

- A user an admin adds has their display name checked as one they set
  themselves is: at most 64 characters, no line breaks or other control
  characters. An admin could add a multi-line or kilobytes-long name
  that "Who's watching" then showed.

- An admin resets a user's password to a one-time one, shown once (the
  web UI's Users page, Reset password › One-time password; the admin
  API's `userResetPassword`; or `spoolframe-server user reset-password
  <user>`). It works for 7 days.
  Signing in with it gives a session that may only choose a new
  password (or sign out), in the apps (`change_password`, a new request;
  `logged_in.password_change_required`) and on the web, which opens
  "Choose a new password" after such a sign-in. The reset ends
  only what rested on the old password: sessions now record how they
  were signed in (a password, a passkey, a sign-on provider or a
  portable identity's credential), and a session a device approval or a
  trusted device's resume made carries its parent's. The reset ends the
  password ones and the devices trusted from them. Sessions made before
  this release have no record of it, and a reset treats them as a
  password's: they end too. A user can now change their own password
  from an app as well (`change_password`). `user list` and the Users
  page show a pending one-time password.

- Two library or Plex server edits at once no longer lose one: an edit
  made from settings that changed meanwhile is refused with "changed
  meanwhile; look again and repeat the change". Saving a setting no
  longer holds up everything that reads the settings while the file is
  written.

- Posters and other artwork already in the cache are served without a
  Plex request each: whether the server serves one is remembered for
  five minutes, and forgotten at once when a library is added, removed
  or changed.

- A subtitle still being read as text no longer holds up its playback:
  seeks, subtitle changes, stops and progress reports on it were
  answered only after each subtitle read's wait, up to 10 s each poll.

- A converted film whose file ends before its playlist does (a duration
  overstated, a file cut short) ends playback there with "the film ends
  before this segment", instead of the app asking for the missing
  segment again and again.

- A Plex setting the server cannot use (a token file it cannot read,
  say) is refused with the reason when it is changed, as it is at start,
  instead of being saved while the catalog keeps the old one. A config
  reload that names one is refused the same way.

- `network.wan_prefixes` (Settings › Remote access, "Always outside")
  lists address ranges whose devices are off the LAN for the uplink
  budget and Auto quality even at a private address: a WireGuard peer
  known to be always away, as `10.10.0.7/32`. A device at a private,
  carrier-grade NAT or unique local address (a WireGuard or Tailscale
  peer too) is still on the LAN otherwise. Between a range there and
  one in `network.lan_prefixes` that both hold an address, the longer
  prefix decides, `wan_prefixes` on a tie.

- Music and other files with no picture are held to the bitrate cap
  (the app's own, a chosen quality, the link's share and the uplink
  share off the LAN): one over it has its audio converted to fit
  instead of being sent at its full rate.

- A subtitle track whose text could not be made is remembered as failed
  until a restart: asking again answers at once with the reason instead
  of running the extract, decode and OCR again on the one OCR turn.

- A subtitle or quality change stops the conversion it replaces at
  once, instead of when a read still waiting on it gives up: the old
  ffmpeg no longer holds an encode slot beside the new one.

- A converted film with picture subtitles burned in plays when nothing
  else changes its picture (a 1080p Blu-ray to HEVC or AV1): its filter
  graph ended in `overlaynull`, which is no filter, and ffmpeg refused
  it, in software too.

- P7-08: a fresh install with only a security key recovers its identity
  from a server that knows it, without knowing the identity's id. The key
  gives back the genesis handle its credential carries; the new pre-auth
  request `identity_record_by_handle` finds the record by it (a key added
  to a phrase identity carries the identity's id, which finds it too),
  and `Client::recover_with_key` asks the key, fetches, checks the key is
  one of the identity's roots now, and imports. `SdkError::NotARoot` now
  means only "this key (or root) is not one of the identity's": a key
  holding none of the identity's credentials in a root action is
  `NotARoot`, not `SecurityKey(NoCredential)`, and a record, state or
  credential from elsewhere signed by no root of its identity is
  `IdentityState`/`Credential` `BadSignature` (or `InvalidInput` for a
  genesis of another identity), not `NotARoot`. Wire revision 14,
  additive; migration 0025 adds the handle column.

- Dead sessions (revoked or expired) are purged after 30 days, every
  6 hours; each device's newest one stays, so a user's devices and when
  they were last seen read as before. Sessions are looked up by device
  through an index (migration 0024), where every relay admission and
  every minute's check of each device read the whole table.

- Every database transaction that writes begins IMMEDIATE. One that
  read first, while another connection committed, failed its write with
  "database is locked" (SQLite's stale-snapshot error, which waiting
  does not retry): an admin's password change, disable or trust change
  racing a progress report or a session renewal.

- SDK: security key roots (P7-08). A `SecurityKey` (libfido2 on Linux,
  Core NFC on the iPhone, `SoftSecurityKey` in software) is the root of
  an identity made with `Portable::create_with_keys` (one key in hand,
  others as backups), or added to a phrase identity (`add_root`, the id
  kept). With a key (`RootSigner::Key`): `pair_self` (also renewal),
  `issue_credential_by`, `revoke_by`, `add_root`, `remove_root`;
  `renewal_due` says when a credential is in its last 14 days. An
  identity's record (genesis and newest state) exports and imports, or
  comes from a server that knows it (`Client::fetch_identity_record`),
  and any one key acts for it there. A device pairs through a server by
  a 10-character code (`offer_relay_pairing`, `collect_relay_pairing`,
  `accept_relay_pairing`; the root terminal `fetch_relay_pairing`,
  `answer_relay_pairing`), for a root terminal with no camera.

- The server checks security key roots (P7-08): a credential, a state
  or a tie counts only from a root the identity has now, worked out from
  its genesis (carried, or kept once the identity is known here) and
  every root-changing state kept (at most 32 per identity). A server
  answers `identity_record` with what it keeps of an identity it knows,
  for recovery, and relays a pairing for a root terminal with no camera:
  a device holds its request under a 10-character code for 5 minutes,
  the terminal fetches it (5 tries) and answers once for the offered key,
  and the device collects the answer. Codes are tried on the strangers'
  budget.

- Portable identities can have security key roots (P7-08, protocol): a
  FIDO2 key's P-256 credential signs CTAP2 assertions under
  `portable.spoolframe.app`, with touch and PIN, over the same bytes a
  phrase root signs. An identity begins with a genesis of 1 to 8 roots,
  each signing it; one of a single phrase root keeps its id (its public
  key), any other's id is derived from the genesis. States list the
  roots added (each proving it is held, endorsed by its adder with the
  time) and removed, cumulatively, and a verifier works out the roots
  from all it holds: a removed root never comes back, and what it adds
  after its removal does not count. Credentials, states and tie proofs name
  the root that signed them. Additive: revision 14, and a phrase
  identity's credential and state read as before.

- SDK: a playback's share of its server's uplink reaches the app with
  its bitrate (PX-46). `Client::playback_shares()` gives each
  `PlaybackShare { handle, max_bitrate }` as the server tells it, and
  `ManagedPlayback::share()` the last one for that playback; the SDK
  used to drop the bitrate and keep the event to itself.

- Where a run of a remux ladder's encoded rung stops cutting at the
  copy's keyframes is worked out once, when the run starts. Every
  segment read rebuilt the run's list of keyframes to force, up to
  120 KiB, to find it.

- An HLS playlist states each variant at the size its encode writes. AV1
  on VA-API writes 64×16 sizes only, and its rungs are scaled to one
  (1296×540 written 1280×528), but the playlist still said the size
  asked for. The playlist and the admin playback detail now take it from
  the same function the filter graph does.

## 0.6.3 (2026-10-11)

- SDK: an HLS segment or a converted chunk can be read as it arrives.
  `ManagedPlayback::segment_stream` and `chunk_stream` (and
  `Session::read_segment_stream`, `read_chunk_stream`) answer first with
  the read's length, the segment's size and whether it is whole, then
  hand on the body piece by piece, so a bridge gives its player the
  first bytes of a segment while the rest is on the link instead of
  after the whole read. The link meter and the step-down count it as
  they count a read; a resume while a segment is arriving ends it with
  `PlaybackResumed`, as reading on from part-way does.

- SDK: the link meter has a reading on a slow link. It needed 4 MiB
  inside its 10 s window, which a 1 Mbit/s link never carries (1 MiB
  segments, or the apps' 512 KiB reads, one after another), so the Auto
  step-down of a single-rung conversion never fired there. Two seconds
  of the link busy are enough now. A converted read is metered whatever
  its length, timed from its body's first chunk (which is not counted,
  as it came with the response), where a body under 512 KiB was not
  metered at all.

- A remux ladder's encodes reach the 1 Mbit/s floor whatever the
  copy's rate. Three encodes were cut from a ladder of four, so a fast
  copy lost its lowest: 32 Mbit/s gave 16, 6.35 and 2.52 Mbit/s, and a
  slow link had nothing under 2.5. They are now spread from half the
  copy's rate down to the floor (16, 4 and 1 Mbit/s).

- A remux ladder's encoded rung keeps to the playlist to the film's
  end. A run's list of keyframes to force stops at what one argument
  holds (120 KiB). Past its last, the run cut where its encoder keyed,
  and segments there held other times than their numbers said: from
  about 1:55:50 in a two-hour film keyed every 500 ms. A segment past a
  run's last forced keyframe now starts a new run there, with a list
  of its own, as a switch does.

- A software HEVC encode (libx265) adds no keyframes of its own and
  writes IDR at the forced ones. It ignored ffmpeg's `-sc_threshold`
  and keyed every scene change, each one an extra HLS segment off the
  playlist. Its forced keyframes were open-GOP CRA pictures, which a
  player starting there after a switch or a seek could not decode.
  libx265 now gets `scenecut=0:open-gop=0`, and libsvtav1 `scd=0`, in
  their own parameters.

- The server log has a line for each rung switch of an HLS ladder, and
  for each run restarted for a segment it does not have, under
  `spoolframe_server::playback`. It gives the playback, the rung from
  and to, what the player asked for, and where the new run starts.
  It says whether the init came from the kept copy, the run that left
  that rung, or a new run, and for a new run how long its init and
  first segment took to be written (`ready_ms`).

- An AV1 encode on VA-API is written at a size its encoder codes as it
  is: a width of 64s and a height of 16s (1296x540 becomes 1280x528).
  AMD's encoder coded any other size padded (1344x544, and 1920x1082
  for 1080p) without saying so in the track. AVPlayer then met a
  sequence header in every key frame that its decoder setup did not
  have, and a switch to such a rung played the sound over a black or
  frozen picture for seconds.

- A player switching to another rung of a ladder gets its init segment
  from one run, not two. The run for a rung's init started past what
  the old rung had written. The player's next segment was behind that,
  so a second run started for it: two ffmpeg starts before a picture.
  For a 4K HDR film on nimble that was 8.5 to 11.4 s tone-mapped to
  H.264 with libplacebo, where an iPhone gives up on an init after 6 s.
  That run now starts at the segment after the last one the player
  read: 4.6 to 6.2 s, and 0.7 to 0.9 s for AV1 keeping HDR. A rung's init is also kept from the first
  run that wrote it, so a player coming back to that rung has it at
  once.

- A converted film resumed partway through is cut where its playlist
  says. Each segment a resumed encode wrote was about a second off the
  playlist's grid (American Sniper on VA-API), or a whole segment off
  for a film keyed every 10 s, and an iPhone switching quality there
  played the sound over a black picture or jumped back. The HLS muxer
  measures its cuts from the first packet it gets: the copied audio,
  which began at the source's keyframe before the seek, up to a GOP
  early. So it cut early, at whatever keyframe came next, including
  the encoder's own (VA-API adds one every 120 frames). Now an HLS
  encode keys only where it is forced (a long GOP, no scene cuts), and
  a resumed encode's copied audio starts at the seek.

- SDK: `Client::reachability(endpoint_id)`, how this device stands with a
  server, for an app's "can't be reached" details: the addresses, relays
  and lookup it keeps, whether relays are on for it as the dialler
  applies them, what each address lookup (mDNS, each pkarr relay) last
  answered about it, its last dial in this run (when, how long, the
  stage it stopped at: no address, connect, timeout, handshake, closed,
  Hello, refused; the error, the addresses dialled, and every path iroh
  knew of then), and the paths of the connection open now with their
  round trips. Plain serde structs. Iroh does not say how each path of a
  failed dial fared, so a failed dial lists the paths known, not a
  result for each.

- SDK: a saved server this device reaches through relays, yet knows no
  relay or lookup for, is looked up at n0 (dns.iroh.link) too. A server
  saved while its relays and discovery were off, which turned them on
  since, was unreachable off the LAN until the device next reached it
  on the LAN and heard its new relays (a tester's iPhone on 5G).

- Off the LAN, an encode is an HLS ladder again. The remux ladder left
  an encode off the LAN as one rung with nowhere lower to go: American
  Sniper on 5G played AV1 800p alone at a 10 Mbit/s share while the
  link fell to 2.5 Mbit/s, and stalled.

- Single sign-on settings keep an issuer's trailing slash. The web UI
  dropped it on save, and a provider whose issuer ends in `/`
  (Authentik's) then failed every sign-in with an unexpected issuer: an
  ID token's `iss` has to match the configured issuer exactly.

- Off the LAN in Auto, a remux is the top of an HLS ladder (PX-21): the
  copied original, then encodes under it from half its rate down, so
  AVPlayer starts low and climbs to the original while the link carries
  it, where one copied variant had nowhere lower to go (the 9.4 Mbit/s
  remux that never started on cellular). Every variant has the copy's
  segments: an encoded rung forces a keyframe at each of the source's
  keyframes and adds none of its own (no scene cuts, a 1000-frame GOP).
  Only the rung being read is encoded, as for any ladder, and a rung
  counts against the encode budget when it runs. The copy's rung counts
  at its peak when choosing where to start. On the LAN, and for Original
  or a chosen bitrate, a copy plays alone as before. `Rung` gains
  `video`, an encoded rung's own (lenient, `None` from an older server).

- Off the LAN in Auto, a copy (direct play or a remux) has to fit its
  peak under the cap, not only its average (PX-46): half again over the
  average, the rule an HLS variant's `BANDWIDTH` already used. A 9.4
  Mbit/s H.264 rip under a 10 Mbit/s share now converts instead of
  remuxing at peaks near 14 Mbit/s that the link could not carry. On the
  LAN, and for a quality the viewer chose, the average still decides.

- `network.congestion_control`: `"cubic"` (the default, as before) or
  `"bbr"`, how the server's QUIC paths pace what they send. Cubic halves
  its window on every lost packet, which on a lossy cellular link held a
  window of 20 to 30 KB at 80 ms, a few Mbit/s; BBR (noq's BBRv3) paces
  by the rate and round trip it measures. One choice for every
  connection, home ones too: noq builds each path's controller knowing
  neither its address nor whether it crosses the WAN. Applies after a
  restart; logged at start; in the web UI under Settings › Remote
  access with advanced settings shown, and the NixOS module's
  `network.congestionControl`.

- The SDK measures its link through HLS too (PX-46): HLS segments and
  progressive chunks are metered from their first byte, so the encode's
  wait is not counted, and a managed HLS playback in Auto steps down for
  a link slower than its segments need, as direct play did. A managed
  playback follows `Event::PlaybackShare` by itself.
  `SdkError::WanStreamsFull { max }` is new.

- Settings › Remote access has an upload card (PX-46): the budget, the
  most playbacks outside at once and the admins' share, and *Measure the
  upload*, which times three 10 MB uploads to Cloudflare's public speed
  test (`admin.uplinkMeasure`) and offers 80% of their median as the
  budget. With advanced settings shown, *Also home* edits
  `network.lan_prefixes`. The NixOS module has `lanPrefixes` and
  `uplink.{budgetMbps,maxStreams,ownerSharePercent}`.

- PX-46, the WAN uplink budget: a playback off the LAN with Auto
  quality is planned under its share of `network.uplink.budget_mbps`
  (0, the default, is no limit), split equally between the playbacks
  off the LAN, the admins' together holding
  `network.uplink.owner_share_percent` (50) while they play beside
  anyone else. `network.uplink.max_streams` refuses one more with
  `WanStreamsFull { max }`. As playbacks start and end, the others are
  told their new share (`Event::PlaybackShare`, for a move of 15% or
  more, after a few seconds' settling) and re-plan. The LAN is now told
  by the server's own subnets: a phone on the home's IPv6 /64 is `lan`,
  one on 5G `direct`, and `network.lan_prefixes` adds ranges (a
  WireGuard network). On the LAN, Auto plays the original as before.

- The link to a playing device, in the log and the web UI: every 10 s
  while a device has a playback open, a `link` line
  (`spoolframe_server::link`) gives its connection's path, round trip,
  congestion window, MTU, open paths, the rate sent and received, packets
  lost and the share of them, congestion events, and the path changes in
  those 10 s. When a playback ends, a `playback link` line sums it up
  beside "a playback ended": seconds, the average rate, the largest
  round trip, the loss, the congestion events and path changes, and the
  seconds on a LAN, direct and relayed path. Server › Playback's detail
  shows the same in a Link card (`PlaybackRow.link` in the admin API,
  left out by an older server). The "connection path" line logs the
  first change, then at most one every 10 s that counts the changes
  since and the paths they went between: a phone flipping between two of
  its cellular IPv6 addresses wrote several lines a second.

- Relays are a choice per server in the SDK. `ClientOptions::relays`
  (on by default) is the default; a saved server may choose its own
  (`ServerEntry::use_relays`, `Client::set_server_relays`): `Some(true)`
  reaches it through its relays even with the client's off,
  `Some(false)` never, `None` follows the client's. Its relays are an
  editable list (`ServerEntry::relays`, `relays_edited`,
  `Client::set_server_relay_urls`): what its `ServerAddresses` event and
  an invite's link name, until the user edits it; empty gives it back.
  Acting on an invite whose link names relays is consent to them: a
  device with relays off connects, redeems (P6-08's token included) and
  saves through them, and the saved server chooses them (`Some(true)`).
  The endpoint now always has relays as a way to dial, with an empty
  relay map (no home relay, nothing contacted at start, never probed);
  "off" is kept per server by dialling it with no relay URL and by
  dropping the relay URLs from address lookups' records of it.

- A playback is planned for the screen as it is now (PGPU-06):
  `playback_plan`, `start_playback`, `change_subtitle` and
  `change_quality` take an optional `display` (`DisplayCapabilities {
  bit_depth, hdr }`) over the HDR formats and bit depth the app gave at
  `Hello`, and the playback keeps it for its re-plans. An Apple TV
  whose display mode changes while the app runs (Match Dynamic Range)
  no longer has HDR sent to an SDR mode, or a tone map for an HDR one,
  until the app is opened again. SDK: `PlaybackOptions::display`, and
  `Session::playback_plan_on` (`PlaybackOptions` is no longer `Copy`).
  Wire revision 14 still: a request without it plans as before.
- Each wire field added since 0.6.0 that a peer may leave out is
  marked `compat(v1): required at the protocol reset`, for PX-16's
  reset to revision 1: `ClientCapabilities.hardware_video`, the
  `display` fields, `ConvertedVideo::Copy.dolby_vision`,
  `MediaTracks.bit_rate`, `VideoTrack.bit_rate`, `Episode.year`,
  `Episode.air_date`, and the pairing `Credential` frame's `servers`.

- A relay on the server's own side of the NAT is no longer asked what
  address it sees the server at (QUIC address discovery): one whose name
  resolves to a private, loopback, link-local or CGNAT address, to one of
  the host's own, or to the server's public address (the router's
  hairpin). From inside the NAT it saw a private address where n0 saw the
  public one, and iroh warned every report that "IPv4 address detected by
  QAD varies by destination". The relays are placed again as the
  server's addresses change, and every 10 minutes; one at a public
  address not yet placed is left unasked beside n0 and asked alone. It
  still carries connections. A relay outside (a VPS) is asked as before.

## 0.6.2 (2026-10-10)

- PGPU-06, Dolby Vision: the probe reads the DOVI record's profile,
  level and base-layer compatibility. A Dolby Vision film for a device
  that shows its base layer's HDR (HDR10, HLG) but not Dolby Vision is
  copied as that base layer, no longer converted and tone mapped; for
  one that shows Dolby Vision, profiles 5 and 8 are copied labelled so
  (`ConvertedVideo::Copy.dolby_vision`, optional): muxed with
  `-strict unofficial` so the init segment carries `dvvC` (checked on
  profile 8.1), profile 8 tagged `hvc1` with
  `SUPPLEMENTAL-CODECS="dvh1.08.LL/db1p"` (`db4h` HLG), profile 5 tagged
  and named `dvh1.05.LL`. Profile 7 is always its HDR10 base layer, its
  enhancement layer left out of an HLS copy. Profile 5, which has no base
  layer, is converted through libplacebo applying its RPU: to HDR10 in
  10 bits for a device that shows it, or tone mapped, on a card that
  runs libplacebo whatever `transcode.tone_map` says.
- PGPU-06 in the web UI: Settings › Playback has Output codecs, a list
  of AV1, HEVC and H.264 to drag into order (by a pointer, a finger, the
  arrow keys on a row's grip, or its up and down buttons), each ticked
  to be used, saying which GPU here encodes it. The Server page's GPUs
  card says what a 4K HDR10 film becomes for an HDR screen that decodes
  AV1, one that does not (Apple TV 4K) and an SDR screen, and on which
  card (admin API `TranscodingStatus.picks`); its routes table has a
  row with HDR kept (`RouteJob::KeepHdr`), and a route whose cards are
  all full ends in "next codec" where a playback takes the next codec,
  software encoding H.264 alone.
- PGPU-06, what a kept-HDR encode writes: 10 bits on every path (VA-API
  scales its decoded frames in `p010` and uploads `p010` from memory;
  CUDA keeps the depth) on an encoder that took a 10-bit test frame, 8
  bits on any other; HEVC as Main 10; BT.2020 and the source's transfer
  said in the stream. HDR10's mastering display and light level metadata
  come through VA-API and NVENC into the fMP4 init segment (`colr`,
  `mdcv`, `clli`), checked on an RX 7900 XTX and a GTX 1060; QSV is not
  checked. The HLS playlist names what is written: Main 10 or AV1 10-bit
  (`av01.0.<level>M.10`, the level by height and frame rate) and PQ or
  HLG for kept HDR, Main or 8-bit with SDR for a tone map. Pictures
  burned into a 10-bit output on VA-API are laid over on the CPU, as on
  NVIDIA.
- PGPU-06, the GPU's output codecs: `transcode.video_codecs` orders the
  codecs a GPU encodes to, `["av1", "hevc", "h264"]` if left out. A
  conversion takes the first the client plays (and decodes in
  hardware, where it says: `ClientCapabilities.hardware_video`, new and
  optional) that a card with room encodes; with none, it is encoded in
  software, which is now H.264 only: libx265 and SVT-AV1 are no longer
  tried or used, a spill to software included. An HDR film for a
  screen that shows its HDR, with 10 bits allowed, keeps it in HEVC or
  AV1 on a card whose encoder took a 10-bit test frame (detection tries
  one per GPU HEVC and AV1 encoder) rather than going to H.264 tone
  mapped: on an RX 7900 XTX 16× real time and 0.4 s of CPU for 30 s of
  4K HDR10 against 2.0× and 9.2 s with libplacebo's tone map. Dolby
  Vision keeps its base layer's HDR10 or HLG; profile 5 has none, and is
  tone mapped. The NixOS module has `transcode.videoCodecs`.
- A conversion whose GPUs are all full is encoded in software instead
  of refused as busy: it decodes (and filters, where it can) on the
  first card that decodes the source and draws on the CPU's budget,
  `transcode.max_jobs`; only with that full too is it busy. The GPUs
  card's routes end in "CPU" accordingly, and in "busy" only where
  software cannot encode the codec either.
- `transcode.tone_map = "auto"` (the default) tone maps HDR with
  libplacebo on the job's GPU whatever `transcode.gpu_filters` says; it
  used to stay on the CPU while GPU filters were off. With GPU filters
  on, the GPU driver's own tone map (Intel's `tonemap_vaapi`) still
  comes first. A 4K HDR film to 1080p SDR costs about 2 s of CPU per
  20 s of film on a GTX 1060, against about 120 s on the CPU. `"cpu"`
  keeps the old picture where it matters.
- A session's renewal is written once when requests arrive together:
  each found it due and wrote it, one after another, so a slow disk held
  every one of them (four web UI requests waited 2.3 s). Now the first
  writes and the rest find it written, for web, device and portable
  sessions alike.
- The server's own relay serves TLS 1.3 only (glm L-3), from its PEM
  files and from ACME alike; rustls' defaults had it offer 1.2 as well.
  Every iroh client speaks 1.3; a client of 1.2 alone is now refused.
- The server's own relay (P6-04) cuts a device it carries once that
  device is no longer let through (glm L-1). It asks the main server
  again about each endpoint it carries every 5 s, so a device signed out,
  a session ended, or an invite or grant revoked stops being relayed
  within about 10 s; before, the gate ran only when a connection opened,
  and iroh keeps one relay connection per endpoint, so such a device
  kept relaying until it happened to reconnect. The 60 s answer cache now
  bounds only whether a connection is let through. The wire is
  unchanged.
- The GPUs card moves from the Overview to the Server page, under "This
  server", and says more plainly where conversions go. Each cell of its
  table is the order the server's pick tries the cards in: the first
  choice, then each next while the ones before are full (the pick asked
  again with them counted full), ending in "busy" where a GPU encode is
  then refused, since it never falls back to the CPU; a next card that
  does less of the job says so. A tone map or burn-in on the CPU says
  why, from the server: GPU filters being off (with a pointer to
  Settings › Playback), a software encode, a CPU decode, or the notes a
  job logs. What a card lacks names a filter as its API's own ("VA-API
  tone map (tonemap_vaapi)"), so it no longer reads as contradicting
  "Tone maps: libplacebo (own)". In the admin API, a route's card and
  share move into `steps`, beside `busyAfter`; each step has `cpuWhy`.

## 0.6.1 (2026-10-10)

- The web UI's Overview shows the GPUs (PGPU-05): a card for each GPU
  encodes run on, as the server's start lines say it (its API, render
  node or CUDA index, discrete or integrated and how that was known, the
  `transcode.gpus` entry that took it, its GPU jobs now and its limit,
  what it encodes, decodes, filters and tone maps with, and what it
  lacks); the host's other GPUs and why they do nothing (no entry takes
  them, or none of their tests passed); and the entries that took no
  card. Under them, where typical conversions run now: H.264, HEVC and
  AV1 sources to each of H.264, HEVC and AV1, an HDR10 film tone mapped
  to SDR, and a film with picture subtitles burned in, each cell the
  card the jobs' own pick chooses and how much of the job it does
  there. In the admin API, `serverStatus`'s `transcoding` gains `gpus`,
  `otherGpus`, `gpuNotes` and `routes`.
- P7-03, guests on a shared device: a device-local "guest sign-ins"
  setting in the SDK, off by default, and pairing by QR code. A TV
  with it on shows a code; the guest's phone scans it, shows "Authorize
  <TV>?" with the TV's key fingerprint, and its root signs a device
  credential that goes back over a direct Iroh connection on the new
  ALPN `spoolframe/pair/1`. No server takes part, and the client
  protocol is unchanged. With the setting off the device shows no code
  and takes no pairing; each refusal is logged as the server logs its
  own. Guests are listed and signed out one by one. The TV learns
  which identity is pairing, and the fingerprint to show beside the
  phone's, as soon as the phone connects (`Pairing::connected`), before
  the person authorizes.
- P7-06, signing in with a portable identity (wire revision 14): a
  device with a credential signs in to a server by signing the server's
  nonce with its key (`begin_portable_sign_in`, then
  `finish_portable_sign_in` with the credential, the proof and the
  identity states the device has). Local-first: an identity tied to an
  account here signs in as that account; an untied one with a grant
  here as itself, a portable session that browses, plays and keeps
  watch state of its own, and gets `not_for_portable_users` for what
  only an account here has (password, PIN, passkeys, devices,
  sessions, ties, approving sign-ins). Every refusal is
  `invalid_credentials`, counted as a wrong guess. Grants are not
  users: the users list never shows them; the admin API lists and
  revokes them (`grantList`, `grantRevoke`), as do
  `spoolframe-server grant list|revoke` and the web UI's Invites page
  ("Guests with their own identity"). Revoking a grant ends its
  sessions at once. A device signed in only as a portable user is a
  friend's on the server's relay, not the owner's.
- P7-05, inviting a portable identity: `inviteCreate` (and `invite
  create --kind portable-account`, and the web UI's "For: A guest with
  their own identity") makes a `portable-account` invite. Its link says
  `kind=portable-account`. The guest's phone redeems it with its own
  device credential (`redeem_portable_invite`): the server grants the
  identity access, makes no account, and signs it in. A code redeemed
  the other way is `wrong_invite_kind`, and keeps its use. `federation`
  invites stay refused until P8.
- The SDK side of P7-05 and P7-06: `Client::redeem_invite_portable`
  joins a server with a guest invite as a portable identity (the root's
  phone signs itself a credential, `Portable::own_credential`);
  `Client::sign_in_portable` signs in with this device's credential,
  kept as a profile (`SignInMethod::Portable`, `SavedProfile::portable`)
  that signs in again with no password. Pairing hands the TV the
  servers the phone signs in to as the identity (`Paired::servers`),
  pinned on the TV before `Pairing::wait` returns. `InviteInfo::kind`
  says which redemption a link wants; `SdkError::WrongInviteKind` and
  `SdkError::NotForPortableUsers` are new.
- P7-05/P7-06 after review, the server:
  - A session a credential opened (a guest's, or a tied account's)
    ends when the credential does, and at once when an identity state
    revoking its key arrives; it is never renewed past the credential's
    expiry. Its key is checked on every use too.
  - A tied account's session opened with a credential counts as signed
    in long ago: adding a passkey, approving a device, trusting one,
    removing a passkey and tying or untying ask to confirm first.
  - A revoked guest is kept as a tombstone: the invite that brought
    them, or any made before the revocation, cannot bring them back
    (`invite_invalid`, its use kept). The grants list shows live ones.
  - A sign-in carries at most 2 identity states, each the credential's
    own identity's; the credential is checked before them, and they are
    kept only for an identity tied or granted here.
  - A tied identity redeeming a guest invite signs in as its account;
    no grant is made and no use taken. A redemption whose credential
    holds is not counted as a guess whatever the code. Racing
    redemptions of one invite no longer fail as internal errors.
  - A guest's session gives its device the normal connection limits,
    not a local user's standing with the strangers' sign-in budget.
- P7-06 after review, the SDK: a phone hands a paired TV only the
  servers it has verified; the TV pins them unverified (a password
  sign-in there shows "Not verified"), never changes a pin it had, and
  `sign_in_portable` works on such a pin.
- An episode says when it first aired, for the apps' "2019": `Episode`
  has `year` and `air_date` (`"YYYY-MM-DD"`, `spoolframe_types::
  CalendarDate`), from Plex's `year` and `originallyAvailableAt`; with
  only the date, the year is the date's. Both are `null` where Plex has
  neither. Both are optional on the wire: an episode from an older
  server, without the keys, reads as `null`, and `PROTOCOL_VERSION`
  stays. Items come from Plex on each request, so existing libraries
  have them at once, without a rescan. The web UI's item page shows
  "Aired", and its Year column covers episodes.
- A file's bit rate, for the apps' "4K · Dolby Vision · 42 Mbit/s":
  `MediaTracks` has `bit_rate`, the whole file's average in bits per
  second, and `VideoTrack` has `bit_rate`, the picture's alone. The
  file's is what the container says, else its size over its length; the
  picture's is what an MP4 says of the stream, else a Matroska muxer's
  `BPS` tag, else `null`. Both are optional on the wire as above, and
  `PROTOCOL_VERSION` stays. Files are probed when asked about, so
  existing libraries have them at once, without a rescan. The
  playback planner's bit rate check now also covers a file whose
  container states no rate.
- PX-44, invites made in the apps: an admin's session makes, lists
  and revokes invites over the client protocol as the web UI's Invites
  page does, with the same kinds, limits and store (`create_invite`,
  `list_invites`, `revoke_invite`; `Session::create_invite`,
  `Session::invites`, `Session::revoke_invite` in the SDK). Making and
  revoking need a recent confirmation (`recent_sign_in_required`, then
  `confirm_password` or a passkey); anyone but an admin is the new
  `admin_required`. Each invite now says where it was made, the web UI,
  the CLI or an app's device (`created_from`), and who by, with their
  display name; those made before are the web UI's, or the CLI's.
  Additions to wire revision 14, not a new one.

## 0.6.0 (2026-10-09)

- An invite's holder on your relay (P6-08): a device redeeming an
  invite relays as the invite's kind says before it has an account. An
  invite that makes an account here, admin or consumer, is an owner's;
  a portable user's (P7) or a server's (P8) a friend's. The SDK reaches
  the link's relays with a token made from the code and its own key,
  until the invite is redeemed. A token that matches no live invite
  counts as a wrong invite code. The relay-access question gains an
  optional `invite`; its ALPN stays `spoolframe/relay-access/1`, and an
  older server ignores it.
- PX-22, the server side:
  - Any string setting may name an environment variable as
    `${SF_ENV_NAME}`. Only `SF_ENV_` variables are read; an unset one
    stops the server (or refuses the change) naming it. `config show`,
    the settings API and runtime.ucl keep the reference.
  - `auth.oidc[].client_secret`, read after `client_secret_file` and
    before the secret pasted in the web UI. The runtime layer takes only
    a `${SF_ENV_…}` reference; a provided file's literal one shows as
    `(hidden)`.
  - The settings API's restart-pending entries carry `running`, what
    the server runs with until it restarts.
- PX-22, the web UI:
  - Every network setting: the app and Plex discovery ports on the
    Server tab; the relays, relay keys, pkarr record and the addresses
    devices are told on Remote access. Lists are edited one entry a
    row.
  - Settings › Sign-in providers: SSO providers added, changed and
    removed. The client secret from an environment variable (saved as
    `${SF_ENV_<NAME>}`, recommended), pasted (kept unencrypted on the
    server's disk, as the form says before the field), or from a file.
  - Playback: when frame previews are made, how often, their cache and
    the artwork cache (in GiB), and when an item counts as started and
    as watched. Security: the media tools and their sandbox.
  - A restart setting changed since the start shows what the server
    runs with now and after the restart.
  - "Show advanced settings", off by default and kept per browser, hides
    the settings few servers need; a tab with hidden ones set says how
    many.
- At least one enabled admin keeps a password: the last one with a
  password cannot be demoted, disabled or have it removed, setup cannot
  finish without one, and a server set up before says so at start.
- `passwordRemove` (a user's own) and `userRemovePassword` (an admin's),
  each after a recent sign-in, and never a user's last way to sign in.
  Their other sessions end and trusted devices are forgotten, as with a
  new password.
- The web UI's setup asks for the first admin's password, the passkey
  optional; My profile and a user's page remove a password, after
  saying what that ends.
- The web UI says when it is open over plain HTTP across the network:
  above the sign-in form, in a banner on every admin page, and at the
  setup page's insecure cookies switch. The password and the session
  can be read on the way; HTTPS or an SSH tunnel to localhost is the
  fix. The wizard's Access step names those first, insecure cookies
  last.
- Portable identities begin (P7-01): the client SDK makes a root
  signing key with a 24-word BIP-39 recovery phrase, recovers the same
  key and `PortableUserId` from the phrase on any device, and keeps
  several identities apart in the app's storage. The root stays on the
  device; the server and the protocol do not build the phrase code, and
  nothing on the wire changes yet.
- Portable device credentials (P7-02): the root signs a 90-day credential
  for each device's own key, and revokes keys with a signed, versioned
  identity state that stamps each revocation with its time. The
  protocol crate defines both, and a device's proof of its key, as fixed
  signed byte layouts (PROTOCOL.md "Portable identities"); the SDK
  issues, installs, renews and revokes them, and gives a device a fresh
  key once its old one is revoked. Revocation only grows: the server
  refuses a credential whose key any valid state it has seen revokes,
  older revisions included, and drops a revocation once no credential
  it could stop can still hold (90 days and 5 minutes). No request
  carries them yet (P7-06). The root's phone keeps the devices it
  issued to, under a label the user gives (`Portable::issued`: the
  newest credential per key, and whether it is revoked), and
  `Portable::list` says whether each identity's root is still there,
  which a restored backup that leaves out device-only secrets is not.
- Ties (P7-04, wire revision 13): a signed-in local account ties itself
  to a portable identity. The server gives the session a nonce
  (`TieBegin`, 5 minutes, used once); the phone signs it with the root,
  or a TV with its device key and credential, over the server's id, the
  nonce, the identity and the username (`TieFinish`), so the proof
  works nowhere else. One identity per account, one account per
  identity on a server; an account already tied severs first
  (`Untie`). Each needs a recent sign-in. The tie is a row beside the
  account: severing it leaves sessions, passkeys and watch state as
  they were. `WhoAmI` and the admin API's `UserInfo` carry it, and the
  web UI shows it as a badge on a user's page and in My profile, with
  Sever (`admin.userUntie`, `me.portableUntie`); tying is done from the
  phone app only. The SDK ties with `Session::tie` and severs with
  `Session::untie`. Signing in with a tied credential is P7-06.
- An encoded HLS playback's first segment is 2 s (PX-26): the grid is
  0, 2, 4, 8, 14 s… and the player has a segment two seconds into the
  encode, not six. A copied video is still cut at its keyframes, audio
  alone every 6 s. A run for one of the first three segments starts
  from 0. The forced keyframes count from the run's first frame, where
  ffmpeg's HLS muxer counts its cuts from, so they no longer drift off
  the grid (at 23.976 fps they fell 7 s behind over two hours). A
  capped encode's BANDWIDTH is now twice its cap: what a 2 s segment
  can hold.
- A remux over HLS starts without reading the whole file first (PX-25):
  a copied video's keyframes come from the file's own index, Matroska's
  Cues or MP4's sync sample table, read in a fraction of a second where
  every packet took a minute or two on a 4K remux. The index is used
  only after ffprobe finds exactly its keyframes in four intervals
  between them; a file without one, or with one that misses keyframes,
  is read whole as before. The reader is bounded (48 MiB read, 32 MiB of
  times) and has a fuzz target, `keyframe_index`.
- Frame previews made ahead also wait while a remux runs and while a
  converted playback is being prepared (its keyframes read), not only
  while an encode runs.
- Server › Playback says how each playback is made (PX-24), from the
  plan and the filter graph the server built: delivery (direct, remux,
  transcode), decoder (software or the GPU's API), video encoder with
  its codec, HDR tone mapping and subtitle burn-in (GPU, CPU or none),
  and the output's bitrate measured from the segments written beside
  the encoder's target, with its size. A playback's page also shows its
  start: request to plan, the keyframes' read (from the index or a full
  scan), and the first segment ready; the server logs the same once per
  start as `playback start timed`. The "playback started" line's
  `plan=` says `remux` or `transcode` where it said `converted`.
- An NVENC encode decodes on NVDEC (PGPU-01): `-hwaccel cuda`, the frames
  back in memory, so tone mapping, burn-in and scaling run on the CPU as
  before. Detection tests NVDEC per codec and depth (H.264, 8- and
  10-bit HEVC and AV1, VP9) where NVENC works, and a source it did not
  decode in a test, or one whose GPU decode fails, decodes in software.
  The transcoding line, the admin API and the Playback step's encoder
  list name what each GPU decodes (`hevc 10-bit (nvdec)`), and a
  playback's page says `GPU · NVDEC (CUDA)`.
- NVENC and NVDEC start under the media sandbox: CUDA names a thread
  through `/proc/self/task/<tid>/comm` and reads `/proc/self/maps`, and
  failed with `CUDA_ERROR_OPERATING_SYSTEM` when Landlock refused them.
  A run on the NVIDIA GPU may now write its own threads' names and read
  its own `maps`, and nothing else of `/proc`; other runs still have no
  `/proc` at all. A run on a GPU opens only that GPU's device nodes: a
  VA-API run no NVIDIA node, an NVIDIA run no render node.
- A failed test encode or decode at start logs what ffmpeg said last
  (`stderr=`): as a warning for a family `transcode.hardware` names, at
  debug for one only `auto` tried. Before, a GPU left out said nothing
  of why.
- A video encode runs on the one GPU that does the most of it (PGPU-02).
  With `transcode.hardware = ["nvenc", "vaapi"]` the encoder was the
  first family that encodes the output codec, and the source decoded on
  it or on the CPU. Now each family that encodes the codec is ranked:
  the whole job on it (decode, then tone map, picture burn-in and scale
  on the GPU), decode and encode with the filters on the CPU, or encode
  only; the best wins, the list's order between equals. A GTX 1060
  beside an AMD GPU sends an AV1 film to the AMD GPU, which decodes it,
  and a film both decode to NVIDIA unless the AMD GPU also runs its
  filters (VA-API scales on the GPU, NVDEC's frames scale on the CPU, so
  a downscale goes to VA-API). A job never decodes on one GPU and
  encodes on another. A software encode decodes on the first GPU that
  decodes the source, NVDEC too now. A run whose GPU decode fails runs
  again in software on the same encoder. Server › Playback's plan and
  "How it is made" name the encoder the run picked.
- A family `transcode.hardware` names that lacks a codec logs one line
  at info, `nvenc lacks: av1 encode, av1 decode, av1 10-bit decode`,
  rather than a warning per failed test at every start; each test's
  stderr is at debug. A named family with no working encoder still
  warns, now with its first failed test's stderr.
- With `transcode.gpu_filters` on, an NVIDIA job filters on the GPU too
  (PGPU-03): NVDEC's frames stay there (`-hwaccel_output_format cuda`),
  `scale_cuda` scales them (and makes a 10-bit source 8-bit for H.264),
  and picture subtitles are uploaded and burned in with `overlay_cuda`.
  NVIDIA tone maps on the CPU, so an HDR film, or one with text burned
  in, filters all on the CPU as before. Detection tries both filters
  with a short run where NVENC and NVDEC work; one that fails stays on
  the CPU and shows in the `nvenc lacks: …` line, and the transcoding
  line says GPU filters per family (`vaapi: tone map, overlay; nvenc:
  scale, overlay`). Such a job weighs as all on the GPU, the playback
  page says its burn-in ran there, and one whose CUDA filters fail runs
  again decoded in software with the CPU's filters. With GPU filters on,
  a 4K film made 1080p that both GPUs decode now goes to NVIDIA when it
  is first in `transcode.hardware`, and a picture burn-in to NVIDIA over
  an AMD GPU (Mesa has no `overlay_vaapi`).
- The server hardens its own process as it starts, for every
  subcommand (PX-31): it is not dumpable, so another process as the same
  user can no longer read its `/proc/<pid>/environ` (the `SF_ENV_`
  secrets) or memory, nor attach a debugger (root still can); it gains
  no privileges from a setuid program it runs; it dumps no core; and a
  seccomp deny-list refuses, with `EPERM`, the calls it never makes:
  `ptrace`, `process_vm_*`, `bpf`, `perf_event_open`, `userfaultfd`,
  `io_uring_*`, the mount calls, `unshare`, `setns`, a `clone` into a
  new namespace, keyrings, modules, `kexec`, `reboot`, swap, `acct`,
  `quotactl`, `open_by_handle_at`, a persona other than Linux's, and on
  x86_64 `iopl`/`ioperm`. Processes, threads, every socket family and
  the media tools' own confinement are unchanged; their filter stacks on
  top. A restart in place keeps the filter rather than load it twice.
- An HDR film is tone mapped on the GPU with libplacebo (PGPU-04).
  `transcode.tone_map` (live; Settings › Playback): `"auto"`, the
  default, takes the job's GPU's own tone map (`tonemap_vaapi`, Intel),
  else libplacebo on the job's GPU through Vulkan, else the CPU, and the
  CPU while `transcode.gpu_filters` is off, so a setup that tone mapped
  on the CPU still does after the upgrade; `"cpu"`, `"gpu"` and
  `"libplacebo"` force one, a job whose GPU lacks it tone mapping on the
  CPU (noted once), and one no GPU here runs is a warning at start.
  NVIDIA's libplacebo shares ffmpeg's Vulkan device: the film decoded on
  it (`-hwaccel vulkan`), tone mapped and scaled there, and downloaded in
  8 bits to NVENC (fulcrum's GTX 1060: 4.0× real time and 2 s of CPU
  against 2.0× and 120 s on the CPU). On AMD, libplacebo makes its own
  Vulkan device, the frames going through system memory: VA-API decodes
  into memory, libplacebo tone maps and scales, the result is uploaded
  to `h264_vaapi` (an RX 7900 XTX here, 20 s of 4K HDR10 confined:
  1.7× real time and 8.4 s of CPU against 1.4× and 181 s on the CPU).
  The run's jail opens only the job's render node, so RADV lists only
  that GPU and libplacebo's own device lands on it; unconfined, Mesa's
  device-select layer is told its PCI ids. A burn-in goes over
  libplacebo's output on the CPU. Detection tries libplacebo per family
  with a one-second confined run; the transcoding line says `GPU tone
  maps: vaapi: libplacebo (own); nvenc: libplacebo (shared)`, a failure
  shows in `… lacks: libplacebo tone map`, and `spoolframe status` and
  Settings › Playback list them. Placement counts a GPU tone map as on
  the GPU; a libplacebo job with nothing burned in weighs as all on the
  GPU; a libplacebo failure before the first output runs again decoded
  in software with the CPU's tone map; Server › Playback says which tone
  map ran (`libplacebo (shared)`, `libplacebo (own)`, `VA-API`, `CPU`).
- An `experimental { }` block, for switches that may change or go away
  without notice: the server warns of each one on at start, and the web
  UI shows them only with Show advanced settings on (Settings ›
  Playback › Experimental). The first is `libplacebo_shared_on_amd`
  (off): libplacebo on an AMD GPU uses ffmpeg's Vulkan device, derived
  from the VA-API one, falling back to its own at detection where that
  fails, as it does on RADV today.
- The package, the Docker images and the dev shell ship nixpkgs'
  ffmpeg-headless with libplacebo and a shader compiler (`nix build
  .#ffmpeg`): 330.5 MiB against 305.4 MiB.
- Docker images by GPU, sharing every layer but the drivers' (the
  server's closure is layered the same way in each): `:<version>`
  (`.#docker`, the default, 1.5 GiB) for any GPU or when unsure, with
  nixpkgs' whole Mesa (radeonsi, r600, iris, crocus, nouveau, virgl, d3d12
  for Docker Desktop on WSL2, zink, llvmpipe; RADV, ANV, hasvk, dzn,
  lavapipe) and Intel's VA-API drivers iHD and i965; `:<version>-slim`
  (`.#docker-slim`, 587 MiB) for a recent AMD or Intel GPU, with a Mesa
  trimmed to radeonsi, RADV and ANV (172 MiB, no LLVM) and iHD;
  `:<version>-nvidia` (`.#docker-nvidia`, 449 MiB) for NVIDIA, no Mesa;
  and `:<version>-cpu`, the `-nvidia` image under a second tag, for a
  machine with no GPU (a 4K HDR film to 1080p in software takes roughly 6
  cores per stream at real time). Before, the image had no AMD or Intel
  VA-API driver. NVIDIA's Vulkan driver works in every one (checked on
  fulcrum's GTX 1060 under CDI): the images carry libX11, libXext and
  glvnd's `libEGL.so.1`, which it loads and the toolkit does not mount,
  set `NVIDIA_DRIVER_CAPABILITIES=compute,video,utility,graphics`, find
  the toolkit's Vulkan manifest in `/usr/share/vulkan/icd.d`,
  `/etc/vulkan/icd.d` or a NixOS host's `/run/opengl-driver`, and its
  libraries in `/usr/lib64`, `/usr/lib/x86_64-linux-gnu` or `/usr/lib`.
- SIGHUP reloads the server's config (PX-33). The config file and
  `runtime.ucl` are read and checked again as at start; one that does
  not load changes nothing, and an ERROR says what is wrong and in which
  file. Live settings apply through the same path as a change in the web
  UI (the Plex catalog, watch rules, job limits, previews, sign-in,
  metrics, logs, telemetry); restart settings are pending, Settings
  showing "Now / After restart". A runtime value still wins over the
  file's unless the file is locked. Encoders are detected again, as
  SIGHUP did before, and the config's warnings are logged again. One
  line says what happened: `SIGHUP: config reloaded: applied name;
  after a restart: network.mdns; unchanged otherwise`, or `nothing
  changed`. A reload and a settings change never interleave, and
  reloads run one at a time. The admin API's `configReload` (a recent
  sign-in) and `spoolframe-server config reload` do the same; the NixOS
  module's unit has `ExecReload`, so `systemctl reload spoolframe` does
  too, and in Docker `docker kill -s HUP <container>`.
- A server uses every GPU it has, several of one API too (PGPU-05):
  `transcode.gpus` lists entries in order of preference, each an `api`
  (`nvenc`, `vaapi`, `qsv`) and either `pick` (`all`, the default, every
  card best first; `best`; `dgpu`; `igpu`) or one `device` (a CUDA index,
  or a render node, by-path links accepted), and `max_jobs` for its
  cards. Left out, every card of every API, NVIDIA first. Detection runs
  on each card, confined to it; a card's rank is how much detection found
  it does (encodes, decodes by depth, GPU filters), discrete before
  integrated among equals. Discrete or integrated comes from the kernel:
  NVIDIA is discrete, amdgpu says (its APU flag), Intel's iGPU is PCI
  00:02.0. Each conversion runs on the card that does the most of it,
  across entries, then in the entries' order and rank, skipping a card
  that runs its most jobs; `transcode.max_gpu_jobs` is now each card's
  limit, and the status sums them. A job's ffmpeg may open its own
  card's nodes only, and an NVIDIA job is shown its one card by CUDA
  (`CUDA_VISIBLE_DEVICES`, PCI order). The start's log has a line per
  card: name, node, discrete or integrated and how that was known, its
  entry, what it does and lacks. A host with one GPU runs as before.
  libplacebo's tone map is tested on each card, confined to it, and a
  card that runs it counts the tone map as on the GPU; a reload (SIGHUP,
  `configReload`) detects again on the cards found at start.
  Server › Settings › Playback edits `gpus` among the advanced settings;
  the NixOS module has `transcode.gpus`, and allows every DRM node for a
  VA-API pick (its cards are only known at start), a device's node alone
  otherwise.
- `transcode.hardware` and `transcode.vaapi_device` are deprecated and
  will be removed in a later release. They are still read, as the `gpus`
  they mean (each family every card of it; VA-API on `vaapi_device` alone
  when that is set); setting `gpus` too is refused. A warning at start,
  `config set`, `config show`, the settings API and the web UI each name
  the exact `transcode.gpus` to write instead; the web UI shows them only
  while they are set, with a Convert button for runtime settings. The
  NixOS options `transcode.hardware` and `transcode.vaapiDevice` are null
  by default now, deprecated, and warn with the `gpus` equivalent.

## 0.5.0 (2026-10-09)

- The project skeleton, made with `foundry-make` from `__templates/rust`.
- The crate layout: permissive `spoolframe-types`, `-protocol` and
  `-client-sdk`; AGPL `spoolframe-plex` and `spoolframe-server`. A workspace
  test keeps the permissive crates from reaching an AGPL crate.
- `spoolframe-server --config <file>` loads a UCL config (schema
  `spoolframe.server.v1`, `state_dir`); unknown and repeated keys fail.
- `spoolframe-types`: the public media model (libraries, movies, shows,
  seasons, episodes, artists, albums, tracks, artwork, playback state) and
  namespaced string IDs such as `plex:movie:12345`.
- `spoolframe-catalog`: the `Catalog` trait (libraries, paged listings, an
  item with its children, search, media file path).
- `spoolframe-plex`: `PlexCatalog`, reading movies, shows and music from a
  Plex Media Server on the LAN, with an optional token.
- The server config has a required `plex { url; token_file; }` section
  (`token_file` optional). At startup the server lists the Plex libraries,
  and only warns if Plex is unreachable.
- Plex path mapping: `plex.path_mapping` rewrites the paths Plex reports
  to local ones (component-wise, longest prefix, library-scoped rules
  first). `media_path` returns only readable local files, and its error
  names the Plex path, the rule and the mapped path.
- `spoolframe-server plex check-paths [--library <title>]` reports, per
  library, files that are OK, have no matching mapping, or are missing; it
  exits non-zero on any failure. The server samples a few files per
  library at startup and warns for each library that fails.
- `spoolframe-media`: Spoolframe's own ffprobe of each media file into a
  `MediaDescriptor` (container, duration, video, audio and subtitle
  streams, external subtitle files), run with a timeout and cached until
  the file changes. Clients get the `MediaTracks` part (`spoolframe-types`).
- `spoolframe-server media probe <media-id>` prints an item's descriptor.
- The nix package puts ffprobe (`ffmpeg-headless`) on the server's PATH.
- The server has a permanent Iroh identity: a key made on first start in
  `state_dir/endpoint.key` (mode 0600) and only loaded after that; an
  unusable key file stops the server. `spoolframe-server id` prints the
  `EndpointId`.
- The server listens on an Iroh endpoint (LAN only, relays disabled) for
  `spoolframe/client/1`, tracks each connection as anonymous until a
  session says otherwise, and refuses `spoolframe/federation/1` with a
  reason. Optional `network { port; relay; }` config.
- The server runs until SIGINT/SIGTERM, and logs to stderr.
- `spoolframe/client/1` (`spoolframe-protocol`): CBOR messages in
  length-prefixed frames, one QUIC stream per RPC, a server-opened events
  stream, typed errors, and room for newer peers (unknown requests are
  `Unsupported`, unknown errors and events decode as `Unknown`).
- The server speaks it: `Hello` first, answered with `ServerInfo`;
  `AuthMethods`, `LoginPassword` and `Ping` without a session; every other
  request is `Unauthenticated` until sessions exist; `ShuttingDown` on the
  events stream when the server stops. Optional top-level `name` config.
- A server database, `state_dir/spoolframe.db` (SQLite through sqlx, with
  migrations): local users, their password credentials, devices and
  sessions.
- Password login: Argon2id, one error for unknown user / wrong password /
  disabled user, five failures per 15 minutes per username and per source
  before logins are refused. Sessions are stored by token hash. Over Iroh,
  `LoginPassword` now opens a session bound to the client's endpoint;
  `Error::RateLimited` is new in the protocol.
- An admin API: JSON-RPC over WebSocket (`spoolframe-admin-api`), on
  `127.0.0.1:7421` by default (`admin { listen; allow_remote; }`).
  `setup` registers the first admin on an empty server, with the one-time
  setup code the server prints in its log at start; `login`,
  `logout` and user management for admins.
- `spoolframe-server setup` and `spoolframe-server user
  {add,passwd,list,disable,enable}`, which talk to the running server and
  log in like any admin (`SPOOLFRAME_ADMIN_USER`/`_PASSWORD` for
  scripts).
- Client sessions are checked on every request: a session works only from
  the endpoint that logged in, and one connection can carry several
  users' sessions. Sessions last 90 days from last use. New requests
  `WhoAmI`, `Logout` and `ListSessions`; `Hello` takes an optional
  `device_name`. Users have an optional display name (`user add
  --display-name`).
- In a session, clients now get the catalog: `Libraries`, `Items`,
  `Item`, `Search` and `Tracks` (the probed audio and subtitle tracks).
- Playback planning: a shared codec vocabulary (`VideoCodec`,
  `AudioCodec`, `Container`, `SubtitleFormat`) that ffprobe's names map to;
  clients send `ClientCapabilities` in `Hello`; `PlaybackPlan { id,
  selection }` answers `Direct` or `Unsupported` with a reason per
  stream, planning only the container, video and the selected tracks.
  `Remux` and `Transcode` exist on the wire for Phase 2.
- Artwork: clients get posters and backgrounds from the server on their
  own stream (`ArtworkRequest` → `ArtworkResponse` and the bytes), at
  fixed sizes (thumb 160, small 320, medium 640, large 1280, original),
  in a session. The server fetches each image once from the catalog,
  resizes it itself and keeps it in an on-disk cache under
  `artwork { cache_mb; }` (1024 MiB by default). Only real Plex image
  paths are ever fetched.
- Direct play over Iroh: `StartPlayback { id, selection }` plans the item
  and, if it plays directly, opens a playback handle; the client reads the
  file in ranges on `MEDIA` streams (`MediaRead` → `MediaReadReply { sent,
  size }` and the bytes, at most 16 MiB a read, many in flight). Handles
  are bound to their session and endpoint, expire after 5 minutes idle
  (`PlaybackExpired`), and re-check the session every 30 s. A selected
  external subtitle comes whole through `ReadSubtitle`.
- Watch state per user (movies and episodes): `UpdatePlaybackProgress`,
  `MarkWatched`, `MarkUnwatched`; started after 60 s, watched at 90% or
  with under 5 minutes left (`watch { … }` config), progress written at
  most every 10 s per item. Every `Items`, `Item` and `Search` reply
  carries the user's own `PlaybackState`.
- `Home`: continue watching, next up (the episode after the latest
  watched one of recently watched shows) and recently added.
- The server announces itself on the LAN over mDNS (service
  `_spoolframe._udp.local`, its name in the record); `network { mdns =
  false; }` keeps it off. Hosts need inbound UDP 5353 open to hear it.
- `spoolframe-client-sdk`: `Client::open(storage, device)` with the
  app's `Storage` (secrets and plain data). The device key is made once
  and never replaced; unreadable storage is an error. The client lists
  servers heard on the LAN and saved ones (`servers()`), takes typed-in
  addresses (`add_address`), and pins a server's key on first `connect`;
  a server with the same name and another key stays a separate server.
  The client never announces itself.
- SDK sessions: `sign_in`, `profiles` ("who's watching", named by
  `WhoAmI`), and a `Session` per user with typed calls: home, libraries,
  items, item, search, tracks, playback plan, start playback, range reads,
  subtitles, artwork, progress and watched marks, sessions and sign-out.
  Every session shares the device's one connection to a server. A session
  the server no longer knows is forgotten, and the call says
  `SignInRequired`.
- The SDK keeps each server connected: when the connection is lost or the
  server says it is shutting down, it dials the pinned key again (backoff
  from 250 ms to 10 s) and the sessions go on working. `Client::state`
  reports `Disconnected`, `Connecting`, `Connected` and `Reconnecting {
  attempt }`. A call made while reconnecting waits up to 10 s, then fails
  with `Unreachable`.
- Track roles: every audio track is `main`, `audio_description`,
  `commentary` or `other`, every subtitle `full`, `sdh`, `forced` or
  `commentary`, from the file's disposition flags and then its title
  (whole words: "Audio Description", "SDH", "Forced", …) or, for subtitle
  files, `.sdh`/`.cc`/`.hi` in the name. `Tracks` replies carry them.
- Track preferences per user (`GetTrackPreferences`,
  `SetTrackPreferences`): audio languages and roles to avoid; subtitle
  mode (`always`, `foreign_only`, `forced_only`, `off`), languages and
  SDH. `PlaybackPlan` and `StartPlayback` without a `selection` let the
  server choose the tracks; the reply's `chosen` says which and why. A
  pick can be kept for the rest of a series or for a movie
  (`SetTrackOverride`, `ClearTrackOverride`), by language and role.
- A NixOS module, `services.spoolframe` (`nixosModules.spoolframe`, also
  re-exported by foundry's root flake): a hardened service under its own
  user, the Plex token as a systemd credential, path mappings, the port
  and mDNS, and a `spoolframe` admin CLI that knows the host's config.
  `checks.nixos-module` runs it in a VM.
- Encoder detection (P2-02): at start and on SIGHUP the server
  test-encodes with every VA-API, NVENC, QSV and software video encoder
  ffmpeg lists and keeps the ones that work, hardware first; audio
  encoders come from ffmpeg's list. `transcode { hardware = "auto" |
  "vaapi" | "nvenc" | "qsv" | "none"; vaapi_device; }`, and `media {
  ffmpeg; ffprobe; }` for the tool paths. `spoolframe-server status` (the
  admin API's `serverStatus`) shows what was found. The NixOS module
  gives the service the GPU's device nodes when hardware may be used.
- Converted playback plans (P2-01). Capabilities gain `delivery` (range,
  hls, progressive), `max_video` (height, frame rate, bit depth, HDR
  formats shown), `max_audio_channels` and `max_bitrate`, all optional.
  `Remux` and `Transcode` become one `Converted` plan: per stream copy or
  encode, subtitles copied, converted (to WebVTT for HLS) or burned in,
  with reasons. The planner copies what fits and encodes the rest with
  the detected encoders; a Phase 1 client gets the plans it got before.
  `StartPlayback` refuses a converted plan until conversions are served
  (P2-03), naming why it would convert.
- Two-way watch state sync with the Plex account the server reads as
  (PX-04): `plex { watch_sync { user = "…"; interval_secs = 120; } }`.
  Watched marks and resume positions move both ways, the newer side
  winning; a run happens at start, every interval, and a few seconds
  after the user's state changes here. `spoolframe-server plex sync-watch
  [--dry-run]` runs one now and prints it.
- Wire and config for converted playback (P2-03, P2-04, P2-05):
  `StartPlayback.start_ms`, `StopPlayback`, `SeekPlayback`, `GetManifest`,
  `epoch` and `segment` on media reads, `complete` and `epoch` on their
  replies, and the errors `Busy`, `PlaybackFailed` and `PlaybackRestarted`.
  `transcode { max_jobs; scratch_dir; scratch_limit_mb; read_ahead_secs; }`.
  `StopPlayback` works now; seeking and manifests come with the encodes.
- Encode jobs (P2-03): `StartPlayback` on a converted plan starts ffmpeg
  for the handle, from `start_ms` in the film's own time, into the
  scratch directory. It is paused once `read_ahead_secs` ahead of its
  reader and ends with the handle (stop, idle expiry, revoked session),
  taking its files with it. Over `max_jobs` the answer is `Busy`; leftover
  files are removed at start.
- Progressive delivery (P2-04): a converted playback's Matroska output is
  read over the same MEDIA range reads as a file, while it is encoded.
  `size` is what is written so far, a read past it waits up to 10 s, and
  `complete` says the encode has ended. `SeekPlayback` restarts the
  encode at a position as a new `epoch`; reads of the old one get
  `PlaybackRestarted`. A failed encode fails reads with ffmpeg's reason.
- HLS (P2-05): a converted playback for an HLS client is encoded into fMP4
  segments; `GetManifest` returns the multivariant and the VOD media
  playlist covering the whole file, and `MediaRead { segment }` reads a
  segment (0 is init). An encoded video is a 6 s grid; a copied one is
  cut at the source's keyframes, which the server lists once per file. A
  segment far ahead of the encode restarts it there.
- `spoolframe-media::pgs` (P2-07): the cues of a PGS (`.sup`) subtitle
  stream, each with its times and its picture as dark text on white, for
  OCR. Objects in fragments, several objects on screen at once, cropping
  and fades (one cue, not several) are handled. The `fixtures` feature
  writes PGS streams for tests, since ffmpeg cannot encode PGS.
- `spoolframe-media::ocr` (P2-07): PGS cues read as text by tesseract
  (several processes side by side, a list of pictures each), written as
  SubRip or WebVTT. A track is read with its own language's data, from its
  tag (Matroska's 639-2/B codes mapped to tesseract's), or English if
  untagged; a language without data is not guessed at. The dev shell has
  tesseract with English.
- Bitmap subtitles read as text (P2-07). A PGS track a client cannot draw
  is read with tesseract and sent as an external SubRip (or WebVTT)
  subtitle, so the file itself still plays directly; a converted playback
  keeps its video copied (`SubtitleAction::Ocr`) instead of burning the
  subtitle in. The first playback of a track starts the reading (the
  playback starts at once), `ReadSubtitle` answers `SubtitleNotReady {
  done_percent }` until it is done, and the text is cached, so later
  playbacks get it at once. `PlaybackPlan` and `StartPlayback` take
  `bitmap: auto | text | burn_in`: `text` reads even a track the client
  could draw (or is `CannotPlay`, saying why), `burn_in` burns it in.
  Config: `media { tesseract }`, `subtitles { ocr; ocr_threads;
  cache_dir; }`; the NixOS module's `subtitles.ocrLanguages` (default
  English) picks tesseract's languages.
- Client SDK: converted playback (P2-03 to P2-05) and bitmap subtitles
  (P2-07). `start_playback_with(id, selection, PlaybackOptions { start,
  bitmap })` and `playback_plan_with(id, selection, bitmap)` beside the
  existing calls, which keep their signatures; `Playback.epoch`;
  `read_chunk(handle, epoch, offset, len)` and `read_segment(handle,
  epoch, n, offset, len)` give a `Chunk { bytes, size, complete, epoch }`;
  `seek_playback(handle, position) -> epoch`, `stop_playback(handle)`,
  `manifest(handle, kind)`. `SdkError` gains `Busy`,
  `PlaybackFailed(reason)`, `PlaybackRestarted { epoch }` and
  `SubtitleNotReady { done_percent }`.
- Server key fingerprints (P1-21): `spoolframe_protocol::fingerprint`,
  SHA-256 over a label and the `EndpointId`, 80 bits in Crockford base32
  (`K7QX-3MPA-9TRD-WF2H`), with test vectors computed apart from the code.
  The server logs it at start (`server identity`), `spoolframe-server
  fingerprint` prints it with the server stopped, and the admin API's
  `serverStatus` (and `spoolframe status`) include it.
- Client SDK pins only on the user's word (P1-21, P1-13). `connect` says
  who answered (`ServerEntry.fingerprint`) and saves nothing; `pin(id,
  verified)` saves the server, and pinning a saved one only sets
  `verified` ("Verify now", no reconnect). Nothing but `Hello` goes to an
  unpinned server (`SdkError::NotPinned`). A saved server that seems to
  answer with another key (heard under its name while its own key is not)
  is `SdkError::IdentityChanged { saved, now }`, listed once, and never
  replaced by a connect or a pin; `trust_new_identity(saved, now)`
  replaces the pin, verified, and forgets the old key's sessions. Saved
  servers from before are `verified: false`.
- Remove from Continue watching (P1-22): `HideFromContinueWatching { id }`
  and `UnhideFromContinueWatching { id }`, and the SDK's
  `hide_from_continue` / `unhide_from_continue`. Per user; position and
  watched state stay. A movie hides itself, an episode its show (from
  Continue watching and Next up). The next watch-state write for the item
  or any episode of the show clears it, in the same transaction, and so
  does progress the write throttle skips; Plex sync's writes leave it.
  Hides follow an item to a new key by its external ids, like watch state
  (migration 0005).
- User roles (P2-09): `Role { Admin, Consumer }` (with `Unknown` for a
  newer server's) replaces `is_admin` on users (migration 0006), in
  `UserSummary`/`WhoAmI` and the admin API. The admin API splits into
  `me.*`, the caller's own account for every role (`login`, `logout`,
  `whoAmI`, `setPassword` with the current password, `sessions`,
  `revokeSession`), and `admin.*`, other users and the server, admins only
  (`FORBIDDEN` otherwise; `admin.setup` still makes the first admin). The
  role is read on every call, so a demoted admin's next `admin.*` call is
  refused without signing them out. `admin.userSetRole`; the last enabled
  admin cannot be demoted or disabled (`LAST_ADMIN`). CLI: `user add
  --role admin|consumer` (`--admin` kept, hidden), `user role <name>
  <role>`, and `user list` shows each role.
- Text subtitles converted once and cached (P2-07). A text subtitle the
  client cannot show (ASS, `mov_text`, …) but whose text it can take is
  converted to SubRip or WebVTT by ffmpeg and sent beside the file, as
  read-as-text bitmap subtitles are, so the file still plays directly;
  ASS styling is lost. Conversions share the OCR cache, its key and its
  `SubtitleNotReady` answer.
- HLS subtitle rendition (P2-07): an HLS playback's subtitle (copied,
  converted or read from pictures) goes as WebVTT. The multivariant
  playlist names it (`#EXT-X-MEDIA:TYPE=SUBTITLES`, with the BCP 47
  language); `GetManifest { kind: Subtitles }` is its playlist, on the
  video's own cuts; `ReadSubtitleSegment { handle, n }` (SDK
  `read_subtitle_segment`) is segment n's cues, with `X-TIMESTAMP-MAP`
  tying them to the video's timestamps. An empty `CODECS` is no longer
  written.
- Changing subtitles mid-playback (P2-07): `ChangeSubtitle { handle,
  subtitle, bitmap, position_ms }` (SDK `change_subtitle`) plans the
  playback again with the same audio. Direct play changes only what
  `ReadSubtitle` gives; a converted playback restarts its encode at the
  position as the next epoch (`PlaybackChanged { plan, size, epoch }`),
  so reads of the old one get `PlaybackRestarted`; a choice that cannot
  play is `CannotPlay` and leaves the playback as it was.
- Burned-in PGS is scaled to the video (P2-07): the subtitle's canvas is
  scaled to the picture before it is laid over it. Blu-ray PGS is 1080p
  even over 4K video, and was burned in small at the top left (or off
  the picture). Tested on a decoded frame: the cue shows where it was
  placed, nothing else changes, and nothing shows after the cue.
- Profile PIN storage (P2-08): a PIN per user, hashed like a password
  (migration 0007), and on which of the user's devices it is asked for
  (`pin_required`, per user and endpoint, outliving sign-outs). Clearing
  the PIN clears its requirement everywhere; requiring needs a PIN; a
  device is one the user has signed in from. The session lookup reports
  whether this device requires the user's PIN.
- Profile PIN lock (P2-08): on a device where the user's PIN is
  required, their session starts locked on every connection. Locked, it
  answers only `WhoAmI` (`locked: true`) and `UnlockProfile { pin }`;
  everything else is `ProfileLocked` on every stream (RPC, range reads,
  artwork). Using another profile on the connection locks it again.
  Wrong PINs are rate-limited apart from passwords, and 10 in a row
  revoke the session on that device. `SetPin`, `ClearPin`,
  `ListDevices` and `SetPinRequired { device, required }`. A PIN is never
  a way to sign in: it only locks and unlocks a session that a real
  sign-in (the password; later SSO or a passkey) made, so an unlocked
  session is all these take.
- Profile PINs in the admin API and CLI (P2-08): `me.pinSet`,
  `me.pinClear`, `me.devices` and `me.setPinRequired` for the caller's
  own account; `admin.userClearPin`, `admin.userDevices` and
  `admin.userSetPinRequired` for anyone's (an admin clears a PIN, never
  sets one). CLI: `user pin set <name>` (signed in as that user with
  their password), `user pin clear <name>`, `user devices <name>`, and `user
  pin require <name> --device <name> [--off]`.
- Client SDK: profile PINs (P2-08). `Session::unlock(pin)`, `set_pin`,
  `clear_pin`, `devices` and `set_pin_required(device, required)`; a
  locked profile's `user().locked` from `Client::profiles`, and
  `SdkError::ProfileLocked` and `InvalidInput` from its calls.
- Device sign-in by approval (P3-07): a device that cannot type a
  password (an Apple TV) sends the pre-auth `BeginDeviceSignIn` and shows
  the code (`BCDF-GHJK`, 8 letters without vowels) and its QR link
  (`spoolframe://approve?server=…&code=…`, in
  `spoolframe_protocol::device_sign_in`); a signed-in, unlocked phone
  `LookupDeviceSignIn`s and `ApproveDeviceSignIn`s (or `Deny…`) it, and
  the device's `AwaitDeviceSignIn` (up to 25 s, then `Pending`) gets a
  session of its own, bound to its endpoint, as the approver's user.
  Codes live 5 minutes, are used once, are never approvable from the
  device that shows them, and wrong ones are rate-limited per user and
  per device; only the device that began a request may await it, and one
  device has at most 3 pending. Pending sign-ins are only in memory.
  `AuthMethods` lists `device_approval`.
- Client SDK: device sign-in by approval (P3-07). On the TV,
  `Client::begin_device_sign_in(server)` gives a `DeviceSignIn` (`code`,
  `display_code`, the QR `link`, `expires_in`) and
  `Client::await_device_sign_in` waits and keeps the session as
  `sign_in` does (`SdkError::SignInDenied` / `SignInExpired`). On the
  phone, `device_sign_in::parse_link` reads a scanned code, and
  `Session::lookup_device_sign_in`, `approve_device_sign_in` and
  `deny_device_sign_in` answer it.
- The admin listener's browser side (P3-01): axum now fronts the admin
  JSON-RPC socket (at `/jsonrpc`, and at any path for the CLI as before)
  and serves `POST /auth/setup`, `/auth/login` and `/auth/logout` and
  `GET /auth/me`. Setup and login set the `spoolframe_session` cookie
  (`HttpOnly; Secure; SameSite=Strict`, an API session like the CLI's),
  which the socket accepts as it does the CLI's Bearer token (the header
  wins when both are sent); logout revokes it and clears the cookie. A
  POST or socket upgrade from another `Origin` is refused: the listener's
  own host by default, or exactly `admin.public_url` (config, and the
  NixOS module's `admin.publicUrl`) behind a TLS proxy.
- A killed app no longer keeps the server busy: a device starting a
  playback ends its own earlier converted playbacks (a device plays one
  thing at a time), and a device's playbacks end 30 s after its last
  connection closes, unless it reconnects. Before, an app killed
  mid-film held its encode slot until the playback idled out after 5
  minutes, and the next start was refused as `Busy`.
- Next up follows the episode watched most recently, not the furthest one
  watched: a rewatch (or a show picked up again from the middle) goes on
  from where the person is, as Plex's On Deck does. Before, a show whose
  finale had ever been watched never came back to Next up.
- The web UI (P3-01): `spoolframe-web`, a Dioxus 0.7.10 app built to wasm
  with `dx bundle` (its own `wasm-release` profile: wasm-opt aborts on a
  module with debug sections) and carried by the server behind the
  `embed-web` feature, which `nix build` turns on. The admin listener
  serves it on every path that is not `/auth`, the socket or a file; a
  server built without it says so. Pages: setup (with the code from the
  log) while the server has no users, login, then an admin's Server page
  or a consumer's My profile, by the role read at each load; sign out.
  Catppuccin Latte or Mocha by the browser's preference. `GET /auth/setup`
  tells a signed-out page whether setup is open. devenv gains dx,
  wasm-bindgen and Tailwind (`spoolframe:web` bundles), `ci:static` a
  wasm clippy pass, and `ci:style` a check that the committed stylesheet
  is fresh.
- Admin API for the admin pages (P3-02): users carry `lastSeenAt`;
  `admin.userSessions` and `admin.userRevokeSession` list and end anyone's
  sessions, each with its device's `endpointId` (none for web or CLI);
  `admin.plexStatus` says whether Plex answers, its name and each
  library's item count (Plex down is an answer, not an error);
  `admin.plexCheckPaths` runs the path check over the API; `serverStatus`
  adds `mdns` and the endpoint's `addresses`. The CLI matches: `user list`
  shows when each user was last seen, `user sessions <name>`, `user
  revoke-session <name> <id>`, and `status` prints Plex, its libraries,
  mDNS and the addresses. `admin::serve` takes its services as one
  `Admin`.
- The admin pages (P3-02), under `/admin`: Users lists everyone with
  their role, whether they are enabled and when they were last seen, and
  adds a user, resets a password, makes an admin or a consumer, and
  disables or enables; the last enabled admin's "Make consumer" and
  "Disable" are greyed with the reason, rather than refused after a
  click. A user's Sessions lists each (its device, or "Web or CLI"; this
  browser marked) with when it began and was last used, and ends one.
  Server shows the name, version, fingerprint and key (with a copy
  button), LAN discovery and addresses; Plex reachable or not, its name
  and each library's item count; and a path check of every file, with
  examples of the failures.
- Failed logins on the admin API count per username and per caller's
  address, not under one name shared by every caller: five wrong passwords
  for any name used to lock everyone out of login, `me.setPassword` and
  setup, for as long as someone kept guessing. A loopback address (the
  CLI, an SSH tunnel, a proxy on this machine) is shared by all who come
  through it, so it counts for no one, and only the username is limited
  there (P1-11).
- A login or a PIN counts against the failure limit from the moment its
  check begins, and is taken back if it was right. Before, the limit was
  read before the slow check and written after it, so many wrong
  passwords or PINs sent at once were all checked: five tries per 15
  minutes was as many as fit in one burst (P1-11, P2-08).
- The failure limit forgets what it no longer needs: failures older than
  15 minutes and names with none left are dropped, and a login under a
  name no user can have (longer than 64 characters, or with other
  characters) is refused at once and not counted. Before, every name
  ever tried, up to 1 MiB each, was kept until the server stopped, so
  anyone on the LAN could fill its memory (P1-11).
- HLS of a copied video whose first keyframe is not at 0 lists the
  segments ffmpeg writes. ffmpeg never cuts at the first keyframe, but the
  playlist had a cut there: it listed one segment too many, each segment
  held the time the playlist gave to the next, and the last was empty.
  The first segment now runs from 0 to the second keyframe (P2-05).
- A subtitle change in a converted playback needs no free conversion
  slot: the new conversion runs in the slot of the one it replaces.
  Before, it asked for a second slot while the first was still held, so
  with `transcode.max_jobs = 1`, or with every slot in use, each change
  was refused as busy (P2-03, P2-07).
- A seek whose new encode cannot start leaves the playback playing. The
  new encode starts in the slot of the one it replaces, and only then is
  the old one stopped. Before, the old one was stopped first: its slot
  could go to another viewer, and if the new encode did not start, the
  playback kept a dead encode whose reads returned nothing, at once and
  for ever (P2-03).
- A full conversion scratch directory (`transcode.scratch_limit`) fails
  one conversion, not all of them. Only a conversion that is writing can
  be the one that fills it: an HLS one first removes its own segments
  behind its reader, the oldest first (one asked for again is encoded
  again), and if that is not enough it fails with `PlaybackFailed` and
  its files are removed at once. Before, every conversion, paused ones
  too, failed within a moment of the directory going over, and the files
  stayed, so new conversions failed as well (P2-03).
- A PGS file beside the film (`Movie.en.sup`) can be burned into the
  video: its pictures are laid over the video, as an embedded PGS
  track's are. Before, it went to the filter that draws text, ffmpeg
  refused it, and a playback the server had offered failed (P2-07).
- A VobSub subtitle beside the film (`Movie.en.idx` with its
  `Movie.en.sub`) plays in a converted playback, sent on as a stream to
  a client that draws VobSub or burned into the video. Before, ffmpeg
  was given the `.idx` under a name it could not find the `.sub` by,
  and the playback started and then failed (P2-07).
- At start the server removes only its own leftover conversions: they
  are kept in a directory of their own, `spoolframe-jobs`, under
  `transcode.scratch_dir`, and only that is emptied. Before, the whole
  of `scratch_dir` was removed at every start, so a `scratch_dir` set to
  the state directory, to the parent of the subtitle cache or to a
  directory other programs use lost the server's key and database, the
  subtitle texts or the other programs' files. `scratch_limit` counts
  only what is in `spoolframe-jobs` (P2-03).
- An item is watched at 95% of its duration (`watch.watched_percent`,
  before 90), unless it has credits that run to its end (below). The
  "less than 5 minutes left" rule is gone, and its config key
  `watch.watched_remaining_secs` with it: a config that still has the
  key does not load. Before, a 4-minute clip was watched at its first
  progress report and a 7-minute episode at 2:00 (P2-10, P1-14).
- The end of an item is written as seldom as the rest of it: once at the
  crossing into watched, then at most once every 10 seconds. Before,
  every progress report after the crossing
  was a full write, however often the client sent them (P1-14).
- The same film in two libraries (two items with the same external ids)
  keeps a watch state for each copy. Before, to open one copy's page
  moved the other copy's progress, and its "removed from Continue
  watching", to it. State moves to a new key only when the item has
  left the old one: the catalog has nothing under it, or another item
  (after a rebuild Plex hands the same keys out again), or it is not
  this catalog's key. Before, an old key that another film had taken
  kept the state for good, and one that a show had taken made the
  item's page and every progress write for it fail. If the catalog
  cannot say what the old key holds, the state stays and the next look
  asks again; the item itself works. A state written for the new key
  in the meantime (by the Plex sync) is kept, and nothing moves onto
  it; before, the request failed. A look at a second copy asks the
  catalog about the first with one small request (the new
  `Catalog::external_ids`), at most once a minute (P1-14).
- A subtitle file beside the film that is edited in place is converted
  again at the next playback. Before, the text made of it the first time
  was served until the media file itself changed (P2-07).
- During a playback the Plex watch sync runs at most once a minute.
  A change in Spoolframe still starts a run 5 seconds later, but not
  less than 60 seconds after the run before. Before, each progress
  write (one every 10 seconds) started a run, and each run reads all
  of Plex's watch state (PX-04).
- A reply too large for one frame (1 MiB) is answered with the new
  `Error::ReplyTooLarge { bytes }`, and the connection carries on.
  Before, the stream ended with no response: a subtitle file beside the
  film larger than 1 MiB could not be read and the client was not told
  why. Such a subtitle still cannot be sent; now the client can say so.
  An older client decodes the new error as `Unknown` (P1-10).
- `spoolframe-types`: `Marker { kind, start_ms, end_ms, to_end }`, an
  intro or the credits of a movie or episode. `Catalog::item` returns an
  item's markers, in order of start. `PlexCatalog` reads them from Plex
  (`includeMarkers=1`, asked only with a movie's or episode's details);
  Plex's other marker types are left out, and an item Plex has no markers
  for (no Plex Pass, detection off) has an empty list. A marker that
  cannot be read (an offset missing or not a whole number, no type), of
  any type, or that does not end after it starts, is left out too; the
  item loads without it. Before, one such marker made the item's page,
  `StartPlayback` and every progress write for it fail (P2-10).
- The item reply and `StartPlayback`'s reply carry the item's `markers`,
  and the SDK passes them on as `ItemDetail::markers` and
  `Playback::markers`. The field is optional on the wire: an older client
  ignores it, a reply from an older server decodes with an empty list,
  and a marker kind this build does not know decodes as
  `MarkerKind::Unknown` (P2-10).
- An item with credits that run to its end (a `Credits` marker with
  `to_end`) is watched once playback reaches the start of those credits,
  and not before: the 95% rule does not apply to it (P2-10, P1-14).
- HLS of a copied video whose first keyframe is before time 0 (an MP4
  cut with stream copy starts at the keyframe before the cut) lists the
  segments ffmpeg writes. That keyframe was left out of the file's
  keyframes, the second was taken for the first, and the playlist had
  no cut where ffmpeg made its first: it listed one segment fewer, and
  every segment after the first held the time the playlist gave to the
  one before it (P2-05).
- A PGS file beside the film that is sent on as a stream (the client
  draws PGS, and the film is converted for another reason) keeps its
  cues' times when played from the start. Before, every cue showed
  early by the first cue's time; after a seek they were right (P2-07).
- An HLS playback that seeks back to a part still converted keeps it
  while the scratch space is full. The server took the furthest segment
  ever asked for as where the player was, so after a seek back it
  removed the segments the player was reading to make room, and each
  such read started the conversion again. It now goes by the segment
  asked for last. A conversion held back for its player is no longer
  failed for space it cannot free at that moment (P2-03).
- An HLS segment removed just as it is read (for room in the scratch
  space, or with a conversion that fails for a full one) is answered as
  not ready, and the client asks again: the conversion restarts there,
  or the read fails with the conversion's reason. Before, the read
  could be answered as the whole of an empty segment, which a player
  takes for the segment, or fail with "a segment of the conversion
  could not be read" (P2-05, P2-03).
- `admin.trusted_proxies` (`services.spoolframe.admin.trustedProxies`):
  the reverse proxies in front of the admin listener, as addresses and
  CIDR ranges, comma-separated. The limit on failed logins counts a
  connection from one of them under the caller its `X-Forwarded-For`
  names: the right-most address that is not itself a trusted proxy
  (`Forwarded` is not read). Before, with the proxy on another host or
  in a container, everyone behind it was one source, and five wrong
  passwords from anyone locked all of them out. A trusted proxy that
  sends no usable header counts under no address, as a loopback
  connection does, and the server warns. Without the setting nothing
  changes: no header is read, a connection counts under its own
  address, and a loopback one under none (P1-11).
- The limit on failed logins costs the same however many names and
  sources have failed. It looks through all of them once a minute, not
  at every attempt, and judges the name and source of an attempt as of
  that moment. It holds at most 100 000 of them: while it is full, an
  attempt under a name or from a source it does not hold is refused as
  `RateLimited`, until old failures leave the window. Before, a LAN
  peer sending logins with a new name and a new Iroh key each time made
  every login wait behind a scan of all of its earlier attempts
  (P1-11).
- `spoolframe-server` allocates with snmalloc, with its hardening checks
  on, as mainframe's daemons do.
- A subtitle is read in chunks, so one over the 1 MiB frame limit
  arrives. `ReadSubtitle { handle, offset, version }` answers
  `SubtitleChunk { format, bytes, total, version }`: at most 512 KiB of
  the file from `offset` (`SUBTITLE_CHUNK`), the file's length, and a
  `version` that names the file as it was when the chunk was read. The
  server reads only that chunk from the disk; an `offset` at or past the
  end answers no bytes. Before, the server read a file over the limit
  whole and encoded it only to find that it could not be sent, at every
  request (P2-11).
- A subtitle that changes between two chunks is never joined from two
  files. A client sends the first chunk's `version` with each later
  read, and the server answers the new `Error::SubtitleChanged` when the
  file it opens is not that one: written again in place (another length
  or modification time), replaced by another file (another inode), or
  another subtitle after `ChangeSubtitle`. The version is a hash of the
  open file's device, inode, length and modification time (P2-11).
- The SDK's `read_subtitle` reads the subtitle in chunks and returns the
  whole file as before; an app changes nothing. When the server says the
  file changed, the SDK reads it again from the start, once, and returns
  the new file; if it changes during that read too, the call fails with
  the new `SdkError::SubtitleChanged` (P2-11).
- **Breaking on the wire:** `ReadSubtitle` needs `offset`, and answers
  `SubtitleChunk`, not `Subtitle`, which is now only a segment of an HLS
  subtitle rendition and has no `total`. A request without `offset` is
  `Malformed`, and there is no whole-file read any more: an app built on
  an older SDK cannot read external subtitles from this server until it
  is built on this SDK (P2-11).
- HLS segments store the film's own time. A run that started at a
  position (a resume, a start offset, a far seek) stored its fMP4
  fragments from 0 and put where it started in `init.mp4` as an empty
  edit. AVPlayer places WebVTT cues on the stored times and does not
  apply that edit to them, so a playback started past 0 showed no
  subtitles, or showed them late. ffmpeg now writes each fragment's own
  time (`-hls_segment_options movflags=+frag_discont`): a segment the
  playlist puts at 400 s is stored at 400 s, in every run, and
  `init.mp4` has no empty edit (P2-05).
- An encode is never held back while its reader has nothing to read. A
  progressive encode was paused once ffmpeg reported `read_ahead_secs`
  of encoded time, though ffmpeg had not yet written its first 2 s
  cluster: with a read-ahead under 2 s and an encode no faster than a
  few times real time, the reader waited for bytes that a paused encode
  never wrote, for ever. An encode is now paused only while its reader
  has written bytes still to read, or, for HLS, while the segment it
  asked for last is finished. `read_ahead_secs = 0` also works now: it
  once paused the encode and never let it go on (P2-04).
- An encode that stalls is ended. ffmpeg can wait for ever without
  failing: ffmpeg 9.0 (and 8.1) does when it burns in a picture subtitle
  file that holds one cue and the file's end reaches its filters before
  they are set up. Such an encode kept its slot, and its reads waited for
  as long as the client asked. An encode that is not held back for its
  reader and has neither written anything nor reported more encoded time
  for 120 s is now killed; it gives up its slot, and its reads fail with
  `PlaybackFailed` ("the conversion stalled: ffmpeg made no progress for
  120s"). The time an encode is held back does not count (P2-03, P2-07).
- HEVC in HLS is `hvc1`. ffmpeg wrote the video of `init.mp4` under the
  sample entry `hev1`, for a copied stream and for every HEVC encoder,
  while the playlist said `hvc1`. Apple's players play HEVC in fMP4 only
  as `hvc1`: an iPhone given a 4K HEVC film showed nothing, and the
  server logged no error. ffmpeg is now told the name (`-tag:v hvc1`)
  for HEVC in HLS; H.264 and progressive Matroska are as they were
  (P2-05).
- A copied HEVC stream in HLS has its parameter sets in `init.mp4`. Some
  Matroska files (4K WEB-DLs; about one HEVC file in twenty on one Plex
  library) keep VPS, SPS and PPS only in the stream, and their
  `CodecPrivate` is an `hvcC` record with none. ffmpeg copied that record
  into an 8-byte `hvcC` box, and an Apple TV refused the stream as an
  unsupported format (CoreMediaErrorDomain -19601), with no server error.
  The copy now goes through `hevc_mp4toannexb`, so the MP4 muxer reads
  the parameter sets from the first keyframe into a whole record (P2-05).
- A failed HLS segment read is a warning in the server's log. A client
  that hands HLS to a local player (the tvOS app and AVPlayer) showed a
  failed `ReadSegment` or `ReadSubtitleSegment` only to that player, so a
  playback could fail with nothing in the log. Each read answered with an
  error is now logged at WARN with the item's id, the endpoint, the
  segment number and the error; a WebVTT segment that is not ready yet is
  not (P2-05, P2-07).
- The HLS multivariant playlist says the video range and the frame rate.
  `EXT-X-STREAM-INF` now has `VIDEO-RANGE` (`PQ` for SMPTE 2084, `HLG`
  for ARIB STD-B67, else `SDR`), which Apple's players want for HDR, and
  `FRAME-RATE` when the file says it. Both describe the output: a copied
  stream and an encode that is not tone-mapped keep the source's
  transfer, a tone-mapped encode is `SDR`. A copied HEVC stream is named
  in `CODECS` with its own level (`hvc1.2.4.L123.B0` for Main 10 at 4.1)
  where it was guessed from the height. The media descriptor has the
  video's `level` (P2-05).
- Passkeys on existing accounts, the server side of adding them. The
  relying party is the host of `admin.public_url` (HTTPS), or `localhost`
  without one; a plain-HTTP `public_url` on another host, or one that
  names an address, has no passkeys, and the API says why
  (`NOT_CONFIGURED`). `me.passkeyAddBegin` and `me.passkeyAddFinish` add
  one, named by its user: stored on the authenticator (`residentKey:
  required`), with user verification, and with no say on where the
  authenticator is or how it is reached, so the device's own store, a
  password manager, a security key and a phone over the browser's QR
  code all work. `me.passkeys`, `me.passkeyRename`, `me.passkeyRemove`
  and `me.passkeyHost` manage them; admins have `admin.userPasskeys` and
  `admin.userRemovePasskey`, and cannot add one for someone else. Each
  passkey keeps the host it was made for; at start the log names those
  made for another host than the server has now. The build links
  OpenSSL (webauthn-rs) (P3-05).
- Adding or removing a passkey needs a recent sign-in: a session whose
  user signed in, or confirmed it with `me.confirmPassword`, more than 10
  minutes ago is refused with `RECENT_SIGN_IN_REQUIRED`. A user's last
  way to sign in cannot be removed (`LAST_SIGN_IN_METHOD`) (P3-03,
  P3-05).
- Signing in with a passkey, with no username. `POST /auth/passkey/begin`
  answers a request (`ceremony`, and the options for the browser's
  `navigator.credentials.get`: no credentials listed, user verification
  required), `POST /auth/passkey/finish` takes what the passkey signed and
  answers as `/auth/login` does, with the same cookie; `me.passkeyLoginBegin`
  and `me.passkeyLoginFinish` are the same on the socket. A request is
  good once, for 5 minutes. Every failure is `PASSKEY_REFUSED` and the
  log says why: an unknown or removed passkey, another relying party or
  origin, no user verification, a user handle that is not its user's, a
  disabled user, or a signature counter that went backwards (a copied
  passkey). Failures count in the limit on failed logins, under the
  passkey's user and the caller's address (P3-05).
- A device's sign-in can be approved in a browser. `BeginDeviceSignIn`
  answers `web_url` too, the web UI's page for the code
  (`<admin.public_url>/auth/device?code=<code>`; absent without a public
  URL), for a QR code any phone's camera opens; the SDK's `DeviceSignIn`
  has it as `web_url`. A web session, made by a password or a passkey,
  completes the pending request with `me.deviceSignInLookup`,
  `me.deviceSignInApprove` and `me.deviceSignInDeny`: the same codes, one
  use, 5 minutes, and wrong codes limited under the count the user's
  phone shares (`NO_SUCH_SIGN_IN_CODE`, `RATE_LIMITED`). Every role may
  approve for themselves. Wire change: `DeviceSignInStarted` has a new
  field, so clients rebuild on this SDK (P3-07, P3-05).
- The web UI has passkeys. The login page has "Sign in with a passkey"
  (the browser's own prompt, no username; hidden where the page has no
  secure context or the browser no WebAuthn). "My profile", every role's
  own page and a menu entry for an admin, has the sign-in methods: the
  password, changed with the current one, and the passkeys, listed with
  their name, when they were added and last used, renamed and removed;
  "Add a passkey" names the new one, says which host it is bound to and
  warns when that is `localhost`. A session older than 10 minutes is
  asked for the password first. An admin's page for a user lists the
  user's passkeys and removes them. `/auth/device?code=…`, what a
  device's QR code opens on a phone, signs in there if need be (password
  or passkey), shows "Sign in on '<device>'?" with the code, and
  approves or denies; without a code it asks for one (P3-05, P3-03,
  P3-07).
- `GET /auth/site` tells a signed-out page the server's name and its
  `admin.public_url`, if any. The server logs every password and passkey
  sign-in on the admin API with the user and the caller's address, and
  warns at start when the admin listener is not loopback and no
  `admin.public_url` is set: browsers keep the session cookie only over
  HTTPS or at `localhost`, so signing in at such an address looks like
  nothing happened. `me.confirmPasskey` confirms a session with one of
  its user's own passkeys, as `me.confirmPassword` does with the password
  (P3-05, P3-03).
- The web UI's login, My profile, "Add a passkey", "Confirm it's you",
  device approval and a user's passkeys follow the "Spoolframe UI"
  design boards: the signed-out card over the colour blobs with the
  mark and "Sign in to <server>", the sidebar (a bar on a phone), the
  cards and rows, the dialogs, the design's icons, and its fonts
  (Outfit, Figtree, JetBrains Mono, Bricolage Grotesque), which the build
  copies into the bundle from nixpkgs, so nothing is fetched at run
  time. In an insecure context (plain HTTP on a real host) the sign-in
  card says the browser would drop the session, names
  `admin.public_url` or `localhost` instead, and takes nothing (P3-05,
  P3-03, P3-07).
- A debug server built without `embed-web` takes the web UI's pages from
  `dx serve` on `127.0.0.1:8080` and tunnels its hot-reload WebSocket
  (`/_dioxus`), so the browser opens only the admin listener; without
  `dx serve` each page says how to start it. `devenv up` runs `dx serve`
  (fonts copied first) and Tailwind in watch mode. Builds with
  `embed-web`, and release builds without it, are unchanged.
- A sign-in on the admin listener's HTTP side (password, passkey or
  setup) from a plain-HTTP page on anything but loopback, as its
  `Origin` names it, logs a warning. The browser will drop the Secure
  session cookie, so the sign-in appears to do nothing, and the warning
  names HTTPS (`admin.public_url`) or `http://localhost` instead.
- VobSub and DVB subtitles read as text (P3-08), as PGS is (P2-07):
  `spoolframe-media::vobsub` and `::dvb` parse a track's packets, which
  `ocr::read_track` takes from ffprobe (an embedded track, or a `.idx`
  with its `.sub`), into cues with their times and pictures. The pictures
  keep the text and drop its outline, whichever of them is the brighter.
  `text` now plans OCR for both formats instead of `Unsupported`, and
  `auto` prefers it to burning in; a track without recognition data for
  its language still burns in, or is `Unsupported` with `text`, with the
  reason. Two-letter language codes (a file's `Movie.en.idx`) find their
  tesseract data, and a bar read alone becomes the capital I it is. No
  protocol change.
- Layered configuration (P3-10): a server's settings are the built-in
  defaults (`spoolframe-server config defaults` prints them, every key with
  what it does), then the provided file (`--config` or
  `SPOOLFRAME_CONFIG`, now optional), then `runtime.ucl` in the state
  directory, which only the server writes (0600, rewritten whole). They
  merge key by key, later layers winning, except that a provided file with
  `locked = true;` locks every key it sets. `config show` prints every
  setting with the layer it comes from; secrets (a Plex token set at run
  time, kept in `secrets/plex-token`) only as set or not set. The state
  directory comes from `--state-dir`, `SPOOLFRAME_STATE_DIR`, systemd's
  `STATE_DIRECTORY`, `$XDG_STATE_HOME/spoolframe`, `/var/lib/spoolframe`
  as root, or `~/.local/state/spoolframe`. **Config break**: `state_dir`
  is no longer a key; a file that has it is refused with what to pass
  instead. The NixOS module passes `--state-dir` and locks its file.
- Not set up (P3-10): without `plex` the server runs, its web UI and
  admin API work, and every catalog and playback request is answered with
  the new protocol error `NotSetUp` (`SdkError::NotSetUp`), until Plex is
  configured. **Protocol change**: clients built on an older SDK see it as
  an unknown error. The admin listener listens on every IPv4 interface
  (`0.0.0.0:7421`) by default; `admin.allow_remote` is gone (refused with
  a message), and `admin.listen` still takes loopback. At start the log
  names every address the web UI answers on, and beside them the setup
  code while there are no users. `admin.insecure_cookies` (off by
  default) sends the session cookie without `Secure` and `HttpOnly`, so
  signing in over plain HTTP on the LAN works; the server warns at start
  while it is on, and `/auth/site` says so. The NixOS module's
  `plex.url` may be null, its `admin.listen` defaults to the server's,
  and `admin.allowRemote` is removed.
- Runtime settings (P3-10): the admin API's `admin.settings` lists every
  setting with its value, layer, lock, the file value a runtime one
  overrides, and whether it applies live or after a restart;
  `admin.settingSet` and `admin.settingUnset` change the runtime layer,
  checked by the parse a file goes through (a refused value gets the
  file's message; a locked key is `SETTING_LOCKED`). Live: `name` (Hello,
  the mDNS announcement and the status), `plex.url`, the token and
  `plex.path_mapping` (the catalog is rebuilt and swapped),
  `watch.*`, `transcode.max_jobs`, `scratch_limit_mb` and
  `read_ahead_secs` (for the next encode), `admin.insecure_cookies`.
  Everything else is saved and flagged `restartPending`; `admin.restart`
  exits with 75 for systemd to start the server again, where it runs
  under one. `plex.token` is kept in `secrets/plex-token`, never in a
  layer, a reply or the log. Each change is logged with the admin who
  made it. `spoolframe-server config set <key> <value>` (`--stdin` for a
  token) and `config unset <key>` do the same through the running
  server; `status` says "Plex: not set up" instead of failing.
- The setup wizard's server side (P3-10): `POST /auth/setup/check` checks
  the setup code before the first admin exists and, asked to, turns
  `admin.insecure_cookies` on with it as the authority; `admin.setupState`,
  `setupStepDone` and `setupFinish` keep the wizard's progress in the
  runtime layer (`setup { done; finished; }`; a server whose file already
  had Plex counts as set up). `admin.plexDiscover` finds Plex Media
  Servers with Plex's GDM; `admin.plexProbe` asks a PMS without saving it;
  `admin.plexPinBegin` and `plexPinCheck` sign in with Plex (plex.tv's PIN
  flow; the token goes straight to `plex.token`, never to the browser);
  `admin.plexPathCheck` checks five files per library with unsaved
  mappings and suggests one where they fail. `ServerStatus` gains the OCR
  languages and the web UI's addresses, `PlexStatus` the PMS version.
  `admin.restart` is offered where `SPOOLFRAME_SUPERVISED` is set, which
  the NixOS module does. `SPOOLFRAME_PLEX_TV_URL`, `SPOOLFRAME_PLEX_APP_URL`
  and `SPOOLFRAME_GDM_TARGETS` point the wizard at stand-ins.
- The setup wizard in the web UI (P3-10), as sf-design's WebWizard boards
  draw it: the setup code's page (over plain HTTP on a LAN address, with
  the insecure-cookies offer), the first admin (P3-01's page, now step 1
  of 7), the server's name and fingerprint, Plex (servers found on the
  LAN or typed, Sign in with Plex or a pasted token, the libraries, OCR),
  the paths (each library's folder mapped, suggestions, checked again as
  typed), playback (encoders found, hardware choice, limits, OCR
  languages), access (public address, trusted proxies, listen address)
  and a summary. Each step saves what changed as it is confirmed; a
  signed-in admin with the wizard unfinished is welcomed back at the step
  where it stopped. Afterwards every step is a tab of Server › Settings
  (with Security for insecure cookies), each field saying when the locked
  config file sets it, which file value it overrides (and a way back to
  it), or that it applies after a restart, with "Restart now" where the
  server is supervised. Every admin page shows a banner while insecure
  cookies are on. The login card works over plain HTTP when they are.
- Plex libraries are chosen (P3-11): `libraries [ { name; kind; plex {
  server; section; } } ]` lists the libraries clients see, in order, each
  one section of a Plex server under a Spoolframe name; left out, every
  library of the first Plex server is served as before. More Plex servers
  go in `plex.servers` (`id`, `name`, `url`, `token_file`,
  `path_mapping`; a token set at run time is `secrets/plex-token-<id>`).
  The first server's IDs are unchanged (`plex:movie:12`); another's carry
  its id (`plex:movie:cabin:12`, `plex:cabin:2`), which clients treat as
  opaque. One catalog routes each call to its server and merges search
  (round robin) and recently added (newest first). A Plex server that is
  down leaves its libraries listed and answering `Unavailable`, while
  search and Home go on with the others. An item in a library that is not
  served is not found for clients, and its watch state is kept and never
  re-linked elsewhere, so adding the library back restores it.
- The admin API manages libraries and Plex servers (P3-11): `libraries`
  (each library with its server, Plex's name for it, its item count, a
  sample path check and why it is unavailable; each server reachable or
  not, with every section marked with the library it is, and those
  Spoolframe cannot serve apart), `libraryAdd`, `libraryRename`,
  `libraryMove`, `libraryRemove`, `plexServerAdd` (probed first, named as
  Plex names itself, with a pasted token or the first server's),
  `plexServerUpdate`, `plexServerSetToken`, `plexServerSetPaths` and
  `plexServerRemove` (with its libraries and token; not the first server).
  The first change to libraries chooses all that were served, then makes
  itself. `plexPathCheck` takes a server and sections, to check a library
  before it is added; `plexStatus` and `plexProbe` give each section's key
  and the library it is.
- Server › Libraries in the web UI (P3-11), as sf-design's WebLibraries,
  WebLibraryAdd and WebLibrariesStates boards draw it: the libraries in the
  order apps show them, each with where it comes from, its size and a
  sample path check, moved up and down, renamed, re-mapped and removed
  from its menu; a card for each Plex server that is down, checked again
  every 30 seconds and on "Check now"; and "Add a library": a Plex server
  already added, found on the LAN or typed, the first server's token or a
  pasted one, then its libraries with their Spoolframe names and paths,
  each checked on a few files before it is added. The wizard's Plex step
  (and Settings › Plex) chooses its libraries with checkboxes, and "Add
  another Plex server" opens the add flow. The boards' watch sync column
  and panel are P3-12's and not here.
- Sign in with Plex per user (P3-12): every user links their own Plex
  account with plex.tv's PIN flow (`me.plexLinkBegin`, `me.plexLinkCheck`),
  and unlinks it (`me.plexUnlink`). The token is kept as the user's secret
  (`secrets/plex-account-<id>`), never in a reply, a log line or a config
  layer. `me.plexLink` and `admin.plexSync` show who is linked to which
  Plex account; an admin can unlink (`admin.userPlexUnlink`), not link.
  PX-04's `plex.watch_sync.user` is that user's link, made by the config
  with each server's own token: nothing to change in an existing config,
  and only the config unlinks it. `watch_sync.user` is now optional, so
  the interval can be set alone. The linked account lists its Plex servers
  (`admin.plexAccountServers`), and `plexServerAdd` without a token uses
  the one the caller's account has for that server. Each library says
  which way its watch state syncs (`plex { sync = "off" | "from_plex" |
  "to_plex" | "both"; }`, shown in `libraries`, set with
  `librarySetSync`); left out, both for the first server's libraries
  while `watch_sync.user` is set, as PX-04 synced them, else off.
- Watch sync per library and per user (P3-12): every linked user's state
  syncs with their own Plex account, on each Plex server their libraries
  come from, with the token plex.tv gives that account for that server
  (or, for the config's owner, the server's own). `from_plex` only takes
  Plex's state, `to_plex` only sends Spoolframe's, `off` does neither, and
  `both` keeps PX-04's rules. An item only Spoolframe knows is sent only
  once Plex says which library it is in. Each linked user runs at start,
  every `watch_sync.interval_secs`, soon after their own state changes
  and at most once a minute during playback; a new link runs at once,
  and unlinking stops the runs. Each run's counts (pulled, pushed,
  skipped, failed) and notes ("Cabin movies skipped: Cabin can't be
  reached") are logged and kept: `admin.plexSync` and `me.plexLink` show
  each user's last run. `admin.plexWatchSync` and `plex sync-watch` take a
  user (`--user`), or run every linked user in turn.
- Plex links and watch sync in the web UI (P3-12), as sf-design's
  WebPlexAccountStates, WebUserSessions, WebLibraries and
  WebLibrariesStates boards draw them. My profile has a Plex account card:
  what linking grants, "Link with Plex" (Plex's sign-in in a new window,
  with a countdown, "Open the Plex window again" and Cancel), the linked
  account with its last run, Unlink after a question, and plex.tv out of
  reach or a code that expired, each said as such; the config's owner can
  link their own account in its place. A user's page has a Plex account
  section for the admin: who the user is linked as, the last sync, "Sync
  now" and Unlink. Server › Libraries has a watch sync column (off, from
  Plex, to Plex, both) and a sync panel: how often it runs, each user's
  last run with its counts and notes, "Sync now" and "Sync everyone",
  "Not linked to Plex · not synced" for the others, and what each
  direction does. The add-library flow lists the servers of the admin's
  linked Plex account ("From your Plex account") and adds one with that
  account's token for it; `plexProbe` tries that token too.
- Scoped, grouped search (P3-09). `Search` takes a `scope` (`all`,
  `movies`, `shows`, `episodes`, `music`), an optional `library`, and an
  optional `kind` for "See all" (`shows`, `movies`, `people`, `artists`,
  `albums`, `tracks`, `episodes`). The reply is `{ top, groups, counts,
  year, without_year }`: the best match (an exact title, then one that
  starts with the query, a leading article aside; a show before its own
  episodes), one group per
  kind with `more` and, for episodes left out of `all` because their
  show is listed, `hidden`; per-scope counts; a year taken from the end of
  the query ("dune 2021") as a filter; and up to 3 items from other
  years. Plex is asked each kind in the sections that hold it
  (`/library/sections/{id}/search?type=`), with the year, so the scope and
  the counts are Plex's; people (actors and directors) come from
  `/hubs/search`, once each across sections. Several Plex servers'
  results are merged per kind and their counts summed; a library's search
  asks only its server. Wire-incompatible: clients rebuild on this SDK,
  whose `Session::search` takes a `SearchRequest` and returns
  `SearchResults`.
- Choosing a person lists their items (P3-09): `PersonItems { person,
  offset, limit }` answers `Items` with what an actor or director a
  search found is in, in the served libraries, from
  `/library/all?actor=` (or `director=`) on that person's Plex server.
  SDK: `Session::person_items`.
- `ServerInfo`, the answer to `Hello`, has `web_url`: the server's
  `admin.public_url`, or none. A client links to its web UI (linking a
  Plex account, P3-12) without beginning a device sign-in, whose web
  link was the only other place it appeared. Wire-incompatible.
- SDK: `Session::web_url`, the `web_url` of the Hello of the connection
  the session is on (the latest, after a reconnect), so an app links into
  the web UI from a signed-in screen.
- Frame previews for scrubbing are made on the server (P3-13): for a film
  or episode, a picture every 10 s, 320 px wide, packed as JPEG sheets of
  10 × 10. Each tile is one ffmpeg seek and one keyframe
  (`-skip_frame nokey`), with a hardware decoder where P2-02 found one for
  the codec, tone-mapped for HDR. On a 4K remux that reads well under
  1 GB, where one pass over the file reads all of it. One file at a time,
  by one worker, at nice 19 and the idle I/O class, outside the
  conversion slots. Sets are kept in `state_dir/cache/previews`, named by
  the file's path, size and modification time and the interval, so a
  replaced file gets new ones, under a size limit, least recently used
  first.
- Clients get frame previews (P3-13). `GetPreviews { id }` answers
  `Previews { interval_ms, tile_width, tile_height, columns, rows, count,
  sheets }`, `PreviewsNotReady { done_percent }` while they are made
  (asking puts the item first in line), or `NoPreviews` (music, a file
  they cannot be made of, or `when = never`). Each sheet is an `ArtworkId`
  in the new `preview:` namespace, read on the artwork stream like any
  image (Original, or scaled whole). `Previews::tile(position_ms)` names
  the sheet and the rectangle for a time. Starting a playback makes its
  item's previews next. SDK: `Session::previews`,
  `SdkError::PreviewsNotReady` and `NoPreviews`, and `Previews` and
  `PreviewTile` re-exported. Config, all live: `previews { when =
  "ahead" | "on_play" | "never"; interval_secs = 10; cache_mb = 4096; }`.
  A stopping server gives up the file being made. Wire-incompatible.
- Previews come from Plex's own index where it has one (P3-13): a part
  whose `indexes` says `sd` has its "video preview thumbnails" at
  `/library/parts/{id}/indexes/sd`, a BIF file (a 320 px JPEG every 2 s;
  23.8 MB for a 110-minute film), read from the film's own Plex server
  and packed into sheets as if made here, with nothing decoded. A part
  without one, or an index that cannot be read, is decoded as before.
  `Catalog::preview_frames`, `None` by default.
- `previews.when = "ahead"` (the default) makes previews before anyone
  plays (P3-13): what any user has in progress first, then the newest
  items, then every film and episode of every library, while the cache
  has room for another set; a play or an ask still goes first and may
  evict. The newest and in-progress items are queued again every 10
  minutes, ahead of the rest, so an item added to Plex gets previews
  soon; every library is walked at start, when `ahead` is turned on, and
  every 6 hours.
- My profile's account, PIN, devices and playback on the server (P3-03).
  `me.setDisplayName` (64 characters on one line; blank is the
  username), which clients show at their next `WhoAmI`;
  `me.revokeOtherSessions` ("sign out everywhere else": every other
  session of the caller's, web, CLI and devices); `me.trackPreferences`
  and `me.setTrackPreferences` (the P1-20 preferences a device's next
  playback uses); `me.trackOverrides` (each series' or movie's pick,
  with its title when the catalog answers within 3 s) and
  `me.clearTrackOverride`. `UserInfo.passwordChangedAt`. `me.pinSet`,
  `me.pinClear`, and `me.setPinRequired` turning the PIN off on a device,
  now need a recent sign-in (`RECENT_SIGN_IN_REQUIRED`), as P3-03 says
  of the PIN; asking for it on a device still needs only the session.
- My profile in full in the web UI (P3-03), as the WebProfile,
  WebProfilePhone and WebAdminProfile boards draw it. A consumer gets no
  sidebar: a slim bar (the mark, the server's name, the avatar and Sign
  out) over one 720 px column, avatar and "Name · username" at its head,
  then Account, Sign-in methods, Plex account, Devices and sessions,
  Profile PIN and Playback. An admin keeps My profile in the admin shell,
  in two columns. Account edits the display name (the bar follows) and
  says when the password last changed. Profile PIN sets, changes and
  removes it and switches it on or off per device. Devices and sessions
  lists every live session with "Sign out", and "Sign out everywhere
  else" after asking. Playback sets the audio language (one language, or
  one then the original; a list a device set is kept as its own choice),
  avoiding audio description and commentary, when subtitles show, their
  language and SDH, saved as each is chosen, and lists each series' or
  movie's pick with "Reset". A change that needs a recent sign-in asks
  "Confirm it's you" first, with the password or a passkey, then goes on.
- Single sign-on with OpenID Connect on the server (P3-04). Config, live:
  `auth { oidc [ { name; issuer; client_id; client_secret_file; } ] }`
  (setting `auth.oidc`); the issuer is HTTPS (HTTP on loopback only),
  names and issuers are unique, and any provider needs
  `admin.public_url`, whose `/auth/oidc/callback` is the redirect URI.
  Without `client_secret_file` the client secret is the one set with
  `admin.ssoSetClientSecret`, kept as `secrets/oidc-<name>`; never shown
  or logged. The server is the provider's confidential client with
  `openidconnect`: authorization code with PKCE (S256), `state` and
  `nonce`, the discovery document (kept a minute), and the ID token
  checked for its signature against the provider's own keys (no HMAC,
  never unsigned), issuer, audience, expiry and nonce. A flow is begun
  with `POST /auth/oidc/begin {provider, purpose}` (`signIn`; `link`,
  which needs a recent sign-in; `confirm`, which renews one), lives 10
  minutes in memory, is good once, and is bound to the browser that
  began it by a `SameSite=Lax` cookie of its own. `GET
  /auth/oidc/callback` always redirects: signed in to `/` with the
  session cookie, or back to `/login` or `/profile` with `?sso=` saying
  what happened (`linked`, `unlinked`, `taken`, `already`, `confirmed`,
  `notyours`, `failed`, `unavailable`, `expired`, `cancelled`) and
  `&provider=`. SSO never makes or finds an account: an identity
  (issuer and subject, never email) signs in only the user who linked
  it, one per provider per user, and an identity linked to one user is
  refused to another. New table `external_identities`. `me.ssoLinks`,
  `me.ssoUnlink` (recent sign-in), `admin.userSsoLinks`,
  `admin.userSsoUnlink`; no way to link for someone else. Unlinking, and
  removing a passkey, keep the user's last way to sign in
  (`LAST_SIGN_IN_METHOD`). `UserInfo.hasSso`, `/auth/site`'s `sso` (the
  providers' names; none without a public URL), error codes
  `NO_SUCH_LINK` and `LINK_REFUSED`. A provider that cannot be reached
  fails SSO with "<name> can't be reached right now"; passwords,
  passkeys and sessions are untouched. Tested against a stand-in
  provider with its own keys.
- The web UI's marks are the full logo (the reel in its four frame
  corners) at every size: the admin sidebar, a consumer's top bar and the
  phone bars too, not only the signed-out cards. The three-hole reel is
  the favicon's alone.
- Sign-in providers in the web UI (P3-04), as the WebLogin,
  WebLoginPhone, WebProfile and WebUserSessions boards draw them. The
  login page has "Continue with <name>" for each provider and says "A
  sign-in provider only works once it is linked in My profile"; an
  account that is not linked gets the board's alert. My profile's
  Sign-in methods card lists the providers ("Link <name>", or the linked
  account and "Unlink"; a link to a provider no longer set up is shown,
  to unlink), and says what the provider's callback did. "Confirm it's
  you" offers "Continue with <name>" for a provider the user has linked,
  so a user whose only way in is SSO can still make sensitive changes.
  An admin's user page lists the user's linked accounts with Unlink, and
  the users list counts a provider as a way in. The page reads the
  callback's `?sso=` before the router starts, and takes it out of the
  address.
- A sign-in provider is what its discovery document says (P3-04): the
  token endpoint is called with `client_secret_basic` where offered, else
  `client_secret_post` (one offering neither is refused); PKCE is S256,
  and a provider offering only `plain` is refused; a document whose
  `issuer` is not exactly the configured one is refused, naming both.
  `auth.oidc[].scopes`, `["openid", "profile", "email"]` if left out
  (`openid` always). A link shows the account's `preferred_username`,
  else its email; it is matched by issuer and subject only. The flow's
  cookie follows `admin.insecure_cookies` as the session's does, so SSO
  works over a plain-HTTP `public_url` with insecure cookies on.
- NixOS module: `services.spoolframe.auth.oidc = [ { name; issuer;
  clientId; clientSecretFile; scopes; } ]` (P3-04), written to the locked
  config's `auth.oidc`, each secret passed as a systemd credential
  (`oidc-<n>`) so its file can stay root-only. It asserts
  `admin.publicUrl` is set.
- Previews made ahead run beside each other and give way to encodes
  (P3-13). `previews.workers` (live) is how many files are made ahead at
  once; left out, it is the physical cores the server may use (read from
  sysfs' `core_cpus_list`, no more than `available_parallelism`, the
  logical CPUs where the cores are not known), which the log says at
  start and Settings › Playback shows ("Default 16 (physical cores)";
  `ServerStatus.previewWorkersDefault` in the admin API). They start only
  while no encode runs (a conversion that encodes a stream; a remux does
  not count), and one being made when an encode starts waits before its
  next tile, keeping those it has, and goes on from there when the last
  encode ends. A played or asked-for item is made at once, one at a
  time, encodes or not; one waiting in the ahead queue moves to it, and
  one being made ahead goes on at once where it is. Every tile is still
  nice 19 and the idle I/O class.
- A sign-in with a provider begun on the device approval page returns
  to it (P3-04, P3-06). `POST /auth/oidc/begin` takes an optional
  `return_to` for `signIn`: a path on this server with its query, starting
  with one `/`, of visible ASCII without a backslash, and still a path
  here once resolved (`/../..//x` is refused); anything else, or a
  `return_to` for a link or a confirmation, is refused as invalid input.
  It is kept with the flow, never read from the callback. Signed in, the
  callback sends the browser there; not signed in, there with `sso=` and
  `provider=` after the page's own query. The device page now offers
  "Continue with <provider>" (it did not), passes `/auth/device?code=…`,
  and says what went wrong there; the web UI takes `sso=` and `provider=`
  out of the address and keeps the rest of its query. The login page's
  sign-in still lands on the start page.
- Sign in with Plex finishes at app.plex.tv (P3-10, P3-12). The PIN is
  now a strong one (`POST /api/v2/pins?strong=true`): Plex's sign-in page
  refused the short one with "Security Alert: another device is attempting
  to sign in". Its address now also carries `forwardUrl`, the web UI's
  new `/auth/plex` page at the browser's own origin (the socket's checked
  `Origin`; the CLI has none and gets no `forwardUrl`), which closes its
  window: without it Plex ended on "We were unable to complete this
  request" although the PIN was approved. Polling the PIN still links.
  Every plex.tv request and the sign-in address name the same device:
  product Spoolframe, its version, the server's platform, device
  `Server`. A strong PIN's code is long and not typeable at plex.tv/link,
  so `PlexPin` no longer has `code`, and the wizard's Plex step no longer
  shows a code or plex.tv/link: like My profile's card it says to sign in
  in the Plex window, with "Open the Plex window again" and the hint that
  a browser may have blocked it.
- An admin's web UI starts on the Server page (P3-02): signing in,
  opening `/` or `/admin`, and finishing the setup wizard land on
  `/admin/server` rather than Users, and the mark and wordmark in the
  admin sidebar and the mark in the phone bar link there. A consumer's
  top-bar mark and wordmark link to My profile, where they land as
  before. A page to come back to still wins (the device approval page's
  sign-in returns to the code).
- Marking a season or a show watched (or unwatched) marks each of its
  episodes, specials included for a show, as marking them one by one
  would; before, it was refused as "no watch state". Seasons and shows
  still keep no state of their own.
- `WhoAmI` says whether the user has a PIN and how many digits it has
  (P2-08): `UserSummary.pin: Option<PinState>`, `PinState { digits:
  Option<u8> }`, for "Set · 4 digits" in a client's preferences and for
  sizing a PIN pad (a locked session gets it too). The server now keeps
  each PIN's length (migration 0010, `pin_credentials.digits`) when it is
  set over the client protocol or `me.pinSet`; a PIN set before has
  `digits: None` until it is set again, since its hash cannot tell.
- Changing or removing a PIN over the client protocol takes the current
  one (P2-08): `SetPin { pin, current: Option<String> }` (`current`
  required once the user has a PIN, else `InvalidInput`) and `ClearPin {
  current }`. It is checked as `UnlockProfile` checks a PIN, on the same
  failure limit and the same count of wrong PINs in a row (so neither is
  a way round the lock's limit, and 10 wrong revoke the session on that
  device), and unlocks nothing. SDK: `Session::set_pin(pin, current)`,
  `Session::clear_pin(current)`. The server's `Auth::unlock` is now
  `Auth::check_pin`.
- Each device's kind of client is kept and shown (P2-08, P3-03): `Hello`
  has a required `platform: Platform` (`linux`, `tvos`, `ios`, `macos`,
  `cli`; an unknown one decodes as `Unknown`), and the SDK's `Device` has
  `platform`. The server keeps it per device (migration 0011,
  `devices.platform`) at sign-in, device approval and every `Hello`, so a
  device signed in before gets one when it next connects; until then it
  is `None`. `DeviceInfo.platform` and `SessionInfo.platform` in the
  client protocol and `DeviceEntry.platform` and `SessionEntry.platform`
  in the admin API carry it. The web UI's session and device rows say
  "Linux app", "Apple TV app" and so on in place of "App" ("App" for a
  device that has not said yet; "Web or CLI" for an admin API session,
  which the admin's user page called "Browser or CLI").
  `spoolframe_types::Platform::label` is the shared wording.
- A client reads the signed-in user's Plex link (P3-12): `GetPlexLink`
  answers `PlexLink { link: Option<PlexLink> }`, with the account's
  username and email as My profile shows them (never the token), whether
  the config file makes the link, when it was linked, the last sync run
  since the server started (`PlexSyncSummary`: when, libraries, pulled,
  pushed, skipped, failed) and whether one is running. `None` when not
  linked. Read only: linking stays in the web UI, `<web_url>/profile`.
  SDK: `Session::plex_link()`.
- The SDK's saved servers are dated (P1-13, P1-21): `ServerEntry` has
  `pinned_at`, `verified_at` (when the user last confirmed the
  fingerprint: at pinning, or a later "Verify now"; `None` while not
  verified) and `last_connected_at` (the last connect it answered as
  itself), as `Option<SystemTime>`. They are kept in the servers file with
  each server; a file from before keeps every server, with the dates
  `None` until they happen again. `trust_new_identity` dates the new key
  as pinned and verified now.
- Changing or removing a PIN over the client protocol takes the current
  PIN or the account password (P2-08), so a forgotten PIN is replaced or
  removed without the web UI: `SetPin { pin, proof: Option<PinProof> }`
  and `ClearPin { proof: PinProof }`, with `PinProof::Pin { pin }` or
  `PinProof::Password { password }` (tagged `type`: `pin`, `password`;
  its `Debug` redacts both). The first PIN needs no proof; changing one
  without a proof is `InvalidInput`. A PIN proof is checked as before, as
  `UnlockProfile` checks a PIN (same limit, same count of wrong PINs in a
  row; 10 wrong revoke the session on that device). A password proof is
  checked as `LoginPassword` checks it: a wrong one is a failed sign-in
  for that username from that device (`InvalidCredentials`, then
  `RateLimited`, one limit with `LoginPassword`), never counts as a wrong
  PIN and never revokes the session. A user with no password (passkeys or
  SSO only) who sends one gets the new `Error::NoPassword` (SDK:
  `SdkError::NoPassword`), with nothing counted; the PIN proof works for
  them. A locked session still gets `ProfileLocked`. SDK:
  `Session::set_pin(pin, Option<PinProof>)`, `Session::clear_pin(PinProof)`,
  and `PinProof` is re-exported. The web UI's `me.pinSet` and
  `me.pinClear` are unchanged.
- Users have UUIDv7 ids (P3-20), in place of SQLite row numbers: unique
  beyond one server, saying nothing about how many users a server has,
  and still sorting by creation. `WhoAmI`'s `user_id` is
  `local:<uuid>` (lowercase, hyphenated), still opaque. Wire change: a
  client that kept a `user_id` reads it again from `WhoAmI`; sessions
  keep working, tokens are not keyed on it. Passkey user handles stay
  the random UUIDs they were. The admin API and CLI show no ids and take
  usernames, as before.
- Migration 0012 moves an existing database to the new ids in one
  transaction: each user gets a UUIDv7 made from their creation time,
  in creation order; `password_credentials`, `sessions`,
  `pin_credentials`, `pin_required`, `passkey_users`, `passkeys` and
  `external_identities` move to it; `watch_state`, `continue_hidden`
  (and their `_ids`), `track_preferences` and `track_overrides` move
  from `local:<n>` to `local:<uuid>`, and a `local:<n>` of no user is
  dropped. A row of a user that does not exist fails the migration and
  leaves the database as it was. Before it runs, the server copies the
  database to `state_dir/spoolframe.db.pre-0012` (`.1`, `.2`, ... when
  one is there already) and logs the path; to undo it, stop the server
  and put that copy in place of `spoolframe.db`. After it,
  `secrets/plex-account-<n>` is renamed to `plex-account-<uuid>`, from
  the old-to-new table `legacy_user_ids` the migration keeps, at every
  start until done. An older server refuses the migrated database
  (migration 0012 unknown to it).
- Passkeys in the apps (P3-19), through one relying party every server
  shares: RP ID `spoolframe.app`, origin `https://spoolframe.app`
  (`spoolframe_protocol::{APP_RP_ID, APP_ORIGIN}`). It needs nothing
  configured and does not depend on `admin.public_url`, so a LAN-only
  server has app passkeys though its web UI has none; the server never
  contacts `spoolframe.app`. New in `spoolframe/client/1` (wire change):
  pre-auth `BeginPasskeySignIn { username: Option<String> }` ->
  `PasskeyRequest { challenge, allow_credential_ids }` (empty: any
  passkey the platform finds; with a username, that user's app passkeys)
  and `FinishPasskeySignIn { credential_id, authenticator_data,
  client_data_json, signature, user_handle }` -> `LoggedIn { session }`,
  a session bound to the device as `LoginPassword`'s, with its PIN asked
  as usual; in a session, `BeginPasskeyRegistration` ->
  `PasskeyCreation { challenge, user_id, user_name, display_name,
  exclude_credential_ids }` and `FinishPasskeyRegistration {
  credential_id, attestation_object, client_data_json, name }` -> `Done`.
  All bytes are CBOR byte strings. Registration needs a session signed in
  within 10 minutes, or the new `Error::RecentSignInRequired`. A
  challenge lives 5 minutes, is used once, and is the device's that asked
  for it (a registration's is its session's). Anything that does not
  verify is `InvalidCredentials`, counted by the failed-login limit as a
  web passkey is (then `RateLimited`); a name that is not 1 to 64
  characters is `InvalidInput`. The account's name in the platform's
  passkey list is `<username> on <server name>`; the user handle is the
  random one each user already has per server (P3-05).
- App passkeys are kept with the web UI's, under the relying-party ID
  `spoolframe.app`: listed in `me.passkeys` and `userPasskeys` with the
  new `PasskeyEntry::app` (and `usable`), removable as a web passkey is,
  and counted by the last-sign-in-method rule. The log no longer calls
  them passkeys of another host at start.
- SDK: app passkeys (P3-19). `Client::begin_passkey_sign_in(server,
  username: Option<&str>) -> PasskeyRequest` and
  `Client::finish_passkey_sign_in(server, FinishPasskeySignIn) -> Session`
  (kept as `Client::sign_in` keeps one); `Session::begin_passkey_registration()
  -> PasskeyCreation` and `Session::finish_passkey_registration(
  FinishPasskeyRegistration)`. Raw WebAuthn bytes as `Vec<u8>`, for the
  app to map to and from its platform API; `APP_RP_ID`, `APP_ORIGIN` and
  the four types are re-exported. New `SdkError::RecentSignInRequired`.
- Web UI: My profile and an admin's user page show an app passkey
  (P3-19) as "Spoolframe app · <device>", in the same row as a web
  passkey (`spoolframe.app · added ...`), removable there as one is.
- Passkey management in the apps (P3-19), as the web UI's `me.passkeys`,
  `me.passkeyRename` and `me.passkeyRemove` and through the same store
  calls. New in `spoolframe/client/1` (wire change), in a session:
  `ListPasskeys` -> `Passkeys { passkeys: Vec<PasskeyInfo> }`, the user's
  web and app passkeys oldest first, each `{ id, name, created_at,
  last_used_at, rp_id, app, usable_here }` (`id` the credential id in
  base64url, as the web UI's; `usable_here` only for an app passkey);
  `RenamePasskey { id, name }` -> `Done` (1 to 64 characters trimmed, or
  `InvalidInput`); `RemovePasskey { id }` -> `Done`, needing a sign-in
  within 10 minutes (`RecentSignInRequired`) and refusing the user's last
  way to sign in with the new `Error::LastSignInMethod`. Another user's or
  an unknown `id` is `NotFound`; a locked profile gets `ProfileLocked`.
  SDK: `Session::passkeys() -> Vec<PasskeyInfo>`,
  `Session::rename_passkey(id, name)`, `Session::remove_passkey(id)`,
  `PasskeyInfo` re-exported, new `SdkError::LastSignInMethod`.
- `spoolframe-catalog`: the `Inspect` trait (P3-16), an admin's look at
  a catalog beside `Catalog`: a library's rows a page at a time
  (`browse`: kinds one after another, a title search, the Unmatched and
  No artwork filters), `count` per kind, `child_rows`, `inspect` (the
  item as clients get it, its library, show and season, Plex GUID,
  versions and parts with the mapping used and whether the file is
  found, its children as rows), `check_library` (every file, as
  `check-paths` checks it, each missing one with its item) and
  `backend_link`.
- `spoolframe-plex`: `PlexCatalog` implements it. Rows come from Plex's
  section listings and P3-09's section search with `includeGuids=1`;
  only the rows of the page have their files looked for. Unmatched is a
  `local://` or "none" agent GUID, the same thing Plex's own filter
  shows. "Open in Plex" is the Plex web app's page for the item on the
  server's machine identifier
  (`https://app.plex.tv/desktop/#!/server/<id>/details?key=...`). The
  path check now keeps every failing file with its item
  (`LibraryPaths::missing`, `section`); its counts and output are as
  they were.
- Admin API, catalog browsing (P3-16), admins only (`FORBIDDEN`
  otherwise), read through the catalog of every Plex server (P3-11):
  `admin.catalogLibrary(id)` (counts per kind, unmatched and
  no-artwork counts, Plex's name for the section, and the library's
  path check, started if it has none), `admin.catalogRows(CatalogQuery
  { library, kind, text, filter: Missing | Unmatched | NoArtwork,
  offset, limit <= 200 })`, `admin.catalogChildren(library, id)`,
  `admin.catalogItem(id)` (the client protocol's `Item` reply as JSON,
  with the caller's own playback state; external IDs; versions and
  parts with the mapping used and whether each file is found, looked
  for when asked; children; "Open in Plex"), `admin.catalogArtwork(id)`
  (each image's size as Plex has it) and `admin.catalogCheckPaths(id)`.
  A Plex server that is down is `UNAVAILABLE`: the server keeps no copy
  of the catalog to show instead.
- Each library's last path check is kept while the server runs, until
  its Plex servers, libraries or mappings change. Opening a library
  starts one if there is none, and Server › Media paths' check
  (`plexCheckPaths`) fills it in for the libraries it covers. "Missing
  files" lists that check's own failures, one row per movie, episode or
  track, so it is exactly what `check-paths` reports; a show's, season's
  or album's missing count comes from it. Only the rows of a page look
  for their files as they are listed.
- `GET /catalog/artwork?id=<ArtworkId>&size=thumb|small|medium|large`
  on the admin listener: artwork for the catalog pages, resized through
  the artwork cache, to an admin's session only.
- Web UI: catalog browsing (P3-16). In Server › Libraries a library's
  name opens its items (`/admin/libraries/<library>`): movies, shows or
  albums in a paged table (50, 100 or 200 a page; the page, filter,
  kind and search are in the address). Shows open in place into seasons
  and seasons into episodes, and albums into tracks. Each row has its
  poster, title, year, kind, match (the agents' ids, or Unmatched), its
  mapped path and whether its file is found; a show, season or album
  shows how many of its files are missing. The Columns menu adds
  MediaId, Plex path, Added and Updated. Those columns are kept per
  admin in this browser (`localStorage`). Missing files, Unmatched and
  No artwork filters, a Kind select and P3-09's title search; Missing
  files lists the path check's own list, by episode, with MediaId and
  Plex path shown. The header names the source, the counts and when the
  paths were checked.
- An item (`/admin/libraries/<library>/<MediaId>`) has a header with
  its artwork, MediaId (copy), Matched, files and markers, and "Open in
  Plex". Its tabs are Overview (the item as clients get it, its
  external IDs linked out, the Plex GUID, and Show JSON of the exact
  client reply), Files & paths (each version and part with size, Plex
  path, the mapping used, the mapped path and Found or Not found,
  checked as the page opens), Artwork (each image's id, size and
  source, or None), Markers (a timeline with each range), Children,
  and Debug. Debug is shown greyed out: playback debug (P3-15) is not
  built yet. A consumer who opens a catalog link sees "Only admins can
  see the catalog". On a phone, the rows are cards with back and next,
  and the tabs scroll sideways.
- A Plex server's files must be on this machine (P3-11). Spoolframe
  plays the files itself, so Add a library and the wizard's Plex step
  say so under the server choices. A server away from this network (an
  account server plex.tv has no LAN address for, a public IP, or a
  plex.direct name for one) is marked "Remote · its files must be
  mounted here", and the wizard never picks one for you. A library none
  of whose 5 sample files is found here shows "Not on this machine" and
  holds the add up, with a reason that names its folders. `libraryAdd`
  refuses such a library too (`INVALID_INPUT`), in the same words.
- Movies, shows and episodes carry their age rating, `content_rating`
  ("R", "TV-MA"), as the catalog has it; `None` when unrated. From
  Plex's `contentRating`, in listings and single items alike.
- Shows carry `season_count` (specials count as a season) and `genres`,
  in lists, search and on the show itself, from Plex's `childCount` and
  `Genre` tags. Plex lists only the first two genres in listings and
  search; the show's own item has all of them.
- Music format and position: a track carries `codec` (the shared
  `AudioCodec`), `bit_depth` (bits per sample) and `sample_rate` (Hz) as
  numbers, and `album_track_count` for "track 3 of 9"; an album carries
  `track_count`. The codec is in every listing; bit depth and sample
  rate come with an album's own tracks and a track's own item, which
  ask Plex for the tracks' streams (one request per album, and the
  tracks still load without them if it fails). `album_track_count` is
  set on an album's own tracks; `track_count` on an album's own item,
  where Plex counts them (`leafCount`).
- `MediaTracks` (the `Tracks` reply) says what the file is: `container`
  (the shared `Container`) and `video`, a `VideoTrack` with `codec`
  (`VideoCodec`), `width` and `height` in pixels, `bit_depth` and `hdr`
  (`HdrFormat`; `None` is SDR). From the server's own probe of the file,
  which `Tracks` already runs and caches. HDR10+ shows as HDR10: its
  metadata is per frame, and the probe reads streams, not frames.
- Search: each `SearchGroup` has `total`, how many a "See all" search
  for that group finds (its top match and the episodes under their show
  included): the catalog's exact count for items; for people only when
  all of them are shown, since Plex lists people only up to the limit.
- Search: the top match can be a person. `SearchResults.top` is now a
  `TopResult`, `Item(Item)` or `Person(Person)` (`{"item": …}` or
  `{"person": …}` on the wire). A person is the top match only when
  their name matches better than every title (an exact name over titles
  that start with it), or when only people are found; on a tie the item
  wins. Like an item, the top person is not repeated in their group.
  Their items are listed with `PersonItems`, as before.
- SDK: `Client::saved_profiles(server)` lists everyone signed in on a
  server from this device, each a `SavedProfile` (`username`,
  `display_name`, `sign_in`), read from the device's store without the
  server. `ProfileSignIn::Automatic` has a kept session;
  `ProfileSignIn::Password` is someone whose session the server ended,
  who signs in again. A session the server ends is no longer forgotten
  outright: its token goes and its user stays, as `Password`.
  `Client::forget_profile(server, username)` takes one off; signing out
  still removes the profile too. `Client::profiles` is unchanged: the
  sessions that still work.
- SDK: `Session::connection_path()` says how the device reaches the
  server now, for a player's diagnostics: `ConnectionPath::Lan { addr }`
  (straight to a private, link-local or loopback address),
  `Direct { addr }` (straight to a public address; iroh does not say
  whether a hole was punched), `Relay`, or `Unknown` without a
  connection. It never dials.
- SDK: `Client::connection_path(endpoint_id)` says how the device
  reaches a server now, without dialling and before any profile is
  chosen ("Who's watching"); `Session::connection_path()` is the same
  for its server. Unknown when there is no connection.
- SDK: a connection that dies without closing no longer hangs requests
  (P1-15). An app suspended by iOS came back to a connection the server
  had dropped, and a request on it waited forever. Now every request has
  a time limit (`Timeouts`, default 15 s; `Client::open_with` sets it),
  plus the server's own wait for requests built to wait:
  `AwaitDeviceSignIn` +25 s, subtitle and converted-media reads +10 s,
  requests that may probe the file +30 s, starting a playback or
  changing its subtitle +2 min. A media read or image fails only on a
  pause of 15 s, not on a slow link. Past the limit a request is the new
  `SdkError::TimedOut`; the connection is then asked for a `Ping`
  (3 s), and dropped if that goes unanswered too, so the next request
  dials. A request that only reads (lists, item, search, `WhoAmI`,
  `LookupDeviceSignIn`, media reads, images…) is asked once more on the
  new connection; one that changes something (approve or deny, PINs,
  playback start, marking watched…) never is, since it may have been
  done. A connection that answers the `Ping` is kept: the server is
  slow, not gone. A Hello not answered in time is `Unreachable`.
  `Client::resume()` pings every open connection and drops those that
  do not answer, without dialling servers that have none: apps call it
  on returning to the foreground or waking from sleep. The endpoint's
  QUIC idle timeout is 15 s (keep-alive every 5 s), down from 30 s.
- SDK: a saved profile remembers how it last signed in on this device
  (PX-07), so "Who's watching" can say "Passkey" for a profile whose
  session ended, not only "Password". `SavedProfile.method` is
  `Option<SignInMethod>`: `Password` (`Client::sign_in`), `Passkey`
  (`Client::finish_passkey_sign_in`) or `Device` (approved on another
  device, `Client::await_device_sign_in`, P3-07). It is kept with the
  profile in the sessions store and outlives its session; signing in
  again records the new method. Profiles stored by an older SDK are
  kept, with `None`. `SavedProfile.sign_in` is unchanged.
- A track says whose it is (PX-07). A search result showed only "Can I
  Get It · Track 6" on a blank tile, with nothing to say it is Adele's.
  `Track` now has `artist_name` (the track's own artist from its tags,
  Plex's `originalTitle`, such as "Adele with Chris Stapleton", else the
  album artist, `grandparentTitle`), `album_title` (`parentTitle`) and
  `artwork`: the album's cover as the poster (`parentThumb`, else the
  track's own `thumb`, which Plex sets to the album's) and the artist's
  background (`art`). Every track carries them: listings, an album's
  tracks, an item, search and its top match. Another Plex server's
  track covers name that server, as other artwork does. Wire change:
  the fields are required, as the wire may break for now.
- Metrics (P3-14): `GET /metrics` on the admin listener answers with
  Prometheus text (format 0.0.4). Off by default (`admin.metrics =
  false`), and then not found; when on, only for the addresses and CIDR
  ranges in `admin.metrics_from` (default `127.0.0.0/8, ::1`), and 403
  for anyone else. Behind `admin.trusted_proxies` the address checked is
  the one the proxy forwards for. Both are live settings. The process
  series: `spoolframe_process_uptime_seconds`,
  `spoolframe_process_resident_memory_bytes` and
  `spoolframe_process_open_files` (the last two on Linux).
- Metrics (P3-14), the server's parts, read when scraped:
  `spoolframe_connections_open{kind="app"|"web"}` (Iroh connections,
  admin API sockets); `spoolframe_sessions{user="local:<uuid>",kind}`
  (live sessions, read from the database every 10 s);
  `spoolframe_playbacks_active{plan="direct"|"remux"|"transcode"}`,
  `spoolframe_playbacks_started_total`, `spoolframe_playbacks_ended_total`,
  `spoolframe_playback_errors_total{error="expired"|"failed"}`;
  `spoolframe_conversions_running`, `spoolframe_conversions_paused`,
  `spoolframe_conversions_refused_total` (over `transcode.max_jobs`: jobs
  have no queue), `spoolframe_conversions_stalled_total`,
  `spoolframe_conversion_output_seconds_total`;
  `spoolframe_media_reads_total`, `spoolframe_media_read_bytes_total`,
  `spoolframe_artwork_requests_total`, `spoolframe_artwork_cache_hits_total`,
  `spoolframe_subtitle_reads_total`; per Plex server (its id)
  `spoolframe_plex_requests_total`, `spoolframe_plex_errors_total` (a 404
  is not one) and the histogram `spoolframe_plex_request_duration_seconds`;
  `spoolframe_plex_sync_runs_total{outcome="ok"|"failed"}`;
  `spoolframe_previews_queued{state="waiting"|"making"}`,
  `spoolframe_previews_total{outcome="done"|"failed"}`,
  `spoolframe_ocr_queued`, `spoolframe_ocr_total{outcome}`.
- `spoolframe-plex`: `PlexCatalog::request_counts()`, every request to
  one PMS counted and timed, across the views made of its catalog.
- Tracing spans `client request` (the request's type), `plex request`
  (the path) and `plex sync run` (the user as `local:<uuid>`): log lines
  inside them name them.
- Admin API `admin.activity` (P3-14), admins only (`FORBIDDEN`
  otherwise), for the web UI's Server › Activity page: `now` and the
  last hour's `history` of `ActivityPoint`s (connections, playbacks by
  plan, encodes running and paused, output seconds per second, MEDIA
  reads and bytes per second, artwork requests per second and hit rate,
  subtitle reads, Plex requests and errors per second, previews and OCR
  queued, memory, open files), sampled every 10 s and kept in memory
  only; `totals` since start; each Plex server's requests, errors and
  mean latency; and each user's live sessions. A page polls it.
- The last log lines in memory (P3-14), for the web UI's Server › Logs
  page: `logs.buffer_lines` (default 5000, 1 to 100000, live) lines at
  the level the server logs at, as stderr has them (spans, message,
  fields). Admin API `admin.logs(query)`, admins only: the last lines,
  or with `after` the ones since a page's cursor (`next`), at least as
  severe as `level` and containing `text` in any case; `missed` says
  lines were dropped before they were asked for. A page follows new
  lines by polling with the cursor.
- OpenTelemetry export (P3-14), opt-in: `telemetry { otlp { endpoint;
  protocol = "grpc" | "http"; headers; traces; metrics; logs; } }`, off
  without an endpoint, a live setting. The server's spans (a client
  request, a Plex request, a sync run), its log records at the level it
  logs at, and every metric of `GET /metrics` (counters without `_total`,
  the Plex latency histogram as its `_sum` and `_count`) go to the
  collector, each with the resource `service.name = spoolframe-server`,
  `service.version`, `spoolframe.server.name` and
  `spoolframe.server.endpoint_id`. `headers` (`name=value`,
  comma-separated) is write-only: never logged, shown or returned, only
  whether it is set. Spans and log records are queued (2048 each) and
  exported in batches by tasks of their own; a full queue drops and counts
  (`spoolframe_telemetry_dropped_total{signal}`), a failed export is
  counted (`spoolframe_telemetry_export_failures_total{signal}`) and
  logged at WARN at most once a minute. What is queued is exported when
  the server stops. Built on opentelemetry 0.31, opentelemetry-otlp 0.31,
  tracing-opentelemetry 0.32 and opentelemetry-appender-tracing 0.31.
- Admin API `admin.telemetryStatus`, admins only, for Settings ›
  Telemetry: the export's endpoint, signals and header names, when an
  export last went through, what was dropped since when, the last error;
  the resource attributes; whether `GET /metrics` is on, and the
  addresses refused it in the last hour with their counts.
- Web UI: Server › Activity (`/admin/activity`, P3-14). A card each for
  playbacks (direct, remux, transcode; started, ended, expired, failed),
  conversions (paused by the throttle, output speed, refused at the job
  limit, stalls ended), media reads (bytes, range, subtitle and artwork
  reads, artwork cache hits), connections (apps, web, sessions per
  user), Plex (requests a minute; each server's requests, errors and
  mean latency; watch sync runs), background work (previews and OCR
  queued, done, failed), the process (memory, open files, uptime,
  version) and the telemetry export (on or off). Each has its number now
  and a graph of the last hour, drawn against the hour, so after a
  restart it starts part-way. The page asks `admin.activity` every 5 s,
  says "Live · updated N s ago", and Pause stops it asking. On a phone,
  two small cards a row with the number and the graph only. The sidebar
  has Activity under Server, before Libraries and Settings.
- Web UI: Server › Logs (`/admin/logs`, P3-14): the server's last log
  lines from `admin.logs`, oldest first, in mono with WARN and ERROR
  tinted, each with its local time, level, target (its last part; the
  whole on hover) and text. DEBUG+, INFO+ (the default), WARN+ and ERROR
  pick the least severe level shown, and the text filter (applied as
  typing stops) any text or target; the server filters both. The page
  follows new lines by asking every 2 s after the cursor it was given,
  keeping the newest in sight; Pause holds new lines back and says how
  many ("Paused · 4 new lines"), and Follow shows them. Lines dropped
  before they were asked for are said. Download saves the lines shown as
  a text file made in the browser, times in UTC. The page keeps as many
  lines as the server does (`logs.buffer_lines`). The sidebar has Logs
  under Server, after Activity.
- Web UI: Settings › Telemetry (P3-14), two cards. Prometheus: "Serve
  /metrics" (`admin.metrics`) with its address on the admin listener,
  and Allowed from (`admin.metrics_from`) as chips: loopback is always
  there and cannot be removed, "Add an address" takes an address or a
  CIDR range and refuses anything else, and an address refused in the
  last hour is named with its count and "Allow <address>". OpenTelemetry:
  "Export with OTLP" (off is no `telemetry.otlp.endpoint`), the
  endpoint, gRPC or HTTP, the headers by name only with their values
  masked (Replace the headers, typing every value again, or Remove
  them; a value is never shown or read back), Traces, Metrics and Logs,
  and the resource attributes every export carries. Under it, how the
  export is going, asked every 5 s: "Exporting · last batch N s ago · N
  dropped"; the collector unreachable or failing ("N dropped since
  HH:MM. Trying again every N s." and Try now, which asks again); or
  refused, named with the collector's answer and the headers to check.
  Discard and Save, as the other tabs; it all applies when saved. The
  Activity page links there, and its Telemetry card says how the export
  is going.
- Plex discovery is answered through a host firewall (P3-10). The
  wizard's search for Plex servers (GDM) went out from a random port, and
  each Plex server's unicast answer to it was dropped by the host's
  firewall, which cannot match an answer to a search sent to a multicast
  group or the broadcast address: no server was ever found on a host
  with a firewall. The search is now sent from a fixed UDP port,
  `network.plex_discovery_port` (default 32415: past Plex's own
  32410-32414, which a Plex server on the same host holds), which the
  firewall can open. The setting is live: the next search uses it. A
  port another program holds is given up for any free one, with a
  warning that answers to it may be dropped; 0 is any free port.
  Searches take turns, since two on one port would each get only some
  of the answers.
- NixOS module: `services.spoolframe.plexDiscovery.enable` (default
  true) and `.port` (default 32415) (P3-10). Enabled, the provided file
  sets `network.plex_discovery_port` to the port and, when the host's
  firewall is on, `networking.firewall.allowedUDPPorts` gets it, so
  the wizard's search for Plex servers is answered through the
  firewall. A host that runs the server without the module opens the
  port itself: `networking.firewall.allowedUDPPorts = [ 32415 ];`.
- Sign in with Plex in the setup wizard offers the account's servers
  (P3-10, P3-11). The wizard's Plex step listed only what discovery
  found and a typed address, so after signing in a user's own servers
  (or ones shared with them) were not offered. Now, once the PIN is
  approved, the step asks plex.tv for the account's servers and lists
  them as "From your Plex account", after the ones found on this
  network: each server once, one both found and listed being matched by
  Plex's machine identifier (GDM's `Resource-Identifier`, now
  `DiscoveredPlex.machineId`) or its address, and read at the address
  discovery found. A server reached only through Plex's relay is left
  out; a remote one carries "Remote · its files must be mounted here"
  and is never chosen for the admin. `admin.plexAccountServers` falls
  back to the account the wizard signed in with when the caller has
  linked none (kept in memory, so a restart asks for a new sign-in).
  `admin.plexProbe` and `plexServerAdd` use that account's token for a
  server too, and the new `admin.plexAccountTokenUse(url)` keeps, as
  `plex.token`, the token plex.tv gives the account for the server at
  `url`, which a server shared with the account needs: the wizard
  calls it when one of the account's servers is chosen. A server is
  matched to its plex.tv entry by a connection's URL or by the address
  and port plex.tv says a plex.direct name stands for. Wire change:
  `DiscoveredPlex.machineId` is always sent (null when a server's
  answer has none).
- Protocol: `Error::PlaybackStopped` (P3-15), "the playback was stopped
  on the server": an admin stopped it. A client tells the viewer it
  ended and does not start it again, as it would after
  `PlaybackExpired`. Every later read, progress report, seek or
  subtitle change on its handle gets it, for as long as an idle handle
  would have lived. The SDK's `SdkError::PlaybackStopped`;
  `ManagedPlayback` does not recover from it. A client built before it
  sees `Unknown`.
- Playbacks are kept for playback debug (P3-15): each has a random id
  of its own (never its handle), who plays it on which device, what it
  plays, its plan, when it started, the position its client last
  reported, and its reads over the last 10 minutes (one point a second
  at most: where in the film, and how far its conversion had got). A
  playback that ends is kept for an hour (200 at most) with how it
  ended: its client stopped it, an admin did, it idled out, its device
  started another conversion or was gone too long, its session ended,
  or its conversion failed. An encode keeps its command line and
  ffmpeg's last 50 stderr lines; End conversion stops ffmpeg and frees
  its slot while what it wrote stays readable, and nothing starts it
  again. The command line shown hides the playback handle in its paths
  and any token-like value. All in memory.
- Admin API, playback debug (P3-15), admins only (`FORBIDDEN`
  otherwise); nothing in it changes a playback but Stop and End
  conversion. `admin.playbacks`: every open playback, newest first, and
  those that ended in the last hour with how: user, device, item, plan
  (`direct`, `remux`, `transcode`, `unsupported`) and the plan's own
  reasons, the "playback started" log line's summary, epoch, revision,
  the position the client last reported, where the last read was in the
  film, the furthest byte or segment read, when it was, and the
  conversion's progress, whether the throttle holds it back, whether it
  runs, ended or failed. `admin.playback(id)`: that, the plan laid out by
  stream (what each is in the file, copied, encoded with which encoder,
  read as text, converted, burned in, and the reasons naming it, word for
  word), the ffmpeg command line (paths shown; the playback handle and
  any token hidden), ffmpeg's last stderr lines, and the reads of the
  last 10 minutes; it answers for an ended playback too.
  `admin.playbackStop(id)` and `admin.playbackEndConversion(id)`
  (`NO_SUCH_PLAYBACK`, `NO_CONVERSION` for direct play).
  `admin.catalogDebug(id)`: the item's file as ffprobe sees it (path,
  container, duration, bitrate, size, each stream with its index, codec,
  details, language, title, role, default and forced), the devices "Plan
  for" offers, each subtitle track's text as the cache has it (made,
  being made, not made, or why it cannot be), and the frame previews'
  state; looking queues nothing. `admin.catalogPlanFor(id, request)`:
  the plan `PlaybackPlan` would give a device for those tracks and
  picture-subtitle mode, laid out as above, with the plan itself as the
  client gets it. A device is one connected now (`device:<endpoint>`,
  with what its Hello said it plays) or a stored profile: `linux`
  (the Linux app with GStreamer's usual plugins), `apple-tv` (AVPlayer:
  H.264 and HEVC, AAC, AC-3, E-AC-3, MP4 and TS, WebVTT, HLS), `iphone`
  (as Apple TV, stereo), `mac` (as Apple TV) and `cli` (no player).
- Web UI: Server › Playback (`/admin/playback`, P3-15), in the sidebar
  under Server after Activity. Each playback: what plays, who and on
  which device; its plan's pill (Direct, Remux, Transcode, Cannot play)
  and the plan's own reasons; Range, HLS or Progressive and the epoch;
  the position the client reported and where the reads have got to; the
  conversion's share done with a bar, "Paused by the throttle" when it
  is; and how long since the last read. "Nothing is playing" when
  nothing is, and "Ended in the last hour" with how each ended. Asked
  every 2 s. On a phone, a card each. One playback's page
  (`/admin/playback/<id>`): position, converted to, the throttle and the
  last read with the furthest byte or segment; the plan a row per
  stream (in the file, out, and the reasons naming it) with the log
  line's summary under it; the reads of the last 10 minutes drawn as
  read position against converted-to; the ffmpeg command line with Copy
  ("Paths are shown; tokens never are"), a failure's reason, and the
  last stderr lines. End conversion and Stop playback each ask first;
  an ended playback's page says when and how it ended.
- Web UI: an item's Debug tab (P3-15), now open on films, episodes and
  tracks. Probe: the file's path, container, length, size and bitrate,
  and a row per stream (its index in the file, kind, track number,
  codec, details, language, role), with "Look again". "Plan for…":
  Device (each one connected now, then the stored profiles Linux app,
  Apple TV, iPhone, Mac and CLI, with what each stands for), Audio,
  Subtitles and Picture subtitles (Auto, Text, Burn in); the plan comes
  back as the Playback page lays it out, the plan `PlaybackPlan` would
  give, and nothing plays. Subtitles and previews: each picture track's
  text (and a text track's, once something of it is made), whether it
  is made, being read, failed or cannot be; and the frame previews'
  state.
- Device sign-in (P3-18, P3-07): one code has one outcome. A pending
  sign-in moves Waiting → Claimed → Approved/Failed, or Waiting →
  Denied, each step under one lock and only from the step before, so
  two approvals, an approval and a denial, or an approval and the code
  running out cannot both pass. An approval that the code outruns while
  its session is made revokes that session and tells the approver the
  code is gone (`NotFound` / `NO_SUCH_SIGN_IN_CODE`, not counted as a
  wrong code), as the device was told it expired; a sign-in decided a
  moment before its code ran out is still handed to the device for 25 s.
- Device sign-in (P3-18, P3-07): the approver sees what kind of device
  asks. `DeviceSignInRequest` (the `LookupDeviceSignIn` reply) and the
  admin API's `DeviceSignIn` (`me.deviceSignInLookup`) gain a required
  `platform`, from the waiting device's `Hello`; the web UI's
  `/auth/device` page shows it under the device's name ("Apple TV app",
  `Platform::label`). Wire change: approver apps (phone, Linux) should
  show it beside the device name.
- Web UI (P3-18, P3-01): every passkey prompt opens from the click
  itself, before anything is awaited, as Safari requires. Setup fetches
  the passkey request for the username once typing pauses; sign-in and
  "Confirm it's you" fetch theirs when the card opens; "Add a passkey"
  already had its own. A click before the request is in hand fetches it
  first, as before, and a refused prompt fetches a new one for the next
  click. Checked in WebKit 26.4 (Playwright) with a stand-in
  authenticator that refuses a prompt opened outside the click: a
  passkey-only setup and a passkey sign-in, over HTTPS.
- NixOS VM test (P3-18, P3-04, P3-10): `checks.<system>.nixos-module`
  now boots two machines. `server` sets P3-10's admin options (listener
  on loopback, `publicUrl`, `trustedProxies`) and a P3-04 sign-in
  provider with its secret as a credential, and checks `/auth/site` and
  `spoolframe config show` show them, and that `openFirewall` opens UDP
  7420, 5353 and 32415. `fresh` has only `enable`: not set up, the
  service active, `/auth/site` answering, `config show` working, its
  key and database in `/var/lib/spoolframe` (the service's, mode 700),
  UDP 32415 open and nothing else of ours, and the web UI not reachable
  from another machine. Run, with KVM: it passes, and found no module
  bug; the server package (OpenSSL, P3-05) builds.
- Web UI: Server › Libraries' drag handle works (P3-18): a library
  dragged by it to another row takes that row's place, with a line
  showing where it lands, and the order is saved through `libraryMove`
  as the up and down arrows save it. Only the handle starts a drag, so
  the row's link and watch sync menu work as before; the arrows stay
  for the keyboard.
- The first Plex server can be removed (P3-18), once it is the only one:
  `admin.plexServerRemove("plex")` takes out its libraries and every
  `plex.*` setting of the runtime layer, forgets its token, and leaves the
  server not set up until a Plex server is added again. Its watch state is
  kept under its items' ids (`plex:movie:12`), as a removed library's is,
  and the same server added back finds it. While another server remains it
  is refused (`INVALID_INPUT`), naming them: the next server could take its
  place only by its items taking those ids, which would show the old
  server's state on other films and change every id clients hold. A first
  server the config file names is removed there. The add-library flow's
  Cancel now takes out a first server it added.
- A Plex server that is down keeps its libraries' Plex titles (P3-18):
  the server keeps each section's title as every server last gave it, in
  `state_dir/plex-section-titles.json` (not a setting), and
  `LibraryEntry.plexTitle` is that title while its server is down, so
  Server › Libraries says "Plex · Cabin · Movies" rather than "section 1",
  after a restart too. A server removed is forgotten; a missing or
  unreadable file is filled again by the next answers.
- Search inside a library finds people (P3-18): the actors and directors
  Plex's hubs found in that library's section, each with their count
  there. The hubs already say where each person was found, so it costs
  no call per person; inside a library the hubs are asked for four times
  the limit (at most 100), so people found elsewhere first leave room.
  The request and reply are unchanged; `PersonItems` still lists all of a
  person's items.
- Admin pages (P3-18): a user whose password sign-ins are refused for
  too many wrong ones under their username shows "Rate limited" on the
  Users list and their page, with the wait in its tooltip;
  `UserInfo.rateLimitedSecs` (and `whoAmI`'s) is the wait, from the P1-11
  limiter. A source that is limited is not shown on anyone. The CLI's
  `user list` says "rate limited for N min".
- An admin API session says what signed it in (P3-18): `SessionEntry
  .platform` is `web` for the web UI's cookie sessions (setup, password,
  passkey, SSO) and `cli` for the rest, kept in the session's new
  `client` column (migration 0013); `null` for one from before. The web
  UI shows "Web" or "Command-line client" in place of "Web or CLI", and
  the CLI's `user sessions` likewise. `Platform` gains `web`, which no
  client sends; an older peer reads it as `unknown`.
- Web UI: setup's first-admin step has a display name (P3-18), beside the
  username as the WebSetup board draws it, on the passkey and the
  password-only setup alike. It is optional, checked as `setDisplayName`
  checks it (at most 64 characters, one line) before the account is
  made, and given through `setDisplayName` when the step is finished, so
  the Users list and My profile show it. The setup API is unchanged.
- An app confirms it is its user (P3-07): a session signed in more than
  10 minutes ago, which gets `RecentSignInRequired` for approving a
  device, adding or removing a passkey, or no longer asking for the PIN,
  sends `ConfirmPassword { password }` or `BeginConfirmPasskey` then
  `FinishConfirmPasskey(FinishPasskeySignIn)`, both answered `Confirmed`,
  and asks again; it no longer has to sign out and in. Only that session
  is refreshed, with the store call the web UI's `me.confirmPassword` and
  `me.confirmPasskey` use, and failures count under the same keys as a
  login (`InvalidCredentials`, then `RateLimited`). The passkey challenge
  lists only the user's app passkeys and is the session's on its device;
  a user without one gets `NotFound`, without a password `NoPassword`. A
  PIN is not a confirmation, and a locked profile gets `ProfileLocked`.
  The SDK has `Session::confirm_password`, `begin_confirm_passkey` and
  `finish_confirm_passkey`.
- Web UI: the setup wizard's summary warns about missing files (P3-18,
  P3-10), as the WebWizardDone board draws it: the Paths line names each
  library some of whose sample files this server cannot read ("Music: 2
  of 5 missing"), beside the Change link that opens the Paths step. The
  summary runs the Paths step's sample check again on the saved
  mappings, so a mapping changed since then is what it shows. No API
  change.
- Sign in with Plex works for every Plex server (P3-18, P3-11): Add a
  library offers "Sign in with Plex" when no Plex account lists servers
  (none linked in My profile, none signed in with since the server
  started), then lists that account's servers; the one chosen is probed
  and added with the token plex.tv has for it, as the wizard does for the
  first, and the other servers keep theirs. Admin API:
  `plexPinCheck(id, keepToken)` gains `keepToken` (required): the Plex
  step passes `true` and the token is kept as `plex.token` as before;
  with `false` the account is only remembered, for `plexAccountServers`,
  `plexProbe` and `plexServerAdd`. A wire change for callers of
  `plexPinCheck`.
- Admin pages show the Plex and Spoolframe versions (P3-18, P3-02), where
  the WebServer board places them: This server's Version is "0.5.0 ·
  9f3c2a1" and the Plex card says "Plex Media Server 1.41 · <host:port> ·
  N libraries", from `PlexStatus.version` (to its minor, as the wizard's
  Plex step says it). Admin API: `ServerStatus.revision` (required,
  `null` when unknown) is the source revision the binary was built from,
  read at compile time from `SPOOLFRAME_GIT_REV`; the nix package sets it
  to the flake's short revision (`-dirty` for a dirty tree), and a plain
  `cargo build` or a flake without git leaves it `null`, so only the
  version shows. The CLI's `status` prints `version: 0.5.0 (9f3c2a1)`.
- Server › Media paths says when the files were last checked (P3-18,
  P3-02): "1,204 files · checked 2 minutes ago" on the first row, as the
  WebServer board has it, moving on while the page is open. The server
  keeps the last check of every library with when it finished, so the
  page shows it again when opened, until the server restarts or its Plex
  servers, libraries or path mappings change. Admin API: `plexCheckPaths`
  answers a `PathCheckRun { at, reports }` (Unix seconds) in place of
  the bare list, a wire change; `plexLastPathCheck` gives the kept one,
  or `null`. A check of one library is answered the same way but not
  kept.
- A media file or a subtitle file beside it that is swapped for a symlink
  during its playback is not read through the link (PX-10, PX-09
  finding 1). Direct play reads only the file it started with (its device
  and inode), so a read after the swap is `Unavailable`; a subtitle file
  is opened without following a symlink and must be a regular file, and
  may still be replaced by another file as P2-11 allows. Subtitle files
  found beside a film are regular files, or symlinks to one in the same
  directory; a FIFO or a link out of the directory is skipped.
- Plex paths are confined (PX-10, PX-09 finding 12): a path Plex reports
  with a `..` component is never served or probed, and once
  `plex.path_mapping` (or a library's mappings) has any rule, a path that
  no rule maps is refused too; the path check counts it under "no
  matching mapping". A library at the same path on both hosts needs a rule
  from that path to itself. With no rules at all, Plex's paths are used as
  they are, as before.
- An admin's changes that could take over an account or the server need a
  recent sign-in, as the user's own do (PX-10, PX-09 finding 3): setting
  a password, removing a passkey, clearing a PIN or no longer asking for
  it, unlinking a sign-in provider account, adding an admin or making
  one, setting or unsetting an `admin.*` or `auth.*` setting, a sign-in
  provider's client secret, and a Plex server's token. From a session
  signed in more than 10 minutes ago they are `RECENT_SIGN_IN_REQUIRED`;
  the web UI then shows "Confirm it's you" and tries the change again.
  Admin API: those methods may now answer `RECENT_SIGN_IN_REQUIRED`.
- A new password signs out whoever knew the old one (PX-10, PX-09
  finding 4): `me.setPassword` revokes every other session of the user's,
  in browsers and on devices, and keeps the one it came from;
  `admin.userSetPassword` revokes every session of that user's, except
  the admin's own when they set their own. Devices are asked to sign in
  again (`Unauthenticated`). The web UI's password forms say so. Admin
  API: no new fields; the revocation is a change of behaviour.
- The Plex token reaches only the server it is for (PX-10, PX-09
  finding 5). Spoolframe follows no redirect from a Plex server, so
  `X-Plex-Token` is never sent on to another host. `plexProbe` and
  `plexServerAdd` no longer fall back to the first server's token for
  another URL, such as one a LAN discovery answer named: they use a
  pasted token, else the one plex.tv lists for that server under the
  linked Plex account (or the wizard's Sign in with Plex), and a probe of
  a server already added uses its own. Add a library no longer offers the
  first server's token for a new server; it asks for the account or a
  pasted token. Admin API: a change of behaviour for callers that relied
  on the fallback.
- Bitmap subtitles read for OCR are bounded (PX-10, PX-09 finding 8): a
  PGS object or picture larger than 4096 × 4096 stops the track's
  reading with an error, and a DVB region or page past that size is left
  out, instead of allocating what the file's header says (up to 4 GiB).
  ffprobe's packets of a track are read to 512 MiB, a `.sup` to 256 MiB
  and tesseract's text to 16 MiB. Each tesseract run may take 5 minutes
  and each ffmpeg or ffprobe pass over a film (copying a track out,
  reading its packets, converting a text track) 15, then it is killed and
  the subtitle fails to read.
- A file that says it is longer than 48 hours gets no frame previews and
  no HLS (PX-10, PX-09 finding 11): its length is ffprobe's, from the
  file, and it sized the previews' tiles and the HLS grid and playlist.
  Previews of it fail with that reason, and an HLS playback of it is
  `PlaybackFailed` saying so. Direct play and a progressive conversion
  are unchanged.
- Connections from devices that are not signed in get small limits
  (PX-10, PX-09 findings 7 and C-3). A device with no live session (a
  *stranger*) may open 4 bidirectional streams at once and send at most
  512 KiB unread, with request frames of at most 64 KiB; a device with a
  live session gets 100 streams and 16 MiB, on the connection it signs
  in on (`LoginPassword`, `FinishPasskeySignIn`, an approved
  `AwaitDeviceSignIn`) and on every later one. No client may open a
  unidirectional stream. A stream whose kind byte and first frame do not
  arrive within `network.first_frame_timeout_secs` (10) is reset with
  `reset::FIRST_FRAME_TIMEOUT`. At most `network.max_stranger_connections`
  (64) stranger connections are held; one more is closed with
  `close::BUSY`, and a signed-in device is always let in. When a device's
  last live session ends (sign-out, revoke, "sign out everywhere else",
  too many wrong PINs, its user disabled, or expiry, checked every
  minute), its connections are closed with `close::SIGNED_OUT` once its
  replies are delivered (at most 2 s), and it reconnects as a stranger.
  Connections that send nothing for 15 s are dropped (iroh keeps alive
  every 5 s). Protocol: `close::BUSY`, `close::SIGNED_OUT`,
  `reset::FIRST_FRAME_TIMEOUT` and `codec::read_frame_bytes_within` are
  new.
- One user or device can no longer fill the mutation replay pools (PX-10,
  PX-09 findings 6 and C-2). A pending mutation reserves what its kind of
  reply can take (1 MiB for `StartPlayback`, `ChangeSubtitle` and
  `SeekPlayback`, 64 KiB for passkey ceremony options, 16 KiB for the
  rest) in place of 1 MiB for every one, and a finished one its
  outcome's size. Each endpoint and each user may hold an eighth of a
  pool's entries and bytes: 512 and 8 MiB of the signed-in pool, 64 and
  1 MiB of the anonymous one. Anonymous outcomes are replayed for 30 s
  once known, not for the operation's whole expiry. Over its share, a
  mutation gets `RateLimited` (retry after 1 s).
- A full sign-in limiter no longer refuses everyone (PX-10, PX-09 findings
  9 and A-4). When a new username or source finds its 100,000 keys held,
  the keys out of the window go first, then those whose last failure is
  oldest. Sign-in attempts (`LoginPassword`, `FinishPasskeySignIn`) from
  devices that are not signed in now share one budget: a burst of 20,
  then 5 a second. Past it they get `RateLimited`. A signed-in device
  adding a user does not draw on it.
- Password hashing and checking run at most once a core at a time
  (PX-10, PX-09 findings 10 and A-5): logins, PIN checks and password
  changes wait for a free core instead of each starting Argon2 (about
  19 MiB) on the blocking pool. The admin API's JSON-RPC refuses batch
  requests (C-5): one message could carry any number of calls. No
  Spoolframe client sends them; a caller that did gets an error for the
  batch.
- Anonymous callers can no longer fill the sign-in tables (PX-10, PX-09
  findings 16, 17, A-6 and C-6). `Hello`'s `client_name`,
  `client_version` and `device_name` are cut to 128 characters
  (`MAX_HELLO_TEXT`), not refused: what the server keeps, lists as
  connected and shows to an approver is the cut text. At most 256
  device sign-ins are pending on the server (`MAX_PENDING`; a device
  still has at most 3), past which `BeginDeviceSignIn` is `RateLimited`.
  One remote address may hold at most 16 web passkey sign-ins
  (`/auth/passkey/begin`, 429 past it) and 16 SSO flows
  (`/auth/oidc/begin`); a caller with no source address (loopback, or an
  untrusted proxy) is not counted apart. A stranger's
  `BeginPasskeySignIn` draws on the stranger sign-in budget, as its
  `FinishPasskeySignIn` does.
- A password change or an admin's reset closes the user's other devices'
  connections at once with `close::SIGNED_OUT` (PX-10, findings 4 and
  7), as a sign-out or a revoke does, where they waited for the
  minute's recheck.
- An app passkey sign-in can no longer be relayed from one server to
  another (PX-10, PX-09 finding 2). Every server shares the relying party
  `spoolframe.app`, so a malicious server could hand an app the challenge
  of another server and sign in there with what the app signed. Now a
  server sends a nonce, and the challenge is SHA-256 of a tag, the
  server's endpoint id and the nonce: the server uses its own id, the SDK
  the id it pinned (`spoolframe_protocol::app_passkey_challenge`). This
  applies to sign-in, confirmation and registration. Wire change:
  `Reply::PasskeyRequest` and `Reply::PasskeyCreation` are now
  `PasskeySignInBegun` and `PasskeyRegistrationBegun`, with `nonce` in
  place of `challenge`. The SDK still gives apps a `PasskeyRequest` and a
  `PasskeyCreation` with the challenge in them, so apps change nothing.
  `BeginPasskeySignIn` with a `username` no longer lists that user's
  credential ids to anyone who asks; only that user's passkeys finish it.
- The SDK reads the server's close codes (PX-10). A connection closed
  with `close::SIGNED_OUT` ends every session the SDK keeps for that
  server, and a call in one of them is `SdkError::SignInRequired`: a call
  it cut off, and each call after it, at once and with no dial. Before,
  it was `Unreachable` or `TimedOut`, and only the retry learned the
  session was gone. The SDK no longer reconnects as a stranger after a
  sign-out; the state goes to `Disconnected` and the next call dials.
  `Client::signed_out` returns a `SignOutWatch` that fires on each such
  close, after the sessions are ended, so an app can show "Who's
  watching" with no request in flight. A connection refused with
  `close::BUSY` is the new `SdkError::ServerFull` (try again later), not
  `Unreachable`; a reconnect refused so stops. Session-less calls cut
  off by a sign-out are retried on a new connection as before.
- Trusted devices (P4-01): a device a user chose to remember opens their
  profile again without a password once their session has ended. The
  device's Iroh key is the proof, so it works with the Internet down.
  Wire revision 4 (`PROTOCOL_VERSION` 4):
  - `LoginPassword`, `FinishPasskeySignIn` and `BeginDeviceSignIn` take
    a required `remember`. It is never true unless the user ticked
    "Remember this device".
  - `ApproveDeviceSignIn` takes the approver's `remember`. A device is
    trusted only if it asked and the approver agreed.
    `DeviceSignInRequest.remember` says that the device asked.
  - `LoggedIn` says whether the device is `remembered`.
  - The new pre-auth `TrustedProfiles` lists this device's own trusted
    users, and `ResumeProfile` opens a session for one of them. Every
    refusal is `Unauthenticated`. A device that requires the PIN gets a
    locked session. A resumed session is not a recent sign-in: its user
    confirms before a sensitive change.
  - The new `SetDeviceTrust` turns trust and auto-login on for this
    device, after a recent sign-in. It turns trust off for any of the
    user's devices, and that ends the user's sessions there.
  - `DeviceInfo` has `trusted` and `auto_login`.

  At most one user per device has auto-login. Auto-login turns the PIN
  off there, and the PIN turns auto-login off. These end trust: signing
  out, a session ended by its user or an admin, "sign out everywhere
  else", ten wrong PINs, any password change or reset, and disabling the
  user. Trust unused for `auth.trust_idle_days` (default 180) lapses.
  Migration 0014 adds `trusted_endpoints`. SDK: `remember` on `sign_in`,
  `finish_passkey_sign_in`, `begin_device_sign_in` and
  `approve_device_sign_in`. New calls: `Client::trusted_profiles`,
  `Client::resume_profile`, `Session::set_device_trust` and
  `Session::remembered`.
- Trusted devices in the admin API and the CLI (P4-01, for the web UI's
  P4-03). `DeviceEntry` (`me.devices`, `admin.userDevices`) has
  `trusted` and `autoLogin`. `DeviceSignIn` (`me.deviceSignInLookup`)
  has `remember`: the device asked to be remembered.
  `me.deviceSignInApprove` takes the approver's `remember`. The web UI
  sends `false` until P4-03 shows the box. `me.setDeviceTrust(endpointId,
  trusted, autoLogin)` works for any device the caller has signed in on.
  `admin.userSetDeviceTrust(username, endpointId, trusted, autoLogin)`
  works for any user's device. Both need a recent sign-in in either
  direction (`RECENT_SIGN_IN_REQUIRED`). A device the user never used is
  `NO_SUCH_DEVICE`, and auto-login without trust is `INVALID_INPUT`.
  Stopping trust ends the user's sessions on that device. `user devices`
  shows "trusted" and "opens at start". `user trust <name> --device
  <name|prefix> [--off | --auto-login]` sets trust.
- Trusted devices on the web (P4-03):
  - The web approval page (`/auth/device`) shows "Remember this device",
    ticked, when the device asked to be remembered. Approved as is, the
    device is trusted; unticked, it signs in just this once. A device
    that did not ask shows no box and is never trusted. Approving after
    the recent sign-in has lapsed asks "Confirm it's you", then approves.
  - My profile's "Devices and sessions" lists each device the user has
    signed in on, with or without a live session, beside the browsers'
    and the CLI's sessions. Each device has three switches: PIN, Trusted
    (with a Trusted pill) and Auto-login. A browser's row shows "—" for
    each. The Profile PIN card keeps only setting, changing and removing
    the PIN.
  - An admin's user page shows the same three switches per device, made
    through `admin.userSetDeviceTrust` and `admin.userSetPinRequired`.
  - On both pages, "Stop trusting" asks first. It says that the user is
    signed out on that device at once and needs a full sign-in there.
    Turning auto-login on says first that the PIN is no longer asked for
    there and that the device no longer opens anyone else at start.
    Asking for the PIN where auto-login is on says first that auto-login
    turns off. Each change that needs a recent sign-in asks "Confirm it's
    you", then is made. A toast says what was done.
  - Signing out a trusted device from My profile says that it is no
    longer trusted, since P4-01 ends trust on any revocation of the
    device's session.
- Saved servers remember every direct address (PX-12). The SDK kept only
  the addresses of the last connection's paths, and each connect replaced
  them: a phone that last reached the server over its public IPv6 forgot
  the address it had reached it at over a VPN. Now each saved server keeps
  a set of addresses, each with when it was last seen. A connect adds
  every address it reached and never removes any. The server announces its
  addresses inside the connection, and iroh opens a path to each one it
  can reach, then closes all but the best within a millisecond. The SDK
  follows those path events for as long as the connection is open, so an
  address reached only for that moment is saved too. An address the server
  announces that this device cannot reach then (a VPN address while the
  device is off the VPN) is not saved: iroh does not show it. An address
  not seen for 30 days is dropped at the next sighting, and only the
  newest 32 are kept. Every one is dialled, with the addresses given by
  the app and heard on the LAN, and iroh takes whichever answers. A
  servers file from an older SDK keeps its addresses, as seen at the first
  load. `ServerEntry.addrs` lists them all, the address in use first. No
  wire or API change.
- `Client::profiles` lists the sessions left when the server signs the
  device out while it runs (PX-10). It read the kept sessions, then asked
  the server after each one; a `close::SIGNED_OUT` that landed between the
  two made that ask `SdkError::SignInRequired`, and the whole list failed
  with it. Now that session is left out and its profile needs a password,
  as for one the server answers `Unauthenticated`. No API change.
- A signed-in device is told the server's addresses (PX-12). Iroh shows a
  client only the paths that opened, so a phone that never reached the
  server's VPN address could not learn it, though iroh announces it inside
  the connection. The new `Request::ServerAddresses` answers
  `Reply::ServerAddresses { addrs }`: every address on the server
  endpoint's interfaces, with its port, but loopback, link-local and
  unspecified ones. The addresses go as text on the wire. Only a live
  session is told (`Unauthenticated` otherwise), never `Hello`; a locked
  profile is told too. No new revision: a server without it answers
  `Unsupported`. The SDK asks after each sign-in or resume, and on each
  new connection when it keeps a session there, and saves what it is told
  with the server's addresses, marked as told. The same 30-day age-out and
  32-address cap apply, but a told address never pushes out a reached one:
  the newest reached addresses are kept first, and told ones fill the room
  left. A told address that a connection reaches becomes reached. A
  servers file from before keeps its addresses as reached. No API change.
- `network.announce` chooses which addresses a signed-in device is told
  (PX-12). The server told every address on every interface, and on a
  host with Docker that includes its bridges (172.17.0.1, 172.18.0.1),
  which no device reaches. Told now are the addresses on
  `announce.interfaces` (each interface when empty), less those on
  `announce.ignore_interfaces`, less those in `announce.ignore`
  (addresses and CIDR ranges), plus `announce.add` (`ip` with the
  server's port, or `ip:port`), which is told even when an ignore matches
  it. Interface names take `*` and `?`. `ignore_interfaces` is
  `["docker*", "br-*", "veth*", "virbr*"]` by default, the others empty.
  A bad address, range or empty name is a config error naming the key.
  Restart settings; the interfaces are read each time a device asks.
  `spoolframe-server status`, the web UI's server page and the start-up
  log show the addresses told now (`ServerStatus.told_addresses`, a new
  required field).
- A path mapping for every library saves (P3-18). The wizard's Paths
  step failed on Continue with "value: null is not a value" for a
  mapping added by hand: the admin API's `PathMappingEntry.library` is
  `None` there, which serde writes as `"library": null`. A setting's
  value now leaves out a `null` member of an object, as a missing key; a
  `null` setting, or one in a list, is still refused.
- The wizard's Paths step keeps saved mappings that no library folder
  is under (P3-18). Its rows show only the folders of the libraries
  served, and Continue saved only the rows and the mappings added there,
  so a mapping for a library not served yet, or for a prefix no folder is
  under, was erased. Those now load as extra rows, under their library
  or "Every library"; with the check failed, every saved mapping does.
- Server › Media paths keeps its last check through a library reorder
  and a restart (P3-18). The check was kept against the catalog object
  it ran on, and any library change (even a reorder) or a restart
  replaced that, so the page lost it. It is now kept while what it read
  is the same: the path mappings, and each served Plex section's key,
  title and folders (`PlexCatalog::paths_basis`, asked of Plex when the
  page loads). A changed mapping or folder still drops it. It is saved
  in the state directory as `last-path-check.json` (mode 0600, written
  whole through a temporary file), holding a hash of what it read rather
  than the paths.
- The NixOS module and the server are hardened (PX-11 findings 32-36,
  38):
  - The module locks `admin.insecure_cookies` off. The new
    `admin.allowInsecureCookies` option leaves the setting to the web UI.
    The server refuses a change that turns insecure cookies on while
    `admin.public_url` is `https`, or that sets an `https` public URL while
    they are on. This applies to `settingSet` and to the setup code's page
    (`/auth/setup/check`), which answers 400. A config file that already
    has both still only gets the start-up warning.
  - The module's `admin.listen` default is now `127.0.0.1:7421`, not every
    IPv4 interface. Set it to another address only with a TLS proxy in
    front. `null` still gives the server's own default.
  - The unit gets `UMask=0077`, `MemoryHigh`/`MemoryMax`/`TasksMax` (the
    new `resources.*` options, 6G/8G/4096 by default), a system call
    filter (`@system-service`, without `@privileged` and `@resources`, but
    with `setpriority` and `ioprio_set`, which the previews use; refused
    calls fail with EPERM), `SystemCallArchitectures=native`,
    `ProtectProc=invisible`, `ProcSubset=pid`, `ProtectClock`,
    `ProtectHostname`, `ProtectKernelLogs`, `RestrictSUIDSGID`,
    `RemoveIPC`, and `PrivateUsers` when no GPU is used. `ProtectHome` is
    now `true`; the new `mediaUnderHome` option makes it read-only again.
    VA-API gets only its render node (`transcode.vaapiDevice`), not every
    DRM node. `MemoryDenyWriteExecute` is not set: GPU drivers make code
    at run time. The VM test scores the unit with `systemd-analyze
    security`.
  - The server sets its umask to 077 at start. The database is created
    0600, and an existing database, WAL and WAL index are made 0600 at
    start. The backup before migration 0012 is 0600. The cache
    directories are made 0700, ones an older server left open included.
  - The module opens the Plex discovery port (UDP 32415) only with
    `openFirewall`, or on the interfaces in the new
    `plexDiscovery.interfaces` option. Before, it opened it on every
    interface whenever the firewall was on. The server now takes a GDM
    answer only from a network of the interface it came in on, or from
    one of the host's own addresses.
  - The server warns at start, and the module warns at evaluation, when
    the admin listener is on loopback, `public_url` is set and
    `trusted_proxies` is empty: a proxy on the same host that the server
    is not told about.
- The admin listener's answers are hardened (PX-11 findings 21, 37 and
  13):
  - Insecure cookies (`admin.insecure_cookies`) drop only `Secure` now.
    The session and sign-in provider cookies stay `HttpOnly`, so page
    scripts cannot read them over plain HTTP either. The web UI's texts
    about insecure cookies say so.
  - Every answer carries `X-Content-Type-Options: nosniff`,
    `X-Frame-Options: DENY` and a content security policy fitted to the
    web UI: `default-src 'self'; script-src 'self' 'wasm-unsafe-eval';
    style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:;
    font-src 'self'; connect-src 'self'; object-src 'none';
    base-uri 'none'; form-action 'self'; frame-ancestors 'none'`. The
    wasm needs `wasm-unsafe-eval`. The app sets `style` attributes and
    puts its font faces in a `<style>` element, which needs
    `unsafe-inline` for styles. Pages that a debug build takes from
    `dx serve` get no policy, so hot reload keeps working. `/auth/*`,
    `/jsonrpc` and every JSON answer get `Cache-Control: no-store`.
  - `/catalog/artwork` serves only JPEG, PNG and WebP. Any other type
    from Plex, SVG included, gets 502 and a warning in the log.
- The SDK passes on a server's `web_url` only when it is an `http` or
  `https` URL with a host (PX-11, PX-09 finding 18). Any other one in
  `ServerInfo` (`Session::web_url`) or `DeviceSignInStarted`
  (`DeviceSignIn::web_url`), such as `file:` or an app's own scheme, is
  dropped with a warning, as if the server had no web UI.
- `deny.toml` and `deny-sdk.toml` list the two accepted advisories with
  their reasons (PX-11 finding 39, PX-09 C-15): RUSTSEC-2023-0071 (`rsa`,
  used only to verify OIDC ID token signatures) and RUSTSEC-2024-0436
  (`paste`, an unmaintained build-time proc-macro). `cargo deny --locked
  check advisories` now passes on both, so a new advisory fails it.
- The web UI's approval page (`/auth/device`) follows the WebApproveStates
  board in every state (P4-03):
  - Signed in, it asks `Sign in "<device>"?` with Deny and Approve. It
    shows the code big, and the server's name, host and key fingerprint
    in a box, to be matched against the device's screen.
    `deviceSignInLookup` now answers with a required
    `serverFingerprint` for this.
  - "This device will be remembered" says whose profile the device can
    open, and that unticking signs it in just this once.
  - Opened without a code, it takes the code in a big centred field, with
    "8 letters. Dashes and lowercase are fine."
  - A wrong code says "That code doesn't work" and keeps the code in a red
    field, with Try again. Too many wrong codes counts the wait down
    ("Try again in 11:20") with the field and button disabled.
  - Signed out, it shows the code around the sign-in form and says that
    signing in comes straight back to it.
  - Approved and denied end on a big check or circled x, with no button
    to the web UI.
- The web UI's trust dialogs and toasts use the WebTrustStates board's
  words (P4-03). "Open your profile automatically on <device>?" with Turn
  on, "Ask for your PIN on <device>?" with Turn PIN on, and the shorter
  "Stop trusting" text. On an admin's user page, the dialogs name the user
  by display name ("Stop trusting Alice's Living room Apple TV?") and say
  the user is not told by email. The toasts read "… · PIN off there" and
  "Stopped trusting <device> · signed out there". "Confirm it's you" says
  it is about "changing how your devices sign in". Each dialog has the
  board's icon: play, lock, or a yellow shield.
- My profile's Devices and sessions card follows WebProfile and
  WebProfilePhone (P3-03):
  - The column headers are small caps.
  - A browser's row is named for the browser where it is this one
    ("Firefox on Linux", from its User-Agent), and "Web browser"
    otherwise. Its line reads "Web browser · 3 days ago".
  - The card ends with the board's footnote about trust, auto-login and
    confirming it's you. The extra "Sign out everywhere else" button is
    gone, as the board has none. Each row still signs its own sessions
    out.
  - At phone width, "This device" or Sign out sits at a row's top right,
    the switches are labelled under them, and a browser's row says "A
    browser can't be trusted or open by itself."
  - The "Trusted" pill beside a device's name is gone: the switch says
    it.
- An admin's user page lays out the user's devices as WebUserSessions
  and WebAdminPhone do (P4-03). It has the board's description, and a
  Clear PIN button on each row (the PIN is one per user, so it clears it
  everywhere, as its dialog says). The "Trusted" pill is gone. At phone
  width each device is a card with its switches labelled under them,
  and the bar's title is the user's display name. A session is named as
  My profile names it: "Web browser" and "Command line" instead of
  "Browser" and "web / CLI".
- The device switches explain themselves (P4-03). On My profile's
  Devices and sessions and on an admin's user Devices, a legend under the
  table or cards says what PIN, Trusted and Auto-login do, each name in
  bold. It is where the footnote was. The admin's legend says "this
  user's profile". The 180 days a trusted device may go unused is the
  server's default: the admin API does not expose
  `auth.trust_idle_days`. Each column head, phone label and switch has
  its legend line as its description (`aria-describedby`) and as its
  `title`. Each switch that cannot be pressed has a visible reason. With
  no PIN, the PIN line says how to get one (My profile) or that no device
  can ask for one (admin). Auto-login's line says it needs
  Trusted. On My profile, a last line says a browser can't be
  trusted or open by itself, which a wide row shows only as dashes.
- A user's device can be deleted (P4-03). Signing a device out kept it
  in the user's devices, since a revoked session still lists it. Deleting
  it deletes the user's sessions there, live or revoked, with its trust
  and PIN requirement for them, in one transaction. It leaves the list,
  and if it signs in again it is new. Other users' sessions, trust and
  PIN requirement on that device are kept. The device's connection
  closes with `SIGNED_OUT` once no user's session is left on it.
  - Admin API: `me.forgetDevice(endpointId)` and
    `admin.userForgetDevice(username, endpointId)`. Both always need a
    recent sign-in (`RECENT_SIGN_IN_REQUIRED`); a device the user never
    used is `NO_SUCH_DEVICE`.
  - Client protocol: the new `ForgetDevice { device }`, answered `Done`.
    It needs a session and a recent sign-in (`RecentSignInRequired`), is
    a mutation, and a locked profile cannot send it. This device is
    `InvalidInput` (sign out with `Logout`); a device that is not the
    user's is `NotFound`. An added request: `PROTOCOL_VERSION` stays 5.
  - SDK: `Session::forget_device(device)`.
- Delete on the web (P4-03, canvas v75). My profile's Devices and
  sessions has Delete beside Sign out on each app's device, signed in or
  not; a browser's row and this device have none. An admin's user
  Devices has it beside Clear PIN on each device, and at phone width in
  each device card's header. Delete is red words with a trash can and no
  border, quieter than Sign out. It asks "Delete <device>?" ("Delete
  Alice's <device>?" on an admin's page): "It is signed out and
  forgotten. If it signs in again it shows up as new." with Cancel and a
  red Delete. Then a toast says "Deleted <device>" and the list is read
  again. A session past its recent sign-in asks "Confirm it's you"
  first, then deletes. My profile's rows switch to the wide layout at
  600px instead of 520px, so that Sign out and Delete fit side by side.
- The Server page follows WebServer and WebAdminPhone (P3-02):
  - LAN discovery is a switch that sets `network.mdns`. That setting
    applies at the next start, so the page says "Applies after a
    restart". Once it is changed, the page offers Restart now where the
    server runs under a supervisor. A value the config file sets cannot
    be changed here.
  - An IPv6 address wraps only between its groups, and its last group
    stays on the line with the port.
  - "Told to devices" lists its addresses as Addresses does, with a line
    saying what they are.
  - At phone width the card shows only the name, the version, the full
    fingerprint under its label, and a Copy key button.
- The users list follows WebUsers (P3-02):
  - Admins come first.
  - An admin's avatar is teal. Anyone else's tone follows the letter the
    avatar shows, so Alice is mauve and Steve is peach, as on the
    boards, on every page.
  - Under the table, "<user>'s devices" shows a tile for each device
    the picked user signed in on. Each tile has the key's start, the
    kind, when it was last seen, that user's sessions on it with
    Revoke, and "also: …" for other users on the same device. The admin's
    own devices show first. Clicking a row, or its device count, picks
    another user.
- The admin sidebar and phone drawer have the boards' Overview and Plex
  items (P3-02, P3-12). Overview (`/admin`) is now an admin's start page.
  It shows four tiles (playing now, users, uptime, and whether Plex
  answers), what plays now, the server's name, fingerprint and version
  with Copy server key, and each library with its state. It reads again
  every 15 seconds. Plex opens Settings › Plex, where the Plex Media
  Server and the admin's Plex account are. That tab now marks Plex in
  the sidebar, not Settings.
- Server › Libraries follows WebLibraries (P3-11). Library names are
  white, turning teal only when pointed at. The column headers are 12px
  subtext with no row styles mixed in. The watch sync choice is 96px
  wide, and rows are as tall as the board's. The note about the first
  change saving the full list of libraries now says plainly what
  happens.
- The setup wizard's Done card follows WebWizardDone (P3-10). The
  fingerprint is in monospace. The Playback line names the encoder
  Automatic picks ("Automatic (VA-API) · 2 encodes at once"). Missing
  files are one warning beside Paths: the library, or how many
  libraries. At phone width the labels narrow and the warning goes
  under the value, so no line breaks inside a word.
- Smaller web UI fixes from the browser review (P3-18):
  - The reset-password dialog says, as WebUsersStates does, "Alice will
    be signed out on every device, and needs the new password to sign in
    again", naming the user by display name.
  - My profile's Plex account card has a teal outline icon, as every
    other card does.
  - The wizard's button that removes a path mapping has an accessible
    name.
  - Password fields are in forms: setup's password, Plex token fields,
    and OpenTelemetry header values.
  - `GET /auth/me?or=null` answers `null` when no one is signed in. The
    web UI asks that way, so a signed-out page no longer logs a failed
    401 request in the browser's console. Without the query it is 401,
    as before.
- An app passkey signs in, or confirms (P3-19, P3-07), with an empty
  `user_handle`. The Linux client gets no user handle from a phone over
  caBLE, so it sends an empty one, and the server refused every such
  sign-in. Now an empty handle is absent: the passkey's credential id
  says whose it is, and the signature, challenge, counter and failed-login
  limit are checked as before. A confirmation still takes only the
  session's user's passkey. A handle that is sent must still be the
  passkey's user's. The web UI's passkeys still need one.
- `FinishPasskeySignIn.user_handle` is now `Option<Vec<u8>>` (P3-19).
  No handle is CBOR null, and the key is still required; a handle is a
  CBOR byte string, as before. The server took an empty handle as no
  handle; now it is `InvalidInput`, which uses no challenge and counts as
  no failed sign-in. The client SDK's `finish_passkey_sign_in`
  and `finish_confirm_passkey` send an app's empty handle as `None`.
  `PROTOCOL_VERSION` stays 4: see "The user handle" in PROTOCOL.md.
- Each user chooses how picture subtitles (PGS, VobSub, DVB) are shown:
  read as text (OCR), the default, or shown as pictures. The choice is
  `subtitles.bitmap` in the track preferences (`"text"` or
  `"pictures"`), kept per user, so it follows the user to every device.
  When an app asks for `bitmap: auto`, the server reads the track as text
  if it can, else the app draws the pictures, else they are burned in. A
  user who wants pictures has the app draw them, or has them burned in.
  An app's explicit `text` or `burn_in` still wins. With the server's
  `subtitles.ocr` off, pictures are shown whatever the preference. Before
  this, `auto` let an app that draws PGS draw it, and read the track as
  text only for apps that cannot. The admin debug plan's `auto` plans as
  for a user who never chose.
- The track preferences say whether the server offers picture subtitles
  as text. `GetTrackPreferences` and the admin API's
  `me.trackPreferences` now answer the preferences with `ocr_offered`
  (`ocrOffered`), true when `subtitles.ocr` is on and tesseract has a
  language. Apps show the picture subtitle choice disabled when it is
  false. The SDK's `track_preferences` returns `TrackPreferencesInfo`.
  The reply's encoding changed: update the server and SDK together.
- The web UI's OCR switch moved from the Plex form (the wizard's Plex
  step and Settings › Plex) to the Playback settings and the wizard's
  Playback step, beside the OCR languages. It reads "Offer picture
  subtitles as text (OCR)": "Picture subtitles (PGS, VobSub, DVB) can be
  read into text, so any device can show them styled and sized. Each user
  picks what they see." The note under it says what users get when OCR
  is off or tesseract has no language. My profile › Playback has a new
  row, "Picture subtitles": Read as text (OCR) or Show as pictures. When
  the server does not offer OCR, the row is disabled, shows pictures, and
  says why.
- Each server has a server id: 80 random bits, written as 16 lowercase
  base32 characters, a DNS label. The server makes it at its first start
  and keeps it in `server.id` in its state directory (mode `0600`),
  beside its key. A new key keeps it. `spoolframe-server id` prints it
  under the endpoint id, each line labelled, and the server logs it with
  its fingerprint. A `server.id` that is not one stops the server.
- `PROTOCOL_VERSION` is 5 (PX-14): update the server and SDK together.
  `ServerInfo` has a new required field, `server_id`. Revision 5 also
  covers PX-13's change to the `GetTrackPreferences` reply (now a
  `TrackPreferencesInfo` with `ocr_offered`), which shipped without a
  bump. A mismatched
  build is now refused at `Hello`, not on one request later.
- Admins see the server id (PX-14). The admin API's `serverStatus` has
  a required `serverId`. `spoolframe-server status` prints it and the
  passkey domain, `<server id>.spoolframe.app`. The web UI's Server page
  has a "Passkey domain" row, under the fingerprint, with a copy button:
  the domain a password manager lists the app passkeys under.
- The SDK's pin is the server's key and its server id (PX-14). Both are
  pinned at the first connect; a server saved before takes its id at the
  next connect. A new name is saved without asking. A new key with the
  pinned id is `IdentityChanged`, and `trust_new_identity` keeps the id.
  The pinned key with a new id is the new `SdkError::ServerIdChanged`,
  refused every time. A new key and a new id are another server: a name
  no longer marks a server with an id pinned as replaced.
  `ServerEntry` has `server_id`.
- App passkeys have a relying party per server (PX-14):
  `<server id>.spoolframe.app`, at `https://<server id>.spoolframe.app`,
  for registration, sign-in and confirmation. A security key with
  passkeys for two servers, or two accounts, offered all of them to a
  sign-in that listed none, and a server refused the one the client
  took; now it offers only that server's. The server refuses another
  relying party's hash and any other origin, `https://spoolframe.app`
  too. The challenge stays bound to the pinned key (PX-10), as a server
  can name another's id.
- `PasskeyCreation` and `PasskeyRequest` carry `rp_id` and `origin`,
  which the SDK makes from the pinned server id; `APP_RP_ID` and
  `APP_ORIGIN` are gone. A passkey's account name is
  `<username> @ <server name>`; its display name is the user's own.
- App passkeys made for `spoolframe.app` are kept. They sign in nowhere,
  are listed as app passkeys that are not usable, and My profile says to
  remove them and add them again in the app. The server logs them at
  start. `LEGACY_APP_RP_ID` and `is_app_rp_id` name them.
- Home has one row per show (P1-14). While an episode of a show is in
  progress, the show is in Continue watching and has nothing in Next up;
  finishing that episode puts the one after it in Next up. Every episode
  in progress counts, also one past the length of Continue watching.
  Before, the next episode could be in both rows (it was the one in
  progress), and a show with a later episode in progress was in Next up
  at the episode after an older one watched.
- "Remove" removes only its card (P1-22). `HideFromContinueWatching`
  with an episode hides that episode, from Continue watching or Next up,
  not its show. The show's other episodes stay. A removed Next up episode
  stays out until it is watched, and then the one after it is next up. A
  removed episode in progress does not keep its show out of Next up.
  Playing or marking a removed item brings it back, as for a movie; a
  write for another episode of the show no longer does. The wire is
  unchanged: apps already send the card's own id. Migration 0015 drops
  the hides made per show before, so those shows come back to Home once.
- Every field of the client protocol, the admin API and the models they
  carry is required (PX-15). Before, about 70 fields had serde defaults,
  among them `SessionEntry.device_name`, the `ServerStatus` fields and
  all of `TrackPreferences`, so a peer that left a field out was read as
  if it sent none. Now it is refused, with the missing field named. A
  field with no value is sent as `null`. `PROTOCOL_VERSION` stays 5:
  the server, the SDK and the Linux app already send every field, so
  their bytes do not change. The web UI now sends `return_to: null` to
  `/auth/oidc/begin` when there is none. Stored track preferences from
  before a field existed still load: the server fills in the defaults
  when it reads a row. Device-local files (the SDK's saved servers and
  sessions) keep their defaults.
- ffmpeg, ffprobe and tesseract run in a sandbox of their own (PX-11
  finding 34). The new `media.sandbox` setting is `required`, `auto` (the
  server's default) or `off`; `media.bwrap` names bubblewrap (`bwrap` on
  `PATH` by default).
  - Confined, each run is in a bubblewrap sandbox: new user, mount, PID,
    network, IPC and UTS namespaces, so no network at all; a read-only
    root with only the system's programs and libraries in it; no state
    directory, `/proc`, `/tmp` or `/home`. Each input file (the film, a
    subtitle file beside it) is opened by the server and bound in by its
    file descriptor, symlinks followed, and refused if it leads into the
    state directory or systemd's credentials. The job's own directory is
    the one writable path. A seccomp filter refuses new processes (only
    threads), sockets other than Unix ones, and `ptrace`, mounts,
    namespaces, keyrings, `bpf`, `io_uring` and the like. A run that may
    use the GPU also gets its device nodes, `/sys` and
    `/run/opengl-driver`.
  - `required` stops the server at start when bubblewrap cannot confine a
    program; `auto` then runs the tools unconfined and logs an error
    saying so; `off` never confines them, with a warning.
  - Confined or not, a run's environment is cleared to a short list
    (`PATH`, the GPU drivers' and tesseract's variables), with `HOME` and
    `TMPDIR` in its own directory. It gets limits it cannot raise:
    memory (`RLIMIT_DATA`, which grows with the core count: an encode
    2 GiB and 512 MiB a core), CPU time, the largest file it may write,
    and no core dumps. It runs in a process group of its own, and an
    encode is paused, resumed and stopped as a group.
  - `media.*` settings now need a recent sign-in, as `admin.*` and
    `auth.*` do.
  - The nix package puts bubblewrap on the server's `PATH`. The NixOS
    module has a new `media.sandbox` option, `required` by default; with
    it on, the unit allows the user, mount, PID, network, IPC and UTS
    namespaces and the `@mount` and `capset` calls, and sees all of
    `/proc` (`ProcSubset=all`), which bubblewrap needs. The dev shell has
    bubblewrap, and the tests' real ffmpeg, ffprobe and tesseract run
    confined.
  - An encode that ended at once could lose its last progress lines, and
    so its output time; they are read after it ends now.
- A client no longer sees ffmpeg's own words when a conversion fails
  (PX-09 finding 23): they named the server's scratch directory, the
  playback's handle and where ffmpeg is installed. Its reads get
  `PlaybackFailed` with "the conversion failed on the server", and one
  that cannot run ffmpeg at all "the conversion could not be started on
  the server". The server's own reasons (stalled, scratch space full,
  ended by an admin) are sent as before. ffmpeg's last lines stay in the
  log and on the admin's playback page.
- The setup code is no longer sent to the OTLP collector (PX-09 finding
  20): whoever read the logs there could set up a server that has no
  users yet. It is still logged at warn to stderr, the journal and the
  Logs page, under the target `spoolframe::local_only`, which the export
  never takes.
- Without `admin.public_url`, the web UI and the admin API take a browser
  only at the listener's address or `localhost` (PX-09 finding 22). A page
  at a name made to resolve to the listener (DNS rebinding) sent that name
  as both `Host` and `Origin`, which passed. Reaching the web UI by a name
  now needs `admin.public_url`; the refusal's log line says so.
- Wrong passwords from elsewhere no longer lock a user out where they
  signed in before (PX-09 finding 24). Five failures for a name still
  refuse it for 15 minutes from any new place, and a guessing source is
  still refused for every name; but the last 16 places (endpoints,
  addresses) a right password, passkey or PIN came from are not refused
  for the name's own failures. The setup code is now limited per caller:
  five wrong codes from one place no longer keep the owner from setting
  the server up.
- A preview sheet is served only while its film is (PX-09 finding 25).
  Its id was enough to fetch it for as long as the cache kept it, after
  the film's library stopped being served too. The server now checks the
  catalog still has the item the previews were last asked for, and that
  its file is the one they were made of. After a restart a client asks
  for the previews again before their sheets, as players do.
- A PMS's answer is read only up to its limit (PX-09 finding 26): 64 MiB
  for JSON, which had none, 256 MiB for a preview index and 32 MiB for an
  image, refused as soon as it passes it. Before, the whole answer was read
  first, so a malicious PMS could make the server hold whatever it sent
  in 15 seconds. A preview sheet's first tile must be at most 320 pixels
  wide and twice as tall as wide: its height is the film's shape, which a
  crafted file sets, and a sheet is ten by ten of it.
- What one consumer can start is bounded (PX-09 finding 15, with the
  timeouts of PX-10): at most 4 text subtitle conversions run at once,
  and at most 64 subtitle tracks are being made or waiting (past that,
  one more is "try again later", not queued); the queue of previews asked
  for keeps the newest 16; a user can begin 5 Plex sign-ins in 15
  minutes (`plexLinkBegin` then answers `RATE_LIMITED` without asking
  plex.tv), and keeps at most 5 PINs.
- A media or artwork stream whose reader takes nothing for
  `network.stalled_read_secs` (new, 120 by default) is reset (PX-09
  finding 14). It held its file open, and what waited to be sent, for as
  long as the connection lived, so one client could pin as many as it
  could open streams.
- Without `admin.public_url`, web passkeys take only the listener's own
  port as their origin, `http://localhost:<port>` (PX-09 finding 28). Any
  localhost port was taken, so a page on another one (a dev server,
  another app) could have the user's passkey sign and relay the sign-in
  here. An SSH tunnel must keep the listener's port.
- The web UI's device approval says where the device asked from (PX-09
  finding 27): "The TV asked from 192.168.86.20." For a public address
  it warns instead: the device is on the internet, not on the
  approver's network, so approve only one you can see; a code someone
  sent you is theirs. `deviceSignInLookup` has the new `address` and
  `fromInternet`.
- ffmpeg, ffprobe and tesseract are confined with Landlock and seccomp,
  not bubblewrap (PX-11 finding 34). Each run confines itself between
  fork and exec, with no namespace, so the NixOS unit keeps its full
  hardening again: `RestrictNamespaces=true`, `ProcSubset=pid`, and no
  `capset` or `@mount` in `SystemCallFilter`; `systemd-analyze security` scores
  it 1.6 again (2.5 with bubblewrap), and the VM test's threshold is
  that 1.6.
  - A confined run may read and run the system's programs and libraries,
    read each input file (the inode the server opened and checked) and
    the directories it was given, and write its own directory, whose
    files it cannot run. Nothing else: not the state directory,
    systemd's credentials, `/home` or `/proc`. Landlock also refuses TCP
    (ABI 4), and signals and abstract Unix sockets out of the run (ABI
    6). The seccomp filter also refuses `connect(2)` and `sendto(2)` to
    an address now: without a mount namespace the host's Unix sockets
    are in sight.
  - `media.sandbox = "required"` needs Landlock ABI 3 (Linux 6.2) or
    later; `auto` runs the tools with the seccomp filter and the limits
    only on a kernel without it, with an error in the log; `off` is as
    before. The server logs the ABI at start, and shows the tools
    confined: a confined ffprobe must be refused the state directory and
    a listener on loopback, or `required` does not start.
  - `media.bwrap` is gone, and so is bubblewrap from the package's
    `PATH` and the dev shell. The unit allows the three `landlock_*`
    calls, which `@system-service` does not have.
  - Not kept from bubblewrap: a PID, mount, network, IPC and UTS
    namespace of the run's own. A run sees the unit's processes and
    every path's name and metadata, but can open, signal or connect to
    none of them (security/report.md 34).
- `spoolframe-probe` (PX-11 coverage gap 3): checks over live QUIC that
  a server keeps the limits it documents for a device with no session.
  `spoolframe-probe --endpoint <hex> --addr <ip:port> [--budget N]
  [--check-cap] [--check-limits] [--json]`. Each check is PASS, FAIL or
  SKIP with its evidence, and each ends with a `Ping`:
  - a `Hello` from another protocol revision is refused, and not kept;
  - `Libraries`, `Item`, `StartPlayback` and `ServerAddresses` without a
    session are `Unauthenticated`;
  - a stranger gets no unidirectional stream and at most 4 bidirectional
    ones, a well-formed request over 64 KiB is `Malformed`, and a stream
    silent after its kind byte is reset after
    `network.first_frame_timeout_secs`;
  - with `--check-cap`, the 65th stranger connection is closed `BUSY`;
  - with `--check-limits`, the 6th wrong password for a username made up
    for the run is `RateLimited`.
  - Every connection and stream counts against `--budget` (200), and 3
    exchanges in a row unanswered or `Internal` stop the run. Every
    frame it sends is a real request; malformed frames are the fuzz
    targets' job. It is `MIT OR Apache-2.0`, and links no server crate.
- `spoolframe-probe --username <name> --password-file <path> [--web
  <url>] [--web-origin <origin>]` (PX-11 coverage gap 1): signed-in
  checks as a consumer account. It signs in once over QUIC, from a fresh
  key of the account's own, and once on the web listener; a refused
  sign-in is never tried again. The password is read from the file only,
  and is in no line of the report.
  - `consumer-admin-refused`: the account is a consumer on both sides,
    and nine admin reads (`admin_userList`, `admin_settings`,
    `admin_logs`, …) are `FORBIDDEN`. No admin mutation is sent.
  - `session-bound`: the session from another endpoint key is
    `Unauthenticated`, and still works from its own.
  - `visibility`: what `Libraries` lists; a library and an item on a
    Plex server no server has are `NotFound`.
  - `recent-sign-in`: on a fresh session, `RemovePasskey` of a passkey
    id no account has gets past the recent sign-in check (`NotFound`).
  - `signed-in-streams`: the signed-in connection opens 8 streams at
    once, past a stranger's 4.
  - `session-reread`: `Ping` and `WhoAmI` work; `Logout` closes the
    connection `SIGNED_OUT`, and the session is `Unauthenticated` after.
  - The run signs out every session it made, past the budget if need be,
    and lists what the account still has (`me_sessions`, `me_devices`).
    Web requests count against the budget, and a 5xx counts towards the
    stop rule.
- Music on iOS starts (P2-03): a device keeps "now + next", the playback
  it plays and the one it starts after it. Starting a third ends the
  device's oldest converted playback, and its encode slot. Before, every
  start ended the device's earlier conversions, so the iOS app's next
  track, prepared 140 ms after the first for gapless audio, ended the
  first's HLS remux, and its segment reads failed as `PlaybackExpired`.
  With no slot free (`transcode.max_jobs = 1`), the device's own earlier
  conversion still gives way to the new start, as before; another
  device's slot is never taken.
- HLS declares each variant's peak rate as `BANDWIDTH` and its mean as
  `AVERAGE-BANDWIDTH` (P2-05). AVPlayer refuses a segment over
  `BANDWIDTH` ("Segment exceeds specified bandwidth for variant",
  CoreMediaErrorDomain -12318), and copied FLAC was declared at
  640 kbit/s whatever its rate. A copied stream, or an encode with no
  cap, now declares the source's rate (for music, the file's own) and a
  peak half again over it; a capped video encode declares its cap, and a
  peak of the cap plus its two-cap buffer over one 6 s segment; an audio
  encode declares its bitrate and a tenth more.
- A panic while a lock is held no longer breaks that feature until a
  restart (PX-10). The server, the SDK, `spoolframe-media` and
  `spoolframe-probe` use `parking_lot` locks, which do not poison; with
  `std::sync` locks, every later `lock()` after one panic panicked too.
- A first PIN set in an app needs a recent sign-in, as the web UI's
  `pinSet` does (PX-09 A-14): `SetPin` with no `proof` from a session
  that signed in over 10 minutes ago is `RecentSignInRequired`, and the
  app asks "Confirm it's you". An unlocked session left on a TV could put
  a PIN on the account, which its owner then had to prove to change.
  Changing a PIN with a `PinProof` is unchanged: the proof confirms it.
- `PROTOCOL_VERSION` is 6 (PX-09 finding 27): update the server and SDK
  together. The apps' device approvals can say where the device asked
  from, as the web UI's does: `DeviceSignInRequest`, the reply to
  `LookupDeviceSignIn`, has a new required `requested_from`, `null` or a
  `DeviceAddress { address, network }`, where `network` is `loopback`,
  `local` or `internet`, judged as the web page's `fromInternet`. The
  SDK re-exports `DeviceAddress` and `AddressNetwork`. An app shows "The
  TV asked from 192.168.86.20.", and for an `internet` (or unknown)
  address warns instead: approve only a device you can see.
- Every way to change the first Plex server's token needs a recent
  sign-in (finding 44), as `plexServerSetToken` already did for every
  server's: `admin.plexAccountTokenUse`, `plexPinCheck` with `keepToken`,
  and `settingSet`/`settingUnset` on `plex.token`. From a session that
  signed in over 10 minutes ago they are `RECENT_SIGN_IN_REQUIRED`, and
  the web UI's Plex step (the wizard and Settings) asks "Confirm it's
  you", then goes on: a PIN approved meanwhile is kept, not used up.
  Signing in with Plex only to add servers (`keepToken = false`) is
  unchanged.
- `admin.plexServerUpdate` is gone: nothing called it, not the web UI,
  the CLI or a test. A Plex server's address and name change with
  `settingSet` on `plex.url`, `plex.name` or `plex.servers`, as before.
- Two admin methods are renamed, so a name says which of a similar pair
  it is (a wire change; the web UI moves with them):
  `admin.plexPathCheck` is `plexPathTry` (it tries unsaved mappings on a
  sample, and keeps nothing; `plexCheckPaths` checks every file under the
  saved ones), and `admin.plexSync` is `plexSyncOverview` (who is linked
  and how their sync is going; `plexWatchSync` runs one).
- Picture subtitles (PGS, DVB and VobSub, read as text with OCR) are
  decoded in a child process, never in the server (finding 45). A few
  hundred bytes of a crafted track could ask for gigabytes of pictures,
  and a `.sup` beside a film took the whole server down when anyone
  played it with text subtitles.
  - The server runs its own binary again, as the hidden
    `spoolframe-server decode-subtitle`, confined as ffmpeg is
    (`media.sandbox`): it reads the track on its standard input, writes
    its cues' pictures into the job's directory and nothing else, and
    prints their times. It may use 4 GiB, 10 minutes of CPU and 10
    minutes in all.
  - A track decodes within a budget: 20,000 cues, 1 Gi pixels of
    pictures, and 64 Mi pixels held at once between cues. A film's
    track is 1 to 3 thousand cues of about 100 thousand pixels each.
    Past the budget the track is not read, and the reason says why
    ("the track's pictures come to more than 1073741824 pixels"); it is
    never cut short.
  - A decoder that panics, is refused by its budget, or is killed past a
    limit fails that track only.
  - At start, with OCR on, the server decodes a one-cue track with it and
    shows it may not write the state directory; `required` does not
    start otherwise, and `auto` logs an error ("SUBTITLE DECODER MAY NOT
    WORK OR NOT BE CONFINED").
  - `spoolframe-media`: `pgs::cues_within`, `dvb::cues_within` and
    `vobsub::cues_within` take a `bitmap::Budget`; `cues` keeps
    `Budget::DEFAULT`, and `dvb::cues` now returns a `Result`.
    `Ocr::recognise` reads pictures the decoder wrote (`decode::picture`),
    and `ocr::text_cues` takes their times.
- Refused requests are logged (finding 46): one line each, at WARN, on
  the target `spoolframe::refused`, with `kind`, `channel` (`admin_api`,
  `web` or `quic`), `request` (the method, path or request type),
  `source` (the caller's address, or the device's short id), `user` when
  known (the session's user, or the username a sign-in gave) and
  `reason`. The kinds are `unauthenticated` (a token that is not live,
  or not this device's: "session bound to another device"; a live
  session refused another session's playback: "playback is another
  session's"), `forbidden` (not an admin), `recent_sign_in_required`,
  `profile_locked`, `sign_in_failed` ("unknown user", "wrong password",
  "user disabled", "wrong PIN", "passkey refused", "wrong setup code")
  and `rate_limited`. A request with no session at all is `no_session`,
  at INFO only: every signed-out caller makes one. No line has a
  password, PIN, code or token. Per source and kind, 10 lines a minute
  are written, then one line, "N more refusals suppressed"; at most
  10,000 sources are counted apart. The lines reach the OTLP export like
  other warnings.
- Changing where a Plex token is sent needs a recent sign-in (finding
  47), as changing the token does (44): `settingSet` and `settingUnset`
  on `plex.url` and `plex.servers` (one key with every other server's
  address, name and paths), and `admin.plexServerAdd` while no Plex
  server is configured, since the first takes the token kept before it.
  From a session that signed in over 10 minutes ago they are
  `RECENT_SIGN_IN_REQUIRED`; the web UI's Plex Save and the Libraries
  page's add ask "Confirm it's you" and go on. `plex.name`,
  `plexServerSetPaths` and `plexServerRemove` are unchanged.
- A device approval no longer warns that a device in the same home is on
  the internet (finding 27). With IPv6, a home's devices have public
  addresses in the server's own /64, and every one of them was called
  `internet`. An address in the network of one of the server's own
  interface addresses, by that interface's prefix length, is now
  `local`, for the web page's `fromInternet` and the apps'
  `DeviceAddress` alike. Only the server's own networks count: another
  /64 of the same ISP block is still `internet`.
- `PROTOCOL_VERSION` is 7 (PX-12): update the server and SDK together.
  The events stream has a new event, `ServerAddresses { addrs, relays }`:
  the addresses a signed-in device is told, as text, and the URLs of the
  iroh relays the server uses (empty while `network.relay` is off). Each
  event is the whole list, and replaces the one told before. Both fields
  are required.
- The server pushes `ServerAddresses` on the events stream of each
  signed-in connection (PX-12): right after a sign-in on it (password,
  approved device sign-in, app passkey, trusted-device resume), right
  after `Hello` from a device that has a live session, and to every
  signed-in connection when the endpoint's addresses change. A
  connection with no session is pushed nothing. `relays` lists the URLs
  of the relays `network.relay` names: none while relays are off, which
  is the only setting accepted until remote access.
- The SDK applies the pushed `ServerAddresses` (PX-12) and no longer asks
  for the addresses on each connection. Each list replaces the told
  addresses saved before, so an address the server stopped telling (a
  Docker bridge now ignored) goes at once, not after 30 days. Addresses
  this device reached stay, and age out as before. The relays are saved
  with the server; a servers file written before has none. The SDK does
  not dial through them yet: its endpoint has relays off.
- The `ServerAddresses` request and reply are removed (revision 7): the
  pushed event does their work, and nothing else asked. A server answers
  the request `Unsupported`. `spoolframe-probe`'s check of requests sent
  without a session no longer sends it.
- `network.announce` leaves out virtual interfaces (`docker*`, `br-*`,
  `veth*`, `virbr*`) unless `announce.interfaces` names them: a device
  told 172.17.0.1 would dial its own docker0. Before, the same list was
  the default of `ignore_interfaces`, and an ignored interface stayed
  ignored even when `interfaces` named it. Now `ignore_interfaces` is
  empty by default and is for the user's own list, which still wins over
  `interfaces`. To tell a bridge, name it: `interfaces = ["enp*",
  "docker0"]`, or `["*"]` for every interface. A config that set
  `ignore_interfaces = []` to tell the bridges now needs that instead.
- `ServerEntry` shows what the server advertises apart from every dial
  hint (`addrs`, unchanged): `advertised_addrs`, the addresses of the
  latest `ServerAddresses` event in the server's order; `relays`, the
  relay URLs it listed; and `advertised_at`, when it came (to the
  second). They are empty and `None` for a server that never told this
  device, or one not saved. An address this device only reached is not
  in `advertised_addrs`. Older servers files load with none.
- Strangers can no longer fill the anonymous operation pool and refuse
  every other device's sign-in (finding 48, independent review M-1). An
  anonymous outcome that changed nothing (an error, or
  `DeviceSignInPending`) is not kept for replay; a retry runs again.
  Password and passkey sign-ins, which the strangers' bucket meters, have
  a pool apart from `BeginDeviceSignIn`, `AwaitDeviceSignIn` and
  `ResumeProfile`. A device sign-in is waited on by one
  `AwaitDeviceSignIn` at a time: a newer one ends the older as
  `DeviceSignInPending`.
- Eight signed-in users at their shares can no longer fill the
  operation pool (finding 49, independent review M-3): a user already
  holding operations may not take the pool's last eighth, which is kept
  for users holding none.
- Setup-code and device sign-in code guesses are counted before they are
  checked (A-13), as passwords already were: guesses sent at once can no
  longer pass the limit of 5. A right code is not counted.
- A proxy on the same host that the server is not told about is refused,
  not only warned of (findings 29 and 38, the second review's M-4): with
  `admin.listen` on loopback, `admin.public_url` set and
  `admin.trusted_proxies` empty, the config does not load. The server
  does not start, with an error naming `admin.trusted_proxies`, and a
  `settingSet` or `settingUnset` that would make that shape is refused
  as `INVALID_INPUT`. The new `admin.not_proxied = true` (a restart
  setting; NixOS `admin.notProxied`) says nothing proxies to the
  listener, and lets the shape load: its loopback callers are taken as
  local and share one failed-login limit, as before. The NixOS module's
  warning is now an assertion with the same opt-out, checked by the new
  flake check `nixos-module-assertions`.
- Changing the OTLP export needs a recent sign-in (finding 56, third
  review G-7): `settingSet` and `settingUnset` on every `telemetry.*`
  key, as on `admin.*`, `auth.*` and `media.*`. The endpoint receives
  every span, metric and log record, and `telemetry.otlp.headers` is a
  secret sent with each export. The web UI's Telemetry Save already
  asked "Confirm it's you" for the metrics settings, and now does for
  the export too.
- Changing `plex.token_file` needs a recent sign-in (finding 57, third
  review G-8), as `plex.token` does: the file it names is read and sent
  as the first Plex server's token.
- A listener on every interface with `admin.public_url` set and
  `admin.trusted_proxies` empty is warned of at start (finding 58, third
  review G-9): a proxy on this host may be in front, and every caller
  through it would look like loopback. It is not refused, since browsers
  may as well reach the listener directly or through an SSH tunnel;
  `admin.not_proxied = true` says so and silences it. The NixOS module
  warns the same way. The `admin` recipe in `defaults.ucl` now puts a
  proxy on the same host in front of a loopback listener with
  `trusted_proxies = "127.0.0.1"`.
- Confirming it's you with a sign-in provider asks it to sign the account
  in again (A-15): the flow sends `prompt=login` and `max_age=0`, and an
  ID token whose `auth_time` is from before the confirmation began
  (60 s allowed for clock skew) confirms nothing (`sso=failed`). Signing
  in and linking ask neither.
- The web UI names a sign-in provider in what its callback said
  (`?sso=…&provider=…` on the login, device and My profile pages) only
  if the server has a provider by that name (A-16); any other name is
  "the sign-in provider". The query is anyone's to write in a link, so
  it could put words of their choosing on the login page.
- A web UI (admin API) session ends after an hour unused (A-18). Each
  use renews it, written at most once a minute as a client's is, and it
  still ends 12 hours after its sign-in however much it is used. Until
  now it lasted the full 12 hours whether used or not.
- The NixOS module reads `admin.listen` as the server does (third review
  G-12): every spelling of `::1` (`[0:0:0:0:0:0:0:1]:7421`) is loopback
  for the unnamed-proxy assertion, and every spelling of `::` is every
  interface for its warning. A name (`localhost:7421`) or a bracketed
  IPv4 address (`[127.0.0.1]:7421`), which the server refuses to parse,
  is now refused by the module too, naming `admin.listen`.
- The NixOS unit's `ExecStart` quotes the state directory (third review
  G-13), as the CLI wrapper does: a `stateDir` with a space was split
  into two arguments.
- `spoolframe-probe --check-limits --check-pool` in one run no longer
  fails `anonymous-pool` (third review G-16): the limits check's wrong
  passwords come from a key of its own, so the source they lock is not
  the run's key, from which the pool check then logs in.
- A device's playing track is no longer ended when it prepares the next
  (P2-03). When a start needs room on its device, a conversion used in
  the last 30 s (a segment, playlist or media read, or any request
  naming it) is playing and never ends. Of the others, the first to end
  is a killed app's, whose connection closed and that no new connection
  has used; then the least recently used, never-used first. With none to
  end, the device may hold a third conversion, and a fourth start is
  `Busy`. With no slot free, only the device's conversions not in use
  give way; with none, the start is `Busy` and the client tries again.
  Before, the iOS app's playing track failed as `PlaybackExpired` when
  the next was prepared. Earlier connections of the same app, killed
  without `EndPlayback`, had left conversions behind. With no slot free,
  every conversion of the device ended, the playing one with them.
- An app killed mid-track and opened again at once can play again
  (P2-03). Before, every start from the new connection was `Busy`: the
  killed app's conversions had been read in the last 30 s, so they
  counted as playing and held every slot. A killed app sends no close,
  and the server holds its connection until it idles out. A conversion
  is now a killed app's if its connection closed, or if a newer
  connection of its device is starting and has not used it since that
  connection opened. Such a conversion is never protected. All of them
  end at the new connection's first start that needs room or a slot. A
  reconnect that reads a playback on (a resume) keeps it.
- An ended playback's ffmpeg stops, and its slot is free, at once. Before,
  a read still waiting on it (a killed app's) kept both until the read
  gave up. A read in progress no longer counts as the client using the
  playback while it waits.
- A session that ends ends its playbacks at once (B-10): revoked, logged
  out, its user disabled, its device forgotten, its user's password
  changed, or too many wrong PINs. Their ffmpeg stops and their slot is
  free; Server › Playback lists them as "Signed out". A client still
  using one is told `Unauthenticated`. Before, closing the device's
  connection stopped its reads, but the playback and its encode lived on
  for the 30 s reconnect grace. That grace is now only for a device that
  drops off the network with its session still live.
- Removing a library ends its open playbacks at once (B-10), as does
  removing a Plex server or any other change that stops a library being
  served. Their ffmpeg stops; a client still using one is told
  `PlaybackExpired`, and starting it again is `NotFound`. Server ›
  Playback lists them as "Its library was removed". Each read's 30 s
  recheck now also asks whether the item is still served, beside the
  read, so a film Plex moves to a section not served here ends there; a
  Plex that cannot be reached ends nothing. Before, such a playback went
  on until it idled out, 5 minutes after its last read.
- TLS is aws-lc-rs, not ring: iroh (`tls-aws-lc-rs`) and the OTLP gRPC
  exporter (`tls-aws-lc`). The server and the probe install aws-lc-rs as
  the process's provider at start, so reqwest 0.12 (Plex, SSO, OTLP over
  HTTP) uses it too. ring stays linked in those two binaries as reqwest
  0.12's fallback. The client SDK and the Linux client link no ring.
  aws-lc-sys builds with the C compiler alone (its cc builder); no cmake.
- A paused playback lives 30 minutes without use, not 5. An Apple TV
  paused an HLS remux for more than 5 minutes; on unpause, every segment
  read was `PlaybackExpired`. A paused conversion keeps its ffmpeg for
  that time. The read-ahead throttle has stopped ffmpeg (SIGSTOP), so it
  uses no CPU, but it keeps its slot, its memory and its scratch files.
  The device's next start that needs the slot still ends it: a playback
  not read in the last 30 s is not protected.
- A paused client keeps its playback alive with `UpdatePlaybackProgress`
  at the paused position, once a minute. The report resets the idle
  limit. It does not count as playing, so it does not hold the slot
  against the device's next start. A report at the same position does
  not change the watch state. See PROTOCOL.md, "Paused playback and the
  idle limit".
- Each playback that the server ends is logged once at INFO, as
  `a playback ended`. The fields are `playback` (the debug id), `item`,
  `user`, `endpoint`, `plan`, `why` and `idle_secs`, plus `error` for a
  failed conversion. Before, an idle end was not logged, and the other
  ends were logged as counts without the playback. A client's own
  `StopPlayback` is not logged.
- The client SDK's `ManagedPlayback` resumes a playback the server ended, for
  every app. A pause longer than the server's idle limit, a server restart
  or the device being let go made the next read or control
  `PlaybackExpired`, and each app had to notice and start again: the Apple
  TV asked the dead handle 9 times and froze. On `PlaybackExpired` the SDK
  now starts the same item again with the same tracks and options, at the
  last known position (the reported progress, a seek, or the HLS segment
  asked for). It swaps the new handle in behind the same object and tries
  the operation once more. Direct reads, HLS playlists and segments,
  progress (also in the background), seeks, subtitle changes and `finish`
  go on with no error; the new playback is told the viewer's position. HLS
  is read through the new `ManagedPlayback::manifest`, `read_segment` and
  `read_subtitle_segment`. A progressive reader, or a segment read
  part-way, gets the new `SdkError::PlaybackResumed { at }`: build a new
  reader from `snapshot()` at `at`, or read the segment again from 0.
  Nothing is resumed after the app closed it, after a start refused for
  good (`SignInRequired`, `NotFound`, `CannotPlay`, `PlaybackStopped`,
  given again on every later call), for a plan that changed, or more than
  3 times in 5 minutes. Before, only a direct read was started again, at
  most once a call and with no bound.
- The server's public addresses (P6-02): a `network.wan` table, absent
  by default. Absent, nothing changes. Present, its parts add to the
  addresses a signed-in device is told (`ServerAddresses`), so clients
  save them as `advertised_addrs`:
  - `static`: public addresses with their port, told as written;
  - `mapped_port`: one address from a port forwarded on the router.
    `mode = "auto"` (the default) asks the router over UPnP, NAT-PMP or
    PCP, through iroh's port mapper, and renews the mapping; `"manual"`
    means the operator forwarded `port` (default `network.port`).
    `public_ip` is an address or `"lookup"` (the default), one HTTPS GET
    at start to `lookup_via` (`"wtfismyip"`, or `false` to never ask).
    `mapped_port = false` turns it off;
  - `host_ipv6 = true`: the host's stable global IPv6 addresses, never a
    temporary one.

  A private, loopback, link-local, CGNAT or unique local address is
  refused at load, the range named; so is `public_ip = "lookup"` with
  `lookup_via = false`. A refused mapping or a failed lookup is one log
  line and a status note, retried with backoff; startup never waits for
  either. Addresses found later are pushed to signed-in devices. The
  admin status (`serverStatus`, `spoolframe-server status`, the Server
  page) lists each public address with its source: static, mapped port,
  lookup or host IPv6. The NixOS module has `services.spoolframe.wan`.
- The web UI has Settings › Remote access (P6-02): what the server
  advertises now, each address with its source's badge, the router's
  answer, the IP lookup, then the `network.wan` form (the master switch,
  the mapped port, static addresses, host IPv6). A typed address in a
  private, loopback, link-local, CGNAT or ULA range is refused as typed,
  in the server's words. The setup wizard's Access step ends with
  "Reach this server from outside your home?": Not now (the default,
  no `network.wan`), Automatic (asks the router at once and shows its
  answer), Forwarded or Static. New admin calls `wanTryMapping`,
  `wanLookup` and `wanHostIpv6`, and the status's `wanMapping` and
  `wanLookup`, feed them. `network.wan` is one setting, set whole.
- `spoolframe-probe --check-wan <addr> --endpoint <id>` dials the server
  at one public address only and says whether it answered. Run it from
  another network: a server cannot see its own port forward.
- Changing any `network.*` setting needs a recent sign-in (finding 61),
  as `admin.*`, `auth.*`, `media.*` and `telemetry.*` do. `network.wan`,
  the announced addresses, the port and the relay say where signed-in
  devices connect, so an old or stolen admin session could send them
  elsewhere and learn their IP addresses. Settings › Remote access and
  the LAN discovery switch now ask "Confirm it's you" and save again.
- `admin.restart` works on a server started by hand (no supervisor): it
  stops as for SIGTERM (connections closed, playbacks and encodes ended,
  the database closed), then runs its own binary again in the same
  process, with the same PID, arguments, environment and standard
  streams. A pipe the log goes to, such as `| tee`, keeps receiving it.
  The binary is the one at the path it was started from, so a rebuild is
  picked up. A failed exec is logged, and the process exits non-zero.
  Under a supervisor (`SPOOLFRAME_SUPERVISED`) it still exits with 75.
  `Settings.canRestart` is always true now, and the new
  `Settings.restartMode` says which way: `supervisor` or `inPlace`. The
  "listening" log line has the PID. The admin listener waits up to five
  seconds for its port if it is still taken as it starts.
  `admin.restart` now needs a recent sign-in: every device connected
  drops, and a server started by hand runs whatever binary is at its path.
- The web UI restarts the server. While restart settings changed since
  the server started (`restartPending`), every Settings tab and the
  Server page show a banner: "N changes take effect after a restart",
  the settings by key, and "Restart now". The Server page also has a
  "Restart server" button for admins, shown whether or not anything is
  pending. Every restart button, the setting notes' "Restart now"
  included, first asks "Restart the server?" and says that connected
  devices drop for a few seconds. Then it asks "Confirm it's you" if the
  server wants a recent sign-in, and shows "Restarting…". It waits for
  the old server's socket to close and for the server to answer again,
  then loads the page again, which also loads a new web bundle. After a
  minute without an answer it says to check the log. The setting notes'
  "Restart now" no longer depends on `canRestart`.
- The SDK stops reconnecting on its own when dialling again cannot help.
  A server that refuses the SDK's `Hello`, or answers with another
  protocol revision, is the new `SdkError::UpdateRequired
  { server_protocol }`, where it was `Server`/`Protocol`; a server that
  answers with another server id (`ServerIdChanged`), as another key
  (`IdentityChanged`, `WrongServer`), signs the device out
  (`SignInRequired`) or is full (`ServerFull`) stops it too. The link
  goes `Disconnected`, and the new `StateWatch::stopped()` says why, so
  an app can show it in place of "Reconnecting…". `ConnectionState` is
  unchanged. Every other failure is dialled again after 250 ms, doubling
  up to 5 minutes (was 10 s), each wait moved by up to 20% either way.
  Before, an app kept a server that refused it dialled every 10 s for as
  long as it ran.
- A refused `Hello` is logged: one INFO line on `spoolframe::refused`,
  `kind=hello_refused`, message "hello refused", with the device's short
  endpoint id (`source`), its name if someone signed in from it
  (`device`, from the devices table), the protocol revision it sent
  (`client_protocol`), its `client` name and version, the server's
  `server_protocol` and `server_version`, and the `reason`
  ("unsupported protocol revision", or "malformed: …" for a `Hello`
  that does not decode or a first frame that cannot be read). At most
  one line per device an hour, then a count of those left out; past
  10,000 devices, new ones share one line. Before, an app of another
  revision left only its connects and disconnects in the log.
- The server's connection log is quieter. "client connected" is DEBUG:
  every connection starts anonymous. "client disconnected" is INFO only
  when the connection was signed in at some point (a sign-in on its
  device while it was open, or a session used on it; the new
  `signed_in` field says which), or when it did not end with the app
  closing it with code 0: an error code, a timeout, a reset, or the
  server closing it (signed out, shutdown). An app that dials, says
  `Hello` and hangs up without signing in is DEBUG at both ends, even
  when its device has a session (`known=true`). Refusing a connection
  as the server is full stays INFO.
- Fixed: once the disk filled, the server's database stayed "locked"
  after space came back, and every write failed until a restart. A
  COMMIT that cannot write to a full disk makes SQLite roll the
  transaction back by itself; sqlx's own ROLLBACK then failed, it kept
  counting that connection inside a transaction, and its next
  transactions on it became savepoints inside a real transaction that
  never ended and kept the write lock (and whose writes were never
  saved). A connection given back to the pool while sqlx still counts it
  inside a transaction is now closed, and the pool opens a new one. A
  full disk is also logged as one ERROR, "the disk is full: database
  writes fail until space is freed", at most once a minute.
- Changed: text subtitles are never burned in. One the client shows in
  no text format the output can carry is left out of the plan, with a
  reason such as "subtitle 1: the client shows no text subtitles; not
  shown", and the video is not encoded for it. Picture subtitles are
  burned in only when they are not read as text and the client cannot
  draw them. `bitmap: "burn_in"` (and "Burn in" in "Plan for…") now asks
  for pictures: a client that can draw them draws them. The wire is
  unchanged (protocol 7).
- Transcodes decode on the GPU. A VA-API or software video encode decodes
  its source with VA-API where detection found a decoder for its codec
  (not 10-bit H.264 or anything but 4:2:0): the frames come back to
  memory for tone mapping, burn-in and libx264, or, for a VA-API encode
  that only scales or changes the codec, stay on the GPU and are scaled
  with `scale_vaapi`. A run whose GPU decode fails before its first
  output runs again in the same job decoding in software, and the file
  decodes in software until the server restarts; one that fails later
  fails, and the playback's next segment or seek goes on in software.
  Measured for 60 s of output, a VA-API encode of a 1080p source went
  from 10.4 to 0.5 s of CPU time (10 Mbit/s) and from 43.5 to 0.9 s
  (96 Mbit/s); a 4K one scaled to 1080p from 36 to 1.9 s and from 176 to
  3.9 s; libx264 saved 3 to 57%.
- A conversion all on the GPU (decoded, scaled and encoded there, nothing
  on the CPU) weighs 0.25 in the encode budget, as an audio-only encode
  does, and counts against `transcode.max_gpu_jobs`. A GPU encode that
  decodes or filters on the CPU still weighs 0.5. The metrics' `kind`
  label gains `gpu_only`, and the playback page shows "video all on the
  GPU".
- `transcode.gpu_filters` (live, off by default; Settings › Playback,
  "GPU filters"): a VA-API encode that decodes on the GPU also tone maps
  HDR (`tonemap_vaapi`) and burns in picture subtitles (`overlay_vaapi`,
  the pictures uploaded) there, staying on the GPU throughout. Detection
  tries each filter with a one-second run, as it does the encoders, and
  `spoolframe status`, the web UI and the encoders' log line say which
  this GPU has; Mesa's VA-API (AMD) has neither. A filter the driver
  lacks, and text burn-in (libass), run on the CPU for that conversion,
  logged once. A run whose GPU filters fail before its first output runs
  again on the CPU, and the file stays on the CPU until a restart, as a
  failed GPU decode does.
- Invites (P6-01): an admin makes one in the web UI (Users and devices ›
  Invites) or with `spoolframe-server invite create`, and whoever has its
  link finds the server from anywhere and makes their own account. The
  link is one string, `spoolframe://invite?server=&name=&addr=…&relay=…
  &exp=&role=&cap=`, shown as a QR code: the server's key, its told and
  public addresses, its relays, and the code. The code is 12 characters
  (about 59 bits), shown once: the server keeps its BLAKE3 hash. An
  invite makes 1 to 100 accounts (1 by default) with the role it names
  (consumer by default) for an hour to 30 days (7 by default), and is
  revoked from its list. `portable-account` and `federation` invites are
  refused until P7 and P8. The server's link without a code (Copy link,
  Show QR) only finds and saves the server.
- Wire revision 8 (`PROTOCOL_VERSION` 8): the pre-auth `RedeemInvite {
  code, username, display_name, password }`, answered `LoggedIn` with a
  session bound to the device, and the errors `InviteInvalid`,
  `InviteExpired`, `InviteExhausted` and `UsernameTaken`. It draws on the
  strangers' sign-in budget, a wrong or revoked code counts as a guess
  before it is checked, refusals are not kept as operations and are
  logged as refused sign-ins, and the last use goes to exactly one of two
  redemptions. Admin calls `inviteCreate` and `inviteRevoke` (recent
  sign-in), `inviteList` and `inviteLink`; the error code
  `NO_SUCH_INVITE`.
- The SDK takes invite links: `read_invite` (what it says, nothing
  sent), `connect_invite` (who answers), `save_invite_server` (pin the
  key it names, verified, with the server id it answers with) and
  `redeem_invite` (the account, the server saved, a session). Its hints
  join the known addresses as told ones; `SdkError` gains `NotAnInvite`,
  `InviteInvalid`, `InviteExpired`, `InviteExhausted` and
  `UsernameTaken`.
- Relays (P6-03): `network.relays` lists the relays the server may take
  its home relay from, `default` (n0's public relays) and relay URLs,
  comma-separated; empty, as by default, is relays off. The old
  `network.relay` is refused at load, pointing to it. The log names the
  home relay, devices are told the list with it first (in
  `ServerAddresses` and invite links), and
  `spoolframe_connection_paths{path="direct"|"relay"}` counts the open
  app connections by the way they go.
- The SDK reaches a server through the relays it told, when it cannot be
  dialled directly: `ClientOptions::relays`, on by default. The device
  has no relay of its own and contacts none until it dials through one;
  off, it has no relay transport at all.
- Media over the Internet (P6-06): the SDK measures the link to each
  server from its direct reads, all of them together, as they arrive
  (`Session::link_rate`), and a playback is planned for 75% of it as
  well as for the device's own cap. Wire revision 9: `StartPlayback`
  carries `link_bitrate`, and `LimitPlayback` plans a live playback
  again for a link found slow. A direct play that stalls for 3 s on a
  link too slow for the file is switched to a conversion where the
  viewer is; the player makes a new reader on `PlaybackRestarted`.
- The SDK lets the server send 8 MiB on a stream before reading it, a
  whole direct read, so a long round trip no longer caps a read at about
  33 Mbit/s; `reader::Tuning` sets the reads in flight and the
  read-ahead.
- A quality choice per playback (P6-06, wire revision 10): Auto (for
  the link), a bitrate, or Original (the file, whatever the link), at
  the start (`PlaybackOptions::quality`) and while playing
  (`change_quality`). Only Auto is switched on a stall. A capped encode
  is also made smaller: 1080p from 4.5 Mbit/s of H.264, 720p from 2.2,
  and so on, rather than a starved 2160p.
- Adaptive HLS for Auto quality (PX-21, wire revision 11): a playback
  over HLS that encodes its video is a ladder of up to four encodes,
  from the app's own cap down to 1 Mbit/s, each at the height its rate
  carries, and the player moves between them as its link changes. One
  encode runs at a time: a read of another rung moves it there, and the
  rung it left keeps what it wrote. The player starts on the rung the
  measured link chose. `MediaRead` and `GetManifest` name the rung.
- pkarr (P6-05, wire revision 12): `network.pkarr = "n0"` or a pkarr
  relay's URL publishes where the server is, signed with its key: its
  relays and public addresses, never a LAN one. Devices are told where
  (in `ServerAddresses` and invite links) and look the server up there
  by its key when nothing they know reaches it, as after an IP change.
- A relay of your own (P6-04): `spoolframe-server relay run --config`
  runs an iroh relay that lets through only whom you allow, by tier:
  owner (the server and its users' devices, which it asks the main server
  about), friends (none until federation) and everyone else, each allowed
  or denied. TLS from files, from Let's Encrypt (TLS-ALPN-01, or its
  staging, or another ACME directory), or at a proxy in front. The main
  server answers the relays `network.own_relays` names. NixOS:
  `services.spoolframe-relay`, and the server module's `relays`, `pkarr`
  and `ownRelays`.
- The settings that were comma-separated strings are UCL lists and
  tables now: `network.relays`, `network.own_relays`,
  `admin.trusted_proxies` and `admin.metrics_from` are lists, as
  `relays = ["default"];`; `transcode.hardware` is `"auto"`, `"none"`
  or a list of families in order, as `["nvenc", "vaapi"]`; and
  `telemetry.otlp.headers` is a table of name to value, as
  `headers { authorization = "Bearer …"; }`. A later layer replaces the
  table whole. The old comma string does not load: the error names the
  setting and shows the new form, and never echoes the headers' string.
- `network.ipv6`, on by default: off, the server listens on IPv4 only,
  so no device reaches it over IPv6, directly or by hole punching. It
  applies at the next start. Settings › Remote access has a "Listen on
  IPv6" switch for it, and the NixOS module `ipv6`.
- `network.wan.host_ipv6` is gone, with the admin API's `wanHostIpv6`,
  the "Host IPv6" address source and the NixOS module's
  `wan.hostIpv6`. It added nothing: iroh tells devices every global
  IPv6 address on the host's interfaces itself, and offers them when it
  punches holes. Turning it off did not keep the server off IPv6
  either. Set in the config file it is refused at load, pointing to
  `network.ipv6`; saved by the web UI in the runtime layer it is
  dropped, with a warning in the log.
- P6-07, the review of remote access, and its fixes:
  - A relay of your own holds at most 2 connections on the main server's
    relay-access ALPN, and keeps at most 10,000 answers.
  - The relay warns at start, as does its NixOS module, when `proxy`
    mode's plain HTTP is not on loopback and when `access.everyone` is
    `"allow"`. The module gains `resources.memoryMax` (1G) and
    `resources.tasksMax` (512).
  - The server warns at start when `network.own_relays` is set and
    `network.relays` is empty.
  - The SDK keeps from a server's `server_addresses` only `http(s)`
    relay and lookup URLs: at most 32 relays, and at most 8 pkarr relays
    looked up at in all. Invite hints are kept newest first, 32 at most.
  - An invite link longer than 4 KiB is not read, and its name is cut
    to 128 characters.
  - A redemption refused for a taken username or an unacceptable
    password is logged as a refused sign-in.
  - "client disconnected" names the device's key and the users signed in
    on the connection, in place of an `auth=Anonymous` that was always
    so.
  - `spoolframe-probe --check-limits` also sends wrong invite codes until
    they are `RateLimited`.
- `nix build .#docker`: the server as an OCI image
  (`ghcr.io/spoolframe/spoolframe-server`), ffmpeg and tesseract included,
  running as uid 1000 with its state in a volume.
