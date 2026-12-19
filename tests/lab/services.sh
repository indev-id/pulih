#!/bin/sh
# The same as run.sh, for the servers that Pulih reaches over HTTP. Needs only Docker.
#
#   sh tests/lab/services.sh          everything, then clean up
#   KEEP=1 sh tests/lab/services.sh   leave the servers running, to look around
set -eu
cd "$(dirname "$0")"
temporary=$(mktemp -d)
: > "$temporary/log"

if [ -z "${PULIH_IMAGE:-}" ]; then
    docker build -q -t pulih ../.. >/dev/null
fi

compose() { docker compose --progress quiet -f services.yml "$@"; }
on() { service=$1; shift; compose exec -T "$service" "$@"; }
pulih() { on pulih pulih "$@"; }
ok() { echo "ok   $*"; }
fail() { echo "FAIL $*" >&2; exit 1; }
same() { [ "$2" = "$3" ] && ok "$1" || fail "$1: expected '$2' but got '$3'"; }
refuses() {
    title=$1 expected=$2; shift 2
    if output=$("$@" 2>&1); then fail "$title: it did not refuse"; fi
    case "$output" in *"$expected"*) ok "$title" ;; *) fail "$title: $output" ;; esac
}
cleanup() { [ "$1" = 0 ] || tail -5 "$temporary/log" >&2; rm -rf "$temporary"; [ -n "${KEEP:-}" ] || compose down -v --remove-orphans >/dev/null 2>&1 || true; }
exec 3>&2
# shellcheck disable=SC2154
trap 'code=$?; exec 2>&3; cleanup $code; [ $code = 0 ] || echo "Stopped with code $code" >&2' EXIT
restore() { pulih restore --yes "$@" 2>>"$temporary/log"; }

compose down -v --remove-orphans >/dev/null 2>&1 || true
# Not `certificates`, which is done and gone by then.
compose up -d --wait clickhouse elasticsearch opensearch typesense typesense29 algolia client etcd consul vault rabbitmq pulih

click() { on clickhouse clickhouse-client --password 'p@ss:w/rd' "$@"; }
elastic() { path=$1; shift; on elasticsearch curl -sS --fail-with-body -u elastic:secret -H 'content-type: application/json' "$@" "http://localhost:9200/$path"; }
opens() { path=$1; shift; on opensearch curl -sS --fail-with-body -H 'content-type: application/json' "$@" "http://localhost:9200/$path"; }
bao() { on vault env BAO_TOKEN="$token" bao "$@"; }
rabbit() { on rabbitmq rabbitmqctl -q "$@"; }
# ts SERVER PATH [curl options]
ts() { server=$1 path=$2; shift 2; on client curl -sS --fail-with-body -H 'x-typesense-api-key: ts-secret' "$@" "http://$server:8108$path"; }
lab() { on client curl -sS --fail-with-body -X POST -d "${2:-null}" "http://algolia:8000/lab/$1"; }

echo "== Set up"
click --max_partitions_per_insert_block=0 --multiquery <<'SQL'
CREATE DATABASE shop; CREATE DATABASE `we``ird`;
CREATE TABLE shop.`or ders` (id UInt64, note String COMMENT 'a
b; shop.x', price Float64, tags Map(String, UInt8), pair Tuple(a UInt8, b String), items Nested(x UInt8),
    next UInt64 ALIAS id + 1, random UInt64 MATERIALIZED rand64(), at DateTime64(3), maybe Nullable(Decimal(20, 5)), low LowCardinality(String))
    ENGINE = MergeTree PARTITION BY id % 150 ORDER BY id;
INSERT INTO shop.`or ders` (id, note, price, tags, pair, items.x, at, maybe, low)
    SELECT number, concat('it''s\n\\ü;\n', toString(number), char(255, 0)), number / 3, map('a', 1), (1, 'q'), [1, 2], now64(), NULL, 'x' FROM numbers(50000);
