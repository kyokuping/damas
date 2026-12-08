use compio::BufResult;
use compio::buf::{IoBuf, IoBufMut, IoVectoredBufMut};
use compio::io::{AsyncRead, AsyncWrite};
use damas::ServerContext;
use damas::config::*;
use damas::error::ErrorRegistry;
use damas::http::handle_request;
use damas::index::IndexCache;
use damas::router::RouterNode;
use damas::util::sanitize_path;
use http::StatusCode;
use minijinja::Environment;
use once_cell::sync::Lazy;
use std::fs::File;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

#[cfg(test)]
static JINJA_ENV: Lazy<Environment<'static>> = Lazy::new(|| {
    let mut env = Environment::new();
    env.add_template("error", include_str!("../template/error.jinja"))
        .unwrap();
    env.add_template("index", include_str!("../template/index.jinja"))
        .unwrap();
    env
});

#[test]
fn test_sanitize_path_valid() {
    let base_root = PathBuf::from("/var/www/html");
    let path = "/index.html";
    let sanitized = sanitize_path(path, &base_root);
    assert_eq!(sanitized, Some(PathBuf::from("/var/www/html/index.html")));
}

#[test]
fn test_sanitize_path_directory_traversal() {
    let base_root = PathBuf::from("/var/www/html");
    let path = "/../../../../etc/passwd";
    let sanitized = sanitize_path(path, &base_root);
    assert_eq!(sanitized, None);
}

#[test]
fn test_sanitize_path_encoded() {
    let base_root = PathBuf::from("/var/www/html");
    let path = "/%2E%2E/%2E%2E/etc/passwd";
    let sanitized = sanitize_path(path, &base_root);
    assert_eq!(sanitized, None);
}

struct RwMock {
    read_buf: &'static [u8],
    write_buf: Vec<u8>,
    fail_shutdown: bool,
    fail_write: bool,
}

impl RwMock {
    fn new(read_data: &'static [u8]) -> Self {
        RwMock {
            read_buf: read_data,
            write_buf: Vec::new(),
            fail_shutdown: false,
            fail_write: false,
        }
    }
}

impl AsyncRead for RwMock {
    async fn read<B: IoBufMut>(&mut self, buf: B) -> BufResult<usize, B> {
        self.read_buf.read(buf).await
    }

    async fn read_vectored<V: IoVectoredBufMut>(&mut self, buf: V) -> BufResult<usize, V> {
        self.read_buf.read_vectored(buf).await
    }
}

impl AsyncWrite for RwMock {
    async fn write<T: IoBuf>(&mut self, buf: T) -> BufResult<usize, T> {
        if self.fail_write {
            self.fail_write = false;
            self.write_buf.extend_from_slice(b"HTTP/");
            return BufResult(Err(std::io::Error::other("write failed")), buf);
        }
        self.write_buf.write(buf).await
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        self.write_buf.flush().await
    }

    async fn shutdown(&mut self) -> std::io::Result<()> {
        if self.fail_shutdown {
            return Err(std::io::Error::other("shutdown failed"));
        }
        self.write_buf.shutdown().await
    }
}

async fn create_mock_context<F>(modifier: F) -> (Config, RouterNode, ErrorRegistry)
where
    F: FnOnce(&mut Config),
{
    let mut config = Config {
        server: ServerConfig {
            listen: 80,
            server_name: "localhost".to_string(),
            locations: vec![LocationConfig {
                path: Path::new("/").to_path_buf(),
                root: Path::new("/www/var/html").to_path_buf(),
                index: vec!["index.html".to_string(), "index.htm".to_string()],
                ty: Some(LocationConfigType::Prefix),
                ..Default::default()
            }],
            error_pages: vec![ErrorPage {
                path: Path::new("/40x.html").to_path_buf(),
                root: Path::new("/var/www/html").to_path_buf(),
                files: ErrorFiles {
                    codes: vec![
                        ErrorCodeEntry {
                            status: 400,
                            file: Path::new("400.html").to_path_buf(),
                        },
                        ErrorCodeEntry {
                            status: 401,
                            file: Path::new("unauthorized.html").to_path_buf(),
                        },
                        ErrorCodeEntry {
                            status: 402,
                            file: Path::new("402.html").to_path_buf(),
                        },
                        ErrorCodeEntry {
                            status: 404,
                            file: Path::new("forbidden.html").to_path_buf(),
                        },
                    ],
                },
            }],
            ..Default::default()
        },
        performance: PerformanceConfig {
            connection_buffer_size: 4096,
            file_read_buffer_size: 8192,
            max_header_count: 64,
            ..Default::default()
        },
    };
    modifier(&mut config);

    let router = RouterNode::from_config(&config).unwrap();
    let error_registry = ErrorRegistry::new(&JINJA_ENV, 100);
    error_registry.init_with_config(&config).await;

    (config, router, error_registry)
}

