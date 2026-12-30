use super::{ClientHello, ClipboardPacket, ControlMessage};
use std::fmt;

impl fmt::Debug for ClientHello {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientHello")
            .field("client_name", &self.client_name)
            .field("client_version", &self.client_version)
            .field("protocol_version", &self.protocol_version)
            .field("client_token", &"[redacted]")
            .field("supported_codecs", &self.supported_codecs)
            .field("preferred_codec", &self.preferred_codec)
            .field("screen_width", &self.screen_width)
            .field("screen_height", &self.screen_height)
            .field("target_fps", &self.target_fps)
            .field("display_refresh_rate", &self.display_refresh_rate)
            .field("supports_tearing", &self.supports_tearing)
            .field("dpi_scale", &self.dpi_scale)
            .field("video_port", &self.video_port)
            .field("supports_nack", &self.supports_nack)
            .finish()
    }
}

macro_rules! debug_variants {
    ($value:expr, $f:expr, [$( $pattern:pat => $body:expr ),* $(,)?], $( $name:ident { $($field:ident),* } ),* $(,)?) => {
        match $value {
            $( $pattern => $body, )*
            $( Self::$name { $($field),* } => $f.debug_struct(stringify!($name))
                $(.field(stringify!($field), $field))*
                .finish(), )*
        }
    }
}

impl fmt::Debug for ClipboardPacket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        debug_variants!(self, f, [
            Self::Data { meta, index, bytes } => f.debug_struct("Data")
                .field("meta", meta)
                .field("index", index)
                .field("bytes", &"[redacted]")
                .field("len", &bytes.len())
                .finish(),
        ],
            Hello { files, revision },
            Ack { id, next, mask },
            Done { id, accepted },
            Cancel { id },
        )
    }
}

impl fmt::Debug for ControlMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        debug_variants!(self, f, [
            Self::ClientHello(hello) => f.debug_tuple("ClientHello").field(hello).finish(),
            Self::ServerHello(hello) => f.debug_tuple("ServerHello").field(hello).finish(),
            Self::Transfer { .. } => f.write_str("Transfer([redacted])"),
            Self::Clipboard { session_id, serial, ack, text } => f.debug_struct("Clipboard")
                .field("session_id", session_id)
                .field("serial", serial)
                .field("ack", ack)
                .field("text", &text.as_ref().map(|_| "[redacted]"))
                .finish(),
            Self::CursorShape {
                session_id,
                shape_id,
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba_zstd,
            } => f.debug_struct("CursorShape")
                .field("session_id", session_id)
                .field("shape_id", shape_id)
                .field("width", width)
                .field("height", height)
                .field("hotspot_x", hotspot_x)
                .field("hotspot_y", hotspot_y)
                .field("rgba_zstd_len", &rgba_zstd.len())
                .finish(),
        ],
            RequestKeyframe { session_id, reason },
            Nack { session_id, frame_id, missing_packet_indices },
            ChangeStreamSettings { session_id, target_bitrate_kbps, target_fps },
            ClientStats { session_id, rtt_us, jitter_us, decode_latency_us, render_latency_us, packet_loss_rate, nack_sent_count },
            Disconnect { session_id, reason },
            Ping { session_id, sequence, send_timestamp_us },
            Pong { session_id, sequence, send_timestamp_us },
            SwitchMonitor { session_id, monitor_index },
            SwitchMonitorAck { session_id, monitor_index, width, height },
            SetLocalCursor { session_id, enabled },
            ClientHelloWithRate { hello, video_kbps },
            ClientHelloWithSize { hello, video_kbps, size },
            SetPrivacyDisplay { session_id, enabled, width, height, refresh_rate },
            PrivacyDisplayAck { session_id, enabled, width, height, error },
            SetMicEnabled { session_id, generation, enabled },
            MicStatusAck { session_id, generation, enabled, error },
            SetHostAudioEnabled { session_id, enabled },
            BandwidthTest { step },
            StreamProbe { session_id, sequence, limit },
            StreamReport { session_id, sequence, width, height, capture_us, encode_us, mic_ready, mic_generation },
            HostAudioAck { session_id, enabled },
            ClipboardSync { session_id, packet },
            HudProbe { session_id, screens },
            Capabilities { session_id, bits, reply },
            CursorState { session_id, shape_id, x, y, visible },
            HudReport { session_id, monitors, selected, privacy, restore_failed, video_kbps, fps, cable },
        )
    }
}