INSERT INTO shop.`or ders` (id, price, maybe) VALUES (99998, nan, 1.5), (99999, -inf, NULL);
CREATE TABLE shop.same (a UInt8) ENGINE = MergeTree ORDER BY a; INSERT INTO shop.same SELECT 1 FROM numbers(1000);
CREATE TABLE shop.empty (a UInt8) ENGINE = Log;
CREATE TABLE shop.users (k UInt8, u AggregateFunction(uniq, UInt64)) ENGINE = AggregatingMergeTree ORDER BY k;
CREATE VIEW shop.a_second AS SELECT id, 'shop.x' AS s FROM shop.`or ders`;
CREATE VIEW shop.a_first AS SELECT count() AS c FROM shop.a_second;
CREATE MATERIALIZED VIEW shop.to_users TO shop.users AS SELECT 1 AS k, uniqState(id) AS u FROM shop.`or ders` GROUP BY k;
CREATE MATERIALIZED VIEW shop.own ENGINE = SummingMergeTree ORDER BY k POPULATE AS SELECT id % 7 AS k, count() AS c FROM shop.`or ders` GROUP BY k;
INSERT INTO shop.`or ders` (id) SELECT number + 60000 FROM numbers(10);
CREATE DICTIONARY shop.dict (id UInt64, price Float64) PRIMARY KEY id SOURCE(CLICKHOUSE(TABLE 'or ders' DB 'shop')) LAYOUT(HASHED()) LIFETIME(0);
CREATE TABLE `we``ird`.`t\\'(` (a String) ENGINE = Memory; INSERT INTO `we``ird`.`t\\'(` VALUES ('x');
SQL
# In the same second, so that their times do not say what needs what.
click --multiquery -q "CREATE TABLE shop.z (id UInt64) ENGINE = MergeTree ORDER BY id; CREATE VIEW shop.b AS SELECT id FROM shop.z;
    CREATE DICTIONARY shop.c (id UInt64) PRIMARY KEY id SOURCE(CLICKHOUSE(TABLE 'z' DB 'shop')) LAYOUT(HASHED()) LIFETIME(0)"
for client in elastic opens; do
    $client orders -X PUT -d '{"settings": {"number_of_shards": 3, "number_of_replicas": 0, "analysis": {"analyzer": {"low": {"tokenizer": "keyword", "filter": ["lowercase"]}}}},
        "mappings": {"properties": {"note": {"type": "text", "analyzer": "low"}, "n": {"type": "long"}}}, "aliases": {"current": {}}}' >/dev/null
    $client 'ord%2Ber%25s' -X PUT -d '{"mappings": {"dynamic": false}}' >/dev/null
    $client 'ord%2Ber%25s/_doc/a%2Fb?routing=r&refresh' -X PUT -d '{"price": 1.10,
        "big": 12345678901234567890}' >/dev/null
    awk 'BEGIN { for (i = 0; i < 20000; i++) printf "{\"index\":{\"_id\":\"%d\"}}\n{\"n\":%d,\"note\":\"ÜNÏ %d\"}\n", i, i, i }' |
        $client 'orders/_bulk?refresh&filter_path=errors' -X POST --data-binary @- >/dev/null
done
elastic _index_template/logs-lab -X PUT -d '{"index_patterns": ["lablogs*"], "data_stream": {}, "priority": 500}' >/dev/null
elastic _data_stream/lablogs -X PUT >/dev/null
for server in typesense typesense29; do
    for _ in $(seq 60); do ts $server /health >/dev/null 2>&1 && break; sleep 1; done
