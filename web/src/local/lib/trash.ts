// 削除待ち（Mac から消す予定の盤）の文言と判定（Mac のローカル画面。React に依存しない）

import type { SendSummary, TrashReason } from '../api'

const DAY_SECS = 86400

export function trashReasonLabel(r: TrashReason): string {
  switch (r) {
    case 'placed':
      return 'Library に配置済み'
    case 'already_placed':
      return '同じ音声の盤が Library にあります'
    case 'discarded':
      return 'サーバで破棄（Mac からも消す）'
  }
}

/**
 * 消えるまでの残り日数（切り上げ。過ぎていれば 0）。画面の時刻は 1 分ごとにしか数え直さないので、
 * 移した直後は時刻が移した時より前のことがある。保持期間（0 は agent と同じく 1 日）を超えては出さない
 */
export function daysLeft(purgeAt: number, nowSec: number, retentionDays?: number): number {
  const d = Math.max(0, Math.ceil((purgeAt - nowSec) / DAY_SECS))
  return retentionDays == null ? d : Math.min(d, Math.max(1, retentionDays))
}

export function trashLine(purgeAt: number, nowSec: number, retentionDays?: number): string {
  const d = daysLeft(purgeAt, nowSec, retentionDays)
  return d === 0 ? 'Mac から消す予定（まもなく消えます）' : `Mac から消す予定（残り ${d} 日）`
}

/** 「Mac からも消す」を出せる盤（サーバで破棄済みで、送信の処理中でない） */
export function canTrashFromMac(s: SendSummary | null): boolean {
  if (s == null || s.server_state !== 'discarded') return false
  return s.phase !== 'queued' && s.phase !== 'sending' && s.phase !== 'publishing'
}

/** Library で確かめられず Mac に残している理由（出さないときは null） */
export function libraryCheckNote(s: SendSummary | null): string | null {
  if (s == null) return null
  if (s.server_state !== 'placed' && s.failure?.kind !== 'already_placed') return null
  switch (s.library_check) {
    case 'absent':
      return 'Library に同じ音声が見つからないため、Mac に残しています'
    case 'unconfirmed':
      return 'Library の実ファイルで確かめられないため、Mac に残しています'
    default:
      return null
  }
}

export function trashConfirm(days: number): string {
  return `この盤を Mac の削除待ちに移します。${days} 日後に消えます（それまでは「戻す」で戻せます）`
}
