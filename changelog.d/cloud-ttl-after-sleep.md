### Database cloud: TTL indexes expire documents in a database that sleeps

#### Fixed

- A MongoDB database that was never awake for a whole minute kept its expired
  documents for good: the TTL monitor's first pass came 60 seconds after each
  wake. It now makes one as the database wakes.

#### Added

- `secantus_mdb::Builder::ttl_sweep_at_start`, off by default: the TTL
  monitor's first pass as the server starts rather than one period later.
