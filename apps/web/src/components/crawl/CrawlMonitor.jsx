import { useEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react'
import * as defaultApi from '../../api.js'
import { createCrawlStore } from './crawlStore.js'
import CrawlPreview from './CrawlPreview.jsx'
import { approveMode, columnTitle, contextParts, decidable, fmt, hops, hostKey, inHostLabel, isClustered, isFile, lifecycle, nodeStatus, opensNode, queueGroups, scopePath, scopeText, seedParts, STATUS_LABEL } from './crawlModel.js'
import '../../crawl-monitor.css'

const paths = { check: 'M3.5 8.5l3 3 6-7', x: 'M4.5 4.5l7 7M11.5 4.5l-7 7', chev: 'M6.5 4l4 4-4 4', back: 'M10 3.5L5.5 8l4.5 4.5', tri: 'M6 4.25L10.5 8 6 11.75z', search: 'M10.25 10.25L13.5 13.5M11 7a4 4 0 1 1-8 0 4 4 0 0 1 8 0', star: 'M8 1.9l1.8 3.7 4 .55-2.9 2.8.7 4L8 11.05 4.4 12.95l.7-4-2.9-2.8 4-.55z', ext: 'M6.5 3.5h6v6M12.5 3.5l-8 8', caret: 'M4.75 6.5L8 9.75l3.25-3.25', expand: 'M9.5 2.5h4v4M13.5 2.5L9.25 6.75M6.5 13.5h-4v-4M2.5 13.5l4.25-4.25' }
const FILLED = new Set(['more', 'tri', 'star'])
const GRANT_LABELS = {
  fetch_only: 'This page only',
  in_scope_crawl: 'Followed inside the crawl scope',
  same_host_branch: 'Page and same-site links',
  prefix_branch: 'Page and links under this path',
  branch_all_external: 'Whole branch approved',
}
function Icon({ name }) {
  return <svg className={`i${FILLED.has(name) ? ' i-fill' : ''}`} viewBox="0 0 16 16" aria-hidden="true" focusable="false">
    {name === 'more' ? <><circle cx="3.5" cy="8" r="1.15" /><circle cx="8" cy="8" r="1.15" /><circle cx="12.5" cy="8" r="1.15" /></> : <path d={paths[name]} />}
  </svg>
}
function Glyph({ status }) { return <span className={`g g--${status}`} aria-hidden="true" /> }
function Button({ children, primary, danger, ...props }) { return <button type="button" className={`btn${primary ? ' btn--primary' : ''}${danger ? ' btn--danger' : ''}`} {...props}>{children}</button> }
function Modes({ store, state }) { return <div className="seg" role="group" aria-label="View">{['columns', 'queue'].map(mode => <button type="button" key={mode} aria-pressed={state.mode === mode} onClick={() => store.setMode(mode)}>{mode === 'columns' ? 'Columns' : <>Queue <span className="seg-n">{fmt(state.crawl.counts.pending_review)}</span></>}</button>)}</div> }

export default function CrawlMonitor({ archiveId, jobUid, onBack, api = defaultApi }) {
  const [notice, setNotice] = useState(null)
  const store = useMemo(() => createCrawlStore({ api, archiveId, jobUid, notify: setNotice }), [api, archiveId, jobUid])
  const state = useSyncExternalStore(store.subscribe, store.getState, store.getState)
  const [menu, setMenu] = useState(null)
  const [sheet, setSheet] = useState(false)
  const [mobileColumn, setMobileColumn] = useState(null)
  const [confirmation, setConfirmation] = useState(null)
  const [sessionText, setSessionText] = useState('')
  const [sessionError, setSessionError] = useState(null)
  const stage = useRef(null)
  const inspector = useRef(null)
  const dialog = useRef(null)
  const returnFocus = useRef(null)
  useEffect(() => { store.start(); return () => store.dispose() }, [store])
  useEffect(() => {
    if (!confirmation) return
    dialog.current?.showModal()
    return () => dialog.current?.close()
  }, [confirmation])
  useEffect(() => {
    if (!sheet || !window.matchMedia('(max-width: 768px)').matches) return
    returnFocus.current = document.activeElement
    inspector.current?.querySelector('button')?.focus()
    return () => returnFocus.current?.focus?.({ preventScroll: true })
  }, [sheet])
  useEffect(() => {
    const el = stage.current
    if (!el) return
    const fit = () => {
      const cols = [...el.children]
      cols.forEach(c => c.classList.remove('is-rail'))
      if (window.matchMedia('(max-width: 768px)').matches) return
      let total = cols.reduce((n, c) => n + c.offsetWidth, 0)
      for (let i = 0; total > el.clientWidth && i < cols.length - 2; i++) { total += 41 - cols[i].offsetWidth; cols[i].classList.add('is-rail') }
      el.scrollLeft = el.scrollWidth
    }
    const observer = new ResizeObserver(fit)
    observer.observe(el); fit()
    return () => observer.disconnect()
  }, [state.path.join(','), state.mode, state.wide, state.phase])
  function select(id, parent, queue = false) {
    const n = store.node(id)
    if (queue) store.selectFromQueue(id)
    else store.select(id, parent)
    setMobileColumn(null)
    setSheet(!opensNode(n) || queue)
  }
  function keydown(e) {
    if (e.key === 'Escape') { setMenu(null); setSheet(false); return }
    if (sheet && window.matchMedia('(max-width: 768px)').matches && e.key === 'Tab') {
      const controls = [...inspector.current.querySelectorAll('button:not(:disabled),a[href],input,textarea,[tabindex="0"]')]
      const first = controls[0], last = controls.at(-1)
      if (e.shiftKey && document.activeElement === first) { e.preventDefault(); last?.focus() }
      else if (!e.shiftKey && document.activeElement === last) { e.preventDefault(); first?.focus() }
    }
    if (/INPUT|TEXTAREA|SELECT/.test(e.target.tagName) || e.target.isContentEditable || confirmation || menu) return
    if (state.mode === 'queue' && store.queueKey(e.key)) { e.preventDefault(); e.stopPropagation() }
    if (state.mode === 'columns' && ['ArrowDown', 'ArrowUp'].includes(e.key)) {
      const rows = [...e.target.closest('.col-body')?.querySelectorAll('.row-main') || []]
      const i = rows.indexOf(e.target)
      if (i !== -1) { e.preventDefault(); rows[Math.max(0, Math.min(rows.length - 1, i + (e.key === 'ArrowDown' ? 1 : -1)))]?.focus() }
    }
  }
  function openMenu(e, kind, value) { setMenu({ kind, value, x: Math.min(e.currentTarget.getBoundingClientRect().right - 240, window.innerWidth - 250), y: Math.min(e.currentTarget.getBoundingClientRect().bottom + 4, window.innerHeight - 360) }) }
  const more = (kind, value, name) => <button type="button" className="btn btn--icon strip-more" aria-label={`More actions for ${name}`} aria-expanded={menu?.kind === kind && menu?.value === value} onClick={e => openMenu(e, kind, value)}><Icon name="more" /></button>
  if (state.phase !== 'ready') return <div className="crawl-monitor"><div className="pv-empty" role={state.phase === 'error' ? 'alert' : 'status'}><h1 className="ins-title">{state.error?.message || (state.reconnecting ? 'Reconnecting…' : 'Loading crawl…')}</h1><Button onClick={onBack}>Back to Library</Button></div></div>
  const crawl = state.crawl, counts = crawl.counts, live = store.live()
  const selected = state.selected, n = selected?.kind === 'node' ? store.node(selected.id) : null
  const detail = n ? state.details[n.id] : null
  const host = selected?.kind === 'host' ? selected : null
  const hostSummary = host ? state.trees[host.parent]?.external.hosts.find(h => h.host === host.host) : null
  const hostPage = host ? state.hostNodes[hostKey(host.parent, host.host)] : null
  const [tone, life] = lifecycle(state.job, crawl), seed = seedParts(crawl.seed_url)
  const parents = state.path.filter(id => opensNode(store.node(id)))
  const columns = [null, ...parents]
  const mobileIndex = Math.min(mobileColumn ?? columns.length - 1, columns.length - 1)
  const previewUid = detail?.preview?.entry_uid || n?.entry_uid
  const hostCap = crawl.max_pages_per_external_host
  function row(node, parent, inHost = false, queue = false) {
    if (!node) return null
    const status = nodeStatus(node), current = n?.id === node.id
    return <div key={node.id} className={`row${queue ? ' qrow' : ''}${current ? ' is-current' : state.path.includes(node.id) ? ' is-lineage' : ''}${status === 'denied' || status === 'depth-capped' ? ' is-dim' : ''}${state.decided.has(node.id) ? ' is-decided' : ''}`}>
      <button type="button" className="row-main" aria-current={current || undefined} title={node.url} onClick={() => select(node.id, parent, queue)}><span className="gs"><Glyph status={status} /></span><span className="vh">{STATUS_LABEL[status]}: </span><span className="row-label">{inHost ? inHostLabel(node) : node.label}</span>{queue && <><span className="q-anchor">{state.details[node.id]?.sources?.[0]?.anchor_text || ''}</span><span className="q-depth">D{node.depth}</span></>}<span className="row-meta">{node.verdict === 'recommended' && <span className="rec"><Icon name="star" /><span className="vh">Recommended</span></span>}{!queue && opensNode(node) && <><span className="count">{fmt(node.child_count)}</span><Icon name="chev" /></>}</span></button>
      <span className="row-actions">{decidable(node, live) && <><button type="button" className="ra ra--ok" aria-label={`Approve ${node.label}`} onClick={() => store.approve(node.id)}><Icon name="check" /></button>{status === 'pending' && <button type="button" className="ra ra--no" aria-label={`Deny ${node.label}`} onClick={() => store.deny(node.id)}><Icon name="x" /></button>}</>}{more('node', node.id, node.label)}</span>
    </div>
  }
  function hostRow(h, parent) {
    const key = hostKey(parent, h.host), open = !!state.openHosts[key], page = state.hostNodes[key]
    return <div key={key}><div className={`row row--host${host?.host === h.host && host.parent === parent ? ' is-current' : ''}`}><button type="button" className="row-main" aria-expanded={open} aria-controls={`host-${parent}-${h.host}`} onClick={() => store.selectHost(parent, h.host, { toggle: true })}><span className="gs disc"><Icon name="tri" /></span><span className="row-label">{h.host}</span><span className="row-meta"><span className="count">{fmt(h.count)}</span>{h.recommended > 0 && <span className="rec"><Icon name="star" />{fmt(h.recommended)}</span>}</span></button><span className="row-actions">{live && h.pending > 0 && <><button type="button" className="ra ra--ok" aria-label={`Approve ${h.recommended ? 'recommended' : 'all'} on ${h.host}`} onClick={() => store.approveHost(parent, h.host, h.recommended > 0)}><Icon name="check" /></button><button type="button" className="ra ra--no" aria-label={`Deny ${h.host}`} onClick={() => store.denyHost(h.host, parent)}><Icon name="x" /></button></>}{more('host', { parent, host: h.host }, h.host)}</span></div>{open && <div className="host-kids" id={`host-${parent}-${h.host}`} role="group" aria-label={`Links on ${h.host}`}>{page ? page.nodes.slice(0, 15).map(node => row(store.node(node.id), parent, true)) : <p className="col-empty">Loading links…</p>}{h.count > 15 && <button type="button" className="col-more" onClick={() => store.hostQueue(h.host)}>View all {fmt(h.count)} in Queue →</button>}<button type="button" className="col-more" onClick={() => { store.selectHost(parent, h.host); setSheet(true) }}>Inspect host</button></div>}</div>
  }
  function columnBody(parent) {
    if (parent == null) return row(store.node(state.seedId), null)
    const tree = state.trees[parent]
    if (!tree) return <p className="col-empty">Loading links…</p>
    const clustered = isClustered(tree), outside = tree.outside_prefix
    if (!clustered) return <>{[...tree.in_scope.nodes, ...outside.nodes, ...(state.flat[parent]?.nodes || [])].map(node => row(store.node(node.id), parent))}{(tree.in_scope.next_cursor || outside.next_cursor) && <button type="button" className="col-more" onClick={() => store.showMore(parent, 'nodes')}>Show more links</button>}{tree.depth_capped.count > 0 && <p className="col-empty">{fmt(tree.depth_capped.count)} links beyond depth {crawl.max_depth} recorded, not fetched.</p>}</>
    const allOutside = state.showAllOutside[parent]
    return <><h3 className="sec-h">In scope<span className="sec-n">{fmt(tree.in_scope.total)}</span></h3>{tree.in_scope.nodes.map(node => row(store.node(node.id), parent))}{tree.in_scope.nodes.length < tree.in_scope.total && <button type="button" className="col-more" onClick={() => store.showMore(parent, 'nodes')}>Show more in scope</button>}
      <h3 className="sec-h">Outside <span className="nocase">{scopePath(crawl)}</span><span className="sec-n">{fmt(outside.total)}</span></h3>{outside.nodes.slice(0, allOutside ? undefined : 5).map(node => row(store.node(node.id), parent))}{outside.total > (allOutside ? outside.nodes.length : Math.min(5, outside.nodes.length)) && <button type="button" className="col-more" onClick={() => store.showMore(parent, 'outside')}>Show more outside scope</button>}
      <h3 className="sec-h">External<span className="sec-n">{fmt(tree.external.total_hosts)} hosts</span></h3>{clustered ? <><div className="filter"><Icon name="search" /><input type="search" aria-label="Filter external hosts" placeholder="Filter hosts…" value={state.hostQuery[parent] || ''} onChange={e => store.setHostQuery(parent, e.target.value)} /></div>{tree.external.hosts.map(h => hostRow(h, parent))}{tree.external.next_cursor && <button type="button" className="col-more" onClick={() => store.showMore(parent, 'hosts')}>Show more hosts</button>}</> : (state.flat[parent]?.nodes || []).map(node => row(store.node(node.id), parent))}
      {tree.depth_capped.count > 0 && <p className="col-empty">{fmt(tree.depth_capped.count)} links beyond depth {crawl.max_depth} recorded, not fetched.</p>}</>
  }
  function nodeStrip() {
    if (!n) return null
    const status = nodeStatus(n)
    return <>{status === 'saved' ? <Button onClick={() => store.setTab('preview')}>Open preview <Icon name="ext" /></Button> : decidable(n, live) ? <><Button primary onClick={() => store.approve(n.id)}>{status === 'denied' ? 'Approve anyway' : isFile(n) ? 'Approve file' : approveMode(n) === 'site' ? <>Approve + site <span className="btn-sub">({hops(n.hops_left)})</span></> : 'Approve page'}</Button>{approveMode(n) === 'site' && status !== 'denied' && <Button onClick={() => store.approve(n.id, 'page')}>Page only</Button>}{status !== 'denied' && <Button danger onClick={() => store.deny(n.id)}>Deny</Button>}</> : <span className="strip-note"><Glyph status={status} /><span>{STATUS_LABEL[status]}{!live ? ' · approvals closed' : ''}</span></span>}{state.undo[n.id] && live && <Button onClick={() => store.undo(state.undo[n.id])}>Undo</Button>}{more('node', n.id, n.label)}</>
  }
  const groups = state.mode === 'queue' ? queueGroups(state.queue.ids.map(store.node).filter(Boolean).map(node => ({ ...node, parent_id: state.details[node.id]?.primary_parent?.id ?? node.parent_id })), state.queue.group) : []
  return <div className={`crawl-monitor${sheet ? ' sheet-open' : ''}`} onKeyDown={keydown}>
    <header className="hdr" inert={sheet && window.matchMedia('(max-width: 768px)').matches ? true : undefined}><div className="hdr-l"><button type="button" className="hdr-back" onClick={onBack} aria-label="Back to Library"><Icon name="back" /><span className="d-only">Library</span></button><span className="hdr-sep d-only" /><div className="hdr-id"><h1 className="hdr-url" title={crawl.seed_url}><span className="hdr-host">{seed.host}</span><span className="hdr-path">{seed.path}</span></h1><div className="hdr-sub"><span className="hdr-status"><span className={`dot dot--${tone}`} />{life}</span><button type="button" className="stat-pill" aria-expanded={menu?.kind === 'stats'} onClick={e => openMenu(e, 'stats')}><span><span className="d-only"><b>{fmt(counts.saved)}</b> saved · </span><b>{fmt(counts.pending_review)}</b> pending</span><Icon name="caret" /></button></div></div></div><div className="hdr-c d-only"><Modes store={store} state={state} /></div><div className="hdr-r">{live && <Button primary onClick={() => setConfirmation('finish')}>Finish<span className="d-only"> crawl</span></Button>}{more('crawl', null, 'crawl')}</div></header>
    {state.reconnecting && <div className="crawl-connection" role="status">Reconnecting…</div>}
    {crawl.needs_session_resupply && <div className="crawl-restart" role="status">This crawl needs your browser session after a server restart. <Button onClick={() => setConfirmation('session')}>Supply session</Button><Button onClick={() => setConfirmation('resume')}>Continue without session</Button></div>}
    {(crawl.discovery_capped || crawl.context_capped) && <div className="crawl-connection" role="status">{crawl.discovery_capped ? 'Discovery limit reached; recorded links remain reviewable. ' : ''}{crawl.context_capped ? 'Context limit reached; some links have no snippets.' : ''}</div>}
    <div className={`main${state.wide ? ' is-wide' : ''}`}><section className="left" aria-label={state.mode === 'columns' ? 'Crawl by depth' : 'Review queue'} inert={sheet && window.matchMedia('(max-width: 768px)').matches ? true : undefined}>
      <div className="mbar m-only"><nav className="crumbs" aria-label="Depth">{columns.map((parent, i) => <button type="button" key={parent ?? 'seed'} className="crumb" aria-current={i === mobileIndex || undefined} onClick={() => setMobileColumn(i)}>D{parent == null ? 0 : store.node(parent).depth + 1}</button>)}</nav><Modes store={store} state={state} /></div>
      {state.mode === 'columns' ? <div className="stage" ref={stage}>{columns.map((parent, i) => <section key={parent ?? 'seed'} className={`col${i >= columns.length - 2 ? ' col--wide' : ''}${i === mobileIndex ? ' is-m' : ''}`} aria-label={`Depth ${parent == null ? 0 : store.node(parent).depth + 1}`}><button type="button" className="col-rail" onClick={() => select(state.path[i], i ? state.path[i - 1] : null)}><span className="rail-d">D{i}</span><span className="rail-l">{store.node(state.path[i])?.label}</span></button><div className="col-h"><h2>{columnTitle(parent == null ? 0 : store.node(parent).depth + 1, parent == null ? null : state.trees[parent], crawl.max_depth)}</h2>{parent != null && <button type="button" className="col-h-btn m-only" onClick={() => { store.select(parent, i > 1 ? columns[i - 1] : null); setSheet(true) }}>{store.node(parent)?.label}<span className="vh"> details</span><Icon name="chev" /></button>}</div><div className="col-body">{columnBody(parent)}</div></section>)}</div> : <div className="q"><div className="q-bar"><div className="pills" role="group" aria-label="Filter">{[['all', 'All', counts.pending_review], ['rec', 'Recommended', state.queue.totals.rec], ['outside', `Outside ${scopePath(crawl)}`, state.queue.totals.outside], ['external', 'External', state.queue.totals.external], ['denied', 'Denied', counts.denied]].map(([key, label, count]) => <button type="button" className="pill" key={key} aria-pressed={state.queue.filter === key} onClick={() => store.setQueue({ filter: key })}>{label}<span className="pill-n">{fmt(count)}</span></button>)}</div><div className="q-tools"><div className="seg seg--sm" role="group" aria-label="Group by">{['host', 'branch', 'flat'].map(group => <button type="button" key={group} aria-pressed={state.queue.group === group} onClick={() => store.setQueue({ group })}>{group[0].toUpperCase() + group.slice(1)}</button>)}</div><div className="search"><Icon name="search" /><input type="search" aria-label="Search queue" placeholder="Search URLs" value={state.queue.search} onChange={e => store.setQueue({ search: e.target.value })} /></div></div></div><div className="q-list" aria-label={`${fmt(state.queue.total)} links`}>{groups.map(group => <div key={group.key || 'flat'}>{group.key && <div className="q-group"><span className="q-group-t">{state.queue.group === 'branch' ? `From ${store.node(Number(group.key.slice(2)))?.label || group.key}` : group.key}</span><span className="q-group-n">{fmt(group.nodes.length)}</span></div>}{group.nodes.map(node => row(node, null, state.queue.group === 'host', true))}</div>)}{state.queue.loaded && !state.queue.ids.length && <div className="q-empty"><p className="q-empty-t">Nothing to review here</p><p className="q-empty-d">Try another filter or search, or browse saved pages in Columns.</p></div>}{state.queue.total > state.queue.ids.filter(id => !state.decided.has(id)).length && <button type="button" className="col-more" onClick={store.queueMore}>Show more links</button>}</div><div className="q-keys d-only"><span><kbd>j</kbd><kbd>k</kbd> move</span><span><kbd>a</kbd> approve + site</span><span><kbd>p</kbd> page only</span><span><kbd>d</kbd> deny</span><span><kbd>space</kbd> preview</span></div></div>}
    </section><aside ref={inspector} className="ins" role={sheet && window.matchMedia('(max-width: 768px)').matches ? 'dialog' : undefined} aria-modal={sheet && window.matchMedia('(max-width: 768px)').matches ? true : undefined} aria-label={`Details for ${n?.label || host?.host || 'crawl'}`}><div className="ins-grip m-only" /><div className="strip">{host ? <>{live && <>{hostSummary?.recommended > 0 && <Button primary onClick={() => store.approveHost(host.parent, host.host, true)}>Approve <Icon name="star" />{fmt(hostSummary.recommended)}</Button>}<Button primary={!hostSummary?.recommended} onClick={() => store.approveHost(host.parent, host.host, false)}>All {fmt(hostSummary?.pending)}</Button><Button danger onClick={() => store.denyHost(host.host, host.parent)}>Deny host</Button></>}{more('host', host, host.host)}</> : nodeStrip()}</div><div className="ins-tabs"><div className="tabs" role="tablist" aria-label="Inspector">{['details', 'preview'].map(tab => <button type="button" key={tab} id={`crawl-tab-${tab}`} role="tab" className="tab" aria-selected={state.tab === tab} aria-controls="crawl-ins-panel" tabIndex={state.tab === tab ? 0 : -1} onClick={() => store.setTab(tab)} onKeyDown={e => { if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') { e.preventDefault(); const next = tab === 'details' ? 'preview' : 'details'; store.setTab(next); document.getElementById(`crawl-tab-${next}`)?.focus() } }}>{tab === 'details' ? 'Details' : 'Preview'}</button>)}</div><button type="button" className="btn btn--icon ins-expand d-only" aria-label="Expand inspector" aria-pressed={state.wide} onClick={store.toggleWide}><Icon name="expand" /></button><button type="button" className="btn btn--icon sheet-x m-only" aria-label="Close details" onClick={() => setSheet(false)}><Icon name="x" /></button></div>
      <div className={`ins-body${state.tab === 'preview' ? ' is-preview' : ''}`} id="crawl-ins-panel" role="tabpanel" aria-labelledby={`crawl-tab-${state.tab}`} tabIndex={state.tab === 'details' ? 0 : undefined}>{state.tab === 'preview' ? previewUid && !host ? <CrawlPreview key={previewUid} api={api} archiveId={archiveId} entryUid={previewUid} title={detail?.title || n.label} originalUrl={n.url} /> : <div className="pv-empty"><span className="pv-empty-g"><Glyph status={n ? nodeStatus(n) : 'pending'} /></span><p className="pv-empty-t">{host ? 'Hosts have no preview' : 'Not fetched yet'}</p><p className="pv-empty-d">{host ? 'Pick a link to see its saved copy.' : 'A saved copy appears after this link is captured.'}</p>{n && <a className="btn" href={n.url} target="_blank" rel="noopener noreferrer">Open live URL <Icon name="ext" /></a>}</div> : host ? <><h2 className="ins-title">{host.host}</h2><p className="ins-url">{fmt(hostSummary?.count)} links from this page</p><p className="ins-meta">{fmt(hostSummary?.pending)} pending · {fmt(hostSummary?.saved)} saved · {fmt(hostSummary?.queued)} queued</p><p className="ins-line ins-quiet">{hostCap ? `Host cap ${hostCap}: ${fmt((hostSummary?.saved || 0) + (hostSummary?.queued || 0))} used here. Approvals beyond the host’s remaining budget stay pending.` : 'Only the global page cap applies.'}</p><section className="ins-sec"><h3 className="ins-k">Links</h3>{(hostPage?.nodes || []).slice(0, 15).map(node => <button type="button" className="mini" key={node.id} onClick={() => select(node.id, host.parent)}><Glyph status={nodeStatus(node)} /><span>{inHostLabel(node)}</span></button>)}</section><p className="prov"><span className="prov-k">Policy</span>External links wait for approval unless an explicit rule applies.</p></> : n ? <><h2 className="ins-title">{detail?.title || n.label}</h2><p className="ins-url">{n.url}</p><p className="ins-meta"><span className="meta-s"><Glyph status={nodeStatus(n)} />{STATUS_LABEL[nodeStatus(n)]}</span> · {scopeText(n, crawl)} · D{n.depth} of {crawl.max_depth} · {hops(n.hops_left)}</p>{n.verdict === 'recommended' && <p className="ins-rec"><Icon name="star" /><span><b>Recommended</b>{detail?.classifier_reason && ` · ${detail.classifier_reason}`}</span></p>}{n.skip_reason === 'host_budget' && <p className="ins-line" role="status">This host reached its {hostCap}-page cap. This link stays pending; approve another site or deny the remaining links.</p>}{detail?.error_text && <p className="ins-line" role="alert">{detail.error_text}</p>}{n.child_count > 0 && <p className="ins-line"><b>{fmt(n.child_count)} links found</b></p>}{detail?.depth_capped_children > 0 && <p className="ins-line ins-quiet">{fmt(detail.depth_capped_children)} links beyond the depth limit recorded, not fetched.</p>}{detail?.omitted_links_count > 0 && <p className="ins-line ins-quiet">{fmt(detail.omitted_links_count)} additional links omitted by the discovery limit.</p>}{(detail?.sources || []).map((source, i) => <section key={`${source.from.id}-${i}`} className="ins-sec"><h3 className="ins-k">{i ? 'Also linked from' : 'Source'}</h3><figure className="ctx">{source.context_snippet && <blockquote>{contextParts(source.context_snippet, source.anchor_text).map((part, j) => part.bold ? <b key={j}>{part.text}</b> : part.text)}</blockquote>}<figcaption>From <button type="button" className="link" onClick={() => store.reveal(source.from.id)}>{source.from.label}</button> · {source.edge_kind === 'redirect' ? 'redirect' : <>in <code className="zone">&lt;{source.dom_zone}&gt;</code></>}</figcaption></figure></section>)}{detail?.also_linked_from > 0 && <p className="ins-line ins-quiet">Also linked from {fmt(detail.also_linked_from)} other pages.</p>}<p className="prov"><span className="prov-k">Policy</span>{detail?.policy_note || 'Loading policy…'}</p>{detail?.grants?.map((grant, i) => <p key={i} className="ins-quiet">{GRANT_LABELS[grant.mode] || grant.mode}{grant.scope_key && !grant.scope_key.includes('://') ? ` · ${grant.scope_key}` : ''} · from depth {grant.min_depth}</p>)}</> : <p>Select a link.</p>}</div>
    </aside></div>
    <button type="button" className="scrim scrim--sheet" aria-label="Close inspector" tabIndex={-1} onClick={() => setSheet(false)} />
    {menu && <><button type="button" className="crawl-menu-dismiss" aria-label="Close actions" onClick={() => setMenu(null)} /><div className="menu menu--sheet" style={{ left: Math.max(8, menu.x), top: Math.max(8, menu.y) }} onKeyDown={e => { if (e.key === 'Escape') setMenu(null) }}>{menu.kind === 'stats' ? <dl>{[['Depth', crawl.max_depth], ['Global pages', `${crawl.global_slots_used} / ${crawl.max_pages}`], ['Pages per external site', hostCap || 'Global cap only'], ['Scope', crawl.scope_url], ['Robots', crawl.respect_robots ? 'Respected' : 'Ignored'], ['Discovered', counts.discovered]].map(([label, value]) => <div className="kv-r" key={label}><dt>{label}</dt><dd>{value}</dd></div>)}</dl> : (() => {
      const run = fn => () => { setMenu(null); fn() }
      const item = (label, fn, disabled = !live) => <button type="button" key={label} className="menu-item" disabled={disabled} onClick={run(fn)}>{label}</button>
      if (menu.kind === 'crawl') return <>{item('Approve all pending', () => setConfirmation('all'))}{item('Pre-approve future external links', () => setConfirmation('future'))}{item('Suggest which links to keep', () => store.classify(), !live || !crawl.classifier?.enabled || crawl.classifier.calls_used >= crawl.classifier.calls_cap)}{item('Stop crawl', () => setConfirmation('stop'))}</>
      if (menu.kind === 'host') { const h = menu.value; return <>{item('Approve recommended', () => store.approveHost(h.parent, h.host, true))}{item('Approve all on this page', () => store.approveHost(h.parent, h.host, false))}{item('Pre-approve host · future + pending', () => store.preapproveHost(h.host))}{item('Deny host · future + pending', () => store.denyHost(h.host, h.parent))}{item('View in Queue', () => store.hostQueue(h.host), false)}</> }
      const node = store.node(menu.value)
      return <>{item('Approve page only', () => store.approve(node.id, 'page'), !decidable(node, live))}{!isFile(node) && item('Approve branch', () => store.approveBranch(node.id))}{item('Deny branch', () => store.denyBranch(node.id))}{item('Pre-approve host · future + pending', () => store.preapproveHost(node.host))}{item('Deny host · future + pending', () => store.denyHost(node.host))}{state.undo[node.id] && item('Undo decision', () => store.undo(state.undo[node.id]))}</>
    })()}<button type="button" className="menu-item" onClick={() => setMenu(null)}>Close</button></div></>}
    {confirmation && <dialog ref={dialog} className="dlg" onCancel={() => { setConfirmation(null); setSessionText('') }} aria-labelledby="crawl-confirm-title"><h2 id="crawl-confirm-title" className="dlg-t">{{ finish: 'Finish this crawl?', stop: 'Stop this crawl?', all: 'Approve all pending links?', future: 'Pre-approve future external links?', resume: 'Continue without your session?', session: 'Supply browser session' }[confirmation]}</h2><div className="dlg-b">{confirmation === 'session' ? <><label htmlFor="crawl-session">Browser session JSON (kept in memory only)</label><textarea id="crawl-session" value={sessionText} onChange={e => setSessionText(e.target.value)} autoComplete="off" spellCheck={false} /><p className="muted">Supply the browser_session object used for capture: url, cookies and local_storage.</p>{sessionError && <p role="alert">{sessionError}</p>}</> : <p>{confirmation === 'finish' || confirmation === 'stop' ? 'Saved pages are kept. Remaining unfetched links will be skipped; approvals close.' : confirmation === 'resume' ? 'Pages requiring sign-in may be saved as their public version.' : 'Page, depth and per-site limits still apply. Explicit denials are kept.'}</p>}</div><div className="dlg-a"><Button onClick={() => { setConfirmation(null); setSessionText('') }}>Cancel</Button><Button primary onClick={async () => { if (confirmation === 'session') { try { const session = JSON.parse(sessionText); if (!session || typeof session !== 'object' || Array.isArray(session)) throw new Error('Enter a browser_session object.'); await api.postCrawlSession(archiveId, jobUid, session); setSessionText(''); setSessionError(null); await store.refreshNow() } catch (e) { setSessionError(e.message); return } } else await ({ finish: store.finish, stop: store.stop, all: store.approveAllPending, future: store.preapproveExternal, resume: store.resumeWithoutSession }[confirmation])(); setConfirmation(null) }}>Confirm</Button></div></dialog>}
    {notice && <div className="crawl-toast is-on" role={notice.type === 'error' || notice.type === 'warning' ? 'alert' : 'status'}><div className="crawl-toast-m"><b>{notice.headline}</b>{notice.text && <div>{notice.text}</div>}</div>{notice.action && <button type="button" className="crawl-toast-b" onClick={() => { notice.action.run(); setNotice(null) }}>{notice.action.label}</button>}<button type="button" className="crawl-toast-b" aria-label="Dismiss message" onClick={() => setNotice(null)}>×</button></div>}
  </div>
}
