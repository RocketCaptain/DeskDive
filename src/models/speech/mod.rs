mod eot;
mod keyword;
mod openai;
pub(crate) mod hex;

pub use eot::with_eot;

/// Check the local Hex service without recording or transcribing audio.
pub async fn probe_hex() -> Result<(), crate::diagnostics::ProbeFailure> {
    hex::probe().await
}

use std::sync::Arc;

use futures::{StreamExt, stream};

use super::{
    Ctx, Input, ModelError, Output, Pcm, ProfileConfig, Speech, SpeechEvent,
    exchange::usage::Billing,
};

/// Already-transcribed input bypasses STT. Speech::open accepts only PCM, so
/// passthrough also forwards raw audio unchanged for an audio-capable brain.
pub fn passthrough(text: impl Into<String>) -> SpeechEvent {
    SpeechEvent::Final(text.into())
}

impl SpeechEvent {
    /// The frozen event contract uses SpeechStarted to interrupt local playback.
    #[allow(non_upper_case_globals)]
    pub const BargeIn: Self = Self::SpeechStarted;
}

struct Disabled;
pub(super) struct Passthrough;

impl Speech for Disabled {
    fn open(&self, _: Ctx, _: Input<Pcm>) -> Output<SpeechEvent> {
        stream::empty().boxed()
    }
}

impl Speech for Passthrough {
    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        capture(ctx, pcm, false, |ctx, pcm, _| {
            futures::stream::unfold(Some((ctx.cancellation_token, pcm)), |state| async move {
                let (cancel, mut pcm) = state?;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Some((Err(ModelError::Cancelled), None)),
                    frame = pcm.next() => {
                        frame.map(|audio| (Ok(SpeechEvent::Audio(audio)), Some((cancel, pcm))))
                    }
                }
            })
            .boxed()
        })
    }
}

pub fn build(
    profile: &ProfileConfig,
    api_key: Option<&str>,
) -> Result<Arc<dyn Speech>, ModelError> {
    bind(profile, api_key, Billing::default())
}

pub(super) fn bind(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    billing: Billing,
) -> Result<Arc<dyn Speech>, ModelError> {
    match profile.adapter.as_str() {
        "disabled" => Ok(Arc::new(Disabled)),
        "passthrough" => Ok(Arc::new(Passthrough)),
        "gemini-live" => Ok(Arc::new(
            super::brain::gemini_live::Live::new(profile, api_key)?.routed(billing, false),
        )),
        "openai-realtime" => Ok(Arc::new(
            super::wire::realtime::OpenAiRealtime::client(
                profile,
                api_key,
                super::brain::MotorMode::Unspecified,
                true,
            )?
            .routed(billing, false),
        )),
        "openai-transcription" | "openai-transcribe" | "openai-stt" | "hex-local" => {
            // A public RoutePlan can change after provider validation.
            if transcription_language(&billing).is_some_and(|tag| !valid_language_tag(tag)) {
                return Err(ModelError::Config(
                    "Invalid transcription language tag".into(),
                ));
            }
            Ok(Arc::new(openai::Transcriber::new(
                profile, api_key, billing,
            )?))
        }
        _ => Err(ModelError::Config("Unknown speech adapter".into())),
    }
}

fn transcription_language(billing: &Billing) -> Option<&str> {
    billing.route()?.transcription_language.as_deref()
}

fn valid_language_tag(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let language = parts.next().unwrap_or_default();
    (2..=8).contains(&language.len())
        && language.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.all(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

// Speech::open is shared with streaming duplex adapters. Bind the per-owner
// policy only while constructing a stream, never globally across sessions.
pub type TurnCheck = fn(&[i16]) -> bool;

fn loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
    }
}

pub(super) struct CapturePolicy {
    eot: Option<eot::Sidecar>,
    early: usize,
    silence: usize,
    minimum: usize,
    check: Option<TurnCheck>,
    // When wake is required, only a verified local recognizer can take PCM.
    local_only: Option<Input<Pcm>>,
}

tokio::task_local! {
    static POLICY: std::cell::RefCell<Option<CapturePolicy>>;
}

pub fn open_controlled(
    speech: &dyn Speech,
    ctx: Ctx,
    pcm: Input<Pcm>,
    config: &crate::control::ControlConfig,
) -> Output<SpeechEvent> {
    open_with_turncheck(speech, ctx, pcm, config, None)
}

/// A local end-of-turn check may extend a pause, never shorten it.
pub fn open_with_turncheck(
    speech: &dyn Speech,
    ctx: Ctx,
    pcm: Input<Pcm>,
    config: &crate::control::ControlConfig,
    check: Option<TurnCheck>,
) -> Output<SpeechEvent> {
    let (pcm, local_only) = if config.wake_enabled {
        (stream::pending().boxed(), Some(pcm))
    } else {
        (pcm, None)
    };
    let samples = |ms: u64| (ms as usize).saturating_mul(16);
    let policy = CapturePolicy {
        early: samples(config.early_asr_ms),
        silence: samples(config.min_silence_ms),
        minimum: samples(config.min_speech_ms),
        check,
        eot: None,
        local_only,
    };
    POLICY.sync_scope(std::cell::RefCell::new(Some(policy)), || {
        speech.open(ctx, pcm)
    })
}

/// Only built-in live microphone streams outlive the caller's request
/// deadline. Files and third-party Speech implementations keep their context.
pub(super) fn capture(
    mut ctx: Ctx,
    pcm: Input<Pcm>,
    loopback_stt: bool,
    open: impl FnOnce(Ctx, Input<Pcm>, Option<CapturePolicy>) -> Output<SpeechEvent>,
) -> Output<SpeechEvent> {
    let Some(mut policy) = POLICY.try_with(|slot| slot.take()).ok().flatten() else {
        return open(ctx, pcm, None);
    };
    let pcm = match policy.local_only.take() {
        Some(local) if loopback_stt => local,
        Some(_) => {
            return stream::once(async {
                Err(ModelError::Config(
                    "Wake words require local transcription".into(),
                ))
            })
            .boxed();
        }
        None => pcm,
    };
    // Match the owner's warm dialogue horizon. Cancellation owns capture,
    // and each HTTP upload gets a fresh deadline in BoundedWire.
    ctx.deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(u32::MAX.into());
    keyword::monitor(pcm, |pcm| open(ctx, pcm, Some(policy)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_passthrough_preserves_whitespace_and_unicode() {
        assert_eq!(
            passthrough("  你好\n"),
            SpeechEvent::Final("  你好\n".into())
        );
    }
}
