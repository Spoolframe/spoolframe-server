//! The bindings generate: Swift and Kotlin for this crate and the SDK,
//! protocol and types crates whose records it passes, from the crate's
//! cdylib, as an app's build makes them, with each crate's `uniffi.toml`
//! and no config of the app's. And they compile: the Kotlin with kotlinc
//! against JNA and kotlinx-coroutines, the Swift (on Linux) typechecked
//! with swiftc, so a name UniFFI makes that clashes with Kotlin's, JNA's
//! or Swift's fails here rather than in an app's build. devenv's ci-test
//! profile gives the compilers and `SPOOLFRAME_KOTLIN_CLASSPATH` and
//! `SPOOLFRAME_SWIFT_INCLUDE`; without them the compiling tests say so
//! and pass, except under CI, where they fail.
//!
//! The cdylib is beside this test in `deps/`: cargo builds it with the
//! library, and the nextest archive carries it (devenv.nix). This test's
//! own binary will not do: the linker drops the metadata statics it never
//! reads.
#![allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures are made and checked with blocking calls"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use camino::Utf8PathBuf;
use uniffi_bindgen::bindings::{GenerateOptions, TargetLanguage, generate};

/// A directory of the test's own under the target directory.
fn out_dir(name: &str) -> Utf8PathBuf {
    let dir = Utf8PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The crate's cdylib, built alongside this test. Cargo's old layout puts it
/// next to the test in deps/. Cargo 1.100's build layout gives each unit a
/// directory of its own, `<profile>/build/<package>/<hash>/out/`, with the
/// test in another one: there the newest build of this package wins. A test
/// run from CI's nextest archive finds neither, and takes the copy
/// ci:test-archive staged in `<profile>/` instead.
fn cdylib() -> Utf8PathBuf {
    use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
    let name = format!("{DLL_PREFIX}spoolframe_client_ffi{DLL_SUFFIX}");
    let exe = Utf8PathBuf::from_path_buf(std::env::current_exe().unwrap()).unwrap();
    let dir = exe.parent().expect("the test is in a directory");
    let beside = dir.join(&name);
    if beside.exists() {
        return beside;
    }
    let build = exe.ancestors().find(|dir| dir.file_name() == Some("build"));
    let newest = build
        .and_then(|build| std::fs::read_dir(build.join("spoolframe-client-ffi")).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|unit| unit.path().join("out").join(&name))
        .filter(|path| path.exists())
        .max_by_key(|path| path.metadata().and_then(|m| m.modified()).ok());
    if let Some(path) = newest {
        return Utf8PathBuf::from_path_buf(path).expect("a UTF-8 path");
    }
    let staged = build
        .and_then(|build| build.parent())
        .map(|profile| profile.join(&name))
        .filter(|path| path.exists());
    staged.unwrap_or_else(|| {
        panic!("no {name} beside {dir}, under build/ or staged in the profile's directory")
    })
}

/// Every file under `dir`, in path order.
fn generated(dir: &Utf8PathBuf) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.clone().into_std_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// The bindings generated into a directory of their own: each file's
/// path, by its name.
fn generate_into(name: &str, language: TargetLanguage) -> BTreeMap<String, PathBuf> {
    let out_dir = out_dir(name);
    generate_in(&out_dir, language);
    generated(&out_dir)
        .into_iter()
        .map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), p))
        .collect()
}

/// A type each crate exports, by its crate's module. A library built
/// without UniFFI's scaffolding (0.33 writes it only with the
/// `macro-scaffolding` feature) still gives every module a file, but an
/// empty one: these say the types are in it.
const EXPORTED: [(&str, &str); 5] = [
    ("spoolframe_client_ffi", "SpoolClient"),
    ("spoolframe_client_sdk", "ConnectionPath"),
    ("spoolframe_protocol", "DeviceInfo"),
    ("spoolframe_protocol_types", "PlaybackPlan"),
    ("spoolframe_types", "Album"),
];

