# Spoolframe client protocol

This is the wire protocol between Spoolframe apps and a Spoolframe
server, and the protocols beside it: pairing a portable user's device,
and a server's own relay asking the server who may relay. The design
behind it is in [ARCHITECTURE.md](ARCHITECTURE.md); `§N` below cites its
sections.

The types are in `spoolframe-protocol` (MIT OR Apache-2.0): the
envelope, requests, replies, events and codec there, and the payloads
they carry in `spoolframe-protocol-types`, which `spoolframe-protocol`
re-exports at the same paths. Shared models are in `spoolframe-types`. `spoolframe-client-sdk` is the supported
client and handles most of what follows; the SDK notes in each section
say what it does for an app.

**Current revision: 1.** The client ALPN is `spoolframe/client/1`, and
`PROTOCOL_VERSION` (in `spoolframe_protocol::messages`) names the
revision inside it. 0.16.0 reset it to 1, a clean break: the revisions
2 to 15 of the releases before it are refused, and an app needs SDK 0.16
or later. Until the protocol is declared stable, a breaking change
raises the revision and keeps the ALPN, so the server and the SDK must
be updated together. The changes per revision are in
[CHANGELOG.md](CHANGELOG.md).

## Contents

- [Basics](#basics): ALPNs, encoding, required fields
- [Connections and streams](#connections-and-streams): stream kinds,
  RPC framing, traces, limits, events
- [Mutation replay](#mutation-replay)
- [The server id](#the-server-id), [server addresses](#server-addresses)
  and [finding a server](#finding-a-server): the LAN, an invite,
  [a web address](#adding-a-server-by-its-address) or
  [a domain](#adding-a-server-by-a-domain-dns)
- Signing in: [pre-auth requests](#pre-auth-requests),
  [confirming it is you](#confirming-it-is-you),
  [a new password after a reset](#choosing-a-new-password-after-a-reset),
  [app passkeys](#app-passkeys-a-relying-party-per-server),
  [device sign-in](#where-a-device-asked-from),
  [signing in with a phone](#signing-in-with-a-phone),
  [trusted devices](#trusted-devices)
- [Invites](#invites) and [relay access](#relay-access)
- Playback: [profiles and progress](#profiles-and-progress),
  [playback revisions](#playback-revisions),
  [changing tracks mid-play](#changing-tracks-mid-play),
  [resource streams](#resource-streams), [quality](#quality-and-adaptive-hls),
  [output codecs and HDR](#output-codecs-and-hdr),
  [codec strings](#codec-strings),
  [the WAN uplink budget](#the-wan-uplink-budget),
  [picture subtitles](#picture-subtitles),
  [idle playbacks](#paused-playback-and-the-idle-limit)
- Watch state: [marking watched](#marking-watched),
  [watch events](#watch-events),
  [Home rows and "Remove"](#home-rows-and-remove),
  [removing a show from Next up](#removing-a-show-from-next-up),
  [the next episode](#the-next-episode),
  [when an item was last viewed](#when-an-item-was-last-viewed),
  [play history](#play-history)
- [Leaving a server](#leaving-a-server)
- [Features](#features), [playlists](#playlists),
  [sharing by name](#sharing-by-name), [Liked and All](#liked-and-all),
  [playlist covers](#playlist-covers) and
  [up next in a playlist](#up-next-in-a-playlist)
- [Sorting and filtering a library](#sorting-and-filtering-a-library)
- [What changed in Plex](#what-changed-in-plex): the change event and
  [flushing what the server kept](#flushing-what-the-server-kept)
- [Meta libraries](#meta-libraries): sources, scope, offline sources
  and [show types](#show-types)
- [Search groups](#search-groups)
- Subtitles: [sync and offset](#subtitle-sync-and-offset),
  [from OpenSubtitles and SubDL](#subtitles-from-opensubtitles-and-subdl)
- [Downloads](#downloads) and [download add-ons](#download-add-ons)
- [Sending diagnostics](#sending-diagnostics)
- [Portable identities](#portable-identities)
- [Faces in backdrops](#faces-in-backdrops) (experimental)
- [Federation](#federation) (experimental):
  [sharing libraries](#sharing-libraries),
  [paired servers in an app](#paired-servers-in-an-app),
  [progress](#progress-on-a-paired-servers-item),
  [one result per title](#one-result-per-title),
  [delegated authentication](#delegated-authentication),
  [playing](#playing-a-paired-servers-item),
  [downloading](#downloading-a-paired-servers-item) and
  [subtitles](#subtitles-for-a-paired-servers-item) for a paired
  server's item

## Basics

### ALPNs

| ALPN | Between | Where |
|---|---|---|
| `spoolframe/client/1` | an app and a server | most of this document |
| `spoolframe/pair/1` | a phone and a device, no server | "Pairing" |
| `spoolframe/signin/1` | a phone and a TV, no server | "Signing in with a phone" |
| `spoolframe/relay-access/1` | a server's own relay and that server | "Relay access" |
| `spoolframe/federation/1` | server and server | "Federation"; experimental, refused with `close::UNSUPPORTED_PROTOCOL` while a server's `experimental.federation` is off |

### Encoding

Every message is CBOR. Enums are internally tagged by `type`, in
snake_case: `{"type": "ping"}`, `{"type": "item", "id": "plex:movie:1"}`.
Examples in this document are written as JSON for reading; byte strings
are CBOR byte strings unless a field says it is hex.

- A peer ignores fields it does not know.
- An error, event or enum value a peer does not know decodes as
  `Unknown` (or the value the type names for it), so a newer peer can
  add them.
- A request type the server does not know is answered
  `Error::Unsupported`.

### Every field is sent

A message carries every field its type has. A field with no value is
sent as `null`, never left out. The decoders refuse a message that
leaves out a field marked required (`spoolframe_types::required`):
`Malformed` from the server, a decode error in the SDK. Do not rely on
a decoder accepting a missing field: some older `Option` fields are
still read as `null` when absent, but senders must not leave them out.

The admin API (JSON-RPC) follows the same rule, except for an error
object's `data`, which JSON-RPC 2.0 lets an error leave out.

Revision 1 has no fields left lenient for older peers: the reset ended
them. A few fields may still be left out, each for a reason of its own:

| Field | Read as, when left out | Why |
|---|---|---|
| `ClientCapabilities.hardware_video` | `null` | "does not say" is its meaning |
| `ClientCapabilities.video_codecs`, `DisplayCapabilities.video_codecs` | `null` | as `hardware_video` |
| `display` on `PlaybackPlan`, `StartPlayback`, `ChangeSubtitle`, `ChangeAudio`, `ChangeQuality` | `null` | `null` keeps `Hello`'s |
| `Hello.language` | `null` | as `hardware_video`; an older client says nothing |
| `source_codec` on a `direct` or `converted` plan | `null` | for a client's log |
| `year`, `air_date` on an item; `release_date` on a movie; `last_aired` on a show; `bit_rate` on a file and its video | `null` | the SDK keeps items with a download, and reads back what it kept before |
| `cast` on a movie, show and episode | `[]` | as `year` |
| `last_viewed_at`, `play_count`, `last_played_at` on a playback state; `timing`, `download` on a subtitle track | `null`, 0 | as `year`; a server sends them always |
| `root`, `genesis` on a device credential and a `root` tie proof; `signer`, `roots_added`, `roots_removed` on an identity state | absent | stored as JSON by servers and devices; left out when empty |
| `expected_size` on a download, `cause` on a failed one | `null`, `other` | the SDK keeps them with a download |
| `wan` on `PlaybackStarted`, `PlaybackChanged` | `null` | an older server has no such field; a newer one always sends it |
| `seen_path` on `PlaybackStarted`, `PlaybackChanged`; `addr`, `relay` on it | `null` | as `wan`; an address or relay only where the path has one |
| `bitmap_in_effect` on `TrackPreferencesInfo` | `null` | a server before 0.20 has no such field; a newer one always sends it |
| `onward_share` on `StartPlayback`, `ChangeSubtitle`, `ChangeAudio`, `ChangeQuality` | `null` | sent only by a server playing on to its own device ([proxy mode](#proxy-mode)) |
| `already_granted` on `LoggedIn` | `false` | sent only when true ([portable-account invites](#portable-account-invites)) |
| `merge` on an item, and each of its fields ([merging libraries](#merging-libraries)) | `{}`; `null`, `[]` | left out when the catalog has none; an older server has no such field |
| the experimental features' fields (`federation`'s `unavailable`, `servers`, a library's `server`, `copies`; `smart-crop`'s `faces` on an artwork reply) | none | left out for a client without the feature |
| `trace` on `RpcRequest` and on a `media` resource request ([traces](#traces)) | none | telemetry only; an older peer has no such field |

## Connections and streams

### Stream kinds

The first byte of each QUIC stream says what it is
(`spoolframe_protocol::streams`):

| Direction | Byte | Stream |
|---|---|---|
| bidirectional, client opens | `1` | RPC: one request, one reply |
| bidirectional, client opens | `2` | resource: one request, a header, a raw body |
| unidirectional, server opens | `1` | events, for the life of the connection, opened after `Hello` |

A stream with an unknown first byte is reset with
`reset::UNKNOWN_STREAM_KIND` (1).

The first request on a connection is `Hello`. Its `protocol_version`
must equal the server's `PROTOCOL_VERSION`; otherwise the reply is
`Unsupported`, and the connection has not said `Hello`. Its `request`
text says which side is older:

| `Hello` says | `request` |
|---|---|
| 2 to 15: an app from before the reset (SDK 0.15 or older) | `client protocol 15; this server speaks 1: this server needs a newer app` |
| 16 or higher: an app newer than the server | `client protocol 16; this server speaks 1: update the server` |

The `Hello` need not decode as this revision's: one whose
`protocol_version` can be read, and is another, is refused this way,
not as `Malformed`. Every SDK, the ones before the reset included, reads
this `Unsupported` as `SdkError::UpdateRequired { server_protocol: None
}`: show "Update the app" (or the server), and stop dialling. The reply is
`ServerInfo`: the server's name, `endpoint_id`, `server_id`,
`protocol_version`, `server_version`, `auth_methods` and `web_url`.
The server keeps at most 128 characters (`MAX_HELLO_TEXT`) of each of
`Hello`'s strings.

`Hello.language`, optional, is the device's language as BCP 47 (`en-US`).
It chooses nothing by itself: a viewer with nothing saved gets the file's
default audio, and forced subtitles in that track's language, on any
device. It is what the `device` language in track preferences stands for
(below). Only its primary subtag counts (`en`, which matches a track's
`eng`); `und`, `mul`, `mis`, `zxx`, a private tag and anything else that
names no language count as saying nothing. In the SDK it is
`ClientOptions.language`, and `DeviceSpec.language` over FFI.

### RPC framing

An RPC stream starts with byte `1`. The request is one length-prefixed
CBOR `RpcRequest` (a big-endian `u32` length, then the CBOR), at most
1 MiB. It wraps the `RequestEnvelope` (session and request), an optional
`Operation` (see "Mutation replay"), and an optional expected playback
revision.

The reply is a CBOR `RpcResponse`. The stream carries its total length
as a big-endian `u64`, then chunks, each with a big-endian `u32` length.
Each chunk is at most 1 MiB (`codec::MAX_FRAME`); the whole reply is at
most 64 MiB (`codec::MAX_REPLY`). Empty chunks, oversized lengths and
truncated replies fail. The server stops serializing at the limit,
before anything is sent. Each reply names the server process and its
clock (`ServerInstance { id, time_ms }`).

The SDK assembles the reply and returns its own result types. Catalog
collections come back whole; there is no paging cursor beyond the
`offset` and `limit` that `Items` and `PersonItems` take.

### Traces

An `RpcRequest` and a `media` resource request may carry `trace`: the
app's span the request is part of, as a W3C `traceparent`
(`00-<32 hex trace id>-<16 hex span id>-<2 hex flags>`, lowercase). The
server's span of the request (`client request`, `segment read`) is then
a child of that span, so one trace shows the app and the server. It is
telemetry only: never an operation's identity, never authority.

- It is left out when there is none, never sent as `null`.
- A server that does not know the field ignores it, and a request
  without it is answered as before, so either side may be older. No
  feature names it.
- A value that is not a valid traceparent is ignored, and the request
  is answered; its span is a root of its own.
- The server records its span whatever the app's sampled flag says.

### Connection limits

A connection from an endpoint with no live session is a *stranger*. Its
limits come from the handshake: no unidirectional streams (the server
never accepts one), 4 concurrent bidirectional streams, 512 KiB of
unread data across them, and request frames of at most 64 KiB. A
connection from a device with a live session gets 100 streams and
16 MiB, at accept or as soon as a sign-in on it succeeds; frames may
then be 1 MiB.

Every stream must deliver its kind byte and first frame within 10 s
(`network.first_frame_timeout_secs`), or it is reset with
`reset::FIRST_FRAME_TIMEOUT` (2). The connection stays.

The server holds at most 64 stranger connections
(`network.max_stranger_connections`). One more is closed with
`close::BUSY` (2) and may try again later; a signed-in device is always
let in. When a device's last live session ends, the server delivers the
replies it is sending (for at most 2 s) and closes its connections with
`close::SIGNED_OUT` (3). Connections idle for 15 s are dropped; iroh
sends a keep-alive every 5 s.

A device runs one connection at a time. When a signed-in device's newer
connection says `Hello`, the server closes its older ones with
`close::REPLACED` (6) at once, rather than keeping them to their idle
timeout: iroh selects one path per device, and selects none on the newer
connection while an older lingers. Only a device's own connections, both
signed in here, are replaced: not a stranger's, and not a paired
server's play connections (several at once by design). A playback on
the older connection goes on on the newer, as after a drop. An older
connection is replaced only when its `Hello` named
`spoolframe:save-position`: no feature says that a client stops on
`REPLACED`, and that one came in the same SDK release (0.22) as the
stop. A client before it takes the close for a lost connection and
dials again, so two on one device key would close each other in a loop;
its older connections are kept to their idle timeout.

The SDK, on `SIGNED_OUT`, ends every session it keeps for the server,
answers a call in one with `SignInRequired`, and dials again only when a
call needs it, as a stranger. It reports `BUSY` as `ServerFull`. On
`REPLACED` it does not dial again: an older connection's close leaves
the current one as it is, and the current one's means the device's key
connected from elsewhere since, which the link reports, stopped, as
`ConnectionReplaced`.

### Events

The server pushes `Event`s on the events stream, without being asked:

| Event | Meaning |
|---|---|
| `shutting_down` | The server is stopping; the connection will close. |
| `server_addresses { addrs, relays, lookup }` | Where the server can be reached. See "Server addresses". |
| `playback_share { handle, max_bitrate }` | A playback's share of the WAN uplink moved. See "The WAN uplink budget". |
| `playback_ended { handle, error }` | Experimental (`federation`): a paired server's item's playback ended other than by the client's stop; `error` is what its next use is told. See "Proxy mode". |
| `profile_removed { user }` | Sent only to a connection where the `spoolframe:october-2026` feature is on (both sides named it): local user `user` (a user id, as `WhoAmI` names it) is gone from this device. See "Profile events". |
| `pin_changed { user, required }` | Sent only to a connection where the `spoolframe:october-2026` feature is on (both sides named it): local user `user`'s PIN was set, changed or removed. See "Profile events". |
| `watch_changed { items }` | Sent only to a connection where the `spoolframe:october-2026` feature is on (both sides named it): the user's watch state of `items` changed on another of their connections. See "Watch events". |

An event a client does not know decodes as `Unknown`; ignore it.

### Profile events

A server tells a user's devices when their profile changes elsewhere.
Each event goes to the connections that act as the user (that made a
request in one of their sessions), and is sent only to a connection
where the `spoolframe:october-2026` feature is on (both sides named
it).

- `profile_removed { user }`: an admin disabled or deleted the user
  (`admin.userDisable`, `admin.userDelete`), or the user left the
  server on another device (`LeaveServer`). Each of their sessions has
  ended; the next request in one is `Unauthenticated`, and the server
  closes the connection with `close::SIGNED_OUT` once no session of any
  user is left on it. A device forgotten for the user (`ForgetDevice`,
  `me.forgetDevice`, `admin.userForgetDevice`) gets it alone: the
  user's other devices are told nothing.
- `pin_changed { user, required }`: the user set or changed their PIN
  (`SetPin`, `me.pinSet`; `required` is true), or removed it
  (`ClearPin`, `me.pinClear`), or an admin cleared it
  (`admin.userClearPin`; `required` is false). `required` is whether
  they have a PIN now. The PIN turned on or off for one device
  (`SetPinRequired`, `me.setPinRequired`, `admin.userSetPinRequired`)
  tells that device alone, `required` whether it asks for the PIN now. A device that had the profile unlocked locks it
  again where the PIN is asked for, and one that kept the PIN to check
  offline forgets it. The connection that made the change is not told.

The server's own lock of a connection does not change: these tell an
app to change what it shows. The SDK passes both on as
`Client::profile_events()`, with `SessionEnded` and
`PasswordChangeRequired`, which it learns from a call's answer.

## Mutation replay

A mutation carries an `Operation { id, instance, expires_at_ms }`: an
operation id, the server process id, and an expiry in the server's
clock, which only moves forward within a process. The SDK makes these
once per method call and reuses the exact request on its transport
retry. Reads need no operation and may be retried freely.

The server keys outcomes by the authenticated endpoint and the operation
id, and fingerprints the whole request, session and expected revision
included. Concurrent duplicates wait for the same execution.
Disconnecting, or cancelling the reply stream, does not cancel an
admitted mutation. Reusing an id with another request is
`OperationConflict`.

An operation lives at most 15 minutes (`rpc::OPERATION_WINDOW_MS`), and
its outcome is kept until then, but for a progress report
(`UpdatePlaybackProgress`, `UpdateWatchProgress`): that outcome is
replayed for 30 s after it is known, or until the operation expires if
that is sooner, and one that changed nothing (an error) is not kept. A
retry later than that runs again; a playback report is then
`StaleProgress`, its sequence having been used. The cache holds 4096 entries and 64 MiB of serialized outcomes. A pending
operation reserves what its kind of reply can take: 1 MiB for
`StartPlayback`, `ChangeSubtitle`, `ChangeAudio` and `SeekPlayback`, 64 KiB for passkey
ceremony options, 16 KiB for the rest; a finished one counts its
outcome's size. One endpoint, and one user, may hold at most an eighth
of the entries and bytes, and a user who already holds some may not take
the last eighth of the pool, which is kept for users who hold none.

The anonymous sign-in requests have pools of their own, 512 entries and
8 MiB each, with the same shares: one for `LoginPassword`,
`BeginPasskeySignIn` and `FinishPasskeySignIn`, and one for
`BeginDeviceSignIn`, `AwaitDeviceSignIn` and `ResumeProfile`. Their
outcomes are replayed for 30 s after they are known, or until the
operation expires if that is sooner. An outcome that changed nothing (an
error, or `DeviceSignInPending`) is not kept, and a retry runs again.

When a pool is full, new operations get `RateLimited`; unexpired ids are
never evicted to make room. One outcome is at most 1 MiB. An expired id
is `OperationExpired`; an id from an earlier server process is
`ServerRestarted`. Neither runs the operation again.

This is a bounded replay guarantee, not a durable transaction log. After
a crash the client may need to look at state to learn whether an
operation happened. Calling an SDK method again is a new operation, not
a replay.

Profile unlocks belong to the connection. Replaying an earlier
successful PIN operation cannot unlock a new connection or undo a later
profile switch; a locked connection gets `ProfileLocked` and must unlock
again.

## The server id

`ServerInfo.server_id` is the server's id: 80 random bits, written as
lowercase RFC 4648 base32 with no padding, so 16 characters of `a`-`z`
and `2`-`7`. It is a DNS label. `spoolframe_protocol::ServerId::parse`
checks one.

The server makes it at its first start and keeps it in its state
directory, in `server.id` (mode `0600`), beside `endpoint.key`. It is
not the endpoint id. A new key keeps the server id, and a new server id
does not change the key. `spoolframe-server id` prints both:

```text
endpoint id: 5f0c…
server id:   mzxw6ytbojtg633c
```

A `server.id` that is not a server id stops the server. It is never made
again while the file is there.

### SDK: the pin is the key and the server id

The SDK checks that `server_id` is a server id, or the connect is a
`Protocol` error. It pins the server id with the key at the first
connect (§19); a server saved without one takes the id at its next
connect. `ServerEntry.server_id` is `Option<String>`.

- Same key and same id: the connect succeeds. The name is saved,
  whatever it is.
- Same id, another key: `SdkError::IdentityChanged { saved, now }`, from
  `connect` and from `pin`. `Client::trust_new_identity(saved, now)`
  pins the new key with the same id. The server's app passkeys keep
  working, because they belong to the id, and the SDK makes their
  challenges with the new key from then on.
- Same key, another id: `SdkError::ServerIdChanged { endpoint_id, saved,
  now }`, from every request to that server. Nothing is saved and the
  pin does not change. A server never changes its id, so this is not
  accepted in place: `Client::forget` it and add it again if the user
  says it is theirs.
- Another key and another id: another server. No pin applies, whatever
  its name.

A pin with no id yet is still matched by name: another key heard on the
LAN under its name is an `IdentityChanged`. A pin with an id is not.

## Server addresses

The server tells a signed-in device where it can be reached, on the
events stream:

```json
{"type": "server_addresses",
 "addrs": ["192.168.1.10:4433", "[2001:db8::1]:4433"],
 "relays": [],
 "lookup": null}
```

- `addrs`: the addresses on the server endpoint's interfaces that
  `network.announce` lets it tell, with their port (LAN, public and VPN
  addresses; never loopback, link-local or unspecified), then the
  server's public addresses (`network.wan`): written in the config, or
  made of a port forwarded on the router and the network's public IP.
  `network.wan` takes only a public address: one that is private,
  loopback, link-local, CGNAT, unique local, multicast or reserved, or
  in a documentation (192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24,
  2001:db8::/32, 3fff::/20), protocol-assignment (192.0.0.0/24),
  benchmarking (198.18.0.0/15) or NAT64 (64:ff9b::/96, 64:ff9b:1::/48)
  range, is refused at load when
  written, and dropped when looked up or given by the router. Each is
  text, `192.168.1.10:4433` or `[2001:db8::1]:4433`, in CBOR as in JSON.
  The event does not say where each address came from; the admin status
  does.
- `relays`: the URL of each iroh relay the server may use
  (`network.relays`), its current home relay first. Empty while relays
  are off, as they are by default.
- `lookup`: the URL of the pkarr relay where the server publishes a
  record of where it is (`network.pkarr`), or `null`. The record, signed
  with the server's key, holds its relays and public addresses, never
  one that `network.wan` would refuse. A device looks the server up
  there by its key when nothing it knows reaches it. A record is a hint
  only: the connection still proves the key.

Each event is the whole list and replaces what the server told before:
an address it no longer tells is gone.

The server pushes it to a connection:

- right after a sign-in on it (`LoginPassword`, an approved
  `AwaitDeviceSignIn`, `FinishPasskeySignIn`, `ResumeProfile`), and to
  every other connection of the same device that said `Hello`;
- right after `Hello`, when the device already has a live session;
- to every signed-in connection, when the addresses change: iroh sees
  an interface come up or go down, the router maps the port, the IP
  lookup answers, or the host's IPv6 addresses change.

A connection with no live session is never told, because a stranger
must not learn the server's internal and VPN addresses; the addresses
are never in `Hello` for the same reason. A locked profile is told: the
addresses say nothing about the user.

Iroh announces addresses inside each connection too, but a client sees
only the paths that opened. A phone that never reached the server's VPN
address cannot learn it from iroh.

### SDK

The SDK applies each `server_addresses` event to the saved server.
Nothing in the API needs calling.

- The list replaces the *told* addresses saved before. A told address
  not in the new list is removed at once.
- A *reached* address stays while the list has it. Of the reached
  addresses the list leaves out, only one is kept: the server's address
  on the path of the device's last connection (a port forward the server
  was not told of). The rest are removed when the list comes, when a
  connection succeeds over another path, and when the servers file is
  read. The kept one is let go when a dial with it fails at the
  handshake: something else answers there.
- Until the server has told a list, every reached address is kept.
- A reached address ages out after 30 days without being reached.
- A new address is saved as told, with the time it was told, and becomes
  reached when a connection reaches it.
- At most 32 addresses are kept per server: the newest reached ones
  first, then told ones in the room left.
- The relays are saved with the server (`relays` in the servers file).
  The SDK's endpoint has relays off, so it only keeps them.

An event for a server that is not saved is ignored. A dial goes to
every saved address at once, told or reached, with those heard on the
LAN and given by the app, and the relays and lookup. Iroh settles the
handshake on the first answer, so an address where a server of another
key answers would fail the whole dial: that is why the SDK keeps only
what the server tells, and its last path.

`ServerEntry` shows the last event as it came, so an app can show the
server's advertised addresses apart from every dial hint in `addrs`:
`advertised_addrs` (in the server's order), `relays` and
`advertised_at` (to the second). They are empty and `None` until the
server tells this device.

## Finding a server

Before a device has saved a server, it learns the server's key, and
where to dial it, in one of these ways. Each is a hint: the QUIC
handshake proves the key, and the SDK pins it with the server id at the
first connect.

- **The LAN.** A server with `network.mdns` on (the default) publishes
  an mDNS record, `<endpoint id>._spoolframe._udp.local`
  (`spoolframe_protocol::lan`). Its user data is the client ALPN, `;`,
  and the server's name, cut to fit 245 bytes. A record without that
  ALPN is passed over. `Client::servers()` lists the servers heard
  beside the saved ones, and `Client::watch_servers()` tells each
  change.
- **An invite link**, with a code or without: [invites](#invites).
- **The server's web address**, typed: the
  [`.well-known/spoolframe` document](#adding-a-server-by-its-address).
- **A domain**, typed: its
  [`_spoolframe` TXT record](#adding-a-server-by-a-domain-dns)
  (RFC-003).
- **A phone that has it saved**:
  [signing in with a phone](#signing-in-with-a-phone), or a guest's
  [pairing](#pairing).

Once saved, a server tells a signed-in device its addresses (above).
With `network.pkarr`, it also publishes a signed record of where it is,
which a device looks up by the key when nothing it knows reaches it.

## Pre-auth requests

These are the only requests served without a session
(`Request::is_pre_auth`):

| Group | Requests |
|---|---|
| Handshake | `Hello`, `AuthMethods`, `Ping` |
| Password | `LoginPassword { username, password, remember }` |
| Device approval | `BeginDeviceSignIn { remember }`, `AwaitDeviceSignIn { request }` |
| App passkey | `BeginPasskeySignIn { username }`, `FinishPasskeySignIn { signed, remember }` |
| Trusted device | `TrustedProfiles`, `ResumeProfile { user_id }` |
| Invite | `RedeemInvite`, `BeginInvitePasskey`, `RedeemInviteWithPasskey` (`spoolframe:october-2026`), `RedeemPortableInvite`, `LookupInvite { code }` |
| Portable credential | `BeginPortableSignIn`, `FinishPortableSignIn` |
| Portable identity records | `IdentityRecord { user }`, `IdentityRecordByHandle { handle }` |
| Pairing through a server | `OfferPairing`, `FetchPairing`, `AnswerPairing`, `CollectPairing` |

Every sign-in answers `LoggedIn { session, remembered,
password_change_required }`. The session is bound to the endpoint that
signed in (§25). A device that is not signed in draws on a sign-in
budget all such devices share; past it the reply is `RateLimited`.

## Confirming it is you

Some requests need a session that proved its user within the last 10
minutes: `ApproveDeviceSignIn`, `BeginPasskeyRegistration`,
`RemovePasskey`, `SetPin` with no `proof` (a user's first PIN),
`SetPinRequired` with `required: false`, `SetDeviceTrust` except to stop
trusting this device, `ForgetDevice`, `TieBegin`, `TieFinish`, `Untie`,
`CreateInvite`, `RevokeInvite` and `LeaveServer`. An older session gets
`RecentSignInRequired`. The app asks its user to confirm, and sends the
request again. It does not sign out.

| Request | Reply |
|---|---|
| `{"type": "confirm_password", "password": "…"}` | `Confirmed` |
| `{"type": "begin_confirm_passkey"}` | `PasskeySignInBegun` |
| `{"type": "finish_confirm_passkey", …FinishPasskeySignIn fields}` | `Confirmed` |

Each needs a session. Each is a mutation, so it carries an operation id,
and the SDK never retries it on a new connection. `Confirmed` makes this
session count as signed in now; the user's other sessions do not change.
This is the same store change as the web UI's `me.confirmPassword` and
`me.confirmPasskey`.

The password is checked as `LoginPassword` checks it. A wrong password
is a failed sign-in for the user's username from this endpoint, counted
with logins and the web UI's confirmations. After five failures in 15
minutes the reply is `RateLimited`, also for the right password and for
a login. A user with no password gets `NoPassword`, and nothing is
counted.

`BeginConfirmPasskey` lists only the session user's app passkeys for
this server's relying party, and sends a nonce (see "App passkey
challenges"). The challenge belongs to this session on this endpoint,
for 5 minutes, and is used once. A sign-in challenge, or another
session's, does not finish it. Another user's passkey is
`InvalidCredentials`. A failure counts as a failed passkey sign-in of
the passkey's user from this endpoint. A user with no app passkey gets
`NotFound`. When the user's passkey sign-ins are rate-limited, `Begin`
gets `RateLimited` before a challenge is made.

A PIN is not proof. A PIN guards switching profiles on a shared device,
and it is weaker than a sign-in. A locked session gets `ProfileLocked`
for all three requests: unlock with the PIN first, then confirm. A
confirmation does not unlock a profile. The lock belongs to the
connection; the confirmation belongs to the session.

## Choosing a new password after a reset

An admin may reset a user's password to a one-time one (the admin API's
`userResetPassword`, the web UI's Users page, or `spoolframe-server user
reset-password`). The server shows it to the admin once. It works for 7
days; after that only another reset helps. The reset ends the user's
sessions that rest on the old password: every session signed in with a
password, every session a device approval or a trusted device's resume
made from one, and every session from before the server recorded how
each was signed in. It forgets the devices trusted on the same rule.
Sessions signed in with a passkey, a sign-on provider or a portable
identity's credential stay, as do the passkeys, provider links and ties.

`login_password` with the one-time password answers `logged_in` with
`password_change_required: true` and `remembered: false`: the device is
not trusted, whatever the sign-in asked. That session may send only
`change_password`, `logout` and `who_am_i`. Everything else, resource
streams included, is `password_change_required`. The app shows "Choose a
new password" and sends `change_password { current_password,
new_password }` with the one-time password as `current_password`.

`change_password` checks `current_password` as `login_password` does: a
wrong one is `invalid_credentials` and counts towards the same limit. A
`new_password` that is too short, or the same as the current one, is
`invalid_input`. A user with no password gets `no_password`, and a
portable user `not_for_portable_users`. It ends every other session of
the user's, on the web and on devices, and the session that sent it may
do anything again. Any user may use it to change their own password,
after a reset or not.

A passkey or sign-on sign-in while a one-time password is pending is not
limited: only the password was reset.

## App passkeys: a relying party per server

Each server has its own app relying party (§23):

| | Value |
|---|---|
| RP ID | `<server id>.spoolframe.app` (`ServerId::rp_id`) |
| Origin | `https://<server id>.spoolframe.app` (`ServerId::origin`) |

With an RP per server, a security key offers each server only its own
passkeys. The server accepts only its own RP ID hash and its own origin,
for registration, sign-in and confirmation. `https://spoolframe.app` is
not its origin: WebAuthn wants the origin's host at or under the RP ID,
and `spoolframe.app` is above `<server id>.spoolframe.app`.

`PasskeyCreation` and `PasskeyRequest`, which the SDK gives the app,
carry `rp_id` and `origin`. The SDK makes them from the server id it
pinned with the key. The app gives `rp_id` to the platform's passkey
API, and `origin` where the platform takes one (webauthn-authenticator-rs
on Linux). `PasskeyRegistrationBegun.user_name` is `<username> @ <server
name>`, because the RP ID says nothing a person can read; `display_name`
is the user's display name, or the username.

The web UI's own relying party, the host of `admin.public_url`, is
separate.

### Passkeys made for `spoolframe.app`

Early app builds made passkeys for the shared RP ID `spoolframe.app`
(`LEGACY_APP_RP_ID`). The server keeps them, but they sign no one in: a
sign-in or confirmation with one is `InvalidCredentials`, and the log
says the passkey "was made for another host". `ListPasskeys` lists each
with `app: true` and `usable_here: false`. The web UI lists it with
`app: true` and `usable: false`, and says it is an old app passkey to add
again. The user removes it as any other passkey. The server logs each
one at start. They still count as a way to sign in for the last-method
rule, as web passkeys of another host do. `is_app_rp_id` tells an app
passkey's RP ID from a web one.

### App passkey challenges

The RP ID comes from the server id a server names in `ServerInfo`, and a
server can name another server's id. The platform writes only the origin
and the challenge into `clientDataJSON`. So the challenge names the
server by its key: otherwise a server could claim another server's id,
begin a ceremony there, hand that challenge to an app as its own, and
finish there with what the app signed.

`BeginPasskeySignIn` and `BeginConfirmPasskey` reply `PasskeySignInBegun
{ nonce, allow_credential_ids }`. `BeginPasskeyRegistration` replies
`PasskeyRegistrationBegun { nonce, user_id, user_name, display_name,
exclude_credential_ids }`. Each `nonce` is 32 random bytes. There is no
`challenge` field. The challenge is:

```text
SHA-256("spoolframe/app-passkey-challenge/1" || server endpoint id (32 bytes) || nonce)
```

`spoolframe_protocol::app_passkey_challenge` computes it. The server uses
its own endpoint id. The client uses the endpoint id it pinned and
dialled, never an id the server sends. A signature over another server's
challenge is `InvalidCredentials`.

`BeginPasskeySignIn` lists no credential ids, with or without
`username`: anyone can send it. App passkeys are discoverable, so the
platform finds them. With `username`, only that user's passkeys finish
the sign-in.

### The user handle

`FinishPasskeySignIn` (and `FinishConfirmPasskey`, which carries the same
fields) has `user_handle: Option<bytes>`. The key is always there:

| Value | Meaning |
|---|---|
| CBOR byte string, 1 or more bytes | The handle the authenticator keeps with the passkey. It must be the passkey's user's, or the reply is `InvalidCredentials`. |
| CBOR null | The platform gave no handle (webauthn-authenticator-rs, for a phone over caBLE). The passkey's credential id says whose it is. |
| Empty byte string | `InvalidInput`. It uses no challenge and does not count as a failed sign-in. |
| Key not there | The message does not decode. |

The SDK sends an app's empty handle as null.

## Where a device asked from

A device sign-in (`BeginDeviceSignIn`, approved on another device with
`LookupDeviceSignIn` and `ApproveDeviceSignIn`) shows the approver the
device's own name, which an attacker chooses: one can begin a sign-in,
send someone the approval link or code, and get a session when they
approve it (device-code phishing). So the approval also shows where the
device's `BeginDeviceSignIn` came from, which the attacker cannot
choose.

`DeviceSignInRequest.requested_from` is `null` if the server could not
tell, or a `DeviceAddress`:

| Field | Value |
|---|---|
| `address` | The IP address as text, `"192.168.86.20"`; an IPv4 address never in its IPv6-mapped form. |
| `network` | `"loopback"` (the server's own machine), `"local"` (private IPv4, link-local, CGNAT and VPNs' `100.64.0.0/10`, IPv6 unique-local, or any address in the network of one of the server's own interface addresses, by that interface's prefix length) or `"internet"` (any other: a public address). An unknown value decodes as `Unknown`. |

The server judges `network` as the web approval page judges
`fromInternet`, reading its interfaces at each lookup. A home with IPv6
gives its devices public addresses in the server's own /64, so those are
`local`; an interface with no netmask counts as a /64 for IPv6 and as
its one address for IPv4. Only the server's own networks count, never a
wider ISP block: another /64 of the same /56 is `internet`.

An app's approval screen shows the address ("The TV asked from
192.168.86.20."), and for `internet` or `Unknown` warns instead: the
device is not on this network, so approve only a device you can see; a
code someone sent you is theirs. The SDK re-exports `DeviceAddress` and
`AddressNetwork`; `Session::lookup_device_sign_in` returns the field.

## Signing in with a phone

A TV learns of a server on the LAN, or by an invite, a web address or
a domain ([finding a server](#finding-a-server)). Off the server's LAN,
each of those is typed with a remote. A phone that is signed in already
has what the TV needs. "Sign in with phone" puts one QR code on the TV;
the phone scans it, the person ticks which of the phone's servers to
sign the TV in to, and the TV saves each and signs in there as the
profile the phone signs in as.

The QR code is the pairing link ([Pairing](#pairing)), with the same
one-time code. The TV takes it on two ALPNs while it shows the code, and
neither after: `spoolframe/signin/1` and `spoolframe/pair/1`. A phone
signing it in uses the first; a guest's phone pairing its own identity
uses the second, as before. The code goes to whichever presents it
first, and an older phone still reads the link as a pairing link.

With guests off, a guest's `hello` on `spoolframe/pair/1` is answered
`refused` with `not_allowed` before its code is looked at, and the
connection ends. The TV makes no key, and the code stays unused for a
phone signing it in. Before 0.17.5 the TV did not take
`spoolframe/pair/1` with guests off, so the guest's handshake failed.

The link has `r` only when the TV's app asked for it ("Use relay") and
the TV has a home relay. The phone dials the TV's key at the `a`
addresses, and through the `r` relay only when the link names one,
whatever the phone's own relay setting.

### Frames

One bidirectional stream, each frame a client-protocol frame of at most
256 KiB, tagged by `type` (`spoolframe_protocol::phone_sign_in`):

| # | From | Frame | |
|---|---|---|---|
| 1 | phone | `{"type": "hello", "code": bytes(32), "name": "<phone's name>"}` | |
| 2 | TV | `{"type": "device", "name": "<name>", "platform": "tvos", "client_name": "<app>"}` | or `refused` |
| 3 | phone | `{"type": "offers", "offers": [{"server": {…}, "request": "<id>", "user_name": "<name>", "username": "<login>"}]}` | or `{"type": "declined"}` |
| 4 | TV | `{"type": "done", "results": [{"server": "<64 hex>", "outcome": {"type": "signed_in"}}]}` | |

- `name` in `hello` is what the phone calls itself, its device name
  ("Andrey's iPhone"), at most 32 characters, for the TV to show with the
  offers: "Andrey's iPhone wants to sign this TV in". Optional: a phone
  before it was added leaves it out. The phone's word, not proved.
- `refused` is `{"type": "refused", "reason": r}`, `r` one of
  `wrong_code`, `expired` and `failed`. The code is taken at `hello` as
  a pairing's is: used up whether it matches or not.
- `server` in an offer is a pairing's server card (`endpoint_id`,
  `server_id`, `name`, `addrs`, `relays`), at most 16 offers. The TV
  pins each as a pairing does: key and server id, not verified, a server
  saved already left as it was, one whose server id it has under another
  key left out.
- The TV holds the offers until the person at it says: it shows who
  signs it in (`user_name`) and to which servers. Nothing is saved or
  redeemed before. It waits 2 minutes for them; no answer is a no.
- Confirmed, the TV redeems each offer's `request` on its server with
  `AwaitDeviceSignIn`, all at once, and answers once all are done (at
  most a minute each). `results` follows the offers' order; an outcome is
  `{"type": "signed_in"}` or `{"type": "failed", "reason": "…", "kind":
  k}` (`reason` at most 200 characters). `k` says what kind of failure,
  for the phone to act on: `rate_limited` (too many sign-ins at once or
  waiting there), `recent_sign_in_required`, `session_ended` (the
  phone's session there has ended; since 0.18.0), `not_allowed` (a
  guest, or a role), `feature_off`, `unreachable`, `expired` (the grant ran out
  before the TV redeemed it) or `refused` (`reason` is the server's
  words). A TV before `kind` leaves it out, and a kind a phone does not
  know reads as `refused` with `reason`.
- Turned down, the TV saves no server, redeems nothing, and answers each
  `{"type": "declined"}`. The grants run out on their servers unused.
- Confirmed, the TV does not hang up after `done`: the phone may send
  further `offers` rounds, each answered by its own `done`, until the
  phone hangs up or sends `declined`, or sends nothing for 2 minutes.
  This retries a server the phone could not offer at first (it had to
  confirm it is them) or the TV could not redeem, with no new scan. The
  person at the TV confirmed this phone signing it in, so a later round
  is redeemed as it comes, not held again. A profile (server, and the
  offer's `username`: the account's login, which tells two accounts with
  one display name apart; a phone before it sends none, and the TV goes
  by `user_name`) offered again replaces its earlier result and takes no new
  place: at most 16 profiles in all rounds, and one past that is
  `failed`. The rounds belong to the confirmed sign-in, not to the code:
  the TV may stop showing it, or show a new code, while they go on. A TV before rounds hangs up after
  the first `done`, and the phone's retry then fails as a lost
  connection.
- The TV waits 2 minutes for frame 3 and 10 seconds for any other. The
  phone waits for `done` as long as the TV's person and its sign-ins
  may take: 2 minutes, a minute, and 10 seconds.
- Every frame enum, the outcome and the refusal have an unknown variant:
  a value a newer peer adds decodes as unknown, and ends the exchange as
  one out of turn does.

### The offer

With feature `spoolframe:phone-sign-in` on, the phone's session on each
ticked server sends:

```json
{"type": "offer_device_sign_in", "device": "<TV's endpoint id>", "device_name": "Living Room TV", "platform": "tvos", "remember": false}
```

and gets `{"type": "device_sign_in_offered", "request": "<id>",
"expires_in_ms": 300000}`. Its checks are `approve_device_sign_in`'s:

- a local account's session, a portable identity's tied to one
  included (`not_for_portable_users` for a guest's);
- signed in within 10 minutes (`recent_sign_in_required`): the app runs
  "Confirm it's you" on that session, then offers again;
- `device` is an endpoint id, and not the phone's own (`invalid_input`);
- at most 8 offers pending for one TV, whoever made them, 16 of one
  user's not yet redeemed (the most a phone hands a TV at once), and the
  server's pending sign-ins (`rate_limited`). Offers are counted apart
  from the TV's own codes: offers left unredeemed never keep a TV from
  beginning its own sign-in.

Each offer is its own sign-in; one refused stops none of the rest. The
offer is not retry-safe: a second is a second sign-in pending.

No session is made at offer time. The offer waits, in memory with the
device sign-ins, bound to `device` and with no code. Only that endpoint's
`AwaitDeviceSignIn` redeems it; any other is answered
`device_sign_in_expired`, as for an unknown request. The first wait
makes the session, as an approval of a code would: bound to the TV,
resting on how the phone's session signed in, and trusted for the user
if `remember`, the phone's choice. By design the approver decides
trust, as for an approved code: the TV never asks. It answers `logged_in`. The offering
session must still be live then: one signed out or revoked since leaves
the offer `device_sign_in_expired`, with nothing made. An offer not
redeemed within its 5 minutes ends with nothing made.

### SDK

TV side:

- `Client::start_phone_sign_in(name, relay)` gives a `PhoneSignIn`:
  `link()` for the QR code, `expires_in()`, `connected()` (a
  `PhoneConnected`: `SigningIn`, or `Guest(Connected)` with the
  fingerprint to show), `wait()` and `cancel()`. One code at a time,
  this or a pairing's (`PairingError::AlreadyPairing`). Dropped, the TV
  takes neither ALPN.
- `wait()` gives what the phone handed, held: `HeldPhoneSignIn::SignIn(
  HeldSignIn)` with `offers()` (each a `HeldOffer { server, user_name }`),
  or `::Guest(HeldPairing)` for a guest. Each has `confirm()` and
  `reject()`; dropped undecided it rejects. Each has `ended()` too,
  which resolves once the hold is over without the app's answer, with
  a `HoldEnd`: `PhoneLeft`, `TimedOut` (2 minutes) or `CodeEnded`
  (cancelled or dropped), so a confirm page can close itself; it never
  resolves once the app answered. `HeldSignIn::confirm()`
  gives `PairedSignIn { sessions, failed }`, as `sign_in_paired`
  does; each session is kept with `SignInMethod::Device`.
  Rejected, the code ends with `PairingError::Rejected`.

Phone side:

- `Client::scan_phone_sign_in(link)` gives a `SignInOffer`:
  `device_name()`, `platform()`, `client_name()`, `device()`.
- `SignInOffer::servers()` lists a `SignInChoice { server, profile }`
  for each server this phone has verified with its server id pinned,
  of a local account (not a guest's). `profile` is
  `ChoiceProfile::Session(session)` per live session where the server
  has the feature, then `ChoiceProfile::SessionEnded(SavedProfile)` per
  profile kept here whose session the server ended (it expired, was
  revoked, or an admin reset the password): the app says "Sign in to
  <server> again" without comparing against `saved_profiles`. One
  profile is one choice: a session the server answered for and that
  ended before the list was done (its token gone when the profiles are
  read, once every server has answered) is `SessionEnded`, and one
  forgotten here or signed in again since is not listed live. Ended profiles need no answer
  from the server, so one that does not answer still has them listed;
  one that has said it lacks the feature lists none. A guest's profile
  (a portable identity's own, kept under its id) is never listed.
  `session()`, `session_ended()`, `username()` and
  `display_name()` read either kind. Before 0.18.0 the choice was
  `{ session, server }` and a server whose session had ended was left
  out.
- `SignInOffer::offer(&choice, remember)` makes one sign-in
  (`On<PhoneSignIn>::offer_device_sign_in`), and `send()` hands the TV
  all made and gives a `SignInOfferResult` each. `approve(&chosen,
  remember)` does both: a server that refuses is
  `SignInOfferOutcome::NotOffered(failure)`, and with none offered
  nothing is sent and the TV keeps waiting. `decline()` tells the TV no.
  `takes_another_round()` says whether the TV still waits for a round
  from this phone (since 0.18.1): true before the first and after one
  that left a server not signed in, false once all signed in, after a
  decline on either side, after `finish()` (even called while a round
  was in flight: that round then tells the TV the phone is done), and
  once the TV has hung up. An `approve` of only servers the TV signed
  in to in an earlier round sends nothing and finishes, so it reads
  false after. An app shows "Try again" by it.
- A `SessionEnded` choice is not tried: `offer` is
  `SdkError::SignInRequired`, and `approve` gives it
  `NotOffered(SignInFailure::SessionEnded)`. A session that ends after
  `servers()` (the server answers `unauthenticated` to the offer) gives
  the same, not `Refused` with the error's text. An app that calls
  `offer` and `send` itself reads `offer`'s errors with
  `SignInFailure::of_offer` for the same answer; `SignInFailure::of`,
  which also reads a TV's errors, keeps `SignInRequired` a refusal.

The FFI has `SpoolClient.start_phone_sign_in(name, relay)` and
`SpoolClient.scan_phone_sign_in(link)`, giving `SpoolPhoneSignIn` and
`SpoolSignInOffer` (whose `servers()` are `SpoolSignInChoice`s:
`session()` is null and `session_ended()` true for one whose session
has ended; `SignInFailure.SESSION_ENDED` in its results).

## Trusted devices

A user can make a device trusted (§24, §40). A trusted device starts a
new session for that user without a full sign-in. It is a row in the
server's `trusted_endpoints` table, for one user and one Iroh endpoint.
The device's key is the proof. A PIN unlock never makes trust or renews
it.

### Making trust

| Request | Field |
|---|---|
| `LoginPassword` | `remember: bool` |
| `FinishPasskeySignIn` | `{signed: FinishPasskeySignIn, remember: bool}` |
| `BeginDeviceSignIn` | `{remember: bool}`: the device asks to be trusted |
| `LookupDeviceSignIn` | its reply, `DeviceSignInRequest`, has `remember: bool`: the device asked |
| `ApproveDeviceSignIn` | `remember: bool`: the approver's answer |
| `OfferDeviceSignIn` | `remember: bool`: the phone's choice; the TV does not ask |
| `SetDeviceTrust` | `{device: Option<String>, trusted, auto_login}` |

Clients send `remember: false` unless the user ticked "Remember this
device", and nothing ticks it by default.

After a device sign-in, the device is trusted only if it asked and the
approver's `remember` is `true`. An approver cannot trust a device that
did not ask.

`LoggedIn.remembered` is `true` when the device is trusted for the
session's user after the sign-in, so the device learns whether the
approver kept "Remember". The web UI's own sign-in never makes trust,
because a browser is not an Iroh endpoint.

`SetDeviceTrust` needs a session. `device` is an endpoint id from
`Devices`, or `null` for this device:

- Trust or auto-login can be turned on for this device only. For another
  device, the reply is `InvalidInput`; only the web UI trusts another
  device.
- Turning trust or auto-login on needs a recent sign-in.
- Auto-login needs trust, or the reply is `InvalidInput`.
- Trust can be turned off for any of the user's devices. This ends the
  user's sessions on that device, the caller's too if it is this device.
  For another device it needs a recent sign-in.
- A device that is not the user's gets `NotFound`.

### Resuming

These two requests are pre-auth:

| Request | Reply |
|---|---|
| `{"type": "trusted_profiles"}` | `TrustedProfiles { profiles }` |
| `{"type": "resume_profile", "user_id": "local:…"}` | `LoggedIn { session, remembered: true, … }` |

`TrustedProfiles` lists only the connecting endpoint's rows, each
`{user_id, username, display_name, pin_required, pin_digits,
auto_login}`. `pin_digits` is how many digits the PIN has, for a PIN
pad's boxes, when `pin_required`; `null` otherwise, for a PIN set before
the server kept its length (until it is set again), and absent from an
older server. It is a read, and the SDK may retry it.

`ResumeProfile` is a mutation, so it carries an operation id. It opens a
normal session, bound to this endpoint as a sign-in's is. A refusal is
`Unauthenticated`, the same for every reason: the device is not trusted
for the user, the trust lapsed or was removed, or the user is disabled.
If the device requires the user's PIN, the new session starts locked. A
resumed session is not a recent sign-in, because nobody proved who they
are: until the user confirms, each request in "Confirming it is you"
gets `RecentSignInRequired`.

The server never opens a session by itself. For auto-login, the client
calls `TrustedProfiles` at start and resumes the profile that has
`auto_login`.

### Auto-login and the PIN

At most one user per device has `auto_login`. Turning it on for one user
turns it off for the others on that device, and turns off the PIN
requirement for that user on that device. Turning the PIN requirement on
(`SetPinRequired`) turns auto-login off.

### What ends trust

Trust never lasts longer than what it would bypass:

- `Logout` on the device removes the device's trust for that user.
- When the user or an admin ends a session (`me.revokeSession`,
  `admin.userRevokeSession`), that device's trust goes too.
- `me.revokeOtherSessions` removes the trust of every other device.
- Ten wrong PINs in a row revoke the device's sessions and its trust.
- A password change, an admin's password reset, and disabling the user
  each remove all of the user's trust. Enabling the user again does not
  bring it back.
- Turning trust off ends the user's sessions on that device.
- Trust lapses after `auth.trust_idle_days` without use (default 180).
  A resume uses the trust, and so does any use of the user's session on
  that device; these writes happen at most once a minute. Lapsed trust
  is refused and removed.

A session expiring does not end trust. That is the purpose of trust.

### Deleting a device

| Request | Reply |
|---|---|
| `{"type": "forget_device", "device": "<endpoint id>"}` | `Done` |

`device` is an endpoint id from `Devices`, and it is required. The
server deletes the user's sessions on that device, live or revoked, and
the device's trust and PIN requirement for the user. The device leaves
`Devices`; if it signs in again, it is a new device.

- It needs a session, and a locked profile gets `ProfileLocked`.
- It is a mutation, so it carries an operation id and is not retried.
- It always needs a recent sign-in (`RecentSignInRequired`).
- This device gets `InvalidInput`. To leave this device, send `Logout`.
- A device that is not the user's gets `NotFound`.
- Other users' sessions, trust and PIN requirement on that device stay.
  The server closes the device's connection with `SIGNED_OUT` only when
  no user's session is left on it.

The web UI sends `me.forgetDevice(endpointId)`, and an admin sends
`admin.userForgetDevice(username, endpointId)`. Both always need a recent
sign-in (`RECENT_SIGN_IN_REQUIRED`). A device the user never signed in
on gets `NO_SUCH_DEVICE`.

`DeviceInfo` (from `ListDevices`) has `trusted` and `auto_login`.

### SDK

- `Client::sign_in(server, username, password, remember)`.
- `Client::finish_passkey_sign_in(server, signed, remember)`.
- `Client::begin_device_sign_in(server, remember)`. The returned
  `DeviceSignIn` has `remember`.
- `Client::trusted_profiles(server)` returns `Vec<TrustedProfile>`.
- `Client::resume_profile(server, user_id)` returns a `Session`. If the
  device is no longer trusted, it returns `SdkError::SignInRequired`.
- `Session::remembered()` returns `Option<bool>`: `Some` for a session
  that a sign-in or a resume made in this process.
- `Session::set_device_trust(device, trusted, auto_login)`. When it turns
  this device's trust off, the SDK also forgets this session. The
  profile stays in `saved_profiles`.
- `Session::approve_device_sign_in(code, remember)`.
- `Session::forget_device(device)` deletes another of the user's
  devices. For this device it returns `SdkError::InvalidInput`: use
  `Session::sign_out`.

## Invites

An invite finds a server from anywhere and, with a code, makes an
account there. It is one string, the link, shown as a QR code and pasted
as it is (`spoolframe_protocol::invite`):

```text
spoolframe://invite?server=3f9a…a0f1&name=Home%20Media&addr=203.0.113.24:41641&relay=https://relay.home-media.example&exp=1792003200&role=consumer&cap=QW7K-2MFP-XR4T
```

| Parameter | |
|---|---|
| `server` | The server's `EndpointId`, 64 hex digits. Required. |
| `name` | What the server calls itself. |
| `addr` | An address it may be reached at, `ip:port` or `[ipv6]:port`. Repeated, one per address. |
| `relay` | An `http(s)` URL of a relay it may be reached through. Repeated. |
| `lookup` | An `http(s)` URL of the pkarr relay the server publishes its record at. |
| `exp` | When the code stops working, in Unix seconds. A hint. |
| `role` | `consumer` or `admin`: the role the account gets. A hint. |
| `kind` | `portable-account`: the code grants a portable identity access rather than making an account. Absent, it makes an account. A hint. |
| `cap` | The code, 12 characters from `ABCDEFGHJKMNPQRSTVWXYZ23456789`, shown in groups of four. |

Sent as text, the same invite has an https form (PX-45), which messages
make tappable and the apps open as a universal link: the same parameters
after `https://spoolframe.app/i#` (`Invite::share_link`; `Invite::link`
is the `spoolframe://` form):

```text
https://spoolframe.app/i#server=3f9a…a0f1&name=Home%20Media&addr=203.0.113.24:41641&relay=https://relay.home-media.example&exp=1792003200&role=consumer&cap=QW7K-2MFP-XR4T
```

The invite is the fragment, which a browser never sends, so
spoolframe.app never sees a code, an address or a key. QR codes stay
`spoolframe://`: they are scanned in the same room. `parse_link` reads
both forms. It reads the https one only as `https`, the host
`spoolframe.app` alone (scheme and host in any case; no user, port or
trailing dot), the path `/i` or `/i/`, no query, and the invite after
`#`; anything else is not an invite. Pairing and device sign-in links
have no https form.

Values are percent-encoded where they would break the link (`&`, `=`,
`#`, `%`, `+`, spaces, anything outside ASCII); `:` and `/` are written
as they are. A reader ignores a parameter it does not know, and a hint
it cannot read, as in the device sign-in link. A link without `server`,
with a `server` that is not a key, or with a `cap` that is not a code is
not an invite. At most 32 `addr` and 32 `relay` hints are read. A link
longer than 4096 bytes is not an invite either, and `name` is cut to 128
characters, as `Hello`'s strings are.

Without `cap`, the link only finds the server. A client pins the key
straight from it (it came from the server's admin, so there is nothing to
trust on first use), learns the server id at `Hello` and pins the pair,
and adds the hints to the addresses it knows as told ones. The user then
signs in as usual. `exp` and `role` only fill in the join form ("Joins
as a consumer · expires Oct 14"); the server decides both when the code
is redeemed.

With `cap`, the client sends, before any session:

```json
{"type": "redeem_invite", "code": "QW7K-2MFP-XR4T", "username": "mum",
 "display_name": "Mum", "password": "correct horse"}
```

`display_name` is `null` for none. The code may have any case, dashes or
spaces. The answer is `logged_in { session, remembered: false }`: the
account is made with the invite's role, and the session is bound to the
device that sent it, as a password sign-in's is. Refusals:

- `invite_invalid`: no invite has that code, or its invite was revoked.
  It is counted as a wrong guess before it is checked, as a wrong
  password is, so guessing ends in `rate_limited`.
- `invite_expired`, `invite_exhausted`: the code is right, and its
  invite is past its expiry, or has made every account it could.
- `username_taken`; `invalid_input` for a username, display name or
  password that is not acceptable. Neither uses the invite up.

A redemption draws on the sign-in budget of devices that are not signed
in (`rate_limited` once it is spent). A refused redemption is not kept
as an operation: sent again with the same operation id, it runs again.
Of two redemptions of an invite's last use, one makes its account and
the other is `invite_exhausted`. It is never retried on its own on a new
connection.

### Joining with a passkey

With feature `spoolframe:october-2026` on for the connection (both
sides named it), an invite makes an account whose one way to sign in is
an app passkey, with no password. On a connection without it, both
requests are `unsupported`. The device begins, before any session:

```json
{"type": "begin_invite_passkey", "code": "QW7K-2MFP-XR4T",
 "username": "pia", "display_name": null}
```

The code and username are checked as `redeem_invite` checks them, with
its refusals: a username someone has is `username_taken` now. Nothing is
made and no use is taken. The answer is `passkey_registration_begun`, as
for an app passkey a signed-in user adds: the platform makes the passkey
with it, for this server's app relying party (see "App passkeys: a
relying party per server"). The account's user handle is new and random, as every user's
is. The registration is the device's, for 5 minutes; beginning again
replaces it. Then:

```json
{"type": "redeem_invite_with_passkey", "code": "QW7K-2MFP-XR4T",
 "finish": {"credential_id": bytes, "attestation_object": bytes,
            "client_data_json": bytes, "name": "Pia's iPhone"},
 "remember": true}
```

The invite is checked again as `redeem_invite` checks it, so one revoked,
expired or used up meanwhile says so. A finish with another code, from
another device, after the 5 minutes, or with a passkey that does not
verify is `invalid_credentials`: begin again. Then, in one transaction,
a use is taken, the account is made with the invite's role, and the
passkey kept as its own; a username taken since the beginning is
`username_taken`, and the invite keeps its use. The answer is
`logged_in`, the session bound to the device and signed in with the
passkey; `remember` trusts the device for the user, as for
`login_password`. Both draw on the sign-in budget of devices that are
not signed in, and neither is retried on its own.

### Looking an invite up

Before joining, a device may ask what a code is, for the "Got an invite?"
screen, without using it up. It is pre-auth: a device with no session
asks, after `Hello`.

```json
{"type": "lookup_invite", "code": "qw7k 2mfp xr4t"}
```

The code is taken as `redeem_invite` takes it. The answer is
`invite_lookup { outcome }`, one of:

```json
{"type": "valid", "kind": "create-user", "role": "consumer",
 "expires_at": 1792003200, "inviter": "Andrey"}
{"type": "expired", "at": 1792003200}
{"type": "used"}
{"type": "revoked"}
{"type": "no_match"}
```

`kind` says which redemption takes it (`create-user` or
`portable-account`; `federation` is another server's to redeem, see
"Federation"); `role` is `consumer` for any but a `create-user` one. A
`federation` one also has `fingerprint`, the key the server pairs with,
for the admin about to redeem it elsewhere to compare; other kinds leave
it out.
`inviter` is the display name of the admin who made it, `null` when they
have none or the server's CLI made it: never a username, as the device
has no session. An outcome a client does not know reads as `unknown`.

`no_match` (no invite has the code, or it cannot be one) is counted as a
wrong guess, on the same count as redemptions: guessing ends in
`rate_limited` for lookups and redemptions alike. `revoked`, `expired`
and `used` were the right code, and are not counted. Unlike a
redemption, which says `invite_invalid` for both, a lookup tells a
revoked invite from no invite. It draws on the strangers' sign-in budget
as a redemption does, and is never retried on its own on a new
connection.

### Portable-account invites

An invite of kind `portable-account` (its link says
`kind=portable-account` and has no `role`) grants someone with their own
portable identity access, and makes no account: they watch as
`PortableUser(U)` (§51), appear in `admin.grantList`, and never in
`userList`. Their phone, which holds the identity, redeems it with its
own device credential, over a nonce from `begin_portable_sign_in` (see
"Signing in with a device credential"):

```json
{"type": "redeem_portable_invite", "code": "QW7K-2MFP-XR4T",
 "sign_in": {"credential": {…}, "proof": "<128 hex>", "states": [],
             "display_name": "Sam"}}
```

The answer is `logged_in`, the session `finish_portable_sign_in` would
give: the tied account here, if the identity has one, with no grant made
and no use taken; else the new portable session. The credential is
checked, and counted, as there; then the code, as `redeem_invite` checks
it (`invite_invalid` counted, `invite_expired`, `invite_exhausted`). An
identity granted here already keeps its grant, and the invite its use.
In both of those cases `logged_in` carries `"already_granted": true`, so
the app can say "You already had access"; otherwise the key is left out
(an older server never sends it, which reads as false).
`display_name` is what the grant calls them (`invalid_input` if it is
not acceptable as a display name).

A code redeemed the wrong way is `wrong_invite_kind`: a
`portable-account` invite's code to `redeem_invite`, or a `create-user`
one's to `redeem_portable_invite`. The code was right, so it is not
counted, and the invite keeps its use.

`admin.inviteCreate` makes one with `kind: "portable-account"` and no
role (`INVALID_INPUT` for a role other than `consumer`), as does
`spoolframe-server invite create --kind portable-account`. `federation`
invites are made only while `experimental.federation` is on, with no
role (see "Federation").

### Making invites in an app

An admin makes, lists and revokes invites from an app as the web UI's
Invites page does: the same kinds, fields, limits and store, so each
lists and revokes the other's.

```json
{"type": "create_invite", "kind": "create-user", "note": "Mum",
 "uses": 4, "expires_in_secs": 172800, "role": null}
```

Each `null` is the default (one use, 7 days, `consumer`). The answer is
`invite_created { invite, code, link, share_link }`: the code
(`QW7K-2MFP-XR4T`) and the link with it in both forms (`link`, the
`spoolframe://` one for a QR code; `share_link`, the https one to send),
shown this once, and `invite`, as
`list_invites` lists it:

```json
{"id": "0192…", "kind": "create-user", "note": "Mum", "role": "consumer",
 "uses": 4, "uses_left": 3, "expires_at": 1792003200,
 "created_at": 1791830400,
 "created_by": {"username": "andrey", "display_name": "Andrey"},
 "created_from": {"type": "device", "endpoint_id": "3f9a…",
                  "name": "Andrey's iPhone", "platform": "ios"}}
```

`created_from` is `web_admin`, `cli` or `device` (the device's
`EndpointId`, and the name and platform its `Hello` gave). A CLI
invite's `created_by` has no `username`, and `display_name` "server
CLI". `list_invites` lists only invites that can still be redeemed,
newest first. `revoke_invite { id }` stops one's code (`done`); one not
on the list is `not_found`.

All three are an admin's: anyone else gets `admin_required`, and a
portable guest `not_for_portable_users`. `create_invite` and
`revoke_invite` also need a recent confirmation, as the web UI's admin
changes do: `recent_sign_in_required` past it, and `confirm_password` or
a passkey confirmation lets them through. A field out of its limits, and
a `federation` invite unless the connection's `Hello` named the
experimental `federation` feature and the server has it on, is
`invalid_input`. Neither is retried on its own on a new connection: a
second `create_invite` makes a second code.

### SDK

`spoolframe_client_sdk::invite` is the link codec. A `Client` takes the
link as the user pasted or opened it:

- `read_invite(link) -> InviteInfo`: what the link says, with nothing
  sent: the key and its fingerprint, the name, the hints, whether it has
  a code, and the expiry and role hints as `expires_at` and `role`.
  `saved` says the key is a saved server already. `NotAnInvite` for
  anything else.
- `connect_invite(link) -> ServerEntry`: `Hello` at the link's hints,
  for "Is this the server you were invited to?": the name, fingerprint
  and server id that answered. Nothing is saved.
- `save_invite_server(link) -> ServerEntry`: pins the key as the link
  names it, verified, with the server id it answers with ("Save server
  only", and all a link without a code does). A saved server keeps its
  pin and gains the hints.
- `redeem_invite(link, username, display_name, password) -> Session`:
  `redeem_invite`, then the server saved as above and the session kept
  as a password sign-in's. A refused redemption saves nothing. Its
  refusals are `InviteInvalid`, `InviteExpired`, `InviteExhausted`,
  `UsernameTaken`, `InvalidInput` and `RateLimited`.
- `invited::<October2026>(link) -> Invited<October2026>`, then its
  `begin_invite_passkey(username, display_name) -> PasskeyCreation` and
  `redeem_invite_passkey(made, remember) -> Session`: joining with a
  passkey, as `redeem_invite` joins, the session kept as a passkey
  sign-in's. A server without `spoolframe:october-2026` is
  `FeatureOff` from `invited`, and nothing is sent: offer a password.
- `look_up_invite(link) -> InviteLookup`: "Got an invite?". It connects as
  `connect_invite` does and sends `lookup_invite`: `server` is the
  `ServerEntry` that answered (name, fingerprint, server id) and
  `outcome` an `InviteOutcome`: `Valid { kind, role, expires_at, inviter }`,
  `Expired { at }`, `Used`, `Revoked`, `NoMatch` or `Unknown`. Nothing is
  saved or used up. A link with no code is `InvalidInput`.
- `look_up_invite_code(endpoint_id, addrs, typed) -> InviteLookup`: the
  same for a code typed in, at a saved server or one reached at `addrs`
  (empty for a saved one), connecting as `connect` does.
  `parse_code(typed)` normalizes a code (`QW7K2MFPXR4T`) or says
  `NotAnInviteCode`, a link included; both lookups check it before
  anything is sent.

Too many `NoMatch` lookups end in `RateLimited`.

An admin's `Session` makes them: `create_invite(InviteSpec) ->
MintedInvite` (`link` is the `spoolframe://` form, for its QR code;
`share_link` the https one, for the share sheet; `copy_string` is
`share_link`, as the web UI copies it), `invites() -> Vec<InviteSummary>` (`used` is
`uses - uses_left`; `created_from`'s `Device` says `this_device`) and
`revoke_invite(id)`. Their refusals are `AdminRequired`,
`NotForPortableUsers`, `RecentSignInRequired` (confirm, then ask again),
`InvalidInput` and `NotFound`.

The link's addresses join the server's known addresses as told ones,
replacing none; the server's next `server_addresses` event replaces them
as it replaces any told address. Its relays are kept beside the ones the
server told. What a device keeps from links and from `server_addresses`
is held to a link's limits: relays and lookups that are `http(s)` URLs
only, at most 32 relays and 32 addresses per server, newest first, and
at most 8 pkarr relays looked up in all. A key the device has not saved
is another server, whatever its name; one that answers with a saved
server's server id is that server with a new key, `IdentityChanged`,
before any account is made.


### Adding a server by its address

A person who cannot paste a link (a TV with a remote) types the server's
web address instead: `sf.example.org`. Iroh dials by key, so the key
comes from a document the server publishes there, on the listener
`admin.public_url` points at (`spoolframe_protocol::well_known`):

```text
GET https://sf.example.org/.well-known/spoolframe
```

```json
{"endpoint_id": "3f9a…a0f1", "name": "Home Media",
 "addrs": ["203.0.113.24:41641"],
 "relays": ["https://relay.home-media.example"],
 "lookup": null}
```

It is what an invite link with no code says of the server: its key, its
name, the addresses a signed-in device is told, its relays and its pkarr
lookup. No secret, no authentication, and `Cache-Control: public,
max-age=300`. Only public addresses are listed: never a private
(RFC 1918), loopback, link-local, unique-local (`fc00::/7`) or CGNAT
(`100.64.0.0/10`) one, so the document never shows the home network's
layout. With `network.publish_lookup_private = true` it lists every
address a signed-in device is told but loopback, for a server whose
public name resolves to a private or VPN address; anyone who asks then
learns them. Without `admin.public_url`, or with
`network.publish_lookup = false`, the answer is 404: the server is not
meant to be found from outside. While the endpoint is starting it is
503.

The SDK's `Client::look_up_server(address)` (FFI
`SpoolClient::look_up_server`):

1. Reads the address: trimmed; with no scheme, `https://`; a path, query
   or fragment dropped, as the document is always at the origin's root;
   a port kept; the host lowercased. `http://` is refused before any
   request (`NotHttps`): the key in the document is what the device
   dials, and over plain HTTP anyone on the path could name their own.
   Anything that is not a host is `InvalidInput`.
2. Fetches it over HTTPS (TLS as the endpoint's, webpki roots), in at
   most 10 s, reading at most 64 KiB. With no answer to read it is
   `ServerLookupFailed { address, reason }`, `reason` one of
   `NameNotFound` (the resolver says the name does not exist, an
   NXDOMAIN: "Can't find <address>"), `NoAnswer` (no DNS answer now,
   refused, unreachable, a broken connection, or a 5xx from a proxy
   whose server is down), `TimedOut`, and `Tls` (a certificate
   no root signs, another name's or expired, or no TLS there). The
   reason is read from the failure's causes, never their text. A 404, or
   a page that is not a JSON object with `endpoint_id`, is
   `NotASpoolframeServer`; a document whose key is not one or whose
   fields do not read is `MalformedServerDocument`.
3. Takes its hints as an invite's: at most 32 addresses and 32 http(s)
   relays, an http(s) lookup. They join what the server is dialled with
   for the app's run, and relays it names are chosen for it.
4. Answers `ServerLookup { endpoint_id, name, fingerprint, addrs,
   relays, lookup }`. Nothing is saved or dialled.

The app then runs the usual `connect(endpoint_id)` (the QUIC handshake
proves the key), shows the fingerprint, and `pin(endpoint_id,
verified)`. Pinning saves the document's hints with the server as saving
an invite's server does: relays named choose relays for it
(`use_relays = Some(true)`), whatever the device's own setting. It also
keeps the address it was looked up at. The key came from the address the
user typed, so the fingerprint proves only that the server answering
holds the key the document named; the user compares it with the one the
server's web UI shows before saying it is verified.

A later lookup at the same address that names another key than the
server saved there is `IdentityChanged { saved, now, server_id }`,
even when that key is saved as another server: trusting it there is no
approval for this address to name it
(the FFI's also with `saved_fingerprint` and `now_fingerprint`; the
SDK's `SdkError::fingerprints()`), before anything is dialled. Its
hints are taken all the same, so `trust_new_identity(saved, now)`
approves the new key if the user says so; nothing approves it otherwise.

A saved server may also have the user's own addresses
(`set_server_addresses(endpoint_id, addrs)`), kept with it and dialled
beside what the server tells, which never replaces them; empty clears
them.

### Adding a server by a domain (DNS)

RFC-003. An operator who manages a domain's DNS publishes one TXT record,
and an app finds the server by the domain alone, with no web document:

```text
_spoolframe.sf.example.org. 300 IN TXT "v=1;endpoint=3f9a…a0f1;pkarr=https://dns.iroh.link/pkarr"
```

The record (`spoolframe_protocol::dns_record`):

- Fields are `key=value`, split by `;`; spaces around a field, around
  its `=` and an empty field are nothing. Each key is there at most
  once, or the record is refused.
- `v` is required and is `1`; another version is refused with "update
  the app".
- `endpoint` is required: the server's key, 64 hex digits (read
  lowercase).
- `pkarr` is optional: the http(s) URL of the pkarr server (a lookup
  service) the server publishes its signed record at: ASCII, with a
  host, parsed as the SDK parses a lookup URL (one it could not parse
  would be passed over without a word), and with no `;`, `"` or `\`.
  The server
  refuses a `network.pkarr` URL with a `;`, so the record it writes
  reads back the same.
- Any other key is passed over, for a later version.
- A record's character strings (a long record is split in strings of
  at most 255 bytes) are joined before it is read; separate records
  never are. A record a DNS provider kept with a zone file's quotes
  pasted in (`"v=1;…"`, or `"…" "…"`) is read as those strings joined.
- Only a record whose first field is `v=<digits>` is a Spoolframe
  record; any other TXT record at the name is passed over. A zone whose
  wildcard answers `_spoolframe.<anything>` with its apex's SPF record
  (`v=spf1 …`) has no Spoolframe record there, not a malformed one. More
  than one Spoolframe record is refused as ambiguous.

The server writes the record for its operator, with `pkarr` set from
`network.pkarr` (n0's URL for `n0`; left out when off). The web UI's
Server page has "Generate DNS discovery record": it asks for the domain
apps will type (no scheme, path or port; one trailing dot dropped;
lowercased; refused inline when it is not a domain) and gives the
record's name (`_spoolframe.<domain>`), type TXT, its value unquoted (as
a DNS provider's TXT form takes it), a TTL hint (300 s while trying
it), and the zone file line, each to copy. The admin API's
`dnsRecord(domain)` answers the same (`INVALID_INPUT` for what is not a
domain), as does `spoolframe-server dns-record <domain>`; nothing is
kept. `serverStatus` also has the value as `dnsRecord`, beside `pkarr`,
which `spoolframe status` prints. The server
serves nothing for it: the operator publishes the record, and the
server never sees the lookup.

The SDK's `Client::look_up_domain(domain)` (FFI
`SpoolClient::look_up_domain`):

1. Reads the domain: trimmed, a trailing dot dropped, lowercased, an
   internationalized name in its ASCII form. An address with a scheme
   or a path, an IP address, a single label, an invite link or a key is
   `InvalidInput`, saying what to do instead.
2. Asks the endpoint's own DNS resolver for `_spoolframe.<domain>.` TXT,
   fully qualified, so the network's search domains never answer for
   it, in at most 5 s. The resolver keeps an answer for its TTL. A name with
   no Spoolframe record is not asked again for 60 s (at most 256 names
   are kept), as the resolver keeps no negative answers.
3. Fails with `DomainLookupFailed { domain, reason }`, `reason` one of
   `NoRecord` (none there, or only other TXT records), `Several
   { count }`, `Malformed { reason }` (what to change in the record) and
   `NoAnswer` (DNS did not answer now; a transport error, worth trying
   again).
4. Takes the record as an invite naming only the key and its lookup:
   the `pkarr` URL joins the pkarr servers servers are looked up at, by
   the same path an invite's or a server's told lookup takes (iroh's
   `PkarrResolver` added to the endpoint's lookups, behind the device's
   relay policy and the lookup cap). With no `pkarr`, and the device's
   relays on, n0's pkarr server is asked, as for a saved server that names no
   lookup.
5. Answers `DomainLookup { domain, endpoint_id, fingerprint, pkarr }`.
   Nothing is saved or dialled.

The app then runs `connect(endpoint_id)` and `pin(endpoint_id,
verified)`, as after `look_up_server`. Pinning keeps `dns:<domain>` as
the address the server was looked up at, so a later record there
naming another key is `IdentityChanged { saved, now, server_id }`
before anything is dialled, which only `trust_new_identity(saved, now)`
accepts. The pin is never replaced silently.

The QUIC handshake proving the key is the security boundary. DNS only
says which key to dial and which pkarr server to ask for its signed
record; transport relays never come from DNS, only from that record, as
for any server; an
answer an attacker forged can only name a key that is not the user's
server, which the fingerprint the user compares, and on later lookups
the pin, catch. The pkarr URL a record names is treated as an invite's
`lookup`: the RFC's extra hardening for it (an untrusted-URL
fetcher with its own redirect and size rules, refusing private
networks, and lookups scoped to the one server) is not adopted. No
feature flag: the server takes no part.

## Relay access

A relay of the server's own (`spoolframe-server relay run`) asks the main
server who may relay through it, on a second ALPN on the main server's
endpoint, `spoolframe/relay-access/1` (`spoolframe_protocol::relay_access`).
It is not the client protocol, and no app speaks it.

The main server accepts it only while `network.own_relays` names a relay,
and answers only those relays' keys: any other key is closed
`UNSUPPORTED_PROTOCOL` at once. A named relay holds at most 2 connections
on it; one more is closed `BUSY`.

One bidirectional stream per question, one frame each way:

```json
{"endpoint": "3f9a…a0f1", "invite": "sf-invite.1.Xq3…"}
```

answered

```json
{"tier": "owner"}
```

`tier` is `owner`, `friend` or `stranger`; a tier the relay does not
know is a stranger. The question is at most 1 KiB and must arrive within
10 s of the stream opening. `invite` is left out when the device has no
token.

- The server itself is `owner`.
- A device with a live session of a local account, or trusted for a
  user, is `owner`: a consumer's as much as an admin's.
- A device with a portable user's session is `friend`.
- A device that is no one's, with a live invite's token (below), is the
  tier of the invite's kind: `create-user` (an account here, of either
  role) is `owner`; `portable-account` and `federation` are `friend`.
  The kind alone decides it.
- A server paired with this one (P8-01, while `experimental.federation`
  is on) is `friend`; unpaired, or once its new key is confirmed, its
  key falls back at once: the server tells its relays (below).
- Anyone else is a `stranger`.

### The invite holder's token

A device redeeming an invite is no one's until it has redeemed it. Off
the LAN the relay may be its only way to the server, so it proves to the
relay that it holds the code. It connects to the invite's relays with an
auth token, sent as `Authorization: Bearer` (iroh's
`RelayConfig::with_auth_token`):

```text
sf-invite.1.<base64url, no padding, of BLAKE3-keyed(key = BLAKE3(code), msg = endpoint key)>
```

`code` is the invite's code, normalized (`QW7K2MFPXR4T`); the endpoint
key is the device's 32 bytes, which the relay's handshake has already
proved. The token proves the code without carrying it, and admits no
other endpoint: a token copied from a log is no use to anyone else
(`relay_access::invite_token`).

The relay passes a well-formed token on in `invite`, and nothing for
anything else.

The server checks a token only for a device that is no one's, against
every live invite (not revoked, expired or used up), in constant time.
It is a sign-in a stranger makes, so it is guarded as redeeming is: it
draws on the strangers' budget, and counts as a guess at an invite code
from that endpoint, taken back only when it matches. A token that
matches no live invite stays counted, with the device's wrong codes in
`RedeemInvite`, and the device is what it would be without it.

The SDK holds the token on the link's relays from `connect_invite` to
`redeem_invite`, and drops it once the invite is redeemed or the server
is saved without it: from then on the session says who the device is.

The token is not a session. The relay only carries the holder's packets
to the server, where redeeming is guarded as usual.

**Offline guessing.** The token is a MAC under the code's hash: whoever
has a token and its endpoint key can test codes against it offline, 59
bits of them, with no limit. The token travels only in the
`Authorization` header, over TLS, to the operator's own relay. Proxies
do not log that header by default; do not make yours log it.

The relay keeps an answer for 60 s and a failure for 5 s, at most 10,000
of them, by endpoint and token: an endpoint's answer with a token is not
its answer without one. It lets through the tiers its `access` allows.
An answer it cannot get is a stranger's.

The kept answer decides only whether a new connection is let through.
iroh keeps one relay connection per endpoint for as long as it can, so
the relay asks again, every 5 s, about each endpoint (and token) it
carries, and keeps the new answer. A connection whose endpoint is now in
a tier `access` does not let through is cut: a device signed out, a
session ended, an invite or grant revoked stops being relayed within
5 s and one question (at most 5 s more). Its reconnects are refused on
the new answer. An endpoint the main server does not answer for in a
recheck is carried on until a recheck that does. With `access.everyone`,
and for the main server itself, nothing is asked and nothing rechecked.
At most 2 recheck questions are open at once. The one endpoint not
carried on through a question that fails is one the main server said no
longer holds (below): it is cut at the first recheck the main server
cannot answer, and let through again only on a fresh answer.

The main server also tells a relay when an answer no longer holds: a
pair unpaired, or its old key once its new one is confirmed. It opens a
unidirectional stream on the relay's connection and sends one frame,
`{"endpoint": "3f9a…a0f1"}`, within 10 s. The relay forgets what it kept
for that endpoint, with any token, keeps no answer to a question asked
before it heard, and asks again about every endpoint it carries at once,
not at the next 5 s. A relay connection that falls more than 64 such
frames behind is closed `BUSY`; a relay that connects again keeps no
answer from before. A relay from before this ignores the frame, and the
endpoint falls back as its kept answer expires and its next recheck
asks.

### The play token holder's token

A device that plays a paired server's item directly (P8-04, while
`experimental.federation` is on) may reach that server only through
its own relay. It holds a play token
([below](#playing-a-paired-servers-item)) before it holds a session
there, so it proves the token to the relay as an invite holder proves
a code:

```text
sf-play.1.<base64url, no padding, of BLAKE3-keyed(key = BLAKE3(play token), msg = endpoint key)>
```

(`relay_access::play_relay_token`). The relay passes it on in `invite`,
as it does an invite holder's. The server checks it against the play
tokens minted for that endpoint that still work (not used, not expired,
their grant and pair live), in constant time each, and answers
`friend` for a match. It is guarded as an invite holder's token is: it
draws on the strangers' budget and counts as a guess from that
endpoint, taken back only when it matches. Once the device redeemed the
token, its session there keeps it a `friend` while it lasts. The token
of one minted for that endpoint and used up or expired, while the
server still keeps it, matches without counting a guess, and lets
nothing through: a device that comes back to the relay after its play
is not guessing. The SDK holds the paired server's relays with the
token only while the play lives, and lets go of them when the start
fails or the play is dropped.

## Profiles and progress

One connection may carry several users' sessions (§15).
`ActivateProfile`, sent in a session, makes it the connection's
foreground profile and answers `Done`. Selecting another profile relocks
earlier PIN unlocks on the connection. Background library and account
requests in other sessions still work, under their PIN checks, and never
select a profile. Activating the same profile again changes nothing, and
a PIN check that crosses a profile switch cannot restore its old unlock.

The SDK's `Client::activate_profile` does this and returns an
`ActiveProfile` with the session's methods:

```rust
let active = client.activate_profile(&profiles[chosen]).await?;
active.unlock(pin).await?;
let home = active.home().await?;
```

Progress is reported per playback:
`UpdatePlaybackProgress { handle, sequence, position_ms }`. The sequence
numbers increase. The server checks that the handle is the session's,
refuses older sequences, and refuses progress from a playback of the
same item in that session that a newer one replaced (`StaleProgress`). A
newer playback stays authoritative even after it stops. Separate
sessions report independently. Invalid or stopped handles cannot report
progress. `PlaybackProgressSequence { handle }` answers the last
accepted sequence, for a handle an app restored.

The SDK assigns the sequence numbers, keeps them across transport
retries, and fetches the last accepted one when a handle is restored.
Callers must finish their final progress report before stopping the
handle or switching profiles; the Linux player queues those calls in
event order.

## Playback revisions

A playback starts at revision 0. A change that plans it again
(`ChangeSubtitle`, `ChangeAudio`, `ChangeQuality`) and a `SeekPlayback`
raise it. `ChangeSubtitle`, `ChangeAudio`, `ChangeQuality`,
`SeekPlayback` and `StopPlayback` must
name the expected revision in `RpcRequest.expected_revision`. Checking
and changing share the per-handle control lock; a stale command gets
`RevisionConflict { revision }` and changes nothing. `PlaybackRevision
{ handle }` reads a handle's revision.

The SDK keeps revisions itself, and serializes controls for the same
server, session and handle across cloned sessions. It can query the
revision of a handle the app restored. It does not silently reapply a
conflicting control. Idle cache entries may be dropped and fetched
again.

The playback revision is separate from the encoder epoch. The server may
regenerate HLS segments, changing the epoch, without changing the
playback's configuration.

## Changing tracks mid-play

`ChangeSubtitle { handle, subtitle, bitmap, position_ms, display }`
picks another subtitle (`null`: none) for a playing playback, and
`ChangeAudio { handle, audio, bitmap, position_ms, display }` (feature
`spoolframe:change-audio`) another audio track. `subtitle` and `audio`
are places in the item's track lists, as `StartPlayback`'s `selection`
takes them. Each plans the playback again with the other track as it
was and answers `PlaybackChanged { plan, size, epoch, wan }`: a
conversion restarts at `position_ms` as a new epoch (a copied video from
the keyframe at or before it), to read from offset 0. An audio track the
item does not have is `invalid_input`; `CannotPlay` leaves the playback
as it was. Without the feature, `ChangeAudio` is `unsupported`: start
the playback again with the track instead. On a play through a paired
server, that server passes it to the one it plays from, its own
connection naming the feature; one before 0.20 answers `unsupported`,
which the SDK tells as `FeatureOff` too.

Each also keeps the track as the person's pick for the series (an
episode's) or the movie, the pick `SetTrackOverride` saves: a resume or
the next episode starts with it, its reason `override`. `ChangeSubtitle`
saves the subtitle part ("off" for none) and `ChangeAudio` the audio
part; the other part stays as it was. A change to the track already
playing saves nothing: the SDK sends one when a subtitle's timing
changes, and it is no pick of the viewer's. Nothing is saved for a paired
server's item: not by the server it is from, for a device playing it
with a play token, nor by the device's own server, which passes the
change on in proxy mode. A failed save is logged and the change still
answers.

| SDK | FFI |
|---|---|
| `ManagedPlayback::change_audio(audio, bitmap, position)`, `Session::change_audio(handle, audio, bitmap, position)`: `FeatureOff` without the feature, and nothing is sent | `SpoolPlayback.change_audio(audio, position)`: `FeatureOff` likewise |

### SDK: a playback the server ended

The server ends a playback that idles out, at a restart, and when it
lets a device's playbacks go; a later use of its handle is
`PlaybackExpired`. A new `StartPlayback` of the same item, selection and
`bitmap`, with `start_ms` at the viewer's position, carries on: HLS
segments are numbered on the item's own time, so the media playlist of
the same plan is the same, and segment `n` of the new playback is
segment `n` of the old. A progressive output, and the bytes of a
segment, are the new encode's, and do not continue the old one's.

`ManagedPlayback` in the SDK does this itself, at most 3 times in 5
minutes. It does not start again after `Unauthenticated`, or when the
start is `NotFound` (the item is no longer served to the user),
`CannotPlay` or `PlaybackStopped`. A client that holds raw handles does
the same.

It starts one only for the viewer to play on, never only to save a
position. When the app ends a playback the server had ended (`finish`,
`close`, `PlayerSession`'s `end`, or the start of the next item), and
when a pause's report finds it ended, the position is saved with no
playback: `SavePosition { id, position_ms }` (feature
`spoolframe:save-position`), answered `Done`. It saves what the
playback's last report and its `StopPlayback` would have: Continue
watching, Next up and watched are as after that stop, and no play is
counted. It is the session user's, in what they may see: an item of
another kind, or one in a library no longer shared with them, is
`NotFound`, and nothing is saved. A paired server's session, for its
user, may not ask it: `Unauthenticated`, as for any request its token
does not allow.

On a server without the feature, `finish` resumes the playback to take
the position and stops it, as before; `close`, the end of a player's
item, and a pause's report drop the position and start nothing.

A playback the server ended under a pause (or before the player said
it plays, `set_state`) is not kept alive and not started: its position
is saved once, and its keep-alive sends nothing more, so no conversion
starts while the screen is paused. The player's play (`set_state`
`Playing`), or a read, resumes it. Positions alone
(`report_position`) do not say the player plays: an app that never
calls `set_state` has its playback resumed only by a read.

A position refused for good (`NotFound`: the item is no longer the
user's to see; the session ended) ends the playback, as a resume
refused so does: `finish` closes it and returns the error.

A track has no watch state, only its plays: nothing is saved for one,
and its play resumes it as any other.

`close` closes the playback whatever the server answers: `is_closed`
is true once it returns, and a new connection does not ask after it or
start it again; from the moment it is called, nothing starts the
playback again but `finish`'s own resume on a server without the
feature. A stop it could not send goes later, by a task of its own that
outlives the app's drop of the playback and ends with the client:
`UpdatePlaybackProgress` with the position the link could not carry,
on the same handle, then `StopPlayback`. Both name the playback, never
the item: a server that let the playback go, or has a newer report of
it, takes no position, so a late send never writes over what the person
watched since, and starts nothing. A send the link failed under goes
again on a connected link, a little later each time, within 30
minutes; one refused for now (rate-limited, a server error) a while
later, three times in all. A position whose stop went through, or whose
playback the server no longer holds, is lost: a rare offline close
loses its last seconds. `close` still returns the error. A `finish`
whose position could not be saved stays open for a retry, as before.

A paired server's item saves its position home, as its reports go
(`UpdateWatchProgress`). Its stop, sent through that server's route, is
not sent again later.

| SDK | FFI |
|---|---|
| `Session::feature::<SavePosition>()` gives `save_position(item, position)`; `ManagedPlayback::finish`, `close` and `flush_and_close` use it themselves | `SpoolSession.save_position_api()` gives `SavePositionApi.save_position(item, position)`, `None` without the feature |

## Resource streams

A resource stream starts with byte `2`. One CBOR `ResourceRequest` is
followed by one CBOR `ResourceResponse` and exactly the announced raw
body length. Error replies have no body. Each transfer uses its own QUIC
stream.

| Request | Carries | Header (`ResourceMetadata`) |
|---|---|---|
| `artwork { request, max_bytes }` | an `ArtworkRequest` | `artwork { content_type, etag, faces? }` |
| `media { request, revision, trace? }` | a `MediaRead { session, handle, offset, length, epoch, segment, variant }` | `media { size, complete, epoch, revision }` |
| `subtitle { session, handle, revision, offset, version }` | a chunk of a whole-file subtitle | `subtitle { format, total, version, revision }` |
| `subtitle_segment { session, handle, revision, segment }` | an HLS subtitle segment | `subtitle { … }` |
| `set_playlist_art { session, id, length }` | an upload: `length` bytes of a picture follow the request | `playlist_art { artwork }`, no body |
| `download { session, id, offset, length }` | a range of a download's file (see "Downloads") | `download { size }` |

`ResourceResponse` is `ready { length, metadata }` or `error { error }`.

`set_playlist_art` (see "Playlist covers") is the one request whose
stream goes on past its frame: the client writes exactly `length` raw
bytes after it, then finishes its side. The server may answer, with an
error, before it reads them; it then stops the stream, so the client's
write can fail while the answer is already there to read.

Media and subtitle requests carry the playback revision. The server
checks it before serving and refuses reads that a change made during
preparation invalidated. Media also has its encoder epoch and byte
range; a subtitle file keeps its `version` check between chunks. The
SDK checks the resource kind, revision, body length and allocation
limits before returning bytes.

For media, `segment` is `null` for the file itself (direct play) or the
progressive output, `0` for an HLS init segment, and `n` for segment `n`.
`variant` is the ladder rung (see "Quality and adaptive HLS"), 0 for one
encode and for anything that is not a segment. The end of the file is
`complete` and `offset + sent == size`.

A `media` request may carry `trace`, as an RPC request does (see
[traces](#traces)): the server's `segment read` span of the read is then
a child of the app's span, for a range of the file, a progressive
conversion's output and an HLS segment alike.

Media reads, download reads and subtitle segments are at most 16 MiB (`MAX_READ`);
subtitle file chunks at most 512 KiB (`SUBTITLE_CHUNK`). Artwork
requests state a maximum length; the SDK uses 64 MiB. The server bounds
file copies by the announced length, even if a file grows while it is
sent.

## Quality and adaptive HLS

`StartPlayback` has `quality`, an object tagged by `type`:

| Quality | Planned for |
|---|---|
| `{"type": "auto", "link_bitrate": n \| null}` | the link: `LINK_SHARE` (75%) of what the device measured it carrying lately, in bits per second; `null` if it measured nothing |
| `{"type": "bitrate", "max_bitrate": n}` | at most that, whatever the link |
| `{"type": "original"}` | the file as it is, whatever the link: converted only for what the device cannot play |

The capabilities' `max_bitrate` stays a ceiling over all three. An
unknown type is `auto` with nothing measured. The playback keeps its
quality for later re-plans.

`ChangeQuality { handle, quality, bitmap, position_ms, display }`,
answered `PlaybackChanged`, plans a playing playback again: the viewer
chose another quality, or, with `auto`, the device found its link too
slow. It is a playback control, so it carries the expected revision. A
plan that changes restarts at `position_ms` as a new epoch, from offset
0; one that does not is answered as it is, nothing restarted. A plan
nothing plays under is `CannotPlay`, and the playback goes on as it was.

### The ladder

Every variant of a multivariant playlist says `CLOSED-CAPTIONS=NONE`:
an HLS client's subtitle options are the `SUBTITLES` rendition's alone,
one per track it lists, even when a copied video carries CEA-608
captions (AVPlayer would otherwise offer those as one more).

A converted plan has `ladder`: the encodes an HLS player switches
between, highest first, each a `Rung { height, max_bitrate, video }`.
It is empty for one encode, which is every plan except `auto` quality
over HLS.

The multivariant playlist of a ladder lists one variant per rung at
`v{n}/media.m3u8`, `n` being the rung's place in `ladder`, with the rung
the link chose first. Under `v{n}/` are that rung's `init.mp4` and
`seg{k}.m4s`, on the same segment grid as every other rung.
`GetManifest` and `MediaRead` carry `variant`: that `n` (0 for one
encode, and for anything that is not a segment or a media playlist). A
`variant` the plan has no rung for is `NotFound`, for its playlist, init
and segments alike: a player still on the playlist of a plan replaced
since (a ladder planned again as one encode) is reading a stale one and
should take the new plan's. One encode runs at a time: a read of another rung's segment moves it there,
and the rung it left keeps what it wrote, readable.

A rung's `video` is its own converted video where it is not the plan's
resized; `null` means the plan's. In a remux ladder (used off the LAN in
`auto`), the plan's `video` is a copy, the top rung has no `video` (the
copy), and the rungs under it each have an `encode`. All are cut at the
source's keyframes, on one grid.

### Display capabilities

`PlaybackPlan`, `StartPlayback`, `ChangeSubtitle`, `ChangeAudio` and
`ChangeQuality` carry `display`: `{ bit_depth, hdr, video_codecs }` (`DisplayCapabilities`,
`bit_depth` and `hdr` required inside it, as in `VideoLimits`), what the
screen shows now. It replaces `Hello`'s `max_video.bit_depth` and
`max_video.hdr` for that plan, and `video_codecs` too when it is not
`null` ([codec strings](#codec-strings)); the playback keeps it: a re-plan without one plans for the
screen it started on. A TV whose display mode changes while the app runs
(Match Dynamic Range, another TV or receiver) sends it at each start.
With `null`, `Hello`'s apply.

`StartPlayback` may also carry `capabilities`: a whole
`ClientCapabilities`, in place of `Hello`'s, for this playback and every
re-plan of it. `display` applies over it. Left out (the key is not
sent), `Hello`'s apply, as before. A server that plays on to one of its
own devices (a paired server's proxy, [below](#proxy-mode)) has the plan
made for that device, whatever its own `Hello` said. An app sends it to
change one thing for one play, such as the order of `delivery`, with the
rest as `Hello` said it.

## Output codecs and HDR

A conversion's video codec is the server's to choose, in the order its
admin set (`transcode.video_codecs`: AV1, HEVC, H.264 by default), among
the codecs the client plays and a GPU of the server's encodes. In
software the server encodes only H.264.

- `ClientCapabilities.hardware_video` (`[codec]` or `null`): the codecs
  of `video` the device decodes in hardware. A GPU codec is chosen only
  where the device decodes it in hardware; `null` counts every codec in
  `video`. An app sends what its platform decodes in hardware (Apple:
  `VTIsHardwareDecodeSupported`), so a device with no AV1 decoder is not
  sent AV1 to decode in software.
- An HDR film for a device whose `max_video.hdr` has its HDR format
  (`null`: every one), with `max_video.bit_depth` 10 or more (or
  `null`), keeps its HDR: HEVC Main 10 or AV1 10-bit, BT.2020, the
  source's transfer, its HDR10 metadata. `ConvertedVideo::Encode`'s
  `tone_map` is then `false`. Dolby Vision keeps its base layer's HDR
  (HDR10, or HLG for profile 8.4): the device must show that format.
  Profile 5 has no such base layer and is tone mapped.
- Dolby Vision copied: `ConvertedVideo::Copy.dolby_vision` says the copy
  is labelled Dolby Vision, for a device whose `max_video.hdr` has
  `dolby_vision` (or is `null`), the stream being profile 5 or 8.
  Otherwise a Dolby Vision stream whose base layer the device shows
  (HDR10, HLG or SDR; profile 7 always) is copied as that base layer,
  unlabelled, rather than converted. Labelled, profile 8 is named
  `hvc1.2.4.L…` with `SUPPLEMENTAL-CODECS="dvh1.08.LL/db1p"` (`db4h`
  HLG, `db2g` SDR) and muxed with its `dvvC`; profile 5 is
  `dvh1.05.LL`, tagged `dvh1`.
- The HLS playlist names what is written: `hvc1.2.4.L…` (Main 10) or
  `av01.0.<level>M.10` for kept HDR, with `VIDEO-RANGE=PQ` or `HLG`; a
  tone-mapped or 8-bit encode `hvc1.1.6.L…`, `av01.0.<level>M.08` or
  `avc1…`, with `VIDEO-RANGE=SDR`. The fMP4 init segment carries `colr`,
  `mdcv` and `clli`, and HEVC is tagged `hvc1`. A copy is named by the
  source's own codec string where the server read it
  ([codec strings](#codec-strings)): `hvc1.2.4.H153.90` for a high-tier
  stream, `avc1.4D401F` for Main-profile H.264.

## Codec strings

`ClientCapabilities.video_codecs` (`[string]` or `null`) lists the
RFC 6381 codec strings the device plays, as its player answers for each
(Apple: `AVURLAsset.isPlayableExtendedMIMEType`), for example:

```json
"video_codecs": ["av01.0.13M.10", "dvh1.05.06", "dvh1.08.06",
                 "hvc1.2.4.L153.B0", "hvc1.2.4.L186.B0"]
```

- The forms read: `avc1`/`avc3` (`avc1.PPCCLL`), `hvc1`/`hev1`
  (`hvc1.[A-C]P.F.TL.CC…`), `av01` (`av01.P.LLT.DD`, later fields read
  past), and Dolby Vision's `dvh1`/`dvhe`, `dva1`/`dvav` and `dav1`
  (`dvh1.PP.LL`). The server passes over a string it does not read.
- `null`, or the field left out: the device does not say. `video` and
  `max_video` alone decide, as before.
- With a list, a video is copied (or played directly) only where a
  listed string covers the source's own: the same codec (`hvc1` and
  `hev1` are one; so are `dvh1` and `dvhe`), the same profile, and a
  tier and level at most the listed one's; for `av01` the same bit
  depth. HEVC Main 10 covers Main, and H.264's High profiles cover Main,
  constrained baseline and the High profiles under them. Otherwise the
  video is converted, with the reason `video: <string> not supported`.
- The source's string comes from its codec record (`hvcC`, `avcC`,
  `av1C`, or the SPS in MPEG-TS), as a copy is written (`hvc1`, `avc1`),
  and Dolby Vision's from its configuration record (`dvh1`). A file
  tagged `hev1` or `dvhe` is judged so too, so an app need list only
  `hvc1` and `dvh1` (Apple's player says no to every `hev1` and `dvhe`
  string). A copy is tagged `hvc1`, profile 5 `dvh1`, and profile 8
  `hvc1` with its `dvvC` and `SUPPLEMENTAL-CODECS="dvh1.08.LL/…"`. Where the server
  could not read the record, the source's string is unknown and the
  list has no say over it.
- Dolby Vision: copied and labelled only where its own string
  (`dvh1.08.06`) is listed, besides `max_video.hdr` having
  `dolby_vision`. Where it is not, a stream with a base layer the device
  shows (profile 8, profile 7) is judged by the base layer's string
  (`hvc1.2.4.L153.B0`) and copied as that base layer, unlabelled, as for
  a device that shows no Dolby Vision. Profile 5, which has no base
  layer, is converted.
- A device sends the strings it asks about; the Apple apps ask for
  `avc1` High to level 5.2, `hvc1` Main and Main 10 at levels 4.1 to
  6.2 in both tiers, `dvh1` profiles 5, 8 and 7 to level 09, and
  `av01` Main at 8 and 10 bits to level 6.x.
- `DisplayCapabilities.video_codecs` lists them again for the screen's
  mode, and replaces `Hello`'s for that plan; `null` keeps `Hello`'s.

A `direct` or `converted` plan carries `source_codec` (string or
`null`): the source's string the plan judged, for the app's log.
It is Dolby Vision's (`dvh1.08.06`) where the plan copies it labelled,
or for profile 5; otherwise the stream's own, the base layer's for
Dolby Vision (`hvc1.2.4.L153.B0`). It is sent whether or not the device
lists `video_codecs`, and is `null` where the server could not read it
or there is no video.

## The WAN uplink budget

The server splits its home's upload between the playbacks of devices off
its LAN (`network.uplink`). A device is on the LAN when the address its
connection uses is in one of the server's own interface subnets (a
global IPv6 address in the home's /64 too), is not public as
`network.wan` judges it ([server addresses](#server-addresses): private,
carrier-grade NAT, link-local or unique local, a WireGuard or Tailscale
peer too, and the documentation, benchmarking, protocol-assignment and
NAT64 ranges), or is in `network.lan_prefixes`, and is not in
`network.wan_prefixes`. Between two
ranges that both hold the address, the longer prefix decides, and
`wan_prefixes` wins a tie. A relay path is never the LAN.

- `StartPlayback` off the LAN with `auto` quality is planned under the
  playback's share of `network.uplink.budget_mbps`, and under the
  client's measured `link_bitrate` if that is lower. On the LAN, and for
  `original` or a chosen `bitrate` anywhere, the budget is not applied.
- The share is equal, but while an admin plays off the LAN beside
  anyone else, the admins' playbacks share
  `network.uplink.owner_share_percent` of the budget and the others the
  rest.
- One playback off the LAN beyond `network.uplink.max_streams` is
  refused with `Error::WanStreamsFull { max }`.
- When a playback off the LAN starts or ends, the others' shares move.
  Each one whose share moved by 15% or more is told
  `Event::PlaybackShare { handle, max_bitrate }` on its connection's
  events stream, a few seconds after the last start or end. A client in
  `auto` re-plans with `ChangeQuality` (the same `auto`, at its
  position), which the server plans under the new share.
- A connection whose path moves onto the LAN, and stays there 2 s, lets
  go of its playbacks' places, and each is told
  `Event::PlaybackShare { handle, max_bitrate: null }`, budget or not:
  it was planned off the LAN, and its client's re-plan is planned on it.
  The lift is told within 10 s however busy the uplink is, and a client
  that takes no events gets each playback's last share once it does. A
  playback that starts after the move held is let go of alone; one that
  starts while the move is still pending, with the rest when it holds.
  A connection that moves back off the LAN counts those playbacks off it
  again, and, with a budget, tells each its share.
- A connection with several paths open and none selected (iroh selects
  one per device; an older connection of the same device can hold it,
  until the server closes it, `REPLACED`) is not known to be on the LAN,
  even with a LAN path open: noq may send on any of them, the relay too.
  It is planned off the LAN until iroh selects a path.
- A request reads the path once: its admission, its per-stream cap, its
  plan, its `wan` and its `seen_path` are all of that one reading.
- `PlaybackStarted` and `PlaybackChanged` carry `wan`: `true` when the
  server counts the device off its LAN by the rules above, `false` when
  not. It is how the app shows a device the server counts off the LAN
  at a private address (a WireGuard peer in `wan_prefixes`), which the
  device can't tell from its own address. It is the value the server
  acted on: at a start, whether it took a place in the budget; on a
  re-plan, the path as the planner takes it then. A connection whose
  path isn't known yet counts off the LAN, so it says `true`. A path
  that moves between replies is told at the next reply, not by an event.
  `SeekPlayback`'s reply has no `wan`: a seek plans nothing. Through a
  paired server (proxy mode) it is that server's own, of the device's
  link to it, not the origin's. A device playing from the origin itself
  gets the origin's, of its link there.
- Beside `wan`, `seen_path` names the path it was made of:
  `{ kind, addr, relay }`, `kind` one of `lan`, `direct`, `relay`,
  `unknown` (a kind a client doesn't know reads as `unknown`), `addr`
  the device's address as the server sees it (`"192.168.1.7:54983"`, on
  a LAN or direct path), `relay` the relay's URL. A LAN path found open
  with none selected is `unknown`, with that path's address. For an
  app's overlay; through a paired server it is that server's, as `wan`
  is. `seen_path.kind` is `lan` exactly when `wan` is `false`.

### SDK

- Converted reads (HLS segments, progressive chunks) of 512 KiB or more
  are metered from their first byte to their last, so the server's wait
  for its encode is not counted as the link's time. Direct reads are
  timed whole.
- A managed HLS playback in `auto` that is not a ladder notes each whole
  segment's bytes against its time. When the link carries less than
  `LINK_SHARE` of what the last segments needed, it asks to be planned
  for the link (`limit`), at most once every 30 s. A ladder is left to
  the player.
- On `Event::PlaybackShare` for its handle, a managed playback in `auto`
  re-plans with `change_quality(Auto, position)`. On a lift
  (`max_bitrate: null`) a quality the viewer chose is re-planned too,
  with that quality. A managed playback whose share events lagged
  re-plans in `auto` all the same, as one of them may have been a lift.
- `SdkError::WanStreamsFull { max }`.
- `Playback.wan` and `Playback.seen_path`, kept from each
  `PlaybackStarted` and `PlaybackChanged`, a re-plan to the same plan
  too; `SpoolPlayback.server_path()` over UniFFI. `ConnectionPath` stays what the device
  sees: a private address is `Lan` there whatever the server counted.

## Picture subtitles

Each user chooses how picture subtitles (PGS, VobSub, DVB) are shown, in
`TrackPreferences`: `subtitles.bitmap` is `"as_text"` (read as text by
the server, even on a device that draws the track), `"pictures"`,
`"if_not_supported"` (pictures on a device that draws the track's
format, text on the rest) or `"server"` (no choice: the server's
`subtitles.ocr` decides). `"server"` is the default. The choice is per
user, so it is the same on every device. In the SDK the field is
`Option<BitmapPreference>`, `None` for `"server"`.

Deprecated since 0.20: `"text"`. Every save before 0.20 wrote it,
chosen or not. Kept from before, it reads as `"server"`, and the server
answers `"server"` from then on. Sent by an older app (its save of the
preferences), it leaves the choice the server keeps as it is, except
`"pictures"`, which becomes `"server"`: the old app's switch from
pictures to text. `null` and a value the server does not know read as
`"server"`. A client before 0.20 knows only `"pictures"` and `"text"`
and reads every other value as `"text"`: it shows `"as_text"`,
`"if_not_supported"` and `"server"` as "read as text". The SDK reads a
`"text"` as `BitmapPreference::LegacyText`, which no app offers.

The server's `subtitles.ocr` is `"always"`, `"if_not_supported"` (the
default) or `"never"`. With no choice (`"server"`), `always` reads as
`as_text` and `if_not_supported` as `if_not_supported`. A user's own choice
wins, except in `never`: nothing is read then, and every choice is
`pictures`.

The server applies it when a `PlaybackPlan`, `StartPlayback`,
`ChangeSubtitle`, `ChangeAudio` or `ChangeQuality` request has
`bitmap: "auto"`:

| Preference | The server reads the track | Else |
|---|---|---|
| `as_text` | sent as SubRip or WebVTT (`ocr`) | drawn by the client if it can, else burned in |
| `if_not_supported` | drawn by a client whose `subtitles` capabilities have the track's format; sent as SubRip or WebVTT (`ocr`) to the rest | drawn by the client if it can, else burned in |
| `pictures` | not used | drawn by the client if it can, else burned in |

"Drawn by the client" is the original track in the stream: `pgs`,
`vob_sub` or `dvb_sub` `embedded` in a direct plan. No capability is new:
`if_not_supported` reads the `subtitles` formats the client already
sends.

The server cannot read a track when `subtitles.ocr` is `never`, when
tesseract has no data for the track's language, or when the client takes
neither SubRip nor WebVTT. In `never` the preference has no effect. A
request with `bitmap: "text"` still gets text, whatever the
preference, or the plan is `Unsupported` if the server cannot read the
track. A request with `bitmap: "burn_in"` is planned as `pictures`: the
pictures are burned in only if the client cannot draw them.

The rules, for every plan:

- A text subtitle is never burned in. It is copied if the client shows
  it, else converted to a text format the client shows (WebVTT for HLS).
  If the client shows no text format the output can carry, the subtitle
  is not shown: the plan has no subtitle, and a reason says why, e.g.
  "subtitle 1: the client shows no text subtitles; not shown". The video
  is never encoded because of a text subtitle.
- A picture subtitle is burned in only when it is not read as text (OCR
  is off, the server cannot read the track, or pictures were asked for)
  and the client cannot draw it in this delivery.

The plan says which was used. A direct plan has the picked subtitle with
its format and delivery: `pgs` `embedded` is drawn by the client, and
`srt` or `web_vtt` `external` is read as text. A converted plan has a
`SubtitleAction` of `copy`, `convert`, `burn_in` or `ocr`.

`GetTrackPreferences` answers `TrackPreferences { preferences,
ocr_offered, bitmap_in_effect }` (`TrackPreferencesInfo`). `ocr_offered`
is true when `subtitles.ocr` is not `never` and tesseract has at least
one language. `bitmap_in_effect` (0.20) is how picture subtitles are
shown for the user now: their choice, or with `"server"` the server's
mode (`always` as `"as_text"`), and `"pictures"` while `ocr_offered` is
false; a server before 0.20 leaves it out. An app showing one switch
for "read as text" shows it on when this is `"as_text"`. When it
is false, apps show the picture-subtitle choice disabled, because
pictures are shown whatever it says. The admin API's
`me.trackPreferences` answers the same, as `{ preferences, ocrOffered }`.
`SetTrackPreferences` and `me.setTrackPreferences` take the bare
preferences. The SDK's `Session::track_preferences` returns
`TrackPreferencesInfo`: its `reads_as_text()` reads `bitmap_in_effect`,
or the choice from a server before 0.20, and its `bitmap_choice()`
gives that server's `"text"` as `AsText`.

The server reads a picture track as text ahead of a play, so a plan
with `ocr` seldom waits for it: every picture track in the background
(unless `subtitles.ocr` is `never`), and the subtitles a play on this
device would read as text when an `Item` of a film or an episode is
asked for, and, as an episode starts, those of the show's next episode
(`subtitles.read_ahead`). Nothing in the protocol changes for it, and
a playback never waits on work done ahead.

`audio.languages` and `subtitles.languages` hold ISO 639 codes in order.
Audio also takes `original`, the file's default track's language, and
both take `device`, the language of the `Hello` of the connection the
choosing is for. That one is kept and answered as the word `device`, so
one setting, kept per user, means each device's own language. A `device`
with no language to go by is skipped, as is `original` with none, and the
next in the list counts. It is not an empty list: `subtitles.languages`
of `["device"]` on a device that says no language matches nothing, and
shows no subtitles in `always` or `foreign_only`, where `[]` means the
audio's language. `forced_only` goes by the audio's language in any case.

Audio and subtitles fall back apart. German wanted of a file with none
plays its default track (`chosen.audio` `file_default`), and English
subtitles wanted of that file still show. `chosen.audio` is `preferences`
only when a language in the list found its track. A download's first
choice of tracks goes by the same rules.

## Paused playback and the idle limit

A playback handle lives for 30 minutes without use. These count as use:

- a media read: a range of the file, an HLS playlist, or an HLS segment;
- a request that names the handle: `UpdatePlaybackProgress`,
  `SeekPlayback`, `ChangeSubtitle`, `ChangeAudio`, `ChangeQuality` or
  `StopPlayback`.

A player that plays from a full buffer reads nothing for minutes; its
progress reports, sent as it plays, keep the playback alive just as a
paused player's do. It needs no read to stay alive.

While the player is paused, send `UpdatePlaybackProgress { handle,
sequence, position_ms }` once a minute, with the paused position and the
next sequence number. This keeps the playback alive for as long as the
pause lasts. It does not change the watch state: the same position gives
the same result, and a paused item does not become watched.

A progress report keeps a playback alive, but does not count as playing.
If the device starts another playback and the server has no conversion
slot free, the server ends a converted playback of that device that was
not read in the last 30 s. A paused playback is one of these.

After the limit, every use of the handle gets `PlaybackExpired`. Do not
send the old handle again: call `StartPlayback` with `start_ms` at the
paused position, and play the new handle. `ManagedPlayback` does this
itself; see "SDK: a playback the server ended".

The server logs each playback it ends, at INFO, as `a playback ended`,
with the reason (`idle`, `replaced`, `device_gone`, `signed_out`,
`access_removed`, `stopped_by_admin` or `failed`) and how long the
playback was unused. A client's own `StopPlayback` is not logged.

## Marking watched

`MarkWatched { id }` and `MarkUnwatched { id }` take a movie, an episode,
a season or a show. A season's id marks every episode of the season; a
show's every episode of every season, specials included. The state is
kept per episode, as if each were marked. Marking unwatched starts each
item's progress over. Either brings a card removed from Home back.

## Watch events

With feature `spoolframe:october-2026` on for the connection (both sides
named it), a connection is told `watch_changed { items }` when the
user's watch state changes on another of their connections: a mark
(`items` the id marked, a season or show standing for its episodes), a
card hidden from or put back on Home, an offline sync (`items` those it
wrote), or a playback whose state turned. A playback's progress reports
are told only when the item comes into progress (from a minute in),
when it is watched, and when the playback stops: not the reports
between, which only move it on. Never to
the connection that made the change, nor to another user's. Read again
what shows the items. A connection that missed events (it was not
connected) reads Home again on connecting.

SDK: `Client::watch_events()` gives each `WatchEvent { server, items }`.

## Home rows and "Remove"

`Home` shows a show in one row only. While an episode of a show is in
progress, that episode is in Continue watching and the show has nothing
in Next up. When the user finishes the episode, the next episode goes to
Next up.

`HideFromContinueWatching { id }` removes one card: the movie or the
episode named by `id`, from Continue watching or from Next up, wherever
it is. It does not remove the episode's show. Send the card's own `id`,
never its show's. `UnhideFromContinueWatching { id }` puts that card
back.

- The show's other episodes stay on Home.
- A removed Next up episode stays out until the user watches it. Then
  the episode after it goes to Next up.
- A removed episode in progress does not keep its show out of Next up.
- Playing or marking the removed item brings it back. Playing another
  episode of the show does not.

## Removing a show from Next up

With feature `spoolframe:next-up-remove`, a person takes a whole show
off their Next up, not one card. Each request takes the show's id
(`show`); an episode's card has it as `show_id`. Another kind of id is
`invalid_input`; removing or blocking a show the server does not have
is `not_found`. Each change answers `done` and is told to the person's
other devices as `watch_changed` with the show's id. The list may be
sent again on a new connection as it is. Each change goes with an
operation id, and a retry is answered as the first was: a hide sent
later would start the run at its own time, and any change sent again
after another device's later one would undo that one. A server still
does an unhide, a block or an unblock sent without one, as SDKs before
0.22 sent them.
None changes progress, watched state or Continue watching.

- `hide_show_from_next_up { show }` ("Remove from Next up") removes the
  show's current run. The show stays off Next up until the person
  finishes an episode of it after the remove, by playing it to the end
  or marking it watched; then a new run starts, and the episode after
  that one is in Next up again. What counts is when the episode was
  finished: one finished before the remove that reaches the server
  after it (an offline device, a Plex sync) does not end the run.
  Neither does starting an episode, nor playing or marking again one
  watched already. A run once ended stays ended, though the episode
  that ended it is marked unwatched later.
- `unhide_show_from_next_up { show }` puts the run back (an "Undo"
  toast).
- `block_show_from_next_up { show }` ("Never in Next up") keeps the
  show off Next up whatever the person watches.
- `unblock_show_from_next_up { show }` lifts the block, from an "Undo"
  toast or a list of blocks. The web UI's My profile lists them too,
  each with "Unhide".
- `shows_blocked_from_next_up` answers `shows_blocked_from_next_up {
  shows }`, the most recently blocked first. Each is `{ id, show,
  blocked_at }`: `show` is the show as the catalog has it now, or
  `null` when the server cannot say (it is gone, or its server is
  down), and `blocked_at` is Unix seconds.

A remove and a block are of the show, not of one copy of it: another
copy with the same external ids (a paired server's, a second library's)
stays off Next up too. They are kept apart, and each undo lifts only
its own.
A blocked show leaves room in Next up for another show. Neither is a
card remove: `hide_from_continue_watching` still removes one card, as
[before](#home-rows-and-remove), for apps without the feature.

SDK: `Session::feature::<NextUpRemove>()` gives `hide_show`,
`unhide_show`, `block_show`, `unblock_show` and `blocked_shows`; each
change drops the Home the SDK kept. FFI: `SpoolSession.next_up_remove()`
gives `NextUpRemoveApi` with the same calls, or `None` with the feature
off.

## Leaving a server

`LeaveServer` takes the session's user off this server: `Done`, and every
session of theirs here ends, the one that asked too. It is a mutation,
never sent again on a new connection, and needs a session that signed in
within the last 10 minutes (`RecentSignInRequired`):

- a local user confirms with `ConfirmPassword` or a passkey
  (`BeginConfirmPasskey`, `FinishConfirmPasskey`), then asks again;
- a portable user has no password: it signs in again with its device
  credential (`BeginPortableSignIn`, `FinishPortableSignIn`), and leaves
  from the new session.

What leaving does:

- **A portable user**: its grant is taken away (kept as a tombstone, as
  an admin's revoke keeps it, so an invite made before does not bring it
  back), its sessions here end, and its watch state, hidden rows,
  track preferences, playlists, pins and playlist places here are
  deleted (whoever had one of its playlists pinned gets a note). Coming
  back takes a new invite.
- **A local account**: set aside, not deleted. It is disabled and marked
  as left, its sessions end, and no device stays trusted for it; its
  data, passkeys and ties to portable identities stay. Signing in is
  refused as for a disabled account. An admin restores it as they enable
  one (`admin.userEnable`); the admin API shows `leftAt` on `UserInfo`.

The last enabled admin, or the last enabled admin with a password,
cannot leave: `LastAdmin`, and nothing changes.

The `WhoAmI` reply says ahead of time whether leaving would be refused,
so an app can grey out "Leave this server": `can_leave` is `false`
exactly when `LeaveServer` would answer `LastAdmin`, by the same check,
and `true` for everyone else (a portable user always). It is as of that
answer: an admin made or demoted later changes it, and `LeaveServer`
still refuses. It sits beside the user's fields in the same map.

## Features

Playlists, Liked and All, sharing by name, playlist covers, up next in
a playlist, when an item was last viewed, play history, subtitle sync
and search, downloads, music offline and looking an invite up were the
`spoolframe:` features of revisions up to 15 (PX-16), which a client and
a server each listed and used only when both did. They are base
protocol 1.0 now: every request, reply field and event of theirs is
there for every client, named or not.

What came after 0.16.3 is told by the revision or by a feature.

The major revision, `PROTOCOL_VERSION`, is for a breaking change. A
server refuses a `Hello` of any other.

A regular feature is how a server knows a client handles something: a
request, or what the server sends, such as a new event. An app built
before it must not be sent what its code would misread, and a server
older than it does not know its requests. Each is a `spoolframe:` name
(`spoolframe_protocol::Feature`). The client names the features it
handles in `Hello.features`; the server answers in
`ServerInfo.features` with those of them it has. A feature is on for
the connection only when both named it. The server sends a feature's
events only to a connection it is on, and answers its requests only
there: on another connection a feature's request is `unsupported`, as
one the server does not know. A name either side does not know is
ignored. Both fields are left out when empty, so an older peer sends
and reads what it did before.

The SDK names every feature it knows by default
(`ClientOptions::features`, `default_features()`) but
`spoolframe:meta-libraries`, which changes what `Libraries` lists: an
app opts in with `ClientOptions::meta_libraries()` (FFI:
`DeviceSpec.meta_libraries`). `Session::has_feature(feature)` says
whether one is on. A feature's calls are reached only through it being
on: `Session::feature::<G>()` gives `On<G>`, and before a session
`Client::invited::<G>(link)` gives `Invited<G>`, each `FeatureOff` when
it is off, with nothing sent. A request of a feature that went off since
(a reconnect to an older server) is stopped in the SDK the same way.

| Feature | Brings |
|---|---|
| `spoolframe:october-2026` | `profile_removed`, `pin_changed`, `watch_changed`, `next_episode`, `show_next`, `begin_invite_passkey` and `redeem_invite_with_passkey` |
| `spoolframe:download-addons` | `download_addon_options`, `read_track_subtitle` and `prepare_audio_addon` ([download add-ons](#download-add-ons)) |
| `spoolframe:diagnostics` | `send_diagnostics` ([sending diagnostics](#sending-diagnostics)) |
| `spoolframe:phone-sign-in` | `offer_device_sign_in` ([signing in with a phone](#signing-in-with-a-phone)) |
| `spoolframe:rating-sources` | `rating_source` and `audience_rating_source` in `merge` ([rating sources](#rating-sources)) |
| `spoolframe:recently-played-row` | `recently_played_row`, `recently_played_preferences` and `set_recently_played_preferences` ([the recently played row](#the-recently-played-row)) |
| `spoolframe:change-audio` | `change_audio`, another audio track for a playing playback, kept as the person's pick ([changing tracks mid-play](#changing-tracks-mid-play)) |
| `spoolframe:catalog-changes` | `content_changed` on the events stream, and `flush_catalog` ([what changed in Plex](#what-changed-in-plex)) |
| `spoolframe:next-up-remove` | `hide_show_from_next_up`, `unhide_show_from_next_up`, `block_show_from_next_up`, `unblock_show_from_next_up` and `shows_blocked_from_next_up` ([removing a show from Next up](#removing-a-show-from-next-up)) |
| `spoolframe:save-position` | `save_position`, a position saved with no playback ([SDK: a playback the server ended](#sdk-a-playback-the-server-ended)) |
| `spoolframe:meta-libraries` | `libraries` lists Movies, Shows and Music (`meta:movies`, `meta:shows`, `meta:music`), each with the `sources` the person may see, rather than each source as a library; `items`, `item_filter_values`, search and Home take a `meta:` id and merge its sources ([meta libraries](#meta-libraries)); `item`'s `show_type`, and `episode_order`, `set_episode_order` and `show_episodes` ([show types](#show-types)). Without it, a `meta:` id is `not_found`. The SDK names it only when the app opts in |

The names are dated: a feature is what was added by its date. Later
additions get a new dated name, and a name stays once added. Ten are
not: `spoolframe:download-addons`, `spoolframe:diagnostics`,
`spoolframe:phone-sign-in`, `spoolframe:recently-played-row`,
`spoolframe:rating-sources`, `spoolframe:meta-libraries`,
`spoolframe:change-audio`, `spoolframe:catalog-changes`,
`spoolframe:next-up-remove` and `spoolframe:save-position` are named for what they bring, by the user's choice, so an app can name each on
its own.

A new reply field needs neither, unless an app built before it should
not be sent it (`spoolframe:rating-sources`, and `show_type` under
`spoolframe:meta-libraries`). It is `serde(default)`, so a reply from
an older server decodes. Where its absence means something other than
its default, it is an `Option`, and `None` means "this server does not
send it": a server that has the field always sends it. Nothing is
decided from a version number, but for one choice of the SDK's:
whether to send a request again on a new connection after its answer
was lost. `UnhideShowFromNextUp`, `BlockShowFromNextUp`,
`UnblockShowFromNextUp` and `DownloadSubtitle` take an operation id
since 0.22, and a server before 0.22 does them again whatever their
id, so the SDK sends them again only to a server whose version, as its
answer to `Hello` gives it, is 0.22 or later
(`policy::server_replays`). No other server or SDK
code reads the other side's version.

The other kind of feature is experimental (PX-49): `http-playback`, `federation`
and `smart-crop`. A client names those it wants in
`Hello.experimental`; the server's answer, `ServerInfo.experimental`,
names those it turned on, each by its setting. Unlike a regular
feature, which a server that has it always names, an operator turns an
experimental one on. They are outside the protocol's stability.

## What changed in Plex

The server follows each Plex server's notifications and drops what it
kept of what changed (RFC-007). With feature `spoolframe:catalog-changes`
on for the connection (both sides named it), the connection is also
told what changed, so an app drops only that of what it keeps:

```
content_changed { libraries: [LibraryId], items: [MediaId], every_item: bool }
```

- `libraries`: their pages and filter values changed, and so did the
  meta libraries that take one of them in. Only libraries one of the
  connection's people may see are named.
- `items`: each one's details, or what is under it (a show's seasons
  and episodes, an album's tracks), changed. Only items the connection
  was answered `item` of are named, and only while their library is one
  of its people may see: an `item` refused is never named, and a change
  to who sees which library forgets those noted for the people it
  touches. What it holds of others it holds in a library's list, which
  `libraries` covers.
- `every_item`: every item's details may have changed. Sent when a whole
  Plex server changed (its stream connected again, or a flush of
  everything), or when more than 200 items changed
  (`catalog_changes::MOST_ITEMS`); `items` is empty then. Left out when
  false.
- Home may have changed whenever one comes. Recently added changes with
  no library to say whose are told to every connection, with both lists
  empty.

Changes are gathered for a second (`catalog_changes::GATHERED_FOR`) and
sent as one event. A paired server's session is never sent one. Without
the feature nothing is sent, and `libraries_changed` stays what it was:
federation's.

SDK: with the catalog cache on (`ClientOptions::catalog_cache`), the
event marks the entries it names stale, and forgets nothing. Home is
marked when the event names a library, sets `every_item`, or names no
item; an event that names only items leaves it. An entry a screen is
watching (its session has a `catalog_changes()` open, and read the entry
in the last 5 minutes) is read again at once, if it is one of the 20
entries read most recently, at most 4 at a time; `CatalogChanged` comes
for each whose answer differs, as for any re-read. Others are read again
behind their kept value when next read.
An entry marked again while its re-read is in flight is read once more
when that re-read lands, if a screen still shows it. Events sent while
the device was away are not sent again: when the link to a server with
the feature comes back, the SDK marks all of that server's entries
stale, as if everything changed. FFI: nothing new; `SpoolSession.watch_catalog()` gives the same
`CatalogChanged` keys.

### Flushing what the server kept

```
flush_catalog { target: { type: "item", id } | { type: "library", id } | { type: "everything" } }
```

drops what the server kept from Plex of `target`: `done`. The next read
of it asks Plex; nothing is read ahead, and image files are kept (an
image's id changes with the image). Connections with the feature are
then sent `content_changed` for it, as for a Plex notification.

- An item: its details and what is under it. A library: its pages,
  filter values, recently added and people. Either only if the person
  sees it: otherwise `not_found`.
- Everything: everything read from each Plex server, filter values and
  sorts, and which images may be served. Admins only: `admin_required`.
- A target that is not a Plex item or library (a meta library, a
  paired server's, one this build does not know) is `invalid_input`.
- One flush per account in 10 seconds (`catalog_changes::FLUSH_EVERY`):
  another is `rate_limited` with `retry_after_ms`, the time left. A
  refused flush does not count. It is not sent again on a new
  connection.
- A paired server's session is `unauthenticated`, as for every request
  outside its token's reach.
- A flush of everything is in the admin's audit list
  (`catalog.flush`).

There is no SDK call or app control for it yet: it is sent as a raw
request.

## Faces in backdrops

Experimental (PX-64), for a client that names `smart-crop` on a server
with `experimental.smart_crop` on. An artwork reply for a backdrop adds
`faces`, a list of `{left, right, top, bottom, eyes}`, each a fraction
of the image's width or height, at any `ArtworkSize`; `eyes` is the
mean height of the two eyes, and a box runs from about the brow to the
chin. An empty list means the server scanned the image and found none.
`faces` is left out for a backdrop not scanned yet, for every other
image, and for a client that did not name the feature, whose reply is
as it always was.

The server scans a backdrop once, off the request path, after first
fetching its original or in a low-priority sweep, so the first reply
for an image usually has no `faces`. The client's SDK turns `faces` and
a hero's shape into the crop (`backdrop_crop`), so that apps agree.

## Playlists

PX-40. A playlist is a name, an owner,
the kinds of item it may hold (`Kinds { movies, episodes, tracks }`,
ticked when it is made and only ever widened), and an ordered list of
entries. An entry is one place in the list (`EntryId`), so an item may be
in a playlist twice; edits name entries, never items.

| Request | Reply | Who |
|---|---|---|
| `ListPlaylists` | `Playlists { playlists, pin_notes }` | anyone |
| `GetPlaylist { id, offset, limit }` | `Playlist(PlaylistPage)` | who sees it |
| `CreatePlaylist { name, kinds, visibility }` | `PlaylistInfo` | anyone; `ServerWide` an admin |
| `UpdatePlaylist { id, name?, kinds?, visibility? }` | `PlaylistInfo` | its manager |
| `EditPlaylist { id, revision, edits }` | `PlaylistEdited { revision, added }` | its editors |
| `DeletePlaylist { id }` | `Done` | its manager |
| `PinPlaylist { id, position }` | `Done` | who sees it |
| `UnpinPlaylist { id }` | `Done` | anyone |
| `DismissPinNotes` | `Done` | anyone |
| `PlayPlaylist { id, from?, shuffle, repeat, skip_watched }` | `PlaylistItem` or `PlaylistFinished` | who sees it |
| `NextInPlaylist { id, after }` | `PlaylistItem` or `PlaylistFinished` | who sees it |
| `ImportPlexPlaylists { dry_run }` | `PlexImport` | a local user with a linked Plex account |

`ListPlaylists` and `GetPlaylist` are reads, sent again on a new
connection; the rest are mutations.

### Who sees it

`visibility` is `Personal` (the owner alone), `Shared { with }` (the
owner and these users, each `PlaylistShare { user_id, can_edit }` with
`user_id` as `WhoAmI` gives it), or `ServerWide` (every user, portable
guests included). Only an admin makes a playlist server-wide
(`AdminRequired`); a share naming someone who is not a user here is
`InvalidInput`.

- The owner manages it: renames it, widens its kinds, changes its
  sharing, deletes it. So does any admin for a server-wide one.
- An editor share (`can_edit: true`) changes its entries; a read-only
  one only reads it.
- Anyone else does not see it: it is not listed, and asking for it is
  `NotFound { what: "playlist" }`, the same answer as for none.

A change someone who sees it may not make is `PlaylistReadOnly`. A
`PlaylistSummary` says what the user may do (`can_edit`, `can_manage`),
how it stands to them (`owner_kind`: `mine`, `shared_with_me`,
`server_wide`), its `revision`, and its place in their Pinned
(`pinned`, `None` when not pinned). Who else a playlist is shared with
is listed only to whoever manages it; anyone else gets `Shared` with an
empty list.

### Entries

`GetPlaylist` gives a page (at most 200) of `PlaylistEntry { entry, item,
unavailable }`, with the user's watch state on each item, and the whole
list's `total` and `playable`, for a header such as "18 episodes · 17
playable".

- An item the user may not see is neither listed nor counted.
- An item still in the library whose file cannot be read now (a drive
  offline, a file moved) is listed with `unavailable: true`, counted in
  `total` and not in `playable`, and skipped when the playlist plays.
  Of a playlist over 200 entries, a track's file is looked at when its
  page is read: `playable` takes the rest for readable, so it may differ
  from page to page. `unavailable` on the entries listed is always so.
- An item that left the library drops out of the playlist. One whose
  key changed (Plex rebuilt the library) is followed to its new key,
  keeping its entry id and place.
- An item in a library not served now is hidden, and comes back with
  the library.
- When the library cannot be asked (Plex down), the read fails with
  `Unavailable` and nothing is dropped.

### Editing

`EditPlaylist { id, revision, edits }` applies 1 to 100 edits, in order,
all or none, and answers the new revision, and `added`: the entries its
adds made, in the edits' order (a season's add makes one an episode;
empty with no add). A server older than `added` leaves it out, which
reads as `None`: read the playlist to find them.

- `Add { id, before }` adds an item before entry `before`, or at the
  end. A movie, episode or track adds itself; a season its episodes; a
  show every episode, seasons in order and specials last; an album its
  tracks in disc and track order; an artist its albums' tracks, the
  oldest album first. An item of a kind the playlist does not take is
  `KindNotAllowed { kind }`. Clients offer "Add to playlist" only for
  playlists whose kinds take the item.
- `Remove { entry }` takes an entry out.
- `Move { entry, before }` puts an entry before another, or at the end.

`revision` is the one the editor saw. When someone changed the playlist
since, the edits are redone on the new revision unless one removes or
moves an entry that was removed or moved since (also by the server,
dropping an item that left the library): then it is
`PlaylistConflict { revision }`, with the revision now, and nothing
changed. Show "Someone changed this playlist; reload". An add is always
redone; an add or move whose `before` entry is gone goes to the end. An
editor more than 500 revisions behind reloads.

### Playing

The server keeps each user's place in each playlist and how they play
it (`PlaySettings { shuffle, repeat, skip_watched }`, `repeat` one of
`off`, `one`, `all`); `GetPlaylist` gives both (`place`, `settings`).
The client plays each item as any other (`StartPlayback`, progress), and
asks the server what comes next:

- `PlayPlaylist { id, from, shuffle, repeat, skip_watched }` keeps the
  settings and answers `PlaylistItem(PlaylistNext { entry, item,
  markers })`: the entry to play, its item with the user's watch state
  (start at its position), and its intro and credits markers. With
  `from`, that entry; without, the user's place: the entry they were in
  if they have not watched it, else the one after it ("Continue"); with
  no place, the top.
- `NextInPlaylist { id, after }` when entry `after` ended, at its
  credits for an episode (PX-06), or was skipped.
- Unavailable entries are passed, and with `skip_watched` watched ones
  (not the one chosen with `from`, resumed, or repeated).
- `repeat: one` plays the same entry again; `all` plays the playlist
  again after the last entry.
- With `shuffle`, a round is a shuffled order of every entry, each once.
  The server shuffles once each time shuffle is turned on, and keeps
  that round while it stays on: `repeat: all` plays the same round
  again, and so does a play after the end. A round made when shuffle is
  turned on starts at the entry that plays (the user's place, or the
  top's first), so the whole playlist is ahead. Picking an entry
  (`from`) while shuffling shuffles again, with that entry first.
  Entries added during a round go to a random place among the entries
  not played yet; entries taken out leave it. Shuffle turned off goes
  back to the playlist's order, from the entry playing.
- `PlaylistFinished` when nothing is left: the end with repeat off, or
  no entry that can be played. The place is cleared, so the next
  `PlayPlaylist` starts at the top (of the same round, when shuffling);
  the settings are kept.

Both are mutations (they move the place), never sent again on a new
connection.

### Importing from Plex

`ImportPlexPlaylists { dry_run }` imports the session user's Plex
playlists once: each video or music playlist of their linked Plex
account, on every Plex server here, becomes a personal playlist of
theirs with the same name, its kinds those of the items found, its items
mapped to this server's. A smart playlist is imported as what it holds
now. `PlexImport { made, unmapped, notes }` lists each playlist made
(`PlexImported { name, playlist_id, entries }`, `playlist_id` `None` on
a dry run), each item or playlist not imported and why
(`PlexUnmapped { playlist, title, reason }`; `title` `None` for a
playlist none of whose items are here), and Plex servers that could not
be read. Nothing is synced afterwards, and importing twice makes the
playlists twice. Without a linked Plex account it is `NotFound`; a
portable user has none (`NotForPortableUsers`).

### Pinned

Pins are per user, kept by the server, in the order the user sets:
`PinPlaylist { id, position }` pins at `position` (0 first) or moves a
pinned one there. A pinned playlist that leaves the user's sight
(unshared from them, made personal again, deleted) leaves their Pinned,
and `ListPlaylists` carries a `PinNote { playlist_id, name, reason }`
(`unshared` or `deleted`) until a client of theirs sends
`DismissPinNotes`: once per user, not per device. Whoever deletes a
playlist gets no note for it.

### Item details

`Item` carries `playlists: [PlaylistRef { id, name, owner_kind,
builtin, owner_name, artwork }]`: the playlists the user sees that hold
a movie, episode or track itself, any of a season's or show's episodes,
or any of an album's or artist's tracks; empty when none does.

An album's `children` come in the order it plays: by disc, then by
track number, whatever order its Plex or its paired server listed them
in (since 0.18.1). A track with no disc counts as disc 1; one with no
number comes after the numbered ones on its disc; ties keep the
catalog's order. A client plays them as given.

### Events

To a connection, for each user it has made a request as on that
connection (from the first such request until it closes):

- `PlaylistChanged { id, revision }`: a playlist the user sees was made
  or changed (entries, name, kinds, sharing). Read it again if shown.
- `PlaylistGone { id }`: a playlist the user saw is no longer theirs to
  see: deleted, or unshared from them.
- `PinsChanged`: the user's Pinned or its notes changed, here, on
  another device, or by another user's change. `ListPlaylists` again.

For music offline (see "Music offline"), a connection is also sent:

- `LikedChanged` (no fields): the user liked or unliked a track, here
  or on another device (PX-51). Only to the user's own connections,
  while a session of theirs on the connection is live; a device that
  downloaded Liked asks `MusicDownloadChanges` again. A
  peer that does not know it reads it as an unknown event and ignores
  it.

An app that missed events (it was not connected) reads what it shows
again on connecting.

### SDK

The calls are `Session::playlists`, `playlist`, `create_playlist`, `update_playlist`
(`PlaylistUpdate`), `edit_playlist`, `delete_playlist`, `pin_playlist`,
`unpin_playlist`, `dismiss_pin_notes`, `play_playlist`,
`next_in_playlist` and `import_plex_playlists`; `ItemDetail::playlists`
lists an item's playlists. Refusals are typed:
`SdkError::PlaylistReadOnly`, `KindNotAllowed { kind }` and
`PlaylistConflict { revision }`. `Client::playlist_events()` gives every
`PlaylistEvent { server, change }` the servers tell, `change` one of
`Changed { id, revision }`, `Gone { id }` and `PinsChanged`.

## Sharing by name

An app shares a playlist by picking a person, not by typing a user id,
and shows who it is shared with and whose it is.

- `ListShareCandidates { id, query, offset, limit }` answers
  `ShareCandidates(ShareCandidatePage { candidates, offset, total })`:
  a page of at most 200 of whom playlist `id` can be shared with,
  ordered by display name in any case. Each is `ShareCandidate {
  user_id, display_name, username, kind }`: `user_id` as
  `PlaylistShare::user_id` takes it, `username` an account's (left out
  for a portable user), `kind` `local` or `portable`. They are every
  enabled account here and every portable user granted access, but the
  session user. A `query` keeps those whose display name or username
  holds it, in any case; an empty one keeps everyone. `total` counts
  every match. Only whoever manages the playlist asks: anyone else who
  sees it gets `PlaylistReadOnly`, one who does not `NotFound`.
- Each `PlaylistShare` a manager is shown carries `display_name` and
  `kind`. Someone no longer here (a deleted account, a revoked grant)
  is listed by `user_id` alone. A disabled account is still named.
- `PlaylistSummary` carries `owner_name`, what its owner is shown as,
  so a row can say whose it is; `None` for an owner no longer here. So
  does each `PlaylistRef` in an item's `playlists`, so an item's page
  can say whose a playlist holding it is.

A request reads only `user_id` and `can_edit` of a share, and sends
`display_name` and `kind` as `null`; the names are the server's to say.

SDK: `Session::share_candidates(id, query, offset, limit)` returns the
`ShareCandidatePage` (`PlaylistReadOnly` for a non-manager);
`PlaylistShare::new(user_id, can_edit)` makes a share to send.

## The next episode

With feature `spoolframe:october-2026` on for the connection (both
sides named it), a client asks the server what plays after an episode,
and where a show's Continue goes, rather than walking the show itself.
On a connection without it, both are `unsupported`. The names are
fixed.

```json
{"type": "next_episode", "item": "plex:episode:212",
 "mode": "in_order", "specials": false}
{"type": "show_next", "show": "plex:show:100"}
```

Both are answered `{"type": "next_episode", "item": Item | null}`, the
item filled with the user's watch state as `Item`'s children are.

- `next_episode`: `mode` `in_order` is the episode right after `item`
  in the show's order, across seasons; `first_unwatched` the first
  after it the user has not watched. Specials (season 0) are in the
  order only when `specials`, and then first, as a show lists its
  seasons; without them a special has nothing after it. `null` at the
  show's end. `item` must be an episode: anything else is
  `invalid_input`.
- `show_next`: the show's first episode in progress, else its first
  the user has not watched, specials left out; `null` once every one
  is watched. `show` must be a show.

An episode the user may not see is `null`. Both are reads, retried on a
new connection as any read is.

SDK: `session.feature::<October2026>()` gives `On<October2026>`
(`FeatureOff` without the feature), whose `next_episode(&item, mode,
specials)` and `show_next(&show)` return `Option<Item>`.

## When an item was last viewed

`last_viewed_at`, Unix seconds, is in an item's `PlaybackState`, filled
on Home's `continue_watching` and `next_up` items, and on `Item`'s item
and children. It is when the user's watch state on the item was last saved:
a progress report from any device of theirs, a mark as watched or
unwatched, or a view synced from Plex at Plex's time. Another user's
viewing never moves it. It is `null` for an item never viewed, and
everywhere else.
What it is for: showing only what was watched lately (the Apple TV's
Top Shelf, the last 48 hours), across the user's devices.

## Play history

PX-52. The server keeps every play, whichever client made it: a play
opens at `StartPlayback`, moves on with each
`UpdatePlaybackProgress`, and closes at `StopPlayback`, or when the
playback ends otherwise (it expires, an admin stops it, its session
ends). Tracks are played like films: a track's `UpdatePlaybackProgress`
is `Done`, not `NotFound`, and is kept as its play only; a track has no
resume position and is never in Continue watching. Plays are written in
the background: no reply waits for one, and one that cannot be written
fails no request.

A play counts when:

- a track has played for half its length or 4 minutes, whichever comes
  first (4 minutes when its length is not known), in a play that
  started before that point;
- a film or an episode reached the point its watch state calls watched
  (its credits that run to the end, else 95% of its length), in a play
  that started before that point and played something, and at least
  half of the stretch the play covered, from where it started to where
  it got, was played.

So a track or a film stopped past that point and resumed in a new
playback has counted once, and the resumed play does not count again.

Time played is measured by the server, not taken from the position:
between two reports, what the position moved by, never more than the
time that passed, and never more than 30 s for one report. Paused,
nothing is added, nor by a seek either way; seeking to the end and
stopping is not a play. While playing, report progress every 10 s: a
report after a longer silence is credited at most 30 s, whatever the
position moved by. A play that does not
count is kept as history, and counts nowhere below.

An item's `PlaybackState` carries, filled on `Item`'s item and
children (an album's tracks) and on Recently played's items:

- `play_count`: the user's counted plays of it, from any device; 0 when
  none, and elsewhere;
- `last_played_at`: Unix seconds, when the latest of them ended; `null`
  when never, and elsewhere.

`RecentlyPlayed { kinds, offset, limit }` answers `Items { items, total
}`: the session user's items, each once, by their latest counted play,
newest first, a page from `offset` of at most `limit` (500), and how
many there are. `kinds` (the `Kinds` playlists use: `movies`,
`episodes`, `tracks`) keeps only those ticked; `null` keeps every kind,
and kinds that tick none list nothing. An item gone from the library is
left out of the page. Another user's plays never show or count.

Plays are per user and follow an item to a new id by its external ids,
as watch state does. A portable user's plays go when they leave the
server; a local user who leaves is set aside with their plays, as with
the rest of their data.

SDK: `Session::recently_played(kinds, offset, limit)` returns an
`ItemsPage`; the fields arrive on `ItemDetail.item` and `children`.

### The recently played row

Home's "Recently played" is one row that mixes every kind: films,
shows and music. Each user chooses how each kind shows in it.

**The setting changes only what the row shows.** Every play is recorded
and counted whatever it says: `play_count`, `last_played_at`,
`RecentlyPlayed` and the admin's history are the same with every kind
hidden.

#### Where a track was started

The client says where it started a track with `source` on
`StartPlayback`, and on each `OfflinePlay` of `SyncOfflinePlays`. Left
out, the play has no source. The field needs no feature: a server that
does not know it ignores it. A `PlaySource` is tagged by `kind`:

| `kind` | Fields | When |
|---|---|---|
| `album` | `id`, the album's MediaId | Playing an album, in order or shuffled |
| `playlist` | `id`, the playlist's | Playing a playlist, Liked and All included |
| `queued` | none | "Play next" or "Add to queue" |

A kind the server does not know is kept as no source.

#### The row

With feature `spoolframe:recently-played-row`, `RecentlyPlayedRow {
limit }` answers `RecentlyPlayedRow { cards }`: at most `limit` (50)
cards, newest first. Each card is listed once, at its latest counted
play. A card is tagged by `type`:

| `type` | Carries |
|---|---|
| `movie` | `movie` |
| `show` | `show` |
| `season` | `season` |
| `episode` | `episode` |
| `album` | `album` |
| `playlist` | `playlist`, a `PlaylistSummary` |
| `track` | `track` |

A film, an episode or a track has its watch state, `play_count` and
`last_played_at` filled. A client leaves out a `type` it does not know.
An item the catalog does not serve the user now is left out, so a row
may have fewer cards than `limit`.

#### The setting

`RecentlyPlayedPreferences` answers `RecentlyPlayedPreferences {
preferences }`, the defaults when the user set none.
`SetRecentlyPlayedPreferences { preferences }` answers `Done`. The
setting is kept on the server for every device of the user's. It has
three fields:

`music`:

- `sources`, the default: by where each play was started. A play from a
  playlist shows the playlist. A play from an album, or with no source
  (every play from before 0.17.5), shows the album. A track queued by
  hand shows the track. A play from a playlist the user no longer sees
  shows its album.
- `tracks`: each track played is its own card.
- `albums`: each track played folds into its album card, whatever its
  source.
- `hidden`: no music in the row.

`shows`:

- `show`: one card for the show, at its latest episode played.
- `season`: one card for each season played.
- `episode`, the default: each episode played is its own card.
- `hidden`: no shows in the row.

`movies`:

- `movie`, the default: each film played is its own card.
- `hidden`: no films in the row.

`hidden` hides only that kind; the other kinds stay in the row. **When
all three are hidden, the answer is empty, and the app shows no row.**
A value the client does not know reads as that field's default.

#### SDK

- `PlaybackOptions::source` says where a playback was started. Use
  `PlaylistCursor::source()` for a playlist the server plays, and
  `PlayQueue::current_source()` for the app's own queue: `queued` for an
  item added by hand, else the context's playlist
  (`set_context_playlist`), else its album.
- `Downloads::record_play_from(key, played, source)` does the same for
  a play made offline.
- On `On<RecentlyPlayedRow>`: `recently_played_row(limit)`,
  `recently_played_preferences()` and
  `set_recently_played_preferences(preferences)`. Setting them clears
  Home from the catalog cache.
- `recently_played` and `recently_played_albums` are unchanged. Without
  the feature, an app builds its row from them as before.

FFI: an optional `source` on `play`, `open_playback` and
`record_offline_play`, and `SpoolSession.recently_played_row()` for the
calls. The web profile page's Playback card sets the same three
fields, as Music, Shows and Movies under "Recently played".

## Sorting and filtering a library

`Items` takes two more fields, both optional and left out when not
used:

```json
{"type": "items", "library": "plex:1", "offset": 0, "limit": 50,
 "sort": {"key": "added", "descending": true},
 "filter": {"watched": ["unwatched", "in_progress"],
            "genres": ["Drama", "Comedy"],
            "year_from": 1990, "year_to": 1999,
            "resolutions": ["4k", "1080p"],
            "dynamic_ranges": ["hdr"],
            "content_ratings": ["PG-13", "R"]}}
```

Without either, a library is ordered as it always was, by title, and
every item is listed. They are part of the base protocol; what each
library can be sorted and filtered by is
the library's to say (`ItemFilterValues`, below).

`sort.key` is one of:

- `title`: the sort title, a leading "The", "A" or "An" set aside, as
  Plex's `titleSort`;
- `released`: the day it came out;
- `added`: when this server's catalog got it; a show, when its latest
  episode was;
- `last_played`: the session user's own watch state, when it last
  changed (`last_viewed_at`); a show by its latest episode's;
- `rating`: the critic rating; `audience_rating`: the audience rating;
- `duration`: a movie's running time;
- `size`: a movie's file size.

`descending` is `false` when left out. An item with no value for the
key (never played, no rating, no release date) comes last both ways.
Items equal by the key are ordered by sort title A to Z, then by id,
so a page never repeats or skips one.

Each part of `filter` is optional; the parts combine with AND, and the
values within one part with OR. An empty list keeps everything:

- `watched`: `unwatched`, `in_progress`, `watched`, by the session
  user's watch state, never another user's. A movie is watched once
  marked or played to the end, in progress once played past its first
  minutes. A show is watched when every episode is, in progress when
  some episode is watched or in progress, unwatched when none is.
- `genres`: by name, case aside, as `ItemFilterValues` lists them.
- `year_from`, `year_to`: inclusive; a decade is `1990` to `1999`.
- `resolutions`: `4k`, `1080p`, `720p`, `sd`.
- `dynamic_ranges`: `sdr`, `hdr` (any HDR, Dolby Vision included),
  `dolby_vision`.
- `content_ratings`: as the catalog has them, case aside.

An item with no value for a part asked for (no year, no resolution) is
not kept. `total` counts the items the filter keeps.

`ItemFilterValues { library }` answers `ItemFilterValues { values }`:
what the library's top-level items have to filter by, and what it
applies. Each list holds `{"value": …, "count": …}`; `count` is left out
where it is not cheap to say.

```json
{"genres": [{"value": "Drama", "count": 412}],
 "years": [{"value": 2024, "count": 31}],
 "content_ratings": [{"value": "PG-13", "count": 120}],
 "resolutions": [{"value": "4k", "count": 80}],
 "dynamic_ranges": [{"value": "sdr", "count": 900}, {"value": "hdr", "count": 75}],
 "sorts": ["title", "released", "added", "last_played", "rating", "audience_rating", "duration"],
 "filters": ["watched", "genres", "years", "content_ratings", "resolutions", "dynamic_ranges"]}
```

`sorts` are the keys the library orders by, `filters` the parts it
applies, and `dynamic_ranges` the ranges it can be filtered by. An app
builds its controls from them and offers nothing else: a key, a part or
a range not listed is `InvalidInput` in `Items`, as is a value this
build does not know (a newer client's key), a list of more than 64
values, a text of more than 128 characters, or `year_from` after
`year_to`. Values a newer server lists that the app does not know read
as `unknown`; an app leaves them out.

What each library has:

| | Movies | TV | Music |
|---|---|---|---|
| This server's own (Plex) | every sort but `size`; every filter part; ranges `sdr`, `hdr`, and `dolby_vision` where the PMS filters by it | sorts `title`, `released`, `added`, `last_played`, `rating`, `audience_rating`; `watched`, `genres`, `years`, `content_ratings` | sorts `title`, `added`; `genres` |
| A paired server's (`fed:`) | every sort; every filter part and range | as this server's | as this server's |

This server's own libraries are read from Plex at each request, as a
plain `Items` is: they are as live as Plex is, and Plex sorts and
filters them by its own parameters. What a library offers is what its
PMS lists for the section (`/library/sections/{key}/sorts` and
`/filters`), so a PMS from before the `dovi` filter offers no
`dolby_vision`: a PMS ignores a filter it does not know and would answer
every item. No PMS sorts by file size. Plex orders a few films by a
length other than the one it lists (one with several versions); that
order is what is listed. Genres, years and content ratings come without
counts. The `watched` filter and the `last_played` sort are the
server's own: it reads the library's whole order from Plex (only each
item's key) and keeps it for a minute per user, library, sort and
filter, or until that user's watch state changes, so the first page of
such a listing of a large library takes longer than the next: about
0.15 ms an item against a PMS on the LAN.

A paired server's library is sorted and filtered in its cache here,
including while that server is offline, and is as fresh as its last
sync. The sort title, release day, added date, ratings, file size,
resolution, range and every genre of a movie come from the paired
server with each item; one running an older build sends none of them,
and its items have no value for them until its next sync after it is
upgraded (that sync sends every item once more): they are listed last
by them and not kept by those filters. What the cache had before this
server was upgraded keeps its title, length, content rating, year,
genres and a movie's release day. On a paired server's TV library,
`added` is when the show was added there, not its latest episode; a
show is watched when every episode cached here is. The `watched` filter
and `last_played` sort are joined in the same query as the rest: no
walk, no first-page cost. A page of a 300,000-film cache takes about
25 ms by any key, and about 200 ms with a genre and a decade asked for.

SDK: `Session::items_sorted(library, offset, limit, sort, filter)`
returns an `ItemsPage`, and `Session::item_filter_values(library)` the
`ItemFilterValues`.

### Merging libraries

An app that shows one Movies, TV Shows or Music list from several
servers pages each server's library and merges the pages itself. To
order them as one and show a title two servers have once, every item
but a season carries what the sort keys order by in `merge`, wherever
the server lists it (library pages, search, Home's rows, an item's own
read):

```json
{"type": "movie", "id": "plex:movie:11", "title": "Alien", …,
 "merge": {"added_at": 1700000000, "rating_tenths": 98,
           "audience_rating_tenths": 94, "size": 4100000000,
           "external_ids": ["plex://movie/…", "imdb://tt0078748", "tmdb://348"]}}
```

| Field of `merge` | Plex gives it on | What |
|---|---|---|
| `added_at` | movie, show, episode, artist, album, track | Unix seconds: when the catalog added it, as `added` orders by. A show's is Plex's date for the show. |
| `rating_tenths`, `audience_rating_tenths` | movie, show, episode | 0 to 100: the ratings `rating` and `audience_rating` order by, in tenths (7.9 is 79). |
| `rating_source`, `audience_rating_source` | movie, show, episode | Whose each rating is ([rating sources](#rating-sources)); only with `spoolframe:rating-sources`. |
| `size` | movie, episode, track | Bytes: its first version's first file, as `size` orders by. |
| `external_ids` | movie, show, episode, artist, album, track | Its stable ids as `scheme://id`: Plex's own (`plex://movie/…`) wherever it is listed, and its agents' (`imdb://tt0078748`, `tmdb://348`, `tvdb://…`, `mbid://…` for music) on library pages, search, Home's recently added and an item's own read. Two servers' copies of a title share some of them where both catalogs matched it. |

Each field is left out when the catalog has none, and `merge` when it
has none of them; an older server sends none. A paired server's (`fed:`) film, show or artist carries the
added date, ratings and size it sent; its other items carry only the
external ids. `total` on a page already counts what the filter keeps,
for "37 of 412".

### Rating sources

With feature `spoolframe:rating-sources`, each rating in `merge` says
whose it is, so an app shows "Tomatometer 92%" with the right logo
rather than a bare number. `rating_source` is the critic rating's and
`audience_rating_source` the audience rating's:

```json
"rating_source": {"provider": "rotten_tomatoes", "state": "certified_fresh",
                  "image": "rottentomatoes://image.rating.certified"}
```

- `provider`: `rotten_tomatoes`, `imdb`, `tmdb`, or `unknown` for one
  this build does not know.
- `state`: Rotten Tomatoes' verdict, left out for other providers.
  `fresh`, `certified_fresh` or `rotten` for the critics; `upright` or
  `spilled` for the audience; `unknown` for one this build does not
  know.
- `image`: the catalog's own name for the image, as Plex gives it in
  `ratingImage` and `audienceRatingImage`. Use it to tell apart what
  `unknown` covers.

| Plex image | `provider` | `state` |
|---|---|---|
| `rottentomatoes://image.rating.ripe` | `rotten_tomatoes` | `fresh` |
| `rottentomatoes://image.rating.certified` | `rotten_tomatoes` | `certified_fresh` |
| `rottentomatoes://image.rating.rotten` | `rotten_tomatoes` | `rotten` |
| `rottentomatoes://image.rating.upright` | `rotten_tomatoes` | `upright` |
| `rottentomatoes://image.rating.spilled` | `rotten_tomatoes` | `spilled` |
| `imdb://image.rating` | `imdb` | none |
| `themoviedb://image.rating` | `tmdb` | none |

A source is sent only with its rating. Rotten Tomatoes' rating reads
as a percentage: Plex gives it out of 10, so `rating_tenths` 92 is
"92%". IMDb's and TMDB's read out of 10: 79 is "7.9".

These reply fields are gated by a feature, as a show's `show_type` is
([show types](#show-types)). To a connection without the feature the
server leaves both fields out, and still sends the ratings. A paired server's item carries the sources that server
sent.

SDK: the types are re-exported (`RatingSource`, `RatingProvider`,
`RatingState`, `RatingScale`). `RatingSource::display(tenths)` gives
"92%" or "7.9", and `scale()` says which. FFI: the same records and
enums; Swift and Kotlin call `ratingDisplay(tenths:)` and
`ratingScale()` on a `RatingSource`.

## Meta libraries

With feature `spoolframe:meta-libraries`, `libraries` lists Movies,
Shows and Music (`meta:movies`, `meta:shows`, `meta:music`), each with
its `sources`: the libraries of its kind on this server the person may
see, each with its `title` and the `server` (Plex server) it is on.
`items`, `item_filter_values` and a search scoped to one take the
`meta:` id and merge its sources. Paired servers' libraries are still
their own rows in `libraries`.

### Filtering by source

`ItemFilter.sources` keeps a meta library's items from any of the
sources it names, OR'd as `genres` are. A meta library's
`item_filter_values` offers the `sources` part and lists the
`sources` to choose from, each as `Library.sources` has it:

```json
{"type": "items", "library": "meta:movies", "offset": 0, "limit": 50,
 "filter": {"sources": ["plex:2", "plex:cabin:2"]}}
```

A source not in the library, or one the person may not see, keeps
nothing: the page is empty, not an error. A request names at most 64,
as any part of a filter; the sources a scope takes in have no limit. Any other library does not
offer the part, and a filter naming it there is `invalid_input`. A
request whose filter names `sources` (or `scope`) needs the feature, as
a `meta:` id does.

### Scope: Home, Federated and All

With `federation` named too, a meta library's `ItemFilter.scope` takes
in paired servers' libraries of its kind:

| `scope` | Sources |
|---|---|
| `home` (or left out) | This server's own, as ever. Every library opens in it. |
| `federated` | The paired servers' libraries of its kind only. |
| `all` | Both. |

`total` follows the scope ("648 films from all your servers"). A paired
server's item keeps its `fed:` id, whose origin is the server badge an
app shows. `item_filter_values` takes the scope as a field of its own,
`{"type": "item_filter_values", "library": "meta:movies", "scope":
"all"}`, and then lists the paired servers' libraries among its
`sources` (each `server` the paired server's name), and offers the
`scope` part. `federated` and `all` without `federation` named, or for
an account that is not this server's own (a guest), are
`invalid_input`. A paired server's library row has neither scope nor
Source part.

### Offline sources

A page of a meta library that leaves out a source because its server
cannot be reached names it in `unavailable_sources`, as
`Library.sources` has it, for "Kids (Cabin) is offline. Some items are
missing.":

```json
{"type": "items", "items": […], "total": 374,
 "unavailable_sources": [{"id": "plex:cabin:2", "title": "Kids", "server": "Cabin"}]}
```

It is left out when empty. Only sources the page asked are named: a
Source filter that leaves the offline one out names nothing. Any other
error from a source fails the page. A walk that left a source out is
kept only about 5 seconds, with what it left out, so the pages after
the first neither wait out the server nor stop naming it, and one back
up is soon asked again.

### Show types

A show's type says how an app lists its episodes. An admin sets it per
show (admin API `showType` and `showTypeSet`, CLI `show type`, the web's
show page); it is kept by the show's id. `item` gives it on a show as
`show_type`, only with the feature; Regular until set.

| `show_type` | Listed |
|---|---|
| `regular` | By season and episode. |
| `periodic` | By air date, a tab per year, newest first. |
| `anime` | By season, with a "Seasons \| Absolute order" switch. |

Each person's order for a show is kept on the server, `seasons` until
they choose:

```json
{"type": "episode_order", "show": "plex:show:100"}
{"type": "set_episode_order", "show": "plex:show:100", "order": "absolute"}
```

`episode_order` is answered `{"type": "episode_order", "order":
"seasons"}`, `set_episode_order` `done`. `show_episodes` lists every
episode of a show, specials too, filled with the user's watch state,
the absolute number of each regular one, and the user's `order` for
the show, so a show's page needs one request:

```json
{"type": "show_episodes", "show": "plex:show:100"}
{"type": "show_episodes", "episodes": [Item, …],
 "absolute": [{"episode": "plex:episode:211", "number": 1}, …],
 "numbered_by": "counted", "order": "seasons"}
```

`numbered_by` is `plex` when Plex numbers every regular episode itself
(`absoluteIndex`, for a show it orders absolutely), none of them 0 and
no number twice; else `counted`: one running number from 1 across the
regular seasons in order, specials left out. The two are never mixed.
Counted numbers are by position: a season missing from the library, or
one file holding two episodes, moves every number after it. An item that is not a show, or an
order this build does not know, is `invalid_input`. All three are safe
to send again.

SDK: `On<MetaLibraries>` (`Session::feature`) has `episode_order`,
`set_episode_order` and `show_episodes`; `ItemDetail.show_type`; and
`ItemsPage.unavailable_sources`. `item_filter_values_in(library,
scope)` asks a scope's values. FFI: `SpoolSession.meta_libraries()`
gives `MetaLibrariesApi`, `None` with the feature off; and
`item_filter_values_in`.

## Search groups

`Search` answers a top match and a group per kind (P3-09); the server
and the SDK's offline search group by the same rules
(`spoolframe_protocol::search_rank`). In the `all` scope episodes are
quiet: at most three are listed, last, and an episode whose show is
listed in the shows group is left out and counted in that group's
`hidden` ("2 from Severance are under the show"). The top match is in
no group, so a show that is the top match does not hide its episodes:
they are listed. A group is returned only with an item or a person in
it; one emptied by the top match or by `hidden` is left out. A "See
all" (`kind`) returns its group even when empty.

## Liked and All

PX-43. Every user has two built-in music playlists, made the first time they
are needed, and listed first by `ListPlaylists`, Liked then All, while
a music library is served. Each `PlaylistSummary` (and each item's
`PlaylistRef`) says which with `builtin: liked | all`; one a user made
has none.

- Liked holds the tracks the user liked, newest first. Its owner moves
  and removes its entries with `EditPlaylist`; an `Add` there is
  `InvalidInput`, as a track gets in by being liked.
- All is every track the user may see, worked out from a list of the
  library, never stored. A read past a minute after that list was made
  is answered from it while the next is made: a newly scanned album is
  in All from the read after. It is read-only (`PlaylistReadOnly`). Its entry ids are its
  tracks' (the same for the same track, at 2^62 and above), so a place
  and a shuffled round survive a scan; its `playable` is its `total`, as
  its files are looked at only as they are listed and played.
- Neither is renamed, re-kinded, shared or deleted (`can_manage` is
  false: `PlaylistReadOnly`). Both play, pin and resume as any playlist.

| Request | Reply |
|---|---|
| `Like { items }` | `PlaylistInfo` (Liked) |
| `Unlike { items }` | `PlaylistInfo` (Liked) |

`items` are 1 to 100 track or album ids; anything else is
`KindNotAllowed { kind }`. `Like` puts each track not liked yet at the
top of Liked, an album's tracks in disc and track order; `Unlike` takes
a track out, or every track of an album, those it has now and those
liked from it before. Both are sent again on a new connection: liking
what is liked, or unliking what is not, changes nothing.

`Item` carries `liked` for a track (`all` or `none`) or an album
(`all`, `some` or `none`, by the tracks it has now, so a track added to
a liked album later makes its heart half), and for an album
`liked_children`, its tracks that are liked. A playlist's entries and
the entry playing (`PlaylistNext`) carry `liked: true` for a liked
track. Liked is among an album's or artist's `playlists` when it holds
one of its tracks; All never is.

An app shows Liked and All by their `builtin`, and offers no rename,
share or delete for them.

The SDK: `Session::like` and `Session::unlike` (both answer Liked's
`PlaylistSummary`); `ItemDetail::liked` and
`ItemDetail::liked_children` carry the hearts.

Plex's import (`ImportPlexPlaylists`) likes the tracks the user rated in
Plex, the last rated first, instead of making a playlist of them: in
`PlexImport` they are a `PlexImported` named "Liked", `entries` the
tracks newly liked.

## Playlist covers

PX-53. Every playlist has a picture, which
`PlaylistSummary` carries as `artwork`, an `ArtworkId` fetched on a
resource stream as any artwork is, at any `ArtworkSize`:

- a cover an editor uploaded (`custom_art: true`), the same for every
  user who sees the playlist;
- else a 2×2 mosaic of the first four different album covers or posters
  among its entries, in its order (a track brings its album's cover, an
  episode its season's poster, a film its poster), made by the server
  when asked and never stored as the cover: moving an entry into the
  first four changes it, and removing the cover brings it back;
- with one to three covers, the first alone; with none, a placeholder
  tile;
- Liked's and All's fixed tiles, a heart and "All", the same in every
  app. They take no cover.

`artwork` changes whenever the picture does, so a client may keep an
image under it. An uploaded cover is fetched only by who sees a playlist
that has it; `NotFound` for anyone else.

| Request | Reply | Who |
|---|---|---|
| `set_playlist_art { session, id, length }` (a resource stream) | `ready { length: 0, playlist_art { artwork } }` | its editors |
| `RemovePlaylistArt { id }` | `PlaylistInfo` | its editors |

The upload is `length` bytes of a JPEG, PNG, WebP or HEIC picture after
the request, on its own stream (see "Resource streams"), not in a frame.
Its editors are who may `EditPlaylist`: its owner, users it is shared
with to edit, admins for a server-wide one. In order, before a byte of
the picture is read:

- a playlist the user does not see: `NotFound`;
- one they see and may not edit, or Liked or All: `NotAllowed`;
- `length` over 20 MiB (`MAX_ART_BYTES`): `ImageTooLarge { max_bytes,
  max_pixels }`.

Then the server reads the picture, with no pause longer than a read's
stall limit, and its header: a picture of more than 40 megapixels
(`MAX_ART_PIXELS`) is `ImageTooLarge` before it is decoded, and anything
but the four formats `ImageUnreadable`. It is decoded by ffmpeg,
confined, on one thread, under a memory, CPU and time limit; a picture
that fails to decode, or hits a limit, is `ImageUnreadable`. What is
kept is the picture's centre square, at most 2048 pixels a side,
encoded again as JPEG by the server: no EXIF, GPS, colour profile or
other block of the file survives. The same picture uploaded twice is one
file. Every user who sees the playlist is sent `PlaylistChanged`.

`RemovePlaylistArt` takes the cover away (`NotAllowed` as above); one
without a cover is no change, and it is sent again on a new connection.
A cover's file goes when no playlist has it, also when its playlist is
deleted.

Plex's import brings a Plex playlist's own picture (its `thumb`), fetched
through the PMS's photo transcoder and taken as an upload; Plex's
composite of what a playlist holds is left, and the playlist gets the
mosaic.

The SDK: `Session::set_playlist_art(id, bytes)` uploads (`SdkError::NotAllowed`, `ImageTooLarge { max_bytes,
max_pixels }`, `ImageUnreadable`) and answers the new `ArtworkId`;
`Session::remove_playlist_art(id)` answers the `PlaylistSummary`.

## Up next in a playlist

What plays next in a playlist, without playing it, and the play
settings saved alone.

| Request | Reply | Who |
|---|---|---|
| `UpcomingInPlaylist { id, limit }` | `PlaylistUpcoming { entries }` | who sees it |
| `SetPlaylistSettings { id, shuffle, repeat, skip_watched }` | `Done` | who sees it |

`UpcomingInPlaylist` lists at most `limit` entries (100 at most;
`MAX_UPCOMING`) after the user's place, each a `PlaylistEntry` (its
`unavailable` always false): the first is what `NextInPlaylist` after
the place would give, and each one after is what it would give after the
one before. So it follows the shuffled round while shuffling, else the
playlist's order; it goes round from the start again with `repeat:
all`, and stops at the end otherwise; with `repeat: one` it is the
place's entry alone, which `NextInPlaylist` gives again and again.
Unavailable entries are passed, and with `skip_watched` watched ones, as
playing passes them. With no place (never played, or played to the end),
it starts at the top: what `PlayPlaylist` without `from` would play
first, and on from there. An entry added to the playlist while
shuffling gets its place in the round the first time either request or
playing sees it, so the list does not change between reads.

`SetPlaylistSettings` keeps the settings as `PlayPlaylist` would, and
plays nothing: the place stays, and so does the shuffled round while
shuffle stays on. Shuffle turned on shuffles anew, starting at the place
(or the top, with none), so the whole playlist is ahead; turned off, the
playlist's order, from the place. A client uses it for its shuffle and
repeat buttons, where `PlayPlaylist` would start playing.

Both are sent again on a new connection: the first is a read, the
second saves the same settings twice as once.

The SDK: `Session::upcoming_in_playlist(id, limit)` answers the
`Vec<PlaylistEntry>`, and `Session::set_playlist_settings(id,
settings)` takes a `PlaySettings`.

## Subtitle sync and offset

PX-03. An external text subtitle
(SRT, WebVTT, ASS or SSA beside the film) may be synced to the file, or
moved by a manual offset, for every user who plays the item. Embedded
tracks and picture subtitles (PGS, VobSub) are timed by the file and
are neither.

`Tracks` carries each such track's `timing`, a `SubtitleTiming`; every
other track's is `null`:

- `sync`, tagged by `state`: `original` (as the file has it: never
  synced, or put back), `syncing` (being synced or waiting its turn;
  served as it was meanwhile), `synced { offset_ms, factor_ppm, splits,
  score }` (served synced; `factor_ppm` is the frame-rate ratio in
  millionths, 1 000 000 for none; `splits` the places a cut moved it;
  `score` 0 to 100), `uncertain { score }` (the sync scored too low to
  trust, so the original timing is kept: show "sync uncertain"),
  `failed { reason }`, or `unknown` for a state this build does not
  know;
- `offset_ms`, added to every cue on top of the sync, positive later;
- `offset_by` and `offset_at`: who set the offset last, by display
  name, and when (Unix seconds); `null` while no one has.

What the server serves already has the timing, whatever the delivery
(`ReadSubtitle`, a subtitle converted or read as text, an HLS
rendition): a client never adds `offset_ms` itself.

| Request | Reply |
|---|---|
| `SyncSubtitle { id, track }` | `SubtitleTiming`, `syncing` |
| `UseOriginalSubtitleTiming { id, track }` | `SubtitleTiming` |
| `SetSubtitleOffset { id, track, offset_ms }` | `SubtitleTiming` |

`track` is the subtitle's place in `Tracks`' `subtitles`. Anyone who can
play the item may make each change. A track that is not an external
text subtitle, or an offset of more than ten minutes either way, is
`InvalidInput`; a track the item does not have is `NotFound`. All three
may be sent again on a new connection.

A sync runs in the background, one at a time on a server by default
(`subtitles.sync_at_once`), its work at idle priority. It aligns the
subtitle's cues to a text subtitle inside the file, in any language,
else to the speech in the file's default audio track, and fixes a shift,
a frame-rate stretch (23.976 against 25, say) and cut scenes together.
A sync of a track already syncing joins it. "Use original timing" sets
the sync aside for everyone and keeps the offset; `SetSubtitleOffset`
with 0 resets the offset.

`SubtitleTimingChanged { id, track, timing }` tells a connection that
asked for the item's `Tracks`, or played it, of every change to a
track's timing, by anyone, the sync's end included. A player showing
the track reads it again from offset 0: a `ReadSubtitle` with the
`version` of the file before answers `SubtitleChanged`. A playback goes
on as it is, and a direct playback's `ReadSubtitle` gives the new timing
whenever the playback began. A playback that converts the subtitle (to
WebVTT, or into its HLS rendition) has its text made when it starts: it
gets the new timing with `ChangeSubtitle` to the same track.

The SDK: `Session::sync_subtitle(id, track)`, `Session::use_original_subtitle_timing(id, track)` and
`Session::set_subtitle_offset(id, track, offset_ms)`, each answering the
`SubtitleTiming`; `Client::subtitle_timing_events()`, a
`SubtitleTimingEvent { server, id, track, timing }` per event.

## Subtitles from OpenSubtitles and SubDL

PX-02. The server searches the
subtitle sites its admin turned on, OpenSubtitles (opensubtitles.com),
SubDL (subdl.com) or both, for an item's subtitles and downloads one,
only when someone asks (OpenSubtitles with Spoolframe's built-in key,
SubDL with the admin's). Viewers do not pick the site: the admin does,
per server. A download becomes an external text track of the item for
every user on the server, and stays when its site is later turned off.
A server with no site turned on answers each request
`NoSubtitleSource`: hide "Find subtitles…".

| Request | Reply |
|---|---|
| `SearchSubtitles { id, language? }` | `SubtitleResults` (`SubtitleSearch`) |
| `DownloadSubtitle { id, result }` | `SubtitleDownloaded` |
| `RemoveSubtitleDownload { id, download }` | `Done` |

`SearchSubtitles` takes `language`, an ISO 639-1 code (`en`) or one with
a region (`pt-BR`); left out, the server searches each site's languages
its admin set. With both sites on, both are asked at once and their
results are one list. OpenSubtitles is searched by the file's
OpenSubtitles hash and the item's IMDb or TMDB id (an episode's own,
else its show's with the season and episode), or its title and year when
it has neither; SubDL by a film's IMDb or TMDB id, or an episode's
show's with the season and episode, else the title. Each site's answer
is kept a day per item and language: asking again costs nothing.
`SubtitleSearch` has the `languages` searched, the `results`, and
`sources`, how each site's part went, in the order the server asks
them: `{ "source": "subdl", "state": "found", "found": 12 }`, or
`quota_exhausted` (`resets_at?`), `rate_limited` (`retry_after_ms`),
`failed` (`message`, to show: the server's own words for what went
wrong, never the site's). A site that failed or ran out leaves the
other's results; only when every site failed is the search an error,
the first site's.

The `results` come best first: those found by the file's hash
(`hash_match`: made for this release; only OpenSubtitles finds by it),
then as the asking user's `TrackPreferences` say, then the rest by
rating and downloads; machine-translated and AI-made
ones (`origin`: `human`, `machine_translated`, `ai`) after people's;
ones removed before as bad (`rejected`) last. SubDL gives no rating nor
download count: its results come after rated or downloaded ones, in
SubDL's own order. Each `SubtitleResult` has the `id` to download,
opaque to a client (`opensubtitles:5338574`, `subdl:3172974-3188291`),
its `source` (`opensubtitles` or `subdl`: show "OpenSubtitles" or
"SubDL", and another as it is), its `release`, `language`, `format`
(`srt`, `ass`, `vtt`, when the site says), `fps_milli` (23 976 for
23.976 fps), `downloads` (0 from SubDL), `rating` (0 to 100, tenths of
the site's 0 to 10; `null` while unrated, and always from SubDL),
`hearing_impaired` (always `false` from SubDL, whose own flag is set on
nearly every file), `forced` (only the parts in another language, signs
and foreign lines: OpenSubtitles' `foreign_parts_only`; always `false`
from SubDL, which does not say),
and `downloaded` (downloading it again gives the same track).

The user's preferences order the results by `forced` first, then by
`hearing_impaired`. `subtitles.forced` is one of `prefer` (forced ones
first), `accept` (the default: forced ones after the rest), `avoid`
(none forced listed) or `only` (only forced ones listed). Playback
does not use it: `subtitles.mode` says when forced subtitles show.
`subtitles.sdh` works the same way for `hearing_impaired`: `prefer`,
`accept` (the default: plain ones first), `avoid` (no SDH listed) and
`only` (only SDH listed; in playback, no subtitles where there is no
SDH track). A build before `only` reads it as `accept`. `avoid` and
`only` leave out a hash match too, and every SubDL result is plain and
not forced.

`DownloadSubtitle` goes with an operation id, and a retry is answered as
the first was: a paired server's download asked again is counted again.
A server still does one sent without (an SDK before 0.22).

`DownloadSubtitle` names a `result` a search of the same item listed in
the last day, and downloads it from its site; another, or one of a site
since turned off, is `NotFound` (search again), and one that is no
result's id at all `InvalidInput`. SubDL sends a zip archive: the
server takes its one SRT, WebVTT or ASS file out (a season pack's, the
episode's, by its name: `S01E05`, `1x05`, `E05`, `- 05`; a pack with
several files and none named for the episode is `InvalidInput`). The file is made UTF-8 (its encoding detected: many are
CP-1251 or CP-1252) and checked to be SRT, WebVTT or ASS; another is
`InvalidInput`. `SubtitleDownloaded` has the new track's place in
`Tracks`' `subtitles` (`track`), the track itself (`subtitle`), and the
downloads left today: `account_remaining`, the server's account's at the
site, when the site says (OpenSubtitles does, SubDL does not), and
`user_remaining`, the user's own under the admin's daily limit, over
every site, `null` without one. The track is usable at once, delivered
as any external subtitle (`ReadSubtitle`, WebVTT, the HLS rendition).
One not found by the file's hash (every SubDL one) is synced in the
background (see "Subtitle sync and offset": `timing` says `syncing`, then
`synced` or `uncertain`), and a player showing it gets the synced
timing without a restart. The same result is never downloaded twice:
asking again answers the same track, at no cost (a paired server's
users' excepted, P8-07). A download counted and kept is never refused
for its track: the item's tracks are read in the same transaction that
keeps it, or removes one, and nothing is read after. Two downloads or
removals of one file at once give it its tracks one after the other,
so the last one's are what it has.

A downloaded track has `download` on `Tracks`, a `SubtitleDownload`:
its `id` (what `RemoveSubtitleDownload` names), `source` (the site's
id, `opensubtitles` or `subdl`), `release`, who downloaded it (`by`, a
display name) and when (`at`, Unix seconds), `hash_match`, `origin`,
and `can_remove`, whether the session's user may remove it. Its `title`
is the site's name. Clients label it, as "English (SubDL)".

`RemoveSubtitleDownload` takes the track away for everyone; its result
is then listed last in the item's searches, `rejected`. The user who
downloaded it or an admin may: anyone else gets `NotAllowed`. A download
already removed is `Done`.

Errors: `NoSubtitleSource` (no site turned on); `QuotaExhausted { whose,
resets_at?, site? }`, `whose` being `account` (the server's account at
site `site`, `opensubtitles` or `subdl`) or `user` (the user's own
daily limit, no `site`), `resets_at` when more may be downloaded, Unix
seconds; `NotAllowed` for a user an admin took downloading from (they
may still search); `RateLimited { retry_after_ms }` when the site asks
to wait; `Unavailable` when it cannot be reached. Searching and
downloading may be sent again on a new connection.

Every other track's `download` is `null`.

The SDK: `Session::search_subtitles(id, language)`,
`Session::download_subtitle(id, result)` and
`Session::remove_subtitle_download(id, download)`.

## Downloads

PX-38. A film or an episode is written
as one file for the device to keep and play with no server: in original
quality or in an optimized profile, with the tracks the user picks. An
iPhone, iPad or Mac (`Hello.platform` `ios` or `macos`) gets MP4, its
text subtitles as `mov_text`; the Linux app and the CLI (`linux`,
`cli`) get Matroska. Any other platform (`tvos`, `android`,
`android_tv`, `xbox`, `web`, a platform the
server does not know) gets `Unsupported` for every request and the
read, saying why. Anyone who can play the item may
download it; nothing expires, and no admin lists who downloaded what.

Tracks are named by their place in the item's `Tracks`: `audio[i]`,
`subtitles[i]`. The video is always in the file.

| Request | Reply |
|---|---|
| `DownloadOptions { id }` | `DownloadOptions { tracks, preferred, profiles, original, left_out }` |
| `PrepareDownload { id, source, tracks }` | `Download(DownloadInfo)` |
| `DownloadStatus { ids }` | `Downloads { downloads, gone }`: a `DownloadInfo` per id the user has, in order, and the others' ids |
| `CancelDownload { id }` | `Done` |
| `SyncOfflineWatch { device_now, entries }` | `OfflineWatchSynced { outcomes }` (see "Watching offline") |

`DownloadOptions` is what to show before downloading:

- `tracks`: the item's `Tracks`;
- `preferred`: the choice to tick first, always `{ type: chosen, audio,
  subtitles }`: the audio track playback would pick for the user, and
  one more in another of their audio languages when the file has one;
  every text subtitle in their subtitle languages (their audio
  languages when they set none), and the subtitle playback would pick;
- `profiles`: the optimized profiles' names, in the admin's order;
- `original`: what original quality with every track would be, tagged
  by `type`: `as_is` (the file itself, byte for byte), `remux` (another
  container, or subtitles beside the file to carry; nothing
  converted), or `convert { video, audio }` (the video converted when
  `video`, and the audio tracks at the places in `audio`). For a choice
  of tracks it is `convert` when the video is converted or a chosen
  audio track is in `audio`, else `remux`: the file as it is goes only
  with every track, and only when every subtitle goes into it as it is
  (one left out, or read as text, makes it a `remux`);
- `left_out`: the subtitles a download would leave out, each `{
  subtitle, reason }`, `reason` said to the user as it is: picture
  subtitles (PGS, VobSub) in an Apple file when the user's PX-13 choice
  (`TrackPreferences.subtitles.bitmap`, as `subtitles.ocr` resolves
  it) is `pictures`, or when it is `as_text` or `if_not_supported` and
  the server cannot read their language; subtitles that no file can carry
  (teletext, say). With `as_text` or `if_not_supported` (no device draws
  pictures from an MP4), picture subtitles are read as text into
  `mov_text`. They are never burned in.

`PrepareDownload`'s `source` is `{ type: original }` or `{ type:
profile, name }`; its `tracks` `{ type: all }` or `{ type: chosen,
audio, subtitles }` (order and repeats do not count). A source or
choice of a type the server does not know, a track the item does not
have, or an item that is not a film or an episode is `InvalidInput`; a
profile not there `NotFound { what }`. The reply is the download now: a
`DownloadInfo { id, state, file }`. The same user preparing the same
item, source and tracks gets the same `id`, ready at once when its file
is; two users' same request share one file. `file` is `{ container,
tracks: { audio, subtitles } }`: `matroska` or `mp4`, and the tracks the
file carries, by place, in the file's order after its video (a subtitle
left out is not there). `expected_size`, in `PrepareDownload`'s reply
alone, is about how many bytes the file will be, to show while it waits:
a film's or an episode's as `DownloadOptions`' estimate of its source
says, a track's its file's size, or the AAC rate over its length. It is
left out when the server cannot tell, and in `DownloadStatus`' replies;
`ready`'s `size` is the exact one.

What the device cannot play is converted in the server's copy pool,
which runs for downloads even with optimized versions off, and is kept
there for the next download. On an iPhone, a film's HEVC HDR10 video is
kept as it is and only its DTS becomes E-AC-3. A profile's download is
made from that profile's copy, which is made first when there is none.

A `DownloadState` is tagged by `type`:

- `waiting`: for its conversion's turn, for room in the download area,
  or for a place to write it;
- `converting { done_percent, eta_secs }`: its conversion is made, or
  its picture subtitles read as text; each `null` until known;
- `writing { done_percent }`: its file is written;
- `ready { size, sha256 }`: the file is whole, `size` bytes, with this
  SHA-256 (64 hex digits);
- `failed { reason }`: a conversion failed, the media file changed or
  is gone, or the file was removed a day after its last read. A file
  sent as it is is the media file itself: once that changes, the
  download fails (when it is read, or at the server's start) rather
  than send other bytes under its `size` and `sha256`.
  `PrepareDownload` again tries again, under the same `id`. `reason`
  is said to the user as it is; `cause`, tagged by `type`, is why, for
  the app to choose what to show: `server_stopped_converting` (the
  conversion failed, or the server stopped while preparing it),
  `source_missing` (the media file is gone or changed), `other`, or
  `unknown` for a cause this build does not know; read as `other` when
  left out, as a download the SDK kept before it has it.
  `no_space { needed_bytes }` and
  `network` are a device's own, never sent by a server;
- `unknown`: a state this build does not know.

`DownloadChanged { id, state }` tells each of the user's connections
as the state moves: once per percent of
progress or every 2 s, and at each change of `type`; no progress comes
after `ready` or `failed`. A connection is told while a session of the
user's on it is live: signed out there, or revoked, it is told no more. A conversion made
for the download is told at least as `converting { done_percent: 100 }`
however quickly it went. `DownloadStatus` asks for at most 500 ids.
Each is answered alone: `downloads` holds those the user has, in the
order asked, and `gone` (left out when empty) the ids they have not:
never theirs, cancelled, or no longer kept. A device treats a gone
download as cancelled on the server: preparing it again brings it
back, under the same id when the request is the same.

A ready file is read with the `download { session, id, offset,
length }` resource request: the header `download { size }` and at most
`length` (and 16 MiB) bytes from `offset`, fewer only at the end. Any
offset may be read, so a download broken off resumes where it stopped,
on a direct path or a relayed one. A read is not a playback: it takes no
playback slot and no place in the WAN uplink budget, and is no play. A
file being read is never removed; each read keeps it a day longer. An
id that is not the user's is `NotFound`; one not ready yet
`DownloadNotReady`.

`CancelDownload` drops the user's download: its file goes once no
download names it and no one reads it, and one being made stops. The
device sends it too once the file is whole and its SHA-256 matches,
which is how the server learns the download finished. An id that is not
the user's, or was cancelled, is `NotFound`.

### Watching offline

A device plays a download with no server, and keeps where it got to.
When it reaches the server again it sends what it kept:

| Request | Reply |
|---|---|
| `SyncOfflineWatch { device_now, entries }` | `OfflineWatchSynced { outcomes }`, one per entry, in order |

Each entry is an `OfflineWatch { id, position_ms, watched, at }`: a film
or an episode, where it stopped (`null` when only `watched` changed),
`watched` (`true` or `false` when it was marked so, else `null`), and
`at`, when, by the device's clock, in Unix seconds. `device_now` is the
device's clock as it sends them. The server sets the device's clock
right: an entry counts as of `server_now - (device_now - at)`, and no
later than now. It is written only when that is newer than the item's
state on the server, from any device: newest wins. With a position,
watched is judged by the server's own rules (the credits' start, else a
share of the length), as any progress is, or made so by `watched:
true`; `watched` alone marks the item, its progress starting over. The
progress throttle does not apply. A written entry counts as any progress
does: Home, Next up, the Plex mirror.

Each outcome is `applied` (written), `older` (the server's state is as
new or newer: show it), `not_tracked` (not a film or an episode, or not
on the server any more), or `unknown`. At most 500 entries; an entry
with neither a position nor `watched` is `InvalidInput`. Sent again, an
entry written once is `older`, so the request may be sent again on a new
connection. As the other requests, it needs a platform that downloads.

All five requests may be sent again on a new connection; a cancel sent
again answers `NotFound`.

### Music offline

PX-51. A track is downloaded with the same requests as a film, and two
more requests keep a device's music in step. The platforms are the
downloads' own.

| Request | Reply |
|---|---|
| `PrepareDownload { id: <track>, source, tracks }` | `Download(DownloadInfo)` |
| `DownloadOptions { id: <track> }` | `DownloadOptions { … }` |
| `MusicDownloadChanges { artists, playlists, liked, since }` | `MusicDownloadChanges { changes, cursor }` |
| `SyncOfflinePlays { device_now, plays, liked }` | `OfflinePlaysSynced { plays, liked }` |

A track's `source` is `{ type: original }` or `{ type: aac256 }`;
`tracks` is not read, and a profile is `InvalidInput`, as `aac256` is
for a film or an episode. In `original`:

- the file as it is, byte for byte, when the device plays it so: on an
  iPhone, iPad or Mac, AAC, ALAC, AC-3 and E-AC-3 in MP4, MP3 in MP3 or
  MP4, FLAC in FLAC or MP4; on Linux, every codec the server names
  (AAC, AC-3, E-AC-3, ALAC, FLAC, MP3, DTS, TrueHD, Opus, Vorbis, PCM)
  in MP4, FLAC, MP3, Ogg or Matroska;
- a codec the device plays in a container it does not is remuxed into
  one it does (FLAC, MP3, MP4 as `.m4a`, Ogg, or Matroska as `.mka`),
  nothing encoded;
- else converted: lossless (APE, WavPack, TTA, WMA Lossless, DSD, PCM
  on Apple, and the like) as ALAC in MP4 on Apple and as FLAC on Linux,
  sample for sample; lossy (WMA, say, or Opus and Vorbis on Apple) as
  AAC at 320 kbit/s in MP4.

`aac256` is AAC at 256 kbit/s in MP4, unless the file is lossy at about
256 kbit/s or less (its file's rate at most a tenth over): it is sent as
`original` would send it, as encoding it again only loses more. A
converted or remuxed file keeps the file's tags and its embedded cover
(none in Ogg). Conversions are made in the copy pool, one per device
class and quality, so a second device of the same class gets the same
file with nothing encoded. The reply's `file` is `{ container, tracks:
{ audio: [0], subtitles: [] } }`, `container` the file's: `mp4`,
`flac`, `mp3`, `ogg` or `matroska`. States, events, the `download`
read and `CancelDownload` are a film's.

`DownloadOptions` for a track gives its `tracks`, `preferred` `{ type:
chosen, audio: [0], subtitles: [] }`, no `profiles`, its `original`
(`as_is`, `remux`, or `convert { video: false, audio: [0] }`), and no
`left_out`.

`MusicDownloadChanges` asks what each thing the device follows holds
now: the `artists` (every album, those the library gains later
included), the `playlists` (by id; not All, which is `InvalidInput`)
and, with `liked`, the user's Liked. The reply has one `FollowedChange { followed, tracks }` per
artist, then per playlist, then Liked, in the order asked; `followed`
is `{ type: artist, id }`, `{ type: playlist, id }` or `{ type: liked
}`, and `tracks`:

- `{ type: tracks, tracks }`: every track it holds now, each once, in
  its order (an artist's albums oldest first, each in disc and track
  order); the device fetches those it has not and deletes those it has
  that are not here, unless another download covers them;
- `{ type: unchanged }`: the same tracks as at `since`;
- `{ type: gone }`: not on the server, or not the user's to see any
  more: the device drops the download;
- `unknown`: one this build does not know: ask again with no cursor.

Nothing on the server records what a device follows, and neither the
catalog nor the playlists keep a log of what left them, so a change is
the whole set, not what was added and removed. `cursor` is opaque: send
it as `since` next time (it carries a hash of each answer); with `since:
null`, or a cursor the server cannot read, every thing is `tracks`. It
keeps the hashes of things not asked about this time from `since`, and
drops a gone one's: one cursor serves every ask, of all the device
follows or of some, and an ask split in parts sends each part's cursor
with the next.
Only tracks the user may see are listed. An id that is not an artist is
`InvalidInput`; at most 100 artists and playlists together. The device
asks each time it reaches the server, and while connected: about a
playlist it downloaded on its `PlaylistChanged` or `PlaylistGone`, about
Liked on `LikedChanged` (both 2 s later, so a burst of edits is one
ask), and about every one every 15 minutes, for an artist's new albums.

`SyncOfflinePlays` sends what the device played and liked with no
server. `device_now` sets its clock right as in "Watching offline":
each `at` counts as of `server_now - (device_now - at)`, and no later
than now.

- Each play is an `OfflinePlay { track, at, played_ms }`: when it
  ended, by the device's clock, and how much was played. It is recorded
  as a play that ended then (path `offline`), counted by the server's
  rules for a track from `played_ms`, so play counts, last played and
  Recently played have it. A play is recorded once by its track, its
  device and its `at`: sent again, it is `applied` and nothing more is
  written.
- Each like is an `OfflineLike { track, liked, at }`: a heart set
  (`true`) or taken off (`false`) on the device. It is made only when
  newer than the track's last like or unlike on the server, from any
  device: newest wins.

The outcomes, one per play and one per like, in order, are as
`OfflineWatchSynced`'s: `applied`, `older` (a like the server has a
newer change for: show the server's), `not_tracked` (not a track, or
not on the server), or `unknown`. At most 500 plays and likes together.
Both requests may be sent again on a new connection.

## Download add-ons

With feature `spoolframe:download-addons` on for the connection (both
sides named it), a device adds subtitles and audio tracks to a download
it has, without fetching the film again. The name is not dated, by the
user's choice. On a connection without it, the three requests are
`unsupported`; so they are on a platform that has no downloads, as
`download_options` is, and for a paired server's item. The names are
fixed.

```json
{"type": "download_addon_options", "id": "plex:movie:42"}
{"type": "read_track_subtitle", "id": "plex:movie:42", "subtitle": 3,
 "offset": 0, "version": null}
{"type": "prepare_audio_addon", "id": "plex:movie:42", "audio": 1}
```

- `download_addon_options` is answered `{"type":
  "download_addon_options", "tracks": Tracks, "audio": [...],
  "subtitles": [...]}`: the item's tracks as `tracks` gives them, then
  one entry per audio track, `{"track": n, "size": bytes | null,
  "left_out": reason | null}`, and one per subtitle, `{"track": n,
  "left_out": reason | null}`. `size` is about how large the audio
  file is, `null` where the server cannot tell (a lossless track, or a
  film whose length is not known). `left_out` says, to the user as it
  is, why a track cannot be added: teletext or CEA-608 the server cannot
  read, pictures in a language it cannot read as text.
- `read_track_subtitle` reads one subtitle as WebVTT, outside any
  playback, in chunks as `read_subtitle` does, answered
  `subtitle_chunk` (`format` always `webvtt`): read from the end of each
  chunk with the first chunk's `version` until `total` bytes are read.
  A text track is converted; a subtitle file beside the film, or one
  downloaded from a subtitle site, is read as it is served, synced or
  offset. Pictures are read as text first, and the answer is
  `subtitle_not_ready` with `done_percent` until that is done: ask again
  in a few seconds.
- `prepare_audio_addon` is answered `download`: a download like any
  other, which `download_status`, `cancel_download`, the `download`
  read and `download_changed` all name. Its file is the one track: an
  M4A on an Apple device, a Matroska audio file on Linux. A codec the
  device plays is copied as it is; another is converted as a download's
  would be (E-AC-3, or AAC where the server has no E-AC-3 encoder), and
  shares the converted track with the film's download. The track's
  language is in the file. `file.container` is `mp4` or `matroska`, and
  `file.tracks.audio` names the one track.

Timing. A download's MP4 keeps the film's timestamps: a film whose
first frame is at 10 s (an MPEG-TS recording, a Matroska file with an
offset) is an MP4 whose tracks begin at 10 s, after an empty edit. The
audio add-on keeps them too, so it lines up with the film's own audio.
On an Apple device the WebVTT cues are on that timeline: moved later by
the film's start, so a cue the film's subtitle shows 2 s in is at 12 s.
On Linux, whose players count from a Matroska file's first frame, the
cues are as the film's subtitle has them.

All three are reads, retried on a new connection as any read is.

SDK: `session.feature::<DownloadAddons>()` gives `On<DownloadAddons>`
(`FeatureOff` without the feature), whose `download_addon_options(&id)`
answers the options and `read_track_subtitle(&id, subtitle)` the whole
WebVTT text, waiting while pictures are read. `Downloads::add_tracks(key,
&on, audio, subtitles)` adds them to a download kept on the device: each
subtitle is saved as WebVTT in the call; each audio track is queued for
the download manager, which fetches it as it does a film, going on from
the bytes kept after a cut or a restart, its SHA-256 checked. Asked again,
a failed or paused track goes on from what arrived. Pausing, resuming and
deleting the download do the same to its add-ons. They are kept in the
download's own directory, and go when it goes. `LocalDownload::addons`
lists them with their state, and `DownloadEvent::Changed` tells each
move. `LocalDownload::tracks_with_addons` lists, of each kind, the
file's tracks in its order, then the add-ons in the order added; each
names its place in the item's tracks.

## Sending diagnostics

With feature `spoolframe:diagnostics` on for the connection, an app
sends its playback log and what it runs on to the server, for the
server's admins to read (Settings › About › "Send diagnostics"). On a
connection without it the request is `unsupported`. Any signed-in user
may send one; a paired server's token may not. The names are fixed.

```json
{"type": "send_diagnostics", "report": {
  "device_model": "iPhone16,2", "os_name": "iOS", "os_version": "26.1",
  "app_name": "Spoolframe", "app_version": "1.4.0 (212)",
  "log": "…", "note": "It froze at the credits"}}
```

It is answered `{"type": "diagnostics_sent", "id": id}`, the id the
admin's pages show it under. `note` is what the user wrote, or `null`.

A request is one frame of at most 1 MiB, so a report has limits below
that, in bytes of UTF-8 (`spoolframe_protocol::diagnostics`): `log` at
most 960 KiB (983,040), `note` at most 8 KiB, and each name and
version at most 256. A report over any of them is refused whole,
`invalid_input` naming the part and its size; nothing is cut, so what
the admin reads is what the app sent. The app trims its own log,
keeping the newest lines.

A session sends one a minute. Another sooner is `rate_limited`, with
`retry_after_ms` until it may. The server keeps each device's newest 20
reports, none older than 30 days, with the user, the device's key and
name from its `Hello`, and when it arrived. It is not retried on a new
connection: a second would be a second report.

SDK: `session.feature::<Diagnostics>()` gives `On<Diagnostics>`, whose
`send_diagnostics(&report)` answers the id. A report over a limit is
`InvalidInput` before anything is sent. FFI: `SpoolSession::diagnostics()`
is `DiagnosticsApi`, `None` without the feature, with `send(report)`;
`diagnostics_log_limit()` is the log's limit.

Admins read them in the web UI's Server › Diagnostics, or with the admin
API's `admin.diagnosticsList` (newest first, no logs),
`admin.diagnostics(id)` and `admin.diagnosticsDelete(id)`;
`NO_SUCH_REPORT` for an id it does not keep.

## Portable identities

A portable user (§42–§49) is an Ed25519 root key the user holds on their
phone; its public key, 64 hex digits, is the `PortableUserId`. The root
never travels. What it signs does, and the formats are the protocol
crate's (`spoolframe_protocol::portable`), so any client can make and
check them.

Every signature is Ed25519 over a domain string (with its trailing NUL)
followed by fixed-width fields: keys and ids as their 32 bytes, integers
big-endian. There is one encoding of each value, so nothing needs
canonicalising. A verifier uses strict Ed25519 verification.

An identity may have more roots than the phrase root its id is: see
"Security key roots". Until then this section describes a phrase root.

### Device credential

The root's word that one device key may act as the user (§45). Each
device has its own Ed25519 key for this, apart from its Iroh endpoint
key.

```text
"spoolframe device credential v1\0"
user        32 bytes   the PortableUserId
device_key  32 bytes   the device's public key
serial      u64        larger for a later credential from one holder
issued_at   i64        Unix seconds
expires_at  i64        Unix seconds; required
```

signed by the root. In serde (JSON here):

```json
{"user": "ea4a…d22c", "device_key": "fd17…f618", "serial": 3,
 "issued_at": 1791504000, "expires_at": 1799280000,
 "signature": "9113…1308"}
```

Keys are 64 lowercase hex digits (either case is read), the signature
128. A credential is good at time `now` when the user's root signed it,
`issued_at <= now + 300` (five minutes of clock skew), `now <
expires_at`, and `expires_at - issued_at` is at most 90 days. Renewal is
a new credential for the same key with a larger serial. A verifier does
not read the serial beyond the signature: two credentials are told apart
by their device key. The SDK gives the issue time in milliseconds, or one
past the last serial it gave if that is larger, so two devices that hold
one root almost never give the same serial, and need no shared count.

### Identity state

The root's list of revoked device keys, each with when it was revoked
(§48):

```text
"spoolframe identity state v2\0"
user        32 bytes
revision    u64        higher is newer
issued_at   i64        Unix seconds; does not order states
count       u32        number of entries that follow
entries     sorted ascending by key, one per key, each:
  key         32 bytes
  revoked_at  i64      Unix seconds
```

```json
{"user": "ea4a…d22c", "revision": 2,
 "revoked": [{"key": "66be…473a", "revoked_at": 1791500400},
             {"key": "fd17…f618", "revoked_at": 1791417600}],
 "issued_at": 1791504000, "signature": "0185…da0d"}
```

The signature covers the set, so the order of `revoked` in the serde
form does not matter; a key listed twice counts once, at its earliest
`revoked_at`. There is no list of authorized keys: adding a device needs
no new state.

Revocation only grows. A verifier keeps the union of the entries of
every valid state it has seen for a user, older revisions included, at
each key's earliest `revoked_at`, and refuses any credential whose device
key is in that union. Separately it keeps the state of the highest
revision (at one revision, the lower digest; see "Rival states"), to
hand on to others. A later state from a second holder of the root that
did not know of a revocation cannot undo it.

A revocation lapses 90 days and 5 minutes (`REVOCATION_WINDOW`: the
longest credential plus the clock skew) after its `revoked_at`: no
credential issued before it can still hold, and a root issues none to a
key it has revoked. A verifier may drop lapsed entries from its union,
and a root leaves them out of the states it signs. A state may list at
most 1024 entries (`MAX_REVOKED`), so the limit bounds live revocations
only; a state with more is refused.

### Device proof

Possession of the device key, shown to one server:

```text
"spoolframe device proof v1\0"
server      32 bytes   the server's EndpointId, as the device dialled it
nonce       32 bytes   chosen by the server for this sign-in
```

signed by the device key the credential names. The server's id keeps a
proof from being replayed to another server, and the nonce from being
replayed to the same one.

### Signing in with a device credential

A device with a credential (from pairing, or the phone's own) signs in to
a server as the portable user (§58), by signing a device proof over the
server's nonce:

| Request | Reply |
|---|---|
| `{"type": "begin_portable_sign_in"}` | `{"type": "portable_sign_in_begun", "nonce": bytes(32), "expires_in_secs": 300}` |
| `{"type": "finish_portable_sign_in", "credential": {…}, "proof": "<128 hex>", "states": [{…}], "display_name": "Sam" or null}` | `LoggedIn`, `remembered: false` |

Both are pre-auth mutations, with an operation id, never sent again on a
new connection, and each draws on the sign-in budget of devices that are
not signed in, as `LoginPassword` does.

- The nonce is this device's (its endpoint), for 5 minutes, and the
  finish uses it up whatever it makes of it. Beginning again replaces
  it.
- The credential must hold now (its root's signature, its dates), its key
  must have signed the proof, and neither a state it carries nor one the
  server has seen may revoke the key.
- `states` are the identity's states the device has, at most 2
  (`MAX_SIGN_IN_STATES`), each the credential's own identity's and
  verified. The server keeps them only for an identity it knows (tied
  here, or with a live grant; for a redemption, once the grant is made):
  a stranger's are checked and dropped. A state it keeps that revokes a
  key ends every session that key opened, at once.
- Then, local first: an identity tied to an account here signs in as
  that account, a normal session (its PIN asked as usual) that counts as
  signed in long ago, so what needs a recent sign-in asks for a
  confirmation first. An untied identity with a grant here signs in as
  itself, a portable session. Any other gets nothing.

Every refusal is `InvalidCredentials`, counted as a wrong guess before
anything is checked, then `RateLimited`, and logged as a refused sign-in
(`portable credential refused`). Refusals keep nothing in the operation
pools.

A portable session lives as a device's does (renewed on use) while the
grant lasts, and never past the credential's expiry: an admin revoking
the grant (`admin.grantRevoke`) ends it at once, as does a state revoking
its key. The same holds for a tied account's session opened with a
credential. A revoked grant is kept as a tombstone: only an invite made
after the revocation brings the identity back.

For a portable session, `WhoAmI` answers `user_id: "portable:<id>"`,
`username` the id's 64 hex digits (what a device keeps the session by),
the name the grant has or the fingerprint as `display_name`,
`role: consumer`, no PIN, never locked, and an empty `portable`. It
browses, plays, and keeps watch state and track preferences of its own.
What only an account here has (password, PIN, passkeys, devices,
sessions, ties, approving sign-ins) is `NotForPortableUsers`;
`GetPlexLink` is `null`.

The admin API lists grants with `admin.grantList` (`{ id, fingerprint,
displayName, grantedAt, inviteId, liveSessions }`) and revokes one with
`admin.grantRevoke` (recent admin; `NO_SUCH_GRANT` for none). Grants are
not users: `userList` never shows them.

### Ties

A local account and a portable identity are one person once the identity
proves it to the server for that account. The tie is a link beside the
account: sessions, passkeys and watch state stay keyed on the local user,
and severing the tie removes only the link. An account ties to any
number of identities (two people sharing an account, or one moving to a
new identity), and one identity to at most one account on a server. A
server never holds the root, so a tie gives continued access, not
recovery.

The identity signs, with its root or with a device key:

```text
"spoolframe tie v1\0"
server      32 bytes   the server's EndpointId
nonce       32 bytes   from tie_challenge
user        32 bytes   the PortableUserId
length      u16        the local username's length in bytes
username    UTF-8      the local username
```

so a proof cannot be used on another server, again on this one, for
another identity, or for another account here. The SDK signs with the id
it dialled, never the one the challenge names.

| Request | Reply |
|---|---|
| `{"type": "tie_begin"}` | `{"type": "tie_challenge", "nonce": bytes(32), "server": bytes(32), "expires_in_secs": 300}` |
| `{"type": "tie_finish", "user": "<id>", "proof": {"type": "root", "signature": "<128 hex>"}}` | `Done` |
| `{"type": "tie_finish", "user": "<id>", "proof": {"type": "device", "credential": {…}, "signature": "<128 hex>"}}` | `Done` |
| `{"type": "untie", "user": "<id>"}` | `Done` |

Each needs a session that signed in within the last 10 minutes
(`RecentSignInRequired`). `TieBegin` is safe to retry; the other two are
mutations, with an operation id, never sent again on a new connection.

- The nonce belongs to the session that began it, for its user, for 5
  minutes. Beginning again replaces it; a user holds at most 4 across
  their sessions (the oldest goes). `TieFinish` uses it up whatever the
  proof: one that is not this session's, is used, or is over is
  `TieChallengeExpired`.
- A `root` proof is the root's signature. A `device` proof is a device
  key's, with a credential for `user` that holds now and whose key no
  identity state the server has seen revokes. Anything else is
  `InvalidCredentials`, logged as a refused sign-in (`tie proof
  refused`).
- A tied account ties another identity as it tied the first; its ties
  stay. An identity tied to this account already is `Done` and changes
  nothing: its first tie date and proof stand. An identity tied to
  another account here gets `PortableIdTaken`.
- `Untie { user }` severs the tie to `user` only. No tie to `user` on
  this account (none, or another account's) is `NotFound`. The account's
  other ties stay, and so do its sessions, those opened with `user`'s
  credential too.

`UserSummary.portable` (in the `WhoAmI` reply) lists the ties, oldest
first, each `{ "id": "<PortableUserId>", "tied_at": <unix secs>,
"last_used_at": <unix secs> | null }`. `last_used_at` is the last sign-in
with the identity's credential that landed in this account, `null` until
one. The list is empty for an account with none, and for a portable
user's own session, whose identity is its `user_id`.

The admin API shows the ties on `UserInfo.portable` (a list of `{ id,
fingerprint, tiedAt, lastUsedAt }`, oldest first) and severs one with
`admin.userUntie(username, id)` (recent admin) and `me.portableUntie(id)`
(recent sign-in); an identity the account is not tied to is
`NO_SUCH_LINK`. Neither ties: the web UI never holds the root.

### Pairing

A device acts as a portable user once that user's root has given it a
device credential (§45, §47). A TV has no camera, so it shows a QR code
and the user's phone, which holds the root, scans it. The credential
comes back over a direct Iroh connection between the two, on
`spoolframe/pair/1`. No Spoolframe server takes part.

Only a device whose owner allows it pairs: the device-local setting
"guest sign-ins" (`Portable::allow_guests`), off by default. Off, the
device shows no pairing code, and its endpoint does not accept
`spoolframe/pair/1`, so a pairing connection fails its handshake: the
device made no key and contacted nothing. The exception is a phone
sign-in's code (see [Signing in with a phone](#signing-in-with-a-phone)):
while that code shows, a guest is refused `not_allowed` instead. The same setting is meant to
gate every external principal, federated users included.

The QR code carries a link:

```text
spoolframe://pair?e=<endpoint id>&c=<code>&n=<name>&a=<ip:port>&r=<relay url>
```

- `e`: the device's `EndpointId`, 64 hex digits. Required.
- `c`: a one-time code, 32 random bytes as 43 base64url characters
  without padding. Required. Good for 5 minutes and one attempt.
- `n`: what the device calls itself, at most 32 characters.
- `a` (at most 8) and `r` (at most 2): where the device may be reached.
  Hints only: Iroh proves the key whatever the path.

Values are percent-encoded as in an invite link. A link longer than 1024
bytes, a second `e` or `c`, or one that cannot be read is refused; an
unknown parameter is ignored. A usual link is under 250 bytes.

A TV's "Sign in with phone" code is this same link: a phone may sign
the TV in to its accounts with it instead, on `spoolframe/signin/1`
([signing in with a phone](#signing-in-with-a-phone)).

The device accepts `spoolframe/pair/1` only while it shows a code. The
phone dials `e` with the addresses and relays in the link, and opens one
bidirectional stream. Each frame is a client-protocol frame (big-endian
`u32` length, then CBOR) of at most 256 KiB, tagged by `type`:

| # | From | Frame | |
|---|---|---|---|
| 1 | phone | `{"type": "hello", "code": bytes(32), "identity": "<PortableUserId>", "name": "<name>", "phone_name": "<phone's name>"}` | |
| 2 | device | `{"type": "key", "device_key": "<64 hex>", "name": "<name>"}` | or `refused` |
| 3 | phone | `{"type": "credential", "credential": {…}, "state": {…} or null, "servers": [{…}]}` | or `{"type": "declined"}` |
| 4 | device | `{"type": "done"}` | or `refused` |

`refused` is `{"type": "refused", "reason": r}`, with `r` one of
`not_allowed` (guest sign-ins were turned off after the code was shown),
`wrong_code`, `expired`, `credential_refused`, `failed` and `rejected`
(the person at the device turned the pairing down, or left it
unanswered). A phone before `rejected` cannot read it and ends the
pairing as it does for any frame it cannot read (aborted); a reason a
phone does not know reads as `failed`.

- `name` in `hello` is what the person calls the identity, at most 32
  characters, for the device to show before they answer ("Check this
  matches Steve's phone"). It is optional: a phone before it was added
  leaves it out, and the device shows the fingerprint alone. It is the
  phone's word, not proved. `phone_name`, as optional and as unproved, is
  what the phone calls itself, its device name ("Steve's iPhone").
- At `hello` the device takes the code: compared in constant time, and
  used up whether it matches or not. A wrong code ends the pairing
  (`wrong_code`); so does a code presented after its 5 minutes
  (`expired`). The device then checks the setting again, and makes, or
  reuses, its key for `identity` (one key per identity).
- `key` is what the phone shows: "Authorize <name>?" with the key's
  fingerprint (in the server key format). The phone signs only when the
  person says yes, with the root it holds; without a root it refuses
  before it sends anything.
- `credential` must hold now, name `identity` and the key in `key`.
  `state`, if any, must be `identity`'s, verify, and not revoke that key
  (`credential_refused` otherwise). The device then holds it for the
  person at it ("Add Steve as a guest?"), for 2 minutes. Turned down, or
  not answered, it installs nothing, saves no server, and answers
  `not_allowed`. Confirmed, it installs the credential, then takes the
  state in, by the rules of "Identity state". The phone waits for the
  answer 2 minutes and 10 seconds.
- `servers` are the servers the phone signs in to as `identity` and has
  verified, at most 16, each `{"endpoint_id": "<64 hex>", "server_id":
  "…", "name": "…", "addrs": ["ip:port", …], "relays": ["https://…", …]}`
  (at most 8 addresses and 2 relays). After `done`, the device pins
  each, key and server id, but not as verified: the guest's phone vouches
  for it, not the device's owner. A server it has saved already is left
  exactly as it was, hints and all; one whose server id it has saved
  under another key is left out. It then signs in to them with
  `finish_portable_sign_in`.
- The device waits 2 minutes for frame 3 and 10 seconds for any other. A
  pairing that ends any way other than `done` leaves no credential on
  the device, and removes the key if this pairing made it. A key the
  device had before stays: it is harmless, and reused next time.

Each refusal on the device is one WARN line on `spoolframe::refused`
(`kind=external_sign_in_refused`, `channel=pair`, `request`, `source` as
the phone's short endpoint id, `user`, `reason`), limited per source and
reason to 10 a minute, as the server's are. A refused `start_pairing` is
one such line with `source=local`. No line holds the code.

**What the QR code gives away.** The phone dials only the endpoint id in
the link and Iroh proves it, so a phone never pairs with another device.
The code proves to the device that a phone saw the screen. Someone else
who sees the screen within the 5 minutes, and dials first, can do one of
two things. With a wrong code or none, they end the pairing: the TV shows
a new code (a nuisance, not a breach). With the code, they take the
pairing, and can give the TV a credential for their own identity only:
the phone that authorizes is the one whose root signs, and the
credential names the key the TV made for the identity the phone named.
The real owner's phone then fails with `wrong_code`. The TV ends up
acting as the intruder's portable identity: a guest on it, which is what
turning guest sign-ins on allows. It never gets anyone else's
credential, and nothing the device holds is sent. Turning the setting
off, or forgetting the guest (`Client::forget_guest`), undoes it.

### Security key roots

An identity may have more roots than the phrase root its id is: a FIDO2
security key's P-256 credential, which signs only assertions under the
relying party `portable.spoolframe.app`, raw CTAP2 or WebAuthn. Any one
root is enough to act. A root on the wire:

```json
{"type": "phrase", "public_key": "<64 hex>"}
{"type": "security_key", "public_key": "<130 hex, SEC1 04‖x‖y>", "credential_id": "<hex, 1–128 bytes>"}
```

A root's `signature` takes one of three forms:

1. 128 hex digits: an Ed25519 signature, from a phrase root.
2. A CTAP2 assertion, `{"authenticator_data": "<hex, ≤512 bytes>",
   "signature": "<hex DER, ≤72 bytes>"}`, over `authenticator_data ‖
   SHA-256(message)`, the message being the same bytes a phrase root
   signs. It holds when `authenticator_data` starts with SHA-256 of the
   RP, its flags have UP (0x01) and UV (0x04) set (other bits are
   ignored), and the P-256 signature verifies. The counter is not
   checked.
3. A WebAuthn assertion, for a key reached through a platform's WebAuthn
   API (Apple's `ASAuthorizationSecurityKeyPublicKeyCredentialProvider`),
   which cannot be given a client data hash: the platform writes a
   `clientDataJSON` around the app's challenge, and the key signs
   `authenticatorData ‖ SHA-256(clientDataJSON)`.

```json
{"authenticator_data": "<hex, ≤512 bytes>", "client_data_json": "<hex, ≤4096 bytes>", "signature": "<hex DER, ≤72 bytes>"}
```

In the WebAuthn form, `client_data_json` is the exact bytes the platform
returned. **The challenge is SHA-256(message)**, the bytes the CTAP2 form
passes as its client data hash, so every message and its domain string
is the same in both forms. It holds, checked in this order, when:

1. no field is over its bound (`client_data_json` over 4 KiB is refused
   before it is parsed);
2. `client_data_json` is a strict JSON object with string `type` and
   `challenge`, each member once, and `type` is `"webauthn.get"` (a
   registration's `"webauthn.create"` is refused: a packed
   self-attestation is signed the same way);
3. `challenge` is SHA-256(message) as base64url without padding, in that
   one spelling;
4. `crossOrigin`, if present, is `false`;
5. `authenticator_data` starts with SHA-256 of the RP, with UP and UV
   set;
6. the P-256 signature verifies over `authenticator_data ‖
   SHA-256(client_data_json)`.

`origin` is not checked. A native app's platform writes its own (it need
not be `https://portable.spoolframe.app`); what binds the signature to
Spoolframe is the RP ID hash, which the platform sets from the RP ID the
app is entitled to, and which the verifier checks. The counter is not
checked.

A credential is bound only to its RP ID hash, so both assertion forms
verify against the same `security_key` root: a key registered on Linux
signs on an iPhone, and the reverse. The two object forms refuse unknown
members, so neither reads as the other.

A registration is not on the wire: a root proves itself by signing the
genesis or its addition. The SDK reads a new root from what the key
answered: over CTAP2, the public key and credential id as given (the
client data hash is the handle; the attestation is not checked); over
WebAuthn, an `attestationObject` (CBOR, ≤8 KiB) and a `clientDataJSON` of
type `"webauthn.create"` whose challenge is the handle, with the RP ID
hash, UP, UV and AT set, a 1–128 byte credential id and an ES256 P-256
COSE key. The attestation statement is not checked, whatever its `fmt`.
The SDK asks for a resident credential with `user.id` = the handle, but
a registration does not show that, so nothing checks it.

**Genesis.** `{"handle": "<64 hex>", "roots": [...], "signatures":
[...]}`: 1 to 8 roots, each signing `"spoolframe identity genesis v1\0" ‖
handle ‖ count (u8) ‖ each root's bytes` (a phrase root `01 ‖ key`, a
security key `02 ‖ public key ‖ id length (u8) ‖ id`). One phrase root
alone keeps its public key as the id; any other genesis's id is
`blake3::derive_key("spoolframe portable user id v1", that message)`. The
id is fixed at genesis. A credential or `root` tie proof carries
`genesis` where the server may not have it; a server keeps it once the
identity is known there.

**Who signed.** A credential's `root`, a state's `signer`, a tie proof's
`root`: absent, the phrase root the id is. Present, the server checks it
is one of the identity's roots now.

**Root changes.** A state lists every root added so far, each
self-certifying: `roots_added: [{"root", "added_by", "added_at",
"endorsement", "possession"}]`, `endorsement` being the adder's signature
over `"spoolframe root endorse v1\0" ‖ user ‖ root ‖ added_at (i64)` and
`possession` the added root's over `"spoolframe root add v1\0" ‖ user ‖
root`; and every one removed, `roots_removed: [{"root", "removed_at"}]`.
A state with a `signer` or any root changes signs `"spoolframe identity
state v3\0"`, the fields of the v2 layout, the signer, then the added
roots sorted (root, adder, added_at) and the removed ones sorted (root,
removed_at).

A verifier works the roots out from the genesis and every such state it
holds: a state counts if a root the identity ever had signed it; a root
counts if a member added it no later than that member's own removal; a
removed root never comes back. Times are the roots' own word, so a
server (and the SDK) refuses a state that brings an addition by a root
it already holds as removed: a stolen key cannot backdate its way past a
removal that reached the verifier first. Two roots that remove each
other are both gone: the identity is locked, not taken.

**Rival states.** Two holders of the identity's roots (a phone with the
phrase and a security key, or two devices a phrase root is synced to)
can each sign a state from one revision. Verifiers never refuse a rival:
its revocations and removals count, as above. A device keeps up to two
**heads**: the newest (highest revision, then the lower BLAKE3 of the
signed message and the signature's CBOR), and a rival the newest does
not cover. The signature is hashed in its canonical form: a security
key's ECDSA signature with its `s` in the lower half of the P-256 group
order (`s ≤ n/2`), re-encoded as DER; an Ed25519 signature as it is.
Two states whose signed messages and canonical signatures are the same
are one state. Since 0.22.0; a server upgraded from an earlier release
picks its newest again by this order when it starts. A state is covered when the other heads revoke each key it
revokes that has not lapsed, add each root it adds, and remove each root
it removes no later. A sign-in carries every head (`states`, at most 2).

The next state a holder signs is over the merge of all heads, at one
past the highest revision: every revocation not lapsed, at its earliest;
every root added; every root removed, at its earliest. All three only
grow, so merging needs no choice and loses nothing. The SDK merges as
soon as a rival arrives where the phrase root is (and with a security
key's next root action, or `reconcile`). One thing is left out of a
merge: a root added, by its adder's word, after that adder's own
removal. It is no member anyway, and a verifier that holds the removal
refuses the state that brings it. A state refused for that keeps its
revocations, in the SDK and on a server. A merged state is an ordinary
state: a server takes it in as the newest, its revocations into the
union, and keeps it as a root-changing state.

A server keeps every root-changing state it takes in, up to the newest
32; an older one is dropped only when the kept ones carry its root
changes (each root it adds added, each root it removes removed no
later), so a rival branch's removal is never forgotten. Of two states at
one revision, the one the server hands on as the newest is the one with
the lower BLAKE3 digest, whichever came first, so every server hands on
the same one.

**`identity_record { user }`** answers `{"user", "genesis", "state"}`,
the genesis and newest state kept for an identity this server knows
(tied or granted), for a device recovering it with one of its roots. Any
other is `not_found`. On the strangers' budget.

**`identity_record_by_handle { handle }`** (64 hex digits) answers the
same record, for the identity whose genesis has `handle`: the user
handle a security key gives back for its credential, which is all a
fresh install with only the key knows (the id is a hash of the whole
genesis). A key added to a phrase identity carries the identity's id as
its handle, so a handle that is the id of a phrase identity known here
answers that identity. Only an identity known here answers; any other
handle is `not_found`. Handles are 32 random bytes, so a miss says
nothing. On the strangers' budget.

**Pairing through a server.** A device with no one to scan its QR code
shows a 10-character code (Crockford base32, `ABCDE-FGHJK`) and holds its
request on the server for 5 minutes:

1. device: `offer_pairing {code, device_key, name}` → `done`. A code
   another device holds is `invalid_input`.
2. root terminal: `fetch_pairing {code}` → `pairing_offered {code,
   device_key, name}`. At most 5 fetches per request.
3. root terminal: `answer_pairing {code, answer: {credential, state,
   servers}}` → `done`: once, and only for the offered key
   (`invalid_input` otherwise).
4. device, every few seconds: `collect_pairing {code}` →
   `pairing_answered {answer}`: `null` until the answer comes, then the
   answer, once. Only the offering device may collect; this is not on
   the strangers' budget.

The server checks nothing else: the device checks that the credential is
for its own key, and shows whose identity it is before keeping it.

### SDK

`Session::tie(identity)` begins, signs with the root if this device holds
it (`Portable::tie_proof`), else with its device credential, and
finishes; the root is never sent. `Session::untie(identity)` severs that
tie; `Session::tie_info()` reads the ties from `WhoAmI`, a
`Vec<PortableTie>`. The errors are `SdkError::TieChallengeExpired` and
`PortableIdTaken`.

Pairing, on the device: `Portable::allow_guests()` /
`set_allow_guests(bool)`; `Client::start_pairing(name) -> Pairing`,
whose `link()` is the QR text. `connected()` gives `Connected { identity,
device_key, fingerprint }` once a phone's `hello` is taken and the key
sent, and `wait()` ends in `Paired { identity, device_key, fingerprint }`
or `SdkError::Pairing(PairingError)`; `cancel()`, or dropping it, stops
at once. The TV's flow:

1. Show `link()` as a QR code.
2. `connected()`: the phone has scanned it. Show "Check your phone shows
   <fingerprint>". It is `DevicePublicKey::fingerprint()`, the same
   string the phone shows as `PairingOffer::fingerprint()`.
3. `wait()`: the person on the phone authorized, and the pairing is
   held (`HeldPairing`): identity, name, fingerprint and the servers
   handed. Nothing is installed until `confirm()`, which gives `Paired`;
   `reject()`, or dropping it undecided, installs nothing and tells the
   phone `not_allowed`. Or the error it ended with: declined on the
   phone, and the rest below.

`connected()` and `wait()` both take `&self`, may run side by side, and
give the same answer on each call. If the pairing ends before a phone
connects, `connected()` gives the error `wait()` gives (`Expired`,
`WrongCode`, `NotAllowed`, `Aborted` when cancelled). Once a phone has
connected, `connected()` gives it however the pairing ends.
`Portable::guests()` lists the identities held without their root;
`Client::forget_guest(id)` signs one out.

On the phone: `Client::scan_pairing(link, identity) -> PairingOffer`,
with `device_name()`, `fingerprint()`, `servers()`, `authorize(label)`,
`authorize_with(label, chosen)` and `decline()`. `servers()` lists what
the phone could hand (servers it verified and signs in to as the
identity, at most 16); `authorize` hands them all, `authorize_with`
only those whose endpoint ids are in `chosen`. The frames are unchanged:
the `credential` frame's `servers` simply holds fewer. `start_pairing`
puts no relay in its link, so the link has LAN addresses only: the
phone has to be on the same network. A phone sign-in's link may name
one ([signing in with a phone](#signing-in-with-a-phone)).

### Test vectors

The test vectors in `spoolframe_protocol::portable`
(`spoolframe-protocol-types` `portable/mod.rs`; root seed `[7; 32]`,
device seeds `[9; 32]` and `[11; 32]`) were computed apart from the
code, with Python and `openssl pkeyutl -rawin`; the tie vector signs for
username `alice` on server `[0x5a; 32]` over nonce `[0xa5; 32]`.

## Federation

Experimental (P8): servers pair with each other on their own ALPN,
`spoolframe/federation/1` (`spoolframe_protocol::federation`). A server
serves it only while its `experimental { federation = true; }` is on;
off, it closes the connection at once with `UNSUPPORTED_PROTOCOL`, as
every server before it did. No app speaks it, and its messages may
change in any release.

A server's identity is its endpoint key, which the connection proves.
Its server id is a label with no key that outlives a rotated key. The
server dialled pins the pair (endpoint id, server id); nothing is signed.

One bidirectional stream per request, one frame each way, as on the
client protocol: a `PeerRequest`, answered by a `PeerReply`. A request
is at most 16 KiB and must arrive within 10 s of its stream opening.

- `hello` comes first on every connection: `{protocol_version,
  server_id, name}`, answered `info` with the dialled server's own and
  the dialler's `standing`: `stranger`, `paired` or `key_held`; or
  `refused`. A `server_id` that is the dialled server's own is refused
  `same_server_id`: a server never pairs with itself, or with a copy of
  its state. The ALPN versions itself (`protocol_version`, 1), apart from
  the client protocol's `PROTOCOL_VERSION`.
- `redeem_pairing` `{code, addrs, relays}` redeems the dialled server's
  `federation` invite: `paired` `{server_id, name}`, or `refused` with a
  reason (`invite_invalid`, `invite_expired`, `invite_exhausted`,
  `wrong_invite_kind`, `rate_limited`, `already_paired`). `addrs` and
  `relays` are where the dialler may be reached, for the other to dial it
  back, at most 32 of each: an address that is loopback, unspecified,
  multicast or broadcast, or has port 0, or a relay URL that is not
  `https`, is dropped. Private, CGNAT and link-local addresses are kept,
  for two servers on one LAN or tailnet. A relay URL whose host is not
  public is dropped too, as the server and its devices dial it: an
  address `network.wan` would refuse ([server
  addresses](#server-addresses): private, loopback, documentation,
  benchmarking, NAT64 and the rest), `localhost`, and a name only a local
  network resolves (one label, or ending `.local`, `.localhost`,
  `.internal`, `.lan` or `.home.arpa`). Relays kept from before are held
  to the same rule as they are dialled and handed to devices.
- `unpaired` `{}`, from a paired server: the other revokes its side too,
  answers `done`, and closes the connection with `UNPAIRED` (5).

The ALPN is strict. An endpoint that is not a live pair's reaches only
`hello` and `redeem_pairing`; a request before `hello`, a second
`hello`, or anything else resets the stream with `NOT_ALLOWED` (1)
(`BAD_REQUEST` (2) for one that is late or does not decode). Such a
stranger is held, limited and counted as a device with no session is on
the client protocol: its connections share the cap on strangers'
connections (`BUSY`), a redemption draws on the strangers' sign-in
budget, and a wrong code and a refused stream each count as a wrong
guess at an invite's code from that endpoint, on the count `RedeemInvite`
and `LookupInvite` share; a refused stream counts only while the
strangers' budget lasts, and spends from it. A live pair's connections
skip that cap, and have their own: at most 4 at once from one pair's
key, and 64 from every pair's together; one past either is closed
`BUSY`.

A live pair's endpoint that says another server id is refused
`server_id_changed` every time, and its connection closed with
`SERVER_ID_CHANGED` (4). The same holds the other way: a server that
dials a pair's key, on this ALPN or on the client protocol, and is
answered under another server id closes the connection, sends nothing
on it and keeps nothing from it, and shows the refusal as it shows an
incoming one. A live pair's server id from a new endpoint is
`key_held`: the new key waits for the dialled server's admin to confirm
or reject it, and reaches only `hello` until then. Each such `hello`
draws on the strangers' budget (`rate_limited` past it), so a dialler
that turns keys does not escape the count each key has. At most four new
keys are held for a pair; a new key past them is refused `key_refused`
and never replaces one held, so the key an admin is looking at cannot
change under them. A key rejected by the admin is refused `key_refused`
for a day, and no longer takes one of the four: rejecting the keys a
stranger had held makes room for the pair's own at once. A held key not
seen for a week is forgotten. A stranger that knows a pair's server id
can still fill the four with keys of its own. The key the dialled
server's admin said to expect (`keyExpect`, below) is held past the
four: a new key whose fingerprint is the one expected is held, and
waits to be confirmed, as any other. Every other key past the four is
still refused `key_refused`. Only a key whose fingerprint matches gets
in, and making a key with a given 80-bit fingerprint is out of reach.

### Pairing and unpairing

An admin of SA makes a `federation` invite (`admin.inviteCreate`
`kind: "federation"`, no role, one use by default); its link says
`kind=federation` and no `role`. An admin of SB pastes it into SB's admin
API, `federation.redeem { link }`: SB dials SA from its own endpoint,
says `hello`, checks it is not paired with SA already (by key or server
id), and redeems the code. Both keep a pair row: SA pins SB's endpoint
and server id, paired by the invite's maker; SB keeps SA's as the link
and `info` gave them, paired by the admin who redeemed.

The admin API's `federation` methods are admins'. `peerList`,
`peerDetail`, `grantList`, `refresh`, `peerRename` and `peerHomeRow`
need nothing more; every other needs a recent sign-in, checked first.
`refresh` only syncs again with a server paired already: it reaches no
stranger, and spends no stranger's budget, as `lookUp` and `redeem` do.
`peerRename` and `peerHomeRow` change only what this server shows. They are `NOT_CONFIGURED` while the
switch is off. `redeem` refused by the other server is
`PAIRING_REFUSED`, `data.reason` its reason (`invite_invalid`,
`already_paired`, `key_held`, `key_refused`, `server_id_changed`,
`same_server_id` and the rest), but for `rate_limited`, which is
`RATE_LIMITED` with `retryAfterMs`. `peerRevoke` revokes this side's row
(kept, unpaired), closes the other's connections with `UNPAIRED`, and
dials it once to send `unpaired`. A pair's `heldKeys` lists the new keys
kept for it, each with its fingerprint; `keyConfirm { id, endpointId }`
moves the pair to that key and forgets the pair's other held keys, and
ends what the old key held: the tokens minted for it, the sessions it
opened as the pair's endpoint (proxy mode), and the connection this
server plays the pair's items through, which dials the new key at the
next play; this server's replication connection to the old key, the
replica dialling the new key at once; and the old key's friend tier on
the relays. A device's own tokens and sessions stay. An assertion on the
old key's connection mints a token only while that key is the pair's:
one minted as the confirm commits mints nothing. A dial of the old key
answered as the confirm commits keeps no connection, and a sync read
from it writes nothing. An incoming connection of the old key's
registering as the confirm commits is closed with the others, and every
request on a pair's connection is answered only while the key it came
from is the pair's: one on a connection that outlived the confirm is
`not_shared`, as no pair's is. `keyReject { id, endpointId }` refuses
that key for a day. Both name the key the admin saw: one that is not
held for the pair (the keys changed since they were listed) is
`KEY_NOT_HELD`, and nothing changes. Confirming a key that is another
live pair's is `PAIRING_REFUSED` `already_paired`.

A pair's `heldKeysFull` is true while four keys are held for it: a new
key that is not the expected one is refused. `keyExpect { id,
fingerprint }` keeps `fingerprint` as the new key the pair's admin read
out, from their own `serverStatus`, before they moved their server to
it. The fingerprint is in the form `heldKeys` shows it
(`K7QX-3MPA-9TRD-WF2H`). Case, spaces and dashes do not matter, and `O`,
`I` and `L` are read as `0`, `1` and `1`. Something that is not a
fingerprint, or the fingerprint of the key the pair has now, is
`INVALID_INPUT`. `fingerprint: null` clears it. The pair's
`expectedKey` shows it (`fingerprint`, `expectedAt`, `expectedBy`). It
is kept for a week from when it was entered, and is cleared when a key
of the pair's is confirmed, when the expected key is rejected, or when
the pair is unpaired. A key with that fingerprint is held past the four,
but is not confirmed by it: the admin still confirms it with
`keyConfirm`. The pin moves in one place only, and to the full key the
admin sees, not to a fingerprint.

`peerRename { id, alias }` gives a pair a name on this server: its
`name` everywhere this server shows it, to its users' apps
(`LibraryServer.name`) and its admins, from then on. The pair's
`remoteName` stays what it called itself when the pair was made, and
its `alias` is the name given. The alias is trimmed; `null` or a blank
one clears it. One over 128 characters, or with a control character, is
`INVALID_INPUT`. `peerHomeRow { id, shown }` shows the pair's own Home
row (`HomeScreen.servers`) to this server's users, or leaves it out for
every one of them; its libraries are still listed, searched and in
Recently added. `homeRow` is true for a new pair. Both answer the pair
as `peerList` gives it, and `NO_SUCH_PEER` for one that is not paired.

When SA has paired but SB cannot keep its side (its store fails), SB
sends `unpaired` on the same connection, best effort, so SA does not
keep a pair SB has not.

### Pairing from an app

An app that names the experimental `federation` feature in its `Hello`,
on a server that names it back, may ask its server to pair with another
by that one's invite, as the QR flow does: look the code up on the other
server first (`lookup_invite`, which tells a `federation` invite's
`fingerprint`), then

```json
{"type": "pair_server", "link": "spoolframe://invite?server=…&kind=federation&cap=…"}
```

answered `server_paired { server: {name, server_id, endpoint_id,
fingerprint} }`, the other server as this one now keeps it. An admin's
only (`admin_required`), after a recent confirmation
(`recent_sign_in_required`). Without the feature it is `unsupported`. A
link that is not one, has no code, or is the server's own is
`invalid_input`; the other server unreachable is `unavailable`. The
other server's refusal of the code is the invite's own error
(`invite_invalid`, `invite_expired`, `invite_exhausted`,
`wrong_invite_kind`, `rate_limited`); any other, and the two being
paired already, is `pairing_refused { reason }`, `reason` tagged as
`{"type": "already_paired"}` (`key_held`, `key_refused`,
`server_id_changed`, `same_server_id`). It is never retried on its own:
a second try may meet a used-up invite.

### Sharing libraries

An admin of SA shares a library of SA's with a pair, and every user of
the paired server SB may then browse and watch it; nothing is shared per
user, and SB's users are never listed on SA. The admin API's
`federation.grantList { peer }`, `grantAdd { peer, library }` and
`grantRevoke { peer, library }` list, add and revoke the grants (the
last two need a recent sign-in, as `peerRevoke` does; `NO_SUCH_GRANT`
for a library not shared). A grant revoked, or the pair unpaired, also
deletes the play tokens SA minted for that library's items.

SA keeps no change feed. SB asks, on a live pair's connection, on
connecting, every `federation.sync_interval_secs` (an hour by default),
when SA says its grants changed (below) and on `federation.refresh { id }` (an admin's, with no recent sign-in:
it dials only the pair, and writes only its cache):

- `libraries` `{}`: `libraries { libraries }`, each `{id, title, kind}`,
  at most 256. A library SB has cached and that is no longer listed is
  dropped from SB's cache.
- `sync` `{library, since}`: `page`s on the request's stream, the last
  with `more: false`, each `{mode, cursor, items, removed, more}`.
  `mode` is `changes` (items added or changed, and the ids of those
  gone, since `since`) or `snapshot` (the whole library: what is not
  named is gone), the latter for a `since` that SA does not know or that
  is left out. SB keeps nothing until the last page is read, and names
  its `cursor` next time. A page holds at most 200 items and 2,000
  removed ids, and texts and lists in an item are cut to their bounds.
  `not_shared` for a library not shared with SB, `unavailable` when SA
  cannot walk it now (SB keeps what it has). SA walks a library at most
  once a minute, for every pair: a sync within a minute of a walk is
  answered from it, and a pair's syncs of one library are answered one
  at a time. A pair's `snapshot`s are paced, every library together: a
  burst of 16, then one every ten minutes; a sync past them that would
  be one is `unavailable`, before SA walks anything. A sync naming a
  cursor SA keeps but older than the last it gave the pair (a reply
  lost, or the same changes asked for again) takes from the same pace,
  as its answer is a new state written whole; one naming the last
  cursor given is answered as ever. SB writes an answer to its cache only once it is whole and
  within its limits (2,000 pages, 200,000 items and removed ids, and
  500,000 items of one origin's in all; 1 GiB of the items' metadata, as
  SB keeps it, JSON-escaped, and 2 GiB of one origin's in all); one past
  them, or cut short, leaves its cache and cursor as they were. SB stops
  reading an answer at the page that takes it past its bytes.
- `artwork` `{id}`: one image of a shared item, by the id its item gave,
  as a reply rather than a frame: `artwork {content_type, bytes}` (at
  most 16 MiB, and the reply at most 64 KiB more: SB refuses one that
  says it is longer before it holds any of it), `not_shared` or
  `not_found`; `unavailable` past the
  pair's pace (a burst of 200, then 100 a second), or when SA cannot
  fetch the image now (its PMS failed it). SB keeps only a JPEG,
  PNG or WebP that says it is an `image/` type, fetches the posters of
  what it synced a few at a time after the sync, and holds the images to
  `federation.cache_max_mb` per origin and `cache_total_mb` in all. Each
  image SB keeps is a file of its own, written and accounted for on work
  a cancelled fetch does not stop, at most four at a time; one replaced
  goes with its record, and a file no record names (a process stopped
  part way) is swept every ten minutes. A poster SB could not fetch,
  whatever the answer (`unavailable` too), is not asked for again for
  30 s, doubled at each failure in a row to at most an hour; it is asked
  for again after SA's next sync, its wait still growing, and a fetch
  of it that goes through starts its wait afresh. An `unavailable`
  also ends that sweep: the rest wait for the replica's next tick.

When a grant is added or revoked (`grantAdd`, `grantRevoke`, or an
app's `share_libraries`), SA tells SB at once, on the connection SA
holds to SB as SB's own replica, without waiting for the answer:

- `shares_changed` `{}`: what the sender shares with the receiver
  changed; it carries nothing, and is answered `done`. The receiver syncs
  the sender soon, as it would at its interval (`libraries`, then
  `sync`), at most once per 30 s per pair: a notice within 30 s of the
  last sync a notice set off waits for the 30 s to end, and any number
  of them are one sync then. A sync for another reason answers the
  notices before it. Only a live pair's notice is heard; a stranger's is
  reset and counted as any other request of a stranger's past `hello`.

It is best effort. SA holds no connection to SB while SB is offline, or
SA cannot dial it: SB is not told, and syncs on connecting or at its
interval. A server older than this request resets its stream
`NOT_ALLOWED`, which counts nothing against a pair, and SA lets it go:
the older server syncs at its interval, as before.

A connection answers at most 16 streams at once: one past them is reset
`BUSY` (3), and not counted against its endpoint. One pair's connections
together are answered at most four connections' streams of requests at
once (64 with the default setting), every pair's 256, and every endpoint
that is no pair's 16 together, apart from the pairs'; one past them is
reset `BUSY` too. A request's work ends with its connection: a sync,
walk or lookup whose connection closed is abandoned. The dialled server
gives each request's work the asker's wait for its reply, less 5 s, and
answers `unavailable` past it; the reply's sending has the same
deadline, so a peer that takes none of a reply by then, keeping the
connection alive, has the stream reset `STALLED` (4) and the request's
place given back; an `unavailable` made late still has 5 s to be sent. A
sync's pages are made one at a time as they are sent: the first within
595 s, each after within 55 s, and the whole answer within the 30
minutes an asker gives a sync; a snapshot's pages are read from the one
walk every request of it shares, never a copy per request.

SB gives each request from opening its stream to its whole reply 15 s,
an image 60 s, a subtitle ask the client protocol's wait for a subtitle
site and 15 s more, and a sync's first page 600 s and each after 60 s; a
sync's request has 15 s to be sent, and a dial and its `hello` 30 s
together: a server that grants no stream, or no room to write the
request in, is given up on as one that never answers. One pair's sync,
every library together, has 30 minutes; past it, the library it was on
is kept as it was and the libraries after it wait for the next try. SB
dials and syncs up to four pairs at once, each apart from the others,
and its upkeep apart from them all. A pair whose dial or sync failed is
tried again after 30 s, twice as long each time to 30 minutes, counted
from when the attempt failed, not from when it began; a new key
confirmed is dialled at once.

SB names each item it caches `fed:<kind>:<origin>:<namespace>:<key>`,
where `origin` is SA's server id and the rest SA's own id for it. A
server id is a label, not a key: an item a user of SB holds after its
pair went is written again only by that pair, or one with its key,
never by another server that pairs later under the same server id.

The admin API's `peerList` says, per pair, `lastSync` (Unix seconds of
the latest library sync, `null` before the first), `playsHere` and
`playsThere`: plays of this server's items by the pair's users, and of
the pair's items by this server's users, and `refusedHere` and
`refusedThere`, the plays refused each way; one number each, never per
user. Of `playsHere`, `directHere` played from this server to the device
and `proxiedHere` through the pair's server; `proxiedThere` counts this
server's users' plays it played on to their devices itself.

Before pairing, the web UI looks the invite up: `federation.lookUp {
link }` (recent sign-in, as `redeem`) dials SA on `federation/1` as
`redeem` does, hears its name, and asks SA's client protocol
`lookup_invite` as an app would, on SA's strangers' budget. It answers
`{name, serverId, fingerprint, inviter, expiresAt}`, the fingerprint of
the key the link names, for the two admins to compare; nothing is used
up. An invite used, expired or revoked, a server paired already or this
one's own, is refused as `redeem` would refuse it.
`federation.peerDetail { id }` is a paired server's own page: its `peer`
(as `peerList` gives it), `lastSeen` (when it was last connected, kept
to the minute), `identityRefusedAt` (when its key last said hello under
another server id), `received` (each library it shares with this server
as cached here: `id`, `title`, `kind`, `items`, `revision`, the count of
whole syncs that brought a change, and `syncedAt`), `cachedBytes` (its
artwork kept here), `withdrawn` (the libraries it stopped sharing in the
last week) and `week`: the last seven UTC days' plays, oldest first,
each `{day, playsHere, proxiedHere, playsThere, proxiedThere}`
(migration 0054).

### Paired servers in an app

Only to an app that names the experimental `federation` feature in its
`Hello`; any other sees none of this, and never a `fed:` id in any
reply: a request of its that names one anywhere, a resource's (an
image's) too, is `not_found`. MCP never names the feature: its tools
refuse a `fed:` item id as one not in the library, and its watch
history leaves them out. `PROTOCOL_VERSION` does not change.

- `Libraries` lists the paired servers' shared libraries after the
  server's own, each with `server {server_id, name, online}`. `name` is
  what SB's admin calls the server (`federation.peerRename`), else what
  it called itself when the pair was made. An offline
  server's libraries are still browsed, from SB's cache, and its items
  do not play. `libraries_changed` is sent when a pair comes online or
  goes offline, or a sync finds a library shared or no longer shared:
  ask `Libraries` again.
- Browsing, `Item` and search take `fed:` ids as any other. Search
  answers `search_hits`: the server's own and the cache's, a title found
  on several servers once ([one result per
  title](#one-result-per-title)). A paired server's hierarchy is browsed
  at most 60,000 items, and 48 MiB of their cached metadata, at once
  (a 50,000-track music library, at the 600 bytes a track's metadata
  measures, browses whole): `Item` of a show, season, artist or album
  with more under it, and a music library's tracks for All, answer
  `ReplyTooLarge { bytes }`, `bytes` being the metadata's, with nothing
  of it read. `Items` pages a library as any other and is not held to
  this.
- `HomeScreen.servers` is each paired server's own row: `{server,
  shown, items}`, what it shared most recently first, by when SB cached
  it. `set_server_row {server_id, shown}` shows or hides one, per user:
  `done`, or `not_found` for a server not paired. A server whose row SB's
  admin turned off (`federation.peerHomeRow`) has no row at all, for
  every user. A paired server's items stay in Continue watching either
  way.
- `HomeScreen.unavailable`, and `items`' `unavailable` from
  `recently_played`, list the `fed:` items shown that are no longer
  available: their pair unpaired, or their library no longer shared.
  They are shown as such and do not play. Playlists keep them too.

### Progress on a paired server's item

A `fed:` movie or episode plays from SA, not from a playback of SB's.
The app reports where the user got to to SB, now and then while playing
and on pause or stop:

```json
{"type": "update_watch_progress", "id": "fed:movie:mzxw6ytbojtg633c:plex:1", "position_ms": 2400000}
```

answered `done`. SB keeps it as the user's progress, as it would its
own item's, and SA keeps nothing of it; nothing is written to Plex.
An id that is not a paired server's is `invalid_input`, one no longer
available `not_found`. It is not replayed on its own. Its play is closed
after as long without a report as a playback may idle.

A title's copies, here and on a paired server, share one progress, by
their external ids (an episode's by its show's too, with its season and
number). When the user has a state of SB's own copy, SA's copy's
progress is written there; nothing SA says of its items moves a state of
SB's copy. `Item` of either copy says the title's newest state, and
Continue watching has one card for it.

### One result per title

A title on SB and on a paired server, or on several paired servers, is
one search result (P8-05). Only to an app that names the experimental
`federation` feature: any other is answered `search` as before, with
SB's own results alone. `PROTOCOL_VERSION` does not change.

`search` is answered `search_hits`: the same `top`, `groups`, `counts`,
`year` and `without_year`, each item a `SearchHit`:

```json
{
  "item": {"movie": {"id": "plex:movie:500", "title": "Alien", "...": "..."}},
  "origin": null,
  "also_on": [
    {"id": "fed:movie:mzxw6ytbojtg633c:plex:1",
     "server": {"server_id": "mzxw6ytbojtg633c", "name": "Alice's server", "online": true}}
  ],
  "play_from": "plex:movie:500"
}
```

- Two copies are one title when they share an external id: TMDB, IMDb,
  TVDB, MusicBrainz or Plex's own guid. An episode is matched by its
  show's id with its season and number too. Never across kinds, nor
  across years when both copies have one: a paired server's ids are its
  word only. A title with none of these ids is never merged, whatever
  its name and year, and two copies on one server stay two.
- The hit is SB's own copy when SB has one (`origin` null), else the
  copy on the server the user plays the title from, else the one last
  played, else the first online. `origin` is the paired server `item`
  is from.
- `also_on` is the title's other copies, in Play from order: SB's
  first, then the paired servers online by name, then those offline,
  which an app greys (browsed, not played).
- `play_from` is the copy that plays: the one on the server the user
  chose (`set_play_from`) while that server has one, else `item`'s id.
- `item.playback` is the title's newest progress, whichever copy played.
- Counts are approximate, as counts are: a title's copies are counted
  as one only among the results found, not in each backend's total. The
  other scopes' counts (an empty scope's) find no items, so there a
  title on SB and on a paired server counts twice.
  Search is SB's alone: Plex's per-section search with each hit's ids
  (`includeGuids=1`), and SB's cache of what the pairs share. No paired
  server is asked anything.

`item` answers the same for one item, as `copies {origin, also_on,
play_from}`: its title's copies on SB and on the paired servers, one per
server. SB finds its own copy of a paired server's item by Plex's guid,
the one id Plex looks items up by.

`set_play_from {title, from}` plays the title `title` (any copy's id)
from paired server `from`, or from SB with `from` null: `done`. It is
kept per user by the title's kind and external ids, so every copy of the
title finds it, a later choice under any of them replaces it, and a film
and a show that TMDB numbers alike keep their own. A title with
no such ids has one copy: `invalid_input`. A server not paired, or an
item not found, is `not_found`. It may be replayed.

```json
{"type": "set_play_from", "title": "plex:movie:500", "from": "mzxw6ytbojtg633c"}
```

#### SDK

`Session::search_hits` (a `SearchResults<SearchHit>`; from a server
that answers plain results, hits of its own items), `set_play_from`,
and `ItemDetail.copies`. `Session::search` gives a hit's items to an app
that names the feature.

### Delegated authentication

To play SA's item, SB vouches for its user on the pair's connection;
the connection proves SB, and nothing is signed. Only SB's local
accounts are vouched for, by their stable user id: a portable guest of
SB's is not passed on.

- `assert_user` `{user, display_name, client_endpoint, item, scope,
  preferences, download}`: `user` is the user's UUID on SB;
  `display_name` is always empty: a server never sends its users' names
  to another, which knows them by their UUID alone (the field goes in
  the ALPN's next version); `client_endpoint` is the device's endpoint
  id, hex; `item` is SA's own id (what the `fed:` id carries); `scope`
  is `play`, the default when left out, or `download`
  ([downloads](#downloading-a-paired-servers-item)), with `download`
  SA's id of the one download the token reads (a play with a `download`
  is `invalid_scope`). Answered `token {token, scope, expires_at}`: a
  random bearer token, kept by SA as its hash, for that one item, from
  that one device, for five minutes. `preferences`, optional, is the
  user's track preferences on SB, as `SetTrackPreferences` takes them:
  kept with the token and the session it opens, they choose a play's
  tracks on SA when the play sends no selection, as SB would; SA has
  none of the user's own. A `device` language among them goes as it is,
  and SA resolves it by the `Hello` of the connection the play is on: the
  device's when it plays from SA itself. A play SB proxies is on SB's own
  connection, whose `Hello` says no language, so `device` is skipped
  there, whatever the device told SB. Or `assertion_refused {reason}`: `not_shared`
  (the item is in no library shared with SB, or is not SA's own),
  `invalid_user`, `invalid_device`, `invalid_scope` (also for an item
  that does not play: a show, a season, an artist, an album) or
  `unavailable` (try again later: also past the pair's pace of 30, then
  one a second, or once a user holds 10 working play tokens, or the pair
  500; download tokens are held apart, to 200 and 2,000). The grant is
  checked as the token is kept, in one transaction.

SB counts each token as a play of SA's items as SA mints it, but for
one it asks to play on to a device that was granted its own token for
the same item within that token's lifetime, its dial having failed:
that is the same play. SA counts the play as the token is
redeemed, by who redeemed it: a token never redeemed played nothing.
Refusals are counted apart.

### Playing a paired server's item

Experimental (P8-04), on the client protocol, for an app that names the
`federation` feature, and no `PROTOCOL_VERSION` change. Here SA is the
server whose item it is, and SB the user's own server, which shows it
under a `fed:` id. `spoolframe/federation/1` carries no media: the item
plays on SA's own `spoolframe/client/1`, as any of SA's items does.

The device decides how it plays, not SB: SB's route to SA says nothing
of the device's.

1. It asks SB `RemoteHints { id }` (the `fed:` id; safe to retry):
   `RemoteHints { server_id, endpoint_id, addrs, relays, online }`, SB's
   own record of SA from the pairing, and whether SB holds a connection
   to SA now. With none, SB dials SA first, and waits for it at most
   about 5 s; a dial that failed, or was not through in that time, is
   remembered for 30 s, during which SA is offline at once.
2. It dials SA at those, once, for about 5 s. It checks that the server
   answering at `endpoint_id` says `server_id`.
3. Reached, it asks SB `RemoteGrant { id }` (not safe to retry): SB
   vouches for its user to SA for this device
   ([delegated authentication](#delegated-authentication)), and answers
   `RemoteGranted { token, item, endpoint_id, expires_at }`. `item` is
   SA's own id. With SA offline to SB, and not reached by the dial step 1
   made, it is refused `OriginOffline` (a new error); also when SA is up
   but cannot serve its items now. A proxied play, and a download
   prepared or read through SB, are refused the same. A proxied play
   needs no grant: it is a
   `StartPlayback` on SB (below).
4. On SA, before signing in, it sends `RedeemPlayToken { token }` (not
   safe to retry): `PlayTokenRedeemed { session, item, scope }`.
5. It plays `item` on SA in that session, as any playback: reads,
   controls and events are SA's.
6. It reports its progress to SB, by the `fed:` id
   ([progress](#progress-on-a-paired-servers-item)). SA keeps no watch
   state, no history and no play count for the user.

Through SA's own relay, the device asks for the grant before it dials,
and dials with the token's relay token
([relay access](#the-play-token-holders-token)); a dial that fails
leaves the token to expire unused.

#### Redeeming a play token

SA checks the token at redemption, in the one statement that uses it up,
so it works once: it must be minted for the endpoint that redeems it,
unused and unexpired, and its pair and its library's grant must be live.
SA checks again that it opens a film, an episode or a track, and that
the item is in that library still: one moved to a library not shared
with the pair opens nothing, though the library it was in stays shared.
A catalog lookup that fails then is `Unavailable`, and the token is not
used up. A token that fails any check is refused `Unauthenticated`,
alike, and counts as a stranger's wrong guess from that endpoint, on the
strangers' budget; one refused `Unavailable` is not a guess.
While the session it opens lives, its endpoint is no stranger: a
device that reconnects mid-play has the normal limits, past the
strangers' cap.

The session it opens is the remote user's (`remote:<server id>:<user
id>`), bound to that endpoint, and kept in memory only: SA's restart
ends it. It is kept five minutes past its last use. It reaches only its
one item: `StartPlayback`, `SyncSubtitle`, `UseOriginalSubtitleTiming`
and `SetSubtitleOffset` of that item, the controls, reads and media of
the playbacks it starts, and `Logout`, which ends the session and its
playbacks at once. Anything else, `HttpPlaybackUrl`, artwork and
downloads among them, is `Unauthenticated`. SA's grant revoked, or the
pair unpaired, ends the session and its playbacks at once, a session
still being redeemed then among them: a token used up just before opens
nothing. SA confirming the pair's new key ends the sessions its old key
opened. The item found moved out of the session's library, as SA's
catalog is replaced, or as the session starts a playback or a download,
begins a download read, or asks to change the item's subtitle timing,
ends the session, a playback running then with it: a timing change is a
change for everyone, not a control of the playback. SA checks this
itself, whether or not the connection's `Hello` names the `federation`
feature. Each use checks the session again, and one whose pair or grant
is gone, or that the pair's old key opened, is `Unauthenticated` and
ends. Off SA's LAN, the play takes a guest's share of SA's WAN uplink.

A pair holds at most `federation { play_sessions_per_server = 200; }`
(10 to 10,000) play sessions at once, those being redeemed among them,
and SA 10,000 of every pair's together; past either, a token is refused
`Unavailable`, and is not used up. A play session with no playback open
ends an hour after it opened, however it is used; one that plays lives
while it is used, however long the film.

An endpoint SA knows only by such sessions (a device in a remote play,
or SB playing through itself) gets the normal limits on `client/1`, but
holds at most 4 connections at once that way, one pair's endpoints 128
together, and every such endpoint 256; one more is closed `BUSY` (2).
The connection a token is redeemed on came as a stranger's. Redeemed,
it is counted as those let in by the session are, while the caps have
room for it. Without room, the redemption is still answered, then the
connection takes no new stream (each is reset `BUSY` (3)) and is closed
`BUSY` (2) once the streams it is answering end, after at most 2 s; the
endpoint's other stranger's connections the caps have no room for are
closed the same way. The device connects again once there is room. A
redemption never lets a connection of the endpoint's go uncounted: each
one held by a pair's session alone counts under every pair the
endpoint's sessions are of now, if that pair's share has room for it,
else it is closed `BUSY` the same way. Only a sign-in of this server's
own frees them.

Such a connection's requests at once, resource streams included, are
held to 4 for each connection the caps allow: one pair's sessions
together are answered at most 512 at once, and every pair's 1,024; one
more has its stream reset `BUSY` (3) before it is read, and the device
asks again once one ends. Each request's work runs to its end, whole,
within the server's wait for its kind plus 30 s, holding its place
meanwhile, though the connection it came on closes: closing and
connecting again admits nothing past the budget, and leaves nothing half
done. An endpoint in sessions of more than one pair's counts in each of
those pairs' shares, its connections and its requests alike, so it
never spends one pair's share as another's. A local user's device is
held to neither.

SA counts the play then: `direct` when the device redeemed the token,
`proxied` when SB's own endpoint did. Its admins see both per pair
(`federation_peerList`'s `directHere` and `proxiedHere`); no user of
SB's is named.

#### Proxy mode

The device did not reach SA in step 2, or it plays for an HTTP player
(a cast target), which cannot present a token to SA. It sends SB a
plain `StartPlayback` of the `fed:` id. SB then:

- asks SA for a token for its own endpoint, and redeems it on SA's
  `client/1`, as one more device: a session of its own for this play,
  on SB's one connection to SA, which carries every play SB makes from
  SA;
- starts the playback there with `capabilities` set to the device's,
  so SA plans for the device, and, off SB's LAN, `onward_share` set to
  SB's share of its own uplink, so SA plans within the smaller of that
  and its own share;
- answers the device `PlaybackStarted` with a handle of its own, SA's
  plan, size, chosen tracks, epoch and markers, and its own `wan`, of
  the device's link to it (SA's is of SB's link to SA).

The playback's re-plans, seeks, manifests and subtitle reads pass
through to SA, and its media reads are relayed as they arrive; a
`PlaybackChanged` reaches the device with SB's `wan` in place of SA's. Each
`ChangeQuality`, `ChangeSubtitle` and `ChangeAudio` SB passes on carries
`onward_share`
again, as SB's share is then: a share that drops mid-play (the device
re-plans on SB's `PlaybackShare`) is planned under on SA. SB's
revisions are the device's; SA's `PlaybackShare` events reach the
device under SB's handle. Nothing is written to SB's disk. Its stop ends
it on SB, which stops it on SA and ends its session there (`Logout`);
the pair's other plays go on. A re-plan SA answers is kept on SB's
playback as SA made it, for SB's Playback page and its HTTP port. A
relayed read that SA stops sending fails, as a read the device stops
taking does: after the stalled-read limit on the client protocol, after
30 s on the HTTP port. SB holds SA's answer to a read to what its own
would be: no longer than asked, than 16 MiB, or than is left of the
file (or segment) past the offset at the size SA gives. One longer
fails the read `unavailable`; SB tells the device no length it did not
ask for, and reads none of SA's stream. A device's `UpdateWatchProgress` for an item it
plays through SB opens no second play: the playback keeps it. SB's HTTP
playback port serves it through SA too. SB counts the play as one of
its users' it played on (`federation_peerList`'s `proxiedThere`).

SA sends `playback_ended { handle, error }` to the connection of a play
token's session when one of its playbacks ends other than by that
client's stop: an admin stopped it, it idled out, its session or grant
ended. `error` is what the next use of the handle is told
(`playback_stopped`: do not start it again). SB ends its own playback at
once, as stopped when SA's was, and sends the device the same event
under its own handle. A device playing directly gets it from SA.

SB closes its connection to SA once no play has used it for a minute,
and at once when the pair is unpaired, which ends the plays on it. Its
operations' expiry is SA's time at its last answer moved on by the time
passed on SB since, so a connection kept between plays is not refused
`OperationExpired`.

`onward_share` (bits per second, optional on `StartPlayback`,
`ChangeQuality`, `ChangeSubtitle` and `ChangeAudio`) is for a server that plays on to
its own device; left out, as from any device, the plan keeps to SA's
share alone. SA's Playback page shows SB, by its name, as the device.

A play does not change mode while it plays. When SB's connection to SA
closes (SA restarts, the route goes), or SA ends its playback or
session, SB ends its own and tells the device (`playback_ended`): its
next request on it fails as for any ended playback, and the device
starts again, which picks the way anew. SB going away ends the play on SA once SA's disconnect grace runs
out. On SA, each proxied session counts as a device of its own for "now
+ next" and for ending conversions to make room, so two of SB's users,
both on SB's one endpoint, never end each other's plays.

#### SDK

`Session::remote_hints`, `remote_grant`, `start_remote_playback` (steps
1 to 5, and proxy mode when the dial fails, but not when another server
answers at SA's key: `SdkError::ServerIdChanged`) and
`start_proxied_playback` (proxy mode at once, for an HTTP player).
`RemotePlayback { session, playback, mode, item }`: `mode` is
`RemoteMode::Direct` (the session is SA's, `item` SA's id) or
`RemoteMode::Proxied` (the session is SB's, `item` the `fed:` id).
`SdkError::OriginOffline`.

### Downloading a paired server's item

Experimental (P8-07), for an app that names the `federation` feature,
and no `PROTOCOL_VERSION` change. Sharing a library includes downloading
from it: there is no switch of its own.

The device asks SB, as for any item: `DownloadOptions` and
`PrepareDownload` of the `fed:` id. SB vouches for its user to SA with
`assert_user` and `scope` `download`, redeems the token on SA's
`client/1` in its own name, and asks SA for the device: both requests
gain an optional `device {platform, capabilities}`, which SA reads only
from a download token's session. SA plans and makes the file as for its
own users, and SB keeps the record under an id of its own, so
`DownloadStatus`, `CancelDownload` and `DownloadChanged` work as for
SB's own items. Nothing of the file is written on SB. The tracks of a
`fed:` item are its `DownloadOptions`' (SB has no file to describe).

The bytes come straight from SA when the device reaches it:

1. `RemoteHints { id }` and the dial, as for a play.
2. `RemoteGrant { id, download }` on SB, `download` SB's id of it:
   `RemoteGranted { token, item, endpoint_id, expires_at, download }`, a
   download token bound to the device and to that one download, and
   `download` SA's id of it. An SB from before this ignores `download`
   and grants a play token, which reads no download: an app that gets no
   `download` back reads through SB.
3. `RedeemPlayToken { token }` on SA: `PlayTokenRedeemed { scope:
   "download" }`. The session reads that one download (`Download`
   resource of `download`), its `DownloadStatus` and `CancelDownload`,
   and nothing else: it plays nothing. Read off SA's LAN, it takes one of
   SA's places for download reads (4 at once; past them the read is
   `WanStreamsFull { max: 4 }`), apart from the playbacks' WAN streams
   and shares: downloads never make a play `wan_streams_full`.
   The app ends the session (`Logout`) once it has the file.

Not reached, the device reads the download from SB by SB's id, and SB
reads it from SA and relays it as it comes.

A download token's session lives a day past its last use, and three days
at the most; play tokens read no download. SA holds a pair's download
tokens and sessions to `federation { download_tokens_per_user = 200;
download_tokens_per_server = 2000; }`, apart from its play tokens. SB
ends its own session for a download (`Logout`) once SA says the file is
made or failed, and one for reads relayed through it after ten minutes
without a read, so a finished download holds no place: a playlist of
hundreds of tracks downloads whole.

A grant revoked or the pair gone: SA cancels what it was making for the
pair's users and ends their tokens. SB keeps the record: one whose file
was made stays `ready` with `no_longer_available: true` on its
`DownloadInfo` (an app deletes a failed download's file, and this one's
is the user's), and one not made is `failed` with the new cause
`no_longer_available`. A read through SB is refused. Preparing again
makes a new download. SB forgets such records, and failed ones, 30 days
after. Every download asked another way (another source, quality or
tracks) is one more record on both servers, so both bound them: SA keeps
at most 2,000 of one pair's users' downloads together, and past them
cancels those read or made longest ago, as a revoked grant's; SB keeps
at most 1,000 of one user's from one paired server, and past them
forgets those SA told it of longest ago. An answer SA gave to a
`DownloadStatus`, or its `DownloadChanged`, is kept only over the record as it was when SB asked: one written
since (SB prepared the download again, or kept a newer answer) is not
moved back to an older state. Each download read SA begins checks that the item is in the
library its token was for still, as a play's start does: moved out of
it, the read is `Unauthenticated` and the session ends.

#### SDK

`Session::remote_download(id, download)`: `RemoteDownload { session, id
}`, the session on SA for that one download and its id there;
`SdkError::OriginOffline`, or `SdkError::Unreachable` to read through
SB, or `SdkError::Unsupported` from an SB that grants no download token.
The download manager does this itself for a `fed:` item, turns to SB
when SA stops answering part way, and ends the session on SA once the
file is whole.

### Subtitles for a paired server's item

Experimental (P8-07), for an app that names the `federation` feature.
SA plans
the play and burns subtitles in, so the subtitle file must be on SA.
`SearchSubtitles`, `DownloadSubtitle` and `RemoveSubtitleDownload` of a
`fed:` id are sent to SB as for any item; SB passes them to SA on the
pair's connection with the user's stable id and their SDH and forced
choices on SB:

- `search_subtitles` `{user, subtitles, item, language}`: answered
  `subtitle_results {search}`, SA's own sites and ranking, ordered by
  `subtitles` (as `SetTrackPreferences` takes them; the defaults when
  left out).
- `download_subtitle` `{user, item, result}`: answered
  `subtitle_downloaded {downloaded}`.
- `remove_subtitle_download` `{user, item, download}`: answered `done`.
- Refused `failed {error}`, the client protocol's error, which SB passes
  to the device as it is: `NotFound` for an item in no library shared
  with SB, `RateLimited` past the pair's pace (`federation {
  subtitle_burst = 20; }`, then one every 10 s), `QuotaExhausted` as
  below, and SA's other refusals as SA would answer its own users
  (`NoSubtitleSource`, `NotAllowed`, `InvalidInput`, `Unavailable`, a
  site's `RateLimited`). A server that answers none says `Unsupported`.
  SB tells the device `OriginOffline` when SA cannot be reached, and
  that it cannot be reached now when the connection fails on the way;
  what failed is SB's log's, not the device's.

What SA downloads is SA's, kept and removed by SA's rules, and every
user sees it, as SA's own users do. Any of SB's users may remove what
SB's users downloaded.

Limits:

- SB holds each of its users to its own `subtitles {
  daily_limit_per_user }` first, and counts each download there as one
  of theirs; it needs no subtitle site of its own. A user's limit is
  held while SA is asked, so two of their downloads at once never both
  take their last. SB asks SA and counts the download on work of its
  own: a device's request cancelled once SA is asked still counts the
  download SA makes.
- SB cannot tell a download of a result SA has kept already from a new
  one, and counts both. So SA counts both under the pair too, though
  its site is not asked for a kept one; SA's own users' are still at no
  cost.
- On SA, every user of SB's together gets `subtitles {
  daily_limit_per_peer = 40; }` downloads a day (0 for no limit),
  counted under the pair and never under SB's users, whom SA never
  records. SA holds the limit from its check to its count. A download
  counts as the site grants it (for SubDL, as its file comes), before
  its file is kept: one cancelled or failed after that (SB's connection
  closed, its wait up, a file that does not come or is not kept within
  30 s) still counts for 24 hours, and leaves no file. SA keeps the file
  and its record on work of its own, so no file is kept that the limit
  does not count. What is granted and not kept is held in SA's memory: a
  restart forgets it. This holds for SA's own users'
  `daily_limit_per_user` too.
- The site account is SA's, and SA keeps half of its day for its own
  users, and never fewer than five downloads (five where the site does
  not say how many were made): once the site says no more than that is
  left, SB's users' downloads are refused until the site's day resets,
  and SA's own go on. Before the site has said anything that day,
  nothing is kept back. What the site says is kept as it grants the
  download, before its file is fetched. A download asked of
  OpenSubtitles is uncertain when its request is cancelled before the
  site answers, or the site fails on it (unreachable, a timeout, a 5xx)
  or answers with what does not read: the site may have spent it. An
  uncertain download counts as spent for 24 hours, or until the site
  next says what the account has left, which counts it. Every uncertain
  download, whoever asked it, comes off what the site said is left
  before the reserve is checked. Five of one pair's keep that pair back
  however much is left, even before the site has said anything; other
  pairs and SA's own users go on. SubDL says no count: there, SB's
  users are held to `daily_limit_per_peer` alone.
- SB's users' searches that reach SA's sites are held to ten a day for
  each download of `daily_limit_per_peer` (none without a limit); one
  SA answers from the day's kept results is not counted. The count is
  SA's memory's, and a restart forgets it.
- At any of these the device is refused `QuotaExhausted { whose: user }`,
  which an app from before knows.
- `user_remaining` in `SubtitleDownloaded` is the fewer of the two.

SA's admin API `subtitle_usage` gains `dailyLimitPerPeer` and `pairs`,
one row per paired server `{name, downloads, remaining}`; Settings ›
Subtitles shows it as "Bob's server: 12 of 40 today". It counts what the
limits count: the downloads kept, and those granted and not kept yet.
Each site's count there is of the downloads kept from it.
