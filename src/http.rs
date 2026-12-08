use crate::ServerContext;
use crate::error::DamasError;
use crate::response::{error_response, options_response};
use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use http::Method;
use miette::NamedSource;

pub async fn handle_request<T: AsyncRead + AsyncWrite>(
    stream: &mut T,
    context: &ServerContext,
) -> Result<(), DamasError> {
    let mut buffer = Vec::with_capacity(context.config.performance.connection_buffer_size);

    loop {
        let compio::BufResult(result, buf) = stream.append(buffer).await;
        let bytes_read = result.map_err(DamasError::Transport)?;
        buffer = buf;
        if bytes_read == 0 {
            tracing::info!("Connection closed by peer");
            return Ok(());
        }

        let mut headers = vec![httparse::EMPTY_HEADER; context.config.performance.max_header_count]
            .into_boxed_slice();
        let mut request = httparse::Request::new(&mut headers);

        match request.parse(&buffer) {
            Ok(httparse::Status::Complete(_)) => {
                tracing::info!("Request parsed successfully");
                break;
            }
            Ok(httparse::Status::Partial) => {
                tracing::debug!("Partial request, continuing to read");
                continue;
            }
            Err(_e) => {
                let request_str = String::from_utf8_lossy(&buffer);
                return Err(DamasError::RequestParse {
                    head_only: request.method == Some("HEAD"),
                    src: NamedSource::new("request", request_str.to_string()),
                    span: (0, request_str.len()).into(),
                });
            }
        }
    }

    let mut headers = vec![httparse::EMPTY_HEADER; context.config.performance.max_header_count]
        .into_boxed_slice();
    let mut request = httparse::Request::new(&mut headers);
    match request.parse(&buffer) {
        Ok(_status) => {
            let method = request.method.unwrap_or("UNKNOWN");
            let uri = request.path.unwrap_or("/");

            tracing::Span::current()
                .record("method", method)
                .record("path", uri);

            tracing::info!("Received request: {} {}", method, uri);
        }
        Err(err) => {
            return Err(DamasError::from_httparse(err, Some(&buffer)));
        }
    }

    let method = match request.method {
        Some("GET") => Method::GET,
        Some("HEAD") => Method::HEAD,
        Some("OPTIONS") => Method::OPTIONS,
        _ => {
            return Err(DamasError::MethodNotAllowed(format!(
                "Unsupported HTTP method: {}",
                request.method.unwrap_or("UNKNOWN")
            )));
        }
    };
    let result = async {
        let path_str = request.path.unwrap_or("/");
        if method == Method::OPTIONS && path_str == "*" {
            stream
                .write_all(options_response())
                .await
                .0
                .map_err(DamasError::Transport)?;
            return Ok(());
        }
        let (matched_handler, remaining_path) =
            context.router.search(path_str).ok_or_else(|| {
                DamasError::NotFound(format!("No matching route found for path: {}", path_str))
            })?;
        matched_handler
            .handle_request(stream, context, path_str, remaining_path, &method)
            .await
    }
    .await;
    match result {
        // HEAD responses never carry a body, errors included.
        Err(error @ DamasError::Transport(_)) => return Err(error),
        Err(error) if method == Method::HEAD => {
            let response = error_response(&context.error_registry, &error, true).await;
            stream
                .write_all(response)
                .await
                .0
                .map_err(DamasError::Transport)?;
        }
        other => other?,
    }
    stream.shutdown().await.map_err(DamasError::Transport)?;
    Ok(())
}
