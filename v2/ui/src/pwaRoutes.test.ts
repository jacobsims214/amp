import { describe, expect, it } from 'vitest'
import { isShellNavigation } from './pwaRoutes'

const nav = (path: string, mode: RequestMode = 'navigate') =>
  isShellNavigation({ request: { mode } as Request, url: new URL(path, 'https://amp.example') })

describe('isShellNavigation (AMP #6252)', () => {
  it.each([
    '/', '/p/2', '/p/2/board?x=1', '/sessions', '/t/AMP-V2-6252', '/settings/devices',
  ])('serves the cached shell for app page %s when offline', path => {
    expect(nav(path)).toBe(true)
  })

  it.each([
    '/api', '/api/projects', '/api/events/stream', '/api/sessions/abc/stream',
    '/api/receipt-uploads/x', '/api/artifact-uploads/y',
    '/oauth2/start?rd=%2F', '/oauth2/callback', '/oauth2/sign_out',
    '/mcp', '/mcp/', '/dex/auth', '/login',
    '/sessions/abc', '/sessions/',
    '/home', '/home/', '/home/harness/',
    '/sw.js', '/manifest.webmanifest', '/icons/icon-192.png', '/assets/index-abc.js',
  ])('leaves %s to the network', path => {
    expect(nav(path)).toBe(false)
  })

  it.each(['cors', 'same-origin', 'no-cors'] as RequestMode[])('ignores %s requests (fetch, EventSource)', mode => {
    expect(nav('/', mode)).toBe(false)
    expect(nav('/api/events/stream', mode)).toBe(false)
  })

  it('stays self-contained, since Workbox copies its source text into sw.js', () => {
    // Fails if someone pulls a helper or constant out of the function body.
    const fn = new Function(`return (${isShellNavigation.toString()})`)() as typeof isShellNavigation
    expect(fn({ request: { mode: 'navigate' } as Request, url: new URL('https://a.example/p/1') })).toBe(true)
    expect(fn({ request: { mode: 'navigate' } as Request, url: new URL('https://a.example/oauth2/start') })).toBe(false)
  })
})
