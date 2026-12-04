use anyhow::{Result, anyhow};
use rustrtc::{
    PeerConnection, RtcConfiguration, RtpCodecParameters, SdpType, SessionDescription,
    media::SampleStreamSource,
};
use tracing::debug;

use crate::negotiate;

pub struct RtcTrack {
    track_id: String,
    pc: PeerConnection,
    muted: std::sync::atomic::AtomicBool,
    sender: Option<SampleStreamSource>,
}

impl RtcTrack {
    /// Audio-only track (delegates to [`Self::new_with_video`] with no video
    /// capabilities; the codec `name` is populated the same way).
    pub fn new(
        track_id: String,
        config: RtcConfiguration,
        rtp_map: Vec<negotiate::CodecInfo>,
    ) -> Self {
        Self::new_with_video(track_id, config, rtp_map, Vec::new())
    }

    pub fn new_with_video(
        track_id: String,
        mut config: RtcConfiguration,
        rtp_map: Vec<negotiate::CodecInfo>,
        video_capabilities: Vec<rustrtc::config::VideoCapability>,
    ) -> Self {
        if config.runtime_handle.is_none() {
            config.runtime_handle = crate::media_runtime::media_runtime_handle();
        }
        let enter_handle = config
            .runtime_handle
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok());
        let _guard = enter_handle.as_ref().map(|h| h.enter());
        let pc = PeerConnection::new(config);

        let (tx, audio_track, _) =
            rustrtc::media::track::sample_track(rustrtc::media::MediaKind::Audio, 100);
        let mut audio_params = RtpCodecParameters::default();
        if let Some(info) = rtp_map.first() {
            audio_params.payload_type = info.payload_type;
            audio_params.name = info.codec_name().to_string();
            audio_params.clock_rate = info.clock_rate;
            audio_params.channels = info.channels as u8;
        }
        let _ = pc.add_track(audio_track, audio_params);

        for video_cap in video_capabilities.iter() {
            let (_, video_track, _) =
                rustrtc::media::track::sample_track(rustrtc::media::MediaKind::Video, 100);
            let video_params = RtpCodecParameters {
                payload_type: video_cap.payload_type,
                name: video_cap.codec_name.clone(),
                clock_rate: video_cap.clock_rate,
                channels: 0,
            };
            let _ = pc.add_track(video_track, video_params);
        }
        drop(_guard);

        Self {
            track_id,
            pc,
            muted: std::sync::atomic::AtomicBool::new(false),
            sender: Some(tx),
        }
    }

    async fn set_remote(&self, pc: &PeerConnection, sdp: &str, ty: SdpType) -> Result<()> {
        let desc = SessionDescription::parse(ty, sdp)
            .map_err(|e| anyhow!("failed to parse sdp: {:?}", e))?;
        crate::leg::set_remote(pc, desc)
            .await
            .map_err(|e| anyhow!("failed to set remote description: {}", e))?;
        Ok(())
    }
}

impl RtcTrack {
    pub fn id(&self) -> &str {
        &self.track_id
    }

    pub async fn handshake(&self, remote_offer: String, answer_type: SdpType) -> Result<String> {
        self.pc.wait_for_gathering_complete().await;
        match self.pc.signaling_state() {
            rustrtc::SignalingState::Stable => {
                self.set_remote(&self.pc, &remote_offer, SdpType::Offer)
                    .await?;
            }
            rustrtc::SignalingState::HaveRemoteOffer => {}
            state => {
                return Err(anyhow!(
                    "cannot create local answer while in signaling state {:?}",
                    state
                ));
            }
        }

        let mut answer = self.pc.create_answer().await?;
        match answer_type {
            SdpType::Pranswer | SdpType::Answer => answer.sdp_type = answer_type,
            _ => {
                return Err(anyhow!("unsupported answer SDP type: {:?}", answer_type));
            }
        }
        let sdp = crate::leg::set_local(&self.pc, answer)?;
        Ok(sdp)
    }

    pub async fn local_description(&self) -> Result<String> {
        self.pc.wait_for_gathering_complete().await;
        match self.pc.create_offer().await {
            Ok(offer) => {
                let sdp = crate::leg::set_local(&self.pc, offer)?;
                Ok(sdp)
            }
            Err(e) => {
                // Glare: create_offer refuses while the signaling state is
                // HaveLocalOffer — reuse the pending local offer instead of
                // failing. Checked via the typed signaling state, NOT error
                // text: rustrtc's Display strings are not a stable contract
                // (they churned across 0.3.x → 0.4.x).
                if self.pc.signaling_state() == rustrtc::SignalingState::HaveLocalOffer
                    && let Some(desc) = self.pc.local_description()
                {
                    return Ok(desc.to_sdp_string());
                }
                Err(anyhow!(e))
            }
        }
    }

    pub async fn set_remote_description(&self, remote: &str, sdp_type: SdpType) -> Result<()> {
        self.pc.wait_for_gathering_complete().await;
        self.set_remote(&self.pc, remote, sdp_type).await
    }

    pub async fn stop(&self) {
        self.pc.close();
    }

    pub async fn get_peer_connection(&self) -> Option<PeerConnection> {
        Some(self.pc.clone())
    }

    pub fn get_sender(&self) -> Option<SampleStreamSource> {
        self.sender.clone()
    }

    pub async fn set_muted(&self, muted: bool) -> bool {
        self.muted
            .store(muted, std::sync::atomic::Ordering::Relaxed);
        true
    }

}

impl Drop for RtcTrack {
    fn drop(&mut self) {
        debug!(track_id = %self.track_id, "RtcTrack dropping, closing PeerConnection");
        // pc.close() calls tokio::spawn internally in rustrtc.
        // During runtime shutdown this would panic → double-panic → SIGABRT.
        if tokio::runtime::Handle::try_current().is_ok() {
            self.pc.close();
        }
    }
}