done
ts typesense /stopwords/common -X PUT -d '{"stopwords": ["the", "a"], "locale": "en"}' >/dev/null
ts typesense /synonym_sets/words -X PUT -d '{"items": [{"id": "sea", "synonyms": ["sea", "ocean"]}]}' >/dev/null
ts typesense /synonym_sets/unused -X PUT -d '{"items": [{"id": "x", "root": "a", "synonyms": ["b"]}]}' >/dev/null
ts typesense /curation_sets/pins -X PUT -d '{"items": [{"id": "top", "rule": {"query": "dune", "match": "exact"}, "includes": [{"id": "7", "position": 1}]}]}' >/dev/null
ts typesense /presets/plain -X PUT -d '{"value": {"q": "*", "sort_by": "year:desc"}}' >/dev/null
for server in typesense typesense29; do
    sets='"synonym_sets": ["words"], "curation_sets": ["pins"], '
    [ $server = typesense ] || sets=
    ts $server /collections -X POST -d '{"name": "books", '"$sets"'"fields": [{"name": "title", "type": "string"},
        {"name": "year", "type": "int32", "facet": true}, {"name": "tags", "type": "string[]", "optional": true}, {"name": ".*", "type": "auto"}],
        "default_sorting_field": "year", "token_separators": ["-"]}' >/dev/null
    ts $server /collections -X POST -d '{"name": "authors", "fields": [{"name": "name", "type": "string"}]}' >/dev/null
    awk 'BEGIN { for (i = 0; i < 20000; i++) printf "{\"id\":\"%d\",\"title\":\"ÜNÏ %d\\nline\",\"year\":%d,\"extra\":{\"n\":1.5}}\n", i, i, 1900 + i % 120 }' |
        ts $server '/collections/books/documents/import?action=create' -X POST --data-binary @- | grep -v '"success":true' && fail "import"
    ts $server /aliases/current -X PUT -d '{"collection_name": "books"}' >/dev/null
done
# Sorted before what it references, so it has to be restored after it.
ts typesense /collections -X POST -d '{"name": "a_reviews", "fields": [{"name": "text", "type": "string"},
    {"name": "book_id", "type": "string", "reference": "books.id"}]}' >/dev/null
printf '{"id":"r%d","text":"good","book_id":"%d"}\n' 1 1 2 2 3 3 |
    ts typesense '/collections/a_reviews/documents/import?action=create' -X POST --data-binary @- | grep -v '"success":true' && fail "import"
ts typesense29 /collections/books/synonyms/sea -X PUT -d '{"synonyms": ["sea", "ocean"]}' >/dev/null
ts typesense29 /collections/books/overrides/top -X PUT -d '{"rule": {"query": "dune", "match": "exact"}, "includes": [{"id": "7", "position": 1}]}' >/dev/null
for i in 1 2 3; do on etcd etcdctl put "key$i" "value$i" >/dev/null; done
on consul consul kv put shop/name before >/dev/null
for _ in $(seq 30); do
    if init=$(on vault bao operator init -key-shares=1 -key-threshold=1 2>/dev/null); then break; fi
    sleep 1
done
unseal=$(echo "$init" | sed -n 's/^Unseal Key 1: //p') token=$(echo "$init" | sed -n 's/^Initial Root Token: //p')
on vault bao operator unseal "$unseal" >/dev/null
for _ in $(seq 30); do bao secrets enable -path=secret kv >/dev/null 2>&1 && break; sleep 1; done
bao kv put secret/shop name=before >/dev/null
rabbit add_vhost shop; rabbit add_user clerk pw
on rabbitmq rabbitmqadmin -q -u me -p p@ss -V / declare queue --name orders --durable true >/dev/null 2>&1 ||
    on rabbitmq rabbitmqadmin -q -u me -p p@ss declare queue name=orders durable=true >/dev/null
on pulih sh -c 'mkdir -p /work && cd /work && cat > token' <<EOF
$token
EOF
on pulih sh -c 'cd /work && cp /lab.yaml pulih.yaml && mkdir backups && pulih keygen > keygen'
on pulih grep -q "SAVE THIS KEY NOW: pulih.key" /work/keygen || fail "no warning about the key"
on pulih grep -q "AGE-SECRET-KEY" /work/keygen && fail "the key was printed"
ok "keygen warns, and does not print the key"

