use super::*;

fn snippet(id: &str, name: &str, sql: &str) -> Snippet {
    Snippet {
        id: id.to_string(),
        name: name.to_string(),
        sql: sql.to_string(),
        created_at: "2026-10-08".to_string(),
    }
}

#[test]
fn snippets_crud() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("snippets.json");

    save_snippet_to(&file, snippet("s1", "All users", "SELECT * FROM users;")).unwrap();
    save_snippet_to(&file, snippet("s2", "Count", "SELECT COUNT(*) FROM users;")).unwrap();

    let loaded = list_snippets_from(&file).unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].name, "All users");

    // update same id replaces
    save_snippet_to(&file, snippet("s1", "All users", "SELECT id FROM users;")).unwrap();
    let loaded = list_snippets_from(&file).unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].sql, "SELECT id FROM users;");

    delete_snippet_from(&file, "s2").unwrap();
    let loaded = list_snippets_from(&file).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, "s1");
}

#[test]
fn concurrent_snippet_saves_do_not_lose_updates() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("snippets.json");

    let mut handles = Vec::new();
    for i in 0..6 {
        let path = file.clone();
        handles.push(std::thread::spawn(move || {
            for j in 0..10 {
                let id = format!("s-{}-{}", i, j);
                save_snippet_to(&path, snippet(&id, &id, "SELECT 1;")).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let loaded = list_snippets_from(&file).unwrap();
    assert_eq!(loaded.len(), 60);
}

#[test]
fn corrupt_snippets_file_is_an_error_not_empty() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("snippets.json");
    std::fs::write(&file, "[{broken").unwrap();

    let err = list_snippets_from(&file).unwrap_err();
    assert!(matches!(
        err,
        crate::errors::AppError::StorageCorrupt { .. }
    ));

    // Attempting to save must not destroy the corrupt file.
    assert!(save_snippet_to(&file, snippet("s1", "New", "SELECT 1;")).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "[{broken");
}
