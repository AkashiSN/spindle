import { describe, expect, it } from 'vitest'
import { epochCurrent, newerRev, planLeave, SaveQueues } from './saveQueue'

function deferred<T>() {
  let resolve!: (v: T) => void
  const promise = new Promise<T>((res) => {
    resolve = res
  })
  return { promise, resolve }
}

/** 列の then を流し切る */
const settle = () => new Promise((r) => setTimeout(r, 0))

describe('planLeave', () => {
  it('送信中の保存が無ければ今の rev', () => {
    expect(planLeave(5, [])).toEqual({ baseRev: 5, drop: [] })
  })

  it('送信中の保存（base N）があれば N+1', () => {
    expect(planLeave(5, [{ state: 'sent', dropped: false }])).toEqual({ baseRev: 6, drop: [] })
  })

  it('まだ送っていない保存は捨てる（版には数えない）', () => {
    expect(
      planLeave(5, [
        { state: 'sent', dropped: false },
        { state: 'queued', dropped: false },
        { state: 'queued', dropped: true },
      ]),
    ).toEqual({ baseRev: 6, drop: [1] })
  })
})

describe('SaveQueues', () => {
  it('A の保存の応答待ちに B を確定して閉じると、B を base N+1 で今送る', async () => {
    const q = new SaveQueues()
    let rev = 7
    const a = deferred<void>()
    const sent: Array<{ content: string; base: number }> = []
    q.enqueue('d', async () => {
      sent.push({ content: 'A', base: rev })
      await a.promise
      rev += 1
    })
    await settle()
    expect(sent).toEqual([{ content: 'A', base: 7 }])
    // B は 1 秒の待ちの前に閉じられた（通常の保存は並んでいない）
    q.sendNow('d', rev, async (base) => {
      sent.push({ content: 'B', base })
    })
    expect(sent[1]).toEqual({ content: 'B', base: 8 })
    a.resolve()
    await settle()
    expect(q.slots('d')).toEqual([])
  })

  it('送信中の保存が無ければ今の rev で送る', async () => {
    const q = new SaveQueues()
    let base = -1
    q.sendNow('d', 3, async (b) => {
      base = b
    })
    expect(base).toBe(3)
    await settle()
    expect(q.slots('d')).toEqual([])
  })

  it('並んでいてまだ送っていない保存は、閉じるときの保存に置き換わる', async () => {
    const q = new SaveQueues()
    const a = deferred<void>()
    const ran: string[] = []
    q.enqueue('d', async () => {
      ran.push('A')
      await a.promise
    })
    let dropped = 0
    q.enqueue(
      'd',
      async () => {
        ran.push('B')
      },
      () => {
        dropped += 1
      },
    )
    await settle()
    let base = -1
    q.sendNow('d', 10, async (b) => {
      ran.push('C')
      base = b
    })
    expect(base).toBe(11)
    a.resolve()
    await settle()
    expect(ran).toEqual(['A', 'C'])
    expect(dropped).toBe(1)
    expect(q.slots('d')).toEqual([])
  })

  it('閉じるときの保存の後に並んだ保存は、その送信が終わってから送る', async () => {
    const q = new SaveQueues()
    const c = deferred<void>()
    const ran: string[] = []
    q.sendNow('d', 1, async () => {
      ran.push('C')
      await c.promise
    })
    q.enqueue('d', async () => {
      ran.push('D')
    })
    await settle()
    expect(ran).toEqual(['C'])
    c.resolve()
    await settle()
    expect(ran).toEqual(['C', 'D'])
  })
})

describe('newerRev', () => {
  it('小さい rev で巻き戻さない', () => {
    expect(newerRev(9, 8)).toBe(9)
    expect(newerRev(8, 9)).toBe(9)
  })

  it('A（base N）と閉じるときの B（base N+1）の応答が B→A の順に返っても rev は N+2 のまま、次の保存は base N+2', async () => {
    const q = new SaveQueues()
    const N = 4
    let rev = N
    const a = deferred<number>()
    const b = deferred<number>()
    const bases: Record<string, number> = {}
    q.enqueue('d', async () => {
      bases.A = rev
      // 画面と同じく、応答を受けてから今の rev と比べる
      const saved = await a.promise
      rev = newerRev(rev, saved)
    })
    await settle()
    q.sendNow('d', rev, async (base) => {
      bases.B = base
      // 画面と同じく、応答を受けてから今の rev と比べる
      const saved = await b.promise
      rev = newerRev(rev, saved)
    })
    q.enqueue('d', async () => {
      bases.C = rev
    })
    // サーバでは A→B の順に通った（A は N+1、B は N+2）。応答は B が先
    b.resolve(N + 2)
    await settle()
    expect(rev).toBe(N + 2)
    a.resolve(N + 1)
    await settle()
    expect(rev).toBe(N + 2)
    expect(bases).toEqual({ A: N, B: N + 1, C: N + 2 })
  })

  it('並べた後に世代が進んだ保存は、送る番が来ても送らない（読み取りだけで捨てた変更が差し戻しの後に通らない）', async () => {
    const q = new SaveQueues()
    const a = deferred<void>()
    const sent: string[] = []
    let dropped = 0
    // 保存 A はエージェントで通ったが応答が遅れている
    q.enqueue('d', async () => {
      sent.push('A')
      await a.promise
    })
    await settle()
    // 利用者が B を確定し、1 秒後に並ぶ
    q.enqueue(
      'd',
      async () => {
        sent.push('B')
      },
      () => {
        dropped += 1
      },
    )
    // 承認済みを取り直した: 読み取りだけになり、保存していない変更を捨てて世代を進める
    q.bumpEpoch('d')
    // サーバで差し戻され、承認待ちに戻った後で A の応答が返る
    a.resolve()
    await settle()
    await settle()
    expect(sent).toEqual(['A'])
    expect(dropped).toBe(1)
    expect(q.slots('d')).toEqual([])
    // 世代が進んだ後に並べた保存は送る
    q.enqueue('d', async () => {
      sent.push('C')
    })
    await settle()
    expect(sent).toEqual(['A', 'C'])
  })

  it('保存を断った job の中で世代を進めると、後ろに並んだ保存は送らない', async () => {
    const q = new SaveQueues()
    const a = deferred<void>()
    const sent: string[] = []
    let dropped = 0
    // 保存 A の応答が遅れている間に B が並ぶ
    q.enqueue('d', async () => {
      sent.push('A')
      await a.promise
      // A は server_owned / sent で断られた: 拒否の受け手（onRefused）が同期で世代を進める
      q.bumpEpoch('d')
    })
    await settle()
    q.enqueue(
      'd',
      async () => {
        sent.push('B')
      },
      () => {
        dropped += 1
      },
    )
    // React の effect を待たずに、A の完了からそのまま B の番に進む
    a.resolve()
    await settle()
    await settle()
    expect(sent).toEqual(['A'])
    expect(dropped).toBe(1)
  })

  it('世代は盤ごと', () => {
    const q = new SaveQueues()
    q.bumpEpoch('d')
    expect(q.epoch('d')).toBe(1)
    expect(q.epoch('e')).toBe(0)
    expect(epochCurrent(0, 1)).toBe(false)
    expect(epochCurrent(1, 1)).toBe(true)
  })
})
