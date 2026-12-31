# Changelog

## Unreleased

- Backups can be stored in Google Drive, OneDrive, Dropbox and everything else that rclone knows, with
  the storage `type: rclone`. rclone is in the Docker image, which is about 37 MB larger to
  download because of it
- The README lists every source and every destination

## 0.4.0

- A `${NAME}` that is not in the environment is read from the systemd credentials of the service.
  With `systemd-creds`, the passwords can be locked to the machine
- `pulih check` warns when every user on the server can read `.env` or `pulih.env`
- The security docs explain how to keep the passwords of Pulih safe
- The Docker image no longer fails to build now and then, when Intel and ARM are built together

## 0.3.0

- A daily report of every backup, for channels with `report` in `on`. It is off by default, and
  `on: [failure, report]` makes a quiet channel. In Slack and email it is a table. `pulih report`
  shows it
- `note` on a backup, shown in its notifications
- In Slack, a failed backup, and a daily report with one, calls `@channel`. This is new, so a
  channel that should stay quiet needs `mention: none`. `mention` can also pick `here`, a person or
  a user group
- Slack messages list their details, with names as code and a problem in a code block

## 0.2.0

- Backups of Typesense and Algolia
- A bucket can be backed up in part: `prefixes` for some folders, `exclude` for patterns to leave
  out, and `newer_than` for only recent objects
- Every notification starts with "Pulih:", so it's clear where it comes from

More about the new sources:

- Typesense: collections with their documents, aliases, synonyms, curations, stopwords and
  presets. Typesense 30 and older versions
- Algolia: indices with their records, settings, synonyms and rules, and their replicas. A
  restore replaces each index in one step, so searches keep working. It is tested against a stand-in
  of Algolia's API, not yet against a real account

## 0.1.0

The first release:

- Backups of PostgreSQL, MySQL, MariaDB, MongoDB, ClickHouse, Elasticsearch, OpenSearch, Redis, Valkey,
  SQLite, etcd, Consul, Vault, RabbitMQ, S3 buckets, files with their ACLs and attributes, and the
  output of any command
- Storage in S3, in folders and on servers with SSH, all at the same time
- Encryption with age and post-quantum keys. The private key isn't needed to make backups
- Retention with a good default, and for each storage or backup if needed. S3 object lock
- Restore with one command, to the same or another place, after a complete check
- Download links that expire
- Groups and tags, `status`, a live `monitor`, and scheduled checks of stored backups
- Messages to Slack, Discord, Telegram, email and webhooks
- Docker image, Helm chart, systemd service and installer
