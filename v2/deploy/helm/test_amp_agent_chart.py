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
SECRET_NAME_RE = re.compile(r"(?i)(_KEY|_TOKEN|_SECRET|_PASSWORD|_PASS)$")

failures = []


def check(cond, msg):
    if not cond:
        failures.append(msg)
        print("FAIL:", msg)


def render(*args, chart=CHART):
    out = subprocess.run(
        ["helm", "template", "agent", chart, "-n", "amp-agents", "-f", EXAMPLE_VALUES, *args],
        check=True, capture_output=True, text=True,
    ).stdout
    return [d for d in yaml.safe_load_all(out) if d]


def render_error(*args):
    p = subprocess.run(
        ["helm", "template", "agent", CHART, "-n", "amp-agents", "-f", EXAMPLE_VALUES, *args],
        capture_output=True, text=True,
    )
    return None if p.returncode == 0 else p.stderr


def of_kind(docs, kind):
    return [d for d in docs if d.get("kind") == kind]


def invariant_failures(docs, provider=True):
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
    need(len(containers) == 1, f"want 1 container, got {len(containers)}")
    need(not pod.get("initContainers"), "initContainers rendered (they would see the Secret mount and env)")
    vols = {v["name"]: v for v in pod.get("volumes") or []}

    for c in containers:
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

    vct = {t["metadata"]["name"] for t in spec.get("volumeClaimTemplates") or []}
    need({"state", "workspace"} <= vct, f"volumeClaimTemplates are {sorted(vct)}, want state and workspace")

    # Harness ConfigMap.
    cms = of_kind(docs, "ConfigMap")
    if not provider:
        need(not cms, "provider.enabled=false still renders the harness ConfigMap")
        return errs
    need(len(cms) == 1, f"want 1 ConfigMap, got {len(cms)}")
    for cm in cms:
        data = cm.get("data") or {}
        for k, v in data.items():
            need(not SECRET_LITERAL.search(str(v)), f"ConfigMap {k} holds a secret-looking literal")
        model = data.get("AMP_HARNESS_MODEL", "")
        need(bool(model) and "/" in model, f"AMP_HARNESS_MODEL is {model!r}, want <provider>/<model>")
        toml_text = data.get("AMP_HARNESS_CONFIG_TOML", "")
        need(bool(toml_text), "AMP_HARNESS_CONFIG_TOML missing")
        need(not re.search(r"(?m)^\s*\[\s*roles[.\]]", toml_text), "TOML has a [roles.*] table")
        need(not re.search(r"(?m)^\s*\[\s*(models|server)\s*\]", toml_text), "TOML has a [models] or [server] table")
        if tomllib is not None and toml_text:
            try:
                cfg = tomllib.loads(toml_text)
            except tomllib.TOMLDecodeError as e:
                need(False, f"AMP_HARNESS_CONFIG_TOML does not parse: {e}")
                cfg = {}
            need(set(cfg) <= {"providers"}, f"TOML top-level tables are {sorted(cfg)}, want only providers")
            pid, _, mname = model.partition("/")
            prov = (cfg.get("providers") or {}).get(pid) or {}
            need(mname in (prov.get("models") or {}), f"AMP_HARNESS_MODEL {model} not declared in the TOML")
            need(prov.get("auth") == "command", f"provider auth is {prov.get('auth')!r}, want command")
            ac = prov.get("auth_command") or []
            need(len(ac) == 2 and ac[0] == "cat" and ac[1].startswith(SECRET_MOUNT + "/"),
                 f"auth_command {ac} does not read a file in {SECRET_MOUNT}")
        envfrom = [ef.get("configMapRef", {}).get("name") for c in containers for ef in c.get("envFrom") or []]
        need(cm["metadata"]["name"] in envfrom, f"ConfigMap {cm['metadata']['name']} not loaded with envFrom")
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


def main():
    test_example_render()
    test_variants()
    test_checksum()
    test_reasoning_effort()
    test_guards()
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
