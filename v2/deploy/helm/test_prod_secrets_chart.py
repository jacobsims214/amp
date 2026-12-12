#!/usr/bin/env python3
"""Helm template tests: production keeps no secret values in git (AMP #6381).

The repo is public. values-production.yaml used to pin the oauth2-proxy
client and cookie secrets, the Valkey password and the bootstrap admin
password in global.secretOverrides. Production now names hand-made Secrets
instead, and this test pins that down:

- values-production.yaml sets none of the four secretOverrides keys, and names
  amp-oauth2-proxy-creds, amp-valkey-auth and amp-bootstrap-admin-creds.
- The production render holds no secret value: the chart renders no
  amp-valkey-users or amp-bootstrap-admin Secret, and amp-oauth2-proxy carries
  only client-id.
- Every consumer reads the named Secrets: Dex's amp-ui static client and
  oauth2-proxy read the SAME Secret and key for the client secret; Valkey,
  amp-api, amp-asynqmon and oauth2-proxy's session store read amp-valkey-auth;
  the seed-admin Job reads amp-bootstrap-admin-creds.
- The default values (local dev) render exactly as before: the chart-made
  Secrets and the consumers that read them.

Usage (needs helm, PyYAML, and the valkey subchart in deploy/helm/amp/charts,
e.g. `helm dependency build deploy/helm/amp`):

    python3 v2/deploy/helm/test_prod_secrets_chart.py
"""
import os
import subprocess
import sys

import yaml

HERE = os.path.dirname(os.path.abspath(__file__))
CHART = os.path.join(HERE, "amp")
PROD_VALUES = os.path.join(CHART, "values-production.yaml")

O2P = "amp-oauth2-proxy-creds"
VALKEY = "amp-valkey-auth"
ADMIN = "amp-bootstrap-admin-creds"
SECRET_OVERRIDE_KEYS = (
    "oauth2ProxyClientSecret",
    "oauth2ProxyCookieSecret",
    "valkeyPassword",
    "bootstrapAdminPassword",
)

failures = []


def check(cond, msg):
    if not cond:
        failures.append(msg)
        print("FAIL:", msg)


def render(*args):
    out = subprocess.run(
        ["helm", "template", "amp", CHART, "-n", "amp", *args],
        check=True, capture_output=True, text=True,
    ).stdout
    return [d for d in yaml.safe_load_all(out) if d]


def render_error(*args):
    p = subprocess.run(["helm", "template", "amp", CHART, "-n", "amp", *args], capture_output=True, text=True)
    return None if p.returncode == 0 else p.stderr


def find(docs, kind, name):
    found = [d for d in docs if d.get("kind") == kind and d["metadata"]["name"] == name]
    return found[0] if found else None


def secrets(docs):
    return {d["metadata"]["name"]: d for d in docs if d.get("kind") == "Secret"}


def env_ref(workload, container, var):
    """(secret name, key) of an env var's secretKeyRef, or None."""
    if workload is None:
        return None
    for c in workload["spec"]["template"]["spec"]["containers"]:
        if c["name"] != container:
            continue
        for e in c.get("env") or []:
            if e["name"] == var:
                r = (e.get("valueFrom") or {}).get("secretKeyRef")
                return (r["name"], r["key"]) if r else ("<value>", e.get("value"))
    return None


def secret_volumes(workload):
    if workload is None:
        return set()
    vols = workload["spec"]["template"]["spec"].get("volumes") or []
    return {v["secret"]["secretName"] for v in vols if "secret" in v}


