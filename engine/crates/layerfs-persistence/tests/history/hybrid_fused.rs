use super::*;
use layerfs_persistence::HybridBlobConfig;
use std::env;
#[test]
fn hybrid_fused_race_and_upload_refusal() {
    let (Ok(url), Ok(endpoint)) = (
        env::var("LAYERFS_TEST_POSTGRES_URL"),
        env::var("LAYERFS_TEST_MINIO"),
    ) else {
        eprintln!("NOT_RUN: needs PostgreSQL and MinIO");
        return;
    };
    let pg = Pg {
        url,
        schema: format!("lfs_hybrid_fused_{}", std::process::id()),
    };
    let selection = |secret: &str| {
        pg.selection(30_000).with_blobs(
            HybridBlobConfig::new(
                "minio://layerfs-packs/fused",
                &endpoint,
                "us-east-1",
                &env::var("MINIO_ROOT_USER").unwrap(),
                secret,
            )
            .unwrap(),
        )
    };
    let handles = PostgresHandles::create(
        &selection(&env::var("MINIO_ROOT_PASSWORD").unwrap()),
        StoragePolicy::frozen_default(),
        &catalog(),
    )
    .unwrap();
    let fixture = Fixture::new(
        handles.storage.clone(),
        &handles.history,
        Box::new(|| handles.diagnostics().unwrap()),
    );
    three_commits(&fixture);
    {
        let _receipt = fixture.committer.publication_scope();
        let before = handles.storage.external_puts();
        head_moved(&fixture);
        assert_eq!(
            handles.storage.external_puts() - before,
            2,
            "one PUT each for the competing and rebased commits"
        );
    }
    {
        let _receipt = fixture.committer.publication_scope();
        let before = handles.storage.external_puts();
        let over = fixture.snapshot();
        let (tail, candidate) = held(&fixture.storage, 52);
        // Each distinct 64-inode group forces its own binding block.
        let hints: Vec<_> = (1..=1025)
            .map(|n| BindingHint {
                child: n * 64,
                ..hint()
            })
            .collect();
        assert!(matches!(
            fixture.fused(
                tail.publication(),
                &fixture.request(&over, candidate),
                &hints
            ),
            Err(Fused::Overflow)
        ));
        assert_eq!(handles.storage.external_puts(), before);
        fixture.separate(tail, &over, candidate);
        assert_eq!(handles.storage.external_puts(), before + 1);
    }
    let failed =
        PostgresHandles::open_writable(&selection("invalid-test-credential"), BINDING, CURSOR)
            .unwrap();
    let before = fixture.snapshot();
    let (tail, candidate) = held(&fixture.storage, 95);
    let ids = ids(&tail);
    let request = fixture.request(&before, candidate);
    let sql = format!(
        "SELECT (SELECT count(*) FROM {}.pack),(SELECT count(*) FROM {}.\"commit\")",
        pg.schema, pg.schema
    );
    let count = || {
        let r = pg.admin().query_one(&sql, &[]).unwrap();
        (r.get::<_, i64>(0), r.get::<_, i64>(1))
    };
    let kept = count();
    let attempted =
        failed
            .history
            .committer()
            .commit(tail.publication(), fixture.stack, &request, &[]);
    assert!(
        matches!(
            attempted,
            Err(Fused::History(
                layerfs_history::error::HistoryError::ContinuityUnavailable
            ))
        ),
        "{attempted:?}"
    );
    assert_eq!(kept, count());
    assert!(!fixture.stored(&ids));
    assert_eq!(
        fixture.snapshot().branch.head_commit,
        before.branch.head_commit
    );
    tail.refused();

    // A successful predecessor remains visible when the next wave fails.
    let (first, _) = held(&fixture.storage, 96);
    let first_ids = super::ids(&first);
    handles
        .storage
        .publish_captured_after(first.publication().unwrap(), None)
        .unwrap();
    first.acknowledged().unwrap();
    assert!(fixture.stored(&first_ids));
    let (second, _) = held(&fixture.storage, 97);
    let peer = Storage::new(handles.storage.clone()).unwrap();
    let (third, _) = held(&peer, 98);
    let (sent, after) = std::sync::mpsc::channel();
    sent.send(true).unwrap();
    let before = count();
    let outcome = failed
        .storage
        .publish_captured_after(second.publication().unwrap(), Some(after));
    assert!(matches!(
        outcome,
        Err(layerfs_storage::port::PersistenceError::BackendUnavailable)
    ));
    let (sent, after) = std::sync::mpsc::channel();
    sent.send(outcome.is_ok()).unwrap();
    let puts = handles.storage.external_puts();
    assert!(
        matches!(handles.storage.publish_captured_after(third.publication().unwrap(),Some(after)),Err(layerfs_storage::port::PersistenceError::Refused{status}) if status=="Cancelled")
    );
    assert_eq!(handles.storage.external_puts(), puts);
    assert_eq!(before, count());
    assert!(!fixture.stored(&super::ids(&second)));
    assert!(!fixture.stored(&super::ids(&third)));
    second.refused();
    third.refused();
}
