{{- define "amp-agent.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "amp-agent.fullname" -}}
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

{{- define "amp-agent.selectorLabels" -}}
app.kubernetes.io/name: {{ include "amp-agent.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "amp-agent.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
{{ include "amp-agent.selectorLabels" . }}
app.kubernetes.io/version: {{ .Values.image.tag | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/component: agent
{{- end -}}

{{/* One TOML value from a Helm value: bool, integer, string, list of strings, or a flat map of
     snake_case keys to strings (an inline table, e.g. ModelSpec.thinking_map). */}}
{{- define "amp-agent.tomlValue" -}}
{{- if kindIs "map" . -}}
{{- $pairs := list -}}
{{- range $k, $v := . -}}
{{- if not (regexMatch "^[a-z][a-z0-9_]*$" $k) }}{{ fail (printf "amp-agent: invalid provider table key %q" $k) }}{{ end -}}
{{- if not (kindIs "string" $v) }}{{ fail (printf "amp-agent: provider table %q value must be a string, got %s" $k (kindOf $v)) }}{{ end -}}
{{- $pairs = append $pairs (printf "%s = %s" $k (toJson $v)) -}}
{{- end -}}
{{- printf "{ %s }" (join ", " $pairs) -}}
{{- else if kindIs "bool" . -}}
{{- . -}}
{{- else if or (kindIs "float64" .) (kindIs "int" .) (kindIs "int64" .) -}}
{{- int64 . -}}
{{- else if kindIs "slice" . -}}
{{- $items := list -}}
{{- range . }}{{ $items = append $items (toString .) }}{{ end -}}
{{- toJson $items -}}
{{- else if kindIs "string" . -}}
{{- toJson . -}}
{{- else -}}
{{- fail (printf "amp-agent: provider values must be bool, integer, string or list, got %s" (kindOf .)) -}}
{{- end -}}
{{- end -}}

{{/* key = value lines for a flat map; keys must be ProviderSpec/ModelSpec-style snake_case. */}}
{{- define "amp-agent.tomlFields" -}}
{{- range $k, $v := . }}
{{- if not (regexMatch "^[a-z][a-z0-9_]*$" $k) }}{{ fail (printf "amp-agent: invalid provider field %q" $k) }}{{ end }}
{{ $k }} = {{ include "amp-agent.tomlValue" $v }}
{{- end }}
{{- end -}}

{{/* AMP_HARNESS_CONFIG_TOML: the [providers.<id>] table. No [models], [roles.*] or [server]. */}}
{{- define "amp-agent.providerToml" -}}
{{- $p := .Values.provider -}}
{{- $keyFile := printf "%s/%s" (trimSuffix "/" .Values.secret.mountPath) $p.keySecretKey -}}
# Rendered by the amp-agent Helm chart. The key is read from a mounted file, never the environment.
[providers.{{ $p.id }}]
name = {{ toJson $p.name }}
api = {{ toJson $p.api }}
base_url = {{ toJson $p.baseUrl }}
auth = "command"
auth_command = {{ toJson (list "cat" $keyFile) }}
{{- include "amp-agent.tomlFields" ($p.extra | default dict) }}
{{- range $model, $spec := $p.models }}

[providers.{{ $p.id }}.models.{{ toJson $model }}]
{{- include "amp-agent.tomlFields" ($spec | default dict) }}
{{- end }}
{{- end -}}

{{/* Render-time checks: required values, and no secret in the environment. */}}
{{- define "amp-agent.validate" -}}
{{- $v := .Values -}}
{{- if not $v.image.tag }}{{ fail "amp-agent: image.tag is required (a pinned version or sha-<7>)" }}{{ end -}}
{{- if eq (toString $v.image.tag) "latest" }}{{ fail "amp-agent: image.tag must be pinned, not latest" }}{{ end -}}
{{- if not $v.amp.url }}{{ fail "amp-agent: amp.url is required" }}{{ end -}}
{{- if not (hasPrefix "https://" $v.amp.url) }}{{ fail "amp-agent: amp.url must be https (remote control refuses plain http off loopback)" }}{{ end -}}
{{- if not (regexMatch "^[1-9][0-9]*$" (toString $v.amp.projectId)) }}{{ fail "amp-agent: amp.projectId must be a positive integer" }}{{ end -}}
{{- if not $v.secret.name }}{{ fail "amp-agent: secret.name is required (a hand-made Secret)" }}{{ end -}}
{{- if not $v.secret.keys.agentToken }}{{ fail "amp-agent: secret.keys.agentToken is required" }}{{ end -}}
{{- if lt (int $v.terminationGracePeriodSeconds) 30 }}{{ fail "amp-agent: terminationGracePeriodSeconds must be >= 30" }}{{ end -}}
{{- if le (int $v.terminationGracePeriodSeconds) (add (int $v.stopTimeoutSeconds) 2 | int) }}{{ fail "amp-agent: terminationGracePeriodSeconds must exceed stopTimeoutSeconds + 2" }}{{ end -}}
{{- $wsDir := toString (($v.persistence.workspace | default dict).dir) -}}
{{- if or (not (regexMatch "^[A-Za-z0-9._-]+$" $wsDir)) (eq $wsDir ".") (eq $wsDir "..") }}{{ fail "amp-agent: persistence.workspace.dir must be one path segment ([A-Za-z0-9._-]+, not . or ..): the agent's checkout under /workspace" }}{{ end -}}
{{- if hasKey ($v.persistence.workspace | default dict) "subPath" }}{{ fail "amp-agent: persistence.workspace.subPath was removed (git refuses a kubelet-made subPath dir); use persistence.workspace.dir" }}{{ end -}}
{{- if $v.provider.enabled -}}
{{- if not (regexMatch "^[A-Za-z0-9._-]+$" $v.provider.id) }}{{ fail "amp-agent: provider.id must match [A-Za-z0-9._-]+" }}{{ end -}}
{{- if not $v.provider.baseUrl }}{{ fail "amp-agent: provider.baseUrl is required" }}{{ end -}}
{{- if not $v.provider.keySecretKey }}{{ fail "amp-agent: provider.keySecretKey is required" }}{{ end -}}
{{- if not (hasKey ($v.provider.models | default dict) $v.provider.model) }}{{ fail (printf "amp-agent: provider.model %q must be declared under provider.models" $v.provider.model) }}{{ end -}}
{{- else if not (or $v.secret.keys.openrouterKey $v.secret.keys.anthropicKey) -}}
{{- fail "amp-agent: provider.enabled is false: set secret.keys.openrouterKey or secret.keys.anthropicKey" -}}
{{- end -}}
{{- $forbidden := list "AMP_AGENT_TOKEN" "OPENROUTER_API_KEY" "ANTHROPIC_API_KEY" "GIT_TOKEN" "GH_TOKEN" "AMP_HARNESS_PROFILE" "AMP_HARNESS_DUMPABLE" "AMP_HARNESS_CONFIG_TOML" "AMP_HARNESS_MODEL" "AMP_HARNESS_TRUST_REPO" -}}
{{- range $v.extraEnv -}}
{{- if hasKey . "valueFrom" }}{{ fail (printf "amp-agent: extraEnv %s uses valueFrom; secrets must be mounted files (*_FILE), never env" .name) }}{{ end -}}
{{- if eq .name "AMP_HARNESS_TRUST_REPO" }}{{ fail "amp-agent: extraEnv must not set AMP_HARNESS_TRUST_REPO (it would let a repo's role settings override the provider.model lock)" }}{{ end -}}
{{- if has .name $forbidden }}{{ fail (printf "amp-agent: extraEnv must not set %s" .name) }}{{ end -}}
{{- if regexMatch "(?i)(_KEY|_TOKEN|_SECRET|_PASSWORD)$" .name }}{{ fail (printf "amp-agent: extraEnv %s looks like a secret; mount it as a file instead" .name) }}{{ end -}}
{{- end -}}
{{- end -}}
