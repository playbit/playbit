## Dec 11 (v0.1.8)

- Creating apps with `pb init` now allows selecting a template: a pixel canvas app with `pb init --template canvas`, or a shared board with `pb init --template multiplayer`. Run plain `pb init` for the original task-list starter.
- The Playbit agent skill now covers game loops, keyboard and pointer input, sound, and testing multiplayer apps with two local instances.
- Test a running app with timed input sequences using `pb input` or the `playbit_gui` MCP tool. Hold a key, drag the pointer, or take a screenshot between steps.
- Run `pb doctor` to find out why an account or session isn’t syncing. Use `pb logs SESSION --follow` to watch logs across running instances, or add `--grep TEXT` to filter them.
- Playbit now follows your Mac’s light or dark appearance. To choose a theme yourself, open **View → Appearance** and select Light, Dark, Solarized Light, or Solarized Dark.
- Open a DocDB record to browse it in the report viewer. The schema editor now supports keyboard navigation through lists and shows changes for review when you save.
- When browsing a shared session’s volume, choose **Inspect DocDB…** to open records with the schema included in the app. If the app includes several schemas, Playbit lets you choose one.
- If you can’t join a shared session, Playbit now tells you whether to reconnect or ask the sender to check your access.
- After updating Playbit, choose **See what's new** to read the release notes in the app.

## Dec 7 (v0.1.7)

- Restore [volumes](playbit:view:volumes) from Trash. Playbit waits at least 30 days before automatically deleting them.
- Open an app's document schema from Finder or the app inspector. You can undo edits and review your changes before saving.
- Older object databases now open read-only. You can still browse their keys and values.
- Use `pb run --incognito` to try an app on temporary copies of your data.

## Nov 27 (v0.1.6)

- Invite someone to a personal [volume](playbit:view:volumes) and choose whether they can view or edit its files.
- In [Apps](playbit:view:apps), select an app to read its description and release notes. Press Play to start a fresh session.
- Select and copy text from a session log.

## Nov 24 (v0.1.5)

- Invitation links let you choose between the Mac app and the experimental browser version.
- You can sign in again in the browser and join a friend's game of [Football](https://github.com/playbit/apps/tree/main/football) or [Night Lobby](https://github.com/playbit/apps/tree/main/night-lobby).
- Long messages in the session log wrap to fit the window.

## Nov 24 (v0.1.4)

- Start a game of [Football](https://github.com/playbit/apps/tree/main/football) or share a Little List with friends from the new session window.
- Choose **Make an app** and pick an empty folder to start your own project.
- See who published an app and which folders it can access before you start or join a session.
- In [Volumes](playbit:view:volumes), pick an app or a session to browse its data.
