//! Stopped services (ADR-0077 §1, docs/architecture.md §5.6): the mark that keeps a service the
//! operator stopped stopped until Start, with when and by whom, and the state of its one 24 h
//! reminder (ADR-0077 §6).
//!
//! The mark is a row of its own, keyed by (stack, service) and hanging off the service's pointer
//! row: the commit point rewrites the pointer in place and leaves the mark alone, and the mark
//! goes when the pointer does (a commit that removes the service, or the stack's removal). Each
//! write that an event describes records it in the same transaction.

use sqlx::SqliteConnection;

use super::{Event, NewEvent, Result, Store, StoreError, Timestamp};

/// A service the operator stopped: its stopped mark (ADR-0077 §1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoppedService {
    pub stack: String,
    pub service: String,
    /// When it was stopped. A deployment while it is stopped does not move it.
    pub stopped_at: Timestamp,
    /// The GitHub login of the operator who stopped it, if the action had one.
    pub stopped_by: Option<String>,
    /// When the notifier recorded its 24 h reminder, if it has (ADR-0077 §6).
    pub reminded_at: Option<Timestamp>,
}

impl Store {
    /// Marks `services` of `stack` stopped by `by` (a GitHub login), all as of now, and records
    /// `event` (the `service_stopped` event that lists them) in the same transaction: both are
    /// stored or neither is. A service that is already marked keeps its mark as it is, with its
    /// first `stopped_at` and its `reminded_at`.
    ///
    /// Only a deployed service can be stopped: a service without a current pointer is
    /// [`StoreError::NotDeployed`], and then nothing is stored.
    pub async fn mark_stopped_recorded(
        &self,
        stack: &str,
        services: &[String],
        by: Option<&str>,
        event: &NewEvent,
    ) -> Result<Event> {
        self.mark_stopped_at(stack, services, by, event, Timestamp::now())
            .await
    }

    /// [`mark_stopped_recorded`](Self::mark_stopped_recorded) as of `at`; for tests, which
    /// need to place a stop in time.
    pub(crate) async fn mark_stopped_at(
        &self,
        stack: &str,
        services: &[String],
        by: Option<&str>,
        event: &NewEvent,
        at: Timestamp,
    ) -> Result<Event> {
        let mut tx = self.begin().await?;
        for service in services {
            Self::mark_stopped_in(&mut tx, stack, service, by, at).await?;
        }
        let recorded = Self::insert_event(&mut tx, event, at).await?;
        tx.commit().await?;
        Ok(recorded)
    }

    /// Marks one service on `conn`, inside the caller's transaction.
    async fn mark_stopped_in(
        conn: &mut SqliteConnection,
        stack: &str,
        service: &str,
        by: Option<&str>,
        at: Timestamp,
    ) -> Result<()> {
        let done = sqlx::query!(
            "INSERT INTO stopped_services (stack, service, stopped_at, stopped_by)
             SELECT stack, name, ?, ? FROM services WHERE stack = ? AND name = ?
             ON CONFLICT (stack, service) DO NOTHING",
            at,
            by,
            stack,
            service,
        )
        .execute(&mut *conn)
        .await?;
        if done.rows_affected() == 0 {
            // Either already marked, which is fine, or there is no pointer to mark.
            let deployed = sqlx::query_scalar!(
                r#"SELECT 1 AS "deployed!: i64" FROM services WHERE stack = ? AND name = ?"#,
                stack,
                service,
            )
            .fetch_optional(&mut *conn)
            .await?
            .is_some();
            if !deployed {
                return Err(StoreError::NotDeployed {
                    stack: stack.to_owned(),
                    service: service.to_owned(),
                });
            }
        }
        Ok(())
    }

    /// Clears the stopped mark of `service` of `stack` (Start). Deleting the row also cancels
    /// its pending reminder; a later stop is a new mark and a new 24 hours. Returns whether the
    /// service was marked.
    ///
    /// Start deletes the mark before it starts the container and records its `service_started`
    /// event only after the health check, with its outcome (ADR-0077 §3), so the two are not
    /// one transaction: a crash in between leaves the mark cleared and no event, and the
    /// reconciler keeps the service running.
    pub async fn clear_stopped(&self, stack: &str, service: &str) -> Result<bool> {
        let done = sqlx::query!(
            "DELETE FROM stopped_services WHERE stack = ? AND service = ?",
            stack,
            service,
        )
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// The stopped services of `stack`, by name.
    pub async fn stopped_services(&self, stack: &str) -> Result<Vec<StoppedService>> {
        Ok(sqlx::query_as!(
            StoppedService,
            r#"SELECT stack, service, stopped_at AS "stopped_at: Timestamp", stopped_by,
                      reminded_at AS "reminded_at: Timestamp"
               FROM stopped_services WHERE stack = ? ORDER BY service"#,
            stack,
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The marks of every stack stopped before `before` and not reminded yet: the reminders
    /// that are due (ADR-0077 §6), oldest first.
    pub async fn stopped_reminders_due(&self, before: Timestamp) -> Result<Vec<StoppedService>> {
        Ok(sqlx::query_as!(
            StoppedService,
            r#"SELECT stack, service, stopped_at AS "stopped_at: Timestamp", stopped_by,
                      reminded_at AS "reminded_at: Timestamp"
               FROM stopped_services
               WHERE stopped_at < ? AND reminded_at IS NULL
               ORDER BY stopped_at, stack, service"#,
            before,
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Sets the `reminded_at` of `mark` (as [`stopped_reminders_due`] returned it) and records
    /// `event` (its `service_still_stopped` reminder) in the same transaction, so a crash can
    /// neither lose the reminder nor record it twice. `None`, with nothing recorded, when the
    /// mark is no longer due: it was reminded already, or cleared, or cleared and set again
    /// since (a new `stopped_at`, a new 24 hours).
    ///
    /// [`stopped_reminders_due`]: Self::stopped_reminders_due
    pub async fn remind_stopped_recorded(
        &self,
        mark: &StoppedService,
        event: &NewEvent,
    ) -> Result<Option<Event>> {
        let now = Timestamp::now();
        let mut tx = self.begin().await?;
        let done = sqlx::query!(
            "UPDATE stopped_services SET reminded_at = ?
             WHERE stack = ? AND service = ? AND stopped_at = ? AND reminded_at IS NULL",
            now,
            mark.stack,
            mark.service,
            mark.stopped_at,
        )
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Ok(None);
        }
        let recorded = Self::insert_event(&mut tx, event, now).await?;
        tx.commit().await?;
        Ok(Some(recorded))
    }

    /// Sets `reminded_at` without an event on every mark stopped before `before` and not
    /// reminded yet: when notifications are switched on, a reminder that fell due while they
    /// were off is not sent late (ADR-0077 §6, ADR-0058 §6). Returns how many.
    pub async fn skip_stopped_reminders(&self, before: Timestamp) -> Result<u64> {
        let mut conn = self.pool.acquire().await?;
        Self::skip_stopped_reminders_in(&mut conn, before, Timestamp::now()).await
    }

    /// [`skip_stopped_reminders`](Self::skip_stopped_reminders) on `conn`, marking them
    /// reminded at `now`: switching notifications on does it in its own transaction.
    pub(super) async fn skip_stopped_reminders_in(
        conn: &mut SqliteConnection,
        before: Timestamp,
        now: Timestamp,
    ) -> Result<u64> {
        let done = sqlx::query!(
            "UPDATE stopped_services SET reminded_at = ?
             WHERE stopped_at < ? AND reminded_at IS NULL",
            now,
            before,
        )
        .execute(&mut *conn)
        .await?;
        Ok(done.rows_affected())
    }
}
