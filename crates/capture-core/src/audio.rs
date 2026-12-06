//! Capture-relative audio positions and conservative speaker alignment.

use std::{fmt, num::NonZeroU32, ops::Range};

/// A nonempty half-open interval on a single capture's sample clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SampleInterval {
    start: u64,
    end: u64,
}

impl SampleInterval {
    pub fn new(start: u64, end: u64) -> Result<Self, TimelineError> {
        if start >= end {
            return Err(TimelineError::InvalidInterval);
        }
        Ok(Self { start, end })
    }

    pub fn samples(self) -> Range<u64> {
        self.start..self.end
    }

    /// Floors both endpoints using the same clock. A submillisecond interval
    /// can project to an empty range. Keep the original samples for alignment.
    pub fn milliseconds(self, rate: NonZeroU32) -> Result<Range<u64>, TimelineError> {
        Ok(milliseconds(self.start, rate)?..milliseconds(self.end, rate)?)
    }
}

fn milliseconds(sample: u64, rate: NonZeroU32) -> Result<u64, TimelineError> {
    let ms = u128::from(sample) * 1_000 / u128::from(rate.get());
    u64::try_from(ms).map_err(|_| TimelineError::OffsetOverflow)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimelineError {
    InvalidInterval,
    OffsetOverflow,
    OutOfOrder,
    BeyondLimit,
}

/// Tracks chunks at a fixed source rate, starting at capture sample zero.
#[derive(Debug)]
pub struct AudioTimeline {
    rate: NonZeroU32,
    limit: u64,
    next_sample: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AcceptedChunk {
    pub audio: SampleInterval,
    pub missing_before: Option<SampleInterval>,
}

impl AudioTimeline {
    /// The caller sets the maximum exclusive endpoint from its capture budget.
    pub fn new(rate: NonZeroU32, limit: u64) -> Result<Self, TimelineError> {
        SampleInterval::new(0, limit)?.milliseconds(rate)?;
        Ok(Self {
            rate,
            limit,
            next_sample: 0,
        })
    }

    pub fn rate(&self) -> NonZeroU32 {
        self.rate
    }

    /// Advance across a known loss, including a loss at the end of a batch.
    pub fn skip_to(&mut self, end: u64) -> Result<Option<SampleInterval>, TimelineError> {
        if end < self.next_sample {
            return Err(TimelineError::OutOfOrder);
        }
        if end > self.limit {
            return Err(TimelineError::BeyondLimit);
        }
        let missing = SampleInterval::new(self.next_sample, end).ok();
        self.next_sample = end;
        Ok(missing)
    }

    /// Accepts a chunk's source offset and sample count. Rejected chunks
    /// leave the cursor in place. A forward jump reports the skipped samples.
    pub fn push(&mut self, start: u64, count: u64) -> Result<AcceptedChunk, TimelineError> {
        let end = start
            .checked_add(count)
            .ok_or(TimelineError::OffsetOverflow)?;
        let audio = SampleInterval::new(start, end)?;
        if start < self.next_sample {
            return Err(TimelineError::OutOfOrder);
        }
        if end > self.limit {
            return Err(TimelineError::BeyondLimit);
        }
        let missing_before = SampleInterval::new(self.next_sample, start).ok();
        self.next_sample = end;
        Ok(AcceptedChunk {
            audio,
            missing_before,
        })
    }
}

/// The adapter supplies a stable ID scoped to this capture and a visible name
/// when available. Equal display names may belong to different participants.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Participant<'a> {
    pub id: &'a str,
    pub display_name: Option<&'a str>,
}

impl fmt::Debug for Participant<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("Participant").finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpeakerEvidence<'a> {
    Identified(Participant<'a>),
    /// Identity is unsafe to infer, for example when a device is shared.
    Ambiguous,
}

/// An independently established evidence window in the capture's sample clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpeakerWindow<'a> {
    pub interval: SampleInterval,
    pub evidence: SpeakerEvidence<'a>,
}

/// Returns a speaker only if identified evidence covers the entire audio turn
/// and all intersecting windows agree on identity. Differing or withheld names
/// suppress the display name. Evidence may arrive in any order.
///
/// Callers supply windows already aligned to the same capture and sample clock.
/// Use turns containing contiguous captured audio. The turn boundaries come
/// from the audio, independently of speaker observations.
pub fn attribute_speaker<'a>(
    turn: SampleInterval,
    windows: &[SpeakerWindow<'a>],
) -> Option<Participant<'a>> {
    let mut participant: Option<Participant<'a>> = None;
    let mut coverage = Vec::new();
    for window in windows {
        let start = window.interval.start.max(turn.start);
        let end = window.interval.end.min(turn.end);
        if start >= end {
            continue;
        }
        let SpeakerEvidence::Identified(current) = window.evidence else {
            return None;
        };
        if current.id.is_empty() {
            return None;
        }
        if let Some(previous) = &mut participant {
            if previous.id != current.id {
                return None;
            }
            if previous.display_name != current.display_name {
                previous.display_name = None;
            }
        } else {
            participant = Some(current);
        }
        coverage.push((start, end));
    }

    coverage.sort_unstable();
    let mut covered_until = turn.start;
    for (start, end) in coverage {
        if start > covered_until {
            return None;
        }
        covered_until = covered_until.max(end);
    }
    if covered_until == turn.end {
        participant
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
