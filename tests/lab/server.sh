#!/bin/sh
# Follows docs/server.md: saves a Debian server, builds it again on a new one, and compares.
# Then the same for the image of an LVM volume. Needs only Docker.
#
#   sh tests/lab/server.sh            everything, then clean up
#   KEEP=1 sh tests/lab/server.sh     leave the servers running, to look around
#   REQUIRE_LVM=1                     fail when the kernel cannot do the last part
set -eu
cd "$(dirname "$0")"
temporary=$(mktemp -d)
image=${PULIH_IMAGE:-pulih}

ok() { echo "ok   $*"; }
fail() { echo "FAIL $*" >&2; exit 1; }
same() { [ "$2" = "$3" ] && ok "$1" || fail "$1: expected '$2' but got '$3'"; }
old() { docker exec -i pulih-old "$@"; }
new() { docker exec -i pulih-new "$@"; }
disk() { docker exec -i pulih-disk "$@"; }
remove() {
    # The volume is in the kernel of the host. Only the one of this lab.
    disk sh -c 'vgremove --force --yes pulihlab; losetup --detach "$(cat /loop)"' >/dev/null 2>&1 || true
    docker rm -f pulih-old pulih-new pulih-disk >/dev/null 2>&1 || true
    docker volume rm pulih-server >/dev/null 2>&1 || true
}
cleanup() { [ "$1" = 0 ] || tail -15 "$temporary/log" >&2; rm -rf "$temporary"; [ -n "${KEEP:-}" ] || remove; }
exec 3>&2
# shellcheck disable=SC2154
trap 'code=$?; exec 2>&3; cleanup $code; [ $code = 0 ] || echo "Stopped with code $code" >&2' EXIT

# The examples of the documentation, word for word.
example() { awk -v want="$1" '/^```yaml/ { n++; on = 1; next } /^```/ { on = 0 } on && n == want' ../../docs/server.md; }

remove
[ -n "${PULIH_IMAGE:-}" ] || docker build -q -t pulih ../.. >/dev/null
docker create --name pulih-new "$image" >/dev/null
docker cp -q pulih-new:/usr/local/bin/pulih "$temporary/pulih"
docker rm pulih-new >/dev/null

echo "== A server"
for name in old new; do
    docker run -d --init --name pulih-$name --cap-add DAC_READ_SEARCH -v pulih-server:/mnt/backup debian:13 sleep infinity >/dev/null
    docker cp -q "$temporary/pulih" pulih-$name:/usr/bin/pulih
done
old sh -eu >"$temporary/log" 2>&1 <<'SH'
export DEBIAN_FRONTEND=noninteractive
apt-get update -q
apt-get install -qy acl attr libcap2-bin cron nginx-light
# In another order than on the new server, so the numbers differ.
useradd --system pulih
useradd --create-home --shell /bin/bash ana
useradd --create-home bob
echo 'ana:a password' | chpasswd
mkdir -p /srv/app/shared /home/ana/.ssh /home/ana/.cache /var/lib/pulih /etc/pulih /root
echo 'ssh-ed25519 AAAA ana' > /home/ana/.ssh/authorized_keys
echo noise > /home/ana/.cache/noise
chown -R ana: /home/ana && chmod 700 /home/ana/.ssh
echo '17 3 * * * true' | crontab -u ana -
echo 'server { listen 8080; root /srv/app; }' > /etc/nginx/sites-enabled/default
echo hello > /srv/app/index.html
cp /bin/true /usr/local/bin/low-port && cp /bin/true /usr/local/bin/break
setcap cap_net_bind_service+ep /usr/local/bin/low-port
# These two, and the number 1034 below, have a line break in their bytes.
setcap cap_fowner,cap_dac_override+ep /usr/local/bin/break
chmod u+s /srv/app/index.html
ln /srv/app/index.html /srv/app/same.html
ln -s index.html /srv/app/link.html
ln -s /nowhere /srv/app/broken
setfacl -m u:bob:rw,u:1034:r /srv/app/index.html
setfacl -d -m g:www-data:rwx /srv/app/shared
setfattr -n user.color -v 'two
lines' /srv/app
chown ana:www-data /srv/app/shared && chmod 2770 /srv/app/shared
touch -d 2001-02-03 /srv/app/old
echo 'only root' > /etc/secret && chmod 600 /etc/secret
SH
example 1 | old sh -c 'cat > /etc/pulih/pulih.yaml'
old sh -c 'cd /etc/pulih && pulih keygen >/dev/null 2>&1 && mkdir -p /var/www && mv pulih.key /root/'
docker cp -q pulih-old:/root/pulih.key "$temporary/pulih.key"

# Without root, with the one right of packaging/pulih.service.
old sh -c 'chown -R pulih /var/lib/pulih /mnt/backup
    setpriv --reuid pulih --regid pulih --clear-groups --inh-caps=-all,+dac_read_search --ambient-caps=-all,+dac_read_search \
        pulih backup' >>"$temporary/log" 2>&1
ok "a backup without root"

