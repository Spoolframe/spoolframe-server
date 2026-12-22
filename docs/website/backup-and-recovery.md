# Website text for RFC-012: backup and recovery

Text for the website repository (`site/pages/`), to go out with 0.21.
RFC-013's sealing adds to it: see `sealed-secrets.md`. The first part is
a new page. The parts after it go into existing pages.

---

## New page: "Backup and recovery"

### What a backup is

A backup is one file that rebuilds your server on a new disk or a new
machine. Make one after setup, and again after big changes.

A backup holds:

- the database: accounts, passkeys, watch state, playlists and the
  settings kept there;
- the server's identity: its key (`endpoint.key`) and its server id
  (`server.id`). Apps pin the key. App passkeys need the server id;
- the key of your own relay (`relay.key`), if the server runs one. Apps
  that use the relay know it by this key;
- the secrets (`secrets/`): the Plex token and the other tokens;
- the settings changed in the web UI (`runtime.ucl`);
- the playlist covers that people uploaded.

A backup does not hold:

- the config file. Keep your own copy of it;
- the relay certificates. The server gets new ones;
- images, subtitles, previews, optimized copies and caches. The server
  makes them again;
- your media files.

### Make a backup in the web UI

1. Go to **Server › Backup**. Only an admin can do this. If you signed
   in more than 10 minutes ago, the server asks you to confirm who you
   are.
2. Select **Generate a password** (recommended) or **Use my own**. Your
   own password must have 12 characters or more.
3. Click **Make a backup**.
4. If the server generated the password, it shows the password one
   time. Copy it and keep it in a safe place, apart from the file.
5. Click **Download**. The link works one time, for 10 minutes. The
   download, too, needs a sign-in in the last 10 minutes.
6. Make sure that the file is in your downloads. Then click **I have the
   file**. If the file is not there, make another backup.

The file is `spoolframe-<server>-<date>.zip`.

### Make a backup with the CLI

Run this on the server's machine, as the user that the server runs as.
The server can continue to run.

```sh
spoolframe-server backup /path/to/spoolframe-backup.zip
```

The command asks for the password two times. Other options:

- `--generate-password`: the server makes a long random password and
  prints it one time.
- `--password-stdin`: the command reads the password from standard
  input.

The command never takes a password as an argument.

### Passwords

> Anyone who gets this file can try to guess its password. It contains
> your server's identity and your Plex access. Use a long password you
> use nowhere else, or generate one.

The backup is encrypted. Each guess at the password costs much memory
and time (Argon2id, 256 MiB). But a bad password can still be guessed.
If you lose the password, nobody can open the backup.

### Restore a backup

1. Stop the server.
2. Run, as the user that the server runs as, or as root:

   ```sh
   spoolframe-server restore /path/to/spoolframe-backup.zip
   ```

3. Type the password.
4. Put your config file in place, then start the server.

The restore checks the password and all of the file before it writes
anything. If the password is wrong or the file is damaged, nothing
changes.

The restore does not write into a state directory that has files in it.
To replace what is in a state directory, add `--replace`. The old files
are moved into a new `.before-restore-<random>` directory, in the state
directory. They are not deleted. When the restored server works, you can
delete that directory.

If a move fails part of the way through, the restore puts everything
back as it was. If it cannot, the error says where the old files are.

The restore does not run while the server runs. While it runs, the
server does not start.

A backup from an older server is updated at the next start. A backup
from a newer server is refused: install that version or a newer one
first.

**Do not run two servers with the same identity at the same time.** Stop
the old server before you start the restored one.

### Take one file out of a backup

Only `spoolframe-server` can open a backup. A zip tool cannot. To get
one file out without a restore:

```sh
spoolframe-server backup open /path/to/spoolframe-backup.zip /path/to/new-directory
```

The directory must not exist. The command makes it and puts the files
in it.

### The recovery phrase

The recovery phrase is the server's identity key, written as 24 words.

- **What it brings back:** the server's identity. Apps that paired with
  the server connect again. They do not pair again.
- **What it does not bring back:** accounts, watch state, settings and
  tokens. Only a backup brings these back.

To see the phrase:

- In the web UI: **Server › Recovery phrase**. The page shows a sheet to
  print. Click **Print**. Then click **I have saved this**.
- With the CLI: `spoolframe-server identity phrase`.

