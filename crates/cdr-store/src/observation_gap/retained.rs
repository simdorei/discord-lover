//! A bounded selection is a read-only claim until the resident actually returns a page.
use super::{
    COLUMNS, Connection, Gap, OptionalExtension, Path, Result, Scope, TransactionBehavior, invalid,
    ledger, open_initialized, params, read_gap, save, scope_verified_in,
};

type Position = (i64, i64);

#[derive(Debug)]
pub struct RetainedPage {
    original: Gap,
    before: Position,
    cycle: Position,
    after: i64,
}

impl RetainedPage {
    #[must_use]
    pub fn gap(&self) -> &Gap {
        &self.original
    }
    #[must_use]
    pub fn after(&self) -> i64 {
        self.after
    }
}

#[derive(Debug)]
pub enum WindowPoll {
    /// A concurrent consumer discovered a newer head. Capture a fresh window.
    Advanced,
    /// No replayable interval. Only positive proof can qualify the prefix for reconciliation.
    Quiet {
        verified: bool,
    },
    Page(RetainedPage),
}

pub(super) fn position(db: &Connection, scope: &Scope) -> Result<Option<Position>> {
    Ok(db
        .query_row(
            "SELECT scan_after,cycle_upper FROM cdr_observation_streams
         WHERE owner_id=?1 AND generation=?2 AND active=1",
            params![scope.owner_id, scope.generation],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

pub(super) fn select(
    db: &Connection,
    scope: &Scope,
    before: Position,
    first: i64,
) -> Result<(Option<Gap>, Position)> {
    let mut stmt = db.prepare(&format!(
        "SELECT {COLUMNS} FROM cdr_observation_gaps
         WHERE owner_id=?1 AND generation=?2 AND state='Open' AND first_seq>0
         AND gap_id>?3 AND gap_id<=?4 AND last_seq>=?5 ORDER BY gap_id LIMIT 1"
    ))?;
    let mut find = |(after, upper): Position| {
        stmt.query_row(
            params![scope.owner_id, scope.generation, after, upper, first],
            Gap::read,
        )
        .optional()
    };
    if let Some(gap) = find(before)? {
        return Ok((Some(gap), before));
    }
    let last = db.query_row(
        "SELECT COALESCE(MAX(gap_id),0) FROM cdr_observation_gaps WHERE owner_id=?1 AND generation=?2",
        params![scope.owner_id,scope.generation],|r|r.get(0))?;
    let cycle = (0, last);
    Ok((if before == cycle { None } else { find(cycle)? }, cycle))
}

pub(super) fn move_cycle(
    db: &Connection,
    scope: &Scope,
    before: Position,
    next: Position,
) -> Result<()> {
    if before != next
        && db.execute(
            "UPDATE cdr_observation_streams SET scan_after=?3,cycle_upper=?4
         WHERE owner_id=?1 AND generation=?2 AND active=1 AND scan_after=?5 AND cycle_upper=?6",
            params![
                scope.owner_id,
                scope.generation,
                next.0,
                next.1,
                before.0,
                before.1
            ],
        )? != 1
    {
        return Err(invalid("observation cycle CAS lost"));
    }
    Ok(())
}

/// The lower bound only restricts page selection, never the evidence required for release.
pub fn poll_retained(path: &Path, scope: &Scope, first: i64, upper: i64) -> Result<WindowPoll> {
    if !(0..i64::MAX).contains(&upper) || !(1..=upper + 1).contains(&first) {
        return Err(invalid("invalid retained observation window"));
    }
    let mut db = open_initialized(path)?;
    let mut snapshot = db.transaction()?;
    if ledger::seen_seq(&snapshot, scope)? < upper {
        snapshot.commit()?;
        // Discovery commits independently of subsequent page decoding or proof failures.
        ledger::discover_new(&mut db, scope, upper)?;
        snapshot = db.transaction()?;
    }
    if ledger::seen_seq(&snapshot, scope)? != upper {
        return Ok(WindowPoll::Advanced);
    }
    let before =
        position(&snapshot, scope)?.ok_or_else(|| invalid("inactive observation stream"))?;
    let (found, cycle) = select(&snapshot, scope, before, first)?;
    let result = if let Some(gap) = found {
        if gap.first > gap.last
            || gap.last > upper
            || gap.cursor < gap.first - 1
            || gap.cursor > gap.last
        {
            return Err(invalid("invalid retained observation interval"));
        }
        let base = if gap.cursor == gap.last {
            gap.first - 1
        } else {
            gap.cursor
        };
        WindowPoll::Page(RetainedPage {
            original: gap,
            before,
            cycle,
            after: base.max(first - 1),
        })
    } else {
        WindowPoll::Quiet {
            verified: scope_verified_in(&snapshot, scope, upper)?,
        }
    };
    snapshot.commit()?;
    Ok(result)
}

/// Returns the prefix proof, not a claim that scanning proves an event. A concurrent
/// proof writer invalidates the page but may have completed the entire prefix.
pub fn finish_retained(path: &Path, page: &RetainedPage, through: i64, upper: i64) -> Result<bool> {
    let original = &page.original;
    if through <= page.after || through > original.last || upper < original.last {
        return Err(invalid("invalid retained observation progress"));
    }
    let mut db = open_initialized(path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let scope = &original.scope;
    let before = position(&tx, scope)?.ok_or_else(|| invalid("inactive observation stream"))?;
    let current = read_gap(&tx, original.id)?;
    if before == page.before && current.as_ref() == Some(original) {
        // On a second visit a partial page may move the stored cursor backwards.
        // Never erase spans or manufacture coverage for the evicted prefix.
        if original.cursor != through {
            let mut updated = original.clone();
            updated.cursor = through;
            if !save(&tx, original, &updated)? {
                return Err(invalid("retained observation CAS lost"));
            }
        }
        let cycle = if through == original.last {
            (original.id, page.cycle.1)
        } else {
            page.cycle
        };
        move_cycle(&tx, scope, before, cycle)?;
    }
    tx.commit()?;
    if current.is_some_and(|g| !g.complete()) {
        return Ok(false);
    }
    let check = db.transaction()?;
    let verified = scope_verified_in(&check, scope, upper)?;
    check.commit()?;
    Ok(verified)
}
