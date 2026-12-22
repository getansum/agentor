use super::*;
use std::fs;

#[cfg(unix)]
#[tokio::test]
async fn remember_tree_across_queues_with_exact_exceptions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let store = ProjectRules {
        root: root.clone(),
        directory: root.join("rules"),
    };
    let tree = Path::new("/usr").canonicalize().unwrap();
    let leaf = tree.join("agentor-fixture/src/lib.rs");
    let queue = PermissionRequests::default();
    let mut pending = queue.subscribe();
    let token = CancellationToken::new();
    let remember = async {
        let requests = pending.changed().await.unwrap();
        let PermissionOperation::ExternalPaths { scopes, .. } = &requests[0].operation else {
            panic!()
        };
        assert_eq!(scopes[0].path, leaf);
        let scope = scopes
            .iter()
            .find(|s| s.path == tree && s.recursive)
            .unwrap()
            .clone();
        queue
            .resolve(
                requests[0].id,
                PermissionResponse::Remember { scope, allow: true },
            )
            .unwrap();
    };
    let (result, ()) = tokio::join!(
        queue.confirm_external_paths(
            &store,
            "read".into(),
            PathAccess::Read,
            vec![leaf.clone()],
            &token
        ),
        remember
    );
    result.unwrap();
    let fresh = PermissionRequests::default();
    let future = tree.join("new/version.rs");
    let allowed = fresh.confirm_external_paths(
        &store,
        "read_batch".into(),
        PathAccess::Read,
        vec![leaf.clone(), future.clone()],
        &token,
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), allowed)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store.decisions(PathAccess::Write).unwrap().decision(&leaf),
        None
    );
    let other = ProjectRules {
        root: root.join("other"),
        directory: store.directory.clone(),
    };
    assert!(other.rules().unwrap().is_empty());
    let deny = PathRule {
        access: PathAccess::Read,
        allow: false,
        scope: PathScope {
            path: leaf.clone(),
            recursive: false,
        },
    };
    store.set_rule(deny.clone()).unwrap();
    assert!(matches!(
        fresh
            .confirm_external_paths(
                &store,
                "read_batch".into(),
                PathAccess::Read,
                vec![future, leaf.clone()],
                &token
            )
            .await,
        Err(PermissionError::Declined)
    ));
    store.remove_rule(&deny).unwrap();
    assert_eq!(
        store.decisions(PathAccess::Read).unwrap().decision(&leaf),
        Some(true)
    );
}

#[test]
fn traversal_skips_denied_entries_and_links_cannot_inherit_tree_grant() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let private = root.join("private");
    fs::create_dir(&private).unwrap();
    fs::write(private.join("hidden"), "hidden").unwrap();
    fs::write(root.join("visible"), "visible").unwrap();
    let rule = |path, allow| PathRule {
        scope: PathScope {
            path,
            recursive: true,
        },
        access: PathAccess::Read,
        allow,
    };
    let decisions = Decisions(vec![rule(root.clone(), true), rule(private.clone(), false)]);
    assert_eq!(decisions.decision(&root.with_extension("other")), None);
    let workspace = Workspace::new(&root)
        .unwrap()
        .for_file_tools()
        .with_path_filter(move |p| decisions.permits_entry(p));
    let listing = workspace.read_directory(&root, None).unwrap().unwrap();
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(
        workspace.glob("**/*", Default::default()).unwrap().items,
        vec![PathBuf::from("visible")]
    );
    assert!(workspace.resolve(&private.join("hidden")).is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&private, root.join("alias")).unwrap();
        assert!(workspace.resolve(Path::new("alias/hidden")).is_err());
    }
}
