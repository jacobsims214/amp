#!/usr/bin/env python3
"""Helm template tests for inbound webhooks (/api/hooks/, AMP #2479).

GitHub's merge webhook (POST /api/hooks/github/{project_id}) has no AMP
session. envoy.inboundHooks.enabled (default true) gives /api/hooks/ its own
Envoy route to amp-api with ext_authz off, matched before the /api prefix,
on whichever listener serves the app (TLS or plain). Every other /api path
stays behind oauth2-proxy. With it off, /api/hooks/ falls to the /api route
like any other API path. Nothing outside Envoy is rendered for it: AMP's
boundary is its Envoy.

The remote control harness API (/harness/, AMP #6251, #6313) is the same
kind of route: bearer tokens checked by amp-api, so ext_authz is off. It goes
to amp-api's MCP listener and only renders with
remoteControl.harnessRoutes.enabled, which values-production.yaml turns on
now that the images that serve it are live (protocol.md 13.1 step 4, #6377).

Usage (needs helm, PyYAML, and the valkey subchart in deploy/helm/amp/charts):

    python3 v2/deploy/helm/test_inbound_hooks_chart.py [--envoy-validate]
"""
import os
import sys

from test_relay_chart import (CHART, amp_routes, check, envoy_config, envoy_validate, failures, first_match, render)


def authz_disabled(route):
    cfg = route.get("typed_per_filter_config", {}).get("envoy.filters.http.ext_authz", {})
    return cfg.get("disabled") is True


def check_harness(routes, label, enabled):
    """/harness/v1/... reaches amp-api's MCP listener without ext_authz only
    when the switch is on; off, it falls through to the web app's catch-all
    (never to amp-api, never without ext_authz)."""
    h = first_match(routes, "/harness/v1/harnesses/abc/device-requests")
    if enabled:
        check(h is not None and h.get("match") == {"prefix": "/harness/"},
              f"{label}: /harness/ route is {h}")
        check(h and h.get("route", {}).get("cluster") == "amp_api_mcp", f"{label}: /harness/ goes to {h}")
        check(h and "prefix_rewrite" not in h.get("route", {}), f"{label}: /harness/ path is rewritten: {h}")
        check(h and h.get("route", {}).get("timeout") == "30s", f"{label}: /harness/ timeout {h}")
        check(h and authz_disabled(h), f"{label}: /harness/ still goes through ext_authz")
    else:
        check(not any(r.get("match", {}).get("prefix") == "/harness/" for r in routes),
              f"{label}: /harness/ route rendered with harnessRoutes off")
        check(h is None or (h.get("route", {}).get("cluster") not in ("amp_api_mcp", "amp_api_rest")
                            and not authz_disabled(h)),
              f"{label}: /harness/ with the switch off reaches {h}")


# Web-app paths that load signed out (ext_authz off). The PWA manifest and
# its icons (#6250, #6370) are here because browsers fetch
# <link rel="manifest"> without cookies. The service worker's own files are
# here too: behind the session, a signed-out update check for /sw.js started a
# sign-in that overwrote the CSRF cookie of the one in progress.
PUBLIC_UI = {"/home", "/home/", "/", "/assets/", "/favicon.svg", "/manifest.webmanifest", "/icons/",
             "/sw.js", "/workbox-", "/offline-shell.html"}
PRELOAD = "service-worker-navigation-preload"


def check_public_ui(routes, label):
    for path, match in (("/manifest.webmanifest", {"path": "/manifest.webmanifest"}),
                        ("/icons/icon-192.png", {"prefix": "/icons/"}),
                        ("/icons/apple-touch-icon.png", {"prefix": "/icons/"})):
        r = first_match(routes, path)
        check(r is not None and r.get("match") == match and r.get("route", {}).get("cluster") == "ui"
              and authz_disabled(r), f"{label}: {path} isn't public to the web app: {r}")
    for path, match in (("/sw.js", {"path": "/sw.js"}),
                        ("/offline-shell.html", {"path": "/offline-shell.html"}),
                        ("/workbox-abc123.js", {"prefix": "/workbox-"})):
        r = first_match(routes, path)
        check(r is not None and r.get("match") == match and r.get("route", {}).get("cluster") == "ui"
              and authz_disabled(r), f"{label}: {path} isn't public to the web app: {r}")
    for path in ("/board", "/iconsx", "/sw.jsx"):
        r = first_match(routes, path)
        check(r is not None and not authz_disabled(r), f"{label}: {path} skips the session: {r}")
    # A service worker's navigation preload of a sign-in path is answered by
    # Envoy (204): only the real request reaches oauth2-proxy and Dex, so a
    # sign-in step never runs twice. Without the header they go through as before.
    for path, cluster in (("/oauth2/callback", "oauth2_proxy"), ("/oauth2/start", "oauth2_proxy"),
                          ("/dex/auth", "dex_http"), ("/dex/approval", "dex_http")):
        pre = first_match(routes, path, headers=[PRELOAD])
        check(pre is not None and pre.get("direct_response") == {"status": 204} and authz_disabled(pre),
              f"{label}: preload of {path} isn't dropped: {pre}")
        real = first_match(routes, path)
        check(real is not None and real.get("route", {}).get("cluster") == cluster and authz_disabled(real),
              f"{label}: {path} doesn't reach {cluster}: {real}")
    for path in ("/", "/board", "/api/me"):
        r = first_match(routes, path, headers=[PRELOAD])
        check(r is not None and "direct_response" not in r, f"{label}: preload of {path} is dropped: {r}")
    for r in routes:
        m = r.get("match", {})
        p = m.get("prefix", m.get("path", ""))
        to_ui = r.get("route", {}).get("cluster") == "ui" or "redirect" in r
        if to_ui and authz_disabled(r):
            check(p in PUBLIC_UI, f"{label}: web-app path {p} skips ext_authz")


