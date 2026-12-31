#!/bin/sh
# Backs up real servers, destroys their data, restores it and compares. Needs only Docker.
#
#   sh tests/lab/run.sh          everything, then clean up
#   KEEP=1 sh tests/lab/run.sh   leave the servers running, to look around
set -eu
cd "$(dirname "$0")"
temporary=$(mktemp -d)
: > "$temporary/log"

if [ -z "${PULIH_IMAGE:-}" ]; then
    docker build -q -t pulih ../.. >/dev/null
fi

compose() { docker compose --progress quiet "$@"; }
on() { service=$1; shift; compose exec -T "$service" "$@"; }
pulih() { on pulih pulih "$@"; }
ok() { echo "ok   $*"; }
fail() { echo "FAIL $*" >&2; exit 1; }
same() { [ "$2" = "$3" ] && ok "$1" || fail "$1: expected '$2' but got '$3'"; }
# The command must fail, and say this.
refuses() {
    title=$1 expected=$2; shift 2
    if output=$("$@" 2>&1); then fail "$title: it did not refuse"; fi
    case "$output" in *"$expected"*) ok "$title" ;; *) fail "$title: $output" ;; esac
}
cleanup() { [ "$1" = 0 ] || tail -5 "$temporary/log" >&2; rm -rf "$temporary"; [ -n "${KEEP:-}" ] || compose down -v --remove-orphans >/dev/null 2>&1 || true; }
exec 3>&2
# shellcheck disable=SC2154
trap 'code=$?; exec 2>&3; cleanup $code; [ $code = 0 ] || echo "Stopped with code $code" >&2' EXIT

compose down -v --remove-orphans >/dev/null 2>&1 || true
compose build -q
compose up -d --wait

pg() { on "${server:-postgres}" psql -U postgres -At "$@"; }
my() { on mysql env MYSQL_PWD='p@ss:w/rd' mysql -N "$@"; }
maria() { on mariadb env MYSQL_PWD=secret mariadb -N "$@"; }
mongo() { on mongo mongosh --quiet -u root -p secret --authenticationDatabase admin "$1" --eval "$2"; }
redis() { on redis redis-cli --no-auth-warning -a secret "$@"; }
valkey() { on valkey valkey-cli "$@"; }
s3() { on ssh curl -sS --fail-with-body --aws-sigv4 aws:amz:us-east-1:s3 --user labkey:labsecret "$@"; }

echo "== Set up"
on pulih sh -c 'cd /work && pulih init >/dev/null && rm -r pulih.yaml backups && cp /lab.yaml pulih.yaml'
on pulih sh -c 'ssh-keygen -q -t ed25519 -N "" -f ~/.ssh/id_ed25519 && cat ~/.ssh/id_ed25519.pub' |
    on ssh sh -c 'cat > /home/store/.ssh/authorized_keys && chown store /home/store/.ssh/authorized_keys'
refuses "an unknown SSH server" "is not known" pulih list --from server
on ssh sh -c 'sed "s/^/ssh /" /etc/ssh/ssh_host_ed25519_key.pub' | on pulih sh -c 'cat > ~/.ssh/known_hosts'
for bucket in backups uploads drive; do s3 -X PUT "http://s3:9000/$bucket"; done
# Any remote of rclone works the same. This one is a bucket, because a drive needs a login.
on pulih rclone config create lab s3 provider=Other endpoint=http://s3:9000 access_key_id=labkey \
    secret_access_key=labsecret --config /data/rclone.conf >/dev/null

pg -qc "CREATE DATABASE shop" -c "CREATE ROLE clerk"
pg -q shop <<'SQL'
CREATE TYPE mood AS ENUM ('good', 'bad');
CREATE TABLE orders (id serial PRIMARY KEY, note text, mood mood, data bytea);
INSERT INTO orders (note, mood, data) SELECT 'ünï ' || i, 'good', sha256(i::text::bytea) FROM generate_series(1, 20000) i;
CREATE INDEX ON orders (note);
CREATE VIEW good AS SELECT id FROM orders WHERE mood = 'good';
CREATE FUNCTION twice(i int) RETURNS int LANGUAGE sql AS 'SELECT i * 2';
GRANT SELECT ON orders TO clerk;
SQL
for client in my maria; do
    $client <<'SQL'
