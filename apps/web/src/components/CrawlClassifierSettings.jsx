export const CLASSIFIER_PROVIDER_LABELS = {
  anthropic_http: 'Anthropic API',
  openai_compatible: 'OpenAI-compatible API',
  claude_cli: 'Claude CLI',
  codex_cli: 'Codex CLI',
}

export const CLASSIFIER_DISCLOSURE =
  'Sends waiting link URLs and nearby text to the selected provider when enabled on a crawl.'

export function classifierProviderLabel(kind) {
  return CLASSIFIER_PROVIDER_LABELS[kind] ?? kind
}

function sourceText(source) {
  return source === 'title_model' ? 'title model' : source
}

export function describeClassifierSummary(classifier) {
  if (!classifier) {
    return { active: false, text: 'Inactive (off). Local boilerplate heuristics still run.' }
  }
  if (classifier.active && classifier.provider) {
    const providerSrc = classifier.provider_source ? ` (${sourceText(classifier.provider_source)})` : ''
    const parts = [`Provider: ${classifierProviderLabel(classifier.provider)}${providerSrc}`]
    if (classifier.model) {
      const modelSrc = classifier.model_source ? ` (${sourceText(classifier.model_source)})` : ''
      parts.push(`model ${classifier.model}${modelSrc}`)
    }
    if (classifier.timeout_secs) {
      const timeoutSrc = classifier.timeout_source && classifier.timeout_source !== 'default'
        ? ` (${sourceText(classifier.timeout_source)})`
        : ''
      parts.push(`${classifier.timeout_secs}s timeout${timeoutSrc}`)
    }
    if (classifier.max_tokens) {
      const tokSrc = classifier.max_tokens_source === 'env' ? ' (env)' : ''
      parts.push(`${classifier.max_tokens} max tokens${tokSrc}`)
    }
    return { active: true, text: `Active: ${parts.join(' · ')}` }
  }
  if (classifier.provider) {
    const src = classifier.provider_source ? ` (${sourceText(classifier.provider_source)})` : ''
    return {
      active: false,
      text: `Inactive: ${classifierProviderLabel(classifier.provider)}${src} is not currently usable.`,
    }
  }
  return { active: false, text: 'Inactive (off). Local boilerplate heuristics still run.' }
}

export function crawlSettingsFromResponse(value) {
  return {
    crawl_max_depth: value.crawl_max_depth ?? 3,
    crawl_max_pages: value.crawl_max_pages ?? 100,
    crawl_respect_robots: value.crawl_respect_robots ?? true,
    crawl_include_files: value.crawl_include_files ?? true,
    crawl_max_file_mib: value.crawl_max_file_mib ?? 0,
    crawl_classifier_provider: value.crawl_classifier_provider ?? '',
    crawl_classifier_model: value.crawl_classifier_model ?? '',
    crawl_classifier_max_tokens: value.crawl_classifier_max_tokens ?? '',
    crawl_classifier_timeout_secs: value.crawl_classifier_timeout_secs ?? '',
    crawl_classifier: value.crawl_classifier ?? null,
  }
}

export function buildCrawlSettingsPayload(settings) {
  const maxTokensRaw = settings.crawl_classifier_max_tokens
  const timeoutRaw = settings.crawl_classifier_timeout_secs
  return {
    crawl_max_depth: settings.crawl_max_depth,
    crawl_max_pages: settings.crawl_max_pages,
    crawl_respect_robots: settings.crawl_respect_robots,
    crawl_include_files: settings.crawl_include_files,
    crawl_max_file_mib: settings.crawl_max_file_mib,
    crawl_classifier_provider: (settings.crawl_classifier_provider ?? '').trim(),
    crawl_classifier_model: (settings.crawl_classifier_model ?? '').trim(),
    crawl_classifier_max_tokens:
      maxTokensRaw === '' || maxTokensRaw == null ? 0 : Math.trunc(Number(maxTokensRaw)),
    crawl_classifier_timeout_secs:
      timeoutRaw === '' || timeoutRaw == null ? 0 : Math.trunc(Number(timeoutRaw)),
  }
}

