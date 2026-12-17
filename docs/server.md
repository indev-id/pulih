# Back up a whole server

Pulih saves what you can't install again: settings, users, files and databases. To bring a server back,
you install the same Linux, and put these on top. This works on any machine, also on a larger one or at
another provider.

For an exact copy that starts by itself, the snapshots of your provider or of Proxmox are simpler. Pulih
can save the [image of a disk](#an-image-of-a-disk), but doesn't make it bootable.

## What to save

This is for Debian and Ubuntu. Pulih runs on the server itself, not in Docker:

```yaml
data_dir: /var/lib/pulih

encryption:
  recipients_file: /etc/pulih/pulih.pub

storage:
  backup: {type: local, path: /mnt/backup}     # better another server, or S3

backups:
  system:
    # The list of what was installed.
    before: [sh, -c, "apt-mark showmanual > /var/lib/pulih/packages.txt"]
    source:
      type: files
      paths: [/etc, /home, /opt, /root, /srv, /usr/local, /var/spool/cron, /var/www, /var/lib/pulih/packages.txt]
      exclude: ["**/.cache", "**/node_modules", /root/pulih.key]
      one_filesystem: true
```

- **Remove paths that you don't have**, because a missing one is an error. Add the folders of your
  programs, such as `/var/lib/grafana`.
- **Don't save all of `/var/lib`.** It has the list of installed packages, which must not come from
  another server, and files of databases, which can't be copied while they run.
- **Databases** get [their own backup](configuration.md#sources), next to this one.
- **On Fedora and RHEL**, use `dnf repoquery --userinstalled --qf '%{name}\n'` for the list.
- **`one_filesystem`** leaves out disks and shares that are mounted inside these folders. Give each one
  its own line in `paths` if you want it. Parts of Btrfs (subvolumes) count as another disk, too.

These files belong to many users, so Pulih must be able to read all of them. Run it as root, or with
[packaging/pulih.service](../packaging/pulih.service) and the one right that its comment describes. That
is enough to read everything, but not to change anything. If you store backups in a folder, add it to
`ReadWritePaths` there.

Keep the private key somewhere else. A copy that is only inside its own backup helps nobody.

## Bring it back

**1. Install the same version of the same Linux**, and Pulih. Get the files into an empty folder. Run
all of this as root, because only root can give files to their owners:

```bash
pulih restore system --to /restored --key pulih.key
```

**2. Users first**, before any package makes its own with other numbers. After this, the passwords and
SSH keys of the old server are valid:

```bash
cp -a /restored/etc/passwd /restored/etc/shadow /restored/etc/group /restored/etc/gshadow /etc/
```

**3. Install the programs.** Copy `/restored/etc/apt` first, if you use other sources than those of Debian:

```bash
apt-get update
```

```bash
xargs apt-get install -y < /restored/var/lib/pulih/packages.txt
```

**4. Put your files back:**

```bash
cp -a /restored/home /restored/opt /restored/root /restored/srv /restored/usr /restored/var /
```

**5. Settings, one program at a time**, such as `cp -a /restored/etc/nginx /etc/`. Don't copy all of
`/etc`: `fstab`, `machine-id`, the network and the boot loader belong to the new machine.

**6. Restore the databases** ([how](restore.md)), restart, and look whether everything runs. With SELinux,
run `restorecon -R /home /srv` as well.

Try this once on a small virtual machine. It also shows what is missing in `paths`.

## What is kept

Owners, permissions, times, symbolic and hard links, ACLs, capabilities (`setcap`) and other extended
attributes. If the new place doesn't take an attribute, you get a warning. Not kept: sockets, pipes,
devices and the labels of SELinux.

If you unpack the backup without Pulih, as root: `tar --acls --xattrs --xattrs-include='*' -xpf`. GNU tar
leaves out the few attributes that contain a line break, and says so. `bsdtar` has all.

## An image of a disk

For a server that you can't install again. It needs LVM with some free space (`vgs` shows it), and root.
The snapshot only takes what changes while the backup runs:

```yaml
storage:
  backup: {type: local, path: /mnt/backup}

backups:
  disk-image:
    retries: 0
    before: [lvcreate, --snapshot, --name, pulih, --size, 5G, /dev/vg0/root]
    source:
      type: command
      run: [dd, if=/dev/vg0/pulih, bs=4M]
      extension: img
    after: [lvremove, --yes, /dev/vg0/pulih]
```

Run `fstrim -av` now and then, or files that you deleted long ago are saved, too.

This is **one volume**, without the partitions, the boot loader or a separate `/boot`. To put it back, start
the server with a rescue system, make a volume of at least the same size, and write the image to it.
Everything that was on the volume is lost, so look first whether the backup is good:

```bash
pulih verify disk-image --key pulih.key
```

```bash
pulih download disk-image --key pulih.key --output - | dd of=/dev/vg0/root bs=4M conv=fsync
```

A database in such an image is like one after a power failure. It usually starts, but give it its own
backup anyway.
