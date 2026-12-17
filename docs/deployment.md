# Deployment

Run **one** Pulih for each storage folder. If two make a backup with the same name in the same place,
each deletes backups of the other. Give them another `prefix` or `path`.

## Docker

As in the [README](../README.md#start-with-docker). A few more things:

- **Linux, and `id -u` doesn't print 1000?** Pulih has the number 1000 in the container and must read
  your files: `sudo chown -R 1000 .`
- **Folders to back up** are mounted read-only, such as `/srv/uploads:/srv/uploads:ro`.
- **Databases in other Compose projects:** add Pulih to their network, and use the name of the service
  as the host.
- **Updating:** pull or build the new image, then `docker compose up -d`.

## Kubernetes

There is no release yet. Push the image to your registry, and use the chart from this repository.

**1. Create a key** on your own computer. The private one stays there:

```bash
pulih keygen
```

**2. Create a Secret** with the passwords:

```bash
kubectl create namespace pulih
```

```bash
kubectl -n pulih create secret generic pulih-secrets --from-env-file=.env
```

**3. Write `values.yaml`.** `config` is the same as [pulih.yaml](configuration.md):

```yaml
image: {repository: registry.example.com/pulih, tag: "0.1.0"}
existingSecret: pulih-secrets
persistence: {size: 20Gi}     # more than the largest backup
config:
  timezone: Asia/Jakarta
  encryption:
    recipients: ["the line from pulih.pub"]
  storage:
    offsite:
      type: s3
      bucket: my-backups
      region: ap-southeast-3
      access_key_id: ${S3_KEY}
      secret_access_key: ${S3_SECRET}
  backups:
    shop-db:
      group: shop
      source: {type: postgres, url: "${SHOP_DATABASE_URL}"}
```

**4. Install it:**

```bash
helm install pulih packaging/helm/pulih --namespace pulih --values values.yaml
```

```bash
kubectl -n pulih exec deploy/pulih -- pulih check
```

The pod passes the `restricted` pod security standard. After a change of `existingSecret`, restart
it with `kubectl -n pulih rollout restart deploy/pulih`.

**On EKS without keys:** leave out the keys of S3, and set
`serviceAccount.annotations."eks.amazonaws.com/role-arn"`. Not yet tested with the real service.

**To restore**, use your own computer with the private key and a `kubectl port-forward` to the
database. Or bring the key into the pod for a moment:

```bash
kubectl -n pulih exec -i deploy/pulih -- sh -c 'cat > /tmp/key; pulih restore shop-db --yes --key /tmp/key; rm /tmp/key' < pulih.key
```

## A server without Docker

Build it with [Rust](https://rustup.rs) 1.89 or newer:

```bash
cargo install --locked --git https://github.com/indev-id/pulih
```

Install the programs of your databases, such as `postgresql-client`, then follow the first lines of
[packaging/pulih.service](../packaging/pulih.service). It runs without root.

From the first release on, [install.sh](../install.sh) gets a ready-made program for Linux and macOS.

## Without a service

`pulih watch` isn't necessary. You can also run `pulih backup` from cron or a CI job. The exit code is
1 when a backup failed.

## Watch it

| How | What |
| --- | --- |
| `pulih status --json` | For your own monitoring. Exit code 1 when a backup failed, is late or is missing somewhere |
| `ping_url` | An uptime service notices when Pulih stops |
| `pulih health` | For containers: whether `pulih watch` still works. Failed backups don't count |
