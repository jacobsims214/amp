/**
 * The session page's message box: the text field, Send (or Queue) and Stop in one row, the reason line
 * above it, and the `/` menu (protocol 5.9, approved mockup 238 v1 "Slash menu").
 *
 * With a harness that advertises `slash`, a draft that starts with `/` opens a menu of the commands it
 * runs for a remote device (its `commands` event), filtered by what is typed, with the commands that
 * work only in the laptop's terminal listed greyed out with the reason. Arrow keys choose, Enter or Tab
 * inserts, Escape closes; a tap inserts too. Submitting routes the line through `slashIntent` (5.9.1):
 * a listed command goes out as `slash`, `/stop` and `/abort` as the `stop` op, `/help` is drawn here,
 * and anything else that starts with `/` is reported with an offer to send it as plain text. With an
 * older harness (`commands` null) every line is a prompt, as before.
 *
 * With a harness that advertises `attach` (5.9.5, mockup 238 v1 "Attachments"), files come in by the
 * clip button (the system picker; a phone offers its camera there), by pasting, or by dropping them
 * anywhere on the page (an overlay says so from `sm` up). Each becomes a chip in a tray above the row
 * and uploads in the background, one at a time, with its progress; × cancels or removes it, a failed
 * one offers Retry. Up to 4 per message, 10 MiB each, checked before anything is sent. The next
 * prompt names the ready ones (and may then have no text); until they are all ready, Send waits.
 */
import { useEffect, useId, useMemo, useRef, useState, useSyncExternalStore } from 'react'
import { AlertTriangle, File as FileIcon, Image as ImageIcon, Paperclip, Square, X } from 'lucide-react'
import { attachMime, attachProblem, newUploadId, PROMPT_MAX_ATTACHMENTS, promptProblem, slashIntent } from '../../remote/envelope'
import { UploadAbortedError } from '../../remote/transport'
import type { AttachApi, AttachedFile } from '../../remote/useRemoteSession'
import type { CommandsBody, RemoteCommand, SlashBody } from '../../remote/types'

/** Commands this page answers itself, listed with the harness's (5.9.1: `/help` is drawn here, `/stop` is the stop op). */
const PAGE_COMMANDS: RemoteCommand[] = [
  { name: 'help', usage: '/help', summary: 'List these commands', args: 'none' },
  { name: 'stop', usage: '/stop', summary: 'Stop the agent, as the ■ button does', args: 'none' },
]
/** Local-only names that this page handles itself, so they never show greyed out. */
const HANDLED_HERE = new Set(['help', '?', 'stop', 'abort'])
/** Why a local-only command stays at the laptop (protocol 5.9.3), in the menu's words. */
const LOCAL_REASON: Record<string, string> = {
  connect: 'Provider keys are entered at the laptop only',
  remote: 'Who may drive this session is decided at the laptop',
  server: 'Switches the AMP server the laptop is linked to',
  config: 'Changes the laptop\'s own settings',
  sessions: 'Would swap the chat under every viewer',
  quit: 'Use Disconnect here; quitting ends the laptop session',
  exit: 'Use Disconnect here; exiting ends the laptop session',
  q: 'Use Disconnect here; quitting ends the laptop session',
  open: 'Opens a browser on the laptop',
  worker: 'A view in the laptop\'s terminal',
  close: 'A view in the laptop\'s terminal',
  mcp: 'Its actions start or trust servers on the laptop',
  model: 'Role models are written to the laptop\'s config',
}
const localReason = (name: string) => LOCAL_REASON[name] ?? 'Works only in the laptop\'s terminal'

/** Wide enough for the menu's keyboard hint and the longer placeholder (the mockup's 640px break). */
const WIDE = '(min-width: 640px)'
function useWide(): boolean {
  return useSyncExternalStore(
    cb => {
      if (typeof window === 'undefined' || !window.matchMedia) return () => {}
      const m = window.matchMedia(WIDE)
      m.addEventListener('change', cb)
      return () => m.removeEventListener('change', cb)
    },
    () => typeof window !== 'undefined' && !!window.matchMedia && window.matchMedia(WIDE).matches,
    () => true,
  )
}

