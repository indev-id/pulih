# Contributing

Thanks for helping. A report about a restore that didn't work is worth as much as code.

- **Issues are public.** Remove addresses, names and passwords first.
- **A security problem** is reported [privately](SECURITY.md).
- For anything bigger than a small fix, open an issue first.

## Check your change

```bash
cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test
```

Without Rust installed, use Docker:

```bash
docker build -t pulih-dev -f packaging/dev.Dockerfile packaging
```

```bash
docker run --rm -v "$PWD:/src" -v pulih-cargo:/usr/local/cargo/registry -v pulih-target:/target pulih-dev cargo test
```

Back up real servers, destroy their data, restore it and compare. It needs only Docker:

```bash
sh tests/lab/run.sh
```

```bash
sh tests/lab/services.sh
```

```bash
sh tests/lab/server.sh
```

The same for the Helm chart, in a real Kubernetes inside Docker. It also needs Helm:

```bash
sh tests/lab/kubernetes.sh
```

## Add a source or a storage

Sources are in [src/source](src/source), storages in [src/storage](src/storage). A new one needs a
place in the lab that destroys the data and restores it.

## What must stay true

- Nothing unencrypted is written to a disk or sent to a storage, unless encryption is switched off.
- Passwords are never arguments of a program, and never shown.
- A restore checks the whole backup before it changes anything.
- Retention never deletes the newest backup.
- Every backup can be opened without Pulih.

## License

Pulih is under the [GPL-3.0-or-later](LICENSE). By contributing you agree that your work is published
under it too. You keep your copyright.

## Pictures

`python3 assets/brand/build.py` draws the banner. The terminal pictures are real output, made with
[Codeshot](https://codeshot.io/terminal): theme Dracula, backdrop Mint, size 13.
