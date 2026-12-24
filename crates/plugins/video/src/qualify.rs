//! Qualify the MP4 preview on the installed decoder and the selected route.
use anyhow::{Context, Result, bail, ensure};
use std::sync::Arc;

use crate::Storyboard;

/// Decoder version and codec support advertised by the installed FFmpeg build.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecoderInfo {
    pub version: String,
    pub codecs: Vec<String>,
}

/// Parse `ffmpeg -version` and `ffmpeg -decoders` output. Codec support is
/// recorded for the codecs MP4 previews may rely on; an absent codec is simply
/// missing from the list.
pub fn parse_decoder_banner(version_output: &str, decoders_output: &str) -> Result<DecoderInfo> {
    let version = version_output
        .lines()
        .find_map(|line| {
            line.trim_start()
                .strip_prefix("ffmpeg version")
                .and_then(|rest| rest.split_whitespace().next())
        })
        .context("No ffmpeg version banner")?;
    let codecs = ["h264", "hevc", "vp9", "av1"]
        .into_iter()
        .filter(|codec| has_decoder(decoders_output, codec))
        .map(str::to_owned)
        .collect();
    Ok(DecoderInfo {
        version: version.to_string(),
        codecs,
    })
}

/// A decoder line names the codec in its second column under `V` flags.
fn has_decoder(decoders_output: &str, codec: &str) -> bool {
    decoders_output.lines().any(|line| {
        let mut columns = line.split_whitespace();
        columns.next().is_some_and(|flags| flags.starts_with('V'))
            && columns.next() == Some(codec)
    })
}

/// What the selected session and model can receive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteCapability {
    pub plugin_enabled: bool,
    pub protocol: String,
    pub supports_vision: bool,
    pub session_id: String,
    pub model: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RouteStatus {
    Eligible,
    PluginDisabled,
    UnsupportedProtocol { protocol: String },
    VisionUnavailable { model: String },
}

/// A route is eligible only when the plugin is enabled, the provider speaks
/// the Responses protocol and the selected model accepts image input.
pub fn check_route(route: &RouteCapability) -> RouteStatus {
    if !route.plugin_enabled {
        RouteStatus::PluginDisabled
    } else if route.protocol != "responses" {
        RouteStatus::UnsupportedProtocol {
            protocol: route.protocol.clone(),
        }
    } else if !route.supports_vision {
        RouteStatus::VisionUnavailable {
            model: route.model.clone(),
        }
    } else {
        RouteStatus::Eligible
    }
}

/// A storyboard the operator inspected for one session and model.
#[derive(Clone)]
pub struct ReviewedPreview {
    pub storyboard: Storyboard,
    pub decoder_version: String,
    pub codec: String,
    pub session_id: String,
    pub model: String,
    pub audio_omitted: bool,
}

/// The reviewed image is the only payload submitted. No audio and no raw MP4.
pub struct ImageSubmission {
    pub mime: &'static str,
    pub bytes: Arc<[u8]>,
    pub frames: usize,
    pub audio_included: bool,
}