#[compio::test]
async fn test_handle_connection_invalid_request() {
    let mut stream = RwMock::new(b"GET HTTP/1.1\r\n\r\n"); // missing path\
    let (config, router, error_registry) = create_mock_context(|c| {
        c.server.locations = vec![LocationConfig {
            path: PathBuf::from("/"),
            ty: Some(LocationConfigType::Prefix),
            root: PathBuf::from("/www/root"),
            index: vec![],
            ..Default::default()
        }]
    })
    .await;
    let context = ServerContext::new(
        config,
        router,
        error_registry.clone(),
        IndexCache::new(&JINJA_ENV, 10),
    );
    let result = handle_request(&mut stream, &context).await;
    assert!(result.is_err());
    assert_eq!(
        result.unwrap_err().to_response(),
        (StatusCode::BAD_REQUEST, "Invalid HTTP Request".to_owned()),
        "Expected 400 Bad Request, got: {:?}",
        String::from_utf8_lossy(&stream.write_buf)
    );
}

#[compio::test]
async fn test_handle_connection_unsupported_method() {
    let mut stream = RwMock::new(b"POST /not_found HTTP/1.1\r\n\r\n");
    let (config, router, error_registry) = create_mock_context(|c| {
        c.server.locations = vec![LocationConfig {
            path: PathBuf::from("/"),
            ty: Some(LocationConfigType::Prefix),
            root: PathBuf::from("/www/root"),
            index: vec![],
            ..Default::default()
        }];
    })
    .await;
    let context = ServerContext::new(
        config,
        router,
        error_registry.clone(),
        IndexCache::new(&JINJA_ENV, 10),
    );
    let result = handle_request(&mut stream, &context).await;
    assert!(result.is_err());
    assert_eq!(
        result.unwrap_err().to_response(),
        (
            StatusCode::METHOD_NOT_ALLOWED,
            "Unsupported HTTP method: POST".to_owned()
        ),
        "Expected 405 Method Not Allowed, got: {:?}",
        String::from_utf8_lossy(&stream.write_buf)
    );
}

#[compio::test]
async fn test_handle_connection_ok() {
    let mut stream = RwMock::new(b"GET /index.html HTTP/1.1\r\nHost: example.domain\r\n\r\n");
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("index.html");
    File::create(&file_path).unwrap();

    let (config, router, error_registry) = create_mock_context(|c| {
        c.server.locations = vec![LocationConfig {
            path: PathBuf::from("/"),
            ty: Some(LocationConfigType::Prefix),
            root: dir.path().to_path_buf(),
            index: vec!["index.html".to_string(), "index2.html".to_string()],
            ..Default::default()
        }];
    })
    .await;
    let context = ServerContext::new(
        config,
        router,
        error_registry,
        IndexCache::new(&JINJA_ENV, 10),
    );
    let result = handle_request(&mut stream, &context).await;
    assert!(
        result.is_ok(),
        "Expected Ok, got: {:?}",
        result.unwrap_err()
    );
    assert!(
        stream.write_buf.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "Expected 200 OK, got: {:?}",
        String::from_utf8_lossy(&stream.write_buf)
    );
    assert!(
        stream.write_buf.ends_with(b"\r\n\r\n"),
        "Expected empty body, got: {:?}",
        String::from_utf8_lossy(&stream.write_buf)
    );
}

