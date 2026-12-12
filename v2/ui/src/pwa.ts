/// <reference types="vite-plugin-pwa/vanillajs" />
/**
 * Service worker registration and the "new version" prompt (AMP #6252).
 *
 * vite-plugin-pwa (vite.config.ts) generates dist/sw.js with Workbox. The worker precaches
 * the hashed app shell (index.html, JS, CSS, icons) and, when the network fails, answers app
 * navigations with the cached index.html (pwaRoutes.ts). It never handles /api, so JSON, the
 * SSE streams and uploads always go straight to the network.
 *
 * A new deploy ships a new sw.js. The browser installs it and holds it in "waiting". This
 * module then shows a small prompt. Reload activates the new worker and reloads the page;
 * Later leaves the old version running until every AMP tab is closed.
 *
 * The worker is never registered from /sessions/. That page enforces Trusted Types with
 * `trusted-types 'none'`, so `serviceWorker.register('<string>')` throws there. A worker
 * registered from any other page still covers it (scope `/`), and it never answers
 * /sessions/ navigations, so that page keeps nginx's strict CSP.
 */
import { registerSW } from 'virtual:pwa-register'

/** Check for a new deploy this often in a tab left open (the browser also checks on navigation). */
const UPDATE_CHECK_MS = 60 * 60 * 1000

const PROMPT_ID = 'amp-pwa-prompt'

export function registerPwa(): void {
  if (!import.meta.env.PROD) return
  if (!('serviceWorker' in navigator)) return
  if (window.location.pathname.startsWith('/sessions/')) return

  const updateSW = registerSW({
    onNeedRefresh() {
      showUpdatePrompt(() => { void updateSW(true) })
    },
    onRegisteredSW(_url, registration) {
      if (!registration) return
      void navigator.serviceWorker.ready.then(turnOffNavigationPreload)
      setInterval(() => {
        if (navigator.onLine && registration.installing == null) void registration.update().catch(() => {})
      }, UPDATE_CHECK_MS)
    },
    onRegisterError(err) {
      // An unregistered worker only costs offline support; the app works without it.
      console.warn('AMP: service worker registration failed', err)
    },
  })

  watchConnectivity()
}

/**
 * Turn navigation preload off on the registration. The first worker turned it on, and the
 * setting belongs to the registration, not the worker: a new worker built without it
 * (vite.config.ts) leaves it on. With it on, Chrome sent each sign-in navigation (/oauth2/*,
 * /dex/*) twice and sign-in ended on a 500. Needs an active worker; failing only costs nothing.
 */
export async function turnOffNavigationPreload(registration: ServiceWorkerRegistration): Promise<void> {
  try {
    const preload = registration.navigationPreload
    if (preload && (await preload.getState()).enabled) await preload.disable()
  } catch { /* no active worker yet, or no navigation preload in this browser */ }
}

/**
 * The "update available" prompt. It is built with plain DOM calls (no innerHTML), so it works
 * under either CSP. role=status announces it without moving focus.
 */
export function showUpdatePrompt(onReload: () => void): HTMLElement {
  document.getElementById(PROMPT_ID)?.remove()
  const box = el('div', 'amp-panel fixed z-50 bottom-4 right-4 left-4 sm:left-auto sm:max-w-[22rem] px-4 py-3 grid gap-2 shadow-lg border-l-[3px]')
  box.id = PROMPT_ID
  box.setAttribute('role', 'status')
  box.style.borderLeftColor = 'var(--link)'

  const text = el('p', 'm-0 text-[13.5px] text-ink leading-normal')
  text.textContent = 'A new version of AMP is available. Reload to use it.'

  const actions = el('div', 'flex items-center gap-2')
  const reload = el('button', 'amp-btn amp-btn-primary amp-btn-sm')
  reload.setAttribute('type', 'button')
  reload.textContent = 'Reload'
  reload.addEventListener('click', () => {
    reload.setAttribute('disabled', '')
    reload.textContent = 'Reloading…'
    onReload()
  })
  const later = el('button', 'amp-btn amp-btn-sm')
  later.setAttribute('type', 'button')
  later.textContent = 'Later'
  later.addEventListener('click', () => box.remove())

  actions.append(reload, later)
  box.append(text, actions)
  document.body.append(box)
  return box
}

const OFFLINE_ID = 'amp-pwa-offline'

/** A one-line notice while the browser reports no network. Cached pages still open; data won't load. */
function watchConnectivity(): void {
  const sync = () => {
    const shown = document.getElementById(OFFLINE_ID)
    if (navigator.onLine) { shown?.remove(); return }
    if (shown) return
    const note = el('div', 'fixed z-50 top-0 inset-x-0 px-4 py-1.5 text-center text-[12.5px] text-on-ink')
    note.id = OFFLINE_ID
    note.setAttribute('role', 'status')
    note.style.background = 'var(--ink-2)'
    note.textContent = "You're offline. AMP can't load or save anything until you reconnect."
    document.body.append(note)
  }
  window.addEventListener('online', sync)
  window.addEventListener('offline', sync)
  sync()
}

function el<K extends keyof HTMLElementTagNameMap>(tag: K, className: string): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag)
  node.className = className
  return node
}
