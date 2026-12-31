### Time-series buckets written again

Which bucket a time-series measurement goes to, when a bucket is closed or opened again, and the compressed columns a bucket
is stored as were written again from recorded answers of mongod 8.2.11. Random runs of inserts, updates and deletes leave the
same buckets on both servers. The stored form does not change.

#### Fixed

- Many clients writing one time-series collection while buckets fill up no longer wait for each other for ever, and every
  acknowledged measurement is stored.
- Inserts that race a drop of the collection, or its re-creation as another kind, answer with mongod's errors.
- An insert no longer reads a bucket from disk that another write changed since it was last seen.
