//! Localhost 127.0.0.1 asset + Tauri-compatible IPC + SSE event bridge for WebKitGTK 4.0.
//!
//! Serving `dist/` over `http://127.0.0.1:<ephemeral_port>` guarantees Secure Context, ES Modules,
//! WebGL, AudioContext, and HTTP Range audio playback work seamlessly even on older WebKitGTK 2.28.1
//! shipped in KylinOS V10 SP1, without any custom URI scheme or libsoup3 dependency.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_IPC_BODY_BYTES: usize = 8 * 1024 * 1024;
const SSE_QUEUE_CAP: usize = 512;

pub enum IpcReply {
    Json(String),
    Binary(Vec<u8>),
    Error(String),
}

pub type IpcDispatcher =
    Arc<dyn Fn(&str, &str, serde_json::Value) -> IpcReply + Send + Sync + 'static>;

struct SseClient {
    label: String,
    tx: mpsc::SyncSender<String>,
}

pub struct BridgeServer {
    port: u16,
    token: String,
    running: Arc<AtomicBool>,
    clients: Arc<Mutex<Vec<SseClient>>>,
}

impl BridgeServer {
    pub fn start(dispatcher: IpcDispatcher) -> Result<Arc<Self>, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("Failed to bind local bridge port: {}", e))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("Failed to read bridge address: {}", e))?
            .port();
        let token = generate_session_token();
        let running = Arc::new(AtomicBool::new(true));
        let clients: Arc<Mutex<Vec<SseClient>>> = Arc::new(Mutex::new(Vec::new()));

        let server = Arc::new(Self {
            port,
            token,
            running,
            clients,
        });

        let srv = server.clone();
        std::thread::Builder::new()
            .name("kuro-kylin-bridge".to_string())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if !srv.running.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        continue;
                    };
                    if !srv.running.load(Ordering::SeqCst) {
                        break;
                    }
                    let s = srv.clone();
                    let d = dispatcher.clone();
                    std::thread::spawn(move || {
                        handle_http_connection(stream, &s, &d);
                    });
                }
            })
            .map_err(|e| format!("Failed to spawn bridge thread: {}", e))?;

        Ok(server)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn page_url(&self, page: &str) -> String {
        let clean = page.trim_start_matches('/');
        format!("http://127.0.0.1:{}/{}", self.port, clean)
    }

    pub fn build_init_script(&self, label: &str) -> String {
        build_tauri_shim_js(label, &self.token)
    }

    pub fn broadcast_event(&self, target: Option<&str>, event_name: &str, payload_json: &str) {
        let envelope = format!(
            "{{\"event\":{},\"payload\":{}}}",
            serde_json::to_string(event_name).unwrap_or_else(|_| "\"\"".to_string()),
            payload_json
        );
        let clean = envelope.replace('\r', "").replace('\n', " ");
        let frame = format!("event: kuro\ndata: {}\n\n", clean);

        if let Ok(mut guard) = self.clients.lock() {
            guard.retain(|c| {
                if let Some(t) = target {
                    if c.label != t {
                        return true;
                    }
                }
                match c.tx.try_send(frame.clone()) {
                    Ok(()) => true,
                    Err(mpsc::TrySendError::Full(_)) => true,
                    Err(mpsc::TrySendError::Disconnected(_)) => false,
                }
            });
        }
    }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = self.clients.lock() {
            guard.clear();
        }
        let _ = TcpStream::connect_timeout(
            &format!("127.0.0.1:{}", self.port).parse().unwrap(),
            Duration::from_millis(120),
        );
    }
}

