#!/usr/bin/env bash
# Check how the chart renders the gateway pod for each kind of telemetry WAL
# volume: fsGroup so the gateway can write to it, and no two pods on one claim.
set -euo pipefail
cd "$(dirname "$0")/.."

chart() {
  helm template check deploy/k8s/obleth \
    --set obleth.adminToken=x --set clickhouse.password=x --set postgres.password=x --set redis.password=x \
    --set controlPlane.dashboardPassword=x --set controlPlane.dashboardSessionSecret=xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx "$@"
}
render() { chart --show-only templates/obleth.yaml "$@"; }
fail() { echo "wal volume check: $1" >&2; exit 1; }
has() { grep -qE "$1" <<<"$2"; }

ephemeral='{"ephemeral":{"volumeClaimTemplate":{"spec":{"accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":"1Gi"}}}}}}'
claim='{"persistentVolumeClaim":{"claimName":"obleth-wal"}}'

out=$(render)
has 'fsGroup' "$out" && fail "fsGroup is set without a walVolume"
has 'type: Recreate' "$out" && fail "Recreate is set without a walVolume"

out=$(render --set-json "obleth.walVolume=$ephemeral")
has '^      *fsGroup: 10001$' "$out" || fail "an ephemeral volume gets no fsGroup"
has 'fsGroupChangePolicy: OnRootMismatch' "$out" || fail "an ephemeral volume gets no fsGroupChangePolicy"
has 'runAsNonRoot: true' "$out" || fail "the rest of podSecurityContext is lost"
has 'type: Recreate' "$out" && fail "Recreate is set for a volume per pod"

out=$(render --set-json "obleth.walVolume=$claim")
has 'fsGroup: 10001' "$out" || fail "a claim gets no fsGroup"
has 'type: Recreate' "$out" || fail "a claim is shared by the old and the new pod"

out=$(render --set-json "obleth.walVolume=$claim" --set podSecurityContext.fsGroup=2000)
has 'fsGroup: 2000' "$out" || fail "the operator's fsGroup is not used"
out=$(render --set-json "obleth.walVolume=$claim" --set podSecurityContext.fsGroup=false)
has 'fsGroup' "$out" && fail "fsGroup: false still renders one"

out=$(chart --set-json "obleth.walVolume=$claim" --show-only templates/control-plane.yaml)
has 'fsGroup' "$out" && fail "the control plane gets the gateway's fsGroup"

# Kubernetes takes a number only, so false must not reach any pod.
out=$(chart --set compressor.enabled=true --set provisioner.enabled=true --set podSecurityContext.fsGroup=false)
has 'fsGroup: false' "$out" && fail "fsGroup: false reaches a pod"
[ "$(grep -c 'runAsNonRoot: true' <<<"$out")" -ge 5 ] || fail "a pod loses its podSecurityContext"
echo "wal volume check: ok"
