use std::num::NonZeroU32;

use capture_core::audio::{AudioTimeline, SampleInterval};
use chromiumoxide::cdp::js_protocol::runtime::{CallFunctionOnParams, RemoteObjectId};
use serde_json::{Value, json};

use super::{PageError, Session, call};

pub const PCM_SAMPLE_RATE: NonZeroU32 = NonZeroU32::new(24_000).unwrap();
const MAX_SAFE_OFFSET: u64 = (1 << 53) - 1;
const MAX_FRAMES: usize = 64;
const MAX_FRAME_SAMPLES: usize = 256;

/// Transient incoming audio and known loss in capture-relative samples.
/// An empty batch can mean audio has yet to become ready.
pub struct AudioBatch {
    pub frames: Vec<AudioFrame>,
    pub missing: Vec<SampleInterval>,
}

pub struct AudioFrame {
    pub interval: SampleInterval,
    pub pcm16_le: Vec<u8>,
    #[cfg(any(target_os = "linux", all(unix, test)))]
    pub(crate) speaker: Option<FrameSpeaker>,
}

/// Final evidence of exclusive identity across the entire frame. The provider
/// must account for missing changes, observation lag and transition uncertainty
/// before emitting PCM with this evidence. The ID is opaque and capture-local.
#[cfg(any(target_os = "linux", all(unix, test)))]
pub(crate) struct FrameSpeaker {
    pub observed_at_sample: u64,
    pub participant: crate::browser_control::SpeakerLabel,
}

pub(super) struct Audio {
    pub(super) control: RemoteObjectId,
    pub(super) url: String,
    timeline: Option<AudioTimeline>,
}

impl Audio {
    pub(super) fn admitted(control: RemoteObjectId, url: String) -> Self {
        Self {
            control,
            url,
            timeline: None,
        }
    }

    fn command(&self, action: &str) -> CallFunctionOnParams {
        let mut command = CallFunctionOnParams::new(
            "function (key, action, url, limit) { return this(key, action, url, limit); }",
        );
        command.object_id = Some(self.control.clone());
        command.await_promise = Some(true);
        // A fresh tab has no trusted click. Grant activation only while starting
        // the admitted graph so Chromium's autoplay policy permits its resume.
        command.user_gesture = (action == "start").then_some(true);
        command
    }

    async fn request(
        &self,
        session: &Session,
        action: &str,
        limit: Option<u64>,
    ) -> Result<Value, PageError> {
        call(
            session,
            self.command(action),
            [
                json!(session.audio_key),
                json!(action),
                json!(self.url),
                json!(limit),
            ],
        )
        .await
    }

    pub(super) async fn start(&mut self, session: &Session, limit: u64) -> Result<(), PageError> {
        if self.timeline.is_some() || limit > MAX_SAFE_OFFSET {
            return Err(PageError::InvalidAudio);
        }
        let timeline =
            AudioTimeline::new(PCM_SAMPLE_RATE, limit).map_err(|_| PageError::InvalidAudio)?;
        if self.request(session, "start", Some(limit)).await? != Value::Bool(true) {
            return Err(PageError::AudioUnavailable);
        }
        self.timeline = Some(timeline);
        Ok(())
    }

    pub(super) async fn read(&mut self, session: &Session) -> Result<AudioBatch, PageError> {
        if self.timeline.is_none() {
            return Err(PageError::AudioUnavailable);
        }
        let value = self.request(session, "read", None).await?;
        if value.is_null() {
            return Err(PageError::AudioUnavailable);
        }
        decode(&value, self.timeline.as_mut().expect("started audio"))
    }
}

fn decode(value: &Value, timeline: &mut AudioTimeline) -> Result<AudioBatch, PageError> {
    let invalid = PageError::InvalidAudio;
    let batch = value
        .as_object()
        .filter(|batch| batch.len() == 2)
        .ok_or(invalid)?;
    let cursor = batch.get("cursor").and_then(Value::as_u64).ok_or(invalid)?;
    let frames = batch
        .get("frames")
        .and_then(Value::as_array)
        .filter(|frames| frames.len() <= MAX_FRAMES)
        .ok_or(invalid)?;
    if cursor > MAX_SAFE_OFFSET {
        return Err(invalid);
    }
    let mut batch = AudioBatch {
        frames: Vec::with_capacity(frames.len()),
        missing: Vec::new(),
    };
    for frame in frames {
        let [offset, pcm] = frame.as_array().map(Vec::as_slice).ok_or(invalid)? else {
            return Err(invalid);
        };
        let offset = offset.as_u64().ok_or(invalid)?;
        let pcm = pcm.as_str().ok_or(invalid)?;
        if pcm.is_empty() || pcm.len() % 4 != 0 || pcm.len() > MAX_FRAME_SAMPLES * 4 {
            return Err(invalid);
        }
        let count = (pcm.len() / 4) as u64;
        if offset.checked_add(count).is_none_or(|end| end > cursor) {
            return Err(invalid);
        }
        let pcm16_le = pcm
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| Some(hex_digit(pair[0])? * 16 + hex_digit(pair[1])?))
            .collect::<Option<Vec<_>>>()
            .ok_or(invalid)?;
        let accepted = timeline.push(offset, count).map_err(|_| invalid)?;
        batch.frames.push(AudioFrame {
            interval: accepted.audio,
            pcm16_le,
            // Neither scoped guest DOM profile establishes exclusive activity
            // or a measured mapping from its observation clock to these samples.
            #[cfg(any(target_os = "linux", all(unix, test)))]
            speaker: None,
        });
        batch.missing.extend(accepted.missing_before);
    }
    batch
        .missing
        .extend(timeline.skip_to(cursor).map_err(|_| invalid)?);
    Ok(batch)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
