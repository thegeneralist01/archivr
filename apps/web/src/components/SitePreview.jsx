import { useEffect, useState } from 'react'
import { fetchEntryChildren, fetchEntryDetail } from '../api'
import IframePreview from './IframePreview'

export default function SitePreview({ archiveId, entryUid }) {
  const [preview, setPreview] = useState(null)
  const [error, setError] = useState(false)
  const [loading, setLoading] = useState(true)

  useEffect(() => {
    let cancelled = false
    setPreview(null)
    setError(false)
    setLoading(true)
    async function load() {
      try {
        const children = await fetchEntryChildren(archiveId, entryUid)
        const child = children[0]
        if (!child || cancelled) return
        const detail = await fetchEntryDetail(archiveId, child.entry_uid)
        const index = detail.artifacts.findIndex(artifact => artifact.artifact_role === 'primary_media')
        if (!cancelled && index !== -1) setPreview({ child, index })
      } catch {
        if (!cancelled) setError(true)
      } finally {
        if (!cancelled) setLoading(false)
      }
    }
    load()
    return () => { cancelled = true }
  }, [archiveId, entryUid])

  if (preview) {
    return <IframePreview type="page"
      src={`/api/archives/${archiveId}/entries/${preview.child.entry_uid}/artifacts/${preview.index}`}
      title={preview.child.title} originalUrl={preview.child.original_url} />
  }
  return <div className="preview-panel preview-panel--no-preview" role="status">
    {loading ? 'Loading…' : error ? 'Could not load the site preview' : 'No pages archived yet'}
  </div>
}
