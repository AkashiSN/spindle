// サーバへの送信の文言と判定（Mac のローカル画面。React に依存しない）。
// 帯の要約・一覧と盤の送信の状態・失敗の理由と次の操作・送信に選べる盤

import { ApiError } from '../../api/client'
import type { DiscSummary, SendFailure, SendSummary, SendView, ServerRipState } from '../api'
import { RIP_STATE_LABELS } from './discs'

/** サーバでの状態の名前（文言は設計で固定） */
export function serverStateLabel(s: ServerRipState): string {
  switch (s) {
    case 'receiving':
      return 'サーバで受信中'
    case 'pending_approval':
      return 'サーバの Inbox で承認待ち'
    case 'approved':
      return 'サーバで承認済み（配置待ち）'
    case 'placed':
      return 'Library に配置済み'
    case 'discarded':
      return 'サーバで破棄'
    case 'unconfirmed':
      return 'サーバで確かめられません（配置済みか破棄かが分かりません）'
    case 'unknown':
      return 'サーバに記録がありません'
  }
}

/** 送信済みの盤の状態（まだサーバの状態を知らなければ null）。受信記録が整理された後も最後の状態を出す */
export function sendStateLabel(s: SendSummary): string | null {
  if (s.server_state == null) return null
  const label = serverStateLabel(s.server_state)
  return s.record_gone ? `${label}（サーバの記録は整理済み）` : label
}

export type FailureAction = '続きから送る' | 'ログインして続ける' | '送り直す' | 'もう一度試す'

/**
 * 盤の送信の失敗・停止の理由と次の操作（理由のある失敗・停止でなければ null）。サーバで承認済み・配置済みの盤は
 * 続きから送れない（送り直すと同じ盤がもう一度 Inbox に入る）ので操作を出さず、理由だけ出す
 */
export function sendFailureView(s: SendSummary): { text: string; action: FailureAction | null } | null {
  if ((s.phase !== 'failed' && s.phase !== 'paused') || s.failure == null) return null
  const v = failureView(s.failure)
  return serverOwned(s) ? { text: v.text, action: null } : v
}

/** 止めた（理由なし）盤に「続きから送る」を出すか（承認済み・配置済みの盤には出さない） */
export function canResumePaused(s: SendSummary): boolean {
  return s.phase === 'paused' && s.failure == null && !serverOwned(s)
}

/**
 * 一度でも公開された盤か（真なら MusicBrainz の候補を選び直せず、自動の照会もしない）。積んだだけ・公開の前に
 * 止まった盤は偽（サーバには何も公開されていない）
 */
export function publishedOnce(s: SendSummary | null): boolean {
  return s != null && s.published
}

/** 盤の送信の失敗の理由と次の操作 */
export function failureView(f: SendFailure): { text: string; action: FailureAction | null } {
  switch (f.kind) {
    case 'network':
      return { text: '回線が切れました', action: '続きから送る' }
    case 'access_login':
      return { text: 'ログインの期限が切れました', action: 'ログインして続ける' }
    case 'verify_mismatch':
      return { text: 'サーバでの照合が一致しませんでした', action: '送り直す' }
    case 'no_space':
      return { text: 'サーバの空き容量が足りません', action: '続きから送る' }
    case 'server':
    case 'conflict':
      return { text: f.message, action: '続きから送る' }
    case 'already_placed':
      // サーバが同じ盤を持っていると断った。続きから送っても同じ理由で断られるので「続きから送る」は出さず、
      // Library 側を直した後に試し直す操作だけ出す（送り方は続きからと同じ。まだ揃っていれば同じ理由で断られる）
      return { text: f.message, action: 'もう一度試す' }
    case 'not_paired':
      return { text: 'spindle と pair していません', action: null }
  }
}

/** Mac のファイルは送信の失敗で消えない旨（盤の失敗の下に小さく出す） */
export const KEEP_NOTE = 'Mac の取り込みのファイルは消えません'

/** バイト/秒 → 「1.2 MB/秒」（null は「—」） */
export function formatSpeed(bps: number | null): string {
  if (bps == null) return '—'
  if (bps < 1024) return `${bps} B/秒`
  const units = ['KB', 'MB', 'GB']
  let v = bps / 1024
  let i = 0
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024
    i++
  }
  return `${v.toFixed(1)} ${units[i]}/秒`
}

