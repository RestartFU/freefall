//! Credential-free WebRTC worker. Stdin carries length-prefixed JSON or JPEG,
//! stdout emits one JSON event per line. The parent owns signaling and input.

mod audio;

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use jpeg_decoder::{Decoder, PixelFormat};
use openh264::OpenH264API;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile};
use openh264::formats::{RgbSliceU8, YUVBuffer};
use serde_json::{Value, json};
use tokio::time;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine};
use webrtc::api::{API, APIBuilder, setting_engine::SettingEngine};
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

fn send(value: Value) {
    let _ = writeln!(io::stdout().lock(), "{value}");
}

fn log(message: impl AsRef<str>) {
    send(json!({"kind":"log", "message":message.as_ref()}));
}

fn read_message(reader: &mut impl Read) -> Result<Option<Vec<u8>>> {
    let mut header = [0; 4];
    if reader.read(&mut header[..1])? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..])?;
    let len = u32::from_be_bytes(header) as usize;
    ensure!((1..=16 * 1024 * 1024).contains(&len), "invalid input size");
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

fn encoder() -> Result<Encoder> {
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(3_000_000))
        .max_frame_rate(FrameRate::from_hz(15.0))
        .profile(Profile::Baseline)
        .intra_frame_period(IntraFramePeriod::from_num_frames(20))
        .skip_frames(true);
    Ok(Encoder::with_api_config(
        OpenH264API::from_source(),
        config,
    )?)
}

fn encode_frame(encoder: &mut Encoder, jpeg: &[u8]) -> Result<Bytes> {
    let mut decoder = Decoder::new(jpeg);
    decoder.set_max_decoding_buffer_size(32 * 1024 * 1024);
    let rgb = decoder.decode()?;
    let info = decoder.info().context("missing JPEG dimensions")?;
    let dims = (usize::from(info.width), usize::from(info.height));
    ensure!(
        info.pixel_format == PixelFormat::RGB24 && dims.0 % 2 == 0 && dims.1 % 2 == 0,
        "expected even RGB frame"
    );
    let yuv = YUVBuffer::from_rgb8_source(RgbSliceU8::new(&rgb, dims));
    Ok(encoder.encode(&yuv)?.to_vec().into())
}

async fn add_track(
    pc: &RTCPeerConnection,
    codec: RTCRtpCodecCapability,
    id: &str,
    direction: RTCRtpTransceiverDirection,
) -> Result<Arc<TrackLocalStaticSample>> {
    let track = Arc::new(TrackLocalStaticSample::new(
        codec,
        id.to_owned(),
        "freefall".into(),
    ));
    let tx = pc
        .add_transceiver_from_track(
            track.clone(),
            Some(RTCRtpTransceiverInit {
                direction,
                send_encodings: vec![],
            }),
        )
        .await?;
    let sender = tx.sender().await;
    tokio::spawn(async move { while sender.read_rtcp().await.is_ok() {} });
    Ok(track)
}