fn generate_session_token() -> String {
    let mut buf = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if !filled {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0xCAFE_BABE);
        let pid = std::process::id() as u128;
        let mix = nanos ^ (pid.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        buf.copy_from_slice(&mix.to_le_bytes());
    }
    let mut out = String::with_capacity(32);
    for b in buf {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// Builds the DocumentStart JS shim injected into each WebKitGTK 4.0 WebView.
/// Provides minimal Safari 13 / WebKit 2.28 polyfills plus full `@tauri-apps/api` v2
/// (`core.invoke`, `event.listen`, `window.getCurrentWindow`) compatibility.
pub fn build_tauri_shim_js(label: &str, token: &str) -> String {
    let label_js = serde_json::to_string(label).unwrap_or_else(|_| "\"main\"".to_string());
    let token_js = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".to_string());

    format!(
        r#"(function() {{
  if (typeof globalThis === 'undefined') {{
    window.globalThis = window;
  }}
  if (typeof Object.hasOwn !== 'function') {{
    Object.hasOwn = function(obj, prop) {{
      return Object.prototype.hasOwnProperty.call(obj, prop);
    }};
  }}
  if (typeof Array.prototype.at !== 'function') {{
    Object.defineProperty(Array.prototype, 'at', {{
      value: function(n) {{
        var idx = Math.trunc(n) || 0;
        if (idx < 0) idx += this.length;
        if (idx < 0 || idx >= this.length) return undefined;
        return this[idx];
      }},
      writable: true,
      configurable: true
    }});
  }}
  if (typeof String.prototype.at !== 'function') {{
    Object.defineProperty(String.prototype, 'at', {{
      value: function(n) {{
        var idx = Math.trunc(n) || 0;
        if (idx < 0) idx += this.length;
        if (idx < 0 || idx >= this.length) return undefined;
        return this.charAt(idx);
      }},
      writable: true,
      configurable: true
    }});
  }}
  if (typeof window.queueMicrotask !== 'function') {{
    window.queueMicrotask = function(fn) {{ Promise.resolve().then(fn); }};
  }}

  var LABEL = {label_js};
  var TOKEN = {token_js};
  var nextCbId = 1;
  var nextEventId = 1;
  var callbacks = Object.create(null);
  var listenersByEvent = Object.create(null);

  function transformCallback(cb, once) {{
    var id = nextCbId++;
    callbacks[id] = {{ fn: cb, once: !!once }};
    return id;
  }}

  function unregisterCallback(id) {{
    delete callbacks[id];
  }}

  function dispatchEventFrame(eventName, payload) {{
    var list = listenersByEvent[eventName];
    if (!list || list.length === 0) return;
    var snapshot = list.slice();
    for (var i = 0; i < snapshot.length; i++) {{
      var entry = snapshot[i];
      var cbObj = callbacks[entry.handlerId];
      if (!cbObj || typeof cbObj.fn !== 'function') continue;
      if (cbObj.once) {{
        delete callbacks[entry.handlerId];
      }}
      try {{
        cbObj.fn({{ event: eventName, id: entry.eventId, payload: payload }});
      }} catch (err) {{
        console.error('[kurocat-kylin] listener error for ' + eventName, err);
      }}
    }}
  }}

  function registerEventListener(eventName, handlerId) {{
    var eventId = nextEventId++;
    if (!listenersByEvent[eventName]) {{
      listenersByEvent[eventName] = [];
    }}
    listenersByEvent[eventName].push({{ eventId: eventId, handlerId: handlerId }});
    return eventId;
  }}

  function unregisterEventListener(eventName, eventId) {{
    var list = listenersByEvent[eventName];
    if (!list) return;
    for (var i = list.length - 1; i >= 0; i--) {{
      if (list[i].eventId === eventId) {{
        var hid = list[i].handlerId;
        list.splice(i, 1);
        delete callbacks[hid];
      }}
    }}
  }}

  function connectEvents() {{
    try {{
      var es = new EventSource('/__kuro_events?label=' + encodeURIComponent(LABEL) + '&token=' + encodeURIComponent(TOKEN));
      es.addEventListener('kuro', function(ev) {{
        try {{
          var msg = JSON.parse(ev.data);
          if (msg && typeof msg.event === 'string') {{
            dispatchEventFrame(msg.event, msg.payload);
          }}
        }} catch (_) {{}}
      }});
      es.onerror = function() {{
        try {{ es.close(); }} catch (_) {{}}
        setTimeout(connectEvents, 500);
      }};
    }} catch (_) {{
      setTimeout(connectEvents, 500);
    }}
  }}
  connectEvents();

  function invoke(cmd, args, options) {{
    var safeArgs = args && typeof args === 'object' ? args : {{}};
    if (cmd === 'plugin:event|listen') {{
      var eid = registerEventListener(String(safeArgs.event || ''), safeArgs.handler);
      return Promise.resolve(eid);
    }}
    if (cmd === 'plugin:event|unlisten') {{
      unregisterEventListener(String(safeArgs.event || ''), safeArgs.eventId);
      return Promise.resolve();
    }}
    return fetch('/__kuro_ipc', {{
      method: 'POST',
      headers: {{
        'Content-Type': 'application/json',
        'X-Kuro-Token': TOKEN,
        'X-Kuro-Label': LABEL
      }},
      body: JSON.stringify({{ cmd: cmd, args: safeArgs, label: LABEL }})
    }}).then(function(res) {{
      var ct = (res.headers.get('content-type') || '').toLowerCase();
      if (!res.ok) {{
        return res.text().then(function(txt) {{
          throw new Error(txt || ('IPC error ' + res.status));
        }});
      }}
      if (ct.indexOf('application/octet-stream') !== -1) {{
        return res.arrayBuffer();
      }}
      if (res.status === 204) {{
        return null;
      }}
      return res.text().then(function(txt) {{
        if (!txt) return null;
        try {{ return JSON.parse(txt); }} catch (_) {{ return txt; }}
      }});
    }});
  }}

  window.isTauri = true;
  window.__KUROCAT_KYLIN_V10__ = true;
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {{
    unregisterListener: unregisterEventListener
  }};
  window.__TAURI_INTERNALS__ = {{
    metadata: {{
      currentWindow: {{ label: LABEL }},
      currentWebview: {{ label: LABEL, windowLabel: LABEL }}
    }},
    transformCallback: transformCallback,
    unregisterCallback: unregisterCallback,
    invoke: invoke,
    convertFileSrc: function(filePath) {{ return filePath; }}
  }};
}})();"#,
        label_js = label_js,
        token_js = token_js
    )
}

