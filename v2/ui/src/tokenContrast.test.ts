// Small-text tokens must clear WCAG AA (4.5:1) on every ground they sit on, in
// both themes. Lighthouse flagged --ink-3 (light) and the dark *-ink tokens on
// the session page (AMP #6367); this pins the token values so a retune can't
// quietly drop them back under the line.
import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'

// Read as text: vitest does not process CSS.
const css = readFileSync(resolve(process.cwd(), 'src/index.css'), 'utf8')

/** The custom properties declared in the first block that opens with `selector`. */
function tokens(selector: string): Record<string, string> {
  const start = css.indexOf(selector)
  if (start < 0) throw new Error(`no ${selector} block in index.css`)
  const body = css.slice(css.indexOf('{', start) + 1, css.indexOf('}', start))
  const out: Record<string, string> = {}
  for (const m of body.matchAll(/--([\w-]+):\s*(#[0-9A-Fa-f]{6})\b/g)) out[m[1]] = m[2]
  return out
}

function luminance(hex: string): number {
  const [r, g, b] = [1, 3, 5].map((i) => {
    const c = parseInt(hex.slice(i, i + 2), 16) / 255
    return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4
  })
  return 0.2126 * r + 0.7152 * g + 0.0722 * b
}

function ratio(a: string, b: string): number {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x)
  return (hi + 0.05) / (lo + 0.05)
}

const light = tokens(':root {')
const dark = tokens('.dark,\n[data-theme="dark"] {')
const GROUNDS = ['bg', 'surface', 'surface-2', 'surface-3']
// The dark needs-you bar is warning mixed into the surface (#2E2A23 measured).
const DARK_TINTS = ['#2E2A23']

describe('token contrast (WCAG AA small text)', () => {
  it.each(['ink', 'ink-2', 'ink-3'])('light --%s clears 4.5:1 on every light ground', (ink) => {
    for (const g of GROUNDS) expect(ratio(light[ink], light[g]), `${ink} on ${g}`).toBeGreaterThanOrEqual(4.5)
  })

  it.each(['ink', 'ink-2', 'ink-3', 'accent-ink', 'danger-ink', 'success-ink', 'warning-ink'])(
    'dark --%s clears 4.5:1 on every dark ground',
    (ink) => {
      for (const g of [...GROUNDS.map((k) => dark[k]), ...DARK_TINTS]) {
        expect(ratio(dark[ink], g), `${ink} on ${g}`).toBeGreaterThanOrEqual(4.5)
      }
    },
  )

  it('light *-ink tokens clear 4.5:1 on white surfaces', () => {
    for (const ink of ['accent-ink', 'danger-ink', 'success-ink', 'warning-ink']) {
      for (const g of ['surface', 'surface-2']) {
        expect(ratio(light[ink], light[g]), `${ink} on ${g}`).toBeGreaterThanOrEqual(4.5)
      }
    }
  })
})
