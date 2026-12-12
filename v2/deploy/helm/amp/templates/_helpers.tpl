{{/* Common name/labels helpers */}}
{{- define "amp.fullname" -}}
amp
{{- end -}}

{{- define "amp.labels" -}}
app.kubernetes.io/part-of: amp
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "amp.componentLabels" -}}
{{ include "amp.labels" . }}
app.kubernetes.io/component: {{ .component }}
{{- end -}}

{{- define "amp.image" -}}
{{- $registry := .root.Values.image.registry -}}
{{- $tag := .tag -}}
{{/* Empty per-component tag falls back to global.imageTag — lets ArgoCD/CI
     bump every AMP image in one place via a single helm parameter override
     (matching the odoo-operator Application's `image.tag` parameter pattern),
     instead of having to set 4 separate per-component tags per release. */}}
{{- if and (not $tag) .root.Values.global.imageTag -}}
{{- $tag = .root.Values.global.imageTag -}}
{{- end -}}
{{- if $registry -}}
{{ $registry }}/{{ .image }}:{{ $tag }}
{{- else -}}
{{ .image }}:{{ $tag }}
{{- end -}}
{{- end -}}

{{/* asynqmon's own subdomain — see values.yaml asynqmon.subdomain comment
     for why it isn't a path prefix under global.domain. */}}
{{- define "amp.asynqmonDomain" -}}
{{ .Values.asynqmon.subdomain }}.{{ .Values.global.domain }}
{{- end -}}

{{/* ---- Security contexts (Kubernetes "restricted" Pod Security Standard) ----
     Applied to every container in this chart — see docs/deploy-architecture.md
     for the couple of upstream images that needed real config changes (not
     just a securityContext block) to actually run non-root: ui's nginx
     (moved off port 80) and ollama (moved its model dir off /root).

     amp.podSecurityContext: pod-level (spec.securityContext). Pass "." for
     the common case, or a dict with "fsGroup" for pods that own a PVC (e.g.
     typesense, ollama) so the volume is group-writable by the container's
     non-root UID regardless of the storage backend's default ownership.
     amp.containerSecurityContext: container-level, optionally pass a dict
     with "runAsUser" for images that need a specific non-root UID (e.g.
     nginx's default "nginx" user is 101). */}}
{{- define "amp.podSecurityContext" -}}
runAsNonRoot: true
seccompProfile:
  type: RuntimeDefault
{{- if and . .fsGroup }}
fsGroup: {{ .fsGroup }}
{{- end }}
{{- end -}}

{{- define "amp.containerSecurityContext" -}}
allowPrivilegeEscalation: false
capabilities:
  drop: ["ALL"]
runAsNonRoot: true
{{- if and . .runAsUser }}
runAsUser: {{ .runAsUser }}
{{- end }}
{{- end -}}

{{/* amp.chownInitSecurityContext: for the "fix-permissions" pattern used by
     PVC-owning pods (typesense, ollama). fsGroup ownership on volume mount
     isn't applied for every storage backend (notably hostPath-backed PVs,
     e.g. Rancher's local-path-provisioner used by kind/Docker Desktop) —
     a short-lived busybox initContainer that chowns the mount to the same
     UID the main container runs as is the portable fix regardless of the
     storage class/CSI driver in play (this is the same pattern Bitnami's
     charts use for postgresql/redis/etc). Deliberately overrides the pod's
     runAsNonRoot: true (only this initContainer needs root, only for
     CHOWN, only for the seconds it takes to exit). */}}
{{- define "amp.chownInitSecurityContext" -}}
allowPrivilegeEscalation: false
capabilities:
  drop: ["ALL"]
  add: ["CHOWN"]
runAsNonRoot: false
runAsUser: 0
{{- end -}}

