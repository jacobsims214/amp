import { afterEach, describe, expect, it, vi } from 'vitest'
import { screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'

vi.mock('virtual:pwa-register', () => ({ registerSW: vi.fn(() => vi.fn()) }))

import { registerSW } from 'virtual:pwa-register'
import { registerPwa, showUpdatePrompt } from './pwa'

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
