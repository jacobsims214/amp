import { create } from 'zustand'
import { persist } from 'zustand/middleware'
import { applyTheme, resolveTheme, watchSystemTheme, type ThemeMode } from './theme'

interface ThemeState {
  mode: ThemeMode
  resolved: 'light' | 'dark'
  setMode: (mode: ThemeMode) => void
  init: () => void
}

// The OS colour-scheme listener, held only while the mode is 'system' (AMP #6363).
let stopWatching: (() => void) | null = null

export const useThemeStore = create<ThemeState>()(
  persist(
    (set, get) => {
      const apply = (mode: ThemeMode) => {
        set({ resolved: resolveTheme(mode) })
        applyTheme(mode)
      }
      // Follow live OS changes in 'system' mode; explicit light/dark ignore them.
      const syncWatcher = (mode: ThemeMode) => {
        if (mode !== 'system') {
          stopWatching?.()
          stopWatching = null
        } else if (!stopWatching) {
          stopWatching = watchSystemTheme(() => {
            if (get().mode === 'system') apply('system')
          })
        }
      }
      return {
        mode: 'system',
        resolved: 'light',
        setMode(mode) {
          set({ mode })
          apply(mode)
          syncWatcher(mode)
        },
        init() {
          const { mode } = get()
          apply(mode)
          syncWatcher(mode)
        },
      }
    },
    {
      name: 'amp-theme',
      // Only persist the mode; resolved is computed on hydration.
      partialize: state => ({ mode: state.mode }),
      onRehydrateStorage: () => state => {
        if (state) state.init()
      },
    }
  )
)
