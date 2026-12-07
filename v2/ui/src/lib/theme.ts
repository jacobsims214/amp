// Theme state: light / dark / system, persisted to localStorage.
// The resolved theme is applied as `dark` class on <html> for Tailwind v4,
// and as `data-theme` for CSS custom-property overrides in index.css.

export type ThemeMode = 'light' | 'dark' | 'system'

const STORAGE_KEY = 'amp-theme'

export function readSavedTheme(): ThemeMode {
  const raw = typeof window !== 'undefined' ? window.localStorage.getItem(STORAGE_KEY) : null
  if (raw === 'light' || raw === 'dark' || raw === 'system') return raw
  return 'system'
}

export function saveTheme(theme: ThemeMode): void {
  if (typeof window === 'undefined') return
  window.localStorage.setItem(STORAGE_KEY, theme)
}

const DARK_QUERY = '(prefers-color-scheme: dark)'

// The installed PWA's status bar colour (theme-color) is the header surface, so the status bar
// and the header read as one band. Keep these in step with --surface in index.css and the
// theme-color metas in index.html (AMP #6250).
export const THEME_COLOR = { light: '#FFFFFF', dark: '#1A1C1F' } as const

export function resolveTheme(theme: ThemeMode): 'light' | 'dark' {
  if (theme === 'light') return 'light'
  if (theme === 'dark') return 'dark'
  if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return 'light'
  return window.matchMedia(DARK_QUERY).matches ? 'dark' : 'light'
}

export function applyTheme(theme: ThemeMode): void {
  const resolved = resolveTheme(theme)
  const html = document.documentElement
  html.classList.toggle('dark', resolved === 'dark')
  html.dataset.theme = resolved
  // index.html ships two theme-color metas split by prefers-color-scheme. Give both the resolved
  // colour so the status bar follows AMP's theme, also when it is forced against the OS (#6363).
  document.querySelectorAll<HTMLMetaElement>('meta[name="theme-color"]').forEach(meta => {
    meta.content = THEME_COLOR[resolved]
  })
}

/**
 * Calls onChange whenever the OS/browser colour scheme flips (AMP #6363), so 'system' mode
 * follows a live change, e.g. a phone's automatic dark mode at sunset, without a reload.
 * Returns the unsubscribe function.
 */
export function watchSystemTheme(onChange: () => void): () => void {
  if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return () => {}
  const mql = window.matchMedia(DARK_QUERY)
  const listener = () => onChange()
  if (typeof mql.addEventListener === 'function') {
    mql.addEventListener('change', listener)
    return () => mql.removeEventListener('change', listener)
  }
  // Safari < 14 only has the deprecated MediaQueryList.addListener.
  mql.addListener?.(listener)
  return () => mql.removeListener?.(listener)
}