def test_values_file():
    with open(PROD_VALUES) as f:
        vals = yaml.safe_load(f)
    overrides = (vals.get("global") or {}).get("secretOverrides") or {}
    for k in SECRET_OVERRIDE_KEYS:
        check(not overrides.get(k), f"values-production.yaml still sets global.secretOverrides.{k}")
    check(vals.get("oauth2Proxy", {}).get("existingSecret") == O2P, f"prod oauth2Proxy.existingSecret is not {O2P}")
    check(vals.get("valkey", {}).get("auth", {}).get("usersExistingSecret") == VALKEY,
          f"prod valkey.auth.usersExistingSecret is not {VALKEY}")
    check(vals.get("bootstrapAdmin", {}).get("existingSecret") == ADMIN, f"prod bootstrapAdmin.existingSecret is not {ADMIN}")


def test_production_render():
    docs = render("-f", PROD_VALUES)
    sec = secrets(docs)
    check("amp-valkey-users" not in sec, "production renders amp-valkey-users (password would come from values)")
    check("amp-bootstrap-admin" not in sec, "production renders amp-bootstrap-admin (password would come from values)")
    for name in (O2P, VALKEY, ADMIN):
        check(name not in sec, f"production renders {name}: it must be created by hand, not by the chart")
    o2p = sec.get("amp-oauth2-proxy")
    check(o2p is not None, "amp-oauth2-proxy (client-id) not rendered")
    if o2p:
        keys = set((o2p.get("stringData") or {}).keys()) | set((o2p.get("data") or {}).keys())
        check(keys == {"client-id"}, f"amp-oauth2-proxy carries {sorted(keys)} in production, want only client-id")

    dex = find(docs, "Deployment", "dex")
    proxy = find(docs, "Deployment", "oauth2-proxy")
    dex_cs = env_ref(dex, "dex", "DEX_UI_CLIENT_SECRET")
    proxy_cs = env_ref(proxy, "oauth2-proxy", "OAUTH2_PROXY_CLIENT_SECRET")
    check(dex_cs == (O2P, "client-secret"), f"Dex client secret reads {dex_cs}, want {(O2P, 'client-secret')}")
    check(dex_cs == proxy_cs, f"Dex ({dex_cs}) and oauth2-proxy ({proxy_cs}) read different client secrets")
    check(env_ref(proxy, "oauth2-proxy", "OAUTH2_PROXY_COOKIE_SECRET") == (O2P, "cookie-secret"),
          "oauth2-proxy cookie secret does not read amp-oauth2-proxy-creds/cookie-secret")

    for kind, name, container, var in (
        ("Deployment", "amp-api", "amp-api", "REDIS_PASSWORD"),
        ("Deployment", "amp-asynqmon", "asynqmon", "REDIS_PASSWORD"),
    ):
        got = env_ref(find(docs, kind, name), container, var)
        check(got == (VALKEY, "default"), f"{name} {var} reads {got}, want {(VALKEY, 'default')}")
    valkey = find(docs, "Deployment", "amp-valkey") or find(docs, "StatefulSet", "amp-valkey")
    check(valkey is not None, "amp-valkey workload not rendered")
    check(VALKEY in secret_volumes(valkey), f"Valkey does not mount {VALKEY}: {secret_volumes(valkey)}")
    check("amp-valkey-users" not in secret_volumes(valkey), "Valkey still mounts amp-valkey-users")

    job = find(docs, "Job", "amp-bootstrap-admin")
    check(env_ref(job, "seed-admin", "SEED_ADMIN_PASSWORD") == (ADMIN, "password"),
          "seed-admin Job does not read amp-bootstrap-admin-creds/password")
    email = env_ref(job, "seed-admin", "SEED_ADMIN_EMAIL")
    check(email is not None and email[0] == "<value>" and "@" in (email[1] or ""),
          f"seed-admin Job email should be a plain value from bootstrapAdminEmails, got {email}")

    # Nothing anywhere still points at the chart-made Secrets prod no longer has.
    for d in docs:
        if d.get("kind") not in ("Deployment", "StatefulSet", "Job"):
            continue
        for c in d["spec"]["template"]["spec"]["containers"]:
            for e in c.get("env") or []:
                r = (e.get("valueFrom") or {}).get("secretKeyRef") or {}
                check(r.get("name") not in ("amp-valkey-users", "amp-bootstrap-admin"),
                      f"{d['metadata']['name']} {e['name']} reads {r.get('name')}, which production no longer renders")


