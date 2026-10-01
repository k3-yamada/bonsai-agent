use crate::memory::store::MemoryStore;
use crate::observability::logger::{LogLevel, log_event};
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
/// ログ用にAPIキーを伏せ字化する（末尾 MASK_VISIBLE_TAIL_CHARS 文字のみ残す）
fn mask_api_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= MASK_VISIBLE_TAIL_CHARS * 2 {
        return "****".to_string();
    }
    let tail: String = chars[chars.len() - MASK_VISIBLE_TAIL_CHARS..]
        .iter()
        .collect();
    format!("****{tail}")
}

/// Bearerトークンの定数時間比較（タイミング攻撃対策）。長さ違いは即不一致だが、鍵長は秘匿対象外
fn is_valid_token(candidate: &str, expected: &str) -> bool {
    candidate.as_bytes().ct_eq(expected.as_bytes()).into()
}

/// GETとしてAPIリクエストを処理し、(HTTPステータス, JSONレスポンスボディ) を返す
pub fn handle_api_request(
    path: &str,
    auth_header: Option<&str>,
    effective_key: &str,
    store: &MemoryStore,
) -> (&'static str, String) {
    handle_api_request_for_method("GET", path, auth_header, effective_key, store)
}

/// メソッド検証付きでAPIリクエストを処理する。/health は無認証だが GET のみ許可する
pub fn handle_api_request_for_method(
    method: &str,
    path: &str,
    auth_header: Option<&str>,
    effective_key: &str,
    store: &MemoryStore,
) -> (&'static str, String) {
    if path == "/health" {
        if !method.eq_ignore_ascii_case("GET") {
            return (
                "405 Method Not Allowed",
                r#"{"error":"Method not allowed: use GET"}"#.to_string(),
            );
        }
        return ("200 OK", r#"{"status":"ok"}"#.to_string());
    }

    let is_authorized = auth_header
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(|token| is_valid_token(token.trim(), effective_key))
        .unwrap_or(false);

    if !is_authorized {
        return (
            "401 Unauthorized",
            r#"{"error":"Unauthorized: valid Bearer token required"}"#.to_string(),
        );
    }

    match path {
        "/api/memories" => {
            let m = store.all_memories().unwrap_or_default();
            let j: Vec<serde_json::Value> = m
                .iter()
                .map(|m| {
                    serde_json::json!({
                        "id": m.id,
                        "content": m.content,
                        "category": m.category
                    })
                })
                .collect();
            (
                "200 OK",
                serde_json::to_string(&j).unwrap_or_else(|e| format!(r#"{{"error":"{}"}}"#, e)),
            )
        }
        "/api/skills" => {
            let s = crate::memory::skill::SkillStore::new(store.conn());
            let sk = s.list_all().unwrap_or_default();
            let j: Vec<serde_json::Value> = sk
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "name": s.name,
                        "success_count": s.success_count
                    })
                })
                .collect();
            (
                "200 OK",
                serde_json::to_string(&j).unwrap_or_else(|e| format!(r#"{{"error":"{}"}}"#, e)),
            )
        }
        "/api/sessions" => {
            let ss = store.list_sessions(50).unwrap_or_default();
            let j: Vec<serde_json::Value> = ss
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "id": s.id,
                        "created_at": s.created_at
                    })
                })
                .collect();
            (
                "200 OK",
                serde_json::to_string(&j).unwrap_or_else(|e| format!(r#"{{"error":"{}"}}"#, e)),
            )
        }
        "/api/arxiv" => {
            let m = store.search_memories("arxiv", 50).unwrap_or_default();
            let j: Vec<serde_json::Value> = m
                .iter()
                .map(|m| serde_json::json!({"content": m.content}))
                .collect();
            (
                "200 OK",
                serde_json::to_string(&j).unwrap_or_else(|e| format!(r#"{{"error":"{}"}}"#, e)),
            )
        }
        "/api/vault" => {
            let vp = dirs::data_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join("bonsai-agent")
                .join("vault");
            let mut map = serde_json::Map::new();
            for c in &[
                "decisions",
                "facts",
                "preferences",
                "insights",
                "todos",
                "patterns",
            ] {
                map.insert(
                    c.to_string(),
                    serde_json::Value::String(
                        std::fs::read_to_string(vp.join(format!("{c}.md"))).unwrap_or_default(),
                    ),
                );
            }
            (
                "200 OK",
                serde_json::to_string(&map).unwrap_or_else(|e| format!(r#"{{"error":"{}"}}"#, e)),
            )
        }
        _ => (
            "404 Not Found",
            r#"{"endpoints":["/api/memories","/api/skills","/api/sessions","/api/arxiv","/api/vault"]}"#
                .to_string(),
        ),
    }
}

/// ログに残すAPIキー末尾の文字数（識別用）
const MASK_VISIBLE_TAIL_CHARS: usize = 4;
/// 接続全体（読み書き合計）の制限時間。スローロリスで単一スレッドが占有されるのを防ぐ
const CONNECTION_DEADLINE: Duration = Duration::from_secs(5);
/// リクエスト行の最大バイト数（改行含む）
const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024;
/// ヘッダ1行の最大バイト数（改行含む）
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
/// ヘッダ行数の上限
const MAX_HEADER_COUNT: usize = 100;
/// 受け付けるボディ（Content-Length）の上限。本APIはボディを使わないため小さく保つ
const MAX_BODY_BYTES: usize = 64 * 1024;

/// 接続ごとの制限値（スローロリスDoS対策）
#[derive(Debug, Clone, Copy)]
pub struct ServerLimits {
    pub connection_deadline: Duration,
    pub max_request_line_bytes: usize,
    pub max_header_line_bytes: usize,
    pub max_header_count: usize,
    pub max_body_bytes: usize,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            connection_deadline: CONNECTION_DEADLINE,
            max_request_line_bytes: MAX_REQUEST_LINE_BYTES,
            max_header_line_bytes: MAX_HEADER_LINE_BYTES,
            max_header_count: MAX_HEADER_COUNT,
            max_body_bytes: MAX_BODY_BYTES,
        }
    }
}

/// 全体deadlineを超えないよう、syscallごとに残り時間でタイムアウトを再設定するストリーム
struct DeadlineStream<'a> {
    stream: &'a TcpStream,
    deadline: Instant,
}

