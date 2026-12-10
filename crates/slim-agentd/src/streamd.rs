//! On-demand screen frame streaming daemon (`slim-streamd`, Section 6.1 & Phase 5).
//!
//! Activated **only** while a viewer client is connected on `virtio-vsock:7001` (or a Unix socket
//! in host tests), incurring zero CPU/memory capture overhead during headless CI and AI agent runs.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use slim_proto::{
    read_json_frame, write_json_frame, FrameError, StreamConfig, StreamFrame, StreamMessage,
    UiBridgeRequest, UiBridgeResponse,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixListener;
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

use crate::handler::{capture_screencap_fallback, inject_input_fallback};
use crate::ui_bridge_client::{PersistentUiBridge, UiBridgeTarget};

/// Serve a single connected live-viewer session until `Stop` or EOF.
pub async fn serve_stream_connection<S>(mut stream: S, ui_bridge: UiBridgeTarget)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let initial: StreamMessage = match read_json_frame(&mut stream).await {
        Ok(msg) => msg,
        Err(FrameError::UnexpectedEof) => return,
        Err(err) => {
            warn!(error = %err, "failed to read initial StreamMessage");
            return;
        }
    };

    let config = match initial {
        StreamMessage::Start { config } => config,
        StreamMessage::Stop => return,
        StreamMessage::Input { event } => {
            if ui_bridge
                .call(&UiBridgeRequest::Input {
                    event: event.clone(),
                })
                .await
                .is_err()
            {
                let _ = inject_input_fallback(&event).await;
            }
            return;
        }
    };

    stream_loop(&mut stream, &ui_bridge, config).await;
}

async fn stream_loop<S>(stream: &mut S, ui_bridge: &UiBridgeTarget, cfg: StreamConfig)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let fps = cfg.fps.clamp(1, 60) as u64;
    let period = Duration::from_millis((1000 / fps).max(1));
    let started = Instant::now();
    let mut seq = 0u64;
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut persistent_bridge = PersistentUiBridge::new(ui_bridge.clone());

    debug!(fps, format = ?cfg.format, "activated on-demand frame stream");

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                seq += 1;
                let frame = match persistent_bridge
                    .call(&UiBridgeRequest::Screenshot {
                        format: cfg.format,
                        max_dimension: cfg.max_dimension,
                    })
                    .await
                {
                    Ok(UiBridgeResponse::Screenshot {
                        format,
                        width,
                        height,
                        data_base64,
                        ..
                    }) => StreamFrame::Frame {
                        seq,
                        format,
                        width,
                        height,
                        timestamp_ms: started.elapsed().as_millis() as u64,
                        data_base64,
                    },
                    Ok(UiBridgeResponse::Error { message, .. }) => StreamFrame::Error { message },
                    Ok(_) => StreamFrame::Error {
                        message: "unexpected UiBridge response".into(),
                    },
                    Err(bridge_err) => match capture_screencap_fallback().await {
                        Ok((format, width, height, data_base64)) => StreamFrame::Frame {
                            seq,
                            format,
                            width,
                            height,
                            timestamp_ms: started.elapsed().as_millis() as u64,
                            data_base64,
                        },
                        Err(fallback_err) => StreamFrame::Error {
                            message: format!(
                                "{bridge_err}; screencap fallback failed: {fallback_err}"
                            ),
                        },
                    },
                };

                if let Err(err) = write_json_frame(stream, &frame).await {
                    debug!(error = %err, "viewer stream closed");
                    break;
                }
            }
            incoming = read_json_frame::<_, StreamMessage>(stream) => {
                match incoming {
                    Ok(StreamMessage::Input { event }) => {
                        if ui_bridge
                            .call(&UiBridgeRequest::Input {
                                event: event.clone(),
                            })
                            .await
                            .is_err()
                        {
                            let _ = inject_input_fallback(&event).await;
                        }
                    }
                    Ok(StreamMessage::Stop) | Err(FrameError::UnexpectedEof) => {
                        debug!("viewer stopped stream");
                        break;
                    }
                    Ok(StreamMessage::Start { .. }) => {}
                    Err(err) => {
                        debug!(error = %err, "viewer input read ended");
                        break;
                    }
                }
            }
        }
    }
}

/// Serve `slim-streamd` on a Unix domain socket (used in host/CI integration tests).
pub async fn serve_stream_unix_socket(
    socket_path: PathBuf,
    ui_bridge: UiBridgeTarget,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    let _ = std::fs::remove_file(&socket_path);
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(&socket_path)?;
    info!(socket = %socket_path.display(), "slim-streamd listening on Unix socket");

    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    let bridge = ui_bridge.clone();
                    tokio::spawn(async move {
                        serve_stream_connection(stream, bridge).await;
                    });
                }
            }
        }
    }
    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine;
    use slim_proto::{ImageFormat, InputEvent};
    use tempfile::tempdir;
    use tokio::net::UnixStream;

    #[tokio::test]
    async fn on_demand_stream_delivers_frames_and_forwards_input() {
        let tmp = tempdir().unwrap();
        let bridge_sock = tmp.path().join("bridge.sock");
        let stream_sock = tmp.path().join("stream.sock");

        let bridge_listener = UnixListener::bind(&bridge_sock).unwrap();
        let (input_tx, input_rx) = oneshot::channel::<InputEvent>();
        let input_tx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(input_tx)));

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
                        data_base64: BASE64.encode(b"\xff\xd8\xffmock-jpeg"),
                    },
                    UiBridgeRequest::Input { event } => {
                        if let Some(tx) = input_tx.lock().await.take() {
                            let _ = tx.send(event);
                        }
                        UiBridgeResponse::Ok
                    }
                    _ => UiBridgeResponse::Ok,
                };
                write_json_frame(&mut s, &resp).await.unwrap();
            }
        });

        let (shut_tx, shut_rx) = oneshot::channel();
        let s_clone = stream_sock.clone();
        let b_clone = UiBridgeTarget::Path(bridge_sock);
        tokio::spawn(async move {
            let _ = serve_stream_unix_socket(s_clone, b_clone, shut_rx).await;
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut client = UnixStream::connect(&stream_sock).await.unwrap();
        write_json_frame(
            &mut client,
            &StreamMessage::Start {
                config: StreamConfig {
                    fps: 30,
                    format: ImageFormat::Jpeg,
                    max_dimension: Some(720),
                },
            },
        )
        .await
        .unwrap();

        let frame: StreamFrame = read_json_frame(&mut client).await.unwrap();
        assert!(matches!(
            frame,
            StreamFrame::Frame {
                seq: 1,
                width: 720,
                height: 1280,
                ..
            }
        ));

        write_json_frame(
            &mut client,
            &StreamMessage::Input {
                event: InputEvent::Tap { x: 100, y: 200 },
            },
        )
        .await
        .unwrap();

        let received = tokio::time::timeout(Duration::from_secs(2), input_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, InputEvent::Tap { x: 100, y: 200 });

        write_json_frame(&mut client, &StreamMessage::Stop)
            .await
            .unwrap();
        let _ = shut_tx.send(());
    }
}