/**
 * Settings › Instance › Crawling controls for the optional AI link classifier.
 * Reads `settings.crawl_classifier` (`GET /api/admin/instance-settings`) for available
 * providers, fallbacks and active status; writes raw `crawl_classifier_*` patch keys.
 */
export default function CrawlClassifierSettings({ settings, onChange }) {
  const classifier = settings.crawl_classifier ?? null
  const available = Array.isArray(classifier?.available_providers) ? classifier.available_providers : []
  const selectedProvider = settings.crawl_classifier_provider ?? ''
  const envProvider = classifier?.env_provider || null
  const offLabel = envProvider
    ? `Default (env: ${classifierProviderLabel(envProvider)})`
    : 'Off'

  const providerOptions = available.map(kind => ({
    kind,
    label: classifierProviderLabel(kind),
    unavailable: false,
  }))
  if (selectedProvider && !available.includes(selectedProvider)) {
    providerOptions.push({
      kind: selectedProvider,
      label: classifierProviderLabel(selectedProvider),
      unavailable: true,
    })
  }

  const effectiveProvider = selectedProvider || classifier?.provider || ''
  const fallbackModel = effectiveProvider ? classifier?.fallback_models?.[effectiveProvider] : null
  const modelPlaceholder = fallbackModel ? `${fallbackModel} (default)` : 'Provider default'
  const maxTokensPlaceholder = classifier?.max_tokens_source === 'env' && classifier?.max_tokens
    ? `${classifier.max_tokens} (env)`
    : '2048 (default)'
  const timeoutPlaceholder = classifier?.timeout_source === 'env' && classifier?.timeout_secs
    ? `${classifier.timeout_secs} (env)`
    : '30 (default)'
  const summary = describeClassifierSummary(classifier)

  return (
    <div className="form-field" style={{ marginTop: 16 }}>
      <label className="form-label" htmlFor="crawl-classifier-provider">Link suggestions (AI)</label>
      <select
        id="crawl-classifier-provider"
        className="field-input"
        value={selectedProvider}
        onChange={e => onChange({ crawl_classifier_provider: e.target.value })}
      >
        <option value="">{offLabel}</option>
        {providerOptions.map(({ kind, label, unavailable }) => (
          <option key={kind} value={kind}>
            {unavailable ? `${label} (not currently available)` : label}
          </option>
        ))}
      </select>
      <p className="form-hint" data-classifier-status={summary.active ? 'active' : 'inactive'}>
        {summary.text}
      </p>
      {available.length === 0 && (
        <p className="form-hint">No AI providers are configured on this server.</p>
      )}

      <div className="form-field">
        <label className="form-label" htmlFor="crawl-classifier-model" style={{ fontSize: 12 }}>Model override</label>
        <input
          id="crawl-classifier-model"
          className="field-input"
          type="text"
          maxLength={100}
          value={settings.crawl_classifier_model ?? ''}
          placeholder={modelPlaceholder}
          onChange={e => onChange({ crawl_classifier_model: e.target.value })}
        />
      </div>

      <div className="form-field">
        <label className="form-label" htmlFor="crawl-classifier-max-tokens" style={{ fontSize: 12 }}>Max tokens</label>
        <input
          id="crawl-classifier-max-tokens"
          className="field-input"
          type="number"
          min={64}
          max={32768}
          step="1"
          value={settings.crawl_classifier_max_tokens ?? ''}
          placeholder={maxTokensPlaceholder}
          onChange={e => onChange({ crawl_classifier_max_tokens: e.target.value })}
        />
        <p className="form-hint">Anthropic and CLI providers (64–32768). Leave blank for default.</p>
      </div>

      <div className="form-field">
        <label className="form-label" htmlFor="crawl-classifier-timeout-secs" style={{ fontSize: 12 }}>Timeout (seconds)</label>
        <input
          id="crawl-classifier-timeout-secs"
          className="field-input"
          type="number"
          min={1}
          max={600}
          step="1"
          value={settings.crawl_classifier_timeout_secs ?? ''}
          placeholder={timeoutPlaceholder}
          onChange={e => onChange({ crawl_classifier_timeout_secs: e.target.value })}
        />
      </div>

      <p className="form-hint">{CLASSIFIER_DISCLOSURE}</p>
    </div>
  )
}
