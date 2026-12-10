import { describe, expect, it } from 'vitest'
import { ApiError } from '../../api/client'
import type { DiscSummary, RipState, SendSummary, SendView } from '../api'
import {
  bandSendSummary,
  canResumePaused,
  canSendDraft,
  discBadgeLabel,
  discSendLine,
  draftFormKey,
  failureView,
  formatEta,
  formatSpeed,
  isVerifying,
  planSend,
  publishedOnce,
  selectAllState,
  selectableForSend,
  sendErrorMessage,
  sendFailureView,
  sendStateLabel,
  serverOwned,
  serverStateLabel,
  shouldOpenLogin,
} from './send'

function summary(p: Partial<SendSummary> = {}): SendSummary {
  return {
    phase: 'sent',
    failure: null,
    server_state: 'pending_approval',
    bytes_sent: 0,
    bytes_total: 100,
    draft_dirty: false,
    server_edited: false,
    can_resend: false,
    record_gone: false,
    published: true,
    library_check: null,
    ...p,
  }
}

function disc(id: string, state: RipState = 'done', send: SendSummary | null = null): DiscSummary {
  return {
    id,
    rip_id: 'r',
    created_at: 1,
    state,
    error: null,
    verdict: null,
    album: 'A',
    album_artist: 'B',
    track_count: 3,
    bytes: 100,
    send,
  }
}

function view(p: Partial<SendView> = {}): SendView {
  return {
    active: null,
    queued: [],
    done_in_run: 0,
    total_in_run: 0,
    bytes_sent: 0,
    bytes_total: 0,
    bytes_per_sec: null,
    eta_secs: null,
    blocked: null,
    ...p,
  }
}

describe('serverStateLabel', () => {
  it('固定の文言', () => {
    expect(serverStateLabel('receiving')).toBe('サーバで受信中')
    expect(serverStateLabel('pending_approval')).toBe('サーバの Inbox で承認待ち')
    expect(serverStateLabel('approved')).toBe('サーバで承認済み（配置待ち）')
    expect(serverStateLabel('placed')).toBe('Library に配置済み')
    expect(serverStateLabel('discarded')).toBe('サーバで破棄')
    expect(serverStateLabel('unconfirmed')).toBe('サーバで確かめられません（配置済みか破棄かが分かりません）')
    expect(serverStateLabel('unknown')).toBe('サーバに記録がありません')
  })
})

describe('sendStateLabel', () => {
  it('記録が整理された後も最後の状態に注記を添える', () => {
    expect(sendStateLabel(summary({ server_state: 'placed', record_gone: true }))).toBe(
      'Library に配置済み（サーバの記録は整理済み）',
    )
  })
  it('ほかは serverStateLabel', () => {
    expect(sendStateLabel(summary({ server_state: 'discarded' }))).toBe('サーバで破棄')
  })
  it('サーバの状態をまだ知らなければ null', () => {
    expect(sendStateLabel(summary({ server_state: null }))).toBeNull()
  })
})

describe('failureView', () => {
  it('理由と次の操作', () => {
    expect(failureView({ kind: 'network', message: 'x' })).toEqual({ text: '回線が切れました', action: '続きから送る' })
    expect(failureView({ kind: 'access_login', message: 'x' })).toEqual({
      text: 'ログインの期限が切れました',
      action: 'ログインして続ける',
    })
    expect(failureView({ kind: 'verify_mismatch', message: 'x' })).toEqual({
      text: 'サーバでの照合が一致しませんでした',
      action: '送り直す',
    })
    expect(failureView({ kind: 'no_space', message: 'x' })).toEqual({
      text: 'サーバの空き容量が足りません',
      action: '続きから送る',
    })
    expect(failureView({ kind: 'not_paired', message: 'x' })).toEqual({ text: 'spindle と pair していません', action: null })
  })
  it('サーバの失敗・食い違いは本文の文', () => {
    expect(failureView({ kind: 'server', message: 'サーバが 500 を返しました' })).toEqual({
      text: 'サーバが 500 を返しました',
      action: '続きから送る',
    })
    expect(failureView({ kind: 'conflict', message: '世代が変わりました' }).text).toBe('世代が変わりました')
  })
  it('サーバが同じ盤を持っていると断った失敗は「続きから送る」を出さず、試し直す操作だけ出す', () => {
    const m = '同じ音声の盤がもう Library にあります（サーバで取り込み済みなど）'
    expect(failureView({ kind: 'already_placed', message: m })).toEqual({ text: m, action: 'もう一度試す' })
  })
})