The phrase has no password. **Anyone who reads it can pose as your
server.** Keep it on paper, or on an encrypted drive. If you save it as a
file, save it directly there. Do not save it to Downloads or to a synced
folder.

This is the **server's** phrase. A person's identity phrase uses words
from the same list, but the two cannot be swapped: an app refuses a
server's phrase (it says the words do not check out), and `identity
restore` refuses a person's (it says it is a personal phrase). Do not
mix the two up.

To restore the identity from the phrase, stop the server, then run:

```sh
spoolframe-server identity restore
```

The command asks for the 24 words and the server id. It does not write
over a different identity. To write over it, add `--replace`; the old
key is kept beside it.

### The server id

The server id is printed beside the words. It is not secret, and it is
not in the phrase. App passkeys need it, so `identity restore` asks for
it.

### A server that lost its key

The server makes a new identity key only in a new state directory. If
`endpoint.key` is gone, but the state directory has a server id or a
database with users, the server does not start, and says so. It makes
nothing: a new key would be a new server, and every app that paired
would refuse it. Choose one way back, with the server stopped:

- **A backup:** `spoolframe-server restore <file> --replace`. Everything
  comes back.
- **The recovery phrase:** `spoolframe-server identity restore`. The
  identity comes back; apps connect again.
- **Neither:** `spoolframe-server identity new --replace`. The server
  keeps its accounts, watch state, settings and server id, under a new
  identity key. The old key file, if there is one, is kept beside it.
  Then:
  - Apps that paired see that the server's identity changed, and ask
    you to approve the new one.
  - Paired servers must pair again.
  - Secrets that cannot be opened without the old master key are kept
    aside in `unsealable-<time>/`. Set them again (the Plex sign-in, OIDC
    client secrets).
  - The new key is not saved yet: the banner comes back. Make a backup.

Without `--replace`, `identity new` changes nothing.

### The banner

Until the server's key is saved, admins see a banner: **Back up your
server's key.** The banner goes away when you download a backup and
confirm **I have the file**, or when you confirm **I have saved this** on
the recovery sheet. A download alone does not count: the server cannot
see whether your browser kept the file. **Later** hides
it for 7 days. A new identity brings the banner back.

### Plain HTTP

If you open the web UI with plain HTTP from another machine, the backup
page and the recovery sheet show a warning: the password, the file and
the phrase cross the network without encryption. Use the server's HTTPS
address, or an SSH tunnel to `http://localhost`.

---

## Add to `docs-1a-docker.html`

### Backup and restore in Docker

Make a backup while the container runs:

```sh
docker exec -it spoolframe spoolframe-server backup /var/lib/spoolframe/backup.zip
docker cp spoolframe:/var/lib/spoolframe/backup.zip .
docker exec spoolframe rm /var/lib/spoolframe/backup.zip
```

Restore into a new, empty volume, with the server stopped:

```sh
docker run --rm -it -v spoolframe-new:/var/lib/spoolframe -v "$PWD":/backup \
  ghcr.io/spoolframe/spoolframe-server:0.21.3 restore /backup/backup.zip
```

Then start the server on the new volume. Docker keeps the data volume
on the host's disk, in the clear. Encrypt the disk that holds the data
volume.

## Add to `docs-1b-nixos.html`

### Backup and restore on NixOS

Make a backup as root. The server can continue to run. As root, the
command opens the sealed master key (see "Secrets sealed to the
machine"), then works as the owner of the state directory; as the
service's user it cannot open the sealed key:

```sh
sudo spoolframe backup /root/spoolframe-backup.zip
```

Restore with the service stopped:

```sh
sudo systemctl stop spoolframe
sudo spoolframe restore --replace backup.zip
sudo systemctl start spoolframe
```

Run as root, the restore works as the owner of the state directory: the
restored files are theirs, and it does nothing there that they cannot
do. The backup file itself is read as root. The restore makes a new
master key for this machine; `spoolframe-seal` seals it at the start.

## Add to `docs-3-settings.html`

### Server › Backup and recovery

The Server page has a **Backup and recovery** card with two actions:

- **Back up**: makes one file that rebuilds the server. See "Backup and
  recovery".
- **Recovery phrase**: shows the server's key as 24 words, on a sheet to
  print.

Until the server's key is saved, admins see the banner **Back up your
server's key**, with **Back up**, **Show recovery phrase** and **Later**.

## `README.md` (done in this repository)

One line, under Configuration, points to the "Backup and recovery" page.
