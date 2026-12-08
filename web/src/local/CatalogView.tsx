// 右の列「ライブラリ」（サーバの目録の写し）。検索・更新・アルバムの一覧と曲目。
// 取得は「ライブラリを更新」を押したときだけ（自動では取らない）。画面の文言では「目録」と言わない

import { memo, useCallback, useDeferredValue, useEffect, useMemo, useState } from 'react'
import { ApiError } from '../api/client'
import { AlbumDetail } from './AlbumDetail'
import {
  accessLogin,
  artworkUrl,
  getCatalog,
  refreshCatalog,
  type CatalogAlbum,
  type LocalCatalog,
  type RefreshResult,
} from './api'
import { filterCatalog } from './lib/filterCatalog'

/** UNIX 秒 → 「2026/12/08 01:20」（Mac の時刻帯） */
function formatFetchedAt(sec: number): string {
  const d = new Date(sec * 1000)
  const p = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}/${p(d.getMonth() + 1)}/${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`
}

function refreshMessage(r: RefreshResult): string {
  const base = r.changed ? `更新しました（${r.albums.toLocaleString('ja-JP')} 枚）` : 'サーバのライブラリに変わりはありません'
  const thumbs = [
    r.thumbs_fetched > 0 ? `画像 ${r.thumbs_fetched} 件を取得` : null,
    r.thumbs_failed > 0 ? `画像 ${r.thumbs_failed} 件は取れませんでした（次の更新で取り直します）` : null,
  ].filter((v): v is string => v != null)
  return thumbs.length > 0 ? `${base}。${thumbs.join('、')}` : base
}

function errorMessage(e: unknown): string {
  if (e instanceof ApiError) {
    switch (e.code) {
      case 'busy':
        return '別の操作が進行中です。終わってからもう一度押してください'
      case 'not_paired':
        return 'spindle とペアされていません。ターミナルで spindle-agent pair を実行してください'
      case 'server':
        return `サーバに繋がりませんでした: ${e.message}`
      case 'session':
        return 'この画面の接続が切れました。spindle-agent ui を起動し直してください'
      default:
        return e.message
    }
  }
  return e instanceof Error ? e.message : String(e)
}

type Message = { kind: 'info' | 'error'; text: string } | null

interface Props {
  hidden: boolean
  onClose: () => void
}

export function CatalogView({ hidden, onClose }: Props) {
  const [catalog, setCatalog] = useState<LocalCatalog | null>(null)
  const [query, setQuery] = useState('')
  const deferredQuery = useDeferredValue(query)
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState<Message>(null)
  /** 409 access_login のときの小窓。message はサーバ（エージェント）からの説明 */
  const [login, setLogin] = useState<{ pending: boolean; error: string | null } | null>(null)
  const [openId, setOpenId] = useState<number | null>(null)

  // 手元に保存済みの写しを読むだけ（サーバへは問い合わせない）
  useEffect(() => {
    const ac = new AbortController()
    getCatalog(ac.signal)
      .then(setCatalog)
      .catch((e: unknown) => {
        if (!ac.signal.aborted) setMessage({ kind: 'error', text: errorMessage(e) })
      })
    return () => ac.abort()
  }, [])

  const refresh = useCallback(async () => {
    setBusy(true)
    setMessage({ kind: 'info', text: 'サーバから取得しています…' })
    try {
      const r = await refreshCatalog()
      setCatalog(await getCatalog())
      setMessage({ kind: 'info', text: refreshMessage(r) })
    } catch (e) {
      if (e instanceof ApiError && e.code === 'access_login') {
        setMessage(null)
        setLogin({ pending: false, error: null })
      } else {
        setMessage({ kind: 'error', text: errorMessage(e) })
      }
    } finally {
      setBusy(false)
    }
  }, [])

  const doLogin = useCallback(async () => {
    setLogin({ pending: true, error: null })
    try {
      await accessLogin()
    } catch (e) {
      setLogin({ pending: false, error: errorMessage(e) })
      return
    }
    // ログインが済んだら更新をやり直す
    setLogin(null)
    await refresh()
  }, [refresh])

  const albums = useMemo(() => catalog?.albums ?? [], [catalog])
  const shown = useMemo(() => filterCatalog(albums, deferredQuery), [albums, deferredQuery])
  const toggle = useCallback((id: number) => setOpenId((cur) => (cur === id ? null : id)), [])

  const fetchedAt = catalog?.fetched_at ?? null
  return (
    <section className="library" hidden={hidden} aria-label="ライブラリ">
      <div className="head">
        <h2 className="title">
          ライブラリ
          <span className="sub">
            {fetchedAt != null ? `サーバの写し（${formatFetchedAt(fetchedAt)} 時点）` : 'まだ取得していません'}
          </span>
          <button type="button" className="close" onClick={onClose} title="ライブラリを畳む" aria-label="ライブラリを畳む">
            ✕
          </button>
        </h2>
        <input
          type="search"
          className="search"
          placeholder="アーティスト・アルバム・曲名・品番・JAN"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          aria-label="ライブラリを検索"
        />
        <div className="actions">
          <button type="button" onClick={() => void refresh()} disabled={busy || login?.pending === true}>
            {busy ? '更新しています…' : 'ライブラリを更新'}
          </button>
          <span>
            {catalog == null
              ? ''
              : deferredQuery.trim() === ''
                ? `${albums.length.toLocaleString('ja-JP')} 枚`
                : `${shown.length.toLocaleString('ja-JP')} / ${albums.length.toLocaleString('ja-JP')} 枚`}
          </span>
        </div>
        {message && <div className={message.kind === 'error' ? 'message error' : 'message'}>{message.text}</div>}
      </div>
      <div className="list">
        {catalog != null && fetchedAt == null && (
          <div className="empty">「ライブラリを更新」を押すと、サーバのライブラリの写しを取得します</div>
        )}
        {fetchedAt != null && shown.length === 0 && <div className="empty">当てはまるアルバムはありません</div>}
        {shown.map((a) => (
          <AlbumRow key={a.id} album={a} open={openId === a.id} onToggle={toggle} />
        ))}
      </div>
      {login && (
        <div className="backdrop" role="dialog" aria-modal="true" aria-labelledby="login-title">
          <div className="dialog">
            <h2 id="login-title">Cloudflare へのログインが必要です</h2>
            <p>
              {login.pending
                ? 'ブラウザで Cloudflare のログイン画面を開きました。ログインが済むと自動でライブラリを更新します'
                : '家の外からサーバへ繋ぐには Cloudflare Access のログインが要ります。ボタンを押すとブラウザでログイン画面が開きます'}
            </p>
            {login.error && <p className="message error">{login.error}</p>}
            <div className="buttons">
              <button type="button" onClick={() => setLogin(null)} disabled={login.pending}>
                やめる
              </button>
              <button type="button" className="primary" onClick={() => void doLogin()} disabled={login.pending}>
                {login.pending ? 'ログインを待っています…' : 'Cloudflare にログイン'}
              </button>
            </div>
          </div>
        </div>
      )}
    </section>
  )
}

const AlbumRow = memo(function AlbumRow({
  album,
  open,
  onToggle,
}: {
  album: CatalogAlbum
  open: boolean
  onToggle: (id: number) => void
}) {
  const [artFailed, setArtFailed] = useState(false)
  const year = album.date ? album.date.slice(0, 4) : null
  const meta = [year, album.catalog_numbers[0] ?? null].filter((v): v is string => !!v).join(' · ')
  return (
    <div className={open ? 'album open' : 'album'}>
      <button type="button" className="row" onClick={() => onToggle(album.id)} aria-expanded={open}>
        {album.artwork && !artFailed ? (
          <img className="art" src={artworkUrl(album.artwork)} alt="" loading="lazy" onError={() => setArtFailed(true)} />
        ) : (
          <div className="art" />
        )}
        <div className="text">
          <div className="name">{album.album || '（アルバム名なし）'}</div>
          <div className="name meta">{album.albumartist || '（アーティストなし）'}</div>
          {meta && <div className="meta">{meta}</div>}
        </div>
      </button>
      {open && <AlbumDetail album={album} />}
    </div>
  )
})
