# Security

What protects your backups, and what doesn't. To report a problem, see [SECURITY.md](../SECURITY.md).

## The layers

| Danger | Protection |
| --- | --- |
| Somebody reads the storage | Every backup is encrypted with [age](https://age-encryption.org) before it leaves the server. The temporary file is encrypted too |
| Encrypted files are collected now and opened by a future quantum computer | Keys of `pulih keygen` are hybrid: they need both X25519 and ML-KEM-768 to be broken |
| Somebody breaks into the server | The server can make backups without the [private key](#the-private-key) |
| Stolen keys are used to delete all backups | [Object lock](#object-lock) in S3 |
| A file is damaged or replaced | A SHA-256 checksum, the authentication of age, and a comparison with the history on the server |
| Somebody puts a backup without encryption into the storage | It is refused as long as encryption is on |
| Somebody listens, or plays the storage | `https://` is required outside private networks, and SSH servers must be known. `pulih check` warns when a database is reached over the internet without encryption |
| Passwords leak | They go to other programs through the environment, not through arguments, and are removed from messages and logs. On the server they can be [locked to the machine](#credentials) |
| A mistake deletes good backups | Old backups go only after a new one is stored, never the newest, and not when the new one shrank suddenly |
| A restore destroys data | The backup is checked completely first, and a target with data is refused without `--overwrite` |
| Backups stop and nobody notices | Notifications, `pulih status`, and `ping_url` for when Pulih itself is gone |
| The program is attacked | No `unsafe` code, no root, a read-only container without capabilities, and no open port except during `pulih link` |

## The private key

Whoever has `pulih.key` can read all backups. If it is lost, they are lost too. Keep it in a password
manager, and one more copy on paper or offline. `pulih init` and `pulih keygen` show how, for example:

```bash
op document create pulih.key --title 'Pulih backup key'
```

```bash
vault kv put secret/pulih key=@pulih.key
```

They never print the key itself, because output often ends up in a log. Two things to avoid: a copy
only inside the Vault that Pulih backs up, which you couldn't open after losing it, and a copy next to
the backups. To see whether a copy is good, run `pulih check --key COPY`.

The safest way is to take it off the server: remove `key_file` from `pulih.yaml`, and delete the file
after you have copied it. Backups still work. To restore, bring it with `--key`. `pulih verify` then
checks checksums, but can't open the files.

## Credentials

The passwords that Pulih uses are on the server, because it makes backups when nobody is there to
type one. So somebody who breaks in can use them too, for example to download a database
themselves. Encrypting them with a key on the same server would not stop that. These do:

**1. Give Pulih as little as it needs.** Then a stolen password can read, but not change or delete.

| Source | A user for Pulih |
| --- | --- |
| PostgreSQL 14 and newer | `CREATE ROLE pulih LOGIN PASSWORD '…'; GRANT pg_read_all_data TO pulih;` |
| MariaDB, MySQL | `GRANT SELECT, SHOW VIEW, TRIGGER, LOCK TABLES, EVENT ON *.* TO 'pulih'@'10.0.0.5';` |
| MongoDB | The built-in role `backup` |
| Algolia | A key with `listIndexes`, `browse` and `settings`. The admin key only for a restore |
| S3 storage | Only its bucket. It needs to delete for `keep`, so add [object lock](#object-lock) |
| Google Drive | The scope `drive.file` in `rclone config`: only files that rclone made, not the rest of your drive |

**2. Let the password work only from the backup server.** In `pg_hba.conf`, for example
`hostssl all pulih 10.0.0.5/32 scram-sha-256`, or a MariaDB user `'pulih'@'10.0.0.5'` as above. A
stolen password is then useless anywhere else.

**3. Run Pulih on its own server**, not on the one that serves the internet. Breaking into the web
server then doesn't give the passwords of Pulih.

**4. Lock the passwords to the machine.** On Linux with systemd 250 or newer, `systemd-creds` encrypts
a password with the TPM chip of the server. The file is useless on any other machine, in a copy of
the disk, or in a backup of `/etc`. `pulih.yaml` stays the same: a `${NAME}` that is not in the
environment is read from the credentials of the service.

```bash
sudo mkdir -p /etc/credstore.encrypted
systemd-ask-password -n "Shop database URL:" | sudo systemd-creds encrypt --with-key=tpm2 \
  --name=SHOP_DATABASE_URL - /etc/credstore.encrypted/SHOP_DATABASE_URL
sudo systemctl edit pulih
```

```ini
[Service]
LoadCredentialEncrypted=SHOP_DATABASE_URL:/etc/credstore.encrypted/SHOP_DATABASE_URL
```

Then remove the line from `pulih.env`, and run `sudo systemctl restart pulih`. Without a TPM chip,
`--with-key=host` uses a key that only root can read: a copy of the file is still useless elsewhere,
but a stolen disk isn't. A command that you run by hand gets them the same way:

```bash
sudo systemd-run --pipe --wait --uid=pulih -E PULIH_DATA_DIR=/var/lib/pulih \
  -p LoadCredentialEncrypted=SHOP_DATABASE_URL:/etc/credstore.encrypted/SHOP_DATABASE_URL \
  pulih --config /etc/pulih/pulih.yaml status
```

This still doesn't stop somebody who is root on the running server: they can ask systemd for the
password, as Pulih does. Points 1 to 3 are what limit that.

`pulih check` warns when a password is written into `pulih.yaml`, and when every user on the server
can read `.env` or `pulih.env`.

## Object lock

With `object_lock_days: 14`, S3 itself refuses to delete or change a backup for 14 days, whoever asks,
including you and Amazon's support. Retention deletes later. Create the bucket with object lock, and
check the price first: you pay for these files until the time is over.

Without object lock, somebody on the server can delete the backups with the same key that stores them.

## What is not protected

- **Names and sizes.** Whoever sees the storage can read the `.json` files: names of backups, groups,
  tags, databases and the server, with times and sizes
- **A storage that lies from the start.** The `.json` files aren't signed. On the server that made the
  backups, the history notices a replaced backup. A new computer has no history to compare with. There,
  somebody who can write to the storage could give you another backup, encrypted with your public key
- **A server that is already broken into.** It can read the databases with the passwords of Pulih,
  and store bad backups. Object lock keeps the good ones from before, and [a user with few
  rights](#credentials) limits the rest
- **Links.** Whoever has a link can download the encrypted file until it expires. Pulih serves over
  plain `http://` in your network, so others there could see the link
- **Hooks and commands** in `pulih.yaml` run with the rights of Pulih. Only trusted people should be
  able to change that file
