# Maintaining Spoolframe

## Development

```bash
devenv shell
cargo run -p spoolframe-server -- --config dev.ucl --state-dir .dev-state
devenv --no-tui tasks run --profile ci ci:static ci:style ci:test
```

`dev.ucl` is your own config and is not tracked.

All inputs are public: Nix inputs from GitHub, pinned in `flake.lock` and
`devenv.lock` (keep both on the same nixpkgs revision), and crates from
crates.io.

| Task | Runs |
|---|---|
| `ci:static` | The license check (`scripts/check-licenses.sh`), and clippy for the host and for wasm32 |
| `ci:style` | rustfmt, and a check that the committed Tailwind stylesheet is fresh |
| `ci:test` | nextest under llvm-cov. The LAN tests need unprivileged user namespaces (`unshare`). |

## Blocking I/O

A call that waits on the disk or on a child process holds its thread
until it returns. On a Tokio worker that is every task on the worker, and
on a stalled mount or a FIFO it can be forever. Neither rustc nor clippy's
defaults tell a sync call from an async one, so `clippy.toml` bans the
blocking calls everywhere (`disallowed-methods`), and `ci:static` fails on
a new one:

- `std::fs`'s functions, and opening a `File`, `OpenOptions` or
  `DirBuilder`;
- what is done through an open `File` or a `DirEntry` that reaches the
  disk: `metadata`, `sync_all`, `set_len`, `lock`, `set_permissions`,
  `set_modified`, `DirEntry::metadata` and `file_type`, and the others;
- `Path`'s queries of the filesystem: `exists`, `is_file`, `is_dir`,
  `metadata`, `canonicalize`, `read_dir` and the others;
- `std::process::Command`'s `output`, `status` and `spawn`, and waiting on
  a `Child`;
- `std::thread::sleep`, `std::io::stdin` and `rpassword::prompt_password`;
- `libc::statvfs`, `libc::statfs` and `libc::getaddrinfo`;
- `rusqlite::Connection::open`, `open_with_flags` and
  `open_with_flags_and_vfs`;
- our own helpers that block by design, such as
  `spoolframe_media::sidecar_stamp`, `KeyframeStore`'s reads and writes,
  `opensubtitles::movie_hash`, the `sync_dir`s, the server's `files`,
  `identity`, `sealing` and `backup` functions, and the constructors that
  prepare their directories at start: their callers say where they run
  them.

The rule: on an async task, use `tokio::fs` or `tokio::process` for
ordinary files and processes, and `tokio::time::sleep`; or move the work
into `tokio::task::spawn_blocking` (in the server, `files::run_blocking`,
which also resumes a panic), the data it needs moved in. Never
`tokio::task::block_in_place`, not even for a rare path: it still holds
the worker's thread, and a task it hands off can wait on it. A lock that
must be held across one of those awaits is a `tokio::sync::Mutex` or
`RwLock`, so that what is decided under it is written under it; a
`parking_lot` or `std` lock is never held across an await. A sync lock
taken only inside the blocking work, or that never spans an await, stays
as it is. Work that must run whole on a blocking thread (a conversion's
step, `secrets seal`) runs whole in `spawn_blocking`; there it may wait on
the runtime with `Handle::block_on`, which a worker may not. `tokio::fs` runs the same blocking calls on
the blocking pool, so a call that can wait forever still waits there, even
through the runtime's shutdown. A file meant to be a FIFO is read with
`tokio::net::unix::pipe` or a non-blocking `AsyncFd` instead. A task in
`spawn_blocking` cannot be cancelled: it protects the worker, not the
call.

Code that is on a blocking thread says so where it is, on the smallest
item that holds the calls: the statement, the function or the module.
Inside a `spawn_blocking` closure the escape goes on the statement in the
closure, so the async code around it is still checked:

```rust
tokio::task::spawn_blocking(move || {
    #[expect(clippy::disallowed_methods, reason = "inside spawn_blocking")]
    let found = external::find_stamped(&media);
    found
})
```

A sync function that only blocking threads call takes the escape on the
function, and its reason names the caller:

```rust
#[expect(
    clippy::disallowed_methods,
    reason = "called only inside spawn_blocking (create_into)"
)]
fn files_of(state_dir: &Path, db: &Path) -> Result<BTreeMap<String, Source>, BackupError> {
```

