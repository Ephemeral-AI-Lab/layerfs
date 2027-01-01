use layerfs_history::{
    catalog::listing::BranchWindow,
    error::{HistoryError, Missing},
    CommitId, NodeId,
};

#[test]
fn a_failed_row_keeps_its_own_error_until_proven_inherited() {
    let mut bytes = [0x5a; 33];
    bytes[0] = 0x12;
    let head = CommitId::from_bytes(bytes).unwrap();
    bytes[1] += 1;
    let fork = NodeId::Commit(CommitId::from_bytes(bytes).unwrap());
    let failed = vec![Err(HistoryError::Integrity("Commit row"))];
    for result in [
        Ok(false),
        Err(HistoryError::Missing(Missing::Commit)),
        Ok(true),
    ] {
        let window = BranchWindow::trim(failed.clone(), head, fork, |id| {
            assert_eq!(id, head);
            result.clone()
        })
        .unwrap();
        assert_eq!(window.reached_fork, result == Ok(true));
        if window.reached_fork {
            assert!(window.rows.is_empty());
        } else {
            assert_eq!(window.rows, failed);
        }
    }
}
