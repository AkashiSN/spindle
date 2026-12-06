// ライブラリのダウンロード（操作タブ「書き出し」）の純粋な部分: ビットレートの許可リスト、自動ダウンロードの
// 判定、preview の内訳・注意・止める理由、「最近のダウンロード」の 1 行。状態は hooks/useDownloads

import type { DownloadFormat } from '../api/types'
import { formatCount } from './format'
import { formatBytes } from './settings'

export const FORMATS: readonly DownloadFormat[] = ['flac', 'aac', 'opus', 'mp3', 'wav']

export const FORMAT_LABEL: Record<DownloadFormat, string> = {
  flac: 'FLAC',
  aac: 'AAC',
  opus: 'Opus',
  mp3: 'MP3',
  wav: 'WAV',
}

/** ビットレート（kbps）を選べる形式の既定と許可リスト（サーバの許可リストと同じ値） */
export const BITRATES: Record<'aac' | 'opus' | 'mp3', { def: number; options: number[] }> = {
  aac: { def: 256, options: [128, 192, 256, 320] },
  opus: { def: 160, options: [96, 128, 160, 192, 256] },
  mp3: { def: 320, options: [128, 192, 256, 320] },
}

export function hasBitrate(f: string): f is keyof typeof BITRATES {
  return f === 'aac' || f === 'opus' || f === 'mp3'
}

/** 形式の既定のビットレート。FLAC / WAV は null（送らない） */
export function defaultBitrate(f: DownloadFormat): number | null {
  return hasBitrate(f) ? BITRATES[f].def : null
}

/**
 * 終わったダウンロードをそのまま落とすかを決め、決めたら `settled` に入れる（二度は決めない）。
 * このタブで始めたもので done を初めて見たとき、タブが見えていれば落とす（true）。見えていなければ
 * 落とさないと決める（後で見えても自動では落とさない。一覧の [ダウンロード] を押してもらう）。
 * リロードや別のタブで始めたもの・done でないものは何も決めない。SSE を取りこぼしたものは、
 * 一覧を引き直したときに同じ判定をする
 */
export function settleAutoDownload(
  e: { id: number; state: string },
  startedHere: { has(id: number): boolean },
  visible: boolean,
  settled: Set<number>,
): boolean {
  if (e.state !== 'done' || !startedHere.has(e.id) || settled.has(e.id)) return false
  settled.add(e.id)
  return visible
}

/** タブが見えていなかった区間（`performance.now()` のミリ秒。壁時計の補正に左右されない。`to` が null なら今も見えていない） */
export type HiddenSpan = { from: number; to: number | null }

/** 完了の判定の誤差の許し（ミリ秒）。サーバの時刻は秒単位。これに一覧の取得の往復時間を足す */
export const HIDDEN_SLACK_MS = 2000

/**
 * 時刻 `t`（`performance.now()` のミリ秒）の `slackMs` 前から今までに、タブが見えていなかったことがあるか。
 * 終わった後に一度でも見えていなかったなら、終わったのを見ていたとは言えない（見ていたなら SSE の done で
 * その場で決まっている）。端末のスリープで `performance.now()` が止まる環境では `t` が実際より前にずれるが、
 * 判定は落とさない側に倒れる
 */
export function hiddenSince(spans: readonly HiddenSpan[], t: number, slackMs: number): boolean {
  return spans.some((s) => (s.to ?? Infinity) >= t - slackMs)
}

/**
 * サーバの完了時刻（epoch 秒）を `performance.now()` のミリ秒に直す。一覧の応答を受けた時点
 * （`receivedAt`、`performance.now()`）をサーバの今（`serverNow`）とみなし、そこから完了までの経過を引く。
 * 時計のずれや壁時計の補正は入らず、誤差は一覧の取得の往復時間と秒の丸めだけ
 */
export function finishedAtMono(finishedAt: number, serverNow: number, receivedAt: number): number {
  return receivedAt - (serverNow - finishedAt) * 1000
}

export function previewWarning(p: { lossy_to_lossy: number }): string | null {
  return p.lossy_to_lossy > 0 ? `${formatCount(p.lossy_to_lossy)} 曲は非可逆からの再変換で音質が落ちます` : null
}

export function previewSummary(p: {
  total: number
  copy: number
  transcode: number
  missing: number
  estimated_bytes: number
}): string {
  return `選択 ${formatCount(p.total)} 曲: 原本のまま ${formatCount(p.copy)} 曲 / 変換 ${formatCount(p.transcode)} 曲　見込み ${formatBytes(p.estimated_bytes)}`
}

/** preview の結果で [ダウンロードを準備] を止める理由。止めなければ null */
export function previewBlocked(p: {
  total: number
  missing: number
  max_tracks: number
  max_bytes: number
  over_limit: 'tracks' | 'bytes' | null
}): string | null {
  if (p.over_limit === 'tracks') return `曲数が上限（${formatCount(p.max_tracks)} 曲）を超えています。選択を絞ってください`
  if (p.over_limit === 'bytes')
    return `見込みサイズが上限（${formatBytes(p.max_bytes)}）を超えています。選択を絞るか形式を変えてください`
  if (p.total - p.missing <= 0) return '落とせる曲がありません（すべて見つからない）'
  return null
}

