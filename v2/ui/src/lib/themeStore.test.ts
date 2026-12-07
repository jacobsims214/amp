import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { useThemeStore } from './themeStore'
import { THEME_COLOR } from './theme'

// A controllable prefers-color-scheme: flip() changes `matches` and fires 'change' like a browser.
function installMatchMedia(initialDark: boolean) {
  let dark = initialDark
  const listeners = new Set<(e: MediaQueryListEvent) => void>()
  window.matchMedia = ((query: string) => ({
    get matches() {
      return query.includes('dark') ? dark : !dark
    },
    media: query,
    onchange: null,
    addEventListener: (_: string, l: (e: MediaQueryListEvent) => void) => listeners.add(l),
    removeEventListener: (_: string, l: (e: MediaQueryListEvent) => void) => listeners.delete(l),
    addListener: () => {},
    removeListener: () => {},
    dispatchEvent: () => true,
  })) as unknown as typeof window.matchMedia
  return {
    flip(toDark: boolean) {
      dark = toDark
      listeners.forEach(l => l({ matches: toDark } as MediaQueryListEvent))
    },
    listenerCount: () => listeners.size,
  }
}

const html = document.documentElement
const metas = () =>
  Array.from(document.querySelectorAll<HTMLMetaElement>('meta[name="theme-color"]')).map(m => m.content)

describe('themeStore follows a live OS colour-scheme change (#6363)', () => {
  beforeEach(() => {
    // Drop the listener the store's rehydration may have attached to an earlier matchMedia.
    useThemeStore.getState().setMode('light')
    localStorage.clear()
    html.classList.remove('dark')
    delete html.dataset.theme
    document.head.innerHTML = `
      <meta name="theme-color" content="#FFFFFF" media="(prefers-color-scheme: light)" />
      <meta name="theme-color" content="#1A1C1F" media="(prefers-color-scheme: dark)" />`
  })

  afterEach(() => {
    // Leave no listener behind for the next test.
    useThemeStore.getState().setMode('light')
  })

  it("re-applies the theme on a change event in 'system' mode, without a reload", () => {
    const os = installMatchMedia(false)
    useThemeStore.getState().setMode('system')
    expect(html.dataset.theme).toBe('light')
    expect(os.listenerCount()).toBe(1)

    os.flip(true)
    expect(useThemeStore.getState().resolved).toBe('dark')
    expect(html.classList.contains('dark')).toBe(true)
    expect(html.dataset.theme).toBe('dark')
    expect(metas()).toEqual([THEME_COLOR.dark, THEME_COLOR.dark])

    os.flip(false)
    expect(useThemeStore.getState().resolved).toBe('light')
    expect(html.classList.contains('dark')).toBe(false)
    expect(metas()).toEqual([THEME_COLOR.light, THEME_COLOR.light])
  })

  it('init() in system mode subscribes once, however often it runs', () => {
    const os = installMatchMedia(true)
    useThemeStore.setState({ mode: 'system' })
    useThemeStore.getState().init()
    useThemeStore.getState().init()
    expect(os.listenerCount()).toBe(1)
    expect(html.dataset.theme).toBe('dark')
  })

  it.each(['light', 'dark'] as const)('explicit %s ignores OS changes and unsubscribes', mode => {
    const os = installMatchMedia(false)
    useThemeStore.getState().setMode('system')
    expect(os.listenerCount()).toBe(1)

    useThemeStore.getState().setMode(mode)
    expect(os.listenerCount()).toBe(0)
    os.flip(mode === 'light')
    os.flip(mode !== 'light')
    expect(useThemeStore.getState().resolved).toBe(mode)
    expect(html.dataset.theme).toBe(mode)
    // The status bar follows AMP's forced theme, not the OS.
    expect(metas()).toEqual([THEME_COLOR[mode], THEME_COLOR[mode]])
  })
})
