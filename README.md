<p align="center">
  <img src="docs/spoolframe.svg" alt="Spoolframe" width="128" height="128">
</p>

<h1 align="center">Spoolframe</h1>

<p align="center">
  A self-hosted media server. It reads your library from Plex, plays and
  converts the files itself, and reaches devices over Iroh.
</p>

## Run it in Docker

```bash
nix build .#docker && ./result | docker load
docker run -d --name spoolframe \
  -v spoolframe:/var/lib/spoolframe -v /srv/media:/srv/media:ro \
  -p 7420:7420/udp -p 7421:7421 \
  ghcr.io/spoolframe/spoolframe-server:0.22.0
docker logs spoolframe   # the web UI's address and the setup code
```

Open the address from the log and enter the setup code to start the setup
wizard.

- The server runs as uid 1000 and keeps its state in `/var/lib/spoolframe`.
- To run it as root (`--user 0`), the volume must belong to root: over a
  folder another user owns, the server does not start. Either
  `chown -R root:root` the folder, or run as its owner with
  `--user <uid>:<gid>` (and `--group-add` for the GPU's render group).
- Clients connect on UDP 7420. The web UI and admin API are on 7421.
- The config is `/etc/spoolframe/server.ucl`. Mount your own file there to
  replace it, then `docker kill -s HUP spoolframe` to reload it. Live
  settings apply at once; the rest apply at the next restart.
- With `--network host`, mDNS and Plex discovery also reach the LAN.

### Pick a tag for your GPU

The tags share every layer except the GPU drivers. `:0.22.0` and
`:0.22.0-slim` are for x86-64 and arm64 (Docker picks the host's);
`-nvidia` and `-cpu` are x86-64 only.
`:0.22` follows the newest 0.22 release and `:latest` the newest
release (each also with `-slim`, `-nvidia` and `-cpu`); pin `:0.22.0`
to stay on one.

| Tag | For | Size |
|---|---|---|
| `:0.22.0` (`.#docker`) | Any GPU, or if you are not sure: AMD, Intel, NVIDIA, VMs (virgl), Docker Desktop on Windows (WSL2) | ~1.5 GiB |
| `:0.22.0-slim` (`.#docker-slim`) | A recent AMD or Intel GPU (radeonsi, RADV, ANV, iHD) | ~640 MiB |
| `:0.22.0-nvidia` (`.#docker-nvidia`) | NVIDIA | ~500 MiB |
| `:0.22.0-cpu` | No GPU. The same image as `-nvidia`. | ~500 MiB |

**AMD or Intel:** pass the render node with `--device /dev/dri/renderD128`
and add its group by number, as the image's `/etc/group` has no render
group: `--group-add "$(stat -c %g /dev/dri/renderD128)"`.

**NVIDIA:** install the NVIDIA Container Toolkit and pass `--gpus all` (or
`--device nvidia.com/gpu=all` with CDI). Every tag works.
`NVIDIA_DRIVER_CAPABILITIES` must include `graphics`, because the HDR tone
map runs on NVIDIA's Vulkan driver. The images already set
`compute,video,utility,graphics`.

**No GPU:** the CPU encodes everything. A 4K HDR film to 1080p at real time
takes about 6 cores per stream.

## Run it with systemd

On NixOS, the module in `nix/nixos-module.nix` makes a hardened unit. On
another Linux host, start from
[`contrib/systemd/spoolframe.service`](contrib/systemd/spoolframe.service):
the same hardening, with how to install it at the top. It allows the
Landlock calls the media tools confine themselves with; set
`media.sandbox = "required"` so the server does not start without them.

`secrets.sealing` (by default `"auto"`) seals the master key to the
machine's TPM, or its host key, with `systemd-creds`. That needs root, so
a second unit,
[`contrib/systemd/spoolframe-seal.service`](contrib/systemd/spoolframe-seal.service),
does it before each start, as the module's does. Install both. Without
the seal unit nothing seals the key: under `"auto"` the Server page says
the key is sealed at the next start, at every start. If you do not
install it, set `secrets.sealing = "off"`: the key stays a plain file,
mode 0600, in the state directory.

`/metrics` (`admin.metrics`, off by default) asks for no session: any
process at an address in `admin.metrics_from` (loopback by default) reads
every family, among them how the media tools are confined. An OTLP
collector gets the same with `telemetry.otlp.metrics`.

The OTLP collector also gets iroh's own counters for the server's
endpoint. `/metrics` does not show them. Each is called
`iroh_<group>_<metric>`, and its description is iroh's help text. Each
counts events since the export started (at the server's start, or when
its settings last changed). None of them is a count of what is open now.
The main ones:

- `iroh_socket_num_conns_opened`, `iroh_socket_num_conns_closed`: the
  connections opened and closed.
- `iroh_socket_num_conns_direct`: the connections that became direct at
  some time. Compare its rate with the rate of `num_conns_opened`.
- `iroh_socket_paths_direct`, `iroh_socket_paths_relay`: the direct and
  relayed paths opened to peers. One connection can open several.
- `iroh_socket_relay_conns_success`, `iroh_socket_relay_conns_closed`,
  `iroh_socket_relay_conns_failed`, `iroh_socket_relay_home_change`: the
  connections to relays, and the changes of the home relay. The relay
  connections open now are `relay_conns_success` minus
  `relay_conns_closed`.
- `iroh_socket_send_ipv4`, `iroh_socket_send_ipv6`,
  `iroh_socket_send_relay`, `iroh_socket_recv_data_ipv4`,
  `iroh_socket_recv_data_ipv6`, `iroh_socket_recv_data_relay`: the bytes
  sent and received, by transport. They have no unit, so their names do
  not end in `_bytes`.
- `iroh_net_report_reports`, `iroh_address_lookup_lookups`: the network
  reports and the address lookups.

`iroh_socket_holepunch_attempts` is counted only by the side that dials,
so on a server it stays at about 0. For the server's hole punches, use
`spoolframe_hole_punch_attempts_total` on `/metrics`.

A Prometheus-compatible store can add `_total` to a counter's name,
as its OTLP translation settings say. iroh's per-service
address lookup counts (`service_results`, `service_errors`) are not
sent: iroh-metrics gives them only as text. They can be added once
iroh-metrics can list them as numbers.

## Configuration

The server reads one UCL file. To print every key with its default:

```bash
docker run --rm ghcr.io/spoolframe/spoolframe-server:0.22.0 config defaults
```

Without a config, or without a `plex` section, the server starts "not set
up". Its log shows the web UI's addresses and a setup code that opens the
setup wizard. After setup, every step is a tab under Server › Settings.

The state directory (`--state-dir`) holds the server's key, its database,
its caches and the settings changed at run time. `config show` lists each
setting and where it comes from. `config set` and `config unset` change a
setting on the running server.

To back up the server, see
[Backup and recovery](https://spoolframe.app/docs/backup-and-recovery/).

The server keeps its secrets encrypted on disk under a master key.
`secrets.sealing` says how that key is kept: sealed to the machine's TPM2
or host key with `systemd-creds` (`auto`, once the server's key is saved,
or `host`), or a plain file (`off`, and always without systemd). See
[Configuration](https://spoolframe.app/docs/configuration/).

## AI agents (MCP)

The admin listener serves MCP at `/mcp`. It is off until you turn on
`mcp.enabled` (Settings › MCP).

To connect Claude, add a custom connector with the web UI's address plus
`/mcp`, for example `https://media.example.org/mcp`. Claude registers
itself, the user signs in and approves the scopes, and Claude gets a token.

- Over the Internet this needs `admin.public_url` with TLS. Without it, only
  a client that reaches the server at its own address (an IP or
  `localhost`) can connect.
- Only apps whose redirect URI is in `mcp.allowed_redirects` can sign in.
  The default list has Claude Code, Claude (claude.ai and desktop) and
  Codex. Add other agents in Settings › MCP › Allowed redirects.
- Users see and disconnect their apps in My profile › Connected apps.
  Admins see what the apps did in Server › Audit.

## Building apps

The client SDK is on crates.io as
[`spoolframe-client-sdk`](https://crates.io/crates/spoolframe-client-sdk).
Read its [README](crates/spoolframe-client-sdk/README.md) first: it
explains one `[patch]` line an app should add.

The wire protocol is stable: an app and a server of different releases
still talk to each other. The SDK's Rust, Kotlin and Swift API follows
semver but is not stable: each minor release (0.17 → 0.18) can break it,
while patch releases on one minor line do not. Read the CHANGELOG's
BREAKING entries before moving to a new minor.

## License

The server crates are AGPL-3.0-or-later. The protocol, types, client SDK and
their helper crates are MIT OR Apache-2.0, so any client can link them.
spoolframe-policy is GPL-3.0-or-later. Each crate's `Cargo.toml` states its
license. The texts: [LICENSE](LICENSE) (AGPL-3.0),
[LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE), and
[crates/spoolframe-policy/LICENSE](crates/spoolframe-policy/LICENSE) (GPL-3.0).

Building or changing the server: [MAINTAINER.md](MAINTAINER.md).
