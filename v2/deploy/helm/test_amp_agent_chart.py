#!/usr/bin/env python3
"""Helm template tests: the amp-agent chart keeps its security shape (AMP #6392).

The chart (v2/deploy/helm/amp-agent, AMP #6391) runs one always-online agent.
Its agent runs arbitrary tool calls inside the pod, so anything in the
container's environment (tini's /proc/1/environ) is readable by the agent.
This test pins down, for the default example values and a few variants:

- One StatefulSet with replicas 1 (the daemon's state lock is in-process only).
- Pod runs as uid/gid 1000 with fsGroup 1000; the container drops ALL
  capabilities and forbids privilege escalation.
- No env entry is sourced from a Secret (valueFrom / secretKeyRef, envFrom
  secretRef), and no env value or ConfigMap value looks like a secret literal.
- Every *_FILE variable points inside the read-only Secret mount, and that
  mount is backed by the named Secret.
- A readiness probe is set and no liveness probe.
- The workspace PVC is mounted with no subPath, and AMP_WORKSPACE is a
  subdirectory of its mountPath (so the entrypoint, uid 1000, creates the
  checkout dir and git's ownership check passes; AMP #6399).
- The harness ConfigMap sets AMP_HARNESS_MODEL, and its TOML parses and has no
  [models], [roles.*] or [server] table.
- The render guards refuse secrets in extraEnv.
- docker.enabled (AMP #6448): containers are exactly [agent]; initContainers are none, or exactly
  [dockerd] with docker on, as a native sidecar (restartPolicy Always, so it starts before and stops
  after the agent; AMP #6466) gated by a startupProbe running `docker -H <socket> version`. The
  hardening above is asserted on the `agent` container by name, and only dockerd is privileged. dockerd gets
  no Secret/state/home mount and no envFrom, listens only on the unix socket in the shared emptyDir
  (no TCP host, TLS certdir empty), keeps --exec-root=/run/dockerd and seccomp Unconfined, and
  mounts the workspace at the agent's path; the agent gets DOCKER_HOST=unix:///run/docker/docker.sock.
- mcpServers / playwright.enabled (AMP #6450): the TOML may hold [providers] and [mcp.*] only
  (still no [roles]/[models]/[server]); playwright renders the documented [mcp.playwright]; the
  ConfigMap and envFrom render when the provider is on or any MCP server exists (provider off +
  playwright included), and AMP_HARNESS_MODEL only with the provider. Unknown keys, bad or reserved
  names, a double playwright definition and secret-looking env/headers fail the render.
- A provider.model change alone changes the pod's harness-config checksum.
- For the deployed values (amp-v2, avware-website, content-pipeline, turnstone), the model every role runs
  on has a thinking_map sending only a reasoning_effort the Avware gateway
  accepts (none, low, high, xhigh), and medium (inherit mode's default level)
  sends "high" (AMP #6408: the gateway 400s on "medium").

`--self-test` copies the chart, moves the agent token into env via
secretKeyRef in the copy's template, and asserts the checks above catch it
(so the test cannot silently pass a secret-in-env regression).

Usage (needs helm and PyYAML; Python 3.11+ for tomllib):

    python3 v2/deploy/helm/test_amp_agent_chart.py [--self-test]
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile

import yaml

try:
    import tomllib
except ImportError:  # Python < 3.11
    tomllib = None

HERE = os.path.dirname(os.path.abspath(__file__))
CHART = os.path.join(HERE, "amp-agent")
EXAMPLE_VALUES = os.path.join(CHART, "values-example.yaml")
SECRET_MOUNT = "/run/secrets/amp-agent"
SECRET_NAME = "amp-agent-amp-v2"

# Values that look like credentials: AMP agent tokens, OpenAI/Anthropic/OpenRouter
# keys, GitHub tokens, Slack tokens, AWS keys, PEM blocks, JWTs.
SECRET_LITERAL = re.compile(
    r"(aat_[A-Za-z0-9]|sk-[A-Za-z0-9_-]{8,}|sk-ant-|sk-or-|gh[pousr]_[A-Za-z0-9]{10,}|github_pat_"
    r"|xox[abposr]-|AKIA[0-9A-Z]{16}|-----BEGIN [A-Z ]*PRIVATE KEY|eyJ[A-Za-z0-9_-]{10,}\.eyJ)"
)
DOCKER_SOCK_URL = "unix:///run/docker/docker.sock"
# The [mcp.<name>] keys the harness accepts (RawServer in v2/harness/crates/amp-core/src/mcp_config.rs).
MCP_KEYS = {
    "type", "command", "args", "env", "secret_env", "env_file", "cwd", "env_inherit", "url", "headers",
    "secret_headers", "bearer_env", "auth", "oauth", "ca_file", "protocol", "socket", "fallback_sse",
    "enabled", "roles", "startup", "startup_timeout_secs", "call_timeout_secs", "max_output_tokens",
    "instructions", "scope",
}
SECRET_NAME_RE = re.compile(r"(?i)(_KEY|_TOKEN|_SECRET|_PASSWORD|_PASS)$")

failures = []


def check(cond, msg):
    if not cond:
        failures.append(msg)
        print("FAIL:", msg)


def _helm(args, chart, values):
    with tempfile.NamedTemporaryFile("w", suffix=".yaml") as vf:
        yaml.safe_dump(values or {}, vf)
        vf.flush()
        return subprocess.run(
            ["helm", "template", "agent", chart, "-n", "amp-agents", "-f", EXAMPLE_VALUES, "-f", vf.name, *args],
            capture_output=True, text=True,
        )


def render(*args, chart=CHART, values=None):
    p = _helm(args, chart, values)
    if p.returncode != 0:
        raise RuntimeError(f"helm template {' '.join(args)} values={values} failed: {p.stderr}")
    return [d for d in yaml.safe_load_all(p.stdout) if d]


def render_error(*args, values=None):
    p = _helm(args, CHART, values)
    return None if p.returncode == 0 else p.stderr


def of_kind(docs, kind):
    return [d for d in docs if d.get("kind") == kind]


def invariant_failures(docs, provider=True, docker=False, mcp=False):
    """Every invariant violated by a render, as messages (empty: all hold)."""
    errs = []

    def need(cond, msg):
        if not cond:
            errs.append(msg)

    sts_list = of_kind(docs, "StatefulSet")
    need(len(sts_list) == 1, f"want exactly 1 StatefulSet, got {len(sts_list)}")
    need(not of_kind(docs, "Deployment"), "chart renders a Deployment; the agent must be a StatefulSet")
    need(not of_kind(docs, "Secret"), "chart renders a Secret; secrets must be hand-made")
    if not sts_list:
        return errs
    sts = sts_list[0]
    spec = sts["spec"]
    need(spec.get("replicas") == 1, f"StatefulSet replicas is {spec.get('replicas')}, want 1")

    pod = spec["template"]["spec"]
    psc = pod.get("securityContext") or {}
    need(psc.get("runAsUser") == 1000, f"pod runAsUser is {psc.get('runAsUser')}, want 1000")
    need(psc.get("runAsGroup") == 1000, f"pod runAsGroup is {psc.get('runAsGroup')}, want 1000")
    need(psc.get("fsGroup") == 1000, f"pod fsGroup is {psc.get('fsGroup')}, want 1000")
    need(psc.get("runAsNonRoot") is True, "pod runAsNonRoot is not true")
    need(pod.get("automountServiceAccountToken") is False, "automountServiceAccountToken is not false")
    need(not pod.get("shareProcessNamespace"), "shareProcessNamespace is on")

    containers = pod.get("containers") or []
    by_name = {c["name"]: c for c in containers}
    need([c["name"] for c in containers] == ["agent"],
         f"containers are {[c['name'] for c in containers]}, want exactly ['agent']")
    # dockerd is a native sidecar (AMP #6466); no other init container (it would need the same review).
    inits = pod.get("initContainers") or []
    init_by_name = {c["name"]: c for c in inits}
    want_inits = ["dockerd"] if docker else []
    need([c["name"] for c in inits] == want_inits,
         f"initContainers are {[c['name'] for c in inits]}, want exactly {want_inits}")
    need(not pod.get("ephemeralContainers"), "ephemeralContainers rendered")
    vols = {v["name"]: v for v in pod.get("volumes") or []}
    secret_vols = {n for n, v in vols.items() if "secret" in v or "projected" in v}

    # Only the dockerd sidecar may be privileged (or escalate, or run as root); every other container is hardened.
    for c in containers + [i for i in inits if i["name"] != "dockerd"]:
        csc = c.get("securityContext") or {}
        need(not csc.get("privileged"), f"{c['name']}: privileged (only dockerd may be)")

    # The per-container hardening below applies to the agent container, selected by name.
    for c in [by_name[n] for n in ("agent",) if n in by_name]:
        name = c["name"]
        csc = c.get("securityContext") or {}
        drop = ((csc.get("capabilities") or {}).get("drop")) or []
        need("ALL" in drop, f"{name}: capabilities.drop is {drop}, want ALL")
        need(not (csc.get("capabilities") or {}).get("add"), f"{name}: adds capabilities")
        need(csc.get("allowPrivilegeEscalation") is False, f"{name}: allowPrivilegeEscalation is not false")
        need(not csc.get("privileged"), f"{name}: privileged")
        need("command" not in c, f"{name}: sets command (bypasses the image's tini + entrypoint)")

        # No secret in the environment.
        env = c.get("env") or []
        for e in env:
            if "valueFrom" in e:
                vf = e["valueFrom"]
                need("secretKeyRef" not in vf, f"{name}: env {e['name']} is sourced from a Secret (secretKeyRef)")
                need(False, f"{name}: env {e['name']} uses valueFrom ({sorted(vf)}); only literal values allowed")
            val = str(e.get("value", ""))
            need(not SECRET_LITERAL.search(val), f"{name}: env {e['name']} holds a secret-looking literal")
            need(not (SECRET_NAME_RE.search(e["name"]) and not e["name"].endswith("_FILE")),
                 f"{name}: env {e['name']} is named like a secret")
        for ef in c.get("envFrom") or []:
            need("secretRef" not in ef, f"{name}: envFrom secretRef {(ef.get('secretRef') or {}).get('name')}")

        # *_FILE vars point inside the Secret mount, which is read-only and backed by the Secret.
        mounts = {m["mountPath"]: m for m in c.get("volumeMounts") or []}
        sm = mounts.get(SECRET_MOUNT)
        need(sm is not None, f"{name}: no volumeMount at {SECRET_MOUNT}")
        if sm:
            need(sm.get("readOnly") is True, f"{name}: Secret mount is not readOnly")
            sv = vols.get(sm["name"]) or {}
            need((sv.get("secret") or {}).get("secretName") == SECRET_NAME,
                 f"{name}: {SECRET_MOUNT} is not backed by Secret {SECRET_NAME}: {sv}")
            mode = (sv.get("secret") or {}).get("defaultMode")
            need(mode is not None and mode & 0o007 == 0, f"{name}: Secret defaultMode {mode} is world-readable")
        names = [e["name"] for e in env]
        dups = sorted({n for n in names if names.count(n) > 1})
        need(not dups, f"{name}: duplicate env names {dups}")
        file_vars = [(e["name"], e.get("value", "")) for e in env if e["name"].endswith("_FILE")]
        need("AMP_AGENT_TOKEN_FILE" in dict(file_vars), f"{name}: AMP_AGENT_TOKEN_FILE not set")
        for var, path in file_vars:
            need(str(path).startswith(SECRET_MOUNT + "/"), f"{name}: {var}={path} is outside {SECRET_MOUNT}")

        # Probes.
        rp = c.get("readinessProbe")
        need(rp is not None, f"{name}: no readinessProbe")
        if rp:
            need((rp.get("exec") or {}).get("command") == ["amp-harness", "serve", "--health"],
                 f"{name}: readinessProbe is not `amp-harness serve --health`: {rp}")
        need("livenessProbe" not in c, f"{name}: livenessProbe set (restarts don't fix an AMP outage)")

        # Workspace PVC: no subPath (the kubelet would create it as root and git refuses a
        # checkout it doesn't own), and AMP_WORKSPACE is a subdirectory of the mount, which the
        # entrypoint creates as uid 1000.
        ws_mounts = [m for m in c.get("volumeMounts") or [] if m["name"] == "workspace"]
        need(len(ws_mounts) == 1, f"{name}: want 1 mount of the workspace PVC, got {ws_mounts}")
        for ws in ws_mounts:
            need("subPath" not in ws and "subPathExpr" not in ws,
                 f"{name}: workspace PVC mounted with a subPath (kubelet-made, root-owned: git refuses it): {ws}")
            root = ws["mountPath"].rstrip("/")
            wsenv = str(dict((e["name"], e.get("value")) for e in env).get("AMP_WORKSPACE") or "")
            rel = wsenv[len(root) + 1:] if wsenv.startswith(root + "/") else ""
            need(bool(rel) and all(p not in ("", ".", "..") for p in rel.split("/")),
                 f"{name}: AMP_WORKSPACE={wsenv!r} is not a subdirectory of the workspace mount {root}")

    # Docker sidecar (AMP #6448).
    agent_c = by_name.get("agent") or {}
    agent_env = {e["name"]: e.get("value") for e in agent_c.get("env") or []}
    agent_mounts = {m["name"]: m for m in agent_c.get("volumeMounts") or []}
    if not docker:
        need("DOCKER_HOST" not in agent_env, "docker.enabled=false still sets DOCKER_HOST on the agent")
        need("docker-sock" not in vols and "docker-data" not in vols,
             f"docker.enabled=false still renders docker volumes: {sorted(vols)}")
    else:
        need(agent_env.get("DOCKER_HOST") == DOCKER_SOCK_URL,
             f"agent DOCKER_HOST is {agent_env.get('DOCKER_HOST')!r}, want {DOCKER_SOCK_URL}")
        need((agent_mounts.get("docker-sock") or {}).get("mountPath") == "/run/docker",
             f"agent does not mount the docker-sock volume at /run/docker: {agent_mounts.get('docker-sock')}")
        need("emptyDir" in (vols.get("docker-sock") or {}), f"docker-sock volume is not an emptyDir: {vols.get('docker-sock')}")
        d = init_by_name.get("dockerd")
        if d:
            # Native sidecar: starts before the agent, stops after it (AMP #6466).
            need(d.get("restartPolicy") == "Always",
                 f"dockerd: restartPolicy is {d.get('restartPolicy')!r}, want Always (a native sidecar)")
            sp = d.get("startupProbe") or {}
            need((sp.get("exec") or {}).get("command") == ["docker", "-H", DOCKER_SOCK_URL, "version"],
                 f"dockerd: startupProbe is not `docker -H {DOCKER_SOCK_URL} version` (the agent would start before the daemon answers): {sp}")
            need(int(sp.get("periodSeconds") or 10) * int(sp.get("failureThreshold") or 3) >= 30,
                 f"dockerd: startupProbe allows under 30s for the daemon to start: {sp}")
            dsc = d.get("securityContext") or {}
            need(dsc.get("privileged") is True, "dockerd: not privileged (dind needs it)")
            need((dsc.get("seccompProfile") or {}).get("type") == "Unconfined",
                 f"dockerd: seccompProfile is {dsc.get('seccompProfile')}, want Unconfined")
            need("command" not in d, "dockerd: sets command (args must start with `dockerd` instead)")
            args = [str(a) for a in d.get("args") or []]
            need(bool(args) and args[0] == "dockerd",
                 f"dockerd: args do not start with `dockerd` (the image entrypoint would add a TCP listener): {args}")
            hosts = [a.split("=", 1)[1] for a in args if a.startswith("--host=")]
            hosts += [args[i + 1] for i, a in enumerate(args[:-1]) if a in ("-H", "--host")]
            need(hosts == [DOCKER_SOCK_URL], f"dockerd: hosts are {hosts}, want only {DOCKER_SOCK_URL}")
            need(not any("tcp://" in a for a in args), f"dockerd: a TCP listener in args: {args}")
            need("--exec-root=/run/dockerd" in args,
                 f"dockerd: --exec-root=/run/dockerd missing (default /var/run/docker is the shared socket dir): {args}")
            denv = {e["name"]: e for e in d.get("env") or []}
            need("DOCKER_TLS_CERTDIR" in denv and denv["DOCKER_TLS_CERTDIR"].get("value") == "",
                 "dockerd: DOCKER_TLS_CERTDIR is not set empty (the image would start a TLS listener)")
            for e in denv.values():
                need("valueFrom" not in e, f"dockerd: env {e['name']} uses valueFrom")
                need(not SECRET_LITERAL.search(str(e.get("value", ""))), f"dockerd: env {e['name']} holds a secret-looking literal")
            need(not d.get("envFrom"), f"dockerd: envFrom {d.get('envFrom')} (it gets no harness config or secrets)")
            dmounts = d.get("volumeMounts") or []
            for m in dmounts:
                need(m["name"] not in secret_vols, f"dockerd: mounts Secret volume {m['name']} at {m['mountPath']}")
                need(not m["mountPath"].startswith(SECRET_MOUNT), f"dockerd: mounts something at the Secret path {m['mountPath']}")
                need(m["name"] not in ("state", "home", "config"), f"dockerd: mounts the agent's {m['name']} volume")
            dm = {m["name"]: m for m in dmounts}
            need((dm.get("docker-sock") or {}).get("mountPath") == "/run/docker",
                 f"dockerd: docker-sock not mounted at /run/docker: {dm.get('docker-sock')}")
            need((dm.get("workspace") or {}).get("mountPath") == (agent_mounts.get("workspace") or {}).get("mountPath"),
                 "dockerd: workspace is not mounted at the agent's workspace path (compose bind mounts would not resolve)")
            need("subPath" not in (dm.get("workspace") or {}), "dockerd: workspace mounted with a subPath")

    vct = {t["metadata"]["name"] for t in spec.get("volumeClaimTemplates") or []}
    need({"state", "workspace"} <= vct, f"volumeClaimTemplates are {sorted(vct)}, want state and workspace")

    # Harness ConfigMap: rendered (and loaded by the agent with envFrom) when the provider is on or
    # there is at least one MCP server (AMP #6450).
    cms = of_kind(docs, "ConfigMap")
    envfrom = [ef.get("configMapRef", {}).get("name") for c in containers for ef in c.get("envFrom") or []]
    if not provider and not mcp:
        need(not cms, "provider.enabled=false with no MCP servers still renders the harness ConfigMap")
        need(not envfrom, f"no harness ConfigMap, but envFrom references {envfrom}")
        return errs
    need(len(cms) == 1, f"want 1 ConfigMap, got {len(cms)}")
    for cm in cms:
        data = cm.get("data") or {}
        for k, v in data.items():
            need(not SECRET_LITERAL.search(str(v)), f"ConfigMap {k} holds a secret-looking literal")
        model = data.get("AMP_HARNESS_MODEL", "")
        if provider:
            need(bool(model) and "/" in model, f"AMP_HARNESS_MODEL is {model!r}, want <provider>/<model>")
        else:
            need("AMP_HARNESS_MODEL" not in data, f"provider.enabled=false still sets AMP_HARNESS_MODEL={model!r}")
        toml_text = data.get("AMP_HARNESS_CONFIG_TOML", "")
        need(bool(toml_text.strip()), "AMP_HARNESS_CONFIG_TOML missing")
        need(not re.search(r"(?m)^\s*\[\s*roles[.\]]", toml_text), "TOML has a [roles.*] table")
        need(not re.search(r"(?m)^\s*\[\s*(models|server)\s*\]", toml_text), "TOML has a [models] or [server] table")
        if tomllib is not None and toml_text:
            try:
                cfg = tomllib.loads(toml_text)
            except tomllib.TOMLDecodeError as e:
                need(False, f"AMP_HARNESS_CONFIG_TOML does not parse: {e}")
                cfg = {}
            want_top = ({"providers"} if provider else set()) | ({"mcp"} if mcp else set()) | \
                ({"roles"} if provider and "roles" in cfg else set())
            need(set(cfg) == want_top, f"TOML top-level tables are {sorted(cfg)}, want exactly {sorted(want_top)}")
            for sname, srv in (cfg.get("mcp") or {}).items():
                need(re.fullmatch(r"[a-z0-9][a-z0-9-]{0,31}", sname) is not None and sname not in ("amp", "harness"),
                     f"TOML [mcp.{sname}] has an invalid or reserved name")
                need(isinstance(srv, dict) and set(srv) <= MCP_KEYS,
                     f"TOML [mcp.{sname}] has keys outside the harness schema: {sorted(set(srv) - MCP_KEYS)}")
            if provider:
                pid, _, mname = model.partition("/")
                prov = (cfg.get("providers") or {}).get(pid) or {}
                need(mname in (prov.get("models") or {}), f"AMP_HARNESS_MODEL {model} not declared in the TOML")
                for rname, rspec in (cfg.get("roles") or {}).items():
                    rpid, _, rmodel = str((rspec or {}).get("model", "")).partition("/")
                    need(rpid == pid and rmodel in (prov.get("models") or {}),
                         f"[roles.{rname}] model {rspec.get('model')!r} is not a model of provider {pid}")
                need(prov.get("auth") == "command", f"provider auth is {prov.get('auth')!r}, want command")
                ac = prov.get("auth_command") or []
                need(len(ac) == 2 and ac[0] == "cat" and ac[1].startswith(SECRET_MOUNT + "/"),
                     f"auth_command {ac} does not read a file in {SECRET_MOUNT}")
        agent_envfrom = [ef.get("configMapRef", {}).get("name") for ef in agent_c.get("envFrom") or []]
        need(cm["metadata"]["name"] in agent_envfrom, f"ConfigMap {cm['metadata']['name']} not loaded into the agent with envFrom")
    return errs


def expect_ok(label, docs, **kw):
    for msg in invariant_failures(docs, **kw):
        check(False, f"[{label}] {msg}")


def test_example_render():
    expect_ok("example", render())


def test_variants():
    # Optional model keys still go to *_FILE paths in the mount.
    docs = render("--set", "secret.keys.openrouterKey=openrouter-key", "--set", "secret.keys.anthropicKey=anthropic-key")
    expect_ok("model keys", docs)
    env = {e["name"]: e.get("value") for e in of_kind(docs, "StatefulSet")[0]["spec"]["template"]["spec"]["containers"][0]["env"]}
    check(env.get("OPENROUTER_API_KEY_FILE") == f"{SECRET_MOUNT}/openrouter-key", "OPENROUTER_API_KEY_FILE not set from openrouterKey")
    check(env.get("ANTHROPIC_API_KEY_FILE") == f"{SECRET_MOUNT}/anthropic-key", "ANTHROPIC_API_KEY_FILE not set from anthropicKey")
    # Provider off: no ConfigMap, still no secret in env.
    expect_ok("provider off", render("--set", "provider.enabled=false", "--set", "secret.keys.openrouterKey=openrouter-key"),
              provider=False)
    # Custom workspace dir.
    docs = render("--set", "persistence.workspace.dir=checkout")
    expect_ok("workspace dir", docs)
    env = {e["name"]: e.get("value") for e in of_kind(docs, "StatefulSet")[0]["spec"]["template"]["spec"]["containers"][0]["env"]}
    check(env.get("AMP_WORKSPACE") == "/workspace/checkout", f"AMP_WORKSPACE is {env.get('AMP_WORKSPACE')!r}, want /workspace/checkout")
    # Benign extraEnv still allowed.
    expect_ok("extraEnv", render("--set", "extraEnv[0].name=RUST_LOG", "--set", "extraEnv[0].value=info"))


def harness_checksum(docs):
    return of_kind(docs, "StatefulSet")[0]["spec"]["template"]["metadata"]["annotations"].get("checksum/harness-config")


def model_change_rolls_pod(chart=CHART):
    """Two renders differing only in provider.model (both declared) must differ in the pod checksum (AMP #6400)."""
    alt = ("--set", "provider.models.avware-alt.context_window=131072")
    a = harness_checksum(render(*alt, chart=chart))
    b = harness_checksum(render(*alt, "--set", "provider.model=avware-alt", chart=chart))
    return a is not None and a != b


def test_checksum():
    check(model_change_rolls_pod(), "checksum/harness-config does not change when only provider.model changes")


# The reasoning_effort values the Avware gateway accepts for avware-general (checked live 2026-12-07:
# 200 for these; 400 for medium, minimal, max and off), and the harness's
# thinking levels (models.toml). AMP #6408: an unmapped level is sent under its own name, so
# medium (inherit mode's default for every role) went out as "medium" and every request 400'd.
GATEWAY_EFFORTS = {"none", "low", "high", "xhigh"}
THINKING_LEVELS = ("off", "minimal", "low", "medium", "high", "xhigh", "max")
DEPLOYED_VALUES = ("values-amp-v2.yaml", "values-avware-website.yaml", "values-content-pipeline.yaml", "values-turnstone.yaml")


def role_model_spec(docs):
    cm = of_kind(docs, "ConfigMap")[0]["data"]
    pid, _, mname = cm["AMP_HARNESS_MODEL"].partition("/")
    cfg = tomllib.loads(cm["AMP_HARNESS_CONFIG_TOML"])
    return cfg["providers"][pid]["models"][mname]


AMP_ROLES = {"manager": "amp-manager"}
AMP_WORKER_ROLES = ("worker-backend", "worker-frontend", "worker-docs", "designer", "reviewer",
                    "github-reviewer", "researcher", "github-researcher", "kb-curator", "media")


def test_role_models():
    """provider.roles -> [roles.<role>]: the deployed AvWare releases run the manager on
    amp-manager and every specialist on amp-worker; avware-general stays AMP_HARNESS_MODEL."""
    if tomllib is None:
        return
    for vf in DEPLOYED_VALUES:
        out = subprocess.run(
            ["helm", "template", "agent", CHART, "-n", "amp-agents", "-f", os.path.join(CHART, vf)],
            check=True, capture_output=True, text=True,
        ).stdout
        cm = of_kind([d for d in yaml.safe_load_all(out) if d], "ConfigMap")[0]["data"]
        cfg = tomllib.loads(cm["AMP_HARNESS_CONFIG_TOML"])
        check(cm["AMP_HARNESS_MODEL"] == "avware/avware-general",
              f"[{vf}] AMP_HARNESS_MODEL is {cm['AMP_HARNESS_MODEL']!r}, want avware/avware-general")
        want = {**{r: "avware/amp-manager" for r in AMP_ROLES},
                **{r: "avware/amp-worker" for r in AMP_WORKER_ROLES}}
        got = {r: v.get("model") for r, v in (cfg.get("roles") or {}).items()}
        check(got == want, f"[{vf}] roles are {got}, want {want}")
        models = cfg["providers"]["avware"]["models"]
        for m in ("amp-manager", "amp-worker"):
            tm = (models.get(m) or {}).get("thinking_map") or {}
            check(set(tm) == set(THINKING_LEVELS) and set(tm.values()) <= GATEWAY_EFFORTS,
                  f"[{vf}] {m} thinking_map {tm} must map every level to an accepted effort")
    # The values example has no roles: inherit mode only.
    out = render()   # the example values (render always layers them first)
    cm = of_kind(out, "ConfigMap")[0]["data"]
    check("[roles." not in cm["AMP_HARNESS_CONFIG_TOML"], "values-example.yaml renders [roles.*] without provider.roles")
    for args, want in [
        (("--set", "provider.roles.manager=nope"), 'provider.roles.manager model "nope" must be declared'),
        (("--set", "provider.roles.Manager=amp-manager"), "is not a role name"),
    ]:
        err = render_error(*args)
        check(err is not None and want in err, f"render with {' '.join(args)} should fail with {want!r}, got {err!r}")


def test_reasoning_effort():
    if tomllib is None:
        return
    for vf in ("values-example.yaml",) + DEPLOYED_VALUES:
        out = subprocess.run(
            ["helm", "template", "agent", CHART, "-n", "amp-agents", "-f", os.path.join(CHART, vf)],
            check=True, capture_output=True, text=True,
        ).stdout
        spec = role_model_spec([d for d in yaml.safe_load_all(out) if d])
        tm = spec.get("thinking_map") or {}
        check(set(tm) == set(THINKING_LEVELS), f"[{vf}] thinking_map levels are {sorted(tm)}, want all of {THINKING_LEVELS}")
        bad = {k: v for k, v in tm.items() if v not in GATEWAY_EFFORTS}
        check(not bad, f"[{vf}] thinking_map sends reasoning_effort the gateway rejects: {bad}")
        check(tm.get("medium") == "high", f"[{vf}] medium maps to {tm.get('medium')!r}, want 'high'")
    # A thinking_map value must be a string, and its keys snake_case.
    for args, want in [
        (("--set", "provider.models.avware-general.thinking_map.medium=1"), "value must be a string"),
        (("--set", "provider.models.avware-general.thinking_map.Medium=high"), "invalid provider table key"),
    ]:
        err = render_error(*args)
        check(err is not None and want in err, f"render with {' '.join(args)} should fail with {want!r}, got {err!r}")


def test_guards():
    cases = [
        (("--set", "extraEnv[0].name=FOO", "--set", "extraEnv[0].valueFrom.secretKeyRef.name=s",
          "--set", "extraEnv[0].valueFrom.secretKeyRef.key=k"), "uses valueFrom"),
        (("--set", "extraEnv[0].name=AMP_AGENT_TOKEN", "--set", "extraEnv[0].value=x"), "must not set AMP_AGENT_TOKEN"),
        (("--set", "extraEnv[0].name=GH_TOKEN", "--set", "extraEnv[0].value=x"), "must not set GH_TOKEN"),
        (("--set", "extraEnv[0].name=MY_API_KEY", "--set", "extraEnv[0].value=x"), "looks like a secret"),
        (("--set", "extraEnv[0].name=AMP_HARNESS_MODEL", "--set", "extraEnv[0].value=x"), "must not set AMP_HARNESS_MODEL"),
        (("--set", "extraEnv[0].name=AMP_HARNESS_TRUST_REPO", "--set", "extraEnv[0].value=1"),
         "must not set AMP_HARNESS_TRUST_REPO"),
        (("--set", "image.tag=latest"), "not latest"),
        (("--set", "secret.name="), "secret.name is required"),
        (("--set", "amp.url=http://amp.example"), "must be https"),
        (("--set", "persistence.workspace.dir=.."), "persistence.workspace.dir must be one path segment"),
        (("--set", "persistence.workspace.dir=a/b"), "persistence.workspace.dir must be one path segment"),
        (("--set", "persistence.workspace.dir="), "persistence.workspace.dir must be one path segment"),
        (("--set", "persistence.workspace.subPath=workspace"), "subPath was removed"),
    ]
    for args, want in cases:
        err = render_error(*args)
        check(err is not None and want in err, f"render with {' '.join(args)} should fail with {want!r}, got {err!r}")


def agent_container(docs):
    pod = of_kind(docs, "StatefulSet")[0]["spec"]["template"]["spec"]
    return next(c for c in pod["containers"] if c["name"] == "agent")


def harness_toml(docs):
    cm = of_kind(docs, "ConfigMap")[0]["data"]
    return tomllib.loads(cm["AMP_HARNESS_CONFIG_TOML"])


def test_docker():
    """docker.enabled adds exactly a privileged dockerd native sidecar (initContainers, restartPolicy
    Always, startupProbe); containers stay [agent] and the agent stays hardened (AMP #6448, #6466)."""
    expect_ok("docker off (default)", render())
    expect_ok("docker off (explicit)", render("--set", "docker.enabled=false"))
    docs = render("--set", "docker.enabled=true")
    expect_ok("docker on", docs, docker=True)
    agent = agent_container(docs)
    csc = agent.get("securityContext") or {}
    check(csc.get("runAsNonRoot") is True and csc.get("privileged") is False,
          f"[docker on] agent securityContext changed: {csc}")
    # The scheduler ignores emptyDir sizeLimit, so dockerd must request ephemeral-storage
    # or several docker pods can fill one node's disk (AMP #6467).
    pod = of_kind(docs, "StatefulSet")[0]["spec"]["template"]["spec"]
    dockerd = next((c for c in pod.get("initContainers") or [] if c["name"] == "dockerd"), {})
    eph = ((dockerd.get("resources") or {}).get("requests") or {}).get("ephemeral-storage")
    check(bool(eph), f"[docker on] dockerd requests no ephemeral-storage: {dockerd.get('resources')}")
    # With docker on, the pod spec's hardening (non-root uid 1000, no SA token) is unchanged.
    expect_ok("docker on, provider off", render("--set", "docker.enabled=true", "--set", "provider.enabled=false",
                                                "--set", "secret.keys.openrouterKey=openrouter-key"),
              provider=False, docker=True)
    expect_ok("docker on, playwright on", render("--set", "docker.enabled=true", "--set", "playwright.enabled=true"),
              docker=True, mcp=True)


PLAYWRIGHT_ARGS = ["--headless", "--browser", "chromium", "--no-sandbox", "--isolated",
                   "--output-dir", "/tmp/playwright-mcp"]


def test_mcp():
    """mcpServers and playwright.enabled render [mcp.<name>] tables next to the provider (AMP #6450)."""
    if tomllib is None:
        return
    # Default: no [mcp] table at all.
    check("mcp" not in harness_toml(render()), "default render has an [mcp] table")

    docs = render("--set", "playwright.enabled=true")
    expect_ok("playwright", docs, mcp=True)
    pw = (harness_toml(docs).get("mcp") or {}).get("playwright") or {}
    check(pw.get("type") == "stdio", f"[playwright] type is {pw.get('type')!r}, want stdio")
    check(pw.get("command") == "/usr/local/bin/playwright-mcp", f"[playwright] command is {pw.get('command')!r}")
    check(pw.get("args") == PLAYWRIGHT_ARGS, f"[playwright] args are {pw.get('args')}, want {PLAYWRIGHT_ARGS}")
    check(pw.get("env") == {"PLAYWRIGHT_BROWSERS_PATH": "/ms-playwright"}, f"[playwright] env is {pw.get('env')}")

    docs = render("--set", "playwright.enabled=true", values={"playwright": {"extraArgs": ["--viewport-size", "1280,720"]}})
    pw = harness_toml(docs)["mcp"]["playwright"]
    check(pw.get("args") == PLAYWRIGHT_ARGS + ["--viewport-size", "1280,720"],
          f"[playwright extraArgs] args are {pw.get('args')}")

    # A custom server, with a secret referenced by ${env:...} (allowed) and secret_env.
    custom = {"mcpServers": {
        "fetch": {"command": "uvx", "args": ["mcp-server-fetch"]},
        "gh": {"type": "http", "url": "https://mcp.example/gh", "headers": {"Authorization": "${env:GH_MCP_TOKEN}"},
               "env": {"LOG_LEVEL": "info"}},
    }}
    docs = render(values=custom)
    expect_ok("mcpServers", docs, mcp=True)
    m = harness_toml(docs).get("mcp") or {}
    check(set(m) == {"fetch", "gh"}, f"[mcpServers] [mcp] tables are {sorted(m)}, want fetch and gh")
    check((m.get("fetch") or {}).get("args") == ["mcp-server-fetch"], f"[mcpServers] fetch is {m.get('fetch')}")
    check(((m.get("gh") or {}).get("headers") or {}).get("Authorization") == "${env:GH_MCP_TOKEN}",
          f"[mcpServers] gh headers are {(m.get('gh') or {}).get('headers')}")
    # mcp tables come after the provider, and the provider table still holds.
    expect_ok("mcpServers + playwright", render("--set", "playwright.enabled=true", values=custom), mcp=True)

    # Provider disabled + playwright: the ConfigMap still renders (TOML = [mcp] only, no
    # AMP_HARNESS_MODEL) and the agent loads it with envFrom.
    docs = render("--set", "provider.enabled=false", "--set", "secret.keys.openrouterKey=openrouter-key",
                  "--set", "playwright.enabled=true")
    expect_ok("provider off + playwright", docs, provider=False, mcp=True)
    check(set(harness_toml(docs)) == {"mcp"}, f"[provider off + playwright] TOML tables are {sorted(harness_toml(docs))}")
    expect_ok("provider off + mcpServers", render("--set", "provider.enabled=false",
                                                  "--set", "secret.keys.openrouterKey=openrouter-key", values=custom),
              provider=False, mcp=True)


def test_mcp_guards():
    cases = [
        ({"mcpServers": {"x": {"command": "a", "bogus": 1}}}, (), "is not an [mcp.<name>] key"),
        ({"mcpServers": {"amp": {"command": "a"}}}, (), "is reserved for AMP"),
        ({"mcpServers": {"harness": {"command": "a"}}}, (), "is reserved for AMP"),
        ({"mcpServers": {"Bad_Name": {"command": "a"}}}, (), "must be 1-32 characters"),
        ({"mcpServers": {"x": "uvx"}}, (), "must be a table"),
        ({"mcpServers": {"x": {"command": "a", "env": ["A=1"]}}}, (), "must be a map"),
        ({"mcpServers": {"x": {"command": "a", "env": {"N": 1}}}}, (), "must be a string"),
        ({"mcpServers": {"playwright": {"command": "a"}}}, ("--set", "playwright.enabled=true"), "both define [mcp.playwright]"),
        ({"mcpServers": {"x": {"command": "a", "env": {"GITHUB_TOKEN": "abc123"}}}}, (), "looks like a secret"),
        ({"mcpServers": {"x": {"command": "a", "env": {"OPENAI_API_KEY": "abc"}}}}, (), "looks like a secret"),
        ({"mcpServers": {"x": {"url": "https://m.example", "headers": {"Authorization": "abc"}}}}, (), "looks like a secret"),
        ({"mcpServers": {"x": {"command": "a", "env": {"OPTS": "sk-abcdefghijklmnop"}}}}, (), "credential-looking literal"),
        ({"mcpServers": {"x": {"url": "https://m.example", "headers": {"X-Auth": "Bearer abcdef"}}}}, (), "credential-looking literal"),
    ]
    for values, args, want in cases:
        err = render_error(*args, values=values)
        check(err is not None and want in err, f"render with {values} {args} should fail with {want!r}, got {err!r}")


def self_test():
    """Mutate a copy of the chart so the agent token is an env var from a Secret;
    the invariant checks must flag it. Also feed a secret-looking literal."""
    with tempfile.TemporaryDirectory() as tmp:
        chart = os.path.join(tmp, "amp-agent")
        shutil.copytree(CHART, chart)
        sts_path = os.path.join(chart, "templates", "statefulset.yaml")
        with open(sts_path) as f:
            src = f.read()
        anchor = "          env:\n"
        assert anchor in src, "self-test: env: anchor not found in statefulset.yaml"
        injected = (anchor + "            - name: AMP_AGENT_TOKEN\n"
                    "              valueFrom:\n"
                    "                secretKeyRef:\n"
                    "                  name: {{ .Values.secret.name }}\n"
                    "                  key: agent-token\n")
        with open(sts_path, "w") as f:
            f.write(src.replace(anchor, injected, 1))
        errs = invariant_failures(render(chart=chart))
        check(any("secretKeyRef" in e for e in errs), f"self-test: secret moved to env not detected; got {errs}")

        # Secret value as a plain literal in env.
        with open(sts_path, "w") as f:
            f.write(src.replace(anchor, anchor + "            - name: AMP_URL_X\n"
                                "              value: \"aat_0123456789abcdef\"\n", 1))
        errs = invariant_failures(render(chart=chart))
        check(any("secret-looking literal" in e for e in errs), f"self-test: secret literal in env not detected; got {errs}")

        # *_FILE outside the mount.
        with open(sts_path, "w") as f:
            f.write(src.replace(anchor, anchor + "            - name: GIT_TOKEN_FILE\n"
                                "              value: /data/state/git-token\n", 1))
        errs = invariant_failures(render(chart=chart))
        check(any("outside" in e for e in errs), f"self-test: *_FILE outside the mount not detected; got {errs}")

        # The old shape: workspace PVC via subPath, AMP_WORKSPACE at the mount root (AMP #6399).
        ws_anchor = "              mountPath: /workspace\n"
        assert ws_anchor in src, "self-test: workspace mount anchor not found in statefulset.yaml"
        with open(sts_path, "w") as f:
            f.write(src.replace(ws_anchor, ws_anchor + "              subPath: workspace\n", 1))
        errs = invariant_failures(render(chart=chart))
        check(any("with a subPath" in e for e in errs), f"self-test: workspace subPath not detected; got {errs}")
        ws_env = '{{ printf "/workspace/%s" .Values.persistence.workspace.dir | quote }}'
        assert ws_env in src, "self-test: AMP_WORKSPACE value not found in statefulset.yaml"
        with open(sts_path, "w") as f:
            f.write(src.replace(ws_env, "/workspace", 1))
        errs = invariant_failures(render(chart=chart))
        check(any("not a subdirectory" in e for e in errs), f"self-test: AMP_WORKSPACE at the mount root not detected; got {errs}")

        # The old checksum: providerToml only, blind to AMP_HARNESS_MODEL (AMP #6400).
        ck = '{{ include (print $.Template.BasePath "/configmap.yaml") . | sha256sum }}'
        assert ck in src, "self-test: checksum annotation not found in statefulset.yaml"
        with open(sts_path, "w") as f:
            f.write(src.replace(ck, '{{ include "amp-agent.providerToml" . | sha256sum }}', 1))
        check(not model_change_rolls_pod(chart), "self-test: providerToml-only checksum not detected")

        # Docker sidecar regressions (AMP #6448): each mutation of the dockerd container must be caught.
        dk = ("--set", "docker.enabled=true")
        mutations = [
            ("Secret mounted in dockerd", "            - name: docker-data\n              mountPath: /var/lib/docker\n",
             "            - name: docker-data\n              mountPath: /var/lib/docker\n"
             "            - name: secrets\n              mountPath: /secrets\n              readOnly: true\n",
             "mounts Secret volume"),
            ("TCP listener", "            - --group=1000\n",
             "            - --group=1000\n            - --host=tcp://0.0.0.0:2375\n", "TCP listener"),
            ("default exec-root", "            - --exec-root=/run/dockerd\n", "", "--exec-root=/run/dockerd missing"),
            ("seccomp RuntimeDefault", "            seccompProfile:\n              type: Unconfined\n",
             "            seccompProfile:\n              type: RuntimeDefault\n", "want Unconfined"),
            ("workspace elsewhere in dockerd", "            - name: workspace\n              mountPath: /workspace\n      {{- end }}",
             "            - name: workspace\n              mountPath: /work\n      {{- end }}", "agent's workspace path"),
            # Native sidecar shape (AMP #6466).
            ("dockerd a plain init container", "          restartPolicy: Always\n", "", "want Always"),
            ("dockerd without startupProbe", "          startupProbe:\n", "          readinessProbe:\n", "startupProbe is not"),
            ("extra privileged init container", "      initContainers:\n",
             "      initContainers:\n        - name: setup\n          image: busybox:1.36\n"
             "          securityContext:\n            privileged: true\n", "setup: privileged"),
            ("dockerd back in containers", "      initContainers:\n        - name: dockerd\n", "        - name: dockerd\n",
             "want exactly ['agent']"),
            ("no DOCKER_HOST", '              value: "unix:///run/docker/docker.sock"\n',
             '              value: "unix:///run/docker/other.sock"\n', "agent DOCKER_HOST"),
            ("agent privileged", "            allowPrivilegeEscalation: false\n            privileged: false\n",
             "            allowPrivilegeEscalation: false\n            privileged: true\n", "only dockerd may be"),
            ("agent keeps a capability", '              drop: ["ALL"]\n',
             '              drop: ["ALL"]\n              add: ["SYS_ADMIN"]\n', "adds capabilities"),
        ]
        for label, old, new, want in mutations:
            assert src.count(old) == 1, f"self-test: anchor for {label!r} not found exactly once in statefulset.yaml"
            with open(sts_path, "w") as f:
                f.write(src.replace(old, new, 1))
            errs = invariant_failures(render(*dk, chart=chart), docker=True)
            check(any(want in e for e in errs), f"self-test: {label} not detected; got {errs}")
        # A second container alongside agent.
        with open(sts_path, "w") as f:
            f.write(src.replace("      volumes:\n", "        - name: extra\n          image: busybox:1.36\n      volumes:\n", 1))
        errs = invariant_failures(render(*dk, chart=chart), docker=True)
        check(any("want exactly" in e for e in errs), f"self-test: extra container not detected; got {errs}")
        with open(sts_path, "w") as f:
            f.write(src)

        # ConfigMap condition (AMP #6450): the old provider-only condition drops MCP servers when the
        # provider is off, and a [roles] table must still be refused next to [mcp].
        cm_path = os.path.join(chart, "templates", "configmap.yaml")
        with open(cm_path) as f:
            cm_src = f.read()
        cond = '{{- if include "amp-agent.harnessConfig" . }}'
        assert cond in cm_src, "self-test: harnessConfig condition not found in configmap.yaml"
        with open(cm_path, "w") as f:
            f.write(cm_src.replace(cond, "{{- if .Values.provider.enabled }}", 1))
        errs = invariant_failures(render("--set", "provider.enabled=false", "--set", "secret.keys.openrouterKey=openrouter-key",
                                         "--set", "playwright.enabled=true", chart=chart), provider=False, mcp=True)
        check(any("want 1 ConfigMap" in e for e in errs), f"self-test: provider-only ConfigMap condition not detected; got {errs}")
        tail = '    {{- . | nindent 4 }}\n'
        assert tail in cm_src, "self-test: mcp TOML anchor not found in configmap.yaml"
        with open(cm_path, "w") as f:
            f.write(cm_src.replace(tail, tail + '    [roles.default]\n    model = "x/y"\n', 1))
        errs = invariant_failures(render("--set", "playwright.enabled=true", chart=chart), mcp=True)
        check(any("[roles.*]" in e for e in errs), f"self-test: [roles] next to [mcp] not detected; got {errs}")
        with open(cm_path, "w") as f:
            f.write(cm_src)


def main():
    test_example_render()
    test_variants()
    test_checksum()
    test_reasoning_effort()
    test_role_models()
    test_guards()
    test_docker()
    test_mcp()
    test_mcp_guards()
    if "--self-test" in sys.argv[1:]:
        self_test()
    if tomllib is None:
        print("note: tomllib unavailable (Python < 3.11); TOML parse checks skipped")
    if failures:
        print(f"\n{len(failures)} failure(s)")
        sys.exit(1)
    print("amp-agent chart tests: all passed")


if __name__ == "__main__":
    main()
