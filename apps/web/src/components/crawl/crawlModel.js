// Pure helpers for the crawl monitor: node status, labels and copy derived from
// the crawl API's NodeSummary / CrawlJobView shapes
// (docs/design/2026-12-20-external-crawl.md).

export const fmt = n => Number(n ?? 0).toLocaleString('en-US')
export const hops = k => `${k} ${k === 1 ? 'hop' : 'hops'} left`
export const plural = (n, one, many = `${one}s`) => `${fmt(n)} ${n === 1 ? one : many}`

export const STATUS_LABEL = {
  saved: 'Saved',
  pending: 'Pending',
  queued: 'Queued',
  progress: 'Capturing',
  denied: 'Denied',
  'depth-capped': 'Beyond depth limit',
  failed: 'Failed',
  skipped: 'Not fetched',
  redirected: 'Redirected',
}

// One display status per node, from its acquisition and review states.
export function nodeStatus(node) {
  if (!node) return 'pending'
  switch (node.acquisition_state) {
    case 'saved':
    case 'deduped_saved': return 'saved'
    case 'in_progress': return 'progress'
    case 'failed': return 'failed'
    case 'redirected': return 'redirected'
  }
  switch (node.review_state) {
    case 'denied': return 'denied'
    case 'pending_review': return 'pending'
    case 'finished_skipped':
    case 'cancelled_skipped': return 'skipped'
  }
  if (typeof node.skip_reason === 'string' && node.skip_reason.startsWith('depth')) return 'depth-capped'
  return 'queued'
}

export const isFile = node => node?.entity_hint === 'file'
export const isRecommended = node => node?.verdict === 'recommended'
export const opensNode = node => nodeStatus(node) === 'saved' && node.child_count > 0

// Live: decisions are still accepted. A finished, stopped or failed crawl is read-only.
export function isLive(job, crawl) {
  if (!crawl || (job && job.status !== 'running' && job.status !== 'pending')) return false
  return ['submitted', 'crawling', 'cooling_down', 'awaiting_review', 'paused_restart'].includes(crawl.state)
}

export function decidable(node, live) {
  return live && (node?.review_state === 'pending_review' || node?.review_state === 'denied')
}

// Files have no links to follow, and a node on its last hop has none left.
export function approveMode(node) {
  return isFile(node) || !(node?.hops_left > 0) ? 'page' : 'site'
}

// Inside a host cluster the host is already the heading; rows show the path.
export function inHostLabel(node) {
  const label = node?.label ?? ''
  return node?.host && label.startsWith(node.host) ? (label.slice(node.host.length) || '/') : label
}

export function scopePath(crawl) {
  if (crawl?.scope !== 'prefix' || !crawl.scope_url) return '/'
  try { return new URL(crawl.scope_url).pathname || '/' } catch { return '/' }
}

export function scopeText(node, crawl) {
  switch (node?.scope_bucket) {
    case 'in_scope': return 'In scope'
    case 'same_host_out_of_prefix': return `Same site, outside ${scopePath(crawl)}`
    default: return 'External website'
  }
}

export function seedParts(url) {
  try {
    const u = new URL(url)
    return { host: u.host, path: `${u.pathname}${u.search}` }
  } catch {
    return { host: url ?? '', path: '' }
  }
}

// [tone, label] for the header's status dot.
export function lifecycle(job, crawl) {
  if (job?.status === 'failed') return ['off', 'Failed']
  switch (crawl?.state) {
    case 'awaiting_review': return ['warn', 'Awaiting review']
    case 'paused_restart': return ['warn', crawl.needs_session_resupply ? 'Paused · needs your session' : 'Paused after a restart']
    case 'cooling_down': return ['run', 'Pausing between requests']
    case 'finalizing': return ['run', 'Finishing…']
    case 'completed': return ['ok', 'Finished']
    case 'cancelled': return ['off', 'Stopped']
    default: return ['run', 'Crawling…']
  }
}

export function isFinal(job, crawl) {
  return (job?.status === 'completed' || job?.status === 'failed') && crawl?.state !== 'finalizing'
}

// A column lists every child flat unless the page links to many outside URLs;
// then outside hosts collapse into clusters.
export const FLAT_EXTERNAL_MAX = 12
export function isClustered(tree) {
  return (tree?.external?.total_urls ?? 0) > FLAT_EXTERNAL_MAX
}

export function columnTitle(depth, tree, maxDepth) {
  const parts = [`Depth ${depth}`]
  if (tree) {
    if (isClustered(tree)) parts.push(plural(tree.external.total_hosts, 'host'))
    else parts.push(fmt((tree.in_scope?.total ?? 0) + (tree.outside_prefix?.total ?? 0) + (tree.external?.total_urls ?? 0)))
  }
  if (depth === maxDepth) parts.push('limit')
  return parts.join(' · ')
}

// The context snippet with every occurrence of the anchor text set in bold.
export function contextParts(snippet, anchor) {
  if (!snippet) return []
  if (!anchor) return [{ text: snippet, bold: false }]
  const out = []
  let rest = snippet
  for (let i = rest.indexOf(anchor); i !== -1; i = rest.indexOf(anchor)) {
    if (i > 0) out.push({ text: rest.slice(0, i), bold: false })
    out.push({ text: anchor, bold: true })
    rest = rest.slice(i + anchor.length)
  }
  if (rest) out.push({ text: rest, bold: false })
  return out
}

export const QUEUE_FILTERS = ['all', 'rec', 'outside', 'external', 'denied']

export function queueParams({ filter, group, search }, limit) {
  const params = { review_state: filter === 'denied' ? 'denied' : 'pending_review', sort: group === 'host' ? 'host' : 'discovery', limit }
  if (filter === 'rec') params.verdict = 'recommended'
  if (filter === 'outside') params.scope_bucket = 'same_host_out_of_prefix'
  if (filter === 'external') params.scope_bucket = 'external_host'
  if (search.trim()) params.q = search.trim()
  return params
}

// Group queue rows: by host, by branch (parent; depth when the server does not
// report parents), or one flat group.
export function queueGroups(nodes, group) {
  if (group === 'flat') return [{ key: null, nodes }]
  const map = new Map()
  for (const node of nodes) {
    const key = group === 'host' ? node.host
      : node.parent_id !== undefined ? `p:${node.parent_id}` : `d:${node.depth}`
    const list = map.get(key)
    if (list) list.push(node)
    else map.set(key, [node])
  }
  return [...map].map(([key, list]) => ({ key, nodes: list }))
}

// The new page, plus rows decided in this session that left it, each kept
// after the row that preceded it before, so triage does not jump.
export function keepDecided(previous, next, decided) {
  if (!decided.size) return next
  const present = new Set(next)
  const lead = []
  const after = new Map()
  let anchor = null
  for (const id of previous) {
    if (present.has(id)) {
      anchor = id
      continue
    }
    if (!decided.has(id)) continue
    if (anchor === null) lead.push(id)
    else if (after.has(anchor)) after.get(anchor).push(id)
    else after.set(anchor, [id])
  }
  const out = lead
  for (const id of next) {
    out.push(id)
    const kept = after.get(id)
    if (kept) out.push(...kept)
  }
  return out
}

export function hostKey(parent, host) {
  return `${parent}|${host}`
}
