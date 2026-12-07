/**
 * Attach chunk pacing (5.9.5, section 10, #6327): the relay and the harness each allow `attach` chunks
 * 300/min with a burst of 20, so `uploadAttachment` paces its chunks and resends one the relay refused
 * `429 rate_limited` (same index, fresh seq). Driven through the mock relay with its real chunk limit.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ATTACH_CHUNK_BYTES } from './envelope'
import { MOCK_DEVICE_ID, MOCK_HARNESS_ID, MOCK_SESSION_ID, MOCK_SIG, MockRelay } from './mock/mockRelay'
import {
  CHUNK_PACE_BURST, CHUNK_PACE_PER_S, CHUNK_RATE_RETRIES, ChunkPacer, CommandSender, RelayError, UploadAbortedError, uploadAttachment,
} from './transport'
import type { AttachBody, CommandEnvelope } from './types'

type Attempt = { phase: string; index: number | null; seq: number; error: string | null }

/** A sender that POSTs straight into `relay` (signed with the mock's signature) and logs every attempt. */
function senderInto(relay: MockRelay, fail?: (env: CommandEnvelope) => RelayError | null) {
  const attempts: Attempt[] = []
  const s = new CommandSender({
    transport: {
      postCommand: async (_id, env) => {
        const b = env.body as AttachBody
        const a: Attempt = { phase: b.phase, index: b.phase === 'chunk' ? b.index : null, seq: env.seq, error: null }
        attempts.push(a)
        try {
          const err = fail?.(env)
          if (err) throw err
          relay.receive(env)
        } catch (e) {
          a.error = e instanceof RelayError ? e.code : String(e)
          throw e
        }
      },
    },
    crypto: { signCommand: async cmd => ({ ...cmd, sig: MOCK_SIG }) },
    session_id: MOCK_SESSION_ID, harness_id: MOCK_HARNESS_ID, device_id: MOCK_DEVICE_ID,
  })
  return { s, attempts }
}

/** Runs fake time forward until `p` settles, then lets the mock harness answer what it was sent.
 *
 *  The fake clock moves only when a timer is pending (the pacer's or the Retry-After pause, an abort
 *  scheduled by the test), and then only to that timer's deadline. While real async work is in flight
 *  (the SHA-256 of the file, signing, the relay's checks) it yields a real turn and leaves the clock
 *  alone. So the measured elapsed time is exactly the sum of the waits the code asked for, however slow
 *  the machine is (#6372: stepping 50 ms every turn turned a loaded CI runner's real work into ~22 s of
 *  fake time and failed the 10 MiB test at 73.7 s). */
async function settle<T>(p: Promise<T>): Promise<T> {
  let done = false
  p.then(() => { done = true }, () => { done = true })
  const deadline = performance.now() + 30_000 // real time: a hang fails here, not at vitest's timeout
  while (!done && performance.now() < deadline) {
    await new Promise(r => setImmediate(r))
    if (!done && vi.getTimerCount() > 0) await vi.advanceTimersToNextTimerAsync()
  }
  await vi.runOnlyPendingTimersAsync() // the mock harness answers each command on a 0 ms timer
  return p
}

const file = (n: number) => Uint8Array.from({ length: n }, (_, i) => (i * 31 + 7) & 0xff)
const chunkIndexes = (relay: MockRelay) =>
  relay.received.filter(e => (e.body as AttachBody).phase === 'chunk').map(e => (e.body as { index: number }).index)

