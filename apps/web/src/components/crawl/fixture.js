// A synthetic crawl in the crawl API's shapes: the approved prototype's
// fixture (docs/superpowers/…/external-urls-2026-12-20/fixture.js) behind a fake
// in-memory backend. Used by the monitor tests and local rendered checks with a
// mock server; the app never imports it.

const SEED_HOST = 'docs.archivr.example'
const SCOPE = '/guide/'
const MAX_DEPTH = 5
const HOST_CAP = 30

function httpError(status, code, message) {
  const err = new Error(message)
  err.status = status
  err.code = code
  return err
}

export function createCrawlBackend({ archiveId = 'personal', jobUid = 'job_crawl', externalMode = 'prompt' } = {}) {
  const nodes = []
  const byKey = new Map()
  const byId = new Map()
  const kids = new Map()
  const revisions = { data: 42, policy: 7, classifier: 1 }
  const commands = new Map()
  let crawlState = 'awaiting_review'
  let jobStatus = 'running'

  function add(key, url, title, parentKey, depth, state = 'saved', recommended = false) {
    const u = new URL(url)
    const host = u.hostname.replace(/^www\./, '')
    const scope_bucket = host !== SEED_HOST ? 'external_host' : u.pathname.startsWith(SCOPE) ? 'in_scope' : 'same_host_out_of_prefix'
    const parent = parentKey ? byKey.get(parentKey) : null
    const node = {
      id: nodes.length + 1, key, url, title, host, scope_bucket, depth,
      parent_id: parent ? parent.id : null,
      entity_hint: u.pathname.endsWith('.pdf') ? 'file' : 'page',
      verdict: recommended ? 'recommended' : 'unclassified',
      acquisition_state: state === 'saved' ? 'saved' : 'unfetched',
      review_state: state === 'pending' ? 'pending_review' : state === 'denied' ? 'denied'
        : state === 'saved' && scope_bucket !== 'in_scope' ? 'approved' : 'auto',
      skip_reason: state === 'depth-capped' ? 'depth_limit' : null,
    }
    nodes.push(node)
    byKey.set(key, node)
    byId.set(node.id, node)
    if (parent) {
      const list = kids.get(parent.id)
      if (list) list.push(node)
      else kids.set(parent.id, [node])
    }
    return node
  }

  const guide = `https://${SEED_HOST}${SCOPE}`
  add('seed', `${guide}intro`, 'Archivr field guide', null, 0)
  add('architecture', `${guide}architecture`, 'Architecture', 'seed', 1)
  add('hub', `${guide}links-hub`, 'Research links hub', 'seed', 1)
  add('references', `${guide}references`, 'References', 'seed', 1)
  add('deep', `${guide}links-hub/deep`, 'A deeper reading path', 'hub', 2)
  for (let i = 1; i <= 5; i++) add(`hub-guide-${i}`, `${guide}topic-${i}`, `Guide topic ${i}`, 'hub', 2)
  for (let i = 1; i <= 3; i++) add(`arch-guide-${i}`, `${guide}architecture/part-${i}`, `Architecture part ${i}`, 'architecture', 2)
  for (let i = 1; i <= 14; i++) {
    const path = i <= 7 ? `blog/${i === 1 ? '2026-release' : `note-${i}`}` : `changelog/update-${i}`
    add(`outside-${i}`, `https://${SEED_HOST}/${path}`, i === 1 ? '2026 release notes' : `Outside-prefix reference ${i}`, 'hub', 2, 'pending', i === 1)
  }
  for (const [host, count, rec] of [['github.com', 47, 12], ['ietf.org', 29, 8], ['wikipedia.org', 18, 4], ['news.ycombinator.com', 12, 1], ['crates.io', 9, 3]]) {
    for (let i = 1; i <= count; i++) {
      const rfc = host === 'ietf.org' && i === 1
      add(rfc ? 'rfc' : `${host}-${i}`, `https://${host}/${rfc ? 'rfc9110' : `fixture/reference-${i}`}`,
        rfc ? 'RFC 9110 · HTTP semantics' : `${host} reference ${i}`, 'hub', 2, rfc ? 'saved' : 'pending', i <= rec)
    }
  }
  for (let h = 0; h < 307; h++) {
    const host = h === 0 ? 'tracker.example' : `research-${String(h).padStart(3, '0')}.example`
    for (let i = 1; i <= (h < 86 ? 4 : 3); i++) {
      const tracker = h === 0 && i === 1
      add(tracker ? 'tracker' : `domain-${h}-${i}`, `https://${host}/${tracker ? 'index' : `resource-${i}`}`,
        tracker ? 'Tracking index' : `Research ${h} / resource ${i}`, 'hub', 2, tracker ? 'denied' : 'pending', h > 0 && h <= 4 && i === 1)
    }
  }
  add('article', 'https://other.org/article', 'Preserving a living web', 'deep', 3)
  add('appendix', 'https://other.org/article/appendix', 'Appendix: preservation methods', 'article', 4)
  add('glossary', 'https://other.org/glossary', 'Preservation glossary', 'article', 4)
  add('thirdpdf', 'https://third.net/paper.pdf', 'A third-party research paper', 'article', 4, 'pending', true)
  add('flow', 'https://other.org/diagrams/flow', 'The preservation flow', 'appendix', 5)
  add('research', 'https://further-research.example/reading', 'Further research', 'references', 2, 'pending', true)
  for (let i = 1; i <= 85; i++) add(`capped-${i}`, `https://other.org/diagrams/detail-${i}`, `Diagram detail ${i}`, 'flow', 6, 'depth-capped')

  const seed = byKey.get('seed')
  const isCapped = n => n.skip_reason === 'depth_limit'
  const saved = n => n.acquisition_state === 'saved'
  const childrenOf = id => kids.get(id) || []

  function label(n) {
    const path = new URL(n.url).pathname
    if (n.host === SEED_HOST) return path.startsWith(SCOPE) ? path.slice(SCOPE.length) : path
    return n.host + (path === '/' ? '' : path)
  }

  function summary(n) {
    return {
      id: n.id, url: n.url, label: label(n), host: n.host, scope_bucket: n.scope_bucket, entity_hint: n.entity_hint,
      depth: n.depth, hops_left: Math.max(0, MAX_DEPTH - n.depth), acquisition_state: n.acquisition_state,
      review_state: n.review_state, skip_reason: n.skip_reason,
      child_count: childrenOf(n.id).filter(c => !isCapped(c)).length,
      verdict: n.verdict, verdict_source: n.verdict === 'recommended' ? 'llm' : null,
      entry_uid: saved(n) ? `ent_${n.id}` : null, parent_id: n.parent_id,
    }
  }

  function counts() {
    const c = { saved: 0, pending_review: 0, queued: 0, in_progress: 0, denied: 0, depth_capped: 0, failed: 0, skipped: 0, discovered: nodes.length }
    for (const n of nodes) {
      if (saved(n)) c.saved++
      else if (n.acquisition_state === 'queued') c.queued++
      else if (n.review_state === 'pending_review') c.pending_review++
      else if (n.review_state === 'denied') c.denied++
      else if (isCapped(n)) c.depth_capped++
      else if (n.review_state.endsWith('_skipped')) c.skipped++
    }
    return c
  }

  const live = () => !['completed', 'cancelled'].includes(crawlState)

  function crawlView() {
    const c = counts()
    return {
      state: crawlState, external_mode: externalMode, seed_url: seed.url, scope: 'prefix', scope_url: guide,
      max_depth: MAX_DEPTH, max_pages: 1000, max_pages_per_external_host: HOST_CAP, respect_robots: true,
      counts: c, global_slots_used: c.saved + c.queued, root_entry_uid: 'ent_root', preview_ready: true,
      needs_session_resupply: false, discovery_capped: false, context_capped: false,
      classifier: { enabled: true, calls_used: 2, calls_cap: 40, auto_candidates_used: 50 },
      revisions: { ...revisions },
    }
  }

  function job() {
    const crawl = crawlView()
    return {
      job_uid: jobUid, archive_id: archiveId, status: jobStatus,
      notes_json: JSON.stringify({
        locator: seed.url,
        crawl: {
          state: crawl.state, external_mode: externalMode, pending_review: crawl.counts.pending_review,
          queued: crawl.counts.queued, saved: crawl.counts.saved, denied: crawl.counts.denied,
          pages_archived: crawl.counts.saved, files_archived: 0, failed: 0,
          root_entry_uid: crawl.root_entry_uid, preview_ready: true, needs_session_resupply: false,
        },
      }),
      crawl,
    }
  }

  function page(list, cursor, limit) {
    const start = Number(cursor) || 0
    const end = start + limit
    return { slice: list.slice(start, end), next_cursor: end < list.length ? String(end) : null }
  }

  function hostStats(list) {
    const map = new Map()
    for (const n of list) {
      let s = map.get(n.host)
      if (!s) map.set(n.host, s = { host: n.host, count: 0, recommended: 0, pending: 0, queued: 0, saved: 0, denied: 0 })
      s.count++
      if (n.review_state === 'pending_review') {
        s.pending++
        if (n.verdict === 'recommended') s.recommended++
      } else if (n.review_state === 'denied') s.denied++
      if (saved(n)) s.saved++
      else if (n.acquisition_state === 'queued') s.queued++
    }
    return [...map.values()].sort((a, b) => b.count - a.count || a.host.localeCompare(b.host))
  }

  function lineage(n) {
    const out = []
    for (let cur = n; cur; cur = cur.parent_id ? byId.get(cur.parent_id) : null) out.unshift(summary(cur))
    return out
  }

  function tree(q = {}) {
    const parent = q.parent != null ? byId.get(Number(q.parent)) : seed
    if (!parent) throw httpError(404, 'not_found', 'Unknown node')
    const nodeLimit = Number(q.node_limit) || 50
    const hostLimit = Number(q.host_limit) || 20
    const children = childrenOf(parent.id)
    const bucket = name => children.filter(c => c.scope_bucket === name && !isCapped(c))
    const inScope = bucket('in_scope')
    const outside = bucket('same_host_out_of_prefix')
    const external = bucket('external_host')
    const hostQ = String(q.host_q || '').trim().toLowerCase()
    const hosts = hostStats(external).filter(h => !hostQ || h.host.includes(hostQ))
    const inPage = page(inScope, q.node_cursor, nodeLimit)
    const outPage = page(outside, q.node_cursor, nodeLimit)
    const hostPage = page(hosts, q.host_cursor, hostLimit)
    return {
      parent: summary(parent),
      lineage: lineage(parent),
      in_scope: { total: inScope.length, nodes: inPage.slice.map(summary), next_cursor: inPage.next_cursor },
      outside_prefix: { total: outside.length, nodes: outPage.slice.map(summary), next_cursor: outPage.next_cursor },
      external: { total_hosts: hosts.length, total_urls: external.length, hosts: hostPage.slice, next_cursor: hostPage.next_cursor },
      depth_capped: { count: children.filter(isCapped).length },
      revisions: { ...revisions },
    }
  }

  function query(q = {}) {
    const needle = String(q.q || '').trim().toLowerCase()
    let list = nodes.filter(n => n !== seed
      && (q.parent == null || n.parent_id === Number(q.parent))
      && (!q.host || n.host === q.host)
      && (!q.review_state || n.review_state === q.review_state)
      && (!q.scope_bucket || n.scope_bucket === q.scope_bucket)
      && (!q.verdict || n.verdict === q.verdict)
      && (!needle || n.url.toLowerCase().includes(needle) || label(n).toLowerCase().includes(needle)))
    if (q.sort === 'depth') list = [...list].sort((a, b) => a.depth - b.depth || a.id - b.id)
    if (q.sort === 'host') list = [...list].sort((a, b) => a.host.localeCompare(b.host) || a.id - b.id)
    return list
  }

  function nodesPage(q = {}) {
    const list = query(q)
    const { slice, next_cursor } = page(list, q.cursor, Number(q.limit) || 50)
    return { total: list.length, nodes: slice.map(summary), next_cursor, revisions: { ...revisions } }
  }

  function policyNote(n) {
    if (n === seed) return 'Seed URL · added by you'
    if (isCapped(n)) return `Beyond depth ${MAX_DEPTH} · recorded, never fetched`
    if (n.review_state === 'denied') return n.key === 'tracker' ? `Blocked by host rule · ${n.host}` : 'Denied by you · bulk approvals skip it'
    if (n.review_state === 'approved') return saved(n) ? 'Approved earlier · page + same-site links' : 'Approved by you · page + same-site links'
    if (n.scope_bucket === 'in_scope') return `Inside ${SCOPE} · captured automatically`
    if (n.scope_bucket === 'same_host_out_of_prefix') return `Outside ${SCOPE} · waits for your approval`
    return 'External links wait for approval · crawl default'
  }

  function nodeDetail(id) {
    const n = byId.get(Number(id))
    if (!n) throw httpError(404, 'not_found', 'Unknown node')
    const parent = n.parent_id ? byId.get(n.parent_id) : null
    return {
      ...summary(n),
      fetch_url: n.url,
      exact_origin: new URL(n.url).origin,
      primary_parent: parent ? summary(parent) : null,
      sources: parent ? [{
        from: summary(parent), edge_kind: 'link', anchor_text: n.title,
        context_snippet: `For the full argument, see ${n.title}; this page only summarises its conclusions…`,
        dom_zone: 'article',
      }] : [],
      also_linked_from: n.key === 'rfc' ? 1 : 0,
      grants: [],
      policy_note: policyNote(n),
      classifier_reason: n.key === 'thirdpdf' ? 'primary source cited in the article body'
        : n.verdict === 'recommended' ? 'reference the hub cites repeatedly' : null,
      error_text: null,
      omitted_links_count: 0,
      depth_capped_children: childrenOf(n.id).filter(isCapped).length,
      preview: saved(n) ? { entry_uid: `ent_${n.id}` } : null,
    }
  }

  function hostUsed(host) {
    return nodes.filter(n => n.host === host && (saved(n) || n.acquisition_state === 'queued')).length
  }

  function queueNodes(list, mode, changes) {
    const room = new Map()
    const queued = []
    const deferred = []
    for (const n of list) {
      if (n.scope_bucket === 'external_host') {
        if (!room.has(n.host)) room.set(n.host, Math.max(0, HOST_CAP - hostUsed(n.host)))
        if (room.get(n.host) === 0) {
          deferred.push(n.id)
          continue
        }
        room.set(n.host, room.get(n.host) - 1)
      }
      changes.push([n, n.review_state, n.acquisition_state])
      n.review_state = 'approved'
      n.acquisition_state = 'queued'
      n.grant = mode
      queued.push(n.id)
    }
    return { queued, deferred }
  }

  function deny(list, changes) {
    for (const n of list) {
      changes.push([n, n.review_state, n.acquisition_state])
      n.review_state = 'denied'
    }
    return list.length
  }

  const pendingOf = list => list.filter(n => n.review_state === 'pending_review')
  const byPriority = (a, b) => (b.verdict === 'recommended') - (a.verdict === 'recommended') || a.depth - b.depth || a.id - b.id
  const descendants = n => childrenOf(n.id).flatMap(c => [c, ...descendants(c)])

  function decide(body) {
    const key = body.client_command_id
    if (commands.has(key)) return commands.get(key).response
    if (body.expected_policy_version !== revisions.policy) throw httpError(409, 'stale_policy_version', 'The crawl changed; reload and try again.')
    if (body.expected_classifier_revision != null && body.expected_classifier_revision !== revisions.classifier) {
      throw httpError(409, 'stale_classifier_revision', 'Suggestions changed; reload and try again.')
    }
    if (!live() && body.action !== 'undo') throw httpError(409, 'crawl_finished', 'This crawl has finished.')
    const changes = []
    let queued = []
    let deferred = []
    let denied = 0
    let reverted = 0
    const pick = ids => (ids || []).map(id => byId.get(Number(id))).filter(Boolean)
    switch (body.action) {
      case 'approve':
      case 'override_denied': {
        const want = body.action === 'approve' ? 'pending_review' : 'denied'
        const list = pick(body.node_ids).filter(n => n.review_state === want)
        if (list.length === 1 && list[0].scope_bucket === 'external_host' && hostUsed(list[0].host) >= HOST_CAP) {
          throw httpError(409, 'host_budget_reached', `${list[0].host} reached its ${HOST_CAP}-page cap`)
        }
        ;({ queued, deferred } = queueNodes(list, body.mode, changes))
        break
      }
      case 'deny':
        denied = deny(pendingOf(pick(body.node_ids)), changes)
        break
      case 'approve_host': {
        const list = pendingOf(nodes.filter(n => n.host === body.host && (body.parent == null || n.parent_id === Number(body.parent))))
          .filter(n => !body.recommended_only || n.verdict === 'recommended').sort(byPriority)
        ;({ queued, deferred } = queueNodes(list, body.mode, changes))
        break
      }
      case 'deny_host':
        denied = deny(pendingOf(nodes.filter(n => n.host === body.host)), changes)
        break
      case 'preapprove_host':
        ;({ queued, deferred } = queueNodes(pendingOf(nodes.filter(n => n.host === body.host)).sort(byPriority), 'site', changes))
        break
      case 'approve_branch': {
        const root = byId.get(Number(body.node_id))
        if (!root) throw httpError(404, 'not_found', 'Unknown node')
        ;({ queued, deferred } = queueNodes(pendingOf(descendants(root)).sort(byPriority), body.mode, changes))
        break
      }
      case 'deny_branch': {
        const root = byId.get(Number(body.node_id))
        if (!root) throw httpError(404, 'not_found', 'Unknown node')
        denied = deny(pendingOf(descendants(root)), changes)
        break
      }
      case 'approve_all_pending':
        ;({ queued, deferred } = queueNodes(pendingOf(nodes).sort(byPriority), 'site', changes))
        break
      case 'preapprove_external':
      case 'classify':
      case 'resume_without_session':
        if (body.action === 'classify') revisions.classifier++
        break
      case 'undo': {
        const prior = commands.get(body.command_id)
        if (!prior) throw httpError(404, 'not_found', 'Unknown command')
        for (const [n, review, acquisition] of prior.changes) {
          if (n.acquisition_state === 'in_progress' || saved(n)) continue
          n.review_state = review
          n.acquisition_state = acquisition
          reverted++
        }
        prior.changes = []
        break
      }
      case 'finish':
        for (const n of nodes) {
          if (n.review_state === 'pending_review' || n.acquisition_state === 'queued') {
            n.review_state = 'finished_skipped'
            n.acquisition_state = 'unfetched'
          }
        }
        crawlState = 'completed'
        jobStatus = 'completed'
        break
      default:
        throw httpError(400, 'invalid_command', `Unknown action ${body.action}`)
    }
    for (const id of deferred) byId.get(id).skip_reason = 'host_budget'
    revisions.policy++
    revisions.data++
    const response = {
      command_id: key, policy_version: revisions.policy, data_revision: revisions.data,
      queued_count: queued.length, deferred_by_host_cap_count: deferred.length, deferred_node_ids: deferred,
      denied_count: denied, reverted_count: reverted, already_started_count: 0, undo_available: changes.length > 0,
    }
    commands.set(key, { response, changes })
    return response
  }

  return {
    archiveId, jobUid, nodes, revisions,
    nodeId: key => byKey.get(key)?.id,
    job, tree, nodesPage, nodeDetail, decide,
    cancel() {
      crawlState = 'cancelled'
      jobStatus = 'completed'
      revisions.data++
    },
  }
}

