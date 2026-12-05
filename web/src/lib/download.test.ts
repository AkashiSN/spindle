import { describe, expect, it } from 'vitest'
import {
  BITRATES,
  downloadBlocked,
  expiryLabel,
  itemLabel,
  itemStatus,
  previewBlocked,
  previewKey,
  previewSummary,
  previewWarning,
  settleAutoDownload,
  staleApplies,
} from './download'

describe('BITRATES', () => {
  it('既定と許可リストは Global Constraints の値', () => {
    expect(BITRATES.aac).toEqual({ def: 256, options: [128, 192, 256, 320] })
    expect(BITRATES.opus).toEqual({ def: 160, options: [96, 128, 160, 192, 256] })
    expect(BITRATES.mp3).toEqual({ def: 320, options: [128, 192, 256, 320] })
  })
})

describe('settleAutoDownload', () => {
  const done = { id: 7, state: 'done' }
  it('done・このタブで始めた・見えている・未決なら 1 度だけ落とす', () => {
    const settled = new Set<number>()
    expect(settleAutoDownload(done, new Set([7]), true, settled)).toBe(true)
    expect(settled.has(7)).toBe(true)
    // 続く一覧の引き直しでは二度落とさない
    expect(settleAutoDownload(done, new Set([7]), true, settled)).toBe(false)
  })
  it('見えていないときに done を見たら、後で見えても自動では落とさない', () => {
    const settled = new Set<number>()
    expect(settleAutoDownload(done, new Set([7]), false, settled)).toBe(false)
    expect(settled.has(7)).toBe(true)
    // 直後の一覧の引き直し・タブが見えるようになってからの引き直し
    expect(settleAutoDownload(done, new Set([7]), true, settled)).toBe(false)
  })
  it('SSE を取りこぼしても、見えているときの一覧の引き直しで 1 度だけ落とす', () => {
    const settled = new Set<number>()
    // 実行中の通知は見えていなくても何も決めない
    expect(settleAutoDownload({ id: 7, state: 'running' }, new Set([7]), false, settled)).toBe(false)
    expect(settled.size).toBe(0)
    expect(settleAutoDownload(done, new Set([7]), true, settled)).toBe(true)
    expect(settleAutoDownload(done, new Set([7]), true, settled)).toBe(false)
  })
  it('このタブで始めていない・done でないものは落とさず、決めもしない', () => {
    const settled = new Set<number>()
    expect(settleAutoDownload({ id: 8, state: 'done' }, new Set([7]), true, settled)).toBe(false)
    expect(settleAutoDownload({ id: 7, state: 'failed' }, new Set([7]), true, settled)).toBe(false)
    expect(settled.size).toBe(0)
  })
  it('手で落としたもの（決め済み）は自動で落とさない', () => {
    expect(settleAutoDownload(done, new Set([7]), true, new Set([7]))).toBe(false)
  })
})

describe('previewWarning', () => {
  it('非可逆からの再変換が無ければ null', () => {
    expect(previewWarning({ lossy_to_lossy: 0 })).toBeNull()
  })
  it('件数つきで注意を出す', () => {
    expect(previewWarning({ lossy_to_lossy: 5 })).toBe('5 曲は非可逆からの再変換で音質が落ちます')
  })
})

describe('itemLabel', () => {
  it('ビットレートのある形式は kbps を添える', () => {
    expect(itemLabel({ format: 'mp3', bitrate: 320, tracks: 40 })).toBe('MP3 320k · 40 曲')
    expect(itemLabel({ format: 'opus', bitrate: 160, tracks: 2 })).toBe('Opus 160k · 2 曲')
  })
  it('FLAC / WAV は形式と曲数だけ', () => {
    expect(itemLabel({ format: 'flac', bitrate: null, tracks: 8 })).toBe('FLAC · 8 曲')
    expect(itemLabel({ format: 'wav', bitrate: null, tracks: 3 })).toBe('WAV · 3 曲')
  })
})

describe('previewSummary', () => {
  it('選択の曲数・内訳・見込みサイズ', () => {
    expect(
      previewSummary({ total: 41, copy: 28, transcode: 12, missing: 1, estimated_bytes: 1288490189 }),
    ).toBe('選択 41 曲: 原本のまま 28 曲 / 変換 12 曲　見込み 1.2 GB')
  })
})

const pv = {
  total: 10,
  missing: 0,
  max_tracks: 100,
  max_bytes: 53687091200,
  over_limit: null as 'tracks' | 'bytes' | null,
}