{{/* amp.relayHarnessRoutes: the remote control relay's harness leg (epic
     165), only with relay.enabled. It goes to amp-relay, its own service
     (#2387): amp-api serves no relay route, so with amp-relay scaled to 0
     Envoy has no upstream and nobody can reach a harness. Like /mcp,
     ext_authz is off because amp-relay checks the bearer (an OAuth token,
     then the rct_ connect token) itself. Only the command stream is
     long-lived: timeout 0s turns off the per-route response timeout,
     max_stream_duration cuts it at the session's 12-hour lifetime (the
     harness reconnects on its own if it is still valid) and idle_timeout
     cuts a dead one (keepalives every 20s). Every other /relay/ call is a
     short request with an ordinary timeout (#2399). */}}
{{- define "amp.relayHarnessRoutes" -}}
{{- if .Values.relay.enabled }}
# ---- Remote control relay, harness leg (amp-relay): bearer auth in the relay, not ext_authz ----
- match: { safe_regex: { regex: "^/relay/v1/sessions/[^/]+/commands$" } }
  route:
    cluster: amp_relay
    timeout: 0s
    idle_timeout: {{ .Values.relay.streamIdleTimeout | default "120s" }}
    max_stream_duration:
      max_stream_duration: {{ .Values.relay.maxStreamDuration | default "43200s" }}
  typed_per_filter_config:
    envoy.filters.http.ext_authz:
      "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
      disabled: true
- match: { prefix: "/relay/" }
  route:
    cluster: amp_relay
    timeout: {{ .Values.relay.requestTimeout | default "30s" }}
  typed_per_filter_config:
    envoy.filters.http.ext_authz:
      "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
      disabled: true
{{- end }}
{{- end -}}

{{/* amp.harnessApiRoutes: amp-api's harness API, /harness/v1/ (#6251,
     protocol.md 8.4, 8.5.3): a harness publishes its identity and reads and
     answers device requests. It goes to amp-api's MCP listener (amp_api_mcp,
     no prefix rewrite), where /harness/v1/ sits behind the same verifier as
     /mcp. The harness authenticates with a bearer token (an MCP-audience
     OAuth token or an aat_ agent token), never a browser cookie, so
     oauth2-proxy could only redirect it to sign in: ext_authz is off, as for
     /mcp, and amp-api checks the bearer itself. Short requests (bodies up to
     8 KiB), 30s timeout. Behind remoteControl.harnessRoutes.enabled because
     ArgoCD applies the chart at merge but the images only at the next tag
     bump (protocol.md 13.1 step 4): with it off, /harness/ falls through to
     the web app and the harness treats that as "not available". */}}
{{- define "amp.harnessApiRoutes" -}}
{{- if .Values.remoteControl.harnessRoutes.enabled }}
# ---- Harness API (amp-api MCP listener): bearer auth in amp-api, not ext_authz ----
- match: { prefix: "/harness/" }
  route:
    cluster: amp_api_mcp
    timeout: {{ .Values.remoteControl.harnessRoutes.timeout | default "30s" }}
  typed_per_filter_config:
    envoy.filters.http.ext_authz:
      "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
      disabled: true
{{- end }}
{{- end -}}

{{/* amp.inboundHookRoutes: amp-api's inbound webhooks (/api/hooks/, the
     GitHub merge webhook, AMP #2479). The sender (GitHub) has no AMP
     session, so ext_authz is off for this prefix only; amp-api
     authenticates each delivery by its HMAC signature against the
     project's secret, and limits body size and request rate itself.
     Matched before the /api prefix, which stays behind the session.
     envoy.inboundHooks.enabled=false leaves the prefix behind the session
     too (deliveries then fail at sign-in). Nothing in front of Envoy is
     configured here: whatever ingress, CDN or firewall a deployment puts
     there only has to pass /api/hooks/ through. */}}
{{- define "amp.inboundHookRoutes" -}}
{{- if .Values.envoy.inboundHooks.enabled }}
# ---- Inbound webhooks: HMAC-signed by the sender and checked by amp-api, not ext_authz ----
- match: { prefix: "/api/hooks/" }
  route:
    cluster: amp_api_rest
    timeout: {{ .Values.envoy.inboundHooks.timeout | default "15s" }}
  typed_per_filter_config:
    envoy.filters.http.ext_authz:
      "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
      disabled: true
{{- end }}
{{- end -}}

