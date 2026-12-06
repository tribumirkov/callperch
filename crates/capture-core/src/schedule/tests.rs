use super::*;

const MINUTE: i64 = 60_000;
const NOW: UtcMillis = UtcMillis(0);

fn request(join_at: i64, join_by: Option<i64>, stop_at: i64) -> ScheduleRequest {
    ScheduleRequest {
        join_at: UtcMillis(join_at),
        join_by: join_by.map(UtcMillis),
        stop_at: UtcMillis(stop_at),
    }
}

#[test]
fn defaults_and_clamping() {
    let policy = SchedulePolicy::default();
    assert_eq!(
        policy,
        SchedulePolicy {
            default_admission_ms: 5 * MINUTE,
            max_admission_ms: 10 * MINUTE,
            future_horizon_ms: 7 * 24 * 60 * MINUTE,
            max_meeting_ms: 45 * MINUTE,
            finalization_ms: 120_000,
            teardown_ms: 30_000,
        }
    );

    let normal = policy.resolve(request(0, None, 6 * MINUTE)).unwrap();
    assert_eq!(normal.join_by(), UtcMillis(5 * MINUTE));
    let clamped = policy.resolve(request(0, None, 3 * MINUTE)).unwrap();
    assert_eq!(clamped.join_by(), UtcMillis(3 * MINUTE - 1));
    let shortest = policy.resolve(request(-2, None, 0)).unwrap();
    assert_eq!(shortest.join_by(), UtcMillis(-1));
}

#[test]
fn saved_policy_resolves_equivalent_retries_after_expiration() {
    let saved = SchedulePolicy::default();
    let current = SchedulePolicy {
        default_admission_ms: 4 * MINUTE,
        ..saved
    };
    let omitted = request(0, None, 6 * MINUTE);
    let explicit = request(0, Some(5 * MINUTE), 6 * MINUTE);
    let accepted = saved.validate_fresh(omitted, NOW).unwrap().0;
    let later = UtcMillis(7 * MINUTE);

    assert_eq!(saved.resolve(explicit), Ok(accepted));
    assert_ne!(current.resolve(omitted), Ok(accepted));
    assert_eq!(
        saved.validate_fresh(explicit, later),
        Err(ScheduleError::AdmissionExpired)
    );
    assert_eq!(
        saved.resolve(request(0, None, 3 * MINUTE)),
        saved.resolve(request(0, Some(3 * MINUTE - 1), 3 * MINUTE))
    );
}

#[test]
fn eligibility_and_fresh_acceptance_use_exclusive_admission_deadline() {
    let policy = SchedulePolicy::default();
    let input = request(-10, Some(-5), 10);
    let schedule = policy.resolve(input).unwrap();
    for (now, eligibility) in [
        (-11, JoinEligibility::TooEarly),
        (-10, JoinEligibility::Eligible),
        (-6, JoinEligibility::Eligible),
        (-5, JoinEligibility::Expired),
        (-4, JoinEligibility::Expired),
    ] {
        let now = UtcMillis(now);
        assert_eq!(schedule.eligibility(now), eligibility);
        if eligibility == JoinEligibility::Expired {
            assert_eq!(
                policy.validate_fresh(input, now),
                Err(ScheduleError::AdmissionExpired)
            );
        } else {
            assert_eq!(policy.validate_fresh(input, now).unwrap().0, schedule);
        }
    }
}

#[test]
fn fresh_limits_are_inclusive() {
    let policy = SchedulePolicy::default();
    let horizon = policy.future_horizon_ms;
    let admission = policy.max_admission_ms;
    let meeting = policy.max_meeting_ms;
    assert!(
        policy
            .validate_fresh(
                request(horizon, Some(horizon + admission), horizon + meeting),
                NOW
            )
            .is_ok()
    );
    for (input, error) in [
        (
            request(horizon + 1, None, horizon + meeting),
            ScheduleError::BeyondHorizon,
        ),
        (
            request(0, Some(admission + 1), meeting),
            ScheduleError::AdmissionWindowTooLong,
        ),
        (request(0, None, meeting + 1), ScheduleError::MeetingTooLong),
    ] {
        assert!(policy.resolve(input).is_ok());
        assert_eq!(policy.validate_fresh(input, NOW), Err(error));
    }
}