CREATE DATABASE shop; USE shop;
CREATE TABLE orders (id INT AUTO_INCREMENT PRIMARY KEY, note VARCHAR(90), data VARBINARY(90)) CHARACTER SET utf8mb4;
INSERT INTO orders (note, data) VALUES ('ünï 🎉', UNHEX('00FF27220A')), ('it''s', NULL);
INSERT INTO orders (note, data) SELECT a.note, RANDOM_BYTES(20) FROM orders a, orders b, orders c;
CREATE VIEW good AS SELECT id FROM orders;
CREATE PROCEDURE twice(i INT) SELECT i * 2;
CREATE TRIGGER t BEFORE INSERT ON orders FOR EACH ROW SET NEW.note = UPPER(NEW.note);
SQL
done
mongo shop 'db.orders.insertMany([...Array(5000).keys()].map(i => ({_id: i, note: "ünï " + i})));
    db.orders.createIndex({note: 1}); db.people.insertOne({name: "a"})' >/dev/null
for client in redis valkey; do
    $client eval '
        for i = 1, 3000 do redis.call("set", "n" .. i, i) redis.call("rpush", "list", "item" .. i)
            redis.call("zadd", "zset", i / 3, "m" .. i) redis.call("sadd", "set", "s" .. i)
            redis.call("hset", "hash", "f" .. i, string.rep("v", i % 99)) redis.call("sadd", "ints", i)
            redis.call("hset", "user:" .. i, "name", "n" .. i, "email", "e" .. i, "age", i) end
        redis.call("set", "long", string.rep("abc", 9999)) redis.call("set", "later", "x", "EX", 99999)
        redis.call("hset", "small", "a", "1") redis.call("rpush", "few", "a", "b") redis.call("zadd", "top", 1.5, "a")
        redis.call("select", 3) redis.call("set", "other", "db")' 0 >/dev/null
    $client xadd stream 1-1 a b >/dev/null
    $client xadd stream 2-1 c d >/dev/null
    $client xgroup create stream group 0 >/dev/null
    $client xreadgroup group group me count 1 streams stream '>' >/dev/null
    $client function load '#!lua name=lib
redis.register_function("hi", function() return "hello" end)' >/dev/null
done
redis hexpire hash 99999 fields 1 f1 >/dev/null # only Redis can let a single field expire
redis hexpire small 99999 fields 1 a >/dev/null
echo body | s3 -H 'content-type: text/special' -H 'x-amz-meta-owner: me' -X PUT --data-binary @- "http://s3:9000/uploads/a/b%20c.txt"
for i in $(seq 40); do echo "$i" | s3 -X PUT --data-binary @- "http://s3:9000/uploads/many/$i"; done
on ssh sh -c 'head -c 40000000 /dev/urandom > /tmp/big'
s3 -T /tmp/big http://s3:9000/uploads/big.bin
on pulih sh -c '
    mkdir -p /work/files/sub && cd /work/files && echo hello > a.txt && ln -s a.txt link && echo x > no.tmp
    head -c 50000000 /dev/urandom > sub/big && chmod 640 a.txt'