/** 残り秒 → 「残り 約 3 分」「残り 1 分未満」「残り 約 1 時間 5 分」（null は「—」） */
export function formatEta(secs: number | null): string {
  if (secs == null) return '—'
  if (secs < 60) return '残り 1 分未満'
  const min = Math.round(secs / 60)
  if (min < 60) return `残り 約 ${min} 分`
  const h = Math.floor(min / 60)
  const m = min % 60
  return m > 0 ? `残り 約 ${h} 時間 ${m} 分` : `残り 約 ${h} 時間`
}

/** 送っている盤のファイルが全部届き、サーバの照合を待っている（失敗ではない） */
export function isVerifying(s: SendSummary | null | undefined): boolean {
  return (
    s != null &&
    s.phase === 'sending' &&
    s.server_state === 'receiving' &&
    s.bytes_total > 0 &&
    s.bytes_sent >= s.bytes_total
  )
}

/** 待ち行列が止まった理由の帯の文 */
function blockedText(v: SendView): string {
  switch (v.blocked) {
    case 'access_login':
      return '送信を止めています（ログインが必要です）'
    case 'not_paired':
      return '送信を止めています（spindle と pair していません）'
    case null:
      return ''
    default:
      return `送信を止めています（${failureView({ kind: v.blocked, message: 'サーバの失敗' }).text}）`
  }
}

/**
 * 帯の送信の要約（「送信中 2/5 枚 · 1.2 MB/秒 · 残り 約 3 分」）。止まっている（ログイン待ち等）ならその理由、
 * 動いていなければ null。`verifying` は送っている盤がサーバの照合を待っているとき
 */
export function bandSendSummary(v: SendView, opts?: { verifying?: boolean }): string | null {
  if (v.blocked != null && v.active == null && v.queued.length > 0) return blockedText(v)
  if (v.active == null && v.queued.length === 0) return null
  const n = Math.min(v.total_in_run, v.done_in_run + (v.active != null ? 1 : 0))
  const head = `送信中 ${n}/${v.total_in_run} 枚`
  if (v.active == null) return head
  if (opts?.verifying === true) return `${head} · サーバで照合中`
  const parts = [head]
  if (v.bytes_per_sec != null) parts.push(formatSpeed(v.bytes_per_sec))
  if (v.eta_secs != null) parts.push(formatEta(v.eta_secs))
  return parts.join(' · ')
}

/** 一覧と盤の送信の状態の一行（送信の状態が無ければ null） */
export function discSendLine(d: DiscSummary, v: SendView | null): string | null {
  const s = d.send
  if (s == null) return null
  switch (s.phase) {
    case 'queued':
      return '送信を待っています'
    case 'sending': {
      if (isVerifying(s)) return 'サーバで照合中'
      if (v != null && v.active === d.id) {
        const parts = ['送信中']
        if (v.bytes_per_sec != null) parts.push(formatSpeed(v.bytes_per_sec))
        if (v.eta_secs != null) parts.push(formatEta(v.eta_secs))
        return parts.join(' · ')
      }
      return '送信中'
    }
    case 'publishing':
      return 'サーバの Inbox に入れています'
    case 'paused':
      return s.failure != null ? failureView(s.failure).text : '止めました（続きから送れます）'
    case 'failed':
      return s.failure != null ? failureView(s.failure).text : '送信に失敗しました'
    case 'sent':
      return sendStateLabel(s)
  }
}

/**
 * 盤の詳細の見出しの札。取り込み済みの盤は送信の状態から作る（送ったことが無ければ「取り込み済み（未送信）」、
 * 送った後はサーバでの状態。一覧の「送信済み」の行と同じ文言）。取り込み済みでない盤は取り込みの状態
 */
export function discBadgeLabel(d: DiscSummary): string {
  const s = d.send
  if (d.state !== 'done' || s == null) return RIP_STATE_LABELS[d.state]
  switch (s.phase) {
    case 'queued':
      return '送信を待っています'
    case 'sending':
      return isVerifying(s) ? 'サーバで照合中' : '送信中'
    case 'publishing':
      return 'サーバの Inbox に入れています'
    case 'paused':
      return '送信を止めました'
    case 'failed':
      return '送信に失敗しました'
    case 'sent':
      return sendStateLabel(s) ?? '送信済み'
  }
}

/**
 * 送信に選べる盤: 取り込み済みで、送ったことが無い・止めた・失敗した・送り直せる。記録が整理された盤、
 * サーバで承認済み・配置済みの盤（止めた・失敗したより先に見る。送る前の下見で断られた盤も含む）、サーバが
 * 同じ盤を持っていると断った盤（`already_placed`。送っても同じ理由で断られる。試し直しは盤の「もう一度試す」）は
 * 選べない
 */
