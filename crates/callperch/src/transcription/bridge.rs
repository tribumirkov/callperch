use std::{collections::VecDeque, num::NonZeroU32};

use capture_core::{
    EmptyTranscript,
    audio::{AudioTimeline, SampleInterval, TimelineError},
};

use crate::{
    journal::{
        CoverageGap, CoverageGapReason, MAX_GAPS, MAX_TEXT_BYTES, MAX_TURNS, Speaker,
        TranscriptTurn, valid_turn_text,
    },
    runner::Observation,
};

use super::{RealtimeSocket, TurnId, TurnResult, WireError};

const RATE: NonZeroU32 = NonZeroU32::new(24_000).unwrap();
const TURN_SAMPLES: u64 = 5 * RATE.get() as u64;
const PENDING_LIMIT: usize = 4;
// Each turn may become a journal gap. Reserve two rows for the source gap
// and/or unprocessed suffix of the last accepted chunk on a terminal error.
const ENTRY_LIMIT: i64 = if MAX_GAPS < MAX_TURNS {
    MAX_GAPS
} else {
    MAX_TURNS
} - 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BridgeError {
    Audio(TimelineError),
    ChunkLimit,
    CoverageLimit,
    Backend(WireError),
}

impl From<WireError> for BridgeError {
    fn from(error: WireError) -> Self {
        Self::Backend(error)
    }
}

struct Pending {
    id: TurnId,
    interval: SampleInterval,
    result: Option<TurnResult>,
    speaker: Option<Speaker>,
}

/// One admitted capture, starting at sample zero on a 24 kHz mono PCM16 clock.
/// The caller supplies a fresh negotiated socket and a sample limit within the
/// runner's scheduled duration. It owns admission, deadlines, cancellation and
/// ordered delivery of observations for the same run. Drop the bridge on
/// cancellation, including cancellation of an in-flight call.
pub struct CaptureTranscription {
    socket: Option<RealtimeSocket>,
    timeline: AudioTimeline,
    cursor: u64,
    open: Option<SampleInterval>,
    open_speaker: Option<Speaker>,
    pending: VecDeque<Pending>,
    entries_left: i64,
    failure: Option<BridgeError>,
    coverage_gaps: bool,
    saw_audio: bool,
}

impl CaptureTranscription {
    pub fn new(socket: RealtimeSocket, sample_limit: u64) -> Result<Self, TimelineError> {
        Ok(Self {
            socket: Some(socket),
            timeline: AudioTimeline::new(RATE, sample_limit)?,
            cursor: 0,
            open: None,
            open_speaker: None,
            pending: VecDeque::new(),
            entries_left: ENTRY_LIMIT,
            failure: None,
            coverage_gaps: false,
            saw_audio: false,
        })
    }

    /// Accept at most one second of admitted audio per call. Clock validation
    /// errors leave the bridge unchanged. Backend and coverage limit errors
    /// stop ingestion. Call finish after ending the run to publish the result.
    pub async fn push(
        &mut self,
        start: u64,
        pcm: &[i16],
        emit: impl FnMut(Observation),
    ) -> Result<(), BridgeError> {
        self.push_labeled(start, pcm, None, emit).await
    }

    /// The label, if present, must cover every sample of this exact chunk.
    pub(crate) async fn push_labeled(
        &mut self,
        start: u64,
        pcm: &[i16],
        speaker: Option<Speaker>,
        mut emit: impl FnMut(Observation),
    ) -> Result<(), BridgeError> {
        self.check_active()?;
        if pcm.len() > RATE.get() as usize {
            return Err(BridgeError::ChunkLimit);
        }
        let chunk = self
            .timeline
            .push(start, pcm.len() as u64)
            .map_err(BridgeError::Audio)?;
        let end = chunk.audio.samples().end;
        self.saw_audio = true;
        let result = async {
            if let Some(gap) = chunk.missing_before {
                self.discontinuity(gap, &mut emit).await?;
            }
            self.append(chunk.audio, pcm, speaker.as_ref(), &mut emit)
                .await
        }
        .await;
        if let Err(error) = result {
            self.fail(error, &mut emit);
            if let Ok(suffix) = SampleInterval::new(self.cursor.max(start), end) {
                self.gap(suffix, CoverageGapReason::TranscriptionFailed, &mut emit);
            }
            return Err(error);
        }
        Ok(())
    }

