### A MongoDB message with a negative length just closes its connection

A message header holds its length as a signed 32-bit number. `secantusd-mdb`
compared it as an unsigned one, so a negative length passed for a body of 2^64
bytes, and the thread serving that connection panicked with `capacity overflow`
before any login. Other connections were not affected. The connection is now
closed, as for any other length no message can have.

#### Fixed

- `secantus-wire`: `Header::body_len` refuses a negative `messageLength`
  (`body_len_bounds`).