// The api.js surface the monitor uses, answered by a fake backend. Every call
// is recorded as [name, ...args] in `calls`.
export function createFakeApi(backend = createCrawlBackend(), { wrap = fn => fn() } = {}) {
  const calls = []
  const run = (name, args, fn) => {
    calls.push([name, ...args])
    return wrap(() => Promise.resolve().then(fn), name, args)
  }
  return {
    backend,
    calls,
    getCaptureJob: (...args) => run('getCaptureJob', args, () => backend.job()),
    getCrawlTree: (aid, job, params = {}) => run('getCrawlTree', [aid, job, params], () => backend.tree(params)),
    getCrawlNodes: (aid, job, params = {}) => run('getCrawlNodes', [aid, job, params], () => backend.nodesPage(params)),
    getCrawlNode: (aid, job, id) => run('getCrawlNode', [aid, job, id], () => backend.nodeDetail(id)),
    postCrawlDecision: (aid, job, body) => run('postCrawlDecision', [aid, job, body], () => backend.decide(body)),
    postCrawlSession: (...args) => run('postCrawlSession', args, () => null),
    cancelCaptureJob: (...args) => run('cancelCaptureJob', args, () => backend.cancel()),
    fetchEntryDetail: (aid, entryUid) => run('fetchEntryDetail', [aid, entryUid], () => ({
      entry_uid: entryUid, title: `Saved ${entryUid}`,
      artifacts: [{ artifact_role: 'primary_media', relpath: 'page.html' }],
    })),
  }
}
