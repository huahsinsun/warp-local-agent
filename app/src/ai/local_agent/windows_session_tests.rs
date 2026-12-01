use super::*;

#[test]
fn deletes_only_the_idle_session_and_allows_retry() {
    let state = tempfile::tempdir().unwrap();
    let id = AIConversationId::new();
    let root = state.path().join(SESSION_ROOT);
    let session = root.join(id.to_string());
    let sibling = root.join(AIConversationId::new().to_string());
    for dir in [&session, &sibling] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(HISTORY_FILE), "transcript").unwrap();
    }
    let lock = fs::File::create(session.join("session.lock")).unwrap();
    lock.try_lock().unwrap();
    assert!(delete(state.path(), id).is_err());
    assert!(session.join(HISTORY_FILE).is_file());
    drop(lock);

    delete(state.path(), id).unwrap();
    delete(state.path(), id).unwrap();
    assert!(!session.exists());
    assert_eq!(
        fs::read_to_string(sibling.join(HISTORY_FILE)).unwrap(),
        "transcript"
    );
}