#[compio::test]
async fn test_index() {
    let mut stream = RwMock::new(b"GET / HTTP/1.1\r\nHost: example.domain\r\n\r\n");
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("index.html");
    File::create(&file_path).unwrap();

    let (config, router, error_registry) = create_mock_context(|c| {
        c.server.locations = vec![LocationConfig {
            path: PathBuf::from("/"),
            ty: Some(LocationConfigType::Prefix),
            root: dir.path().to_path_buf(),
            index: vec!["index.html".to_string(), "index2.html".to_string()],
            ..Default::default()
        }];
    })
    .await;
    let context = ServerContext::new(
        config,
        router,
        error_registry,
        IndexCache::new(&JINJA_ENV, 10),
    );
    let result = handle_request(&mut stream, &context).await;

    assert!(
        result.is_ok(),
        "Expected Ok, got: {:?}",
        result.unwrap_err()
    );
    assert!(
        stream.write_buf.starts_with(b"HTTP/1.1 200 OK\r\n"),
        "Expected 200 OK, got: {:?}",
        String::from_utf8_lossy(&stream.write_buf)
    );
    assert!(
        stream.write_buf.ends_with(b"\r\n\r\n"),
        "Expected empty body, got: {:?}",
        String::from_utf8_lossy(&stream.write_buf)
    );
}

#[compio::test]
async fn test_handle_request_not_found() {
    let mut stream = RwMock::new(b"GET /nonexistent.html HTTP/1.1\r\n\r\n");
    let dir = tempdir().unwrap();

    let file_path = dir.path().join("nonexistent.html").to_path_buf();

    let (config, router, error_registry) = create_mock_context(|c| {
        c.server.locations = vec![LocationConfig {
            path: PathBuf::from("/"),
            ty: Some(LocationConfigType::Prefix),
            root: dir.path().to_path_buf(),
            ..Default::default()
        }];
    })
    .await;
    let context = ServerContext::new(
        config,
        router,
        error_registry.clone(),
        IndexCache::new(&JINJA_ENV, 10),
    );

    let result = handle_request(&mut stream, &context).await;
    assert!(result.is_err());
    assert_eq!(
        result.unwrap_err().to_response(),
        (
            StatusCode::NOT_FOUND,
            format!("File not found: \"{}\"", file_path.display())
        ),
        "Expected 404 Not Found, got: {:?}",
        String::from_utf8_lossy(&stream.write_buf)
    );
}

#[compio::test]
async fn test_handle_request_forbidden() {
    let mut stream = RwMock::new(b"GET / HTTP/1.1\r\n\r\n");
    let dir = tempdir().unwrap();
    let dir_path = dir.path().join(PathBuf::new()).to_path_buf();

    let (config, router, error_registry) = create_mock_context(|c| {
        c.server.locations = vec![LocationConfig {
            path: PathBuf::from("/"),
            ty: Some(LocationConfigType::Prefix),
            root: dir_path.clone(),
            autoindex: false,
            index: vec![],
        }];
    })
    .await;
    let context = ServerContext::new(
        config,
        router,
        error_registry.clone(),
        IndexCache::new(&JINJA_ENV, 10),
    );

    let result = handle_request(&mut stream, &context).await;
    assert!(result.is_err());
    assert_eq!(
        result.unwrap_err().to_response(),
        (
            StatusCode::FORBIDDEN,
            format!("Directory listing denied: \"{}\"", dir_path.display())
        ),
        "Expected 403 Forbidden, got: {:?}",
        String::from_utf8_lossy(&stream.write_buf)
    );
}

#[compio::test]
async fn test_handle_request_directory_listing() {
    let mut stream = RwMock::new(b"GET / HTTP/1.1\r\n\r\n");
    let dir = tempdir().unwrap();
    File::create(dir.path().join("test_file.txt")).unwrap();

    let dir_path = dir.path().join(PathBuf::new()).to_path_buf();
    let requested_path = "/";

    let (config, router, error_registry) = create_mock_context(|c| {
        c.server.locations = vec![LocationConfig {
            path: PathBuf::from(requested_path),
            ty: Some(LocationConfigType::Prefix),
            root: dir_path.clone(),
            autoindex: true,
            index: vec![],
        }];
    })
    .await;
    let index_cache = IndexCache::new(&JINJA_ENV, 10);
    let context = ServerContext::new(config, router, error_registry, index_cache);

    let result = handle_request(&mut stream, &context).await;

    assert!(
        result.is_ok(),
        "handle_request should return Ok for directory listing"
    );

    let response_body = String::from_utf8_lossy(&stream.write_buf);
    assert!(
        response_body.starts_with("HTTP/1.1 200 OK\r\n"),
        "Expected 200 OK for directory listing"
    );
    assert!(
        response_body.contains(&format!("<h1>Index of {}</h1>", requested_path)),
        "Response should contain directory listing"
    );
    assert!(
        response_body.contains("test_file.txt"),
        "Response should contain the file name"
    );
}

