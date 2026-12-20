import { afterEach, describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import CrawlClassifierSettings, {
  CLASSIFIER_DISCLOSURE,
  buildCrawlSettingsPayload,
  crawlSettingsFromResponse,
} from './CrawlClassifierSettings.jsx'

// api.js installs its 401 interceptor on window at load; SettingsView imports api.js.
const originalWindow = globalThis.window
const originalFetch = globalThis.fetch
globalThis.window = { fetch: globalThis.fetch }
const { saveCrawlDefaults } = await import('./SettingsView.jsx')
globalThis.window = originalWindow

afterEach(() => {
  globalThis.fetch = originalFetch
})

function instanceResponse(overrides = {}) {
  return {
    crawl_max_depth: 3,
    crawl_max_pages: 100,
    crawl_respect_robots: true,
    crawl_include_files: true,
    crawl_max_file_mib: 0,
    crawl_classifier_provider: null,
    crawl_classifier_model: null,
    crawl_classifier_max_tokens: null,
    crawl_classifier_timeout_secs: null,
    crawl_classifier: {
      provider: null,
      provider_source: null,
      env_provider: null,
      model: null,
      model_source: null,
      fallback_models: {
        anthropic_http: 'claude-haiku-4-5',
        openai_compatible: 'gpt-4o-mini',
        claude_cli: 'haiku',
        codex_cli: 'o4-mini',
      },
      max_tokens: null,
      max_tokens_source: null,
      timeout_secs: 30,
      timeout_source: 'default',
      available_providers: ['anthropic_http', 'openai_compatible'],
      active: false,
    },
    ...overrides,
  }
}

const render = response => renderToStaticMarkup(
  <CrawlClassifierSettings
    settings={crawlSettingsFromResponse(response)}
    onChange={() => {}}
  />,
)

describe('CrawlClassifierSettings', () => {
  test('renders Off state, available providers, inputs and privacy disclosure', () => {
    const html = render(instanceResponse())
    expect(html).toContain('Link suggestions (AI)')
    expect(html).toMatch(/<option value="" selected="">Off<\/option>/)
    expect(html).toContain('<option value="anthropic_http">Anthropic API</option>')
    expect(html).toContain('<option value="openai_compatible">OpenAI-compatible API</option>')
    expect(html).not.toContain('claude_cli')
    expect(html).toContain('Inactive (off). Local boilerplate heuristics still run.')
    expect(html).toContain('id="crawl-classifier-model"')
    expect(html).toContain('id="crawl-classifier-max-tokens"')
    expect(html).toContain('id="crawl-classifier-timeout-secs"')
    expect(html).toContain(CLASSIFIER_DISCLOSURE)
    expect(html).toContain('Sends waiting link URLs and nearby text to the selected provider when enabled on a crawl.')
  })

  test('renders active instance configuration and effective summary', () => {
    const html = render(instanceResponse({
      crawl_classifier_provider: 'openai_compatible',
      crawl_classifier_model: 'gpt-4.1-mini',
      crawl_classifier_max_tokens: 512,
      crawl_classifier_timeout_secs: 45,
      crawl_classifier: {
        provider: 'openai_compatible',
        provider_source: 'instance',
        env_provider: null,
        model: 'gpt-4.1-mini',
        model_source: 'instance',
        fallback_models: { openai_compatible: 'gpt-4o-mini' },
        max_tokens: 512,
        max_tokens_source: 'instance',
        timeout_secs: 45,
        timeout_source: 'instance',
        available_providers: ['anthropic_http', 'openai_compatible'],
        active: true,
      },
    }))
    expect(html).toMatch(/<option value="openai_compatible" selected="">OpenAI-compatible API<\/option>/)
    expect(html).toContain('value="gpt-4.1-mini"')
    expect(html).toContain('value="512"')
    expect(html).toContain('value="45"')
    expect(html).toContain(
      'Active: Provider: OpenAI-compatible API (instance) · model gpt-4.1-mini (instance) · 45s timeout (instance) · 512 max tokens',
    )
  })

  test('shows env fallback option and env placeholders when instance overrides are unset', () => {
    const html = render(instanceResponse({
      crawl_classifier: {
        provider: 'anthropic_http',
        provider_source: 'env',
        env_provider: 'anthropic_http',
        model: 'claude-haiku-4-5',
        model_source: 'title_model',
        fallback_models: { anthropic_http: 'claude-haiku-4-5' },
        max_tokens: 1024,
        max_tokens_source: 'env',
        timeout_secs: 60,
        timeout_source: 'env',
        available_providers: ['anthropic_http'],
        active: true,
      },
    }))
    expect(html).toMatch(/<option value="" selected="">Default \(env: Anthropic API\)<\/option>/)
    expect(html).toContain('placeholder="claude-haiku-4-5 (default)"')
    expect(html).toContain('placeholder="1024 (env)"')
    expect(html).toContain('placeholder="60 (env)"')
    expect(html).toContain(
      'Active: Provider: Anthropic API (env) · model claude-haiku-4-5 (title model) · 60s timeout (env) · 1024 max tokens (env)',
    )
  })

  test('keeps unavailable saved provider selectable and notes when no providers are configured', () => {
    const html = render(instanceResponse({
      crawl_classifier_provider: 'claude_cli',
      crawl_classifier: {
        provider: 'claude_cli',
        provider_source: 'instance',
        env_provider: null,
        model: null,
        model_source: null,
        fallback_models: {},
        max_tokens: null,
        max_tokens_source: null,
        timeout_secs: 30,
        timeout_source: 'default',
        available_providers: [],
        active: false,
      },
    }))
    expect(html).toMatch(/<option value="claude_cli" selected="">Claude CLI \(not currently available\)<\/option>/)
    expect(html).toContain('Inactive: Claude CLI (instance) is not currently usable.')
    expect(html).toContain('No AI providers are configured on this server.')
  })

  test('builds save payload for setting and clearing classifier fields', () => {
    const base = crawlSettingsFromResponse(instanceResponse())
    const configured = buildCrawlSettingsPayload({
      ...base,
      crawl_classifier_provider: 'anthropic_http',
      crawl_classifier_model: ' claude-haiku-4-5 ',
      crawl_classifier_max_tokens: '1024',
      crawl_classifier_timeout_secs: '45',
    })
    expect(configured).toEqual({
      crawl_max_depth: 3,
      crawl_max_pages: 100,
      crawl_respect_robots: true,
      crawl_include_files: true,
      crawl_max_file_mib: 0,
      crawl_classifier_provider: 'anthropic_http',
      crawl_classifier_model: 'claude-haiku-4-5',
      crawl_classifier_max_tokens: 1024,
      crawl_classifier_timeout_secs: 45,
    })

    const cleared = buildCrawlSettingsPayload({
      ...base,
      crawl_classifier_provider: '',
      crawl_classifier_model: '  ',
      crawl_classifier_max_tokens: '',
      crawl_classifier_timeout_secs: '',
    })
    expect(cleared).toEqual({
      crawl_max_depth: 3,
      crawl_max_pages: 100,
      crawl_respect_robots: true,
      crawl_include_files: true,
      crawl_max_file_mib: 0,
      crawl_classifier_provider: '',
      crawl_classifier_model: '',
      crawl_classifier_max_tokens: 0,
      crawl_classifier_timeout_secs: 0,
    })
  })

  test('saveCrawlDefaults sends PATCH /api/admin/instance-settings and refreshes effective status', async () => {
    const requests = []
    const updatedServerState = instanceResponse({
      crawl_classifier_provider: 'openai_compatible',
      crawl_classifier_model: 'gpt-4o-mini',
      crawl_classifier_max_tokens: 512,
      crawl_classifier_timeout_secs: 45,
      crawl_classifier: {
        provider: 'openai_compatible',
        provider_source: 'instance',
        env_provider: null,
        model: 'gpt-4o-mini',
        model_source: 'instance',
        fallback_models: { openai_compatible: 'gpt-4o-mini' },
        max_tokens: 512,
        max_tokens_source: 'instance',
        timeout_secs: 45,
        timeout_source: 'instance',
        available_providers: ['openai_compatible'],
        active: true,
      },
    })
    globalThis.fetch = async (url, options = {}) => {
      requests.push({
        url,
        method: options.method ?? 'GET',
        body: options.body ? JSON.parse(options.body) : null,
      })
      if (options.method === 'PATCH') {
        return new Response(null, { status: 204 })
      }
      return new Response(JSON.stringify(updatedServerState), { status: 200 })
    }

    const formState = {
      ...crawlSettingsFromResponse(instanceResponse()),
      crawl_classifier_provider: 'openai_compatible',
      crawl_classifier_model: ' gpt-4o-mini ',
      crawl_classifier_max_tokens: '512',
      crawl_classifier_timeout_secs: '45',
    }
    const refreshed = await saveCrawlDefaults(formState)
    expect(requests).toEqual([
      {
        url: '/api/admin/instance-settings',
        method: 'PATCH',
        body: {
          crawl_max_depth: 3,
          crawl_max_pages: 100,
          crawl_respect_robots: true,
          crawl_include_files: true,
          crawl_max_file_mib: 0,
          crawl_classifier_provider: 'openai_compatible',
          crawl_classifier_model: 'gpt-4o-mini',
          crawl_classifier_max_tokens: 512,
          crawl_classifier_timeout_secs: 45,
        },
      },
      {
        url: '/api/admin/instance-settings',
        method: 'GET',
        body: null,
      },
    ])
    expect(refreshed.crawl_classifier.active).toBe(true)
    expect(refreshed.crawl_classifier_model).toBe('gpt-4o-mini')
  })
})