def oauth2_args(docs):
    proxy = find(docs, "Deployment", "oauth2-proxy")
    return next(c for c in proxy["spec"]["template"]["spec"]["containers"] if c["name"] == "oauth2-proxy")["args"]


def test_oauth2_redis_session_store():
    # Production keeps sessions in Valkey, which locks a session while one
    # request refreshes it: with the cookie store, a page's parallel requests
    # each redeemed the same refresh token and all but one failed.
    docs = render("-f", PROD_VALUES)
    got = env_ref(find(docs, "Deployment", "oauth2-proxy"), "oauth2-proxy", "OAUTH2_PROXY_REDIS_PASSWORD")
    check(got == (VALKEY, "default"), f"oauth2-proxy redis password reads {got}, want {(VALKEY, 'default')}")
    check("--session-store-type=redis" in oauth2_args(docs), "production oauth2-proxy doesn't keep sessions in Valkey")


def test_oauth2_sign_in_flags():
    # Signed-out API calls get a 401 instead of starting a sign-in (ext_authz
    # asks /oauth2/auth + the path), and every sign-in has its own CSRF cookie,
    # so nothing in the background can overwrite the cookie of a sign-in in progress.
    for label, args in (("default", ()), ("production", ("-f", PROD_VALUES))):
        got = oauth2_args(render(*args))
        for flag in ("--api-route=^/oauth2/auth/api/", "--cookie-csrf-per-request=true", "--cookie-csrf-expire=5m"):
            check(flag in got, f"{label} oauth2-proxy lacks {flag}")


def test_default_render_unchanged():
    docs = render()
    sec = secrets(docs)
    check("amp-valkey-users" in sec, "default values no longer render amp-valkey-users")
    check("amp-bootstrap-admin" in sec, "default values no longer render amp-bootstrap-admin")
    o2p = sec.get("amp-oauth2-proxy") or {}
    check({"client-id", "client-secret", "cookie-secret"} <= set((o2p.get("stringData") or {}).keys()),
          "default amp-oauth2-proxy lost client-secret/cookie-secret")
    check(env_ref(find(docs, "Deployment", "amp-api"), "amp-api", "REDIS_PASSWORD") == ("amp-valkey-users", "default"),
          "default amp-api REDIS_PASSWORD no longer reads amp-valkey-users/default")
    check(env_ref(find(docs, "Deployment", "dex"), "dex", "DEX_UI_CLIENT_SECRET") == ("amp-oauth2-proxy", "client-secret"),
          "default Dex client secret no longer reads amp-oauth2-proxy")
    job = find(docs, "Job", "amp-bootstrap-admin")
    check(env_ref(job, "seed-admin", "SEED_ADMIN_PASSWORD") == ("amp-bootstrap-admin", "password"),
          "default seed-admin Job no longer reads amp-bootstrap-admin/password")
    check(env_ref(job, "seed-admin", "SEED_ADMIN_EMAIL") == ("amp-bootstrap-admin", "email"),
          "default seed-admin Job no longer reads amp-bootstrap-admin/email")


def test_guards():
    err = render_error("--set", "bootstrapAdmin.existingSecret=amp-bootstrap-admin")
    check(err is not None and "chart owns that Secret" in err,
          "bootstrapAdmin.existingSecret=amp-bootstrap-admin should be refused")


def main():
    test_values_file()
    test_production_render()
    test_oauth2_redis_session_store()
    test_oauth2_sign_in_flags()
    test_default_render_unchanged()
    test_guards()
    if failures:
        print(f"\n{len(failures)} failure(s)")
        sys.exit(1)
    print("prod secrets chart tests: all passed")


if __name__ == "__main__":
    main()
