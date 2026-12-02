### The connection rate limiter's test no longer depends on a race mongod shares

The comparison of the connection establishment rate limiter with mongod
8.2.11 sent six connections at once. mongod's `RateLimiter::acquireToken`
borrows a token before it joins the queue, so two connections borrowing
together can join in either order, and the queued waits then come out as
1 s and 3 s instead of 1 s and 2 s. This server is a port of the same code
and has the same window, which the slower debug build hit once on CI.

#### Fixed

- The test sends the connections that must be refused only once the
  admitted and queued ones are in, as the server's own
  `queues.ingressSessionEstablishment` counts show, so each server gives
  the one answer mongod's code allows for that order; the comparison with
  mongod is still exact. Fixes RM-008's flake
  (tests/backlog/test_rm_001_028.py::test_ingress_rate_limiter_admits_queues_and_closes).

#### Known issues

- A new connection waits up to one accept-loop poll (about 7 ms) before it
  is served, where mongod answers in 0.3 ms (RM-960).