pgsum() { pg "${1:-shop}" -c "SELECT md5(string_agg(o::text, ',' ORDER BY id)), (SELECT count(*) FROM good), twice(4) FROM orders o"; }
mysum() { $1 "${2:-shop}" -e "SELECT MD5(GROUP_CONCAT(id, note, HEX(data) ORDER BY id)) FROM orders; CALL twice(4); SHOW TRIGGERS" | cut -f 1-4; }
mongosum() { mongo "${1:-shop}" 'print(db.orders.countDocuments(), db.orders.findOne({_id: 7}).note, db.orders.getIndexes().length, db.people.countDocuments())'; }
redissum() {
    $1 debug digest # the content of everything, in any order
    $1 info keyspace | sed 's/avg_ttl.*//'
    $1 httl hash fields 1 f1 2>&1 | grep -c '^9' || true
    $1 -n 3 get other
    $1 fcall hi 0
    $1 xpending stream group
    $1 object encoding hash
}
filesum() { on pulih sh -c "cd $1 && find . ! -name '*.tmp' ! -name app.db | sort | xargs ls -ld | awk '{print \$1, \$NF}'; cat a.txt; sha256sum sub/big"; }

pg_before=$(pgsum) my_before=$(mysum my) maria_before=$(mysum maria) mongo_before=$(mongosum)
redis_before=$(redissum redis) valkey_before=$(redissum valkey) files_before=$(filesum /work/files)
# A small database, made by Pulih's own history.
on pulih sh -c 'pulih status >/dev/null; cp /data/pulih.db /work/app.db'

echo "== Back up"
pulih check > "$temporary/check" 2>&1 && fail "check must notice the wrong password"
grep -q "✗ backup broken" "$temporary/check" || fail "check: $(cat "$temporary/check")"
same "check finds only the broken one" 1 "$(grep -c '✗' "$temporary/check")"
grep -q wrongsecret "$temporary/check" && fail "a password was printed"
output=$(pulih backup 2>&1) && fail "a failed backup must be visible in the exit code"
same "15 of 16 backups work" 15 "$(echo "$output" | grep -c ': done')" || echo "$output"
case "$output" in *wrongsecret*) fail "a password was printed" ;; esac
same "notifications arrive" 16 "$(compose logs hook | grep -c HOOK)"
same "status reports the failure" 1 "$(pulih status --json | grep -c '"state": "failed"')"
same "stored in four places" "cloud, disk, drive, server" "$(pulih list pg | tail -1 | sed 's/.*yes  *//')"
same "the group is kept" 3 "$(pulih list --group shop --json | grep -c '"id"')"
on pulih sh -c '! grep -rlE "PGDMP|ünï" /backups' || fail "readable data in a backup"
ok "nothing readable is stored"
same "nothing is left behind" "" "$(on pulih sh -c 'ls /data/work')"
# shellcheck disable=SC2046 # one argument for each backup
pulih verify $(pulih list --json | sed -n 's/.*"id": "\(.*\)",/\1/p') > "$temporary/verify" || fail "$(cat "$temporary/verify")"
for place in cloud server drive; do
    pulih verify pg files --from $place >/dev/null || fail "verify in $place"
    ok "verify in $place"
done

echo "== Destroy and restore"
refuses "restore needs a yes" "--yes" pulih restore pg
refuses "postgres is not overwritten" "nothing was changed" pulih restore pg --yes
refuses "mysql is not overwritten" "nothing was changed" pulih restore mysql --yes
refuses "redis is not overwritten" "nothing was changed" pulih restore redis --yes
refuses "a bucket is not overwritten" "nothing was changed" pulih restore bucket --yes
refuses "mongo tells about duplicates" "already exist" pulih restore mongo --yes

pg -q shop -c "DELETE FROM orders WHERE id > 5" -c "DROP FUNCTION twice"
pulih restore pg --yes --overwrite 2>>"$temporary/log"; same "postgres, over the old one" "$pg_before" "$(pgsum)"
pg -qc "CREATE DATABASE copy"
pulih restore pg --yes --from server --to 'postgres://postgres:p%40ss%3Aw%2Frd@postgres/copy' 2>>"$temporary/log"
same "postgres, from SFTP into another database" "$pg_before" "$(pgsum copy)"
pulih restore pg --yes --overwrite --from drive 2>>"$temporary/log"; same "postgres, from rclone" "$pg_before" "$(pgsum)"
pg -qc "DROP DATABASE shop" -c "DROP DATABASE copy" -c "DROP ROLE clerk"
pulih restore pg-all --yes 2>>"$temporary/log"; same "postgres, all databases and roles" "$pg_before" "$(pgsum)"

