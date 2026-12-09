import { describe, expect, it } from 'vitest'
import { Coalescer } from './coalescer'
import { conflictRefetch } from './conflictStore'

/** 外から解決できる取得 */
function deferred<T>() {
  let resolve!: (v: T) => void
  let reject!: (e: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

describe('Coalescer', () => {
  it('取得中に頼み直しても新しい取得は始めず、遅い応答はそのまま届く', async () => {
    const c = new Coalescer<string>()
    const calls: Array<ReturnType<typeof deferred<string>>> = []
    const fn = () => {
      const d = deferred<string>()
      calls.push(d)
      return d.promise
    }
    const first = c.run('A', fn)
    const second = c.run('A', fn)
    const third = c.run('A', fn)
    // 取得中は 1 本だけ。続きは何度頼んでも 1 本にまとまる
    expect(calls).toHaveLength(1)
    expect(second).toBe(third)
    expect(c.busy('A')).toBe(true)
    calls[0]!.resolve('遅いが正しい応答')
    await expect(first).resolves.toBe('遅いが正しい応答')
    // 今の取得が終わってから、続きの 1 本が始まる
    await Promise.resolve()
    await Promise.resolve()
    expect(calls).toHaveLength(2)
    calls[1]!.resolve('続き')
    await expect(second).resolves.toBe('続き')
    expect(c.busy('A')).toBe(false)
  })
  it('失敗しても続きは走り、鍵ごとに独立', async () => {
    const c = new Coalescer<string>()
    const a = deferred<string>()
    let n = 0
    const first = c.run('A', () => a.promise)
    const follow = c.run('A', async () => {
      n++
      return 'ok'
    })
    const other = c.run('B', async () => 'B')
    await expect(other).resolves.toBe('B')
    expect(n).toBe(0)
    a.reject(new Error('落ちた'))
    await expect(first).rejects.toThrow('落ちた')
    await expect(follow).resolves.toBe('ok')
    expect(n).toBe(1)
  })
})

describe('控えの取り直しと取得中', () => {
  it('遅い取得が進行中なら待つ（新しい取得を始めない）。終わって rev が古いままなら取り直す', () => {
    expect(conflictRefetch([5], 5, true)).toBe('wait')
    expect(conflictRefetch([5], 5, false)).toBe('fetch')
    expect(conflictRefetch([5], 6, false)).toBe('none')
  })
})
