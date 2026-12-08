// 右の列「ライブラリ」（サーバの目録の写し）。検索・更新・アルバムの一覧と曲目。
// 取得は「ライブラリを更新」を押したときだけ（自動では取らない）。画面の文言では「目録」と言わない

import { memo, useCallback, useDeferredValue, useEffect, useMemo, useRef, useState } from 'react'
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
import { isAccessLogin, isToolMissing, showInstallGuide } from './lib/accessLogin'
import type { CopyTarget } from './lib/draft'
import { filterCatalog } from './lib/filterCatalog'

/** UNIX 秒 → 「2026/12/08 01:20」（Mac のタイムゾーン） */
function formatFetchedAt(sec: number): string {
  const d = new Date(sec * 1000)
  const p = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}/${p(d.getMonth() + 1)}/${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`
}

function refreshMessage(r: RefreshResult): string {
  const base = r.changed ? `更新しました（${r.albums.toLocaleString('ja-JP')} 枚）` : 'サーバのライブラリに変わりはありません'
  const thumbs = [
    r.thumbs_fetched > 0 ? `画像 ${r.thumbs_fetched} 件を取得` : null,
    r.thumbs_failed > 0 ? `画像 ${r.thumbs_failed} 件は取得できませんでした（次の更新で取り直します）` : null,
  ].filter((v): v is string => v != null)
  return thumbs.length > 0 ? `${base}。${thumbs.join('、')}` : base
}

function errorMessage(e: unknown): string {
  if (e instanceof ApiError) {
    switch (e.code) {
      case 'busy':
        return '別の操作が進行中です。終わってからもう一度押してください'
      case 'not_paired':
        return 'spindle と pair していません。ターミナルで spindle-agent pair を実行してください'
      case 'server':
        return `サーバにつながりませんでした: ${e.message}`
      case 'session':
        return 'この画面の接続が切れました。spindle-agent ui を起動し直してください'
      default:
        return e.message
    }
  }
  return e instanceof Error ? e.message : String(e)
}

/** ログインの失敗（cloudflared が無い・打ち切り・終了コード。エージェントは 502 server で返す）。サーバとの通信の失敗とは言わない */
function loginErrorMessage(e: unknown): string {
  if (e instanceof ApiError) {
    switch (e.code) {
      case 'busy':
        return 'ログインの途中です。開いたブラウザでログインを済ませてから、もう一度「ライブラリを更新」を押してください'
      case 'not_paired':
      case 'session':
        return errorMessage(e)
      default:
        return `ログインできませんでした: ${e.message}`
    }
  }
  return `ログインできませんでした: ${e instanceof Error ? e.message : String(e)}`
}

type Message = { kind: 'info' | 'error'; text: string } | null

interface Props {
  hidden: boolean
  onClose: () => void
  /** cloudflared が見つかるか（/api/local/status）。分からないうちは null */
  cloudflared: boolean | null
  /** 外から検索語を入れる（下書きの欄の 🔍）。seq が変わるたびに入れ直す */
  search?: { text: string; seq: number }
  /** 「表記を写す」の写し先（下書きの欄）。null なら写すボタンを出さない */
  copyTarget?: CopyTarget | null
  onCopy?: (value: string) => void
  /** 目録を読めた・取り直した（category の選択肢に使う） */
  onCatalog?: (c: LocalCatalog) => void
}

const TARGET_NAMES: Record<CopyTarget['field'], string> = {
  album_artist: 'アルバムアーティスト',
  album: 'アルバム',
  title: 'タイトル',
  artist: 'アーティスト',
}

/** 写し先の説明（「3 曲目のタイトル」など） */
function targetLabel(t: CopyTarget): string {
  return 'index' in t ? `${t.index + 1} 行目の${TARGET_NAMES[t.field]}` : TARGET_NAMES[t.field]
}

export function CatalogView({ hidden, onClose, cloudflared, search, copyTarget = null, onCopy, onCatalog }: Props) {
  const [catalog, setCatalogState] = useState<LocalCatalog | null>(null)
  const [query, setQuery] = useState('')
  // 外から入った検索語（seq が変わったら入れ直す。描画中に直す React の作法）
  const [seenSeq, setSeenSeq] = useState<number | null>(null)
  if (search != null && search.seq !== seenSeq) {
    setSeenSeq(search.seq)
    setQuery(search.text)
  }
  const catalogCb = useRef(onCatalog)
  useEffect(() => {
    catalogCb.current = onCatalog
  })
  const setCatalog = useCallback((c: LocalCatalog) => {
    setCatalogState(c)
    catalogCb.current?.(c)
  }, [])
  const deferredQuery = useDeferredValue(query)
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState<Message>(null)
  /** 409 access_login のときのダイアログ。message はサーバ（エージェント）からの説明 */
  const [login, setLogin] = useState<{ pending: boolean; error: string | null; toolMissing: boolean } | null>(null)
  const [openId, setOpenId] = useState<number | null>(null)
  /** ダイアログを開くたびに進める。待っている間に「やめる」で閉じたら、そのログインの結果は捨てる */
  const loginSeq = useRef(0)

  // 手元に保存済みの写しを読むだけ（サーバへは問い合わせない）
  useEffect(() => {
    const ac = new AbortController()
    getCatalog(ac.signal)
      .then(setCatalog)
      .catch((e: unknown) => {
        if (!ac.signal.aborted) setMessage({ kind: 'error', text: errorMessage(e) })
      })
    return () => ac.abort()
  }, [setCatalog])

  const refresh = useCallback(async () => {
    setBusy(true)
    setMessage({ kind: 'info', text: 'サーバから取得しています…' })
    try {
      const r = await refreshCatalog()
      setCatalog(await getCatalog())
      setMessage({ kind: 'info', text: refreshMessage(r) })
    } catch (e) {
      if (isAccessLogin(e)) {
        setMessage(null)
        loginSeq.current += 1
        setLogin({ pending: false, error: null, toolMissing: isToolMissing(e) })
      } else {
        setMessage({ kind: 'error', text: errorMessage(e) })
      }
    } finally {
      setBusy(false)
    }
  }, [setCatalog])

  const doLogin = useCallback(async () => {
    const seq = loginSeq.current
    setLogin((cur) => ({ pending: true, error: null, toolMissing: cur?.toolMissing ?? false }))
    try {
      await accessLogin()
    } catch (e) {
      if (loginSeq.current === seq) setLogin((cur) => ({ pending: false, error: loginErrorMessage(e), toolMissing: cur?.toolMissing ?? false }))
      return
    }
    if (loginSeq.current !== seq) return
    // ログインが済んだら更新をやり直す
    setLogin(null)
    await refresh()
  }, [refresh])

  // 待っている間でも閉じられる（エージェント側のログインは続き、もう一度押すと busy になる）
  const closeLogin = useCallback(() => {
    loginSeq.current += 1
    setLogin(null)
  }, [])

  const albums = useMemo(() => catalog?.albums ?? [], [catalog])
  const shown = useMemo(() => filterCatalog(albums, deferredQuery), [albums, deferredQuery])
  const toggle = useCallback((id: number) => setOpenId((cur) => (cur === id ? null : id)), [])

  const fetchedAt = catalog?.fetched_at ?? null
  const installGuide = login != null && showInstallGuide(cloudflared, login.toolMissing)
  return (
    <section className="library" hidden={hidden} aria-label="ライブラリ">
      <div className="head">
        <h2 className="title">
          ライブラリ
          <span className="sub">
            {fetchedAt != null ? `サーバのライブラリの写し（${formatFetchedAt(fetchedAt)} 時点）` : 'まだ取得していません'}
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
        {copyTarget != null && onCopy != null && (
          <div className="message copy-note">「表記を写す」で下書きの{targetLabel(copyTarget)}へ写します</div>
        )}
      </div>
      <div className="list">
        {catalog?.unreadable === true && (
          <div className="empty">手元の写しを読めません。「ライブラリを更新」で取り直してください</div>
        )}
        {catalog != null && catalog.unreadable !== true && fetchedAt == null && (
          <div className="empty">「ライブラリを更新」を押すと、サーバのライブラリの写しを取得します</div>
        )}
        {fetchedAt != null && shown.length === 0 && <div className="empty">当てはまるアルバムはありません</div>}
        {shown.map((a) => (
          <AlbumRow
            key={a.id}
            album={a}
            fetchedAt={fetchedAt}
            open={openId === a.id}
            onToggle={toggle}
            copyTarget={onCopy != null ? copyTarget : null}
            onCopy={onCopy}
          />
        ))}
      </div>
      {login && (
        <div className="backdrop" role="dialog" aria-modal="true" aria-labelledby="login-title">
          <div className="dialog">
            <h2 id="login-title">Cloudflare へのログインが必要です</h2>
            {installGuide ? (
              <p>
                LAN 外からサーバへつなぐには Cloudflare Access のログインが必要ですが、この Mac に cloudflared が見つかりません。
                ターミナルで <code>brew install cloudflared</code> を実行してインストールしてから、spindle-agent ui
                を起動し直してください
              </p>
            ) : (
              <p>
                {login.pending
                  ? 'ブラウザで Cloudflare のログイン画面を開きました。ログインが済むと自動でライブラリを更新します'
                  : 'LAN 外からサーバへつなぐには Cloudflare Access のログインが必要です。ボタンを押すとブラウザでログイン画面が開きます'}
              </p>
            )}
            {login.error && <p className="message error">{login.error}</p>}
            <div className="buttons">
              <button type="button" onClick={closeLogin}>
                {installGuide ? '閉じる' : 'やめる'}
              </button>
              {!installGuide && (
                <button type="button" className="primary" onClick={() => void doLogin()} disabled={login.pending}>
                  {login.pending ? 'ログインを待っています…' : 'Cloudflare にログイン'}
                </button>
              )}
            </div>
          </div>
        </div>
      )}
    </section>
  )
}

const AlbumRow = memo(function AlbumRow({
  album,
  fetchedAt,
  open,
  onToggle,
  copyTarget,
  onCopy,
}: {
  album: CatalogAlbum
  fetchedAt: number | null
  open: boolean
  onToggle: (id: number) => void
  copyTarget: CopyTarget | null
  onCopy?: (value: string) => void
}) {
  // 取れなかった画像の印は、画像か写しの取得時刻が変わったら外す（更新で取り直した画像をもう一度読む）
  const artKey = `${album.artwork ?? ''}@${fetchedAt ?? ''}`
  const [failedKey, setFailedKey] = useState<string | null>(null)
  const artFailed = failedKey === artKey
  const year = album.date ? album.date.slice(0, 4) : null
  const meta = [year, album.catalog_numbers[0] ?? null].filter((v): v is string => !!v).join(' · ')
  return (
    <div className={open ? 'album open' : 'album'}>
      <button type="button" className="row" onClick={() => onToggle(album.id)} aria-expanded={open}>
        {album.artwork && !artFailed ? (
          <img className="art" src={artworkUrl(album.artwork)} alt="" loading="lazy" onError={() => setFailedKey(artKey)} />
        ) : (
          <div className="art" />
        )}
        <div className="text">
          <div className="name">{album.album || '（アルバム名なし）'}</div>
          <div className="name meta">{album.albumartist || '（アーティストなし）'}</div>
          {meta && <div className="meta">{meta}</div>}
        </div>
      </button>
      {open && <AlbumDetail album={album} copyTarget={copyTarget} onCopy={onCopy} />}
    </div>
  )
})
