### The admin console's pictures show the built-in console

The 22 screenshots in `docs/screenshots/` are regenerated from the console
built into `secantusd-mdb`; they showed the earlier Python console.

#### Changed

- `scripts/admin_screenshots.py` keeps the machine it runs on out of the
  pictures' Logs page: its own clients send no operating-system build and
  no tool name in their handshake, which the server's log would keep.
