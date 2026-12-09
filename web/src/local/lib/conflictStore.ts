// 下書きの保存が draft_conflict で弾かれたときの控え（盤ごと・購読つき。React に依存しない）。
// 弾かれた保存は、出した画面がもう閉じていても（別の盤へ移って開き直した後でも）ここに積む。
// いまその盤を開いている画面が購読していれば知らせる。控えは盤ごとに積み、上書きしない（古い編集を失わない）

export interface Kept<T> {
  /** 控えの通し番号（当て直す・捨てるときの鍵） */
  key: number
  value: T
}

export class ConflictStore<T> {
  private readonly byDisc = new Map<string, readonly Kept<T>[]>()
  private readonly listeners = new Map<string, Set<() => void>>()
  private seq = 0
  private static readonly EMPTY: readonly never[] = []

  /** 控えを積んで、その盤の購読者に知らせる */
  add(disc: string, value: T): number {
    const key = ++this.seq
    this.byDisc.set(disc, [...this.get(disc), { key, value }])
    this.emit(disc)
    return key
  }

  /** その盤の控え（古い順）。変わらない間は同じ配列を返す（useSyncExternalStore の getSnapshot 用） */
  get(disc: string): readonly Kept<T>[] {
    return this.byDisc.get(disc) ?? ConflictStore.EMPTY
  }

  /** 控えを 1 つ外す（当て直した・捨てた） */
  remove(disc: string, key: number): void {
    const cur = this.get(disc)
    const next = cur.filter((k) => k.key !== key)
    if (next.length === cur.length) return
    if (next.length === 0) this.byDisc.delete(disc)
    else this.byDisc.set(disc, next)
    this.emit(disc)
  }

  /** その盤の控えの変化を購読する。返り値で解除 */
  subscribe(disc: string, fn: () => void): () => void {
    let set = this.listeners.get(disc)
    if (set == null) {
      set = new Set()
      this.listeners.set(disc, set)
    }
    set.add(fn)
    return () => {
      const s = this.listeners.get(disc)
      s?.delete(fn)
      if (s != null && s.size === 0) this.listeners.delete(disc)
    }
  }

  private emit(disc: string): void {
    for (const fn of [...(this.listeners.get(disc) ?? [])]) fn()
  }
}

/**
 * 控えがあるときの下書きの取り直しの判断（純粋）。控えの rev は弾かれた保存の元の rev で、エージェントの rev は
 * それより必ず大きい。読み込んだ下書きの rev（`loadedRev`）が控えの rev 以下なら、まだ新しい下書きを読めていない:
 * 取得中でなければ取りに行く（'fetch'）、取得中なら待つ（'wait'）。どの控えも読み込み済みなら 'none'
 */
export function conflictRefetch(keptRevs: readonly number[], loadedRev: number, fetching: boolean): 'none' | 'fetch' | 'wait' {
  const stale = keptRevs.some((r) => r >= loadedRev)
  if (!stale) return 'none'
  return fetching ? 'wait' : 'fetch'
}

/** 控えの「当て直す / 捨てる」を出してよいか（その控えより新しい下書きを読み込んだ） */
export function conflictReloaded(keptRev: number, loadedRev: number): boolean {
  return loadedRev > keptRev
}
