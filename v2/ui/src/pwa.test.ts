import { afterEach, describe, expect, it, vi } from 'vitest'
import { screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'

vi.mock('virtual:pwa-register', () => ({ registerSW: vi.fn(() => vi.fn()) }))

import { registerSW } from 'virtual:pwa-register'
import { registerPwa, showUpdatePrompt } from './pwa'
import { OFFLINE_SHELL, offlineShell, pwaWorkbox } from '../vite.config'

afterEach(() => { document.body.replaceChildren() })

describe('showUpdatePrompt (AMP #6252)', () => {
  it('offers Reload, which runs the update once', async () => {
    const onReload = vi.fn()
    showUpdatePrompt(onReload)
    expect(screen.getByRole('status')).toHaveTextContent('A new version of AMP is available')
    const reload = screen.getByRole('button', { name: 'Reload' })
    await userEvent.click(reload)
    expect(onReload).toHaveBeenCalledTimes(1)
    expect(screen.getByRole('button', { name: 'Reloading…' })).toBeDisabled()
  })

  it('Later dismisses it, and a second update replaces rather than stacks', async () => {
    showUpdatePrompt(vi.fn())
    showUpdatePrompt(vi.fn())
    expect(screen.getAllByRole('status')).toHaveLength(1)
    await userEvent.click(screen.getByRole('button', { name: 'Later' }))
    expect(screen.queryByRole('status')).toBeNull()
  })
})

describe('registerPwa', () => {
  it('does nothing outside a production build (vitest runs as dev)', () => {
    registerPwa()
    expect(registerSW).not.toHaveBeenCalled()
  })
})

// The worker's precache must never answer a navigation (AMP #6328). Workbox's precache route
// runs before the NetworkOnly shell route and maps "/" to a precached index.html and "/x" to
// "/x.html", cache-first, so with index.html precached "/" never reached oauth2-proxy.
describe('service worker precache (AMP #6328)', () => {
  it('precaches no index.html, so "/" and other directory URLs reach the network', () => {
    expect(pwaWorkbox.globIgnores).toContain('index.html')
    expect(pwaWorkbox).not.toHaveProperty('directoryIndex')
    expect(pwaWorkbox.navigateFallback).toBeNull()
  })

  it('falls back offline to the shell copy, a URL no navigation route matches', () => {
    const [route] = pwaWorkbox.runtimeCaching
    expect(route.handler).toBe('NetworkOnly')
    expect(route.options.precacheFallback.fallbackURL).toBe(`/${OFFLINE_SHELL}`)
    const request = { mode: 'navigate' } as Request
    expect(route.urlPattern({ request, url: new URL('https://amp.example/') })).toBe(true)
    expect(route.urlPattern({ request, url: new URL(`https://amp.example/${OFFLINE_SHELL}`) })).toBe(false)
  })

  it('emits the shell copy with the built index.html bytes', () => {
    const emitFile = vi.fn()
    const plugin = offlineShell()
    const hook = plugin.generateBundle as (this: unknown, o: unknown, b: unknown) => void
    hook.call({ emitFile, error: (m: string) => { throw new Error(m) } }, {}, {
      'index.html': { type: 'asset', fileName: 'index.html', source: '<html>shell</html>' },
    })
    expect(emitFile).toHaveBeenCalledWith({ type: 'asset', fileName: OFFLINE_SHELL, source: '<html>shell</html>' })
    expect(() => hook.call({ emitFile, error: (m: string) => { throw new Error(m) } }, {}, {})).toThrow(/no index.html/)
  })
})
