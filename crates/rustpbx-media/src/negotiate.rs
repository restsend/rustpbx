use audio_codec::CodecType;
use rustrtc::{
    Attribute, Connectivity, Keying, MediaKind, RtcConfiguration, SdpType, SessionDescription,
};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaNegotiationError {
    MissingOffer,
    NoCompatibleCodecs,
    NoFreeVideoPayloadType,
}

impl std::fmt::Display for MediaNegotiationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingOffer => f.write_str("No caller offer available"),
            Self::NoCompatibleCodecs => f.write_str("no codecs"),
            Self::NoFreeVideoPayloadType => f.write_str("no free dynamic video payload type"),
        }
    }
}

impl std::error::Error for MediaNegotiationError {}

/// The kind of media transport of a leg. rustrtc configures it with
/// `connectivity` and `keying`: see [`TransportMode::rtc_configuration`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportMode {
    /// A WebRTC peer: full ICE, DTLS-SRTP.
    WebRtc,
    /// A SIP peer with SDES-SRTP (`a=crypto`, RTP/SAVP).
    Srtp,
    /// A SIP peer with plain RTP (RTP/AVP).
    Rtp,
}

impl TransportMode {
    /// The mode of a peer connection, from its keying.
    pub fn of(config: &RtcConfiguration) -> Self {
        match config.keying {
            Keying::Dtls => TransportMode::WebRtc,
            Keying::Sdes => TransportMode::Srtp,
            Keying::None => TransportMode::Rtp,
        }
    }

    /// The rustrtc configuration for a peer of this kind. `ice_lite` makes
    /// RTP and SRTP legs ICE-lite agents; WebRTC legs always run full ICE.
    pub fn rtc_configuration(&self, ice_lite: bool) -> RtcConfiguration {
        let mut config = match self {
            TransportMode::WebRtc => {
                let mut c = RtcConfiguration::webrtc();
                // RFC 8445 §5.1.1.2: keep LAN `typ host` candidates for same-network
                // WebRTC peers while advertising `external_ip` as `typ srflx` for
                // 1:1 NAT / WAN peers.
                c.external_ip_candidate_type =
                    rustrtc::config::ExternalIpCandidateType::ServerReflexive;
                c
            }
            TransportMode::Srtp => {
                let mut c = RtcConfiguration::sip();
                c.keying = Keying::Sdes;
                c.bundle_policy = rustrtc::BundlePolicy::Disabled;
                c
            }
            TransportMode::Rtp => {
                let mut c = RtcConfiguration::sip();
                c.bundle_policy = rustrtc::BundlePolicy::Disabled;
                c
            }
        };
        if !matches!(self, TransportMode::WebRtc) && ice_lite {
            config.connectivity = Connectivity::IceLite;
        }
        config
    }
}

/// Detect the transport mode implied by an SDP body.
///
/// - `a=fingerprint` / `a=setup:` → WebRtc (DTLS/SRTP over ICE)
/// - `RTP/SAVP` profile or an `a=crypto` line → Srtp (SDES-SRTP, direct RTP)
/// - otherwise → Rtp (plain `RTP/AVP`)
///
/// Used by [`crate::leg::Leg`] construction to pick the right
/// [`TransportMode`] before the PeerConnection is created.
pub fn detect_transport(sdp: &str) -> TransportMode {
    if sdp.contains("a=fingerprint") || sdp.contains("a=setup:") {
        TransportMode::WebRtc
    } else if sdp.contains("RTP/SAVP") || sdp.contains("a=crypto") {
        TransportMode::Srtp
    } else {
        TransportMode::Rtp
    }
}

/// RFC 9429 §9.3 strict-validation shim for legacy full-ICE offers.
///
/// Upstream 0.6.x rejects a remote description whose audio/video m-sections
/// lack the explicit `a=rtcp-mux` attribute when the leg runs full ICE
/// (rtcp_mux is required under ICE). Legacy peers (older browsers, sipbot
/// builds, SBCs) omit the attribute while still multiplexing — full-ICE
/// endpoints MUST mux anyway (RFC 5761 §5.1.1 mandates it under ICE), so
/// injecting the attribute into every ICE-transport audio/video m-section
/// that lacks it is semantically correct and restores the 0.4.x tolerance.
///
/// Plain-RTP (non-ICE) offers pass through untouched — their mux negotiation
/// is governed by `rtcp_mux_policy`, not the validator.
pub fn normalize_mux_for_full_ice(sdp: &str) -> String {
    let is_full_ice = sdp.contains("a=ice-ufrag");
    if !is_full_ice || sdp.contains("a=rtcp-mux") {
        // Not full ICE (mux governed by rtcp_mux_policy), or the offer
        // already carries explicit mux — byte-for-byte passthrough.
        return sdp.to_string();
    }
    let lines: Vec<&str> = sdp.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 2);
    for line in lines {
        out.push(line.to_string());
        if line.starts_with("m=") {
            let kind = line[2..].split_whitespace().next().unwrap_or("");
            if kind == "audio" || kind == "video" {
                // Inject right after the m= line — RFC 9429 §5.1.1: a
                // full-ICE endpoint multiplexes regardless of the attribute.
                out.push("a=rtcp-mux".to_string());
            }
        }
    }
    let mut joined = out.join("\r\n");
    if sdp.ends_with('\n') && !joined.ends_with('\n') {
        joined.push_str("\r\n");
    }
    joined
}

/// Parsed RTP codec information from SDP, including payload-specific parameters.
#[derive(Debug, Clone)]
pub struct CodecInfo {
    pub payload_type: u8,
    pub codec: CodecType,
    pub clock_rate: u32,
    pub channels: u16,
    /// SDP format parameters without the payload type prefix.
    pub fmtp: Option<String>,
}

impl CodecInfo {
    fn clamp_channels(channels: u16) -> u8 {
        if channels > u8::MAX as u16 {
            u8::MAX
        } else {
            channels as u8
        }
    }

    pub fn to_params(&self) -> rustrtc::RtpCodecParameters {
        rustrtc::RtpCodecParameters {
            payload_type: self.payload_type,
            name: self.codec_name().to_string(),
            clock_rate: self.clock_rate,
            channels: Self::clamp_channels(self.channels),
        }
    }

    pub fn is_dtmf(&self) -> bool {
        self.codec == CodecType::TelephoneEvent
    }

    /// SDP/RTP codec name (e.g. `PCMU`, `opus`, `telephone-event`).
    pub fn codec_name(&self) -> &'static str {
        match self.codec {
            CodecType::PCMU => "PCMU",
            CodecType::PCMA => "PCMA",
            CodecType::G722 => "G722",
            CodecType::G729 => "G729",
            CodecType::Opus => "opus",
            CodecType::TelephoneEvent => "telephone-event",
        }
    }

    /// Convert to rustrtc AudioCapability for use in RtcConfiguration.media_capabilities
    pub fn to_audio_capability(&self) -> Option<rustrtc::config::AudioCapability> {
        use rustrtc::config::AudioCapability;
        let codec_name = self.codec_name().to_string();

        Some(AudioCapability {
            payload_type: self.payload_type,
            codec_name,
            clock_rate: self.clock_rate,
            channels: Self::clamp_channels(self.channels),
            fmtp: self.fmtp.clone(),
            rtcp_fbs: vec![],
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExtractedCodecs {
    pub audio: Vec<CodecInfo>,
    pub dtmf: Vec<CodecInfo>,
}

/// Parse the `annexb` fmtp parameter for G.729 per RFC 3551 §4.5.6 / RFC 4856:
/// omitted defaults to `true` (`annexb=yes`); only an explicit `annexb=no`
/// disables Annex B VAD/DTX SID frames.
pub fn g729_annexb_enabled(fmtp: Option<&str>) -> bool {
    let Some(fmtp) = fmtp else {
        return true;
    };
    for param in fmtp.split(';') {
        if let Some((key, value)) = param.split_once('=')
            && key.trim().eq_ignore_ascii_case("annexb")
        {
            return !value.trim().eq_ignore_ascii_case("no");
        }
    }
    true
}

fn disable_g729_annexb(fmtp: Option<&str>) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut replaced = false;
    if let Some(raw) = fmtp {
        for param in raw.split(';') {
            let trimmed = param.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((key, _)) = trimmed.split_once('=')
                && key.trim().eq_ignore_ascii_case("annexb")
            {
                if !replaced {
                    parts.push("annexb=no".to_string());
                    replaced = true;
                }
            } else {
                parts.push(trimmed.to_string());
            }
        }
    }
    if !replaced {
        parts.push("annexb=no".to_string());
    }
    parts.join(";")
}

/// A single negotiated codec with its RTP parameters from SDP answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedCodec {
    pub codec: CodecType,
    pub payload_type: u8,
    pub clock_rate: u32,
    pub channels: u16,
    pub fmtp: Option<String>,
}

impl NegotiatedCodec {
    /// Convert to a `CodecInfo`, preserving negotiated `fmtp` parameters
    /// (such as G.729 `annexb=no`, Opus `fmtp`, and telephone-event ranges).
    pub fn to_codec_info(&self) -> CodecInfo {
        CodecInfo {
            payload_type: self.payload_type,
            codec: self.codec,
            clock_rate: self.clock_rate,
            channels: self.channels,
            fmtp: self.fmtp.clone(),
        }
    }

    /// Whether packets of this audio codec can be relayed raw to `peer`
    /// without transcoding.
    ///
    /// For G.729 (RFC 3551 §4.5.6), Annex B (`annexb=yes`, default when
    /// omitted) emits 2-byte SID frames that an `annexb=no` decoder cannot
    /// decode, so mismatched `annexb` states require transcoding.
    pub fn can_relay_to(&self, peer: &Self) -> bool {
        if self.codec != peer.codec {
            return false;
        }
        if self.codec == CodecType::G729 {
            return g729_annexb_enabled(self.fmtp.as_deref())
                == g729_annexb_enabled(peer.fmtp.as_deref());
        }
        true
    }
}

/// A single negotiated video codec extracted from SDP.
///
/// The codec name is kept verbatim (`H264`, etc.) — unlike the audio-only
/// [`CodecType`] used by [`NegotiatedCodec`], which cannot represent video
/// codecs. Used for relay compatibility and rewrite-rule construction; video
/// is never transcoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedVideoCodec {
    pub name: String,
    pub payload_type: u8,
    pub clock_rate: u32,
    pub fmtp: Option<String>,
    pub rtcp_fbs: Vec<String>,
    pub rtx_payload_type: Option<u8>,
}

fn same_fmtp_params(a: Option<&str>, b: Option<&str>) -> bool {
    let normalize = |raw: Option<&str>| -> Vec<String> {
        let mut params: Vec<String> = raw
            .unwrap_or_default()
            .split(';')
            .map(|part| part.trim().to_ascii_lowercase())
            .filter(|part| !part.is_empty())
            .collect();
        params.sort();
        params
    };
    normalize(a) == normalize(b)
}

impl NegotiatedVideoCodec {
    pub(crate) fn can_relay_to(&self, peer: &Self) -> bool {
        self.matches_relay_format(&peer.name, peer.clock_rate, peer.fmtp.as_deref())
    }

    /// Select the peer codec used for video relay. Among otherwise equivalent
    /// primary formats, prefer a peer payload that also negotiated RTX.
    pub fn relay_peer<'a>(&self, peer: &'a [Self], can_send_rtx: bool) -> Option<&'a Self> {
        let mut compatible = peer.iter().filter(|codec| self.can_relay_to(codec));
        let primary = compatible
            .clone()
            .find(|codec| {
                codec.payload_type == self.payload_type
                    && same_fmtp_params(codec.fmtp.as_deref(), self.fmtp.as_deref())
            })
            .or_else(|| {
                compatible
                    .clone()
                    .find(|codec| same_fmtp_params(codec.fmtp.as_deref(), self.fmtp.as_deref()))
            })
            .or_else(|| compatible.clone().next())?;
        if can_send_rtx && self.rtx_payload_type.is_some() && primary.rtx_payload_type.is_none() {
            return compatible
                .find(|codec| {
                    codec.rtx_payload_type.is_some()
                        && same_fmtp_params(codec.fmtp.as_deref(), primary.fmtp.as_deref())
                })
                .or(Some(primary));
        }
        Some(primary)
    }

    /// Check whether this answer uses the offered codec's wire format.
    /// Compare payload types separately when they were never remapped.
    pub fn matches_relay_capability(&self, offered: &rustrtc::config::VideoCapability) -> bool {
        self.matches_relay_format(&offered.codec_name, offered.clock_rate, offered.fmtp.as_deref())
    }

    fn matches_relay_format(&self, name: &str, clock_rate: u32, fmtp: Option<&str>) -> bool {
        if !self.name.eq_ignore_ascii_case(name) || self.clock_rate != clock_rate {
            return false;
        }
        if !self.name.eq_ignore_ascii_case("H264") {
            return true;
        }
        h264_wire_format(self.fmtp.as_deref()).is_some_and(|left| Some(left) == h264_wire_format(fmtp))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum H264Profile {
    ConstrainedBaseline,
    Baseline,
    Main,
    Extended,
    Other(u8, u8),
}

fn h264_wire_format(fmtp: Option<&str>) -> Option<(H264Profile, u8)> {
    let mut profile = H264Profile::Baseline;
    let mut packetization_mode = 0;
    for (key, value) in fmtp
        .unwrap_or_default()
        .split(';')
        .filter_map(|parameter| parameter.split_once('='))
    {
        let (key, value) = (key.trim(), value.trim());
        if key.eq_ignore_ascii_case("packetization-mode") {
            packetization_mode = value.parse().ok().filter(|mode| *mode <= 2)?;
        } else if key.eq_ignore_ascii_case("profile-level-id") {
            if value.len() != 6 {
                return None;
            }
            let [_, idc, iop, level] = u32::from_str_radix(value, 16).ok()?.to_be_bytes();
            if idc == 0 || level == 0 {
                return None;
            }
            // RFC 6184 Table 5. Different profile_idc/constraint bits can
            // specify the same sub-profile. The level is negotiable separately.
            profile = match idc {
                0x42 if iop & 0x4f == 0x40 => H264Profile::ConstrainedBaseline,
                0x42 if iop & 0x4f == 0x00 => H264Profile::Baseline,
                0x4d if iop & 0x8f == 0x80 => H264Profile::ConstrainedBaseline,
                0x4d if iop & 0xaf == 0x00 => H264Profile::Main,
                0x58 if iop & 0xcf == 0xc0 => H264Profile::ConstrainedBaseline,
                0x58 if iop & 0xcf == 0x80 => H264Profile::Baseline,
                0x58 if iop & 0xcf == 0x00 => H264Profile::Extended,
                _ => H264Profile::Other(idc, iop),
            };
        }
    }
    Some((profile, packetization_mode))
}

impl From<rustrtc::config::VideoCapability> for NegotiatedVideoCodec {
    fn from(cap: rustrtc::config::VideoCapability) -> Self {
        Self {
            name: cap.codec_name,
            payload_type: cap.payload_type,
            clock_rate: cap.clock_rate,
            fmtp: cap.fmtp,
            rtcp_fbs: cap.rtcp_fbs,
            rtx_payload_type: cap.rtx_payload_type,
        }
    }
}

/// Per-leg negotiated media profile extracted from an SDP answer.
/// Contains the selected audio codec, the negotiated video codecs, and the selected DTMF entry for that answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedLegProfile {
    pub audio: Option<NegotiatedCodec>,
    /// All video codecs negotiated on this leg, in SDP order. Empty when the
    /// leg has no (active) video m-line.
    pub video: Vec<NegotiatedVideoCodec>,
    pub dtmf: Option<NegotiatedCodec>,
    /// ALL telephone-event payload types negotiated in the answer, not just the
    /// single preferred one (`dtmf`). A WebRTC peer may send DTMF on any of
    /// them (e.g. `126 telephone-event/8000` for browsers, even when
    /// `110 telephone-event/48000` is also negotiated for opus), so the leg's
    /// ingress tap must listen on every one of these.
    pub dtmf_pts: Vec<u8>,
    /// Transport mode for this leg (RTP or WebRTC/SRTP).
    pub transport: TransportMode,
}

impl Default for NegotiatedLegProfile {
    fn default() -> Self {
        Self {
            audio: None,
            video: Vec::new(),
            dtmf: None,
            dtmf_pts: Vec::new(),
            transport: TransportMode::Rtp,
        }
    }
}

impl NegotiatedLegProfile {
    /// All telephone-event PTs configured for this leg.
    pub fn dtmf_pts(&self) -> std::collections::HashSet<u8> {
        let mut pts: std::collections::HashSet<u8> = self.dtmf_pts.iter().copied().collect();
        if let Some(dtmf) = &self.dtmf {
            pts.insert(dtmf.payload_type);
        }
        pts
    }
}

/// Media negotiator for SDP parsing and codec selection
pub struct MediaNegotiator;

impl MediaNegotiator {
    fn parse_media_section(sdp_str: &str, kind: MediaKind) -> Option<rustrtc::MediaSection> {
        SessionDescription::parse(SdpType::Answer, sdp_str)
            .or_else(|_| SessionDescription::parse(SdpType::Offer, sdp_str))
            .ok()?
            .media_sections
            .into_iter()
            .find(|m| m.kind == kind)
    }

    fn parse_rtpmap_attributes(
        section: &rustrtc::MediaSection,
    ) -> (HashMap<u8, CodecInfo>, HashSet<u8>, HashMap<u8, String>) {
        let mut codec_by_pt = HashMap::new();
        let mut unrecognized_pts = HashSet::new();
        let mut fmtp_by_pt = HashMap::new();

        for attr in &section.attributes {
            if attr.key == "fmtp"
                && let Some(ref value) = attr.value
                && let Some((pt_str, fmtp)) = value.trim_start().split_once(' ')
                && let Ok(pt) = pt_str.parse::<u8>()
            {
                let fmtp = fmtp.trim_start();
                if !fmtp.is_empty() {
                    fmtp_by_pt.insert(pt, fmtp.to_string());
                }
            }
        }

        for attr in &section.attributes {
            if attr.key == "rtpmap"
                && let Some(ref value) = attr.value
                && let Some((pt_str, codec_str)) = value.split_once(' ')
                && let Ok(pt) = pt_str.parse::<u8>()
            {
                let parts: Vec<&str> = codec_str.split('/').collect();
                if parts.len() >= 2 {
                    let codec_name = parts[0];
                    let clock_rate = parts[1].parse::<u32>().unwrap_or(8000);
                    let channels = if parts.len() >= 3 {
                        parts[2].parse::<u16>().unwrap_or(1)
                    } else {
                        1
                    };

                    let codec_type = match CodecType::try_from(codec_name) {
                        Ok(c) => c,
                        Err(_) => {
                            unrecognized_pts.insert(pt);
                            continue;
                        }
                    };

                    codec_by_pt.insert(
                        pt,
                        CodecInfo {
                            payload_type: pt,
                            codec: codec_type,
                            clock_rate,
                            channels,
                            fmtp: fmtp_by_pt.get(&pt).cloned(),
                        },
                    );
                }
            }
        }

        (codec_by_pt, unrecognized_pts, fmtp_by_pt)
    }

    fn static_codec_for_payload(
        section: &rustrtc::MediaSection,
        pt: u8,
        fmtp: Option<String>,
    ) -> Option<CodecInfo> {
        let static_codec = if let Ok(codec) = CodecType::try_from(pt) {
            let (rate, chans) = match codec {
                CodecType::PCMU | CodecType::PCMA | CodecType::G722 | CodecType::G729 => (8000, 1),
                CodecType::Opus => (48000, 2),
                _ => return None,
            };
            Some((codec, rate, chans))
        } else {
            if (pt == 96 || pt == 111) && section.kind == MediaKind::Audio {
                Some((CodecType::Opus, 48000, 2))
            } else {
                None
            }
        };

        static_codec.map(|(codec, rate, chans)| CodecInfo {
            payload_type: pt,
            codec,
            clock_rate: rate,
            channels: chans,
            fmtp,
        })
    }