/** preview を引く組（選択・形式・ビットレート・カバー画像）の鍵。「プレビューし直す」の回数は含めない */
export function previewKey(selection: unknown, format: DownloadFormat, bitrate: number | null, cover: boolean): string {
  return JSON.stringify([selection, format, bitrate, cover])
}

/** 変換した曲にカバー画像を埋められる形式か（WAV には埋めない） */
export function embedsCover(format: DownloadFormat): boolean {
  return format !== 'wav'
}

/**
 * 投入が preview_stale で断られたことが今の組に当てはまるか。断られた組（`staleKey`）と今の組が同じときだけ。
 * 選択・形式・ビットレートを変えたら外れ、新しい組の preview を自動で引く
 */
export function staleApplies(staleKey: string | null, currentKey: string): boolean {
  return staleKey != null && staleKey === currentKey
}

/** [ダウンロードを準備] を止める理由（選択はある前提）。止めなければ null */
export function downloadBlocked(d: {
  stale: boolean
  previewing: boolean
  previewError: string | null
  preview: Parameters<typeof previewBlocked>[0] | null
}): string | null {
  if (d.stale) return 'プレビューが古くなりました。③ でプレビューし直す'
  if (d.previewing) return 'プレビュー中…'
  if (d.preview == null) return d.previewError != null ? '③ のプレビューに失敗した' : '③ のプレビューが済むと押せる'
  return previewBlocked(d.preview)
}

/** 一覧の 1 行目（`アルバム ほか 2 アルバム · MP3 320k · 12 曲 · 今日 14:05`）。組の名前が無ければ形式から */
export function itemLabel(
  i: { label?: string | null; format: string; bitrate: number | null; tracks: number; created_at?: number },
  now?: number,
): string {
  const name = FORMAT_LABEL[i.format as DownloadFormat] ?? i.format
  const head = i.bitrate != null && hasBitrate(i.format) ? `${name} ${i.bitrate}k` : name
  const parts = [`${head} · ${formatCount(i.tracks)} 曲`]
  if (i.label != null && i.label !== '') parts.unshift(i.label)
  if (i.created_at != null && now != null) parts.push(dayTime(i.created_at, now))
  return parts.join(' · ')
}

const pad2 = (n: number) => String(n).padStart(2, '0')

/** 「今日 23:05」「明日 14:02」「昨日 09:00」「12/8 09:00」。時刻は epoch 秒 */
export function dayTime(at: number, now: number): string {
  const d = new Date(at * 1000)
  const today = new Date(now * 1000)
  today.setHours(0, 0, 0, 0)
  const day = new Date(d)
  day.setHours(0, 0, 0, 0)
  const diff = Math.round((day.getTime() - today.getTime()) / 86400000)
  const hm = `${pad2(d.getHours())}:${pad2(d.getMinutes())}`
  const date = diff === 0 ? '今日' : diff === 1 ? '明日' : diff === -1 ? '昨日' : `${d.getMonth() + 1}/${d.getDate()}`
  return `${date} ${hm}`
}

/** 期限の表示（「今日 23:05 まで」「明日 14:02 まで」「12/8 09:00 まで」）。時刻は epoch 秒 */
export function expiryLabel(expiresAt: number, now: number): string {
  return `${dayTime(expiresAt, now)} まで`
}

/**
 * このタブで取得を始めた行（`watching`。取得から一定時間まで）が、まだ「受け取り済み」になっていないか
 * （一覧を引き直して待つ）
 */
export function receivedPending(i: { available: boolean; received: boolean }, watching: boolean): boolean {
  return watching && i.available && !i.received
}

/** 終わった（完了・失敗・取り消し）行。[削除] を出す */
export function itemRemovable(state: string): boolean {
  return state === 'done' || state === 'failed' || state === 'cancelled'
}

/** 「最近のダウンロード」の状態の欄 */
export function itemStatus(
  i: {
    state: string
    done: number | null
    total: number | null
    bytes: number | null
    expires_at: number | null
    available: boolean
    received?: boolean
    error: string | null
  },
  now: number,
): string {
  switch (i.state) {
    case 'queued':
      return '待ち'
    case 'running':
      return i.done != null && i.total != null ? `準備中 ${formatCount(i.done)} / ${formatCount(i.total)}` : '準備中'
    case 'done': {
      if (!i.available) return '期限切れ'
      const parts = [i.received ? '受け取り済み' : '準備完了']
      if (i.bytes != null) parts.push(formatBytes(i.bytes))
      if (i.expires_at != null) parts.push(expiryLabel(i.expires_at, now))
      return parts.join(' · ')
    }
    case 'failed':
      return i.error ? `失敗: ${i.error}` : '失敗'
    case 'cancelled':
      return '取り消した'
    default:
      return i.state
  }
}

export function fileUrl(jobId: number): string {
  return `/api/downloads/${jobId}/file`
}
