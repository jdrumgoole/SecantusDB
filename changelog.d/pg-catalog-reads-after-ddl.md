### PostgreSQL: faster catalog reads after a table is created or altered

#### Fixed

- After every `CREATE`, `ALTER` or `DROP`, the next read of a catalog table
  rebuilt each catalog it touched once per reference. One statement builds each
  once.