fn sanitize_path(raw_path: &str) -> Option<String> {
    let no_query = raw_path.split('?').next().unwrap_or("/");
    let trimmed = no_query.trim_start_matches('/');
    if trimmed.contains("..") || trimmed.contains('\\') || trimmed.contains('\0') {
        return None;
    }
    if trimmed.is_empty() {
        Some("index.html".to_string())
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_query_param<'a>(raw_path: &'a str, key: &str) -> Option<&'a str> {
    let query = raw_path.split_once('?')?.1;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == key {
            return Some(v);
        }
    }
    None
}

fn parse_range_header(range_val: &str, total_len: usize) -> Option<(usize, usize)> {
    let spec = range_val.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (start_s, end_s) = first.split_once('-')?;
    if total_len == 0 {
        return None;
    }
    if start_s.is_empty() {
        let suffix: usize = end_s.parse().ok()?;
        let start = total_len.saturating_sub(suffix);
        return Some((start, total_len - 1));
    }
    let start: usize = start_s.parse().ok()?;
    if start >= total_len {
        return None;
    }
    let end = if end_s.is_empty() {
        total_len - 1
    } else {
        end_s.parse::<usize>().ok()?.min(total_len - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
    head_only: bool,
) {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    if !head_only && !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

fn handle_http_connection(
    mut stream: TcpStream,
    server: &Arc<BridgeServer>,
    dispatcher: &IpcDispatcher,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_nodelay(true);

    let mut reader = BufReader::new(stream.try_clone().unwrap_or_else(|_| {
        // Fallback unreachable on normal TCP sockets
        panic!("clone tcp stream")
    }));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }

    let mut content_length: usize = 0;
    let mut header_token = String::new();
    let mut header_label = String::new();
    let mut range_header: Option<String> = None;

    let mut line = String::new();
    for _ in 0..96 {
        line.clear();
        let n = reader.read_line(&mut line).unwrap_or(0);
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k_low = k.trim().to_ascii_lowercase();
            let v_trim = v.trim();
            match k_low.as_str() {
                "content-length" => {
                    content_length = v_trim.parse::<usize>().unwrap_or(0);
                }
                "x-kuro-token" => {
                    header_token = v_trim.to_string();
                }
                "x-kuro-label" => {
                    header_label = v_trim.to_string();
                }
                "range" => {
                    range_header = Some(v_trim.to_string());
                }
                _ => {}
            }
        }
    }

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("/");
    let clean_route = raw_path.split('?').next().unwrap_or("/");

    if method == "GET" && clean_route == "/__kuro_events" {
        let tok = parse_query_param(raw_path, "token").unwrap_or("");
        if tok != server.token {
            write_http_response(
                &mut stream,
                "403 Forbidden",
                "text/plain; charset=utf-8",
                "",
                b"Forbidden",
                false,
            );
            return;
        }
        let label = parse_query_param(raw_path, "label")
            .unwrap_or("main")
            .to_string();
        drop(reader);
        handle_sse_stream(stream, server, label);
        return;
    }

    if method == "POST" && clean_route == "/__kuro_ipc" {
        if header_token != server.token {
            write_http_response(
                &mut stream,
                "403 Forbidden",
                "text/plain; charset=utf-8",
                "",
                b"Forbidden",
                false,
            );
            return;
        }
        if content_length > MAX_IPC_BODY_BYTES {
            write_http_response(
                &mut stream,
                "413 Payload Too Large",
                "text/plain; charset=utf-8",
                "",
                b"Payload too large",
                false,
            );
            return;
        }
        let mut body = vec![0u8; content_length];
        if content_length > 0 && reader.read_exact(&mut body).is_err() {
            write_http_response(
                &mut stream,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                "",
                b"Incomplete body",
                false,
            );
            return;
        }
        drop(reader);

        let parsed: serde_json::Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    "",
                    format!("Invalid JSON: {}", e).as_bytes(),
                    false,
                );
                return;
            }
        };
        let cmd = parsed.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
        let label = parsed
            .get("label")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(if header_label.is_empty() {
                "main"
            } else {
                header_label.as_str()
            });
        let args = parsed
            .get("args")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));

        match dispatcher(label, cmd, args) {
            IpcReply::Json(json) => write_http_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                "Cache-Control: no-store\r\n",
                json.as_bytes(),
                false,
            ),
            IpcReply::Binary(bytes) => write_http_response(
                &mut stream,
                "200 OK",
                "application/octet-stream",
                "Cache-Control: no-store\r\n",
                &bytes,
                false,
            ),
            IpcReply::Error(msg) => write_http_response(
                &mut stream,
                "500 Internal Server Error",
                "text/plain; charset=utf-8",
                "Cache-Control: no-store\r\n",
                msg.as_bytes(),
                false,
            ),
        }
        return;
    }

    drop(reader);
    if method != "GET" && method != "HEAD" {
        write_http_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            "",
            b"Method Not Allowed",
            false,
        );
        return;
    }

    let head_only = method == "HEAD";
    let Some(rel) = sanitize_path(raw_path) else {
        write_http_response(
            &mut stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            "",
            b"Bad path",
            head_only,
        );
        return;
    };

    match crate::assets::load_dist_asset(&rel) {
        Some((bytes, mime)) => {
            let cache = if rel.starts_with("assets/") {
                "Cache-Control: public, max-age=3600\r\nAccept-Ranges: bytes\r\n"
            } else {
                "Cache-Control: no-store\r\nAccept-Ranges: bytes\r\n"
            };
            if let Some(ref rh) = range_header {
                if let Some((start, end)) = parse_range_header(rh, bytes.len()) {
                    let slice = &bytes[start..=end];
                    let extra = format!(
                        "{}Content-Range: bytes {}-{}/{}\r\n",
                        cache,
                        start,
                        end,
                        bytes.len()
                    );
                    write_http_response(
                        &mut stream,
                        "206 Partial Content",
                        &mime,
                        &extra,
                        slice,
                        head_only,
                    );
                    return;
                }
            }
            write_http_response(
                &mut stream,
                "200 OK",
                &mime,
                cache,
                &bytes,
                head_only,
            );
        }
        None => write_http_response(
            &mut stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            "Cache-Control: no-store\r\n",
            b"Not Found",
            head_only,
        ),
    }
}

