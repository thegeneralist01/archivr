// State and commands of the crawl monitor, kept outside React so the polling,
// decision and keyboard logic can be tested without a DOM. Components read it
// through useSyncExternalStore.

import { createPoller } from '../../crawl.js'
import {
  approveMode, decidable, fmt, hostKey, isClustered, isFinal, isLive, keepDecided,
  nodeStatus, opensNode, queueParams,
} from './crawlModel.js'

export const POLL_MS = 2000
export const NODE_LIMIT = 50
export const HOST_LIMIT = 20
export const HOST_PAGE = 100
export const HOST_PREVIEW = 15
export const QUEUE_PAGE = 120

const FATAL_MESSAGES = {
  401: 'Your session has ended. Sign in again to review this crawl.',
  403: 'You don’t have permission to review this crawl.',
  404: 'This crawl doesn’t exist, or it belongs to someone else.',
}

// The server requires UUIDs; randomUUID is missing outside secure contexts, getRandomValues is not.
function defaultUuid() {
  if (globalThis.crypto?.randomUUID) return globalThis.crypto.randomUUID()
  const b = globalThis.crypto.getRandomValues(new Uint8Array(16))
  b[6] = (b[6] & 0x0f) | 0x40
  b[8] = (b[8] & 0x3f) | 0x80
  const h = [...b].map(x => x.toString(16).padStart(2, '0')).join('')
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`
}

function newerRevisions(a, b) {
  if (!a) return b ? { ...b } : null
  if (!b) return a
  return {
    data: Math.max(a.data ?? 0, b.data ?? 0),
    policy: Math.max(a.policy ?? 0, b.policy ?? 0),
    classifier: Math.max(a.classifier ?? 0, b.classifier ?? 0),
  }
}

const sameRevisions = (a, b) => !!a && !!b && a.data === b.data && a.policy === b.policy && a.classifier === b.classifier

export function createCrawlStore({ api, archiveId, jobUid, notify = () => {}, timers = globalThis, uuid = defaultUuid }) {
  const listeners = new Set()
  // id → NodeSummary as last reported by the server.
  const index = new Map()
  let poller = null
  let disposed = false
  // Revisions the views were last fetched at; a poll that sees others refreshes them.
  let viewRevisions = null
  let loadPromise = null

  let state = {
    phase: 'loading', // loading | ready | error
    error: null,
    reconnecting: false,
    job: null,
    crawl: null,
    revisions: null,
    seedId: null,
    trees: {}, // parent id → TreeView
    flat: {}, // parent id → NodesPage of external children (unclustered columns)
    limits: {}, // parent id → { node, host }
    hostQuery: {}, // parent id → filter text
    showAllOutside: {}, // parent id → bool
    openHosts: {}, // hostKey → true
    hostNodes: {}, // hostKey → NodesPage
    path: [], // node ids, seed … focus
    selected: null, // { kind: 'node', id } | { kind: 'host', parent, host }
    details: {}, // node id → NodeDetail
    mode: 'columns',
    tab: 'details',
    wide: false,
    queue: { filter: 'all', group: 'host', search: '', limit: QUEUE_PAGE, ids: [], total: 0, loaded: false, totals: {} },
    decided: new Set(), // queue rows decided this session, kept in place
    overlay: {}, // node id → optimistic patch while a command is in flight
    undo: {}, // node id → command id of the decision that can still be undone
    preapprovedExternal: false,
    version: 0,
  }

  function set(patch) {
    state = { ...state, ...patch, version: state.version + 1 }
    for (const listener of listeners) listener()
  }

  function ingest(list) {
    for (const node of list || []) if (node && node.id != null) index.set(node.id, node)
  }

  function trackRevisions(revisions) {
    if (revisions) state.revisions = newerRevisions(state.revisions, revisions)
  }

  const node = id => {
    const base = index.get(id)
    const patch = state.overlay[id]
    return base && patch ? { ...base, ...patch } : base
  }
  const live = () => isLive(state.job, state.crawl)
  const limitsFor = parent => state.limits[parent] ?? { node: NODE_LIMIT, host: HOST_LIMIT }

  // ── Reads ────────────────────────────────────────────────────────────────
  async function loadColumn(parent) {
    const limits = limitsFor(parent)
    let tree = await api.getCrawlTree(archiveId, jobUid, {
      parent, node_limit: NODE_LIMIT, host_limit: HOST_LIMIT, host_q: state.hostQuery[parent] || undefined,
    })
    let nodeCursor = tree.in_scope?.next_cursor || tree.outside_prefix?.next_cursor
    let hostCursor = tree.external?.next_cursor
    // Each cursor is independent; retain already loaded pages while filling
    // the requested window. Server-side page limits never grow with the graph.
    while ((nodeCursor && Math.max(tree.in_scope.nodes.length, tree.outside_prefix.nodes.length) < limits.node)
      || (hostCursor && tree.external.hosts.length < limits.host)) {
      const wantNodes = nodeCursor && Math.max(tree.in_scope.nodes.length, tree.outside_prefix.nodes.length) < limits.node
      const wantHosts = hostCursor && tree.external.hosts.length < limits.host
      const next = await api.getCrawlTree(archiveId, jobUid, {
        parent, node_limit: NODE_LIMIT, host_limit: HOST_LIMIT,
        node_cursor: wantNodes ? nodeCursor : undefined, host_cursor: wantHosts ? hostCursor : undefined,
        host_q: state.hostQuery[parent] || undefined,
      })
      const merge = (a, b) => [...new Map([...a, ...b].map(value => [value.id ?? value.host, value])).values()]
      tree = { ...next,
        in_scope: wantNodes ? { ...next.in_scope, nodes: merge(tree.in_scope.nodes, next.in_scope.nodes) } : tree.in_scope,
        outside_prefix: wantNodes ? { ...next.outside_prefix, nodes: merge(tree.outside_prefix.nodes, next.outside_prefix.nodes) } : tree.outside_prefix,
        external: wantHosts ? { ...next.external, hosts: merge(tree.external.hosts, next.external.hosts) } : tree.external,
      }
      const nextNodeCursor = next.in_scope?.next_cursor || next.outside_prefix?.next_cursor
      const nextHostCursor = next.external?.next_cursor
      if (wantNodes) nodeCursor = nextNodeCursor === nodeCursor ? null : nextNodeCursor
      if (wantHosts) hostCursor = nextHostCursor === hostCursor ? null : nextHostCursor
    }
    ingest([tree.parent, ...(tree.lineage || []), ...(tree.in_scope?.nodes || []), ...(tree.outside_prefix?.nodes || [])])
    trackRevisions(tree.revisions)
    let flat = null
    if (!isClustered(tree) && tree.external?.total_urls > 0) {
      flat = await api.getCrawlNodes(archiveId, jobUid, { parent, scope_bucket: 'external_host', sort: 'discovery', limit: limits.node })
      ingest(flat.nodes)
      trackRevisions(flat.revisions)
    }
    if (disposed) return tree
    const patch = { trees: { ...state.trees, [parent]: tree } }
    if (flat || state.flat[parent]) patch.flat = { ...state.flat, [parent]: flat }
    set(patch)
    return tree
  }

  async function loadHostNodes(parent, host) {
    const page = await api.getCrawlNodes(archiveId, jobUid, { parent, host, sort: 'discovery', limit: NODE_LIMIT })
    ingest(page.nodes)
    trackRevisions(page.revisions)
    if (!disposed) set({ hostNodes: { ...state.hostNodes, [hostKey(parent, host)]: page } })
  }

  async function loadDetail(id) {
    const detail = await api.getCrawlNode(archiveId, jobUid, id)
    ingest([detail, detail.primary_parent, ...(detail.sources || []).map(s => s.from)])
    if (!disposed) set({ details: { ...state.details, [id]: detail } })
    return detail
  }

  let queueRequest = 0
  async function loadQueue() {
    const request = ++queueRequest
    const q = state.queue
    let page = await api.getCrawlNodes(archiveId, jobUid, queueParams(q, 50))
    let cursor = page.next_cursor
    while (cursor && page.nodes.length < q.limit) {
      const next = await api.getCrawlNodes(archiveId, jobUid, { ...queueParams(q, Math.min(50, q.limit - page.nodes.length)), cursor })
      page = { ...next, nodes: [...page.nodes, ...next.nodes] }
      cursor = next.next_cursor === cursor ? null : next.next_cursor
    }
    // A slower, superseded search must not replace a newer queue selection.
    if (request !== queueRequest) return
    ingest(page.nodes)
    trackRevisions(page.revisions)
    if (q.group === 'branch') {
      const missing = page.nodes.filter(n => !state.details[n.id])
      for (let i = 0; i < missing.length; i += 4) {
        await Promise.all(missing.slice(i, i + 4).map(n => loadDetail(n.id)))
        if (request !== queueRequest || disposed) return
      }
    }
    if (disposed) return
    const ids = keepDecided(state.queue.ids, page.nodes.map(n => n.id), state.decided)
    set({ queue: { ...state.queue, ids, total: page.total, loaded: true } })
  }

  async function loadQueueTotals() {
    const count = async params => (await api.getCrawlNodes(archiveId, jobUid, { ...params, limit: 1 })).total
    const pending = { review_state: 'pending_review' }
    const [rec, outside, external] = await Promise.all([
      count({ ...pending, verdict: 'recommended' }),
      count({ ...pending, scope_bucket: 'same_host_out_of_prefix' }),
      count({ ...pending, scope_bucket: 'external_host' }),
    ])
    if (!disposed) set({ queue: { ...state.queue, totals: { rec, outside, external } } })
  }

  function columnParents() {
    return state.path.filter(id => id === state.seedId || opensNode(node(id)))
  }

  // Refetch everything on screen. Unchanged views answer 304 and keep identity.
  async function refreshViews() {
    const tasks = columnParents().map(loadColumn)
    const columns = new Set(columnParents())
    for (const key of Object.keys(state.openHosts)) {
      const [parent, host] = key.split('|')
      if (columns.has(Number(parent))) tasks.push(loadHostNodes(Number(parent), host))
    }
    if (state.selected?.kind === 'node') tasks.push(loadDetail(state.selected.id))
    if (state.mode === 'queue') tasks.push(loadQueue(), loadQueueTotals())
    await Promise.all(tasks)
  }

  async function fetchJob() {
    const job = await api.getCaptureJob(archiveId, jobUid)
    if (!job.crawl) {
      const err = new Error('This job is not a crawl.')
      err.status = 404
      throw err
    }
    trackRevisions(job.crawl.revisions)
    if (job !== state.job) set({ job, crawl: job.crawl })
    return job
  }

  async function load() {
    const job = await fetchJob()
    const root = await api.getCrawlTree(archiveId, jobUid, { node_limit: NODE_LIMIT, host_limit: HOST_LIMIT })
    const seed = root.parent
    ingest([seed])
    set({ seedId: seed.id, path: [seed.id], selected: { kind: 'node', id: seed.id } })
    await Promise.all([loadColumn(seed.id), loadDetail(seed.id)])
    viewRevisions = state.revisions
    set({ phase: 'ready' })
    return !isFinal(job, job.crawl)
  }

  async function tick() {
    if (state.phase === 'loading') {
      loadPromise ??= load().finally(() => { loadPromise = null })
      return (await loadPromise) ? undefined : false
    }
    const job = await fetchJob()
    if (!sameRevisions(viewRevisions, state.revisions)) {
      const target = state.revisions
      await refreshViews()
      viewRevisions = target
    }
    return isFinal(job, job.crawl) ? false : undefined
  }

  function start() {
    if (poller) return
    disposed = false
    poller = createPoller({
      tick,
      baseMs: POLL_MS,
      immediate: true,
      timers,
      onError: (err, { fatal }) => {
        if (fatal) set({ phase: 'error', reconnecting: false, error: { status: err.status, message: FATAL_MESSAGES[err.status] ?? err.message } })
        else set({ reconnecting: true })
      },
      onRecover: () => set({ reconnecting: false }),
    })
  }

  function dispose() {
    disposed = true
    poller?.stop()
    poller = null
    timers.clearTimeout(hostFilterTimer)
  }

  // After a decision: fetch now instead of waiting for the next poll.
  async function refreshNow() {
    try {
      await fetchJob()
      const target = state.revisions
      await refreshViews()
      viewRevisions = target
    } catch (err) {
      if (FATAL_MESSAGES[err.status]) set({ phase: 'error', reconnecting: false, error: { status: err.status, message: FATAL_MESSAGES[err.status] } })
      else { set({ reconnecting: true }); poller?.poke() }
    }
  }

  // ── Selection and navigation ────────────────────────────────────────────
  function readError(err) {
    if (FATAL_MESSAGES[err.status]) set({ phase: 'error', reconnecting: false, error: { status: err.status, message: FATAL_MESSAGES[err.status] } })
    else {
      viewRevisions = null
      set({ reconnecting: true })
      poller?.poke()
    }
  }
  function pathTo(parent) {
    if (parent == null) return []
    const i = state.path.indexOf(parent)
    return i === -1 ? [parent] : state.path.slice(0, i + 1)
  }

  // Select a node shown in a column whose parent is `parent` (null: the seed column).
  function select(id, parent = null) {
    const n = node(id)
    const path = parent == null ? [id] : [...pathTo(parent), id]
    set({ selected: { kind: 'node', id }, path, tab: state.tab })
    loadDetail(id).catch(readError)
    if (opensNode(n) && !state.trees[id]) loadColumn(id).catch(readError)
  }

  // Select a node from anywhere (queue, sources): its column path is resolved
  // from its parent's lineage.
  async function reveal(id) {
    set({ selected: { kind: 'node', id } })
    const detail = state.details[id] ?? await loadDetail(id)
    const parent = detail.primary_parent
    if (!parent) {
      set({ path: [id] })
      return
    }
    const tree = state.trees[parent.id] ?? await loadColumn(parent.id)
    const lineage = (tree.lineage || [tree.parent]).map(n => n.id)
    if (lineage[lineage.length - 1] !== parent.id) lineage.push(parent.id)
    if (state.selected?.kind !== 'node' || state.selected.id !== id) return
    set({ path: [...lineage, id] })
    const missing = lineage.filter(pid => pid !== parent.id && !state.trees[pid])
    if (opensNode(node(id)) && !state.trees[id]) missing.push(id)
    await Promise.all(missing.map(loadColumn))
  }

  function selectFromQueue(id) {
    set({ selected: { kind: 'node', id } })
    if (!state.details[id]) loadDetail(id).catch(readError)
  }

  function selectHost(parent, host, { toggle = false } = {}) {
    const key = hostKey(parent, host)
    const current = state.selected?.kind === 'host' && state.selected.parent === parent && state.selected.host === host
    const openHosts = { ...state.openHosts }
    let open = !!openHosts[key]
    if (toggle) open = current ? !open : true
    if (open) openHosts[key] = true
    else delete openHosts[key]
    set({ selected: { kind: 'host', parent, host }, path: pathTo(parent), openHosts })
    if (open && !state.hostNodes[key]) loadHostNodes(parent, host).catch(readError)
  }

  function setHostOpen(parent, host, open) {
    const key = hostKey(parent, host)
    const openHosts = { ...state.openHosts }
    if (open) openHosts[key] = true
    else delete openHosts[key]
    set({ openHosts })
    if (open && !state.hostNodes[key]) loadHostNodes(parent, host).catch(readError)
  }

  let hostFilterTimer = null
  function setHostQuery(parent, text) {
    set({ hostQuery: { ...state.hostQuery, [parent]: text } })
    timers.clearTimeout(hostFilterTimer)
    hostFilterTimer = timers.setTimeout(() => loadColumn(parent).catch(readError), 200)
  }

  function showMore(parent, what) {
    if (what === 'outside') {
      set({ showAllOutside: { ...state.showAllOutside, [parent]: true } })
      const tree = state.trees[parent]
      if (!tree || tree.outside_prefix.nodes.length >= tree.outside_prefix.total) return
    }
    const limits = limitsFor(parent)
    const next = what === 'hosts' ? { ...limits, host: limits.host + HOST_PAGE } : { ...limits, node: limits.node + NODE_LIMIT }
    set({ limits: { ...state.limits, [parent]: next } })
    loadColumn(parent).catch(readError)
  }

  function setMode(mode) {
    if (mode === state.mode) return
    set({ mode, decided: new Set() })
    if (mode === 'queue') {
      Promise.all([loadQueue(), loadQueueTotals()]).catch(readError)
    } else if (state.selected?.kind === 'node' && !state.path.includes(state.selected.id)) {
      reveal(state.selected.id).catch(readError)
    }
  }

  function setQueue(patch) {
    const resets = 'filter' in patch || 'search' in patch
    set({ queue: { ...state.queue, ...patch, ...(resets ? { limit: QUEUE_PAGE, ids: [] } : {}) }, decided: resets ? new Set() : state.decided })
    loadQueue().catch(readError)
  }

  function queueMore() {
    setQueue({ limit: state.queue.limit + QUEUE_PAGE })
  }

  function hostQueue(host) {
    set({ mode: 'queue', decided: new Set(), queue: { ...state.queue, filter: 'all', group: 'host', search: host, limit: QUEUE_PAGE, ids: [] } })
    Promise.all([loadQueue(), loadQueueTotals()]).catch(readError)
  }

  const setTab = tab => set({ tab })
  const toggleWide = () => set({ wide: !state.wide })

  // ── Commands ─────────────────────────────────────────────────────────────
  function patchOverlay(ids, patch) {
    if (!ids?.length) return
    const overlay = { ...state.overlay }
    for (const id of ids) {
      if (patch) overlay[id] = patch
      else delete overlay[id]
    }
    set({ overlay })
  }

  function commandError(err, context) {
    const tone = { type: 'warning' }
    switch (err.code) {
      case 'stale_policy_version':
      case 'stale_classifier_revision':
        notify({ ...tone, headline: 'This crawl changed', text: 'Its links changed while you were deciding. The view is up to date now — check it and try again.' })
        break
      case 'host_budget_reached': {
        const cap = state.crawl?.max_pages_per_external_host
        notify({ ...tone, headline: context?.host ? `${context.host} reached its ${cap}-page cap` : 'This site reached its page cap', text: 'Deny the rest of this site, or approve pages elsewhere.' })
        break
      }
      case 'crawl_finished':
        notify({ ...tone, headline: 'This crawl has finished', text: 'Approvals are closed; the saved pages are kept.' })
        break
      case 'classifier_unavailable':
        notify({ type: 'error', headline: 'Suggestions unavailable', text: err.message })
        break
      case 'command_conflict':
        notify({ ...tone, headline: 'Another decision is still being applied', text: 'Try again in a moment.' })
        break
      default:
        notify({ type: 'error', headline: 'Decision failed', text: err.message || 'Network error' })
    }
    refreshNow()
  }

  // Sends one decision. `ids` get the optimistic `patch` until the views are
  // refetched; on success `describe(res)` returns the toast to show.
  async function command(action, params = {}, { ids = null, patch = null, classifier = false, context = null, describe = null } = {}) {
    const revisions = state.revisions ?? {}
    const body = { client_command_id: uuid(), expected_policy_version: revisions.policy, action, ...params }
    if (classifier) body.expected_classifier_revision = revisions.classifier
    patchOverlay(ids, patch)
    let res
    try {
      res = await api.postCrawlDecision(archiveId, jobUid, body)
    } catch (err) {
      patchOverlay(ids, null)
      commandError(err, context)
      return null
    }
    trackRevisions({ policy: res.policy_version, data: res.data_revision, classifier: revisions.classifier })
    if (ids?.length && res.undo_available) {
      const undoCommands = { ...state.undo }
      for (const id of ids) undoCommands[id] = res.command_id
      set({ undo: undoCommands })
    }
    const toast = describe?.(res)
    if (toast) notify(res.undo_available && action !== 'undo' ? { ...toast, action: { label: 'Undo', run: () => undo(res.command_id) } } : toast)
    await refreshNow()
    // A decided queue row leaves the pending page, so its own summary is
    // refetched; bulk decisions are covered by the refreshed host and column views.
    if (ids?.length && ids.length <= 5) await Promise.all(ids.map(id => loadDetail(id).catch(() => null)))
    patchOverlay(ids, null)
    return res
  }

  const grantText = mode => (mode === 'page' ? 'page only' : 'page + site')
  const capText = res => (res.deferred_by_host_cap_count > 0 ? ` · ${fmt(res.deferred_by_host_cap_count)} over the host cap stay pending` : '')

  function approve(id, mode = null) {
    const n = node(id)
    if (!decidable(n, live())) return null
    const grant = mode === 'page' || approveMode(n) === 'page' ? 'page' : 'site'
    const action = n.review_state === 'denied' ? 'override_denied' : 'approve'
    markDecided(id)
    return command(action, { node_ids: [id], mode: grant }, {
      ids: [id],
      patch: { review_state: 'approved', acquisition_state: 'queued' },
      context: { host: n.host },
      describe: res => (res.queued_count > 0
        ? { type: 'success', headline: `Queued ${n.label} · ${grantText(grant)}` }
        : { type: 'warning', headline: `${n.label} stays pending${capText(res)}` }),
    })
  }

  function deny(id) {
    const n = node(id)
    if (!live() || n?.review_state !== 'pending_review') return null
    markDecided(id)
    return command('deny', { node_ids: [id] }, {
      ids: [id],
      patch: { review_state: 'denied' },
      describe: () => ({ type: 'success', headline: `Denied ${n.label}` }),
    })
  }

  function markDecided(id) {
    if (state.mode !== 'queue' || state.decided.has(id)) return
    set({ decided: new Set(state.decided).add(id) })
  }

  function hostNodeIds(parent, host) {
    return (state.hostNodes[hostKey(parent, host)]?.nodes || []).map(n => n.id)
  }

  function approveHost(parent, host, recommendedOnly) {
    if (!live()) return null
    return command('approve_host', { host, parent, recommended_only: !!recommendedOnly, mode: 'site' }, {
      classifier: !!recommendedOnly,
      context: { host },
      describe: res => ({ type: res.queued_count ? 'success' : 'warning', headline: `Queued ${fmt(res.queued_count)} on ${host}${capText(res)}` }),
    })
  }

  function denyHost(host, parent = null) {
    if (!live()) return null
    return command('deny_host', { host }, {
      ids: parent == null ? null : hostNodeIds(parent, host),
      patch: { review_state: 'denied' },
      describe: res => ({ type: 'success', headline: `Denied ${host}`, text: `${plural(res.denied_count)} pending, and any found later.` }),
    })
  }

  const plural = n => `${fmt(n)} ${n === 1 ? 'link' : 'links'}`

  function preapproveHost(host) {
    return command('preapprove_host', { host }, {
      describe: res => ({ type: 'success', headline: `Future links on ${host} are pre-approved`, text: res.queued_count ? `${plural(res.queued_count)} queued now.` : null }),
    })
  }

  async function preapproveExternal() {
    const res = await command('preapprove_external', {}, {
      describe: () => ({ type: 'success', headline: 'Future external links are pre-approved', text: 'Links already pending still wait for you.' }),
    })
    if (res) set({ preapprovedExternal: true })
    return res
  }

  function approveAllPending() {
    return command('approve_all_pending', {}, {
      classifier: true,
      describe: res => ({ type: 'success', headline: `Queued ${plural(res.queued_count)}${capText(res)}` }),
    })
  }

  function approveBranch(id) {
    const n = node(id)
    return command('approve_branch', { node_id: id, mode: 'site' }, {
      describe: res => ({ type: 'success', headline: `Queued ${plural(res.queued_count)} under ${n?.label ?? 'this page'}${capText(res)}` }),
    })
  }

  function denyBranch(id) {
    const n = node(id)
    return command('deny_branch', { node_id: id }, {
      describe: res => ({ type: 'success', headline: `Denied ${plural(res.denied_count)} under ${n?.label ?? 'this page'}` }),
    })
  }

  function classify(limit = 50) {
    return command('classify', { limit }, {
      describe: () => ({ type: 'success', headline: `Classifying the next ${fmt(limit)} links`, text: 'Suggestions appear as they arrive. They never approve anything.' }),
    })
  }

  function finish() {
    const saved = state.crawl?.counts?.saved ?? 0
    return command('finish', {}, {
      describe: () => ({ type: 'success', headline: `Crawl finished · ${plural(saved).replace('link', 'saved page')} kept` }),
    })
  }

  function resumeWithoutSession() {
    return command('resume_without_session', {}, {
      describe: () => ({ type: 'success', headline: 'Continuing without your session', text: 'Pages that need a sign-in may be saved as their public version.' }),
    })
  }

  async function undo(commandId) {
    const ids = Object.keys(state.undo).filter(id => state.undo[id] === commandId)
    if (ids.length) {
      const remaining = { ...state.undo }
      for (const id of ids) delete remaining[id]
      set({ undo: remaining })
    }
    return command('undo', { command_id: commandId }, {
      describe: res => ({
        type: 'success',
        headline: res.reverted_count ? `Undone · ${plural(res.reverted_count)} back to pending` : 'Nothing left to undo',
        text: res.already_started_count ? `${plural(res.already_started_count)} had already started.` : null,
      }),
    })
  }

  async function stop() {
    try {
      await api.cancelCaptureJob(archiveId, jobUid)
      notify({ type: 'success', headline: 'Stopping the crawl', text: 'Saved pages are kept.' })
    } catch (err) {
      notify({ type: 'error', headline: 'Could not stop the crawl', text: err.message })
    }
    refreshNow()
  }

  // ── Queue keyboard (j/k move, a/p/d decide, Space previews) ──────────────
  function queueOrder() {
    return state.queue.ids
  }

  function moveQueue(delta) {
    const order = queueOrder()
    if (!order.length) return null
    const current = state.selected?.kind === 'node' ? order.indexOf(state.selected.id) : -1
    const next = current === -1 ? 0 : Math.max(0, Math.min(order.length - 1, current + delta))
    if (next >= state.queue.limit - 1 && state.queue.total > state.queue.ids.length) queueMore()
    selectFromQueue(order[next])
    return order[next]
  }

  // Decide on the selected queue row and move the cursor to the next one.
  function decideSelected(kind) {
    const id = state.selected?.kind === 'node' ? state.selected.id : null
    if (id == null) return null
    const order = queueOrder()
    const i = order.indexOf(id)
    const result = kind === 'd' ? deny(id) : approve(id, kind === 'p' ? 'page' : null)
    if (result && state.mode === 'queue' && i !== -1 && order[i + 1] != null) selectFromQueue(order[i + 1])
    return result
  }

  function queueKey(key) {
    switch (key) {
      case 'j':
      case 'ArrowDown': moveQueue(1); return true
      case 'k':
      case 'ArrowUp': moveQueue(-1); return true
      case 'a':
      case 'p':
      case 'd': decideSelected(key); return true
      case ' ': setTab(state.tab === 'preview' ? 'details' : 'preview'); return true
    }
    return false
  }

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener)
      return () => listeners.delete(listener)
    },
    node,
    nodeStatus: id => nodeStatus(node(id)),
    live,
    api,
    archiveId,
    jobUid,
    start,
    dispose,
    // Resolves once the first load settled (tests and first paint).
    ready: () => (state.phase === 'loading' ? (loadPromise ??= load().finally(() => { loadPromise = null })) : Promise.resolve()),
    refreshNow,
    select, reveal, selectFromQueue, selectHost, setHostOpen, setHostQuery, showMore,
    setMode, setQueue, queueMore, hostQueue, setTab, toggleWide,
    approve, deny, approveHost, denyHost, preapproveHost, preapproveExternal, approveAllPending,
    approveBranch, denyBranch, classify, finish, resumeWithoutSession, undo, stop,
    queueKey, decideSelected, moveQueue,
    loadQueue, loadHostNodes, loadColumn, loadDetail,
  }
}
