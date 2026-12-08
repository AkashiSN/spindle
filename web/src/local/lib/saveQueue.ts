// 下書きの保存の順番待ち（盤ごと）。通常の保存は前の保存が終わってから送り、そのときの rev を base_rev にする。
// タブを閉じるときの保存（keepalive）は待てないので今送るが、版と順序は同じ順番待ちで決める:
// base_rev は送信中の保存がすべて通った後の rev（base r の PUT は通れば r+1 を作る）にし、まだ送っていない保存は
// 捨てる（閉じるときの保存がいちばん新しい内容を持つ）。送信中の保存が失敗すれば閉じるときの保存は 409 で
// 弾かれうるが、それは受け入れる（ページが消えた後なので知らせる場所が無い。次に開けば保存前の下書きに戻る）
//
// 世代（epoch）: 画面が保存していない変更を捨てたとき（読み取りだけになった・保存が断られてフォームを戻した）は
// 世代を進める。保存は並べたときの世代を持ち、送る番が来たときに世代が変わっていれば送らずに捨てる
// （捨てた変更の保存が、後で読み取りだけが外れた後に古い base_rev で通ってしまわないように）

export type SlotState = 'queued' | 'sent'

export interface Slot {
  state: SlotState
  /** 閉じるときの保存に置き換えられた（送らない） */
  dropped: boolean
}

export interface LeavePlan {
  /** 閉じるときの保存の base_rev */
  baseRev: number
  /** 捨てる（まだ送っていない）保存の添字 */
  drop: number[]
}

/** 閉じるときの保存の版と、置き換える保存を決める。`currentRev` は通った保存まで反映した rev */
export function planLeave(currentRev: number, slots: readonly Slot[]): LeavePlan {
  let sent = 0
  const drop: number[] = []
  slots.forEach((s, i) => {
    if (s.dropped) return
    if (s.state === 'sent') sent += 1
    else drop.push(i)
  })
  return { baseRev: currentRev + sent, drop }
}

/**
 * 保存が通ったときの新しい rev。応答は送った順に返るとは限らない（通常の保存 A（base N）と閉じるときの保存 B
 * （base N+1）が A→B の順に通っても、B→A の順に返りうる）ので、小さい rev で巻き戻さない
 */
export function newerRev(current: number, saved: number): number {
  return Math.max(current, saved)
}

interface Queue {
  slots: Slot[]
  tail: Promise<void>
}

/** 並べたときの世代 `queued` の保存を、今の世代 `current` で送ってよいか */
export function epochCurrent(queued: number, current: number): boolean {
  return queued === current
}

export class SaveQueues {
  private queues = new Map<string, Queue>()
  /** 盤ごとの世代（列が空になっても残す） */
  private epochs = new Map<string, number>()

  /** 盤 `id` の今の世代 */
  epoch(id: string): number {
    return this.epochs.get(id) ?? 0
  }

  /** 盤 `id` の保存していない変更を捨てた。まだ送っていない保存は送らない */
  bumpEpoch(id: string): void {
    this.epochs.set(id, this.epoch(id) + 1)
  }

  private get(id: string): Queue {
    let q = this.queues.get(id)
    if (q == null) {
      q = { slots: [], tail: Promise.resolve() }
      this.queues.set(id, q)
    }
    return q
  }

  private remove(id: string, slot: Slot): void {
    const q = this.queues.get(id)
    if (q == null) return
    q.slots = q.slots.filter((s) => s !== slot)
    if (q.slots.length === 0) this.queues.delete(id)
  }

  /**
   * 盤 `id` の保存の後ろに並べる。job は前の保存が終わってから呼ばれる。閉じるときの保存に置き換えられたら・
   * 並べた後に世代が進んだら、job の代わりに `onDropped` を呼ぶ（呼び出し側の「保存中」の数え方を戻すため）
   */
  enqueue(id: string, job: () => Promise<void>, onDropped?: () => void): void {
    const q = this.get(id)
    const slot: Slot = { state: 'queued', dropped: false }
    const epoch = this.epoch(id)
    q.slots.push(slot)
    q.tail = q.tail.then(async () => {
      try {
        if (slot.dropped || !epochCurrent(epoch, this.epoch(id))) {
          onDropped?.()
          return
        }
        slot.state = 'sent'
        await job()
      } catch {
        // job は自分で誤りを扱う。ここでは列を止めない
      } finally {
        this.remove(id, slot)
      }
    })
  }

  /**
   * 待たずに今送る（タブを閉じるとき）。まだ送っていない保存を捨て、送信中の保存が通った後の rev を base_rev にして
   * job を呼ぶ。後から並ぶ保存はこの送信の後に送る（ページが bfcache から戻ったとき）
   */
  sendNow(id: string, currentRev: number, job: (baseRev: number) => Promise<void>): void {
    const q = this.get(id)
    const plan = planLeave(currentRev, q.slots)
    for (const i of plan.drop) q.slots[i].dropped = true
    const slot: Slot = { state: 'sent', dropped: false }
    q.slots.push(slot)
    const sent = job(plan.baseRev)
      .catch(() => {})
      .finally(() => this.remove(id, slot))
    q.tail = Promise.all([q.tail, sent]).then(() => {})
  }

  /** 試験用: 盤 `id` の列の今の形 */
  slots(id: string): readonly Slot[] {
    return this.queues.get(id)?.slots ?? []
  }
}
