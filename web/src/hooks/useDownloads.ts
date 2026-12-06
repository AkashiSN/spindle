// 操作タブ「書き出し > ダウンロード」の状態: 形式・ビットレート、preview、準備の投入、最近のダウンロードの一覧、
// 自動ダウンロード。
//
// - preview は ③ を見ている間（setShown(true)）だけ、選択・形式・ビットレートが変わるたびに引き直す（間引く）。
//   表示中の preview は引いたときの組に紐づけ、組が変わったら引き終わるまで「プレビュー中…」にする
// - 投入が 409 `preview_stale`（token の期限切れ）なら preview を捨てて「プレビューし直す」を出す。
//   古いのはそのときの組（選択・形式・ビットレート）だけ。組が変われば新しい preview を自動で引く
// - 自動ダウンロード（lib/download の settleAutoDownload）: このタブで始めたジョブ（メモリだけ）の done を
//   初めて見たとき、タブが見えていて、しかも終わった時刻（サーバの完了時刻を単調時計に直したもの）の
//   前後にタブが見えていなかったことが無ければ `<a href download>` をクリックする。見えていなければ落とさないと
//   決めて覚える（直後の一覧の引き直しや、戻ってきてからの引き直しでも落とさない。[ダウンロード] を押す）。
//   SSE を取りこぼしたときは一覧を引き直したときに同じ判定をする
// - job イベントには種別が無いので、一覧に載っている・このタブで始めた id だけを見る。進捗はその場で
//   書き換え、終端で一覧を引き直す
// - 「受け取り済み」はイベントが無いので、このタブで取得を始めたものが変わるまで見ている間だけ一覧を引き直す
// - [削除]（終わった行）は `DELETE /api/downloads/:id`。行と zip を消す。既に無ければ黙って一覧から外す
// - App から画面に関わらず onJob を受ける（ライブラリ以外を見ていても、タブが見えていれば落とす）

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { ApiError, apiFetch, apiPost, parseErrorBody } from '../api/client'
import type { DownloadFormat, DownloadItem, DownloadList, DownloadPreview, JobEvent } from '../api/types'
import {
  defaultBitrate,
  fileUrl,
  finishedAtMono,
  HIDDEN_SLACK_MS,
  hiddenSince,
  type HiddenSpan,
  FORMATS,
  previewKey,
  receivedPending,
  settleAutoDownload,
  staleApplies,
} from '../lib/download'
import { operationErrorMessage } from '../lib/operations'
import type { Selection } from '../lib/selection'
import { toSelectionBody } from '../lib/selection'
import { useLocalStorageState } from './useLocalStorageState'

export type Downloads = {
  format: DownloadFormat
  /** 形式を変える。ビットレートはその形式の既定に戻す */
  setFormat: (f: DownloadFormat) => void
  /** FLAC / WAV は null */
  bitrate: number | null
  setBitrate: (kbps: number) => void
  /** 変換した曲にカバー画像を入れるか（前回の選択を覚える） */
  cover: boolean
  setCover: (cover: boolean) => void
  /** 現在の選択・形式・ビットレートに対する preview（引き直し中・古いときは null） */
  preview: DownloadPreview | null
  previewing: boolean
  previewError: string | null
  /** 投入が preview_stale で断られた（③ で「プレビューし直す」） */
  stale: boolean
  repreview: () => void
  /** ③ でダウンロードを見ているか（preview と一覧の取得はこれが true の間だけ） */
  setShown: (shown: boolean) => void
  /** 最近のダウンロード（新しい順）。まだ取っていなければ null */
  items: DownloadItem[] | null
  /** 一覧を取った時刻（epoch 秒。期限の「今日 / 明日」の基準） */
  listedAt: number
  starting: boolean
  error: string | null
  notice: string | null
  clearMessages: () => void
  /** [ダウンロードを準備]。preview の token でジョブを入れる */
  start: () => Promise<void>
  cancel: (jobId: number) => Promise<void>
  /** 終わった行を消す（[削除]。zip も消える） */
  remove: (jobId: number) => Promise<void>
  /** できた zip を落とす（[ダウンロード]） */
  fetchFile: (jobId: number) => void
  onJob: (e: JobEvent) => void
  refresh: () => void
}

