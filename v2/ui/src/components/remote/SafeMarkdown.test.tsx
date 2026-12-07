import { render, screen } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { SafeMarkdown } from './SafeMarkdown'
import { safeUrl } from '../../lib/safeUrl'

describe('SafeMarkdown (R-M10, T-UI-4)', () => {
  it('never renders raw HTML as elements', () => {
    const { container } = render(<SafeMarkdown>{'hi <img src="https://attacker.example/x.png" onerror="alert(1)"> <script>alert(2)</script> <iframe src="https://x.example"></iframe> <b onclick="x()">bold</b>'}</SafeMarkdown>)
    for (const tag of ['img', 'script', 'iframe', 'b']) expect(container.querySelector(tag)).toBeNull()
    expect(container.querySelector('[onerror],[onclick]')).toBeNull()
    // Shown as text, so the reader still sees what the agent wrote.
    expect(container.textContent).toContain('<script>alert(2)</script>')
  })

  it('never loads Markdown images; shows a placeholder with the URL', () => {
    const { container } = render(<SafeMarkdown>{'![chart](https://attacker.example/pixel.png?d=secret)'}</SafeMarkdown>)
    expect(container.querySelector('img')).toBeNull()
    expect(container.querySelector('[data-blocked-image]')).not.toBeNull()
    expect(container.textContent).toContain('https://attacker.example/pixel.png?d=secret')
  })

  it('shows the full URL of every link and opens it safely', () => {
    render(<SafeMarkdown>{'See [the docs](https://evil.example/login?next=amp) and https://amp.example/x'}</SafeMarkdown>)
    const links = screen.getAllByRole('link')
    expect(links).toHaveLength(2)
    expect(links[0]).toHaveAttribute('href', 'https://evil.example/login?next=amp')
    expect(links[0]).toHaveTextContent('the docs (https://evil.example/login?next=amp)')
    expect(links[1]).toHaveTextContent('https://amp.example/x')
    for (const a of links) {
      expect(a).toHaveAttribute('target', '_blank')
      expect(a.getAttribute('rel')).toContain('noopener')
      expect(a.getAttribute('rel')).toContain('noreferrer')
    }
  })

  it('drops javascript: and data: links', () => {
    const { container } = render(<SafeMarkdown>{'[click](javascript:alert(1)) [d](data:text/html,<b>x</b>)'}</SafeMarkdown>)
    expect(container.querySelector('a')).toBeNull()
    expect(container.textContent).toContain('click')
  })

  it('safeUrl keeps only http(s) and mailto', () => {
    expect(safeUrl('https://a.example')).toBe('https://a.example')
    expect(safeUrl('mailto:x@y.z')).toBe('mailto:x@y.z')
    expect(safeUrl(' JavaScript:alert(1)')).toBe('')
    expect(safeUrl('data:image/png;base64,AAA')).toBe('')
    expect(safeUrl('/relative')).toBe('')
  })

  it('keeps single newlines as line breaks, like the terminal (#2396)', () => {
    const { container } = render(<SafeMarkdown>{'Counting:\n1\n2\n3'}</SafeMarkdown>)
    const p = container.querySelector('p')!
    expect(container.querySelectorAll('p')).toHaveLength(1)
    expect(p.querySelectorAll('br')).toHaveLength(3)
    expect(p.innerHTML.replace(/\n/g, '')).toBe('Counting:<br>1<br>2<br>3')
    // A blank line still starts a new paragraph.
    expect(render(<SafeMarkdown>{'one\n\ntwo'}</SafeMarkdown>).container.querySelectorAll('p')).toHaveLength(2)
  })

  it('leaves code blocks, inline code and tables alone', () => {
    const md = 'Run:\n```sh\nmake check\nmake test\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\nuse `x` and\n`y`'
    const { container } = render(<SafeMarkdown>{md}</SafeMarkdown>)
    const pre = container.querySelector('pre')!
    expect(pre.textContent).toBe('make check\nmake test\n')
    expect(pre.querySelector('br')).toBeNull()
    expect(container.querySelectorAll('tbody tr')).toHaveLength(2)
    expect(container.querySelector('table br')).toBeNull()
    const last = [...container.querySelectorAll('p')].at(-1)!
    expect(last.querySelectorAll('code')).toHaveLength(2)
    expect(last.querySelectorAll('br')).toHaveLength(1)
    // Lists stay lists.
    const list = render(<SafeMarkdown>{'- a\n- b'}</SafeMarkdown>).container
    expect(list.querySelectorAll('li')).toHaveLength(2)
    expect(list.querySelector('br')).toBeNull()
  })

  it('numbers headings from h2 under the page h1, never skipping a level (#6368)', () => {
    const levels = (md: string) => [...render(<SafeMarkdown>{md}</SafeMarkdown>).container.querySelectorAll('h1,h2,h3,h4,h5,h6')]
      .map(h => [h.tagName, h.textContent])
    // An agent's usual "##" is the message's top heading: h2, not h3 or h4.
    expect(levels('## Plan\n\ntext\n\n### Step')).toEqual([['H2', 'Plan'], ['H3', 'Step']])
    // "#" through "###" keep their order, one level apart.
    expect(levels('# A\n\n## B\n\n### C')).toEqual([['H2', 'A'], ['H3', 'B'], ['H4', 'C']])
    // A skip in the source is closed up.
    expect(levels('## A\n\n#### B\n\n## C')).toEqual([['H2', 'A'], ['H3', 'B'], ['H2', 'C']])
    // Six source levels fit under h2-h6: the deepest two share h6.
    expect(levels('# 1\n\n## 2\n\n### 3\n\n#### 4\n\n##### 5\n\n###### 6').map(l => l[0]))
      .toEqual(['H2', 'H3', 'H4', 'H5', 'H6', 'H6'])
    expect(levels('#### Only')).toEqual([['H2', 'Only']])
  })
})
