// Mac のローカル画面（spindle-agent ui）。3 列の作業台:
// 左「取り込んだ盤」・真ん中（選んだ盤）・右「ライブラリ」（畳める）。上の帯は琥珀色で、サーバの画面と見分ける。
// 帯にはドライブの型番と、取り込み中なら進み具合の要約。帯の下にドライブの様子（取り込めない理由・
// 取り込み済みの盤・外部コマンドの入れ方）を 1 行。CD 取り込みが使えなくてもライブラリはいつも使える。
//
// 送信: 帯に送信の要約（枚数・速度・残り時間。ログイン待ちならその旨）と「送信を止める」「状態を更新」。
// 画面を開いたときに黙ってサーバでの状態を問い合わせる（ログインが要っても小窓を出さず一言だけ）。
// 利用者が送信を始めた後に待ち行列が Access のログイン待ちで止まったら「Cloudflare へのログインが必要です」の
// 小窓を出し、ログインが済めば続きから送る（家の LAN では止まらないので出ない）

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { ApiError, onUnauthorized } from '../api/client'
import { loadJson, saveJson } from '../lib/storage'
import { AccessLoginDialog } from './AccessLoginDialog'
import { CatalogView } from './CatalogView'
import { DiscPane } from './DiscDetail'
import { DiscList, type SendPlan } from './DiscList'
import type { SendActions } from './SendPanel'
import {
  accessLogin,
  eject,
  getStatus,
  refreshSend,
  restoreTrash,
  rerip,
  resumeSend,
  sendDiscs,
  stopSend,
  type DriveView,
  type LocalCatalog,
  type LocalStatus,
  type ToolView,
} from './api'
import { isAccessLogin, isToolMissing, showInstallGuide } from './lib/accessLogin'
import { discError, ripProgressText } from './lib/discs'
import { bandSendSummary, isVerifying, sendErrorMessage, shouldOpenLogin } from './lib/send'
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

/** ログインの失敗（cloudflared の打ち切り・終了コード等） */
function loginErrorMessage(e: unknown): string {
  if (e instanceof ApiError && e.code === 'busy')
    return 'ログインの途中です。開いたブラウザでログインを済ませてから、もう一度押してください'
  return `ログインできませんでした: ${e instanceof Error ? e.message : String(e)}`
}

