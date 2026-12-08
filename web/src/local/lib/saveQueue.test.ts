import { describe, expect, it } from 'vitest'
import { planLeave, SaveQueues } from './saveQueue'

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
