{{- define "relayorb.name" -}}
{{- if contains "relayorb" .Release.Name }}{{ .Release.Name | trunc 50 | trimSuffix "-" }}{{ else }}{{ printf "%s-relayorb" .Release.Name | trunc 50 | trimSuffix "-" }}{{ end }}
{{- end }}

{{- define "relayorb.selector" -}}
app.kubernetes.io/name: relayorb
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "relayorb.labels" -}}
{{ include "relayorb.selector" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ .Chart.Name }}-{{ .Chart.Version }}
{{- end }}

{{- define "relayorb.postgres" -}}
{{- if or .Values.database.url .Values.database.existingSecret }}yes{{ end }}
{{- end }}