fn handle_sse_stream(mut stream: TcpStream, server: &Arc<BridgeServer>, label: String) {
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_nodelay(true);

    let header = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream; charset=utf-8\r\n",
        "Cache-Control: no-cache, no-transform\r\n",
        "Connection: keep-alive\r\n",
        "X-Accel-Buffering: no\r\n\r\n",
        ": connected\n\n"
    );
    if stream.write_all(header.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    let (tx, rx) = mpsc::sync_channel::<String>(SSE_QUEUE_CAP);
    {
        let mut guard = server.clients.lock().unwrap();
        guard.push(SseClient { label, tx });
    }

    loop {
        if !server.running.load(Ordering::Relaxed) {
            break;
        }
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(frame) => {
                if stream.write_all(frame.as_bytes()).is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !server.running.load(Ordering::Relaxed) {
                    break;
                }
                if stream.write_all(b": ping\n\n").is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_byte_ranges_for_audio() {
        assert_eq!(parse_range_header("bytes=0-99", 500), Some((0, 99)));
        assert_eq!(parse_range_header("bytes=100-", 500), Some((100, 499)));
        assert_eq!(parse_range_header("bytes=-50", 500), Some((450, 499)));
        assert_eq!(parse_range_header("bytes=600-700", 500), None);
    }

    #[test]
    fn sanitizes_paths_and_blocks_traversal() {
        assert_eq!(sanitize_path("/"), Some("index.html".to_string()));
        assert_eq!(sanitize_path("/menu.html?v=1"), Some("menu.html".to_string()));
        assert_eq!(sanitize_path("/../etc/passwd"), None);
        assert_eq!(sanitize_path("/assets\\foo"), None);
    }

    #[test]
    fn generates_valid_init_script_with_label_and_token() {
        let js = build_tauri_shim_js("menu", "deadbeef");
        assert!(js.contains("window.__TAURI_INTERNALS__"));
        assert!(js.contains("window.__TAURI_EVENT_PLUGIN_INTERNALS__"));
        assert!(js.contains("\"menu\""));
        assert!(js.contains("\"deadbeef\""));
    }
}
