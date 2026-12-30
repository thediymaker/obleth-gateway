{{- define "obleth.fullname" -}}
{{ .Release.Name }}-obleth
{{- end -}}

{{- define "obleth.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
app.kubernetes.io/name: obleth
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{/*
Standard labels for one workload's pods, Deployment and Service. Takes
(list $ "component"). app.kubernetes.io/name is `obleth` only for the gateway,
whose Deployment, Service, PDB, anti-affinity and NetworkPolicies select on
name + instance; every other workload is named after its component, so none of
its pods can match a gateway selector. All carry part-of: obleth. Selectors
are not changed (a Deployment's is immutable): they keep the labels they had.
*/}}
{{- define "obleth.podLabels" -}}
{{- $root := index . 0 -}}
{{- $component := index . 1 -}}
app.kubernetes.io/name: {{ eq $component "gateway" | ternary "obleth" $component }}
app.kubernetes.io/instance: {{ $root.Release.Name }}
app.kubernetes.io/component: {{ $component }}
app.kubernetes.io/part-of: obleth
{{- end -}}

{{- define "obleth.componentLabels" -}}
{{- $root := index . 0 -}}
helm.sh/chart: {{ printf "%s-%s" $root.Chart.Name $root.Chart.Version | replace "+" "_" }}
{{ include "obleth.podLabels" . }}
app.kubernetes.io/version: {{ $root.Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ $root.Release.Service }}
{{- end -}}

{{/*
Secret names are existingSecret-aware: production installs point the chart at a
pre-created Secret so real credentials never live in values files or CLI history.
When the corresponding existingSecret is empty, the chart renders and references
its own Secret instead.
*/}}
{{- define "obleth.secretName" -}}
{{- if .Values.obleth.existingSecret -}}
{{ .Values.obleth.existingSecret }}
{{- else -}}
{{ include "obleth.fullname" . }}-secret
{{- end -}}
{{- end -}}

{{- define "obleth.controlPlaneSecretName" -}}
{{- if .Values.controlPlane.existingSecret -}}
{{ .Values.controlPlane.existingSecret }}
{{- else -}}
{{ .Release.Name }}-control-plane-secret
{{- end -}}
{{- end -}}

{{/*
Restart checksums that see only what a workload reads, so a change to one
Secret key rolls only the pods that use it. With an existing Secret the chart
cannot see the values, so the checksum follows the Secret's name: rotating a
value in place still needs a manual restart of the pods that read it.
*/}}
{{- define "obleth.adminTokenChecksum" -}}
{{- if .Values.obleth.existingSecret -}}
{{ printf "existingSecret:%s" .Values.obleth.existingSecret | sha256sum }}
{{- else -}}
{{ .Values.obleth.adminToken | default "" | sha256sum }}
{{- end -}}
{{- end -}}

{{- /* Takes (list $ password) for a bundled datastore's password. */ -}}
{{- define "obleth.datastorePasswordChecksum" -}}
{{- $root := index . 0 -}}
{{- if $root.Values.obleth.existingSecret -}}
{{ printf "existingSecret:%s" $root.Values.obleth.existingSecret | sha256sum }}
{{- else -}}
{{ index . 1 | default "" | sha256sum }}
{{- end -}}
{{- end -}}

{{/*
Gateway env entries for optional values: each renders only when its key is
present, so a release upgraded with --reuse-values from a chart without the
key keeps the gateway's own default and an unchanged pod spec. Renders a YAML
list (or nothing) for the caller to indent.
*/}}
{{- define "obleth.gatewayOptionalEnv" -}}
{{- $o := .Values.obleth -}}
{{- $classifier := dig "autoClassifier" dict $o -}}
{{- $rows := list
  (list "OBLETH_FAIRSHARE_ALGORITHM" $o "fairshareAlgorithm")
  (list "OBLETH_UPSTREAM_POOL_IDLE_SECS" $o "upstreamPoolIdleSecs")
  (list "OBLETH_UPSTREAM_TCP_KEEPALIVE_SECS" $o "upstreamTcpKeepaliveSecs")
  (list "OBLETH_SESSION_ID_DERIVATION" $o "sessionIdDerivation")
  (list "OBLETH_CRASH_GUARD" $o "crashGuard")
  (list "OBLETH_AUTO_CLASSIFIER_ENABLED" $classifier "enabled")
  (list "OBLETH_AUTO_CLASSIFIER_MODEL" $classifier "model")
  (list "OBLETH_AUTO_CLASSIFIER_TIMEOUT_MS" $classifier "timeoutMs")
  (list "OBLETH_BATCH_MAX_ATTEMPTS" $o.batches "maxAttempts")
  (list "OBLETH_BATCH_RUNNER" $o.batches "runner")
-}}
{{- if .Values.compressor.enabled -}}
{{- $rows = append $rows (list "OBLETH_COMPRESSOR_TIMEOUT_MS" .Values.compressor "timeoutMs") -}}
{{- end -}}
{{- range $rows -}}
{{- $vals := index . 1 -}}
{{- $key := index . 2 -}}
{{- if and (kindIs "map" $vals) (hasKey $vals $key) }}
- { name: {{ index . 0 }}, value: {{ index $vals $key | quote }} }
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
Pod anti-affinity for the obleth data plane, driven by .Values.affinity.antiAffinity
("soft" preferred | "hard" required | "" disabled). Emits the full `affinity:` key
so callers can `{{ include "obleth.antiAffinity" . | nindent 6 }}` under a pod spec.
*/}}
{{- define "obleth.antiAffinity" -}}
{{- $aff := .Values.affinity | default dict -}}
{{- $mode := $aff.antiAffinity | default "soft" -}}
{{- if eq $mode "soft" }}
affinity:
  podAntiAffinity:
    preferredDuringSchedulingIgnoredDuringExecution:
      - weight: 100
        podAffinityTerm:
          topologyKey: kubernetes.io/hostname
          labelSelector:
            matchLabels:
              app.kubernetes.io/name: obleth
              app.kubernetes.io/instance: {{ .Release.Name }}
{{- else if eq $mode "hard" }}
affinity:
  podAntiAffinity:
    requiredDuringSchedulingIgnoredDuringExecution:
      - topologyKey: kubernetes.io/hostname
        labelSelector:
          matchLabels:
            app.kubernetes.io/name: obleth
            app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}
{{- end -}}