/** ログインの小窓。`then` はログインが済んだ後に自動で行うこと、`after` はその説明 */
type LoginState = {
  pending: boolean
  error: string | null
  toolMissing: boolean
  after: string
  then: () => Promise<void>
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
  const { seedDrive, now, select, reloadList, reloadSend } = discs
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

  // ---------------------------------------------------------------- 送信
  const [login, setLogin] = useState<LoginState | null>(null)
  /** 小窓を開くたびに進める。待っている間に「やめる」で閉じたら、そのログインの結果は捨てる */
  const loginSeq = useRef(0)
  const [sendNote, setSendNote] = useState<{ kind: 'info' | 'warn'; text: string } | null>(null)
  const [sendBusy, setSendBusy] = useState<'stop' | 'refresh' | null>(null)
  /**
   * 利用者が送信・続きからの操作をした後、まだログインの小窓を出していない（次に access_login で止まった
   * 進み具合が届いたら小窓を出す。開いただけでは出さない。lib/send の shouldOpenLogin）
   */
  const awaitingBlock = useRef(false)
  /** 待ち行列を続きから送る（ログインの後など）。この後に止まったらまた小窓を出す */
  const resumeArmed = useCallback((ids?: string[]) => {
    awaitingBlock.current = true
    return resumeSend(ids)
  }, [])

  const openLogin = useCallback((after: string, then: () => Promise<void>, toolMissing = false) => {
    loginSeq.current += 1
    setLogin({ pending: false, error: null, toolMissing, after, then })
  }, [])
  const closeLogin = useCallback(() => {
    loginSeq.current += 1
    setLogin(null)
  }, [])
  const doLogin = async () => {
    const cur = login
    if (cur == null) return
    const seq = loginSeq.current
    setLogin({ ...cur, pending: true, error: null })
    try {
      await accessLogin()
    } catch (e) {
      if (loginSeq.current === seq) setLogin({ ...cur, pending: false, error: loginErrorMessage(e) })
      return
    }
    if (loginSeq.current !== seq) return
    setLogin(null)
    try {
      await cur.then()
    } catch (e) {
      setSendNote({ kind: 'warn', text: sendErrorMessage(e) })
    } finally {
      reloadSend()
    }
  }

  const sendActions: SendActions = useMemo(
    () => ({
      send: async (ids) => {
        awaitingBlock.current = true
        await sendDiscs(ids)
        reloadSend()
      },
      resume: async (ids) => {
        await resumeArmed(ids)
        reloadSend()
      },
      resend: async (ids) => {
        awaitingBlock.current = true
        await sendDiscs(ids, true)
        reloadSend()
      },
      login: (after, then, toolMissing) => openLogin(after, then, toolMissing),
    }),
    [reloadSend, openLogin, resumeArmed],
  )
  const { reloadTrash } = discs
  /** 削除待ちの盤を取り込んだ盤へ戻す（失敗は呼び出し側が文にする） */
  const onRestoreTrash = useCallback(
    async (key: string) => {
      await restoreTrash(key)
      reloadTrash()
    },
    [reloadTrash],
  )
  const sendPlan = useCallback(
    async (p: SendPlan) => {
      awaitingBlock.current = true
      setSendNote(null)
      if (p.fresh.length > 0) await sendDiscs(p.fresh)
      if (p.resume.length > 0) await resumeSend(p.resume)
      if (p.resend.length > 0) await sendDiscs(p.resend, true)
      reloadSend()
    },
    [reloadSend],
  )

  // 利用者の操作の後に、Access のログイン待ちで止まった進み具合が届いたら小窓を 1 回だけ出す。前から止まって
  // いて途中の「止まっていない」進み具合が見えなくても出す（進み具合が届くたびに判断する）
  const blocked = discs.send?.blocked ?? null
  const sendViewNow = discs.send
  useEffect(() => {
    const r = shouldOpenLogin(sendViewNow, awaitingBlock.current)
    awaitingBlock.current = r.awaiting
    if (r.open) openLogin('送信を始めます', () => resumeArmed())
  }, [sendViewNow, openLogin, resumeArmed])

  // 画面を開いたときに黙ってサーバでの状態を問い合わせる（1 回だけ。ログインが要っても小窓は出さない）
  const host = serverHost(status?.server_url ?? null)
  const quietDone = useRef(false)
  useEffect(() => {
    if (!cdEnabled || host == null || quietDone.current) return
    quietDone.current = true
    refreshSend(true)
      .then((r) => {
        if ('access_login' in r) setSendNote({ kind: 'warn', text: '状態を確かめるにはログインが必要です' })
      })
      .catch(() => {
        // 回線が無い等。黙った問い合わせなので出さない（「状態を更新」で確かめられる）
      })
  }, [cdEnabled, host])

  const doRefresh = () => {
    setSendBusy('refresh')
    setSendNote(null)
    const run = async () => {
      const r = await refreshSend(false)
      if ('updated' in r) setSendNote({ kind: 'info', text: `サーバでの状態を確かめました（${r.updated} 枚）` })
    }
    run()
      .catch((e: unknown) => {
        if (isAccessLogin(e)) openLogin('状態を更新します', run, isToolMissing(e))
        else setSendNote({ kind: 'warn', text: sendErrorMessage(e) })
      })
      .finally(() => setSendBusy(null))
  }
  const doStop = () => {
    setSendBusy('stop')
    stopSend()
      .then(() => reloadSend())
      .catch((e: unknown) => setSendNote({ kind: 'warn', text: sendErrorMessage(e) }))
      .finally(() => setSendBusy(null))
  }

  const sendView = discs.send
  const activeSend = sendView?.active != null ? (discs.list?.discs.find((d) => d.id === sendView.active) ?? null) : null
  const sendSummary =
    sendView != null ? bandSendSummary(sendView, { verifying: isVerifying(activeSend?.send) }) : null
  const sendMoving = sendView != null && (sendView.active != null || sendView.queued.length > 0)
  const installGuide = login != null && showInstallGuide(status?.tools.cloudflared ?? null, login.toolMissing)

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
        {sendSummary != null && (
          <span className="pill send-pill" role="status">
            {sendSummary}
          </span>
        )}
        {blocked === 'access_login' && sendMoving && (
          <button type="button" className="pill" onClick={() => openLogin('送信を続けます', () => resumeArmed())}>
            ログインして続ける
          </button>
        )}
        {sendMoving && (
          <button type="button" className="pill" disabled={sendBusy != null} onClick={doStop}>
            {sendBusy === 'stop' ? '止めています…' : '送信を止める'}
          </button>
        )}
        <span className="spacer" />
        {cdEnabled && host != null && (
          <button type="button" className="pill" disabled={sendBusy != null} onClick={doRefresh} title="送った盤のサーバでの状態を問い合わせます">
            {sendBusy === 'refresh' ? '問い合わせています…' : '状態を更新'}
          </button>
        )}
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
          {sendNote != null && (
            <span className={sendNote.kind === 'warn' ? 'warn' : undefined}>
              {sendNote.text}
              <button type="button" className="small" onClick={() => setSendNote(null)} aria-label="閉じる">
                ✕
              </button>
            </span>
          )}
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
              sendView={discs.send}
              onSend={sendPlan}
              trash={discs.trash}
              onRestore={onRestoreTrash}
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
              sendView={discs.send}
              sendActions={sendActions}
              retentionDays={discs.trash?.retention_days ?? status?.rip_settings.trash_retention_days ?? 7}
              onTrashed={discs.reloadTrash}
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
      {login != null && (
        <AccessLoginDialog
          pending={login.pending}
          error={login.error}
          installGuide={installGuide}
          after={login.after}
          onLogin={() => void doLogin()}
          onClose={closeLogin}
        />
      )}
    </div>
  )
}
