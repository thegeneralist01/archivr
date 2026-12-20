import { describe, expect, test } from 'bun:test'
import { describeExpiry, entryOpenKind } from './utils.js'

const now = new Date('2026-10-09T00:00:00Z')

describe('describeExpiry', () => {
  test('null expiry means the token never expires', () => {
    expect(describeExpiry(null, now)).toEqual({ expired: false, text: 'Never expires' })
  })

  test('a future expiry shows the UTC date', () => {
    expect(describeExpiry('2026-11-01T12:00:00Z', now)).toEqual({ expired: false, text: 'Expires 2026-11-01' })
  })

  test('a past expiry is marked expired', () => {
    expect(describeExpiry('2026-10-01T12:00:00Z', now)).toEqual({ expired: true, text: 'Expired 2026-10-01' })
  })

  test('an expiry exactly at now counts as expired', () => {
    expect(describeExpiry('2026-10-09T00:00:00Z', now).expired).toBe(true)
  })

  test('an unparseable value is shown verbatim and not marked expired', () => {
    expect(describeExpiry('not-a-date', now)).toEqual({ expired: false, text: 'Expires not-a-date' })
  })
})

describe('entryOpenKind', () => {
  const detail = (entity_kind, relpath) => ({
    summary: { entity_kind },
    artifacts: relpath ? [{ artifact_role: 'primary_media', relpath }] : [],
  })

  test('audio plays, previewable media and tweets preview, the rest has nothing to open', () => {
    expect(entryOpenKind(detail('video', 'media/a.M4A'))).toBe('play')
    expect(entryOpenKind(detail('video', 'media/a.mp4'))).toBe('preview')
    expect(entryOpenKind(detail('tweet_thread', null))).toBe('preview')
    expect(entryOpenKind(detail('tweet_trace', null))).toBe('preview')
    expect(entryOpenKind(detail('site', null))).toBe('preview')
    expect(entryOpenKind(detail('file', 'files/a.zip'))).toBeNull()
    expect(entryOpenKind(null)).toBeNull()
  })
})