{{/*
Dependency URLs are toggle-aware: when the bundled dep is enabled, use the
in-chart service name; otherwise use the operator-supplied external URL. This
keeps obleth startup correct whether deps are bundled or external.
*/}}
{{- define "obleth.databaseUrl" -}}
{{- if .Values.postgres.enabled -}}
postgres://{{ .Values.postgres.user }}:{{ required "postgres.password is required" .Values.postgres.password }}@{{ .Release.Name }}-postgres:5432/{{ .Values.postgres.db }}
{{- else -}}
{{ required "postgres.enabled=false requires postgres.external.url" .Values.postgres.external.url }}
{{- end -}}
{{- end -}}

{{/*
The dashboard's own login on the bundled Postgres, limited to its sign-in
tables; the control-plane pod's init container creates it. Its password is
derived from the gateway's, one way, so there is no second value to set and
the dashboard cannot work back to the gateway's. An external Postgres keeps
the gateway's URL until controlPlane.databaseUrl names another user: the chart
cannot know that its user may create roles.
*/}}
{{- define "obleth.dashboardDatabaseUrl" -}}
{{- if .Values.postgres.enabled -}}
{{- $owner := required "postgres.password is required" .Values.postgres.password -}}
postgres://obleth_dashboard:{{ derivePassword 1 "maximum" $owner "obleth_dashboard" .Release.Name | sha256sum }}@{{ .Release.Name }}-postgres:5432/{{ .Values.postgres.db }}
{{- else -}}
{{ include "obleth.databaseUrl" . }}
{{- end -}}
{{- end -}}

{{/*
The bundled Redis always requires AUTH, so its URL carries the password. This
helper is only rendered into the obleth Secret, never a plain env value.
*/}}
{{- define "obleth.redisUrl" -}}
{{- if .Values.redis.enabled -}}
{{- $pw := required "redis.password is required when redis.enabled=true (set via --set or obleth.existingSecret)" .Values.redis.password -}}
{{- if regexMatch "[@:/?#%[:space:]]" $pw -}}
{{- fail "redis.password must not contain '@', ':', '/', '?', '#', '%' or whitespace: it is embedded unescaped in the Redis URL, which the gateway percent-decodes. Use a hex value, e.g. `openssl rand -hex 32`." -}}
{{- end -}}
redis://:{{ $pw }}@{{ .Release.Name }}-redis:6379
{{- else -}}
{{ required "redis.enabled=false requires redis.external.url" .Values.redis.external.url }}
{{- end -}}
{{- end -}}

