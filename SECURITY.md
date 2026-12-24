# Security

stalldeck runs programs for you and reads the files your agents write, so reports are taken
seriously.

## Reporting a vulnerability

Please do not open a public issue. Use **Report a vulnerability** under the repository's
**Security** tab, which creates a private advisory that only the maintainer sees.

## What it does with your data

- It reads the files your agents keep in your home folder to show what they are doing, and does
  not change them. It reads no credential or login file.
- For the limits it reads: what Claude Code and agy hand to the status line that StallDeck names
  for its own panes (`--settings`, unless you have a status line of your own), Codex's session
  log, and the text on the panes of Claude, Codex, Gemini and opencode. Of a status line's payload
  only percentages and reset times are kept (with Claude's session id), in files only your user can
  read, in the runtime directory. agy's payload also names your account's address; it is not stored.
- To decide whether to add its status line it reads the `statusLine` key of Claude's and agy's
  settings files. `STALLDECK_CLAUDE_TAP=never` and `STALLDECK_AGY_TAP=never` turn the two off.
- It uses no network.
- The daemon listens on a Unix socket in a directory only your user can open.
- Screens and history are kept in memory, not written to disk.
