pub mod control;
pub mod discovery;
pub mod frame;
pub mod input;
pub mod packet;
pub mod transfer;

pub use control::*;
pub use discovery::*;
pub use frame::*;
pub use input::*;
pub use packet::*;

pub const MIN_FPS: u32 = 15;
pub const MAX_FPS: u32 = 144;
pub const MIN_VIDEO_KBPS: u32 = 1_000;
pub const MAX_VIDEO_KBPS: u32 = 100_000;
pub const HELLO_RESPONSE_WAITS_MS: [u64; 5] = [300, 700, 1000, 1000, 1000];

/// Canonical heartbeat and session liveness timeouts shared by host and client.
pub const HEARTBEAT_INTERVAL_MS: u64 = 1_000;
pub const SESSION_SUSPECT_MS: u64 = 3_000;
pub const CLIENT_SESSION_EXPIRE_MS: u64 = 12_000;
pub const HOST_SESSION_EXPIRE_MS: u64 = 15_000;

pub fn video_kbps(mbps: u32) -> u32 {
    mbps.saturating_mul(1000)
        .clamp(MIN_VIDEO_KBPS, MAX_VIDEO_KBPS)
}

/// Maximum 8K UHD pixel budget for 8-bit 4:2:0, including portrait displays.
pub fn valid_stream_size(width: u32, height: u32) -> bool {
    (2..=8192).contains(&width)
        && (2..=8192).contains(&height)
        && width.is_multiple_of(2)
        && height.is_multiple_of(2)
        && width * height <= 8192 * 4320
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_input_event_serialization() {
        let event = InputEvent::MouseMoveRelative { dx: -42, dy: 105 };
        let bytes = event.to_bytes().expect("serialize");
        let decoded = InputEvent::from_bytes(&bytes).expect("deserialize");
        assert_eq!(event, decoded);
    }

    #[test]
    fn test_input_packet_serialization() {
        let event = InputEvent::MouseMoveRelative { dx: -42, dy: 105 };
        let packet = InputPacket::new(0xDEAD_BEEF_CAFE_BABE, 1, event.clone());
        let bytes = packet.to_packet().expect("serialize");
        let decoded = InputPacket::from_packet(&bytes).expect("deserialize");
        assert_eq!(decoded.session_id, 0xDEAD_BEEF_CAFE_BABE);
        assert_eq!(decoded.sequence, 1);
        assert_eq!(decoded.event, event);

        let mut slice_buf = [0u8; 64];
        let len = packet
            .write_to_slice(&mut slice_buf)
            .expect("write_to_slice");
        let decoded_slice = InputPacket::from_packet(&slice_buf[..len]).expect("deserialize slice");
        assert_eq!(decoded_slice, decoded);
    }

    #[test]
    fn test_control_message_serialization() {
        let msg = ControlMessage::RequestKeyframe {
            session_id: 12345,
            reason: KeyframeReason::PacketLoss,
        };
        let bytes = msg.to_packet().expect("serialize");
        let decoded = match ControlMessage::from_packet(&bytes).expect("deserialize") {
            ControlMessage::RequestKeyframe { session_id, reason } => (session_id, reason),
            _ => panic!("wrong variant"),
        };
        assert_eq!(decoded.0, 12345);
        assert_eq!(decoded.1, KeyframeReason::PacketLoss);
    }

    #[test]
    fn test_switch_monitor_messages() {
        let switch_req = ControlMessage::SwitchMonitor {
            session_id: 42,
            monitor_index: 1,
        };
        let pkt = switch_req.to_packet().expect("serialize");
        let decoded = ControlMessage::from_packet(&pkt).expect("deserialize");
        match decoded {
            ControlMessage::SwitchMonitor {
                session_id,
                monitor_index,
            } => {
                assert_eq!(session_id, 42);
                assert_eq!(monitor_index, 1);
            }
            _ => panic!("Expected SwitchMonitor"),
        }

        let switch_ack = ControlMessage::SwitchMonitorAck {
            session_id: 42,
            monitor_index: 1,
            width: 2560,
            height: 1440,
        };
        let ack_pkt = switch_ack.to_packet().expect("serialize ack");
        let decoded_ack = ControlMessage::from_packet(&ack_pkt).expect("deserialize ack");
        match decoded_ack {
            ControlMessage::SwitchMonitorAck {
                session_id,
                monitor_index,
                width,
                height,
            } => {
                assert_eq!(session_id, 42);
                assert_eq!(monitor_index, 1);
                assert_eq!(width, 2560);
                assert_eq!(height, 1440);
            }
            _ => panic!("Expected SwitchMonitorAck"),
        }
    }

    #[test]
    fn test_client_server_hello_roundtrip() {
        let client_hello = ClientHello {
            client_name: "test-client".into(),
            client_version: "0.2.0".into(),
            protocol_version: u32::from(PROTOCOL_VERSION),
            client_token: 42,
            supported_codecs: vec![VideoCodec::H264, VideoCodec::HEVC],
            preferred_codec: Some(VideoCodec::HEVC),
            screen_width: 2560,
            screen_height: 1440,
            target_fps: 120,
            display_refresh_rate: 144,
            supports_tearing: true,
            dpi_scale: 1.25,
            video_port: 54000,
            supports_nack: true,
        };
        let client_msg = ControlMessage::ClientHello(client_hello.clone());
        let client_pkt = client_msg.to_packet().expect("serialize client hello");
        match ControlMessage::from_packet(&client_pkt).expect("deserialize client hello") {
            ControlMessage::ClientHello(h) => {
                assert_eq!(h.client_name, client_hello.client_name);
                assert_eq!(h.client_version, client_hello.client_version);
                assert_eq!(h.protocol_version, u32::from(PROTOCOL_VERSION));
                assert_eq!(h.client_token, 42);
                assert_eq!(h.supported_codecs, client_hello.supported_codecs);
                assert_eq!(h.preferred_codec, client_hello.preferred_codec);
                assert_eq!(h.screen_width, 2560);
                assert_eq!(h.screen_height, 1440);
                assert_eq!(h.target_fps, 120);
                assert_eq!(h.display_refresh_rate, 144);
                assert!(h.supports_tearing);
                assert_eq!(h.dpi_scale, 1.25);
                assert_eq!(h.video_port, 54000);
                assert!(h.supports_nack);
            }
            _ => panic!("Expected ClientHello"),
        }

        let server_hello = ControlMessage::ServerHello(ServerHello {
            server_name: "test-server".into(),
            server_version: "0.1.0".into(),
            protocol_version: u32::from(PROTOCOL_VERSION),
            session_id: 100,
            selected_codec: VideoCodec::HEVC,
            strategy: StreamingStrategy::UltraLan,
            width: 1920,
            height: 1080,
            target_fps: 120,
            nack_enabled: true,
            video_port: 55555,
        });

        let pkt = server_hello.to_packet().expect("serialize");
        let decoded = ControlMessage::from_packet(&pkt).expect("deserialize");
        match decoded {
            ControlMessage::ServerHello(h) => {
                assert_eq!(h.server_name, "test-server");
                assert_eq!(h.server_version, "0.1.0");
                assert_eq!(h.protocol_version, u32::from(PROTOCOL_VERSION));
                assert_eq!(h.session_id, 100);
                assert_eq!(h.selected_codec, VideoCodec::HEVC);
                assert_eq!(h.strategy, StreamingStrategy::UltraLan);
                assert_eq!(h.width, 1920);
                assert_eq!(h.height, 1080);
                assert_eq!(h.target_fps, 120);
                assert!(h.nack_enabled);
                assert_eq!(h.video_port, 55555);
            }
            _ => panic!("Expected ServerHello"),
        }

        assert!(valid_stream_size(2, 2));
        assert!(valid_stream_size(8192, 4320));
        assert!(!valid_stream_size(0, 1080));
        assert!(!valid_stream_size(1921, 1080));
        assert!(!valid_stream_size(8194, 1080));
        assert!(!valid_stream_size(8192, 4322));
    }

    #[test]
    fn test_local_cursor_message() {
        let cursor = ControlMessage::SetLocalCursor {
            session_id: 1,
            enabled: true,
        };
        let cursor_pkt = cursor.to_packet().expect("serialize cursor");
        let dec_cursor = ControlMessage::from_packet(&cursor_pkt).expect("deserialize cursor");
        match dec_cursor {
            ControlMessage::SetLocalCursor { enabled, .. } => {
                assert!(enabled);
            }
            _ => panic!("Expected SetLocalCursor"),
        }
    }

    #[test]
    fn test_malicious_bincode_oom_protection() {
        // Пакет с префиксом MSG_TYPE_CONTROL и огромной длиной вектора (0xFFFF_FFFF_FFFF_FFFF)
        let mut evil = vec![crate::packet::MSG_TYPE_CONTROL];
        evil.extend_from_slice(&[3, 0, 0, 0]); // дискриминант enum (Nack = 3)
        evil.extend_from_slice(&[0xEF, 0xBE, 0xAD, 0xDE, 0, 0, 0, 0]); // session_id
        evil.extend_from_slice(&[1, 0, 0, 0]); // frame_id
        evil.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]); // длина вектора 18 эксабайт
        assert!(ControlMessage::from_packet(&evil).is_err());
    }
}