describe('formatSpeed / formatEta', () => {
  it('速度', () => {
    expect(formatSpeed(null)).toBe('—')
    expect(formatSpeed(1258291)).toBe('1.2 MB/秒')
    expect(formatSpeed(512)).toBe('512 B/秒')
    expect(formatSpeed(2048)).toBe('2.0 KB/秒')
  })
  it('残り時間の境界', () => {
    expect(formatEta(null)).toBe('—')
    expect(formatEta(0)).toBe('残り 1 分未満')
    expect(formatEta(59)).toBe('残り 1 分未満')
    expect(formatEta(60)).toBe('残り 約 1 分')
    expect(formatEta(180)).toBe('残り 約 3 分')
    expect(formatEta(3900)).toBe('残り 約 1 時間 5 分')
    expect(formatEta(3600)).toBe('残り 約 1 時間')
  })
})

describe('bandSendSummary', () => {
  it('動いていなければ null', () => {
    expect(bandSendSummary(view())).toBeNull()
  })
  it('送信中の枚数・速度・残り時間', () => {
    expect(
      bandSendSummary(
        view({ active: 'a', queued: ['b', 'c', 'd'], done_in_run: 1, total_in_run: 5, bytes_per_sec: 1258291, eta_secs: 180 }),
      ),
    ).toBe('送信中 2/5 枚 · 1.2 MB/秒 · 残り 約 3 分')
  })
  it('速度がまだ無ければ枚数だけ', () => {
    expect(bandSendSummary(view({ active: 'a', total_in_run: 1 }))).toBe('送信中 1/1 枚')
  })
  it('照合を待つ間は失敗ではなく照合中', () => {
    expect(bandSendSummary(view({ active: 'a', total_in_run: 1, bytes_per_sec: 10 }), { verifying: true })).toBe(
      '送信中 1/1 枚 · サーバで照合中',
    )
  })
  it('ログイン待ちで止まっていればそう言う', () => {
    const s = bandSendSummary(view({ queued: ['a', 'b'], total_in_run: 2, blocked: 'access_login' }))
    expect(s).toContain('ログインが必要です')
  })
})

describe('isVerifying / discSendLine', () => {
  it('全部届いて照合を待つ間', () => {
    const s = summary({ phase: 'sending', server_state: 'receiving', bytes_sent: 100, bytes_total: 100 })
    expect(isVerifying(s)).toBe(true)
    expect(discSendLine(disc('a', 'done', s), null)).toBe('サーバで照合中')
    expect(isVerifying(summary({ phase: 'sending', server_state: 'receiving', bytes_sent: 50 }))).toBe(false)
  })
  it('送っている盤は速度と残り時間', () => {
    const d = disc('a', 'done', summary({ phase: 'sending', server_state: null }))
    expect(discSendLine(d, view({ active: 'a', bytes_per_sec: 2048, eta_secs: 30 }))).toBe('送信中 · 2.0 KB/秒 · 残り 1 分未満')
  })
  it('失敗・止めたは理由', () => {
    const f = disc('a', 'done', summary({ phase: 'failed', failure: { kind: 'network', message: '' } }))
    expect(discSendLine(f, null)).toBe('回線が切れました')
    expect(discSendLine(disc('a', 'done', summary({ phase: 'paused' })), null)).toBe('止めました（続きから送れます）')
  })
  it('送ったことが無ければ null', () => {
    expect(discSendLine(disc('a'), null)).toBeNull()
  })
})

