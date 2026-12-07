import { fireEvent, render, screen, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { describe, expect, it, vi } from 'vitest'
import { Composer, type ComposerProps } from './Composer'
import { MOCK_COMMANDS } from '../../remote/mock/mockRelay'

function renderComposer(props: Partial<ComposerProps> = {}) {
  const onSend = vi.fn(), onStop = vi.fn(), onSlash = vi.fn(), onLocal = vi.fn()
  const view = render(<Composer disabled={false} disabledReason={null} busy={false} online onSend={onSend} onStop={onStop}
    commands={MOCK_COMMANDS} onSlash={onSlash} onLocal={onLocal} host="jacobs-mbp" {...props} />)
  return { ...view, onSend, onStop, onSlash, onLocal, user: userEvent.setup(), box: screen.getByLabelText('Message') }
}
const optionNames = () => screen.queryAllByTestId('slash-option').map(o => o.textContent?.split(' ')[0].replace(/\[.*$/, ''))
const localNames = () => screen.queryAllByTestId('slash-local').map(o => o.querySelector('span')!.textContent)

describe('Composer: the / menu (#6267, protocol 5.9.1)', () => {
  it('opens on a leading / with the runnable commands and the terminal-only ones greyed with a reason', async () => {
    const { user, box } = renderComposer()
    expect(screen.queryByTestId('slash-menu')).toBeNull()
    await user.type(box, '/')
    const menu = screen.getByTestId('slash-menu')
    expect(within(menu).getByRole('listbox', { name: 'Commands' })).toBeInTheDocument()
    expect(within(menu).getByText('Runs on jacobs-mbp')).toBeInTheDocument()
    // The harness's list, then the two this page answers itself.
    expect(screen.getAllByTestId('slash-option')).toHaveLength(MOCK_COMMANDS.commands.length + 2)
    expect(within(menu).getByText("Only in the laptop's terminal")).toBeInTheDocument()
    const quit = screen.getAllByTestId('slash-local').find(o => o.textContent?.startsWith('/quit'))!
    expect(quit).toHaveAttribute('aria-disabled', 'true')
    expect(quit).toHaveTextContent('Use Disconnect here')
    // help, ?, stop and abort work here, so they are never listed as terminal-only.
    expect(localNames()).not.toContain('/help')
    expect(localNames()).not.toContain('/stop')
    expect(box).toHaveAttribute('aria-expanded', 'true')
  })

  it('filters as you type, and closes once arguments start or nothing matches', async () => {
    const { user, box } = renderComposer()
    await user.type(box, '/co')
    expect(optionNames()).toEqual(['/compact'])
    expect(localNames()).toEqual(['/connect', '/config'])
    await user.type(box, 'm')
    expect(optionNames()).toEqual(['/compact'])
    expect(localNames()).toEqual([])
    await user.type(box, 'pact ')
    expect(screen.queryByTestId('slash-menu')).toBeNull()
    await user.clear(box)
    await user.type(box, '/zzz')
    expect(screen.queryByTestId('slash-menu')).toBeNull()
  })

  it('arrow keys choose, Enter inserts, and Enter on the exact command sends it as slash', async () => {
    const { user, box, onSlash, onSend } = renderComposer()
    await user.type(box, '/')
    expect(screen.getAllByTestId('slash-option')[0]).toHaveAttribute('aria-selected', 'true')
    await user.keyboard('{ArrowDown}')
    const second = screen.getAllByTestId('slash-option')[1]
    expect(second).toHaveAttribute('aria-selected', 'true')
    expect(box).toHaveAttribute('aria-activedescendant', second.id)
    // /model takes an optional argument: inserted with a space, and the menu gives way to the arguments.
    await user.keyboard('{Enter}')
    expect(box).toHaveValue('/model ')
    expect(onSlash).not.toHaveBeenCalled()
    await user.type(box, 'anthropic/claude-sonnet-5{Enter}')
    expect(onSlash).toHaveBeenCalledWith({ name: 'model', args: 'anthropic/claude-sonnet-5' }, '/model anthropic/claude-sonnet-5')
    expect(onSend).not.toHaveBeenCalled()
    expect(box).toHaveValue('')

    // A command without arguments: Enter inserts it, a second Enter runs it.
    await user.type(box, '/us{Enter}')
    expect(box).toHaveValue('/usage')
    await user.keyboard('{Enter}')
    expect(onSlash).toHaveBeenLastCalledWith({ name: 'usage', args: null }, '/usage')
  })

  it('a tap inserts the command and keeps focus in the box', async () => {
    const { user, box } = renderComposer()
    await user.type(box, '/q')
    fireEvent.mouseDown(screen.getAllByTestId('slash-option').find(o => o.textContent?.startsWith('/questions'))!)
    expect(box).toHaveValue('/questions')
    expect(box).toHaveFocus()
  })

  it('Escape closes the menu and leaves the draft', async () => {
    const { user, box } = renderComposer()
    await user.type(box, '/co')
    await user.keyboard('{Escape}')
    expect(screen.queryByTestId('slash-menu')).toBeNull()
    expect(box).toHaveValue('/co')
    expect(box).toHaveAttribute('aria-expanded', 'false')
  })

  it('routes /stop to Stop and draws /help here, never sending either as slash', async () => {
    const { user, box, onStop, onSlash, onLocal } = renderComposer()
    await user.type(box, '/stop{Enter}')
    expect(onStop).toHaveBeenCalledTimes(1)
    await user.type(box, '/help{Enter}')
    expect(onLocal).toHaveBeenCalledTimes(1)
    const [text, output] = onLocal.mock.calls[0]
    expect(text).toBe('/help')
    expect(output).toContain('/compact [instructions]')
    expect(output).toContain("Only in the laptop's terminal: /connect")
    expect(onSlash).not.toHaveBeenCalled()
  })

  it('says a terminal-only or unknown command stays at the laptop, and offers to send it as text', async () => {
    const { user, box, onSend, onSlash } = renderComposer()
    await user.type(box, '/connect anthropic')
    await user.keyboard('{Enter}')
    expect(screen.getByTestId('slash-offer')).toHaveTextContent("/connect works only in the laptop's terminal.")
    expect(onSlash).not.toHaveBeenCalled()
    expect(box).toHaveValue('/connect anthropic')
    await user.click(screen.getByRole('button', { name: 'Send as text' }))
    expect(onSend).toHaveBeenCalledWith('/connect anthropic')

    await user.type(box, '/frobnicate{Enter}')
    expect(screen.getByTestId('slash-offer')).toHaveTextContent("The laptop doesn't run /frobnicate from here.")
  })

  it('says /mcp <action> works only at the laptop instead of "takes no argument" (#6342)', async () => {
    const commands = { ...MOCK_COMMANDS, commands: [...MOCK_COMMANDS.commands, { name: 'mcp', usage: '/mcp', summary: 'MCP server health', args: 'none' as const }] }
    const { user, box, onSlash } = renderComposer({ commands })
    await user.type(box, '/mcp restart foo')
    await user.keyboard('{Enter}')
    expect(screen.getByTestId('slash-offer')).toHaveTextContent("/mcp works only in the laptop's terminal. Its actions start or trust servers on the laptop.")
    expect(screen.queryByText(/takes no argument/)).not.toBeInTheDocument()
    expect(onSlash).not.toHaveBeenCalled()
  })

  it('reports a bad argument form instead of sending', async () => {
    const { user, box, onSlash } = renderComposer()
    await user.type(box, '/usage now')
    await user.keyboard('{Enter}')
    expect(screen.getByRole('alert')).toHaveTextContent('/usage takes no argument.')
    expect(onSlash).not.toHaveBeenCalled()
  })
})

describe('Composer: plain text is unaffected (#6267)', () => {
  it('sends a plain message as a prompt, with no menu', async () => {
    const { user, box, onSend, onSlash } = renderComposer()
    await user.type(box, 'run the tests{Enter}')
    expect(onSend).toHaveBeenCalledWith('run the tests')
    expect(onSlash).not.toHaveBeenCalled()
    expect(screen.queryByTestId('slash-menu')).toBeNull()
  })

  it('sends /… as prompt text when the harness has no slash (commands null), as before', async () => {
    const { user, box, onSend, onSlash } = renderComposer({ commands: null })
    await user.type(box, '/compact')
    expect(screen.queryByTestId('slash-menu')).toBeNull()
    expect(box).not.toHaveAttribute('role', 'combobox')
    await user.keyboard('{Enter}')
    expect(onSend).toHaveBeenCalledWith('/compact')
    expect(onSlash).not.toHaveBeenCalled()
  })

  it('a command reads Run, not Queue, while the agent is busy (slash commands are never queued)', async () => {
    const { user, box } = renderComposer({ busy: true })
    expect(screen.getByRole('button', { name: 'Queue' })).toBeInTheDocument()
    await user.type(box, '/usage')
    expect(screen.getByRole('button', { name: 'Run' })).toBeInTheDocument()
    expect(screen.queryByTestId('composer-reason')).toBeNull()
  })

  it('says you can write while history loads', () => {
    renderComposer({ historyLoading: true })
    expect(screen.getByTestId('composer-reason')).toHaveTextContent('You can write while history loads.')
    expect(screen.getByLabelText('Message')).toBeEnabled()
  })
})

describe('Composer: a held box keeps its draft (#6366, mockup 238 v1 "Reconnecting")', () => {
  it('keeps the typed draft while disabled and sends it once enabled again', async () => {
    const { user, box, onSend, rerender } = renderComposer({ commands: null })
    await user.type(box, 'Also add a test for the ring expiry')
    const held = 'Reconnecting to AMP… your draft is kept; send it once the link is back.'
    rerender(<Composer disabled disabledReason={held} busy={false} online onSend={onSend} onStop={vi.fn()} />)
    expect(box).toBeDisabled()
    expect(box).toHaveValue('Also add a test for the ring expiry')
    expect(screen.getByRole('button', { name: 'Send' })).toBeDisabled()
    expect(screen.getByTestId('composer-reason')).toHaveTextContent(held)
    fireEvent.submit(box.closest('form')!)
    // Submitting a held box sends nothing and keeps the draft.
    expect(box).toHaveValue('Also add a test for the ring expiry')
    rerender(<Composer disabled={false} disabledReason={null} busy={false} online onSend={onSend} onStop={vi.fn()} />)
    expect(box).toHaveValue('Also add a test for the ring expiry')
    await user.type(box, '{Enter}')
    expect(onSend).toHaveBeenCalledTimes(1)
    expect(onSend).toHaveBeenCalledWith('Also add a test for the ring expiry')
    expect(box).toHaveValue('')
  })
})
