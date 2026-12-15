### Tied sort keys come in mongod's order on Windows, and `$sortArray` sorts as mongod does

mongod sorts with its C++ library's `std::sort`, which is not stable, so
documents whose sort keys tie come back in an order each platform's library
decides. The Windows build of `secantusd-mdb` now leaves them where mongod
8.2.11 for Windows does, by a step-for-step port of Microsoft's `std::sort`
(MSVC STL 14.44): `find` and `$sort` with or without a limit, and `$topN`,
`$bottomN`, `$maxN` and `$minN`. It used libstdc++'s order, which is the
Linux build's. The port agrees with MSVC's compiled `std::sort` on 263
arrays of up to 596 elements.

`$sortArray` now sorts with the build's `std::sort` and the whole sort
pattern as one comparator, as mongod does, on every platform; it sorted
stably, which differs from mongod once more than 16 elements tie on Linux
(24 on macOS, 32 on Windows).

The Windows build's `$convert` / `$toDouble` of a string whose value is a
subnormal double (`"4.9e-324"`) now returns it, as mongod for Windows does:
Microsoft's `strtod` reports only an underflow to zero as out of range,
where glibc's, and mongod on Linux, refuse a subnormal as well.

#### Fixed

- Fixes RM-10037 (tests/backlog/test_rm_tie_order_by_build.py::test_tied_documents_come_where_mongod_for_windows_leaves_them).
- Fixes RM-10038 (tests/backlog/test_rm_tie_order_by_build.py::test_sort_array_leaves_ties_where_mongods_std_sort_does).
- Fixes RM-10040 (tests/backlog/test_rm_windows_strtod.py::test_a_subnormal_string_converts_as_mongod_for_windows_converts_it).
