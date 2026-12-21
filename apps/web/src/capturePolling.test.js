import { expect, test } from 'bun:test'
import { watchForeignCaptures } from './capturePolling'

const flush = async () => { await Promise.resolve(); await Promise.resolve() }

function harness({ hidden = false, fetchJobs = async () => [] } = {}) {
  const listeners = new Set()
  const timers = new Map()
  const visibility = {
    hidden,
    addEventListener: (_, listener) => listeners.add(listener),
    removeEventListener: (_, listener) => listeners.delete(listener),
  }
  let captures = []
  let commits = 0
  let settled = 0
  let calls = 0
  let timerId = 0
  const stop = watchForeignCaptures({
    archiveId: 'archive', visibility,
    fetchJobs: async () => { calls++; return fetchJobs() },
    getOwnJobs: () => [{ jobUid: 'own' }],
    updateCaptures: update => {
      const next = update(captures)
      if (next !== captures) commits++
      captures = next
    },
    onSettled: () => { settled++ },
    schedule: fn => { timers.set(++timerId, fn); return timerId },
    cancel: id => timers.delete(id),
  })
  return {
    stop,
    get captures() { return captures },
    get commits() { return commits },
    get settled() { return settled },
    get calls() { return calls },
    get timers() { return timers.size },
    setHidden(hidden) { visibility.hidden = hidden; for (const listener of listeners) listener() },
    async tick() {
      const pending = [...timers.values()]
      timers.clear()
      for (const fn of pending) await fn()
    },
  }
}

const job = (uid, crawl = null) => ({
  job_uid: uid, archive_id: 'archive', notes_json: JSON.stringify({ locator: 'https://example.com', crawl }),
})

test('idle and unchanged jobs preserve state; progress and settlement update it', async () => {
  let jobs = []
  const h = harness({ fetchJobs: async () => jobs })
  try {
    await flush()
    await h.tick()
    expect(h.commits).toBe(0)
    jobs = [job('own'), job('foreign', { pages: 1 })]
    await h.tick()
    expect(h.captures.map(job => job.jobUid)).toEqual(['foreign'])
    expect(h.commits).toBe(1)
    await h.tick()
    expect(h.commits).toBe(1)
    jobs = [job('foreign', { pages: 2 })]
    await h.tick()
    expect(h.captures[0].crawl.pages).toBe(2)
    jobs = []
    await h.tick()
    expect(h.captures).toEqual([])
    expect(h.settled).toBe(1)
    await h.tick()
    expect(h.commits).toBe(3)
    expect(h.settled).toBe(1)
  } finally { h.stop() }
})

test('hidden tabs stop polling and resume immediately when visible', async () => {
  const h = harness({ hidden: true })
  try {
    await flush()
    expect(h.calls).toBe(0)
    expect(h.timers).toBe(0)
    h.setHidden(false)
    await flush()
    expect(h.calls).toBe(1)
    h.setHidden(true)
    expect(h.timers).toBe(0)
    await h.tick()
    expect(h.calls).toBe(1)
    h.setHidden(false)
    await flush()
    expect(h.calls).toBe(2)
  } finally { h.stop() }
})

test('in-flight requests neither overlap nor update an unmounted archive', async () => {
  let finish
  const h = harness({ fetchJobs: () => new Promise(resolve => { finish = resolve }) })
  h.setHidden(true)
  h.setHidden(false)
  expect(h.calls).toBe(1)
  h.stop()
  finish([job('late')])
  await flush()
  expect(h.captures).toEqual([])
  expect(h.timers).toBe(0)
})
