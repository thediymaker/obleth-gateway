#!/usr/bin/env bash
# Check that the chart keeps the gateway's database login and any Kubernetes
# token out of the dashboard container.
set -euo pipefail
cd "$(dirname "$0")/.."

render() {
  helm template check deploy/k8s/obleth \
    --set obleth.adminToken=x --set clickhouse.password=x --set postgres.password=ownerpw --set redis.password=x \
    --set controlPlane.dashboardPassword=x --set controlPlane.dashboardSessionSecret=xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx "$@"
}
fail() { echo "dashboard login check: $1" >&2; exit 1; }
has() { grep -qE "$1" <<<"$2"; }

pod=$(render --show-only templates/control-plane.yaml)
has 'automountServiceAccountToken: false' "$pod" || fail "the dashboard pod mounts a Kubernetes token"
has 'name: database-login' "$pod" || fail "nothing creates the dashboard's login"
# The gateway's login is in the pod once, for the init container.
[ "$(grep -c 'OBLETH_DATABASE_URL' <<<"$pod")" -le 2 ] || fail "the gateway's login is in more than the init container"
main=$(sed -n '/^      containers:/,/^      volumes:/p' <<<"$pod")
has 'OBLETH_DATABASE_URL' "$main" && fail "the dashboard container gets the gateway's login"

all=$(render)
has 'DATABASE_URL: .*obleth_dashboard:' "$all" || fail "the bundled Postgres gives the dashboard no login of its own"
secret=$(sed -n '/obleth_dashboard:/,/^---/p' <<<"$all")
has 'ownerpw' "$secret" && fail "the dashboard's Secret holds the gateway's database password"
echo "dashboard login check: ok"
