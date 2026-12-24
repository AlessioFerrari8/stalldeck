# Security

stalldeck runs programs for you and reads the files your agents write, so reports are taken
seriously.

## Reporting a vulnerability

Please do not open a public issue. Use **Report a vulnerability** under the repository's
**Security** tab, which creates a private advisory that only the maintainer sees.

## What it does with your data

- It reads the files your agents keep in your home folder to show what they are doing, and does
  not change them.
- It uses no network.
- The daemon listens on a Unix socket in a directory only your user can open.
- Screens and history are kept in memory, not written to disk.
