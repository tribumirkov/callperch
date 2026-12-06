//! UTC scheduling decisions for one capture and its reservation.

/// A normalized UTC instant in whole milliseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct UtcMillis(pub i64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScheduleRequest {
    pub join_at: UtcMillis,
    pub join_by: Option<UtcMillis>,
    pub stop_at: UtcMillis,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SchedulePolicy {
    pub default_admission_ms: i64,
    pub max_admission_ms: i64,
    pub future_horizon_ms: i64,
    pub max_meeting_ms: i64,
    pub finalization_ms: i64,
    pub teardown_ms: i64,
}

impl Default for SchedulePolicy {
    fn default() -> Self {
        const SECOND: i64 = 1_000;
        const MINUTE: i64 = 60 * SECOND;
        Self {
            default_admission_ms: 5 * MINUTE,
            max_admission_ms: 10 * MINUTE,
            future_horizon_ms: 7 * 24 * 60 * MINUTE,
            max_meeting_ms: 45 * MINUTE,
            finalization_ms: 120 * SECOND,
            teardown_ms: 30 * SECOND,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScheduleError {
    InvalidPolicy,
    InvalidOrder,
    TimestampOverflow,
    AdmissionWindowTooLong,
    MeetingTooLong,
    BeyondHorizon,
    AdmissionExpired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JoinEligibility {
    TooEarly,
    Eligible,
    Expired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Schedule {
    join_at: UtcMillis,
    join_by: UtcMillis,
    stop_at: UtcMillis,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reservation {
    start: UtcMillis,
    end: UtcMillis,
}

impl SchedulePolicy {
    pub fn validate(self) -> Result<(), ScheduleError> {
        if self.default_admission_ms <= 0
            || self.max_admission_ms < self.default_admission_ms
            || self.future_horizon_ms <= 0
            || self.max_meeting_ms < 2
            || self.finalization_ms <= 0
            || self.teardown_ms <= 0
        {
            return Err(ScheduleError::InvalidPolicy);
        }
        Ok(())
    }

    /// Resolve request identity using the policy saved at original acceptance for retries.
    pub fn resolve(self, request: ScheduleRequest) -> Result<Schedule, ScheduleError> {
        self.validate()?;
        let ScheduleRequest {
            join_at,
            join_by,
            stop_at,
        } = request;
        if join_at >= stop_at {
            return Err(ScheduleError::InvalidOrder);
        }
        let join_by = match join_by {
            Some(join_by) => join_by,
            None => {
                // An out-of-range default is later than the stop-time clamp.
                let default = UtcMillis(join_at.0.saturating_add(self.default_admission_ms));
                default.min(stop_at.checked_add(-1)?)
            }
        };
        if join_at >= join_by || join_by >= stop_at {
            return Err(ScheduleError::InvalidOrder);
        }
        Ok(Schedule {
            join_at,
            join_by,
            stop_at,
        })
    }

    /// Validate a new request and compute the reservation to use for conflict checks.
    pub fn validate_fresh(
        self,
        request: ScheduleRequest,
        now: UtcMillis,
    ) -> Result<(Schedule, Reservation), ScheduleError> {
        let schedule = self.resolve(request)?;
        if schedule.eligibility(now) == JoinEligibility::Expired {
            return Err(ScheduleError::AdmissionExpired);
        }
        if schedule.join_at > now && schedule.join_at.elapsed_since(now)? > self.future_horizon_ms {
            return Err(ScheduleError::BeyondHorizon);
        }
        if schedule.join_by.elapsed_since(schedule.join_at)? > self.max_admission_ms {
            return Err(ScheduleError::AdmissionWindowTooLong);
        }
        if schedule.stop_at.elapsed_since(schedule.join_at)? > self.max_meeting_ms {
            return Err(ScheduleError::MeetingTooLong);
        }
        let reservation = Reservation {
            start: schedule.join_at,
            end: schedule
                .stop_at
                .checked_add(self.finalization_ms.max(self.teardown_ms))?,
        };
        Ok((schedule, reservation))
    }
}

impl Schedule {
    pub fn join_at(self) -> UtcMillis {
        self.join_at
    }

    pub fn join_by(self) -> UtcMillis {
        self.join_by
    }

    pub fn stop_at(self) -> UtcMillis {
        self.stop_at
    }

    pub fn eligibility(self, now: UtcMillis) -> JoinEligibility {
        if now < self.join_at {
            JoinEligibility::TooEarly
        } else if now < self.join_by {
            JoinEligibility::Eligible
        } else {
            JoinEligibility::Expired
        }
    }
}

impl Reservation {
    pub fn start(self) -> UtcMillis {
        self.start
    }

    pub fn end(self) -> UtcMillis {
        self.end
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

impl UtcMillis {
    fn checked_add(self, milliseconds: i64) -> Result<Self, ScheduleError> {
        self.0
            .checked_add(milliseconds)
            .map(Self)
            .ok_or(ScheduleError::TimestampOverflow)
    }

    fn elapsed_since(self, earlier: Self) -> Result<i64, ScheduleError> {
        self.0
            .checked_sub(earlier.0)
            .ok_or(ScheduleError::TimestampOverflow)
    }
}

#[cfg(test)]
mod tests;
