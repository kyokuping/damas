use crate::{error::ErrorRegistry, index::IndexCache};
use bytes::{Bytes, BytesMut};
use compio::fs::Metadata;
use http::StatusCode;
use std::fmt::Write;
use std::path::PathBuf;

const ALLOW_HEADER: &str = "Allow: GET, HEAD, OPTIONS\r\n";

pub fn options_response() -> Bytes {
    tracing::Span::current().record("status", 204);
    Bytes::from(format!(
        "HTTP/1.1 204 No Content\r\n{ALLOW_HEADER}Connection: close\r\n\r\n"
    ))
}

fn build_http_response(
    status: u16,
    mime: &str,
    body: Bytes,
    keep_alive: bool,
    head_only: bool,
) -> Bytes {
    let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let reason = status_code.canonical_reason().unwrap_or("Unknown Error");

    let mut res = BytesMut::with_capacity(128 + if head_only { 0 } else { body.len() });

    write!(
        &mut res,
        "HTTP/1.1 {} {}\r\n\
            Content-Type: {}\r\n\
            Content-Length: {}\r\n\
            Connection: {}\r\n{}\r\n",
        status,
        reason,
        mime,
        body.len(),
        if keep_alive { "keep-alive" } else { "close" },
        if status == 405 { ALLOW_HEADER } else { "" }
    )
    .ok();

    if !head_only {
        res.extend_from_slice(&body);
    }
    tracing::Span::current().record("status", status);
    res.freeze()
}

pub fn response(metadata: &Metadata, mime: &str, status: u16) -> Bytes {
    let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let reason = status_code.canonical_reason().unwrap_or("Unknown Error");

    let mut res = BytesMut::with_capacity(128);

    write!(
        &mut res,
        "HTTP/1.1 {} {}\r\n\
            Content-Type: {}\r\n\
            Content-Length: {}\r\n\
            Connection: keep-alive\r\n\r\n",
        status,
        reason,
        mime,
        metadata.len(),
    )
    .ok();
    tracing::Span::current().record("status", status);
    res.freeze()
}

pub async fn error_response(
    registry: &ErrorRegistry,
    error: &crate::error::DamasError,
    head_only: bool,
) -> Bytes {
    let head_only = head_only
        || matches!(
            error,
            crate::error::DamasError::RequestParse {
                head_only: true,
                ..
            }
        );
    let status = error.status_code();
    let body = registry.resolve(status).await;
    let mime = "text/html; charset=utf-8";
    build_http_response(status, mime, body, false, head_only)
}

pub async fn index_page_response(
    index_cache: &IndexCache,
    dir_path: &PathBuf,
    should_visible_path: &str,
    head_only: bool,
) -> Bytes {
    let index = index_cache
        .render_index(dir_path, should_visible_path)
        .await
        .unwrap_or_else(|_| {
            Bytes::from("<html><body><h1>Failed to render index page</h1></body></html>")
        });

    let mime = "text/html; charset=utf-8";
    build_http_response(200, mime, index, true, head_only)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorRegistry;
    use minijinja::Environment;
    use once_cell::sync::Lazy;
    use std::fs::File;
    use tempfile::tempdir;

    static JINJA_ENV: Lazy<Environment<'static>> = Lazy::new(|| {
        let mut env = Environment::new();
        env.add_template("error", include_str!("../template/error.jinja"))
            .unwrap();
        env.add_template("index", include_str!("../template/index.jinja"))
            .unwrap();
        env
    });

    #[compio::test]
    async fn test_build_full_response_404() {
        let registry = ErrorRegistry::new(&JINJA_ENV, 10);

        let mock_body = Bytes::from("<html>404 Not Found</html>");
        registry.get_cache().insert(404, mock_body.clone()).await;

        let error = crate::error::DamasError::NotFound("File not found".to_string());
        let response = error_response(&registry, &error, false).await;
        let res_str = String::from_utf8_lossy(&response);

        assert!(res_str.starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert!(res_str.contains("Content-Type: text/html; charset=utf-8\r\n"));
        assert!(res_str.contains("Content-Length: 26\r\n"));
        assert!(res_str.contains("Connection: close\r\n\r\n"));
        assert!(res_str.ends_with("<html>404 Not Found</html>"));
    }

    #[compio::test]
    async fn test_build_full_response_unknown_code() {
        let registry = ErrorRegistry::new(&JINJA_ENV, 10);

        let error = crate::error::DamasError::Internal("Unknown error".to_string().into());
        let response = error_response(&registry, &error, false).await;
        let res_str = String::from_utf8_lossy(&response);

        assert!(res_str.contains("500 Internal Server Error"));
    }

    #[compio::test]
    async fn test_response() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test_file.txt");
        let _file = File::create(&file_path).unwrap();
        let metadata = compio::fs::metadata(&file_path).await.unwrap();

        let mime_type = "text/plain";
        let status = 200;

        let response = response(&metadata, mime_type, status);
        let res_str = String::from_utf8_lossy(&response);

        assert!(res_str.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(res_str.contains("Content-Type: text/plain\r\n"));
        assert!(res_str.contains("Content-Length: 0\r\n"));
        assert!(res_str.contains("Connection: keep-alive\r\n\r\n"));
    }

    #[compio::test]
    async fn test_index_page_response_success() {
        let dir = tempdir().unwrap();
        let dir_path = dir.path().to_path_buf();

        File::create(dir.path().join("file1.txt")).unwrap();
        File::create(dir.path().join("file2.txt")).unwrap();

        let index_cache = IndexCache::new(&JINJA_ENV, 10);
        let response = index_page_response(&index_cache, &dir_path, "/", false).await;
        let res_str = String::from_utf8_lossy(&response);

        assert!(res_str.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(res_str.contains("Content-Type: text/html; charset=utf-8\r\n"));
        assert!(res_str.contains("file1.txt"));
        assert!(res_str.contains("file2.txt"));
    }

    #[compio::test]
    async fn test_index_page_response_failure() {
        let dir_path = PathBuf::from("non_existent_directory_for_testing");
        let index_cache = IndexCache::new(&JINJA_ENV, 10);

        let response = index_page_response(&index_cache, &dir_path, "/", false).await;
        let res_str = String::from_utf8_lossy(&response);

        assert!(res_str.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(res_str.contains("<h1>Failed to render index page</h1>"));
    }

    #[test]
    fn test_options_response() {
        let res = options_response();
        assert_eq!(
            res,
            Bytes::from_static(
                b"HTTP/1.1 204 No Content\r\nAllow: GET, HEAD, OPTIONS\r\nConnection: close\r\n\r\n"
            )
        );
    }

    #[test]
    fn test_build_http_response_head_only_keeps_length_drops_body() {
        let body = Bytes::from("<html>hi</html>");
        let full = build_http_response(200, "text/html", body.clone(), true, false);
        let head = build_http_response(200, "text/html", body.clone(), true, true);
        assert!(full.ends_with(&body));
        assert!(head.ends_with(b"\r\n\r\n"));
        assert!(String::from_utf8_lossy(&head).contains("Content-Length: 15\r\n"));
        assert_eq!(&full[..full.len() - body.len()], &head[..]);
    }

    #[test]
    fn test_allow_header_only_on_405() {
        let res = build_http_response(405, "text/html", Bytes::new(), false, false);
        assert!(String::from_utf8_lossy(&res).contains("Allow: GET, HEAD, OPTIONS\r\n"));
        for status in [200, 404, 500] {
            let res = build_http_response(status, "text/html", Bytes::new(), false, false);
            assert!(
                !String::from_utf8_lossy(&res).contains("Allow:"),
                "{status}"
            );
        }
    }
}