    fn extract_ordered_codecs_from_section(section: &rustrtc::MediaSection) -> Vec<CodecInfo> {
        let (mut codec_by_pt, unrecognized_pts, fmtp_by_pt) =
            Self::parse_rtpmap_attributes(section);
        let mut ordered_codecs = Vec::new();
        let mut seen_pts = HashSet::new();

        for format in &section.formats {
            let Ok(pt) = format.parse::<u8>() else {
                continue;
            };
            if !seen_pts.insert(pt) {
                continue;
            }

            if unrecognized_pts.contains(&pt) {
                continue;
            }

            let codec = codec_by_pt.remove(&pt).or_else(|| {
                Self::static_codec_for_payload(section, pt, fmtp_by_pt.get(&pt).cloned())
            });
            if let Some(codec) = codec {
                ordered_codecs.push(codec);
            }
        }

        ordered_codecs
    }

    /// Parse RTP map from SDP media section in `m=` payload order.
    /// Returns: Vec<(payload_type, (codec, clock_rate, channels))>
    pub fn parse_rtp_map_from_section(
        section: &rustrtc::MediaSection,
    ) -> Vec<(u8, (CodecType, u32, u16))> {
        Self::extract_ordered_codecs_from_section(section)
            .into_iter()
            .map(|codec| {
                (
                    codec.payload_type,
                    (codec.codec, codec.clock_rate, codec.channels),
                )
            })
            .collect()
    }

    pub fn extract_codec_params(sdp_str: &str) -> ExtractedCodecs {
        let mut extracted = ExtractedCodecs::default();

        // Extract audio codecs
        if let Some(section) = Self::parse_media_section(sdp_str, MediaKind::Audio) {
            for codec in Self::extract_ordered_codecs_from_section(&section) {
                if codec.is_dtmf() {
                    extracted.dtmf.push(codec);
                } else {
                    extracted.audio.push(codec);
                }
            }
        }

        extracted
    }

    pub fn extract_dtmf_codecs(sdp_str: &str) -> Vec<CodecInfo> {
        Self::extract_codec_params(sdp_str).dtmf
    }

    /// Build default codec list for RTP endpoints
    pub fn default_rtp_codecs() -> Vec<CodecType> {
        vec![
            CodecType::Opus,
            CodecType::G729,
            CodecType::G722,
            CodecType::PCMU,
            CodecType::PCMA,
            CodecType::TelephoneEvent,
        ]
    }

    /// Build default codec list for WebRTC endpoints
    pub fn default_webrtc_codecs() -> Vec<CodecType> {
        vec![
            CodecType::Opus,
            CodecType::G722,
            CodecType::PCMU,
            CodecType::PCMA,
            CodecType::TelephoneEvent,
        ]
    }

    pub fn codec_info_for_type(codec_type: CodecType) -> CodecInfo {
        CodecInfo {
            payload_type: codec_type.payload_type(),
            codec: codec_type,
            clock_rate: codec_type.clock_rate(),
            channels: codec_type.channels(),
            fmtp: codec_type.fmtp().map(str::to_owned),
        }
    }

    /// Build the codec capabilities for a locally generated RTP offer.
    ///
    /// Codec policy entries describe audio codecs only. Telephone-event is
    /// derived from the resulting audio clock rates so an Opus offer gets
    /// telephone-event/48000 while narrowband codecs get telephone-event/8000.
    pub fn build_local_rtp_codec_offer(codec_types: &[CodecType]) -> Vec<CodecInfo> {
        let mut result = Vec::new();
        for codec_type in codec_types.iter().copied().filter(CodecType::is_audio) {
            if !result
                .iter()
                .any(|codec: &CodecInfo| codec.codec == codec_type)
            {
                result.push(Self::codec_info_for_type(codec_type));
            }
        }

        Self::append_telephone_events_for_audio(&mut result, &[], true);
        result
    }

    fn codec_info_rtpmap(info: &CodecInfo) -> String {
        let codec_name = info.codec_name();

        match info.channels {
            0 | 1 => format!("{}/{}", codec_name, info.clock_rate),
            channels => format!("{}/{}/{}", codec_name, info.clock_rate, channels),
        }
    }

    fn audio_clock_rates_in_order(codecs: &[CodecInfo]) -> Vec<u32> {
        let mut rates = Vec::new();
        let mut seen = HashSet::new();

        for codec in codecs {
            if codec.is_dtmf() || !codec.codec.is_audio() {
                continue;
            }
            if seen.insert(codec.clock_rate) {
                rates.push(codec.clock_rate);
            }
        }

        rates
    }

    fn next_telephone_event_payload_type(used_pts: &HashSet<u8>) -> u8 {
        let default_pt = CodecType::TelephoneEvent.payload_type();
        if !used_pts.contains(&default_pt) {
            return default_pt;
        }

        ((default_pt + 1)..=127)
            .chain(96..default_pt)
            .find(|pt| !used_pts.contains(pt))
            .unwrap_or(default_pt)
    }

    fn append_telephone_events_for_audio(
        result: &mut Vec<CodecInfo>,
        offered_dtmf: &[CodecInfo],
        generate_missing: bool,
    ) {
        let clock_rates = Self::audio_clock_rates_in_order(result);
        if clock_rates.is_empty() {
            return;
        }

        let mut used_pts: HashSet<u8> = result.iter().map(|codec| codec.payload_type).collect();
        for clock_rate in clock_rates {
            if let Some(dtmf) = offered_dtmf.iter().find(|codec| {
                codec.clock_rate == clock_rate && !used_pts.contains(&codec.payload_type)
            }) {
                used_pts.insert(dtmf.payload_type);
                result.push(dtmf.clone());
            } else if generate_missing {
                let payload_type = Self::next_telephone_event_payload_type(&used_pts);
                used_pts.insert(payload_type);
                result.push(CodecInfo {
                    payload_type,
                    codec: CodecType::TelephoneEvent,
                    clock_rate,
                    channels: 1,
                    fmtp: CodecType::TelephoneEvent.fmtp().map(str::to_owned),
                });
            }
        }
    }

    /// Extract a negotiated leg profile from an SDP answer.
    /// Takes the first audio codec (the selected one in an answer) and selects
    /// one DTMF entry using the current call assumptions.
    pub fn extract_leg_profile(sdp: &str) -> NegotiatedLegProfile {
        let extracted = Self::extract_codec_params(sdp);
        let audio = extracted.audio.first().map(|c| NegotiatedCodec {
            codec: c.codec,
            payload_type: c.payload_type,
            clock_rate: c.clock_rate,
            channels: c.channels,
            fmtp: c.fmtp.clone(),
        });
        let video = Self::extract_video_codecs(sdp);
        let dtmf = match extracted.dtmf.len() {
            0 => None,
            1 => extracted.dtmf.first().map(|c| NegotiatedCodec {
                codec: c.codec,
                payload_type: c.payload_type,
                clock_rate: c.clock_rate,
                channels: c.channels,
                fmtp: c.fmtp.clone(),
            }),
            _ => {
                let preferred_rate = match audio.as_ref().map(|codec| codec.codec) {
                    Some(CodecType::Opus) => 48000,
                    _ => 8000,
                };
                extracted
                    .dtmf
                    .iter()
                    .find(|codec| codec.clock_rate == preferred_rate)
                    .or(extracted.dtmf.first())
                    .map(|c| NegotiatedCodec {
                        codec: c.codec,
                        payload_type: c.payload_type,
                        clock_rate: c.clock_rate,
                        channels: c.channels,
                        fmtp: c.fmtp.clone(),
                    })
            }
        };

        NegotiatedLegProfile {
            audio,
            video,
            dtmf,
            dtmf_pts: extracted.dtmf.iter().map(|c| c.payload_type).collect(),
            transport: TransportMode::Rtp,
        }
    }

    /// Extract a negotiated leg profile from an SDP answer, keeping only
    /// video RTX payload types whose `(rtx_pt -> primary_pt)` association was
    /// also present in the leg's SDP offer.
    pub fn extract_leg_profile_with_offer(
        answer_sdp: &str,
        offer: Option<&SessionDescription>,
    ) -> NegotiatedLegProfile {
        let mut profile = Self::extract_leg_profile(answer_sdp);
        if profile.video.iter().any(|codec| codec.rtx_payload_type.is_some()) {
            Self::retain_offered_video_rtx(&mut profile.video, offer);
        }
        profile
    }