def test(args, label, enabled=True, harness=True):
    _, docs = render(*args)
    ev = envoy_config(docs)
    _, listeners = amp_routes(ev)
    check(listeners, f"{label}: no amp virtual host")
    for listener, routes in listeners:
        check_harness(routes, f"{label}/{listener}", harness)
        hook = first_match(routes, "/api/hooks/github/12")
        api = first_match(routes, "/api/projects/12/github-hook/secret")
        check(hook is not None and hook.get("route", {}).get("cluster") == "amp_api_rest",
              f"{label}/{listener}: /api/hooks/github/12 doesn't reach amp-api: {hook}")
        check(api is not None and not authz_disabled(api), f"{label}/{listener}: /api lost its session check: {api}")
        if enabled:
            check(hook.get("match") == {"prefix": "/api/hooks/"}, f"{label}/{listener}: hook route is {hook.get('match')}")
            check(authz_disabled(hook), f"{label}/{listener}: /api/hooks/ still goes through ext_authz")
            check(hook["route"].get("timeout") == "15s", f"{label}/{listener}: hook timeout {hook['route'].get('timeout')}")
        else:
            check(not authz_disabled(hook) and hook.get("match") == {"prefix": "/api"},
                  f"{label}/{listener}: inboundHooks off still bypasses the session: {hook}")
        # Receipt evidence uploads (#126) authenticate with the one-time token
        # in the path (checked by amp-api), so that prefix skips ext_authz too;
        # it must still reach amp-api, and reading evidence stays behind /api.
        upload = first_match(routes, "/api/receipt-uploads/abc")
        check(upload is not None and upload.get("match") == {"prefix": "/api/receipt-uploads/"}
              and upload.get("route", {}).get("cluster") == "amp_api_rest" and authz_disabled(upload),
              f"{label}/{listener}: receipt upload route is {upload}")
        # Artifact file uploads (#4937, #6301) also carry a one-time token in
        # the path, so they skip ext_authz the same way and reach amp-api.
        art = first_match(routes, "/api/artifact-uploads/abc")
        check(art is not None and art.get("match") == {"prefix": "/api/artifact-uploads/"}
              and art.get("route", {}).get("cluster") == "amp_api_rest" and authz_disabled(art),
              f"{label}/{listener}: artifact upload route is {art}")
        artifact_read = first_match(routes, "/api/artifacts/12")
        check(artifact_read is not None and not authz_disabled(artifact_read),
              f"{label}/{listener}: artifact reads lost their session check: {artifact_read}")
        evidence = first_match(routes, "/api/receipts/3/5/attempts/1/abc/video.mp4")
        check(evidence is not None and not authz_disabled(evidence),
              f"{label}/{listener}: evidence reads lost their session check: {evidence}")
        # Only the hook, receipt-upload and artifact-upload prefixes are
        # opened: nothing else under /api skips ext_authz.
        for r in routes:
            m = r.get("match", {})
            p = m.get("prefix", m.get("path", ""))
            if p.startswith("/api") and authz_disabled(r):
                check(p in ("/api/hooks/", "/api/receipt-uploads/", "/api/artifact-uploads/"), f"{label}/{listener}: {p} skips ext_authz")
        check_public_ui(routes, f"{label}/{listener}")
    # Nothing in front of Envoy: no Ingress or Gateway objects for it.
    kinds = {d.get("kind") for d in docs}
    check(not kinds & {"Ingress", "HTTPRoute", "Gateway", "IngressRoute", "VirtualService"},
          f"{label}: renders ingress objects: {kinds & {'Ingress', 'HTTPRoute', 'Gateway', 'IngressRoute', 'VirtualService'}}")
    return ev


def main():
    configs = {
        "default": test([], "default"),
        "tls-off": test(["--set", "global.tls.enabled=false"], "tls-off"),
        "relay-on": test(["--set", "relay.enabled=true"], "relay-on"),
        "timeout": None,
        "off": test(["--set", "envoy.inboundHooks.enabled=false"], "off", enabled=False),
        # #6313/#6377: the /harness/ route is on in production now that the
        # images are live, and off whenever the switch is (the rollback).
        "harness-off": test(["--set", "remoteControl.harnessRoutes.enabled=false"], "harness-off", harness=False),
        "production": test(["-f", os.path.join(CHART, "values-production.yaml")], "production"),
        "production-harness-off": test(["-f", os.path.join(CHART, "values-production.yaml"),
                                        "--set", "remoteControl.harnessRoutes.enabled=false"],
                                       "production-harness-off", harness=False),
    }
    _, docs = render("--set", "envoy.inboundHooks.timeout=30s")
    _, listeners = amp_routes(envoy_config(docs))
    for listener, routes in listeners:
        hook = first_match(routes, "/api/hooks/github/1")
        check(hook["route"].get("timeout") == "30s", f"timeout value not used on {listener}: {hook}")
    configs["timeout"] = envoy_config(docs)
    if "--envoy-validate" in sys.argv:
        for label, ev in configs.items():
            envoy_validate(label, ev)
    if failures:
        print(f"\n{len(failures)} failure(s)")
        sys.exit(1)
    print("inbound hooks chart tests: all passed")


if __name__ == "__main__":
    main()