#[test]
fn test_sanitize_path_all_cases() {
    let base_root = PathBuf::from("/var/www/html");

    let cases = vec![
        // (입력값, 기대하는 결과값)
        ("/index.html", Some("/var/www/html/index.html")), // Leading slash
        ("index.html", Some("/var/www/html/index.html")),  // No leading slash
        ("//config.kdl", Some("/var/www/html/config.kdl")), // Double slash
        ("images/../logo.png", Some("/var/www/html/logo.png")), // Traversal
        ("../../../etc/passwd", None),                     // Escape attempt
    ];

    for (input, expected) in cases {
        let result = sanitize_path(input, &base_root);
        let expected_path = expected.map(PathBuf::from);
        assert_eq!(result, expected_path, "Failed on input: {}", input);
    }
}

const ALLOW: &str = "Allow: GET, HEAD, OPTIONS\r\n";

struct Fixture {
    _dir: tempfile::TempDir,
    context: ServerContext,
    registry: ErrorRegistry,
}

async fn fixture(autoindex: bool) -> Fixture {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("file.txt"), "hello world").unwrap();
    std::fs::write(dir.path().join("big.bin"), vec![b'x'; 20_000]).unwrap();
    std::fs::create_dir(dir.path().join("empty")).unwrap();
    let root = dir.path().to_path_buf();
    let (config, router, registry) = create_mock_context(|c| {
        c.server.locations = vec![LocationConfig {
            path: PathBuf::from("/"),
            ty: Some(LocationConfigType::Prefix),
            root,
            autoindex,
            index: vec![],
        }];
    })
    .await;
    let context = ServerContext::new(
        config,
        router,
        registry.clone(),
        IndexCache::new(&JINJA_ENV, 10),
    );
    Fixture {
        _dir: dir,
        context,
        registry,
    }
}

/// Bytes the server would put on the wire, mirroring `handle_connection`.
async fn wire(f: &Fixture, raw: &'static [u8]) -> Vec<u8> {
    let mut stream = RwMock::new(raw);
    damas::server::handle_connection(&mut stream, f.context.clone()).await;
    stream.write_buf
}

fn split(response: &[u8]) -> (String, &[u8]) {
    let end = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response has no header terminator")
        + 4;
    (
        String::from_utf8_lossy(&response[..end]).into_owned(),
        &response[end..],
    )
}

/// HEAD must equal GET minus the body (RFC 9110 §9.3.2).
async fn assert_head_matches_get(f: &Fixture, get: &'static [u8], head: &'static [u8]) {
    let get = wire(f, get).await;
    let head = wire(f, head).await;
    let (get_headers, get_body) = split(&get);
    let (head_headers, head_body) = split(&head);
    assert!(!get_body.is_empty(), "GET should have a body");
    assert_eq!(head_headers, get_headers);
    assert!(head_body.is_empty(), "HEAD must not send a body");
}

#[compio::test]
async fn test_head_file_matches_get() {
    let f = fixture(false).await;
    assert_head_matches_get(
        &f,
        b"GET /file.txt HTTP/1.1\r\n\r\n",
        b"HEAD /file.txt HTTP/1.1\r\n\r\n",
    )
    .await;
    let head = wire(&f, b"HEAD /file.txt HTTP/1.1\r\n\r\n").await;
    assert!(String::from_utf8_lossy(&head).contains("Content-Length: 11\r\n"));
}

#[compio::test]
async fn test_head_large_file_sends_no_body() {
    let f = fixture(false).await;
    let head = wire(&f, b"HEAD /big.bin HTTP/1.1\r\n\r\n").await;
    let (headers, body) = split(&head);
    assert!(headers.contains("Content-Length: 20000\r\n"));
    assert!(body.is_empty());
}

#[compio::test]
async fn test_head_autoindex_matches_get() {
    let f = fixture(true).await;
    assert_head_matches_get(&f, b"GET / HTTP/1.1\r\n\r\n", b"HEAD / HTTP/1.1\r\n\r\n").await;
}

#[compio::test]
async fn test_head_not_found_matches_get() {
    let f = fixture(false).await;
    assert_head_matches_get(
        &f,
        b"GET /missing HTTP/1.1\r\n\r\n",
        b"HEAD /missing HTTP/1.1\r\n\r\n",
    )
    .await;
    let head = wire(&f, b"HEAD /missing HTTP/1.1\r\n\r\n").await;
    assert!(head.starts_with(b"HTTP/1.1 404 Not Found\r\n"));
}

