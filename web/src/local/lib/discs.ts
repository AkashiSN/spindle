// 取り込んだ盤の一覧と照合の結論の文言（Mac のローカル画面。React に依存しない）。
// 結論は OK でないのに OK に見せない: 「DB に無い」「未照合」は OK と違う見た目（tone）にする

import { ripStatusLabel, type RipProgress } from '../../lib/cdRip'
import { ApiError } from '../../api/client'
import type { DiscSummary, DiscVerdict, RipState } from '../api'

export type { DiscVerdict }

export type Tone = 'ok' | 'warn' | 'bad'

/** 盤を開いたときの結論の見出し（文言は設計で固定） */
export function verdictHeadline(v: DiscVerdict): { text: string; tone: Tone } {
  switch (v) {
    case 'ok':
      return { text: '✓ 照合 OK — 返却して大丈夫です', tone: 'ok' }
    case 'partial_mismatch':
      return { text: '一部不一致', tone: 'bad' }
    case 'not_in_db':
      return { text: 'DB に無い（照合できない）', tone: 'warn' }
    case 'unverified':
      return { text: '未照合（通信に失敗）', tone: 'warn' }
  }
}

/** 一覧の印。結論がまだ無ければ空 */
export function verdictMark(v: DiscVerdict | null): string {
  switch (v) {
    case 'ok':
      return '照合 OK'
    case 'partial_mismatch':
      return '一部不一致'
    case 'not_in_db':
      return 'DB に無い'
    case 'unverified':
      return '未照合'
    case null:
      return ''
  }
}

export const EDGE_NOTE = '照合が及ぶのは各トラックの先頭・末尾の端を除く範囲です（AccurateRip / CTDB の仕組み）'

/**
 * 左の一覧の区分。送信済み（`sent`）はサーバに届いた盤だけ。送信を待つ・送っている・止めた・失敗した盤は
 * 未送信（`unsent`）に残して状態を出す
 */
export function discSections(discs: DiscSummary[]): {
  ripping: DiscSummary[]
  unsent: DiscSummary[]
  sent: DiscSummary[]
  failed: DiscSummary[]
} {
  const out = {
    ripping: [] as DiscSummary[],
    unsent: [] as DiscSummary[],
    sent: [] as DiscSummary[],
    failed: [] as DiscSummary[],
  }
  for (const d of discs) {
    switch (d.state) {
      case 'reading':
      case 'encoding':
        out.ripping.push(d)
        break
      case 'done':
        if (d.send?.phase === 'sent') out.sent.push(d)
        else out.unsent.push(d)
        break
      case 'failed':
      case 'interrupted':
      case 'cancelled':
        out.failed.push(d)
        break
    }
  }
  return out
}

/** 取り込み中の一行（「読み取り 45%（3/12 曲目）」）。`tracks` は盤の曲数 */
export function ripProgressText(p: RipProgress, tracks: number): string {
  const base = ripStatusLabel(p)
  if (p.phase === 'read' && p.track_no != null && tracks > 0) return `${base}（${p.track_no}/${tracks} 曲目）`
  return base
}

const KIND_NAMES: Record<string, string> = { ctdb: 'CTDB', accuraterip: 'AccurateRip' }

/** 照会に失敗した手法の注意（無ければ null） */
export function lookupFailureNote(kinds: string[]): string | null {
  const names = [...new Set(kinds)].map((k) => KIND_NAMES[k] ?? k)
  if (names.length === 0) return null
  return `${names.join(' と ')} に届きませんでした。回線のよいところで「照合し直す」を押してください`
}

/** 盤の照会に失敗した手法（照合の結果と吸い出しの記録の両方から。重複なし） */
export function failedLookupKinds(
  verdict: { failed_lookups: string[] } | null,
  report: { lookup_failures: Array<{ kind: string }> } | null,
): string[] {
  const kinds = [...(verdict?.failed_lookups ?? []), ...(report?.lookup_failures.map((f) => f.kind) ?? [])]
  return [...new Set(kinds)]
}

/** 盤の操作（取り込み直す・取り消す・照合し直す・排出）の失敗を画面の一行に */
export function discErrorMessage(code: string, message: string): string {
  switch (code) {
    case 'busy':
      return 'ほかの取り込みか照合し直しが進行中です。終わってからもう一度押してください'
    case 'no_disc':
      return 'ドライブに盤が入っていません。盤を入れてからもう一度押してください'
    case 'different_disc':
      return 'ドライブに入っている盤がこの盤と違います。この盤を入れてからもう一度押してください'
    case 'not_ripping':
      return 'この盤はもう取り込み中ではありません'
    case 'not_done':
      return '取り込みが終わった盤だけ照合し直せます'
    case 'lookup_failed':
      return `照会に失敗しました（照合の結果は前のままです）: ${message}`
    case 'recheck_failed':
      return `照合し直せませんでした: ${message}`
    case 'cd_unavailable':
      return message !== '' ? message : 'CD 取り込みは使えません'
    default:
      // blocked はエージェントの文（空き容量・道具が無い等）をそのまま出す
      return message
  }
}

/** 操作の失敗（ApiError ならコードから文にする） */
export function discError(e: unknown): string {
  if (e instanceof ApiError) return discErrorMessage(e.code, e.message)
  return e instanceof Error ? e.message : String(e)
}

/** 盤の状態の短い名前 */
export const RIP_STATE_LABELS: Record<RipState, string> = {
  reading: '読み取り中',
  encoding: 'FLAC にしています',
  done: '取り込み済み（未送信）',
  failed: '失敗',
  interrupted: '中断',
  cancelled: '取り消し',
}