    /// Advance over known lost samples, including loss at the end of capture.
    pub async fn audio_lost(
        &mut self,
        end: u64,
        mut emit: impl FnMut(Observation),
    ) -> Result<(), BridgeError> {
        self.check_active()?;
        let count = end
            .checked_sub(self.cursor)
            .ok_or(BridgeError::Audio(TimelineError::OutOfOrder))?;
        let lost = self
            .timeline
            .push(self.cursor, count)
            .map_err(BridgeError::Audio)?;
        if let Err(error) = self.discontinuity(lost.audio, &mut emit).await {
            self.fail(error, &mut emit);
            return Err(error);
        }
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) async fn receive(
        &mut self,
        mut emit: impl FnMut(Observation),
    ) -> Result<(), BridgeError> {
        self.check_active()?;
        let result = match self.socket_mut().receive().await {
            Ok(Some(result)) => self.accept(result, &mut emit),
            Ok(None) => Ok(()),
            Err(error) => Err(error.into()),
        };
        if let Err(error) = result {
            self.fail(error, &mut emit);
        }
        result
    }

    #[cfg(unix)]
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    #[cfg(unix)]
    pub(crate) async fn seal(
        &mut self,
        mut emit: impl FnMut(Observation),
    ) -> Result<(), BridgeError> {
        self.check_active()?;
        if let Err(error) = self.commit(&mut emit).await {
            self.fail(error, &mut emit);
        }
        self.check_active()
    }

    #[cfg(unix)]
    pub(crate) fn interrupted_input(&mut self, end: u64, mut emit: impl FnMut(Observation)) {
        self.open_speaker = None;
        if let Ok(interval) = SampleInterval::new(self.cursor, end) {
            self.gap(interval, CoverageGapReason::AudioDropped, &mut emit);
        }
    }

    pub(crate) fn finish_observation(&self) -> Observation {
        Observation::TranscriptFinished {
            coverage_gaps: self.coverage_gaps,
            empty_reason: if self.saw_audio {
                EmptyTranscript::NoUsableText
            } else {
                EmptyTranscript::NoIncomingAudio
            },
        }
    }

    /// After the runner has received End, commit the exact remaining samples
    /// and drain finals. Emit TranscriptFinished once, even on backend failure.
    pub async fn finish(mut self, mut emit: impl FnMut(Observation)) -> Result<(), BridgeError> {
        if self.failure.is_none()
            && let Err(error) = self.flush(&mut emit).await
        {
            self.fail(error, &mut emit);
        }
        emit(self.finish_observation());
        self.check_active()
    }

    fn check_active(&self) -> Result<(), BridgeError> {
        self.failure.map_or(Ok(()), Err)
    }

    fn reserve_entry(&mut self) -> Result<(), BridgeError> {
        if self.entries_left == 0 {
            return Err(BridgeError::CoverageLimit);
        }
        self.entries_left -= 1;
        Ok(())
    }

    async fn discontinuity(
        &mut self,
        gap: SampleInterval,
        emit: &mut impl FnMut(Observation),
    ) -> Result<(), BridgeError> {
        self.cursor = gap.samples().end;
        self.open_speaker = None;
        self.gap(gap, CoverageGapReason::AudioDropped, emit);
        self.reserve_entry()?;
        self.commit(emit).await
    }

    async fn append(
        &mut self,
        interval: SampleInterval,
        mut pcm: &[i16],
        speaker: Option<&Speaker>,
        emit: &mut impl FnMut(Observation),
    ) -> Result<(), BridgeError> {
        let mut start = interval.samples().start;
        while !pcm.is_empty() {
            // Contiguous chunk slices partition this turn. As in
            // attribute_speaker, every slice must cover its full range and
            // agree on identity and visible name to publish a name.
            let turn_start = match self.open {
                Some(open) => {
                    if self.open_speaker.as_ref() != speaker {
                        self.open_speaker = None;
                    }
                    open.samples().start
                }
                None => {
                    self.reserve_entry()?;
                    self.open_speaker = speaker.cloned();
                    start
                }
            };
            let remaining = TURN_SAMPLES - (start - turn_start);
            let count = pcm.len().min(remaining as usize);
            let end = start
                .checked_add(count as u64)
                .ok_or(BridgeError::Audio(TimelineError::OffsetOverflow))?;
            self.open = Some(SampleInterval::new(turn_start, end).map_err(BridgeError::Audio)?);
            self.cursor = end;
            self.socket_mut().append(&pcm[..count]).await?;
            if count as u64 == remaining {
                self.commit(emit).await?;
            }
            pcm = &pcm[count..];
            start = end;
        }
        Ok(())
    }

