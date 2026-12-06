import { describe, expect, it } from 'vitest'
import {
  BITRATES,
  downloadBlocked,
  expiryLabel,
  dayTime,
  itemLabel,
  itemRemovable,
  itemStatus,
  receivedPending,
  previewBlocked,
  previewKey,
  embedsCover,
  previewSummary,
  previewWarning,
  settleAutoDownload,
  staleApplies,
  hiddenSince,
  finishedAtMono,
} from './download'

describe('BITRATES', () => {
  it('既定と許可リストは Global Constraints の値', () => {
    expect(BITRATES.aac).toEqual({ def: 256, options: [128, 192, 256, 320] })
    expect(BITRATES.opus).toEqual({ def: 160, options: [96, 128, 160, 192, 256] })
    expect(BITRATES.mp3).toEqual({ def: 320, options: [128, 192, 256, 320] })
  })
})

describe('hiddenSince / finishedAtMono', () => {
  it('完了の少し前から今までに見えていない区間があれば見ていなかったとみなす', () => {
    const spans = [{ from: 100_000, to: 200_000 }]
    expect(hiddenSince(spans, 150_000, 2000)).toBe(true)
    expect(hiddenSince(spans, 201_000, 2000)).toBe(true) // 誤差の許し
    expect(hiddenSince(spans, 210_000, 2000)).toBe(false) // 戻った後に終わった
    expect(hiddenSince(spans, 90_000, 2000)).toBe(true) // 終わった後に見えなくなった
    expect(hiddenSince([{ from: 100_000, to: null }], 1e12, 2000)).toBe(true) // 今も見えていない
    expect(hiddenSince([], 150_000, 2000)).toBe(false)
  })
  it('サーバの完了時刻を、一覧を受けた時点からの経過で単調時計に直す（壁時計のずれに左右されない）', () => {
    // サーバの今 1100 に一覧を受けたのが performance.now() = 500_000。完了は 1000（100 秒前）
    expect(finishedAtMono(1000, 1100, 500_000)).toBe(400_000)
  })
  it('投入の応答が遅れても、見ていない間の完了を見ていなかったとみなす', () => {
    // 見えていなかった区間 [395 秒, 405 秒]。完了はサーバ時刻 1000、戻ってから一覧を受けたのが 410 秒・サーバ時刻 1010
    const spans = [{ from: 395_000, to: 405_000 }]
    expect(hiddenSince(spans, finishedAtMono(1000, 1010, 410_000), 2000)).toBe(true)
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
  it('組の名前と作った時刻を添える', () => {
    const now = new Date(2026, 11, 6, 15, 0).getTime() / 1000
    const at = new Date(2026, 11, 6, 14, 5).getTime() / 1000
    expect(
      itemLabel({ label: 'A ほか 2 アルバム', format: 'mp3', bitrate: 320, tracks: 12, created_at: at }, now),
    ).toBe('A ほか 2 アルバム · MP3 320k · 12 曲 · 今日 14:05')
    expect(itemLabel({ label: null, format: 'flac', bitrate: null, tracks: 1, created_at: at }, now)).toBe(
      'FLAC · 1 曲 · 今日 14:05',
    )
  })
})

describe('dayTime', () => {
  const now = new Date(2026, 11, 6, 10, 0).getTime() / 1000
  it('今日・明日・昨日・それ以外は月日', () => {
    expect(dayTime(new Date(2026, 11, 6, 9, 3).getTime() / 1000, now)).toBe('今日 09:03')
    expect(dayTime(new Date(2026, 11, 7, 23, 59).getTime() / 1000, now)).toBe('明日 23:59')
    expect(dayTime(new Date(2026, 11, 5, 0, 0).getTime() / 1000, now)).toBe('昨日 00:00')
    expect(dayTime(new Date(2026, 11, 1, 8, 0).getTime() / 1000, now)).toBe('12/1 08:00')
  })
})

describe('itemRemovable', () => {
  it('終わった行だけ消せる', () => {
    expect(itemRemovable('done')).toBe(true)
    expect(itemRemovable('failed')).toBe(true)
    expect(itemRemovable('cancelled')).toBe(true)
    expect(itemRemovable('queued')).toBe(false)
    expect(itemRemovable('running')).toBe(false)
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
  it('最後まで送り出したものは受け取り済み', () => {
    const exp = new Date(2026, 11, 6, 14, 2).getTime() / 1000
    expect(
      itemStatus({ ...base, state: 'done', bytes: 1024, expires_at: exp, available: true, received: true }, now),
    ).toBe('受け取り済み · 1.0 KB · 明日 14:02 まで')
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
  const k = previewKey(sel, 'mp3', 320, true)

  it('断られた組と同じなら古いまま', () => {
    expect(staleApplies(k, previewKey({ ids: [1, 2] }, 'mp3', 320, true))).toBe(true)
  })

  it('断られていなければ古くない', () => {
    expect(staleApplies(null, k)).toBe(false)
  })

  it('選択・形式・ビットレート・カバー画像が変われば外れる', () => {
    expect(staleApplies(k, previewKey({ ids: [1, 2, 3] }, 'mp3', 320, true))).toBe(false)
    expect(staleApplies(k, previewKey(sel, 'aac', 256, true))).toBe(false)
    expect(staleApplies(k, previewKey(sel, 'mp3', 256, true))).toBe(false)
    expect(staleApplies(k, previewKey(null, 'mp3', 320, true))).toBe(false)
    expect(staleApplies(k, previewKey(sel, 'mp3', 320, false))).toBe(false)
  })
})

describe('embedsCover', () => {
  it('WAV だけ埋めない', () => {
    expect(embedsCover('wav')).toBe(false)
    for (const f of ['flac', 'aac', 'opus', 'mp3'] as const) expect(embedsCover(f)).toBe(true)
  })
})

describe('receivedPending', () => {
  const it0 = { available: true, received: false }
  it('見張っている行で受け取り済みでなければ待つ', () => {
    expect(receivedPending(it0, true)).toBe(true)
  })
  it('見張っていない・受け取り済み・取れないなら待たない', () => {
    expect(receivedPending(it0, false)).toBe(false)
    expect(receivedPending({ available: true, received: true }, true)).toBe(false)
    expect(receivedPending({ available: false, received: false }, true)).toBe(false)
  })
})