async fn run(
    pc: &RTCPeerConnection,
    opus: RTCRtpCodecCapability,
    h264: RTCRtpCodecCapability,
    sound: &mut audio::Audio,
) -> Result<()> {
    let audio = add_track(pc, opus, "audio", RTCRtpTransceiverDirection::Sendrecv).await?;
    let video = add_track(pc, h264, "screen", RTCRtpTransceiverDirection::Sendonly).await?;
    let dc = pc
        .create_data_channel(
            "",
            Some(RTCDataChannelInit {
                negotiated: Some(0),
                ordered: Some(true),
                ..Default::default()
            }),
        )
        .await?;
    dc.on_open(Box::new(|| {
        Box::pin(async {
            send(json!({"kind":"dc_open"}));
        })
    }));
    dc.on_close(Box::new(|| {
        Box::pin(async {
            send(json!({"kind":"dc_closed"}));
        })
    }));
    dc.on_message(Box::new(|msg| {
        Box::pin(async move {
            match std::str::from_utf8(&msg.data) {
                Ok(raw) => send(json!({"kind":"dc_recv","raw":raw})),
                Err(_) => log("[RTC] Ignored non-UTF8 data channel message"),
            }
        })
    }));
    dc.on_error(Box::new(|err| {
        Box::pin(async move {
            log(format!("[RTC] Channel error: {err}"));
        })
    }));
    pc.on_peer_connection_state_change(Box::new(|state| {
        Box::pin(async move {
            log(format!("[RTC] {state}"));
            match state {
                RTCPeerConnectionState::Connected => send(json!({"kind":"link","up":true})),
                RTCPeerConnectionState::Disconnected => send(json!({"kind":"link","up":false})),
                RTCPeerConnectionState::Failed => send(json!({"kind":"lost"})),
                _ => {}
            }
        })
    }));

    let mut gathering = pc.gathering_complete_promise().await;
    pc.set_local_description(pc.create_offer(None).await?)
        .await?;
    time::timeout(Duration::from_secs(5), gathering.recv()).await?;
    let offer = pc
        .local_description()
        .await
        .context("missing local offer")?;
    send(json!({"kind":"offer","sdp":offer.sdp}));
    let mut reader = io::stdin().lock();
    let answer: Value =
        serde_json::from_slice(&read_message(&mut reader)?.context("missing answer")?)?;
    let sdp = answer["sdp"].as_str().context("expected SDP answer")?;
    pc.set_remote_description(RTCSessionDescription::answer(sdp.to_string())?)
        .await?;

    let mut encoder = encoder()?;
    let mut previous = Instant::now();
    let mut last_report = previous;
    let mut frames = 0u64;
    let mut missed = false;
    sound.start(audio, dc.clone());
    while let Some(packet) = read_message(&mut reader)? {
        if packet.starts_with(&[0xff, 0xd8]) {
            // RTP can start as soon as DTLS is ready, independently of the SCTP handshake.
            if pc.connection_state() != RTCPeerConnectionState::Connected {
                missed = true;
                continue;
            }
            if dc.ready_state() == RTCDataChannelState::Connecting
                && last_report.elapsed() > Duration::from_secs(1)
            {
                last_report = Instant::now();
                log(format!(
                    "[RTC] Waiting for data channel, SCTP {}",
                    pc.sctp().state()
                ));
            }
            if std::mem::take(&mut missed) {
                // Later frames build on ones the other side never got.
                encoder.force_intra_frame();
            }
            let data = encode_frame(&mut encoder, &packet)?;
            let now = Instant::now();
            let duration =
                (now - previous).clamp(Duration::from_millis(1), Duration::from_millis(250));
            previous = now;
            if !data.is_empty() {
                let written = video
                    .write_sample(&Sample {
                        data,
                        duration,
                        ..Default::default()
                    })
                    .await;
                if written.is_err() {
                    missed = true;
                    continue;
                }
                frames += 1;
                if frames == 1 || frames.is_multiple_of(50) {
                    log(format!("[RTC] Sent {frames} H.264 frames"));
                }
            }
        } else {
            let msg: Value = serde_json::from_slice(&packet)?;
            if msg["kind"] == "mic" {
                sound.set_open(msg["open"] == true);
                continue;
            }
            ensure!(msg["kind"] == "dc_send", "unknown parent message");
            dc.send_text(msg["event"].to_string()).await?;
        }
    }
    Ok(())
}

fn rtc_api(settings: SettingEngine) -> Result<(API, RTCRtpCodecCapability, RTCRtpCodecCapability)> {
    let mut media = MediaEngine::default();
    let opus = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_OPUS.into(),
        clock_rate: 48_000,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".into(),
        ..Default::default()
    };
    let h264 = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_H264.into(),
        clock_rate: 90_000,
        sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
            .into(),
        ..Default::default()
    };
    for (kind, payload_type, capability) in [
        (RTPCodecType::Audio, 111, opus.clone()),
        (RTPCodecType::Video, 102, h264.clone()),
    ] {
        media.register_codec(
            RTCRtpCodecParameters {
                capability,
                payload_type,
                ..Default::default()
            },
            kind,
        )?;
    }
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let api = APIBuilder::new()
        .with_media_engine(media)
        .with_setting_engine(settings)
        .with_interceptor_registry(registry)
        .build();
    Ok((api, opus, h264))
}

