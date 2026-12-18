use super::*;
use anyhow::{Context, Result};
use std::{
    fs,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "svnadmin prepares the fixture on a synchronous test thread"
)]
fn exercise_native_client() -> Result<()> {
    let runtime = Runtime::load()?;
    let temporary = tempfile::tempdir()?;
    let repository = temporary.path().join("repository");
    let first = temporary.path().join("first");
    let second = temporary.path().join("second");
    let config = temporary.path().join("config");
    fs::create_dir(&config)?;
    let status = Command::new(Runtime::bin_dir()?.join("svnadmin.exe"))
        .arg("create")
        .arg(&repository)
        .status()?;
    assert!(status.success());
    let url = url::Url::from_directory_path(&repository)
        .map_err(|()| anyhow::anyhow!("Invalid test URL"))?;
    let url = url.as_str().trim_end_matches('/');
    let cancel = Arc::new(AtomicBool::new(false));
    let received = std::rc::Rc::new(std::cell::Cell::new(0));
    let mut client = runtime.client(Some(&config), None, cancel.clone(), {
        let count = received.clone();
        move |event| {
            if let Progress::Checkout { received, .. } = event {
                count.set(received);
            }
        }
    })?;
    assert_eq!(client.checkout(url, &first, Revision::Head, false)?, 0);
    let path = first.join("メモ @.txt");
    fs::write(&path, b"one\ntwo\n")?;
    let target = path.to_str().context("Invalid UTF-8")?;
    let paths = std::slice::from_ref(&path);
    let entries = client.status(&first, Depth::Infinity, false, false, false)?;
    assert_eq!(entries.first().map(|entry| &entry.path), Some(&path));
    assert_eq!(
        entries.first().map(|entry| entry.state),
        Some(State::Unversioned)
    );
    client.add(&path, Depth::Empty)?;
    client.set_property(&path, "test:data", Some(b"a\0b"))?;
    assert_eq!(
        client.commit(paths, "最初の commit", false)?.revision,
        Some(1)
    );
    assert_eq!(
        client
            .info(target, Revision::Unspecified)?
            .working_copy_root
            .as_deref(),
        Some(first.as_path())
    );
    assert_eq!(client.cat(target, Revision::Base, 1024)?, b"one\ntwo\n");
    assert!(client.cat(target, Revision::Base, 2).is_err());
    assert_eq!(
        client
            .properties(target, Revision::Base)?
            .get("test:data")
            .map(Vec::as_slice),
        Some(b"a\0b".as_slice())
    );
    assert_eq!(client.checkout(url, &second, Revision::Head, false)?, 1);
    assert!(received.get() > 0);
    let log = client.log(url, Revision::Head, 20)?;
    assert_eq!(
        log.first().map(|entry| entry.message.as_str()),
        Some("最初の commit")
    );
    assert_eq!(
        log.first()
            .and_then(|entry| entry.paths.first())
            .map(|path| path.action),
        Some('A')
    );
    let too_large = client
        .blame_with_limit(target, Revision::Base, 1)
        .expect_err("Blame budget");
    assert!(too_large.to_string().contains("too large to annotate"));
    let blame = client.blame(target, Revision::Base)?;
    assert_eq!(blame.len(), 2);
    assert_eq!(blame.first().map(|annotation| annotation.revision), Some(1));
    client.defer_cancellation(|client| {
        cancel.store(true, Ordering::Release);
        client.check_cancelled()?;
        assert_eq!(client.cat(target, Revision::Base, 1024)?, b"one\ntwo\n");
        Ok(())
    })?;
    assert!(client.check_cancelled().is_err());
    cancel.store(false, Ordering::Release);
    client.lock(paths, "Edit")?;
    let locks = client.status(&first, Depth::Infinity, false, true, false)?;
    let locked = locks
        .iter()
        .find(|entry| entry.path == path)
        .context("No lock")?;
    assert_eq!(locked.lock_state(), LockState::Here);
    let remote = client.status(&second, Depth::Infinity, false, true, false)?;
    assert!(
        remote
            .iter()
            .any(|entry| entry.lock_state() == LockState::Elsewhere)
    );
    client.unlock(paths)?;
    fs::write(&path, b"changed\n")?;
    client.changelist(paths, Some("feature"))?;
    assert_eq!(
        client
            .status(&first, Depth::Infinity, false, false, false)?
            .first()
            .map(|entry| entry.changelist.as_str()),
        Some("feature")
    );
    client.changelist(paths, None)?;
    client.revert(paths, Depth::Empty, false)?;
    assert_eq!(fs::read(&path)?, b"one\ntwo\n");
    let renamed = first.join("renamed.txt");
    client.rename(&path, &renamed, false)?;
    let entries = client.status(&first, Depth::Infinity, false, false, false)?;
    assert!(
        entries
            .iter()
            .any(|entry| entry.moved_from.as_ref() == Some(&path))
    );
    assert_eq!(
        client
            .commit(&[path, renamed.clone()], "Rename", false)?
            .revision,
        Some(2)
    );
    assert_eq!(client.update(&second, Revision::Head, false)?, 2);
    assert!(second.join("renamed.txt").is_file());
    client.delete(&[renamed], false, false)?;
    client.cleanup(&second, &Cleanup::default())?;
    cancel.store(true, Ordering::Relaxed);
    assert!(client.check_cancelled().is_err());
    Ok(())
}
