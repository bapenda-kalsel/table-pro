use super::*;
use crate::errors::AppError;
use serde::Deserialize;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Item {
    id: String,
    n: u32,
}

#[test]
fn missing_file_loads_as_empty() {
    let dir = tempfile::tempdir().unwrap();
    let items: Vec<Item> = load_list(&dir.path().join("none.json")).unwrap();
    assert!(items.is_empty());
}

#[test]
fn corrupt_file_is_a_hard_error_not_empty() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bad.json");
    std::fs::write(&file, "{ not json").unwrap();

    let err = load_list::<Item>(&file).unwrap_err();
    match err {
        AppError::StorageCorrupt { path, .. } => assert!(path.ends_with("bad.json")),
        other => panic!("expected storage_corrupt, got {:?}", other),
    }
}

#[test]
fn invalid_utf8_file_is_corrupt_not_empty() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bad-utf8.json");
    std::fs::write(&file, [0xff, 0xfe, 0x00, 0x01]).unwrap();

    assert!(matches!(
        load_list::<Item>(&file).unwrap_err(),
        AppError::StorageCorrupt { .. }
    ));
    assert!(matches!(
        load_doc::<Item>(&file).unwrap_err(),
        AppError::StorageCorrupt { .. }
    ));
    // update_list must not overwrite the corrupt file.
    assert!(update_list::<Item, _>(&file, |items| {
        items.push(Item {
            id: "x".into(),
            n: 1,
        });
        Ok(())
    })
    .is_err());
    assert_eq!(std::fs::read(&file).unwrap(), vec![0xff, 0xfe, 0x00, 0x01]);
}

#[test]
fn save_does_not_destroy_corrupt_file_on_load_failure() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bad.json");
    std::fs::write(&file, "{ not json").unwrap();

    let res = update_list::<Item, _>(&file, |items| {
        items.push(Item {
            id: "x".into(),
            n: 1,
        });
        Ok(())
    });
    assert!(res.is_err());
    // Original (corrupt) content is untouched — user can recover it.
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ not json");
}

#[test]
fn update_list_creates_missing_parent_directory() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("nested").join("sub").join("items.json");

    update_list::<Item, _>(&file, |items| {
        items.push(Item {
            id: "a".into(),
            n: 42,
        });
        Ok(())
    })
    .unwrap();

    let loaded: Vec<Item> = load_list(&file).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].n, 42);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let lock_file = lock_path_for(&file);
        assert_eq!(
            std::fs::metadata(&lock_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn update_list_concurrent_threads_do_not_lose_updates() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("concurrent.json");
    let threads = 8usize;
    let per_thread = 20usize;

    let mut handles = Vec::new();
    for t in 0..threads {
        let path = file.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..per_thread {
                update_list::<Item, _>(&path, |items| {
                    items.push(Item {
                        id: format!("t{}-i{}", t, i),
                        n: (t * per_thread + i) as u32,
                    });
                    Ok(())
                })
                .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let loaded: Vec<Item> = load_list(&file).unwrap();
    assert_eq!(loaded.len(), threads * per_thread);
}

#[test]
fn update_list_roundtrips_and_dedupes_by_caller_logic() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("items.json");

    for i in 0..3 {
        update_list::<Item, _>(&file, |items| {
            items.push(Item {
                id: format!("i{}", i),
                n: i as u32,
            });
            Ok(())
        })
        .unwrap();
    }
    let items: Vec<Item> = load_list(&file).unwrap();
    assert_eq!(items.len(), 3);

    // Replace-in-place by id.
    update_list::<Item, _>(&file, |items| {
        let pos = items.iter().position(|i| i.id == "i1").unwrap();
        items[pos].n = 99;
        Ok(())
    })
    .unwrap();
    let items: Vec<Item> = load_list(&file).unwrap();
    assert_eq!(items[1].n, 99);
}

#[cfg(unix)]
#[test]
fn written_file_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("secret.json");
    write_list_atomic(
        &file,
        &[Item {
            id: "a".into(),
            n: 1,
        }],
    )
    .unwrap();
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    let doc = dir.path().join("doc.json");
    write_doc_atomic(
        &doc,
        &Item {
            id: "b".into(),
            n: 2,
        },
    )
    .unwrap();
    let doc_mode = std::fs::metadata(&doc).unwrap().permissions().mode();
    assert_eq!(doc_mode & 0o777, 0o600);
}
