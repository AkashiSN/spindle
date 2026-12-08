// 「Cloudflare へのログインが必要です」の小窓（送信・状態の更新）。ログインは既存の
// `POST /api/local/access/login`（cloudflared access login。ブラウザでログイン画面が開く）。
// cloudflared が無ければボタンの代わりに入れ方を出す

export interface AccessLoginDialogProps {
  pending: boolean
  error: string | null
  /** cloudflared が見つからない（入れ方を出す） */
  installGuide: boolean
  /** ログインが済んだ後に自動で行うこと（「送信を続けます」など） */
  after: string
  onLogin: () => void
  onClose: () => void
}

export function AccessLoginDialog({ pending, error, installGuide, after, onLogin, onClose }: AccessLoginDialogProps) {
  return (
    <div className="backdrop" role="dialog" aria-modal="true" aria-labelledby="send-login-title">
      <div className="dialog">
        <h2 id="send-login-title">Cloudflare へのログインが必要です</h2>
        {installGuide ? (
          <p>
            LAN 外からサーバへつなぐには Cloudflare Access のログインが必要ですが、この Mac に cloudflared が見つかりません。
            ターミナルで <code>brew install cloudflared</code> を実行してインストールしてから、spindle-agent ui
            を起動し直してください
          </p>
        ) : (
          <p>
            {pending
              ? `ブラウザで Cloudflare のログイン画面を開きました。ログインが済むと自動で${after}`
              : 'LAN 外からサーバへつなぐには Cloudflare Access のログインが必要です。ボタンを押すとブラウザでログイン画面が開きます'}
          </p>
        )}
        {error && <p className="message error">{error}</p>}
        <div className="buttons">
          <button type="button" onClick={onClose}>
            {installGuide ? '閉じる' : 'やめる'}
          </button>
          {!installGuide && (
            <button type="button" className="primary" onClick={onLogin} disabled={pending}>
              {pending ? 'ログインを待っています…' : 'Cloudflare にログイン'}
            </button>
          )}
        </div>
      </div>
    </div>
  )
}
