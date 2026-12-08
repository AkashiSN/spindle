// Mac のローカル画面（spindle-agent ui）。3 列の作業台:
// 左「取り込んだ盤」・真ん中（選んだ盤）・右「ライブラリ」（畳める）。上の帯は琥珀色で、サーバの画面と見分ける。
// 帯にはドライブの型番と、取り込み中なら進み具合の要約。帯の下にドライブの様子（取り込めない理由・
// 取り込み済みの盤・外部コマンドの入れ方）を 1 行。CD 取り込みが使えなくてもライブラリはいつも使える

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { onUnauthorized } from '../api/client'
import { loadJson, saveJson } from '../lib/storage'
import { CatalogView } from './CatalogView'
import { DiscPane } from './DiscDetail'
import { DiscList } from './DiscList'
import { eject, getStatus, rerip, type DriveView, type LocalCatalog, type LocalStatus, type ToolView } from './api'
import { discError, ripProgressText } from './lib/discs'
import { categoriesFromCatalog, type CopyTarget } from './lib/draft'
import { useDiscs } from './useDiscs'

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

/** UNIX 秒 → 「2026/12/08 01:20」（Mac のタイムゾーン） */
function formatTime(sec: number): string {
  const d = new Date(sec * 1000)
  const p = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}/${p(d.getMonth() + 1)}/${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`
}

function driveLabel(d: DriveView): string {
  switch (d.state) {
    case 'unknown':
      return 'ドライブを確認しています…'
    case 'no_drive':
      return 'CD ドライブが見つかりません。USB の CD ドライブをつないでください'
    case 'no_disc':
      return '盤が入っていません。盤を入れると読み取りを始めます'
    case 'tray_open':
      return 'トレイが開いています'
    case 'not_ready':
      return 'ドライブの準備中…'
    case 'disc_ok':
      return d.tracks.length > 0 ? `盤が入っています（${d.tracks.length} 曲）` : '盤が入っています'
  }
}

/** 見つからない外部コマンドの案内（brew install … をコードの体裁で） */
function ToolHint({ name, tool }: { name: string; tool: ToolView }) {
  if (tool.found) return null
  return (
    <span className="tool">
      {name} が見つかりません{tool.problem ? `（${tool.problem}）` : ''}。
      {tool.hint != null && (
        <>
          ターミナルで <code>{tool.hint}</code> を実行してから、spindle-agent ui を起動し直してください
        </>
      )}
    </span>
  )
}

export function App() {
  // 起動時は開いた状態。開閉は覚える
  const [libraryOpen, setLibraryOpen] = useState(() => loadJson(LIBRARY_OPEN_KEY, true, isBool))
  const [status, setStatus] = useState<LocalStatus | null>(null)
  const [sessionLost, setSessionLost] = useState(false)
  const [categories, setCategories] = useState<string[]>([])
  const [search, setSearch] = useState<{ text: string; seq: number } | undefined>(undefined)
  const [copyTarget, setCopyTarget] = useState<CopyTarget | null>(null)
  const [bandError, setBandError] = useState<string | null>(null)
  const [driveBusy, setDriveBusy] = useState<string | null>(null)
  const copyRef = useRef<((t: CopyTarget, value: string) => void) | null>(null)

  useEffect(() => onUnauthorized(() => setSessionLost(true)), [])

  const cdUnavailable = status?.cd_unavailable ?? null
  const cdEnabled = status != null && cdUnavailable == null
  const discs = useDiscs(cdEnabled)
  const { seedDrive, now, select, reloadList } = discs
  const [statusError, setStatusError] = useState<string | null>(null)
  /** 読み込みの試行の番号（「もう一度読み込む」と自動の再試行で進める） */
  const [statusTry, setStatusTry] = useState(0)

  useEffect(() => {
    const ac = new AbortController()
    const start = now()
    getStatus(ac.signal)
      .then((s) => {
        setStatus(s)
        setStatusError(null)
        seedDrive(s.drive, start)
      })
      .catch((e: unknown) => {
        // 401 は onUnauthorized で知らせる。ほかの失敗は理由を出し、5 秒後に読み直す
        if (!ac.signal.aborted) setStatusError(discError(e))
      })
    return () => ac.abort()
  }, [seedDrive, now, statusTry])

  useEffect(() => {
    if (statusError == null || sessionLost) return
    const t = setTimeout(() => setStatusTry((n) => n + 1), 5000)
    return () => clearTimeout(t)
  }, [statusError, sessionLost, statusTry])

  const setOpen = useCallback((open: boolean) => {
    setLibraryOpen(open)
    saveJson(LIBRARY_OPEN_KEY, open)
  }, [])

  const onCatalog = useCallback((c: LocalCatalog) => setCategories(categoriesFromCatalog(c.albums)), [])

  const onSearch = useCallback(
    (text: string, target: CopyTarget | null) => {
      setSearch((cur) => ({ text: text.trim(), seq: (cur?.seq ?? 0) + 1 }))
      setCopyTarget(target)
      setOpen(true)
    },
    [setOpen],
  )
  const onCopy = useCallback(
    (value: string) => {
      if (copyTarget != null) copyRef.current?.(copyTarget, value)
    },
    [copyTarget],
  )
  // 別の盤を開いたら、前の盤の欄への「表記を写す」は外す
  const selectDisc = useCallback(
    (id: string) => {
      setCopyTarget(null)
      select(id)
    },
    [select],
  )

  /** 新しい盤として取り込み直し、その盤を開く */
  const doRerip = useCallback(
    async (id: string) => {
      const r = await rerip(id)
      reloadList()
      selectDisc(r.id)
    },
    [reloadList, selectDisc],
  )
  const reripFromBand = (id: string) => {
    setDriveBusy(`rerip:${id}`)
    setBandError(null)
    doRerip(id)
      .catch((e: unknown) => setBandError(discError(e)))
      .finally(() => setDriveBusy(null))
  }
  const doEject = () => {
    setDriveBusy('eject')
    setBandError(null)
    eject()
      .catch((e: unknown) => setBandError(discError(e)))
      .finally(() => setDriveBusy(null))
  }

  const drive = discs.drive
  const ripping = useMemo(
    () => discs.list?.discs.find((d) => d.state === 'reading' || d.state === 'encoding') ?? null,
    [discs.list],
  )
  const ripText =
    ripping != null
      ? discs.progress[ripping.id] != null
        ? ripProgressText(discs.progress[ripping.id]!, ripping.track_count)
        : '取り込みを始めています'
      : null
  const known = drive?.known_disc != null ? (discs.list?.discs.find((d) => d.id === drive.known_disc) ?? null) : null
  const missingTools = status != null && (!status.cd_tools.cd_paranoia.found || !status.cd_tools.flac.found)
  const canEject = drive != null && drive.state !== 'no_drive' && drive.state !== 'unknown' && drive.ripping == null

  const host = serverHost(status?.server_url ?? null)
  return (
    <div className="app">
      <header className="band">
        Mac（ローカル）
        <span className="pill">サーバではありません</span>
        {drive?.model != null && <span className="pill">ドライブ: {drive.model}</span>}
        {ripping != null && ripText != null && (
          <button type="button" className="pill rip-pill" onClick={() => selectDisc(ripping.id)} title="取り込み中の盤を開く">
            ● {ripping.album || '取り込み中'} — {ripText}
          </button>
        )}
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
      {status == null && statusError != null && (
        <div className="drive-line" role="alert">
          <span className="warn">画面の状態を読み込めませんでした: {statusError}（5 秒ごとに読み直します）</span>
          <button type="button" onClick={() => setStatusTry((n) => n + 1)}>
            もう一度読み込む
          </button>
        </div>
      )}
      {status != null && (
        <div className="drive-line" role="status">
          {cdUnavailable != null ? (
            <span className="warn">{cdUnavailable}（ライブラリはそのまま使えます）</span>
          ) : missingTools ? (
            <>
              <ToolHint name="cd-paranoia" tool={status.cd_tools.cd_paranoia} />
              <ToolHint name="flac" tool={status.cd_tools.flac} />
            </>
          ) : drive != null ? (
            <>
              <span>{driveLabel(drive)}</span>
              {drive.error != null && <span className="warn">{drive.error}</span>}
              {drive.blocked != null && drive.ripping == null && <span className="warn">{drive.blocked}</span>}
              {known != null && drive.ripping == null && (
                <>
                  <span>この盤は取り込み済みです（{formatTime(known.created_at)}）</span>
                  <button type="button" onClick={() => selectDisc(known.id)}>
                    開く
                  </button>
                  <button type="button" disabled={driveBusy != null} onClick={() => reripFromBand(known.id)}>
                    {driveBusy === `rerip:${known.id}` ? '始めています…' : 'もう一度取り込む'}
                  </button>
                </>
              )}
              <span className="spacer" />
              {canEject && (
                <button type="button" disabled={driveBusy != null} onClick={doEject}>
                  {driveBusy === 'eject' ? '取り出しています…' : '取り出す'}
                </button>
              )}
            </>
          ) : (
            <span>ドライブを確認しています…</span>
          )}
          {bandError != null && <span className="warn">{bandError}</span>}
        </div>
      )}
      <div className="cols">
        <aside className="discs" aria-label="取り込んだ盤">
          <div className="hdr">取り込んだ盤</div>
          {cdEnabled ? (
            <DiscList
              list={discs.list}
              error={discs.listError}
              progress={discs.progress}
              selectedId={discs.selectedId}
              onSelect={selectDisc}
              onRerip={reripFromBand}
              reripping={driveBusy?.startsWith('rerip:') ? driveBusy.slice('rerip:'.length) : null}
            />
          ) : (
            <div className="empty">{status == null ? '読み込んでいます…' : 'CD 取り込みは使えません'}</div>
          )}
        </aside>
        <main className="center">
          {!cdEnabled ? (
            <div className="empty">
              {status == null ? '読み込んでいます…' : `${cdUnavailable ?? ''}。右のライブラリは使えます`}
            </div>
          ) : discs.selectedId == null ? (
            <div className="empty">盤を入れると読み取りを始めます。取り込んだ盤は左に並びます</div>
          ) : discs.detail == null || discs.detail.summary.id !== discs.selectedId ? (
            discs.detailError != null ? (
              <div className="message error">{discs.detailError}</div>
            ) : (
              <div className="empty">読み込んでいます…</div>
            )
          ) : (
            <DiscPane
              key={discs.detail.summary.id}
              detail={discs.detail}
              ripping={ripping}
              progress={discs.progress}
              categories={categories}
              cdUnavailable={cdUnavailable}
              onSearch={onSearch}
              copyRef={copyRef}
              onSelect={selectDisc}
              onRerip={doRerip}
              onReload={discs.reloadDetail}
            />
          )}
        </main>
        <CatalogView
          hidden={!libraryOpen}
          onClose={() => setOpen(false)}
          cloudflared={status?.tools.cloudflared ?? null}
          search={search}
          copyTarget={copyTarget}
          onCopy={onCopy}
          onCatalog={onCatalog}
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
