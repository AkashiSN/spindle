import { describe, expect, test } from 'vitest'
import type { SendSummary } from '../api'
import { canTrashFromMac, daysLeft, libraryCheckNote, trashConfirm, trashLine, trashReasonLabel } from './trash'

function summary(p: Partial<SendSummary> = {}): SendSummary {
  return {
    phase: 'sent',
    failure: null,
    server_state: 'placed',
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

describe('trash', () => {
  test('trashReasonLabel', () => {
    expect(trashReasonLabel('placed')).toBe('Library に配置済み')
    expect(trashReasonLabel('already_placed')).toBe('同じ音声の盤が Library にあります')
    expect(trashReasonLabel('discarded')).toBe('サーバで破棄（Mac からも消す）')
  })

  test('daysLeft rounds up and floors at 0', () => {
    expect(daysLeft(86400 * 2 + 1, 0)).toBe(3)
    expect(daysLeft(100, 100)).toBe(0)
    expect(daysLeft(100, 200)).toBe(0)
  })

  test('trashLine', () => {
    expect(trashLine(86400 * 3, 0)).toBe('Mac から消す予定（残り 3 日）')
    expect(trashLine(0, 0)).toBe('Mac から消す予定（まもなく消えます）')
  })

  test('canTrashFromMac only for discarded and idle', () => {
    expect(canTrashFromMac(summary({ server_state: 'discarded' }))).toBe(true)
    expect(canTrashFromMac(summary({ server_state: 'discarded', phase: 'queued' }))).toBe(false)
    expect(canTrashFromMac(summary({ server_state: 'discarded', phase: 'sending' }))).toBe(false)
    expect(canTrashFromMac(summary({ server_state: 'discarded', phase: 'publishing' }))).toBe(false)
    expect(canTrashFromMac(summary({ server_state: 'placed' }))).toBe(false)
    expect(canTrashFromMac(null)).toBe(false)
  })

  test('libraryCheckNote', () => {
    expect(libraryCheckNote(summary({ library_check: 'unconfirmed' }))).toBe(
      'Library の実ファイルで確かめられないため、Mac に残しています',
    )
    expect(libraryCheckNote(summary({ library_check: 'absent' }))).toBe(
      'Library に同じ音声が見つからないため、Mac に残しています',
    )
    expect(libraryCheckNote(summary({ library_check: null }))).toBeNull()
    expect(libraryCheckNote(summary({ server_state: 'pending_approval', library_check: 'unconfirmed' }))).toBeNull()
    expect(libraryCheckNote(null)).toBeNull()
    expect(
      libraryCheckNote(
        summary({
          server_state: 'discarded',
          phase: 'failed',
          failure: { kind: 'already_placed', message: 'x' },
          library_check: 'absent',
        }),
      ),
    ).toBe('Library に同じ音声が見つからないため、Mac に残しています')
  })

  test('trashConfirm', () => {
    expect(trashConfirm(7)).toContain('7 日後に消えます')
  })
})
