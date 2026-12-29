### Agent cloud: a deleted database could leave a file behind for ever

#### Fixed

- Deleting a database stops its process first, but what the process had asked
  of the store last could still arrive after the database's files were listed
  and removed. The gateway waits for it.