# Version 14 does not know everything that the programs of version 18 write.
server=postgres-old old=postgres://postgres:secret@postgres-old
pg -qc "CREATE DATABASE shop" -c "CREATE ROLE clerk"
pulih restore pg --yes --to $old/shop 2>>"$temporary/log"; same "an old postgres" "$pg_before" "$(pgsum)"
refuses "an old postgres is not overwritten" "nothing was changed" pulih restore pg --yes --to $old/shop
pg -q shop -c "DELETE FROM orders WHERE id > 5" -c "DROP FUNCTION twice"
pulih restore pg --yes --overwrite --to $old/shop 2>>"$temporary/log"
same "an old postgres, over the old one" "$pg_before" "$(pgsum)"
pulih backup pg-old 2>>"$temporary/log"
pg -qc "DROP DATABASE shop" -c "DROP ROLE clerk" -c "ALTER ROLE postgres PASSWORD 'other'"
pulih restore pg-old --yes --to postgres://postgres:other@postgres-old 2>>"$temporary/log"
same "an old postgres with a new password, all databases" "$pg_before" "$(pgsum)"
server=postgres

my -e "DROP DATABASE shop"
pulih restore mysql-all --yes 2>>"$temporary/log"; same "mysql, all databases" "$my_before" "$(mysum my)"
my shop -e "DELETE FROM orders"
pulih restore mysql --yes --overwrite 2>>"$temporary/log"; same "mysql" "$my_before" "$(mysum my)"
maria -e "DROP DATABASE shop; CREATE DATABASE shop"
pulih restore mariadb --yes 2>>"$temporary/log"; same "mariadb" "$maria_before" "$(mysum maria)"

mongo shop 'db.dropDatabase()' >/dev/null
pulih restore mongo --yes 2>>"$temporary/log"; same "mongodb" "$mongo_before" "$(mongosum)"
pulih restore mongo --yes --to 'mongodb://root:secret@mongo/copy?authSource=admin' 2>>"$temporary/log"
same "mongodb, into another database" "$mongo_before" "$(mongosum copy)"

redis flushall >/dev/null; redis function flush >/dev/null
pulih restore redis --yes 2>>"$temporary/log"; same "redis" "$redis_before" "$(redissum redis)"
pulih restore valkey --yes --overwrite 2>>"$temporary/log"; same "valkey" "$valkey_before" "$(redissum valkey)"

for key in a/b%20c.txt many/7 big.bin; do s3 -X DELETE "http://s3:9000/uploads/$key"; done
pulih restore bucket --yes --overwrite 2>>"$temporary/log"
same "a bucket" "$(on ssh sha256sum /tmp/big | cut -c1-64)" "$(s3 http://s3:9000/uploads/big.bin | on ssh sha256sum | cut -c1-64)"
headers=$(s3 -I http://s3:9000/uploads/a/b%20c.txt)
case "$headers" in *text/special*) ok "the content type of an object" ;; *) fail "$headers" ;; esac
case "$headers" in *[Oo]wner:\ me*) ok "the metadata of an object" ;; *) fail "$headers" ;; esac
pulih restore bucket --yes --to /work/bucket 2>>"$temporary/log"
same "a bucket, into a folder" 7 "$(on pulih cat /work/bucket/many/7)"

for key in part/old.txt part/old.skip part/cache/x part/deep/d.txt also/a.txt other/no.txt; do
    echo "$key" | s3 -X PUT --data-binary @- "http://s3:9000/uploads/$key"