clicksum() {
    database=${1:-shop}
    click -q "SELECT count(), sum(cityHash64(*)), sum(random), sum(next), countIf(isNaN(price)), sum(length(items.x)) FROM \`$database\`.\`or ders\`"
    click -q "SELECT count() FROM \`$database\`.same; SELECT count() FROM \`$database\`.empty; SELECT c FROM \`$database\`.a_first; SELECT uniqMerge(u) FROM \`$database\`.users"
    click -q "SELECT k, sum(c) FROM \`$database\`.own GROUP BY k ORDER BY k; SELECT count() FROM system.dictionaries WHERE database = '$database'"
}
searchsum() {
    $1 orders/_count; $1 'current/_search?q=note:%C3%BCn%C3%AF%5C%20777&filter_path=hits.hits._source'
    $1 'ord%2Ber%25s/_doc/a%2Fb?routing=r&filter_path=_source,_routing'; $1 'orders/_settings/index.number_of_shards?filter_path=*.settings'
}
tssum() {
    ts $1 /collections/books | sed 's/"created_at":[0-9]*,//'; echo
    for q in 'q=%C3%BCn%C3%AF%20777&query_by=title&include_fields=id,title,extra' 'q=dune&query_by=title&per_page=1&include_fields=id'; do
        ts $1 "/collections/books/documents/search?$q" | sed 's/"search_time_ms":[0-9]*//'; echo
    done
    ts $1 /aliases; ts $1 /collections/authors/documents/export | wc -l
    if [ $1 = typesense ]; then
        ts $1 '/collections/a_reviews/documents/search?q=*&filter_by=$books(id:*)&include_fields=$books(title)' |
            sed 's/"search_time_ms":[0-9]*//'; echo
        for path in synonym_sets/words synonym_sets/unused curation_sets/pins stopwords/common presets/plain; do ts $1 /$path; done
    else ts $1 /collections/books/synonyms; ts $1 /collections/books/overrides; fi
}
rabbitsum() { rabbit list_queues name durable; rabbit list_vhosts | sort; rabbit list_users | sort; rabbit authenticate_user clerk pw; }
ts_before=$(tssum typesense) ts29_before=$(tssum typesense29) algolia_before=$(lab summary)
click_before=$(clicksum) elastic_before=$(searchsum elastic) open_before=$(searchsum opens) rabbit_before=$(rabbitsum)

echo "== Back up"
pulih check > "$temporary/check" 2>&1 || fail "check: $(cat "$temporary/check")"
ok "check"
output=$(pulih backup 2>&1) || fail "$output"
same "all 13 backups work" 13 "$(echo "$output" | grep -c ': done')"
case "$output" in *"data streams are not saved: lablogs"*) ok "data streams are mentioned" ;; *) fail "$output" ;; esac
pulih verify >/dev/null || fail verify
ok "verify"
on pulih sh -c "sed 's/token: 0.*1/token: wrong/; s/p%40ss@rabbit/no@rabbit/' pulih.yaml > wrong.yaml"
refuses "a wrong token" "403" pulih --config wrong.yaml backup consul
refuses "a wrong password" "401" pulih --config wrong.yaml backup rabbit

echo "== Destroy and restore"
refuses "clickhouse is not overwritten" "nothing was changed" pulih restore click --yes
refuses "elasticsearch is not overwritten" "nothing was changed" pulih restore elastic --yes
refuses "consul is not overwritten" "nothing was changed" pulih restore consul --yes
refuses "vault is not overwritten" "nothing was changed" pulih restore vault --yes
refuses "rabbitmq is not overwritten" "nothing was changed" pulih restore rabbit --yes
refuses "etcd says how" "etcdutl" pulih restore etcd --yes
refuses "typesense is not overwritten" "nothing was changed" pulih restore typesense --yes
refuses "algolia is not overwritten" "nothing was changed" pulih restore algolia --yes
refuses "algolia has no --to" "change app_id" pulih restore algolia --yes --to x

