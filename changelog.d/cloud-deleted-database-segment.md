### Agent cloud: a deleted database leaves nothing behind

#### Fixed

- With its storage on a local disk, every deleted database left its empty
  directories there. A directory now goes with the last file in it.
- Deleting a database waits for what its stopped process had last asked of the
  store, which could otherwise arrive after the database's files were removed.