    /// Extract the video codecs advertised in an SDP (offer or answer), in SDP
    /// order. Unlike [`Self::extract_codec_params`] (which drops unknown codec
    /// names through the audio-only [`CodecType`] conversion), video codec
    /// names are preserved verbatim so the supported relay codecs can be
    /// matched and unsupported codecs can be filtered explicitly.
    pub fn extract_video_codecs(sdp: &str) -> Vec<NegotiatedVideoCodec> {
        SessionDescription::parse(SdpType::Answer, sdp)
            .or_else(|_| SessionDescription::parse(SdpType::Offer, sdp))
            .map(|desc| {
                desc.media_sections
                    .iter()
                    .filter(|section| {
                        section.kind == rustrtc::MediaKind::Video
                            && !desc.is_media_rejected(section)
                            && section.direction != rustrtc::Direction::Inactive
                    })
                    .flat_map(|section| section.to_video_capabilities())
                    .map(NegotiatedVideoCodec::from)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Find a common pass-through video codec on both negotiated legs. Codec
    /// policy has already been applied while building each leg's SDP.
    pub fn find_common_video_codec(
        a: &[NegotiatedVideoCodec],
        b: &[NegotiatedVideoCodec],
    ) -> Option<(NegotiatedVideoCodec, NegotiatedVideoCodec)> {
        for ca in a {
            for cb in b {
                if ca.can_relay_to(cb) {
                    return Some((ca.clone(), cb.clone()));
                }
            }
        }
        None
    }

    /// Build video capabilities for a leg from the remote side's offer,
    /// restricted to the configured codec allow-list while preserving the
    /// remote's payload types, fmtp, and RTCP feedback.
    ///
    /// Preserving the payload types matters: `restrict_sdp_to_reference_codecs`
    /// filters a generated answer's video PTs by (name, clock) but does NOT
    /// remap them, and RFC 3264 requires an answer to echo the offer's PTs.
    /// The fmtp is carried verbatim so the answer agrees with what the remote
    /// actually sends (relevant for H264 profile-level-id). Empty when the
    /// remote has no video or none of its codecs are in the local policy.
    pub fn video_caps_for_config(
        from: &[NegotiatedVideoCodec],
        allowed_codecs: &[String],
    ) -> Vec<rustrtc::config::VideoCapability> {
        let mut caps = Vec::new();
        for c in from {
            if !allowed_codecs
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&c.name))
            {
                continue;
            }
            caps.push(rustrtc::config::VideoCapability {
                payload_type: c.payload_type,
                codec_name: c.name.clone(),
                clock_rate: c.clock_rate,
                fmtp: c.fmtp.clone(),
                rtcp_fbs: c.rtcp_fbs.clone(),
                // Keep the RTX association: browsers pair NACK retransmission
                // with the `apt` payload type, and dropping it silently
                // disables loss recovery on every relayed video leg.
                rtx_payload_type: c.rtx_payload_type,
            });
        }
        caps
    }

    /// Keep only RTX payloads accepted with the same repair and primary PT
    /// association in this leg's offer and answer.
    pub fn retain_offered_video_rtx(
        answered: &mut [NegotiatedVideoCodec],
        offer: Option<&SessionDescription>,
    ) {
        let offered_apt: Vec<_> = offer.into_iter()
            .flat_map(|desc| desc.media_sections.iter().filter(|section| {
                section.kind == MediaKind::Video
                    && !desc.is_media_rejected(section)
                    && section.direction != rustrtc::Direction::Inactive
            }))
            .map(|section| section.video_rtx_apt_map())
            .collect();
        for codec in answered {
            codec.rtx_payload_type = codec.rtx_payload_type.filter(|rtx_pt| {
                offered_apt.iter().any(|apt| apt.get(rtx_pt) == Some(&codec.payload_type))
            });
        }
    }

    /// Intersect an offered video capability list against a peer leg's
    /// negotiated video codecs, preserving the offered payload types and
    /// keeping RTX only when the matched peer codec also negotiated RTX.
    pub fn intersect_video_capabilities(
        offered: &[rustrtc::config::VideoCapability],
        peer: &[NegotiatedVideoCodec],
    ) -> Vec<rustrtc::config::VideoCapability> {
        offered
            .iter()
            .filter_map(|offered_cap| {
                let offered_codec = NegotiatedVideoCodec::from(offered_cap.clone());
                let matched = offered_codec.relay_peer(peer, true)?;
                let mut cap = offered_cap.clone();
                cap.fmtp = matched.fmtp.clone();
                if matched.rtx_payload_type.is_none() {
                    cap.rtx_payload_type = None;
                }
                Some(cap)
            })
            .collect()
    }

    /// Return the original offered capabilities accepted by a peer's SDP
    /// answer. Preserve the offer-side payload types because the caller uses
    /// this result to build the corresponding answer on the other leg.
    pub fn accepted_video_capabilities(
        offered: &[rustrtc::config::VideoCapability],
        peer_answer_sdp: &str,
        peer_offer: Option<&SessionDescription>,
    ) -> Vec<rustrtc::config::VideoCapability> {
        let mut accepted = Self::extract_video_codecs(peer_answer_sdp);
        Self::retain_offered_video_rtx(&mut accepted, peer_offer);
        // When `peer_offer` was built by remapping `offered` in-place (1-to-1
        // order and length), resolve each answered PT in `peer_offer`'s own
        // PT namespace so remapped PTs never collide with `offered` PTs.
        let peer_offered: Vec<NegotiatedVideoCodec> = peer_offer
            .map(|desc| Self::extract_video_codecs(&desc.to_sdp_string()))
            .unwrap_or_default();
        let positional_map = peer_offered.len() == offered.len()
            && peer_offered
                .iter()
                .zip(offered.iter())
                .all(|(peer_cap, offered_cap)| peer_cap.matches_relay_capability(offered_cap));

        let mut used = vec![false; offered.len()];
        accepted
            .iter()
            .filter_map(|accepted_cap| {
                let accepted_has_rtx = accepted_cap.rtx_payload_type.is_some();
                let (idx, offered_cap) = if positional_map
                    && let Some(idx) = peer_offered
                        .iter()
                        .position(|cap| cap.payload_type == accepted_cap.payload_type)
                    && !used[idx]
                    && accepted_cap.matches_relay_capability(&offered[idx])
                {
                    (idx, &offered[idx])
                } else {
                    let available = offered.iter().enumerate().filter(|&(idx, offered_cap)| {
                        !used[idx] && accepted_cap.matches_relay_capability(offered_cap)
                    });
                    let pick = |match_rtx_posture: bool| {
                        let pool = available.clone().filter(move |&(_, cap)| {
                            !match_rtx_posture
                                || (cap.rtx_payload_type.is_some() == accepted_has_rtx)
                        });
                        pool.clone()
                            .find(|&(_, cap)| {
                                cap.payload_type == accepted_cap.payload_type
                                    && same_fmtp_params(
                                        cap.fmtp.as_deref(),
                                        accepted_cap.fmtp.as_deref(),
                                    )
                            })
                            .or_else(|| {
                                pool.clone().find(|&(_, cap)| {
                                    same_fmtp_params(
                                        cap.fmtp.as_deref(),
                                        accepted_cap.fmtp.as_deref(),
                                    )
                                })
                            })
                            .or_else(|| pool.clone().next())
                    };
                    pick(true).or_else(|| pick(false))?
                };
                used[idx] = true;
                let mut cap = offered_cap.clone();
                // Adopt the peer answer's negotiated fmtp (e.g. H.264 level and
                // sprop-parameter-sets per RFC 6184 §8.2.2, including `None`
                // when the peer omitted fmtp) rather than echoing the caller's
                // own offer parameters back as the callee's stream.
                cap.fmtp = accepted_cap.fmtp.clone();
                if !accepted_has_rtx {
                    cap.rtx_payload_type = None;
                }
                Some(cap)
            })
            .collect()
    }

    /// Assign video payload types that do not collide with other media on a
    /// BUNDLE transport. A bundled leg can then infer the media kind from
    /// the PT even when an RTP packet arrives without a usable MID.
    pub fn remap_bundle_video_payload_types(
        caps: &mut [rustrtc::config::VideoCapability],
        occupied_payload_types: impl IntoIterator<Item = u8>,
    ) -> anyhow::Result<()> {
        let mut used_payload_types: HashSet<u8> = occupied_payload_types.into_iter().collect();
        for cap in caps {
            // Primary payload type first. RTX PTs are reserved alongside so
            // a remapped primary can never land on another codec's rtx slot.
            if used_payload_types.contains(&cap.payload_type) {
                cap.payload_type = (96..=127)
                    .find(|payload_type| !used_payload_types.contains(payload_type))
                    .ok_or(MediaNegotiationError::NoFreeVideoPayloadType)?;
            }
            used_payload_types.insert(cap.payload_type);
            // The rtx association follows its primary: when the primary moved
            // (or the old rtx PT collides with an occupied slot), re-seat the
            // rtx PT too — the `apt=` fmtp is regenerated from it on rewrite.
            if let Some(rtx) = cap.rtx_payload_type {
                if used_payload_types.contains(&rtx) {
                    cap.rtx_payload_type = Some(
                        (96..=127)
                            .find(|payload_type| !used_payload_types.contains(payload_type))
                            .ok_or(MediaNegotiationError::NoFreeVideoPayloadType)?,
                    );
                }
                if let Some(rtx) = cap.rtx_payload_type {
                    used_payload_types.insert(rtx);
                }
            }
        }
        Ok(())
    }

    /// Replace an SDP's video formats and codec attributes with `caps`.
    ///
    /// Codec formats come from the shared capabilities. Transport-wide
    /// congestion feedback is negotiated on the local WebRTC leg.
    /// Cross-media payload-type collision handling belongs to the
    /// BUNDLE leg setup; plain RTP uses separate transports and may reuse the
    /// same payload type for audio and video.
    pub fn rewrite_video_capabilities(
        sdp_type: SdpType,
        sdp: &str,
        caps: &[rustrtc::config::VideoCapability],
    ) -> anyhow::Result<String> {
        let mut desc = SessionDescription::parse(sdp_type, sdp)?;
        let bundle_mids: HashSet<String> = desc
            .session
            .attributes
            .iter()
            .filter(|a| a.key == "group")
            .filter_map(|a| a.value.as_deref())
            .filter(|v| v.starts_with("BUNDLE"))
            .flat_map(|v| v.split_whitespace().skip(1))
            .map(str::to_string)
            .collect();
        if let Some(video_section) = desc
            .media_sections
            .iter_mut()
            .find(|section| section.kind == MediaKind::Video)
        {
            let video_in_bundle =
                !video_section.mid.is_empty() && bundle_mids.contains(&video_section.mid);
            let ordered_caps = caps.to_vec();

            if !ordered_caps.iter().any(|cap| cap.rtx_payload_type.is_some()) {
                video_section.strip_fid_ssrcs();
            }

            if ordered_caps.is_empty() {
                let rejected_mid = video_section.mid.clone();
                video_section.port = 0;
                video_section.direction = rustrtc::Direction::Inactive;
                video_section
                    .attributes
                    .retain(|attr| attr.key != "bundle-only");
                if !rejected_mid.is_empty() {
                    for attr in &mut desc.session.attributes {
                        if attr.key == "group"
                            && let Some(val) = attr.value.as_deref()
                            && val.starts_with("BUNDLE")
                        {
                            let kept: Vec<&str> = val
                                .split_whitespace()
                                .skip(1)
                                .filter(|token| *token != rejected_mid)
                                .collect();
                            attr.value = if kept.is_empty() {
                                None
                            } else {
                                Some(format!("BUNDLE {}", kept.join(" ")))
                            };
                        }
                    }
                    desc.session
                        .attributes
                        .retain(|attr| !(attr.key == "group" && attr.value.is_none()));
                }
                return Ok(desc.to_sdp_string());
            }

            video_section.formats = ordered_caps
                .iter()
                .map(|cap| cap.payload_type.to_string())
                .collect();
            video_section
                .attributes
                .retain(|attr| !matches!(attr.key.as_str(), "rtpmap" | "fmtp" | "rtcp-fb"));

            // rustrtc renders freshly added video transceivers as `m=video 0`
            // without `a=rtcp-mux` — even under `RtcpMuxPolicy::Require` —
            // while the audio m-line carries mux attributes and BUNDLE groups
            // both m-lines. A BUNDLE member without rtcp-mux is rejected by
            // browsers on setLocalDescription (`rtcp-mux must be enabled when
            // BUNDLE is enabled` → JsSIP answers 500). When the session's own
            // mux posture says BUNDLE/mux, restore the video m-line to an
            // answerable state: a real port placeholder and `a=rtcp-mux`.
            // Plain-RTP sessions without mux are left untouched.
            if video_in_bundle {
                let is_bundle_only_offer = sdp_type == SdpType::Offer
                    && video_section.port == 0
                    && video_section
                        .attributes
                        .iter()
                        .any(|attr| attr.key == "bundle-only");
                if !is_bundle_only_offer {
                    if video_section.port == 0 {
                        // SDP placeholder port for ICE-managed media (RFC 3264
                        // §6; the real transport comes from ICE candidates).
                        video_section.port = 9;
                    }
                    if video_section.port != 0 {
                        // RFC 9143 §7.3.3: `a=bundle-only` is only valid with port 0.
                        video_section
                            .attributes
                            .retain(|attr| attr.key != "bundle-only");
                    }
                }
                if !video_section
                    .attributes
                    .iter()
                    .any(|attr| attr.key == "rtcp-mux")
                {
                    video_section
                        .attributes
                        .push(Attribute::new("rtcp-mux", None));
                }
            }

            let browser_transport = video_section.protocol == "UDP/TLS/RTP/SAVPF";
            let browser_twcc = browser_transport
                && video_section.get_extmap_id(rustrtc::sdp::TRANSPORT_CC_URI).is_some();

            for cap in ordered_caps {
                video_section.attributes.push(Attribute::new(
                    "rtpmap",
                    Some(format!(
                        "{} {}/{}",
                        cap.payload_type, cap.codec_name, cap.clock_rate
                    )),
                ));
                if let Some(fmtp) = &cap.fmtp {
                    video_section.attributes.push(Attribute::new(
                        "fmtp",
                        Some(format!("{} {}", cap.payload_type, fmtp)),
                    ));
                }
                for feedback in &cap.rtcp_fbs {
                    // Only advertise video feedback mechanisms that rustpbx
                    // relays across legs (NACK, PLI, FIR); hop-specific rate
                    // feedback like `ccm tmmbr`, `goog-remb`, and `trr-int` is
                    // stripped on all legs (`transport-cc` is added below for
                    // WebRTC legs only).
                    if !matches!(feedback.as_str(), "nack" | "nack pli" | "ccm fir") {
                        continue;
                    }
                    video_section.attributes.push(Attribute::new(
                        "rtcp-fb",
                        Some(format!("{} {}", cap.payload_type, feedback)),
                    ));
                }
                if browser_twcc
                    && (sdp_type == SdpType::Offer
                        || cap.rtcp_fbs.iter().any(|fb| fb == "transport-cc"))
                {
                    video_section.attributes.push(Attribute::new(
                        "rtcp-fb",
                        Some(format!("{} transport-cc", cap.payload_type)),
                    ));
                }
                // RTX retransmission association (RFC 4588): the rtx PT rides
                // the m-line and points at its primary via `apt=`. Without
                // it browsers cannot retransmit lost packets after NACK,
                // leaving visible corruption until the next keyframe.
                if let Some(rtx_pt) = cap.rtx_payload_type {
                    video_section.formats.push(rtx_pt.to_string());
                    video_section.attributes.push(Attribute::new(
                        "rtpmap",
                        Some(format!("{} rtx/{}", rtx_pt, cap.clock_rate)),
                    ));
                    video_section.attributes.push(Attribute::new(
                        "fmtp",
                        Some(format!("{} apt={}", rtx_pt, cap.payload_type)),
                    ));
                }
            }
        }
        Ok(desc.to_sdp_string())
    }

    /// Build codec list for an outgoing offer to the callee.
    ///
    /// Algorithm:
    /// 1. The policy (allow list, or the PBX default when empty) is used as a
    ///    filter, not an ordering. Caller-common codecs are offered first in the
    ///    CALLER'S offer order, preserving caller PT, so the codec the caller
    ///    actually transmits (its first-listed codec) is what the callee is most
    ///    likely to pick — avoiding needless transcoding.
    /// 2. Append policy codecs the caller did not offer, using local default PTs.
    ///    These extras allow transcoding when the callee cannot use any caller codec.
    /// 3. For DTMF: append telephone-event entries after the final audio codec
    ///    list, one per audio RTP clock rate, preserving the final audio clock-rate
    ///    order. Caller-offered telephone-event PTs are reused when their rate
    ///    matches; missing rates are generated locally.
    pub fn build_callee_codec_offer_with_allow(
        caller_sdp: &str,
        allow_codecs: &[CodecType],
    ) -> Vec<CodecInfo> {
        let extracted = Self::extract_codec_params(caller_sdp);
        let policy: Vec<_> = if allow_codecs.is_empty() {
            Self::default_rtp_codecs()
                .into_iter()
                .filter(|codec| *codec != CodecType::TelephoneEvent && codec.is_audio())
                .collect()
        } else {
            allow_codecs
                .iter()
                .copied()
                .filter(|codec| *codec != CodecType::TelephoneEvent && codec.is_audio())
                .collect()
        };

        let mut result: Vec<CodecInfo> = Vec::new();

        for codec in extracted.audio.iter() {
            if policy.contains(&codec.codec) && !result.iter().any(|r| r.codec == codec.codec) {
                result.push(codec.clone());
            }
        }

        for codec_type in policy {
            if !result.iter().any(|r| r.codec == codec_type) {
                result.push(Self::codec_info_for_type(codec_type));
            }
        }

        Self::append_telephone_events_for_audio(&mut result, &extracted.dtmf, true);

        result
    }

    /// Normalize a generated WebRTC offer's codec list.
    ///
    /// G.729 is no longer special-cased: it is advertised on a WebRTC leg
    /// exactly when the effective codec policy selects it (e.g. `g729` listed
    /// in `[proxy] audio_codecs`, a route/trunk `allow_codecs`, or a
    /// destination-trunk codec), in the configured / caller order. This keeps
    /// negotiation consistent with the media plane, which already negotiates
    /// and transcodes G.729 over rustrtc transports just like over plain RTP.
    /// Codecs a client cannot handle (browsers do not implement G.729) are
    /// simply not selected by that client's answer.
    ///
    /// Still enforced here:
    /// - telephone-event entries are kept only when their clock rate matches a
    ///   retained audio codec;
    /// - if the list would otherwise contain no audio codec, fall back to the
    ///   WebRTC default set so the generated SDP never has a DTMF-only audio
    ///   m-line.
    pub fn filter_webrtc_offer_codecs(caller_sdp: &str, codecs: Vec<CodecInfo>) -> Vec<CodecInfo> {
        let mut filtered = codecs;

        let audio_clock_rates: HashSet<_> = Self::audio_clock_rates_in_order(&filtered)
            .into_iter()
            .collect();
        if audio_clock_rates.is_empty() {
            return Self::build_callee_codec_offer_with_allow(
                caller_sdp,
                &Self::default_webrtc_codecs(),
            );
        }

        filtered.retain(|codec| !codec.is_dtmf() || audio_clock_rates.contains(&codec.clock_rate));
        filtered
    }

    /// Select the final audio codec list for an SDP answer: a strict subset of
    /// the offer, keeping the caller-offered payload types.
    ///
    /// On a re-INVITE (`previous_negotiated_codec.is_some()`):
    /// - If the paired peer's primary codec is present in the offer, intersect
    ///   with the peer's audio codecs and place the peer's primary codec first
    ///   so the bridge uses zero-copy `RewriteRelay` (upgrading a previously
    ///   transcoded leg to relay when the offer adds the peer's codec).
    /// - Otherwise (transcoding is unavoidable or the leg is unpaired), keep
    ///   the strict single-codec pin on `previous_negotiated_codec` if still
    ///   offered.
    ///
    /// Without a previous codec (initial answer), filter by the peer's audio
    /// codecs or `allow_codecs` and preserve the offer's order.
    /// Returns `None` when no compatible audio codec exists.
    pub fn select_answer_codecs(
        offer_sdp: &str,
        preferred_peer_sdp: Option<&str>,
        previous_negotiated_codec: Option<CodecType>,
        allow_codecs: &[CodecType],
    ) -> Option<Vec<CodecInfo>> {
        let peer_params = preferred_peer_sdp.map(Self::extract_codec_params);
        let peer_codecs: Vec<_> = peer_params
            .iter()
            .flat_map(|peer| peer.audio.iter().map(|c| c.codec))
            .collect();
        let peer_disables_g729_annexb = peer_params.as_ref().is_some_and(|peer| {
            peer.audio
                .iter()
                .any(|c| c.codec == CodecType::G729 && !g729_annexb_enabled(c.fmtp.as_deref()))
        });
        let offer_params = Self::extract_codec_params(offer_sdp);
        let offer_has = |target: CodecType| offer_params.audio.iter().any(|c| c.codec == target);

        let peer_primary_in_offer = peer_codecs.first().copied().filter(|&c| offer_has(c));
        let prev_codec_in_offer = previous_negotiated_codec.filter(|&c| offer_has(c));
        let has_peer_intersection = peer_codecs.iter().any(|&c| offer_has(c));
        let is_reinvite = previous_negotiated_codec.is_some();

        let mut answer_codecs = if is_reinvite && let Some(relay_primary) = peer_primary_in_offer {
            // Fast path (RewriteRelay): keep all common peer codecs, with the
            // peer's primary codec at index 0.
            let mut list = Self::build_codec_list_from_offer(offer_sdp, &peer_codecs);
            if let Some(pos) = list.iter().position(|c| c.codec == relay_primary) {
                list[..=pos].rotate_right(1);
            }
            list
        } else if let Some(pinned) = prev_codec_in_offer {
            // Slow path (TranscodePeer) or unpaired leg: keep only the active
            // single codec so the local encoder/decoder cannot diverge.
            Self::build_codec_list_from_offer(offer_sdp, &[pinned])
        } else if peer_codecs.is_empty() {
            Self::build_codec_list_from_offer(offer_sdp, allow_codecs)
        } else if has_peer_intersection {
            Self::build_codec_list_from_offer(offer_sdp, &peer_codecs)
        } else {
            // No common codec with peer (guaranteed TranscodePeer): filter by
            // `allow_codecs` and pin to the first audio codec (+ matching DTMF).
            let allowed = Self::build_codec_list_from_offer(offer_sdp, allow_codecs);
            match allowed.iter().find(|c| !c.is_dtmf()) {
                Some(first) => Self::build_codec_list_from_offer(offer_sdp, &[first.codec]),
                None => allowed,
            }
        };
        // Propagate G.729 `annexb=no` from the peer answer (RFC 3551 §4.5.6):
        // if the callee disabled Annex B, the answer to the caller must also
        // advertise `annexb=no` so the caller does not emit 2-byte SID frames
        // toward a G.729A-only callee (and both legs stay eligible for pure relay).
        if peer_disables_g729_annexb {
            for codec in &mut answer_codecs {
                if codec.codec == CodecType::G729 {
                    codec.fmtp = Some(disable_g729_annexb(codec.fmtp.as_deref()));
                }
            }
        }
        if answer_codecs.is_empty() {
            None
        } else {
            Some(answer_codecs)
        }
    }

    pub fn rewrite_sdp_codec_list(sdp: &str, new_codecs: &[CodecInfo]) -> Option<String> {
        if new_codecs.is_empty() {
            return None;
        }
        let mut desc = SessionDescription::parse(SdpType::Offer, sdp)
            .or_else(|_| SessionDescription::parse(SdpType::Answer, sdp))
            .ok()?;

        if let Some(section) = desc
            .media_sections
            .iter_mut()
            .find(|m| m.kind == MediaKind::Audio)
        {
            section.formats.clear();
            section
                .attributes
                .retain(|a| !matches!(a.key.as_str(), "rtpmap" | "fmtp" | "rtcp-fb"));

            let mut seen_pts = HashSet::new();
            for info in new_codecs {
                let pt = info.payload_type;
                if !seen_pts.insert(pt) {
                    continue;
                }
                section.formats.push(pt.to_string());
                section.attributes.push(Attribute {
                    key: "rtpmap".to_string(),
                    value: Some(format!("{} {}", pt, Self::codec_info_rtpmap(info))),
                });
                if let Some(fmtp) = info.fmtp.as_deref() {
                    section.attributes.push(Attribute {
                        key: "fmtp".to_string(),
                        value: Some(format!("{} {}", pt, fmtp)),
                    });
                }
            }
        }

        Some(desc.to_sdp_string())
    }

    /// Force the video m-line to inactive (port 0) in an SDP answer/offer,
    /// per RFC 3264 §5.2/§6. Used when the media policy strips video from the
    /// media path (e.g. `video_policy = "strip"`): the proxy neither sends nor
    /// relays video, so the answer must not advertise a usable video m-line.
    pub fn strip_video_from_sdp(sdp: &str) -> Option<String> {
        let mut desc = SessionDescription::parse(SdpType::Offer, sdp)
            .or_else(|_| SessionDescription::parse(SdpType::Answer, sdp))
            .ok()?;
        let mut found_video = false;
        for section in desc.media_sections.iter_mut() {
            if section.kind == MediaKind::Video {
                section.port = 0;
                section.direction = rustrtc::Direction::Inactive;
                found_video = true;
            }
        }
        if found_video {
            Some(desc.to_sdp_string())
        } else {
            None
        }
    }

    /// M0 fax safety (DEC-6): an anchored answer must never hand a live port
    /// to the T.38 image m-line — rustrtc would answer it with a real port and
    /// a crypto format the far end may switch to, while the PBX has no UDPTL
    /// relay yet (the "T.38 into a black hole" failure). The image m-line goes
    /// inactive so both ends stay on the negotiated audio codec.
    pub fn strip_image_from_sdp(sdp: &str) -> Option<String> {
        let mut desc = SessionDescription::parse(SdpType::Offer, sdp)
            .or_else(|_| SessionDescription::parse(SdpType::Answer, sdp))
            .ok()?;
        let mut found_image = false;
        for section in desc.media_sections.iter_mut() {
            if section.kind == MediaKind::Image {
                section.port = 0;
                section.direction = rustrtc::Direction::Inactive;
                found_image = true;
            }
        }
        if found_image {
            Some(desc.to_sdp_string())
        } else {
            None
        }
    }

    /// Mode B relay rewrite: point the `m=image` UDPTL m-line at the PBX's
    /// relay socket (`ip:port`) so both far ends send their UDPTL datagrams
    /// to the PBX, which pumps them between the legs. The audio m-line is
    /// untouched.
    pub fn rewrite_image_relay(sdp: &str, ip: &str, port: u16) -> Option<String> {
        let mut desc = SessionDescription::parse(SdpType::Offer, sdp)
            .or_else(|_| SessionDescription::parse(SdpType::Answer, sdp))
            .ok()?;
        let mut found_image = false;
        for section in desc.media_sections.iter_mut() {
            if section.kind == MediaKind::Image {
                section.port = port;
                section.connection = Some(rustrtc::sdp::connection_address(ip.parse().unwrap_or(core::net::IpAddr::V4(
                    core::net::Ipv4Addr::UNSPECIFIED,
                ))));
                found_image = true;
            }
        }
        if found_image {
            Some(desc.to_sdp_string())
        } else {
            None
        }
    }

    pub fn build_codec_list_from_offer(
        offer_sdp: &str,
        preferred_codecs: &[CodecType],
    ) -> Vec<CodecInfo> {
        let extracted = Self::extract_codec_params(offer_sdp);
        let policy: Vec<_> = preferred_codecs
            .iter()
            .copied()
            .filter(|codec| *codec != CodecType::TelephoneEvent && codec.is_audio())
            .collect();

        let audio = if policy.is_empty() {
            // No policy: honor the offerer's own preference order.
            extracted.audio.clone()
        } else {
            // Policy present: treat it as a filter, not a reorder. Keep the
            // offerer's order for codecs shared with the policy so the answer
            // lists the caller's preferred codec first (RFC 3264 interop) and
            // the bridge ingress profile PT matches what the caller actually
            // transmits.
            let audio: Vec<_> = extracted
                .audio
                .iter()
                .filter(|codec| policy.contains(&codec.codec))
                .cloned()
                .collect();
            if audio.is_empty() {
                // No intersection: fall back to the offerer's order instead of
                // an empty audio list (which would drop the m-line).
                extracted.audio.clone()
            } else {
                audio
            }
        };

        let mut result = audio;
        let has_dtmf = !extracted.dtmf.is_empty();
        Self::append_telephone_events_for_audio(&mut result, &extracted.dtmf, false);
        // An endpoint may clock its telephone-event at a different rate than
        // its audio codec (e.g. a WebRTC offer with Opus/48000 +
        // telephone-event/8000). The strict clock match above then drops the
        // event codec from the answer, the remote's RFC 4733 events become
        // unanswerable, and DTMF dies silently on every post-answer relay
        // (the egress maps the offered PT/rate via build_dtmf_frame, but only
        // when the answer carried the event codec at all). Echo the offered
        // event codec as a fallback; the egress converts rates on relay.
        if !result.iter().any(|codec| codec.codec == CodecType::TelephoneEvent) {
            if let Some(offered) = extracted.dtmf.first() {
                tracing::debug!(
                    offered_pt = offered.payload_type,
                    offered_clock = offered.clock_rate,
                    "answer echoes offered telephone-event whose clock differs from the audio codec"
                );
                result.push(offered.clone());
            }
        }
        if !has_dtmf {
            tracing::debug!(
                dtmf_in_offer = false,
                audio_codecs = ?result.iter().map(|c| (c.payload_type, &c.codec, c.clock_rate)).collect::<Vec<_>>(),
                "build_codec_list_from_offer: no telephone-event in caller offer, DTMF will not be added to answer"
            );
        }
        result
    }

    /// RFC 3264/4317 hold-signal test for a re-INVITE offer's audio
    /// direction: any non-`sendrecv` direction signals hold; `sendrecv`
    /// with a zero C-line (port 0 / `0.0.0.0`, non-ICE sections) also
    /// signals hold per the RFC 4317 convention some endpoints use.
    pub fn signals_hold(
        direction: rustrtc::Direction,
        offer: Option<&SessionDescription>,
    ) -> bool {
        if !matches!(direction, rustrtc::Direction::SendRecv) {
            return true;
        }
        if let Some(offer) = offer {
            for section in offer
                .media_sections
                .iter()
                .filter(|section| section.kind == MediaKind::Audio)
            {
                if section.port == 0 {
                    return true;
                }
                if Self::section_has_zero_hold_connection(
                    section,
                    offer.session.connection.as_deref(),
                ) {
                    return true;
                }
            }
        }
        false
    }

    /// Returns `true` when the connection C-line value represents a "zero" address,
    /// commonly used to signal media hold per RFC 4317.
    pub fn is_zero_connection(c: &str) -> bool {
        let trimmed = c.trim();
        trimmed == "IN IP4 0.0.0.0" || trimmed == "IN IP6 ::" || trimmed == "IN IP6 0:0:0:0:0:0:0:0"
    }

    /// True when an SDP media section signals hold via a zero C-line
    /// (RFC 4317 convention). Sections using ICE (WebRTC) are excluded:
    /// they reuse the zero C-line with active media flowing.
    pub fn section_has_zero_hold_connection(
        section: &rustrtc::MediaSection,
        session_connection: Option<&str>,
    ) -> bool {
        let uses_ice = section.protocol.contains("UDP/TLS")
            || section
                .attributes
                .iter()
                .any(|attribute| matches!(attribute.key.as_str(), "ice-ufrag" | "candidate"));
        !uses_ice
            && section
                .connection
                .as_deref()
                .or(session_connection)
                .is_some_and(Self::is_zero_connection)
    }

    /// Align the answer SDP direction per media section to the mirror of the
    /// offer direction per RFC 3264 §5.1:
    ///
    /// | Offer        | Answer       |
    /// |--------------|--------------|
    /// | `sendonly`   | `recvonly`   |
    /// | `recvonly`   | `sendonly`   |
    /// | `inactive`   | `inactive`   |
    /// | `sendrecv`   | `sendrecv`   |
    ///
    /// Also treats rejected media and a zero connection address that
    /// signals hold as equivalent to `inactive`.
    ///
    /// Sections are matched by index between offer and answer (the answer
    /// is expected to have the same number of `m=` lines).
    pub fn align_answer_direction_with_offer(offer_sdp: &str, answer_sdp: &str) -> String {
        let Ok(offer) = SessionDescription::parse(SdpType::Offer, offer_sdp) else {
            tracing::warn!("Failed to parse offer SDP for direction alignment, returning answer unchanged");
            return answer_sdp.to_string();
        };

        // Per offer-section: target answer direction string, or None to keep as-is.
        let target_dirs: Vec<Option<&'static str>> = offer
            .media_sections
            .iter()
            .map(|s| {
                if offer.is_media_rejected(s) {
                    return Some("inactive");
                }
                if Self::section_has_zero_hold_connection(s, offer.session.connection.as_deref()) {
                    return Some("inactive");
                }
                match s.direction {
                    rustrtc::Direction::SendOnly => Some("recvonly"),
                    rustrtc::Direction::RecvOnly => Some("sendonly"),
                    rustrtc::Direction::Inactive => Some("inactive"),
                    rustrtc::Direction::SendRecv => None,
                }
            })
            .collect();

        let mut out = String::with_capacity(answer_sdp.len() + 64);
        let mut section_idx = 0usize;
        let mut seen_m = false;

        for line in answer_sdp.lines() {
            let l = line.strip_suffix('\r').unwrap_or(line);
            if l.starts_with("m=") {
                section_idx = if seen_m { section_idx + 1 } else { 0 };
                seen_m = true;
                out.push_str(l);
                out.push_str("\r\n");
                continue;
            }
            if seen_m {
                if let Some(dir) = target_dirs.get(section_idx).copied().flatten() {
                    if matches!(l, "a=sendrecv" | "a=sendonly" | "a=recvonly" | "a=inactive") {
                        out.push_str("a=");
                        out.push_str(dir);
                        out.push_str("\r\n");
                        continue;
                    }
                }
            }
            out.push_str(l);
            out.push_str("\r\n");
        }

        out
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn test_video_codecs() -> Vec<rustrtc::config::VideoCapability> {
        vec![rustrtc::config::VideoCapability {
            payload_type: 96,
            codec_name: "H264".to_string(),
            clock_rate: 90000,
            fmtp: Some("packetization-mode=1;profile-level-id=42e01f".to_string()),
            rtcp_fbs: vec!["nack".to_string(), "nack pli".to_string()],
            rtx_payload_type: None,
        }]
    }

    fn video_cap(
        payload_type: u8,
        codec_name: &str,
        fmtp: Option<&str>,
        rtcp_fbs: &[&str],
    ) -> rustrtc::config::VideoCapability {
        rustrtc::config::VideoCapability {
            payload_type,
            codec_name: codec_name.to_string(),
            clock_rate: 90000,
            fmtp: fmtp.map(str::to_string),
            rtcp_fbs: rtcp_fbs
                .iter()
                .map(|feedback| feedback.to_string())
                .collect(),
            rtx_payload_type: None,
        }
    }

    fn video_cap_with_rtx(
        payload_type: u8,
        rtx_payload_type: u8,
        codec_name: &str,
        fmtp: Option<&str>,
        rtcp_fbs: &[&str],
    ) -> rustrtc::config::VideoCapability {
        let mut cap = video_cap(payload_type, codec_name, fmtp, rtcp_fbs);
        cap.rtx_payload_type = Some(rtx_payload_type);
        cap
    }

    #[test]
    fn rewrite_video_capabilities_preserves_offer_order() {
        let generated_offer = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 103 107 104\r\n\
a=mid:1\r\n\
a=sendrecv\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=rtcp-fb:96 nack\r\n\
a=rtpmap:103 H264/90000\r\n\
a=fmtp:103 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n\
a=rtcp-fb:103 nack pli\r\n\
a=rtpmap:107 H264/90000\r\n\
a=fmtp:107 level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42001f\r\n\
a=rtcp-fb:107 nack pli\r\n\
a=rtpmap:104 VP9/90000\r\n\
a=rtcp-fb:104 nack\r\n";
        let source_caps = vec![
            video_cap(96, "H264", Some("profile-level-id=42801F"), &[]),
            video_cap(97, "VP8", None, &[]),
        ];

        let rewritten = MediaNegotiator::rewrite_video_capabilities(
            SdpType::Offer,
            generated_offer,
            &source_caps,
        )
        .unwrap();

        assert!(rewritten.contains("m=video 9 UDP/TLS/RTP/SAVPF 96 97\r\n"));
        assert!(rewritten.contains("a=rtpmap:96 H264/90000\r\n"));
        assert!(rewritten.contains("a=fmtp:96 profile-level-id=42801F\r\n"));
        assert!(rewritten.contains("a=rtpmap:97 VP8/90000\r\n"));
        assert!(!rewritten.contains("a=rtpmap:107 H264/90000\r\n"));
        assert!(!rewritten.contains("a=rtpmap:104 VP9/90000\r\n"));
        assert!(!rewritten.contains("a=rtcp-fb:104 "));
    }

    #[test]
    fn rewrite_video_capabilities_preserves_answer_payload_and_fmtp() {
        let generated_answer = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 4000 UDP/TLS/RTP/SAVPF 96\r\n\
a=sendrecv\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 packetization-mode=1;profile-level-id=42e01f\r\n";
        let source_caps = vec![video_cap(
            97,
            "H264",
            Some("profile-level-id=42801F"),
            &["nack pli", "ccm fir"],
        )];

        let answer = MediaNegotiator::rewrite_video_capabilities(
            SdpType::Answer,
            generated_answer,
            &source_caps,
        )
        .unwrap();

        assert!(answer.contains("m=video 4000 UDP/TLS/RTP/SAVPF 97\r\n"));
        assert!(answer.contains("a=rtpmap:97 H264/90000\r\n"));
        assert!(answer.contains("a=fmtp:97 profile-level-id=42801F\r\n"));
        assert!(answer.contains("a=rtcp-fb:97 nack pli\r\n"));
        assert!(answer.contains("a=rtcp-fb:97 ccm fir\r\n"));
        assert!(!answer.contains("a=rtpmap:96 H264/90000\r\n"));
        assert!(!answer.contains("packetization-mode=1"));
    }

    #[test]
    fn browser_video_feedback_is_negotiated_independently_of_the_sip_leg() {
        let sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 97\r\n\
a=rtpmap:97 H264/90000\r\n\
a=extmap:5 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\n";
        let mut caps = [video_cap(
            97, "H264", Some("profile-level-id=42801F"), &["nack pli", "ccm tmmbr"],
        )];
        let offer = MediaNegotiator::rewrite_video_capabilities(SdpType::Offer, sdp, &caps).unwrap();
        assert!(offer.contains("a=rtcp-fb:97 transport-cc\r\n"));
        assert!(offer.contains("a=rtcp-fb:97 nack pli\r\n"));
        assert!(!offer.contains("ccm tmmbr"));

        let answer = MediaNegotiator::rewrite_video_capabilities(SdpType::Answer, sdp, &caps).unwrap();
        assert!(!answer.contains("a=rtcp-fb:97 transport-cc"));

        caps[0].rtcp_fbs.push("transport-cc".into());
        let answer = MediaNegotiator::rewrite_video_capabilities(SdpType::Answer, sdp, &caps).unwrap();
        assert!(answer.contains("a=rtcp-fb:97 transport-cc\r\n"));

        let sip = sdp.split("a=extmap:").next().unwrap().replace("UDP/TLS/RTP/SAVPF", "RTP/AVP");
        let offer = MediaNegotiator::rewrite_video_capabilities(SdpType::Offer, &sip, &caps).unwrap();
        assert!(!offer.contains("transport-cc"));
        assert!(!offer.contains("ccm tmmbr"));
        assert!(offer.contains("a=rtcp-fb:97 nack pli\r\n"));
    }

    #[test]
    fn accepted_video_capabilities_keep_offer_payload_types() {
        let offered = vec![
            video_cap(96, "H264", Some("profile-level-id=42801F"), &[]),
            video_cap(98, "VP8", None, &[]),
        ];
        let peer_answer = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 5000 RTP/AVP 110\r\n\
a=sendrecv\r\n\
a=rtpmap:110 VP8/90000\r\n";

        let accepted = MediaNegotiator::accepted_video_capabilities(&offered, peer_answer, None);
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].codec_name, "VP8");
        assert_eq!(accepted[0].payload_type, 98);

        let rejected_answer = peer_answer
            .replace("m=video 5000", "m=video 0")
            .replace("a=sendrecv", "a=inactive");
        assert!(
            MediaNegotiator::accepted_video_capabilities(&offered, &rejected_answer, None).is_empty()
        );
    }