export function selectableForSend(d: DiscSummary): boolean {
  if (d.state !== 'done') return false
  const s = d.send
  if (s == null) return true
  if (s.record_gone) return false
  if (serverOwned(s)) return false
  // 積んだ・送っている盤は、送り直しの最中で前の状態（破棄）が残っていても選ばせない
  if (s.phase === 'queued' || s.phase === 'sending' || s.phase === 'publishing') return false
  if (s.phase === 'failed' && s.failure?.kind === 'already_placed') return false
  return s.phase === 'paused' || s.phase === 'failed' || s.can_resend
}

/** 「すべて選ぶ」のチェックの状態（渡した盤のうち選べる盤だけで数える。選べる盤が無ければ 'none'） */
export function selectAllState(discs: DiscSummary[], selected: ReadonlySet<string>): 'none' | 'some' | 'all' {
  const ids = discs.filter(selectableForSend).map((d) => d.id)
  if (ids.length === 0) return 'none'
  const n = ids.filter((id) => selected.has(id)).length
  if (n === 0) return 'none'
  return n === ids.length ? 'all' : 'some'
}

/**
 * 選んだ盤の送り方: 送ったことが無い盤は `send`、止めた・失敗した盤は `resume`（前の送り直しの指定を保つ）、
 * それ以外の送り直せる盤（サーバで破棄など）は `send { resend: true }`。選べない盤は落とす
 */
export function planSend(
  discs: DiscSummary[],
  selected: ReadonlySet<string>,
): { fresh: string[]; resume: string[]; resend: string[] } {
  const out = { fresh: [] as string[], resume: [] as string[], resend: [] as string[] }
  for (const d of discs) {
    if (!selected.has(d.id) || !selectableForSend(d)) continue
    const s = d.send
    if (s == null) out.fresh.push(d.id)
    else if (s.phase === 'paused' || s.phase === 'failed') out.resume.push(d.id)
    else out.resend.push(d.id)
  }
  return out
}

/** 「下書きを送り直す」を出すか: 送った後に直していて、サーバで承認待ちで、サーバで編集されていない */
export function canSendDraft(s: SendSummary | null): boolean {
  return (
    s != null && s.phase === 'sent' && s.draft_dirty && s.server_state === 'pending_approval' && !s.server_edited
  )
}

/** サーバで承認済み・配置済み（Mac の下書きはもう効かないので読み取りだけ） */
export function serverOwned(s: SendSummary | null): boolean {
  return s != null && (s.server_state === 'approved' || s.server_state === 'placed')
}

/**
 * 送信の進み具合（SSE・取得のどちらでも）が届いたときに、ログインの小窓を開くか。`awaiting` は利用者が送信・
 * 続きからの操作をした後、まだ小窓を出していないこと。止まった理由が access_login の進み具合が届いたら 1 回だけ
 * 開き、`awaiting` を下ろす（前から access_login のまま途中の None が見えなくても開く。操作の無いまま同じ
 * 進み具合が何度届いても、閉じた後に開き直さない）
 */
export function shouldOpenLogin(next: SendView | null, awaiting: boolean): { open: boolean; awaiting: boolean } {
  if (awaiting && next?.blocked === 'access_login') return { open: true, awaiting: false }
  return { open: false, awaiting }
}

/**
 * 下書きのフォームの key。読み取りだけに切り替わるたびに変え、フォームを作り直して編集中の欄（と編集の
 * セッション）を捨てる（承認済みの件はサーバで差し戻されうるので、読み取りだけが外れたとき前の編集を戻さない）
 */
export function draftFormKey(discId: string, readOnly: boolean): string {
  return `${discId}:${readOnly ? 'ro' : 'rw'}`
}

/** 送信の操作の失敗を画面の一行に */
export function sendErrorMessage(e: unknown): string {
  if (e instanceof ApiError) {
    switch (e.code) {
      case 'not_done':
        return '取り込みが終わった盤だけ送れます'
      case 'busy':
        return e.message !== '' ? e.message : 'この盤は取り込み中か送信中です'
      case 'already_placed':
        return 'サーバで承認済み・配置済みの盤は送り直せません'
      case 'not_found':
        return '盤が見つかりません'
      case 'not_paired':
        return 'spindle と pair していません。spindle-agent pair を実行してください'
      default:
        return e.message
    }
  }
  return e instanceof Error ? e.message : String(e)
}
