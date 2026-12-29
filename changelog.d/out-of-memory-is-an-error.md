### A statement that needs too much memory gets an error, not a lost connection

In the cloud a database may use so much memory and no more. A statement that
went past it used to take the database's process with it, and every connection
to it. It now ends with an error and nothing else does: `53200 out of memory`
on PostgreSQL, `146 ExceededMemoryLimit` on MongoDB.

#### Fixed

- **`secantusd-pg`: `repeat`, `lpad` and `rpad` refuse a length past 1 GB**
  (`54000 requested length too large`), and `string_agg` a text past it, as
  PostgreSQL does. The first three ended the whole server.
- **`secantusd-mdb` with a memory limit: `aggregate` over large documents
  answers `146`** where a `$group` that spilled, a `$lookup`, a `$facet` or a
  large collection read whole could still end the process.
- **`secantusd-mdb`: a `$lookup` hands its documents on as it joins them** when
  the stages after it take them one by one (`$project`, `$unwind`, `$match`,
  `$limit`, ...), in place of holding every joined document at once.