    #[test]
    fn relay_answer_retains_only_jointly_negotiated_rtx() {
        let offered = [video_cap_with_rtx(102, 103, "H264", None, &["nack", "nack pli", "ccm fir"])];
        let peer_offer = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=video 5000 RTP/AVP 110 111\r\n\
a=rtpmap:110 H264/90000\r\n\
a=rtpmap:111 rtx/90000\r\n\
a=fmtp:111 apt=110\r\n";
        let peer_offer_desc = SessionDescription::parse(SdpType::Offer, peer_offer).unwrap();
        let mutually_accepted = MediaNegotiator::accepted_video_capabilities(
            &offered, peer_offer, Some(&peer_offer_desc),
        );
        assert_eq!(mutually_accepted[0].payload_type, 102);
        assert_eq!(mutually_accepted[0].rtx_payload_type, Some(103));

        // Some endpoints retain stale rtpmap/fmtp after removing the repair PT
        // from m=video. The offer alone does not negotiate the repair format.
        let declined = peer_offer.replace("RTP/AVP 110 111", "RTP/AVP 110");
        let accepted_primary = MediaNegotiator::accepted_video_capabilities(
            &offered, &declined, Some(&peer_offer_desc),
        );
        assert_eq!(accepted_primary[0].rtx_payload_type, None);

        let draft = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=video 5002 RTP/AVP 102 103\r\n\
a=rtpmap:102 H264/90000\r\n\
a=rtpmap:103 rtx/90000\r\n\
a=fmtp:103 apt=102\r\n\
a=ssrc-group:FID 123 456\r\n\
a=ssrc:123 cname:video\r\n\
a=ssrc:456 cname:video\r\n";
        let answer = MediaNegotiator::rewrite_video_capabilities(
            SdpType::Answer, draft, &accepted_primary,
        ).unwrap();
        assert!(answer.contains("m=video 5002 RTP/AVP 102\r\n"));
        assert!(answer.contains("a=ssrc:123 cname:video"));
        assert!(answer.contains("a=rtcp-fb:102 nack\r\n"));
        assert!(answer.contains("a=rtcp-fb:102 nack pli\r\n"));
        assert!(answer.contains("a=rtcp-fb:102 ccm fir\r\n"));
        assert!(!answer.contains("a=ssrc:456"));
        assert!(!answer.contains("a=ssrc-group:FID"));
        assert!(!answer.contains("rtx/90000"));
        assert!(!answer.contains("apt=102"));

        let answer = MediaNegotiator::rewrite_video_capabilities(
            SdpType::Answer, draft, &mutually_accepted,
        ).unwrap();
        assert!(answer.contains("m=video 5002 RTP/AVP 102 103\r\n"));
        assert!(answer.contains("a=ssrc-group:FID 123 456"));
        assert!(answer.contains("a=fmtp:103 apt=102"));
    }

    #[test]
    fn accepted_video_capabilities_preserves_rtx_across_pt_remap() {
        let fmtp = Some("profile-level-id=42e01f;packetization-mode=1");
        let offered = [
            video_cap_with_rtx(96, 120, "H264", fmtp, &["nack", "nack pli", "ccm fir"]),
            video_cap(97, "H264", fmtp, &["nack", "nack pli", "ccm fir"]),
        ];
        // Callee remapped caller PT 96 -> 97 with RTX 121 and answered PT 97 + RTX 121.
        let callee_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=video 5000 RTP/AVP 97 121\r\n\
a=rtpmap:97 H264/90000\r\n\
a=fmtp:97 profile-level-id=42e01f;packetization-mode=1\r\n\
a=rtpmap:121 rtx/90000\r\n\
a=fmtp:121 apt=97\r\n";
        let callee_offer = SessionDescription::parse(SdpType::Offer, callee_sdp).unwrap();
        let accepted = MediaNegotiator::accepted_video_capabilities(
            &offered,
            callee_sdp,
            Some(&callee_offer),
        );
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].payload_type, 96);
        assert_eq!(accepted[0].rtx_payload_type, Some(120));

        // When callee accepts both remapped formats (PT 97+RTX 121 and PT 98 without RTX),
        // the caller answer must not duplicate PT 96 and must preserve both caller entries.
        let both_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=video 5000 RTP/AVP 97 121 98\r\n\
a=rtpmap:97 H264/90000\r\n\
a=fmtp:97 profile-level-id=42e01f;packetization-mode=1\r\n\
a=rtpmap:121 rtx/90000\r\n\
a=fmtp:121 apt=97\r\n\
a=rtpmap:98 H264/90000\r\n\
a=fmtp:98 profile-level-id=42e01f;packetization-mode=1\r\n";
        let both_offer = SessionDescription::parse(SdpType::Offer, both_sdp).unwrap();
        let both_accepted = MediaNegotiator::accepted_video_capabilities(
            &offered,
            both_sdp,
            Some(&both_offer),
        );
        assert_eq!(both_accepted.len(), 2);
        assert_eq!(both_accepted[0].payload_type, 96);
        assert_eq!(both_accepted[0].rtx_payload_type, Some(120));
        assert_eq!(both_accepted[1].payload_type, 97);
        assert_eq!(both_accepted[1].rtx_payload_type, None);

        // Reversed answer order (non-RTX PT 98 before RTX PT 97) still maps each uniquely.
        let reversed_sdp = both_sdp.replace("RTP/AVP 97 121 98", "RTP/AVP 98 97 121");
        let reversed_accepted = MediaNegotiator::accepted_video_capabilities(
            &offered,
            &reversed_sdp,
            Some(&both_offer),
        );
        assert_eq!(reversed_accepted.len(), 2);
        assert_eq!(reversed_accepted[0].payload_type, 97);
        assert_eq!(reversed_accepted[0].rtx_payload_type, None);
        assert_eq!(reversed_accepted[1].payload_type, 96);
        assert_eq!(reversed_accepted[1].rtx_payload_type, Some(120));

        // When both caller entries had RTX and BUNDLE remapped (96->97, 97->98),
        // callee keeping RTX only on 98 must attach RTX to caller 97 (not 96).
        let both_rtx_offered = [
            video_cap_with_rtx(96, 120, "H264", fmtp, &["nack", "nack pli", "ccm fir"]),
            video_cap_with_rtx(97, 121, "H264", fmtp, &["nack", "nack pli", "ccm fir"]),
        ];
        let remapped_offer_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=video 5000 RTP/AVP 97 120 98 121\r\n\
a=rtpmap:97 H264/90000\r\n\
a=fmtp:97 profile-level-id=42e01f;packetization-mode=1\r\n\
a=rtpmap:120 rtx/90000\r\n\
a=fmtp:120 apt=97\r\n\
a=rtpmap:98 H264/90000\r\n\
a=fmtp:98 profile-level-id=42e01f;packetization-mode=1\r\n\
a=rtpmap:121 rtx/90000\r\n\
a=fmtp:121 apt=98\r\n";
        let selective_answer_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=video 5000 RTP/AVP 97 98 121\r\n\
a=rtpmap:97 H264/90000\r\n\
a=fmtp:97 profile-level-id=42e01f;packetization-mode=1\r\n\
a=rtpmap:98 H264/90000\r\n\
a=fmtp:98 profile-level-id=42e01f;packetization-mode=1\r\n\
a=rtpmap:121 rtx/90000\r\n\
a=fmtp:121 apt=98\r\n";
        let remapped_offer = SessionDescription::parse(SdpType::Offer, remapped_offer_sdp).unwrap();
        let selective = MediaNegotiator::accepted_video_capabilities(
            &both_rtx_offered,
            selective_answer_sdp,
            Some(&remapped_offer),
        );
        assert_eq!(selective.len(), 2);
        assert_eq!(selective[0].payload_type, 96);
        assert_eq!(selective[0].rtx_payload_type, None);
        assert_eq!(selective[1].payload_type, 97);
        assert_eq!(selective[1].rtx_payload_type, Some(121));

        // Even with a 1-to-1 remapped offer, an incompatible H.264 answer
        // (packetization-mode=0 for offered mode=1) must be rejected.
        let incompatible_answer = selective_answer_sdp
            .replace("packetization-mode=1", "packetization-mode=0");
        assert!(
            MediaNegotiator::accepted_video_capabilities(
                &both_rtx_offered,
                &incompatible_answer,
                Some(&remapped_offer),
            )
            .is_empty()
        );
    }

    #[test]
    fn accepted_h264_formats_require_a_common_profile_and_packetization_mode() {
        let offered = vec![
            video_cap(96, "H264", Some("packetization-mode=1;profile-level-id=42001f"), &[]),
            video_cap(98, "H264", Some("profile-level-id=42001f"), &[]),
            video_cap(100, "H264", Some("packetization-mode=1;profile-level-id=42e01f"), &[]),
        ];
        let answer = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 5000 RTP/AVP 96\r\n\
a=sendrecv\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 profile-level-id=42801F; packetization-mode=0\r\n";
        let accepted = MediaNegotiator::accepted_video_capabilities(&offered, answer, None);
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].payload_type, 98);

        let unsupported = answer.replace("42801F", "64001f");
        assert!(MediaNegotiator::accepted_video_capabilities(&offered, &unsupported, None).is_empty());

        let invalid = answer.replace("42801F", "invalid");
        assert!(MediaNegotiator::accepted_video_capabilities(&offered, &invalid, None).is_empty());

        let constrained = answer.replace("42801F; packetization-mode=0", "4d801f; packetization-mode=1");
        let accepted = MediaNegotiator::accepted_video_capabilities(&offered, &constrained, None);
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].payload_type, 100);
    }

    #[test]
    fn accepted_h264_adopts_peer_answer_fmtp_level_and_sprop() {
        let offered = vec![video_cap(
            102,
            "H264",
            Some("profile-level-id=42e01f;packetization-mode=1;sprop-parameter-sets=CALLER_SPS,CALLER_PPS"),
            &[],
        )];
        let callee_answer = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 5000 RTP/AVP 102\r\n\
a=sendrecv\r\n\
a=rtpmap:102 H264/90000\r\n\
a=fmtp:102 profile-level-id=42e01e;packetization-mode=1;sprop-parameter-sets=CALLEE_SPS,CALLEE_PPS\r\n";
        let accepted = MediaNegotiator::accepted_video_capabilities(&offered, callee_answer, None);
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].payload_type, 102);
        assert_eq!(
            accepted[0].fmtp.as_deref(),
            Some("profile-level-id=42e01e;packetization-mode=1;sprop-parameter-sets=CALLEE_SPS,CALLEE_PPS")
        );

        // Callee omitting fmtp (SIP H.264 default: Baseline 4200xx, mode=0) must clear caller's fmtp.
        let offered_default = vec![video_cap(
            102,
            "H264",
            Some("profile-level-id=42001f;sprop-parameter-sets=CALLER_SPS,CALLER_PPS"),
            &[],
        )];
        let callee_no_fmtp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=video 5000 RTP/AVP 102\r\n\
