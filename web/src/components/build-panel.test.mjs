import assert from 'node:assert/strict'
import { test } from 'node:test'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { createServer } from 'vite'

test('build panel renders real progress, sanitized errors and localized events as plain text', async () => {
  const server = await createServer({ server: { middlewareMode: true }, appType: 'custom' })
  try {
    const { BuildPanel } = await server.ssrLoadModule('/src/components/BuildPanel.tsx')
    const props = { build: { build_id: '<img src=x>', state: 'building', stage: 'installing_browser', elapsed_seconds: 18, started_at_unix: 5, updated_at_unix: 23 }, logs: { truncated: true, events: [{ offset: 1, at_unix: 7, step: 4, message: 'downloading_browser' }, { offset: 2, at_unix: 8, step: null, message: '<script>bad()</script>' }] } }
    for (const [locale, text] of [['ru', 'Скачивание Chromium'], ['en', 'Downloading Chromium']]) {
      const html = renderToStaticMarkup(createElement(BuildPanel, { ...props, locale }))
      assert.ok(html.includes(text))
      assert.ok(html.includes('&lt;img src=x&gt;'))
      assert.ok(!html.includes('<script>') && !html.includes('bad()'))
      assert.match(html, /<progress(?![^>]*value=)/)
    }
    const failed = renderToStaticMarkup(createElement(BuildPanel, { ...props, locale: 'ru', build: { ...props.build, state: 'failed', error_code: 'disk_full' } }))
    assert.ok(failed.includes('Недостаточно места на диске'))
    assert.ok(!failed.includes('<progress'))
  } finally { await server.close() }
})
