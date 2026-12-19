import { afterEach, describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'

const originalWindow = globalThis.window
globalThis.window = { fetch: globalThis.fetch }
const {
  RecoveryKeyStep, wizardCanClose, downloadRecoveryKit, recoveryKitFilename, encryptionStatusLabel,
} = await import('./StorageEncryption.jsx')
globalThis.window = originalWindow

const originalDocument = globalThis.document
const originalCreate = URL.createObjectURL
afterEach(() => {
  globalThis.document = originalDocument
  URL.createObjectURL = originalCreate
})

const result = {
  key_id: '9f4c2a1b8e7d6c5a',
  recovery_key: 'archivrkey1qqqsyqcyq5rqwzqfpg9scrgwpugpzysn',
  recovery_kit_text: 'archivr recovery kit\nkey: archivrkey1…\n',
}
const uid = '550e8400-e29b-41d4-a716-446655440000'
const noop = () => {}

describe('encryption setup wizard', () => {
  test('cannot be closed while the recovery key is shown and unacknowledged', () => {
    expect(wizardCanClose({ step: 'setup', acknowledged: false })).toBe(true)
    expect(wizardCanClose({ step: 'key', acknowledged: false })).toBe(false)
    expect(wizardCanClose({ step: 'key', acknowledged: true })).toBe(true)
  })

  test('shows the key once with a kit download, and Done stays disabled until acknowledged', () => {
    const html = renderToStaticMarkup(
      <RecoveryKeyStep result={result} archiveUid={uid} acknowledged={false} onAcknowledge={noop} onDownload={noop} onDone={noop} />,
    )
    expect(html).toContain(result.recovery_key)
    expect(html).toContain('Download Recovery Kit')
    expect(html).toContain(`archivr-recovery-kit-${uid}.txt`)
    expect(html).toContain('I have saved the recovery key')
    expect(html).toMatch(/<button type="button" class="btn-primary" disabled="">Done<\/button>/)

    const acknowledged = renderToStaticMarkup(
      <RecoveryKeyStep result={result} archiveUid={uid} acknowledged onAcknowledge={noop} onDownload={noop} onDone={noop} />,
    )
    expect(acknowledged).toMatch(/<button type="button" class="btn-primary">Done<\/button>/)
  })

  test('the kit downloads recovery_kit_text under the archive-specific file name', async () => {
    const anchors = []
    let blob = null
    globalThis.document = {
      createElement: () => { const a = { click() { this.clicked = true } }; anchors.push(a); return a },
      body: { appendChild: noop, removeChild: noop },
    }
    URL.createObjectURL = b => { blob = b; return 'blob:kit' }
    downloadRecoveryKit(result.recovery_kit_text, uid)
    expect(anchors).toHaveLength(1)
    expect(anchors[0].download).toBe(recoveryKitFilename(uid))
    expect(anchors[0].href).toBe('blob:kit')
    expect(anchors[0].clicked).toBe(true)
    expect(await blob.text()).toBe(result.recovery_kit_text)
  })

  test('status badge text', () => {
    expect(encryptionStatusLabel({ enabled: true, key_id: '9f4c2a1b8e7d6c5a' })).toBe('Enabled · Key ID 9f4c…')
    expect(encryptionStatusLabel({ enabled: false })).toBe('Disabled')
  })
})
