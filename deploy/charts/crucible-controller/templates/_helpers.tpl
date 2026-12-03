{{- define "crucible-controller.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "crucible-controller.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "crucible-controller.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/* managed-by=crucible is required by `crucible ps` and the controller pod watch. */}}
{{- define "crucible-controller.labels" -}}
helm.sh/chart: {{ include "crucible-controller.chart" . }}
{{ include "crucible-controller.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
{{- with .Values.commonLabels }}
{{ toYaml . }}
{{- end }}
{{- end -}}

{{- define "crucible-controller.selectorLabels" -}}
app.kubernetes.io/name: {{ include "crucible-controller.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/managed-by: crucible
crucible.dev/role: controller
{{- end -}}

{{- define "crucible-controller.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "crucible-controller.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{- define "crucible-controller.turnServiceAccountName" -}}
{{- if .Values.controller.turnRbac.create -}}
{{- required "controller.turnRbac.create needs controller.turnServiceAccount" .Values.controller.turnServiceAccount -}}
{{- else -}}
{{- include "crucible-controller.serviceAccountName" . -}}
{{- end -}}
{{- end -}}

{{- define "crucible-controller.turnServiceAccountNamespace" -}}
{{- if .Values.controller.turnRbac.create -}}
{{- .Values.controller.podNamespace -}}
{{- else -}}
{{- .Release.Namespace -}}
{{- end -}}
{{- end -}}

{{- define "crucible-controller.image" -}}
{{- if .Values.image.ref -}}
{{- .Values.image.ref -}}
{{- else if .Values.image.digest -}}
{{- printf "%s@%s" .Values.image.repository .Values.image.digest -}}
{{- else -}}
{{- printf "%s:%s" .Values.image.repository .Values.image.tag -}}
{{- end -}}
{{- end -}}

{{- define "crucible-controller.route.tlsSecretName" -}}
{{- printf "%s-route-tls" (include "crucible-controller.fullname" .) | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "crucible-controller.cnpgClusterName" -}}
{{- printf "%s-postgres" (include "crucible-controller.fullname" .) | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "crucible-controller.vaultAddr" -}}
{{- if .Values.controller.vault.addr -}}
{{- .Values.controller.vault.addr -}}
{{- else if .Values.vault.enabled -}}
{{- printf "http://%s-vault.%s.svc:8200" .Release.Name .Release.Namespace -}}
{{- end -}}
{{- end -}}

{{/* Join a string map to comma-separated "k=v" pairs in sorted key order. */}}
{{- define "crucible-controller.kvPairs" -}}
{{- $pairs := list -}}
{{- range $k := keys . | sortAlpha -}}
{{- $pairs = append $pairs (printf "%s=%s" $k (index $ $k)) -}}
{{- end -}}
{{- join "," $pairs -}}
{{- end -}}

{{- define "crucible-controller.validate" -}}
{{- if and .Values.ingress.enabled .Values.route.enabled -}}
{{- fail "ingress.enabled and route.enabled are mutually exclusive" -}}
{{- end -}}
{{- if .Values.ingress.enabled -}}
{{- if not .Values.secrets.apiToken.existingSecret -}}
{{- fail "ingress.enabled requires secrets.apiToken.existingSecret (without CONTROLLER_API_TOKEN the API binds loopback-only)" -}}
{{- end -}}
{{- if not .Values.ingress.host -}}
{{- fail "ingress.enabled requires ingress.host" -}}
{{- end -}}
{{- end -}}
{{- if .Values.route.enabled -}}
{{- if not .Values.secrets.apiToken.existingSecret -}}
{{- fail "route.enabled requires secrets.apiToken.existingSecret (without CONTROLLER_API_TOKEN the API binds loopback-only)" -}}
{{- end -}}
{{- if and .Values.route.certificate.issuerRef (not .Values.route.host) -}}
{{- fail "route.certificate.issuerRef requires route.host" -}}
{{- end -}}
{{- end -}}
{{- if .Values.externalRoute.enabled -}}
{{- if not .Values.externalRoute.host -}}
{{- fail "externalRoute.enabled requires externalRoute.host" -}}
{{- end -}}
{{- if not .Values.secrets.apiToken.existingSecret -}}
{{- fail "externalRoute.enabled requires secrets.apiToken.existingSecret" -}}
{{- end -}}
{{- end -}}
{{- if .Values.apiRoute.enabled -}}
{{- if not .Values.apiRoute.host -}}
{{- fail "apiRoute.enabled requires apiRoute.host" -}}
{{- end -}}
{{- if not .Values.secrets.apiToken.existingSecret -}}
{{- fail "apiRoute.enabled requires secrets.apiToken.existingSecret" -}}
{{- end -}}
{{- end -}}
{{- if and .Values.webhooks.enabled (not .Values.externalRoute.enabled) -}}
{{- fail "webhooks.enabled requires externalRoute.enabled (/hooks rides externalRoute.host)" -}}
{{- end -}}
{{- if .Values.auth.enabled -}}
{{- if not .Values.auth.existingSecret -}}
{{- fail "auth.enabled requires auth.existingSecret" -}}
{{- end -}}
{{- if not .Values.auth.oidc.issuerUrl -}}
{{- fail "auth.enabled requires auth.oidc.issuerUrl" -}}
{{- end -}}
{{- if not .Values.auth.oidc.redirectUrl -}}
{{- fail "auth.enabled requires auth.oidc.redirectUrl" -}}
{{- end -}}
{{- end -}}
{{- if .Values.database.cnpg.enabled -}}
{{- if or .Values.database.existingSecret .Values.database.url -}}
{{- fail "database.cnpg.enabled is mutually exclusive with database.existingSecret and database.url" -}}
{{- end -}}
{{- if lt (.Values.database.cnpg.instances | int) 1 -}}
{{- fail "database.cnpg.instances must be at least 1" -}}
{{- end -}}
{{- if not .Values.database.cnpg.storage.size -}}
{{- fail "database.cnpg.enabled requires database.cnpg.storage.size" -}}
{{- end -}}
{{- end -}}
{{- if .Values.controller.vault.enabled -}}
{{- if not (include "crucible-controller.vaultAddr" .) -}}
{{- fail "controller.vault.enabled requires controller.vault.addr (or vault.enabled=true)" -}}
{{- end -}}
{{- if eq .Values.controller.vault.auth "approle" -}}
{{- if not .Values.controller.vault.approle.roleId -}}
{{- fail "controller.vault.auth=approle requires controller.vault.approle.roleId" -}}
{{- end -}}
{{- if not .Values.controller.vault.approle.existingSecret -}}
{{- fail "controller.vault.auth=approle requires controller.vault.approle.existingSecret" -}}
{{- end -}}
{{- else if eq .Values.controller.vault.auth "jwt" -}}
{{- if not .Values.controller.vault.jwt.role -}}
{{- fail "controller.vault.auth=jwt requires controller.vault.jwt.role" -}}
{{- end -}}
{{- if not .Values.controller.vault.jwt.audience -}}
{{- fail "controller.vault.auth=jwt requires controller.vault.jwt.audience" -}}
{{- end -}}
{{- else -}}
{{- fail (printf "controller.vault.auth must be \"approle\" or \"jwt\", got %q" .Values.controller.vault.auth) -}}
{{- end -}}
{{- end -}}
{{- range .Values.controller.vault.sync.secrets -}}
{{- if not .name -}}{{- fail "every controller.vault.sync.secrets entry requires name" -}}{{- end -}}
{{- if not .path -}}{{- fail (printf "controller.vault.sync.secrets entry %q requires path" .name) -}}{{- end -}}
{{- if not .keys -}}{{- fail (printf "controller.vault.sync.secrets entry %q requires keys" .name) -}}{{- end -}}
{{- end -}}
{{- end -}}

{{- define "crucible-controller.vaultEnv" -}}
- name: VAULT_ADDR
  value: {{ include "crucible-controller.vaultAddr" . | quote }}
- name: VAULT_AUTH
  value: {{ .Values.controller.vault.auth | quote }}
- name: VAULT_MOUNT
  value: {{ .Values.controller.vault.mount | quote }}
{{- with .Values.controller.vault.namespace }}
- name: VAULT_NAMESPACE
  value: {{ . | quote }}
{{- end }}
- name: VAULT_RENEW_THRESHOLD_SECS
  value: {{ .Values.controller.vault.renewThresholdSecs | quote }}
{{- if .Values.controller.vault.caSecret }}
- name: VAULT_CACERT
  value: {{ printf "%s/%s" .Values.controller.vault.caMountPath .Values.controller.vault.caKey | quote }}
{{- end }}
{{- if eq .Values.controller.vault.auth "approle" }}
- name: VAULT_ROLE_ID
  value: {{ .Values.controller.vault.approle.roleId | quote }}
- name: VAULT_APPROLE_MOUNT
  value: {{ .Values.controller.vault.approle.mount | quote }}
- name: VAULT_SECRET_ID_FILE
  value: {{ printf "%s/%s" .Values.controller.vault.approle.mountPath .Values.controller.vault.approle.secretIdKey | quote }}
{{- else }}
- name: VAULT_JWT_ROLE
  value: {{ .Values.controller.vault.jwt.role | quote }}
- name: VAULT_JWT_TOKEN_FILE
  value: {{ printf "%s/token" .Values.controller.vault.jwt.mountPath | quote }}
{{- end }}
{{- end -}}

{{- define "crucible-controller.vaultVolumeMounts" -}}
{{- if eq .Values.controller.vault.auth "approle" -}}
- name: vault-secret-id
  mountPath: {{ .Values.controller.vault.approle.mountPath }}
  readOnly: true
{{- else -}}
- name: vault-jwt
  mountPath: {{ .Values.controller.vault.jwt.mountPath }}
  readOnly: true
{{- end }}
{{- if .Values.controller.vault.caSecret }}
- name: vault-ca
  mountPath: {{ .Values.controller.vault.caMountPath }}
  readOnly: true
{{- end }}
{{- end -}}

{{- define "crucible-controller.vaultVolumes" -}}
{{- if eq .Values.controller.vault.auth "approle" -}}
- name: vault-secret-id
  secret:
    secretName: {{ .Values.controller.vault.approle.existingSecret }}
{{- else -}}
- name: vault-jwt
  projected:
    sources:
      - serviceAccountToken:
          path: token
          audience: {{ .Values.controller.vault.jwt.audience | quote }}
          expirationSeconds: 3600
{{- end }}
{{- if .Values.controller.vault.caSecret }}
- name: vault-ca
  secret:
    secretName: {{ .Values.controller.vault.caSecret }}
{{- end }}
{{- end -}}

{{/* Distinct from selectorLabels so vault-sync objects are never selected by the Service or GC sweep. */}}
{{- define "crucible-controller.vaultSyncLabels" -}}
helm.sh/chart: {{ include "crucible-controller.chart" . }}
app.kubernetes.io/name: {{ include "crucible-controller.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/component: vault-sync
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
{{- with .Values.commonLabels }}
{{ toYaml . }}
{{- end }}
{{- end -}}