/// Submit the reviewed image to an eligible route after an explicit send.
/// Unsupported combinations and stale previews are refused with a clear error.
pub fn submit_reviewed(
    route: &RouteCapability,
    preview: &ReviewedPreview,
    explicit_send: bool,
) -> Result<ImageSubmission> {
    match check_route(route) {
        RouteStatus::Eligible => {}
        RouteStatus::PluginDisabled => {
            bail!("MP4 previews are disabled; ordinary attachments still send")
        }
        RouteStatus::UnsupportedProtocol { protocol } => {
            bail!("Route protocol '{protocol}' cannot receive MP4 previews")
        }
        RouteStatus::VisionUnavailable { model } => {
            bail!("Model '{model}' does not accept image input")
        }
    }
    ensure!(
        explicit_send,
        "A reviewed preview is only submitted after explicit send"
    );
    ensure!(
        preview.audio_omitted,
        "The preview must omit audio before it can be submitted"
    );
    ensure!(
        preview.session_id == route.session_id && preview.model == route.model,
        "The preview belongs to another session or model"
    );
    Ok(ImageSubmission {
        mime: "image/jpeg",
        bytes: preview.storyboard.jpeg.clone(),
        frames: preview.storyboard.frames,
        audio_included: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route() -> RouteCapability {
        RouteCapability {
            plugin_enabled: true,
            protocol: "responses".into(),
            supports_vision: true,
            session_id: "session-1".into(),
            model: "model-a".into(),
        }
    }

    fn board() -> Storyboard {
        crate::sheet(vec![7; crate::FRAME]).unwrap()
    }

    fn reviewed(storyboard: Storyboard) -> ReviewedPreview {
        ReviewedPreview {
            storyboard,
            decoder_version: "7.1.4".into(),
            codec: "h264".into(),
            session_id: "session-1".into(),
            model: "model-a".into(),
            audio_omitted: true,
        }
    }

    #[test]
    fn the_decoder_banner_records_version_and_codec_support() {
        let decoders = "Decoders:\n V..... = Video\n A..... = Audio\n ------\n \
                        V..... h264                 H.264 / AVC\n \
                        V..... hevc                 HEVC\n \
                        V..... h264_cuvid           NVIDIA CUVID\n \
                        A..... aac                  AAC\n";
        let info = parse_decoder_banner("ffmpeg version 7.1.4-1ubuntu1 Copyright\n", decoders)
            .unwrap();
        assert_eq!(info.version, "7.1.4-1ubuntu1");
        assert_eq!(info.codecs, ["h264", "hevc"]);
        assert!(parse_decoder_banner("no banner here", decoders).is_err());
    }

    #[test]
    fn routes_are_classified_distinctly() {
        let mut route = route();
        assert_eq!(check_route(&route), RouteStatus::Eligible);
        route.plugin_enabled = false;
        assert_eq!(check_route(&route), RouteStatus::PluginDisabled);
        route.plugin_enabled = true;
        route.protocol = "chat_completions".into();
        assert_eq!(
            check_route(&route),
            RouteStatus::UnsupportedProtocol {
                protocol: "chat_completions".into()
            }
        );
        route.protocol = "responses".into();
        route.supports_vision = false;
        assert_eq!(
            check_route(&route),
            RouteStatus::VisionUnavailable {
                model: "model-a".into()
            }
        );
    }

    #[test]
    fn only_the_reviewed_jpeg_is_submitted_after_explicit_send() {
        let storyboard = board();
        let preview = reviewed(storyboard.clone());
        let sent = submit_reviewed(&route(), &preview, true).unwrap();
        assert_eq!(sent.mime, "image/jpeg");
        assert_eq!(&*sent.bytes, &*storyboard.jpeg);
        assert_eq!(sent.frames, storyboard.frames);
        assert!(!sent.audio_included);
    }

    #[test]
    fn unsupported_or_unconfirmed_combinations_are_refused() {
        let preview = reviewed(board());
        assert!(submit_reviewed(&route(), &preview, false).is_err());
        let mut disabled = route();
        disabled.plugin_enabled = false;
        let error = submit_reviewed(&disabled, &preview, true)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("disabled"), "{error}");
        let mut other_protocol = route();
        other_protocol.protocol = "chat_completions".into();
        assert!(submit_reviewed(&other_protocol, &preview, true).is_err());
        let mut no_vision = route();
        no_vision.supports_vision = false;
        assert!(submit_reviewed(&no_vision, &preview, true).is_err());
        let mut stale_session = reviewed(board());
        stale_session.session_id = "session-2".into();
        assert!(submit_reviewed(&route(), &stale_session, true).is_err());
        let mut with_audio = reviewed(board());
        with_audio.audio_omitted = false;
        assert!(submit_reviewed(&route(), &with_audio, true).is_err());
    }
}
