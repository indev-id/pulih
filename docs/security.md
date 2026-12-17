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
| Passwords leak | They go to other programs through the environment, not through arguments, and are removed from messages and logs |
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
- **A server that is already broken into.** It can read the databases, and store bad backups. Object
  lock keeps the good ones from before
- **Links.** Whoever has a link can download the encrypted file until it expires. Pulih serves over
  plain `http://` in your network, so others there could see the link
- **Hooks and commands** in `pulih.yaml` run with the rights of Pulih. Only trusted people should be
  able to change that file
