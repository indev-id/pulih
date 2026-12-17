# Changelog

## Unreleased

The first version:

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
