import { PageHeader } from '../components/ui/PageHeader'
import { useState, useEffect, useCallback, useRef } from 'react'
import { Link, useSearchParams } from 'react-router-dom'
import { Loader2, Plus, Trash2, Pencil, UserPlus, Users, Mail, ChevronDown, ChevronRight, X, Check, BookOpen, Inbox, ShieldCheck, ArrowUpRight } from 'lucide-react'
import { api } from '../api/client'
import { useAuth } from '../hooks/useAuth'
import { ConfirmDeleteModal } from '../components/ConfirmDeleteModal'
import { AccountBadges } from '../components/admin'
import { AuditLogPanel } from '../components/AuditLogPanel'
import { RequestAccessPanel } from '../components/requests/RequestAccessPanel'
import { WebhooksPanel } from '../components/WebhooksPanel'
import { OrgRemoteControlSetting } from '../components/remote/OrgRemoteControlSetting'
import { OrgReceiptsSetting } from '../components/receipt/OrgReceiptsSetting'
import { idParam } from '../hooks/useSearchParamState'
import { personName } from '../lib/people'
import { canManageSubmitAccess } from '../lib/requestAccess'
import { teamInboxPath } from '../lib/requestRoutes'
import type { AddMemberResult, Invite, Member, Org, OrgRole, Team, TeamRole } from '../types'
import { BandLoader } from '../components/brand/BandLoader'
import { errMsg } from '../lib/adminStyles'

// Orgs → Teams → Users administration. Controls are hidden or disabled based
// on the caller's org role (my_role) and global admin status, but the API
// stays authoritative: every action surfaces its error inline.

const fieldCls =
  'px-3 py-2 rounded-lg text-sm bg-surface border border-line text-ink placeholder-ink-3 outline-none focus:border-primary'
const smallSelectCls =
  'bg-bg border border-line rounded-lg px-2 py-1 text-xs text-ink focus:outline-none focus:border-primary cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed'
// The shared primary button: it has a background (white text on none made
// Create and Invite invisible, #124).
const primaryBtnCls = 'amp-btn amp-btn-primary shrink-0 disabled:opacity-50'
const iconBtnCls = 'text-ink-2 hover:text-danger-ink disabled:opacity-50 cursor-pointer transition-colors'

/**
 * The query param the team inbox's "Manage submit access" sends (AMP #4879's
 * `teamAccessPath`; approved mockup artifact 112 v1 §4): `/admin/orgs?team=<id>`
 * opens that team's row on its org's Teams tab.
 *
 * Named here rather than in `lib/requestRoutes.ts` — that module's rule is about
 * *request* paths and this is the admin surface, not one. It is listed with the
 * other params in use in `v2/docs/url-state.md`.
 */
const TEAM_PARAM = 'team'


function addedMessage(email: string, r: AddMemberResult) {
  return r.invited
    ? `Invited ${email} — they'll be added when they first sign in.`
    : `Added ${email}.`
}

/**
 * Which org the page should show, first preference first.
 *
 * The page's own rule, in one place because two paths settle it: the first load
 * (which prefers the org a `?team=` link names) and every later reload (which
 * keeps the reader's selection). Falling back to the first org is what the page
 * has always done; a preference that is not in the list — an org the viewer
 * cannot see, a stale link, an org just deleted — is skipped rather than shown
 * as an empty detail.
 */
function settleOrgId(list: Org[], ...preferred: (number | null | undefined)[]): number | null {
  for (const id of preferred) {
    if (id != null && list.some(o => o.id === id)) return id
  }
  return list[0]?.id ?? null
}

function RoleBadge({ role }: { role: string }) {
  return (
    <span className="font-label text-[10px] font-semibold uppercase tracking-[0.1em] px-1.5 py-[3px] border border-line-str text-ink bg-surface">
      {role || 'none'}
    </span>
  )
}

function Notice({ error, info }: { error?: string | null; info?: string | null }) {
  if (error) return <p className="m-0 text-[12.5px] text-danger-ink mt-2">{error}</p>
  if (info) return <p className="m-0 text-[12.5px] text-success-ink mt-2">{info}</p>
  return null
}

