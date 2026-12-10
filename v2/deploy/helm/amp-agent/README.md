# amp-agent chart

Runs one always-online AMP agent container (`ghcr.io/jacobsims214/amp/agent`, `amp-harness serve`)
per Helm release. Install one release per agent (per AMP project and agent token). AMP #6391; pod requirements are in
KB `how-to/agent-container-on-kubernetes-requirements.md`.

## What it renders

- **StatefulSet, `replicas: 1`.** The old pod is gone before the new one starts, so two pods never share
  `/data/state` or the agent token. No Service is rendered, because the pod only makes outbound connections.
- **volumeClaimTemplates** on `nfs-storage`:
  - `state` is mounted at `/data/state`. It holds the harness key, the remote session and the approved browsers.
  - `workspace` is mounted at `/workspace` with no `subPath`. The agent works in `/workspace/<persistence.workspace.dir>`
    (default `repo`, `AMP_WORKSPACE`). The entrypoint creates that directory as uid 1000 and clones into it, so git's
    ownership check passes, and the clone target starts empty (no `lost+found`). A `subPath` directory is created by
    the kubelet as root, and git then refuses every command in it with "detected dubious ownership" (AMP #6399).
- **emptyDirs** for `/data/config`, `/home/agent` and `/tmp`.
- **securityContext:**
  - uid/gid 1000, `fsGroup` 1000, non-root.
  - Drops ALL capabilities and blocks privilege escalation.
  - RuntimeDefault seccomp.
  - No service account token, and the pod never shares its PID namespace. This meets PSA `restricted`.
- **Secret handling:**
  - The hand-made Secret `secret.name` is mounted read-only at `secret.mountPath`, mode 0440.
  - The container gets only `AMP_AGENT_TOKEN_FILE` and `GIT_TOKEN_FILE` (paths).
  - No secret is ever an env value, a `secretKeyRef` or an `envFrom` secret. The templates refuse `valueFrom` and
    secret-looking names in `extraEnv`.
- **ConfigMap `<fullname>-harness`** with:
  - `AMP_HARNESS_MODEL=<provider.id>/<provider.model>` (inherit mode: every role that `provider.roles` doesn't name uses it).
  - `AMP_HARNESS_CONFIG_TOML` with `[providers.<id>]`. It uses `api = "openai-completions"` and
    `auth = "command"` running `cat <mounted gateway-key>`, so the key is never in any environment.
  - The model tables, and a `[roles.<role>]` table per `provider.roles` entry (that role's model, optionally its
    thinking level). There are no `[models]` or `[server]` tables, and `AMP_HARNESS_PROFILE` is unset. The AvWare
    releases run the manager on `amp-manager` and every specialist on `amp-worker` (AMP-tuned LoRAs behind
    avware-general's routing policy).
- **Readiness `exec`** runs `amp-harness serve --health` (initial delay 60 s). There is **no liveness probe**.
- **`terminationGracePeriodSeconds` 35**, with `AMP_HARNESS_STOP_TIMEOUT` 25.

## Install

```sh
kubectl create namespace amp-agents
kubectl -n amp-agents create secret generic amp-agent-amp-v2 \
  --from-file=agent-token=./agent-token \
  --from-file=git-token=./git-token \
  --from-file=gateway-key=./gateway-key
helm template amp-v2 v2/deploy/helm/amp-agent -n amp-agents -f v2/deploy/helm/amp-agent/values-example.yaml
```

The secret files are the `aat_` token from AMP › Settings › Remote control › Agent tokens, a GitHub token, and the
raw Avware AI Gateway key. Don't put them in git.

After the pod is ready (`linked`), open AMP › Sessions and approve the browser (KB doc, section 10).

## Not verified without a cluster

- Whether uid 1000 can create `/workspace/repo` on the NFS volume root. nfs-subdir volumes are 0777, and `fsGroup`
  isn't applied to NFS. (On a block volume `fsGroup` makes the root group-writable for gid 1000.)
- Whether `readOnlyRootFilesystem: true` works with the agent image. It is off by default.

Check both on the first homelab deploy.
