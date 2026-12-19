import { useCallback, useEffect, useRef, useState } from 'react'
import { probeStorageError } from '../api'

// One sentence for a storage read failure (design §7.1 / §13 `code`).
export function storageErrorMessage(err) {
  const where = err?.backend_label ? `Stored on ${err.backend_label}` : 'Stored on a remote backend'
  switch (err?.code) {
    case 'storage_backend_offline':
      return `${where}, which is currently offline.`
    case 'storage_backend_transient':
      return `${where}, which is temporarily unavailable.`
    case 'storage_backend_misconfigured':
    case 'storage_host_key_mismatch':
      return `${where}, which is misconfigured. An admin can check it in Settings › Storage.`
    case 'storage_key_unavailable':
    case 'storage_key_mismatch':
      return `${where}, but the encryption key is not available on this server.`
    case 'storage_blob_corrupt':
      return 'The stored copy failed its integrity check and no healthy copy is reachable.'
    default:
      return err?.message || 'This file is currently unavailable.'
  }
}

// Inline replacement for a media element whose bytes live on an unreachable
// storage backend. `compact` fits the audio bar.
export default function StorageOfflineNotice({ error, onRetry, compact = false }) {
  const retryAfter = Number(error?.retry_after_seconds)
  return (
    <div className={`storage-offline${compact ? ' storage-offline--compact' : ''}`} role="alert">
      <span className="storage-offline__text">{storageErrorMessage(error)}</span>
      {!compact && Number.isFinite(retryAfter) && retryAfter > 0 && (
        <span className="storage-offline__hint">The server suggests retrying in {retryAfter} s.</span>
      )}
      {onRetry && (
        <button type="button" className="btn-ghost storage-offline__retry" onClick={onRetry}>Retry</button>
      )}
    </div>
  )
}

// For media elements that only report "error": probes `url` once per failure
// and keeps the storage error, if that is what broke it. `attempt` changes on
// Retry so callers can remount or reload the element.
export function useMediaStorageError(url) {
  const [error, setError] = useState(null)
  const [attempt, setAttempt] = useState(0)
  const probeRef = useRef(null)

  useEffect(() => {
    setError(null)
    return () => probeRef.current?.abort()
  }, [url])

  const check = useCallback(() => {
    if (!url) return
    probeRef.current?.abort()
    const controller = new AbortController()
    probeRef.current = controller
    probeStorageError(url, { signal: controller.signal }).then(err => {
      if (!controller.signal.aborted && err) setError(err)
    })
  }, [url])

  const retry = useCallback(() => {
    probeRef.current?.abort()
    setError(null)
    setAttempt(n => n + 1)
  }, [])

  return { error, attempt, check, retry }
}