a=sendrecv\r\n\
a=rtpmap:102 H264/90000\r\n";
        let accepted_default =
            MediaNegotiator::accepted_video_capabilities(&offered_default, callee_no_fmtp, None);
        assert_eq!(accepted_default.len(), 1);
        assert_eq!(accepted_default[0].fmtp, None);

        // Existing-video re-INVITE intersection also adopts peer's negotiated fmtp.
        let peer_video = MediaNegotiator::extract_video_codecs(callee_answer);
        let intersected = MediaNegotiator::intersect_video_capabilities(&offered, &peer_video);
        assert_eq!(intersected.len(), 1);
        assert_eq!(
            intersected[0].fmtp.as_deref(),
            Some("profile-level-id=42e01e;packetization-mode=1;sprop-parameter-sets=CALLEE_SPS,CALLEE_PPS")
        );
    }

    #[test]
    fn rewrite_video_capabilities_keeps_bundle_signaling_consistent() {
        let bundle_only_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=mid:0\r\n\
a=rtcp-mux\r\n\
m=video 0 UDP/TLS/RTP/SAVPF 96\r\n\
a=mid:1\r\n\
a=bundle-only\r\n\
a=rtpmap:96 H264/90000\r\n";
        let caps = [video_cap(96, "H264", Some("profile-level-id=42e01f;packetization-mode=1"), &[])];
        let active = MediaNegotiator::rewrite_video_capabilities(
            SdpType::Answer,
            bundle_only_sdp,
            &caps,
        )
        .unwrap();
        assert!(active.contains("m=video 9 UDP/TLS/RTP/SAVPF 96\r\n"));
        assert!(!active.contains("a=bundle-only"));
        assert!(active.contains("a=group:BUNDLE 0 1\r\n"));

        // An Offer with `m=video 0` + `a=bundle-only` keeps both (RFC 9143 §7.2).
        let offer = MediaNegotiator::rewrite_video_capabilities(
            SdpType::Offer,
            bundle_only_sdp,
            &caps,
        )
        .unwrap();
        assert!(offer.contains("m=video 0 UDP/TLS/RTP/SAVPF 96\r\n"));
        assert!(offer.contains("a=bundle-only\r\n"));

        // Unbundled SIP video must not inherit `a=rtcp-mux` from audio.
        let unbundled_sip = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 5000 RTP/AVP 0\r\n\
a=rtcp-mux\r\n\
m=video 5002 RTP/AVP 96\r\n\
a=rtcp:5003\r\n\
a=rtpmap:96 H264/90000\r\n";
        let unbundled = MediaNegotiator::rewrite_video_capabilities(
            SdpType::Answer,
            unbundled_sip,
            &caps,
        )
        .unwrap();
        let video_part = unbundled.split("m=video ").nth(1).unwrap();
        assert!(!video_part.contains("a=rtcp-mux"));

        let rejected = MediaNegotiator::rewrite_video_capabilities(
            SdpType::Answer,
            bundle_only_sdp,
            &[],
        )
        .unwrap();
        assert!(rejected.contains("m=video 0 UDP/TLS/RTP/SAVPF"));
        assert!(!rejected.contains("a=bundle-only"));
        assert!(rejected.contains("a=group:BUNDLE 0\r\n"));
        assert!(!rejected.contains("a=group:BUNDLE 0 1"));
    }

    #[test]
    fn video_payload_collision_is_remapped_only_for_bundle() {
        let generated_offer = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 4000 RTP/AVP 96\r\n\
a=rtpmap:96 opus/48000/2\r\n\
m=video 4002 RTP/AVP 96\r\n\
a=rtpmap:96 VP8/90000\r\n";
        let source_caps = vec![
            video_cap(96, "H264", None, &[]),
            video_cap(97, "VP8", None, &[]),
        ];

        let offer = MediaNegotiator::rewrite_video_capabilities(
            SdpType::Offer,
            generated_offer,
            &source_caps,
        )
        .expect("video offer rewrite");

        assert!(offer.contains("m=audio 4000 RTP/AVP 96\r\n"));
        assert!(offer.contains("m=video 4002 RTP/AVP 96 97\r\n"));
        assert!(offer.contains("a=rtpmap:96 H264/90000\r\n"));
        assert!(offer.contains("a=rtpmap:97 VP8/90000\r\n"));

        let mut bundle_caps = source_caps;
        MediaNegotiator::remap_bundle_video_payload_types(&mut bundle_caps, [96])
            .expect("BUNDLE video payload remap");
        assert_eq!(bundle_caps[0].payload_type, 97);
        assert_eq!(bundle_caps[1].payload_type, 98);
    }

    /// rustrtc renders freshly added video transceivers as `m=video 0`
    /// without `a=rtcp-mux` even under `RtcpMuxPolicy::Require`, while BUNDLE
    /// groups the m-line together with a muxed audio section. Browsers reject
    /// such an offer's answer (`rtcp-mux must be enabled when BUNDLE is
    /// enabled`) → JsSIP answers 500 and WebRTC video calls never connect.
    /// The rewrite must restore the mux posture the session already has.
    #[test]
    fn bundled_video_mline_is_made_answerable() {
        // The shape rustrtc's create_offer produces for a callee leg: audio
        // active with mux attributes, video port 0 without them, BUNDLE over
        // both mids.
        let generated_offer = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=mid:0\r\n\
a=rtcp-mux\r\n\
a=rtcp-mux-only\r\n\
a=rtpmap:111 opus/48000/2\r\n\
m=video 0 UDP/TLS/RTP/SAVPF 102\r\n\
a=mid:1\r\n\
a=rtcp-fb:102 nack\r\n";
        let caps = vec![video_cap(102, "H264", None, &["nack"])];

        let offer = MediaNegotiator::rewrite_video_capabilities(
            SdpType::Offer,
            generated_offer,
            &caps,
        )
        .expect("video offer rewrite");

        assert!(
            offer.contains("m=video 9 "),
            "port 0 video m-line must be restored for ICE media, got: {offer}"
        );
        let video_section = offer
            .split("m=video ")
            .nth(1)
            .expect("video section present");
        assert!(
            video_section.contains("a=rtcp-mux\r\n"),
            "BUNDLE-grouped video m-line must carry a=rtcp-mux, got: {offer}"
        );
    }

    /// Plain-RTP sessions without any mux posture keep their video m-line
    /// untouched (many SIP peers do not multiplex).
    #[test]
    fn non_mux_video_offer_is_left_untouched() {
        let generated_offer = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 4000 RTP/AVP 96\r\n\
a=rtpmap:96 opus/48000/2\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 VP8/90000\r\n";
        let caps = vec![video_cap(96, "VP8", None, &[])];

        let offer = MediaNegotiator::rewrite_video_capabilities(
            SdpType::Offer,
            generated_offer,
            &caps,
        )
        .expect("video offer rewrite");

        assert!(
            offer.contains("m=video 0 RTP/AVP"),
            "no-mux session must keep the rejected port semantics, got: {offer}"
        );
        assert!(
            !offer.contains("a=rtcp-mux"),
            "must not inject rtcp-mux into a plain-RTP session, got: {offer}"
        );
    }

    /// Caps carrying an rtx association must surface as `a=rtpmap rtx/90000`
    /// + `a=fmtp apt=` on the rewritten m-line, with the rtx PT riding the
    /// m-line formats — browsers key NACK retransmission off this trio.
    #[test]
    fn rewrite_emits_rtx_association() {
        let generated_offer = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
a=mid:0\r\n\
a=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 102\r\n\
a=mid:1\r\n\
a=rtcp-mux\r\n";
        let caps = vec![video_cap_with_rtx(102, 103, "H264", None, &["nack"])];

        let offer = MediaNegotiator::rewrite_video_capabilities(
            SdpType::Offer,
            generated_offer,
            &caps,
        )
        .expect("video offer rewrite");

        assert!(
            offer.contains("m=video 9 UDP/TLS/RTP/SAVPF 102 103\r\n"),
            "rtx PT must ride the m-line formats, got: {offer}"
        );
        assert!(offer.contains("a=rtpmap:103 rtx/90000\r\n"), "{offer}");
        assert!(offer.contains("a=fmtp:103 apt=102\r\n"), "{offer}");
    }

    /// When a remapped primary's old rtx PT would collide with an occupied
    /// slot (audio PT), the rtx association moves to a fresh PT instead of
    /// colliding silently.
    #[test]
    fn remap_moves_rtx_when_primary_moves_into_occupied_rtx() {
        // Primary 96 stays free, but its rtx PT 99 collides with audio PT 99
        // → rtx must be re-seated; the primary itself never moves.
        let mut caps = vec![video_cap_with_rtx(96, 99, "H264", None, &[])];
        MediaNegotiator::remap_bundle_video_payload_types(&mut caps, [99u8])
            .expect("remap");
        assert_eq!(caps[0].payload_type, 96, "primary not colliding stays");
        assert_ne!(
            caps[0].rtx_payload_type,
            Some(99),
            "rtx must move off the occupied audio PT"
        );
        assert_ne!(
            caps[0].rtx_payload_type,
            Some(96),
            "rtx must not collide with its own primary"
        );
    }

    /// A remapped primary carries its rtx association along: the new primary
    /// PT must never be re-seated onto another codec's rtx slot, and the
    /// moved rtx must not collide either.
    #[test]
    fn remap_reserves_rtx_slots_against_primary_remap() {
        // 96 must move (occupied by audio); 97's rtx PT is 96 — after 96
        // moves away, 97 keeps its rtx; nothing may collide.
        let mut caps = vec![
            video_cap_with_rtx(96, 98, "H264", None, &[]),
            video_cap_with_rtx(97, 96, "VP8", None, &[]),
        ];
        MediaNegotiator::remap_bundle_video_payload_types(&mut caps, [96u8])
            .expect("remap");
        let pts: Vec<u8> = caps
            .iter()
            .flat_map(|cap| [Some(cap.payload_type), cap.rtx_payload_type])
            .flatten()
            .collect();
        let unique: std::collections::HashSet<u8> = pts.iter().copied().collect();
        assert_eq!(
            pts.len(),
            unique.len(),
            "primary + rtx PTs must be collision-free, got: {pts:?}"
        );
        assert!(!pts.contains(&96), "occupied audio PT 96 must not be reused");
        // First cap's primary moved off 96; its rtx association stays intact.
        assert_ne!(caps[0].payload_type, 96);
        assert!(caps[0].rtx_payload_type.is_some());
        assert!(caps[1].rtx_payload_type.is_some());
    }

    /// When every dynamic video payload type (96..=127) is already occupied
    /// on the BUNDLE transport, the remap must fail loudly instead of
    /// silently producing a colliding payload type.
    #[test]
    fn remap_bundle_video_payload_types_errors_when_dynamic_range_exhausted() {
        let mut caps = vec![video_cap(96, "H264", None, &[])];
        let err = MediaNegotiator::remap_bundle_video_payload_types(&mut caps, 96..=127)
            .expect_err("exhausted dynamic range must fail");
        assert!(
            err.to_string()
                .contains("no free dynamic video payload type"),
            "unexpected error: {err}"
        );
        // The original PT is untouched when the remap bails out.
        assert_eq!(caps[0].payload_type, 96);
    }

    fn video_sdp() -> &'static str {
        "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=video 4000 RTP/AVP 96 98\r\n\
            a=rtpmap:96 H264/90000\r\n\
            a=fmtp:96 packetization-mode=1;profile-level-id=42e01f\r\n\
            a=rtpmap:98 VP8/90000\r\n"
    }

    #[test]
    fn extract_video_codecs_preserves_h264_and_vp8_names() {
        // The audio-only CodecType parser drops unknown codec names (H264/VP8);
        // the video extractor must keep them verbatim for relay matching.
        let video = MediaNegotiator::extract_video_codecs(video_sdp());
        assert_eq!(video.len(), 2, "both video codecs kept");
        assert_eq!(video[0].name, "H264");
        assert_eq!(video[0].payload_type, 96);
        assert_eq!(video[0].clock_rate, 90000);
        assert_eq!(
            video[0].fmtp.as_deref(),
            Some("packetization-mode=1;profile-level-id=42e01f")
        );
        assert_eq!(video[1].name, "VP8");
        assert_eq!(video[1].payload_type, 98);
    }

    #[test]
    fn linphone_bundle_only_video_answer_preserves_accepted_capabilities() {
        // Local Linphone 5.4.102 SDK response to the offer from issue #303.
        // The video transport is the audio BUNDLE tag, despite its zero port.
        let sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=Talk\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
m=audio 4000 RTP/AVP 111\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=rtcp-mux\r\n\
a=mid:0\r\n\
m=video 0 RTP/AVP 102 96\r\n\
a=rtpmap:102 H264/90000\r\n\
a=fmtp:102 profile-level-id=42801F; packetization-mode=1\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=rtcp-mux\r\n\
a=mid:1\r\n\
a=bundle-only\r\n";
        let video = MediaNegotiator::extract_video_codecs(sdp);
        assert_eq!(video.len(), 2);
        assert_eq!(video[0].name, "H264");
        assert_eq!(video[1].name, "VP8");
        let offered = MediaNegotiator::video_caps_for_config(
            &video, &["H264".to_string(), "VP8".to_string()],
        );
        assert_eq!(MediaNegotiator::accepted_video_capabilities(&offered, sdp, None).len(), 2);

        for rejected in [
            sdp.replace("a=bundle-only\r\n", ""),
            sdp.replace("BUNDLE 0 1", "BUNDLE 0"),
            sdp.replace("BUNDLE 0 1", "BUNDLE 1 0"),
            sdp.replace("a=bundle-only", "a=inactive\r\na=bundle-only"),
        ] {
            assert!(MediaNegotiator::extract_video_codecs(&rejected).is_empty());
        }
    }

    #[test]
    fn extract_video_codecs_handles_audio_only_sdp() {
        let sdp = "v=0\r\nm=audio 4000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n";
        assert!(MediaNegotiator::extract_video_codecs(sdp).is_empty());
    }

    #[test]
    fn extract_video_codecs_ignores_rejected_video_section() {
        let sdp = "v=0\r\n\
m=audio 4000 RTP/AVP 0\r\n\
a=rtpmap:0 PCMU/8000\r\n\
m=video 0 RTP/AVP 96\r\n\
a=inactive\r\n\
a=rtpmap:96 VP8/90000\r\n";
        assert!(MediaNegotiator::extract_video_codecs(sdp).is_empty());
    }

    #[test]
    fn extract_leg_profile_populates_video_list() {
        let sdp = format!(
            "v=0\r\nm=audio 4000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n{}",
            video_sdp()
        );
        let profile = MediaNegotiator::extract_leg_profile(&sdp);
        assert_eq!(profile.video.len(), 2);
        assert_eq!(profile.video[0].name, "H264");
    }

    #[test]
    fn find_common_video_codec_matches_h264_case_insensitive() {
        let a = vec![NegotiatedVideoCodec {
            name: "H264".into(),
            payload_type: 96,
            clock_rate: 90000,
            fmtp: None,
            rtcp_fbs: vec![],
            rtx_payload_type: None,
        }];
        let b = vec![NegotiatedVideoCodec {
            name: "h264".into(),
            payload_type: 102,
            clock_rate: 90000,
            fmtp: None,
            rtcp_fbs: vec![],
            rtx_payload_type: None,
        }];
        let matched = MediaNegotiator::find_common_video_codec(&a, &b);
        assert!(matched.is_some());
        let (ca, cb) = matched.unwrap();
        assert_eq!(ca.name, "H264");
        assert_eq!(ca.payload_type, 96);
        assert_eq!(cb.name, "h264");
        assert_eq!(cb.payload_type, 102);
    }

    #[test]
    fn find_common_video_codec_none_when_disjoint() {
        let a = vec![NegotiatedVideoCodec {
            name: "H264".into(),
            payload_type: 96,
            clock_rate: 90000,
            fmtp: None,
            rtcp_fbs: vec![],
            rtx_payload_type: None,
        }];
        let b = vec![NegotiatedVideoCodec {
            name: "VP8".into(),
            payload_type: 98,
            clock_rate: 90000,
            fmtp: None,
            rtcp_fbs: vec![],
            rtx_payload_type: None,
        }];
        assert!(MediaNegotiator::find_common_video_codec(&a, &b).is_none());
    }

    #[test]
    fn find_common_video_codec_matches_vp8() {
        let a = vec![NegotiatedVideoCodec {
            name: "VP8".into(),
            payload_type: 96,
            clock_rate: 90000,
            fmtp: None,
            rtcp_fbs: vec![],
            rtx_payload_type: None,
        }];
        let b = vec![NegotiatedVideoCodec {
            name: "vp8".into(),
            payload_type: 110,
            clock_rate: 90000,
            fmtp: None,
            rtcp_fbs: vec![],
            rtx_payload_type: None,
        }];

        let matched =
            MediaNegotiator::find_common_video_codec(&a, &b).expect("VP8 must be relay-compatible");
        assert_eq!(matched.0.payload_type, 96);
        assert_eq!(matched.1.payload_type, 110);
    }

    #[test]
    fn video_caps_for_config_preserves_remote_pt_and_fmtp() {
        let from = vec![
            NegotiatedVideoCodec {
                name: "H264".into(),
                payload_type: 102,
                clock_rate: 90000,
                fmtp: Some("packetization-mode=1;profile-level-id=640c1f".into()),
                rtcp_fbs: vec!["nack pli".into()],
                rtx_payload_type: None,
            },
            NegotiatedVideoCodec {
                name: "VP8".into(),
                payload_type: 104,
                clock_rate: 90000,
                fmtp: None,
                rtcp_fbs: vec!["nack".into()],
                rtx_payload_type: None,
            },
            // Not in this test's configured allow-list → dropped.
            NegotiatedVideoCodec {
                name: "H265".into(),
                payload_type: 106,
                clock_rate: 90000,
                fmtp: None,
                rtcp_fbs: vec![],
                rtx_payload_type: None,
            },
        ];
        let allowed = vec!["H264".to_string(), "VP8".to_string()];
        let caps = MediaNegotiator::video_caps_for_config(&from, &allowed);
        assert_eq!(caps.len(), 2, "H264 and VP8 are configured");
        assert_eq!(caps[0].payload_type, 102, "remote H264 PT preserved");
        assert_eq!(
            caps[0].fmtp.as_deref(),
            Some("packetization-mode=1;profile-level-id=640c1f")
        );
        assert_eq!(caps[0].rtcp_fbs, vec!["nack pli"]);
        assert_eq!(caps[1].codec_name, "VP8");
        assert_eq!(caps[1].payload_type, 104, "remote VP8 PT preserved");

        let h265 = vec!["H265".to_string()];
        let caps = MediaNegotiator::video_caps_for_config(&from, &h265);
        assert_eq!(caps.len(), 1, "the media helper follows its allow-list");
        assert_eq!(caps[0].codec_name, "H265");
    }

    #[test]
    fn video_caps_for_config_empty_when_no_remote_video() {
        let allowed = vec!["H264".to_string(), "VP8".to_string()];
        assert!(MediaNegotiator::video_caps_for_config(&[], &allowed).is_empty());
    }

    #[test]
    fn strip_video_from_sdp_forces_video_mline_inactive() {
        let sdp = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 4000 RTP/AVP 0\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            m=video 4001 RTP/AVP 96\r\n\
            a=rtpmap:96 H264/90000\r\n\
            a=sendrecv\r\n";
        let stripped = MediaNegotiator::strip_video_from_sdp(sdp).expect("parses");
        assert!(
            stripped.contains("m=video 0 "),
            "video port must be 0:\n{stripped}"
        );
        assert!(
            stripped.contains("a=inactive"),
            "video must be inactive:\n{stripped}"
        );
        // Audio untouched.
        assert!(stripped.contains("m=audio 4000"));
    }

    #[test]
    fn strip_image_from_sdp_forces_t38_mline_inactive() {
        let offer = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 5000 RTP/AVP 0 101\r\na=rtpmap:0 PCMU/8000\r\nm=image 5002 udptl t38\r\na=T38FaxVersion:0\r\n";
        let stripped = MediaNegotiator::strip_image_from_sdp(offer)
            .expect("image m-line present");
        assert!(stripped.contains("m=audio 5000 RTP/AVP"), "audio untouched");
        let image_port_zero = stripped
            .lines()
            .find(|l| l.starts_with("m=image"))
            .expect("image m-line kept inactive");
        assert!(image_port_zero.contains(" 0 "), "port zeroed: {image_port_zero}");
        assert!(stripped.contains("a=inactive"), "direction inactive");
    }

    #[test]
    fn strip_image_from_sdp_returns_none_when_no_image() {
        let offer = "v=0\r\nm=audio 5000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n";
        assert!(MediaNegotiator::strip_image_from_sdp(offer).is_none());
    }

    #[test]
    fn strip_image_from_sdp_answers_too() {
        let answer = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
c=IN IP4 127.0.0.1\r\n\
t=0 0\r\n\
m=audio 6000 RTP/AVP 0\r\n\
m=image 6002 udptl t38\r\n";
        let stripped = MediaNegotiator::strip_image_from_sdp(answer)
            .expect("image m-line present");
        assert!(stripped
            .lines()
            .find(|l| l.starts_with("m=image"))
            .expect("image line")
            .contains(" 0 "));
    }

    #[test]
    fn strip_video_from_sdp_returns_none_when_no_video() {
        let sdp = "v=0\r\nm=audio 4000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n";
        assert!(MediaNegotiator::strip_video_from_sdp(sdp).is_none());
    }

    #[test]
    fn test_parse_rtp_map() {
        let sdp = "v=0\r\n\
            o=- 1234 1234 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 0 8 101\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:8 PCMA/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";

        let desc = SessionDescription::parse(SdpType::Offer, sdp).unwrap();
        let section = desc
            .media_sections
            .iter()
            .find(|m| m.kind == MediaKind::Audio)
            .unwrap();

        let rtp_map = MediaNegotiator::parse_rtp_map_from_section(section);

        assert_eq!(rtp_map.len(), 3);
        assert!(
            rtp_map
                .iter()
                .any(|(pt, (c, _, _))| *pt == 0 && *c == CodecType::PCMU)
        );
        assert!(
            rtp_map
                .iter()
                .any(|(pt, (c, _, _))| *pt == 8 && *c == CodecType::PCMA)
        );
        assert!(
            rtp_map
                .iter()
                .any(|(pt, (c, _, _))| *pt == 101 && *c == CodecType::TelephoneEvent)
        );
    }

    #[test]
    fn test_extract_codec_params() {
        let sdp = "v=0\r\n\
            o=- 1234 1234 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 0 101\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";

        let codecs = MediaNegotiator::extract_codec_params(sdp);
        let first = &codecs.audio[0];
        let params = first.to_params();

        assert_eq!(first.codec, CodecType::PCMU);
        assert_eq!(params.payload_type, 0);
        assert_eq!(params.clock_rate, 8000);
        assert_eq!(
            codecs
                .dtmf
                .iter()
                .map(|codec| codec.payload_type)
                .collect::<Vec<_>>(),
            vec![101]
        );
    }

    #[test]
    fn test_extract_codec_params_preserves_dtmf_offer_order() {
        let sdp = "v=0\r\n\
            o=- 1234 1234 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 96 110 126\r\n\
            a=rtpmap:96 opus/48000/2\r\n\
            a=rtpmap:110 telephone-event/48000\r\n\
            a=rtpmap:126 telephone-event/8000\r\n";

        let codecs = MediaNegotiator::extract_codec_params(sdp);

        assert_eq!(
            codecs
                .dtmf
                .iter()
                .map(|codec| (codec.payload_type, codec.clock_rate))
                .collect::<Vec<_>>(),
            vec![(110, 48000), (126, 8000)]
        );
    }

    #[test]
    fn test_default_codecs() {
        let rtp_codecs = MediaNegotiator::default_rtp_codecs();
        assert!(rtp_codecs.contains(&CodecType::PCMU));
        assert!(rtp_codecs.contains(&CodecType::PCMA));

        let webrtc_codecs = MediaNegotiator::default_webrtc_codecs();
        assert!(webrtc_codecs.contains(&CodecType::PCMU));
    }

    #[test]
    fn test_parse_static_payload_types() {
        let sdp = "v=0\r\n\
            o=- 1234 1234 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 0 8 101\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";

        let desc = SessionDescription::parse(SdpType::Offer, sdp).unwrap();
        let section = desc
            .media_sections
            .iter()
            .find(|m| m.kind == MediaKind::Audio)
            .unwrap();
        let rtp_map = MediaNegotiator::parse_rtp_map_from_section(section);

        // Should find PCMU (0) and PCMA (8) even without rtpmap
        assert!(
            rtp_map
                .iter()
                .any(|(pt, (codec, _, _))| *pt == 0 && *codec == CodecType::PCMU),
            "Missing PCMU (0)"
        );
        assert!(
            rtp_map
                .iter()
                .any(|(pt, (codec, _, _))| *pt == 8 && *codec == CodecType::PCMA),
            "Missing PCMA (8)"
        );
    }

    #[test]
    fn test_parse_dynamic_payload_type_fallback() {
        // Test handling of common dynamic payload types when rtpmap is missing (e.g. Opus as 96)
        let sdp = "v=0\r\n\
            o=- 1234 1234 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 96\r\n"; // 96 without rtpmap

        let desc = SessionDescription::parse(SdpType::Offer, sdp).unwrap();
        let section = desc
            .media_sections
            .iter()
            .find(|m| m.kind == MediaKind::Audio)
            .unwrap();
        let rtp_map = MediaNegotiator::parse_rtp_map_from_section(section);

        // This expects the permissive behavior we are about to implement
        assert!(
            rtp_map.iter().any(|(pt, (codec, rate, chans))| *pt == 96
                && *codec == CodecType::Opus
                && *rate == 48000
                && *chans == 2),
            "Missing fallback for Opus (96)"
        );
    }

    #[test]
    fn test_parse_dynamic_payload_type_fallback_111() {
        // Test handling of dynamic payload type 111 for Opus fallback
        let sdp = "v=0\r\n\
            o=- 1234 1234 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 111\r\n"; // 111 without rtpmap

        let desc = SessionDescription::parse(SdpType::Offer, sdp).unwrap();
        let section = desc
            .media_sections
            .iter()
            .find(|m| m.kind == MediaKind::Audio)
            .unwrap();
        let rtp_map = MediaNegotiator::parse_rtp_map_from_section(section);

        assert!(
            rtp_map.iter().any(|(pt, (codec, rate, chans))| *pt == 111
                && *codec == CodecType::Opus
                && *rate == 48000
                && *chans == 2),
            "Missing fallback for Opus (111)"
        );
    }

    #[test]
    fn test_extract_codec_params_order_preference() {
        // PCMU(0) is first, G722(9) is later.
        // We should pick PCMU because it's first in the Answer.
        let sdp = "v=0\r\no=- 123456 123456 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 4000 RTP/AVP 0 101 8 9\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:101 telephone-event/8000\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:9 G722/8000\r\n";
        let codecs = MediaNegotiator::extract_codec_params(sdp);
        assert_eq!(
            codecs.audio[0].codec,
            CodecType::PCMU,
            "Should have picked PCMU (the first codec)"
        );
    }

    #[test]
    fn test_g722_clock_rate_preserves_sdp_value() {
        let sdp = "v=0\r\n\
            o=- 1769236545 1769236546 IN IP4 192.168.3.211\r\n\
            s=-\r\n\
            c=IN IP4 192.168.3.211\r\n\
            t=0 0\r\n\
            m=audio 51624 RTP/AVP 0 8 9 18 111\r\n\
            a=mid:0\r\n\
            a=sendrecv\r\n\
            a=rtcp-mux\r\n\
            a=rtpmap:0 PCMU/8000/1\r\n\
            a=rtpmap:8 PCMA/8000/1\r\n\
            a=rtpmap:9 G722/16000/1\r\n\
            a=rtpmap:18 G729/8000/1\r\n\
            a=rtpmap:111 opus/48000/2\r\n";

        let codecs = MediaNegotiator::extract_codec_params(sdp);

        // Find G722 codec
        let g722_info = codecs.audio.iter().find(|c| c.codec == CodecType::G722);
        assert!(g722_info.is_some(), "G722 should be parsed");

        let g722_info = g722_info.unwrap();
        assert_eq!(
            g722_info.clock_rate, 16000,
            "G722 clock rate should now follow the SDP value as offered"
        );
        assert_eq!(g722_info.payload_type, 9);
        assert_eq!(g722_info.channels, 1);

        // Verify other codecs are not affected
        let g729_info = codecs.audio.iter().find(|c| c.codec == CodecType::G729);
        assert!(g729_info.is_some());
        assert_eq!(g729_info.unwrap().clock_rate, 8000);
    }

    // ── Bridge codec list tests ──────────────────────────────────

    /// WebRTC caller offers Opus+PCMU, allow_codecs=[PCMU] →
    /// caller side keeps PCMU only, callee side offers PCMU only (no transcode needed)
    #[test]
    fn test_bridge_codecs_webrtc_caller_rtp_callee_pcmu_only() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 12345 UDP/TLS/RTP/SAVPF 111 0 101\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n";

        let policy = &[CodecType::PCMU, CodecType::TelephoneEvent];
        let caller_side = MediaNegotiator::build_codec_list_from_offer(caller_sdp, policy);
        let callee_side = MediaNegotiator::build_callee_codec_offer_with_allow(caller_sdp, policy);

        // Caller side: Opus offered but filtered out (not in allow_codecs), PCMU kept
        assert!(caller_side.iter().any(|c| c.codec == CodecType::PCMU));
        assert!(
            !caller_side.iter().any(|c| c.codec == CodecType::Opus),
            "Opus not in allow_codecs"
        );
        assert!(
            caller_side
                .iter()
                .any(|c| c.codec == CodecType::TelephoneEvent)
        );

        // Callee side: only PCMU + telephone-event
        assert!(callee_side.iter().any(|c| c.codec == CodecType::PCMU));
        assert!(!callee_side.iter().any(|c| c.codec == CodecType::Opus));
        assert!(
            callee_side
                .iter()
                .any(|c| c.codec == CodecType::TelephoneEvent)
        );
    }

    /// WebRTC caller offers Opus+PCMU, allow_codecs=[Opus,PCMU] →
    /// both sides keep Opus as first codec (no transcode)
    #[test]
    fn test_bridge_codecs_prefer_no_transcode_opus() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 12345 UDP/TLS/RTP/SAVPF 111 0 101\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n";

        let policy = &[CodecType::Opus, CodecType::PCMU, CodecType::TelephoneEvent];
        let caller_side = MediaNegotiator::build_codec_list_from_offer(caller_sdp, policy);
        let callee_side = MediaNegotiator::build_callee_codec_offer_with_allow(caller_sdp, policy);

        // Caller side: Opus first (caller offered it, it's in allow_codecs)
        let caller_audio: Vec<_> = caller_side.iter().filter(|c| !c.is_dtmf()).collect();
        assert_eq!(
            caller_audio[0].codec,
            CodecType::Opus,
            "Opus should be first on caller side"
        );
        assert_eq!(
            caller_audio[1].codec,
            CodecType::PCMU,
            "PCMU should be second"
        );

        // Callee side: Opus first per allow_codecs order
        let callee_audio: Vec<_> = callee_side.iter().filter(|c| !c.is_dtmf()).collect();
        assert_eq!(
            callee_audio[0].codec,
            CodecType::Opus,
            "Opus should be first on callee side"
        );
        assert_eq!(callee_audio[1].codec, CodecType::PCMU);
    }

    /// RTP caller offers G729+PCMU and policy includes both.
    /// Codec policy is independent from the SDP transport envelope.
    #[test]
    fn test_bridge_codecs_keep_policy_codecs() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 18 0 101\r\n\
