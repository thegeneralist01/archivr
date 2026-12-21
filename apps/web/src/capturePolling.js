// One request at a time; hidden tabs neither poll nor publish stale results.
export function watchForeignCaptures({
  archiveId, fetchJobs, getOwnJobs, updateCaptures, onSettled,
  visibility = document, schedule = setTimeout, cancel = clearTimeout,
}) {
  let previousUids = new Set()
  let stopped = false
  let inFlight = false
  let timer

  const poll = async () => {
    if (stopped || visibility.hidden || inFlight) return
    cancel(timer)
    inFlight = true
    try {
      const activeJobs = await fetchJobs(archiveId)
      if (stopped || visibility.hidden) return
      const ownUids = new Set(getOwnJobs().map(job => job.jobUid))
      const foreign = activeJobs.filter(job => !ownUids.has(job.job_uid)).map(job => {
        let notes = {}
        try { notes = JSON.parse(job.notes_json || '{}') } catch {}
        return {
          id: job.job_uid, jobUid: job.job_uid, locator: notes.locator || '',
          archiveId: job.archive_id, crawl: notes.crawl ?? null,
        }
      })
      updateCaptures(previous => (
        previous.length === foreign.length && previous.every((job, i) => {
          const next = foreign[i]
          return job.jobUid === next.jobUid && job.locator === next.locator
            && job.archiveId === next.archiveId && JSON.stringify(job.crawl) === JSON.stringify(next.crawl)
        })
      ) ? previous : foreign)
      const nextUids = new Set(foreign.map(job => job.jobUid))
      if ([...previousUids].some(uid => !nextUids.has(uid))) onSettled()
      previousUids = nextUids
    } catch {} finally {
      inFlight = false
      if (!stopped && !visibility.hidden) timer = schedule(poll, 3000)
    }
  }
  const onVisibilityChange = () => {
    cancel(timer)
    if (!visibility.hidden) poll()
  }
  visibility.addEventListener('visibilitychange', onVisibilityChange)
  poll()
  return () => {
    stopped = true
    cancel(timer)
    visibility.removeEventListener('visibilitychange', onVisibilityChange)
  }
}
