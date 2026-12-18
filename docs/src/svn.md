# Subversion (SVN) {#svn}

Open a local Subversion working copy on Windows and choose **SVN** in the status bar. You can review changes, commit selected paths, update to a revision, compare history, save local stashes and check locks. This build includes its own Subversion runtime. TortoiseSVN is optional.

## Open a working copy {#open-a-working-copy}

Open the working copy or any folder inside it. Zed checks the folder and its ancestors for `.svn/wc.db`. In an ordinary project, detection ends there. It starts no SVN worker, loads no SVN libraries and performs no SVN polling. The panel requires a trusted local project. If you trust individual folders and open a subfolder, run {#action svn::DetectWorkingCopy} to review the parent working copy. All open folders in that working copy must be trusted.

- Run {#action svn::TogglePanel} from the [command palette](./command-palette.md) to focus the panel.
- To check out a repository, run {#action svn::Checkout}. Enter a repository URL, a new or empty folder outside existing working copies and a revision. Avoid links in the destination path. Use `HEAD` for the latest revision. **Browse** opens a folder picker. You can remember the URL, parent folder, revision and externals preference on this computer. Zed suggests a folder name from the URL until you edit the destination. The progress dialog shows the number of items received and the current path. Cancel leaves any partially checked-out files in place.
- To find a nested working copy, open a file inside it and run {#action svn::DetectWorkingCopy}. You can also run this after checking out into an already open folder. Automatic detection skips recursive directory scans.
- In a multi-root project, choose a working copy at the top of the panel. Opening a file follows its working copy. A workspace has its own selection, filters and commit draft. Workspaces looking at the same working copy share status and serialize operations.
- When you switch workspaces, Zed pauses automatic checks for the previous workspace. In a mixed project, editing a file outside SVN also pauses these checks while the panel is closed. Operations already in progress can finish.
- By default **Changes** covers the entire working copy, including paths outside the open project folder. Choose **View → Toggle Project Scope** to narrow the tree. Update operates on the working copy. Check the full path in the confirmation.

## Review and commit {#review-and-commit}

1. Open **Changes** and select a file to compare it against SVN `BASE`. The **Files** tab also lists unchanged files. With preview tabs enabled, click a file or use the arrow keys to preview it. Double-click or press `Enter` to keep the comparison open. The [Project Panel](./project-panel.md) shows SVN badges and a context menu for tracked folders and files.
2. Check the paths to commit. **All** checks matching paths subject to `commit_exclusions`. Review the selected count after changing filters. **None** clears the selection.
3. Enter a message and choose **Commit**. Review each path and any suggested moves. Check both ends of an existing move. For moves made outside SVN, Zed looks for identical contents and suggests similar text files when the number and size of candidates allow. Accept only matching pairs to preserve history. Newly added paths can require adding their parent directories. If unversioned children are hidden, review the expanded list before proceeding.
4. Confirm the message, lock preference and optional update. The automatic update runs only when the working copy passes the revision and status checks.

If an unversioned folder contains more than 1,000 entries, **Changes** displays **Contents hidden**. Open the folder in **Files** to inspect its contents. Selecting this folder for a commit, stash or discard opens a review of the expanded selection. Use `Ctrl` or `Shift` to select several files for the context menu. You can also drag files to another application.

Scheduling an addition or deletion changes the working copy immediately. Checking a row selects a target for an operation. Use **Changes → Unstage** to cancel scheduling while retaining working files. For a mixed selection, Zed lists only eligible scheduled items for confirmation. To review scheduled paths across the working copy, including those hidden by a filter, choose **Working Copy → Unstage All**. The **Rename** command supports case-only changes on Windows. `R · Edited` marks a moved file whose contents changed. `M · Recreated` marks a file recreated at its scheduled deletion path. Committing it cancels the deletion and uses the file on disk. If the recreated file matches `BASE`, Zed omits it from bulk selection. Choose **Show scheduled deletions matching BASE** to inspect it and use **Unstage** to keep it.

The comparison toolbar switches between split and unified views. **Changes Only** reduces the surrounding context. **Ignore Edge Whitespace** hides leading and trailing whitespace differences and disables individual reverts. Press `F5` to reload the comparison in its tab. For a file above the configured comparison limit, open it explicitly and choose **Load Once** to allow up to 64 MiB per side.

Navigate between changes and choose **Revert Change** for an eligible saved text file. **Undo Hunk Revert** checks the result before writing back. Save unsaved edits before applying a change to disk. The editor gutter uses SVN changes for eligible files without a Git repository.

For images, compare both versions side by side, overlay them, drag the divider in **Swipe** or show the difference for equal dimensions. For Excel files, choose **Compare in xlCompare**. Install xlCompare separately. You can select its executable with **Choose xlCompare**. It opens temporary copies, so saving in xlCompare leaves the working copy and stash intact.

## Update and explore history {#update-and-history}

**Update** brings the working copy to `HEAD`. **Update Options** lets you select a revision. With `HEAD`, you can include externals. A numbered revision applies to the current working copy only. Updating to a numbered revision can discard local versioned changes. The confirmation describes the operation, and Zed saves those changes as a stash before proceeding. Zed checks that every versioned item exists at the requested revision and reports any missing items, local changes or conflicts. An update can leave SVN conflicts. Use the context menu to inspect and resolve them.

**Log** loads revisions in batches of 100. Filter loaded results by message, author or path. For example, `author:lee path:src after:2025-01-01` combines three filters. Dates use local time. Enclose the entire query in double quotes for a phrase. Use `r42` or `rev:42` for a specific revision and **Load more revisions** for older history. **Search All History** fetches older revisions in batches of 500 until you reach the end or stop the search. The list marks `BASE` and the most recent change to the selected path. Returning to **Log** checks for newer history and retains older results when the latest entry is unchanged. Expand a revision to compare a changed path, restore a file or directory locally after reviewing additions, changes and removals, or reveal the current file. For a path inside this working copy, you can also compare a revision with the current file or folder properties. For a deletion, the comparison uses the revision immediately before the deletion. {#action svn::FileHistory} and {#action svn::Blame} use the active file.

Restoring a revision changes the working copy locally. To avoid overwriting a different file at a reused path, Zed checks that the current and historical items share a history. If you restore a deleted file or folder, Zed checks the parent folder's history and schedules a copy from the selected revision to preserve the original history. Restore a missing parent folder first. Review the result in **Changes** before committing.

Under **Working Copy**, **Create Branch** makes a server-side copy and commits it immediately after confirmation. You can pin the source revision and check out the new branch. **Merge** previews changes and conflicts before applying a merge locally. Review the result and merge tracking properties before committing. Commit or stash outstanding versioned changes first.

## Ignore patterns {#ignore-patterns}

Choose the scope before changing a rule.

| Scope                   | How to edit                                                                                      | Effect                                                                                                                                                |
| ----------------------- | ------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| Current user            | Run {#action svn::EditGlobalIgnores} or choose **Edit Global Ignores (User)**                    | Edits `global-ignores` in the `[miscellany]` section of the user's Subversion config. Affects all working copies and other clients using that config. |
| Folder and descendants  | In **Files**, right-click a versioned folder and choose **Properties → Edit svn:global-ignores** | Edits the folder property. Commit the folder to share the rule.                                                                                       |
| Immediate children only | Choose **Add Ignore Pattern** and leave **Include subfolders** unchecked                         | Appends to `svn:ignore`. Review the preview before applying.                                                                                          |

For the working copy root, use **Working Copy → Edit svn:global-ignores on Root**. In the Project Panel, right-click a versioned folder and choose **Edit svn:global-ignores** in the SVN menu.

The user editor is also available without an open working copy. It shows the path to the config file. Separate patterns with spaces or new lines. An empty override disables the default patterns. Select **Remove user override and use defaults** to inherit defaults again. If another application edits the config while the dialog is open, copy your patterns and reopen the editor before saving.

In both editors, `Enter` starts a new line and `Ctrl+Enter` submits the form. Folder properties take one pattern per line. Spaces are part of the name. For example, `My File*.bin` is a single pattern. Ignore rules affect unversioned items. Choose **Ignore by Extension** to propose a pattern from a file name. **Add Ignore Pattern** previews a sample of matching paths and reports any skipped paths. The preview stops at 50 matches, 20,000 entries or five seconds. To inspect ignored entries, use **View → Toggle Ignored Files** in **Files**.

## Stashes and backups {#stashes-and-backups}

Check changes, choose **Stash** and enter a message. Zed stores a local snapshot under `svn/stashes` in its data directory and then clears the saved changes. The snapshot can contain file contents, binary files and properties. Files that need an in-memory merge are limited to 512 MiB. Zed can save larger, unedited files inside SVN copies by streaming them to disk. Keep sensitive stashes and exported folders private.

Expand an entry in **Stashes** to inspect or apply individual items. Applying a child of an added folder also validates and restores its required parent folders. Selecting either end of a move includes both paths in the review. Apply the entire stash to enable moving it to the Recycle Bin after a successful application. You can choose to release locks when stashing or discarding. Use **Remember this choice for this working copy** to keep a preference. A conflict keeps the stash and reports which paths failed. Other paths may already have been applied. You can compare against working files or another marked stash, rename, export and import stashes. **Import Stash** also accepts a supported HareSVN folder containing `stash.json` for the same working copy.

For a file or folder copied with SVN history, Zed saves the copy origin, its revision, and the file contents and properties. Include the entire copied folder and all edits inside it. Handle nested schedules and unversioned children separately. Applying such a stash contacts the repository to recreate the copy at the saved revision, then applies local changes. The confirmation lists the sources. Selecting one child includes the whole copied folder. An unrelated file at the destination stops that part of the restore.

**Discard Changes** creates a backup stash first. A plain file replacement is saved as content and property changes. Reapplying it preserves those changes without scheduling a replacement. For a directory move or a case-only rename, select both ends and stash the move separately. The tree must have no other changes or unversioned children. Zed moves the files back and checks the original contents and properties again before reapplying the move. Zed stops before discarding copied replacements, replacements that change the item type and changes under switched folders.

## Check locks {#check-locks}

In **Locks**, choose **Open in Tab** for a table with path, state, owner, creation time and comment. You can keep the table open while using another panel page. Opening it reuses the current results. Press `F5` to check the server again or `Ctrl+F` to focus the filter. Drag the column dividers to resize them. Column widths are shared across working copies. Choose **Reset Columns** to restore the defaults.

Selections are shared with the Locks panel. **Select Visible** adds matching locks to the selection. If a filter hides selected locks, Zed shows how many are hidden. They remain part of the selection. **None** clears the entire selection. The confirmation lists the affected paths and owners.

Open **Locks** or run {#action svn::CheckLocks} to contact the server. Hover over a file for lock details. A matching lock token identifies a lock held in this working copy. The same account on a second working copy can hold a different lock. A missing server lock with a local token appears as broken. A different token appears as stolen. Unverified results require another check.

Use **Lock** and **Unlock** for regular operations. Use **Show Unlocked** to include files that have no lock. Filter by path, owner or comment. In **Changes**, folder commands apply to matching rows. In **Files**, folder lock commands include subfolders.

**Unlock Unchanged** reviews locks held here across the entire working copy, including files outside the current filter. It skips files with unsaved edits. After confirmation, Zed rechecks open buffers, lock tokens, properties and file contents against `BASE` before releasing the locks. If a file has changed, refresh and review the list again.

**Break Other Locks** can remove somebody else's lock and requires separate confirmation. Zed rechecks the lock tokens before releasing locks. The server may deny this operation. If a server check fails, Zed marks the results as unverified and clears the selection. Refresh the list before trying again.

Network checks are opt-in except when you request a server operation. Subversion can use cached credentials. **Sign In** supplies credentials for an existing working copy in memory. Use **Forget Session Credentials** to clear them. Checkout and Update with **Include externals** skip session credentials and prompt for a username and password when required. Check the realm shown in each prompt, including for external repositories. Zed uses these answers only for that operation. For `svn+ssh`, configure an SSH tunnel on the system.

## Keyboard controls {#keyboard-controls}

With focus in the SVN panel, use `Ctrl+1` through `Ctrl+5` to switch between Changes, Files, Log, Stashes and Locks. `F5` refreshes the current view and `Ctrl+F` focuses the filter. In the tree, use the arrow keys to move or expand folders, `Space` to toggle a checkbox and `Enter` to open a row. `Alt+Left` and `Alt+Right` collapse and expand recursively. Use `Ctrl+Shift+C` to copy full paths. In Changes and Files, `Delete` opens the **Discard Changes** confirmation for the selected paths. `Ctrl+Enter` opens commit review on Changes. `Ctrl+U` opens update confirmation.

## Settings {#svn-settings}

Use the panel's **View** menu for display options. In `settings.json`, the following example turns on automatic lock checks every five minutes and excludes generated files from bulk selection.

```json [settings]
{
  "svn": {
    "auto_check_locks": true,
    "remote_interval_seconds": 300,
    "commit_exclusions": ["generated/**", "*.tmp"]
  }
}
```

| Setting                                             | Default                 | Purpose                                                                        |
| --------------------------------------------------- | ----------------------- | ------------------------------------------------------------------------------ |
| `enabled`                                           | `true`                  | Enable SVN for local projects.                                                 |
| `auto_detect`                                       | `true`                  | Detect working copies when opening folders. Turn off to use manual detection.  |
| `auto_refresh`                                      | `true`                  | Refresh local status on file changes and activation.                           |
| `gutter`                                            | `true`                  | Show SVN changes in the active editor.                                         |
| `auto_check_locks`, `auto_check_incoming`           | `false`                 | Enable periodic server status checks while active.                             |
| `remote_interval_seconds`                           | `300`                   | Time between server checks, limited to 30–86400 seconds.                       |
| `button`, `dock`, `default_width`                   | `true`, `"left"`, `340` | Show the panel button, choose `"left"` or `"right"` and set the initial width. |
| `show_unversioned_contents`, `show_lock_only_files` | `true`                  | Include children of unversioned folders and unchanged locked files.            |
| `max_diff_size_mb`                                  | `8`                     | Per-side comparison limit from 1 to 64 MiB.                                    |
| `lock_on_edit`                                      | `"prompt"`              | For `svn:needs-lock` files, choose `"never"`, `"prompt"` or `"always"`.        |
| `keep_locks_after_commit`, `update_after_commit`    | `false`                 | Keep locks and request a safe update after committing.                         |
| `commit_template`, `commit_exclusions`              | `""`, `[]`              | Seed a commit message and set path patterns for bulk selection.                |
| `xl_compare_path`                                   | Unset                   | Absolute path to `xlCompare.exe` in user settings.                             |

For errors, open **Operation History** to read or copy the full message. If a command stops responding, choose **Cancel** first. **Force Stop** terminates the worker after confirmation and can leave partial changes or a locked working copy. If you hid checkout progress during cancellation, run {#action svn::Cancel} to return to the stop prompt. After an interruption, inspect **Log** and refresh status before retrying. Use **Cleanup** if SVN reports a working copy lock.
