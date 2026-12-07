// Tailwind's `dark:` variant must follow the theme AMP applies (`.dark` on <html>, set by
// applyTheme in src/lib/theme.ts), not the device's prefers-color-scheme. Otherwise forcing
// Dark or Light in AMP's setting leaves `dark:` utilities disagreeing with the token-styled
// rest of the page (AMP #6369). This compiles the real index.css with Tailwind and checks
// what `dark:` turns into.
// @vitest-environment node
import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, resolve } from 'node:path'
import { compile } from 'tailwindcss'

const require = createRequire(import.meta.url)
const tailwindDir = dirname(require.resolve('tailwindcss/package.json'))

async function build(candidates: string[]): Promise<string> {
  const css = readFileSync(resolve(process.cwd(), 'src/index.css'), 'utf8')
  const compiler = await compile(css, {
    base: resolve(process.cwd(), 'src'),
    loadStylesheet: async (id: string, base: string) => {
      const path = id === 'tailwindcss' ? resolve(tailwindDir, 'index.css') : resolve(base, id)
      return { path, base: dirname(path), content: readFileSync(path, 'utf8') }
    },
  })
  return compiler.build(candidates)
}

describe('dark: variant', () => {
  it('is scoped to the .dark class AMP puts on <html>, not the OS media query', async () => {
    const out = await build(['dark:bg-black'])
    const rule = out.slice(out.indexOf('.dark\\:bg-black'))
    expect(rule).toMatch(/^\.dark\\:bg-black\s*\{\s*&:where\(\.dark, \.dark \*\)/)
    expect(rule.slice(0, rule.indexOf('}'))).not.toContain('prefers-color-scheme')
    expect(out).not.toMatch(/prefers-color-scheme:\s*dark\)\s*\{\s*\.dark\\:bg-black/)
  })
})
