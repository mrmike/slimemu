use serde::{Deserialize, Serialize};

use crate::agent::{ImageFormat, InputEvent};

/// Configuration for an on-demand screen stream on `virtio-vsock:7001` (`slim-streamd`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamConfig {
    #[serde(default = "default_fps")]
    pub fps: u8,
    #[serde(default = "default_format")]
    pub format: ImageFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dimension: Option<u32>,
}

fn default_fps() -> u8 {
    15
}

fn default_format() -> ImageFormat {
    ImageFormat::Jpeg
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            fps: default_fps(),
            format: default_format(),
            max_dimension: None,
        }
    }
}

/// Control message sent from host viewer to guest `slim-streamd` over `virtio-vsock:7001`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum StreamMessage {
    Start { config: StreamConfig },
    Input { event: InputEvent },
    Stop,
}

/// Frame packet streamed from guest `slim-streamd` to host viewer over `virtio-vsock:7001`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamFrame {
    Frame {
        seq: u64,
        format: ImageFormat,
        width: u32,
        height: u32,
        timestamp_ms: u64,
        data_base64: String,
    },
    Error {
        message: String,
    },
}