/** `/help`, as text: what runs from here, then what stays at the laptop (5.9.1). */
function helpText(commands: CommandsBody): string {
  const rows = [...commands.commands, ...PAGE_COMMANDS.filter(p => !commands.commands.some(c => c.name === p.name))]
  const local = commands.local_only.filter(n => !HANDLED_HERE.has(n) && !commands.commands.some(c => c.name === n))
  return [
    'Commands you can run from here:',
    ...rows.map(c => `  ${c.usage}  ${c.summary}`),
    ...(local.length ? ['', `Only in the laptop's terminal: ${local.map(n => `/${n}`).join(', ')}`] : []),
    '',
    'Anything else that starts with / can be sent as plain text.',
  ].join('\n')
}

/** The draft's command word, when the menu applies: `/` and no space yet (after a space it's arguments). */
const menuQuery = (text: string) => /^\/\S*$/.test(text) ? text.slice(1).toLowerCase() : null

/** A command's usage after its name (`/compact [instructions]` → `[instructions]`), shown lighter. */
function usageTail(c: RemoteCommand): string {
  const u = c.usage.trim()
  return u.toLowerCase().startsWith(`/${c.name}`) ? u.slice(c.name.length + 1).trim() : ''
}

function SlashMenu({ id, host, runnable, local, active, onPick, onHover, wide }: {
  id: string; host: string | null; runnable: RemoteCommand[]; local: string[]; active: number
  onPick: (c: RemoteCommand) => void; onHover: (i: number) => void; wide: boolean
}) {
  return (
    // Above the composer, spanning it on a phone and 460px from `sm` up (the mockup's `.slash`).
    <div className="absolute bottom-[calc(100%-2px)] left-[calc(0.75rem+env(safe-area-inset-left))] right-[calc(0.75rem+env(safe-area-inset-right))] sm:left-5 sm:right-auto sm:w-[460px] z-20 flex max-h-[min(60vh,380px)] flex-col border border-line-str bg-surface shadow-[0_10px_28px_color-mix(in_srgb,var(--ink)_18%,transparent)]"
      style={{ borderRadius: 3 }} data-testid="slash-menu">
      <div id={id} role="listbox" aria-label="Commands" className="min-h-0 overflow-y-auto p-1">
        {runnable.length > 0 && <div className="amp-label px-2 pt-2 pb-1" aria-hidden="true">{host ? `Runs on ${host}` : 'Runs on the laptop'}</div>}
        {runnable.map((c, i) => (
          <div key={c.name} id={`${id}-${c.name}`} role="option" aria-selected={i === active} data-testid="slash-option"
            // mousedown, not click: the text field keeps focus (and a phone keeps its keyboard up).
            onMouseDown={e => { e.preventDefault(); onPick(c) }} onMouseEnter={() => onHover(i)}
            className={`flex flex-wrap min-h-11 w-full cursor-pointer items-center gap-x-2.5 gap-y-0.5 px-2 py-2 text-left ${i === active ? 'bg-surface-3' : 'hover:bg-surface-3'}`}
            style={{ borderRadius: 'var(--radius)' }}>
            {/* The command keeps its line; a summary that no longer fits beside it wraps below (a phone). */}
            <span className="min-w-[92px] shrink-0 whitespace-nowrap font-mono text-[13px] font-semibold text-ink">
              /{c.name}{usageTail(c) && <span className="font-normal text-ink-3"> {usageTail(c)}</span>}
            </span>
            <span className="min-w-[11rem] flex-1 text-[12.5px] leading-[1.3] text-ink-2">{c.summary}</span>
          </div>
        ))}
        {local.length > 0 && <div className="amp-label px-2 pt-2 pb-1" aria-hidden="true">Only in the laptop's terminal</div>}
        {local.map(n => (
          <div key={n} role="option" aria-selected={false} aria-disabled="true" data-testid="slash-local"
            onMouseDown={e => e.preventDefault()}
            className="flex flex-wrap min-h-11 w-full cursor-default items-center gap-x-2.5 gap-y-0.5 px-2 py-2 text-left">
            <span className="min-w-[92px] whitespace-nowrap font-mono text-[13px] font-semibold text-ink-3">/{n}</span>
            <span className="min-w-[11rem] flex-1 text-[12.5px] leading-[1.3] text-ink-3">{localReason(n)}</span>
          </div>
        ))}
      </div>
      <div className="flex gap-3 border-t border-line-sub px-2.5 py-1.5 text-[11px] text-ink-3">
        {wide && <span>↑↓ choose · Enter insert · Esc close</span>}
        <span>Anything else starting with / can be sent as text.</span>
      </div>
    </div>
  )
}

// ── Attachments (5.9.5) ─────────────────────────────────────────────────────

/** One file in the tray: waiting its turn, uploading, ready to send, or failed. */
interface Chip {
  key: string; upload_id: string; file: File; name: string; mime: string; size: number; image: boolean
  status: 'waiting' | 'uploading' | 'ready' | 'failed'; sent: number; error: string | null
}

const IMAGE_MIME = /^image\/(png|jpeg|gif|webp)$/
const fmtSize = (n: number) => n < 1024 ? `${n} B` : n < 1_048_576 ? `${Math.round(n / 1024)} KB` : `${(n / 1_048_576).toFixed(1)} MB`
/** A pasted screenshot is often called `image.png`; any name will do, and an empty one isn't allowed. */
const fileName = (f: File) => f.name || (f.type.startsWith('image/') ? `pasted-image.${f.type.slice(6).split(/[+;]/)[0] || 'png'}` : 'pasted-file')

async function readBytes(f: File): Promise<Uint8Array> {
  if (typeof f.arrayBuffer === 'function') return new Uint8Array(await f.arrayBuffer())
  return new Promise((resolve, reject) => {
    const r = new FileReader()
    r.onload = () => resolve(new Uint8Array(r.result as ArrayBuffer))
    r.onerror = () => reject(r.error)
    r.readAsArrayBuffer(f)
  })
}

const hasFiles = (dt: DataTransfer | null) => !!dt && Array.from(dt.types ?? []).includes('Files')

function AttachmentChip({ chip, onRemove, onRetry }: { chip: Chip; onRemove: () => void; onRetry: () => void }) {
  const pct = chip.size ? Math.min(100, Math.round(chip.sent / chip.size * 100)) : 0
  const failed = chip.status === 'failed'
  const Icon = failed ? AlertTriangle : chip.image ? ImageIcon : FileIcon
  return (
    <div className={`relative flex min-w-0 max-w-[240px] shrink-0 items-center gap-2 overflow-hidden border bg-surface-2 py-[5px] pl-[5px] pr-1.5 ${failed ? 'border-danger' : 'border-line'}`}
      style={{ borderRadius: 'var(--radius)' }} data-testid="attachment-chip" data-status={chip.status}>
      <div className={`flex h-[34px] w-[34px] shrink-0 items-center justify-center ${failed ? 'bg-surface-3 text-danger-ink' : chip.image ? 'bg-[linear-gradient(135deg,#2a2d31_0_55%,#3a3f45_55%)] text-[#C9CDD2]' : 'bg-surface-3 text-ink-2'}`}
        style={{ borderRadius: 'var(--radius)' }} aria-hidden="true"><Icon size={16} /></div>
      <div className="grid min-w-0 leading-[1.25]">
        <span className="truncate text-[12px] font-semibold text-ink" title={chip.name}>{chip.name}</span>
        {failed
          ? <span className="whitespace-nowrap text-[11px] text-danger-ink" title={chip.error ?? undefined}>Upload failed · <button type="button"
              className="cursor-pointer border-0 bg-transparent p-0 text-[11px] text-danger-ink underline" onClick={onRetry}>Retry</button></span>
          : <span className="amp-num whitespace-nowrap text-[11px] text-ink-3">
              {fmtSize(chip.size)} · {chip.status === 'ready' ? 'ready' : chip.status === 'waiting' ? 'waiting' : `${pct}%`}</span>}
      </div>
      <button type="button" onClick={onRemove} className="inline-flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center border-0 bg-transparent text-ink-3 hover:bg-surface-3 hover:text-ink"
        style={{ borderRadius: 'var(--radius)' }} aria-label={chip.status === 'uploading' ? `Cancel upload of ${chip.name}` : `Remove ${chip.name}`}>
        <X size={14} aria-hidden="true" />
      </button>
      {chip.status === 'uploading' && <span className="absolute bottom-0 left-0 h-0.5 bg-st-prog" style={{ width: `${pct}%` }} aria-hidden="true" />}
    </div>
  )
}

/** Shown over the page while files are dragged in (desktop; a phone has no drag and drop). */
function DropOverlay() {
  return (
    <div className="pointer-events-none fixed inset-2.5 z-50 hidden items-center justify-center border-2 border-dashed border-link bg-[color-mix(in_srgb,var(--link)_10%,transparent)] sm:flex"
      aria-hidden="true" data-testid="drop-overlay">
      <div className="flex max-w-[420px] flex-col items-center gap-1.5 border border-link bg-surface px-6 py-[18px] text-center font-semibold text-link shadow-[0_10px_28px_color-mix(in_srgb,var(--ink)_16%,transparent)]">
        <Paperclip size={22} />Drop to attach
        <small className="text-[12.5px] font-normal text-ink-2">Images go to the agent as images; other files land in the laptop's uploads folder. Up to {PROMPT_MAX_ATTACHMENTS} files, 10 MiB each.</small>
      </div>
    </div>
  )
}

export interface ComposerProps {
  disabled: boolean; disabledReason: string | null; busy: boolean
  /** Messages already waiting behind the running one, for the reason line. */
  queued?: number
  online: boolean; onSend: (text: string, attachments?: AttachedFile[]) => void; onStop: () => void
  /** True when the composer is the bottom dock row (keyboard up): it then carries the phone's
   *  safe-area inset, which otherwise sits on the status line below it (audit #3026 F6). */
  safeArea?: boolean
  /** The latest `commands` event when the harness advertises `slash`, else null (every line is a prompt). */
  commands?: CommandsBody | null
  /** Sends a listed command as `slash`; `text` is the line as typed. */
  onSlash?: (body: SlashBody, text: string) => void
  /** Shows output this page made itself (`/help`). */
  onLocal?: (text: string, output: string) => void
  /** The session's display name (`sessionName`: its label, else the host), for the menu's "Runs on …" heading (#6362). */
  host?: string | null
  /** The latest history page is still coming: the box works meanwhile (mockup "Loading history"). */
  historyLoading?: boolean
  /** Uploads files when the harness advertises `attach` (5.9.5), else null: no clip, paste or drop. */
  attach?: AttachApi | null
}

export function Composer({ disabled, disabledReason, busy, queued = 0, online, onSend, onStop, safeArea = false,
  commands = null, onSlash, onLocal, host = null, historyLoading = false, attach = null }: ComposerProps) {
  const [text, setText] = useState('')
  const [problem, setProblem] = useState<string | null>(null)
  /** A `/…` line the laptop won't run from here: what to say, and the text to send as a prompt instead. */
  const [offer, setOffer] = useState<{ message: string; text: string } | null>(null)
  /** The highlighted row, for the query it was chosen under (a new query starts at the top). */
  const [sel, setSel] = useState<{ q: string | null; i: number }>({ q: null, i: 0 })
  /** Escape (or leaving the box) closed the menu for this query; typing on opens it again. */
  const [closedFor, setClosedFor] = useState<string | null>(null)
  const menuId = useId()
  const wide = useWide()

  // ── Attachments ─────────────────────────────────────────────────────────
  const [chips, setChipState] = useState<Chip[]>([])
  /** The tray as the upload queue last left it (read outside renders, by `pump`). */
  const chipsRef = useRef<Chip[]>([])
  const setChips = (fn: (c: Chip[]) => Chip[]) => { chipsRef.current = fn(chipsRef.current); setChipState(chipsRef.current) }
  const patchChip = (key: string, patch: Partial<Chip>) => setChips(cs => cs.map(c => c.key === key ? { ...c, ...patch } : c))
  const controllers = useRef(new Map<string, AbortController>())
  const attachRef = useRef(attach)
  useEffect(() => { attachRef.current = attach })
  const [dragging, setDragging] = useState(false)
  const fileInput = useRef<HTMLInputElement>(null)
  const canAttach = !!attach && !disabled && online

  /** Starts the next waiting upload when none is running (one upload at a time per device, 5.9.5). */
  const pump = () => {
    const api = attachRef.current
    if (!api || chipsRef.current.some(c => c.status === 'uploading')) return
    const next = chipsRef.current.find(c => c.status === 'waiting')
    if (!next) return
    const ac = new AbortController()
    controllers.current.set(next.key, ac)
    patchChip(next.key, { status: 'uploading', sent: 0, error: null })
    void (async () => {
      try {
        const bytes = await readBytes(next.file)
        await api.upload({ name: next.name, mime: next.mime, bytes }, {
          upload_id: next.upload_id, signal: ac.signal, onProgress: p => patchChip(next.key, { sent: p.sent_bytes }),
        })
        if (!ac.signal.aborted) patchChip(next.key, { status: 'ready', sent: next.size })
      } catch (e) {
        if (!ac.signal.aborted && !(e instanceof UploadAbortedError)) {
          const why = e instanceof Error ? e.message : 'Upload failed.'
          patchChip(next.key, { status: 'failed', error: why })
          setProblem(`${next.name}: ${why}`)
        }
      } finally {
        controllers.current.delete(next.key)
        pump()
      }
    })()
  }

  const addFiles = (files: File[]) => {
    if (!attachRef.current || !files.length) return
    let room = PROMPT_MAX_ATTACHMENTS - chipsRef.current.length
    const add: Chip[] = []
    let rejected: string | null = null
    for (const f of files) {
      const name = fileName(f)
      const mime = attachMime(f.type)
      const why = attachProblem({ name, mime, size: f.size })
      if (why) { rejected = `${name}: ${why}`; continue }
      if (room <= 0) { rejected = `At most ${PROMPT_MAX_ATTACHMENTS} attachments per message.`; break }
      room--
      add.push({ key: newUploadId(), upload_id: newUploadId(), file: f, name, mime, size: f.size, image: IMAGE_MIME.test(mime),
        status: 'waiting', sent: 0, error: null })
    }
    setProblem(rejected)
    if (add.length) { setChips(cs => [...cs, ...add]); pump() }
  }

  const removeChip = (chip: Chip) => {
    if (chip.status === 'uploading') controllers.current.get(chip.key)?.abort()
    else if (chip.status === 'ready') attachRef.current?.cancel(chip.upload_id)
    setChips(cs => cs.filter(c => c.key !== chip.key))
    setProblem(null)
    pump()
  }
  // A refused or failed upload is over at the harness: a retry starts again under a new id (5.9.5).
  const retryChip = (chip: Chip) => { patchChip(chip.key, { status: 'waiting', upload_id: newUploadId(), sent: 0, error: null }); pump() }

  // Leaving the page cancels what is still uploading (a ready upload is dropped by the harness in an hour).
  useEffect(() => {
    const live = controllers.current
    return () => { for (const ac of live.values()) ac.abort() }
  }, [])

  const addFilesRef = useRef(addFiles)
  useEffect(() => { addFilesRef.current = addFiles })
  // Files dragged anywhere onto the page attach (the mockup's drop zone).
  useEffect(() => {
    if (!canAttach) return
    let depth = 0
    const enter = (e: DragEvent) => { if (!hasFiles(e.dataTransfer)) return; depth++; setDragging(true) }
    const over = (e: DragEvent) => { if (hasFiles(e.dataTransfer)) e.preventDefault() }
    const leave = (e: DragEvent) => { if (!hasFiles(e.dataTransfer)) return; depth = Math.max(0, depth - 1); if (!depth) setDragging(false) }
    const drop = (e: DragEvent) => {
      if (!hasFiles(e.dataTransfer)) return
      e.preventDefault()
      depth = 0
      setDragging(false)
      addFilesRef.current(Array.from(e.dataTransfer!.files))
    }
    window.addEventListener('dragenter', enter)
    window.addEventListener('dragover', over)
    window.addEventListener('dragleave', leave)
    window.addEventListener('drop', drop)
    return () => {
      setDragging(false)
      window.removeEventListener('dragenter', enter)
      window.removeEventListener('dragover', over)
      window.removeEventListener('dragleave', leave)
      window.removeEventListener('drop', drop)
    }
  }, [canAttach])

  const onPaste = (e: React.ClipboardEvent<HTMLTextAreaElement>) => {
    if (!canAttach) return
    const files = Array.from(e.clipboardData?.files ?? [])
    if (!files.length) return
    e.preventDefault()
    addFiles(files)
  }

  const query = commands && onSlash && !disabled ? menuQuery(text) : null
  const { runnable, local } = useMemo(() => {
    if (query === null || !commands) return { runnable: [], local: [] }
    const listed = new Set(commands.commands.map(c => c.name))
    const all = [...commands.commands, ...PAGE_COMMANDS.filter(p => !listed.has(p.name))]
    return {
      runnable: all.filter(c => c.name.startsWith(query)),
      local: commands.local_only.filter(n => !HANDLED_HERE.has(n) && !listed.has(n) && n.startsWith(query)),
    }
  }, [query, commands])
  const menuOpen = query !== null && query !== closedFor && runnable.length + local.length > 0
  const active = sel.q === query ? Math.min(sel.i, runnable.length - 1) : 0
  const current = runnable[active]
  const setActive = (i: number) => setSel({ q: query, i })

  const clear = () => { setText(''); setProblem(null); setOffer(null) }
  const sendPrompt = (t: string) => {
    // A held box (offline, reconnecting…) sends nothing and keeps its draft (#6366).
    if (disabled) return
    const tray = chipsRef.current
    if (tray.some(c => c.status === 'failed')) { setProblem('Retry or remove the file that failed first.'); return }
    if (tray.some(c => c.status !== 'ready')) { setProblem('Wait for the files to finish uploading.'); return }
    // With files the text may be empty (5.9.5); the prompt claims them, so the tray empties.
    const p = tray.length && t.trim() === '' ? null : promptProblem(t)
    if (p) { setProblem(p); return }
    if (tray.length) {
      onSend(t.trim() === '' ? '' : t, tray.map(c => ({ upload_id: c.upload_id, name: c.name })))
      setChips(() => [])
    } else onSend(t)
    clear()
  }
  const submit = () => {
    if (disabled) return
    setOffer(null)
    const intent = commands && onSlash ? slashIntent(text, commands) : { kind: 'prompt' as const }
    switch (intent.kind) {
      case 'prompt': return sendPrompt(text)
      case 'stop': onStop(); return clear()
      case 'help': onLocal?.(text.trim(), helpText(commands!)); return clear()
      case 'slash': onSlash!(intent.body, text.trim()); return clear()
      case 'bad_args': setProblem(intent.message); return
      case 'local_only':
        setProblem(null)
        setOffer({ message: `/${intent.name} works only in the laptop's terminal. ${localReason(intent.name)}.`, text })
        return
      case 'unknown':
        setProblem(null)
        setOffer({ message: `The laptop doesn't run /${intent.name} from here.`, text })
        return
    }
  }
  const pick = (c: RemoteCommand) => {
    setText(`/${c.name}${c.args === 'none' ? '' : ' '}`)
    setProblem(null); setOffer(null)
  }

  const onKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.nativeEvent.isComposing) return
    if (menuOpen) {
      if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
        if (!runnable.length) return
        e.preventDefault()
        const step = e.key === 'ArrowDown' ? 1 : -1
        setActive((active + step + runnable.length) % runnable.length)
        return
      }
      if (e.key === 'Escape') { e.preventDefault(); setClosedFor(query); return }
      // Enter inserts the chosen command, unless the draft already is exactly it: then Enter runs it.
      if ((e.key === 'Tab' || (e.key === 'Enter' && !e.shiftKey)) && current && text.trim().toLowerCase() !== `/${current.name}`) {
        e.preventDefault()
        pick(current)
        return
      }
    }
    if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); submit() }
  }

  const isCommand = !!commands && !!onSlash && /^\/\S/.test(text.trim())
  // One line above the row saying what a press will do (the mockup's dock note): why this message
  // queues, or why it cannot be sent at all. Nothing when a plain message simply sends.
  const uploading = chips.filter(c => c.status === 'waiting' || c.status === 'uploading').length
  const reason = disabled ? disabledReason
    : uploading > 0 && !isCommand ? `Uploading ${uploading} file${uploading === 1 ? '' : 's'} — Send waits for ${uploading === 1 ? 'it' : 'them'}.`
    : busy && !isCommand ? `Agent busy — your message joins the queue${queued > 0 ? ` (${queued} ahead)` : ''}.`
    : historyLoading ? 'You can write while history loads.'
    : null
  const placeholder = disabled ? '' : commands && onSlash && wide ? 'Message the agent, or / for commands' : 'Message the agent…'
  return (
    // `shrink-0`: the transcript is the dock's only flexible row (audit F2), so a tall dock never
    // squeezes the chat and the chat never squeezes the rows you type and steer with. `relative`
    // anchors the `/` menu, which opens upwards over the transcript.
    <div className={`relative shrink-0 border-t border-line bg-surface px-safe-3 sm:px-safe-5 pt-2 pb-2.5 grid gap-1.5${safeArea ? ' pb-[calc(0.625rem+env(safe-area-inset-bottom))]' : ''}`} data-testid="composer">
      {reason && <p className="m-0 px-0.5 text-[11px] text-ink-3" data-testid="composer-reason">{reason}</p>}
      {menuOpen && <SlashMenu id={menuId} host={host} runnable={runnable} local={local} active={active}
        onPick={pick} onHover={setActive} wide={wide} />}
      {dragging && <DropOverlay />}
      {chips.length > 0 && (
        <div className="flex gap-1.5 overflow-x-auto pb-0.5 [scrollbar-width:thin]" role="group" aria-label="Attachments" data-testid="attachment-tray">
          {chips.map(c => <AttachmentChip key={c.key} chip={c} onRemove={() => removeChip(c)} onRetry={() => retryChip(c)} />)}
        </div>
      )}
      <form className="flex gap-2 items-end" onSubmit={e => { e.preventDefault(); submit() }}>
        {attach && (
          <>
            {/* No `accept`: any file goes (the harness sniffs it), and a phone's picker offers the camera too. */}
            <input ref={fileInput} type="file" multiple className="hidden" tabIndex={-1} aria-hidden="true" data-testid="attach-input"
              onChange={e => { addFiles(Array.from(e.target.files ?? [])); e.target.value = '' }} />
            <button type="button" onClick={() => fileInput.current?.click()} disabled={!canAttach}
              className="inline-flex h-[42px] w-[42px] shrink-0 cursor-pointer items-center justify-center border border-line-str bg-surface text-ink-2 hover:bg-surface-3 hover:text-ink disabled:cursor-not-allowed disabled:opacity-45"
              style={{ borderRadius: 'var(--radius)' }} aria-label="Attach files or photos" title={online ? 'Attach (or paste / drop)' : 'The laptop is offline'}>
              <Paperclip size={17} aria-hidden="true" />
            </button>
          </>
        )}
        <label htmlFor="remote-message" className="sr-only">Message</label>
        {/* Never user-resizable (audit F5): `resize-none` beats preflight's `textarea{resize:vertical}`
            and `.amp-input` sets no `resize` of its own. `field-sizing-content` grows the box with what
            is typed, capped at 12rem. 16px on a phone so iOS doesn't zoom on focus; `!` because
            `.amp-input` is unlayered CSS (#6263). When the composer is blocked the placeholder is left
            empty, because the reason above the row already says why. */}
        <textarea id="remote-message" rows={1} value={text} disabled={disabled}
          placeholder={placeholder}
          role={commands && onSlash ? 'combobox' : undefined}
          aria-autocomplete={commands && onSlash ? 'list' : undefined}
          aria-expanded={commands && onSlash ? menuOpen : undefined}
          aria-controls={menuOpen ? menuId : undefined}
          aria-activedescendant={menuOpen && current ? `${menuId}-${current.name}` : undefined}
          onChange={e => { setText(e.target.value); setOffer(null) }}
          onKeyDown={onKeyDown}
          onPaste={onPaste}
          onBlur={() => setClosedFor(query)}
          onFocus={() => setClosedFor(null)}
          className="amp-input flex-1 min-w-0 resize-none field-sizing-content min-h-[42px] max-h-48 !text-[16px] sm:!text-[14px] leading-6 py-2" />
        <button type="submit" className="amp-btn amp-btn-primary h-[42px] shrink-0" disabled={disabled}>{isCommand ? 'Run' : busy ? 'Queue' : 'Send'}</button>
        {/* Stop rides in the row, not as a full-width bar under it (audit F3). Enabled whenever the
            laptop is online, even mid-run (R-M7). One glyph in every state, the mockup's solid square. */}
        <button type="button" onClick={onStop} disabled={!online}
          className="amp-btn amp-btn-accent h-[42px] w-[42px] shrink-0 px-0" aria-label="Stop the agent"
          title={online ? 'Stop the agent' : 'The laptop is offline, so it cannot be stopped from here'} data-testid="stop-inline">
          <Square size={14} fill="currentColor" strokeWidth={0} aria-hidden="true" />
        </button>
      </form>
      {problem && <p className="m-0 text-[12px] text-danger-ink" role="alert">{problem}</p>}
      {offer && (
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[12px] text-warning-ink" role="alert" data-testid="slash-offer">
          <span>{offer.message}</span>
          <button type="button" className="amp-btn amp-btn-sm amp-btn-ghost" onClick={() => sendPrompt(offer.text)}>Send as text</button>
        </div>
      )}
    </div>
  )
}
