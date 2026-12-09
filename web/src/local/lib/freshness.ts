// 古い応答で新しい状態を上書きしないための時点の記録（React に依存しない）。
// 出来事と取得の開始に同じ通し番号（Clock）を振り、鍵（盤の id など）ごとに「いま見えている状態の時点」を覚える。
// 取得の応答は、始めた時点がそれより新しいときだけ当てる（accept）。
// 一覧の行と進捗は別の Freshness にする: progress の出来事は進捗だけを新しくし、一覧の行の取得は妨げない

export class Clock {
  private t = 0
  /** 次の時点 */
  next(): number {
    return ++this.t
  }
}

export class Freshness {
  private readonly at = new Map<string, number>()
  private readonly clock: Clock

  constructor(clock: Clock) {
    this.clock = clock
  }

  /** 出来事が届いた（この鍵の状態がいま新しくなった） */
  bump(key: string): void {
    this.at.set(key, this.clock.next())
  }

  /** 取得を始めた時点 `start` より後に、この鍵の状態が新しくなっているか */
  newerThan(key: string, start: number): boolean {
    return (this.at.get(key) ?? 0) > start
  }

  /** `start` に始めた取得の応答を当ててよいか。よければこの鍵の時点を `start` にする */
  accept(key: string, start: number): boolean {
    if ((this.at.get(key) ?? 0) >= start) return false
    this.at.set(key, start)
    return true
  }
}
