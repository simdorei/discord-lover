use super::{Path, Result, StopControl, existing, refused};
use rusqlite::params;

#[derive(Default, Clone, Copy, Debug)]
pub struct StopCursor {
    after: i64,
    upper: i64,
}

/// Capture both ends of the rotation in one snapshot. The next cursor belongs
/// to each row so a timeout or failed validation advances only past visited rows.
pub fn pending_for_resident(
    path: &Path,
    owner: &str,
    generation: i64,
    cursor: StopCursor,
) -> Result<Vec<(StopCursor, Result<StopControl>)>> {
    let db = existing(path)?;
    let mut select = db.prepare(
        "WITH bounds AS (
           SELECT MAX(sequence) AS latest FROM cdr_stop_controls
           WHERE phase='accepted' AND resident_owner=?1 AND generation=?2
         ), page AS (
           SELECT sequence, CASE WHEN sequence>?3 AND sequence<=?4 THEN 0 ELSE 1 END AS wrapped
           FROM cdr_stop_controls
           WHERE phase='accepted' AND resident_owner=?1 AND generation=?2
           ORDER BY wrapped,sequence LIMIT 16
         )
         SELECT p.sequence, CASE WHEN p.wrapped=0 THEN ?4 ELSE b.latest END,
                c.record_json,c.operation_id,c.target_thread_id,c.turn_id
         FROM page p JOIN cdr_stop_controls c USING(sequence) CROSS JOIN bounds b
         ORDER BY p.wrapped,p.sequence",
    )?;
    let mut rows = select.query(params![owner, generation, cursor.after, cursor.upper])?;
    let mut page = Vec::new();
    while let Some(row) = rows.next()? {
        let next = StopCursor {
            after: row.get(0)?,
            upper: row.get(1)?,
        };
        let read = || -> Result<StopControl> {
            let original: StopControl = serde_json::from_str(&row.get::<_, String>(2)?)?;
            if original.resident != owner
                || original.generation != generation
                || original.operation_id != row.get::<_, String>(3)?
                || original.target != row.get::<_, String>(4)?
                || original.turn != row.get::<_, String>(5)?
            {
                return Err(refused());
            }
            Ok(original)
        };
        page.push((next, read()));
    }
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn insert(db: &rusqlite::Connection, i: i64, resident: &str, generation: i64) {
        let key = format!("request-{i}");
        let item = StopControl {
            operation_id: key.clone(),
            target: key.clone(),
            turn: key.clone(),
            channel: 1,
            owner: 1,
            resident: resident.into(),
            generation,
            binding: serde_json::Value::Null,
            jobs: Vec::new(),
            can_settle: false,
        };
        db.execute("INSERT INTO cdr_stop_controls(operation_id,target_thread_id,resident_owner,generation,turn_id,record_json,phase)
            VALUES(?1,?1,?2,?3,?1,?4,'accepted')",params![key,resident,generation,serde_json::to_string(&item).unwrap()]).unwrap();
    }

    #[test]
    fn current_page_revisits_locks_and_reaches_new_rows_under_growth() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let db = crate::schema::open_initialized(&path).unwrap();
        let fetch = |cursor| pending_for_resident(&path, "current", 2, cursor).unwrap();
        insert(&db, 1, "other", 2);
        insert(&db, 2, "current", 1);
        let mut cursor = StopCursor::default();
        assert!(fetch(cursor).is_empty());
        insert(&db, 3, "current", 2);
        cursor = fetch(cursor)[0].0;
        insert(&db, 4, "current", 2);
        let p = fetch(cursor);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].0.after, 3);
        assert_eq!(p[1].0.after, 4);
        for i in 5..=24 {
            insert(&db, i, "current", 2);
        }
        let mut visited = std::collections::HashSet::new();
        for i in 25..=29 {
            insert(&db, i, "current", 2);
            let page = fetch(cursor);
            assert_eq!(page.len(), 16);
            let mut unique = std::collections::HashSet::new();
            for (next, record) in page {
                assert!(record.is_ok() && unique.insert(next.after));
                visited.insert(next.after);
                cursor = next;
            }
        }
        assert!((3..=25).all(|i| visited.contains(&i)));
        db.execute(
            "UPDATE cdr_stop_controls SET generation=2 WHERE sequence=2",
            [],
        )
        .unwrap();
        assert!(fetch(StopCursor::default())[0].1.is_err());
    }
}