describe('selectableForSend', () => {
  it('取り込み中の盤は選べない', () => {
    expect(selectableForSend(disc('a', 'reading'))).toBe(false)
    expect(selectableForSend(disc('a', 'failed'))).toBe(false)
  })
  it('送ったことが無い・止めた・失敗した盤は選べる', () => {
    expect(selectableForSend(disc('a'))).toBe(true)
    expect(selectableForSend(disc('a', 'done', summary({ phase: 'paused' })))).toBe(true)
    expect(selectableForSend(disc('a', 'done', summary({ phase: 'failed' })))).toBe(true)
  })
  it('送信中・送った盤は選べない', () => {
    expect(selectableForSend(disc('a', 'done', summary({ phase: 'queued' })))).toBe(false)
    expect(selectableForSend(disc('a', 'done', summary({ phase: 'sending' })))).toBe(false)
    expect(selectableForSend(disc('a', 'done', summary({ phase: 'sent' })))).toBe(false)
  })
  it('破棄されて送り直せる盤は選べる', () => {
    expect(selectableForSend(disc('a', 'done', summary({ server_state: 'discarded', can_resend: true })))).toBe(true)
  })
  it('送り直しで積んだ・送っている盤は、前の状態が破棄で can_resend でも選べない', () => {
    for (const phase of ['queued', 'sending', 'publishing'] as const)
      expect(
        selectableForSend(disc('a', 'done', summary({ phase, server_state: 'discarded', can_resend: true }))),
      ).toBe(false)
  })
  it('サーバで承認済み・配置済みの盤は、失敗・停止のままでも選べない（止めた・失敗したより先に見る）', () => {
    for (const server_state of ['approved', 'placed'] as const)
      for (const phase of ['failed', 'paused'] as const)
        expect(selectableForSend(disc('a', 'done', summary({ phase, server_state })))).toBe(false)
    // 送る前の下見で断られた盤（失敗 conflict・最後の状態は配置済み）
    const refused = summary({
      phase: 'failed',
      server_state: 'placed',
      failure: { kind: 'conflict', message: 'サーバで配置済みです' },
    })
    expect(selectableForSend(disc('a', 'done', refused))).toBe(false)
  })
  it('サーバが同じ盤を持っていると断った盤（already_placed）は選べない（「すべて選ぶ」にも入らない）', () => {
    const refused = summary({
      phase: 'failed',
      server_state: null,
      failure: { kind: 'already_placed', message: '同じ音声の盤がもう Library にあります' },
    })
    expect(selectableForSend(disc('a', 'done', refused))).toBe(false)
    expect(selectAllState([disc('a', 'done', refused), disc('b')], new Set(['b']))).toBe('all')
    expect(planSend([disc('a', 'done', refused)], new Set(['a']))).toEqual({ fresh: [], resume: [], resend: [] })
    // 理由は出し、操作は「もう一度試す」（承認済み・配置済みと分かっている盤は操作を出さない）
    expect(sendFailureView(refused)).toEqual({ text: '同じ音声の盤がもう Library にあります', action: 'もう一度試す' })
    const owned = summary({
      phase: 'failed',
      server_state: 'placed',
      failure: { kind: 'already_placed', message: 'サーバで承認済み・配置済みのため送れません' },
    })
    expect(sendFailureView(owned)).toEqual({ text: 'サーバで承認済み・配置済みのため送れません', action: null })
  })
  it('記録が整理された盤は選べない', () => {
    expect(
      selectableForSend(disc('a', 'done', summary({ phase: 'failed', server_state: 'placed', record_gone: true }))),
    ).toBe(false)
  })
})

describe('selectAllState', () => {
  const discs = [disc('a'), disc('b'), disc('c', 'done', summary({ phase: 'sending' })), disc('d', 'reading')]
  it('選べる盤だけで数える', () => {
    expect(selectAllState(discs, new Set())).toBe('none')
    expect(selectAllState(discs, new Set(['a']))).toBe('some')
    expect(selectAllState(discs, new Set(['a', 'b']))).toBe('all')
    // 選べない盤が選ばれていても数えない
    expect(selectAllState(discs, new Set(['c', 'd']))).toBe('none')
    expect(selectAllState(discs, new Set(['a', 'b', 'c']))).toBe('all')
  })
  it('選べる盤が無ければ none', () => {
    expect(selectAllState([disc('c', 'done', summary({ phase: 'sending' }))], new Set(['c']))).toBe('none')
    expect(selectAllState([], new Set())).toBe('none')
  })
})

