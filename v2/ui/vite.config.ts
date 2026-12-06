/// <reference types="vitest/config" />
import { existsSync } from 'node:fs'
import { join } from 'node:path'
import { defineConfig, type Plugin } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'
import { VitePWA } from 'vite-plugin-pwa'
import { cspFor } from './src/remote/csp'
import { isShellNavigation } from './src/pwaRoutes'

/** The static home pages (public/home/**) and their asset URLs. */
const isHomePage = (path: string) => path === '/home' || path.startsWith('/home/')

/**
 * The pages' CSPs, matching nginx in production: the strict one on /sessions/, the
 * baseline everywhere else, none on the proxied /api/.
 *
 * Under `vite preview` it covers every page. Under `vite dev` it covers only the static
 * /home/ pages: they are plain HTML with no dev client, while the app's own index.html gets
 * Vite's HMR client, which injects inline script and styles. Without this the home pages
 * were the one thing dev never tested against the CSP they ship under (#2968).
 */
function pageCsp(): Plugin {
  const apply = (path: string, res: { setHeader(name: string, value: string): void }) => {
    if (!path.startsWith('/api/')) res.setHeader('Content-Security-Policy', cspFor(path))
  }
  return {
    name: 'amp-page-csp',
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        const path = req.url ?? '/'
        if (isHomePage(path.split('?')[0])) apply(path, res)
        next()
      })
    },
    configurePreviewServer(server) {
      server.middlewares.use((req, res, next) => {
        apply(req.url ?? '/', res)
        next()
      })
    },
  }
}

// The public home pages are static folders (public/home/, public/home/harness/). nginx serves a
// folder's index.html for /home/ and /home/harness/, and redirects /home/harness to the slash;
// the dev server would hand those URLs to the app instead, so do the same here.
function publicHomePages(): Plugin {
  return {
    name: 'amp-public-home-pages',
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        const [path, query = ''] = (req.url ?? '').split('?')
        if (!/^\/home(\/[a-z0-9-]+)*\/?$/.test(path)) return next()
        const dir = path.endsWith('/') ? path : `${path}/`
        if (!existsSync(join(server.config.publicDir, dir, 'index.html'))) return next()
        if (dir !== path) {
          res.statusCode = 301
          res.setHeader('Location', dir + (query ? `?${query}` : ''))
          return res.end()
        }
        req.url = `${dir}index.html${query ? `?${query}` : ''}`
        next()
      })
    },
  }
}

/**
 * The service worker (AMP #6252): precache the built app shell, serve it for app navigations
 * only when the network fails, and leave everything else to the browser. src/pwa.ts registers
 * it and shows the update prompt; src/pwaRoutes.ts says which navigations it may answer.
 *
 *  - manifest: false keeps public/manifest.webmanifest (#6250) as the only manifest.
 *  - injectRegister: null because src/pwa.ts registers it. The plugin's inline or injected
 *    registration script would need a CSP change, and would run on /sessions/, where
 *    Trusted Types refuses register('<string>').
 *  - registerType 'prompt': a new worker waits until the person chooses Reload.
 *  - No navigateFallback: Workbox's NavigationRoute answers navigations from cache first,
 *    which would hide oauth2-proxy's sign-in redirects. A NetworkOnly route with a precache
 *    fallback reaches the network every time and uses the cache only offline.
 *  - No runtime caching beyond that route, so /api (JSON, SSE, uploads), /oauth2, /mcp and
 *    /sessions/ are never cached or answered by the worker.
 *  - The precache leaves out public/home/** (static pages, not the app).
 */
const pwa = VitePWA({
  strategies: 'generateSW',
  registerType: 'prompt',
  injectRegister: null,
  manifest: false,
  includeManifestIcons: false,
  devOptions: { enabled: false },
  workbox: {
    globPatterns: ['**/*.{js,css,html,svg,png,ico,woff2,webmanifest}'],
    globIgnores: ['home/**', 'sw.js', 'workbox-*.js'],
    // The main bundle is above Workbox's 2 MiB default; a precache without it is useless offline.
    maximumFileSizeToCacheInBytes: 8 * 1024 * 1024,
    navigateFallback: null,
    navigationPreload: true,
    cleanupOutdatedCaches: true,
    clientsClaim: true,
    skipWaiting: false,
    runtimeCaching: [
      {
        urlPattern: isShellNavigation,
        handler: 'NetworkOnly',
        options: { precacheFallback: { fallbackURL: '/index.html' } },
      },
    ],
  },
})

export default defineConfig({
  plugins: [react(), tailwindcss(), pageCsp(), publicHomePages(), pwa],
  server: {
    port: 5173,
    proxy: {
      // AMP_API_TARGET points the dev server at another AMP (default: one on :3001).
      '/api': { target: process.env.AMP_API_TARGET || 'http://localhost:3001', changeOrigin: true },
    },
  },
  test: {
    environment: 'jsdom',
    setupFiles: ['./src/test/setup.ts'],
    include: ['src/**/*.test.{ts,tsx}'],
    restoreMocks: true,
    // A test's budget has to exceed RTL's async-util wait (5s, src/test/setup.ts),
    // or a slow findBy ends as a bare "Test timed out" instead of RTL's DOM dump.
    // Vitest's own default is also 5s, which a loaded machine overran (AMP #6210).
    testTimeout: 15_000,
  },
})
