### Agent cloud: a database whose process dies while it wakes is woken again

#### Fixed

- A process that died while opening a database failed the connection that had
  asked for it. The gateway opens the database with another, once.
