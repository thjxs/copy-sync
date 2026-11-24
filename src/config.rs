use tungstenite::protocol::WebSocketConfig;

pub const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
pub const MAX_TEXT_MESSAGE_BYTES: usize = 6 * MAX_TEXT_BYTES + 128;
pub const MAX_IMAGE_PIXELS: u64 = 40_000_000;

pub const WEB_SOCKET_CONFIG: WebSocketConfig = WebSocketConfig {
    max_send_queue: None,
    max_message_size: Some(MAX_IMAGE_BYTES),
    max_frame_size: Some(MAX_IMAGE_BYTES),
    accept_unmasked_frames: false,
};

pub const RETRY_CONNECT_INTERVAL_IN_SECONDS: u64 = 60;