#[compio::test]
async fn test_head_forbidden_matches_get() {
    let f = fixture(false).await;
    assert_head_matches_get(
        &f,
        b"GET /empty HTTP/1.1\r\n\r\n",
        b"HEAD /empty HTTP/1.1\r\n\r\n",
    )
    .await;
    let head = wire(&f, b"HEAD /empty HTTP/1.1\r\n\r\n").await;
    assert!(head.starts_with(b"HTTP/1.1 403 Forbidden\r\n"));
}

#[compio::test]
async fn test_head_malformed_request_is_bad_request() {
    let f = fixture(false).await;
    let mut stream = RwMock::new(b"HEAD HTTP/1.1\r\n\r\n");
    let error = handle_request(&mut stream, &f.context).await.unwrap_err();
    assert_eq!(error.status_code(), 400);
}

#[compio::test]
async fn test_options_responds_with_allow() {
    let f = fixture(true).await;
    let expected = format!("HTTP/1.1 204 No Content\r\n{ALLOW}Connection: close\r\n\r\n");
    for raw in [
        b"OPTIONS * HTTP/1.1\r\n\r\n".as_slice(),
        b"OPTIONS /file.txt HTTP/1.1\r\n\r\n".as_slice(),
        b"OPTIONS / HTTP/1.1\r\n\r\n".as_slice(),
    ] {
        let mut stream = RwMock::new(raw);
        handle_request(&mut stream, &f.context).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&stream.write_buf),
            expected,
            "request: {}",
            String::from_utf8_lossy(raw)
        );
    }
}

#[compio::test]
async fn test_options_missing_resource_is_not_found() {
    let f = fixture(false).await;
    let mut stream = RwMock::new(b"OPTIONS /missing HTTP/1.1\r\n\r\n");
    let error = handle_request(&mut stream, &f.context).await.unwrap_err();
    assert_eq!(error.status_code(), 404);
    assert!(stream.write_buf.is_empty());
}

#[compio::test]
async fn test_unsupported_method_lists_allow() {
    let f = fixture(false).await;
    for raw in [
        b"POST /file.txt HTTP/1.1\r\n\r\n".as_slice(),
        b"DELETE /file.txt HTTP/1.1\r\n\r\n".as_slice(),
    ] {
        let mut stream = RwMock::new(raw);
        let error = handle_request(&mut stream, &f.context).await.unwrap_err();
        assert_eq!(error.status_code(), 405);
        let response = damas::response::error_response(&f.registry, &error, false).await;
        let (headers, _) = split(&response);
        assert!(headers.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));
        assert!(headers.contains(ALLOW), "missing Allow in: {headers}");
    }
}

#[compio::test]
async fn test_allow_only_on_405() {
    let f = fixture(false).await;
    let not_found = wire(&f, b"GET /missing HTTP/1.1\r\n\r\n").await;
    assert!(!String::from_utf8_lossy(&not_found).contains("Allow:"));
}

#[compio::test]
async fn test_head_invalid_header_has_no_body() {
    let f = fixture(false).await;
    let response = wire(&f, b"HEAD /file.txt HTTP/1.1\r\nBad Header: x\r\n\r\n").await;
    let (headers, body) = split(&response);
    assert!(headers.starts_with("HTTP/1.1 400 Bad Request\r\n"));
    assert!(body.is_empty());
}

#[compio::test]
async fn test_head_shutdown_failure_does_not_append_error() {
    let f = fixture(false).await;
    let raw = b"HEAD /file.txt HTTP/1.1\r\n\r\n";
    let expected = wire(&f, raw).await;
    let mut stream = RwMock::new(raw);
    stream.fail_shutdown = true;
    damas::server::handle_connection(&mut stream, f.context.clone()).await;
    assert_eq!(stream.write_buf, expected);
}

#[compio::test]
async fn test_head_partial_write_failure_does_not_append_error() {
    let f = fixture(false).await;
    let mut stream = RwMock::new(b"HEAD /file.txt HTTP/1.1\r\n\r\n");
    stream.fail_write = true;
    damas::server::handle_connection(&mut stream, f.context.clone()).await;
    assert_eq!(stream.write_buf, b"HTTP/");
}
