import type { WorkspaceDetail } from '../api.ts'
import { createFormatters, dictionaries, translate, en, type Locale, type MessageKey } from '../i18n/index.ts'

export function BuildPanel({ build, logs, locale }: {
  build: NonNullable<WorkspaceDetail['build']>
  logs: WorkspaceDetail['build_logs']
  locale: Locale
}) {
  const format = createFormatters(locale)
  const t = (key: MessageKey) => translate(dictionaries[locale], key)
  const buildLabel = (code: string) => {
    const key = `build.${code}`
    return Object.hasOwn(en, key) ? t(key as MessageKey) : t('build.unknown')
  }
  return (
    <section className="stack" aria-label={t('build.title')}>
      <strong>{t('build.title')}: {buildLabel(build.state)}</strong>
      <span>{buildLabel(build.state === 'failed' && build.error_code ? build.error_code : build.stage)}</span>
      {!['failed', 'ready'].includes(build.state) && <progress aria-label={t('build.title')} />}
      <small>{t('common.created')}: {format.dateTime(build.started_at_unix)} · {t('build.elapsed')}: {format.duration(build.elapsed_seconds)} · {t('build.updated')}: {format.dateTime(build.updated_at_unix)}</small>
      <code className="break">{build.build_id}</code>
      {Boolean(logs?.events.length) && <details open>
        <summary>{t('build.logs')}</summary>
        <ul>{logs?.events.map(event => <li key={event.offset}>
          {format.dateTime(event.at_unix)} {event.step !== null && <code>#{event.step} </code>}{buildLabel(event.message)}
        </li>)}</ul>
        {logs?.truncated && <small>{t('build.truncated')}</small>}
      </details>}
    </section>
  )
}
