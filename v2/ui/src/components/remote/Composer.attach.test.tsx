import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { describe, expect, it, vi } from 'vitest'
import { Composer, type ComposerProps } from './Composer'
import { UploadAbortedError, type AttachFile, type UploadProgress } from '../../remote/transport'
import { UploadFailedError, type AttachApi } from '../../remote/useRemoteSession'

/** An AttachApi whose uploads the test finishes by hand. */
function fakeAttach() {
  const calls: { file: AttachFile; upload_id: string; signal?: AbortSignal; onProgress?: (p: UploadProgress) => void
    resolve: () => void; reject: (e: Error) => void }[] = []
  const api: AttachApi = {
    upload: vi.fn((file, opts) => new Promise<void>((resolve, reject) => {
      calls.push({ file, ...opts, resolve, reject })
      opts.signal?.addEventListener('abort', () => reject(new UploadAbortedError(opts.upload_id)))
    })),
    cancel: vi.fn(),
  }
  return { api, calls }
}

function renderComposer(props: Partial<ComposerProps> = {}) {
  const onSend = vi.fn(), onStop = vi.fn()
  const view = render(<Composer disabled={false} disabledReason={null} busy={false} online onSend={onSend} onStop={onStop} {...props} />)
  return { ...view, onSend, onStop, user: userEvent.setup(), box: screen.getByLabelText('Message') }
}

const file = (name: string, bytes = 5, type = 'text/plain') => new File([new Uint8Array(bytes).fill(65)], name, { type })
/** A file that claims to be over 10 MiB without allocating it. */
function bigFile(name: string) {
  const f = file(name)
  Object.defineProperty(f, 'size', { value: 10_485_761 })
  return f
}
const chips = () => screen.queryAllByTestId('attachment-chip')
const input = () => screen.getByTestId('attach-input') as HTMLInputElement