done
case "$(pulih check 2>&1)" in *"bucket-recent saves only objects changed in the last 10s"*) ok "check mentions newer_than" ;; *) fail "no note about newer_than" ;; esac
sleep 12 # longer than newer_than
for key in part/new.txt part/new.skip; do echo "$key" | s3 -X PUT --data-binary @- "http://s3:9000/uploads/$key"; done
pulih backup bucket-recent bucket-part 2>>"$temporary/log"
inside() { pulih restore "$1" --yes --to "/work/$1" 2>>"$temporary/log"; on pulih sh -c "cd /work/$1 && find . -type f | sort | tr '\n' ' '"; }
same "a bucket, some folders without some patterns" "./also/a.txt ./part/deep/d.txt ./part/new.txt ./part/old.txt " "$(inside bucket-part)"
same "a bucket, only the newest objects" "./part/new.skip ./part/new.txt " "$(inside bucket-recent)"

on pulih rm -r /work/files
pulih restore files --yes --from cloud --to / --overwrite 2>>"$temporary/log"
same "files, from S3" "$files_before" "$(filesum /work/files)"
on pulih rm /work/app.db
pulih restore sqlite --yes 2>/dev/null; on pulih test -s /work/app.db || fail sqlite
ok "sqlite"
pulih restore any --yes 2>>"$temporary/log"; same "a command" "any data" "$(on pulih cat /work/any)"

echo "== Without Pulih"
on pulih cat /work/pulih.key | on ssh sh -c 'cat > /tmp/key'
pulih download pg --encrypted -o - | on ssh sh -c 'age -d -i /tmp/key | zstd -dc | head -c 5' > "$temporary/head"
same "age and zstd open a backup" PGDMP "$(cat "$temporary/head")"

echo "== Links"
compose exec -d pulih sh -c 'pulih link files --serve --expires 1m --host pulih --once > /work/link 2>/dev/null'
sleep 2
url=$(on pulih cat /work/link)
[ -n "$url" ] || fail "no link"
on ssh curl -sf "${url%?}" && fail "a wrong link worked"
on ssh sh -c "curl -sf -r 0-0 -o /dev/null '$url'; curl -sf '$url' | head -c 1000000 > /tmp/part; curl -sf -C - -o /tmp/part '$url'; age -d -i /tmp/key /tmp/part | zstd -dc | tar -t | wc -l" > "$temporary/count"
same "a link in the network, continued after a break" 5 "$(tr -d ' ' < "$temporary/count")"
sleep 1
on ssh curl -sf -m 3 "$url" && fail "the link still works after --once"
ok "the link ends"
url=$(pulih link pg --from cloud --expires 5m 2>/dev/null)
same "a link from S3" "age-encryption.org/v1" "$(on ssh curl -sf "$url" | on ssh head -n 1)"

