/**
 * Which navigations the service worker may answer with the cached app shell (AMP #6252).
 *
 * vite.config.ts hands this function to Workbox's generateSW as a runtimeCaching
 * `urlPattern`. Workbox copies it into sw.js as source text, so it must stay
 * self-contained: no imports, and no references to anything outside its own body.
 *
 * A match goes to the network first (NetworkOnly). Only when the network fails does the
 * worker serve the precached shell (/offline-shell.html, a copy of index.html). So online,
 * every navigation still reaches nginx and oauth2-proxy, and sign-in redirects pass through
 * unchanged. index.html itself is not precached: Workbox's precache route runs first and
 * would answer "/" with it cache-first (directoryIndex, AMP #6328).
 *
 * Never matched, so the browser handles them as if there were no worker:
 *  - /api/*: JSON, the SSE event streams, receipt and artifact uploads.
 *  - /oauth2/*, plus the other sign-in paths lib/launch.ts recognises (/dex, /auth, /login,
 *    /sso, /saml, /oidc): a sign-in redirect must never be answered with the shell.
 *  - /mcp: the MCP endpoint.
 *  - /sessions/*: the remote session page. It carries the strict SESSION_CSP, Trusted Types,
 *    and no-store from nginx. A cached index.html carries the baseline CSP instead, so
 *    serving it there would weaken the page. /sessions, the list, is an ordinary page.
 *  - /home/*: static pages, not the app.
 *  - Anything ending in a file extension (/sw.js, /manifest.webmanifest, /icons/…).
 *  - Requests that aren't top-level navigations: fetch(), EventSource, iframes.
 */
export function isShellNavigation({ request, url }: { request: Request; url: URL }): boolean {
  if (request.mode !== 'navigate') return false
  const path = url.pathname
  if (/^\/(?:api|oauth2|mcp|home|dex|auth|login|sso|saml|oidc)(?:\/|$)/.test(path)) return false
  if (path.startsWith('/sessions/')) return false
  if (/\/[^/]*\.[A-Za-z0-9]+$/.test(path)) return false
  return true
}