const PREVIEW_DELAY_MS = 250
const RECEIVED_POLL_MS = 10_000
const RECEIVED_POLL_MAX_MS = 60 * 60 * 1000
const TERMINAL = new Set(['done', 'failed', 'cancelled'])

const isFormat = (v: unknown): v is DownloadFormat => FORMATS.includes(v as DownloadFormat)
const isBool = (v: unknown): v is boolean => typeof v === 'boolean'

const visible = () => document.visibilityState === 'visible'

export function useDownloads(selection: Selection): Downloads {
  const [format, setFormatState] = useLocalStorageState<DownloadFormat>('download.format', 'flac', isFormat)
  const [bitrate, setBitrateState] = useState<number | null>(() => defaultBitrate(format))
  const [cover, setCover] = useLocalStorageState<boolean>('download.cover', true, isBool)
  const [shown, setShown] = useState(false)
  const [stored, setStored] = useState<{ key: string; preview: DownloadPreview } | null>(null)
  const [previewError, setPreviewError] = useState<{ key: string; message: string } | null>(null)
  // preview_stale で断られたときの組（previewKey）。組が変われば外れる
  const [staleKey, setStaleKey] = useState<string | null>(null)
  const [nonce, setNonce] = useState(0)
  const [items, setItems] = useState<DownloadItem[] | null>(null)
  const [listedAt, setListedAt] = useState(0)
  const [starting, setStarting] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)

  // SSE のコールバックは描画をまたいで呼ばれるので ref で持つ
  const startedHere = useRef(new Set<number>())
  // タブが見えていなかった区間（このタブで始めたものが見ていない間に終わったかの判定に使う）
  const hiddenSpans = useRef<HiddenSpan[]>([])
  // 自動ダウンロードを決め済み（落とした・見えていなかったので落とさない・手で落とした）の id
  const settled = useRef(new Set<number>())
  const known = useRef(new Set<number>())
  // このタブで取得を始めてから RECEIVED_POLL_MAX_MS 経っていない id。「受け取り済み」に変わるまで一覧を引き直す
  const [watching, setWatching] = useState<ReadonlySet<number>>(() => new Set())
  const watchTimers = useRef(new Map<number, number>())
  const listSeq = useRef(0)

  const sel = useMemo(() => toSelectionBody(selection), [selection])
  const pKey = useMemo(() => previewKey(sel, format, bitrate, cover), [sel, format, bitrate, cover])
  const key = useMemo(() => JSON.stringify([pKey, nonce]), [pKey, nonce])
  const stale = staleApplies(staleKey, pKey)
  const preview = !stale && stored != null && stored.key === key ? stored.preview : null
  const currentError = previewError != null && previewError.key === key ? previewError.message : null
  const previewing = shown && sel != null && !stale && preview == null && currentError == null

  const setFormat = useCallback(
    (f: DownloadFormat) => {
      setFormatState(f)
      setBitrateState(defaultBitrate(f))
    },
    [setFormatState],
  )
  const setBitrate = useCallback((kbps: number) => setBitrateState(kbps), [])

  useEffect(() => {
    if (!shown || sel == null || stale) return
    let cancelled = false
    const timer = window.setTimeout(() => {
      parseErrorBody<DownloadPreview>('/api/downloads/preview', {
        method: 'POST',
        body: JSON.stringify({ selection: sel, format, bitrate: bitrate ?? undefined, cover }),
      })
        .then((r) => {
          if (cancelled) return
          if (r.ok) setStored({ key, preview: r.body })
          else setPreviewError({ key, message: operationErrorMessage(r.status, r.body) })
        })
        .catch((e: unknown) => {
          if (!cancelled) setPreviewError({ key, message: e instanceof Error ? e.message : String(e) })
        })
    }, PREVIEW_DELAY_MS)
    return () => {
      cancelled = true
      window.clearTimeout(timer)
    }
  }, [shown, sel, format, bitrate, cover, key, stale])

  const repreview = useCallback(() => {
    setStaleKey(null)
    setStored(null)
    setPreviewError(null)
    setNonce((n) => n + 1)
  }, [])

  const fetchFile = useCallback((jobId: number) => {
    settled.current.add(jobId)
    setWatching((w) => new Set(w).add(jobId))
    // 期限は独立したタイマーで外す（一覧の取得が失敗し続けてもポーリングが止まる）
    const old = watchTimers.current.get(jobId)
    if (old != null) window.clearTimeout(old)
    watchTimers.current.set(
      jobId,
      window.setTimeout(() => {
        watchTimers.current.delete(jobId)
        setWatching((w) => {
          const next = new Set(w)
          next.delete(jobId)
          return next
        })
      }, RECEIVED_POLL_MAX_MS),
    )
    const a = document.createElement('a')
    a.href = fileUrl(jobId)
    a.download = ''
    a.style.display = 'none'
    document.body.appendChild(a)
    a.click()
    a.remove()
  }, [])

  const refresh = useCallback(() => {
    const seq = ++listSeq.current
    const sentAt = performance.now()
    apiFetch<DownloadList>('/api/downloads')
      .then((l) => {
        if (seq !== listSeq.current) return
        const receivedAt = performance.now()
        const slack = HIDDEN_SLACK_MS + (receivedAt - sentAt)
        known.current = new Set(l.items.map((i) => i.job_id))
        setItems(l.items)
        setListedAt(Date.now() / 1000)
        // 自動ダウンロードはここで決める（SSE の done は終端の引き直しを経てここへ来る）。完了時刻を
        // 単調時計に直し、その前後にタブが見えていなかったら落とさない。裏のタブでは SSE が止まる・
        // 遅れるので、done を見た時点で見えていても、終わったのは見ていない間のことがある
        for (const i of l.items) {
          const e = { id: i.job_id, state: i.state }
          const finished = i.finished_at == null ? null : finishedAtMono(i.finished_at, l.now, receivedAt)
          const watched = visible() && (finished == null || !hiddenSince(hiddenSpans.current, finished, slack))
          if (i.available && settleAutoDownload(e, startedHere.current, watched, settled.current)) {
            fetchFile(i.job_id)
          }
        }
      })
      .catch(() => {
        // 一時的な失敗は次の job イベント・表示で取り直す
      })
  }, [fetchFile])

  useEffect(() => {
    if (shown) refresh()
  }, [shown, refresh])

  // 受け取り済みの印はサーバが送り終えたときに置くだけでイベントが無いので、このタブで取得を始めたものが
  // 「受け取り済み」になるまで、見ている間だけ間を置いて一覧を引き直す（取得から RECEIVED_POLL_MAX_MS まで）
  const waitingReceived = shown && items != null && items.some((i) => receivedPending(i, watching.has(i.job_id)))
  useEffect(() => {
    if (!waitingReceived) return
    const timer = window.setInterval(refresh, RECEIVED_POLL_MS)
    return () => window.clearInterval(timer)
  }, [waitingReceived, refresh])

  useEffect(() => {
    const onVisibility = () => {
      const now = performance.now()
      const spans = hiddenSpans.current
      const last = spans.at(-1)
      if (!visible()) {
        if (last == null || last.to != null) spans.push({ from: now, to: null })
      } else if (last != null && last.to == null) {
        last.to = now
      }
      // 古い区間は捨てる（ダウンロードの保持時間より前のものは使わない）
      while (spans.length > 0 && (spans[0].to ?? Infinity) < now - 7 * 24 * 3600 * 1000) spans.shift()
    }
    // 見えない状態で開かれたときも区間を始める
    onVisibility()
    document.addEventListener('visibilitychange', onVisibility)
    return () => document.removeEventListener('visibilitychange', onVisibility)
  }, [])

  useEffect(() => {
    const timers = watchTimers.current
    return () => {
      for (const t of timers.values()) window.clearTimeout(t)
      timers.clear()
    }
  }, [])

  const onJob = useCallback(
    (e: JobEvent) => {
      if (!startedHere.current.has(e.id) && !known.current.has(e.id)) return
      setItems((list) =>
        list == null
          ? list
          : list.map((i) =>
              i.job_id === e.id ? { ...i, state: e.state, done: e.done ?? i.done, total: e.total ?? i.total } : i,
            ),
      )
      // 見えていなければここで「落とさない」と決まるので、続く refresh でも落とさない。見えていれば
      // 終端の引き直しで完了時刻を見て決める
      if (!visible()) settleAutoDownload(e, startedHere.current, false, settled.current)
      if (TERMINAL.has(e.state)) refresh()
    },
    [refresh],
  )

  const start = useCallback(async () => {
    if (preview == null) {
      setError('先にプレビューしてください')
      return
    }
    setStarting(true)
    setError(null)
    setNotice(null)
    try {
      const r = await parseErrorBody<{ job_id: number }>('/api/downloads', {
        method: 'POST',
        body: JSON.stringify({
          selection_token: preview.selection_token,
          format,
          bitrate: bitrate ?? undefined,
          cover,
        }),
      })
      if (r.ok) {
        startedHere.current.add(r.body.job_id)
        setNotice(`ダウンロードの準備を始めた（ジョブ #${r.body.job_id}）。できたら自動で落とす`)
        refresh()
        return
      }
      const body = r.body as { error?: string } | null
      if (r.status === 409 && body?.error === 'preview_stale') {
        setStaleKey(pKey)
        setError('プレビューが古くなりました。③ でプレビューし直してください')
        return
      }
      setError(operationErrorMessage(r.status, r.body))
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setStarting(false)
    }
  }, [preview, format, bitrate, cover, pKey, refresh])

  const cancel = useCallback(
    async (jobId: number) => {
      try {
        await apiPost<void>(`/api/jobs/${jobId}/cancel`, {})
      } catch (e) {
        setError(
          e instanceof ApiError && e.code === 'not_cancellable'
            ? `#${jobId}: 既に終わっている`
            : e instanceof Error
              ? e.message
              : String(e),
        )
      }
      refresh()
    },
    [refresh],
  )

  const remove = useCallback(
    async (jobId: number) => {
      try {
        await apiFetch<void>(`/api/downloads/${jobId}`, { method: 'DELETE' })
        // 消した行はすぐ外す（一覧の引き直しを待たない）。id は再利用されうるので覚えていたことも忘れる
        for (const s of [startedHere.current, settled.current, known.current]) s.delete(jobId)
        setWatching((w) => {
          const next = new Set(w)
          next.delete(jobId)
          return next
        })
        setItems((list) => (list == null ? list : list.filter((i) => i.job_id !== jobId)))
      } catch (e) {
        setError(
          e instanceof ApiError && e.code === 'not_terminal'
            ? `#${jobId}: 準備中なので消せない。先に取り消してください`
            : e instanceof ApiError && e.code === 'not_found'
              ? null
              : e instanceof Error
                ? e.message
                : String(e),
        )
      }
      refresh()
    },
    [refresh],
  )

  const clearMessages = useCallback(() => {
    setError(null)
    setNotice(null)
  }, [])

  return {
    format,
    setFormat,
    bitrate,
    setBitrate,
    cover,
    setCover,
    preview,
    previewing,
    previewError: currentError,
    stale,
    repreview,
    setShown,
    items,
    listedAt,
    starting,
    error,
    notice,
    clearMessages,
    start,
    cancel,
    remove,
    fetchFile,
    onJob,
    refresh,
  }
}