#[tokio::main(worker_threads = 3)]
async fn main() -> Result<()> {
    let config = read_message(&mut io::stdin().lock())?.context("missing config")?;
    let options: audio::Options = serde_json::from_slice(&config)?;
    let mut sound = audio::Audio::open(&options)?;
    let mut settings = SettingEngine::default();
    // Short drops heal by themselves. Give up sooner than the default 25 seconds after
    // that, since a new session is usable right away.
    settings.set_ice_timeouts(
        Some(Duration::from_secs(4)),
        Some(Duration::from_secs(10)),
        Some(Duration::from_secs(2)),
    );
    let (api, opus, h264) = rtc_api(settings)?;
    let pc = api.new_peer_connection(Default::default()).await?;
    sound.receive(&pc);
    let result = run(&pc, opus, h264, &mut sound).await;
    sound.finish().await?;
    pc.close().await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::formats::YUVSource;

    #[tokio::test]
    async fn session_created_can_arrive_before_the_local_channel_opens() -> Result<()> {
        use webrtc::data::data_channel::{Config as ChannelConfig, DataChannel};
        use webrtc::sctp::association::{Association, Config};
        use webrtc::sctp::chunk::chunk_payload_data::PayloadProtocolIdentifier;
        use webrtc::util::conn::conn_pipe::pipe;

        let config = |net_conn| Config {
            net_conn,
            max_receive_buffer_size: 0,
            max_message_size: 65536,
            mtu: 0,
            name: String::new(),
            local_port: 5000,
            remote_port: 5000,
        };
        time::timeout(Duration::from_secs(3), async {
            let (a, b) = pipe();
            let (local, remote) = tokio::try_join!(
                Association::client(config(Arc::new(a))),
                Association::server(config(Arc::new(b))),
            )?;
            let local = Arc::new(local);
            let stream = remote
                .open_stream(0, PayloadProtocolIdentifier::String)
                .await?;
            let first = Bytes::from_static(br#"{"type":"session.created"}"#);
            stream.write(&first).await?;
            // Leave the local channel unopened until the peer's first message has been acknowledged.
            while stream.buffered_amount() > 0 {
                time::sleep(Duration::from_millis(5)).await;
            }
            let cfg = ChannelConfig {
                negotiated: true,
                ..Default::default()
            };
            let dc = DataChannel::dial(&local, 0, cfg).await?;
            let mut buf = [0u8; 128];
            let (n, text) = dc.read_message(&mut buf).await?.context("early EOF")?;
            assert!(text);
            assert_eq!(&buf[..n], first.as_ref());
            assert!(
                local
                    .open_stream(0, PayloadProtocolIdentifier::Binary)
                    .await
                    .is_err()
            );
            remote.close().await?;
            local.close().await?;
            Ok(())
        })
        .await?
    }

    #[test]
    fn framed_messages_survive_back_to_back_video_and_json() -> Result<()> {
        let mut stream = &b"\0\0\0\x03\xff\xd8\x01\0\0\0\x02{}"[..];
        assert_eq!(read_message(&mut stream)?.unwrap(), [255, 216, 1]);
        assert_eq!(read_message(&mut stream)?.unwrap(), b"{}");
        assert!(read_message(&mut stream)?.is_none());
        for mut invalid in [
            &b"\x00"[..],
            b"\0\0\0\0",
            b"\xff\xff\xff\xff",
            b"\0\0\0\x03ab",
        ] {
            assert!(read_message(&mut invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn first_h264_frame_decodes_without_prior_state() -> Result<()> {
        let mut codec = encoder()?;
        let frame = YUVBuffer::from_rgb8_source(RgbSliceU8::new(&[128; 128 * 64 * 3], (128, 64)));
        let encoded = codec.encode(&frame)?.to_vec();
        let mut decoder = openh264::decoder::Decoder::new()?;
        let picture = decoder.decode(&encoded)?.context("missing key frame")?;
        assert_eq!(picture.dimensions(), (128, 64));
        assert!(picture.y().iter().all(|luma| (110..=145).contains(luma)));
        assert!(encode_frame(&mut codec, b"not a JPEG").is_err());
        Ok(())
    }
}