{{- define "obleth.clickhouseUrl" -}}
{{- if .Values.clickhouse.enabled -}}
http://{{ .Release.Name }}-clickhouse:8123
{{- else -}}
{{ required "clickhouse.enabled=false requires clickhouse.external.url" .Values.clickhouse.external.url }}
{{- end -}}
{{- end -}}

{{- define "obleth.upstream" -}}
{{- if .Values.obleth.upstreamBaseUrl -}}
{{ .Values.obleth.upstreamBaseUrl }}
{{- else if .Values.benchmarkBackend.enabled -}}
http://{{ .Release.Name }}-benchmark-backend:8081
{{- else -}}
{{ required "set obleth.upstreamBaseUrl when benchmarkBackend.enabled=false" .Values.obleth.upstreamBaseUrl }}
{{- end -}}
{{- end -}}

{{/*
Non-empty when the kubernetes capacity source is configured: discovery on and
at least one namespace listed. Gates the gateway ServiceAccount, its per-
namespace EndpointSlice-read Roles and RoleBindings, and the pod's use of that
account.
*/}}
{{- define "obleth.capacityDiscoveryRbac" -}}
{{- $cd := .Values.obleth.capacityDiscovery | default dict -}}
{{- if and $cd.enabled $cd.namespaces -}}true{{- end -}}
{{- end -}}

{{- /*
The gateway pod's securityContext: podSecurityContext, plus, when a volume of
the operator's holds the telemetry WAL, the image's group as fsGroup. Most
block storage mounts a new filesystem as root:root 0755, on which the gateway
could spill nothing. A podSecurityContext.fsGroup of the operator's own wins;
false leaves it out (OpenShift assigns one itself).
*/}}
{{- define "obleth.gatewayPodSecurityContext" -}}
{{- $ctx := deepCopy (.Values.podSecurityContext | default dict) -}}
{{- if and .Values.obleth.walVolume (not (hasKey $ctx "fsGroup")) -}}
{{- $ctx = merge $ctx (dict "fsGroup" 10001 "fsGroupChangePolicy" "OnRootMismatch") -}}
{{- end -}}
{{- include "obleth.withoutFalseFsGroup" $ctx -}}
{{- end -}}

{{- /*
podSecurityContext for the other pods. fsGroup: false means none here too:
Kubernetes takes a number only.
*/}}
{{- define "obleth.podSecurityContext" -}}
{{- include "obleth.withoutFalseFsGroup" (deepCopy (.Values.podSecurityContext | default dict)) -}}
{{- end -}}

{{- define "obleth.withoutFalseFsGroup" -}}
{{- $ctx := . -}}
{{- if eq (toString $ctx.fsGroup) "false" -}}
{{- $ctx = omit $ctx "fsGroup" "fsGroupChangePolicy" -}}
{{- end -}}
{{- toYaml $ctx -}}
{{- end -}}

{{/*
Whether the cluster inventory may read nodes and pods cluster-wide.
*/}}
{{- define "obleth.clusterInventoryRbac" -}}
{{- $ci := .Values.obleth.clusterInventory | default dict -}}
{{- if $ci.clusterRead -}}true{{- end -}}
{{- end -}}

{{/*
Whether the gateway runs as its own ServiceAccount: when anything it reads
from the Kubernetes API is granted to it.
*/}}
{{- define "obleth.serviceAccount" -}}
{{- if or (include "obleth.capacityDiscoveryRbac" .) (include "obleth.clusterInventoryRbac" .) -}}true{{- end -}}
{{- end -}}

