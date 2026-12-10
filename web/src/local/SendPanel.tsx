// 真ん中の列の「サーバへの送信」: 開いている盤の送信の状態・サーバでの状態・失敗の理由と次の操作
// （「続きから送る」「ログインして続ける」「送り直す」「もう一度試す」）と、承認待ちの件への「下書きを送り直す」。
// 送信の操作そのもの（待ち行列・ログインの小窓）は App が持ち、ここは actions を呼ぶだけ

import { useState } from 'react'
import { ApiError } from '../api/client'
import { sendDraft, trashDisc, type DiscSummary, type SendView } from './api'
import { isAccessLogin, isToolMissing } from './lib/accessLogin'
import {
  KEEP_NOTE,
  canResumePaused,
  canSendDraft,
  discSendLine,
  sendErrorMessage,
  sendFailureView,
  serverOwned,
  type FailureAction,
} from './lib/send'
import { canTrashFromMac, trashConfirm } from './lib/trash'

export interface SendActions {
  /** 送ったことの無い盤を送る */
  send: (ids: string[]) => Promise<void>
  /** 止めた・失敗した盤を続きから（`ids` が無ければ止まった待ち行列と止めた盤のすべて） */
  resume: (ids?: string[]) => Promise<void>
  /** 新しい件として送り直す（サーバで破棄・照合の不一致） */
  resend: (ids: string[]) => Promise<void>
  /**
   * Cloudflare のログインの小窓を出し、済んだら `then` を行う。`after` は小窓に出す「済んだら何をするか」、
   * `toolMissing` は cloudflared が見つからない（入れ方を出す）
   */
  login: (after: string, then: () => Promise<void>, toolMissing?: boolean) => void
}

export interface SendPanelProps {
  summary: DiscSummary
  view: SendView | null
  actions: SendActions
  /** 下書きにまだ保存していない変更がある（保存が済むまで下書きを送らない） */
  draftUnsaved: boolean
  /** 下書きの送り直しが断られた（サーバで編集済み等）ので盤を取り直す */
  onReload: () => void
  /** 削除待ちが保持される日数（「Mac からも消す」の確認に出す） */
  retentionDays: number
  /** 「Mac からも消す」で盤が削除待ちへ移った（一覧と削除待ちを取り直す） */
  onTrashed: () => void
}

type Busy = FailureAction | 'draft' | 'trash' | null

export function SendPanel({ summary, view, actions, draftUnsaved, onReload, retentionDays, onTrashed }: SendPanelProps) {
  const [busy, setBusy] = useState<Busy>(null)
  const [message, setMessage] = useState<{ kind: 'info' | 'error'; text: string } | null>(null)
  const s = summary.send
  if (summary.state !== 'done' || s == null) return null
  const id = summary.id

  const run = async (kind: Busy, f: () => Promise<string | null>) => {
    setBusy(kind)
    setMessage(null)
    try {
      const text = await f()
      if (text != null) setMessage({ kind: 'info', text })
    } catch (e) {
      setMessage({ kind: 'error', text: sendErrorMessage(e) })
    } finally {
      setBusy(null)
    }
  }

  const doAction = (a: FailureAction) => {
    switch (a) {
      case '続きから送る':
      case 'もう一度試す':
        void run(a, async () => {
          await actions.resume([id])
          return null
        })
        break
      case 'ログインして続ける':
        actions.login('送信を続けます', () => actions.resume([id]))
        break
      case '送り直す':
        void run(a, async () => {
          await actions.resend([id])
          return null
        })
        break
    }
  }

  /**
   * 下書きを送る。ログインが要れば小窓を出し、済んだらもう一度これを行う（結果の文・409 の扱いはどちらも同じ。
   * cloudflared が無ければ小窓に入れ方を出す）
   */
  const attemptDraft = async (): Promise<string | null> => {
    try {
      await sendDraft(id)
      return '下書きをサーバへ送りました'
    } catch (e) {
      if (isAccessLogin(e)) {
        actions.login('下書きを送ります', () => run('draft', attemptDraft), isToolMissing(e))
        return null
      }
      // サーバで編集済み・承認待ちでない等: 盤を取り直して今の状態を出す
      if (e instanceof ApiError && e.status === 409) onReload()
      throw e
    }
  }
  const doSendDraft = () => void run('draft', attemptDraft)
  const doTrash = () => {
    if (!window.confirm(trashConfirm(retentionDays))) return
    void run('trash', async () => {
      await trashDisc(id)
      onTrashed()
      return null
    })
  }

  const failure = sendFailureView(s)
  const line = discSendLine(summary, view)
  const discarded = s.phase === 'sent' && s.can_resend
  const showDraftSend = canSendDraft(s)
  return (
    <section className="send-box" aria-label="サーバへの送信">
      <div className="sect-head">
        <h3>サーバへの送信</h3>
        {line != null && <span className={failure != null ? 'note warn' : 'note'}>{line}</span>}
      </div>
      {failure != null && (
        <div className="row">
          {failure.action != null && (
            <button type="button" disabled={busy != null} onClick={() => doAction(failure.action!)}>
              {busy === failure.action ? '始めています…' : failure.action}
            </button>
          )}
          {failure.action === 'もう一度試す' && (
            <span className="note">サーバの Library から同じ盤を外した後に試せます</span>
          )}
          <span className="note">{KEEP_NOTE}</span>
        </div>
      )}
      {canResumePaused(s) && (
        <div className="row">
          <button type="button" disabled={busy != null} onClick={() => doAction('続きから送る')}>
            {busy === '続きから送る' ? '始めています…' : '続きから送る'}
          </button>
        </div>
      )}
      {discarded && (
        <div className="row">
          <button type="button" disabled={busy != null} onClick={() => doAction('送り直す')}>
            {busy === '送り直す' ? '始めています…' : '送り直す'}
          </button>
          <span className="note">新しい件としてサーバの Inbox に入れ直します</span>
        </div>
      )}
      {canTrashFromMac(s) && (
        <div className="row">
          <button type="button" disabled={busy != null} onClick={doTrash}>
            {busy === 'trash' ? '移しています…' : 'Mac からも消す'}
          </button>
          <span className="note">サーバで破棄された盤を Mac の削除待ちに移します（保持期間のあいだは戻せます）</span>
        </div>
      )}
      {s.server_edited && s.server_state === 'pending_approval' && (
        <p className="message warn">サーバで編集済み（Mac の下書きは送れません。直すときはサーバの Inbox で直してください）</p>
      )}
      {showDraftSend && (
        <div className="row">
          <button type="button" disabled={busy != null || draftUnsaved} onClick={doSendDraft}>
            {busy === 'draft' ? '送っています…' : '下書きを送り直す'}
          </button>
          <span className="note">
            {draftUnsaved ? '下書きを保存してから送れます' : '送った後に直した下書きを、サーバの承認待ちの件へ送ります'}
          </span>
        </div>
      )}
      {serverOwned(s) && (
        <p className="note">サーバで承認済みのため、Mac では下書きを直せません（Library の一括編集で直してください）</p>
      )}
      {message && <p className={message.kind === 'error' ? 'message error' : 'message'}>{message.text}</p>}
    </section>
  )
}
