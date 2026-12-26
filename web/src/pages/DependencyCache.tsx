import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { Button, Card, Alert } from '../components/ui.tsx'
import { useI18n } from '../i18n/provider.tsx'

interface RecordRow {id:string;name:string;version:string;ecosystem:string;source:string;platform:string;bytes:number;created_at:number;last_used:number;hits:number}
interface Stats {bytes:number;limit_bytes:number;entries:number;hits:number;misses:number;saved_bytes:number;by_ecosystem:{ecosystem:string;entries:number}[]}
interface Preview {confirmation:string;entries:number;bytes:number}
export function DependencyCachePage({active,admin,userId}:{active:boolean;admin:boolean;userId:string}) {
  const {locale}=useI18n()
  const ru=locale==='ru'
  const t=(r:string,e:string)=>ru?r:e
  const [stats,setStats]=useState<Stats|null>(null)
  const [rows,setRows]=useState<RecordRow[]>([])
  const [total,setTotal]=useState(0)
  const [q,setQ]=useState('')
  const [ecosystem,setEcosystem]=useState('')
  const [sort,setSort]=useState('recent')
  const [page,setPage]=useState(0)
  const [tick,setTick]=useState(0)
  const [error,setError]=useState('')
  const [loading,setLoading]=useState(false)
  const [busy,setBusy]=useState(false)
  const [preview,setPreview]=useState<{filter:object;data:Preview;scope:string;label:string}|null>(null)
  const [result,setResult]=useState('')
  const scope=JSON.stringify({active,admin,userId,q,ecosystem,sort,page,tick,locale})
  const requestId=useRef(0)
  const currentScope=useRef(scope)
  const operation=useRef<AbortController|null>(null)
  const invalidate=()=>{
    requestId.current++
    operation.current?.abort()
    operation.current=null
    setPreview(null);setBusy(false)
  }
  useLayoutEffect(()=>{
    currentScope.current=scope
    invalidate()
    return ()=>{
      requestId.current++
      operation.current?.abort()
      operation.current=null
    }
  },[scope])
  const shown=active&&admin&&preview?.scope===scope?preview:null
  const size=(n:number)=>`${(n/1048576).toFixed(2)} MiB`
  useEffect(()=>{
    if(!active)return
    const ctrl=new AbortController()
    setLoading(true);setError('');setPreview(null)
    const params=new URLSearchParams({q,sort,offset:String(page*50),limit:'50'})
    if(ecosystem)params.set('ecosystem',ecosystem)
    const get=async(url:string)=>{const r=await fetch(url,{signal:ctrl.signal,credentials:'same-origin',cache:'no-store'});if(!r.ok)throw new Error(String(r.status));return r.json()}
    Promise.all([get('/api/v1/dependency-cache'),get('/api/v1/dependency-cache/packages?'+params)])
      .then(([s,p])=>{if(!ctrl.signal.aborted){setStats(s);setRows(p.items);setTotal(p.total)}})
      .catch(()=>{if(!ctrl.signal.aborted)setError(t('Не удалось получить кеш','Unable to load cache'))})
      .finally(()=>{if(!ctrl.signal.aborted)setLoading(false)})
    return ()=>ctrl.abort()
  },[active,q,ecosystem,sort,page,tick,ru])
  const clean=async(filter:object,label:string,confirmation?:string)=>{
    if(!active||!admin||currentScope.current!==scope)return
    if(confirmation&&(!shown||shown.data.confirmation!==confirmation||shown.filter!==filter))return
    const id=++requestId.current
    operation.current?.abort()
    const controller=new AbortController()
    operation.current=controller
    const current=()=>requestId.current===id&&currentScope.current===scope&&!controller.signal.aborted
    setBusy(true);setError('');setResult('')
    try {
      const r=await fetch('/api/v1/dependency-cache/cleanup',{method:'POST',signal:controller.signal,credentials:'same-origin',headers:{'Content-Type':'application/json','x-workspace-csrf':decodeURIComponent(document.cookie.split('; ').find(x=>x.startsWith('__Host-workspace-csrf='))?.split('=').slice(1).join('=')||'')},body:JSON.stringify({filter,confirmation})})
      const d=await r.json();if(!r.ok)throw new Error(d.message||String(r.status))
      if(!current())return
      if(confirmation){setPreview(null);setResult(t('Освобождено: ','Released: ')+size(d.released_bytes)+t('; пропуски: ','; skips: ')+String(d.failed_blobs));setTick(n=>n+1)}
      else setPreview({filter,data:d,scope,label})
    }catch{if(current()){setPreview(null);setError(t('Операция отклонена. Обновите список и повторите предпросмотр.','Operation rejected. Refresh and preview again.'))}}
    finally{if(current()){operation.current=null;setBusy(false)}}
  }
  return <section className="page-stack">
    <header className="page-header"><div>
    <h1>{t('Кеш зависимостей','Dependency cache')}</h1>
    <p>{t('Только публичные проверенные архивы. Это не список установленных пакетов Workspace.','Public verified artifacts only. This is not a workspace installation inventory.')}</p></div></header>
    {stats&&<Card><p>{size(stats.bytes)} / {size(stats.limit_bytes)} · {stats.entries} {t('записей','entries')} · {stats.hits} {t('попаданий','hits')} / {stats.misses} {t('загрузок','downloads')} · {t('Экономия','Saved')} {size(stats.saved_bytes)} · {stats.by_ecosystem.map(e=>e.ecosystem+': '+e.entries).join(' · ')}</p></Card>}
    <Card><div style={{display:'flex',gap:8,flexWrap:'wrap',alignItems:'flex-end'}}>
      <label className="ui-field">{t('Поиск','Search')} <input className="ui-input" value={q} maxLength={100} onChange={e=>{invalidate();setQ(e.target.value);setPage(0)}} /></label>
      <label className="ui-field">{t('Экосистема','Ecosystem')} <select className="ui-select" value={ecosystem} onChange={e=>{invalidate();setEcosystem(e.target.value);setPage(0)}}><option value="">{t('Все','All')}</option>{['npm','cargo','pip'].map(e=><option key={e}>{e}</option>)}</select></label>
      <label className="ui-field">{t('Сортировка','Sort')} <select className="ui-select" value={sort} onChange={e=>{invalidate();setSort(e.target.value);setPage(0)}}><option value="recent">{t('Последний доступ','Last used')}</option><option value="size">{t('Размер','Size')}</option></select></label>
      <Button disabled={loading} onClick={()=>{invalidate();setTick(n=>n+1)}}>{t('Обновить','Refresh')}</Button>
      {admin&&<><Button disabled={busy} onClick={()=>void clean({ecosystem:ecosystem||undefined,q},`${t("Экосистема","Ecosystem")}: ${ecosystem||t("все","all")}; ${t("Поиск","Search")}: ${q||t("без фильтра","no filter")}`)}>{t('Предпросмотр очистки по фильтру','Preview filtered cleanup')}</Button><Button disabled={busy} onClick={()=>void clean({stale:true},t("Только просроченные записи","Expired records only"))}>{t('Предпросмотр устаревших','Preview expired')}</Button></>}
    </div></Card>
    {error&&<p role="alert">{error}</p>}
    {result&&<p role="status">{result}</p>}
    {shown&&<Alert tone="warning"><p><strong>{shown.label}</strong></p><p>{shown.data.entries} {t('записей; ожидается освобождение','entries; estimated freed')} {size(shown.data.bytes)}. {t('Исходники и установленные зависимости не удаляются.','Workspace sources and installations are not removed.')}</p><Button variant="danger" disabled={busy} onClick={()=>void clean(shown.filter,shown.label,shown.data.confirmation)}>{t('Подтвердить очистку','Confirm cleanup')}</Button> <Button disabled={busy} onClick={invalidate}>{t('Отмена','Cancel')}</Button></Alert>}
    {loading&&<p role="status">{t('Загрузка…','Loading…')}</p>}
    {!loading&&!rows.length&&<p>{t('Записей нет','No records')}</p>}
    <Card><div style={{overflowX:'auto',maxWidth:'100%'}}><table className="ui-table"><thead><tr>{[t('Пакет','Package'),t('Версия','Version'),t('Источник','Source'),t('Совместимость','Compatibility'),t('Размер','Size'),t('Загружен','Downloaded'),t('Использован','Last used'),t('Проверка','Verified'),t('Действия','Actions')].map(h=><th key={h}>{h}</th>)}</tr></thead><tbody>
    {rows.map(r=><tr key={r.id}><td>{r.ecosystem} · {r.name}</td><td>{r.version}</td><td>{r.source}</td><td>{r.platform}</td><td>{size(r.bytes)}</td><td>{new Date(r.created_at*1000).toLocaleString(locale)}</td><td>{new Date(r.last_used*1000).toLocaleString(locale)}</td><td>{t('При последнем импорте','Last import')} · {r.hits}</td><td>{admin&&<Button disabled={busy} onClick={()=>void clean({id:r.id},`${r.ecosystem}: ${r.name}@${r.version} · ${r.platform}`)}>{t('Очистить…','Clean…')}</Button>}</td></tr>)}
    </tbody></table></div></Card>
    <div style={{display:'flex',gap:12,alignItems:'center',flexWrap:'wrap'}}><Button compact disabled={page===0||loading} onClick={()=>{invalidate();setPage(n=>n-1)}}>{t('Назад','Back')}</Button> {page*50+rows.length} / {total} <Button compact disabled={(page+1)*50>=total||loading} onClick={()=>{invalidate();setPage(n=>n+1)}}>{t('Далее','Next')}</Button></div>
  </section>
}