ts typesense /collections/books/documents/5 -X DELETE >/dev/null
ts typesense /synonym_sets/words -X PUT -d '{"items": [{"id": "sea", "synonyms": ["changed"]}]}' >/dev/null
restore typesense --overwrite; same "typesense, over the old one" "$ts_before" "$(tssum typesense)"
for c in a_reviews books authors; do ts typesense /collections/$c -X DELETE >/dev/null; done
for path in /aliases/current /synonym_sets/words /synonym_sets/unused /curation_sets/pins /stopwords/common /presets/plain; do ts typesense $path -X DELETE >/dev/null; done
restore typesense; same "typesense, into an empty server" "$ts_before" "$(tssum typesense)"
ts typesense /collections/books -X DELETE >/dev/null; ts typesense /synonym_sets/unused -X DELETE >/dev/null
restore typesense-books
same "typesense, one collection and only the sets it uses" "$ts_before" "$(ts typesense /synonym_sets/unused -X PUT -d '{"items": [{"id": "x", "root": "a", "synonyms": ["b"]}]}' >/dev/null; tssum typesense)"
for c in books authors; do ts typesense29 /collections/$c -X DELETE >/dev/null; done
restore typesense29; same "typesense 29, with synonyms inside collections" "$ts29_before" "$(tssum typesense29)"


lab delete-record '{"index": "shop", "id": "5"}' >/dev/null
lab change-synonym '{"index": "shop"}' >/dev/null
restore algolia --overwrite; same "algolia, over the old one" "$algolia_before" "$(lab summary)"
for index in shop_cheap shop_new shop blog; do lab delete-index "{\"index\": \"$index\"}" >/dev/null; done
restore algolia; same "algolia, into an empty application" "$algolia_before" "$(lab summary)"
lab delete-index '{"index": "shop"}' >/dev/null
restore algolia-shop --overwrite; same "algolia, one index with its replicas" "$algolia_before" "$(lab summary)"

restore click --to 'http://default:p%40ss%3Aw%2Frd@clickhouse:8123/co-py'
same "clickhouse, into another database" "$click_before" "$(clicksum co-py)"
click -q "DROP DATABASE \`co-py\`"
click -q "TRUNCATE TABLE shop.\`or ders\`"
restore click --overwrite; same "clickhouse, over the old one" "$click_before" "$(clicksum)"
click -q "DROP DATABASE shop; DROP DATABASE \`we\`\`ird\`"
restore click-all; same "clickhouse, all databases" "$click_before" "$(clicksum)"
same "clickhouse, strange names" x "$(click -q "SELECT a FROM \`we\`\`ird\`.\`t\\\\'(\`")"
click -q "DROP DATABASE shop"; click -q "CREATE DATABASE shop"
pulih download click -o - 2>/dev/null | click --insert_allow_materialized_columns=1 --insert_deduplicate=0 --max_partitions_per_insert_block=0 --multiquery
same "clickhouse, without pulih" "$click_before" "$(clicksum)"

elastic orders/_doc/5 -X DELETE >/dev/null
restore elastic --overwrite; same "elasticsearch, over the old one" "$elastic_before" "$(searchsum elastic)"
opens orders,ord%2Ber%25s -X DELETE >/dev/null
restore open; same "opensearch" "$open_before" "$(searchsum opens)"
opens orders,ord%2Ber%25s -X DELETE >/dev/null

on consul consul kv put shop/name after >/dev/null
restore consul --overwrite; same "consul" before "$(on consul consul kv get shop/name)"
bao kv put secret/shop name=after >/dev/null
restore vault --overwrite
sleep 3
on vault bao operator unseal "$unseal" >/dev/null 2>&1 || true
for _ in $(seq 30); do name=$(bao kv get -field=name secret/shop 2>/dev/null) && break; sleep 1; done
same "vault" before "$name"
rabbit delete_queue orders >/dev/null; rabbit delete_user clerk; rabbit delete_vhost shop
restore rabbit; same "rabbitmq" "$rabbit_before" "$(rabbitsum)"

pulih download etcd -o /work/etcd.snapshot 2>/dev/null
on etcd etcdutl snapshot restore /work/etcd.snapshot --data-dir /work/etcd >/dev/null 2>&1
compose exec -d etcd etcd --data-dir /work/etcd --listen-client-urls http://localhost:3379 --advertise-client-urls http://localhost:3379 --listen-peer-urls http://localhost:3380
sleep 4
same "etcd, in a new server" value2 "$(compose exec -T -e ETCDCTL_ENDPOINTS=http://localhost:3379 etcd etcdctl get key2 --print-value-only)"

echo
echo "Everything works."
