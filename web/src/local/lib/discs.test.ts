import { describe, expect, it } from 'vitest'
import type { DiscSummary, RipState, SendPhase } from '../api'
import {
  discErrorMessage,
  discSections,
  failedLookupKinds,
  lookupFailureNote,
  ripProgressText,
  verdictHeadline,
  verdictMark,
} from './discs'

describe('failedLookupKinds', () => {
  it('照合の結果と吸い出しの記録を合わせて重複を落とす', () => {
    expect(
      failedLookupKinds({ failed_lookups: ['ctdb'] }, { lookup_failures: [{ kind: 'ctdb' }, { kind: 'accuraterip' }] }),
    ).toEqual(['ctdb', 'accuraterip'])
    expect(failedLookupKinds(null, null)).toEqual([])
  })
})

describe('discErrorMessage', () => {
  it('照会の失敗はエージェントの文を添え、結果が前のままと言う', () => {
    expect(discErrorMessage('lookup_failed', 'timeout')).toBe('照会に失敗しました（照合の結果は前のままです）: timeout')
  })
  it('blocked はエージェントの文をそのまま出す', () => {
    expect(discErrorMessage('blocked', '空きが足りません')).toBe('空きが足りません')
  })
  it('盤が違う・盤が無いは次の操作を言う', () => {
    expect(discErrorMessage('different_disc', '')).toContain('この盤を入れて')
    expect(discErrorMessage('no_disc', '')).toContain('盤を入れて')
  })
})

function disc(id: string, state: RipState, phase?: SendPhase): DiscSummary {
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
    bytes: 0,
    send:
      phase == null
        ? null
        : {
            phase,
            failure: null,
            server_state: null,
            bytes_sent: 0,
            bytes_total: 0,
            draft_dirty: false,
            server_edited: false,
            can_resend: false,
            record_gone: false,
            published: false,
            library_check: null,
          },
  }
}

describe('verdictHeadline', () => {
  it('固定の文言', () => {
    expect(verdictHeadline('ok')).toEqual({ text: '✓ 照合 OK — 返却して大丈夫です', tone: 'ok' })
    expect(verdictHeadline('partial_mismatch').text).toBe('一部不一致')
    expect(verdictHeadline('not_in_db').text).toBe('DB に無い（照合できない）')
    expect(verdictHeadline('unverified').text).toBe('未照合（通信に失敗）')
  })
  it('OK 以外は OK の見た目にしない', () => {
    expect(verdictHeadline('unverified').tone).not.toBe('ok')
    expect(verdictHeadline('not_in_db').tone).not.toBe('ok')
    expect(verdictHeadline('partial_mismatch').tone).not.toBe('ok')
  })
})

describe('verdictMark', () => {
  it('一覧の印', () => {
    expect(verdictMark('ok')).toBe('照合 OK')
    expect(verdictMark('partial_mismatch')).toBe('一部不一致')
    expect(verdictMark('not_in_db')).toBe('DB に無い')
    expect(verdictMark('unverified')).toBe('未照合')
    expect(verdictMark(null)).toBe('')
  })
})

describe('discSections', () => {
  it('状態ごとに分け、並びは保つ', () => {
    const s = discSections([
      disc('1', 'reading'),
      disc('2', 'done'),
      disc('3', 'failed'),
      disc('4', 'encoding'),
      disc('5', 'interrupted'),
      disc('6', 'cancelled'),
      disc('7', 'done'),
    ])
    expect(s.ripping.map((d) => d.id)).toEqual(['1', '4'])
    expect(s.unsent.map((d) => d.id)).toEqual(['2', '7'])
    expect(s.failed.map((d) => d.id)).toEqual(['3', '5', '6'])
    expect(s.sent).toEqual([])
  })
  it('送信済みはサーバに届いた盤だけ。止めた・失敗・送信中は未送信に残す', () => {
    const s = discSections([
      disc('1', 'done', 'sent'),
      disc('2', 'done', 'paused'),
      disc('3', 'done', 'failed'),
      disc('4', 'done', 'sending'),
      disc('5', 'done', 'queued'),
      disc('6', 'done'),
    ])
    expect(s.sent.map((d) => d.id)).toEqual(['1'])
    expect(s.unsent.map((d) => d.id)).toEqual(['2', '3', '4', '5', '6'])
  })
})

describe('ripProgressText', () => {
  it('読み取りは曲の位置を添える', () => {
    const p = { phase: 'read' as const, attempt: 1, disc_no: 1, track_no: 3, done: 45, total: 100 }
    expect(ripProgressText(p, 12)).toBe('読み取り 45%（3/12 曲目）')
  })
  it('エンコードは既存の文言のまま', () => {
    const p = { phase: 'encode' as const, attempt: 1, disc_no: 1, track_no: 2, done: 2, total: 3 }
    expect(ripProgressText(p, 3)).toBe('エンコード 66% 2/3 曲')
  })
})

describe('lookupFailureNote', () => {
  it('無ければ null', () => {
    expect(lookupFailureNote([])).toBeNull()
  })
  it('届かなかった手法を名指す', () => {
    expect(lookupFailureNote(['ctdb'])).toBe(
      'CTDB に届きませんでした。回線のよいところで「照合し直す」を押してください',
    )
    expect(lookupFailureNote(['ctdb', 'accuraterip'])).toContain('CTDB と AccurateRip')
  })
})