state() {
    "$1" sh -eu -c 'cd /
        find home opt root srv usr/local var/spool/cron var/www etc/nginx ! -path "*/.cache*" ! -name pulih.key ! -path root \
            -printf "%p %M %U %G %l " \( -type d -printf "\n" -o -printf "%n %s %TY-%Tm-%Td\n" \) | sort
        find home srv usr/local ! -type l ! -path "*/.cache*" | sort > /tmp/names
        xargs getfacl -n < /tmp/names
        xargs getfattr -d -m "^(user|security.capability)" < /tmp/names
        getcap -r usr/local
        stat -c %i srv/app/index.html srv/app/same.html | uniq | wc -l
        crontab -l -u ana
        grep ana /etc/shadow
        apt-mark showmanual' 2>>"$temporary/log"
}
state old > "$temporary/before"

echo "== A new one"
docker cp -q "$temporary/pulih.key" pulih-new:/pulih.key
example 1 | new sh -c 'mkdir -p /etc/pulih && cat > /etc/pulih/pulih.yaml'
new sh -eu >>"$temporary/log" 2>&1 <<'SH'
export DEBIAN_FRONTEND=noninteractive
pulih restore system --to /restored --key /pulih.key --yes > /restore.log 2>&1
cat /restore.log
! grep -i 'could not be set' /restore.log
cp -a /restored/etc/passwd /restored/etc/shadow /restored/etc/group /restored/etc/gshadow /etc/
apt-get update -q
xargs apt-get install -y < /restored/var/lib/pulih/packages.txt
cp -a /restored/home /restored/opt /restored/root /restored/srv /restored/usr /restored/var /
cp -a /restored/etc/nginx /etc/
SH
state new > "$temporary/after"
diff "$temporary/before" "$temporary/after" > "$temporary/diff" || { head -30 "$temporary/diff" >&2; fail "the new server is different"; }
ok "the new server has the same files, rights, users and programs"
same "the private key is not in the backup" "" "$(new sh -c 'find /restored -name pulih.key')"
new nginx
same "its web server works" "hello" "$(new perl -MIO::Socket::INET -e '$s = IO::Socket::INET->new("127.0.0.1:8080"); print $s "GET / HTTP/1.0\r\n\r\n"; while (<$s>) { $b .= $_ } print $b =~ s/.*\r\n\r\n//sr')"

new sh -c 'pulih download system --key /pulih.key -o /system.tar && mkdir /tar && tar --acls --xattrs --xattrs-include="*" -xpf /system.tar -C /tar' >>"$temporary/log" 2>&1
same "tar restores capabilities and links" "cap_net_bind_service=ep 2" "$(new getcap -n /tar/usr/local/bin/low-port | cut -d' ' -f2) $(new stat -c %h /tar/srv/app/same.html)"

echo "== The image of a disk"
# Docker on a Mac has no snapshots in its kernel.
if ! docker run --rm --privileged -v /lib/modules:/lib/modules:ro debian:13 sh -c \
    '(apt-get update -q && apt-get install -qy kmod) >/dev/null 2>&1; modprobe dm_snapshot' 2>>"$temporary/log"; then
    [ -z "${REQUIRE_LVM:-}" ] || fail "this kernel has no LVM snapshots"
    echo "skip: this kernel has no LVM snapshots"
    exit 0
fi
docker run -d --init --privileged --name pulih-disk -v /dev:/dev -v pulih-server:/mnt/backup debian:13 sleep infinity >/dev/null
docker cp -q "$temporary/pulih" pulih-disk:/usr/bin/pulih
docker cp -q "$temporary/pulih.key" pulih-disk:/pulih.key
example 2 | sed 's/vg0/pulihlab/g; s/5G/20M/' | disk sh -c 'mkdir -p /etc/pulih && cat > /etc/pulih/pulih.yaml'
disk sh -eu >>"$temporary/log" 2>&1 <<'SH'
apt-get update -q
DEBIAN_FRONTEND=noninteractive apt-get install -qy --no-install-recommends lvm2 e2fsprogs
truncate -s 300M /disk
losetup --find --show /disk > /loop
loop=$(cat /loop)
# No udev in here, and no look at the disks of the host.
cat > /etc/lvm/lvmlocal.conf <<CONF
devices { filter = [ "a|^$loop\$|", "r|.*|" ] use_devicesfile = 0 }
activation { udev_sync = 0 udev_rules = 0 }
CONF
vgcreate pulihlab "$loop"
lvcreate --yes --size 100M --name root pulihlab
mkfs.ext4 -q /dev/pulihlab/root
mkdir /live && mount /dev/pulihlab/root /live
head -c 20000000 /dev/urandom > /live/big && sync
(cd /live && sha256sum big) > /sum
cd /etc/pulih && pulih keygen >/dev/null 2>&1
echo 'encryption: {recipients_file: pulih.pub}' >> pulih.yaml
# Somebody writes all the time.
(while :; do date >> /live/log; done) & writer=$!
pulih backup
kill "$writer"
! lvs pulihlab/pulih
umount /live
dd if=/dev/zero of=/dev/pulihlab/root bs=4M || true
pulih download disk-image --key pulih.key --output - | dd of=/dev/pulihlab/root bs=4M conv=fsync
mount /dev/pulihlab/root /live
cd /live && sha256sum -c /sum && test -s log
cd / && umount /live
fsck.ext4 -fn /dev/pulihlab/root
SH
ok "saved while in use, erased, and back"

echo
echo "Everything works."
