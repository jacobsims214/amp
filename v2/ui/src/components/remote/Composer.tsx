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
 */
import { useId, useMemo, useState, useSyncExternalStore } from 'react'
import { Square } from 'lucide-react'
import { promptProblem, slashIntent } from '../../remote/envelope'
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

export interface ComposerProps {
  disabled: boolean; disabledReason: string | null; busy: boolean
  /** Messages already waiting behind the running one, for the reason line. */
  queued?: number
  online: boolean; onSend: (text: string) => void; onStop: () => void
  /** True when the composer is the bottom dock row (keyboard up): it then carries the phone's
   *  safe-area inset, which otherwise sits on the status line below it (audit #3026 F6). */
  safeArea?: boolean
  /** The latest `commands` event when the harness advertises `slash`, else null (every line is a prompt). */
  commands?: CommandsBody | null
  /** Sends a listed command as `slash`; `text` is the line as typed. */
  onSlash?: (body: SlashBody, text: string) => void
  /** Shows output this page made itself (`/help`). */
  onLocal?: (text: string, output: string) => void
  /** The laptop's name, for the menu's "Runs on …" label. */
  host?: string | null
  /** The latest history page is still coming: the box works meanwhile (mockup "Loading history"). */
  historyLoading?: boolean
}

export function Composer({ disabled, disabledReason, busy, queued = 0, online, onSend, onStop, safeArea = false,
  commands = null, onSlash, onLocal, host = null, historyLoading = false }: ComposerProps) {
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
    const p = promptProblem(t)
    if (p) { setProblem(p); return }
    onSend(t)
    clear()
  }
  const submit = () => {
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
  const reason = disabled ? disabledReason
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
      <form className="flex gap-2 items-end" onSubmit={e => { e.preventDefault(); submit() }}>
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
