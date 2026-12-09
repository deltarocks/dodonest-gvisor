# Change notifications

Windows Explorer and macOS Finder watch each open folder. Watching clients receive notifications for changes made through any connection to the share, either directly in the folder or anywhere below it when watching a subtree.

| Change | Reported |
|---|---|
| Create, delete, rename | Immediately |
| Attributes or times set | Immediately |
| Write, truncate, overwrite | When the writing handle closes, as `SIZE`, `LAST_WRITE`, and `ATTRIBUTES` changes |

Disable on a single share with `.change_notify(false)`.

## Changes outside the server

Changes made directly on the host, or through another share backed by the same directory, are reported only if the backend watches for them.

On Linux, `LocalFsBackend` watches via inotify:

- Watches entries directly inside a watched folder only.
- Uses at most 4096 kernel watches per backend.
- If a folder exceeds that limit, or hits `fs.inotify.max_user_watches` or `fs.inotify.max_user_instances`, it only receives changes made through the server and a warning is logged once.
- Call `.watch_host_changes(false)` on the backend to disable host watching.

On other platforms, only changes made through the server are reported.

## Changes the embedder reports

An embedder that watches the shared directory itself, for example to see changes anywhere below a folder without the 4096-watch limit, turns the backend's watching off and reports what it saw through the `ConfigHandle`:

```rust
let backend = LocalFsBackend::new("/srv/project")?.watch_host_changes(false);
config
    .report_host_changes(
        "project",
        &[
            HostChange::Added { path: "src\\new.rs".parse()?, directory: Some(false) },
            HostChange::Renamed { from: "a.txt".parse()?, to: "b.txt".parse()?, directory: Some(false) },
        ],
    )
    .await?;
```

- Each change reaches the watches of its folder, and subtree watches of any folder above it, whose filter matches, on every connection, as if it was made through the server.
- `directory` decides which watches hear of a name change: those for folder names or for file names. `None` reaches both.
- `Modified` matches the filter of a write (`SIZE`, `LAST_WRITE`, `ATTRIBUTES`).
- A rename within one folder is reported as the old and the new name, one into another folder as removed and added, and watches of a renamed folder follow it.
- Both calls return once every watch they reached is settled: a request that was waiting on it has taken its answer, which then goes out on that request's connection, or no request waits and the watch keeps the changes for the next one. They do not wait for the client to receive or act on the answer.
- `report_host_changes_lost(share)` tells every watch of the share that changes were lost, as when the embedder's own watch overflowed: each answers its next request with `STATUS_NOTIFY_ENUM_DIR`, and clients read the folder again.