impl DeadlineStream<'_> {
    /// 残り時間。0 の Duration は set_*_timeout が Err にするため、先にここで判定する
    fn remaining(&self) -> std::io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "接続の制限時間を超過しました",
            ));
        }
        Ok(left)
    }
}

impl Read for DeadlineStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        (&*self.stream).read(buf)
    }
}

impl Write for DeadlineStream<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        (&*self.stream).write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 1行を上限付きで読む。EOF のみなら空文字列を返す
fn read_line_limited<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<String, RequestError> {
    let mut raw = Vec::new();
    // 上限+1バイトまで読み、改行が無ければ超過と判定する
    reader
        .by_ref()
        .take(max_bytes as u64 + 1)
        .read_until(b'\n', &mut raw)
        .map_err(|_| RequestError::Io)?;
    if raw.len() > max_bytes {
        return Err(RequestError::LineTooLong);
    }
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

#[derive(Debug)]
enum RequestError {
    Io,
    LineTooLong,
    TooManyHeaders,
    BodyTooLarge,
}

struct ParsedRequest {
    method: String,
    path: String,
    auth_header: Option<String>,
}

fn parse_request<R: BufRead>(
    reader: &mut R,
    limits: &ServerLimits,
) -> Result<ParsedRequest, RequestError> {
    let req = read_line_limited(reader, limits.max_request_line_bytes)?;
    let mut parts = req.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let mut auth_header: Option<String> = None;
    let mut header_count = 0usize;
    loop {
        let h = read_line_limited(reader, limits.max_header_line_bytes)?;
        if h.trim().is_empty() {
            break;
        }
        header_count += 1;
        if header_count > limits.max_header_count {
            return Err(RequestError::TooManyHeaders);
        }
        if let Some((k, v)) = h.split_once(':') {
            let name = k.trim();
            if name.eq_ignore_ascii_case("authorization") {
                auth_header = Some(v.trim().to_string());
            } else if name.eq_ignore_ascii_case("content-length")
                && v.trim()
                    .parse::<usize>()
                    .is_ok_and(|n| n > limits.max_body_bytes)
            {
                return Err(RequestError::BodyTooLarge);
            }
        }
    }
    Ok(ParsedRequest {
        method,
        path,
        auth_header,
    })
}

fn write_response(writer: &mut impl Write, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = writer.write_all(resp.as_bytes());
}

fn handle_connection(
    stream: &TcpStream,
    store: &MemoryStore,
    effective_key: &str,
    limits: &ServerLimits,
) {
    let deadline = Instant::now() + limits.connection_deadline;
    let mut reader = BufReader::new(DeadlineStream { stream, deadline });
    let mut writer = DeadlineStream { stream, deadline };
    match parse_request(&mut reader, limits) {
        Ok(req) => {
            let (st, body) = handle_api_request_for_method(
                &req.method,
                &req.path,
                req.auth_header.as_deref(),
                effective_key,
                store,
            );
            write_response(&mut writer, st, &body);
        }
        Err(RequestError::LineTooLong) => write_response(
            &mut writer,
            "414 URI Too Long",
            r#"{"error":"Request line or header too long"}"#,
        ),
        Err(RequestError::TooManyHeaders) => write_response(
            &mut writer,
            "431 Request Header Fields Too Large",
            r#"{"error":"Too many headers"}"#,
        ),
        Err(RequestError::BodyTooLarge) => write_response(
            &mut writer,
            "413 Payload Too Large",
            r#"{"error":"Request body too large"}"#,
        ),
        Err(RequestError::Io) => {
            // タイムアウト・切断: 応答できる状態とは限らないため、408 を試みて閉じる
            write_response(
                &mut writer,
                "408 Request Timeout",
                r#"{"error":"Request timeout"}"#,
            );
        }
    }
}

pub fn start_api_server(
    store: &MemoryStore,
    port: u16,
    api_key: Option<&str>,
) -> anyhow::Result<()> {
    let generated = if api_key.is_none() {
        Some(uuid::Uuid::new_v4().to_string())
    } else {
        None
    };
    let effective_key = api_key.unwrap_or_else(|| generated.as_deref().unwrap());

    let listener = TcpListener::bind(format!("127.0.0.1:{port}")).map_err(|e| {
        anyhow::anyhow!(
            "APIサーバーを起動できませんでした(127.0.0.1:{port}: {e})。ポートが使用中の可能性があります。別のポートを --api-port で指定して再実行してください"
        )
    })?;
    log_event(
        LogLevel::Info,
        "server",
        &format!("API: http://127.0.0.1:{port}"),
    );
    if generated.is_some() {
        // ログは共有・永続化されうるため伏せ字のみ。平文は対話端末にだけ表示する
        log_event(
            LogLevel::Info,
            "server",
            &format!(
                "API key を自動生成しました ({})",
                mask_api_key(effective_key)
            ),
        );
        if std::io::stdout().is_terminal() {
            println!("Auto-generated API key: {effective_key}");
        } else {
            log_event(
                LogLevel::Warn,
                "server",
                "標準出力が端末ではないためAPI keyは表示しません。BONSAI_API_KEY か --api-token で固定の鍵を指定してください",
            );
        }
    }

    serve_connections(
        &listener,
        store,
        effective_key,
        &ServerLimits::default(),
        None,
    );
    Ok(())
}

/// 接続を逐次処理する。max_connections が Some なら、その件数処理後に戻る（テスト用）
pub fn serve_connections(
    listener: &TcpListener,
    store: &MemoryStore,
    effective_key: &str,
    limits: &ServerLimits,
    max_connections: Option<usize>,
) {
    for (served, stream) in listener.incoming().flatten().enumerate() {
        handle_connection(&stream, store, effective_key, limits);
        if max_connections.is_some_and(|max| served + 1 >= max) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_health_no_auth_required() {
        let store = MemoryStore::in_memory().unwrap();
        let (st, body) = handle_api_request("/health", None, "test-key", &store);
        assert_eq!(st, "200 OK");
        assert!(body.contains("status"));
    }

    #[test]
    fn test_memories_unauthorized_without_token() {
        let store = MemoryStore::in_memory().unwrap();
        let (st, body) = handle_api_request("/api/memories", None, "test-key", &store);
        assert_eq!(st, "401 Unauthorized");
        assert!(body.contains("Unauthorized"));
    }

    #[test]
    fn test_memories_unauthorized_with_wrong_token() {
        let store = MemoryStore::in_memory().unwrap();
        let (st, body) = handle_api_request(
            "/api/memories",
            Some("Bearer wrong-key"),
            "test-key",
            &store,
        );
        assert_eq!(st, "401 Unauthorized");
        assert!(body.contains("Unauthorized"));
    }

    #[test]
    fn test_memories_authorized_with_correct_token() {
        let store = MemoryStore::in_memory().unwrap();
        let (st, body) =
            handle_api_request("/api/memories", Some("Bearer test-key"), "test-key", &store);
        assert_eq!(st, "200 OK");
        assert_eq!(body, "[]");
    }

    #[test]
    fn test_not_found_authorized() {
        let store = MemoryStore::in_memory().unwrap();
        let (st, body) =
            handle_api_request("/api/unknown", Some("Bearer test-key"), "test-key", &store);
        assert_eq!(st, "404 Not Found");
        assert!(body.contains("endpoints"));
    }

    // ---- スローロリス対策（接続制限）のテスト ----
    const TEST_DEADLINE: Duration = Duration::from_millis(300);
    const TEST_CLIENT_PATIENCE: Duration = Duration::from_secs(3);
    const TEST_OVERSIZED_LINE_BYTES: usize = 64 * 1024;
    const TEST_DRIBBLE_INTERVAL: Duration = Duration::from_millis(50);
    const TEST_DRIBBLE_MAX_ROUNDS: usize = 60;

    /// 別スレッドでサーバーを起動し、接続先アドレスを返す
    fn spawn_test_server(max_connections: usize) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let store = MemoryStore::in_memory().unwrap();
            let limits = ServerLimits {
                connection_deadline: TEST_DEADLINE,
                ..ServerLimits::default()
            };
            serve_connections(
                &listener,
                &store,
                "test-key",
                &limits,
                Some(max_connections),
            );
        });
        addr
    }

    fn read_response(stream: &mut TcpStream) -> String {
        stream.set_read_timeout(Some(TEST_CLIENT_PATIENCE)).unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).to_string()
    }

    #[test]
    fn test_silent_peer_does_not_block_other_clients() {
        let addr = spawn_test_server(2);
        let _silent = TcpStream::connect(addr).unwrap();
        let mut healthy = TcpStream::connect(addr).unwrap();
        healthy
            .write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n")
            .unwrap();
        let resp = read_response(&mut healthy);
        assert!(
            resp.contains("200 OK"),
            "別クライアントが処理されること: {resp:?}"
        );
    }

    #[test]
    fn test_slow_dribbling_peer_is_cut_by_overall_deadline() {
        let addr = spawn_test_server(1);
        let mut peer = TcpStream::connect(addr).unwrap();
        peer.set_read_timeout(Some(Duration::from_millis(1)))
            .unwrap();
        let started = Instant::now();
        let request = b"GET /health HTTP/1.1\r\nX-Slow: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut closed_after = None;
        for i in 0..TEST_DRIBBLE_MAX_ROUNDS {
            let _ = peer.write_all(&request[i..=i]);
            std::thread::sleep(TEST_DRIBBLE_INTERVAL);
            let mut probe = [0u8; 1];
            if peer.read(&mut probe).is_ok() {
                closed_after = Some(started.elapsed());
                break;
            }
        }
        let elapsed = closed_after.expect("全体deadlineで切断されること");
        assert!(elapsed < TEST_DEADLINE * 3, "切断が遅すぎる: {elapsed:?}");
    }

    #[test]
    fn test_oversized_request_line_without_newline_is_rejected() {
        let addr = spawn_test_server(1);
        let mut peer = TcpStream::connect(addr).unwrap();
        let _ = peer.write_all(&vec![b'A'; TEST_OVERSIZED_LINE_BYTES]);
        let resp = read_response(&mut peer);
        assert!(
            resp.contains("414"),
            "上限超過は414で拒否されること: {resp:?}"
        );
    }

    #[test]
    fn test_too_many_headers_is_rejected() {
        let addr = spawn_test_server(1);
        let mut peer = TcpStream::connect(addr).unwrap();
        let mut req = String::from("GET /health HTTP/1.1\r\n");
        for i in 0..=MAX_HEADER_COUNT {
            req.push_str(&format!("X-H{i}: v\r\n"));
        }
        req.push_str("\r\n");
        let _ = peer.write_all(req.as_bytes());
        let resp = read_response(&mut peer);
        assert!(resp.contains("431"), "{resp:?}");
    }

    #[test]
    fn test_oversized_content_length_is_rejected() {
        let addr = spawn_test_server(1);
        let mut peer = TcpStream::connect(addr).unwrap();
        let req = format!(
            "POST /api/memories HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let _ = peer.write_all(req.as_bytes());
        let resp = read_response(&mut peer);
        assert!(resp.contains("413"), "{resp:?}");
    }

    #[test]
    fn test_is_valid_token_matches_only_exact_key() {
        assert!(is_valid_token("test-key", "test-key"));
        assert!(!is_valid_token("test-ke", "test-key"));
        assert!(!is_valid_token("test-key-extra", "test-key"));
        assert!(!is_valid_token("", "test-key"));
        assert!(!is_valid_token("test-kez", "test-key"));
    }

    #[test]
    fn test_mask_api_key_never_contains_full_key() {
        let key = "123e4567-e89b-12d3-a456-426614174000";
        let masked = mask_api_key(key);
        assert!(!masked.contains(key));
        assert!(!masked.contains("123e4567"));
        assert!(masked.ends_with("4000"));
        assert_eq!(mask_api_key("abc"), "****");
    }

    #[test]
    fn test_start_api_server_reports_port_in_use_without_panic() {
        let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = occupied.local_addr().unwrap().port();
        let store = MemoryStore::in_memory().unwrap();
        let err = start_api_server(&store, port, Some("k")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(&port.to_string()), "{msg}");
        assert!(msg.contains("別のポート"), "{msg}");
    }

    #[test]
    fn test_health_rejects_non_get_methods() {
        let store = MemoryStore::in_memory().unwrap();
        for method in ["POST", "PUT", "DELETE", "PATCH"] {
            let (st, _) = handle_api_request_for_method(method, "/health", None, "k", &store);
            assert_eq!(st, "405 Method Not Allowed", "{method}");
        }
        let (st, _) = handle_api_request_for_method("GET", "/health", None, "k", &store);
        assert_eq!(st, "200 OK");
    }
}
