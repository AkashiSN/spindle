// Mac のローカル画面（spindle-agent ui）。3 列の画面構成:
// 左「取り込んだ盤」・真ん中（選んだ盤）・右「ライブラリ」（畳める）。上の帯は琥珀色で、サーバの画面と見分ける。
// この段階で中身があるのは右の列だけ（左と真ん中は CD 取り込みの段で入れる）

import { useCallback, useEffect, useState } from 'react'
import { onUnauthorized } from '../api/client'
import { loadJson, saveJson } from '../lib/storage'
import { CatalogView } from './CatalogView'
import { getStatus, type LocalStatus } from './api'

const LIBRARY_OPEN_KEY = 'agent:library-open'

function isBool(v: unknown): v is boolean {
  return typeof v === 'boolean'
}

function serverHost(url: string | null): string | null {
  if (!url) return null
  try {
    return new URL(url).host
  } catch {
    return url
  }
}

export function App() {
  // 起動時は開いた状態。開閉は覚える
  const [libraryOpen, setLibraryOpen] = useState(() => loadJson(LIBRARY_OPEN_KEY, true, isBool))
  const [status, setStatus] = useState<LocalStatus | null>(null)
  const [sessionLost, setSessionLost] = useState(false)

  useEffect(() => onUnauthorized(() => setSessionLost(true)), [])

  useEffect(() => {
    const ac = new AbortController()
    getStatus(ac.signal)
      .then(setStatus)
      .catch(() => {
        // 帯の接続先表示が出ないだけ。401 は onUnauthorized で知らせる
      })
    return () => ac.abort()
  }, [])

  const setOpen = useCallback((open: boolean) => {
    setLibraryOpen(open)
    saveJson(LIBRARY_OPEN_KEY, open)
  }, [])

  const host = serverHost(status?.server_url ?? null)
  return (
    <div className="app">
      <header className="band">
        Mac（ローカル）
        <span className="pill">サーバではありません</span>
        <span className="spacer" />
        {status &&
          (host ? (
            <span className="pill" title={status.device_name ? `サーバに登録した端末名: ${status.device_name}` : undefined}>
              接続先のサーバ: {host}
            </span>
          ) : (
            <span className="pill">spindle と pair していません</span>
          ))}
      </header>
      {sessionLost && (
        <div className="session-lost" role="alert">
          この画面の接続が切れました（spindle-agent ui が止まったか、起動し直されたためです）。ターミナルで spindle-agent ui
          を起動し直してください
        </div>
      )}
      <div className="cols">
        <aside className="discs" aria-label="取り込んだ盤">
          <div className="hdr">取り込んだ盤</div>
          <div className="empty">まだ取り込んだ盤はありません</div>
        </aside>
        <main className="center">
          <div className="empty">まだ取り込んだ盤はありません</div>
        </main>
        <CatalogView
          hidden={!libraryOpen}
          onClose={() => setOpen(false)}
          cloudflared={status?.tools.cloudflared ?? null}
        />
        {!libraryOpen && (
          <button type="button" className="rail" onClick={() => setOpen(true)} title="ライブラリを開く">
            <span aria-hidden="true">🔍</span>
            <span className="v">ライブラリ</span>
          </button>
        )}
      </div>
    </div>
  )
}