Blocking threads are: inside a `spawn_blocking` closure, a thread of its
own (`std::thread`), `main` before the runtime starts or after it stops,
and the CLI's code that runs with no runtime. The thread `main`'s
`block_on` drives is not one: `serve` and `run` are async, and run their
blocking steps through `files::run_blocking` like any other task. Use `expect`, not `allow`:
an escape whose calls are moved or removed then fails, and is removed with
them. Tests (`tests/`, `#[cfg(test)]` modules) and `spoolframe-test-dir`
allow the calls at module or crate level.

A blocking call that is still on an async thread, and not fixed yet, is
marked so: its reason starts with `BLOCKING-ON-ASYNC:` and names the
async function, or the caller on the way to one, that makes the call. In
an async function, the escape is on the statement, so that a new call in
the body is still caught. In a sync function that async code calls, it is
on the function. Fix one by moving the call off the async thread. When the
fix is a `spawn_blocking` inside the same item, the escape can still be
fulfilled: change its reason to say where it runs now, or move it onto the
statement in the closure. To list what is left:

```bash
rg -n 'reason = "BLOCKING-ON-ASYNC' crates
```

What the lint does not see:

- calls it cannot name without banning them everywhere: the `Read`,
  `Write` and `Seek` methods of a `File` (the ban is on opening it), and
  iterating a `ReadDir` (the ban is on `read_dir`);
- waiting on a thread rather than on I/O: `std::sync::mpsc`'s `recv` and
  `recv_timeout` and `JoinHandle::join` are used in too many places, on
  dedicated threads too, to ban;
- blocking inside a function it does not list: a dependency's own I/O,
  libc and other FFI calls beyond the three above;
- whether a sync function's caller is async: a sync function escaped as
  on a blocking thread and later called from async code is for review to
  catch;
- code neither clippy pass compiles: `ci:static` lints the host with its
  default features and `spoolframe-web` for wasm32, so a feature-gated
  item such as `embed-web`'s is not checked.

`ci:static` also fails when `clippy.toml` names a path that does not
exist: clippy only warns of it, and the ban would then be on nothing. A
path that exists on one target only, as `std::os::unix::fs`'s do not on
wasm32, is marked `allow-invalid = true`.

## Catalog scope

Every catalog read in the server names whose it is
(`crate::catalog::scope`): a person's request runs in
`scope::within(hidden, ..)`, and the server's own work (the admin,
background jobs, paired sync, start-up, the CLI commands that read it) in
`scope::whole(reason, ..)`, wrapped where the task or loop begins. A task
spawned from a request takes `scope::carry`; a helper that spawns
whatever it is handed (`runtime::to_the_end`) takes `scope::pass_on`,
which keeps the caller's scope, if any, and makes none up. A read in
neither panics in debug and test builds and is served nothing in a
release build: never work around that with `whole` on a person's path.
Code that asks the scope itself matches all three of `scope::seen_now()`
(everything, everything but some, nothing). A test names the scope it
means (`scope::as_person`, `scope::as_server`), and a test server's stop
fails if any read named none, even in a task nobody joined.

## Web UI

`crates/spoolframe-web` is a Dioxus app. It is bundled to wasm and embedded
in the server with the `embed-web` feature. `nix build` does both.

To work on it, run `dx serve` and a debug server without `embed-web`:

```bash
devenv up                                            # dx serve on 127.0.0.1:8080, Tailwind --watch
devenv shell -- cargo run -p spoolframe-server -- --config dev.ucl --state-dir .dev-state
```

Open the admin listener (`admin.listen`) in the browser, not port 8080. The
debug server forwards pages, assets and the hot-reload WebSocket to
`dx serve`, so sign-in, cookies and the origin check are the real ones. If
`dx serve` is not running, each page says so.

To serve a release bundle instead:

```bash
devenv --no-tui tasks run spoolframe:web   # Tailwind + dx bundle
SPOOLFRAME_WEB_DIST=$PWD/target/dx/spoolframe-web/release/web/public \
  cargo run -p spoolframe-server --features embed-web -- --config dev.ucl --state-dir .dev-state
```

A debug server reads the bundle directory as it is: after a change, bundle
again and reload. `crates/spoolframe-web/assets/tailwind.css` is generated
but committed, and `ci:style` fails when it is stale.

## CI

