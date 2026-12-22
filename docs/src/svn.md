# Subversion (SVN) {#svn}

Open a local Subversion working copy on Windows and choose **SVN** in the status bar. You can review changes, commit selected paths, update to a revision, compare history, save local stashes and check locks. This build includes its own Subversion runtime. TortoiseSVN is optional.

## Open a working copy {#open-a-working-copy}

Open a local working copy or any folder inside it. Zed checks the folder and its ancestors for `.svn/wc.db` and rechecks any nested working copies remembered for this workspace. It skips recursive directory scans. In an ordinary project, Zed starts no SVN worker, loads no SVN libraries and performs no SVN polling.

When Zed detects a working copy in a trusted project, the **SVN Panel** button (server icon) appears in the status bar. On first use, choose the button to open the panel. When you reopen a saved workspace, Zed restores its panel layout and selected working copy. Switching to another panel while detection is running takes precedence.

If you opened only a subfolder, all open folders inside that working copy must be trusted. Choose **Review Parent Access…** to see which parent folders SVN will access. **Enable for This Workspace** lasts for this session. **Remember for This Workspace** also grants access on future visits to this workspace. Zed checks the working copy again when you return. Changing the open folders or replacing the checkout can require a new approval.

Run {#action svn::ForgetWorkingCopies} to clear remembered parent permissions and nested working copies for this workspace. Zed redetects ordinary working copies. Your files, commit drafts and stashes are preserved.

- Run {#action svn::TogglePanel} from the [command palette](./command-palette.md) to focus the panel.
- To check out a repository, run {#action svn::Checkout}. Enter a URL, a revision such as `HEAD` and a new or empty folder outside existing working copies. Avoid links in the destination path. Zed suggests a folder in Documents and updates its name from the URL until you edit it. **Include externals** starts enabled. Choose **Remember URL, parent folder, revision and externals** to save these settings on this computer after a successful checkout. Cancelling leaves any files already downloaded in place.
- To find a nested working copy, open a file inside it and run {#action svn::DetectWorkingCopy}. You can also run this after checking out into an already open folder. Zed remembers detected nested working copies and checks those paths again when automatic detection is enabled.
- In a multi-root project, choose a working copy at the top of the panel. Opening a file follows its working copy. A workspace has its own selection, filters and commit draft. Workspaces looking at the same working copy share status and serialize operations.
- When you switch workspaces, Zed pauses automatic checks for the previous workspace. In a mixed project, editing a file outside SVN also pauses these checks while the panel is closed. Operations already in progress can finish.
- By default **Changes** covers the entire working copy, including paths outside the open project folder. Choose **View → Toggle Project Scope** to narrow the tree. **Update** always operates on the whole working copy.

## Review and commit {#review-and-commit}

1. Open **Changes** and select a file to compare it against SVN `BASE`. With preview tabs enabled, click a file or use the arrow keys to preview it. Double-click or press `Enter` to keep the comparison open. The [Project Panel](./project-panel.md) shows SVN badges and a context menu for tracked folders and files.
2. Check the paths to commit. **All** checks matching paths subject to `commit_exclusions`. Review the selected count after changing filters. **None** clears the selection.
3. Enter a message and choose **Commit**. Zed commits visible selections directly and closes their working copy diffs on success. Review is required for hidden or expanded selections, possible moves, changes to the message or selection during preparation, or a failed server check. If a selected path has incoming changes, update it first.
4. For moves made outside SVN, check both paths. Zed looks for identical content and similar text, including sources inside deleted or missing folders. Review suggested pairs to preserve history. Selecting another pair for the same source or destination replaces the previous choice. Zed stops if the two paths have incompatible property edits.

Click the arrow next to a folder to expand or collapse it. Clicking the folder name selects it. With preview tabs enabled, a folder with property changes opens a preview in the editor. The preview lists changed properties, such as `svn:ignore`, and highlights added and removed lines. Double-click the folder or press `Enter` to keep the comparison open.

Use `Ctrl` or `Shift` to select several rows. A range includes folders, and checking a folder includes its descendants. You can drag files to another application. **Changes** shows **1000+ items** for an unversioned folder above the display limit and **Read failed** if the scan failed. Folder operations check the full selection before proceeding.

Scheduling an addition or deletion changes the working copy immediately. Zed can schedule a move directly when every selected path belongs to a unique, identical pair. Review other matches before scheduling. Checking a row selects a target for an operation. Use **Changes → Unstage** to cancel scheduling while retaining working files. For a mixed selection, Zed lists only eligible scheduled items for confirmation. To review scheduled paths across the working copy, including those hidden by a filter, choose **Working Copy → Unstage All**. The **Rename** command supports case-only changes on Windows. `R · Edited` marks a moved file whose contents changed. `M · Recreated` marks a file recreated at its scheduled deletion path. Committing it cancels the deletion and uses the file on disk. If the recreated file matches `BASE`, Zed omits it from bulk selection. Choose **Show scheduled deletions matching BASE** to inspect it and use **Unstage** to keep it.

Comparisons open in a **Changes** tab. The toolbar shows the file name, added and deleted line counts, and any encoding change. New files show every line as an addition. Use the up and down arrows to move between changes. The next button switches between split and unified views. **Jump to source** opens the local file and takes you to the current change in editable comparisons. Press `F5` to refresh. For a file above the configured comparison limit, open it explicitly and choose **Load Once** to allow up to 64 MiB per side.

Open **…** on the toolbar to toggle **Changes Only** or **Ignore Edge Whitespace**. In **Changes Only**, hover over a change and use the expansion icons to reveal the unchanged lines above or below it. **Ignore Edge Whitespace** hides leading and trailing whitespace differences and disables individual reverts.

To restore a change from `BASE`, save the file, hover over the change and choose the revert icon to the left of the line numbers. Confirm the revert. Zed verifies the file before writing. To undo it, choose **Undo** in the notification or **Undo Hunk Revert** from the **…** menu or SVN panel. The editor gutter uses SVN changes for eligible files without a Git repository.

For images, compare both versions side by side, overlay them, drag the divider in **Swipe** or show the difference for equal dimensions. Zed fits both versions at the same scale, up to their original size. For binary files without a preview, the center of the view shows the old and new sizes in B, KB, MB, or larger units.

## Update and explore history {#update-and-history}

Choose **Update** (the down arrow between the revision and **Refresh**) to update the working copy to `HEAD` immediately. A dot marks incoming changes. By default Zed checks when you first open the panel, periodically while it is visible and when you return after the check interval. Press `F5` in the panel to refresh the current tab, local status and incoming changes together.

Choose **Update Options** to include externals with `HEAD` or update the current working copy to a numbered revision. A numbered update backs up and discards local versioned changes. Zed checks the target revision and local changes before showing the confirmation and checks again before updating. Review any resulting conflicts in **Changes**. **Mine** and **Theirs** are available only for text-only conflicts.

**Log** loads revisions in batches of 100. Filter loaded results by message, author or path. For example, `author:lee path:src after:2025-01-01` combines three filters. Dates use local time. Enclose the entire query in double quotes for a phrase. Use `r42` or `rev:42` for a specific revision and **Load more revisions** for older history. **Search All History** fetches older revisions in batches of 500 until you reach the end or stop the search. Clear the filter to return to the original revision and path, or to keep the row you selected while searching.

The upper list marks `BASE` and the most recent change to the selected path. Revisions newer than that path’s `BASE` appear dimmed. In a mixed-revision working copy, individual files may have different base revisions. Select a revision to see the full message and changed paths in the lower pane. Drag the divider to give either pane more space, or double-click it to reset the split. Zed remembers the split for this working copy in the workspace. Select a changed folder in the lower pane to preview its property changes. Use the up and down arrows to switch revisions, the right arrow to enter the tree, and the left arrow at the top level to return to the list. Returning to **Log** checks for newer history and retains older results when the latest entry is unchanged. Use the changed paths tree to compare a changed path, restore a file or directory locally after reviewing additions, changes and removals, or reveal the current file. For a path inside this working copy, you can also compare a revision with the current file or folder properties. For a deletion, the comparison uses the revision immediately before the deletion. {#action svn::FileHistory} and {#action svn::Blame} use the active file.

Restoring a revision changes the working copy locally. To avoid overwriting a different file at a reused path, Zed checks that the current and historical items share a history. If you restore a deleted file or folder, Zed checks the parent folder's history and schedules a copy from the selected revision to preserve the original history. Restore a missing parent folder first. Review the result in **Changes** before committing.

Under **Working Copy**, **Create Branch** copies the current working copy URL to the destination URL and commits the copy on the server after confirmation. The destination starts at the previous branch parent or `branches/`. You can pin a revision and check out the new branch using the remembered externals preference.

Commit or stash outstanding versioned changes before **Merge**. Review the source and target URLs, revisions and paths. The preview lists potential conflicts first and shows how many paths were omitted after the first 100. Zed rechecks the working copy before merging and reports actual changes, conflicts and skipped paths. It checks the changed paths from the merge for the next commit. Review the result and merge tracking properties in **Changes** before committing.

**Cleanup** starts with **Break working copy locks**. Close other SVN clients first. Open the advanced options to repair timestamps, vacuum pristine copies, clear the DAV cache or include externals. Initially only externals are off. Successful cleanups save the options for all working copies. Server file locks are unaffected.

## Ignore patterns {#ignore-patterns}

Choose the scope before changing a rule.

| Scope                   | How to edit                                                                                       | Effect                                                                                                                                                |
| ----------------------- | ------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------- |
| Current user            | Run {#action svn::EditGlobalIgnores} or choose **Edit Global Ignores (User)**                     | Edits `global-ignores` in the `[miscellany]` section of the user's Subversion config. Affects all working copies and other clients using that config. |
| Folder and descendants  | In the Project Panel, right-click a versioned folder and choose **SVN → Edit svn:global-ignores** | Edits the folder property. Commit the folder to share the rule.                                                                                       |
| Immediate children only | Choose **Add Ignore Pattern** and leave **Include subfolders** unchecked                          | Appends to `svn:ignore`. Review the preview before applying.                                                                                          |

For the working copy root, use **Working Copy → Edit svn:global-ignores on Root**.

The user editor is also available without an open working copy. It shows the path to the config file. Separate patterns with spaces or new lines. An empty override disables the default patterns. Select **Remove user override and use defaults** to inherit defaults again. If another application edits the config while the dialog is open, copy your patterns and reopen the editor before saving.

In both editors, `Enter` starts a new line and `Ctrl+Enter` submits the form. Folder properties take one pattern per line. Spaces are part of the name. For example, `My File*.bin` is a single pattern. Ignore rules affect unversioned items. Choose **Ignore by Extension** to propose a pattern from a file name. **Add Ignore Pattern** previews a sample of matching paths and reports any skipped paths. The preview stops at 50 matches, 20,000 entries or five seconds.

## Stashes and backups {#stashes-and-backups}

Check changes and choose **Stash**. Review any excluded paths. The message starts with your commit draft. Leave it blank to use the first filename and a count of the remaining items. Zed stores a local snapshot under `svn/stashes` in its data directory and then clears the saved changes. The snapshot can contain file contents, binary files and properties. Files that need an in-memory merge are limited to 512 MiB. Zed can save larger, unedited files inside SVN copies by streaming them to disk. Keep sensitive stashes and exported folders private.

In **Stashes**, select a stash in the upper list. The lower pane shows its message, **Stash Actions** and a tree of changed paths. Drag the divider to adjust the panes independently of **Log**. Select a path to compare it, or check paths and choose **Apply Checked Paths**. Applying a child of an added folder also restores its required parents. Selecting either end of a move includes both paths. You can also rename, export, delete or compare stashes. **Import Stash** accepts supported HareSVN folders containing `stash.json` for the same working copy.

Applying an entire manual stash moves it to the Recycle Bin on success by default. Zed keeps the stash after a partial application or failure. It also keeps automatic backups and older stashes with no record of how they were created. If a conflict occurs, review the failed paths and check which changes were already applied. Zed offers to release verified locks when stashing or discarding. This starts enabled for **Discard Changes**. Use **Remember this choice for this working copy** to save a preference.

For a file or folder copied with SVN history, Zed saves the copy origin, its revision, and the file contents and properties. Include the entire copied folder and all edits inside it. Handle nested schedules and unversioned children separately. Applying such a stash contacts the repository to recreate the copy at the saved revision, then applies local changes. The confirmation lists the sources. Selecting one child includes the whole copied folder. An unrelated file at the destination stops that part of the restore.

**Discard Changes** creates a backup stash first. If saving the backup fails before any files are changed, Zed offers **Cancel** or **Discard Without Backup** when it can still verify the selected changes. The second option discards the changes without a stash to restore them from. Zed checks the files and properties again after confirmation.

A plain file replacement is saved as content and property changes. Reapplying it preserves those changes without scheduling a replacement. For a directory move or a case-only rename, select both ends and stash the move separately. The tree must have no other changes or unversioned children. Zed moves the files back and checks the original contents and properties again before reapplying the move. Zed stops before discarding copied replacements, replacements that change the item type and changes under switched folders.

## Check locks {#check-locks}

**Changes** shows local edits and locks held by this working copy. An unedited locked file appears dimmed with an **L** and a lock icon. Hover over the lock for details. Use **View → Toggle Lock-only Files** to hide or show these rows. Zed uses the local lock token until the server check finishes. Once Zed detects a broken or replaced lock, an unedited file appears only in **Locks**. Locks held in another working copy, even under the same account, appear in **Changes** only if you also edited the file.

In **Locks**, choose **Open in Tab** for a table with path, state, owner, creation time and comment. You can keep the table open while using another panel page. Opening it reuses the current results. Right-click a row for actions available to its lock owner. Press `F5` to check the server again or `Ctrl+F` to focus the filter. Drag the column dividers to resize them. Column widths are shared across working copies. Choose **Reset Columns** to restore the defaults.

Selections are shared with the Locks panel. **Select Visible** adds matching locks to the selection. If a filter hides selected locks, Zed shows how many are hidden. They remain part of the selection. **None** clears the entire selection. The confirmation lists the affected paths and owners.

Open **Locks** or run {#action svn::CheckLocks} to contact the server. Hover over a file for lock details. A matching lock token identifies a lock held in this working copy. The same account on a second working copy can hold a different lock. A missing server lock with a local token appears as broken. A different token appears as stolen. Use **Check File Lock** to verify one file or press `F5` to recheck all files.

Use **Lock** and **Unlock** for regular operations. Use **Show Unlocked** to include files that have no lock. Filter by path, owner or comment. In **Changes**, folder commands apply to matching rows.

**Unlock Unchanged** reviews locks held here across the entire working copy, including files outside the current filter. It skips files with unsaved edits. After confirmation, Zed rechecks open buffers, lock tokens, properties and file contents against `BASE` before releasing the locks. If a file has changed, refresh and review the list again.

**Break Other Locks** can remove somebody else's lock and requires separate confirmation. Zed rechecks the lock tokens before releasing locks. The server may deny this operation. If a server check fails, Zed marks the results as unverified and clears the selection. Refresh the list before trying again.

The visible SVN panel checks for incoming changes every five minutes by default. Set `auto_check_incoming` and `auto_check_locks` to `false` to limit server checks to explicit requests. Subversion can use cached credentials. **Sign In** supplies credentials for an existing working copy in memory. Use **Forget Session Credentials** to clear them. Checkout and Update with **Include externals** skip session credentials and prompt for a username and password when required. Check the realm shown in each prompt, including for external repositories. Zed uses these answers only for that operation. For `svn+ssh`, configure an SSH tunnel on the system.

## Keyboard controls {#keyboard-controls}

With focus in the SVN panel, use `Ctrl+1` through `Ctrl+4` to switch between Changes, Log, Stashes and Locks. `F5` refreshes local and server status along with the current view and `Ctrl+F` focuses the filter. In the tree, use the arrow keys to move or expand folders, `Space` to toggle a checkbox and `Enter` to open a row. `Alt+Left` and `Alt+Right` collapse and expand recursively. Use `Ctrl+Shift+C` to copy full paths. In Changes, `Delete` opens the **Discard Changes** confirmation for the selected paths. `Ctrl+Enter` commits checked changes or opens their review. `Ctrl+U` updates to `HEAD` immediately.

## Settings {#svn-settings}

In **Settings → Panels → SVN Panel**, choose **Left** or **Right** under **SVN Panel Dock**. The default is **Left**. Use the panel's **View** menu for display options. In `settings.json`, the following example turns on automatic lock checks every five minutes and excludes generated files from bulk selection.

```json [settings]
{
  "svn": {
    "auto_check_locks": true,
    "remote_interval_seconds": 300,
    "commit_exclusions": ["generated/**", "*.tmp"]
  }
}
```

| Setting                                             | Default                 | Purpose                                                                                                                                                          |
| --------------------------------------------------- | ----------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `enabled`                                           | `true`                  | Enable SVN for local projects.                                                                                                                                   |
| `auto_detect`                                       | `true`                  | Detect working copies when opening folders. Turn off to use manual detection.                                                                                    |
| `auto_refresh`                                      | `true`                  | Refresh local status on file changes and activation.                                                                                                             |
| `gutter`                                            | `true`                  | Show SVN changes in the active editor.                                                                                                                           |
| `auto_check_locks`                                  | `false`                 | Check server status for locks while active, including when the panel is closed.                                                                                  |
| `auto_check_incoming`                               | panel visible           | Check server status while the panel is visible. Set to `true` to also check while active with the panel closed, or `false` to disable automatic incoming checks. |
| `remote_interval_seconds`                           | `300`                   | Time between server checks, limited to 30–86400 seconds.                                                                                                         |
| `button`, `dock`, `default_width`                   | `true`, `"left"`, `340` | Show the panel button, choose `"left"` or `"right"` and set the initial width.                                                                                   |
| `show_unversioned_contents`, `show_lock_only_files` | `true`                  | Include children of unversioned folders and unedited files locked here.                                                                                          |
| `max_diff_size_mb`                                  | `8`                     | Per-side comparison limit from 1 to 64 MiB.                                                                                                                      |
| `lock_on_edit`                                      | `"prompt"`              | For `svn:needs-lock` files, choose `"never"`, `"prompt"` or `"always"`.                                                                                          |
| `keep_locks_after_commit`, `update_after_commit`    | `false`                 | Keep locks and request a safe update after committing.                                                                                                           |
| `commit_template`, `commit_exclusions`              | `""`, `[]`              | Seed a commit message and set path patterns for bulk selection.                                                                                                  |

For errors, open **Operation History** to read or copy the full message. If a command stops responding, choose **Cancel** first. **Force Stop** terminates the worker after confirmation and can leave partial changes or a locked working copy. If you hid checkout progress during cancellation, run {#action svn::Cancel} to return to the stop prompt. After an interruption, inspect **Log** and refresh status before retrying. Use **Cleanup** if SVN reports a working copy lock.