#[test]
fn reservations_use_the_larger_allowance_and_allow_adjacency() {
    let defaults = SchedulePolicy::default();
    let input = request(-1, None, 10);
    let (schedule, first) = defaults.validate_fresh(input, NOW).unwrap();
    assert_eq!(first.start(), schedule.join_at());
    assert_eq!(first.end(), UtcMillis(schedule.stop_at().0 + 120_000));
    let teardown_dominates = SchedulePolicy {
        teardown_ms: 150_000,
        ..defaults
    };
    let (_, longer) = teardown_dominates.validate_fresh(input, NOW).unwrap();
    assert_eq!(longer.end(), UtcMillis(150_010));

    let end = first.end().0;
    let (_, adjacent) = defaults
        .validate_fresh(request(end, None, end + 2), NOW)
        .unwrap();
    let (_, overlapping) = defaults
        .validate_fresh(request(end - 1, None, end + 2), NOW)
        .unwrap();
    assert!(!first.overlaps(adjacent));
    assert!(!adjacent.overlaps(first));
    assert!(first.overlaps(overlapping));
    assert!(overlapping.overlaps(first));
    assert!(first.overlaps(first));
}

#[test]
fn rejects_invalid_order_and_policy() {
    let defaults = SchedulePolicy::default();
    for input in [
        request(0, None, 0),
        request(0, None, 1),
        request(0, Some(0), 2),
        request(0, Some(2), 2),
        request(0, Some(3), 2),
        request(0, Some(1), -1),
    ] {
        assert_eq!(defaults.resolve(input), Err(ScheduleError::InvalidOrder));
    }
    for policy in [
        SchedulePolicy {
            default_admission_ms: 0,
            ..defaults
        },
        SchedulePolicy {
            max_admission_ms: 1,
            ..defaults
        },
        SchedulePolicy {
            future_horizon_ms: -1,
            ..defaults
        },
        SchedulePolicy {
            max_meeting_ms: 1,
            ..defaults
        },
        SchedulePolicy {
            finalization_ms: -1,
            ..defaults
        },
        SchedulePolicy {
            teardown_ms: 0,
            ..defaults
        },
    ] {
        assert_eq!(policy.validate(), Err(ScheduleError::InvalidPolicy));
        assert_eq!(
            policy.resolve(request(0, None, 2)),
            Err(ScheduleError::InvalidPolicy)
        );
    }
}

#[test]
fn handles_extreme_timestamps_with_checked_arithmetic() {
    let policy = SchedulePolicy::default();
    let low = i64::MIN;
    let high = i64::MAX;
    let (schedule, _) = policy
        .validate_fresh(request(low, None, low + 2), UtcMillis(low))
        .unwrap();
    assert_eq!(schedule.join_by(), UtcMillis(low + 1));

    assert_eq!(
        policy
            .resolve(request(high - 2, None, high))
            .unwrap()
            .join_by(),
        UtcMillis(high - 1)
    );
    for (input, now) in [
        (request(high - 2, Some(high - 1), high), high - 2),
        (request(high - 2, Some(high - 1), high), low),
        (request(low, Some(0), 1), low),
        (request(low, Some(low + 1), 0), low),
    ] {
        assert!(policy.resolve(input).is_ok());
        assert_eq!(
            policy.validate_fresh(input, UtcMillis(now)),
            Err(ScheduleError::TimestampOverflow)
        );
    }

    let stop = high - policy.finalization_ms;
    let explicit = policy
        .validate_fresh(request(stop - 2, Some(stop - 1), stop), UtcMillis(stop - 2))
        .unwrap();
    let omitted = policy
        .validate_fresh(request(stop - 2, None, stop), UtcMillis(stop - 2))
        .unwrap();
    assert_eq!(omitted, explicit);
    assert_eq!(omitted.1.end(), UtcMillis(high));
}