echo "== Protection"
on pulih sh -c 'f=$(ls /backups/any/*.age); cp "$f" /work/good; printf x | dd of="$f" bs=1 seek=2500 conv=notrunc 2>/dev/null'
refuses "a damaged backup" "damaged" pulih verify any
refuses "a damaged backup is not restored" "damaged" pulih restore any --yes
on pulih sh -c 'cp /work/good /backups/any/*.age; sed -i "s/\"sha256\": \"..../\"sha256\": \"0000/" /backups/any/*.json'
refuses "a changed description" "Somebody may have changed it" pulih restore any --yes
# Somebody who can write to the storage, but has no key.
on ssh sh -c 'echo "any evil" | zstd -c' | on pulih sh -c '
    cd /backups/any && rm ./* && id=any-20991231T000000Z && cat > $id.txt.zst
    sum=$(sha256sum $id.txt.zst | cut -c1-64)
    echo "{\"format\": 1, \"id\": \"$id\", \"backup\": \"any\", \"tags\": [], \"kind\": \"command\", \"extension\": \"txt\",
        \"created_at\": \"2099-12-31T00:00:00Z\", \"seconds\": 1, \"size\": $(stat -c %s $id.txt.zst), \"original_size\": 9, \"sha256\": \"$sum\",
        \"encrypted\": false, \"server\": \"x\", \"pulih_version\": \"1\", \"warnings\": []}" > $id.json'
refuses "a planted backup without encryption" "Somebody may have put it there" pulih restore any --yes
on pulih sh -c 'cd /backups/any && sed -i "s/\"encrypted\": false/\"encrypted\": true/" ./*.json && mv ./*.zst "$(ls ./*.zst).age"'
refuses "a planted backup that only claims to be encrypted" "it should be" pulih restore any --yes
on pulih sh -c 'rm /backups/any/*; cd /work && pulih keygen other >/dev/null'
refuses "another key" "another one" pulih verify pg --key /work/other.key
before=$(pulih list pg --json | grep -c '"id"')
for _ in 1 2 3; do sleep 1; pulih backup pg >/dev/null 2>&1; done
same "only the last two stay, everywhere" "1 2 2 2 2" "$before $(for p in disk cloud server drive; do pulih list pg --from $p --json | grep -c '"id"'; done | xargs)"
same "no files without a description" "4" "$(on pulih sh -c 'ls /backups/pg | wc -l' | tr -d ' ')"
on ssh rm -r /home/store/backups
pulih backup pg > "$temporary/partial" 2>&1 && fail "a missing place must be visible in the exit code"
grep -q "not stored in server" "$temporary/partial" || fail "$(cat "$temporary/partial")"
ok "one place is down, the others have it"

s3 -X PUT -H 'x-amz-bucket-object-lock-enabled: true' http://s3:9000/locked
on pulih sh -c "sed -i 's/bucket: backups/bucket: locked\n    object_lock_days: 1/' /work/pulih.yaml"
pulih backup files >/dev/null 2>&1 || true
key=$(pulih list files --from cloud --json | sed -n 's/.*"id": "\(.*\)",/\1/p' | head -1)
[ -n "$key" ] || fail "object lock: $(pulih status)"
version=$(s3 -I "http://s3:9000/locked/lab/files/$key.tar.zst.age" | tr -d '\r' | sed -n 's/^x-amz-version-id: //p')
refuses "object lock protects from deletion" "AccessDenied" s3 -X DELETE "http://s3:9000/locked/lab/files/$key.tar.zst.age?versionId=$version"

echo "== Schedule"
pulih health >/dev/null && fail "health without watch"
on pulih sh -c "sed -i 's/retries: 0/retries: 0, schedule: \"* * * * *\"/' /work/pulih.yaml"
on pulih sh -c "sed -i 's|url: \"http://hook:8000\" }|url: \"http://hook:8000\", on: [success, failure, report] }|' /work/pulih.yaml && echo 'report_schedule: \"* * * * *\"' >> /work/pulih.yaml"
compose exec -d pulih sh -c 'pulih watch 2> /work/watch.log'
sleep 70
pulih health >/dev/null || fail "health: $(on pulih cat /work/watch.log)"
ok "health"
on pulih grep -q "any: done" /work/watch.log || fail "schedule: $(on pulih cat /work/watch.log)"
ok "a scheduled backup ran"
on pulih grep -q "daily report sent" /work/watch.log || fail "report: $(on pulih cat /work/watch.log)"
# The hook prints JSON over several lines. Only a report has `made`.
compose logs hook | grep -q '"event": *"report"' && compose logs hook | grep -q '"made": *[0-9]' ||
    fail "report: $(compose logs hook | tail -5)"
ok "the daily report arrives"
on pulih sh -c 'kill -TERM $(pgrep -x pulih); sleep 5; ! pgrep -x pulih' || fail "it does not stop"
same "it stops when asked" "stopping" "$(on pulih sh -c 'grep -o stopping /work/watch.log')"

echo
pulih status || true
echo "Everything works."
