#!/bin/sh
# Installs the Helm chart in a real Kubernetes, and backs up and restores a database there.
# Needs Docker and Helm. It does not touch your own clusters. KEEP=1 leaves it running.
set -eu
cd "$(dirname "$0")/../.."
[ -n "${PULIH_IMAGE:-}" ] || docker build -q -t pulih . >/dev/null
temporary=$(mktemp -d)
# shellcheck disable=SC2329 # called by the trap
cleanup() {
    code=$?
    rm -rf "$temporary"
    [ -n "${KEEP:-}" ] || docker rm -fv pulih-k3s >/dev/null 2>&1 || true
    [ "$code" = 0 ] || echo "Stopped with code $code" >&2
}
trap cleanup EXIT
fail() { echo "FAIL $*" >&2; exit 1; }
k() { docker exec -i pulih-k3s kubectl "$@"; }
pulih() { k -n strict exec deploy/pulih -- pulih "$@"; }
pg() { k exec deploy/postgres -- psql -qAt -U postgres "$@"; }

docker rm -fv pulih-k3s >/dev/null 2>&1 || true
docker run -d --name pulih-k3s --privileged --tmpfs /run -p 127.0.0.1::6443 \
    "${K3S_IMAGE:-rancher/k3s:v1.33.5-k3s1}" server --disable traefik,metrics-server >/dev/null
export KUBECONFIG="$temporary/config"
for _ in $(seq 90); do
    docker exec pulih-k3s kubectl get serviceaccount default >/dev/null 2>&1 && break
    sleep 1
done
port=$(docker port pulih-k3s 6443 | head -1 | sed 's/.*://')
docker exec pulih-k3s cat /etc/rancher/k3s/k3s.yaml | sed "s/:6443/:$port/" > "$KUBECONFIG"
chmod 600 "$KUBECONFIG"
docker save pulih | docker exec -i pulih-k3s ctr -n k8s.io images import - >/dev/null

# The strictest rules of Kubernetes.
k label namespace default pod-security.kubernetes.io/enforce=baseline >/dev/null
k create deployment postgres --image=postgres:17-alpine --dry-run=client -o yaml |
    k set env --local -f - POSTGRES_PASSWORD=secret -o yaml | k apply -f - >/dev/null
k expose deployment postgres --port 5432 >/dev/null
k create namespace strict >/dev/null
k label namespace strict pod-security.kubernetes.io/enforce=restricted >/dev/null

docker run --rm --entrypoint sh pulih -c 'cd /tmp && pulih keygen >&2 && cat pulih.pub pulih.key' \
    > "$temporary/both" 2>/dev/null
recipient=$(grep '^age1' "$temporary/both")
grep '^AGE-' "$temporary/both" > "$temporary/key"
[ -n "$recipient" ] || fail "no public key"
cat > "$temporary/values.yaml" <<YAML
image: {repository: docker.io/library/pulih, tag: latest}
config:
  encryption: {recipients: ["$recipient"]}
  storage: {disk: {type: local, path: /data/backups}}
  backups:
    shop:
      group: shop
      schedule: "* * * * *"
      source: {type: postgres, url: "postgres://postgres:\${DB_PASSWORD}@postgres.default/postgres"}
secrets: {DB_PASSWORD: secret}
persistence: {size: 1Gi}
YAML

helm lint packaging/helm/pulih -f "$temporary/values.yaml" >/dev/null
helm install pulih packaging/helm/pulih -f packaging/helm/pulih/values.yaml >/dev/null 2>&1 &&
    fail "it must refuse an empty configuration"
helm install pulih packaging/helm/pulih -n strict -f "$temporary/values.yaml" >/dev/null
k rollout status deploy/postgres --timeout 180s >/dev/null
k -n strict rollout status deploy/pulih --timeout 120s >/dev/null || fail "$(k -n strict get pods,events)"
echo "ok   installed, with the strictest pod security"

pg -c "CREATE TABLE t AS SELECT generate_series(1, 1000) i"
k -n strict exec deploy/pulih -- mkdir /data/backups
pulih check >/dev/null || fail "check"
for _ in $(seq 80); do pulih list --json | grep -q '"id"' && break; sleep 1; done
pulih health || fail "health"
pulih status --json | grep -q '"state": "ok"' || fail "$(pulih status)"
echo "ok   a scheduled backup ran"

pg -c "DROP TABLE t"
pulih restore shop --yes >/dev/null 2>&1 && fail "it must not work without the private key"
k -n strict exec -i deploy/pulih -- sh -c 'cat > /tmp/key && pulih restore shop --yes --key /tmp/key && rm /tmp/key' < "$temporary/key" >/dev/null
[ "$(pg -c 'SELECT count(*) FROM t')" = 1000 ] || fail "the data did not come back"
echo "ok   restored with the key from outside"

sed 's/group: shop/group: store/' "$temporary/values.yaml" > "$temporary/new.yaml"
helm upgrade pulih packaging/helm/pulih -n strict -f "$temporary/new.yaml" >/dev/null
k -n strict rollout status deploy/pulih --timeout 120s >/dev/null
[ "$(pulih list --json | grep -c '"id"')" -ge 1 ] || fail "the backups are gone"
echo "ok   an upgrade keeps the backups"
echo "Everything works."
