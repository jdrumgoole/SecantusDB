### A server could stop answering while collections or indexes were made

Creating or dropping a collection or an index while many clients wrote could
leave `secantusd-mdb` answering no one until it was killed. A change that met a
write conflict gave up its execution ticket for a moment while it kept its
locks. If writers that waited for those locks took every ticket meanwhile, each
side waited for the other. A server on a machine with few cores has few
tickets, so it was the likeliest to stop.

#### Fixed

- An operation that holds a storage lock no longer waits for an execution
  ticket.