a=rtpmap:18 G729/8000\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n";

        let policy = &[CodecType::G729, CodecType::PCMU, CodecType::TelephoneEvent];
        let caller_side = MediaNegotiator::build_codec_list_from_offer(caller_sdp, policy);
        let callee_side = MediaNegotiator::build_callee_codec_offer_with_allow(caller_sdp, policy);

        // Caller side: G729 is in policy and was offered.
        assert!(
            caller_side.iter().any(|c| c.codec == CodecType::G729),
            "G729 must remain on caller side"
        );
        assert!(caller_side.iter().any(|c| c.codec == CodecType::PCMU));

        assert!(
            callee_side.iter().any(|c| c.codec == CodecType::G729),
            "G729 must remain on callee side because policy owns the codec list"
        );
        assert!(
            callee_side.iter().any(|c| c.codec == CodecType::PCMU),
            "PCMU must remain on callee side"
        );
    }

    /// allow_codecs=[] means no policy restriction: generated offers can use
    /// the PBX default order, while the caller-facing side stays offer-constrained.
    #[test]
    fn test_bridge_codecs_empty_allow_codecs_fallback() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 0 101\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n";

        let caller_side = MediaNegotiator::build_codec_list_from_offer(caller_sdp, &[]);
        let callee_side = MediaNegotiator::build_callee_codec_offer_with_allow(caller_sdp, &[]);

        let caller_audio: Vec<_> = caller_side.iter().filter(|c| !c.is_dtmf()).collect();
        assert_eq!(caller_audio.len(), 1);
        assert_eq!(caller_audio[0].codec, CodecType::PCMU);

        let callee_audio: Vec<_> = callee_side.iter().filter(|c| !c.is_dtmf()).collect();
        assert!(
            callee_audio
                .iter()
                .any(|codec| codec.codec == CodecType::PCMU),
            "Callee side should include caller-offered PCMU"
        );
        assert!(
            callee_audio
                .iter()
                .any(|codec| codec.codec == CodecType::G722),
            "Empty policy should allow PBX-default extras on generated offers"
        );
    }

    #[test]
    fn test_passthrough_offer_never_generates_missing_policy_codecs() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 0 101\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n";

        let policy = &[CodecType::G729, CodecType::PCMU, CodecType::TelephoneEvent];
        let generated_offer =
            MediaNegotiator::build_callee_codec_offer_with_allow(caller_sdp, policy);
        assert!(
            generated_offer
                .iter()
                .any(|codec| codec.codec == CodecType::G729),
            "Generated offers can add policy codecs for transcoding"
        );

        let passthrough_offer = MediaNegotiator::build_codec_list_from_offer(caller_sdp, policy);
        let passthrough_audio: Vec<_> = passthrough_offer
            .iter()
            .filter(|codec| !codec.is_dtmf())
            .collect();
        assert_eq!(passthrough_audio.len(), 1);
        assert_eq!(passthrough_audio[0].codec, CodecType::PCMU);
        assert!(
            !passthrough_offer
                .iter()
                .any(|codec| codec.codec == CodecType::G729),
            "Pass-through offers must not advertise codecs missing from the caller offer"
        );
        assert!(
            passthrough_offer
                .iter()
                .any(|codec| codec.codec == CodecType::TelephoneEvent)
        );
    }

    /// Caller offers PCMU at PT 0 → both sides preserve caller PT 0.
    #[test]
    fn test_bridge_codecs_preserves_caller_payload_type() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 0 101\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n";

        let policy = &[CodecType::PCMU, CodecType::TelephoneEvent];
        let caller_side = MediaNegotiator::build_codec_list_from_offer(caller_sdp, policy);
        let callee_side = MediaNegotiator::build_callee_codec_offer_with_allow(caller_sdp, policy);

        let caller_pcmu = caller_side
            .iter()
            .find(|c| c.codec == CodecType::PCMU)
            .unwrap();
        assert_eq!(
            caller_pcmu.payload_type, 0,
            "Caller side should preserve caller PT 0"
        );

        let callee_pcmu = callee_side
            .iter()
            .find(|c| c.codec == CodecType::PCMU)
            .unwrap();
        assert_eq!(
            callee_pcmu.payload_type, 0,
            "Callee side should preserve caller PT 0"
        );
    }

    /// Caller-side DTMF payload types come from the caller SDP, but only for
    /// clock rates matching the final caller-side audio codecs.
    /// Callee-side DTMF follows the final callee-side audio clock rates.
    #[test]
    fn test_bridge_codecs_preserves_caller_dtmf_payload_types_and_rates() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 12345 UDP/TLS/RTP/SAVPF 111 101 110\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=rtpmap:101 telephone-event/8000\r\n\
a=rtpmap:110 telephone-event/48000\r\n";

        let policy = &[CodecType::Opus, CodecType::TelephoneEvent];
        let caller_side = MediaNegotiator::build_codec_list_from_offer(caller_sdp, policy);
        let callee_side = MediaNegotiator::build_callee_codec_offer_with_allow(caller_sdp, policy);

        let caller_dtmf: Vec<_> = caller_side
            .iter()
            .filter(|c| c.codec == CodecType::TelephoneEvent)
            .collect();
        assert_eq!(caller_dtmf.len(), 1);
        assert_eq!(caller_dtmf[0].payload_type, 110);
        assert_eq!(caller_dtmf[0].clock_rate, 48000);

        let callee_dtmf: Vec<_> = callee_side
            .iter()
            .filter(|c| c.codec == CodecType::TelephoneEvent)
            .collect();
        // Callee has Opus only (no non-Opus audio), so only TE/48000 is relevant.
        assert_eq!(callee_dtmf.len(), 1);
        assert_eq!(callee_dtmf[0].payload_type, 110);
        assert_eq!(callee_dtmf[0].clock_rate, 48000);
    }

    #[test]
    fn test_callee_offer_generates_dtmf_when_caller_omits_it() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 0\r\n\
a=rtpmap:0 PCMU/8000\r\n";

        let codecs =
            MediaNegotiator::build_callee_codec_offer_with_allow(caller_sdp, &[CodecType::PCMU]);

        let dtmf: Vec<_> = codecs.iter().filter(|c| c.is_dtmf()).collect();
        assert_eq!(dtmf.len(), 1);
        assert_eq!(dtmf[0].payload_type, 101);
        assert_eq!(dtmf[0].clock_rate, 8000);
    }

    #[test]
    fn test_callee_offer_appends_dtmf_in_final_audio_clock_order() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 0\r\n\
a=rtpmap:0 PCMU/8000\r\n";

        let codecs = MediaNegotiator::build_callee_codec_offer_with_allow(
            caller_sdp,
            &[CodecType::PCMU, CodecType::Opus],
        );

        let audio: Vec<_> = codecs.iter().filter(|c| !c.is_dtmf()).collect();
        assert_eq!(audio[0].codec, CodecType::PCMU);
        assert_eq!(audio[1].codec, CodecType::Opus);

        let dtmf: Vec<_> = codecs.iter().filter(|c| c.is_dtmf()).collect();
        assert_eq!(dtmf.len(), 2);
        assert_eq!(dtmf[0].payload_type, 101);
        assert_eq!(dtmf[0].clock_rate, 8000);
        assert_eq!(dtmf[1].payload_type, 102);
        assert_eq!(dtmf[1].clock_rate, 48000);
    }

    #[test]
    fn test_caller_answer_filters_dtmf_by_final_audio_clock_rate() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 12345 UDP/TLS/RTP/SAVPF 111 0 101 110\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n\
a=rtpmap:110 telephone-event/48000\r\n";

        let codecs = MediaNegotiator::build_codec_list_from_offer(caller_sdp, &[CodecType::PCMU]);

        let audio: Vec<_> = codecs.iter().filter(|c| !c.is_dtmf()).collect();
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].codec, CodecType::PCMU);

        let dtmf: Vec<_> = codecs.iter().filter(|c| c.is_dtmf()).collect();
        assert_eq!(dtmf.len(), 1);
        assert_eq!(dtmf[0].payload_type, 101);
        assert_eq!(dtmf[0].clock_rate, 8000);
    }

    #[test]
    fn test_caller_answer_does_not_generate_missing_dtmf() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 0\r\n\
a=rtpmap:0 PCMU/8000\r\n";

        let codecs = MediaNegotiator::build_codec_list_from_offer(caller_sdp, &[CodecType::PCMU]);

        assert!(!codecs.iter().any(|c| c.is_dtmf()));
    }

    #[test]
    fn test_caller_answer_prefers_peer_answered_codec() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 9 0 8 101\r\n\
a=rtpmap:9 G722/8000\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:8 PCMA/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n";
        let codecs = MediaNegotiator::build_codec_list_from_offer(caller_sdp, &[CodecType::PCMA]);

        let audio: Vec<_> = codecs.iter().filter(|codec| !codec.is_dtmf()).collect();
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].codec, CodecType::PCMA);
        assert_eq!(audio[0].payload_type, 8);
    }

    #[test]
    fn test_offer_constrained_list_is_subset_in_offer_order() {
        let caller_sdp = "v=0\r\n\
        o=- 1 1 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        t=0 0\r\n\
        m=audio 10000 RTP/AVP 9 0 8 101\r\n\
        a=rtpmap:9 G722/8000\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:8 PCMA/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n";

        let codecs = MediaNegotiator::build_codec_list_from_offer(
            caller_sdp,
            &[CodecType::PCMA, CodecType::G729, CodecType::PCMU],
        );

        let audio: Vec<_> = codecs.iter().filter(|codec| !codec.is_dtmf()).collect();
        assert_eq!(audio.len(), 2);
        // Policy is a filter; the answer keeps the caller's offer order.
        assert_eq!(audio[0].codec, CodecType::PCMU);
        assert_eq!(audio[0].payload_type, 0);
        assert_eq!(audio[1].codec, CodecType::PCMA);
        assert_eq!(audio[1].payload_type, 8);
        assert!(!codecs.iter().any(|codec| codec.codec == CodecType::G729));
    }

    #[test]
    fn test_caller_answer_falls_back_to_offered_codec_for_transcoding() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 9 101\r\n\
