use super::*;

fn page(path: &Path, scope: &Scope, first: i64, upper: i64) -> RetainedPage {
    let WindowPoll::Page(page) = poll_retained(path, scope, first, upper).unwrap() else {
        panic!("expected a retained range");
    };
    page
}

#[test]
fn idle_read_under_reserved_writer_never_needs_a_write_transaction() {
    let (_dir, path, scope) = setup();
    let db = Connection::open(&path).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    for _ in 0..3 {
        discover(&path, &scope, 0).unwrap();
        assert!(matches!(
            poll_retained(&path, &scope, 1, 0).unwrap(),
            WindowPoll::Quiet { verified: true }
        ));
        assert!(next(&path, &scope).unwrap().is_none());
    }
    db.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn evicted_open_and_unknown_stay_held_and_never_rewind() {
    let (_dir, path, scope) = setup();
    discover(&path, &scope, 64).unwrap();
    let first = next(&path, &scope).unwrap().unwrap();
    assert!(finish_page(&path, &first, 64).unwrap());
    discover(&path, &scope, 65).unwrap();
    prove(&path, &scope, 65, 65);
    mark_unknown(&path, &scope, "no owner").unwrap();
    let db = Connection::open(&path).unwrap();
    let before = read_gap(&db, first.id).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    for _ in 0..3 {
        assert!(matches!(
            poll_retained(&path, &scope, 65, 65).unwrap(),
            WindowPoll::Quiet { verified: false }
        ));
    }
    db.execute_batch("ROLLBACK").unwrap();
    assert_eq!(before, read_gap(&db, first.id).unwrap());
    prove(&path, &scope, 1, 1);
    assert!(
        read_gap(&db, first.id)
            .unwrap()
            .unwrap()
            .contains_verified(1)
    );
    assert!(!scope_verified(&path, &scope, 65).unwrap());
}

#[test]
fn boundary_rewind_is_speculative_and_round_advances_past_unconfirmed_pages() {
    let (_dir, path, scope) = setup();
    discover(&path, &scope, 96).unwrap();
    let old = next(&path, &scope).unwrap().unwrap();
    assert!(finish_page(&path, &old, 96).unwrap());
    let db = Connection::open(&path).unwrap();
    let original = read_gap(&db, old.id).unwrap();
    let lost = page(&path, &scope, 32, 96);
    assert_eq!(lost.after(), 31);
    assert_eq!(original, read_gap(&db, old.id).unwrap());
    let later = page(&path, &scope, 97, 97);
    assert_eq!(later.gap().first, 97);
    assert_eq!(original, read_gap(&db, old.id).unwrap());
    // Selecting another page without committing does not consume it.
    let retry = page(&path, &scope, 32, 97);
    assert_eq!(retry.after(), 31);
    assert!(!finish_retained(&path, &retry, 63, 97).unwrap());
    let part = page(&path, &scope, 32, 97);
    assert_eq!((part.gap().first, part.after()), (1, 63));
    assert!(!finish_retained(&path, &part, 95, 97).unwrap());
    let boundary = page(&path, &scope, 96, 97);
    assert_eq!(boundary.after(), 95);
    assert!(!finish_retained(&path, &boundary, 96, 97).unwrap());
    assert_eq!(page(&path, &scope, 96, 97).gap().first, 97);
    assert!(!scope_verified(&path, &scope, 97).unwrap());
}

#[test]
fn stale_proof_or_replaced_scope_cannot_advance_a_page() {
    let (_dir, path, scope) = setup();
    let claim = page(&path, &scope, 1, 5);
    prove(&path, &scope, 1, 1);
    assert!(!finish_retained(&path, &claim, 5, 5).unwrap());
    let current = page(&path, &scope, 1, 5);
    assert_eq!(current.after(), 0);
    assert!(current.gap().contains_verified(1));
    assert!(matches!(
        poll_retained(&path, &scope, 1, 4).unwrap(),
        WindowPoll::Advanced
    ));
    let new = Scope {
        owner_id: "other".into(),
        generation: scope.generation,
    };
    activate(&path, &new).unwrap();
    assert!(poll_retained(&path, &scope, 1, 5).is_err());
    assert!(finish_retained(&path, &current, 5, 5).is_err());
    assert!(matches!(
        poll_retained(&path, &new, 1, 0).unwrap(),
        WindowPoll::Quiet { verified: false }
    ));
}
