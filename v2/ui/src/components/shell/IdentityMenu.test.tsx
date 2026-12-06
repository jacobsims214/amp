import { render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { MemoryRouter } from 'react-router-dom'
import { describe, expect, it } from 'vitest'
import { IdentityMenu } from './IdentityMenu'
import type { Me } from '../../types'

const local: Me = { subject: 'local-dev', email: 'local-dev@amp.local', name: 'Local Dev', roles: ['admin'], user_id: 1, local_dev: true }
const person: Me = { subject: 'oidc|1', email: 'jo@x.io', name: 'Jo', roles: [], user_id: 7 }
const noUser: Me = { subject: 'oidc|2', email: 'sam@x.io', name: 'Sam', roles: [] }

const open = async (me: Me) => {
  render(<MemoryRouter><IdentityMenu me={me} roleLabel="admin" /></MemoryRouter>)
  const button = screen.getByRole('button', { name: /Account:/ })
  expect(button).toHaveAttribute('aria-expanded', 'false')
  await userEvent.click(button)
  expect(button).toHaveAttribute('aria-expanded', 'true')
  return screen.getByRole('group', { name: 'Your account' })
}

describe('IdentityMenu (#124)', () => {
  it('local mode: identity details and "sign-in is off", no Sign in or Sign out', async () => {
    const menu = await open(local)
    expect(menu).toHaveTextContent('local-dev@amp.local')
    expect(menu).toHaveTextContent('Local mode — sign-in is off')
    expect(screen.queryByRole('link', { name: /Sign (in|out)/ })).toBeNull()
    expect(screen.getByRole('link', { name: /Agents & tokens/ })).toHaveAttribute('href', '/access')
  })
  it('signed in: Sign out', async () => {
    await open(person)
    expect(screen.getByRole('link', { name: /Sign out/ })).toHaveAttribute('href', '/oauth2/sign_out?rd=%2F')
    expect(screen.queryByText(/sign-in is off/)).toBeNull()
  })
  it('sign-in on but no AMP user: Sign in', async () => {
    await open(noUser)
    expect(screen.getByRole('link', { name: /Sign in/ }).getAttribute('href')).toMatch(/^\/oauth2\/start\?rd=/)
  })
  it('Escape closes it', async () => {
    await open(local)
    await userEvent.keyboard('{Escape}')
    expect(screen.queryByRole('group', { name: 'Your account' })).toBeNull()
  })
})

// The collapsed rail (72px, overflow-x-hidden) used to crush the menu to
// ~56px. Collapsed, it is portalled to <body> at a fixed 224px (w-56) (#6171),
// and focus moves into it on open and back to the button on close (#6172).
describe('IdentityMenu collapsed rail (#6171, #6172)', () => {
  const renderRail = (collapsed = true) => {
    render(
      <MemoryRouter>
        <aside data-testid="rail" className="w-[72px] overflow-x-hidden">
          <IdentityMenu me={person} roleLabel="member" collapsed={collapsed} />
        </aside>
        <button type="button">Elsewhere</button>
      </MemoryRouter>,
    )
    return screen.getByRole('button', { name: /Account:/ })
  }
  const menu = () => screen.queryByRole('group', { name: 'Your account' })

  it('renders the menu outside the sidebar, fixed at full width', async () => {
    const button = renderRail()
    await userEvent.click(button)
    const m = menu()!
    expect(screen.getByTestId('rail')).not.toContainElement(m)
    expect(m.parentElement).toBe(document.body)
    expect(m).toHaveClass('fixed', 'w-56')
    expect(m).not.toHaveClass('left-2', 'right-2')
    expect(m.style.visibility).not.toBe('hidden')
    expect(button).toHaveAttribute('aria-controls', m.id)
  })

  it('a click inside the menu keeps it open', async () => {
    await userEvent.click(renderRail())
    await userEvent.click(screen.getByText('jo@x.io'))
    expect(menu()).not.toBeNull()
  })

  it('moves focus to the first item on open and wraps Tab inside the menu', async () => {
    await userEvent.click(renderRail())
    const tokens = screen.getByRole('link', { name: /Agents & tokens/ })
    const signOut = screen.getByRole('link', { name: /Sign out/ })
    expect(tokens).toHaveFocus()
    await userEvent.tab()
    expect(signOut).toHaveFocus()
    await userEvent.tab()
    expect(tokens).toHaveFocus()
    await userEvent.tab({ shift: true })
    expect(signOut).toHaveFocus()
  })

  it('Escape closes it and returns focus to the button', async () => {
    const button = renderRail()
    await userEvent.click(button)
    await userEvent.keyboard('{Escape}')
    expect(menu()).toBeNull()
    expect(button).toHaveFocus()
  })

  it('an outside click on blank page closes it and returns focus to the button', async () => {
    const button = renderRail()
    await userEvent.click(button)
    await userEvent.click(document.body)
    expect(menu()).toBeNull()
    expect(button).toHaveFocus()
  })

  it('an outside click on another focusable element closes it and leaves focus there', async () => {
    const button = renderRail()
    await userEvent.click(button)
    const elsewhere = screen.getByRole('button', { name: 'Elsewhere' })
    await userEvent.click(elsewhere)
    expect(menu()).toBeNull()
    expect(elsewhere).toHaveFocus()
    expect(button).not.toHaveFocus()
  })

  it('choosing an item closes it and returns focus to the button', async () => {
    const button = renderRail()
    await userEvent.click(button)
    await userEvent.click(screen.getByRole('link', { name: /Agents & tokens/ }))
    expect(menu()).toBeNull()
    expect(button).toHaveFocus()
  })

  it('clicking the button again closes it with focus on the button', async () => {
    const button = renderRail()
    await userEvent.click(button)
    await userEvent.click(button)
    expect(menu()).toBeNull()
    expect(button).toHaveFocus()
  })

  it('expanded: the menu stays in place in the sidebar and focus is not moved', async () => {
    const button = renderRail(false)
    await userEvent.click(button)
    const m = menu()!
    expect(screen.getByTestId('rail')).toContainElement(m)
    expect(m).toHaveClass('absolute', 'bottom-full', 'left-2', 'right-2')
    expect(m).not.toHaveClass('fixed')
    expect(m).not.toHaveAttribute('style')
    expect(m).not.toHaveAttribute('tabindex')
    expect(button).toHaveFocus()
    await userEvent.click(document.body)
    expect(menu()).toBeNull()
  })
})