{{/* amp.receiptUploadRoutes: verification receipt evidence uploads (#126),
     and artifact file uploads (#4937) further down.
     The one-time token in the path is the credential, checked by amp-api,
     so ext_authz is off for this prefix only. Uploads are up to
     ampApi.receipts.maxBytes (200 MiB), so the route timeout is long and a
     stalled upload is cut off by idle_timeout instead. Every other receipts route (GET /api/receipts/<key>) stays
     behind the session under the /api prefix. */}}
{{- define "amp.receiptUploadRoutes" -}}
# ---- Receipt evidence uploads: one-time token checked by amp-api, not ext_authz ----
- match: { prefix: "/api/receipt-uploads/" }
  route:
    cluster: amp_api_rest
    timeout: {{ .Values.ampApi.receipts.uploadTimeout | default "3600s" }}
    idle_timeout: {{ .Values.ampApi.receipts.uploadIdleTimeout | default "120s" }}
  typed_per_filter_config:
    envoy.filters.http.ext_authz:
      "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
      disabled: true
# ---- Artifact file uploads (#4937, #6301): the one-time token in the path is
# the credential, checked by amp-api (single-use, hashed, 15 min), so
# ext_authz is off for this prefix only. Uploads are capped at 10 MB
# (domain.MaxArtifactBytes). amp-api's session middleware already exempts
# this prefix (authExceptHealth); without this route the PUT fell through to
# the /api prefix and got a 302 to Dex. ----
- match: { prefix: "/api/artifact-uploads/" }
  route:
    cluster: amp_api_rest
    timeout: 120s
  typed_per_filter_config:
    envoy.filters.http.ext_authz:
      "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
      disabled: true
{{- end -}}

{{/* amp.relayBrowserRoutes: the relay's browser leg, /api/sessions, goes to
     amp-relay behind the cookie session (ext_authz stays on). Its
     per-session SSE stream is long-lived like the harness's command stream
     (no response timeout, the same lifetime cap and idle timeout); the rest
     are short requests. Matched before the /api prefix (amp-api). */}}
{{- define "amp.relayBrowserRoutes" -}}
{{- if .Values.relay.enabled }}
# ---- Remote control relay, browser leg (amp-relay) ----
- match: { safe_regex: { regex: "^/api/sessions/[^/]+/events$" } }
  route:
    cluster: amp_relay
    timeout: 0s
    idle_timeout: {{ .Values.relay.streamIdleTimeout | default "120s" }}
    max_stream_duration:
      max_stream_duration: {{ .Values.relay.maxStreamDuration | default "43200s" }}
- match: { path: "/api/sessions" }
  route: { cluster: amp_relay, timeout: {{ .Values.relay.requestTimeout | default "30s" }} }
- match: { prefix: "/api/sessions/" }
  route: { cluster: amp_relay, timeout: {{ .Values.relay.requestTimeout | default "30s" }} }
{{- end }}
{{- end -}}

{{/* amp.relayCluster: Envoy's upstream for amp-relay, only with
     relay.enabled. */}}
{{- define "amp.relayCluster" -}}
{{- if .Values.relay.enabled }}
- name: amp_relay
  type: STRICT_DNS
  lb_policy: ROUND_ROBIN
  load_assignment:
    cluster_name: amp_relay
    endpoints:
      - lb_endpoints:
          - endpoint: { address: { socket_address: { address: amp-relay.{{ .Values.global.namespace }}.svc.cluster.local, port_value: 3002 } } }
{{- end }}
{{- end -}}

{{/* amp.valkeySecret / amp.valkeySecretKey: the Secret and key holding the
     Valkey "default" user's password. Follows valkey.auth.usersExistingSecret
     (what the valkey subchart itself reads), so Valkey and every client
     (amp-api, amp-asynqmon, oauth2-proxy's redis session store) always read
     the same Secret. The chart renders amp-valkey-users only while it is the
     name used (templates/secrets.yaml); production names a hand-made Secret
     instead (AMP #6381). */}}
{{- define "amp.valkeySecret" -}}
{{- .Values.valkey.auth.usersExistingSecret | default "amp-valkey-users" -}}
{{- end -}}

{{- define "amp.valkeySecretKey" -}}
{{- ((.Values.valkey.auth.aclUsers | default dict).default | default dict).passwordKey | default "default" -}}
{{- end -}}

