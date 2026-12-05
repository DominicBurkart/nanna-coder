#[cfg(unix)]
use crate::race::{first_of, Either};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::UnixStream;

pub const DEFAULT_SOCKET: &str = "/run/nanna/mcp.sock";
pub const CLIENT_KEY: &str = "nanna_client";
pub const MAX_CLIENT_TAG: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum AttachError {
    #[error("cannot reach the nanna daemon at {path}: {source}")]
    Unreachable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the nanna daemon closed the connection while the client was still connected")]
    DaemonClosed,
    #[error("attach io error: {0}")]
    Io(#[from] std::io::Error),
}

pub fn client_tag(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(MAX_CLIENT_TAG)
        .collect();
    if cleaned.is_empty() {
        "unnamed".to_string()
    } else {
        cleaned
    }
}

pub fn preamble(client: &str) -> String {
    format!("{{\"{CLIENT_KEY}\":\"{}\"}}\n", client_tag(client))
}

pub fn parse_preamble(line: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    object.get(CLIENT_KEY)?.as_str().map(client_tag)
}

#[cfg(unix)]
pub async fn attach<I, O>(
    socket: &Path,
    client: &str,
    mut input: I,
    mut output: O,
) -> Result<(), AttachError>
where
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
{
    let stream = UnixStream::connect(socket)
        .await
        .map_err(|source| AttachError::Unreachable {
            path: socket.to_path_buf(),
            source,
        })?;
    let (mut from_socket, mut to_socket) = stream.into_split();
    if to_socket
        .write_all(preamble(client).as_bytes())
        .await
        .is_err()
    {
        return Err(AttachError::DaemonClosed);
    }
    let stdin_closed = AtomicBool::new(false);
    let up = async {
        let copied = tokio::io::copy(&mut input, &mut to_socket).await;
        stdin_closed.store(true, Ordering::SeqCst);
        let _ = to_socket.shutdown().await;
        copied
    };
    let down = async {
        let copied = tokio::io::copy(&mut from_socket, &mut output).await;
        let _ = output.flush().await;
        copied
    };
    tokio::pin!(up, down);
    match first_of(&mut down, &mut up).await {
        Either::Left(closed) => after_daemon_closed(closed, &stdin_closed),
        Either::Right(sent) => after_stdin_closed(sent, down).await,
    }
}

fn after_daemon_closed(
    closed: std::io::Result<u64>,
    stdin_closed: &AtomicBool,
) -> Result<(), AttachError> {
    match closed {
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {
            Err(AttachError::DaemonClosed)
        }
        Err(error) => Err(AttachError::Io(error)),
        Ok(_) if stdin_closed.load(Ordering::SeqCst) => Ok(()),
        Ok(_) => Err(AttachError::DaemonClosed),
    }
}

async fn after_stdin_closed(
    sent: std::io::Result<u64>,
    down: impl std::future::Future<Output = std::io::Result<u64>>,
) -> Result<(), AttachError> {
    if sent.is_err() {
        return Err(AttachError::DaemonClosed);
    }
    down.await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PING: &str = "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n";

    #[test]
    fn client_tags_are_reduced_to_plain_characters() {
        assert_eq!(client_tag("mcp-client"), "mcp-client");
        assert_eq!(client_tag("a b\"c\n{}"), "abc");
        assert_eq!(client_tag(""), "unnamed");
        assert_eq!(client_tag(&"x".repeat(500)).len(), MAX_CLIENT_TAG);
    }

    #[test]
    fn the_preamble_round_trips_and_nothing_else_parses_as_one() {
        assert_eq!(
            parse_preamble(&preamble("mcp-client")).as_deref(),
            Some("mcp-client")
        );
        assert_eq!(parse_preamble(PING), None);
        assert_eq!(parse_preamble("not json"), None);
        assert_eq!(parse_preamble("{\"nanna_client\":\"a\",\"id\":1}"), None);
        assert_eq!(parse_preamble("{\"nanna_client\":5}"), None);
    }

    #[cfg(unix)]
    mod over_a_socket {
        use super::super::*;
        use super::PING;
        use crate::mcp::listen::{accept_loop, bind_private};
        use crate::mcp::NannaMcpServer;
        use crate::task::TaskManager;
        use async_trait::async_trait;
        use model::provider::{ModelProvider, ModelResult};
        use model::types::{ChatRequest, ChatResponse, ModelInfo};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct NoopProvider;

        #[async_trait]
        impl ModelProvider for NoopProvider {
            async fn chat(&self, _: ChatRequest) -> ModelResult<ChatResponse> {
                unimplemented!()
            }
            async fn list_models(&self) -> ModelResult<Vec<ModelInfo>> {
                Ok(vec![])
            }
            async fn health_check(&self) -> ModelResult<()> {
                Ok(())
            }
            fn provider_name(&self) -> &'static str {
                "noop"
            }
        }

        async fn daemon(
            dir: &Path,
        ) -> (PathBuf, tokio::task::JoinHandle<std::convert::Infallible>) {
            let path = dir.join("mcp.sock");
            let server = Arc::new(NannaMcpServer::new(
                Arc::new(TaskManager::new(0)),
                Arc::new(NoopProvider),
                crate::auditor::test_support::fixture_gate(),
                10,
            ));
            let listener = bind_private(&path).await.unwrap();
            (path, tokio::spawn(accept_loop(server, listener)))
        }

        #[tokio::test]
        async fn stdin_closing_drains_the_reply_and_exits_cleanly() {
            let dir = tempfile::tempdir().unwrap();
            let (path, _daemon) = daemon(dir.path()).await;
            let (mut feed, input) = tokio::io::duplex(4096);
            let (output, mut collected) = tokio::io::duplex(4096);
            feed.write_all(PING.as_bytes()).await.unwrap();
            drop(feed);
            attach(&path, "mcp-client", input, output).await.unwrap();
            let mut text = String::new();
            collected.read_to_string(&mut text).await.unwrap();
            let reply: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
            assert_eq!(reply["id"], 7);
            assert_eq!(text.lines().count(), 1);
            assert!(!text.contains(CLIENT_KEY));
        }

        #[tokio::test]
        async fn an_unreachable_daemon_is_reported_with_the_socket_path() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("absent.sock");
            let (_feed, input) = tokio::io::duplex(64);
            let (output, _collected) = tokio::io::duplex(64);
            let error = attach(&path, "mcp-client", input, output)
                .await
                .unwrap_err();
            assert!(matches!(error, AttachError::Unreachable { .. }));
            assert!(error.to_string().contains("absent.sock"));
        }

        #[tokio::test]
        async fn the_daemon_closing_while_stdin_is_open_is_an_error() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mcp.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let hangup = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                drop(stream);
            });
            let (_feed, input) = tokio::io::duplex(64);
            let (output, _collected) = tokio::io::duplex(64);
            let result = attach(&path, "mcp-client", input, output).await;
            hangup.await.unwrap();
            assert!(matches!(result, Err(AttachError::DaemonClosed)));
        }

        #[tokio::test]
        async fn an_output_that_cannot_take_the_reply_is_an_io_error() {
            let dir = tempfile::tempdir().unwrap();
            let (path, _daemon) = daemon(dir.path()).await;
            let (mut feed, input) = tokio::io::duplex(4096);
            feed.write_all(PING.as_bytes()).await.unwrap();
            let mut full = [0u8; 0];
            let output = std::io::Cursor::new(&mut full[..]);
            let result = attach(&path, "mcp-client", input, output).await;
            assert!(
                matches!(&result, Err(AttachError::Io(e)) if e.kind() == std::io::ErrorKind::WriteZero),
                "{result:?}"
            );
        }

        #[tokio::test]
        async fn a_client_output_that_goes_away_is_not_blamed_on_the_daemon() {
            let dir = tempfile::tempdir().unwrap();
            let (path, _daemon) = daemon(dir.path()).await;
            let (mut feed, input) = tokio::io::duplex(4096);
            feed.write_all(PING.as_bytes()).await.unwrap();
            let (output, reader) = tokio::io::duplex(4096);
            drop(reader);
            let result = attach(&path, "mcp-client", input, output).await;
            assert!(
                matches!(&result, Err(AttachError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe),
                "{result:?}"
            );
        }

        #[tokio::test]
        async fn a_daemon_that_reads_the_preamble_and_hangs_up_is_reported_as_closed() {
            use tokio::io::AsyncBufReadExt;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mcp.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let hangup = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut line = String::new();
                let mut reader = tokio::io::BufReader::new(stream);
                reader.read_line(&mut line).await.unwrap();
                line
            });
            let (_feed, input) = tokio::io::duplex(64);
            let (output, _collected) = tokio::io::duplex(64);
            let result = attach(&path, "mcp-client", input, output).await;
            assert_eq!(hangup.await.unwrap(), preamble("mcp-client"));
            assert!(matches!(result, Err(AttachError::DaemonClosed)));
        }

        #[tokio::test]
        async fn a_daemon_gone_before_the_preamble_is_reported_as_closed() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mcp.sock");
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            let (_feed, input) = tokio::io::duplex(64);
            let (output, _collected) = tokio::io::duplex(64);
            let client = attach(&path, "mcp-client", input, output);
            tokio::pin!(client);
            assert!(futures::poll!(client.as_mut()).is_pending());
            drop(listener.accept().unwrap());
            let result = client.await;
            assert!(matches!(result, Err(AttachError::DaemonClosed)));
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn a_daemon_that_stops_reading_is_reported_as_closed() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mcp.sock");
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            let (mut feed, input) = tokio::io::duplex(64);
            let (output, _collected) = tokio::io::duplex(64);
            let client = attach(&path, "mcp-client", input, output);
            tokio::pin!(client);
            assert!(futures::poll!(client.as_mut()).is_pending());
            let (peer, _) = listener.accept().unwrap();
            let early = tokio::time::timeout(std::time::Duration::from_millis(200), &mut client);
            assert!(early.await.is_err());
            peer.shutdown(std::net::Shutdown::Read).unwrap();
            feed.write_all(PING.as_bytes()).await.unwrap();
            let result = client.await;
            assert!(matches!(result, Err(AttachError::DaemonClosed)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_daemon_that_closed_first_is_fine_only_when_stdin_had_already_closed() {
        let closed = AtomicBool::new(true);
        let open = AtomicBool::new(false);
        assert!(after_daemon_closed(Ok(3), &closed).is_ok());
        assert!(matches!(
            after_daemon_closed(Ok(3), &open),
            Err(AttachError::DaemonClosed)
        ));
        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        assert!(matches!(
            after_daemon_closed(Err(reset), &closed),
            Err(AttachError::DaemonClosed)
        ));
        let other = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        assert!(matches!(
            after_daemon_closed(Err(other), &closed),
            Err(AttachError::Io(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn after_stdin_closes_the_daemon_side_is_drained_and_its_failure_reported() {
        let broken = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        assert!(matches!(
            after_stdin_closed(Err(broken), std::future::ready(Ok(1))).await,
            Err(AttachError::DaemonClosed)
        ));
        assert!(after_stdin_closed(Ok(1), std::future::ready(Ok(1)))
            .await
            .is_ok());
        let failed = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        assert!(after_stdin_closed(Ok(1), std::future::ready(Err(failed)))
            .await
            .is_err());
    }
}