describe('Composer: attachments (#6270, protocol 5.9.5)', () => {
  it('shows no clip button, and leaves paste alone, when the harness does not advertise attach', () => {
    const { box } = renderComposer({ attach: null })
    expect(screen.queryByRole('button', { name: 'Attach files or photos' })).toBeNull()
    const ev = fireEvent.paste(box, { clipboardData: { files: [file('a.txt')], types: ['Files'] } })
    expect(ev).toBe(true) // not prevented
    expect(chips()).toHaveLength(0)
  })

  it('the picker uploads the chosen file with progress, and Send names it in the prompt', async () => {
    const { api, calls } = fakeAttach()
    const { user, box, onSend } = renderComposer({ attach: api })
    await user.upload(input(), file('notes.txt', 40))
    await waitFor(() => expect(calls).toHaveLength(1))
    expect(calls[0].file).toMatchObject({ name: 'notes.txt', mime: 'text/plain' })
    expect(Array.from(calls[0].file.bytes)).toEqual(new Array(40).fill(65))
    expect(chips()[0]).toHaveAttribute('data-status', 'uploading')
    expect(screen.getByTestId('composer-reason')).toHaveTextContent('Uploading 1 file — Send waits for it.')

    act(() => calls[0].onProgress?.({ upload_id: calls[0].upload_id, sent_bytes: 10, size: 40, chunk: 1, chunks: 4 }))
    expect(chips()[0]).toHaveTextContent('25%')

    // Send waits while it uploads.
    await user.type(box, 'look{Enter}')
    expect(onSend).not.toHaveBeenCalled()
    expect(screen.getByRole('alert')).toHaveTextContent('Wait for the files to finish uploading.')

    await act(async () => calls[0].resolve())
    expect(chips()[0]).toHaveAttribute('data-status', 'ready')
    expect(chips()[0]).toHaveTextContent('ready')
    await user.type(box, '{Enter}')
    expect(onSend).toHaveBeenCalledWith('look', [{ upload_id: calls[0].upload_id, name: 'notes.txt' }])
    expect(chips()).toHaveLength(0)
  })

  it('a pasted image uploads, and a prompt with files may have no text', async () => {
    const { api, calls } = fakeAttach()
    const { user, box, onSend } = renderComposer({ attach: api })
    const img = new File([new Uint8Array([137, 80, 78, 71])], '', { type: 'image/png' })
    const ev = fireEvent.paste(box, { clipboardData: { files: [img], types: ['Files'] } })
    expect(ev).toBe(false) // the file isn't pasted as text
    await waitFor(() => expect(calls).toHaveLength(1))
    expect(calls[0].file).toMatchObject({ name: 'pasted-image.png', mime: 'image/png' })
    await act(async () => calls[0].resolve())
    await user.click(screen.getByRole('button', { name: 'Send' }))
    expect(onSend).toHaveBeenCalledWith('', [{ upload_id: calls[0].upload_id, name: 'pasted-image.png' }])
  })

  it('files dropped on the page upload one at a time, in order', async () => {
    const { api, calls } = fakeAttach()
    renderComposer({ attach: api })
    fireEvent.dragEnter(window, { dataTransfer: { types: ['Files'], files: [] } })
    expect(screen.getByTestId('drop-overlay')).toHaveTextContent('Drop to attach')
    fireEvent.drop(window, { dataTransfer: { types: ['Files'], files: [file('a.log'), file('b.log')] } })
    expect(screen.queryByTestId('drop-overlay')).toBeNull()
    await waitFor(() => expect(calls).toHaveLength(1))
    expect(chips().map(c => c.getAttribute('data-status'))).toEqual(['uploading', 'waiting'])
    expect(chips()[1]).toHaveTextContent('waiting')
    await act(async () => calls[0].resolve())
    await waitFor(() => expect(calls).toHaveLength(2))
    expect(calls.map(c => c.file.name)).toEqual(['a.log', 'b.log'])
    expect(new Set(calls.map(c => c.upload_id)).size).toBe(2)
  })

  it('rejects a file over 10 MiB, and a fifth file, before uploading anything', async () => {
    const { api, calls } = fakeAttach()
    const { user } = renderComposer({ attach: api })
    await user.upload(input(), bigFile('huge.mov'))
    expect(screen.getByRole('alert')).toHaveTextContent('huge.mov: Files are 10 MiB at most.')
    expect(chips()).toHaveLength(0)
    expect(api.upload).not.toHaveBeenCalled()

    await user.upload(input(), [1, 2, 3, 4, 5].map(i => file(`f${i}.txt`)))
    expect(chips()).toHaveLength(4)
    expect(screen.getByRole('alert')).toHaveTextContent('At most 4 attachments per message.')
    await waitFor(() => expect(calls).toHaveLength(1))
  })

  it('× cancels an upload in flight and removes a ready one at the laptop', async () => {
    const { api, calls } = fakeAttach()
    const { user } = renderComposer({ attach: api })
    await user.upload(input(), [file('a.txt'), file('b.txt')])
    await waitFor(() => expect(calls).toHaveLength(1))
    await user.click(screen.getByRole('button', { name: 'Cancel upload of a.txt' }))
    expect(calls[0].signal?.aborted).toBe(true)
    await waitFor(() => expect(calls).toHaveLength(2))
    expect(chips()).toHaveLength(1)
    await act(async () => calls[1].resolve())
    await user.click(screen.getByRole('button', { name: 'Remove b.txt' }))
    expect(api.cancel).toHaveBeenCalledWith(calls[1].upload_id)
    expect(chips()).toHaveLength(0)
  })

  it('a refused upload fails with Retry, which starts again under a new upload id', async () => {
    const { api, calls } = fakeAttach()
    const { user, box, onSend } = renderComposer({ attach: api })
    await user.upload(input(), file('trace.log'))
    await waitFor(() => expect(calls).toHaveLength(1))
    await act(async () => calls[0].reject(new UploadFailedError('The file arrived damaged. Try again.')))
    expect(chips()[0]).toHaveAttribute('data-status', 'failed')
    expect(chips()[0]).toHaveTextContent('Upload failed')
    await user.type(box, 'x{Enter}')
    expect(onSend).not.toHaveBeenCalled()
    expect(screen.getByRole('alert')).toHaveTextContent('Retry or remove the file that failed first.')
    await user.click(within(chips()[0]).getByRole('button', { name: 'Retry' }))
    await waitFor(() => expect(calls).toHaveLength(2))
    expect(calls[1].upload_id).not.toBe(calls[0].upload_id)
  })

  it('the clip button is off while the laptop is offline', () => {
    const { api } = fakeAttach()
    renderComposer({ attach: api, online: false })
    expect(screen.getByRole('button', { name: 'Attach files or photos' })).toBeDisabled()
  })
})
