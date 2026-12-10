use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use slim_proto::{
    read_json_frame, write_json_frame, ImageFormat, InputEvent, StreamConfig, StreamFrame,
    StreamMessage,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

const VIEWER_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<title>Slim Android Emulator — Live Viewer</title>
<style>
  body { margin: 0; background: #0f1117; color: #e6edf3; font-family: -apple-system, BlinkMacSystemFont, sans-serif; display: flex; flex-direction: column; align-items: center; min-height: 100vh; }
  header { width: 100%; padding: 10px 20px; background: #161b22; border-bottom: 1px solid #30363d; display: flex; justify-content: space-between; align-items: center; gap: 12px; flex-wrap: wrap; box-sizing: border-box; }
  .header-right { display: flex; align-items: center; gap: 12px; font-size: 13px; color: #8b949e; }
  #fps-badge { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; color: #3fb950; background: rgba(63,185,80,0.12); border: 1px solid rgba(63,185,80,0.35); border-radius: 999px; padding: 3px 10px; }
  #kbd-toggle { font-size: 12px; padding: 4px 10px; border-radius: 999px; border: 1px solid #30363d; background: #21262d; color: #8b949e; cursor: pointer; }
  #kbd-toggle.kbd-on { color: #38bdf8; background: rgba(56,189,248,0.12); border-color: rgba(56,189,248,0.45); }
  select { background: #21262d; color: #e6edf3; border: 1px solid #30363d; border-radius: 6px; padding: 4px 8px; font-size: 12.5px; cursor: pointer; }
  main { flex: 1; display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 12px; padding: 16px; }
  .stage { position: relative; display: inline-block; line-height: 0; }
  #screen { max-height: 80vh; max-width: 92vw; border-radius: 12px; border: 2px solid #30363d; cursor: crosshair; background: #000; user-select: none; -webkit-user-select: none; -webkit-user-drag: none; touch-action: none; display: block; outline: none; transition: border-color 0.15s ease, box-shadow 0.15s ease; }
  #screen:focus { border-color: #38bdf8; box-shadow: 0 0 0 3px rgba(56,189,248,0.22); }
  #gesture-overlay { position: absolute; inset: 0; width: 100%; height: 100%; pointer-events: none; }
  .controls { display: flex; gap: 10px; align-items: center; }
  .hint { font-size: 12px; color: #8b949e; text-align: center; }
  button { background: #21262d; color: #e6edf3; border: 1px solid #30363d; border-radius: 8px; padding: 8px 16px; cursor: pointer; font-size: 14px; }
  button:hover { background: #30363d; }
</style>
</head>
<body>
  <header>
    <strong>Slim Android Emulator — On-Demand Live Viewer (:7001)</strong>
    <div class="header-right">
      <button id="kbd-toggle" class="kbd-on" type="button" title="Toggle host keyboard capture">Keyboard: ON</button>
      <span id="fps-badge">-- FPS</span>
      <label>Target:
        <select id="fps-select">
          <option value="15">15 FPS</option>
          <option value="24" selected>24 FPS</option>
          <option value="30">30 FPS</option>
          <option value="60">60 FPS</option>
        </select>
      </label>
      <span id="status">Connecting…</span>
    </div>
  </header>
  <main>
    <div class="stage">
      <canvas id="screen" width="720" height="1280" tabindex="0" aria-label="Android emulator screen"></canvas>
      <svg id="gesture-overlay"></svg>
    </div>
    <div class="controls">
      <button type="button" onclick="navKey(4)">Back</button>
      <button type="button" onclick="navKey(3)">Home</button>
      <button type="button" onclick="navKey(187)">Recents</button>
    </div>
    <div class="hint">Click = tap · Drag = swipe · Hold (&ge;500ms) = long press · Type or Paste = keyboard input</div>
  </main>
<script>
const canvas = document.getElementById('screen');
const ctx = canvas.getContext('2d', { alpha: false });
const overlay = document.getElementById('gesture-overlay');
const statusEl = document.getElementById('status');
const fpsBadge = document.getElementById('fps-badge');
const fpsSelect = document.getElementById('fps-select');
const kbdToggle = document.getElementById('kbd-toggle');

const SWIPE_THRESHOLD_CSS_PX = 10;
const LONG_PRESS_MS = 500;
const SPECIAL_KEYCODES = {
  Enter: 66,
  Backspace: 67,
  Delete: 112,
  Tab: 61,
  Escape: 111,
  ArrowUp: 19,
  ArrowDown: 20,
  ArrowLeft: 21,
  ArrowRight: 22,
  Home: 122,
  End: 123,
  PageUp: 92,
  PageDown: 93,
  Insert: 124,
};

let activeGesture = null;
let streamAbort = null;
let pendingBlob = null;
let decoding = false;
let frameTimes = [];
let lastFrameKb = 0;
let keyboardEnabled = true;

const inputQueue = [];
let drainingQueue = false;

function focusScreen() {
  canvas.focus({ preventScroll: true });
}

function updateKeyboardUi() {
  kbdToggle.textContent = keyboardEnabled ? 'Keyboard: ON' : 'Keyboard: OFF';
  kbdToggle.classList.toggle('kbd-on', keyboardEnabled);
}

kbdToggle.addEventListener('click', () => {
  keyboardEnabled = !keyboardEnabled;
  updateKeyboardUi();
  if (keyboardEnabled) focusScreen();
});

function updateFps(kb) {
  const now = performance.now();
  frameTimes.push(now);
  lastFrameKb = kb;
  while (frameTimes.length > 0 && now - frameTimes[0] > 1000) {
    frameTimes.shift();
  }
  const fps = frameTimes.length > 1
    ? ((frameTimes.length - 1) * 1000) / (now - frameTimes[0])
    : frameTimes.length;
  fpsBadge.textContent = `${fps.toFixed(1)} FPS · ${lastFrameKb.toFixed(0)} KB`;
}

async function renderLatestFrame() {
  if (decoding) return;
  decoding = true;
  try {
    while (pendingBlob) {
      const { blob, kb } = pendingBlob;
      pendingBlob = null;
      const bmp = await createImageBitmap(blob);
      if (canvas.width !== bmp.width || canvas.height !== bmp.height) {
        canvas.width = bmp.width;
        canvas.height = bmp.height;
      }
      ctx.drawImage(bmp, 0, 0);
      bmp.close();
      updateFps(kb);
    }
  } catch (err) {
    console.debug('frame decode error', err);
  } finally {
    decoding = false;
    if (pendingBlob) renderLatestFrame();
  }
}

function findHeaderEnd(buf) {
  for (let i = 0; i + 3 < buf.length; i++) {
    if (buf[i] === 13 && buf[i + 1] === 10 && buf[i + 2] === 13 && buf[i + 3] === 10) {
      return i;
    }
  }
  return -1;
}

function concatBytes(a, b) {
  if (a.length === 0) return b;
  const out = new Uint8Array(a.length + b.length);
  out.set(a, 0);
  out.set(b, a.length);
  return out;
}

async function startStream(targetFps) {
  if (streamAbort) streamAbort.abort();
  streamAbort = new AbortController();
  frameTimes = [];
  statusEl.textContent = 'Connected · Click to tap · Type to input';
  try {
    const res = await fetch(`/stream.mjpg?fps=${encodeURIComponent(targetFps)}`, {
      cache: 'no-store',
      signal: streamAbort.signal,
    });
    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buf = new Uint8Array(0);
    let expectedLen = -1;
    let mimeType = 'image/jpeg';

    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      buf = concatBytes(buf, value);

      while (true) {
        if (expectedLen < 0) {
          const hdrEnd = findHeaderEnd(buf);
          if (hdrEnd < 0) break;
          const hdrText = decoder.decode(buf.subarray(0, hdrEnd));
          buf = buf.subarray(hdrEnd + 4);
          const lenMatch = /content-length:\s*(\d+)/i.exec(hdrText);
          const typeMatch = /content-type:\s*([^\r\n;]+)/i.exec(hdrText);
          if (!lenMatch) continue;
          expectedLen = parseInt(lenMatch[1], 10);
          mimeType = typeMatch ? typeMatch[1].trim() : 'image/jpeg';
        }
        if (buf.length < expectedLen) break;
        const frameBytes = buf.slice(0, expectedLen);
        buf = buf.subarray(expectedLen);
        expectedLen = -1;
        // Overwrite any unrendered older frame so the display always stays real-time.
        pendingBlob = { blob: new Blob([frameBytes], { type: mimeType }), kb: frameBytes.length / 1024 };
        renderLatestFrame();
      }
    }
  } catch (err) {
    if (err.name !== 'AbortError') {
      statusEl.textContent = 'Stream disconnected — reconnecting…';
      setTimeout(() => startStream(fpsSelect.value), 1000);
    }
  }
}

fpsSelect.addEventListener('change', () => {
  startStream(fpsSelect.value);
  focusScreen();
});
startStream(fpsSelect.value);
focusScreen();

function mapPoint(e) {
  const rect = canvas.getBoundingClientRect();
  if (!rect.width || !rect.height || !canvas.width || !canvas.height) {
    return null;
  }
  const relX = Math.max(0, Math.min(rect.width, e.clientX - rect.left));
  const relY = Math.max(0, Math.min(rect.height, e.clientY - rect.top));
  return {
    cssX: relX,
    cssY: relY,
    x: Math.round(relX * (canvas.width / rect.width)),
    y: Math.round(relY * (canvas.height / rect.height)),
  };
}

function renderOverlay(g) {
  if (!g) {
    overlay.innerHTML = '';
    return;
  }
  const dist = Math.hypot(g.curCssX - g.startCssX, g.curCssY - g.startCssY);
  if (dist < SWIPE_THRESHOLD_CSS_PX) {
    overlay.innerHTML =
      `<circle cx="${g.startCssX}" cy="${g.startCssY}" r="7" fill="rgba(56,189,248,0.35)" stroke="#38bdf8" stroke-width="2" />`;
    return;
  }
  overlay.innerHTML =
    `<line x1="${g.startCssX}" y1="${g.startCssY}" x2="${g.curCssX}" y2="${g.curCssY}" stroke="#38bdf8" stroke-width="3" stroke-linecap="round" stroke-dasharray="6 4" />` +
    `<circle cx="${g.startCssX}" cy="${g.startCssY}" r="6" fill="#38bdf8" />` +
    `<circle cx="${g.curCssX}" cy="${g.curCssY}" r="7" fill="rgba(56,189,248,0.25)" stroke="#38bdf8" stroke-width="2" />`;
}

canvas.addEventListener('dragstart', (e) => e.preventDefault());

canvas.addEventListener('pointerdown', (e) => {
  if (e.pointerType === 'mouse' && e.button !== 0) return;
  const pt = mapPoint(e);
  if (!pt) return;
  e.preventDefault();
  focusScreen();
  canvas.setPointerCapture(e.pointerId);
  activeGesture = {
    pointerId: e.pointerId,
    startX: pt.x,
    startY: pt.y,
    startCssX: pt.cssX,
    startCssY: pt.cssY,
    curCssX: pt.cssX,
    curCssY: pt.cssY,
    startTime: performance.now(),
  };
  renderOverlay(activeGesture);
});

canvas.addEventListener('pointermove', (e) => {
  if (!activeGesture || e.pointerId !== activeGesture.pointerId) return;
  const pt = mapPoint(e);
  if (!pt) return;
  activeGesture.curCssX = pt.cssX;
  activeGesture.curCssY = pt.cssY;
  renderOverlay(activeGesture);
});

function finishGesture(e, canceled) {
  if (!activeGesture || e.pointerId !== activeGesture.pointerId) return;
  const g = activeGesture;
  activeGesture = null;
  renderOverlay(null);
  if (canvas.hasPointerCapture(e.pointerId)) {
    canvas.releasePointerCapture(e.pointerId);
  }
  if (canceled) return;

  const endPt = mapPoint(e) || { cssX: g.curCssX, cssY: g.curCssY, x: g.startX, y: g.startY };
  const distCss = Math.hypot(endPt.cssX - g.startCssX, endPt.cssY - g.startCssY);
  const elapsed = Math.round(performance.now() - g.startTime);

  if (distCss >= SWIPE_THRESHOLD_CSS_PX) {
    const duration_ms = Math.min(2000, Math.max(80, elapsed));
    statusEl.textContent = `Swipe (${g.startX},${g.startY}) → (${endPt.x},${endPt.y}) · ${duration_ms}ms`;
    sendInput({ kind: 'swipe', x1: g.startX, y1: g.startY, x2: endPt.x, y2: endPt.y, duration_ms });
  } else if (elapsed >= LONG_PRESS_MS) {
    const duration_ms = Math.min(3000, elapsed);
    statusEl.textContent = `Long press (${g.startX},${g.startY}) · ${duration_ms}ms`;
    sendInput({ kind: 'long_press', x: g.startX, y: g.startY, duration_ms });
  } else {
    statusEl.textContent = `Tap (${g.startX},${g.startY})`;
    sendInput({ kind: 'tap', x: g.startX, y: g.startY });
  }
}

canvas.addEventListener('pointerup', (e) => finishGesture(e, false));
canvas.addEventListener('pointercancel', (e) => finishGesture(e, true));

function isEditableControl(target) {
  if (!target || !target.tagName) return false;
  const tag = target.tagName.toUpperCase();
  return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || target.isContentEditable;
}

function enqueueText(rawText) {
  if (!rawText) return;
  const normalized = rawText.replace(/\r\n?/g, '\n');
  let chunk = '';
  const flushChunk = () => {
    if (chunk.length > 0) {
      sendInput({ kind: 'type_text', text: chunk });
      chunk = '';
    }
  };
  for (const ch of normalized) {
    if (ch === '\n') {
      flushChunk();
      sendInput({ kind: 'press_key', keycode: 66 });
    } else if (ch === '\t') {
      flushChunk();
      sendInput({ kind: 'press_key', keycode: 61 });
    } else {
      chunk += ch;
    }
  }
  flushChunk();
}

window.addEventListener('keydown', (e) => {
  if (!keyboardEnabled || e.isComposing || e.keyCode === 229) return;
  if (isEditableControl(e.target)) return;
  // Let browser shortcuts (Cmd/Ctrl/Alt + key, including Cmd/Ctrl+V paste) pass through.
  if (e.metaKey || e.ctrlKey || e.altKey) return;

  const specialCode = SPECIAL_KEYCODES[e.key];
  if (specialCode !== undefined) {
    e.preventDefault();
    statusEl.textContent = `Key ${e.key}`;
    sendInput({ kind: 'press_key', keycode: specialCode });
    return;
  }

  if (e.key && e.key.length === 1) {
    e.preventDefault();
    statusEl.textContent = e.key === ' ' ? 'Type Space' : `Type "${e.key}"`;
    sendInput({ kind: 'type_text', text: e.key });
  }
});

window.addEventListener('paste', (e) => {
  if (!keyboardEnabled || isEditableControl(e.target)) return;
  const text = (e.clipboardData || window.clipboardData)?.getData('text');
  if (!text) return;
  e.preventDefault();
  statusEl.textContent = `Paste (${text.length} chars)`;
  enqueueText(text);
});

window.addEventListener('compositionend', (e) => {
  if (!keyboardEnabled || isEditableControl(e.target)) return;
  if (e.data) {
    statusEl.textContent = `Type "${e.data}"`;
    enqueueText(e.data);
  }
});

function navKey(keycode) {
  sendKey(keycode);
  focusScreen();
}

function sendKey(keycode) {
  statusEl.textContent = `Key ${keycode}`;
  sendInput({ kind: 'press_key', keycode });
}

function sendInput(event) {
  // Coalesce queued adjacent type_text events while a prior request is in flight for low-latency typing.
  if (
    event.kind === 'type_text' &&
    inputQueue.length > 0 &&
    inputQueue[inputQueue.length - 1].kind === 'type_text'
  ) {
    inputQueue[inputQueue.length - 1].text += event.text;
  } else {
    inputQueue.push(event);
  }
  if (!drainingQueue) {
    drainInputQueue();
  }
}

async function drainInputQueue() {
  drainingQueue = true;
  try {
    while (inputQueue.length > 0) {
      const ev = inputQueue.shift();
      await fetch('/input', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(ev),
      });
    }
  } catch (err) {
    console.debug('input send error', err);
  } finally {
    drainingQueue = false;
    if (inputQueue.length > 0) {
      drainInputQueue();
    }
  }
}
</script>
</body>
</html>
"##;

/// Start the on-demand local browser live viewer server bound to `127.0.0.1:<port>`.
///
/// Connects to guest `slim-streamd` (`:7001`) **only** while `/stream.mjpg` is actively open, so
/// closing the browser tab stops guest frame capture immediately.
pub async fn run_live_viewer(
    stream_socket: PathBuf,
    port: u16,
    fps: u8,
    max_dimension: Option<u32>,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<SocketAddr> {
    let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;

    info!(url = %format!("http://{local_addr}"), "SlimEmu live viewer ready");
    println!("Live viewer ready at http://{local_addr}");
    println!("Press Ctrl+C to disconnect viewer.");

    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    let sock = stream_socket.clone();
                    tokio::spawn(async move {
                        if let Err(err) = handle_http_client(stream, &sock, fps, max_dimension).await {
                            debug!(error = %err, "viewer HTTP connection ended");
                        }
                    });
                }
            }
        }
    }

    Ok(local_addr)
}

async fn handle_http_client(
    stream: TcpStream,
    stream_socket: &Path,
    fps: u8,
    max_dimension: Option<u32>,
) -> Result<()> {
    let _ = stream.set_nodelay(true);
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await? == 0 {
        return Ok(());
    }

    let mut content_length: usize = 0;
    loop {
        let mut header = String::new();
        let n = reader.read_line(&mut header).await?;
        if n == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((k, v)) = header.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    let (method, raw_path) = match parts.as_slice() {
        [m, p, ..] => (*m, *p),
        _ => return Ok(()),
    };
    let (path, query) = raw_path
        .split_once('?')
        .map_or((raw_path, ""), |(p, q)| (p, q));

    match (method, path) {
        ("GET", "/") => {
            let mut tcp = reader.into_inner();
            let body = VIEWER_HTML.as_bytes();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            tcp.write_all(resp.as_bytes()).await?;
            tcp.write_all(body).await?;
            tcp.flush().await?;
        }
        ("GET", "/stream.mjpg") => {
            let mut req_fps = fps;
            let mut req_max_dim = max_dimension;
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    if k == "fps" {
                        if let Ok(parsed) = v.parse::<u8>() {
                            req_fps = parsed.clamp(1, 60);
                        }
                    } else if k == "max_dim" {
                        if let Ok(parsed) = v.parse::<u32>() {
                            req_max_dim = (parsed > 0).then_some(parsed);
                        }
                    }
                }
            }

            let mut tcp = reader.into_inner();
            let mut guest = UnixStream::connect(stream_socket).await?;
            write_json_frame(
                &mut guest,
                &StreamMessage::Start {
                    config: StreamConfig {
                        fps: req_fps,
                        format: ImageFormat::Jpeg,
                        max_dimension: req_max_dim,
                    },
                },
            )
            .await?;

            tcp.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\nCache-Control: no-cache\r\n\r\n",
            )
            .await?;

            loop {
                match read_json_frame::<_, StreamFrame>(&mut guest).await {
                    Ok(StreamFrame::Frame {
                        format,
                        data_base64,
                        ..
                    }) => {
                        let Ok(bytes) = BASE64.decode(&data_base64) else {
                            continue;
                        };
                        let part_hdr = format!(
                            "--frame\r\nContent-Type: {}\r\nContent-Length: {}\r\n\r\n",
                            format.mime_type(),
                            bytes.len()
                        );
                        if tcp.write_all(part_hdr.as_bytes()).await.is_err()
                            || tcp.write_all(&bytes).await.is_err()
                            || tcp.write_all(b"\r\n").await.is_err()
                            || tcp.flush().await.is_err()
                        {
                            let _ = write_json_frame(&mut guest, &StreamMessage::Stop).await;
                            break;
                        }
                    }
                    Ok(StreamFrame::Error { message }) => {
                        warn!(error = %message, "guest streamd frame error");
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
        ("POST", "/input") => {
            let mut body = vec![0u8; content_length.min(64 * 1024)];
            reader.read_exact(&mut body).await?;
            let mut tcp = reader.into_inner();

            match serde_json::from_slice::<InputEvent>(&body) {
                Ok(event) => {
                    let mut guest = UnixStream::connect(stream_socket).await?;
                    write_json_frame(&mut guest, &StreamMessage::Input { event }).await?;
                    // `slim-streamd` closes the connection once input injection finishes; wait briefly
                    // for EOF so sequential browser keystrokes cannot race inside the guest.
                    let mut eof = [0u8; 1];
                    let _ =
                        tokio::time::timeout(Duration::from_secs(3), guest.read(&mut eof)).await;
                    tcp.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await?;
                }
                Err(err) => {
                    let msg = format!("invalid input event: {err}");
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}",
                        msg.len()
                    );
                    tcp.write_all(resp.as_bytes()).await?;
                }
            }
            tcp.flush().await?;
        }
        _ => {
            let mut tcp = reader.into_inner();
            tcp.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot Found")
                .await?;
            tcp.flush().await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use slim_agentd::streamd::serve_stream_unix_socket;
    use slim_agentd::UiBridgeTarget;
    use slim_proto::{UiBridgeRequest, UiBridgeResponse};
    use tempfile::tempdir;
    use tokio::net::UnixListener;

    async fn post_input(addr: SocketAddr, payload: &str) -> String {
        let mut conn = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /input HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        );
        conn.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        conn.read_to_string(&mut resp).await.unwrap();
        resp
    }

    #[tokio::test]
    async fn live_viewer_serves_html_mjpeg_frames_and_input() {
        let tmp = tempdir().unwrap();
        let bridge_sock = tmp.path().join("bridge.sock");
        let stream_sock = tmp.path().join("stream.sock");

        let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel::<InputEvent>();
        let bridge_listener = UnixListener::bind(&bridge_sock).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = bridge_listener.accept().await else {
                    break;
                };
                let req: UiBridgeRequest = read_json_frame(&mut s).await.unwrap();
                let resp = match req {
                    UiBridgeRequest::Screenshot { format, .. } => UiBridgeResponse::Screenshot {
                        format,
                        width: 720,
                        height: 1280,
                        display_width: Some(720),
                        display_height: Some(1280),
                        data_base64: BASE64.encode(b"\xff\xd8\xffJPEGFRAME"),
                    },
                    UiBridgeRequest::Input { event } => {
                        let _ = input_tx.send(event);
                        UiBridgeResponse::Ok
                    }
                    _ => UiBridgeResponse::Ok,
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let (stream_shut_tx, stream_shut_rx) = oneshot::channel();
        let s_clone = stream_sock.clone();
        tokio::spawn(async move {
            let _ = serve_stream_unix_socket(
                s_clone,
                UiBridgeTarget::Path(bridge_sock),
                stream_shut_rx,
            )
            .await;
        });

        tokio::time::sleep(Duration::from_millis(20)).await;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let (viewer_shut_tx, viewer_shut_rx) = oneshot::channel();
        let ss_clone = stream_sock.clone();
        tokio::spawn(async move {
            let _ = run_live_viewer(ss_clone, addr.port(), 20, None, viewer_shut_rx).await;
        });

        tokio::time::sleep(Duration::from_millis(30)).await;

        // 1. GET /
        let mut c1 = TcpStream::connect(addr).await.unwrap();
        c1.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut html = String::new();
        c1.read_to_string(&mut html).await.unwrap();
        assert!(html.contains("Slim Android Emulator"));
        assert!(html.contains("/stream.mjpg"));
        assert!(html.contains("pointerdown"));
        assert!(html.contains("kind: 'swipe'"));
        assert!(html.contains("kind: 'long_press'"));
        assert!(html.contains("id=\"kbd-toggle\""));
        assert!(html.contains("addEventListener('keydown'"));
        assert!(html.contains("addEventListener('paste'"));
        assert!(html.contains("kind: 'type_text'"));
        assert!(html.contains("kind: 'press_key'"));
        assert!(html.contains("SPECIAL_KEYCODES"));

        // 2. GET /stream.mjpg -> verify multipart MJPEG frame arrives from guest streamd!
        let mut c2 = TcpStream::connect(addr).await.unwrap();
        c2.write_all(b"GET /stream.mjpg HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 512];
        let n = c2.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]);
        assert!(head.contains("multipart/x-mixed-replace"));

        // 3. POST /input -> verify tap event returns 200 OK and reaches UiBridge.
        let resp = post_input(addr, r#"{"kind":"tap","x":360,"y":640}"#).await;
        assert!(resp.contains("200 OK"));
        let received_tap = tokio::time::timeout(Duration::from_secs(2), input_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received_tap, InputEvent::Tap { x: 360, y: 640 });

        // 4. POST /input -> verify swipe event returns 200 OK and reaches UiBridge.
        let swipe_resp = post_input(
            addr,
            r#"{"kind":"swipe","x1":360,"y1":1000,"x2":360,"y2":300,"duration_ms":250}"#,
        )
        .await;
        assert!(swipe_resp.contains("200 OK"));
        let received_swipe = tokio::time::timeout(Duration::from_secs(2), input_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            received_swipe,
            InputEvent::Swipe {
                x1: 360,
                y1: 1000,
                x2: 360,
                y2: 300,
                duration_ms: 250,
            }
        );

        // 5. POST /input -> verify keyboard TypeText and PressKey events arrive in exact order.
        let text_resp = post_input(addr, r#"{"kind":"type_text","text":"hello world!"}"#).await;
        assert!(text_resp.contains("200 OK"));
        let enter_resp = post_input(addr, r#"{"kind":"press_key","keycode":66}"#).await;
        assert!(enter_resp.contains("200 OK"));
        let bs_resp = post_input(addr, r#"{"kind":"press_key","keycode":67}"#).await;
        assert!(bs_resp.contains("200 OK"));

        let received_text = tokio::time::timeout(Duration::from_secs(2), input_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            received_text,
            InputEvent::TypeText {
                text: "hello world!".into()
            }
        );
        let received_enter = tokio::time::timeout(Duration::from_secs(2), input_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received_enter, InputEvent::PressKey { keycode: 66 });
        let received_bs = tokio::time::timeout(Duration::from_secs(2), input_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received_bs, InputEvent::PressKey { keycode: 67 });

        let _ = viewer_shut_tx.send(());
        let _ = stream_shut_tx.send(());
    }
}