beforeEach(() => { vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date'] }) })
afterEach(() => { vi.useRealTimers() })

describe('attach chunk pacing (5.9.5, section 10)', () => {
  it('stays inside the relay and harness bucket (300/min, burst 20)', () => {
    expect(CHUNK_PACE_PER_S).toBeLessThanOrEqual(5)
    expect(CHUNK_PACE_BURST).toBeLessThanOrEqual(20)
  })

  it('uploads 10 MiB (256 chunks) through a relay enforcing burst 20 / 5 per s: no 429, in order, under a minute', async () => {
    const relay = new MockRelay({ stepMs: 0, attach: true, chunkLimit: true })
    const { s, attempts } = senderInto(relay)
    const bytes = file(10 * 1024 * 1024)
    const t0 = Date.now()
    const r = await settle(uploadAttachment(s, { name: 'big.bin', mime: 'application/octet-stream', bytes }, { upload_id: 'u-big', pacer: new ChunkPacer() }))
    const elapsed = Date.now() - t0
    expect(relay.rateLimited).toBe(0)
    expect(attempts.every(a => a.error === null)).toBe(true)
    expect(chunkIndexes(relay)).toEqual(Array.from({ length: 256 }, (_, i) => i))
    expect(relay.uploads.get('u-big')?.ready).toBe(true)
    expect(r.last_seq).toBe(relay.received.at(-1)!.seq)
    // The spec promises 10 MiB in under a minute (5.9.5); (256 - 16) / 4.75 s is ~51 s.
    expect(elapsed).toBeGreaterThan(45_000)
    expect(elapsed).toBeLessThan(60_000)
  })

  it('without pacing the same relay refuses; a 429 chunk is resent with the same index and a fresh seq', async () => {
    const relay = new MockRelay({ stepMs: 0, attach: true, chunkLimit: true })
    const { s, attempts } = senderInto(relay)
    const unpaced = new ChunkPacer(1e6, 1e6)
    await settle(uploadAttachment(s, { name: 'a.bin', mime: 'application/octet-stream', bytes: file(ATTACH_CHUNK_BYTES * 30) }, { upload_id: 'u-r', pacer: unpaced }))
    // The 21st back-to-back chunk (index 20) is refused, as relay_v2_test.go's TestRelayV2_AttachChunkLimits.
    expect(relay.rateLimited).toBeGreaterThan(0)
    const refused = attempts.findIndex(a => a.error === 'rate_limited')
    expect(attempts[refused].index).toBe(20)
    const resent = attempts[refused + 1]
    expect(resent).toMatchObject({ phase: 'chunk', index: 20, error: null })
    expect(resent.seq).toBeGreaterThan(attempts[refused].seq)
    // Every chunk reached the harness once, in order; nothing was cancelled.
    expect(chunkIndexes(relay)).toEqual(Array.from({ length: 30 }, (_, i) => i))
    expect(attempts.some(a => a.phase === 'cancel')).toBe(false)
    expect(relay.uploads.get('u-r')?.ready).toBe(true)
  })

  it('waits the relay\'s Retry-After before resending', async () => {
    const relay = new MockRelay({ stepMs: 0, attach: true })
    let refusals = 1
    const { s, attempts } = senderInto(relay, env => (env.body as { index?: number }).index === 1 && refusals-- > 0
      ? new RelayError(429, 'rate_limited', 'slow down', 3) : null)
    const at: number[] = []
    const t0 = Date.now()
    await settle(uploadAttachment(s, { name: 'a.bin', mime: 'application/octet-stream', bytes: file(ATTACH_CHUNK_BYTES * 3) },
      { upload_id: 'u-w', pacer: new ChunkPacer(1e6, 1e6), onProgress: () => at.push(Date.now() - t0) }))
    expect(attempts.filter(a => a.index === 1).map(a => a.error)).toEqual(['rate_limited', null])
    expect(at[1] - at[0]).toBeGreaterThanOrEqual(3000)
  })

  it('gives up after the retries: cancels the upload and rejects rate_limited', async () => {
    const relay = new MockRelay({ stepMs: 0, attach: true })
    const { s, attempts } = senderInto(relay, env => (env.body as { index?: number }).index === 1 ? new RelayError(429, 'rate_limited', 'slow down') : null)
    const p = uploadAttachment(s, { name: 'a.bin', mime: 'application/octet-stream', bytes: file(ATTACH_CHUNK_BYTES * 3) }, { upload_id: 'u-g', pacer: new ChunkPacer() })
    await expect(settle(p)).rejects.toMatchObject({ code: 'rate_limited' })
    expect(attempts.filter(a => a.index === 1)).toHaveLength(1 + CHUNK_RATE_RETRIES)
    expect(attempts.at(-1)).toMatchObject({ phase: 'cancel', error: null })
  })

  it('an abort interrupts the pacer\'s wait and cancels', async () => {
    const relay = new MockRelay({ stepMs: 0, attach: true })
    const { s, attempts } = senderInto(relay)
    const ctl = new AbortController()
    const slow = new ChunkPacer(0.01, 1) // one chunk, then the next token is 100 s away
    const p = uploadAttachment(s, { name: 'a.bin', mime: 'application/octet-stream', bytes: file(ATTACH_CHUNK_BYTES * 3) },
      { upload_id: 'u-a', pacer: slow, signal: ctl.signal, onProgress: () => { setTimeout(() => ctl.abort(), 1000) } })
    const t0 = Date.now()
    await expect(settle(p)).rejects.toBeInstanceOf(UploadAbortedError)
    expect(Date.now() - t0).toBeLessThan(5000)
    expect(attempts.map(a => [a.phase, a.index])).toEqual([['start', null], ['chunk', 0], ['cancel', null]])
  })
})