export function Orgs() {
  const { me, loading: authLoading, isAdmin } = useAuth()
  const [searchParams] = useSearchParams()
  /**
   * The team a `?team=<id>` link names, read once, when the page mounts.
   *
   * Once on purpose: the parameter is an arrival, not page state. `idParam`
   * answers a positive integer or null, so a hand-edited `?team=abc` is a URL
   * that names no team rather than an error (v2/docs/url-state.md: parse
   * defensively, never throw, never show an error for it).
   */
  const [linkedTeamId] = useState(() => idParam.parse(searchParams.get(TEAM_PARAM) ?? ''))
  /**
   * The team the link resolved to, handed to the org detail for the first commit
   * that shows it and then let go of — see the effect that clears it.
   */
  const [linkedTeam, setLinkedTeam] = useState<Team | null>(null)
  const [orgs, setOrgs] = useState<Org[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState<string | null>(null)
  const [selectedId, setSelectedId] = useState<number | null>(null)

  const [newOrg, setNewOrg] = useState({ name: '', slug: '', owner: '' })
  const [showNew, setShowNew] = useState(false)
  const [creating, setCreating] = useState(false)
  const [createError, setCreateError] = useState<string | null>(null)
  const [createInfo, setCreateInfo] = useState<string | null>(null)

  const reload = useCallback(() => {
    return api.listOrgs()
      .then(list => {
        setOrgs(list)
        setError(null)
        setSelectedId(prev => settleOrgId(list, prev))
      })
      .catch(e => setError(errMsg(e, 'Failed to load orgs')))
      .finally(() => setLoading(false))
  }, [])

  /**
   * The page's first load: the org list, and — when the URL names a team — that
   * team's org already selected when anything renders.
   *
   * Both reads finish before the first `set*`, so the org detail mounts once, on
   * the org the link names. Letting `reload()` load the list and then correcting
   * the selection would mount the default org's detail (its members, its teams,
   * its requests) and throw it away — a flash of the wrong org on the one journey
   * this ticket exists to fix.
   */
  useEffect(() => {
    if (authLoading) return
    let cancelled = false
    ;(async () => {
      // The team names the org; the list decides whether that org is this viewer's
      // to see. Neither needs the other, so they go together.
      const [team, orgAnswer] = await Promise.all([
        linkedTeamId == null
          ? Promise.resolve(null)
          : api.getTeam(linkedTeamId).then(r => r.team).catch(() => null),
        api.listOrgs()
          .then(list => ({ list, failure: null as unknown }))
          .catch((failure: unknown) => ({ list: [] as Org[], failure })),
      ])
      if (cancelled) return
      // One synchronous block after the last await: React batches these into one
      // render, which is what keeps the org detail from mounting twice.
      if (orgAnswer.failure) {
        setError(errMsg(orgAnswer.failure, 'Failed to load orgs'))
      } else {
        const { list } = orgAnswer
        // An org the viewer cannot see cannot be selected: a link to a team in an
        // org outside their list falls back to today's page, not an empty one.
        const target = team && list.some(o => o.id === team.org_id) ? team : null
        setOrgs(list)
        setError(null)
        setLinkedTeam(target)
        setSelectedId(settleOrgId(list, target?.org_id))
      }
      setLoading(false)
    })()
    return () => { cancelled = true }
  }, [authLoading, linkedTeamId])

  /**
   * Let go of the link's team after the commit that opened it.
   *
   * `?team=` says where to land, not where to be. Kept live, it would re-open
   * that team's row and its Inbox access section every time the Teams tab or
   * another org remounts `OrgDetail`/`OrgTeams`, yanking a reader back to a row
   * they had closed. Each level captures what it needs when *it* mounts (the tab,
   * the expanded row, the open section), so clearing this changes nothing on
   * screen — and a reload re-reads the URL and lands there again, which is the
   * point of a link.
   */
  useEffect(() => {
    if (linkedTeam) setLinkedTeam(null)
  }, [linkedTeam])

  async function handleCreate(e: React.FormEvent) {
    e.preventDefault()
    setCreating(true)
    setCreateError(null)
    setCreateInfo(null)
    try {
      const r = await api.createOrg({
        name: newOrg.name.trim(),
        ...(newOrg.slug.trim() ? { slug: newOrg.slug.trim() } : {}),
        ...(newOrg.owner.trim() ? { owner: newOrg.owner.trim().toLowerCase() } : {}),
      })
      setNewOrg({ name: '', slug: '', owner: '' })
      setCreateInfo(r.owner_invite
        ? `Created ${r.org.name}; ${r.owner_invite.email} will become owner when they first sign in.`
        : `Created ${r.org.name}.`)
      await reload()
      setSelectedId(r.org.id)
    } catch (e) {
      setCreateError(errMsg(e, 'Create failed'))
    } finally {
      setCreating(false)
    }
  }

  const selected = orgs.find(o => o.id === selectedId) ?? null

  if (authLoading) {
    return (
      <div className="min-h-full flex items-center justify-center" style={{ background: 'var(--bg)' }}>
        <BandLoader label="Loading teams and orgs" />
      </div>
    )
  }

  return (
    <div className="min-h-full" style={{ background: 'var(--bg)' }}>
      <PageHeader crumb={isAdmin ? 'Admin' : 'Organization'} title="Teams & orgs"
        meta="Orgs own projects; teams are how people and agents get access to them."
        actions={isAdmin ? <button type="button" className="amp-btn amp-btn-primary" onClick={() => setShowNew(v => !v)} aria-expanded={showNew}><Plus size={12} />New org</button> : undefined} />

      <main className="px-3 sm:px-7 py-4 sm:py-5 grid grid-cols-[minmax(0,1fr)] gap-4" data-testid="orgs-body">
        {error && (
          <div className="amp-panel px-4 py-3 text-[13px] text-danger-ink">
            {error}
          </div>
        )}

        {isAdmin && showNew && (
          <section className="amp-panel p-4 grid gap-3">
            <span className="amp-label">New organization</span>
            <form onSubmit={handleCreate} className="flex flex-wrap items-start gap-2">
              <input
                required placeholder="Name" value={newOrg.name}
                onChange={e => setNewOrg(f => ({ ...f, name: e.target.value }))}
                className={fieldCls}
              />
              <input
                placeholder="Slug (optional)" value={newOrg.slug}
                onChange={e => setNewOrg(f => ({ ...f, slug: e.target.value.toLowerCase() }))}
                className={`${fieldCls} font-mono`}
              />
              <input
                type="email" placeholder="Owner email (optional, defaults to you)" value={newOrg.owner}
                onChange={e => setNewOrg(f => ({ ...f, owner: e.target.value }))}
                className={`${fieldCls} min-w-[280px]`}
              />
              <button type="submit" disabled={creating || !newOrg.name.trim()} className={primaryBtnCls}>
                {creating ? <Loader2 size={14} className="animate-spin" /> : <Plus size={14} />}
                Create
              </button>
            </form>
            <Notice error={createError} info={createInfo} />
          </section>
        )}

        <section className="grid grid-cols-1 md:grid-cols-[240px_minmax(0,1fr)] gap-4 items-start">
          {/* Org list */}
          <div className="amp-panel">
            <div className="px-4 py-3 border-b border-line"><span className="amp-label">{isAdmin ? 'All organizations' : 'My organizations'}</span></div>
            {loading ? (
              <div className="p-4"><Loader2 size={16} className="text-ink-3 animate-spin" /></div>
            ) : orgs.length === 0 ? (
              <p className="m-0 p-4 text-[12.5px] text-ink-2">
                {isAdmin ? 'No organizations yet.' : "You're not a member of any organization yet."}
              </p>
            ) : (
              <div>
                {orgs.map(o => {
                  const active = o.id === selectedId
                  return (
                    <button
                      key={o.id}
                      onClick={() => setSelectedId(o.id)}
                      aria-current={active ? 'true' : undefined}
                      className={`w-full text-left px-4 py-2.5 border-b border-line last:border-b-0 cursor-pointer ${active ? 'bg-[color-mix(in_srgb,var(--accent)_6%,var(--surface))]' : 'hover:bg-surface-2'}`}
                      style={active ? { boxShadow: 'inset 3px 0 0 var(--accent)' } : undefined}
                    >
                      <div className="text-[13.5px] font-semibold truncate text-ink">{o.name}</div>
                      <div className="flex items-center gap-1.5 mt-0.5">
                        <span className="amp-num text-[10.5px] text-ink-3 truncate">{o.slug}</span>
                        {o.my_role && <RoleBadge role={o.my_role} />}
                      </div>
                    </button>
                  )
                })}
              </div>
            )}
          </div>

          {/* Selected org */}
          <div className="min-w-0">
            {selected && (
              <OrgDetail
                key={selected.id}
                org={selected}
                isGlobalAdmin={isAdmin}
                meId={me?.user_id}
                onChanged={reload}
                openTeamId={linkedTeam?.org_id === selected.id ? linkedTeam.id : undefined}
              />
            )}
          </div>
        </section>
      </main>
    </div>
  )
}

/* ─── Org detail ─────────────────────────────────────────────────────────── */

type Tab = 'members' | 'teams' | 'invites' | 'webhooks' | 'audit' | 'settings'

function OrgDetail({ org, isGlobalAdmin, meId, onChanged, openTeamId }: {
  org: Org
  isGlobalAdmin: boolean
  meId?: number
  onChanged: () => Promise<void>
  /** The team a `?team=` link asked to open, when it belongs to this org (AMP #4910). Read once, on mount. */
  openTeamId?: number
}) {
  const canManage = isGlobalAdmin || org.my_role === 'owner' || org.my_role === 'admin'
  const canGrantOwner = isGlobalAdmin || org.my_role === 'owner'
  // A link that names a team lands on the tab its row lives on, not on Members.
  const [tab, setTab] = useState<Tab>(openTeamId != null ? 'teams' : 'members')
  const [renaming, setRenaming] = useState(false)
  const [name, setName] = useState(org.name)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [confirmDelete, setConfirmDelete] = useState(false)

  const rename = async () => {
    setBusy(true); setError(null)
    try { await api.renameOrg(org.id, name.trim()); setRenaming(false); await onChanged() }
    catch (e) { setError(errMsg(e, 'Rename failed')) }
    finally { setBusy(false) }
  }

  const remove = async () => {
    setBusy(true); setError(null)
    try { await api.deleteOrg(org.id); setConfirmDelete(false); await onChanged() }
    catch (e) { setError(errMsg(e, 'Delete failed')) }
    finally { setBusy(false) }
  }

  return (
    <div className="amp-panel amp-panel-top">
      <div className="flex items-center gap-3 px-5 pt-4 pb-3">
        {renaming ? (
          <div className="flex items-center gap-2 flex-1">
            <input autoFocus value={name} onChange={e => setName(e.target.value)} className={`${fieldCls} flex-1`} />
            <button onClick={rename} disabled={busy || !name.trim()} className="amp-btn amp-btn-primary amp-btn-sm" title="Save" aria-label="Save name">
              <Check size={14} />
            </button>
            <button onClick={() => { setRenaming(false); setName(org.name) }} className="amp-btn amp-btn-ghost amp-btn-sm" title="Cancel" aria-label="Cancel rename">
              <X size={14} />
            </button>
          </div>
        ) : (
          <>
            <div className="min-w-0 flex-1">
              <span className="amp-label">Organization · <span className="amp-num tracking-normal">{org.slug}</span></span>
              <h2 className="amp-heading m-0 mt-1.5 text-[20px] text-ink truncate">{org.name}</h2>
            </div>
            <Link to={`/orgs/${org.id}/kb`} title="The org's knowledge base: brand, process, standards"
              className="amp-btn amp-btn-sm">
              <BookOpen size={12} />Org KB
            </Link>
            {canManage && (
              <button onClick={() => setRenaming(true)} className="amp-btn amp-btn-ghost amp-btn-sm" title="Rename org" aria-label="Rename org">
                <Pencil size={13} />
              </button>
            )}
            {canGrantOwner && (
              <button onClick={() => { setError(null); setConfirmDelete(true) }} className="amp-btn amp-btn-ghost amp-btn-sm hover:!text-danger-ink" title="Delete org" aria-label="Delete org">
                <Trash2 size={13} />
              </button>
            )}
          </>
        )}
      </div>
      {error && !confirmDelete && <p className="m-0 px-5 pb-3 text-[12.5px] text-danger-ink">{error}</p>}

      {/* On a phone the six tabs are wider than the screen: they scroll sideways in their own
          row instead of widening the page (AMP #6359). Desktop keeps the plain row. */}
      <div className="flex border-b border-line px-3 max-sm:overflow-x-auto" data-testid="org-tabs">
        {(canManage ? ['members', 'teams', 'invites', 'webhooks', 'audit', 'settings'] as const : ['members', 'teams', 'invites'] as const).map(t => (
          <button
            key={t}
            onClick={() => setTab(t)}
            className={`font-label text-[12px] font-semibold uppercase tracking-[0.16em] px-3.5 pt-2.5 pb-2 border-b-2 -mb-px max-sm:mb-0 max-sm:flex-shrink-0 max-sm:whitespace-nowrap cursor-pointer ${
              tab === t ? 'border-accent text-ink' : 'border-transparent text-ink-3 hover:text-ink-2'
            }`}
          >
            {t === 'invites' ? 'Pending invites' : t === 'audit' ? 'Audit log' : t}
          </button>
        ))}
      </div>

      <div className="p-5">
      {tab === 'members' && <OrgMembers org={org} canManage={canManage} canGrantOwner={canGrantOwner} meId={meId} />}
      {tab === 'teams' && <OrgTeams org={org} canManage={canManage} meId={meId} openTeamId={openTeamId} />}
      {tab === 'invites' && <OrgInvites org={org} canManage={canManage} />}
      {tab === 'webhooks' && (
        <div className="space-y-3">
          <p className="text-xs text-ink-2 leading-relaxed">
            Org webhooks fire for every project in {org.name}. Pick "Audit log entries" to stream this org's audit entries to a SIEM or a Slack channel. Sign-ins, accounts and API tokens belong to no org: global admins stream those with an instance webhook (Admin › Audit log).
          </p>
          <WebhooksPanel orgId={org.id} canManage={canManage} />
        </div>
      )}
      {tab === 'audit' && <AuditLogPanel orgId={org.id} verify />}
      {tab === 'settings' && canManage && (
        <div className="space-y-6">
          <OrgReceiptsSetting key={org.id} org={org} />
          <OrgRemoteControlSetting orgId={org.id} />
        </div>
      )}
      </div>

      {confirmDelete && (
        <ConfirmDeleteModal
          title={`Delete "${org.name}"`}
          description="This permanently deletes the organization, its teams, memberships, and their knowledge bases."
          onClose={() => setConfirmDelete(false)}
          onConfirm={remove}
          deleting={busy}
          error={error}
        />
      )}
    </div>
  )
}

/* ─── Members ────────────────────────────────────────────────────────────── */

function OrgMembers({ org, canManage, canGrantOwner, meId }: { org: Org; canManage: boolean; canGrantOwner: boolean; meId?: number }) {
  const [members, setMembers] = useState<Member[]>([])
  const [loading, setLoading] = useState(true)
  const [busyId, setBusyId] = useState<number | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [info, setInfo] = useState<string | null>(null)
  const [email, setEmail] = useState('')
  const [role, setRole] = useState<OrgRole>('member')
  const [adding, setAdding] = useState(false)

  // A load still in flight when the panel unmounts (a tab switch, or a test's
  // teardown) must not set state afterwards: in a torn-down jsdom React's
  // dispatchSetState throws `window is not defined` (AMP #6223).
  const mounted = useRef(true)
  useEffect(() => {
    mounted.current = true
    return () => { mounted.current = false }
  }, [])

  const reload = useCallback(() => {
    return api.listOrgMembers(org.id)
      .then(ms => { if (mounted.current) setMembers(ms) })
      .catch(e => { if (mounted.current) setError(errMsg(e, 'Failed to load members')) })
      .finally(() => { if (mounted.current) setLoading(false) })
  }, [org.id])

  useEffect(() => { reload() }, [reload])

  const act = async (userId: number, fn: () => Promise<unknown>) => {
    setBusyId(userId); setError(null); setInfo(null)
    try { await fn(); await reload() }
    catch (e) { setError(errMsg(e, 'Update failed')) }
    finally { setBusyId(null) }
  }

  async function handleAdd(e: React.FormEvent) {
    e.preventDefault()
    const who = email.trim().toLowerCase()
    setAdding(true); setError(null); setInfo(null)
    try {
      const r = await api.addOrgMember(org.id, who, role)
      setInfo(addedMessage(who, r))
      setEmail('')
      await reload()
    } catch (e) {
      setError(errMsg(e, 'Add failed'))
    } finally {
      setAdding(false)
    }
  }

  return (
    <div>
      {canManage && (
        <form onSubmit={handleAdd} className="flex flex-wrap items-start gap-2 mb-4" aria-label={`Invite to ${org.name}`}>
          <input type="email" required placeholder="email@example.com" aria-label="Email to invite" value={email} onChange={e => setEmail(e.target.value)} className={`${fieldCls} flex-1 min-w-[220px]`} />
          <select value={role} onChange={e => setRole(e.target.value as OrgRole)} className={fieldCls} aria-label="Role">
            <option value="member">Member</option>
            <option value="admin">Admin</option>
            {canGrantOwner && <option value="owner">Owner</option>}
          </select>
          <button type="submit" disabled={adding} className={primaryBtnCls}>
            {adding ? <Loader2 size={14} className="animate-spin" /> : <UserPlus size={14} />}
            Invite
          </button>
          <p className="basis-full m-0 text-[12px] text-ink-3">Someone already on AMP is added now; anyone else gets an invite, accepted when they first sign in.</p>
        </form>
      )}
      <Notice error={error} info={info} />

      {loading ? (
        <Loader2 size={18} className="text-primary animate-spin mt-3" />
      ) : (
        <div className="border border-line overflow-x-auto mt-3">
          <table className="w-full text-sm">
            <thead>
              <tr className="text-left bg-surface-2">
                <th className="amp-label px-4 py-2.5 border-b border-line">Email</th>
                <th className="amp-label px-4 py-2.5 border-b border-line">Name</th>
                <th className="amp-label px-4 py-2.5 border-b border-line w-32">Role</th>
                {canManage && <th className="amp-label px-4 py-2.5 border-b border-line w-12" />}
              </tr>
            </thead>
            <tbody>
              {members.map(m => {
                // Only owners may grant or take away the owner role.
                const editable = canManage && (canGrantOwner || m.role !== 'owner')
                return (
                  <tr key={m.user_id} className="border-t border-line">
                    <td className="px-4 py-2 text-ink">
                      <span className="flex items-center gap-1.5 flex-wrap">
                        <span>{m.email}{m.user_id === meId && <span className="text-ink-3"> (you)</span>}</span>
                        <AccountBadges kind={m.kind} disabled={m.disabled} />
                      </span>
                    </td>
                    <td className="px-4 py-2 text-ink-2">{m.display_name || '—'}</td>
                    <td className="px-4 py-2">
                      {editable ? (
                        <select
                          value={m.role}
                          disabled={busyId === m.user_id}
                          onChange={e => act(m.user_id, () => api.setOrgMemberRole(org.id, m.user_id, e.target.value as OrgRole))}
                          className={smallSelectCls}
                        >
                          <option value="member">Member</option>
                          <option value="admin">Admin</option>
                          {canGrantOwner && <option value="owner">Owner</option>}
                        </select>
                      ) : (
                        <RoleBadge role={m.role} />
                      )}
                    </td>
                    {canManage && (
                      <td className="px-4 py-2">
                        {editable && (
                          <button
                            onClick={() => { if (confirm(`Remove ${m.email} from ${org.name}?`)) act(m.user_id, () => api.removeOrgMember(org.id, m.user_id)) }}
                            disabled={busyId === m.user_id}
                            title="Remove from org"
                            className={iconBtnCls}
                          >
                            <Trash2 size={14} />
                          </button>
                        )}
                      </td>
                    )}
                  </tr>
                )
              })}
              {members.length === 0 && (
                <tr><td colSpan={4} className="px-4 py-6 text-center text-ink-3 text-sm">No members</td></tr>
              )}
            </tbody>
          </table>
        </div>
      )}
    </div>
  )
}

/* ─── Teams ──────────────────────────────────────────────────────────────── */

function OrgTeams({ org, canManage, meId, openTeamId }: {
  org: Org
  canManage: boolean
  meId?: number
  /** The team a `?team=` link asked to open (AMP #4910). Read on mount only. */
  openTeamId?: number
}) {
  const [teams, setTeams] = useState<Team[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState<string | null>(null)
  const [newName, setNewName] = useState('')
  const [creating, setCreating] = useState(false)
  const [expanded, setExpanded] = useState<number | null>(openTeamId ?? null)
  /**
   * The team the link named, held for this panel's lifetime.
   *
   * Its row mounts later than the arrival — as soon as this org's teams answer —
   * so the "open its access section" fact has to outlive the page's own hand-off
   * of `?team=`. It only decides the *initial* state of that row's section: a
   * reader who closes it keeps it closed.
   */
  const [arrivalTeamId] = useState<number | null>(openTeamId ?? null)

  const reload = useCallback(() => {
    return api.listOrgTeams(org.id)
      .then(setTeams)
      .catch(e => setError(errMsg(e, 'Failed to load teams')))
      .finally(() => setLoading(false))
  }, [org.id])

  useEffect(() => { reload() }, [reload])

  async function handleCreate(e: React.FormEvent) {
    e.preventDefault()
    setCreating(true); setError(null)
    try {
      const t = await api.createTeam(org.id, newName.trim())
      setNewName('')
      await reload()
      setExpanded(t.id)
    } catch (e) {
      setError(errMsg(e, 'Create failed'))
    } finally {
      setCreating(false)
    }
  }

  return (
    <div>
      {canManage && (
        <form onSubmit={handleCreate} className="flex items-start gap-2 mb-4">
          <input required placeholder="New team name" value={newName} onChange={e => setNewName(e.target.value)} className={`${fieldCls} flex-1`} />
          <button type="submit" disabled={creating || !newName.trim()} className={primaryBtnCls}>
            {creating ? <Loader2 size={14} className="animate-spin" /> : <Plus size={14} />}
            Create team
          </button>
        </form>
      )}
      <Notice error={error} />

      {loading ? (
        <Loader2 size={18} className="text-primary animate-spin mt-3" />
      ) : (
        <div className="border border-line overflow-hidden mt-3">
          {teams.length === 0 && <div className="px-4 py-6 text-center text-ink-3 text-sm">No teams yet</div>}
          {teams.map((t, i) => (
            <TeamRow
              key={t.id}
              team={t}
              first={i === 0}
              canManageOrg={canManage}
              meId={meId}
              expanded={expanded === t.id}
              onToggle={() => setExpanded(expanded === t.id ? null : t.id)}
              onChanged={reload}
              openAccess={arrivalTeamId === t.id}
            />
          ))}
        </div>
      )}
    </div>
  )
}

function TeamRow({ team, first, canManageOrg, meId, expanded, onToggle, onChanged, openAccess = false }: {
  team: Team
  first: boolean
  canManageOrg: boolean
  meId?: number
  expanded: boolean
  onToggle: () => void
  onChanged: () => Promise<void>
  /** Whether a `?team=` link asked for this row's Inbox access section (AMP #4910). Read on mount only. */
  openAccess?: boolean
}) {
  const { me, isAdmin } = useAuth()
  const [renaming, setRenaming] = useState(false)
  const [name, setName] = useState(team.name)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [confirmDelete, setConfirmDelete] = useState(false)
  /**
   * Whether to offer the action at all.
   *
   * The panel's own hint (`canManageSubmitAccess`), not a second rule: the entry
   * point and the panel it opens must not be able to disagree about who is a
   * manager. Deliberately optimistic — the server's `RequireTeamManager` is the
   * gate on every write (see lib/requestAccess).
   */
  const canAdministerAccess = canManageSubmitAccess(me, team, isAdmin)
  /**
   * Whether this team's inbox-access section is open (AMP #4877).
   *
   * A team's own state, not the org's: two teams can be expanded at different
   * times, and closing this section is how the panel's `onClose` collapses it —
   * the page's expanded team, its scroll and its other rows are untouched.
   *
   * A `?team=` link (#4910) opens it on arrival, but only for a viewer who may
   * manage it: the ticket that landed this journey is explicit that anybody else
   * gets the expanded row and no section, so the section's initial state and the
   * action's gate are the same fact rather than two that could drift.
   */
  const [accessOpen, setAccessOpen] = useState(openAccess && canAdministerAccess)
  const accessId = `team-access-${team.id}`
  /**
   * Open the section, expanding the row first when it is collapsed.
   *
   * The section only exists inside an expanded row, so an action that merely
   * flipped a hidden flag would be a control that visibly does nothing. Expanding
   * is the row's own `onToggle`; nothing else on the page changes.
   */
  const toggleAccess = () => {
    if (!expanded) { onToggle(); setAccessOpen(true); return }
    setAccessOpen(open => !open)
  }

  const rename = async () => {
    setBusy(true); setError(null)
    try { await api.renameTeam(team.id, name.trim()); setRenaming(false); await onChanged() }
    catch (e) { setError(errMsg(e, 'Rename failed')) }
    finally { setBusy(false) }
  }

  const remove = async () => {
    setBusy(true); setError(null)
    try { await api.deleteTeam(team.id); setConfirmDelete(false); await onChanged() }
    catch (e) { setError(errMsg(e, 'Delete failed')) }
    finally { setBusy(false) }
  }

  return (
    <div className={first ? '' : 'border-t border-line'}>
      {/* The row wraps at phone width and the toggle takes the first line
          (artifact 112 v1's `.teamrow` / `.teamtoggle` rules, which use 720 px):
          the actions — Inbox, KB, Inbox access, rename, delete — then sit on
          their own line instead of pushing the last of them off the screen. */}
      <div className="flex flex-wrap items-center gap-2 px-4 py-2.5">
        <button onClick={onToggle} className="flex items-center gap-2 flex-1 min-w-0 max-[720px]:basis-full text-left cursor-pointer">
          <span className="text-ink-3">{expanded ? <ChevronDown size={13} /> : <ChevronRight size={13} />}</span>
          <Users size={13} className="text-ink-3 flex-shrink-0" />
          {!renaming && <span className="text-sm text-ink truncate">{team.name}</span>}
        </button>
        {!renaming && (
          <>
            {/* The team's request inbox (AMP #3988). Beside the KB because this is the
                page that lists teams and their members: the two team-scoped surfaces
                a person gets to from "Teams & orgs" belong together. */}
            <Link to={teamInboxPath(team.id)} title="The team's request inbox (team members, and its org's owners and admins)"
              className="amp-btn amp-btn-ghost amp-btn-sm">
              <Inbox size={12} />Inbox
            </Link>
            <Link to={`/teams/${team.id}/kb`} title="The team's knowledge base (team members only)"
              className="amp-btn amp-btn-ghost amp-btn-sm">
              <BookOpen size={12} />KB
            </Link>
            {/* Who may send requests to this team's inbox (AMP #4877, approved
                mockup artifact 112 v1). An outlined button rather than a ghost
                one: it opens a section of this row, where Inbox and KB are page
                links. Managers only — a viewer with neither standing gets no
                action, and no dead end. */}
            {canAdministerAccess && (
              <button type="button" onClick={toggleAccess}
                aria-expanded={expanded && accessOpen} aria-controls={expanded && accessOpen ? accessId : undefined}
                aria-label={`Inbox access for ${team.name}`}
                title="Who may send requests to this team's inbox"
                className="amp-btn amp-btn-sm">
                <ShieldCheck size={12} />Inbox access
              </button>
            )}
          </>
        )}
        {renaming ? (
          <div className="flex items-center gap-1.5">
            <input autoFocus value={name} onChange={e => setName(e.target.value)} className={`${fieldCls} py-1`} />
            <button onClick={rename} disabled={busy || !name.trim()} className="p-1 text-success cursor-pointer disabled:opacity-50" title="Save"><Check size={13} /></button>
            <button onClick={() => { setRenaming(false); setName(team.name) }} className="p-1 text-ink-2 cursor-pointer" title="Cancel"><X size={13} /></button>
          </div>
        ) : canManageOrg && (
          <>
            <button onClick={() => setRenaming(true)} className="p-1 text-ink-2 hover:text-ink cursor-pointer" title="Rename team"><Pencil size={12} /></button>
            <button onClick={() => { setError(null); setConfirmDelete(true) }} className={`p-1 ${iconBtnCls}`} title="Delete team"><Trash2 size={13} /></button>
          </>
        )}
      </div>
      {error && !confirmDelete && <p className="text-xs text-danger-ink px-4 pb-2">{error}</p>}
      {expanded && <TeamMembers teamId={team.id} canManageOrg={canManageOrg} meId={meId} />}
      {/* The inbox-access section: inside the expanded row, beneath the members,
          on the same surface and at the same left indent (artifact 112 v1). It is
          the panel itself, unmoved — no field, control or sentence is restated
          here, and `onClose` collapses the section rather than the row. */}
      {expanded && accessOpen && canAdministerAccess && (
        <section id={accessId} aria-labelledby={`${accessId}-h`}
          className="mr-4 mb-4 ml-4 border border-line sm:ml-10"
          style={{ background: 'var(--surface)', borderRadius: 'var(--radius)' }}>
          <div className="flex flex-col gap-2 px-3.5 py-3 border-b border-line sm:flex-row sm:flex-wrap sm:items-center sm:gap-2.5">
            <ShieldCheck size={14} className="hidden flex-shrink-0 text-ink-3 sm:block" aria-hidden="true" />
            <div className="min-w-0 flex-1">
              <span id={`${accessId}-h`} className="amp-label">Team inbox · submit access</span>
              <p className="m-0 mt-1 text-[12.5px] leading-snug text-ink-2">
                Who may send requests to {team.name}’s inbox. This is part of the team’s access — nothing here is a
                separate admin page.
              </p>
            </div>
            <Link to={teamInboxPath(team.id)} className="amp-btn amp-btn-ghost amp-btn-sm self-start"
              title="Open the inbox queue">
              Open inbox<ArrowUpRight size={11} />
            </Link>
          </div>
          <div className="grid gap-4 px-3.5 py-3.5">
            <RequestAccessPanel
              teamId={team.id}
              team={team}
              me={me}
              isAdmin={isAdmin}
              meId={meId}
              onClose={() => setAccessOpen(false)}
            />
          </div>
        </section>
      )}
      {confirmDelete && (
        <ConfirmDeleteModal
          title={`Delete team "${team.name}"`}
          description="This also deletes the team's knowledge base. A team that is a project's only owner team can't be deleted."
          onClose={() => setConfirmDelete(false)}
          onConfirm={remove}
          deleting={busy}
          error={error}
        />
      )}
    </div>
  )
}

function TeamMembers({ teamId, canManageOrg, meId }: { teamId: number; canManageOrg: boolean; meId?: number }) {
  const [members, setMembers] = useState<Member[]>([])
  const [loading, setLoading] = useState(true)
  const [busyId, setBusyId] = useState<number | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [info, setInfo] = useState<string | null>(null)
  const [email, setEmail] = useState('')
  const [role, setRole] = useState<TeamRole>('member')
  const [adding, setAdding] = useState(false)

  const reload = useCallback(() => {
    return api.getTeam(teamId)
      .then(r => setMembers(r.members))
      .catch(e => setError(errMsg(e, 'Failed to load team')))
      .finally(() => setLoading(false))
  }, [teamId])

  useEffect(() => { reload() }, [reload])

  // Team leads manage their own team's members; org admins manage any team.
  const isLead = meId != null && members.some(m => m.user_id === meId && m.role === 'lead')
  const canManage = canManageOrg || isLead

  const act = async (userId: number, fn: () => Promise<unknown>) => {
    setBusyId(userId); setError(null); setInfo(null)
    try { await fn(); await reload() }
    catch (e) { setError(errMsg(e, 'Update failed')) }
    finally { setBusyId(null) }
  }

  async function handleAdd(e: React.FormEvent) {
    e.preventDefault()
    const who = email.trim().toLowerCase()
    setAdding(true); setError(null); setInfo(null)
    try {
      const r = await api.addTeamMember(teamId, who, role)
      setInfo(addedMessage(who, r))
      setEmail('')
      await reload()
    } catch (e) {
      setError(errMsg(e, 'Add failed'))
    } finally {
      setAdding(false)
    }
  }

  return (
    <div className="px-4 pb-4 pl-10 space-y-3" style={{ background: 'var(--surface-2)' }}>
      {loading ? (
        <Loader2 size={16} className="text-primary animate-spin" />
      ) : (
        <>
          <div className="space-y-1 pt-2">
            {members.length === 0 && <p className="text-xs text-ink-3">No members</p>}
            {members.map(m => (
              <div key={m.user_id} className="flex items-center gap-3 py-1">
                <span className="text-sm text-ink flex-1 truncate" title={m.email}>
                  {personName(m)} <span className="text-xs text-ink-3">{m.email}{m.user_id === meId ? ' (you)' : ''}</span>
                  {' '}<AccountBadges kind={m.kind} disabled={m.disabled} />
                </span>
                {canManage ? (
                  <>
                    <select
                      value={m.role}
                      disabled={busyId === m.user_id}
                      onChange={e => act(m.user_id, () => api.setTeamMemberRole(teamId, m.user_id, e.target.value as TeamRole))}
                      className={smallSelectCls}
                    >
                      <option value="member">Member</option>
                      <option value="lead">Lead</option>
                    </select>
                    <button
                      onClick={() => act(m.user_id, () => api.removeTeamMember(teamId, m.user_id))}
                      disabled={busyId === m.user_id}
                      title="Remove from team"
                      className={iconBtnCls}
                    >
                      <Trash2 size={13} />
                    </button>
                  </>
                ) : (
                  <RoleBadge role={m.role} />
                )}
              </div>
            ))}
          </div>
          {canManage && (
            <form onSubmit={handleAdd} className="flex flex-wrap items-start gap-2">
              <input type="email" required placeholder="email@example.com" value={email} onChange={e => setEmail(e.target.value)} className={`${fieldCls} py-1.5 flex-1 min-w-[200px]`} />
              <select value={role} onChange={e => setRole(e.target.value as TeamRole)} className={`${fieldCls} py-1.5`}>
                <option value="member">Member</option>
                <option value="lead">Lead</option>
              </select>
              <button type="submit" disabled={adding} className={`${primaryBtnCls} py-1.5`} style={{ background: 'var(--primary)' }}>
                {adding ? <Loader2 size={13} className="animate-spin" /> : <UserPlus size={13} />}
                Add
              </button>
            </form>
          )}
          <Notice error={error} info={info} />
        </>
      )}
    </div>
  )
}

/* ─── Invites ────────────────────────────────────────────────────────────── */

function OrgInvites({ org, canManage }: { org: Org; canManage: boolean }) {
  const [invites, setInvites] = useState<Invite[]>([])
  const [teams, setTeams] = useState<Team[]>([])
  const [loading, setLoading] = useState(true)
  const [busyId, setBusyId] = useState<number | null>(null)
  const [error, setError] = useState<string | null>(null)

  const reload = useCallback(() => {
    return Promise.all([api.listOrgInvites(org.id), api.listOrgTeams(org.id).catch(() => [] as Team[])])
      .then(([inv, t]) => { setInvites(inv); setTeams(t) })
      .catch(e => setError(errMsg(e, 'Failed to load invites')))
      .finally(() => setLoading(false))
  }, [org.id])

  useEffect(() => { reload() }, [reload])

  const revoke = async (id: number) => {
    setBusyId(id); setError(null)
    try { await api.revokeInvite(org.id, id); await reload() }
    catch (e) { setError(errMsg(e, 'Revoke failed')) }
    finally { setBusyId(null) }
  }

  const teamName = (id?: number | null) => id == null ? null : teams.find(t => t.id === id)?.name ?? `Team #${id}`

  return (
    <div>
      <p className="text-xs text-ink-3 mb-3">
        Invites are created when you add someone by an email that hasn't signed in yet. They're accepted automatically on first sign-in.
      </p>
      <Notice error={error} />
      {loading ? (
        <Loader2 size={18} className="text-primary animate-spin mt-3" />
      ) : (
        <div className="border border-line overflow-x-auto mt-3">
          <table className="w-full text-sm">
            <thead>
              <tr className="text-left bg-surface-2">
                <th className="amp-label px-4 py-2.5 border-b border-line">Email</th>
                <th className="amp-label px-4 py-2.5 border-b border-line">Org role</th>
                <th className="amp-label px-4 py-2.5 border-b border-line">Team</th>
                <th className="amp-label px-4 py-2.5 border-b border-line">Sent</th>
                {canManage && <th className="amp-label px-4 py-2.5 border-b border-line w-12" />}
              </tr>
            </thead>
            <tbody>
              {invites.map(inv => (
                <tr key={inv.id} className="border-t border-line">
                  <td className="px-4 py-2 text-ink">
                    <span className="flex items-center gap-1.5"><Mail size={12} className="text-ink-3" />{inv.email}</span>
                  </td>
                  <td className="px-4 py-2"><RoleBadge role={inv.org_role} /></td>
                  <td className="px-4 py-2 text-ink-2 text-xs">
                    {teamName(inv.team_id) ? <>{teamName(inv.team_id)} <span className="text-ink-3">({inv.team_role})</span></> : '—'}
                  </td>
                  <td className="px-4 py-2 text-ink-3 text-xs">{new Date(inv.created_at).toLocaleDateString()}</td>
                  {canManage && (
                    <td className="px-4 py-2">
                      <button onClick={() => revoke(inv.id)} disabled={busyId === inv.id} title="Revoke invite" className={iconBtnCls}>
                        <Trash2 size={14} />
                      </button>
                    </td>
                  )}
                </tr>
              ))}
              {invites.length === 0 && (
                <tr><td colSpan={5} className="px-4 py-6 text-center text-ink-3 text-sm">No pending invites</td></tr>
              )}
            </tbody>
          </table>
        </div>
      )}
    </div>
  )
}