{{/*
config.d override for the bundled ClickHouse. The stock image logs at trace
and keeps its own system log tables (query_log, text_log, metric_log, ...)
forever, which on a busy gateway outgrows the usage ledger many times over.
Each listed table is partitioned by day and expires after
clickhouse.systemLogRetentionDays; with ttl_only_drop_parts an expired day is
dropped whole rather than rewritten. text_log keeps warnings and errors only.
Tables the image already bounds (asynchronous_insert_log, blob_storage_log)
and opentelemetry_span_log, whose custom engine takes no TTL, are left alone.

metric_log is off unless clickhouse.metricLog is true. It snapshots every
internal counter once a second into one row of about 1,000 columns, and a
merge of such a part holds a buffer per column: about 4 GiB on this image,
which is what got 4 GiB pods OOM-killed. Nothing in Obleth reads it. When it
is on, its merges run column by column (the vertical algorithm), which keeps
the peak to tens of MiB. The server's own memory cap is set to
clickhouse.memoryRatio of the container limit instead of the image's 0.9, so
a runaway allocation fails inside ClickHouse before the kernel kills the pod.
query_metric_log, which ClickHouse 26 adds, is the same wide row once a second
for each query that runs longer than a second, and follows the same switch.
*/}}
{{- define "obleth.clickhouseConfig" -}}
{{- /* An upgrade with --reuse-values from a chart before this setting carries no key: use the default. */ -}}
{{- $days := 7 -}}
{{- if hasKey .Values.clickhouse "systemLogRetentionDays" -}}
{{- $days = int .Values.clickhouse.systemLogRetentionDays -}}
{{- end -}}
{{- if lt $days 1 -}}
{{- fail "clickhouse.systemLogRetentionDays must be at least 1" -}}
{{- end -}}
{{- $ratio := 0.75 -}}
{{- if hasKey .Values.clickhouse "memoryRatio" -}}
{{- $ratio = .Values.clickhouse.memoryRatio -}}
{{- end -}}
{{- if or (le (float64 $ratio) 0.0) (gt (float64 $ratio) 1.0) -}}
{{- fail "clickhouse.memoryRatio must be above 0 and at most 1" -}}
{{- end }}
<clickhouse>
    <logger>
        <level>{{ .Values.clickhouse.logLevel | default "information" }}</level>
    </logger>
    <max_server_memory_usage_to_ram_ratio>{{ $ratio }}</max_server_memory_usage_to_ram_ratio>
    <mark_cache_size>268435456</mark_cache_size>
    <index_mark_cache_size>67108864</index_mark_cache_size>
    <uncompressed_cache_size>0</uncompressed_cache_size>
{{- $wide := list "metric_log" "query_metric_log" }}
{{- range list "query_log" "query_thread_log" "query_views_log" "part_log" "trace_log" "text_log" "metric_log" "query_metric_log" "error_log" "asynchronous_metric_log" "processors_profile_log" "backup_log" "background_schedule_pool_log" }}
{{- if and (has . $wide) (not $.Values.clickhouse.metricLog) }}
    <{{ . }} remove="remove"/>
{{- else }}
    <{{ . }}>
        <partition_by>event_date</partition_by>
        <ttl>event_date + INTERVAL {{ $days }} DAY DELETE</ttl>
        {{- if has . $wide }}
        <settings>ttl_only_drop_parts = 1, vertical_merge_algorithm_min_rows_to_activate = 1, vertical_merge_algorithm_min_columns_to_activate = 1</settings>
        {{- else }}
        <settings>ttl_only_drop_parts = 1</settings>
        {{- end }}
        {{- if eq . "text_log" }}
        <level>warning</level>
        {{- end }}
    </{{ . }}>
{{- end }}
{{- end }}
</clickhouse>
{{- end -}}

{{/*
Where the bundled datastores (Postgres, Redis, ClickHouse) may run. Their
volumes come from the cluster's storage, which on some clusters only reaches
some nodes; `datastores.nodeSelector` and `datastores.tolerations` keep them on
nodes that can attach it. Renders nothing when both are empty.
*/}}
{{- define "obleth.datastorePlacement" -}}
{{- with .Values.datastores.nodeSelector }}
nodeSelector: {{- toYaml . | nindent 2 }}
{{- end }}
{{- with .Values.datastores.tolerations }}
tolerations: {{- toYaml . | nindent 2 }}
{{- end }}
{{- end -}}

{{/*
A compressor count from values, as a whole number: (list .Values.compressor
"key" default min). A missing or empty key gives the default, and an explicit 0
is kept (a 0 waiting room means a busy scorer answers at once). Anything that is
not a whole number of at least min fails the render.
*/}}
{{- define "obleth.compressorCount" -}}
{{- $vals := index . 0 -}}
{{- $key := index . 1 -}}
{{- $v := index . 2 -}}
{{- if and (hasKey $vals $key) (not (kindIs "invalid" (index $vals $key))) -}}
{{- $v = index $vals $key -}}
{{- end -}}
{{- if or (not (regexMatch "^[0-9]+$" (toString $v))) (lt (int $v) (int (index . 3))) -}}
{{- fail (printf "compressor.%s must be a whole number of at least %d, not %v" $key (int (index . 3)) $v) -}}
{{- end -}}
{{- int $v -}}
{{- end -}}
