//! Text-free capture ID retention. The accepted deadline is defined in v7.sql.

use capture_core::schedule::{SchedulePolicy, UtcMillis};
use rusqlite::{Connection, TransactionBehavior, params};

use super::{CaptureId, Journal, JournalError};

const MIN_RETRY_MS: i128 = 30 * 24 * 60 * 60 * 1_000;
const SWEEP_BATCH: i64 = 64;
const ID_CAPACITY: i64 = 10_000;

fn revoke_window(policy: SchedulePolicy) -> i128 {
    MIN_RETRY_MS.max(i128::from(policy.future_horizon_ms) + i128::from(policy.max_admission_ms))
}

fn revoke_deadline(now: UtcMillis, policy: SchedulePolicy) -> Option<i64> {
    (i128::from(now.0) + revoke_window(policy)).try_into().ok()
}

pub(super) fn accepted_full(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM captures WHERE state <> 'revoked' LIMIT 1 OFFSET ?1)",
        [ID_CAPACITY - 1],
        |row| row.get(0),
    )
}

pub(super) fn insert_revoke(
    db: &Connection,
    id: CaptureId,
    now: UtcMillis,
    policy: SchedulePolicy,
) -> rusqlite::Result<bool> {
    let full = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM captures WHERE state = 'revoked' LIMIT 1 OFFSET ?1)",
        [ID_CAPACITY - 1],
        |row| row.get::<_, bool>(0),
    )?;
    if full {
        return Ok(false);
    }
    db.execute(
        "INSERT INTO captures (id, state, revoked_at, revoke_retire_at)
         VALUES (?1, 'revoked', ?2, ?3)",
        params![id.0, now.0, revoke_deadline(now, policy)],
    )?;
    Ok(true)
}

pub(super) fn renew_revoke(
    db: &Connection,
    id: CaptureId,
    now: UtcMillis,
    policy: SchedulePolicy,
) -> rusqlite::Result<()> {
    // Once dated, NULL denotes overflow. SQLite max preserves that NULL.
    db.execute(
        "UPDATE captures SET
            revoke_retire_at = CASE WHEN revoked_at IS NULL THEN ?3
                                    ELSE max(revoke_retire_at, ?3) END,
            revoked_at = max(coalesce(revoked_at, ?2), ?2)
         WHERE id = ?1",
        params![id.0, now.0, revoke_deadline(now, policy)],
    )?;
    Ok(())
}

impl Journal {
    /// Retires one batch of each marker kind and starts the clock on one
    /// batch of historical revocations. Each decision shares the HTTP write lock.
    pub fn sweep_ids(
        &mut self,
        clock: impl FnOnce() -> UtcMillis,
        policy: SchedulePolicy,
    ) -> Result<usize, JournalError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = clock();
        let accepted = tx.execute(
            "DELETE FROM captures WHERE id IN (
                SELECT id FROM captures
                WHERE state NOT IN ('queued', 'revoked') AND transcript_expires_at IS NULL
                    AND accepted_retire_at <= ?1
                    AND id NOT IN (SELECT capture_id FROM active_claim)
                ORDER BY accepted_retire_at, id LIMIT ?2
            )",
            params![now.0, SWEEP_BATCH],
        )?;
        let revoked = if let Ok(cutoff) = i64::try_from(i128::from(now.0) - revoke_window(policy)) {
            tx.execute(
                "DELETE FROM captures WHERE id IN (
                    SELECT id FROM captures WHERE state = 'revoked'
                        AND revoke_retire_at <= ?1 AND revoked_at <= ?2
                    ORDER BY revoke_retire_at, id LIMIT ?3
                )",
                params![now.0, cutoff, SWEEP_BATCH],
            )?
        } else {
            0
        };
        tx.execute(
            "UPDATE captures SET revoked_at = ?1, revoke_retire_at = ?2 WHERE id IN (
                SELECT id FROM captures WHERE state = 'revoked' AND revoked_at IS NULL
                ORDER BY id LIMIT ?3
            )",
            params![now.0, revoke_deadline(now, policy), SWEEP_BATCH],
        )?;
        tx.commit()?;
        Ok(accepted + revoked)
    }
}
