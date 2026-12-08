// 取り込んだ盤の一覧と照合の結論の文言（Mac のローカル画面。React に依存しない）。
// 結論は OK でないのに OK に見せない: 「DB に無い」「未照合」は OK と違う見た目（tone）にする

import { ripStatusLabel, type RipProgress } from '../../lib/cdRip'
import type { DiscSummary, DiscVerdict } from '../api'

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

/** 左の一覧の区分。計画 5 で「送信済み」を足す */
export function discSections(discs: DiscSummary[]): {
  ripping: DiscSummary[]
  unsent: DiscSummary[]
  failed: DiscSummary[]
} {
  const out = { ripping: [] as DiscSummary[], unsent: [] as DiscSummary[], failed: [] as DiscSummary[] }
  for (const d of discs) {
    switch (d.state) {
      case 'reading':
      case 'encoding':
        out.ripping.push(d)
        break
      case 'done':
        out.unsent.push(d)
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
