{{/*
Name of the Secret holding Postgres credentials (keys: username, password, url).
Uses postgres.existingSecret when set, otherwise the chart-managed secret.
*/}}
{{- define "tpt.postgresSecret" -}}
{{- .Values.postgres.existingSecret | default (printf "%s-postgres" .Release.Name) -}}
{{- end -}}

{{/*
Name of the Secret holding application-server secrets (keys: jwtSecret, metricsToken).
Uses serverSecrets.existingSecret when set, otherwise the chart-managed secret.
*/}}
{{- define "tpt.serverSecret" -}}
{{- .Values.serverSecrets.existingSecret | default (printf "%s-server" .Release.Name) -}}
{{- end -}}

{{/*
In-cluster Redis URL. Derived from the release name so it matches the Redis Service.
*/}}
{{- define "tpt.redisUrl" -}}
{{- printf "redis://%s-redis:6379" .Release.Name -}}
{{- end -}}

{{/*
Container security context shared by application and data containers: no privilege
escalation, no Linux capabilities, and a read-only root filesystem where the workload
allows it.
*/}}
{{- define "tpt.containerSecurityContext" -}}
allowPrivilegeEscalation: false
capabilities:
  drop: ["ALL"]
{{- end -}}
