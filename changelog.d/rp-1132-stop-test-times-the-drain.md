### Rust PG server: the idle-connection shutdown test times the drain, not the disk

`stop_does_not_wait_on_an_idle_connection` bounded the whole of `stop()`
at 3 s, and failed about a dozen times on changes that never reach it.
Timed by phase, the wait for the connection was 15 ms or less in each of
20 stops; the rest was the store's close-checkpoint, up to 2.3 s. The
test now times how soon the server hangs up on the client, still within
3 s, and bounds the whole of `stop()` by the 10 s drain timeout, which a
drain that waits it out cannot meet. With the shutdown watch disabled it
fails. The server is unchanged.

#### Fixed

- The Rust test of a stop with an idle connection open no longer fails on
  the close-checkpoint's time (RP-1132 in part, which RP-690 and RP-1079
  are folded into; its Python counterpart is left).
