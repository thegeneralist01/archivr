import { describe, expect, test } from 'bun:test'
import { createCrawlStore } from './crawlStore.js'
import { createCrawlBackend, createFakeApi } from './fixture.js'

function setup(options = {}) {
  const backend = createCrawlBackend()
  const api = createFakeApi(backend, options)
  const notices = []
  let id = 0
  const store = createCrawlStore({ api, archiveId: 'personal', jobUid: 'job_crawl', notify: notice => notices.push(notice), uuid: () => `test-${++id}` })
  return { backend, api, notices, store }
}

describe('crawl monitor decisions', () => {
  test('files queue page-only and Undo restores pending review', async () => {
    const { backend, api, notices, store } = setup()
    await store.ready()
    const id = backend.nodeId('thirdpdf')
    await store.reveal(id)
    await store.approve(id, 'site')
    const decision = api.calls.find(c => c[0] === 'postCrawlDecision')[3]
    expect(decision.mode).toBe('page')
    expect(decision.expected_policy_version).toBe(7)
    expect(store.node(id).acquisition_state).toBe('queued')
    expect(notices.at(-1).action.label).toBe('Undo')
    await notices.at(-1).action.run()
    expect(store.node(id).review_state).toBe('pending_review')
    store.dispose()
  })

  test('bulk approval reports deferred host-budget links instead of hiding them', async () => {
    const { backend, notices, store } = setup()
    await store.ready()
    await store.reveal(backend.nodeId('hub'))
    const response = await store.approveHost(backend.nodeId('hub'), 'github.com', false)
    expect(response.queued_count).toBe(30)
    expect(response.deferred_by_host_cap_count).toBe(17)
    expect(notices.at(-1).headline).toContain('17 over the host cap stay pending')
    const pending = backend.nodesPage({ host: 'github.com', review_state: 'pending_review' })
    expect(pending.total).toBe(17)
    expect(pending.nodes.every(n => n.skip_reason === 'host_budget')).toBe(true)
    store.dispose()
  })

  test('queue keyboard triage retains the decided row and advances to the next', async () => {
    const { store } = setup()
    await store.ready()
    store.setMode('queue')
    await store.loadQueue()
    const [first, next] = store.getState().queue.ids
    store.selectFromQueue(first)
    await store.decideSelected('d')
    expect(store.getState().selected.id).toBe(next)
    expect(store.getState().queue.ids).toContain(first)
    expect(store.node(first).review_state).toBe('denied')
    store.dispose()
  })

  test('queue fills a bounded window using server cursors', async () => {
    const { api, store } = setup()
    await store.ready()
    store.setMode('queue')
    await store.loadQueue()
    expect(store.getState().queue.ids.length).toBe(120)
    const reads = api.calls.filter(c => c[0] === 'getCrawlNodes' && c[3].review_state === 'pending_review' && c[3].limit > 1)
    expect(reads.every(c => c[3].limit <= 50)).toBe(true)
    expect(reads.some(c => c[3].cursor)).toBe(true)
    store.dispose()
  })

  test('a creator-only read failure is surfaced, not silently polled forever', async () => {
    const { store } = setup({ wrap: (fn, name) => {
      if (name === 'getCaptureJob') return Promise.reject(Object.assign(new Error('not found'), { status: 404 }))
      return fn()
    } })
    await store.refreshNow()
    expect(store.getState().phase).toBe('error')
    expect(store.getState().error.message).toContain('belongs to someone else')
    store.dispose()
  })

  test('a saved seed discovered after startup becomes navigable on refresh', async () => {
    const { backend, store } = setup()
    const seed = backend.nodes.find(n => n.key === 'seed')
    seed.acquisition_state = 'queued'
    await store.ready()
    expect(store.node(seed.id).acquisition_state).toBe('queued')
    seed.acquisition_state = 'saved'
    backend.revisions.data++
    await store.refreshNow()
    expect(store.node(seed.id).acquisition_state).toBe('saved')
    expect(store.getState().trees[seed.id].in_scope.nodes.length).toBe(3)
    store.dispose()
  })
})
