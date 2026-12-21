import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

const originalWindow = globalThis.window
globalThis.window = { fetch: globalThis.fetch }
const { default: StoreTransferSettings, DEFAULT_IMPORT_OPTIONS } = await import('./StoreTransferSettings')
const { storeExportUrl } = await import('../api')
globalThis.window = originalWindow

describe('StoreTransferSettings', () => {
  test('renders export link, import modes and default options', () => {
    const markup = renderToStaticMarkup(
      <StoreTransferSettings archiveId="personal" />
    )
    expect(markup).toContain('Store transfer')
    expect(markup).toContain('Download store bundle')
    expect(markup).toContain('href="/api/archives/personal/store/export"')
    expect(markup).toContain('Upload bundle')
    expect(markup).toContain('From another Archivr instance')
    expect(markup).toContain('Bundle ZIP')
    expect(markup).toContain('accept=".zip,application/zip"')
    expect(markup).toContain('Preserve original dates')
    expect(markup).toContain('Create new collections')
    expect(markup).toContain('Merge tags by path')
    expect(markup).toContain('Preserve visibility')
    expect(markup).toContain('Preserve entry IDs (skip existing)')
  })

  test('default options preserve dates, create collections, merge tags and visibility and keep IDs', () => {
    expect(DEFAULT_IMPORT_OPTIONS).toEqual({
      dates: 'preserve',
      collections: 'new',
      tags: 'merge',
      visibility: 'preserve',
      ids: 'preserve',
    })
  })

  test('export URL encodes the archive id', () => {
    expect(storeExportUrl('a b/c')).toBe('/api/archives/a%20b%2Fc/store/export')
  })
})