describe('planSend', () => {
  it('状態ごとに送り方を分け、選べない盤は落とす', () => {
    const discs = [
      disc('new'),
      disc('paused', 'done', summary({ phase: 'paused' })),
      disc('failed', 'done', summary({ phase: 'failed' })),
      disc('gone', 'done', summary({ server_state: 'discarded', can_resend: true })),
      disc('sending', 'done', summary({ phase: 'sending' })),
      disc('unpicked'),
    ]
    expect(planSend(discs, new Set(['new', 'paused', 'failed', 'gone', 'sending']))).toEqual({
      fresh: ['new'],
      resume: ['paused', 'failed'],
      resend: ['gone'],
    })
  })
})

describe('planSend（サーバのもの）', () => {
  it('承認済み・配置済みの失敗・停止の盤は続きからにも入れない', () => {
    const refused = summary({ phase: 'failed', server_state: 'placed', failure: { kind: 'conflict', message: 'x' } })
    const discs = [
      disc('approved', 'done', summary({ phase: 'failed', server_state: 'approved' })),
      disc('placed', 'done', summary({ phase: 'paused', server_state: 'placed' })),
      disc('refused', 'done', refused),
    ]
    expect(planSend(discs, new Set(['approved', 'placed', 'refused']))).toEqual({ fresh: [], resume: [], resend: [] })
  })
})

describe('sendFailureView / canResumePaused', () => {
  const net = { kind: 'network' as const, message: '' }
  it('失敗・停止の盤には理由と次の操作を出す', () => {
    expect(sendFailureView(summary({ phase: 'failed', server_state: 'receiving', failure: net }))).toEqual({
      text: '回線が切れました',
      action: '続きから送る',
    })
    expect(canResumePaused(summary({ phase: 'paused', server_state: 'receiving' }))).toBe(true)
    expect(sendFailureView(summary({ phase: 'sent', failure: net }))).toBeNull()
    expect(sendFailureView(summary({ phase: 'failed', failure: null }))).toBeNull()
  })
  it('承認済み・配置済みの盤には続きから送る操作を出さない（理由は出す）', () => {
    for (const server_state of ['approved', 'placed'] as const) {
      expect(sendFailureView(summary({ phase: 'failed', server_state, failure: net }))).toEqual({
        text: '回線が切れました',
        action: null,
      })
      const refused = summary({ phase: 'failed', server_state, failure: { kind: 'conflict', message: '配置済み' } })
      expect(sendFailureView(refused)).toEqual({ text: '配置済み', action: null })
      expect(canResumePaused(summary({ phase: 'paused', server_state }))).toBe(false)
    }
  })
})

describe('publishedOnce', () => {
  it('一度でも公開された盤だけ候補を選び直せない', () => {
    expect(publishedOnce(null)).toBe(false)
    // 積んだが公開の前に失敗した盤（サーバの状態はまだ無い・受信中）
    expect(publishedOnce(summary({ phase: 'failed', server_state: null, published: false }))).toBe(false)
    expect(publishedOnce(summary({ phase: 'paused', server_state: 'receiving', published: false }))).toBe(false)
    expect(publishedOnce(summary({ phase: 'sent', server_state: 'pending_approval', published: true }))).toBe(true)
  })
})

describe('canSendDraft / serverOwned', () => {
  it('承認待ちで直していてサーバで編集されていなければ送り直せる', () => {
    expect(canSendDraft(summary({ draft_dirty: true }))).toBe(true)
    expect(canSendDraft(summary({ draft_dirty: false }))).toBe(false)
    expect(canSendDraft(summary({ draft_dirty: true, server_edited: true }))).toBe(false)
    expect(canSendDraft(summary({ draft_dirty: true, server_state: 'approved' }))).toBe(false)
    expect(canSendDraft(null)).toBe(false)
  })
  it('承認済み・配置済みはサーバのもの', () => {
    expect(serverOwned(summary({ server_state: 'approved' }))).toBe(true)
    expect(serverOwned(summary({ server_state: 'placed' }))).toBe(true)
    expect(serverOwned(summary({ server_state: 'pending_approval' }))).toBe(false)
    expect(serverOwned(null)).toBe(false)
  })
})