/// `source` declares `name` as one of `keywords`.
fn declares(source: &str, keywords: &[&str], name: &str) -> bool {
    keywords.iter().any(|keyword| {
        source
            .match_indices(&format!("{keyword} {name}"))
            .any(|(at, found)| {
                !source[at + found.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
            })
    })
}

/// The generated file called `file`.
fn read_generated(files: &BTreeMap<String, PathBuf>, file: &str) -> String {
    let path = files
        .get(file)
        .unwrap_or_else(|| panic!("no {file} in {:?}", files.keys()));
    std::fs::read_to_string(path).unwrap()
}

fn generate_in(out_dir: &Utf8PathBuf, language: TargetLanguage) {
    generate(GenerateOptions {
        languages: vec![language],
        source: cdylib(),
        out_dir: out_dir.clone(),
        // Each crate's uniffi.toml, by its root: the five are this
        // workspace's, so no registry is read (a CI shard has none).
        metadata_no_deps: true,
        ..GenerateOptions::default()
    })
    .expect("the bindings generate");
}

/// The files under `dir` ending in `ext`, in path order.
fn sources(dir: &Utf8PathBuf, ext: &str) -> Vec<PathBuf> {
    generated(dir)
        .into_iter()
        .filter(|path| path.extension().is_some_and(|e| e == ext))
        .collect()
}

/// `name` from the environment, as devenv's ci-test profile sets it; `None`
/// (said on stderr) without it, outside CI, where it must be set.
fn from_ci_profile(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) => Some(value),
        Err(_) if std::env::var_os("CI").is_some() => {
            panic!("{name} is unset: run under `devenv shell --profile ci-test`")
        }
        Err(_) => {
            eprintln!("{name} is unset (devenv's ci-test profile sets it): not compiled");
            None
        }
    }
}