{{/* amp.bootstrapAdminSecret: the Secret the seed-admin Job reads the first
     admin's password from (bootstrapAdmin.existingSecret, else the chart's
     amp-bootstrap-admin), AMP #6381. */}}
{{- define "amp.bootstrapAdminSecret" -}}
{{- .Values.bootstrapAdmin.existingSecret | default "amp-bootstrap-admin" -}}
{{- end -}}

{{/* amp-relay's database role Secret (basic-auth: username, password), #2392. */}}
{{- define "amp.relayDbSecret" -}}
{{- .Values.relay.database.existingSecret | default "amp-relay-db" -}}
{{- end -}}

{{/* amp-relay's cluster token Secret, #2392. */}}
{{- define "amp.relayTokenSecret" -}}
{{- .Values.relay.clusterToken.existingSecret | default "amp-relay-cluster-token" -}}
{{- end -}}

{{/* amp.receiptStore: where receipt evidence lives (#126, #144): "seaweedfs"
     (the bundled store, seaweedfs.enabled), "s3" (ampApi.receipts.s3.endpoint)
     or "local" (the amp-receipts PVC, the default). Both S3 settings at
     once is refused: one store at a time. */}}
{{- define "amp.receiptStore" -}}
{{- $ext := .Values.ampApi.receipts.s3 | default dict -}}
{{- if and .Values.seaweedfs.enabled $ext.endpoint -}}
{{- fail "seaweedfs.enabled and ampApi.receipts.s3.endpoint are both set: receipt evidence goes to one store; unset one" -}}
{{- end -}}
{{- if .Values.seaweedfs.enabled -}}
seaweedfs
{{- else if $ext.endpoint -}}
s3
{{- else -}}
local
{{- end -}}
{{- end -}}

{{/* amp.seaweedfsSecret: the Secret with the bundled SeaweedFS's key pair. */}}
{{- define "amp.seaweedfsSecret" -}}
{{- .Values.seaweedfs.existingSecret | default "amp-seaweedfs-s3" -}}
{{- end -}}

{{- define "amp.navigationPreloadRoutes" -}}
# ---- Service-worker navigation preloads of the sign-in paths: dropped ----
# A service worker with navigation preload on (the UI's had it until the fix
# for the sign-in loop) makes Chrome send every navigation in its scope twice:
# the preload, then, for a path the worker doesn't answer, the real request.
# On /oauth2 and /dex that ran each sign-in step twice; two /oauth2/callback
# requests redeemed one code and the sign-in ended on a 500. The worker never
# uses these preloads, so answer them here and only the real request reaches
# oauth2-proxy and Dex, whatever worker an open tab still runs.
- match:
    prefix: "/oauth2"
    headers: [{ name: "service-worker-navigation-preload", present_match: true }]
  direct_response: { status: 204 }
  typed_per_filter_config:
    envoy.filters.http.ext_authz:
      "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
      disabled: true
- match:
    prefix: "/dex"
    headers: [{ name: "service-worker-navigation-preload", present_match: true }]
  direct_response: { status: 204 }
  typed_per_filter_config:
    envoy.filters.http.ext_authz:
      "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
      disabled: true
{{- end }}

{{- define "amp.serviceWorkerRoutes" -}}
# ---- The service worker's own files: public ----
# Behind ext_authz, a signed-out browser's update check for /sw.js was
# redirected to sign-in, which set a new CSRF cookie over the one of a
# sign-in in progress, and a tab could never pick up a fixed worker until it
# had signed in. They are build output with nothing private in them: the
# precache list names files /assets/ already serves to anyone, and
# offline-shell.html is the index.html "/" serves signed out.
- match: { path: "/sw.js" }
  route: { cluster: ui }
  typed_per_filter_config:
    envoy.filters.http.ext_authz:
      "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
      disabled: true
- match: { prefix: "/workbox-" }
  route: { cluster: ui }
  typed_per_filter_config:
    envoy.filters.http.ext_authz:
      "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
      disabled: true
- match: { path: "/offline-shell.html" }
  route: { cluster: ui }
  typed_per_filter_config:
    envoy.filters.http.ext_authz:
      "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
      disabled: true
{{- end }}