describe('shouldOpenLogin', () => {
  const blocked = view({ queued: ['a'], total_in_run: 1, blocked: 'access_login' })
  it('前から止まっていても、操作の後に access_login が届けば途中の None を見ずに 1 回だけ開く', () => {
    let awaiting = false
    // 画面が前から access_login を持っている（操作の前）
    let r = shouldOpenLogin(blocked, awaiting)
    expect(r.open).toBe(false)
    // 利用者が送り直した。途中の None は届かず、また access_login が届く
    awaiting = true
    r = shouldOpenLogin(blocked, awaiting)
    expect(r).toEqual({ open: true, awaiting: false })
    // 同じ進み具合がまた届いても開き直さない
    r = shouldOpenLogin(blocked, r.awaiting)
    expect(r.open).toBe(false)
  })
  it('操作の無いまま access_login が何度届いても開かない（閉じた後に開き直さない）', () => {
    let awaiting = false
    for (let i = 0; i < 3; i++) {
      const r = shouldOpenLogin(blocked, awaiting)
      expect(r.open).toBe(false)
      awaiting = r.awaiting
    }
  })
  it('止まっていない進み具合では開かず、待ちは保つ', () => {
    expect(shouldOpenLogin(view({ active: 'a', total_in_run: 1 }), true)).toEqual({ open: false, awaiting: true })
    expect(shouldOpenLogin(null, true)).toEqual({ open: false, awaiting: true })
  })
})

describe('draftFormKey', () => {
  it('読み取りだけの切り替え（false → true → false）のたびに変わる', () => {
    const a = draftFormKey('d', false)
    const b = draftFormKey('d', true)
    const c = draftFormKey('d', false)
    expect(b).not.toBe(a)
    expect(c).not.toBe(b)
    expect(draftFormKey('e', false)).not.toBe(a)
  })
})

describe('sendErrorMessage', () => {
  it('コードから文にし、知らないコードは本文', () => {
    expect(sendErrorMessage(new ApiError(409, 'not_done', 'x'))).toBe('取り込みが終わった盤だけ送れます')
    expect(sendErrorMessage(new ApiError(409, 'server_edited', 'サーバで編集済みのため'))).toBe('サーバで編集済みのため')
  })
})

describe('discBadgeLabel', () => {
  it('送ったことが無い盤・取り込み済みでない盤は取り込みの状態', () => {
    expect(discBadgeLabel(disc('a'))).toBe('取り込み済み（未送信）')
    expect(discBadgeLabel(disc('a', 'reading'))).toBe('読み取り中')
    expect(discBadgeLabel(disc('a', 'failed', summary()))).toBe('失敗')
  })
  it('送った盤はサーバでの状態（一覧の「送信済み」と同じ文言）', () => {
    expect(discBadgeLabel(disc('a', 'done', summary()))).toBe('サーバの Inbox で承認待ち')
    expect(discBadgeLabel(disc('a', 'done', summary({ server_state: 'approved' })))).toBe('サーバで承認済み（配置待ち）')
    expect(discBadgeLabel(disc('a', 'done', summary({ server_state: 'placed' })))).toBe('Library に配置済み')
    expect(discBadgeLabel(disc('a', 'done', summary({ server_state: 'discarded', can_resend: true })))).toBe(
      'サーバで破棄',
    )
    expect(discBadgeLabel(disc('a', 'done', summary({ server_state: 'placed', record_gone: true })))).toBe(
      'Library に配置済み（サーバの記録は整理済み）',
    )
    expect(discBadgeLabel(disc('a', 'done', summary({ server_state: null })))).toBe('送信済み')
  })
  it('送っている途中・止めた・失敗した盤', () => {
    expect(discBadgeLabel(disc('a', 'done', summary({ phase: 'queued', server_state: null })))).toBe('送信を待っています')
    expect(discBadgeLabel(disc('a', 'done', summary({ phase: 'sending', server_state: null })))).toBe('送信中')
    expect(
      discBadgeLabel(
        disc('a', 'done', summary({ phase: 'sending', server_state: 'receiving', bytes_sent: 100, bytes_total: 100 })),
      ),
    ).toBe('サーバで照合中')
    expect(discBadgeLabel(disc('a', 'done', summary({ phase: 'publishing' })))).toBe('サーバの Inbox に入れています')
    expect(discBadgeLabel(disc('a', 'done', summary({ phase: 'paused', server_state: 'receiving' })))).toBe('送信を止めました')
    expect(
      discBadgeLabel(disc('a', 'done', summary({ phase: 'failed', failure: { kind: 'network', message: '' } }))),
    ).toBe('送信に失敗しました')
  })
})
