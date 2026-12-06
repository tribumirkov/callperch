use super::*;

fn interval(start: u64, end: u64) -> SampleInterval {
    SampleInterval::new(start, end).unwrap()
}

fn rate(hz: u32) -> NonZeroU32 {
    NonZeroU32::new(hz).unwrap()
}

#[test]
fn rejects_empty_and_reversed_intervals() {
    assert_eq!(
        SampleInterval::new(1, 1),
        Err(TimelineError::InvalidInterval)
    );
    assert_eq!(
        SampleInterval::new(2, 1),
        Err(TimelineError::InvalidInterval)
    );
}

#[test]
fn floors_endpoints_with_shared_boundaries_and_no_minimum_duration() {
    let hz = rate(44_100);
    assert_eq!(interval(0, 44).milliseconds(hz), Ok(0..0));
    assert_eq!(interval(44, 89).milliseconds(hz), Ok(0..2));
    assert_eq!(interval(89, 133).milliseconds(hz), Ok(2..3));
}

#[test]
fn conversion_checks_the_result_without_overflowing_the_product() {
    assert_eq!(
        interval(u64::MAX - 1, u64::MAX).milliseconds(rate(1_000)),
        Ok(u64::MAX - 1..u64::MAX),
    );
    assert_eq!(
        interval(0, u64::MAX).milliseconds(rate(999)),
        Err(TimelineError::OffsetOverflow),
    );
    assert_eq!(
        AudioTimeline::new(rate(999), u64::MAX).unwrap_err(),
        TimelineError::OffsetOverflow,
    );
    assert_eq!(
        AudioTimeline::new(rate(48_000), 0).unwrap_err(),
        TimelineError::InvalidInterval,
    );
}

#[test]
fn reports_initial_and_midstream_drops_and_preserves_cursor_on_rejection() {
    let mut timeline = AudioTimeline::new(rate(48_000), 100).unwrap();
    assert_eq!(timeline.rate(), rate(48_000));
    assert_eq!(
        timeline.push(5, 10),
        Ok(AcceptedChunk {
            audio: interval(5, 15),
            missing_before: Some(interval(0, 5)),
        }),
    );
    assert_eq!(timeline.push(5, 10), Err(TimelineError::OutOfOrder));
    assert_eq!(timeline.push(14, 2), Err(TimelineError::OutOfOrder));
    assert_eq!(timeline.push(15, 0), Err(TimelineError::InvalidInterval));
    assert_eq!(
        timeline.push(u64::MAX, 1),
        Err(TimelineError::OffsetOverflow)
    );
    assert_eq!(
        timeline.push(u64::MAX - 1, 1),
        Err(TimelineError::BeyondLimit)
    );
    assert_eq!(timeline.push(90, 11), Err(TimelineError::BeyondLimit));
    assert_eq!(
        timeline.push(15, 5),
        Ok(AcceptedChunk {
            audio: interval(15, 20),
            missing_before: None,
        }),
    );
    assert_eq!(
        timeline.push(25, 75),
        Ok(AcceptedChunk {
            audio: interval(25, 100),
            missing_before: Some(interval(20, 25)),
        }),
    );
    assert_eq!(timeline.push(100, 1), Err(TimelineError::BeyondLimit));
}

const FIRST: Participant<'static> = Participant {
    id: "p1",
    display_name: Some("Alex"),
};
const SECOND: Participant<'static> = Participant {
    id: "p2",
    display_name: Some("Alex"),
};

fn identified(start: u64, end: u64, participant: Participant<'_>) -> SpeakerWindow<'_> {
    SpeakerWindow {
        interval: interval(start, end),
        evidence: SpeakerEvidence::Identified(participant),
    }
}

#[test]
fn aligns_separate_repeated_turns_and_quick_handoffs_by_interval_and_id() {
    let windows = [
        identified(20, 30, FIRST),
        identified(10, 20, SECOND),
        identified(0, 10, FIRST),
    ];
    assert_eq!(attribute_speaker(interval(0, 10), &windows), Some(FIRST));
    assert_eq!(attribute_speaker(interval(10, 20), &windows), Some(SECOND));
    assert_eq!(attribute_speaker(interval(20, 30), &windows), Some(FIRST));
    assert_eq!(attribute_speaker(interval(9, 11), &windows), None);
}

#[test]
fn requires_full_coverage_but_accepts_compatible_overlapping_windows_in_any_order() {
    let windows = [
        identified(14, 30, FIRST),
        identified(11, 15, FIRST),
        identified(0, 11, FIRST),
    ];
    let turn = interval(10, 20);
    assert_eq!(attribute_speaker(turn, &windows), Some(FIRST));
    assert_eq!(attribute_speaker(turn, &windows[..1]), None);
    assert_eq!(attribute_speaker(turn, &[windows[0], windows[2]]), None);
    assert_eq!(attribute_speaker(turn, &windows[1..]), None);
    assert_eq!(attribute_speaker(turn, &[]), None);
}

#[test]
fn any_intersecting_conflict_or_ambiguity_vetoes_attribution() {
    let turn = interval(10, 20);
    let primary = identified(0, 30, FIRST);
    assert_eq!(
        attribute_speaker(turn, &[primary, identified(19, 20, SECOND)]),
        None
    );
    let shared_device = SpeakerWindow {
        interval: interval(19, 21),
        evidence: SpeakerEvidence::Ambiguous,
    };
    assert_eq!(attribute_speaker(turn, &[primary, shared_device]), None);
    assert_eq!(
        attribute_speaker(interval(10, 19), &[primary, shared_device]),
        Some(FIRST)
    );
}

#[test]
fn preserves_identity_without_reconstructing_a_withheld_or_conflicting_name() {
    let turn = interval(10, 20);
    let unnamed = Participant {
        display_name: None,
        ..FIRST
    };
    let renamed = Participant {
        display_name: Some("New name"),
        ..FIRST
    };
    for participant in [unnamed, renamed] {
        let windows = [identified(10, 15, FIRST), identified(15, 20, participant)];
        assert_eq!(attribute_speaker(turn, &windows), Some(unnamed));
    }
    let empty_id = Participant { id: "", ..FIRST };
    assert_eq!(
        attribute_speaker(turn, &[identified(10, 20, empty_id)]),
        None
    );
}
