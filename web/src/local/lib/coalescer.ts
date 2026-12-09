// 鍵ごとに取得を 1 本にまとめる（React に依存しない）。取得中にもう一度頼まれても新しい取得は始めず、
// 今の取得が終わった後に 1 本だけ続けて取る（何度頼まれても続きは 1 本）。今の取得の応答は捨てない
// （続きを頼んだことで、遅いが正しい応答が無効にならない）。鍵ごとに直列なので応答は始めた順に届く

export class Coalescer<T> {
  private readonly running = new Map<string, Promise<T>>()
  private readonly queued = new Map<string, Promise<T>>()

  /** 取得する。取得中なら、今の取得の後に続ける 1 本（既にあればそれ）の結果を返す */
  run(key: string, fn: () => Promise<T>): Promise<T> {
    const cur = this.running.get(key)
    if (cur == null) return this.start(key, fn)
    const waiting = this.queued.get(key)
    if (waiting != null) return waiting
    const settled = cur.then(
      () => undefined,
      () => undefined,
    )
    const next = settled.then(() => {
      this.queued.delete(key)
      return this.start(key, fn)
    })
    this.queued.set(key, next)
    return next
  }

  /** その鍵の取得が進行中か */
  busy(key: string): boolean {
    return this.running.has(key)
  }

  private start(key: string, fn: () => Promise<T>): Promise<T> {
    const p = fn()
    this.running.set(key, p)
    const clear = () => {
      if (this.running.get(key) === p) this.running.delete(key)
    }
    p.then(clear, clear)
    return p
  }
}