a=rtpmap:9 G722/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n";
        let codecs = MediaNegotiator::build_codec_list_from_offer(
            caller_sdp,
            &[CodecType::PCMA, CodecType::PCMU],
        );

        let audio: Vec<_> = codecs.iter().filter(|codec| !codec.is_dtmf()).collect();
        assert_eq!(audio.len(), 1);
        assert_eq!(audio[0].codec, CodecType::G722);
        assert_eq!(audio[0].payload_type, 9);
    }

    /// Regression: caller offers PCMA first (`8 0`), allow list is `[PCMU, PCMA]`.
    /// The answer must follow the CALLER's preference (PCMA first), not the
    /// policy order — otherwise the caller keeps sending PCMA while the bridge
    /// ingress profile (derived from the answer's first codec) expects PCMU and
    /// the ForwardingTrack PT filter drops every caller packet (one-way audio).
    #[test]
    fn test_offer_constrained_list_follows_caller_order_without_peer_answer() {
        let caller_sdp = "v=0\r\n\
        o=- 1 1 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        t=0 0\r\n\
        m=audio 10000 RTP/AVP 8 0 101\r\n\
        a=rtpmap:8 PCMA/8000\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n";

        let codecs = MediaNegotiator::build_codec_list_from_offer(
            caller_sdp,
            &[CodecType::PCMU, CodecType::PCMA],
        );

        let audio: Vec<_> = codecs.iter().filter(|codec| !codec.is_dtmf()).collect();
        assert_eq!(audio.len(), 2);
        assert_eq!(audio[0].codec, CodecType::PCMA);
        assert_eq!(audio[0].payload_type, 8);
        assert_eq!(audio[1].codec, CodecType::PCMU);
        assert_eq!(audio[1].payload_type, 0);
    }

    /// Callee-side counterpart of the PCMA-first caller regression: the
    /// generated offer to the callee must also put the caller's preferred codec
    /// (PCMA) first so the callee is most likely to pick it, keeping the caller
    /// leg and callee leg aligned (no transcoding).
    #[test]
    fn test_callee_offer_follows_caller_order_with_pcma_first() {
        let caller_sdp = "v=0\r\n\
        o=- 1 1 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        t=0 0\r\n\
        m=audio 10000 RTP/AVP 8 0 101\r\n\
        a=rtpmap:8 PCMA/8000\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n";

        let codecs = MediaNegotiator::build_callee_codec_offer_with_allow(
            caller_sdp,
            &[CodecType::PCMU, CodecType::PCMA, CodecType::TelephoneEvent],
        );

        let audio: Vec<_> = codecs.iter().filter(|codec| !codec.is_dtmf()).collect();
        assert_eq!(audio.len(), 2);
        assert_eq!(audio[0].codec, CodecType::PCMA);
        assert_eq!(audio[0].payload_type, 8);
        assert_eq!(audio[1].codec, CodecType::PCMU);
        assert_eq!(audio[1].payload_type, 0);
        assert!(codecs.iter().any(|c| c.codec == CodecType::TelephoneEvent));
    }

    /// Reverse direction: RTP caller → WebRTC callee.
    /// The caller-facing capability list follows the caller's offer order for
    /// caller-offered codecs, and the callee offer appends policy codecs the
    /// caller did not offer.
    #[test]
    fn test_bridge_codecs_rtp_caller_webrtc_callee() {
        let caller_sdp = "v=0\r\n\
        o=- 1 1 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        t=0 0\r\n\
        m=audio 10000 RTP/AVP 8 0 101\r\n\
        a=rtpmap:8 PCMA/8000\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\n";

        let policy = &[
            CodecType::Opus,
            CodecType::PCMU,
            CodecType::PCMA,
            CodecType::TelephoneEvent,
        ];
        let caller_side = MediaNegotiator::build_codec_list_from_offer(caller_sdp, policy);
        let callee_side = MediaNegotiator::build_callee_codec_offer_with_allow(caller_sdp, policy);

        let caller_audio: Vec<_> = caller_side.iter().filter(|c| !c.is_dtmf()).collect();
        assert_eq!(
            caller_audio[0].codec,
            CodecType::PCMA,
            "Caller side follows caller offer order for common codecs"
        );
        assert_eq!(caller_audio[1].codec, CodecType::PCMU);
        assert_eq!(caller_audio.len(), 2);
        assert!(!caller_side.iter().any(|c| c.codec == CodecType::Opus));

        let callee_audio: Vec<_> = callee_side.iter().filter(|c| !c.is_dtmf()).collect();
        assert_eq!(callee_audio[0].codec, CodecType::PCMA);
        assert_eq!(callee_audio[1].codec, CodecType::PCMU);
        assert_eq!(callee_audio[2].codec, CodecType::Opus);
        assert_eq!(callee_audio.len(), 3);
    }

    /// to_audio_capability converts all known codecs
    #[test]
    fn test_codec_info_to_audio_capability() {
        let codecs = vec![
            CodecInfo {
                payload_type: 0,
                codec: CodecType::PCMU,
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
            },
            CodecInfo {
                payload_type: 8,
                codec: CodecType::PCMA,
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
            },
            CodecInfo {
                payload_type: 9,
                codec: CodecType::G722,
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
            },
            CodecInfo {
                payload_type: 18,
                codec: CodecType::G729,
                clock_rate: 8000,
                channels: 1,
                fmtp: None,
            },
            CodecInfo {
                payload_type: 101,
                codec: CodecType::TelephoneEvent,
                clock_rate: 8000,
                channels: 1,
                fmtp: Some("0-16".to_string()),
            },
        ];
        for ci in &codecs {
            assert!(
                ci.to_audio_capability().is_some(),
                "{:?} should convert to AudioCapability",
                ci.codec
            );
        }
    }

    #[test]
    fn test_codec_info_to_audio_capability_preserves_fmtp() {
        let with_fmtp = CodecInfo {
            payload_type: 96,
            codec: CodecType::Opus,
            clock_rate: 48000,
            channels: 2,
            fmtp: Some("useinbandfec=1".to_string()),
        };
        let without_fmtp = CodecInfo {
            fmtp: None,
            ..with_fmtp.clone()
        };

        assert_eq!(
            with_fmtp.to_audio_capability().unwrap().fmtp.as_deref(),
            Some("useinbandfec=1")
        );
        assert_eq!(without_fmtp.to_audio_capability().unwrap().fmtp, None);
    }

    /// PSTN caller offers AMR/EVS codecs at dynamic PTs 96/111.
    /// These PTs already have rtpmap entries with unrecognized codec names.
    /// The codec parser must NOT fall back to mapping PT 96/111 to Opus,
    /// because the PTs were already assigned by the caller.
    #[test]
    fn test_bridge_codecs_ignores_unrecognized_rtpmap_entries() {
        let caller_sdp = "v=0\r\n\
o=- 1777370486 1777370486 IN IP4 198.51.100.74\r\n\
s=-\r\n\
c=IN IP4 198.51.100.74\r\n\
t=0 0\r\n\
m=audio 16844 RTP/AVP 98 96 111 106 18 8 0 100\r\n\
a=rtpmap:98 AMR-WB/16000/1\r\n\
a=rtpmap:96 AMR/8000/1\r\n\
a=rtpmap:111 EVS/16000\r\n\
a=rtpmap:106 EVS/16000\r\n\
a=rtpmap:18 G729/8000\r\n\
a=rtpmap:8 PCMA/8000\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:100 telephone-event/8000\r\n";

        let caller_side = MediaNegotiator::build_codec_list_from_offer(caller_sdp, &[]);

        assert!(
            !caller_side.iter().any(|c| c.payload_type == 96),
            "PT 96 must NOT appear (it was AMR, not Opus)"
        );
        assert!(
            !caller_side.iter().any(|c| c.payload_type == 111),
            "PT 111 must NOT appear (it was EVS, not Opus)"
        );
        assert!(
            !caller_side.iter().any(|c| c.payload_type == 98),
            "PT 98 must NOT appear (it was AMR-WB)"
        );
        assert!(
            !caller_side.iter().any(|c| c.payload_type == 106),
            "PT 106 must NOT appear (it was EVS)"
        );

        // Recognized codecs must appear with correct caller PTs
        let has_g729 = caller_side
            .iter()
            .any(|c| c.codec == CodecType::G729 && c.payload_type == 18);
        assert!(has_g729, "G729 at PT 18 must appear in caller_side");
        let has_pcma = caller_side
            .iter()
            .any(|c| c.codec == CodecType::PCMA && c.payload_type == 8);
        assert!(has_pcma, "PCMA at PT 8 must appear in caller_side");
        let has_pcmu = caller_side
            .iter()
            .any(|c| c.codec == CodecType::PCMU && c.payload_type == 0);
        assert!(has_pcmu, "PCMU at PT 0 must appear in caller_side");

        // Verify no Opus codecs are created from PT 96/111
        assert!(
            !caller_side.iter().any(|c| c.codec == CodecType::Opus),
            "Opus must NOT appear in caller_side (PSTN didn't offer Opus)"
        );
    }

    #[test]
    fn test_performance_strategy_keeps_only_caller_codecs() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 0 8 101\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:8 PCMA/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n";

        let callee_side = MediaNegotiator::build_callee_codec_offer_with_allow(
            caller_sdp,
            &[CodecType::PCMU, CodecType::PCMA, CodecType::TelephoneEvent],
        );

        let callee_audio: Vec<_> = callee_side.iter().filter(|c| !c.is_dtmf()).collect();
        assert_eq!(
            callee_audio.len(),
            2,
            "only caller's offered codecs (no extras added)"
        );
        assert_eq!(
            callee_audio[0].codec,
            CodecType::PCMU,
            "PCMU first by policy order"
        );
        assert_eq!(
            callee_audio[1].codec,
            CodecType::PCMA,
            "PCMA second by policy order"
        );
        // G722/G729 should NOT appear (not offered by caller)
        assert!(!callee_audio.iter().any(|c| c.codec == CodecType::G722));
        assert!(!callee_audio.iter().any(|c| c.codec == CodecType::G729));
    }

    #[test]
    fn test_quality_strategy_appends_and_orders() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 0 8 101\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:8 PCMA/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n";

        let callee_side = MediaNegotiator::build_callee_codec_offer_with_allow(
            caller_sdp,
            &[
                CodecType::PCMU,
                CodecType::PCMA,
                CodecType::G722,
                CodecType::TelephoneEvent,
            ],
        );

        let callee_audio: Vec<_> = callee_side.iter().filter(|c| !c.is_dtmf()).collect();
        // Caller offered PCMU, PCMA; G722 appended as extra from allow_codecs
        // Common codecs follow policy order; extras are appended in that same policy order.
        assert_eq!(callee_audio.len(), 3, "caller codecs + appended G722");
        assert_eq!(
            callee_audio[0].codec,
            CodecType::PCMU,
            "PCMU first by policy order"
        );
        assert_eq!(
            callee_audio[1].codec,
            CodecType::PCMA,
            "PCMA second by policy order"
        );
        assert_eq!(
            callee_audio[2].codec,
            CodecType::G722,
            "G722 third (extra from allow_codecs)"
        );
    }

    /// The allow list is a filter, not an order: when the caller offers
    /// G722(9), PCMU(0), PCMA(8) and allow_codecs = `[pcma, pcmu]`, the
    /// outgoing offer must keep the caller's order for surviving codecs
    /// (PCMU then PCMA), so the caller leg stays consistent with what the
    /// caller actually transmits.
    #[test]
    fn test_policy_order_with_pcma_first_in_allow() {
        let caller_sdp = "v=0\r\n\
        o=- 1 1 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        t=0 0\r\n\
        m=audio 10000 RTP/AVP 9 0 8\r\n\
        a=rtpmap:9 G722/8000\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        a=rtpmap:8 PCMA/8000\r\n";

        let callee_offer = MediaNegotiator::build_callee_codec_offer_with_allow(
            caller_sdp,
            &[CodecType::PCMA, CodecType::PCMU],
        );

        let callee_audio: Vec<_> = callee_offer.iter().filter(|c| !c.is_dtmf()).collect();
        assert_eq!(callee_audio.len(), 2, "G722 must be filtered out");
        assert_eq!(
            callee_audio[0].codec,
            CodecType::PCMU,
            "PCMU must be first (caller offer order)"
        );
        assert_eq!(callee_audio[0].payload_type, 0, "PCMU PT must be 0");
        assert_eq!(
            callee_audio[1].codec,
            CodecType::PCMA,
            "PCMA must be second (caller offer order)"
        );
        assert_eq!(callee_audio[1].payload_type, 8, "PCMA PT must be 8");
    }

    /// Regression: wholesale trunk configured as `codecs = ["g729"]` produces
    /// `allow_codecs = [G729]` which does NOT include TelephoneEvent.
    /// `build_callee_codec_offer_with_allow` must still include telephone-event
    /// in the offer to the trunk if the caller offered it.
    #[test]
    fn test_callee_offer_includes_dtmf_when_allow_codecs_is_audio_only() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 0 101\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n\
a=fmtp:101 0-15\r\n";

        // allow_codecs contains only G729 — no TelephoneEvent entry.
        let codecs =
            MediaNegotiator::build_callee_codec_offer_with_allow(caller_sdp, &[CodecType::G729]);

        let dtmf: Vec<_> = codecs
            .iter()
            .filter(|c| c.codec == CodecType::TelephoneEvent)
            .collect();
        assert!(
            !dtmf.is_empty(),
            "telephone-event must be included in callee offer even when allow_codecs=[G729]"
        );
        assert_eq!(
            dtmf[0].payload_type, 101,
            "telephone-event must preserve caller's PT"
        );
        assert_eq!(dtmf[0].fmtp.as_deref(), Some("0-15"));
    }

    /// Symmetric regression: final caller answer selection must
    /// include telephone-event in the answer back to the caller even when
    /// `allow_codecs` contains only audio codecs (e.g. the PCMU-only wholesale case).
    #[test]
    fn test_caller_answer_includes_dtmf_when_allow_codecs_is_audio_only() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 0 9 101\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:9 G729/8000\r\n\
a=rtpmap:101 telephone-event/8000\r\n\
a=fmtp:101 0-15\r\n";

        // allow_codecs=[PCMU] — caller offered PCMU, G729, and telephone-event.
        // Audio: PCMU passes, G729 filtered out.
        // DTMF: must always pass through regardless of allow_codecs.
        let codecs = MediaNegotiator::build_codec_list_from_offer(caller_sdp, &[CodecType::PCMU]);

        let audio: Vec<_> = codecs.iter().filter(|c| !c.is_dtmf()).collect();
        let dtmf: Vec<_> = codecs
            .iter()
            .filter(|c| c.codec == CodecType::TelephoneEvent)
            .collect();

        assert_eq!(audio.len(), 1, "only PCMU survives audio filtering");
        assert_eq!(audio[0].codec, CodecType::PCMU);
        assert!(
            !dtmf.is_empty(),
            "telephone-event must be included in caller answer even when allow_codecs=[PCMU]"
        );
        assert_eq!(
            dtmf[0].payload_type, 101,
            "telephone-event must preserve caller's PT"
        );
        assert_eq!(dtmf[0].fmtp.as_deref(), Some("0-15"));
    }

    #[test]
    fn test_rewrite_sdp_codec_list_filters_and_preserves_connection() {
        // Simulates bypass mode: caller offers G722, PCMU, PCMA; allow_codecs=[PCMA, PCMU]
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 192.0.2.10\r\n\
s=-\r\n\
c=IN IP4 192.0.2.10\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 9 0 8\r\n\
a=rtpmap:9 G722/8000\r\n\
a=rtpmap:0 PCMU/8000\r\n\
a=rtpmap:8 PCMA/8000\r\n";

        let new_codecs = MediaNegotiator::build_callee_codec_offer_with_allow(
            caller_sdp,
            &[CodecType::PCMA, CodecType::PCMU],
        );

        let rewritten = MediaNegotiator::rewrite_sdp_codec_list(caller_sdp, &new_codecs)
            .expect("rewrite must succeed");

        // Connection info preserved
        assert!(
            rewritten.contains("c=IN IP4 192.0.2.10"),
            "connection address must be preserved"
        );
        assert!(
            rewritten.contains("m=audio 10000"),
            "port must be preserved"
        );

        // G722 (payload 9) must be gone
        assert!(
            !rewritten.contains("a=rtpmap:9"),
            "G722 rtpmap must be removed"
        );

        // PCMA (8) and PCMU (0) survive; the m-line keeps the caller's offer
        // order (PCMU before PCMA) since G722(9) was filtered out.
        let m_line_pos = rewritten.find("m=audio").unwrap();
        let m_line_end = rewritten[m_line_pos..].find("\r\n").unwrap() + m_line_pos;
        let m_line = &rewritten[m_line_pos..m_line_end];
        let pos_0 = m_line
            .find(" 0 ")
            .or_else(|| m_line.strip_suffix(" 0").map(|_| m_line.len() - 2));
        let pos_8 = m_line
            .find(" 8 ")
            .or_else(|| m_line.strip_suffix(" 8").map(|_| m_line.len() - 2));
        assert!(
            pos_0 < pos_8,
            "PCMU (PT 0) must appear before PCMA (PT 8) in m= line (caller offer order): {}",
            m_line
        );
    }

    #[test]
    fn test_rewrite_sdp_codec_list_preserves_offered_audio_fmtp() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 192.0.2.10\r\n\
s=-\r\n\
c=IN IP4 192.0.2.10\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 96 18 101\r\n\
a=rtpmap:96 opus/48000/2\r\n\
a=fmtp:96 useinbandfec=1\r\n\
a=fmtp:18 annexb=no\r\n\
a=rtpmap:101 telephone-event/8000\r\n\
a=fmtp:101 0-15\r\n";

        let selected = MediaNegotiator::build_codec_list_from_offer(
            caller_sdp,
            &[CodecType::Opus, CodecType::G729],
        );
        let rewritten = MediaNegotiator::rewrite_sdp_codec_list(caller_sdp, &selected)
            .expect("rewrite must succeed");

        assert!(rewritten.contains("a=fmtp:96 useinbandfec=1\r\n"));
        assert!(rewritten.contains("a=fmtp:18 annexb=no\r\n"));
        assert!(rewritten.contains("a=fmtp:101 0-15\r\n"));
        assert!(!rewritten.contains("stereo=1"));
        assert!(!rewritten.contains("a=fmtp:101 0-16\r\n"));
    }

    #[test]
    fn test_rewrite_sdp_codec_list_does_not_invent_fmtp_for_offered_codec() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 192.0.2.10\r\n\