    async fn commit(&mut self, emit: &mut impl FnMut(Observation)) -> Result<(), BridgeError> {
        let Some(interval) = self.open else {
            return Ok(());
        };
        while self.pending.len() == PENDING_LIMIT {
            let result = self.socket_mut().next_result_selectable().await?;
            self.accept(result, emit)?;
        }
        let id = self.socket_mut().commit(interval).await?;
        self.open = None;
        self.pending.push_back(Pending {
            id,
            interval,
            result: None,
            speaker: self.open_speaker.take(),
        });
        Ok(())
    }

    async fn flush(&mut self, emit: &mut impl FnMut(Observation)) -> Result<(), BridgeError> {
        self.commit(emit).await?;
        let mut socket = self.socket.take().ok_or(WireError::Closed)?;
        let mut correlation = Ok(());
        socket
            .flush(|result| {
                if correlation.is_ok() {
                    correlation = self.accept(result, emit);
                }
            })
            .await?;
        correlation?;
        if !self.pending.is_empty() {
            return Err(WireError::Protocol.into());
        }
        Ok(())
    }

    fn socket_mut(&mut self) -> &mut RealtimeSocket {
        self.socket.as_mut().expect("active bridge owns its socket")
    }

    fn accept(
        &mut self,
        result: TurnResult,
        emit: &mut impl FnMut(Observation),
    ) -> Result<(), BridgeError> {
        // The socket handles stale/replayed item IDs. Check that the final
        // belongs to a pending commit before releasing results in audio order.
        let turn = self
            .pending
            .iter_mut()
            .find(|turn| turn.id == result.id)
            .ok_or(WireError::Protocol)?;
        if turn.interval != result.interval || turn.result.is_some() {
            return Err(WireError::Protocol.into());
        }
        turn.result = Some(result);
        while self
            .pending
            .front()
            .is_some_and(|turn| turn.result.is_some())
        {
            let turn = self.pending.pop_front().expect("front has a result");
            self.publish_turn(turn.result.expect("front has a result"), turn.speaker, emit);
        }
        Ok(())
    }

    fn publish_turn(
        &mut self,
        result: TurnResult,
        speaker: Option<Speaker>,
        emit: &mut impl FnMut(Observation),
    ) {
        match result.outcome {
            Ok(text) if text.len() <= MAX_TEXT_BYTES && text.trim().is_empty() => {}
            Ok(text) if valid_turn_text(&text) => {
                if let Some((start_ms, end_ms)) = offsets(result.interval) {
                    emit(Observation::Turn(TranscriptTurn {
                        turn_id: i64::try_from(result.id.get()).expect("bounded session turn ID"),
                        start_ms,
                        end_ms,
                        text,
                        speaker,
                    }));
                } else {
                    self.coverage_gaps = true;
                }
            }
            _ => self.gap(
                result.interval,
                CoverageGapReason::TranscriptionFailed,
                emit,
            ),
        }
    }

    fn gap(
        &mut self,
        interval: SampleInterval,
        reason: CoverageGapReason,
        emit: &mut impl FnMut(Observation),
    ) {
        self.coverage_gaps = true;
        if let Some((start_ms, end_ms)) = offsets(interval) {
            emit(Observation::Gap(CoverageGap {
                start_ms,
                end_ms,
                reason,
            }));
        }
    }

    pub(crate) fn fail(&mut self, error: BridgeError, emit: &mut impl FnMut(Observation)) {
        self.failure = Some(error);
        self.socket = None;
        while let Some(turn) = self.pending.pop_front() {
            match turn.result {
                Some(result) => self.publish_turn(result, turn.speaker, emit),
                None => self.gap(turn.interval, CoverageGapReason::TranscriptionFailed, emit),
            }
        }
        if let Some(interval) = self.open.take() {
            self.gap(interval, CoverageGapReason::TranscriptionFailed, emit);
        }
    }
}

fn offsets(interval: SampleInterval) -> Option<(i64, i64)> {
    let ms = interval.milliseconds(RATE).ok()?;
    // The full u64 sample clock at 24 kHz fits in signed milliseconds.
    (ms.start < ms.end).then_some((ms.start as i64, ms.end as i64))
}
