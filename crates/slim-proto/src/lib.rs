//! Shared protocol schemas, wire framing, and hardware contract types for
//! Slim Android Emulator.

pub mod agent;
pub mod daemon;
pub mod frame;
pub mod stream;
pub mod types;
pub mod vz;

pub use agent::{
    AgentRequest, AgentResponse, ElementSelector, ImageFormat, InputEvent, UiBridgeRequest,
    UiBridgeResponse, UiNode,
};
pub use daemon::{AcquireRequest, DaemonRequest, DaemonResponse, DaemonStatus, LeaseInfo};
pub use frame::{
    decode_json_frame, encode_json_frame, read_json_frame, write_json_frame, FrameError,
    MAX_FRAME_LEN,
};
pub use stream::{StreamConfig, StreamFrame, StreamMessage};
pub use types::{
    Arch, DiskFormat, DisplaySpec, ImageManifest, NetworkMode, PortForward, DEFAULT_CPUS,
    DEFAULT_DISPLAY_DPI, DEFAULT_DISPLAY_HEIGHT, DEFAULT_DISPLAY_WIDTH, DEFAULT_RAM_MB,
    VSOCK_PORT_ADB, VSOCK_PORT_AGENT, VSOCK_PORT_STREAM,
};
pub use vz::{
    VzDiskConfig, VzDisplayConfig, VzRequest, VzResponse, VzStartParams, VzStatus, VzVmState,
    VSOCK_PROXY_ERR, VSOCK_PROXY_OK,
};
