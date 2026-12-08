//! 外部プロセスの出力の読み取りと終了待ちの補助（osascript・cloudflared で共有する）

use std::io::Read;
use std::process::{Child, ExitStatus};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::Result;

/// 終了を確かめる間隔
const POLL: Duration = Duration::from_millis(50);

/// パイプを別スレッドで読み切る（子の出力でパイプが詰まらないように）
pub(crate) fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            // 読み取りの失敗はそこまでの内容で扱う（終了コードの検査で失敗は拾う）
            let _ = p.read_to_end(&mut buf);
        }
        buf
    })
}

pub(crate) fn join_output(h: JoinHandle<Vec<u8>>) -> String {
    let buf = h.join().unwrap_or_default();
    String::from_utf8_lossy(&buf).into_owned()
}

/// エラーに載せる stderr の上限（末尾を残す）
pub(crate) const STDERR_LIMIT: usize = 4096;

/// stderr を別スレッドで共有のバッファへ読み続ける。タイムアウトでスレッドを手放しても、
/// そこまでに読めた分をいつでも取り出せる
pub(crate) fn drain_shared<R: Read + Send + 'static>(
    pipe: Option<R>,
) -> (Arc<Mutex<Vec<u8>>>, JoinHandle<()>) {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let shared = Arc::clone(&buf);
    let h = thread::spawn(move || {
        let Some(mut p) = pipe else { return };
        let mut chunk = [0u8; 4096];
        loop {
            match p.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => match shared.lock() {
                    Ok(mut b) => b.extend_from_slice(&chunk[..n]),
                    Err(e) => e.into_inner().extend_from_slice(&chunk[..n]),
                },
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                // 読み取りの失敗はそこまでの内容で扱う（終了コードの検査で失敗は拾う）
                Err(_) => break,
            }
        }
    });
    (buf, h)
}

/// 読めた分の stderr（前後の空白を除く。長ければ末尾 `STDERR_LIMIT` バイトほど）
pub(crate) fn snapshot(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    let bytes = match buf.lock() {
        Ok(b) => b.clone(),
        Err(e) => e.into_inner().clone(),
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim();
    if text.len() <= STDERR_LIMIT {
        return text.to_owned();
    }
    let mut start = text.len() - STDERR_LIMIT;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &text[start..])
}

/// エラーの文に stderr を添える（空なら何も足さない）
pub(crate) fn with_stderr(msg: String, stderr: &str) -> String {
    if stderr.is_empty() {
        msg
    } else {
        format!("{msg}: {stderr}")
    }
}

/// タイムアウトまで終了を待つ。超えたら None
pub(crate) fn wait_until(child: &mut Child, timeout: Duration) -> Result<Option<ExitStatus>> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if start.elapsed() >= timeout {
            return Ok(None);
        }
        thread::sleep(POLL);
    }
}