`.forgejo/workflows/ci.yaml` runs the three `ci:*` tasks and `om ci run`
(every flake output, including the NixOS VM test) on pull requests to
`master` and on pushes to it.

## Publishing the crates

`.forgejo/workflows/publish.yaml` runs `scripts/publish-changed.sh` on every
push to `master`, once for each registry: crates.io first, then the
Coldsteel registry (kellnr, `https://cargo.coldsteel.casa`). Each run publishes,
in dependency order, each crate with `publish = ["crates-io", "coldsteel"]`
whose version is not on that registry yet: spoolframe-types,
-protocol-types, -protocol, -policy, -client-sdk, -client-ffi, -test-dir
and -hls-bridge. test-dir is only a dev-dependency of the SDK, but cargo
needs it on the registry to publish the SDK. A crate without exactly that `publish` pair (or `publish =
false`) stops the script.

The apps take the crates from Coldsteel during development, by patching each
spoolframe crate to it (the SDK's README), so they need not wait for the
kellnr crates.io proxy's cache. crates.io goes first because the crates
depend on each other as crates.io crates: packaging one for Coldsteel
resolves its siblings from crates.io, through the kellnr proxy, so a new
version must be on crates.io already. If the proxy has not seen it yet,
the script waits 30 s and tries again. Coldsteel's publish is
`--no-verify`: crates.io's run has just verify-built the same sources.

To see what each would publish:

```bash
devenv shell -- scripts/publish-changed.sh --registry coldsteel .
devenv shell -- scripts/publish-changed.sh --registry crates-io .
```

- The Coldsteel run reads the index from `.cargo/config.toml`
  (`[registries.coldsteel]`) and the token from the
  `CARGO_REGISTRIES_COLDSTEEL_TOKEN` secret: an API token from the kellnr
  web UI. Either publish failing does not stop the other; the job goes
  red after both, saying which failed.
- The crates.io token is the `CARGO_REGISTRY_TOKEN` secret: a crates.io API
  token with the publish-new and publish-update scopes, for `spoolframe-*`.
- crates.io rate-limits new crates (a few, then about one every 10
  minutes). The script waits and retries, and logs each wait.
- A missed or failed publish heals on the next push to `master`.
- `scripts/tests/publish-changed.sh` tests the scripts (CI's lint job).

A branch with an open PR also publishes to Coldsteel, so an app can try a
new SDK first: `.forgejo/workflows/publish-pr.yaml` runs
`scripts/publish-pr.sh` on each push that changes a published crate. Each
commit gets its own version (`0.17.0-beta.3.gab12d3b`) and its crates depend
on each other in Coldsteel, through a rewrite of `Cargo.toml` in CI's tree
that is never committed. crates.io gets none of it. A push made before the
PR is opened publishes nothing. These versions stay on kellnr until someone
removes them.

## Images

`nix build .#docker`, `.#docker-slim` and `.#docker-nvidia` each make a
script that streams an OCI image. `scripts/push-images.sh` pushes them to
`ghcr.io/spoolframe/spoolframe-server`, each architecture under its own tag,
with `<ver>` and `<ver>-slim` as manifest lists over amd64 and arm64.

On the GitHub mirror, Actions › Images › Run workflow
(`.github/workflows/images.yaml`) does the same on native amd64 and arm64
runners, and skips an architecture whose `<ver>-<arch>` is already
published. Its Nix builds go to the `spoolframe` Cachix cache
(`CACHIX_AUTH_TOKEN`, an organization secret). It needs the repository to
be public (GitHub's arm64 runners). The ghcr package must let the
repository write to it (Package settings › Manage Actions access, role
Write), or the push is denied.

The image reads `/etc/spoolframe/server.ucl`. Media tools run confined as
on any host: Docker 29's default seccomp profile allows Landlock. In the
`-nvidia` image, the toolkit's Vulkan manifest is found in
`/usr/share/vulkan/icd.d`, `/etc/vulkan/icd.d` or a NixOS host's
`/run/opengl-driver`, and its libraries in `/usr/lib64`,
`/usr/lib/x86_64-linux-gnu`, `/usr/lib/aarch64-linux-gnu` or `/usr/lib`
(`LD_LIBRARY_PATH`). The images carry the libX11, libXext and glvnd
`libEGL` that NVIDIA's Vulkan driver loads.