s=-\r\n\
c=IN IP4 192.0.2.10\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 96\r\n\
a=rtpmap:96 opus/48000/2\r\n";

        let selected = MediaNegotiator::build_codec_list_from_offer(caller_sdp, &[CodecType::Opus]);
        let rewritten = MediaNegotiator::rewrite_sdp_codec_list(caller_sdp, &selected)
            .expect("rewrite must succeed");

        assert!(rewritten.contains("a=rtpmap:96 opus/48000/2\r\n"));
        assert!(!rewritten.contains("a=fmtp:96 "));
    }

    #[test]
    fn test_rewrite_sdp_codec_list_uses_dtmf_clock_rate() {
        let caller_sdp = "v=0\r\n\
o=- 1 1 IN IP4 192.0.2.10\r\n\
s=-\r\n\
c=IN IP4 192.0.2.10\r\n\
t=0 0\r\n\
m=audio 10000 RTP/AVP 0\r\n\
a=rtpmap:0 PCMU/8000\r\n";

        let new_codecs = MediaNegotiator::build_callee_codec_offer_with_allow(
            caller_sdp,
            &[CodecType::PCMU, CodecType::Opus],
        );

        let rewritten = MediaNegotiator::rewrite_sdp_codec_list(caller_sdp, &new_codecs)
            .expect("rewrite must succeed");

        assert!(rewritten.contains("a=rtpmap:101 telephone-event/8000"));
        assert!(rewritten.contains("a=rtpmap:102 telephone-event/48000"));
        assert!(
            rewritten.contains("a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1\r\n")
        );
        assert!(rewritten.contains("a=fmtp:101 0-16\r\n"));
        assert!(rewritten.contains("a=fmtp:102 0-16\r\n"));
    }

    /// A WebRTC answer can negotiate TWO telephone-event payload types — e.g.
    /// `110 telephone-event/48000` alongside `126 telephone-event/8000`.
    /// Browsers send DTMF on the 8 kHz PT (126); rustpbx must keep BOTH so the
    /// leg's ingress tap can detect DTMF regardless of which PT the peer uses.
    #[test]
    fn test_extract_leg_profile_webrtc_keeps_all_telephone_event_pts() {
        let sdp = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            c=IN IP4 0.0.0.0\r\n\
            t=0 0\r\n\
            m=audio 9 UDP/TLS/RTP/SAVPF 111 9 0 8 110 126\r\n\
            a=rtpmap:111 opus/48000/2\r\n\
            a=rtpmap:9 G722/8000\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:8 PCMA/8000\r\n\
            a=rtpmap:110 telephone-event/48000\r\n\
            a=rtpmap:126 telephone-event/8000\r\n";

        let profile = MediaNegotiator::extract_leg_profile(sdp);
        let pts = profile.dtmf_pts();
        assert!(
            pts.contains(&110),
            "must keep 48 kHz telephone-event PT 110, got {:?}",
            pts
        );
        assert!(
            pts.contains(&126),
            "must keep 8 kHz telephone-event PT 126 (browser DTMF PT), got {:?}",
            pts
        );
    }

    #[test]
    fn test_extract_leg_profile_g722() {
        let sdp = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            c=IN IP4 127.0.0.1\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 9 101\r\n\
            a=rtpmap:9 G722/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";

        let profile = MediaNegotiator::extract_leg_profile(sdp);
        assert!(profile.audio.is_some());
        let audio = profile.audio.unwrap();
        assert_eq!(audio.codec, CodecType::G722);
        assert_eq!(audio.payload_type, 9);
        assert!(profile.dtmf.is_some());
    }

    #[test]
    fn test_extract_leg_profile_g729() {
        let sdp = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            c=IN IP4 127.0.0.1\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 18 0 101\r\n\
            a=rtpmap:18 G729/8000\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";

        let profile = MediaNegotiator::extract_leg_profile(sdp);
        assert!(profile.audio.is_some());
        let audio = profile.audio.unwrap();
        assert_eq!(
            audio.codec,
            CodecType::G729,
            "First audio codec in answer = G729"
        );
        assert_eq!(audio.payload_type, 18);
    }

    #[test]
    fn test_build_callee_offer_g722_preserves_caller_pt() {
        let caller_sdp = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 9 0 101\r\n\
            a=rtpmap:9 G722/8000\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";

        let codecs = MediaNegotiator::build_callee_codec_offer_with_allow(
            caller_sdp,
            &[CodecType::G722, CodecType::PCMU, CodecType::TelephoneEvent],
        );
        let g722 = codecs.iter().find(|c| c.codec == CodecType::G722).unwrap();
        assert_eq!(g722.payload_type, 9, "G722 PT must preserve caller's PT 9");
    }

    #[test]
    fn test_build_callee_offer_g729_preserves_caller_pt() {
        let caller_sdp = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 18 0 101\r\n\
            a=rtpmap:18 G729/8000\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";

        let codecs = MediaNegotiator::build_callee_codec_offer_with_allow(
            caller_sdp,
            &[CodecType::G729, CodecType::PCMU, CodecType::TelephoneEvent],
        );
        let g729 = codecs.iter().find(|c| c.codec == CodecType::G729).unwrap();
        assert_eq!(
            g729.payload_type, 18,
            "G729 PT must preserve caller's PT 18"
        );
    }

    #[test]
    fn test_webrtc_offer_filter_keeps_g729_when_allowed() {
        let caller_sdp = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 18 0 101\r\n\
            a=rtpmap:18 G729/8000\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";

        let codecs = MediaNegotiator::build_callee_codec_offer_with_allow(
            caller_sdp,
            &[CodecType::G729, CodecType::PCMU, CodecType::TelephoneEvent],
        );
        let codecs = MediaNegotiator::filter_webrtc_offer_codecs(caller_sdp, codecs);
        let audio: Vec<_> = codecs.iter().filter(|c| !c.is_dtmf()).collect();
        assert_eq!(
            audio[0].codec,
            CodecType::G729,
            "G729 must lead when the policy allows it and the caller offered it first"
        );
        assert!(
            codecs.iter().any(|c| c.codec == CodecType::G729),
            "G729 must survive the WebRTC offer filter when the policy allows it"
        );
        assert!(
            codecs.iter().any(|c| c.is_dtmf() && c.clock_rate == 8000),
            "telephone-event/8000 must be retained alongside G729"
        );
    }

    #[test]
    fn test_webrtc_offer_filter_keeps_g729_only_policy() {
        let caller_sdp = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 18 101\r\n\
            a=rtpmap:18 G729/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";

        let codecs = MediaNegotiator::build_callee_codec_offer_with_allow(
            caller_sdp,
            &[CodecType::G729, CodecType::TelephoneEvent],
        );
        let codecs = MediaNegotiator::filter_webrtc_offer_codecs(caller_sdp, codecs);
        let audio: Vec<_> = codecs.iter().filter(|c| !c.is_dtmf()).collect();
        assert_eq!(audio.len(), 1, "a G729-only policy yields exactly one audio codec");
        assert_eq!(audio[0].codec, CodecType::G729);
        assert_eq!(audio[0].payload_type, 18, "the caller's G729 PT must be preserved");
    }

    #[test]
    fn test_build_callee_offer_g722_with_16k_rtpmap() {
        let caller_sdp = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 9 0\r\n\
            a=rtpmap:9 G722/16000\r\n\
            a=rtpmap:0 PCMU/8000\r\n";

        let codecs = MediaNegotiator::build_callee_codec_offer_with_allow(caller_sdp, &[]);
        let g722 = codecs.iter().find(|c| c.codec == CodecType::G722);
        assert!(g722.is_some(), "G722 should be in callee offer");
        let g722 = g722.unwrap();
        assert_eq!(g722.payload_type, 9);
    }

    #[test]
    fn test_build_caller_answer_filters_g729_when_not_allowed() {
        let caller_sdp = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 18 0 9 101\r\n\
            a=rtpmap:18 G729/8000\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:9 G722/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";

        let codecs = MediaNegotiator::build_codec_list_from_offer(
            caller_sdp,
            &[CodecType::PCMU, CodecType::TelephoneEvent],
        );
        let audio: Vec<_> = codecs.iter().filter(|c| !c.is_dtmf()).collect();
        assert_eq!(audio.len(), 1, "Only PCMU should survive");
        assert_eq!(audio[0].codec, CodecType::PCMU);
        assert!(!codecs.iter().any(|c| c.codec == CodecType::G729));
        assert!(!codecs.iter().any(|c| c.codec == CodecType::G722));
    }

    #[test]
    fn test_g729_annexb_enabled_and_can_relay_to() {
        assert!(g729_annexb_enabled(None));
        assert!(g729_annexb_enabled(Some("annexb=yes")));
        assert!(!g729_annexb_enabled(Some("annexb=no")));
        assert!(!g729_annexb_enabled(Some("foo=1; AnnexB = No")));

        let g729 = |fmtp: Option<&str>| NegotiatedCodec {
            codec: CodecType::G729,
            payload_type: 18,
            clock_rate: 8000,
            channels: 1,
            fmtp: fmtp.map(str::to_string),
        };
        assert!(g729(None).can_relay_to(&g729(Some("annexb=yes"))));
        assert!(g729(Some("annexb=no")).can_relay_to(&g729(Some("AnnexB=No"))));
        assert!(!g729(None).can_relay_to(&g729(Some("annexb=no"))));
        assert!(!g729(Some("annexb=yes")).can_relay_to(&g729(Some("annexb=no"))));

        // Opus `usedtx=1` is a directional receiver preference (RFC 7587):
        // every Opus decoder must decode DTX, so mismatched `usedtx` still relays.
        let opus_dtx = NegotiatedCodec {
            codec: CodecType::Opus,
            payload_type: 111,
            clock_rate: 48000,
            channels: 2,
            fmtp: Some("useinbandfec=1;usedtx=1".to_string()),
        };
        let opus_plain = NegotiatedCodec {
            codec: CodecType::Opus,
            payload_type: 96,
            clock_rate: 48000,
            channels: 2,
            fmtp: None,
        };
        assert!(opus_dtx.can_relay_to(&opus_plain));
    }

    #[test]
    fn test_extract_leg_profile_and_to_codec_info_preserve_fmtp() {
        let sdp = "v=0\r\n\
            o=- 1 1 IN IP4 127.0.0.1\r\n\
            s=-\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 18 101\r\n\
            a=rtpmap:18 G729/8000\r\n\
            a=fmtp:18 annexb=no\r\n\
            a=rtpmap:101 telephone-event/8000\r\n\
            a=fmtp:101 0-15\r\n";
        let profile = MediaNegotiator::extract_leg_profile(sdp);
        let audio = profile.audio.expect("G729 audio");
        let dtmf = profile.dtmf.expect("DTMF");
        assert_eq!(audio.fmtp.as_deref(), Some("annexb=no"));
        assert_eq!(dtmf.fmtp.as_deref(), Some("0-15"));
        assert_eq!(audio.to_codec_info().fmtp.as_deref(), Some("annexb=no"));
        assert_eq!(dtmf.to_codec_info().fmtp.as_deref(), Some("0-15"));
    }

    const REINVITE_CODEC_OFFER: &str = "v=0\r\n\
        o=- 1 2 IN IP4 192.0.2.10\r\n\
        s=-\r\n\
        c=IN IP4 192.0.2.10\r\n\
        t=0 0\r\n\
        m=audio 33684 RTP/AVP 96 97 98 0 8 18 101 99 100\r\n\
        a=rtpmap:96 opus/48000/2\r\n\
        a=rtpmap:97 speex/16000\r\n\
        a=rtpmap:98 speex/8000\r\n\
        a=rtpmap:101 telephone-event/48000\r\n\
        a=rtpmap:99 telephone-event/16000\r\n\
        a=rtpmap:100 telephone-event/8000\r\n";

    const REINVITE_PEER_ANSWER: &str = "v=0\r\n\
        o=- 2 1 IN IP4 192.0.2.20\r\n\
        s=-\r\n\
        c=IN IP4 192.0.2.20\r\n\
        t=0 0\r\n\
        m=audio 37690 RTP/AVP 96 0 8 18 9 101 100\r\n\
        a=rtpmap:96 opus/48000/2\r\n\
        a=rtpmap:101 telephone-event/48000\r\n\
        a=rtpmap:100 telephone-event/8000\r\n";

    #[test]
    fn test_reinvite_answer_keeps_relayed_peer_codecs() {
        let selected = MediaNegotiator::select_answer_codecs(
            REINVITE_CODEC_OFFER,
            Some(REINVITE_PEER_ANSWER),
            Some(CodecType::Opus),
            &[CodecType::Opus],
        )
        .expect("compatible audio codecs");
        let payload_types: Vec<_> = selected.iter().map(|codec| codec.payload_type).collect();
        assert_eq!(payload_types, [96, 0, 8, 18, 101, 100]);
        assert_eq!(selected[0].codec, CodecType::Opus);
        assert_eq!(selected[1].codec, CodecType::PCMU);
        assert!(selected[4].is_dtmf());
    }

    #[test]
    fn test_reinvite_answer_keeps_pinned_codec_first_when_offer_reorders() {
        let offer = REINVITE_CODEC_OFFER.replace("96 97 98 0", "0 96 97 98");
        let selected = MediaNegotiator::select_answer_codecs(
            &offer,
            Some(REINVITE_PEER_ANSWER),
            Some(CodecType::Opus),
            &[],
        )
        .expect("compatible audio codecs");
        let audio_pts: Vec<_> = selected
            .iter()
            .filter(|codec| !codec.is_dtmf())
            .map(|codec| codec.payload_type)
            .collect();
        assert_eq!(audio_pts, [96, 0, 8, 18]);
    }

    #[test]
    fn test_reinvite_answer_upgrades_transcoded_leg_to_peer_primary_relay() {
        let pcmu_only_peer = "v=0\r\n\
            o=- 2 1 IN IP4 192.0.2.20\r\n\
            s=-\r\n\
            c=IN IP4 192.0.2.20\r\n\
            t=0 0\r\n\
            m=audio 37690 RTP/AVP 0 100\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:100 telephone-event/8000\r\n";
        let selected = MediaNegotiator::select_answer_codecs(
            REINVITE_CODEC_OFFER,
            Some(pcmu_only_peer),
            Some(CodecType::Opus),
            &[CodecType::Opus, CodecType::PCMU],
        )
        .expect("peer primary PCMU in offer upgrades to relay");
        let payload_types: Vec<_> = selected.iter().map(|codec| codec.payload_type).collect();
        assert_eq!(payload_types, [0, 100]);
    }

    #[test]
    fn test_reinvite_answer_strictly_pins_transcoded_leg_when_peer_primary_absent() {
        let pcmu_only_peer = "v=0\r\n\
            o=- 2 1 IN IP4 192.0.2.20\r\n\
            s=-\r\n\
            c=IN IP4 192.0.2.20\r\n\
            t=0 0\r\n\
            m=audio 37690 RTP/AVP 0 100\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:100 telephone-event/8000\r\n";
        let opus_pcma_offer = "v=0\r\n\
            o=- 1 2 IN IP4 192.0.2.10\r\n\
            s=-\r\n\
            c=IN IP4 192.0.2.10\r\n\
            t=0 0\r\n\
            m=audio 33684 RTP/AVP 96 8 101 100\r\n\
            a=rtpmap:96 opus/48000/2\r\n\
            a=rtpmap:8 PCMA/8000\r\n\
            a=rtpmap:101 telephone-event/48000\r\n\
            a=rtpmap:100 telephone-event/8000\r\n";
        let selected = MediaNegotiator::select_answer_codecs(
            opus_pcma_offer,
            Some(pcmu_only_peer),
            Some(CodecType::Opus),
            &[CodecType::Opus, CodecType::PCMA],
        )
        .expect("previously negotiated Opus");
        let payload_types: Vec<_> = selected.iter().map(|codec| codec.payload_type).collect();
        assert_eq!(payload_types, [96, 101]);
    }

    #[test]
    fn test_reinvite_answer_strictly_pins_unpaired_anchored_leg() {
        let selected = MediaNegotiator::select_answer_codecs(
            REINVITE_CODEC_OFFER,
            None,
            Some(CodecType::Opus),
            &[CodecType::Opus, CodecType::PCMU],
        )
        .expect("previously negotiated Opus");
        let payload_types: Vec<_> = selected.iter().map(|codec| codec.payload_type).collect();
        assert_eq!(payload_types, [96, 101]);
    }

    #[test]
    fn test_answer_without_previous_codec_keeps_common_codecs_in_offer_order() {
        let offer = REINVITE_CODEC_OFFER.replace("96 97 98 0", "0 96 97 98");
        let selected = MediaNegotiator::select_answer_codecs(
            &offer,
            Some(REINVITE_PEER_ANSWER),
            None,
            &[CodecType::Opus],
        )
        .expect("compatible audio codecs");
        let payload_types: Vec<_> = selected.iter().map(|codec| codec.payload_type).collect();
        assert_eq!(payload_types, [0, 96, 8, 18, 100, 101]);
    }

    #[test]
    fn test_answer_without_peer_intersection_filters_allow_and_pins_first_codec() {
        let offer = "v=0\r\n\
            o=- 1 1 IN IP4 192.0.2.10\r\n\
            s=-\r\n\
            c=IN IP4 192.0.2.10\r\n\
            t=0 0\r\n\
            m=audio 33684 RTP/AVP 96 8 18 101 100\r\n\
            a=rtpmap:96 opus/48000/2\r\n\
            a=rtpmap:8 PCMA/8000\r\n\
            a=rtpmap:18 G729/8000\r\n\
            a=rtpmap:101 telephone-event/48000\r\n\
            a=rtpmap:100 telephone-event/8000\r\n";
        let pcmu_only_peer = "v=0\r\n\
            o=- 2 1 IN IP4 192.0.2.20\r\n\
            s=-\r\n\
            c=IN IP4 192.0.2.20\r\n\
            t=0 0\r\n\
            m=audio 37690 RTP/AVP 0 100\r\n\
            a=rtpmap:0 PCMU/8000\r\n\
            a=rtpmap:100 telephone-event/8000\r\n";

        // With allow_codecs = [PCMA, PCMU]: picks PCMA (8) + 8 kHz DTMF (100), single audio codec.
        let selected_allowed = MediaNegotiator::select_answer_codecs(
            offer,
            Some(pcmu_only_peer),
            None,
            &[CodecType::PCMA, CodecType::PCMU],
        )
        .expect("allowed codec for transcode");
        let pts_allowed: Vec<_> = selected_allowed.iter().map(|c| c.payload_type).collect();
        assert_eq!(pts_allowed, [8, 100]);

        // With empty allow_codecs: pins to caller's first codec Opus (96) + 48 kHz DTMF (101).
        let selected_first = MediaNegotiator::select_answer_codecs(
            offer,
            Some(pcmu_only_peer),
            None,
            &[],
        )
        .expect("caller first codec for transcode");
        let pts_first: Vec<_> = selected_first.iter().map(|c| c.payload_type).collect();
        assert_eq!(pts_first, [96, 101]);
    }

    #[test]
    fn test_select_answer_codecs_propagates_g729_annexb_no_from_peer() {
        let caller_offer_yes = "v=0\r\n\
            o=- 1 1 IN IP4 192.0.2.10\r\n\
            s=-\r\n\
            c=IN IP4 192.0.2.10\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 18 101\r\n\
            a=rtpmap:18 G729/8000\r\n\
            a=fmtp:18 annexb=yes\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";
        let caller_offer_default = "v=0\r\n\
            o=- 1 1 IN IP4 192.0.2.10\r\n\
            s=-\r\n\
            c=IN IP4 192.0.2.10\r\n\
            t=0 0\r\n\
            m=audio 10000 RTP/AVP 18 101\r\n\
            a=rtpmap:18 G729/8000\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";
        let callee_answer_no = "v=0\r\n\
            o=- 1 1 IN IP4 192.0.2.20\r\n\
            s=-\r\n\
            c=IN IP4 192.0.2.20\r\n\
            t=0 0\r\n\
            m=audio 20000 RTP/AVP 18 101\r\n\
            a=rtpmap:18 G729/8000\r\n\
            a=fmtp:18 annexb=no\r\n\
            a=rtpmap:101 telephone-event/8000\r\n";

        for offer in [caller_offer_yes, caller_offer_default] {
            let selected = MediaNegotiator::select_answer_codecs(
                offer,
                Some(callee_answer_no),
                None,
                &[CodecType::G729],
            )
            .expect("G729 selected");
            let g729 = selected.iter().find(|c| c.codec == CodecType::G729).unwrap();
            assert_eq!(
                g729.fmtp.as_deref(),
                Some("annexb=no"),
                "callee annexb=no must propagate into caller answer"
            );
        }

        // Caller offering annexb=no must NEVER be upgraded when peer omits fmtp.
        let selected_keep_no = MediaNegotiator::select_answer_codecs(
            callee_answer_no,
            Some(caller_offer_default),
            None,
            &[CodecType::G729],
        )
        .expect("G729 selected");
        let g729 = selected_keep_no
            .iter()
            .find(|c| c.codec == CodecType::G729)
            .unwrap();
        assert_eq!(g729.fmtp.as_deref(), Some("annexb=no"));

        // Neither side disables Annex B -> omitted fmtp is not invented.
        let selected_default = MediaNegotiator::select_answer_codecs(
            caller_offer_default,
            Some(caller_offer_default),
            None,
            &[CodecType::G729],
        )
        .expect("G729 selected");
        let g729 = selected_default
            .iter()
            .find(|c| c.codec == CodecType::G729)
            .unwrap();
        assert_eq!(g729.fmtp, None);
    }
}