describe('previewBlocked', () => {
  it('上限内で落とせる曲があれば null', () => {
    expect(previewBlocked(pv)).toBeNull()
  })
  it('曲数の上限超え', () => {
    expect(previewBlocked({ ...pv, over_limit: 'tracks' })).toBe('曲数が上限（100 曲）を超えています。選択を絞ってください')
  })
  it('見込みサイズの上限超え', () => {
    expect(previewBlocked({ ...pv, over_limit: 'bytes' })).toBe(
      '見込みサイズが上限（50.0 GB）を超えています。選択を絞るか形式を変えてください',
    )
  })
  it('全部見つからなければ落とせない', () => {
    expect(previewBlocked({ ...pv, missing: 10 })).toBe('落とせる曲がありません（すべて見つからない）')
  })
})

describe('itemStatus', () => {
  const base = { done: null, total: null, bytes: null, expires_at: null, available: false, error: null }
  const now = new Date(2026, 11, 5, 10, 0).getTime() / 1000
  it('待ち・実行中は進捗', () => {
    expect(itemStatus({ ...base, state: 'queued' }, now)).toBe('待ち')
    expect(itemStatus({ ...base, state: 'running', done: 12, total: 40 }, now)).toBe('準備中 12 / 40')
    expect(itemStatus({ ...base, state: 'running' }, now)).toBe('準備中')
  })
  it('準備完了は大きさと期限', () => {
    const exp = new Date(2026, 11, 6, 14, 2).getTime() / 1000
    expect(
      itemStatus({ ...base, state: 'done', bytes: 327155712, expires_at: exp, available: true }, now),
    ).toBe('準備完了 · 312.0 MB · 明日 14:02 まで')
  })
  it('完了でも取れないものは期限切れ', () => {
    expect(itemStatus({ ...base, state: 'done' }, now)).toBe('期限切れ')
  })
  it('失敗は理由、取り消しはそのまま', () => {
    expect(itemStatus({ ...base, state: 'failed', error: '空き容量が足りません' }, now)).toBe(
      '失敗: 空き容量が足りません',
    )
    expect(itemStatus({ ...base, state: 'failed' }, now)).toBe('失敗')
    expect(itemStatus({ ...base, state: 'cancelled' }, now)).toBe('取り消した')
  })
})

describe('expiryLabel', () => {
  const now = new Date(2026, 11, 5, 10, 0).getTime() / 1000
  it('今日・明日・それ以降', () => {
    expect(expiryLabel(new Date(2026, 11, 5, 23, 5).getTime() / 1000, now)).toBe('今日 23:05 まで')
    expect(expiryLabel(new Date(2026, 11, 6, 9, 0).getTime() / 1000, now)).toBe('明日 09:00 まで')
    expect(expiryLabel(new Date(2026, 11, 8, 9, 0).getTime() / 1000, now)).toBe('12/8 09:00 まで')
  })
})

describe('downloadBlocked', () => {
  const base = { stale: false, previewing: false, previewError: null, preview: pv }
  it('preview が済んで上限内なら止めない', () => {
    expect(downloadBlocked(base)).toBeNull()
  })
  it('古い・引き中・未取得・失敗・上限超えは止める', () => {
    expect(downloadBlocked({ ...base, stale: true })).toBe('プレビューが古くなりました。③ でプレビューし直す')
    expect(downloadBlocked({ ...base, previewing: true, preview: null })).toBe('プレビュー中…')
    expect(downloadBlocked({ ...base, preview: null })).toBe('③ のプレビューが済むと押せる')
    expect(downloadBlocked({ ...base, preview: null, previewError: 'x' })).toBe('③ のプレビューに失敗した')
    expect(downloadBlocked({ ...base, preview: { ...pv, over_limit: 'tracks' } })).toContain('曲数が上限')
  })
})

describe('staleApplies', () => {
  const sel = { ids: [1, 2] }
  const k = previewKey(sel, 'mp3', 320)

  it('断られた組と同じなら古いまま', () => {
    expect(staleApplies(k, previewKey({ ids: [1, 2] }, 'mp3', 320))).toBe(true)
  })

  it('断られていなければ古くない', () => {
    expect(staleApplies(null, k)).toBe(false)
  })

  it('選択・形式・ビットレートが変われば外れる', () => {
    expect(staleApplies(k, previewKey({ ids: [1, 2, 3] }, 'mp3', 320))).toBe(false)
    expect(staleApplies(k, previewKey(sel, 'aac', 256))).toBe(false)
    expect(staleApplies(k, previewKey(sel, 'mp3', 256))).toBe(false)
    expect(staleApplies(k, previewKey(null, 'mp3', 320))).toBe(false)
  })
})
