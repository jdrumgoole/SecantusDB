### The admin console's buttons work as soon as they are shown

After a table in the console refreshed, its new buttons did nothing for about
20 ms, so a quick click on one was lost and no dialog opened.

#### Fixed

- `secantus-admin`: htmx attaches the handlers of what it swaps in at once
  (`defaultSettleDelay` 0). Pinned by
  `tests/test_rust_admin_console_browser.py::test_a_refreshed_rows_button_works_the_moment_it_is_there`.
  Fixes #3994.
