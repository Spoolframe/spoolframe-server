# Website text for RFC-013: secrets sealed at rest

Text for the website repository (`site/pages/`), to go out with 0.21,
beside RFC-012's "Backup and recovery". Each part goes into the page its
heading names.

---

## Add to `docs-2-configuration.html`

### `secrets.sealing`

The server keeps its secrets encrypted on disk: its identity key
(`endpoint.key`), the key of your own relay (`relay.key`) and the tokens
in `secrets/`. One master key encrypts them all. This setting says how
the master key is kept.

```ucl
secrets {
  sealing = "auto";
}
```

| Value | The master key |
|---|---|
| `auto` (default) | Sealed to the TPM2 if the machine has one, else to the host key, **after the server's key is saved**. Until then, a plain file. |
| `host` | Sealed to the host key (`/var/lib/systemd/credential.secret`). Never the TPM. |
| `off` | A plain file, `master.key`, mode 0600, in the state directory. The same protection as before 0.21. |

"Saved" means that an admin downloaded a backup and then confirmed **I
have the file**, made a backup with `spoolframe-server backup`, or
confirmed **I have saved this** on the recovery sheet. A download alone
is not enough: the server cannot see whether the browser kept the file.
Nobody is sealed without a way back.

`systemd-creds` does the sealing, as root, before the server starts:
`spoolframe-server secrets seal`. The NixOS module runs it for you.
Without systemd (Docker), the master key stays a plain file, whatever
this setting says.

A change takes effect at the next start. The server seals the master key
again, or makes it a plain file again. It does not encrypt the secrets
again.

Set `secrets.sealing` in the config file. The server ignores it in its
runtime settings (`runtime.ucl`): the sealing runs as root, and the
runtime settings are the server user's file.

The Server page shows which is in use, under **Secrets on disk**.

## Add to `docs-1b-nixos.html`

### Secrets sealed to the machine

Set `services.spoolframe.secretSealing` to `"auto"` (default), `"host"`
or `"off"`. It sets `secrets.sealing`.

The module adds a unit, `spoolframe-seal.service`. It runs as root before
each start of `spoolframe.service`, and:

- makes the master key, or seals it, as `secretSealing` says;
- encrypts secrets that are still in the clear (a server older than
  0.21 left them so);
- keeps the sealed key in `/etc/credstore.encrypted/spoolframe-master-key`.

systemd gives the sealed key to the server, decrypted, in
`/run/credentials`, which is in memory. The key is not bound to PCRs: the
server starts after kernel, firmware and bootloader updates.

**On an impermanent root** (a root file system wiped at each boot), keep
these across boots, beside the state directory:

- `/etc/credstore.encrypted`: the sealed key, and any earlier one kept as
  `spoolframe-master-key.<time>.old`;
- `/var/lib/systemd/credential.secret`: the host key, which seals the key
  when there is no TPM (`auto`), or always (`host`).

If one of these is on a file system kept in memory (tmpfs), the sealed
key would be gone at the next boot. Then `auto` keeps the master key
plain, and logs a warning; `host` stops the server's start, and says
which directory to keep.

Lose either and the server cannot open its secrets: only a backup
restores everything. If `/etc/credstore.encrypted` cannot be written,
`auto` keeps the master key a plain file and logs a warning.

On the first start after setup there is no state directory yet. The
server makes a plain master key; with `auto`, it stays plain until you
save the server's key. The start after that seals it.

What sealing protects:

| Setup | Protects against | Does not protect against |
|---|---|---|
| With a TPM | a copied state directory; a copied or stolen disk | root on this machine; another system booted on this machine |
| Without a TPM | a copy of the state directory alone | a stolen disk, or a copy of the whole system: the host key is on it |

Make backups as root. As root the CLI opens the sealed key, then works as
the owner of the state directory:

```sh
sudo spoolframe backup /root/spoolframe-backup.zip
```

As the `spoolframe` user, the CLI cannot open the sealed key.

**Before you replace the TPM or the motherboard**, set `secretSealing =
"host"` or `"off"` and restart the server. A key sealed to a TPM opens
only on that TPM.

### Your own relay

`services.spoolframe-relay` keeps its key, `relay.key`, encrypted under
a master key, `master.key`, in the same directory. The relay needs a
directory of its own: it does not start in a server's state directory
(one with `spoolframe.db`), and says so. Nothing seals that
master key. **The encryption protects nothing there**: anyone who can
read `/var/lib/spoolframe-relay` can read the relay's key.

## Add to `docs-1a-docker.html`

### Secrets on disk in Docker

Docker has no systemd, so the server cannot seal its master key. It is a
plain file, `master.key`, in the data volume, beside the secrets it
encrypts. **This is the same protection as before 0.21: none more.**
Anyone who can read the data volume can read the secrets.

Encrypt the disk that holds the data volume.

### The server as root in Docker

The image runs the server as uid 1000. If you run it as root
(`--user 0`), the data volume must belong to root too. Root does not
write in another user's folder: over a volume that uid 1000 owns, the
server does not start, and says so before it changes anything. Do one of
these:

- To keep running as root, give the volume's folder to root:
  `chown -R root:root <folder>` (for a named volume, run it in a
  container that mounts the volume).
- Or run the server as the folder's owner: `--user 1000:1000` (the
  owner's uid and gid). For a GPU at `/dev/dri`, add the render node's
  group by number, as the image's `/etc/group` has no render group:
  `--group-add "$(stat -c %g /dev/dri/renderD128)"`.

## Add to "Backup and recovery"

### Backups and sealed secrets

A backup holds the secrets decrypted, protected by the backup's password
only. It never holds the master key, the sealed key or the encrypted
files: they open nothing on another machine.

A restore makes a new master key for this machine and encrypts the
secrets with it. With sealing on, the next start seals the new key. So a
backup restores on a different machine, with the same identity.

Run the restore as root, or as the user the server runs as. It does not
need the old machine's TPM.

### When the server cannot open its secrets

A cleared or replaced TPM (a new motherboard, an fTPM reset, some BIOS
updates), or a lost `/var/lib/systemd/credential.secret` on a machine
without a TPM, makes the sealed key unreadable. The server then does not
start, and says so. It never makes a new identity.

- **A backup restores everything.** Restore it with `--replace`.
- **The recovery phrase restores the identity only.** Apps that paired
  connect again. The Plex sign-in and the other tokens must be set again.
  Run `sudo spoolframe-server identity restore --replace`. If the sealed
  key is still in `/etc/credstore.encrypted` and does not open, the
  command changes nothing and says so: a TPM that comes back would open
  it again. When you are sure it will not, move
  `/etc/credstore.encrypted/spoolframe-master-key` to a safe place (keep
  it) and run the command again. It then keeps the secrets it cannot
  open aside, in `unsealable-<time>/`.
- **Neither a backup nor the phrase:** run
  `sudo spoolframe-server identity new --replace`. The server keeps its
  data and its server id under a new identity key; apps ask to approve
  the change, and the tokens must be set again. See "A server that lost
  its key".

A restore with `--replace` keeps what was there in
`.before-restore-<random>/`, encrypted under the old master key. The
restore says which key opens it. If that is the sealed key, the next
start keeps it as
`/etc/credstore.encrypted/spoolframe-master-key.<time>.old`: keep that
file as long as you keep the copy. Sealing never removes a sealed key
that is not the one in use.

To change away from the TPM, set sealing to `host` or `off` **before**
you replace the hardware.

## `CHANGELOG.md`, `README.md` and `ARCHITECTURE.md` (done in this repository)

The changelog says: back up first; sealing starts at the start after the
key is saved; a server older than 0.21 does not start on encrypted keys.
