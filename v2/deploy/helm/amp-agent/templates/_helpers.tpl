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

{{/* AMP_HARNESS_CONFIG_TOML: the [providers.<id>] table, plus [roles.<role>] for provider.roles.
     No [models] (AMP_HARNESS_MODEL sets inherit mode) and no [server]. */}}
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
{{- /* Per-role models: a role named here overrides AMP_HARNESS_MODEL (provider.model) for that
     role only; roles not named keep provider.model. A value is a model name, or {model, thinking}. */}}
{{- range $role, $spec := ($p.roles | default dict) }}
{{- $m := "" }}{{- if kindIs "string" $spec }}{{ $m = $spec }}{{ else if kindIs "map" $spec }}{{ $m = toString ($spec.model | default "") }}{{ end }}

[roles.{{ $role }}]
model = {{ toJson (printf "%s/%s" $p.id $m) }}
{{- if and (kindIs "map" $spec) $spec.thinking }}
thinking = {{ toJson $spec.thinking }}
{{- end }}
{{- end }}
{{- end -}}

{{/* An inline table with arbitrary (quoted) keys, for [mcp.<name>] env, headers and oauth. Values
     are rendered by amp-agent.tomlValue (strings, bools, integers, lists of strings). */}}
{{- define "amp-agent.tomlInline" -}}
{{- $pairs := list -}}
{{- range $k, $v := . -}}
{{- $pairs = append $pairs (printf "%s = %s" (toJson (toString $k)) (include "amp-agent.tomlValue" $v)) -}}
{{- end -}}
{{- printf "{ %s }" (join ", " $pairs) -}}
{{- end -}}

{{/* The MCP servers to render: .Values.mcpServers, plus [mcp.playwright] when playwright.enabled.
     Returned as YAML (include can only return text); read back with fromYaml. */}}
{{- define "amp-agent.mcpServers" -}}
{{- $servers := deepCopy (.Values.mcpServers | default dict) -}}
{{- $pw := .Values.playwright | default dict -}}
{{- if $pw.enabled -}}
{{- if hasKey $servers "playwright" }}{{ fail "amp-agent: playwright.enabled and mcpServers.playwright both define [mcp.playwright]; use one" }}{{ end -}}
{{- $args := list "--headless" "--browser" "chromium" "--no-sandbox" "--isolated" "--output-dir" ($pw.outputDir | default "/tmp/playwright-mcp") -}}
{{- $args = concat $args ($pw.extraArgs | default list) -}}
{{- $_ := set $servers "playwright" (dict "type" "stdio" "command" ($pw.command | default "/usr/local/bin/playwright-mcp") "args" $args "env" (dict "PLAYWRIGHT_BROWSERS_PATH" ($pw.browsersPath | default "/ms-playwright"))) -}}
{{- end -}}
{{- toYaml $servers -}}
{{- end -}}

{{/* Whether the harness ConfigMap exists: a custom provider or at least one MCP server. */}}
{{- define "amp-agent.harnessConfig" -}}
{{- if or .Values.provider.enabled (gt (len (include "amp-agent.mcpServers" . | fromYaml)) 0) }}true{{ end -}}
{{- end -}}

{{/* [mcp.<name>] tables (schema: v2/harness/crates/amp-core/src/mcp_config.rs). Keys are checked
     against the harness's (it refuses unknown keys), names against its server-name rule, and env
     and header values must not be literal secrets (use secret_env / secret_headers / ${env:..}). */}}
{{- define "amp-agent.mcpToml" -}}
{{- $servers := include "amp-agent.mcpServers" . | fromYaml -}}
{{- $allowed := list "type" "command" "args" "env" "secret_env" "env_file" "cwd" "env_inherit" "url" "headers" "secret_headers" "bearer_env" "auth" "oauth" "ca_file" "protocol" "socket" "fallback_sse" "enabled" "roles" "startup" "startup_timeout_secs" "call_timeout_secs" "max_output_tokens" "instructions" "scope" -}}
{{- $secretName := "(?i)(AUTHORIZATION|TOKEN|SECRET|PASSWORD|PASSWD|API_KEY|APIKEY|PRIVATE_KEY|COOKIE|CREDENTIAL)|_KEY$|^KEY$" -}}
{{- $secretValue := "(?i)^\\s*(bearer |basic |sk-|ghp_|gho_|ghs_|github_pat_|glpat-|xoxb-|xoxp-|akia)\\S" -}}
{{- range $name, $spec := $servers }}
{{- if not (regexMatch "^[a-z0-9][a-z0-9-]{0,31}$" $name) }}{{ fail (printf "amp-agent: mcpServers name %q must be 1-32 characters of a-z, 0-9 and -, starting with a letter or digit" $name) }}{{ end }}
{{- if or (eq $name "amp") (eq $name "harness") }}{{ fail (printf "amp-agent: mcpServers name %q is reserved for AMP" $name) }}{{ end }}
{{- if not (kindIs "map" $spec) }}{{ fail (printf "amp-agent: mcpServers.%s must be a table" $name) }}{{ end }}
{{- range $k, $v := $spec }}
{{- if not (has $k $allowed) }}{{ fail (printf "amp-agent: mcpServers.%s.%s is not an [mcp.<name>] key (mcp_config.rs refuses unknown keys)" $name $k) }}{{ end }}
{{- if and (has $k (list "env" "headers")) (not (kindIs "map" $v)) }}{{ fail (printf "amp-agent: mcpServers.%s.%s must be a map" $name $k) }}{{ end }}
{{- end }}
{{- range $section := list "env" "headers" }}
{{- range $var, $val := (get $spec $section | default dict) }}
{{- if not (kindIs "string" $val) }}{{ fail (printf "amp-agent: mcpServers.%s.%s.%s must be a string" $name $section $var) }}{{ end }}
{{- if and (regexMatch $secretName (replace "-" "_" $var)) $val (not (hasPrefix "${" $val)) }}{{ fail (printf "amp-agent: mcpServers.%s.%s.%s looks like a secret; never put it in values: list it in secret_env / secret_headers, or reference ${env:VAR}" $name $section $var) }}{{ end }}
{{- if regexMatch $secretValue $val }}{{ fail (printf "amp-agent: mcpServers.%s.%s.%s holds a credential-looking literal; never put it in values" $name $section $var) }}{{ end }}
{{- end }}
{{- end }}

[mcp.{{ $name }}]
{{- range $k, $v := $spec }}
{{- if kindIs "map" $v }}
{{ $k }} = {{ include "amp-agent.tomlInline" $v }}
{{- else }}
{{ $k }} = {{ include "amp-agent.tomlValue" $v }}
{{- end }}
{{- end }}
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
{{- range $role, $spec := ($v.provider.roles | default dict) -}}
{{- if not (regexMatch "^[a-z][a-z0-9-]*$" $role) }}{{ fail (printf "amp-agent: provider.roles key %q is not a role name" $role) }}{{ end -}}
{{- $m := "" -}}{{- if kindIs "string" $spec }}{{ $m = $spec }}{{ else if kindIs "map" $spec }}{{ $m = toString ($spec.model | default "") }}{{ end -}}
{{- if not (hasKey ($v.provider.models | default dict) $m) }}{{ fail (printf "amp-agent: provider.roles.%s model %q must be declared under provider.models" $role $m) }}{{ end -}}
{{- end -}}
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