/// `command`'s run, which must succeed; its output on failure.
fn succeeds(mut command: Command) {
    let output = command
        .output()
        .unwrap_or_else(|e| panic!("{command:?} doesn't run: {e}"));
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn swift_bindings_are_generated_for_every_crate() {
    let files = generate_into("swift", TargetLanguage::Swift);
    for (module, exported) in EXPORTED {
        for file in [format!("{module}FFI.h"), format!("{module}FFI.modulemap")] {
            assert!(files.contains_key(&file), "no {file} in {:?}", files.keys());
        }
        let source = read_generated(&files, &format!("{module}.swift"));
        assert!(
            declares(&source, &["class", "struct", "enum"], exported),
            "{module}.swift has no {exported}"
        );
    }
}

#[test]
fn kotlin_bindings_are_generated_for_every_crate() {
    let files = generate_into("kotlin", TargetLanguage::Kotlin);
    for (module, exported) in EXPORTED {
        let file = format!("{module}.kt");
        let source = read_generated(&files, &file);
        assert!(
            declares(&source, &["class", "interface"], exported),
            "{file} has no {exported}"
        );
    }
}

/// The Kotlin runs on Android 8 (API 26), the apps' minSdk: no call to
/// Reference.reachabilityFence (API 28), which UniFFI 0.33 makes on every
/// object's handle unless a crate's uniffi.toml sets `java_8_compatible`.
/// With it set, an object's clone keeps the object alive with a volatile
/// write instead, which SpoolClient's must show: empty bindings fail.
#[test]
fn kotlin_bindings_run_on_android_8() {
    let files = generate_into("kotlin-android-8", TargetLanguage::Kotlin);
    for (module, _) in EXPORTED {
        let file = format!("{module}.kt");
        let source = read_generated(&files, &file);
        assert!(
            !source.contains("reachabilityFence("),
            "{file} calls Reference.reachabilityFence, from API 28"
        );
    }
    let ffi = read_generated(&files, "spoolframe_client_ffi.kt");
    let (_, class) = ffi
        .split_once("open class SpoolClient")
        .expect("spoolframe_client_ffi.kt has no SpoolClient");
    let (_, clone) = class
        .split_once("fun uniffiCloneHandle()")
        .expect("SpoolClient has no uniffiCloneHandle");
    let (body, _) = clone
        .split_once("\n    }\n")
        .expect("uniffiCloneHandle ends");
    assert!(
        body.contains("reachabilityFenceWorkaround = !reachabilityFenceWorkaround"),
        "SpoolClient's clone does not keep it alive with the volatile write:\n{body}"
    );
}

/// Every crate's Kotlin together, as an app compiles it.
#[test]
fn kotlin_bindings_compile() {
    let Some(classpath) = from_ci_profile("SPOOLFRAME_KOTLIN_CLASSPATH") else {
        return;
    };
    let dir = out_dir("kotlin-compiled");
    generate_in(&dir, TargetLanguage::Kotlin);
    std::fs::write(dir.join("Markers.kt"), MARKERS_IN_KOTLIN).unwrap();
    let mut kotlinc = Command::new("kotlinc");
    kotlinc
        .arg("-cp")
        .arg(classpath)
        .arg("-d")
        .arg(dir.join("classes"))
        .args(sources(&dir, "kt"));
    succeeds(kotlinc);
}

/// A player's tick and its buttons, as the README shows them: the names
/// and the shapes of the actions, on what an app compiles.
const MARKERS_IN_KOTLIN: &str = "
import java.time.Duration
import uniffi.spoolframe_client_ffi.AudioOutput
import uniffi.spoolframe_client_ffi.CoreStorage
import uniffi.spoolframe_client_ffi.DeviceCapabilities
import uniffi.spoolframe_client_ffi.DeviceSpec
import uniffi.spoolframe_client_ffi.FileStorage
import uniffi.spoolframe_client_ffi.SpoolClient
import uniffi.spoolframe_client_ffi.TraceContextSource
import uniffi.spoolframe_client_ffi.PlaybackStart
import uniffi.spoolframe_client_ffi.SpoolException
import uniffi.spoolframe_client_ffi.SpoolMarkers
import uniffi.spoolframe_client_ffi.SpoolPlayback
import uniffi.spoolframe_client_ffi.SpoolSession
import uniffi.spoolframe_client_ffi.undoWindow
import uniffi.spoolframe_client_sdk.ConnectionPath
import uniffi.spoolframe_client_sdk.ConversionDelivery
import uniffi.spoolframe_client_sdk.MarkerAction
import uniffi.spoolframe_client_sdk.MarkerOffer
import uniffi.spoolframe_client_sdk.PlaybackQuality
import uniffi.spoolframe_types.AudioCodec
import uniffi.spoolframe_types.Marker

fun follow(playback: SpoolPlayback): SpoolMarkers =
    playback.followMarkers(hasNext = false, autoSkip = true, upNextCard = true)

fun offline(markers: List<Marker>): SpoolMarkers =
    SpoolMarkers(markers, hasNext = false, autoSkip = true, upNextCard = true)

fun tick(markers: SpoolMarkers, at: Duration, length: Duration?, seek: (Duration) -> Unit) {
    for (action in markers.onPosition(at, length)) {
        when (action) {
            is MarkerAction.AutoSkip -> {
                seek(action.to)
                println(undoWindow())
            }
            is MarkerAction.Offer -> when (val offer = action.v1) {
                is MarkerOffer.SkipIntro -> println(offer.to)
                is MarkerOffer.SkipCredits -> println(offer.to)
                MarkerOffer.Next -> println(\"next\")
                null -> println(\"none\")
            }
            is MarkerAction.UpNext -> println(action.v1)
        }
    }
}

fun press(markers: SpoolMarkers, seek: (Duration) -> Unit) {
    markers.skip()?.let(seek)
    if (markers.undoable()) markers.undoSkip()?.let(seek)
    println(markers.position(Duration.ZERO))
    markers.seekStarted(Duration.ZERO)
    markers.seekDone()
    markers.setHasNext(true)
    markers.setAutoSkip(false)
}

suspend fun seek(
    playback: SpoolPlayback,
    to: Duration,
    inPlayer: (Duration) -> Unit,
    rebuild: (PlaybackStart) -> Unit,
) {
    val start = try {
        playback.seek(to)
    } catch (e: SpoolException.Cancelled) {
        return
    }
    if (start == null) inPlayer(to) else rebuild(start)
}

fun overlayLink(playback: SpoolPlayback, session: SpoolSession): String {
    val counted = when (playback.wan()) {
        true -> \"WAN\"
        false -> \"LAN\"
        null -> null
    }
    return counted ?: when (session.connectionPath()) {
        is ConnectionPath.Lan -> \"private address\"
        is ConnectionPath.Direct -> \"direct\"
        ConnectionPath.Relay -> \"relay\"
        ConnectionPath.Unknown -> \"unknown\"
    }
}

fun read(playback: SpoolPlayback, offset: ULong, length: ULong): ByteArray? = try {
    playback.read(offset, length)
} catch (e: SpoolException.ReadBehind) {
    println(e.offset.toString() + e.keptFrom.toString())
    null
}

// A Settings toggle, read at each play; an app with no such setting
// leaves `delivery` out.
suspend fun playAsSet(
    session: SpoolSession,
    id: String,
    progressive: Boolean?,
): SpoolPlayback = session.openPlayback(
    id,
    null,
    null,
    PlaybackQuality.Auto,
    null,
    delivery = when (progressive) {
        true -> ConversionDelivery.PROGRESSIVE
        false -> ConversionDelivery.HLS
        null -> null
    },
)

suspend fun playAsListed(session: SpoolSession, id: String): SpoolPlayback =
    session.openPlayback(id, null, null, PlaybackQuality.Auto, null)

// Settings > Passthrough, read at each play: on, what the receiver takes
// joins the list and the receiver's channels replace the device's; off,
// the list is what the device decodes itself; Auto leaves `audio` out.
suspend fun playPassingThrough(
    session: SpoolSession,
    id: String,
    device: DeviceCapabilities,
    decoded: List<AudioCodec>,
    always: Boolean?,
): SpoolPlayback {
    val audio = when (always) {
        true -> AudioOutput(device.audio + listOf(AudioCodec.EAC3, AudioCodec.TRUE_HD), maxChannels = 8u)
        false -> AudioOutput(decoded)
        null -> null
    }
    return session.openPlayback(id, null, null, PlaybackQuality.Auto, null, audio = audio)
}

// Opened as before `trace` was added: two arguments still compile.
suspend fun openAsBefore(storage: CoreStorage, device: DeviceSpec): SpoolClient =
    SpoolClient.open(storage, device)

suspend fun openFilesAsBefore(storage: FileStorage, device: DeviceSpec): SpoolClient =
    SpoolClient.openFiles(storage, device)

// With the app's tracer, as the README shows it.
object Tracer : TraceContextSource {
    override fun currentTraceparent(): String? = null
}

suspend fun openTraced(storage: FileStorage, device: DeviceSpec): SpoolClient =
    SpoolClient.openFiles(storage, device, trace = Tracer)

suspend fun playDecodedProgressively(
    session: SpoolSession,
    id: String,
    decoded: List<AudioCodec>,
): SpoolPlayback = session.play(
    id,
    null,
    null,
    PlaybackQuality.Auto,
    null,
    delivery = ConversionDelivery.PROGRESSIVE,
    audio = AudioOutput(decoded),
)
";

/// The same in Swift.
const MARKERS_IN_SWIFT: &str = "
import Foundation

func follow(_ playback: SpoolPlayback) -> SpoolMarkers {
    playback.followMarkers(hasNext: false, autoSkip: true, upNextCard: true)
}

func offline(_ markers: [Marker]) -> SpoolMarkers {
    SpoolMarkers(markers: markers, hasNext: false, autoSkip: true, upNextCard: true)
}

func tick(_ markers: SpoolMarkers, at: TimeInterval, length: TimeInterval?, seek: (TimeInterval) -> Void) {
    for action in markers.onPosition(at: at, length: length) {
        switch action {
        case .autoSkip(let to):
            seek(to)
            print(undoWindow())
        case .offer(.skipIntro(let to)?), .offer(.skipCredits(let to)?):
            print(to)
        case .offer(.next?):
            print(\"next\")
        case .offer(nil):
            print(\"none\")
        case .upNext(let shows):
            print(shows)
        }
    }
}

func press(_ markers: SpoolMarkers, seek: (TimeInterval) -> Void) {
    if let to = markers.skip() { seek(to) }
    if markers.undoable(), let back = markers.undoSkip() { seek(back) }
    print(markers.position(at: 0))
    markers.seekStarted(target: 0)
    markers.seekDone()
    markers.setHasNext(hasNext: true)
    markers.setAutoSkip(autoSkip: false)
}

func seek(
    _ playback: SpoolPlayback,
    to: TimeInterval,
    inPlayer: (TimeInterval) -> Void,
    rebuild: (PlaybackStart) -> Void
) async throws {
    do {
        if let start = try await playback.seek(target: to) {
            rebuild(start)
        } else {
            inPlayer(to)
        }
    } catch SpoolError.Cancelled {
    }
}

func overlayLink(_ playback: SpoolPlayback, _ session: SpoolSession) -> String {
    if let wan = playback.wan() {
        return wan ? \"WAN\" : \"LAN\"
    }
    switch session.connectionPath() {
    case .lan: return \"private address\"
    case .direct: return \"direct\"
    case .relay: return \"relay\"
    case .unknown: return \"unknown\"
    }
}

func read(_ playback: SpoolPlayback, offset: UInt64, length: UInt64) throws -> Data? {
    do {
        return try playback.read(offset: offset, length: length)
    } catch SpoolError.ReadBehind(let offset, let keptFrom) {
        print(offset + keptFrom)
        return nil
    }
}

// A Settings toggle, read at each play; an app with no such setting
// leaves `delivery` out.
func playAsSet(
    _ session: SpoolSession,
    _ id: MediaId,
    progressive: Bool?
) async throws -> SpoolPlayback {
    let delivery: ConversionDelivery? = progressive.map { $0 ? .progressive : .hls }
    return try await session.openPlayback(
        id: id, start: nil, tracks: nil, quality: .auto, display: nil, delivery: delivery)
}

func playAsListed(_ session: SpoolSession, _ id: MediaId) async throws -> SpoolPlayback {
    try await session.openPlayback(id: id, start: nil, tracks: nil, quality: .auto, display: nil)
}

// Settings > Passthrough, read at each play: on, what the receiver takes
// joins the list and the receiver's channels replace the device's; off,
// the list is what the device decodes itself; Auto leaves `audio` out.
func playPassingThrough(
    _ session: SpoolSession,
    _ id: MediaId,
    device: DeviceCapabilities,
    decoded: [AudioCodec],
    always: Bool?
) async throws -> SpoolPlayback {
    let audio: AudioOutput? = always.map { on in
        on
            ? AudioOutput(codecs: device.audio + [.eac3, .trueHd], maxChannels: 8)
            : AudioOutput(codecs: decoded)
    }
    return try await session.openPlayback(
        id: id, start: nil, tracks: nil, quality: .auto, display: nil, audio: audio)
}

// Opened as before `trace` was added: two arguments still compile.
func openAsBefore(_ storage: CoreStorage, _ device: DeviceSpec) async throws -> SpoolClient {
    try await SpoolClient.open(storage: storage, device: device)
}

func openFilesAsBefore(_ storage: FileStorage, _ device: DeviceSpec) async throws -> SpoolClient {
    try await SpoolClient.openFiles(storage: storage, device: device)
}

// With the app's tracer, as the README shows it.
final class Tracer: TraceContextSource {
    func currentTraceparent() -> String? { nil }
}

func openTraced(_ storage: CoreStorage, _ device: DeviceSpec) async throws -> SpoolClient {
    try await SpoolClient.open(storage: storage, device: device, trace: Tracer())
}

func playDecodedProgressively(
    _ session: SpoolSession,
    _ id: MediaId,
    decoded: [AudioCodec]
) async throws -> SpoolPlayback {
    try await session.play(
        id: id, start: nil, tracks: nil, quality: .auto, display: nil,
        delivery: .progressive, audio: AudioOutput(codecs: decoded))
}
";

/// What the Apple app adds to `Item`: SwiftUI lists need it Identifiable,
/// and Swift refuses a property beside a method of the same name.
const ITEM_IS_IDENTIFIABLE: &str = "
import Foundation

extension Item: Identifiable {
    public var id: MediaId { itemId() }
    public var title: String { itemTitle() }
    public var artwork: [Artwork] { itemArtwork() }
    public var playback: PlaybackState? { itemPlayback() }
    public var duration: TimeInterval? { itemDuration() }
}
";

/// Every crate's Swift as one module, as the Apple apps build it, each
/// crate's C header through its module map.
#[test]
fn swift_bindings_typecheck() {
    // The ci-test profile gives swiftc its Foundation on Linux only; the
    // Apple apps' own builds compile it on macOS.
    if !cfg!(target_os = "linux") {
        eprintln!("the Swift is typechecked on Linux only: not typechecked");
        return;
    }
    let Some(include) = from_ci_profile("SPOOLFRAME_SWIFT_INCLUDE") else {
        return;
    };
    let dir = out_dir("swift-typechecked");
    generate_in(&dir, TargetLanguage::Swift);
    std::fs::write(dir.join("Identifiable.swift"), ITEM_IS_IDENTIFIABLE).unwrap();
    std::fs::write(dir.join("Markers.swift"), MARKERS_IN_SWIFT).unwrap();
    let mut swiftc = Command::new("swiftc");
    swiftc.args([
        "-typecheck",
        "-parse-as-library",
        "-module-name",
        "SpoolframeCore",
    ]);
    for path in include.split(':') {
        swiftc.arg("-I").arg(path);
    }
    for map in sources(&dir, "modulemap") {
        swiftc
            .arg("-Xcc")
            .arg(format!("-fmodule-map-file={}", map.display()));
    }
    swiftc.args(sources(&dir, "swift"));
    succeeds(swiftc);
}

/// The calls the apps asked for, by their Swift and Kotlin names: the
/// enums' wire names and lists, a sort's and filter's settings string,
/// an item's and a plan's accessors, the derived flags and the nested
/// errors' text. Names only; the Rust tests check what they answer.
const APP_CALLS: &[&str] = &[
    // Wire names.
    "wireName",
    "sortKeyFromWireName",
    "allSortKeys",
    "openFiles",
    "allAudioCodecs",
    "subtitleModeFromWireName",
    "allBitmapPreferences",
    "settingsString",
    "itemSortFromSettings",
    "itemFilterFromSettings",
    // Item and plan accessors.
    "itemId",
    "itemTitle",
    "itemArtwork",
    "itemDuration",
    "itemPlayback",
    "kind",
    "ladder",
    "sourceCodec",
    "convertedVideo",
    "audioAction",
    "subtitleAction",
    "burnsInSubtitle",
    "encodedHeight",
    // Derived flags.
    "isAdmin",
    "hasPin",
    "pinDigits",
    "isPortable",
    "isFederation",
    "isLocal",
    "isUser",
    // This device's own addresses, read here (Apple and Linux).
    "atHomeHere",
    "defaultQualityHere",
    // The catalog cache.
    "catalogCacheCapacity",
    "watchCatalog",
    "forgetCatalog",
    // One kind of search results, narrowed to a server.
    "onlyFrom",
    "seeAllCount",
    // Nested errors.
    "message",
    "pairingRefusedMessage",
    // Profiles, servers and the connection banner (Android).
    "openProfile",
    "forgetProfile",
    "protocolVersion",
    "watchServer",
    "server",
    "serversOnNetwork",
    "serverEntry",
    "details",
    "watchOwnProfile",
    "poster",
    "background",
    "thumb",
    "isForced",
    "mediaOrigin",
    "setSubtitleSearch",
    // A show off Next up (`spoolframe:next-up-remove`), for an "Undo"
    // toast and the list of blocked shows.
    "nextUpRemove",
    "hideShow",
    "unhideShow",
    "blockShow",
    "unblockShow",
    "blockedShows",
    // A position saved with no playback (`spoolframe:save-position`).
    "savePositionApi",
    "savePosition",
    // The player's play and pause, reported at once on pause.
    "setState",
    // The app's lifecycle: the read back of done downloads waits in the
    // background (FD-113).
    "setAppState",
];

#[test]
fn the_apps_calls_are_in_both_languages() {
    let read = |name: &str, language: TargetLanguage| {
        let dir = out_dir(name);
        generate_in(&dir, language);
        let ext = if name.starts_with("kotlin") {
            "kt"
        } else {
            "swift"
        };
        sources(&dir, ext)
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect::<String>()
    };
    let kotlin = read("kotlin-calls", TargetLanguage::Kotlin);
    let swift = read("swift-calls", TargetLanguage::Swift);
    let missing: Vec<String> = APP_CALLS
        .iter()
        .flat_map(|call| {
            [
                (!kotlin.contains(&format!("fun `{call}`("))).then(|| format!("Kotlin {call}")),
                (!swift.contains(&format!("func {call}("))).then(|| format!("Swift {call}")),
            ]
        })
        .flatten()
        .collect();
    assert!(missing.is_empty(), "missing: {missing:?}");
}

/// A session compares and hashes as its server and user in both
/// languages: a profile opened again equals the one held.
#[test]
fn a_session_is_equatable_and_hashable() {
    let read = |name: &str, language: TargetLanguage, ext: &str| {
        let dir = out_dir(name);
        generate_in(&dir, language);
        sources(&dir, ext)
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect::<String>()
    };
    let kotlin = read("kotlin-session-eq", TargetLanguage::Kotlin, "kt");
    let swift = read("swift-session-eq", TargetLanguage::Swift, "swift");
    let session = kotlin
        .split("open class SpoolSession:")
        .nth(1)
        .and_then(|rest| rest.split("\nopen class ").next())
        .unwrap_or_default();
    assert!(
        session.contains("override fun equals(") && session.contains("override fun hashCode("),
        "Kotlin SpoolSession lacks equals and hashCode"
    );
    assert!(
        swift.contains(
            "class SpoolSession: SpoolSessionProtocol, @unchecked Sendable, Equatable, Hashable"
        ),
        "Swift SpoolSession is not Equatable and Hashable"
    );
}

/// Spans and times reach both languages as their own types, not as
/// integers in some unit: a marker's start is a `Duration`
/// (`TimeInterval`), when an item was viewed an `Instant` (`Date`).
#[test]
fn times_are_instants_and_spans_durations() {
    let read = |name: &str, language: TargetLanguage, ext: &str| {
        let dir = out_dir(name);
        generate_in(&dir, language);
        sources(&dir, ext)
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect::<String>()
    };
    let kotlin = read("kotlin-times", TargetLanguage::Kotlin, "kt");
    let swift = read("swift-times", TargetLanguage::Swift, "swift");
    let expected = [
        (&kotlin, "var `start`: java.time.Duration"),
        (&kotlin, "var `lastViewedAt`: java.time.Instant?"),
        (
            &kotlin,
            "fun `ago`(`at`: java.time.Instant, `now`: java.time.Instant)",
        ),
        (&swift, "public var start: TimeInterval"),
        (&swift, "public var lastViewedAt: Date?"),
        (&swift, "public func ago(at: Date, now: Date)"),
    ];
    let missing: Vec<&str> = expected
        .iter()
        .filter(|(source, line)| !source.contains(line))
        .map(|(_, line)| *line)
        .collect();
    assert!(missing.is_empty(), "missing: {missing:?}");
}

/// The records an app builds take their defaults in both languages:
/// false for a playlist's kinds and play settings, nil and empty for the
/// optional parts of a selection, filter, invite and device.
#[test]
fn the_records_apps_build_have_defaults() {
    let read = |name: &str, language: TargetLanguage, ext: &str| {
        let dir = out_dir(name);
        generate_in(&dir, language);
        sources(&dir, ext)
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let kotlin = read("kotlin-defaults", TargetLanguage::Kotlin, "kt");
    let swift = read("swift-defaults", TargetLanguage::Swift, "swift");
    let expected = [
        (&kotlin, "var `movies`: kotlin.Boolean = false"),
        (&kotlin, "var `skipWatched`: kotlin.Boolean = false"),
        (&kotlin, "var `subtitle`: kotlin.UInt? = null"),
        (&kotlin, "var `yearFrom`: kotlin.UShort? = null"),
        (&kotlin, "var `genres`: List<kotlin.String> = listOf()"),
        (&kotlin, "var `expiresIn`: java.time.Duration? = null"),
        (&kotlin, "var `downloadsDir`: kotlin.String? = null"),
        (&swift, "movies: Bool = false"),
        (&swift, "skipWatched: Bool = false"),
        (&swift, "subtitle: UInt32? = nil"),
        (&swift, "yearFrom: UInt16? = nil"),
        (&swift, "genres: [String] = []"),
        (&swift, "expiresIn: TimeInterval? = nil"),
        (&swift, "downloadsDir: String? = nil"),
    ];
    let missing: Vec<&str> = expected
        .iter()
        .filter(|(source, line)| !source.contains(line))
        .map(|(_, line)| *line)
        .collect();
    assert!(missing.is_empty(), "missing: {missing:?}");
}

/// Swift alone takes the names the Apple app asked for; Kotlin keeps the
/// Rust ones.
#[test]
fn swift_alone_renames_quality_and_plan() {
    let read = |name: &str, language: TargetLanguage, ext: &str| {
        let dir = out_dir(name);
        generate_in(&dir, language);
        sources(&dir, ext)
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect::<String>()
    };
    let swift = read("swift-renames", TargetLanguage::Swift, "swift");
    let kotlin = read("kotlin-renames", TargetLanguage::Kotlin, "kt");
    assert_eq!(
        [
            swift.contains("public enum PlanQuality"),
            swift.contains("public struct PlaybackPlanKind"),
            kotlin.contains("sealed class Quality"),
            kotlin.contains("data class Plan ("),
        ],
        [true; 4]
    );
}

/// An app can tell "Server is restarting…" from a lost connection in
/// both languages: `ConnectionState` has the case.
#[test]
fn the_server_restarting_state_is_in_both_languages() {
    let read = |name: &str, language: TargetLanguage, ext: &str| {
        let dir = out_dir(name);
        generate_in(&dir, language);
        sources(&dir, ext)
            .iter()
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect::<String>()
    };
    let swift = read("swift-restarting", TargetLanguage::Swift, "swift");
    let kotlin = read("kotlin-restarting", TargetLanguage::Kotlin, "kt");
    assert_eq!(
        [
            swift.contains("case serverRestarting(attempt: UInt32"),
            kotlin.contains("data class ServerRestarting("),
        ],
        [true; 2]
    );
}
